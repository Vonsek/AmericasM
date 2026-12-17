//! `am-diag import-qa`: turns a QA40 two-client archive (the `turns-*`, `vault-*` folders the
//! QA driver writes: `<role>/logs/americasm*.log`, `<role>/route.json`, `build.json`) into a
//! run bundle, so the archives recorded before the diag recorder existed can be analysed and
//! cut into regression fixtures.
//!
//! What the logs contain and how it maps (nothing is invented):
//!
//! | log tag | on the actor | on the observer |
//! | --- | --- | --- |
//! | `[qa_body] id kind flags [target xyz] yaw [before xyz] yaw [after xyz] yaw speed native_speed engine_step net_step` | copy of the peer | `sync.remote.body` of the actor |
//! | `[feet] elapsed x y z yaw mark walk run sprint` | `sync.local.sample` (local truth) | skipped (network target, already in `qa_body`) |
//! | `[ankles] elapsed lx ly lz rx ry rz` | `sync.local.feet` | `sync.remote.feet` |
//! | `[qa_capture] ok=true path=...` | `capture` (copied only with `--shots`) | same |
//!
//! Ankles carry positions only: no contact flag is recorded, so foot sliding from imported
//! archives is never more than estimated evidence. Scenario state is not in the logs either; the
//! session check therefore reads INCONCLUSIVE unless the caller knows better. Both clients of an
//! archive ran on one host, so wall-clock stamps are comparable (`clock: same_host`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

/// Seconds since the Unix epoch, from a `[2026-12-17T13:15:09.305Z]` line prefix.
fn stamp_us(line: &str) -> Option<i64> {
    let s = line.strip_prefix('[')?.split(']').next()?;
    parse_iso_us(s)
}

/// Minimal RFC 3339 UTC parser (`YYYY-MM-DDTHH:MM:SS(.fff)Z`), no dependency.
pub fn parse_iso_us(s: &str) -> Option<i64> {
    let s = s.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|v| v.parse::<i64>().ok());
    let (y, mo, da) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|v| v.parse::<i64>().ok());
    let (h, mi, se) = (t.next()??, t.next()??, t.next()??);
    let frac_us = {
        let f: String = frac.chars().take(6).collect();
        let n: i64 = f.parse().ok()?;
        n * 10i64.pow(6 - f.len() as u32)
    };
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60 + se) * 1_000_000) + frac_us)
}

fn read_logs(dir: &Path) -> Result<Vec<String>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("{} has no logs", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    files.sort();
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for f in files {
        let text = fs::read(&f)?;
        for line in String::from_utf8_lossy(&text).lines() {
            // Rotated tail copies repeat lines; keep each exact line once.
            if seen.insert(line.to_string()) {
                out.push(line.to_string());
            }
        }
    }
    Ok(out)
}

fn floats(s: &str) -> Vec<f64> {
    s.split(|c: char| c.is_whitespace() || c == '[' || c == ']' || c == ',')
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse().ok())
        .collect()
}

fn after<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    line.split_once(tag).map(|(_, r)| r.trim())
}

#[derive(Default)]
struct Writer {
    streams: BTreeMap<&'static str, Vec<Value>>,
    rec: u64,
}

impl Writer {
    fn push(
        &mut self,
        stream: &'static str,
        t_us: i64,
        client: &str,
        mut fields: Map<String, Value>,
    ) {
        self.rec += 1;
        fields.insert("mono_us".into(), json!(t_us));
        fields.insert("utc_us".into(), json!(t_us));
        fields.insert("rec".into(), json!(self.rec));
        fields.insert("client_id".into(), json!(client));
        self.streams
            .entry(stream)
            .or_default()
            .push(Value::Object(fields));
    }
}

fn ent(id: i64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("entity".into(), json!(format!("player:{id}")));
    m.insert("entity_type".into(), json!("player"));
    m.insert("net_id".into(), json!(id));
    m
}

fn kv<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    s.split_whitespace().find_map(|t| t.strip_prefix(key))
}

/// First `[x,y,z]` after `marker` in `s`.
fn pos_after(s: &str, marker: &str) -> Option<[f64; 3]> {
    let r = s.split_once(marker)?.1;
    let v = floats(r.split(']').next()?);
    (v.len() == 3).then(|| [v[0], v[1], v[2]])
}

/// Action log lines → `action.*` records. Ids are per-client counters: the logs carry no
/// shared action id, so actor and observer actions are matched by time, not by id.
#[derive(Default)]
struct Actions {
    next: u64,
    local_open: Option<(String, u64)>,
    remote_open: BTreeMap<i64, (String, u64)>,
}

impl Actions {
    #[allow(clippy::too_many_arguments)]
    fn emit(
        w: &mut Writer,
        t: i64,
        role: &str,
        frame: u64,
        id: i64,
        event: &str,
        kind: &str,
        action_id: Option<u64>,
        extra: &[(&str, Value)],
    ) {
        let mut m = ent(id);
        m.insert("event".into(), json!(event));
        m.insert("frame_id".into(), json!(frame));
        m.insert("action".into(), json!(kind));
        if let Some(a) = action_id {
            m.insert("action_id".into(), json!(a));
        }
        for (k, v) in extra {
            if !v.is_null() {
                m.insert((*k).into(), v.clone());
            }
        }
        w.push("actions", t, role, m);
    }

    /// `[local_action] <kind> at [x,y,z] vz=..`; `land` completes the open action.
    fn local(&mut self, w: &mut Writer, t: i64, role: &str, frame: u64, id: i64, rest: &str) {
        let Some(kind) = rest.split_whitespace().next() else {
            return;
        };
        let extra = [
            ("pos", json!(pos_after(rest, " at "))),
            (
                "vz",
                json!(kv(rest, "vz=").and_then(|v| v.parse::<f64>().ok())),
            ),
        ];
        if kind == "land" {
            let (k, a) = self
                .local_open
                .take()
                .map_or(("jump".to_string(), None), |(k, a)| (k, Some(a)));
            Self::emit(w, t, role, frame, id, "action.completed", &k, a, &extra);
        } else {
            self.next += 1;
            self.local_open = Some((kind.to_string(), self.next));
            Self::emit(
                w,
                t,
                role,
                frame,
                id,
                "action.started",
                kind,
                Some(self.next),
                &extra,
            );
        }
    }

    /// `[remote_ped_action] pid=1 n=5 none -> vault net_z=.. engine_z=..`
    fn remote_state(&mut self, w: &mut Writer, t: i64, role: &str, frame: u64, rest: &str) {
        let Some(pid) = kv(rest, "pid=").and_then(|v| v.parse::<i64>().ok()) else {
            return;
        };
        let tok: Vec<&str> = rest.split_whitespace().collect();
        let Some(arrow) = tok.iter().position(|t| *t == "->") else {
            return;
        };
        let (Some(from), Some(to)) = (arrow.checked_sub(1).map(|i| tok[i]), tok.get(arrow + 1))
        else {
            return;
        };
        let num = |k| json!(kv(rest, k).and_then(|v| v.parse::<f64>().ok()));
        let extra = [
            (
                "seq",
                json!(kv(rest, "n=").and_then(|v| v.parse::<i64>().ok())),
            ),
            ("net_z", num("net_z=")),
            ("engine_z", num("engine_z=")),
        ];
        if from != "none" {
            let a = self.remote_open.remove(&pid).map(|(_, a)| a);
            Self::emit(w, t, role, frame, pid, "action.completed", from, a, &extra);
        }
        if *to != "none" {
            self.next += 1;
            self.remote_open.insert(pid, (to.to_string(), self.next));
            Self::emit(
                w,
                t,
                role,
                frame,
                pid,
                "action.started",
                to,
                Some(self.next),
                &extra,
            );
        }
    }

    /// `[remote_action] pid=1 jump n=1 played=true at=[x,y,z]`
    fn remote_received(&mut self, w: &mut Writer, t: i64, role: &str, frame: u64, rest: &str) {
        let Some(pid) = kv(rest, "pid=").and_then(|v| v.parse::<i64>().ok()) else {
            return;
        };
        let Some(kind) = rest.split_whitespace().nth(1) else {
            return;
        };
        let extra = [
            (
                "seq",
                json!(kv(rest, "n=").and_then(|v| v.parse::<i64>().ok())),
            ),
            ("played", json!(kv(rest, "played=").map(|v| v == "true"))),
            ("pos", json!(pos_after(rest, "at="))),
        ];
        Self::emit(
            w,
            t,
            role,
            frame,
            pid,
            "action.received",
            kind,
            None,
            &extra,
        );
    }
}

pub struct Options {
    pub from_us: Option<i64>,
    pub to_us: Option<i64>,
    pub shots: bool,
}

pub struct Imported {
    pub records: usize,
    pub participants: Vec<String>,
    pub actor: String,
    pub actor_id: Option<i64>,
}

/// Converts `archive` into a bundle at `out` (created; must not exist or be empty).
pub fn import(archive: &Path, out: &Path, opt: &Options) -> Result<Imported> {
    let build: Value = fs::read_to_string(archive.join("build.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let mut roles: Vec<String> = fs::read_dir(archive)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("logs").is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    roles.sort();
    if roles.is_empty() {
        bail!("{} has no <role>/logs folders", archive.display());
    }
    let route = |r: &str| -> Value {
        fs::read_to_string(archive.join(r).join("route.json"))
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or(Value::Null)
    };
    let actor = roles
        .iter()
        .find_map(|r| {
            route(r)
                .get("actor")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| roles[0].clone());
    let logs: BTreeMap<String, Vec<String>> = roles
        .iter()
        .map(|r| Ok((r.clone(), read_logs(&archive.join(r).join("logs"))?)))
        .collect::<Result<_>>()?;
    // The actor's server id is the player id observers report in their qa_body lines.
    let actor_id = logs
        .iter()
        .filter(|(r, _)| **r != actor)
        .flat_map(|(_, l)| l.iter())
        .find_map(|l| {
            after(l, "[qa_body] ")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        });
    let in_window = |t: i64| opt.from_us.is_none_or(|f| t >= f) && opt.to_us.is_none_or(|e| t <= e);

    if out.exists() && fs::read_dir(out)?.next().is_some() {
        bail!("{} exists and is not empty", out.display());
    }
    let mut total = 0;
    let mut participants = Vec::new();
    for role in &roles {
        let is_actor = *role == actor;
        let part = format!("client-{role}");
        let dir = out.join(&part);
        fs::create_dir_all(&dir)?;
        let mut w = Writer::default();
        let mut frame = 0u64;
        let mut actions = Actions::default();
        for line in &logs[role] {
            let Some(t) = stamp_us(line) else { continue };
            if !in_window(t) {
                continue;
            }
            frame += 1;
            if let Some(rest) = after(line, "[qa_body] ") {
                let mut tok = rest.split_whitespace();
                let (Some(id), Some(kind), Some(flags)) = (tok.next(), tok.next(), tok.next())
                else {
                    continue;
                };
                let (Ok(id), Ok(flags)) = (id.parse::<i64>(), flags.parse::<i64>()) else {
                    continue;
                };
                let v = floats(&tok.collect::<Vec<_>>().join(" "));
                if v.len() != 16 || !v.iter().all(|x| x.is_finite()) {
                    continue;
                }
                let mut m = ent(id);
                let target = [v[0], v[1], v[2]];
                let after_p = [v[8], v[9], v[10]];
                let dx = [
                    after_p[0] - target[0],
                    after_p[1] - target[1],
                    after_p[2] - target[2],
                ];
                m.insert("event".into(), json!("sync.remote.body"));
                m.insert("frame_id".into(), json!(frame));
                m.insert("target_pos".into(), json!(target));
                m.insert("target_yaw_rad".into(), json!(v[3]));
                m.insert("body_before".into(), json!([v[4], v[5], v[6]]));
                m.insert("body_after".into(), json!(after_p));
                m.insert("body_yaw_rad".into(), json!(v[11]));
                m.insert("network_speed_mps".into(), json!(v[12]));
                m.insert("engine_speed_mps".into(), json!(v[13]));
                m.insert(
                    "position_error_m".into(),
                    json!((dx[0] * dx[0] + dx[1] * dx[1] + dx[2] * dx[2]).sqrt()),
                );
                let herr = (v[11] - v[3] + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU)
                    - std::f64::consts::PI;
                m.insert("heading_error_deg".into(), json!(herr.to_degrees()));
                m.insert("command".into(), json!(kind));
                m.insert("qa_flags".into(), json!(flags));
                m.insert("forced_write".into(), json!(kind == "snap"));
                w.push("locomotion", t, role, m);
            } else if let Some(rest) = after(line, "[ankles] ") {
                let v = floats(rest);
                if v.len() != 7 {
                    continue;
                }
                let Some(id) = actor_id else { continue };
                let mut m = ent(id);
                m.insert(
                    "event".into(),
                    json!(if is_actor {
                        "sync.local.feet"
                    } else {
                        "sync.remote.feet"
                    }),
                );
                m.insert("frame_id".into(), json!(frame));
                m.insert("left_foot_pos".into(), json!([v[1], v[2], v[3]]));
                m.insert("right_foot_pos".into(), json!([v[4], v[5], v[6]]));
                m.insert(
                    "unavailable".into(),
                    json!([
                        "left_contact",
                        "right_contact",
                        "left_contact_est",
                        "right_contact_est"
                    ]),
                );
                w.push("locomotion", t, role, m);
            } else if let Some(rest) = after(line, "[feet] ") {
                if !is_actor {
                    continue;
                }
                let tok: Vec<&str> = rest.split_whitespace().collect();
                if tok.len() != 9 {
                    continue;
                }
                let v: Vec<f64> = tok[1..6].iter().filter_map(|s| s.parse().ok()).collect();
                if v.len() != 5 {
                    continue;
                }
                let Some(id) = actor_id else { continue };
                let gait = match (tok[6], tok[7], tok[8]) {
                    (_, _, "true") => "sprint",
                    (_, "true", _) => "run",
                    ("true", _, _) => "walk",
                    _ => "idle",
                };
                let mut m = ent(id);
                m.insert("event".into(), json!("sync.local.sample"));
                m.insert("frame_id".into(), json!(frame));
                m.insert("pos".into(), json!([v[0], v[1], v[2]]));
                m.insert("yaw_rad".into(), json!(v[3]));
                m.insert("gait".into(), json!(gait));
                w.push("timeline", t, role, m);
            } else if let Some(rest) = after(line, "[local_action] ") {
                if let (true, Some(id)) = (is_actor, actor_id) {
                    actions.local(&mut w, t, role, frame, id, rest);
                }
            } else if let Some(rest) = after(line, "[remote_ped_action] ") {
                actions.remote_state(&mut w, t, role, frame, rest);
            } else if let Some(rest) = after(line, "[remote_action] ") {
                actions.remote_received(&mut w, t, role, frame, rest);
            } else if let Some(rest) = after(line, "[qa_capture] ") {
                let Some(path) = rest
                    .split_whitespace()
                    .find_map(|p| p.strip_prefix("path="))
                else {
                    continue;
                };
                if !rest.contains("ok=true") {
                    continue;
                }
                let name = Path::new(path.replace('\\', "/").as_str())
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let src = archive.join(role).join("shots").join(&name);
                if opt.shots && src.is_file() {
                    fs::create_dir_all(dir.join("captures"))?;
                    fs::copy(&src, dir.join("captures").join(&name))?;
                    let mut m = Map::new();
                    m.insert("event".into(), json!("capture"));
                    m.insert("file".into(), json!(format!("captures/{name}")));
                    m.insert("frame_id".into(), json!(frame));
                    w.push("captures", t, role, m);
                }
            }
        }
        let mut manifest = json!({
            "role": "client",
            "tag": role,
            "source": "qa-log-import",
            "archive": archive.file_name().map(|n| n.to_string_lossy().into_owned()),
            "actor": actor,
            "is_actor": is_actor,
            "git_sha": build.get("client"),
            "server_sha": build.get("server"),
            "clock": "same_host",
            "note": "Imported from QA logs: ankles are positions only (no contact), no scenario state.",
        });
        if let Some(r) = route(role).as_object() {
            manifest["route"] = Value::Object(r.clone());
        }
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        for (stream, rows) in &w.streams {
            let mut text = String::new();
            for r in rows {
                text.push_str(&serde_json::to_string(r)?);
                text.push('\n');
            }
            fs::write(dir.join(format!("{stream}.jsonl")), text)?;
        }
        total += w.rec as usize;
        participants.push(part);
    }
    Ok(Imported {
        records: total,
        participants,
        actor,
        actor_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_stamps() {
        assert_eq!(parse_iso_us("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_us("1970-01-01T00:00:01.5Z"), Some(1_500_000));
        assert_eq!(
            parse_iso_us("2026-12-17T13:15:09.305Z"),
            Some(1_797_513_309_305_000)
        );
        assert_eq!(
            stamp_us("[2026-12-17T13:15:09.305Z] [v4] x"),
            Some(1_797_513_309_305_000)
        );
        assert_eq!(parse_iso_us("garbage"), None);
    }
}

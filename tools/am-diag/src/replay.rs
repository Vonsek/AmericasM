//! `am-diag replay`: deterministic offline replay of remote-player interpolation.
//!
//! Recorded inputs (`<client>/replay.jsonl`, events `cfg`, `arrival`, `snap`, `render`) are fed
//! in their recorded order into the *current* `americasm_proto::interp::RemotePlayer`. Every
//! `render` produces a decision (the pose the interpolator returns). Decisions are compared with
//! what the live client computed (fields on the `render` record) and, optionally, with the
//! decisions written by another build of am-diag (`--out` there, `--compare` here). That is how
//! an old and a new implementation are run against identical inputs without launching the game.
//!
//! This is *simulation* replay only: it says what the controller decided, not what the engine
//! body did. Engine verification needs a live run (`sync.remote.body`).
//! Schema id `am-diag.replay/1`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use americasm_proto::interp::RemotePlayer;
use americasm_proto::types::{NetEntityId, PlayerId, PlayerState};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::bundle::{entity_key, read_jsonl, vec3};

pub const REPLAY_SCHEMA: &str = "am-diag.replay/1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Decision {
    pub participant: String,
    pub entity: String,
    /// Index of this render among the entity's renders (stable join key between builds).
    pub n: usize,
    pub frame_id: Option<i64>,
    pub render_server_time_ms: u64,
    pub pos: Option<[f64; 3]>,
    pub yaw_rad: Option<f64>,
    pub vel: Option<[f64; 3]>,
    pub buffer_depth: usize,
    /// What the live client produced for the same render, when recorded.
    pub live_pos: Option<[f64; 3]>,
    pub live_diff_m: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct EntityReplay {
    pub participant: String,
    pub entity: String,
    pub snaps: usize,
    pub snaps_rejected_tick: usize,
    pub renders: usize,
    pub no_output: usize,
    pub live_compared: usize,
    pub live_divergences: usize,
    pub live_max_diff_m: f64,
    pub compare_matched: usize,
    pub compare_divergences: usize,
    pub compare_max_diff_m: f64,
    pub first_divergence: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReplayReport {
    pub schema: &'static str,
    pub run: String,
    pub inputs: Vec<String>,
    pub entities: Vec<EntityReplay>,
    pub divergences: usize,
    pub notes: Vec<String>,
}

fn f(v: &Map<String, Value>, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}
fn u(v: &Map<String, Value>, k: &str) -> Option<u64> {
    v.get(k)
        .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64)))
}
fn v3(v: &Map<String, Value>, k: &str) -> Option<[f64; 3]> {
    v.get(k).and_then(vec3)
}
fn f3(a: [f64; 3]) -> [f32; 3] {
    [a[0] as f32, a[1] as f32, a[2] as f32]
}
fn d3(a: [f32; 3]) -> [f64; 3] {
    [a[0] as f64, a[1] as f64, a[2] as f64]
}
fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}
fn hex_or_num(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let s = s.trim_start_matches("0x");
            u64::from_str_radix(s, 16).ok()
        }
        _ => None,
    }
}

/// Builds a `PlayerState` from a `snap` record. Field names follow docs/DIAG_SCHEMA.md.
pub fn state_from(r: &Map<String, Value>, net_id: u16) -> PlayerState {
    PlayerState {
        player_id: PlayerId(net_id),
        seq: u(r, "sequence").or_else(|| u(r, "seq")).unwrap_or(0) as u32,
        tick_ms: u(r, "source_tick").or_else(|| u(r, "tick_ms")).unwrap_or(0) as u32,
        pos: f3(v3(r, "pos").unwrap_or([0.0; 3])),
        heading: f(r, "yaw_rad").or_else(|| f(r, "heading")).unwrap_or(0.0) as f32,
        vel: f3(v3(r, "vel").unwrap_or([0.0; 3])),
        ped_model: hex_or_num(r.get("model_hash")).unwrap_or(0),
        weapon_hash: hex_or_num(r.get("weapon_hash")).unwrap_or(0) as u32,
        flags: u(r, "flags").unwrap_or(0) as u32,
        veh_net_id: NetEntityId(u(r, "veh_net_id").unwrap_or(0) as u32),
        veh_model: hex_or_num(r.get("veh_model")).unwrap_or(0),
        veh_pos: f3(v3(r, "veh_pos").unwrap_or([0.0; 3])),
        veh_heading: f(r, "veh_yaw_rad").unwrap_or(0.0) as f32,
        seat_idx: r.get("seat_idx").and_then(Value::as_i64).unwrap_or(-1) as i8,
    }
}

/// Finds replay input files: `<client>/replay.jsonl[.gz]` and `replay/inputs.jsonl[.gz]`.
pub fn input_files(run: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(run)
        .with_context(|| format!("read {}", run.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for d in dirs {
        let name = d.file_name().unwrap().to_string_lossy().into_owned();
        for cand in [
            d.join("replay.jsonl"),
            d.join("replay.jsonl.gz"),
            d.join("inputs.jsonl"),
            d.join("inputs.jsonl.gz"),
        ] {
            if cand.is_file()
                && std::fs::metadata(&cand)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false)
            {
                let part = if name == "replay" {
                    "replay".to_string()
                } else {
                    name.clone()
                };
                out.push((part, cand));
            }
        }
    }
    Ok(out)
}

struct Peer {
    rp: RemotePlayer,
    last_tick: Option<u64>,
    stats: EntityReplay,
    n: usize,
}

pub fn run(
    run: &Path,
    only: Option<&str>,
    out: Option<&Path>,
    compare: Option<&Path>,
    tol: f64,
) -> Result<ReplayReport> {
    let files = input_files(run)?;
    if files.is_empty() {
        bail!(
            "no replay inputs in {} (record with AMERICASM_DIAG=full; files <client>/replay.jsonl)",
            run.display()
        );
    }
    let mut prior: BTreeMap<(String, String, usize), Decision> = BTreeMap::new();
    if let Some(c) = compare {
        let (rows, _) = read_jsonl(c)?;
        for r in rows {
            if let Ok(d) = serde_json::from_value::<Decision>(Value::Object(r)) {
                prior.insert((d.participant.clone(), d.entity.clone(), d.n), d);
            }
        }
    }
    let mut writer = match out {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p)?)),
        None => None,
    };
    let mut peers: BTreeMap<(String, String), Peer> = BTreeMap::new();
    let mut fallback_notes: Vec<String> = Vec::new();
    for (part, path) in &files {
        let (mut rows, _) = read_jsonl(path)?;
        // No `render` events (recorder without the proto hook): fall back to the per-tick
        // interpolation records of the same process, when they carry the render time.
        if !rows
            .iter()
            .any(|r| r.get("event").and_then(Value::as_str) == Some("render"))
            && let Some(dir) = path.parent()
        {
            let mut found = 0;
            for f in ["interpolation.jsonl", "timeline.jsonl"] {
                let fp = dir.join(f);
                if !fp.is_file() {
                    continue;
                }
                let (extra, _) = read_jsonl(&fp)?;
                for mut r in extra {
                    let ev = r.get("event").and_then(Value::as_str).unwrap_or("");
                    if ev != "interp" && ev != "sync.remote.interpolate" {
                        continue;
                    }
                    let Some(t) = ["render_server_time_ms", "render_ms", "render_timestamp_ms"]
                        .iter()
                        .find_map(|k| r.get(*k).cloned())
                    else {
                        continue;
                    };
                    let live = r.get("target_pos").cloned();
                    r.insert("event".into(), Value::from("render"));
                    r.insert("render_server_time_ms".into(), t);
                    match live {
                        Some(l) => r.insert("pos".into(), l),
                        None => r.remove("pos"),
                    };
                    rows.push(r);
                    found += 1;
                }
            }
            fallback_notes.push(if found > 0 {
                format!("{part}: no render events; compared against {found} interpolation records instead")
            } else {
                format!("{part}: no render events and no render time on interpolation records, so only snapshot intake was replayed (needs the render hook in proto client.rs)")
            });
        }
        // Recorded order is the arrival order; `rec` restores it if lines were reordered.
        if rows.iter().all(|r| r.get("rec").is_some()) {
            rows.sort_by_key(|r| r.get("rec").and_then(Value::as_u64).unwrap_or(0));
        }
        for r in rows {
            let kind = r
                .get("event")
                .or_else(|| r.get("k"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let Some(entity) = entity_key(&r) else {
                continue;
            };
            if only.is_some_and(|o| o != entity) || !entity.starts_with("player:") {
                continue;
            }
            let net_id = r
                .get("net_id")
                .and_then(Value::as_u64)
                .or_else(|| entity.split(':').nth(1).and_then(|s| s.parse().ok()))
                .unwrap_or(0) as u16;
            let key = (part.clone(), entity.clone());
            let peer = peers.entry(key).or_insert_with(|| Peer {
                rp: RemotePlayer::new(PlayerId(net_id), "", 0),
                last_tick: None,
                stats: EntityReplay {
                    participant: part.clone(),
                    entity: entity.clone(),
                    ..Default::default()
                },
                n: 0,
            });
            match kind.as_str() {
                "cfg" => {
                    if let Some(d) = u(&r, "interp_delay_ms") {
                        peer.rp.set_interp_delay_ms(d);
                    }
                    if let Some(i) = u(&r, "snapshot_interval_ms") {
                        peer.rp.set_snapshot_interval_ms(i);
                    }
                }
                "arrival" => {
                    if let (Some(recv), Some(srv)) = (
                        u(&r, "recv_ms"),
                        u(&r, "server_time_ms").or_else(|| u(&r, "server_ms")),
                    ) {
                        peer.rp.observe_arrival(
                            recv,
                            srv,
                            u(&r, "poll_gap_ms").unwrap_or(0),
                            f(&r, "clock_delay_ms").unwrap_or(0.0) as f32,
                        );
                    }
                }
                "snap" => {
                    let (Some(recv), Some(srv)) = (u(&r, "recv_ms"), u(&r, "server_time_ms"))
                    else {
                        continue;
                    };
                    // Compact snapshots are ordered by server tick inside the transport
                    // (`push_snapshot_at_tick` is crate-private); mirror that rule here.
                    if let Some(tick) = u(&r, "server_tick") {
                        if peer
                            .last_tick
                            .is_some_and(|l| (tick as u32).wrapping_sub(l as u32) as i32 <= 0)
                        {
                            peer.stats.snaps_rejected_tick += 1;
                            continue;
                        }
                        peer.last_tick = Some(tick);
                    }
                    peer.stats.snaps += 1;
                    peer.rp
                        .push_snapshot_with_server_time(state_from(&r, net_id), recv, srv);
                }
                "render" => {
                    let Some(t) = u(&r, "render_server_time_ms") else {
                        continue;
                    };
                    let s = peer.rp.sample_rendered(t);
                    peer.stats.renders += 1;
                    if s.is_none() {
                        peer.stats.no_output += 1;
                    }
                    let pos = s.as_ref().map(|s| d3(s.pos));
                    let live_pos = v3(&r, "pos").or_else(|| v3(&r, "live_pos"));
                    let live_diff = pos.zip(live_pos).map(|(a, b)| dist(a, b));
                    let d = Decision {
                        participant: part.clone(),
                        entity: entity.clone(),
                        n: peer.n,
                        frame_id: r.get("frame_id").and_then(Value::as_i64),
                        render_server_time_ms: t,
                        pos,
                        yaw_rad: s.as_ref().map(|s| s.heading as f64),
                        vel: s.as_ref().map(|s| d3(s.vel)),
                        buffer_depth: peer.rp.snapshot_count(),
                        live_pos,
                        live_diff_m: live_diff,
                    };
                    peer.n += 1;
                    if let Some(diff) = live_diff {
                        peer.stats.live_compared += 1;
                        peer.stats.live_max_diff_m = peer.stats.live_max_diff_m.max(diff);
                        if diff > tol {
                            peer.stats.live_divergences += 1;
                            peer.stats.first_divergence.get_or_insert_with(|| {
                                format!("render #{} (t={t} ms): replay differs from live by {diff:.3} m", d.n)
                            });
                        }
                    }
                    if let Some(p) = prior.get(&(part.clone(), entity.clone(), d.n)) {
                        peer.stats.compare_matched += 1;
                        let diff = match (p.pos, d.pos) {
                            (Some(a), Some(b)) => dist(a, b),
                            (None, None) => 0.0,
                            _ => f64::INFINITY,
                        };
                        if diff.is_finite() {
                            peer.stats.compare_max_diff_m = peer.stats.compare_max_diff_m.max(diff);
                        }
                        if diff > tol {
                            peer.stats.compare_divergences += 1;
                            peer.stats.first_divergence.get_or_insert_with(|| {
                                format!("render #{} (t={t} ms): this build differs from --compare by {diff:.3} m", d.n)
                            });
                        }
                    }
                    if let Some(w) = writer.as_mut() {
                        serde_json::to_writer(&mut *w, &d)?;
                        w.write_all(b"\n")?;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(mut w) = writer {
        w.flush()?;
    }
    let entities: Vec<EntityReplay> = peers.into_values().map(|p| p.stats).collect();
    let divergences = entities
        .iter()
        .map(|e| e.live_divergences + e.compare_divergences)
        .sum();
    let mut notes = vec![
        "Simulation replay: checks interpolation decisions only, not the engine body.".to_string(),
    ];
    notes.extend(fallback_notes);
    if compare.is_none() {
        notes.push("Tip: --out a.jsonl on build A, then --compare a.jsonl on build B.".into());
    }
    Ok(ReplayReport {
        schema: REPLAY_SCHEMA,
        run: run.display().to_string(),
        inputs: files.iter().map(|(_, p)| p.display().to_string()).collect(),
        entities,
        divergences,
        notes,
    })
}

pub fn to_text(r: &ReplayReport) -> String {
    let mut o = format!("replay {}  ({} input file(s))\n", r.run, r.inputs.len());
    for e in &r.entities {
        o.push_str(&format!(
            "{} {}: {} snaps ({} dropped by tick), {} renders ({} empty); vs live {}/{} diverged (max {:.3} m)",
            e.participant, e.entity, e.snaps, e.snaps_rejected_tick, e.renders, e.no_output,
            e.live_divergences, e.live_compared, e.live_max_diff_m
        ));
        if e.compare_matched > 0 {
            o.push_str(&format!(
                "; vs other build {}/{} diverged (max {:.3} m)",
                e.compare_divergences, e.compare_matched, e.compare_max_diff_m
            ));
        }
        o.push('\n');
        if let Some(f) = &e.first_divergence {
            o.push_str(&format!("  first: {f}\n"));
        }
    }
    for n in &r.notes {
        o.push_str(&format!("note: {n}\n"));
    }
    o.push_str(&format!("{} divergence(s)\n", r.divergences));
    o
}

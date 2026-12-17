//! `am-diag report`: one self-contained HTML file (no network, no external files except
//! screenshots over the embed budget). Data is embedded as JSON and drawn with a small inline
//! script: synchronized cursor across all charts, zoom to any incident, A/B screenshots at the
//! cursor time.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};

use crate::bundle::{Bundle, Record, is_image};
use crate::detect::{Thresholds, describe};
use crate::metrics::{
    STAGES, action_kind, action_vertical_mismatch, body_pos, heading_error, is_body_event,
    is_hard_correction, is_soft_correction, position_error, stage_index,
};
use crate::summary::{build, round3};

const MAX_POINTS: usize = 6000;
const MAX_PIPELINE_SEQS: usize = 3000;

fn ts(b: &Bundle, t_us: i64) -> f64 {
    round3((t_us - b.t0_us) as f64 / 1e6)
}

fn thin(mut v: Vec<[f64; 2]>) -> Vec<[f64; 2]> {
    if v.len() <= MAX_POINTS {
        return v;
    }
    // Keep the local extreme of each bucket so spikes survive downsampling.
    let bucket = v.len().div_ceil(MAX_POINTS / 2);
    let mut out = Vec::with_capacity(MAX_POINTS);
    for c in v.chunks(bucket) {
        let lo = c.iter().min_by(|a, b| a[1].total_cmp(&b[1])).unwrap();
        let hi = c.iter().max_by(|a, b| a[1].total_cmp(&b[1])).unwrap();
        if lo[0] <= hi[0] {
            out.push(*lo);
            out.push(*hi);
        } else {
            out.push(*hi);
            out.push(*lo);
        }
    }
    v.clear();
    out
}

type Series = BTreeMap<String, Vec<[f64; 2]>>;

fn push(s: &mut Series, k: &str, t: f64, v: Option<f64>) {
    if let Some(v) = v.filter(|v| v.is_finite()) {
        s.entry(k.to_string()).or_default().push([t, round3(v)]);
    }
}

fn series_json(s: Series) -> Value {
    Value::Object(s.into_iter().map(|(k, v)| (k, json!(thin(v)))).collect())
}

fn entity_data(b: &Bundle, entity: &str) -> Value {
    let recs: Vec<&Record> = b.for_entity(entity).collect();
    let (mut pe, mut he, mut net, mut eng, mut tz, mut bz) = Default::default();
    let mut corrections = Vec::new();
    let mut commands: Vec<Value> = Vec::new();
    let mut last_cmd: BTreeMap<String, String> = BTreeMap::new();
    let mut native_gaps = Vec::new();
    for r in recs.iter().filter(|r| is_body_event(&r.event)) {
        let t = ts(b, r.t_us);
        let obs = r.participant.as_str();
        push(&mut pe, obs, t, position_error(r));
        push(&mut he, obs, t, heading_error(r));
        push(
            &mut net,
            obs,
            t,
            r.get_f64(&americasm_diagschema::f::NETWORK_SPEED).or_else(|| r.f64("speed_mps")),
        );
        push(
            &mut eng,
            obs,
            t,
            r.get_f64(&americasm_diagschema::f::ENGINE_SPEED),
        );
        push(&mut tz, obs, t, r.vec3("target_pos").map(|p| p[2]));
        push(&mut bz, obs, t, body_pos(r).map(|p| p[2]));
        if let Some(c) = r.str("command")
            && last_cmd.get(obs).map(String::as_str) != Some(c)
        {
            commands.push(json!({"t": t, "p": obs, "cmd": c, "prev": last_cmd.get(obs)}));
            last_cmd.insert(obs.to_string(), c.to_string());
        }
        if r.bool("native_accepted") == Some(true) && r.bool("native_executing") == Some(false) {
            native_gaps.push(t);
        }
    }
    for r in recs
        .iter()
        .filter(|r| is_hard_correction(r) || is_soft_correction(r))
    {
        let c = r.fields.get("correction").and_then(Value::as_object);
        let mag = c
            .and_then(|c| c.get("magnitude_m").and_then(Value::as_f64))
            .or_else(|| r.f64("magnitude_m"));
        let reason = c
            .and_then(|c| c.get("reason").and_then(Value::as_str))
            .or_else(|| r.str("reason"))
            .unwrap_or("");
        corrections.push(json!({"t": ts(b, r.t_us), "p": r.participant, "m": mag.map(round3), "reason": reason, "hard": is_hard_correction(r)}));
    }

    // Action lifecycles.
    let mut actions: BTreeMap<(String, String), Value> = BTreeMap::new();
    for r in recs.iter().filter(|r| r.event.starts_with("action.")) {
        let id = r
            .fields
            .get("action_id")
            .map(|v| v.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        let a = actions
            .entry((r.participant.clone(), id.clone()))
            .or_insert_with(|| json!({"id": id, "p": r.participant, "type": action_kind(r), "steps": [], "outcome": "open"}));
        a["steps"].as_array_mut().unwrap().push(json!([
            ts(b, r.t_us),
            r.event.trim_start_matches("action.")
        ]));
        match r.event.as_str() {
            "action.completed" => {
                let mm = action_vertical_mismatch(r);
                a["outcome"] = json!(if mm.is_some_and(|d| d > 0.4) {
                    "failed"
                } else {
                    "ok"
                });
                if let Some(m) = mm {
                    a["vertical_mismatch_m"] = json!(round3(m));
                }
            }
            "action.cancelled" | "action.rejected" | "action.timeout" => {
                a["outcome"] = json!(r.event.trim_start_matches("action."));
            }
            _ => {}
        }
    }

    // Pipeline: per sequence, first time of each stage.
    let mut seqs: BTreeMap<i64, [Option<f64>; 9]> = BTreeMap::new();
    for r in &recs {
        let Some(si) = stage_index(&r.event) else {
            continue;
        };
        let Some(k) = r.i64("sequence").or_else(|| r.i64("source_tick")) else {
            continue;
        };
        let slot = &mut seqs.entry(k).or_insert([None; 9])[si];
        if slot.is_none() {
            *slot = Some(ts(b, r.t_us));
        }
    }
    let step = seqs.len().div_ceil(MAX_PIPELINE_SEQS).max(1);
    let pipeline: Vec<Value> = seqs
        .iter()
        .step_by(step)
        .map(|(k, s)| json!({"seq": k, "s": s}))
        .collect();

    json!({
        "id": entity,
        "pos_err": series_json(pe), "head_err": series_json(he),
        "net_speed": series_json(net), "eng_speed": series_json(eng),
        "target_z": series_json(tz), "body_z": series_json(bz),
        "corrections": corrections, "commands": commands.into_iter().take(2000).collect::<Vec<_>>(),
        "native_gaps": native_gaps.into_iter().take(5000).collect::<Vec<_>>(),
        "actions": actions.into_values().collect::<Vec<_>>(),
        "pipeline": pipeline,
    })
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

fn mime(p: &std::path::Path) -> &'static str {
    match p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    }
}

pub fn render(b: &Bundle, th: &Thresholds, embed_budget: u64) -> Result<String> {
    let summary = build(b, th, None);
    let mut perf: BTreeMap<&str, Series> = BTreeMap::new();
    let mut markers = Vec::new();
    let mut states = Vec::new();
    let mut logs = Vec::new();
    for r in &b.records {
        let t = ts(b, r.t_us);
        let p = r.participant.as_str();
        match r.event.as_str() {
            "frame.stats" => {
                push(perf.entry("frame_ms").or_default(), p, t, r.f64("frame_ms"));
                push(perf.entry("ram_mb").or_default(), p, t, r.f64("ram_mb"));
                push(perf.entry("vram_mb").or_default(), p, t, r.f64("vram_mb"));
            }
            "net.stats" => {
                push(perf.entry("tx").or_default(), p, t, r.f64("tx_bytes_per_s").map(|v| v / 1024.0));
                push(perf.entry("rx").or_default(), p, t, r.f64("rx_bytes_per_s").map(|v| v / 1024.0));
            }
            "frame.hitch" => markers.push(json!({"t": t, "p": p, "name": format!("hitch {} ms", r.f64("frame_ms").unwrap_or(0.0))})),
            "marker" | "scenario.marker" => {
                markers.push(json!({"t": t, "p": p, "name": r.str("name").or_else(|| r.str("marker")).unwrap_or("marker")}))
            }
            "state" if r.stream == "scenario" => states.push(json!({"t": t, "p": p, "s": Value::Object(r.fields.iter().filter(|(k, _)| !["event","mono_us","utc_us","rec","frame_id","client_id"].contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())})),
            _ => {}
        }
        if r.stream == "log" && logs.len() < 3000 {
            logs.push(json!({"t": t, "p": p, "c": r.event, "m": r.str("msg").unwrap_or("").chars().take(400).collect::<String>()}));
        }
        if (r.event.starts_with("nui.js_error") || r.event == "crash.log_grew") && logs.len() < 3000
        {
            logs.push(json!({"t": t, "p": p, "c": r.event, "m": r.fields.get("detail").map(|d| d.to_string()).unwrap_or_default().chars().take(400).collect::<String>()}));
        }
    }
    let mut used = 0u64;
    let captures: Vec<Value> = b
        .captures
        .iter()
        .map(|c| {
            let abs = b.root.join(&c.rel_path);
            let size = std::fs::metadata(&abs).map(|m| m.len()).unwrap_or(0);
            let src = if is_image(&abs) && used + size <= embed_budget {
                used += size;
                std::fs::read(&abs)
                    .map(|d| format!("data:{};base64,{}", mime(&abs), b64(&d)))
                    .unwrap_or_default()
            } else {
                c.rel_path.to_string_lossy().replace('\\', "/")
            };
            json!({"p": c.participant, "t": c.t_us.map(|t| ts(b, t)), "src": src, "marker": c.marker, "name": c.rel_path.to_string_lossy(), "video": !is_image(&abs)})
        })
        .collect();

    let entities: Vec<Value> = summary
        .entities
        .iter()
        .map(|e| entity_data(b, &e.entity))
        .collect();
    let data = json!({
        "summary": summary,
        "duration": round3(b.duration_s()),
        "stages": STAGES,
        "entities": entities,
        "perf": perf.into_iter().map(|(k, v)| (k.to_string(), series_json(v))).collect::<serde_json::Map<_, _>>(),
        "markers": markers,
        "states": states,
        "captures": captures,
        "logs": logs,
        "detectors": describe(th),
        "thresholds": th,
    });
    let data = serde_json::to_string(&data)?.replace("</", "<\\/");
    let title = format!("am-diag {}", b.run_id());
    Ok(TEMPLATE
        .replace("__TITLE__", &html_escape(&title))
        .replace("__DATA__", &data))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const TEMPLATE: &str = include_str!("report.html");

//! Per-entity metrics computed from a loaded bundle. These are the numbers that `diff`,
//! `summary` and the HTML report all share, so every consumer agrees on definitions.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::bundle::{Bundle, Record};

/// The nine pipeline stages, in order, from Codex's spec.
pub const STAGES: [&str; 9] = [
    "sync.local.sample",
    "sync.local.publish",
    "sync.server.receive",
    "sync.server.accept",
    "sync.server.publish",
    "sync.remote.receive",
    "sync.remote.interpolate",
    "sync.remote.apply",
    "sync.remote.body",
];

pub fn stage_index(event: &str) -> Option<usize> {
    if event == "interp" {
        return Some(6);
    }
    STAGES.iter().position(|s| *s == event)
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Stats {
    pub n: usize,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl Stats {
    pub fn of(values: &[f64]) -> Option<Stats> {
        let mut v: Vec<f64> = values.iter().copied().filter(|x| x.is_finite()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        let pct = |p: f64| {
            let idx = ((v.len() - 1) as f64 * p).round() as usize;
            v[idx.min(v.len() - 1)]
        };
        Some(Stats {
            n: v.len(),
            mean: v.iter().sum::<f64>() / v.len() as f64,
            p50: pct(0.50),
            p95: pct(0.95),
            p99: pct(0.99),
            max: *v.last().unwrap(),
        })
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct StageLatency {
    pub from: String,
    pub to: String,
    pub ms: Stats,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct EntityMetrics {
    pub entity: String,
    pub kind: String,
    /// Participants that hold a physical copy of this entity (observers).
    pub observers: Vec<String>,
    pub body_samples: usize,
    pub position_error_m: Option<Stats>,
    pub heading_error_deg: Option<Stats>,
    pub engine_vs_network_speed_mps: Option<Stats>,
    pub hard_corrections: usize,
    pub soft_corrections: usize,
    /// Body ticks where the native task was accepted but not observed executing.
    pub native_not_executing_ticks: usize,
    /// Body ticks with a forced transform write instead of native motion.
    pub forced_write_ticks: usize,
    /// Correction reasons and how often they happened.
    pub correction_reasons: BTreeMap<String, usize>,
    /// Largest drift of a planted foot (m), measured or reported.
    pub foot_slide_max_m: Option<f64>,
    pub foot_slide_p95_m: Option<f64>,
    pub foot_contact_source: Option<String>,
    /// Foot samples with positions but no contact information (native or estimated). Sliding
    /// cannot be judged from these; a non-zero count with no contact source is inconclusive.
    pub foot_samples_without_contact: usize,
    pub actions_total: usize,
    pub actions_failed: usize,
    pub actions_by_type: BTreeMap<String, ActionTally>,
    /// Stage-to-stage latency, correlated by `source_tick` (or `sequence`).
    pub pipeline_latency: Vec<StageLatency>,
    /// End-to-end sender sample -> physical body (ms).
    pub end_to_end_ms: Option<Stats>,
    /// Stages that never appeared for this entity.
    pub missing_stages: Vec<String>,
    pub incidents: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ActionTally {
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
}

fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn dist_xy(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

pub fn wrap_deg(d: f64) -> f64 {
    let mut d = d % 360.0;
    if d > 180.0 {
        d -= 360.0;
    }
    if d < -180.0 {
        d += 360.0;
    }
    d.abs()
}

/// Body readback position: `body_after`, else `body_pos`, else `pos`.
pub fn body_pos(r: &Record) -> Option<[f64; 3]> {
    r.vec3("body_after")
        .or_else(|| r.vec3("body_pos"))
        .or_else(|| r.vec3("pos"))
}

/// Position error for a `sync.remote.body` (or vehicle body) record.
pub fn position_error(r: &Record) -> Option<f64> {
    r.f64("position_error_m")
        .or_else(|| Some(dist(r.vec3("target_pos")?, body_pos(r)?)))
}

pub fn heading_error(r: &Record) -> Option<f64> {
    r.f64("heading_error_deg").map(f64::abs).or_else(|| {
        let t = r.f64("target_yaw_rad")?.to_degrees();
        let b = r.f64("body_yaw_rad")?.to_degrees();
        Some(wrap_deg(t - b))
    })
}

pub fn is_body_event(e: &str) -> bool {
    e == "sync.remote.body" || is_vehicle_body(e)
}

pub fn is_vehicle_body(e: &str) -> bool {
    e == "vehicle.body" || e == "sync.vehicle.body"
}

pub fn action_kind(r: &Record) -> &str {
    r.str("action_type")
        .or_else(|| r.str("action"))
        .unwrap_or("action")
}

fn body_correction(r: &Record) -> Option<&serde_json::Map<String, serde_json::Value>> {
    if !is_body_event(&r.event) {
        return None;
    }
    r.fields.get("correction")?.as_object()
}

pub fn is_hard_correction(r: &Record) -> bool {
    if let Some(c) = body_correction(r) {
        return c
            .get("hard")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    }
    (r.event == "sync.remote.correction" || r.event == "sync.vehicle.correction")
        && (r
            .bool("hard")
            .or_else(|| r.bool("hard_correction"))
            .unwrap_or(false)
            || r.str("kind").is_some_and(|k| k == "hard" || k == "snap"))
        || (is_body_event(&r.event)
            && (r.bool("hard_snap").unwrap_or(false)
                || r.str("correction")
                    .is_some_and(|c| c == "hard" || c == "snap")))
}

pub fn is_soft_correction(r: &Record) -> bool {
    if let Some(c) = body_correction(r) {
        return !c
            .get("hard")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    }
    (r.event == "sync.remote.correction" || r.event == "sync.vehicle.correction")
        && !is_hard_correction(r)
}

fn corr_key(r: &Record) -> Option<i64> {
    // Agreed join key across processes: entity + sequence.
    r.i64("sequence").or_else(|| r.i64("source_tick"))
}

/// Foot drift while planted, per contact span. Returns (spans' drift values, source label,
/// samples with foot positions but no contact information).
///
/// A span is one observer's, one entity instance's, one side's consecutive planted samples.
/// Positions without contact information never open a span: they are counted instead, so a
/// run that only has positions reads as inconclusive, not as "no sliding".
fn foot_slides(recs: &[&Record]) -> (Vec<f64>, Option<String>, usize) {
    use crate::schema::{Contact, contact, foot_pos};
    let mut out = Vec::new();
    let mut source: Option<String> = None;
    let mut no_contact = 0;
    for r in recs {
        if r.side_reported_slide() {
            out.push(r.f64("foot_slide_m").unwrap_or(0.0));
            source.get_or_insert_with(|| "reported".to_string());
        }
    }
    for side in americasm_diagschema::Side::BOTH {
        // (observer, instance) -> (anchor position, max drift)
        let mut open: BTreeMap<(&str, Option<i64>), ([f64; 3], f64)> = BTreeMap::new();
        for r in recs {
            if r.side_reported_slide() {
                continue;
            }
            let Some(p) = foot_pos(r, side) else { continue };
            let c = contact(r, side);
            match c {
                Contact::Native(_) => source = Some("native".into()),
                Contact::Estimated(_) => {
                    if source.as_deref() != Some("native") {
                        source = Some("estimate".into());
                    }
                }
                Contact::Unknown => no_contact += 1,
            }
            let key = (r.participant.as_str(), r.instance());
            match (c.planted(), open.get_mut(&key)) {
                (Some(true), Some((anchor, max))) => {
                    *max = max.max(dist_xy(*anchor, p));
                }
                (Some(true), None) => {
                    open.insert(key, (p, 0.0));
                }
                (_, Some(_)) => {
                    let (_, max) = open.remove(&key).unwrap();
                    out.push(max);
                }
                _ => {}
            }
        }
        out.extend(open.into_values().map(|(_, m)| m));
    }
    (out, source, no_contact)
}

impl Record {
    fn side_reported_slide(&self) -> bool {
        self.f64("foot_slide_m").is_some()
    }
}

pub fn entity_metrics(b: &Bundle, entity: &str) -> EntityMetrics {
    let recs: Vec<&Record> = b.for_entity(entity).collect();
    let kind = entity.split(':').next().unwrap_or("").to_string();
    let mut m = EntityMetrics {
        entity: entity.to_string(),
        kind,
        ..Default::default()
    };

    let bodies: Vec<&Record> = recs
        .iter()
        .copied()
        .filter(|r| is_body_event(&r.event))
        .collect();
    m.body_samples = bodies.len();
    let observers: BTreeSet<String> = bodies.iter().map(|r| r.participant.clone()).collect();
    m.observers = observers.into_iter().collect();
    m.position_error_m = Stats::of(
        &bodies
            .iter()
            .filter_map(|r| position_error(r))
            .collect::<Vec<_>>(),
    );
    m.heading_error_deg = Stats::of(
        &bodies
            .iter()
            .filter_map(|r| heading_error(r))
            .collect::<Vec<_>>(),
    );
    m.engine_vs_network_speed_mps = Stats::of(
        &bodies
            .iter()
            .filter_map(|r| {
                Some(
                    (r.get_f64(&americasm_diagschema::f::NETWORK_SPEED)?
                        - r.get_f64(&americasm_diagschema::f::ENGINE_SPEED)?)
                    .abs(),
                )
            })
            .collect::<Vec<_>>(),
    );
    m.hard_corrections = recs.iter().filter(|r| is_hard_correction(r)).count();
    m.soft_corrections = recs.iter().filter(|r| is_soft_correction(r)).count();
    m.native_not_executing_ticks = bodies
        .iter()
        .filter(|r| {
            r.bool("native_accepted") == Some(true) && r.bool("native_executing") == Some(false)
        })
        .count();
    m.forced_write_ticks = bodies
        .iter()
        .filter(|r| r.bool("forced_write") == Some(true))
        .count();
    for r in &recs {
        let reason = body_correction(r)
            .and_then(|c| c.get("reason").and_then(serde_json::Value::as_str))
            .or_else(|| (r.event.ends_with(".correction")).then(|| r.str("reason").unwrap_or("?")));
        if let Some(reason) = reason {
            *m.correction_reasons.entry(reason.to_string()).or_insert(0) += 1;
        }
    }

    let (slides, src, no_contact) = foot_slides(
        &bodies
            .iter()
            .copied()
            .chain(
                recs.iter()
                    .copied()
                    .filter(|r| r.event == "sync.remote.foot" || r.event == "sync.remote.feet"),
            )
            .collect::<Vec<_>>(),
    );
    if let Some(s) = Stats::of(&slides) {
        m.foot_slide_max_m = Some(s.max);
        m.foot_slide_p95_m = Some(s.p95);
    }
    m.foot_contact_source = src;
    m.foot_samples_without_contact = no_contact;

    // Actions: an observer-side instance is failed if it ended cancelled/rejected/timeout, or
    // completed with a vertical landing mismatch over 0.4 m.
    let mut actions: BTreeMap<(String, String), (String, Option<bool>)> = BTreeMap::new();
    for r in recs.iter().filter(|r| r.event.starts_with("action.")) {
        let Some(id) = r
            .str("action_id")
            .map(str::to_string)
            .or_else(|| r.i64("action_id").map(|i| i.to_string()))
        else {
            continue;
        };
        let ty = action_kind(r).to_string();
        let entry = actions
            .entry((r.participant.clone(), id))
            .or_insert((ty, None));
        match r.event.as_str() {
            "action.completed" => {
                let failed = action_vertical_mismatch(r).is_some_and(|d| d > 0.4);
                entry.1 = Some(!failed);
            }
            "action.cancelled" | "action.rejected" | "action.timeout" => entry.1 = Some(false),
            _ => {}
        }
    }
    for (ty, outcome) in actions.values() {
        let t = m.actions_by_type.entry(ty.clone()).or_default();
        t.total += 1;
        match outcome {
            Some(true) => t.completed += 1,
            Some(false) => t.failed += 1,
            None => {}
        }
    }
    m.actions_total = m.actions_by_type.values().map(|t| t.total).sum();
    m.actions_failed = m.actions_by_type.values().map(|t| t.failed).sum();

    // Pipeline latency.
    let mut by_key: BTreeMap<i64, [Option<i64>; 9]> = BTreeMap::new();
    let mut seen = [false; 9];
    for r in &recs {
        let Some(si) = stage_index(&r.event) else {
            continue;
        };
        seen[si] = true;
        let Some(k) = corr_key(r) else { continue };
        let slot = &mut by_key.entry(k).or_insert([None; 9])[si];
        if slot.is_none() {
            *slot = Some(r.t_us);
        }
    }
    m.missing_stages = STAGES
        .iter()
        .zip(seen)
        .filter(|(_, s)| !s)
        .map(|(n, _)| n.to_string())
        .collect();
    for i in 0..8 {
        let lat: Vec<f64> = by_key
            .values()
            .filter_map(|s| Some((s[i + 1]? - s[i]?) as f64 / 1000.0))
            .collect();
        if let Some(ms) = Stats::of(&lat) {
            m.pipeline_latency.push(StageLatency {
                from: STAGES[i].into(),
                to: STAGES[i + 1].into(),
                ms,
            });
        }
    }
    m.end_to_end_ms = Stats::of(
        &by_key
            .values()
            .filter_map(|s| {
                let first = s.iter().flatten().next()?;
                Some((s[8]? - first) as f64 / 1000.0)
            })
            .collect::<Vec<_>>(),
    );
    m
}

pub fn action_vertical_mismatch(r: &Record) -> Option<f64> {
    r.f64("vertical_mismatch_m").or_else(|| {
        let exp = r.vec3("expected_landing")?;
        let act = r.vec3("actual_landing")?;
        Some((exp[2] - act[2]).abs())
    })
}

/// Entities that look like "tracked" entities: anything with body readback or pipeline events.
pub fn tracked_entities(b: &Bundle) -> Vec<String> {
    let mut set = BTreeSet::new();
    for r in &b.records {
        if (is_body_event(&r.event) || stage_index(&r.event).is_some())
            && let Some(e) = r.entity()
        {
            set.insert(e);
        }
    }
    set.into_iter().collect()
}

/// Run-level performance aggregates.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PerfMetrics {
    pub frame_ms: BTreeMap<String, Stats>,
    pub ram_mb_max: BTreeMap<String, f64>,
    pub vram_mb_max: BTreeMap<String, f64>,
    pub tx_bytes_per_s: BTreeMap<String, Stats>,
    pub rx_bytes_per_s: BTreeMap<String, Stats>,
    pub server_tick_overruns: usize,
    pub dropped_records: BTreeMap<String, i64>,
    pub script_errors: usize,
    pub packets_duplicate: usize,
    pub packets_stale: usize,
    pub packets_out_of_order: usize,
}

pub fn perf_metrics(b: &Bundle) -> PerfMetrics {
    let mut p = PerfMetrics::default();
    let mut frames: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut tx: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut rx: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for r in &b.records {
        match r.event.as_str() {
            "frame.stats" => {
                if let Some(v) = r.f64("frame_ms") {
                    frames.entry(r.participant.clone()).or_default().push(v);
                }
                if let Some(v) = r.f64("ram_mb") {
                    let e = p.ram_mb_max.entry(r.participant.clone()).or_insert(0.0);
                    *e = e.max(v);
                }
                if let Some(v) = r.f64("vram_mb") {
                    let e = p.vram_mb_max.entry(r.participant.clone()).or_insert(0.0);
                    *e = e.max(v);
                }
            }
            "net.stats" => {
                if let Some(v) = r.f64("tx_bytes_per_s") {
                    tx.entry(r.participant.clone()).or_default().push(v);
                }
                if let Some(v) = r.f64("rx_bytes_per_s") {
                    rx.entry(r.participant.clone()).or_default().push(v);
                }
            }
            "server.tick_overrun" => p.server_tick_overruns += 1,
            "diag.dropped" | "dropped" => {
                *p.dropped_records.entry(r.participant.clone()).or_insert(0) +=
                    r.i64("count").unwrap_or(1);
            }
            "script.error" => p.script_errors += 1,
            "net.packet" | "sync.remote.receive" => match r.str("rejection_reason") {
                Some("duplicate") => p.packets_duplicate += 1,
                Some("stale") => p.packets_stale += 1,
                Some("out_of_order") => p.packets_out_of_order += 1,
                _ => {}
            },
            _ => {}
        }
    }
    for (part, s) in &b.participant_summaries {
        if let Some(d) = s
            .get("dropped")
            .and_then(serde_json::Value::as_i64)
            .filter(|d| *d > 0)
        {
            let e = p.dropped_records.entry(part.clone()).or_insert(0);
            *e = (*e).max(d);
        }
    }
    p.frame_ms = frames
        .into_iter()
        .filter_map(|(k, v)| Some((k, Stats::of(&v)?)))
        .collect();
    p.tx_bytes_per_s = tx
        .into_iter()
        .filter_map(|(k, v)| Some((k, Stats::of(&v)?)))
        .collect();
    p.rx_bytes_per_s = rx
        .into_iter()
        .filter_map(|(k, v)| Some((k, Stats::of(&v)?)))
        .collect();
    p
}

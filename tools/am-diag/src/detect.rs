//! Offline desync detectors. They re-run Codex's proposed detectors over a recorded bundle so
//! thresholds can be calibrated after the fact without a new game launch. Incidents from the
//! in-game recorder (incidents.jsonl) are kept as they are; these are added with source
//! `offline`.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::bundle::{Bundle, Incident, Record};
use crate::metrics::{
    action_kind, action_vertical_mismatch, heading_error, is_body_event, is_hard_correction,
    is_vehicle_body, position_error,
};

#[derive(Clone, Debug, Serialize)]
pub struct Thresholds {
    pub ped_position_error_m: f64,
    pub ped_heading_error_deg: f64,
    pub sustain_ms: i64,
    pub frozen_target_mps: f64,
    pub frozen_body_mps: f64,
    pub frozen_ms: i64,
    pub vehicle_position_error_m: f64,
    pub foot_slide_m: f64,
    pub vault_mismatch_m: f64,
    pub seat_mismatch_ms: i64,
    pub storm_count: usize,
    pub storm_window_ms: i64,
    pub recovery_mismatch_ms: i64,
    /// Samples further apart than this break a sustained condition (ms).
    pub max_gap_ms: i64,
    /// Smallest target heading change that counts as a turn (deg).
    pub turn_min_deg: f64,
    /// Body crosses the half-turn heading this much later than the target (ms).
    pub turn_delay_ms: i64,
    /// Body crosses the half-turn heading this much earlier than the target (ms).
    pub turn_early_ms: i64,
    /// How long to wait for the body to turn at all (ms).
    pub turn_window_ms: i64,
    /// Target counts as still while it stays within this distance (m).
    pub still_target_m: f64,
    /// Body path while the target is still that counts as a runaway copy (m).
    pub still_target_body_path_m: f64,
    /// Low ankle horizontal travel without height change (m), contact unknown.
    pub low_ankle_slide_m: f64,
    /// Height change of the low ankle that still counts as "kept its height" (m).
    pub low_ankle_height_m: f64,
    /// Actor ankle height separation that means the legs are posed (m).
    pub leg_sep_actor_m: f64,
    /// Observer separation at or below which the copy's legs count as level (m).
    pub leg_sep_observer_m: f64,
    /// Largest time difference between an actor and observer feet sample to compare (ms).
    pub leg_pair_ms: i64,
    /// Growth of the copy's distance from its target during an action that counts as not following it (m).
    pub action_follow_m: f64,
    /// Time after an action completes that still belongs to it (ms).
    pub action_grace_ms: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            ped_position_error_m: 0.50,
            ped_heading_error_deg: 35.0,
            sustain_ms: 300,
            frozen_target_mps: 2.0,
            frozen_body_mps: 0.2,
            frozen_ms: 500,
            vehicle_position_error_m: 1.5,
            foot_slide_m: 0.10,
            vault_mismatch_m: 0.4,
            seat_mismatch_ms: 500,
            storm_count: 3,
            storm_window_ms: 2000,
            recovery_mismatch_ms: 500,
            max_gap_ms: 250,
            turn_min_deg: 60.0,
            turn_delay_ms: 500,
            turn_early_ms: 300,
            turn_window_ms: 5000,
            still_target_m: 0.05,
            still_target_body_path_m: 1.0,
            low_ankle_slide_m: 0.25,
            low_ankle_height_m: 0.01,
            leg_sep_actor_m: 0.15,
            leg_sep_observer_m: 0.05,
            leg_pair_ms: 120,
            action_follow_m: 1.0,
            action_grace_ms: 300,
        }
    }
}

/// Records flagged as intentional discontinuities are excluded from detectors.
fn excluded(r: &Record) -> bool {
    r.bool("teleport").unwrap_or(false)
        || r.bool("loading").unwrap_or(false)
        || r.bool("knockdown").unwrap_or(false)
        || r.bool("ownership_change").unwrap_or(false)
        || r.str("exclude_reason").is_some()
}

/// Scenario-level exclusion windows from `scenario.json` → `exclusions: [{start_us,end_us}]`
/// and markers named `teleport`/`loading` (±1 s).
fn exclusion_windows(b: &Bundle) -> Vec<(i64, i64)> {
    let mut w = Vec::new();
    if let Some(arr) = b.scenario.get("exclusions").and_then(|v| v.as_array()) {
        for e in arr {
            if let (Some(s), Some(t)) = (
                e.get("start_us").and_then(|v| v.as_i64()),
                e.get("end_us").and_then(|v| v.as_i64()),
            ) {
                w.push((s, t));
            }
        }
    }
    for r in b
        .records
        .iter()
        .filter(|r| r.event == "scenario.marker" || (r.stream == "scenario" && r.event == "marker"))
    {
        if r.str("marker")
            .or_else(|| r.str("name"))
            .is_some_and(|m| m.contains("teleport") || m.contains("loading"))
        {
            w.push((r.t_us - 1_000_000, r.t_us + 1_000_000));
        }
    }
    w
}

/// Finds spans where `cond` holds for at least `min_ms`, per (participant, entity).
fn sustained<'a>(
    recs: impl Iterator<Item = &'a Record>,
    min_ms: i64,
    max_gap_ms: i64,
    cond: impl Fn(&Record) -> Option<(bool, f64)>,
) -> Vec<(String, String, i64, i64, f64)> {
    let mut out = Vec::new();
    // key -> (start, last, peak)
    let mut open: BTreeMap<(String, String), (i64, i64, f64)> = BTreeMap::new();
    let flush = |key: (String, String), span: (i64, i64, f64), out: &mut Vec<_>| {
        if (span.1 - span.0) / 1000 >= min_ms {
            out.push((key.0, key.1, span.0, span.1, span.2));
        }
    };
    for r in recs {
        let Some(ent) = r.entity() else { continue };
        let key = (r.participant.clone(), ent);
        let hit = if excluded(r) { None } else { cond(r) };
        let gap_break = open
            .get(&key)
            .is_some_and(|s| (r.t_us - s.1) / 1000 > max_gap_ms);
        if gap_break {
            let s = open.remove(&key).unwrap();
            flush(key.clone(), s, &mut out);
        }
        match hit {
            Some((true, v)) => {
                let e = open.entry(key).or_insert((r.t_us, r.t_us, v));
                e.1 = r.t_us;
                e.2 = e.2.max(v);
            }
            _ => {
                if let Some(s) = open.remove(&key) {
                    flush(key, s, &mut out);
                }
            }
        }
    }
    for (k, s) in open {
        flush(k, s, &mut out);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn mk(det: &str, p: String, e: String, s: i64, t: i64, v: f64, th: f64, d: String) -> Incident {
    Incident {
        detector: det.into(),
        participant: p,
        entity: Some(e),
        start_us: s,
        end_us: t,
        value: Some(v),
        threshold: Some(th),
        details: d,
        source: "offline",
        evidence: "measured",
    }
}

pub fn detect(b: &Bundle, th: &Thresholds) -> Vec<Incident> {
    let mut out = Vec::new();
    let peds = || b.records.iter().filter(|r| r.event == "sync.remote.body");
    let vehs = || b.records.iter().filter(|r| is_vehicle_body(&r.event));

    for (p, e, s, t, v) in sustained(peds(), th.sustain_ms, th.max_gap_ms, |r| {
        let err = position_error(r)?;
        Some((err > th.ped_position_error_m, err))
    }) {
        out.push(mk(
            "ped_position_error",
            p,
            e,
            s,
            t,
            v,
            th.ped_position_error_m,
            format!("peak {v:.2} m"),
        ));
    }
    for (p, e, s, t, v) in sustained(peds(), th.sustain_ms, th.max_gap_ms, |r| {
        let err = heading_error(r)?;
        Some((err > th.ped_heading_error_deg, err))
    }) {
        out.push(mk(
            "ped_heading_error",
            p,
            e,
            s,
            t,
            v,
            th.ped_heading_error_deg,
            format!("peak {v:.1}°"),
        ));
    }
    for (p, e, s, t, v) in sustained(peds(), th.frozen_ms, th.max_gap_ms, |r| {
        let net = r.get_f64(&americasm_diagschema::f::NETWORK_SPEED)?;
        let eng = r.get_f64(&americasm_diagschema::f::ENGINE_SPEED)?;
        Some((net >= th.frozen_target_mps && eng < th.frozen_body_mps, net))
    }) {
        out.push(mk(
            "ped_frozen",
            p,
            e,
            s,
            t,
            v,
            th.frozen_target_mps,
            format!("target moving {v:.1} m/s, body stopped"),
        ));
    }
    for (p, e, s, t, v) in sustained(peds(), 150, th.max_gap_ms, |r| {
        // Backstep: body velocity points against the target direction.
        let tv = r.get_vec3(&americasm_diagschema::f::TARGET_VEL)?;
        let bv = r.get_vec3(&americasm_diagschema::f::BODY_VEL)?;
        let ts = (tv[0] * tv[0] + tv[1] * tv[1]).sqrt();
        let bs = (bv[0] * bv[0] + bv[1] * bv[1]).sqrt();
        if ts < 0.5 || bs < 0.3 {
            return Some((false, 0.0));
        }
        let cos = (tv[0] * bv[0] + tv[1] * bv[1]) / (ts * bs);
        Some((cos < -0.2, cos))
    }) {
        out.push(mk(
            "ped_backstep",
            p,
            e,
            s,
            t,
            v,
            -0.2,
            "body moved against target direction".into(),
        ));
    }
    for (p, e, s, t, v) in sustained(vehs(), th.sustain_ms, th.max_gap_ms, |r| {
        let err = position_error(r)?;
        Some((err > th.vehicle_position_error_m, err))
    }) {
        out.push(mk(
            "vehicle_position_error",
            p,
            e,
            s,
            t,
            v,
            th.vehicle_position_error_m,
            format!("peak {v:.2} m"),
        ));
    }
    for (p, e, s, t, v) in sustained(
        b.records.iter().filter(|r| {
            r.event.starts_with("seat.")
                || r.event == "sync.vehicle.seat"
                || r.event == "sync.remote.seat"
        }),
        th.seat_mismatch_ms,
        th.max_gap_ms.max(1000),
        |r| {
            let a = r.get_i64(&americasm_diagschema::f::PROTOCOL_SEAT)?;
            let ph = r.get_i64(&americasm_diagschema::f::PHYSICAL_SEAT)?;
            Some((a != ph, ph as f64))
        },
    ) {
        out.push(mk(
            "seat_mismatch",
            p,
            e,
            s,
            t,
            v,
            0.0,
            "authoritative and physical seat disagree".into(),
        ));
    }
    for (p, e, s, t, v) in sustained(
        b.records
            .iter()
            .filter(|r| r.event == "sync.remote.body" || r.event == "gameplay.health"),
        th.recovery_mismatch_ms,
        th.max_gap_ms.max(1000),
        |r| {
            let alive = r
                .bool("alive")
                .or_else(|| r.f64("health").map(|h| h > 0.0))?;
            let downed = r.bool("downed")?;
            Some((alive && downed, 1.0))
        },
    ) {
        out.push(mk(
            "recovery_mismatch",
            p,
            e,
            s,
            t,
            v,
            0.0,
            "alive but still downed".into(),
        ));
    }

    // Foot sliding: reported per-step drift.
    for r in b.records.iter().filter(|r| {
        is_body_event(&r.event) || r.event == "sync.remote.foot" || r.event == "sync.remote.feet"
    }) {
        if excluded(r) {
            continue;
        }
        if let (Some(v), Some(e)) = (r.f64("foot_slide_m"), r.entity())
            && v > th.foot_slide_m
        {
            out.push(mk(
                "foot_sliding",
                r.participant.clone(),
                e,
                r.t_us,
                r.t_us,
                v,
                th.foot_slide_m,
                format!("planted foot drifted {:.0} cm", v * 100.0),
            ));
        }
    }

    // Foot sliding measured from foot positions while the foot is planted. A span is one
    // observer's, entity instance's and side's consecutive planted samples; positions without
    // contact information never open one.
    for side in americasm_diagschema::Side::BOTH {
        use crate::schema::{Contact, contact, foot_pos};
        type Key = (String, String, Option<i64>);
        // key -> (anchor, start, drift, native)
        let mut open: BTreeMap<Key, ([f64; 3], i64, f64, bool)> = BTreeMap::new();
        let close =
            |out: &mut Vec<Incident>, key: Key, end: i64, span: ([f64; 3], i64, f64, bool)| {
                let (_, start, drift, native) = span;
                if drift > th.foot_slide_m {
                    let mut i = mk(
                        "foot_sliding",
                        key.0,
                        key.1,
                        start,
                        end,
                        drift,
                        th.foot_slide_m,
                        format!(
                            "{} foot drifted {:.0} cm while planted ({})",
                            side.as_str(),
                            drift * 100.0,
                            if native {
                                "native contact"
                            } else {
                                "estimated contact, unconfirmed"
                            }
                        ),
                    );
                    if !native {
                        i.evidence = "estimated";
                    }
                    out.push(i);
                }
            };
        for r in b
            .records
            .iter()
            .filter(|r| r.event == "sync.remote.body" || r.event == "sync.remote.feet")
        {
            let (Some(p), Some(e)) = (foot_pos(r, side), r.entity()) else {
                continue;
            };
            let c = contact(r, side);
            let key = (r.participant.clone(), e, r.instance());
            if c.planted() == Some(true) && !excluded(r) {
                let s = open.entry(key).or_insert((p, r.t_us, 0.0, true));
                let d = ((p[0] - s.0[0]).powi(2) + (p[1] - s.0[1]).powi(2)).sqrt();
                s.2 = s.2.max(d);
                s.3 &= matches!(c, Contact::Native(_));
            } else if let Some(span) = open.remove(&key) {
                close(&mut out, key, r.t_us, span);
            }
        }
        // Spans still planted at the end of the recording count too.
        for (key, span) in std::mem::take(&mut open) {
            let end = span.1;
            close(&mut out, key, end, span);
        }
    }

    // Actions: failed vaults and requested clips that never started.
    let mut started: BTreeMap<(String, String), bool> = BTreeMap::new();
    for r in b
        .records
        .iter()
        .filter(|r| r.event.starts_with("action.") || r.event.starts_with("anim."))
    {
        let Some(e) = r.entity() else { continue };
        if r.event == "action.completed"
            && let Some(d) = action_vertical_mismatch(r)
            && d > th.vault_mismatch_m
        {
            out.push(mk(
                "vault_failed",
                r.participant.clone(),
                e.clone(),
                r.t_us,
                r.t_us,
                d,
                th.vault_mismatch_m,
                format!("{} ended {:.2} m off vertically", action_kind(r), d),
            ));
        }
        if let Some(clip) = r.str("clip") {
            let k = (r.participant.clone(), format!("{e}|{clip}"));
            match r.event.as_str() {
                "anim.requested" => {
                    started.entry(k).or_insert(false);
                }
                "anim.active" | "anim.started" => {
                    started.insert(k, true);
                }
                _ => {}
            }
        }
    }
    for ((p, k), ok) in started {
        if !ok {
            let (e, clip) = k.split_once('|').unwrap();
            let t = b
                .records
                .iter()
                .find(|r| {
                    r.event == "anim.requested" && r.str("clip") == Some(clip) && r.participant == p
                })
                .map(|r| r.t_us)
                .unwrap_or(0);
            out.push(mk(
                "animation_missing",
                p,
                e.to_string(),
                t,
                t,
                0.0,
                0.0,
                format!("clip {clip} never became active"),
            ));
        }
    }

    // Correction storms.
    let mut corr: BTreeMap<(String, String), Vec<i64>> = BTreeMap::new();
    for r in b
        .records
        .iter()
        .filter(|r| is_hard_correction(r) && !excluded(r))
    {
        if let Some(e) = r.entity() {
            corr.entry((r.participant.clone(), e))
                .or_default()
                .push(r.t_us);
        }
    }
    for ((p, e), ts) in corr {
        let mut i = 0;
        while i + th.storm_count <= ts.len() {
            let j = i + th.storm_count - 1;
            if (ts[j] - ts[i]) / 1000 <= th.storm_window_ms {
                out.push(mk(
                    "correction_storm",
                    p.clone(),
                    e.clone(),
                    ts[i],
                    ts[j],
                    th.storm_count as f64,
                    th.storm_count as f64,
                    format!(
                        "{} hard corrections in {} ms",
                        th.storm_count,
                        (ts[j] - ts[i]) / 1000
                    ),
                ));
                i = j + 1;
            } else {
                i += 1;
            }
        }
    }

    // Duplicate and ghost entities from lifecycle events.
    let mut alive: BTreeMap<(String, String, i64), Vec<i64>> = BTreeMap::new();
    for r in b.records.iter().filter(|r| r.event.starts_with("entity.")) {
        let Some(e) = r.entity() else { continue };
        let generation = r.get_i64(&americasm_diagschema::f::GENERATION).unwrap_or(0);
        let k = (r.participant.clone(), e.clone(), generation);
        let inst = r.instance().unwrap_or(0);
        match r.event.as_str() {
            "entity.spawned" | "entity.adopted" | "entity.recreated" => {
                let v = alive.entry(k).or_default();
                v.push(inst);
                if v.len() > 1 {
                    out.push(mk(
                        "duplicate_entity",
                        r.participant.clone(),
                        e,
                        r.t_us,
                        r.t_us,
                        v.len() as f64,
                        1.0,
                        format!("{} physical bodies for generation {generation}", v.len()),
                    ));
                }
            }
            "entity.destroyed" => {
                if let Some(v) = alive.get_mut(&k) {
                    v.retain(|i| *i != inst);
                    if r.instance().is_none() {
                        v.pop();
                    }
                }
            }
            "entity.ghost" => {
                out.push(mk(
                    "ghost_entity",
                    r.participant.clone(),
                    e,
                    r.t_us,
                    r.t_us,
                    1.0,
                    0.0,
                    "body remained after retirement fence".into(),
                ));
            }
            _ => {}
        }
    }

    // Stale state: an applied revision older than one already applied.
    let mut last_rev: BTreeMap<(String, String, String), i64> = BTreeMap::new();
    for r in b.records.iter().filter(|r| r.i64("revision").is_some()) {
        let Some(e) = r.entity() else { continue };
        let key_name = r.str("key").unwrap_or(&r.event).to_string();
        let rev = r.i64("revision").unwrap();
        let k = (r.participant.clone(), e.clone(), key_name.clone());
        if let Some(prev) = last_rev.get(&k)
            && rev < *prev
        {
            out.push(mk(
                "stale_state",
                r.participant.clone(),
                e,
                r.t_us,
                r.t_us,
                rev as f64,
                *prev as f64,
                format!("{key_name}: revision {rev} replaced {prev}"),
            ));
            continue;
        }
        last_rev.insert(k, rev);
    }

    // Authority conflict: two owners accepted for the same entity+epoch.
    let mut owners: BTreeMap<(String, i64), (String, i64)> = BTreeMap::new();
    for r in b.records.iter().filter(|r| {
        r.event == "entity.owner_changed"
            || r.event == "vehicle.handoff.completed"
            || r.event == "ownership.completed"
            || r.event == "ownership.accepted"
    }) {
        let (Some(e), Some(epoch)) = (r.entity(), r.i64("ownership_epoch")) else {
            continue;
        };
        let owner = r
            .fields
            .get("owner_id")
            .map(|v| v.to_string())
            .unwrap_or_default();
        match owners.get(&(e.clone(), epoch)) {
            Some((o, _)) if *o != owner => {
                out.push(mk(
                    "authority_conflict",
                    r.participant.clone(),
                    e,
                    r.t_us,
                    r.t_us,
                    epoch as f64,
                    0.0,
                    format!("epoch {epoch}: owners {o} and {owner}"),
                ));
            }
            _ => {
                owners.insert((e, epoch), (owner, r.t_us));
            }
        }
    }

    // Scope leak: an entity visible to a participant in a different routing bucket.
    let mut bucket_of: BTreeMap<String, i64> = BTreeMap::new();
    for r in &b.records {
        if r.event == "routing.bucket" || (r.stream == "scenario" && r.event == "state") {
            if let Some(bk) = r.i64("routing_bucket").or_else(|| r.i64("bucket")) {
                bucket_of.insert(r.participant.clone(), bk);
            }
            continue;
        }
        if r.event == "entity.scope_enter"
            && let (Some(mine), Some(theirs), Some(e)) = (
                bucket_of.get(&r.participant),
                r.i64("routing_bucket"),
                r.entity(),
            )
            && *mine != theirs
        {
            out.push(mk(
                "scope_leak",
                r.participant.clone(),
                e,
                r.t_us,
                r.t_us,
                theirs as f64,
                *mine as f64,
                format!("entity in bucket {theirs} visible from bucket {mine}"),
            ));
        }
    }

    let ex = exclusion_windows(b);
    out.retain(|i| !ex.iter().any(|(s, t)| i.start_us <= *t && i.end_us >= *s));
    out.sort_by_key(|i| i.start_us);
    out
}

/// Recorder incidents plus offline ones, without obvious duplicates (same detector+entity+overlap).
pub fn merged_incidents(b: &Bundle, th: &Thresholds) -> Vec<Incident> {
    let mut all = b.incidents.clone();
    for i in detect(b, th)
        .into_iter()
        .chain(crate::motion::detect(b, th))
    {
        let dup = all.iter().any(|j| {
            j.detector == i.detector
                && j.entity == i.entity
                && j.start_us <= i.end_us + 100_000
                && i.start_us <= j.end_us + 100_000
        });
        if !dup {
            all.push(i);
        }
    }
    all.sort_by_key(|i| i.start_us);
    all
}

/// Human description of every detector (for `am-diag detectors` and the report).
pub fn describe(th: &Thresholds) -> String {
    let rows = [
        (
            "ped_position_error",
            format!(
                "remote player body > {} m from its target for {} ms",
                th.ped_position_error_m, th.sustain_ms
            ),
        ),
        (
            "ped_heading_error",
            format!(
                "body heading > {}° from target for {} ms",
                th.ped_heading_error_deg, th.sustain_ms
            ),
        ),
        (
            "ped_frozen",
            format!(
                "target moving > {} m/s but body < {} m/s for {} ms",
                th.frozen_target_mps, th.frozen_body_mps, th.frozen_ms
            ),
        ),
        (
            "ped_backstep",
            "body moves against the target direction for 150 ms".to_string(),
        ),
        (
            "foot_sliding",
            format!(
                "planted foot drifts > {} cm (native contact: measured; estimate: unconfirmed); without contact data, a low ankle moving > {} cm within {} mm of its height is reported as estimated",
                th.foot_slide_m * 100.0,
                th.low_ankle_slide_m * 100.0,
                th.low_ankle_height_m * 1000.0
            ),
        ),
        (
            "turn_delay / turn_early",
            format!(
                "target turns >= {}°: body crosses the half-turn heading > {} ms after (or > {} ms before) the target",
                th.turn_min_deg, th.turn_delay_ms, th.turn_early_ms
            ),
        ),
        (
            "moving_while_target_still",
            format!(
                "body travels >= {} m while the target stays within {} m",
                th.still_target_body_path_m, th.still_target_m
            ),
        ),
        (
            "leg_pose_mismatch",
            format!(
                "actor ankles >= {} cm apart in height while the observer copy's are <= {} cm (paired within {} ms)",
                th.leg_sep_actor_m * 100.0,
                th.leg_sep_observer_m * 100.0,
                th.leg_pair_ms
            ),
        ),
        (
            "action_follow_error",
            format!(
                "copy's distance from its target grows >= {} m during an observer action window (+{} ms)",
                th.action_follow_m, th.action_grace_ms
            ),
        ),
        (
            "vault_failed",
            format!(
                "action ends with > {} m vertical mismatch",
                th.vault_mismatch_m
            ),
        ),
        (
            "animation_missing",
            "requested clip never becomes active".to_string(),
        ),
        (
            "vehicle_position_error",
            format!(
                "vehicle body > {} m from target for {} ms",
                th.vehicle_position_error_m, th.sustain_ms
            ),
        ),
        (
            "seat_mismatch",
            format!(
                "authoritative and physical seat disagree for {} ms",
                th.seat_mismatch_ms
            ),
        ),
        (
            "duplicate_entity",
            "several physical bodies for one identity+generation".to_string(),
        ),
        (
            "ghost_entity",
            "body remains after its retirement fence".to_string(),
        ),
        (
            "authority_conflict",
            "two owners accepted for one ownership epoch".to_string(),
        ),
        (
            "stale_state",
            "an older revision replaced a newer one".to_string(),
        ),
        (
            "scope_leak",
            "entity visible across different routing buckets".to_string(),
        ),
        (
            "recovery_mismatch",
            format!(
                "alive player still downed for {} ms",
                th.recovery_mismatch_ms
            ),
        ),
        (
            "correction_storm",
            format!(
                "{} hard corrections within {} ms",
                th.storm_count, th.storm_window_ms
            ),
        ),
    ];
    let mut s = String::new();
    for (n, d) in rows {
        s.push_str(&format!("{n:<24} {d}\n"));
    }
    s.push_str("\nExcluded: records flagged teleport/loading/knockdown/ownership_change/exclude_reason,\nscenario.json exclusions, and ±1 s around teleport/loading markers.\n");
    s
}

/// What one detector needs before its silence means anything.
pub struct Requirement {
    pub detector: &'static str,
    /// Rows the detector reads. No such rows = not applicable (nothing of that kind happened).
    pub events: fn(&str) -> bool,
    /// Every group must be present on the same row; a group is satisfied by any one field.
    pub groups: &'static [&'static [americasm_diagschema::Field]],
}

fn ped_body(e: &str) -> bool {
    americasm_diagschema::PED_BODY_EVENTS.contains(&e)
}
fn veh_body(e: &str) -> bool {
    americasm_diagschema::VEHICLE_BODY_EVENTS.contains(&e)
}
fn feet_ev(e: &str) -> bool {
    americasm_diagschema::FEET_EVENTS.contains(&e)
}
fn seat_ev(e: &str) -> bool {
    e.starts_with("seat.") || e == "sync.vehicle.seat" || e == "sync.remote.seat"
}
fn life_ev(e: &str) -> bool {
    matches!(e, "entity.spawned" | "entity.adopted" | "entity.recreated")
}
fn owner_ev(e: &str) -> bool {
    matches!(
        e,
        "entity.owner_changed"
            | "vehicle.handoff.completed"
            | "ownership.completed"
            | "ownership.accepted"
    )
}

/// Per-detector input declarations (field ids from americasm-diagschema).
pub const REQUIREMENTS: &[Requirement] = {
    use americasm_diagschema::f::*;
    &[
        Requirement {
            detector: "ped_position_error",
            events: ped_body,
            groups: &[&[POSITION_ERROR, TARGET_POS]],
        },
        Requirement {
            detector: "ped_heading_error",
            events: ped_body,
            groups: &[&[HEADING_ERROR]],
        },
        Requirement {
            detector: "ped_frozen",
            events: ped_body,
            groups: &[&[NETWORK_SPEED], &[ENGINE_SPEED]],
        },
        Requirement {
            detector: "ped_backstep",
            events: ped_body,
            groups: &[&[TARGET_VEL], &[BODY_VEL]],
        },
        Requirement {
            detector: "foot_sliding",
            events: feet_ev,
            groups: &[
                &[LEFT_FOOT_POS, RIGHT_FOOT_POS, FOOT_SLIDE],
                &[
                    LEFT_CONTACT,
                    RIGHT_CONTACT,
                    LEFT_CONTACT_EST,
                    RIGHT_CONTACT_EST,
                    LEFT_CONTACT_PROB,
                    RIGHT_CONTACT_PROB,
                    FOOT_SLIDE,
                ],
            ],
        },
        Requirement {
            detector: "vehicle_position_error",
            events: veh_body,
            groups: &[&[POSITION_ERROR, TARGET_POS]],
        },
        Requirement {
            detector: "seat_mismatch",
            events: seat_ev,
            groups: &[&[PROTOCOL_SEAT], &[PHYSICAL_SEAT]],
        },
        Requirement {
            detector: "duplicate_entity",
            events: life_ev,
            groups: &[&[INSTANCE], &[GENERATION]],
        },
        Requirement {
            detector: "authority_conflict",
            events: owner_ev,
            groups: &[&[OWNERSHIP_EPOCH], &[OWNER_ID]],
        },
    ]
};

#[derive(Clone, Debug, serde::Serialize)]
pub struct Coverage {
    pub detector: &'static str,
    /// PASS (inputs present), MISSING_DATA (rows exist but inputs do not) or
    /// `NOT_APPLICABLE` (no rows of that kind in the run).
    pub status: &'static str,
    pub rows: usize,
    pub rows_with_inputs: usize,
    /// Field ids of the groups that were never satisfied.
    pub missing: Vec<&'static str>,
}

pub fn coverage(b: &Bundle) -> Vec<Coverage> {
    REQUIREMENTS
        .iter()
        .map(|req| {
            let rows: Vec<&Record> = b
                .records
                .iter()
                .filter(|r| (req.events)(&r.event))
                .collect();
            let ok = |r: &Record, g: &[americasm_diagschema::Field]| {
                g.iter().any(|f| {
                    f.spellings
                        .iter()
                        .any(|k| r.fields.get(*k).is_some_and(|v| !v.is_null()))
                })
            };
            let with = rows
                .iter()
                .filter(|r| req.groups.iter().all(|g| ok(r, g)))
                .count();
            let missing: Vec<&'static str> = req
                .groups
                .iter()
                .filter(|g| !rows.iter().any(|r| ok(r, g)))
                .map(|g| g[0].id)
                .collect();
            Coverage {
                detector: req.detector,
                status: if rows.is_empty() {
                    "NOT_APPLICABLE"
                } else if with == 0 {
                    "MISSING_DATA"
                } else {
                    "PASS"
                },
                rows: rows.len(),
                rows_with_inputs: with,
                missing,
            }
        })
        .collect()
}

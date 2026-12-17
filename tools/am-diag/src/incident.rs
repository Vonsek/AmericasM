//! Incident records (`am-diag.incident/1`) with stage attribution.
//!
//! For a movement incident the walk takes the worst receiver body sample in the incident,
//! follows that update back through the chain (receiver → server publish bridge → sender, see
//! [`crate::chain`]) and compares every stage with what it should hold. The first stage that
//! is off, and stays off where the copy is drawn, is the first divergent stage. A stage that
//! was not recorded before it makes the attribution INCONCLUSIVE, never clean.
//!
//! Findings are split: `confirmed` only when every hop up to and including the divergent one
//! was joined exactly (or derived from exact joins) on measured values; anything resting on a
//! time-window join, an estimate or a correlation is a `hypothesis` with a confidence.

use serde::Serialize;
use serde_json::{Value, json};

use americasm_diagschema::{self as ds, Verdict, f};

use crate::bundle::{Bundle, Incident, Record};
use crate::chain::{Chain, Corr, EntityIndex, chain_for, stage_by_n, truth_at};
use crate::metrics::{body_pos, heading_error, position_error};
use crate::summary::round3;

pub const INCIDENT_SCHEMA: &str = "am-diag.incident/1";

#[derive(Clone, Debug, Serialize)]
pub struct StageRef {
    pub index: u8,
    pub name: &'static str,
    pub category: &'static str,
    pub corr: Corr,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageEval {
    pub index: u8,
    pub name: &'static str,
    /// `ok`, `divergent`, `missing`, `not_observable` (no probe exists) or `not_compared`.
    pub status: &'static str,
    pub error_m: Option<f64>,
    pub tolerance_m: Option<f64>,
    /// Time since the sender sample (ms), when both are on the chain.
    pub latency_ms: Option<f64>,
    pub corr: Corr,
    pub basis: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub stage: Option<u8>,
    pub category: &'static str,
    pub claim: String,
    pub rule: &'static str,
    pub confidence: f64,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct RootCause {
    pub confirmed: Vec<Finding>,
    pub hypotheses: Vec<Finding>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EvidenceRef {
    pub participant: String,
    pub stream: String,
    pub rec_first: Option<i64>,
    pub rec_last: Option<i64>,
    pub mono_first_us: i64,
    pub mono_last_us: i64,
    pub records: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct IncidentRecord {
    pub schema: &'static str,
    pub schema_version: &'static str,
    pub incident_id: String,
    pub detector: String,
    pub severity: &'static str,
    pub category: &'static str,
    /// The incident's own result: FAIL on measured/exact evidence, INCONCLUSIVE otherwise.
    pub verdict: &'static str,
    /// Result of the stage attribution alone (MISSING_DATA when no chain could be built).
    pub attribution: &'static str,
    pub affected_entity: Option<String>,
    pub affected_clients: Vec<String>,
    pub start_s: f64,
    pub duration_ms: f64,
    pub first_divergent_stage: Option<StageRef>,
    pub last_verified_stage: Option<StageRef>,
    pub missing_stages: Vec<u8>,
    pub absorbed: Vec<String>,
    pub weakest_join: Corr,
    pub per_stage: Vec<StageEval>,
    pub expected: Value,
    pub observed: Value,
    pub error_magnitude: Value,
    pub suspected_root_cause: RootCause,
    pub confidence: f64,
    pub source_file: Option<&'static str>,
    pub source_function: Option<&'static str>,
    pub evidence: Vec<EvidenceRef>,
    pub evidence_kind: String,
    pub reproduction: Value,
    pub recommended_regression_test: Value,
    pub verification_status: &'static str,
    pub details: String,
}

/// FNV-1a 64: stable id without dependencies.
fn fnv(parts: &[&str]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.as_bytes().iter().chain([&0u8]) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("inc-{:012x}", h & 0xffff_ffff_ffff)
}

fn severity(det: &str) -> &'static str {
    match det {
        "ped_heading_error" | "ped_backstep" | "foot_sliding" | "animation_missing" => "P1",
        d if d.starts_with("frame") || d.starts_with("script") || d.starts_with("perf") => "P2",
        _ => "P0",
    }
}

/// Category when no stage could be attributed (crate CATEGORIES spelling).
fn fallback_category(det: &str) -> &'static str {
    match det {
        "duplicate_entity" | "ghost_entity" => "STREAMING",
        "authority_conflict" => "ENTITY_OWNERSHIP",
        "stale_state" | "scope_leak" => "SERVER_AUTHORITY",
        "seat_mismatch" => "REMOTE_APPLICATION",
        "vault_failed" | "animation_missing" => "NATIVE_TASK",
        "foot_sliding" | "leg_pose_mismatch" | "action_follow_error" => "ANIMATION",
        "recovery_mismatch" => "REMOTE_APPLICATION",
        "correction_storm" => "RECONCILIATION",
        d if d.starts_with("script") => "RESOURCE_SCRIPT",
        _ => "UNKNOWN",
    }
}

/// Code where a stage happens (hint; Codex's integration boundaries).
fn code_for(n: u8) -> (Option<&'static str>, Option<&'static str>) {
    match n {
        1..=4 => (
            Some("crates/americasm-client-asi/src/runtime.rs"),
            Some("prepare_local_frame"),
        ),
        5 | 6 => (
            Some("crates/americasm-proto/src/client.rs"),
            Some("ClientTransport::send_local_state"),
        ),
        7..=9 => (
            Some("apps/americasm-server/src"),
            Some("handle_local_state_packet"),
        ),
        10 | 11 => (
            Some("apps/americasm-server/src"),
            Some("broadcast_snapshots_and_vehicles"),
        ),
        12 | 13 => (
            Some("crates/americasm-proto/src/codec.rs"),
            Some("decode_compact_player_state"),
        ),
        14 => (
            Some("crates/americasm-proto/src/interp.rs"),
            Some("RemotePlayer::push_snapshot_at_tick"),
        ),
        15 | 16 => (
            Some("crates/americasm-proto/src/interp.rs"),
            Some("RemotePlayer::sample_on_timeline"),
        ),
        17 => (
            Some("crates/americasm-client-asi/src/world_sync.rs"),
            Some("absorb_correction"),
        ),
        18..=22 => (
            Some("crates/americasm-client-asi/src/world_sync.rs"),
            Some("sync_remote_peds"),
        ),
        23 | 24 => (
            Some("crates/americasm-client-asi/src/world_sync.rs"),
            Some("trace_body_frame"),
        ),
        _ => (None, None),
    }
}

fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Per-hop tolerance (m) against the sender value. Start values; calibrate from healthy runs.
fn tolerance(n: u8) -> f64 {
    match n {
        4..=9 => 0.01,
        11 => 0.05,
        12 | 13 => 0.05,
        15 | 16 => 0.15,
        _ => 0.0,
    }
}

fn sref(n: u8, corr: Corr) -> StageRef {
    let s = stage_by_n(n);
    StageRef {
        index: n,
        name: s.id,
        category: s.category,
        corr,
    }
}

struct Walk {
    per_stage: Vec<StageEval>,
    first: Option<(u8, Corr)>,
    last_ok: Option<(u8, Corr)>,
    missing_before: Vec<u8>,
    absorbed: Vec<String>,
    weakest: Corr,
    expected: Value,
    observed: Value,
}

fn pos_of(r: &Record) -> Option<[f64; 3]> {
    r.vec3("pos").or_else(|| r.get_vec3(&f::TARGET_POS))
}

fn walk(
    b: &Bundle,
    ix: &EntityIndex<'_>,
    chain: &Chain<'_>,
    anchor: &Record,
    body_tol: f64,
    heading: bool,
) -> Walk {
    let truth = chain.rec(4).or(chain.rec(6)).and_then(pos_of);
    let t_src = chain.rec(4).or(chain.rec(6)).map(|r| r.t_us);
    let mut per = Vec::new();
    let mut eval =
        |n: u8, err: Option<f64>, tol: Option<f64>, status_override: Option<&'static str>| {
            let link = chain.link(n);
            let rec = link.and_then(|l| l.rec);
            let status = match (status_override, rec, err, tol) {
                (Some(s), _, _, _) => s,
                (None, None, _, _) if stage_by_n(n).events.is_empty() => "not_observable",
                (None, None, _, _) => "missing",
                (None, Some(_), Some(e), Some(t)) if e > t => "divergent",
                (None, Some(_), Some(_), Some(_)) => "ok",
                _ => "not_compared",
            };
            per.push(StageEval {
                index: n,
                name: stage_by_n(n).id,
                status,
                error_m: err.map(round3),
                tolerance_m: tol,
                latency_ms: rec
                    .zip(t_src)
                    .map(|(r, t)| round3((r.t_us - t) as f64 / 1000.0)),
                corr: link.map(|l| l.corr).unwrap_or(Corr::None),
                basis: link.map(|l| l.basis).unwrap_or("-"),
            });
        };

    let sender_yaw = chain.rec(4).or(chain.rec(6)).and_then(|r| r.f64("yaw_rad"));
    for n in [4u8, 6, 7, 9, 11, 12] {
        let rec = chain.rec(n);
        if heading {
            // Heading incidents compare yaw (degrees) instead of position.
            let err = rec
                .and_then(|r| r.f64("yaw_rad"))
                .zip(sender_yaw)
                .map(|(a, t)| crate::metrics::wrap_deg((a - t).to_degrees()));
            eval(n, err, Some(2.0), None);
            continue;
        }
        // Server publication may resample the state forward by `resample_age_ms`.
        let expect = truth.map(|t| {
            match (
                n,
                rec.and_then(|r| r.f64("resample_age_ms")),
                chain.rec(4).or(chain.rec(6)).and_then(|r| r.vec3("vel")),
            ) {
                (11 | 12, Some(age), Some(v)) => [0, 1, 2].map(|j| t[j] + v[j] * age / 1000.0),
                _ => t,
            }
        });
        let err = rec.and_then(pos_of).zip(expect).map(|(p, t)| dist(p, t));
        let override_ = if n == 9
            && chain
                .rec(9)
                .is_some_and(|r| r.event == "sync.server.reject")
        {
            Some("divergent")
        } else {
            None
        };
        eval(n, err, Some(tolerance(n)), override_);
    }
    // Interpolation: rendered target vs the network truth at the render time.
    let interp = chain.rec(15);
    let target = interp
        .and_then(|r| r.get_vec3(&f::TARGET_POS))
        .or_else(|| anchor.get_vec3(&f::TARGET_POS));
    let render_ms = interp.and_then(|r| {
        r.f64("render_ms")
            .or_else(|| r.f64("render_server_time_ms"))
    });
    let truth_render = render_ms.and_then(|t| truth_at(b, ix, t));
    if heading {
        eval(15, None, None, None);
    } else {
        eval(
            15,
            target
                .zip(truth_render.map(|t| t.0))
                .map(|(a, t)| dist(a, t)),
            Some(tolerance(15)),
            None,
        );
    }
    eval(18, None, None, None);
    // Native task flags on the anchor body row.
    let accepted = anchor.bool("native_accepted");
    let executing = anchor.bool("native_executing");
    eval(
        20,
        None,
        None,
        Some(match accepted {
            Some(true) => "ok",
            Some(false) => "divergent",
            None => "missing",
        }),
    );
    eval(
        21,
        None,
        None,
        Some(match (accepted, executing) {
            (_, Some(true)) => "ok",
            (Some(true), Some(false)) => "divergent",
            _ => "missing",
        }),
    );
    if heading {
        eval(22, heading_error(anchor), Some(body_tol), None);
    } else {
        eval(22, position_error(anchor), Some(body_tol), None);
    }

    // Fix up statuses for stages that had no link at all (recorded as missing above).
    let mut first = None;
    let mut last_ok = None;
    let mut missing_before = Vec::new();
    let mut absorbed = Vec::new();
    let mut weakest = Corr::Exact;
    for (i, s) in per.iter().enumerate() {
        if first.is_some() {
            break;
        }
        weakest = weakest.weaker(s.corr);
        match s.status {
            "ok" => last_ok = Some((s.index, s.corr)),
            "missing" | "not_observable" => missing_before.push(s.index),
            "divergent" => {
                // Root only if the error is still there where the copy is drawn.
                let persists = per[i + 1..]
                    .iter()
                    .filter(|d| d.error_m.is_some())
                    .all(|d| d.status != "ok" || d.index == 22);
                let heals_before_render = per[i + 1..]
                    .iter()
                    .any(|d| d.index <= 15 && d.error_m.is_some() && d.status == "ok");
                if persists && !heals_before_render {
                    first = Some((s.index, s.corr));
                } else {
                    absorbed.push(format!(
                        "stage {} {} diverged but was absorbed downstream",
                        s.index, s.name
                    ));
                }
            }
            _ => {}
        }
    }
    // Only stages after the last verified one count as gaps before the divergence.
    if let Some((lv, _)) = last_ok {
        missing_before.retain(|n| *n > lv);
    }
    let expected = json!({
        "sender_pos": truth,
        "rendered_target": target,
        "network_truth_at_render": truth_render.map(|t| t.0),
    });
    let observed = json!({
        "body_pos": body_pos(anchor),
        "position_error_m": position_error(anchor).map(round3),
        "heading_error_deg": heading_error(anchor).map(round3),
        "native_accepted": accepted,
        "native_executing": executing,
        "command": anchor.str("command"),
    });
    Walk {
        per_stage: per,
        first,
        last_ok,
        missing_before,
        absorbed,
        weakest,
        expected,
        observed,
    }
}

fn evidence_refs(b: &Bundle, entity: Option<&str>, s: i64, e: i64) -> Vec<EvidenceRef> {
    use std::collections::BTreeMap;
    let mut m: BTreeMap<(String, String), EvidenceRef> = BTreeMap::new();
    for r in b.records.iter().filter(|r| r.t_us >= s && r.t_us <= e) {
        if entity.is_some_and(|en| r.entity().as_deref() != Some(en)) {
            continue;
        }
        let rec = r.i64("rec");
        let x = m
            .entry((r.participant.clone(), r.stream.clone()))
            .or_insert(EvidenceRef {
                participant: r.participant.clone(),
                stream: r.stream.clone(),
                rec_first: rec,
                rec_last: rec,
                mono_first_us: r.mono_us,
                mono_last_us: r.mono_us,
                records: 0,
            });
        x.records += 1;
        x.mono_first_us = x.mono_first_us.min(r.mono_us);
        x.mono_last_us = x.mono_last_us.max(r.mono_us);
        if let Some(v) = rec {
            x.rec_first = Some(x.rec_first.map_or(v, |a| a.min(v)));
            x.rec_last = Some(x.rec_last.map_or(v, |a| a.max(v)));
        }
    }
    m.into_values().collect()
}

/// Hypothesis rules: correlations that point somewhere but do not prove it.
fn hypotheses(b: &Bundle, i: &Incident, anchor: Option<&Record>) -> Vec<Finding> {
    let mut out = Vec::new();
    let hitch = b.records.iter().any(|r| {
        r.participant == i.participant
            && (r.event == "frame.hitch" || r.f64("frame_ms").is_some_and(|m| m >= 50.0))
            && r.t_us >= i.start_us - 1_000_000
            && r.t_us <= i.start_us
    });
    if hitch {
        out.push(Finding {
            stage: None,
            category: "LOCAL_ENGINE",
            claim: "a frame hitch of 50 ms or more on the same client came within 1 s before"
                .into(),
            rule: "hitch_before_incident",
            confidence: 0.5,
        });
    }
    if let Some(a) = anchor {
        if a.bool("forced_write") == Some(true) {
            out.push(Finding {
                stage: Some(22),
                category: "MOTION_MATCHING",
                claim: "a forced transform write replaced native motion on this tick".into(),
                rule: "forced_write_during_incident",
                confidence: 0.6,
            });
        }
        if a.bool("grounded") == Some(false) && i.detector.starts_with("ped_") {
            out.push(Finding {
                stage: Some(22),
                category: "PHYSICS",
                claim: "the copy was not grounded (falling or stuck on geometry)".into(),
                rule: "not_grounded",
                confidence: 0.4,
            });
        }
    }
    // One observer vs all observers of the same entity.
    if let Some(e) = &i.entity {
        let observers: std::collections::BTreeSet<&str> = b
            .records
            .iter()
            .filter(|r| {
                ds::BODY_EVENTS.contains(&r.event.as_str()) && r.entity().as_deref() == Some(e)
            })
            .map(|r| r.participant.as_str())
            .collect();
        if observers.len() > 1 {
            let others_bad = b.records.iter().any(|r| {
                r.participant != i.participant
                    && ds::BODY_EVENTS.contains(&r.event.as_str())
                    && r.entity().as_deref() == Some(e)
                    && r.t_us >= i.start_us
                    && r.t_us <= i.end_us.max(i.start_us + 100_000)
                    && position_error(r).is_some_and(|p| p > i.threshold.unwrap_or(0.5))
            });
            out.push(if others_bad {
                Finding {
                    stage: Some(11),
                    category: "NETWORK",
                    claim: "every observer saw it: the fault is upstream of server publication"
                        .into(),
                    rule: "all_observers",
                    confidence: 0.7,
                }
            } else {
                Finding {
                    stage: Some(18),
                    category: "REMOTE_APPLICATION",
                    claim: "only this observer saw it: the fault is on the receiving client".into(),
                    rule: "single_observer",
                    confidence: 0.7,
                }
            });
        }
    }
    out
}

const MOVEMENT: &[&str] = &[
    "ped_position_error",
    "ped_heading_error",
    "ped_frozen",
    "ped_backstep",
    "vehicle_position_error",
    "correction_storm",
];

pub fn build_record(b: &Bundle, i: &Incident) -> IncidentRecord {
    let entity = i.entity.as_deref();
    let id = fnv(&[
        &b.run_id(),
        &i.detector,
        entity.unwrap_or(""),
        &i.start_us.to_string(),
    ]);
    let mut affected = vec![i.participant.clone()];
    affected.retain(|p| !p.is_empty());

    let mut rc = RootCause::default();
    let mut first_ref = None;
    let mut last_ref = None;
    let mut missing = Vec::new();
    let mut absorbed = Vec::new();
    let mut per_stage = Vec::new();
    let mut weakest = Corr::None;
    let (mut expected, mut observed) = (Value::Null, Value::Null);
    let mut attribution = Verdict::MissingData;
    let mut anchor_rec: Option<&Record> = None;

    if let Some(ent) = entity.filter(|_| MOVEMENT.contains(&i.detector.as_str())) {
        let ix = EntityIndex::new(b, ent);
        // Anchor: the worst body sample of this observer inside the incident.
        let anchor = b
            .for_entity(ent)
            .filter(|r| {
                r.participant == i.participant && ds::BODY_EVENTS.contains(&r.event.as_str())
            })
            .filter(|r| r.t_us >= i.start_us && r.t_us <= i.end_us.max(i.start_us))
            .max_by(|x, y| {
                let m = |r: &Record| {
                    if i.detector == "ped_heading_error" {
                        heading_error(r).unwrap_or(0.0)
                    } else {
                        position_error(r).unwrap_or(0.0)
                    }
                };
                m(x).total_cmp(&m(y))
            });
        if let Some(anchor) = anchor {
            anchor_rec = Some(anchor);
            let heading = i.detector == "ped_heading_error";
            let body_tol = if heading {
                i.threshold.unwrap_or(35.0)
            } else {
                i.threshold
                    .filter(|_| i.detector.ends_with("position_error"))
                    .unwrap_or(0.5)
            };
            let chain = chain_for(b, &ix, anchor);
            let w = walk(b, &ix, &chain, anchor, body_tol, heading);
            weakest = w.weakest;
            expected = w.expected;
            observed = w.observed;
            per_stage = w.per_stage;
            absorbed = w.absorbed;
            last_ref = w.last_ok.map(|(n, c)| sref(n, c));
            match w.first {
                Some((n, corr)) => {
                    first_ref = Some(sref(n, corr));
                    let gaps = !w.missing_before.is_empty();
                    missing = w.missing_before;
                    let exact_path = !gaps && matches!(weakest, Corr::Exact | Corr::Derived);
                    let st = stage_by_n(n);
                    let claim = match n {
                        20 => "the native task was not accepted".to_string(),
                        21 => "the native task was accepted but is not executing".to_string(),
                        22 => "the network target is right but the physical body did not follow it".to_string(),
                        15 => "the rendered target is already off from the network truth at render time".to_string(),
                        9 => "the server changed or rejected the state".to_string(),
                        _ => format!("the value is already off at stage {n} ({})", st.id),
                    };
                    let finding = Finding {
                        stage: Some(n),
                        category: st.category,
                        claim,
                        rule: "first_divergent_stage",
                        confidence: if exact_path { 0.9 } else { 0.5 },
                    };
                    if exact_path && i.evidence != "estimated" {
                        rc.confirmed.push(finding);
                        attribution = Verdict::Fail;
                    } else {
                        rc.hypotheses.push(finding);
                        attribution = Verdict::Inconclusive;
                    }
                }
                None => {
                    attribution = Verdict::Inconclusive;
                }
            }
        }
    }
    if !MOVEMENT.contains(&i.detector.as_str()) {
        // No chain walk for this kind of incident yet: say where it usually lives, as a
        // hypothesis only.
        let hint = match i.detector.as_str() {
            "vault_failed" | "animation_missing" => Some((
                21u8,
                "the requested native action did not play out (check native acceptance vs execution in actions.jsonl)",
            )),
            "seat_mismatch" => Some((
                18,
                "the seat request was not applied physically (seat request / seat fence)",
            )),
            "foot_sliding" => Some((
                23,
                "feet move while planted: animation and transform disagree",
            )),
            "recovery_mismatch" => Some((18, "the downed state was not cleared on the copy")),
            "action_follow_error" => Some((
                23,
                "during the action the copy's animation (root motion) pulled it away from the network target",
            )),
            "leg_pose_mismatch" => Some((
                23,
                "the copy moves but its legs do not animate (pose of the actor not reproduced)",
            )),
            _ => None,
        };
        if i.detector == "action_follow_error" {
            rc.hypotheses.push(Finding {
                stage: Some(15),
                category: stage_by_n(15).category,
                claim: "the interpolated target lagged or jumped during the action, so the copy chased a stale target".into(),
                rule: "detector_default_stage",
                confidence: 0.3,
            });
        }
        if let Some((n, claim)) = hint {
            rc.hypotheses.push(Finding {
                stage: Some(n),
                category: stage_by_n(n).category,
                claim: claim.into(),
                rule: "detector_default_stage",
                confidence: 0.4,
            });
        }
        attribution = Verdict::Inconclusive;
    }
    rc.hypotheses.extend(hypotheses(b, i, anchor_rec));
    rc.hypotheses
        .sort_by(|a, b| b.confidence.total_cmp(&a.confidence));

    let top = rc.confirmed.first().or(rc.hypotheses.first());
    let category = first_ref
        .as_ref()
        .map(|s| s.category)
        .unwrap_or_else(|| fallback_category(&i.detector));
    let (file, func) = first_ref
        .as_ref()
        .map(|s| code_for(s.index))
        .unwrap_or((None, None));
    let verdict = if i.evidence == "estimated" {
        Verdict::Inconclusive
    } else {
        Verdict::Fail
    };
    let t = round3((i.start_us - b.t0_us) as f64 / 1e6);
    let replayable = first_ref.as_ref().is_some_and(|s| s.index <= 16);
    let marker = b
        .records
        .iter()
        .rfind(|r| (r.event == "marker" || r.event == "scenario.marker") && r.t_us <= i.start_us)
        .map(|r| json!({"name": r.str("name").or_else(|| r.str("marker")), "t_s": round3((r.t_us - b.t0_us) as f64 / 1e6)}));
    let ent = entity.unwrap_or("");
    let regression = if replayable {
        json!({"kind": "replay", "command": format!("am-diag replay <run> --entity {ent} --out before.jsonl  (then --compare before.jsonl on the fixed build)"), "assertion": "no divergence from the reference build, and the rendered target within 0.15 m of the network truth"})
    } else {
        json!({"kind": "live_scenario", "command": format!("record scenario {} again, then am-diag diff <this run> <new run> --entity {ent}", b.scenario.get("name").and_then(Value::as_str).unwrap_or("<same scenario>")), "assertion": format!("no {} incident on {ent}", i.detector)})
    };

    IncidentRecord {
        schema: INCIDENT_SCHEMA,
        schema_version: ds::RECORD_SCHEMA,
        incident_id: id,
        detector: i.detector.clone(),
        severity: severity(&i.detector),
        category,
        verdict: verdict.as_str(),
        attribution: attribution.as_str(),
        affected_entity: i.entity.clone(),
        affected_clients: affected,
        start_s: t,
        duration_ms: round3((i.end_us - i.start_us) as f64 / 1000.0),
        first_divergent_stage: first_ref,
        last_verified_stage: last_ref,
        missing_stages: missing,
        absorbed,
        weakest_join: weakest,
        per_stage,
        expected,
        observed,
        error_magnitude: json!({"value": i.value.map(round3), "threshold": i.threshold}),
        confidence: top.map(|f| f.confidence).unwrap_or(0.0),
        suspected_root_cause: rc,
        source_file: file,
        source_function: func,
        evidence: evidence_refs(b, entity, i.start_us - 5_000_000, i.end_us + 5_000_000),
        evidence_kind: i.evidence.to_string(),
        reproduction: json!({
            "run_id": b.run_id(),
            "scenario": b.scenario.get("name"),
            "last_marker": marker,
            "window_s": [round3(t - 5.0), round3(t + (i.end_us - i.start_us) as f64 / 1e6 + 5.0)],
            "command": format!("am-diag report <run>   (click incident at {t:.2} s)"),
            "replayable": replayable,
        }),
        recommended_regression_test: regression,
        verification_status: "unverified",
        details: i.details.clone(),
    }
}

//! `am-diag summary`: a compact, stable JSON (and text) digest of a run for agents.
//! Schema id `am-diag.summary/1`. Fields are only ever added, never renamed, within /1.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use crate::bundle::{Bundle, Incident};
use crate::detect::{Thresholds, merged_incidents};
use crate::metrics::{EntityMetrics, PerfMetrics, entity_metrics, perf_metrics, tracked_entities};

pub const SUMMARY_SCHEMA: &str = "am-diag.summary/1";

#[derive(Clone, Debug, Serialize)]
pub struct Validity {
    /// `pass`, `fail` or `unknown`.
    pub status: String,
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct IncidentOut {
    pub detector: String,
    pub participant: String,
    pub entity: Option<String>,
    /// Seconds since run start (server-aligned).
    pub start_s: f64,
    pub duration_ms: f64,
    pub value: Option<f64>,
    pub threshold: Option<f64>,
    pub details: String,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub schema: &'static str,
    pub run_id: String,
    pub bundle: String,
    pub build: BTreeMap<String, Value>,
    pub scenario: Option<String>,
    pub duration_s: f64,
    pub participants: Vec<String>,
    pub records: usize,
    pub bad_lines: BTreeMap<String, usize>,
    pub clock_uncertainty_ms: BTreeMap<String, f64>,
    pub validity: Validity,
    /// `ok`, `warn` (incidents but no P0 detector) or `fail`.
    pub verdict: String,
    pub incident_counts: BTreeMap<String, usize>,
    pub incidents: Vec<IncidentOut>,
    pub entities: Vec<EntityMetrics>,
    pub perf: PerfMetrics,
    pub script_errors: Vec<ScriptError>,
    pub crashes: Vec<String>,
    pub captures: usize,
    pub replay_inputs: bool,
    /// One line per problem, most important first. Meant to be pasted into an agent prompt.
    pub headlines: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScriptError {
    pub participant: String,
    pub t_s: f64,
    pub resource: String,
    pub message: String,
}

const P0_DETECTORS: &[&str] = &[
    "ped_position_error",
    "ped_frozen",
    "vault_failed",
    "vehicle_position_error",
    "seat_mismatch",
    "duplicate_entity",
    "ghost_entity",
    "authority_conflict",
    "stale_state",
    "scope_leak",
    "recovery_mismatch",
    "correction_storm",
];

fn validity(b: &Bundle) -> Validity {
    let mut reasons = Vec::new();
    let mut seen_any = false;
    for r in &b.records {
        match r.event.as_str() {
            "scenario.precondition" => {
                seen_any = true;
                if r.bool("ok") == Some(false) {
                    reasons.push(format!(
                        "{}: precondition {} failed{}",
                        r.participant,
                        r.str("name").unwrap_or("?"),
                        r.str("reason")
                            .map(|s| format!(" ({s})"))
                            .unwrap_or_default()
                    ));
                }
            }
            "session.state" | "state" if r.event != "state" || r.stream == "scenario" => {
                seen_any = true;
                let st = r.str("state").unwrap_or("");
                if r.bool("in_creator") == Some(true)
                    || r.bool("loading") == Some(true)
                    || r.bool("world_ready") == Some(false)
                    || st == "creator"
                    || st == "loading"
                {
                    // Only a problem if it happens after the scenario started.
                    let started = b
                        .records
                        .iter()
                        .filter(|m| {
                            m.event == "scenario.marker"
                                || (m.stream == "scenario" && m.event == "marker")
                        })
                        .find(|m| {
                            m.str("marker").or_else(|| m.str("name")) == Some("scenario_start")
                        })
                        .map(|m| m.t_us);
                    if started.is_none_or(|s| r.t_us >= s) {
                        reasons.push(format!(
                            "{} was in state '{}' at {:.1}s (needs in_world)",
                            r.participant,
                            if !st.is_empty() {
                                st
                            } else if r.bool("in_creator") == Some(true) {
                                "creator"
                            } else {
                                "loading"
                            },
                            (r.t_us - b.t0_us) as f64 / 1e6
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    reasons.dedup();
    if let Some(s) = b
        .summary
        .get("validity")
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        && s == "fail"
    {
        reasons.push("recorder marked the run invalid".into());
    }
    let status = if !reasons.is_empty() {
        "fail"
    } else if seen_any {
        "pass"
    } else {
        "unknown"
    };
    Validity {
        status: status.into(),
        reasons,
    }
}

pub fn incident_out(b: &Bundle, i: &Incident) -> IncidentOut {
    IncidentOut {
        detector: i.detector.clone(),
        participant: i.participant.clone(),
        entity: i.entity.clone(),
        start_s: round3((i.start_us - b.t0_us) as f64 / 1e6),
        duration_ms: round3((i.end_us - i.start_us) as f64 / 1e3),
        value: i.value.map(round3),
        threshold: i.threshold,
        details: i.details.clone(),
        source: i.source.into(),
    }
}

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub fn build(b: &Bundle, th: &Thresholds, only_entity: Option<&str>) -> Summary {
    let incidents = merged_incidents(b, th);
    let mut counts = BTreeMap::new();
    for i in &incidents {
        *counts.entry(i.detector.clone()).or_insert(0) += 1;
    }
    let mut entities: Vec<EntityMetrics> = tracked_entities(b)
        .into_iter()
        .filter(|e| only_entity.is_none_or(|o| o == e))
        .map(|e| entity_metrics(b, &e))
        .collect();
    for em in &mut entities {
        for i in &incidents {
            if i.entity.as_deref() == Some(em.entity.as_str()) {
                *em.incidents.entry(i.detector.clone()).or_insert(0) += 1;
            }
        }
    }
    let perf = perf_metrics(b);
    let script_errors: Vec<ScriptError> = b
        .by_event("script.error")
        .map(|r| ScriptError {
            participant: r.participant.clone(),
            t_s: round3((r.t_us - b.t0_us) as f64 / 1e6),
            resource: r.str("resource").unwrap_or("?").into(),
            message: r.str("message").unwrap_or("").chars().take(300).collect(),
        })
        .collect();
    let validity = validity(b);

    let mut build = BTreeMap::new();
    for k in [
        "git_sha",
        "dirty_fingerprint",
        "game_build",
        "host",
        "protocol_capabilities",
        "build_profile",
        "version",
    ] {
        if let Some(v) = b.manifest.get(k) {
            build.insert(k.to_string(), v.clone());
        }
    }

    let p0 = incidents
        .iter()
        .any(|i| P0_DETECTORS.contains(&i.detector.as_str()));
    let verdict = if validity.status == "fail" || p0 || !b.crashes.is_empty() {
        "fail"
    } else if !incidents.is_empty() || !script_errors.is_empty() {
        "warn"
    } else {
        "ok"
    };

    let mut headlines = Vec::new();
    for r in &validity.reasons {
        headlines.push(format!("INVALID RUN: {r}"));
    }
    if !b.crashes.is_empty() {
        headlines.push(format!(
            "{} crash dump(s): {}",
            b.crashes.len(),
            b.crashes
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut by_count: Vec<(&String, &usize)> = counts.iter().collect();
    by_count.sort_by(|a, b| b.1.cmp(a.1));
    for (det, n) in by_count.iter().take(8) {
        let first = incidents.iter().find(|i| &i.detector == *det).unwrap();
        headlines.push(format!(
            "{det} x{n} (first at {:.2}s on {} {}: {})",
            (first.start_us - b.t0_us) as f64 / 1e6,
            first.participant,
            first.entity.as_deref().unwrap_or(""),
            first.details
        ));
    }
    for em in &entities {
        if let Some(p) = &em.position_error_m {
            headlines.push(format!(
                "{}: position error p95 {:.2} m, max {:.2} m; heading p95 {}; hard corrections {}; failed actions {}/{}",
                em.entity,
                p.p95,
                p.max,
                em.heading_error_deg.as_ref().map(|h| format!("{:.1}°", h.p95)).unwrap_or("n/a".into()),
                em.hard_corrections,
                em.actions_failed,
                em.actions_total
            ));
        }
        if !em.missing_stages.is_empty() && em.missing_stages.len() <= 3 {
            headlines.push(format!(
                "{}: pipeline stages never recorded: {}",
                em.entity,
                em.missing_stages.join(", ")
            ));
        }
    }
    if perf.script_errors > 0 {
        headlines.push(format!("{} script error(s)", perf.script_errors));
    }
    for (p, n) in &perf.dropped_records {
        headlines.push(format!(
            "{p}: recorder dropped {n} record(s); data is incomplete"
        ));
    }
    for (f, n) in &b.bad_lines {
        headlines.push(format!("{f}: {n} unreadable line(s)"));
    }

    Summary {
        schema: SUMMARY_SCHEMA,
        run_id: b.run_id(),
        bundle: b.root.display().to_string(),
        build,
        scenario: b
            .scenario
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
        duration_s: round3(b.duration_s()),
        participants: b.participants.clone(),
        records: b.records.len(),
        bad_lines: b.bad_lines.clone(),
        clock_uncertainty_ms: b
            .participants
            .iter()
            .filter_map(|p| Some((p.clone(), b.clock_uncertainty_us(p)? as f64 / 1000.0)))
            .collect(),
        validity,
        verdict: verdict.into(),
        incident_counts: counts,
        incidents: incidents.iter().map(|i| incident_out(b, i)).collect(),
        entities,
        perf,
        script_errors,
        crashes: b.crashes.iter().map(|p| p.display().to_string()).collect(),
        captures: b.captures.len(),
        replay_inputs: crate::replay::input_files(&b.root).is_ok_and(|f| !f.is_empty()),
        headlines,
    }
}

pub fn to_text(s: &Summary) -> String {
    let mut o = String::new();
    o.push_str(&format!(
        "run {}  scenario {}  {:.1}s  verdict {}  validity {}\n",
        s.run_id,
        s.scenario.as_deref().unwrap_or("-"),
        s.duration_s,
        s.verdict.to_uppercase(),
        s.validity.status
    ));
    if let Some(sha) = s.build.get("git_sha") {
        o.push_str(&format!("build {sha}\n"));
    }
    o.push_str(&format!(
        "participants {}  records {}  incidents {}  captures {}\n",
        s.participants.join(","),
        s.records,
        s.incidents.len(),
        s.captures
    ));
    for h in &s.headlines {
        o.push_str("- ");
        o.push_str(h);
        o.push('\n');
    }
    o
}

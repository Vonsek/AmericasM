//! `am-diag summary`: a compact, stable JSON (and text) digest of a run for agents.
//! Schema id `am-diag.summary/1`. Fields are only ever added, never renamed, within /1.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use americasm_diagschema::Verdict;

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
    /// `measured`, `joined`, `estimated` or `recorder`. Estimated findings never fail a run.
    pub evidence: String,
}

/// One evidence check and its result.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub check: String,
    /// PASS, FAIL, INCONCLUSIVE, MISSING_DATA, UNSUPPORTED or INVALID_SESSION.
    pub status: &'static str,
    /// Samples (or records) the result rests on.
    pub samples: usize,
    pub reason: String,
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
    /// Legacy three-way verdict, kept for `/1` readers: `ok` only when `result` is PASS,
    /// `fail` for FAIL and INVALID_SESSION, otherwise `warn`. Prefer `result`.
    pub verdict: String,
    /// PASS, FAIL, INCONCLUSIVE, MISSING_DATA, UNSUPPORTED or INVALID_SESSION (worst check
    /// wins; missing measurements are never a pass). The process exit code follows it.
    pub result: &'static str,
    pub checks: Vec<Check>,
    /// Field translation and drift report of the reader.
    pub schema_compat: crate::schema::Compat,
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
    /// Per detector: were its declared inputs recorded? A silent detector whose inputs are
    /// MISSING_DATA proves nothing.
    pub detector_coverage: Vec<crate::detect::Coverage>,
    /// Full incident records (`am-diag.incident/1`) with stage attribution and root cause.
    pub incident_records: Vec<crate::incident::IncidentRecord>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScriptError {
    pub participant: String,
    pub t_s: f64,
    pub resource: String,
    pub message: String,
}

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
        evidence: i.evidence.into(),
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

    let mut checks = checks(b, &incidents, &entities, &validity, &perf);
    let coverage = crate::detect::coverage(b);
    let blind: Vec<String> = coverage
        .iter()
        .filter(|c| c.status == "MISSING_DATA")
        .map(|c| format!("{} (needs {})", c.detector, c.missing.join(", ")))
        .collect();
    if !blind.is_empty() {
        checks.push(check(
            "detector_inputs",
            Verdict::MissingData,
            0,
            format!("detectors without their inputs: {}", blind.join("; ")),
        ));
    }
    let incident_records: Vec<crate::incident::IncidentRecord> = incidents
        .iter()
        .filter(|i| only_entity.is_none_or(|o| i.entity.as_deref() == Some(o)))
        .map(|i| crate::incident::build_record(b, i))
        .collect();
    let result = Verdict::all(checks.iter().map(|c| Verdict::parse(c.status).unwrap()));
    let verdict = match result {
        Verdict::Pass => "ok",
        Verdict::Fail | Verdict::InvalidSession => "fail",
        _ => "warn",
    };

    let mut headlines = Vec::new();
    headlines.push(format!(
        "RESULT {}: {}",
        result.as_str(),
        checks
            .iter()
            .filter(|c| c.status == result.as_str())
            .map(|c| format!("{} ({})", c.check, c.reason))
            .collect::<Vec<_>>()
            .join("; ")
    ));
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
        result: result.as_str(),
        checks,
        schema_compat: b.compat.clone(),
        incident_counts: counts,
        incidents: incidents.iter().map(|i| incident_out(b, i)).collect(),
        entities,
        perf,
        script_errors,
        crashes: b.crashes.iter().map(|p| p.display().to_string()).collect(),
        captures: b.captures.len(),
        replay_inputs: crate::replay::input_files(&b.root).is_ok_and(|f| !f.is_empty()),
        headlines,
        detector_coverage: coverage,
        incident_records,
    }
}

fn check(name: &str, status: Verdict, samples: usize, reason: impl Into<String>) -> Check {
    Check {
        check: name.into(),
        status: status.as_str(),
        samples,
        reason: reason.into(),
    }
}

/// Confirmed = rests on measured, exactly joined or recorder-reported evidence.
fn confirmed(i: &Incident) -> bool {
    i.evidence != "estimated"
}

/// Evidence checks behind the run result. Each says what it needs and whether it got it, so a
/// run without measurements reads MISSING_DATA or INCONCLUSIVE, never PASS.
fn checks(
    b: &Bundle,
    incidents: &[Incident],
    entities: &[EntityMetrics],
    validity: &Validity,
    perf: &PerfMetrics,
) -> Vec<Check> {
    let mut out = Vec::new();
    let of = |dets: &[&str]| -> (usize, usize) {
        let hits = incidents
            .iter()
            .filter(|i| dets.contains(&i.detector.as_str()));
        let (c, e): (Vec<&Incident>, Vec<&Incident>) = hits.partition(|i| confirmed(i));
        (c.len(), e.len())
    };

    // Session.
    if b.records.is_empty() {
        out.push(check(
            "session",
            Verdict::InvalidSession,
            0,
            "no records in the bundle",
        ));
        return out;
    }
    match validity.status.as_str() {
        "fail" => out.push(check(
            "session",
            Verdict::InvalidSession,
            b.records.len(),
            validity.reasons.join("; "),
        )),
        "pass" => out.push(check(
            "session",
            Verdict::Pass,
            b.records.len(),
            "clients in world for the whole scenario",
        )),
        _ => out.push(check(
            "session",
            Verdict::Inconclusive,
            b.records.len(),
            "no scenario state recorded; cannot show the clients were in the world",
        )),
    }

    // Reader.
    let c = &b.compat;
    if let Some(u) = &c.unsupported {
        out.push(check("schema", Verdict::Unsupported, 0, u.clone()));
    } else if c.unknown_fields > 0 {
        // Unread extras do not change a result: a check whose own inputs are missing already
        // reports MISSING_DATA. They are listed so the registry gets updated.
        out.push(check(
            "schema",
            Verdict::Pass,
            c.unknown_fields,
            format!(
                "record schema {}; {} field(s) not in americasm-diagschema (e.g. {}), not used",
                c.record_schema,
                c.unknown_fields,
                c.unknown_examples.first().cloned().unwrap_or_default()
            ),
        ));
    } else {
        out.push(check(
            "schema",
            Verdict::Pass,
            c.translated.values().sum(),
            format!("record schema {}, all fields known", c.record_schema),
        ));
    }

    let peds: Vec<&EntityMetrics> = entities
        .iter()
        .filter(|e| e.kind == "player" || e.kind == "npc")
        .collect();
    let vehs: Vec<&EntityMetrics> = entities.iter().filter(|e| e.kind == "vehicle").collect();
    let body_obs: std::collections::BTreeSet<&str> = entities
        .iter()
        .filter(|e| e.body_samples > 0)
        .flat_map(|e| e.observers.iter().map(String::as_str))
        .collect();

    // Who observed whom.
    if body_obs.is_empty() {
        out.push(check(
            "observers",
            Verdict::MissingData,
            0,
            "no participant recorded a remote body; there is nothing to compare",
        ));
    } else if b.participants.len() < 2 {
        out.push(check(
            "observers",
            Verdict::Inconclusive,
            body_obs.len(),
            "only one participant recorded; the sender and server side are not evidence",
        ));
    } else {
        out.push(check(
            "observers",
            Verdict::Pass,
            body_obs.len(),
            format!(
                "{} observer(s) of {} participants",
                body_obs.len(),
                b.participants.len()
            ),
        ));
    }

    // Position and heading of every tracked body.
    let pos_n: usize = entities
        .iter()
        .filter_map(|e| e.position_error_m.as_ref().map(|s| s.n))
        .sum();
    let (pc, pe) = of(&[
        "ped_position_error",
        "vehicle_position_error",
        "ped_frozen",
        "ped_heading_error",
    ]);
    out.push(if pc > 0 {
        check(
            "position_sync",
            Verdict::Fail,
            pos_n,
            format!("{pc} incident(s)"),
        )
    } else if pos_n == 0 {
        check(
            "position_sync",
            Verdict::MissingData,
            0,
            "no body vs target position recorded",
        )
    } else if pe > 0 {
        check(
            "position_sync",
            Verdict::Inconclusive,
            pos_n,
            format!("{pe} incident(s) on estimated evidence"),
        )
    } else {
        check("position_sync", Verdict::Pass, pos_n, "within limits")
    });

    // Feet: only native contact confirms; positions without contact are not evidence.
    if !peds.is_empty() {
        let (fc, fe) = of(&["foot_sliding"]);
        let native = peds
            .iter()
            .filter(|e| e.foot_contact_source.as_deref() == Some("native"))
            .count();
        let estimated = peds
            .iter()
            .filter(|e| {
                matches!(
                    e.foot_contact_source.as_deref(),
                    Some("estimate" | "reported")
                )
            })
            .count();
        let no_contact: usize = peds.iter().map(|e| e.foot_samples_without_contact).sum();
        out.push(if fc > 0 {
            check("foot_sliding", Verdict::Fail, fc, format!("{fc} planted-foot drift(s) with native contact"))
        } else if fe > 0 {
            check("foot_sliding", Verdict::Inconclusive, fe, format!("{fe} drift(s) on estimated contact only"))
        } else if native == 0 && estimated == 0 && no_contact == 0 {
            check("foot_sliding", Verdict::MissingData, 0, "no foot positions recorded")
        } else if no_contact > 0 && native == 0 {
            check(
                "foot_sliding",
                Verdict::Inconclusive,
                no_contact,
                format!("{no_contact} foot sample(s) with positions but no contact; sliding cannot be judged"),
            )
        } else if native == 0 {
            check("foot_sliding", Verdict::Inconclusive, estimated, "contact only estimated")
        } else if native < peds.len() {
            check(
                "foot_sliding",
                Verdict::Inconclusive,
                native,
                format!("native contact for {native} of {} peds", peds.len()),
            )
        } else {
            check("foot_sliding", Verdict::Pass, native, "no planted-foot drift")
        });

        // Direction of motion.
        let dir_n = b
            .records
            .iter()
            .filter(|r| {
                r.event == "sync.remote.body"
                    && r.get_vec3(&americasm_diagschema::f::TARGET_VEL).is_some()
                    && r.get_vec3(&americasm_diagschema::f::BODY_VEL).is_some()
            })
            .count();
        let (bc, _) = of(&["ped_backstep"]);
        out.push(if bc > 0 {
            check(
                "backstep",
                Verdict::Fail,
                dir_n,
                format!("{bc} backward-motion span(s)"),
            )
        } else if dir_n == 0 {
            check(
                "backstep",
                Verdict::MissingData,
                0,
                "no target and body velocity vectors on the same body row",
            )
        } else {
            check(
                "backstep",
                Verdict::Pass,
                dir_n,
                "body moves with the target",
            )
        });
    }

    if !vehs.is_empty() {
        let n: usize = vehs.iter().map(|e| e.body_samples).sum();
        let speed = vehs
            .iter()
            .filter(|e| e.engine_vs_network_speed_mps.is_some())
            .count();
        let (vc, _) = of(&["vehicle_position_error", "seat_mismatch"]);
        out.push(if vc > 0 {
            check(
                "vehicle_sync",
                Verdict::Fail,
                n,
                format!("{vc} incident(s)"),
            )
        } else if n == 0 {
            check(
                "vehicle_sync",
                Verdict::MissingData,
                0,
                "vehicles seen but no body samples",
            )
        } else if speed < vehs.len() {
            check(
                "vehicle_sync",
                Verdict::Inconclusive,
                n,
                "target and body speed missing for some vehicles",
            )
        } else {
            check("vehicle_sync", Verdict::Pass, n, "within limits")
        });
    }

    // Lifecycle.
    let life_n = b
        .records
        .iter()
        .filter(|r| r.event.starts_with("entity."))
        .count();
    let (lc, _) = of(&[
        "duplicate_entity",
        "ghost_entity",
        "authority_conflict",
        "stale_state",
        "scope_leak",
        "recovery_mismatch",
    ]);
    out.push(if lc > 0 {
        check(
            "lifecycle",
            Verdict::Fail,
            life_n,
            format!("{lc} incident(s)"),
        )
    } else if life_n == 0 {
        check(
            "lifecycle",
            Verdict::MissingData,
            0,
            "no entity lifecycle events recorded",
        )
    } else {
        check(
            "lifecycle",
            Verdict::Pass,
            life_n,
            "no duplicate, ghost or stale entity",
        )
    });

    // Everything else the detectors and the recorder found.
    let covered = [
        "ped_position_error",
        "vehicle_position_error",
        "ped_frozen",
        "ped_heading_error",
        "foot_sliding",
        "ped_backstep",
        "seat_mismatch",
        "duplicate_entity",
        "ghost_entity",
        "authority_conflict",
        "stale_state",
        "scope_leak",
        "recovery_mismatch",
    ];
    let other: Vec<&Incident> = incidents
        .iter()
        .filter(|i| !covered.contains(&i.detector.as_str()))
        .collect();
    let oc = other.iter().filter(|i| confirmed(i)).count();
    if oc > 0 {
        let mut names: Vec<&str> = other.iter().map(|i| i.detector.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        out.push(check(
            "other_detectors",
            Verdict::Fail,
            oc,
            names.join(", "),
        ));
    } else if !other.is_empty() {
        out.push(check(
            "other_detectors",
            Verdict::Inconclusive,
            other.len(),
            "estimated evidence only",
        ));
    }
    if !b.crashes.is_empty() {
        out.push(check(
            "crashes",
            Verdict::Fail,
            b.crashes.len(),
            "crash dump(s) in the bundle",
        ));
    }
    let dropped: i64 = perf.dropped_records.values().sum();
    if dropped > 0 {
        out.push(check(
            "telemetry_loss",
            Verdict::Inconclusive,
            usize::try_from(dropped).unwrap_or(usize::MAX),
            "the recorder dropped records; absence of incidents is not evidence",
        ));
    }
    out
}

pub fn to_text(s: &Summary) -> String {
    let mut o = String::new();
    o.push_str(&format!(
        "run {}  scenario {}  {:.1}s  result {}  validity {}\n",
        s.run_id,
        s.scenario.as_deref().unwrap_or("-"),
        s.duration_s,
        s.result,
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

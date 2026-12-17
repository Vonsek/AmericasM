//! `am-diag diff`: before/after comparison of two runs. Schema id `am-diag.diff/1`.

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::bundle::Bundle;
use crate::detect::{Thresholds, merged_incidents};
use crate::metrics::{EntityMetrics, entity_metrics, perf_metrics, tracked_entities};

pub const DIFF_SCHEMA: &str = "am-diag.diff/1";

#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub scope: String,
    pub metric: String,
    pub unit: String,
    pub before: Option<f64>,
    pub after: Option<f64>,
    /// Relative change in percent (negative = lower). `None` when either side is missing or 0→0.
    pub change_pct: Option<f64>,
    /// `better`, `worse`, `same` or `n/a`. Every metric here is lower-is-better.
    pub verdict: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Diff {
    pub schema: &'static str,
    pub reference: String,
    pub candidate: String,
    pub reference_build: Option<String>,
    pub candidate_build: Option<String>,
    pub warnings: Vec<String>,
    pub rows: Vec<Row>,
    pub improvements: usize,
    pub regressions: usize,
}

fn build_id(b: &Bundle) -> Option<String> {
    b.manifest
        .get("git_sha")
        .or_else(|| b.manifest.get("client_version"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn env_str(b: &Bundle, key: &str) -> Option<String> {
    b.manifests
        .values()
        .find_map(|m| m.get("env").and_then(|e| e.get(key)).map(|v| v.to_string()))
}

fn compat_warnings(a: &Bundle, b: &Bundle) -> Vec<String> {
    let mut w = Vec::new();
    let name = |x: &Bundle| {
        x.scenario
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    if name(a) != name(b) {
        w.push(format!(
            "scenario differs: {} vs {}",
            name(a).unwrap_or("-".into()),
            name(b).unwrap_or("-".into())
        ));
    }
    for key in [
        "AMERICASM_IMPAIR",
        "AMERICASM_IMPAIR_LOSS",
        "AMERICASM_IMPAIR_LATENCY_MS",
        "AMERICASM_IMPAIR_JITTER_MS",
        "AMERICASM_IMPAIR_SEED",
        "AMERICASM_DIAG_LEVEL",
    ] {
        let (x, y) = (env_str(a, key), env_str(b, key));
        if x != y {
            w.push(format!(
                "{key} differs: {} vs {}",
                x.unwrap_or("unset".into()),
                y.unwrap_or("unset".into())
            ));
        }
    }
    let (da, db) = (a.duration_s(), b.duration_s());
    if da > 0.0 && db > 0.0 && (da / db > 1.5 || db / da > 1.5) {
        w.push(format!(
            "run length differs a lot: {da:.1}s vs {db:.1}s (counts are not normalised)"
        ));
    }
    if a.participants.len() != b.participants.len() {
        w.push(format!(
            "participants differ: {:?} vs {:?}",
            a.participants, b.participants
        ));
    }
    w
}

fn row(scope: &str, metric: &str, unit: &str, before: Option<f64>, after: Option<f64>) -> Row {
    let change_pct = match (before, after) {
        (Some(x), Some(y)) if x.abs() > 1e-9 => Some((y - x) / x.abs() * 100.0),
        (Some(x), Some(y)) if x.abs() <= 1e-9 && y.abs() <= 1e-9 => Some(0.0),
        _ => None,
    };
    // Ignore tiny absolute moves so noise does not count as a regression.
    let noise = match unit {
        "m" => 0.02,
        "deg" => 1.0,
        "ms" => 2.0,
        "cm" => 1.0,
        _ => 0.0,
    };
    let verdict = match (before, after) {
        (Some(x), Some(y)) => {
            let d = y - x;
            let rel = if x.abs() > 1e-9 {
                d / x.abs()
            } else if d > 0.0 {
                1.0
            } else {
                0.0
            };
            if d.abs() <= noise || rel.abs() < 0.05 {
                "same"
            } else if d < 0.0 {
                "better"
            } else {
                "worse"
            }
        }
        _ => "n/a",
    };
    Row {
        scope: scope.into(),
        metric: metric.into(),
        unit: unit.into(),
        before,
        after,
        change_pct: change_pct.map(|c| (c * 10.0).round() / 10.0),
        verdict: verdict.into(),
    }
}

fn entity_rows(e: &str, a: &EntityMetrics, b: &EntityMetrics, ia: usize, ib: usize) -> Vec<Row> {
    let p95 = |m: &EntityMetrics| m.position_error_m.as_ref().map(|s| s.p95);
    let pmax = |m: &EntityMetrics| m.position_error_m.as_ref().map(|s| s.max);
    let h95 = |m: &EntityMetrics| m.heading_error_deg.as_ref().map(|s| s.p95);
    let e2e = |m: &EntityMetrics| m.end_to_end_ms.as_ref().map(|s| s.p95);
    let fail_rate = |m: &EntityMetrics| {
        (m.actions_total > 0).then(|| m.actions_failed as f64 / m.actions_total as f64 * 100.0)
    };
    vec![
        row(e, "Position error p95", "m", p95(a), p95(b)),
        row(e, "Position error max", "m", pmax(a), pmax(b)),
        row(e, "Heading error p95", "deg", h95(a), h95(b)),
        row(
            e,
            "Foot sliding max",
            "cm",
            a.foot_slide_max_m.map(|v| v * 100.0),
            b.foot_slide_max_m.map(|v| v * 100.0),
        ),
        row(
            e,
            "Hard corrections",
            "count",
            Some(a.hard_corrections as f64),
            Some(b.hard_corrections as f64),
        ),
        row(e, "Failed actions", "%", fail_rate(a), fail_rate(b)),
        row(e, "Sender to body latency p95", "ms", e2e(a), e2e(b)),
        row(e, "Incidents", "count", Some(ia as f64), Some(ib as f64)),
    ]
}

pub fn diff(
    a: &Bundle,
    b: &Bundle,
    th: &Thresholds,
    entity: Option<&str>,
    force: bool,
) -> Result<Diff> {
    let warnings = compat_warnings(a, b);
    if !force && warnings.iter().any(|w| w.starts_with("scenario differs")) {
        bail!(
            "runs are not comparable ({}); pass --force to compare anyway",
            warnings.join("; ")
        );
    }
    let ents: Vec<String> = match entity {
        Some(e) => vec![e.to_string()],
        None => {
            let ta = tracked_entities(a);
            tracked_entities(b)
                .into_iter()
                .filter(|e| ta.contains(e))
                .collect()
        }
    };
    if ents.is_empty() {
        bail!("no tracked entity appears in both runs (use --entity)");
    }
    let inc_a = merged_incidents(a, th);
    let inc_b = merged_incidents(b, th);
    let mut rows = Vec::new();
    for e in &ents {
        let ma = entity_metrics(a, e);
        let mb = entity_metrics(b, e);
        let ia = inc_a
            .iter()
            .filter(|i| i.entity.as_deref() == Some(e))
            .count();
        let ib = inc_b
            .iter()
            .filter(|i| i.entity.as_deref() == Some(e))
            .count();
        rows.extend(entity_rows(e, &ma, &mb, ia, ib));
    }
    let (pa, pb) = (perf_metrics(a), perf_metrics(b));
    for (part, sa) in &pa.frame_ms {
        if let Some(sb) = pb.frame_ms.get(part) {
            rows.push(row(
                part,
                "Frame time p95",
                "ms",
                Some(sa.p95),
                Some(sb.p95),
            ));
        }
    }
    rows.push(row(
        "run",
        "Incidents total",
        "count",
        Some(inc_a.len() as f64),
        Some(inc_b.len() as f64),
    ));
    rows.push(row(
        "run",
        "Script errors",
        "count",
        Some(pa.script_errors as f64),
        Some(pb.script_errors as f64),
    ));
    rows.retain(|r| r.before.is_some() || r.after.is_some());
    let improvements = rows.iter().filter(|r| r.verdict == "better").count();
    let regressions = rows.iter().filter(|r| r.verdict == "worse").count();
    Ok(Diff {
        schema: DIFF_SCHEMA,
        reference: a.run_id(),
        candidate: b.run_id(),
        reference_build: build_id(a),
        candidate_build: build_id(b),
        warnings,
        rows,
        improvements,
        regressions,
    })
}

fn fmt(v: Option<f64>, unit: &str) -> String {
    match v {
        None => "-".into(),
        Some(x) => match unit {
            "m" => format!("{x:.2} m"),
            "deg" => format!("{x:.1}°"),
            "ms" => format!("{x:.0} ms"),
            "cm" => format!("{x:.0} cm"),
            "%" => format!("{x:.0}%"),
            _ => format!("{x:.0}"),
        },
    }
}

pub fn to_text(d: &Diff) -> String {
    let mut o = format!(
        "reference {} ({})\ncandidate {} ({})\n",
        d.reference,
        d.reference_build.as_deref().unwrap_or("?"),
        d.candidate,
        d.candidate_build.as_deref().unwrap_or("?")
    );
    for w in &d.warnings {
        o.push_str(&format!("WARNING: {w}\n"));
    }
    let mut scope = String::new();
    for r in &d.rows {
        if r.scope != scope {
            scope = r.scope.clone();
            o.push_str(&format!(
                "\n[{scope}]\n{:<30}{:>11}{:>11}{:>9}\n",
                "Metric", "Before", "After", "Change"
            ));
        }
        let ch = r
            .change_pct
            .map(|c| format!("{c:+.0}%"))
            .unwrap_or_else(|| "-".into());
        let mark = match r.verdict.as_str() {
            "worse" => "  WORSE",
            "better" => "  better",
            _ => "",
        };
        o.push_str(&format!(
            "{:<30}{:>11}{:>11}{:>9}{mark}\n",
            r.metric,
            fmt(r.before, &r.unit),
            fmt(r.after, &r.unit),
            ch
        ));
    }
    o.push_str(&format!(
        "\n{} better, {} worse\n",
        d.improvements, d.regressions
    ));
    o
}

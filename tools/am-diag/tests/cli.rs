//! End-to-end tests: synthetic bundles through every subcommand, plus the recorder's sample.

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_am-diag"))
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("am-diag-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn synth(dir: &Path, quality: &str) {
    let ok = bin()
        .arg("synth")
        .arg(dir)
        .args(["--quality", quality])
        .status()
        .unwrap();
    assert!(ok.success());
}

fn json(args: &[&str], dir: &Path) -> (serde_json::Value, i32) {
    let out = bin()
        .arg(args[0])
        .arg(dir)
        .args(&args[1..])
        .output()
        .unwrap();
    let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "bad json from {args:?}: {e}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (v, out.status.code().unwrap())
}

#[test]
fn good_run_is_clean() {
    let d = tmp("good");
    synth(&d, "good");
    let (s, code) = json(&["summary", "--json"], &d);
    assert_eq!(s["schema"], "am-diag.summary/1");
    assert_eq!(s["verdict"], "ok", "{:#}", s["headlines"]);
    assert_eq!(code, 0);
    assert_eq!(s["incidents"].as_array().unwrap().len(), 0);
    assert_eq!(s["validity"]["status"], "pass");
}

#[test]
fn bad_run_trips_detectors() {
    let d = tmp("bad");
    synth(&d, "bad");
    let (s, code) = json(&["summary", "--json"], &d);
    assert_eq!(s["verdict"], "fail");
    assert_eq!(code, 4);
    let counts = &s["incident_counts"];
    for det in [
        "ped_frozen",
        "ped_position_error",
        "ped_heading_error",
        "correction_storm",
        "vault_failed",
        "foot_sliding",
        "vehicle_position_error",
        "seat_mismatch",
        "duplicate_entity",
    ] {
        assert!(
            counts[det].as_u64().unwrap_or(0) >= 1,
            "{det} missing: {counts}"
        );
    }
    let p2 = s["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity"] == "player:2")
        .unwrap();
    assert!(p2["hard_corrections"].as_u64().unwrap() >= 3);
    assert_eq!(p2["actions_failed"], 1);
    // Pipeline is correlated end to end across all three processes.
    assert!(
        p2["missing_stages"].as_array().unwrap().is_empty(),
        "{}",
        p2["missing_stages"]
    );
    let e2e = p2["end_to_end_ms"]["p50"].as_f64().unwrap();
    assert!((30.0..120.0).contains(&e2e), "end-to-end {e2e} ms");
}

#[test]
fn diff_flags_regressions_and_refuses_other_scenarios() {
    let (a, b) = (tmp("diff-a"), tmp("diff-b"));
    synth(&a, "good");
    synth(&b, "bad");
    let out = bin()
        .args(["diff"])
        .arg(&a)
        .arg(&b)
        .args(["--entity", "player:2", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let d: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(d["schema"], "am-diag.diff/1");
    assert!(d["regressions"].as_u64().unwrap() >= 4);
    let rev = bin()
        .args(["diff"])
        .arg(&b)
        .arg(&a)
        .args(["--entity", "player:2"])
        .output()
        .unwrap();
    assert_eq!(
        rev.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rev.stdout)
    );

    std::fs::write(b.join("scenario.json"), r#"{"name":"other"}"#).unwrap();
    let refused = bin().args(["diff"]).arg(&a).arg(&b).output().unwrap();
    assert_eq!(refused.status.code(), Some(1));
}

#[test]
fn replay_matches_live_and_compares_builds() {
    let d = tmp("replay");
    synth(&d, "bad");
    let out_file = d.join("decisions.jsonl");
    let (r, code) = json(
        &["replay", "--json", "--out", out_file.to_str().unwrap()],
        &d,
    );
    assert_eq!(r["schema"], "am-diag.replay/1");
    assert_eq!(code, 0, "{r:#}");
    let e = &r["entities"][0];
    assert!(e["renders"].as_u64().unwrap() > 300);
    assert_eq!(e["live_divergences"], 0);
    let (r2, code2) = json(
        &["replay", "--json", "--compare", out_file.to_str().unwrap()],
        &d,
    );
    assert_eq!(code2, 0);
    assert!(r2["entities"][0]["compare_matched"].as_u64().unwrap() > 300);

    // A tampered "other build" must be reported as divergent.
    let tampered = std::fs::read_to_string(&out_file)
        .unwrap()
        .lines()
        .map(|l| {
            let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
            if v["n"] == 100 {
                v["pos"][0] = serde_json::json!(v["pos"][0].as_f64().unwrap() + 1.0);
            }
            v.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let t = d.join("tampered.jsonl");
    std::fs::write(&t, tampered).unwrap();
    let (r3, code3) = json(&["replay", "--json", "--compare", t.to_str().unwrap()], &d);
    assert_eq!(code3, 4);
    assert_eq!(r3["entities"][0]["compare_divergences"], 1);
}

#[test]
fn report_is_self_contained() {
    let d = tmp("report");
    synth(&d, "bad");
    assert!(bin().arg("report").arg(&d).status().unwrap().success());
    let html = std::fs::read_to_string(d.join("report.html")).unwrap();
    assert!(html.contains("am-diag.summary/1"));
    assert!(html.contains("data:image/png;base64,"));
    assert!(!html.contains("http://") || html.contains("http://www.w3.org/2000/svg"));
    assert!(
        !html.contains("https://"),
        "report must not load anything from the network"
    );
}

#[test]
fn recorder_sample_bundle_loads() {
    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/americasm-diagrun/testdata/sample-run");
    if !sample.exists() {
        return; // branch without the recorder
    }
    let (s, _) = json(&["summary", "--json"], &sample);
    assert_eq!(s["participants"].as_array().unwrap().len(), 3);
    let det = s["incident_counts"].as_object().unwrap();
    assert!(det.contains_key("ped_frozen"), "{det:?}");
    let report = tmp("sample-report.html");
    assert!(
        bin()
            .arg("report")
            .arg(&sample)
            .arg("-o")
            .arg(&report)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn tolerates_garbage_lines_and_gzip() {
    use std::io::Write;
    let d = tmp("garbage");
    synth(&d, "good");
    let loco = d.join("client-B/locomotion.jsonl");
    let mut text = std::fs::read(&loco).unwrap();
    text.extend_from_slice(
        b"{not json\n\n{\"event\":\"sync.remote.body\",\"mono_us\":1,\"entity\":\"player:2\"\n",
    );
    // Store it gzip-compressed instead, truncated tail included.
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(&text).unwrap();
    std::fs::write(d.join("client-B/locomotion.jsonl.gz"), z.finish().unwrap()).unwrap();
    std::fs::remove_file(&loco).unwrap();
    let (s, _) = json(&["summary", "--json"], &d);
    assert!(s["bad_lines"]["client-B/locomotion"].as_u64().unwrap() >= 2);
    let p2 = s["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity"] == "player:2")
        .unwrap();
    assert!(p2["body_samples"].as_u64().unwrap() > 300);
}

fn frozen_record(dir: &Path) -> serde_json::Value {
    let (s, _) = json(&["summary", "--json"], dir);
    s["incident_records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["detector"] == "ped_frozen")
        .cloned()
        .unwrap_or_else(|| panic!("no ped_frozen record: {:#}", s["incident_records"]))
}

#[test]
fn incident_walk_attributes_injected_faults_to_their_stage() {
    for (fault, stage, category) in [
        ("none", 21, "NATIVE_TASK"),
        ("server", 9, "SERVER_AUTHORITY"),
        ("decode", 12, ""),
        ("interp", 15, ""),
    ] {
        let d = tmp(&format!("fault-{fault}"));
        let ok = bin()
            .arg("synth")
            .arg(&d)
            .args(["--quality", "bad", "--fault", fault])
            .status()
            .unwrap();
        assert!(ok.success());
        let r = frozen_record(&d);
        assert_eq!(r["schema"], "am-diag.incident/1");
        assert_eq!(r["attribution"], "FAIL", "{fault}: {r:#}");
        assert_eq!(r["first_divergent_stage"]["index"], stage, "{fault}: {r:#}");
        if !category.is_empty() {
            assert_eq!(r["first_divergent_stage"]["category"], category, "{fault}");
        }
        assert!(r["missing_stages"].as_array().unwrap().is_empty());
        let confirmed = r["suspected_root_cause"]["confirmed"].as_array().unwrap();
        assert_eq!(confirmed[0]["stage"], stage, "{fault}");
        assert!(r["incident_id"].as_str().unwrap().starts_with("inc-"));
        assert_eq!(r["verification_status"], "unverified");
    }
}

#[test]
fn missing_stage_before_divergence_is_inconclusive() {
    let d = tmp("gap");
    let ok = bin()
        .arg("synth")
        .arg(&d)
        .args(["--quality", "bad", "--fault", "server"])
        .status()
        .unwrap();
    assert!(ok.success());
    for e in std::fs::read_dir(d.join("server")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "jsonl") {
            let s = std::fs::read_to_string(&p).unwrap();
            let kept: String = s
                .lines()
                .filter(|l| !l.contains("\"sync.server.accept\""))
                .map(|l| format!("{l}\n"))
                .collect();
            std::fs::write(&p, kept).unwrap();
        }
    }
    let r = frozen_record(&d);
    assert_eq!(r["attribution"], "INCONCLUSIVE", "{r:#}");
    assert_eq!(r["missing_stages"], serde_json::json!([9]));
    assert!(
        r["suspected_root_cause"]["confirmed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn detector_coverage_reports_inputs() {
    let d = tmp("coverage");
    synth(&d, "bad");
    let (s, _) = json(&["summary", "--json"], &d);
    let cov = s["detector_coverage"].as_array().unwrap();
    assert!(!cov.is_empty());
    for c in cov {
        let st = c["status"].as_str().unwrap();
        assert!(
            ["PASS", "NOT_APPLICABLE"].contains(&st),
            "full synthetic run should not lack inputs: {c:#}"
        );
    }
}

#[test]
fn jump_without_leg_animation_is_caught_and_animated_jump_is_clean() {
    let run = |fault: &str| {
        let d = tmp(&format!("jump-{fault}"));
        let ok = bin()
            .arg("synth")
            .arg(&d)
            .args(["--quality", "good", "--fault", fault])
            .status()
            .unwrap();
        assert!(ok.success());
        json(&["summary", "--json"], &d)
    };

    let (s, code) = run("jump");
    assert_eq!(s["result"], "FAIL", "{:#}", s["incident_counts"]);
    assert_eq!(code, 4);
    assert_eq!(
        s["incident_counts"],
        serde_json::json!({"leg_pose_mismatch": 1}),
        "only the legs should fire"
    );
    let inc = &s["incidents"][0];
    assert_eq!(inc["entity"], "player:2");
    assert!(
        (1.0..1.6).contains(&inc["start_s"].as_f64().unwrap()),
        "{inc:#}"
    );
    let r = &s["incident_records"][0];
    assert_eq!(r["category"], "ANIMATION");
    assert_eq!(r["attribution"], "INCONCLUSIVE");
    assert_eq!(r["suspected_root_cause"]["hypotheses"][0]["stage"], 23);

    let (s, code) = run("jump-ok");
    assert_eq!(s["result"], "PASS", "{:#}", s["incident_counts"]);
    assert_eq!(code, 0);
}

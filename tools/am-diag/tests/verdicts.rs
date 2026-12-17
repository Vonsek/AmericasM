//! Run results: PASS, FAIL, INCONCLUSIVE, MISSING_DATA, UNSUPPORTED, INVALID_SESSION.
//!
//! The core rule under test: a run without the measurements a check needs is never a pass.
//! `fixtures/schema-drift-23` is the 23-record synthetic bundle of the Codex AM40-DIAG-SCHEMA
//! audit (recorder spellings). The 3.3.1 analyser found 0 incidents in it; the three planted
//! problems must stay found.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn summary(dir: &Path) -> (Value, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_am-diag"))
        .args(["summary", "--json"])
        .arg(dir)
        .output()
        .unwrap();
    let s: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&out.stderr));
    });
    (s, out.status.code().unwrap())
}

fn check<'a>(s: &'a Value, name: &str) -> &'a Value {
    s["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == name)
        .unwrap_or_else(|| panic!("no check {name}: {:#}", s["checks"]))
}

/// Writes a one-client bundle from (stream, record) pairs with envelope fields filled in.
fn bundle(name: &str, records: &[(&str, Value)], manifest: Option<Value>) -> PathBuf {
    let root = std::env::temp_dir().join(format!("am-diag-verdict-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("client-B");
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(m) = manifest {
        std::fs::write(dir.join("manifest.json"), m.to_string()).unwrap();
    }
    let mut files: std::collections::BTreeMap<&str, String> = Default::default();
    for (i, (stream, rec)) in records.iter().enumerate() {
        let mut r = rec.clone();
        let o = r.as_object_mut().unwrap();
        let mono = 100_000 * (i as i64 + 1);
        o.entry("mono_us").or_insert(json!(mono));
        o.entry("utc_us")
            .or_insert(json!(1_800_000_000_000_000_i64 + mono));
        o.entry("rec").or_insert(json!(i + 1));
        o.entry("frame_id").or_insert(json!(i + 1));
        o.entry("client_id").or_insert(json!("B"));
        let f = files.entry(stream).or_default();
        f.push_str(&r.to_string());
        f.push('\n');
    }
    for (stream, text) in files {
        std::fs::write(dir.join(format!("{stream}.jsonl")), text).unwrap();
    }
    root
}

fn in_world() -> Vec<(&'static str, Value)> {
    vec![
        (
            "scenario",
            json!({"event": "state", "in_creator": false, "loading": false, "world_ready": true}),
        ),
        (
            "scenario",
            json!({"event": "marker", "name": "scenario_start"}),
        ),
    ]
}

fn feet(x: f64, contact: Option<Value>) -> (&'static str, Value) {
    let mut r = json!({
        "event": "sync.remote.feet", "entity": "player:2", "entity_type": "player",
        "net_id": 2, "instance_id": 7, "left_foot_pos": [x, 0.0, 0.0],
    });
    if let Some(c) = contact {
        for (k, v) in c.as_object().unwrap() {
            r[k] = v.clone();
        }
    }
    ("locomotion", r)
}

fn body() -> (&'static str, Value) {
    (
        "locomotion",
        json!({"event": "sync.remote.body", "entity": "player:2", "entity_type": "player",
               "net_id": 2, "instance_id": 7, "target_pos": [0, 0, 0],
               "body_after": [0, 0, 0], "position_error_m": 0.0}),
    )
}

#[test]
fn codex_23_record_fixture_finds_all_three_planted_problems() {
    let (s, code) = summary(&fixture("schema-drift-23"));
    assert_eq!(s["result"], "FAIL", "{:#}", s["checks"]);
    assert_eq!(code, 4);
    let inc = s["incidents"].as_array().unwrap();
    let find = |det: &str| {
        inc.iter()
            .find(|i| i["detector"] == det)
            .unwrap_or_else(|| panic!("{det} missing: {inc:#?}"))
    };
    let slide = find("foot_sliding");
    assert_eq!(slide["entity"], "player:2");
    assert!((slide["value"].as_f64().unwrap() - 0.16).abs() < 1e-3);
    assert_eq!(slide["evidence"], "measured");
    let back = find("ped_backstep");
    assert_eq!(back["entity"], "player:2");
    assert!((back["value"].as_f64().unwrap() + 1.0).abs() < 1e-3);
    assert!(back["duration_ms"].as_f64().unwrap() >= 199.0);
    let dup = find("duplicate_entity");
    assert_eq!(dup["entity"], "vehicle:20");
    assert_eq!(dup["value"], 2.0);
    assert_eq!(inc.len(), 3, "{inc:#?}");

    // player:3 has foot positions but no contact information: never a measured slide.
    let p3 = s["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity"] == "player:3")
        .unwrap();
    assert!(p3["foot_slide_max_m"].is_null());
    assert_eq!(p3["foot_samples_without_contact"], 6);
    // vehicle:14: 12 m/s target vs 9 m/s body, read through target/body_speed_mps.
    let v14 = s["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity"] == "vehicle:14")
        .unwrap();
    assert_eq!(v14["engine_vs_network_speed_mps"]["max"], 3.0);
    assert_eq!(s["schema_compat"]["joined_target_vel"], 3);
    assert_eq!(s["schema_compat"]["unknown_fields"], 0);
    // One client only: the sender and server are not evidence.
    assert_eq!(check(&s, "observers")["status"], "INCONCLUSIVE");
}

#[test]
fn creator_session_is_invalid() {
    let (s, code) = summary(&fixture("schema-drift-creator"));
    assert_eq!(s["result"], "INVALID_SESSION");
    assert_eq!(s["verdict"], "fail");
    assert_eq!(code, 8);
}

#[test]
fn empty_bundle_is_invalid_not_pass() {
    let d = bundle("empty", &[], None);
    std::fs::write(d.join("client-B/locomotion.jsonl"), "").unwrap();
    let (s, code) = summary(&d);
    assert_eq!(s["result"], "INVALID_SESSION");
    assert_eq!(code, 8);
}

#[test]
fn in_world_without_measurements_is_missing_data() {
    let d = bundle("nodata", &in_world(), None);
    let (s, code) = summary(&d);
    assert_eq!(s["result"], "MISSING_DATA", "{:#}", s["checks"]);
    assert_eq!(s["verdict"], "warn");
    assert_eq!(code, 6);
    assert_eq!(check(&s, "position_sync")["status"], "MISSING_DATA");
    assert_eq!(s["incidents"].as_array().unwrap().len(), 0);
}

#[test]
fn foot_positions_without_contact_are_inconclusive() {
    let mut r = in_world();
    r.extend([body(), feet(0.0, None), feet(0.3, None), feet(0.6, None)]);
    let d = bundle("nocontact", &r, None);
    let (s, _) = summary(&d);
    assert_eq!(check(&s, "foot_sliding")["status"], "INCONCLUSIVE");
    assert_ne!(s["result"], "PASS");
    assert!(
        s["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["detector"] != "foot_sliding")
    );
}

#[test]
fn estimated_contact_slide_is_reported_but_not_confirmed() {
    let est = |c: bool| Some(json!({"left_contact_est": c, "left_contact_conf": 0.9}));
    let mut r = in_world();
    r.extend([
        body(),
        feet(0.0, est(true)),
        feet(0.3, est(true)),
        feet(0.3, est(false)),
    ]);
    let d = bundle("estimate", &r, None);
    let (s, _) = summary(&d);
    let slide = s["incidents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["detector"] == "foot_sliding")
        .expect("estimated slide still listed");
    assert_eq!(slide["evidence"], "estimated");
    assert_eq!(check(&s, "foot_sliding")["status"], "INCONCLUSIVE");
}

#[test]
fn low_confidence_estimate_is_no_contact() {
    let est = |c: bool| Some(json!({"left_contact_est": c, "left_contact_conf": 0.2}));
    let mut r = in_world();
    r.extend([body(), feet(0.0, est(true)), feet(0.3, est(true))]);
    let (s, _) = summary(&bundle("lowconf", &r, None));
    assert!(
        s["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["detector"] != "foot_sliding")
    );
    assert_eq!(check(&s, "foot_sliding")["status"], "INCONCLUSIVE");
}

#[test]
fn null_or_string_contact_is_not_contact() {
    for v in [json!(null), json!("true"), json!(1)] {
        let c = Some(json!({ "left_contact": v }));
        let mut r = in_world();
        r.extend([
            body(),
            feet(0.0, c.clone()),
            feet(0.5, c.clone()),
            feet(0.6, c),
        ]);
        let (s, _) = summary(&bundle("badcontact", &r, None));
        assert_eq!(check(&s, "foot_sliding")["status"], "INCONCLUSIVE", "{v}");
    }
}

#[test]
fn analyser_spellings_of_3_3_1_still_read() {
    // am-diag 3.3.1 synthetic spellings: *_foot_position, *_foot_contact, `instance`.
    let mut r = in_world();
    r.push(body());
    for (x, c) in [(0.0, true), (0.2, true), (0.21, false)] {
        r.push((
            "locomotion",
            json!({"event": "sync.remote.feet", "entity": "player:2", "entity_type": "player",
                   "net_id": 2, "instance": 7, "left_foot_position": [x, 0, 0],
                   "left_foot_contact": c}),
        ));
    }
    let (s, _) = summary(&bundle("legacy", &r, None));
    assert_eq!(check(&s, "foot_sliding")["status"], "FAIL");
    let t = &s["schema_compat"]["translated"];
    assert_eq!(t["left_foot_position -> feet.left.pos"], 3, "{t}");
    assert_eq!(t["instance -> identity.instance"], 3, "{t}");
}

#[test]
fn newer_record_schema_is_unsupported() {
    let mut r = in_world();
    r.push(body());
    let d = bundle(
        "future",
        &r,
        Some(json!({"record_schema": "americasm.diag.record/99"})),
    );
    let (s, code) = summary(&d);
    assert_eq!(s["result"], "UNSUPPORTED", "{:#}", s["checks"]);
    assert_eq!(code, 7);
    assert!(
        s["schema_compat"]["unsupported"]
            .as_str()
            .unwrap()
            .contains("99")
    );
}

#[test]
fn unknown_recorder_fields_are_listed() {
    let mut r = in_world();
    let (st, mut b) = body();
    b["brand_new_field"] = json!(1);
    r.push((st, b));
    let (s, _) = summary(&bundle("drift", &r, None));
    assert_eq!(s["schema_compat"]["unknown_fields"], 1);
    assert_eq!(
        s["schema_compat"]["unknown_examples"][0],
        "sync.remote.body: brand_new_field"
    );
}

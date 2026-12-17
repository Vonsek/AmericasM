//! Regressions from real QA40 runs (2026-12-17, client B observing player:1).
//!
//! The fixtures were cut with `am-diag import-qa` from Codex's motion-chapter archives:
//! - `real-qa/7b241a75-turn`: 13:15:42Z..13:15:56Z, turn delay plus low-ankle slide.
//! - `real-qa/5ff1577f-vault`: 13:26:17.5Z..13:27:01Z, jump/vault leg pose plus the copy
//!   that kept walking while its target stood still.
//!
//! The numbers asserted are the ones Codex measured by hand for those bugs. They come from
//! position-only logs, so the foot slide must stay estimated (INCONCLUSIVE), never FAIL.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/real-qa")
        .join(name)
}

fn summary(name: &str) -> (Value, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_am-diag"))
        .args(["summary", "--json"])
        .arg(fixture(name))
        .output()
        .unwrap();
    let s: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    (s, out.status.code().unwrap())
}

fn incidents<'a>(s: &'a Value, detector: &str) -> Vec<&'a Value> {
    s["incidents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["detector"] == detector && i["participant"] == "client-B")
        .collect()
}

fn check_status(s: &Value, name: &str) -> String {
    s["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == name)
        .map(|c| c["status"].as_str().unwrap().to_string())
        .unwrap_or_else(|| panic!("no check {name}"))
}

fn val(i: &Value) -> f64 {
    i["value"].as_f64().unwrap()
}

#[test]
fn turn_delay_of_about_one_and_a_half_seconds() {
    let (s, _) = summary("7b241a75-turn");
    let t = incidents(&s, "turn_delay");
    assert!(
        t.iter().any(|i| (1.28..=1.6).contains(&val(i))),
        "turn_delay values: {:?}",
        t.iter().map(|i| val(i)).collect::<Vec<_>>()
    );
}

#[test]
fn low_ankle_slide_40_cm_with_4_mm_height_is_estimated_only() {
    let (s, code) = summary("7b241a75-turn");
    let f = incidents(&s, "foot_sliding");
    let hit = f
        .iter()
        .find(|i| (0.39..=0.42).contains(&val(i)))
        .unwrap_or_else(|| panic!("foot_sliding: {f:?}"));
    assert_eq!(hit["evidence"], "estimated");
    assert!(hit["details"].as_str().unwrap().contains("4 mm"));
    // Position-only evidence: the foot check never fails on it.
    assert_eq!(check_status(&s, "foot_sliding"), "INCONCLUSIVE");
    // The run still fails because of measured problems elsewhere.
    assert_eq!(s["result"], "FAIL");
    assert_eq!(code, 4);
}

#[test]
fn copy_walks_26_m_while_target_stands_still() {
    let (s, _) = summary("5ff1577f-vault");
    let m = incidents(&s, "moving_while_target_still");
    let hit = m
        .iter()
        .find(|i| (26.0..=27.0).contains(&val(i)))
        .unwrap_or_else(|| panic!("moving_while_target_still: {m:?}"));
    let d = hit["details"].as_str().unwrap();
    let target_m: f64 = d
        .split("target moved ")
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("details: {d}"));
    assert!(target_m < 0.05, "{d}");
}

#[test]
fn legs_animated_on_actor_but_flat_on_observer() {
    let (s, _) = summary("5ff1577f-vault");
    let l = incidents(&s, "leg_pose_mismatch");
    assert!(
        l.iter().any(|i| {
            let d = i["details"].as_str().unwrap();
            d.contains("30.9 cm") && d.contains("copy 0.5 cm")
        }),
        "leg_pose_mismatch: {l:?}"
    );
}

#[test]
fn copy_left_behind_during_vault() {
    // Observer's own vault window (13:26:20.72..21.92 plus grace): the copy falls ~2 m
    // further behind while the target vaults ~3 m.
    let (s, _) = summary("5ff1577f-vault");
    let a = incidents(&s, "action_follow_error");
    let hit = a
        .iter()
        .find(|i| i["details"].as_str().unwrap().starts_with("vault:"))
        .unwrap_or_else(|| panic!("action_follow_error: {a:?}"));
    assert!((2.8..=3.3).contains(&val(hit)), "{hit}");
}

#[test]
fn vault_window_shows_large_position_error() {
    // Independently of the action windows, the deviation must also surface as a plain
    // position error.
    let (s, _) = summary("5ff1577f-vault");
    let p = incidents(&s, "ped_position_error");
    assert!(
        p.iter().any(|i| val(i) >= 2.8),
        "ped_position_error: {:?}",
        p.iter().map(|i| val(i)).collect::<Vec<_>>()
    );
}

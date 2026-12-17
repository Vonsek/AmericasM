//! Recorder ↔ analyser compatibility.
//!
//! Drives the real recorder (`americasm-diagrun`, compiled in) through every emitter with every
//! optional field filled, then checks the bundle it wrote:
//!
//! 1. every field the recorder wrote is in the shared vocabulary (`americasm-diagschema`), so a
//!    renamed or new recorder field fails here instead of silently reading as "no data";
//! 2. the analyser actually uses the measurements (feet with native contact, instance ids,
//!    vehicle speeds) and reaches a verdict from them.
//!
//! When this fails after a recorder change: map the new spelling in
//! `crates/americasm-diagschema/src/lib.rs` (`FIELDS` when the analyser should read it,
//! `PASSTHROUGH` when it is known but unused). Never rename to make the test pass.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use americasm_diagrun::sync::{
    self, ActionPhase, Body, Correction, Ent, Feet, Interp, Pose, Src, Stage, VehBody,
};
use americasm_diagrun::{Level, Settings};

fn record_everything() -> PathBuf {
    let root = std::env::temp_dir().join(format!("am-diag-compat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let settings = Settings {
        level: Level::Full,
        dir: Some(root.clone()),
        run_id: Some("compat".into()),
        tag: Some("B".into()),
        sample_ms: 50,
        max_mb: 16,
        hud: 0,
        skip: Vec::new(),
    };
    let dir = americasm_diagrun::init_with(settings, "client", None, |r| {
        r.str("git_sha", "compat-test");
    })
    .expect("recorder starts (feature `enabled`)");

    sync::scenario_state(|r| {
        r.bool("in_creator", false)
            .bool("loading", false)
            .bool("world_ready", true);
    });
    sync::marker("scenario_start", |_| {});

    let ent = Ent {
        generation: Some(3),
        owner: Some(1),
        bucket: Some(0),
        epoch: Some(4),
        model: Some(0x705e61f2),
        instance: Some(7),
        entity_valid: Some(true),
        streamed_in: Some(true),
        ..Ent::player(2)
    };
    let src = Src {
        source_tick: Some(1000),
        seq: Some(20),
        snapshot: Some(5),
        server_tick: Some(900),
        server_ms: Some(15_000),
    };
    let pose = Pose {
        pos: [1.0, 2.0, 3.0],
        vel: Some([1.0, 0.0, 0.0]),
        yaw_rad: Some(0.5),
        rot: Some([0.0, 0.0, 0.0, 1.0]),
    };
    for st in [
        Stage::LocalSample,
        Stage::LocalPublish,
        Stage::ServerReceive,
        Stage::ServerAccept,
        Stage::ServerReject,
        Stage::ServerPublish,
        Stage::RemoteReceive,
        Stage::RemoteInterpolate,
        Stage::RemoteApply,
    ] {
        sync::stage(st, &ent, &src, &pose, |_| {});
    }
    for i in 0..4u32 {
        let x = 0.1 * i as f32;
        sync::body(
            &ent,
            &Body {
                target: pose,
                body_before: Some([x, 0.0, 0.0]),
                body_after: Some([x, 0.0, 0.0]),
                body_yaw_rad: Some(0.4),
                body_vel: Some([1.0, 0.0, 0.0]),
                command: Some("move_task"),
                prev_command: Some("idle"),
                command_age_ms: Some(10),
                renew_reason: Some("target_moved"),
                cancel_reason: Some("none"),
                native_accepted: Some(true),
                native_executing: Some(true),
                move_blend_desired: Some(2.0),
                move_blend_actual: Some(2.0),
                gait: Some("run"),
                forced_write: Some(false),
                correction: Some(Correction {
                    vector: [0.1, 0.0, 0.0],
                    reason: "drift",
                    hard: false,
                }),
                stall_ms: Some(0),
                recovery_attempts: Some(0),
                grounded: Some(true),
                ground_z: Some(0.0),
                vertical_vel_mps: Some(0.0),
                src,
            },
        );
        sync::feet(
            &ent,
            &Feet {
                left_foot_pos: Some([x, 0.0, 0.0]),
                right_foot_pos: Some([x, 0.2, 0.0]),
                left_foot_vel: Some([0.0; 3]),
                right_foot_vel: Some([0.0; 3]),
                left_contact: Some(true),
                right_contact: Some(i == 0),
                left_contact_est: Some((true, 0.9)),
                right_contact_est: Some((false, 0.6)),
                pelvis_pos: Some([x, 0.1, 1.0]),
                anim_phase: Some(0.25),
                root_motion_delta: Some([0.0; 3]),
                applied_transform_delta: Some([0.0; 3]),
                unavailable: &[],
            },
        );
    }
    sync::interp(
        &ent,
        &Interp {
            source_ms: Some(1),
            arrival_ms: Some(2),
            clock_offset_ms: Some(0.5),
            clock_offset_uncertainty_ms: Some(1.0),
            sample_age_ms: Some(30.0),
            interp_delay_ms: Some(100.0),
            render_ms: Some(3),
            buffer_depth: Some(4),
            oldest_ms: Some(1),
            newest_ms: Some(3),
            alpha: Some(0.5),
            extrapolation_ms: Some(0.0),
            extrapolation_m: Some(0.0),
            accepted: Some(true),
            rejection: Some("duplicate"),
            src,
        },
    );
    let id = sync::new_action_id();
    sync::action(
        &ent,
        ActionPhase::Started,
        id,
        "vault",
        Some([0.0; 3]),
        |_| {},
    );
    let veh = Ent {
        instance: Some(9),
        ..Ent::vehicle(14)
    };
    sync::vehicle(
        &veh,
        &VehBody {
            target: Some(Pose {
                pos: [0.0; 3],
                vel: Some([12.0, 0.0, 0.0]),
                yaw_rad: Some(0.0),
                rot: Some([0.0, 0.0, 0.0, 1.0]),
            }),
            body: Some(Pose {
                pos: [0.0; 3],
                vel: Some([9.0, 0.0, 0.0]),
                yaw_rad: Some(0.0),
                rot: Some([0.0, 0.0, 0.0, 1.0]),
            }),
            ang_vel: Some([0.0; 3]),
            steer: Some(0.0),
            throttle: Some(1.0),
            brake: Some(0.0),
            handbrake: Some(false),
            rpm: Some(0.5),
            gear: Some(2),
            engine_health: Some(1000.0),
            body_health: Some(1000.0),
            engine_on: Some(true),
            src,
        },
        |_| {},
    );
    let dup = Ent {
        generation: Some(3),
        ..Ent::vehicle(20)
    };
    for (what, inst) in [("spawned", 77), ("destroyed", 88), ("spawned", 90)] {
        let e = Ent {
            instance: Some(inst),
            ..dup
        };
        sync::lifecycle(&e, what, Some("compat"), |_| {});
    }
    sync::ownership(&ent, "begin", Some(1), Some(2), Some(5), Some("compat"));
    sync::seat(
        &ent,
        "change",
        2,
        Some(0),
        Some(0),
        Some(-1),
        Some("compat"),
    );
    sync::marker("scenario_end", |_| {});
    americasm_diagrun::finish(Duration::from_secs(5));
    dir.parent().unwrap().to_path_buf()
}

fn jsonl_records(dir: &Path) -> Vec<(String, serde_json::Map<String, serde_json::Value>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            out.extend(jsonl_records(&p));
        } else if p.extension().is_some_and(|e| e == "jsonl") {
            let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
            for line in std::fs::read_to_string(&p).unwrap().lines() {
                if let Ok(serde_json::Value::Object(m)) = serde_json::from_str(line) {
                    out.push((stem.clone(), m));
                }
            }
        }
    }
    out
}

#[test]
fn recorder_fields_are_all_in_the_shared_schema_and_analysed() {
    let run = record_everything();
    let recs = jsonl_records(&run);
    assert!(
        recs.len() > 20,
        "recorder wrote only {} records",
        recs.len()
    );

    let mut unknown = BTreeSet::new();
    for (stream, r) in &recs {
        let event = r.get("event").and_then(|v| v.as_str()).unwrap_or("");
        for key in r.keys() {
            if !americasm_diagschema::known(event, key) {
                unknown.insert(format!("{stream}/{event}: {key}"));
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "recorder fields missing from americasm-diagschema (map them in FIELDS or PASSTHROUGH):\n{}",
        unknown.into_iter().collect::<Vec<_>>().join("\n")
    );

    // The analyser must see what the recorder measured.
    let out = Command::new(env!("CARGO_BIN_EXE_am-diag"))
        .args(["summary", "--json"])
        .arg(&run)
        .output()
        .unwrap();
    let s: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "summary json: {e}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let ent = |k: &str| {
        s["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["entity"] == k)
            .unwrap_or_else(|| panic!("{k} not tracked: {s:#}"))
            .clone()
    };
    let p2 = ent("player:2");
    assert_eq!(p2["foot_contact_source"], "native", "{p2:#}");
    assert!(p2["foot_slide_max_m"].as_f64().unwrap() > 0.25, "{p2:#}");
    let v14 = ent("vehicle:14");
    assert!(
        (v14["engine_vs_network_speed_mps"]["max"].as_f64().unwrap() - 3.0).abs() < 1e-3,
        "{v14:#}"
    );
    let counts = &s["incident_counts"];
    assert!(counts.get("foot_sliding").is_some(), "{counts}");
    // vehicle:20 retired instance 88 while 77 was alive: only readable through `instance_id`.
    assert_eq!(counts["duplicate_entity"], 1, "{counts}");
    assert_eq!(s["result"], "FAIL");
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(
        s["schema_compat"]["unknown_fields"], 0,
        "{:#}",
        s["schema_compat"]
    );
}

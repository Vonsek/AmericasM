//! Writes one participant of a synthetic run bundle, for tools and tests:
//!
//! ```text
//! cargo run -p americasm-diagrun --features enabled --example sample_run -- <dir> server
//! cargo run -p americasm-diagrun --features enabled --example sample_run -- <dir> client-A
//! cargo run -p americasm-diagrun --features enabled --example sample_run -- <dir> client-B
//! ```
//!
//! Scenario: player 2 (on client A) walks east at 2 m/s for 6 s, turns 180° at 3 s; client B's
//! copy of player 2 freezes for 600 ms at 4 s (a `ped_frozen` incident) and hard-snaps back. The
//! times are fixed (`BASE_MS`) so the three participants line up.

use std::time::Duration;

use americasm_diagrun::sync::{self, ActionPhase, Body, Correction, Ent, Interp, Pose, Src, Stage};
use americasm_diagrun::{self as dr, Level, Settings};

const TICKS: u32 = 180; // 6 s at 30 Hz
const DT_MS: u64 = 33;

fn walker(tick: u32) -> ([f32; 3], f32, [f32; 3]) {
    let t = tick as f32 / 30.0;
    // East for 3 s, then back west.
    if t < 3.0 {
        ([2.0 * t, 0.0, 30.0], 0.0, [2.0, 0.0, 0.0])
    } else {
        (
            [6.0 - 2.0 * (t - 3.0), 0.0, 30.0],
            std::f32::consts::PI,
            [-2.0, 0.0, 0.0],
        )
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .expect("usage: sample_run <dir> <server|client-A|client-B>");
    let tag = args.next().expect("tag");
    let role = if tag == "server" { "server" } else { "client" };
    let settings = Settings {
        level: Level::Full,
        dir: Some(dir.into()),
        run_id: Some("sample-run".into()),
        tag: Some(tag.clone()),
        sample_ms: 1000,
        max_mb: 64,
        hud: 0,
        skip: Vec::new(),
    };
    dr::init_with(settings, role, None, |m| {
        m.str("note", "synthetic sample bundle (examples/sample_run.rs)")
            .bool("synthetic", true);
    })
    .expect("diag recording (build with --features enabled)");

    let p2 = Ent {
        owner: Some(2),
        bucket: Some(0),
        model: Some(0x705e_61f2),
        ..Ent::player(2)
    };
    sync::scenario_state(|r| {
        r.bool("in_creator", false)
            .bool("world_ready", true)
            .uint("bucket", 0)
            .bool("loading", false);
    });
    if tag == "client-A" {
        sync::marker("walk_east", |_| {});
    }
    for tick in 0..TICKS {
        sync::next_frame();
        let (pos, yaw, vel) = walker(tick);
        let src = Src {
            source_tick: Some(tick * DT_MS as u32),
            seq: Some(tick),
            ..Src::default()
        };
        let pose = Pose {
            pos,
            vel: Some(vel),
            yaw_rad: Some(yaw),
            rot: None,
        };
        match tag.as_str() {
            "client-A" => {
                if tick == 90 {
                    sync::marker("pivot_180", |_| {});
                }
                sync::stage(Stage::LocalSample, &p2, &src, &pose, |_| {});
                sync::stage(Stage::LocalPublish, &p2, &src, &pose, |r| {
                    r.uint("bytes", 64);
                });
            }
            "server" => {
                let s = Src {
                    server_tick: Some(tick),
                    ..src
                };
                sync::stage(Stage::ServerReceive, &p2, &s, &pose, |r| {
                    r.uint("from", 2);
                });
                sync::stage(Stage::ServerAccept, &p2, &s, &pose, |_| {});
                sync::stage(Stage::ServerPublish, &p2, &s, &pose, |r| {
                    r.uint("observer", 3);
                });
                if tick % 30 == 0 {
                    dr::emit(sync::streams::CLOCK, "clock", |r| {
                        r.uint("server_time_ms", u64::from(tick) * DT_MS)
                            .uint("rtt_ms", 0);
                    });
                }
            }
            _ => {
                // Client B renders player 2 100 ms behind.
                let render_tick = tick.saturating_sub(3);
                let (tpos, tyaw, tvel) = walker(render_tick);
                let target = Pose {
                    pos: tpos,
                    vel: Some(tvel),
                    yaw_rad: Some(tyaw),
                    rot: None,
                };
                let s = Src {
                    seq: Some(tick),
                    source_tick: Some(tick * DT_MS as u32),
                    ..Src::default()
                };
                sync::stage(Stage::RemoteReceive, &p2, &s, &pose, |_| {});
                sync::interp(
                    &p2,
                    &Interp {
                        interp_delay_ms: Some(100.0),
                        buffer_depth: Some(3),
                        alpha: Some(0.5),
                        accepted: Some(true),
                        src: s,
                        ..Interp::default()
                    },
                );
                let frozen = (120..138).contains(&tick); // 4.0 s .. 4.6 s
                let snapped = tick == 138;
                let body_pos = if frozen { walker(119).0 } else { tpos };
                let body_vel = if frozen { [0.0, 0.0, 0.0] } else { tvel };
                sync::stage(Stage::RemoteApply, &p2, &s, &target, |r| {
                    r.str("command", "GoToPoint");
                });
                sync::body(
                    &p2,
                    &Body {
                        target,
                        body_after: Some(body_pos),
                        body_yaw_rad: Some(if frozen { 0.0 } else { tyaw }),
                        body_vel: Some(body_vel),
                        command: Some("GoToPoint"),
                        native_accepted: Some(true),
                        native_executing: Some(!frozen),
                        gait: Some("walk"),
                        forced_write: Some(snapped),
                        correction: snapped.then_some(Correction {
                            vector: [2.0, 0.0, 0.0],
                            reason: "stall_recovery",
                            hard: true,
                        }),
                        grounded: Some(true),
                        src: s,
                        ..Body::default()
                    },
                );
                if tick == 60 {
                    sync::action(&p2, ActionPhase::Received, 1, "jump", Some(tpos), |_| {});
                    sync::action(&p2, ActionPhase::Started, 1, "jump", Some(tpos), |_| {});
                }
                if tick == 75 {
                    sync::action(&p2, ActionPhase::Completed, 1, "jump", Some(tpos), |r| {
                        r.num("vertical_mismatch_m", 0.05);
                    });
                }
                if tick == 100 {
                    dr::emit_error("scripts", "script.error", |r| {
                        r.str("resource", "sample-resource")
                            .str("message", "attempt to index a nil value");
                    });
                }
            }
        }
        std::thread::sleep(Duration::from_millis(DT_MS));
    }
    dr::finish(Duration::from_secs(5));
}

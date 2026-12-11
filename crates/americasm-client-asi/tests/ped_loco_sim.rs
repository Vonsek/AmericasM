//! Drives the remote-ped locomotion planner with realistic network targets and counts what the
//! game would be asked to do: move-task re-issues (each restarts the native locomotion), gait
//! changes (walk/run/sprint animation switches) and stops.
//!
//! The engine is modelled as "the ped ends up where we put it, then moves by the velocity we
//! wrote": the planner's own outputs drive it, so the counts reflect the planner's decisions.

use std::time::{Duration, Instant};

use americasm::locomotion::{
    GaitTier, LocomotionCommand, RemotePedLocoState, gait_with_hysteresis,
    plan_remote_ped_locomotion,
};

struct Rng(u64);
impl Rng {
    fn unit(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
    fn noise(&mut self, amp: f32) -> f32 {
        (self.unit() * 2.0 - 1.0) * amp
    }
}

#[derive(Debug, Default)]
struct Counts {
    go_to: u32,
    gait_changes: u32,
    stops: u32,
    snaps: u32,
    max_drift_m: f32,
}

/// `speed_at(t)` is the sender's speed along +X; `noise` is the jitter of the speed the sender's
/// engine reports (foot-plant cadence makes it wobble by about +-0.1 m/s).
fn drive(seconds: f32, speed_at: impl Fn(f32) -> f32, noise: f32, seed: u64) -> Counts {
    let t0 = Instant::now();
    let dt = 1.0 / 60.0;
    let mut rng = Rng(seed);
    let mut st = RemotePedLocoState::with_initial_heading(-std::f32::consts::FRAC_PI_2);
    let mut engine = [0.0f32, 0.0, 10.0];
    let mut target_x = 0.0f32;
    let mut last_gait = GaitTier::Idle;
    let mut c = Counts::default();
    let frames = (seconds / dt) as u32;
    for k in 0..frames {
        let t = k as f32 * dt;
        let v = speed_at(t).max(0.0);
        target_x += v * dt;
        let vel = [
            if v > 0.0 {
                (v + rng.noise(noise)).max(0.0)
            } else {
                0.0
            },
            0.0,
            0.0,
        ];
        let target = [target_x + rng.noise(0.02), rng.noise(0.02), 10.0];
        let now = t0 + Duration::from_secs_f32(t);
        let cmd = plan_remote_ped_locomotion(
            &mut st,
            engine,
            -std::f32::consts::FRAC_PI_2,
            target,
            -std::f32::consts::FRAC_PI_2,
            vel,
            dt,
            false,
            now,
        );
        let (placed, wrote_vel) = match cmd {
            LocomotionCommand::GoToPoint {
                damped_pos,
                tracking_vel_xy,
                ..
            } => {
                c.go_to += 1;
                (damped_pos.unwrap_or(engine), tracking_vel_xy)
            }
            LocomotionCommand::HoldNativeTask {
                damped_pos,
                tracking_vel_xy,
                ..
            } => (damped_pos.unwrap_or(engine), tracking_vel_xy),
            LocomotionCommand::StopAt { .. } => {
                c.stops += 1;
                (engine, Some([0.0, 0.0]))
            }
            LocomotionCommand::AchieveHeading { .. } => (engine, None),
            LocomotionCommand::HardSnap { pos, .. } => {
                c.snaps += 1;
                (pos, Some([0.0, 0.0]))
            }
        };
        if st.last_gait != last_gait {
            c.gait_changes += 1;
            last_gait = st.last_gait;
        }
        let w = wrote_vel.unwrap_or([0.0, 0.0]);
        engine = [placed[0] + w[0] * dt, placed[1] + w[1] * dt, placed[2]];
        let drift = (engine[0] - target[0]).hypot(engine[1] - target[1]);
        if t > 1.0 {
            c.max_drift_m = c.max_drift_m.max(drift);
        }
    }
    c
}

#[test]
fn ped_locomotion_task_and_gait_churn() {
    // (name, speed profile, reported-speed noise, gait changes a player would really make)
    type Case = (&'static str, Box<dyn Fn(f32) -> f32>, f32, u32);
    let cases: [Case; 5] = [
        ("walk 1.8 m/s", Box::new(|_| 1.8), 0.1, 1),
        (
            "jog near walk/run line 2.15",
            Box::new(|t| 2.15 + 0.08 * (t * 1.3).sin()),
            0.1,
            1,
        ),
        (
            "run near run/sprint line 4.65",
            Box::new(|t| 4.65 + 0.1 * (t * 0.9).sin()),
            0.15,
            1,
        ),
        ("sprint 6.5 m/s", Box::new(|_| 6.5), 0.15, 1),
        (
            "walk, run, sprint, stop",
            Box::new(|t| match t {
                t if t < 2.0 => 1.8,
                t if t < 4.0 => 3.5,
                t if t < 6.0 => 6.5,
                _ => 0.0,
            }),
            0.1,
            4,
        ),
    ];
    println!(
        "\n{:<32} {:>8} {:>7} {:>6} {:>6} {:>8}",
        "case (8 s)", "tasks/s", "gaits", "stops", "snaps", "drift m"
    );
    for (i, (name, f, noise, real_gait_changes)) in cases.iter().enumerate() {
        let c = drive(8.0, f, *noise, 0x51ed_2701 + i as u64);
        println!(
            "{:<32} {:>8.2} {:>7} {:>6} {:>6} {:>8.2}",
            name,
            c.go_to as f32 / 8.0,
            c.gait_changes,
            c.stops,
            c.snaps,
            c.max_drift_m
        );
        // Before gait hysteresis, a speed on a boundary flipped the gait ~190 times in 8 s and
        // re-issued the move task ~23 times a second.
        assert_eq!(c.gait_changes, *real_gait_changes, "{name}: gait flapping");
        assert!(c.go_to as f32 / 8.0 <= 2.5, "{name}: move task churn {c:?}");
        assert_eq!(c.snaps, 0, "{name}");
        assert!(c.max_drift_m < 0.25, "{name}: drift {c:?}");
    }
}

#[test]
fn gait_hysteresis_holds_on_boundaries_and_follows_clear_changes() {
    use GaitTier::{Idle, Run, Sprint, Walk};
    // Inside the band the current gait stays.
    assert_eq!(gait_with_hysteresis(2.3, Walk), Walk);
    assert_eq!(gait_with_hysteresis(2.0, Run), Run);
    assert_eq!(gait_with_hysteresis(4.8, Run), Run);
    assert_eq!(gait_with_hysteresis(4.5, Sprint), Sprint);
    assert_eq!(gait_with_hysteresis(0.25, Idle), Idle);
    assert_eq!(gait_with_hysteresis(0.15, Walk), Walk);
    // Clearly past the boundary it changes.
    assert_eq!(gait_with_hysteresis(2.5, Walk), Run);
    assert_eq!(gait_with_hysteresis(1.8, Run), Walk);
    assert_eq!(gait_with_hysteresis(5.0, Run), Sprint);
    assert_eq!(gait_with_hysteresis(0.3, Idle), Walk);
    assert_eq!(gait_with_hysteresis(0.1, Walk), Idle);
    // Skipping a gait (standing to sprint, sprint to stop) is immediate.
    assert_eq!(gait_with_hysteresis(6.0, Idle), Sprint);
    assert_eq!(gait_with_hysteresis(0.0, Sprint), Idle);
    assert_eq!(gait_with_hysteresis(3.0, Idle), Run);
}

/// What one in-game frame of a remote ped looks like, as measured read-only on the live game
/// (orbit bots at 3 m/s, ~21 FPS): the engine first moves the ped by its own walk step (about
/// half the network speed, +-5 cm per frame, ignoring the velocity we write), then our sync
/// writes the position that is rendered.
struct EngineModel {
    /// Engine walk speed as a share of the network speed.
    mover_share: f32,
    /// Per-frame noise of the engine step (m, uniform +-; in-game sd 0.033-0.038 m).
    step_noise_m: f32,
    /// A standing ped the engine keeps pinned here (obstacle / stand-still task), if any.
    pinned_at: Option<[f32; 2]>,
}

struct Visible {
    /// Coefficient of variation of the rendered per-frame speed while walking (%).
    speed_cv_pct: f32,
    /// Mean rendered speed (m/s).
    mean_speed: f32,
    /// Largest rendered distance from the network position (m).
    max_off_m: f32,
    /// Rendered movement of a standing ped (sum of per-frame steps, m).
    standing_travel_m: f32,
}

/// Runs the planner against [`EngineModel`] for `seconds` of an orbit (radius 4 m, `speed`
/// m/s; 0 = standing at the orbit start) at a jittery ~21 FPS and measures what is rendered.
fn render_against_engine(speed: f32, model: &EngineModel, seconds: f32, seed: u64) -> Visible {
    let t0 = Instant::now();
    let mut rng = Rng(seed);
    let mut st = RemotePedLocoState::with_initial_heading(0.0);
    let radius = 4.0f32;
    let omega = speed / radius;
    let target_at = |t: f32| {
        let a = omega * t;
        [radius * a.cos(), radius * a.sin(), 10.0]
    };
    let vel_at = |t: f32| {
        let a = omega * t;
        [-speed * a.sin(), speed * a.cos(), 0.0]
    };
    let mut shown = target_at(0.0);
    let mut t = 0.0f32;
    let mut steps = Vec::new();
    let (mut max_off, mut standing_travel) = (0.0f32, 0.0f32);
    while t < seconds {
        let dt = 0.047 + rng.noise(0.008);
        t += dt;
        let target = target_at(t);
        let vel = vel_at(t);
        // Engine step from what was rendered last frame.
        let engine = match model.pinned_at {
            Some(p) => [p[0], p[1], shown[2]],
            None => {
                let (dx, dy) = (target[0] - shown[0], target[1] - shown[1]);
                let d = dx.hypot(dy).max(1e-6);
                let step =
                    (speed * model.mover_share * dt + rng.noise(model.step_noise_m)).max(0.0);
                let step = step.min(d);
                [shown[0] + dx / d * step, shown[1] + dy / d * step, shown[2]]
            }
        };
        let heading = (-vel[0]).atan2(vel[1]);
        let cmd = plan_remote_ped_locomotion(
            &mut st,
            engine,
            heading,
            target,
            heading,
            vel,
            dt,
            false,
            t0 + Duration::from_secs_f32(t),
        );
        let placed = match cmd {
            LocomotionCommand::GoToPoint { damped_pos, .. }
            | LocomotionCommand::HoldNativeTask { damped_pos, .. } => damped_pos.unwrap_or(engine),
            LocomotionCommand::HardSnap { pos, .. } => pos,
            LocomotionCommand::StopAt { .. } | LocomotionCommand::AchieveHeading { .. } => engine,
        };
        let step = (placed[0] - shown[0]).hypot(placed[1] - shown[1]);
        if t > 1.0 {
            steps.push(step / dt);
            max_off = max_off.max((placed[0] - target[0]).hypot(placed[1] - target[1]));
            standing_travel += step;
        }
        shown = placed;
    }
    let mean = steps.iter().sum::<f32>() / steps.len() as f32;
    let var = steps.iter().map(|s| (s - mean).powi(2)).sum::<f32>() / steps.len() as f32;
    Visible {
        speed_cv_pct: if mean > 0.0 {
            var.sqrt() / mean * 100.0
        } else {
            0.0
        },
        mean_speed: mean,
        max_off_m: max_off,
        standing_travel_m: standing_travel,
    }
}

#[test]
fn remote_walk_renders_smoothly_against_a_slow_engine_walk() {
    // In-game (before): rendered speed CV 18-19 % for orbit bots at 3 m/s (the model: 20 %).
    let engine = EngineModel {
        mover_share: 0.45,
        step_noise_m: 0.066,
        pinned_at: None,
    };
    let runs: Vec<(f32, Visible)> = [1.6f32, 3.0, 6.5]
        .into_iter()
        .enumerate()
        .map(|(i, speed)| {
            (
                speed,
                render_against_engine(speed, &engine, 20.0, 0xa11c_e000 + i as u64),
            )
        })
        .collect();
    for (speed, v) in &runs {
        println!(
            "walk {speed:.1} m/s: rendered speed {:.2} m/s, CV {:.1} %, max off target {:.2} m",
            v.mean_speed, v.speed_cv_pct, v.max_off_m
        );
    }
    for (speed, v) in runs {
        // Before: CV 34.7 / 20.0 / 8.5 % and up to 0.21 / 0.34 / 0.60 m off the network path.
        assert!(
            v.speed_cv_pct < 5.0,
            "{speed} m/s: CV {:.1} %",
            v.speed_cv_pct
        );
        assert!(
            (v.mean_speed - speed).abs() < 0.1 * speed,
            "{speed} m/s: {:.2}",
            v.mean_speed
        );
        assert!(v.max_off_m < 0.05, "{speed} m/s: off {:.2} m", v.max_off_m);
    }
}

#[test]
fn standing_remote_ped_does_not_vibrate_when_the_engine_holds_it() {
    // In-game (before): a standing mirror bot 0.32 m from its network spot, which the engine
    // would not let it reach, was pulled 7 cm and pushed back every frame (model before: 1.52 m
    // of drawn travel in 9 s).
    let target = [4.0f32, 0.0];
    let engine = EngineModel {
        mover_share: 0.0,
        step_noise_m: 0.0,
        pinned_at: Some([target[0] + 0.236, target[1] + 0.214]),
    };
    let v = render_against_engine(0.0, &engine, 10.0, 0x5eed);
    println!(
        "standing, pinned 0.32 m off: rendered travel {:.2} m in 9 s",
        v.standing_travel_m
    );
    assert!(
        v.standing_travel_m < 0.01,
        "travel {:.2} m",
        v.standing_travel_m
    );
}

#[test]
fn a_standing_avatar_that_does_not_turn_gets_its_heading_set() {
    // Live 2026-12-10: an avatar stopped facing 82 degrees off its player and stayed there,
    // because the planner compared against the heading it last asked for, not the ped's own.
    let t0 = Instant::now();
    let mut st = RemotePedLocoState::with_initial_heading(0.0);
    let pos = [0.0f32, 0.0, 10.0];
    let stuck_heading = -1.44f32;
    let mut turns = 0;
    let mut snapped_at = None;
    for k in 0..200u32 {
        let now = t0 + Duration::from_millis(u64::from(k) * 16);
        let cmd = plan_remote_ped_locomotion(
            &mut st,
            pos,
            stuck_heading,
            pos,
            0.0,
            [0.0; 3],
            0.016,
            false,
            now,
        );
        if let LocomotionCommand::AchieveHeading { heading, snap } = cmd {
            assert_eq!(heading, 0.0);
            turns += 1;
            if snap {
                snapped_at = Some(turns);
                break;
            }
        }
    }
    assert_eq!(snapped_at, Some(5), "4 turn tasks, then the heading is set");

    // Once it faces the right way, no more turns.
    let mut st = RemotePedLocoState::with_initial_heading(0.0);
    for k in 0..100u32 {
        let now = t0 + Duration::from_millis(u64::from(k) * 16);
        let cmd =
            plan_remote_ped_locomotion(&mut st, pos, 0.05, pos, 0.0, [0.0; 3], 0.016, false, now);
        assert!(!matches!(cmd, LocomotionCommand::AchieveHeading { .. }));
    }
}

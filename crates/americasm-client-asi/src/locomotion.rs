//! Pure AOB-resolved native RAGE9 ped locomotion tasks, heading blend control, and FiveM
//! `NetBlenderPedNetworkVelocity` blending for standalone `americasm.asi`.
//!
//! Uses direct C++ pool allocation (`CTask::operator new` / `CEvent::operator new`),
//! `CTaskMoveGoToPointAndStandStill` + `CTaskComplexControlMovement`, `CTaskMoveAchieveHeading`,
//! `CEventGivePedTask` -> `CPedIntelligence::AddEvent` (priority 3 = Primary), and
//! `CPedMotionData::SetDesiredHeading` using strictly AOB-resolved RVAs from
//! [`ResolvedExtendedSync`] (zero hardcoded RVAs; degrades cleanly when any symbol is absent).

use std::time::{Duration, Instant};

use americasm_proto::{HitReaction, MAX_ACTION_COORD_ABS, PedActionFlags, PedActionStateV2};

use crate::discovery::{ResolvedExtendedSync, is_readable_range};
use crate::world_sync::{
    LOCO_DAMP_DEADBAND_M, LOCO_DAMP_MAX_SPEED_MPS, LOCO_HARD_SNAP_DIST_M, LOCO_HARD_SNAP_DIST_SQ,
    LOCO_SMOOTH_TIME_SECS, angle_delta_rad, slerp_heading,
};

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;

const INTEL_TASK_TREE_PED_OFF: usize = 0x650;
const CTRL_MOVE_FLAG_4D8_OFF: usize = 0x4d8;
const PED_TASK_PRIORITY_PRIMARY: u32 = 3;
const PED_HANDLE_TYPE_MASK: u32 = 0x003e_0000;
const PED_HANDLE_TYPE_PED: u32 = 0x0006_0000;

/// FiveM `NetBlenderPedNetworkVelocity` vertical divergence threshold (`1.5 m`):
/// below this threshold, live engine `curVel.z` (gravity / stairs / curbs) is strictly preserved!
pub const NET_BLENDER_Z_DIVERGENCE_THRESHOLD_M: f32 = 1.5;

/// Maximum per-axis correction velocity added on top of `targetVel` (`m/s`).
pub const NET_BLENDER_MAX_VEL_DIFF_MPS: f32 = LOCO_DAMP_MAX_SPEED_MPS;

/// Minimum interval between steady-state locomotion task re-issues (`~1.8 Hz`) so walk/run
/// stride animations never restart mid-step.
pub const LOCO_REISSUE_MIN_INTERVAL: Duration = Duration::from_millis(550);

/// Maximum interval before refreshing a long continuous walk/run task (`~0.9 Hz`).
const LOCO_MOVING_REFRESH_INTERVAL: Duration = Duration::from_millis(1100);

/// Minimum interval between native turn-in-place `AchieveHeading` task re-issues (`~3 Hz`).
const LOCO_HEADING_REISSUE_INTERVAL: Duration = Duration::from_millis(320);

/// Re-issue the moving task once the ped is within `2.5 m` of its goal, before the
/// go-to-point-and-stand-still task starts slowing the legs down for the stop.
const LOCO_GOAL_NEAR_SQ: f32 = 2.5 * 2.5;

/// Re-issue moving task when travel direction diverges by more than `0.35 rad` (~20 deg).
const LOCO_DIR_SHIFT_RAD: f32 = 0.35;

/// Forward velocity lead time (`2.5 s`) so walking/running peds maintain unbroken strides. The
/// native task brakes for its stop over the last metres: with a 0.85 s lead the goal was always
/// that close, and the legs moved at 19-45 % of the network speed (`engine_walk`, live
/// 2026-12-10), so the body slid over the ground.
const LOCO_LEAD_TIME_SECS: f32 = 2.5;

/// Maximum forward lead distance (`12 m`: a sprint at 6.5 m/s still has ~5 m left at the 1.1 s
/// refresh).
const LOCO_MAX_LEAD_M: f32 = 12.0;

/// Residual position error above which an idle ped walks into its exact target position.
const LOCO_SETTLE_DIST_SQ: f32 = 0.35 * 0.35;

/// While the remote player moves, the avatar is placed exactly on its network position each
/// frame as long as it is within this distance (or two frames of travel, if more); further away
/// it is pulled in gradually instead of popping.
const LOCO_EXACT_FOLLOW_MAX_DRIFT_M: f32 = 0.6;

/// Heading error threshold above which a standing ped triggers native `AchieveHeading`.
const LOCO_HEADING_TURN_RAD: f32 = 0.22;

/// Turn tasks given to a standing ped that still faces the wrong way before its heading is set
/// directly (live: an avatar stopped facing 80-125 degrees off and the turn task never moved it).
const LOCO_TURN_TRIES_BEFORE_SNAP: u8 = 4;

/// Horizontal speed threshold separating standing idle from walking (`m/s`).
const LOCO_WALK_SPEED_MIN_MPS: f32 = 0.20;

/// Walk/run and run/sprint speed boundaries (`m/s`).
const LOCO_RUN_SPEED_MIN_MPS: f32 = 2.15;
const LOCO_SPRINT_SPEED_MIN_MPS: f32 = 4.65;

/// Half-width of the band around each gait boundary inside which the current gait is kept, so a
/// speed hovering on a boundary does not flip the walk/run/sprint animation (and re-issue the
/// move task) every frame. Idle/walk uses a narrower band so stops stay prompt.
const LOCO_GAIT_HYSTERESIS_MPS: f32 = 0.30;
const LOCO_IDLE_HYSTERESIS_MPS: f32 = 0.08;

/// 16-byte aligned world-space `Vec4(x, y, z, 0.0)` required by RAGE9 task constructors.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
struct AlignedVec4([f32; 4]);

/// 16-byte aligned 25-byte heading packet required by `CPedMotionData::SetDesiredHeading`
/// (`vmovaps xmm0, xmmword ptr [rdi]`).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct HeadingPacket25 {
    data: [u8; 32],
}

impl HeadingPacket25 {
    fn new_for_heading() -> Self {
        let mut pkt = Self { data: [0u8; 32] };
        pkt.data[0x10..0x18].copy_from_slice(&0x3f00_0000_0000_0000u64.to_le_bytes());
        pkt.data[0x18] = 2;
        pkt
    }
}

const _: () = assert!(std::mem::align_of::<AlignedVec4>() == 16);
const _: () = assert!(std::mem::align_of::<HeadingPacket25>() == 16);

#[inline]
fn sanitize_f32(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// FiveM `NetBlenderPedNetworkVelocity` blended velocity calculation:
///
/// `newVelXY = targetVelXY + clamp((predictedPosXY - curPosXY) / smoothTime, -maxDiff, +maxDiff)`
///
/// Strictly **preserves live engine `cur_vel[2]`** (gravity, stairs, curbs, slopes) whenever
/// vertical divergence `|predicted_pos[2] - cur_pos[2]| <= 1.5 m`, and returns `(blended_vel, write_z)`
/// where `write_z == true` ONLY when vertical divergence exceeds `1.5 m`.
#[inline]
pub fn blend_ped_network_velocity(
    cur_pos: [f32; 3],
    cur_vel: [f32; 3],
    predicted_pos: [f32; 3],
    target_vel: [f32; 3],
    smooth_time: f32,
    max_diff: f32,
) -> ([f32; 3], bool) {
    let st = sanitize_f32(smooth_time).max(0.016);
    let md = sanitize_f32(max_diff).max(0.0);

    let dx = sanitize_f32(predicted_pos[0]) - sanitize_f32(cur_pos[0]);
    let dy = sanitize_f32(predicted_pos[1]) - sanitize_f32(cur_pos[1]);
    let dz = sanitize_f32(predicted_pos[2]) - sanitize_f32(cur_pos[2]);

    let corr_x = (dx / st).clamp(-md, md);
    let corr_y = (dy / st).clamp(-md, md);
    let new_vx = sanitize_f32(target_vel[0]) + corr_x;
    let new_vy = sanitize_f32(target_vel[1]) + corr_y;

    let write_z = dz.abs() > NET_BLENDER_Z_DIVERGENCE_THRESHOLD_M;
    let new_vz = if write_z {
        let corr_z = (dz / st).clamp(-md, md);
        sanitize_f32(target_vel[2]) + corr_z
    } else {
        sanitize_f32(cur_vel[2])
    };

    ([new_vx, new_vy, new_vz], write_z)
}

/// Gait tier bucket used to detect walk/run/sprint transitions for immediate task refresh.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GaitTier {
    #[default]
    Idle,
    Walk,
    Run,
    Sprint,
}

/// Per-avatar native locomotion state.
#[derive(Clone, Debug, Default)]
pub struct RemotePedLocoState {
    pub last_task_at: Option<Instant>,
    pub last_task_target: [f32; 3],
    pub last_task_dir_rad: f32,
    pub last_gait: GaitTier,
    pub last_heading_task_at: Option<Instant>,
    /// Continuously slerped heading updated every tick.
    pub smoothed_heading: f32,
    /// Last heading actually written to `CPedMotionData::SetDesiredHeading`.
    pub last_applied_heading: f32,
    /// Internal critically-damped spring velocity (`m/s` in XY) for zero-overshoot tracking.
    pub track_vel_xy: [f32; 2],
    pub active_move_task: bool,
    /// Turn tasks given since the standing ped last faced the right way.
    pub turn_tries: u8,
}

impl RemotePedLocoState {
    pub fn with_initial_heading(heading: f32) -> Self {
        let h = sanitize_f32(heading);
        Self {
            smoothed_heading: h,
            last_applied_heading: h,
            ..Self::default()
        }
    }

    pub fn reset_after_snap(&mut self) {
        self.last_task_at = None;
        self.last_heading_task_at = None;
        self.last_gait = GaitTier::Idle;
        self.track_vel_xy = [0.0; 2];
        self.active_move_task = false;
        self.turn_tries = 0;
    }

    pub fn rollback_failed_move_task(&mut self) {
        self.active_move_task = false;
        self.last_task_at = None;
        self.last_gait = GaitTier::Idle;
    }
}

/// High-level native locomotion action decided for one remote ped tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LocomotionCommand {
    /// Genuine `> 15.0 m` warp/respawn discontinuity or vertical snap -> hard teleport snap.
    HardSnap { pos: [f32; 3], heading: f32 },
    /// Issue native `CTaskMoveGoToPointAndStandStill` + `CTaskComplexControlMovement` (priority 3)
    /// along with continuous critically-damped root position & velocity tracking.
    GoToPoint {
        target: [f32; 3],
        blend_ratio: f32,
        desired_heading: f32,
        damped_pos: Option<[f32; 3]>,
        tracking_vel_xy: Option<[f32; 2]>,
    },
    /// Active moving task transitioned to `Idle` -> clear primary move task cleanly so the ped stops
    /// immediately instead of overshooting toward the stale lead target.
    StopAt { heading: f32 },
    /// Standing still within `0.35 m` with heading delta `>= 0.22 rad` -> `CTaskMoveAchieveHeading`.
    /// `snap`: the turn tasks have not turned the ped; set its heading directly.
    AchieveHeading { heading: f32, snap: bool },
    /// Let RAGE9's active native task animate legs & IK uninterrupted while smoothly closing drift.
    HoldNativeTask {
        desired_heading: f32,
        update_heading: bool,
        damped_pos: Option<[f32; 3]>,
        tracking_vel_xy: Option<[f32; 2]>,
    },
}

/// Maps horizontal speed (`m/s`) to RAGE9 `move_blend_ratio`
/// (`0.0 = still`, `1.0 = walk`, `1.501 = run threshold`, `2.0 = run`, `3.0 = sprint`).
#[inline]
pub fn speed_to_move_blend_ratio(speed_mps: f32) -> (f32, GaitTier) {
    let s = sanitize_f32(speed_mps).max(0.0);
    let gait = if s < LOCO_WALK_SPEED_MIN_MPS {
        GaitTier::Idle
    } else if s < LOCO_RUN_SPEED_MIN_MPS {
        GaitTier::Walk
    } else if s < LOCO_SPRINT_SPEED_MIN_MPS {
        GaitTier::Run
    } else {
        GaitTier::Sprint
    };
    (move_blend_ratio_in_gait(s, gait), gait)
}

/// `move_blend_ratio` for `speed_mps` inside `gait`'s ratio range (clamped to it when the speed
/// sits just outside the gait's speed range, as it does inside a hysteresis band).
#[inline]
pub fn move_blend_ratio_in_gait(speed_mps: f32, gait: GaitTier) -> f32 {
    let s = sanitize_f32(speed_mps).max(0.0);
    let ramp = |lo: f32, hi: f32| ((s - lo) / (hi - lo)).clamp(0.0, 1.0);
    match gait {
        GaitTier::Idle => 0.0,
        GaitTier::Walk => 0.90 + ramp(LOCO_WALK_SPEED_MIN_MPS, LOCO_RUN_SPEED_MIN_MPS) * 0.35,
        GaitTier::Run => 1.60 + ramp(LOCO_RUN_SPEED_MIN_MPS, LOCO_SPRINT_SPEED_MIN_MPS) * 0.75,
        GaitTier::Sprint => {
            2.60 + ramp(LOCO_SPRINT_SPEED_MIN_MPS, LOCO_SPRINT_SPEED_MIN_MPS + 2.60) * 0.40
        }
    }
}

/// Gait for `speed_mps` given the gait currently playing: the gait changes only once the speed
/// is clearly past the boundary between them, so boundary jitter keeps the current animation.
#[inline]
pub fn gait_with_hysteresis(speed_mps: f32, current: GaitTier) -> GaitTier {
    let s = sanitize_f32(speed_mps).max(0.0);
    let (_, raw) = speed_to_move_blend_ratio(s);
    let rank = |g: GaitTier| -> u8 {
        match g {
            GaitTier::Idle => 0,
            GaitTier::Walk => 1,
            GaitTier::Run => 2,
            GaitTier::Sprint => 3,
        }
    };
    let (cur, new) = (rank(current), rank(raw));
    if cur == new || cur.abs_diff(new) > 1 {
        return raw;
    }
    // Adjacent gaits: the boundary between them, and its band.
    let (boundary, band) = match cur.max(new) {
        1 => (LOCO_WALK_SPEED_MIN_MPS, LOCO_IDLE_HYSTERESIS_MPS),
        2 => (LOCO_RUN_SPEED_MIN_MPS, LOCO_GAIT_HYSTERESIS_MPS),
        _ => (LOCO_SPRINT_SPEED_MIN_MPS, LOCO_GAIT_HYSTERESIS_MPS),
    };
    let clearly_past = if new > cur {
        s >= boundary + band
    } else {
        s < boundary - band
    };
    if clearly_past { raw } else { current }
}

/// Computes a forward projection `target + vel_xy * 2.5 s` (clamped to `<= 12 m`).
#[inline]
pub fn compute_lead_target(target_pos: [f32; 3], vel: [f32; 3]) -> [f32; 3] {
    let vx = sanitize_f32(vel[0]);
    let vy = sanitize_f32(vel[1]);
    let mut lx = vx * LOCO_LEAD_TIME_SECS;
    let mut ly = vy * LOCO_LEAD_TIME_SECS;
    let lead_len_sq = lx * lx + ly * ly;
    if lead_len_sq > LOCO_MAX_LEAD_M * LOCO_MAX_LEAD_M {
        let scale = LOCO_MAX_LEAD_M / lead_len_sq.sqrt();
        lx *= scale;
        ly *= scale;
    }
    [
        sanitize_f32(target_pos[0]) + lx,
        sanitize_f32(target_pos[1]) + ly,
        sanitize_f32(target_pos[2]),
    ]
}

/// Critically-damped 2nd-order (`SmoothDamp`, `zeta = 1.0`, zero overshoot) continuous horizontal
/// position & velocity tracking from `engine_pos` toward `target_pos` while preserving live ground Z.
#[inline]
pub fn compute_critically_damped_tracking_vel(
    engine_pos: [f32; 3],
    target_pos: [f32; 3],
    target_vel: [f32; 3],
    track_vel_xy: &mut [f32; 2],
    dt_s: f32,
) -> (Option<[f32; 3]>, Option<[f32; 2]>, f32) {
    let ex = sanitize_f32(engine_pos[0]);
    let ey = sanitize_f32(engine_pos[1]);
    let ez = sanitize_f32(engine_pos[2]);
    let tx = sanitize_f32(target_pos[0]);
    let ty = sanitize_f32(target_pos[1]);
    let tvx = sanitize_f32(target_vel[0]);
    let tvy = sanitize_f32(target_vel[1]);
    let dt = sanitize_f32(dt_s).clamp(0.004, 0.12);

    let err_x = ex - tx;
    let err_y = ey - ty;
    let dist = (err_x * err_x + err_y * err_y).sqrt();
    let net_speed = (tvx * tvx + tvy * tvy).sqrt();

    if !dist.is_finite() || dist < LOCO_DAMP_DEADBAND_M {
        let decay = (-10.0 * dt).exp();
        track_vel_xy[0] = sanitize_f32(track_vel_xy[0]) * decay;
        track_vel_xy[1] = sanitize_f32(track_vel_xy[1]) * decay;
        let vel_out = (net_speed >= 0.05).then_some([tvx, tvy]);
        return (None, vel_out, net_speed);
    }

    let omega = 2.0 / LOCO_SMOOTH_TIME_SECS;
    let x = omega * dt;
    let exp = 1.0 / (1.0 + x + 0.48 * x * x + 0.235 * x * x * x);

    let max_change = LOCO_DAMP_MAX_SPEED_MPS * LOCO_SMOOTH_TIME_SECS;
    let (clamped_ex, clamped_ey) = if dist > max_change {
        let scale = max_change / dist;
        (err_x * scale, err_y * scale)
    } else {
        (err_x, err_y)
    };
    let clamped_tx = ex - clamped_ex;
    let clamped_ty = ey - clamped_ey;

    let cur_vx = sanitize_f32(track_vel_xy[0]);
    let cur_vy = sanitize_f32(track_vel_xy[1]);
    let temp_x = (cur_vx + omega * clamped_ex) * dt;
    let temp_y = (cur_vy + omega * clamped_ey) * dt;
    let mut next_vx = (cur_vx - omega * temp_x) * exp;
    let mut next_vy = (cur_vy - omega * temp_y) * exp;
    let mut next_x = clamped_tx + (clamped_ex + temp_x) * exp;
    let mut next_y = clamped_ty + (clamped_ey + temp_y) * exp;

    let orig_to_target_x = tx - ex;
    let orig_to_target_y = ty - ey;
    let out_to_target_x = next_x - tx;
    let out_to_target_y = next_y - ty;
    if orig_to_target_x * out_to_target_x + orig_to_target_y * out_to_target_y > 0.0 {
        next_x = tx;
        next_y = ty;
        next_vx = 0.0;
        next_vy = 0.0;
    }

    let step_x = next_x - ex;
    let step_y = next_y - ey;
    let step_len = (step_x * step_x + step_y * step_y).sqrt();
    let max_step = LOCO_DAMP_MAX_SPEED_MPS * dt;
    if step_len > max_step && step_len > 1e-6 {
        let s = max_step / step_len;
        next_x = ex + step_x * s;
        next_y = ey + step_y * s;
    }

    track_vel_xy[0] = next_vx;
    track_vel_xy[1] = next_vy;

    // FiveM `NetBlenderPedNetworkVelocity`: `targetVelXY + clamp((predictedPosXY - curPosXY) / smoothTime, -maxDiff, +maxDiff)`
    let (blended_vel, _) = blend_ped_network_velocity(
        engine_pos,
        [0.0; 3],
        target_pos,
        target_vel,
        LOCO_SMOOTH_TIME_SECS,
        NET_BLENDER_MAX_VEL_DIFF_MPS,
    );
    let corr_vx = (next_x - ex) / dt;
    let corr_vy = (next_y - ey) / dt;
    let effective_speed = net_speed.max((corr_vx * corr_vx + corr_vy * corr_vy).sqrt());

    let pos_out = ((next_x - ex).hypot(next_y - ey) > 1e-4).then_some([next_x, next_y, ez]);
    (
        pos_out,
        Some([blended_vel[0], blended_vel[1]]),
        effective_speed,
    )
}

/// Plans the native locomotion action for an on-foot remote ped.
#[allow(clippy::too_many_arguments)]
pub fn plan_remote_ped_locomotion(
    state: &mut RemotePedLocoState,
    engine_pos: [f32; 3],
    current_heading: f32,
    target_pos: [f32; 3],
    target_heading: f32,
    vel: [f32; 3],
    dt_s: f32,
    force_snap: bool,
    now: Instant,
) -> LocomotionCommand {
    let dx = sanitize_f32(target_pos[0]) - sanitize_f32(engine_pos[0]);
    let dy = sanitize_f32(target_pos[1]) - sanitize_f32(engine_pos[1]);
    let dz = sanitize_f32(target_pos[2]) - sanitize_f32(engine_pos[2]);
    let horiz_drift_sq = dx * dx + dy * dy;
    let vz = sanitize_f32(vel[2]);
    let target_hdg = sanitize_f32(target_heading);
    let airborne_z_snap = dz.abs() >= LOCO_HARD_SNAP_DIST_M && vz.abs() > 0.5;

    if force_snap || horiz_drift_sq > LOCO_HARD_SNAP_DIST_SQ || airborne_z_snap {
        state.reset_after_snap();
        state.smoothed_heading = target_hdg;
        state.last_applied_heading = target_hdg;
        return LocomotionCommand::HardSnap {
            pos: [
                sanitize_f32(target_pos[0]),
                sanitize_f32(target_pos[1]),
                sanitize_f32(target_pos[2]),
            ],
            heading: target_hdg,
        };
    }

    let vx = sanitize_f32(vel[0]);
    let vy = sanitize_f32(vel[1]);
    let horiz_speed = (vx * vx + vy * vy).sqrt();

    let (damped_pos, tracking_vel_xy, effective_speed) = compute_critically_damped_tracking_vel(
        engine_pos,
        target_pos,
        vel,
        &mut state.track_vel_xy,
        dt_s,
    );
    // Where the avatar is drawn. The engine moves the ped by its own walk step before our sync
    // runs (measured in-game: about half the network speed, +-4 cm per frame, whatever velocity
    // we write), so pulling gradually from there made the drawn step vary by ~19 % per frame at
    // 3 m/s. While the player moves, draw it exactly on the network path instead; the legs keep
    // animating from the move task. A standing ped within the settle distance is left where the
    // engine holds it: pulling it toward a spot the engine will not let it reach (an obstacle,
    // the stand-still task) only made it twitch every frame.
    let moving = horiz_speed >= LOCO_WALK_SPEED_MIN_MPS;
    let exact_limit = LOCO_EXACT_FOLLOW_MAX_DRIFT_M.max(2.0 * horiz_speed * dt_s.clamp(0.0, 0.12));
    let damped_pos = if moving && horiz_drift_sq <= exact_limit * exact_limit {
        state.track_vel_xy = [vx, vy];
        Some([
            sanitize_f32(target_pos[0]),
            sanitize_f32(target_pos[1]),
            sanitize_f32(target_pos[2]),
        ])
    } else if !moving && horiz_drift_sq < LOCO_SETTLE_DIST_SQ {
        None
    } else {
        damped_pos
    };

    // Speed the legs should show: the sender's, or faster while catching up a visible drift.
    let mut gait_speed = horiz_speed;
    if horiz_drift_sq >= LOCO_SETTLE_DIST_SQ {
        let catchup_speed = effective_speed.max(1.2);
        if horiz_speed < LOCO_WALK_SPEED_MIN_MPS || catchup_speed > horiz_speed {
            gait_speed = catchup_speed;
        }
    }
    let gait = gait_with_hysteresis(gait_speed, state.last_gait);
    let blend_ratio = move_blend_ratio_in_gait(gait_speed, gait);

    let smooth_hdg = slerp_heading(state.smoothed_heading, target_hdg, dt_s);
    state.smoothed_heading = smooth_hdg;

    if gait != GaitTier::Idle {
        let (goal, travel_dir) = if horiz_speed >= LOCO_WALK_SPEED_MIN_MPS {
            (compute_lead_target(target_pos, vel), vy.atan2(vx))
        } else {
            (
                [
                    sanitize_f32(target_pos[0]),
                    sanitize_f32(target_pos[1]),
                    sanitize_f32(target_pos[2]),
                ],
                dy.atan2(dx),
            )
        };
        let rem_to_last_goal_sq = (state.last_task_target[0] - sanitize_f32(engine_pos[0])).powi(2)
            + (state.last_task_target[1] - sanitize_f32(engine_pos[1])).powi(2);
        let dir_changed =
            angle_delta_rad(travel_dir, state.last_task_dir_rad).abs() >= LOCO_DIR_SHIFT_RAD;
        let since_task = state.last_task_at.map(|t| now.saturating_duration_since(t));
        let min_elapsed = since_task.is_none_or(|d| d >= LOCO_REISSUE_MIN_INTERVAL);
        let refresh_due = since_task.is_none_or(|d| d >= LOCO_MOVING_REFRESH_INTERVAL);
        let gait_changed = gait != state.last_gait;
        let goal_nearly_reached = rem_to_last_goal_sq <= LOCO_GOAL_NEAR_SQ;

        let should_issue = !state.active_move_task
            || gait_changed
            || (min_elapsed && (dir_changed || goal_nearly_reached))
            || refresh_due;

        if should_issue {
            state.last_task_at = Some(now);
            state.last_task_target = goal;
            state.last_task_dir_rad = travel_dir;
            state.last_gait = gait;
            state.last_applied_heading = smooth_hdg;
            state.active_move_task = true;
            return LocomotionCommand::GoToPoint {
                target: goal,
                blend_ratio,
                desired_heading: smooth_hdg,
                damped_pos,
                tracking_vel_xy,
            };
        }

        let update_heading = angle_delta_rad(smooth_hdg, state.last_applied_heading).abs() >= 0.02;
        if update_heading {
            state.last_applied_heading = smooth_hdg;
        }
        return LocomotionCommand::HoldNativeTask {
            desired_heading: smooth_hdg,
            update_heading,
            damped_pos,
            tracking_vel_xy,
        };
    }

    let was_moving = state.active_move_task;
    state.active_move_task = false;
    state.last_gait = GaitTier::Idle;
    if was_moving {
        state.turn_tries = 0;
        state.last_task_at = None;
        state.last_applied_heading = target_hdg;
        state.smoothed_heading = target_hdg;
        return LocomotionCommand::StopAt {
            heading: target_hdg,
        };
    }

    let hdg_delta = angle_delta_rad(target_hdg, sanitize_f32(current_heading)).abs();
    let hdg_due = state
        .last_heading_task_at
        .is_none_or(|t| now.saturating_duration_since(t) >= LOCO_HEADING_REISSUE_INTERVAL);
    if hdg_delta < LOCO_HEADING_TURN_RAD {
        state.turn_tries = 0;
    } else if hdg_due {
        state.last_heading_task_at = Some(now);
        state.smoothed_heading = target_hdg;
        state.last_applied_heading = target_hdg;
        state.turn_tries = state.turn_tries.saturating_add(1);
        let snap = state.turn_tries > LOCO_TURN_TRIES_BEFORE_SNAP;
        if snap {
            state.turn_tries = 0;
        }
        return LocomotionCommand::AchieveHeading {
            heading: target_hdg,
            snap,
        };
    }

    let update_heading = angle_delta_rad(smooth_hdg, state.last_applied_heading).abs() >= 0.02;
    if update_heading {
        state.last_applied_heading = smooth_hdg;
    }
    LocomotionCommand::HoldNativeTask {
        desired_heading: smooth_hdg,
        update_heading,
        damped_pos,
        tracking_vel_xy: None,
    }
}

// ---- AOB-Resolved Direct C++ RAGE9 Locomotion FFI (Zero Hardcoded RVAs) ----

#[inline]
fn is_valid_ped_handle(ped_handle: u32) -> bool {
    ped_handle != 0 && (ped_handle & PED_HANDLE_TYPE_MASK) == PED_HANDLE_TYPE_PED
}

#[inline]
fn is_plausible_user_ptr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

/// Returns `true` when all core locomotion task AOBs resolved from `americasm-signatures.toml`.
pub const fn is_locomotion_ready(ext: &ResolvedExtendedSync) -> bool {
    ext.ped_comp_event_group.is_some()
        && ext.task_operator_new.is_some()
        && ext.event_operator_new.is_some()
        && ext.event_give_ped_task_ctor.is_some()
        && ext.ped_intel_add_event.is_some()
        && ext.task_goto_point_ctor.is_some()
        && ext.task_control_movement_ctor.is_some()
}

#[inline]
unsafe fn engine_get_ped_comp(base: usize, getter_rva: usize, ped_handle: u32) -> Option<*mut u8> {
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return None;
    }
    type GetterFn = unsafe extern "C" fn(u32) -> *mut u8;
    let f: GetterFn = unsafe { std::mem::transmute(base + getter_rva) };
    let ptr = unsafe { f(ped_handle) };
    is_plausible_user_ptr(ptr as usize).then_some(ptr)
}

#[inline]
pub(crate) unsafe fn engine_delete_task_safe(task: *mut u8) {
    if !is_plausible_user_ptr(task as usize) || !is_readable_range(task as usize, 8) {
        return;
    }
    let vt = unsafe { (task as *const usize).read_unaligned() };
    if !is_plausible_user_ptr(vt) || !is_readable_range(vt, 8) {
        return;
    }
    let dtor = unsafe { (vt as *const usize).read_unaligned() };
    if !is_plausible_user_ptr(dtor) {
        return;
    }
    type ScalarDtorFn = unsafe extern "C" fn(*mut u8, u32);
    let f: ScalarDtorFn = unsafe { std::mem::transmute(dtor) };
    unsafe { f(task, 1) };
}

pub(crate) unsafe fn submit_primary_ped_task(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    task: *mut u8,
) -> bool {
    let (Some(ev_group_rva), Some(ev_new_rva), Some(give_ctor_rva), Some(add_ev_rva)) = (
        ext.ped_comp_event_group,
        ext.event_operator_new,
        ext.event_give_ped_task_ctor,
        ext.ped_intel_add_event,
    ) else {
        unsafe { engine_delete_task_safe(task) };
        return false;
    };
    if (unsafe { engine_get_ped_comp(base, ev_group_rva, ped_handle) }).is_none() {
        unsafe { engine_delete_task_safe(task) };
        return false;
    }
    type EventNewFn = unsafe extern "C" fn() -> *mut u8;
    type GiveTaskCtorFn = unsafe extern "C" fn(*mut u8, u32, *mut u8, u8, u8, u8) -> *mut u8;
    type AddEventFn = unsafe extern "C" fn(u32, *mut u8, u8, u8);

    let ev_new: EventNewFn = unsafe { std::mem::transmute(base + ev_new_rva) };
    let ev = unsafe { ev_new() };
    if !is_plausible_user_ptr(ev as usize) {
        unsafe { engine_delete_task_safe(task) };
        return false;
    }
    let give_ctor: GiveTaskCtorFn = unsafe { std::mem::transmute(base + give_ctor_rva) };
    let add_event: AddEventFn = unsafe { std::mem::transmute(base + add_ev_rva) };
    unsafe {
        let _ = give_ctor(ev, PED_TASK_PRIORITY_PRIMARY, task, 0, 0, 0);
        add_event(ped_handle, ev, 1, 1);
    }
    true
}

/// Issues native `CTaskMoveGoToPointAndStandStill` wrapped in `CTaskComplexControlMovement`
/// onto `ped_handle` (priority 3 = Primary). Returns `false` if any AOB or pool allocation fails.
///
/// # Safety
/// Main script tick thread only with a verified live remote `ped_handle`.
pub unsafe fn issue_go_to_point_task(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    world_target: [f32; 3],
    move_blend_ratio: f32,
) -> bool {
    let (Some(ev_group_rva), Some(task_new_rva), Some(goto_ctor_rva), Some(ctrl_ctor_rva)) = (
        ext.ped_comp_event_group,
        ext.task_operator_new,
        ext.task_goto_point_ctor,
        ext.task_control_movement_ctor,
    ) else {
        return false;
    };
    if (unsafe { engine_get_ped_comp(base, ev_group_rva, ped_handle) }).is_none() {
        return false;
    }
    type TaskNewFn = unsafe extern "C" fn() -> *mut u8;
    type GoToPointCtorFn =
        unsafe extern "C" fn(*mut u8, f32, f32, *const AlignedVec4, f32, f32, u8) -> *mut u8;
    type CtrlMoveCtorFn =
        unsafe extern "C" fn(*mut u8, *mut u8, usize, usize, usize, *mut u8) -> *mut u8;

    let task_new: TaskNewFn = unsafe { std::mem::transmute(base + task_new_rva) };
    let move_task = unsafe { task_new() };
    if !is_plausible_user_ptr(move_task as usize) {
        return false;
    }

    let target_v4 = AlignedVec4([
        sanitize_f32(world_target[0]),
        sanitize_f32(world_target[1]),
        sanitize_f32(world_target[2]),
        0.0,
    ]);
    let blend = sanitize_f32(move_blend_ratio).clamp(0.5, 3.0);
    let goto_ctor: GoToPointCtorFn = unsafe { std::mem::transmute(base + goto_ctor_rva) };
    let _ = unsafe { goto_ctor(move_task, 1.0, blend, &target_v4, 0.25, 1.0, 1) };

    let ctrl_task = unsafe { task_new() };
    if !is_plausible_user_ptr(ctrl_task as usize) {
        unsafe { engine_delete_task_safe(move_task) };
        return false;
    }

    let ctrl_ctor: CtrlMoveCtorFn = unsafe { std::mem::transmute(base + ctrl_ctor_rva) };
    let _ = unsafe { ctrl_ctor(ctrl_task, std::ptr::null_mut(), 0, 0, 0, move_task) };
    unsafe {
        std::ptr::write(
            ((ctrl_task as usize) + CTRL_MOVE_FLAG_4D8_OFF) as *mut u8,
            1u8,
        );
    }

    unsafe { submit_primary_ped_task(base, ext, ped_handle, ctrl_task) }
}

/// Issues native `CTaskMoveAchieveHeading` (smooth native turn-in-place) onto `ped_handle`.
///
/// # Safety
/// Main script tick thread only with a verified live remote `ped_handle`.
pub unsafe fn issue_achieve_heading_task(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    desired_heading_rad: f32,
) -> bool {
    let (Some(ev_group_rva), Some(task_new_rva), Some(hdg_ctor_rva)) = (
        ext.ped_comp_event_group,
        ext.task_operator_new,
        ext.task_achieve_heading_ctor,
    ) else {
        return false;
    };
    if (unsafe { engine_get_ped_comp(base, ev_group_rva, ped_handle) }).is_none() {
        return false;
    }
    type TaskNewFn = unsafe extern "C" fn() -> *mut u8;
    type AchieveHeadingCtorFn = unsafe extern "C" fn(*mut u8, f32) -> *mut u8;

    let task_new: TaskNewFn = unsafe { std::mem::transmute(base + task_new_rva) };
    let task = unsafe { task_new() };
    if !is_plausible_user_ptr(task as usize) {
        return false;
    }
    let hdg_ctor: AchieveHeadingCtorFn = unsafe { std::mem::transmute(base + hdg_ctor_rva) };
    let _ = unsafe { hdg_ctor(task, sanitize_f32(desired_heading_rad)) };

    unsafe { submit_primary_ped_task(base, ext, ped_handle, task) }
}

/// Clears a remote ped's active primary move task (`priority = 3`) cleanly on `Walk -> Idle`.
///
/// # Safety
/// Main script tick thread only with a verified live remote `ped_handle`.
pub unsafe fn clear_primary_move_task(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> bool {
    let (Some(intel_rva), Some(tree_vt_rva), Some(clear_rva)) = (
        ext.ped_comp_intelligence,
        ext.vtable_task_tree_ped,
        ext.clear_task_at_priority,
    ) else {
        return false;
    };
    let Some(intel) = (unsafe { engine_get_ped_comp(base, intel_rva, ped_handle) }) else {
        return false;
    };
    let tree_slot = (intel as usize) + INTEL_TASK_TREE_PED_OFF;
    if !is_readable_range(tree_slot, 8) {
        return false;
    }
    let tree = unsafe { (tree_slot as *const usize).read_unaligned() };
    if !is_plausible_user_ptr(tree) || !is_readable_range(tree, 8) {
        return false;
    }
    let tree_vt = unsafe { (tree as *const usize).read_unaligned() };
    if tree_vt.wrapping_sub(base) != tree_vt_rva {
        return false;
    }
    type ClearPrioFn = unsafe extern "C" fn(*mut u8, u32);
    let clear_prio: ClearPrioFn = unsafe { std::mem::transmute(base + clear_rva) };
    unsafe { clear_prio(tree as *mut u8, PED_TASK_PRIORITY_PRIMARY) };
    true
}

/// Updates `CPedMotionData::SetDesiredHeading` using the verified 25B heading packet builder.
///
/// # Safety
/// Main script tick thread only with a verified live remote `ped_handle`.
pub unsafe fn set_ped_desired_heading(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    desired_heading_rad: f32,
) -> bool {
    let (Some(motion_rva), Some(build_rva), Some(set_hdg_rva)) = (
        ext.ped_comp_motion_data,
        ext.build_heading_packet,
        ext.motion_set_desired_heading,
    ) else {
        return false;
    };
    let Some(motion) = (unsafe { engine_get_ped_comp(base, motion_rva, ped_handle) }) else {
        return false;
    };
    type BuildPktFn = unsafe extern "C" fn(*mut HeadingPacket25, f32);
    type SetDesiredHdgFn = unsafe extern "C" fn(*mut u8, *const HeadingPacket25);
    let build_pkt: BuildPktFn = unsafe { std::mem::transmute(base + build_rva) };
    let set_desired: SetDesiredHdgFn = unsafe { std::mem::transmute(base + set_hdg_rva) };
    let mut pkt = HeadingPacket25::new_for_heading();
    unsafe {
        build_pkt(&mut pkt, sanitize_f32(desired_heading_rad));
        set_desired(motion, &pkt);
    }
    true
}

// ---- V3.2 Ped Action Transition & Aim-Target Blender ----

/// Duration (`0.65 s`) over which ragdoll weight smoothly blends back to standing locomotion.
pub const RAGDOLL_RECOVERY_DURATION_SECS: f32 = 0.65;

/// Exponential smoothing rate (`14 Hz`) for remote ped aim-target interpolation.
pub const AIM_INTERP_RATE_HZ: f32 = 14.0;

/// Single-tick aim-target jump distance (`250 m`) above which outlier spikes are rejected.
pub const AIM_MAX_JUMP_DIST_M: f32 = 250.0;

/// Per-tick action transition summary produced by [`PedActionTransitionState::update`].
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct PedActionTransition {
    pub active_flags: PedActionFlags,
    pub entered_flags: PedActionFlags,
    pub exited_flags: PedActionFlags,
    /// `1.0` during active ragdoll, decaying smoothly to `0.0` during stand-up recovery.
    pub ragdoll_blend: f32,
    /// `true` while ragdoll is active or blending back to standing locomotion.
    pub ragdoll_or_recovering: bool,
    /// `true` when ground-Z clamping should yield (jump, vault, parachute, swim, or ladder).
    pub suppress_ground_z: bool,
    /// Smoothly interpolated remote aim target (NaN/Inf/extreme-jump filtered).
    pub smoothed_aim_target: Option<[f32; 3]>,
    pub weapon_hash: u32,
    pub hit_reaction: Option<HitReaction>,
}

/// Per-ped V3.2 action state tracker handling smooth ragdoll -> stand-up recovery blending,
/// vault/jump/swim/ladder state transitions, and NaN/jump-filtered aim-target interpolation.
#[derive(Clone, Debug, Default)]
pub struct PedActionTransitionState {
    pub current_flags: PedActionFlags,
    pub ragdoll_blend: f32,
    pub smoothed_aim_target: Option<[f32; 3]>,
    pub last_weapon_hash: u32,
    pub rejected_aim_jumps: u32,
}

impl PedActionTransitionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns `true` when the ped has exited `RAGDOLL` and is smoothly blending back to standing.
    #[inline]
    pub fn is_recovering_from_ragdoll(&self) -> bool {
        !self.current_flags.contains(PedActionFlags::RAGDOLL) && self.ragdoll_blend > 0.0
    }

    /// Returns the locomotion blend weight in `[0.0, 1.0]` (`0.0` = full ragdoll, `1.0` = standing).
    #[inline]
    pub fn locomotion_blend_weight(&self) -> f32 {
        (1.0 - self.ragdoll_blend).clamp(0.0, 1.0)
    }

    /// Advances the action state machine by `dt_s` seconds with an incoming [`PedActionStateV2`].
    pub fn update(&mut self, incoming: &PedActionStateV2, dt_s: f32) -> PedActionTransition {
        let dt = sanitize_f32(dt_s).clamp(0.0, 0.25);
        let next_flags = PedActionFlags::from_bits_truncate(incoming.flags.bits());
        let entered_flags = next_flags.difference(self.current_flags);
        let exited_flags = self.current_flags.difference(next_flags);
        self.current_flags = next_flags;

        if next_flags.contains(PedActionFlags::RAGDOLL) {
            self.ragdoll_blend = 1.0;
        } else if self.ragdoll_blend > 0.0 {
            self.ragdoll_blend =
                (self.ragdoll_blend - dt / RAGDOLL_RECOVERY_DURATION_SECS).max(0.0);
        }

        let suppress_ground_z = next_flags.intersects(
            PedActionFlags::JUMPING
                | PedActionFlags::VAULTING
                | PedActionFlags::PARACHUTING
                | PedActionFlags::SWIMMING
                | PedActionFlags::LADDER,
        );

        match incoming.aim_target {
            None => {
                self.smoothed_aim_target = None;
            }
            Some(raw) => {
                let valid = raw
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= MAX_ACTION_COORD_ABS);
                if valid {
                    match self.smoothed_aim_target {
                        None => {
                            self.smoothed_aim_target = Some(raw);
                        }
                        Some(cur) => {
                            let dx = raw[0] - cur[0];
                            let dy = raw[1] - cur[1];
                            let dz = raw[2] - cur[2];
                            let dist_sq = dx * dx + dy * dy + dz * dz;
                            if !dist_sq.is_finite()
                                || dist_sq > AIM_MAX_JUMP_DIST_M * AIM_MAX_JUMP_DIST_M
                            {
                                self.rejected_aim_jumps = self.rejected_aim_jumps.saturating_add(1);
                            } else {
                                let alpha = 1.0 - (-AIM_INTERP_RATE_HZ * dt).exp();
                                self.smoothed_aim_target = Some([
                                    cur[0] + dx * alpha,
                                    cur[1] + dy * alpha,
                                    cur[2] + dz * alpha,
                                ]);
                            }
                        }
                    }
                }
            }
        }

        let hit_reaction = incoming
            .hit_reaction
            .filter(|hr| hr.impulse.iter().all(|v| v.is_finite()));

        self.last_weapon_hash = incoming.weapon_hash;

        PedActionTransition {
            active_flags: next_flags,
            entered_flags,
            exited_flags,
            ragdoll_blend: self.ragdoll_blend,
            ragdoll_or_recovering: self.ragdoll_blend > 0.0,
            suppress_ground_z,
            smoothed_aim_target: self.smoothed_aim_target,
            weapon_hash: incoming.weapon_hash,
            hit_reaction,
        }
    }
}

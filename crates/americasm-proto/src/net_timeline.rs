//! Network timelines for smooth remote movement.
//!
//! Two problems make remote players and cars stutter even on a clean LAN:
//!
//! 1. **Send/tick aliasing.** A client sends its state every ~33-54 ms (frame-rate bound) while the
//!    server relays the *latest* state every 40 ms stamped with the relay time. Some snapshots carry
//!    one client step, some two, some none, so a peer moving at constant speed is replayed at a
//!    speed that pulses between ~0.7x and ~1.4x. [`SenderTimeline`] maps each sender's own clock
//!    onto the server clock so the server can relay every state *as of* the relay time
//!    ([`relay_age_ms`] + [`resample_player_state`] / [`resample_vehicle_state`]).
//! 2. **Render clock jitter.** Estimating "server now" with a per-packet moving average lets the
//!    render time step backward whenever a late packet arrives. [`RenderClock`] tracks the fastest
//!    packet path (windowed minimum delay), measures jitter, picks an interpolation delay from it,
//!    and advances a render time that is monotonic and only slews (at most 10 % faster or slower
//!    than real time) toward its target.
//!
//! Everything here is pure, allocation-free after construction, and deterministic.

use crate::sync::VehicleState;
use crate::types::PlayerState;

/// Number of recent offset samples kept for the windowed minimum (~2 s at 30 Hz).
pub const TIMELINE_WINDOW: usize = 64;

/// Offset change (ms) treated as a clock discontinuity (reconnect, wrap, host sleep): the window
/// restarts instead of trusting stale minima.
pub const TIMELINE_RESET_MS: i64 = 5_000;

/// Longest a relayed state is projected forward on the sender's timeline (ms). Covers a 15 FPS
/// sender plus typical uplink jitter; anything older is relayed as-is.
pub const MAX_RELAY_EXTRAPOLATION_MS: u64 = 120;

/// Smallest interpolation delay the render clock uses (ms). Kept at the historical 100 ms so the
/// server's lag-compensation rewind (`rtt / 2 + 100 ms`) stays aligned on healthy links.
pub const RENDER_DELAY_MIN_MS: f32 = 100.0;

/// Largest interpolation delay the render clock grows to on very jittery links (ms).
pub const RENDER_DELAY_MAX_MS: f32 = 200.0;

/// Fastest the render clock may run ahead of or behind real time while converging (fraction).
pub const RENDER_SLEW_MAX: f64 = 0.10;

/// Render clock error (ms) beyond which it jumps instead of slewing (reconnect, long stall).
pub const RENDER_SNAP_MS: f64 = 400.0;

/// Windowed minimum of `receiver_ms - sender_ms`: the fastest observed path between two clocks.
///
/// Network delay only ever *adds* to the offset, so the minimum over a short window is the best
/// estimate of the pure clock offset plus the base latency, immune to jitter spikes.
#[derive(Clone, Debug)]
pub struct SenderTimeline {
    offsets: [i64; TIMELINE_WINDOW],
    len: usize,
    head: usize,
    min: i64,
    /// Exponential average of how far each sample sits above the minimum (ms).
    excess_avg: f32,
    /// Fast-attack, slow-decay peak of the excess (ms).
    excess_peak: f32,
}

impl Default for SenderTimeline {
    fn default() -> Self {
        Self::new()
    }
}

impl SenderTimeline {
    pub const fn new() -> Self {
        Self {
            offsets: [0; TIMELINE_WINDOW],
            len: 0,
            head: 0,
            min: 0,
            excess_avg: 0.0,
            excess_peak: 0.0,
        }
    }

    /// Clears all samples (reconnect).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Number of samples currently in the window.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Records one packet: `sender_ms` stamped by the sender, `receiver_ms` on arrival.
    pub fn observe(&mut self, sender_ms: u64, receiver_ms: u64) {
        self.observe_polled(sender_ms, receiver_ms, 0);
    }

    /// Records one packet seen by a receiver that only reads its socket when it polls, every
    /// `poll_gap_ms`: `receiver_ms` is the poll, and the packet arrived up to `poll_gap_ms`
    /// earlier. That wait is polling, not network jitter, and a buffer sized for it only adds
    /// latency (the receiver renders right after it polls), so it is left out of the jitter
    /// estimate. The fastest-path offset still uses the raw stamp.
    pub fn observe_polled(&mut self, sender_ms: u64, receiver_ms: u64, poll_gap_ms: u64) {
        let off = clamp_i64(receiver_ms) - clamp_i64(sender_ms);
        if self.len > 0 && (off - self.min).abs() > TIMELINE_RESET_MS {
            self.reset();
        }
        if self.len < TIMELINE_WINDOW {
            self.offsets[(self.head + self.len) % TIMELINE_WINDOW] = off;
            self.len += 1;
        } else {
            self.offsets[self.head] = off;
            self.head = (self.head + 1) % TIMELINE_WINDOW;
        }
        self.min = self.offsets_iter().min().unwrap_or(off);
        let polling = clamp_i64(poll_gap_ms.min(1_000));
        let excess = (off - self.min - polling).clamp(0, 1_000) as f32;
        if self.len == 1 {
            self.excess_avg = 0.0;
            self.excess_peak = 0.0;
        } else {
            self.excess_avg += (excess - self.excess_avg) * 0.1;
            self.excess_peak = if excess > self.excess_peak {
                excess
            } else {
                self.excess_peak + (excess - self.excess_peak) * 0.02
            };
        }
    }

    fn offsets_iter(&self) -> impl Iterator<Item = i64> + '_ {
        (0..self.len).map(move |i| self.offsets[(self.head + i) % TIMELINE_WINDOW])
    }

    /// Fastest-path offset `receiver - sender` (ms), once at least one sample exists.
    pub fn min_offset_ms(&self) -> Option<i64> {
        (self.len > 0).then_some(self.min)
    }

    /// Mean delay above the fastest path (ms): a jitter estimate.
    pub fn jitter_ms(&self) -> f32 {
        self.excess_avg
    }

    /// Recent peak delay above the fastest path (ms).
    pub fn jitter_peak_ms(&self) -> f32 {
        self.excess_peak
    }

    /// Maps a receiver-clock instant onto the sender's clock along the fastest path.
    pub fn receiver_to_sender_ms(&self, receiver_ms: u64) -> Option<i64> {
        Some(clamp_i64(receiver_ms) - self.min_offset_ms()?)
    }
}

/// How long ago, on the sender's own clock, a state stamped `sender_ms` was taken, measured at
/// receiver time `receiver_ms`. `None` when the timeline has no samples yet.
pub fn relay_age_ms(timeline: &SenderTimeline, sender_ms: u64, receiver_ms: u64) -> Option<u64> {
    let sender_now = timeline.receiver_to_sender_ms(receiver_ms)?;
    let age = sender_now - clamp_i64(sender_ms);
    Some(age.clamp(0, MAX_RELAY_EXTRAPOLATION_MS as i64) as u64)
}

/// Projects a relayed player state `age_ms` forward along its own reported velocity so every
/// relayed state describes the same instant. Positions of stationary players are untouched.
pub fn resample_player_state(state: &PlayerState, age_ms: u64) -> PlayerState {
    let mut out = state.clone();
    let dt = age_ms.min(MAX_RELAY_EXTRAPOLATION_MS) as f32 / 1000.0;
    if dt <= 0.0 || !vel_is_moving(state.vel) {
        return out;
    }
    for i in 0..3 {
        out.pos[i] = finite_or(state.pos[i] + state.vel[i] * dt, state.pos[i]);
    }
    if state.seat_idx >= 0 || state.veh_net_id.is_valid() {
        for i in 0..3 {
            out.veh_pos[i] = finite_or(state.veh_pos[i] + state.vel[i] * dt, state.veh_pos[i]);
        }
    }
    out
}

/// Projects a relayed vehicle state `age_ms` forward along its velocity and angular velocity.
pub fn resample_vehicle_state(state: &VehicleState, age_ms: u64) -> VehicleState {
    let mut out = state.clone();
    let dt = age_ms.min(MAX_RELAY_EXTRAPOLATION_MS) as f32 / 1000.0;
    if dt <= 0.0 {
        return out;
    }
    if vel_is_moving(state.vel) {
        for i in 0..3 {
            out.pos[i] = finite_or(state.pos[i] + state.vel[i] * dt, state.pos[i]);
        }
    }
    if vel_is_moving_ang(state.ang_vel) {
        out.rot_quat = integrate_angular_velocity(state.rot_quat, state.ang_vel, dt);
    }
    out
}

/// Smooth, monotonic render clock on the server timeline with a jitter-sized buffer.
#[derive(Clone, Debug)]
pub struct RenderClock {
    timeline: SenderTimeline,
    nominal_interval_ms: f32,
    render_ms: Option<f64>,
    last_local_ms: u64,
    delay_ms: f32,
    snaps: u32,
}

impl Default for RenderClock {
    fn default() -> Self {
        Self::new(40.0)
    }
}

impl RenderClock {
    /// `nominal_interval_ms` is the server snapshot interval (`1000 / tick_rate_hz`).
    pub fn new(nominal_interval_ms: f32) -> Self {
        let interval = if nominal_interval_ms.is_finite() {
            nominal_interval_ms.clamp(5.0, 200.0)
        } else {
            40.0
        };
        Self {
            timeline: SenderTimeline::new(),
            nominal_interval_ms: interval,
            render_ms: None,
            last_local_ms: 0,
            delay_ms: RENDER_DELAY_MIN_MS,
            snaps: 0,
        }
    }

    /// Clears all state (disconnect / reconnect).
    pub fn reset(&mut self) {
        let interval = self.nominal_interval_ms;
        *self = Self::new(interval);
    }

    /// Updates the expected snapshot interval (server tick rate learned at join).
    pub fn set_nominal_interval_ms(&mut self, interval_ms: f32) {
        if interval_ms.is_finite() && interval_ms > 0.0 {
            self.nominal_interval_ms = interval_ms.clamp(5.0, 200.0);
        }
    }

    /// Records a server-stamped packet (`server_ms`) arriving at local time `local_ms`.
    pub fn observe(&mut self, local_ms: u64, server_ms: u64) {
        self.timeline.observe(server_ms, local_ms);
    }

    /// Records a server-stamped packet read by a poll at `local_ms`, `poll_gap_ms` after the
    /// previous poll (see [`SenderTimeline::observe_polled`]). A game polls once per frame, so
    /// at 17 FPS each packet waits up to 60 ms in the socket; counting that as jitter grew the
    /// buffer from 100 ms to 160-200 ms for no smoothness gain.
    pub fn observe_polled(&mut self, local_ms: u64, server_ms: u64, poll_gap_ms: u64) {
        self.timeline
            .observe_polled(server_ms, local_ms, poll_gap_ms);
    }

    /// Best estimate of the server clock right now (fastest-path, no render delay).
    pub fn server_now_ms(&self, local_ms: u64) -> Option<u64> {
        self.timeline
            .receiver_to_sender_ms(local_ms)
            .map(|v| v.max(0) as u64)
    }

    /// Interpolation delay the clock converges to for the current jitter.
    pub fn target_delay_ms(&self) -> f32 {
        let jitter = self
            .timeline
            .jitter_peak_ms()
            .max(self.timeline.jitter_ms() * 2.0);
        (self.nominal_interval_ms * 2.0 + jitter * 1.5)
            .clamp(RENDER_DELAY_MIN_MS, RENDER_DELAY_MAX_MS)
    }

    /// Current (smoothed) interpolation delay in ms.
    pub fn delay_ms(&self) -> f32 {
        self.delay_ms
    }

    /// Mean arrival jitter in ms.
    pub fn jitter_ms(&self) -> f32 {
        self.timeline.jitter_ms()
    }

    /// Times the render clock had to jump instead of slewing.
    pub fn snap_count(&self) -> u32 {
        self.snaps
    }

    /// Server time to render at local time `local_ms`. Monotonic: never returns a smaller value
    /// than a previous call, and advances between 0.9x and 1.1x real time unless it is more than
    /// [`RENDER_SNAP_MS`] off target.
    pub fn render_ms(&mut self, local_ms: u64) -> Option<u64> {
        let server_now = self.timeline.receiver_to_sender_ms(local_ms)? as f64;
        let elapsed = local_ms.saturating_sub(self.last_local_ms) as f64;
        // Delay itself moves slowly (~2 s time constant) so buffer resizing never shows.
        let target_delay = f64::from(self.target_delay_ms());
        let delay_alpha = (elapsed / 2_000.0).clamp(0.0, 1.0);
        self.delay_ms += ((target_delay - f64::from(self.delay_ms)) * delay_alpha) as f32;
        let target = server_now - f64::from(self.delay_ms);

        let next = match self.render_ms {
            None => target,
            Some(prev) => {
                let predicted = prev + elapsed;
                let err = target - predicted;
                if err.abs() > RENDER_SNAP_MS {
                    self.snaps = self.snaps.saturating_add(1);
                    target.max(prev)
                } else {
                    // Converge with a ~0.5 s time constant, never warping time more than 10 %.
                    let gain = (elapsed / 500.0).clamp(0.0, 1.0);
                    let limit = elapsed * RENDER_SLEW_MAX;
                    predicted + (err * gain).clamp(-limit, limit)
                }
            }
        };
        self.last_local_ms = local_ms;
        self.render_ms = Some(next.max(0.0));
        Some(next.max(0.0) as u64)
    }
}

#[inline]
fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX / 2)
}

#[inline]
fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

#[inline]
/// Below `0.1 m/s` a reported velocity is sensor noise of a standing ped or parked car: moving
/// it would change the relayed state every tick (defeating the idle heartbeat) for at most
/// 12 mm of motion.
fn vel_is_moving(v: [f32; 3]) -> bool {
    let sq = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    sq.is_finite() && sq > 0.1 * 0.1
}

/// Same for angular velocity: below `0.02 rad/s` (about 1 degree a second).
fn vel_is_moving_ang(w: [f32; 3]) -> bool {
    let sq = w[0] * w[0] + w[1] * w[1] + w[2] * w[2];
    sq.is_finite() && sq > 0.02 * 0.02
}

/// Integrates a world-frame angular velocity (`rad/s`) onto unit quaternion `[x, y, z, w]`.
pub fn integrate_angular_velocity(q: [f32; 4], ang_vel: [f32; 3], dt_s: f32) -> [f32; 4] {
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !n.is_finite() || n < 1e-6 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let q = [q[0] / n, q[1] / n, q[2] / n, q[3] / n];
    let (wx, wy, wz) = (ang_vel[0], ang_vel[1], ang_vel[2]);
    let mag = (wx * wx + wy * wy + wz * wz).sqrt();
    if !mag.is_finite() || mag <= 1e-5 || !dt_s.is_finite() || dt_s <= 0.0 {
        return q;
    }
    let half = 0.5 * mag * dt_s;
    let s = half.sin() / mag;
    let dq = [wx * s, wy * s, wz * s, half.cos()];
    let r = [
        dq[3] * q[0] + dq[0] * q[3] + dq[1] * q[2] - dq[2] * q[1],
        dq[3] * q[1] - dq[0] * q[2] + dq[1] * q[3] + dq[2] * q[0],
        dq[3] * q[2] + dq[0] * q[1] - dq[1] * q[0] + dq[2] * q[3],
        dq[3] * q[3] - dq[0] * q[0] - dq[1] * q[1] - dq[2] * q[2],
    ];
    let rn = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] + r[3] * r[3]).sqrt();
    if rn.is_finite() && rn > 1e-6 {
        [r[0] / rn, r[1] / rn, r[2] / rn, r[3] / rn]
    } else {
        q
    }
}

/// Builds a unit quaternion `[x, y, z, w]` from the three rotation columns of an engine matrix
/// (`right`, `forward`, `up`), the inverse of the column layout the client writes for vehicles.
pub fn quat_from_rotation_columns(c0: [f32; 3], c1: [f32; 3], c2: [f32; 3]) -> Option<[f32; 4]> {
    if !c0
        .iter()
        .chain(c1.iter())
        .chain(c2.iter())
        .all(|v| v.is_finite())
    {
        return None;
    }
    // Row-major view: m[row][col].
    let (m00, m10, m20) = (c0[0], c0[1], c0[2]);
    let (m01, m11, m21) = (c1[0], c1[1], c1[2]);
    let (m02, m12, m22) = (c2[0], c2[1], c2[2]);
    let trace = m00 + m11 + m22;
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [(m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, 0.25 * s]
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).max(1e-12).sqrt() * 2.0;
        [0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s]
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).max(1e-12).sqrt() * 2.0;
        [(m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s]
    } else {
        let s = (1.0 + m22 - m00 - m11).max(1e-12).sqrt() * 2.0;
        [(m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s]
    };
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    (n.is_finite() && n > 1e-3).then(|| [q[0] / n, q[1] / n, q[2] / n, q[3] / n])
}

/// World-frame angular velocity (`rad/s`) that rotates `from` into `to` over `dt_s` seconds.
pub fn angular_velocity_between(from: [f32; 4], to: [f32; 4], dt_s: f32) -> [f32; 3] {
    if !dt_s.is_finite() || dt_s <= 1e-4 {
        return [0.0; 3];
    }
    // dq = to * conj(from)
    let (ax, ay, az, aw) = (-from[0], -from[1], -from[2], from[3]);
    let (bx, by, bz, bw) = (to[0], to[1], to[2], to[3]);
    let mut dq = [
        bw * ax + bx * aw + by * az - bz * ay,
        bw * ay - bx * az + by * aw + bz * ax,
        bw * az + bx * ay - by * ax + bz * aw,
        bw * aw - bx * ax - by * ay - bz * az,
    ];
    if dq[3] < 0.0 {
        dq = [-dq[0], -dq[1], -dq[2], -dq[3]];
    }
    let sin_half = (dq[0] * dq[0] + dq[1] * dq[1] + dq[2] * dq[2]).sqrt();
    if !sin_half.is_finite() || sin_half < 1e-7 {
        return [0.0; 3];
    }
    let angle = 2.0 * sin_half.atan2(dq[3].clamp(-1.0, 1.0));
    let k = angle / (sin_half * dt_s);
    let w = [dq[0] * k, dq[1] * k, dq[2] * k];
    if w.iter().all(|v| v.is_finite()) {
        w
    } else {
        [0.0; 3]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{NetEntityId, PlayerId};

    fn yaw(rad: f32) -> [f32; 4] {
        [0.0, 0.0, (rad * 0.5).sin(), (rad * 0.5).cos()]
    }

    #[test]
    fn windowed_min_ignores_jitter_spikes() {
        let mut tl = SenderTimeline::new();
        // True offset 1000 ms, base delay 20 ms, jitter spikes up to +60 ms.
        for i in 0..50u64 {
            let spike = if i % 7 == 0 { 60 } else { i % 3 };
            tl.observe(i * 40, i * 40 + 1_020 + spike);
        }
        assert_eq!(tl.min_offset_ms(), Some(1_020));
        assert!(tl.jitter_peak_ms() > 10.0);
        assert_eq!(tl.receiver_to_sender_ms(5_000), Some(3_980));
    }

    #[test]
    fn timeline_resets_on_clock_discontinuity() {
        let mut tl = SenderTimeline::new();
        tl.observe(100, 1_100);
        tl.observe(140, 1_140);
        tl.observe(10, 1_180 + 20_000);
        assert_eq!(tl.len(), 1);
        assert_eq!(tl.min_offset_ms(), Some(21_170));
    }

    #[test]
    fn relay_age_tracks_sender_clock_and_caps() {
        let mut tl = SenderTimeline::new();
        tl.observe(1_000, 5_030);
        tl.observe(1_054, 5_084);
        // At server 5_100 the sender clock reads ~1_070: a state stamped 1_054 is 16 ms old.
        assert_eq!(relay_age_ms(&tl, 1_054, 5_100), Some(16));
        // Future-stamped states never extrapolate backward.
        assert_eq!(relay_age_ms(&tl, 1_200, 5_100), Some(0));
        // Very old states are capped.
        assert_eq!(
            relay_age_ms(&tl, 0, 9_000),
            Some(MAX_RELAY_EXTRAPOLATION_MS)
        );
    }

    #[test]
    fn resample_player_projects_moving_and_keeps_stationary() {
        let moving = PlayerState {
            player_id: PlayerId(3),
            pos: [10.0, 0.0, 5.0],
            vel: [5.0, 0.0, 0.0],
            ..PlayerState::default()
        };
        let out = resample_player_state(&moving, 40);
        assert!((out.pos[0] - 10.2).abs() < 1e-4);
        let still = PlayerState {
            pos: [1.0, 2.0, 3.0],
            ..PlayerState::default()
        };
        assert_eq!(resample_player_state(&still, 80).pos, still.pos);
        // Seated players move their vehicle position too.
        let seated = PlayerState {
            pos: [0.0; 3],
            vel: [0.0, 20.0, 0.0],
            seat_idx: 0,
            veh_net_id: NetEntityId(9),
            veh_pos: [0.0, 100.0, 0.0],
            ..PlayerState::default()
        };
        let out = resample_player_state(&seated, 50);
        assert!((out.veh_pos[1] - 101.0).abs() < 1e-4);
    }

    #[test]
    fn resample_vehicle_rotates_with_angular_velocity() {
        let veh = VehicleState {
            net_id: NetEntityId(1),
            owner: PlayerId(1),
            model: 1,
            pos: [0.0; 3],
            rot_quat: yaw(0.0),
            vel: [10.0, 0.0, 0.0],
            ang_vel: [0.0, 0.0, 1.0],
            steer_angle: 0.0,
            flags: 0,
            seat_occupants: Vec::new(),
        };
        let out = resample_vehicle_state(&veh, 100);
        assert!((out.pos[0] - 1.0).abs() < 1e-4);
        let w = angular_velocity_between(veh.rot_quat, out.rot_quat, 0.1);
        assert!((w[2] - 1.0).abs() < 1e-3, "w={w:?}");
    }

    #[test]
    fn quat_round_trips_through_rotation_columns() {
        let q = {
            let a = integrate_angular_velocity(yaw(0.7), [0.3, 0.0, 0.0], 0.5);
            integrate_angular_velocity(a, [0.0, -0.2, 0.0], 0.5)
        };
        let [x, y, z, w] = q;
        let c0 = [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y + w * z),
            2.0 * (x * z - w * y),
        ];
        let c1 = [
            2.0 * (x * y - w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z + w * x),
        ];
        let c2 = [
            2.0 * (x * z + w * y),
            2.0 * (y * z - w * x),
            1.0 - 2.0 * (x * x + y * y),
        ];
        let back = quat_from_rotation_columns(c0, c1, c2).expect("valid rotation");
        let dot = (q[0] * back[0] + q[1] * back[1] + q[2] * back[2] + q[3] * back[3]).abs();
        assert!(dot > 0.99999, "q={q:?} back={back:?}");
        assert!(quat_from_rotation_columns([f32::NAN; 3], c1, c2).is_none());
    }

    #[test]
    fn render_clock_is_monotonic_under_jitter_and_slews() {
        let mut clock = RenderClock::new(40.0);
        let mut seed = 0x1234_5678u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % 41
        };
        let mut prev: Option<u64> = None;
        let mut local = 10_000u64;
        let mut next_pkt = 10_000u64;
        let mut server = 500u64;
        while local < 20_000 {
            if local >= next_pkt {
                // Base one-way 30 ms + 0..40 ms jitter.
                clock.observe(local, server.saturating_sub(30 + rnd()));
                server += 40;
                next_pkt += 40;
            }
            if let Some(r) = clock.render_ms(local) {
                if let Some(p) = prev {
                    assert!(r >= p, "render clock went backward: {p} -> {r}");
                    // 16 ms frames: never more than 10 % warp (+1 ms rounding).
                    assert!(r - p <= 19, "render clock jumped {p} -> {r}");
                }
                prev = Some(r);
            }
            local += 16;
        }
        assert!(clock.delay_ms() >= RENDER_DELAY_MIN_MS);
        assert!(clock.delay_ms() <= RENDER_DELAY_MAX_MS);
    }

    /// Arrivals of packets sent every 40 ms (20 ms one-way, plus `spike` ms on every fifth),
    /// read by a game that polls every `frame_ms`: `(poll time, server time, poll gap)`.
    fn polled_arrivals(frame_ms: u64, spike: u64) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        let mut next_send = 0u64;
        let mut prev_poll = 0u64;
        let mut in_flight: Vec<(u64, u64)> = Vec::new();
        let mut poll = frame_ms;
        while poll < 30_000 {
            while next_send <= poll {
                let late = if (next_send / 40).is_multiple_of(5) {
                    spike
                } else {
                    0
                };
                in_flight.push((next_send + 20 + late, next_send));
                next_send += 40;
            }
            in_flight.retain(|&(arrive, sent)| {
                let ready = arrive <= poll;
                if ready {
                    out.push((poll, sent, poll - prev_poll));
                }
                !ready
            });
            prev_poll = poll;
            // 17 FPS-style frames that wander by +-10 % so polls drift against the 40 ms sends.
            poll += frame_ms - frame_ms / 10 + (poll * 7919 % (frame_ms / 5 + 1));
        }
        out
    }

    #[test]
    fn polling_wait_is_not_jitter() {
        // Each packet waits up to one 60 ms frame in the socket: not network jitter.
        let mut raw = RenderClock::new(40.0);
        let mut polled = RenderClock::new(40.0);
        for (local, server, gap) in polled_arrivals(60, 0) {
            raw.observe(local, server);
            polled.observe_polled(local, server, gap);
            let _ = raw.render_ms(local);
            let _ = polled.render_ms(local);
        }
        assert!(
            raw.delay_ms() > RENDER_DELAY_MIN_MS + 30.0,
            "{}",
            raw.delay_ms()
        );
        assert!(
            (polled.delay_ms() - RENDER_DELAY_MIN_MS).abs() < 5.0,
            "{}",
            polled.delay_ms()
        );

        // Real network spikes still grow the buffer for a 60 FPS (16 ms) poller.
        let mut calm = RenderClock::new(40.0);
        let mut rough = RenderClock::new(40.0);
        for ((lc, sc, gc), (lr, sr, gr)) in polled_arrivals(16, 0)
            .into_iter()
            .zip(polled_arrivals(16, 70))
        {
            calm.observe_polled(lc, sc, gc);
            rough.observe_polled(lr, sr, gr);
            let _ = calm.render_ms(lc);
            let _ = rough.render_ms(lr);
        }
        assert!(
            rough.delay_ms() > calm.delay_ms() + 30.0,
            "calm {} rough {}",
            calm.delay_ms(),
            rough.delay_ms()
        );
    }

    #[test]
    fn render_clock_delay_grows_with_jitter() {
        let mut calm = RenderClock::new(40.0);
        let mut rough = RenderClock::new(40.0);
        for i in 0..400u64 {
            calm.observe(i * 40 + 20, i * 40);
            let spike = if i % 5 == 0 { 70 } else { 0 };
            rough.observe(i * 40 + 20 + spike, i * 40);
            let _ = calm.render_ms(i * 40 + 20);
            let _ = rough.render_ms(i * 40 + 20);
        }
        assert!((calm.delay_ms() - RENDER_DELAY_MIN_MS).abs() < 1.0);
        assert!(
            rough.delay_ms() > calm.delay_ms() + 30.0,
            "rough={}",
            rough.delay_ms()
        );
    }
}

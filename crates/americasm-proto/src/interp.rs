//! Remote peer registry entry and snapshot interpolation buffer for smooth M2 rendering.

use std::collections::VecDeque;
use std::f32::consts::{PI, TAU};

use crate::types::{NetEntityId, PeerInfo, PlayerId, PlayerState, player_flags};

/// Default render delay behind latest received snapshot (milliseconds).
pub const DEFAULT_INTERP_DELAY_MS: u64 = 100;

/// Maximum dead-reckoning extrapolation window when packets arrive late (milliseconds).
pub const MAX_EXTRAPOLATION_MS: u64 = 150;

/// Maximum number of recent snapshots retained per remote player.
const MAX_SNAPSHOT_HISTORY: usize = 16;

/// Squared displacement threshold (5.0 m) above which on-foot / transition interpolation snaps.
const TELEPORT_SNAP_ON_FOOT_SQ: f32 = 25.0;

/// Squared displacement threshold (30.0 m) above which in-vehicle interpolation snaps.
const TELEPORT_SNAP_VEHICLE_SQ: f32 = 900.0;

/// Default spacing of server snapshots (ms, 25 Hz).
pub const DEFAULT_SNAPSHOT_INTERVAL_MS: u64 = 40;

#[derive(Clone, Debug)]
struct TimedSnapshot {
    recv_ms: u64,
    server_time_ms: u64,
    state: PlayerState,
}

/// Smoothly interpolated/extrapolated render transform for a remote player.
#[derive(Clone, Debug, PartialEq)]
pub struct InterpolatedState {
    pub player_id: PlayerId,
    pub pos: [f32; 3],
    pub heading: f32,
    pub vel: [f32; 3],
    pub ped_model: u64,
    pub weapon_hash: u32,
    pub flags: u32,
    pub veh_net_id: NetEntityId,
    pub veh_model: u64,
    pub veh_pos: [f32; 3],
    pub veh_heading: f32,
    pub seat_idx: i8,
}

impl From<&PlayerState> for InterpolatedState {
    fn from(s: &PlayerState) -> Self {
        Self {
            player_id: s.player_id,
            pos: s.pos,
            heading: s.heading,
            vel: s.vel,
            ped_model: s.ped_model,
            weapon_hash: s.weapon_hash,
            flags: s.flags,
            veh_net_id: s.veh_net_id,
            veh_model: s.veh_model,
            veh_pos: s.veh_pos,
            veh_heading: s.veh_heading,
            seat_idx: s.seat_idx,
        }
    }
}

/// Tracked remote player with identity metadata and snapshot interpolation history.
#[derive(Clone, Debug)]
pub struct RemotePlayer {
    pub player_id: PlayerId,
    pub nickname: String,
    pub ped_model: u64,
    pub last_seq: u32,
    pub last_recv_ms: u64,
    last_server_time_ms: u64,
    interp_delay_ms: u64,
    snapshot_interval_ms: u64,
    snapshots: VecDeque<TimedSnapshot>,
}

impl RemotePlayer {
    pub fn from_peer_info(info: PeerInfo) -> Self {
        Self {
            player_id: info.player_id,
            nickname: info.nickname,
            ped_model: info.ped_model,
            last_seq: 0,
            last_recv_ms: 0,
            last_server_time_ms: 0,
            interp_delay_ms: DEFAULT_INTERP_DELAY_MS,
            snapshot_interval_ms: DEFAULT_SNAPSHOT_INTERVAL_MS,
            snapshots: VecDeque::with_capacity(MAX_SNAPSHOT_HISTORY),
        }
    }

    pub fn new(player_id: PlayerId, nickname: impl Into<String>, ped_model: u64) -> Self {
        Self::from_peer_info(PeerInfo {
            player_id,
            nickname: nickname.into(),
            ped_model,
        })
    }

    /// Configures the interpolation delay in milliseconds.
    pub fn set_interp_delay_ms(&mut self, delay_ms: u64) {
        self.interp_delay_ms = delay_ms;
    }

    /// Sets the expected spacing of server snapshots (ms), used to anchor movement that starts
    /// after an idle heartbeat gap.
    pub fn set_snapshot_interval_ms(&mut self, interval_ms: u64) {
        self.snapshot_interval_ms = interval_ms.clamp(5, 200);
    }

    /// Server timeline stamp (ms) of the newest buffered snapshot, if any.
    pub fn newest_server_time_ms(&self) -> Option<u64> {
        self.snapshots.back().map(|s| s.server_time_ms)
    }

    /// Returns the most recently received raw [`PlayerState`], if any.
    pub fn latest_state(&self) -> Option<&PlayerState> {
        self.snapshots.back().map(|s| &s.state)
    }

    /// Returns the latest monotonic wire `server_time_ms` received for this peer (0 if none).
    pub fn latest_server_time_ms(&self) -> u64 {
        self.last_server_time_ms
    }

    /// Iterates over all buffered snapshots in chronological order as
    /// `(recv_ms, server_time_ms, &PlayerState)`.
    pub fn snapshots_iter(&self) -> impl Iterator<Item = (u64, u64, &PlayerState)> {
        self.snapshots
            .iter()
            .map(|s| (s.recv_ms, s.server_time_ms, &s.state))
    }

    /// Number of buffered snapshots currently held for interpolation.
    pub fn snapshot_count(&self) -> usize {
        self.snapshots.len()
    }

    /// Pushes a new incoming snapshot (ignoring out-of-order stale sequences).
    pub fn push_snapshot(&mut self, state: PlayerState, recv_ms: u64) {
        self.push_snapshot_with_server_time(state, recv_ms, recv_ms);
    }

    /// Pushes a new incoming snapshot tagged with both local arrival time (`recv_ms`) and the
    /// authoritative wire server timeline (`server_time_ms`), preserving spacing across bursts.
    pub fn push_snapshot_with_server_time(
        &mut self,
        mut state: PlayerState,
        recv_ms: u64,
        server_time_ms: u64,
    ) {
        if self.last_seq != 0
            && state.seq != 0
            && (state.seq.wrapping_sub(self.last_seq) as i32) <= 0
        {
            return;
        }
        if state.seq != 0 {
            self.last_seq = state.seq;
        }
        if state.ped_model != 0 {
            self.ped_model = state.ped_model;
        } else {
            state.ped_model = self.ped_model;
        }
        self.last_recv_ms = recv_ms;
        self.last_server_time_ms = self.last_server_time_ms.max(server_time_ms);

        // Keep server timeline monotonic; if two packets arrive in the same local ms burst,
        // preserve their exact server-side spacing on the local timeline too.
        let (ts_recv, ts_server) = match self.snapshots.back() {
            Some(prev) => {
                let ts_server = server_time_ms.max(prev.server_time_ms);
                let dt_srv = ts_server.saturating_sub(prev.server_time_ms);
                let ts_recv = if recv_ms <= prev.recv_ms && dt_srv > 0 {
                    prev.recv_ms
                        .saturating_add(dt_srv)
                        .min(recv_ms.saturating_add(200))
                } else {
                    recv_ms.max(prev.recv_ms)
                };
                (ts_recv, ts_server)
            }
            None => (recv_ms, server_time_ms),
        };

        // A stationary peer is only refreshed by slow idle heartbeats. When it starts moving, the
        // previous sample can be up to ~600 ms old, and interpolating across that whole gap makes
        // the avatar creep forward before the real motion. Anchor a copy of the resting pose one
        // snapshot interval before the first moving sample so motion starts when it really did.
        let interval = self.snapshot_interval_ms;
        let hold = self.snapshots.back().and_then(|prev| {
            let gap = ts_server.saturating_sub(prev.server_time_ms);
            let resting = vel_sq(prev.state.vel) < 0.05 * 0.05;
            let moved = dist_sq(prev.state.pos, state.pos) > 1e-6;
            (gap > interval.saturating_mul(2) && resting && moved).then(|| TimedSnapshot {
                recv_ms: ts_recv.saturating_sub(interval).max(prev.recv_ms),
                server_time_ms: ts_server - interval,
                state: prev.state.clone(),
            })
        });
        if let Some(hold) = hold {
            if self.snapshots.len() >= MAX_SNAPSHOT_HISTORY {
                self.snapshots.pop_front();
            }
            self.snapshots.push_back(hold);
        }

        if self.snapshots.len() >= MAX_SNAPSHOT_HISTORY {
            self.snapshots.pop_front();
        }
        self.snapshots.push_back(TimedSnapshot {
            recv_ms: ts_recv,
            server_time_ms: ts_server,
            state,
        });
    }

    /// Samples an interpolated (or short-window extrapolated) state at local `now_ms`.
    pub fn sample(&self, now_ms: u64) -> Option<InterpolatedState> {
        let target_ms = now_ms.saturating_sub(self.interp_delay_ms);
        self.sample_on_timeline(target_ms, |s| s.recv_ms)
    }

    /// Samples on the authoritative wire server timeline using `server_now_ms - interp_delay_ms`.
    pub fn sample_server_timeline(&self, server_now_ms: u64) -> Option<InterpolatedState> {
        let target_ms = server_now_ms.saturating_sub(self.interp_delay_ms);
        self.sample_on_timeline(target_ms, |s| s.server_time_ms)
    }

    /// Samples on the authoritative wire server timeline at an explicit `render_server_time_ms`.
    pub fn sample_at_server_time(&self, render_server_time_ms: u64) -> Option<InterpolatedState> {
        self.sample_on_timeline(render_server_time_ms, |s| s.server_time_ms)
    }

    fn sample_on_timeline<F: Fn(&TimedSnapshot) -> u64>(
        &self,
        target_ms: u64,
        ts_of: F,
    ) -> Option<InterpolatedState> {
        let newest = self.snapshots.back()?;
        if self.snapshots.len() == 1 {
            return Some(extrapolate(&newest.state, ts_of(newest), target_ms));
        }

        // Before oldest buffered sample: clamp to oldest.
        let oldest = self.snapshots.front()?;
        if target_ms <= ts_of(oldest) {
            return Some(InterpolatedState::from(&oldest.state));
        }

        // Ahead of newest buffered sample: bounded linear velocity dead-reckoning.
        if target_ms >= ts_of(newest) {
            return Some(extrapolate(&newest.state, ts_of(newest), target_ms));
        }

        // Find bracketing snapshots `ts(a) <= target_ms <= ts(b)`.
        for i in 0..self.snapshots.len() - 1 {
            let a = &self.snapshots[i];
            let b = &self.snapshots[i + 1];
            let a_ts = ts_of(a);
            let b_ts = ts_of(b);
            if target_ms >= a_ts && target_ms <= b_ts {
                let span = b_ts.saturating_sub(a_ts);
                let alpha = if span == 0 {
                    1.0
                } else {
                    ((target_ms - a_ts) as f32 / span as f32).clamp(0.0, 1.0)
                };
                return Some(interpolate(&a.state, &b.state, alpha));
            }
        }

        Some(InterpolatedState::from(&newest.state))
    }
}

fn interpolate(a: &PlayerState, b: &PlayerState, t: f32) -> InterpolatedState {
    let dx = b.pos[0] - a.pos[0];
    let dy = b.pos[1] - a.pos[1];
    let dz = b.pos[2] - a.pos[2];
    let dist_sq = dx * dx + dy * dy + dz * dz;
    let same_vehicle = a.veh_net_id == b.veh_net_id && b.veh_net_id.is_valid();
    let in_vehicle = b.veh_net_id.is_valid() || (b.flags & player_flags::IN_VEHICLE) != 0;
    let snap_sq = if in_vehicle && same_vehicle {
        TELEPORT_SNAP_VEHICLE_SQ
    } else {
        TELEPORT_SNAP_ON_FOOT_SQ
    };
    if dist_sq > snap_sq {
        return InterpolatedState::from(b);
    }

    InterpolatedState {
        player_id: b.player_id,
        pos: lerp_vec3(a.pos, b.pos, t),
        heading: lerp_angle(a.heading, b.heading, t),
        vel: lerp_vec3(a.vel, b.vel, t),
        ped_model: b.ped_model,
        weapon_hash: b.weapon_hash,
        flags: b.flags,
        veh_net_id: b.veh_net_id,
        veh_model: b.veh_model,
        veh_pos: if same_vehicle {
            lerp_vec3(a.veh_pos, b.veh_pos, t)
        } else {
            b.veh_pos
        },
        veh_heading: if same_vehicle {
            lerp_angle(a.veh_heading, b.veh_heading, t)
        } else {
            b.veh_heading
        },
        seat_idx: b.seat_idx,
    }
}

fn extrapolate(s: &PlayerState, snap_ms: u64, target_ms: u64) -> InterpolatedState {
    let dt_ms = target_ms.saturating_sub(snap_ms).min(MAX_EXTRAPOLATION_MS);
    let dt = dt_ms as f32 / 1000.0;
    let mut out = InterpolatedState::from(s);
    if dt > 0.0 {
        out.pos = [
            s.pos[0] + s.vel[0] * dt,
            s.pos[1] + s.vel[1] * dt,
            s.pos[2] + s.vel[2] * dt,
        ];
        if s.veh_net_id.is_valid() {
            out.veh_pos = [
                s.veh_pos[0] + s.vel[0] * dt,
                s.veh_pos[1] + s.vel[1] * dt,
                s.veh_pos[2] + s.vel[2] * dt,
            ];
        }
    }
    out
}

#[inline]
fn vel_sq(v: [f32; 3]) -> f32 {
    v[0] * v[0] + v[1] * v[1] + v[2] * v[2]
}

#[inline]
fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    d[0] * d[0] + d[1] * d[1] + d[2] * d[2]
}

#[inline]
fn lerp_vec3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Shortest-arc radian angle interpolation wrapped cleanly to `(-PI, PI]`.
#[inline]
pub fn lerp_angle(a: f32, b: f32, t: f32) -> f32 {
    let mut diff = (b - a) % TAU;
    if diff > PI {
        diff -= TAU;
    } else if diff < -PI {
        diff += TAU;
    }
    let mut res = (a + diff * t) % TAU;
    if res > PI {
        res -= TAU;
    } else if res < -PI {
        res += TAU;
    }
    res
}

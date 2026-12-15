//! Per-player adaptive smoothing delay and monotonic render clock (`Sync #11` / `T-024`).
//!
//! Strictly a leaf module (zero `unsafe`, zero FFI). Each remote player gets their own adaptive
//! render delay so a high-ping or jittery peer never inflates render latency for low-ping peers,
//! and local client frame hitches (`> 150 ms`) never inflate any remote peer's delay.
//!
//! Target delay per peer:
//! `clamp(p90(update_lateness_ms) + send_interval_ms + 10 ms, 20 ms, 250 ms)`
//! Slewing rates:
//! - Rises toward a higher target at `0.15 ms / ms`
//! - Falls toward a lower target at `0.03 ms / ms`
//! - Local client frame hitches strictly greater than `150 ms` are ignored for lateness tracking
//!   and delay slewing.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use americasm_proto::{
    InterpStats, InterpolatedState, NetEntityId, PlayerId, RemotePlayer, VehicleState, player_flags,
};

/// Sliding window size for per-peer arrival offset and update lateness tracking (~2.5 s at 25 Hz).
pub const PEER_LATENESS_WINDOW: usize = 64;

/// Fixed safety margin added on top of `p90(lateness) + send_interval_ms` (ms).
pub const PEER_DELAY_MARGIN_MS: f32 = 10.0;

/// Rate at which a peer's render delay rises toward a higher target (ms per ms of wall time).
pub const PEER_DELAY_RISE_RATE: f32 = 0.15;

/// Rate at which a peer's render delay falls toward a lower target (ms per ms of wall time).
pub const PEER_DELAY_FALL_RATE: f32 = 0.03;

/// Local frame delta threshold (ms) above which a frame is treated as a local client hitch and
/// ignored when measuring remote peer update lateness or slewing peer delays.
pub const PEER_LOCAL_HITCH_IGNORE_MS: u64 = 150;

/// Minimum clamped per-peer render delay (ms).
pub const PEER_DELAY_MIN_MS: f32 = 20.0;

/// Maximum clamped per-peer render delay (ms), bounded to the server lag-compensation rewind cap.
pub const PEER_DELAY_MAX_MS: f32 = 250.0;

/// Clock offset jump (ms) treated as a clock discontinuity (reconnect, wrap, host sleep).
pub const PEER_TIMELINE_RESET_MS: i64 = 5_000;

/// Render clock error (ms) beyond which the per-peer render clock snaps instead of slewing.
pub const PEER_RENDER_SNAP_MS: f64 = 400.0;

/// Maximum render-clock warp rate (6.5% faster or slower than wall time) so adaptive delay
/// changes converge swiftly without large single-frame velocity spikes.
const PEER_RENDER_SLEW_MAX: f64 = 0.065;

/// Proportional convergence time constant (ms) for monotonic render-clock tracking.
const PEER_RENDER_SLEW_TC_MS: f64 = 600.0;

/// Small error deadband (ms) below which the render clock coasts at exact 1.0x wall time so
/// sub-millisecond `min_offset` / `p90` quantization noise never triggers integer-ms steps.
const PEER_RENDER_SLEW_DEADBAND_MS: f64 = 2.5;

/// Maximum inter-update server gap (ms) treated as a late packet rather than an idle heartbeat.
const PEER_MAX_MOVING_GAP_MS: u64 = 250;

/// Exponential decay time constant (ms) for smoothed packet-loss gap headroom so rough WAN
/// links stay steady instead of sawtoothing when a single lost-packet sample leaves the window.
const PEER_LOSS_GAP_DECAY_MS: f32 = 4_000.0;

#[inline]
fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX / 2)
}

#[inline]
fn sanitize_interval_ms(interval_ms: f32) -> f32 {
    if interval_ms.is_finite() && interval_ms > 0.0 {
        interval_ms.clamp(5.0, 200.0)
    } else {
        40.0
    }
}

#[inline]
fn default_delay_for_interval(interval_ms: f32) -> f32 {
    (interval_ms + PEER_DELAY_MARGIN_MS).clamp(PEER_DELAY_MIN_MS, PEER_DELAY_MAX_MS)
}

#[inline]
fn dead_reckoned_ms(render_ms: u64, newest_ms: u64, vel: [f32; 3]) -> Option<u32> {
    if render_ms <= newest_ms {
        return None;
    }
    let sq = vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2];
    if !sq.is_finite() || sq < 0.1 * 0.1 {
        return None;
    }
    Some(render_ms.saturating_sub(newest_ms).min(u64::from(u32::MAX)) as u32)
}

#[derive(Clone, Copy, Debug, Default)]
struct LatenessSample {
    offset_ms: i64,
    poll_discount_ms: i64,
}

/// One peer's smooth, monotonic render clock with an independent adaptive smoothing delay.
#[derive(Clone, Debug)]
pub struct PeerRenderClock {
    samples: [LatenessSample; PEER_LATENESS_WINDOW],
    len: usize,
    head: usize,
    min_offset: i64,
    send_interval_ms: f32,
    delay_ms: f32,
    render_ms: Option<f64>,
    last_local_ms: Option<u64>,
    last_server_time_ms: Option<u64>,
    last_ingested_server_ms: Option<u64>,
    last_moving: bool,
    skip_next_gap: bool,
    loss_gap_ms: f32,
    snaps: u32,
}

impl Default for PeerRenderClock {
    fn default() -> Self {
        Self::new(40.0)
    }
}

impl PeerRenderClock {
    /// Creates a new per-peer render clock for a nominal server snapshot interval (`ms`).
    pub fn new(send_interval_ms: f32) -> Self {
        let interval = sanitize_interval_ms(send_interval_ms);
        Self {
            samples: [LatenessSample::default(); PEER_LATENESS_WINDOW],
            len: 0,
            head: 0,
            min_offset: 0,
            send_interval_ms: interval,
            delay_ms: default_delay_for_interval(interval),
            render_ms: None,
            last_local_ms: None,
            last_server_time_ms: None,
            last_ingested_server_ms: None,
            last_moving: false,
            skip_next_gap: false,
            loss_gap_ms: 0.0,
            snaps: 0,
        }
    }

    /// Clears all state while preserving the configured send interval.
    pub fn reset(&mut self) {
        *self = Self::new(self.send_interval_ms);
    }

    /// Updates the expected snapshot send interval (`ms`).
    pub fn set_send_interval_ms(&mut self, interval_ms: f32) {
        if interval_ms.is_finite() && interval_ms > 0.0 {
            self.send_interval_ms = interval_ms.clamp(5.0, 200.0);
        }
    }

    /// Nominal snapshot send interval (`ms`).
    pub fn send_interval_ms(&self) -> f32 {
        self.send_interval_ms
    }

    /// Records one received snapshot for this peer at local arrival time `recv_ms` with wire
    /// server timestamp `server_time_ms`.
    ///
    /// Frames with `poll_gap_ms > PEER_LOCAL_HITCH_IGNORE_MS` (`150 ms`) are treated as local
    /// client stalls and ignored so our own frame hitches never inflate remote peers' delays.
    pub fn observe(
        &mut self,
        recv_ms: u64,
        server_time_ms: u64,
        poll_gap_ms: u64,
        moving: bool,
    ) {
        if poll_gap_ms > PEER_LOCAL_HITCH_IGNORE_MS {
            self.last_server_time_ms = Some(server_time_ms);
            self.last_moving = moving;
            self.skip_next_gap = true;
            return;
        }

        let off = clamp_i64(recv_ms) - clamp_i64(server_time_ms);
        if self.len > 0 && (off - self.min_offset).abs() > PEER_TIMELINE_RESET_MS {
            let interval = self.send_interval_ms;
            let ingested = self.last_ingested_server_ms;
            *self = Self::new(interval);
            self.last_ingested_server_ms = ingested;
        }

        let prev_srv_opt = self.last_server_time_ms;
        let gap_late_ms = if !self.skip_next_gap && self.last_moving && moving {
            prev_srv_opt.map_or(0.0, |prev_srv| {
                let dt_srv = server_time_ms.saturating_sub(prev_srv);
                // Ignore tiny ±1-5 ms tick-quantization jitter; only treat genuine missed
                // snapshots (`>= 1.5 * send_interval_ms`) as packet-loss gaps.
                let missed_threshold = (self.send_interval_ms * 1.5).round() as u64;
                if dt_srv >= missed_threshold && dt_srv <= PEER_MAX_MOVING_GAP_MS {
                    (dt_srv as f32 - self.send_interval_ms).max(0.0)
                } else {
                    0.0
                }
            })
        } else {
            0.0
        };

        if gap_late_ms > self.loss_gap_ms {
            self.loss_gap_ms = gap_late_ms;
        } else if self.loss_gap_ms > 0.01
            && let Some(prev_srv) = prev_srv_opt
        {
            let dt = server_time_ms.saturating_sub(prev_srv).min(1_000) as f32;
            if dt > 0.0 {
                self.loss_gap_ms *= (-dt / PEER_LOSS_GAP_DECAY_MS).exp();
                if self.loss_gap_ms < 0.25 {
                    self.loss_gap_ms = 0.0;
                }
            }
        }

        self.skip_next_gap = false;
        self.last_server_time_ms = Some(server_time_ms);
        self.last_moving = moving;

        let sample = LatenessSample {
            offset_ms: off,
            poll_discount_ms: clamp_i64(poll_gap_ms),
        };
        if self.len < PEER_LATENESS_WINDOW {
            self.samples[(self.head + self.len) % PEER_LATENESS_WINDOW] = sample;
            self.len += 1;
        } else {
            self.samples[self.head] = sample;
            self.head = (self.head + 1) % PEER_LATENESS_WINDOW;
        }

        self.min_offset = (0..self.len)
            .map(|i| self.samples[(self.head + i) % PEER_LATENESS_WINDOW].offset_ms)
            .min()
            .unwrap_or(off);
    }

    /// 90th percentile of recent network update lateness (ms) across this peer's sliding window,
    /// deconvolved for frame-rate polling wait and augmented with any active moving-snapshot loss
    /// gap in the window.
    pub fn p90_lateness_ms(&self) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        let mut offsets = [0.0_f32; PEER_LATENESS_WINDOW];
        let mut polls = [0.0_f32; PEER_LATENESS_WINDOW];
        for i in 0..self.len {
            let s = self.samples[(self.head + i) % PEER_LATENESS_WINDOW];
            offsets[i] = (s.offset_ms - self.min_offset).clamp(0, 1_000) as f32;
            polls[i] = s.poll_discount_ms.clamp(0, 1_000) as f32;
        }
        offsets[..self.len].sort_by(f32::total_cmp);
        polls[..self.len].sort_by(f32::total_cmp);
        let idx = (90 * self.len).div_ceil(100) - 1;
        let raw_p90 = offsets[idx];
        let median_poll = polls[(self.len - 1) / 2];
        let p90_poll = polls[idx];
        // A polled receiver observes `Y = net_jitter + W` with `W ~ Uniform(0, P)`.
        // Subtracting full `P` per sample underestimates `net_jitter` by `~P/2` and pins delay at
        // the floor on WAN/17 FPS. Quadrature deconvolution `sqrt((p90(Y) - 0.5*P_med)^2 -
        // (0.45*P_90)^2)` removes polling quantization (including viewer frame-time variation)
        // while preserving true network jitter, and reduces identically to `raw_p90` when `P == 0`.
        let net_p90 = if median_poll > 0.0 {
            let shifted = (raw_p90 - 0.5 * median_poll).max(0.0);
            let poll_spread = 0.45 * p90_poll;
            (shifted * shifted - poll_spread * poll_spread)
                .max(0.0)
                .sqrt()
        } else {
            raw_p90
        };
        net_p90 + self.loss_gap_ms
    }

    /// Adaptive target delay for this peer:
    /// `clamp(p90(update lateness) + send_interval_ms + 10 ms, PEER_DELAY_MIN_MS, PEER_DELAY_MAX_MS)`.
    pub fn target_delay_ms(&self) -> f32 {
        (self.p90_lateness_ms() + self.send_interval_ms + PEER_DELAY_MARGIN_MS)
            .clamp(PEER_DELAY_MIN_MS, PEER_DELAY_MAX_MS)
    }

    /// Current slewed smoothing delay for this peer (ms).
    pub fn delay_ms(&self) -> f32 {
        self.delay_ms
    }

    /// Most recently computed monotonic render server timestamp (ms), if initialized.
    pub fn last_render_ms(&self) -> Option<u64> {
        self.render_ms.map(|v| v.max(0.0).round() as u64)
    }

    /// Number of times this peer's render clock had to snap rather than slew.
    pub fn snap_count(&self) -> u32 {
        self.snaps
    }

    /// Fastest-path estimate of server time for this peer at local time `local_ms`.
    pub fn server_now_ms(&self, local_ms: u64) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        Some((clamp_i64(local_ms) - self.min_offset).max(0) as u64)
    }

    /// Advances this peer's monotonic render clock to local time `local_ms`.
    ///
    /// Slews `delay_ms` toward `target_delay_ms()` at `0.15 ms/ms` up and `0.03 ms/ms` down,
    /// skipping delay slewing whenever a local frame hitch (`frame_dt_ms > 150 ms`) occurs.
    pub fn advance(&mut self, local_ms: u64, frame_dt_ms: u64) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        let server_now = (clamp_i64(local_ms) - self.min_offset) as f64;
        let raw_elapsed = self
            .last_local_ms
            .map_or(0, |prev| local_ms.saturating_sub(prev));
        let is_local_hitch = frame_dt_ms > PEER_LOCAL_HITCH_IGNORE_MS
            || raw_elapsed > PEER_LOCAL_HITCH_IGNORE_MS;

        if is_local_hitch {
            self.skip_next_gap = true;
        } else if raw_elapsed > 0 {
            let dt = raw_elapsed as f32;
            let target = self.target_delay_ms();
            if target > self.delay_ms {
                self.delay_ms = (self.delay_ms + PEER_DELAY_RISE_RATE * dt).min(target);
            } else if target < self.delay_ms {
                self.delay_ms = (self.delay_ms - PEER_DELAY_FALL_RATE * dt).max(target);
            }
        }

        let target_render = server_now - f64::from(self.delay_ms);
        let next = match self.render_ms {
            None => target_render,
            Some(prev) => {
                let elapsed = raw_elapsed as f64;
                let predicted = prev + elapsed;
                let err = target_render - predicted;
                if err.abs() > PEER_RENDER_SNAP_MS {
                    self.snaps = self.snaps.saturating_add(1);
                    target_render.max(prev)
                } else if err.abs() <= PEER_RENDER_SLEW_DEADBAND_MS {
                    predicted
                } else {
                    // Converge smoothly (~500 ms time constant, matching `RenderClock`) so small
                    // `min_offset` wobbles never inject single-frame velocity spikes, while
                    // bounding time warp to ±8% (strictly monotonic).
                    let gain = (elapsed / PEER_RENDER_SLEW_TC_MS).clamp(0.0, 1.0);
                    let limit = elapsed * PEER_RENDER_SLEW_MAX;
                    predicted + (err * gain).clamp(-limit, limit)
                }
            }
        };
        let clamped = next.max(0.0);
        self.last_local_ms = Some(
            self.last_local_ms
                .map_or(local_ms, |prev| prev.max(local_ms)),
        );
        self.render_ms = Some(clamped);
        Some(clamped.round() as u64)
    }

    #[inline]
    fn is_new_snapshot(&self, server_time_ms: u64) -> bool {
        self.last_ingested_server_ms
            .is_none_or(|prev| server_time_ms > prev)
    }

    #[inline]
    fn mark_ingested(&mut self, server_time_ms: u64) {
        self.last_ingested_server_ms = Some(
            self.last_ingested_server_ms
                .map_or(server_time_ms, |prev| prev.max(server_time_ms)),
        );
    }
}

/// Summary snapshot of a peer's current render delay state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerRenderDelayStats {
    pub player_id: PlayerId,
    pub delay_ms: f32,
    pub target_delay_ms: f32,
    pub p90_lateness_ms: f32,
    pub render_ms: Option<u64>,
    pub snaps: u32,
}

/// Collection of per-player render clocks managed by `world_sync`.
#[derive(Clone, Debug)]
pub struct PerPlayerRenderClocks {
    clocks: HashMap<PlayerId, PeerRenderClock>,
    /// Effective render timestamp last used to sample each peer (equals the vehicle's resolved
    /// clock when the peer is seated in a synced vehicle, otherwise the peer's own clock).
    effective_render_ms: HashMap<PlayerId, u64>,
    epoch: Option<Instant>,
    last_frame_ms: Option<u64>,
    transport_offset_ms: Option<i64>,
    send_interval_ms: f32,
    interp_stats: InterpStats,
}

impl Default for PerPlayerRenderClocks {
    fn default() -> Self {
        Self::new(40.0)
    }
}

impl PerPlayerRenderClocks {
    pub fn new(send_interval_ms: f32) -> Self {
        Self {
            clocks: HashMap::new(),
            effective_render_ms: HashMap::new(),
            epoch: None,
            last_frame_ms: None,
            transport_offset_ms: None,
            send_interval_ms: sanitize_interval_ms(send_interval_ms),
            interp_stats: InterpStats::default(),
        }
    }

    /// Resets all per-peer clocks and frame tracking (disconnect / session swap).
    pub fn clear(&mut self) {
        self.clocks.clear();
        self.effective_render_ms.clear();
        self.epoch = None;
        self.last_frame_ms = None;
        self.transport_offset_ms = None;
        self.interp_stats = InterpStats::default();
    }

    /// Updates the nominal server snapshot interval (`ms`) for existing and future peers.
    pub fn set_send_interval_ms(&mut self, interval_ms: f32) {
        if interval_ms.is_finite() && interval_ms > 0.0 {
            self.send_interval_ms = interval_ms.clamp(5.0, 200.0);
            for clock in self.clocks.values_mut() {
                clock.set_send_interval_ms(self.send_interval_ms);
            }
        }
    }

    /// Records an observed snapshot directly for `pid` (used by deterministic replays and tests).
    pub fn observe_peer(
        &mut self,
        pid: PlayerId,
        recv_ms: u64,
        server_time_ms: u64,
        poll_gap_ms: u64,
        moving: bool,
    ) {
        let interval = sanitize_interval_ms(self.send_interval_ms);
        let clock = self
            .clocks
            .entry(pid)
            .or_insert_with(|| PeerRenderClock::new(interval));
        clock.observe(recv_ms, server_time_ms, poll_gap_ms, moving);
    }

    /// Advances `pid`'s render clock directly to `local_ms` with frame delta `frame_dt_ms`.
    pub fn advance_peer(&mut self, pid: PlayerId, local_ms: u64, frame_dt_ms: u64) -> Option<u64> {
        self.clocks.get_mut(&pid)?.advance(local_ms, frame_dt_ms)
    }

    /// Returns a reference to `pid`'s render clock, if tracked.
    pub fn peer_clock(&self, pid: PlayerId) -> Option<&PeerRenderClock> {
        self.clocks.get(&pid)
    }

    /// Returns `pid`'s last computed own render timestamp on the server timeline (ms).
    pub fn last_render_ms(&self, pid: PlayerId) -> Option<u64> {
        self.clocks.get(&pid).and_then(PeerRenderClock::last_render_ms)
    }

    /// Returns the effective server render timestamp (`ms`) last used to sample `pid`:
    /// equals the vehicle's resolved clock when `pid` is seated in a synced vehicle, otherwise
    /// `pid`'s own per-player render clock.
    pub fn effective_render_ms(&self, pid: PlayerId) -> Option<u64> {
        self.effective_render_ms
            .get(&pid)
            .copied()
            .or_else(|| self.last_render_ms(pid))
    }

    /// Resolves the unified server render timestamp (`ms`) for `veh` so a vehicle and every
    /// remote player seated inside it stay locked on the exact same frame with zero
    /// extrapolation drift:
    /// 1. The earliest (minimum) tracked render timestamp across all remote occupants seated in
    ///    `veh.seat_occupants` (for a solo driver, that is simply the driver's own clock; for a
    ///    mixed-ping car, every occupant + the car interpolate cleanly on the same timestamp).
    /// 2. Otherwise the vehicle's remote `owner` if tracked.
    /// 3. Otherwise `fallback_render_ms` (unowned / locally-owned vehicle).
    pub fn resolve_vehicle_render_ms(
        &self,
        veh: &VehicleState,
        fallback_render_ms: Option<u64>,
    ) -> Option<u64> {
        let mut min_occ_render: Option<u64> = None;
        for &(_, occ_pid) in &veh.seat_occupants {
            if let Some(r) = self.last_render_ms(occ_pid) {
                min_occ_render = Some(min_occ_render.map_or(r, |cur| cur.min(r)));
            }
        }
        if min_occ_render.is_some() {
            return min_occ_render;
        }
        if veh.owner.is_valid()
            && let Some(r) = self.last_render_ms(veh.owner)
        {
            return Some(r);
        }
        fallback_render_ms
    }

    /// Returns `pid`'s current adaptive smoothing delay (ms).
    pub fn delay_ms(&self, pid: PlayerId) -> Option<f32> {
        self.clocks.get(&pid).map(PeerRenderClock::delay_ms)
    }

    /// Drops clocks for remote players that have left the session.
    pub fn retain_peers(&mut self, peers: &BTreeMap<PlayerId, RemotePlayer>) {
        self.clocks.retain(|pid, _| peers.contains_key(pid));
        self.effective_render_ms
            .retain(|pid, _| peers.contains_key(pid));
    }

    /// Takes and resets accumulated per-peer interpolation statistics.
    pub fn take_interp_stats(&mut self) -> InterpStats {
        std::mem::take(&mut self.interp_stats)
    }

    /// Ingests any newly arrived snapshots from `peers`, advances each peer's independent render
    /// clock at `local_ms`, locks seated occupants to their vehicle's resolved per-player clock
    /// (`vehicles`), and invokes `visit(pid, interpolated_state, peer, effective_render_ms)`.
    pub fn sample_peers_with_vehicles_at_ms(
        &mut self,
        local_ms: u64,
        fallback_render_ms: Option<u64>,
        peers: &BTreeMap<PlayerId, RemotePlayer>,
        vehicles: &[(NetEntityId, VehicleState)],
        mut visit: impl FnMut(PlayerId, InterpolatedState, &RemotePlayer, Option<u64>),
    ) {
        let frame_dt_ms = self
            .last_frame_ms
            .map_or(0, |prev| local_ms.saturating_sub(prev));
        self.last_frame_ms = Some(local_ms);
        self.retain_peers(peers);

        let interval = sanitize_interval_ms(self.send_interval_ms);
        let is_local_hitch = frame_dt_ms > PEER_LOCAL_HITCH_IGNORE_MS;

        // Align `local_ms` onto the transport's `recv_ms` origin when `local_ms` comes from a
        // separate monotonic epoch (`Instant`). In tests where `local_ms == recv_ms`, delta is 0.
        // Only read each peer's *first* new snapshot in this frame (never synthetically bumped
        // by `RemotePlayer::push_snapshot_at_tick`'s burst spacing), preferring single-snapshot
        // arrivals so `transport_offset_ms` never drifts into the future.
        if !is_local_hitch {
            let mut single_recv: Option<u64> = None;
            let mut any_first_recv: Option<u64> = None;
            for (&pid, rp) in peers {
                let prev_srv = self
                    .clocks
                    .get(&pid)
                    .and_then(|c| c.last_ingested_server_ms);
                let mut count = 0usize;
                let mut first_recv: Option<u64> = None;
                for (recv_ms, srv_ms, _) in rp.snapshots_iter() {
                    if prev_srv.is_none_or(|p| srv_ms > p) {
                        count += 1;
                        if first_recv.is_none() {
                            first_recv = Some(recv_ms);
                        }
                    }
                }
                if let Some(r) = first_recv {
                    any_first_recv = Some(any_first_recv.map_or(r, |m| m.max(r)));
                    if count == 1 {
                        single_recv = Some(single_recv.map_or(r, |m| m.max(r)));
                    }
                }
            }
            if let Some(recv_ms) = single_recv.or_else(|| {
                self.transport_offset_ms
                    .is_none()
                    .then_some(any_first_recv)
                    .flatten()
            }) {
                let delta = clamp_i64(recv_ms) - clamp_i64(local_ms);
                self.transport_offset_ms = Some(match self.transport_offset_ms {
                    Some(prev) if (delta - prev).abs() <= PEER_TIMELINE_RESET_MS => prev.min(delta),
                    _ => delta,
                });
            }
        }
        let clock_now_ms =
            (clamp_i64(local_ms) + self.transport_offset_ms.unwrap_or(0)).max(0) as u64;

        // Pass 1: ingest newly arrived snapshots and advance every peer's own clock so every
        // driver/owner clock is current before resolving shared vehicle-occupant timestamps.
        for (&pid, rp) in peers {
            let clock = self
                .clocks
                .entry(pid)
                .or_insert_with(|| PeerRenderClock::new(interval));
            clock.set_send_interval_ms(interval);

            for (recv_ms, srv_ms, st) in rp.snapshots_iter() {
                if clock.is_new_snapshot(srv_ms) {
                    let v_sq = st.vel[0] * st.vel[0] + st.vel[1] * st.vel[1];
                    let moving = v_sq.is_finite() && v_sq >= 0.01;
                    // `RemotePlayer::push_snapshot_at_tick` bumps the 2nd+ snapshot in a same-frame
                    // burst to `prev.recv_ms + dt_srv` (past `clock_now_ms`), whereas synthetic
                    // idle-to-moving hold anchors have `recv_ms < clock_now_ms`. Clamping to
                    // `clock_now_ms` removes synthetic burst bumps without corrupting hold anchors
                    // or other peers' arrival times.
                    let arrival_ms = recv_ms.min(clock_now_ms);
                    clock.observe(arrival_ms, srv_ms, frame_dt_ms, moving);
                    clock.mark_ingested(srv_ms);
                }
            }
            let _ = clock.advance(clock_now_ms, frame_dt_ms);
        }

        // Pass 2: sample each peer at its effective render timestamp (locking seated passengers
        // and drivers onto the exact same per-vehicle resolved clock as their car).
        for (&pid, rp) in peers {
            let seated_veh = rp
                .latest_state()
                .and_then(|st| {
                    let seated = st.veh_net_id.is_valid()
                        && (st.seat_idx >= 0 || (st.flags & player_flags::IN_VEHICLE) != 0);
                    seated
                        .then(|| vehicles.iter().find(|(vid, _)| *vid == st.veh_net_id))
                        .flatten()
                })
                .or_else(|| {
                    vehicles
                        .iter()
                        .find(|(_, v)| v.seat_occupants.iter().any(|&(_, occ)| occ == pid))
                });

            let peer_render_ms = match seated_veh {
                Some((_, veh_st)) => self
                    .resolve_vehicle_render_ms(veh_st, fallback_render_ms)
                    .or_else(|| self.last_render_ms(pid)),
                None => self.last_render_ms(pid).or(fallback_render_ms),
            };
            if let Some(r_ms) = peer_render_ms {
                self.effective_render_ms.insert(pid, r_ms);
            } else {
                self.effective_render_ms.remove(&pid);
            }

            let Some(ist) = (match peer_render_ms {
                Some(t) => rp.sample_at_server_time(t),
                None => rp.sample(clock_now_ms),
            }) else {
                continue;
            };

            self.interp_stats.samples = self.interp_stats.samples.saturating_add(1);
            self.interp_stats.depth_sum = self
                .interp_stats
                .depth_sum
                .saturating_add(rp.snapshot_count() as u64);
            if let (Some(r_ms), Some(newest), Some(latest)) = (
                peer_render_ms,
                rp.newest_server_time_ms(),
                rp.latest_state(),
            ) && let Some(ahead) = dead_reckoned_ms(r_ms, newest, latest.vel)
            {
                self.interp_stats.extrapolated = self.interp_stats.extrapolated.saturating_add(1);
                self.interp_stats.max_extrapolation_ms =
                    self.interp_stats.max_extrapolation_ms.max(ahead);
            }

            visit(pid, ist, rp, peer_render_ms);
        }
    }

    /// Wall-clock wrapper around [`Self::sample_peers_with_vehicles_at_ms`] driven by `now: Instant`.
    pub fn sample_peers_with_vehicles_now(
        &mut self,
        now: Instant,
        send_interval_ms: f32,
        fallback_render_ms: Option<u64>,
        peers: &BTreeMap<PlayerId, RemotePlayer>,
        vehicles: &[(NetEntityId, VehicleState)],
        visit: impl FnMut(PlayerId, InterpolatedState, &RemotePlayer, Option<u64>),
    ) {
        self.set_send_interval_ms(send_interval_ms);
        let epoch = *self.epoch.get_or_insert(now);
        let local_ms = now.saturating_duration_since(epoch).as_millis() as u64;
        self.sample_peers_with_vehicles_at_ms(
            local_ms,
            fallback_render_ms,
            peers,
            vehicles,
            visit,
        );
    }

    /// Ingests any newly arrived snapshots from `peers`, advances each peer's independent render
    /// clock at `local_ms`, and invokes `visit(pid, interpolated_state, peer, peer_render_ms)`.
    pub fn sample_peers_at_ms(
        &mut self,
        local_ms: u64,
        fallback_render_ms: Option<u64>,
        peers: &BTreeMap<PlayerId, RemotePlayer>,
        visit: impl FnMut(PlayerId, InterpolatedState, &RemotePlayer, Option<u64>),
    ) {
        self.sample_peers_with_vehicles_at_ms(local_ms, fallback_render_ms, peers, &[], visit);
    }

    /// Wall-clock wrapper around [`Self::sample_peers_at_ms`] driven by `now: Instant`.
    pub fn sample_peers_now(
        &mut self,
        now: Instant,
        send_interval_ms: f32,
        fallback_render_ms: Option<u64>,
        peers: &BTreeMap<PlayerId, RemotePlayer>,
        visit: impl FnMut(PlayerId, InterpolatedState, &RemotePlayer, Option<u64>),
    ) {
        self.sample_peers_with_vehicles_now(
            now,
            send_interval_ms,
            fallback_render_ms,
            peers,
            &[],
            visit,
        );
    }

    /// Returns a diagnostic snapshot of every tracked peer's adaptive delay state.
    pub fn stats_snapshot(&self) -> Vec<PeerRenderDelayStats> {
        self.clocks
            .iter()
            .map(|(&player_id, c)| PeerRenderDelayStats {
                player_id,
                delay_ms: c.delay_ms(),
                target_delay_ms: c.target_delay_ms(),
                p90_lateness_ms: c.p90_lateness_ms(),
                render_ms: c.last_render_ms(),
                snaps: c.snap_count(),
            })
            .collect()
    }
}

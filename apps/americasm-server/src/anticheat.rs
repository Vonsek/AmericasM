//! Track V3.6 — Server-Authoritative Anti-Cheat v2 & Queue Crash-Grace.
//!
//! Clean-room Rust implementation providing:
//! - Movement & physics envelope validation (per-mode speed & acceleration bounds with
//!   server-teleport, ragdoll, and RTT-latency grace windows for 0% false positives).
//! - Combat integrity checks (weapon fire-rate & range sanity, godmode damage-vs-health
//!   discrepancy scoring, and entity-spawn spam rate limiting).
//! - Configurable per-rule [`AntiCheatAction`] (`Log | Warn | Snapback | Kick | Ban`).
//! - [`SaltedBanMatcher`]: BLAKE3 keyed/salted non-reversible token-set ban matching.
//! - [`QueueGraceTable`]: 3-minute disconnect slot hold for crash/reconnect priority.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use americasm_proto::{NetEntityId, PlayerId};

/// Default queue crash-grace hold window (3 minutes = 180 seconds).
pub const DEFAULT_QUEUE_GRACE_DURATION: Duration = Duration::from_secs(180);

/// Default server-teleport grace window (1.5 s tolerates 1-2 RTTs of in-flight client packets).
pub const DEFAULT_TELEPORT_GRACE: Duration = Duration::from_millis(1_500);

/// Default ragdoll / explosion knockback grace window (2.5 s).
pub const DEFAULT_RAGDOLL_GRACE: Duration = Duration::from_millis(2_500);

/// After a server-tracked seat change the movement envelope keeps its previous mode this long:
/// a new seat does not grant the vehicle envelope at once, and leaving a vehicle at speed is not
/// judged by the on-foot envelope (ac2-02).
pub const SEAT_ENVELOPE_GRACE: Duration = Duration::from_secs(2);

/// Action enforced when an Anti-Cheat v2 rule triggers.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AntiCheatAction {
    Log,
    Warn,
    Snapback,
    Kick,
    Ban,
    /// Internal, not configurable: refuse this packet and do nothing else (a packet still in
    /// flight while a snap-back is pending).
    Drop,
}

/// Distinct Anti-Cheat v2 rule categories for per-rule action configuration.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AntiCheatRule {
    MovementSpeed,
    MovementAcceleration,
    Teleport,
    FireRate,
    WeaponRange,
    Godmode,
    EntitySpam,
}

impl AntiCheatRule {
    /// Short wording for the player's disconnect card.
    pub const fn player_facing(self) -> &'static str {
        match self {
            Self::MovementSpeed => "moving faster than the game allows",
            Self::MovementAcceleration => "impossible acceleration",
            Self::Teleport => "teleporting",
            Self::FireRate => "firing faster than the weapon allows",
            Self::WeaponRange => "hits beyond weapon range",
            Self::Godmode => "taking damage without losing health",
            Self::EntitySpam => "spawning too many entities",
        }
    }
}

/// Configurable per-rule action policy for Anti-Cheat v2.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AntiCheatPolicy {
    pub movement_speed: AntiCheatAction,
    pub movement_acceleration: AntiCheatAction,
    pub teleport: AntiCheatAction,
    pub fire_rate: AntiCheatAction,
    pub weapon_range: AntiCheatAction,
    pub godmode: AntiCheatAction,
    pub entity_spam: AntiCheatAction,
    /// Maximum entity spawns allowed inside `entity_spam_window`.
    pub max_entity_spawns_per_window: usize,
    pub entity_spam_window: Duration,
    /// Minimum accumulated unaccounted damage before flagging godmode.
    pub godmode_damage_threshold: u32,
}

impl Default for AntiCheatPolicy {
    fn default() -> Self {
        Self {
            movement_speed: AntiCheatAction::Snapback,
            movement_acceleration: AntiCheatAction::Warn,
            teleport: AntiCheatAction::Snapback,
            fire_rate: AntiCheatAction::Warn,
            weapon_range: AntiCheatAction::Log,
            godmode: AntiCheatAction::Kick,
            entity_spam: AntiCheatAction::Kick,
            max_entity_spawns_per_window: 10,
            entity_spam_window: Duration::from_secs(5),
            godmode_damage_threshold: 150,
        }
    }
}

impl AntiCheatPolicy {
    #[inline]
    pub const fn action_for(&self, rule: AntiCheatRule) -> AntiCheatAction {
        match rule {
            AntiCheatRule::MovementSpeed => self.movement_speed,
            AntiCheatRule::MovementAcceleration => self.movement_acceleration,
            AntiCheatRule::Teleport => self.teleport,
            AntiCheatRule::FireRate => self.fire_rate,
            AntiCheatRule::WeaponRange => self.weapon_range,
            AntiCheatRule::Godmode => self.godmode,
            AntiCheatRule::EntitySpam => self.entity_spam,
        }
    }
}

/// Movement/vehicle locomotion mode determining physical speed & acceleration envelopes.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MovementMode {
    OnFoot,
    Swimming,
    Parachute,
    GroundVehicle,
    Boat,
    Aircraft,
}

/// Physical speed & acceleration envelope for a [`MovementMode`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PhysicsEnvelope {
    pub max_speed_mps: f32,
    pub max_accel_mps2: f32,
    pub base_jitter_m: f32,
}

impl MovementMode {
    #[inline]
    pub const fn envelope(self) -> PhysicsEnvelope {
        match self {
            // Horizontal: sprinting is about 9 m/s; the 12 m budget absorbs a ragdoll fling
            // (hit by a car, an explosion) of under a second.
            Self::OnFoot => PhysicsEnvelope {
                max_speed_mps: 16.0,
                max_accel_mps2: 45.0,
                base_jitter_m: 12.0,
            },
            Self::Swimming => PhysicsEnvelope {
                max_speed_mps: 8.5,
                max_accel_mps2: 30.0,
                base_jitter_m: 5.0,
            },
            Self::Parachute => PhysicsEnvelope {
                max_speed_mps: 65.0,
                max_accel_mps2: 60.0,
                base_jitter_m: 12.0,
            },
            // Any seat: the server does not know the vehicle class, and planes and tuned
            // supercars both go past 115 m/s.
            Self::GroundVehicle => PhysicsEnvelope {
                max_speed_mps: 150.0,
                max_accel_mps2: 90.0,
                base_jitter_m: 16.0,
            },
            Self::Boat => PhysicsEnvelope {
                max_speed_mps: 65.0,
                max_accel_mps2: 55.0,
                base_jitter_m: 12.0,
            },
            Self::Aircraft => PhysicsEnvelope {
                max_speed_mps: 260.0,
                max_accel_mps2: 140.0,
                base_jitter_m: 25.0,
            },
        }
    }
}

/// Structured violation emitted by [`AntiCheatEngine`].
#[derive(Clone, Debug, PartialEq)]
pub struct AntiCheatFinding {
    pub player_id: PlayerId,
    pub rule: AntiCheatRule,
    pub action: AntiCheatAction,
    pub detail: String,
    pub snapback_pos: Option<[f32; 3]>,
}

/// Maximum distance (m) from `snap_pos` accepted when a client complies with a snapback.
pub const SNAPBACK_ACCEPT_RADIUS_M: f32 = 4.0;

/// How long a client gets to apply a snapback before the window counts as ignored. Packets in
/// the window that are not at the snap position are refused but not counted: they were sent
/// before the client saw the snapback (ping, resends, a hitch flushing queued states).
pub const SNAPBACK_WINDOW: Duration = Duration::from_secs(4);

/// Snapback windows ignored in a row before the finding becomes a kick. An unmodified client
/// always applies a snapback, so this only happens when a client drops them on purpose.
pub const SNAPBACKS_IGNORED_KICK: u32 = 3;

/// Downward speed (m/s) a falling or skydiving player may reach; never judged as speed.
pub const MAX_FALL_SPEED_MPS: f32 = 90.0;

/// Sinking faster than this (m/s) means airborne: an on-foot player then gets the parachute
/// envelope, as a skydive or a jump off a roof covers ground fast.
pub const AIRBORNE_SINK_MPS: f32 = 8.0;

/// A sample that ends a silence at least this long leaves catch-up credit (see `catchup`).
pub const CATCHUP_GAP: Duration = Duration::from_millis(250);

/// How long catch-up credit stays valid after the sample that ended the silence.
pub const CATCHUP_WINDOW: Duration = Duration::from_millis(500);

/// Per-player Anti-Cheat v2 tracking state.
#[derive(Clone, Debug)]
struct PlayerTrack {
    last_pos: Option<[f32; 3]>,
    last_vel_mps: f32,
    last_sample_at: Option<Instant>,
    /// Leaky-bucket distance burst budget (m) that absorbs single-packet lag spikes
    /// without allowing sustained per-tick micro-step speed hacks.
    burst_budget_m: Option<f32>,
    /// Catch-up credit (m) and its expiry. After a lag spike a client flushes the states it
    /// queued; when that burst lands across two server ticks, the second part arrives a few ms
    /// after the first and would be judged as a fresh 16 ms step (a false snapback). The sample
    /// that ends the silence leaves the part of the silence's allowance it did not use, and the
    /// rest of the burst may spend it within [`CATCHUP_WINDOW`]. It never adds distance: a
    /// single packet after the same silence may already cover all of it.
    catchup: Option<(f32, Instant)>,
    teleport_grace_until: Option<Instant>,
    /// Pending snapback target and deadline; client must return near `snap_pos` before re-anchoring.
    snapback_anchor: Option<([f32; 3], Instant)>,
    /// The refused position that caused the pending snapback (the last one flagged).
    last_rejected_pos: Option<[f32; 3]>,
    /// A packet away from the snap position arrived in the current snapback window.
    snapback_noncompliant: bool,
    /// Snapback windows ignored in a row.
    snapbacks_ignored: u32,
    ragdoll_grace_until: Option<Instant>,
    last_shot_at: Option<Instant>,
    rapid_fire_streak: u32,
    expected_damage_unaccounted: u32,
    last_observed_health: Option<u16>,
    /// Lowest client-reported health observed since the last server-authorized heal/respawn.
    min_observed_health_since_heal: Option<u16>,
    entity_spawns: VecDeque<Instant>,
    /// Server-reserved vehicle seat last seen for this player.
    seat_vehicle: Option<NetEntityId>,
    /// When `seat_vehicle` last changed.
    seat_changed_at: Option<Instant>,
    /// Envelope mode in effect before the last seat change.
    mode_before_seat_change: MovementMode,
}

impl Default for PlayerTrack {
    fn default() -> Self {
        Self {
            last_pos: None,
            last_vel_mps: 0.0,
            last_sample_at: None,
            burst_budget_m: None,
            catchup: None,
            teleport_grace_until: None,
            snapback_anchor: None,
            last_rejected_pos: None,
            snapback_noncompliant: false,
            snapbacks_ignored: 0,
            ragdoll_grace_until: None,
            last_shot_at: None,
            rapid_fire_streak: 0,
            expected_damage_unaccounted: 0,
            last_observed_health: None,
            min_observed_health_since_heal: None,
            entity_spawns: VecDeque::new(),
            seat_vehicle: None,
            seat_changed_at: None,
            mode_before_seat_change: MovementMode::OnFoot,
        }
    }
}

/// Server-authoritative Anti-Cheat v2 validator.
#[derive(Clone, Debug)]
pub struct AntiCheatEngine {
    policy: AntiCheatPolicy,
    players: HashMap<PlayerId, PlayerTrack>,
}

impl Default for AntiCheatEngine {
    fn default() -> Self {
        Self::new(AntiCheatPolicy::default())
    }
}

impl AntiCheatEngine {
    pub fn new(policy: AntiCheatPolicy) -> Self {
        Self {
            policy,
            players: HashMap::new(),
        }
    }

    pub fn policy(&self) -> &AntiCheatPolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: AntiCheatPolicy) {
        self.policy = policy;
    }

    /// Removes all tracking state when a player disconnects.
    pub fn remove_player(&mut self, player_id: PlayerId) {
        self.players.remove(&player_id);
    }

    /// Grants a server-authorized teleport grace window and snaps the reference position so
    /// legitimate spawns/admin teleports produce 0% false positives.
    pub fn grant_teleport_grace(
        &mut self,
        player_id: PlayerId,
        target_pos: [f32; 3],
        now: Instant,
        duration: Duration,
    ) {
        let track = self.players.entry(player_id).or_default();
        track.last_pos = Some(target_pos);
        track.last_vel_mps = 0.0;
        track.last_sample_at = Some(now);
        track.burst_budget_m = None;
        track.catchup = None;
        track.snapback_anchor = None;
        track.teleport_grace_until = Some(now + duration);
    }

    /// Records an Anti-Cheat `Snapback` enforcement at `snap_pos`.
    /// Unlike `grant_teleport_grace`, this does NOT blindly re-anchor to arbitrary client
    /// positions; the client must report a position within [`SNAPBACK_ACCEPT_RADIUS_M`] of
    /// `snap_pos` to clear the snapback state.
    pub fn record_snapback(
        &mut self,
        player_id: PlayerId,
        snap_pos: [f32; 3],
        now: Instant,
        duration: Duration,
    ) {
        let track = self.players.entry(player_id).or_default();
        track.last_pos = Some(snap_pos);
        track.last_vel_mps = 0.0;
        track.last_sample_at = Some(now);
        track.catchup = None;
        track.snapback_anchor = Some((snap_pos, now + duration.max(SNAPBACK_WINDOW)));
        track.snapback_noncompliant = false;
    }

    /// Grants a ragdoll/knockback grace window so explosion launches or falls never trigger false positives.
    pub fn grant_ragdoll_grace(&mut self, player_id: PlayerId, now: Instant, duration: Duration) {
        let track = self.players.entry(player_id).or_default();
        track.ragdoll_grace_until = Some(now + duration);
    }

    /// Picks the movement envelope from the server-reserved seat (`None` = on foot). A seat change
    /// takes effect only after [`SEAT_ENVELOPE_GRACE`]; until then the previous mode is kept, so
    /// claiming or toggling a seat never grants the vehicle envelope immediately (ac2-02).
    pub fn movement_mode_for_seat(
        &mut self,
        player_id: PlayerId,
        seat_vehicle: Option<NetEntityId>,
        now: Instant,
    ) -> MovementMode {
        fn mode_for(seat: Option<NetEntityId>) -> MovementMode {
            if seat.is_some() {
                MovementMode::GroundVehicle
            } else {
                MovementMode::OnFoot
            }
        }
        let in_grace = |changed_at: Option<Instant>| {
            changed_at.is_some_and(|at| now.saturating_duration_since(at) < SEAT_ENVELOPE_GRACE)
        };
        let track = self.players.entry(player_id).or_default();
        if track.seat_vehicle != seat_vehicle {
            track.mode_before_seat_change = if in_grace(track.seat_changed_at) {
                track.mode_before_seat_change
            } else {
                mode_for(track.seat_vehicle)
            };
            track.seat_vehicle = seat_vehicle;
            track.seat_changed_at = Some(now);
        }
        if in_grace(track.seat_changed_at) {
            track.mode_before_seat_change
        } else {
            mode_for(seat_vehicle)
        }
    }

    /// Validates a player's movement sample against the mode's speed & acceleration envelope,
    /// taking RTT latency and teleport/ragdoll grace windows into account.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_movement(
        &mut self,
        player_id: PlayerId,
        pos: [f32; 3],
        mode: MovementMode,
        rtt_ms: u32,
        is_ragdoll: bool,
        now: Instant,
    ) -> Result<(), AntiCheatFinding> {
        if !pos.iter().all(|c| c.is_finite()) {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: "non-finite position coordinates".to_owned(),
                snapback_pos: self.players.get(&player_id).and_then(|t| t.last_pos),
            });
        }

        let track = self.players.entry(player_id).or_default();
        if is_ragdoll {
            track.ragdoll_grace_until = Some(now + DEFAULT_RAGDOLL_GRACE);
        }

        let (Some(prev_pos), Some(prev_at)) = (track.last_pos, track.last_sample_at) else {
            track.last_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(now);
            return Ok(());
        };

        // Pending snapback: re-anchor ONLY once the client is back near `snap_pos` (blocks a
        // free teleport during the window). Other packets in the window are refused quietly;
        // a window that ends with the client still elsewhere counts as ignored, and
        // SNAPBACKS_IGNORED_KICK of those in a row turn the finding into a kick.
        if let Some((snap_pos, until)) = track.snapback_anchor {
            let sdx = pos[0] - snap_pos[0];
            let sdy = pos[1] - snap_pos[1];
            let sdz = pos[2] - snap_pos[2];
            let dist_to_snap = (sdx * sdx + sdy * sdy + sdz * sdz).sqrt();
            // Back at the snap position, and nearer to it than to the refused one: a client that
            // ignores the snapback and keeps moving on from the refused spot is not "back".
            let dist_to_rejected = track.last_rejected_pos.map_or(f32::INFINITY, |r| {
                ((pos[0] - r[0]).powi(2) + (pos[1] - r[1]).powi(2) + (pos[2] - r[2]).powi(2)).sqrt()
            });
            if dist_to_snap <= SNAPBACK_ACCEPT_RADIUS_M && dist_to_snap < dist_to_rejected {
                track.snapback_anchor = None;
                track.snapback_noncompliant = false;
                track.snapbacks_ignored = 0;
                track.last_pos = Some(pos);
                track.last_vel_mps = 0.0;
                track.last_sample_at = Some(now);
                // No fresh burst budget after a snapback: it refills only while moving honestly.
                track.burst_budget_m = Some(0.0);
                track.catchup = None;
                return Ok(());
            }
            if now < until {
                track.snapback_noncompliant = true;
                return Err(AntiCheatFinding {
                    player_id,
                    rule: AntiCheatRule::Teleport,
                    action: AntiCheatAction::Drop,
                    detail: format!(
                        "waiting for snapback (dist_to_snap={dist_to_snap:.1}m > {SNAPBACK_ACCEPT_RADIUS_M:.1}m)"
                    ),
                    snapback_pos: Some(snap_pos),
                });
            }
            track.snapback_anchor = None;
            if std::mem::take(&mut track.snapback_noncompliant) {
                track.snapbacks_ignored = track.snapbacks_ignored.saturating_add(1);
                if track.snapbacks_ignored >= SNAPBACKS_IGNORED_KICK {
                    let ignored = track.snapbacks_ignored;
                    return Err(AntiCheatFinding {
                        player_id,
                        rule: AntiCheatRule::Teleport,
                        action: AntiCheatAction::Kick,
                        detail: format!(
                            "ignored {ignored} snapbacks in a row (still {dist_to_snap:.1}m from the snap position)"
                        ),
                        snapback_pos: Some(snap_pos),
                    });
                }
            }
            // Judge this packet from the snap position: still far away issues a new snapback.
            track.last_pos = Some(snap_pos);
            track.last_rejected_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(now);
            track.burst_budget_m = Some(0.0);
            track.catchup = None;
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: format!(
                    "ignored snapback anchor (dist_to_snap={dist_to_snap:.1}m > {SNAPBACK_ACCEPT_RADIUS_M:.1}m)"
                ),
                snapback_pos: Some(snap_pos),
            });
        }

        // Inside server-teleport or ragdoll grace window: accept seamlessly and update anchor.
        let in_tp_grace = track.teleport_grace_until.is_some_and(|until| now < until);
        let in_ragdoll_grace = track.ragdoll_grace_until.is_some_and(|until| now < until);
        if in_tp_grace || in_ragdoll_grace {
            track.last_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(now);
            track.catchup = None;
            return Ok(());
        }

        // Packets closer together than MIN_DT_S are checked against the floored allowance but do
        // not advance the anchor, so a burst of fast packets cannot each claim a full 16 ms step.
        const MIN_DT_S: f32 = 0.016;
        let raw_dt_s = now.saturating_duration_since(prev_at).as_secs_f32();
        let dt_s = raw_dt_s.max(MIN_DT_S);
        let dx = pos[0] - prev_pos[0];
        let dy = pos[1] - prev_pos[1];
        let dz = pos[2] - prev_pos[2];
        // Falling is never speed: descending up to MAX_FALL_SPEED_MPS is free, and a player
        // sinking fast (skydive, jump off a roof) gets the parachute envelope sideways.
        let fall_free_m = MAX_FALL_SPEED_MPS * dt_s;
        let dz_judged = if dz < 0.0 {
            (-dz - fall_free_m).max(0.0)
        } else {
            dz
        };
        let dist_m = (dx * dx + dy * dy + dz_judged * dz_judged).sqrt();
        let mode = if mode == MovementMode::OnFoot && -dz / dt_s > AIRBORNE_SINK_MPS {
            MovementMode::Parachute
        } else {
            mode
        };
        let env = mode.envelope();

        // Leaky-bucket distance burst budget: absorbs genuine RTT jitter / lag spikes while
        // preventing sustained per-tick micro-step speed bypasses.
        let rtt_sec = (rtt_ms.min(1_000) as f32) / 1000.0;
        let max_burst_m = env.base_jitter_m + env.max_speed_mps * (rtt_sec * 0.5);
        let mut budget_m = track.burst_budget_m.unwrap_or(max_burst_m).min(max_burst_m);
        let nominal_step_m = env.max_speed_mps * dt_s;
        let excess_m = (dist_m - nominal_step_m).max(0.0);
        if excess_m == 0.0 {
            budget_m = (budget_m + env.base_jitter_m * 0.5 * dt_s).min(max_burst_m);
        }
        let catchup_m = track
            .catchup
            .filter(|&(_, until)| now < until)
            .map_or(0.0, |(credit, _)| credit);
        let max_step_m = nominal_step_m + budget_m + catchup_m;

        // Blatant single-step teleport check (> 4x full envelope and > 60 m).
        let finding = if dist_m > ((nominal_step_m + max_burst_m) * 4.0).max(60.0) {
            Some(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: format!(
                    "teleport jump {:.1}m in {:.3}s (max_step={:.1}m, mode={mode:?})",
                    dist_m, dt_s, max_step_m
                ),
                snapback_pos: Some(prev_pos),
            })
        } else if dist_m > max_step_m {
            // Sustained speed / burst-exhausted envelope check.
            let eff_speed = dist_m / dt_s;
            Some(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::MovementSpeed,
                action: self.policy.action_for(AntiCheatRule::MovementSpeed),
                detail: format!(
                    "speed {:.1}m/s exceeds envelope {:.1}m/s (dist={:.1}m, dt={:.3}s, budget={:.1}m, mode={mode:?})",
                    eff_speed, env.max_speed_mps, dist_m, dt_s, budget_m
                ),
                snapback_pos: Some(prev_pos),
            })
        } else {
            // Acceleration envelope check (after subtracting max burst jitter allowance).
            let effective_dist = (dist_m - max_burst_m - catchup_m).max(0.0);
            let speed_mps = effective_dist / dt_s;
            let accel_mps2 = (speed_mps - track.last_vel_mps).abs() / dt_s;
            (effective_dist > 0.0 && accel_mps2 > env.max_accel_mps2 * 2.5).then(|| {
                AntiCheatFinding {
                    player_id,
                    rule: AntiCheatRule::MovementAcceleration,
                    action: self.policy.action_for(AntiCheatRule::MovementAcceleration),
                    detail: format!(
                        "acceleration {:.1}m/s^2 exceeds limit {:.1}m/s^2 (mode={mode:?})",
                        accel_mps2,
                        env.max_accel_mps2 * 2.5
                    ),
                    snapback_pos: Some(prev_pos),
                }
            })
        };

        if let Some(finding) = finding {
            track.last_rejected_pos = Some(pos);
            track.catchup = None;
            // Log/Warn let the state through, so re-anchor on it: one jump yields one finding
            // instead of flagging every following packet until dt*speed catches up.
            if matches!(finding.action, AntiCheatAction::Log | AntiCheatAction::Warn) {
                track.last_pos = Some(pos);
                track.last_vel_mps = 0.0;
                track.last_sample_at = Some(now);
                track.burst_budget_m = None;
            }
            return Err(finding);
        }

        if raw_dt_s < MIN_DT_S {
            return Ok(());
        }

        // Distance beyond the normal allowance is paid from the catch-up credit first.
        let from_catchup = (dist_m - nominal_step_m - budget_m).clamp(0.0, catchup_m);
        track.catchup = if raw_dt_s >= CATCHUP_GAP.as_secs_f32() {
            // This sample ends a silence: what the silence allowed and it did not use is left
            // for the rest of a burst that may still be on its way.
            let unused_m = (nominal_step_m + budget_m - dist_m).max(0.0);
            Some((unused_m, now + CATCHUP_WINDOW))
        } else {
            track
                .catchup
                .filter(|&(_, until)| now < until)
                .map(|(credit, until)| (credit - from_catchup, until))
                .filter(|&(credit, _)| credit > 0.0)
        };
        track.burst_budget_m = Some((budget_m - (excess_m - from_catchup).max(0.0)).max(0.0));
        track.last_pos = Some(pos);
        track.last_vel_mps = (dist_m / dt_s).min(env.max_speed_mps);
        track.last_sample_at = Some(now);
        Ok(())
    }

    /// Validates a weapon shot's fire-rate and range against the authoritative weapon bounds.
    pub fn validate_weapon_shot(
        &mut self,
        player_id: PlayerId,
        min_fire_interval_ms: u32,
        max_range_m: f32,
        reported_distance_m: f32,
        now: Instant,
    ) -> Result<(), AntiCheatFinding> {
        if !reported_distance_m.is_finite()
            || reported_distance_m < 0.0
            || reported_distance_m > max_range_m
        {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::WeaponRange,
                action: self.policy.action_for(AntiCheatRule::WeaponRange),
                detail: format!(
                    "shot distance {:.1}m exceeds weapon max range {:.1}m",
                    reported_distance_m, max_range_m
                ),
                snapback_pos: None,
            });
        }

        let track = self.players.entry(player_id).or_default();
        // Allow 15% network jitter margin on fire interval.
        let min_interval = Duration::from_millis(((min_fire_interval_ms as f32) * 0.85) as u64);
        if let Some(prev) = track.last_shot_at {
            let elapsed = now.saturating_duration_since(prev);
            if elapsed < min_interval {
                track.rapid_fire_streak = track.rapid_fire_streak.saturating_add(1);
                if track.rapid_fire_streak >= 3 {
                    return Err(AntiCheatFinding {
                        player_id,
                        rule: AntiCheatRule::FireRate,
                        action: self.policy.action_for(AntiCheatRule::FireRate),
                        detail: format!(
                            "rapid fire: interval {}ms < min {}ms (streak={})",
                            elapsed.as_millis(),
                            min_interval.as_millis(),
                            track.rapid_fire_streak
                        ),
                        snapback_pos: None,
                    });
                }
            } else {
                track.rapid_fire_streak = 0;
            }
        }
        track.last_shot_at = Some(now);
        Ok(())
    }

    /// Records server-authoritative damage applied to `player_id` for godmode discrepancy scoring.
    pub fn record_expected_damage(&mut self, player_id: PlayerId, damage: u16) {
        let track = self.players.entry(player_id).or_default();
        track.expected_damage_unaccounted = track
            .expected_damage_unaccounted
            .saturating_add(u32::from(damage));
    }

    /// Records a server-authorized heal, revive, or health reset so subsequent legitimate
    /// damage is measured cleanly from `new_health`.
    pub fn record_authorized_heal(&mut self, player_id: PlayerId, new_health: u16) {
        let track = self.players.entry(player_id).or_default();
        track.min_observed_health_since_heal = Some(new_health);
        track.last_observed_health = Some(new_health);
        track.expected_damage_unaccounted = 0;
    }

    /// Reports the client's observed health and checks for godmode damage-vs-health discrepancy.
    ///
    /// Tracks `min_observed_health_since_heal` so a cheater oscillating reported HP
    /// (`200 -> 100 -> 200 -> 100`) without a server-authorized heal cannot drain
    /// `expected_damage_unaccounted`.
    pub fn report_observed_health(
        &mut self,
        player_id: PlayerId,
        observed_health: u16,
    ) -> Result<(), AntiCheatFinding> {
        let track = self.players.entry(player_id).or_default();
        if let Some(min_hp) = track.min_observed_health_since_heal {
            if observed_health < min_hp {
                let real_drop = u32::from(min_hp - observed_health);
                track.expected_damage_unaccounted =
                    track.expected_damage_unaccounted.saturating_sub(real_drop);
                track.min_observed_health_since_heal = Some(observed_health);
            }
        } else {
            track.min_observed_health_since_heal = Some(observed_health);
        }
        track.last_observed_health = Some(observed_health);

        if track.expected_damage_unaccounted >= self.policy.godmode_damage_threshold
            && observed_health > 0
        {
            let unaccounted = track.expected_damage_unaccounted;
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Godmode,
                action: self.policy.action_for(AntiCheatRule::Godmode),
                detail: format!(
                    "godmode discrepancy: {} expected damage unaccounted while health={}",
                    unaccounted, observed_health
                ),
                snapback_pos: None,
            });
        }
        Ok(())
    }

    /// Sliding-window entity-spawn spam detector.
    pub fn check_entity_spawn(
        &mut self,
        player_id: PlayerId,
        now: Instant,
    ) -> Result<(), AntiCheatFinding> {
        let track = self.players.entry(player_id).or_default();
        let window = self.policy.entity_spam_window;
        while let Some(&front) = track.entity_spawns.front() {
            if now.saturating_duration_since(front) > window {
                track.entity_spawns.pop_front();
            } else {
                break;
            }
        }
        if track.entity_spawns.len() >= self.policy.max_entity_spawns_per_window {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::EntitySpam,
                action: self.policy.action_for(AntiCheatRule::EntitySpam),
                detail: format!(
                    "entity spawn spam: {} spawns within {}s (cap={})",
                    track.entity_spawns.len(),
                    window.as_secs(),
                    self.policy.max_entity_spawns_per_window
                ),
                snapback_pos: None,
            });
        }
        track.entity_spawns.push_back(now);
        Ok(())
    }
}

/// Stored ban entry holding ONLY non-reversible BLAKE3 keyed digests (never raw tokens).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SaltedBanRecord {
    pub ban_id: String,
    pub reason: String,
    pub token_hashes: Vec<[u8; 32]>,
}

/// BLAKE3 keyed/salted non-reversible token-set ban matcher.
#[derive(Clone, Debug)]
pub struct SaltedBanMatcher {
    salt: [u8; 32],
    records: Vec<SaltedBanRecord>,
}

impl SaltedBanMatcher {
    pub fn new(salt: [u8; 32]) -> Self {
        Self {
            salt,
            records: Vec::new(),
        }
    }

    /// Computes a non-reversible salted BLAKE3 digest for a raw hardware/identity token.
    pub fn hash_token(&self, raw_token: &str) -> [u8; 32] {
        let normalized = raw_token.trim().to_ascii_lowercase();
        *blake3::keyed_hash(&self.salt, normalized.as_bytes()).as_bytes()
    }

    /// Inserts a ban record by hashing all raw tokens with this matcher's secret salt.
    /// Raw tokens are discarded immediately and never stored in memory.
    pub fn add_ban_tokens(
        &mut self,
        ban_id: impl Into<String>,
        reason: impl Into<String>,
        raw_tokens: &[&str],
    ) -> usize {
        let mut token_hashes: Vec<[u8; 32]> = raw_tokens
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| self.hash_token(t))
            .collect();
        token_hashes.sort_unstable();
        token_hashes.dedup();
        let count = token_hashes.len();
        if count > 0 {
            self.records.push(SaltedBanRecord {
                ban_id: ban_id.into(),
                reason: reason.into(),
                token_hashes,
            });
        }
        count
    }

    pub(crate) fn remove_by_id(&mut self, id: &str) {
        self.records
            .retain(|record| !record.ban_id.eq_ignore_ascii_case(id));
    }

    /// Removes every record holding `raw_token` among its tokens (a record can outlive its plain
    /// ban entry: evicted at the ban cap, or replaced by a later ban of the same player).
    /// Returns whether any record was removed.
    pub(crate) fn remove_by_token(&mut self, raw_token: &str) -> bool {
        if raw_token.trim().is_empty() {
            return false;
        }
        let hash = self.hash_token(raw_token);
        let before = self.records.len();
        self.records
            .retain(|record| !record.token_hashes.iter().any(|t| ct_eq_32(t, &hash)));
        self.records.len() != before
    }

    /// Checks whether any incoming raw token matches a banned salted token set.
    /// Uses constant-time 32-byte comparison so timing never leaks stored digests.
    pub fn match_tokens(&self, candidate_tokens: &[&str]) -> Option<&SaltedBanRecord> {
        let candidate_hashes: Vec<[u8; 32]> = candidate_tokens
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| self.hash_token(t))
            .collect();
        if candidate_hashes.is_empty() {
            return None;
        }
        for record in &self.records {
            for stored in &record.token_hashes {
                for cand in &candidate_hashes {
                    if ct_eq_32(stored, cand) {
                        return Some(record);
                    }
                }
            }
        }
        None
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 3-minute disconnect slot hold table so crashed/reconnecting players skip the join queue.
#[derive(Clone, Debug)]
pub struct QueueGraceTable {
    grace_duration: Duration,
    holds: HashMap<String, Instant>,
}

impl Default for QueueGraceTable {
    fn default() -> Self {
        Self::new(DEFAULT_QUEUE_GRACE_DURATION)
    }
}

impl QueueGraceTable {
    pub fn new(grace_duration: Duration) -> Self {
        Self {
            grace_duration,
            holds: HashMap::new(),
        }
    }

    #[inline]
    pub fn grace_duration(&self) -> Duration {
        self.grace_duration
    }

    /// Records a disconnect for `identity_id`, holding their slot until `now + grace_duration`.
    pub fn record_disconnect(&mut self, identity_id: impl Into<String>, now: Instant) {
        let id = identity_id.into();
        if id.trim().is_empty() {
            return;
        }
        self.holds.insert(id, now + self.grace_duration);
    }

    /// Returns `true` if `identity_id` currently has an unexpired crash-grace slot hold.
    pub fn has_active_grace(&self, identity_id: &str, now: Instant) -> bool {
        self.holds
            .get(identity_id)
            .is_some_and(|&expires_at| now < expires_at)
    }

    /// Consumes and returns `true` if `identity_id` reconnects before their 3-minute grace expires.
    pub fn consume_grace(&mut self, identity_id: &str, now: Instant) -> bool {
        match self.holds.remove(identity_id) {
            Some(expires_at) => now < expires_at,
            None => false,
        }
    }

    /// Evicts expired holds and returns the number of entries removed.
    pub fn prune_expired(&mut self, now: Instant) -> usize {
        let before = self.holds.len();
        self.holds.retain(|_, &mut expires_at| now < expires_at);
        before - self.holds.len()
    }

    /// Counts currently active (unexpired) slot holds.
    pub fn active_count(&self, now: Instant) -> usize {
        self.holds.values().filter(|&&exp| now < exp).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sprints 20 Hz at ~9 m/s from `x0` for `n` steps starting at `t`; returns the end x.
    fn sprint(ac: &mut AntiCheatEngine, pid: PlayerId, x0: f32, n: u64, t: Instant) -> f32 {
        let mut x = x0;
        for i in 1..=n {
            x += 0.45;
            ac.validate_movement(
                pid,
                [x, 0.0, 10.0],
                MovementMode::OnFoot,
                40,
                false,
                t + Duration::from_millis(i * 50),
            )
            .expect("honest sprint step");
        }
        x
    }

    #[test]
    fn lag_spike_burst_split_across_server_ticks_is_not_flagged() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(1);
        let t0 = Instant::now();
        let x = sprint(&mut ac, pid, 0.0, 20, t0);
        // 2.5 s hitch, then the 50 queued states arrive: 10 in one server tick, the other 40
        // a tick (20 ms) later, all at the same receive time within each tick.
        let tick_a = t0 + Duration::from_millis(1_000 + 2_500);
        let tick_b = tick_a + Duration::from_millis(20);
        for k in 1..=50u32 {
            let at = if k <= 10 { tick_a } else { tick_b };
            let px = x + k as f32 * 0.45;
            ac.validate_movement(pid, [px, 0.0, 10.0], MovementMode::OnFoot, 40, false, at)
                .unwrap_or_else(|f| panic!("burst state {k} flagged: {}", f.detail));
        }
        // And sprinting on afterwards stays clean.
        sprint(&mut ac, pid, x + 50.0 * 0.45, 20, tick_b);
    }

    #[test]
    fn catchup_credit_never_adds_distance_and_expires() {
        let pid = PlayerId(1);
        let t0 = Instant::now();

        // A single packet after the 2.5 s silence spends the whole allowance: a jump right
        // after it has no credit left and is flagged as before.
        let mut ac = AntiCheatEngine::default();
        let x = sprint(&mut ac, pid, 0.0, 20, t0);
        let t_back = t0 + Duration::from_millis(1_000 + 2_500);
        let full = 16.0 * 2.5 + 12.0 - 0.5;
        ac.validate_movement(
            pid,
            [x + full, 0.0, 10.0],
            MovementMode::OnFoot,
            40,
            false,
            t_back,
        )
        .expect("one packet may cover the silence");
        ac.validate_movement(
            pid,
            [x + full + 20.0, 0.0, 10.0],
            MovementMode::OnFoot,
            40,
            false,
            t_back + Duration::from_millis(20),
        )
        .expect_err("no credit is left after a packet used the silence");

        // Credit left by a small step expires after CATCHUP_WINDOW.
        let mut ac = AntiCheatEngine::default();
        let x = sprint(&mut ac, pid, 0.0, 20, t0);
        ac.validate_movement(
            pid,
            [x + 0.45, 0.0, 10.0],
            MovementMode::OnFoot,
            40,
            false,
            t_back,
        )
        .expect("first state after the silence");
        let late = t_back + CATCHUP_WINDOW + Duration::from_millis(100);
        let finding = ac
            .validate_movement(
                pid,
                [x + 0.45 + 40.0, 0.0, 10.0],
                MovementMode::OnFoot,
                40,
                false,
                late,
            )
            .expect_err("expired credit buys nothing");
        assert_eq!(finding.rule, AntiCheatRule::MovementSpeed);

        // The credit is spent once: two jumps that together exceed it are caught.
        let mut ac = AntiCheatEngine::default();
        let x = sprint(&mut ac, pid, 0.0, 20, t0);
        ac.validate_movement(
            pid,
            [x + 0.45, 0.0, 10.0],
            MovementMode::OnFoot,
            40,
            false,
            t_back,
        )
        .expect("first state after the silence");
        let t1 = t_back + Duration::from_millis(20);
        ac.validate_movement(
            pid,
            [x + 40.0, 0.0, 10.0],
            MovementMode::OnFoot,
            40,
            false,
            t1,
        )
        .expect("rest of the burst within the credit");
        ac.validate_movement(
            pid,
            [x + 40.0 + 30.0, 0.0, 10.0],
            MovementMode::OnFoot,
            40,
            false,
            t1 + Duration::from_millis(20),
        )
        .expect_err("a second jump past the spent credit is flagged");
    }

    #[test]
    fn movement_zero_false_positives_on_normal_gameplay_and_server_teleports() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(1);
        let t0 = Instant::now();

        // Normal sprinting on foot (8 m/s) across 20 ticks.
        for i in 0..20u64 {
            let t = t0 + Duration::from_millis(i * 100);
            let x = (i as f32) * 0.8;
            assert!(
                ac.validate_movement(pid, [x, 0.0, 10.0], MovementMode::OnFoot, 60, false, t)
                    .is_ok()
            );
        }

        // Server-initiated teleport 5,000 m across the map -> 0 false positives!
        let t_tp = t0 + Duration::from_millis(2_100);
        ac.grant_teleport_grace(pid, [5_000.0, -2_000.0, 50.0], t_tp, DEFAULT_TELEPORT_GRACE);
        assert!(
            ac.validate_movement(
                pid,
                [5_000.0, -2_000.0, 50.0],
                MovementMode::OnFoot,
                80,
                false,
                t_tp + Duration::from_millis(100),
            )
            .is_ok()
        );

        // After teleport grace expires, a blatant client-side 1,000 m jump MUST be caught!
        let t_cheat = t_tp + DEFAULT_TELEPORT_GRACE + Duration::from_millis(200);
        let finding = ac
            .validate_movement(
                pid,
                [6_000.0, -2_000.0, 50.0],
                MovementMode::OnFoot,
                40,
                false,
                t_cheat,
            )
            .expect_err("blatant teleport must be flagged");
        assert_eq!(finding.rule, AntiCheatRule::Teleport);
        assert_eq!(finding.action, AntiCheatAction::Snapback);
        assert_eq!(finding.snapback_pos, Some([5_000.0, -2_000.0, 50.0]));
    }

    #[test]
    fn warn_mode_teleport_reanchors_so_one_jump_yields_one_finding() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy {
            movement_speed: AntiCheatAction::Warn,
            teleport: AntiCheatAction::Warn,
            ..AntiCheatPolicy::default()
        });
        let pid = PlayerId(7);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        ac.validate_movement(pid, [0.0; 3], MovementMode::OnFoot, 50, false, t0)
            .unwrap();
        ac.validate_movement(
            pid,
            [1_000.0, 0.0, 0.0],
            MovementMode::OnFoot,
            50,
            false,
            ms(50),
        )
        .expect_err("jump flagged");
        for i in 1..=20u64 {
            let x = 1_000.0 + i as f32 * 0.4;
            assert!(
                ac.validate_movement(
                    pid,
                    [x, 0.0, 0.0],
                    MovementMode::OnFoot,
                    50,
                    false,
                    ms(50 + i * 50)
                )
                .is_ok(),
                "packet {i} after a Warn-mode jump must not be re-flagged"
            );
        }
    }

    #[test]
    fn sub_floor_packet_burst_cannot_stack_16ms_allowances() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(8);
        let t0 = Instant::now();
        ac.validate_movement(pid, [0.0; 3], MovementMode::OnFoot, 50, false, t0)
            .unwrap();
        // ~180 pps, 0.22 m each (just under 14 m/s * 16 ms) => ~40 m/s sustained.
        let flagged = (1..=180u64).any(|i| {
            let t = t0 + Duration::from_micros(i * 5_555);
            ac.validate_movement(
                pid,
                [i as f32 * 0.22, 0.0, 0.0],
                MovementMode::OnFoot,
                50,
                false,
                t,
            )
            .is_err()
        });
        assert!(
            flagged,
            "3x on-foot speed via packet flooding must be flagged"
        );
    }

    /// ac2-02: a new or toggled seat does not grant the vehicle envelope at once, a held seat
    /// does, and leaving a vehicle keeps the vehicle envelope for the grace window only.
    #[test]
    fn audit_vehicle_envelope_needs_held_seat() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(7);
        let car = NetEntityId(42);
        let t0 = Instant::now();

        assert_eq!(
            ac.movement_mode_for_seat(pid, None, t0),
            MovementMode::OnFoot
        );
        assert_eq!(
            ac.movement_mode_for_seat(pid, Some(car), t0 + Duration::from_millis(10)),
            MovementMode::OnFoot,
            "a freshly claimed seat must not grant the vehicle envelope"
        );
        for i in 1..40u64 {
            let seat = (i % 2 == 0).then_some(car);
            assert_eq!(
                ac.movement_mode_for_seat(pid, seat, t0 + Duration::from_millis(10 + i * 100)),
                MovementMode::OnFoot,
                "seat toggle {i} must never reach the vehicle envelope"
            );
        }

        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(
            ac.movement_mode_for_seat(pid, Some(car), t1),
            MovementMode::OnFoot
        );
        let t2 = t1 + SEAT_ENVELOPE_GRACE + Duration::from_millis(1);
        assert_eq!(
            ac.movement_mode_for_seat(pid, Some(car), t2),
            MovementMode::GroundVehicle,
            "a seat held for the grace window grants the vehicle envelope"
        );

        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(
            ac.movement_mode_for_seat(pid, None, t3),
            MovementMode::GroundVehicle,
            "leaving a vehicle keeps the vehicle envelope during the grace window"
        );
        assert_eq!(
            ac.movement_mode_for_seat(
                pid,
                None,
                t3 + SEAT_ENVELOPE_GRACE + Duration::from_millis(1)
            ),
            MovementMode::OnFoot
        );
    }

    #[test]
    fn honest_60hz_with_bunched_arrivals_is_not_flagged() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(9);
        let t0 = Instant::now();
        // Sprinting at 9 m/s, 60 Hz sends; every 3rd packet arrives 15 ms late, bunching with the next.
        for i in 0..600u64 {
            let sent_us = i * 16_667;
            let arrive_us = if i % 3 == 1 {
                sent_us + 15_000
            } else {
                sent_us
            };
            let x = sent_us as f32 / 1e6 * 9.0;
            assert!(
                ac.validate_movement(
                    pid,
                    [x, 0.0, 0.0],
                    MovementMode::OnFoot,
                    80,
                    false,
                    t0 + Duration::from_micros(arrive_us)
                )
                .is_ok(),
                "honest packet {i} flagged"
            );
        }
    }

    #[test]
    fn combat_rapid_fire_range_godmode_and_entity_spam_detection() {
        let policy = AntiCheatPolicy {
            fire_rate: AntiCheatAction::Kick,
            godmode: AntiCheatAction::Ban,
            max_entity_spawns_per_window: 3,
            ..Default::default()
        };
        let mut ac = AntiCheatEngine::new(policy);
        let pid = PlayerId(7);
        let t0 = Instant::now();

        // Out-of-range shot caught immediately.
        let range_err = ac
            .validate_weapon_shot(pid, 150, 120.0, 250.0, t0)
            .expect_err("out of range");
        assert_eq!(range_err.rule, AntiCheatRule::WeaponRange);

        // Rapid fire (20ms between shots when min is 150ms) caught on 3rd consecutive violation.
        assert!(ac.validate_weapon_shot(pid, 150, 120.0, 30.0, t0).is_ok());
        assert!(
            ac.validate_weapon_shot(pid, 150, 120.0, 30.0, t0 + Duration::from_millis(20))
                .is_ok()
        );
        assert!(
            ac.validate_weapon_shot(pid, 150, 120.0, 30.0, t0 + Duration::from_millis(40))
                .is_ok()
        );
        let rf_err = ac
            .validate_weapon_shot(pid, 150, 120.0, 30.0, t0 + Duration::from_millis(60))
            .expect_err("rapid fire must trigger");
        assert_eq!(rf_err.rule, AntiCheatRule::FireRate);
        assert_eq!(rf_err.action, AntiCheatAction::Kick);

        // Godmode: normal player who loses HP as expected -> 0 false positives.
        let legit = PlayerId(8);
        assert!(ac.report_observed_health(legit, 200).is_ok());
        ac.record_expected_damage(legit, 80);
        assert!(ac.report_observed_health(legit, 120).is_ok());

        // Cheater takes 200 expected damage but health stays locked at 200 -> flagged!
        let cheater = PlayerId(9);
        assert!(ac.report_observed_health(cheater, 200).is_ok());
        ac.record_expected_damage(cheater, 100);
        assert!(ac.report_observed_health(cheater, 200).is_ok());
        ac.record_expected_damage(cheater, 100);
        let gm_err = ac
            .report_observed_health(cheater, 200)
            .expect_err("godmode must trigger");
        assert_eq!(gm_err.rule, AntiCheatRule::Godmode);
        assert_eq!(gm_err.action, AntiCheatAction::Ban);

        // Entity spam: 3 spawns allowed, 4th within window rejected.
        for i in 0..3u64 {
            assert!(
                ac.check_entity_spawn(pid, t0 + Duration::from_millis(i * 100))
                    .is_ok()
            );
        }
        let spam_err = ac
            .check_entity_spawn(pid, t0 + Duration::from_millis(350))
            .expect_err("entity spam must trigger");
        assert_eq!(spam_err.rule, AntiCheatRule::EntitySpam);
    }

    #[test]
    fn salted_ban_matcher_non_reversible_and_salt_isolated() {
        let salt_a = [0x42u8; 32];
        let salt_b = [0x99u8; 32];
        let mut matcher_a = SaltedBanMatcher::new(salt_a);
        let matcher_b = SaltedBanMatcher::new(salt_b);

        let added = matcher_a.add_ban_tokens(
            "ban-001",
            "cheating",
            &["hwid:ABC-123", "cta:deadbeef01", "mac:00:11:22:33"],
        );
        assert_eq!(added, 3);
        assert_eq!(matcher_a.len(), 1);

        // Case-insensitive match on any single token in the set.
        let hit = matcher_a
            .match_tokens(&["hwid:abc-123", "cta:unrelated"])
            .expect("must match banned token");
        assert_eq!(hit.ban_id, "ban-001");
        assert_eq!(hit.reason, "cheating");

        // Clean user does not match.
        assert!(matcher_a.match_tokens(&["hwid:clean-999"]).is_none());

        // Different salt produces distinct non-reversible digest.
        assert_ne!(
            matcher_a.hash_token("hwid:abc-123"),
            matcher_b.hash_token("hwid:abc-123")
        );
    }

    #[test]
    fn queue_grace_table_holds_slot_for_3_minutes_and_expires() {
        let mut table = QueueGraceTable::default();
        assert_eq!(table.grace_duration(), Duration::from_secs(180));
        let t0 = Instant::now();

        table.record_disconnect("cta:player1", t0);
        assert!(table.has_active_grace("cta:player1", t0 + Duration::from_secs(60)));
        assert_eq!(table.active_count(t0 + Duration::from_secs(60)), 1);

        // Reconnect at 179 s -> honored and consumed!
        assert!(table.consume_grace("cta:player1", t0 + Duration::from_secs(179)));
        assert!(!table.consume_grace("cta:player1", t0 + Duration::from_secs(179)));

        // Record another disconnect and verify expiry at 180 s.
        table.record_disconnect("cta:player2", t0);
        assert!(!table.has_active_grace("cta:player2", t0 + Duration::from_secs(180)));
        assert!(!table.consume_grace("cta:player2", t0 + Duration::from_secs(181)));

        // Prune expired entries cleanly.
        table.record_disconnect("cta:player3", t0);
        assert_eq!(table.prune_expired(t0 + Duration::from_secs(181)), 1);
        assert_eq!(table.active_count(t0 + Duration::from_secs(181)), 0);
    }

    #[test]
    fn leaky_bucket_blocks_180mps_microstep_bypass_with_zero_false_positives_on_lag_spike() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy {
            movement_speed: AntiCheatAction::Snapback,
            ..Default::default()
        });
        let legit = PlayerId(21);
        let cheater = PlayerId(22);
        let t0 = Instant::now();

        // Legitimate player sprints at 10 m/s with a single 200 ms lag spike (3 m jump) -> 0 FP!
        assert!(
            ac.validate_movement(legit, [0.0, 0.0, 0.0], MovementMode::OnFoot, 60, false, t0)
                .is_ok()
        );
        let mut x = 0.0f32;
        for tick in 1..=60u64 {
            let step = if tick == 20 { 3.0 } else { 0.33 };
            x += step;
            let t = t0 + Duration::from_millis(tick * 33);
            assert!(
                ac.validate_movement(legit, [x, 0.0, 0.0], MovementMode::OnFoot, 60, false, t)
                    .is_ok(),
                "legitimate player with single lag spike must not trigger FP at tick {tick}"
            );
        }

        // Cheater micro-stepping 6.0 m per 33 ms tick (180 m/s on foot) -> caught within 3 ticks!
        assert!(
            ac.validate_movement(cheater, [0.0, 0.0, 0.0], MovementMode::OnFoot, 0, false, t0)
                .is_ok()
        );
        let mut caught = false;
        for tick in 1..=5u64 {
            let t = t0 + Duration::from_millis(tick * 33);
            if let Err(finding) = ac.validate_movement(
                cheater,
                [(tick as f32) * 6.0, 0.0, 0.0],
                MovementMode::OnFoot,
                0,
                false,
                t,
            ) {
                assert_eq!(finding.rule, AntiCheatRule::MovementSpeed);
                caught = true;
                break;
            }
        }
        assert!(
            caught,
            "180 m/s micro-step bypass must be caught by leaky-bucket budget"
        );
    }

    #[test]
    fn snapback_anchor_blocks_free_teleport_during_grace_window() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy {
            teleport: AntiCheatAction::Snapback,
            ..Default::default()
        });
        let pid = PlayerId(23);
        let t0 = Instant::now();

        assert!(
            ac.validate_movement(pid, [10.0, 10.0, 0.0], MovementMode::OnFoot, 20, false, t0)
                .is_ok()
        );
        // Trigger snapback at [10, 10, 0]
        ac.record_snapback(
            pid,
            [10.0, 10.0, 0.0],
            t0 + Duration::from_millis(33),
            DEFAULT_TELEPORT_GRACE,
        );

        // During the 1.5s snapback window, sending a distant position [999, 999, 0] MUST be rejected
        // and MUST NOT re-anchor last_pos!
        let err = ac
            .validate_movement(
                pid,
                [999.0, 999.0, 0.0],
                MovementMode::OnFoot,
                20,
                false,
                t0 + Duration::from_millis(200),
            )
            .expect_err("distant pos during snapback grace must be rejected");
        assert_eq!(err.rule, AntiCheatRule::Teleport);
        assert_eq!(err.snapback_pos, Some([10.0, 10.0, 0.0]));

        // Once the client actually complies and snaps back within SNAPBACK_ACCEPT_RADIUS_M -> Ok!
        assert!(
            ac.validate_movement(
                pid,
                [10.5, 10.0, 0.0],
                MovementMode::OnFoot,
                20,
                false,
                t0 + Duration::from_millis(300),
            )
            .is_ok()
        );
    }

    #[test]
    fn godmode_blocks_health_oscillation_drain_while_honoring_authorized_heals() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy {
            godmode: AntiCheatAction::Ban,
            godmode_damage_threshold: 150,
            ..Default::default()
        });
        let cheater = PlayerId(24);
        assert!(ac.report_observed_health(cheater, 200).is_ok());

        // Deal 250 damage while cheater oscillates 200 -> 100 -> 200 -> 100 without server heal.
        ac.record_expected_damage(cheater, 100);
        assert!(ac.report_observed_health(cheater, 100).is_ok()); // first drop credits 100
        assert!(ac.report_observed_health(cheater, 200).is_ok()); // unauthorized rise ignored for min_hp
        ac.record_expected_damage(cheater, 100);
        assert!(ac.report_observed_health(cheater, 100).is_ok()); // oscillation does NOT drain!
        ac.record_expected_damage(cheater, 60);
        let err = ac
            .report_observed_health(cheater, 100)
            .expect_err("oscillating HP cheater must be caught");
        assert_eq!(err.rule, AntiCheatRule::Godmode);

        // Legitimate player with server-authorized heal -> 0 false positives!
        let legit = PlayerId(25);
        assert!(ac.report_observed_health(legit, 200).is_ok());
        ac.record_expected_damage(legit, 100);
        assert!(ac.report_observed_health(legit, 100).is_ok());
        ac.record_authorized_heal(legit, 200);
        ac.record_expected_damage(legit, 100);
        assert!(ac.report_observed_health(legit, 100).is_ok());
    }

    #[test]
    fn on_foot_speedhack_60mps_is_snapped_back() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy {
            movement_speed: AntiCheatAction::Snapback,
            teleport: AntiCheatAction::Snapback,
            ..AntiCheatPolicy::default()
        });
        let pid = PlayerId(30);
        let t0 = Instant::now();
        let mut first = None;
        for i in 0..80u64 {
            let r = ac.validate_movement(
                pid,
                [i as f32 * 3.0, 0.0, 40.0],
                MovementMode::OnFoot,
                5,
                false,
                t0 + Duration::from_millis(i * 50),
            );
            if let Err(f) = r {
                first.get_or_insert((i, f));
            }
        }
        let (i, f) = first.expect("60 m/s on foot must be flagged");
        assert!(i < 12, "flagged only at packet {i}");
        assert_eq!(f.action, AntiCheatAction::Snapback);
    }
}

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

/// After exiting a server-tracked vehicle seat (`Some -> None`), the movement envelope keeps
/// `GroundVehicle` for this duration so bailing out at speed never triggers a false on-foot
/// snapback. Server-verified seat entry (`None -> Some`) switches immediately (`SYNC-RB-04`).
pub const SEAT_ENVELOPE_GRACE: Duration = Duration::from_secs(2);

/// Maximum radius (m) from a queued [`TeleportToken`] target accepted as a valid server teleport.
pub const TELEPORT_TOKEN_ACCEPT_RADIUS_M: f32 = 30.0;
/// How close to its pre-teleport position a packet must be to count as sent before the client
/// applied a server teleport.
pub const STALE_PRE_TELEPORT_RADIUS_M: f32 = 3.0;

/// Maximum queued server teleport tokens retained per player for chained script teleports.
pub const MAX_TELEPORT_TOKENS_PER_PLAYER: usize = 16;

/// Server-issued authorization token allowing a player to arrive within
/// [`TELEPORT_TOKEN_ACCEPT_RADIUS_M`] (`30 m`) of `target_pos` before `expires_at`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct TeleportToken {
    pub target_pos: [f32; 3],
    pub expires_at: Instant,
    /// Where the player was when the teleport was issued. Packets the client sent before it
    /// applied the teleport still carry this position.
    pub from_pos: Option<[f32; 3]>,
}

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
            movement_speed: AntiCheatAction::Log,
            movement_acceleration: AntiCheatAction::Log,
            teleport: AntiCheatAction::Log,
            fire_rate: AntiCheatAction::Log,
            weapon_range: AntiCheatAction::Log,
            godmode: AntiCheatAction::Log,
            entity_spam: AntiCheatAction::Log,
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
    /// Passenger riding inside an untracked ambient/AI vehicle (e.g. GTA V taxi/bus): bounded to
    /// 45 m/s horizontal and still subject to authoritative vertical climb validation.
    UntrackedPassenger,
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
            Self::UntrackedPassenger => PhysicsEnvelope {
                max_speed_mps: 45.0,
                max_accel_mps2: 45.0,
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

/// Maximum sustained upward climb speed (m/s) for an on-foot player before fly/noclip is flagged.
pub const MAX_ON_FOOT_CLIMB_SPEED_MPS: f32 = 8.0;

/// Horizontal-slope-bound climb limits for [`MovementMode::UntrackedPassenger`]: wheeled ambient
/// taxis/buses cannot ascend vertically while stationary (`dx = dy = 0`), while steep mountain
/// roads at normal speed stay below `effective_horiz_mps * 0.45` clamped to `[2.5, 10.0]` m/s
/// (`SEC-CRIT-02` / `SEC-CRIT-02-R2`).
pub const UNTRACKED_PASSENGER_SLOPE_RATIO: f32 = 0.45;
pub const MIN_UNTRACKED_PASSENGER_CLIMB_MPS: f32 = 2.5;
pub const MAX_UNTRACKED_PASSENGER_CLIMB_CAP_MPS: f32 = 10.0;

/// Computes the RAGE9 64-bit archetype hash (`MurmurHash3_x64_128`, seed `0`, lowercase ASCII,
/// low 64-bit lane `h1`) matching the engine's canonical 64-bit model/archetype keys.
pub const fn rage9_archetype_hash(name: &str) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    #[inline]
    const fn lower_ascii(b: u8) -> u8 {
        if b >= b'A' && b <= b'Z' { b + 32 } else { b }
    }

    #[inline]
    const fn fmix64(mut k: u64) -> u64 {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^= k >> 33;
        k
    }

    let bytes = name.as_bytes();
    let len = bytes.len();
    let nblocks = len / 16;
    let mut h1: u64 = 0;
    let mut h2: u64 = 0;

    let mut block = 0usize;
    while block < nblocks {
        let base = block * 16;
        let mut k1 = (lower_ascii(bytes[base]) as u64)
            | ((lower_ascii(bytes[base + 1]) as u64) << 8)
            | ((lower_ascii(bytes[base + 2]) as u64) << 16)
            | ((lower_ascii(bytes[base + 3]) as u64) << 24)
            | ((lower_ascii(bytes[base + 4]) as u64) << 32)
            | ((lower_ascii(bytes[base + 5]) as u64) << 40)
            | ((lower_ascii(bytes[base + 6]) as u64) << 48)
            | ((lower_ascii(bytes[base + 7]) as u64) << 56);
        let mut k2 = (lower_ascii(bytes[base + 8]) as u64)
            | ((lower_ascii(bytes[base + 9]) as u64) << 8)
            | ((lower_ascii(bytes[base + 10]) as u64) << 16)
            | ((lower_ascii(bytes[base + 11]) as u64) << 24)
            | ((lower_ascii(bytes[base + 12]) as u64) << 32)
            | ((lower_ascii(bytes[base + 13]) as u64) << 40)
            | ((lower_ascii(bytes[base + 14]) as u64) << 48)
            | ((lower_ascii(bytes[base + 15]) as u64) << 56);

        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1
            .rotate_left(27)
            .wrapping_add(h2)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);

        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2
            .rotate_left(31)
            .wrapping_add(h1)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);

        block += 1;
    }

    let tail_base = nblocks * 16;
    let rem = len & 15;
    if rem > 8 {
        let mut k2: u64 = 0;
        let mut i = rem;
        while i > 8 {
            i -= 1;
            k2 ^= (lower_ascii(bytes[tail_base + i]) as u64) << ((i - 8) * 8);
        }
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
    }
    if rem > 0 {
        let mut k1: u64 = 0;
        let mut i = if rem > 8 { 8 } else { rem };
        while i > 0 {
            i -= 1;
            k1 ^= (lower_ascii(bytes[tail_base + i]) as u64) << (i * 8);
        }
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }

    h1 ^= len as u64;
    h2 ^= len as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    h1.wrapping_add(h2)
}

/// Canonical RAGE9 64-bit archetype keys for ambient transit / AI-passenger vehicles.
pub const RAGE9_TRANSIT_TAXI_KEY: u64 = rage9_archetype_hash("taxi");
pub const RAGE9_TRANSIT_CABBY_KEY: u64 = rage9_archetype_hash("cabby");
pub const RAGE9_TRANSIT_BUS_KEY: u64 = rage9_archetype_hash("bus");
pub const RAGE9_TRANSIT_AIRBUS_KEY: u64 = rage9_archetype_hash("airbus");
pub const RAGE9_TRANSIT_COACH_KEY: u64 = rage9_archetype_hash("coach");
pub const RAGE9_TRANSIT_TOURBUS_KEY: u64 = rage9_archetype_hash("tourbus");
pub const RAGE9_TRANSIT_RENTALBUS_KEY: u64 = rage9_archetype_hash("rentalbus");
pub const RAGE9_TRANSIT_CABLECAR_KEY: u64 = rage9_archetype_hash("cablecar");
pub const RAGE9_TRANSIT_FREIGHT_KEY: u64 = rage9_archetype_hash("freight");
pub const RAGE9_TRANSIT_METROTRAIN_KEY: u64 = rage9_archetype_hash("metrotrain");
pub const RAGE9_TRANSIT_TRAM_KEY: u64 = rage9_archetype_hash("tram");

/// Returns `true` only for RAGE9 64-bit `MurmurHash3_x64_128` ambient transit/AI-passenger
/// vehicle archetype keys (`taxi`, `cabby`, `bus`, `airbus`, `coach`, `tourbus`, `rentalbus`,
/// `cablecar`, `freight`, `metrotrain`, `tram`) so arbitrary or legacy 32-bit `veh_model`
/// spoofing cannot claim [`MovementMode::UntrackedPassenger`] (`SEC-CRIT-02-R2`).
#[inline]
pub const fn is_ambient_transit_vehicle_model(model: u64) -> bool {
    matches!(
        model,
        RAGE9_TRANSIT_TAXI_KEY
            | RAGE9_TRANSIT_CABBY_KEY
            | RAGE9_TRANSIT_BUS_KEY
            | RAGE9_TRANSIT_AIRBUS_KEY
            | RAGE9_TRANSIT_COACH_KEY
            | RAGE9_TRANSIT_TOURBUS_KEY
            | RAGE9_TRANSIT_RENTALBUS_KEY
            | RAGE9_TRANSIT_CABLECAR_KEY
            | RAGE9_TRANSIT_FREIGHT_KEY
            | RAGE9_TRANSIT_METROTRAIN_KEY
            | RAGE9_TRANSIT_TRAM_KEY
    )
}

/// Data-driven RAGE9 vehicle speed classes with tailored physical speed/acceleration envelopes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VehicleSpeedClass {
    Transit,
    Utility,
    Sedan,
    Offroad,
    Muscle,
    Emergency,
    Sports,
    Supercar,
    Motorcycle,
    Boat,
    Aircraft,
}

impl VehicleSpeedClass {
    #[inline]
    pub const fn envelope(self) -> PhysicsEnvelope {
        match self {
            Self::Transit => PhysicsEnvelope {
                max_speed_mps: 50.0,
                max_accel_mps2: 45.0,
                base_jitter_m: 12.0,
            },
            Self::Utility => PhysicsEnvelope {
                max_speed_mps: 55.0,
                max_accel_mps2: 50.0,
                base_jitter_m: 14.0,
            },
            Self::Sedan | Self::Offroad => PhysicsEnvelope {
                max_speed_mps: 80.0,
                max_accel_mps2: 65.0,
                base_jitter_m: 14.0,
            },
            Self::Muscle | Self::Emergency => PhysicsEnvelope {
                max_speed_mps: 95.0,
                max_accel_mps2: 75.0,
                base_jitter_m: 15.0,
            },
            Self::Sports | Self::Motorcycle => PhysicsEnvelope {
                max_speed_mps: 115.0,
                max_accel_mps2: 85.0,
                base_jitter_m: 16.0,
            },
            Self::Supercar => PhysicsEnvelope {
                max_speed_mps: 140.0,
                max_accel_mps2: 95.0,
                base_jitter_m: 16.0,
            },
            Self::Boat => MovementMode::Boat.envelope(),
            Self::Aircraft => MovementMode::Aircraft.envelope(),
        }
    }
}

/// Single entry in the data-driven RAGE9 vehicle speed envelope table.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VehicleSpeedEnvelopeEntry {
    pub archetype_key: u64,
    pub name: &'static str,
    pub class: VehicleSpeedClass,
}

/// Data-driven RAGE9 vehicle speed envelope table keyed by 64-bit `MurmurHash3_x64_128`
/// archetype hash (unknown/custom vehicles fall back safely to [`MovementMode::GroundVehicle`]).
pub const VEHICLE_SPEED_ENVELOPE_TABLE: &[VehicleSpeedEnvelopeEntry] = &[
    // Ambient transit / rail
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_TAXI_KEY,
        name: "taxi",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_CABBY_KEY,
        name: "cabby",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_BUS_KEY,
        name: "bus",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_AIRBUS_KEY,
        name: "airbus",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_COACH_KEY,
        name: "coach",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_TOURBUS_KEY,
        name: "tourbus",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_RENTALBUS_KEY,
        name: "rentalbus",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_CABLECAR_KEY,
        name: "cablecar",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_FREIGHT_KEY,
        name: "freight",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_METROTRAIN_KEY,
        name: "metrotrain",
        class: VehicleSpeedClass::Transit,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: RAGE9_TRANSIT_TRAM_KEY,
        name: "tram",
        class: VehicleSpeedClass::Transit,
    },
    // Curated RAGE9 vehicles
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("stockade"),
        name: "stockade",
        class: VehicleSpeedClass::Utility,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("granger"),
        name: "granger",
        class: VehicleSpeedClass::Offroad,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("sultan"),
        name: "sultan",
        class: VehicleSpeedClass::Sedan,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("buffalo"),
        name: "buffalo",
        class: VehicleSpeedClass::Muscle,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("dominator"),
        name: "dominator",
        class: VehicleSpeedClass::Muscle,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("police"),
        name: "police",
        class: VehicleSpeedClass::Emergency,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("cruiser"),
        name: "cruiser",
        class: VehicleSpeedClass::Emergency,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("ambulance"),
        name: "ambulance",
        class: VehicleSpeedClass::Emergency,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("sanchez"),
        name: "sanchez",
        class: VehicleSpeedClass::Motorcycle,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("comet"),
        name: "comet",
        class: VehicleSpeedClass::Sports,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("coquette"),
        name: "coquette",
        class: VehicleSpeedClass::Sports,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("cheetah"),
        name: "cheetah",
        class: VehicleSpeedClass::Supercar,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("infernus"),
        name: "infernus",
        class: VehicleSpeedClass::Supercar,
    },
    VehicleSpeedEnvelopeEntry {
        archetype_key: rage9_archetype_hash("tempesta"),
        name: "tempesta",
        class: VehicleSpeedClass::Supercar,
    },
];

/// Looks up the [`VehicleSpeedClass`] for a RAGE9 64-bit vehicle archetype key.
#[inline]
pub const fn vehicle_speed_class(model: u64) -> Option<VehicleSpeedClass> {
    let mut i = 0usize;
    while i < VEHICLE_SPEED_ENVELOPE_TABLE.len() {
        if VEHICLE_SPEED_ENVELOPE_TABLE[i].archetype_key == model {
            return Some(VEHICLE_SPEED_ENVELOPE_TABLE[i].class);
        }
        i += 1;
    }
    None
}

/// Returns the data-driven [`PhysicsEnvelope`] for `model`, falling back safely to
/// [`MovementMode::GroundVehicle`] for unknown or modded vehicle archetypes.
#[inline]
pub const fn vehicle_speed_envelope(model: u64) -> PhysicsEnvelope {
    match vehicle_speed_class(model) {
        Some(class) => class.envelope(),
        None => MovementMode::GroundVehicle.envelope(),
    }
}

/// Minimum continuous downward duration (s) and vertical drop (m) before an on-foot player is
/// promoted to [`MovementMode::Parachute`] (blocks single-tick saw-tooth Z-oscillation bypasses).
pub const AIRBORNE_SUSTAINED_DESCENT_S: f32 = 0.40;
pub const AIRBORNE_SUSTAINED_DESCENT_M: f32 = 4.0;

/// Leaky-bucket upward vertical distance budget (m) absorbing normal jumps/knockback while
/// catching sustained on-foot fly/noclip climbs.
pub const ON_FOOT_CLIMB_BUDGET_M: f32 = 10.0;

/// Maximum plausible client-reported health before health-tamper godmode is flagged immediately.
pub const MAX_LEGITIMATE_HEALTH: u16 = 500;

/// Canonical RAGE9 base maximum player health (`0..=100` HP scale).
pub const RAGE9_MAX_BASE_HEALTH_HP: u16 = 100;

/// RAGE9 natural health regeneration ceiling (`50%` of `100` HP = `50` HP). Environmental
/// recovery up to this cap without unaccounted combat damage never counts as unauthorized heal.
pub const NATURAL_REGEN_CAP_HP: u16 = 50;

/// Legacy 2.0 natural health regeneration ceiling (`50%` of `200` HP + `50` base = `150` HP),
/// preserved automatically only for sessions whose observed/authorized HP exceeds
/// [`RAGE9_MAX_BASE_HEALTH_HP`] (`2.0.0` crossplay compatibility).
pub const LEGACY_NATURAL_REGEN_CAP_HP: u16 = 150;

/// Leaky-bucket shot burst capacity for sustained fire-rate enforcement (absorbs 3-4 shot
/// hitch bursts while catching repeating multi-shot burst-reset rapid-fire exploits).
const FIRE_RATE_BURST_CAPACITY: f64 = 4.0;

/// A sample that ends a silence at least this long leaves catch-up credit (see `catchup`).
pub const CATCHUP_GAP: Duration = Duration::from_millis(250);

/// How long catch-up credit stays valid after the sample that ended the silence.
pub const CATCHUP_WINDOW: Duration = Duration::from_millis(500);

/// Per-player Anti-Cheat v2 tracking state.
#[derive(Clone, Debug)]
struct PlayerTrack {
    boot_landing: crate::security::BootLanding,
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
    /// Queued multi-token server teleport authorizations (30 m acceptance radius) so chained
    /// script teleports never trigger false teleport flags.
    teleport_tokens: VecDeque<TeleportToken>,
    /// Pending snapback target and deadline; client must return near `snap_pos` before re-anchoring.
    snapback_anchor: Option<([f32; 3], Instant)>,
    /// The refused position that caused the pending snapback (the last one flagged).
    last_rejected_pos: Option<[f32; 3]>,
    /// A packet away from the snap position arrived in the current snapback window.
    snapback_noncompliant: bool,
    /// Snapback windows ignored in a row.
    snapbacks_ignored: u32,
    ragdoll_grace_until: Option<Instant>,
    /// Leaky-bucket upward climb budget (m) for on-foot fly/noclip detection.
    climb_budget_m: f32,
    /// Consecutive continuous downward duration (s) & drop (m) for sustained airborne promotion.
    sustained_descent_s: f32,
    sustained_descent_m: f32,
    /// Rolling ~1.0 s displacement/tortuosity window for [`MovementMode::UntrackedPassenger`]
    /// (`SEC-CRIT-02-R2`: closes zig-zag and helical spiral climbs + high-speed strafe reversals).
    untracked_win_pos: Option<[f32; 3]>,
    untracked_win_at: Option<Instant>,
    untracked_win_horiz_path_m: f32,
    untracked_prev_horiz_dir: Option<[f32; 2]>,
    untracked_reversal_count: u32,
    last_shot_at: Option<Instant>,
    rapid_fire_streak: u32,
    /// Leaky-bucket sustained shot budget preventing 2/3-shot burst-reset rapid-fire bypasses.
    fire_rate_tokens: f64,
    expected_damage_unaccounted: u32,
    /// Server-authorized health ceiling (set on `record_authorized_heal`, lowered on
    /// `record_expected_damage`) so stale in-flight low/0 HP packets after a respawn/heal never
    /// count as unauthorized self-heal when the client subsequently reports the healed HP.
    authorized_health_ceiling: Option<u16>,
    /// Accumulated client-reported health increases beyond the authorized ceiling / natural regen.
    unauthorized_heal_accum: u32,
    last_observed_health: Option<u16>,
    /// Highest server-authorized health granted to this player (`record_authorized_heal` only;
    /// NEVER poisoned by untrusted client-reported health).
    max_authorized_health: u16,
    /// Lowest client-reported health observed since the last server-authorized heal/respawn.
    min_observed_health_since_heal: Option<u16>,
    entity_spawns: VecDeque<Instant>,
    /// Last accepted vehicle positions keyed by `NetEntityId` for vehicle warp validation.
    last_vehicle_pos: HashMap<NetEntityId, [f32; 3]>,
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
            boot_landing: crate::security::BootLanding::default(),
            last_pos: None,
            last_vel_mps: 0.0,
            last_sample_at: None,
            burst_budget_m: None,
            catchup: None,
            teleport_grace_until: None,
            teleport_tokens: VecDeque::new(),
            snapback_anchor: None,
            last_rejected_pos: None,
            snapback_noncompliant: false,
            snapbacks_ignored: 0,
            ragdoll_grace_until: None,
            climb_budget_m: ON_FOOT_CLIMB_BUDGET_M,
            sustained_descent_s: 0.0,
            sustained_descent_m: 0.0,
            untracked_win_pos: None,
            untracked_win_at: None,
            untracked_win_horiz_path_m: 0.0,
            untracked_prev_horiz_dir: None,
            untracked_reversal_count: 0,
            last_shot_at: None,
            rapid_fire_streak: 0,
            fire_rate_tokens: FIRE_RATE_BURST_CAPACITY,
            expected_damage_unaccounted: 0,
            authorized_health_ceiling: None,
            unauthorized_heal_accum: 0,
            last_observed_health: None,
            max_authorized_health: 0,
            min_observed_health_since_heal: None,
            entity_spawns: VecDeque::new(),
            last_vehicle_pos: HashMap::new(),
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
    /// How long the packets being judged may have waited unread on the server.
    receive_lag: Duration,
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
            receive_lag: Duration::ZERO,
        }
    }

    /// Sets how long the next packets may have waited in the socket before the server read
    /// them. After a server stall a burst of samples that left the client seconds apart is read
    /// at once; judged at the read time they look like teleports. Samples are stamped at the
    /// earliest time they can have arrived instead, and snap-back windows run on that time too.
    pub fn set_receive_lag(&mut self, lag: Duration) {
        self.receive_lag = lag;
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

    /// Queues a server-authorized [`TeleportToken`] (`30 m` acceptance radius) and extends the
    /// teleport grace window so both single and chained script teleports produce 0% false flags.
    pub fn issue_teleport_token(
        &mut self,
        player_id: PlayerId,
        target_pos: [f32; 3],
        now: Instant,
        duration: Duration,
    ) {
        if !target_pos.iter().all(|c| c.is_finite()) {
            return;
        }
        let track = self.players.entry(player_id).or_default();
        track.teleport_tokens.retain(|tok| now < tok.expires_at);
        if track.teleport_tokens.len() >= MAX_TELEPORT_TOKENS_PER_PLAYER {
            track.teleport_tokens.pop_front();
        }
        let expires_at = now + duration;
        let from_pos = track.last_pos;
        track.teleport_tokens.push_back(TeleportToken {
            target_pos,
            expires_at,
            from_pos,
        });
        track.last_pos = Some(target_pos);
        track.last_vel_mps = 0.0;
        track.last_sample_at = Some(now);
        track.burst_budget_m = None;
        track.climb_budget_m = ON_FOOT_CLIMB_BUDGET_M;
        track.sustained_descent_s = 0.0;
        track.sustained_descent_m = 0.0;
        track.untracked_win_pos = None;
        track.untracked_win_at = None;
        track.untracked_win_horiz_path_m = 0.0;
        track.untracked_prev_horiz_dir = None;
        track.untracked_reversal_count = 0;
        track.catchup = None;
        track.snapback_anchor = None;
        // Do NOT set `teleport_grace_until` here: `TeleportToken` strictly enforces the 30 m
        // target radius around `target_pos` (leaving `teleport_grace_until` strictly for legacy
        // non-coordinate grace callers).
    }

    /// Returns the number of unexpired server teleport tokens currently queued for `player_id`.
    pub fn pending_teleport_tokens(&self, player_id: PlayerId, now: Instant) -> usize {
        self.players.get(&player_id).map_or(0, |track| {
            track
                .teleport_tokens
                .iter()
                .filter(|tok| now < tok.expires_at)
                .count()
        })
    }

    /// Grants a server-authorized teleport grace window and enqueues a [`TeleportToken`] so
    /// legitimate spawns, admin teleports, and chained script teleports produce 0% false positives.
    pub fn grant_teleport_grace(
        &mut self,
        player_id: PlayerId,
        target_pos: [f32; 3],
        now: Instant,
        duration: Duration,
    ) {
        self.issue_teleport_token(player_id, target_pos, now, duration);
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
        if !snap_pos.iter().all(|c| c.is_finite()) {
            return;
        }
        let track = self.players.entry(player_id).or_default();
        track.last_pos = Some(snap_pos);
        track.last_vel_mps = 0.0;
        track.last_sample_at = Some(now);
        track.climb_budget_m = ON_FOOT_CLIMB_BUDGET_M;
        track.sustained_descent_s = 0.0;
        track.sustained_descent_m = 0.0;
        track.untracked_win_pos = None;
        track.untracked_win_at = None;
        track.untracked_win_horiz_path_m = 0.0;
        track.untracked_prev_horiz_dir = None;
        track.untracked_reversal_count = 0;
        track.catchup = None;
        track.snapback_anchor = Some((snap_pos, now + duration.max(SNAPBACK_WINDOW)));
        track.snapback_noncompliant = false;
    }

    /// Marks the active snapback window non-compliant when an upstream `ClientGuard` drops an
    /// off-target packet during `PendingSnapBack`, preserving `snapbacks_ignored` kick progression.
    pub fn mark_snapback_noncompliant(&mut self, player_id: PlayerId, now: Instant) {
        let sample_at = now.checked_sub(self.receive_lag).unwrap_or(now);
        if let Some(track) = self.players.get_mut(&player_id)
            && track
                .snapback_anchor
                .is_some_and(|(_, until)| sample_at < until)
        {
            track.snapback_noncompliant = true;
        }
    }

    /// Grants a ragdoll/knockback grace window so explosion launches or falls never trigger false positives.
    pub fn grant_ragdoll_grace(&mut self, player_id: PlayerId, now: Instant, duration: Duration) {
        let track = self.players.entry(player_id).or_default();
        track.ragdoll_grace_until = Some(now + duration);
    }

    /// Picks the movement envelope from the server-verified seat (`None` = on foot).
    ///
    /// **SYNC-RB-04 fix:**
    /// - Server-verified seat **entry** (`None -> Some` or seat transfer `Some -> Some`) switches
    ///   **immediately** to [`MovementMode::GroundVehicle`] so getting into a fast vehicle and
    ///   driving off never suffers a 2 s on-foot rubberband.
    /// - Vehicle **exit** (`Some -> None`) keeps [`SEAT_ENVELOPE_GRACE`] (`2 s`) on
    ///   `GroundVehicle` so bailing out at speed is never judged by the on-foot envelope.
    pub fn movement_mode_for_seat(
        &mut self,
        player_id: PlayerId,
        seat_vehicle: Option<NetEntityId>,
        now: Instant,
    ) -> MovementMode {
        let track = self.players.entry(player_id).or_default();
        if track.seat_vehicle != seat_vehicle {
            match (track.seat_vehicle, seat_vehicle) {
                // Vehicle exit (`Some -> None`): hold GroundVehicle for `SEAT_ENVELOPE_GRACE`.
                (Some(_), None) => {
                    track.mode_before_seat_change = MovementMode::GroundVehicle;
                    track.seat_changed_at = Some(now);
                }
                // Server-verified vehicle entry (`None -> Some`) or vehicle switch (`Some -> Some`):
                // switch immediately to GroundVehicle with zero 2 s on-foot lag!
                (None, Some(_)) | (Some(_), Some(_)) => {
                    track.mode_before_seat_change = MovementMode::GroundVehicle;
                    track.seat_changed_at = None;
                }
                (None, None) => {}
            }
            track.seat_vehicle = seat_vehicle;
        }
        if seat_vehicle.is_some() {
            return MovementMode::GroundVehicle;
        }
        let in_exit_grace = track
            .seat_changed_at
            .is_some_and(|at| now.saturating_duration_since(at) < SEAT_ENVELOPE_GRACE);
        if in_exit_grace {
            track.mode_before_seat_change
        } else {
            MovementMode::OnFoot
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
        if pos[0].abs() > crate::security::MAX_WORLD_XY
            || pos[1].abs() > crate::security::MAX_WORLD_XY
            || pos[2] < crate::security::MIN_WORLD_Z
            || pos[2] > crate::security::MAX_WORLD_Z
        {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: format!(
                    "out-of-world coordinates [{:.1}, {:.1}, {:.1}]",
                    pos[0], pos[1], pos[2]
                ),
                snapback_pos: self.players.get(&player_id).and_then(|t| t.last_pos),
            });
        }

        let lag = self.receive_lag;
        let track = self.players.entry(player_id).or_default();
        // Earliest time this sample can have arrived (see `set_receive_lag`), never before the
        // sample judged ahead of it.
        let mut sample_at = now.checked_sub(lag).unwrap_or(now);
        if let Some(prev_at) = track.last_sample_at {
            sample_at = sample_at.max(prev_at.min(now));
        }
        if is_ragdoll {
            track.ragdoll_grace_until = Some(now + DEFAULT_RAGDOLL_GRACE);
        }

        let boot_lift =
            track
                .boot_landing
                .is_recovery(track.last_pos, pos, mode == MovementMode::OnFoot, now);
        let (Some(prev_pos), Some(prev_at)) = (track.last_pos, track.last_sample_at) else {
            track.last_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(sample_at);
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
                track.last_sample_at = Some(sample_at);
                // No fresh burst budget after a snapback: it refills only while moving honestly.
                track.burst_budget_m = Some(0.0);
                track.catchup = None;
                return Ok(());
            }
            if sample_at < until {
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
            track.last_sample_at = Some(sample_at);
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

        // Prune expired teleport tokens and check for a queued server teleport arrival (`<= 30 m`).
        // Matching token `idx` consumes `0..=idx` in FIFO order so chained script teleports
        // (A -> B -> C) succeed seamlessly whether the client reports every waypoint or jumps to C.
        if !track.teleport_tokens.is_empty() {
            track.teleport_tokens.retain(|tok| now < tok.expires_at);
            // A packet sent before the client applied the teleport is still at the old spot.
            // Accept it without consuming the token or moving the anchor, so it is neither a
            // violation nor a way to walk away from the teleport target.
            let near = |a: [f32; 3]| {
                let dx = f64::from(pos[0]) - f64::from(a[0]);
                let dy = f64::from(pos[1]) - f64::from(a[1]);
                let dz = f64::from(pos[2]) - f64::from(a[2]);
                dx * dx + dy * dy + dz * dz
                    <= f64::from(STALE_PRE_TELEPORT_RADIUS_M)
                        * f64::from(STALE_PRE_TELEPORT_RADIUS_M)
            };
            let stale = track
                .teleport_tokens
                .iter()
                .any(|tok| !near(tok.target_pos) && tok.from_pos.is_some_and(near));
            if stale {
                return Ok(());
            }
            let matched_idx = track.teleport_tokens.iter().position(|tok| {
                let tdx = f64::from(pos[0]) - f64::from(tok.target_pos[0]);
                let tdy = f64::from(pos[1]) - f64::from(tok.target_pos[1]);
                let tdz = f64::from(pos[2]) - f64::from(tok.target_pos[2]);
                let dist_sq = tdx * tdx + tdy * tdy + tdz * tdz;
                dist_sq
                    <= f64::from(TELEPORT_TOKEN_ACCEPT_RADIUS_M)
                        * f64::from(TELEPORT_TOKEN_ACCEPT_RADIUS_M)
            });
            if let Some(idx) = matched_idx {
                track.teleport_tokens.drain(..=idx);
                track.teleport_grace_until = None;
                track.snapback_anchor = None;
                track.last_pos = Some(pos);
                track.last_vel_mps = 0.0;
                track.last_sample_at = Some(sample_at);
                track.burst_budget_m = None;
                track.catchup = None;
                track.sustained_descent_s = 0.0;
                track.sustained_descent_m = 0.0;
                track.untracked_win_pos = None;
                track.untracked_win_at = None;
                track.untracked_win_horiz_path_m = 0.0;
                track.untracked_prev_horiz_dir = None;
                track.untracked_reversal_count = 0;
                return Ok(());
            }
        }

        // A boot lift updates this sample's anchor without opening a grace window.
        let in_tp_grace = track.teleport_grace_until.is_some_and(|until| now < until);
        let in_ragdoll_grace = track.ragdoll_grace_until.is_some_and(|until| now < until);
        if in_tp_grace || in_ragdoll_grace || boot_lift {
            track.last_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(sample_at);
            track.catchup = None;
            track.sustained_descent_s = 0.0;
            track.sustained_descent_m = 0.0;
            track.untracked_win_pos = None;
            track.untracked_win_at = None;
            track.untracked_win_horiz_path_m = 0.0;
            track.untracked_prev_horiz_dir = None;
            track.untracked_reversal_count = 0;
            return Ok(());
        }

        // Packets closer together than MIN_DT_S are checked against the floored allowance but do
        // not advance the anchor, so a burst of fast packets cannot each claim a full 16 ms step.
        const MIN_DT_S: f32 = 0.016;
        let raw_dt_s = now.saturating_duration_since(prev_at).as_secs_f32();
        let dt_s = raw_dt_s.max(MIN_DT_S);
        let dx = f64::from(pos[0]) - f64::from(prev_pos[0]);
        let dy = f64::from(pos[1]) - f64::from(prev_pos[1]);
        let dz = f64::from(pos[2]) - f64::from(prev_pos[2]);
        // Falling is never speed: descending up to MAX_FALL_SPEED_MPS is free, and a player
        // sinking fast (skydive, jump off a roof) gets the parachute envelope sideways.
        let fall_free_m = f64::from(MAX_FALL_SPEED_MPS) * f64::from(dt_s);
        let dz_judged = if dz < 0.0 {
            (-dz - fall_free_m).max(0.0)
        } else {
            dz
        };
        let dist_m = (dx * dx + dy * dy + dz_judged * dz_judged).sqrt() as f32;
        let dz_f32 = dz as f32;
        // Track continuous downward motion using authoritative position delta (NEVER client vel[2])
        // so single-tick saw-tooth ±0.41 m oscillation cannot trigger the 65 m/s Parachute envelope.
        let sink_mps = -dz_f32 / dt_s;
        let (next_descent_s, next_descent_m) = if mode == MovementMode::OnFoot && sink_mps >= 4.0 {
            (
                (track.sustained_descent_s + dt_s).min(10.0),
                (track.sustained_descent_m + (-dz_f32)).min(500.0),
            )
        } else {
            (0.0, 0.0)
        };
        let sustained_airborne = next_descent_s >= AIRBORNE_SUSTAINED_DESCENT_S
            && next_descent_m >= AIRBORNE_SUSTAINED_DESCENT_M;
        let mode = if mode == MovementMode::OnFoot
            && sustained_airborne
            && (sink_mps > AIRBORNE_SINK_MPS || sink_mps >= 4.0)
        {
            MovementMode::Parachute
        } else {
            mode
        };
        let env = mode.envelope();

        // Rolling ~1.0 s net-horizontal slope, path-tortuosity, and velocity-reversal guards for
        // `UntrackedPassenger` (`SEC-CRIT-02-R2`): prevents zig-zag/helical in-place climbs and
        // instant high-speed direction reversals while keeping smooth road transit at 0 FP.
        let step_horiz_m = dx.hypot(dy) as f32;
        let step_horiz_mps = step_horiz_m / dt_s;
        let mut next_win_pos = track.untracked_win_pos;
        let mut next_win_at = track.untracked_win_at;
        let mut next_win_path_m = track.untracked_win_horiz_path_m;
        let mut next_prev_dir = track.untracked_prev_horiz_dir;
        let mut next_reversals = track.untracked_reversal_count;
        let mut untracked_effective_horiz_mps = 0.0f32;
        let mut untracked_anomaly_finding: Option<AntiCheatFinding> = None;

        if mode == MovementMode::UntrackedPassenger {
            let (win_pos, win_at) = match (next_win_pos, next_win_at) {
                (Some(p), Some(t)) => (p, t),
                _ => {
                    next_win_pos = Some(prev_pos);
                    next_win_at = Some(prev_at);
                    next_win_path_m = 0.0;
                    next_reversals = 0;
                    (prev_pos, prev_at)
                }
            };
            next_win_path_m += step_horiz_m;
            let win_dt = now.saturating_duration_since(win_at).as_secs_f32();
            let net_horiz_m = (f64::from(pos[0]) - f64::from(win_pos[0]))
                .hypot(f64::from(pos[1]) - f64::from(win_pos[1]))
                as f32;
            let net_dz = pos[2] - win_pos[2];

            // Only allow horizontal speed to raise the road-slope climb allowance when backed by
            // sustained net horizontal displacement across at least 0.25 s.
            if win_dt >= 0.25 {
                let net_horiz_mps = net_horiz_m / win_dt;
                untracked_effective_horiz_mps = step_horiz_mps.min(net_horiz_mps);
            }

            if step_horiz_mps > 16.0 && step_horiz_m > 0.1 {
                let dir = [(dx as f32) / step_horiz_m, (dy as f32) / step_horiz_m];
                if let Some(prev_d) = next_prev_dir
                    && (prev_d[0] * dir[0] + prev_d[1] * dir[1]) < -0.25
                {
                    next_reversals = next_reversals.saturating_add(1);
                }
                next_prev_dir = Some(dir);
            }

            if (next_win_path_m > net_horiz_m * 2.0 + 6.0 && net_dz > 3.0)
                || (win_dt >= 0.30 && next_win_path_m > net_horiz_m * 2.2 + 12.0)
            {
                untracked_anomaly_finding = Some(AntiCheatFinding {
                    player_id,
                    rule: AntiCheatRule::MovementSpeed,
                    action: self.policy.action_for(AntiCheatRule::MovementSpeed),
                    detail: format!(
                        "untracked passenger tortuous path (path={next_win_path_m:.1}m, net={net_horiz_m:.1}m, dz={net_dz:.1}m)"
                    ),
                    snapback_pos: Some(prev_pos),
                });
            } else if next_reversals >= 2 {
                untracked_anomaly_finding = Some(AntiCheatFinding {
                    player_id,
                    rule: AntiCheatRule::MovementSpeed,
                    action: self.policy.action_for(AntiCheatRule::MovementSpeed),
                    detail: format!(
                        "untracked passenger high-speed direction reversal ({step_horiz_mps:.1}m/s, reversals={next_reversals})"
                    ),
                    snapback_pos: Some(prev_pos),
                });
            }

            if win_dt >= 1.0 {
                next_win_pos = Some(pos);
                next_win_at = Some(now);
                next_win_path_m = 0.0;
                next_reversals = 0;
            }
        } else {
            next_win_pos = None;
            next_win_at = None;
            next_win_path_m = 0.0;
            next_prev_dir = None;
            next_reversals = 0;
        }

        // Sustained upward climb check (applies to OnFoot AND UntrackedPassenger, and NEVER resets
        // to full on a single dip tick or Parachute transition, closing 24-tick+dip flyhack bypasses).
        let mut next_climb_budget = track.climb_budget_m;
        let climb_finding = if let Some(af) = untracked_anomaly_finding {
            Some(af)
        } else if matches!(
            mode,
            MovementMode::OnFoot | MovementMode::Parachute | MovementMode::UntrackedPassenger
        ) {
            let max_climb_mps = if mode == MovementMode::UntrackedPassenger {
                (untracked_effective_horiz_mps * UNTRACKED_PASSENGER_SLOPE_RATIO).clamp(
                    MIN_UNTRACKED_PASSENGER_CLIMB_MPS,
                    MAX_UNTRACKED_PASSENGER_CLIMB_CAP_MPS,
                )
            } else {
                MAX_ON_FOOT_CLIMB_SPEED_MPS
            };
            let max_climb_step = max_climb_mps * dt_s;
            if dz_f32 > max_climb_step {
                let climb_excess = dz_f32 - max_climb_step;
                if climb_excess > next_climb_budget {
                    Some(AntiCheatFinding {
                        player_id,
                        rule: AntiCheatRule::MovementSpeed,
                        action: self.policy.action_for(AntiCheatRule::MovementSpeed),
                        detail: format!(
                            "sustained vertical climb {:.1}m/s exceeds limit {:.1}m/s (dz={:.1}m, dt={:.3}s, mode={mode:?})",
                            dz_f32 / dt_s,
                            max_climb_mps,
                            dz_f32,
                            dt_s
                        ),
                        snapback_pos: Some(prev_pos),
                    })
                } else {
                    next_climb_budget -= climb_excess;
                    None
                }
            } else {
                // Slow recharge (1.5 m/s) so a single 50 ms dip only restores ~0.075 m instead of 10 m.
                next_climb_budget = (next_climb_budget + 1.5 * dt_s).min(ON_FOOT_CLIMB_BUDGET_M);
                None
            }
        } else {
            next_climb_budget = ON_FOOT_CLIMB_BUDGET_M;
            None
        };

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
        } else if let Some(cf) = climb_finding {
            Some(cf)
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
                track.last_sample_at = Some(sample_at);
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
        track.climb_budget_m = next_climb_budget;
        track.sustained_descent_s = next_descent_s;
        track.sustained_descent_m = next_descent_m;
        track.untracked_win_pos = next_win_pos;
        track.untracked_win_at = next_win_at;
        track.untracked_win_horiz_path_m = next_win_path_m;
        track.untracked_prev_horiz_dir = next_prev_dir;
        track.untracked_reversal_count = next_reversals;
        track.last_pos = Some(pos);
        track.last_vel_mps = (dist_m / dt_s).min(env.max_speed_mps);
        track.last_sample_at = Some(sample_at);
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
        if !max_range_m.is_finite()
            || max_range_m < 0.0
            || !reported_distance_m.is_finite()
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
        let min_interval_ms = ((min_fire_interval_ms as f64) * 0.85).max(1.0);
        let min_interval = Duration::from_millis(min_interval_ms as u64);
        if let Some(prev) = track.last_shot_at {
            let elapsed = now.saturating_duration_since(prev);
            // Compute refilled leaky-bucket shot budget locally; commit ONLY when accepted
            // alongside `last_shot_at` so rejected shots at a fixed timestamp cannot double-refill!
            let refill = (elapsed.as_secs_f64() * 1000.0) / min_interval_ms;
            let refilled_tokens = (track.fire_rate_tokens + refill).min(FIRE_RATE_BURST_CAPACITY);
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
            if refilled_tokens < 1.0 {
                return Err(AntiCheatFinding {
                    player_id,
                    rule: AntiCheatRule::FireRate,
                    action: self.policy.action_for(AntiCheatRule::FireRate),
                    detail: format!(
                        "sustained rapid-fire burst exceeded weapon cadence (min={}ms, tokens={:.2})",
                        min_interval.as_millis(),
                        refilled_tokens
                    ),
                    snapback_pos: None,
                });
            }
            track.fire_rate_tokens = refilled_tokens - 1.0;
        } else {
            track.fire_rate_tokens = (FIRE_RATE_BURST_CAPACITY - 1.0).max(0.0);
        }
        track.last_shot_at = Some(now);
        Ok(())
    }

    /// Validates a weapon hit's damage against the server-authoritative weapon ceiling so
    /// client-side damage-multiplier or NaN/negative damage cheats cannot bypass combat rules.
    pub fn validate_weapon_damage(
        &self,
        player_id: PlayerId,
        reported_damage: f32,
        max_weapon_damage: f32,
    ) -> Result<(), AntiCheatFinding> {
        if !max_weapon_damage.is_finite()
            || max_weapon_damage <= 0.0
            || !reported_damage.is_finite()
            || reported_damage < 0.0
            || reported_damage > max_weapon_damage * 1.05
        {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::WeaponRange,
                action: self.policy.action_for(AntiCheatRule::WeaponRange),
                detail: format!(
                    "impossible weapon damage {:.1} (max {:.1})",
                    reported_damage, max_weapon_damage
                ),
                snapback_pos: None,
            });
        }
        Ok(())
    }

    /// Validates a client-reported vehicle state update against world bounds, velocity caps,
    /// single-tick warp deltas, and locked/non-owner seat-hijack attempts.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_vehicle_state(
        &mut self,
        player_id: PlayerId,
        net_id: NetEntityId,
        pos: [f32; 3],
        vel: [f32; 3],
        dt_s: f32,
        is_owner: bool,
        vehicle_locked: bool,
    ) -> Result<(), AntiCheatFinding> {
        self.validate_vehicle_state_with_cap(
            player_id,
            net_id,
            pos,
            vel,
            dt_s,
            is_owner,
            vehicle_locked,
            crate::security::MAX_VEHICLE_SPEED_MPS,
            crate::security::JITTER_ALLOWANCE_M,
        )
    }

    /// Validates a client-reported vehicle state update using the data-driven RAGE9
    /// [`vehicle_speed_envelope`] for `model` (falling back safely to the generic ground
    /// vehicle cap for unknown/modded archetypes).
    #[allow(clippy::too_many_arguments)]
    pub fn validate_vehicle_state_for_model(
        &mut self,
        player_id: PlayerId,
        net_id: NetEntityId,
        model: u64,
        pos: [f32; 3],
        vel: [f32; 3],
        dt_s: f32,
        is_owner: bool,
        vehicle_locked: bool,
    ) -> Result<(), AntiCheatFinding> {
        let env = vehicle_speed_envelope(model);
        self.validate_vehicle_state_with_cap(
            player_id,
            net_id,
            pos,
            vel,
            dt_s,
            is_owner,
            vehicle_locked,
            env.max_speed_mps,
            env.base_jitter_m,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_vehicle_state_with_cap(
        &mut self,
        player_id: PlayerId,
        net_id: NetEntityId,
        pos: [f32; 3],
        vel: [f32; 3],
        dt_s: f32,
        is_owner: bool,
        vehicle_locked: bool,
        max_speed_mps: f32,
        jitter_allowance_m: f32,
    ) -> Result<(), AntiCheatFinding> {
        if !is_owner && vehicle_locked {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: format!("locked vehicle hijack attempt on entity {}", net_id.0),
                snapback_pos: None,
            });
        }
        if !pos.iter().all(|c| c.is_finite()) || !vel.iter().all(|c| c.is_finite()) {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: "non-finite vehicle position or velocity".to_owned(),
                snapback_pos: self
                    .players
                    .get(&player_id)
                    .and_then(|t| t.last_vehicle_pos.get(&net_id).copied()),
            });
        }
        if pos[0].abs() > crate::security::MAX_WORLD_XY
            || pos[1].abs() > crate::security::MAX_WORLD_XY
            || pos[2] < crate::security::MIN_WORLD_Z
            || pos[2] > crate::security::MAX_WORLD_Z
        {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: format!("out-of-world vehicle position {pos:?}"),
                snapback_pos: self
                    .players
                    .get(&player_id)
                    .and_then(|t| t.last_vehicle_pos.get(&net_id).copied()),
            });
        }
        let speed_sq =
            f64::from(vel[0]).powi(2) + f64::from(vel[1]).powi(2) + f64::from(vel[2]).powi(2);
        let max_v = f64::from(max_speed_mps);
        if speed_sq > max_v * max_v {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::MovementSpeed,
                action: self.policy.action_for(AntiCheatRule::MovementSpeed),
                detail: format!(
                    "vehicle velocity {:.1}m/s exceeds cap {:.1}m/s",
                    speed_sq.sqrt(),
                    max_v
                ),
                snapback_pos: self
                    .players
                    .get(&player_id)
                    .and_then(|t| t.last_vehicle_pos.get(&net_id).copied()),
            });
        }
        let track = self.players.entry(player_id).or_default();
        if let Some(&prev) = track.last_vehicle_pos.get(&net_id) {
            let dt = if dt_s.is_finite() {
                dt_s.clamp(0.016, 10.0)
            } else {
                0.016
            };
            let dx = f64::from(pos[0]) - f64::from(prev[0]);
            let dy = f64::from(pos[1]) - f64::from(prev[1]);
            let dz = f64::from(pos[2]) - f64::from(prev[2]);
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();
            let max_step = f64::from(jitter_allowance_m) + max_v * f64::from(dt);
            if dist > max_step {
                return Err(AntiCheatFinding {
                    player_id,
                    rule: AntiCheatRule::Teleport,
                    action: self.policy.action_for(AntiCheatRule::Teleport),
                    detail: format!(
                        "vehicle warp {:.1}m in {:.3}s (max {:.1}m)",
                        dist, dt, max_step
                    ),
                    snapback_pos: Some(prev),
                });
            }
        }
        if track.last_vehicle_pos.len() >= 16 && !track.last_vehicle_pos.contains_key(&net_id) {
            track.last_vehicle_pos.clear();
        }
        track.last_vehicle_pos.insert(net_id, pos);
        Ok(())
    }

    /// Records server-authoritative damage applied to `player_id` for godmode discrepancy scoring.
    pub fn record_expected_damage(&mut self, player_id: PlayerId, damage: u16) {
        let track = self.players.entry(player_id).or_default();
        track.expected_damage_unaccounted = track
            .expected_damage_unaccounted
            .saturating_add(u32::from(damage));
        if let Some(ceil) = track.authorized_health_ceiling {
            track.authorized_health_ceiling = Some(ceil.saturating_sub(damage));
        } else if let Some(last_hp) = track.last_observed_health {
            track.authorized_health_ceiling = Some(last_hp.saturating_sub(damage));
        }
    }

    /// Records a server-authorized heal, revive, or health reset so subsequent legitimate
    /// damage is measured cleanly from `new_health`.
    pub fn record_authorized_heal(&mut self, player_id: PlayerId, new_health: u16) {
        let track = self.players.entry(player_id).or_default();
        track.authorized_health_ceiling = Some(new_health);
        track.min_observed_health_since_heal = Some(new_health);
        track.last_observed_health = Some(new_health);
        track.max_authorized_health = track.max_authorized_health.max(new_health);
        track.expected_damage_unaccounted = 0;
        track.unauthorized_heal_accum = 0;
    }

    /// Reports the client's observed health and checks for godmode damage-vs-health discrepancy,
    /// impossible super-health values, and repeated unauthorized self-heals.
    ///
    /// Tracks `min_observed_health_since_heal` so a cheater oscillating reported HP
    /// (`200 -> 100 -> 200 -> 100`) without a server-authorized heal cannot drain
    /// `expected_damage_unaccounted`, while honoring `authorized_health_ceiling` (for stale
    /// in-flight low/0 HP packets after a server respawn/heal) and RAGE9 natural regeneration
    /// up to [`NATURAL_REGEN_CAP_HP`] when no combat damage is unaccounted.
    pub fn report_observed_health(
        &mut self,
        player_id: PlayerId,
        observed_health: u16,
    ) -> Result<(), AntiCheatFinding> {
        if observed_health > MAX_LEGITIMATE_HEALTH {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Godmode,
                action: self.policy.action_for(AntiCheatRule::Godmode),
                detail: format!(
                    "impossible health value {} exceeds max {}",
                    observed_health, MAX_LEGITIMATE_HEALTH
                ),
                snapback_pos: None,
            });
        }
        let track = self.players.entry(player_id).or_default();
        let regen_cap_hp = if track.max_authorized_health > RAGE9_MAX_BASE_HEALTH_HP {
            LEGACY_NATURAL_REGEN_CAP_HP
        } else {
            NATURAL_REGEN_CAP_HP
        };
        if let Some(prev_hp) = track.last_observed_health
            && observed_health > prev_hp
        {
            let natural_regen =
                track.expected_damage_unaccounted == 0 && observed_health <= regen_cap_hp;
            let authorized_ceiling = track.authorized_health_ceiling.unwrap_or(0);
            if !natural_regen {
                let baseline = prev_hp.max(authorized_ceiling);
                if observed_health > baseline {
                    track.unauthorized_heal_accum = track
                        .unauthorized_heal_accum
                        .saturating_add(u32::from(observed_health - baseline));
                }
            }
            // Advance `min_observed_health_since_heal` when converging back up to an authorized
            // ceiling OR during natural regeneration (<= regen_cap_hp with zero unaccounted
            // combat damage), so subsequent legitimate PvP damage from the regenerated HP is
            // credited accurately (`SEC-HIGH-04`).
            if track.expected_damage_unaccounted == 0
                && (observed_health <= authorized_ceiling || natural_regen)
                && track
                    .min_observed_health_since_heal
                    .is_some_and(|m| observed_health > m)
            {
                track.min_observed_health_since_heal = Some(observed_health);
            }
        }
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

        if observed_health > 0
            && (track.expected_damage_unaccounted >= self.policy.godmode_damage_threshold
                || track.unauthorized_heal_accum >= self.policy.godmode_damage_threshold)
        {
            let unaccounted = track.expected_damage_unaccounted;
            let unauth_heal = track.unauthorized_heal_accum;
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Godmode,
                action: self.policy.action_for(AntiCheatRule::Godmode),
                detail: format!(
                    "godmode discrepancy: {} expected damage unaccounted, {} unauthorized heal while health={}",
                    unaccounted, unauth_heal, observed_health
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

    /// Identities whose slot hold has not expired yet.
    pub fn active_holders(&self, now: Instant) -> impl Iterator<Item = &str> + '_ {
        self.holds
            .iter()
            .filter(move |&(_, &exp)| now < exp)
            .map(|(id, _)| id.as_str())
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
    fn boot_lift_is_checked_even_when_only_v2_is_enabled() {
        let mut ac = AntiCheatEngine::default();
        let spawn = americasm_proto::BOOT_SPAWN_POS;
        let below = [spawn[0], spawn[1], spawn[2] - 60.0];
        let start = Instant::now();
        let mut sample = |pos, ms| {
            ac.validate_movement(
                PlayerId(1),
                pos,
                MovementMode::OnFoot,
                40,
                false,
                start + Duration::from_millis(ms),
            )
        };
        sample(below, 0).unwrap();
        sample(spawn, 100).expect("initial recovery");
        assert!(sample([spawn[0] + 200.0, spawn[1], spawn[2]], 200).is_err());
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
    fn stale_samples_from_before_a_server_teleport_are_not_a_speed_violation() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(2);
        let t0 = Instant::now();
        let old = [-5_349.0, 3_492.5, 66.8];
        let target = [-5_352.0, 3_477.2, 66.7];
        for i in 0..10u64 {
            let t = t0 + Duration::from_millis(i * 100);
            ac.validate_movement(pid, old, MovementMode::OnFoot, 60, false, t)
                .expect("standing still");
        }
        // The server moves the player 15.6 m. Packets sent before the client applied it
        // still carry the old position.
        let t_tp = t0 + Duration::from_millis(1_000);
        ac.grant_teleport_grace(pid, target, t_tp, DEFAULT_TELEPORT_GRACE);
        for (ms, pos) in [(16u64, old), (60, [-5_349.1, 3_492.4, 66.8])] {
            let t = t_tp + Duration::from_millis(ms);
            ac.validate_movement(pid, pos, MovementMode::OnFoot, 80, false, t)
                .expect("a stale pre-teleport sample must not snap the player back");
        }
        let t_arrive = t_tp + Duration::from_millis(120);
        ac.validate_movement(pid, target, MovementMode::OnFoot, 80, false, t_arrive)
            .expect("arrival at the teleport target");
        // Stale samples never moved the anchor: a real jump later is still caught.
        let t_cheat = t_tp + DEFAULT_TELEPORT_GRACE + Duration::from_millis(200);
        ac.validate_movement(
            pid,
            [-4_352.0, 3_477.2, 66.7],
            MovementMode::OnFoot,
            80,
            false,
            t_cheat,
        )
        .expect_err("a 1,000 m jump after the teleport is flagged");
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
        assert_eq!(finding.action, AntiCheatAction::Log);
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

    /// SYNC-RB-04: server-verified seat entry switches immediately to `GroundVehicle` (eliminating
    /// the 2 s on-foot rubberband when driving off), while vehicle exit keeps `SEAT_ENVELOPE_GRACE`
    /// (`2 s`) so bailing out at speed is never judged by the on-foot envelope.
    #[test]
    fn sync_rb_04_seat_entry_immediate_vehicle_envelope_exit_keeps_2s_grace() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(7);
        let car = NetEntityId(42);
        let t0 = Instant::now();

        assert_eq!(
            ac.movement_mode_for_seat(pid, None, t0),
            MovementMode::OnFoot
        );
        // Server-verified seat entry -> immediate GroundVehicle!
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(
            ac.movement_mode_for_seat(pid, Some(car), t1),
            MovementMode::GroundVehicle,
            "server-verified seat entry must grant vehicle envelope immediately (SYNC-RB-04)"
        );

        // Exiting the vehicle keeps GroundVehicle strictly during SEAT_ENVELOPE_GRACE (2 s).
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(
            ac.movement_mode_for_seat(pid, None, t2),
            MovementMode::GroundVehicle,
            "leaving a vehicle keeps the vehicle envelope during the 2 s exit grace window"
        );
        assert_eq!(
            ac.movement_mode_for_seat(
                pid,
                None,
                t2 + SEAT_ENVELOPE_GRACE - Duration::from_millis(10)
            ),
            MovementMode::GroundVehicle
        );
        assert_eq!(
            ac.movement_mode_for_seat(
                pid,
                None,
                t2 + SEAT_ENVELOPE_GRACE + Duration::from_millis(1)
            ),
            MovementMode::OnFoot,
            "exit grace must expire to OnFoot after 2 s"
        );
    }

    #[test]
    fn default_policy_logs_only_and_multi_token_teleports_handle_chained_warps() {
        let def = AntiCheatPolicy::default();
        assert_eq!(def.movement_speed, AntiCheatAction::Log);
        assert_eq!(def.movement_acceleration, AntiCheatAction::Log);
        assert_eq!(def.teleport, AntiCheatAction::Log);
        assert_eq!(def.fire_rate, AntiCheatAction::Log);
        assert_eq!(def.weapon_range, AntiCheatAction::Log);
        assert_eq!(def.godmode, AntiCheatAction::Log);
        assert_eq!(def.entity_spam, AntiCheatAction::Log);

        // Configure strict Snapback enforcement to verify multi-token teleports avoid false flags!
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy {
            teleport: AntiCheatAction::Snapback,
            movement_speed: AntiCheatAction::Snapback,
            ..AntiCheatPolicy::default()
        });
        let pid = PlayerId(11);
        let t0 = Instant::now();
        ac.validate_movement(pid, [0.0, 0.0, 10.0], MovementMode::OnFoot, 40, false, t0)
            .unwrap();

        // Chained script teleports A -> B -> C with staggered durations.
        let pos_a = [1_000.0, 0.0, 20.0];
        let pos_b = [2_500.0, -500.0, 35.0];
        let pos_c = [-1_800.0, 3_200.0, 80.0];
        ac.issue_teleport_token(
            pid,
            pos_a,
            t0 + Duration::from_millis(50),
            Duration::from_secs(5),
        );
        ac.issue_teleport_token(
            pid,
            pos_b,
            t0 + Duration::from_millis(100),
            Duration::from_secs(5),
        );
        ac.issue_teleport_token(
            pid,
            pos_c,
            t0 + Duration::from_millis(150),
            Duration::from_secs(5),
        );
        assert_eq!(
            ac.pending_teleport_tokens(pid, t0 + Duration::from_millis(200)),
            3
        );

        // Arrive within 30 m of A (offset 20 m), then within 30 m of B (offset 15 m), then C.
        assert!(
            ac.validate_movement(
                pid,
                [1_020.0, 0.0, 20.0],
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_millis(2_000),
            )
            .is_ok()
        );
        assert_eq!(
            ac.pending_teleport_tokens(pid, t0 + Duration::from_millis(2_000)),
            2
        );

        assert!(
            ac.validate_movement(
                pid,
                [2_515.0, -500.0, 35.0],
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_millis(2_500),
            )
            .is_ok()
        );
        assert_eq!(
            ac.pending_teleport_tokens(pid, t0 + Duration::from_millis(2_500)),
            1
        );

        assert!(
            ac.validate_movement(
                pid,
                [-1_800.0, 3_210.0, 80.0],
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_millis(3_000),
            )
            .is_ok()
        );
        assert_eq!(
            ac.pending_teleport_tokens(pid, t0 + Duration::from_millis(3_000)),
            0
        );

        // Unauthorized warp after all tokens consumed & grace expired -> caught with Snapback!
        let err = ac
            .validate_movement(
                pid,
                [4_000.0, 4_000.0, 80.0],
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_secs(6),
            )
            .expect_err("unauthorized warp after tokens consumed must be flagged");
        assert_eq!(err.rule, AntiCheatRule::Teleport);
        assert_eq!(err.action, AntiCheatAction::Snapback);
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

    #[test]
    fn rage9_transit_archetype_keys_replace_legacy_32bit_hashes() {
        // Verified against RAGE9 MurmurHash3_x64_128 (seed 0, low 64 bits) catalog anchors.
        assert_eq!(rage9_archetype_hash("cs_bush"), 0x9395_3B7A_0799_9C07);
        assert_eq!(rage9_archetype_hash("CS_BUSH"), 0x9395_3B7A_0799_9C07);
        assert_eq!(rage9_archetype_hash("sultan"), 0x17E4_7FD6_41C9_4862);
        assert_eq!(RAGE9_TRANSIT_TAXI_KEY, 0xCEC5_7DF0_02DA_455C);
        assert_eq!(RAGE9_TRANSIT_BUS_KEY, 0x5F82_7F99_3AA0_1E18);
        assert_eq!(RAGE9_TRANSIT_METROTRAIN_KEY, 0x28FC_B2ED_F66D_238C);

        // Genuine RAGE9 transit keys are accepted; legacy 32-bit hashes & non-transit models are rejected.
        assert!(is_ambient_transit_vehicle_model(RAGE9_TRANSIT_TAXI_KEY));
        assert!(is_ambient_transit_vehicle_model(RAGE9_TRANSIT_BUS_KEY));
        assert!(is_ambient_transit_vehicle_model(RAGE9_TRANSIT_TRAM_KEY));
        assert!(!is_ambient_transit_vehicle_model(0xC703_DB5F));
        assert!(!is_ambient_transit_vehicle_model(0xD577_C962));
        assert!(!is_ambient_transit_vehicle_model(rage9_archetype_hash(
            "sultan"
        )));
    }

    #[test]
    fn rage9_natural_regen_cap_50hp_catches_100hp_self_heal_cheat() {
        assert_eq!(NATURAL_REGEN_CAP_HP, 50);
        assert_eq!(RAGE9_MAX_BASE_HEALTH_HP, 100);
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy::default());

        // Legitimate RAGE9 player on 0..=100 HP scale regenerating up to 50 HP -> 0 FP.
        let legit = PlayerId(40);
        assert!(ac.report_observed_health(legit, 100).is_ok());
        assert!(ac.report_observed_health(legit, 20).is_ok());
        assert!(ac.report_observed_health(legit, 50).is_ok());

        // Cheater on RAGE9 0..=100 HP scale repeatedly self-healing 10 -> 100 HP without server heal
        // is caught once unauthorized heal reaches threshold (would have slipped past old 150 HP cap!).
        let cheater = PlayerId(41);
        assert!(ac.report_observed_health(cheater, 100).is_ok());
        assert!(ac.report_observed_health(cheater, 10).is_ok());
        assert!(ac.report_observed_health(cheater, 100).is_ok()); // +90 unauth heal
        assert!(ac.report_observed_health(cheater, 10).is_ok());
        let err = ac
            .report_observed_health(cheater, 100) // +180 unauth heal >= 150
            .expect_err("RAGE9 10 -> 100 unauthorized self-heal must be caught");
        assert_eq!(err.rule, AntiCheatRule::Godmode);
    }

    #[test]
    fn data_driven_vehicle_speed_envelope_table_enforces_class_caps_with_safe_fallback() {
        let bus = RAGE9_TRANSIT_BUS_KEY;
        let sultan = rage9_archetype_hash("sultan");
        let cheetah = rage9_archetype_hash("cheetah");
        let custom_mod = 0xDEAD_BEEF_CAFE_0001u64;

        assert_eq!(vehicle_speed_class(bus), Some(VehicleSpeedClass::Transit));
        assert_eq!(vehicle_speed_class(sultan), Some(VehicleSpeedClass::Sedan));
        assert_eq!(
            vehicle_speed_class(cheetah),
            Some(VehicleSpeedClass::Supercar)
        );
        assert_eq!(vehicle_speed_class(custom_mod), None);
        assert_eq!(
            vehicle_speed_envelope(custom_mod),
            MovementMode::GroundVehicle.envelope()
        );
        assert!(
            vehicle_speed_envelope(bus).max_speed_mps
                < vehicle_speed_envelope(sultan).max_speed_mps
        );
        assert!(
            vehicle_speed_envelope(sultan).max_speed_mps
                < vehicle_speed_envelope(cheetah).max_speed_mps
        );

        let mut ac = AntiCheatEngine::new(AntiCheatPolicy::default());
        let pid = PlayerId(55);
        // 70 m/s is impossible for a transit bus (cap 50 m/s), but valid for a Sultan (cap 80 m/s).
        let err = ac
            .validate_vehicle_state_for_model(
                pid,
                NetEntityId(10),
                bus,
                [0.0, 0.0, 10.0],
                [70.0, 0.0, 0.0],
                0.05,
                true,
                false,
            )
            .expect_err("70 m/s bus must exceed Transit speed envelope");
        assert_eq!(err.rule, AntiCheatRule::MovementSpeed);

        assert!(
            ac.validate_vehicle_state_for_model(
                pid,
                NetEntityId(11),
                sultan,
                [0.0, 0.0, 10.0],
                [70.0, 0.0, 0.0],
                0.05,
                true,
                false,
            )
            .is_ok()
        );
        // Unknown/modded vehicle safely uses generic GroundVehicle cap (150 m/s).
        assert!(
            ac.validate_vehicle_state_for_model(
                pid,
                NetEntityId(12),
                custom_mod,
                [0.0, 0.0, 10.0],
                [120.0, 0.0, 0.0],
                0.05,
                true,
                false,
            )
            .is_ok()
        );
    }

    #[test]
    fn p1_4_teleport_token_rejects_arbitrary_off_target_warp_and_clears_grace_on_consume() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy::default());
        let pid = PlayerId(71);
        let t0 = Instant::now();
        let start = [0.0, 0.0, 10.0];
        let authorized_dest = [500.0, 0.0, 10.0];
        let cheat_dest = [0.0, 900.0, 10.0];

        assert!(
            ac.validate_movement(pid, start, MovementMode::OnFoot, 40, false, t0)
                .is_ok()
        );
        ac.issue_teleport_token(
            pid,
            authorized_dest,
            t0 + Duration::from_millis(50),
            Duration::from_secs(5),
        );

        // Warping to an unrelated coordinate while a TeleportToken is pending MUST be rejected!
        let err = ac
            .validate_movement(
                pid,
                cheat_dest,
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_millis(100),
            )
            .expect_err("off-target warp must not bypass 30 m TeleportToken radius");
        assert_eq!(err.rule, AntiCheatRule::Teleport);

        // Arriving at the authorized destination consumes the token cleanly.
        assert!(
            ac.validate_movement(
                pid,
                [502.0, 0.0, 10.0],
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_millis(150),
            )
            .is_ok()
        );

        // A second arbitrary warp right after consuming the token MUST also be rejected!
        let err2 = ac
            .validate_movement(
                pid,
                [1200.0, 0.0, 10.0],
                MovementMode::OnFoot,
                40,
                false,
                t0 + Duration::from_millis(200),
            )
            .expect_err("post-consume arbitrary warp must be rejected");
        assert_eq!(err2.rule, AntiCheatRule::Teleport);
    }

    #[test]
    fn p1_5_untrusted_client_health_report_cannot_raise_natural_regen_cap() {
        let mut ac = AntiCheatEngine::new(AntiCheatPolicy::default());
        let pid = PlayerId(72);

        // Establish baseline RAGE9 health (100 HP) and attempt to poison max_observed_health with 101 HP.
        assert!(ac.report_observed_health(pid, 100).is_ok());
        assert!(ac.report_observed_health(pid, 101).is_ok());
        // Drop to 40 HP then repeatedly self-heal to 100 HP (> 50 HP NATURAL_REGEN_CAP_HP).
        // Under the bug, 101 HP raised regen_cap_hp to 150 HP so 40 -> 100 accumulated 0 unauthorized heal!
        let mut flagged = false;
        for _ in 0..5 {
            assert!(ac.report_observed_health(pid, 40).is_ok());
            if let Err(finding) = ac.report_observed_health(pid, 100) {
                assert_eq!(finding.rule, AntiCheatRule::Godmode);
                flagged = true;
                break;
            }
        }
        assert!(
            flagged,
            "untrusted client 101 HP report must NOT raise natural regen cap above 50 HP"
        );
    }
}

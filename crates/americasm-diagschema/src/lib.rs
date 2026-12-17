//! One shared, versioned vocabulary for AmericasM diagnostics.
//!
//! The recorder (`americasm-diagrun`, inside the game and server) and the analyser
//! (`tools/am-diag`) used to spell the same measurement differently (`left_foot_pos` vs
//! `left_foot_position`, `instance_id` vs `instance`, ...). The analyser then found nothing and
//! reported a clean run. This crate is the single place where a measurement gets its name:
//!
//! * [`Field`] names one measurement: its preferred spelling, every older spelling that is still
//!   read, the events it appears on, its type and what kind of evidence it is.
//! * [`passthrough`] lists recorder fields that are known but not analysed, so a compatibility
//!   test can fail on any field that is in neither list (a new recorder field nobody mapped).
//! * [`Verdict`] is the result vocabulary. Missing measurements are never a pass.
//! * [`STAGES`] is the 24-step sync chain and [`CATEGORIES`] the root-cause categories, shared
//!   by every tool that attributes an incident.
//!
//! No dependencies: the recorder can use the constants without cost. Bump
//! [`RECORD_SCHEMA_VERSION`] when a field changes meaning; adding a field or a spelling does not
//! need a bump.

#![forbid(unsafe_code)]

/// Record schema written into `manifest.json` as `record_schema` by recorders that know it.
/// Bundles without the key are version 1 (recorders up to 3.3.1-diag.1).
pub const RECORD_SCHEMA: &str = "americasm.diag.record/2";
/// Numeric form of [`RECORD_SCHEMA`].
pub const RECORD_SCHEMA_VERSION: u32 = 2;
/// Oldest record schema the analyser can still read (through the spellings in [`FIELDS`]).
pub const OLDEST_READABLE_VERSION: u32 = 1;

/// Parses `americasm.diag.record/<n>` (or a bare number) into its version.
pub fn parse_record_schema(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    raw.strip_prefix("americasm.diag.record/")
        .unwrap_or(raw)
        .parse()
        .ok()
}

/// Outcome of one check or a whole run. Ordered from best to worst for aggregation; see
/// [`Verdict::combine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verdict {
    /// Measured with enough evidence and within limits.
    Pass,
    /// Some evidence, but not enough to call it either way (for example foot positions without
    /// any contact information, too few samples, or only estimated evidence for a failure).
    Inconclusive,
    /// The measurements the check needs were not recorded at all.
    MissingData,
    /// The data is in a format or schema version this analyser cannot read.
    Unsupported,
    /// Measured with enough evidence and outside limits.
    Fail,
    /// The recording itself is not evidence (creator, loading screen, recorder marked it
    /// invalid, no records). Nothing else in it should be trusted.
    InvalidSession,
}

impl Verdict {
    pub const ALL: [Self; 6] = [
        Self::Pass,
        Self::Fail,
        Self::Inconclusive,
        Self::MissingData,
        Self::Unsupported,
        Self::InvalidSession,
    ];

    /// Stable JSON spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Inconclusive => "INCONCLUSIVE",
            Self::MissingData => "MISSING_DATA",
            Self::Unsupported => "UNSUPPORTED",
            Self::InvalidSession => "INVALID_SESSION",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let n = raw.trim().to_ascii_uppercase().replace([' ', '-'], "_");
        Self::ALL.into_iter().find(|v| v.as_str() == n)
    }

    /// Process exit code for command-line tools. 0 is the only success.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Pass => 0,
            Self::Fail => 4,
            Self::Inconclusive => 5,
            Self::MissingData => 6,
            Self::Unsupported => 7,
            Self::InvalidSession => 8,
        }
    }

    /// Aggregates check results into a run result. An invalid session wins over everything; a
    /// real failure wins over missing data elsewhere; any gap keeps the run from passing.
    pub fn combine(self, other: Self) -> Self {
        fn rank(v: Verdict) -> u8 {
            match v {
                Verdict::Pass => 0,
                Verdict::Inconclusive => 1,
                Verdict::MissingData => 2,
                Verdict::Unsupported => 3,
                Verdict::Fail => 4,
                Verdict::InvalidSession => 5,
            }
        }
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }

    /// Folds many results; an empty set is [`Verdict::MissingData`], never a pass.
    pub fn all(items: impl IntoIterator<Item = Self>) -> Self {
        items
            .into_iter()
            .reduce(Self::combine)
            .unwrap_or(Self::MissingData)
    }
}

/// How a value was obtained. Only `Measured` evidence can confirm a failure on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Evidence {
    /// Read from the engine or the wire as it happened.
    Measured,
    /// Inferred by the recorder (heuristic contact, estimated server time, ...).
    Estimated,
    /// Computed from other measured values on the same record (errors, speeds from vectors).
    Derived,
    /// Copied by the analyser from an exactly matching neighbouring record.
    Joined,
    /// Who/when/where keys: ids, sequence numbers, clocks.
    Identity,
}

impl Evidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Estimated => "estimated",
            Self::Derived => "derived",
            Self::Joined => "joined",
            Self::Identity => "identity",
        }
    }
}

/// JSON shape of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Three finite numbers.
    Vec3,
    Bool,
    Number,
    Integer,
    Text,
    TextList,
    Object,
}

/// One measurement and every spelling it has had.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// Stable concept id used in reports (`feet.left.pos`).
    pub id: &'static str,
    /// Accepted spellings, preferred first. The recorder should write `spellings[0]`; the
    /// analyser reads the first one present. Never add a spelling that means something else
    /// (a native seat index is not a physical seat; a contact estimate is not a contact).
    pub spellings: &'static [&'static str],
    /// Events this field is defined on (`*` = any).
    pub events: &'static [&'static str],
    pub kind: Kind,
    pub evidence: Evidence,
    /// Unit, empty when none.
    pub unit: &'static str,
    pub doc: &'static str,
}

impl Field {
    /// The spelling a recorder should write.
    pub fn name(&self) -> &'static str {
        self.spellings[0]
    }

    /// Whether `key` is one of this field's spellings.
    pub fn spelled(&self, key: &str) -> bool {
        self.spellings.contains(&key)
    }

    /// Whether the field is defined on `event`.
    pub fn on(&self, event: &str) -> bool {
        self.events.iter().any(|e| *e == "*" || *e == event)
    }
}

/// Body events: the per-tick comparison of a remote copy with its network target.
pub const BODY_EVENTS: &[&str] = &[
    "sync.remote.body",
    "body",
    "sync.vehicle.body",
    "vehicle.body",
];
/// Ped body events only.
pub const PED_BODY_EVENTS: &[&str] = &["sync.remote.body", "body"];
/// Foot sample events.
pub const FEET_EVENTS: &[&str] = &["sync.remote.feet", "sync.local.feet", "sync.remote.body"];
/// Interpolation decision events.
pub const INTERP_EVENTS: &[&str] = &["sync.remote.interpolate", "interp"];
/// Vehicle body events.
pub const VEHICLE_BODY_EVENTS: &[&str] = &["vehicle.body", "sync.vehicle.body"];
/// Lifecycle events (`entity.<what>`).
pub const LIFECYCLE_EVENTS: &[&str] = &[
    "entity.discovered",
    "entity.registered",
    "entity.spawn_requested",
    "entity.spawned",
    "entity.adopted",
    "entity.scope_enter",
    "entity.scope_leave",
    "entity.owner_changed",
    "entity.despawn_requested",
    "entity.destroyed",
    "entity.recreated",
    "entity.orphaned",
    "entity.ghost",
];

macro_rules! field {
    ($name:ident, $id:literal, [$($sp:literal),+], $events:expr, $kind:ident, $ev:ident, $unit:literal, $doc:literal) => {
        #[doc = $doc]
        pub const $name: Field = Field {
            id: $id,
            spellings: &[$($sp),+],
            events: $events,
            kind: Kind::$kind,
            evidence: Evidence::$ev,
            unit: $unit,
            doc: $doc,
        };
    };
}

/// Analysed fields. Each constant documents why its spellings are equivalent.
pub mod f {
    use super::*;

    // Identity.
    field!(
        INSTANCE,
        "identity.instance",
        ["instance_id", "instance"],
        &["*"],
        Integer,
        Identity,
        "",
        "Recorder-assigned id of one engine instance (positive). Never an engine address. `instance` is the 3.3.1 analyser spelling."
    );
    field!(
        GENERATION,
        "identity.generation",
        ["generation"],
        &["*"],
        Integer,
        Identity,
        "",
        "Net id generation; a reused net id gets a new generation."
    );
    field!(
        SEQUENCE,
        "identity.sequence",
        ["sequence"],
        &["*"],
        Integer,
        Identity,
        "",
        "Sender sequence number. Caution (recorder <= c225bdd1): on receiver records the compact snapshot decode overwrites it with the server tick, and `sync.local.sample` writes 0 because seq is stamped at send. Do not join sender and receiver records on it without the server publish bridge."
    );
    field!(
        SOURCE_TICK,
        "identity.source_tick",
        ["source_tick"],
        &["*"],
        Integer,
        Identity,
        "",
        "Sender simulation tick."
    );
    field!(
        SERVER_TICK,
        "identity.server_tick",
        ["server_tick"],
        &["*"],
        Integer,
        Identity,
        "",
        "Server simulation tick of the state. The server publish record is the exact bridge between a sender `sequence` and this tick."
    );

    // Feet.
    field!(
        LEFT_FOOT_POS,
        "feet.left.pos",
        ["left_foot_pos", "left_foot_position"],
        FEET_EVENTS,
        Vec3,
        Measured,
        "m",
        "World position of the left foot bone. Position alone never establishes contact."
    );
    field!(
        RIGHT_FOOT_POS,
        "feet.right.pos",
        ["right_foot_pos", "right_foot_position"],
        FEET_EVENTS,
        Vec3,
        Measured,
        "m",
        "World position of the right foot bone. Position alone never establishes contact."
    );
    field!(
        LEFT_CONTACT,
        "feet.left.contact",
        ["left_contact", "left_foot_contact"],
        FEET_EVENTS,
        Bool,
        Measured,
        "",
        "Native ground contact flag of the left foot. false, null and absent are different: only a boolean counts."
    );
    field!(
        RIGHT_CONTACT,
        "feet.right.contact",
        ["right_contact", "right_foot_contact"],
        FEET_EVENTS,
        Bool,
        Measured,
        "",
        "Native ground contact flag of the right foot."
    );
    field!(
        LEFT_CONTACT_EST,
        "feet.left.contact_est",
        ["left_contact_est"],
        FEET_EVENTS,
        Bool,
        Estimated,
        "",
        "Heuristic contact of the left foot when native contact is unavailable. Read with its confidence."
    );
    field!(
        RIGHT_CONTACT_EST,
        "feet.right.contact_est",
        ["right_contact_est"],
        FEET_EVENTS,
        Bool,
        Estimated,
        "",
        "Heuristic contact of the right foot."
    );
    field!(
        LEFT_CONTACT_CONF,
        "feet.left.contact_conf",
        ["left_contact_conf"],
        FEET_EVENTS,
        Number,
        Estimated,
        "",
        "Confidence 0..1 in `left_contact_est` (in the estimate, whichever way it went; not a contact probability)."
    );
    field!(
        RIGHT_CONTACT_CONF,
        "feet.right.contact_conf",
        ["right_contact_conf"],
        FEET_EVENTS,
        Number,
        Estimated,
        "",
        "Confidence 0..1 in `right_contact_est`."
    );
    field!(
        LEFT_CONTACT_PROB,
        "feet.left.contact_prob",
        ["left_foot_contact_estimate"],
        FEET_EVENTS,
        Number,
        Estimated,
        "",
        "Deprecated (synthetic bundles of am-diag 3.3.1): probability 0..1 that the left foot touches the ground."
    );
    field!(
        RIGHT_CONTACT_PROB,
        "feet.right.contact_prob",
        ["right_foot_contact_estimate"],
        FEET_EVENTS,
        Number,
        Estimated,
        "",
        "Deprecated: probability 0..1 that the right foot touches the ground."
    );
    field!(
        FOOT_SLIDE,
        "feet.slide_reported",
        ["foot_slide_m"],
        FEET_EVENTS,
        Number,
        Derived,
        "m",
        "Planted-foot drift already computed by the recorder."
    );

    // Motion.
    field!(
        TARGET_POS,
        "motion.target_pos",
        ["target_pos"],
        &["*"],
        Vec3,
        Measured,
        "m",
        "Network target position the copy should be at."
    );
    field!(
        TARGET_VEL,
        "motion.target_vel",
        ["target_vel"],
        BODY_EVENTS,
        Vec3,
        Measured,
        "m/s",
        "Network target velocity vector. When a body row lacks it, the analyser may join `vel` from the exactly matching interpolation row (evidence `joined`)."
    );
    field!(
        INTERP_VEL,
        "motion.interp_vel",
        ["vel"],
        INTERP_EVENTS,
        Vec3,
        Measured,
        "m/s",
        "Velocity of the interpolated network target."
    );
    field!(
        BODY_VEL,
        "motion.body_vel",
        ["body_vel"],
        BODY_EVENTS,
        Vec3,
        Measured,
        "m/s",
        "Engine velocity of the physical body."
    );
    field!(
        NETWORK_SPEED,
        "motion.network_speed",
        ["network_speed_mps", "target_speed_mps", "network_speed"],
        BODY_EVENTS,
        Number,
        Derived,
        "m/s",
        "Speed of the network target. Ped rows write network_speed_mps, vehicle rows target_speed_mps; both are |target velocity|."
    );
    field!(
        ENGINE_SPEED,
        "motion.engine_speed",
        ["engine_speed_mps", "body_speed_mps", "engine_speed"],
        BODY_EVENTS,
        Number,
        Derived,
        "m/s",
        "Speed of the physical body. Ped rows write engine_speed_mps, vehicle rows body_speed_mps; both are |body velocity|."
    );
    field!(
        POSITION_ERROR,
        "motion.position_error",
        ["position_error_m"],
        BODY_EVENTS,
        Number,
        Derived,
        "m",
        "Distance between body and network target."
    );
    field!(
        HEADING_ERROR,
        "motion.heading_error",
        ["heading_error_deg"],
        BODY_EVENTS,
        Number,
        Derived,
        "deg",
        "Signed heading difference body - target."
    );

    // Vehicles and seats.
    field!(
        PHYSICAL_SEAT,
        "seat.physical",
        ["physical_seat"],
        &["*"],
        Integer,
        Measured,
        "",
        "Seat the engine says the ped occupies (protocol convention). A native seat request index (`native_seat`) is not this."
    );
    field!(
        PROTOCOL_SEAT,
        "seat.protocol",
        ["protocol_seat", "authoritative_seat"],
        &["*"],
        Integer,
        Measured,
        "",
        "Seat the server says the ped occupies."
    );

    // Ownership.
    field!(
        OWNER_ID,
        "ownership.owner",
        ["owner_id"],
        &["*"],
        Integer,
        Measured,
        "",
        "Accepted owner. A requested destination (`to`) is not an owner."
    );
    field!(
        OWNERSHIP_EPOCH,
        "ownership.epoch",
        ["ownership_epoch"],
        &["*"],
        Integer,
        Measured,
        "",
        "Accepted ownership epoch. A proposed `new_epoch` is not accepted authority."
    );
}

/// Every analysed field.
pub const FIELDS: &[Field] = &[
    f::INSTANCE,
    f::GENERATION,
    f::SEQUENCE,
    f::SOURCE_TICK,
    f::SERVER_TICK,
    f::LEFT_FOOT_POS,
    f::RIGHT_FOOT_POS,
    f::LEFT_CONTACT,
    f::RIGHT_CONTACT,
    f::LEFT_CONTACT_EST,
    f::RIGHT_CONTACT_EST,
    f::LEFT_CONTACT_CONF,
    f::RIGHT_CONTACT_CONF,
    f::LEFT_CONTACT_PROB,
    f::RIGHT_CONTACT_PROB,
    f::FOOT_SLIDE,
    f::TARGET_POS,
    f::TARGET_VEL,
    f::INTERP_VEL,
    f::BODY_VEL,
    f::NETWORK_SPEED,
    f::ENGINE_SPEED,
    f::POSITION_ERROR,
    f::HEADING_ERROR,
    f::PHYSICAL_SEAT,
    f::PROTOCOL_SEAT,
    f::OWNER_ID,
    f::OWNERSHIP_EPOCH,
];

/// Feet fields for one side: (position, native contact, estimate, confidence, legacy probability).
pub fn feet(side: Side) -> (Field, Field, Field, Field, Field) {
    match side {
        Side::Left => (
            f::LEFT_FOOT_POS,
            f::LEFT_CONTACT,
            f::LEFT_CONTACT_EST,
            f::LEFT_CONTACT_CONF,
            f::LEFT_CONTACT_PROB,
        ),
        Side::Right => (
            f::RIGHT_FOOT_POS,
            f::RIGHT_CONTACT,
            f::RIGHT_CONTACT_EST,
            f::RIGHT_CONTACT_CONF,
            f::RIGHT_CONTACT_PROB,
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub const BOTH: [Self; 2] = [Self::Left, Self::Right];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Finds the analysed field `key` belongs to on `event`.
pub fn lookup(event: &str, key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.spelled(key) && f.on(event))
}

/// Envelope keys every record may carry (docs/DIAG_SCHEMA.md).
pub const ENVELOPE: &[&str] = &[
    "event",
    "mono_us",
    "utc_us",
    "t",
    "rec",
    "frame_id",
    "client_id",
    "stream",
    "entity",
    "entity_type",
    "net_id",
    "unavailable",
    "synthetic",
];

/// Known recorder fields the analyser does not interpret yet. Keyed by event; `*` applies to all.
/// A recorder field in neither this list, [`ENVELOPE`] nor [`FIELDS`] is drift: the
/// compatibility test fails until it is mapped or listed here.
pub fn passthrough(event: &str, key: &str) -> bool {
    PASSTHROUGH
        .iter()
        .any(|(e, keys)| (*e == "*" || event == *e || event.starts_with(e)) && keys.contains(&key))
}

/// See [`passthrough`]. Event keys ending in `.` match as prefixes.
pub const PASSTHROUGH: &[(&str, &[&str])] = &[
    // Entity identity and scope written by every entity record (`Ent::put`).
    (
        "*",
        &[
            "routing_bucket",
            "entity_valid",
            "streamed_in",
            "model_hash",
            "snapshot_id",
            "server_time_ms",
            "reason",
        ],
    ),
    // Pipeline stage poses (`Pose::put` without prefix).
    (
        "sync.",
        &[
            "pos",
            "vel",
            "speed_mps",
            "yaw_rad",
            "rot",
            "target_yaw_rad",
        ],
    ),
    // Stage extras passed by call sites (`stage(.., extra)`).
    ("sync.server.receive", &["from"]),
    ("sync.server.publish", &["observer", "bytes"]),
    ("sync.local.publish", &["bytes"]),
    ("sync.remote.apply", &["command"]),
    (
        "sync.remote.body",
        &[
            "body_after",
            "body_before",
            "body_yaw_rad",
            "target_yaw_rad",
            "cancel_reason",
            "command",
            "command_age_ms",
            "prev_command",
            "renew_reason",
            "correction",
            "forced_write",
            "gait",
            "ground_z",
            "grounded",
            "vertical_vel_mps",
            "move_blend_actual",
            "move_blend_desired",
            "native_accepted",
            "native_executing",
            "position_error_xy_m",
            "position_error_z_m",
            "recovery_attempts",
            "stall_ms",
        ],
    ),
    (
        "sync.remote.feet",
        &[
            "anim_phase",
            "applied_transform_delta",
            "left_foot_vel",
            "right_foot_vel",
            "pelvis_pos",
            "root_motion_delta",
        ],
    ),
    // Synthetic and older bundles put the animation phase on the body row.
    ("sync.remote.body", &["anim_phase"]),
    // Imported QA40 logs (`am-diag import-qa`): the driver's body flags.
    ("sync.remote.body", &["qa_flags"]),
    ("sync.local.sample", &["gait"]),
    (
        "interp",
        &[
            "accepted",
            "alpha",
            "arrival_ms",
            "buffer_depth",
            "clock_offset_ms",
            "clock_offset_uncertainty_ms",
            "extrapolation_m",
            "extrapolation_ms",
            "interp_delay_ms",
            "newest_ms",
            "oldest_ms",
            "rejection",
            "render_ms",
            "sample_age_ms",
            "source_ms",
            "pos",
            "speed_mps",
            "yaw_rad",
        ],
    ),
    (
        "vehicle.body",
        &[
            "ang_vel",
            "body_health",
            "body_pos",
            "body_rot",
            "body_yaw_rad",
            "brake",
            "engine_health",
            "engine_on",
            "gear",
            "handbrake",
            "rpm",
            "steer",
            "target_rot",
            "target_yaw_rad",
            "throttle",
        ],
    ),
    // Action extras (docs/DIAG_SCHEMA.md); the analyser reads the landing fields.
    (
        "action.",
        &[
            "action",
            "action_id",
            "action_type",
            "pos",
            "expected_landing",
            "actual_landing",
            "vertical_mismatch_m",
            "native_result",
            "motion_request",
            "clip",
            "engine_z",
            "net_z",
            "played",
            "seq",
            "vz",
        ],
    ),
    // Ownership request fields: a destination and a proposed epoch, not accepted authority.
    ("ownership.", &["from", "to", "new_epoch"]),
    // `native_seat` is the engine seat request index (protocol seat + 1), not physical occupancy.
    (
        "seat.",
        &["native_seat", "player", "requested_seat", "occupant"],
    ),
    (
        "state",
        &["in_creator", "loading", "world_ready", "connected", "state"],
    ),
    ("marker", &["name", "marker"]),
    ("start", &["level", "role", "run_id", "tag"]),
    ("finish", &["bytes", "dropped", "lines"]),
];

/// Whether `key` on `event` is part of the shared vocabulary.
pub fn known(event: &str, key: &str) -> bool {
    ENVELOPE.contains(&key) || lookup(event, key).is_some() || passthrough(event, key)
}

/// One step of the sync chain from local input to what another player sees.
#[derive(Clone, Copy, Debug)]
pub struct Stage {
    /// 1-based position in the chain.
    pub n: u8,
    pub id: &'static str,
    /// Recorder events that evidence this stage today. Empty = no probe yet (the stage is
    /// reported as not observable, never as healthy).
    pub events: &'static [&'static str],
    pub category: &'static str,
}

/// The 24-step chain. Incidents name the first stage whose evidence diverges.
pub const STAGES: &[Stage] = &[
    Stage {
        n: 1,
        id: "local_input",
        events: &[],
        category: "INPUT",
    },
    Stage {
        n: 2,
        id: "local_engine_state",
        events: &["sync.local.sample"],
        category: "LOCAL_ENGINE",
    },
    Stage {
        n: 3,
        id: "native_animation_state",
        events: &[],
        category: "ANIMATION",
    },
    Stage {
        n: 4,
        id: "captured_player_state",
        events: &["sync.local.sample"],
        category: "STATE_CAPTURE",
    },
    Stage {
        n: 5,
        id: "network_serialization",
        events: &[],
        category: "SERIALIZATION",
    },
    Stage {
        n: 6,
        id: "packet_sent",
        events: &["sync.local.publish"],
        category: "NETWORK",
    },
    Stage {
        n: 7,
        id: "server_received",
        events: &["sync.server.receive"],
        category: "NETWORK",
    },
    Stage {
        n: 8,
        id: "server_validation",
        events: &["sync.server.accept", "sync.server.reject"],
        category: "SERVER_AUTHORITY",
    },
    Stage {
        n: 9,
        id: "server_authority",
        events: &["sync.server.accept"],
        category: "SERVER_AUTHORITY",
    },
    Stage {
        n: 10,
        id: "interest_management",
        events: &[],
        category: "INTEREST_MANAGEMENT",
    },
    Stage {
        n: 11,
        id: "server_publication",
        events: &["sync.server.publish"],
        category: "NETWORK",
    },
    Stage {
        n: 12,
        id: "remote_packet_received",
        events: &["sync.remote.receive"],
        category: "NETWORK",
    },
    Stage {
        n: 13,
        id: "decode",
        events: &["sync.remote.receive"],
        category: "SERIALIZATION",
    },
    Stage {
        n: 14,
        id: "snapshot_buffer",
        events: &["interp"],
        category: "SNAPSHOT_BUFFER",
    },
    Stage {
        n: 15,
        id: "interpolation",
        events: &["sync.remote.interpolate", "interp"],
        category: "INTERPOLATION",
    },
    Stage {
        n: 16,
        id: "prediction_extrapolation",
        events: &["sync.remote.interpolate", "interp"],
        category: "PREDICTION",
    },
    Stage {
        n: 17,
        id: "reconciliation",
        events: &["sync.remote.correction"],
        category: "RECONCILIATION",
    },
    Stage {
        n: 18,
        id: "remote_movement_decision",
        events: &["sync.remote.apply"],
        category: "REMOTE_APPLICATION",
    },
    Stage {
        n: 19,
        id: "native_task_requested",
        events: &["sync.remote.body"],
        category: "NATIVE_TASK",
    },
    Stage {
        n: 20,
        id: "native_task_accepted",
        events: &["sync.remote.body"],
        category: "NATIVE_TASK",
    },
    Stage {
        n: 21,
        id: "native_task_executing",
        events: &["sync.remote.body"],
        category: "NATIVE_TASK",
    },
    Stage {
        n: 22,
        id: "physical_entity_transform",
        events: &["sync.remote.body", "vehicle.body"],
        category: "PHYSICS",
    },
    Stage {
        n: 23,
        id: "skeleton_animation_result",
        events: &["sync.remote.feet"],
        category: "ANIMATION",
    },
    Stage {
        n: 24,
        id: "actual_visible_result",
        events: &[],
        category: "ANIMATION",
    },
];

/// Root-cause categories an incident can be attributed to.
pub const CATEGORIES: &[&str] = &[
    "INPUT",
    "LOCAL_ENGINE",
    "STATE_CAPTURE",
    "SERIALIZATION",
    "NETWORK",
    "SERVER_AUTHORITY",
    "INTEREST_MANAGEMENT",
    "CLOCK_SYNC",
    "SNAPSHOT_BUFFER",
    "INTERPOLATION",
    "PREDICTION",
    "RECONCILIATION",
    "REMOTE_APPLICATION",
    "NATIVE_TASK",
    "MOTION_MATCHING",
    "ANIMATION",
    "PHYSICS",
    "COLLISION",
    "STREAMING",
    "ENTITY_OWNERSHIP",
    "RESOURCE_SCRIPT",
    "DIAGNOSTIC_ERROR",
    "UNKNOWN",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_is_never_pass() {
        assert_eq!(Verdict::all([]), Verdict::MissingData);
        assert_eq!(
            Verdict::all([Verdict::Pass, Verdict::MissingData]),
            Verdict::MissingData
        );
        assert_eq!(
            Verdict::all([Verdict::Pass, Verdict::Inconclusive]),
            Verdict::Inconclusive
        );
        assert_eq!(
            Verdict::all([Verdict::MissingData, Verdict::Fail]),
            Verdict::Fail
        );
        assert_eq!(
            Verdict::all([Verdict::Fail, Verdict::InvalidSession]),
            Verdict::InvalidSession
        );
        assert_eq!(Verdict::all([Verdict::Pass, Verdict::Pass]), Verdict::Pass);
    }

    #[test]
    fn verdict_spelling_round_trips_and_exit_codes_are_distinct() {
        let mut codes: Vec<u8> = Verdict::ALL.iter().map(|v| v.exit_code()).collect();
        for v in Verdict::ALL {
            assert_eq!(Verdict::parse(v.as_str()), Some(v));
        }
        assert_eq!(Verdict::parse("missing data"), Some(Verdict::MissingData));
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), Verdict::ALL.len());
        assert_eq!(Verdict::Pass.exit_code(), 0);
    }

    #[test]
    fn no_spelling_is_shared_by_two_fields_on_one_event() {
        for (i, a) in FIELDS.iter().enumerate() {
            for b in &FIELDS[i + 1..] {
                for s in a.spellings {
                    if b.spelled(s) {
                        let overlap = a.events.iter().any(|e| *e == "*" || b.on(e))
                            || b.events.contains(&"*");
                        assert!(!overlap, "{s} is spelled by both {} and {}", a.id, b.id);
                    }
                }
            }
        }
    }

    #[test]
    fn field_ids_are_unique() {
        let mut ids: Vec<&str> = FIELDS.iter().map(|f| f.id).collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n);
    }

    #[test]
    fn meaning_changes_are_not_aliased() {
        // Codex AM40-DIAG-SCHEMA audit: these must stay separate concepts.
        assert!(lookup("seat.change", "native_seat").is_none());
        assert!(lookup("ownership.begin", "to").is_none());
        assert!(lookup("ownership.begin", "new_epoch").is_none());
        assert!(!f::LEFT_CONTACT.spelled("left_contact_est"));
        assert!(!f::LEFT_CONTACT_EST.spelled("left_foot_contact_estimate"));
    }

    #[test]
    fn recorder_and_analyser_spellings_resolve_to_one_field() {
        assert_eq!(
            lookup("sync.remote.feet", "left_foot_pos").map(|f| f.id),
            lookup("sync.remote.feet", "left_foot_position").map(|f| f.id)
        );
        assert_eq!(
            lookup("vehicle.body", "target_speed_mps").map(|f| f.id),
            Some("motion.network_speed")
        );
        assert_eq!(
            lookup("entity.spawned", "instance_id").map(|f| f.id),
            lookup("entity.spawned", "instance").map(|f| f.id)
        );
    }

    #[test]
    fn stages_are_the_24_step_chain() {
        assert_eq!(STAGES.len(), 24);
        for (i, s) in STAGES.iter().enumerate() {
            assert_eq!(usize::from(s.n), i + 1);
            assert!(CATEGORIES.contains(&s.category), "{}", s.id);
        }
        assert_eq!(
            parse_record_schema(RECORD_SCHEMA),
            Some(RECORD_SCHEMA_VERSION)
        );
        assert_eq!(parse_record_schema("1"), Some(1));
    }
}

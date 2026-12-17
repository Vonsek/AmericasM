//! Typed sync tracing: follow one entity through the whole pipeline
//! (sender engine → publish → server receive/accept/publish → receiver → interpolation →
//! engine command → physical body), plus locomotion, actions, vehicles, ownership, seats and
//! lifecycle. Schema: `docs/DIAGNOSTICS.md` ("Sync trace").
//!
//! Every function returns at once when recording is off; in builds without the `enabled` feature
//! they are empty. Wrap anything that costs something to *compute* (engine reads, allocations) in
//! [`crate::when_on!`] / [`crate::when_traced!`] so it is not evaluated when off:
//!
//! ```ignore
//! americasm_diagrun::when_traced!(ent, {
//!     let after = read_entity_pos(ped);
//!     americasm_diagrun::sync::body(&ent, &Body { body_after: after, ..body });
//! });
//! ```
//!
//! Units are in the field names: `_m` metres, `_mps` m/s, `_rad`/`_deg`, `_ms`/`_us`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::json::Rec;
use crate::{emit, enabled, full};

/// Schema version of the sync trace records (bumped on incompatible changes).
pub const SCHEMA: u32 = 1;

/// Stream names (one `<name>.jsonl` per participant).
pub mod streams {
    /// Pipeline stage records of every entity (`sync.*`), the per-entity timeline.
    pub const TIMELINE: &str = "timeline";
    /// Per-tick remote body vs target, commands, corrections, feet.
    pub const LOCOMOTION: &str = "locomotion";
    /// Interpolation decisions per received sample / render tick.
    pub const INTERPOLATION: &str = "interpolation";
    /// Jump, vault, climb, cover lifecycles.
    pub const ACTIONS: &str = "actions";
    /// Vehicle physical readback and condition.
    pub const VEHICLES: &str = "vehicles";
    /// Lifecycle, ownership, seats, scope.
    pub const ENTITIES: &str = "entities";
    /// Scenario state and markers (validity preconditions).
    pub const SCENARIO: &str = "scenario";
    /// Online detector incidents.
    pub const INCIDENTS: &str = "incidents";
    /// Clock samples for cross-process alignment.
    pub const CLOCK: &str = "clock-sync";
}

/// What kind of entity a record is about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Kind {
    #[default]
    Player,
    Vehicle,
    Npc,
    Prop,
    Object,
    Projectile,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Player => "player",
            Self::Vehicle => "vehicle",
            Self::Npc => "npc",
            Self::Prop => "prop",
            Self::Object => "object",
            Self::Projectile => "projectile",
        }
    }
}

/// Identity of the entity a record is about. `net_id` is the player id for players.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Ent {
    pub kind: Kind,
    pub net_id: u32,
    /// Network generation (respawn / recreate counter), when known.
    pub generation: Option<u32>,
    pub owner: Option<u32>,
    pub bucket: Option<u32>,
    pub epoch: Option<u32>,
    pub model: Option<u64>,
    /// Run-local id of the physical engine instance ([`instance_id`]), never a raw pointer.
    pub instance: Option<u32>,
    pub entity_valid: Option<bool>,
    pub streamed_in: Option<bool>,
}

impl Ent {
    pub fn player(id: u32) -> Self {
        Self {
            kind: Kind::Player,
            net_id: id,
            ..Self::default()
        }
    }

    pub fn vehicle(net_id: u32) -> Self {
        Self {
            kind: Kind::Vehicle,
            net_id,
            ..Self::default()
        }
    }

    pub fn npc(net_id: u32) -> Self {
        Self {
            kind: Kind::Npc,
            net_id,
            ..Self::default()
        }
    }

    /// `player:2`, the key the analyser groups timelines by.
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.net_id)
    }

    pub(crate) fn put(&self, r: &mut Rec) {
        r.str("entity", &self.key())
            .str("entity_type", self.kind.as_str())
            .uint("net_id", u64::from(self.net_id));
        opt_u(r, "generation", self.generation);
        opt_u(r, "owner_id", self.owner);
        opt_u(r, "routing_bucket", self.bucket);
        opt_u(r, "ownership_epoch", self.epoch);
        if let Some(m) = self.model {
            r.str("model_hash", &format!("{m:#x}"));
        }
        opt_u(r, "instance_id", self.instance);
        if let Some(v) = self.entity_valid {
            r.bool("entity_valid", v);
        }
        if let Some(v) = self.streamed_in {
            r.bool("streamed_in", v);
        }
    }
}

/// Where a state came from, for joining records across processes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Src {
    /// The sender's own tick / timestamp for this state (`PlayerState::tick_ms`).
    pub source_tick: Option<u32>,
    /// Sender sequence number (`PlayerState::seq`, packet sequence for vehicles).
    pub seq: Option<u32>,
    pub snapshot: Option<u32>,
    pub server_tick: Option<u32>,
    /// Server timeline time of the state (ms), when known.
    pub server_ms: Option<u64>,
}

impl Src {
    fn put(&self, r: &mut Rec) {
        opt_u(r, "source_tick", self.source_tick);
        opt_u(r, "sequence", self.seq);
        opt_u(r, "snapshot_id", self.snapshot);
        opt_u(r, "server_tick", self.server_tick);
        if let Some(v) = self.server_ms {
            r.uint("server_time_ms", v);
        }
    }
}

/// A position with optional velocity and orientation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pose {
    pub pos: [f32; 3],
    pub vel: Option<[f32; 3]>,
    pub yaw_rad: Option<f32>,
    /// Quaternion `[x,y,z,w]` (vehicles).
    pub rot: Option<[f32; 4]>,
}

impl Pose {
    pub fn at(pos: [f32; 3]) -> Self {
        Self {
            pos,
            ..Self::default()
        }
    }

    fn put(&self, r: &mut Rec, prefix: &str) {
        r.v3(&format!("{prefix}pos"), self.pos);
        if let Some(v) = self.vel {
            r.v3(&format!("{prefix}vel"), v)
                .num(&format!("{prefix}speed_mps"), f64::from(len3(v)));
        }
        if let Some(y) = self.yaw_rad {
            r.num(&format!("{prefix}yaw_rad"), f64::from(y));
        }
        if let Some(q) = self.rot {
            r.raw(&format!("{prefix}rot"), &f4(q));
        }
    }
}

/// Pipeline stages, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Actual local engine state (sender).
    LocalSample,
    /// State submitted to the transport (sender).
    LocalPublish,
    /// Incoming state before validation (server).
    ServerReceive,
    /// Authoritative state after validation (server).
    ServerAccept,
    /// Rejected or corrected by validation (server); give the reason in `extra`.
    ServerReject,
    /// Snapshot sent to one observer (server); put `observer` in `extra`.
    ServerPublish,
    /// Decoded incoming state (receiver).
    RemoteReceive,
    /// Rendering target computed by interpolation (receiver).
    RemoteInterpolate,
    /// Command submitted to the engine (receiver).
    RemoteApply,
    /// Actual physical entity readback (receiver).
    RemoteBody,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalSample => "sync.local.sample",
            Self::LocalPublish => "sync.local.publish",
            Self::ServerReceive => "sync.server.receive",
            Self::ServerAccept => "sync.server.accept",
            Self::ServerReject => "sync.server.reject",
            Self::ServerPublish => "sync.server.publish",
            Self::RemoteReceive => "sync.remote.receive",
            Self::RemoteInterpolate => "sync.remote.interpolate",
            Self::RemoteApply => "sync.remote.apply",
            Self::RemoteBody => "sync.remote.body",
        }
    }

    /// Stages recorded at every occurrence only at full level or for traced entities; the rest
    /// (receive/publish) are recorded whenever recording is on.
    fn per_tick(self) -> bool {
        matches!(
            self,
            Self::LocalSample | Self::RemoteInterpolate | Self::RemoteApply | Self::RemoteBody
        )
    }
}

/// One pipeline stage record on the `timeline` stream. `extra` adds stage-specific fields.
pub fn stage(stage: Stage, e: &Ent, src: &Src, pose: &Pose, extra: impl FnOnce(&mut Rec)) {
    if !enabled() || (stage.per_tick() && !traced(e)) {
        return;
    }
    emit(streams::TIMELINE, stage.as_str(), |r| {
        e.put(r);
        src.put(r);
        pose.put(r, "");
        extra(r);
    });
}

/// Remote body versus its network target for one game tick (`sync.remote.body`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Body<'a> {
    pub target: Pose,
    pub body_before: Option<[f32; 3]>,
    pub body_after: Option<[f32; 3]>,
    pub body_yaw_rad: Option<f32>,
    pub body_vel: Option<[f32; 3]>,
    pub command: Option<&'a str>,
    pub prev_command: Option<&'a str>,
    pub command_age_ms: Option<u32>,
    pub renew_reason: Option<&'a str>,
    pub cancel_reason: Option<&'a str>,
    /// Native task accepted the command (call result), separate from observed execution.
    pub native_accepted: Option<bool>,
    /// The engine shows the commanded motion actually running.
    pub native_executing: Option<bool>,
    pub move_blend_desired: Option<f32>,
    pub move_blend_actual: Option<f32>,
    /// `walk`, `jog`, `sprint`, `crouch`, `strafe`, `idle`, ...
    pub gait: Option<&'a str>,
    /// True when we wrote the transform ourselves this tick (not native motion).
    pub forced_write: Option<bool>,
    pub correction: Option<Correction<'a>>,
    pub stall_ms: Option<u32>,
    pub recovery_attempts: Option<u32>,
    pub grounded: Option<bool>,
    pub ground_z: Option<f32>,
    pub vertical_vel_mps: Option<f32>,
    pub src: Src,
}

/// A position or heading correction applied to a remote body.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Correction<'a> {
    pub vector: [f32; 3],
    pub reason: &'a str,
    /// A teleport-size snap rather than a blend.
    pub hard: bool,
}

/// Records [`Body`] on `locomotion` and as the `sync.remote.body` timeline stage. Position error,
/// heading error and speeds are derived here.
pub fn body(e: &Ent, b: &Body<'_>) {
    if !enabled() {
        return;
    }
    crate::detect::ped(e, b);
    if !traced(e) {
        return;
    }
    let fill = |r: &mut Rec| {
        e.put(r);
        b.src.put(r);
        r.v3("target_pos", b.target.pos);
        if let Some(y) = b.target.yaw_rad {
            r.num("target_yaw_rad", f64::from(y));
        }
        if let Some(v) = b.target.vel {
            r.num("network_speed_mps", f64::from(len3(v)));
        }
        if let Some(p) = b.body_before {
            r.v3("body_before", p);
        }
        if let Some(p) = b.body_after {
            r.v3("body_after", p);
            let d = sub3(p, b.target.pos);
            r.num("position_error_m", f64::from(len3(d)))
                .num(
                    "position_error_xy_m",
                    f64::from((d[0] * d[0] + d[1] * d[1]).sqrt()),
                )
                .num("position_error_z_m", f64::from(d[2]));
        }
        if let Some(y) = b.body_yaw_rad {
            r.num("body_yaw_rad", f64::from(y));
            if let Some(t) = b.target.yaw_rad {
                r.num(
                    "heading_error_deg",
                    f64::from(angle_diff_rad(t, y).to_degrees()),
                );
            }
        }
        if let Some(v) = b.body_vel {
            r.v3("body_vel", v)
                .num("engine_speed_mps", f64::from(len3(v)));
        }
        opt_s(r, "command", b.command);
        opt_s(r, "prev_command", b.prev_command);
        opt_u(r, "command_age_ms", b.command_age_ms);
        opt_s(r, "renew_reason", b.renew_reason);
        opt_s(r, "cancel_reason", b.cancel_reason);
        opt_b(r, "native_accepted", b.native_accepted);
        opt_b(r, "native_executing", b.native_executing);
        opt_f(r, "move_blend_desired", b.move_blend_desired);
        opt_f(r, "move_blend_actual", b.move_blend_actual);
        opt_s(r, "gait", b.gait);
        opt_b(r, "forced_write", b.forced_write);
        if let Some(c) = b.correction {
            r.obj("correction", |o| {
                o.v3("vector", c.vector)
                    .num("magnitude_m", f64::from(len3(c.vector)))
                    .str("reason", c.reason)
                    .bool("hard", c.hard);
            });
        }
        opt_u(r, "stall_ms", b.stall_ms);
        opt_u(r, "recovery_attempts", b.recovery_attempts);
        opt_b(r, "grounded", b.grounded);
        opt_f(r, "ground_z", b.ground_z);
        opt_f(r, "vertical_vel_mps", b.vertical_vel_mps);
    };
    emit(streams::LOCOMOTION, Stage::RemoteBody.as_str(), fill);
}

/// Foot and root motion for one tick. `None` = not measured; `unavailable` names what the engine
/// cannot provide (so "missing" and "not wired yet" are told apart).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Feet<'a> {
    pub left_foot_pos: Option<[f32; 3]>,
    pub right_foot_pos: Option<[f32; 3]>,
    pub left_foot_vel: Option<[f32; 3]>,
    pub right_foot_vel: Option<[f32; 3]>,
    /// Native contact flags.
    pub left_contact: Option<bool>,
    pub right_contact: Option<bool>,
    /// Estimated contact (when native is unavailable) and its confidence 0..1.
    pub left_contact_est: Option<(bool, f32)>,
    pub right_contact_est: Option<(bool, f32)>,
    pub pelvis_pos: Option<[f32; 3]>,
    pub anim_phase: Option<f32>,
    pub root_motion_delta: Option<[f32; 3]>,
    pub applied_transform_delta: Option<[f32; 3]>,
    pub unavailable: &'a [&'a str],
}

pub fn feet(e: &Ent, f: &Feet<'_>) {
    if !enabled() || !traced(e) {
        return;
    }
    emit(streams::LOCOMOTION, "sync.remote.feet", |r| {
        e.put(r);
        opt_v(r, "left_foot_pos", f.left_foot_pos);
        opt_v(r, "right_foot_pos", f.right_foot_pos);
        opt_v(r, "left_foot_vel", f.left_foot_vel);
        opt_v(r, "right_foot_vel", f.right_foot_vel);
        opt_b(r, "left_contact", f.left_contact);
        opt_b(r, "right_contact", f.right_contact);
        if let Some((c, conf)) = f.left_contact_est {
            r.bool("left_contact_est", c)
                .num("left_contact_conf", f64::from(conf));
        }
        if let Some((c, conf)) = f.right_contact_est {
            r.bool("right_contact_est", c)
                .num("right_contact_conf", f64::from(conf));
        }
        opt_v(r, "pelvis_pos", f.pelvis_pos);
        opt_f(r, "anim_phase", f.anim_phase);
        opt_v(r, "root_motion_delta", f.root_motion_delta);
        opt_v(r, "applied_transform_delta", f.applied_transform_delta);
        r.strs("unavailable", f.unavailable.iter().copied());
    });
}

/// One interpolation decision for a received sample or render tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Interp<'a> {
    pub source_ms: Option<u64>,
    pub arrival_ms: Option<u64>,
    pub clock_offset_ms: Option<f32>,
    pub clock_offset_uncertainty_ms: Option<f32>,
    pub sample_age_ms: Option<f32>,
    pub interp_delay_ms: Option<f32>,
    pub render_ms: Option<u64>,
    pub buffer_depth: Option<u32>,
    pub oldest_ms: Option<u64>,
    pub newest_ms: Option<u64>,
    pub alpha: Option<f32>,
    pub extrapolation_ms: Option<f32>,
    pub extrapolation_m: Option<f32>,
    pub accepted: Option<bool>,
    /// `duplicate`, `stale`, `out_of_order`, `unchanged`, ...
    pub rejection: Option<&'a str>,
    pub src: Src,
}

pub fn interp(e: &Ent, i: &Interp<'_>) {
    if !enabled() || !traced(e) {
        return;
    }
    emit(streams::INTERPOLATION, "interp", |r| {
        e.put(r);
        i.src.put(r);
        for (k, v) in [
            ("source_ms", i.source_ms),
            ("arrival_ms", i.arrival_ms),
            ("render_ms", i.render_ms),
            ("oldest_ms", i.oldest_ms),
            ("newest_ms", i.newest_ms),
        ] {
            if let Some(v) = v {
                r.uint(k, v);
            }
        }
        for (k, v) in [
            ("clock_offset_ms", i.clock_offset_ms),
            ("clock_offset_uncertainty_ms", i.clock_offset_uncertainty_ms),
            ("sample_age_ms", i.sample_age_ms),
            ("interp_delay_ms", i.interp_delay_ms),
            ("alpha", i.alpha),
            ("extrapolation_ms", i.extrapolation_ms),
            ("extrapolation_m", i.extrapolation_m),
        ] {
            opt_f(r, k, v);
        }
        opt_u(r, "buffer_depth", i.buffer_depth);
        opt_b(r, "accepted", i.accepted);
        opt_s(r, "rejection", i.rejection);
    });
}

/// Action lifecycle phases (`action.<phase>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionPhase {
    Detected,
    Published,
    Received,
    Requested,
    Accepted,
    Started,
    Completed,
    Cancelled,
    Rejected,
    Timeout,
}

impl ActionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detected => "action.detected",
            Self::Published => "action.published",
            Self::Received => "action.received",
            Self::Requested => "action.requested",
            Self::Accepted => "action.accepted",
            Self::Started => "action.started",
            Self::Completed => "action.completed",
            Self::Cancelled => "action.cancelled",
            Self::Rejected => "action.rejected",
            Self::Timeout => "action.timeout",
        }
    }
}

static NEXT_ACTION: AtomicU64 = AtomicU64::new(1);

/// A new run-unique action instance id.
pub fn new_action_id() -> u64 {
    NEXT_ACTION.fetch_add(1, Ordering::Relaxed)
}

/// One action lifecycle step. `kind` = `jump`, `vault`, `climb`, `cover`, ...; `extra` holds
/// positions, obstacle data, native results and states (see the schema doc for field names).
pub fn action(
    e: &Ent,
    phase: ActionPhase,
    action_id: u64,
    kind: &str,
    pos: Option<[f32; 3]>,
    extra: impl FnOnce(&mut Rec),
) {
    if !enabled() {
        return;
    }
    emit(streams::ACTIONS, phase.as_str(), |r| {
        e.put(r);
        r.uint("action_id", action_id).str("action", kind);
        opt_v(r, "pos", pos);
        extra(r);
    });
}

/// Vehicle physical readback for one tick (receiver) or publication (owner).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VehBody {
    pub target: Option<Pose>,
    pub body: Option<Pose>,
    pub ang_vel: Option<[f32; 3]>,
    pub steer: Option<f32>,
    pub throttle: Option<f32>,
    pub brake: Option<f32>,
    pub handbrake: Option<bool>,
    pub rpm: Option<f32>,
    pub gear: Option<i32>,
    pub engine_health: Option<f32>,
    pub body_health: Option<f32>,
    pub engine_on: Option<bool>,
    pub src: Src,
}

pub fn vehicle(e: &Ent, v: &VehBody, extra: impl FnOnce(&mut Rec)) {
    if !enabled() {
        return;
    }
    crate::detect::vehicle(e, v);
    if !traced(e) {
        return;
    }
    emit(streams::VEHICLES, "vehicle.body", |r| {
        e.put(r);
        v.src.put(r);
        if let Some(t) = v.target {
            t.put(r, "target_");
        }
        if let Some(b) = v.body {
            b.put(r, "body_");
            if let Some(t) = v.target {
                r.num("position_error_m", f64::from(len3(sub3(b.pos, t.pos))));
            }
        }
        opt_v(r, "ang_vel", v.ang_vel);
        opt_f(r, "steer", v.steer);
        opt_f(r, "throttle", v.throttle);
        opt_f(r, "brake", v.brake);
        opt_b(r, "handbrake", v.handbrake);
        opt_f(r, "rpm", v.rpm);
        if let Some(g) = v.gear {
            r.int("gear", i64::from(g));
        }
        opt_f(r, "engine_health", v.engine_health);
        opt_f(r, "body_health", v.body_health);
        opt_b(r, "engine_on", v.engine_on);
        extra(r);
    });
}

/// Lifecycle transitions (`entity.<what>`): discovered, registered, spawn_requested, spawned,
/// adopted, scope_enter, scope_leave, owner_changed, despawn_requested, destroyed, recreated,
/// orphaned. Always recorded (they are rare and the most useful evidence).
pub fn lifecycle(e: &Ent, what: &str, reason: Option<&str>, extra: impl FnOnce(&mut Rec)) {
    if !enabled() {
        return;
    }
    let ev = format!("entity.{what}");
    emit(streams::ENTITIES, &ev, |r| {
        e.put(r);
        opt_s(r, "reason", reason);
        extra(r);
    });
}

/// Ownership handoff step: `begin`, `ack`, `reject`, `complete` (failed attempts too).
pub fn ownership(
    e: &Ent,
    phase: &str,
    from: Option<u32>,
    to: Option<u32>,
    epoch: Option<u32>,
    reason: Option<&str>,
) {
    if !enabled() {
        return;
    }
    let ev = format!("ownership.{phase}");
    emit(streams::ENTITIES, &ev, |r| {
        e.put(r);
        opt_u(r, "from", from);
        opt_u(r, "to", to);
        opt_u(r, "new_epoch", epoch);
        opt_s(r, "reason", reason);
    });
}

/// Seat request / change, including failures. Seats: protocol index (-1 on foot).
pub fn seat(
    e: &Ent,
    phase: &str,
    player: u32,
    requested: Option<i8>,
    protocol_seat: Option<i8>,
    native_seat: Option<i32>,
    reason: Option<&str>,
) {
    if !enabled() {
        return;
    }
    let ev = format!("seat.{phase}");
    emit(streams::ENTITIES, &ev, |r| {
        e.put(r);
        r.uint("player", u64::from(player));
        if let Some(s) = requested {
            r.int("requested_seat", i64::from(s));
        }
        if let Some(s) = protocol_seat {
            r.int("protocol_seat", i64::from(s));
        }
        if let Some(s) = native_seat {
            r.int("native_seat", i64::from(s));
        }
        opt_s(r, "reason", reason);
    });
}

/// A scenario state value (`in_creator`, `world_ready`, `bucket`, `loading`, ...). The analyser
/// fails a run's preconditions from these (see `docs/DIAGNOSTICS.md`).
pub fn scenario_state(fill: impl FnOnce(&mut Rec)) {
    emit(streams::SCENARIO, "state", fill);
}

/// A named scenario marker (`sprint_start`, `pivot_180`, `vault_attempt`).
pub fn marker(name: &str, extra: impl FnOnce(&mut Rec)) {
    emit(streams::SCENARIO, "marker", |r| {
        r.str("name", name);
        extra(r);
    });
}

/// An incident found online (the analyser finds the standard ones offline too).
pub fn incident(detector: &str, e: Option<&Ent>, extra: impl FnOnce(&mut Rec)) {
    crate::emit_error(streams::INCIDENTS, detector, |r| {
        if let Some(e) = e {
            e.put(r);
        }
        extra(r);
    });
}

/// Records a deterministic-replay input (accepted sample, frame delta, engine observation,
/// controller config) on the `replay` stream. Only at full level.
pub fn replay_input(kind: &str, e: Option<&Ent>, fill: impl FnOnce(&mut Rec)) {
    if !full() {
        return;
    }
    emit("replay", kind, |r| {
        if let Some(e) = e {
            e.put(r);
        }
        fill(r);
    });
}

// ---------------------------------------------------------------------------------------------
// Tracing selection, frames, physical instances
// ---------------------------------------------------------------------------------------------

/// `AMERICASM_DIAG_TRACE`: which entities get per-tick records. `all` (the default), `none`,
/// `players`, `vehicles`, or a list `player:2,vehicle:15,npc:*`.
pub const ENV_TRACE: &str = "AMERICASM_DIAG_TRACE";

#[derive(Debug, Default)]
struct Selection {
    loaded: bool,
    all: bool,
    kinds: Vec<Kind>,
    ids: Vec<(Kind, u32)>,
}

static SELECTION: Mutex<Selection> = Mutex::new(Selection {
    loaded: false,
    all: false,
    kinds: Vec::new(),
    ids: Vec::new(),
});

fn parse_kind(s: &str) -> Option<Kind> {
    Some(match s.trim().trim_end_matches('s') {
        "player" => Kind::Player,
        "vehicle" | "veh" => Kind::Vehicle,
        "npc" | "ped" => Kind::Npc,
        "prop" => Kind::Prop,
        "object" => Kind::Object,
        "projectile" => Kind::Projectile,
        _ => return None,
    })
}

fn load_selection(sel: &mut Selection) {
    sel.loaded = true;
    let raw = std::env::var(ENV_TRACE)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let raw = raw.trim();
    if raw.is_empty() {
        sel.all = true;
        return;
    }
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if part == "all" || part == "*" {
            sel.all = true;
        } else if let Some((k, id)) = part.split_once(':') {
            if let Some(k) = parse_kind(k) {
                if id == "*" {
                    sel.kinds.push(k);
                } else if let Ok(n) = id.parse() {
                    sel.ids.push((k, n));
                }
            }
        } else if let Some(k) = parse_kind(part) {
            sel.kinds.push(k);
        }
    }
}

/// True when per-tick records are wanted for `e`.
pub fn traced(e: &Ent) -> bool {
    if !enabled() {
        return false;
    }
    let Ok(mut sel) = SELECTION.lock() else {
        return false;
    };
    if !sel.loaded {
        load_selection(&mut sel);
    }
    sel.all || sel.kinds.contains(&e.kind) || sel.ids.contains(&(e.kind, e.net_id))
}

static FRAME: AtomicU64 = AtomicU64::new(0);

/// Advances the game-frame counter (call once per main-thread game tick). Every record carries
/// the current value as `f`.
pub fn next_frame() -> u64 {
    if !enabled() {
        return 0;
    }
    FRAME.fetch_add(1, Ordering::Relaxed) + 1
}

/// Current game-frame counter.
pub fn frame() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

struct Instances {
    next: u32,
    by_addr: HashMap<usize, u32>,
}

static INSTANCES: Mutex<Option<Instances>> = Mutex::new(None);

/// Run-local id of a physical engine instance (address), so recycled handles show up as new ids
/// without recording raw pointers. Call [`instance_retired`] when the instance is destroyed.
pub fn instance_id(addr: usize) -> Option<u32> {
    if !enabled() || addr == 0 {
        return None;
    }
    let mut g = INSTANCES.lock().ok()?;
    let inst = g.get_or_insert_with(|| Instances {
        next: 1,
        by_addr: HashMap::new(),
    });
    if let Some(id) = inst.by_addr.get(&addr) {
        return Some(*id);
    }
    let id = inst.next;
    inst.next += 1;
    inst.by_addr.insert(addr, id);
    Some(id)
}

/// Ends this body's detector history and forgets its address. Call before
/// the address can be reused so the next body receives a fresh ID.
pub fn instance_retired(addr: usize) {
    if !enabled() {
        return;
    }
    let retired = INSTANCES
        .lock()
        .ok()
        .and_then(|mut g| g.as_mut()?.by_addr.remove(&addr));
    if let Some(id) = retired {
        crate::detect::retire_instance(id);
    }
}

// ---------------------------------------------------------------------------------------------

/// Runs the block only when recording (removed entirely from builds without the feature).
#[macro_export]
macro_rules! when_on {
    ($($body:tt)*) => {
        if $crate::enabled() {
            $($body)*
        }
    };
}

/// Runs the block only at full level.
#[macro_export]
macro_rules! when_full {
    ($($body:tt)*) => {
        if $crate::full() {
            $($body)*
        }
    };
}

/// Runs the block only when per-tick records are wanted for entity `$ent` (an [`Ent`]).
#[macro_export]
macro_rules! when_traced {
    ($ent:expr, $($body:tt)*) => {
        if $crate::enabled() && $crate::sync::traced(&$ent) {
            $($body)*
        }
    };
}

pub(crate) fn len3(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Smallest signed difference `b - a` in radians, in `-π..π`.
pub fn angle_diff_rad(a: f32, b: f32) -> f32 {
    let mut d = (b - a) % std::f32::consts::TAU;
    if d > std::f32::consts::PI {
        d -= std::f32::consts::TAU;
    } else if d < -std::f32::consts::PI {
        d += std::f32::consts::TAU;
    }
    d
}

fn f4(q: [f32; 4]) -> String {
    let mut s = String::from("[");
    for (i, c) in q.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        crate::json::push_f64(&mut s, f64::from(*c));
    }
    s.push(']');
    s
}

fn opt_u(r: &mut Rec, k: &str, v: Option<u32>) {
    if let Some(v) = v {
        r.uint(k, u64::from(v));
    }
}

fn opt_f(r: &mut Rec, k: &str, v: Option<f32>) {
    if let Some(v) = v {
        r.num(k, f64::from(v));
    }
}

fn opt_b(r: &mut Rec, k: &str, v: Option<bool>) {
    if let Some(v) = v {
        r.bool(k, v);
    }
}

fn opt_s(r: &mut Rec, k: &str, v: Option<&str>) {
    if let Some(v) = v {
        r.str(k, v);
    }
}

fn opt_v(r: &mut Rec, k: &str, v: Option<[f32; 3]>) {
    if let Some(v) = v {
        r.v3(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angles_and_keys() {
        assert!((angle_diff_rad(3.0, -3.0) - (std::f32::consts::TAU - 6.0)).abs() < 1e-5);
        assert_eq!(Ent::player(2).key(), "player:2");
        assert_eq!(Stage::RemoteBody.as_str(), "sync.remote.body");
    }

    #[test]
    fn off_is_silent() {
        // Not initialised: nothing is recorded or evaluated.
        assert!(!traced(&Ent::player(1)));
        assert_eq!(next_frame(), 0);
        assert_eq!(instance_id(0x1000), None);
        let mut ran = false;
        crate::when_on! { ran = true; }
        assert!(!ran);
    }
}

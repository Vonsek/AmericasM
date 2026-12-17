//! Server-authoritative synchronized cinematic & presentation event scheduler (F11).
//!
//! Coordinates general-purpose, server-time-anchored presentation events (countdowns, animations,
//! audio cues, camera hooks, generic cinematic cues) with routing-bucket and explicit recipient
//! targeting, start/pause/resume/seek/cancel semantics, late-joiner catch-up, automatic
//! cancellation on disconnect / resource stop / bucket or world change, and periodic clock sync.
//!
//! All tables are strictly bounded and hot-path [`PresentationScheduler::tick`] reuses caller
//! buffers to avoid per-tick heap allocations.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use americasm_proto::{
    DriftCorrectionConfig, EVENT_PRESENTATION_SYNC, EventTarget, LateArrivalPolicy,
    Lmp3Capabilities, PlayerId, PresentationCancelReason, PresentationCodecError,
    PresentationControlCaps, PresentationEventSpec, PresentationKind, PresentationWireMsg,
    ReliableMsg, peer_supports_presentation_sync,
};
use americasm_scripting::{PresentationScriptOp, ScriptPresentationTarget};

/// Maximum simultaneously active presentation events stored server-wide.
pub const MAX_ACTIVE_SERVER_PRESENTATIONS: usize = 256;

/// Maximum simultaneously active presentation events owned by a single script resource.
pub const MAX_PRESENTATIONS_PER_RESOURCE: usize = 32;

/// Maximum explicit player recipients per targeted presentation event.
pub const MAX_EXPLICIT_RECIPIENTS: usize = 128;

/// Default periodic clock-sync beacon cadence (ms) when active events exist.
pub const DEFAULT_CLOCK_SYNC_INTERVAL_MS: u64 = 1_000;

/// Grace window (ms) to keep completed `SnapToEndState` events before reaping.
pub const SNAP_TO_END_GRACE_MS: u64 = 2_000;

/// Lightweight peer view supplied by the server to resolve targeting & capability gating.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PresentationPeer {
    pub player_id: PlayerId,
    pub routing_bucket: u32,
    pub capabilities: Lmp3Capabilities,
}

/// Recipient targeting scope for a scheduled presentation event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PresentationTarget {
    /// Every connected capable player regardless of routing bucket.
    All,
    /// Every connected capable player currently in `routing_bucket`.
    Bucket(u32),
    /// Only the listed player IDs (bounded by [`MAX_EXPLICIT_RECIPIENTS`]).
    Players(Vec<PlayerId>),
    /// Listed player IDs, only while they remain in `routing_bucket`.
    BucketPlayers {
        routing_bucket: u32,
        players: Vec<PlayerId>,
    },
}

impl PresentationTarget {
    /// Returns `true` if a peer with `(player_id, routing_bucket)` matches this target.
    #[inline]
    pub fn matches(&self, player_id: PlayerId, routing_bucket: u32) -> bool {
        match self {
            Self::All => true,
            Self::Bucket(b) => *b == routing_bucket,
            Self::Players(list) => list.contains(&player_id),
            Self::BucketPlayers {
                routing_bucket: b,
                players,
            } => *b == routing_bucket && players.contains(&player_id),
        }
    }

    /// Returns the bucket this target is pinned to, if any.
    #[inline]
    pub fn pinned_bucket(&self) -> Option<u32> {
        match self {
            Self::Bucket(b)
            | Self::BucketPlayers {
                routing_bucket: b, ..
            } => Some(*b),
            Self::All | Self::Players(_) => None,
        }
    }

    fn validate(&self) -> Result<(), PresentationSchedulerError> {
        match self {
            Self::Players(list) | Self::BucketPlayers { players: list, .. } => {
                if list.is_empty() {
                    return Err(PresentationSchedulerError::InvalidTarget(
                        "explicit player target list cannot be empty",
                    ));
                }
                if list.len() > MAX_EXPLICIT_RECIPIENTS {
                    return Err(PresentationSchedulerError::TooManyRecipients {
                        count: list.len(),
                        limit: MAX_EXPLICIT_RECIPIENTS,
                    });
                }
                Ok(())
            }
            Self::All | Self::Bucket(_) => Ok(()),
        }
    }
}

/// Request parameters to schedule a new presentation event on [`PresentationScheduler`].
#[derive(Clone, Debug, PartialEq)]
pub struct SchedulePresentationRequest {
    /// Server timestamp (ms) when playback starts (`<= server_now_ms` starts immediately;
    /// `> server_now_ms` schedules a synchronized future start).
    pub start_server_ms: u64,
    /// Total duration in media milliseconds (`> 0`).
    pub duration_ms: u32,
    /// Optional initial media offset (`0..=duration_ms`).
    pub initial_media_ms: u32,
    /// Start in paused state if `true` (requires `CAN_PAUSE`).
    pub start_paused: bool,
    /// Loop modulo `duration_ms` if `true` (requires `CAN_LOOP`).
    pub looping: bool,
    /// Supported lifecycle controls (`None` uses kind defaults).
    pub control_caps: Option<PresentationControlCaps>,
    /// Policy for late-arriving clients.
    pub late_policy: LateArrivalPolicy,
    /// Drift correction parameters.
    pub drift_config: DriftCorrectionConfig,
    /// Presentation hook kind and parameters.
    pub kind: PresentationKind,
    /// Recipient targeting scope.
    pub target: PresentationTarget,
}

/// Single outbound server -> client presentation wire message addressed to one capable peer.
#[derive(Clone, Debug, PartialEq)]
pub struct PresentationDelivery {
    pub recipient: PlayerId,
    pub msg: PresentationWireMsg,
}

impl PresentationDelivery {
    /// Encodes this delivery as a capability-gated `ReliableMsg::NetEvent` ready for transport.
    pub fn to_reliable_net_event(
        &self,
        scratch: &mut Vec<u8>,
    ) -> Result<ReliableMsg, PresentationCodecError> {
        self.msg.encode_into(scratch)?;
        Ok(ReliableMsg::NetEvent {
            sender_id: PlayerId::SERVER,
            target: EventTarget::Player(self.recipient),
            name: EVENT_PRESENTATION_SYNC.to_owned(),
            payload: scratch.clone(),
        })
    }
}

/// Errors returned by [`PresentationScheduler`] control operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PresentationSchedulerError {
    NotFound(u64),
    NotOwner {
        event_id: u64,
        requester: String,
        owner: String,
    },
    UnsupportedOperation {
        event_id: u64,
        op: &'static str,
    },
    InvalidState {
        event_id: u64,
        reason: &'static str,
    },
    InvalidSpec(PresentationCodecError),
    InvalidTarget(&'static str),
    TooManyRecipients {
        count: usize,
        limit: usize,
    },
    GlobalCapacityReached {
        limit: usize,
    },
    ResourceQuotaReached {
        resource: String,
        limit: usize,
    },
}

impl fmt::Display for PresentationSchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "presentation event {id} not found"),
            Self::NotOwner {
                event_id,
                requester,
                owner,
            } => write!(
                f,
                "resource '{requester}' does not own presentation event {event_id} (owner: '{owner}')"
            ),
            Self::UnsupportedOperation { event_id, op } => {
                write!(
                    f,
                    "operation '{op}' is not supported by presentation event {event_id}"
                )
            }
            Self::InvalidState { event_id, reason } => {
                write!(f, "invalid state transition for event {event_id}: {reason}")
            }
            Self::InvalidSpec(err) => write!(f, "invalid presentation spec: {err}"),
            Self::InvalidTarget(msg) => write!(f, "invalid target: {msg}"),
            Self::TooManyRecipients { count, limit } => {
                write!(f, "recipient count {count} exceeds limit {limit}")
            }
            Self::GlobalCapacityReached { limit } => {
                write!(f, "server active presentation limit reached ({limit})")
            }
            Self::ResourceQuotaReached { resource, limit } => {
                write!(
                    f,
                    "resource '{resource}' active presentation limit reached ({limit})"
                )
            }
        }
    }
}

impl std::error::Error for PresentationSchedulerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidSpec(err) => Some(err),
            _ => None,
        }
    }
}

impl From<PresentationCodecError> for PresentationSchedulerError {
    fn from(err: PresentationCodecError) -> Self {
        Self::InvalidSpec(err)
    }
}

#[derive(Clone, Debug)]
struct ManagedPresentation {
    event_id: u64,
    owner_resource: String,
    revision: u32,
    anchor_server_ms: u64,
    anchor_media_ms: u32,
    duration_ms: u32,
    paused: bool,
    looping: bool,
    control_caps: PresentationControlCaps,
    late_policy: LateArrivalPolicy,
    drift_config: DriftCorrectionConfig,
    kind: PresentationKind,
    target: PresentationTarget,
    completed_at_server_ms: Option<u64>,
}

impl ManagedPresentation {
    /// Computes authoritative `(media_pos_ms, completed)` at `server_now_ms`.
    fn evaluate_media_at(&self, server_now_ms: u64) -> (u32, bool) {
        if self.paused {
            return (self.anchor_media_ms.min(self.duration_ms), false);
        }
        if server_now_ms <= self.anchor_server_ms {
            return (self.anchor_media_ms.min(self.duration_ms), false);
        }
        let elapsed = server_now_ms.saturating_sub(self.anchor_server_ms);
        let raw = u64::from(self.anchor_media_ms).saturating_add(elapsed);
        if self.looping {
            ((raw % u64::from(self.duration_ms.max(1))) as u32, false)
        } else if raw >= u64::from(self.duration_ms) {
            (self.duration_ms, true)
        } else {
            (raw as u32, false)
        }
    }

    fn to_wire_spec(&self) -> PresentationEventSpec {
        PresentationEventSpec {
            event_id: self.event_id,
            revision: self.revision,
            start_server_ms: self.anchor_server_ms,
            duration_ms: self.duration_ms,
            initial_media_ms: self.anchor_media_ms,
            paused: self.paused,
            looping: self.looping,
            control_caps: self.control_caps,
            late_policy: self.late_policy,
            drift_config: self.drift_config,
            kind: self.kind.clone(),
        }
    }

    /// Builds a late-join snapshot spec if the joining client should receive this event.
    fn late_join_spec(&self, server_now_ms: u64) -> Option<PresentationEventSpec> {
        let (_, completed) = self.evaluate_media_at(server_now_ms);
        if completed {
            return match self.late_policy {
                LateArrivalPolicy::SnapToEndState => Some(self.to_wire_spec()),
                _ => None,
            };
        }
        if !self.paused && server_now_ms > self.anchor_server_ms {
            let late_ms = server_now_ms.saturating_sub(self.anchor_server_ms);
            if let LateArrivalPolicy::SkipIfLate { max_late_ms } = self.late_policy
                && late_ms > u64::from(max_late_ms)
            {
                return None;
            }
        }
        Some(self.to_wire_spec())
    }
}

/// Server-authoritative manager for synchronized presentation & cinematic events (F11).
#[derive(Clone, Debug)]
pub struct PresentationScheduler {
    next_event_id: u64,
    clock_sync_seq: u32,
    last_clock_sync_ms: u64,
    clock_sync_interval_ms: u64,
    events: BTreeMap<u64, ManagedPresentation>,
    resource_counts: BTreeMap<String, usize>,
    /// Tracks players who have already completed single-shot `EVENT_LMP3_HELLO` catch-up sync
    /// (`M2-F11-01` & `M2-LMP3-01`), cleared in `on_player_disconnect`.
    lmp3_hello_synced: HashSet<PlayerId>,
    /// Reusable scratch buffer for zero-alloc expiration pruning in [`Self::tick`].
    scratch_expired_ids: Vec<u64>,
}

impl Default for PresentationScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl PresentationScheduler {
    pub fn new() -> Self {
        Self {
            next_event_id: 1,
            clock_sync_seq: 0,
            last_clock_sync_ms: 0,
            clock_sync_interval_ms: DEFAULT_CLOCK_SYNC_INTERVAL_MS,
            events: BTreeMap::new(),
            resource_counts: BTreeMap::new(),
            lmp3_hello_synced: HashSet::new(),
            scratch_expired_ids: Vec::with_capacity(16),
        }
    }

    /// Configures the periodic clock sync beacon interval (ms). `0` disables automatic beacons.
    pub fn set_clock_sync_interval_ms(&mut self, interval_ms: u64) {
        self.clock_sync_interval_ms = interval_ms;
    }

    /// Number of currently tracked active (or grace-window completed) presentation events.
    pub fn active_count(&self) -> usize {
        self.events.len()
    }

    /// Number of active events owned by `resource`.
    pub fn resource_event_count(&self, resource: &str) -> usize {
        self.resource_counts.get(resource).copied().unwrap_or(0)
    }

    /// Inspects an active event's current authoritative spec, if present.
    pub fn get_spec(&self, event_id: u64) -> Option<PresentationEventSpec> {
        self.events
            .get(&event_id)
            .map(ManagedPresentation::to_wire_spec)
    }

    /// Queries the authoritative `(media_pos_ms, paused, completed)` of `event_id` at `server_now_ms`.
    pub fn query_state(&self, event_id: u64, server_now_ms: u64) -> Option<(u32, bool, bool)> {
        let ev = self.events.get(&event_id)?;
        let (pos, completed) = ev.evaluate_media_at(server_now_ms);
        Some((pos, ev.paused, completed))
    }

    /// Returns a monotonic lower-bound hint for the next unused event ID.
    pub fn next_event_id_hint(&self) -> u64 {
        self.next_event_id
    }

    /// Schedules a new synchronized presentation event and returns `(event_id, deliveries)`.
    pub fn schedule(
        &mut self,
        owner_resource: &str,
        req: SchedulePresentationRequest,
        peers: &[PresentationPeer],
    ) -> Result<(u64, Vec<PresentationDelivery>), PresentationSchedulerError> {
        self.schedule_with_id(owner_resource, None, req, peers)
    }

    /// Schedules a new synchronized presentation event with an optional pre-assigned `event_id`
    /// (keeping script-issued handles 1:1 synchronized with server event IDs).
    pub fn schedule_with_id(
        &mut self,
        owner_resource: &str,
        explicit_id: Option<u64>,
        req: SchedulePresentationRequest,
        peers: &[PresentationPeer],
    ) -> Result<(u64, Vec<PresentationDelivery>), PresentationSchedulerError> {
        if owner_resource.is_empty() {
            return Err(PresentationSchedulerError::InvalidTarget(
                "owner_resource cannot be empty",
            ));
        }
        req.target.validate()?;

        if self.events.len() >= MAX_ACTIVE_SERVER_PRESENTATIONS {
            return Err(PresentationSchedulerError::GlobalCapacityReached {
                limit: MAX_ACTIVE_SERVER_PRESENTATIONS,
            });
        }
        let res_count = self.resource_event_count(owner_resource);
        if res_count >= MAX_PRESENTATIONS_PER_RESOURCE {
            return Err(PresentationSchedulerError::ResourceQuotaReached {
                resource: owner_resource.to_owned(),
                limit: MAX_PRESENTATIONS_PER_RESOURCE,
            });
        }

        let control_caps = req
            .control_caps
            .unwrap_or_else(|| req.kind.default_control_caps());
        if req.start_paused && !control_caps.contains(PresentationControlCaps::CAN_PAUSE) {
            return Err(PresentationSchedulerError::UnsupportedOperation {
                event_id: 0,
                op: "start_paused",
            });
        }

        let event_id = match explicit_id {
            Some(id) if id > 0 && !self.events.contains_key(&id) => id,
            _ => self.next_event_id,
        };
        let spec = PresentationEventSpec {
            event_id,
            revision: 1,
            start_server_ms: req.start_server_ms,
            duration_ms: req.duration_ms,
            initial_media_ms: req.initial_media_ms,
            paused: req.start_paused,
            looping: req.looping,
            control_caps,
            late_policy: req.late_policy,
            drift_config: req.drift_config.sanitized(),
            kind: req.kind,
        };
        spec.validate()?;

        self.next_event_id = self.next_event_id.max(event_id.wrapping_add(1)).max(1);

        let managed = ManagedPresentation {
            event_id,
            owner_resource: owner_resource.to_owned(),
            revision: 1,
            anchor_server_ms: spec.start_server_ms,
            anchor_media_ms: spec.initial_media_ms,
            duration_ms: spec.duration_ms,
            paused: spec.paused,
            looping: spec.looping,
            control_caps: spec.control_caps,
            late_policy: spec.late_policy,
            drift_config: spec.drift_config,
            kind: spec.kind.clone(),
            target: req.target,
            completed_at_server_ms: None,
        };

        let mut deliveries = Vec::new();
        for peer in peers {
            if peer_supports_presentation_sync(peer.capabilities)
                && managed.target.matches(peer.player_id, peer.routing_bucket)
            {
                deliveries.push(PresentationDelivery {
                    recipient: peer.player_id,
                    msg: PresentationWireMsg::Schedule(spec.clone()),
                });
            }
        }

        self.events.insert(event_id, managed);
        *self
            .resource_counts
            .entry(owner_resource.to_owned())
            .or_insert(0) += 1;
        Ok((event_id, deliveries))
    }

    /// Authoritatively pauses a playing presentation event.
    pub fn pause(
        &mut self,
        requester: &str,
        event_id: u64,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Result<Vec<PresentationDelivery>, PresentationSchedulerError> {
        let ev = self.get_owned_mut(requester, event_id)?;
        if !ev.control_caps.contains(PresentationControlCaps::CAN_PAUSE) {
            return Err(PresentationSchedulerError::UnsupportedOperation {
                event_id,
                op: "pause",
            });
        }
        if ev.paused {
            return Err(PresentationSchedulerError::InvalidState {
                event_id,
                reason: "already paused",
            });
        }
        let (media_pos_ms, completed) = ev.evaluate_media_at(server_now_ms);
        if completed {
            return Err(PresentationSchedulerError::InvalidState {
                event_id,
                reason: "already completed",
            });
        }
        ev.paused = true;
        ev.anchor_server_ms = server_now_ms;
        ev.anchor_media_ms = media_pos_ms;
        ev.revision = ev.revision.saturating_add(1);

        let msg = PresentationWireMsg::Pause {
            event_id,
            revision: ev.revision,
            server_ms: server_now_ms,
            media_pos_ms,
        };
        Ok(collect_target_deliveries(&ev.target, peers, &msg))
    }

    /// Authoritatively resumes a paused presentation event at `resume_at_server_ms`.
    pub fn resume(
        &mut self,
        requester: &str,
        event_id: u64,
        resume_at_server_ms: u64,
        peers: &[PresentationPeer],
    ) -> Result<Vec<PresentationDelivery>, PresentationSchedulerError> {
        let ev = self.get_owned_mut(requester, event_id)?;
        if !ev.control_caps.contains(PresentationControlCaps::CAN_PAUSE) {
            return Err(PresentationSchedulerError::UnsupportedOperation {
                event_id,
                op: "resume",
            });
        }
        if !ev.paused {
            return Err(PresentationSchedulerError::InvalidState {
                event_id,
                reason: "not paused",
            });
        }
        ev.paused = false;
        ev.anchor_server_ms = resume_at_server_ms;
        ev.revision = ev.revision.saturating_add(1);

        let msg = PresentationWireMsg::Resume {
            event_id,
            revision: ev.revision,
            start_server_ms: resume_at_server_ms,
            media_pos_ms: ev.anchor_media_ms,
        };
        Ok(collect_target_deliveries(&ev.target, peers, &msg))
    }

    /// Authoritatively seeks a presentation event to `target_media_ms` anchored at `server_now_ms`.
    pub fn seek(
        &mut self,
        requester: &str,
        event_id: u64,
        target_media_ms: u32,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Result<Vec<PresentationDelivery>, PresentationSchedulerError> {
        let ev = self.get_owned_mut(requester, event_id)?;
        if !ev.control_caps.contains(PresentationControlCaps::CAN_SEEK) {
            return Err(PresentationSchedulerError::UnsupportedOperation {
                event_id,
                op: "seek",
            });
        }
        let (_, completed) = ev.evaluate_media_at(server_now_ms);
        if completed {
            return Err(PresentationSchedulerError::InvalidState {
                event_id,
                reason: "already completed",
            });
        }
        let clamped = target_media_ms.min(ev.duration_ms);
        ev.anchor_server_ms = server_now_ms;
        ev.anchor_media_ms = clamped;
        ev.completed_at_server_ms = None;
        ev.revision = ev.revision.saturating_add(1);

        let msg = PresentationWireMsg::Seek {
            event_id,
            revision: ev.revision,
            server_ms: server_now_ms,
            target_media_ms: clamped,
        };
        Ok(collect_target_deliveries(&ev.target, peers, &msg))
    }

    /// Authoritatively cancels a presentation event and notifies all capable matching peers.
    pub fn cancel(
        &mut self,
        requester: &str,
        event_id: u64,
        reason: PresentationCancelReason,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Result<Vec<PresentationDelivery>, PresentationSchedulerError> {
        {
            let ev = self.get_owned_mut(requester, event_id)?;
            if requester != "*"
                && !ev
                    .control_caps
                    .contains(PresentationControlCaps::CAN_CANCEL)
            {
                return Err(PresentationSchedulerError::UnsupportedOperation {
                    event_id,
                    op: "cancel",
                });
            }
        }
        let Some(mut removed) = self.remove_event(event_id) else {
            return Err(PresentationSchedulerError::NotFound(event_id));
        };
        removed.revision = removed.revision.saturating_add(1);
        let msg = PresentationWireMsg::Cancel {
            event_id,
            revision: removed.revision,
            server_ms: server_now_ms,
            reason,
        };
        Ok(collect_target_deliveries(&removed.target, peers, &msg))
    }

    /// Executes a [`PresentationScriptOp`] queued by a script runtime, resolving `start_delay_ms`
    /// relative to `server_now_ms` and returning `(optional_scheduled_event_id, deliveries)`.
    pub fn apply_script_op(
        &mut self,
        op: PresentationScriptOp,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Result<(Option<u64>, Vec<PresentationDelivery>), PresentationSchedulerError> {
        match op {
            PresentationScriptOp::Schedule {
                resource,
                client_handle,
                start_delay_ms,
                duration_ms,
                initial_media_ms,
                start_paused,
                looping,
                control_caps,
                late_policy,
                drift_config,
                kind,
                target,
            } => {
                let target = match target {
                    ScriptPresentationTarget::All => PresentationTarget::All,
                    ScriptPresentationTarget::Bucket(b) => PresentationTarget::Bucket(b),
                    ScriptPresentationTarget::Players(p) => PresentationTarget::Players(p),
                    ScriptPresentationTarget::BucketPlayers {
                        routing_bucket,
                        players,
                    } => PresentationTarget::BucketPlayers {
                        routing_bucket,
                        players,
                    },
                };
                let (id, deliveries) = self.schedule_with_id(
                    &resource,
                    Some(client_handle),
                    SchedulePresentationRequest {
                        start_server_ms: server_now_ms.saturating_add(start_delay_ms),
                        duration_ms,
                        initial_media_ms,
                        start_paused,
                        looping,
                        control_caps,
                        late_policy,
                        drift_config,
                        kind,
                        target,
                    },
                    peers,
                )?;
                Ok((Some(id), deliveries))
            }
            PresentationScriptOp::Pause { resource, event_id } => {
                let d = self.pause(&resource, event_id, server_now_ms, peers)?;
                Ok((None, d))
            }
            PresentationScriptOp::Resume {
                resource,
                event_id,
                start_delay_ms,
            } => {
                let d = self.resume(
                    &resource,
                    event_id,
                    server_now_ms.saturating_add(start_delay_ms),
                    peers,
                )?;
                Ok((None, d))
            }
            PresentationScriptOp::Seek {
                resource,
                event_id,
                target_media_ms,
            } => {
                let d = self.seek(&resource, event_id, target_media_ms, server_now_ms, peers)?;
                Ok((None, d))
            }
            PresentationScriptOp::Cancel {
                resource,
                event_id,
                reason,
            } => {
                let d = self.cancel(&resource, event_id, reason, server_now_ms, peers)?;
                Ok((None, d))
            }
        }
    }

    /// Post-handshake single-shot `EVENT_LMP3_HELLO` late-join catch-up (`M2-F11-01` & `M2-LMP3-01`).
    ///
    /// MUST be called when `EVENT_LMP3_HELLO` completes capability negotiation (NOT at `Welcome`,
    /// where `negotiated_lmp3_caps` is still `Lmp3Capabilities::NONE`). Enforces single-shot
    /// semantics per connected session: replayed `EVENT_LMP3_HELLO` frames from the same
    /// `player_id` return an empty `Vec` instead of triggering duplicate snapshot floods.
    /// Cleared automatically in [`Self::on_player_disconnect`] so future occupants of a reused
    /// `PlayerId` slot receive late-join catch-up cleanly.
    pub fn on_lmp3_hello(
        &mut self,
        player_id: PlayerId,
        routing_bucket: u32,
        negotiated_caps: Lmp3Capabilities,
        server_now_ms: u64,
    ) -> Vec<PresentationDelivery> {
        if !player_id.is_valid() {
            return Vec::new();
        }
        if !self.lmp3_hello_synced.insert(player_id) {
            return Vec::new();
        }
        self.on_player_join(player_id, routing_bucket, negotiated_caps, server_now_ms)
    }

    /// Returns `true` if `player_id` has already completed single-shot `EVENT_LMP3_HELLO` sync.
    #[inline]
    pub fn has_completed_lmp3_hello(&self, player_id: PlayerId) -> bool {
        self.lmp3_hello_synced.contains(&player_id)
    }

    /// Late-joiner synchronization: builds catch-up `Schedule` deliveries for all active events
    /// visible to `(player_id, routing_bucket)`, gated by [`CAP_PRESENTATION_SYNC`].
    pub fn on_player_join(
        &self,
        player_id: PlayerId,
        routing_bucket: u32,
        capabilities: Lmp3Capabilities,
        server_now_ms: u64,
    ) -> Vec<PresentationDelivery> {
        if !peer_supports_presentation_sync(capabilities) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for ev in self.events.values() {
            if !ev.target.matches(player_id, routing_bucket) {
                continue;
            }
            if let Some(spec) = ev.late_join_spec(server_now_ms) {
                out.push(PresentationDelivery {
                    recipient: player_id,
                    msg: PresentationWireMsg::Schedule(spec),
                });
            }
        }
        out
    }

    /// Handles a player moving from `old_bucket` to `new_bucket`:
    /// - Automatically cancels any `old_bucket`-pinned active events for that player.
    /// - Synchronizes any active `new_bucket`-pinned events for late arrival.
    ///
    /// Bumps event revisions monotonically across scope leave/enter transitions so a player
    /// leaving and later re-entering a routing bucket cleanly re-attaches while stale out-of-order
    /// packets remain fenced.
    pub fn on_player_bucket_change(
        &mut self,
        player_id: PlayerId,
        old_bucket: u32,
        new_bucket: u32,
        capabilities: Lmp3Capabilities,
        server_now_ms: u64,
    ) -> Vec<PresentationDelivery> {
        if old_bucket == new_bucket || !peer_supports_presentation_sync(capabilities) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for ev in self.events.values_mut() {
            let matched_old = ev.target.matches(player_id, old_bucket);
            let matched_new = ev.target.matches(player_id, new_bucket);
            if matched_old && !matched_new {
                ev.revision = ev.revision.saturating_add(1);
                out.push(PresentationDelivery {
                    recipient: player_id,
                    msg: PresentationWireMsg::Cancel {
                        event_id: ev.event_id,
                        revision: ev.revision,
                        server_ms: server_now_ms,
                        reason: PresentationCancelReason::WorldOrBucketChanged,
                    },
                });
            } else if !matched_old
                && matched_new
                && let Some(mut spec) = ev.late_join_spec(server_now_ms)
            {
                ev.revision = ev.revision.saturating_add(1);
                spec.revision = ev.revision;
                out.push(PresentationDelivery {
                    recipient: player_id,
                    msg: PresentationWireMsg::Schedule(spec),
                });
            }
        }
        out
    }

    /// Handles player disconnect: removes `player_id` from explicit recipient lists and
    /// automatically cancels & frees any explicit-target events that now have zero recipients.
    /// Returns the IDs of auto-cancelled events.
    pub fn on_player_disconnect(&mut self, player_id: PlayerId) -> Vec<u64> {
        self.lmp3_hello_synced.remove(&player_id);
        let mut empty_ids = Vec::new();
        for ev in self.events.values_mut() {
            match &mut ev.target {
                PresentationTarget::Players(list)
                | PresentationTarget::BucketPlayers { players: list, .. } => {
                    list.retain(|&p| p != player_id);
                    if list.is_empty() {
                        empty_ids.push(ev.event_id);
                    }
                }
                PresentationTarget::All | PresentationTarget::Bucket(_) => {}
            }
        }
        for id in &empty_ids {
            self.remove_event(*id);
        }
        empty_ids
    }

    /// Convenience alias for [`Self::on_resource_stop`] called from resource unload/hot-reload
    /// teardown (`M2-F11-02`) so stopped resources never leave phantom active presentations.
    #[inline]
    pub fn cancel_owned_by_resource(
        &mut self,
        resource_name: &str,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Vec<PresentationDelivery> {
        self.on_resource_stop(resource_name, server_now_ms, peers)
    }

    /// Automatically cancels all active presentation events owned by `resource_name` (on resource
    /// stop or reload) and emits `Cancel(ResourceStopped)` notifications to capable recipients.
    pub fn on_resource_stop(
        &mut self,
        resource_name: &str,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Vec<PresentationDelivery> {
        let ids: Vec<u64> = self
            .events
            .values()
            .filter(|ev| ev.owner_resource == resource_name)
            .map(|ev| ev.event_id)
            .collect();
        let mut out = Vec::new();
        for id in ids {
            if let Some(mut ev) = self.remove_event(id) {
                ev.revision = ev.revision.saturating_add(1);
                let msg = PresentationWireMsg::Cancel {
                    event_id: ev.event_id,
                    revision: ev.revision,
                    server_ms: server_now_ms,
                    reason: PresentationCancelReason::ResourceStopped,
                };
                for peer in peers {
                    if peer_supports_presentation_sync(peer.capabilities)
                        && ev.target.matches(peer.player_id, peer.routing_bucket)
                    {
                        out.push(PresentationDelivery {
                            recipient: peer.player_id,
                            msg: msg.clone(),
                        });
                    }
                }
            }
        }
        out
    }

    /// Automatically cancels every active presentation event on a global world/map change.
    pub fn on_world_change(
        &mut self,
        server_now_ms: u64,
        peers: &[PresentationPeer],
    ) -> Vec<PresentationDelivery> {
        let ids: Vec<u64> = self.events.keys().copied().collect();
        let mut out = Vec::new();
        for id in ids {
            if let Some(mut ev) = self.remove_event(id) {
                ev.revision = ev.revision.saturating_add(1);
                let msg = PresentationWireMsg::Cancel {
                    event_id: ev.event_id,
                    revision: ev.revision,
                    server_ms: server_now_ms,
                    reason: PresentationCancelReason::WorldOrBucketChanged,
                };
                for peer in peers {
                    if peer_supports_presentation_sync(peer.capabilities)
                        && ev.target.matches(peer.player_id, peer.routing_bucket)
                    {
                        out.push(PresentationDelivery {
                            recipient: peer.player_id,
                            msg: msg.clone(),
                        });
                    }
                }
            }
        }
        out
    }

    /// Periodic server tick: reaps completed events (honoring `SnapToEndState` grace window)
    /// and emits periodic `ClockSync` beacons when active events are present.
    ///
    /// Performs **zero per-tick heap allocations** when `out` is reused by the caller.
    pub fn tick(
        &mut self,
        server_now_ms: u64,
        peers: &[PresentationPeer],
        out: &mut Vec<PresentationDelivery>,
    ) {
        out.clear();
        self.scratch_expired_ids.clear();

        for ev in self.events.values_mut() {
            let (_, completed) = ev.evaluate_media_at(server_now_ms);
            if completed {
                let completed_at = *ev.completed_at_server_ms.get_or_insert(server_now_ms);
                let grace = match ev.late_policy {
                    LateArrivalPolicy::SnapToEndState => SNAP_TO_END_GRACE_MS,
                    _ => 0,
                };
                if server_now_ms.saturating_sub(completed_at) >= grace {
                    self.scratch_expired_ids.push(ev.event_id);
                }
            }
        }

        // Drain expired IDs without allocating.
        while let Some(id) = self.scratch_expired_ids.pop() {
            self.remove_event(id);
        }

        if self.clock_sync_interval_ms > 0
            && !self.events.is_empty()
            && server_now_ms.saturating_sub(self.last_clock_sync_ms) >= self.clock_sync_interval_ms
        {
            self.last_clock_sync_ms = server_now_ms;
            self.clock_sync_seq = self.clock_sync_seq.wrapping_add(1);
            let msg = PresentationWireMsg::ClockSync {
                server_ms: server_now_ms,
                sequence: self.clock_sync_seq,
            };
            for peer in peers {
                if peer_supports_presentation_sync(peer.capabilities) {
                    out.push(PresentationDelivery {
                        recipient: peer.player_id,
                        msg: msg.clone(),
                    });
                }
            }
        }
    }

    fn get_owned_mut(
        &mut self,
        requester: &str,
        event_id: u64,
    ) -> Result<&mut ManagedPresentation, PresentationSchedulerError> {
        let Some(ev) = self.events.get_mut(&event_id) else {
            return Err(PresentationSchedulerError::NotFound(event_id));
        };
        if requester != "*" && ev.owner_resource != requester {
            return Err(PresentationSchedulerError::NotOwner {
                event_id,
                requester: requester.to_owned(),
                owner: ev.owner_resource.clone(),
            });
        }
        Ok(ev)
    }

    fn remove_event(&mut self, event_id: u64) -> Option<ManagedPresentation> {
        let removed = self.events.remove(&event_id)?;
        if let Some(count) = self
            .resource_counts
            .get_mut(removed.owner_resource.as_str())
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.resource_counts.remove(removed.owner_resource.as_str());
            }
        }
        Some(removed)
    }
}

fn collect_target_deliveries(
    target: &PresentationTarget,
    peers: &[PresentationPeer],
    msg: &PresentationWireMsg,
) -> Vec<PresentationDelivery> {
    let mut out = Vec::new();
    for peer in peers {
        if peer_supports_presentation_sync(peer.capabilities)
            && target.matches(peer.player_id, peer.routing_bucket)
        {
            out.push(PresentationDelivery {
                recipient: peer.player_id,
                msg: msg.clone(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::CAP_PRESENTATION_SYNC;

    fn capable_peer(id: u16, bucket: u32) -> PresentationPeer {
        PresentationPeer {
            player_id: PlayerId(id),
            routing_bucket: bucket,
            capabilities: Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
        }
    }

    fn legacy_peer(id: u16, bucket: u32) -> PresentationPeer {
        PresentationPeer {
            player_id: PlayerId(id),
            routing_bucket: bucket,
            capabilities: Lmp3Capabilities::NONE,
        }
    }

    fn countdown_req(
        start_server_ms: u64,
        target: PresentationTarget,
    ) -> SchedulePresentationRequest {
        SchedulePresentationRequest {
            start_server_ms,
            duration_ms: 5_000,
            initial_media_ms: 0,
            start_paused: false,
            looping: false,
            control_caps: None,
            late_policy: LateArrivalPolicy::SeekToLive,
            drift_config: DriftCorrectionConfig::default(),
            kind: PresentationKind::Countdown {
                step_interval_ms: 1_000,
                label: "ready_go".to_owned(),
            },
            target,
        }
    }

    #[test]
    fn bucket_targeting_and_legacy_capability_gating() {
        let mut sched = PresentationScheduler::new();
        let peers = [capable_peer(1, 0), capable_peer(2, 7), legacy_peer(3, 7)];
        let (id, deliveries) = sched
            .schedule(
                "cinematic_core",
                countdown_req(10_000, PresentationTarget::Bucket(7)),
                &peers,
            )
            .unwrap();
        assert_eq!(id, 1);
        // Only player 2 (bucket 7 + CAP_PRESENTATION_SYNC) receives it; player 1 is bucket 0, player 3 is legacy.
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].recipient, PlayerId(2));
    }

    #[test]
    fn pause_resume_seek_cancel_enforce_ownership_and_caps() {
        let mut sched = PresentationScheduler::new();
        let peers = [capable_peer(1, 0)];
        let (id, _) = sched
            .schedule(
                "res_a",
                countdown_req(1_000, PresentationTarget::All),
                &peers,
            )
            .unwrap();

        // Another resource cannot pause it.
        assert!(matches!(
            sched.pause("res_b", id, 2_500, &peers),
            Err(PresentationSchedulerError::NotOwner { .. })
        ));

        // Owner pauses at 2500ms -> media pos 1500ms.
        let p = sched.pause("res_a", id, 2_500, &peers).unwrap();
        assert!(matches!(
            p[0].msg,
            PresentationWireMsg::Pause {
                media_pos_ms: 1_500,
                revision: 2,
                ..
            }
        ));
        // Double pause fails.
        assert!(matches!(
            sched.pause("res_a", id, 2_600, &peers),
            Err(PresentationSchedulerError::InvalidState { .. })
        ));
        // Resume at 4000ms preserves 1500ms media pos.
        let r = sched.resume("res_a", id, 4_000, &peers).unwrap();
        assert!(matches!(
            r[0].msg,
            PresentationWireMsg::Resume {
                start_server_ms: 4_000,
                media_pos_ms: 1_500,
                revision: 3,
                ..
            }
        ));
        // Seek to 3200ms.
        let s = sched.seek("res_a", id, 3_200, 4_200, &peers).unwrap();
        assert!(matches!(
            s[0].msg,
            PresentationWireMsg::Seek {
                target_media_ms: 3_200,
                revision: 4,
                ..
            }
        ));
        // Cancel cleans up table.
        let c = sched
            .cancel(
                "res_a",
                id,
                PresentationCancelReason::ScriptRequested,
                4_500,
                &peers,
            )
            .unwrap();
        assert!(matches!(
            c[0].msg,
            PresentationWireMsg::Cancel {
                reason: PresentationCancelReason::ScriptRequested,
                revision: 5,
                ..
            }
        ));
        assert_eq!(sched.active_count(), 0);
        assert_eq!(sched.resource_event_count("res_a"), 0);
    }

    #[test]
    fn auto_cancels_on_disconnect_resource_stop_and_bucket_change() {
        let mut sched = PresentationScheduler::new();
        let peers = [capable_peer(1, 5), capable_peer(2, 5)];
        let (solo_id, _) = sched
            .schedule(
                "res_a",
                countdown_req(1_000, PresentationTarget::Players(vec![PlayerId(1)])),
                &peers,
            )
            .unwrap();
        let (bucket_id, _) = sched
            .schedule(
                "res_a",
                countdown_req(1_000, PresentationTarget::Bucket(5)),
                &peers,
            )
            .unwrap();

        // Player 1 disconnects -> solo_id auto-cancels, bucket_id stays alive.
        let auto = sched.on_player_disconnect(PlayerId(1));
        assert_eq!(auto, vec![solo_id]);
        assert_eq!(sched.active_count(), 1);

        // Player 2 leaves bucket 5 -> receives Cancel(WorldOrBucketChanged).
        let move_msgs = sched.on_player_bucket_change(
            PlayerId(2),
            5,
            0,
            Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
            2_000,
        );
        assert_eq!(move_msgs.len(), 1);
        assert!(matches!(
            move_msgs[0].msg,
            PresentationWireMsg::Cancel {
                event_id,
                reason: PresentationCancelReason::WorldOrBucketChanged,
                ..
            } if event_id == bucket_id
        ));

        // Stopping res_a cancels bucket_id and frees resource count.
        let stop_msgs = sched.on_resource_stop("res_a", 2_500, &peers);
        assert_eq!(stop_msgs.len(), 2);
        assert_eq!(sched.active_count(), 0);
        assert_eq!(sched.resource_event_count("res_a"), 0);
    }
}

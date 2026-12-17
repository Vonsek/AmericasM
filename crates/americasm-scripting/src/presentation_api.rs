//! Language-agnostic scripting API bridges & canonical metadata for
//! F11 Synchronized Cinematic & Presentation Events.
//!
//! Keeps [`crate::ScriptHostApi`] decoupled and lets Lua/JS/WASM runtimes expose consistent,
//! bounded, server-authoritative presentation scheduling primitives without any roleplay or
//! minigame-specific assumptions.

use std::sync::Mutex;

use americasm_proto::{
    DriftCorrectionConfig, LateArrivalPolicy, PlayerId, PresentationCancelReason,
    PresentationControlCaps, PresentationKind,
};

use crate::{ApiDocEntry, ApiParamDoc, ScriptError};

/// Target selector passed by scripts when scheduling a synchronized presentation event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScriptPresentationTarget {
    All,
    Bucket(u32),
    Players(Vec<PlayerId>),
    BucketPlayers {
        routing_bucket: u32,
        players: Vec<PlayerId>,
    },
}

/// Scripting-layer command queued for the server's `PresentationScheduler`.
#[derive(Clone, Debug, PartialEq)]
pub enum PresentationScriptOp {
    Schedule {
        resource: String,
        client_handle: u64,
        start_delay_ms: u64,
        duration_ms: u32,
        initial_media_ms: u32,
        start_paused: bool,
        looping: bool,
        control_caps: Option<PresentationControlCaps>,
        late_policy: LateArrivalPolicy,
        drift_config: DriftCorrectionConfig,
        kind: PresentationKind,
        target: ScriptPresentationTarget,
    },
    Pause {
        resource: String,
        event_id: u64,
    },
    Resume {
        resource: String,
        event_id: u64,
        start_delay_ms: u64,
    },
    Seek {
        resource: String,
        event_id: u64,
        target_media_ms: u32,
    },
    Cancel {
        resource: String,
        event_id: u64,
        reason: PresentationCancelReason,
    },
}

/// Host bridge allowing script runtimes to schedule and control synchronized presentation events.
pub trait PresentationBridge: Send + Sync {
    fn schedule_presentation(
        &self,
        resource: &str,
        start_delay_ms: u64,
        duration_ms: u32,
        kind: PresentationKind,
        late_policy: LateArrivalPolicy,
        target: ScriptPresentationTarget,
    ) -> Result<u64, ScriptError>;

    fn pause_presentation(&self, resource: &str, event_id: u64) -> Result<(), ScriptError>;

    fn resume_presentation(
        &self,
        resource: &str,
        event_id: u64,
        start_delay_ms: u64,
    ) -> Result<(), ScriptError>;

    fn seek_presentation(
        &self,
        resource: &str,
        event_id: u64,
        target_media_ms: u32,
    ) -> Result<(), ScriptError>;

    fn cancel_presentation(&self, resource: &str, event_id: u64) -> Result<(), ScriptError>;
}

/// Maximum queued presentation script operations drained per server tick.
pub const MAX_PRESENTATION_OPS_PER_TICK: usize = 256;

/// Thread-safe in-memory [`PresentationBridge`] queuing validated script operations for the server.
#[derive(Debug, Default)]
pub struct QueuedPresentationBridge {
    inner: Mutex<QueuedPresentationInner>,
}

#[derive(Debug)]
struct QueuedPresentationInner {
    next_handle: u64,
    ops: Vec<PresentationScriptOp>,
}

impl Default for QueuedPresentationInner {
    fn default() -> Self {
        Self {
            next_handle: 1,
            ops: Vec::new(),
        }
    }
}

impl QueuedPresentationBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drains all queued presentation operations for application on the server tick.
    pub fn drain_ops(&self) -> Vec<PresentationScriptOp> {
        let mut guard = self.inner.lock().expect("presentation bridge lock");
        std::mem::take(&mut guard.ops)
    }

    /// Schedules an event with full control/drift/looping/pause options.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_presentation_full(
        &self,
        resource: &str,
        start_delay_ms: u64,
        duration_ms: u32,
        initial_media_ms: u32,
        start_paused: bool,
        looping: bool,
        control_caps: Option<PresentationControlCaps>,
        late_policy: LateArrivalPolicy,
        drift_config: DriftCorrectionConfig,
        kind: PresentationKind,
        target: ScriptPresentationTarget,
    ) -> Result<u64, ScriptError> {
        if resource.is_empty() {
            return Err(ScriptError::InvalidPayload(
                "resource name cannot be empty".to_owned(),
            ));
        }
        if duration_ms == 0 {
            return Err(ScriptError::InvalidPayload(
                "presentation duration_ms must be > 0".to_owned(),
            ));
        }
        if initial_media_ms > duration_ms {
            return Err(ScriptError::InvalidPayload(
                "initial_media_ms cannot exceed duration_ms".to_owned(),
            ));
        }
        let caps = control_caps.unwrap_or_else(|| kind.default_control_caps());
        if start_paused && !caps.contains(PresentationControlCaps::CAN_PAUSE) {
            return Err(ScriptError::InvalidPayload(
                "start_paused requires CAN_PAUSE capability".to_owned(),
            ));
        }
        if looping && !caps.contains(PresentationControlCaps::CAN_LOOP) {
            return Err(ScriptError::InvalidPayload(
                "looping requires CAN_LOOP capability".to_owned(),
            ));
        }
        kind.validate()
            .map_err(|e| ScriptError::InvalidPayload(e.to_string()))?;

        let mut guard = self.inner.lock().expect("presentation bridge lock");
        if guard.ops.len() >= MAX_PRESENTATION_OPS_PER_TICK {
            return Err(ScriptError::SandboxViolation(format!(
                "presentation op queue exceeded {MAX_PRESENTATION_OPS_PER_TICK} ops/tick"
            )));
        }
        let handle = guard.next_handle;
        guard.next_handle = guard.next_handle.wrapping_add(1).max(1);
        guard.ops.push(PresentationScriptOp::Schedule {
            resource: resource.to_owned(),
            client_handle: handle,
            start_delay_ms,
            duration_ms,
            initial_media_ms,
            start_paused,
            looping,
            control_caps,
            late_policy,
            drift_config: drift_config.sanitized(),
            kind,
            target,
        });
        Ok(handle)
    }
}

impl PresentationBridge for QueuedPresentationBridge {
    fn schedule_presentation(
        &self,
        resource: &str,
        start_delay_ms: u64,
        duration_ms: u32,
        kind: PresentationKind,
        late_policy: LateArrivalPolicy,
        target: ScriptPresentationTarget,
    ) -> Result<u64, ScriptError> {
        self.schedule_presentation_full(
            resource,
            start_delay_ms,
            duration_ms,
            0,
            false,
            false,
            None,
            late_policy,
            DriftCorrectionConfig::default(),
            kind,
            target,
        )
    }

    fn pause_presentation(&self, resource: &str, event_id: u64) -> Result<(), ScriptError> {
        if resource.is_empty() {
            return Err(ScriptError::InvalidPayload(
                "resource name cannot be empty".to_owned(),
            ));
        }
        if event_id == 0 {
            return Err(ScriptError::InvalidPayload(
                "event_id must be > 0".to_owned(),
            ));
        }
        let mut guard = self.inner.lock().expect("presentation bridge lock");
        if guard.ops.len() >= MAX_PRESENTATION_OPS_PER_TICK {
            return Err(ScriptError::SandboxViolation(format!(
                "presentation op queue exceeded {MAX_PRESENTATION_OPS_PER_TICK} ops/tick"
            )));
        }
        guard.ops.push(PresentationScriptOp::Pause {
            resource: resource.to_owned(),
            event_id,
        });
        Ok(())
    }

    fn resume_presentation(
        &self,
        resource: &str,
        event_id: u64,
        start_delay_ms: u64,
    ) -> Result<(), ScriptError> {
        if resource.is_empty() {
            return Err(ScriptError::InvalidPayload(
                "resource name cannot be empty".to_owned(),
            ));
        }
        if event_id == 0 {
            return Err(ScriptError::InvalidPayload(
                "event_id must be > 0".to_owned(),
            ));
        }
        let mut guard = self.inner.lock().expect("presentation bridge lock");
        if guard.ops.len() >= MAX_PRESENTATION_OPS_PER_TICK {
            return Err(ScriptError::SandboxViolation(format!(
                "presentation op queue exceeded {MAX_PRESENTATION_OPS_PER_TICK} ops/tick"
            )));
        }
        guard.ops.push(PresentationScriptOp::Resume {
            resource: resource.to_owned(),
            event_id,
            start_delay_ms,
        });
        Ok(())
    }

    fn seek_presentation(
        &self,
        resource: &str,
        event_id: u64,
        target_media_ms: u32,
    ) -> Result<(), ScriptError> {
        if resource.is_empty() {
            return Err(ScriptError::InvalidPayload(
                "resource name cannot be empty".to_owned(),
            ));
        }
        if event_id == 0 {
            return Err(ScriptError::InvalidPayload(
                "event_id must be > 0".to_owned(),
            ));
        }
        let mut guard = self.inner.lock().expect("presentation bridge lock");
        if guard.ops.len() >= MAX_PRESENTATION_OPS_PER_TICK {
            return Err(ScriptError::SandboxViolation(format!(
                "presentation op queue exceeded {MAX_PRESENTATION_OPS_PER_TICK} ops/tick"
            )));
        }
        guard.ops.push(PresentationScriptOp::Seek {
            resource: resource.to_owned(),
            event_id,
            target_media_ms,
        });
        Ok(())
    }

    fn cancel_presentation(&self, resource: &str, event_id: u64) -> Result<(), ScriptError> {
        if resource.is_empty() {
            return Err(ScriptError::InvalidPayload(
                "resource name cannot be empty".to_owned(),
            ));
        }
        if event_id == 0 {
            return Err(ScriptError::InvalidPayload(
                "event_id must be > 0".to_owned(),
            ));
        }
        let mut guard = self.inner.lock().expect("presentation bridge lock");
        if guard.ops.len() >= MAX_PRESENTATION_OPS_PER_TICK {
            return Err(ScriptError::SandboxViolation(format!(
                "presentation op queue exceeded {MAX_PRESENTATION_OPS_PER_TICK} ops/tick"
            )));
        }
        guard.ops.push(PresentationScriptOp::Cancel {
            resource: resource.to_owned(),
            event_id,
            reason: PresentationCancelReason::ScriptRequested,
        });
        Ok(())
    }
}

/// Canonical API documentation entries for F11 presentation scripting natives.
pub const PRESENTATION_API_DOCS: &[ApiDocEntry] = &[
    ApiDocEntry {
        name: "SchedulePresentationEvent",
        category: "Presentation",
        side: "server",
        summary: "Schedules a server-time-synchronized countdown, animation, audio cue, camera hook, or cinematic cue for targeted recipients or routing buckets.",
        params: &[ApiParamDoc {
            name: "spec",
            lua_type: "table",
            description: "Event kind, duration_ms, start_delay_ms, late_policy, drift_config, and target scope.",
        }],
        returns: "integer",
        example: "local id = SchedulePresentationEvent({ kind = 'countdown', duration_ms = 3000, step_interval_ms = 1000, label = 'start', bucket = 7 })",
    },
    ApiDocEntry {
        name: "PausePresentationEvent",
        category: "Presentation",
        side: "server",
        summary: "Authoritatively pauses an active synchronized presentation event owned by this resource.",
        params: &[ApiParamDoc {
            name: "eventId",
            lua_type: "integer",
            description: "Handle returned by SchedulePresentationEvent.",
        }],
        returns: "boolean",
        example: "PausePresentationEvent(id)",
    },
    ApiDocEntry {
        name: "ResumePresentationEvent",
        category: "Presentation",
        side: "server",
        summary: "Resumes a paused synchronized presentation event at an optional future server delay.",
        params: &[
            ApiParamDoc {
                name: "eventId",
                lua_type: "integer",
                description: "Handle returned by SchedulePresentationEvent.",
            },
            ApiParamDoc {
                name: "startDelayMs",
                lua_type: "integer?",
                description: "Optional lead time in ms before resuming playback.",
            },
        ],
        returns: "boolean",
        example: "ResumePresentationEvent(id, 250)",
    },
    ApiDocEntry {
        name: "SeekPresentationEvent",
        category: "Presentation",
        side: "server",
        summary: "Authoritatively seeks an active or paused presentation event to a specific media millisecond.",
        params: &[
            ApiParamDoc {
                name: "eventId",
                lua_type: "integer",
                description: "Handle returned by SchedulePresentationEvent.",
            },
            ApiParamDoc {
                name: "mediaPosMs",
                lua_type: "integer",
                description: "Target media timestamp in milliseconds.",
            },
        ],
        returns: "boolean",
        example: "SeekPresentationEvent(id, 1500)",
    },
    ApiDocEntry {
        name: "CancelPresentationEvent",
        category: "Presentation",
        side: "server",
        summary: "Cancels an active presentation event immediately across all targeted clients.",
        params: &[ApiParamDoc {
            name: "eventId",
            lua_type: "integer",
            description: "Handle returned by SchedulePresentationEvent.",
        }],
        returns: "boolean",
        example: "CancelPresentationEvent(id)",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_presentation_bridge_validates_and_bounds_ops() {
        let bridge = QueuedPresentationBridge::new();
        let h = bridge
            .schedule_presentation(
                "cine_res",
                200,
                3_000,
                PresentationKind::Countdown {
                    step_interval_ms: 1_000,
                    label: "t_minus".to_owned(),
                },
                LateArrivalPolicy::SeekToLive,
                ScriptPresentationTarget::Bucket(4),
            )
            .expect("valid schedule");
        assert_eq!(h, 1);

        bridge.pause_presentation("cine_res", h).unwrap();
        bridge.resume_presentation("cine_res", h, 100).unwrap();
        bridge.seek_presentation("cine_res", h, 1_500).unwrap();
        bridge.cancel_presentation("cine_res", h).unwrap();

        // Zero duration rejected.
        assert!(
            bridge
                .schedule_presentation(
                    "cine_res",
                    0,
                    0,
                    PresentationKind::CinematicCue {
                        cue_tag: "cue".to_owned(),
                        metadata: Vec::new(),
                    },
                    LateArrivalPolicy::SeekToLive,
                    ScriptPresentationTarget::All,
                )
                .is_err()
        );

        let ops = bridge.drain_ops();
        assert_eq!(ops.len(), 5);
        assert!(bridge.drain_ops().is_empty());
    }

    #[test]
    fn queued_presentation_bridge_enforces_per_tick_cap() {
        let bridge = QueuedPresentationBridge::new();
        for _ in 0..MAX_PRESENTATION_OPS_PER_TICK {
            bridge.cancel_presentation("res", 1).unwrap();
        }
        assert!(matches!(
            bridge.cancel_presentation("res", 1),
            Err(ScriptError::SandboxViolation(_))
        ));
    }
}

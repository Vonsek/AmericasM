//! Language-agnostic scripting API queue, validation helpers, and canonical API metadata
//! for independent instance environments (F09) and instance-scoped shared state (F10).
//!
//! All server-side mutations are capability-gated by [`ResourceCapability::RoutingBuckets`]
//! and bounded by [`MAX_PENDING_INSTANCE_OPS`] so a misbehaving script can never cause
//! unbounded memory growth on a tick.

use std::sync::Arc;

use americasm_proto::instance_state::{
    MAX_INSTANCE_VAR_VALUE_BYTES, bag_value_payload_bytes, canonical_weather_hash,
};
use americasm_proto::{BagValue, MAX_BAG_KEY_LEN, MAX_BAG_STR_LEN};
use americasm_resources::{CapabilitiesManifest, ResourceCapability};

use crate::ScriptError;
use crate::docs::{ApiDocEntry, ApiParamDoc};
use crate::host::CapabilityPolicy;

/// Hard cap on queued instance environment / state operations per tick.
pub const MAX_PENDING_INSTANCE_OPS: usize = 512;

/// Maximum weather transition duration accepted from scripts (seconds).
pub const MAX_SCRIPT_WEATHER_TRANSITION_SECS: f32 = 3600.0;

/// Maximum instance clock time scale multiplier accepted from scripts.
pub const MAX_SCRIPT_TIME_SCALE: f32 = 60.0;

/// Maximum instance variable change handlers registered in a script runtime.
pub const MAX_INSTANCE_VAR_HANDLERS: usize = 256;

/// Queued server-side instance variable mutation emitted by Lua or JS resources (F10).
#[derive(Clone, Debug, PartialEq)]
pub enum InstanceVarOp {
    Set {
        bucket: u32,
        key: String,
        value: BagValue,
    },
    Remove {
        bucket: u32,
        key: String,
    },
    ClearBucket {
        bucket: u32,
    },
}

/// Resource-attributed instance variable operation.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedInstanceVarOp {
    pub resource: Arc<str>,
    pub op: InstanceVarOp,
}

/// Bounded per-tick queue for script-initiated instance variable mutations (F10).
#[derive(Clone, Debug, Default)]
pub struct InstanceVarOpQueue {
    ops: Vec<QueuedInstanceVarOp>,
    dropped: u64,
}

impl InstanceVarOpQueue {
    pub fn new() -> Self {
        Self {
            ops: Vec::with_capacity(16),
            dropped: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[inline]
    pub const fn dropped_count(&self) -> u64 {
        self.dropped
    }

    /// Enqueues a capability-checked [`InstanceVarOp`] (`ResourceCapability::RoutingBuckets`).
    pub fn push_checked(
        &mut self,
        policy: &CapabilityPolicy,
        resource: &Arc<str>,
        api_version: u32,
        caps: &CapabilitiesManifest,
        op: InstanceVarOp,
    ) -> Result<bool, ScriptError> {
        policy.check(
            resource,
            api_version,
            caps,
            ResourceCapability::RoutingBuckets,
        )?;
        if self.ops.len() >= MAX_PENDING_INSTANCE_OPS {
            self.dropped = self.dropped.saturating_add(1);
            return Ok(false);
        }
        self.ops.push(QueuedInstanceVarOp {
            resource: Arc::clone(resource),
            op,
        });
        Ok(true)
    }

    /// Drains all queued operations into `out` (zero steady-state allocs when `out` has capacity).
    pub fn drain_into(&mut self, out: &mut Vec<QueuedInstanceVarOp>) {
        out.clear();
        out.append(&mut self.ops);
    }

    /// Purges queued operations belonging to a stopped/reloaded resource.
    pub fn purge_resource(&mut self, resource: &str) {
        self.ops.retain(|entry| entry.resource.as_ref() != resource);
    }
}

/// Registered script-side instance variable change handler filter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceVarHandlerEntry {
    pub id: u64,
    pub resource: Arc<str>,
    pub key_filter: Option<String>,
    pub bucket_filter: Option<u32>,
}

/// Bounded registry for script-side `AddInstanceVarChangeHandler` / `RemoveInstanceVarChangeHandler`
/// subscriptions with resource-scoped cleanup and zero-allocation matching.
#[derive(Clone, Debug, Default)]
pub struct InstanceVarHandlerRegistry {
    handlers: Vec<InstanceVarHandlerEntry>,
    next_id: u64,
}

impl InstanceVarHandlerRegistry {
    pub fn new() -> Self {
        Self {
            handlers: Vec::new(),
            next_id: 1,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    pub fn add_handler(
        &mut self,
        resource: Arc<str>,
        key_filter: Option<String>,
        bucket_filter: Option<u32>,
    ) -> Result<u64, ScriptError> {
        if self.handlers.len() >= MAX_INSTANCE_VAR_HANDLERS {
            return Err(ScriptError::SandboxViolation(format!(
                "maximum instance variable change handlers ({MAX_INSTANCE_VAR_HANDLERS}) exceeded"
            )));
        }
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        self.handlers.push(InstanceVarHandlerEntry {
            id,
            resource,
            key_filter: key_filter.filter(|s| !s.is_empty()),
            bucket_filter,
        });
        Ok(id)
    }

    pub fn remove_handler(&mut self, id: u64) -> bool {
        if let Some(pos) = self.handlers.iter().position(|h| h.id == id) {
            self.handlers.swap_remove(pos);
            true
        } else {
            false
        }
    }

    pub fn remove_resource(&mut self, resource: &str) -> usize {
        let before = self.handlers.len();
        self.handlers.retain(|h| h.resource.as_ref() != resource);
        before - self.handlers.len()
    }

    /// Populates `out_ids` with every handler matching `(bucket, key)` (zero allocs when warm).
    pub fn matching_handlers(&self, bucket: u32, key: &str, out_ids: &mut Vec<u64>) {
        out_ids.clear();
        for h in &self.handlers {
            let key_ok = h.key_filter.as_deref().is_none_or(|f| f == key);
            let bucket_ok = h.bucket_filter.is_none_or(|b| b == bucket);
            if key_ok && bucket_ok {
                out_ids.push(h.id);
            }
        }
    }
}

/// Validates a script-supplied instance variable key against `max_len` (clamped to `MAX_BAG_KEY_LEN`).
pub fn validate_instance_var_key(key: &str, max_len: usize) -> Result<(), ScriptError> {
    let limit = max_len.clamp(1, MAX_BAG_KEY_LEN);
    if key.is_empty() || key.len() > limit {
        return Err(ScriptError::InvalidPayload(format!(
            "instance variable key must be 1..={limit} bytes"
        )));
    }
    Ok(())
}

/// Validates a script-supplied instance variable value against `max_bytes` (and `MAX_BAG_STR_LEN`
/// for string values to guarantee wire encodability).
pub fn validate_instance_var_value(value: &BagValue, max_bytes: usize) -> Result<(), ScriptError> {
    let limit = max_bytes.clamp(1, MAX_INSTANCE_VAR_VALUE_BYTES);
    let Some(bytes) = bag_value_payload_bytes(value) else {
        return Err(ScriptError::InvalidPayload(
            "instance variable float value must be finite".to_owned(),
        ));
    };
    if let BagValue::Str(s) = value
        && s.len() > MAX_BAG_STR_LEN
    {
        return Err(ScriptError::PayloadTooLarge {
            got: s.len(),
            max: MAX_BAG_STR_LEN.min(limit),
        });
    }
    if bytes > limit {
        return Err(ScriptError::PayloadTooLarge {
            got: bytes,
            max: limit,
        });
    }
    Ok(())
}

/// Queued server-side instance environment mutation emitted by Lua or JS resources.
#[derive(Clone, Debug, PartialEq)]
pub enum InstanceEnvOp {
    SetWeather {
        bucket: u32,
        weather_hash: u32,
        transition_secs: f32,
    },
    ClearWeather {
        bucket: u32,
    },
    SetTime {
        bucket: u32,
        hour: u8,
        minute: u8,
        second: u8,
    },
    ClearTime {
        bucket: u32,
    },
    SetFreezeClock {
        bucket: u32,
        frozen: bool,
    },
    ClearFreezeClock {
        bucket: u32,
    },
    SetTimeScale {
        bucket: u32,
        scale: f32,
    },
    SetPopulation {
        bucket: u32,
        server_controls_population: Option<bool>,
        population_density: Option<f32>,
    },
    SetAutoCleanup {
        bucket: u32,
        auto_cleanup: bool,
    },
    ResetEnvironment {
        bucket: u32,
    },
    DestroyInstance {
        bucket: u32,
    },
}

/// Resource-attributed instance environment operation.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedInstanceEnvOp {
    pub resource: Arc<str>,
    pub op: InstanceEnvOp,
}

/// Bounded per-tick queue for script-initiated instance environment mutations.
#[derive(Clone, Debug, Default)]
pub struct InstanceEnvOpQueue {
    ops: Vec<QueuedInstanceEnvOp>,
    dropped: u64,
}

impl InstanceEnvOpQueue {
    pub fn new() -> Self {
        Self {
            ops: Vec::with_capacity(16),
            dropped: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[inline]
    pub const fn dropped_count(&self) -> u64 {
        self.dropped
    }

    /// Enqueues a capability-checked [`InstanceEnvOp`].
    ///
    /// Returns [`ScriptError::PermissionDenied`] if `resource` lacks
    /// [`ResourceCapability::RoutingBuckets`]. Drops (counting in `dropped`) if full.
    pub fn push_checked(
        &mut self,
        policy: &CapabilityPolicy,
        resource: &Arc<str>,
        api_version: u32,
        caps: &CapabilitiesManifest,
        op: InstanceEnvOp,
    ) -> Result<bool, ScriptError> {
        policy.check(
            resource,
            api_version,
            caps,
            ResourceCapability::RoutingBuckets,
        )?;
        if self.ops.len() >= MAX_PENDING_INSTANCE_OPS {
            self.dropped = self.dropped.saturating_add(1);
            return Ok(false);
        }
        self.ops.push(QueuedInstanceEnvOp {
            resource: Arc::clone(resource),
            op,
        });
        Ok(true)
    }

    /// Drains all queued operations into `out` without allocating when `out` has capacity.
    pub fn drain_into(&mut self, out: &mut Vec<QueuedInstanceEnvOp>) {
        out.clear();
        out.append(&mut self.ops);
    }

    /// Removes queued operations belonging to a stopped/reloaded resource.
    pub fn purge_resource(&mut self, resource: &str) {
        self.ops.retain(|entry| entry.resource.as_ref() != resource);
    }
}

/// Validates and parses a script weather name into its canonical `joaat` hash.
pub fn validate_script_weather_name(name: &str) -> Result<u32, ScriptError> {
    canonical_weather_hash(name).ok_or_else(|| {
        ScriptError::InvalidPayload(format!(
            "unknown weather preset '{}': expected canonical Leonida weather name (e.g. CLEAR, RAIN, THUNDER)",
            name.trim()
        ))
    })
}

/// Validates a script weather transition duration (seconds, finite, `0.0..=3600.0`).
pub fn validate_script_transition_secs(secs: f32) -> Result<f32, ScriptError> {
    if !secs.is_finite() || !(0.0..=MAX_SCRIPT_WEATHER_TRANSITION_SECS).contains(&secs) {
        return Err(ScriptError::InvalidPayload(format!(
            "invalid weather transition duration {secs}: must be finite in 0.0..={MAX_SCRIPT_WEATHER_TRANSITION_SECS}"
        )));
    }
    Ok(secs)
}

/// Validates a script time-of-day triple `(hour, minute, second)`.
pub fn validate_script_time(
    hour: i64,
    minute: i64,
    second: i64,
) -> Result<(u8, u8, u8), ScriptError> {
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return Err(ScriptError::InvalidPayload(format!(
            "invalid instance time {hour:02}:{minute:02}:{second:02}: expected 0..=23, 0..=59, 0..=59"
        )));
    }
    Ok((hour as u8, minute as u8, second as u8))
}

/// Validates a script clock time-scale multiplier (`0.0..=60.0`, finite).
pub fn validate_script_time_scale(scale: f32) -> Result<f32, ScriptError> {
    if !scale.is_finite() || !(0.0..=MAX_SCRIPT_TIME_SCALE).contains(&scale) {
        return Err(ScriptError::InvalidPayload(format!(
            "invalid instance time scale {scale}: must be finite in 0.0..={MAX_SCRIPT_TIME_SCALE}"
        )));
    }
    Ok(scale)
}

/// Canonical API documentation entries for F09 instance environment functions.
pub const INSTANCE_ENV_API_DOCS: &[ApiDocEntry] = &[
    ApiDocEntry {
        name: "SetInstanceWeather",
        category: "Instances",
        side: "server",
        summary: "Overrides weather for a specific routing bucket with an optional smooth transition duration in seconds (requires routing_buckets capability).",
        params: &[
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Target routing bucket ID.",
            },
            ApiParamDoc {
                name: "weatherName",
                lua_type: "string",
                description: "Canonical weather preset name (e.g. CLEAR, RAIN, THUNDER, FOGGY).",
            },
            ApiParamDoc {
                name: "transitionSecs?",
                lua_type: "number",
                description: "Optional smooth transition duration in seconds (0 = instant).",
            },
        ],
        returns: "boolean",
        example: "SetInstanceWeather(7, 'THUNDER', 15.0)",
    },
    ApiDocEntry {
        name: "ClearInstanceWeather",
        category: "Instances",
        side: "server",
        summary: "Clears a routing bucket's weather override so it inherits global weather again.",
        params: &[ApiParamDoc {
            name: "bucket",
            lua_type: "integer",
            description: "Target routing bucket ID.",
        }],
        returns: "nil",
        example: "ClearInstanceWeather(7)",
    },
    ApiDocEntry {
        name: "SetInstanceTime",
        category: "Instances",
        side: "server",
        summary: "Overrides time of day independently for a routing bucket.",
        params: &[
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Target routing bucket ID.",
            },
            ApiParamDoc {
                name: "hour",
                lua_type: "integer",
                description: "Hour (0..23).",
            },
            ApiParamDoc {
                name: "minute",
                lua_type: "integer",
                description: "Minute (0..59).",
            },
            ApiParamDoc {
                name: "second?",
                lua_type: "integer",
                description: "Optional second (0..59, defaults to 0).",
            },
        ],
        returns: "boolean",
        example: "SetInstanceTime(7, 23, 30, 0)",
    },
    ApiDocEntry {
        name: "ClearInstanceTime",
        category: "Instances",
        side: "server",
        summary: "Clears a routing bucket's time override so it inherits the global clock.",
        params: &[ApiParamDoc {
            name: "bucket",
            lua_type: "integer",
            description: "Target routing bucket ID.",
        }],
        returns: "nil",
        example: "ClearInstanceTime(7)",
    },
    ApiDocEntry {
        name: "SetInstanceClockFrozen",
        category: "Instances",
        side: "server",
        summary: "Freezes or unfreezes time progression independently for a routing bucket.",
        params: &[
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Target routing bucket ID.",
            },
            ApiParamDoc {
                name: "frozen",
                lua_type: "boolean",
                description: "True to pause the bucket's clock, false to advance it.",
            },
        ],
        returns: "nil",
        example: "SetInstanceClockFrozen(7, true)",
    },
    ApiDocEntry {
        name: "SetInstanceTimeScale",
        category: "Instances",
        side: "server",
        summary: "Sets the independent clock progression multiplier for a routing bucket (1.0 = normal).",
        params: &[
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Target routing bucket ID.",
            },
            ApiParamDoc {
                name: "scale",
                lua_type: "number",
                description: "Multiplier in 0.0..=60.0.",
            },
        ],
        returns: "nil",
        example: "SetInstanceTimeScale(7, 2.0)",
    },
    ApiDocEntry {
        name: "ResetInstanceEnvironment",
        category: "Instances",
        side: "server",
        summary: "Clears all environment overrides on a routing bucket so it inherits global settings.",
        params: &[ApiParamDoc {
            name: "bucket",
            lua_type: "integer",
            description: "Target routing bucket ID.",
        }],
        returns: "nil",
        example: "ResetInstanceEnvironment(7)",
    },
    ApiDocEntry {
        name: "DestroyInstance",
        category: "Instances",
        side: "server",
        summary: "Destroys an instance's environment overrides and shared state, retiring its generation so future reuse starts clean.",
        params: &[ApiParamDoc {
            name: "bucket",
            lua_type: "integer",
            description: "Target routing bucket ID.",
        }],
        returns: "boolean",
        example: "DestroyInstance(7)",
    },
];

/// Canonical API documentation entries for F10 instance-scoped shared variable functions.
pub const INSTANCE_STATE_API_DOCS: &[ApiDocEntry] = &[
    ApiDocEntry {
        name: "GetInstanceVar",
        category: "Instances",
        side: "shared",
        summary: "Reads an instance-scoped shared variable (server passes `(bucket, key)`; client reads its active routing bucket via `(key)`).",
        params: &[
            ApiParamDoc {
                name: "bucketOrKey",
                lua_type: "integer|string",
                description: "Routing bucket ID on server, or variable key on client.",
            },
            ApiParamDoc {
                name: "key?",
                lua_type: "string",
                description: "Variable key when called on server.",
            },
        ],
        returns: "any",
        example: "local phase = GetInstanceVar(7, 'heist_phase')",
    },
    ApiDocEntry {
        name: "SetInstanceVar",
        category: "Instances",
        side: "server",
        summary: "Sets a server-authoritative shared variable replicated strictly to players in `bucket` (requires routing_buckets capability).",
        params: &[
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Target routing bucket ID.",
            },
            ApiParamDoc {
                name: "key",
                lua_type: "string",
                description: "Variable key (1..=128 UTF-8 bytes).",
            },
            ApiParamDoc {
                name: "value",
                lua_type: "nil|boolean|integer|number|string",
                description: "Value to replicate (`nil` removes the key).",
            },
        ],
        returns: "boolean",
        example: "SetInstanceVar(7, 'heist_phase', 'vault_open')",
    },
    ApiDocEntry {
        name: "RemoveInstanceVar",
        category: "Instances",
        side: "server",
        summary: "Removes a shared variable from `bucket` and replicates the deletion to bucket occupants.",
        params: &[
            ApiParamDoc {
                name: "bucket",
                lua_type: "integer",
                description: "Target routing bucket ID.",
            },
            ApiParamDoc {
                name: "key",
                lua_type: "string",
                description: "Variable key to delete.",
            },
        ],
        returns: "boolean",
        example: "RemoveInstanceVar(7, 'heist_phase')",
    },
    ApiDocEntry {
        name: "ClearInstanceVars",
        category: "Instances",
        side: "server",
        summary: "Removes all shared variables in `bucket` without destroying the bucket's active generation.",
        params: &[ApiParamDoc {
            name: "bucket",
            lua_type: "integer",
            description: "Target routing bucket ID.",
        }],
        returns: "integer",
        example: "ClearInstanceVars(7)",
    },
    ApiDocEntry {
        name: "AddInstanceVarChangeHandler",
        category: "Instances",
        side: "shared",
        summary: "Registers a reactive callback invoked when an instance variable changes, filtered by optional key and/or routing bucket.",
        params: &[
            ApiParamDoc {
                name: "keyFilter",
                lua_type: "string?",
                description: "Exact key to watch, or `nil` for all keys.",
            },
            ApiParamDoc {
                name: "bucketFilter",
                lua_type: "integer?",
                description: "Routing bucket ID to watch, or `nil` for all buckets.",
            },
            ApiParamDoc {
                name: "handler",
                lua_type: "fun(bucket: integer, key: string, value: any, revision: integer)",
                description: "Callback invoked on change.",
            },
        ],
        returns: "integer",
        example: "local id = AddInstanceVarChangeHandler('heist_phase', 7, function(b, k, v) print(b, k, v) end)",
    },
    ApiDocEntry {
        name: "RemoveInstanceVarChangeHandler",
        category: "Instances",
        side: "shared",
        summary: "Unregisters a previously added instance variable change handler by cookie ID.",
        params: &[ApiParamDoc {
            name: "cookie",
            lua_type: "integer",
            description: "Handler ID returned by AddInstanceVarChangeHandler.",
        }],
        returns: "boolean",
        example: "RemoveInstanceVarChangeHandler(id)",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_enforces_routing_buckets_capability_and_bounds() {
        let mut q = InstanceEnvOpQueue::new();
        let policy = CapabilityPolicy::default();
        let res: Arc<str> = Arc::from("heist_interior");
        let denied_caps = CapabilitiesManifest::default();

        // V2 resource without routing_buckets capability is denied.
        let err = q
            .push_checked(
                &policy,
                &res,
                2,
                &denied_caps,
                InstanceEnvOp::SetFreezeClock {
                    bucket: 7,
                    frozen: true,
                },
            )
            .unwrap_err();
        assert!(matches!(err, ScriptError::PermissionDenied(_)));
        assert!(q.is_empty());

        // V2 resource with routing_buckets capability succeeds up to MAX_PENDING_INSTANCE_OPS.
        let allowed_caps = CapabilitiesManifest {
            routing_buckets: true,
            ..Default::default()
        };
        for i in 0..MAX_PENDING_INSTANCE_OPS {
            assert!(
                q.push_checked(
                    &policy,
                    &res,
                    2,
                    &allowed_caps,
                    InstanceEnvOp::SetFreezeClock {
                        bucket: i as u32,
                        frozen: true,
                    },
                )
                .unwrap()
            );
        }
        assert!(
            !q.push_checked(
                &policy,
                &res,
                2,
                &allowed_caps,
                InstanceEnvOp::ResetEnvironment { bucket: 999 },
            )
            .unwrap()
        );
        assert_eq!(q.len(), MAX_PENDING_INSTANCE_OPS);
        assert_eq!(q.dropped_count(), 1);

        let mut drained = Vec::new();
        q.drain_into(&mut drained);
        assert_eq!(drained.len(), MAX_PENDING_INSTANCE_OPS);
        assert!(q.is_empty());
    }

    #[test]
    fn validators_reject_invalid_weather_time_and_scale() {
        assert!(validate_script_weather_name("CLEAR").is_ok());
        assert!(validate_script_weather_name("thunder").is_ok());
        assert!(validate_script_weather_name("VOLCANO").is_err());

        assert_eq!(validate_script_time(23, 59, 59).unwrap(), (23, 59, 59));
        assert!(validate_script_time(24, 0, 0).is_err());
        assert!(validate_script_time(-1, 0, 0).is_err());
        assert!(validate_script_time(12, 60, 0).is_err());

        assert!(validate_script_transition_secs(0.0).is_ok());
        assert!(validate_script_transition_secs(-1.0).is_err());
        assert!(validate_script_transition_secs(f32::NAN).is_err());

        assert!(validate_script_time_scale(2.5).is_ok());
        assert!(validate_script_time_scale(-0.1).is_err());
        assert!(validate_script_time_scale(f32::INFINITY).is_err());
    }

    #[test]
    fn f10_var_queue_and_handler_registry_enforce_caps_and_filters() {
        let mut q = InstanceVarOpQueue::new();
        let policy = CapabilityPolicy::default();
        let res: Arc<str> = Arc::from("heist_vars");
        let denied = CapabilitiesManifest::default();
        let allowed = CapabilitiesManifest {
            routing_buckets: true,
            ..Default::default()
        };

        assert!(matches!(
            q.push_checked(
                &policy,
                &res,
                2,
                &denied,
                InstanceVarOp::Set {
                    bucket: 7,
                    key: "phase".into(),
                    value: BagValue::Int(1),
                },
            ),
            Err(ScriptError::PermissionDenied(_))
        ));
        assert!(
            q.push_checked(
                &policy,
                &res,
                2,
                &allowed,
                InstanceVarOp::Set {
                    bucket: 7,
                    key: "phase".into(),
                    value: BagValue::Int(1),
                },
            )
            .unwrap()
        );
        assert_eq!(q.len(), 1);
        q.purge_resource("heist_vars");
        assert!(q.is_empty());

        let mut reg = InstanceVarHandlerRegistry::new();
        let h_all = reg.add_handler(Arc::clone(&res), None, None).unwrap();
        let h_key = reg
            .add_handler(Arc::clone(&res), Some("phase".into()), None)
            .unwrap();
        let h_bucket = reg
            .add_handler(Arc::clone(&res), Some("phase".into()), Some(7))
            .unwrap();
        let h_other = reg
            .add_handler(Arc::from("other_res"), Some("phase".into()), Some(9))
            .unwrap();

        let mut matched = Vec::new();
        reg.matching_handlers(7, "phase", &mut matched);
        assert_eq!(matched, vec![h_all, h_key, h_bucket]);
        reg.matching_handlers(9, "phase", &mut matched);
        assert_eq!(matched, vec![h_all, h_key, h_other]);

        assert!(reg.remove_handler(h_key));
        assert_eq!(reg.remove_resource("heist_vars"), 2);
        assert_eq!(reg.len(), 1);

        assert!(validate_instance_var_key("valid_key", 64).is_ok());
        assert!(validate_instance_var_key("", 64).is_err());
        assert!(validate_instance_var_key(&"k".repeat(65), 64).is_err());
        assert!(validate_instance_var_value(&BagValue::Float(f64::NAN), 64).is_err());
        assert!(validate_instance_var_value(&BagValue::Bytes(vec![0; 65]), 64).is_err());
    }
}

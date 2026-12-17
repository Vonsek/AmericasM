//! Runtime validation engine, resource schema registry, and Lua / TypeScript / JS binding
//! generators for AmericasM optional typed network events (F12).
//!
//! Security & compatibility guarantees:
//! - Untyped resources and undeclared events pass through untouched (100% backward compatible).
//! - Typed events are validated **before** any Lua, JS, or WASM handler executes, rejecting
//!   malformed payloads, direction violations, version mismatches, oversized payloads,
//!   collection-limit overflows, unknown fields, and non-finite floats with exact field paths.
//! - Typed event validation **complements** server-side authorization (ACE permissions, ownership,
//!   proximity, economy/inventory checks) and must NEVER be treated as a substitute for it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use americasm_resources::{
    DEFAULT_TYPED_MAP_KEY_MAX_LEN, DEFAULT_TYPED_STRING_MAX_LEN, EventDirection, EventFieldSpec,
    EventFieldType, TypedEventSpec, TypedEventsManifest,
};

use crate::{ScriptError, ScriptValue, validate_script_args};

/// Reserved wire envelope key carrying the integer event schema version.
pub const TYPED_EVENT_ENVELOPE_VERSION_KEY: &str = "__am_typed_v";

/// Reserved wire envelope key carrying named fields as a `ScriptValue::Map`.
pub const TYPED_EVENT_ENVELOPE_FIELDS_KEY: &str = "fields";

/// Reserved wire envelope key carrying positional arguments as a `ScriptValue::Array`.
pub const TYPED_EVENT_ENVELOPE_ARGS_KEY: &str = "args";

/// Maximum number of individual field violations collected in a single validation error.
pub const MAX_REPORTED_VIOLATIONS: usize = 16;

/// Machine-readable reason code for a single typed-event validation failure.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ValidationErrorCode {
    DirectionMismatch,
    VersionMismatch,
    PayloadTooLarge,
    MaxDepthExceeded,
    MissingRequired,
    TypeMismatch,
    OutOfRange,
    StringLength,
    NonAsciiString,
    BytesLength,
    CollectionLimit,
    InvalidEnum,
    UnknownField,
    NonFiniteFloat,
    UnexpectedExtraArgs,
    InvalidEnvelope,
    AuthorizationDenied,
}

impl ValidationErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectionMismatch => "direction_mismatch",
            Self::VersionMismatch => "version_mismatch",
            Self::PayloadTooLarge => "payload_too_large",
            Self::MaxDepthExceeded => "max_depth_exceeded",
            Self::MissingRequired => "missing_required",
            Self::TypeMismatch => "type_mismatch",
            Self::OutOfRange => "out_of_range",
            Self::StringLength => "string_length",
            Self::NonAsciiString => "non_ascii_string",
            Self::BytesLength => "bytes_length",
            Self::CollectionLimit => "collection_limit",
            Self::InvalidEnum => "invalid_enum",
            Self::UnknownField => "unknown_field",
            Self::NonFiniteFloat => "non_finite_float",
            Self::UnexpectedExtraArgs => "unexpected_extra_args",
            Self::InvalidEnvelope => "invalid_envelope",
            Self::AuthorizationDenied => "authorization_denied",
        }
    }
}

/// Exact field-path violation reported to resource developers on typed-event rejection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldViolation {
    /// Exact field path (e.g. `quantity`, `meta.shop_id`, `items[2].price`, `$version`, `$payload`).
    pub path: String,
    pub code: ValidationErrorCode,
    pub expected: String,
    pub got: String,
    pub message: String,
}

/// Complete developer-facing error returned when a typed network event fails validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypedEventValidationError {
    pub event_name: String,
    pub resource: String,
    pub direction: EventDirection,
    pub version_expected: (u32, u32),
    pub version_got: Option<u32>,
    pub violations: Vec<FieldViolation>,
}

impl TypedEventValidationError {
    /// Converts this validation error into the appropriate [`ScriptError`] variant.
    pub fn to_script_error(&self) -> ScriptError {
        if self
            .violations
            .iter()
            .any(|v| v.code == ValidationErrorCode::AuthorizationDenied)
        {
            return ScriptError::PermissionDenied(self.to_string());
        }
        ScriptError::InvalidPayload(self.to_string())
    }

    /// Returns `true` if any violation matches `path` and `code`.
    pub fn has_violation(&self, path: &str, code: ValidationErrorCode) -> bool {
        self.violations
            .iter()
            .any(|v| v.path == path && v.code == code)
    }
}

impl fmt::Display for TypedEventValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "typed event '{}' (resource '{}', direction {}, expected v{}..=v{}) failed validation",
            self.event_name,
            self.resource,
            self.direction,
            self.version_expected.0,
            self.version_expected.1
        )?;
        if let Some(got_v) = self.version_got {
            write!(f, " [payload v{got_v}]")?;
        }
        write!(f, ":")?;
        for v in &self.violations {
            write!(f, " [{} ({}): {}]", v.path, v.code.as_str(), v.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for TypedEventValidationError {}

/// Normalized, schema-validated typed network event ready for handler dispatch.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedTypedEvent {
    pub resource: String,
    pub event_name: String,
    pub direction: EventDirection,
    pub version: u32,
    /// Positional arguments ordered to match `TypedEventSpec::args` (missing optional -> `Null`).
    pub positional_args: Vec<ScriptValue>,
    /// Named fields map keyed by `EventFieldSpec::name` (present non-null fields).
    pub named_fields: BTreeMap<String, ScriptValue>,
    /// Measured binary wire size in bytes.
    pub wire_bytes: usize,
}

impl ValidatedTypedEvent {
    /// Wraps the validated fields back into the canonical versioned wire envelope.
    pub fn to_wire_envelope(&self) -> ScriptValue {
        encode_typed_event_envelope(self.version, self.named_fields.clone())
    }
}

/// Builds a canonical versioned wire envelope `{ "__am_typed_v": version, "fields": { ... } }`.
pub fn encode_typed_event_envelope(
    version: u32,
    fields: BTreeMap<String, ScriptValue>,
) -> ScriptValue {
    let mut env = BTreeMap::new();
    env.insert(
        TYPED_EVENT_ENVELOPE_VERSION_KEY.to_owned(),
        ScriptValue::Int(i64::from(version)),
    );
    env.insert(
        TYPED_EVENT_ENVELOPE_FIELDS_KEY.to_owned(),
        ScriptValue::Map(fields),
    );
    ScriptValue::Map(env)
}

/// Builds a canonical positional versioned wire envelope `{ "__am_typed_v": version, "args": [...] }`.
pub fn encode_typed_event_positional_envelope(
    version: u32,
    args: Vec<ScriptValue>,
) -> ScriptValue {
    let mut env = BTreeMap::new();
    env.insert(
        TYPED_EVENT_ENVELOPE_VERSION_KEY.to_owned(),
        ScriptValue::Int(i64::from(version)),
    );
    env.insert(
        TYPED_EVENT_ENVELOPE_ARGS_KEY.to_owned(),
        ScriptValue::Array(args),
    );
    ScriptValue::Map(env)
}

/// Counters tracking typed-event validation activity across a runtime or server.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TypedEventMetrics {
    pub validated_c2s: u64,
    pub rejected_c2s: u64,
    pub validated_s2c: u64,
    pub rejected_s2c: u64,
    pub untyped_passthrough: u64,
}

/// Runtime registry of declared typed network events across all loaded resources.
#[derive(Clone, Debug, Default)]
pub struct TypedEventRegistry {
    /// `event_name -> (owning_resource, spec)`
    events: BTreeMap<String, (String, TypedEventSpec)>,
    /// `resource_name -> owned event names`
    by_resource: BTreeMap<String, Vec<String>>,
    /// Resources that opted into `[events] strict = true`.
    strict_resources: BTreeSet<String>,
    metrics: TypedEventMetrics,
}

impl TypedEventRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn metrics(&self) -> &TypedEventMetrics {
        &self.metrics
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_strict_resource(&self, resource: &str) -> bool {
        self.strict_resources.contains(resource)
    }

    /// Looks up a declared typed event and its owning resource name.
    pub fn get(&self, event_name: &str) -> Option<(&str, &TypedEventSpec)> {
        self.events
            .get(event_name)
            .map(|(res, spec)| (res.as_str(), spec))
    }

    /// Lists all registered `(resource, spec)` pairs in deterministic event-name order.
    pub fn list(&self) -> Vec<(&str, &TypedEventSpec)> {
        self.events
            .values()
            .map(|(res, spec)| (res.as_str(), spec))
            .collect()
    }

    /// Atomically registers or hot-reloads a resource's typed event declarations.
    ///
    /// Rejects registration without partial mutation if another loaded resource already owns
    /// any of the declared event names.
    pub fn register_resource(
        &mut self,
        resource: &str,
        manifest: &TypedEventsManifest,
    ) -> Result<(), ScriptError> {
        manifest.validate()?;
        for spec in &manifest.events {
            if let Some((existing_owner, _)) = self.events.get(&spec.name)
                && existing_owner != resource
            {
                return Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!(
                        "typed event '{}' is already declared by resource '{existing_owner}'",
                        spec.name
                    ),
                });
            }
        }

        // Cleanly replace any prior declarations for this resource (supports hot-reload).
        self.unregister_resource(resource);

        if manifest.strict {
            self.strict_resources.insert(resource.to_owned());
        }
        if manifest.events.is_empty() {
            return Ok(());
        }
        let mut owned = Vec::with_capacity(manifest.events.len());
        for spec in &manifest.events {
            owned.push(spec.name.clone());
            self.events
                .insert(spec.name.clone(), (resource.to_owned(), spec.clone()));
        }
        self.by_resource.insert(resource.to_owned(), owned);
        Ok(())
    }

    /// Removes all typed event declarations owned by `resource` (called on resource stop/unload).
    pub fn unregister_resource(&mut self, resource: &str) {
        self.strict_resources.remove(resource);
        if let Some(names) = self.by_resource.remove(resource) {
            for name in names {
                if let Some((owner, _)) = self.events.get(&name)
                    && owner == resource
                {
                    self.events.remove(&name);
                }
            }
        }
    }

    /// Validates an inbound client->server event before any server script handler runs.
    ///
    /// - Returns `Ok(None)` for untyped events (100% compatibility with untyped resources).
    /// - If `spec.require_permission` is set, invokes `authz_check(perm)` to complement
    ///   handler-level authorization.
    pub fn validate_inbound_c2s<F>(
        &mut self,
        event_name: &str,
        args: &[ScriptValue],
        authz_check: F,
    ) -> Result<Option<ValidatedTypedEvent>, TypedEventValidationError>
    where
        F: FnOnce(&str) -> bool,
    {
        let Some((resource, spec)) = self.events.get(event_name) else {
            self.metrics.untyped_passthrough = self.metrics.untyped_passthrough.saturating_add(1);
            return Ok(None);
        };
        let resource = resource.clone();
        let spec = spec.clone();

        if let Some(perm) = spec.require_permission.as_deref()
            && !authz_check(perm)
        {
            self.metrics.rejected_c2s = self.metrics.rejected_c2s.saturating_add(1);
            return Err(TypedEventValidationError {
                event_name: spec.name.clone(),
                resource,
                direction: EventDirection::C2S,
                version_expected: (spec.min_version, spec.version),
                version_got: None,
                violations: vec![FieldViolation {
                    path: "$authorization".to_owned(),
                    code: ValidationErrorCode::AuthorizationDenied,
                    expected: format!("ACE permission '{perm}'"),
                    got: "denied".to_owned(),
                    message: format!("sender lacks required permission '{perm}'"),
                }],
            });
        }

        match validate_typed_event_args(&resource, &spec, EventDirection::C2S, args) {
            Ok(validated) => {
                self.metrics.validated_c2s = self.metrics.validated_c2s.saturating_add(1);
                Ok(Some(validated))
            }
            Err(err) => {
                self.metrics.rejected_c2s = self.metrics.rejected_c2s.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Validates an outbound server->client event emitted by a server resource.
    pub fn validate_outbound_s2c(
        &mut self,
        emitting_resource: &str,
        event_name: &str,
        args: &[ScriptValue],
    ) -> Result<Option<ValidatedTypedEvent>, TypedEventValidationError> {
        let Some((resource, spec)) = self.events.get(event_name) else {
            if self.strict_resources.contains(emitting_resource) {
                self.metrics.rejected_s2c = self.metrics.rejected_s2c.saturating_add(1);
                return Err(TypedEventValidationError {
                    event_name: event_name.to_owned(),
                    resource: emitting_resource.to_owned(),
                    direction: EventDirection::S2C,
                    version_expected: (1, 1),
                    version_got: None,
                    violations: vec![FieldViolation {
                        path: "$event".to_owned(),
                        code: ValidationErrorCode::InvalidEnvelope,
                        expected: "declared typed event in [events] (strict = true)".to_owned(),
                        got: format!("undeclared event '{event_name}'"),
                        message: format!(
                            "strict typed-events resource '{emitting_resource}' emitted undeclared s2c event '{event_name}'"
                        ),
                    }],
                });
            }
            self.metrics.untyped_passthrough = self.metrics.untyped_passthrough.saturating_add(1);
            return Ok(None);
        };
        let resource = resource.clone();
        let spec = spec.clone();
        match validate_typed_event_args(&resource, &spec, EventDirection::S2C, args) {
            Ok(validated) => {
                self.metrics.validated_s2c = self.metrics.validated_s2c.saturating_add(1);
                Ok(Some(validated))
            }
            Err(err) => {
                self.metrics.rejected_s2c = self.metrics.rejected_s2c.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Validates an outbound client->server event emitted by a client resource.
    pub fn validate_outbound_c2s(
        &mut self,
        emitting_resource: &str,
        event_name: &str,
        args: &[ScriptValue],
    ) -> Result<Option<ValidatedTypedEvent>, TypedEventValidationError> {
        let Some((resource, spec)) = self.events.get(event_name) else {
            if self.strict_resources.contains(emitting_resource) {
                self.metrics.rejected_c2s = self.metrics.rejected_c2s.saturating_add(1);
                return Err(TypedEventValidationError {
                    event_name: event_name.to_owned(),
                    resource: emitting_resource.to_owned(),
                    direction: EventDirection::C2S,
                    version_expected: (1, 1),
                    version_got: None,
                    violations: vec![FieldViolation {
                        path: "$event".to_owned(),
                        code: ValidationErrorCode::InvalidEnvelope,
                        expected: "declared typed event in [events] (strict = true)".to_owned(),
                        got: format!("undeclared event '{event_name}'"),
                        message: format!(
                            "strict typed-events resource '{emitting_resource}' emitted undeclared c2s event '{event_name}'"
                        ),
                    }],
                });
            }
            self.metrics.untyped_passthrough = self.metrics.untyped_passthrough.saturating_add(1);
            return Ok(None);
        };
        let resource = resource.clone();
        let spec = spec.clone();
        match validate_typed_event_args(&resource, &spec, EventDirection::C2S, args) {
            Ok(validated) => {
                self.metrics.validated_c2s = self.metrics.validated_c2s.saturating_add(1);
                Ok(Some(validated))
            }
            Err(err) => {
                self.metrics.rejected_c2s = self.metrics.rejected_c2s.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Validates an inbound server->client event before any client script handler runs.
    pub fn validate_inbound_s2c(
        &mut self,
        event_name: &str,
        args: &[ScriptValue],
    ) -> Result<Option<ValidatedTypedEvent>, TypedEventValidationError> {
        let Some((resource, spec)) = self.events.get(event_name) else {
            self.metrics.untyped_passthrough = self.metrics.untyped_passthrough.saturating_add(1);
            return Ok(None);
        };
        let resource = resource.clone();
        let spec = spec.clone();
        match validate_typed_event_args(&resource, &spec, EventDirection::S2C, args) {
            Ok(validated) => {
                self.metrics.validated_s2c = self.metrics.validated_s2c.saturating_add(1);
                Ok(Some(validated))
            }
            Err(err) => {
                self.metrics.rejected_s2c = self.metrics.rejected_s2c.saturating_add(1);
                Err(err)
            }
        }
    }
}

/// Validates `args` against `spec` for `actual_direction` and returns normalized positional + named values.
pub fn validate_typed_event_args(
    resource: &str,
    spec: &TypedEventSpec,
    actual_direction: EventDirection,
    args: &[ScriptValue],
) -> Result<ValidatedTypedEvent, TypedEventValidationError> {
    let mut violations: Vec<FieldViolation> = Vec::new();
    let mut version_got: Option<u32> = None;

    // 1. Direction check.
    let dir_ok = match actual_direction {
        EventDirection::C2S => spec.direction.allows_c2s(),
        EventDirection::S2C => spec.direction.allows_s2c(),
        EventDirection::Bidirectional => spec.direction == EventDirection::Bidirectional,
    };
    if !dir_ok {
        violations.push(FieldViolation {
            path: "$direction".to_owned(),
            code: ValidationErrorCode::DirectionMismatch,
            expected: spec.direction.as_str().to_owned(),
            got: actual_direction.as_str().to_owned(),
            message: format!(
                "event '{}' is declared as '{}' and cannot be transmitted as '{}'",
                spec.name, spec.direction, actual_direction
            ),
        });
        return Err(make_err(
            resource,
            spec,
            actual_direction,
            version_got,
            violations,
        ));
    }

    // 2. Wire size & global structural bounds check (zero heap allocations).
    let wire_bytes = match validate_script_args(args) {
        Ok(bytes) => bytes,
        Err(ScriptError::PayloadTooLarge { got, max }) => {
            violations.push(FieldViolation {
                path: "$payload".to_owned(),
                code: ValidationErrorCode::PayloadTooLarge,
                expected: format!("<= {} bytes", spec.max_payload_bytes.min(max)),
                got: format!("{got} bytes"),
                message: format!(
                    "payload size {got} bytes exceeds limit ({} bytes)",
                    spec.max_payload_bytes.min(max)
                ),
            });
            return Err(make_err(
                resource,
                spec,
                actual_direction,
                version_got,
                violations,
            ));
        }
        Err(ScriptError::MaxDepthExceeded(max)) => {
            violations.push(FieldViolation {
                path: "$payload".to_owned(),
                code: ValidationErrorCode::MaxDepthExceeded,
                expected: format!("depth <= {}", spec.max_depth.min(max)),
                got: format!("depth > {max}"),
                message: format!("payload nesting depth exceeds maximum ({max})"),
            });
            return Err(make_err(
                resource,
                spec,
                actual_direction,
                version_got,
                violations,
            ));
        }
        Err(other) => {
            violations.push(FieldViolation {
                path: "$payload".to_owned(),
                code: ValidationErrorCode::InvalidEnvelope,
                expected: "valid finite ScriptValue args".to_owned(),
                got: other.to_string(),
                message: other.to_string(),
            });
            return Err(make_err(
                resource,
                spec,
                actual_direction,
                version_got,
                violations,
            ));
        }
    };

    if wire_bytes > spec.max_payload_bytes {
        violations.push(FieldViolation {
            path: "$payload".to_owned(),
            code: ValidationErrorCode::PayloadTooLarge,
            expected: format!("<= {} bytes", spec.max_payload_bytes),
            got: format!("{wire_bytes} bytes"),
            message: format!(
                "serialized payload ({wire_bytes} bytes) exceeds event limit ({} bytes)",
                spec.max_payload_bytes
            ),
        });
        return Err(make_err(
            resource,
            spec,
            actual_direction,
            version_got,
            violations,
        ));
    }

    // 3. Unwrap envelope or raw payload (named vs positional) + enforce versioning.
    enum PayloadInput<'a> {
        Named(&'a BTreeMap<String, ScriptValue>),
        Positional(&'a [ScriptValue]),
    }

    let (resolved_version, input) = if args.len() == 1
        && let ScriptValue::Map(env) = &args[0]
        && env.contains_key(TYPED_EVENT_ENVELOPE_VERSION_KEY)
    {
        let raw_v = env
            .get(TYPED_EVENT_ENVELOPE_VERSION_KEY)
            .expect("contains_key");
        let parsed_v = match raw_v {
            ScriptValue::Int(v) if *v >= 1 && *v <= i64::from(u16::MAX) => *v as u32,
            other => {
                violations.push(FieldViolation {
                    path: "$version".to_owned(),
                    code: ValidationErrorCode::InvalidEnvelope,
                    expected: format!("positive integer in 1..={}", u16::MAX),
                    got: describe_value_kind(other),
                    message: format!(
                        "envelope field '{TYPED_EVENT_ENVELOPE_VERSION_KEY}' must be a positive integer"
                    ),
                });
                return Err(make_err(
                    resource,
                    spec,
                    actual_direction,
                    None,
                    violations,
                ));
            }
        };
        version_got = Some(parsed_v);
        if parsed_v < spec.min_version || parsed_v > spec.version {
            violations.push(FieldViolation {
                path: "$version".to_owned(),
                code: ValidationErrorCode::VersionMismatch,
                expected: format!("v{}..=v{}", spec.min_version, spec.version),
                got: format!("v{parsed_v}"),
                message: format!(
                    "event '{}' supports v{}..=v{}, got v{parsed_v}",
                    spec.name, spec.min_version, spec.version
                ),
            });
            return Err(make_err(
                resource,
                spec,
                actual_direction,
                version_got,
                violations,
            ));
        }
        // Reject unexpected top-level envelope keys.
        for k in env.keys() {
            if k != TYPED_EVENT_ENVELOPE_VERSION_KEY
                && k != TYPED_EVENT_ENVELOPE_FIELDS_KEY
                && k != TYPED_EVENT_ENVELOPE_ARGS_KEY
            {
                push_violation(
                    &mut violations,
                    FieldViolation {
                        path: format!("$envelope.{k}"),
                        code: ValidationErrorCode::InvalidEnvelope,
                        expected: format!(
                            "only '{TYPED_EVENT_ENVELOPE_VERSION_KEY}', '{TYPED_EVENT_ENVELOPE_FIELDS_KEY}', or '{TYPED_EVENT_ENVELOPE_ARGS_KEY}'"
                        ),
                        got: format!("key '{k}'"),
                        message: format!("unexpected top-level envelope key '{k}'"),
                    },
                );
            }
        }
        if !violations.is_empty() {
            return Err(make_err(
                resource,
                spec,
                actual_direction,
                version_got,
                violations,
            ));
        }
        match (
            env.get(TYPED_EVENT_ENVELOPE_FIELDS_KEY),
            env.get(TYPED_EVENT_ENVELOPE_ARGS_KEY),
        ) {
            (Some(ScriptValue::Map(fields)), None) => (parsed_v, PayloadInput::Named(fields)),
            (None, Some(ScriptValue::Array(pos_args))) => {
                (parsed_v, PayloadInput::Positional(pos_args.as_slice()))
            }
            (None, None) if spec.args.is_empty() => (parsed_v, PayloadInput::Positional(&[])),
            _ => {
                violations.push(FieldViolation {
                    path: "$payload".to_owned(),
                    code: ValidationErrorCode::InvalidEnvelope,
                    expected: format!(
                        "either '{TYPED_EVENT_ENVELOPE_FIELDS_KEY}' (map) or '{TYPED_EVENT_ENVELOPE_ARGS_KEY}' (array)"
                    ),
                    got: "malformed envelope body".to_owned(),
                    message: "typed event envelope must contain exactly one of 'fields' (object) or 'args' (array)".to_owned(),
                });
                return Err(make_err(
                    resource,
                    spec,
                    actual_direction,
                    version_got,
                    violations,
                ));
            }
        }
    } else {
        // Raw unversioned payload.
        if spec.require_version_envelope || spec.min_version > 1 {
            violations.push(FieldViolation {
                path: "$version".to_owned(),
                code: ValidationErrorCode::VersionMismatch,
                expected: format!("typed envelope v{}..=v{}", spec.min_version, spec.version),
                got: "unversioned payload".to_owned(),
                message: format!(
                    "event '{}' requires a versioned typed envelope (v{}..=v{}), got unversioned arguments",
                    spec.name, spec.min_version, spec.version
                ),
            });
            return Err(make_err(
                resource,
                spec,
                actual_direction,
                None,
                violations,
            ));
        }
        // Decide named-map vs positional-args for unversioned callers.
        let single_arg_accepts_map = spec.args.len() == 1
            && matches!(
                spec.args[0].field_type,
                EventFieldType::Object { .. }
                    | EventFieldType::Map { .. }
                    | EventFieldType::Vec3
                    | EventFieldType::Any
            );
        if args.len() == 1
            && !spec.args.is_empty()
            && !single_arg_accepts_map
            && let ScriptValue::Map(map) = &args[0]
        {
            (1, PayloadInput::Named(map))
        } else {
            (1, PayloadInput::Positional(args))
        }
    };

    // 4. Validate every argument and build normalized positional + named representations.
    let mut positional_args = Vec::with_capacity(spec.args.len());
    let mut named_fields = BTreeMap::new();

    match input {
        PayloadInput::Named(map) => {
            if map.len() > spec.max_collection_len {
                push_violation(
                    &mut violations,
                    FieldViolation {
                        path: "$payload".to_owned(),
                        code: ValidationErrorCode::CollectionLimit,
                        expected: format!("at most {} fields", spec.max_collection_len),
                        got: format!("{} fields", map.len()),
                        message: format!(
                            "event '{}' payload field count {} exceeds max_collection_len {}",
                            spec.name,
                            map.len(),
                            spec.max_collection_len
                        ),
                    },
                );
                return Err(make_err(
                    resource,
                    spec,
                    actual_direction,
                    version_got.or(Some(resolved_version)),
                    violations,
                ));
            }
            if !spec.allow_extra_fields {
                for key in map.keys() {
                    if !spec.args.iter().any(|a| a.name == *key) {
                        push_violation(
                            &mut violations,
                            FieldViolation {
                                path: key.clone(),
                                code: ValidationErrorCode::UnknownField,
                                expected: "declared argument name".to_owned(),
                                got: format!("unknown field '{key}'"),
                                message: format!(
                                    "unknown field '{key}' is not declared on event '{}'",
                                    spec.name
                                ),
                            },
                        );
                    }
                }
            }
            for field in &spec.args {
                match map.get(&field.name) {
                    None | Some(ScriptValue::Null) => {
                        if field.required {
                            push_violation(
                                &mut violations,
                                FieldViolation {
                                    path: field.name.clone(),
                                    code: ValidationErrorCode::MissingRequired,
                                    expected: field.field_type.describe(),
                                    got: "missing/null".to_owned(),
                                    message: format!(
                                        "missing required field '{}' (expected {})",
                                        field.name,
                                        field.field_type.describe()
                                    ),
                                },
                            );
                        }
                        positional_args.push(ScriptValue::Null);
                    }
                    Some(raw_val) => {
                        let normalized = validate_value_at_path(
                            raw_val,
                            &field.field_type,
                            &field.name,
                            spec,
                            0,
                            &mut violations,
                        );
                        named_fields.insert(field.name.clone(), normalized.clone());
                        positional_args.push(normalized);
                    }
                }
            }
            if spec.allow_extra_fields {
                for (k, v) in map {
                    if !spec.args.iter().any(|a| a.name == *k) {
                        validate_any_recursive(v, k, spec, 0, &mut violations);
                        named_fields.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        PayloadInput::Positional(slice) => {
            if slice.len() > spec.args.len() {
                for (extra_idx, extra_val) in slice.iter().enumerate().skip(spec.args.len()) {
                    push_violation(
                        &mut violations,
                        FieldViolation {
                            path: format!("$args[{extra_idx}]"),
                            code: ValidationErrorCode::UnexpectedExtraArgs,
                            expected: format!("at most {} arguments", spec.args.len()),
                            got: describe_value_kind(extra_val),
                            message: format!(
                                "unexpected extra positional argument at index {extra_idx} (event '{}' declares {} args)",
                                spec.name,
                                spec.args.len()
                            ),
                        },
                    );
                }
            }
            for (idx, field) in spec.args.iter().enumerate() {
                match slice.get(idx) {
                    None | Some(ScriptValue::Null) => {
                        if field.required {
                            push_violation(
                                &mut violations,
                                FieldViolation {
                                    path: field.name.clone(),
                                    code: ValidationErrorCode::MissingRequired,
                                    expected: field.field_type.describe(),
                                    got: "missing/null".to_owned(),
                                    message: format!(
                                        "missing required argument '{}' at position {idx} (expected {})",
                                        field.name,
                                        field.field_type.describe()
                                    ),
                                },
                            );
                        }
                        positional_args.push(ScriptValue::Null);
                    }
                    Some(raw_val) => {
                        let normalized = validate_value_at_path(
                            raw_val,
                            &field.field_type,
                            &field.name,
                            spec,
                            0,
                            &mut violations,
                        );
                        named_fields.insert(field.name.clone(), normalized.clone());
                        positional_args.push(normalized);
                    }
                }
            }
        }
    }

    if !violations.is_empty() {
        return Err(make_err(
            resource,
            spec,
            actual_direction,
            version_got.or(Some(resolved_version)),
            violations,
        ));
    }

    Ok(ValidatedTypedEvent {
        resource: resource.to_owned(),
        event_name: spec.name.clone(),
        direction: actual_direction,
        version: resolved_version,
        positional_args,
        named_fields,
        wire_bytes,
    })
}

fn make_err(
    resource: &str,
    spec: &TypedEventSpec,
    direction: EventDirection,
    version_got: Option<u32>,
    violations: Vec<FieldViolation>,
) -> TypedEventValidationError {
    TypedEventValidationError {
        event_name: spec.name.clone(),
        resource: resource.to_owned(),
        direction,
        version_expected: (spec.min_version, spec.version),
        version_got,
        violations,
    }
}

fn push_violation(violations: &mut Vec<FieldViolation>, v: FieldViolation) {
    if violations.len() < MAX_REPORTED_VIOLATIONS {
        violations.push(v);
    }
}

fn describe_value_kind(v: &ScriptValue) -> String {
    match v {
        ScriptValue::Null => "null".to_owned(),
        ScriptValue::Bool(b) => format!("bool({b})"),
        ScriptValue::Int(i) => format!("int({i})"),
        ScriptValue::Float(f) => format!("float({f})"),
        ScriptValue::Str(s) => format!("string(len={})", s.len()),
        ScriptValue::Bytes(b) => format!("bytes(len={})", b.len()),
        ScriptValue::Array(a) => format!("array(len={})", a.len()),
        ScriptValue::Map(m) => format!("object(keys={})", m.len()),
    }
}

fn validate_value_at_path(
    val: &ScriptValue,
    ty: &EventFieldType,
    path: &str,
    spec: &TypedEventSpec,
    depth: usize,
    violations: &mut Vec<FieldViolation>,
) -> ScriptValue {
    if depth > spec.max_depth {
        push_violation(
            violations,
            FieldViolation {
                path: path.to_owned(),
                code: ValidationErrorCode::MaxDepthExceeded,
                expected: format!("nesting depth <= {}", spec.max_depth),
                got: format!("depth {depth}"),
                message: format!(
                    "field '{path}' exceeds max nesting depth ({})",
                    spec.max_depth
                ),
            },
        );
        return val.clone();
    }

    match ty {
        EventFieldType::Bool => match val {
            ScriptValue::Bool(b) => ScriptValue::Bool(*b),
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: "bool".to_owned(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected bool, got {}",
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Int { min, max } => match val {
            ScriptValue::Int(i) => {
                if let Some(lo) = min
                    && *i < *lo
                {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::OutOfRange,
                            expected: ty.describe(),
                            got: format!("int({i})"),
                            message: format!("field '{path}' value {i} is below minimum {lo}"),
                        },
                    );
                }
                if let Some(hi) = max
                    && *i > *hi
                {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::OutOfRange,
                            expected: ty.describe(),
                            got: format!("int({i})"),
                            message: format!("field '{path}' value {i} exceeds maximum {hi}"),
                        },
                    );
                }
                ScriptValue::Int(*i)
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: ty.describe(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected {}, got {}",
                            ty.describe(),
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Float { min, max } => {
            let num = match val {
                ScriptValue::Float(f) => {
                    if !f.is_finite() {
                        push_violation(
                            violations,
                            FieldViolation {
                                path: path.to_owned(),
                                code: ValidationErrorCode::NonFiniteFloat,
                                expected: "finite float".to_owned(),
                                got: format!("float({f})"),
                                message: format!("field '{path}' must be a finite number"),
                            },
                        );
                        return val.clone();
                    }
                    *f
                }
                ScriptValue::Int(i) => *i as f64,
                other => {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::TypeMismatch,
                            expected: ty.describe(),
                            got: describe_value_kind(other),
                            message: format!(
                                "field '{path}' expected {}, got {}",
                                ty.describe(),
                                describe_value_kind(other)
                            ),
                        },
                    );
                    return val.clone();
                }
            };
            if let Some(lo) = min
                && num < lo.get()
            {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::OutOfRange,
                        expected: ty.describe(),
                        got: format!("float({num})"),
                        message: format!("field '{path}' value {num} is below minimum {lo}"),
                    },
                );
            }
            if let Some(hi) = max
                && num > hi.get()
            {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::OutOfRange,
                        expected: ty.describe(),
                        got: format!("float({num})"),
                        message: format!("field '{path}' value {num} exceeds maximum {hi}"),
                    },
                );
            }
            ScriptValue::Float(num)
        }
        EventFieldType::String {
            min_len,
            max_len,
            ascii_only,
        } => match val {
            ScriptValue::Str(s) => {
                let eff_max = max_len.unwrap_or(DEFAULT_TYPED_STRING_MAX_LEN);
                if s.contains('\0') {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::TypeMismatch,
                            expected: "NUL-free string".to_owned(),
                            got: "string containing NUL byte".to_owned(),
                            message: format!("field '{path}' must not contain NUL bytes"),
                        },
                    );
                }
                if let Some(lo) = min_len
                    && s.len() < *lo
                {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::StringLength,
                            expected: format!("length >= {lo}"),
                            got: format!("length {}", s.len()),
                            message: format!(
                                "field '{path}' string length {} is below min_len {lo}",
                                s.len()
                            ),
                        },
                    );
                }
                if s.len() > eff_max {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::StringLength,
                            expected: format!("length <= {eff_max}"),
                            got: format!("length {}", s.len()),
                            message: format!(
                                "field '{path}' string length {} exceeds max_len {eff_max}",
                                s.len()
                            ),
                        },
                    );
                }
                if *ascii_only && !s.is_ascii() {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::NonAsciiString,
                            expected: "ASCII string".to_owned(),
                            got: "non-ASCII string".to_owned(),
                            message: format!("field '{path}' must contain only ASCII characters"),
                        },
                    );
                }
                ScriptValue::Str(s.clone())
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: ty.describe(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected {}, got {}",
                            ty.describe(),
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Bytes { min_len, max_len } => match val {
            ScriptValue::Bytes(b) => {
                let eff_max = max_len.unwrap_or(spec.max_payload_bytes);
                if let Some(lo) = min_len
                    && b.len() < *lo
                {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::BytesLength,
                            expected: format!("len >= {lo}"),
                            got: format!("len {}", b.len()),
                            message: format!(
                                "field '{path}' byte length {} is below min_len {lo}",
                                b.len()
                            ),
                        },
                    );
                }
                if b.len() > eff_max {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::BytesLength,
                            expected: format!("len <= {eff_max}"),
                            got: format!("len {}", b.len()),
                            message: format!(
                                "field '{path}' byte length {} exceeds max_len {eff_max}",
                                b.len()
                            ),
                        },
                    );
                }
                ScriptValue::Bytes(b.clone())
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: ty.describe(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected bytes, got {}",
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Enum(allowed) => match val {
            ScriptValue::Str(s) => {
                if !allowed.iter().any(|candidate| candidate == s) {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::InvalidEnum,
                            expected: format!("one of [{}]", allowed.join(", ")),
                            got: format!("'{s}'"),
                            message: format!(
                                "field '{path}' value '{s}' is not in allowed enum values [{}]",
                                allowed.join(", ")
                            ),
                        },
                    );
                }
                ScriptValue::Str(s.clone())
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: ty.describe(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected {}, got {}",
                            ty.describe(),
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Vec3 => validate_vec3(val, path, violations),
        EventFieldType::PlayerId => match val {
            ScriptValue::Int(i) if (1..=i64::from(u16::MAX)).contains(i) => ScriptValue::Int(*i),
            ScriptValue::Int(i) => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::OutOfRange,
                        expected: format!("player_id in 1..={}", u16::MAX),
                        got: format!("int({i})"),
                        message: format!(
                            "field '{path}' player_id {i} out of range 1..={}",
                            u16::MAX
                        ),
                    },
                );
                val.clone()
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: "player_id (int 1..=65535)".to_owned(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected player_id, got {}",
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::EntityId => match val {
            ScriptValue::Int(i) if (0..=i64::from(u32::MAX)).contains(i) => ScriptValue::Int(*i),
            ScriptValue::Int(i) => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::OutOfRange,
                        expected: format!("entity_id in 0..={}", u32::MAX),
                        got: format!("int({i})"),
                        message: format!(
                            "field '{path}' entity_id {i} out of range 0..={}",
                            u32::MAX
                        ),
                    },
                );
                val.clone()
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: "entity_id (int 0..=4294967295)".to_owned(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected entity_id, got {}",
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Array {
            item,
            min_items,
            max_items,
        } => match val {
            ScriptValue::Array(items) => {
                let eff_max = max_items
                    .unwrap_or(spec.max_collection_len)
                    .min(spec.max_collection_len);
                if let Some(lo) = min_items
                    && items.len() < *lo
                {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::CollectionLimit,
                            expected: format!("at least {lo} items"),
                            got: format!("{} items", items.len()),
                            message: format!(
                                "field '{path}' array length {} is below min_items {lo}",
                                items.len()
                            ),
                        },
                    );
                }
                if items.len() > eff_max {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::CollectionLimit,
                            expected: format!("at most {eff_max} items"),
                            got: format!("{} items", items.len()),
                            message: format!(
                                "field '{path}' array length {} exceeds max_items {eff_max}",
                                items.len()
                            ),
                        },
                    );
                    return val.clone();
                }
                let mut normalized = Vec::with_capacity(items.len());
                for (idx, elem) in items.iter().enumerate() {
                    let elem_path = format!("{path}[{idx}]");
                    normalized.push(validate_value_at_path(
                        elem,
                        item,
                        &elem_path,
                        spec,
                        depth + 1,
                        violations,
                    ));
                }
                ScriptValue::Array(normalized)
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: ty.describe(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected {}, got {}",
                            ty.describe(),
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Map {
            value,
            max_entries,
            max_key_len,
        } => match val {
            ScriptValue::Map(entries) => {
                let eff_max = max_entries
                    .unwrap_or(spec.max_collection_len)
                    .min(spec.max_collection_len);
                let eff_key_max = max_key_len.unwrap_or(DEFAULT_TYPED_MAP_KEY_MAX_LEN);
                if entries.len() > eff_max {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::CollectionLimit,
                            expected: format!("at most {eff_max} entries"),
                            got: format!("{} entries", entries.len()),
                            message: format!(
                                "field '{path}' map size {} exceeds max_entries {eff_max}",
                                entries.len()
                            ),
                        },
                    );
                    return val.clone();
                }
                let mut normalized = BTreeMap::new();
                for (k, v) in entries {
                    let entry_path = format!("{path}[{k:?}]");
                    if k.len() > eff_key_max || k.contains('\0') {
                        push_violation(
                            violations,
                            FieldViolation {
                                path: entry_path.clone(),
                                code: ValidationErrorCode::StringLength,
                                expected: format!("NUL-free key len <= {eff_key_max}"),
                                got: format!("key len {}", k.len()),
                                message: format!(
                                    "map key '{k}' in '{path}' exceeds max_key_len {eff_key_max} or contains NUL"
                                ),
                            },
                        );
                        continue;
                    }
                    let nv =
                        validate_value_at_path(v, value, &entry_path, spec, depth + 1, violations);
                    normalized.insert(k.clone(), nv);
                }
                ScriptValue::Map(normalized)
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: ty.describe(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected {}, got {}",
                            ty.describe(),
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Object {
            fields,
            allow_extra_fields,
        } => match val {
            ScriptValue::Map(entries) => {
                let permit_extra = *allow_extra_fields || spec.allow_extra_fields;
                if entries.len() > spec.max_collection_len {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: path.to_owned(),
                            code: ValidationErrorCode::CollectionLimit,
                            expected: format!("at most {} fields", spec.max_collection_len),
                            got: format!("{} fields", entries.len()),
                            message: format!(
                                "field '{path}' object key count {} exceeds max_collection_len {}",
                                entries.len(),
                                spec.max_collection_len
                            ),
                        },
                    );
                    return val.clone();
                }
                if !permit_extra {
                    for k in entries.keys() {
                        if !fields.iter().any(|f| f.name == *k) {
                            push_violation(
                                violations,
                                FieldViolation {
                                    path: format!("{path}.{k}"),
                                    code: ValidationErrorCode::UnknownField,
                                    expected: "declared object field".to_owned(),
                                    got: format!("unknown field '{k}'"),
                                    message: format!(
                                        "unknown field '{path}.{k}' is not declared in object schema"
                                    ),
                                },
                            );
                        }
                    }
                }
                let mut normalized = BTreeMap::new();
                for field in fields {
                    let child_path = format!("{path}.{}", field.name);
                    match entries.get(&field.name) {
                        None | Some(ScriptValue::Null) => {
                            if field.required {
                                push_violation(
                                    violations,
                                    FieldViolation {
                                        path: child_path.clone(),
                                        code: ValidationErrorCode::MissingRequired,
                                        expected: field.field_type.describe(),
                                        got: "missing/null".to_owned(),
                                        message: format!(
                                            "missing required field '{child_path}' (expected {})",
                                            field.field_type.describe()
                                        ),
                                    },
                                );
                            }
                        }
                        Some(child_val) => {
                            let nv = validate_value_at_path(
                                child_val,
                                &field.field_type,
                                &child_path,
                                spec,
                                depth + 1,
                                violations,
                            );
                            normalized.insert(field.name.clone(), nv);
                        }
                    }
                }
                if permit_extra {
                    for (k, v) in entries {
                        if !normalized.contains_key(k) {
                            validate_any_recursive(
                                v,
                                &format!("{path}.{k}"),
                                spec,
                                depth + 1,
                                violations,
                            );
                            normalized.insert(k.clone(), v.clone());
                        }
                    }
                }
                ScriptValue::Map(normalized)
            }
            other => {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: "object".to_owned(),
                        got: describe_value_kind(other),
                        message: format!(
                            "field '{path}' expected object, got {}",
                            describe_value_kind(other)
                        ),
                    },
                );
                val.clone()
            }
        },
        EventFieldType::Any => {
            validate_any_recursive(val, path, spec, depth, violations);
            val.clone()
        }
    }
}

fn validate_vec3(
    val: &ScriptValue,
    path: &str,
    violations: &mut Vec<FieldViolation>,
) -> ScriptValue {
    let extract_num = |v: &ScriptValue, comp_path: &str, out: &mut Vec<FieldViolation>| -> f64 {
        match v {
            ScriptValue::Float(f) if f.is_finite() => *f,
            ScriptValue::Float(f) => {
                push_violation(
                    out,
                    FieldViolation {
                        path: comp_path.to_owned(),
                        code: ValidationErrorCode::NonFiniteFloat,
                        expected: "finite float".to_owned(),
                        got: format!("float({f})"),
                        message: format!("vec3 component '{comp_path}' must be finite"),
                    },
                );
                0.0
            }
            ScriptValue::Int(i) => *i as f64,
            other => {
                push_violation(
                    out,
                    FieldViolation {
                        path: comp_path.to_owned(),
                        code: ValidationErrorCode::TypeMismatch,
                        expected: "finite number".to_owned(),
                        got: describe_value_kind(other),
                        message: format!(
                            "vec3 component '{comp_path}' expected number, got {}",
                            describe_value_kind(other)
                        ),
                    },
                );
                0.0
            }
        }
    };

    match val {
        ScriptValue::Array(items) => {
            if items.len() != 3 {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::CollectionLimit,
                        expected: "vec3 array of length 3 [x, y, z]".to_owned(),
                        got: format!("array of length {}", items.len()),
                        message: format!(
                            "field '{path}' vec3 expects exactly 3 coordinates, got {}",
                            items.len()
                        ),
                    },
                );
                return val.clone();
            }
            let x = extract_num(&items[0], &format!("{path}[0]"), violations);
            let y = extract_num(&items[1], &format!("{path}[1]"), violations);
            let z = extract_num(&items[2], &format!("{path}[2]"), violations);
            ScriptValue::Array(vec![
                ScriptValue::Float(x),
                ScriptValue::Float(y),
                ScriptValue::Float(z),
            ])
        }
        ScriptValue::Map(map) => {
            for k in map.keys() {
                if !matches!(k.as_str(), "x" | "y" | "z") {
                    push_violation(
                        violations,
                        FieldViolation {
                            path: format!("{path}.{k}"),
                            code: ValidationErrorCode::UnknownField,
                            expected: "only x, y, z".to_owned(),
                            got: format!("field '{k}'"),
                            message: format!("unexpected field '{path}.{k}' in vec3"),
                        },
                    );
                }
            }
            let mut coords = [0.0f64; 3];
            for (idx, axis) in ["x", "y", "z"].iter().enumerate() {
                let comp_path = format!("{path}.{axis}");
                match map.get(*axis) {
                    Some(v) => coords[idx] = extract_num(v, &comp_path, violations),
                    None => push_violation(
                        violations,
                        FieldViolation {
                            path: comp_path.clone(),
                            code: ValidationErrorCode::MissingRequired,
                            expected: "finite number".to_owned(),
                            got: "missing".to_owned(),
                            message: format!("missing vec3 component '{comp_path}'"),
                        },
                    ),
                }
            }
            ScriptValue::Array(vec![
                ScriptValue::Float(coords[0]),
                ScriptValue::Float(coords[1]),
                ScriptValue::Float(coords[2]),
            ])
        }
        other => {
            push_violation(
                violations,
                FieldViolation {
                    path: path.to_owned(),
                    code: ValidationErrorCode::TypeMismatch,
                    expected: "vec3 ([x, y, z] or {x, y, z})".to_owned(),
                    got: describe_value_kind(other),
                    message: format!(
                        "field '{path}' expected vec3, got {}",
                        describe_value_kind(other)
                    ),
                },
            );
            val.clone()
        }
    }
}

fn validate_any_recursive(
    val: &ScriptValue,
    path: &str,
    spec: &TypedEventSpec,
    depth: usize,
    violations: &mut Vec<FieldViolation>,
) {
    if depth > spec.max_depth {
        push_violation(
            violations,
            FieldViolation {
                path: path.to_owned(),
                code: ValidationErrorCode::MaxDepthExceeded,
                expected: format!("nesting depth <= {}", spec.max_depth),
                got: format!("depth {depth}"),
                message: format!("field '{path}' exceeds max nesting depth ({})", spec.max_depth),
            },
        );
        return;
    }
    match val {
        ScriptValue::Float(f) if !f.is_finite() => push_violation(
            violations,
            FieldViolation {
                path: path.to_owned(),
                code: ValidationErrorCode::NonFiniteFloat,
                expected: "finite float".to_owned(),
                got: format!("float({f})"),
                message: format!("field '{path}' must be finite"),
            },
        ),
        ScriptValue::Array(items) => {
            if items.len() > spec.max_collection_len {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::CollectionLimit,
                        expected: format!("<= {} items", spec.max_collection_len),
                        got: format!("{} items", items.len()),
                        message: format!(
                            "field '{path}' exceeds max_collection_len ({})",
                            spec.max_collection_len
                        ),
                    },
                );
                return;
            }
            for (idx, item) in items.iter().enumerate() {
                validate_any_recursive(item, &format!("{path}[{idx}]"), spec, depth + 1, violations);
            }
        }
        ScriptValue::Map(entries) => {
            if entries.len() > spec.max_collection_len {
                push_violation(
                    violations,
                    FieldViolation {
                        path: path.to_owned(),
                        code: ValidationErrorCode::CollectionLimit,
                        expected: format!("<= {} entries", spec.max_collection_len),
                        got: format!("{} entries", entries.len()),
                        message: format!(
                            "field '{path}' exceeds max_collection_len ({})",
                            spec.max_collection_len
                        ),
                    },
                );
                return;
            }
            for (k, v) in entries {
                validate_any_recursive(v, &format!("{path}.{k}"), spec, depth + 1, violations);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Deterministic Lua 5.4 (LuaLS), TypeScript, and Sandboxed JS Binding Generators
// ---------------------------------------------------------------------------

/// Generates a Lua 5.4 typed events module with LuaLS annotations (`---@class`, `---@param`,
/// `---@field`) and runtime versioned-envelope helpers for every event in `manifest`.
pub fn generate_lua_bindings(resource_name: &str, manifest: &TypedEventsManifest) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str(&format!(
        "-- AUTO-GENERATED by AmericasM Typed Events (resource: {resource_name})\n\
-- Do not edit by hand; regenerate from resource.toml.\n\
-- NOTE: Typed event validation verifies payload shape, types, bounds, direction,\n\
-- and version. Always enforce server-side authorization and business rules in handlers.\n\n\
local Events = {{}}\n\n\
local function _pack_envelope(version, payload)\n\
\x20   return {{ __am_typed_v = version, fields = payload or {{}} }}\n\
end\n\n\
local function _unpack_args(field_names, ...)\n\
\x20   local n = select('#', ...)\n\
\x20   if n == 1 then\n\
\x20       local first = select(1, ...)\n\
\x20       if type(first) == 'table' and first.__am_typed_v ~= nil and type(first.fields) == 'table' then\n\
\x20           return first.fields\n\
\x20       end\n\
\x20   end\n\
\x20   local out = {{}}\n\
\x20   for i = 1, #field_names do\n\
\x20       out[field_names[i]] = select(i, ...)\n\
\x20   end\n\
\x20   return out\n\
end\n\n"
    ));

    out.push_str("Events.VERSIONS = {\n");
    for ev in &manifest.events {
        let key = lua_string_literal(&ev.name);
        out.push_str(&format!("    [{key}] = {},\n", ev.version));
    }
    out.push_str("}\n\n");

    for ev in &manifest.events {
        let pascal = to_pascal_ident(&ev.name);
        let class_name = format!("{pascal}Payload");
        emit_lua_object_classes(&mut out, &class_name, &ev.args);

        let ev_lit = lua_string_literal(&ev.name);
        let field_list: Vec<String> = ev
            .args
            .iter()
            .map(|a| lua_string_literal(&a.name))
            .collect();
        let fields_tbl = format!("{{ {} }}", field_list.join(", "));

        if ev.direction.allows_c2s() {
            out.push_str(&format!(
                "--- Sends typed C2S event `{}` (v{}).\n",
                ev.name, ev.version
            ));
            if !ev.description.is_empty() {
                out.push_str(&format!("--- {}\n", sanitize_comment_line(&ev.description)));
            }
            out.push_str(&format!(
                "---@param payload {class_name}\n\
function Events.sendServer{pascal}(payload)\n\
\x20   TriggerServerEvent({ev_lit}, _pack_envelope({}, payload))\n\
end\n\n",
                ev.version
            ));

            out.push_str(&format!(
                "--- Registers a server handler for typed C2S event `{}` (v{}).\n\
---@param handler fun(src: integer, payload: {class_name})\n\
function Events.onServer{pascal}(handler)\n\
\x20   local _fields = {fields_tbl}\n\
\x20   RegisterNetEvent({ev_lit}, function(...)\n\
\x20       handler(source, _unpack_args(_fields, ...))\n\
\x20   end)\n\
end\n\n",
                ev.name, ev.version
            ));
        }

        if ev.direction.allows_s2c() {
            out.push_str(&format!(
                "--- Sends typed S2C event `{}` (v{}) to `target` (`-1` broadcast or player ID).\n",
                ev.name, ev.version
            ));
            if !ev.description.is_empty() {
                out.push_str(&format!("--- {}\n", sanitize_comment_line(&ev.description)));
            }
            out.push_str(&format!(
                "---@param target integer\n\
---@param payload {class_name}\n\
function Events.sendClient{pascal}(target, payload)\n\
\x20   TriggerClientEvent({ev_lit}, target, _pack_envelope({}, payload))\n\
end\n\n",
                ev.version
            ));

            out.push_str(&format!(
                "--- Registers a client handler for typed S2C event `{}` (v{}).\n\
---@param handler fun(payload: {class_name})\n\
function Events.onClient{pascal}(handler)\n\
\x20   local _fields = {fields_tbl}\n\
\x20   RegisterNetEvent({ev_lit}, function(...)\n\
\x20       handler(_unpack_args(_fields, ...))\n\
\x20   end)\n\
end\n\n",
                ev.name, ev.version
            ));
        }
    }

    out.push_str("return Events\n");
    out
}

fn emit_lua_object_classes(out: &mut String, class_name: &str, fields: &[EventFieldSpec]) {
    // Emit nested object classes first so LuaLS resolves every referenced class.
    for field in fields {
        emit_lua_nested_field_classes(out, class_name, &field.name, &field.field_type);
    }
    out.push_str(&format!("---@class {class_name}\n"));
    for field in fields {
        let opt = if field.required { "" } else { "?" };
        let ty = lua_type_expr(class_name, &field.name, &field.field_type);
        if field.description.is_empty() {
            out.push_str(&format!("---@field {}{opt} {ty}\n", field.name));
        } else {
            out.push_str(&format!(
                "---@field {}{opt} {ty} {}\n",
                field.name,
                sanitize_comment_line(&field.description)
            ));
        }
    }
    out.push('\n');
}

fn emit_lua_nested_field_classes(
    out: &mut String,
    parent_class: &str,
    field_name: &str,
    ty: &EventFieldType,
) {
    match ty {
        EventFieldType::Object { fields, .. } => {
            let nested = format!("{parent_class}_{}", to_pascal_ident(field_name));
            emit_lua_object_classes(out, &nested, fields);
        }
        EventFieldType::Array { item, .. } => {
            emit_lua_nested_field_classes(out, parent_class, &format!("{field_name}_item"), item);
        }
        EventFieldType::Map { value, .. } => {
            emit_lua_nested_field_classes(out, parent_class, &format!("{field_name}_val"), value);
        }
        _ => {}
    }
}

fn lua_type_expr(parent_class: &str, field_name: &str, ty: &EventFieldType) -> String {
    match ty {
        EventFieldType::Bool => "boolean".to_owned(),
        EventFieldType::Int { .. } | EventFieldType::PlayerId | EventFieldType::EntityId => {
            "integer".to_owned()
        }
        EventFieldType::Float { .. } => "number".to_owned(),
        EventFieldType::String { .. } | EventFieldType::Bytes { .. } => "string".to_owned(),
        EventFieldType::Enum(vals) => vals
            .iter()
            .map(|v| lua_string_literal(v))
            .collect::<Vec<_>>()
            .join("|"),
        EventFieldType::Vec3 => "number[]".to_owned(),
        EventFieldType::Array { item, .. } => {
            format!(
                "({})[]",
                lua_type_expr(parent_class, &format!("{field_name}_item"), item)
            )
        }
        EventFieldType::Map { value, .. } => {
            format!(
                "table<string, {}>",
                lua_type_expr(parent_class, &format!("{field_name}_val"), value)
            )
        }
        EventFieldType::Object { .. } => {
            format!("{parent_class}_{}", to_pascal_ident(field_name))
        }
        EventFieldType::Any => "any".to_owned(),
    }
}

/// Generates strict TypeScript bindings (interfaces, schema metadata, and typed runtime helpers).
pub fn generate_typescript_bindings(
    resource_name: &str,
    manifest: &TypedEventsManifest,
) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str(&format!(
        "// AUTO-GENERATED by AmericasM Typed Events (resource: {resource_name})\n\
// Do not edit by hand; regenerate from resource.toml.\n\
// NOTE: Typed event validation complements server-side authorization; always verify\n\
// player permissions, ownership, and game-state invariants in server handlers.\n\n\
declare function TriggerServerEvent(name: string, ...args: unknown[]): void;\n\
declare function TriggerClientEvent(name: string, target: number, ...args: unknown[]): void;\n\
declare function RegisterNetEvent(name: string, handler?: (...args: unknown[]) => void): void;\n\n\
export type Vec3 = readonly [number, number, number];\n\
export type PlayerId = number;\n\
export type EntityId = number;\n\
export type EventDirection = \"c2s\" | \"s2c\" | \"bidirectional\";\n\n\
export interface TypedEventEnvelope<TFields> {{\n\
\x20 readonly __am_typed_v: number;\n\
\x20 readonly fields: TFields;\n\
}}\n\n"
    ));

    for ev in &manifest.events {
        let pascal = to_pascal_ident(&ev.name);
        let iface = format!("{pascal}Payload");
        emit_ts_interfaces(&mut out, &iface, &ev.args, &ev.description);
    }

    out.push_str("export interface TypedEventPayloads {\n");
    for ev in &manifest.events {
        let pascal = to_pascal_ident(&ev.name);
        out.push_str(&format!(
            "  readonly {}: {}Payload;\n",
            ts_string_literal(&ev.name),
            pascal
        ));
    }
    out.push_str("}\n\n");

    out.push_str("export const EVENT_META = {\n");
    for ev in &manifest.events {
        out.push_str(&format!(
            "  {}: {{ direction: \"{}\" as EventDirection, version: {}, minVersion: {}, maxPayloadBytes: {}, maxCollectionLen: {} }},\n",
            ts_string_literal(&ev.name),
            ev.direction.as_str(),
            ev.version,
            ev.min_version,
            ev.max_payload_bytes,
            ev.max_collection_len,
        ));
    }
    out.push_str("} as const;\n\n");

    out.push_str(
        "function unpackArgs<T>(fieldNames: readonly string[], rawArgs: unknown[]): T {\n\
\x20 if (rawArgs.length === 1 && rawArgs[0] !== null && typeof rawArgs[0] === \"object\") {\n\
\x20   const maybeEnv = rawArgs[0] as Record<string, unknown>;\n\
\x20   if (typeof maybeEnv.__am_typed_v === \"number\" && maybeEnv.fields && typeof maybeEnv.fields === \"object\") {\n\
\x20     return maybeEnv.fields as T;\n\
\x20   }\n\
\x20 }\n\
\x20 const result: Record<string, unknown> = {};\n\
\x20 for (let i = 0; i < fieldNames.length; i++) {\n\
\x20   result[fieldNames[i]] = rawArgs[i];\n\
\x20 }\n\
\x20 return result as T;\n\
}\n\n",
    );

    for ev in &manifest.events {
        let pascal = to_pascal_ident(&ev.name);
        let ev_lit = ts_string_literal(&ev.name);
        let field_names: Vec<String> = ev
            .args
            .iter()
            .map(|a| ts_string_literal(&a.name))
            .collect();
        let fields_arr = format!("[{}]", field_names.join(", "));

        if ev.direction.allows_c2s() {
            out.push_str(&format!(
                "export function sendServer{pascal}(payload: {pascal}Payload): void {{\n\
\x20 const envelope: TypedEventEnvelope<{pascal}Payload> = {{ __am_typed_v: {}, fields: payload }};\n\
\x20 TriggerServerEvent({ev_lit}, envelope);\n\
}}\n\n\
export function onServer{pascal}(handler: (payload: {pascal}Payload) => void): void {{\n\
\x20 const fields = {fields_arr} as const;\n\
\x20 RegisterNetEvent({ev_lit}, (...args: unknown[]) => {{\n\
\x20   handler(unpackArgs<{pascal}Payload>(fields, args));\n\
\x20 }});\n\
}}\n\n",
                ev.version
            ));
        }

        if ev.direction.allows_s2c() {
            out.push_str(&format!(
                "export function sendClient{pascal}(target: number, payload: {pascal}Payload): void {{\n\
\x20 const envelope: TypedEventEnvelope<{pascal}Payload> = {{ __am_typed_v: {}, fields: payload }};\n\
\x20 TriggerClientEvent({ev_lit}, target, envelope);\n\
}}\n\n\
export function onClient{pascal}(handler: (payload: {pascal}Payload) => void): void {{\n\
\x20 const fields = {fields_arr} as const;\n\
\x20 RegisterNetEvent({ev_lit}, (...args: unknown[]) => {{\n\
\x20   handler(unpackArgs<{pascal}Payload>(fields, args));\n\
\x20 }});\n\
}}\n\n",
                ev.version
            ));
        }
    }

    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

fn emit_ts_interfaces(
    out: &mut String,
    iface_name: &str,
    fields: &[EventFieldSpec],
    doc: &str,
) {
    for field in fields {
        emit_ts_nested_interfaces(out, iface_name, &field.name, &field.field_type);
    }
    if !doc.is_empty() {
        out.push_str(&format!("/** {} */\n", sanitize_comment_line(doc)));
    }
    out.push_str(&format!("export interface {iface_name} {{\n"));
    for field in fields {
        if !field.description.is_empty() {
            out.push_str(&format!(
                "  /** {} */\n",
                sanitize_comment_line(&field.description)
            ));
        }
        let opt = if field.required { "" } else { "?" };
        let ty = ts_type_expr(iface_name, &field.name, &field.field_type);
        out.push_str(&format!("  readonly {}{opt}: {ty};\n", field.name));
    }
    out.push_str("}\n\n");
}

fn emit_ts_nested_interfaces(
    out: &mut String,
    parent: &str,
    field_name: &str,
    ty: &EventFieldType,
) {
    match ty {
        EventFieldType::Object { fields, .. } => {
            let nested = format!("{parent}_{}", to_pascal_ident(field_name));
            emit_ts_interfaces(out, &nested, fields, "");
        }
        EventFieldType::Array { item, .. } => {
            emit_ts_nested_interfaces(out, parent, &format!("{field_name}_item"), item);
        }
        EventFieldType::Map { value, .. } => {
            emit_ts_nested_interfaces(out, parent, &format!("{field_name}_val"), value);
        }
        _ => {}
    }
}

fn ts_type_expr(parent: &str, field_name: &str, ty: &EventFieldType) -> String {
    match ty {
        EventFieldType::Bool => "boolean".to_owned(),
        EventFieldType::Int { .. } | EventFieldType::Float { .. } => "number".to_owned(),
        EventFieldType::PlayerId => "PlayerId".to_owned(),
        EventFieldType::EntityId => "EntityId".to_owned(),
        EventFieldType::String { .. } => "string".to_owned(),
        EventFieldType::Bytes { .. } => "Uint8Array".to_owned(),
        EventFieldType::Enum(vals) => vals
            .iter()
            .map(|v| ts_string_literal(v))
            .collect::<Vec<_>>()
            .join(" | "),
        EventFieldType::Vec3 => "Vec3".to_owned(),
        EventFieldType::Array { item, .. } => {
            format!(
                "readonly ({})[]",
                ts_type_expr(parent, &format!("{field_name}_item"), item)
            )
        }
        EventFieldType::Map { value, .. } => {
            format!(
                "Readonly<Record<string, {}>>",
                ts_type_expr(parent, &format!("{field_name}_val"), value)
            )
        }
        EventFieldType::Object { .. } => format!("{parent}_{}", to_pascal_ident(field_name)),
        EventFieldType::Any => "unknown".to_owned(),
    }
}

/// Generates a sandboxed AmericasM JS-subset helper script compatible with `americasm-script-js`.
pub fn generate_js_bindings(resource_name: &str, manifest: &TypedEventsManifest) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str(&format!(
        "// AUTO-GENERATED AmericasM JS-subset typed event helpers (resource: {resource_name})\n\n"
    ));
    for ev in &manifest.events {
        let pascal = to_pascal_ident(&ev.name);
        let ev_lit = ts_string_literal(&ev.name);
        if ev.direction.allows_c2s() {
            out.push_str(&format!(
                "function sendServer{pascal}(payload) {{\n\
\x20 TriggerTypedServerEvent({ev_lit}, payload);\n\
}}\n\
function onServer{pascal}(handler) {{\n\
\x20 RegisterTypedNetEvent({ev_lit}, handler);\n\
}}\n\n"
            ));
        }
        if ev.direction.allows_s2c() {
            out.push_str(&format!(
                "function sendClient{pascal}(target, payload) {{\n\
\x20 TriggerTypedClientEvent({ev_lit}, target, payload);\n\
}}\n\
function onClient{pascal}(handler) {{\n\
\x20 RegisterTypedNetEvent({ev_lit}, handler);\n\
}}\n\n"
            ));
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

fn to_pascal_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut cap_next = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if cap_next {
                out.push(ch.to_ascii_uppercase());
                cap_next = false;
            } else {
                out.push(ch);
            }
        } else {
            cap_next = true;
        }
    }
    if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, 'E');
    }
    out
}

fn lua_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn ts_string_literal(s: &str) -> String {
    lua_string_literal(s)
}

fn sanitize_comment_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ").replace("*/", "* /")
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_resources::parse_resource_toml;

    fn sample_manifest() -> TypedEventsManifest {
        let toml = r#"
[resource]
api_version = 2
name = "shop-typed"
version = "1.0.0"

[[events]]
name = "shop:purchase"
direction = "c2s"
version = 2
min_version = 1
max_payload_bytes = 2048
max_collection_len = 8
require_permission = "shop.use"
description = "Purchase items at a shop"
args = [
  { name = "item_id", type = "string", required = true, min_len = 1, max_len = 32, ascii_only = true },
  { name = "quantity", type = "int", required = true, min = 1, max = 99 },
  { name = "payment", type = "enum", required = true, values = ["cash", "bank"] },
  { name = "tags", type = "array<string>", required = false, max_items = 4, item_max_len = 12 },
  { name = "meta", type = "object", required = false, fields = [
      { name = "shop_id", type = "string", required = true, max_len = 16 },
      { name = "gift", type = "bool", required = false }
    ] }
]

[[events]]
name = "shop:receipt"
direction = "s2c"
version = 1
require_version_envelope = true
args = [
  { name = "order_id", type = "string", required = true, max_len = 32 },
  { name = "total", type = "float", required = true, min = 0.0 }
]
"#;
        parse_resource_toml(toml).expect("valid manifest").events
    }

    #[test]
    fn validates_valid_envelope_and_unwraps_positional_and_named() {
        let mut reg = TypedEventRegistry::new();
        reg.register_resource("shop-typed", &sample_manifest())
            .expect("register");

        let mut meta = BTreeMap::new();
        meta.insert("shop_id".to_owned(), ScriptValue::Str("downtown".to_owned()));
        meta.insert("gift".to_owned(), ScriptValue::Bool(true));

        let mut fields = BTreeMap::new();
        fields.insert("item_id".to_owned(), ScriptValue::Str("medkit".to_owned()));
        fields.insert("quantity".to_owned(), ScriptValue::Int(3));
        fields.insert("payment".to_owned(), ScriptValue::Str("bank".to_owned()));
        fields.insert(
            "tags".to_owned(),
            ScriptValue::Array(vec![ScriptValue::Str("urgent".to_owned())]),
        );
        fields.insert("meta".to_owned(), ScriptValue::Map(meta));

        let env = encode_typed_event_envelope(2, fields);
        let validated = reg
            .validate_inbound_c2s("shop:purchase", &[env], |perm| perm == "shop.use")
            .expect("valid event")
            .expect("is typed");

        assert_eq!(validated.version, 2);
        assert_eq!(validated.positional_args.len(), 5);
        assert_eq!(
            validated.positional_args[0],
            ScriptValue::Str("medkit".to_owned())
        );
        assert_eq!(validated.positional_args[1], ScriptValue::Int(3));
        assert_eq!(reg.metrics().validated_c2s, 1);
    }

    #[test]
    fn reports_exact_nested_field_paths_on_violations() {
        let mut reg = TypedEventRegistry::new();
        reg.register_resource("shop-typed", &sample_manifest())
            .expect("register");

        let mut meta = BTreeMap::new();
        meta.insert("unexpected_nested".to_owned(), ScriptValue::Int(1));

        let mut fields = BTreeMap::new();
        fields.insert("item_id".to_owned(), ScriptValue::Str("medkit".to_owned()));
        fields.insert("quantity".to_owned(), ScriptValue::Int(150)); // > 99
        fields.insert("payment".to_owned(), ScriptValue::Str("crypto".to_owned())); // bad enum
        fields.insert(
            "tags".to_owned(),
            ScriptValue::Array(vec![
                ScriptValue::Str("ok".to_owned()),
                ScriptValue::Str("way_too_long_tag_value".to_owned()), // tags[1] > 12
            ]),
        );
        fields.insert("meta".to_owned(), ScriptValue::Map(meta)); // missing meta.shop_id + unknown meta.unexpected_nested

        let env = encode_typed_event_envelope(2, fields);
        let err = reg
            .validate_inbound_c2s("shop:purchase", &[env], |_| true)
            .expect_err("must reject invalid nested fields");

        assert!(err.has_violation("quantity", ValidationErrorCode::OutOfRange));
        assert!(err.has_violation("payment", ValidationErrorCode::InvalidEnum));
        assert!(err.has_violation("tags[1]", ValidationErrorCode::StringLength));
        assert!(err.has_violation("meta.shop_id", ValidationErrorCode::MissingRequired));
        assert!(err.has_violation("meta.unexpected_nested", ValidationErrorCode::UnknownField));
        assert_eq!(reg.metrics().rejected_c2s, 1);
    }

    #[test]
    fn enforces_direction_version_payload_size_and_authorization() {
        let mut reg = TypedEventRegistry::new();
        reg.register_resource("shop-typed", &sample_manifest())
            .expect("register");

        // 1. Client trying to send S2C-only event is rejected at $direction.
        let mut r_fields = BTreeMap::new();
        r_fields.insert("order_id".to_owned(), ScriptValue::Str("ord-1".to_owned()));
        r_fields.insert("total".to_owned(), ScriptValue::Float(10.0));
        let err_dir = reg
            .validate_inbound_c2s(
                "shop:receipt",
                &[encode_typed_event_envelope(1, r_fields.clone())],
                |_| true,
            )
            .expect_err("c2s on s2c event must fail");
        assert!(err_dir.has_violation("$direction", ValidationErrorCode::DirectionMismatch));

        // 2. Unversioned payload on require_version_envelope=true fails at $version.
        let err_ver = reg
            .validate_outbound_s2c(
                "shop-typed",
                "shop:receipt",
                &[ScriptValue::Str("ord-1".to_owned()), ScriptValue::Float(10.0)],
            )
            .expect_err("unversioned payload must fail when require_version_envelope=true");
        assert!(err_ver.has_violation("$version", ValidationErrorCode::VersionMismatch));

        // 3. Unsupported version v99 fails at $version.
        let err_v99 = reg
            .validate_outbound_s2c(
                "shop-typed",
                "shop:receipt",
                &[encode_typed_event_envelope(99, r_fields)],
            )
            .expect_err("v99 must fail");
        assert!(err_v99.has_violation("$version", ValidationErrorCode::VersionMismatch));

        // 4. Denied ACE permission fails at $authorization before schema validation.
        let err_auth = reg
            .validate_inbound_c2s("shop:purchase", &[], |_| false)
            .expect_err("denied permission must fail");
        assert!(err_auth.has_violation("$authorization", ValidationErrorCode::AuthorizationDenied));

        // 5. Untyped event passes through untouched.
        let passthrough = reg
            .validate_inbound_c2s("legacy:untyped", &[ScriptValue::Int(42)], |_| false)
            .expect("untyped event must pass through");
        assert!(passthrough.is_none());
        assert_eq!(reg.metrics().untyped_passthrough, 1);
    }

    #[test]
    fn generates_lua_typescript_and_js_bindings() {
        let manifest = sample_manifest();
        let lua = generate_lua_bindings("shop-typed", &manifest);
        assert!(lua.contains("---@class ShopPurchasePayload"));
        assert!(lua.contains("---@class ShopPurchasePayload_Meta"));
        assert!(lua.contains("function Events.sendServerShopPurchase(payload)"));
        assert!(lua.contains("function Events.onServerShopPurchase(handler)"));
        assert!(lua.contains("function Events.sendClientShopReceipt(target, payload)"));
        assert!(lua.contains("function Events.onClientShopReceipt(handler)"));

        let ts = generate_typescript_bindings("shop-typed", &manifest);
        assert!(ts.contains("export interface ShopPurchasePayload"));
        assert!(ts.contains("export interface ShopPurchasePayload_Meta"));
        assert!(ts.contains("\"cash\" | \"bank\""));
        assert!(ts.contains("export function sendServerShopPurchase"));
        assert!(ts.contains("export function sendClientShopReceipt"));

        let js = generate_js_bindings("shop-typed", &manifest);
        assert!(js.contains("function sendServerShopPurchase(payload)"));
        assert!(js.contains("TriggerTypedServerEvent(\"shop:purchase\", payload)"));
    }

    #[test]
    fn top_level_allow_extra_fields_bounds_checks_and_preserves_extra_keys() {
        let toml = r#"
[resource]
api_version = 2
name = "extra-res"
version = "1.0.0"

[[events]]
name = "ext:ping"
direction = "c2s"
version = 1
allow_extra_fields = true
max_collection_len = 3
args = [
  { name = "id", type = "int", required = true }
]
"#;
        let m = parse_resource_toml(toml).expect("valid manifest");
        let mut reg = TypedEventRegistry::new();
        reg.register_resource("extra-res", &m.events).unwrap();

        let mut ok_fields = BTreeMap::new();
        ok_fields.insert("id".to_owned(), ScriptValue::Int(1));
        ok_fields.insert("extra_tag".to_owned(), ScriptValue::Str("kept".to_owned()));
        let validated = reg
            .validate_inbound_c2s(
                "ext:ping",
                &[encode_typed_event_envelope(1, ok_fields)],
                |_| true,
            )
            .expect("valid extra field preserved")
            .expect("typed");
        assert_eq!(
            validated.named_fields.get("extra_tag"),
            Some(&ScriptValue::Str("kept".to_owned()))
        );

        // Oversized nested array in an extra field must be rejected via validate_any_recursive!
        let mut bad_fields = BTreeMap::new();
        bad_fields.insert("id".to_owned(), ScriptValue::Int(1));
        bad_fields.insert(
            "extra_list".to_owned(),
            ScriptValue::Array(vec![
                ScriptValue::Int(1),
                ScriptValue::Int(2),
                ScriptValue::Int(3),
                ScriptValue::Int(4),
            ]),
        );
        let err = reg
            .validate_inbound_c2s(
                "ext:ping",
                &[encode_typed_event_envelope(1, bad_fields)],
                |_| true,
            )
            .expect_err("extra field exceeding max_collection_len must fail");
        assert!(err.has_violation("extra_list", ValidationErrorCode::CollectionLimit));
    }
}

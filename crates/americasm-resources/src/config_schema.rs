//! Resource-defined visual configuration schema parser, validator, and JSON serializer (F16).
//!
//! Resources may ship a `config_schema.toml` declaring typed fields (`bool`, `integer`, `float`,
//! `text`, `dropdown`, `list`), human-readable descriptions, defaults, min/max bounds, pattern
//! validation rules, sensitive-setting redaction flags, live-change vs restart-required apply
//! modes, and minimum admin role requirements.
//!
//! Zero external dependencies beyond `std` and `thiserror`.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;

use thiserror::Error;

use crate::manifest::{resolve_confined_path, validate_resource_name};

/// Maximum `config_schema.toml` file size (64 KiB).
pub const MAX_CONFIG_SCHEMA_BYTES: usize = 64 * 1024;

/// Maximum number of fields declared in a single resource config schema.
pub const MAX_SCHEMA_FIELDS: usize = 128;

/// Maximum length of a config field key.
pub const MAX_FIELD_KEY_LEN: usize = 64;

/// Maximum number of dropdown options per field.
pub const MAX_DROPDOWN_OPTIONS: usize = 64;

/// Maximum number of items in a list config value.
pub const MAX_LIST_ITEMS: usize = 128;

/// Maximum byte length of a single text value or list item.
pub const MAX_TEXT_VALUE_BYTES: usize = 4096;

/// Redacted sentinel string returned for sensitive fields in API responses, logs, and history.
pub const REDACTED_VALUE: &str = "[REDACTED]";

/// Default filename inside a resource root directory.
pub const CONFIG_SCHEMA_FILENAME: &str = "config_schema.toml";

/// Errors raised when parsing or validating a resource config schema definition.
#[derive(Debug, Error)]
pub enum ConfigSchemaError {
    #[error("I/O error reading config schema '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid config schema: {0}")]
    InvalidSchema(String),
}

/// Field-level validation error produced when checking candidate config values against a schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigValidationError {
    pub field: String,
    pub message: String,
}

impl fmt::Display for ConfigValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// Whether modifying a field can take effect live or requires restarting the resource.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum ConfigApplyMode {
    #[default]
    Live,
    RestartRequired,
}

impl ConfigApplyMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::RestartRequired => "restart_required",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "live" | "hot" | "immediate" => Some(Self::Live),
            "restart" | "restart_required" | "cold" => Some(Self::RestartRequired),
            _ => None,
        }
    }
}

/// Minimum admin role required to modify a config field.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ConfigAdminRole {
    Viewer = 1,
    Moderator = 2,
    #[default]
    Admin = 3,
    Superadmin = 4,
}

impl ConfigAdminRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Moderator => "moderator",
            Self::Admin => "admin",
            Self::Superadmin => "superadmin",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "viewer" => Some(Self::Viewer),
            "moderator" | "mod" => Some(Self::Moderator),
            "admin" => Some(Self::Admin),
            "superadmin" | "owner" => Some(Self::Superadmin),
            _ => None,
        }
    }

    #[inline]
    pub const fn allows(self, required: Self) -> bool {
        (self as u8) >= (required as u8)
    }
}

/// Safe, zero-ReDoS text validation rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextPatternRule {
    NonEmpty,
    Alphanumeric,
    Identifier,
    HexColor,
    HttpUrl,
    NoWhitespace,
    Prefix(String),
    Suffix(String),
}

impl TextPatternRule {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "non_empty" | "required" => Some(Self::NonEmpty),
            "alphanumeric" => Some(Self::Alphanumeric),
            "identifier" => Some(Self::Identifier),
            "hex_color" => Some(Self::HexColor),
            "http_url" | "url" => Some(Self::HttpUrl),
            "no_whitespace" => Some(Self::NoWhitespace),
            _ => {
                if let Some(p) = trimmed.strip_prefix("prefix:") {
                    (!p.is_empty()).then(|| Self::Prefix(p.to_owned()))
                } else if let Some(s) = trimmed.strip_prefix("suffix:") {
                    (!s.is_empty()).then(|| Self::Suffix(s.to_owned()))
                } else {
                    None
                }
            }
        }
    }

    pub fn as_rule_str(&self) -> String {
        match self {
            Self::NonEmpty => "non_empty".to_owned(),
            Self::Alphanumeric => "alphanumeric".to_owned(),
            Self::Identifier => "identifier".to_owned(),
            Self::HexColor => "hex_color".to_owned(),
            Self::HttpUrl => "http_url".to_owned(),
            Self::NoWhitespace => "no_whitespace".to_owned(),
            Self::Prefix(p) => format!("prefix:{p}"),
            Self::Suffix(s) => format!("suffix:{s}"),
        }
    }

    pub fn matches(&self, value: &str) -> bool {
        match self {
            Self::NonEmpty => !value.trim().is_empty(),
            Self::Alphanumeric => {
                !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric())
            }
            Self::Identifier => {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            }
            Self::HexColor => {
                value.len() == 7
                    && value.starts_with('#')
                    && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
            }
            Self::HttpUrl => {
                (value.starts_with("https://") || value.starts_with("http://"))
                    && value.len() > 8
                    && !value.chars().any(|c| c.is_whitespace() || c.is_control())
            }
            Self::NoWhitespace => !value.chars().any(|c| c.is_whitespace() || c.is_control()),
            Self::Prefix(p) => value.starts_with(p.as_str()),
            Self::Suffix(s) => value.ends_with(s.as_str()),
        }
    }
}

/// Option entry for a dropdown config field.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DropdownOption {
    pub value: String,
    pub label: String,
}

/// Element type for list config fields.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ListItemKind {
    #[default]
    Text,
    Integer,
}

impl ListItemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Integer => "integer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" | "string" => Some(Self::Text),
            "integer" | "int" | "number" => Some(Self::Integer),
            _ => None,
        }
    }
}

/// Typed field definition with default and validation constraints.
#[derive(Clone, Debug, PartialEq)]
pub enum ConfigFieldKind {
    Bool {
        default: bool,
    },
    Integer {
        default: i64,
        min: Option<i64>,
        max: Option<i64>,
        step: Option<i64>,
    },
    Float {
        default: f64,
        min: Option<f64>,
        max: Option<f64>,
        step: Option<f64>,
    },
    Text {
        default: String,
        min_len: Option<usize>,
        max_len: Option<usize>,
        pattern: Option<TextPatternRule>,
    },
    Dropdown {
        default: String,
        options: Vec<DropdownOption>,
    },
    List {
        default: Vec<String>,
        item_kind: ListItemKind,
        min_items: Option<usize>,
        max_items: Option<usize>,
        unique: bool,
        item_max_len: Option<usize>,
        allowed_items: Option<Vec<String>>,
    },
}

impl ConfigFieldKind {
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Bool { .. } => "bool",
            Self::Integer { .. } => "integer",
            Self::Float { .. } => "float",
            Self::Text { .. } => "text",
            Self::Dropdown { .. } => "dropdown",
            Self::List { .. } => "list",
        }
    }

    pub fn default_value(&self) -> ConfigValue {
        match self {
            Self::Bool { default } => ConfigValue::Bool(*default),
            Self::Integer { default, .. } => ConfigValue::Integer(*default),
            Self::Float { default, .. } => ConfigValue::Float(*default),
            Self::Text { default, .. } => ConfigValue::Text(default.clone()),
            Self::Dropdown { default, .. } => ConfigValue::Dropdown(default.clone()),
            Self::List { default, .. } => ConfigValue::List(default.clone()),
        }
    }
}

/// Complete schema definition for a single configurable resource field.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigFieldDef {
    pub key: String,
    pub label: String,
    pub description: String,
    pub section: String,
    pub kind: ConfigFieldKind,
    pub sensitive: bool,
    pub apply_mode: ConfigApplyMode,
    pub required_role: ConfigAdminRole,
}

impl ConfigFieldDef {
    /// Validates a single [`ConfigValue`] against this field's type and constraints.
    pub fn validate(&self, value: &ConfigValue) -> Result<(), ConfigValidationError> {
        let err = |msg: String| ConfigValidationError {
            field: self.key.clone(),
            message: msg,
        };
        match (&self.kind, value) {
            (ConfigFieldKind::Bool { .. }, ConfigValue::Bool(_)) => Ok(()),
            (ConfigFieldKind::Integer { min, max, step, .. }, ConfigValue::Integer(v)) => {
                if let Some(lo) = min
                    && v < lo
                {
                    return Err(err(format!("value {v} is below minimum {lo}")));
                }
                if let Some(hi) = max
                    && v > hi
                {
                    return Err(err(format!("value {v} exceeds maximum {hi}")));
                }
                if let Some(st) = step
                    && *st > 0
                {
                    let base = min.unwrap_or(0);
                    let delta = v.wrapping_sub(base);
                    if delta.rem_euclid(*st) != 0 {
                        return Err(err(format!(
                            "value {v} must align to step {st} from {base}"
                        )));
                    }
                }
                Ok(())
            }
            (ConfigFieldKind::Float { min, max, .. }, ConfigValue::Float(v)) => {
                if !v.is_finite() {
                    return Err(err("floating-point value must be finite".to_owned()));
                }
                if let Some(lo) = min
                    && v < lo
                {
                    return Err(err(format!("value {v} is below minimum {lo}")));
                }
                if let Some(hi) = max
                    && v > hi
                {
                    return Err(err(format!("value {v} exceeds maximum {hi}")));
                }
                Ok(())
            }
            (ConfigFieldKind::Float { min, max, .. }, ConfigValue::Integer(v)) => {
                let fv = *v as f64;
                if let Some(lo) = min
                    && fv < *lo
                {
                    return Err(err(format!("value {fv} is below minimum {lo}")));
                }
                if let Some(hi) = max
                    && fv > *hi
                {
                    return Err(err(format!("value {fv} exceeds maximum {hi}")));
                }
                Ok(())
            }
            (
                ConfigFieldKind::Text {
                    min_len,
                    max_len,
                    pattern,
                    ..
                },
                ConfigValue::Text(s),
            ) => {
                if s.len() > MAX_TEXT_VALUE_BYTES {
                    return Err(err(format!(
                        "text exceeds maximum {MAX_TEXT_VALUE_BYTES} bytes"
                    )));
                }
                if s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
                    return Err(err("text contains forbidden control characters".to_owned()));
                }
                let char_len = s.chars().count();
                if let Some(lo) = min_len
                    && char_len < *lo
                {
                    return Err(err(format!(
                        "text length {char_len} is shorter than minimum {lo}"
                    )));
                }
                if let Some(hi) = max_len
                    && char_len > *hi
                {
                    return Err(err(format!("text length {char_len} exceeds maximum {hi}")));
                }
                if let Some(rule) = pattern
                    && !rule.matches(s)
                {
                    return Err(err(format!(
                        "value does not match validation rule '{}'",
                        rule.as_rule_str()
                    )));
                }
                Ok(())
            }
            (ConfigFieldKind::Dropdown { options, .. }, ConfigValue::Dropdown(s))
            | (ConfigFieldKind::Dropdown { options, .. }, ConfigValue::Text(s)) => {
                if options.iter().any(|o| o.value == *s) {
                    Ok(())
                } else {
                    let allowed: Vec<&str> = options.iter().map(|o| o.value.as_str()).collect();
                    Err(err(format!(
                        "value '{}' is not one of allowed options [{}]",
                        s,
                        allowed.join(", ")
                    )))
                }
            }
            (
                ConfigFieldKind::List {
                    item_kind,
                    min_items,
                    max_items,
                    unique,
                    item_max_len,
                    allowed_items,
                    ..
                },
                ConfigValue::List(items),
            ) => {
                if items.len() > MAX_LIST_ITEMS {
                    return Err(err(format!(
                        "list has {} items (maximum {MAX_LIST_ITEMS})",
                        items.len()
                    )));
                }
                if let Some(lo) = min_items
                    && items.len() < *lo
                {
                    return Err(err(format!(
                        "list has {} items (minimum {lo})",
                        items.len()
                    )));
                }
                if let Some(hi) = max_items
                    && items.len() > *hi
                {
                    return Err(err(format!(
                        "list has {} items (maximum {hi})",
                        items.len()
                    )));
                }
                let mut seen = HashSet::new();
                for (idx, item) in items.iter().enumerate() {
                    if item.len() > MAX_TEXT_VALUE_BYTES || item.chars().any(|c| c.is_control()) {
                        return Err(err(format!(
                            "list item #{idx} contains invalid control characters or exceeds size cap"
                        )));
                    }
                    if let Some(max_l) = item_max_len
                        && item.chars().count() > *max_l
                    {
                        return Err(err(format!(
                            "list item #{idx} exceeds max item length {max_l}"
                        )));
                    }
                    if matches!(item_kind, ListItemKind::Integer) && item.parse::<i64>().is_err() {
                        return Err(err(format!(
                            "list item #{idx} ('{item}') must be a valid integer"
                        )));
                    }
                    if let Some(allowed) = allowed_items
                        && !allowed.iter().any(|a| a == item)
                    {
                        return Err(err(format!(
                            "list item #{idx} ('{item}') is not in allowed items"
                        )));
                    }
                    if *unique && !seen.insert(item.as_str()) {
                        return Err(err(format!("list contains duplicate item '{item}'")));
                    }
                }
                Ok(())
            }
            _ => Err(err(format!(
                "type mismatch: expected {}, got {}",
                self.kind.type_name(),
                value.type_name()
            ))),
        }
    }

    /// Normalizes a valid value into the canonical variant for this field (e.g. `Text` -> `Dropdown`
    /// for dropdown fields, `Integer` -> `Float` for float fields).
    pub fn canonicalize(&self, value: &ConfigValue) -> ConfigValue {
        match (&self.kind, value) {
            (ConfigFieldKind::Dropdown { .. }, ConfigValue::Text(s)) => {
                ConfigValue::Dropdown(s.clone())
            }
            (ConfigFieldKind::Float { .. }, ConfigValue::Integer(i)) => {
                ConfigValue::Float(*i as f64)
            }
            _ => value.clone(),
        }
    }
}

/// Typed runtime value for a resource configuration setting.
#[derive(Clone, Debug, PartialEq)]
pub enum ConfigValue {
    Bool(bool),
    Integer(i64),
    Float(f64),
    Text(String),
    Dropdown(String),
    List(Vec<String>),
}

impl ConfigValue {
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Integer(_) => "integer",
            Self::Float(_) => "float",
            Self::Text(_) => "text",
            Self::Dropdown(_) => "dropdown",
            Self::List(_) => "list",
        }
    }

    /// Serializes to compact JSON. When `redact` is `true`, sensitive content is replaced with
    /// `"[REDACTED]"` so secrets never leak to API responses, logs, or audit history.
    pub fn to_json(&self, redact: bool) -> String {
        if redact {
            return format!(r#""{REDACTED_VALUE}""#);
        }
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Integer(i) => i.to_string(),
            Self::Float(f) => {
                if f.is_finite() {
                    let s = format!("{f}");
                    if s.contains('.') || s.contains('e') || s.contains('E') {
                        s
                    } else {
                        format!("{s}.0")
                    }
                } else {
                    "null".to_owned()
                }
            }
            Self::Text(s) | Self::Dropdown(s) => format!(r#""{}""#, escape_json_str(s)),
            Self::List(items) => {
                let mut out = String::from("[");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push('"');
                    out.push_str(&escape_json_str(item));
                    out.push('"');
                }
                out.push(']');
                out
            }
        }
    }

    /// Parses a JSON literal matching `expected_type` (`"bool"`, `"integer"`, `"float"`, `"text"`,
    /// `"dropdown"`, `"list"`).
    pub fn from_json_typed(expected_type: &str, raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        match expected_type {
            "bool" => match s {
                "true" => Ok(Self::Bool(true)),
                "false" => Ok(Self::Bool(false)),
                _ => Err(format!("expected boolean JSON literal, got '{s}'")),
            },
            "integer" => s
                .parse::<i64>()
                .map(Self::Integer)
                .map_err(|_| format!("expected integer JSON literal, got '{s}'")),
            "float" => s
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(Self::Float)
                .ok_or_else(|| format!("expected finite number JSON literal, got '{s}'")),
            "text" => parse_json_string_literal(s).map(Self::Text),
            "dropdown" => parse_json_string_literal(s).map(Self::Dropdown),
            "list" => parse_json_string_array(s).map(Self::List),
            other => Err(format!("unknown config value type '{other}'")),
        }
    }

    /// Returns `true` if this value equals the redaction sentinel `"[REDACTED]"`.
    pub fn is_redacted_sentinel(&self) -> bool {
        matches!(self, Self::Text(s) | Self::Dropdown(s) if s == REDACTED_VALUE)
    }
}

/// Complete validated configuration schema for a resource.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceConfigSchema {
    pub resource: String,
    pub schema_version: u32,
    pub description: String,
    pub fields: Vec<ConfigFieldDef>,
}

impl ResourceConfigSchema {
    /// Looks up a field definition by key.
    pub fn field(&self, key: &str) -> Option<&ConfigFieldDef> {
        self.fields.iter().find(|f| f.key == key)
    }

    /// Returns the complete default key-value map for this schema.
    pub fn default_values(&self) -> BTreeMap<String, ConfigValue> {
        let mut map = BTreeMap::new();
        for f in &self.fields {
            map.insert(f.key.clone(), f.kind.default_value());
        }
        map
    }

    /// Validates a single key-value pair against this schema.
    pub fn validate_value(
        &self,
        key: &str,
        value: &ConfigValue,
    ) -> Result<(), ConfigValidationError> {
        let Some(field) = self.field(key) else {
            return Err(ConfigValidationError {
                field: key.to_owned(),
                message: format!(
                    "unknown config key '{key}' for resource '{}'",
                    self.resource
                ),
            });
        };
        field.validate(value)
    }

    /// Validates every entry in `patch` before any mutation occurs.
    ///
    /// On success, returns the sorted list of keys in `patch` that require a resource restart.
    pub fn validate_patch(
        &self,
        patch: &BTreeMap<String, ConfigValue>,
    ) -> Result<Vec<String>, Vec<ConfigValidationError>> {
        let mut errors = Vec::new();
        let mut restart_keys = Vec::new();
        for (key, value) in patch {
            match self.field(key) {
                None => errors.push(ConfigValidationError {
                    field: key.clone(),
                    message: format!(
                        "unknown config key '{key}' for resource '{}'",
                        self.resource
                    ),
                }),
                Some(field) => {
                    if let Err(e) = field.validate(value) {
                        errors.push(e);
                    } else if field.apply_mode == ConfigApplyMode::RestartRequired {
                        restart_keys.push(key.clone());
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(restart_keys)
        } else {
            Err(errors)
        }
    }

    /// Loads `<resource_dir>/config_schema.toml` if present, rejecting symlinks and oversized files.
    pub fn load_from_resource_dir(
        resource_name: &str,
        resource_dir: &Path,
    ) -> Result<Option<Self>, ConfigSchemaError> {
        validate_resource_name(resource_name)
            .map_err(|e| ConfigSchemaError::InvalidSchema(e.to_string()))?;
        let candidate = resource_dir.join(CONFIG_SCHEMA_FILENAME);
        if !candidate.exists() {
            return Ok(None);
        }
        let (_, confined) = resolve_confined_path(resource_dir, CONFIG_SCHEMA_FILENAME)
            .map_err(|e| ConfigSchemaError::InvalidSchema(e.to_string()))?;
        let meta = fs::symlink_metadata(&confined).map_err(|source| ConfigSchemaError::Io {
            path: confined.display().to_string(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(ConfigSchemaError::InvalidSchema(
                "refusing to read symlinked config_schema.toml".to_owned(),
            ));
        }
        if meta.len() > MAX_CONFIG_SCHEMA_BYTES as u64 {
            return Err(ConfigSchemaError::InvalidSchema(format!(
                "config_schema.toml exceeds {MAX_CONFIG_SCHEMA_BYTES} bytes"
            )));
        }
        let text = fs::read_to_string(&confined).map_err(|source| ConfigSchemaError::Io {
            path: confined.display().to_string(),
            source,
        })?;
        parse_config_schema_toml(resource_name, &text).map(Some)
    }

    /// Serializes the schema definition to JSON for the Web Panel visual editor.
    /// Sensitive field defaults are ALWAYS redacted.
    pub fn to_json(&self) -> String {
        let mut out = format!(
            r#"{{"resource":"{}","schema_version":{},"description":"{}","fields":["#,
            escape_json_str(&self.resource),
            self.schema_version,
            escape_json_str(&self.description),
        );
        for (i, field) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"key":"{}","label":"{}","description":"{}","section":"{}","type":"{}","sensitive":{},"apply_mode":"{}","required_role":"{}","default":{}"#,
                escape_json_str(&field.key),
                escape_json_str(&field.label),
                escape_json_str(&field.description),
                escape_json_str(&field.section),
                field.kind.type_name(),
                field.sensitive,
                field.apply_mode.as_str(),
                field.required_role.as_str(),
                field.kind.default_value().to_json(field.sensitive),
            ));
            match &field.kind {
                ConfigFieldKind::Bool { .. } => {}
                ConfigFieldKind::Integer { min, max, step, .. } => {
                    if let Some(v) = min {
                        out.push_str(&format!(r#","min":{v}"#));
                    }
                    if let Some(v) = max {
                        out.push_str(&format!(r#","max":{v}"#));
                    }
                    if let Some(v) = step {
                        out.push_str(&format!(r#","step":{v}"#));
                    }
                }
                ConfigFieldKind::Float { min, max, step, .. } => {
                    if let Some(v) = min {
                        out.push_str(&format!(r#","min":{v}"#));
                    }
                    if let Some(v) = max {
                        out.push_str(&format!(r#","max":{v}"#));
                    }
                    if let Some(v) = step {
                        out.push_str(&format!(r#","step":{v}"#));
                    }
                }
                ConfigFieldKind::Text {
                    min_len,
                    max_len,
                    pattern,
                    ..
                } => {
                    if let Some(v) = min_len {
                        out.push_str(&format!(r#","min_len":{v}"#));
                    }
                    if let Some(v) = max_len {
                        out.push_str(&format!(r#","max_len":{v}"#));
                    }
                    if let Some(p) = pattern {
                        out.push_str(&format!(
                            r#","pattern":"{}""#,
                            escape_json_str(&p.as_rule_str())
                        ));
                    }
                }
                ConfigFieldKind::Dropdown { options, .. } => {
                    out.push_str(r#","options":["#);
                    for (j, opt) in options.iter().enumerate() {
                        if j > 0 {
                            out.push(',');
                        }
                        out.push_str(&format!(
                            r#"{{"value":"{}","label":"{}"}}"#,
                            escape_json_str(&opt.value),
                            escape_json_str(&opt.label),
                        ));
                    }
                    out.push(']');
                }
                ConfigFieldKind::List {
                    item_kind,
                    min_items,
                    max_items,
                    unique,
                    item_max_len,
                    allowed_items,
                    ..
                } => {
                    out.push_str(&format!(
                        r#","item_kind":"{}","unique":{}"#,
                        item_kind.as_str(),
                        unique
                    ));
                    if let Some(v) = min_items {
                        out.push_str(&format!(r#","min_items":{v}"#));
                    }
                    if let Some(v) = max_items {
                        out.push_str(&format!(r#","max_items":{v}"#));
                    }
                    if let Some(v) = item_max_len {
                        out.push_str(&format!(r#","item_max_len":{v}"#));
                    }
                    if let Some(allowed) = allowed_items {
                        out.push_str(r#","allowed_items":["#);
                        for (j, a) in allowed.iter().enumerate() {
                            if j > 0 {
                                out.push(',');
                            }
                            out.push_str(&format!(r#""{}""#, escape_json_str(a)));
                        }
                        out.push(']');
                    }
                }
            }
            out.push('}');
        }
        out.push_str("]}");
        out
    }
}

/// Validates a config field key (`1..=64` ASCII `[a-z0-9_.-]`, starting with alphanumeric).
pub fn validate_field_key(key: &str) -> Result<(), ConfigSchemaError> {
    if key.is_empty() || key.len() > MAX_FIELD_KEY_LEN {
        return Err(ConfigSchemaError::InvalidSchema(format!(
            "field key '{key}' must be 1..={MAX_FIELD_KEY_LEN} bytes"
        )));
    }
    let bytes = key.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(ConfigSchemaError::InvalidSchema(format!(
            "field key '{key}' must start with an ASCII letter or digit"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(ConfigSchemaError::InvalidSchema(format!(
            "field key '{key}' may contain only lowercase ASCII letters, digits, '_', '-', and '.'"
        )));
    }
    Ok(())
}

/// Parses a `config_schema.toml` document into a validated [`ResourceConfigSchema`].
///
/// Supported TOML syntax:
/// ```toml
/// [schema]
/// version = 1
/// description = "Economy resource tuning"
///
/// [[fields]]
/// key = "tax_rate"
/// label = "Sales Tax Rate"
/// description = "Percentage applied to shop purchases"
/// section = "Economy"
/// type = "float"
/// default = 0.05
/// min = 0.0
/// max = 0.5
/// apply = "live"
/// role = "admin"
/// ```
pub fn parse_config_schema_toml(
    resource_name: &str,
    content: &str,
) -> Result<ResourceConfigSchema, ConfigSchemaError> {
    validate_resource_name(resource_name)
        .map_err(|e| ConfigSchemaError::InvalidSchema(e.to_string()))?;
    if content.len() > MAX_CONFIG_SCHEMA_BYTES {
        return Err(ConfigSchemaError::InvalidSchema(format!(
            "config_schema.toml exceeds {MAX_CONFIG_SCHEMA_BYTES} bytes"
        )));
    }

    let mut schema_version: u32 = 1;
    let mut description = String::new();
    let mut raw_fields: Vec<BTreeMap<String, String>> = Vec::new();
    let mut in_schema_section = false;
    let mut current_field: Option<BTreeMap<String, String>> = None;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[schema]" || line == "[config_schema]" {
            if let Some(f) = current_field.take() {
                raw_fields.push(f);
            }
            in_schema_section = true;
            continue;
        }
        if line == "[[fields]]" || line == "[[config_schema.fields]]" {
            if let Some(f) = current_field.take() {
                raw_fields.push(f);
            }
            if raw_fields.len() >= MAX_SCHEMA_FIELDS {
                return Err(ConfigSchemaError::InvalidSchema(format!(
                    "schema exceeds maximum {MAX_SCHEMA_FIELDS} fields"
                )));
            }
            in_schema_section = false;
            current_field = Some(BTreeMap::new());
            continue;
        }
        if line.starts_with('[') {
            return Err(ConfigSchemaError::InvalidSchema(format!(
                "line {line_no}: unsupported section header '{line}'"
            )));
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(ConfigSchemaError::InvalidSchema(format!(
                "line {line_no}: expected 'key = value'"
            )));
        };
        let key = k.trim();
        let val = v.trim();
        if in_schema_section {
            match key {
                "version" | "schema_version" => {
                    schema_version = val.parse::<u32>().map_err(|_| {
                        ConfigSchemaError::InvalidSchema(format!(
                            "line {line_no}: invalid schema version '{val}'"
                        ))
                    })?;
                    if schema_version == 0 {
                        return Err(ConfigSchemaError::InvalidSchema(
                            "schema version must be >= 1".to_owned(),
                        ));
                    }
                }
                "description" => {
                    description = parse_toml_string(val).map_err(|e| {
                        ConfigSchemaError::InvalidSchema(format!("line {line_no}: {e}"))
                    })?;
                }
                other => {
                    return Err(ConfigSchemaError::InvalidSchema(format!(
                        "line {line_no}: unknown [schema] key '{other}'"
                    )));
                }
            }
        } else if let Some(field_map) = current_field.as_mut() {
            if field_map.insert(key.to_owned(), val.to_owned()).is_some() {
                return Err(ConfigSchemaError::InvalidSchema(format!(
                    "line {line_no}: duplicate field property '{key}'"
                )));
            }
        } else {
            return Err(ConfigSchemaError::InvalidSchema(format!(
                "line {line_no}: key '{key}' appeared before [schema] or [[fields]]"
            )));
        }
    }

    if let Some(f) = current_field.take() {
        raw_fields.push(f);
    }

    let mut seen_keys = HashSet::new();
    let mut fields = Vec::with_capacity(raw_fields.len());
    for (idx, map) in raw_fields.iter().enumerate() {
        let field = build_field_def(idx, map)?;
        if !seen_keys.insert(field.key.clone()) {
            return Err(ConfigSchemaError::InvalidSchema(format!(
                "duplicate config field key '{}'",
                field.key
            )));
        }
        // Validate the schema's own default value against its own constraints!
        let default_val = field.kind.default_value();
        field.validate(&default_val).map_err(|e| {
            ConfigSchemaError::InvalidSchema(format!(
                "default value for field '{}' fails validation: {}",
                field.key, e.message
            ))
        })?;
        fields.push(field);
    }

    Ok(ResourceConfigSchema {
        resource: resource_name.to_owned(),
        schema_version,
        description,
        fields,
    })
}

fn build_field_def(
    idx: usize,
    map: &BTreeMap<String, String>,
) -> Result<ConfigFieldDef, ConfigSchemaError> {
    let err = |msg: String| ConfigSchemaError::InvalidSchema(format!("field #{idx}: {msg}"));
    let key_raw = map
        .get("key")
        .ok_or_else(|| err("missing required property 'key'".to_owned()))?;
    let key = parse_toml_string(key_raw).map_err(&err)?;
    validate_field_key(&key)?;

    let label = match map.get("label") {
        Some(v) => parse_toml_string(v).map_err(&err)?,
        None => key.clone(),
    };
    let description = match map.get("description") {
        Some(v) => parse_toml_string(v).map_err(&err)?,
        None => String::new(),
    };
    let section = match map.get("section") {
        Some(v) => {
            let s = parse_toml_string(v).map_err(&err)?;
            if s.trim().is_empty() {
                "General".to_owned()
            } else {
                s
            }
        }
        None => "General".to_owned(),
    };
    let sensitive = match map.get("sensitive") {
        Some(v) => parse_toml_bool(v).map_err(&err)?,
        None => false,
    };
    let apply_mode = match map.get("apply").or_else(|| map.get("apply_mode")) {
        Some(v) => {
            let s = parse_toml_string(v).map_err(&err)?;
            ConfigApplyMode::parse(&s).ok_or_else(|| {
                err(format!(
                    "invalid apply mode '{s}' (expected live or restart_required)"
                ))
            })?
        }
        None => ConfigApplyMode::Live,
    };
    let required_role = match map.get("role").or_else(|| map.get("required_role")) {
        Some(v) => {
            let s = parse_toml_string(v).map_err(&err)?;
            ConfigAdminRole::parse(&s).ok_or_else(|| err(format!("invalid role '{s}'")))?
        }
        None => ConfigAdminRole::Admin,
    };

    let type_raw = map
        .get("type")
        .ok_or_else(|| err(format!("field '{key}' missing required property 'type'")))?;
    let type_str = parse_toml_string(type_raw)
        .map_err(&err)?
        .to_ascii_lowercase();

    let kind = match type_str.as_str() {
        "bool" | "boolean" => {
            let default = match map.get("default") {
                Some(v) => parse_toml_bool(v).map_err(&err)?,
                None => false,
            };
            ConfigFieldKind::Bool { default }
        }
        "integer" | "int" => {
            let default = map
                .get("default")
                .ok_or_else(|| err(format!("integer field '{key}' missing 'default'")))?
                .parse::<i64>()
                .map_err(|_| err(format!("integer field '{key}' has invalid default")))?;
            let min = map
                .get("min")
                .map(|v| {
                    v.parse::<i64>()
                        .map_err(|_| err(format!("integer field '{key}' has invalid min")))
                })
                .transpose()?;
            let max = map
                .get("max")
                .map(|v| {
                    v.parse::<i64>()
                        .map_err(|_| err(format!("integer field '{key}' has invalid max")))
                })
                .transpose()?;
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err(err(format!("field '{key}' has min ({lo}) > max ({hi})")));
            }
            let step = map
                .get("step")
                .map(|v| {
                    v.parse::<i64>()
                        .map_err(|_| err(format!("integer field '{key}' has invalid step")))
                })
                .transpose()?;
            if let Some(st) = step
                && st <= 0
            {
                return Err(err(format!("field '{key}' step must be positive")));
            }
            ConfigFieldKind::Integer {
                default,
                min,
                max,
                step,
            }
        }
        "float" | "number" => {
            let default = map
                .get("default")
                .ok_or_else(|| err(format!("float field '{key}' missing 'default'")))?
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .ok_or_else(|| err(format!("float field '{key}' has invalid default")))?;
            let min = map
                .get("min")
                .map(|v| {
                    v.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .ok_or_else(|| err(format!("float field '{key}' has invalid min")))
                })
                .transpose()?;
            let max = map
                .get("max")
                .map(|v| {
                    v.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .ok_or_else(|| err(format!("float field '{key}' has invalid max")))
                })
                .transpose()?;
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err(err(format!("field '{key}' has min ({lo}) > max ({hi})")));
            }
            let step = map
                .get("step")
                .map(|v| {
                    v.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .ok_or_else(|| err(format!("float field '{key}' has invalid step")))
                })
                .transpose()?;
            ConfigFieldKind::Float {
                default,
                min,
                max,
                step,
            }
        }
        "text" | "string" => {
            let default = match map.get("default") {
                Some(v) => parse_toml_string(v).map_err(&err)?,
                None => String::new(),
            };
            let min_len = map
                .get("min_len")
                .map(|v| {
                    v.parse::<usize>()
                        .map_err(|_| err(format!("text field '{key}' has invalid min_len")))
                })
                .transpose()?;
            let max_len = map
                .get("max_len")
                .map(|v| {
                    v.parse::<usize>()
                        .map_err(|_| err(format!("text field '{key}' has invalid max_len")))
                })
                .transpose()?;
            if let (Some(lo), Some(hi)) = (min_len, max_len)
                && lo > hi
            {
                return Err(err(format!(
                    "field '{key}' has min_len ({lo}) > max_len ({hi})"
                )));
            }
            let pattern = map
                .get("pattern")
                .map(|v| {
                    let s = parse_toml_string(v).map_err(&err)?;
                    TextPatternRule::parse(&s)
                        .ok_or_else(|| err(format!("unknown text validation pattern '{s}'")))
                })
                .transpose()?;
            ConfigFieldKind::Text {
                default,
                min_len,
                max_len,
                pattern,
            }
        }
        "dropdown" | "select" | "enum" => {
            let opts_raw = map
                .get("options")
                .ok_or_else(|| err(format!("dropdown field '{key}' missing 'options'")))?;
            let opt_strings = parse_toml_string_array(opts_raw).map_err(&err)?;
            if opt_strings.is_empty() || opt_strings.len() > MAX_DROPDOWN_OPTIONS {
                return Err(err(format!(
                    "dropdown field '{key}' must have 1..={MAX_DROPDOWN_OPTIONS} options"
                )));
            }
            let mut options = Vec::with_capacity(opt_strings.len());
            let mut seen_opt = HashSet::new();
            for entry in opt_strings {
                let (val, lbl) = match entry.split_once(':') {
                    Some((v, l)) if !v.trim().is_empty() && !l.trim().is_empty() => {
                        (v.trim().to_owned(), l.trim().to_owned())
                    }
                    _ => (entry.clone(), entry),
                };
                if !seen_opt.insert(val.clone()) {
                    return Err(err(format!(
                        "dropdown field '{key}' has duplicate option '{val}'"
                    )));
                }
                options.push(DropdownOption {
                    value: val,
                    label: lbl,
                });
            }
            let default = match map.get("default") {
                Some(v) => parse_toml_string(v).map_err(&err)?,
                None => options[0].value.clone(),
            };
            ConfigFieldKind::Dropdown { default, options }
        }
        "list" | "array" => {
            let item_kind = match map.get("item_kind") {
                Some(v) => {
                    let s = parse_toml_string(v).map_err(&err)?;
                    ListItemKind::parse(&s)
                        .ok_or_else(|| err(format!("invalid list item_kind '{s}'")))?
                }
                None => ListItemKind::Text,
            };
            let default = match map.get("default") {
                Some(v) => parse_toml_string_array(v).map_err(&err)?,
                None => Vec::new(),
            };
            let min_items = map
                .get("min_items")
                .map(|v| {
                    v.parse::<usize>()
                        .map_err(|_| err(format!("list field '{key}' has invalid min_items")))
                })
                .transpose()?;
            let max_items = map
                .get("max_items")
                .map(|v| {
                    v.parse::<usize>()
                        .map_err(|_| err(format!("list field '{key}' has invalid max_items")))
                })
                .transpose()?;
            if let (Some(lo), Some(hi)) = (min_items, max_items)
                && lo > hi
            {
                return Err(err(format!(
                    "field '{key}' has min_items ({lo}) > max_items ({hi})"
                )));
            }
            let unique = match map.get("unique") {
                Some(v) => parse_toml_bool(v).map_err(&err)?,
                None => false,
            };
            let item_max_len = map
                .get("item_max_len")
                .map(|v| {
                    v.parse::<usize>()
                        .map_err(|_| err(format!("list field '{key}' has invalid item_max_len")))
                })
                .transpose()?;
            let allowed_items = map
                .get("allowed_items")
                .map(|v| parse_toml_string_array(v).map_err(&err))
                .transpose()?;
            ConfigFieldKind::List {
                default,
                item_kind,
                min_items,
                max_items,
                unique,
                item_max_len,
                allowed_items,
            }
        }
        other => {
            return Err(err(format!(
                "unsupported field type '{other}' (expected bool, integer, float, text, dropdown, or list)"
            )));
        }
    };

    Ok(ConfigFieldDef {
        key,
        label,
        description,
        section,
        kind,
        sensitive,
        apply_mode,
        required_role,
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_bool(raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("expected true or false, got '{other}'")),
    }
}

fn parse_toml_string(raw: &str) -> Result<String, String> {
    parse_json_string_literal(raw.trim())
}

fn parse_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    parse_json_string_array(raw.trim())
}

fn parse_json_string_literal(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if !s.starts_with('"') || !s.ends_with('"') || s.len() < 2 {
        return Err(format!("expected quoted string, got '{s}'"));
    }
    let inner = &s[1..s.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    return Err(format!("unsupported escape sequence '\\{other}'"));
                }
                None => return Err("unterminated escape sequence in string".to_owned()),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_json_string_array(raw: &str) -> Result<Vec<String>, String> {
    let s = raw.trim();
    if !s.starts_with('[') || !s.ends_with(']') {
        return Err(format!("expected string array '[...]', got '{s}'"));
    }
    let inner = s[1..s.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let piece = inner[start..idx].trim();
                items.push(parse_json_string_literal(piece)?);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return Err("unterminated string inside array".to_owned());
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        items.push(parse_json_string_literal(tail)?);
    }
    Ok(items)
}

/// Escapes a string for embedding inside a JSON string literal.
pub fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SCHEMA: &str = r#"
[schema]
version = 2
description = "Economy and shop tuning"

[[fields]]
key = "enabled"
label = "Enable Economy"
description = "Toggles player cash and bank tracking"
section = "Core"
type = "bool"
default = true
apply = "live"
role = "admin"

[[fields]]
key = "starting_cash"
label = "Starting Cash"
description = "Initial cash granted to new characters"
section = "Core"
type = "integer"
default = 500
min = 0
max = 100000
step = 50
apply = "live"
role = "admin"

[[fields]]
key = "tax_rate"
label = "Sales Tax Rate"
description = "Fractional sales tax"
section = "Taxation"
type = "float"
default = 0.05
min = 0.0
max = 0.5
step = 0.01
apply = "live"
role = "admin"

[[fields]]
key = "api_secret"
label = "External Ledger Secret"
description = "Bearer secret used by server-side export"
section = "Security"
type = "text"
default = "change-me-now"
min_len = 8
max_len = 128
pattern = "no_whitespace"
sensitive = true
apply = "restart_required"
role = "superadmin"

[[fields]]
key = "currency_mode"
label = "Currency Mode"
description = "Display style"
section = "Core"
type = "dropdown"
default = "usd"
options = ["usd:US Dollar ($)", "eur:Euro", "credits:Credits"]
apply = "live"
role = "moderator"

[[fields]]
key = "allowed_zones"
label = "Allowed Shop Zones"
description = "Zone IDs permitted to open shops"
section = "Shops"
type = "list"
item_kind = "text"
default = ["downtown", "harbor"]
min_items = 1
max_items = 5
unique = true
item_max_len = 32
apply = "restart_required"
role = "admin"
"#;

    #[test]
    fn parses_all_six_field_types_and_redacts_sensitive_schema_defaults() {
        let schema =
            parse_config_schema_toml("americasm-economy", SAMPLE_SCHEMA).expect("valid schema");
        assert_eq!(schema.resource, "americasm-economy");
        assert_eq!(schema.schema_version, 2);
        assert_eq!(schema.fields.len(), 6);

        let secret_field = schema.field("api_secret").expect("api_secret field");
        assert!(secret_field.sensitive);
        assert_eq!(secret_field.apply_mode, ConfigApplyMode::RestartRequired);
        assert_eq!(secret_field.required_role, ConfigAdminRole::Superadmin);

        let json = schema.to_json();
        assert!(
            !json.contains("change-me-now"),
            "sensitive default must be redacted in JSON"
        );
        assert!(json.contains(REDACTED_VALUE));
        assert!(json.contains(r#""apply_mode":"restart_required""#));
    }

    #[test]
    fn validates_bounds_steps_patterns_dropdown_and_list_constraints() {
        let schema = parse_config_schema_toml("americasm-economy", SAMPLE_SCHEMA).unwrap();

        assert!(
            schema
                .validate_value("starting_cash", &ConfigValue::Integer(1000))
                .is_ok()
        );
        assert!(
            schema
                .validate_value("starting_cash", &ConfigValue::Integer(-50))
                .is_err()
        );
        assert!(
            schema
                .validate_value("starting_cash", &ConfigValue::Integer(525))
                .is_err()
        );
        assert!(
            schema
                .validate_value("tax_rate", &ConfigValue::Float(0.75))
                .is_err()
        );
        assert!(
            schema
                .validate_value("tax_rate", &ConfigValue::Float(f64::NAN))
                .is_err()
        );
        assert!(
            schema
                .validate_value(
                    "api_secret",
                    &ConfigValue::Text("has space here".to_owned())
                )
                .is_err()
        );
        assert!(
            schema
                .validate_value("currency_mode", &ConfigValue::Dropdown("gbp".to_owned()))
                .is_err()
        );
        assert!(
            schema
                .validate_value(
                    "allowed_zones",
                    &ConfigValue::List(vec!["dup".to_owned(), "dup".to_owned()])
                )
                .is_err()
        );
        assert!(
            schema
                .validate_value("allowed_zones", &ConfigValue::List(vec![]))
                .is_err()
        );
    }

    #[test]
    fn rejects_invalid_default_or_duplicate_keys() {
        let bad_default = r#"
[[fields]]
key = "cap"
type = "integer"
default = 999
min = 0
max = 100
"#;
        assert!(parse_config_schema_toml("demo", bad_default).is_err());

        let dup_key = r#"
[[fields]]
key = "flag"
type = "bool"
default = true

[[fields]]
key = "flag"
type = "bool"
default = false
"#;
        assert!(parse_config_schema_toml("demo", dup_key).is_err());
    }
}

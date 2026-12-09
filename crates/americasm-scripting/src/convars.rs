//! Bounded server/client ConVars store (`GetConvar`, `GetConvarInt`, `SetConvar`,
//! `SetConvarReplicated`, `SetConvarServerInfo`) with strict scoping (`ServerOnly`,
//! `Replicated`, `ServerInfo`), key/value validation, secret redaction helper, and capacity limits.

use std::collections::BTreeMap;

use crate::ScriptError;

/// Maximum number of ConVars permitted in a single [`ConVarStore`].
pub const MAX_CONVARS: usize = 512;

/// Maximum byte length of a ConVar key (`1..=128` ASCII `[A-Za-z0-9_.:-]`).
pub const MAX_CONVAR_KEY_LEN: usize = 128;

/// Maximum byte length of a ConVar string value (`<= 4096` bytes, no NUL/CRLF).
pub const MAX_CONVAR_VAL_LEN: usize = 4_096;

/// Canonical `BagTarget::Global` key prefix used to replicate `Replicated` (`setr`) ConVars.
pub const CONVAR_STATE_BAG_PREFIX: &str = "__convar:";

/// Canonical `ServerInfo` ConVar key updated by `SetGameType(name)`.
pub const CONVAR_GAMETYPE: &str = "gametype";

/// Canonical `ServerInfo` ConVar key updated by `SetMapName(name)`.
pub const CONVAR_MAPNAME: &str = "mapname";

/// Visibility and replication scope of a ConVar.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ConVarScope {
    /// Server-private ConVar (`set` / `[convars]` / `SetConvar`).
    /// **NEVER** replicated to clients!
    ServerOnly,
    /// Replicated ConVar (`setr` / `[replicated_convars]` / `SetConvarReplicated`).
    /// Replicated to clients via `GlobalState["__convar:<key>"]` on connect and live change.
    Replicated,
    /// Server metadata ConVar (`sets` / `[server_info_convars]` / `SetConvarServerInfo`).
    /// Exposed in server info / admin status; not replicated as client `__convar:` bag unless `Replicated`.
    ServerInfo,
}

impl ConVarScope {
    /// Canonical lowercase scope name used in admin HTTP JSON and console output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ServerOnly => "server_only",
            Self::Replicated => "replicated",
            Self::ServerInfo => "server_info",
        }
    }

    /// Short cfg directive tag (`set` / `setr` / `sets`).
    pub const fn directive(self) -> &'static str {
        match self {
            Self::ServerOnly => "set",
            Self::Replicated => "setr",
            Self::ServerInfo => "sets",
        }
    }
}

/// Stored ConVar value and scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConVarEntry {
    pub value: String,
    pub scope: ConVarScope,
}

impl ConVarEntry {
    pub const fn is_replicated(&self) -> bool {
        matches!(self.scope, ConVarScope::Replicated)
    }

    pub const fn is_server_info(&self) -> bool {
        matches!(self.scope, ConVarScope::ServerInfo)
    }

    pub const fn is_server_only(&self) -> bool {
        matches!(self.scope, ConVarScope::ServerOnly)
    }
}

/// Backward-compatible alias for [`ConVarEntry`].
pub type ConvarEntry = ConVarEntry;

/// Sensitive key substrings that trigger automatic value redaction for `ServerOnly` ConVars
/// in admin HTTP responses (`GET /v1/convars`).
pub const SENSITIVE_CONVAR_SUBSTRINGS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "key",
    "dsn",
    "auth",
];

/// Returns `true` if `key` contains any sensitive credential substring (case-insensitive).
pub fn is_sensitive_convar_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_CONVAR_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Returns `true` if a ConVar with `(key, scope)` should be redacted in `GET /v1/convars`.
///
/// Only `ServerOnly` ConVars whose name contains a sensitive substring are redacted.
pub fn should_redact_convar(key: &str, scope: ConVarScope) -> bool {
    scope == ConVarScope::ServerOnly && is_sensitive_convar_key(key)
}

/// Validates and normalizes a ConVar key (`1..=128` ASCII `[A-Za-z0-9_.:-]`, lowercased).
pub fn validate_convar_key(key: &str) -> Result<String, ScriptError> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_CONVAR_KEY_LEN {
        return Err(ScriptError::InvalidPayload(format!(
            "convar key must be 1..={MAX_CONVAR_KEY_LEN} bytes"
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return Err(ScriptError::InvalidPayload(format!(
            "invalid convar key '{trimmed}': only ASCII [A-Za-z0-9_.:-] allowed"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Validates a ConVar value (`<= 4096` bytes, no NUL or CR/LF bytes).
pub fn validate_convar_value(value: &str) -> Result<String, ScriptError> {
    if value.len() > MAX_CONVAR_VAL_LEN {
        return Err(ScriptError::PayloadTooLarge {
            got: value.len(),
            max: MAX_CONVAR_VAL_LEN,
        });
    }
    if value
        .as_bytes()
        .iter()
        .any(|&b| b == 0 || b == b'\r' || b == b'\n')
    {
        return Err(ScriptError::InvalidPayload(
            "convar value must not contain NUL or CR/LF characters".to_owned(),
        ));
    }
    Ok(value.to_owned())
}

/// Bounded key-value store backing `GetConvar`, `GetConvarInt`, `SetConvar`,
/// `SetConvarReplicated`, and `SetConvarServerInfo`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConVarStore {
    entries: BTreeMap<String, ConVarEntry>,
}

/// Backward-compatible alias for [`ConVarStore`].
pub type ConvarStore = ConVarStore;

impl ConVarStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Reads a ConVar string value by key (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        let key = validate_convar_key(name).ok()?;
        self.entries.get(&key).map(|e| e.value.as_str())
    }

    /// Reads a ConVar entry (value + scope) by key (case-insensitive).
    pub fn get_entry(&self, name: &str) -> Option<&ConVarEntry> {
        let key = validate_convar_key(name).ok()?;
        self.entries.get(&key)
    }

    /// Reads a ConVar parsed as a signed 64-bit integer (supports decimal strings).
    pub fn get_int(&self, name: &str) -> Option<i64> {
        let raw = self.get(name)?.trim();
        if let Ok(i) = raw.parse::<i64>() {
            return Some(i);
        }
        if let Ok(f) = raw.parse::<f64>()
            && f.is_finite()
            && f >= (i64::MIN as f64)
            && f <= (i64::MAX as f64)
        {
            return Some(f.trunc() as i64);
        }
        None
    }

    /// Sets or updates a ConVar with an explicit [`ConVarScope`], enforcing key/value
    /// validation and [`MAX_CONVARS`].
    pub fn set_scoped(
        &mut self,
        name: &str,
        value: &str,
        scope: ConVarScope,
    ) -> Result<(), ScriptError> {
        let key = validate_convar_key(name)?;
        let val = validate_convar_value(value)?;
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_CONVARS {
            return Err(ScriptError::SandboxViolation(format!(
                "convar store capacity limit ({MAX_CONVARS}) reached"
            )));
        }
        self.entries.insert(key, ConVarEntry { value: val, scope });
        Ok(())
    }

    /// Sets or updates a ConVar (`replicated == true` -> `Replicated`, `false` -> `ServerOnly`).
    pub fn set(&mut self, name: &str, value: &str, replicated: bool) -> Result<(), ScriptError> {
        let scope = if replicated {
            ConVarScope::Replicated
        } else {
            ConVarScope::ServerOnly
        };
        self.set_scoped(name, value, scope)
    }

    /// Sets or updates a `ServerInfo` (`sets`) ConVar.
    pub fn set_server_info(&mut self, name: &str, value: &str) -> Result<(), ScriptError> {
        self.set_scoped(name, value, ConVarScope::ServerInfo)
    }

    /// Returns all `(key, value, scope)` entries sorted by key.
    pub fn snapshot_scoped(&self) -> Vec<(String, String, ConVarScope)> {
        self.entries
            .iter()
            .map(|(k, e)| (k.clone(), e.value.clone(), e.scope))
            .collect()
    }

    /// Returns all `(key, value, replicated)` entries sorted by key.
    pub fn snapshot(&self) -> Vec<(String, String, bool)> {
        self.entries
            .iter()
            .map(|(k, e)| (k.clone(), e.value.clone(), e.is_replicated()))
            .collect()
    }

    /// Returns only `Replicated` (`setr`) `(key, value)` entries sorted by key.
    ///
    /// **NEVER** includes `ServerOnly` entries.
    pub fn replicated_snapshot(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|(_, e)| e.is_replicated())
            .map(|(k, e)| (k.clone(), e.value.clone()))
            .collect()
    }

    /// Returns only `ServerInfo` (`sets`) `(key, value)` entries sorted by key.
    pub fn server_info_snapshot(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|(_, e)| e.is_server_info())
            .map(|(k, e)| (k.clone(), e.value.clone()))
            .collect()
    }
}

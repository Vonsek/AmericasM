//! Bounded server/client ConVars store (`GetConvar`, `GetConvarInt`, `SetConvar`,
//! `SetConvarReplicated`) with strict key/value length and capacity limits.

use std::collections::BTreeMap;

use crate::ScriptError;

/// Maximum number of ConVars permitted in a single [`ConvarStore`].
pub const MAX_CONVARS: usize = 256;

/// Maximum byte length of a ConVar name.
pub const MAX_CONVAR_KEY_LEN: usize = 64;

/// Maximum byte length of a ConVar string value.
pub const MAX_CONVAR_VAL_LEN: usize = 512;

/// Stored ConVar value and replication flag.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConvarEntry {
    pub value: String,
    pub replicated: bool,
}

/// Validates and normalizes a ConVar key (`1..=64` ASCII `[A-Za-z0-9_.:-]`, lowercased).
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

/// Validates a ConVar value (`<= 512` bytes, no NUL bytes).
pub fn validate_convar_value(value: &str) -> Result<String, ScriptError> {
    if value.len() > MAX_CONVAR_VAL_LEN {
        return Err(ScriptError::PayloadTooLarge {
            got: value.len(),
            max: MAX_CONVAR_VAL_LEN,
        });
    }
    if value.as_bytes().contains(&0) {
        return Err(ScriptError::InvalidPayload(
            "convar value must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(value.to_owned())
}

/// Bounded key-value store backing `GetConvar` / `GetConvarInt` / `SetConvar` / `SetConvarReplicated`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConvarStore {
    entries: BTreeMap<String, ConvarEntry>,
}

impl ConvarStore {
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

    /// Sets or updates a ConVar, enforcing key/value length bounds and [`MAX_CONVARS`].
    pub fn set(&mut self, name: &str, value: &str, replicated: bool) -> Result<(), ScriptError> {
        let key = validate_convar_key(name)?;
        let val = validate_convar_value(value)?;
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_CONVARS {
            return Err(ScriptError::SandboxViolation(format!(
                "convar store capacity limit ({MAX_CONVARS}) reached"
            )));
        }
        self.entries.insert(
            key,
            ConvarEntry {
                value: val,
                replicated,
            },
        );
        Ok(())
    }

    /// Returns all `(key, value, replicated)` entries sorted by key.
    pub fn snapshot(&self) -> Vec<(String, String, bool)> {
        self.entries
            .iter()
            .map(|(k, e)| (k.clone(), e.value.clone(), e.replicated))
            .collect()
    }

    /// Returns only replicated `(key, value)` entries sorted by key.
    pub fn replicated_snapshot(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|(_, e)| e.replicated)
            .map(|(k, e)| (k.clone(), e.value.clone()))
            .collect()
    }
}

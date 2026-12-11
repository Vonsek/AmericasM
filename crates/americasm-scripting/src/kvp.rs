//! Per-resource persistent Key-Value Pair (KVP) store types, validation, [`KvpBridge`] trait,
//! bounded [`InMemoryKvpStore`], and per-resource [`KvpFindHandleTable`].
//!
//! Strictly namespaced by calling resource name: Resource A can **never** read, overwrite,
//! delete, or iterate Resource B's KVP entries or find handles.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use crate::ScriptError;

/// Maximum byte length of a KVP key (`1..=128` bytes, no NUL).
pub const MAX_KVP_KEY_LEN: usize = 128;

/// Maximum byte length of a KVP string value (`64 KiB`).
pub const MAX_KVP_VAL_BYTES: usize = 64 * 1024;

/// Maximum KVP keys permitted per resource on the server (`americasm.db` SQLite WAL).
pub const MAX_SERVER_KVP_KEYS_PER_RESOURCE: usize = 4_096;

/// Maximum KVP keys permitted per resource on the client (`<data-mp>\kvp\<resource>.json`).
pub const MAX_CLIENT_KVP_KEYS_PER_RESOURCE: usize = 512;

/// Maximum total serialized byte budget per resource on the client (`512 KiB`).
pub const MAX_CLIENT_KVP_BYTES_PER_RESOURCE: usize = 512 * 1024;

/// Maximum concurrent active `StartFindKvp` handles permitted per resource (prevents handle leaks).
pub const MAX_KVP_FIND_HANDLES_PER_RESOURCE: usize = 32;

/// Storage type tag persisted alongside each KVP entry (`kind TEXT NOT NULL`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum KvpKind {
    String,
    Int,
    Float,
}

impl KvpKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "str",
            Self::Int => "int",
            Self::Float => "float",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "str" | "string" => Some(Self::String),
            "int" | "integer" => Some(Self::Int),
            "float" | "number" => Some(Self::Float),
            _ => None,
        }
    }
}

/// Typed KVP value stored per `(resource, key)`.
#[derive(Clone, Debug, PartialEq)]
pub enum KvpValue {
    String(String),
    Int(i64),
    Float(f64),
}

impl KvpValue {
    pub const fn kind(&self) -> KvpKind {
        match self {
            Self::String(_) => KvpKind::String,
            Self::Int(_) => KvpKind::Int,
            Self::Float(_) => KvpKind::Float,
        }
    }

    /// Serializes the value into its canonical `TEXT` storage representation.
    pub fn to_storage_string(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => format!("{f:?}"),
        }
    }

    /// Decodes a value from `(kind, val)` storage columns.
    pub fn from_storage(kind: &str, raw: &str) -> Option<Self> {
        match KvpKind::parse(kind)? {
            KvpKind::String => Some(Self::String(raw.to_owned())),
            KvpKind::Int => raw.trim().parse::<i64>().ok().map(Self::Int),
            KvpKind::Float => raw
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(Self::Float),
        }
    }

    /// Interprets this KVP value as a string (`GetResourceKvpString`).
    pub fn as_string(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
        }
    }

    /// Interprets this KVP value as a signed 64-bit integer (`GetResourceKvpInt`).
    pub fn as_int(&self) -> i64 {
        match self {
            Self::Int(i) => *i,
            Self::Float(f)
                if f.is_finite() && *f >= (i64::MIN as f64) && *f <= (i64::MAX as f64) =>
            {
                f.trunc() as i64
            }
            Self::Float(_) => 0,
            Self::String(s) => {
                let trimmed = s.trim();
                if let Ok(i) = trimmed.parse::<i64>() {
                    i
                } else if let Ok(f) = trimmed.parse::<f64>()
                    && f.is_finite()
                    && f >= (i64::MIN as f64)
                    && f <= (i64::MAX as f64)
                {
                    f.trunc() as i64
                } else {
                    0
                }
            }
        }
    }

    /// Interprets this KVP value as a finite 64-bit float (`GetResourceKvpFloat`).
    pub fn as_float(&self) -> f64 {
        match self {
            Self::Float(f) if f.is_finite() => *f,
            Self::Float(_) => 0.0,
            Self::Int(i) => *i as f64,
            Self::String(s) => s
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .unwrap_or(0.0),
        }
    }
}

/// Validates a KVP resource namespace identifier.
pub fn validate_kvp_resource(resource: &str) -> Result<String, ScriptError> {
    let trimmed = resource.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(ScriptError::InvalidPayload(
            "kvp resource name must be 1..=128 bytes".to_owned(),
        ));
    }
    if trimmed.as_bytes().contains(&0) {
        return Err(ScriptError::InvalidPayload(
            "kvp resource name must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates a KVP key (`1..=128` bytes, no NUL bytes).
pub fn validate_kvp_key(key: &str) -> Result<String, ScriptError> {
    if key.is_empty() || key.len() > MAX_KVP_KEY_LEN {
        return Err(ScriptError::InvalidPayload(format!(
            "kvp key must be 1..={MAX_KVP_KEY_LEN} bytes"
        )));
    }
    if key.as_bytes().contains(&0) {
        return Err(ScriptError::InvalidPayload(
            "kvp key must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(key.to_owned())
}

/// Validates a KVP prefix (`0..=128` bytes, no NUL bytes).
pub fn validate_kvp_prefix(prefix: &str) -> Result<String, ScriptError> {
    if prefix.len() > MAX_KVP_KEY_LEN {
        return Err(ScriptError::InvalidPayload(format!(
            "kvp prefix must be <= {MAX_KVP_KEY_LEN} bytes"
        )));
    }
    if prefix.as_bytes().contains(&0) {
        return Err(ScriptError::InvalidPayload(
            "kvp prefix must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(prefix.to_owned())
}

/// Validates a [`KvpValue`] (`<= 64 KiB` string, no NUL bytes, finite float).
pub fn validate_kvp_value(value: &KvpValue) -> Result<(), ScriptError> {
    match value {
        KvpValue::String(s) => {
            if s.len() > MAX_KVP_VAL_BYTES {
                return Err(ScriptError::PayloadTooLarge {
                    got: s.len(),
                    max: MAX_KVP_VAL_BYTES,
                });
            }
            if s.as_bytes().contains(&0) {
                return Err(ScriptError::InvalidPayload(
                    "kvp string value must not contain NUL bytes".to_owned(),
                ));
            }
            Ok(())
        }
        KvpValue::Int(_) => Ok(()),
        KvpValue::Float(f) => {
            if !f.is_finite() {
                return Err(ScriptError::InvalidPayload(
                    "kvp float value must be finite".to_owned(),
                ));
            }
            Ok(())
        }
    }
}

/// Host-supplied persistent per-resource KVP storage bridge (Server SQLite WAL or Client JSON).
pub trait KvpBridge: Send + Sync {
    /// Reads `(resource, key)`, returning `Ok(None)` if absent.
    fn get_kvp(&self, resource: &str, key: &str) -> Result<Option<KvpValue>, ScriptError>;

    /// Upserts `(resource, key, value)` with per-resource bounds enforcement.
    fn set_kvp(&self, resource: &str, key: &str, value: KvpValue) -> Result<(), ScriptError>;

    /// Deletes `(resource, key)`. Returns `true` if a row existed and was deleted.
    fn delete_kvp(&self, resource: &str, key: &str) -> Result<bool, ScriptError>;

    /// Lists all keys owned by `resource` matching `prefix` in deterministic sorted order.
    fn list_kvp_keys(&self, resource: &str, prefix: &str) -> Result<Vec<String>, ScriptError>;
}

/// Pure-Rust in-memory [`KvpBridge`] used by [`crate::InMemoryHostApi`] when no persistent
/// SQLite/JSON backend is attached (e.g., standalone tests and headless runtimes).
pub struct InMemoryKvpStore {
    max_keys_per_resource: usize,
    namespaces: Mutex<HashMap<String, BTreeMap<String, KvpValue>>>,
}

impl Default for InMemoryKvpStore {
    fn default() -> Self {
        Self::new(MAX_SERVER_KVP_KEYS_PER_RESOURCE)
    }
}

impl InMemoryKvpStore {
    pub fn new(max_keys_per_resource: usize) -> Self {
        Self {
            max_keys_per_resource,
            namespaces: Mutex::new(HashMap::new()),
        }
    }
}

impl KvpBridge for InMemoryKvpStore {
    fn get_kvp(&self, resource: &str, key: &str) -> Result<Option<KvpValue>, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let k = validate_kvp_key(key)?;
        let guard = self.namespaces.lock().expect("kvp lock");
        Ok(guard.get(&res).and_then(|ns| ns.get(&k)).cloned())
    }

    fn set_kvp(&self, resource: &str, key: &str, value: KvpValue) -> Result<(), ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let k = validate_kvp_key(key)?;
        validate_kvp_value(&value)?;
        let mut guard = self.namespaces.lock().expect("kvp lock");
        let ns = guard.entry(res).or_default();
        if !ns.contains_key(&k) && ns.len() >= self.max_keys_per_resource {
            return Err(ScriptError::SandboxViolation(format!(
                "kvp key capacity limit ({}) reached for resource '{resource}'",
                self.max_keys_per_resource
            )));
        }
        ns.insert(k, value);
        Ok(())
    }

    fn delete_kvp(&self, resource: &str, key: &str) -> Result<bool, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let k = validate_kvp_key(key)?;
        let mut guard = self.namespaces.lock().expect("kvp lock");
        let Some(ns) = guard.get_mut(&res) else {
            return Ok(false);
        };
        let removed = ns.remove(&k).is_some();
        if ns.is_empty() {
            guard.remove(&res);
        }
        Ok(removed)
    }

    fn list_kvp_keys(&self, resource: &str, prefix: &str) -> Result<Vec<String>, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let pref = validate_kvp_prefix(prefix)?;
        let guard = self.namespaces.lock().expect("kvp lock");
        let Some(ns) = guard.get(&res) else {
            return Ok(Vec::new());
        };
        Ok(ns
            .keys()
            .filter(|k| k.starts_with(pref.as_str()))
            .cloned()
            .collect())
    }
}

struct KvpFindIterator {
    resource: String,
    keys: Vec<String>,
    cursor: usize,
}

/// Per-resource KVP prefix-iterator handle table (`StartFindKvp` / `FindKvp` / `EndFindKvp`),
/// strictly capped at [`MAX_KVP_FIND_HANDLES_PER_RESOURCE`] (32) active handles per resource.
#[derive(Default)]
pub struct KvpFindHandleTable {
    next_handle: i64,
    handles: HashMap<i64, KvpFindIterator>,
}

impl KvpFindHandleTable {
    pub fn new() -> Self {
        Self {
            next_handle: 1,
            handles: HashMap::new(),
        }
    }

    /// Counts currently open handles owned by `resource`.
    pub fn active_count_for(&self, resource: &str) -> usize {
        self.handles
            .values()
            .filter(|it| it.resource == resource)
            .count()
    }

    /// Allocates a new find handle for `resource` over `keys` (capped at 32 per resource).
    pub fn start_find(&mut self, resource: &str, keys: Vec<String>) -> Result<i64, ScriptError> {
        let active = self.active_count_for(resource);
        if active >= MAX_KVP_FIND_HANDLES_PER_RESOURCE {
            return Err(ScriptError::SandboxViolation(format!(
                "kvp find handle limit ({MAX_KVP_FIND_HANDLES_PER_RESOURCE}) reached for resource '{resource}'"
            )));
        }
        if self.next_handle <= 0 {
            self.next_handle = 1;
        }
        let handle = self.next_handle;
        self.next_handle = self.next_handle.saturating_add(1);
        self.handles.insert(
            handle,
            KvpFindIterator {
                resource: resource.to_owned(),
                keys,
                cursor: 0,
            },
        );
        Ok(handle)
    }

    /// Advances `handle` if and only if owned by `resource`, returning the next matching key.
    pub fn next_key(&mut self, resource: &str, handle: i64) -> Option<String> {
        let it = self.handles.get_mut(&handle)?;
        if it.resource != resource {
            return None;
        }
        if it.cursor >= it.keys.len() {
            return None;
        }
        let key = it.keys[it.cursor].clone();
        it.cursor += 1;
        Some(key)
    }

    /// Closes `handle` if and only if owned by `resource`. Returns `true` if closed.
    pub fn end_find(&mut self, resource: &str, handle: i64) -> bool {
        let owned = self
            .handles
            .get(&handle)
            .is_some_and(|it| it.resource == resource);
        if owned {
            self.handles.remove(&handle);
            true
        } else {
            false
        }
    }

    /// Releases all open find handles owned by `resource` (invoked on resource unload/dispose).
    pub fn clear_resource(&mut self, resource: &str) -> usize {
        let before = self.handles.len();
        self.handles.retain(|_, it| it.resource != resource);
        before - self.handles.len()
    }
}

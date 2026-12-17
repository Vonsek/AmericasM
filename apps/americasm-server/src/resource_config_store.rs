//! Persistent, atomic, permission-checked visual resource configuration store (F16).
//!
//! Guarantees:
//! - Strict schema validation before any mutation occurs (all-or-nothing validation).
//! - Per-field admin role enforcement (`moderator` / `admin` / `superadmin`).
//! - Sensitive setting redaction across API views, logs, and change history.
//! - Live-change vs restart-required tracking (`pending_restart_keys`).
//! - Atomic SQLite transactions (`BEGIN IMMEDIATE`) + live-apply callback rollback on failure.
//! - Bounded change history (`MAX_HISTORY_PER_RESOURCE = 500`) and revision rollback support.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_resources::{
    ConfigAdminRole, ConfigApplyMode, ConfigValidationError, ConfigValue, REDACTED_VALUE,
    ResourceConfigSchema, config_schema::escape_json_str,
};
use rusqlite::{Connection, params};

/// Maximum retained change history entries per resource (bounded storage).
pub const MAX_HISTORY_PER_RESOURCE: usize = 500;

/// Maximum byte length of a change reason string.
pub const MAX_REASON_LEN: usize = 256;

/// Authenticated administrator performing a configuration change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigActor {
    pub username: String,
    pub role: ConfigAdminRole,
}

impl ConfigActor {
    pub fn new(username: impl Into<String>, role: ConfigAdminRole) -> Self {
        Self {
            username: username.into(),
            role,
        }
    }
}

/// Single redacted field change recorded in configuration history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigFieldDiff {
    pub key: String,
    pub old_display: String,
    pub new_display: String,
    pub sensitive: bool,
    pub apply_mode: ConfigApplyMode,
}

/// Immutable change history record for a resource configuration update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigChangeRecord {
    pub revision: u64,
    pub resource: String,
    pub changed_at_unix: u64,
    pub actor: String,
    pub actor_role: String,
    pub reason: String,
    pub diffs: Vec<ConfigFieldDiff>,
}

/// Result of an atomic configuration apply, reset, or revision rollback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigApplyOutcome {
    pub resource: String,
    pub revision: u64,
    pub changed_keys: Vec<String>,
    pub live_applied_keys: Vec<String>,
    pub restart_required_keys: Vec<String>,
    pub restart_required: bool,
}

impl ConfigApplyOutcome {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"ok":true,"resource":"{}","revision":{},"changed_keys":{},"live_applied_keys":{},"restart_required_keys":{},"restart_required":{}}}"#,
            escape_json_str(&self.resource),
            self.revision,
            encode_str_array(&self.changed_keys),
            encode_str_array(&self.live_applied_keys),
            encode_str_array(&self.restart_required_keys),
            self.restart_required,
        )
    }
}

/// Errors produced by [`ResourceConfigStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigStoreError {
    UnknownResource(String),
    PermissionDenied {
        field: String,
        required: ConfigAdminRole,
        actual: ConfigAdminRole,
    },
    ValidationFailed(Vec<ConfigValidationError>),
    ApplyFailedRolledBack(String),
    RevisionNotFound {
        resource: String,
        revision: u64,
    },
    Storage(String),
}

impl std::fmt::Display for ConfigStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownResource(r) => write!(f, "no config schema registered for resource '{r}'"),
            Self::PermissionDenied {
                field,
                required,
                actual,
            } => write!(
                f,
                "permission denied for field '{field}': requires {}, current role is {}",
                required.as_str(),
                actual.as_str()
            ),
            Self::ValidationFailed(errs) => {
                let parts: Vec<String> = errs.iter().map(ToString::to_string).collect();
                write!(f, "validation failed: {}", parts.join("; "))
            }
            Self::ApplyFailedRolledBack(reason) => {
                write!(f, "apply failed and rolled back cleanly: {reason}")
            }
            Self::RevisionNotFound { resource, revision } => {
                write!(f, "revision {revision} not found for resource '{resource}'")
            }
            Self::Storage(msg) => write!(f, "config store persistence error: {msg}"),
        }
    }
}

impl std::error::Error for ConfigStoreError {}

impl ConfigStoreError {
    pub fn to_json(&self) -> String {
        match self {
            Self::ValidationFailed(errs) => {
                let mut arr = String::from("[");
                for (i, e) in errs.iter().enumerate() {
                    if i > 0 {
                        arr.push(',');
                    }
                    arr.push_str(&format!(
                        r#"{{"field":"{}","message":"{}"}}"#,
                        escape_json_str(&e.field),
                        escape_json_str(&e.message)
                    ));
                }
                arr.push(']');
                format!(r#"{{"ok":false,"error":"validation failed","errors":{arr}}}"#)
            }
            Self::PermissionDenied {
                field,
                required,
                actual,
            } => format!(
                r#"{{"ok":false,"error":"{}","field":"{}","required_role":"{}","current_role":"{}"}}"#,
                escape_json_str(&self.to_string()),
                escape_json_str(field),
                required.as_str(),
                actual.as_str()
            ),
            _ => format!(
                r#"{{"ok":false,"error":"{}"}}"#,
                escape_json_str(&self.to_string())
            ),
        }
    }
}

struct ResourceState {
    schema: ResourceConfigSchema,
    values: BTreeMap<String, ConfigValue>,
    revision: u64,
    pending_restart_keys: BTreeSet<String>,
}

/// Persistent SQLite-backed store for resource visual configuration schemas, values, and history.
pub struct ResourceConfigStore {
    conn: Connection,
    resources: BTreeMap<String, ResourceState>,
}

impl ResourceConfigStore {
    /// Opens or creates a persistent SQLite config store at `db_path` (WAL mode).
    /// Passing `Path::new(":memory:")` safely opens an isolated in-memory store without touching disk.
    pub fn open(db_path: &Path) -> Result<Self, ConfigStoreError> {
        if crate::webhook_queue::is_in_memory_sqlite_path(db_path) {
            return Self::open_in_memory();
        }
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| ConfigStoreError::Storage(format!("create_dir_all failed: {e}")))?;
        }
        crate::config::precreate_private_db_file(db_path);
        let conn = Connection::open(db_path)
            .map_err(|e| ConfigStoreError::Storage(format!("sqlite open failed: {e}")))?;
        let mut store = Self {
            conn,
            resources: BTreeMap::new(),
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Creates an isolated in-memory SQLite config store (ideal for unit/integration tests).
    pub fn open_in_memory() -> Result<Self, ConfigStoreError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| ConfigStoreError::Storage(format!("sqlite in-memory open failed: {e}")))?;
        let mut store = Self {
            conn,
            resources: BTreeMap::new(),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&mut self) -> Result<(), ConfigStoreError> {
        self.conn
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE IF NOT EXISTS resource_config_values (
                     resource TEXT NOT NULL,
                     key TEXT NOT NULL,
                     value_type TEXT NOT NULL,
                     value_json TEXT NOT NULL,
                     updated_at_unix INTEGER NOT NULL,
                     updated_by TEXT NOT NULL,
                     PRIMARY KEY (resource, key)
                 );
                 CREATE TABLE IF NOT EXISTS resource_config_meta (
                     resource TEXT PRIMARY KEY,
                     revision INTEGER NOT NULL DEFAULT 0,
                     updated_at_unix INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE IF NOT EXISTS resource_config_history (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     resource TEXT NOT NULL,
                     revision INTEGER NOT NULL,
                     changed_at_unix INTEGER NOT NULL,
                     actor TEXT NOT NULL,
                     actor_role TEXT NOT NULL,
                     reason TEXT NOT NULL,
                     diffs_json TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_rc_history_res_rev
                     ON resource_config_history(resource, revision DESC);
                 CREATE TABLE IF NOT EXISTS resource_config_snapshots (
                     resource TEXT NOT NULL,
                     revision INTEGER NOT NULL,
                     key TEXT NOT NULL,
                     value_type TEXT NOT NULL,
                     value_json TEXT NOT NULL,
                     PRIMARY KEY (resource, revision, key)
                 );",
            )
            .map_err(|e| ConfigStoreError::Storage(format!("schema init failed: {e}")))
    }

    /// Registers a [`ResourceConfigSchema`] and hydrates any persisted overrides from SQLite.
    /// Invalid or obsolete persisted keys are safely ignored and fall back to schema defaults.
    pub fn register_schema(
        &mut self,
        schema: ResourceConfigSchema,
    ) -> Result<(), ConfigStoreError> {
        let resource = schema.resource.clone();
        let mut values = schema.default_values();

        // Hydrate persisted values for keys that still match the schema.
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT key, value_type, value_json FROM resource_config_values WHERE resource = ?1",
                )
                .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![&resource], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
            for row in rows {
                let (key, value_type, value_json) =
                    row.map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
                if let Some(field) = schema.field(&key)
                    && let Ok(parsed) = ConfigValue::from_json_typed(&value_type, &value_json)
                    && field.validate(&parsed).is_ok()
                {
                    values.insert(key, field.canonicalize(&parsed));
                }
            }
        }

        let revision: u64 = self
            .conn
            .query_row(
                "SELECT revision FROM resource_config_meta WHERE resource = ?1",
                params![&resource],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);

        self.resources.insert(
            resource,
            ResourceState {
                schema,
                values,
                revision,
                pending_restart_keys: BTreeSet::new(),
            },
        );
        Ok(())
    }

    /// Lists all registered resource names in deterministic sorted order.
    pub fn registered_resources(&self) -> Vec<String> {
        self.resources.keys().cloned().collect()
    }

    /// Returns the schema for `resource` if registered.
    pub fn schema(&self, resource: &str) -> Option<&ResourceConfigSchema> {
        self.resources.get(resource).map(|s| &s.schema)
    }

    /// Returns unredacted runtime configuration values for server-side script execution.
    /// NEVER expose this map directly to HTTP API responses!
    pub fn runtime_values(
        &self,
        resource: &str,
    ) -> Result<BTreeMap<String, ConfigValue>, ConfigStoreError> {
        self.resources
            .get(resource)
            .map(|s| s.values.clone())
            .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))
    }

    /// Returns current revision number for `resource`.
    pub fn revision(&self, resource: &str) -> Result<u64, ConfigStoreError> {
        self.resources
            .get(resource)
            .map(|s| s.revision)
            .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))
    }

    /// Returns keys that were changed and still require a resource restart to take effect.
    pub fn pending_restart_keys(&self, resource: &str) -> Result<Vec<String>, ConfigStoreError> {
        self.resources
            .get(resource)
            .map(|s| s.pending_restart_keys.iter().cloned().collect())
            .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))
    }

    /// Clears restart-required indicators after a resource is restarted.
    pub fn mark_resource_restarted(&mut self, resource: &str) -> bool {
        if let Some(state) = self.resources.get_mut(resource) {
            state.pending_restart_keys.clear();
            true
        } else {
            false
        }
    }

    /// Atomically validates, authorizes, persists, and live-applies a partial configuration patch.
    pub fn apply_patch(
        &mut self,
        resource: &str,
        actor: &ConfigActor,
        patch: &BTreeMap<String, ConfigValue>,
        reason: &str,
    ) -> Result<ConfigApplyOutcome, ConfigStoreError> {
        self.apply_patch_with_hook(resource, actor, patch, reason, |_, _| Ok(()))
    }

    /// Atomically validates, authorizes, persists, and executes `on_live_apply` with full rollback
    /// on any validation, permission, persistence, or runtime hook failure.
    pub fn apply_patch_with_hook<F>(
        &mut self,
        resource: &str,
        actor: &ConfigActor,
        patch: &BTreeMap<String, ConfigValue>,
        reason: &str,
        on_live_apply: F,
    ) -> Result<ConfigApplyOutcome, ConfigStoreError>
    where
        F: FnOnce(&str, &BTreeMap<String, ConfigValue>) -> Result<(), String>,
    {
        let (effective_patch, next_values, diffs, live_keys, restart_keys, next_revision) = {
            let state = self
                .resources
                .get(resource)
                .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))?;

            // 1. Check unknown keys & permissions BEFORE validation or mutation.
            let mut unknown_errs = Vec::new();
            for key in patch.keys() {
                match state.schema.field(key) {
                    None => unknown_errs.push(ConfigValidationError {
                        field: key.clone(),
                        message: format!("unknown config key '{key}' for resource '{resource}'"),
                    }),
                    Some(field) => {
                        if !actor.role.allows(field.required_role) {
                            return Err(ConfigStoreError::PermissionDenied {
                                field: field.key.clone(),
                                required: field.required_role,
                                actual: actor.role,
                            });
                        }
                    }
                }
            }
            if !unknown_errs.is_empty() {
                return Err(ConfigStoreError::ValidationFailed(unknown_errs));
            }

            // 2. Preserve existing secret when caller sends the `[REDACTED]` sentinel untouched.
            let mut effective_patch = BTreeMap::new();
            for (k, v) in patch {
                let field = state.schema.field(k).expect("checked above");
                if field.sensitive && v.is_redacted_sentinel() {
                    continue;
                }
                effective_patch.insert(k.clone(), v.clone());
            }

            // 3. Validate ALL entries atomically before mutating anything.
            if let Err(errs) = state.schema.validate_patch(&effective_patch) {
                return Err(ConfigStoreError::ValidationFailed(errs));
            }

            // 4. Build candidate next state and redacted change diffs.
            let mut next_values = state.values.clone();
            let mut diffs = Vec::new();
            let mut live_keys = Vec::new();
            let mut restart_keys = Vec::new();
            for (k, raw_val) in &effective_patch {
                let field = state.schema.field(k).expect("checked above");
                let canonical = field.canonicalize(raw_val);
                let old_val = state
                    .values
                    .get(k)
                    .cloned()
                    .unwrap_or_else(|| field.kind.default_value());
                if old_val != canonical {
                    diffs.push(ConfigFieldDiff {
                        key: k.clone(),
                        old_display: old_val.to_json(field.sensitive),
                        new_display: canonical.to_json(field.sensitive),
                        sensitive: field.sensitive,
                        apply_mode: field.apply_mode,
                    });
                    match field.apply_mode {
                        ConfigApplyMode::Live => live_keys.push(k.clone()),
                        ConfigApplyMode::RestartRequired => restart_keys.push(k.clone()),
                    }
                    next_values.insert(k.clone(), canonical);
                }
            }
            (
                effective_patch,
                next_values,
                diffs,
                live_keys,
                restart_keys,
                state.revision.saturating_add(1),
            )
        };

        if effective_patch.is_empty() || diffs.is_empty() {
            let rev = self.resources.get(resource).map_or(0, |s| s.revision);
            return Ok(ConfigApplyOutcome {
                resource: resource.to_owned(),
                revision: rev,
                changed_keys: Vec::new(),
                live_applied_keys: Vec::new(),
                restart_required_keys: Vec::new(),
                restart_required: false,
            });
        }

        self.commit_atomic_transition(
            resource,
            actor,
            next_values,
            diffs,
            live_keys,
            restart_keys,
            next_revision,
            reason,
            on_live_apply,
        )
    }

    /// Atomically resets all fields (or a specified subset of keys) of `resource` to schema defaults.
    pub fn reset_to_defaults_with_hook<F>(
        &mut self,
        resource: &str,
        actor: &ConfigActor,
        only_keys: Option<&[String]>,
        reason: &str,
        on_live_apply: F,
    ) -> Result<ConfigApplyOutcome, ConfigStoreError>
    where
        F: FnOnce(&str, &BTreeMap<String, ConfigValue>) -> Result<(), String>,
    {
        let defaults_patch = {
            let state = self
                .resources
                .get(resource)
                .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))?;
            let mut patch = BTreeMap::new();
            match only_keys {
                Some(keys) => {
                    for k in keys {
                        let Some(field) = state.schema.field(k) else {
                            return Err(ConfigStoreError::ValidationFailed(vec![
                                ConfigValidationError {
                                    field: k.clone(),
                                    message: format!("unknown config key '{k}'"),
                                },
                            ]));
                        };
                        if !actor.role.allows(field.required_role) {
                            return Err(ConfigStoreError::PermissionDenied {
                                field: field.key.clone(),
                                required: field.required_role,
                                actual: actor.role,
                            });
                        }
                        patch.insert(field.key.clone(), field.kind.default_value());
                    }
                }
                None => {
                    for field in &state.schema.fields {
                        if !actor.role.allows(field.required_role) {
                            return Err(ConfigStoreError::PermissionDenied {
                                field: field.key.clone(),
                                required: field.required_role,
                                actual: actor.role,
                            });
                        }
                        patch.insert(field.key.clone(), field.kind.default_value());
                    }
                }
            }
            patch
        };

        let clean_reason = if reason.trim().is_empty() {
            "Reset to schema defaults"
        } else {
            reason
        };
        self.apply_patch_with_hook(
            resource,
            actor,
            &defaults_patch,
            clean_reason,
            on_live_apply,
        )
    }

    /// Rolls back `resource` to a previously persisted revision snapshot (including sensitive fields
    /// stored internally, without ever exposing secrets in history or API outputs).
    pub fn rollback_to_revision_with_hook<F>(
        &mut self,
        resource: &str,
        actor: &ConfigActor,
        target_revision: u64,
        reason: &str,
        on_live_apply: F,
    ) -> Result<ConfigApplyOutcome, ConfigStoreError>
    where
        F: FnOnce(&str, &BTreeMap<String, ConfigValue>) -> Result<(), String>,
    {
        let snapshot_values = self.load_snapshot(resource, target_revision)?;
        let clean_reason = if reason.trim().is_empty() {
            format!("Rollback to revision {target_revision}")
        } else {
            reason.to_owned()
        };
        self.apply_patch_with_hook(
            resource,
            actor,
            &snapshot_values,
            &clean_reason,
            on_live_apply,
        )
    }

    fn load_snapshot(
        &self,
        resource: &str,
        target_revision: u64,
    ) -> Result<BTreeMap<String, ConfigValue>, ConfigStoreError> {
        let state = self
            .resources
            .get(resource)
            .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT key, value_type, value_json FROM resource_config_snapshots
                 WHERE resource = ?1 AND revision = ?2",
            )
            .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![resource, target_revision as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (key, value_type, value_json) =
                row.map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
            if let Some(field) = state.schema.field(&key)
                && let Ok(val) = ConfigValue::from_json_typed(&value_type, &value_json)
            {
                out.insert(key, field.canonicalize(&val));
            }
        }
        if out.is_empty() {
            return Err(ConfigStoreError::RevisionNotFound {
                resource: resource.to_owned(),
                revision: target_revision,
            });
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_atomic_transition<F>(
        &mut self,
        resource: &str,
        actor: &ConfigActor,
        next_values: BTreeMap<String, ConfigValue>,
        diffs: Vec<ConfigFieldDiff>,
        live_keys: Vec<String>,
        restart_keys: Vec<String>,
        next_revision: u64,
        reason: &str,
        on_live_apply: F,
    ) -> Result<ConfigApplyOutcome, ConfigStoreError>
    where
        F: FnOnce(&str, &BTreeMap<String, ConfigValue>) -> Result<(), String>,
    {
        let now_unix = now_unix_secs();
        let clean_reason = sanitize_reason(reason);
        let diffs_json = encode_diffs_json(&diffs);

        // Save initial baseline snapshot (revision 0) before the very first mutation if not yet stored.
        let prev_revision = self.resources.get(resource).map_or(0, |s| s.revision);
        let prev_values = self
            .resources
            .get(resource)
            .map(|s| s.values.clone())
            .unwrap_or_default();

        // Atomic SQLite transaction: persist values + snapshot + history, then run live-apply hook;
        // if EITHER persistence or live-apply fails, rollback transaction and keep previous memory state!
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| ConfigStoreError::Storage(format!("begin tx failed: {e}")))?;

        if prev_revision == 0 {
            for (k, v) in &prev_values {
                tx.execute(
                    "INSERT OR IGNORE INTO resource_config_snapshots
                     (resource, revision, key, value_type, value_json)
                     VALUES (?1, 0, ?2, ?3, ?4)",
                    params![resource, k, v.type_name(), v.to_json(false)],
                )
                .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
            }
        }

        for (k, v) in &next_values {
            tx.execute(
                "INSERT INTO resource_config_values
                 (resource, key, value_type, value_json, updated_at_unix, updated_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(resource, key) DO UPDATE SET
                     value_type = excluded.value_type,
                     value_json = excluded.value_json,
                     updated_at_unix = excluded.updated_at_unix,
                     updated_by = excluded.updated_by",
                params![
                    resource,
                    k,
                    v.type_name(),
                    v.to_json(false),
                    now_unix as i64,
                    &actor.username
                ],
            )
            .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;

            tx.execute(
                "INSERT OR REPLACE INTO resource_config_snapshots
                 (resource, revision, key, value_type, value_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    resource,
                    next_revision as i64,
                    k,
                    v.type_name(),
                    v.to_json(false)
                ],
            )
            .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
        }

        tx.execute(
            "INSERT INTO resource_config_meta (resource, revision, updated_at_unix)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(resource) DO UPDATE SET
                 revision = excluded.revision,
                 updated_at_unix = excluded.updated_at_unix",
            params![resource, next_revision as i64, now_unix as i64],
        )
        .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;

        tx.execute(
            "INSERT INTO resource_config_history
             (resource, revision, changed_at_unix, actor, actor_role, reason, diffs_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                resource,
                next_revision as i64,
                now_unix as i64,
                &actor.username,
                actor.role.as_str(),
                &clean_reason,
                &diffs_json
            ],
        )
        .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;

        // Prune oldest history rows beyond MAX_HISTORY_PER_RESOURCE and prune corresponding
        // old snapshots (retaining baseline revision 0 + every revision still in history).
        tx.execute(
            "DELETE FROM resource_config_history
             WHERE resource = ?1 AND id NOT IN (
                 SELECT id FROM resource_config_history
                 WHERE resource = ?1
                 ORDER BY id DESC
                 LIMIT ?2
             )",
            params![resource, MAX_HISTORY_PER_RESOURCE as i64],
        )
        .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;

        tx.execute(
            "DELETE FROM resource_config_snapshots
             WHERE resource = ?1
               AND revision != 0
               AND revision NOT IN (
                   SELECT revision FROM resource_config_history WHERE resource = ?1
               )",
            params![resource],
        )
        .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;

        // Invoke live runtime apply hook BEFORE committing so failure rolls back atomically!
        if !live_keys.is_empty()
            && let Err(hook_err) = on_live_apply(resource, &next_values)
        {
            let _ = tx.rollback();
            return Err(ConfigStoreError::ApplyFailedRolledBack(hook_err));
        }

        tx.commit()
            .map_err(|e| ConfigStoreError::Storage(format!("commit failed: {e}")))?;

        // Commit succeeded: update in-memory cache and pending restart keys.
        let changed_keys: Vec<String> = diffs.iter().map(|d| d.key.clone()).collect();
        if let Some(state) = self.resources.get_mut(resource) {
            state.values = next_values;
            state.revision = next_revision;
            for rk in &restart_keys {
                state.pending_restart_keys.insert(rk.clone());
            }
        }

        Ok(ConfigApplyOutcome {
            resource: resource.to_owned(),
            revision: next_revision,
            changed_keys,
            live_applied_keys: live_keys,
            restart_required: !restart_keys.is_empty(),
            restart_required_keys: restart_keys,
        })
    }

    /// Returns change history for `resource` (newest first, strictly redacted).
    pub fn list_history(
        &self,
        resource: &str,
        limit: usize,
    ) -> Result<Vec<ConfigChangeRecord>, ConfigStoreError> {
        if !self.resources.contains_key(resource) {
            return Err(ConfigStoreError::UnknownResource(resource.to_owned()));
        }
        let cap = limit.clamp(1, MAX_HISTORY_PER_RESOURCE) as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT revision, changed_at_unix, actor, actor_role, reason, diffs_json
                 FROM resource_config_history
                 WHERE resource = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
            )
            .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![resource, cap], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let (rev, ts, actor, actor_role, reason, diffs_json) =
                row.map_err(|e| ConfigStoreError::Storage(e.to_string()))?;
            out.push(ConfigChangeRecord {
                revision: u64::try_from(rev).unwrap_or(0),
                resource: resource.to_owned(),
                changed_at_unix: u64::try_from(ts).unwrap_or(0),
                actor,
                actor_role,
                reason,
                diffs: decode_diffs_json(&diffs_json),
            });
        }
        Ok(out)
    }

    /// Serializes a summary list of all configurable resources for the Web Panel selector.
    pub fn list_resources_json(&self) -> String {
        let mut out = String::from(r#"{"resources":["#);
        for (i, (name, state)) in self.resources.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"resource":"{}","schema_version":{},"description":"{}","field_count":{},"revision":{},"restart_required":{}}}"#,
                escape_json_str(name),
                state.schema.schema_version,
                escape_json_str(&state.schema.description),
                state.schema.fields.len(),
                state.revision,
                !state.pending_restart_keys.is_empty(),
            ));
        }
        out.push_str("]}");
        out
    }

    /// Serializes the full schema + current redacted values + pending restart status for `resource`.
    pub fn get_redacted_config_json(&self, resource: &str) -> Result<String, ConfigStoreError> {
        let state = self
            .resources
            .get(resource)
            .ok_or_else(|| ConfigStoreError::UnknownResource(resource.to_owned()))?;
        let mut values_json = String::from("{");
        let mut configured_sensitive = Vec::new();
        for (i, field) in state.schema.fields.iter().enumerate() {
            if i > 0 {
                values_json.push(',');
            }
            let val = state
                .values
                .get(&field.key)
                .cloned()
                .unwrap_or_else(|| field.kind.default_value());
            if field.sensitive {
                let has_val = !matches!(&val, ConfigValue::Text(s) if s.is_empty());
                if has_val {
                    configured_sensitive.push(field.key.clone());
                }
            }
            values_json.push_str(&format!(
                r#""{}":{}"#,
                escape_json_str(&field.key),
                val.to_json(field.sensitive)
            ));
        }
        values_json.push('}');

        let restart_keys: Vec<String> = state.pending_restart_keys.iter().cloned().collect();
        Ok(format!(
            r#"{{"resource":"{}","revision":{},"restart_required":{},"pending_restart_keys":{},"configured_sensitive_keys":{},"schema":{},"values":{}}}"#,
            escape_json_str(resource),
            state.revision,
            !restart_keys.is_empty(),
            encode_str_array(&restart_keys),
            encode_str_array(&configured_sensitive),
            state.schema.to_json(),
            values_json
        ))
    }

    /// Serializes change history for `resource` as JSON (all sensitive values redacted).
    pub fn history_json(&self, resource: &str, limit: usize) -> Result<String, ConfigStoreError> {
        let records = self.list_history(resource, limit)?;
        let mut out = format!(
            r#"{{"resource":"{}","history":["#,
            escape_json_str(resource)
        );
        for (i, rec) in records.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"revision":{},"changed_at_unix":{},"actor":"{}","actor_role":"{}","reason":"{}","diffs":{}}}"#,
                rec.revision,
                rec.changed_at_unix,
                escape_json_str(&rec.actor),
                escape_json_str(&rec.actor_role),
                escape_json_str(&rec.reason),
                encode_diffs_json(&rec.diffs),
            ));
        }
        out.push_str("]}");
        Ok(out)
    }
}

/// Parses a JSON object mapping config keys to typed [`ConfigValue`]s using `schema` field types.
///
/// Supports flat JSON objects `{"key": value, ...}` (e.g. extracted from `{"values": {...}}`).
pub fn parse_config_patch_json(
    schema: &ResourceConfigSchema,
    values_object_json: &str,
) -> Result<BTreeMap<String, ConfigValue>, Vec<ConfigValidationError>> {
    let trimmed = values_object_json.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err(vec![ConfigValidationError {
            field: "_root".to_owned(),
            message: "values payload must be a JSON object".to_owned(),
        }]);
    }
    let pairs = split_top_level_json_object(&trimmed[1..trimmed.len() - 1]).map_err(|msg| {
        vec![ConfigValidationError {
            field: "_root".to_owned(),
            message: msg,
        }]
    })?;

    let mut patch = BTreeMap::new();
    let mut errors = Vec::new();
    for (key, raw_val) in pairs {
        match schema.field(&key) {
            None => errors.push(ConfigValidationError {
                field: key.clone(),
                message: format!("unknown config key '{key}'"),
            }),
            Some(field) => match ConfigValue::from_json_typed(field.kind.type_name(), &raw_val) {
                Ok(v) => {
                    patch.insert(key, v);
                }
                Err(e) => {
                    // Allow `"[REDACTED]"` sentinel on sensitive fields of any type.
                    if field.sensitive && raw_val.trim() == format!(r#""{REDACTED_VALUE}""#) {
                        patch.insert(key, ConfigValue::Text(REDACTED_VALUE.to_owned()));
                    } else {
                        errors.push(ConfigValidationError {
                            field: key,
                            message: e,
                        });
                    }
                }
            },
        }
    }
    if errors.is_empty() {
        Ok(patch)
    } else {
        Err(errors)
    }
}

fn split_top_level_json_object(inner: &str) -> Result<Vec<(String, String)>, String> {
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] != b'"' {
            return Err("expected quoted key in JSON object".to_owned());
        }
        let (key, next_i) = parse_json_str_at(inner, i)?;
        i = next_i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            return Err(format!("expected ':' after key '{key}'"));
        }
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        let val_start = i;
        let val_end = scan_json_value_end(inner, i)?;
        let val_raw = inner[val_start..val_end].trim().to_owned();
        out.push((key, val_raw));
        i = val_end;
    }
    Ok(out)
}

fn parse_json_str_at(s: &str, start: usize) -> Result<(String, usize), String> {
    let mut chars = s[start..].char_indices();
    let Some((_, '"')) = chars.next() else {
        return Err("expected opening quote".to_owned());
    };
    let mut out = String::new();
    let mut escaped = false;
    for (rel, ch) in chars {
        if escaped {
            match ch {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Ok((out, start + rel + 1));
        } else {
            out.push(ch);
        }
    }
    Err("unterminated JSON string".to_owned())
}

fn scan_json_value_end(s: &str, start: usize) -> Result<usize, String> {
    let bytes = s.as_bytes();
    if start >= bytes.len() {
        return Err("missing JSON value".to_owned());
    }
    match bytes[start] {
        b'"' => {
            let (_, end) = parse_json_str_at(s, start)?;
            Ok(end)
        }
        b'[' | b'{' => {
            let mut depth = 0usize;
            let mut in_quotes = false;
            let mut escaped = false;
            for (rel, ch) in s[start..].char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' && in_quotes {
                    escaped = true;
                    continue;
                }
                if ch == '"' {
                    in_quotes = !in_quotes;
                    continue;
                }
                if !in_quotes {
                    if ch == '[' || ch == '{' {
                        depth += 1;
                    } else if ch == ']' || ch == '}' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Ok(start + rel + 1);
                        }
                    }
                }
            }
            Err("unterminated JSON array or object".to_owned())
        }
        _ => {
            let mut i = start;
            while i < bytes.len()
                && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                i += 1;
            }
            Ok(i)
        }
    }
}

fn encode_str_array(items: &[String]) -> String {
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

fn encode_diffs_json(diffs: &[ConfigFieldDiff]) -> String {
    let mut out = String::from("[");
    for (i, d) in diffs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let old_d = if d.sensitive {
            REDACTED_VALUE
        } else {
            &d.old_display
        };
        let new_d = if d.sensitive {
            REDACTED_VALUE
        } else {
            &d.new_display
        };
        out.push_str(&format!(
            r#"{{"key":"{}","old":"{}","new":"{}","sensitive":{},"apply_mode":"{}"}}"#,
            escape_json_str(&d.key),
            escape_json_str(old_d),
            escape_json_str(new_d),
            d.sensitive,
            d.apply_mode.as_str(),
        ));
    }
    out.push(']');
    out
}

fn decode_diffs_json(raw: &str) -> Vec<ConfigFieldDiff> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Vec::new();
    }
    let mut out = Vec::new();
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut obj_start: Option<usize> = None;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes {
            if ch == '{' {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            } else if ch == '}' {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(st) = obj_start.take()
                    && let Ok(pairs) = split_top_level_json_object(&inner[st + 1..idx])
                {
                    let mut map = BTreeMap::new();
                    for (k, v) in pairs {
                        map.insert(k, v);
                    }
                    let unquote = |s: Option<&String>| -> String {
                        let Some(raw_v) = s else {
                            return String::new();
                        };
                        parse_json_str_at(raw_v, 0)
                            .map(|(v, _)| v)
                            .unwrap_or_else(|_| raw_v.clone())
                    };
                    let sensitive = map.get("sensitive").is_some_and(|v| v == "true");
                    let apply_mode = ConfigApplyMode::parse(&unquote(map.get("apply_mode")))
                        .unwrap_or(ConfigApplyMode::Live);
                    out.push(ConfigFieldDiff {
                        key: unquote(map.get("key")),
                        old_display: if sensitive {
                            REDACTED_VALUE.to_owned()
                        } else {
                            unquote(map.get("old"))
                        },
                        new_display: if sensitive {
                            REDACTED_VALUE.to_owned()
                        } else {
                            unquote(map.get("new"))
                        },
                        sensitive,
                        apply_mode,
                    });
                }
            }
        }
    }
    out
}

fn sanitize_reason(reason: &str) -> String {
    let cleaned: String = reason
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_REASON_LEN)
        .collect();
    if cleaned.is_empty() {
        "Configuration updated".to_owned()
    } else {
        cleaned
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

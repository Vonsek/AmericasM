//! F08: Optional Interactive Versioned Server Rules & Strict Pre-Spawn Acceptance Gate.
//!
//! Replaces purely informational `[loading_screen]` rules with an optional, versioned,
//! server-authoritative rules agreement flow:
//! - Configurable & versioned rules (`ServerRulesConfig`, `RulesVersion`, full history).
//! - Explicit client acceptance bound to both `version` and canonical BLAKE3 `content_hash`.
//! - Persistent acceptance keyed strictly by authenticated Ed25519 `PlayerIdentityId` (`cta:...`).
//! - Structured diffs (`RulesDiff`: added, removed, modified field-by-field, reordered)
//!   computed between any player's previously accepted version and the active version.
//! - Material vs editorial change semantics: material changes bump `material_version` and
//!   require renewed acceptance (and invalidate in-flight mid-read prompts); genuine
//!   editorial-only tweaks preserve existing acceptances.
//! - Clean decline & disconnect flow without leaking spawn state.
//! - Strict server-side pre-spawn gate (`can_player_spawn` / `assert_gameplay_allowed`) blocking
//!   spawning, movement, combat, chat, world interaction, and script events until accepted.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::time::Duration;

use americasm_proto::{PlayerId, PlayerIdentityId};
use rusqlite::{Connection, OptionalExtension, params};

/// Server -> Client reliable NetEvent carrying the interactive rules prompt & diff JSON.
pub const EVENT_RULES_PROMPT: &str = "americasm:rules:prompt";

/// Client -> Server reliable NetEvent carrying `{version, content_hash}` explicit acceptance.
pub const EVENT_RULES_ACCEPT: &str = "americasm:rules:accept";

/// Client -> Server reliable NetEvent signaling explicit rule decline (clean disconnect).
pub const EVENT_RULES_DECLINE: &str = "americasm:rules:decline";

/// Server -> Client reliable NetEvent carrying acceptance confirmation or stale-version refresh.
pub const EVENT_RULES_STATE: &str = "americasm:rules:state";

/// Client -> Server reliable NetEvent sent by `americasm-loadingscreen` on startup to pull any
/// pending rules prompt (prevents prompt loss when `Welcome` arrived before client resources loaded).
pub const EVENT_RULES_FETCH: &str = "americasm:rules:fetch";

/// Default clean disconnect reason when a player declines server rules.
pub const RULES_DISCONNECT_REASON_DECLINED: &str = "You declined the server rules.";

/// Clean disconnect reason when a player exceeds the optional rules acceptance timeout.
pub const RULES_DISCONNECT_REASON_TIMEOUT: &str = "Server rules acceptance timed out.";

/// Maximum number of rules permitted in a single server rules document.
pub const MAX_RULES_COUNT: usize = 32;

/// Maximum characters in a normalized rule slug ID.
pub const MAX_RULE_ID_LEN: usize = 48;

/// Maximum characters in a rule title.
pub const MAX_RULE_TITLE_LEN: usize = 96;

/// Maximum characters in a rule body.
pub const MAX_RULE_BODY_LEN: usize = 512;

/// Maximum characters in a rule category label.
pub const MAX_RULE_CATEGORY_LEN: usize = 32;

/// Maximum characters in a rules document title.
pub const MAX_RULES_DOC_TITLE_LEN: usize = 96;

/// Maximum characters in a rules version changelog summary.
pub const MAX_RULES_SUMMARY_LEN: usize = 256;

/// Maximum characters in the custom decline disconnect message.
pub const MAX_DECLINE_MSG_LEN: usize = 160;

/// Maximum historical versions retained in memory / returned by history endpoints.
pub const MAX_RULES_HISTORY_VERSIONS: usize = 64;

/// SQLite DDL for persisting versioned server rules and Ed25519 identity acceptances.
///
/// Designed for direct inclusion in `db.rs` schema migration v12 as well as standalone use
/// via [`RulesSqliteStore`].
pub const RULES_SQLITE_SCHEMA_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS server_rules_config (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    enabled INTEGER NOT NULL DEFAULT 0,
    require_acceptance INTEGER NOT NULL DEFAULT 0,
    require_scroll_to_bottom INTEGER NOT NULL DEFAULT 1,
    accept_timeout_secs INTEGER NOT NULL DEFAULT 0,
    decline_kick_message TEXT NOT NULL DEFAULT 'You declined the server rules.',
    active_version INTEGER NOT NULL DEFAULT 0,
    material_version INTEGER NOT NULL DEFAULT 0,
    updated_at_unix INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS server_rules_versions (
    version INTEGER PRIMARY KEY,
    material_version INTEGER NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    rules_json TEXT NOT NULL,
    published_at_unix INTEGER NOT NULL,
    published_by TEXT NOT NULL,
    is_material INTEGER NOT NULL,
    content_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS server_rules_acceptances (
    identity_id TEXT PRIMARY KEY,
    accepted_version INTEGER NOT NULL,
    accepted_hash TEXT NOT NULL,
    accepted_at_unix INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_server_rules_acceptances_version
    ON server_rules_acceptances (accepted_version);
"#;

/// Errors returned by server rules validation, versioning, or persistence operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RulesError {
    InvalidInput(String),
    EmptyRules,
    TooManyRules { count: usize, max: usize },
    DuplicateRuleId(String),
    VersionNotFound(u64),
    InvalidIdentity(String),
    StorageError(String),
}

impl fmt::Display for RulesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid rules input: {msg}"),
            Self::EmptyRules => write!(f, "at least one rule is required"),
            Self::TooManyRules { count, max } => {
                write!(f, "too many rules ({count}); maximum is {max}")
            }
            Self::DuplicateRuleId(id) => write!(f, "duplicate rule id '{id}'"),
            Self::VersionNotFound(v) => write!(f, "rules version v{v} not found"),
            Self::InvalidIdentity(id) => {
                write!(
                    f,
                    "invalid Ed25519 player identity '{id}' (expected cta:<32-hex>)"
                )
            }
            Self::StorageError(msg) => write!(f, "rules storage error: {msg}"),
        }
    }
}

impl std::error::Error for RulesError {}

/// One structured rule item inside a versioned server rules document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleItem {
    pub id: String,
    pub title: String,
    pub body: String,
    pub category: String,
    pub required: bool,
}

impl RuleItem {
    pub fn new(id: impl Into<String>, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: body.into(),
            category: "general".to_owned(),
            required: true,
        }
    }

    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = category.into();
        self
    }

    pub fn with_required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// Validates and normalizes the rule item, stripping control characters and bounding lengths.
    pub fn sanitized(&self) -> Result<Self, RulesError> {
        let id = sanitize_slug(&self.id, MAX_RULE_ID_LEN);
        if id.is_empty() {
            return Err(RulesError::InvalidInput(
                "rule id must contain at least one alphanumeric character".to_owned(),
            ));
        }
        let title = sanitize_single_line(&self.title, MAX_RULE_TITLE_LEN);
        if title.is_empty() {
            return Err(RulesError::InvalidInput(format!(
                "rule '{id}' title must not be empty"
            )));
        }
        let body = sanitize_multiline(&self.body, MAX_RULE_BODY_LEN);
        if body.is_empty() {
            return Err(RulesError::InvalidInput(format!(
                "rule '{id}' body must not be empty"
            )));
        }
        let category_raw = sanitize_slug(&self.category, MAX_RULE_CATEGORY_LEN);
        let category = if category_raw.is_empty() {
            "general".to_owned()
        } else {
            category_raw
        };
        Ok(Self {
            id,
            title,
            body,
            category,
            required: self.required,
        })
    }

    pub fn to_json(&self) -> String {
        format!(
            r#"{{"id":"{}","title":"{}","body":"{}","category":"{}","required":{}}}"#,
            escape_json_str(&self.id),
            escape_json_str(&self.title),
            escape_json_str(&self.body),
            escape_json_str(&self.category),
            self.required
        )
    }

    fn from_json_obj(obj: &str) -> Result<Self, RulesError> {
        let id = parse_json_str(obj, "id").unwrap_or_default();
        let title = parse_json_str(obj, "title").unwrap_or_default();
        let body = parse_json_str(obj, "body").unwrap_or_default();
        let category = parse_json_str(obj, "category").unwrap_or_else(|| "general".to_owned());
        let required = parse_json_bool(obj, "required").unwrap_or(true);
        Self {
            id,
            title,
            body,
            category,
            required,
        }
        .sanitized()
    }
}

/// Policy configuration for interactive server rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerRulesConfig {
    pub enabled: bool,
    pub require_acceptance: bool,
    pub require_scroll_to_bottom: bool,
    pub accept_timeout_secs: u64,
    pub decline_kick_message: String,
}

impl Default for ServerRulesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            require_acceptance: false,
            require_scroll_to_bottom: true,
            accept_timeout_secs: 0,
            decline_kick_message: RULES_DISCONNECT_REASON_DECLINED.to_owned(),
        }
    }
}

impl ServerRulesConfig {
    pub fn sanitized(&self) -> Self {
        let msg = sanitize_single_line(&self.decline_kick_message, MAX_DECLINE_MSG_LEN);
        Self {
            enabled: self.enabled,
            require_acceptance: self.require_acceptance,
            require_scroll_to_bottom: self.require_scroll_to_bottom,
            accept_timeout_secs: self.accept_timeout_secs.min(3600),
            decline_kick_message: if msg.is_empty() {
                RULES_DISCONNECT_REASON_DECLINED.to_owned()
            } else {
                msg
            },
        }
    }

    pub fn is_gate_enforced(&self) -> bool {
        self.enabled && self.require_acceptance
    }

    pub fn to_json(&self) -> String {
        format!(
            r#"{{"enabled":{},"require_acceptance":{},"require_scroll_to_bottom":{},"accept_timeout_secs":{},"decline_kick_message":"{}"}}"#,
            self.enabled,
            self.require_acceptance,
            self.require_scroll_to_bottom,
            self.accept_timeout_secs,
            escape_json_str(&self.decline_kick_message),
        )
    }
}

/// Partial update patch for [`ServerRulesConfig`] (`POST /v1/rules/config`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigPatch {
    pub enabled: Option<bool>,
    pub require_acceptance: Option<bool>,
    pub require_scroll_to_bottom: Option<bool>,
    pub accept_timeout_secs: Option<u64>,
    pub decline_kick_message: Option<String>,
}

impl ConfigPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn from_json(json: &str) -> Result<Self, RulesError> {
        let patch = Self {
            enabled: parse_json_bool(json, "enabled"),
            require_acceptance: parse_json_bool(json, "require_acceptance"),
            require_scroll_to_bottom: parse_json_bool(json, "require_scroll_to_bottom"),
            accept_timeout_secs: parse_json_u64(json, "accept_timeout_secs"),
            decline_kick_message: parse_json_str(json, "decline_kick_message"),
        };
        if patch.is_empty() {
            return Err(RulesError::InvalidInput(
                "at least one rules configuration field must be provided".to_owned(),
            ));
        }
        Ok(patch)
    }
}

/// Immutable snapshot of one published server rules version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesVersion {
    pub version: u64,
    pub material_version: u64,
    pub title: String,
    pub summary: String,
    pub rules: Vec<RuleItem>,
    pub published_at_unix: u64,
    pub published_by: String,
    pub is_material: bool,
    pub content_hash: String,
}

impl RulesVersion {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"version":{},"material_version":{},"title":"{}","summary":"{}","rules":[{}],"published_at_unix":{},"published_by":"{}","is_material":{},"content_hash":"{}"}}"#,
            self.version,
            self.material_version,
            escape_json_str(&self.title),
            escape_json_str(&self.summary),
            encode_rules_array(&self.rules),
            self.published_at_unix,
            escape_json_str(&self.published_by),
            self.is_material,
            escape_json_str(&self.content_hash),
        )
    }
}

/// Field-by-field modification record for a single rule between two versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleModification {
    pub id: String,
    pub old_title: String,
    pub new_title: String,
    pub old_body: String,
    pub new_body: String,
    pub old_category: String,
    pub new_category: String,
    pub old_required: bool,
    pub new_required: bool,
    pub changed_fields: Vec<String>,
}

impl RuleModification {
    pub fn to_json(&self) -> String {
        let fields: Vec<String> = self
            .changed_fields
            .iter()
            .map(|s| format!(r#""{}""#, escape_json_str(s)))
            .collect();
        format!(
            r#"{{"id":"{}","old_title":"{}","new_title":"{}","old_body":"{}","new_body":"{}","old_category":"{}","new_category":"{}","old_required":{},"new_required":{},"changed_fields":[{}]}}"#,
            escape_json_str(&self.id),
            escape_json_str(&self.old_title),
            escape_json_str(&self.new_title),
            escape_json_str(&self.old_body),
            escape_json_str(&self.new_body),
            escape_json_str(&self.old_category),
            escape_json_str(&self.new_category),
            self.old_required,
            self.new_required,
            fields.join(","),
        )
    }
}

/// Records when an existing rule moved positions between two versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleReorder {
    pub id: String,
    pub old_index: usize,
    pub new_index: usize,
}

impl RuleReorder {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"id":"{}","old_index":{},"new_index":{}}}"#,
            escape_json_str(&self.id),
            self.old_index,
            self.new_index,
        )
    }
}

/// Structured diff between two rules versions (`from_version` -> `to_version`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesDiff {
    pub from_version: u64,
    pub to_version: u64,
    pub has_material_changes: bool,
    pub added: Vec<RuleItem>,
    pub removed: Vec<RuleItem>,
    pub modified: Vec<RuleModification>,
    pub reordered: Vec<RuleReorder>,
    pub unchanged_count: usize,
}

impl RulesDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.modified.is_empty()
            && self.reordered.is_empty()
    }

    pub fn to_json(&self) -> String {
        let modified_json: Vec<String> = self
            .modified
            .iter()
            .map(RuleModification::to_json)
            .collect();
        let reordered_json: Vec<String> = self.reordered.iter().map(RuleReorder::to_json).collect();
        format!(
            r#"{{"from_version":{},"to_version":{},"has_material_changes":{},"added":[{}],"removed":[{}],"modified":[{}],"reordered":[{}],"unchanged_count":{}}}"#,
            self.from_version,
            self.to_version,
            self.has_material_changes,
            encode_rules_array(&self.added),
            encode_rules_array(&self.removed),
            modified_json.join(","),
            reordered_json.join(","),
            self.unchanged_count,
        )
    }
}

/// Computes a deterministic structured diff between `old_rules` (`from_version`) and `new_rules` (`to_version`).
///
/// Material changes are defined as any rule addition, rule removal, or change to a rule's
/// `title`, `body`, `category`, or `required` flag. Pure reordering of identical rules is
/// tracked in `reordered` without automatically flagging a material change.
pub fn compute_rules_diff(
    from_version: u64,
    old_rules: &[RuleItem],
    to_version: u64,
    new_rules: &[RuleItem],
) -> RulesDiff {
    let old_map: HashMap<&str, (usize, &RuleItem)> = old_rules
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.as_str(), (i, r)))
        .collect();
    let new_map: HashMap<&str, (usize, &RuleItem)> = new_rules
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.as_str(), (i, r)))
        .collect();

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();
    let mut reordered = Vec::new();
    let mut unchanged_count = 0usize;

    for old_rule in old_rules {
        if !new_map.contains_key(old_rule.id.as_str()) {
            removed.push(old_rule.clone());
        }
    }

    for (new_idx, new_rule) in new_rules.iter().enumerate() {
        match old_map.get(new_rule.id.as_str()) {
            None => added.push(new_rule.clone()),
            Some(&(old_idx, old_rule)) => {
                let mut changed_fields = Vec::new();
                if normalize_material_text(&old_rule.title)
                    != normalize_material_text(&new_rule.title)
                {
                    changed_fields.push("title".to_owned());
                }
                if normalize_material_text(&old_rule.body)
                    != normalize_material_text(&new_rule.body)
                {
                    changed_fields.push("body".to_owned());
                }
                if old_rule.category != new_rule.category {
                    changed_fields.push("category".to_owned());
                }
                if old_rule.required != new_rule.required {
                    changed_fields.push("required".to_owned());
                }

                if !changed_fields.is_empty() {
                    modified.push(RuleModification {
                        id: new_rule.id.clone(),
                        old_title: old_rule.title.clone(),
                        new_title: new_rule.title.clone(),
                        old_body: old_rule.body.clone(),
                        new_body: new_rule.body.clone(),
                        old_category: old_rule.category.clone(),
                        new_category: new_rule.category.clone(),
                        old_required: old_rule.required,
                        new_required: new_rule.required,
                        changed_fields,
                    });
                } else {
                    unchanged_count += 1;
                }

                if old_idx != new_idx {
                    reordered.push(RuleReorder {
                        id: new_rule.id.clone(),
                        old_index: old_idx,
                        new_index: new_idx,
                    });
                }
            }
        }
    }

    let has_material_changes = !added.is_empty() || !removed.is_empty() || !modified.is_empty();
    RulesDiff {
        from_version,
        to_version,
        has_material_changes,
        added,
        removed,
        modified,
        reordered,
        unchanged_count,
    }
}

/// Persisted acceptance record bound to an authenticated Ed25519 player identity (`cta:...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleAcceptanceRecord {
    pub identity_id: PlayerIdentityId,
    pub accepted_version: u64,
    pub accepted_hash: String,
    pub accepted_at_unix: u64,
}

impl RuleAcceptanceRecord {
    pub fn to_json(&self, current_material_version: u64) -> String {
        let is_current =
            current_material_version > 0 && self.accepted_version >= current_material_version;
        format!(
            r#"{{"identity_id":"{}","accepted_version":{},"accepted_hash":"{}","accepted_at_unix":{},"is_current":{}}}"#,
            escape_json_str(self.identity_id.as_str()),
            self.accepted_version,
            escape_json_str(&self.accepted_hash),
            self.accepted_at_unix,
            is_current,
        )
    }
}

/// Request payload for publishing a new rules version (`POST /v1/rules/publish`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishRulesRequest {
    pub title: String,
    pub summary: String,
    pub rules: Vec<RuleItem>,
    /// When `true`, skips bumping `material_version` ONLY IF no rules were added, removed, or materially modified.
    pub editorial_only: bool,
    /// When `true`, forces `material_version = new_version` even for metadata-only changes.
    pub force_reaccept: bool,
}

impl PublishRulesRequest {
    pub fn from_json(json: &str) -> Result<Self, RulesError> {
        let title = parse_json_str(json, "title").unwrap_or_else(|| "Server Rules".to_owned());
        let summary = parse_json_str(json, "summary").unwrap_or_default();
        let editorial_only = parse_json_bool(json, "editorial_only").unwrap_or(false);
        let force_reaccept = parse_json_bool(json, "force_reaccept").unwrap_or(false);
        let rules = parse_rules_array_field(json, "rules")?;
        Ok(Self {
            title,
            summary,
            rules,
            editorial_only,
            force_reaccept,
        })
    }
}

/// Client -> Server acceptance payload sent via [`EVENT_RULES_ACCEPT`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptRulesPayload {
    pub version: u64,
    pub content_hash: String,
}

impl AcceptRulesPayload {
    pub fn from_json(json: &str) -> Result<Self, RulesError> {
        let version = parse_json_u64(json, "version").ok_or_else(|| {
            RulesError::InvalidInput("missing numeric 'version' in rules acceptance".to_owned())
        })?;
        let content_hash = parse_json_str(json, "content_hash").ok_or_else(|| {
            RulesError::InvalidInput("missing 'content_hash' in rules acceptance".to_owned())
        })?;
        if content_hash.trim().is_empty() || content_hash.len() > 128 {
            return Err(RulesError::InvalidInput(
                "invalid 'content_hash' length".to_owned(),
            ));
        }
        Ok(Self {
            version,
            content_hash: content_hash.trim().to_ascii_lowercase(),
        })
    }
}

/// Server -> Client prompt payload sent via [`EVENT_RULES_PROMPT`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesPromptPayload {
    pub server_name: String,
    pub version: u64,
    pub material_version: u64,
    pub content_hash: String,
    pub title: String,
    pub summary: String,
    pub require_acceptance: bool,
    pub require_scroll_to_bottom: bool,
    pub previously_accepted_version: Option<u64>,
    pub rules: Vec<RuleItem>,
    pub diff: Option<RulesDiff>,
    pub stale_notice: Option<String>,
}

impl RulesPromptPayload {
    pub fn to_json(&self) -> String {
        let prev_json = match self.previously_accepted_version {
            Some(v) => v.to_string(),
            None => "null".to_owned(),
        };
        let diff_json = match &self.diff {
            Some(d) => d.to_json(),
            None => "null".to_owned(),
        };
        let stale_json = match &self.stale_notice {
            Some(msg) => format!(r#""{}""#, escape_json_str(msg)),
            None => "null".to_owned(),
        };
        format!(
            r#"{{"server_name":"{}","version":{},"material_version":{},"content_hash":"{}","title":"{}","summary":"{}","require_acceptance":{},"require_scroll_to_bottom":{},"previously_accepted_version":{},"rules":[{}],"diff":{},"stale_notice":{}}}"#,
            escape_json_str(&self.server_name),
            self.version,
            self.material_version,
            escape_json_str(&self.content_hash),
            escape_json_str(&self.title),
            escape_json_str(&self.summary),
            self.require_acceptance,
            self.require_scroll_to_bottom,
            prev_json,
            encode_rules_array(&self.rules),
            diff_json,
            stale_json,
        )
    }
}

/// Reason why a joining player bypassed the interactive rules prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Disabled,
    AcceptanceNotRequired,
    AlreadyAcceptedCurrent { version: u64 },
}

/// Outcome of evaluating the rules gate when a player completes Ed25519 authentication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinGateOutcome {
    AllowSpawnImmediately { skipped_reason: SkipReason },
    RequireAcceptance(Box<RulesPromptPayload>),
}

/// Gameplay actions guarded by the server-side pre-spawn rules gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameplayAction {
    Spawn,
    MovementUpdate,
    WorldInteract,
    WeaponFire,
    ChatMessage,
    VehicleAction,
    VoiceFrame,
    RpcCall,
    ScriptNetEvent,
    StateBagWrite,
}

/// Error returned when a gated player attempts a gameplay action before accepting rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateViolation {
    PendingAcceptance { required_version: u64 },
    Declined,
    UnknownSession,
}

/// Result of handling a client's explicit acceptance submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcceptanceOutcome {
    AcceptedAndUnlocked {
        player_id: PlayerId,
        identity_id: PlayerIdentityId,
        version: u64,
        content_hash: String,
    },
    /// The player accepted an outdated version (e.g. an admin published a new version mid-read)
    /// or supplied a mismatched content hash. Spawn remains strictly locked!
    StaleVersion {
        expected_version: u64,
        expected_hash: String,
        refreshed_prompt: Box<RulesPromptPayload>,
    },
    NotGated {
        version: u64,
    },
    UnknownSession,
}

/// Result of handling a client's explicit rule decline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclineOutcome {
    Disconnect {
        player_id: PlayerId,
        identity_id: PlayerIdentityId,
        reason: String,
    },
    UnknownSession,
}

/// Result of publishing a new server rules version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishResult {
    pub version: RulesVersion,
    pub diff: Option<RulesDiff>,
    /// Connected players who were mid-read (`PendingAcceptance`) and MUST receive refreshed prompts.
    pub invalidated_pending_players: Vec<(PlayerId, RulesPromptPayload)>,
    /// Connected players who had accepted an earlier version that is now below `material_version`.
    pub outdated_online_players: Vec<PlayerId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SessionGateStatus {
    Exempt,
    Accepted {
        version: u64,
        accepted_at_unix: u64,
    },
    PendingAcceptance {
        prompt_version: u64,
        prompt_hash: String,
        previously_accepted_version: Option<u64>,
        prompted_at_unix: u64,
    },
    Declined {
        reason: String,
    },
}

#[derive(Clone, Debug)]
struct ActiveSessionGate {
    identity_id: PlayerIdentityId,
    status: SessionGateStatus,
}

/// Crash-safe SQLite WAL persistence backend for [`ServerRulesManager`].
pub struct RulesSqliteStore {
    conn: Connection,
}

impl RulesSqliteStore {
    /// Opens an in-memory SQLite store (useful for fast deterministic tests).
    pub fn open_in_memory() -> Result<Self, RulesError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| RulesError::StorageError(format!("open in-memory sqlite: {e}")))?;
        Self::init(conn)
    }

    /// Opens or creates a file-backed SQLite WAL store at `path`.
    pub fn open(path: &Path) -> Result<Self, RulesError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| RulesError::StorageError(format!("create db dir: {e}")))?;
        }
        crate::config::precreate_private_db_file(path);
        let conn = Connection::open(path).map_err(|e| {
            RulesError::StorageError(format!("open sqlite {}: {e}", path.display()))
        })?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let _ = conn.busy_timeout(Duration::from_secs(5));
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, RulesError> {
        conn.execute_batch(RULES_SQLITE_SCHEMA_DDL)
            .map_err(|e| RulesError::StorageError(format!("init rules schema: {e}")))?;
        Ok(Self { conn })
    }

    fn load_config(&self) -> Result<ServerRulesConfig, RulesError> {
        let row: Option<(i64, i64, i64, i64, String)> = self
            .conn
            .query_row(
                "SELECT enabled, require_acceptance, require_scroll_to_bottom, accept_timeout_secs, decline_kick_message
                 FROM server_rules_config WHERE singleton_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| RulesError::StorageError(format!("load rules config: {e}")))?;

        Ok(match row {
            Some((en, req, scroll, timeout, msg)) => ServerRulesConfig {
                enabled: en != 0,
                require_acceptance: req != 0,
                require_scroll_to_bottom: scroll != 0,
                accept_timeout_secs: u64::try_from(timeout).unwrap_or(0),
                decline_kick_message: msg,
            }
            .sanitized(),
            None => ServerRulesConfig::default(),
        })
    }

    fn save_config(
        &self,
        cfg: &ServerRulesConfig,
        active_version: u64,
        material_version: u64,
        now_unix: u64,
    ) -> Result<(), RulesError> {
        self.conn
            .execute(
                "INSERT INTO server_rules_config (
                    singleton_id, enabled, require_acceptance, require_scroll_to_bottom,
                    accept_timeout_secs, decline_kick_message, active_version, material_version, updated_at_unix
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(singleton_id) DO UPDATE SET
                    enabled = excluded.enabled,
                    require_acceptance = excluded.require_acceptance,
                    require_scroll_to_bottom = excluded.require_scroll_to_bottom,
                    accept_timeout_secs = excluded.accept_timeout_secs,
                    decline_kick_message = excluded.decline_kick_message,
                    active_version = excluded.active_version,
                    material_version = excluded.material_version,
                    updated_at_unix = excluded.updated_at_unix",
                params![
                    i64::from(cfg.enabled),
                    i64::from(cfg.require_acceptance),
                    i64::from(cfg.require_scroll_to_bottom),
                    cfg.accept_timeout_secs as i64,
                    &cfg.decline_kick_message,
                    active_version as i64,
                    material_version as i64,
                    now_unix as i64,
                ],
            )
            .map_err(|e| RulesError::StorageError(format!("save rules config: {e}")))?;
        Ok(())
    }

    fn load_versions(&self) -> Result<BTreeMap<u64, RulesVersion>, RulesError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT version, material_version, title, summary, rules_json, published_at_unix,
                        published_by, is_material, content_hash
                 FROM server_rules_versions ORDER BY version ASC",
            )
            .map_err(|e| RulesError::StorageError(format!("prepare versions query: {e}")))?;

        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, String>(8)?,
                ))
            })
            .map_err(|e| RulesError::StorageError(format!("query versions: {e}")))?;

        let mut out = BTreeMap::new();
        for row in rows {
            let (ver, mat, title, summary, rules_json, ts, by, is_mat, hash) =
                row.map_err(|e| RulesError::StorageError(format!("read version row: {e}")))?;
            let version = u64::try_from(ver).unwrap_or(0);
            let rules = parse_rules_array_raw(&rules_json)?;
            out.insert(
                version,
                RulesVersion {
                    version,
                    material_version: u64::try_from(mat).unwrap_or(version),
                    title,
                    summary,
                    rules,
                    published_at_unix: u64::try_from(ts).unwrap_or(0),
                    published_by: by,
                    is_material: is_mat != 0,
                    content_hash: hash,
                },
            );
        }
        Ok(out)
    }

    fn save_version(&self, v: &RulesVersion) -> Result<(), RulesError> {
        let rules_json = format!("[{}]", encode_rules_array(&v.rules));
        self.conn
            .execute(
                "INSERT OR REPLACE INTO server_rules_versions (
                    version, material_version, title, summary, rules_json,
                    published_at_unix, published_by, is_material, content_hash
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    v.version as i64,
                    v.material_version as i64,
                    &v.title,
                    &v.summary,
                    &rules_json,
                    v.published_at_unix as i64,
                    &v.published_by,
                    i64::from(v.is_material),
                    &v.content_hash,
                ],
            )
            .map_err(|e| RulesError::StorageError(format!("save rules version: {e}")))?;
        Ok(())
    }

    fn load_acceptances(
        &self,
    ) -> Result<HashMap<PlayerIdentityId, RuleAcceptanceRecord>, RulesError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT identity_id, accepted_version, accepted_hash, accepted_at_unix
                 FROM server_rules_acceptances",
            )
            .map_err(|e| RulesError::StorageError(format!("prepare acceptances query: {e}")))?;

        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| RulesError::StorageError(format!("query acceptances: {e}")))?;

        let mut out = HashMap::new();
        for row in rows {
            let (id_raw, ver, hash, ts) =
                row.map_err(|e| RulesError::StorageError(format!("read acceptance row: {e}")))?;
            if let Some(identity_id) = PlayerIdentityId::parse(&id_raw) {
                out.insert(
                    identity_id.clone(),
                    RuleAcceptanceRecord {
                        identity_id,
                        accepted_version: u64::try_from(ver).unwrap_or(0),
                        accepted_hash: hash,
                        accepted_at_unix: u64::try_from(ts).unwrap_or(0),
                    },
                );
            }
        }
        Ok(out)
    }

    fn save_acceptance(&self, rec: &RuleAcceptanceRecord) -> Result<(), RulesError> {
        self.conn
            .execute(
                "INSERT INTO server_rules_acceptances (
                    identity_id, accepted_version, accepted_hash, accepted_at_unix
                 ) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(identity_id) DO UPDATE SET
                    accepted_version = excluded.accepted_version,
                    accepted_hash = excluded.accepted_hash,
                    accepted_at_unix = excluded.accepted_at_unix",
                params![
                    rec.identity_id.as_str(),
                    rec.accepted_version as i64,
                    &rec.accepted_hash,
                    rec.accepted_at_unix as i64,
                ],
            )
            .map_err(|e| RulesError::StorageError(format!("save acceptance: {e}")))?;
        Ok(())
    }

    fn delete_acceptance(&self, identity_id: &PlayerIdentityId) -> Result<bool, RulesError> {
        let changed = self
            .conn
            .execute(
                "DELETE FROM server_rules_acceptances WHERE identity_id = ?1",
                params![identity_id.as_str()],
            )
            .map_err(|e| RulesError::StorageError(format!("delete acceptance: {e}")))?;
        Ok(changed > 0)
    }
}

/// Authoritative server-side manager for interactive versioned server rules and pre-spawn gating.
pub struct ServerRulesManager {
    server_name: String,
    config: ServerRulesConfig,
    versions: BTreeMap<u64, RulesVersion>,
    acceptances: HashMap<PlayerIdentityId, RuleAcceptanceRecord>,
    sessions: HashMap<PlayerId, ActiveSessionGate>,
    store: Option<RulesSqliteStore>,
}

impl ServerRulesManager {
    /// Creates an in-memory manager with the given server name and rules configuration.
    pub fn new(server_name: impl Into<String>, config: ServerRulesConfig) -> Self {
        Self {
            server_name: sanitize_single_line(&server_name.into(), MAX_RULES_DOC_TITLE_LEN),
            config: config.sanitized(),
            versions: BTreeMap::new(),
            acceptances: HashMap::new(),
            sessions: HashMap::new(),
            store: None,
        }
    }

    /// Creates a manager seeded from legacy `[loading_screen] rules = [...]` string items.
    pub fn from_loading_screen(
        server_name: impl Into<String>,
        loading_rules: &[String],
        config: ServerRulesConfig,
        now_unix: u64,
    ) -> Result<Self, RulesError> {
        let name = server_name.into();
        let mut mgr = Self::new(name.clone(), config);
        let items: Vec<RuleItem> = loading_rules
            .iter()
            .enumerate()
            .filter_map(|(idx, raw)| {
                let text = sanitize_multiline(raw, MAX_RULE_BODY_LEN);
                if text.is_empty() {
                    return None;
                }
                let title = sanitize_single_line(&text, MAX_RULE_TITLE_LEN);
                Some(RuleItem::new(format!("rule-{}", idx + 1), title, text))
            })
            .take(MAX_RULES_COUNT)
            .collect();
        if !items.is_empty() {
            mgr.publish_version(
                PublishRulesRequest {
                    title: if name.trim().is_empty() {
                        "Server Rules".to_owned()
                    } else {
                        format!("{} — Server Rules", name.trim())
                    },
                    summary: "Imported from [loading_screen] rules".to_owned(),
                    rules: items,
                    editorial_only: false,
                    force_reaccept: false,
                },
                "system",
                now_unix,
            )?;
        }
        Ok(mgr)
    }

    /// Opens a SQLite-backed manager, loading persisted config, version history, and acceptances.
    pub fn with_sqlite(
        server_name: impl Into<String>,
        store: RulesSqliteStore,
    ) -> Result<Self, RulesError> {
        let config = store.load_config()?;
        let versions = store.load_versions()?;
        let acceptances = store.load_acceptances()?;
        Ok(Self {
            server_name: sanitize_single_line(&server_name.into(), MAX_RULES_DOC_TITLE_LEN),
            config,
            versions,
            acceptances,
            sessions: HashMap::new(),
            store: Some(store),
        })
    }

    pub fn config(&self) -> &ServerRulesConfig {
        &self.config
    }

    pub fn current_version(&self) -> Option<&RulesVersion> {
        self.versions.values().next_back()
    }

    pub fn version(&self, version: u64) -> Option<&RulesVersion> {
        self.versions.get(&version)
    }

    pub fn history(&self) -> Vec<&RulesVersion> {
        self.versions.values().rev().collect()
    }

    pub fn acceptance_for(&self, identity_id: &PlayerIdentityId) -> Option<&RuleAcceptanceRecord> {
        self.acceptances.get(identity_id)
    }

    pub fn list_acceptances(&self) -> Vec<&RuleAcceptanceRecord> {
        let mut list: Vec<&RuleAcceptanceRecord> = self.acceptances.values().collect();
        list.sort_by(|a, b| {
            b.accepted_at_unix
                .cmp(&a.accepted_at_unix)
                .then_with(|| a.identity_id.as_str().cmp(b.identity_id.as_str()))
        });
        list
    }

    /// Updates policy settings (`enabled`, `require_acceptance`, scroll/timeout/decline message).
    pub fn update_config(
        &mut self,
        patch: ConfigPatch,
        _actor: &str,
        now_unix: u64,
    ) -> Result<ServerRulesConfig, RulesError> {
        let mut next = self.config.clone();
        if let Some(v) = patch.enabled {
            next.enabled = v;
        }
        if let Some(v) = patch.require_acceptance {
            next.require_acceptance = v;
        }
        if let Some(v) = patch.require_scroll_to_bottom {
            next.require_scroll_to_bottom = v;
        }
        if let Some(v) = patch.accept_timeout_secs {
            next.accept_timeout_secs = v;
        }
        if let Some(v) = patch.decline_kick_message {
            next.decline_kick_message = v;
        }
        let next = next.sanitized();
        let active_v = self.current_version().map_or(0, |v| v.version);
        let mat_v = self.current_version().map_or(0, |v| v.material_version);
        if let Some(store) = &self.store {
            store.save_config(&next, active_v, mat_v, now_unix)?;
        }
        self.config = next.clone();
        Ok(next)
    }

    /// Computes a structured diff between two stored versions.
    pub fn diff_versions(
        &self,
        from_version: u64,
        to_version: u64,
    ) -> Result<RulesDiff, RulesError> {
        let from_rules = if from_version == 0 {
            &[][..]
        } else {
            &self
                .versions
                .get(&from_version)
                .ok_or(RulesError::VersionNotFound(from_version))?
                .rules[..]
        };
        let to_rules = &self
            .versions
            .get(&to_version)
            .ok_or(RulesError::VersionNotFound(to_version))?
            .rules[..];
        Ok(compute_rules_diff(
            from_version,
            from_rules,
            to_version,
            to_rules,
        ))
    }

    /// Publishes a new immutable rules version, persists it, and invalidates in-flight pending prompts.
    pub fn publish_version(
        &mut self,
        req: PublishRulesRequest,
        actor: &str,
        now_unix: u64,
    ) -> Result<PublishResult, RulesError> {
        if req.rules.is_empty() {
            return Err(RulesError::EmptyRules);
        }
        if req.rules.len() > MAX_RULES_COUNT {
            return Err(RulesError::TooManyRules {
                count: req.rules.len(),
                max: MAX_RULES_COUNT,
            });
        }

        let mut sanitized_rules = Vec::with_capacity(req.rules.len());
        let mut seen_ids = HashSet::with_capacity(req.rules.len());
        for rule in &req.rules {
            let clean = rule.sanitized()?;
            if !seen_ids.insert(clean.id.clone()) {
                return Err(RulesError::DuplicateRuleId(clean.id));
            }
            sanitized_rules.push(clean);
        }

        let title = {
            let clean = sanitize_single_line(&req.title, MAX_RULES_DOC_TITLE_LEN);
            if clean.is_empty() {
                "Server Rules".to_owned()
            } else {
                clean
            }
        };
        let summary = sanitize_single_line(&req.summary, MAX_RULES_SUMMARY_LEN);
        let published_by = {
            let clean = sanitize_single_line(actor, 64);
            if clean.is_empty() {
                "admin".to_owned()
            } else {
                clean
            }
        };

        let prev_opt = self.current_version().cloned();
        let next_version_num = prev_opt.as_ref().map_or(1, |v| v.version + 1);
        let diff = prev_opt.as_ref().map(|prev| {
            compute_rules_diff(
                prev.version,
                &prev.rules,
                next_version_num,
                &sanitized_rules,
            )
        });

        // Safety invariant: rule additions, removals, or material field edits ALWAYS trigger a material bump,
        // even if `editorial_only` was requested. Only true zero-material-diff edits may remain editorial.
        let is_material = match (&prev_opt, &diff) {
            (None, _) => true,
            (Some(_), _) if req.force_reaccept => true,
            (Some(_), Some(d)) if d.has_material_changes => true,
            (Some(_), _) => !req.editorial_only,
        };

        let material_version = if is_material {
            next_version_num
        } else {
            prev_opt
                .as_ref()
                .map_or(next_version_num, |p| p.material_version)
        };

        let content_hash = compute_version_hash(next_version_num, &title, &sanitized_rules);
        let new_version = RulesVersion {
            version: next_version_num,
            material_version,
            title,
            summary,
            rules: sanitized_rules,
            published_at_unix: now_unix,
            published_by,
            is_material,
            content_hash,
        };

        if let Some(store) = &self.store {
            store.save_version(&new_version)?;
            store.save_config(
                &self.config,
                new_version.version,
                new_version.material_version,
                now_unix,
            )?;
        }

        self.versions
            .insert(new_version.version, new_version.clone());
        while self.versions.len() > MAX_RULES_HISTORY_VERSIONS {
            if let Some(&oldest_key) = self.versions.keys().next() {
                self.versions.remove(&oldest_key);
            } else {
                break;
            }
        }

        // Refresh any players currently reading an older rules prompt (mid-read update!).
        let mut invalidated_pending_players = Vec::new();
        let mut outdated_online_players = Vec::new();
        let session_ids: Vec<PlayerId> = self.sessions.keys().copied().collect();

        for pid in session_ids {
            let status_snapshot = self.sessions.get(&pid).map(|s| s.status.clone());
            match status_snapshot {
                Some(SessionGateStatus::PendingAcceptance {
                    prompt_version,
                    previously_accepted_version,
                    ..
                }) => {
                    let base_ver = previously_accepted_version.unwrap_or(prompt_version);
                    let notice = format!(
                        "Server rules were updated to v{} while you were reviewing v{}. Please review the changes and accept the latest version.",
                        new_version.version, prompt_version
                    );
                    let refreshed = self.build_prompt_payload(
                        &new_version,
                        previously_accepted_version,
                        Some(base_ver),
                        Some(notice),
                    );
                    if let Some(sess) = self.sessions.get_mut(&pid) {
                        sess.status = SessionGateStatus::PendingAcceptance {
                            prompt_version: new_version.version,
                            prompt_hash: new_version.content_hash.clone(),
                            previously_accepted_version,
                            prompted_at_unix: now_unix,
                        };
                    }
                    invalidated_pending_players.push((pid, refreshed));
                }
                Some(SessionGateStatus::Accepted { version, .. }) => {
                    if is_material && version < new_version.material_version {
                        outdated_online_players.push(pid);
                    }
                }
                _ => {}
            }
        }

        Ok(PublishResult {
            version: new_version,
            diff,
            invalidated_pending_players,
            outdated_online_players,
        })
    }

    /// Evaluates the rules gate for a player who has just completed Ed25519 authentication.
    ///
    /// - If rules are disabled or acceptance is not required -> immediate spawn.
    /// - If the authenticated Ed25519 identity already accepted `>= material_version` -> unchanged skip!
    /// - Otherwise -> locks the session in `PendingAcceptance` (strict no-spawn gate) and returns
    ///   a [`RulesPromptPayload`] including a structured diff from their previously accepted version.
    pub fn on_player_authenticated(
        &mut self,
        player_id: PlayerId,
        identity_id: &PlayerIdentityId,
        now_unix: u64,
    ) -> JoinGateOutcome {
        if !self.config.enabled {
            self.sessions.insert(
                player_id,
                ActiveSessionGate {
                    identity_id: identity_id.clone(),
                    status: SessionGateStatus::Exempt,
                },
            );
            return JoinGateOutcome::AllowSpawnImmediately {
                skipped_reason: SkipReason::Disabled,
            };
        }

        let Some(current) = self.current_version().cloned() else {
            self.sessions.insert(
                player_id,
                ActiveSessionGate {
                    identity_id: identity_id.clone(),
                    status: SessionGateStatus::Exempt,
                },
            );
            return JoinGateOutcome::AllowSpawnImmediately {
                skipped_reason: SkipReason::Disabled,
            };
        };

        if !self.config.require_acceptance {
            self.sessions.insert(
                player_id,
                ActiveSessionGate {
                    identity_id: identity_id.clone(),
                    status: SessionGateStatus::Exempt,
                },
            );
            return JoinGateOutcome::AllowSpawnImmediately {
                skipped_reason: SkipReason::AcceptanceNotRequired,
            };
        }

        if let Some(rec) = self.acceptances.get(identity_id) {
            let stored_hash_valid = self
                .versions
                .get(&rec.accepted_version)
                .is_none_or(|v| ct_eq_str(&v.content_hash, &rec.accepted_hash));

            if rec.accepted_version >= current.material_version && stored_hash_valid {
                self.sessions.insert(
                    player_id,
                    ActiveSessionGate {
                        identity_id: identity_id.clone(),
                        status: SessionGateStatus::Accepted {
                            version: rec.accepted_version,
                            accepted_at_unix: rec.accepted_at_unix,
                        },
                    },
                );
                return JoinGateOutcome::AllowSpawnImmediately {
                    skipped_reason: SkipReason::AlreadyAcceptedCurrent {
                        version: rec.accepted_version,
                    },
                };
            }
        }

        let prev_ver = self
            .acceptances
            .get(identity_id)
            .map(|r| r.accepted_version);
        let prompt = self.build_prompt_payload(&current, prev_ver, prev_ver, None);

        self.sessions.insert(
            player_id,
            ActiveSessionGate {
                identity_id: identity_id.clone(),
                status: SessionGateStatus::PendingAcceptance {
                    prompt_version: current.version,
                    prompt_hash: current.content_hash.clone(),
                    previously_accepted_version: prev_ver,
                    prompted_at_unix: now_unix,
                },
            },
        );
        JoinGateOutcome::RequireAcceptance(Box::new(prompt))
    }

    /// Handles [`EVENT_RULES_FETCH`] sent by `americasm-loadingscreen` once client resources have
    /// loaded, returning a fresh [`RulesPromptPayload`] if `player_id` is still awaiting acceptance
    /// (ensuring prompts emitted during `Welcome` are never lost during resource download).
    pub fn on_rules_fetch(
        &mut self,
        player_id: PlayerId,
        now_unix: u64,
    ) -> Option<RulesPromptPayload> {
        if !self.config.is_gate_enforced() {
            return None;
        }
        let current = self.current_version()?.clone();
        let prev_ver = match self.sessions.get(&player_id)?.status {
            SessionGateStatus::PendingAcceptance {
                previously_accepted_version,
                ..
            } => previously_accepted_version,
            SessionGateStatus::Accepted { .. }
            | SessionGateStatus::Declined { .. }
            | SessionGateStatus::Exempt => return None,
        };
        let prompt = self.build_prompt_payload(&current, prev_ver, prev_ver, None);
        if let Some(session) = self.sessions.get_mut(&player_id) {
            session.status = SessionGateStatus::PendingAcceptance {
                prompt_version: current.version,
                prompt_hash: current.content_hash.clone(),
                previously_accepted_version: prev_ver,
                prompted_at_unix: now_unix,
            };
        }
        Some(prompt)
    }

    /// Removes session gate tracking when a client disconnects.
    pub fn on_player_disconnected(&mut self, player_id: PlayerId) {
        self.sessions.remove(&player_id);
    }

    /// Strict server-side pre-spawn gate check.
    ///
    /// Returns `true` ONLY when rules gating is disabled/optional OR this session has explicitly
    /// accepted the current material rules version. Never allows unknown/pending/declined sessions
    /// to spawn when enforcement is active.
    pub fn can_player_spawn(&self, player_id: PlayerId) -> bool {
        if !self.config.is_gate_enforced() || self.current_version().is_none() {
            return true;
        }
        matches!(
            self.sessions.get(&player_id).map(|s| &s.status),
            Some(SessionGateStatus::Exempt | SessionGateStatus::Accepted { .. })
        )
    }

    /// Strict enforcement guard for every gameplay action (`Spawn`, movement, combat, chat, etc.).
    pub fn assert_gameplay_allowed(
        &self,
        player_id: PlayerId,
        _action: GameplayAction,
    ) -> Result<(), GateViolation> {
        if !self.config.is_gate_enforced() || self.current_version().is_none() {
            return Ok(());
        }
        match self.sessions.get(&player_id).map(|s| &s.status) {
            Some(SessionGateStatus::Exempt | SessionGateStatus::Accepted { .. }) => Ok(()),
            Some(SessionGateStatus::PendingAcceptance { prompt_version, .. }) => {
                Err(GateViolation::PendingAcceptance {
                    required_version: *prompt_version,
                })
            }
            Some(SessionGateStatus::Declined { .. }) => Err(GateViolation::Declined),
            None => Err(GateViolation::UnknownSession),
        }
    }

    /// Processes an explicit rules acceptance from `player_id`.
    ///
    /// - Strictly verifies BOTH `claimed_version == current.version` AND
    ///   `claimed_hash == current.content_hash` (constant-time comparison).
    /// - If an admin published a new version while the player was reading (mid-read update),
    ///   rejects the stale acceptance, keeps spawn strictly locked, and returns a refreshed prompt!
    /// - On exact match, persists acceptance keyed by the server-authenticated Ed25519
    ///   `PlayerIdentityId` and unlocks spawning immediately.
    pub fn submit_acceptance(
        &mut self,
        player_id: PlayerId,
        claimed_version: u64,
        claimed_hash: &str,
        now_unix: u64,
    ) -> Result<AcceptanceOutcome, RulesError> {
        let Some(session) = self.sessions.get(&player_id).cloned() else {
            return Ok(AcceptanceOutcome::UnknownSession);
        };
        let Some(current) = self.current_version().cloned() else {
            return Ok(AcceptanceOutcome::NotGated { version: 0 });
        };

        match &session.status {
            SessionGateStatus::Exempt => Ok(AcceptanceOutcome::NotGated {
                version: current.version,
            }),
            SessionGateStatus::Accepted { version, .. } => {
                Ok(AcceptanceOutcome::NotGated { version: *version })
            }
            SessionGateStatus::Declined { .. } => Err(RulesError::InvalidInput(
                "session already declined server rules".to_owned(),
            )),
            SessionGateStatus::PendingAcceptance {
                previously_accepted_version,
                ..
            } => {
                let normalized_hash = claimed_hash.trim().to_ascii_lowercase();
                if claimed_version != current.version
                    || !ct_eq_str(&current.content_hash, &normalized_hash)
                {
                    let base_ver = previously_accepted_version.or(Some(claimed_version));
                    let notice = if claimed_version != current.version {
                        format!(
                            "Server rules changed to v{} while you were reviewing v{}. Please review the updated rules and accept again.",
                            current.version, claimed_version
                        )
                    } else {
                        "Rules verification digest did not match the active version. Please review and accept again."
                            .to_owned()
                    };
                    let refreshed_prompt = self.build_prompt_payload(
                        &current,
                        *previously_accepted_version,
                        base_ver,
                        Some(notice),
                    );
                    if let Some(sess) = self.sessions.get_mut(&player_id) {
                        sess.status = SessionGateStatus::PendingAcceptance {
                            prompt_version: current.version,
                            prompt_hash: current.content_hash.clone(),
                            previously_accepted_version: *previously_accepted_version,
                            prompted_at_unix: now_unix,
                        };
                    }
                    return Ok(AcceptanceOutcome::StaleVersion {
                        expected_version: current.version,
                        expected_hash: current.content_hash,
                        refreshed_prompt: Box::new(refreshed_prompt),
                    });
                }

                let rec = RuleAcceptanceRecord {
                    identity_id: session.identity_id.clone(),
                    accepted_version: current.version,
                    accepted_hash: current.content_hash.clone(),
                    accepted_at_unix: now_unix,
                };
                if let Some(store) = &self.store {
                    store.save_acceptance(&rec)?;
                }
                self.acceptances.insert(session.identity_id.clone(), rec);
                if let Some(sess) = self.sessions.get_mut(&player_id) {
                    sess.status = SessionGateStatus::Accepted {
                        version: current.version,
                        accepted_at_unix: now_unix,
                    };
                }
                Ok(AcceptanceOutcome::AcceptedAndUnlocked {
                    player_id,
                    identity_id: session.identity_id,
                    version: current.version,
                    content_hash: current.content_hash,
                })
            }
        }
    }

    /// Processes an explicit decline from `player_id`, keeping spawn locked and returning
    /// the clean disconnect directive.
    pub fn submit_decline(
        &mut self,
        player_id: PlayerId,
        custom_reason: Option<&str>,
        _now_unix: u64,
    ) -> DeclineOutcome {
        let Some(sess) = self.sessions.get_mut(&player_id) else {
            return DeclineOutcome::UnknownSession;
        };
        let reason = custom_reason
            .map(|r| sanitize_single_line(r, MAX_DECLINE_MSG_LEN))
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| self.config.decline_kick_message.clone());
        sess.status = SessionGateStatus::Declined {
            reason: reason.clone(),
        };
        DeclineOutcome::Disconnect {
            player_id,
            identity_id: sess.identity_id.clone(),
            reason,
        }
    }

    /// Returns any `PendingAcceptance` sessions that exceeded `accept_timeout_secs` for clean disconnect.
    pub fn poll_timeouts(&mut self, now_unix: u64) -> Vec<(PlayerId, String)> {
        let timeout = self.config.accept_timeout_secs;
        if timeout == 0 || !self.config.is_gate_enforced() {
            return Vec::new();
        }
        let mut expired = Vec::new();
        for (&pid, sess) in &mut self.sessions {
            if let SessionGateStatus::PendingAcceptance {
                prompted_at_unix, ..
            } = sess.status
                && now_unix.saturating_sub(prompted_at_unix) >= timeout
            {
                sess.status = SessionGateStatus::Declined {
                    reason: RULES_DISCONNECT_REASON_TIMEOUT.to_owned(),
                };
                expired.push((pid, RULES_DISCONNECT_REASON_TIMEOUT.to_owned()));
            }
        }
        expired
    }

    /// Revokes a specific Ed25519 identity's persisted acceptance so they must re-accept on next join.
    pub fn revoke_acceptance(
        &mut self,
        identity_id: &PlayerIdentityId,
    ) -> Result<bool, RulesError> {
        let removed_mem = self.acceptances.remove(identity_id).is_some();
        let removed_db = if let Some(store) = &self.store {
            store.delete_acceptance(identity_id)?
        } else {
            false
        };
        Ok(removed_mem || removed_db)
    }

    /// Counts how many connected sessions are currently blocked at the pre-spawn rules gate.
    pub fn pending_session_count(&self) -> usize {
        self.sessions
            .values()
            .filter(|s| matches!(s.status, SessionGateStatus::PendingAcceptance { .. }))
            .count()
    }

    /// Encodes the full admin rules status view (`GET /v1/rules`).
    pub fn admin_status_json(&self) -> String {
        let current_json = match self.current_version() {
            Some(v) => v.to_json(),
            None => "null".to_owned(),
        };
        let active_mat = self.current_version().map_or(0, |v| v.material_version);
        let accepted_current = self
            .acceptances
            .values()
            .filter(|r| r.accepted_version >= active_mat && active_mat > 0)
            .count();
        format!(
            r#"{{"config":{},"current":{},"version_count":{},"total_acceptances":{},"current_acceptances":{},"pending_sessions":{}}}"#,
            self.config.to_json(),
            current_json,
            self.versions.len(),
            self.acceptances.len(),
            accepted_current,
            self.pending_session_count(),
        )
    }

    /// Encodes full version history (`GET /v1/rules/history`).
    pub fn admin_history_json(&self) -> String {
        let items: Vec<String> = self
            .history()
            .into_iter()
            .map(RulesVersion::to_json)
            .collect();
        format!(r#"{{"versions":[{}]}}"#, items.join(","))
    }

    /// Encodes persisted Ed25519 identity acceptances (`GET /v1/rules/acceptances`).
    pub fn admin_acceptances_json(&self) -> String {
        let active_mat = self.current_version().map_or(0, |v| v.material_version);
        let items: Vec<String> = self
            .list_acceptances()
            .into_iter()
            .map(|r| r.to_json(active_mat))
            .collect();
        format!(
            r#"{{"material_version":{},"acceptances":[{}]}}"#,
            active_mat,
            items.join(",")
        )
    }

    /// Self-contained Admin REST API JSON handler for `/v1/rules*` endpoints.
    ///
    /// Returns `(http_status, json_body)`. Also returns an optional [`PublishResult`] via
    /// [`Self::handle_admin_json_request_with_effects`] so `server.rs` can immediately push
    /// refreshed prompts to mid-read connected players!
    pub fn handle_admin_json_request(
        &mut self,
        method: &str,
        path: &str,
        query: Option<&str>,
        body: &str,
        actor: &str,
        now_unix: u64,
    ) -> (u16, String) {
        let (status, resp, _) =
            self.handle_admin_json_request_with_effects(method, path, query, body, actor, now_unix);
        (status, resp)
    }

    /// Like [`Self::handle_admin_json_request`], also returning any [`PublishResult`] side effects
    /// (such as mid-read pending players who must receive refreshed rules prompts immediately).
    pub fn handle_admin_json_request_with_effects(
        &mut self,
        method: &str,
        path: &str,
        query: Option<&str>,
        body: &str,
        actor: &str,
        now_unix: u64,
    ) -> (u16, String, Option<PublishResult>) {
        match (method, path) {
            ("GET", "/v1/rules") => (200, self.admin_status_json(), None),
            ("GET", "/v1/rules/history") => (200, self.admin_history_json(), None),
            ("GET", "/v1/rules/acceptances") => (200, self.admin_acceptances_json(), None),
            ("GET", "/v1/rules/diff") => {
                let from = query.and_then(|q| parse_query_u64(q, "from")).unwrap_or(0);
                let to = query
                    .and_then(|q| parse_query_u64(q, "to"))
                    .or_else(|| self.current_version().map(|v| v.version))
                    .unwrap_or(0);
                if to == 0 {
                    return (
                        404,
                        r#"{"error":"no rules versions published yet"}"#.to_owned(),
                        None,
                    );
                }
                match self.diff_versions(from, to) {
                    Ok(diff) => (200, diff.to_json(), None),
                    Err(e) => (404, error_json(&e.to_string()), None),
                }
            }
            ("POST", "/v1/rules/config") => match ConfigPatch::from_json(body) {
                Ok(patch) => match self.update_config(patch, actor, now_unix) {
                    Ok(cfg) => (
                        200,
                        format!(r#"{{"ok":true,"config":{}}}"#, cfg.to_json()),
                        None,
                    ),
                    Err(e) => (500, error_json(&e.to_string()), None),
                },
                Err(e) => (400, error_json(&e.to_string()), None),
            },
            ("POST", "/v1/rules/publish") => match PublishRulesRequest::from_json(body) {
                Ok(req) => match self.publish_version(req, actor, now_unix) {
                    Ok(res) => {
                        let diff_json = match &res.diff {
                            Some(d) => d.to_json(),
                            None => "null".to_owned(),
                        };
                        let resp = format!(
                            r#"{{"ok":true,"version":{},"diff":{},"invalidated_pending_count":{},"outdated_online_count":{}}}"#,
                            res.version.to_json(),
                            diff_json,
                            res.invalidated_pending_players.len(),
                            res.outdated_online_players.len(),
                        );
                        (200, resp, Some(res))
                    }
                    Err(e) => (400, error_json(&e.to_string()), None),
                },
                Err(e) => (400, error_json(&e.to_string()), None),
            },
            ("POST", "/v1/rules/revoke") => {
                let Some(raw_id) = parse_json_str(body, "identity_id") else {
                    return (
                        400,
                        r#"{"error":"missing identity_id (expected cta:<32-hex>)"}"#.to_owned(),
                        None,
                    );
                };
                let Some(identity_id) = PlayerIdentityId::parse(&raw_id) else {
                    return (
                        400,
                        error_json(&RulesError::InvalidIdentity(raw_id).to_string()),
                        None,
                    );
                };
                match self.revoke_acceptance(&identity_id) {
                    Ok(revoked) => (
                        200,
                        format!(
                            r#"{{"ok":true,"identity_id":"{}","revoked":{}}}"#,
                            escape_json_str(identity_id.as_str()),
                            revoked
                        ),
                        None,
                    ),
                    Err(e) => (500, error_json(&e.to_string()), None),
                }
            }
            _ => (404, r#"{"error":"not found"}"#.to_owned(), None),
        }
    }

    fn build_prompt_payload(
        &self,
        current: &RulesVersion,
        previously_accepted_version: Option<u64>,
        diff_from_version: Option<u64>,
        stale_notice: Option<String>,
    ) -> RulesPromptPayload {
        let diff = diff_from_version.and_then(|from_ver| {
            if from_ver == 0 || from_ver == current.version {
                return None;
            }
            self.versions.get(&from_ver).map(|old_v| {
                compute_rules_diff(old_v.version, &old_v.rules, current.version, &current.rules)
            })
        });
        RulesPromptPayload {
            server_name: self.server_name.clone(),
            version: current.version,
            material_version: current.material_version,
            content_hash: current.content_hash.clone(),
            title: current.title.clone(),
            summary: current.summary.clone(),
            require_acceptance: self.config.require_acceptance,
            require_scroll_to_bottom: self.config.require_scroll_to_bottom,
            previously_accepted_version,
            rules: current.rules.clone(),
            diff,
            stale_notice,
        }
    }
}

/// Computes canonical lowercase hex BLAKE3 digest for a rules version.
fn compute_version_hash(version: u64, title: &str, rules: &[RuleItem]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"americasm-server-rules-v1\0");
    hasher.update(&version.to_le_bytes());
    hasher.update(title.as_bytes());
    hasher.update(b"\0");
    for rule in rules {
        hasher.update(rule.id.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(rule.title.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(rule.body.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(rule.category.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(&[u8::from(rule.required)]);
        hasher.update(b"\x1e");
    }
    hasher.finalize().to_hex().to_string()
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_material_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sanitize_slug(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_multiline(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn encode_rules_array(rules: &[RuleItem]) -> String {
    rules
        .iter()
        .map(RuleItem::to_json)
        .collect::<Vec<_>>()
        .join(",")
}

fn error_json(msg: &str) -> String {
    format!(r#"{{"error":"{}"}}"#, escape_json_str(msg))
}

fn escape_json_str(s: &str) -> String {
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

fn find_json_field_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let bytes = json.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;

    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                let mut escaped = false;
                let mut end = None;
                while i < bytes.len() {
                    if escaped {
                        escaped = false;
                    } else if bytes[i] == b'\\' {
                        escaped = true;
                    } else if bytes[i] == b'"' {
                        end = Some(i);
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let end_idx = end?;
                if depth == 1 && &json[start..end_idx] == key {
                    let rest = json[i..].trim_start();
                    if let Some(after_colon) = rest.strip_prefix(':') {
                        return Some(after_colon.trim_start());
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn parse_json_str(json: &str, key: &str) -> Option<String> {
    let val = find_json_field_value(json, key)?;
    decode_json_string_prefix(val).map(|(s, _)| s)
}

fn decode_json_string_prefix(val: &str) -> Option<(String, usize)> {
    let bytes = val.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = 1usize;
    while i < bytes.len() {
        let ch = val[i..].chars().next()?;
        if ch == '"' {
            return Some((out, i + 1));
        }
        if ch == '\\' {
            i += 1;
            let esc = val[i..].chars().next()?;
            i += esc.len_utf8();
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000c}'),
                'u' => {
                    let hex = val.get(i..i + 4)?;
                    let code = u16::from_str_radix(hex, 16).ok()?;
                    i += 4;
                    if (0xD800..=0xDBFF).contains(&code)
                        && val.get(i..i + 2) == Some("\\u")
                        && let Some(low_hex) = val.get(i + 2..i + 6)
                        && let Ok(low) = u16::from_str_radix(low_hex, 16)
                        && (0xDC00..=0xDFFF).contains(&low)
                    {
                        i += 6;
                        let cp = 0x10000
                            + ((u32::from(code) - 0xD800) << 10)
                            + (u32::from(low) - 0xDC00);
                        if let Some(c) = char::from_u32(cp) {
                            out.push(c);
                        }
                    } else if let Some(c) = char::from_u32(u32::from(code)) {
                        out.push(c);
                    }
                }
                other => out.push(other),
            }
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

fn parse_json_u64(json: &str, key: &str) -> Option<u64> {
    let after = find_json_field_value(json, key)?;
    let digit_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 || !is_json_delimiter(&after[digit_len..]) {
        return None;
    }
    after[..digit_len].parse::<u64>().ok()
}

fn parse_json_bool(json: &str, key: &str) -> Option<bool> {
    let after = find_json_field_value(json, key)?;
    if let Some(rest) = after.strip_prefix("true")
        && is_json_delimiter(rest)
    {
        return Some(true);
    }
    if let Some(rest) = after.strip_prefix("false")
        && is_json_delimiter(rest)
    {
        return Some(false);
    }
    None
}

fn is_json_delimiter(rest: &str) -> bool {
    matches!(
        rest.as_bytes().first(),
        None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
    )
}

fn parse_rules_array_field(json: &str, key: &str) -> Result<Vec<RuleItem>, RulesError> {
    let arr_slice = find_json_field_value(json, key)
        .ok_or_else(|| RulesError::InvalidInput(format!("missing '{key}' array")))?;
    parse_rules_array_raw(arr_slice)
}

fn parse_rules_array_raw(raw: &str) -> Result<Vec<RuleItem>, RulesError> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('[') {
        return Err(RulesError::InvalidInput(
            "expected JSON array for 'rules'".to_owned(),
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut i = 1usize;
    let mut items = Vec::new();
    let mut in_str = false;
    let mut escaped = false;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(RulesError::InvalidInput(
                "unterminated 'rules' JSON array".to_owned(),
            ));
        }
        if bytes[i] == b']' {
            return Ok(items);
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        if bytes[i] != b'{' {
            return Err(RulesError::InvalidInput(
                "every entry in 'rules' must be a JSON object".to_owned(),
            ));
        }
        let obj_start = i;
        let mut depth = 0i32;
        in_str = false;
        escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_str {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_str = false;
                }
            } else {
                match b {
                    b'"' => in_str = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        if depth != 0 {
            return Err(RulesError::InvalidInput(
                "unterminated rule object in 'rules' array".to_owned(),
            ));
        }
        let obj_slice = &trimmed[obj_start..i];
        items.push(RuleItem::from_json_obj(obj_slice)?);
        if items.len() > MAX_RULES_COUNT {
            return Err(RulesError::TooManyRules {
                count: items.len(),
                max: MAX_RULES_COUNT,
            });
        }
    }
    let _ = (in_str, escaped);
    Err(RulesError::InvalidInput(
        "unterminated 'rules' JSON array".to_owned(),
    ))
}

fn parse_query_u64(query: &str, key: &str) -> Option<u64> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

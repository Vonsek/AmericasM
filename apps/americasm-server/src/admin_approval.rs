//! F18: Two-Person Admin Approval (Dual Control) for sensitive administrative operations.
//!
//! Security & operational guarantees:
//! - **Server-owner opt-in (`enabled = false` by default):** Single-owner servers work
//!   completely unchanged with zero approval friction when dual control is disabled.
//! - **Distinct canonical identities:** Blocks self-approval across second browser sessions,
//!   mixed case/whitespace, `"owner"`/`"superadmin"` aliases, linked cross-interface aliases
//!   (e.g. WebPanel account + Ed25519 `cta:` identity), and shared credential fingerprints.
//! - **Cryptographic proposal hash binding:** Domain-separated, length-prefixed BLAKE3 digest
//!   over `action + target + reason + sorted params`. Any mutation invalidates prior approvals
//!   and is rejected in constant time before execution.
//! - **Atomic single-execution state transition:** `Approved -> Executing -> Executed | ExecutionFailed`
//!   with panic-safe RAII rollback guarantees strictly at-most-once execution even under
//!   concurrent multi-threaded contention or server crash/restart.
//! - **Consistent enforcement across interfaces:** WebPanel, Admin HTTP, RCON, and In-Game Admin
//!   all evaluate the exact same [`ApprovalManager::gate_action`] engine.
//! - **Bounded queues & secret-redacted audit trail:** Prevents DoS memory exhaustion and never
//!   logs raw tokens or credentials.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Domain separator for F18 cryptographic proposal hashes (shared 1:1 with `americasm-webpanel`).
pub const PROPOSAL_HASH_DOMAIN: &[u8] = b"americasm-f18-approval-v1\0";

/// Minimum configurable proposal TTL in seconds (30 seconds).
pub const MIN_PROPOSAL_TTL_SECS: u64 = 30;

/// Default proposal TTL in seconds (15 minutes).
pub const DEFAULT_PROPOSAL_TTL_SECS: u64 = 900;

/// Maximum configurable proposal TTL in seconds (24 hours).
pub const MAX_PROPOSAL_TTL_SECS: u64 = 86_400;

/// Default maximum simultaneous active (`Pending` or `Approved`) proposals.
pub const DEFAULT_MAX_PENDING_PROPOSALS: usize = 128;

/// Hard upper bound on pending proposals.
pub const HARD_MAX_PENDING_PROPOSALS: usize = 512;

/// Default maximum retained terminal/history proposals.
pub const DEFAULT_MAX_HISTORY_PROPOSALS: usize = 512;

/// Hard upper bound on retained history entries.
pub const HARD_MAX_HISTORY_PROPOSALS: usize = 2048;

/// Maximum retained in-memory audit events.
pub const MAX_APPROVAL_AUDIT_EVENTS: usize = 1024;

/// Maximum parameters in a single proposal specification.
pub const MAX_PROPOSAL_PARAMS: usize = 32;

/// Maximum serialized state file size read from disk (2 MiB).
const MAX_STATE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Persistence file header version.
const STATE_FILE_HEADER: &str = "americasm-approvals-v1";

/// Generic/unattributed actor names that cannot initiate or approve dual-control proposals.
const FORBIDDEN_GENERIC_ACTORS: &[&str] = &[
    "admin_http",
    "admin_api",
    "rcon",
    "unknown",
    "system",
    "anonymous",
    "webpanel",
    "americasm-webpanel",
    "server",
    "console",
];

/// Sensitive administrative operations that may be protected by two-person approval.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum SensitiveAction {
    PermanentBan,
    Unban,
    MassKick,
    StopResource,
    UploadResource,
    ConsoleCommand,
    ModifyWhitelist,
    ModifyServerPolicy,
    ModifyAdminAccount,
    ModifyPermissions,
    TriggerBackup,
    ScheduleRestart,
    ModifyApprovalPolicy,
    Custom(String),
}

impl SensitiveAction {
    /// Canonical lowercase wire/config representation.
    pub fn as_str(&self) -> &str {
        match self {
            Self::PermanentBan => "ban_permanent",
            Self::Unban => "unban",
            Self::MassKick => "mass_kick",
            Self::StopResource => "stop_resource",
            Self::UploadResource => "upload_resource",
            Self::ConsoleCommand => "console_command",
            Self::ModifyWhitelist => "modify_whitelist",
            Self::ModifyServerPolicy => "modify_server_policy",
            Self::ModifyAdminAccount => "modify_admin_account",
            Self::ModifyPermissions => "modify_permissions",
            Self::TriggerBackup => "trigger_backup",
            Self::ScheduleRestart => "schedule_restart",
            Self::ModifyApprovalPolicy => "modify_approval_policy",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Parses a sensitive action identifier (built-in or validated `custom:<name>`).
    pub fn parse(raw: &str) -> Result<Self, ApprovalError> {
        let norm = raw.trim().to_ascii_lowercase();
        if norm.is_empty() || norm.len() > 64 {
            return Err(ApprovalError::InvalidSpec(
                "action name must be 1..=64 characters".to_owned(),
            ));
        }
        match norm.as_str() {
            "ban_permanent" | "permanent_ban" => Ok(Self::PermanentBan),
            "unban" => Ok(Self::Unban),
            "mass_kick" => Ok(Self::MassKick),
            "stop_resource" => Ok(Self::StopResource),
            "upload_resource" => Ok(Self::UploadResource),
            "console_command" | "console" => Ok(Self::ConsoleCommand),
            "modify_whitelist" | "whitelist" => Ok(Self::ModifyWhitelist),
            "modify_server_policy" | "server_policy" => Ok(Self::ModifyServerPolicy),
            "modify_admin_account" | "admin_account" => Ok(Self::ModifyAdminAccount),
            "modify_permissions" | "permissions" => Ok(Self::ModifyPermissions),
            "trigger_backup" | "backup" => Ok(Self::TriggerBackup),
            "schedule_restart" => Ok(Self::ScheduleRestart),
            "modify_approval_policy" | "approval_policy" => Ok(Self::ModifyApprovalPolicy),
            other => {
                if other.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'_' | b'-' | b'.' | b':')
                }) {
                    Ok(Self::Custom(other.to_owned()))
                } else {
                    Err(ApprovalError::InvalidSpec(
                        "custom action contains disallowed characters".to_owned(),
                    ))
                }
            }
        }
    }

    /// Default set of high-impact sensitive operations protected when dual control is enabled.
    pub fn default_sensitive_actions() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::PermanentBan,
            Self::Unban,
            Self::MassKick,
            Self::StopResource,
            Self::UploadResource,
            Self::ConsoleCommand,
            Self::ModifyWhitelist,
            Self::ModifyServerPolicy,
            Self::ModifyAdminAccount,
            Self::ModifyPermissions,
            Self::ScheduleRestart,
            Self::ModifyApprovalPolicy,
        ])
    }

    /// Minimum RBAC role tier (`2=Moderator, 3=Admin, 4=Superadmin`) required to propose or execute
    /// this action (enforced unconditionally on both propose and execute).
    pub fn min_actor_role(&self) -> u8 {
        match self {
            Self::ModifyApprovalPolicy
            | Self::ModifyAdminAccount
            | Self::ModifyPermissions
            | Self::ConsoleCommand => 4,
            Self::PermanentBan | Self::Unban | Self::MassKick => 2,
            Self::StopResource
            | Self::UploadResource
            | Self::ModifyWhitelist
            | Self::ModifyServerPolicy
            | Self::TriggerBackup
            | Self::ScheduleRestart
            | Self::Custom(_) => 3,
        }
    }
}

/// Administrative interface through which an operation is requested or approved.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum AdminInterface {
    WebPanel,
    AdminHttp,
    Rcon,
    InGameAdmin,
}

impl AdminInterface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WebPanel => "webpanel",
            Self::AdminHttp => "admin_http",
            Self::Rcon => "rcon",
            Self::InGameAdmin => "ingame_admin",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ApprovalError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "webpanel" | "web_panel" => Ok(Self::WebPanel),
            "admin_http" | "http" | "rest" => Ok(Self::AdminHttp),
            "rcon" => Ok(Self::Rcon),
            "ingame_admin" | "ingame" | "in_game" => Ok(Self::InGameAdmin),
            _ => Err(ApprovalError::InvalidSpec(
                "unknown admin interface".to_owned(),
            )),
        }
    }

    pub fn all() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::WebPanel,
            Self::AdminHttp,
            Self::Rcon,
            Self::InGameAdmin,
        ])
    }
}

/// Per-action approval overrides.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionApprovalRule {
    /// Optional action-specific expiration TTL (clamped to `30..=86_400` seconds).
    pub ttl_secs: Option<u64>,
    /// Minimum role tier (`1=Viewer, 2=Moderator, 3=Admin, 4=Superadmin`) required to approve/deny.
    pub required_approver_role: u8,
    /// Number of distinct second-person approvals required (`1..=5`, default `1`).
    pub min_approvals: u8,
    /// If `true`, approver must also act from a different interface than the requester.
    pub require_distinct_interfaces: bool,
}

impl Default for ActionApprovalRule {
    fn default() -> Self {
        Self {
            ttl_secs: None,
            required_approver_role: 3, // Admin+
            min_approvals: 1,
            require_distinct_interfaces: false,
        }
    }
}

impl ActionApprovalRule {
    pub fn normalized(&self) -> Self {
        Self {
            ttl_secs: self
                .ttl_secs
                .map(|t| t.clamp(MIN_PROPOSAL_TTL_SECS, MAX_PROPOSAL_TTL_SECS)),
            required_approver_role: self.required_approver_role.clamp(2, 4),
            min_approvals: self.min_approvals.clamp(1, 5),
            require_distinct_interfaces: self.require_distinct_interfaces,
        }
    }
}

/// Configurable server-owner opt-in policy for two-person administrative approvals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalPolicyConfig {
    /// Master switch. **`false` by default** so single-owner servers work completely unchanged.
    pub enabled: bool,
    /// Default proposal expiration TTL in seconds.
    pub default_ttl_secs: u64,
    /// Maximum simultaneous pending/approved proposals in queue.
    pub max_pending_requests: usize,
    /// Maximum retained terminal proposals in history.
    pub max_history_entries: usize,
    /// Set of actions requiring dual-control approval when `enabled == true`.
    pub required_actions: BTreeSet<SensitiveAction>,
    /// Optional per-action overrides (TTL, minimum approver role, approval count).
    pub per_action_rules: BTreeMap<SensitiveAction, ActionApprovalRule>,
    /// Admin interfaces governed by dual control (defaults to all 4 enabled interfaces).
    pub enforced_interfaces: BTreeSet<AdminInterface>,
}

impl Default for ApprovalPolicyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_ttl_secs: DEFAULT_PROPOSAL_TTL_SECS,
            max_pending_requests: DEFAULT_MAX_PENDING_PROPOSALS,
            max_history_entries: DEFAULT_MAX_HISTORY_PROPOSALS,
            required_actions: SensitiveAction::default_sensitive_actions(),
            per_action_rules: BTreeMap::new(),
            enforced_interfaces: AdminInterface::all(),
        }
    }
}

impl ApprovalPolicyConfig {
    /// Convenience constructor with `enabled = true` and recommended sensitive action defaults.
    pub fn default_enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    pub fn normalized(&self) -> Self {
        let per_action_rules = self
            .per_action_rules
            .iter()
            .map(|(k, v)| (k.clone(), v.normalized()))
            .collect();
        let enforced_interfaces = if self.enforced_interfaces.is_empty() {
            AdminInterface::all()
        } else {
            self.enforced_interfaces.clone()
        };
        Self {
            enabled: self.enabled,
            default_ttl_secs: self
                .default_ttl_secs
                .clamp(MIN_PROPOSAL_TTL_SECS, MAX_PROPOSAL_TTL_SECS),
            max_pending_requests: self
                .max_pending_requests
                .clamp(1, HARD_MAX_PENDING_PROPOSALS),
            max_history_entries: self
                .max_history_entries
                .clamp(16, HARD_MAX_HISTORY_PROPOSALS),
            required_actions: self.required_actions.clone(),
            per_action_rules,
            enforced_interfaces,
        }
    }

    /// Returns `true` if `action` via `interface` requires two-person approval under this policy.
    pub fn requires_approval(&self, action: &SensitiveAction, interface: AdminInterface) -> bool {
        self.enabled
            && self.enforced_interfaces.contains(&interface)
            && self.required_actions.contains(action)
    }

    /// Returns the effective rule for `action`.
    pub fn rule_for(&self, action: &SensitiveAction) -> ActionApprovalRule {
        let mut rule = self
            .per_action_rules
            .get(action)
            .cloned()
            .unwrap_or_default()
            .normalized();
        if matches!(
            action,
            SensitiveAction::ModifyApprovalPolicy | SensitiveAction::ModifyAdminAccount
        ) {
            // Superadmin-grade operations default to requiring Admin/Superadmin approvers.
            rule.required_approver_role = rule.required_approver_role.max(3);
        }
        rule
    }

    /// Returns `true` if transitioning from `self` to `next` weakens dual-control protections.
    ///
    /// Evaluates the union of `self.required_actions` and `self.per_action_rules.keys()` so adding
    /// an explicit per-action override that lowers an action's implicit default rule (e.g. Admin ->
    /// Moderator) is always detected as weakening.
    pub fn is_weakening_change(&self, next: &Self) -> bool {
        if !self.enabled {
            return false;
        }
        if !next.enabled {
            return true;
        }
        if !self.required_actions.is_subset(&next.required_actions) {
            return true;
        }
        if !self
            .enforced_interfaces
            .is_subset(&next.enforced_interfaces)
        {
            return true;
        }
        for act in self
            .required_actions
            .iter()
            .chain(self.per_action_rules.keys())
        {
            let old_norm = self.rule_for(act);
            let new_norm = next.rule_for(act);
            if new_norm.min_approvals < old_norm.min_approvals
                || new_norm.required_approver_role < old_norm.required_approver_role
                || (old_norm.require_distinct_interfaces && !new_norm.require_distinct_interfaces)
            {
                return true;
            }
        }
        false
    }

    /// Deterministic parameter map representing this policy for cryptographic hash binding.
    pub fn canonical_params(&self) -> BTreeMap<String, String> {
        let norm = self.normalized();
        let mut map = BTreeMap::new();
        map.insert("enabled".to_owned(), norm.enabled.to_string());
        map.insert(
            "default_ttl_secs".to_owned(),
            norm.default_ttl_secs.to_string(),
        );
        map.insert(
            "max_pending_requests".to_owned(),
            norm.max_pending_requests.to_string(),
        );
        map.insert(
            "max_history_entries".to_owned(),
            norm.max_history_entries.to_string(),
        );
        let actions: Vec<&str> = norm
            .required_actions
            .iter()
            .map(SensitiveAction::as_str)
            .collect();
        map.insert("required_actions".to_owned(), actions.join(","));
        let interfaces: Vec<&str> = norm
            .enforced_interfaces
            .iter()
            .map(|i| i.as_str())
            .collect();
        map.insert("enforced_interfaces".to_owned(), interfaces.join(","));
        for (act, rule) in &norm.per_action_rules {
            map.insert(
                format!("rule.{}", act.as_str()),
                format!(
                    "ttl={},role={},min={},distinct_iface={}",
                    rule.ttl_secs
                        .map_or_else(|| "default".to_owned(), |v| v.to_string()),
                    rule.required_approver_role,
                    rule.min_approvals,
                    rule.require_distinct_interfaces
                ),
            );
        }
        map
    }

    /// Encodes the policy into a clean JSON object.
    pub fn to_json(&self) -> String {
        let norm = self.normalized();
        let actions: Vec<String> = norm
            .required_actions
            .iter()
            .map(|a| format!(r#""{}""#, escape_json(a.as_str())))
            .collect();
        let interfaces: Vec<String> = norm
            .enforced_interfaces
            .iter()
            .map(|i| format!(r#""{}""#, i.as_str()))
            .collect();
        let rules: Vec<String> = norm
            .per_action_rules
            .iter()
            .map(|(a, r)| {
                let ttl = r
                    .ttl_secs
                    .map_or_else(|| "null".to_owned(), |v| v.to_string());
                format!(
                    r#""{}":{{"ttl_secs":{},"required_approver_role":{},"min_approvals":{},"require_distinct_interfaces":{}}}"#,
                    escape_json(a.as_str()),
                    ttl,
                    r.required_approver_role,
                    r.min_approvals,
                    r.require_distinct_interfaces,
                )
            })
            .collect();
        format!(
            r#"{{"enabled":{},"default_ttl_secs":{},"max_pending_requests":{},"max_history_entries":{},"required_actions":[{}],"enforced_interfaces":[{}],"per_action_rules":{{{}}}}}"#,
            norm.enabled,
            norm.default_ttl_secs,
            norm.max_pending_requests,
            norm.max_history_entries,
            actions.join(","),
            interfaces.join(","),
            rules.join(","),
        )
    }
}

/// Verified administrative actor identity with session and credential fingerprints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActorContext {
    /// Canonical normalized identity (trimmed, lowercase, `"superadmin"` -> `"owner"`).
    pub canonical_id: String,
    /// Original display name for audit readability.
    pub display_name: String,
    /// RBAC role tier (`1=Viewer, 2=Moderator, 3=Admin, 4=Superadmin`).
    pub role_level: u8,
    /// Interface used for this request.
    pub interface: AdminInterface,
    /// Optional non-secret session identifier fingerprint (e.g. hashed cookie ID).
    pub session_fingerprint: Option<String>,
    /// Optional BLAKE3 digest of the authenticating credential/token/public key.
    pub credential_fingerprint: Option<[u8; 32]>,
}

impl ActorContext {
    /// Constructs and validates an [`ActorContext`], rejecting empty, malformed, or generic actors.
    pub fn new(
        username: &str,
        role_level: u8,
        interface: AdminInterface,
        session_fingerprint: Option<String>,
        credential_fingerprint: Option<[u8; 32]>,
    ) -> Result<Self, ApprovalError> {
        let canonical = normalize_canonical_actor(username)?;
        let display_name = username.trim().to_owned();
        if !(1..=4).contains(&role_level) {
            return Err(ApprovalError::InvalidActor);
        }
        let clean_sess = session_fingerprint
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control));
        Ok(Self {
            canonical_id: canonical,
            display_name,
            role_level,
            interface,
            session_fingerprint: clean_sess,
            credential_fingerprint,
        })
    }
}

/// Normalizes an admin actor identifier to canonical form, rejecting generic/anonymous labels.
pub fn normalize_canonical_actor(raw: &str) -> Result<String, ApprovalError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ApprovalError::InvalidActor);
    }
    let lower = trimmed.to_ascii_lowercase();
    if FORBIDDEN_GENERIC_ACTORS.contains(&lower.as_str()) {
        return Err(ApprovalError::InvalidActor);
    }
    // `americasm-webpanel/src/auth.rs` treats "owner" and "superadmin" as aliases for the
    // built-in owner credential; collapse them to one canonical identity!
    if lower == "superadmin" {
        return Ok("owner".to_owned());
    }
    Ok(lower)
}

/// Exact specification of a proposed sensitive administrative action bound by cryptographic hash.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalProposalSpec {
    pub action: SensitiveAction,
    pub target: String,
    pub params: BTreeMap<String, String>,
    pub reason: String,
}

impl ApprovalProposalSpec {
    pub fn new(
        action: SensitiveAction,
        target: impl Into<String>,
        params: BTreeMap<String, String>,
        reason: impl Into<String>,
    ) -> Result<Self, ApprovalError> {
        let target = target.into().trim().to_owned();
        let reason = reason.into().trim().to_owned();
        if target.is_empty() || target.len() > 256 || target.chars().any(char::is_control) {
            return Err(ApprovalError::InvalidSpec(
                "target must be 1..=256 printable characters".to_owned(),
            ));
        }
        if reason.len() > 512 || reason.chars().any(char::is_control) {
            return Err(ApprovalError::InvalidSpec(
                "reason must be <= 512 printable characters".to_owned(),
            ));
        }
        if params.len() > MAX_PROPOSAL_PARAMS {
            return Err(ApprovalError::InvalidSpec(format!(
                "proposal params exceed maximum {MAX_PROPOSAL_PARAMS} entries"
            )));
        }
        for (k, v) in &params {
            if k.is_empty()
                || k.len() > 64
                || k.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(ApprovalError::InvalidSpec(
                    "invalid proposal param key".to_owned(),
                ));
            }
            if v.len() > 512 || v.chars().any(char::is_control) {
                return Err(ApprovalError::InvalidSpec(
                    "invalid proposal param value".to_owned(),
                ));
            }
        }
        Ok(Self {
            action,
            target,
            params,
            reason,
        })
    }

    /// Computes the canonical, length-prefixed, domain-separated BLAKE3 digest of this proposal.
    ///
    /// Mutating any byte of `action`, `target`, `reason`, or any key/value in `params` changes
    /// this digest completely, invalidating any prior approval.
    pub fn proposal_hash(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(PROPOSAL_HASH_DOMAIN);
        hash_len_prefixed(&mut hasher, self.action.as_str().as_bytes());
        hash_len_prefixed(&mut hasher, self.target.as_bytes());
        hash_len_prefixed(&mut hasher, self.reason.as_bytes());
        hasher.update(&(self.params.len() as u64).to_le_bytes());
        for (k, v) in &self.params {
            hash_len_prefixed(&mut hasher, k.as_bytes());
            hash_len_prefixed(&mut hasher, v.as_bytes());
        }
        *hasher.finalize().as_bytes()
    }

    /// Lowercase 64-character hex encoding of [`Self::proposal_hash`].
    pub fn proposal_hash_hex(&self) -> String {
        hex_encode(&self.proposal_hash())
    }
}

fn hash_len_prefixed(hasher: &mut blake3::Hasher, data: &[u8]) {
    hasher.update(&(data.len() as u64).to_le_bytes());
    hasher.update(data);
}

/// Cryptographically bound approval record from one distinct approver.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalSignature {
    pub approver_canonical_id: String,
    pub approver_display_name: String,
    pub approver_role: u8,
    pub approver_interface: AdminInterface,
    pub approver_session_fingerprint: Option<String>,
    pub approver_credential_fingerprint: Option<[u8; 32]>,
    pub approved_hash: [u8; 32],
    pub approved_unix_secs: u64,
    pub note: String,
}

/// Lifecycle state machine of an approval proposal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApprovalState {
    Pending,
    Approved,
    Executing {
        started_unix_secs: u64,
        executor_canonical_id: String,
        claim_nonce: [u8; 16],
    },
    Executed {
        executed_unix_secs: u64,
        executor_canonical_id: String,
        result_summary: String,
    },
    ExecutionFailed {
        failed_unix_secs: u64,
        executor_canonical_id: String,
        error: String,
    },
    Denied {
        denied_unix_secs: u64,
        denier_canonical_id: String,
        reason: String,
    },
    Cancelled {
        cancelled_unix_secs: u64,
        canceller_canonical_id: String,
        reason: String,
    },
    Expired {
        expired_unix_secs: u64,
    },
}

impl ApprovalState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Executing { .. } => "executing",
            Self::Executed { .. } => "executed",
            Self::ExecutionFailed { .. } => "execution_failed",
            Self::Denied { .. } => "denied",
            Self::Cancelled { .. } => "cancelled",
            Self::Expired { .. } => "expired",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Approved | Self::Executing { .. }
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Executed { .. }
                | Self::ExecutionFailed { .. }
                | Self::Denied { .. }
                | Self::Cancelled { .. }
                | Self::Expired { .. }
        )
    }
}

/// Full proposal record stored in the approval queue/history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalRecord {
    pub id: String,
    pub spec: ApprovalProposalSpec,
    pub proposal_hash: [u8; 32],
    pub proposal_hash_hex: String,
    pub requester_canonical_id: String,
    pub requester_display_name: String,
    pub requester_role: u8,
    pub requester_interface: AdminInterface,
    pub requester_session_fingerprint: Option<String>,
    pub requester_credential_fingerprint: Option<[u8; 32]>,
    pub created_unix_secs: u64,
    pub expires_unix_secs: u64,
    pub required_approvals: u8,
    pub required_approver_role: u8,
    pub require_distinct_interfaces: bool,
    pub approvals: Vec<ApprovalSignature>,
    pub state: ApprovalState,
}

impl ApprovalRecord {
    /// Serializes a public (secret-free) view of this proposal as JSON for UI/API consumers.
    pub fn to_json(&self) -> String {
        let params: Vec<String> = self
            .spec
            .params
            .iter()
            .map(|(k, v)| {
                let safe_val = if is_sensitive_param_key(k) {
                    "[REDACTED]".to_owned()
                } else {
                    redact_secrets(v)
                };
                format!(r#""{}":"{}""#, escape_json(k), escape_json(&safe_val))
            })
            .collect();
        let approvals: Vec<String> = self
            .approvals
            .iter()
            .map(|a| {
                format!(
                    r#"{{"approver":"{}","role":{},"interface":"{}","approved_unix_secs":{},"note":"{}"}}"#,
                    escape_json(&a.approver_display_name),
                    a.approver_role,
                    a.approver_interface.as_str(),
                    a.approved_unix_secs,
                    escape_json(&redact_secrets(&a.note)),
                )
            })
            .collect();
        let state_detail = match &self.state {
            ApprovalState::Pending => format!(
                "Awaiting {} distinct approval(s) from role >= {}",
                self.required_approvals
                    .saturating_sub(self.approvals.len() as u8),
                self.required_approver_role
            ),
            ApprovalState::Approved => "Approved and ready for single-use execution".to_owned(),
            ApprovalState::Executing {
                executor_canonical_id,
                ..
            } => format!("Executing by {executor_canonical_id}"),
            ApprovalState::Executed {
                executor_canonical_id,
                result_summary,
                ..
            } => format!("Executed by {executor_canonical_id}: {result_summary}"),
            ApprovalState::ExecutionFailed {
                executor_canonical_id,
                error,
                ..
            } => format!("Execution failed ({executor_canonical_id}): {error}"),
            ApprovalState::Denied {
                denier_canonical_id,
                reason,
                ..
            } => format!("Denied by {denier_canonical_id}: {reason}"),
            ApprovalState::Cancelled {
                canceller_canonical_id,
                reason,
                ..
            } => format!("Cancelled by {canceller_canonical_id}: {reason}"),
            ApprovalState::Expired { .. } => "Proposal expired before execution".to_owned(),
        };
        format!(
            r#"{{"id":"{}","action":"{}","target":"{}","reason":"{}","params":{{{}}},"proposal_hash":"{}","requester":"{}","requester_role":{},"requester_interface":"{}","created_unix_secs":{},"expires_unix_secs":{},"required_approvals":{},"required_approver_role":{},"require_distinct_interfaces":{},"approvals":[{}],"state":"{}","feedback":"{}"}}"#,
            escape_json(&self.id),
            escape_json(self.spec.action.as_str()),
            escape_json(&redact_secrets(&self.spec.target)),
            escape_json(&redact_secrets(&self.spec.reason)),
            params.join(","),
            self.proposal_hash_hex,
            escape_json(&self.requester_display_name),
            self.requester_role,
            self.requester_interface.as_str(),
            self.created_unix_secs,
            self.expires_unix_secs,
            self.required_approvals,
            self.required_approver_role,
            self.require_distinct_interfaces,
            approvals.join(","),
            self.state.label(),
            escape_json(&redact_secrets(&state_detail)),
        )
    }
}

/// Exclusive single-use execution token returned by [`ApprovalManager::claim_for_execution`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionClaim {
    pub proposal_id: String,
    pub claim_nonce: [u8; 16],
    pub executor_canonical_id: String,
    pub proposal_hash_hex: String,
}

/// Summary returned upon successful single-use execution of an approved proposal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionReceipt {
    pub proposal_id: String,
    pub proposal_hash_hex: String,
    pub executed_unix_secs: u64,
    pub execution_output: String,
}

/// Result of gating an administrative operation through [`ApprovalManager::gate_action`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GateOutcome {
    /// Policy is disabled or does not require approval for this action/interface: run directly.
    ExecuteDirectly,
    /// Action requires two-person approval: proposal has been created in `Pending` state.
    ApprovalRequired(Box<ApprovalRecord>),
    /// Supplied `approval_id` was valid, verified, and atomically claimed (`Executing`).
    ExecuteApproved(ExecutionClaim),
}

/// Immutable audit event produced for every dual-control action and security denial.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalAuditEvent {
    pub unix_secs: u64,
    pub actor: String,
    pub interface: String,
    pub action: String,
    pub target: String,
    pub detail: String,
}

impl ApprovalAuditEvent {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"unix_secs":{},"actor":"{}","interface":"{}","action":"{}","target":"{}","detail":"{}"}}"#,
            self.unix_secs,
            escape_json(&self.actor),
            escape_json(&self.interface),
            escape_json(&self.action),
            escape_json(&redact_secrets(&self.target)),
            escape_json(&redact_secrets(&self.detail)),
        )
    }
}

/// Typed security and workflow errors returned by [`ApprovalManager`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApprovalError {
    InvalidActor,
    InvalidSpec(String),
    QueueFull,
    NotFound,
    NotPending,
    NotApproved,
    Expired,
    SelfApprovalForbidden,
    DuplicateApprover,
    DistinctInterfaceRequired,
    InsufficientRole { required: u8, actual: u8 },
    ProposalHashMismatch,
    ExecutionInProgress,
    AlreadyExecuted,
    AlreadyFailed,
    InvalidClaim,
    Forbidden,
    ExecutionFailed(String),
    EntropyUnavailable,
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidActor => write!(
                f,
                "a verified, non-generic canonical admin identity is required for dual control"
            ),
            Self::InvalidSpec(msg) => write!(f, "invalid approval specification: {msg}"),
            Self::QueueFull => write!(f, "pending approval queue is full"),
            Self::NotFound => write!(f, "approval proposal not found"),
            Self::NotPending => write!(f, "proposal is no longer pending"),
            Self::NotApproved => write!(f, "proposal has not been approved"),
            Self::Expired => write!(f, "approval proposal has expired"),
            Self::SelfApprovalForbidden => write!(
                f,
                "self-approval is forbidden: a distinct canonical admin identity must approve"
            ),
            Self::DuplicateApprover => write!(f, "admin has already approved this proposal"),
            Self::DistinctInterfaceRequired => write!(
                f,
                "policy requires approval from a distinct administrative interface"
            ),
            Self::InsufficientRole { required, actual } => write!(
                f,
                "approver role tier {actual} is below required tier {required}"
            ),
            Self::ProposalHashMismatch => write!(
                f,
                "proposal cryptographic hash mismatch: proposal parameters changed or do not match approval"
            ),
            Self::ExecutionInProgress => {
                write!(f, "proposal is already executing concurrently")
            }
            Self::AlreadyExecuted => write!(f, "proposal has already been executed"),
            Self::AlreadyFailed => write!(
                f,
                "proposal previously failed execution and cannot be replayed; create a new proposal"
            ),
            Self::InvalidClaim => write!(f, "invalid or stale execution claim nonce"),
            Self::Forbidden => write!(f, "forbidden: insufficient privilege for this operation"),
            Self::ExecutionFailed(err) => write!(f, "approved action execution failed: {err}"),
            Self::EntropyUnavailable => write!(f, "system CSPRNG entropy unavailable"),
        }
    }
}

impl std::error::Error for ApprovalError {}

/// Stateful engine managing two-person admin approval policies, pending queues,
/// identity aliasing, cryptographic hash verification, and audit history.
pub struct ApprovalManager {
    policy: ApprovalPolicyConfig,
    /// Optional alias table mapping secondary identities (e.g. `cta:<hex>` or RCON username)
    /// to a canonical person identifier so the same person cannot self-approve across interfaces.
    identity_aliases: BTreeMap<String, String>,
    proposals: BTreeMap<String, ApprovalRecord>,
    insertion_order: VecDeque<String>,
    audit: VecDeque<ApprovalAuditEvent>,
}

impl Default for ApprovalManager {
    fn default() -> Self {
        Self::new(ApprovalPolicyConfig::default())
    }
}

impl ApprovalManager {
    pub fn new(policy: ApprovalPolicyConfig) -> Self {
        Self {
            policy: policy.normalized(),
            identity_aliases: BTreeMap::new(),
            proposals: BTreeMap::new(),
            insertion_order: VecDeque::new(),
            audit: VecDeque::with_capacity(64),
        }
    }

    pub fn policy(&self) -> &ApprovalPolicyConfig {
        &self.policy
    }

    /// Authoritatively loads policy at server bootstrap (e.g. from `server.toml` on disk).
    pub fn bootstrap_policy(&mut self, policy: ApprovalPolicyConfig) {
        self.policy = policy.normalized();
    }

    /// Registers an alias linking `alias_id` (e.g. `cta:abc...`) to `canonical_person_id`
    /// so the same human operator cannot self-approve across WebPanel and In-Game/RCON identities.
    pub fn register_identity_alias(
        &mut self,
        alias_id: &str,
        canonical_person_id: &str,
    ) -> Result<(), ApprovalError> {
        let alias = normalize_canonical_actor(alias_id)?;
        let canonical = normalize_canonical_actor(canonical_person_id)?;
        self.identity_aliases.insert(alias, canonical);
        Ok(())
    }

    /// Resolves an actor's effective canonical identity through the configured alias table.
    pub fn resolve_canonical_id(&self, actor: &ActorContext) -> String {
        self.resolve_stored_id(&actor.canonical_id)
    }

    /// Resolves any normalized stored canonical ID live through the current alias table
    /// (ensuring aliases registered *after* proposal creation still block self-approval!).
    fn resolve_stored_id(&self, stored_id: &str) -> String {
        let mut current = stored_id;
        // Bounded hop resolution (max 4 hops) prevents alias cycles.
        for _ in 0..4 {
            match self.identity_aliases.get(current) {
                Some(next) if next.as_str() != current => current = next.as_str(),
                _ => break,
            }
        }
        current.to_owned()
    }

    /// Evaluates whether `spec` requested by `actor` can run directly, requires a new approval
    /// proposal, or can be atomically claimed using an existing `approval_id`.
    pub fn gate_action(
        &mut self,
        actor: &ActorContext,
        spec: ApprovalProposalSpec,
        approval_id: Option<&str>,
        now_unix_secs: u64,
    ) -> Result<GateOutcome, ApprovalError> {
        if !self.policy.requires_approval(&spec.action, actor.interface) {
            return Ok(GateOutcome::ExecuteDirectly);
        }
        if let Some(id) = approval_id.map(str::trim).filter(|s| !s.is_empty()) {
            let claim = self.claim_for_execution(id, actor, &spec, now_unix_secs)?;
            return Ok(GateOutcome::ExecuteApproved(claim));
        }
        let rec = self.create_proposal(actor, spec, now_unix_secs)?;
        Ok(GateOutcome::ApprovalRequired(Box::new(rec)))
    }

    /// Requests a runtime update to the dual-control policy.
    ///
    /// - Enabling dual control from a disabled state (or strictly strengthening an active policy)
    ///   succeeds immediately for Superadmin (`role_level >= 4`).
    /// - Disabling or weakening an active policy when `ModifyApprovalPolicy` is protected creates
    ///   a proposal that MUST be approved by a second authorized admin before taking effect.
    pub fn request_policy_update(
        &mut self,
        actor: &ActorContext,
        next_policy: ApprovalPolicyConfig,
        reason: &str,
        now_unix_secs: u64,
    ) -> Result<GateOutcome, ApprovalError> {
        if actor.role_level < 4 {
            return Err(ApprovalError::Forbidden);
        }
        let next_norm = next_policy.normalized();
        let needs_approval = self
            .policy
            .requires_approval(&SensitiveAction::ModifyApprovalPolicy, actor.interface)
            && self.policy.is_weakening_change(&next_norm);

        if !needs_approval {
            let was_enabled = self.policy.enabled;
            self.policy = next_norm;
            self.record_audit(
                now_unix_secs,
                &self.resolve_canonical_id(actor),
                actor.interface,
                "approval_policy_updated",
                "policy",
                &format!(
                    "enabled={}->{} actions={} reason={}",
                    was_enabled,
                    self.policy.enabled,
                    self.policy.required_actions.len(),
                    reason.trim()
                ),
            );
            return Ok(GateOutcome::ExecuteDirectly);
        }

        let spec = ApprovalProposalSpec::new(
            SensitiveAction::ModifyApprovalPolicy,
            "approval_policy",
            next_norm.canonical_params(),
            reason,
        )?;
        let rec = self.create_proposal(actor, spec, now_unix_secs)?;
        Ok(GateOutcome::ApprovalRequired(Box::new(rec)))
    }

    /// Applies a previously approved weakening/disable policy update atomically.
    pub fn apply_approved_policy_update(
        &mut self,
        proposal_id: &str,
        executor: &ActorContext,
        next_policy: ApprovalPolicyConfig,
        reason: &str,
        now_unix_secs: u64,
    ) -> Result<ExecutionReceipt, ApprovalError> {
        if executor.role_level < 4 {
            return Err(ApprovalError::Forbidden);
        }
        let next_norm = next_policy.normalized();
        let spec = ApprovalProposalSpec::new(
            SensitiveAction::ModifyApprovalPolicy,
            "approval_policy",
            next_norm.canonical_params(),
            reason,
        )?;
        let claim = self.claim_for_execution(proposal_id, executor, &spec, now_unix_secs)?;
        let was_enabled = self.policy.enabled;
        self.policy = next_norm;
        let summary = format!("enabled={was_enabled}->{}", self.policy.enabled);
        let receipt = self.complete_execution(claim, Ok(summary.clone()), now_unix_secs)?;
        self.record_audit(
            now_unix_secs,
            &self.resolve_canonical_id(executor),
            executor.interface,
            "approval_policy_updated",
            "policy",
            &format!("proposal={} {}", proposal_id, summary),
        );
        Ok(receipt)
    }

    /// Creates a new `Pending` approval proposal bound to `spec.proposal_hash()`.
    pub fn create_proposal(
        &mut self,
        requester: &ActorContext,
        spec: ApprovalProposalSpec,
        now_unix_secs: u64,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let min_role = spec.action.min_actor_role();
        if requester.role_level < min_role {
            return Err(ApprovalError::InsufficientRole {
                required: min_role,
                actual: requester.role_level,
            });
        }
        self.sweep_expired(now_unix_secs);
        let active_count = self
            .proposals
            .values()
            .filter(|r| r.state.is_active())
            .count();
        if active_count >= self.policy.max_pending_requests {
            return Err(ApprovalError::QueueFull);
        }

        let rule = self.policy.rule_for(&spec.action);
        let ttl = rule.ttl_secs.unwrap_or(self.policy.default_ttl_secs);
        let proposal_hash = spec.proposal_hash();
        let proposal_hash_hex = hex_encode(&proposal_hash);
        let canonical_requester = self.resolve_canonical_id(requester);
        let id = generate_proposal_id()?;

        let rec = ApprovalRecord {
            id: id.clone(),
            spec,
            proposal_hash,
            proposal_hash_hex,
            requester_canonical_id: canonical_requester.clone(),
            requester_display_name: requester.display_name.clone(),
            requester_role: requester.role_level,
            requester_interface: requester.interface,
            requester_session_fingerprint: requester.session_fingerprint.clone(),
            requester_credential_fingerprint: requester.credential_fingerprint,
            created_unix_secs: now_unix_secs,
            expires_unix_secs: now_unix_secs.saturating_add(ttl),
            required_approvals: rule.min_approvals,
            required_approver_role: rule.required_approver_role.max(min_role),
            require_distinct_interfaces: rule.require_distinct_interfaces,
            approvals: Vec::new(),
            state: ApprovalState::Pending,
        };

        let target_for_audit = rec.spec.target.clone();
        let detail_for_audit = format!(
            "id={} action={} hash={} ttl={}s required_approvals={}",
            rec.id,
            rec.spec.action.as_str(),
            &rec.proposal_hash_hex[..16],
            ttl,
            rec.required_approvals
        );
        self.proposals.insert(id.clone(), rec.clone());
        self.insertion_order.push_back(id);
        self.prune_history();
        self.record_audit(
            now_unix_secs,
            &canonical_requester,
            requester.interface,
            "approval_requested",
            &target_for_audit,
            &detail_for_audit,
        );
        Ok(rec)
    }

    /// Amends a `Pending` or `Approved` proposal with a new `spec`, recalculating its
    /// cryptographic hash and **immediately invalidating all prior approvals**.
    pub fn amend_proposal(
        &mut self,
        proposal_id: &str,
        editor: &ActorContext,
        new_spec: ApprovalProposalSpec,
        now_unix_secs: u64,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let editor_canon = self.resolve_canonical_id(editor);
        self.expire_if_due(proposal_id, now_unix_secs);

        let min_role = new_spec.action.min_actor_role();
        if editor.role_level < min_role {
            return Err(ApprovalError::InsufficientRole {
                required: min_role,
                actual: editor.role_level,
            });
        }
        let stored_req_canon = self
            .proposals
            .get(proposal_id)
            .map(|r| self.resolve_stored_id(&r.requester_canonical_id))
            .ok_or(ApprovalError::NotFound)?;

        let rec = self
            .proposals
            .get_mut(proposal_id)
            .ok_or(ApprovalError::NotFound)?;

        if matches!(rec.state, ApprovalState::Expired { .. }) {
            return Err(ApprovalError::Expired);
        }
        if !matches!(rec.state, ApprovalState::Pending | ApprovalState::Approved) {
            return Err(ApprovalError::NotPending);
        }
        if stored_req_canon != editor_canon && editor.role_level < 4 {
            return Err(ApprovalError::Forbidden);
        }

        let invalidated_count = rec.approvals.len();
        let old_hash_prefix = rec.proposal_hash_hex[..16].to_owned();
        let new_hash = new_spec.proposal_hash();
        let new_hash_hex = hex_encode(&new_hash);
        rec.spec = new_spec;
        rec.proposal_hash = new_hash;
        rec.proposal_hash_hex = new_hash_hex;
        rec.approvals.clear();
        rec.state = ApprovalState::Pending;
        let updated = rec.clone();

        self.record_audit(
            now_unix_secs,
            &editor_canon,
            editor.interface,
            "approval_invalidated",
            &updated.spec.target,
            &format!(
                "id={} old_hash={} new_hash={} cleared_approvals={}",
                updated.id,
                old_hash_prefix,
                &updated.proposal_hash_hex[..16],
                invalidated_count
            ),
        );
        Ok(updated)
    }

    /// Approves a `Pending` proposal as a distinct canonical admin identity.
    ///
    /// Enforces:
    /// - Eager expiration check
    /// - Distinct canonical identity (including alias table & `"owner"`/`"superadmin"` collapse)
    /// - Distinct credential fingerprint & session fingerprint (blocks second-session/same-token tricks!)
    /// - Minimum approver RBAC role tier
    /// - Optional distinct interface check
    /// - Constant-time verification of `expected_proposal_hash_hex` when supplied
    pub fn approve_proposal(
        &mut self,
        proposal_id: &str,
        approver: &ActorContext,
        expected_proposal_hash_hex: Option<&str>,
        note: &str,
        now_unix_secs: u64,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let approver_canon = self.resolve_canonical_id(approver);
        self.expire_if_due(proposal_id, now_unix_secs);

        let rec = self
            .proposals
            .get(proposal_id)
            .ok_or(ApprovalError::NotFound)?
            .clone();

        if matches!(rec.state, ApprovalState::Expired { .. }) {
            return Err(ApprovalError::Expired);
        }
        if rec.state != ApprovalState::Pending {
            return Err(ApprovalError::NotPending);
        }

        // 1. Strict 3-layer anti-self-approval check (resolving stored requester live through aliases!).
        let live_requester_canon = self.resolve_stored_id(&rec.requester_canonical_id);
        if is_same_operator(
            &live_requester_canon,
            rec.requester_session_fingerprint.as_deref(),
            rec.requester_credential_fingerprint.as_ref(),
            &approver_canon,
            approver.session_fingerprint.as_deref(),
            approver.credential_fingerprint.as_ref(),
        ) {
            self.record_audit(
                now_unix_secs,
                &approver_canon,
                approver.interface,
                "approval_self_approval_blocked",
                &rec.spec.target,
                &format!(
                    "id={} requester={} attempted_approver={}",
                    rec.id, live_requester_canon, approver_canon
                ),
            );
            return Err(ApprovalError::SelfApprovalForbidden);
        }

        // 2. Duplicate approver check (resolving stored approvers live through aliases!).
        if rec.approvals.iter().any(|existing| {
            let live_existing = self.resolve_stored_id(&existing.approver_canonical_id);
            is_same_operator(
                &live_existing,
                existing.approver_session_fingerprint.as_deref(),
                existing.approver_credential_fingerprint.as_ref(),
                &approver_canon,
                approver.session_fingerprint.as_deref(),
                approver.credential_fingerprint.as_ref(),
            )
        }) {
            return Err(ApprovalError::DuplicateApprover);
        }

        // 3. Approver RBAC role tier check.
        if approver.role_level < rec.required_approver_role {
            return Err(ApprovalError::InsufficientRole {
                required: rec.required_approver_role,
                actual: approver.role_level,
            });
        }

        // 4. Optional distinct interface check.
        if rec.require_distinct_interfaces && approver.interface == rec.requester_interface {
            return Err(ApprovalError::DistinctInterfaceRequired);
        }

        // 5. Cryptographic hash verification (recompute spec hash AND compare expected hash).
        let live_hash = rec.spec.proposal_hash();
        if !ct_eq_32(&live_hash, &rec.proposal_hash) {
            self.record_audit(
                now_unix_secs,
                &approver_canon,
                approver.interface,
                "approval_hash_mismatch",
                &rec.spec.target,
                &format!("id={} internal proposal hash integrity mismatch", rec.id),
            );
            return Err(ApprovalError::ProposalHashMismatch);
        }
        if let Some(expected_hex) = expected_proposal_hash_hex {
            let expected_bytes =
                hex_decode_32(expected_hex.trim()).ok_or(ApprovalError::ProposalHashMismatch)?;
            if !ct_eq_32(&expected_bytes, &rec.proposal_hash) {
                self.record_audit(
                    now_unix_secs,
                    &approver_canon,
                    approver.interface,
                    "approval_hash_mismatch",
                    &rec.spec.target,
                    &format!("id={} approver submitted stale/mismatched hash", rec.id),
                );
                return Err(ApprovalError::ProposalHashMismatch);
            }
        }

        let clean_note = sanitize_note(note, 256);
        let sig = ApprovalSignature {
            approver_canonical_id: approver_canon.clone(),
            approver_display_name: approver.display_name.clone(),
            approver_role: approver.role_level,
            approver_interface: approver.interface,
            approver_session_fingerprint: approver.session_fingerprint.clone(),
            approver_credential_fingerprint: approver.credential_fingerprint,
            approved_hash: rec.proposal_hash,
            approved_unix_secs: now_unix_secs,
            note: clean_note.clone(),
        };

        let target_rec = self
            .proposals
            .get_mut(proposal_id)
            .ok_or(ApprovalError::NotFound)?;
        target_rec.approvals.push(sig);
        if target_rec.approvals.len() >= usize::from(target_rec.required_approvals) {
            target_rec.state = ApprovalState::Approved;
        }
        let updated = target_rec.clone();

        self.record_audit(
            now_unix_secs,
            &approver_canon,
            approver.interface,
            "approval_approved",
            &updated.spec.target,
            &format!(
                "id={} approvals={}/{} state={} hash={} note={}",
                updated.id,
                updated.approvals.len(),
                updated.required_approvals,
                updated.state.label(),
                &updated.proposal_hash_hex[..16],
                clean_note
            ),
        );
        Ok(updated)
    }

    /// Denies (rejects) a `Pending` proposal by a distinct authorized approver.
    pub fn deny_proposal(
        &mut self,
        proposal_id: &str,
        denier: &ActorContext,
        reason: &str,
        now_unix_secs: u64,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let denier_canon = self.resolve_canonical_id(denier);
        self.expire_if_due(proposal_id, now_unix_secs);

        let rec = self
            .proposals
            .get(proposal_id)
            .ok_or(ApprovalError::NotFound)?
            .clone();

        if matches!(rec.state, ApprovalState::Expired { .. }) {
            return Err(ApprovalError::Expired);
        }
        if rec.state != ApprovalState::Pending {
            return Err(ApprovalError::NotPending);
        }
        let live_requester_canon = self.resolve_stored_id(&rec.requester_canonical_id);
        if is_same_operator(
            &live_requester_canon,
            rec.requester_session_fingerprint.as_deref(),
            rec.requester_credential_fingerprint.as_ref(),
            &denier_canon,
            denier.session_fingerprint.as_deref(),
            denier.credential_fingerprint.as_ref(),
        ) {
            return Err(ApprovalError::SelfApprovalForbidden);
        }
        if denier.role_level < rec.required_approver_role {
            return Err(ApprovalError::InsufficientRole {
                required: rec.required_approver_role,
                actual: denier.role_level,
            });
        }

        let clean_reason = sanitize_note(reason, 256);
        let target_rec = self
            .proposals
            .get_mut(proposal_id)
            .ok_or(ApprovalError::NotFound)?;
        target_rec.state = ApprovalState::Denied {
            denied_unix_secs: now_unix_secs,
            denier_canonical_id: denier_canon.clone(),
            reason: clean_reason.clone(),
        };
        let updated = target_rec.clone();

        self.record_audit(
            now_unix_secs,
            &denier_canon,
            denier.interface,
            "approval_denied",
            &updated.spec.target,
            &format!("id={} reason={}", updated.id, clean_reason),
        );
        Ok(updated)
    }

    /// Cancels a `Pending` or `Approved` proposal (permitted for the original requester or Superadmin).
    pub fn cancel_proposal(
        &mut self,
        proposal_id: &str,
        canceller: &ActorContext,
        reason: &str,
        now_unix_secs: u64,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let canceller_canon = self.resolve_canonical_id(canceller);
        self.expire_if_due(proposal_id, now_unix_secs);

        let rec = self
            .proposals
            .get(proposal_id)
            .ok_or(ApprovalError::NotFound)?
            .clone();

        if matches!(rec.state, ApprovalState::Expired { .. }) {
            return Err(ApprovalError::Expired);
        }
        if !matches!(rec.state, ApprovalState::Pending | ApprovalState::Approved) {
            return Err(ApprovalError::NotPending);
        }
        let live_requester_canon = self.resolve_stored_id(&rec.requester_canonical_id);
        if live_requester_canon != canceller_canon && canceller.role_level < 4 {
            return Err(ApprovalError::Forbidden);
        }

        let clean_reason = sanitize_note(reason, 256);
        let target_rec = self
            .proposals
            .get_mut(proposal_id)
            .ok_or(ApprovalError::NotFound)?;
        target_rec.state = ApprovalState::Cancelled {
            cancelled_unix_secs: now_unix_secs,
            canceller_canonical_id: canceller_canon.clone(),
            reason: clean_reason.clone(),
        };
        let updated = target_rec.clone();

        self.record_audit(
            now_unix_secs,
            &canceller_canon,
            canceller.interface,
            "approval_cancelled",
            &updated.spec.target,
            &format!("id={} reason={}", updated.id, clean_reason),
        );
        Ok(updated)
    }

    /// Atomically transitions an `Approved` proposal into `Executing` after verifying:
    /// - Proposal exists and has not expired
    /// - State is strictly `Approved` (blocks duplicate/concurrent execution!)
    /// - Exact cryptographic hash matches `execution_spec` AND every approver signature
    /// - Distinct requester/approver invariant holds across all signatures
    pub fn claim_for_execution(
        &mut self,
        proposal_id: &str,
        executor: &ActorContext,
        execution_spec: &ApprovalProposalSpec,
        now_unix_secs: u64,
    ) -> Result<ExecutionClaim, ApprovalError> {
        let executor_canon = self.resolve_canonical_id(executor);
        self.expire_if_due(proposal_id, now_unix_secs);

        let rec = self
            .proposals
            .get(proposal_id)
            .ok_or(ApprovalError::NotFound)?
            .clone();

        match &rec.state {
            ApprovalState::Approved => {}
            ApprovalState::Pending => return Err(ApprovalError::NotApproved),
            ApprovalState::Executing { .. } => {
                self.record_audit(
                    now_unix_secs,
                    &executor_canon,
                    executor.interface,
                    "approval_duplicate_execution_blocked",
                    &rec.spec.target,
                    &format!("id={} reason=execution_in_progress", rec.id),
                );
                return Err(ApprovalError::ExecutionInProgress);
            }
            ApprovalState::Executed { .. } => {
                self.record_audit(
                    now_unix_secs,
                    &executor_canon,
                    executor.interface,
                    "approval_duplicate_execution_blocked",
                    &rec.spec.target,
                    &format!("id={} reason=already_executed", rec.id),
                );
                return Err(ApprovalError::AlreadyExecuted);
            }
            ApprovalState::ExecutionFailed { .. } => return Err(ApprovalError::AlreadyFailed),
            ApprovalState::Expired { .. } => return Err(ApprovalError::Expired),
            ApprovalState::Denied { .. } | ApprovalState::Cancelled { .. } => {
                return Err(ApprovalError::NotApproved);
            }
        }

        // Verify executor privilege unconditionally against the action's minimum role tier
        // (requester identity must NEVER bypass an action's required privilege level).
        let min_exec_role = rec.spec.action.min_actor_role();
        if executor.role_level < min_exec_role {
            return Err(ApprovalError::InsufficientRole {
                required: min_exec_role,
                actual: executor.role_level,
            });
        }

        // Verify exact cryptographic hash binding, live alias-resolved requester/approver
        // separation, approver role tiers, and pairwise-distinct multi-approver invariant.
        let exec_hash = execution_spec.proposal_hash();
        let all_sigs_valid = ct_eq_32(&exec_hash, &rec.proposal_hash)
            && self.verify_record_approvals(&rec, &exec_hash);
        if !all_sigs_valid {
            self.record_audit(
                now_unix_secs,
                &executor_canon,
                executor.interface,
                "approval_hash_mismatch",
                &rec.spec.target,
                &format!(
                    "id={} execution spec hash {} != approved hash {} or signature invariant violated",
                    rec.id,
                    &hex_encode(&exec_hash)[..16],
                    &rec.proposal_hash_hex[..16]
                ),
            );
            return Err(ApprovalError::ProposalHashMismatch);
        }

        let mut claim_nonce = [0u8; 16];
        getrandom::fill(&mut claim_nonce).map_err(|_| ApprovalError::EntropyUnavailable)?;

        let target_rec = self
            .proposals
            .get_mut(proposal_id)
            .ok_or(ApprovalError::NotFound)?;
        target_rec.state = ApprovalState::Executing {
            started_unix_secs: now_unix_secs,
            executor_canonical_id: executor_canon.clone(),
            claim_nonce,
        };

        self.record_audit(
            now_unix_secs,
            &executor_canon,
            executor.interface,
            "approval_execution_started",
            &rec.spec.target,
            &format!("id={} hash={}", rec.id, &rec.proposal_hash_hex[..16]),
        );

        Ok(ExecutionClaim {
            proposal_id: rec.id,
            claim_nonce,
            executor_canonical_id: executor_canon,
            proposal_hash_hex: rec.proposal_hash_hex,
        })
    }

    /// Finalizes a claimed execution into terminal `Executed` or `ExecutionFailed`.
    pub fn complete_execution(
        &mut self,
        claim: ExecutionClaim,
        outcome: Result<String, String>,
        now_unix_secs: u64,
    ) -> Result<ExecutionReceipt, ApprovalError> {
        let target_rec = self
            .proposals
            .get_mut(&claim.proposal_id)
            .ok_or(ApprovalError::NotFound)?;
        let valid_claim = matches!(
            target_rec.state,
            ApprovalState::Executing { claim_nonce, .. } if ct_eq_16(&claim_nonce, &claim.claim_nonce)
        );
        if !valid_claim {
            return Err(ApprovalError::InvalidClaim);
        }
        let target_str = target_rec.spec.target.clone();
        let iface = target_rec.requester_interface;

        match outcome {
            Ok(summary) => {
                let clean = sanitize_note(&summary, 256);
                target_rec.state = ApprovalState::Executed {
                    executed_unix_secs: now_unix_secs,
                    executor_canonical_id: claim.executor_canonical_id.clone(),
                    result_summary: clean.clone(),
                };
                self.record_audit(
                    now_unix_secs,
                    &claim.executor_canonical_id,
                    iface,
                    "approval_executed",
                    &target_str,
                    &format!("id={} result={}", claim.proposal_id, clean),
                );
                Ok(ExecutionReceipt {
                    proposal_id: claim.proposal_id,
                    proposal_hash_hex: claim.proposal_hash_hex,
                    executed_unix_secs: now_unix_secs,
                    execution_output: clean,
                })
            }
            Err(err) => {
                let clean = sanitize_note(&err, 256);
                target_rec.state = ApprovalState::ExecutionFailed {
                    failed_unix_secs: now_unix_secs,
                    executor_canonical_id: claim.executor_canonical_id.clone(),
                    error: clean.clone(),
                };
                self.record_audit(
                    now_unix_secs,
                    &claim.executor_canonical_id,
                    iface,
                    "approval_execution_failed",
                    &target_str,
                    &format!("id={} error={}", claim.proposal_id, clean),
                );
                Err(ApprovalError::ExecutionFailed(clean))
            }
        }
    }

    /// Expires all `Pending` and `Approved` proposals whose deadline has elapsed.
    pub fn sweep_expired(&mut self, now_unix_secs: u64) -> usize {
        let due_ids: Vec<String> = self
            .proposals
            .iter()
            .filter(|(_, rec)| {
                matches!(rec.state, ApprovalState::Pending | ApprovalState::Approved)
                    && now_unix_secs >= rec.expires_unix_secs
            })
            .map(|(id, _)| id.clone())
            .collect();
        let count = due_ids.len();
        for id in due_ids {
            self.expire_if_due(&id, now_unix_secs);
        }
        count
    }

    fn expire_if_due(&mut self, proposal_id: &str, now_unix_secs: u64) {
        let expired_target = if let Some(rec) = self.proposals.get_mut(proposal_id) {
            if matches!(rec.state, ApprovalState::Pending | ApprovalState::Approved)
                && now_unix_secs >= rec.expires_unix_secs
            {
                rec.state = ApprovalState::Expired {
                    expired_unix_secs: now_unix_secs,
                };
                Some((rec.spec.target.clone(), rec.requester_interface))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((target, iface)) = expired_target {
            self.record_audit(
                now_unix_secs,
                "system",
                iface,
                "approval_expired",
                &target,
                &format!("id={proposal_id} expired at {now_unix_secs}"),
            );
        }
    }

    /// Retrieves a proposal snapshot, applying eager expiration projection.
    pub fn get_proposal(&self, proposal_id: &str, now_unix_secs: u64) -> Option<ApprovalRecord> {
        let mut rec = self.proposals.get(proposal_id)?.clone();
        if matches!(rec.state, ApprovalState::Pending | ApprovalState::Approved)
            && now_unix_secs >= rec.expires_unix_secs
        {
            rec.state = ApprovalState::Expired {
                expired_unix_secs: now_unix_secs,
            };
        }
        Some(rec)
    }

    /// Returns all proposals (newest first), with eager expiration projection.
    pub fn list_proposals(&self, now_unix_secs: u64) -> Vec<ApprovalRecord> {
        self.insertion_order
            .iter()
            .rev()
            .filter_map(|id| self.get_proposal(id, now_unix_secs))
            .collect()
    }

    /// Returns only currently active (`Pending`, `Approved`, `Executing`) proposals.
    pub fn pending_queue(&self, now_unix_secs: u64) -> Vec<ApprovalRecord> {
        self.list_proposals(now_unix_secs)
            .into_iter()
            .filter(|r| r.state.is_active())
            .collect()
    }

    /// Returns the bounded in-memory audit event trail.
    pub fn audit_history(&self) -> &VecDeque<ApprovalAuditEvent> {
        &self.audit
    }

    /// Verifies that all signatures on `rec` satisfy hash binding, approver role, distinct
    /// interface (when required), live alias-resolved non-self-approval, pairwise distinctness,
    /// and meet `rec.required_approvals`.
    fn verify_record_approvals(&self, rec: &ApprovalRecord, expected_hash: &[u8; 32]) -> bool {
        if rec.approvals.len() < usize::from(rec.required_approvals) {
            return false;
        }
        self.verify_signatures_well_formed(rec, expected_hash)
    }

    /// Validates every signature currently present on `rec` (for both Pending and Approved records).
    fn verify_signatures_well_formed(
        &self,
        rec: &ApprovalRecord,
        expected_hash: &[u8; 32],
    ) -> bool {
        let live_requester = self.resolve_stored_id(&rec.requester_canonical_id);
        let mut live_approvers: Vec<(String, Option<&str>, Option<&[u8; 32]>)> =
            Vec::with_capacity(rec.approvals.len());
        for sig in &rec.approvals {
            if !ct_eq_32(&sig.approved_hash, expected_hash) {
                return false;
            }
            if sig.approver_role < rec.required_approver_role {
                return false;
            }
            if rec.require_distinct_interfaces && sig.approver_interface == rec.requester_interface
            {
                return false;
            }
            let live_sig = self.resolve_stored_id(&sig.approver_canonical_id);
            if is_same_operator(
                &live_requester,
                rec.requester_session_fingerprint.as_deref(),
                rec.requester_credential_fingerprint.as_ref(),
                &live_sig,
                sig.approver_session_fingerprint.as_deref(),
                sig.approver_credential_fingerprint.as_ref(),
            ) {
                return false;
            }
            for (prev_id, prev_sess, prev_cred) in &live_approvers {
                if is_same_operator(
                    prev_id,
                    *prev_sess,
                    *prev_cred,
                    &live_sig,
                    sig.approver_session_fingerprint.as_deref(),
                    sig.approver_credential_fingerprint.as_ref(),
                ) {
                    return false;
                }
            }
            live_approvers.push((
                live_sig,
                sig.approver_session_fingerprint.as_deref(),
                sig.approver_credential_fingerprint.as_ref(),
            ));
        }
        true
    }

    fn record_audit(
        &mut self,
        unix_secs: u64,
        actor: &str,
        interface: AdminInterface,
        action: &str,
        target: &str,
        detail: &str,
    ) {
        while self.audit.len() >= MAX_APPROVAL_AUDIT_EVENTS {
            self.audit.pop_front();
        }
        self.audit.push_back(ApprovalAuditEvent {
            unix_secs,
            actor: actor.to_owned(),
            interface: interface.as_str().to_owned(),
            action: action.to_owned(),
            target: redact_secrets(target),
            detail: redact_secrets(detail),
        });
    }

    fn prune_history(&mut self) {
        let max_total = self
            .policy
            .max_pending_requests
            .saturating_add(self.policy.max_history_entries);
        while self.proposals.len() > max_total {
            if let Some(pos) = self.insertion_order.iter().position(|id| {
                self.proposals
                    .get(id)
                    .is_some_and(|r| r.state.is_terminal())
            }) {
                if let Some(old_id) = self.insertion_order.remove(pos) {
                    self.proposals.remove(&old_id);
                }
            } else {
                break;
            }
        }
    }

    /// Atomically persists policy, identity aliases, and proposal records to disk.
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|_| io::Error::other("entropy unavailable for atomic save"))?;
        let tmp_path = path.with_file_name(format!(".approvals-{}.tmp", hex_encode(&nonce)));
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        let write_res = (|| {
            writeln!(file, "{STATE_FILE_HEADER}")?;
            let p = self.policy.normalized();
            let req_actions: Vec<&str> = p
                .required_actions
                .iter()
                .map(SensitiveAction::as_str)
                .collect();
            let ifaces: Vec<&str> = p.enforced_interfaces.iter().map(|i| i.as_str()).collect();
            writeln!(
                file,
                "POLICY\t{}\t{}\t{}\t{}\t{}\t{}",
                p.enabled,
                p.default_ttl_secs,
                p.max_pending_requests,
                p.max_history_entries,
                req_actions.join(","),
                ifaces.join(","),
            )?;
            for (act, rule) in &p.per_action_rules {
                writeln!(
                    file,
                    "RULE\t{}\t{}\t{}\t{}\t{}",
                    act.as_str(),
                    rule.ttl_secs
                        .map_or_else(|| "-".to_owned(), |v| v.to_string()),
                    rule.required_approver_role,
                    rule.min_approvals,
                    rule.require_distinct_interfaces,
                )?;
            }
            for (alias, canon) in &self.identity_aliases {
                writeln!(file, "ALIAS\t{}\t{}", escape_tsv(alias), escape_tsv(canon))?;
            }
            for id in &self.insertion_order {
                let Some(rec) = self.proposals.get(id) else {
                    continue;
                };
                let (state_kind, state_ts, state_actor, state_msg) = match &rec.state {
                    ApprovalState::Pending => ("pending", 0u64, "", ""),
                    ApprovalState::Approved => ("approved", 0u64, "", ""),
                    ApprovalState::Executing {
                        started_unix_secs,
                        executor_canonical_id,
                        ..
                    } => (
                        "executing",
                        *started_unix_secs,
                        executor_canonical_id.as_str(),
                        "",
                    ),
                    ApprovalState::Executed {
                        executed_unix_secs,
                        executor_canonical_id,
                        result_summary,
                    } => (
                        "executed",
                        *executed_unix_secs,
                        executor_canonical_id.as_str(),
                        result_summary.as_str(),
                    ),
                    ApprovalState::ExecutionFailed {
                        failed_unix_secs,
                        executor_canonical_id,
                        error,
                    } => (
                        "execution_failed",
                        *failed_unix_secs,
                        executor_canonical_id.as_str(),
                        error.as_str(),
                    ),
                    ApprovalState::Denied {
                        denied_unix_secs,
                        denier_canonical_id,
                        reason,
                    } => (
                        "denied",
                        *denied_unix_secs,
                        denier_canonical_id.as_str(),
                        reason.as_str(),
                    ),
                    ApprovalState::Cancelled {
                        cancelled_unix_secs,
                        canceller_canonical_id,
                        reason,
                    } => (
                        "cancelled",
                        *cancelled_unix_secs,
                        canceller_canonical_id.as_str(),
                        reason.as_str(),
                    ),
                    ApprovalState::Expired { expired_unix_secs } => {
                        ("expired", *expired_unix_secs, "", "")
                    }
                };
                writeln!(
                    file,
                    "PROPOSAL\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    escape_tsv(&rec.id),
                    escape_tsv(rec.spec.action.as_str()),
                    escape_tsv(&rec.spec.target),
                    escape_tsv(&rec.spec.reason),
                    rec.proposal_hash_hex,
                    escape_tsv(&rec.requester_canonical_id),
                    escape_tsv(&rec.requester_display_name),
                    rec.requester_role,
                    rec.requester_interface.as_str(),
                    escape_tsv(rec.requester_session_fingerprint.as_deref().unwrap_or("")),
                    rec.requester_credential_fingerprint
                        .as_ref()
                        .map_or_else(String::new, |b| hex_encode(b)),
                    rec.created_unix_secs,
                    rec.expires_unix_secs,
                    rec.required_approvals,
                    rec.required_approver_role,
                    rec.require_distinct_interfaces,
                    state_kind,
                    state_ts,
                    escape_tsv(state_actor),
                    escape_tsv(state_msg),
                )?;
                for (k, v) in &rec.spec.params {
                    writeln!(
                        file,
                        "PARAM\t{}\t{}\t{}",
                        escape_tsv(&rec.id),
                        escape_tsv(k),
                        escape_tsv(v)
                    )?;
                }
                for sig in &rec.approvals {
                    writeln!(
                        file,
                        "SIG\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        escape_tsv(&rec.id),
                        escape_tsv(&sig.approver_canonical_id),
                        escape_tsv(&sig.approver_display_name),
                        sig.approver_role,
                        sig.approver_interface.as_str(),
                        escape_tsv(sig.approver_session_fingerprint.as_deref().unwrap_or("")),
                        sig.approver_credential_fingerprint
                            .as_ref()
                            .map_or_else(String::new, |b| hex_encode(b)),
                        hex_encode(&sig.approved_hash),
                        sig.approved_unix_secs,
                        escape_tsv(&sig.note),
                    )?;
                }
            }
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, path)
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_res
    }

    /// Loads persisted policy and proposals safely from disk, refusing symlinks and
    /// transitioning any crashed `Executing` proposals to terminal `ExecutionFailed`.
    pub fn load_from_file(path: &Path, now_unix_secs: u64) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid approvals state file");
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => return Err(invalid()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        }
        let mut text = String::new();
        File::open(path)?
            .take(MAX_STATE_FILE_BYTES + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > MAX_STATE_FILE_BYTES {
            return Err(invalid());
        }
        let mut lines = text.lines();
        if lines.next() != Some(STATE_FILE_HEADER) {
            return Err(invalid());
        }

        let mut mgr = Self::default();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            match cols.first().copied() {
                Some("POLICY") if cols.len() == 7 => {
                    let enabled = cols[1].parse::<bool>().map_err(|_| invalid())?;
                    let default_ttl_secs = cols[2].parse::<u64>().map_err(|_| invalid())?;
                    let max_pending_requests = cols[3].parse::<usize>().map_err(|_| invalid())?;
                    let max_history_entries = cols[4].parse::<usize>().map_err(|_| invalid())?;
                    let mut required_actions = BTreeSet::new();
                    for raw in cols[5].split(',').filter(|s| !s.is_empty()) {
                        required_actions
                            .insert(SensitiveAction::parse(raw).map_err(|_| invalid())?);
                    }
                    let mut enforced_interfaces = BTreeSet::new();
                    for raw in cols[6].split(',').filter(|s| !s.is_empty()) {
                        enforced_interfaces
                            .insert(AdminInterface::parse(raw).map_err(|_| invalid())?);
                    }
                    mgr.policy = ApprovalPolicyConfig {
                        enabled,
                        default_ttl_secs,
                        max_pending_requests,
                        max_history_entries,
                        required_actions,
                        per_action_rules: BTreeMap::new(),
                        enforced_interfaces,
                    }
                    .normalized();
                }
                Some("RULE") if cols.len() == 6 => {
                    let act = SensitiveAction::parse(cols[1]).map_err(|_| invalid())?;
                    let ttl_secs = if cols[2] == "-" {
                        None
                    } else {
                        Some(cols[2].parse::<u64>().map_err(|_| invalid())?)
                    };
                    let required_approver_role = cols[3].parse::<u8>().map_err(|_| invalid())?;
                    let min_approvals = cols[4].parse::<u8>().map_err(|_| invalid())?;
                    let require_distinct_interfaces =
                        cols[5].parse::<bool>().map_err(|_| invalid())?;
                    mgr.policy.per_action_rules.insert(
                        act,
                        ActionApprovalRule {
                            ttl_secs,
                            required_approver_role,
                            min_approvals,
                            require_distinct_interfaces,
                        }
                        .normalized(),
                    );
                }
                Some("ALIAS") if cols.len() == 3 => {
                    let a = unescape_tsv(cols[1]).ok_or_else(invalid)?;
                    let c = unescape_tsv(cols[2]).ok_or_else(invalid)?;
                    mgr.register_identity_alias(&a, &c).map_err(|_| invalid())?;
                }
                Some("PROPOSAL") if cols.len() == 21 => {
                    let id = unescape_tsv(cols[1]).ok_or_else(invalid)?;
                    let action =
                        SensitiveAction::parse(&unescape_tsv(cols[2]).ok_or_else(invalid)?)
                            .map_err(|_| invalid())?;
                    let target = unescape_tsv(cols[3]).ok_or_else(invalid)?;
                    let reason = unescape_tsv(cols[4]).ok_or_else(invalid)?;
                    let proposal_hash = hex_decode_32(cols[5]).ok_or_else(invalid)?;
                    let requester_canonical_id =
                        normalize_canonical_actor(&unescape_tsv(cols[6]).ok_or_else(invalid)?)
                            .map_err(|_| invalid())?;
                    let requester_display_name = unescape_tsv(cols[7]).ok_or_else(invalid)?;
                    let requester_role = cols[8].parse::<u8>().map_err(|_| invalid())?;
                    if !(1..=4).contains(&requester_role)
                        || requester_role < action.min_actor_role()
                    {
                        return Err(invalid());
                    }
                    let requester_interface =
                        AdminInterface::parse(cols[9]).map_err(|_| invalid())?;
                    let sess = unescape_tsv(cols[10]).ok_or_else(invalid)?;
                    let requester_session_fingerprint = (!sess.is_empty()).then_some(sess);
                    let requester_credential_fingerprint = if cols[11].is_empty() {
                        None
                    } else {
                        Some(hex_decode_32(cols[11]).ok_or_else(invalid)?)
                    };
                    let created_unix_secs = cols[12].parse::<u64>().map_err(|_| invalid())?;
                    let expires_unix_secs = cols[13].parse::<u64>().map_err(|_| invalid())?;
                    let required_approvals = cols[14].parse::<u8>().map_err(|_| invalid())?;
                    let required_approver_role = cols[15].parse::<u8>().map_err(|_| invalid())?;
                    if !(1..=5).contains(&required_approvals)
                        || !(2..=4).contains(&required_approver_role)
                    {
                        return Err(invalid());
                    }
                    let require_distinct_interfaces =
                        cols[16].parse::<bool>().map_err(|_| invalid())?;
                    let state_ts = cols[18].parse::<u64>().map_err(|_| invalid())?;
                    let state_actor = unescape_tsv(cols[19]).ok_or_else(invalid)?;
                    let state_msg = unescape_tsv(cols[20]).ok_or_else(invalid)?;
                    let state = match cols[17] {
                        "pending" => ApprovalState::Pending,
                        "approved" => ApprovalState::Approved,
                        // Crash recovery: never leave or replay a proposal that was in-flight!
                        "executing" => ApprovalState::ExecutionFailed {
                            failed_unix_secs: now_unix_secs,
                            executor_canonical_id: state_actor,
                            error: "interrupted by server restart".to_owned(),
                        },
                        "executed" => ApprovalState::Executed {
                            executed_unix_secs: state_ts,
                            executor_canonical_id: state_actor,
                            result_summary: state_msg,
                        },
                        "execution_failed" => ApprovalState::ExecutionFailed {
                            failed_unix_secs: state_ts,
                            executor_canonical_id: state_actor,
                            error: state_msg,
                        },
                        "denied" => ApprovalState::Denied {
                            denied_unix_secs: state_ts,
                            denier_canonical_id: state_actor,
                            reason: state_msg,
                        },
                        "cancelled" => ApprovalState::Cancelled {
                            cancelled_unix_secs: state_ts,
                            canceller_canonical_id: state_actor,
                            reason: state_msg,
                        },
                        "expired" => ApprovalState::Expired {
                            expired_unix_secs: state_ts,
                        },
                        _ => return Err(invalid()),
                    };
                    let spec = ApprovalProposalSpec::new(action, target, BTreeMap::new(), reason)
                        .map_err(|_| invalid())?;
                    let rec = ApprovalRecord {
                        id: id.clone(),
                        spec,
                        proposal_hash,
                        proposal_hash_hex: hex_encode(&proposal_hash),
                        requester_canonical_id,
                        requester_display_name,
                        requester_role,
                        requester_interface,
                        requester_session_fingerprint,
                        requester_credential_fingerprint,
                        created_unix_secs,
                        expires_unix_secs,
                        required_approvals,
                        required_approver_role,
                        require_distinct_interfaces,
                        approvals: Vec::new(),
                        state,
                    };
                    if mgr.proposals.contains_key(&id) {
                        return Err(invalid());
                    }
                    mgr.proposals.insert(id.clone(), rec);
                    mgr.insertion_order.push_back(id);
                }
                Some("PARAM") if cols.len() == 4 => {
                    let id = unescape_tsv(cols[1]).ok_or_else(invalid)?;
                    let k = unescape_tsv(cols[2]).ok_or_else(invalid)?;
                    let v = unescape_tsv(cols[3]).ok_or_else(invalid)?;
                    let rec = mgr.proposals.get_mut(&id).ok_or_else(invalid)?;
                    if rec.spec.params.len() >= MAX_PROPOSAL_PARAMS {
                        return Err(invalid());
                    }
                    rec.spec.params.insert(k, v);
                }
                Some("SIG") if cols.len() == 11 => {
                    let id = unescape_tsv(cols[1]).ok_or_else(invalid)?;
                    let approver_canonical_id =
                        normalize_canonical_actor(&unescape_tsv(cols[2]).ok_or_else(invalid)?)
                            .map_err(|_| invalid())?;
                    let approver_display_name = unescape_tsv(cols[3]).ok_or_else(invalid)?;
                    let approver_role = cols[4].parse::<u8>().map_err(|_| invalid())?;
                    if !(1..=4).contains(&approver_role) {
                        return Err(invalid());
                    }
                    let approver_interface =
                        AdminInterface::parse(cols[5]).map_err(|_| invalid())?;
                    let sess = unescape_tsv(cols[6]).ok_or_else(invalid)?;
                    let approver_session_fingerprint = (!sess.is_empty()).then_some(sess);
                    let approver_credential_fingerprint = if cols[7].is_empty() {
                        None
                    } else {
                        Some(hex_decode_32(cols[7]).ok_or_else(invalid)?)
                    };
                    let approved_hash = hex_decode_32(cols[8]).ok_or_else(invalid)?;
                    let approved_unix_secs = cols[9].parse::<u64>().map_err(|_| invalid())?;
                    let note = unescape_tsv(cols[10]).ok_or_else(invalid)?;
                    let rec = mgr.proposals.get_mut(&id).ok_or_else(invalid)?;
                    rec.approvals.push(ApprovalSignature {
                        approver_canonical_id,
                        approver_display_name,
                        approver_role,
                        approver_interface,
                        approver_session_fingerprint,
                        approver_credential_fingerprint,
                        approved_hash,
                        approved_unix_secs,
                        note,
                    });
                }
                _ => return Err(invalid()),
            }
        }

        // Verify spec validation, cryptographic hash, and signature invariants on every reloaded record!
        for rec in mgr.proposals.values() {
            // Re-validate full spec (including PARAM key/value bounds & control-char rules).
            let validated = ApprovalProposalSpec::new(
                rec.spec.action.clone(),
                rec.spec.target.clone(),
                rec.spec.params.clone(),
                rec.spec.reason.clone(),
            )
            .map_err(|_| invalid())?;
            if validated != rec.spec {
                return Err(invalid());
            }
            let computed = validated.proposal_hash();
            if !ct_eq_32(&computed, &rec.proposal_hash) {
                return Err(invalid());
            }
            if !mgr.verify_signatures_well_formed(rec, &rec.proposal_hash) {
                return Err(invalid());
            }
            if matches!(rec.state, ApprovalState::Approved)
                && !mgr.verify_record_approvals(rec, &rec.proposal_hash)
            {
                return Err(invalid());
            }
        }
        mgr.sweep_expired(now_unix_secs);
        Ok(mgr)
    }
}

/// Thread-safe wrapper around [`ApprovalManager`] providing panic-safe atomic single-execution
/// locking across concurrent threads/requests.
pub struct SharedApprovalManager {
    inner: Mutex<ApprovalManager>,
}

impl SharedApprovalManager {
    pub fn new(manager: ApprovalManager) -> Self {
        Self {
            inner: Mutex::new(manager),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, ApprovalManager> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Executes an approved proposal strictly at-most-once across concurrent callers.
    ///
    /// Releases the internal lock while `executor_fn` runs so long operations never deadlock,
    /// while holding the exclusive `ApprovalState::Executing` state on the proposal record.
    /// If `executor_fn` panics, an RAII drop guard transitions the record to terminal
    /// `ExecutionFailed("executor panicked")` so it can neither hang nor be replayed.
    pub fn execute_approved<F>(
        &self,
        proposal_id: &str,
        executor: &ActorContext,
        execution_spec: &ApprovalProposalSpec,
        now_unix_secs: u64,
        executor_fn: F,
    ) -> Result<ExecutionReceipt, ApprovalError>
    where
        F: FnOnce() -> Result<String, String>,
    {
        let claim = {
            let mut guard = self.lock();
            guard.claim_for_execution(proposal_id, executor, execution_spec, now_unix_secs)?
        };

        let mut panic_guard = ExecutionPanicGuard {
            shared: self,
            claim: Some(claim.clone()),
            now_unix_secs,
        };

        let outcome = executor_fn();

        // Normal completion: disarm panic guard and commit final state atomically.
        panic_guard.claim = None;
        let mut guard = self.lock();
        guard.complete_execution(claim, outcome, now_unix_secs)
    }
}

struct ExecutionPanicGuard<'a> {
    shared: &'a SharedApprovalManager,
    claim: Option<ExecutionClaim>,
    now_unix_secs: u64,
}

impl Drop for ExecutionPanicGuard<'_> {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            let mut guard = self.shared.lock();
            let _ = guard.complete_execution(
                claim,
                Err("executor panicked during execution".to_owned()),
                self.now_unix_secs,
            );
        }
    }
}

/// 3-layer identity equivalence check preventing self-approval across sessions, tokens, or aliases.
fn is_same_operator(
    canon_a: &str,
    sess_a: Option<&str>,
    cred_a: Option<&[u8; 32]>,
    canon_b: &str,
    sess_b: Option<&str>,
    cred_b: Option<&[u8; 32]>,
) -> bool {
    if canon_a == canon_b {
        return true;
    }
    if let (Some(ca), Some(cb)) = (cred_a, cred_b)
        && ct_eq_32(ca, cb)
    {
        return true;
    }
    if let (Some(sa), Some(sb)) = (sess_a, sess_b)
        && sa == sb
    {
        return true;
    }
    false
}

fn generate_proposal_id() -> Result<String, ApprovalError> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|_| ApprovalError::EntropyUnavailable)?;
    Ok(format!("apr_{}", hex_encode(&raw)))
}

fn sanitize_note(raw: &str, max_len: usize) -> String {
    let trimmed = raw.trim();
    let mut out = String::with_capacity(trimmed.len().min(max_len));
    for ch in trimmed.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > max_len {
            break;
        }
        out.push(ch);
    }
    out
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[inline]
fn ct_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn escape_json(s: &str) -> String {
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

fn escape_tsv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_tsv(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                '\\' => out.push('\\'),
                't' => out.push('\t'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                _ => return None,
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Returns `true` if a proposal parameter key represents a secret/credential whose value MUST
/// unconditionally serialize as `"[REDACTED]"` in API/UI JSON output (except safe non-secret
/// metadata keys ending in `_blake3`, `_hash`, `_sha256`, `_ref`, `_fp`, `_id`, `_digest`).
pub fn is_sensitive_param_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    const SAFE_SUFFIXES: &[&str] = &[
        "_blake3", "_hash", "_sha256", "_ref", "_fp", "_id", "_digest",
    ];
    if SAFE_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return false;
    }
    const SENSITIVE_PARTS: &[&str] = &[
        "token",
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "webhook",
        "credential",
        "authorization",
        "cookie",
        "session",
        "private_key",
        "bearer",
    ];
    SENSITIVE_PARTS.iter().any(|p| lower.contains(p))
}

/// Constant-time comparison between a 32-byte digest and a 64-char hex string.
pub(crate) fn ct_eq_hex_32(expected: &[u8; 32], hex_candidate: &str) -> bool {
    hex_decode_32(hex_candidate.trim()).is_some_and(|cand| ct_eq_32(expected, &cand))
}

/// Redacts common secret key/value pairs and bearer tokens before emitting audit or UI detail.
pub fn redact_secrets(input: &str) -> String {
    const KEYS: &[&str] = &[
        "admin_api_token",
        "admin_token",
        "rcon_password",
        "authorization",
        "cta_session",
        "api_key",
        "password",
        "secret",
        "token",
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &input[i..];
        if rest.len() >= 7 && rest.is_char_boundary(7) && rest[..7].eq_ignore_ascii_case("bearer ")
        {
            out.push_str(&rest[..7]);
            i += 7;
            i = skip_secret_val(bytes, i, &mut out);
            continue;
        }
        let mut hit = None;
        for &k in KEYS {
            if rest.len() >= k.len()
                && rest.is_char_boundary(k.len())
                && rest[..k.len()].eq_ignore_ascii_case(k)
            {
                let mut probe = i + k.len();
                if probe < bytes.len() && matches!(bytes[probe], b'"' | b'\'') {
                    probe += 1;
                }
                while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
                    probe += 1;
                }
                if probe < bytes.len() && matches!(bytes[probe], b'=' | b':') {
                    hit = Some(probe + 1);
                    break;
                }
            }
        }
        if let Some(after) = hit {
            out.push_str(&input[i..after]);
            i = skip_secret_val(bytes, after, &mut out);
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn skip_secret_val(bytes: &[u8], mut i: usize, out: &mut String) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'"' | b'\'') {
        out.push(bytes[i] as char);
        i += 1;
    }
    let start = i;
    while i < bytes.len()
        && !matches!(
            bytes[i],
            b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'"' | b'\'' | b')' | b'}' | b'&'
        )
    {
        i += 1;
    }
    if i > start {
        out.push_str("[REDACTED]");
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_capacity_and_secret_redaction_work() {
        let mut policy = ApprovalPolicyConfig::default_enabled();
        policy.max_pending_requests = 2;
        policy.default_ttl_secs = 60;
        let mut mgr = ApprovalManager::new(policy);
        let alice = ActorContext::new("alice", 4, AdminInterface::WebPanel, None, None).unwrap();

        let mk = |n: usize| {
            ApprovalProposalSpec::new(
                SensitiveAction::ConsoleCommand,
                format!("cmd-{n}"),
                BTreeMap::from([(
                    "command".to_owned(),
                    "rcon_password=supersecret123".to_owned(),
                )]),
                "token=mysecretvalue",
            )
            .unwrap()
        };

        let p1 = mgr.create_proposal(&alice, mk(1), 1_000).unwrap();
        let _p2 = mgr.create_proposal(&alice, mk(2), 1_001).unwrap();
        assert_eq!(
            mgr.create_proposal(&alice, mk(3), 1_002),
            Err(ApprovalError::QueueFull)
        );

        // After TTL expires, sweeping automatically frees capacity.
        let p3 = mgr.create_proposal(&alice, mk(3), 1_065).unwrap();
        assert_eq!(p3.state, ApprovalState::Pending);

        // Secrets must be redacted in JSON output.
        let json = p1.to_json();
        assert!(!json.contains("supersecret123"));
        assert!(!json.contains("mysecretvalue"));
        assert!(json.contains("[REDACTED]"));
    }
}

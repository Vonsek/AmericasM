//! WebPanel HTTP routes and dual-control state engine for F18 (Two-Person Admin Approval)
//! and F20 (Temporary Staff Permissions).
//!
//! Security & CSP guarantees:
//! - `#![forbid(unsafe_code)]`, zero new external dependencies.
//! - Uses the exact same domain-separated BLAKE3 proposal hash (`americasm-f18-approval-v1\0`)
//!   as `americasm-server::admin_approval`.
//! - Blocks self-approval across distinct `cta_session` cookies, Bearer-vs-cookie credentials,
//!   `"owner"`/`"superadmin"` aliases, and operator alias mappings.
//! - Serves `/authz_features.js` under `STRICT_CSP_HEADER` (`default-src 'self'`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::audit::{AuditBuffer, redact_secrets};
use crate::auth::{AdminIdentity, AdminRole, ct_eq_32, hash_token};
use crate::http::{
    build_http_response, build_json_response, escape_json_str, parse_json_bool, parse_json_str,
    parse_json_u64,
};

/// Embedded strict-CSP UI controller (`GET /authz_features.js`).
pub const AUTHZ_FEATURES_JS: &str = include_str!("../web/authz_features.js");

/// Domain separator shared 1:1 with `americasm-server::admin_approval`.
pub const PROPOSAL_HASH_DOMAIN: &[u8] = b"americasm-f18-approval-v1\0";

// Local approval executors return text errors. Preserve moderation conflicts across this boundary.
pub(crate) const MODERATION_CONFLICT: &str = "upstream moderation HTTP 409";

const MIN_TTL_SECS: u64 = 30;
const DEFAULT_TTL_SECS: u64 = 900;
const MAX_TTL_SECS: u64 = 86_400;
const MAX_PENDING_PROPOSALS: usize = 128;
const MAX_HISTORY_PROPOSALS: usize = 512;
const MAX_AUDIT_EVENTS: usize = 512;
const MAX_TEMP_GRANT_DURATION_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_ACTIVE_TEMP_GRANTS: usize = 256;
const MAX_STORED_TEMP_GRANTS: usize = 1024;

const ALLOWED_INTERFACES: &[&str] = &["webpanel", "admin_http", "rcon", "ingame_admin"];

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

/// Returns the required [`AdminRole`] for an F18/F20 WebPanel route, or `None` if not handled here.
pub fn required_role_for_authz_route(method: &str, path: &str) -> Option<AdminRole> {
    match (method, path) {
        (
            "GET",
            "/api/approvals/policy" | "/api/temp-permissions",
        )
        | ("POST", "/api/temp-permissions/check") => Some(AdminRole::Viewer),
        ("GET", "/api/approvals")
        | (
            "POST",
            "/api/approvals/propose"
            | "/api/approvals/approve"
            | "/api/approvals/deny"
            | "/api/approvals/cancel"
            | "/api/approvals/amend"
            | "/api/approvals/execute",
        ) => Some(AdminRole::Moderator),
        (
            "GET",
            "/api/approvals/audit" | "/api/temp-permissions/audit",
        )
        | (
            "POST",
            "/api/temp-permissions/grant" | "/api/temp-permissions/revoke",
        ) => Some(AdminRole::Admin),
        ("POST", "/api/approvals/policy") => Some(AdminRole::Superadmin),
        _ => None,
    }
}

/// Returns `true` for governance & account-management routes that MUST ALWAYS check the
/// caller's PERMANENT [`AdminRole`] (never a temporary F20 elevated shift role).
pub fn is_permanent_only_governance_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        (
            "POST",
            "/api/admins"
                | "/api/admins/delete"
                | "/api/console"
                | "/api/approvals/policy"
                | "/api/temp-permissions/grant"
                | "/api/temp-permissions/revoke"
        ) | ("GET", "/api/temp-permissions/audit")
    )
}

/// Ban duration threshold (`30 days`) at or above which timed bans are gated as `ban_permanent`.
pub const LONG_BAN_APPROVAL_THRESHOLD_MINUTES: u64 = 43_200;

/// Returns `true` if `action` is a Superadmin-only F18 action requiring permanent `Superadmin` rank.
pub fn is_superadmin_approval_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "console_command"
            | "console"
            | "modify_approval_policy"
            | "approval_policy"
            | "modify_admin_account"
            | "admin_account"
            | "modify_permissions"
            | "permissions"
    )
}

/// Returns `true` if a proposal parameter key represents a secret/credential whose value MUST
/// unconditionally serialize as `"[REDACTED]"` (except safe hash/ref metadata suffixes).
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

/// Maps a privileged WebPanel mutation route to its canonical F18 dual-approval action name.
pub fn required_approval_action_for_route(
    method: &str,
    path: &str,
    body: &str,
) -> Option<&'static str> {
    if method != "POST" {
        return None;
    }
    match path {
        "/api/ban" => {
            // Permanent bans (no finite `minutes` OR duration >= 30 days) map to `ban_permanent`.
            let short_timed = parse_json_u64(body, "minutes")
                .is_some_and(|m| m > 0 && m < LONG_BAN_APPROVAL_THRESHOLD_MINUTES);
            if short_timed {
                None
            } else {
                Some("ban_permanent")
            }
        }
        "/api/unban" => Some("unban"),
        "/api/resource/stop" => Some("stop_resource"),
        "/api/console" => Some("console_command"),
        "/api/whitelist"
        | "/api/whitelist/applications/config"
        | "/api/whitelist/applications/delete"
        | "/api/whitelist/applications/purge" => Some("modify_whitelist"),
        "/api/whitelist/applications/review" => {
            let admits = parse_json_str(body, "decision").is_some_and(|d| {
                matches!(
                    d.trim().to_ascii_lowercase().as_str(),
                    "accept" | "accepted" | "approve" | "approved"
                )
            });
            admits.then_some("modify_whitelist")
        }
        "/api/switches"
        | "/api/world"
        | "/api/preset"
        | "/api/supervisor"
        | "/api/loading-screen"
        | "/api/rules/config"
        | "/api/rules/publish"
        | "/api/ops/resource-config/apply"
        | "/api/ops/resource-config/reset"
        | "/api/ops/resource-config/rollback" => Some("modify_server_policy"),
        "/api/admins" | "/api/admins/delete" => Some("modify_admin_account"),
        "/api/backup" => Some("trigger_backup"),
        "/api/schedule" => Some("schedule_restart"),
        _ => None,
    }
}

/// Serves `/authz_features.js` with strict CSP (`default-src 'self'`).
pub fn serve_authz_features_js() -> Vec<u8> {
    build_http_response(
        200,
        "application/javascript; charset=utf-8",
        AUTHZ_FEATURES_JS,
        &[],
    )
}

/// Canonical WebPanel actor fingerprint (never stores raw Bearer tokens or session cookies).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebActorFingerprint {
    pub canonical_id: String,
    pub display_name: String,
    pub role: AdminRole,
    pub interface: String,
    pub session_fingerprint: Option<String>,
    pub credential_fingerprint: Option<[u8; 32]>,
}

impl WebActorFingerprint {
    pub fn from_webpanel(
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
    ) -> Result<Self, &'static str> {
        let canonical_id = normalize_actor(&identity.username)?;
        let session_fingerprint = session_cookie
            .filter(|s| !s.is_empty())
            .map(|s| hex_encode(&hash_token(s)));
        let credential_fingerprint = bearer
            .filter(|t| !t.is_empty())
            .map(hash_token);
        Ok(Self {
            canonical_id,
            display_name: identity.username.trim().to_owned(),
            role: identity.role,
            interface: "webpanel".to_owned(),
            session_fingerprint,
            credential_fingerprint,
        })
    }
}

/// Server-owner opt-in policy for WebPanel dual-control routes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PanelApprovalPolicy {
    pub enabled: bool,
    pub default_ttl_secs: u64,
    pub required_actions: BTreeSet<String>,
    pub enforced_interfaces: BTreeSet<String>,
}

impl Default for PanelApprovalPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            default_ttl_secs: DEFAULT_TTL_SECS,
            required_actions: default_sensitive_actions(),
            enforced_interfaces: ALLOWED_INTERFACES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

impl PanelApprovalPolicy {
    pub fn normalized(&self) -> Self {
        let enforced_interfaces = if self.enforced_interfaces.is_empty() {
            ALLOWED_INTERFACES
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        } else {
            self.enforced_interfaces.clone()
        };
        Self {
            enabled: self.enabled,
            default_ttl_secs: self.default_ttl_secs.clamp(MIN_TTL_SECS, MAX_TTL_SECS),
            required_actions: self.required_actions.clone(),
            enforced_interfaces,
        }
    }

    pub fn requires_approval(&self, action: &str, interface: &str) -> bool {
        self.enabled
            && self.enforced_interfaces.contains(interface)
            && self.required_actions.contains(action)
    }

    pub fn is_weakening(&self, next: &Self) -> bool {
        if !self.enabled {
            return false;
        }
        !next.enabled
            || !self.required_actions.is_subset(&next.required_actions)
            || !self.enforced_interfaces.is_subset(&next.enforced_interfaces)
    }

    pub fn canonical_params(&self) -> BTreeMap<String, String> {
        let norm = self.normalized();
        let mut map = BTreeMap::new();
        map.insert("enabled".to_owned(), norm.enabled.to_string());
        map.insert(
            "default_ttl_secs".to_owned(),
            norm.default_ttl_secs.to_string(),
        );
        let actions: Vec<&str> = norm.required_actions.iter().map(String::as_str).collect();
        map.insert("required_actions".to_owned(), actions.join(","));
        let ifaces: Vec<&str> = norm
            .enforced_interfaces
            .iter()
            .map(String::as_str)
            .collect();
        map.insert("enforced_interfaces".to_owned(), ifaces.join(","));
        map
    }

    pub fn to_json(&self) -> String {
        let norm = self.normalized();
        let actions: Vec<String> = norm
            .required_actions
            .iter()
            .map(|a| format!(r#""{}""#, escape_json_str(a)))
            .collect();
        let ifaces: Vec<String> = norm
            .enforced_interfaces
            .iter()
            .map(|i| format!(r#""{}""#, escape_json_str(i)))
            .collect();
        format!(
            r#"{{"enabled":{},"default_ttl_secs":{},"required_actions":[{}],"enforced_interfaces":[{}]}}"#,
            norm.enabled,
            norm.default_ttl_secs,
            actions.join(","),
            ifaces.join(","),
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PanelProposalState {
    Pending,
    Approved,
    Executing { executor: String },
    Executed { executor: String, summary: String },
    ExecutionFailed { executor: String, error: String },
    Denied { denier: String, reason: String },
    Cancelled { canceller: String, reason: String },
    Expired,
}

impl PanelProposalState {
    fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Executing { .. } => "executing",
            Self::Executed { .. } => "executed",
            Self::ExecutionFailed { .. } => "execution_failed",
            Self::Denied { .. } => "denied",
            Self::Cancelled { .. } => "cancelled",
            Self::Expired => "expired",
        }
    }

    fn is_active(&self) -> bool {
        matches!(self, Self::Pending | Self::Approved | Self::Executing { .. })
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Executed { .. }
                | Self::ExecutionFailed { .. }
                | Self::Denied { .. }
                | Self::Cancelled { .. }
                | Self::Expired
        )
    }
}

#[derive(Clone, Debug)]
struct PanelApprovalSig {
    approver_canonical_id: String,
    approver_display: String,
    approver_role: AdminRole,
    approver_interface: String,
    session_fingerprint: Option<String>,
    credential_fingerprint: Option<[u8; 32]>,
    approved_hash: [u8; 32],
    approved_unix_secs: u64,
    note: String,
}

#[derive(Clone, Debug)]
struct PanelProposal {
    id: String,
    action: String,
    target: String,
    reason: String,
    params: BTreeMap<String, String>,
    proposal_hash: [u8; 32],
    proposal_hash_hex: String,
    requester_canonical_id: String,
    requester_display: String,
    requester_role: AdminRole,
    requester_interface: String,
    requester_session_fingerprint: Option<String>,
    requester_credential_fingerprint: Option<[u8; 32]>,
    created_unix_secs: u64,
    expires_unix_secs: u64,
    required_approvals: u8,
    required_approver_role: AdminRole,
    approvals: Vec<PanelApprovalSig>,
    state: PanelProposalState,
    pending_policy_update: Option<PanelApprovalPolicy>,
}

impl PanelProposal {
    fn to_json(&self) -> String {
        let params: Vec<String> = self
            .params
            .iter()
            .map(|(k, v)| {
                let safe_val = if is_sensitive_param_key(k) {
                    "[REDACTED]".to_owned()
                } else {
                    redact_secrets(v)
                };
                format!(
                    r#""{}":"{}""#,
                    escape_json_str(k),
                    escape_json_str(&safe_val)
                )
            })
            .collect();
        let approvals: Vec<String> = self
            .approvals
            .iter()
            .map(|a| {
                format!(
                    r#"{{"approver":"{}","role":"{}","interface":"{}","approved_unix_secs":{},"note":"{}"}}"#,
                    escape_json_str(&a.approver_display),
                    a.approver_role.as_str(),
                    escape_json_str(&a.approver_interface),
                    a.approved_unix_secs,
                    escape_json_str(&redact_secrets(&a.note)),
                )
            })
            .collect();
        let feedback = match &self.state {
            PanelProposalState::Pending => format!(
                "Awaiting {} distinct approval(s) from role >= {}",
                self.required_approvals
                    .saturating_sub(self.approvals.len() as u8),
                self.required_approver_role.as_str()
            ),
            PanelProposalState::Approved => {
                "Approved and ready for single-use execution".to_owned()
            }
            PanelProposalState::Executing { executor } => format!("Executing by {executor}"),
            PanelProposalState::Executed { executor, summary } => {
                format!("Executed by {executor}: {summary}")
            }
            PanelProposalState::ExecutionFailed { executor, error } => {
                format!("Execution failed ({executor}): {error}")
            }
            PanelProposalState::Denied { denier, reason } => {
                format!("Denied by {denier}: {reason}")
            }
            PanelProposalState::Cancelled { canceller, reason } => {
                format!("Cancelled by {canceller}: {reason}")
            }
            PanelProposalState::Expired => "Expired before execution".to_owned(),
        };
        format!(
            r#"{{"id":"{}","action":"{}","target":"{}","reason":"{}","params":{{{}}},"proposal_hash":"{}","requester":"{}","requester_role":"{}","requester_interface":"{}","created_unix_secs":{},"expires_unix_secs":{},"required_approvals":{},"required_approver_role":"{}","approvals":[{}],"state":"{}","feedback":"{}"}}"#,
            escape_json_str(&self.id),
            escape_json_str(&self.action),
            escape_json_str(&redact_secrets(&self.target)),
            escape_json_str(&redact_secrets(&self.reason)),
            params.join(","),
            self.proposal_hash_hex,
            escape_json_str(&self.requester_display),
            self.requester_role.as_str(),
            escape_json_str(&self.requester_interface),
            self.created_unix_secs,
            self.expires_unix_secs,
            self.required_approvals,
            self.required_approver_role.as_str(),
            approvals.join(","),
            self.state.label(),
            escape_json_str(&redact_secrets(&feedback)),
        )
    }
}

#[derive(Clone, Debug)]
struct PanelApprovalAudit {
    unix_secs: u64,
    actor: String,
    interface: String,
    action: String,
    target: String,
    detail: String,
}

impl PanelApprovalAudit {
    fn to_json(&self) -> String {
        format!(
            r#"{{"unix_secs":{},"actor":"{}","interface":"{}","action":"{}","target":"{}","detail":"{}"}}"#,
            self.unix_secs,
            escape_json_str(&self.actor),
            escape_json_str(&self.interface),
            escape_json_str(&self.action),
            escape_json_str(&redact_secrets(&self.target)),
            escape_json_str(&redact_secrets(&self.detail)),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PanelRecurringShift {
    days_mask: u8,
    start_minute_utc: u16,
    end_minute_utc: u16,
}

impl PanelRecurringShift {
    fn new(days_mask: u8, start_minute_utc: u16, end_minute_utc: u16) -> Result<Self, &'static str> {
        if days_mask == 0 || (days_mask & !0x7F) != 0 {
            return Err("shift days_mask must select at least one UTC weekday (bits 0..6)");
        }
        if start_minute_utc >= 1440 || end_minute_utc >= 1440 || start_minute_utc == end_minute_utc {
            return Err("shift start/end UTC minutes must be in 0..1440 and distinct");
        }
        Ok(Self {
            days_mask,
            start_minute_utc,
            end_minute_utc,
        })
    }

    fn is_active_at(self, now_unix_secs: u64) -> bool {
        let days = now_unix_secs / 86_400;
        let weekday = ((days + 3) % 7) as u8;
        let minute = ((now_unix_secs % 86_400) / 60) as u16;
        let today_bit = 1u8 << weekday;
        if self.start_minute_utc < self.end_minute_utc {
            (self.days_mask & today_bit) != 0
                && minute >= self.start_minute_utc
                && minute < self.end_minute_utc
        } else {
            let prev_bit = 1u8 << ((weekday + 6) % 7);
            ((self.days_mask & today_bit) != 0 && minute >= self.start_minute_utc)
                || ((self.days_mask & prev_bit) != 0 && minute < self.end_minute_utc)
        }
    }

    fn format_spec(self) -> String {
        format!(
            "{}:{:02}:{:02}-{:02}:{:02}",
            self.days_mask,
            self.start_minute_utc / 60,
            self.start_minute_utc % 60,
            self.end_minute_utc / 60,
            self.end_minute_utc % 60
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PanelTempGrantKind {
    Role(AdminRole), // Strictly Viewer, Moderator, or Admin — never Superadmin!
    Permission(String),
}

impl PanelTempGrantKind {
    fn tag(&self) -> &'static str {
        match self {
            Self::Role(_) => "role",
            Self::Permission(_) => "perm",
        }
    }

    fn value(&self) -> &str {
        match self {
            Self::Role(r) => r.as_str(),
            Self::Permission(p) => p.as_str(),
        }
    }
}

#[derive(Clone, Debug)]
struct PanelTempGrant {
    id: String,
    grantee_canonical_id: String,
    grantee_display: String,
    kind: PanelTempGrantKind,
    starts_at_unix_secs: u64,
    ends_at_unix_secs: u64,
    shift: Option<PanelRecurringShift>,
    granted_by: String,
    granted_at_unix_secs: u64,
    reason: String,
    revoked_at_unix_secs: Option<u64>,
    revoked_by: Option<String>,
    revoke_reason: Option<String>,
    expiry_audited: bool,
}

impl PanelTempGrant {
    fn status_at(&self, now_unix_secs: u64) -> &'static str {
        if self.revoked_at_unix_secs.is_some() {
            return "revoked";
        }
        if now_unix_secs >= self.ends_at_unix_secs {
            return "expired";
        }
        if now_unix_secs < self.starts_at_unix_secs {
            return "scheduled";
        }
        if let Some(s) = self.shift
            && !s.is_active_at(now_unix_secs)
        {
            return "off_shift";
        }
        "active"
    }

    fn is_active_at(&self, now_unix_secs: u64) -> bool {
        self.status_at(now_unix_secs) == "active"
    }

    fn is_terminal_at(&self, now_unix_secs: u64) -> bool {
        matches!(self.status_at(now_unix_secs), "expired" | "revoked")
    }

    fn to_json(&self, now_unix_secs: u64) -> String {
        let shift_json = match self.shift {
            Some(s) => format!(r#""{}""#, escape_json_str(&s.format_spec())),
            None => "null".to_owned(),
        };
        format!(
            r#"{{"id":"{}","grantee":"{}","kind":"{}","value":"{}","starts_at_unix_secs":{},"ends_at_unix_secs":{},"recurring_shift":{},"granted_by":"{}","granted_at_unix_secs":{},"reason":"{}","status":"{}","revoked_at_unix_secs":{},"revoked_by":"{}","revoke_reason":"{}"}}"#,
            escape_json_str(&self.id),
            escape_json_str(&self.grantee_display),
            self.kind.tag(),
            escape_json_str(self.kind.value()),
            self.starts_at_unix_secs,
            self.ends_at_unix_secs,
            shift_json,
            escape_json_str(&self.granted_by),
            self.granted_at_unix_secs,
            escape_json_str(&redact_secrets(&self.reason)),
            self.status_at(now_unix_secs),
            self.revoked_at_unix_secs.unwrap_or(0),
            escape_json_str(self.revoked_by.as_deref().unwrap_or("")),
            escape_json_str(&redact_secrets(self.revoke_reason.as_deref().unwrap_or(""))),
        )
    }
}

/// WebPanel state container for F18 (and F20) authorization feature routes.
#[derive(Default)]
pub struct AuthzFeaturesState {
    policy: PanelApprovalPolicy,
    identity_aliases: BTreeMap<String, String>,
    proposals: BTreeMap<String, PanelProposal>,
    order: VecDeque<String>,
    audit_log: VecDeque<PanelApprovalAudit>,
    temp_grants: BTreeMap<String, PanelTempGrant>,
    temp_order: VecDeque<String>,
    temp_audit: VecDeque<PanelApprovalAudit>,
    /// Optional explicit permanent ACE permissions configured per non-superadmin Admin account.
    admin_permanent_perms: BTreeMap<String, BTreeSet<String>>,
}

impl AuthzFeaturesState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn policy(&self) -> &PanelApprovalPolicy {
        &self.policy
    }

    /// Registers an operator alias linking a secondary identity to one canonical person ID.
    pub fn register_identity_alias(
        &mut self,
        alias: &str,
        canonical: &str,
    ) -> Result<(), &'static str> {
        let a = normalize_actor(alias)?;
        let c = normalize_actor(canonical)?;
        self.identity_aliases.insert(a, c);
        Ok(())
    }

    fn resolve_canonical(&self, raw: &str) -> String {
        let mut cur = raw;
        for _ in 0..4 {
            match self.identity_aliases.get(cur) {
                Some(next) if next.as_str() != cur => cur = next.as_str(),
                _ => break,
            }
        }
        cur.to_owned()
    }

    /// Registers permanent ACE permissions held by a non-superadmin Admin account
    /// so F20 anti-privilege-escalation checks verify exact granter permission ownership.
    pub fn set_admin_permanent_permissions(
        &mut self,
        username: &str,
        perms: BTreeSet<String>,
    ) -> Result<(), &'static str> {
        let canon = normalize_actor(username)?;
        let norm: BTreeSet<String> = perms
            .into_iter()
            .filter_map(|p| normalize_perm_token(&p).ok())
            .collect();
        self.admin_permanent_perms.insert(canon, norm);
        Ok(())
    }

    /// Execution-time effective RBAC role for a connected/logged-in `identity` at `now_unix_secs`.
    ///
    /// Automatically reflects temporary role activation, shift transitions, expiration, and
    /// immediate revocation WITHOUT requiring session logout or cookie rotation.
    pub fn effective_role_for(&mut self, identity: &AdminIdentity, now_unix_secs: u64) -> AdminRole {
        self.sweep_expired_temp_grants(now_unix_secs);
        let Ok(norm) = normalize_actor(&identity.username) else {
            return identity.role;
        };
        let canon = self.resolve_canonical(&norm);
        let mut best = identity.role;
        for grant in self.temp_grants.values() {
            if self.resolve_canonical(&grant.grantee_canonical_id) == canon
                && grant.is_active_at(now_unix_secs)
                && let PanelTempGrantKind::Role(r) = grant.kind
                && r > best
            {
                best = r;
            }
        }
        best
    }

    /// Per-action execution-time permission recheck for a connected/logged-in `identity`.
    pub fn is_route_allowed_at(
        &mut self,
        identity: &AdminIdentity,
        required_role: AdminRole,
        required_perm: Option<&str>,
        now_unix_secs: u64,
    ) -> bool {
        let eff_role = self.effective_role_for(identity, now_unix_secs);
        if eff_role.allows(required_role) {
            return true;
        }
        if let Some(perm) = required_perm
            && let Ok(norm_perm) = normalize_perm_token(perm)
            && let Ok(norm_user) = normalize_actor(&identity.username)
        {
            let canon = self.resolve_canonical(&norm_user);
            return self.temp_grants.values().any(|g| {
                self.resolve_canonical(&g.grantee_canonical_id) == canon
                    && g.is_active_at(now_unix_secs)
                    && matches!(&g.kind, PanelTempGrantKind::Permission(pat) if perm_pattern_matches(pat, &norm_perm))
            });
        }
        false
    }

    /// Dispatches F18 & F20 WebPanel routes, executing approved proposals through `executor_fn`.
    /// Returns `None` if `(method, path)` does not belong here.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_route_with_executor<F>(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        method: &str,
        path: &str,
        body: &str,
        now_unix_secs: u64,
        executor_fn: F,
    ) -> Option<Vec<u8>>
    where
        F: FnOnce(&str, &str, &BTreeMap<String, String>) -> Result<String, String>,
    {
        match (method, path) {
            ("GET", "/api/approvals/policy") => {
                Some(build_json_response(200, &self.policy.to_json()))
            }
            ("POST", "/api/approvals/policy") => {
                Some(self.handle_update_policy(identity, bearer, session_cookie, audit, body, now_unix_secs))
            }
            ("GET", "/api/approvals") => {
                if !identity.role.allows(AdminRole::Moderator) {
                    return Some(build_json_response(
                        403,
                        r#"{"error":"forbidden: moderator role or higher required to view approval queue"}"#,
                    ));
                }
                self.sweep_expired(now_unix_secs);
                let items: Vec<String> = self
                    .order
                    .iter()
                    .rev()
                    .filter_map(|id| self.proposals.get(id).map(PanelProposal::to_json))
                    .collect();
                Some(build_json_response(200, &format!("[{}]", items.join(","))))
            }
            ("POST", "/api/approvals/propose") => {
                Some(self.handle_propose(identity, bearer, session_cookie, audit, body, now_unix_secs))
            }
            ("POST", "/api/approvals/approve") => {
                Some(self.handle_approve(identity, bearer, session_cookie, audit, body, now_unix_secs))
            }
            ("POST", "/api/approvals/deny") => {
                Some(self.handle_deny(identity, bearer, session_cookie, audit, body, now_unix_secs))
            }
            ("POST", "/api/approvals/cancel") => {
                Some(self.handle_cancel(identity, bearer, session_cookie, audit, body, now_unix_secs))
            }
            ("POST", "/api/approvals/amend") => {
                Some(self.handle_amend(identity, bearer, session_cookie, audit, body, now_unix_secs))
            }
            ("POST", "/api/approvals/execute") => Some(self.handle_execute_with(
                identity,
                bearer,
                session_cookie,
                audit,
                body,
                now_unix_secs,
                executor_fn,
            )),
            ("GET", "/api/approvals/audit") => {
                if !identity.role.allows(AdminRole::Admin) {
                    return Some(build_json_response(
                        403,
                        r#"{"error":"forbidden: admin role or higher required to inspect approval audit"}"#,
                    ));
                }
                let items: Vec<String> = self
                    .audit_log
                    .iter()
                    .rev()
                    .map(PanelApprovalAudit::to_json)
                    .collect();
                Some(build_json_response(200, &format!("[{}]", items.join(","))))
            }
            ("GET", "/api/temp-permissions") => {
                Some(self.handle_list_temp_grants(identity, now_unix_secs))
            }
            ("POST", "/api/temp-permissions/grant") => {
                Some(self.handle_create_temp_grant(identity, audit, body, now_unix_secs))
            }
            ("POST", "/api/temp-permissions/revoke") => {
                Some(self.handle_revoke_temp_grant(identity, audit, body, now_unix_secs))
            }
            ("POST", "/api/temp-permissions/check") => {
                Some(self.handle_check_temp_permission(identity, body, now_unix_secs))
            }
            ("GET", "/api/temp-permissions/audit") => {
                if !identity.role.allows(AdminRole::Admin) {
                    return Some(build_json_response(
                        403,
                        r#"{"error":"forbidden: permanent admin role required"}"#,
                    ));
                }
                self.sweep_expired_temp_grants(now_unix_secs);
                let items: Vec<String> = self
                    .temp_audit
                    .iter()
                    .rev()
                    .map(PanelApprovalAudit::to_json)
                    .collect();
                Some(build_json_response(200, &format!("[{}]", items.join(","))))
            }
            _ => None,
        }
    }

    /// Dispatches non-execute F18 & F20 routes; refuses `/api/approvals/execute` unless a real
    /// executor closure is provided via [`Self::handle_route_with_executor`].
    #[allow(clippy::too_many_arguments)]
    pub fn handle_route(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        method: &str,
        path: &str,
        body: &str,
        now_unix_secs: u64,
    ) -> Option<Vec<u8>> {
        self.handle_route_with_executor(
            identity,
            bearer,
            session_cookie,
            audit,
            method,
            path,
            body,
            now_unix_secs,
            |action, _, _| {
                Err(format!(
                    "no real action executor configured for approved action '{action}'"
                ))
            },
        )
    }

    fn handle_update_policy(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        if !identity.role.allows(AdminRole::Superadmin) {
            return build_json_response(
                403,
                r#"{"error":"forbidden: superadmin role required to modify approval policy"}"#,
            );
        }
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let mut next = self.policy.clone();
        if let Some(enabled) = parse_json_bool(body, "enabled") {
            next.enabled = enabled;
        }
        if let Some(ttl) = parse_json_u64(body, "default_ttl_secs") {
            next.default_ttl_secs = ttl;
        }
        if let Some(raw_actions) = parse_json_str(body, "required_actions") {
            let mut set = BTreeSet::new();
            for item in raw_actions.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match normalize_action(item) {
                    Ok(a) => {
                        set.insert(a);
                    }
                    Err(msg) => {
                        return build_json_response(
                            400,
                            &format!(r#"{{"error":"{}"}}"#, escape_json_str(msg)),
                        );
                    }
                }
            }
            next.required_actions = set;
        }
        if let Some(raw_ifaces) = parse_json_str(body, "enforced_interfaces") {
            let mut set = BTreeSet::new();
            for item in raw_ifaces.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let norm = item.to_ascii_lowercase();
                if !ALLOWED_INTERFACES.contains(&norm.as_str()) {
                    return build_json_response(400, r#"{"error":"unknown admin interface"}"#);
                }
                set.insert(norm);
            }
            next.enforced_interfaces = set;
        }
        let next = next.normalized();
        let reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 256))
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "Approval policy update".to_owned());

        let needs_approval = self
            .policy
            .requires_approval("modify_approval_policy", "webpanel")
            && self.policy.is_weakening(&next);

        if !needs_approval {
            let was = self.policy.enabled;
            self.policy = next;
            let canon = self.resolve_canonical(&actor.canonical_id);
            let detail = format!("enabled={was}->{} reason={reason}", self.policy.enabled);
            self.push_audit(
                now_unix_secs,
                &canon,
                "webpanel",
                "approval_policy_updated",
                "policy",
                &detail,
            );
            audit.record_as(
                &identity.username,
                identity.role.as_str(),
                "approval_policy_updated",
                "policy",
                &detail,
            );
            return build_json_response(
                200,
                &format!(r#"{{"ok":true,"policy":{}}}"#, self.policy.to_json()),
            );
        }

        match self.create_proposal_internal(
            &actor,
            "modify_approval_policy".to_owned(),
            "approval_policy".to_owned(),
            next.canonical_params(),
            reason,
            AdminRole::Superadmin,
            Some(next),
            now_unix_secs,
        ) {
            Ok(prop) => {
                audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "approval_requested",
                    "approval_policy",
                    &format!("id={}", prop.id),
                );
                build_json_response(
                    202,
                    &format!(
                        r#"{{"ok":true,"status":"pending_approval","proposal_id":"{}","proposal_hash":"{}","message":"Weakening an active dual-control policy requires approval from a second distinct admin.","proposal":{}}}"#,
                        escape_json_str(&prop.id),
                        prop.proposal_hash_hex,
                        prop.to_json()
                    ),
                )
            }
            Err((status, msg)) => {
                build_json_response(status, &format!(r#"{{"error":"{}"}}"#, escape_json_str(msg)))
            }
        }
    }

    fn handle_propose(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let Some(raw_action) = parse_json_str(body, "action") else {
            return build_json_response(400, r#"{"error":"missing action"}"#);
        };
        let action = match normalize_action(&raw_action) {
            Ok(a) => a,
            Err(msg) => {
                return build_json_response(400, &format!(r#"{{"error":"{}"}}"#, escape_json_str(msg)));
            }
        };
        let req_role = required_approver_role_for_action(&action);
        if !actor.role.allows(req_role) {
            return build_json_response(
                403,
                &format!(
                    r#"{{"error":"forbidden: role '{}' cannot propose action '{}' (requires '{}')"}}"#,
                    actor.role.as_str(),
                    escape_json_str(&action),
                    req_role.as_str()
                ),
            );
        }
        let Some(target) = parse_json_str(body, "target")
            .map(|t| sanitize_str(&t, 256))
            .filter(|t| !t.is_empty())
        else {
            return build_json_response(400, r#"{"error":"missing valid target"}"#);
        };
        let reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 512))
            .unwrap_or_default();
        let Ok(params) = checked_proposal_params(body) else {
            return build_json_response(400, r#"{"error":"invalid proposal params or expected_identity_id"}"#);
        };

        // Single-owner opt-in guarantee: when disabled or action not required, execute directly!
        if !self.policy.requires_approval(&action, "webpanel") {
            let hash_hex = hex_encode(&compute_proposal_hash(&action, &target, &reason, &params));
            return build_json_response(
                200,
                &format!(
                    r#"{{"ok":true,"status":"execute_directly","action":"{}","target":"{}","proposal_hash":"{}","message":"Two-person approval is not required for this action under current policy."}}"#,
                    escape_json_str(&action),
                    escape_json_str(&target),
                    hash_hex
                ),
            );
        }

        let req_role = required_approver_role_for_action(&action);
        match self.create_proposal_internal(
            &actor,
            action.clone(),
            target.clone(),
            params,
            reason,
            req_role,
            None,
            now_unix_secs,
        ) {
            Ok(prop) => {
                audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "approval_requested",
                    &target,
                    &format!("id={} action={}", prop.id, action),
                );
                build_json_response(
                    202,
                    &format!(
                        r#"{{"ok":true,"status":"pending_approval","proposal_id":"{}","proposal_hash":"{}","message":"Proposal queued. A second distinct admin must approve before execution.","proposal":{}}}"#,
                        escape_json_str(&prop.id),
                        prop.proposal_hash_hex,
                        prop.to_json()
                    ),
                )
            }
            Err((status, msg)) => {
                build_json_response(status, &format!(r#"{{"error":"{}"}}"#, escape_json_str(msg)))
            }
        }
    }

    fn handle_approve(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let Some(proposal_id) = parse_json_str(body, "proposal_id") else {
            return build_json_response(400, r#"{"error":"missing proposal_id"}"#);
        };
        let expected_hash = parse_json_str(body, "proposal_hash");
        let note = parse_json_str(body, "note")
            .map(|n| sanitize_str(&n, 256))
            .unwrap_or_default();

        self.expire_if_due(&proposal_id, now_unix_secs);
        let Some(rec) = self.proposals.get(&proposal_id).cloned() else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        if matches!(rec.state, PanelProposalState::Expired) {
            return build_json_response(410, r#"{"error":"approval proposal has expired"}"#);
        }
        if rec.state != PanelProposalState::Pending {
            return build_json_response(409, r#"{"error":"proposal is no longer pending"}"#);
        }

        let approver_canon = self.resolve_canonical(&actor.canonical_id);
        let live_requester = self.resolve_canonical(&rec.requester_canonical_id);
        if same_operator(
            &live_requester,
            rec.requester_session_fingerprint.as_deref(),
            rec.requester_credential_fingerprint.as_ref(),
            &approver_canon,
            actor.session_fingerprint.as_deref(),
            actor.credential_fingerprint.as_ref(),
        ) {
            let detail = format!("id={} blocked self-approval by {}", rec.id, approver_canon);
            self.push_audit(
                now_unix_secs,
                &approver_canon,
                "webpanel",
                "approval_self_approval_blocked",
                &rec.target,
                &detail,
            );
            audit.record_as(
                &identity.username,
                identity.role.as_str(),
                "approval_self_approval_blocked",
                &rec.target,
                &detail,
            );
            return build_json_response(
                403,
                r#"{"error":"self-approval is forbidden: a second distinct admin identity must approve"}"#,
            );
        }

        if rec.approvals.iter().any(|s| {
            let live_existing = self.resolve_canonical(&s.approver_canonical_id);
            same_operator(
                &live_existing,
                s.session_fingerprint.as_deref(),
                s.credential_fingerprint.as_ref(),
                &approver_canon,
                actor.session_fingerprint.as_deref(),
                actor.credential_fingerprint.as_ref(),
            )
        }) {
            return build_json_response(409, r#"{"error":"you have already approved this proposal"}"#);
        }

        if !actor.role.allows(rec.required_approver_role) {
            return build_json_response(
                403,
                &format!(
                    r#"{{"error":"forbidden: approver role '{}' is below required role '{}'"}}"#,
                    actor.role.as_str(),
                    rec.required_approver_role.as_str()
                ),
            );
        }

        // Verify cryptographic proposal hash in constant time.
        let recomputed = compute_proposal_hash(&rec.action, &rec.target, &rec.reason, &rec.params);
        if !ct_eq_32(&recomputed, &rec.proposal_hash) {
            return build_json_response(409, r#"{"error":"proposal hash integrity mismatch"}"#);
        }
        if let Some(exp_hex) = expected_hash {
            let Some(exp_bytes) = hex_decode_32(exp_hex.trim()) else {
                return build_json_response(409, r#"{"error":"proposal hash mismatch"}"#);
            };
            if !ct_eq_32(&exp_bytes, &rec.proposal_hash) {
                self.push_audit(
                    now_unix_secs,
                    &approver_canon,
                    "webpanel",
                    "approval_hash_mismatch",
                    &rec.target,
                    &format!("id={} stale or mismatched hash on approve", rec.id),
                );
                return build_json_response(
                    409,
                    r#"{"error":"proposal hash mismatch: proposal changed before approval"}"#,
                );
            }
        }

        let sig = PanelApprovalSig {
            approver_canonical_id: approver_canon.clone(),
            approver_display: actor.display_name.clone(),
            approver_role: actor.role,
            approver_interface: actor.interface.clone(),
            session_fingerprint: actor.session_fingerprint.clone(),
            credential_fingerprint: actor.credential_fingerprint,
            approved_hash: rec.proposal_hash,
            approved_unix_secs: now_unix_secs,
            note: note.clone(),
        };

        let Some(slot) = self.proposals.get_mut(&proposal_id) else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        slot.approvals.push(sig);
        if slot.approvals.len() >= usize::from(slot.required_approvals) {
            slot.state = PanelProposalState::Approved;
        }
        let updated = slot.clone();
        let detail = format!(
            "id={} state={} hash={} note={}",
            updated.id,
            updated.state.label(),
            &updated.proposal_hash_hex[..16],
            note
        );
        self.push_audit(
            now_unix_secs,
            &approver_canon,
            "webpanel",
            "approval_approved",
            &updated.target,
            &detail,
        );
        audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "approval_approved",
            &updated.target,
            &detail,
        );
        build_json_response(
            200,
            &format!(r#"{{"ok":true,"proposal":{}}}"#, updated.to_json()),
        )
    }

    fn handle_deny(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let Some(proposal_id) = parse_json_str(body, "proposal_id") else {
            return build_json_response(400, r#"{"error":"missing proposal_id"}"#);
        };
        let reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 256))
            .unwrap_or_else(|| "Denied by reviewer".to_owned());

        self.expire_if_due(&proposal_id, now_unix_secs);
        let Some(rec) = self.proposals.get(&proposal_id).cloned() else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        if matches!(rec.state, PanelProposalState::Expired) {
            return build_json_response(410, r#"{"error":"approval proposal has expired"}"#);
        }
        if rec.state != PanelProposalState::Pending {
            return build_json_response(409, r#"{"error":"proposal is no longer pending"}"#);
        }
        let denier_canon = self.resolve_canonical(&actor.canonical_id);
        let live_requester = self.resolve_canonical(&rec.requester_canonical_id);
        if same_operator(
            &live_requester,
            rec.requester_session_fingerprint.as_deref(),
            rec.requester_credential_fingerprint.as_ref(),
            &denier_canon,
            actor.session_fingerprint.as_deref(),
            actor.credential_fingerprint.as_ref(),
        ) {
            return build_json_response(
                403,
                r#"{"error":"requesters must cancel their own proposal rather than deny it"}"#,
            );
        }
        if !actor.role.allows(rec.required_approver_role) {
            return build_json_response(403, r#"{"error":"forbidden: insufficient role to deny"}"#);
        }

        let Some(slot) = self.proposals.get_mut(&proposal_id) else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        slot.state = PanelProposalState::Denied {
            denier: denier_canon.clone(),
            reason: reason.clone(),
        };
        let updated = slot.clone();
        self.push_audit(
            now_unix_secs,
            &denier_canon,
            "webpanel",
            "approval_denied",
            &updated.target,
            &format!("id={} reason={}", updated.id, reason),
        );
        audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "approval_denied",
            &updated.target,
            &format!("id={} reason={}", updated.id, reason),
        );
        build_json_response(
            200,
            &format!(r#"{{"ok":true,"proposal":{}}}"#, updated.to_json()),
        )
    }

    fn handle_cancel(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let Some(proposal_id) = parse_json_str(body, "proposal_id") else {
            return build_json_response(400, r#"{"error":"missing proposal_id"}"#);
        };
        let reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 256))
            .unwrap_or_else(|| "Cancelled".to_owned());

        self.expire_if_due(&proposal_id, now_unix_secs);
        let Some(rec) = self.proposals.get(&proposal_id).cloned() else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        if matches!(rec.state, PanelProposalState::Expired) {
            return build_json_response(410, r#"{"error":"approval proposal has expired"}"#);
        }
        if !matches!(
            rec.state,
            PanelProposalState::Pending | PanelProposalState::Approved
        ) {
            return build_json_response(409, r#"{"error":"proposal cannot be cancelled in current state"}"#);
        }
        let canon = self.resolve_canonical(&actor.canonical_id);
        let live_requester = self.resolve_canonical(&rec.requester_canonical_id);
        if live_requester != canon && !actor.role.allows(AdminRole::Superadmin) {
            return build_json_response(
                403,
                r#"{"error":"only the requester or a superadmin may cancel this proposal"}"#,
            );
        }

        let Some(slot) = self.proposals.get_mut(&proposal_id) else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        slot.state = PanelProposalState::Cancelled {
            canceller: canon.clone(),
            reason: reason.clone(),
        };
        let updated = slot.clone();
        self.push_audit(
            now_unix_secs,
            &canon,
            "webpanel",
            "approval_cancelled",
            &updated.target,
            &format!("id={} reason={}", updated.id, reason),
        );
        audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "approval_cancelled",
            &updated.target,
            &format!("id={} reason={}", updated.id, reason),
        );
        build_json_response(
            200,
            &format!(r#"{{"ok":true,"proposal":{}}}"#, updated.to_json()),
        )
    }

    fn handle_amend(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let Some(proposal_id) = parse_json_str(body, "proposal_id") else {
            return build_json_response(400, r#"{"error":"missing proposal_id"}"#);
        };
        self.expire_if_due(&proposal_id, now_unix_secs);
        let Some(rec) = self.proposals.get(&proposal_id).cloned() else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        if matches!(rec.state, PanelProposalState::Expired) {
            return build_json_response(410, r#"{"error":"approval proposal has expired"}"#);
        }
        if !matches!(
            rec.state,
            PanelProposalState::Pending | PanelProposalState::Approved
        ) {
            return build_json_response(
                409,
                r#"{"error":"proposal cannot be amended in current state"}"#,
            );
        }
        let canon = self.resolve_canonical(&actor.canonical_id);
        let live_requester = self.resolve_canonical(&rec.requester_canonical_id);
        if live_requester != canon && !actor.role.allows(AdminRole::Superadmin) {
            return build_json_response(
                403,
                r#"{"error":"only the requester or a superadmin may amend this proposal"}"#,
            );
        }
        let req_role = required_approver_role_for_action(&rec.action);
        if !actor.role.allows(req_role) {
            return build_json_response(
                403,
                r#"{"error":"forbidden: insufficient role to amend this proposal"}"#,
            );
        }
        let next_target = parse_json_str(body, "target")
            .map(|t| sanitize_str(&t, 256))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| rec.target.clone());
        let next_reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 512))
            .unwrap_or_else(|| rec.reason.clone());
        let next_params = if crate::http::has_json_field(body, "params") {
            let Ok(params) = checked_proposal_params(body) else {
                return build_json_response(400, r#"{"error":"invalid proposal params or expected_identity_id"}"#);
            };
            params
        } else {
            rec.params.clone()
        };
        let next_hash =
            compute_proposal_hash(&rec.action, &next_target, &next_reason, &next_params);
        let next_hash_hex = hex_encode(&next_hash);

        let Some(slot) = self.proposals.get_mut(&proposal_id) else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        let cleared_approvals = slot.approvals.len();
        slot.target = next_target;
        slot.reason = next_reason;
        slot.params = next_params;
        slot.proposal_hash = next_hash;
        slot.proposal_hash_hex = next_hash_hex;
        // Any mutation of proposal content MUST invalidate ALL prior approvals!
        slot.approvals.clear();
        slot.state = PanelProposalState::Pending;
        let updated = slot.clone();
        let detail = format!(
            "id={} cleared_approvals={} new_hash={}",
            updated.id,
            cleared_approvals,
            &updated.proposal_hash_hex[..16]
        );
        self.push_audit(
            now_unix_secs,
            &canon,
            "webpanel",
            "approval_amended",
            &updated.target,
            &detail,
        );
        audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "approval_amended",
            &updated.target,
            &detail,
        );
        build_json_response(
            200,
            &format!(
                r#"{{"ok":true,"cleared_approvals":{},"proposal_hash":"{}","proposal":{}}}"#,
                cleared_approvals,
                updated.proposal_hash_hex,
                updated.to_json()
            ),
        )
    }

    /// Executes an approved proposal atomically via `executor_fn`, transitioning
    /// `Approved -> Executing -> Executed | ExecutionFailed`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_execute_with<F>(
        &mut self,
        identity: &AdminIdentity,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
        executor_fn: F,
    ) -> Vec<u8>
    where
        F: FnOnce(&str, &str, &BTreeMap<String, String>) -> Result<String, String>,
    {
        let Ok(actor) = WebActorFingerprint::from_webpanel(identity, bearer, session_cookie) else {
            return build_json_response(400, r#"{"error":"invalid canonical admin identity"}"#);
        };
        let Some(proposal_id) = parse_json_str(body, "proposal_id") else {
            return build_json_response(400, r#"{"error":"missing proposal_id"}"#);
        };
        let Some(expected_hash_hex) = parse_json_str(body, "proposal_hash") else {
            return build_json_response(
                400,
                r#"{"error":"proposal_hash is required to execute an approved proposal"}"#,
            );
        };
        let Some(expected_hash) = hex_decode_32(expected_hash_hex.trim()) else {
            return build_json_response(409, r#"{"error":"invalid proposal_hash format"}"#);
        };

        self.expire_if_due(&proposal_id, now_unix_secs);
        let Some(rec) = self.proposals.get(&proposal_id).cloned() else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        let executor_canon = self.resolve_canonical(&actor.canonical_id);
        let required_exec_role = required_approver_role_for_action(&rec.action);
        if !actor.role.allows(required_exec_role) {
            return build_json_response(
                403,
                &format!(
                    r#"{{"error":"forbidden: role '{}' cannot execute action '{}' (requires '{}')"}}"#,
                    actor.role.as_str(),
                    escape_json_str(&rec.action),
                    required_exec_role.as_str()
                ),
            );
        }

        match &rec.state {
            PanelProposalState::Approved => {}
            PanelProposalState::Pending => {
                return build_json_response(
                    409,
                    r#"{"error":"proposal has not received required approvals yet"}"#,
                );
            }
            PanelProposalState::Executing { .. } => {
                self.push_audit(
                    now_unix_secs,
                    &executor_canon,
                    "webpanel",
                    "approval_duplicate_execution_blocked",
                    &rec.target,
                    &format!("id={} concurrent execution blocked", rec.id),
                );
                return build_json_response(
                    409,
                    r#"{"error":"proposal is already executing concurrently"}"#,
                );
            }
            PanelProposalState::Executed { .. } => {
                self.push_audit(
                    now_unix_secs,
                    &executor_canon,
                    "webpanel",
                    "approval_duplicate_execution_blocked",
                    &rec.target,
                    &format!("id={} replay execution blocked", rec.id),
                );
                return build_json_response(409, r#"{"error":"proposal has already been executed"}"#);
            }
            PanelProposalState::Expired => {
                return build_json_response(410, r#"{"error":"approval proposal has expired"}"#);
            }
            _ => {
                return build_json_response(
                    409,
                    r#"{"error":"proposal is closed and cannot be executed"}"#,
                );
            }
        }

        // Verify exact cryptographic hash binding, live alias-resolved requester/approver
        // separation, approver roles, and pairwise-distinct multi-approver invariant.
        let recomputed = compute_proposal_hash(&rec.action, &rec.target, &rec.reason, &rec.params);
        let live_requester = self.resolve_canonical(&rec.requester_canonical_id);
        let mut seen_approvers: Vec<(String, Option<&str>, Option<&[u8; 32]>)> =
            Vec::with_capacity(rec.approvals.len());
        let mut sigs_ok = rec.approvals.len() >= usize::from(rec.required_approvals);
        if sigs_ok {
            for s in &rec.approvals {
                let live_sig = self.resolve_canonical(&s.approver_canonical_id);
                if !ct_eq_32(&s.approved_hash, &expected_hash)
                    || !s.approver_role.allows(rec.required_approver_role)
                    || same_operator(
                        &live_requester,
                        rec.requester_session_fingerprint.as_deref(),
                        rec.requester_credential_fingerprint.as_ref(),
                        &live_sig,
                        s.session_fingerprint.as_deref(),
                        s.credential_fingerprint.as_ref(),
                    )
                    || seen_approvers.iter().any(|(pid, psess, pcred)| {
                        same_operator(
                            pid,
                            *psess,
                            *pcred,
                            &live_sig,
                            s.session_fingerprint.as_deref(),
                            s.credential_fingerprint.as_ref(),
                        )
                    })
                {
                    sigs_ok = false;
                    break;
                }
                seen_approvers.push((
                    live_sig,
                    s.session_fingerprint.as_deref(),
                    s.credential_fingerprint.as_ref(),
                ));
            }
        }
        if !ct_eq_32(&recomputed, &rec.proposal_hash)
            || !ct_eq_32(&expected_hash, &rec.proposal_hash)
            || !sigs_ok
        {
            self.push_audit(
                now_unix_secs,
                &executor_canon,
                "webpanel",
                "approval_hash_mismatch",
                &rec.target,
                &format!("id={} execution hash mismatch", rec.id),
            );
            return build_json_response(
                409,
                r#"{"error":"proposal hash mismatch: execution rejected"}"#,
            );
        }

        // Atomic transition: Approved -> Executing -> Executed (single-threaded panel loop).
        let Some(slot) = self.proposals.get_mut(&proposal_id) else {
            return build_json_response(404, r#"{"error":"approval proposal not found"}"#);
        };
        slot.state = PanelProposalState::Executing {
            executor: executor_canon.clone(),
        };

        let exec_outcome: Result<String, String> = if let Some(next_pol) = slot.pending_policy_update.take() {
            let was = self.policy.enabled;
            self.policy = next_pol.normalized();
            Ok(format!("policy updated enabled={was}->{}", self.policy.enabled))
        } else {
            executor_fn(&rec.action, &rec.target, &rec.params)
        };

        let Some(slot_done) = self.proposals.get_mut(&proposal_id) else {
            return build_json_response(500, r#"{"error":"proposal state lost"}"#);
        };
        match exec_outcome {
            Ok(summary) => {
                let clean = sanitize_str(&summary, 256);
                slot_done.state = PanelProposalState::Executed {
                    executor: executor_canon.clone(),
                    summary: clean.clone(),
                };
                let finished = slot_done.clone();
                self.push_audit(
                    now_unix_secs,
                    &executor_canon,
                    "webpanel",
                    "approval_executed",
                    &finished.target,
                    &format!("id={} {}", finished.id, clean),
                );
                audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "approval_executed",
                    &finished.target,
                    &format!("id={} {}", finished.id, clean),
                );
                build_json_response(
                    200,
                    &format!(
                        r#"{{"ok":true,"status":"executed","summary":"{}","proposal":{}}}"#,
                        escape_json_str(&clean),
                        finished.to_json()
                    ),
                )
            }
            Err(err) => {
                let clean = sanitize_str(&err, 256);
                slot_done.state = PanelProposalState::ExecutionFailed {
                    executor: executor_canon.clone(),
                    error: clean.clone(),
                };
                let finished = slot_done.clone();
                self.push_audit(
                    now_unix_secs,
                    &executor_canon,
                    "webpanel",
                    "approval_execution_failed",
                    &finished.target,
                    &format!("id={} {}", finished.id, clean),
                );
                audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "approval_execution_failed",
                    &finished.target,
                    &format!("id={} {}", finished.id, clean),
                );
                let status = if err.starts_with(MODERATION_CONFLICT) {
                    409
                } else {
                    502
                };
                build_json_response(
                    status,
                    &format!(
                        r#"{{"ok":false,"status":"execution_failed","error":"{}","proposal":{}}}"#,
                        escape_json_str(&clean),
                        finished.to_json()
                    ),
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_proposal_internal(
        &mut self,
        actor: &WebActorFingerprint,
        action: String,
        target: String,
        params: BTreeMap<String, String>,
        reason: String,
        required_approver_role: AdminRole,
        pending_policy_update: Option<PanelApprovalPolicy>,
        now_unix_secs: u64,
    ) -> Result<PanelProposal, (u16, &'static str)> {
        self.sweep_expired(now_unix_secs);
        let active = self
            .proposals
            .values()
            .filter(|p| p.state.is_active())
            .count();
        if active >= MAX_PENDING_PROPOSALS {
            return Err((429, "pending approval queue is full"));
        }

        let mut raw_id = [0u8; 16];
        getrandom::fill(&mut raw_id).map_err(|_| (500, "entropy unavailable"))?;
        let id = format!("apr_{}", hex_encode(&raw_id));

        let hash = compute_proposal_hash(&action, &target, &reason, &params);
        let hash_hex = hex_encode(&hash);
        let canon = self.resolve_canonical(&actor.canonical_id);
        let ttl = self.policy.default_ttl_secs.clamp(MIN_TTL_SECS, MAX_TTL_SECS);

        let prop = PanelProposal {
            id: id.clone(),
            action: action.clone(),
            target: target.clone(),
            reason,
            params,
            proposal_hash: hash,
            proposal_hash_hex: hash_hex.clone(),
            requester_canonical_id: canon.clone(),
            requester_display: actor.display_name.clone(),
            requester_role: actor.role,
            requester_interface: actor.interface.clone(),
            requester_session_fingerprint: actor.session_fingerprint.clone(),
            requester_credential_fingerprint: actor.credential_fingerprint,
            created_unix_secs: now_unix_secs,
            expires_unix_secs: now_unix_secs.saturating_add(ttl),
            required_approvals: 1,
            required_approver_role,
            approvals: Vec::new(),
            state: PanelProposalState::Pending,
            pending_policy_update,
        };
        self.proposals.insert(id.clone(), prop.clone());
        self.order.push_back(id);
        self.prune_history();
        self.push_audit(
            now_unix_secs,
            &canon,
            "webpanel",
            "approval_requested",
            &target,
            &format!("id={} action={} hash={}", prop.id, action, &hash_hex[..16]),
        );
        Ok(prop)
    }

    fn sweep_expired(&mut self, now_unix_secs: u64) {
        let due: Vec<String> = self
            .proposals
            .iter()
            .filter(|(_, p)| {
                matches!(
                    p.state,
                    PanelProposalState::Pending | PanelProposalState::Approved
                ) && now_unix_secs >= p.expires_unix_secs
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            self.expire_if_due(&id, now_unix_secs);
        }
    }

    fn expire_if_due(&mut self, proposal_id: &str, now_unix_secs: u64) {
        let expired_target = if let Some(p) = self.proposals.get_mut(proposal_id) {
            if matches!(
                p.state,
                PanelProposalState::Pending | PanelProposalState::Approved
            ) && now_unix_secs >= p.expires_unix_secs
            {
                p.state = PanelProposalState::Expired;
                Some(p.target.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(target) = expired_target {
            self.push_audit(
                now_unix_secs,
                "system",
                "webpanel",
                "approval_expired",
                &target,
                &format!("id={proposal_id} expired"),
            );
        }
    }

    fn prune_history(&mut self) {
        let cap = MAX_PENDING_PROPOSALS + MAX_HISTORY_PROPOSALS;
        while self.proposals.len() > cap {
            if let Some(pos) = self
                .order
                .iter()
                .position(|id| self.proposals.get(id).is_some_and(|p| p.state.is_terminal()))
            {
                if let Some(old_id) = self.order.remove(pos) {
                    self.proposals.remove(&old_id);
                }
            } else {
                break;
            }
        }
    }

    fn push_audit(
        &mut self,
        unix_secs: u64,
        actor: &str,
        interface: &str,
        action: &str,
        target: &str,
        detail: &str,
    ) {
        while self.audit_log.len() >= MAX_AUDIT_EVENTS {
            self.audit_log.pop_front();
        }
        self.audit_log.push_back(PanelApprovalAudit {
            unix_secs,
            actor: actor.to_owned(),
            interface: interface.to_owned(),
            action: action.to_owned(),
            target: redact_secrets(target),
            detail: redact_secrets(detail),
        });
    }

    fn push_temp_audit(
        &mut self,
        unix_secs: u64,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
    ) {
        while self.temp_audit.len() >= MAX_AUDIT_EVENTS {
            self.temp_audit.pop_front();
        }
        self.temp_audit.push_back(PanelApprovalAudit {
            unix_secs,
            actor: actor.to_owned(),
            interface: "webpanel".to_owned(),
            action: action.to_owned(),
            target: redact_secrets(target),
            detail: redact_secrets(detail),
        });
    }

    fn sweep_expired_temp_grants(&mut self, now_unix_secs: u64) {
        let newly_expired: Vec<(String, String, String)> = self
            .temp_grants
            .values_mut()
            .filter(|g| {
                g.revoked_at_unix_secs.is_none()
                    && !g.expiry_audited
                    && now_unix_secs >= g.ends_at_unix_secs
            })
            .map(|g| {
                g.expiry_audited = true;
                (
                    g.id.clone(),
                    g.grantee_canonical_id.clone(),
                    format!("{}:{}", g.kind.tag(), g.kind.value()),
                )
            })
            .collect();
        for (id, grantee, desc) in newly_expired {
            self.push_temp_audit(
                now_unix_secs,
                "system",
                "temp_grant_expired",
                &grantee,
                &format!("id={id} {desc} automatically expired"),
            );
        }
    }

    fn handle_list_temp_grants(&mut self, identity: &AdminIdentity, now_unix_secs: u64) -> Vec<u8> {
        self.sweep_expired_temp_grants(now_unix_secs);
        let viewer_canon = normalize_actor(&identity.username)
            .ok()
            .map(|n| self.resolve_canonical(&n));
        let see_all = identity.role.allows(AdminRole::Admin);
        let items: Vec<String> = self
            .temp_order
            .iter()
            .rev()
            .filter_map(|id| self.temp_grants.get(id))
            .filter(|g| {
                see_all
                    || viewer_canon
                        .as_deref()
                        .is_some_and(|me| self.resolve_canonical(&g.grantee_canonical_id) == me)
            })
            .map(|g| g.to_json(now_unix_secs))
            .collect();
        build_json_response(200, &format!("[{}]", items.join(",")))
    }

    fn handle_create_temp_grant(
        &mut self,
        identity: &AdminIdentity,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        // Strictly check PERMANENT `identity.role` (not temporary elevation!), blocking
        // temporary-to-temporary laundering and below-Admin grant minting.
        if !identity.role.allows(AdminRole::Admin) {
            return build_json_response(
                403,
                r#"{"error":"forbidden: permanent admin or superadmin role required to issue temporary grants"}"#,
            );
        }
        let Ok(granter_norm) = normalize_actor(&identity.username) else {
            return build_json_response(400, r#"{"error":"invalid granter identity"}"#);
        };
        let granter_canon = self.resolve_canonical(&granter_norm);

        let Some(grantee_raw) = parse_json_str(body, "grantee") else {
            return build_json_response(400, r#"{"error":"missing grantee"}"#);
        };
        let Ok(grantee_norm) = normalize_actor(&grantee_raw) else {
            return build_json_response(400, r#"{"error":"invalid grantee identity"}"#);
        };
        let grantee_canon = self.resolve_canonical(&grantee_norm);
        if granter_canon == grantee_canon {
            self.push_temp_audit(
                now_unix_secs,
                &granter_canon,
                "temp_grant_escalation_blocked",
                &grantee_canon,
                "blocked: self-grant forbidden",
            );
            return build_json_response(
                403,
                r#"{"error":"forbidden: staff cannot grant temporary permissions to themselves"}"#,
            );
        }

        let Some(starts_at) = parse_json_u64(body, "starts_at_unix_secs") else {
            return build_json_response(400, r#"{"error":"missing starts_at_unix_secs"}"#);
        };
        let Some(ends_at) = parse_json_u64(body, "ends_at_unix_secs") else {
            return build_json_response(400, r#"{"error":"missing ends_at_unix_secs"}"#);
        };
        if ends_at == 0 || ends_at <= starts_at {
            return build_json_response(
                400,
                r#"{"error":"ends_at_unix_secs must be strictly greater than starts_at_unix_secs"}"#,
            );
        }
        if ends_at - starts_at > MAX_TEMP_GRANT_DURATION_SECS {
            self.push_temp_audit(
                now_unix_secs,
                &granter_canon,
                "temp_grant_escalation_blocked",
                &grantee_canon,
                "blocked: grant exceeds 30-day maximum temporary duration",
            );
            return build_json_response(
                403,
                r#"{"error":"forbidden: temporary grants must be bounded to <= 30 days (permanent grants forbidden)"}"#,
            );
        }
        if ends_at <= now_unix_secs {
            return build_json_response(400, r#"{"error":"ends_at_unix_secs is already in the past"}"#);
        }

        let kind_str = parse_json_str(body, "kind")
            .unwrap_or_else(|| "role".to_owned())
            .trim()
            .to_ascii_lowercase();
        let Some(val_raw) = parse_json_str(body, "value") else {
            return build_json_response(400, r#"{"error":"missing grant value"}"#);
        };

        let kind = match kind_str.as_str() {
            "role" => match val_raw.trim().to_ascii_lowercase().as_str() {
                "viewer" => PanelTempGrantKind::Role(AdminRole::Viewer),
                "moderator" | "mod" => PanelTempGrantKind::Role(AdminRole::Moderator),
                "admin" => PanelTempGrantKind::Role(AdminRole::Admin),
                "superadmin" | "owner" | "root" => {
                    self.push_temp_audit(
                        now_unix_secs,
                        &granter_canon,
                        "temp_grant_escalation_blocked",
                        &grantee_canon,
                        "blocked: cannot grant owner/superadmin as temporary role",
                    );
                    return build_json_response(
                        403,
                        r#"{"error":"forbidden: cannot elevate to permanent/owner (superadmin) via temporary grant"}"#,
                    );
                }
                _ => {
                    return build_json_response(
                        400,
                        r#"{"error":"temporary role must be viewer, moderator, or admin"}"#,
                    );
                }
            },
            "perm" | "permission" => {
                let Ok(norm_perm) = normalize_perm_token(&val_raw) else {
                    return build_json_response(400, r#"{"error":"invalid permission token"}"#);
                };
                if is_owner_elevation_perm(&norm_perm) {
                    self.push_temp_audit(
                        now_unix_secs,
                        &granter_canon,
                        "temp_grant_escalation_blocked",
                        &grantee_canon,
                        &format!("blocked: owner-level permission '{norm_perm}' forbidden"),
                    );
                    return build_json_response(
                        403,
                        r#"{"error":"forbidden: wildcard '*' and owner/superadmin permissions cannot be granted temporarily"}"#,
                    );
                }
                if !identity.role.allows(AdminRole::Superadmin) {
                    let held = self.admin_permanent_perms.get(&granter_canon);
                    let allowed = !is_superadmin_only_perm(&norm_perm)
                        && held.is_some_and(|set| granter_holds_perm(set, &norm_perm));
                    if !allowed {
                        self.push_temp_audit(
                            now_unix_secs,
                            &granter_canon,
                            "temp_grant_escalation_blocked",
                            &grantee_canon,
                            &format!("blocked: granter lacks permanent permission '{norm_perm}'"),
                        );
                        return build_json_response(
                            403,
                            r#"{"error":"forbidden: granter cannot grant permissions they do not permanently hold"}"#,
                        );
                    }
                }
                PanelTempGrantKind::Permission(norm_perm)
            }
            _ => {
                return build_json_response(
                    400,
                    r#"{"error":"kind must be 'role' or 'perm'"}"#,
                );
            }
        };

        // Optional recurring UTC shift.
        let shift = if let Some(mask_u64) = parse_json_u64(body, "shift_days_mask") {
            let Ok(mask) = u8::try_from(mask_u64) else {
                return build_json_response(400, r#"{"error":"invalid shift_days_mask"}"#);
            };
            let Some(start_hhmm) = parse_json_str(body, "shift_start_hhmm") else {
                return build_json_response(400, r#"{"error":"missing shift_start_hhmm"}"#);
            };
            let Some(end_hhmm) = parse_json_str(body, "shift_end_hhmm") else {
                return build_json_response(400, r#"{"error":"missing shift_end_hhmm"}"#);
            };
            let (Ok(s_min), Ok(e_min)) = (parse_hhmm(&start_hhmm), parse_hhmm(&end_hhmm)) else {
                return build_json_response(400, r#"{"error":"shift times must be HH:MM UTC"}"#);
            };
            match PanelRecurringShift::new(mask, s_min, e_min) {
                Ok(sh) => Some(sh),
                Err(msg) => {
                    return build_json_response(
                        400,
                        &format!(r#"{{"error":"{}"}}"#, escape_json_str(msg)),
                    );
                }
            }
        } else {
            None
        };

        self.sweep_expired_temp_grants(now_unix_secs);
        let active_count = self
            .temp_grants
            .values()
            .filter(|g| !g.is_terminal_at(now_unix_secs))
            .count();
        if active_count >= MAX_ACTIVE_TEMP_GRANTS {
            return build_json_response(429, r#"{"error":"maximum active temporary grants reached"}"#);
        }

        let mut raw_id = [0u8; 16];
        if getrandom::fill(&mut raw_id).is_err() {
            return build_json_response(500, r#"{"error":"entropy unavailable"}"#);
        }
        let id = format!("tmp_{}", hex_encode(&raw_id));
        let reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 256))
            .unwrap_or_default();

        let grant = PanelTempGrant {
            id: id.clone(),
            grantee_canonical_id: grantee_canon.clone(),
            grantee_display: grantee_raw.trim().to_owned(),
            kind,
            starts_at_unix_secs: starts_at,
            ends_at_unix_secs: ends_at,
            shift,
            granted_by: granter_canon.clone(),
            granted_at_unix_secs: now_unix_secs,
            reason: reason.clone(),
            revoked_at_unix_secs: None,
            revoked_by: None,
            revoke_reason: None,
            expiry_audited: false,
        };
        let detail = format!(
            "id={} {}:{} window={}..{} reason={}",
            grant.id,
            grant.kind.tag(),
            grant.kind.value(),
            starts_at,
            ends_at,
            reason
        );
        self.temp_grants.insert(id.clone(), grant.clone());
        self.temp_order.push_back(id);
        while self.temp_grants.len() > MAX_STORED_TEMP_GRANTS {
            if let Some(pos) = self.temp_order.iter().position(|gid| {
                self.temp_grants
                    .get(gid)
                    .is_some_and(|g| g.is_terminal_at(now_unix_secs))
            }) {
                if let Some(old) = self.temp_order.remove(pos) {
                    self.temp_grants.remove(&old);
                }
            } else {
                break;
            }
        }
        self.push_temp_audit(
            now_unix_secs,
            &granter_canon,
            "temp_grant_created",
            &grantee_canon,
            &detail,
        );
        audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "temp_grant_created",
            &grantee_canon,
            &detail,
        );
        build_json_response(
            200,
            &format!(
                r#"{{"ok":true,"grant_id":"{}","grant":{}}}"#,
                escape_json_str(&grant.id),
                grant.to_json(now_unix_secs)
            ),
        )
    }

    fn handle_revoke_temp_grant(
        &mut self,
        identity: &AdminIdentity,
        audit: &mut AuditBuffer,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        if !identity.role.allows(AdminRole::Admin) {
            return build_json_response(
                403,
                r#"{"error":"forbidden: permanent admin or superadmin role required to revoke"}"#,
            );
        }
        let Ok(revoker_norm) = normalize_actor(&identity.username) else {
            return build_json_response(400, r#"{"error":"invalid revoker identity"}"#);
        };
        let revoker_canon = self.resolve_canonical(&revoker_norm);
        let Some(grant_id) = parse_json_str(body, "grant_id") else {
            return build_json_response(400, r#"{"error":"missing grant_id"}"#);
        };
        let reason = parse_json_str(body, "reason")
            .map(|r| sanitize_str(&r, 256))
            .unwrap_or_else(|| "Revoked via WebPanel".to_owned());

        let Some(existing) = self.temp_grants.get(&grant_id).cloned() else {
            return build_json_response(404, r#"{"error":"temporary grant not found"}"#);
        };
        if existing.revoked_at_unix_secs.is_some() {
            return build_json_response(409, r#"{"error":"temporary grant is already revoked"}"#);
        }
        if now_unix_secs >= existing.ends_at_unix_secs {
            return build_json_response(410, r#"{"error":"temporary grant has already expired"}"#);
        }
        let live_granted_by = self.resolve_canonical(&existing.granted_by);
        if !identity.role.allows(AdminRole::Superadmin) && live_granted_by != revoker_canon {
            let allowed = match &existing.kind {
                PanelTempGrantKind::Role(r) => identity.role.allows(*r),
                PanelTempGrantKind::Permission(p) => {
                    !is_superadmin_only_perm(p)
                        && self
                            .admin_permanent_perms
                            .get(&revoker_canon)
                            .is_some_and(|set| granter_holds_perm(set, p))
                }
            };
            if !allowed {
                return build_json_response(
                    403,
                    r#"{"error":"forbidden: cannot revoke grant above your own permanent authority"}"#,
                );
            }
        }

        let Some(slot) = self.temp_grants.get_mut(&grant_id) else {
            return build_json_response(404, r#"{"error":"temporary grant not found"}"#);
        };
        slot.revoked_at_unix_secs = Some(now_unix_secs);
        slot.revoked_by = Some(revoker_canon.clone());
        slot.revoke_reason = Some(reason.clone());
        let updated = slot.clone();

        let detail = format!(
            "id={} {}:{} reason={}",
            updated.id,
            updated.kind.tag(),
            updated.kind.value(),
            reason
        );
        self.push_temp_audit(
            now_unix_secs,
            &revoker_canon,
            "temp_grant_revoked",
            &updated.grantee_canonical_id,
            &detail,
        );
        audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "temp_grant_revoked",
            &updated.grantee_canonical_id,
            &detail,
        );
        build_json_response(
            200,
            &format!(r#"{{"ok":true,"grant":{}}}"#, updated.to_json(now_unix_secs)),
        )
    }

    fn handle_check_temp_permission(
        &mut self,
        identity: &AdminIdentity,
        body: &str,
        now_unix_secs: u64,
    ) -> Vec<u8> {
        let req_role = parse_json_str(body, "required_role")
            .and_then(|r| AdminRole::parse_role(&r))
            .unwrap_or(AdminRole::Viewer);
        let req_perm = parse_json_str(body, "permission");
        let eff = self.effective_role_for(identity, now_unix_secs);
        let allowed = self.is_route_allowed_at(
            identity,
            req_role,
            req_perm.as_deref(),
            now_unix_secs,
        );
        build_json_response(
            200,
            &format!(
                r#"{{"ok":true,"username":"{}","permanent_role":"{}","effective_role":"{}","allowed":{},"checked_unix_secs":{}}}"#,
                escape_json_str(&identity.username),
                identity.role.as_str(),
                eff.as_str(),
                allowed,
                now_unix_secs
            ),
        )
    }
}

fn normalize_perm_token(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid permission token");
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn is_owner_elevation_perm(norm: &str) -> bool {
    const OWNER_SENTINELS: &[&str] = &[
        "owner",
        "owner.all",
        "superadmin",
        "superadmin.all",
        "root",
        "root.all",
    ];
    norm.starts_with("owner.")
        || norm.starts_with("superadmin.")
        || norm.starts_with("root.")
        || OWNER_SENTINELS
            .iter()
            .any(|sentinel| perm_pattern_matches(norm, sentinel))
}

fn is_superadmin_only_perm(norm: &str) -> bool {
    const SUPERADMIN_SENTINELS: &[&str] = &[
        "admin.accounts",
        "admin.accounts.modify",
        "admin.approval_policy",
        "admin.approval_policy.modify",
        "ace",
        "ace.add",
        "command.console",
        "console",
    ];
    norm.starts_with("admin.accounts")
        || norm.starts_with("admin.approval_policy")
        || norm.starts_with("ace.")
        || norm.starts_with("command.console")
        || norm.starts_with("console.")
        || SUPERADMIN_SENTINELS
            .iter()
            .any(|sentinel| perm_pattern_matches(norm, sentinel))
}

fn perm_pattern_matches(pattern: &str, object: &str) -> bool {
    if pattern == "*" || pattern == object {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        if object == prefix {
            return true;
        }
        return object
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'));
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return object.starts_with(prefix);
    }
    false
}

fn granter_holds_perm(held: &BTreeSet<String>, requested: &str) -> bool {
    for h in held {
        if h == "*" || h == requested {
            return true;
        }
        if let Some(hp) = h.strip_suffix(".*") {
            if let Some(rp) = requested.strip_suffix(".*") {
                if rp == hp || rp.strip_prefix(hp).is_some_and(|r| r.starts_with('.')) {
                    return true;
                }
            } else if let Some(rp) = requested.strip_suffix('*') {
                if rp.strip_prefix(hp).is_some_and(|r| r.starts_with('.')) {
                    return true;
                }
            } else if perm_pattern_matches(h, requested) {
                return true;
            }
        } else if let Some(hp) = h.strip_suffix('*') {
            if let Some(rp) = requested.strip_suffix('*') {
                if rp.starts_with(hp) {
                    return true;
                }
            } else if requested.starts_with(hp) {
                return true;
            }
        }
    }
    false
}

fn parse_hhmm(raw: &str) -> Result<u16, &'static str> {
    let (h_s, m_s) = raw.trim().split_once(':').ok_or("expected HH:MM")?;
    let h = h_s.parse::<u16>().map_err(|_| "invalid hour")?;
    let m = m_s.parse::<u16>().map_err(|_| "invalid minute")?;
    if h >= 24 || m >= 60 {
        return Err("invalid HH:MM range");
    }
    Ok(h * 60 + m)
}

/// Computes the exact same domain-separated, length-prefixed BLAKE3 proposal hash as `americasm-server`.
pub fn compute_proposal_hash(
    action: &str,
    target: &str,
    reason: &str,
    params: &BTreeMap<String, String>,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PROPOSAL_HASH_DOMAIN);
    hash_lp(&mut hasher, action.as_bytes());
    hash_lp(&mut hasher, target.as_bytes());
    hash_lp(&mut hasher, reason.as_bytes());
    hasher.update(&(params.len() as u64).to_le_bytes());
    for (k, v) in params {
        hash_lp(&mut hasher, k.as_bytes());
        hash_lp(&mut hasher, v.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

fn hash_lp(h: &mut blake3::Hasher, data: &[u8]) {
    h.update(&(data.len() as u64).to_le_bytes());
    h.update(data);
}

fn default_sensitive_actions() -> BTreeSet<String> {
    [
        "ban_permanent",
        "unban",
        "mass_kick",
        "stop_resource",
        "upload_resource",
        "console_command",
        "modify_whitelist",
        "modify_server_policy",
        "modify_admin_account",
        "modify_permissions",
        "schedule_restart",
        "modify_approval_policy",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn normalize_actor(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid admin actor");
    }
    let lower = trimmed.to_ascii_lowercase();
    if FORBIDDEN_GENERIC_ACTORS.contains(&lower.as_str()) {
        return Err("generic actors cannot participate in two-person approval");
    }
    if lower == "superadmin" {
        return Ok("owner".to_owned());
    }
    Ok(lower)
}

fn normalize_action(raw: &str) -> Result<String, &'static str> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() || norm.len() > 64 {
        return Err("action must be 1..=64 characters");
    }
    let mapped = match norm.as_str() {
        "permanent_ban" => "ban_permanent",
        "console" => "console_command",
        "whitelist" => "modify_whitelist",
        "server_policy" => "modify_server_policy",
        "admin_account" => "modify_admin_account",
        "permissions" => "modify_permissions",
        "backup" => "trigger_backup",
        "approval_policy" => "modify_approval_policy",
        other => other,
    };
    if mapped
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        Ok(mapped.to_owned())
    } else {
        Err("action contains invalid characters")
    }
}

fn required_approver_role_for_action(action: &str) -> AdminRole {
    match action {
        "modify_approval_policy"
        | "modify_admin_account"
        | "modify_permissions"
        | "console_command" => AdminRole::Superadmin,
        "ban_permanent" | "unban" | "mass_kick" => AdminRole::Moderator,
        _ => AdminRole::Admin,
    }
}

fn same_operator(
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

fn sanitize_str(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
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

pub(crate) fn checked_proposal_params(
    body: &str,
) -> Result<BTreeMap<String, String>, &'static str> {
    if crate::http::has_duplicate_json_field(body, "params") {
        return Err("duplicate params");
    }
    let mut params = parse_json_params_object(body);
    // The generic parser converts scalars to strings and trims controls. Verify the
    // original value and hash exactly the same identity that execution will use.
    if crate::http::has_json_field(body, "params") {
        let raw = find_top_level_json_field(body, "params").ok_or("invalid params")?;
        if raw.starts_with('{') {
            let object = crate::json_object_prefix(raw).ok_or("invalid params")?;
            match crate::moderation_identity(object)? {
                Some(id) => {
                    if params.len() == 32 && !params.contains_key(crate::EXPECTED_IDENTITY) {
                        return Err("too many params");
                    }
                    params.insert(crate::EXPECTED_IDENTITY.to_owned(), id);
                }
                None if params.contains_key(crate::EXPECTED_IDENTITY) => {
                    return Err("invalid expected_identity_id");
                }
                None => {}
            }
        }
    }
    Ok(params)
}

/// Parses a flat `"params":{...}` top-level JSON object safely without external deps.
/// Tracks string literals, escapes, and nesting depth so embedded `"params"` inside strings
/// cannot spoof the field.
fn parse_json_params_object(body: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(after) = find_top_level_json_field(body, "params") else {
        return out;
    };
    let Some(inner_start) = after.strip_prefix('{') else {
        return out;
    };
    let mut i = 0usize;
    let bytes = inner_start.as_bytes();
    while i < bytes.len() && out.len() < 32 {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'}' {
            break;
        }
        let Some((key, next_i)) = read_json_quoted(inner_start, i) else {
            break;
        };
        i = next_i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            break;
        }
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        let Some((val, after_val)) = read_json_scalar(inner_start, i) else {
            break;
        };
        i = after_val;
        if !key.is_empty()
            && key.len() <= 64
            && !key.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            out.insert(key, sanitize_str(&val, 512));
        }
    }
    out
}

fn find_top_level_json_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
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
                let (text, next_i) = read_json_quoted(json, i)?;
                i = next_i;
                if depth == 1 && text == key {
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

fn read_json_scalar(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    match bytes.get(start)? {
        b'"' => read_json_quoted(s, start),
        _ => {
            let mut end = start;
            while end < bytes.len()
                && !matches!(bytes[end], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                end += 1;
            }
            if end == start {
                return None;
            }
            Some((s[start..end].to_owned(), end))
        }
    }
}

fn read_json_quoted(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        i += ch.len_utf8();
        match ch {
            '\\' => {
                let esc = s[i..].chars().next()?;
                i += esc.len_utf8();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            }
            '"' => return Some((out, i)),
            c => out.push(c),
        }
    }
    None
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
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthManager;
    use std::time::Instant;

    fn split_http(resp: &[u8]) -> (u16, String, String) {
        let s = String::from_utf8(resp.to_vec()).expect("utf8 http response");
        let (hdr, body) = s.split_once("\r\n\r\n").expect("http split");
        let status = hdr
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .expect("status");
        (status, hdr.to_owned(), body.to_owned())
    }

    #[test]
    fn f18_webpanel_disabled_by_default_executes_directly() {
        let mut state = AuthzFeaturesState::new();
        let mut audit = AuditBuffer::new();
        let owner = AdminIdentity {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
        };
        let resp = state
            .handle_route(
                &owner,
                Some("owner-secret-token"),
                None,
                &mut audit,
                "POST",
                "/api/approvals/propose",
                r##"{"action":"ban_permanent","target":"#5","reason":"cheat"}"##,
                1_700_000_000,
            )
            .expect("route handled");
        let (status, _, body) = split_http(&resp);
        assert_eq!(status, 200);
        assert!(body.contains(r#""status":"execute_directly""#));
    }

    #[test]
    fn f18_webpanel_blocks_second_session_self_approval_and_enforces_hash_and_single_exec() {
        let mut auth = AuthManager::new("owner-token-12345678");
        auth.upsert_account("alice", AdminRole::Admin, "alice-token-12345678")
            .unwrap();
        auth.upsert_account("bob", AdminRole::Admin, "bob-token-1234567890")
            .unwrap();

        let now = Instant::now();
        let owner = AdminIdentity {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
        };
        let alice = AdminIdentity {
            username: "alice".to_owned(),
            role: AdminRole::Admin,
        };
        let bob = AdminIdentity {
            username: "bob".to_owned(),
            role: AdminRole::Admin,
        };

        // Alice opens TWO distinct sessions (two browser tabs/cookies).
        let alice_sess1 = auth.create_session_for(alice.clone(), now).unwrap();
        let alice_sess2 = auth.create_session_for(alice.clone(), now).unwrap();
        assert_ne!(alice_sess1, alice_sess2);
        let bob_sess = auth.create_session_for(bob.clone(), now).unwrap();

        let mut state = AuthzFeaturesState::new();
        let mut audit = AuditBuffer::new();

        // Owner enables dual control.
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &owner,
                    Some("owner-token-12345678"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/approvals/policy",
                    r#"{"enabled":true,"default_ttl_secs":300,"reason":"enable dual control"}"#,
                    1_700_000_000,
                )
                .unwrap(),
        );
        assert_eq!(st, 200);

        // Alice (session 1) proposes permanent ban.
        let (st, _, body) = split_http(
            &state
                .handle_route(
                    &alice,
                    None,
                    Some(&alice_sess1),
                    &mut audit,
                    "POST",
                    "/api/approvals/propose",
                    r##"{"action":"ban_permanent","target":"#9","reason":"aimbot","params":{"player_id":"9"}}"##,
                    1_700_000_010,
                )
                .unwrap(),
        );
        assert_eq!(st, 202);
        let prop_id = parse_json_str(&body, "proposal_id").expect("proposal id");
        let prop_hash = parse_json_str(&body, "proposal_hash").expect("proposal hash");

        // Attack 1: Alice tries to self-approve from session 2 -> MUST BE 403!
        let (st, _, err_body) = split_http(
            &state
                .handle_route(
                    &alice,
                    None,
                    Some(&alice_sess2),
                    &mut audit,
                    "POST",
                    "/api/approvals/approve",
                    &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{prop_hash}"}}"#),
                    1_700_000_015,
                )
                .unwrap(),
        );
        assert_eq!(st, 403);
        assert!(err_body.contains("self-approval is forbidden"));

        // Attack 2: Bob approves with wrong hash -> 409!
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &bob,
                    None,
                    Some(&bob_sess),
                    &mut audit,
                    "POST",
                    "/api/approvals/approve",
                    &format!(
                        r#"{{"proposal_id":"{prop_id}","proposal_hash":"0000000000000000000000000000000000000000000000000000000000000000"}}"#
                    ),
                    1_700_000_020,
                )
                .unwrap(),
        );
        assert_eq!(st, 409);

        // Bob approves with exact hash -> 200!
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &bob,
                    None,
                    Some(&bob_sess),
                    &mut audit,
                    "POST",
                    "/api/approvals/approve",
                    &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{prop_hash}"}}"#),
                    1_700_000_025,
                )
                .unwrap(),
        );
        assert_eq!(st, 200);

        // Execute once -> 200 (via real executor closure)!
        let mut exec_count = 0usize;
        let (st, _, _) = split_http(
            &state
                .handle_route_with_executor(
                    &alice,
                    None,
                    Some(&alice_sess1),
                    &mut audit,
                    "POST",
                    "/api/approvals/execute",
                    &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{prop_hash}"}}"#),
                    1_700_000_030,
                    |action, target, _params| {
                        exec_count += 1;
                        Ok(format!("executed {action} on {target}"))
                    },
                )
                .unwrap(),
        );
        assert_eq!(st, 200);
        assert_eq!(exec_count, 1);

        // Replay execute -> 409 Conflict (executor must NOT run a second time)!
        let (st, _, _) = split_http(
            &state
                .handle_route_with_executor(
                    &alice,
                    None,
                    Some(&alice_sess1),
                    &mut audit,
                    "POST",
                    "/api/approvals/execute",
                    &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{prop_hash}"}}"#),
                    1_700_000_035,
                    |_action, _target, _params| {
                        exec_count += 1;
                        Ok("must not run twice".to_owned())
                    },
                )
                .unwrap(),
        );
        assert_eq!(st, 409);
        assert_eq!(exec_count, 1);

        // Weakening active policy requires second-person approval (202), and "superadmin" alias cannot self-approve "owner"!
        let (st, _, pol_body) = split_http(
            &state
                .handle_route(
                    &owner,
                    Some("owner-token-12345678"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/approvals/policy",
                    r#"{"enabled":false,"reason":"try disable"}"#,
                    1_700_000_040,
                )
                .unwrap(),
        );
        assert_eq!(st, 202);
        let pol_prop_id = parse_json_str(&pol_body, "proposal_id").unwrap();
        let pol_prop_hash = parse_json_str(&pol_body, "proposal_hash").unwrap();
        assert!(state.policy().enabled);

        let superadmin_alias = AdminIdentity {
            username: "superadmin".to_owned(),
            role: AdminRole::Superadmin,
        };
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &superadmin_alias,
                    None,
                    Some("different-session-cookie"),
                    &mut audit,
                    "POST",
                    "/api/approvals/approve",
                    &format!(r#"{{"proposal_id":"{pol_prop_id}","proposal_hash":"{pol_prop_hash}"}}"#),
                    1_700_000_045,
                )
                .unwrap(),
        );
        assert_eq!(st, 403, "superadmin alias must not self-approve owner proposal");
    }

    #[test]
    fn moderation_guard_preserves_exact_identity_and_legacy_omission() {
        assert_eq!(crate::moderation_guard("{}").unwrap(), "");
        let input = r#"{"expected_identity_id":"A\"B\\\u00e5"}"#;
        let guard = crate::moderation_guard(input).unwrap();
        assert_eq!(guard, r#","expected_identity_id":"A\"B\\å""#);
        let params = checked_proposal_params(&format!(r#"{{"params":{input}}}"#)).unwrap();
        assert_eq!(params[crate::EXPECTED_IDENTITY], "A\"B\\å");
        let boundary = format!(r#"{{"expected_identity_id":"{}"}}"#, "å".repeat(128));
        assert!(crate::moderation_guard(&boundary).is_ok());
    }

    #[test]
    fn moderation_guard_rejects_malformed_values_before_sanitizing_or_forwarding() {
        for input in [
            r#"{"expected_identity_id":null}"#,
            r#"{"expected_identity_id":123}"#,
            r#"{"expected_identity_id":true}"#,
            r#"{"expected_identity_id":[]}"#,
            r#"{"expected_identity_id":{}}"#,
            r#"{"expected_identity_id":""}"#,
            r#"{"expected_identity_id":" a"}"#,
            r#"{"expected_identity_id":"a "}"#,
            r#"{"expected_identity_id":"a\u0000b"}"#,
            r#"{"expected_identity_id":"a","expected_identity_\u0069d":"b"}"#,
            &format!(r#"{{"expected_identity_id":"{}a"}}"#, "å".repeat(128)),
        ] {
            assert!(crate::moderation_guard(input).is_err(), "{input}");
            assert!(checked_proposal_params(&format!(r#"{{"params":{input}}}"#)).is_err(), "{input}");
        }
    }

    #[test]
    fn f18_params_parser_ignores_spoofed_embedded_params_and_tracks_exec_failure() {
        let spoofed = r#"{"reason":"ignoring \"params\":{\"evil\":\"1\"}","params":{"player_id":42,"permanent":true}}"#;
        let parsed = parse_json_params_object(spoofed);
        assert_eq!(parsed.get("evil"), None);
        assert_eq!(parsed.get("player_id").map(String::as_str), Some("42"));
        assert_eq!(parsed.get("permanent").map(String::as_str), Some("true"));

        let mut state = AuthzFeaturesState::new();
        let mut audit = AuditBuffer::new();
        let owner = AdminIdentity {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
        };
        let alice = AdminIdentity {
            username: "alice".to_owned(),
            role: AdminRole::Admin,
        };
        let bob = AdminIdentity {
            username: "bob".to_owned(),
            role: AdminRole::Admin,
        };
        let _ = state.handle_route(
            &owner,
            Some("tok-owner"),
            None,
            &mut audit,
            "POST",
            "/api/approvals/policy",
            r#"{"enabled":true}"#,
            100,
        );
        let (_, _, body) = split_http(
            &state
                .handle_route(
                    &alice,
                    Some("tok-alice"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/approvals/propose",
                    r##"{"action":"stop_resource","target":"americasm-economy","reason":"test"}"##,
                    105,
                )
                .unwrap(),
        );
        let pid = parse_json_str(&body, "proposal_id").unwrap();
        let phash = parse_json_str(&body, "proposal_hash").unwrap();
        let _ = state.handle_route(
            &bob,
            Some("tok-bob"),
            None,
            &mut audit,
            "POST",
            "/api/approvals/approve",
            &format!(r#"{{"proposal_id":"{pid}","proposal_hash":"{phash}"}}"#),
            110,
        );
        let (st, _, fail_body) = split_http(&state.handle_execute_with(
            &alice,
            Some("tok-alice"),
            None,
            &mut audit,
            &format!(r#"{{"proposal_id":"{pid}","proposal_hash":"{phash}"}}"#),
            115,
            |_, _, _| Err("upstream returned 500".to_owned()),
        ));
        assert_eq!(st, 502);
        assert!(fail_body.contains("execution_failed"));
    }

    #[test]
    fn f20_webpanel_mid_session_expiration_revocation_and_anti_escalation_without_logout() {
        let mut auth = AuthManager::new("owner-token-12345678");
        auth.upsert_account("viewer_pat", AdminRole::Viewer, "pat-token-1234567890")
            .unwrap();
        auth.upsert_account("admin_sue", AdminRole::Admin, "sue-token-1234567890")
            .unwrap();

        let t0 = Instant::now();
        let owner = AdminIdentity {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
        };
        let pat = AdminIdentity {
            username: "viewer_pat".to_owned(),
            role: AdminRole::Viewer,
        };
        let sue = AdminIdentity {
            username: "admin_sue".to_owned(),
            role: AdminRole::Admin,
        };

        // Pat logs in ONCE -> receives a 12-hour session cookie (`SESSION_TTL = 12h`).
        let pat_session = auth.create_session_for(pat.clone(), t0).unwrap();
        assert_eq!(auth.verify_session_identity(&pat_session, t0), Some(pat.clone()));

        let mut state = AuthzFeaturesState::new();
        state
            .set_admin_permanent_permissions("admin_sue", BTreeSet::from(["command.kick".to_owned()]))
            .unwrap();
        let mut audit = AuditBuffer::new();

        // Owner grants Pat temporary Admin role for [1_700_000_100, 1_700_000_700) UTC.
        let (st, _, body) = split_http(
            &state
                .handle_route(
                    &owner,
                    Some("owner-token-12345678"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/temp-permissions/grant",
                    r#"{"grantee":"viewer_pat","kind":"role","value":"admin","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700,"reason":"on-call"}"#,
                    1_700_000_000,
                )
                .unwrap(),
        );
        assert_eq!(st, 200);
        let grant_id = parse_json_str(&body, "grant_id").expect("grant_id");

        // During active window using the SAME 12-hour session cookie:
        // Pat's effective role is Admin, so Admin routes are allowed!
        assert_eq!(auth.verify_session_identity(&pat_session, t0), Some(pat.clone()));
        assert_eq!(state.effective_role_for(&pat, 1_700_000_200), AdminRole::Admin);
        assert!(state.is_route_allowed_at(&pat, AdminRole::Admin, None, 1_700_000_200));

        // ANTI-ESCALATION 1: Even while Pat has temporary Admin role, Pat CANNOT mint temporary grants for others!
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &pat,
                    None,
                    Some(&pat_session),
                    &mut audit,
                    "POST",
                    "/api/temp-permissions/grant",
                    r#"{"grantee":"bob","kind":"role","value":"moderator","starts_at_unix_secs":1700000200,"ends_at_unix_secs":1700000900,"reason":"launder"}"#,
                    1_700_000_200,
                )
                .unwrap(),
        );
        assert_eq!(st, 403, "temporary admin must not mint new temporary grants");

        // ANTI-ESCALATION 2: Owner cannot grant superadmin/owner or "*" or >30 days!
        for bad_payload in [
            r#"{"grantee":"viewer_pat","kind":"role","value":"superadmin","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700}"#,
            r#"{"grantee":"viewer_pat","kind":"perm","value":"*","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700}"#,
            r#"{"grantee":"viewer_pat","kind":"role","value":"moderator","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1703000000}"#,
        ] {
            let (st, _, _) = split_http(
                &state
                    .handle_route(
                        &owner,
                        Some("owner-token-12345678"),
                        None,
                        &mut audit,
                        "POST",
                        "/api/temp-permissions/grant",
                        bad_payload,
                        1_700_000_200,
                    )
                    .unwrap(),
            );
            assert_eq!(st, 403, "must reject escalation payload: {bad_payload}");
        }

        // ANTI-ESCALATION 3: Admin Sue (holds `command.kick`) cannot grant `command.ban` or self-grant!
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &sue,
                    Some("sue-token-1234567890"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/temp-permissions/grant",
                    r#"{"grantee":"viewer_pat","kind":"perm","value":"command.ban","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700}"#,
                    1_700_000_200,
                )
                .unwrap(),
        );
        assert_eq!(st, 403);
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &sue,
                    Some("sue-token-1234567890"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/temp-permissions/grant",
                    r#"{"grantee":"admin_sue","kind":"perm","value":"command.kick","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700}"#,
                    1_700_000_200,
                )
                .unwrap(),
        );
        assert_eq!(st, 403);

        // AUTOMATIC MID-SESSION EXPIRATION WITHOUT LOGOUT:
        // Pat's 12-hour session cookie is STILL valid, yet at T=700 Pat immediately drops back to Viewer!
        assert_eq!(auth.verify_session_identity(&pat_session, t0), Some(pat.clone()));
        assert_eq!(state.effective_role_for(&pat, 1_700_000_700), AdminRole::Viewer);
        assert!(!state.is_route_allowed_at(&pat, AdminRole::Admin, None, 1_700_000_700));
        assert!(state.is_route_allowed_at(&pat, AdminRole::Viewer, None, 1_700_000_700));

        // IMMEDIATE REVOCATION WITHOUT LOGOUT:
        let (st, _, body2) = split_http(
            &state
                .handle_route(
                    &owner,
                    Some("owner-token-12345678"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/temp-permissions/grant",
                    r#"{"grantee":"viewer_pat","kind":"perm","value":"command.kick","starts_at_unix_secs":1700001000,"ends_at_unix_secs":1700004000,"reason":"event"}"#,
                    1_700_001_000,
                )
                .unwrap(),
        );
        assert_eq!(st, 200);
        let perm_grant_id = parse_json_str(&body2, "grant_id").unwrap();
        assert!(state.is_route_allowed_at(&pat, AdminRole::Moderator, Some("command.kick"), 1_700_001_050));

        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &owner,
                    Some("owner-token-12345678"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/temp-permissions/revoke",
                    &format!(r#"{{"grant_id":"{perm_grant_id}","reason":"shift over"}}"#),
                    1_700_001_060,
                )
                .unwrap(),
        );
        assert_eq!(st, 200);
        assert!(!state.is_route_allowed_at(&pat, AdminRole::Moderator, Some("command.kick"), 1_700_001_061));
        assert!(!grant_id.is_empty());
    }

    #[test]
    fn f18_in_handler_rbac_blocks_low_role_propose_execute_and_audit_routes() {
        let mut state = AuthzFeaturesState::new();
        let mut audit = AuditBuffer::new();
        let owner = AdminIdentity {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
        };
        let viewer = AdminIdentity {
            username: "view_dan".to_owned(),
            role: AdminRole::Viewer,
        };
        let mod_user = AdminIdentity {
            username: "mod_sam".to_owned(),
            role: AdminRole::Moderator,
        };
        let _ = state.handle_route(
            &owner,
            Some("tok-owner"),
            None,
            &mut audit,
            "POST",
            "/api/approvals/policy",
            r#"{"enabled":true}"#,
            1_700_000_000,
        );

        // Viewer cannot read /api/approvals or /api/approvals/audit directly.
        let (st, _, _) = split_http(
            &state
                .handle_route(&viewer, Some("tok-v"), None, &mut audit, "GET", "/api/approvals", "", 1_700_000_005)
                .unwrap(),
        );
        assert_eq!(st, 403);
        let (st, _, _) = split_http(
            &state
                .handle_route(&viewer, Some("tok-v"), None, &mut audit, "GET", "/api/approvals/audit", "", 1_700_000_005)
                .unwrap(),
        );
        assert_eq!(st, 403);

        // Moderator cannot read /api/approvals/audit or propose Admin/Superadmin actions.
        let (st, _, _) = split_http(
            &state
                .handle_route(&mod_user, Some("tok-m"), None, &mut audit, "GET", "/api/approvals/audit", "", 1_700_000_005)
                .unwrap(),
        );
        assert_eq!(st, 403);
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &mod_user,
                    Some("tok-m"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/approvals/propose",
                    r#"{"action":"stop_resource","target":"americasm-economy","reason":"unauthorized"}"#,
                    1_700_000_010,
                )
                .unwrap(),
        );
        assert_eq!(st, 403, "moderator must not propose Admin-tier action");
        let (st, _, _) = split_http(
            &state
                .handle_route(
                    &mod_user,
                    Some("tok-m"),
                    None,
                    &mut audit,
                    "POST",
                    "/api/approvals/propose",
                    r#"{"action":"modify_admin_account","target":"bob","reason":"escalate"}"#,
                    1_700_000_011,
                )
                .unwrap(),
        );
        assert_eq!(st, 403, "moderator must not propose Superadmin-tier action");
    }

    #[test]
    fn f20_regression_trailing_wildcard_prefix_blocked_on_webpanel_grant() {
        let mut state = AuthzFeaturesState::new();
        state
            .set_admin_permanent_permissions(
                "admin_sue",
                BTreeSet::from(["admin.*".to_owned(), "ace.*".to_owned()]),
            )
            .unwrap();
        let mut audit = AuditBuffer::new();
        let owner = AdminIdentity {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
        };
        let sue = AdminIdentity {
            username: "admin_sue".to_owned(),
            role: AdminRole::Admin,
        };

        // Owner/Superadmin/Root wildcard prefix bypasses MUST be rejected even for Owner!
        for pat in ["o*", "ow*", "su*", "super*", "r*", "root*"] {
            let (st, _, _) = split_http(
                &state
                    .handle_route(
                        &owner,
                        Some("tok-owner"),
                        None,
                        &mut audit,
                        "POST",
                        "/api/temp-permissions/grant",
                        &format!(
                            r#"{{"grantee":"bob","kind":"perm","value":"{pat}","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700}}"#
                        ),
                        1_700_000_000,
                    )
                    .unwrap(),
            );
            assert_eq!(st, 403, "owner prefix wildcard {pat} must be rejected");
        }

        // Superadmin-only wildcard prefix bypasses MUST be rejected for non-superadmin Admin!
        for pat in ["admin.*", "admin*", "admin.a*", "a*", "ace*", "ac*"] {
            let (st, _, _) = split_http(
                &state
                    .handle_route(
                        &sue,
                        Some("tok-sue"),
                        None,
                        &mut audit,
                        "POST",
                        "/api/temp-permissions/grant",
                        &format!(
                            r#"{{"grantee":"bob","kind":"perm","value":"{pat}","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700}}"#
                        ),
                        1_700_000_000,
                    )
                    .unwrap(),
            );
            assert_eq!(st, 403, "superadmin-only prefix wildcard {pat} must be rejected for Admin");
        }
    }

    #[test]
    fn f18_js_asset_strict_csp_and_design_rules() {
        let resp = serve_authz_features_js();
        let (st, hdr, body) = split_http(&resp);
        assert_eq!(st, 200);
        assert!(hdr.contains("Content-Security-Policy: default-src 'self'"));
        assert!(!body.contains("innerHTML"));
        assert!(!body.contains("outerHTML"));
        assert!(!body.contains("insertAdjacentHTML"));
        assert!(!body.contains("eval("));
        assert!(!body.contains("linear-gradient"));
        assert!(!body.contains("radial-gradient"));
        assert!(!body.contains("conic-gradient"));
        assert!(!body.contains("box-shadow"));
    }
}

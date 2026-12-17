//! Built-in Whitelist Applications engine & SQLite persistence (F02).
//!
//! Guarantees:
//! - Opt-in by server owner (`enabled: false` by default).
//! - Bound strictly to verified Ed25519 player identities (`cta:<32-hex>`), never display names.
//! - Anti-replay nonce cache + 120 s skew window + cross-server `server_id` binding.
//! - Strict `Pending -> Accepted | Rejected | Withdrawn` state machine with optimistic concurrency
//!   (`revision`) and automatic expiry enforcement before any approval can succeed.
//! - Live RBAC permission re-checks (`ReviewerRole`) on every review/config/delete operation.
//! - Bounded queues/tables, configurable cooldowns, duplicate prevention, retention & manual
//!   deletion, decision notifications, and SSRF-safe redacted Discord webhook notifications
//!   dispatched off the 30 Hz game tick via [`crate::webhook::WebhookHandle`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use americasm_browser::whitelist_client::{
    APP_SIGNATURE_MAX_SKEW_SECS, ApplicantStatusResponse, ApplicationAnswer, ApplicationFormField,
    ApplicationFormSpec, ApplicationStatus, BrowserApplicationRecord, BrowserDecisionNotification,
    FormFieldType, JsonReader, MAX_DECISION_NOTE_LEN, MAX_FORM_FIELDS, MAX_INTRO_TEXT_LEN,
    SignedApplicationStatusQuery, SignedApplicationSubmit, SignedApplicationWithdraw,
    SignedNotificationAck, encode_applicant_status_json, encode_application_record_json,
    encode_form_field_json, encode_form_spec_json, has_forbidden_control,
    parse_form_fields_json_array, push_json_str,
};
use americasm_proto::PlayerIdentityId;
use americasm_scripting::HttpBridge;
use rusqlite::{Connection, OptionalExtension, params};

use crate::webhook::{WebhookHandle, parse_and_validate_webhook_url};

/// Hard cap on total stored applications in memory (prevents unbounded growth).
pub const MAX_STORED_APPLICATIONS: usize = 4_096;

/// Hard cap on tracked anti-replay nonces.
pub const MAX_REPLAY_NONCES: usize = 4_096;

/// Hard cap on stored decision notifications per Ed25519 identity.
pub const MAX_NOTIFICATIONS_PER_IDENTITY: usize = 32;

/// Hard cap on total stored decision notifications across all identities.
pub const MAX_TOTAL_NOTIFICATIONS: usize = 8_192;

/// Default rejection cooldown (24 hours).
pub const DEFAULT_COOLDOWN_SECS: u64 = 24 * 60 * 60;

/// Default withdrawal cooldown (1 hour).
pub const DEFAULT_WITHDRAW_COOLDOWN_SECS: u64 = 60 * 60;

/// Maximum configurable cooldown (30 days).
pub const MAX_COOLDOWN_SECS: u64 = 30 * 24 * 60 * 60;

/// Default pending application expiry (14 days).
pub const DEFAULT_EXPIRY_SECS: u64 = 14 * 24 * 60 * 60;

/// Maximum configurable expiry (180 days).
pub const MAX_EXPIRY_SECS: u64 = 180 * 24 * 60 * 60;

/// Default terminal record retention window (90 days).
pub const DEFAULT_RETENTION_SECS: u64 = 90 * 24 * 60 * 60;

/// Maximum configurable retention window (365 days).
pub const MAX_RETENTION_SECS: u64 = 365 * 24 * 60 * 60;

/// Allowed Discord webhook hosts enforced alongside SSRF IP filtering.
pub const ALLOWED_DISCORD_WEBHOOK_HOSTS: &[&str] = &[
    "discord.com",
    "discordapp.com",
    "ptb.discord.com",
    "canary.discord.com",
];

/// RBAC tier aligned 1:1 with `americasm-webpanel::AdminRole`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ReviewerRole {
    Viewer = 1,
    Moderator = 2,
    Admin = 3,
    Superadmin = 4,
}

impl ReviewerRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Moderator => "moderator",
            Self::Admin => "admin",
            Self::Superadmin => "superadmin",
        }
    }

    pub fn parse_role(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "viewer" => Some(Self::Viewer),
            "moderator" | "mod" => Some(Self::Moderator),
            "admin" => Some(Self::Admin),
            "superadmin" | "owner" => Some(Self::Superadmin),
            _ => None,
        }
    }

    #[inline]
    pub fn allows(self, required: Self) -> bool {
        self >= required
    }
}

/// Live caller authorization context passed to every admin operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewerContext {
    pub actor: String,
    pub role: ReviewerRole,
}

impl ReviewerContext {
    pub fn new(actor: impl Into<String>, role: ReviewerRole) -> Self {
        let raw = actor.into();
        let clean: String = raw
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        Self {
            actor: if clean.is_empty() {
                "admin".to_owned()
            } else {
                clean
            },
            role,
        }
    }
}

/// Server-owner configurable whitelist application settings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WhitelistAppConfig {
    /// Opt-in flag: disabled by default so private servers without apps are unaffected.
    pub enabled: bool,
    pub intro_text: String,
    pub fields: Vec<ApplicationFormField>,
    pub cooldown_secs: u64,
    pub withdraw_cooldown_secs: u64,
    pub expiry_secs: u64,
    pub retention_secs: u64,
    pub auto_whitelist_on_accept: bool,
    pub discord_webhook_url: Option<String>,
    pub notify_discord_on_submit: bool,
    pub notify_discord_on_decision: bool,
    pub min_review_role: ReviewerRole,
    pub min_config_role: ReviewerRole,
}

impl Default for WhitelistAppConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            intro_text: "Complete this form to apply for whitelist access on this server."
                .to_owned(),
            fields: default_form_fields(),
            cooldown_secs: DEFAULT_COOLDOWN_SECS,
            withdraw_cooldown_secs: DEFAULT_WITHDRAW_COOLDOWN_SECS,
            expiry_secs: DEFAULT_EXPIRY_SECS,
            retention_secs: DEFAULT_RETENTION_SECS,
            auto_whitelist_on_accept: true,
            discord_webhook_url: None,
            notify_discord_on_submit: true,
            notify_discord_on_decision: true,
            min_review_role: ReviewerRole::Admin,
            min_config_role: ReviewerRole::Admin,
        }
    }
}

/// Default starter form fields provided when a server owner opts into built-in applications.
pub fn default_form_fields() -> Vec<ApplicationFormField> {
    vec![
        ApplicationFormField {
            id: "character_concept".to_owned(),
            label: "Character Concept".to_owned(),
            field_type: FormFieldType::LongText,
            required: true,
            max_len: 600,
            options: Vec::new(),
            placeholder: "Describe your character background and roleplay goals.".to_owned(),
            help_text: "Help staff understand the story you want to bring to the server."
                .to_owned(),
        },
        ApplicationFormField {
            id: "experience".to_owned(),
            label: "Roleplay Experience".to_owned(),
            field_type: FormFieldType::Select,
            required: true,
            max_len: 64,
            options: vec![
                "New to roleplay".to_owned(),
                "Some experience".to_owned(),
                "Experienced roleplayer".to_owned(),
            ],
            placeholder: String::new(),
            help_text: "Select the option that best fits your background.".to_owned(),
        },
        ApplicationFormField {
            id: "agree_rules".to_owned(),
            label: "I agree to follow all server rules and staff guidance.".to_owned(),
            field_type: FormFieldType::Checkbox,
            required: true,
            max_len: 8,
            options: Vec::new(),
            placeholder: String::new(),
            help_text: "Required before submission.".to_owned(),
        },
    ]
}

impl WhitelistAppConfig {
    /// Validates all bounds, field uniqueness, and optional Discord webhook SSRF safety.
    pub fn validate(&self) -> Result<(), WhitelistAppError> {
        if self.intro_text.chars().count() > MAX_INTRO_TEXT_LEN
            || has_forbidden_control(&self.intro_text, true)
        {
            return Err(WhitelistAppError::InvalidConfig(
                "intro_text exceeds 512 characters or contains control characters".to_owned(),
            ));
        }
        if self.fields.is_empty() || self.fields.len() > MAX_FORM_FIELDS {
            return Err(WhitelistAppError::InvalidConfig(format!(
                "form must define 1..={MAX_FORM_FIELDS} fields"
            )));
        }
        let mut seen_ids = HashSet::new();
        for f in &self.fields {
            f.validate()
                .map_err(|e| WhitelistAppError::InvalidConfig(e.to_owned()))?;
            if !seen_ids.insert(f.id.clone()) {
                return Err(WhitelistAppError::InvalidConfig(format!(
                    "duplicate form field id '{}'",
                    f.id
                )));
            }
        }
        if self.cooldown_secs > MAX_COOLDOWN_SECS {
            return Err(WhitelistAppError::InvalidConfig(
                "cooldown_secs exceeds 30 days".to_owned(),
            ));
        }
        if self.withdraw_cooldown_secs > MAX_COOLDOWN_SECS {
            return Err(WhitelistAppError::InvalidConfig(
                "withdraw_cooldown_secs exceeds 30 days".to_owned(),
            ));
        }
        if self.expiry_secs > MAX_EXPIRY_SECS {
            return Err(WhitelistAppError::InvalidConfig(
                "expiry_secs exceeds 180 days".to_owned(),
            ));
        }
        if self.retention_secs > MAX_RETENTION_SECS {
            return Err(WhitelistAppError::InvalidConfig(
                "retention_secs exceeds 365 days".to_owned(),
            ));
        }
        if self.min_review_role < ReviewerRole::Moderator {
            return Err(WhitelistAppError::InvalidConfig(
                "min_review_role must be at least moderator (viewers are read-only)".to_owned(),
            ));
        }
        if self.min_config_role < ReviewerRole::Admin {
            return Err(WhitelistAppError::InvalidConfig(
                "min_config_role must be at least admin".to_owned(),
            ));
        }
        if let Some(url) = &self.discord_webhook_url {
            validate_discord_webhook_url(url)?;
        }
        Ok(())
    }

    /// Projects this config into the public form spec served to the Server Browser (never includes secrets).
    pub fn to_form_spec(&self, server_id: &str, server_name: &str) -> ApplicationFormSpec {
        ApplicationFormSpec {
            server_id: server_id.to_owned(),
            server_name: server_name.to_owned(),
            enabled: self.enabled,
            intro_text: self.intro_text.clone(),
            cooldown_secs: self.cooldown_secs,
            expiry_secs: self.expiry_secs,
            fields: self.fields.clone(),
        }
    }
}

/// Validates a Discord webhook URL against strict HTTPS, host allowlist, canonical
/// `/api/webhooks/<digits>/<token>` path structure (zero traversal / empty token), and SSRF rules.
pub fn validate_discord_webhook_url(raw: &str) -> Result<(), WhitelistAppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WhitelistAppError::InvalidConfig(
            "discord_webhook_url cannot be empty when set".to_owned(),
        ));
    }
    let allowed: Vec<String> = ALLOWED_DISCORD_WEBHOOK_HOSTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let parsed = parse_and_validate_webhook_url(trimmed, &allowed).map_err(|e| {
        WhitelistAppError::InvalidConfig(format!("invalid Discord webhook URL: {e}"))
    })?;
    if !parsed.is_https {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook URL must use https://".to_owned(),
        ));
    }
    let (path, opt_query) = match parsed.path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (parsed.path_and_query.as_str(), None),
    };
    if path.contains("..") || path.contains('\\') || path.contains('%') {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook URL path contains forbidden traversal or percent-encoded characters"
                .to_owned(),
        ));
    }
    let Some(rest) = path.strip_prefix("/api/webhooks/") else {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook URL path must match /api/webhooks/<id>/<token>".to_owned(),
        ));
    };
    let mut segs = rest.split('/');
    let Some(webhook_id) = segs.next() else {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook URL is missing numeric webhook ID".to_owned(),
        ));
    };
    let Some(token) = segs.next() else {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook URL is missing webhook token".to_owned(),
        ));
    };
    if segs.next().is_some() {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook URL has unexpected extra path segments".to_owned(),
        ));
    }
    if webhook_id.is_empty()
        || webhook_id.len() > 32
        || !webhook_id.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook ID must be 1..=32 ASCII digits".to_owned(),
        ));
    }
    if token.len() < 16
        || token.len() > 128
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook token must be 16..=128 URL-safe token characters".to_owned(),
        ));
    }
    if let Some(q) = opt_query
        && (q.is_empty()
            || q.len() > 128
            || !q
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b'&')))
    {
        return Err(WhitelistAppError::InvalidConfig(
            "Discord webhook query string contains disallowed characters".to_owned(),
        ));
    }
    Ok(())
}

/// Redacts the secret token segment of a Discord webhook URL for safe display in UI and logs.
pub fn redact_discord_webhook_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(idx) = trimmed.find("/api/webhooks/") {
        let prefix = &trimmed[..idx + "/api/webhooks/".len()];
        let rest = &trimmed[idx + "/api/webhooks/".len()..];
        let webhook_id = rest.split('/').next().unwrap_or("");
        if !webhook_id.is_empty() && webhook_id.bytes().all(|b| b.is_ascii_digit()) {
            return format!("{prefix}{webhook_id}/[REDACTED]");
        }
        return format!("{prefix}[REDACTED]");
    }
    "[REDACTED]".to_owned()
}

/// Authoritative server-side whitelist application record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WhitelistAppRecord {
    pub application_id: String,
    pub server_id: String,
    pub identity_id: PlayerIdentityId,
    pub display_name: String,
    pub answers: Vec<ApplicationAnswer>,
    pub status: ApplicationStatus,
    pub expired: bool,
    pub submitted_at_unix: u64,
    pub updated_at_unix: u64,
    pub expires_at_unix: Option<u64>,
    pub decided_at_unix: Option<u64>,
    pub decided_by: Option<String>,
    pub decision_note: String,
    pub revision: u64,
}

impl WhitelistAppRecord {
    pub fn is_expired_at(&self, now_unix: u64) -> bool {
        self.status == ApplicationStatus::Pending
            && self.expires_at_unix.is_some_and(|exp| now_unix >= exp)
    }

    pub fn to_browser_record(&self) -> BrowserApplicationRecord {
        BrowserApplicationRecord {
            application_id: self.application_id.clone(),
            server_id: self.server_id.clone(),
            identity_id: self.identity_id.as_str().to_owned(),
            display_name: self.display_name.clone(),
            status: self.status,
            expired: self.expired,
            submitted_at_unix: self.submitted_at_unix,
            updated_at_unix: self.updated_at_unix,
            expires_at_unix: self.expires_at_unix,
            decided_at_unix: self.decided_at_unix,
            decision_note: self.decision_note.clone(),
            revision: self.revision,
            answers: self.answers.clone(),
        }
    }
}

/// Server-side decision notification queued for an applicant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecisionNotification {
    pub notification_id: String,
    pub identity_id: PlayerIdentityId,
    pub application_id: String,
    pub status: ApplicationStatus,
    pub decision_note: String,
    pub created_at_unix: u64,
    pub read_at_unix: Option<u64>,
}

impl DecisionNotification {
    pub fn to_browser_notification(&self) -> BrowserDecisionNotification {
        BrowserDecisionNotification {
            notification_id: self.notification_id.clone(),
            application_id: self.application_id.clone(),
            status: self.status,
            decision_note: self.decision_note.clone(),
            created_at_unix: self.created_at_unix,
            read_at_unix: self.read_at_unix,
        }
    }
}

/// Review decision issued by an authorized admin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewDecision {
    Accept,
    Reject,
}

impl ReviewDecision {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "accept" | "accepted" | "approve" | "approved" => Some(Self::Accept),
            "reject" | "rejected" | "deny" | "denied" => Some(Self::Reject),
            _ => None,
        }
    }

    pub fn target_status(self) -> ApplicationStatus {
        match self {
            Self::Accept => ApplicationStatus::Accepted,
            Self::Reject => ApplicationStatus::Rejected,
        }
    }
}

/// Request payload for reviewing a pending application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewDecisionRequest {
    pub application_id: String,
    pub decision: ReviewDecision,
    pub decision_note: String,
    /// Optional optimistic concurrency revision from the admin tab.
    pub expected_revision: Option<u64>,
    /// Optional override for `auto_whitelist_on_accept`.
    pub add_to_whitelist: Option<bool>,
}

/// Outbound Discord webhook notification payload ready for off-tick dispatch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscordWebhookEvent {
    pub event_kind: &'static str,
    pub application_id: String,
    pub identity_id: String,
    pub display_name: String,
    pub status: ApplicationStatus,
    pub payload_json: String,
}

/// Result returned when a player submits a valid signed application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmitOutcome {
    pub record: WhitelistAppRecord,
    pub discord_event: Option<DiscordWebhookEvent>,
}

/// Result returned when an admin accepts or rejects an application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewOutcome {
    pub record: WhitelistAppRecord,
    pub should_add_to_whitelist: Option<String>,
    pub notification: DecisionNotification,
    pub discord_event: Option<DiscordWebhookEvent>,
}

/// Filter parameters for admin queue listing.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ApplicationListFilter {
    pub status: Option<ApplicationStatus>,
    pub query: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

/// Paginated admin queue response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplicationListPage {
    pub total: usize,
    pub pending_count: usize,
    pub accepted_count: usize,
    pub rejected_count: usize,
    pub withdrawn_count: usize,
    pub items: Vec<WhitelistAppRecord>,
}

/// Summary returned by [`WhitelistAppStore::purge_retention`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PurgeReport {
    pub expired_pending: usize,
    pub deleted_applications: usize,
    pub deleted_notifications: usize,
}

/// Errors produced by whitelist application operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WhitelistAppError {
    ApplicationsDisabled,
    AuthenticationFailed(String),
    ReplayDetected,
    AlreadyWhitelisted,
    DuplicatePending {
        application_id: String,
    },
    CooldownActive {
        retry_after_secs: u64,
    },
    ValidationFailed(String),
    InvalidConfig(String),
    PermissionDenied {
        required: ReviewerRole,
        current: ReviewerRole,
    },
    NotFound(String),
    NotOwner,
    ApplicationExpired {
        application_id: String,
    },
    InvalidTransition {
        current: ApplicationStatus,
        attempted: ApplicationStatus,
    },
    StaleRevision {
        expected: u64,
        actual: u64,
        current: ApplicationStatus,
    },
    StoreFull,
}

impl WhitelistAppError {
    /// Maps each domain error to a canonical HTTP status code.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::ApplicationsDisabled => 403,
            Self::AuthenticationFailed(_) | Self::ReplayDetected => 401,
            Self::PermissionDenied { .. } | Self::NotOwner => 403,
            Self::NotFound(_) => 404,
            Self::AlreadyWhitelisted
            | Self::DuplicatePending { .. }
            | Self::ApplicationExpired { .. }
            | Self::InvalidTransition { .. }
            | Self::StaleRevision { .. } => 409,
            Self::CooldownActive { .. } => 429,
            Self::ValidationFailed(_) | Self::InvalidConfig(_) => 400,
            Self::StoreFull => 503,
        }
    }
}

impl fmt::Display for WhitelistAppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApplicationsDisabled => {
                f.write_str("whitelist applications are currently disabled on this server")
            }
            Self::AuthenticationFailed(msg) => write!(f, "authentication failed: {msg}"),
            Self::ReplayDetected => f.write_str("replayed request nonce rejected"),
            Self::AlreadyWhitelisted => f.write_str("player identity is already whitelisted"),
            Self::DuplicatePending { application_id } => {
                write!(f, "pending application already exists ({application_id})")
            }
            Self::CooldownActive { retry_after_secs } => {
                write!(
                    f,
                    "submission cooldown active; retry in {retry_after_secs}s"
                )
            }
            Self::ValidationFailed(msg) => write!(f, "invalid application answers: {msg}"),
            Self::InvalidConfig(msg) => write!(f, "invalid whitelist application config: {msg}"),
            Self::PermissionDenied { required, current } => write!(
                f,
                "permission denied: requires {}, current role is {}",
                required.as_str(),
                current.as_str()
            ),
            Self::NotFound(id) => write!(f, "application '{id}' not found"),
            Self::NotOwner => f.write_str("only the application owner can withdraw it"),
            Self::ApplicationExpired { application_id } => {
                write!(f, "application '{application_id}' has expired")
            }
            Self::InvalidTransition { current, attempted } => write!(
                f,
                "cannot transition application from '{}' to '{}'",
                current.as_str(),
                attempted.as_str()
            ),
            Self::StaleRevision {
                expected,
                actual,
                current,
            } => write!(
                f,
                "stale application revision (expected {expected}, current {actual}, status '{}')",
                current.as_str()
            ),
            Self::StoreFull => f.write_str("whitelist application queue is full"),
        }
    }
}

impl std::error::Error for WhitelistAppError {}

/// In-memory authoritative store for built-in whitelist applications with SQLite persistence.
#[derive(Clone, Debug)]
pub struct WhitelistAppStore {
    server_id: String,
    server_name: String,
    config: WhitelistAppConfig,
    next_app_seq: u64,
    next_notif_seq: u64,
    applications: BTreeMap<String, WhitelistAppRecord>,
    notifications: Vec<DecisionNotification>,
    seen_nonces: HashMap<String, u64>,
}

impl WhitelistAppStore {
    pub fn new(server_id: impl Into<String>, server_name: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into().trim().to_ascii_lowercase(),
            server_name: server_name.into().trim().to_owned(),
            config: WhitelistAppConfig::default(),
            next_app_seq: 1,
            next_notif_seq: 1,
            applications: BTreeMap::new(),
            notifications: Vec::new(),
            seen_nonces: HashMap::new(),
        }
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn config(&self) -> &WhitelistAppConfig {
        &self.config
    }

    pub fn form_spec(&self) -> ApplicationFormSpec {
        self.config.to_form_spec(&self.server_id, &self.server_name)
    }

    pub fn get(&self, application_id: &str) -> Option<&WhitelistAppRecord> {
        self.applications.get(application_id)
    }

    pub fn len(&self) -> usize {
        self.applications.len()
    }

    pub fn is_empty(&self) -> bool {
        self.applications.is_empty()
    }

    /// Returns `true` if `identity_id` currently has an `Accepted` whitelist application
    /// (withdrawn, rejected, expired, or pending applications NEVER grant admission).
    pub fn is_identity_admitted(&self, identity_id: &str) -> bool {
        let norm = identity_id.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return false;
        }
        self.applications.values().any(|app| {
            app.identity_id.as_str() == norm && app.status == ApplicationStatus::Accepted
        })
    }

    /// Server join-admission hook: returns `true` when `identity_id` is either already on the
    /// server's explicit whitelist (`already_whitelisted`) OR holds an `Accepted` application.
    /// Withdrawn/rejected/pending applications strictly return `false`.
    pub fn check_server_admission(&self, identity_id: &str, already_whitelisted: bool) -> bool {
        already_whitelisted || self.is_identity_admitted(identity_id)
    }

    /// Updates server-owner configuration after checking live RBAC permission and config validation.
    pub fn update_config(
        &mut self,
        reviewer: &ReviewerContext,
        new_config: WhitelistAppConfig,
    ) -> Result<(), WhitelistAppError> {
        if !reviewer.role.allows(self.config.min_config_role) {
            return Err(WhitelistAppError::PermissionDenied {
                required: self.config.min_config_role,
                current: reviewer.role,
            });
        }
        if new_config.min_config_role > reviewer.role || new_config.min_review_role > reviewer.role
        {
            return Err(WhitelistAppError::PermissionDenied {
                required: new_config.min_config_role.max(new_config.min_review_role),
                current: reviewer.role,
            });
        }
        new_config.validate()?;
        self.config = new_config;
        Ok(())
    }

    /// Submits a new Ed25519-authenticated whitelist application.
    pub fn submit_signed(
        &mut self,
        req: &SignedApplicationSubmit,
        is_already_whitelisted: bool,
        now_unix: u64,
    ) -> Result<SubmitOutcome, WhitelistAppError> {
        if !self.config.enabled {
            return Err(WhitelistAppError::ApplicationsDisabled);
        }
        let identity_id = req
            .verify(&self.server_id, now_unix)
            .map_err(|e| WhitelistAppError::AuthenticationFailed(e.to_owned()))?;
        self.record_nonce(&req.nonce_hex, req.timestamp_unix, now_unix)?;

        if is_already_whitelisted {
            return Err(WhitelistAppError::AlreadyWhitelisted);
        }

        // Expire any stale pending apps before checking duplicates or cooldowns.
        self.sweep_expired(now_unix);

        if let Some(existing) = self
            .applications
            .values()
            .find(|a| a.identity_id == identity_id && a.status == ApplicationStatus::Pending)
        {
            return Err(WhitelistAppError::DuplicatePending {
                application_id: existing.application_id.clone(),
            });
        }

        let cooldown_rem = self.cooldown_remaining_for(&identity_id, now_unix);
        if cooldown_rem > 0 {
            return Err(WhitelistAppError::CooldownActive {
                retry_after_secs: cooldown_rem,
            });
        }

        let validated_answers = validate_answers(&self.config.fields, &req.answers)?;

        self.ensure_capacity()?;

        let app_id = format!("wapp-{:06}", self.next_app_seq);
        self.next_app_seq = self.next_app_seq.saturating_add(1);
        let expires_at_unix = if self.config.expiry_secs > 0 {
            Some(now_unix.saturating_add(self.config.expiry_secs))
        } else {
            None
        };

        let record = WhitelistAppRecord {
            application_id: app_id.clone(),
            server_id: self.server_id.clone(),
            identity_id,
            display_name: req.display_name.clone(),
            answers: validated_answers,
            status: ApplicationStatus::Pending,
            expired: false,
            submitted_at_unix: now_unix,
            updated_at_unix: now_unix,
            expires_at_unix,
            decided_at_unix: None,
            decided_by: None,
            decision_note: String::new(),
            revision: 1,
        };
        self.applications.insert(app_id, record.clone());

        let discord_event =
            if self.config.discord_webhook_url.is_some() && self.config.notify_discord_on_submit {
                Some(build_discord_event(
                    &self.server_name,
                    "application_submitted",
                    &record,
                ))
            } else {
                None
            };

        Ok(SubmitOutcome {
            record,
            discord_event,
        })
    }

    /// Withdraws a player's own active `Pending` application using an Ed25519 signature.
    pub fn withdraw_signed(
        &mut self,
        req: &SignedApplicationWithdraw,
        now_unix: u64,
    ) -> Result<WhitelistAppRecord, WhitelistAppError> {
        let identity_id = req
            .verify(&self.server_id, now_unix)
            .map_err(|e| WhitelistAppError::AuthenticationFailed(e.to_owned()))?;
        self.record_nonce(&req.nonce_hex, req.timestamp_unix, now_unix)?;

        let Some(existing) = self.applications.get(&req.application_id) else {
            return Err(WhitelistAppError::NotFound(req.application_id.clone()));
        };
        if existing.identity_id != identity_id {
            return Err(WhitelistAppError::NotOwner);
        }
        if existing.is_expired_at(now_unix) {
            self.expire_application_by_id(&req.application_id, now_unix);
            return Err(WhitelistAppError::ApplicationExpired {
                application_id: req.application_id.clone(),
            });
        }
        if existing.status != ApplicationStatus::Pending {
            return Err(WhitelistAppError::InvalidTransition {
                current: existing.status,
                attempted: ApplicationStatus::Withdrawn,
            });
        }

        let app = self
            .applications
            .get_mut(&req.application_id)
            .expect("application verified present");
        app.status = ApplicationStatus::Withdrawn;
        app.updated_at_unix = now_unix;
        app.decided_at_unix = Some(now_unix);
        app.decision_note = "Withdrawn by applicant".to_owned();
        app.revision = app.revision.saturating_add(1);
        Ok(app.clone())
    }

    /// Queries an authenticated player's application status, history, cooldown, and unread notifications.
    pub fn query_status_signed(
        &mut self,
        req: &SignedApplicationStatusQuery,
        is_whitelisted: bool,
        now_unix: u64,
    ) -> Result<ApplicantStatusResponse, WhitelistAppError> {
        let identity_id = req
            .verify(&self.server_id, now_unix)
            .map_err(|e| WhitelistAppError::AuthenticationFailed(e.to_owned()))?;
        self.record_nonce(&req.nonce_hex, req.timestamp_unix, now_unix)?;

        self.sweep_expired(now_unix);
        Ok(self.build_status_for_identity(&identity_id, is_whitelisted, now_unix))
    }

    /// Acknowledges delivered decision notifications for the authenticated player.
    pub fn ack_notifications_signed(
        &mut self,
        req: &SignedNotificationAck,
        now_unix: u64,
    ) -> Result<usize, WhitelistAppError> {
        let identity_id = req
            .verify(&self.server_id, now_unix)
            .map_err(|e| WhitelistAppError::AuthenticationFailed(e.to_owned()))?;
        self.record_nonce(&req.nonce_hex, req.timestamp_unix, now_unix)?;

        let id_set: HashSet<&str> = req.notification_ids.iter().map(String::as_str).collect();
        let mut acked = 0usize;
        for notif in &mut self.notifications {
            if notif.identity_id == identity_id
                && notif.read_at_unix.is_none()
                && (id_set.is_empty() || id_set.contains(notif.notification_id.as_str()))
            {
                notif.read_at_unix = Some(now_unix);
                acked += 1;
            }
        }
        Ok(acked)
    }

    /// Reviews (accepts or rejects) a pending application with live RBAC, expiry, and optimistic
    /// concurrency checks.
    pub fn review_application(
        &mut self,
        reviewer: &ReviewerContext,
        req: ReviewDecisionRequest,
        now_unix: u64,
    ) -> Result<ReviewOutcome, WhitelistAppError> {
        if !reviewer.role.allows(self.config.min_review_role) {
            return Err(WhitelistAppError::PermissionDenied {
                required: self.config.min_review_role,
                current: reviewer.role,
            });
        }

        let note = sanitize_decision_note(&req.decision_note)?;

        let Some(existing) = self.applications.get(&req.application_id).cloned() else {
            return Err(WhitelistAppError::NotFound(req.application_id));
        };

        if let Some(expected_rev) = req.expected_revision
            && existing.revision != expected_rev
        {
            return Err(WhitelistAppError::StaleRevision {
                expected: expected_rev,
                actual: existing.revision,
                current: existing.status,
            });
        }

        if existing.status != ApplicationStatus::Pending {
            return Err(WhitelistAppError::InvalidTransition {
                current: existing.status,
                attempted: req.decision.target_status(),
            });
        }

        if existing.is_expired_at(now_unix) {
            self.expire_application_by_id(&existing.application_id, now_unix);
            return Err(WhitelistAppError::ApplicationExpired {
                application_id: existing.application_id,
            });
        }

        let target_status = req.decision.target_status();
        let updated = {
            let app = self
                .applications
                .get_mut(&req.application_id)
                .expect("application verified present");
            app.status = target_status;
            app.updated_at_unix = now_unix;
            app.decided_at_unix = Some(now_unix);
            app.decided_by = Some(reviewer.actor.clone());
            app.decision_note = note.clone();
            app.revision = app.revision.saturating_add(1);
            app.clone()
        };

        let notification = self.push_notification(
            updated.identity_id.clone(),
            updated.application_id.clone(),
            target_status,
            note,
            now_unix,
        );

        let should_add_to_whitelist = if target_status == ApplicationStatus::Accepted
            && req
                .add_to_whitelist
                .unwrap_or(self.config.auto_whitelist_on_accept)
        {
            Some(updated.identity_id.as_str().to_owned())
        } else {
            None
        };

        let discord_event = if self.config.discord_webhook_url.is_some()
            && self.config.notify_discord_on_decision
        {
            let kind = if target_status == ApplicationStatus::Accepted {
                "application_accepted"
            } else {
                "application_rejected"
            };
            Some(build_discord_event(&self.server_name, kind, &updated))
        } else {
            None
        };

        Ok(ReviewOutcome {
            record: updated,
            should_add_to_whitelist,
            notification,
            discord_event,
        })
    }

    /// Lists applications for the admin review panel (sweeping expired pending apps first).
    pub fn list_applications(
        &mut self,
        reviewer: &ReviewerContext,
        filter: &ApplicationListFilter,
        now_unix: u64,
    ) -> Result<ApplicationListPage, WhitelistAppError> {
        if !reviewer.role.allows(ReviewerRole::Viewer) {
            return Err(WhitelistAppError::PermissionDenied {
                required: ReviewerRole::Viewer,
                current: reviewer.role,
            });
        }
        self.sweep_expired(now_unix);

        let mut pending_count = 0usize;
        let mut accepted_count = 0usize;
        let mut rejected_count = 0usize;
        let mut withdrawn_count = 0usize;

        for app in self.applications.values() {
            match app.status {
                ApplicationStatus::Pending => pending_count += 1,
                ApplicationStatus::Accepted => accepted_count += 1,
                ApplicationStatus::Rejected => rejected_count += 1,
                ApplicationStatus::Withdrawn => withdrawn_count += 1,
            }
        }

        let q = filter
            .query
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut matched: Vec<WhitelistAppRecord> = self
            .applications
            .values()
            .filter(|a| {
                if let Some(st) = filter.status
                    && a.status != st
                {
                    return false;
                }
                if let Some(ref needle) = q {
                    let hit = a.application_id.to_ascii_lowercase().contains(needle)
                        || a.identity_id.as_str().contains(needle)
                        || a.display_name.to_ascii_lowercase().contains(needle);
                    if !hit {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();

        // Newest submissions first, deterministic tie-break by application_id descending.
        matched.sort_by(|a, b| {
            b.submitted_at_unix
                .cmp(&a.submitted_at_unix)
                .then_with(|| b.application_id.cmp(&a.application_id))
        });

        let total = matched.len();
        let limit = if filter.limit == 0 {
            50
        } else {
            filter.limit.min(200)
        };
        let items = matched
            .into_iter()
            .skip(filter.offset)
            .take(limit)
            .collect();

        Ok(ApplicationListPage {
            total,
            pending_count,
            accepted_count,
            rejected_count,
            withdrawn_count,
            items,
        })
    }

    /// Manually deletes a single application record and its associated notifications.
    pub fn delete_application(
        &mut self,
        reviewer: &ReviewerContext,
        application_id: &str,
    ) -> Result<bool, WhitelistAppError> {
        if !reviewer.role.allows(self.config.min_config_role) {
            return Err(WhitelistAppError::PermissionDenied {
                required: self.config.min_config_role,
                current: reviewer.role,
            });
        }
        let removed = self.applications.remove(application_id).is_some();
        if removed {
            self.notifications
                .retain(|n| n.application_id != application_id);
        }
        Ok(removed)
    }

    /// Deletes all applications and notifications for a canonical `cta:` identity (data deletion).
    pub fn delete_identity_data(
        &mut self,
        reviewer: &ReviewerContext,
        identity_id: &str,
    ) -> Result<usize, WhitelistAppError> {
        if !reviewer.role.allows(self.config.min_config_role) {
            return Err(WhitelistAppError::PermissionDenied {
                required: self.config.min_config_role,
                current: reviewer.role,
            });
        }
        let Some(parsed) = PlayerIdentityId::parse(identity_id) else {
            return Err(WhitelistAppError::ValidationFailed(
                "invalid canonical cta: identity_id".to_owned(),
            ));
        };
        let before = self.applications.len();
        self.applications.retain(|_, a| a.identity_id != parsed);
        self.notifications.retain(|n| n.identity_id != parsed);
        Ok(before.saturating_sub(self.applications.len()))
    }

    /// Sweeps expired `Pending` applications and enforces configured `retention_secs` deletion.
    pub fn purge_retention(&mut self, now_unix: u64) -> PurgeReport {
        let expired_pending = self.sweep_expired(now_unix);
        let mut deleted_applications = 0usize;
        let mut deleted_notifications = 0usize;

        if self.config.retention_secs > 0 {
            let cutoff = now_unix.saturating_sub(self.config.retention_secs);
            let before_apps = self.applications.len();
            self.applications.retain(|_, app| {
                if !app.status.is_terminal() {
                    return true;
                }
                let ref_ts = app.decided_at_unix.unwrap_or(app.updated_at_unix);
                ref_ts > cutoff
            });
            deleted_applications = before_apps.saturating_sub(self.applications.len());

            let before_notifs = self.notifications.len();
            self.notifications.retain(|n| n.created_at_unix > cutoff);
            deleted_notifications = before_notifs.saturating_sub(self.notifications.len());
        }

        // Also prune expired anti-replay nonces.
        let nonce_cutoff = now_unix.saturating_sub(APP_SIGNATURE_MAX_SKEW_SECS.saturating_mul(2));
        self.seen_nonces.retain(|_, ts| *ts >= nonce_cutoff);

        PurgeReport {
            expired_pending,
            deleted_applications,
            deleted_notifications,
        }
    }

    /// Marks every `Pending` application past `expires_at_unix` as expired/rejected and enqueues a notification.
    pub fn sweep_expired(&mut self, now_unix: u64) -> usize {
        let expired_ids: Vec<String> = self
            .applications
            .values()
            .filter(|a| a.is_expired_at(now_unix))
            .map(|a| a.application_id.clone())
            .collect();
        for id in &expired_ids {
            self.expire_application_by_id(id, now_unix);
        }
        expired_ids.len()
    }

    fn expire_application_by_id(&mut self, application_id: &str, now_unix: u64) {
        let notif_info = if let Some(app) = self.applications.get_mut(application_id) {
            if app.status == ApplicationStatus::Pending {
                app.status = ApplicationStatus::Rejected;
                app.expired = true;
                app.updated_at_unix = now_unix;
                app.decided_at_unix = Some(now_unix);
                app.decided_by = Some("system".to_owned());
                app.decision_note = "Application expired before review".to_owned();
                app.revision = app.revision.saturating_add(1);
                Some((
                    app.identity_id.clone(),
                    app.application_id.clone(),
                    app.decision_note.clone(),
                ))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((identity_id, app_id, note)) = notif_info {
            let _ = self.push_notification(
                identity_id,
                app_id,
                ApplicationStatus::Rejected,
                note,
                now_unix,
            );
        }
    }

    fn build_status_for_identity(
        &self,
        identity_id: &PlayerIdentityId,
        is_whitelisted: bool,
        now_unix: u64,
    ) -> ApplicantStatusResponse {
        let mut history: Vec<BrowserApplicationRecord> = self
            .applications
            .values()
            .filter(|a| a.identity_id == *identity_id)
            .map(WhitelistAppRecord::to_browser_record)
            .collect();
        history.sort_by(|a, b| {
            b.submitted_at_unix
                .cmp(&a.submitted_at_unix)
                .then_with(|| b.application_id.cmp(&a.application_id))
        });

        let active_application = history
            .iter()
            .find(|a| a.status == ApplicationStatus::Pending)
            .cloned();

        let cooldown_remaining_secs = self.cooldown_remaining_for(identity_id, now_unix);
        let can_submit = self.config.enabled
            && !is_whitelisted
            && active_application.is_none()
            && cooldown_remaining_secs == 0;

        let unread_notifications = self
            .notifications
            .iter()
            .filter(|n| n.identity_id == *identity_id && n.read_at_unix.is_none())
            .map(DecisionNotification::to_browser_notification)
            .collect();

        ApplicantStatusResponse {
            server_id: self.server_id.clone(),
            identity_id: identity_id.as_str().to_owned(),
            whitelisted: is_whitelisted,
            applications_enabled: self.config.enabled,
            can_submit,
            cooldown_remaining_secs,
            active_application,
            history,
            unread_notifications,
        }
    }

    fn cooldown_remaining_for(&self, identity_id: &PlayerIdentityId, now_unix: u64) -> u64 {
        let mut max_rem = 0u64;
        for app in self
            .applications
            .values()
            .filter(|a| a.identity_id == *identity_id)
        {
            let cd = match app.status {
                ApplicationStatus::Rejected if !app.expired => self.config.cooldown_secs,
                ApplicationStatus::Withdrawn => self.config.withdraw_cooldown_secs,
                _ => 0,
            };
            if cd == 0 {
                continue;
            }
            let ended_at = app.decided_at_unix.unwrap_or(app.updated_at_unix);
            let until = ended_at.saturating_add(cd);
            if until > now_unix {
                max_rem = max_rem.max(until - now_unix);
            }
        }
        max_rem
    }

    fn record_nonce(
        &mut self,
        nonce_hex: &str,
        req_ts: u64,
        now_unix: u64,
    ) -> Result<(), WhitelistAppError> {
        let norm = nonce_hex.to_ascii_lowercase();
        // Check duplicate BEFORE pruning or evicting so a full cache can NEVER evict and re-accept
        // the oldest still-valid nonce.
        if self.seen_nonces.contains_key(&norm) {
            return Err(WhitelistAppError::ReplayDetected);
        }
        let cutoff = now_unix.saturating_sub(APP_SIGNATURE_MAX_SKEW_SECS.saturating_mul(2));
        if self.seen_nonces.len() >= MAX_REPLAY_NONCES {
            self.seen_nonces.retain(|_, ts| *ts >= cutoff);
        }
        if self.seen_nonces.len() >= MAX_REPLAY_NONCES
            && let Some(oldest_key) = self
                .seen_nonces
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
        {
            self.seen_nonces.remove(&oldest_key);
        }
        self.seen_nonces.insert(norm, req_ts);
        Ok(())
    }

    fn ensure_capacity(&mut self) -> Result<(), WhitelistAppError> {
        if self.applications.len() < MAX_STORED_APPLICATIONS {
            return Ok(());
        }
        let oldest_terminal = self
            .applications
            .values()
            .filter(|a| a.status.is_terminal())
            .min_by_key(|a| a.updated_at_unix)
            .map(|a| a.application_id.clone());
        if let Some(evict_id) = oldest_terminal {
            self.applications.remove(&evict_id);
            Ok(())
        } else {
            Err(WhitelistAppError::StoreFull)
        }
    }

    fn push_notification(
        &mut self,
        identity_id: PlayerIdentityId,
        application_id: String,
        status: ApplicationStatus,
        decision_note: String,
        now_unix: u64,
    ) -> DecisionNotification {
        let notification_id = format!("wnotif-{:06}", self.next_notif_seq);
        self.next_notif_seq = self.next_notif_seq.saturating_add(1);

        let notif = DecisionNotification {
            notification_id,
            identity_id: identity_id.clone(),
            application_id,
            status,
            decision_note,
            created_at_unix: now_unix,
            read_at_unix: None,
        };

        // Enforce per-identity bound.
        let per_id_count = self
            .notifications
            .iter()
            .filter(|n| n.identity_id == identity_id)
            .count();
        if per_id_count >= MAX_NOTIFICATIONS_PER_IDENTITY
            && let Some(pos) = self
                .notifications
                .iter()
                .position(|n| n.identity_id == identity_id)
        {
            self.notifications.remove(pos);
        }

        // Enforce global bound.
        if self.notifications.len() >= MAX_TOTAL_NOTIFICATIONS {
            self.notifications.remove(0);
        }

        self.notifications.push(notif.clone());
        notif
    }

    // -----------------------------------------------------------------------
    // SQLite WAL Persistence (Schema v12-ready standalone tables)
    // -----------------------------------------------------------------------

    /// Initializes the SQLite tables for whitelist applications, config, and notifications.
    pub fn init_sqlite_schema(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS whitelist_app_config (
                server_id TEXT PRIMARY KEY,
                enabled INTEGER NOT NULL,
                intro_text TEXT NOT NULL,
                fields_json TEXT NOT NULL,
                cooldown_secs INTEGER NOT NULL,
                withdraw_cooldown_secs INTEGER NOT NULL,
                expiry_secs INTEGER NOT NULL,
                retention_secs INTEGER NOT NULL,
                auto_whitelist_on_accept INTEGER NOT NULL,
                discord_webhook_url TEXT,
                notify_discord_on_submit INTEGER NOT NULL,
                notify_discord_on_decision INTEGER NOT NULL,
                min_review_role TEXT NOT NULL,
                min_config_role TEXT NOT NULL,
                next_app_seq INTEGER NOT NULL,
                next_notif_seq INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS whitelist_applications (
                application_id TEXT PRIMARY KEY,
                server_id TEXT NOT NULL,
                identity_id TEXT NOT NULL,
                display_name TEXT NOT NULL,
                answers_json TEXT NOT NULL,
                status TEXT NOT NULL,
                expired INTEGER NOT NULL,
                submitted_at_unix INTEGER NOT NULL,
                updated_at_unix INTEGER NOT NULL,
                expires_at_unix INTEGER,
                decided_at_unix INTEGER,
                decided_by TEXT,
                decision_note TEXT NOT NULL,
                revision INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_whitelist_apps_identity
                ON whitelist_applications(identity_id, submitted_at_unix DESC);
            CREATE INDEX IF NOT EXISTS idx_whitelist_apps_status
                ON whitelist_applications(status, submitted_at_unix DESC);
            CREATE TABLE IF NOT EXISTS whitelist_app_notifications (
                notification_id TEXT PRIMARY KEY,
                server_id TEXT NOT NULL,
                identity_id TEXT NOT NULL,
                application_id TEXT NOT NULL,
                status TEXT NOT NULL,
                decision_note TEXT NOT NULL,
                created_at_unix INTEGER NOT NULL,
                read_at_unix INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_whitelist_notifs_identity
                ON whitelist_app_notifications(identity_id, read_at_unix);",
        )
    }

    /// Persists the entire store state atomically inside a single SQLite transaction.
    pub fn save_to_sqlite(&self, conn: &mut Connection) -> rusqlite::Result<()> {
        Self::init_sqlite_schema(conn)?;
        let tx = conn.transaction()?;

        let fields_json = encode_fields_array_json(&self.config.fields);
        tx.execute(
            "INSERT INTO whitelist_app_config (
                server_id, enabled, intro_text, fields_json, cooldown_secs,
                withdraw_cooldown_secs, expiry_secs, retention_secs,
                auto_whitelist_on_accept, discord_webhook_url,
                notify_discord_on_submit, notify_discord_on_decision,
                min_review_role, min_config_role, next_app_seq, next_notif_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(server_id) DO UPDATE SET
                enabled = excluded.enabled,
                intro_text = excluded.intro_text,
                fields_json = excluded.fields_json,
                cooldown_secs = excluded.cooldown_secs,
                withdraw_cooldown_secs = excluded.withdraw_cooldown_secs,
                expiry_secs = excluded.expiry_secs,
                retention_secs = excluded.retention_secs,
                auto_whitelist_on_accept = excluded.auto_whitelist_on_accept,
                discord_webhook_url = excluded.discord_webhook_url,
                notify_discord_on_submit = excluded.notify_discord_on_submit,
                notify_discord_on_decision = excluded.notify_discord_on_decision,
                min_review_role = excluded.min_review_role,
                min_config_role = excluded.min_config_role,
                next_app_seq = excluded.next_app_seq,
                next_notif_seq = excluded.next_notif_seq",
            params![
                self.server_id,
                i64::from(self.config.enabled),
                self.config.intro_text,
                fields_json,
                self.config.cooldown_secs as i64,
                self.config.withdraw_cooldown_secs as i64,
                self.config.expiry_secs as i64,
                self.config.retention_secs as i64,
                i64::from(self.config.auto_whitelist_on_accept),
                self.config.discord_webhook_url,
                i64::from(self.config.notify_discord_on_submit),
                i64::from(self.config.notify_discord_on_decision),
                self.config.min_review_role.as_str(),
                self.config.min_config_role.as_str(),
                self.next_app_seq as i64,
                self.next_notif_seq as i64,
            ],
        )?;

        tx.execute(
            "DELETE FROM whitelist_applications WHERE server_id = ?1",
            params![self.server_id],
        )?;
        for app in self.applications.values() {
            let answers_json = encode_answers_array_json(&app.answers);
            tx.execute(
                "INSERT INTO whitelist_applications (
                    application_id, server_id, identity_id, display_name, answers_json,
                    status, expired, submitted_at_unix, updated_at_unix, expires_at_unix,
                    decided_at_unix, decided_by, decision_note, revision
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    app.application_id,
                    app.server_id,
                    app.identity_id.as_str(),
                    app.display_name,
                    answers_json,
                    app.status.as_str(),
                    i64::from(app.expired),
                    app.submitted_at_unix as i64,
                    app.updated_at_unix as i64,
                    app.expires_at_unix.map(|v| v as i64),
                    app.decided_at_unix.map(|v| v as i64),
                    app.decided_by,
                    app.decision_note,
                    app.revision as i64,
                ],
            )?;
        }

        tx.execute(
            "DELETE FROM whitelist_app_notifications WHERE server_id = ?1",
            params![self.server_id],
        )?;
        for n in &self.notifications {
            tx.execute(
                "INSERT INTO whitelist_app_notifications (
                    notification_id, server_id, identity_id, application_id, status,
                    decision_note, created_at_unix, read_at_unix
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    n.notification_id,
                    self.server_id,
                    n.identity_id.as_str(),
                    n.application_id,
                    n.status.as_str(),
                    n.decision_note,
                    n.created_at_unix as i64,
                    n.read_at_unix.map(|v| v as i64),
                ],
            )?;
        }

        tx.commit()
    }

    /// Loads store state from SQLite (recovering config, applications, and notifications after restart).
    pub fn load_from_sqlite(
        conn: &Connection,
        server_id: impl Into<String>,
        server_name: impl Into<String>,
    ) -> rusqlite::Result<Self> {
        Self::init_sqlite_schema(conn)?;
        let mut store = Self::new(server_id, server_name);

        let cfg_row = conn
            .query_row(
                "SELECT enabled, intro_text, fields_json, cooldown_secs, withdraw_cooldown_secs,
                        expiry_secs, retention_secs, auto_whitelist_on_accept, discord_webhook_url,
                        notify_discord_on_submit, notify_discord_on_decision,
                        min_review_role, min_config_role, next_app_seq, next_notif_seq
                 FROM whitelist_app_config WHERE server_id = ?1",
                params![store.server_id],
                |row| {
                    let fields_json: String = row.get(2)?;
                    let fields = parse_form_fields_json_array(&fields_json)
                        .unwrap_or_else(|_| default_form_fields());
                    let min_review_raw: String = row.get(11)?;
                    let min_config_raw: String = row.get(12)?;
                    Ok((
                        WhitelistAppConfig {
                            enabled: row.get::<_, i64>(0)? != 0,
                            intro_text: row.get(1)?,
                            fields,
                            cooldown_secs: row.get::<_, i64>(3)?.max(0) as u64,
                            withdraw_cooldown_secs: row.get::<_, i64>(4)?.max(0) as u64,
                            expiry_secs: row.get::<_, i64>(5)?.max(0) as u64,
                            retention_secs: row.get::<_, i64>(6)?.max(0) as u64,
                            auto_whitelist_on_accept: row.get::<_, i64>(7)? != 0,
                            discord_webhook_url: row.get(8)?,
                            notify_discord_on_submit: row.get::<_, i64>(9)? != 0,
                            notify_discord_on_decision: row.get::<_, i64>(10)? != 0,
                            min_review_role: ReviewerRole::parse_role(&min_review_raw)
                                .unwrap_or(ReviewerRole::Admin),
                            min_config_role: ReviewerRole::parse_role(&min_config_raw)
                                .unwrap_or(ReviewerRole::Admin),
                        },
                        row.get::<_, i64>(13)?.max(1) as u64,
                        row.get::<_, i64>(14)?.max(1) as u64,
                    ))
                },
            )
            .optional()?;

        if let Some((cfg, next_app, next_notif)) = cfg_row {
            store.config = cfg;
            store.next_app_seq = next_app;
            store.next_notif_seq = next_notif;
        }

        let mut stmt = conn.prepare(
            "SELECT application_id, server_id, identity_id, display_name, answers_json,
                    status, expired, submitted_at_unix, updated_at_unix, expires_at_unix,
                    decided_at_unix, decided_by, decision_note, revision
             FROM whitelist_applications WHERE server_id = ?1
             ORDER BY submitted_at_unix ASC",
        )?;
        let app_iter = stmt.query_map(params![store.server_id], |row| {
            let id_str: String = row.get(2)?;
            let answers_json: String = row.get(4)?;
            let status_str: String = row.get(5)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                id_str,
                row.get::<_, String>(3)?,
                answers_json,
                status_str,
                row.get::<_, i64>(6)? != 0,
                row.get::<_, i64>(7)?.max(0) as u64,
                row.get::<_, i64>(8)?.max(0) as u64,
                row.get::<_, Option<i64>>(9)?.map(|v| v.max(0) as u64),
                row.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u64),
                row.get::<_, Option<String>>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, i64>(13)?.max(1) as u64,
            ))
        })?;

        for row in app_iter {
            let (
                application_id,
                srv_id,
                id_str,
                display_name,
                answers_json,
                status_str,
                expired,
                submitted_at_unix,
                updated_at_unix,
                expires_at_unix,
                decided_at_unix,
                decided_by,
                decision_note,
                revision,
            ) = row?;
            let Some(identity_id) = PlayerIdentityId::parse(&id_str) else {
                continue;
            };
            let Some(status) = ApplicationStatus::parse_str(&status_str) else {
                continue;
            };
            let answers = parse_answers_json_array(&answers_json).unwrap_or_default();
            store.applications.insert(
                application_id.clone(),
                WhitelistAppRecord {
                    application_id,
                    server_id: srv_id,
                    identity_id,
                    display_name,
                    answers,
                    status,
                    expired,
                    submitted_at_unix,
                    updated_at_unix,
                    expires_at_unix,
                    decided_at_unix,
                    decided_by,
                    decision_note,
                    revision,
                },
            );
        }

        let mut nstmt = conn.prepare(
            "SELECT notification_id, identity_id, application_id, status, decision_note,
                    created_at_unix, read_at_unix
             FROM whitelist_app_notifications WHERE server_id = ?1
             ORDER BY created_at_unix ASC",
        )?;
        let notif_iter = nstmt.query_map(params![store.server_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?.max(0) as u64,
                row.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u64),
            ))
        })?;
        for row in notif_iter {
            let (
                notification_id,
                id_str,
                application_id,
                status_str,
                decision_note,
                created_at_unix,
                read_at_unix,
            ) = row?;
            let Some(identity_id) = PlayerIdentityId::parse(&id_str) else {
                continue;
            };
            let Some(status) = ApplicationStatus::parse_str(&status_str) else {
                continue;
            };
            store.notifications.push(DecisionNotification {
                notification_id,
                identity_id,
                application_id,
                status,
                decision_note,
                created_at_unix,
                read_at_unix,
            });
        }

        Ok(store)
    }
}

// ---------------------------------------------------------------------------
// Validation & Off-Tick Discord Webhook Dispatch
// ---------------------------------------------------------------------------

fn validate_answers(
    fields: &[ApplicationFormField],
    submitted: &[ApplicationAnswer],
) -> Result<Vec<ApplicationAnswer>, WhitelistAppError> {
    let mut by_id: HashMap<&str, &str> = HashMap::new();
    for ans in submitted {
        if by_id
            .insert(ans.field_id.as_str(), ans.value.as_str())
            .is_some()
        {
            return Err(WhitelistAppError::ValidationFailed(format!(
                "duplicate answer for field '{}'",
                ans.field_id
            )));
        }
    }

    let known_ids: HashSet<&str> = fields.iter().map(|f| f.id.as_str()).collect();
    for ans in submitted {
        if !known_ids.contains(ans.field_id.as_str()) {
            return Err(WhitelistAppError::ValidationFailed(format!(
                "unknown form field '{}'",
                ans.field_id
            )));
        }
    }

    let mut normalized = Vec::with_capacity(fields.len());
    for field in fields {
        let raw = by_id.get(field.id.as_str()).copied().unwrap_or("");
        let trimmed = raw.trim();
        let allow_newlines = field.field_type == FormFieldType::LongText;
        if has_forbidden_control(trimmed, allow_newlines) {
            return Err(WhitelistAppError::ValidationFailed(format!(
                "field '{}' contains disallowed control characters",
                field.id
            )));
        }
        if trimmed.chars().count() > field.max_len {
            return Err(WhitelistAppError::ValidationFailed(format!(
                "field '{}' exceeds maximum length of {} characters",
                field.id, field.max_len
            )));
        }
        match field.field_type {
            FormFieldType::ShortText | FormFieldType::LongText => {
                if field.required && trimmed.is_empty() {
                    return Err(WhitelistAppError::ValidationFailed(format!(
                        "required field '{}' is empty",
                        field.label
                    )));
                }
                normalized.push(ApplicationAnswer {
                    field_id: field.id.clone(),
                    value: trimmed.to_owned(),
                });
            }
            FormFieldType::Select => {
                if trimmed.is_empty() {
                    if field.required {
                        return Err(WhitelistAppError::ValidationFailed(format!(
                            "required selection '{}' is empty",
                            field.label
                        )));
                    }
                    normalized.push(ApplicationAnswer {
                        field_id: field.id.clone(),
                        value: String::new(),
                    });
                } else if !field.options.iter().any(|opt| opt == trimmed) {
                    return Err(WhitelistAppError::ValidationFailed(format!(
                        "field '{}' has invalid option",
                        field.label
                    )));
                } else {
                    normalized.push(ApplicationAnswer {
                        field_id: field.id.clone(),
                        value: trimmed.to_owned(),
                    });
                }
            }
            FormFieldType::Checkbox => {
                let checked = match trimmed.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => true,
                    "" | "false" | "0" | "no" => false,
                    _ => {
                        return Err(WhitelistAppError::ValidationFailed(format!(
                            "checkbox field '{}' must be true or false",
                            field.label
                        )));
                    }
                };
                if field.required && !checked {
                    return Err(WhitelistAppError::ValidationFailed(format!(
                        "required checkbox '{}' must be checked",
                        field.label
                    )));
                }
                normalized.push(ApplicationAnswer {
                    field_id: field.id.clone(),
                    value: if checked { "true" } else { "false" }.to_owned(),
                });
            }
        }
    }
    Ok(normalized)
}

fn sanitize_decision_note(raw: &str) -> Result<String, WhitelistAppError> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_DECISION_NOTE_LEN || has_forbidden_control(trimmed, false) {
        return Err(WhitelistAppError::ValidationFailed(
            "decision_note must be <= 256 printable characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn build_discord_event(
    server_name: &str,
    event_kind: &'static str,
    record: &WhitelistAppRecord,
) -> DiscordWebhookEvent {
    let color: u32 = match record.status {
        ApplicationStatus::Pending => 0x4C_A3_E8,
        ApplicationStatus::Accepted => 0x38_B2_61,
        ApplicationStatus::Rejected => 0xD9_44_44,
        ApplicationStatus::Withdrawn => 0x6B_7E_91,
    };
    let title = match event_kind {
        "application_submitted" => format!("New Whitelist Application ({})", record.application_id),
        "application_accepted" => {
            format!("Whitelist Application Accepted ({})", record.application_id)
        }
        "application_rejected" => {
            format!("Whitelist Application Rejected ({})", record.application_id)
        }
        _ => format!("Whitelist Application Update ({})", record.application_id),
    };
    let mut payload = String::with_capacity(384);
    payload.push_str("{\"embeds\":[{\"title\":");
    push_json_str(&mut payload, &title);
    payload.push_str(&format!(
        ",\"color\":{color},\"fields\":[{{\"name\":\"Server\",\"value\":"
    ));
    push_json_str(&mut payload, server_name);
    payload.push_str(",\"inline\":true},{\"name\":\"Applicant\",\"value\":");
    push_json_str(&mut payload, &record.display_name);
    payload.push_str(",\"inline\":true},{\"name\":\"Identity\",\"value\":");
    push_json_str(&mut payload, record.identity_id.as_str());
    payload.push_str(",\"inline\":false},{\"name\":\"Status\",\"value\":");
    push_json_str(&mut payload, record.status.as_str());
    payload.push_str(",\"inline\":true}");
    if !record.decision_note.is_empty() {
        payload.push_str(",{\"name\":\"Note\",\"value\":");
        push_json_str(&mut payload, &record.decision_note);
        payload.push_str(",\"inline\":false}");
    }
    payload.push_str("]}]}");

    DiscordWebhookEvent {
        event_kind,
        application_id: record.application_id.clone(),
        identity_id: record.identity_id.as_str().to_owned(),
        display_name: record.display_name.clone(),
        status: record.status,
        payload_json: payload,
    }
}

/// Dispatches a Discord webhook notification strictly off-tick through the server's SSRF-safe
/// [`WebhookHandle`]. Validates the webhook URL before enqueueing and never blocks gameplay.
pub fn dispatch_discord_webhook(
    handle: &WebhookHandle,
    webhook_url: &str,
    event: &DiscordWebhookEvent,
) -> Result<String, String> {
    validate_discord_webhook_url(webhook_url).map_err(|e| e.to_string())?;
    let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    handle.perform_request(
        "whitelist_apps",
        webhook_url.trim(),
        "POST",
        &event.payload_json,
        &headers,
    )
}

// ---------------------------------------------------------------------------
// Admin REST JSON Serialization & Parsing
// ---------------------------------------------------------------------------

/// Encodes [`WhitelistAppConfig`] for admin endpoints with the Discord webhook secret REDACTED.
pub fn encode_config_json_redacted(
    server_id: &str,
    server_name: &str,
    cfg: &WhitelistAppConfig,
) -> String {
    let mut out = String::with_capacity(640);
    out.push_str("{\"server_id\":");
    push_json_str(&mut out, server_id);
    out.push_str(",\"server_name\":");
    push_json_str(&mut out, server_name);
    out.push_str(&format!(",\"enabled\":{},\"intro_text\":", cfg.enabled));
    push_json_str(&mut out, &cfg.intro_text);
    out.push_str(&format!(
        ",\"cooldown_secs\":{},\"withdraw_cooldown_secs\":{},\"expiry_secs\":{},\"retention_secs\":{},\"auto_whitelist_on_accept\":{},\"discord_webhook_configured\":{},\"discord_webhook_redacted\":",
        cfg.cooldown_secs,
        cfg.withdraw_cooldown_secs,
        cfg.expiry_secs,
        cfg.retention_secs,
        cfg.auto_whitelist_on_accept,
        cfg.discord_webhook_url.is_some(),
    ));
    match &cfg.discord_webhook_url {
        Some(url) => push_json_str(&mut out, &redact_discord_webhook_url(url)),
        None => push_json_str(&mut out, ""),
    }
    out.push_str(&format!(
        ",\"notify_discord_on_submit\":{},\"notify_discord_on_decision\":{},\"min_review_role\":",
        cfg.notify_discord_on_submit, cfg.notify_discord_on_decision,
    ));
    push_json_str(&mut out, cfg.min_review_role.as_str());
    out.push_str(",\"min_config_role\":");
    push_json_str(&mut out, cfg.min_config_role.as_str());
    out.push_str(",\"fields\":");
    out.push_str(&encode_fields_array_json(&cfg.fields));
    out.push('}');
    out
}

/// Encodes an [`ApplicationListPage`] for the WebPanel review table.
pub fn encode_list_page_json(page: &ApplicationListPage) -> String {
    let mut out = String::with_capacity(512);
    out.push_str(&format!(
        "{{\"total\":{},\"counts\":{{\"pending\":{},\"accepted\":{},\"rejected\":{},\"withdrawn\":{}}},\"items\":[",
        page.total,
        page.pending_count,
        page.accepted_count,
        page.rejected_count,
        page.withdrawn_count,
    ));
    for (i, app) in page.items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&encode_admin_record_json(app));
    }
    out.push_str("]}");
    out
}

pub fn encode_admin_record_json(app: &WhitelistAppRecord) -> String {
    let mut out = String::with_capacity(420);
    out.push_str("{\"application_id\":");
    push_json_str(&mut out, &app.application_id);
    out.push_str(",\"server_id\":");
    push_json_str(&mut out, &app.server_id);
    out.push_str(",\"identity_id\":");
    push_json_str(&mut out, app.identity_id.as_str());
    out.push_str(",\"display_name\":");
    push_json_str(&mut out, &app.display_name);
    out.push_str(",\"status\":");
    push_json_str(&mut out, app.status.as_str());
    out.push_str(&format!(
        ",\"expired\":{},\"submitted_at_unix\":{},\"updated_at_unix\":{},\"expires_at_unix\":{},\"decided_at_unix\":{},\"decided_by\":",
        app.expired,
        app.submitted_at_unix,
        app.updated_at_unix,
        opt_u64(app.expires_at_unix),
        opt_u64(app.decided_at_unix),
    ));
    match &app.decided_by {
        Some(actor) => push_json_str(&mut out, actor),
        None => out.push_str("null"),
    }
    out.push_str(",\"decision_note\":");
    push_json_str(&mut out, &app.decision_note);
    out.push_str(&format!(",\"revision\":{},\"answers\":", app.revision));
    out.push_str(&encode_answers_array_json(&app.answers));
    out.push('}');
    out
}

pub fn encode_review_outcome_json(outcome: &ReviewOutcome) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("{\"ok\":true,\"application\":");
    out.push_str(&encode_admin_record_json(&outcome.record));
    out.push_str(",\"whitelisted_identity\":");
    match &outcome.should_add_to_whitelist {
        Some(id) => push_json_str(&mut out, id),
        None => out.push_str("null"),
    }
    out.push_str(",\"discord_queued\":");
    out.push_str(if outcome.discord_event.is_some() {
        "true"
    } else {
        "false"
    });
    out.push('}');
    out
}

pub fn encode_form_spec_response(store: &WhitelistAppStore) -> String {
    encode_form_spec_json(&store.form_spec())
}

pub fn encode_status_response(resp: &ApplicantStatusResponse) -> String {
    encode_applicant_status_json(resp)
}

pub fn encode_submit_response(rec: &WhitelistAppRecord) -> String {
    encode_application_record_json(&rec.to_browser_record())
}

/// Encodes a properly JSON-escaped `{"error":"..."}` response body.
pub fn encode_error_json(message: &str) -> String {
    let mut out = String::with_capacity(message.len() + 16);
    out.push_str("{\"error\":");
    push_json_str(&mut out, message);
    out.push('}');
    out
}

/// Encodes a [`PurgeReport`] JSON response body.
pub fn encode_purge_report_json(report: PurgeReport) -> String {
    format!(
        r#"{{"ok":true,"expired_pending":{},"deleted_applications":{},"deleted_notifications":{}}}"#,
        report.expired_pending, report.deleted_applications, report.deleted_notifications
    )
}

/// Target for `POST /v1/whitelist/applications/delete`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeleteWhitelistAppTarget {
    ApplicationId(String),
    IdentityId(String),
}

/// Parses an admin queue filter query string (`status`, percent-encoded `q`, `limit`, `offset`).
pub fn parse_list_filter_query(query: Option<&str>) -> ApplicationListFilter {
    let mut filter = ApplicationListFilter::default();
    let Some(q) = query.filter(|s| !s.is_empty()) else {
        return filter;
    };
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "status" => filter.status = ApplicationStatus::parse_str(v),
            "limit" => {
                if let Ok(n) = v.trim().parse::<usize>() {
                    filter.limit = n.clamp(1, 200);
                }
            }
            "offset" => {
                if let Ok(n) = v.trim().parse::<usize>() {
                    filter.offset = n.min(100_000);
                }
            }
            "q" => {
                let decoded = percent_decode_query_str(v);
                if !decoded.is_empty() {
                    filter.query = Some(decoded);
                }
            }
            _ => {}
        }
    }
    filter
}

/// Parses canonical `actor` and `actor_role` fields from an authenticated Admin REST JSON body.
///
/// Fails closed if `actor_role` is supplied with an invalid role string. Defaults to
/// `("admin_http", ReviewerRole::Superadmin)` only when called directly on loopback Admin HTTP
/// without a forwarded WebPanel `actor_role`.
pub fn parse_reviewer_context_json(json: &str) -> Result<ReviewerContext, String> {
    let mut p = JsonReader::new(json);
    p.skip_ws();
    p.expect('{')?;
    let mut actor: Option<String> = None;
    let mut role: Option<ReviewerRole> = None;
    p.skip_ws();
    if p.peek() != Some('}') {
        loop {
            p.skip_ws();
            let key = p.read_string()?;
            p.skip_ws();
            p.expect(':')?;
            p.skip_ws();
            match key.as_str() {
                "actor" => {
                    if p.try_null() {
                        actor = None;
                    } else {
                        actor = Some(p.read_string()?);
                    }
                }
                "actor_role" => {
                    let raw = p.read_string()?;
                    let parsed = ReviewerRole::parse_role(&raw)
                        .ok_or_else(|| format!("invalid actor_role '{raw}'"))?;
                    role = Some(parsed);
                }
                _ => p.skip_value()?,
            }
            p.skip_ws();
            if p.peek() == Some(',') {
                p.next_char();
            } else {
                break;
            }
        }
    }
    p.expect('}')?;
    p.expect_eof()?;
    Ok(ReviewerContext::new(
        actor.unwrap_or_else(|| "admin_http".to_owned()),
        role.unwrap_or(ReviewerRole::Superadmin),
    ))
}

/// Parses a `POST /v1/whitelist/applications/delete` body into [`DeleteWhitelistAppTarget`].
pub fn parse_delete_request_json(json: &str) -> Result<DeleteWhitelistAppTarget, String> {
    let mut p = JsonReader::new(json);
    p.skip_ws();
    p.expect('{')?;
    let mut app_id: Option<String> = None;
    let mut identity_id: Option<String> = None;
    p.skip_ws();
    if p.peek() != Some('}') {
        loop {
            p.skip_ws();
            let key = p.read_string()?;
            p.skip_ws();
            p.expect(':')?;
            p.skip_ws();
            match key.as_str() {
                "application_id" => {
                    if !p.try_null() {
                        let s = p.read_string()?;
                        if !s.trim().is_empty() {
                            app_id = Some(s.trim().to_owned());
                        }
                    }
                }
                "identity_id" => {
                    if !p.try_null() {
                        let s = p.read_string()?;
                        if !s.trim().is_empty() {
                            identity_id = Some(s.trim().to_owned());
                        }
                    }
                }
                _ => p.skip_value()?,
            }
            p.skip_ws();
            if p.peek() == Some(',') {
                p.next_char();
            } else {
                break;
            }
        }
    }
    p.expect('}')?;
    p.expect_eof()?;
    if let Some(aid) = app_id {
        Ok(DeleteWhitelistAppTarget::ApplicationId(aid))
    } else if let Some(cid) = identity_id {
        Ok(DeleteWhitelistAppTarget::IdentityId(cid))
    } else {
        Err("missing application_id or identity_id".to_owned())
    }
}

fn percent_decode_query_str(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(128));
    let mut i = 0usize;
    while i < bytes.len() && out.len() < 128 {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out)
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses an admin config update JSON object, merging over `base` so unspecified fields (including
/// an existing secret Discord webhook URL) are preserved unless explicitly updated or cleared.
pub fn parse_config_patch_json(
    json: &str,
    base: &WhitelistAppConfig,
) -> Result<WhitelistAppConfig, String> {
    let mut next = base.clone();
    let mut p = JsonReader::new(json);
    p.skip_ws();
    p.expect('{')?;
    p.skip_ws();
    if p.peek() != Some('}') {
        loop {
            p.skip_ws();
            let key = p.read_string()?;
            p.skip_ws();
            p.expect(':')?;
            p.skip_ws();
            match key.as_str() {
                "enabled" => next.enabled = p.read_bool()?,
                "intro_text" => next.intro_text = p.read_string()?,
                "cooldown_secs" => next.cooldown_secs = p.read_u64()?,
                "withdraw_cooldown_secs" => next.withdraw_cooldown_secs = p.read_u64()?,
                "expiry_secs" => next.expiry_secs = p.read_u64()?,
                "retention_secs" => next.retention_secs = p.read_u64()?,
                "auto_whitelist_on_accept" => next.auto_whitelist_on_accept = p.read_bool()?,
                "notify_discord_on_submit" => next.notify_discord_on_submit = p.read_bool()?,
                "notify_discord_on_decision" => next.notify_discord_on_decision = p.read_bool()?,
                "clear_discord_webhook" => {
                    if p.read_bool()? {
                        next.discord_webhook_url = None;
                    }
                }
                "discord_webhook_url" => {
                    if p.try_null() {
                        next.discord_webhook_url = None;
                    } else {
                        let s = p.read_string()?;
                        if s.trim().is_empty() {
                            next.discord_webhook_url = None;
                        } else {
                            next.discord_webhook_url = Some(s.trim().to_owned());
                        }
                    }
                }
                "min_review_role" => {
                    let s = p.read_string()?;
                    next.min_review_role = ReviewerRole::parse_role(&s)
                        .ok_or_else(|| format!("invalid min_review_role '{s}'"))?;
                }
                "min_config_role" => {
                    let s = p.read_string()?;
                    next.min_config_role = ReviewerRole::parse_role(&s)
                        .ok_or_else(|| format!("invalid min_config_role '{s}'"))?;
                }
                "fields" => {
                    next.fields = parse_fields_inline(&mut p)?;
                }
                _ => p.skip_value()?,
            }
            p.skip_ws();
            if p.peek() == Some(',') {
                p.next_char();
            } else {
                break;
            }
        }
    }
    p.expect('}')?;
    p.expect_eof()?;
    Ok(next)
}

/// Parses an admin review decision request JSON body.
pub fn parse_review_decision_json(json: &str) -> Result<ReviewDecisionRequest, String> {
    let mut p = JsonReader::new(json);
    p.skip_ws();
    p.expect('{')?;
    let mut application_id = String::new();
    let mut decision: Option<ReviewDecision> = None;
    let mut decision_note = String::new();
    let mut expected_revision: Option<u64> = None;
    let mut add_to_whitelist: Option<bool> = None;
    p.skip_ws();
    if p.peek() != Some('}') {
        loop {
            p.skip_ws();
            let key = p.read_string()?;
            p.skip_ws();
            p.expect(':')?;
            p.skip_ws();
            match key.as_str() {
                "application_id" => application_id = p.read_string()?,
                "decision" => {
                    let raw = p.read_string()?;
                    decision = ReviewDecision::parse_str(&raw);
                    if decision.is_none() {
                        return Err(format!("invalid decision '{raw}'"));
                    }
                }
                "decision_note" | "reason" => decision_note = p.read_string()?,
                "expected_revision" => expected_revision = p.read_opt_u64()?,
                "add_to_whitelist" => {
                    if p.try_null() {
                        add_to_whitelist = None;
                    } else {
                        add_to_whitelist = Some(p.read_bool()?);
                    }
                }
                _ => p.skip_value()?,
            }
            p.skip_ws();
            if p.peek() == Some(',') {
                p.next_char();
            } else {
                break;
            }
        }
    }
    p.expect('}')?;
    p.expect_eof()?;
    if application_id.trim().is_empty() {
        return Err("missing application_id".to_owned());
    }
    let Some(decision) = decision else {
        return Err("missing decision ('accept' or 'reject')".to_owned());
    };
    Ok(ReviewDecisionRequest {
        application_id: application_id.trim().to_owned(),
        decision,
        decision_note,
        expected_revision,
        add_to_whitelist,
    })
}

fn parse_fields_inline(p: &mut JsonReader<'_>) -> Result<Vec<ApplicationFormField>, String> {
    p.expect('[')?;
    let mut out = Vec::new();
    p.skip_ws();
    if p.peek() != Some(']') {
        loop {
            p.skip_ws();
            p.expect('{')?;
            let mut id = String::new();
            let mut label = String::new();
            let mut field_type = FormFieldType::ShortText;
            let mut required = true;
            let mut max_len = 256usize;
            let mut options = Vec::new();
            let mut placeholder = String::new();
            let mut help_text = String::new();
            p.skip_ws();
            if p.peek() != Some('}') {
                loop {
                    p.skip_ws();
                    let key = p.read_string()?;
                    p.skip_ws();
                    p.expect(':')?;
                    p.skip_ws();
                    match key.as_str() {
                        "id" => id = p.read_string()?,
                        "label" => label = p.read_string()?,
                        "field_type" => {
                            let raw = p.read_string()?;
                            field_type = FormFieldType::parse_str(&raw)
                                .ok_or_else(|| format!("unknown field_type '{raw}'"))?;
                        }
                        "required" => required = p.read_bool()?,
                        "max_len" => max_len = p.read_u64()? as usize,
                        "options" => {
                            p.expect('[')?;
                            p.skip_ws();
                            if p.peek() != Some(']') {
                                loop {
                                    p.skip_ws();
                                    options.push(p.read_string()?);
                                    p.skip_ws();
                                    if p.peek() == Some(',') {
                                        p.next_char();
                                    } else {
                                        break;
                                    }
                                }
                            }
                            p.expect(']')?;
                        }
                        "placeholder" => placeholder = p.read_string()?,
                        "help_text" => help_text = p.read_string()?,
                        _ => p.skip_value()?,
                    }
                    p.skip_ws();
                    if p.peek() == Some(',') {
                        p.next_char();
                    } else {
                        break;
                    }
                }
            }
            p.expect('}')?;
            out.push(ApplicationFormField {
                id,
                label,
                field_type,
                required,
                max_len,
                options,
                placeholder,
                help_text,
            });
            p.skip_ws();
            if p.peek() == Some(',') {
                p.next_char();
            } else {
                break;
            }
        }
    }
    p.expect(']')?;
    Ok(out)
}

fn encode_fields_array_json(fields: &[ApplicationFormField]) -> String {
    let mut out = String::from("[");
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&encode_form_field_json(f));
    }
    out.push(']');
    out
}

fn encode_answers_array_json(answers: &[ApplicationAnswer]) -> String {
    let mut out = String::from("[");
    for (i, a) in answers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"field_id\":");
        push_json_str(&mut out, &a.field_id);
        out.push_str(",\"value\":");
        push_json_str(&mut out, &a.value);
        out.push('}');
    }
    out.push(']');
    out
}

fn parse_answers_json_array(text: &str) -> Result<Vec<ApplicationAnswer>, String> {
    let mut p = JsonReader::new(text);
    p.skip_ws();
    p.expect('[')?;
    let mut out = Vec::new();
    p.skip_ws();
    if p.peek() != Some(']') {
        loop {
            p.skip_ws();
            p.expect('{')?;
            let mut field_id = String::new();
            let mut value = String::new();
            p.skip_ws();
            if p.peek() != Some('}') {
                loop {
                    p.skip_ws();
                    let key = p.read_string()?;
                    p.skip_ws();
                    p.expect(':')?;
                    p.skip_ws();
                    match key.as_str() {
                        "field_id" => field_id = p.read_string()?,
                        "value" => value = p.read_string()?,
                        _ => p.skip_value()?,
                    }
                    p.skip_ws();
                    if p.peek() == Some(',') {
                        p.next_char();
                    } else {
                        break;
                    }
                }
            }
            p.expect('}')?;
            out.push(ApplicationAnswer { field_id, value });
            p.skip_ws();
            if p.peek() == Some(',') {
                p.next_char();
            } else {
                break;
            }
        }
    }
    p.expect(']')?;
    p.expect_eof()?;
    Ok(out)
}

fn opt_u64(v: Option<u64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_owned(),
    }
}

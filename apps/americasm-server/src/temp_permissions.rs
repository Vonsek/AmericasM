//! F20: Temporary Staff Permissions — time-limited administrative roles & individual ACE grants.
//!
//! Security & operational guarantees:
//! - **Temporary roles & individual permissions:** Supports time-limited roles (`Viewer`,
//!   `Moderator`, `Admin`) and granular ACE permission grants (`command.kick`, `admin.resmon`, etc.).
//! - **Strict anti-privilege-escalation guard:**
//!   - Permanent/Owner elevation (`Superadmin`/`Owner`, `"*"`, `"owner.*"`, `"superadmin.*"`) is
//!     unconditionally forbidden.
//!   - Every grant MUST have bounded UTC start & end timestamps (`1s..=30 days`); permanent grants
//!     are forbidden.
//!   - A granter cannot grant roles or permissions they do not permanently hold, cannot widen an
//!     exact permission into a wildcard, cannot self-grant (including across linked aliases), and
//!     cannot launder temporary authority into new temporary grants for others.
//! - **Optional recurring UTC staff shifts:** Supports both daytime (`09:00..17:00 UTC`) and
//!   overnight (`22:00..06:00 UTC` crossing midnight) weekday schedules bounded by an outer UTC window.
//! - **Automatic mid-session expiration without logout + execution-time recheck:** Every action
//!   re-evaluates active grants at live UTC time (`[starts_at, ends_at)` half-open interval),
//!   immediately revoking elevated access on expiration or revocation while the staff member stays
//!   connected/logged in.
//! - **Explicit ACE deny precedence:** Explicit `deny` rules in [`AceEngine`] always override
//!   temporary `allow` grants (fail-closed).
//! - **Atomic persistence across server restarts:** CSPRNG temp file + `sync_all` + `rename`,
//!   symlink refusal, bounded reads, and strict reload validation rejecting tampered owner/wildcard rows.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use americasm_scripting::{AceEngine, ace_object_matches, normalize_ace_token};

use crate::admin_approval::{normalize_canonical_actor, redact_secrets};

/// Maximum duration of any single temporary staff grant (30 days in seconds).
/// Prevents disguising permanent grants as distant-future temporary grants.
pub const MAX_TEMP_GRANT_DURATION_SECS: u64 = 30 * 24 * 60 * 60;

/// Maximum simultaneously stored grants (active + historical) in memory.
pub const MAX_STORED_TEMP_GRANTS: usize = 1024;

/// Maximum simultaneously active/scheduled grants.
pub const MAX_ACTIVE_TEMP_GRANTS: usize = 256;

/// Maximum retained in-memory audit events.
pub const MAX_TEMP_PERM_AUDIT_EVENTS: usize = 1024;

/// Maximum persisted file size read from disk (2 MiB).
const MAX_STATE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Version header for atomic persistence files.
const STATE_FILE_HEADER: &str = "americasm-temp-perms-v1";

/// Maximum principal BFS visits mirroring `americasm-scripting::ace`.
const MAX_ACE_BFS_VISITS: usize = 256;

/// Temporary role tiers that may be granted for a bounded UTC window.
///
/// `Superadmin` / `Owner` is intentionally excluded at the type level so no temporary grant
/// can ever elevate an account to server owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum TempStaffRole {
    Viewer = 1,
    Moderator = 2,
    Admin = 3,
}

impl TempStaffRole {
    pub fn level(self) -> u8 {
        self as u8
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Moderator => "moderator",
            Self::Admin => "admin",
        }
    }

    /// Parses a temporary role string, unconditionally rejecting `"superadmin"` / `"owner"`.
    pub fn parse(raw: &str) -> Result<Self, TempPermError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "viewer" => Ok(Self::Viewer),
            "moderator" | "mod" => Ok(Self::Moderator),
            "admin" => Ok(Self::Admin),
            "superadmin" | "owner" | "root" => Err(TempPermError::OwnerElevationForbidden),
            _ => Err(TempPermError::InvalidGrant("unknown role tier".to_owned())),
        }
    }
}

/// Kind of temporary staff grant: either a temporary RBAC role or an individual ACE permission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TempGrantKind {
    Role(TempStaffRole),
    Permission(String),
}

impl TempGrantKind {
    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::Role(_) => "role",
            Self::Permission(_) => "perm",
        }
    }

    pub fn value_str(&self) -> &str {
        match self {
            Self::Role(r) => r.as_str(),
            Self::Permission(p) => p.as_str(),
        }
    }
}

/// Optional recurring UTC shift schedule inside a grant's outer `[starts_at, ends_at)` window.
///
/// - `days_of_week_mask`: 7-bit mask (`bit 0 = Mon`, `bit 1 = Tue`, ..., `bit 6 = Sun`), non-zero.
/// - `start_minute_utc` / `end_minute_utc`: minutes from `00:00 UTC` (`0..1440`, `start != end`).
/// - Supports both daytime shifts (`start < end`) and overnight shifts crossing midnight UTC (`start > end`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecurringShiftUtc {
    pub days_of_week_mask: u8,
    pub start_minute_utc: u16,
    pub end_minute_utc: u16,
}

impl RecurringShiftUtc {
    pub fn new(
        days_of_week_mask: u8,
        start_minute_utc: u16,
        end_minute_utc: u16,
    ) -> Result<Self, TempPermError> {
        if days_of_week_mask == 0 || (days_of_week_mask & !0x7F) != 0 {
            return Err(TempPermError::InvalidShift(
                "days_of_week_mask must select at least one day (bits 0..6 for Mon..Sun)"
                    .to_owned(),
            ));
        }
        if start_minute_utc >= 1440 || end_minute_utc >= 1440 || start_minute_utc == end_minute_utc
        {
            return Err(TempPermError::InvalidShift(
                "shift start/end minutes must be in 0..1440 and distinct".to_owned(),
            ));
        }
        Ok(Self {
            days_of_week_mask,
            start_minute_utc,
            end_minute_utc,
        })
    }

    /// Evaluates whether `now_unix_secs` falls inside an active UTC shift slot.
    pub fn is_active_at(self, now_unix_secs: u64) -> bool {
        let (weekday, minute) = unix_secs_to_utc_weekday_and_minute(now_unix_secs);
        let today_bit = 1u8 << weekday;
        if self.start_minute_utc < self.end_minute_utc {
            (self.days_of_week_mask & today_bit) != 0
                && minute >= self.start_minute_utc
                && minute < self.end_minute_utc
        } else {
            // Overnight shift crossing 00:00 UTC:
            // Active either on the starting day from start_minute..24:00,
            // OR on the following day from 00:00..end_minute if yesterday was a shift day.
            let prev_weekday = (weekday + 6) % 7;
            let prev_bit = 1u8 << prev_weekday;
            ((self.days_of_week_mask & today_bit) != 0 && minute >= self.start_minute_utc)
                || ((self.days_of_week_mask & prev_bit) != 0 && minute < self.end_minute_utc)
        }
    }

    pub fn format_spec(self) -> String {
        format!(
            "{}:{:02}:{:02}-{:02}:{:02}",
            self.days_of_week_mask,
            self.start_minute_utc / 60,
            self.start_minute_utc % 60,
            self.end_minute_utc / 60,
            self.end_minute_utc % 60,
        )
    }

    pub fn parse_spec(raw: &str) -> Result<Self, TempPermError> {
        let (mask_str, range_str) = raw
            .trim()
            .split_once(':')
            .ok_or_else(|| TempPermError::InvalidShift("malformed shift spec".to_owned()))?;
        let mask = mask_str
            .parse::<u8>()
            .map_err(|_| TempPermError::InvalidShift("invalid weekday mask".to_owned()))?;
        let (start_hm, end_hm) = range_str
            .split_once('-')
            .ok_or_else(|| TempPermError::InvalidShift("malformed shift time range".to_owned()))?;
        let start_min = parse_hhmm_utc(start_hm)?;
        let end_min = parse_hhmm_utc(end_hm)?;
        Self::new(mask, start_min, end_min)
    }
}

/// Pure-Rust O(1) UTC calendar mapping: `1970-01-01` was Thursday (`weekday = 3` where `Mon = 0 .. Sun = 6`).
pub fn unix_secs_to_utc_weekday_and_minute(unix_secs: u64) -> (u8, u16) {
    let days = unix_secs / 86_400;
    let weekday = ((days + 3) % 7) as u8;
    let minute = ((unix_secs % 86_400) / 60) as u16;
    (weekday, minute)
}

fn parse_hhmm_utc(raw: &str) -> Result<u16, TempPermError> {
    let (h_s, m_s) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| TempPermError::InvalidShift("expected HH:MM".to_owned()))?;
    let h = h_s
        .parse::<u16>()
        .map_err(|_| TempPermError::InvalidShift("invalid hour".to_owned()))?;
    let m = m_s
        .parse::<u16>()
        .map_err(|_| TempPermError::InvalidShift("invalid minute".to_owned()))?;
    if h >= 24 || m >= 60 {
        return Err(TempPermError::InvalidShift(
            "hour must be 0..23 and minute 0..59".to_owned(),
        ));
    }
    Ok(h * 60 + m)
}

/// Verified permanent authority of an admin attempting to create or revoke temporary grants.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GranterAuthority {
    pub canonical_id: String,
    pub display_name: String,
    /// Permanent (non-temporary) RBAC role tier (`1=Viewer, 2=Moderator, 3=Admin, 4=Superadmin`).
    pub permanent_role: u8,
    /// Effective RBAC role tier at the moment of the request (for detecting temporary-only elevation).
    pub effective_role: u8,
    /// True if the granter's elevated authority comes from a temporary grant rather than permanent staff rank.
    pub is_temporary_authority: bool,
    /// Permanent ACE permissions held by this granter (used when `permanent_role < 4`).
    pub permanent_permissions: BTreeSet<String>,
}

impl GranterAuthority {
    /// Constructs a verified permanent staff granter.
    pub fn permanent(
        username: &str,
        permanent_role: u8,
        permanent_permissions: BTreeSet<String>,
    ) -> Result<Self, TempPermError> {
        let canonical_id =
            normalize_canonical_actor(username).map_err(|_| TempPermError::InvalidActor)?;
        if !(1..=4).contains(&permanent_role) {
            return Err(TempPermError::InvalidActor);
        }
        let mut norm_perms = BTreeSet::new();
        for p in permanent_permissions {
            if let Ok(tok) = normalize_ace_token(&p) {
                norm_perms.insert(tok);
            }
        }
        Ok(Self {
            canonical_id,
            display_name: username.trim().to_owned(),
            permanent_role,
            effective_role: permanent_role,
            is_temporary_authority: false,
            permanent_permissions: norm_perms,
        })
    }

    /// Constructs a granter whose elevated role comes from an active temporary grant
    /// (always rejected from minting or laundering new temporary grants!).
    pub fn from_temporary_session(username: &str, permanent_role: u8, effective_role: u8) -> Self {
        let canonical_id = normalize_canonical_actor(username)
            .unwrap_or_else(|_| username.trim().to_ascii_lowercase());
        Self {
            canonical_id,
            display_name: username.trim().to_owned(),
            permanent_role,
            effective_role,
            is_temporary_authority: true,
            permanent_permissions: BTreeSet::new(),
        }
    }
}

/// Request payload to create a new time-limited staff grant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TempGrantRequest {
    pub grantee: String,
    pub kind: TempGrantKind,
    pub starts_at_unix_secs: u64,
    pub ends_at_unix_secs: u64,
    pub recurring_shift: Option<RecurringShiftUtc>,
    pub reason: String,
}

/// Live computed status of a temporary grant at a given UTC timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TempGrantStatus {
    Scheduled,
    Active,
    OffShift,
    Expired,
    Revoked,
}

impl TempGrantStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Active => "active",
            Self::OffShift => "off_shift",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }
}

/// Persisted temporary staff grant record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TempGrantRecord {
    pub id: String,
    pub grantee_canonical_id: String,
    pub grantee_display_name: String,
    pub kind: TempGrantKind,
    pub starts_at_unix_secs: u64,
    pub ends_at_unix_secs: u64,
    pub recurring_shift: Option<RecurringShiftUtc>,
    pub granted_by_canonical_id: String,
    pub granted_by_display_name: String,
    pub granted_at_unix_secs: u64,
    pub reason: String,
    pub revoked_at_unix_secs: Option<u64>,
    pub revoked_by_canonical_id: Option<String>,
    pub revoke_reason: Option<String>,
    pub expiry_audited: bool,
}

impl TempGrantRecord {
    /// Computes the exact live status at `now_unix_secs` (half-open `[starts_at, ends_at)`).
    pub fn status_at(&self, now_unix_secs: u64) -> TempGrantStatus {
        if self.revoked_at_unix_secs.is_some() {
            return TempGrantStatus::Revoked;
        }
        if now_unix_secs >= self.ends_at_unix_secs {
            return TempGrantStatus::Expired;
        }
        if now_unix_secs < self.starts_at_unix_secs {
            return TempGrantStatus::Scheduled;
        }
        if let Some(shift) = self.recurring_shift
            && !shift.is_active_at(now_unix_secs)
        {
            return TempGrantStatus::OffShift;
        }
        TempGrantStatus::Active
    }

    pub fn is_active_at(&self, now_unix_secs: u64) -> bool {
        self.status_at(now_unix_secs) == TempGrantStatus::Active
    }

    pub fn is_terminal_at(&self, now_unix_secs: u64) -> bool {
        matches!(
            self.status_at(now_unix_secs),
            TempGrantStatus::Expired | TempGrantStatus::Revoked
        )
    }

    pub fn to_json(&self, now_unix_secs: u64) -> String {
        let shift_json = match self.recurring_shift {
            Some(s) => format!(r#""{}""#, escape_json(&s.format_spec())),
            None => "null".to_owned(),
        };
        let revoked_by = self.revoked_by_canonical_id.as_deref().unwrap_or("");
        let revoke_reason = self.revoke_reason.as_deref().unwrap_or("");
        format!(
            r#"{{"id":"{}","grantee":"{}","kind":"{}","value":"{}","starts_at_unix_secs":{},"ends_at_unix_secs":{},"recurring_shift":{},"granted_by":"{}","granted_at_unix_secs":{},"reason":"{}","status":"{}","revoked_at_unix_secs":{},"revoked_by":"{}","revoke_reason":"{}"}}"#,
            escape_json(&self.id),
            escape_json(&self.grantee_display_name),
            self.kind.kind_tag(),
            escape_json(self.kind.value_str()),
            self.starts_at_unix_secs,
            self.ends_at_unix_secs,
            shift_json,
            escape_json(&self.granted_by_display_name),
            self.granted_at_unix_secs,
            escape_json(&redact_secrets(&self.reason)),
            self.status_at(now_unix_secs).as_str(),
            self.revoked_at_unix_secs.unwrap_or(0),
            escape_json(revoked_by),
            escape_json(&redact_secrets(revoke_reason)),
        )
    }
}

/// Immutable audit record for every F20 grant, revocation, expiration, escalation block, and check.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TempPermAuditEvent {
    pub unix_secs: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
}

impl TempPermAuditEvent {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"unix_secs":{},"actor":"{}","action":"{}","target":"{}","detail":"{}"}}"#,
            self.unix_secs,
            escape_json(&self.actor),
            escape_json(&self.action),
            escape_json(&redact_secrets(&self.target)),
            escape_json(&redact_secrets(&self.detail)),
        )
    }
}

/// Typed security and validation errors for temporary staff permissions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TempPermError {
    InvalidActor,
    InvalidGrant(String),
    InvalidTimeWindow,
    InvalidShift(String),
    OwnerElevationForbidden,
    PermanentGrantForbidden,
    SelfGrantForbidden,
    TemporaryGranterForbidden,
    PrivilegeEscalationForbidden,
    CapacityExceeded,
    NotFound,
    AlreadyRevoked,
    AlreadyExpired,
    EntropyUnavailable,
}

impl fmt::Display for TempPermError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidActor => write!(f, "invalid or generic staff identity"),
            Self::InvalidGrant(msg) => write!(f, "invalid temporary grant: {msg}"),
            Self::InvalidTimeWindow => {
                write!(
                    f,
                    "ends_at_unix_secs must be strictly greater than starts_at_unix_secs"
                )
            }
            Self::InvalidShift(msg) => write!(f, "invalid recurring UTC shift: {msg}"),
            Self::OwnerElevationForbidden => write!(
                f,
                "forbidden: temporary grants can never elevate to owner/superadmin or wildcard '*'"
            ),
            Self::PermanentGrantForbidden => write!(
                f,
                "forbidden: temporary grants must have a bounded UTC end time <= 30 days"
            ),
            Self::SelfGrantForbidden => {
                write!(
                    f,
                    "forbidden: staff cannot grant temporary permissions to themselves"
                )
            }
            Self::TemporaryGranterForbidden => write!(
                f,
                "forbidden: temporary authority cannot be used to issue or revoke temporary grants"
            ),
            Self::PrivilegeEscalationForbidden => write!(
                f,
                "forbidden: granter cannot grant roles or permissions they do not permanently hold"
            ),
            Self::CapacityExceeded => write!(f, "maximum active temporary grants reached"),
            Self::NotFound => write!(f, "temporary grant not found"),
            Self::AlreadyRevoked => write!(f, "temporary grant is already revoked"),
            Self::AlreadyExpired => write!(f, "temporary grant has already expired"),
            Self::EntropyUnavailable => write!(f, "system CSPRNG entropy unavailable"),
        }
    }
}

impl std::error::Error for TempPermError {}

/// Stateful manager enforcing time-limited roles, individual permissions, recurring UTC shifts,
/// anti-privilege-escalation guards, execution-time rechecks, audit logging, and persistence.
#[derive(Default)]
pub struct TempPermissionManager {
    identity_aliases: BTreeMap<String, String>,
    grants: BTreeMap<String, TempGrantRecord>,
    order: VecDeque<String>,
    audit: VecDeque<TempPermAuditEvent>,
}

impl TempPermissionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an operator alias linking e.g. `cta:<hex>` and WebPanel username `alice`
    /// so self-grant checks and unified permission lookups resolve to one canonical identity.
    pub fn register_identity_alias(
        &mut self,
        alias_id: &str,
        canonical_id: &str,
    ) -> Result<(), TempPermError> {
        let a = normalize_canonical_actor(alias_id).map_err(|_| TempPermError::InvalidActor)?;
        let c = normalize_canonical_actor(canonical_id).map_err(|_| TempPermError::InvalidActor)?;
        self.identity_aliases.insert(a, c);
        Ok(())
    }

    pub fn resolve_canonical_id(&self, raw: &str) -> Result<String, TempPermError> {
        let base = normalize_canonical_actor(raw).map_err(|_| TempPermError::InvalidActor)?;
        Ok(self.resolve_normalized(&base))
    }

    fn resolve_normalized(&self, norm: &str) -> String {
        let mut cur = norm;
        for _ in 0..4 {
            match self.identity_aliases.get(cur) {
                Some(next) if next.as_str() != cur => cur = next.as_str(),
                _ => break,
            }
        }
        cur.to_owned()
    }

    /// Issues a new time-limited temporary role or individual permission grant after enforcing
    /// all anti-privilege-escalation and UTC time-window invariants.
    pub fn grant(
        &mut self,
        granter: &GranterAuthority,
        req: TempGrantRequest,
        now_unix_secs: u64,
    ) -> Result<TempGrantRecord, TempPermError> {
        let granter_canon = self.resolve_normalized(&granter.canonical_id);
        let grantee_canon = self.resolve_canonical_id(&req.grantee)?;
        let grantee_display = req.grantee.trim().to_owned();

        // 1. Block temporary-to-temporary authority laundering!
        if granter.is_temporary_authority {
            self.record_audit(
                now_unix_secs,
                &granter_canon,
                "temp_grant_escalation_blocked",
                &grantee_canon,
                "blocked: temporary authority cannot issue grants",
            );
            return Err(TempPermError::TemporaryGranterForbidden);
        }

        // 2. Block self-granting (including across linked aliases & "owner"/"superadmin").
        if granter_canon == grantee_canon {
            self.record_audit(
                now_unix_secs,
                &granter_canon,
                "temp_grant_escalation_blocked",
                &grantee_canon,
                "blocked: self-grant forbidden",
            );
            return Err(TempPermError::SelfGrantForbidden);
        }

        // 3. Validate bounded UTC time window (no permanent, zero-length, or past-ended grants).
        if req.ends_at_unix_secs == 0 || req.ends_at_unix_secs <= req.starts_at_unix_secs {
            return Err(TempPermError::InvalidTimeWindow);
        }
        let duration = req.ends_at_unix_secs - req.starts_at_unix_secs;
        if duration > MAX_TEMP_GRANT_DURATION_SECS {
            self.record_audit(
                now_unix_secs,
                &granter_canon,
                "temp_grant_escalation_blocked",
                &grantee_canon,
                &format!(
                    "blocked: duration {duration}s exceeds max {MAX_TEMP_GRANT_DURATION_SECS}s"
                ),
            );
            return Err(TempPermError::PermanentGrantForbidden);
        }
        if req.ends_at_unix_secs <= now_unix_secs {
            return Err(TempPermError::AlreadyExpired);
        }

        // 4. Anti-privilege-escalation check on requested grant kind.
        let normalized_kind = match &req.kind {
            TempGrantKind::Role(role) => {
                // Only permanent Admin (3) or Superadmin (4) can manage staff grants,
                // and granter's permanent role must cover the granted role.
                if granter.permanent_role < 3 || granter.permanent_role < role.level() {
                    self.record_audit(
                        now_unix_secs,
                        &granter_canon,
                        "temp_grant_escalation_blocked",
                        &grantee_canon,
                        &format!(
                            "blocked: granter permanent_role={} cannot grant role {}",
                            granter.permanent_role,
                            role.as_str()
                        ),
                    );
                    return Err(TempPermError::PrivilegeEscalationForbidden);
                }
                TempGrantKind::Role(*role)
            }
            TempGrantKind::Permission(raw_perm) => {
                let norm_perm = normalize_ace_token(raw_perm).map_err(|_| {
                    TempPermError::InvalidGrant("invalid ACE permission token".to_owned())
                })?;
                if is_forbidden_owner_permission(&norm_perm) {
                    self.record_audit(
                        now_unix_secs,
                        &granter_canon,
                        "temp_grant_escalation_blocked",
                        &grantee_canon,
                        &format!("blocked: owner-level permission '{norm_perm}' forbidden"),
                    );
                    return Err(TempPermError::OwnerElevationForbidden);
                }
                if granter.permanent_role < 3 {
                    self.record_audit(
                        now_unix_secs,
                        &granter_canon,
                        "temp_grant_escalation_blocked",
                        &grantee_canon,
                        &format!(
                            "blocked: granter permanent_role={} cannot grant permission '{norm_perm}'",
                            granter.permanent_role
                        ),
                    );
                    return Err(TempPermError::PrivilegeEscalationForbidden);
                }
                if granter.permanent_role < 4
                    && (is_superadmin_only_permission(&norm_perm)
                        || !granter_subsumes_permission(&granter.permanent_permissions, &norm_perm))
                {
                    self.record_audit(
                        now_unix_secs,
                        &granter_canon,
                        "temp_grant_escalation_blocked",
                        &grantee_canon,
                        &format!("blocked: granter lacks permanent permission '{norm_perm}'"),
                    );
                    return Err(TempPermError::PrivilegeEscalationForbidden);
                }
                TempGrantKind::Permission(norm_perm)
            }
        };

        // 5. Enforce bounded active grant cap after sweeping newly expired entries.
        self.sweep_expired(now_unix_secs);
        let active_count = self
            .grants
            .values()
            .filter(|g| !g.is_terminal_at(now_unix_secs))
            .count();
        if active_count >= MAX_ACTIVE_TEMP_GRANTS {
            return Err(TempPermError::CapacityExceeded);
        }

        let id = generate_grant_id()?;
        let reason = sanitize_note(&req.reason, 256);
        let rec = TempGrantRecord {
            id: id.clone(),
            grantee_canonical_id: grantee_canon.clone(),
            grantee_display_name: grantee_display,
            kind: normalized_kind,
            starts_at_unix_secs: req.starts_at_unix_secs,
            ends_at_unix_secs: req.ends_at_unix_secs,
            recurring_shift: req.recurring_shift,
            granted_by_canonical_id: granter_canon.clone(),
            granted_by_display_name: granter.display_name.clone(),
            granted_at_unix_secs: now_unix_secs,
            reason: reason.clone(),
            revoked_at_unix_secs: None,
            revoked_by_canonical_id: None,
            revoke_reason: None,
            expiry_audited: false,
        };

        let shift_note = rec
            .recurring_shift
            .map_or_else(|| "none".to_owned(), |s| s.format_spec());
        let detail = format!(
            "id={} {}:{} window={}..{} shift={} reason={}",
            rec.id,
            rec.kind.kind_tag(),
            rec.kind.value_str(),
            rec.starts_at_unix_secs,
            rec.ends_at_unix_secs,
            shift_note,
            reason
        );
        self.grants.insert(id.clone(), rec.clone());
        self.order.push_back(id);
        self.prune_history(now_unix_secs);
        self.record_audit(
            now_unix_secs,
            &granter_canon,
            "temp_grant_created",
            &grantee_canon,
            &detail,
        );
        Ok(rec)
    }

    /// Immediately revokes an active or scheduled grant so the grantee's very next action
    /// is denied without waiting for logout or disconnect.
    pub fn revoke(
        &mut self,
        revoker: &GranterAuthority,
        grant_id: &str,
        reason: &str,
        now_unix_secs: u64,
    ) -> Result<TempGrantRecord, TempPermError> {
        let revoker_canon = self.resolve_normalized(&revoker.canonical_id);
        if revoker.is_temporary_authority {
            return Err(TempPermError::TemporaryGranterForbidden);
        }
        if revoker.permanent_role < 3 {
            return Err(TempPermError::PrivilegeEscalationForbidden);
        }

        let current = self
            .grants
            .get(grant_id)
            .ok_or(TempPermError::NotFound)?
            .clone();

        if current.revoked_at_unix_secs.is_some() {
            return Err(TempPermError::AlreadyRevoked);
        }
        if now_unix_secs >= current.ends_at_unix_secs {
            return Err(TempPermError::AlreadyExpired);
        }

        // Non-superadmin Admins can only revoke grants they issued or grants within their own authority.
        let live_granted_by = self.resolve_normalized(&current.granted_by_canonical_id);
        if revoker.permanent_role < 4 && live_granted_by != revoker_canon {
            let allowed = match &current.kind {
                TempGrantKind::Role(r) => revoker.permanent_role >= r.level(),
                TempGrantKind::Permission(p) => {
                    !is_superadmin_only_permission(p)
                        && granter_subsumes_permission(&revoker.permanent_permissions, p)
                }
            };
            if !allowed {
                return Err(TempPermError::PrivilegeEscalationForbidden);
            }
        }

        let clean_reason = sanitize_note(reason, 256);
        let slot = self
            .grants
            .get_mut(grant_id)
            .ok_or(TempPermError::NotFound)?;
        slot.revoked_at_unix_secs = Some(now_unix_secs);
        slot.revoked_by_canonical_id = Some(revoker_canon.clone());
        slot.revoke_reason = Some(clean_reason.clone());
        let updated = slot.clone();

        self.record_audit(
            now_unix_secs,
            &revoker_canon,
            "temp_grant_revoked",
            &updated.grantee_canonical_id,
            &format!(
                "id={} {}:{} reason={}",
                updated.id,
                updated.kind.kind_tag(),
                updated.kind.value_str(),
                clean_reason
            ),
        );
        Ok(updated)
    }

    /// Computes the live effective RBAC role tier (`0..=4`) for `subject` at `now_unix_secs`,
    /// taking `max(base_permanent_role, active temporary role grants)` without requiring logout.
    pub fn effective_role_at(
        &self,
        subject: &str,
        base_permanent_role: u8,
        now_unix_secs: u64,
    ) -> u8 {
        let Ok(canon) = self.resolve_canonical_id(subject) else {
            return base_permanent_role;
        };
        let mut best = base_permanent_role;
        for grant in self.grants.values() {
            if self.resolve_normalized(&grant.grantee_canonical_id) == canon
                && grant.is_active_at(now_unix_secs)
                && let TempGrantKind::Role(r) = grant.kind
            {
                best = best.max(r.level());
            }
        }
        best
    }

    /// Execution-time recheck for an RBAC role requirement at `now_unix_secs`.
    pub fn check_role_at(
        &self,
        subject: &str,
        base_permanent_role: u8,
        required_role: u8,
        now_unix_secs: u64,
    ) -> bool {
        self.effective_role_at(subject, base_permanent_role, now_unix_secs) >= required_role
    }

    /// Returns `true` if `ace` contains an explicit `deny` rule for `subject` (or any linked
    /// canonical alias) matching `object`. Explicit ACE `deny` ALWAYS overrides both temporary
    /// permission grants AND temporary role elevation.
    pub fn is_explicitly_denied(&self, subject: &str, ace: &AceEngine, object: &str) -> bool {
        let Ok(norm_obj) = normalize_ace_token(object) else {
            return false;
        };
        let Ok(canon) = self.resolve_canonical_id(subject) else {
            return false;
        };
        let mut linked_ids: BTreeSet<String> = BTreeSet::new();
        linked_ids.insert(subject.trim().to_ascii_lowercase());
        linked_ids.insert(canon.clone());
        for alias_key in self.identity_aliases.keys() {
            if self.resolve_normalized(alias_key) == canon {
                linked_ids.insert(alias_key.clone());
            }
        }
        linked_ids
            .iter()
            .any(|id| is_explicitly_denied_in_ace(ace, id, &norm_obj))
    }

    /// Execution-time recheck for a specific ACE/admin permission object at `now_unix_secs`.
    ///
    /// Precedence (fail-closed):
    /// 1. Explicit ACE `deny` in `ace` ALWAYS wins -> `false`.
    /// 2. Permanent `Superadmin (4)` or permanent ACE `allow` in `ace` -> `true`.
    /// 3. Active, non-revoked, in-window, in-shift temporary permission grant matching `object` -> `true`.
    /// 4. Default fail-closed -> `false`.
    pub fn check_permission_at(
        &self,
        subject: &str,
        base_permanent_role: u8,
        ace: Option<&AceEngine>,
        object: &str,
        now_unix_secs: u64,
    ) -> bool {
        let Ok(norm_obj) = normalize_ace_token(object) else {
            return false;
        };
        let Ok(canon) = self.resolve_canonical_id(subject) else {
            return false;
        };

        // 1. Explicit ACE deny on `subject`, `canon`, OR any linked alias resolving to `canon`
        // ALWAYS wins over temporary allow grants!
        if let Some(engine) = ace {
            let mut linked_ids: BTreeSet<String> = BTreeSet::new();
            linked_ids.insert(subject.trim().to_ascii_lowercase());
            linked_ids.insert(canon.clone());
            for alias_key in self.identity_aliases.keys() {
                if self.resolve_normalized(alias_key) == canon {
                    linked_ids.insert(alias_key.clone());
                }
            }
            if linked_ids
                .iter()
                .any(|id| is_explicitly_denied_in_ace(engine, id, &norm_obj))
            {
                return false;
            }
            if engine.is_identity_allowed(subject, &norm_obj) {
                return true;
            }
        }

        // 2. Permanent superadmin/owner covers non-denied admin permissions.
        if base_permanent_role >= 4 {
            return true;
        }

        // 3. Evaluate live active temporary individual permission grants at execution time!
        self.grants.values().any(|g| {
            self.resolve_normalized(&g.grantee_canonical_id) == canon
                && g.is_active_at(now_unix_secs)
                && matches!(&g.kind, TempGrantKind::Permission(pat) if ace_object_matches(pat, &norm_obj))
        })
    }

    /// Emits `temp_grant_expired` audit entries for grants whose UTC end time has elapsed.
    pub fn sweep_expired(&mut self, now_unix_secs: u64) -> usize {
        let newly_expired: Vec<(String, String, String)> = self
            .grants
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
                    format!("{}:{}", g.kind.kind_tag(), g.kind.value_str()),
                )
            })
            .collect();
        let count = newly_expired.len();
        for (id, grantee, desc) in newly_expired {
            self.record_audit(
                now_unix_secs,
                "system",
                "temp_grant_expired",
                &grantee,
                &format!("id={id} {desc} automatically expired at {now_unix_secs}"),
            );
        }
        count
    }

    pub fn get_grant(&self, grant_id: &str) -> Option<&TempGrantRecord> {
        self.grants.get(grant_id)
    }

    pub fn list_grants(&self) -> Vec<TempGrantRecord> {
        self.order
            .iter()
            .rev()
            .filter_map(|id| self.grants.get(id).cloned())
            .collect()
    }

    pub fn list_grants_for(&self, subject: &str) -> Vec<TempGrantRecord> {
        let Ok(canon) = self.resolve_canonical_id(subject) else {
            return Vec::new();
        };
        self.order
            .iter()
            .rev()
            .filter_map(|id| self.grants.get(id))
            .filter(|g| self.resolve_normalized(&g.grantee_canonical_id) == canon)
            .cloned()
            .collect()
    }

    pub fn audit_history(&self) -> &VecDeque<TempPermAuditEvent> {
        &self.audit
    }

    fn record_audit(
        &mut self,
        unix_secs: u64,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
    ) {
        while self.audit.len() >= MAX_TEMP_PERM_AUDIT_EVENTS {
            self.audit.pop_front();
        }
        self.audit.push_back(TempPermAuditEvent {
            unix_secs,
            actor: actor.to_owned(),
            action: action.to_owned(),
            target: redact_secrets(target),
            detail: redact_secrets(detail),
        });
    }

    fn prune_history(&mut self, now_unix_secs: u64) {
        while self.grants.len() > MAX_STORED_TEMP_GRANTS {
            if let Some(pos) = self.order.iter().position(|id| {
                self.grants
                    .get(id)
                    .is_some_and(|g| g.is_terminal_at(now_unix_secs))
            }) {
                if let Some(old) = self.order.remove(pos) {
                    self.grants.remove(&old);
                }
            } else {
                break;
            }
        }
    }

    /// Atomically persists all temporary grants and identity aliases to disk.
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|_| io::Error::other("entropy unavailable for atomic save"))?;
        let tmp_path = path.with_file_name(format!(".temp-perms-{}.tmp", hex_encode(&nonce)));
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
            for (alias, canon) in &self.identity_aliases {
                writeln!(file, "ALIAS\t{}\t{}", escape_tsv(alias), escape_tsv(canon))?;
            }
            for id in &self.order {
                let Some(g) = self.grants.get(id) else {
                    continue;
                };
                let shift_col = g
                    .recurring_shift
                    .map_or_else(|| "-".to_owned(), |s| s.format_spec());
                let revoked_flag = if g.revoked_at_unix_secs.is_some() {
                    "revoked"
                } else {
                    "active"
                };
                writeln!(
                    file,
                    "GRANT\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    escape_tsv(&g.id),
                    escape_tsv(&g.grantee_canonical_id),
                    g.kind.kind_tag(),
                    escape_tsv(g.kind.value_str()),
                    g.starts_at_unix_secs,
                    g.ends_at_unix_secs,
                    escape_tsv(&shift_col),
                    escape_tsv(&g.granted_by_canonical_id),
                    escape_tsv(&g.reason),
                    g.granted_at_unix_secs,
                    revoked_flag,
                    g.revoked_at_unix_secs.unwrap_or(0),
                    escape_tsv(g.revoked_by_canonical_id.as_deref().unwrap_or("")),
                    escape_tsv(g.revoke_reason.as_deref().unwrap_or("")),
                )?;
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

    /// Safely loads persisted temporary grants after server restart, refusing symlinks and
    /// strictly rejecting any tampered owner/wildcard/permanent grant rows.
    pub fn load_from_file(path: &Path, now_unix_secs: u64) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or tampered temporary permissions file",
            )
        };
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
                Some("ALIAS") if cols.len() == 3 => {
                    let a = unescape_tsv(cols[1]).ok_or_else(invalid)?;
                    let c = unescape_tsv(cols[2]).ok_or_else(invalid)?;
                    mgr.register_identity_alias(&a, &c).map_err(|_| invalid())?;
                }
                Some("GRANT") if cols.len() == 15 => {
                    let id = unescape_tsv(cols[1]).ok_or_else(invalid)?;
                    if id.is_empty() || mgr.grants.contains_key(&id) {
                        return Err(invalid());
                    }
                    let grantee_raw = unescape_tsv(cols[2]).ok_or_else(invalid)?;
                    let grantee_canon =
                        normalize_canonical_actor(&grantee_raw).map_err(|_| invalid())?;
                    let kind_tag = cols[3];
                    let val_raw = unescape_tsv(cols[4]).ok_or_else(invalid)?;
                    let kind = match kind_tag {
                        "role" => TempGrantKind::Role(
                            TempStaffRole::parse(&val_raw).map_err(|_| invalid())?,
                        ),
                        "perm" => {
                            let norm = normalize_ace_token(&val_raw).map_err(|_| invalid())?;
                            if is_forbidden_owner_permission(&norm) {
                                return Err(invalid());
                            }
                            TempGrantKind::Permission(norm)
                        }
                        _ => return Err(invalid()),
                    };
                    let starts_at = cols[5].parse::<u64>().map_err(|_| invalid())?;
                    let ends_at = cols[6].parse::<u64>().map_err(|_| invalid())?;
                    if ends_at <= starts_at || ends_at - starts_at > MAX_TEMP_GRANT_DURATION_SECS {
                        return Err(invalid());
                    }
                    let shift_raw = unescape_tsv(cols[7]).ok_or_else(invalid)?;
                    let recurring_shift = if shift_raw == "-" || shift_raw.is_empty() {
                        None
                    } else {
                        Some(RecurringShiftUtc::parse_spec(&shift_raw).map_err(|_| invalid())?)
                    };
                    let granted_by_raw = unescape_tsv(cols[8]).ok_or_else(invalid)?;
                    let granted_by_canon =
                        normalize_canonical_actor(&granted_by_raw).map_err(|_| invalid())?;
                    if granted_by_canon == grantee_canon {
                        return Err(invalid());
                    }
                    let reason = unescape_tsv(cols[9]).ok_or_else(invalid)?;
                    let granted_at = cols[10].parse::<u64>().map_err(|_| invalid())?;
                    let (revoked_at_unix_secs, revoked_by_canonical_id, revoke_reason) =
                        match cols[11] {
                            "active" => (None, None, None),
                            "revoked" => {
                                let ts = cols[12].parse::<u64>().map_err(|_| invalid())?;
                                let by = unescape_tsv(cols[13]).ok_or_else(invalid)?;
                                let why = unescape_tsv(cols[14]).ok_or_else(invalid)?;
                                (
                                    Some(ts),
                                    (!by.is_empty()).then_some(by),
                                    (!why.is_empty()).then_some(why),
                                )
                            }
                            _ => return Err(invalid()),
                        };

                    let rec = TempGrantRecord {
                        id: id.clone(),
                        grantee_canonical_id: grantee_canon.clone(),
                        grantee_display_name: grantee_canon,
                        kind,
                        starts_at_unix_secs: starts_at,
                        ends_at_unix_secs: ends_at,
                        recurring_shift,
                        granted_by_canonical_id: granted_by_canon.clone(),
                        granted_by_display_name: granted_by_canon,
                        granted_at_unix_secs: granted_at,
                        reason,
                        revoked_at_unix_secs,
                        revoked_by_canonical_id,
                        revoke_reason,
                        expiry_audited: now_unix_secs >= ends_at,
                    };
                    mgr.grants.insert(id.clone(), rec);
                    mgr.order.push_back(id);
                    if mgr.grants.len() > MAX_STORED_TEMP_GRANTS {
                        return Err(invalid());
                    }
                }
                _ => return Err(invalid()),
            }
        }
        // Re-check alias-resolved self-grant prohibition across all loaded grants & aliases.
        for g in mgr.grants.values() {
            if mgr.resolve_normalized(&g.granted_by_canonical_id)
                == mgr.resolve_normalized(&g.grantee_canonical_id)
            {
                return Err(invalid());
            }
        }
        mgr.sweep_expired(now_unix_secs);
        Ok(mgr)
    }
}

/// Checks whether a normalized ACE permission pattern attempts owner/root-level elevation,
/// including trailing-wildcard prefixes such as `"o*"`, `"su*"`, `"root*"`, or `"*"`.
pub fn is_forbidden_owner_permission(norm_perm: &str) -> bool {
    const OWNER_SENTINELS: &[&str] = &[
        "owner",
        "owner.all",
        "superadmin",
        "superadmin.all",
        "root",
        "root.all",
    ];
    norm_perm.starts_with("owner.")
        || norm_perm.starts_with("superadmin.")
        || norm_perm.starts_with("root.")
        || OWNER_SENTINELS
            .iter()
            .any(|sentinel| ace_object_matches(norm_perm, sentinel))
}

/// Checks whether a normalized permission pattern covers superadmin-only admin surfaces
/// (including trailing-wildcard prefixes such as `"admin.*"`, `"admin.a*"`, `"ace*"`, `"a*"`).
fn is_superadmin_only_permission(norm_perm: &str) -> bool {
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
    norm_perm.starts_with("admin.accounts")
        || norm_perm.starts_with("admin.approval_policy")
        || norm_perm.starts_with("ace.")
        || norm_perm.starts_with("command.console")
        || norm_perm.starts_with("console.")
        || SUPERADMIN_SENTINELS
            .iter()
            .any(|sentinel| ace_object_matches(norm_perm, sentinel))
}

/// Strict pattern subsumption check: returns `true` only if `held_perms` permanently covers
/// every object matched by `requested_perm` (prevents widening `"command.kick"` to `"command.*"`!).
pub fn granter_subsumes_permission(held_perms: &BTreeSet<String>, requested_perm: &str) -> bool {
    for held in held_perms {
        if held == "*" || held == requested_perm {
            return true;
        }
        if let Some(held_prefix) = held.strip_suffix(".*") {
            if let Some(req_prefix) = requested_perm.strip_suffix(".*") {
                if req_prefix == held_prefix
                    || req_prefix
                        .strip_prefix(held_prefix)
                        .is_some_and(|r| r.starts_with('.'))
                {
                    return true;
                }
            } else if let Some(req_prefix) = requested_perm.strip_suffix('*') {
                if req_prefix
                    .strip_prefix(held_prefix)
                    .is_some_and(|r| r.starts_with('.'))
                {
                    return true;
                }
            } else if ace_object_matches(held, requested_perm) {
                return true;
            }
        } else if let Some(held_prefix) = held.strip_suffix('*') {
            if let Some(req_prefix) = requested_perm.strip_suffix('*') {
                if req_prefix.starts_with(held_prefix) {
                    return true;
                }
            } else if requested_perm.starts_with(held_prefix) {
                return true;
            }
        }
    }
    false
}

/// Evaluates whether `AceEngine` has an explicit persistent `deny` rule for `identity` on `norm_obj`,
/// failing closed (`true`) if the principal graph exceeds [`MAX_ACE_BFS_VISITS`].
fn is_explicitly_denied_in_ace(ace: &AceEngine, identity: &str, norm_obj: &str) -> bool {
    let Ok(norm_id) = normalize_ace_token(identity) else {
        return true;
    };
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for g in ace.all_principals_with_origin() {
        adj.entry(g.child).or_default().push(g.parent);
    }

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let seeds = if norm_id.starts_with("identifier.") {
        vec![norm_id]
    } else {
        vec![format!("identifier.{norm_id}"), norm_id]
    };
    for s in seeds {
        if visited.insert(s.clone()) {
            queue.push_back(s);
        }
    }
    if visited.insert("builtin.everyone".to_owned()) {
        queue.push_back("builtin.everyone".to_owned());
    }

    while let Some(cur) = queue.pop_front() {
        if let Some(parents) = adj.get(&cur) {
            for p in parents {
                if visited.contains(p) {
                    continue;
                }
                if visited.len() >= MAX_ACE_BFS_VISITS {
                    // Fail closed if graph was truncated.
                    return true;
                }
                visited.insert(p.clone());
                queue.push_back(p.clone());
            }
        }
    }

    ace.all_rules_with_origin().into_iter().any(|r| {
        !r.allow && visited.contains(&r.principal) && ace_object_matches(&r.object, norm_obj)
    })
}

fn generate_grant_id() -> Result<String, TempPermError> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|_| TempPermError::EntropyUnavailable)?;
    Ok(format!("tmp_{}", hex_encode(&raw)))
}

fn sanitize_note(raw: &str, max_len: usize) -> String {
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

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_weekday_and_minute_math_matches_known_dates() {
        // 1970-01-01 00:00:00 UTC -> Thursday (3), minute 0
        assert_eq!(unix_secs_to_utc_weekday_and_minute(0), (3, 0));
        // 1970-01-05 09:30:00 UTC -> Monday (0), minute 570
        assert_eq!(
            unix_secs_to_utc_weekday_and_minute(4 * 86_400 + 9 * 3600 + 30 * 60),
            (0, 570)
        );
        // 2023-11-14 22:13:20 UTC (1_700_000_000) -> Tuesday (1), 22:13 = 1333
        assert_eq!(
            unix_secs_to_utc_weekday_and_minute(1_700_000_000),
            (1, 1333)
        );
    }

    #[test]
    fn permission_subsumption_prevents_wildcard_widening() {
        let held = BTreeSet::from(["command.kick".to_owned(), "admin.resmon.*".to_owned()]);
        assert!(granter_subsumes_permission(&held, "command.kick"));
        assert!(!granter_subsumes_permission(&held, "command.ban"));
        assert!(!granter_subsumes_permission(&held, "command.*"));
        assert!(!granter_subsumes_permission(&held, "command.k*"));
        assert!(granter_subsumes_permission(&held, "admin.resmon.view"));
        assert!(granter_subsumes_permission(&held, "admin.resmon.*"));
        assert!(!granter_subsumes_permission(&held, "admin.*"));
    }
}

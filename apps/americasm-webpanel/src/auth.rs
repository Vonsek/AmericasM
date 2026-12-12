//! Constant-time BLAKE3 Bearer/session authentication and per-IP token-bucket rate limiting.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

mod accounts;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Role-Based Access Control (RBAC) tier for multi-admin web panel accounts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum AdminRole {
    Viewer = 1,
    Moderator = 2,
    Admin = 3,
    Superadmin = 4,
}

impl AdminRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Moderator => "moderator",
            Self::Admin => "admin",
            Self::Superadmin => "superadmin",
        }
    }

    pub fn parse_role(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "viewer" => Some(Self::Viewer),
            "moderator" | "mod" => Some(Self::Moderator),
            "admin" => Some(Self::Admin),
            "superadmin" | "owner" => Some(Self::Superadmin),
            _ => None,
        }
    }

    /// Returns `true` if `self` meets or exceeds the `required` RBAC tier.
    #[inline]
    pub fn allows(self, required: Self) -> bool {
        self >= required
    }
}

/// Authenticated admin identity attached to a Bearer token or HttpOnly session cookie.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminIdentity {
    pub username: String,
    pub role: AdminRole,
}

/// Public (non-secret) view of a configured admin account.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminAccountInfo {
    pub username: String,
    pub role: AdminRole,
    pub created_unix_secs: u64,
    pub builtin: bool,
}

#[derive(Clone)]
struct AdminAccountRecord {
    username: String,
    role: AdminRole,
    token_hash: [u8; 32],
    created_unix_secs: u64,
}

/// Maximum secret token file size read by `--api-token-file` / `--panel-token-file`.
const MAX_TOKEN_FILE_BYTES: u64 = 4_096;

/// Reads a secret token from `path` using a bounded read (`<= 4 KiB`), trimming trailing newlines.
pub fn read_token_file(path: &Path) -> io::Result<String> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to read token from symlink",
        ));
    }
    let file = File::open(path)?;
    let mut raw = Vec::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "token file exceeds maximum 4096-byte size",
        ));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "token file must be valid UTF-8")
    })?;
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "token file is empty",
        ));
    }
    Ok(trimmed)
}

/// Session cookie name issued by `POST /api/login`.
pub const SESSION_COOKIE_NAME: &str = "cta_session";

/// Session cookie lifetime (12 hours).
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/// Maximum simultaneous active web sessions (oldest evicted when exceeded).
const MAX_ACTIVE_SESSIONS: usize = 64;

/// Maximum tracked IP buckets before bounded oldest-entry eviction kicks in.
pub const MAX_TRACKED_IPS: usize = 2048;

/// Failed-authentication burst allowance per IP (shared across `/api/login` and `/api/*` Bearer/cookie).
pub const AUTH_FAIL_BURST: f64 = 5.0;

/// Failed-authentication refill rate per IP (0.5/sec = 1 retry every 2 seconds).
pub const AUTH_FAIL_REFILL_PER_SEC: f64 = 0.5;

/// Constant-time 32-byte digest equality check (XOR fold, zero early exit).
#[inline]
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Constant-time BLAKE3 verification comparing an expected 32-byte digest with a candidate secret.
///
/// Hashing the candidate first eliminates both content and length timing side-channels.
#[inline]
pub fn verify_token_hash_ct(expected_hash: &[u8; 32], candidate: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let cand_hash = *blake3::hash(candidate.as_bytes()).as_bytes();
    ct_eq_32(expected_hash, &cand_hash)
}

/// Computes the canonical 32-byte BLAKE3 digest of a secret token.
#[inline]
pub fn hash_token(token: &str) -> [u8; 32] {
    *blake3::hash(token.as_bytes()).as_bytes()
}

/// Simple token bucket for per-IP rate limiting.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    capacity: f64,
    refill_per_sec: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            capacity,
            refill_per_sec,
            tokens: capacity,
            last: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last = now;
        }
    }

    pub fn has_tokens(&mut self, cost: f64, now: Instant) -> bool {
        self.refill(now);
        self.tokens >= cost
    }

    pub fn allow(&mut self, cost: f64, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

/// Evicts expired entries first, then evicts at most one *non-throttled* (`tokens >= 1.0`)
/// entry if space is still needed.
///
/// **Fail-closed (`SEC-26`):** NEVER evicts an actively throttled (`tokens < 1.0`) IP bucket!
/// Returns `true` if capacity is available to insert a new IP, or `false` if all `max_entries`
/// slots are actively throttled (callers must fail closed with `429`).
fn evict_for_capacity(
    map: &mut HashMap<IpAddr, TokenBucket>,
    max_entries: usize,
    stale_after: Duration,
    now: Instant,
) -> bool {
    if map.len() < max_entries {
        return true;
    }
    map.retain(|_, b| now.saturating_duration_since(b.last) < stale_after);
    if map.len() < max_entries {
        return true;
    }
    // Refill buckets lazily before checking whether any non-throttled slot can be reclaimed.
    let victim = map
        .iter_mut()
        .filter_map(|(&ip, b)| {
            b.refill(now);
            (b.tokens >= 1.0).then_some((ip, b.last))
        })
        .min_by_key(|&(_, last)| last)
        .map(|(ip, _)| ip);
    if let Some(ip) = victim {
        map.remove(&ip);
        true
    } else {
        false
    }
}

/// Rate-limit key for `ip`: IPv6 clients are bucketed by `/64` (the smallest allocation a single
/// subscriber gets), because an attacker owning one `/64` can otherwise rotate through 2^64
/// source addresses and get a fresh failed-auth budget for each. IPv4-mapped IPv6 maps to IPv4.
fn bucket_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

/// Manages constant-time Bearer token validation, HttpOnly session cookies, and IP rate limits.
pub struct AuthManager {
    token_hash: [u8; 32],
    accounts: Vec<AdminAccountRecord>,
    accounts_path: Option<PathBuf>,
    sessions: Vec<SessionRecord>,
    api_buckets: HashMap<IpAddr, TokenBucket>,
    auth_fail_buckets: HashMap<IpAddr, TokenBucket>,
    max_tracked_ips: usize,
}

struct SessionRecord {
    token_hash: [u8; 32],
    identity: AdminIdentity,
    expires_at: Instant,
}

impl AuthManager {
    pub fn new(panel_token: &str) -> Self {
        Self::with_capacity(panel_token, MAX_TRACKED_IPS)
    }

    pub fn with_capacity(panel_token: &str, max_tracked_ips: usize) -> Self {
        Self {
            token_hash: hash_token(panel_token),
            accounts: Vec::new(),
            accounts_path: None,
            sessions: Vec::new(),
            api_buckets: HashMap::new(),
            auth_fail_buckets: HashMap::new(),
            max_tracked_ips: max_tracked_ips.max(1),
        }
    }

    /// Load a single panel's account store before accepting connections.
    pub fn use_accounts_file(&mut self, path: &Path) -> io::Result<()> {
        self.accounts = accounts::load(path, &self.token_hash)?;
        self.accounts_path = Some(path.to_owned());
        self.sessions.clear();
        Ok(())
    }

    fn commit_accounts(
        &mut self,
        next: Vec<AdminAccountRecord>,
        changed: &str,
    ) -> Result<(), &'static str> {
        if let Some(path) = &self.accounts_path {
            accounts::save(path, &next).map_err(|_| "could not save panel accounts")?;
        }
        self.accounts = next;
        self.sessions.retain(|s| s.identity.username != changed);
        Ok(())
    }

    /// Keep the previous identity and sessions intact if persistence fails.
    pub fn upsert_account(
        &mut self,
        username: &str,
        role: AdminRole,
        token: &str,
    ) -> Result<AdminAccountInfo, &'static str> {
        let norm = username.trim().to_ascii_lowercase();
        if !accounts::valid_name(&norm) {
            return Err("invalid or reserved username");
        }
        let tok = token.trim();
        if !(16..=256).contains(&tok.len()) || !tok.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("account token must be 16..=256 visible ASCII characters");
        }
        let hash = hash_token(tok);
        if ct_eq_32(&self.token_hash, &hash)
            || self
                .accounts
                .iter()
                .any(|a| a.username != norm && ct_eq_32(&a.token_hash, &hash))
        {
            return Err("account token must be unique");
        }
        let mut next = self.accounts.clone();
        let created_unix_secs = if let Some(existing) = next.iter_mut().find(|a| a.username == norm)
        {
            existing.role = role;
            existing.token_hash = hash;
            existing.created_unix_secs
        } else {
            if next.len() >= accounts::MAX_ACCOUNTS {
                return Err("maximum 64 admin accounts reached");
            }
            let created_unix_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            next.push(AdminAccountRecord {
                username: norm.clone(),
                role,
                token_hash: hash,
                created_unix_secs,
            });
            created_unix_secs
        };
        self.commit_accounts(next, &norm)?;
        Ok(AdminAccountInfo {
            username: norm,
            role,
            created_unix_secs,
            builtin: false,
        })
    }

    pub fn delete_account(&mut self, username: &str) -> Result<bool, &'static str> {
        let norm = username.trim().to_ascii_lowercase();
        let mut next = self.accounts.clone();
        next.retain(|a| a.username != norm);
        if next.len() == self.accounts.len() {
            return Ok(false);
        }
        self.commit_accounts(next, &norm)?;
        Ok(true)
    }

    /// Lists all admin accounts (including built-in `owner` superadmin) with zero secrets.
    pub fn list_accounts(&self) -> Vec<AdminAccountInfo> {
        let mut out = Vec::with_capacity(self.accounts.len() + 1);
        out.push(AdminAccountInfo {
            username: "owner".to_owned(),
            role: AdminRole::Superadmin,
            created_unix_secs: 0,
            builtin: true,
        });
        for a in &self.accounts {
            out.push(AdminAccountInfo {
                username: a.username.clone(),
                role: a.role,
                created_unix_secs: a.created_unix_secs,
                builtin: false,
            });
        }
        out
    }

    /// Constant-time authentication against built-in owner token and all RBAC accounts.
    pub fn authenticate_credentials(
        &self,
        username: Option<&str>,
        candidate_token: &str,
    ) -> Option<AdminIdentity> {
        if candidate_token.is_empty() {
            return None;
        }
        let cand_hash = hash_token(candidate_token);
        let req_user = username
            .map(|u| u.trim().to_ascii_lowercase())
            .filter(|u| !u.is_empty());

        let mut matched: Option<AdminIdentity> = None;
        let owner_match = ct_eq_32(&self.token_hash, &cand_hash);
        if owner_match
            && req_user
                .as_deref()
                .is_none_or(|u| u == "owner" || u == "superadmin")
        {
            matched = Some(AdminIdentity {
                username: "owner".to_owned(),
                role: AdminRole::Superadmin,
            });
        }
        for acc in &self.accounts {
            let tok_ok = ct_eq_32(&acc.token_hash, &cand_hash);
            if tok_ok && req_user.as_deref().is_none_or(|u| u == acc.username) {
                matched = Some(AdminIdentity {
                    username: acc.username.clone(),
                    role: acc.role,
                });
            }
        }
        matched
    }

    /// Checks general per-IP request rate limit (burst 60, 20 req/s), failing closed if all
    /// `max_tracked_ips` slots are actively throttled (`SEC-26`).
    pub fn allow_ip(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = bucket_ip(ip);
        if !self.api_buckets.contains_key(&ip)
            && !evict_for_capacity(
                &mut self.api_buckets,
                self.max_tracked_ips,
                Duration::from_secs(60),
                now,
            )
        {
            return false;
        }
        let bucket = self
            .api_buckets
            .entry(ip)
            .or_insert_with(|| TokenBucket::new(60.0, 20.0, now));
        bucket.allow(1.0, now)
    }

    /// Returns `false` if `ip` has already exhausted its failed-authentication budget (`0.5/s`, burst `5`)
    /// or if the auth-throttle table is saturated with actively throttled IPs (`SEC-26`).
    pub fn can_attempt_auth(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = bucket_ip(ip);
        match self.auth_fail_buckets.get_mut(&ip) {
            Some(bucket) => bucket.has_tokens(1.0, now),
            None => evict_for_capacity(
                &mut self.auth_fail_buckets,
                self.max_tracked_ips,
                Duration::from_secs(120),
                now,
            ),
        }
    }

    /// Records a failed authentication attempt (wrong login token, bad Bearer token, or invalid cookie).
    ///
    /// Returns `true` if within the failure burst (`401`), or `false` if throttled (`429`).
    pub fn record_auth_failure(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = bucket_ip(ip);
        if !self.auth_fail_buckets.contains_key(&ip)
            && !evict_for_capacity(
                &mut self.auth_fail_buckets,
                self.max_tracked_ips,
                Duration::from_secs(120),
                now,
            )
        {
            return false;
        }
        let bucket = self
            .auth_fail_buckets
            .entry(ip)
            .or_insert_with(|| TokenBucket::new(AUTH_FAIL_BURST, AUTH_FAIL_REFILL_PER_SEC, now));
        bucket.allow(1.0, now)
    }

    pub fn tracked_auth_bucket_count(&self) -> usize {
        self.auth_fail_buckets.len()
    }

    /// Verifies a candidate panel/API token in constant time.
    pub fn verify_panel_token(&self, candidate: &str) -> bool {
        self.authenticate_credentials(None, candidate).is_some()
    }

    /// Resolves either an `Authorization: Bearer <token>` header or a valid `cta_session` cookie
    /// into an authenticated [`AdminIdentity`] with its RBAC role.
    pub fn authenticate_request(
        &mut self,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        now: Instant,
    ) -> Option<AdminIdentity> {
        // An explicitly supplied credential takes precedence over ambient cookies.
        if let Some(tok) = bearer {
            return self.authenticate_credentials(None, tok);
        }
        if let Some(sess) = session_cookie {
            return self.verify_session_identity(sess, now);
        }
        None
    }

    /// Verifies either an `Authorization: Bearer <token>` header or a valid `cta_session` cookie.
    pub fn is_authorized(
        &mut self,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
        now: Instant,
    ) -> bool {
        self.authenticate_request(bearer, session_cookie, now)
            .is_some()
    }

    /// Issues a new cryptographically random 256-bit hex session token for the built-in `owner` superadmin.
    pub fn create_session(&mut self, now: Instant) -> Option<String> {
        self.create_session_for(
            AdminIdentity {
                username: "owner".to_owned(),
                role: AdminRole::Superadmin,
            },
            now,
        )
    }

    /// Issues a new cryptographically random 256-bit hex session token bound to `identity`.
    pub fn create_session_for(&mut self, identity: AdminIdentity, now: Instant) -> Option<String> {
        self.prune_expired_sessions(now);
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).ok()?;
        let token = hex_encode(&raw);
        let token_hash = hash_token(&token);
        if self.sessions.len() >= MAX_ACTIVE_SESSIONS {
            self.sessions.remove(0);
        }
        self.sessions.push(SessionRecord {
            token_hash,
            identity,
            expires_at: now + SESSION_TTL,
        });
        Some(token)
    }

    /// Constant-time check across all active non-expired sessions, returning the bound identity.
    pub fn verify_session_identity(
        &mut self,
        candidate: &str,
        now: Instant,
    ) -> Option<AdminIdentity> {
        self.prune_expired_sessions(now);
        if candidate.is_empty() {
            return None;
        }
        let cand_hash = hash_token(candidate);
        // Check every active slot without short-circuiting on first match.
        let mut matched: Option<AdminIdentity> = None;
        for rec in &self.sessions {
            if ct_eq_32(&rec.token_hash, &cand_hash) {
                matched = Some(rec.identity.clone());
            }
        }
        matched
    }

    /// Constant-time check across all active non-expired sessions.
    pub fn verify_session(&mut self, candidate: &str, now: Instant) -> bool {
        self.verify_session_identity(candidate, now).is_some()
    }

    /// Revokes a session cookie if present.
    pub fn revoke_session(&mut self, candidate: &str) {
        if candidate.is_empty() {
            return;
        }
        let cand_hash = hash_token(candidate);
        self.sessions
            .retain(|rec| !ct_eq_32(&rec.token_hash, &cand_hash));
    }

    pub fn active_session_count(&mut self, now: Instant) -> usize {
        self.prune_expired_sessions(now);
        self.sessions.len()
    }

    fn prune_expired_sessions(&mut self, now: Instant) {
        self.sessions.retain(|s| now < s.expires_at);
    }
}

/// Extracts `Bearer <token>` from raw HTTP headers (case-insensitive).
pub fn extract_bearer_token(headers: &str) -> Option<&str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("authorization")
        {
            let val = v.trim();
            if val
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
            {
                return Some(val[7..].trim());
            }
        }
    }
    None
}

/// Extracts `cta_session=<val>` from `Cookie:` HTTP headers.
pub fn extract_session_cookie(headers: &str) -> Option<&str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("cookie")
        {
            for part in v.split(';') {
                if let Some((ck, cv)) = part.trim().split_once('=')
                    && ck.trim() == SESSION_COOKIE_NAME
                {
                    let trimmed = cv.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed);
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn constant_time_token_check_rejects_mismatches() {
        let h = hash_token("americasm-admin-secret-42");
        assert!(verify_token_hash_ct(&h, "americasm-admin-secret-42"));
        assert!(!verify_token_hash_ct(&h, "americasm-admin-secret-43"));
        assert!(!verify_token_hash_ct(&h, "short"));
        assert!(!verify_token_hash_ct(&h, ""));
    }

    #[test]
    fn session_lifecycle_and_cookie_extraction() {
        let now = Instant::now();
        let mut auth = AuthManager::new("secret-token");
        let sess = auth.create_session(now).expect("session created");
        assert_eq!(sess.len(), 64);
        assert!(auth.is_authorized(None, Some(&sess), now));
        assert!(!auth.is_authorized(None, Some("wrong"), now));
        assert!(!auth.is_authorized(
            None,
            Some(&sess),
            now + SESSION_TTL + Duration::from_secs(1)
        ));

        let hdrs = format!("GET /api/status HTTP/1.1\r\nCookie: foo=bar; cta_session={sess}\r\n");
        assert_eq!(extract_session_cookie(&hdrs), Some(sess.as_str()));

        auth.revoke_session(&sess);
        assert!(!auth.is_authorized(None, Some(&sess), now));
    }

    #[test]
    fn bucket_eviction_never_flushes_active_throttled_ips() {
        let t0 = Instant::now();
        let mut auth = AuthManager::with_capacity("secret", 4);
        let old_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        let attacker = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 99));

        // Seed an older benign entry at t0.
        assert!(auth.record_auth_failure(old_ip, t0));

        // Attacker exhausts all 5 burst attempts at t0 + 10s.
        let t_attack = t0 + Duration::from_secs(10);
        for _ in 0..5 {
            assert!(auth.record_auth_failure(attacker, t_attack));
        }
        assert!(!auth.can_attempt_auth(attacker, t_attack));

        // Attacker floods fresh distinct IPs to exceed capacity (4): MUST evict only oldest,
        // NEVER flushing the active throttled `attacker` bucket!
        for i in 2..=6u8 {
            let decoy = IpAddr::V4(Ipv4Addr::new(203, 0, 113, i));
            let _ = auth.record_auth_failure(decoy, t_attack + Duration::from_millis(i as u64));
        }
        assert!(auth.tracked_auth_bucket_count() <= 4);
        assert!(
            !auth.can_attempt_auth(attacker, t_attack + Duration::from_millis(10)),
            "flooding decoy IPs must NEVER flush active throttled attacker bucket"
        );
    }

    #[test]
    fn ipv6_addresses_in_one_64_share_the_failed_auth_budget() {
        let t0 = Instant::now();
        let mut auth = AuthManager::new("secret");
        // Rotating the low 64 bits must not hand out a fresh budget per address.
        for i in 0..AUTH_FAIL_BURST as u16 {
            let ip: IpAddr = format!("2001:db8:1:2::{:x}", i + 1).parse().unwrap();
            assert!(auth.record_auth_failure(ip, t0));
        }
        let next: IpAddr = "2001:db8:1:2:dead:beef::9".parse().unwrap();
        assert!(!auth.can_attempt_auth(next, t0));
        assert!(!auth.record_auth_failure(next, t0));
        // A different /64 is independent.
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert!(auth.can_attempt_auth(other, t0));
        // IPv4-mapped addresses share the IPv4 bucket.
        let v4: IpAddr = "198.51.100.7".parse().unwrap();
        let mapped: IpAddr = "::ffff:198.51.100.7".parse().unwrap();
        for _ in 0..AUTH_FAIL_BURST as u16 {
            assert!(auth.record_auth_failure(v4, t0));
        }
        assert!(!auth.can_attempt_auth(mapped, t0));
    }

    #[test]
    fn bearer_extraction_does_not_panic_on_non_ascii_header_value() {
        // 8 bytes, byte 7 is mid-character: used to panic on `val[..7]`.
        let hdrs = "GET /api/status HTTP/1.1\r\nAuthorization: \u{e5}\u{e5}\u{e5}\u{e5}\r\n\r\n";
        assert_eq!(extract_bearer_token(hdrs), None);
        let ok = "GET / HTTP/1.1\r\nAuthorization: bEaReR tok\r\n\r\n";
        assert_eq!(extract_bearer_token(ok), Some("tok"));
    }
}

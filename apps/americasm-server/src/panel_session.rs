//! One-click sign-in for the built-in web panel.
//!
//! On every start the server prints a panel link with a one-time code. Opening it trades the
//! code for a session cookie, so nobody has to copy `admin_token.txt` into a web page.
//!
//! - Codes are 128-bit random, single use and expire after 10 minutes.
//! - Sessions are 256-bit random, sent as an `HttpOnly; SameSite=Strict` cookie and last 12 hours.
//! - Only hashes are stored; lookups compare every stored hash in constant time.
//! - Panel requests must also send `X-AmericasM-Panel: 1`, so another web page can't use the
//!   cookie (a custom header forces a CORS preflight, which this server never approves).
//! - Only enabled when the panel listens on loopback.

use std::time::{Duration, Instant};

/// How long a printed sign-in code works.
pub const CODE_TTL: Duration = Duration::from_secs(10 * 60);
/// How long a panel session lasts.
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// Most sign-in codes kept at once (oldest dropped first).
pub const MAX_CODES: usize = 8;
/// Most sessions kept at once (oldest dropped first).
pub const MAX_SESSIONS: usize = 16;
/// Cookie name used by the panel.
pub const COOKIE_NAME: &str = "am_panel";
/// Header every cookie-authenticated panel request must carry.
pub const PANEL_HEADER: &str = "x-americasm-panel";

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKMNPQRSTVWXYZ0123456789";

#[derive(Debug, Clone)]
struct Entry {
    hash: [u8; 32],
    expires: Instant,
}

/// One-time sign-in codes and the sessions they were traded for.
#[derive(Debug, Default)]
pub struct PanelSessions {
    codes: Vec<Entry>,
    sessions: Vec<Entry>,
}

fn hash(s: &str) -> [u8; 32] {
    *blake3::hash(s.as_bytes()).as_bytes()
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Index of the entry whose hash matches, checking every entry so timing doesn't depend on
/// where (or whether) it matched.
fn find_ct(list: &[Entry], candidate: &[u8; 32]) -> Option<usize> {
    let mut found = None;
    for (i, e) in list.iter().enumerate() {
        if ct_eq(&e.hash, candidate) && found.is_none() {
            found = Some(i);
        }
    }
    found
}

fn random_text(bytes: usize) -> Option<String> {
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw).ok()?;
    // Base32 (no I, L, O, U) of the random bytes, 5 bits per character.
    let mut out = String::with_capacity(bytes * 8 / 5 + 1);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in raw {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((acc << (5 - bits)) & 31) as usize] as char);
    }
    Some(out)
}

/// Normalises a typed or pasted code: drops dashes and spaces, upper-cases.
fn normalize_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

impl PanelSessions {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune(&mut self, now: Instant) {
        self.codes.retain(|e| e.expires > now);
        self.sessions.retain(|e| e.expires > now);
    }

    /// Makes a new one-time sign-in code (128 bits, shown in groups of 4 for reading).
    pub fn issue_code(&mut self, now: Instant) -> Option<String> {
        self.prune(now);
        let code = random_text(16)?;
        if self.codes.len() >= MAX_CODES {
            self.codes.remove(0);
        }
        self.codes.push(Entry {
            hash: hash(&code),
            expires: now + CODE_TTL,
        });
        let grouped: Vec<String> = code
            .as_bytes()
            .chunks(4)
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect();
        Some(grouped.join("-"))
    }

    /// Trades a code for a session token. A code works once.
    pub fn exchange(&mut self, code: &str, now: Instant) -> Option<String> {
        self.prune(now);
        let normalized = normalize_code(code);
        if normalized.is_empty() || normalized.len() > 64 {
            return None;
        }
        let idx = find_ct(&self.codes, &hash(&normalized))?;
        self.codes.remove(idx);
        let token = random_text(32)?;
        if self.sessions.len() >= MAX_SESSIONS {
            self.sessions.remove(0);
        }
        self.sessions.push(Entry {
            hash: hash(&token),
            expires: now + SESSION_TTL,
        });
        Some(token)
    }

    /// True if the session token is known and not expired.
    pub fn session_valid(&mut self, token: &str, now: Instant) -> bool {
        self.prune(now);
        if token.is_empty() || token.len() > 128 {
            return false;
        }
        find_ct(&self.sessions, &hash(token)).is_some()
    }

    /// Ends one session (sign out).
    pub fn revoke(&mut self, token: &str) {
        if let Some(i) = find_ct(&self.sessions, &hash(token)) {
            self.sessions.remove(i);
        }
    }

    /// Number of live codes (tests and diagnostics).
    pub fn code_count(&self) -> usize {
        self.codes.len()
    }
}

/// The panel cookie value from a raw HTTP header block, if any.
pub fn cookie_from_headers(headers: &str) -> Option<&str> {
    for line in headers.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("cookie") {
            continue;
        }
        for part in v.split(';') {
            if let Some((name, value)) = part.trim().split_once('=')
                && name.trim() == COOKIE_NAME
            {
                return Some(value.trim());
            }
        }
    }
    None
}

/// `Set-Cookie` header value for a new session.
pub fn set_cookie_value(token: &str) -> String {
    format!(
        "{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION_TTL.as_secs()
    )
}

/// `Set-Cookie` header value that removes the session cookie.
pub fn clear_cookie_value() -> String {
    format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_128_bits_grouped() {
        let mut s = PanelSessions::new();
        let code = s.issue_code(Instant::now()).unwrap();
        let plain = normalize_code(&code);
        assert_eq!(plain.len(), 26, "16 bytes = 26 base32 chars");
        assert!(code.contains('-'));
        assert!(plain.bytes().all(|b| ALPHABET.contains(&b)));
    }

    #[test]
    fn exchange_works_once() {
        let mut s = PanelSessions::new();
        let now = Instant::now();
        let code = s.issue_code(now).unwrap();
        let tok = s.exchange(&code, now).expect("first use works");
        assert!(s.session_valid(&tok, now));
        assert!(s.exchange(&code, now).is_none(), "replay refused");
    }

    #[test]
    fn code_accepts_lowercase_and_no_dashes() {
        let mut s = PanelSessions::new();
        let now = Instant::now();
        let code = s.issue_code(now).unwrap();
        let typed = code.replace('-', "").to_ascii_lowercase();
        assert!(s.exchange(&typed, now).is_some());
    }

    #[test]
    fn code_expires_after_ten_minutes() {
        let mut s = PanelSessions::new();
        let now = Instant::now();
        let code = s.issue_code(now).unwrap();
        assert!(
            s.exchange(&code, now + CODE_TTL + Duration::from_secs(1))
                .is_none()
        );
    }

    #[test]
    fn wrong_code_refused() {
        let mut s = PanelSessions::new();
        let now = Instant::now();
        let _ = s.issue_code(now).unwrap();
        assert!(s.exchange("AAAA-BBBB-CCCC", now).is_none());
        assert!(s.exchange("", now).is_none());
        assert_eq!(
            s.code_count(),
            1,
            "a wrong guess doesn't burn the real code"
        );
    }

    #[test]
    fn session_expires_and_revokes() {
        let mut s = PanelSessions::new();
        let now = Instant::now();
        let code = s.issue_code(now).unwrap();
        let tok = s.exchange(&code, now).unwrap();
        assert!(!s.session_valid(&tok, now + SESSION_TTL + Duration::from_secs(1)));
        let code = s.issue_code(now).unwrap();
        let tok = s.exchange(&code, now).unwrap();
        s.revoke(&tok);
        assert!(!s.session_valid(&tok, now));
        assert!(!s.session_valid("", now));
    }

    #[test]
    fn caps_drop_oldest() {
        let mut s = PanelSessions::new();
        let now = Instant::now();
        let first = s.issue_code(now).unwrap();
        for _ in 0..MAX_CODES {
            s.issue_code(now).unwrap();
        }
        assert_eq!(s.code_count(), MAX_CODES);
        assert!(s.exchange(&first, now).is_none());
    }

    #[test]
    fn cookie_parsing() {
        let h = "GET / HTTP/1.1\r\nHost: x\r\nCookie: a=1; am_panel=ABC; b=2";
        assert_eq!(cookie_from_headers(h), Some("ABC"));
        assert_eq!(cookie_from_headers("GET / HTTP/1.1\r\nHost: x"), None);
        assert!(set_cookie_value("T").contains("HttpOnly; SameSite=Strict"));
    }
}

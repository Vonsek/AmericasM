//! Persistent `bans.json` ban list supporting Ed25519 `cta:` identities and IP addresses
//! with optional expiration timestamps and zero extra JSON crate dependencies.

use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum number of ban entries retained in memory / loaded from disk (DoS cap).
pub const MAX_BANS: usize = 16_384;

/// Canonicalizes an [`IpAddr`] by unwrapping IPv4-mapped IPv6 (`::ffff:a.b.c.d`) to [`IpAddr::V4`].
#[inline]
pub fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
    }
}

/// A single persistent or temporary ban record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BanEntry {
    pub identity_id: Option<String>,
    pub ip: Option<IpAddr>,
    pub reason: String,
    pub created_unix_secs: u64,
    pub expires_unix_secs: Option<u64>,
}

impl BanEntry {
    pub fn is_expired(&self, now_unix: u64) -> bool {
        self.expires_unix_secs.is_some_and(|exp| now_unix >= exp)
    }

    /// `true` for an explicit address ban: no identity, only an IP.
    pub fn is_address_ban(&self) -> bool {
        self.identity_id.is_none() && self.ip.is_some()
    }

    /// A ban with an identity matches that identity only. The address stored with it records
    /// where the player connected from; it does not ban everyone else behind that address (one
    /// NAT can hide a whole household). Only an explicit address ban ([`Self::is_address_ban`])
    /// matches by address.
    ///
    /// An IPv6 address ban covers the address's whole /64. A host normally owns a full /64 and
    /// can switch to any address in it at will, so an exact /128 match would be dodged by one
    /// address change. The /64 is the IPv6 counterpart of one IPv4 address behind a NAT: it may
    /// hold a whole household, the same trade-off an IPv4 address ban already makes. The stored
    /// entry keeps the exact address, so the ban list still shows what was banned.
    pub fn matches(&self, identity_id: Option<&str>, ip: IpAddr) -> bool {
        match &self.identity_id {
            Some(banned) => identity_id.is_some_and(|c| banned.eq_ignore_ascii_case(c)),
            None => self.ip.is_some_and(|banned_ip| same_ban_net(banned_ip, ip)),
        }
    }
}

/// Whether `ip` falls under an address ban on `banned`: the same IPv4 address, or the same IPv6
/// /64 (see [`BanEntry::matches`]).
pub(crate) fn same_ban_net(banned: IpAddr, ip: IpAddr) -> bool {
    match (canonicalize_ip(banned), canonicalize_ip(ip)) {
        (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a) >> 64) == (u128::from(b) >> 64),
        (a, b) => a == b,
    }
}

/// In-memory & JSON-persisted ban list.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BanList {
    entries: Vec<BanEntry>,
}

impl BanList {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Initializes a ban list from pre-loaded entries (e.g. from SQLite WAL), pruning expired ones
    /// and canonicalizing IPv4-mapped IPv6 addresses.
    pub fn from_entries(mut entries: Vec<BanEntry>) -> Self {
        for e in &mut entries {
            e.ip = e.ip.map(canonicalize_ip);
        }
        if entries.len() > MAX_BANS {
            entries.truncate(MAX_BANS);
        }
        let mut list = Self { entries };
        list.prune_expired(Self::now_unix_secs());
        list
    }

    /// Returns current Unix timestamp in seconds.
    pub fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    /// Strictly loads `bans.json` from `path`.
    ///
    /// Missing files return an empty list; existing corrupt JSON files fail closed (`Err`)
    /// so truncation or syntax corruption can never silently unban everyone!
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(e),
        };
        let mut list = Self::parse_json(&text)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        list.prune_expired(Self::now_unix_secs());
        Ok(list)
    }

    /// Loads `bans.json` from `path`, returning an empty list if absent or unreadable.
    pub fn load_or_empty(path: &Path) -> Self {
        match Self::load(path) {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "failed to load bans.json; starting empty");
                Self::new()
            }
        }
    }

    /// Persists the ban list as pretty-printed JSON to `path`, replacing the old file only once
    /// the new one is complete.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::character_store::atomic_write_file(path, self.to_json_string().as_bytes())
    }

    pub fn entries(&self) -> &[BanEntry] {
        &self.entries
    }

    /// Checks whether `identity_id` is banned, or `ip` is under an explicit address ban
    /// (see [`BanEntry::matches`]).
    pub fn is_banned(
        &self,
        identity_id: Option<&str>,
        ip: IpAddr,
        now_unix: u64,
    ) -> Option<&BanEntry> {
        self.entries
            .iter()
            .find(|e| !e.is_expired(now_unix) && e.matches(identity_id, ip))
    }

    /// Adds or replaces a ban entry (deduplicating by identity or canonical IP and enforcing [`MAX_BANS`]).
    pub fn add_ban(&mut self, mut entry: BanEntry) {
        entry.ip = entry.ip.map(canonicalize_ip);
        self.entries.retain(|existing| {
            let same_id = match (&existing.identity_id, &entry.identity_id) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            };
            let same_ip = existing.identity_id.is_none()
                && entry.identity_id.is_none()
                && existing.ip.is_some()
                && existing.ip.map(canonicalize_ip) == entry.ip;
            !(same_id || same_ip)
        });
        if self.entries.len() >= MAX_BANS {
            self.prune_expired(Self::now_unix_secs());
        }
        if self.entries.len() >= MAX_BANS {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    /// Removes any ban matching `cta_id` (case-insensitive). Returns true if removed.
    pub fn unban_identity(&mut self, cta_id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| {
            !e.identity_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(cta_id))
        });
        self.entries.len() < before
    }

    /// Removes any ban whose address is `ip`, or for IPv6 in the same /64 as `ip` (the reach of
    /// an IPv6 address ban, see [`BanEntry::matches`]). Returns true if removed.
    pub fn unban_ip(&mut self, ip: IpAddr) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|e| !e.ip.is_some_and(|banned| same_ban_net(banned, ip)));
        self.entries.len() < before
    }

    /// Removes all expired temporary bans.
    pub fn prune_expired(&mut self, now_unix: u64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| !e.is_expired(now_unix));
        before - self.entries.len()
    }

    /// Serializes the ban list to standard JSON.
    pub fn to_json_string(&self) -> String {
        let mut out = String::from("[\n");
        for (idx, e) in self.entries.iter().enumerate() {
            out.push_str("  {\n");
            out.push_str("    \"identity_id\": ");
            match &e.identity_id {
                Some(id) => push_json_str(&mut out, id),
                None => out.push_str("null"),
            }
            out.push_str(",\n    \"ip\": ");
            match e.ip {
                Some(ip) => push_json_str(&mut out, &ip.to_string()),
                None => out.push_str("null"),
            }
            out.push_str(",\n    \"reason\": ");
            push_json_str(&mut out, &e.reason);
            out.push_str(&format!(
                ",\n    \"created_unix_secs\": {},\n    \"expires_unix_secs\": ",
                e.created_unix_secs
            ));
            match e.expires_unix_secs {
                Some(ts) => out.push_str(&ts.to_string()),
                None => out.push_str("null"),
            }
            out.push_str("\n  }");
            if idx + 1 < self.entries.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("]\n");
        out
    }

    /// Parses a JSON array of [`BanEntry`] objects.
    pub fn parse_json(text: &str) -> Result<Self, String> {
        let mut p = JsonParser::new(text.trim_start_matches('\u{FEFF}'));
        p.skip_ws();
        p.expect_char('[')?;
        let mut entries = Vec::new();
        p.skip_ws();
        if p.peek() == Some(']') {
            p.advance();
            return Ok(Self { entries });
        }
        loop {
            p.skip_ws();
            if entries.len() >= MAX_BANS {
                return Err(format!("bans.json exceeds maximum {MAX_BANS} entries"));
            }
            let mut obj = parse_ban_object(&mut p)?;
            obj.ip = obj.ip.map(canonicalize_ip);
            entries.push(obj);
            p.skip_ws();
            match p.peek() {
                Some(',') => {
                    p.advance();
                }
                Some(']') => {
                    p.advance();
                    break;
                }
                other => return Err(format!("expected ',' or ']' in bans.json, got {other:?}")),
            }
        }
        Ok(Self { entries })
    }
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn parse_ban_object(p: &mut JsonParser<'_>) -> Result<BanEntry, String> {
    p.expect_char('{')?;
    let mut identity_id: Option<String> = None;
    let mut ip: Option<IpAddr> = None;
    let mut reason = String::new();
    let mut created_unix_secs = 0u64;
    let mut expires_unix_secs: Option<u64> = None;

    p.skip_ws();
    if p.peek() == Some('}') {
        p.advance();
        return Ok(BanEntry {
            identity_id,
            ip,
            reason,
            created_unix_secs,
            expires_unix_secs,
        });
    }

    loop {
        p.skip_ws();
        let key = p.parse_string()?;
        p.skip_ws();
        p.expect_char(':')?;
        p.skip_ws();
        match key.as_str() {
            "identity_id" => identity_id = p.parse_opt_string()?,
            "ip" => {
                ip = match p.parse_opt_string()? {
                    Some(s) => Some(
                        s.parse::<IpAddr>()
                            .map_err(|_| format!("invalid banned IP '{s}'"))?,
                    ),
                    None => None,
                };
            }
            "reason" => reason = p.parse_string()?,
            "created_unix_secs" => created_unix_secs = p.parse_u64()?,
            "expires_unix_secs" => expires_unix_secs = p.parse_opt_u64()?,
            _ => p.skip_value()?,
        }
        p.skip_ws();
        match p.peek() {
            Some(',') => p.advance(),
            Some('}') => {
                p.advance();
                break;
            }
            other => return Err(format!("expected ',' or '}}' in ban object, got {other:?}")),
        }
    }

    Ok(BanEntry {
        identity_id,
        ip,
        reason,
        created_unix_secs,
        expires_unix_secs,
    })
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.bytes.get(self.pos).map(|&b| b as char)
    }

    fn advance(&mut self) {
        if self.pos < self.bytes.len() {
            self.pos += 1;
        }
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() {
                self.advance();
            } else {
                break;
            }
        }
    }

    fn expect_char(&mut self, expected: char) -> Result<(), String> {
        match self.peek() {
            Some(c) if c == expected => {
                self.advance();
                Ok(())
            }
            other => Err(format!("expected '{expected}', got {other:?}")),
        }
    }

    fn consume_literal(&mut self, lit: &str) -> bool {
        if self
            .bytes
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(lit.as_bytes()))
        {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_opt_string(&mut self) -> Result<Option<String>, String> {
        if self.consume_literal("null") {
            Ok(None)
        } else {
            self.parse_string().map(Some)
        }
    }

    fn parse_opt_u64(&mut self) -> Result<Option<u64>, String> {
        if self.consume_literal("null") {
            Ok(None)
        } else {
            self.parse_u64().map(Some)
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_char('"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated escape in JSON string".to_owned());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.bytes.len().saturating_sub(self.pos) < 4 {
                                return Err("truncated \\u escape".to_owned());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| "invalid \\u escape")?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| "invalid hex in \\u escape")?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        other => return Err(format!("unknown JSON escape \\{}", other as char)),
                    }
                }
                _ => {
                    // Preserve multi-byte UTF-8 sequences cleanly.
                    let start = self.pos - 1;
                    while self.pos < self.bytes.len()
                        && self.bytes[self.pos] != b'"'
                        && self.bytes[self.pos] != b'\\'
                    {
                        self.pos += 1;
                    }
                    let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "invalid UTF-8 in JSON string")?;
                    out.push_str(slice);
                }
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.advance();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err("expected integer in JSON".to_owned());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad int")?;
        s.parse::<u64>().map_err(|_| format!("invalid u64 '{s}'"))
    }

    fn skip_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            Some('"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some('n') if self.consume_literal("null") => Ok(()),
            Some('t') if self.consume_literal("true") => Ok(()),
            Some('f') if self.consume_literal("false") => Ok(()),
            Some(c) if c.is_ascii_digit() || c == '-' => {
                self.advance();
                while let Some(d) = self.peek() {
                    if d.is_ascii_alphanumeric() || matches!(d, '.' | '+' | '-') {
                        self.advance();
                    } else {
                        break;
                    }
                }
                Ok(())
            }
            other => Err(format!("unexpected JSON token {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_mapped_ipv6_matches_ipv4_ban_and_corrupt_json_fails_closed() {
        let mut list = BanList::new();
        let v4: IpAddr = "203.0.113.55".parse().unwrap();
        let v6_mapped: IpAddr = "::ffff:203.0.113.55".parse().unwrap();
        list.add_ban(BanEntry {
            identity_id: None,
            ip: Some(v4),
            reason: "griefing".to_owned(),
            created_unix_secs: 100,
            expires_unix_secs: None,
        });
        assert!(list.is_banned(None, v6_mapped, 200).is_some());
        assert!(list.unban_ip(v6_mapped));
        assert!(list.is_banned(None, v4, 200).is_none());

        // Corrupt bans.json MUST fail closed via BanList::load().
        let path =
            std::env::temp_dir().join(format!("cta_corrupt_bans_{}.json", std::process::id()));
        fs::write(&path, "{corrupt json").unwrap();
        assert!(BanList::load(&path).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ipv6_address_ban_covers_its_64_only() {
        let banned: IpAddr = "2001:db8:1:2::abcd".parse().unwrap();
        let same_64: IpAddr = "2001:db8:1:2:ffff:1:2:3".parse().unwrap();
        let other_64: IpAddr = "2001:db8:1:3::abcd".parse().unwrap();
        let mut list = BanList::new();
        list.add_ban(BanEntry {
            identity_id: None,
            ip: Some(banned),
            reason: "griefing".to_owned(),
            created_unix_secs: 100,
            expires_unix_secs: None,
        });
        assert!(list.is_banned(None, banned, 200).is_some());
        assert!(list.is_banned(Some("cta:anyone"), same_64, 200).is_some());
        assert!(list.is_banned(None, other_64, 200).is_none());
        assert_eq!(list.entries()[0].ip, Some(banned));
        // Any address in the /64 lifts it; one outside does not.
        assert!(!list.unban_ip(other_64));
        assert!(list.unban_ip(same_64));
        assert!(list.is_banned(None, banned, 200).is_none());
        // An IPv4 ban never matches an IPv6 peer and the other way round.
        let v4: IpAddr = "203.0.113.55".parse().unwrap();
        assert!(list.is_banned(None, v4, 200).is_none());
    }

    #[test]
    fn player_ban_does_not_exclude_others_behind_the_same_address() {
        let shared: IpAddr = "198.51.100.7".parse().unwrap();
        let elsewhere: IpAddr = "203.0.113.9".parse().unwrap();
        let mut list = BanList::new();
        // How manual and anticheat bans are stored: the identity plus the address it used.
        list.add_ban(BanEntry {
            identity_id: Some("cta:cheater".to_owned()),
            ip: Some(shared),
            reason: "cheating".to_owned(),
            created_unix_secs: 100,
            expires_unix_secs: None,
        });
        assert!(list.is_banned(Some("cta:cheater"), shared, 200).is_some());
        assert!(
            list.is_banned(Some("CTA:Cheater"), elsewhere, 200)
                .is_some()
        );
        assert!(list.is_banned(Some("cta:sibling"), shared, 200).is_none());
        // The pre-handshake address check (no identity yet) lets the household through.
        assert!(list.is_banned(None, shared, 200).is_none());

        // An explicit address ban still covers every identity on that address.
        list.add_ban(BanEntry {
            identity_id: None,
            ip: Some(elsewhere),
            reason: "address ban".to_owned(),
            created_unix_secs: 100,
            expires_unix_secs: None,
        });
        assert!(list.is_banned(Some("cta:anyone"), elsewhere, 200).is_some());
        assert!(list.is_banned(None, elsewhere, 200).is_some());

        // Existing ban files keep loading, with the same meaning.
        let reloaded = BanList::parse_json(&list.to_json_string()).unwrap();
        assert_eq!(reloaded, list);
        assert!(
            reloaded
                .is_banned(Some("cta:sibling"), shared, 200)
                .is_none()
        );
    }
}

//! resource-based server browser types, Ed25519-signed masterlist heartbeats,
//! pure-Rust JSON codec, and LAN UDP discovery helpers.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::crypto::{Lmp2Frame, encode_discover_request, generate_random_8, parse_lmp2_frame};
use crate::identity::{PlayerIdentity, PlayerIdentityId, verify_ed25519_strict};
use crate::types::ServerProfile;

/// Default TCP HTTP port for `americasm-masterlist`.
pub const DEFAULT_MASTERLIST_PORT: u16 = 30130;

/// Default public AmericasM masterlist / server directory base URL for the startup browser.
pub use crate::config::DEFAULT_PUBLIC_MASTERLIST_URL;

/// Maximum accepted clock skew / replay window for signed heartbeats (seconds).
pub const HEARTBEAT_MAX_SKEW_SECS: u64 = 120;

/// Public server listing served by `GET /v1/servers` on `americasm-masterlist`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerListing {
    pub server_id: String,
    pub name: String,
    pub endpoint: String,
    pub profile: ServerProfile,
    pub players: u16,
    pub max_players: u16,
    pub tags: Vec<String>,
    pub last_seen_unix: u64,
}

impl ServerListing {
    /// Returns `true` when this listing advertises whitelist-only access.
    pub fn is_whitelisted(&self) -> bool {
        self.tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case("whitelisted"))
    }
}

/// Ed25519-signed server heartbeat posted to `POST /v1/heartbeat` on `americasm-masterlist`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignedHeartbeat {
    pub server_id: String,
    pub ed25519_pub_hex: String,
    pub name: String,
    pub endpoint: String,
    pub profile: ServerProfile,
    pub players: u16,
    pub max_players: u16,
    pub tags: Vec<String>,
    pub whitelisted: bool,
    pub timestamp_unix: u64,
    pub signature_hex: String,
}

/// LAN UDP server discovered via `LMP2` `Discover` broadcast.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanServerEntry {
    pub addr: SocketAddr,
    pub name: String,
    pub profile: ServerProfile,
    pub players: u16,
    pub max_players: u16,
}

impl SignedHeartbeat {
    /// Builds and signs a public (`whitelisted = false`) heartbeat using the server's Ed25519 identity.
    #[allow(clippy::too_many_arguments)]
    pub fn sign(
        identity: &PlayerIdentity,
        name: impl Into<String>,
        endpoint: impl Into<String>,
        profile: ServerProfile,
        players: u16,
        max_players: u16,
        tags: Vec<String>,
        timestamp_unix: u64,
    ) -> Self {
        Self::sign_with_whitelist(
            identity,
            name,
            endpoint,
            profile,
            players,
            max_players,
            tags,
            false,
            timestamp_unix,
        )
    }

    /// Builds and signs a heartbeat including the cryptographically authenticated `whitelisted` flag.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_with_whitelist(
        identity: &PlayerIdentity,
        name: impl Into<String>,
        endpoint: impl Into<String>,
        profile: ServerProfile,
        players: u16,
        max_players: u16,
        tags: Vec<String>,
        whitelisted: bool,
        timestamp_unix: u64,
    ) -> Self {
        let pubkey = identity.verifying_key_bytes();
        let server_id = identity.id().as_str().to_owned();
        let ed25519_pub_hex = encode_hex(&pubkey);
        let name = name.into();
        let endpoint = endpoint.into();
        let digest = heartbeat_digest(
            &server_id,
            &pubkey,
            &name,
            &endpoint,
            profile,
            players,
            max_players,
            &tags,
            whitelisted,
            timestamp_unix,
        );
        let sig = identity.sign(&digest);
        Self {
            server_id,
            ed25519_pub_hex,
            name,
            endpoint,
            profile,
            players,
            max_players,
            tags,
            whitelisted,
            timestamp_unix,
            signature_hex: encode_hex(&sig),
        }
    }

    /// Strictly verifies the Ed25519 signature, `cta:` ID derivation, and timestamp skew.
    pub fn verify(&self, now_unix: u64) -> Result<(), &'static str> {
        if self.name.is_empty() || self.name.len() > 128 {
            return Err("invalid server name length");
        }
        if self.endpoint.is_empty() || self.endpoint.len() > 128 {
            return Err("invalid server endpoint length");
        }
        if self.tags.len() > 16 || self.tags.iter().any(|t| t.len() > 32) {
            return Err("too many or oversized tags");
        }
        let skew = now_unix.abs_diff(self.timestamp_unix);
        if skew > HEARTBEAT_MAX_SKEW_SECS {
            return Err("heartbeat timestamp outside allowed skew window");
        }
        let pubkey =
            decode_hex_fixed::<32>(&self.ed25519_pub_hex).ok_or("invalid ed25519_pub_hex")?;
        let sig = decode_hex_fixed::<64>(&self.signature_hex).ok_or("invalid signature_hex")?;
        let derived_id = PlayerIdentityId::from_pubkey(&pubkey);
        if !derived_id.as_str().eq_ignore_ascii_case(&self.server_id) {
            return Err("server_id does not match ed25519 public key");
        }
        let digest = heartbeat_digest(
            derived_id.as_str(),
            &pubkey,
            &self.name,
            &self.endpoint,
            self.profile,
            self.players,
            self.max_players,
            &self.tags,
            self.whitelisted,
            self.timestamp_unix,
        );
        if !verify_ed25519_strict(&pubkey, &digest, &sig) {
            return Err("invalid Ed25519 heartbeat signature");
        }
        Ok(())
    }

    /// Converts a verified heartbeat into a public [`ServerListing`].
    pub fn to_listing(&self, last_seen_unix: u64) -> ServerListing {
        let mut tags = self.tags.clone();
        if self.whitelisted
            && !tags.iter().any(|t| t.eq_ignore_ascii_case("whitelisted"))
            && tags.len() < 16
        {
            tags.push("whitelisted".to_owned());
        }
        ServerListing {
            server_id: self.server_id.to_ascii_lowercase(),
            name: self.name.clone(),
            endpoint: self.endpoint.clone(),
            profile: self.profile,
            players: self.players,
            max_players: self.max_players,
            tags,
            last_seen_unix,
        }
    }

    /// Serializes this heartbeat to compact JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(384);
        out.push('{');
        push_kv_str(&mut out, "server_id", &self.server_id, true);
        push_kv_str(&mut out, "ed25519_pub_hex", &self.ed25519_pub_hex, false);
        push_kv_str(&mut out, "name", &self.name, false);
        push_kv_str(&mut out, "endpoint", &self.endpoint, false);
        push_kv_str(&mut out, "profile", self.profile.as_str(), false);
        out.push_str(&format!(
            ",\"players\":{},\"max_players\":{},\"tags\":[",
            self.players, self.max_players
        ));
        for (i, t) in self.tags.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, t);
        }
        out.push_str(&format!(
            "],\"whitelisted\":{},\"timestamp_unix\":{},",
            self.whitelisted, self.timestamp_unix
        ));
        push_kv_str(&mut out, "signature_hex", &self.signature_hex, true);
        out.push('}');
        out
    }

    /// Parses a [`SignedHeartbeat`] from JSON.
    pub fn parse_json(text: &str) -> Result<Self, String> {
        let mut p = JsonReader::new(text);
        p.skip_ws();
        p.expect('{')?;
        let mut server_id = String::new();
        let mut ed25519_pub_hex = String::new();
        let mut name = String::new();
        let mut endpoint = String::new();
        let mut profile = ServerProfile::High;
        let mut players = 0u16;
        let mut max_players = 0u16;
        let mut tags = Vec::new();
        let mut whitelisted = false;
        let mut timestamp_unix = 0u64;
        let mut signature_hex = String::new();

        p.skip_ws();
        if p.peek() != Some('}') {
            loop {
                p.skip_ws();
                let key = p.read_string()?;
                p.skip_ws();
                p.expect(':')?;
                p.skip_ws();
                match key.as_str() {
                    "server_id" => server_id = p.read_string()?,
                    "ed25519_pub_hex" => ed25519_pub_hex = p.read_string()?,
                    "name" => name = p.read_string()?,
                    "endpoint" => endpoint = p.read_string()?,
                    "profile" => {
                        let s = p.read_string()?;
                        profile = s.parse::<ServerProfile>().map_err(|e| e.to_owned())?;
                    }
                    "players" => {
                        players = u16::try_from(p.read_u64()?)
                            .map_err(|_| "players exceeds u16::MAX".to_owned())?;
                    }
                    "max_players" => {
                        max_players = u16::try_from(p.read_u64()?)
                            .map_err(|_| "max_players exceeds u16::MAX".to_owned())?;
                    }
                    "tags" => tags = p.read_string_array()?,
                    "whitelisted" => whitelisted = p.read_bool()?,
                    "timestamp_unix" => timestamp_unix = p.read_u64()?,
                    "signature_hex" => signature_hex = p.read_string()?,
                    _ => p.skip_value()?,
                }
                p.skip_ws();
                match p.peek() {
                    Some(',') => p.advance(),
                    Some('}') => break,
                    other => return Err(format!("expected ',' or '}}', got {other:?}")),
                }
            }
        }
        p.expect('}')?;
        Ok(Self {
            server_id,
            ed25519_pub_hex,
            name,
            endpoint,
            profile,
            players,
            max_players,
            tags,
            whitelisted,
            timestamp_unix,
            signature_hex,
        })
    }
}

/// Serializes a slice of [`ServerListing`]s to JSON (`GET /v1/servers` body).
pub fn encode_server_listings_json(servers: &[ServerListing]) -> String {
    let mut out = String::from("[");
    for (idx, s) in servers.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('{');
        push_kv_str(&mut out, "server_id", &s.server_id, true);
        push_kv_str(&mut out, "name", &s.name, false);
        push_kv_str(&mut out, "endpoint", &s.endpoint, false);
        push_kv_str(&mut out, "profile", s.profile.as_str(), false);
        out.push_str(&format!(
            ",\"players\":{},\"max_players\":{},\"tags\":[",
            s.players, s.max_players
        ));
        for (i, t) in s.tags.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, t);
        }
        out.push_str(&format!(
            "],\"whitelisted\":{},\"last_seen_unix\":{}}}",
            s.is_whitelisted(),
            s.last_seen_unix
        ));
    }
    out.push(']');
    out
}

/// Parses a JSON array of [`ServerListing`]s returned by `GET /v1/servers`.
pub fn parse_server_listings_json(text: &str) -> Result<Vec<ServerListing>, String> {
    let mut p = JsonReader::new(text);
    p.skip_ws();
    p.expect('[')?;
    let mut out = Vec::new();
    p.skip_ws();
    if p.peek() == Some(']') {
        p.advance();
        return Ok(out);
    }
    loop {
        p.skip_ws();
        p.expect('{')?;
        let mut server_id = String::new();
        let mut name = String::new();
        let mut endpoint = String::new();
        let mut profile = ServerProfile::High;
        let mut players = 0u16;
        let mut max_players = 0u16;
        let mut tags = Vec::new();
        let mut whitelisted = false;
        let mut last_seen_unix = 0u64;

        p.skip_ws();
        if p.peek() != Some('}') {
            loop {
                p.skip_ws();
                let key = p.read_string()?;
                p.skip_ws();
                p.expect(':')?;
                p.skip_ws();
                match key.as_str() {
                    "server_id" => server_id = p.read_string()?,
                    "name" => name = p.read_string()?,
                    "endpoint" => endpoint = p.read_string()?,
                    "profile" => {
                        let s = p.read_string()?;
                        profile = s.parse::<ServerProfile>().map_err(|e| e.to_owned())?;
                    }
                    "players" => {
                        players = u16::try_from(p.read_u64()?)
                            .map_err(|_| "players exceeds u16::MAX".to_owned())?;
                    }
                    "max_players" => {
                        max_players = u16::try_from(p.read_u64()?)
                            .map_err(|_| "max_players exceeds u16::MAX".to_owned())?;
                    }
                    "tags" => tags = p.read_string_array()?,
                    "whitelisted" => whitelisted = p.read_bool()?,
                    "last_seen_unix" => last_seen_unix = p.read_u64()?,
                    _ => p.skip_value()?,
                }
                p.skip_ws();
                match p.peek() {
                    Some(',') => p.advance(),
                    Some('}') => break,
                    other => return Err(format!("expected ',' or '}}', got {other:?}")),
                }
            }
        }
        p.expect('}')?;
        if whitelisted
            && !tags.iter().any(|t| t.eq_ignore_ascii_case("whitelisted"))
            && tags.len() < 16
        {
            tags.push("whitelisted".to_owned());
        }
        if out.len() >= 4096 {
            return Err("too many server listings".to_owned());
        }
        out.push(ServerListing {
            server_id,
            name,
            endpoint,
            profile,
            players,
            max_players,
            tags,
            last_seen_unix,
        });
        p.skip_ws();
        match p.peek() {
            Some(',') => p.advance(),
            Some(']') => {
                p.advance();
                break;
            }
            other => return Err(format!("expected ',' or ']', got {other:?}")),
        }
    }
    Ok(out)
}

/// Broadcasts an `LMP2` LAN discovery probe to `target` (e.g. `255.255.255.255:30120` or
/// `127.0.0.1:<port>`) and collects all responding servers within `timeout`.
pub fn discover_lan_servers(
    target: SocketAddr,
    timeout: Duration,
) -> io::Result<Vec<LanServerEntry>> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_broadcast(true)?;
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;

    let nonce =
        generate_random_8().map_err(|e| io::Error::other(format!("OS CSPRNG failure: {e}")))?;
    let probe = encode_discover_request(nonce);
    sock.send_to(&probe, target)?;

    let mut found = Vec::new();
    let mut buf = [0u8; 512];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((len, src)) => {
                if let Ok(Lmp2Frame::DiscoverResponse {
                    nonce: resp_nonce,
                    profile,
                    players,
                    max_players,
                    name,
                }) = parse_lmp2_frame(&buf[..len])
                    && resp_nonce == nonce
                    && !found.iter().any(|e: &LanServerEntry| e.addr == src)
                {
                    found.push(LanServerEntry {
                        addr: src,
                        name,
                        profile,
                        players,
                        max_players,
                    });
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
fn heartbeat_digest(
    server_id: &str,
    pubkey: &[u8; 32],
    name: &str,
    endpoint: &str,
    profile: ServerProfile,
    players: u16,
    max_players: u16,
    tags: &[String],
    whitelisted: bool,
    timestamp_unix: u64,
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"LMP2-masterlist-heartbeat-v1");
    h.update(server_id.as_bytes());
    h.update(pubkey);
    h.update(&(name.len() as u16).to_le_bytes());
    h.update(name.as_bytes());
    h.update(&(endpoint.len() as u16).to_le_bytes());
    h.update(endpoint.as_bytes());
    h.update(&[profile.as_u8()]);
    h.update(&players.to_le_bytes());
    h.update(&max_players.to_le_bytes());
    h.update(&(tags.len() as u16).to_le_bytes());
    for tag in tags {
        h.update(&(tag.len() as u16).to_le_bytes());
        h.update(tag.as_bytes());
    }
    h.update(&[u8::from(whitelisted)]);
    h.update(&timestamp_unix.to_le_bytes());
    *h.finalize().as_bytes()
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn push_kv_str(out: &mut String, key: &str, val: &str, first: bool) {
    if !first {
        out.push(',');
    }
    push_json_str(out, key);
    out.push(':');
    push_json_str(out, val);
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

struct JsonReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonReader<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.trim_start_matches('\u{FEFF}').as_bytes(),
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

    fn expect(&mut self, expected: char) -> Result<(), String> {
        match self.peek() {
            Some(c) if c == expected => {
                self.advance();
                Ok(())
            }
            other => Err(format!("expected '{expected}', got {other:?}")),
        }
    }

    fn read_bool(&mut self) -> Result<bool, String> {
        self.skip_ws();
        let rest = &self.bytes[self.pos..];
        if rest.starts_with(b"true") {
            self.pos += 4;
            Ok(true)
        } else if rest.starts_with(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err("expected JSON boolean".to_owned())
        }
    }

    fn read_string(&mut self) -> Result<String, String> {
        const MAX_JSON_STRING_BYTES: usize = 4096;
        self.expect('"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated escape".to_owned());
                    }
                    if out.len().saturating_add(1) > MAX_JSON_STRING_BYTES {
                        return Err("JSON string exceeds length limit".to_owned());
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
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'u' => {
                            let hi = self.read_hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err("unpaired surrogate escape".to_owned());
                                }
                                self.pos += 2;
                                let lo = self.read_hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err("invalid surrogate pair".to_owned());
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            let c = char::from_u32(cp)
                                .ok_or_else(|| "invalid unicode escape".to_owned())?;
                            if out.len() + c.len_utf8() > MAX_JSON_STRING_BYTES {
                                return Err("JSON string exceeds length limit".to_owned());
                            }
                            out.push(c);
                        }
                        _ => return Err("unsupported escape".to_owned()),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    let max_chunk_end = start
                        .saturating_add(MAX_JSON_STRING_BYTES.saturating_sub(out.len()) + 1)
                        .min(self.bytes.len());
                    while self.pos < max_chunk_end
                        && self.bytes[self.pos] != b'"'
                        && self.bytes[self.pos] != b'\\'
                    {
                        self.pos += 1;
                    }
                    let chunk_len = self.pos - start;
                    if out.len().saturating_add(chunk_len) > MAX_JSON_STRING_BYTES {
                        return Err("JSON string exceeds length limit".to_owned());
                    }
                    let s = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "invalid UTF-8")?;
                    out.push_str(s);
                }
            }
        }
        Err("unterminated string".to_owned())
    }

    fn read_hex4(&mut self) -> Result<u32, String> {
        let h = self
            .bytes
            .get(self.pos..self.pos + 4)
            .filter(|b| b.iter().all(u8::is_ascii_hexdigit))
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .ok_or_else(|| "invalid \\u escape".to_owned())?;
        self.pos += 4;
        Ok(h)
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.advance();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err("expected integer".to_owned());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad int")?;
        s.parse::<u64>().map_err(|_| format!("invalid u64 '{s}'"))
    }

    fn read_string_array(&mut self) -> Result<Vec<String>, String> {
        self.expect('[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.advance();
            return Ok(items);
        }
        loop {
            if items.len() >= 128 {
                return Err("JSON string array exceeds limit".to_owned());
            }
            self.skip_ws();
            items.push(self.read_string()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.advance(),
                Some(']') => {
                    self.advance();
                    break;
                }
                other => return Err(format!("expected ',' or ']', got {other:?}")),
            }
        }
        Ok(items)
    }

    fn skip_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            Some('"') => {
                let _ = self.read_string()?;
                Ok(())
            }
            Some('[' | '{') => {
                // Iterative (no recursion) so deeply nested input cannot overflow the stack.
                let mut depth = 0usize;
                loop {
                    match self.peek() {
                        None => return Err("unterminated JSON value".to_owned()),
                        Some('"') => {
                            self.read_string()?;
                            continue;
                        }
                        Some('[' | '{') => depth += 1,
                        Some(']' | '}') => depth -= 1,
                        _ => {}
                    }
                    self.advance();
                    if depth == 0 {
                        return Ok(());
                    }
                }
            }
            Some(c) if c.is_ascii_alphanumeric() || c == '-' => {
                while let Some(ch) = self.peek() {
                    if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '+' | '-') {
                        self.advance();
                    } else {
                        break;
                    }
                }
                Ok(())
            }
            other => Err(format!("unexpected JSON value {other:?}")),
        }
    }
}

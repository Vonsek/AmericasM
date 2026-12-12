//! Masterlist v2 signed server heartbeats (Ed25519) and federated player identities.
//!
//! 100% safe, clean-room Rust (`#![deny(unsafe_code)]` at crate root):
//! - Canonical length-prefixed Ed25519 signing/verification over [`ServerHeartbeatPayload`]
//! - Replay window (`|now - timestamp_s| <= 120`), player cap (`players <= max_players <= 1024`),
//!   monotonic sequence/timestamp & anti-spoof player-count spike guard
//! - Safe ASCII/UTF-8 sanitization for tags (max 8 tags, max 24 chars each, zero control/CRLF chars),
//!   region, and language fields
//! - Strict [`FederatedIdentity`] parser & formatter (`discord:<digits>`, `steam:<hex>`,
//!   `github:<digits>`, `sso:<provider>:<id>`) rejecting injection, whitespace, and oversized tokens.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use thiserror::Error;

/// Domain-separation prefix for Masterlist v2 Ed25519 heartbeat signatures.
pub const HEARTBEAT_SIGNING_DOMAIN: &[u8] = b"AMERICASM-MASTERLIST-V2-HB\0";

/// Maximum allowed clock skew / replay window in seconds (`|now - timestamp_s| <= 120`).
pub const HEARTBEAT_REPLAY_WINDOW_SECS: u64 = 120;

/// Maximum players/slots allowed in a Masterlist v2 server heartbeat.
pub const MAX_HEARTBEAT_PLAYERS: u16 = 1024;

/// Maximum number of tags permitted per server heartbeat.
pub const MAX_HEARTBEAT_TAGS: usize = 8;

/// Maximum length in Unicode scalar values (and bytes for ASCII) of a single server tag.
pub const MAX_HEARTBEAT_TAG_LEN: usize = 24;

/// Maximum length in characters of a server name.
pub const MAX_SERVER_NAME_LEN: usize = 96;

/// Maximum length in characters of a server endpoint string (`host:port`).
pub const MAX_ENDPOINT_LEN: usize = 128;

/// Maximum length in characters of a region or language code.
pub const MAX_REGION_LANG_LEN: usize = 16;

/// Default maximum allowed player-count jump between consecutive heartbeats from the same server.
pub const DEFAULT_MAX_PLAYER_SPIKE_DELTA: u16 = 64;

/// Maximum total byte length of a serialized [`FederatedIdentity`] token.
pub const MAX_FEDERATED_ID_LEN: usize = 128;

/// Maximum byte length of a custom SSO provider identifier.
pub const MAX_SSO_PROVIDER_LEN: usize = 32;

/// Maximum byte length of a custom SSO subject identifier.
pub const MAX_SSO_SUBJECT_LEN: usize = 64;

/// Errors returned by Masterlist v2 heartbeat verification and federated identity parsing.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum MasterlistV2Error {
    #[error("invalid Ed25519 verifying key bytes")]
    InvalidPublicKey,
    #[error("invalid Ed25519 heartbeat signature")]
    InvalidSignature,
    #[error(
        "heartbeat timestamp {timestamp_s} outside replay window (now={now_s}, max_skew={max_skew_s}s)"
    )]
    ReplayWindowExceeded {
        timestamp_s: u64,
        now_s: u64,
        max_skew_s: u64,
    },
    #[error("invalid player count {players}/{max_players} (limit {limit})")]
    InvalidPlayerCount {
        players: u16,
        max_players: u16,
        limit: u16,
    },
    #[error("non-monotonic heartbeat timestamp (previous={previous_s}, got={got_s})")]
    NonMonotonicTimestamp { previous_s: u64, got_s: u64 },
    #[error("non-monotonic heartbeat sequence (previous={previous}, got={got})")]
    NonMonotonicSequence { previous: u64, got: u64 },
    #[error(
        "anti-spoof player spike rejected (previous={previous}, current={current}, max_delta={max_delta})"
    )]
    PlayerCountSpike {
        previous: u16,
        current: u16,
        max_delta: u16,
    },
    #[error("too many tags ({count} > {max})")]
    TooManyTags { count: usize, max: usize },
    #[error("invalid tag '{tag}': {reason}")]
    InvalidTag { tag: String, reason: &'static str },
    #[error("invalid field '{field}': {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    #[error("invalid federated identity '{raw}': {reason}")]
    InvalidFederatedIdentity { raw: String, reason: &'static str },
}

/// Unsigned server heartbeat payload signed by the game server's Ed25519 identity key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerHeartbeatPayload {
    pub name: String,
    pub endpoint: String,
    pub players: u16,
    pub max_players: u16,
    pub tags: Vec<String>,
    pub region: String,
    pub language: String,
    pub timestamp_s: u64,
    pub seq: u64,
}

impl ServerHeartbeatPayload {
    /// Produces a deterministic, domain-separated, length-prefixed byte representation
    /// covering every field of the heartbeat payload.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(HEARTBEAT_SIGNING_DOMAIN);
        push_len_prefixed(&mut buf, self.name.as_bytes());
        push_len_prefixed(&mut buf, self.endpoint.as_bytes());
        buf.extend_from_slice(&self.players.to_le_bytes());
        buf.extend_from_slice(&self.max_players.to_le_bytes());
        buf.extend_from_slice(&(self.tags.len() as u32).to_le_bytes());
        for tag in &self.tags {
            push_len_prefixed(&mut buf, tag.as_bytes());
        }
        push_len_prefixed(&mut buf, self.region.as_bytes());
        push_len_prefixed(&mut buf, self.language.as_bytes());
        buf.extend_from_slice(&self.timestamp_s.to_le_bytes());
        buf.extend_from_slice(&self.seq.to_le_bytes());
        buf
    }

    /// Validates all fields: player limits, safe UTF-8/ASCII text, tags, region, and language.
    pub fn validate(&self) -> Result<(), MasterlistV2Error> {
        if self.max_players == 0
            || self.max_players > MAX_HEARTBEAT_PLAYERS
            || self.players > self.max_players
        {
            return Err(MasterlistV2Error::InvalidPlayerCount {
                players: self.players,
                max_players: self.max_players,
                limit: MAX_HEARTBEAT_PLAYERS,
            });
        }

        validate_display_text("name", &self.name, MAX_SERVER_NAME_LEN)?;
        validate_endpoint_text(&self.endpoint)?;
        validate_code_field("region", &self.region)?;
        validate_code_field("language", &self.language)?;
        validate_tags(&self.tags)?;
        Ok(())
    }
}

/// An Ed25519-signed Masterlist v2 server heartbeat.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignedServerHeartbeat {
    pub payload: ServerHeartbeatPayload,
    pub public_key: [u8; 32],
    pub signature: [u8; 64],
}

impl SignedServerHeartbeat {
    /// Validates `payload` and signs its canonical representation with `signing_key`.
    pub fn sign(
        payload: ServerHeartbeatPayload,
        signing_key: &SigningKey,
    ) -> Result<Self, MasterlistV2Error> {
        payload.validate()?;
        Ok(Self::sign_unchecked(payload, signing_key))
    }

    /// Signs `payload` without running field validation (useful for negative/fuzz testing).
    pub fn sign_unchecked(payload: ServerHeartbeatPayload, signing_key: &SigningKey) -> Self {
        let canonical = payload.canonical_bytes();
        let sig = signing_key.sign(&canonical);
        Self {
            payload,
            public_key: signing_key.verifying_key().to_bytes(),
            signature: sig.to_bytes(),
        }
    }

    /// Verifies the Ed25519 signature, default 120s replay window, player bounds, and sanitized
    /// metadata fields.
    pub fn verify(&self, now_s: u64) -> Result<(), MasterlistV2Error> {
        self.verify_with_window(now_s, HEARTBEAT_REPLAY_WINDOW_SECS)
    }

    /// Verifies the heartbeat using a custom replay window in seconds.
    pub fn verify_with_window(&self, now_s: u64, max_skew_s: u64) -> Result<(), MasterlistV2Error> {
        let vk = VerifyingKey::from_bytes(&self.public_key)
            .map_err(|_| MasterlistV2Error::InvalidPublicKey)?;
        let sig = Signature::from_bytes(&self.signature);
        let canonical = self.payload.canonical_bytes();
        vk.verify_strict(&canonical, &sig)
            .map_err(|_| MasterlistV2Error::InvalidSignature)?;

        if now_s.abs_diff(self.payload.timestamp_s) > max_skew_s {
            return Err(MasterlistV2Error::ReplayWindowExceeded {
                timestamp_s: self.payload.timestamp_s,
                now_s,
                max_skew_s,
            });
        }

        self.payload.validate()
    }
}

/// Domain-separation prefix for a Masterlist v2 endpoint-ownership proof (mlv2-02).
pub const ENDPOINT_PROOF_DOMAIN: &[u8] = b"AMERICASM-MASTERLIST-V2-EP\0";

/// Bytes a server signs to prove that the key in its heartbeats is the key answering at
/// `endpoint`. The masterlist sends a fresh random `nonce` to `endpoint` and expects this
/// signature back; a heartbeat key that cannot answer there is not listed for that endpoint.
pub fn endpoint_proof_bytes(
    public_key: &[u8; 32],
    endpoint: &str,
    name: &str,
    nonce: &[u8; 32],
) -> Vec<u8> {
    let mut buf =
        Vec::with_capacity(ENDPOINT_PROOF_DOMAIN.len() + 64 + 8 + endpoint.len() + name.len());
    buf.extend_from_slice(ENDPOINT_PROOF_DOMAIN);
    buf.extend_from_slice(public_key);
    buf.extend_from_slice(nonce);
    push_len_prefixed(&mut buf, endpoint.as_bytes());
    push_len_prefixed(&mut buf, name.as_bytes());
    buf
}

/// Server side: answers an endpoint-ownership challenge with the heartbeat signing key.
pub fn sign_endpoint_proof(
    signing_key: &SigningKey,
    endpoint: &str,
    name: &str,
    nonce: &[u8; 32],
) -> [u8; 64] {
    let public_key = signing_key.verifying_key().to_bytes();
    signing_key
        .sign(&endpoint_proof_bytes(&public_key, endpoint, name, nonce))
        .to_bytes()
}

/// Masterlist side: verifies that the key of `hb` answered challenge `nonce` for the endpoint
/// and name carried in `hb`.
pub fn verify_endpoint_proof(
    hb: &SignedServerHeartbeat,
    nonce: &[u8; 32],
    signature: &[u8; 64],
) -> Result<(), MasterlistV2Error> {
    let vk = VerifyingKey::from_bytes(&hb.public_key)
        .map_err(|_| MasterlistV2Error::InvalidPublicKey)?;
    let msg = endpoint_proof_bytes(
        &hb.public_key,
        &hb.payload.endpoint,
        &hb.payload.name,
        nonce,
    );
    vk.verify_strict(&msg, &Signature::from_bytes(signature))
        .map_err(|_| MasterlistV2Error::InvalidSignature)
}

/// Per-server last-seen state maintained by [`HeartbeatAntiSpoofGuard`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ServerHeartbeatState {
    pub last_timestamp_s: u64,
    pub last_seq: u64,
    pub last_players: u16,
}

/// Maximum number of distinct server keys tracked in [`HeartbeatAntiSpoofGuard::seen`].
pub const MAX_SEEN_SERVERS: usize = 4096;

/// Stateful Masterlist v2 verifier enforcing monotonic timestamps/sequences and anti-spoof
/// player-count spike protection per server public key.
#[derive(Clone, Debug)]
pub struct HeartbeatAntiSpoofGuard {
    replay_window_s: u64,
    max_player_spike_delta: u16,
    seen: HashMap<[u8; 32], ServerHeartbeatState>,
}

impl Default for HeartbeatAntiSpoofGuard {
    fn default() -> Self {
        Self::new(HEARTBEAT_REPLAY_WINDOW_SECS, DEFAULT_MAX_PLAYER_SPIKE_DELTA)
    }
}

impl HeartbeatAntiSpoofGuard {
    /// Creates a new guard with the given replay window and max allowed player-count jump per beat.
    pub fn new(replay_window_s: u64, max_player_spike_delta: u16) -> Self {
        Self {
            replay_window_s,
            max_player_spike_delta,
            seen: HashMap::new(),
        }
    }

    /// Verifies `hb` cryptographically, checks replay window + field rules + monotonic progression
    /// + anti-spoof spike threshold, and records the new state on success.
    pub fn verify_and_record(
        &mut self,
        hb: &SignedServerHeartbeat,
        now_s: u64,
    ) -> Result<(), MasterlistV2Error> {
        hb.verify_with_window(now_s, self.replay_window_s)?;

        // Expire replay state older than the replay window on every call: a heartbeat that old is
        // already rejected by the window check, so keeping it only locks out a restarted server
        // (seq reset to 0) and wastes slots.
        let window = self.replay_window_s;
        self.seen
            .retain(|_, st| now_s.saturating_sub(st.last_timestamp_s) <= window);

        if let Some(prev) = self.seen.get(&hb.public_key) {
            if hb.payload.timestamp_s < prev.last_timestamp_s {
                return Err(MasterlistV2Error::NonMonotonicTimestamp {
                    previous_s: prev.last_timestamp_s,
                    got_s: hb.payload.timestamp_s,
                });
            }
            if hb.payload.seq <= prev.last_seq {
                return Err(MasterlistV2Error::NonMonotonicSequence {
                    previous: prev.last_seq,
                    got: hb.payload.seq,
                });
            }
            if hb.payload.players.abs_diff(prev.last_players) > self.max_player_spike_delta {
                return Err(MasterlistV2Error::PlayerCountSpike {
                    previous: prev.last_players,
                    current: hb.payload.players,
                    max_delta: self.max_player_spike_delta,
                });
            }
        } else {
            // First-beat spike guard: a brand-new server key cannot jump from 0 straight to
            // an implausible player count (allows normal restart re-announcement up to 256,
            // blocks 1024-player first-beat spoofing).
            let max_first_beat = self.max_player_spike_delta.max(256);
            if hb.payload.players > max_first_beat {
                return Err(MasterlistV2Error::PlayerCountSpike {
                    previous: 0,
                    current: hb.payload.players,
                    max_delta: max_first_beat,
                });
            }
            // Bounded memory: when full, reject the NEW key instead of evicting an established
            // server's replay state (a fresh-key flood must not reopen replays).
            if self.seen.len() >= MAX_SEEN_SERVERS {
                return Err(MasterlistV2Error::InvalidField {
                    field: "public_key",
                    reason: "replay-state table full; new server keys rejected until entries expire",
                });
            }
        }

        self.seen.insert(
            hb.public_key,
            ServerHeartbeatState {
                last_timestamp_s: hb.payload.timestamp_s,
                last_seq: hb.payload.seq,
                last_players: hb.payload.players,
            },
        );
        Ok(())
    }

    /// Returns the last accepted heartbeat state for `public_key`, if any.
    pub fn last_state(&self, public_key: &[u8; 32]) -> Option<ServerHeartbeatState> {
        self.seen.get(public_key).copied()
    }
}

/// Sanitizes a single tag candidate: trims outer spaces, rejects control/CRLF characters,
/// empty strings, and tags longer than [`MAX_HEARTBEAT_TAG_LEN`].
pub fn sanitize_tag(raw: &str) -> Result<String, MasterlistV2Error> {
    if contains_control_or_crlf(raw) {
        return Err(MasterlistV2Error::InvalidTag {
            tag: raw.to_owned(),
            reason: "contains control or CRLF characters",
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MasterlistV2Error::InvalidTag {
            tag: raw.to_owned(),
            reason: "tag cannot be empty",
        });
    }
    if trimmed.chars().count() > MAX_HEARTBEAT_TAG_LEN {
        return Err(MasterlistV2Error::InvalidTag {
            tag: trimmed.to_owned(),
            reason: "exceeds 24-character tag limit",
        });
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '\'' | '\\' | ';' | ','))
    {
        return Err(MasterlistV2Error::InvalidTag {
            tag: trimmed.to_owned(),
            reason: "contains forbidden delimiter or markup character",
        });
    }
    Ok(trimmed.to_owned())
}

/// Validates and sanitizes a slice of tags (max 8 tags, max 24 chars each, zero control/CRLF chars).
pub fn sanitize_tags<S: AsRef<str>>(raw_tags: &[S]) -> Result<Vec<String>, MasterlistV2Error> {
    if raw_tags.len() > MAX_HEARTBEAT_TAGS {
        return Err(MasterlistV2Error::TooManyTags {
            count: raw_tags.len(),
            max: MAX_HEARTBEAT_TAGS,
        });
    }
    let mut out = Vec::with_capacity(raw_tags.len());
    for t in raw_tags {
        out.push(sanitize_tag(t.as_ref())?);
    }
    Ok(out)
}

fn validate_tags(tags: &[String]) -> Result<(), MasterlistV2Error> {
    if tags.len() > MAX_HEARTBEAT_TAGS {
        return Err(MasterlistV2Error::TooManyTags {
            count: tags.len(),
            max: MAX_HEARTBEAT_TAGS,
        });
    }
    for tag in tags {
        let clean = sanitize_tag(tag)?;
        if clean != *tag {
            return Err(MasterlistV2Error::InvalidTag {
                tag: tag.clone(),
                reason: "tag must not have leading or trailing whitespace",
            });
        }
    }
    Ok(())
}

fn validate_display_text(
    field: &'static str,
    val: &str,
    max_chars: usize,
) -> Result<(), MasterlistV2Error> {
    if val.trim().is_empty() {
        return Err(MasterlistV2Error::InvalidField {
            field,
            reason: "must not be empty",
        });
    }
    if contains_control_or_crlf(val) {
        return Err(MasterlistV2Error::InvalidField {
            field,
            reason: "contains control or CRLF characters",
        });
    }
    if val.chars().count() > max_chars {
        return Err(MasterlistV2Error::InvalidField {
            field,
            reason: "exceeds maximum allowed length",
        });
    }
    Ok(())
}

fn validate_endpoint_text(val: &str) -> Result<(), MasterlistV2Error> {
    if val.is_empty() || val.len() > MAX_ENDPOINT_LEN {
        return Err(MasterlistV2Error::InvalidField {
            field: "endpoint",
            reason: "must be 1..=128 ASCII characters",
        });
    }
    if val
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
    {
        return Err(MasterlistV2Error::InvalidField {
            field: "endpoint",
            reason: "contains whitespace, control, or unsafe URL characters",
        });
    }
    if !val.contains(':') {
        return Err(MasterlistV2Error::InvalidField {
            field: "endpoint",
            reason: "must include host:port",
        });
    }
    Ok(())
}

fn validate_code_field(field: &'static str, val: &str) -> Result<(), MasterlistV2Error> {
    if val.is_empty() || val.len() > MAX_REGION_LANG_LEN {
        return Err(MasterlistV2Error::InvalidField {
            field,
            reason: "must be 1..=16 ASCII characters",
        });
    }
    if !val
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(MasterlistV2Error::InvalidField {
            field,
            reason: "must contain only ASCII alphanumeric, '-' or '_'",
        });
    }
    Ok(())
}

fn contains_control_or_crlf(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || c == '\r' || c == '\n')
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
}

/// Verified federated player identity linked alongside an Ed25519 `cta:` identity.
///
/// Canonical wire/config formats:
/// - `discord:<digits>`
/// - `steam:<hex>` (normalized lowercase)
/// - `github:<digits>`
/// - `sso:<provider>:<id>`
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum FederatedIdentity {
    Discord(String),
    Steam(String),
    GitHub(String),
    CustomSso { provider: String, subject: String },
}

impl FederatedIdentity {
    /// Strictly parses a federated identity token, rejecting whitespace, control/CRLF characters,
    /// oversized inputs, and injection payloads.
    pub fn parse(raw: &str) -> Result<Self, MasterlistV2Error> {
        if raw.is_empty() {
            return Err(MasterlistV2Error::InvalidFederatedIdentity {
                raw: raw.to_owned(),
                reason: "identity cannot be empty",
            });
        }
        if raw.len() > MAX_FEDERATED_ID_LEN {
            return Err(MasterlistV2Error::InvalidFederatedIdentity {
                raw: raw.chars().take(32).collect(),
                reason: "identity exceeds 128-byte limit",
            });
        }
        if raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || !c.is_ascii())
        {
            return Err(MasterlistV2Error::InvalidFederatedIdentity {
                raw: raw.to_owned(),
                reason: "identity must be printable ASCII without whitespace or control chars",
            });
        }

        if let Some(id) = raw.strip_prefix("discord:") {
            validate_digits(raw, id, 1, 22)?;
            return Ok(Self::Discord(id.to_owned()));
        }
        if let Some(hex) = raw.strip_prefix("steam:") {
            if hex.is_empty() || hex.len() > 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(MasterlistV2Error::InvalidFederatedIdentity {
                    raw: raw.to_owned(),
                    reason: "steam identity must be 1..=32 hex characters",
                });
            }
            return Ok(Self::Steam(hex.to_ascii_lowercase()));
        }
        if let Some(id) = raw.strip_prefix("github:") {
            validate_digits(raw, id, 1, 20)?;
            return Ok(Self::GitHub(id.to_owned()));
        }
        if let Some(rest) = raw.strip_prefix("sso:") {
            let Some((provider, subject)) = rest.split_once(':') else {
                return Err(MasterlistV2Error::InvalidFederatedIdentity {
                    raw: raw.to_owned(),
                    reason: "sso identity must follow sso:<provider>:<id>",
                });
            };
            if provider.is_empty()
                || provider.len() > MAX_SSO_PROVIDER_LEN
                || !provider
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
            {
                return Err(MasterlistV2Error::InvalidFederatedIdentity {
                    raw: raw.to_owned(),
                    reason: "sso provider must be 1..=32 lowercase [a-z0-9_-] chars",
                });
            }
            if subject.is_empty()
                || subject.len() > MAX_SSO_SUBJECT_LEN
                || !subject
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
            {
                return Err(MasterlistV2Error::InvalidFederatedIdentity {
                    raw: raw.to_owned(),
                    reason: "sso subject must be 1..=64 [A-Za-z0-9._-] chars",
                });
            }
            return Ok(Self::CustomSso {
                provider: provider.to_owned(),
                subject: subject.to_owned(),
            });
        }

        Err(MasterlistV2Error::InvalidFederatedIdentity {
            raw: raw.to_owned(),
            reason: "unsupported prefix (expected discord:, steam:, github:, or sso:)",
        })
    }

    /// Returns the provider namespace (`"discord"`, `"steam"`, `"github"`, or custom SSO provider).
    pub fn provider(&self) -> &str {
        match self {
            Self::Discord(_) => "discord",
            Self::Steam(_) => "steam",
            Self::GitHub(_) => "github",
            Self::CustomSso { provider, .. } => provider.as_str(),
        }
    }
}

impl fmt::Display for FederatedIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Discord(id) => write!(f, "discord:{id}"),
            Self::Steam(hex) => write!(f, "steam:{hex}"),
            Self::GitHub(id) => write!(f, "github:{id}"),
            Self::CustomSso { provider, subject } => write!(f, "sso:{provider}:{subject}"),
        }
    }
}

impl FromStr for FederatedIdentity {
    type Err = MasterlistV2Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn validate_digits(
    raw: &str,
    digits: &str,
    min_len: usize,
    max_len: usize,
) -> Result<(), MasterlistV2Error> {
    if digits.len() < min_len
        || digits.len() > max_len
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(MasterlistV2Error::InvalidFederatedIdentity {
            raw: raw.to_owned(),
            reason: "numeric identity must contain only ASCII digits within length bounds",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    #[test]
    fn masterlist_guard_blocks_first_beat_spike_and_caps_seen_map() {
        let mut guard = HeartbeatAntiSpoofGuard::default();
        let now = 1_700_000_000u64;

        // Brand-new key reporting 1024 players on beat #1 is rejected!
        let sk0 = SigningKey::from_bytes(&[7u8; 32]);
        let spike_payload = ServerHeartbeatPayload {
            name: "Test Server".to_owned(),
            endpoint: "127.0.0.1:30120".to_owned(),
            players: 1024,
            max_players: 1024,
            tags: vec!["rp".to_owned()],
            region: "us-east".to_owned(),
            language: "en".to_owned(),
            timestamp_s: now,
            seq: 1,
        };
        let spike_hb = SignedServerHeartbeat::sign(spike_payload, &sk0).unwrap();
        let err = guard.verify_and_record(&spike_hb, now).unwrap_err();
        assert!(
            matches!(
                err,
                MasterlistV2Error::PlayerCountSpike {
                    previous: 0,
                    current: 1024,
                    ..
                }
            ),
            "expected first-beat PlayerCountSpike, got {err:?}"
        );

        // Seen map never exceeds MAX_SEEN_SERVERS even under unique-key flood.
        for i in 0..(MAX_SEEN_SERVERS + 32) {
            let mut seed = [0u8; 32];
            seed[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            let sk = SigningKey::from_bytes(&seed);
            let payload = ServerHeartbeatPayload {
                name: "Flood Test".to_owned(),
                endpoint: "127.0.0.1:30120".to_owned(),
                players: 1,
                max_players: 64,
                tags: vec![],
                region: "us-east".to_owned(),
                language: "en".to_owned(),
                timestamp_s: now,
                seq: 1,
            };
            let hb = SignedServerHeartbeat::sign(payload, &sk).unwrap();
            let res = guard.verify_and_record(&hb, now);
            if i < MAX_SEEN_SERVERS {
                res.unwrap();
            } else {
                assert!(res.is_err(), "new key accepted while table is full");
            }
        }
        assert!(
            guard.seen.len() <= MAX_SEEN_SERVERS,
            "seen map exceeded MAX_SEEN_SERVERS: {}",
            guard.seen.len()
        );
    }
}

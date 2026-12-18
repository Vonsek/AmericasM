//! LMP2 authenticated UDP handshake, stateless anti-amplification cookies,
//! ChaCha20-Poly1305 AEAD framing, and 1024-packet sliding anti-replay window.
//!
//! Protocol overview (all post-handshake traffic is 100% encrypted):
//! 1. `ClientHello` (118 B padded): ephemeral X25519 pub + Ed25519 pub + random nonce
//! 2. `ServerChallenge` (118 B, stateless): BLAKE3 keyed cookie bound to client IP:port +
//!    30 s epoch + server static X25519 pub + server Ed25519 pub
//! 3. `ClientAuth` (182 B): echoed cookie + Ed25519 signature over full handshake transcript
//! 4. `ServerHello` (118 B): server ephemeral X25519 pub + session_id + server Ed25519 sig
//! 5. `EncryptedData`: `LMP2 | 0x05 | session_id_u64_le | nonce_u64_le | ChaCha20-Poly1305(plaintext, AAD=hdr)`

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, Tag};
use thiserror::Error;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};

use crate::identity::{PlayerIdentity, PlayerIdentityId, verify_ed25519_strict};
use crate::types::{MAX_PACKET_SIZE, PROTOCOL_VERSION, ServerProfile};

/// Release of this build: the workspace package version, so it follows every release bump.
/// Shown to players, for example in the "Client outdated" rejection.
pub const RELEASE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default 32-byte game executable build hash bound into the LMP2 handshake/AEAD transcript
/// when no explicit executable digest override is configured.
///
/// These bytes are part of the handshake transcript, so every build must send the same ones.
/// The `V1.1.0` inside is a frozen label, not the release: it must not follow release bumps,
/// or joins between different builds break.
pub const DEFAULT_GAME_BUILD_HASH: [u8; 32] = *b"AMERICASM-RELEASE-V1.1.0-PROTO02";

/// 4-byte outer wire magic for LMP2 authenticated/encrypted datagrams.
pub const LMP2_MAGIC: [u8; 4] = *b"LMP2";

/// Current LMP2 handshake version.
pub const LMP2_VERSION: u8 = 2;

/// Encrypted datagram outer header length: `magic(4) + kind(1) + session_id(8) + nonce(8)`.
pub const LMP2_DATA_HEADER_SIZE: usize = 21;

/// ChaCha20-Poly1305 authentication tag length.
pub const LMP2_TAG_SIZE: usize = 16;

/// Maximum wire size of an LMP2 encrypted UDP datagram (fits under 1280 B IPv6 min MTU).
pub const MAX_WIRE_PACKET_SIZE: usize = MAX_PACKET_SIZE + LMP2_DATA_HEADER_SIZE + LMP2_TAG_SIZE;

/// Cookie validity epoch duration in seconds (server accepts current and previous epoch).
pub const COOKIE_EPOCH_SECS: u64 = 30;

// Outer LMP2 packet kinds.
const KIND_CLIENT_HELLO: u8 = 0x01;
const KIND_SERVER_CHALLENGE: u8 = 0x02;
const KIND_CLIENT_AUTH: u8 = 0x03;
const KIND_SERVER_HELLO: u8 = 0x04;
const KIND_ENCRYPTED_DATA: u8 = 0x05;
const KIND_HANDSHAKE_REJECT: u8 = 0x06;
const KIND_DISCOVER: u8 = 0x07;
const KIND_DISCOVER_RESPONSE: u8 = 0x08;

// Fixed handshake wire sizes (`ClientHello` is padded to match `ServerChallenge` = 1.00x amp).
const CLIENT_HELLO_SIZE: usize = 118;
const SERVER_CHALLENGE_SIZE: usize = 118;
const CLIENT_AUTH_SIZE: usize = 182;
const SERVER_HELLO_SIZE: usize = 118;
const MAX_REJECT_REASON_LEN: usize = 256;

/// Errors returned by LMP2 handshake or AEAD operations.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum CryptoError {
    #[error("OS CSPRNG failure: {0}")]
    Random(String),
    #[error("not an LMP2 packet")]
    BadMagic,
    #[error("unsupported LMP2 version {0}")]
    UnsupportedVersion(u8),
    #[error("truncated or malformed LMP2 frame")]
    MalformedFrame,
    #[error("unknown LMP2 packet kind 0x{0:02x}")]
    UnknownKind(u8),
    #[error("invalid or expired handshake cookie")]
    InvalidCookie,
    #[error("invalid Ed25519 handshake signature")]
    InvalidSignature,
    #[error("non-contributory X25519 Diffie-Hellman key exchange")]
    WeakKeyExchange,
    #[error("AEAD authentication failed (tampered or wrong key)")]
    AuthenticationFailed,
    #[error("replayed or out-of-window nonce {0}")]
    ReplayDetected(u64),
    #[error("nonce counter exhausted")]
    NonceExhausted,
    #[error("plaintext size {0} exceeds maximum")]
    PlaintextTooLarge(usize),
}

/// Decoded outer LMP2 datagram.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Lmp2Frame<'a> {
    ClientHello {
        client_random: [u8; 8],
        client_eph_pub: [u8; 32],
        client_ed_pub: [u8; 32],
    },
    ServerChallenge {
        client_random: [u8; 8],
        cookie_epoch: u64,
        cookie_mac: [u8; 32],
        server_static_x25519: [u8; 32],
        server_ed_pub: [u8; 32],
    },
    ClientAuth {
        client_random: [u8; 8],
        cookie_epoch: u64,
        cookie_mac: [u8; 32],
        client_eph_pub: [u8; 32],
        client_ed_pub: [u8; 32],
        client_sig: [u8; 64],
    },
    ServerHello {
        client_random: [u8; 8],
        session_id: u64,
        server_eph_pub: [u8; 32],
        server_sig: [u8; 64],
    },
    EncryptedData {
        session_id: u64,
        nonce: u64,
        aad: &'a [u8],
        ciphertext_and_tag: &'a [u8],
    },
    HandshakeReject {
        client_random: [u8; 8],
        reason: String,
    },
    Discover {
        nonce: [u8; 8],
    },
    DiscoverResponse {
        nonce: [u8; 8],
        profile: ServerProfile,
        players: u16,
        max_players: u16,
        name: String,
    },
}

/// Parses an outer LMP2 datagram with zero allocations (except `HandshakeReject` reason).
pub fn parse_lmp2_frame(bytes: &[u8]) -> Result<Lmp2Frame<'_>, CryptoError> {
    if bytes.len() < 5 || bytes[..4] != LMP2_MAGIC {
        return Err(CryptoError::BadMagic);
    }
    let kind = bytes[4];
    match kind {
        KIND_CLIENT_HELLO => {
            if bytes.len() != CLIENT_HELLO_SIZE {
                return Err(CryptoError::MalformedFrame);
            }
            if bytes[5] != LMP2_VERSION {
                return Err(CryptoError::UnsupportedVersion(bytes[5]));
            }
            Ok(Lmp2Frame::ClientHello {
                client_random: copy_8(&bytes[6..14]),
                client_eph_pub: copy_32(&bytes[14..46]),
                client_ed_pub: copy_32(&bytes[46..78]),
            })
        }
        KIND_SERVER_CHALLENGE => {
            if bytes.len() != SERVER_CHALLENGE_SIZE {
                return Err(CryptoError::MalformedFrame);
            }
            if bytes[5] != LMP2_VERSION {
                return Err(CryptoError::UnsupportedVersion(bytes[5]));
            }
            Ok(Lmp2Frame::ServerChallenge {
                client_random: copy_8(&bytes[6..14]),
                cookie_epoch: u64::from_le_bytes(copy_8(&bytes[14..22])),
                cookie_mac: copy_32(&bytes[22..54]),
                server_static_x25519: copy_32(&bytes[54..86]),
                server_ed_pub: copy_32(&bytes[86..118]),
            })
        }
        KIND_CLIENT_AUTH => {
            if bytes.len() < CLIENT_AUTH_SIZE {
                return Err(CryptoError::MalformedFrame);
            }
            if bytes[5] != LMP2_VERSION {
                return Err(CryptoError::UnsupportedVersion(bytes[5]));
            }
            if bytes.len() > CLIENT_AUTH_SIZE {
                let _ = parse_client_auth_reconnect_token(bytes)?;
            }
            Ok(Lmp2Frame::ClientAuth {
                client_random: copy_8(&bytes[6..14]),
                cookie_epoch: u64::from_le_bytes(copy_8(&bytes[14..22])),
                cookie_mac: copy_32(&bytes[22..54]),
                client_eph_pub: copy_32(&bytes[54..86]),
                client_ed_pub: copy_32(&bytes[86..118]),
                client_sig: copy_64(&bytes[118..182]),
            })
        }
        KIND_SERVER_HELLO => {
            if bytes.len() != SERVER_HELLO_SIZE {
                return Err(CryptoError::MalformedFrame);
            }
            if bytes[5] != LMP2_VERSION {
                return Err(CryptoError::UnsupportedVersion(bytes[5]));
            }
            Ok(Lmp2Frame::ServerHello {
                client_random: copy_8(&bytes[6..14]),
                session_id: u64::from_le_bytes(copy_8(&bytes[14..22])),
                server_eph_pub: copy_32(&bytes[22..54]),
                server_sig: copy_64(&bytes[54..118]),
            })
        }
        KIND_ENCRYPTED_DATA => {
            if bytes.len() < LMP2_DATA_HEADER_SIZE + LMP2_TAG_SIZE
                || bytes.len() > MAX_WIRE_PACKET_SIZE
            {
                return Err(CryptoError::MalformedFrame);
            }
            let session_id = u64::from_le_bytes(copy_8(&bytes[5..13]));
            let nonce = u64::from_le_bytes(copy_8(&bytes[13..21]));
            Ok(Lmp2Frame::EncryptedData {
                session_id,
                nonce,
                aad: &bytes[..LMP2_DATA_HEADER_SIZE],
                ciphertext_and_tag: &bytes[LMP2_DATA_HEADER_SIZE..],
            })
        }
        KIND_HANDSHAKE_REJECT => {
            if bytes.len() < 16 {
                return Err(CryptoError::MalformedFrame);
            }
            if bytes[5] != LMP2_VERSION {
                return Err(CryptoError::UnsupportedVersion(bytes[5]));
            }
            let client_random = copy_8(&bytes[6..14]);
            let reason_len = u16::from_le_bytes([bytes[14], bytes[15]]) as usize;
            if reason_len > MAX_REJECT_REASON_LEN || bytes.len() != 16 + reason_len {
                return Err(CryptoError::MalformedFrame);
            }
            let reason = std::str::from_utf8(&bytes[16..])
                .map_err(|_| CryptoError::MalformedFrame)?
                .to_owned();
            Ok(Lmp2Frame::HandshakeReject {
                client_random,
                reason,
            })
        }
        KIND_DISCOVER => {
            if bytes.len() < MIN_DISCOVER_FRAME_BYTES || bytes.len() > MAX_WIRE_PACKET_SIZE {
                return Err(CryptoError::MalformedFrame);
            }
            Ok(Lmp2Frame::Discover {
                nonce: copy_8(&bytes[5..13]),
            })
        }
        KIND_DISCOVER_RESPONSE => {
            if bytes.len() < 20 {
                return Err(CryptoError::MalformedFrame);
            }
            let nonce = copy_8(&bytes[5..13]);
            let profile = ServerProfile::from_u8(bytes[13]).ok_or(CryptoError::MalformedFrame)?;
            let players = u16::from_le_bytes([bytes[14], bytes[15]]);
            let max_players = u16::from_le_bytes([bytes[16], bytes[17]]);
            let name_len = u16::from_le_bytes([bytes[18], bytes[19]]) as usize;
            if name_len > 128 || bytes.len() != 20 + name_len {
                return Err(CryptoError::MalformedFrame);
            }
            let name = std::str::from_utf8(&bytes[20..])
                .map_err(|_| CryptoError::MalformedFrame)?
                .to_owned();
            Ok(Lmp2Frame::DiscoverResponse {
                nonce,
                profile,
                players,
                max_players,
                name,
            })
        }
        other => Err(CryptoError::UnknownKind(other)),
    }
}

/// Encodes a 118-byte padded `ClientHello` frame (1.00× amplification ratio vs `ServerChallenge`).
pub fn encode_client_hello(
    client_random: [u8; 8],
    client_eph_pub: [u8; 32],
    client_ed_pub: [u8; 32],
) -> [u8; CLIENT_HELLO_SIZE] {
    let mut out = [0u8; CLIENT_HELLO_SIZE];
    out[0..4].copy_from_slice(&LMP2_MAGIC);
    out[4] = KIND_CLIENT_HELLO;
    out[5] = LMP2_VERSION;
    out[6..14].copy_from_slice(&client_random);
    out[14..46].copy_from_slice(&client_eph_pub);
    out[46..78].copy_from_slice(&client_ed_pub);
    // [78..118] zero padding so ClientHello == ServerChallenge size.
    out
}

/// Encodes a 118-byte stateless `ServerChallenge` frame.
pub fn encode_server_challenge(
    client_random: [u8; 8],
    cookie_epoch: u64,
    cookie_mac: [u8; 32],
    server_static_x25519: [u8; 32],
    server_ed_pub: [u8; 32],
) -> [u8; SERVER_CHALLENGE_SIZE] {
    let mut out = [0u8; SERVER_CHALLENGE_SIZE];
    out[0..4].copy_from_slice(&LMP2_MAGIC);
    out[4] = KIND_SERVER_CHALLENGE;
    out[5] = LMP2_VERSION;
    out[6..14].copy_from_slice(&client_random);
    out[14..22].copy_from_slice(&cookie_epoch.to_le_bytes());
    out[22..54].copy_from_slice(&cookie_mac);
    out[54..86].copy_from_slice(&server_static_x25519);
    out[86..118].copy_from_slice(&server_ed_pub);
    out
}

/// Encodes a 182-byte `ClientAuth` frame.
pub fn encode_client_auth(
    client_random: [u8; 8],
    cookie_epoch: u64,
    cookie_mac: [u8; 32],
    client_eph_pub: [u8; 32],
    client_ed_pub: [u8; 32],
    client_sig: [u8; 64],
) -> [u8; CLIENT_AUTH_SIZE] {
    let mut out = [0u8; CLIENT_AUTH_SIZE];
    out[0..4].copy_from_slice(&LMP2_MAGIC);
    out[4] = KIND_CLIENT_AUTH;
    out[5] = LMP2_VERSION;
    out[6..14].copy_from_slice(&client_random);
    out[14..22].copy_from_slice(&cookie_epoch.to_le_bytes());
    out[22..54].copy_from_slice(&cookie_mac);
    out[54..86].copy_from_slice(&client_eph_pub);
    out[86..118].copy_from_slice(&client_ed_pub);
    out[118..182].copy_from_slice(&client_sig);
    out
}

/// Encodes a `ClientAuth` frame with an optional LMP3 [`crate::lmp3::ReconnectPriorityToken`]
/// trailer (`"RT" + len_u16_le + token_bytes`). When `reconnect_token` is `None`, emits the exact
/// 182-byte 2.0-compatible `ClientAuth` wire frame.
pub fn encode_client_auth_with_reconnect_token(
    client_random: [u8; 8],
    cookie_epoch: u64,
    cookie_mac: [u8; 32],
    client_eph_pub: [u8; 32],
    client_ed_pub: [u8; 32],
    client_sig: [u8; 64],
    reconnect_token: Option<&crate::lmp3::ReconnectPriorityToken>,
) -> Vec<u8> {
    let base = encode_client_auth(
        client_random,
        cookie_epoch,
        cookie_mac,
        client_eph_pub,
        client_ed_pub,
        client_sig,
    );
    let Some(token) = reconnect_token else {
        return base.to_vec();
    };
    let tok_bytes = token.encode();
    let mut out = Vec::with_capacity(CLIENT_AUTH_SIZE + 4 + tok_bytes.len());
    out.extend_from_slice(&base);
    out.extend_from_slice(&crate::lmp3::LMP3_RECONNECT_TOKEN_TRAILER_MAGIC);
    out.extend_from_slice(&(tok_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&tok_bytes);
    out
}

/// Extracts an optional LMP3 [`crate::lmp3::ReconnectPriorityToken`] trailer from a raw
/// `ClientAuth` datagram. Returns `Ok(None)` for standard 182-byte 2.0 `ClientAuth` frames.
pub fn parse_client_auth_reconnect_token(
    bytes: &[u8],
) -> Result<Option<crate::lmp3::ReconnectPriorityToken>, CryptoError> {
    if bytes.len() < CLIENT_AUTH_SIZE || bytes[..4] != LMP2_MAGIC || bytes[4] != KIND_CLIENT_AUTH {
        return Err(CryptoError::MalformedFrame);
    }
    if bytes.len() == CLIENT_AUTH_SIZE {
        return Ok(None);
    }
    let trailer = &bytes[CLIENT_AUTH_SIZE..];
    if trailer.len() < 4 || trailer[..2] != crate::lmp3::LMP3_RECONNECT_TOKEN_TRAILER_MAGIC {
        return Err(CryptoError::MalformedFrame);
    }
    let tok_len = usize::from(u16::from_le_bytes([trailer[2], trailer[3]]));
    if tok_len == 0 || tok_len > 256 || trailer.len() != 4 + tok_len {
        return Err(CryptoError::MalformedFrame);
    }
    let token = crate::lmp3::ReconnectPriorityToken::decode(&trailer[4..])
        .ok_or(CryptoError::MalformedFrame)?;
    Ok(Some(token))
}

/// Encodes a 118-byte `ServerHello` frame.
pub fn encode_server_hello(
    client_random: [u8; 8],
    session_id: u64,
    server_eph_pub: [u8; 32],
    server_sig: [u8; 64],
) -> [u8; SERVER_HELLO_SIZE] {
    let mut out = [0u8; SERVER_HELLO_SIZE];
    out[0..4].copy_from_slice(&LMP2_MAGIC);
    out[4] = KIND_SERVER_HELLO;
    out[5] = LMP2_VERSION;
    out[6..14].copy_from_slice(&client_random);
    out[14..22].copy_from_slice(&session_id.to_le_bytes());
    out[22..54].copy_from_slice(&server_eph_pub);
    out[54..118].copy_from_slice(&server_sig);
    out
}

/// Encodes a `HandshakeReject` frame (sent only after valid cookie check).
pub fn encode_handshake_reject(client_random: [u8; 8], reason: &str) -> Vec<u8> {
    let truncated = if reason.len() > MAX_REJECT_REASON_LEN {
        let mut end = MAX_REJECT_REASON_LEN;
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        &reason[..end]
    } else {
        reason
    };
    let mut out = Vec::with_capacity(16 + truncated.len());
    out.extend_from_slice(&LMP2_MAGIC);
    out.push(KIND_HANDSHAKE_REJECT);
    out.push(LMP2_VERSION);
    out.extend_from_slice(&client_random);
    out.extend_from_slice(&(truncated.len() as u16).to_le_bytes());
    out.extend_from_slice(truncated.as_bytes());
    out
}

/// Minimum wire size of a `KIND_DISCOVER` frame (148 bytes, matching maximum `DiscoverResponse`
/// length so unauthenticated LAN/WAN discovery has `<= 1.0x` amplification ratio).
pub const MIN_DISCOVER_FRAME_BYTES: usize = 148;

/// Encodes a 148-byte zero-padded `LMP2` LAN/WAN discovery request (`LMP2_DISCOVER`).
///
/// Padding to [`MIN_DISCOVER_FRAME_BYTES`] ensures the largest possible `DiscoverResponse`
/// (`20 + 128 = 148` bytes) never amplifies UDP traffic (`<= 1.0x`).
pub fn encode_discover_request(nonce: [u8; 8]) -> [u8; MIN_DISCOVER_FRAME_BYTES] {
    let mut out = [0u8; MIN_DISCOVER_FRAME_BYTES];
    out[0..4].copy_from_slice(&LMP2_MAGIC);
    out[4] = KIND_DISCOVER;
    out[5..13].copy_from_slice(&nonce);
    // [13..148] zero padding for <= 1.0x anti-amplification parity with DiscoverResponse.
    out
}

/// Encodes an `LMP2` LAN discovery response.
pub fn encode_discover_response(
    nonce: [u8; 8],
    profile: ServerProfile,
    players: u16,
    max_players: u16,
    name: &str,
) -> Vec<u8> {
    let truncated = if name.len() > 128 {
        let mut end = 128;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        &name[..end]
    } else {
        name
    };
    let mut out = Vec::with_capacity(20 + truncated.len());
    out.extend_from_slice(&LMP2_MAGIC);
    out.push(KIND_DISCOVER_RESPONSE);
    out.extend_from_slice(&nonce);
    out.push(profile.as_u8());
    out.extend_from_slice(&players.to_le_bytes());
    out.extend_from_slice(&max_players.to_le_bytes());
    out.extend_from_slice(&(truncated.len() as u16).to_le_bytes());
    out.extend_from_slice(truncated.as_bytes());
    out
}

/// Computes the canonical BLAKE3 handshake transcript hash signed by the client and mixed
/// into the ChaCha20-Poly1305 AEAD key derivation, binding `protocol_version` and `game_build_hash`.
#[allow(clippy::too_many_arguments)]
pub fn handshake_transcript_hash_with_context(
    client_random: &[u8; 8],
    client_eph_pub: &[u8; 32],
    client_ed_pub: &[u8; 32],
    server_static_x25519: &[u8; 32],
    server_ed_pub: &[u8; 32],
    cookie_epoch: u64,
    cookie_mac: &[u8; 32],
    protocol_version: u8,
    game_build_hash: &[u8; 32],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"LMP2-handshake-transcript-v3");
    h.update(&[protocol_version]);
    h.update(game_build_hash);
    h.update(client_random);
    h.update(client_eph_pub);
    h.update(client_ed_pub);
    h.update(server_static_x25519);
    h.update(server_ed_pub);
    h.update(&cookie_epoch.to_le_bytes());
    h.update(cookie_mac);
    *h.finalize().as_bytes()
}

/// Computes the canonical BLAKE3 handshake transcript hash using the default protocol version
/// and [`DEFAULT_GAME_BUILD_HASH`].
pub fn handshake_transcript_hash(
    client_random: &[u8; 8],
    client_eph_pub: &[u8; 32],
    client_ed_pub: &[u8; 32],
    server_static_x25519: &[u8; 32],
    server_ed_pub: &[u8; 32],
    cookie_epoch: u64,
    cookie_mac: &[u8; 32],
) -> [u8; 32] {
    handshake_transcript_hash_with_context(
        client_random,
        client_eph_pub,
        client_ed_pub,
        server_static_x25519,
        server_ed_pub,
        cookie_epoch,
        cookie_mac,
        PROTOCOL_VERSION,
        &DEFAULT_GAME_BUILD_HASH,
    )
}

/// Computes the canonical BLAKE3 digest signed by the server in `ServerHello`.
pub fn server_hello_digest(
    transcript_hash: &[u8; 32],
    server_eph_pub: &[u8; 32],
    session_id: u64,
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"LMP2-server-hello-v2");
    h.update(transcript_hash);
    h.update(server_eph_pub);
    h.update(&session_id.to_le_bytes());
    *h.finalize().as_bytes()
}

/// Generates a random 32-byte X25519 secret and its public key.
pub fn generate_x25519_keypair() -> Result<([u8; 32], [u8; 32]), CryptoError> {
    let mut secret_bytes = [0u8; 32];
    getrandom::fill(&mut secret_bytes).map_err(|e| CryptoError::Random(e.to_string()))?;
    let secret = X25519StaticSecret::from(secret_bytes);
    let pubkey = X25519PublicKey::from(&secret).to_bytes();
    Ok((secret_bytes, pubkey))
}

/// Generates 8 cryptographically secure random bytes for handshake nonces.
pub fn generate_random_8() -> Result<[u8; 8], CryptoError> {
    let mut out = [0u8; 8];
    getrandom::fill(&mut out).map_err(|e| CryptoError::Random(e.to_string()))?;
    Ok(out)
}

/// 1024-packet sliding anti-replay window (RFC 6479 style).
///
/// Widened from 256 → 1024 packets (`[u64; 16]`, 128 B/client, zero wire break) so high-rate
/// 256–512p voice + snapshot WAN jitter bursts never drop valid out-of-order packets.
/// Crucially separates [`Self::check`] from [`Self::commit`] so unauthenticated
/// forged packets can NEVER advance or poison the replay window.
#[derive(Clone, Debug, Default)]
pub struct ReplayWindow {
    highest: u64,
    bitmap: [u64; 16],
}

impl ReplayWindow {
    /// Number of 64-bit bitmap words backing the sliding window (`16 * 64 = 1024`).
    const BITMAP_WORDS: usize = 16;

    /// Total sliding window width in packets (`16 * 64 = 1024`).
    pub const WINDOW_SIZE: u64 = (Self::BITMAP_WORDS as u64) * 64;

    pub fn new() -> Self {
        Self {
            highest: 0,
            bitmap: [0; Self::BITMAP_WORDS],
        }
    }

    /// Returns `Ok(())` if `nonce` is fresh and within the 1024-packet sliding window.
    /// Does NOT mutate state (call [`Self::commit`] only after AEAD verification succeeds).
    #[inline]
    pub fn check(&self, nonce: u64) -> Result<(), CryptoError> {
        if nonce == 0 {
            return Err(CryptoError::ReplayDetected(0));
        }
        if nonce > self.highest {
            return Ok(());
        }
        let diff = self.highest - nonce;
        if diff >= Self::WINDOW_SIZE {
            return Err(CryptoError::ReplayDetected(nonce));
        }
        let word = (diff >> 6) as usize;
        let bit = diff & 63;
        if (self.bitmap[word] & (1u64 << bit)) != 0 {
            return Err(CryptoError::ReplayDetected(nonce));
        }
        Ok(())
    }

    /// Commits a verified `nonce` into the sliding window.
    #[inline]
    pub fn commit(&mut self, nonce: u64) {
        if nonce == 0 {
            return;
        }
        if nonce > self.highest {
            let shift = nonce - self.highest;
            if shift >= Self::WINDOW_SIZE {
                self.bitmap = [0; Self::BITMAP_WORDS];
                self.bitmap[0] = 1;
            } else {
                let word_shift = (shift >> 6) as usize;
                let bit_shift = (shift & 63) as u32;
                let mut next = [0u64; Self::BITMAP_WORDS];
                for i in (word_shift..Self::BITMAP_WORDS).rev() {
                    let lo = self.bitmap[i - word_shift] << bit_shift;
                    let hi = if bit_shift != 0 && i > word_shift {
                        self.bitmap[i - word_shift - 1] >> (64 - bit_shift)
                    } else {
                        0
                    };
                    next[i] = lo | hi;
                }
                next[0] |= 1;
                self.bitmap = next;
            }
            self.highest = nonce;
        } else {
            let diff = self.highest - nonce;
            if diff < Self::WINDOW_SIZE {
                let word = (diff >> 6) as usize;
                let bit = diff & 63;
                self.bitmap[word] |= 1u64 << bit;
            }
        }
    }

    pub fn highest_nonce(&self) -> u64 {
        self.highest
    }
}

/// Per-session directional ChaCha20-Poly1305 AEAD cipher + 1024-packet anti-replay window.
pub struct SessionCipher {
    session_id: u64,
    tx_cipher: ChaCha20Poly1305,
    rx_cipher: ChaCha20Poly1305,
    tx_nonce: u64,
    replay: ReplayWindow,
}

impl SessionCipher {
    /// Creates a directional session cipher from pre-derived 32-byte AEAD keys.
    pub fn from_keys(session_id: u64, tx_key: [u8; 32], rx_key: [u8; 32]) -> Self {
        Self {
            session_id,
            tx_cipher: ChaCha20Poly1305::new((&tx_key).into()),
            rx_cipher: ChaCha20Poly1305::new((&rx_key).into()),
            tx_nonce: 1,
            replay: ReplayWindow::new(),
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn highest_rx_nonce(&self) -> u64 {
        self.replay.highest_nonce()
    }

    /// Encrypts `plaintext` into `out` (clearing `out` first) as an `LMP2` `EncryptedData` frame.
    #[inline]
    pub fn encrypt_into(&mut self, plaintext: &[u8], out: &mut Vec<u8>) -> Result<(), CryptoError> {
        if plaintext.len() > MAX_PACKET_SIZE {
            return Err(CryptoError::PlaintextTooLarge(plaintext.len()));
        }
        let nonce_val = self.tx_nonce;
        self.tx_nonce = self
            .tx_nonce
            .checked_add(1)
            .ok_or(CryptoError::NonceExhausted)?;

        let mut aad = [0u8; LMP2_DATA_HEADER_SIZE];
        aad[0..4].copy_from_slice(&LMP2_MAGIC);
        aad[4] = KIND_ENCRYPTED_DATA;
        aad[5..13].copy_from_slice(&self.session_id.to_le_bytes());
        aad[13..21].copy_from_slice(&nonce_val.to_le_bytes());

        out.clear();
        out.reserve(LMP2_DATA_HEADER_SIZE + plaintext.len() + LMP2_TAG_SIZE);
        out.extend_from_slice(&aad);

        let payload_start = out.len();
        out.extend_from_slice(plaintext);

        let nonce = make_aead_nonce(nonce_val);
        let tag = self
            .tx_cipher
            .encrypt_inout_detached(&nonce, &aad, (&mut out[payload_start..]).into())
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        out.extend_from_slice(&tag);
        Ok(())
    }

    /// Decrypts and authenticates an already-parsed `LMP2` `EncryptedData` frame into
    /// `plaintext_out` without re-parsing the outer header.
    /// Rejects replays before decryption and advances the replay window ONLY on valid AEAD tag.
    #[inline]
    pub fn decrypt_frame_into(
        &mut self,
        nonce: u64,
        aad: &[u8],
        ciphertext_and_tag: &[u8],
        plaintext_out: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        if ciphertext_and_tag.len() < LMP2_TAG_SIZE {
            return Err(CryptoError::MalformedFrame);
        }
        // Check replay window BEFORE expensive crypto; do NOT commit until tag verifies!
        self.replay.check(nonce)?;

        let ct_len = ciphertext_and_tag.len() - LMP2_TAG_SIZE;
        let ct = &ciphertext_and_tag[..ct_len];
        let tag = Tag::try_from(&ciphertext_and_tag[ct_len..])
            .map_err(|_| CryptoError::MalformedFrame)?;

        plaintext_out.clear();
        plaintext_out.extend_from_slice(ct);

        let aead_nonce = make_aead_nonce(nonce);
        self.rx_cipher
            .decrypt_inout_detached(&aead_nonce, aad, plaintext_out.as_mut_slice().into(), &tag)
            .map_err(|_| CryptoError::AuthenticationFailed)?;

        self.replay.commit(nonce);
        Ok(())
    }

    /// Decrypts and authenticates an `LMP2` `EncryptedData` datagram into `plaintext_out`.
    /// Rejects replays before decryption and advances the replay window ONLY on valid AEAD tag.
    #[inline]
    pub fn decrypt_into(
        &mut self,
        wire_packet: &[u8],
        plaintext_out: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        let Lmp2Frame::EncryptedData {
            session_id,
            nonce,
            aad,
            ciphertext_and_tag,
        } = parse_lmp2_frame(wire_packet)?
        else {
            return Err(CryptoError::MalformedFrame);
        };
        if session_id != self.session_id {
            return Err(CryptoError::AuthenticationFailed);
        }
        self.decrypt_frame_into(nonce, aad, ciphertext_and_tag, plaintext_out)
    }
}

/// Server-side cryptographic state for stateless cookies and authenticated X25519 handshakes.
pub struct ServerHandshakeContext {
    ed25519: PlayerIdentity,
    static_x25519_secret: [u8; 32],
    static_x25519_pub: [u8; 32],
    cookie_secret: [u8; 32],
    game_build_hash: [u8; 32],
}

/// Verified outcome of a completed server-side `ClientAuth` handshake.
pub struct ServerHandshakeResult {
    pub identity_id: PlayerIdentityId,
    pub client_ed_pub: [u8; 32],
    pub cipher: SessionCipher,
    pub server_hello_packet: [u8; SERVER_HELLO_SIZE],
}

impl ServerHandshakeContext {
    /// Creates a new server handshake context with fresh static X25519 + cookie secrets.
    pub fn new(ed25519: PlayerIdentity) -> Result<Self, CryptoError> {
        let (static_x25519_secret, static_x25519_pub) = generate_x25519_keypair()?;
        let mut cookie_secret = [0u8; 32];
        getrandom::fill(&mut cookie_secret).map_err(|e| CryptoError::Random(e.to_string()))?;
        Ok(Self {
            ed25519,
            static_x25519_secret,
            static_x25519_pub,
            cookie_secret,
            game_build_hash: DEFAULT_GAME_BUILD_HASH,
        })
    }

    /// Sets the expected 32-byte game-executable build hash bound into the LMP2 transcript.
    pub fn set_game_build_hash(&mut self, hash: [u8; 32]) {
        self.game_build_hash = hash;
    }

    pub fn game_build_hash(&self) -> [u8; 32] {
        self.game_build_hash
    }

    pub fn identity_id(&self) -> &PlayerIdentityId {
        self.ed25519.id()
    }

    pub fn server_ed_pub(&self) -> [u8; 32] {
        self.ed25519.verifying_key_bytes()
    }

    /// Computes a stateless BLAKE3 keyed MAC cookie bound to client `SocketAddr`, epoch, and keys.
    pub fn compute_cookie(
        &self,
        src: SocketAddr,
        epoch: u64,
        client_random: &[u8; 8],
        client_eph_pub: &[u8; 32],
        client_ed_pub: &[u8; 32],
    ) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.cookie_secret);
        h.update(b"LMP2-cookie-v2");
        match src {
            SocketAddr::V4(v4) => {
                h.update(&[4]);
                h.update(&v4.ip().octets());
                h.update(&v4.port().to_le_bytes());
            }
            SocketAddr::V6(v6) => {
                h.update(&[6]);
                h.update(&v6.ip().octets());
                h.update(&v6.port().to_le_bytes());
            }
        }
        h.update(&epoch.to_le_bytes());
        h.update(client_random);
        h.update(client_eph_pub);
        h.update(client_ed_pub);
        *h.finalize().as_bytes()
    }

    /// Builds a stateless `ServerChallenge` response to a `ClientHello` (zero state allocated).
    pub fn build_challenge(
        &self,
        src: SocketAddr,
        now_epoch: u64,
        client_random: [u8; 8],
        client_eph_pub: [u8; 32],
        client_ed_pub: [u8; 32],
    ) -> [u8; SERVER_CHALLENGE_SIZE] {
        let cookie_mac = self.compute_cookie(
            src,
            now_epoch,
            &client_random,
            &client_eph_pub,
            &client_ed_pub,
        );
        encode_server_challenge(
            client_random,
            now_epoch,
            cookie_mac,
            self.static_x25519_pub,
            self.ed25519.verifying_key_bytes(),
        )
    }

    /// Verifies `ClientAuth` cookie + Ed25519 signature, derives forward-secret session keys,
    /// and returns a `ServerHello` packet + ready [`SessionCipher`].
    #[allow(clippy::too_many_arguments)]
    pub fn verify_client_auth(
        &self,
        src: SocketAddr,
        now_epoch: u64,
        client_random: [u8; 8],
        cookie_epoch: u64,
        cookie_mac: [u8; 32],
        client_eph_pub: [u8; 32],
        client_ed_pub: [u8; 32],
        client_sig: [u8; 64],
    ) -> Result<ServerHandshakeResult, CryptoError> {
        // 1. Validate cookie epoch window (current or previous 30s epoch).
        if cookie_epoch > now_epoch || now_epoch.saturating_sub(cookie_epoch) > 1 {
            return Err(CryptoError::InvalidCookie);
        }
        let expected_cookie = self.compute_cookie(
            src,
            cookie_epoch,
            &client_random,
            &client_eph_pub,
            &client_ed_pub,
        );
        // Constant-time comparison via blake3::Hash::eq.
        if blake3::Hash::from_bytes(expected_cookie) != blake3::Hash::from_bytes(cookie_mac) {
            return Err(CryptoError::InvalidCookie);
        }

        // 2. Verify client's Ed25519 signature over the full handshake transcript
        //    (bound to PROTOCOL_VERSION + expected game_build_hash).
        let server_ed_pub = self.ed25519.verifying_key_bytes();
        let transcript = handshake_transcript_hash_with_context(
            &client_random,
            &client_eph_pub,
            &client_ed_pub,
            &self.static_x25519_pub,
            &server_ed_pub,
            cookie_epoch,
            &cookie_mac,
            PROTOCOL_VERSION,
            &self.game_build_hash,
        );
        if !verify_ed25519_strict(&client_ed_pub, &transcript, &client_sig) {
            return Err(CryptoError::InvalidSignature);
        }

        // 3. Perform static + ephemeral X25519 Diffie-Hellman (forward secrecy!).
        let client_eph_pk = X25519PublicKey::from(client_eph_pub);
        let static_secret = X25519StaticSecret::from(self.static_x25519_secret);
        let dh_es = static_secret.diffie_hellman(&client_eph_pk);

        let (server_eph_secret_bytes, server_eph_pub) = generate_x25519_keypair()?;
        let server_eph_secret = X25519StaticSecret::from(server_eph_secret_bytes);
        let dh_ee = server_eph_secret.diffie_hellman(&client_eph_pk);

        if !dh_es.was_contributory() || !dh_ee.was_contributory() {
            return Err(CryptoError::WeakKeyExchange);
        }

        let (c2s_key, s2c_key, session_id) = derive_session_keys(
            dh_ee.as_bytes(),
            dh_es.as_bytes(),
            &transcript,
            &server_eph_pub,
        );

        // 4. Sign ServerHello with server's Ed25519 identity key (mutual authentication!).
        let sh_digest = server_hello_digest(&transcript, &server_eph_pub, session_id);
        let server_sig = self.ed25519.sign(&sh_digest);
        let server_hello_packet =
            encode_server_hello(client_random, session_id, server_eph_pub, server_sig);

        // Server sends with s2c_key, receives with c2s_key.
        let cipher = SessionCipher::from_keys(session_id, s2c_key, c2s_key);
        let identity_id = PlayerIdentityId::from_pubkey(&client_ed_pub);

        Ok(ServerHandshakeResult {
            identity_id,
            client_ed_pub,
            cipher,
            server_hello_packet,
        })
    }
}

/// Client-side completion of `ServerHello`: verifies server's Ed25519 signature and derives keys.
#[allow(clippy::too_many_arguments)]
pub fn client_finish_handshake(
    client_eph_secret_bytes: [u8; 32],
    server_static_x25519: [u8; 32],
    server_ed_pub: [u8; 32],
    transcript_hash: [u8; 32],
    session_id: u64,
    server_eph_pub: [u8; 32],
    server_sig: [u8; 64],
) -> Result<SessionCipher, CryptoError> {
    let sh_digest = server_hello_digest(&transcript_hash, &server_eph_pub, session_id);
    if !verify_ed25519_strict(&server_ed_pub, &sh_digest, &server_sig) {
        return Err(CryptoError::InvalidSignature);
    }

    let client_eph_secret = X25519StaticSecret::from(client_eph_secret_bytes);
    let dh_es = client_eph_secret.diffie_hellman(&X25519PublicKey::from(server_static_x25519));
    let dh_ee = client_eph_secret.diffie_hellman(&X25519PublicKey::from(server_eph_pub));
    if !dh_es.was_contributory() || !dh_ee.was_contributory() {
        return Err(CryptoError::WeakKeyExchange);
    }

    let (c2s_key, s2c_key, derived_session_id) = derive_session_keys(
        dh_ee.as_bytes(),
        dh_es.as_bytes(),
        &transcript_hash,
        &server_eph_pub,
    );
    if derived_session_id != session_id {
        return Err(CryptoError::InvalidSignature);
    }

    // Client sends with c2s_key, receives with s2c_key.
    Ok(SessionCipher::from_keys(session_id, c2s_key, s2c_key))
}

fn derive_session_keys(
    dh_ee: &[u8; 32],
    dh_es: &[u8; 32],
    transcript: &[u8; 32],
    server_eph_pub: &[u8; 32],
) -> ([u8; 32], [u8; 32], u64) {
    let mut ikm = [0u8; 128];
    ikm[0..32].copy_from_slice(dh_ee);
    ikm[32..64].copy_from_slice(dh_es);
    ikm[64..96].copy_from_slice(transcript);
    ikm[96..128].copy_from_slice(server_eph_pub);

    let c2s_key = blake3::derive_key("LMP2 v2 client-to-server chacha20poly1305 key", &ikm);
    let s2c_key = blake3::derive_key("LMP2 v2 server-to-client chacha20poly1305 key", &ikm);
    let sid_bytes = blake3::derive_key("LMP2 v2 session id", &ikm);
    let session_id = u64::from_le_bytes(copy_8(&sid_bytes[..8]));
    (c2s_key, s2c_key, session_id)
}

#[inline]
fn make_aead_nonce(counter: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..12].copy_from_slice(&counter.to_le_bytes());
    Nonce::from(bytes)
}

#[inline]
fn copy_8(slice: &[u8]) -> [u8; 8] {
    let mut out = [0u8; 8];
    out.copy_from_slice(slice);
    out
}

#[inline]
fn copy_32(slice: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(slice);
    out
}

#[inline]
fn copy_64(slice: &[u8]) -> [u8; 64] {
    let mut out = [0u8; 64];
    out.copy_from_slice(slice);
    out
}

/// Encodes a 32-byte Ed25519 public key as lowercase 64-character hex.
pub fn encode_ed25519_pubkey_hex(key: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in key {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decodes a 64-character hex string into a 32-byte Ed25519 public key.
pub fn decode_ed25519_pubkey_hex(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Outcome of a Trust-On-First-Use (TOFU) server Ed25519 key verification.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TofuOutcome {
    /// Previously unseen server endpoint; key was pinned on first use.
    TrustedNew,
    /// Endpoint matched its previously recorded Ed25519 public key.
    Matched,
}

/// Error returned when a server's Ed25519 public key changed from the stored TOFU entry.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum TofuError {
    #[error(
        "server Ed25519 host key CHANGED for {endpoint} (possible MITM! expected {expected_hex}, observed {observed_hex})"
    )]
    KeyChanged {
        endpoint: String,
        expected_hex: String,
        observed_hex: String,
    },
}

/// Maximum number of endpoints stored in `known_servers.json` (prevents unbounded file growth).
const MAX_KNOWN_SERVERS: usize = 1024;

/// Optional browser metadata persisted alongside TOFU Ed25519 keys inside `known_servers.json`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KnownServerMeta {
    pub name: String,
    pub favorite: bool,
    pub last_connected_unix: u64,
    pub profile: String,
}

impl KnownServerMeta {
    pub fn is_empty(&self) -> bool {
        !self.favorite
            && self.last_connected_unix == 0
            && self.name.is_empty()
            && self.profile.is_empty()
    }
}

/// Persistent Trust-On-First-Use (TOFU) & Server Browser metadata store (`known_servers.json`).
///
/// Supports both classic `{ "endpoint": "<64-hex-ed25519-pub>" }` entries and extended
/// `{ "endpoint": { "pubkey": "<64-hex>", "name": "...", "favorite": true, "last_connected_unix": 123, "profile": "high" } }`
/// entries while failing closed on any corrupt JSON or malformed Ed25519 public key.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KnownServersStore {
    entries: BTreeMap<String, [u8; 32]>,
    meta: BTreeMap<String, KnownServerMeta>,
}

impl KnownServersStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Canonicalizes an endpoint string for case-insensitive lookup/pinning.
    #[inline]
    pub fn canonical_endpoint(endpoint: &str) -> String {
        endpoint.trim().to_ascii_lowercase()
    }

    /// Loads `known_servers.json` if it exists (missing file returns an empty store).
    ///
    /// Fails closed (`Err(InvalidData)`) when an existing non-empty file contains corrupt JSON
    /// so truncation or syntax corruption can never silently disable TOFU MITM protection.
    pub fn load(path: &Path) -> io::Result<Self> {
        let content = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(e),
        };
        Self::parse_json(&content)
    }

    /// Parses a JSON object mapping endpoints either to `"<64-hex-ed25519-pub>"` or to an extended
    /// browser metadata object `{ "pubkey": "...", "name": "...", "favorite": bool, "last_connected_unix": u64 }`.
    ///
    /// Fails closed on any syntax error, trailing garbage, or malformed public key hex.
    pub fn parse_json(text: &str) -> io::Result<Self> {
        let mut entries = BTreeMap::new();
        let mut meta = BTreeMap::new();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Self { entries, meta });
        }
        let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "known_servers.json must be a JSON object",
            ));
        };
        let bytes = inner.as_bytes();
        let mut i = 0usize;
        let mut expect_comma = false;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if expect_comma {
                if bytes[i] != b',' {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected ',' between known_servers entries",
                    ));
                }
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "trailing comma in known_servers.json",
                    ));
                }
            }
            if entries.len().max(meta.len()) >= MAX_KNOWN_SERVERS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "known_servers.json exceeds maximum entry limit",
                ));
            }
            let Some((raw_key, next_i)) = parse_json_str(inner, i) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed endpoint key in known_servers.json",
                ));
            };
            i = next_i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b':' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected ':' after endpoint key in known_servers.json",
                ));
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let key = Self::canonical_endpoint(&raw_key);
            if key.is_empty() || key.len() > 256 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid endpoint key length in known_servers.json",
                ));
            }
            if i < bytes.len() && bytes[i] == b'{' {
                let (opt_pk, entry_meta, next_i) = parse_known_server_meta_obj(inner, i)?;
                i = next_i;
                if let Some(pk) = opt_pk {
                    entries.insert(key.clone(), pk);
                }
                if !entry_meta.is_empty() {
                    meta.insert(key, entry_meta);
                }
            } else {
                let Some((val, next_i)) = parse_json_str(inner, i) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed pubkey value in known_servers.json",
                    ));
                };
                i = next_i;
                let Some(pk) = decode_ed25519_pubkey_hex(&val) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Ed25519 hex public key in known_servers.json",
                    ));
                };
                entries.insert(key, pk);
            }
            expect_comma = true;
        }
        Ok(Self { entries, meta })
    }

    /// Serializes the TOFU + browser metadata store as formatted JSON.
    pub fn to_json(&self) -> String {
        let mut all_keys: BTreeMap<&str, (Option<&[u8; 32]>, Option<&KnownServerMeta>)> =
            BTreeMap::new();
        for (k, pk) in &self.entries {
            all_keys.entry(k.as_str()).or_default().0 = Some(pk);
        }
        for (k, m) in &self.meta {
            if !m.is_empty() {
                all_keys.entry(k.as_str()).or_default().1 = Some(m);
            }
        }
        let mut out = String::from("{\n");
        let total = all_keys.len();
        for (idx, (endpoint, (opt_pk, opt_meta))) in all_keys.into_iter().enumerate() {
            out.push_str("  \"");
            push_json_escaped(&mut out, endpoint);
            out.push_str("\": ");
            match (opt_pk, opt_meta) {
                (Some(pk), None) => {
                    out.push('"');
                    out.push_str(&encode_ed25519_pubkey_hex(pk));
                    out.push('"');
                }
                (pk_opt, Some(m)) => {
                    out.push('{');
                    let mut first = true;
                    if let Some(pk) = pk_opt {
                        out.push_str("\"pubkey\":\"");
                        out.push_str(&encode_ed25519_pubkey_hex(pk));
                        out.push('"');
                        first = false;
                    }
                    if !m.name.is_empty() {
                        if !first {
                            out.push(',');
                        }
                        out.push_str("\"name\":\"");
                        push_json_escaped(&mut out, &m.name);
                        out.push('"');
                        first = false;
                    }
                    if !first {
                        out.push(',');
                    }
                    out.push_str("\"favorite\":");
                    out.push_str(if m.favorite { "true" } else { "false" });
                    if m.last_connected_unix > 0 {
                        out.push_str(",\"last_connected_unix\":");
                        out.push_str(&m.last_connected_unix.to_string());
                    }
                    if !m.profile.is_empty() {
                        out.push_str(",\"profile\":\"");
                        push_json_escaped(&mut out, &m.profile);
                        out.push('"');
                    }
                    out.push('}');
                }
                (None, None) => {
                    out.push_str("{}");
                }
            }
            if idx + 1 < total {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("}\n");
        out
    }

    /// Returns stored browser metadata for `endpoint`, if present.
    pub fn meta(&self, endpoint: &str) -> Option<&KnownServerMeta> {
        let key = Self::canonical_endpoint(endpoint);
        self.meta.get(key.as_str())
    }

    /// Returns all endpoints with browser metadata (favorites / recent connections).
    pub fn all_meta(&self) -> &BTreeMap<String, KnownServerMeta> {
        &self.meta
    }

    /// Updates browser metadata for `endpoint` without disturbing any pinned TOFU public key.
    pub fn set_meta(&mut self, endpoint: &str, entry_meta: KnownServerMeta) {
        let key = Self::canonical_endpoint(endpoint);
        if key.is_empty() || key.len() > 256 {
            return;
        }
        if entry_meta.is_empty() {
            self.meta.remove(&key);
        } else if self.meta.len() < MAX_KNOWN_SERVERS || self.meta.contains_key(&key) {
            self.meta.insert(key, entry_meta);
        }
    }

    /// Atomically writes the TOFU store to `path`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, self.to_json())?;
        if fs::rename(&tmp, path).is_err() {
            fs::write(path, self.to_json())?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }

    /// Looks up a previously recorded server Ed25519 key for `endpoint` (case-insensitive).
    pub fn get(&self, endpoint: &str) -> Option<&[u8; 32]> {
        let key = Self::canonical_endpoint(endpoint);
        self.entries.get(key.as_str())
    }

    /// Removes the pinned Ed25519 public key for `endpoint` while preserving favorites/recents metadata.
    /// Used only on explicit user confirmation ("Trust New Key").
    pub fn clear_pin(&mut self, endpoint: &str) -> bool {
        let key = Self::canonical_endpoint(endpoint);
        self.entries.remove(key.as_str()).is_some()
    }

    /// Read-only TOFU check against any previously pinned key for `endpoint`.
    ///
    /// Returns `Ok(Some(TofuOutcome::Matched))` when pinned and matching, `Ok(None)` when
    /// `endpoint` is not yet pinned (caller MUST wait until `ServerHello` Ed25519 verification
    /// succeeds before persisting), or `Err(TofuError::KeyChanged)` on mismatch.
    pub fn verify_existing(
        &self,
        endpoint: &str,
        server_ed_pub: &[u8; 32],
    ) -> Result<Option<TofuOutcome>, TofuError> {
        let key = Self::canonical_endpoint(endpoint);
        let Some(expected) = self.entries.get(key.as_str()) else {
            return Ok(None);
        };
        if blake3::Hash::from_bytes(*expected) == blake3::Hash::from_bytes(*server_ed_pub) {
            return Ok(Some(TofuOutcome::Matched));
        }
        Err(TofuError::KeyChanged {
            endpoint: key,
            expected_hex: encode_ed25519_pubkey_hex(expected),
            observed_hex: encode_ed25519_pubkey_hex(server_ed_pub),
        })
    }

    /// Verifies `server_ed_pub` against the stored key for `endpoint`, or pins it on first use.
    /// Rejects any key change with [`TofuError::KeyChanged`].
    pub fn verify_or_trust(
        &mut self,
        endpoint: &str,
        server_ed_pub: &[u8; 32],
    ) -> Result<TofuOutcome, TofuError> {
        if let Some(outcome) = self.verify_existing(endpoint, server_ed_pub)? {
            return Ok(outcome);
        }
        let key = Self::canonical_endpoint(endpoint);
        if !key.is_empty() && key.len() <= 256 && self.entries.len() < MAX_KNOWN_SERVERS {
            self.entries.insert(key, *server_ed_pub);
        }
        Ok(TofuOutcome::TrustedNew)
    }
}

fn push_json_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
}

fn parse_known_server_meta_obj(
    s: &str,
    start: usize,
) -> io::Result<(Option<[u8; 32]>, KnownServerMeta, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start).copied() != Some(b'{') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected '{' for known_servers metadata object",
        ));
    }
    let mut i = start + 1;
    let mut pubkey: Option<[u8; 32]> = None;
    let mut meta = KnownServerMeta::default();
    let mut expect_comma = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unterminated metadata object in known_servers.json",
            ));
        }
        if bytes[i] == b'}' {
            return Ok((pubkey, meta, i + 1));
        }
        if expect_comma {
            if bytes[i] != b',' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected ',' in known_servers metadata object",
                ));
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] == b'}' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing comma in known_servers metadata object",
                ));
            }
        }
        let Some((field, next_i)) = parse_json_str(s, i) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed field name in known_servers metadata object",
            ));
        };
        i = next_i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected ':' in known_servers metadata object",
            ));
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        match field.as_str() {
            "pubkey" => {
                let Some((val, next_i)) = parse_json_str(s, i) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed pubkey in known_servers metadata object",
                    ));
                };
                let Some(pk) = decode_ed25519_pubkey_hex(&val) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Ed25519 hex public key in known_servers.json",
                    ));
                };
                pubkey = Some(pk);
                i = next_i;
            }
            "name" => {
                let Some((val, next_i)) = parse_json_str(s, i) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed name in known_servers metadata object",
                    ));
                };
                meta.name = val.chars().take(128).collect();
                i = next_i;
            }
            "profile" => {
                let Some((val, next_i)) = parse_json_str(s, i) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed profile in known_servers metadata object",
                    ));
                };
                meta.profile = val.chars().take(32).collect();
                i = next_i;
            }
            "favorite" => {
                if s[i..].starts_with("true") {
                    meta.favorite = true;
                    i += 4;
                } else if s[i..].starts_with("false") {
                    meta.favorite = false;
                    i += 5;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid favorite boolean in known_servers.json",
                    ));
                }
            }
            "last_connected_unix" => {
                let num_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == num_start {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid last_connected_unix in known_servers.json",
                    ));
                }
                meta.last_connected_unix = s[num_start..i].parse::<u64>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid last_connected_unix u64 in known_servers.json",
                    )
                })?;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown field in known_servers metadata object",
                ));
            }
        }
        expect_comma = true;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "unterminated metadata object in known_servers.json",
    ))
}

fn parse_json_str(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start).copied() != Some(b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                _ => out.push(esc as char),
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            return Some((out, i + 1));
        }
        // Safe UTF-8 character advance (no byte-boundary panics).
        let ch = s.get(i..)?.chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_frame_rejects_unpadded_short_packet() {
        let nonce = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];

        // Legacy 13-byte unpadded Discover packet MUST be rejected to block 11.4x amplification.
        let mut short = [0u8; 13];
        short[0..4].copy_from_slice(&LMP2_MAGIC);
        short[4] = KIND_DISCOVER;
        short[5..13].copy_from_slice(&nonce);
        assert!(matches!(
            parse_lmp2_frame(&short),
            Err(CryptoError::MalformedFrame)
        ));

        // Canonical 148-byte padded Discover frame round-trips and satisfies <= 1.0x ratio.
        let req = encode_discover_request(nonce);
        assert_eq!(req.len(), MIN_DISCOVER_FRAME_BYTES);
        assert_eq!(
            parse_lmp2_frame(&req).expect("padded discover decodes"),
            Lmp2Frame::Discover { nonce }
        );
        let max_name = "A".repeat(128);
        let resp = encode_discover_response(nonce, ServerProfile::High, 64, 64, &max_name);
        assert!(
            resp.len() <= req.len(),
            "response ({}) must never exceed request ({})",
            resp.len(),
            req.len()
        );
    }

    #[test]
    fn known_servers_store_fails_closed_on_corrupt_json_and_normalizes_case() {
        // Corrupt / truncated JSON MUST fail closed (Err), never silently return empty store.
        assert!(KnownServersStore::parse_json("{not valid json").is_err());
        assert!(KnownServersStore::parse_json(r#"{"127.0.0.1:30120": "zzzz"}"#).is_err());
        assert!(KnownServersStore::parse_json(r#"{"127.0.0.1:30120": "00",}"#).is_err());
        assert!(KnownServersStore::parse_json("[]").is_err());

        // Case-insensitive canonicalization of endpoint keys.
        let mut store = KnownServersStore::new();
        let pk_a = [0xAA; 32];
        let pk_b = [0xBB; 32];
        assert_eq!(
            store.verify_or_trust("Example.COM:7777", &pk_a).unwrap(),
            TofuOutcome::TrustedNew
        );
        assert_eq!(store.get("example.com:7777"), Some(&pk_a));
        assert_eq!(store.get("EXAMPLE.COM:7777"), Some(&pk_a));
        assert_eq!(
            store.verify_existing("example.com:7777", &pk_a).unwrap(),
            Some(TofuOutcome::Matched)
        );
        assert!(matches!(
            store.verify_existing("example.com:7777", &pk_b),
            Err(TofuError::KeyChanged { .. })
        ));

        let roundtrip = KnownServersStore::parse_json(&store.to_json()).expect("valid JSON");
        assert_eq!(roundtrip.get("example.com:7777"), Some(&pk_a));
    }

    #[test]
    fn replay_window_1024_accepts_out_of_order_up_to_1000_behind_and_rejects_replays() {
        assert_eq!(ReplayWindow::WINDOW_SIZE, 1024);

        let mut rw = ReplayWindow::new();
        assert_eq!(rw.check(0), Err(CryptoError::ReplayDetected(0)));

        // Advance highest to 1_500 via several jumps across word boundaries.
        for &n in &[1u64, 65, 300, 777, 1_500] {
            assert!(rw.check(n).is_ok());
            rw.commit(n);
        }
        assert_eq!(rw.highest_nonce(), 1_500);

        // Previously committed nonces within the 1024 window (1500 - 777 = 723 < 1024) MUST fail.
        assert_eq!(rw.check(777), Err(CryptoError::ReplayDetected(777)));
        assert_eq!(rw.check(1_500), Err(CryptoError::ReplayDetected(1_500)));

        // Out-of-order packets up to 1,000 packets behind (and all the way to 1,023 behind) MUST pass.
        for behind in [1u64, 63, 64, 255, 256, 512, 999, 1_000, 1_023] {
            let n = 1_500 - behind;
            assert!(
                rw.check(n).is_ok(),
                "nonce {n} ({behind} behind) should be accepted inside 1024-packet window"
            );
            rw.commit(n);
            // Duplicate after commit MUST be rejected.
            assert_eq!(rw.check(n), Err(CryptoError::ReplayDetected(n)));
        }

        // Exactly 1,024 packets behind (1500 - 1024 = 476) is outside the window and MUST fail.
        assert_eq!(rw.check(476), Err(CryptoError::ReplayDetected(476)));
        assert_eq!(rw.check(1), Err(CryptoError::ReplayDetected(1)));

        // Large jump >= 1024 clears old history cleanly without retaining stale bits.
        assert!(rw.check(4_000).is_ok());
        rw.commit(4_000);
        assert_eq!(rw.check(4_000), Err(CryptoError::ReplayDetected(4_000)));
        assert!(rw.check(3_000).is_ok()); // 1,000 behind new highest
        assert_eq!(rw.check(2_976), Err(CryptoError::ReplayDetected(2_976))); // 1,024 behind
    }

    #[test]
    fn session_cipher_handles_1000_packet_reorder_with_zero_wire_change() {
        let k_c2s = [0x11u8; 32];
        let k_s2c = [0x22u8; 32];
        let mut sender = SessionCipher::from_keys(42, k_c2s, k_s2c);
        let mut receiver = SessionCipher::from_keys(42, k_s2c, k_c2s);

        let mut packets: Vec<Vec<u8>> = Vec::with_capacity(1_005);
        for i in 0..1_005u32 {
            let mut frame = Vec::new();
            sender
                .encrypt_into(&i.to_le_bytes(), &mut frame)
                .expect("encrypt");
            packets.push(frame);
        }

        // Deliver newest packet (#1004, nonce 1005) first, then deliver #4 (nonce 5, 1000 behind).
        let mut pt = Vec::new();
        receiver
            .decrypt_into(&packets[1_004], &mut pt)
            .expect("newest");
        assert_eq!(pt, 1_004u32.to_le_bytes());

        receiver
            .decrypt_into(&packets[4], &mut pt)
            .expect("1000 packets behind must succeed");
        assert_eq!(pt, 4u32.to_le_bytes());

        // Replaying packet #4 MUST fail.
        assert!(matches!(
            receiver.decrypt_into(&packets[4], &mut pt),
            Err(CryptoError::ReplayDetected(5))
        ));
    }
}

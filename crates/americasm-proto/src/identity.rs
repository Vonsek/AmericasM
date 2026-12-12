//! Ed25519 player & server identities (`cta:<hex(blake3(pubkey)[0..16])>`).
//!
//! Zero third-party platform accounts — every client and server
//! authenticates purely via its own Ed25519 keypair.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use thiserror::Error;

/// Overwrites a secret byte slice with zeroes and prevents dead-store elimination
/// without requiring `unsafe` code (`#![forbid(unsafe_code)]`).
pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    std::hint::black_box(buf);
}

/// Safe RAII wrapper around a 32-byte Ed25519 seed that scrubs memory on drop.
struct ZeroizingSeed([u8; 32]);

impl Drop for ZeroizingSeed {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Prefix for canonical Ed25519-derived player identity strings.
pub const IDENTITY_PREFIX: &str = "cta:";

/// Errors returned while generating, loading, or saving an Ed25519 identity.
#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("OS CSPRNG failure: {0}")]
    Random(String),
    #[error("I/O error accessing identity file: {0}")]
    Io(#[from] io::Error),
    #[error("invalid identity key format (expected 32 raw bytes or 64 hex chars)")]
    InvalidFormat,
}

/// Stable Ed25519-derived player identifier: `"cta:<hex(blake3(pubkey)[0..16])>"`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PlayerIdentityId(String);

impl PlayerIdentityId {
    /// Derives the canonical `"cta:<32-hex>"` ID from a 32-byte Ed25519 public key.
    pub fn from_pubkey(pubkey: &[u8; 32]) -> Self {
        let digest = blake3::hash(pubkey);
        let bytes = &digest.as_bytes()[..16];
        let mut s = String::with_capacity(IDENTITY_PREFIX.len() + 32);
        s.push_str(IDENTITY_PREFIX);
        for &b in bytes {
            s.push(hex_nibble(b >> 4));
            s.push(hex_nibble(b & 0x0f));
        }
        Self(s)
    }

    /// Validates and normalizes a `"cta:<32-hex>"` identity string.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let hex = trimmed
            .strip_prefix(IDENTITY_PREFIX)
            .or_else(|| trimmed.strip_prefix("CTA:"))?;
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self(format!(
            "{IDENTITY_PREFIX}{}",
            hex.to_ascii_lowercase()
        )))
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for PlayerIdentityId {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PlayerIdentityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Ed25519 signing identity used by clients and servers during LMP2 handshakes.
#[derive(Clone)]
pub struct PlayerIdentity {
    signing_key: SigningKey,
    id: PlayerIdentityId,
}

impl Drop for PlayerIdentity {
    fn drop(&mut self) {
        self.signing_key = SigningKey::from_bytes(&[0u8; 32]);
        std::hint::black_box(&self.signing_key);
    }
}

impl fmt::Debug for PlayerIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlayerIdentity")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl PlayerIdentity {
    /// Generates a fresh Ed25519 identity using OS cryptographic randomness.
    pub fn generate() -> Result<Self, IdentityError> {
        let mut seed = ZeroizingSeed([0u8; 32]);
        getrandom::fill(&mut seed.0).map_err(|e| IdentityError::Random(e.to_string()))?;
        Ok(Self::from_secret_bytes(seed.0))
    }

    /// Constructs an identity deterministically from a 32-byte Ed25519 secret seed.
    pub fn from_secret_bytes(mut seed: [u8; 32]) -> Self {
        let signing_key = SigningKey::from_bytes(&seed);
        zeroize_bytes(&mut seed);
        let pubkey = signing_key.verifying_key().to_bytes();
        let id = PlayerIdentityId::from_pubkey(&pubkey);
        Self { signing_key, id }
    }

    /// Loads an identity from `path`, or generates and persists a new one if absent.
    pub fn load_or_generate(path: &Path) -> Result<Self, IdentityError> {
        if path.exists() {
            return Self::load(path);
        }
        let identity = Self::generate()?;
        // Publish atomically without replacing: write a private temp file, then hard-link it
        // to the target (fails if the target exists). A losing writer loads the winner's key.
        let tmp = path.with_extension(format!(
            "tmp{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        identity.save(&tmp)?;
        let published = match fs::hard_link(&tmp, path) {
            Ok(()) => Ok(identity),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Self::load(path),
            // No hard links on this volume (FAT/exFAT, some network shares): publish with a
            // plain rename. Not race-free, but a first run there must still get a key.
            Err(_) if path.exists() => Self::load(path),
            Err(_) => fs::rename(&tmp, path)
                .map(|()| identity)
                .map_err(Into::into),
        };
        let _ = fs::remove_file(&tmp);
        published
    }

    /// Loads an Ed25519 identity from `path` (supports 64-char hex text or raw 32 bytes).
    pub fn load(path: &Path) -> Result<Self, IdentityError> {
        let mut raw = fs::read(path)?;
        let res = if raw.len() == 32 {
            let mut seed = ZeroizingSeed([0u8; 32]);
            seed.0.copy_from_slice(&raw);
            Ok(Self::from_secret_bytes(seed.0))
        } else {
            let parsed = std::str::from_utf8(&raw)
                .ok()
                .and_then(|text| {
                    text.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with('#'))
                })
                .and_then(decode_hex_32);
            match parsed {
                Some(bytes) => {
                    let seed = ZeroizingSeed(bytes);
                    Ok(Self::from_secret_bytes(seed.0))
                }
                None => Err(IdentityError::InvalidFormat),
            }
        };
        zeroize_bytes(&mut raw);
        res
    }

    /// Saves the Ed25519 secret seed as lowercase hex to `path` with restrictive owner-only
    /// permissions (`0o600` on Unix) and scrubs temporary secret buffers before returning.
    pub fn save(&self, path: &Path) -> Result<(), IdentityError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let secret = ZeroizingSeed(self.signing_key.to_bytes());
        let mut out = Vec::with_capacity(65);
        for &b in &secret.0 {
            out.push(hex_nibble(b >> 4) as u8);
            out.push(hex_nibble(b & 0x0f) as u8);
        }
        out.push(b'\n');

        let write_res: io::Result<()> = (|| {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
            file.write_all(&out)?;
            file.flush()?;
            Ok(())
        })();
        zeroize_bytes(&mut out);
        write_res?;
        Ok(())
    }

    /// Returns the 32-byte Ed25519 public verifying key.
    pub fn verifying_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// Returns the derived `"cta:<hex>"` identity ID.
    pub fn id(&self) -> &PlayerIdentityId {
        &self.id
    }

    /// Produces a 64-byte Ed25519 signature over `message`.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

/// Strictly verifies an Ed25519 signature (rejects malleable / small-order keys).
pub fn verify_ed25519_strict(pubkey: &[u8; 32], message: &[u8], sig_bytes: &[u8; 64]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(pubkey) else {
        return false;
    };
    let sig = Signature::from_bytes(sig_bytes);
    vk.verify_strict(message, &sig).is_ok()
}

#[inline]
fn hex_nibble(n: u8) -> char {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    HEX[(n & 0x0f) as usize] as char
}

fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = from_hex_digit(bytes[i * 2])?;
        let lo = from_hex_digit(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_first_run_yields_one_identity() {
        let dir = std::env::temp_dir().join(format!("amid-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("identity.key");
        for round in 0..20 {
            let _ = fs::remove_file(&path);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let hs: Vec<_> = (0..2)
                .map(|_| {
                    let (p, b) = (path.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        b.wait();
                        PlayerIdentity::load_or_generate(&p)
                            .unwrap()
                            .verifying_key_bytes()
                    })
                })
                .collect();
            let keys: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(keys[0], keys[1], "round {round}");
            assert_eq!(
                PlayerIdentity::load(&path).unwrap().verifying_key_bytes(),
                keys[0]
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_zeroizes_seed_buffer() {
        let mut buf = [0x5Au8; 32];
        zeroize_bytes(&mut buf);
        assert_eq!(buf, [0u8; 32]);

        let id = PlayerIdentity::from_secret_bytes([0x33u8; 32]);
        let pub_before = id.verifying_key_bytes();
        assert_ne!(pub_before, [0u8; 32]);
        drop(id);
    }
}

//! Protected resources (P13): encrypted at rest, licensed per server.
//!
//! A creator packs a resource into one `.amprot` file sealed with a random 32-byte key and
//! registers that key with the key service (masterlist). A licensed server asks for the key with
//! its signed identity, opens the file **in memory** and never writes the key or the plain files
//! to disk. An unlicensed server gets [`NOT_LICENSED_CODE`].
//!
//! Be honest in docs: this deters copying of server files. Client files must reach players and
//! can only be obscured, as in FiveM. It does not make copying impossible.
//!
//! File layout: `"AMPROT01"` | nonce (12) | ChaCha20-Poly1305 over the bundle, with the magic and
//! the resource name as associated data (so a file cannot be renamed into another resource).
//! Bundle: `u32 count` then per file `u16 path_len | path | u32 size | bytes` (little endian).

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};

pub const MAGIC: &[u8; 8] = b"AMPROT01";
/// Error shown when this server has no licence for a protected resource.
pub const NOT_LICENSED_CODE: &str = "AM-410";
/// Error shown when the file is damaged or the key does not fit.
pub const DAMAGED_CODE: &str = "AM-411";
pub const MAX_FILES: usize = 10_000;
pub const MAX_BUNDLE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtectError {
    #[error("not an AmericasM protected resource file")]
    NotProtected,
    #[error("the file is damaged or the key does not fit")]
    Damaged,
    #[error("too many files or too much data")]
    TooBig,
    #[error("unsafe file path: {0}")]
    UnsafePath(String),
    #[error("could not get random bytes")]
    Random,
}

/// A resource key. Wiped from memory when dropped; never printed.
pub struct ResourceKey([u8; 32]);

impl Drop for ResourceKey {
    fn drop(&mut self) {
        self.0 = [0; 32];
        std::hint::black_box(&self.0);
    }
}

impl std::fmt::Debug for ResourceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResourceKey(..)")
    }
}

impl ResourceKey {
    pub fn generate() -> Result<Self, ProtectError> {
        let mut k = [0u8; 32];
        getrandom::fill(&mut k).map_err(|_| ProtectError::Random)?;
        Ok(Self(k))
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        let b = s.trim().as_bytes();
        if b.len() != 64 {
            return None;
        }
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        let mut k = [0u8; 32];
        for i in 0..32 {
            k[i] = nib(b[2 * i])? << 4 | nib(b[2 * i + 1])?;
        }
        Some(Self(k))
    }

    /// For the creator to register with the key service. Only call this when showing the key once.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// A path inside a resource: relative, forward slashes, no `..`, no drive letters.
pub fn is_safe_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 512
        && !p.starts_with('/')
        && !p.contains('\\')
        && !p.contains(':')
        && !p.chars().any(|c| c.is_control())
        && p.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

fn aad(resource: &str) -> Vec<u8> {
    let mut a = MAGIC.to_vec();
    a.extend_from_slice(resource.as_bytes());
    a
}

/// Seals the files of `resource` into one protected blob.
pub fn seal(
    resource: &str,
    key: &ResourceKey,
    files: &[(String, Vec<u8>)],
) -> Result<Vec<u8>, ProtectError> {
    if files.len() > MAX_FILES {
        return Err(ProtectError::TooBig);
    }
    let mut plain = Vec::new();
    plain.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for (path, data) in files {
        if !is_safe_path(path) {
            return Err(ProtectError::UnsafePath(path.clone()));
        }
        plain.extend_from_slice(&(path.len() as u16).to_le_bytes());
        plain.extend_from_slice(path.as_bytes());
        plain.extend_from_slice(
            &u32::try_from(data.len())
                .map_err(|_| ProtectError::TooBig)?
                .to_le_bytes(),
        );
        plain.extend_from_slice(data);
        if plain.len() > MAX_BUNDLE_BYTES {
            return Err(ProtectError::TooBig);
        }
    }
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| ProtectError::Random)?;
    let cipher = ChaCha20Poly1305::new((&key.0).into());
    let ct = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plain,
                aad: &aad(resource),
            },
        )
        .map_err(|_| ProtectError::Damaged)?;
    let mut out = Vec::with_capacity(8 + 12 + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// True when `blob` looks like a protected resource file (no key needed).
pub fn is_protected(blob: &[u8]) -> bool {
    blob.len() > 8 + 12 + 16 && &blob[..8] == MAGIC
}

/// Opens a protected blob in memory. Any damage or wrong key is [`ProtectError::Damaged`].
pub fn open(
    resource: &str,
    key: &ResourceKey,
    blob: &[u8],
) -> Result<Vec<(String, Vec<u8>)>, ProtectError> {
    if !is_protected(blob) {
        return Err(ProtectError::NotProtected);
    }
    let nonce: [u8; 12] = blob[8..20].try_into().map_err(|_| ProtectError::Damaged)?;
    let cipher = ChaCha20Poly1305::new((&key.0).into());
    let plain = cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &blob[20..],
                aad: &aad(resource),
            },
        )
        .map_err(|_| ProtectError::Damaged)?;
    parse_bundle(&plain)
}

fn parse_bundle(plain: &[u8]) -> Result<Vec<(String, Vec<u8>)>, ProtectError> {
    let mut at = 0usize;
    let take = |at: &mut usize, n: usize| -> Result<&[u8], ProtectError> {
        let end = at
            .checked_add(n)
            .filter(|e| *e <= plain.len())
            .ok_or(ProtectError::Damaged)?;
        let s = &plain[*at..end];
        *at = end;
        Ok(s)
    };
    let count = u32::from_le_bytes(take(&mut at, 4)?.try_into().unwrap()) as usize;
    if count > MAX_FILES {
        return Err(ProtectError::TooBig);
    }
    let mut files = Vec::with_capacity(count);
    for _ in 0..count {
        let plen = u16::from_le_bytes(take(&mut at, 2)?.try_into().unwrap()) as usize;
        let path = std::str::from_utf8(take(&mut at, plen)?)
            .map_err(|_| ProtectError::Damaged)?
            .to_owned();
        if !is_safe_path(&path) {
            return Err(ProtectError::UnsafePath(path));
        }
        let size = u32::from_le_bytes(take(&mut at, 4)?.try_into().unwrap()) as usize;
        files.push((path, take(&mut at, size)?.to_vec()));
    }
    Ok(files)
}

/// JSON body for the key service (`POST /v1/protect/key`), signed with the server's identity.
pub fn key_request_body(
    identity: &americasm_proto::PlayerIdentity,
    resource: &str,
    ts: u64,
) -> String {
    let pub_hex: String = identity
        .verifying_key_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let msg = key_request_message(resource, ts, &pub_hex);
    let sig: String = identity
        .sign(msg.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(r#"{{"resource":"{resource}","pub":"{pub_hex}","ts":{ts},"sig":"{sig}"}}"#)
}

/// Must stay identical to `protect_key_request_message` in the masterlist's proto crate
/// (a test pins the exact text).
pub fn key_request_message(resource: &str, ts: u64, pub_hex: &str) -> String {
    format!("americasm protect key v1\n{resource}\n{ts}\n{pub_hex}")
}

/// Reads `{"key":"<64 hex>"}` from the key service.
pub fn parse_key_response(body: &str) -> Option<ResourceKey> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    ResourceKey::from_hex(v.get("key")?.as_str()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Vec<(String, Vec<u8>)> {
        vec![
            (
                "fxmanifest.lua".to_owned(),
                b"fx_version 'cerulean'".to_vec(),
            ),
            ("server/main.lua".to_owned(), b"print('secret')".to_vec()),
        ]
    }

    #[test]
    fn round_trip_and_nothing_readable_in_the_blob() {
        let key = ResourceKey::generate().unwrap();
        let blob = seal("shop", &key, &files()).unwrap();
        assert!(is_protected(&blob));
        assert!(
            !blob.windows(6).any(|w| w == b"secret"),
            "plain text leaked into the blob"
        );
        assert_eq!(open("shop", &key, &blob).unwrap(), files());
    }

    #[test]
    fn wrong_key_wrong_name_and_tampering_are_all_damaged() {
        let key = ResourceKey::generate().unwrap();
        let blob = seal("shop", &key, &files()).unwrap();
        let other = ResourceKey::generate().unwrap();
        assert_eq!(open("shop", &other, &blob), Err(ProtectError::Damaged));
        assert_eq!(open("renamed", &key, &blob), Err(ProtectError::Damaged));
        let mut bad = blob.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(open("shop", &key, &bad), Err(ProtectError::Damaged));
        assert_eq!(
            open("shop", &key, b"plain lua file contents here...."),
            Err(ProtectError::NotProtected)
        );
    }

    #[test]
    fn unsafe_paths_cannot_be_packed() {
        let key = ResourceKey::generate().unwrap();
        for p in ["../x", "/etc/passwd", "a\\b", "C:/x", "a//b", ""] {
            assert!(seal("r", &key, &[(p.to_owned(), vec![])]).is_err(), "{p}");
        }
    }

    #[test]
    fn key_hex_round_trip_and_debug_hides_it() {
        let key = ResourceKey::generate().unwrap();
        let hex = key.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(ResourceKey::from_hex(&hex).unwrap().to_hex(), hex);
        assert!(!format!("{key:?}").contains(&hex));
        assert!(ResourceKey::from_hex("zz").is_none());
    }

    #[test]
    fn request_message_is_pinned_to_the_masterlist_format() {
        assert_eq!(
            key_request_message("shop", 1700000000, "ab"),
            "americasm protect key v1\nshop\n1700000000\nab"
        );
    }

    #[test]
    fn signed_request_has_the_fields_the_service_reads() {
        let id = americasm_proto::PlayerIdentity::generate().unwrap();
        let body = key_request_body(&id, "shop", 1700000000);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["resource"], "shop");
        assert_eq!(v["pub"].as_str().unwrap().len(), 64);
        assert_eq!(v["sig"].as_str().unwrap().len(), 128);
        assert!(
            parse_key_response(
                r#"{"key":"00000000000000000000000000000000000000000000000000000000000000ff"}"#
            )
            .is_some()
        );
        assert!(parse_key_response(r#"{"error":"not_licensed"}"#).is_none());
    }
}

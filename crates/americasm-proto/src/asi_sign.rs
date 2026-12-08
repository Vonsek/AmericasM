//! Detached Ed25519 + BLAKE3 release signing and verification for `.asi` binaries.
//!
//! Uses a domain-separated, length-prefixed canonical transcript:
//! `"AMERICASM-ASI-RELEASE-V1\0" || len(version)_u32_le || version || len(filename)_u32_le || filename || blake3(bytes)[32]`
//! signed deterministically with Ed25519 (`ed25519-dalek`) and strictly verified via
//! [`crate::identity::verify_ed25519_strict`] to reject tampered binaries, substituted filenames or
//! versions, mismatched signer keys, and malleable signatures.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::crypto::{decode_ed25519_pubkey_hex, encode_ed25519_pubkey_hex};
use crate::identity::{PlayerIdentity, verify_ed25519_strict};

/// Domain separator prefix for `.asi` release signing transcripts.
pub const ASI_RELEASE_DOMAIN: &[u8] = b"AMERICASM-ASI-RELEASE-V1\0";

/// Maximum allowed length for a release `version` string.
pub const MAX_ASI_VERSION_LEN: usize = 64;

/// Maximum allowed length for a release `filename` basename.
pub const MAX_ASI_FILENAME_LEN: usize = 128;

/// Maximum sidecar JSON file size read from disk (`8 KiB`).
pub const MAX_ASI_SIDECAR_BYTES: usize = 8 * 1024;

/// Errors returned while signing, serializing, loading, or verifying an `.asi` release signature.
#[derive(Debug, Error)]
pub enum AsiSignError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid release version string: {0}")]
    InvalidVersion(String),
    #[error("invalid release filename: {0}")]
    InvalidFilename(String),
    #[error("malformed signature sidecar JSON: {0}")]
    MalformedJson(String),
    #[error("sidecar JSON exceeds maximum size of {MAX_ASI_SIDECAR_BYTES} bytes")]
    SidecarTooLarge,
    #[error("invalid hex encoding in field '{field}' (expected {expected_hex_len} hex chars)")]
    InvalidHexField {
        field: &'static str,
        expected_hex_len: usize,
    },
    #[error("filename mismatch: expected '{expected}', sidecar declares '{declared}'")]
    FilenameMismatch { expected: String, declared: String },
    #[error("version mismatch: expected '{expected}', sidecar declares '{declared}'")]
    VersionMismatch { expected: String, declared: String },
    #[error("signer public key mismatch: expected {expected}, sidecar declares {declared}")]
    SignerKeyMismatch { expected: String, declared: String },
    #[error(
        "BLAKE3 digest mismatch (binary tampered or corrupted): expected {expected}, computed {computed}"
    )]
    DigestMismatch { expected: String, computed: String },
    #[error("Ed25519 release signature verification failed")]
    InvalidSignature,
}

/// Detached Ed25519 + BLAKE3 release signature sidecar (`americasm.asi.sig.json`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AsiReleaseSignature {
    pub version: String,
    pub filename: String,
    pub blake3_hex: String,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
}

impl AsiReleaseSignature {
    /// Returns the default sidecar path for `file_path` (e.g., `americasm.asi` -> `americasm.asi.sig.json`).
    pub fn default_sidecar_path(file_path: &Path) -> PathBuf {
        let mut os = file_path.as_os_str().to_os_string();
        os.push(".sig.json");
        PathBuf::from(os)
    }

    /// Serializes this release signature into deterministic, pretty-printed JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(384);
        out.push_str("{\n");
        append_json_kv(&mut out, "version", &self.version, true);
        append_json_kv(&mut out, "filename", &self.filename, true);
        append_json_kv(&mut out, "blake3_hex", &self.blake3_hex, true);
        append_json_kv(&mut out, "signer_pubkey_hex", &self.signer_pubkey_hex, true);
        append_json_kv(&mut out, "signature_hex", &self.signature_hex, false);
        out.push_str("}\n");
        out
    }

    /// Parses and strictly validates a detached signature sidecar JSON string.
    pub fn from_json(raw: &str) -> Result<Self, AsiSignError> {
        if raw.len() > MAX_ASI_SIDECAR_BYTES {
            return Err(AsiSignError::SidecarTooLarge);
        }
        let fields = parse_flat_json_object(raw)?;
        let take_req = |key: &'static str| -> Result<String, AsiSignError> {
            fields.get(key).cloned().ok_or_else(|| {
                AsiSignError::MalformedJson(format!("missing required field '{key}'"))
            })
        };

        let version = take_req("version")?;
        let filename = take_req("filename")?;
        let blake3_hex = take_req("blake3_hex")?;
        let signer_pubkey_hex = take_req("signer_pubkey_hex")?;
        let signature_hex = take_req("signature_hex")?;
        if fields.len() != 5 {
            return Err(AsiSignError::MalformedJson(
                "unexpected unknown field in sidecar JSON".to_owned(),
            ));
        }

        validate_version(&version)?;
        validate_filename(&filename)?;
        let _ = decode_hex_array::<32>(&blake3_hex, "blake3_hex")?;
        let _ = decode_hex_array::<32>(&signer_pubkey_hex, "signer_pubkey_hex")?;
        let _ = decode_hex_array::<64>(&signature_hex, "signature_hex")?;

        Ok(Self {
            version,
            filename,
            blake3_hex: blake3_hex.to_ascii_lowercase(),
            signer_pubkey_hex: signer_pubkey_hex.to_ascii_lowercase(),
            signature_hex: signature_hex.to_ascii_lowercase(),
        })
    }

    /// Atomically writes this signature sidecar as JSON to `path`.
    pub fn save_json(&self, path: &Path) -> Result<(), AsiSignError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = self.to_json();
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);
        fs::write(&tmp_path, &json)?;
        if fs::rename(&tmp_path, path).is_err() {
            fs::write(path, &json)?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }

    /// Loads and parses a signature sidecar JSON file from `path` using a single bounded
    /// file descriptor read (zero `metadata()`/`read()` TOCTOU window).
    pub fn load_json(path: &Path) -> Result<Self, AsiSignError> {
        let file = File::open(path)?;
        let mut buf = Vec::new();
        file.take((MAX_ASI_SIDECAR_BYTES as u64) + 1)
            .read_to_end(&mut buf)?;
        if buf.len() > MAX_ASI_SIDECAR_BYTES {
            return Err(AsiSignError::SidecarTooLarge);
        }
        let raw = std::str::from_utf8(&buf)
            .map_err(|_| AsiSignError::MalformedJson("sidecar is not valid UTF-8".to_owned()))?;
        Self::from_json(raw)
    }
}

/// Computes the canonical, domain-separated Ed25519 signing transcript for an `.asi` release.
pub fn asi_release_transcript(version: &str, filename: &str, blake3_digest: &[u8; 32]) -> Vec<u8> {
    let cap = ASI_RELEASE_DOMAIN.len() + 4 + version.len() + 4 + filename.len() + 32;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(ASI_RELEASE_DOMAIN);
    out.extend_from_slice(&(version.len() as u32).to_le_bytes());
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(&(filename.len() as u32).to_le_bytes());
    out.extend_from_slice(filename.as_bytes());
    out.extend_from_slice(blake3_digest);
    out
}

/// Deterministically signs `bytes` with Ed25519 + BLAKE3 under [`ASI_RELEASE_DOMAIN`].
pub fn sign_asi_bytes(
    bytes: &[u8],
    filename: &str,
    version: &str,
    signer: &PlayerIdentity,
) -> Result<AsiReleaseSignature, AsiSignError> {
    let digest = blake3::hash(bytes);
    sign_asi_digest(digest.as_bytes(), filename, version, signer)
}

/// Streams a file from disk, computes its BLAKE3 digest, and produces a signed [`AsiReleaseSignature`].
pub fn sign_asi_file(
    file_path: &Path,
    version: &str,
    signer: &PlayerIdentity,
) -> Result<AsiReleaseSignature, AsiSignError> {
    let filename = extract_safe_filename(file_path)?;
    let digest = hash_file_blake3(file_path)?;
    sign_asi_digest(&digest, &filename, version, signer)
}

/// Verifies `bytes` against `sig`, `expected_filename`, optional `expected_version`, and
/// `expected_pubkey`.
///
/// Rejects tampered payload bytes, wrong filename or version, mismatched signer public key,
/// malformed hex fields, or invalid/malleable Ed25519 signatures.
pub fn verify_asi_bytes(
    bytes: &[u8],
    expected_filename: &str,
    expected_version: Option<&str>,
    sig: &AsiReleaseSignature,
    expected_pubkey: &[u8; 32],
) -> Result<(), AsiSignError> {
    let digest = blake3::hash(bytes);
    verify_asi_digest(
        digest.as_bytes(),
        expected_filename,
        expected_version,
        sig,
        expected_pubkey,
    )
}

/// Verifies `file_path` against its detached JSON sidecar (`sidecar_path`, defaulting to
/// `<file_path>.sig.json`), optional `expected_version`, and `expected_pubkey`.
///
/// Returns the verified [`AsiReleaseSignature`] on success.
pub fn verify_asi_file_with_sidecar(
    file_path: &Path,
    sidecar_path: Option<&Path>,
    expected_version: Option<&str>,
    expected_pubkey: &[u8; 32],
) -> Result<AsiReleaseSignature, AsiSignError> {
    let filename = extract_safe_filename(file_path)?;
    let sidecar = sidecar_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| AsiReleaseSignature::default_sidecar_path(file_path));
    let sig = AsiReleaseSignature::load_json(&sidecar)?;
    let digest = hash_file_blake3(file_path)?;
    verify_asi_digest(&digest, &filename, expected_version, &sig, expected_pubkey)?;
    Ok(sig)
}

fn sign_asi_digest(
    digest: &[u8; 32],
    filename: &str,
    version: &str,
    signer: &PlayerIdentity,
) -> Result<AsiReleaseSignature, AsiSignError> {
    validate_version(version)?;
    validate_filename(filename)?;
    let transcript = asi_release_transcript(version, filename, digest);
    let sig_bytes = signer.sign(&transcript);
    let pubkey_bytes = signer.verifying_key_bytes();
    Ok(AsiReleaseSignature {
        version: version.to_owned(),
        filename: filename.to_owned(),
        blake3_hex: encode_hex_lower(digest),
        signer_pubkey_hex: encode_ed25519_pubkey_hex(&pubkey_bytes),
        signature_hex: encode_hex_lower(&sig_bytes),
    })
}

fn verify_asi_digest(
    computed_digest: &[u8; 32],
    expected_filename: &str,
    expected_version: Option<&str>,
    sig: &AsiReleaseSignature,
    expected_pubkey: &[u8; 32],
) -> Result<(), AsiSignError> {
    validate_filename(expected_filename)?;
    validate_filename(&sig.filename)?;
    validate_version(&sig.version)?;

    if sig.filename != expected_filename {
        return Err(AsiSignError::FilenameMismatch {
            expected: expected_filename.to_owned(),
            declared: sig.filename.clone(),
        });
    }
    if let Some(exp_ver) = expected_version {
        validate_version(exp_ver)?;
        if sig.version != exp_ver {
            return Err(AsiSignError::VersionMismatch {
                expected: exp_ver.to_owned(),
                declared: sig.version.clone(),
            });
        }
    }

    let declared_pubkey =
        decode_ed25519_pubkey_hex(&sig.signer_pubkey_hex).ok_or(AsiSignError::InvalidHexField {
            field: "signer_pubkey_hex",
            expected_hex_len: 64,
        })?;
    if blake3::Hash::from_bytes(declared_pubkey) != blake3::Hash::from_bytes(*expected_pubkey) {
        return Err(AsiSignError::SignerKeyMismatch {
            expected: encode_ed25519_pubkey_hex(expected_pubkey),
            declared: encode_ed25519_pubkey_hex(&declared_pubkey),
        });
    }

    let declared_digest = decode_hex_array::<32>(&sig.blake3_hex, "blake3_hex")?;
    if blake3::Hash::from_bytes(declared_digest) != blake3::Hash::from_bytes(*computed_digest) {
        return Err(AsiSignError::DigestMismatch {
            expected: encode_hex_lower(&declared_digest),
            computed: encode_hex_lower(computed_digest),
        });
    }

    let sig_bytes = decode_hex_array::<64>(&sig.signature_hex, "signature_hex")?;
    let transcript = asi_release_transcript(&sig.version, &sig.filename, computed_digest);
    if !verify_ed25519_strict(expected_pubkey, &transcript, &sig_bytes) {
        return Err(AsiSignError::InvalidSignature);
    }
    Ok(())
}

fn hash_file_blake3(path: &Path) -> Result<[u8; 32], io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn extract_safe_filename(path: &Path) -> Result<String, AsiSignError> {
    let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
        AsiSignError::InvalidFilename("path has no valid UTF-8 filename".to_owned())
    })?;
    validate_filename(name)?;
    Ok(name.to_owned())
}

fn validate_version(version: &str) -> Result<(), AsiSignError> {
    if version.is_empty() || version.len() > MAX_ASI_VERSION_LEN {
        return Err(AsiSignError::InvalidVersion(format!(
            "length must be 1..={MAX_ASI_VERSION_LEN}"
        )));
    }
    if !version.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(AsiSignError::InvalidVersion(
            "version must contain printable ASCII characters without whitespace".to_owned(),
        ));
    }
    Ok(())
}

fn validate_filename(filename: &str) -> Result<(), AsiSignError> {
    if filename.is_empty() || filename.len() > MAX_ASI_FILENAME_LEN {
        return Err(AsiSignError::InvalidFilename(format!(
            "length must be 1..={MAX_ASI_FILENAME_LEN}"
        )));
    }
    if filename == "." || filename == ".." || filename.contains("..") {
        return Err(AsiSignError::InvalidFilename(
            "filename must not contain path traversal segments".to_owned(),
        ));
    }
    if !filename
        .bytes()
        .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'/' | b'\\' | b':'))
    {
        return Err(AsiSignError::InvalidFilename(
            "filename must be a printable ASCII basename without path separators".to_owned(),
        ));
    }
    Ok(())
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_array<const N: usize>(
    raw: &str,
    field: &'static str,
) -> Result<[u8; N], AsiSignError> {
    let expected_hex_len = N * 2;
    if raw.len() != expected_hex_len {
        return Err(AsiSignError::InvalidHexField {
            field,
            expected_hex_len,
        });
    }
    let bytes = raw.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = from_hex_digit(bytes[i * 2]).ok_or(AsiSignError::InvalidHexField {
            field,
            expected_hex_len,
        })?;
        let lo = from_hex_digit(bytes[i * 2 + 1]).ok_or(AsiSignError::InvalidHexField {
            field,
            expected_hex_len,
        })?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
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

fn append_json_kv(out: &mut String, key: &str, val: &str, trailing_comma: bool) {
    out.push_str("  \"");
    push_json_escaped(out, key);
    out.push_str("\": \"");
    push_json_escaped(out, val);
    out.push('"');
    if trailing_comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_json_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
}

/// Strictly parses a flat JSON object (`{"k": "v", ...}`) with no duplicate keys or trailing junk.
fn parse_flat_json_object(raw: &str) -> Result<BTreeMap<String, String>, AsiSignError> {
    let bytes = raw.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i).copied() != Some(b'{') {
        return Err(AsiSignError::MalformedJson("expected '{'".to_owned()));
    }
    i = skip_ws(bytes, i + 1);
    let mut map = BTreeMap::new();
    if bytes.get(i).copied() == Some(b'}') {
        i = skip_ws(bytes, i + 1);
        if i != bytes.len() {
            return Err(AsiSignError::MalformedJson(
                "unexpected trailing bytes after '}'".to_owned(),
            ));
        }
        return Ok(map);
    }

    loop {
        let (key, next_i) = parse_json_str(raw, i)?;
        i = skip_ws(bytes, next_i);
        if bytes.get(i).copied() != Some(b':') {
            return Err(AsiSignError::MalformedJson(
                "expected ':' after key".to_owned(),
            ));
        }
        i = skip_ws(bytes, i + 1);
        let (val, next_i) = parse_json_str(raw, i)?;
        if map.insert(key.clone(), val).is_some() {
            return Err(AsiSignError::MalformedJson(format!(
                "duplicate JSON key '{key}'"
            )));
        }
        i = skip_ws(bytes, next_i);
        match bytes.get(i).copied() {
            Some(b',') => {
                i = skip_ws(bytes, i + 1);
            }
            Some(b'}') => {
                i = skip_ws(bytes, i + 1);
                if i != bytes.len() {
                    return Err(AsiSignError::MalformedJson(
                        "unexpected trailing bytes after '}'".to_owned(),
                    ));
                }
                return Ok(map);
            }
            _ => {
                return Err(AsiSignError::MalformedJson(
                    "expected ',' or '}'".to_owned(),
                ));
            }
        }
    }
}

#[inline]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn parse_json_str(s: &str, start: usize) -> Result<(String, usize), AsiSignError> {
    let bytes = s.as_bytes();
    if bytes.get(start).copied() != Some(b'"') {
        return Err(AsiSignError::MalformedJson(
            "expected JSON string".to_owned(),
        ));
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i).ok_or_else(|| {
                AsiSignError::MalformedJson("truncated escape sequence".to_owned())
            })?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                _ => {
                    return Err(AsiSignError::MalformedJson(format!(
                        "unsupported escape '\\{}'",
                        esc as char
                    )));
                }
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            return Ok((out, i + 1));
        }
        if b < 0x20 {
            return Err(AsiSignError::MalformedJson(
                "unescaped control character in JSON string".to_owned(),
            ));
        }
        let ch = s
            .get(i..)
            .and_then(|tail| tail.chars().next())
            .ok_or_else(|| AsiSignError::MalformedJson("invalid UTF-8".to_owned()))?;
        out.push(ch);
        i += ch.len_utf8();
    }
    Err(AsiSignError::MalformedJson(
        "unterminated JSON string".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_signer(seed_byte: u8) -> PlayerIdentity {
        PlayerIdentity::from_secret_bytes([seed_byte; 32])
    }

    #[test]
    fn sign_and_verify_bytes_round_trip_and_json_serde() {
        let signer = test_signer(0x42);
        let pubkey = signer.verifying_key_bytes();
        let payload = b"MZ\x90\x00synthetic-asi-release-binary-payload-v1";

        let sig = sign_asi_bytes(payload, "americasm.asi", "1.2.6-rc.1", &signer)
            .expect("sign valid release bytes");
        assert_eq!(sig.version, "1.2.6-rc.1");
        assert_eq!(sig.filename, "americasm.asi");
        assert_eq!(sig.blake3_hex.len(), 64);
        assert_eq!(sig.signer_pubkey_hex.len(), 64);
        assert_eq!(sig.signature_hex.len(), 128);

        // Deterministic Ed25519 signing produces byte-identical sidecar JSON.
        let sig2 = sign_asi_bytes(payload, "americasm.asi", "1.2.6-rc.1", &signer).unwrap();
        assert_eq!(sig, sig2);

        // JSON round-trip preserves every field strictly.
        let json = sig.to_json();
        let parsed = AsiReleaseSignature::from_json(&json).expect("parse sidecar JSON");
        assert_eq!(parsed, sig);

        verify_asi_bytes(
            payload,
            "americasm.asi",
            Some("1.2.6-rc.1"),
            &parsed,
            &pubkey,
        )
        .expect("valid signature verifies");
        verify_asi_bytes(payload, "americasm.asi", None, &parsed, &pubkey)
            .expect("valid signature verifies without explicit version pin");
    }

    #[test]
    fn rejects_single_bit_payload_and_signature_tamper() {
        let signer = test_signer(0x11);
        let pubkey = signer.verifying_key_bytes();
        let payload = b"MZ\x90\x00release-image-contents-for-tamper-test";
        let sig = sign_asi_bytes(payload, "americasm.asi", "1.0.0", &signer).unwrap();

        // Flip 1 single bit in payload -> MUST fail with DigestMismatch.
        let mut tampered_payload = payload.to_vec();
        tampered_payload[17] ^= 0x01;
        let err = verify_asi_bytes(
            &tampered_payload,
            "americasm.asi",
            Some("1.0.0"),
            &sig,
            &pubkey,
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::DigestMismatch { .. }));

        // Even if an attacker recomputes blake3_hex for tampered payload without private key -> InvalidSignature!
        let mut recomputed = sig.clone();
        recomputed.blake3_hex = encode_hex_lower(blake3::hash(&tampered_payload).as_bytes());
        let err = verify_asi_bytes(
            &tampered_payload,
            "americasm.asi",
            Some("1.0.0"),
            &recomputed,
            &pubkey,
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::InvalidSignature));

        // Flip 1 nibble in signature_hex -> InvalidSignature!
        let mut tampered_sig = sig;
        let last = tampered_sig.signature_hex.pop().unwrap();
        tampered_sig
            .signature_hex
            .push(if last == '0' { '1' } else { '0' });
        let err = verify_asi_bytes(
            payload,
            "americasm.asi",
            Some("1.0.0"),
            &tampered_sig,
            &pubkey,
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::InvalidSignature));
    }

    #[test]
    fn rejects_wrong_pubkey_filename_and_version_substitution() {
        let signer = test_signer(0x22);
        let other = test_signer(0x33);
        let payload = b"release-bytes";
        let sig = sign_asi_bytes(payload, "americasm.asi", "2.0.0", &signer).unwrap();

        // 1. Wrong expected pubkey rejected with SignerKeyMismatch.
        let err = verify_asi_bytes(
            payload,
            "americasm.asi",
            Some("2.0.0"),
            &sig,
            &other.verifying_key_bytes(),
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::SignerKeyMismatch { .. }));

        // 2. Swapping signer_pubkey_hex to attacker key without valid sig fails with InvalidSignature.
        let mut forged_pk = sig.clone();
        forged_pk.signer_pubkey_hex = encode_ed25519_pubkey_hex(&other.verifying_key_bytes());
        let err = verify_asi_bytes(
            payload,
            "americasm.asi",
            Some("2.0.0"),
            &forged_pk,
            &other.verifying_key_bytes(),
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::InvalidSignature));

        // 3. Filename substitution rejected (both mismatch & edited sidecar).
        let err = verify_asi_bytes(
            payload,
            "other.asi",
            Some("2.0.0"),
            &sig,
            &signer.verifying_key_bytes(),
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::FilenameMismatch { .. }));

        let mut renamed_sig = sig.clone();
        renamed_sig.filename = "other.asi".to_owned();
        let err = verify_asi_bytes(
            payload,
            "other.asi",
            Some("2.0.0"),
            &renamed_sig,
            &signer.verifying_key_bytes(),
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::InvalidSignature));

        // 4. Version substitution rejected (both mismatch & edited sidecar).
        let err = verify_asi_bytes(
            payload,
            "americasm.asi",
            Some("2.0.1"),
            &sig,
            &signer.verifying_key_bytes(),
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::VersionMismatch { .. }));

        let mut bumped_sig = sig;
        bumped_sig.version = "2.0.1".to_owned();
        let err = verify_asi_bytes(
            payload,
            "americasm.asi",
            Some("2.0.1"),
            &bumped_sig,
            &signer.verifying_key_bytes(),
        )
        .unwrap_err();
        assert!(matches!(err, AsiSignError::InvalidSignature));

        // 5. Path traversal filenames rejected at sign time.
        assert!(matches!(
            sign_asi_bytes(payload, "../americasm.asi", "2.0.0", &signer),
            Err(AsiSignError::InvalidFilename(_))
        ));
        assert!(matches!(
            sign_asi_bytes(payload, "sub\\americasm.asi", "2.0.0", &signer),
            Err(AsiSignError::InvalidFilename(_))
        ));
    }

    #[test]
    fn verify_asi_file_with_sidecar_round_trip_and_tamper() {
        let dir = std::env::temp_dir().join(format!(
            "cta-asi-sign-test-{}-{}",
            std::process::id(),
            crate::crypto::generate_random_8().unwrap()[0]
        ));
        fs::create_dir_all(&dir).unwrap();
        let asi_path = dir.join("americasm.asi");
        let sidecar_path = AsiReleaseSignature::default_sidecar_path(&asi_path);
        assert_eq!(
            sidecar_path.file_name().unwrap().to_str().unwrap(),
            "americasm.asi.sig.json"
        );

        let payload = b"MZ\x90\x00file-sidecar-verification-payload";
        fs::write(&asi_path, payload).unwrap();

        let signer = test_signer(0x77);
        let pubkey = signer.verifying_key_bytes();
        let sig = sign_asi_file(&asi_path, "1.3.0", &signer).unwrap();
        sig.save_json(&sidecar_path).unwrap();

        // Default sidecar lookup succeeds.
        let verified =
            verify_asi_file_with_sidecar(&asi_path, None, Some("1.3.0"), &pubkey).unwrap();
        assert_eq!(verified, sig);

        // Tamper 1 byte on disk -> rejected cleanly.
        let mut modified = payload.to_vec();
        modified[0] ^= 0x80;
        fs::write(&asi_path, &modified).unwrap();
        let err =
            verify_asi_file_with_sidecar(&asi_path, Some(&sidecar_path), Some("1.3.0"), &pubkey)
                .unwrap_err();
        assert!(matches!(err, AsiSignError::DigestMismatch { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_malformed_or_duplicate_key_sidecar_json() {
        assert!(matches!(
            AsiReleaseSignature::from_json("not json"),
            Err(AsiSignError::MalformedJson(_))
        ));
        let dup = r#"{"version":"1.0","version":"2.0","filename":"a.asi","blake3_hex":"00","signer_pubkey_hex":"00","signature_hex":"00"}"#;
        assert!(matches!(
            AsiReleaseSignature::from_json(dup),
            Err(AsiSignError::MalformedJson(_))
        ));
        let signer = test_signer(0x55);
        let sig = sign_asi_bytes(b"ok", "a.asi", "1.0", &signer).unwrap();
        let extra = format!(
            "{{\"extra\":\"smuggled\",{}",
            sig.to_json().trim_start_matches('{')
        );
        assert!(matches!(
            AsiReleaseSignature::from_json(&extra),
            Err(AsiSignError::MalformedJson(_))
        ));
    }

    #[test]
    fn load_json_rejects_oversized_file_via_bounded_read() {
        let path = std::env::temp_dir().join(format!(
            "cta_asi_sign_oversized_{}.sig.json",
            std::process::id()
        ));
        let oversized = vec![b' '; MAX_ASI_SIDECAR_BYTES + 128];
        fs::write(&path, &oversized).expect("write oversized sidecar");
        let err = AsiReleaseSignature::load_json(&path).unwrap_err();
        assert!(matches!(err, AsiSignError::SidecarTooLarge));
        let _ = fs::remove_file(&path);
    }
}

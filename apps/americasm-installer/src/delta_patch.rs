//! Pure-Rust Ed25519 + BLAKE3 verified binary delta patcher (`AMDPATCH1`).
//!
//! Security & reliability guarantees:
//! - `#![deny(unsafe_code)]` and zero heavy external dependencies.
//! - Verifies **Ed25519 signature** over the canonical domain-separated transcript BEFORE
//!   executing any patch operations.
//! - Verifies **pre-hash BLAKE3** of the existing file AND **post-hash BLAKE3** + exact byte
//!   length of the patched output BEFORE atomic file replacement.
//! - Fails closed on any magic, version, signature, bounds, pre-hash, or post-hash mismatch.
//! - Refuses symlinks/reparse points and NEVER touches singleplayer `<target>/data/`.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use americasm_proto::{PlayerIdentity, decode_ed25519_pubkey_hex, verify_ed25519_strict};
use thiserror::Error;

use crate::{MAX_ASI_BYTES, atomic_write, ensure_outside_sp_data, is_symlink_or_reparse_point};

/// 9-byte binary magic prefix for verified AmericasM delta patches.
pub const AMDPATCH_MAGIC: [u8; 9] = *b"AMDPATCH1";

/// Current `AMDPATCH1` format version.
pub const AMDPATCH_VERSION: u8 = 1;

/// Fixed header length before op stream (`magic(9) + ver(1) + pre(32) + post(32) + post_size(8) + op_count(4)`).
pub const AMDPATCH_HEADER_LEN: usize = 9 + 1 + 32 + 32 + 8 + 4;

/// Ed25519 signature trailer length (64 bytes).
pub const AMDPATCH_SIG_LEN: usize = 64;

/// Maximum operations allowed in a single delta patch (DoS cap).
pub const MAX_DELTA_OPS: u32 = 250_000;

/// Chunk size used by the pure-Rust delta generator for block-copy matching.
const DELTA_CHUNK_SIZE: usize = 64;

const OP_COPY: u8 = 0x01;
const OP_LITERAL: u8 = 0x02;

/// Errors returned by `AMDPATCH1` delta creation, verification, or application.
#[derive(Debug, Error)]
pub enum DeltaPatchError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid AMDPATCH1 magic header")]
    BadMagic,
    #[error("unsupported AMDPATCH1 version {0}")]
    UnsupportedVersion(u8),
    #[error("truncated AMDPATCH1 patch buffer")]
    Truncated,
    #[error("invalid Ed25519 public key hex")]
    InvalidPublicKey,
    #[error("Ed25519 delta patch signature verification failed")]
    InvalidSignature,
    #[error("source file BLAKE3 pre-hash mismatch (expected {expected}, got {actual})")]
    PreHashMismatch { expected: String, actual: String },
    #[error("patched output BLAKE3 post-hash mismatch (expected {expected}, got {actual})")]
    PostHashMismatch { expected: String, actual: String },
    #[error("patched output size mismatch (expected {expected} bytes, got {actual})")]
    PostSizeMismatch { expected: u64, actual: u64 },
    #[error("patch output size {0} exceeds maximum allowed {MAX_ASI_BYTES} bytes")]
    OutputTooLarge(u64),
    #[error("patch op count {0} exceeds maximum {MAX_DELTA_OPS}")]
    TooManyOps(u32),
    #[error("unknown delta opcode 0x{0:02x}")]
    UnknownOpcode(u8),
    #[error("copy operation out of source bounds (offset={offset}, len={len}, src_len={src_len})")]
    CopyOutOfBounds {
        offset: u64,
        len: u32,
        src_len: usize,
    },
    #[error("unexpected trailing bytes in delta op stream")]
    TrailingOpBytes,
    #[error("refusing unsafe target path '{0}'")]
    UnsafePath(String),
}

/// Summary of an atomically applied `AMDPATCH1` delta update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeltaPatchReport {
    pub target_path: PathBuf,
    pub pre_blake3_hex: String,
    pub post_blake3_hex: String,
    pub old_bytes: usize,
    pub new_bytes: usize,
    pub patch_bytes: usize,
    pub op_count: u32,
}

#[derive(Clone, Debug)]
enum DeltaOp {
    Copy { src_offset: u64, len: u32 },
    Literal(Vec<u8>),
}

/// Builds the canonical domain-separated signing transcript for an `AMDPATCH1` body.
fn patch_signing_transcript(body: &[u8]) -> Vec<u8> {
    let digest = blake3::hash(body);
    let mut msg = Vec::with_capacity(AMDPATCH_MAGIC.len() + 1 + 32);
    msg.extend_from_slice(&AMDPATCH_MAGIC);
    msg.push(0);
    msg.extend_from_slice(digest.as_bytes());
    msg
}

/// Generates a signed `AMDPATCH1` binary delta transforming `old_bytes` into `new_bytes`.
pub fn create_delta_patch(
    old_bytes: &[u8],
    new_bytes: &[u8],
    signer: &PlayerIdentity,
) -> Result<Vec<u8>, DeltaPatchError> {
    if new_bytes.len() as u64 > MAX_ASI_BYTES {
        return Err(DeltaPatchError::OutputTooLarge(new_bytes.len() as u64));
    }

    // Index non-overlapping 64-byte chunks of `old_bytes` by their 64-bit hash key.
    let mut index: HashMap<[u8; 8], usize> =
        HashMap::with_capacity(old_bytes.len() / DELTA_CHUNK_SIZE + 1);
    let mut off = 0usize;
    while off + DELTA_CHUNK_SIZE <= old_bytes.len() {
        let h = blake3::hash(&old_bytes[off..off + DELTA_CHUNK_SIZE]);
        let mut key = [0u8; 8];
        key.copy_from_slice(&h.as_bytes()[..8]);
        index.entry(key).or_insert(off);
        off += DELTA_CHUNK_SIZE;
    }

    let mut ops: Vec<DeltaOp> = Vec::new();
    let mut pending_lit: Vec<u8> = Vec::new();
    let mut pos = 0usize;

    let flush_lit = |lit: &mut Vec<u8>, ops: &mut Vec<DeltaOp>| {
        if !lit.is_empty() {
            ops.push(DeltaOp::Literal(std::mem::take(lit)));
        }
    };

    while pos < new_bytes.len() {
        let mut matched: Option<(usize, usize)> = None;
        if pos + DELTA_CHUNK_SIZE <= new_bytes.len() {
            let h = blake3::hash(&new_bytes[pos..pos + DELTA_CHUNK_SIZE]);
            let mut key = [0u8; 8];
            key.copy_from_slice(&h.as_bytes()[..8]);
            if let Some(&src_off) = index.get(&key)
                && old_bytes[src_off..src_off + DELTA_CHUNK_SIZE]
                    == new_bytes[pos..pos + DELTA_CHUNK_SIZE]
            {
                let mut mlen = DELTA_CHUNK_SIZE;
                while src_off + mlen < old_bytes.len()
                    && pos + mlen < new_bytes.len()
                    && mlen < (u32::MAX as usize)
                    && old_bytes[src_off + mlen] == new_bytes[pos + mlen]
                {
                    mlen += 1;
                }
                matched = Some((src_off, mlen));
            }
        }

        if let Some((src_off, mlen)) = matched {
            flush_lit(&mut pending_lit, &mut ops);
            // Coalesce adjacent contiguous copies when possible.
            if let Some(DeltaOp::Copy { src_offset, len }) = ops.last_mut()
                && *src_offset + u64::from(*len) == src_off as u64
                && let Some(merged) = len.checked_add(mlen as u32)
            {
                *len = merged;
            } else {
                ops.push(DeltaOp::Copy {
                    src_offset: src_off as u64,
                    len: mlen as u32,
                });
            }
            pos += mlen;
        } else {
            pending_lit.push(new_bytes[pos]);
            pos += 1;
        }
    }
    flush_lit(&mut pending_lit, &mut ops);

    if ops.len() > MAX_DELTA_OPS as usize {
        return Err(DeltaPatchError::TooManyOps(ops.len() as u32));
    }

    let pre_hash = blake3::hash(old_bytes);
    let post_hash = blake3::hash(new_bytes);

    let mut body = Vec::with_capacity(AMDPATCH_HEADER_LEN + ops.len() * 16);
    body.extend_from_slice(&AMDPATCH_MAGIC);
    body.push(AMDPATCH_VERSION);
    body.extend_from_slice(pre_hash.as_bytes());
    body.extend_from_slice(post_hash.as_bytes());
    body.extend_from_slice(&(new_bytes.len() as u64).to_le_bytes());
    body.extend_from_slice(&(ops.len() as u32).to_le_bytes());

    for op in &ops {
        match op {
            DeltaOp::Copy { src_offset, len } => {
                body.push(OP_COPY);
                body.extend_from_slice(&src_offset.to_le_bytes());
                body.extend_from_slice(&len.to_le_bytes());
            }
            DeltaOp::Literal(bytes) => {
                body.push(OP_LITERAL);
                body.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                body.extend_from_slice(bytes);
            }
        }
    }

    let transcript = patch_signing_transcript(&body);
    let sig = signer.sign(&transcript);
    body.extend_from_slice(&sig);
    Ok(body)
}

/// Verifies Ed25519 signature, pre-hash BLAKE3, bounded copy/literal operations, and post-hash
/// BLAKE3 before returning the reconstructed target bytes. Fails closed on ANY mismatch.
pub fn verify_and_apply_delta_patch(
    old_bytes: &[u8],
    patch_bytes: &[u8],
    expected_pubkey: &[u8; 32],
) -> Result<(Vec<u8>, u32), DeltaPatchError> {
    if patch_bytes.len() < AMDPATCH_HEADER_LEN + AMDPATCH_SIG_LEN {
        return Err(DeltaPatchError::Truncated);
    }
    let body_len = patch_bytes.len() - AMDPATCH_SIG_LEN;
    let body = &patch_bytes[..body_len];
    let sig_slice = &patch_bytes[body_len..];

    if body[0..9] != AMDPATCH_MAGIC {
        return Err(DeltaPatchError::BadMagic);
    }
    let version = body[9];
    if version != AMDPATCH_VERSION {
        return Err(DeltaPatchError::UnsupportedVersion(version));
    }

    let mut sig = [0u8; 64];
    sig.copy_from_slice(sig_slice);
    let transcript = patch_signing_transcript(body);
    if !verify_ed25519_strict(expected_pubkey, &transcript, &sig) {
        return Err(DeltaPatchError::InvalidSignature);
    }

    let expected_pre = &body[10..42];
    let expected_post = &body[42..74];
    let post_size = u64::from_le_bytes([
        body[74], body[75], body[76], body[77], body[78], body[79], body[80], body[81],
    ]);
    let op_count = u32::from_le_bytes([body[82], body[83], body[84], body[85]]);

    if post_size > MAX_ASI_BYTES {
        return Err(DeltaPatchError::OutputTooLarge(post_size));
    }
    if op_count > MAX_DELTA_OPS {
        return Err(DeltaPatchError::TooManyOps(op_count));
    }

    let actual_pre = blake3::hash(old_bytes);
    if actual_pre.as_bytes() != expected_pre {
        return Err(DeltaPatchError::PreHashMismatch {
            expected: hex_32(expected_pre),
            actual: actual_pre.to_hex().to_string(),
        });
    }

    let mut out = Vec::with_capacity(post_size as usize);
    let mut cursor = AMDPATCH_HEADER_LEN;
    for _ in 0..op_count {
        if cursor >= body.len() {
            return Err(DeltaPatchError::Truncated);
        }
        let op = body[cursor];
        cursor += 1;
        match op {
            OP_COPY => {
                if cursor + 12 > body.len() {
                    return Err(DeltaPatchError::Truncated);
                }
                let src_offset = u64::from_le_bytes([
                    body[cursor],
                    body[cursor + 1],
                    body[cursor + 2],
                    body[cursor + 3],
                    body[cursor + 4],
                    body[cursor + 5],
                    body[cursor + 6],
                    body[cursor + 7],
                ]);
                let len = u32::from_le_bytes([
                    body[cursor + 8],
                    body[cursor + 9],
                    body[cursor + 10],
                    body[cursor + 11],
                ]);
                cursor += 12;
                let end = src_offset.checked_add(u64::from(len)).ok_or(
                    DeltaPatchError::CopyOutOfBounds {
                        offset: src_offset,
                        len,
                        src_len: old_bytes.len(),
                    },
                )?;
                if end > old_bytes.len() as u64 {
                    return Err(DeltaPatchError::CopyOutOfBounds {
                        offset: src_offset,
                        len,
                        src_len: old_bytes.len(),
                    });
                }
                if (out.len() as u64).saturating_add(u64::from(len)) > post_size {
                    return Err(DeltaPatchError::PostSizeMismatch {
                        expected: post_size,
                        actual: (out.len() as u64).saturating_add(u64::from(len)),
                    });
                }
                out.extend_from_slice(&old_bytes[src_offset as usize..end as usize]);
            }
            OP_LITERAL => {
                if cursor + 4 > body.len() {
                    return Err(DeltaPatchError::Truncated);
                }
                let len = u32::from_le_bytes([
                    body[cursor],
                    body[cursor + 1],
                    body[cursor + 2],
                    body[cursor + 3],
                ]) as usize;
                cursor += 4;
                if cursor.saturating_add(len) > body.len() {
                    return Err(DeltaPatchError::Truncated);
                }
                if (out.len() as u64).saturating_add(len as u64) > post_size {
                    return Err(DeltaPatchError::PostSizeMismatch {
                        expected: post_size,
                        actual: (out.len() as u64).saturating_add(len as u64),
                    });
                }
                out.extend_from_slice(&body[cursor..cursor + len]);
                cursor += len;
            }
            other => return Err(DeltaPatchError::UnknownOpcode(other)),
        }
    }

    if cursor != body.len() {
        return Err(DeltaPatchError::TrailingOpBytes);
    }
    if out.len() as u64 != post_size {
        return Err(DeltaPatchError::PostSizeMismatch {
            expected: post_size,
            actual: out.len() as u64,
        });
    }

    let actual_post = blake3::hash(&out);
    if actual_post.as_bytes() != expected_post {
        return Err(DeltaPatchError::PostHashMismatch {
            expected: hex_32(expected_post),
            actual: actual_post.to_hex().to_string(),
        });
    }

    Ok((out, op_count))
}

/// Applies a verified `AMDPATCH1` delta patch to `target_file` inside `target_dir` and replaces
/// it atomically. Refuses symlinks/reparse points and `<target_dir>/data/`.
pub fn apply_verified_delta_patch_file(
    target_dir: &Path,
    target_file: &Path,
    patch_bytes: &[u8],
    expected_pubkey_hex: &str,
) -> Result<DeltaPatchReport, DeltaPatchError> {
    let pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(DeltaPatchError::InvalidPublicKey)?;
    ensure_outside_sp_data(target_dir, target_file)
        .map_err(|e| DeltaPatchError::UnsafePath(e.to_string()))?;

    let meta = fs::symlink_metadata(target_file)?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Err(DeltaPatchError::UnsafePath(
            target_file.display().to_string(),
        ));
    }
    if meta.len() > MAX_ASI_BYTES {
        return Err(DeltaPatchError::OutputTooLarge(meta.len()));
    }

    let old_bytes = fs::read(target_file)?;
    let pre_blake3_hex = blake3::hash(&old_bytes).to_hex().to_string();
    let (new_bytes, op_count) = verify_and_apply_delta_patch(&old_bytes, patch_bytes, &pubkey)?;
    let post_blake3_hex = blake3::hash(&new_bytes).to_hex().to_string();

    atomic_write(target_file, &new_bytes)?;
    Ok(DeltaPatchReport {
        target_path: target_file.to_path_buf(),
        pre_blake3_hex,
        post_blake3_hex,
        old_bytes: old_bytes.len(),
        new_bytes: new_bytes.len(),
        patch_bytes: patch_bytes.len(),
        op_count,
    })
}

/// Release tooling: makes the signed patch from an earlier release's `americasm.asi` to the new
/// one and writes it as `<out_dir>/americasm.asi.<old hash prefix>.amdpatch`, the name Setup
/// looks for. The patch is verified before it is written. Returns `Ok(None)` (nothing written)
/// when the patch would not be much smaller than the full file.
pub fn write_release_delta_patch(
    old_asi: &Path,
    new_asi: &Path,
    signing_key: &Path,
    out_dir: &Path,
) -> Result<Option<(PathBuf, usize)>, String> {
    let old_bytes =
        fs::read(old_asi).map_err(|e| format!("cannot read {}: {e}", old_asi.display()))?;
    let new_bytes =
        fs::read(new_asi).map_err(|e| format!("cannot read {}: {e}", new_asi.display()))?;
    let signer = PlayerIdentity::load(signing_key)
        .map_err(|e| format!("cannot load key file {}: {e}", signing_key.display()))?;
    let patch = create_delta_patch(&old_bytes, &new_bytes, &signer).map_err(|e| e.to_string())?;
    let (check, _) =
        verify_and_apply_delta_patch(&old_bytes, &patch, &signer.verifying_key_bytes())
            .map_err(|e| format!("the new patch does not verify: {e}"))?;
    if check != new_bytes {
        return Err("the new patch does not rebuild the new file".to_owned());
    }
    if patch.len() > new_bytes.len() / 10 * 7 {
        return Ok(None);
    }
    fs::create_dir_all(out_dir).map_err(|e| format!("cannot create {}: {e}", out_dir.display()))?;
    let pre = blake3::hash(&old_bytes).to_hex().to_string();
    let out = out_dir.join(crate::updater::delta_patch_asset_name(&pre));
    fs::write(&out, &patch).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Ok(Some((out, patch.len())))
}

fn hex_32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

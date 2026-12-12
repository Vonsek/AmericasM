//! Track V3.3 — VFS v2 Safe Asset Header & VRAM Budget Validator (`#![forbid(unsafe_code)]`).
//!
//! Validates streamable custom assets **before** VFS mount:
//! - Hardened immutable blocklist for shaders and executables (`.pso`, `.cso`, `.dxil`, `.spv`,
//!   `.fxc`, `.hlsl`, `.exe`, `.dll`, `.asi`, `.sys`, etc.)
//! - Rejects NTFS alternate data streams (`::` / `:`), trailing dots/spaces, and `..` path traversal
//! - Detects and rejects smuggled MZ/PE (`4D 5A`), DXBC/DXIL (`44 58 42 43`), SPIR-V, ELF, and
//!   Mach-O binaries even when renamed to `.dds`, `.wav`, or `.ogg`
//! - Validates DDS texture headers (dimensions, mip chain, BCn/uncompressed format, caps diffuse
//!   <= 4096x4096 and normal maps <= 2048x2048) and estimates VRAM footprint against configurable
//!   per-resource `max_stream_vram_mb`
//! - Validates OGG (`OggS`) and WAV (`RIFF....WAVE`) audio container headers cleanly.

use std::collections::HashMap;

use thiserror::Error;

/// Maximum diffuse/albedo texture dimension (`4096x4096`).
pub const MAX_DIFFUSE_TEXTURE_DIM: u32 = 4096;

/// Maximum normal map texture dimension (`2048x2048`).
pub const MAX_NORMAL_TEXTURE_DIM: u32 = 2048;

/// Default per-resource streaming VRAM budget (`256 MiB`).
pub const DEFAULT_MAX_STREAM_VRAM_MB: u64 = 256;

/// Immutable blocklist of forbidden shader and executable extensions.
pub const FORBIDDEN_ASSET_EXTENSIONS: &[&str] = &[
    "pso", "cso", "dxil", "spv", "fxc", "hlsl", "glsl", "sps", "shaders", "exe", "dll", "asi",
    "sys", "bat", "cmd", "ps1", "com", "scr", "msi", "so", "dylib", "sh", "vbs", "hta", "lnk",
];

/// Maximum DX10 array layers (x6 for cubemaps) and volume depth accepted (D3D limit is 2048).
const MAX_DDS_LAYERS: u32 = 2048;
const DDS_MAGIC: &[u8; 4] = b"DDS ";
const DXBC_MAGIC: &[u8; 4] = b"DXBC";
const OGG_MAGIC: &[u8; 4] = b"OggS";
const RIFF_MAGIC: &[u8; 4] = b"RIFF";
const WAVE_MAGIC: &[u8; 4] = b"WAVE";
const SPIRV_MAGIC_LE: [u8; 4] = [0x03, 0x02, 0x23, 0x07];
const SPIRV_MAGIC_BE: [u8; 4] = [0x07, 0x23, 0x02, 0x03];

/// Errors returned when a streamable asset fails pre-mount validation.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum AssetValidationError {
    #[error("unsafe asset path rejected: '{0}'")]
    UnsafePath(String),
    #[error("forbidden shader or executable extension rejected: '{0}'")]
    ForbiddenExtension(String),
    #[error("smuggled executable or shader magic bytes detected ({magic}) in '{path}'")]
    ForbiddenMagicBytes { path: String, magic: &'static str },
    #[error("invalid or truncated DDS texture header in '{path}': {reason}")]
    InvalidDdsHeader { path: String, reason: String },
    #[error(
        "DDS texture '{path}' dimensions {width}x{height} exceed {kind} cap ({max_dim}x{max_dim})"
    )]
    TextureDimensionsExceeded {
        path: String,
        kind: &'static str,
        width: u32,
        height: u32,
        max_dim: u32,
    },
    #[error(
        "resource '{resource}' VRAM footprint ({projected_bytes} bytes) exceeds budget ({budget_bytes} bytes)"
    )]
    VramBudgetExceeded {
        resource: String,
        projected_bytes: u64,
        budget_bytes: u64,
    },
    #[error("invalid or truncated OGG audio header in '{path}': {reason}")]
    InvalidOggHeader { path: String, reason: String },
    #[error("invalid or truncated WAV audio header in '{path}': {reason}")]
    InvalidWavHeader { path: String, reason: String },
}

/// Texture semantic usage class for dimension cap enforcement.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TextureUsage {
    Diffuse,
    Normal,
}

impl TextureUsage {
    /// Infers whether a texture path is a normal map from standard naming conventions.
    pub fn infer_from_path(path: &str) -> Self {
        let lower = path.to_ascii_lowercase();
        let file = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
        let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
        if stem.ends_with("_n")
            || stem.ends_with("_nrm")
            || stem.ends_with("_normal")
            || stem.ends_with("_normals")
            || stem.ends_with("_bump")
            || stem.contains("normalmap")
        {
            Self::Normal
        } else {
            Self::Diffuse
        }
    }
}

/// Classified DDS pixel/block compression format for VRAM footprint estimation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DdsFormat {
    Bc1,
    Bc2,
    Bc3,
    Bc4,
    Bc5,
    Bc6H,
    Bc7,
    Uncompressed { bytes_per_pixel: u32 },
}

impl DdsFormat {
    /// Returns `Some(block_bytes)` for 4x4 block-compressed formats, or `None` for uncompressed.
    pub const fn bc_block_bytes(self) -> Option<u64> {
        match self {
            Self::Bc1 | Self::Bc4 => Some(8),
            Self::Bc2 | Self::Bc3 | Self::Bc5 | Self::Bc6H | Self::Bc7 => Some(16),
            Self::Uncompressed { .. } => None,
        }
    }
}

/// Validated DDS texture metadata and estimated GPU VRAM footprint.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DdsHeaderInfo {
    pub width: u32,
    pub height: u32,
    pub mip_count: u32,
    pub format: DdsFormat,
    pub usage: TextureUsage,
    pub estimated_vram_bytes: u64,
}

/// Validated audio header metadata for OGG and WAV assets.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AudioHeaderInfo {
    Ogg {
        stream_version: u8,
        header_type: u8,
        page_segments: u8,
    },
    Wav {
        audio_format: u16,
        channels: u16,
        sample_rate_hz: u32,
        bits_per_sample: u16,
        data_bytes: u32,
    },
}

/// Configurable validation caps and per-resource VRAM budget.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AssetBudgetConfig {
    pub max_stream_vram_mb: u64,
    pub max_diffuse_dim: u32,
    pub max_normal_dim: u32,
}

impl Default for AssetBudgetConfig {
    fn default() -> Self {
        Self {
            max_stream_vram_mb: DEFAULT_MAX_STREAM_VRAM_MB,
            max_diffuse_dim: MAX_DIFFUSE_TEXTURE_DIM,
            max_normal_dim: MAX_NORMAL_TEXTURE_DIM,
        }
    }
}

impl AssetBudgetConfig {
    pub const fn max_vram_bytes(&self) -> u64 {
        self.max_stream_vram_mb.saturating_mul(1024 * 1024)
    }
}

/// Summary returned after an asset passes pre-mount validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedAssetReport {
    pub normalized_path: String,
    pub estimated_vram_bytes: u64,
    pub dds: Option<DdsHeaderInfo>,
    pub audio: Option<AudioHeaderInfo>,
}

/// Validates a virtual asset path against traversal (`..`), NTFS alternate data streams (`::` / `:`),
/// trailing dots/spaces, control characters, and the immutable shader/executable blocklist.
pub fn validate_asset_path(raw_path: &str) -> Result<String, AssetValidationError> {
    if raw_path.is_empty() {
        return Err(AssetValidationError::UnsafePath(raw_path.to_owned()));
    }
    if raw_path.contains("::") || raw_path.contains(':') {
        return Err(AssetValidationError::UnsafePath(raw_path.to_owned()));
    }
    if raw_path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AssetValidationError::UnsafePath(raw_path.to_owned()));
    }
    if raw_path.starts_with('/') || raw_path.starts_with('\\') {
        return Err(AssetValidationError::UnsafePath(raw_path.to_owned()));
    }

    let mut normalized_segments = Vec::new();
    for seg in raw_path.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(AssetValidationError::UnsafePath(raw_path.to_owned()));
        }
        // Windows NTFS strips trailing dots and spaces, enabling extension bypasses like `evil.dll.`
        if seg.ends_with('.') || seg.ends_with(' ') || seg.starts_with(' ') {
            return Err(AssetValidationError::UnsafePath(raw_path.to_owned()));
        }
        normalized_segments.push(seg);
    }

    let normalized = normalized_segments.join("/");
    let filename = normalized_segments.last().copied().unwrap_or("");
    if let Some((_, ext_raw)) = filename.rsplit_once('.') {
        let ext = ext_raw.to_ascii_lowercase();
        if FORBIDDEN_ASSET_EXTENSIONS.contains(&ext.as_str()) {
            return Err(AssetValidationError::ForbiddenExtension(normalized));
        }
    }
    Ok(normalized)
}

/// Size of the fixed DXBC container header: magic, 16-byte checksum, version, total size,
/// chunk count.
const DXBC_HEADER_LEN: usize = 32;

/// True when `bytes[idx..]` starts a structurally plausible DXBC container: version 1, a total
/// size that fits in the buffer and covers the header plus its chunk offset table, and at least
/// one chunk. A bare `DXBC` byte run inside pixel or audio data does not qualify.
fn is_embedded_dxbc_container(bytes: &[u8], idx: usize) -> bool {
    let Some(header) = idx
        .checked_add(DXBC_HEADER_LEN)
        .and_then(|end| bytes.get(idx..end))
    else {
        return false;
    };
    if &header[0..4] != DXBC_MAGIC {
        return false;
    }
    let read_u32 = |off: usize| {
        u32::from_le_bytes([
            header[off],
            header[off + 1],
            header[off + 2],
            header[off + 3],
        ]) as usize
    };
    let version = read_u32(20);
    let total_size = read_u32(24);
    let chunk_count = read_u32(28);
    version == 1
        && chunk_count >= 1
        && chunk_count
            .checked_mul(4)
            .and_then(|table| table.checked_add(DXBC_HEADER_LEN))
            .is_some_and(|min| total_size >= min)
        && idx
            .checked_add(total_size)
            .is_some_and(|end| end <= bytes.len())
}

/// Inspects raw asset bytes and rejects smuggled PE/MZ executables, DXBC/DXIL shader containers,
/// SPIR-V shaders, ELF, or Mach-O binaries even when renamed to benign extensions (e.g. `.dds`).
pub fn reject_forbidden_magic(path: &str, bytes: &[u8]) -> Result<(), AssetValidationError> {
    if bytes.len() >= 2 && bytes[0] == 0x4D && bytes[1] == 0x5A {
        return Err(AssetValidationError::ForbiddenMagicBytes {
            path: path.to_owned(),
            magic: "MZ/PE",
        });
    }
    if bytes.len() >= 4 {
        let head = &bytes[0..4];
        if head == DXBC_MAGIC {
            return Err(AssetValidationError::ForbiddenMagicBytes {
                path: path.to_owned(),
                magic: "DXBC/DXIL",
            });
        }
        if head == SPIRV_MAGIC_LE || head == SPIRV_MAGIC_BE {
            return Err(AssetValidationError::ForbiddenMagicBytes {
                path: path.to_owned(),
                magic: "SPIR-V",
            });
        }
        if head == b"\x7FELF" {
            return Err(AssetValidationError::ForbiddenMagicBytes {
                path: path.to_owned(),
                magic: "ELF",
            });
        }
        if matches!(
            head,
            [0xFE, 0xED, 0xFA, 0xCE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCE, 0xFA, 0xED, 0xFE]
                | [0xCF, 0xFA, 0xED, 0xFE]
                | [0xCA, 0xFE, 0xBA, 0xBE]
        ) {
            return Err(AssetValidationError::ForbiddenMagicBytes {
                path: path.to_owned(),
                magic: "Mach-O",
            });
        }
    }

    // Also scan the whole file for embedded DXBC shader containers or PE images smuggled past a
    // fake prefix. Callers bound `bytes` (`MAX_ASSET_BYTES`), so the cost is bounded too.
    let window = bytes;
    if window
        .windows(4)
        .enumerate()
        .any(|(idx, w)| w == DXBC_MAGIC && is_embedded_dxbc_container(window, idx))
    {
        return Err(AssetValidationError::ForbiddenMagicBytes {
            path: path.to_owned(),
            magic: "DXBC/DXIL",
        });
    }
    // Embedded MZ with valid PE\0\0 header pointer at `offset + e_lfanew`
    for (idx, w) in window.windows(2).enumerate() {
        if w == [0x4D, 0x5A] && idx + 64 <= window.len() {
            let pe_off = u32::from_le_bytes([
                window[idx + 60],
                window[idx + 61],
                window[idx + 62],
                window[idx + 63],
            ]) as usize;
            if let Some(abs_pe) = idx.checked_add(pe_off)
                && abs_pe + 4 <= window.len()
                && &window[abs_pe..abs_pe + 4] == b"PE\0\0"
            {
                return Err(AssetValidationError::ForbiddenMagicBytes {
                    path: path.to_owned(),
                    magic: "MZ/PE",
                });
            }
        }
    }
    Ok(())
}

/// Validates a DDS texture header, enforces diffuse (<= 4096) & normal (<= 2048) dimension caps,
/// rejects zero/overflow dimensions and invalid mip chains, and estimates GPU VRAM footprint.
pub fn validate_dds_header(
    path: &str,
    bytes: &[u8],
    usage_override: Option<TextureUsage>,
    config: &AssetBudgetConfig,
) -> Result<DdsHeaderInfo, AssetValidationError> {
    reject_forbidden_magic(path, bytes)?;

    if bytes.len() < 128 {
        return Err(AssetValidationError::InvalidDdsHeader {
            path: path.to_owned(),
            reason: format!("buffer too small ({} bytes, need >= 128)", bytes.len()),
        });
    }
    if &bytes[0..4] != DDS_MAGIC {
        return Err(AssetValidationError::InvalidDdsHeader {
            path: path.to_owned(),
            reason: "missing 'DDS ' magic".to_owned(),
        });
    }

    let dw_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if dw_size != 124 {
        return Err(AssetValidationError::InvalidDdsHeader {
            path: path.to_owned(),
            reason: format!("invalid DDS_HEADER.dwSize {dw_size} (expected 124)"),
        });
    }

    let height = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let width = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let raw_mips = u32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]);
    let mip_count = if raw_mips == 0 { 1 } else { raw_mips };

    if width == 0 || height == 0 {
        return Err(AssetValidationError::InvalidDdsHeader {
            path: path.to_owned(),
            reason: format!("zero texture dimensions ({width}x{height})"),
        });
    }

    let ddspf_size = u32::from_le_bytes([bytes[76], bytes[77], bytes[78], bytes[79]]);
    if ddspf_size != 32 {
        return Err(AssetValidationError::InvalidDdsHeader {
            path: path.to_owned(),
            reason: format!("invalid DDS_PIXELFORMAT.dwSize {ddspf_size} (expected 32)"),
        });
    }

    let pf_flags = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]);
    let fourcc = &bytes[84..88];
    let rgb_bit_count = u32::from_le_bytes([bytes[88], bytes[89], bytes[90], bytes[91]]);

    const DDPF_FOURCC: u32 = 0x4;
    let format = if (pf_flags & DDPF_FOURCC) != 0 {
        match fourcc {
            b"DXT1" => DdsFormat::Bc1,
            b"DXT2" | b"DXT3" => DdsFormat::Bc2,
            b"DXT4" | b"DXT5" => DdsFormat::Bc3,
            b"ATI1" | b"BC4U" | b"BC4S" => DdsFormat::Bc4,
            b"ATI2" | b"BC5U" | b"BC5S" => DdsFormat::Bc5,
            b"DX10" => {
                if bytes.len() < 148 {
                    return Err(AssetValidationError::InvalidDdsHeader {
                        path: path.to_owned(),
                        reason: "DX10 extended header truncated (need >= 148 bytes)".to_owned(),
                    });
                }
                let dxgi_fmt = u32::from_le_bytes([bytes[128], bytes[129], bytes[130], bytes[131]]);
                parse_dxgi_format(dxgi_fmt).ok_or_else(|| {
                    AssetValidationError::InvalidDdsHeader {
                        path: path.to_owned(),
                        reason: format!("unsupported DXGI_FORMAT {dxgi_fmt}"),
                    }
                })?
            }
            _ => {
                return Err(AssetValidationError::InvalidDdsHeader {
                    path: path.to_owned(),
                    reason: format!("unsupported DDS FourCC {:?}", fourcc),
                });
            }
        }
    } else {
        if !matches!(rgb_bit_count, 8 | 16 | 24 | 32 | 64 | 128) {
            return Err(AssetValidationError::InvalidDdsHeader {
                path: path.to_owned(),
                reason: format!("invalid uncompressed RGBBitCount {rgb_bit_count}"),
            });
        }
        DdsFormat::Uncompressed {
            bytes_per_pixel: rgb_bit_count / 8,
        }
    };

    let inferred_usage = if format == DdsFormat::Bc5 {
        TextureUsage::Normal
    } else {
        TextureUsage::infer_from_path(path)
    };
    let usage = usage_override.unwrap_or(inferred_usage);
    let (max_dim, kind_label) = match usage {
        TextureUsage::Diffuse => (config.max_diffuse_dim, "diffuse"),
        TextureUsage::Normal => (config.max_normal_dim, "normal"),
    };
    if width > max_dim || height > max_dim {
        return Err(AssetValidationError::TextureDimensionsExceeded {
            path: path.to_owned(),
            kind: kind_label,
            width,
            height,
            max_dim,
        });
    }

    let max_dim_actual = width.max(height);
    let max_possible_mips = 32 - max_dim_actual.leading_zeros();
    if mip_count > max_possible_mips {
        return Err(AssetValidationError::InvalidDdsHeader {
            path: path.to_owned(),
            reason: format!(
                "mip_count {mip_count} exceeds maximum {max_possible_mips} for {width}x{height}"
            ),
        });
    }

    // Layers (DX10 arraySize, cubemap faces) and volume depth multiply the footprint.
    let bad = |reason: String| AssetValidationError::InvalidDdsHeader {
        path: path.to_owned(),
        reason,
    };
    let le32 = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    const DDSCAPS2_CUBEMAP: u32 = 0x200;
    const DDSCAPS2_VOLUME: u32 = 0x20_0000;
    let (mut cube, mut volume) = (
        le32(112) & DDSCAPS2_CUBEMAP != 0,
        le32(112) & DDSCAPS2_VOLUME != 0,
    );
    let (mut array_size, mut data_offset) = (1u32, 128u64);
    if (pf_flags & DDPF_FOURCC) != 0 && fourcc == b"DX10" {
        data_offset = 148;
        array_size = le32(140);
        cube |= le32(136) & 0x4 != 0; // D3D11_RESOURCE_MISC_TEXTURECUBE
        match le32(132) {
            2 | 3 => {}
            4 => volume = true,
            dim => return Err(bad(format!("unsupported DX10 resourceDimension {dim}"))),
        }
    }
    let depth = if volume { le32(24) } else { 1 };
    let layers = array_size.saturating_mul(if cube { 6 } else { 1 });
    if array_size == 0 || layers > MAX_DDS_LAYERS {
        return Err(bad(format!(
            "DDS array/cubemap layer count {layers} outside 1..={MAX_DDS_LAYERS}"
        )));
    }
    if volume && (depth == 0 || depth > MAX_DDS_LAYERS || layers > 1) {
        return Err(bad(format!(
            "invalid DDS volume depth {depth} / layers {layers}"
        )));
    }
    let estimated_vram_bytes = estimate_dds_vram_bytes_3d(width, height, depth, mip_count, format)
        .and_then(|per_layer| per_layer.checked_mul(u64::from(layers)))
        .ok_or_else(|| bad("VRAM footprint calculation overflow".to_owned()))?;
    // The file must actually carry the payload its header claims.
    if data_offset
        .checked_add(estimated_vram_bytes)
        .is_none_or(|need| (bytes.len() as u64) < need)
    {
        return Err(bad(format!(
            "payload shorter than header claims ({} bytes, need {} + {estimated_vram_bytes})",
            bytes.len(),
            data_offset
        )));
    }

    Ok(DdsHeaderInfo {
        width,
        height,
        mip_count,
        format,
        usage,
        estimated_vram_bytes,
    })
}

fn parse_dxgi_format(dxgi: u32) -> Option<DdsFormat> {
    match dxgi {
        // BC1 (UNORM / UNORM_SRGB / TYPELESS)
        70..=72 => Some(DdsFormat::Bc1),
        // BC2
        73..=75 => Some(DdsFormat::Bc2),
        // BC3
        76..=78 => Some(DdsFormat::Bc3),
        // BC4
        79..=81 => Some(DdsFormat::Bc4),
        // BC5
        82..=84 => Some(DdsFormat::Bc5),
        // BC6H
        94..=96 => Some(DdsFormat::Bc6H),
        // BC7
        97..=99 => Some(DdsFormat::Bc7),
        // R8G8B8A8 / B8G8R8A8 (4 B/px)
        27..=32 | 87..=91 => Some(DdsFormat::Uncompressed { bytes_per_pixel: 4 }),
        // R16G16B16A16 (8 B/px)
        9..=14 => Some(DdsFormat::Uncompressed { bytes_per_pixel: 8 }),
        // R32G32B32A32 (16 B/px)
        1..=4 => Some(DdsFormat::Uncompressed {
            bytes_per_pixel: 16,
        }),
        // R8 (1 B/px)
        60..=65 => Some(DdsFormat::Uncompressed { bytes_per_pixel: 1 }),
        _ => None,
    }
}

/// Estimates VRAM bytes of one layer of a (possibly volume) DDS texture across its mip chain;
/// each mip's depth halves like its width/height. Overflow-checked.
fn estimate_dds_vram_bytes_3d(
    width: u32,
    height: u32,
    depth: u32,
    mip_count: u32,
    format: DdsFormat,
) -> Option<u64> {
    let mut total: u64 = 0;
    for i in 0..mip_count.max(1).min(32) {
        let slice = estimate_dds_vram_bytes((width >> i).max(1), (height >> i).max(1), 1, format)?;
        total = total.checked_add(slice.checked_mul(u64::from((depth >> i).max(1)))?)?;
    }
    Some(total)
}

/// Estimates total GPU VRAM footprint in bytes for a 2D DDS texture across its mip chain.
pub fn estimate_dds_vram_bytes(
    width: u32,
    height: u32,
    mip_count: u32,
    format: DdsFormat,
) -> Option<u64> {
    let mut total: u64 = 0;
    let mut w = u64::from(width);
    let mut h = u64::from(height);
    // A u32 dimension has at most 32 mip levels; never loop on an attacker-sized count.
    for _ in 0..mip_count.clamp(1, 32) {
        let level_bytes = match format.bc_block_bytes() {
            Some(block_bytes) => {
                let bw = w.div_ceil(4).max(1);
                let bh = h.div_ceil(4).max(1);
                bw.checked_mul(bh)?.checked_mul(block_bytes)?
            }
            None => {
                let DdsFormat::Uncompressed { bytes_per_pixel } = format else {
                    return None;
                };
                w.checked_mul(h)?.checked_mul(u64::from(bytes_per_pixel))?
            }
        };
        total = total.checked_add(level_bytes)?;
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    Some(total)
}

/// Validates an OGG (`OggS`) container page header.
pub fn validate_ogg_header(
    path: &str,
    bytes: &[u8],
) -> Result<AudioHeaderInfo, AssetValidationError> {
    reject_forbidden_magic(path, bytes)?;
    if bytes.len() < 27 {
        return Err(AssetValidationError::InvalidOggHeader {
            path: path.to_owned(),
            reason: format!("buffer too small ({} bytes, need >= 27)", bytes.len()),
        });
    }
    if &bytes[0..4] != OGG_MAGIC {
        return Err(AssetValidationError::InvalidOggHeader {
            path: path.to_owned(),
            reason: "missing 'OggS' magic".to_owned(),
        });
    }
    let stream_version = bytes[4];
    if stream_version != 0 {
        return Err(AssetValidationError::InvalidOggHeader {
            path: path.to_owned(),
            reason: format!("unsupported OGG stream_structure_version {stream_version}"),
        });
    }
    let header_type = bytes[5];
    let page_segments = bytes[26];
    let min_len = 27usize + usize::from(page_segments);
    if bytes.len() < min_len {
        return Err(AssetValidationError::InvalidOggHeader {
            path: path.to_owned(),
            reason: format!(
                "truncated OGG segment table (got {} bytes, need >= {min_len})",
                bytes.len()
            ),
        });
    }
    Ok(AudioHeaderInfo::Ogg {
        stream_version,
        header_type,
        page_segments,
    })
}

/// Validates a WAV (`RIFF....WAVE`) container header including `fmt ` and `data` chunks.
pub fn validate_wav_header(
    path: &str,
    bytes: &[u8],
) -> Result<AudioHeaderInfo, AssetValidationError> {
    reject_forbidden_magic(path, bytes)?;
    if bytes.len() < 44 {
        return Err(AssetValidationError::InvalidWavHeader {
            path: path.to_owned(),
            reason: format!("buffer too small ({} bytes, need >= 44)", bytes.len()),
        });
    }
    if &bytes[0..4] != RIFF_MAGIC || &bytes[8..12] != WAVE_MAGIC {
        return Err(AssetValidationError::InvalidWavHeader {
            path: path.to_owned(),
            reason: "missing 'RIFF....WAVE' header".to_owned(),
        });
    }

    let mut offset = 12usize;
    let mut fmt_parsed: Option<(u16, u16, u32, u16)> = None;
    let mut data_bytes: Option<u32> = None;
    let mut chunks_seen = 0usize;

    while offset + 8 <= bytes.len() && chunks_seen < 64 {
        chunks_seen += 1;
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]);
        let payload_start = offset + 8;
        let payload_end = payload_start.saturating_add(chunk_size as usize);

        if chunk_id == b"fmt " {
            if chunk_size < 16 || payload_start + 16 > bytes.len() {
                return Err(AssetValidationError::InvalidWavHeader {
                    path: path.to_owned(),
                    reason: "truncated 'fmt ' chunk".to_owned(),
                });
            }
            let audio_format = u16::from_le_bytes([bytes[payload_start], bytes[payload_start + 1]]);
            let channels = u16::from_le_bytes([bytes[payload_start + 2], bytes[payload_start + 3]]);
            let sample_rate_hz = u32::from_le_bytes([
                bytes[payload_start + 4],
                bytes[payload_start + 5],
                bytes[payload_start + 6],
                bytes[payload_start + 7],
            ]);
            let bits_per_sample =
                u16::from_le_bytes([bytes[payload_start + 14], bytes[payload_start + 15]]);

            if !matches!(audio_format, 1 | 3 | 17 | 0xFFFE) {
                return Err(AssetValidationError::InvalidWavHeader {
                    path: path.to_owned(),
                    reason: format!("unsupported WAV audio format tag {audio_format}"),
                });
            }
            if channels == 0 || channels > 8 {
                return Err(AssetValidationError::InvalidWavHeader {
                    path: path.to_owned(),
                    reason: format!("invalid WAV channel count {channels}"),
                });
            }
            if !(8_000..=192_000).contains(&sample_rate_hz) {
                return Err(AssetValidationError::InvalidWavHeader {
                    path: path.to_owned(),
                    reason: format!("out-of-range WAV sample rate {sample_rate_hz} Hz"),
                });
            }
            if !matches!(bits_per_sample, 4 | 8 | 16 | 24 | 32) {
                return Err(AssetValidationError::InvalidWavHeader {
                    path: path.to_owned(),
                    reason: format!("unsupported WAV bits_per_sample {bits_per_sample}"),
                });
            }
            fmt_parsed = Some((audio_format, channels, sample_rate_hz, bits_per_sample));
        } else if chunk_id == b"data" {
            data_bytes = Some(chunk_size);
        }

        if fmt_parsed.is_some() && data_bytes.is_some() {
            break;
        }
        // RIFF chunks are word-aligned (padded to even byte boundary)
        let padded = (chunk_size as usize).saturating_add((chunk_size as usize) & 1);
        offset = match payload_start.checked_add(padded) {
            Some(next) if next > offset => next,
            _ => break,
        };
        let _ = payload_end;
    }

    let Some((audio_format, channels, sample_rate_hz, bits_per_sample)) = fmt_parsed else {
        return Err(AssetValidationError::InvalidWavHeader {
            path: path.to_owned(),
            reason: "missing 'fmt ' chunk".to_owned(),
        });
    };
    let Some(data_bytes) = data_bytes else {
        return Err(AssetValidationError::InvalidWavHeader {
            path: path.to_owned(),
            reason: "missing 'data' chunk".to_owned(),
        });
    };

    Ok(AudioHeaderInfo::Wav {
        audio_format,
        channels,
        sample_rate_hz,
        bits_per_sample,
        data_bytes,
    })
}

/// Validates a single streamable asset binary before VFS mount against path safety, forbidden
/// magic smuggling, container header integrity (DDS/OGG/WAV), and single-asset VRAM budget.
pub fn validate_stream_asset(
    resource: &str,
    virtual_path: &str,
    bytes: &[u8],
    config: &AssetBudgetConfig,
) -> Result<ValidatedAssetReport, AssetValidationError> {
    let normalized = validate_asset_path(virtual_path)?;
    reject_forbidden_magic(&normalized, bytes)?;

    let ext = normalized
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    let (dds, audio, estimated_vram_bytes) = match ext.as_str() {
        "dds" => {
            let info = validate_dds_header(&normalized, bytes, None, config)?;
            (Some(info), None, info.estimated_vram_bytes)
        }
        "ogg" => {
            let info = validate_ogg_header(&normalized, bytes)?;
            (None, Some(info), 0)
        }
        "wav" => {
            let info = validate_wav_header(&normalized, bytes)?;
            (None, Some(info), 0)
        }
        _ => (None, None, 0),
    };

    let budget_bytes = config.max_vram_bytes();
    if estimated_vram_bytes > budget_bytes {
        return Err(AssetValidationError::VramBudgetExceeded {
            resource: resource.to_owned(),
            projected_bytes: estimated_vram_bytes,
            budget_bytes,
        });
    }

    Ok(ValidatedAssetReport {
        normalized_path: normalized,
        estimated_vram_bytes,
        dds,
        audio,
    })
}

/// Tracks cumulative streaming VRAM usage per resource against `AssetBudgetConfig::max_stream_vram_mb`.
#[derive(Clone, Debug, Default)]
pub struct ResourceVramBudgetTracker {
    config: AssetBudgetConfig,
    used_by_resource: HashMap<String, u64>,
}

impl ResourceVramBudgetTracker {
    pub fn new(config: AssetBudgetConfig) -> Self {
        Self {
            config,
            used_by_resource: HashMap::new(),
        }
    }

    /// Validates an asset and reserves its estimated VRAM footprint against `resource`'s budget.
    pub fn validate_and_reserve(
        &mut self,
        resource: &str,
        virtual_path: &str,
        bytes: &[u8],
    ) -> Result<ValidatedAssetReport, AssetValidationError> {
        let report = validate_stream_asset(resource, virtual_path, bytes, &self.config)?;
        let current = self.used_by_resource.get(resource).copied().unwrap_or(0);
        let projected = current.saturating_add(report.estimated_vram_bytes);
        let budget = self.config.max_vram_bytes();
        if projected > budget {
            return Err(AssetValidationError::VramBudgetExceeded {
                resource: resource.to_owned(),
                projected_bytes: projected,
                budget_bytes: budget,
            });
        }
        self.used_by_resource.insert(resource.to_owned(), projected);
        Ok(report)
    }

    /// Returns total reserved VRAM bytes for `resource`.
    pub fn used_vram_bytes(&self, resource: &str) -> u64 {
        self.used_by_resource.get(resource).copied().unwrap_or(0)
    }

    /// Releases all tracked VRAM for an unmounted resource.
    pub fn release_resource(&mut self, resource: &str) {
        self.used_by_resource.remove(resource);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_macho_magics_and_additional_executable_extensions() {
        let cfg = AssetBudgetConfig::default();
        for ext in ["so", "dylib", "sh", "vbs", "hta", "lnk"] {
            let path = format!("stream/evil.{ext}");
            let err = validate_stream_asset("res", &path, b"dummy", &cfg).unwrap_err();
            assert!(
                matches!(err, AssetValidationError::ForbiddenExtension(_)),
                "expected ForbiddenExtension for .{ext}, got {err:?}"
            );
        }

        for magic in [
            [0xFE, 0xED, 0xFA, 0xCE],
            [0xFE, 0xED, 0xFA, 0xCF],
            [0xCE, 0xFA, 0xED, 0xFE],
            [0xCF, 0xFA, 0xED, 0xFE],
            [0xCA, 0xFE, 0xBA, 0xBE],
        ] {
            let mut buf = Vec::from(magic);
            buf.extend_from_slice(&[0u8; 128]);
            let err = validate_stream_asset("res", "stream/tex.dds", &buf, &cfg).unwrap_err();
            assert_eq!(
                err,
                AssetValidationError::ForbiddenMagicBytes {
                    path: "stream/tex.dds".to_owned(),
                    magic: "Mach-O",
                }
            );
        }
    }
}

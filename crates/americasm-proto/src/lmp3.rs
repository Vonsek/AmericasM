//! LMP3 backward-compatible protocol capability negotiation.
//!
//! Legacy `LMP2` peers do not advertise capability flags (`caps = 0`) and negotiate cleanly
//! into `LMP2` fallback mode with zero wire breakage. Peers advertising overlapping `LMP3`
//! capabilities upgrade to `LMP3` (`version = 3`) with the exact bitwise intersection of
//! mutually supported features.

use std::fmt;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, Not};

use crate::codec::CodecError;
use crate::crypto::LMP2_VERSION;

/// Wire protocol version for capability-negotiated LMP3 sessions.
pub const LMP3_VERSION: u8 = 3;

/// 2-byte magic prefix for optional backward-compatible capability trailers (`"L3"`).
pub const LMP3_CAP_TLV_MAGIC: [u8; 2] = *b"L3";

/// Exact byte length of an encoded capability TLV trailer (`magic(2) + bits_u64_le(8)`).
pub const LMP3_CAP_TLV_LEN: usize = 10;

/// Bitflags advertising optional `LMP3` wire and replication capabilities.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Lmp3Capabilities(u64);

impl Lmp3Capabilities {
    /// No LMP3 capabilities (legacy LMP2 peer).
    pub const NONE: Self = Self(0);
    /// Dirty-masked entity delta bitpacking (`EntityDeltaFrame`).
    pub const DELTA_BITPACK: Self = Self(1 << 0);
    /// Smallest-three 40-bit unit quaternion packing (`pack_quat_40`).
    pub const QUANTIZED_QUAT: Self = Self(1 << 1);
    /// Monotonic entity ownership epoch fencing in deltas & transfers.
    pub const OWNERSHIP_EPOCH: Self = Self(1 << 2);
    /// Extended spatial/DSP voice frame metadata (occlusion, radio filter, ducking).
    pub const VOICE_DSP_META: Self = Self(1 << 3);
    /// Scoped interest-management enter/exit entity lifecycle events.
    pub const SCOPE_EVENTS: Self = Self(1 << 4);
    /// Optional zstd frame compression for large reliable bursts.
    pub const ZSTD_FRAMES: Self = Self(1 << 5);
    /// Combat sync: the server relays every shot to nearby players
    /// ([`crate::combat_sync::EVENT_REMOTE_SHOT`]) and accepts the client's own health reports
    /// ([`crate::combat_sync::EVENT_VITALS`]).
    pub const COMBAT_SYNC: Self = Self(1 << 6);

    /// Bitwise union of all capabilities known to this build.
    pub const ALL_KNOWN: Self = Self(
        Self::DELTA_BITPACK.0
            | Self::QUANTIZED_QUAT.0
            | Self::OWNERSHIP_EPOCH.0
            | Self::VOICE_DSP_META.0
            | Self::SCOPE_EVENTS.0
            | Self::ZSTD_FRAMES.0
            | Self::COMBAT_SYNC.0,
    );

    /// Capabilities this build actually acts on.
    ///
    /// 2.0.0 peers advertise [`Self::ALL_KNOWN`] in `__americasm:lmp3:hello` / `ack` although
    /// only these two change behaviour. The other four bits are therefore burned: a later
    /// build that implements quantized quaternions, ownership epochs, voice DSP metadata or
    /// zstd frames must claim a **new** bit, or it will wrongly assume 2.0.0 peers support it.
    pub const IMPLEMENTED: Self =
        Self(Self::DELTA_BITPACK.0 | Self::SCOPE_EVENTS.0 | Self::COMBAT_SYNC.0);

    /// Constructs capabilities from raw bits, preserving unknown future bits for diagnostics.
    #[inline]
    pub const fn from_raw(bits: u64) -> Self {
        Self(bits)
    }

    /// Constructs capabilities from raw bits, truncating any unknown future bits.
    #[inline]
    pub const fn from_bits_truncate(bits: u64) -> Self {
        Self(bits & Self::ALL_KNOWN.0)
    }

    /// Returns the raw `u64` bitmask.
    #[inline]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Returns `true` when no capability bits are set (legacy LMP2).
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if any bit in `other` is set in `self`.
    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the bitwise union of `self` and `other`.
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the bitwise intersection of `self` and `other`.
    #[inline]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl From<u64> for Lmp3Capabilities {
    #[inline]
    fn from(bits: u64) -> Self {
        Self::from_raw(bits)
    }
}

impl From<u32> for Lmp3Capabilities {
    #[inline]
    fn from(bits: u32) -> Self {
        Self::from_raw(u64::from(bits))
    }
}

impl BitOr for Lmp3Capabilities {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Lmp3Capabilities {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Lmp3Capabilities {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for Lmp3Capabilities {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl BitXor for Lmp3Capabilities {
    type Output = Self;

    #[inline]
    fn bitxor(self, rhs: Self) -> Self::Output {
        Self(self.0 ^ rhs.0)
    }
}

impl Not for Lmp3Capabilities {
    type Output = Self;

    #[inline]
    fn not(self) -> Self::Output {
        Self(!self.0)
    }
}

impl fmt::Display for Lmp3Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("none");
        }
        let known = [
            (Self::DELTA_BITPACK, "DELTA_BITPACK"),
            (Self::QUANTIZED_QUAT, "QUANTIZED_QUAT"),
            (Self::OWNERSHIP_EPOCH, "OWNERSHIP_EPOCH"),
            (Self::VOICE_DSP_META, "VOICE_DSP_META"),
            (Self::SCOPE_EVENTS, "SCOPE_EVENTS"),
            (Self::ZSTD_FRAMES, "ZSTD_FRAMES"),
            (Self::COMBAT_SYNC, "COMBAT_SYNC"),
        ];
        let mut first = true;
        for (flag, name) in known {
            if self.contains(flag) {
                if !first {
                    f.write_str("|")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        let unknown = self.0 & !Self::ALL_KNOWN.0;
        if unknown != 0 {
            if !first {
                f.write_str("|")?;
            }
            write!(f, "UNKNOWN(0x{unknown:x})")?;
        }
        Ok(())
    }
}

/// Result of negotiating wire protocol version and optional `LMP3` capabilities
/// between a client and server.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ProtocolNegotiation {
    /// Active negotiated wire version (`2` for legacy LMP2, `3` for LMP3).
    pub negotiated_version: u8,
    /// Raw capabilities advertised by the client (`NONE` for legacy LMP2 peers).
    pub client_caps: Lmp3Capabilities,
    /// Raw capabilities advertised by the server (`NONE` for legacy LMP2 peers).
    pub server_caps: Lmp3Capabilities,
    /// Mutually supported known capabilities enabled for this session.
    pub active_caps: Lmp3Capabilities,
    /// `true` when the session stays on legacy `LMP2` wire framing (`active_caps == NONE`).
    pub legacy_lmp2_fallback: bool,
}

impl ProtocolNegotiation {
    /// Returns `true` if `cap` was mutually negotiated for this session.
    #[inline]
    pub const fn supports(&self, cap: Lmp3Capabilities) -> bool {
        self.active_caps.contains(cap)
    }

    /// Returns `true` if the session negotiated `LMP3` mode (`negotiated_version >= 3`).
    #[inline]
    pub const fn is_lmp3(&self) -> bool {
        !self.legacy_lmp2_fallback && self.negotiated_version >= LMP3_VERSION
    }
}

/// Negotiates `LMP3` capabilities between client and server.
///
/// Unknown future capability bits are masked out against [`Lmp3Capabilities::ALL_KNOWN`].
/// If either peer advertises `Lmp3Capabilities::NONE` (legacy LMP2) or there are no
/// overlapping known capabilities, the negotiation falls back cleanly to `LMP2`
/// (`negotiated_version = 2`, `active_caps = NONE`, `legacy_lmp2_fallback = true`).
#[inline]
pub const fn negotiate_capabilities(
    client_caps: Lmp3Capabilities,
    server_caps: Lmp3Capabilities,
) -> ProtocolNegotiation {
    let active = Lmp3Capabilities(client_caps.0 & server_caps.0 & Lmp3Capabilities::ALL_KNOWN.0);
    if active.is_empty() {
        ProtocolNegotiation {
            negotiated_version: LMP2_VERSION,
            client_caps,
            server_caps,
            active_caps: Lmp3Capabilities::NONE,
            legacy_lmp2_fallback: true,
        }
    } else {
        ProtocolNegotiation {
            negotiated_version: LMP3_VERSION,
            client_caps,
            server_caps,
            active_caps: active,
            legacy_lmp2_fallback: false,
        }
    }
}

/// Negotiates both wire version and capabilities when peers also report an explicit
/// protocol version number. Any peer reporting `< LMP3_VERSION` forces legacy LMP2 fallback.
#[inline]
pub const fn negotiate_protocol(
    client_version: u8,
    client_caps: Lmp3Capabilities,
    server_version: u8,
    server_caps: Lmp3Capabilities,
) -> ProtocolNegotiation {
    if client_version < LMP3_VERSION || server_version < LMP3_VERSION {
        return ProtocolNegotiation {
            negotiated_version: LMP2_VERSION,
            client_caps,
            server_caps,
            active_caps: Lmp3Capabilities::NONE,
            legacy_lmp2_fallback: true,
        };
    }
    negotiate_capabilities(client_caps, server_caps)
}

/// Appends a 10-byte optional capability TLV trailer (`"L3" || u64_le`) into `out`.
///
/// Legacy `LMP2` peers omit this trailer completely; [`decode_capability_tlv`] treats an
/// empty slice as [`Lmp3Capabilities::NONE`].
pub fn encode_capability_tlv(caps: Lmp3Capabilities, out: &mut Vec<u8>) {
    out.extend_from_slice(&LMP3_CAP_TLV_MAGIC);
    out.extend_from_slice(&caps.bits().to_le_bytes());
}

/// Decodes an optional capability TLV trailer.
///
/// - Empty slice (`&[]`) -> `Ok(Lmp3Capabilities::NONE)` (legacy LMP2 peer).
/// - Valid 10-byte `"L3" || u64_le` -> `Ok(Lmp3Capabilities::from_raw(bits))`.
/// - Truncated, wrong magic, or trailing bytes -> `Err(CodecError)`.
pub fn decode_capability_tlv(bytes: &[u8]) -> Result<Lmp3Capabilities, CodecError> {
    if bytes.is_empty() {
        return Ok(Lmp3Capabilities::NONE);
    }
    if bytes.len() < LMP3_CAP_TLV_LEN {
        return Err(CodecError::Truncated {
            needed: LMP3_CAP_TLV_LEN,
            remaining: bytes.len(),
        });
    }
    if bytes.len() > LMP3_CAP_TLV_LEN {
        return Err(CodecError::TrailingBytes(bytes.len() - LMP3_CAP_TLV_LEN));
    }
    if bytes[0..2] != LMP3_CAP_TLV_MAGIC {
        return Err(CodecError::BadMagic);
    }
    let raw = u64::from_le_bytes([
        bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
    ]);
    Ok(Lmp3Capabilities::from_raw(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_lmp2_peer_negotiates_clean_fallback() {
        let server = Lmp3Capabilities::ALL_KNOWN;
        let neg = negotiate_capabilities(Lmp3Capabilities::NONE, server);
        assert_eq!(neg.negotiated_version, LMP2_VERSION);
        assert_eq!(neg.active_caps, Lmp3Capabilities::NONE);
        assert!(neg.legacy_lmp2_fallback);
        assert!(!neg.is_lmp3());

        let rev = negotiate_capabilities(server, Lmp3Capabilities::NONE);
        assert_eq!(rev.negotiated_version, LMP2_VERSION);
        assert_eq!(rev.active_caps, Lmp3Capabilities::NONE);
        assert!(rev.legacy_lmp2_fallback);
    }

    #[test]
    fn lmp3_negotiation_intersects_known_capabilities() {
        let client = Lmp3Capabilities::DELTA_BITPACK
            | Lmp3Capabilities::QUANTIZED_QUAT
            | Lmp3Capabilities::VOICE_DSP_META
            | Lmp3Capabilities::from_raw(1 << 60); // unknown future bit
        let server = Lmp3Capabilities::DELTA_BITPACK
            | Lmp3Capabilities::OWNERSHIP_EPOCH
            | Lmp3Capabilities::VOICE_DSP_META
            | Lmp3Capabilities::from_raw(1 << 60);

        let neg = negotiate_capabilities(client, server);
        assert_eq!(neg.negotiated_version, LMP3_VERSION);
        assert!(!neg.legacy_lmp2_fallback);
        assert!(neg.is_lmp3());
        assert_eq!(
            neg.active_caps,
            Lmp3Capabilities::DELTA_BITPACK | Lmp3Capabilities::VOICE_DSP_META
        );
        assert!(neg.supports(Lmp3Capabilities::DELTA_BITPACK));
        assert!(neg.supports(Lmp3Capabilities::VOICE_DSP_META));
        assert!(!neg.supports(Lmp3Capabilities::QUANTIZED_QUAT));
        assert!(!neg.supports(Lmp3Capabilities::from_raw(1 << 60)));
    }

    #[test]
    fn version_gated_negotiation_forces_lmp2_when_either_peer_is_v2() {
        let neg = negotiate_protocol(
            LMP2_VERSION,
            Lmp3Capabilities::ALL_KNOWN,
            LMP3_VERSION,
            Lmp3Capabilities::ALL_KNOWN,
        );
        assert_eq!(neg.negotiated_version, LMP2_VERSION);
        assert!(neg.legacy_lmp2_fallback);
        assert_eq!(neg.active_caps, Lmp3Capabilities::NONE);

        let neg_v3 = negotiate_protocol(
            LMP3_VERSION,
            Lmp3Capabilities::ALL_KNOWN,
            LMP3_VERSION,
            Lmp3Capabilities::ALL_KNOWN,
        );
        assert_eq!(neg_v3.negotiated_version, LMP3_VERSION);
        assert!(!neg_v3.legacy_lmp2_fallback);
        assert_eq!(neg_v3.active_caps, Lmp3Capabilities::ALL_KNOWN);
    }

    #[test]
    fn capability_tlv_round_trip_and_legacy_empty_slice() {
        assert_eq!(decode_capability_tlv(&[]).unwrap(), Lmp3Capabilities::NONE);

        let caps = Lmp3Capabilities::DELTA_BITPACK
            | Lmp3Capabilities::QUANTIZED_QUAT
            | Lmp3Capabilities::SCOPE_EVENTS
            | Lmp3Capabilities::ZSTD_FRAMES;
        let mut buf = Vec::new();
        encode_capability_tlv(caps, &mut buf);
        assert_eq!(buf.len(), LMP3_CAP_TLV_LEN);
        assert_eq!(decode_capability_tlv(&buf).unwrap(), caps);

        assert_eq!(
            decode_capability_tlv(&buf[..5]),
            Err(CodecError::Truncated {
                needed: LMP3_CAP_TLV_LEN,
                remaining: 5
            })
        );
        buf[0] = b'X';
        assert_eq!(decode_capability_tlv(&buf), Err(CodecError::BadMagic));
    }

    #[test]
    fn display_formats_flags_readably() {
        assert_eq!(Lmp3Capabilities::NONE.to_string(), "none");
        let caps = Lmp3Capabilities::DELTA_BITPACK | Lmp3Capabilities::OWNERSHIP_EPOCH;
        assert_eq!(caps.to_string(), "DELTA_BITPACK|OWNERSHIP_EPOCH");
    }
}

//! LMP3 binary quantization and dirty-masked delta bitpacking primitives.
//!
//! Provides:
//! - [`pack_quat_40`] / [`unpack_quat_40`]: smallest-three 40-bit unit quaternion packing
//!   (`2`-bit largest-component index + `3 × 12`-bit quantized components across
//!   `[-1/sqrt(2), +1/sqrt(2)]`, guaranteed max angular error `< 0.002 rad`, NaN/zero-norm safe).
//! - [`DeltaPos16`]: 16-bit signed millimeter delta offsets within `±32.0 m` from an anchor
//!   with automatic full-float `f32` fallback when out of range.
//! - [`EntityDeltaFrame`]: compact dirty-masked delta frame (`POS | QUAT | VEL | FLAGS | OWNER_EPOCH`)
//!   with encode/decode and diff/apply helpers achieving `>= 55%` wire size reduction vs
//!   uncompressed transform snapshots.

use thiserror::Error;

const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
const Q12_MAX: f32 = 4095.0;

/// Maximum per-axis delta distance (meters) representable in [`DeltaPos16::DeltaMm`].
pub const DELTA_POS16_MAX_METERS: f32 = 32.0;

/// Maximum entities allowed in a single [`EntityDeltaFrame`].
pub const MAX_ENTITIES_PER_DELTA_FRAME: usize = 1024;

/// Exact uncompressed wire size (bytes) of one [`EntitySnapshot`]:
/// `entity_id(4) + pos(12) + quat(16) + vel(12) + flags(4) + owner_epoch(4) = 52`.
pub const UNCOMPRESSED_ENTITY_WIRE_SIZE: usize = 52;

/// Frame header wire size (bytes): `tick(4) + base_tick(4) + count(2) = 10`.
pub const DELTA_FRAME_HEADER_SIZE: usize = 10;

/// Velocity quantization scale: `100.0` (1 cm/s precision, covering `±327.67 m/s` in `i16`).
const VEL_SCALE: f32 = 100.0;
const VEL_MAX_MPS: f32 = 327.67;

/// Dirty-field bitmask constants for [`EntityDelta`].
pub mod entity_dirty {
    /// Position changed (uses [`super::DeltaPos16::DeltaMm`] unless [`POS_FULL_F32`] is also set).
    pub const POS: u8 = 1 << 0;
    /// Rotation quaternion changed (packed with [`super::pack_quat_40`]).
    pub const QUAT: u8 = 1 << 1;
    /// Linear velocity changed (packed as `[i16; 3]` at `0.01 m/s` precision).
    pub const VEL: u8 = 1 << 2;
    /// Entity bitflags changed (`u32`).
    pub const FLAGS: u8 = 1 << 3;
    /// Ownership epoch changed (`u32`).
    pub const OWNER_EPOCH: u8 = 1 << 4;
    /// Position fallback flag: when set alongside [`POS`], position is encoded as full `[f32; 3]`.
    pub const POS_FULL_F32: u8 = 1 << 5;
}

/// Errors produced by quantization and delta-frame encoding/decoding.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum QuantError {
    #[error("buffer truncated (need {needed} bytes, have {remaining})")]
    Truncated { needed: usize, remaining: usize },
    #[error("non-finite float value in entity state")]
    NonFiniteFloat,
    #[error("entity count {count} exceeds maximum {max}")]
    TooManyEntities { count: usize, max: usize },
    #[error("unexpected {0} trailing byte(s) after delta frame")]
    TrailingBytes(usize),
    #[error("malformed varint encoding")]
    InvalidVarint,
}

/// Packs a unit quaternion `[x, y, z, w]` into 5 bytes (40 bits) using smallest-three encoding.
///
/// Layout (40 bits in little-endian `[u8; 5]`):
/// - bits `0..12`: first smallest component mapped from `[-1/sqrt(2), +1/sqrt(2)]` to `0..=4095`
/// - bits `12..24`: second smallest component
/// - bits `24..36`: third smallest component
/// - bits `36..38`: index (`0..=3`) of the omitted largest-magnitude component
/// - bits `38..40`: reserved (`0`)
///
/// Non-finite or near-zero-norm inputs safely fall back to the identity quaternion `[0, 0, 0, 1]`.
pub fn pack_quat_40(q_raw: [f32; 4]) -> [u8; 5] {
    let q = sanitize_unit_quat(q_raw);

    let mut largest = 0usize;
    let mut largest_abs = q[0].abs();
    for i in 1..4 {
        let a = q[i].abs();
        if a > largest_abs {
            largest = i;
            largest_abs = a;
        }
    }

    // Canonicalize sign so the omitted largest component is always non-negative.
    let sign = if q[largest] < 0.0 { -1.0 } else { 1.0 };

    let mut comps = [0u16; 3];
    let mut c = 0usize;
    for i in 0..4 {
        if i == largest {
            continue;
        }
        let v = (q[i] * sign).clamp(-INV_SQRT2, INV_SQRT2);
        let norm = (v + INV_SQRT2) / (2.0 * INV_SQRT2);
        let quantized = (norm * Q12_MAX).round().clamp(0.0, Q12_MAX) as u16;
        comps[c] = quantized;
        c += 1;
    }

    let packed: u64 = (u64::from(comps[0]) & 0x0fff)
        | ((u64::from(comps[1]) & 0x0fff) << 12)
        | ((u64::from(comps[2]) & 0x0fff) << 24)
        | ((largest as u64 & 0x3) << 36);

    let le = packed.to_le_bytes();
    [le[0], le[1], le[2], le[3], le[4]]
}

/// Unpacks a 5-byte smallest-three quaternion produced by [`pack_quat_40`] into a unit
/// quaternion `[x, y, z, w]`.
pub fn unpack_quat_40(bytes: [u8; 5]) -> [f32; 4] {
    let packed = u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], 0, 0, 0]);
    let c0 = (packed & 0x0fff) as f32;
    let c1 = ((packed >> 12) & 0x0fff) as f32;
    let c2 = ((packed >> 24) & 0x0fff) as f32;
    let largest = ((packed >> 36) & 0x3) as usize;

    let decode = |v: f32| -> f32 { (v / Q12_MAX) * (2.0 * INV_SQRT2) - INV_SQRT2 };
    let vals = [decode(c0), decode(c1), decode(c2)];

    let mut q = [0.0f32; 4];
    let mut sum_sq = 0.0f32;
    let mut c = 0usize;
    for i in 0..4 {
        if i == largest {
            continue;
        }
        q[i] = vals[c];
        sum_sq += vals[c] * vals[c];
        c += 1;
    }
    q[largest] = (1.0 - sum_sq).max(0.0).sqrt();
    sanitize_unit_quat(q)
}

/// Computes the shortest geodesic angular error (radians) between two unit quaternions.
#[inline]
pub fn quat_angular_error_rad(a: [f32; 4], b: [f32; 4]) -> f32 {
    let a = sanitize_unit_quat(a);
    let b = sanitize_unit_quat(b);
    let dot = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3])
        .abs()
        .min(1.0);
    2.0 * dot.acos()
}

#[inline]
fn sanitize_unit_quat(q: [f32; 4]) -> [f32; 4] {
    if !q.iter().all(|v| v.is_finite()) {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let len_sq = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
    if !len_sq.is_finite() || len_sq < 1e-12 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let inv_len = len_sq.sqrt().recip();
    [
        q[0] * inv_len,
        q[1] * inv_len,
        q[2] * inv_len,
        q[3] * inv_len,
    ]
}

/// Delta-encoded 3D position relative to an anchor, using 16-bit signed millimeter offsets
/// within `±32.0 m` and falling back cleanly to full `f32` absolute coordinates when out of range.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum DeltaPos16 {
    /// 6-byte wire representation: signed millimeter offsets (`i16 * 0.001 m`) within `±32.0 m`.
    DeltaMm([i16; 3]),
    /// 12-byte wire representation: full `f32` absolute world position when out of `±32.0 m` range.
    FullAbsolute([f32; 3]),
}

impl DeltaPos16 {
    /// Encodes `pos` relative to `anchor`, selecting [`Self::DeltaMm`] when every axis offset
    /// lies within `±32.0 m` (`[-32000, +32000]` mm) and [`Self::FullAbsolute`] otherwise.
    pub fn from_anchor(pos: [f32; 3], anchor: [f32; 3]) -> Result<Self, QuantError> {
        if !pos.iter().all(|v| v.is_finite()) {
            return Err(QuantError::NonFiniteFloat);
        }
        if !anchor.iter().all(|v| v.is_finite()) {
            return Ok(Self::FullAbsolute(pos));
        }

        let mut mm = [0i16; 3];
        for i in 0..3 {
            let d = pos[i] - anchor[i];
            if !d.is_finite() || d.abs() > DELTA_POS16_MAX_METERS {
                return Ok(Self::FullAbsolute(pos));
            }
            let scaled = (d * 1000.0).round();
            if !(-32000.0..=32000.0).contains(&scaled) {
                return Ok(Self::FullAbsolute(pos));
            }
            mm[i] = scaled as i16;
        }
        Ok(Self::DeltaMm(mm))
    }

    /// Reconstructs the world position given `anchor`.
    #[inline]
    pub fn to_world(self, anchor: [f32; 3]) -> [f32; 3] {
        match self {
            Self::DeltaMm(mm) => [
                anchor[0] + f32::from(mm[0]) * 0.001,
                anchor[1] + f32::from(mm[1]) * 0.001,
                anchor[2] + f32::from(mm[2]) * 0.001,
            ],
            Self::FullAbsolute(abs) => abs,
        }
    }

    /// Returns `true` if this value uses the compact 6-byte millimeter delta encoding.
    #[inline]
    pub const fn is_delta(self) -> bool {
        matches!(self, Self::DeltaMm(_))
    }
}

/// Quantizes a 3D velocity vector (m/s) into `[i16; 3]` at `0.01 m/s` (1 cm/s) resolution.
pub fn pack_vel_16(vel: [f32; 3]) -> Result<[i16; 3], QuantError> {
    if !vel.iter().all(|v| v.is_finite()) {
        return Err(QuantError::NonFiniteFloat);
    }
    Ok([
        (vel[0].clamp(-VEL_MAX_MPS, VEL_MAX_MPS) * VEL_SCALE).round() as i16,
        (vel[1].clamp(-VEL_MAX_MPS, VEL_MAX_MPS) * VEL_SCALE).round() as i16,
        (vel[2].clamp(-VEL_MAX_MPS, VEL_MAX_MPS) * VEL_SCALE).round() as i16,
    ])
}

/// Unpacks a quantized `[i16; 3]` velocity vector back into m/s.
#[inline]
pub fn unpack_vel_16(packed: [i16; 3]) -> [f32; 3] {
    [
        f32::from(packed[0]) / VEL_SCALE,
        f32::from(packed[1]) / VEL_SCALE,
        f32::from(packed[2]) / VEL_SCALE,
    ]
}

/// Full uncompressed transform snapshot for one networked entity (52 bytes on wire).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct EntitySnapshot {
    pub entity_id: u32,
    pub pos: [f32; 3],
    pub quat: [f32; 4],
    pub vel: [f32; 3],
    pub flags: u32,
    pub owner_epoch: u32,
}

impl Default for EntitySnapshot {
    fn default() -> Self {
        Self {
            entity_id: 0,
            pos: [0.0; 3],
            quat: [0.0, 0.0, 0.0, 1.0],
            vel: [0.0; 3],
            flags: 0,
            owner_epoch: 0,
        }
    }
}

/// Encodes a full uncompressed snapshot frame (`10 + 52 * N` bytes) for baseline comparison.
pub fn encode_uncompressed_snapshot_frame(
    tick: u32,
    base_tick: u32,
    entities: &[EntitySnapshot],
    out: &mut Vec<u8>,
) -> Result<(), QuantError> {
    if entities.len() > MAX_ENTITIES_PER_DELTA_FRAME {
        return Err(QuantError::TooManyEntities {
            count: entities.len(),
            max: MAX_ENTITIES_PER_DELTA_FRAME,
        });
    }
    out.clear();
    out.reserve(DELTA_FRAME_HEADER_SIZE + entities.len() * UNCOMPRESSED_ENTITY_WIRE_SIZE);
    out.extend_from_slice(&tick.to_le_bytes());
    out.extend_from_slice(&base_tick.to_le_bytes());
    out.extend_from_slice(&(entities.len() as u16).to_le_bytes());
    for e in entities {
        if !e.pos.iter().all(|v| v.is_finite())
            || !e.quat.iter().all(|v| v.is_finite())
            || !e.vel.iter().all(|v| v.is_finite())
        {
            return Err(QuantError::NonFiniteFloat);
        }
        out.extend_from_slice(&e.entity_id.to_le_bytes());
        for c in e.pos {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for c in e.quat {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for c in e.vel {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&e.flags.to_le_bytes());
        out.extend_from_slice(&e.owner_epoch.to_le_bytes());
    }
    Ok(())
}

/// Single dirty-masked entity delta record inside an [`EntityDeltaFrame`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct EntityDelta {
    pub entity_id: u32,
    pub dirty_mask: u8,
    pub pos: Option<DeltaPos16>,
    pub quat: Option<[u8; 5]>,
    pub vel: Option<[i16; 3]>,
    pub flags: Option<u32>,
    pub owner_epoch: Option<u32>,
}

/// Compact dirty-masked entity delta frame for `LMP3` replication.
#[derive(Clone, Debug, PartialEq)]
pub struct EntityDeltaFrame {
    pub tick: u32,
    pub base_tick: u32,
    pub deltas: Vec<EntityDelta>,
}

impl EntityDeltaFrame {
    /// Computes a dirty-masked delta frame from `baseline` to `current`.
    ///
    /// Entities present in `current` with matching `entity_id` in `baseline` are delta-encoded
    /// against their baseline anchor; newly appeared entities emit full-float positions and all
    /// non-default fields. Unchanged entities are omitted completely.
    pub fn diff(
        baseline: &[EntitySnapshot],
        current: &[EntitySnapshot],
        base_tick: u32,
        tick: u32,
    ) -> Result<Self, QuantError> {
        if current.len() > MAX_ENTITIES_PER_DELTA_FRAME {
            return Err(QuantError::TooManyEntities {
                count: current.len(),
                max: MAX_ENTITIES_PER_DELTA_FRAME,
            });
        }

        let mut deltas = Vec::with_capacity(current.len());
        for (idx, cur) in current.iter().enumerate() {
            // Fast path: aligned index match; fallback linear lookup for small slices.
            let prev = baseline
                .get(idx)
                .filter(|b| b.entity_id == cur.entity_id)
                .or_else(|| baseline.iter().find(|b| b.entity_id == cur.entity_id));

            let mut mask = 0u8;
            let mut pos_delta = None;
            let mut quat_packed = None;
            let mut vel_packed = None;
            let mut flags_out = None;
            let mut epoch_out = None;

            match prev {
                Some(base) => {
                    let pos_changed = (0..3).any(|i| (cur.pos[i] - base.pos[i]).abs() >= 0.0005);
                    if pos_changed {
                        let dp = DeltaPos16::from_anchor(cur.pos, base.pos)?;
                        mask |= entity_dirty::POS;
                        if !dp.is_delta() {
                            mask |= entity_dirty::POS_FULL_F32;
                        }
                        pos_delta = Some(dp);
                    }

                    if quat_angular_error_rad(cur.quat, base.quat) >= 0.0005 {
                        mask |= entity_dirty::QUAT;
                        quat_packed = Some(pack_quat_40(cur.quat));
                    }

                    let vel_changed = (0..3).any(|i| (cur.vel[i] - base.vel[i]).abs() >= 0.005);
                    if vel_changed {
                        mask |= entity_dirty::VEL;
                        vel_packed = Some(pack_vel_16(cur.vel)?);
                    }

                    if cur.flags != base.flags {
                        mask |= entity_dirty::FLAGS;
                        flags_out = Some(cur.flags);
                    }

                    if cur.owner_epoch != base.owner_epoch {
                        mask |= entity_dirty::OWNER_EPOCH;
                        epoch_out = Some(cur.owner_epoch);
                    }
                }
                None => {
                    if !cur.pos.iter().all(|v| v.is_finite()) {
                        return Err(QuantError::NonFiniteFloat);
                    }
                    mask |= entity_dirty::POS | entity_dirty::POS_FULL_F32;
                    pos_delta = Some(DeltaPos16::FullAbsolute(cur.pos));
                    mask |= entity_dirty::QUAT;
                    quat_packed = Some(pack_quat_40(cur.quat));
                    mask |= entity_dirty::VEL;
                    vel_packed = Some(pack_vel_16(cur.vel)?);
                    if cur.flags != 0 {
                        mask |= entity_dirty::FLAGS;
                        flags_out = Some(cur.flags);
                    }
                    if cur.owner_epoch != 0 {
                        mask |= entity_dirty::OWNER_EPOCH;
                        epoch_out = Some(cur.owner_epoch);
                    }
                }
            }

            if mask != 0 {
                deltas.push(EntityDelta {
                    entity_id: cur.entity_id,
                    dirty_mask: mask,
                    pos: pos_delta,
                    quat: quat_packed,
                    vel: vel_packed,
                    flags: flags_out,
                    owner_epoch: epoch_out,
                });
            }
        }

        Ok(Self {
            tick,
            base_tick,
            deltas,
        })
    }

    /// Applies this delta frame in-place onto a baseline snapshot slice.
    pub fn apply(&self, state: &mut [EntitySnapshot]) {
        for delta in &self.deltas {
            if let Some(target) = state.iter_mut().find(|e| e.entity_id == delta.entity_id) {
                if let Some(dp) = delta.pos {
                    target.pos = dp.to_world(target.pos);
                }
                if let Some(q) = delta.quat {
                    target.quat = unpack_quat_40(q);
                }
                if let Some(v) = delta.vel {
                    target.vel = unpack_vel_16(v);
                }
                if let Some(f) = delta.flags {
                    target.flags = f;
                }
                if let Some(ep) = delta.owner_epoch {
                    target.owner_epoch = ep;
                }
            }
        }
    }

    /// Encodes this frame into `out` (clearing `out` first).
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), QuantError> {
        if self.deltas.len() > MAX_ENTITIES_PER_DELTA_FRAME {
            return Err(QuantError::TooManyEntities {
                count: self.deltas.len(),
                max: MAX_ENTITIES_PER_DELTA_FRAME,
            });
        }
        out.clear();
        out.reserve(DELTA_FRAME_HEADER_SIZE + self.deltas.len() * 20);
        out.extend_from_slice(&self.tick.to_le_bytes());
        out.extend_from_slice(&self.base_tick.to_le_bytes());
        out.extend_from_slice(&(self.deltas.len() as u16).to_le_bytes());

        for d in &self.deltas {
            write_varint_u32(d.entity_id, out);
            let mut mask = d.dirty_mask;
            if let Some(DeltaPos16::FullAbsolute(_)) = d.pos {
                mask |= entity_dirty::POS | entity_dirty::POS_FULL_F32;
            } else if d.pos.is_some() {
                mask = (mask | entity_dirty::POS) & !entity_dirty::POS_FULL_F32;
            }
            out.push(mask);

            if (mask & entity_dirty::POS) != 0 {
                match d.pos {
                    Some(DeltaPos16::DeltaMm(mm)) => {
                        for c in mm {
                            out.extend_from_slice(&c.to_le_bytes());
                        }
                    }
                    Some(DeltaPos16::FullAbsolute(abs)) => {
                        if !abs.iter().all(|v| v.is_finite()) {
                            return Err(QuantError::NonFiniteFloat);
                        }
                        for c in abs {
                            out.extend_from_slice(&c.to_le_bytes());
                        }
                    }
                    None => {
                        return Err(QuantError::Truncated {
                            needed: 6,
                            remaining: 0,
                        });
                    }
                }
            }

            if (mask & entity_dirty::QUAT) != 0 {
                let q = d.quat.ok_or(QuantError::Truncated {
                    needed: 5,
                    remaining: 0,
                })?;
                out.extend_from_slice(&q);
            }

            if (mask & entity_dirty::VEL) != 0 {
                let v = d.vel.ok_or(QuantError::Truncated {
                    needed: 6,
                    remaining: 0,
                })?;
                for c in v {
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }

            if (mask & entity_dirty::FLAGS) != 0 {
                let f = d.flags.ok_or(QuantError::Truncated {
                    needed: 4,
                    remaining: 0,
                })?;
                out.extend_from_slice(&f.to_le_bytes());
            }

            if (mask & entity_dirty::OWNER_EPOCH) != 0 {
                let ep = d.owner_epoch.ok_or(QuantError::Truncated {
                    needed: 4,
                    remaining: 0,
                })?;
                out.extend_from_slice(&ep.to_le_bytes());
            }
        }
        Ok(())
    }

    /// Encodes this frame into a newly allocated `Vec<u8>`.
    pub fn encode(&self) -> Result<Vec<u8>, QuantError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// Decodes an [`EntityDeltaFrame`] from `buf`, rejecting truncated or trailing bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, QuantError> {
        let mut cur = Cursor { buf, pos: 0 };
        let tick = cur.u32()?;
        let base_tick = cur.u32()?;
        let count = usize::from(cur.u16()?);
        if count > MAX_ENTITIES_PER_DELTA_FRAME {
            return Err(QuantError::TooManyEntities {
                count,
                max: MAX_ENTITIES_PER_DELTA_FRAME,
            });
        }

        let mut deltas = Vec::with_capacity(count);
        for _ in 0..count {
            let entity_id = cur.varint_u32()?;
            let dirty_mask = cur.u8()?;

            let pos = if (dirty_mask & entity_dirty::POS) != 0 {
                if (dirty_mask & entity_dirty::POS_FULL_F32) != 0 {
                    let abs = [cur.f32()?, cur.f32()?, cur.f32()?];
                    if !abs.iter().all(|v| v.is_finite()) {
                        return Err(QuantError::NonFiniteFloat);
                    }
                    Some(DeltaPos16::FullAbsolute(abs))
                } else {
                    Some(DeltaPos16::DeltaMm([cur.i16()?, cur.i16()?, cur.i16()?]))
                }
            } else {
                None
            };

            let quat = if (dirty_mask & entity_dirty::QUAT) != 0 {
                let b = cur.bytes(5)?;
                Some([b[0], b[1], b[2], b[3], b[4]])
            } else {
                None
            };

            let vel = if (dirty_mask & entity_dirty::VEL) != 0 {
                Some([cur.i16()?, cur.i16()?, cur.i16()?])
            } else {
                None
            };

            let flags = if (dirty_mask & entity_dirty::FLAGS) != 0 {
                Some(cur.u32()?)
            } else {
                None
            };

            let owner_epoch = if (dirty_mask & entity_dirty::OWNER_EPOCH) != 0 {
                Some(cur.u32()?)
            } else {
                None
            };

            deltas.push(EntityDelta {
                entity_id,
                dirty_mask,
                pos,
                quat,
                vel,
                flags,
                owner_epoch,
            });
        }

        if cur.remaining() != 0 {
            return Err(QuantError::TrailingBytes(cur.remaining()));
        }

        Ok(Self {
            tick,
            base_tick,
            deltas,
        })
    }
}

#[inline]
fn write_varint_u32(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    #[inline]
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], QuantError> {
        if self.remaining() < n {
            return Err(QuantError::Truncated {
                needed: n,
                remaining: self.remaining(),
            });
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    #[inline]
    fn u8(&mut self) -> Result<u8, QuantError> {
        Ok(self.bytes(1)?[0])
    }

    #[inline]
    fn u16(&mut self) -> Result<u16, QuantError> {
        let b = self.bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    fn i16(&mut self) -> Result<i16, QuantError> {
        let b = self.bytes(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    fn u32(&mut self) -> Result<u32, QuantError> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    fn f32(&mut self) -> Result<f32, QuantError> {
        let b = self.bytes(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    fn varint_u32(&mut self) -> Result<u32, QuantError> {
        let mut result = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let byte = self.u8()?;
            // 5th byte carries only bits 28..=31; higher bits would silently wrap to a different id.
            if shift == 28 && (byte & 0x70) != 0 {
                return Err(QuantError::InvalidVarint);
            }
            result |= u32::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(QuantError::InvalidVarint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axis_angle_quat(axis: [f32; 3], angle_rad: f32) -> [f32; 4] {
        let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
        let half = angle_rad * 0.5;
        let (s, c) = half.sin_cos();
        [
            (axis[0] / len) * s,
            (axis[1] / len) * s,
            (axis[2] / len) * s,
            c,
        ]
    }

    #[test]
    fn pack_quat_40_accuracy_and_nan_zero_safety() {
        let mut max_err = 0.0f32;
        // Sweep 2,500 unit quaternions across varied axes, angles, and signs.
        for i in 0..50 {
            let ax = (i as f32 * 0.37).sin();
            let ay = (i as f32 * 0.71).cos();
            let az = (i as f32 * 1.13).sin() + 0.25;
            for j in 0..50 {
                let angle = (j as f32 / 50.0) * std::f32::consts::TAU;
                let mut q = axis_angle_quat([ax, ay, az], angle);
                if (i + j) % 2 == 1 {
                    q = [-q[0], -q[1], -q[2], -q[3]];
                }
                let packed = pack_quat_40(q);
                let unpacked = unpack_quat_40(packed);
                let err = quat_angular_error_rad(q, unpacked);
                if err > max_err {
                    max_err = err;
                }
            }
        }
        assert!(
            max_err < 0.002,
            "pack_quat_40 max angular error {max_err:.6} rad exceeded 0.002 rad"
        );

        // NaN, Inf, and zero-norm safety -> identity [0, 0, 0, 1].
        for bad in [
            [0.0, 0.0, 0.0, 0.0],
            [f32::NAN, 0.0, 0.0, 1.0],
            [0.0, f32::INFINITY, 0.0, 1.0],
            [f32::NEG_INFINITY, 0.0, 0.0, 0.0],
        ] {
            let out = unpack_quat_40(pack_quat_40(bad));
            assert!(
                quat_angular_error_rad(out, [0.0, 0.0, 0.0, 1.0]) < 0.002,
                "bad quat {bad:?} unpacked to {out:?}"
            );
        }
    }

    #[test]
    fn delta_pos16_millimeter_precision_and_fallback() {
        let anchor = [1250.5, -840.25, 42.125];
        let near = [1265.123, -821.876, 40.501];
        let dp = DeltaPos16::from_anchor(near, anchor).unwrap();
        assert!(dp.is_delta());
        let decoded = dp.to_world(anchor);
        for i in 0..3 {
            assert!(
                (decoded[i] - near[i]).abs() <= 0.001,
                "axis {i} err {} > 1 mm",
                (decoded[i] - near[i]).abs()
            );
        }

        // Exact ±32.0 m boundary stays compact.
        let boundary = [anchor[0] + 32.0, anchor[1] - 32.0, anchor[2] + 0.0];
        assert!(
            DeltaPos16::from_anchor(boundary, anchor)
                .unwrap()
                .is_delta()
        );

        // Out-of-range (> 32.0 m) cleanly falls back to full float.
        let far = [anchor[0] + 32.5, anchor[1], anchor[2]];
        let fallback = DeltaPos16::from_anchor(far, anchor).unwrap();
        assert!(!fallback.is_delta());
        assert_eq!(fallback.to_world(anchor), far);

        // Non-finite position returns error.
        assert_eq!(
            DeltaPos16::from_anchor([f32::NAN, 0.0, 0.0], anchor),
            Err(QuantError::NonFiniteFloat)
        );
    }

    #[test]
    fn entity_delta_frame_achieves_at_least_55_percent_wire_reduction_for_128_moving_entities() {
        let mut baseline = Vec::with_capacity(128);
        let mut current = Vec::with_capacity(128);

        for i in 0..128u32 {
            let fi = i as f32;
            let base_pos = [fi * 4.5, -200.0 + fi * 1.25, 12.0];
            let base_quat = axis_angle_quat([0.0, 0.0, 1.0], fi * 0.05);
            let base_vel = [3.0, -1.5, 0.0];

            baseline.push(EntitySnapshot {
                entity_id: i + 1,
                pos: base_pos,
                quat: base_quat,
                vel: base_vel,
                flags: 0x05,
                owner_epoch: 1,
            });

            // Every single entity moves, rotates, and adjusts velocity in the tick.
            let dt = 1.0 / 30.0;
            let new_vel = [
                3.0 + (fi * 0.1).sin() * 0.4,
                -1.5 + (fi * 0.2).cos() * 0.3,
                0.05,
            ];
            let new_pos = [
                base_pos[0] + new_vel[0] * dt,
                base_pos[1] + new_vel[1] * dt,
                base_pos[2] + new_vel[2] * dt,
            ];
            let new_quat = axis_angle_quat([0.05, -0.02, 1.0], fi * 0.05 + 0.08);

            current.push(EntitySnapshot {
                entity_id: i + 1,
                pos: new_pos,
                quat: new_quat,
                vel: new_vel,
                flags: 0x05,
                owner_epoch: 1,
            });
        }

        let mut uncompressed = Vec::new();
        encode_uncompressed_snapshot_frame(101, 100, &current, &mut uncompressed).unwrap();

        let delta_frame = EntityDeltaFrame::diff(&baseline, &current, 100, 101).unwrap();
        assert_eq!(delta_frame.deltas.len(), 128);
        let compressed = delta_frame.encode().unwrap();

        let reduction = 1.0 - (compressed.len() as f64 / uncompressed.len() as f64);
        assert!(
            reduction >= 0.55,
            "expected >= 55% wire size reduction, got {:.2}% ({} B vs {} B)",
            reduction * 100.0,
            compressed.len(),
            uncompressed.len()
        );

        // Verify decode + apply round-trip accuracy.
        let decoded = EntityDeltaFrame::decode(&compressed).unwrap();
        assert_eq!(decoded, delta_frame);

        let mut reconstructed = baseline.clone();
        decoded.apply(&mut reconstructed);
        for (expected, actual) in current.iter().zip(reconstructed.iter()) {
            for axis in 0..3 {
                assert!((expected.pos[axis] - actual.pos[axis]).abs() <= 0.0015);
                assert!((expected.vel[axis] - actual.vel[axis]).abs() <= 0.015);
            }
            assert!(quat_angular_error_rad(expected.quat, actual.quat) < 0.002);
            assert_eq!(expected.flags, actual.flags);
            assert_eq!(expected.owner_epoch, actual.owner_epoch);
        }
    }

    #[test]
    fn varint_rejects_bits_beyond_u32() {
        // entity id varint `01 80 80 80 80 7f`-style aliasing: 5th byte 0x10 would alias to id 0.
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&[0x80, 0x80, 0x80, 0x80, 0x10, 0x00]);
        assert_eq!(
            EntityDeltaFrame::decode(&buf),
            Err(QuantError::InvalidVarint)
        );
        let mut ok = buf.clone();
        ok[14] = 0x0f;
        let f = EntityDeltaFrame::decode(&ok).unwrap();
        assert_eq!(f.deltas[0].entity_id, 0xf000_0000);
    }
}

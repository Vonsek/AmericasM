//! V3.2 full-fidelity action, combat, vehicle physics, entity attachment, and
//! deterministic traffic-light phase synchronization wire types.
//!
//! All types in this module are additive and preserve 100% compatibility with
//! existing `LMP2` packets. Encoding and decoding are deterministic, compact,
//! zero-`unsafe`, and strictly reject `NaN`, `Inf`, out-of-range coordinates,
//! unknown bitflags, truncated payloads, and trailing bytes.

use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign};

use thiserror::Error;

use crate::quant::{pack_quat_40, unpack_quat_40};
use crate::types::{NetEntityId, PlayerId};

/// Maximum accepted world coordinate magnitude (`±20 km`) for synced action/combat events.
pub const MAX_ACTION_COORD_ABS: f32 = 20_000.0;

/// Maximum accepted hit-reaction impulse component magnitude (`±327.67` quantized at `0.01`).
pub const MAX_HIT_IMPULSE_ABS: f32 = 327.67;

/// Maximum accepted local attachment offset per axis (`±256.0 m`).
pub const MAX_ATTACHMENT_OFFSET_M: f32 = 256.0;

/// Maximum accepted explosion damage scale multiplier.
pub const MAX_EXPLOSION_DAMAGE_SCALE: f32 = 10.0;

/// Maximum accepted explosion blast radius (meters).
pub const MAX_EXPLOSION_RADIUS_M: f32 = 100.0;

/// Maximum accepted explosion camera shake intensity.
pub const MAX_EXPLOSION_CAMERA_SHAKE: f32 = 10.0;

/// Maximum accepted explosion type discriminant.
pub const MAX_EXPLOSION_TYPE: u8 = 127;

/// Maximum accepted projectile speed (`2000 m/s`).
pub const MAX_PROJECTILE_SPEED_MPS: f32 = 2_000.0;

/// Maximum accepted projectile fuse duration (`60_000 ms`).
pub const MAX_PROJECTILE_FUSE_MS: u16 = 60_000;

/// Fixed wire size (bytes) of [`VehiclePhysicsStateV2`].
pub const VEHICLE_PHYSICS_V2_WIRE_SIZE: usize = 16;

/// Fixed wire size (bytes) of [`EntityAttachmentEdge`].
pub const ENTITY_ATTACHMENT_EDGE_WIRE_SIZE: usize = 27;

/// Fixed wire size (bytes) of [`SyncedExplosionEvent`].
pub const SYNCED_EXPLOSION_WIRE_SIZE: usize = 28;

/// Fixed wire size (bytes) of [`SyncedProjectileEvent`].
pub const SYNCED_PROJECTILE_WIRE_SIZE: usize = 40;

const AIM_QUANT_SCALE: f32 = 1000.0;
const AIM_QUANT_MAX: i32 = 20_000_000;
const IMPULSE_QUANT_SCALE: f32 = 100.0;

const PED_ACTION_PRESENCE_AIM: u8 = 1 << 0;
const PED_ACTION_PRESENCE_HIT: u8 = 1 << 1;
const PED_ACTION_PRESENCE_KNOWN: u8 = PED_ACTION_PRESENCE_AIM | PED_ACTION_PRESENCE_HIT;

const EXPLOSION_FLAG_AUDIBLE: u8 = 1 << 0;
const EXPLOSION_FLAG_INVISIBLE: u8 = 1 << 1;
const EXPLOSION_FLAGS_KNOWN: u8 = EXPLOSION_FLAG_AUDIBLE | EXPLOSION_FLAG_INVISIBLE;

/// Errors produced when encoding or decoding V3.2 action/vehicle/attachment wire types.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum ActionSyncError {
    #[error("buffer truncated (need {needed} bytes, have {remaining})")]
    Truncated { needed: usize, remaining: usize },
    #[error("unexpected {0} trailing byte(s)")]
    TrailingBytes(usize),
    #[error("non-finite float value (NaN or Inf)")]
    NonFiniteFloat,
    #[error("value out of allowed bounds for {field}")]
    OutOfBounds { field: &'static str },
    #[error("unknown or reserved bitflags in {field}: 0x{bits:x}")]
    InvalidFlags { field: &'static str, bits: u16 },
    #[error("invalid entity identifier in {field}")]
    InvalidEntityId { field: &'static str },
    #[error("entity cannot attach to itself ({0})")]
    SelfAttachment(NetEntityId),
}

/// Bitmask of high-fidelity ped locomotion & combat action states.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct PedActionFlags(pub u16);

impl PedActionFlags {
    pub const NONE: Self = Self(0);
    pub const JUMPING: Self = Self(1 << 0);
    pub const VAULTING: Self = Self(1 << 1);
    pub const RAGDOLL: Self = Self(1 << 2);
    pub const PARACHUTING: Self = Self(1 << 3);
    pub const LADDER: Self = Self(1 << 4);
    pub const SWIMMING: Self = Self(1 << 5);
    pub const CROUCHING: Self = Self(1 << 6);
    pub const IN_COVER: Self = Self(1 << 7);
    pub const AIMING: Self = Self(1 << 8);
    pub const RELOADING: Self = Self(1 << 9);

    /// Bitmask of all defined action flags (`bits 0..=9`).
    pub const ALL_KNOWN: Self = Self((1 << 10) - 1);

    #[inline]
    pub const fn empty() -> Self {
        Self::NONE
    }

    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Constructs flags if all bits are known; returns `None` if reserved bits are set.
    #[inline]
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if (bits & !Self::ALL_KNOWN.0) == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Constructs flags, discarding any unknown reserved bits.
    #[inline]
    pub const fn from_bits_truncate(bits: u16) -> Self {
        Self(bits & Self::ALL_KNOWN.0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0 & Self::ALL_KNOWN.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns flags present in `self` that were NOT present in `other`.
    #[inline]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl BitOr for PedActionFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self((self.0 | rhs.0) & Self::ALL_KNOWN.0)
    }
}

impl BitOrAssign for PedActionFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 = (self.0 | rhs.0) & Self::ALL_KNOWN.0;
    }
}

impl BitAnd for PedActionFlags {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for PedActionFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// Skeletal hit-reaction bone index and impulse vector (`N·s` / `m/s`).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct HitReaction {
    pub bone_index: u16,
    pub impulse: [f32; 3],
}

/// Compact V3.2 ped action & combat state snapshot.
///
/// Wire layout (7..=27 bytes, little-endian):
/// - `flags: u16` (only bits `0..=9` valid)
/// - `presence: u8` (`bit 0 = aim_target`, `bit 1 = hit_reaction`)
/// - `weapon_hash: u32`
/// - `[optional aim_target: 3 × i32]` quantized millimeters (`0.001 m`, `±20_000 m`)
/// - `[optional hit_reaction: bone_index(u16) + impulse(3 × i16)]` quantized at `0.01`
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct PedActionStateV2 {
    pub flags: PedActionFlags,
    pub aim_target: Option<[f32; 3]>,
    pub weapon_hash: u32,
    pub hit_reaction: Option<HitReaction>,
}

impl PedActionStateV2 {
    /// Encodes into `out` using compact deterministic little-endian binary format.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ActionSyncError> {
        if PedActionFlags::from_bits(self.flags.bits()).is_none() {
            return Err(ActionSyncError::InvalidFlags {
                field: "PedActionStateV2::flags",
                bits: self.flags.bits(),
            });
        }

        let aim_q = match self.aim_target {
            Some(pt) => Some(quantize_aim_point(pt)?),
            None => None,
        };
        let hit_q = match self.hit_reaction {
            Some(hr) => Some((hr.bone_index, quantize_impulse(hr.impulse)?)),
            None => None,
        };

        let mut presence = 0u8;
        if aim_q.is_some() {
            presence |= PED_ACTION_PRESENCE_AIM;
        }
        if hit_q.is_some() {
            presence |= PED_ACTION_PRESENCE_HIT;
        }

        out.extend_from_slice(&self.flags.bits().to_le_bytes());
        out.push(presence);
        out.extend_from_slice(&self.weapon_hash.to_le_bytes());

        if let Some(q) = aim_q {
            for axis in q {
                out.extend_from_slice(&axis.to_le_bytes());
            }
        }
        if let Some((bone, imp)) = hit_q {
            out.extend_from_slice(&bone.to_le_bytes());
            for axis in imp {
                out.extend_from_slice(&axis.to_le_bytes());
            }
        }
        Ok(())
    }

    /// Encodes into a newly allocated byte vector.
    pub fn encode(&self) -> Result<Vec<u8>, ActionSyncError> {
        let mut buf = Vec::with_capacity(27);
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// Decodes from an exact-length wire slice, rejecting truncation, unknown flags,
    /// out-of-range quantized coordinates, and trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, ActionSyncError> {
        let mut cursor = SliceReader::new(bytes);
        let raw_flags = cursor.read_u16()?;
        let flags = PedActionFlags::from_bits(raw_flags).ok_or(ActionSyncError::InvalidFlags {
            field: "PedActionStateV2::flags",
            bits: raw_flags,
        })?;
        let presence = cursor.read_u8()?;
        if (presence & !PED_ACTION_PRESENCE_KNOWN) != 0 {
            return Err(ActionSyncError::InvalidFlags {
                field: "PedActionStateV2::presence",
                bits: u16::from(presence),
            });
        }
        let weapon_hash = cursor.read_u32()?;

        let aim_target = if (presence & PED_ACTION_PRESENCE_AIM) != 0 {
            let mut pt = [0.0f32; 3];
            for axis in &mut pt {
                let q = cursor.read_i32()?;
                if q.saturating_abs() > AIM_QUANT_MAX {
                    return Err(ActionSyncError::OutOfBounds {
                        field: "PedActionStateV2::aim_target",
                    });
                }
                *axis = (q as f32) / AIM_QUANT_SCALE;
            }
            Some(pt)
        } else {
            None
        };

        let hit_reaction = if (presence & PED_ACTION_PRESENCE_HIT) != 0 {
            let bone_index = cursor.read_u16()?;
            let mut impulse = [0.0f32; 3];
            for axis in &mut impulse {
                let q = cursor.read_i16()?;
                *axis = f32::from(q) / IMPULSE_QUANT_SCALE;
            }
            Some(HitReaction {
                bone_index,
                impulse,
            })
        } else {
            None
        };

        cursor.finish()?;
        Ok(Self {
            flags,
            aim_target,
            weapon_hash,
            hit_reaction,
        })
    }
}

/// Bitflag constants for [`VehiclePhysicsStateV2::light_flags`].
pub mod vehicle_light_flags {
    pub const HEADLIGHT: u8 = 1 << 0;
    pub const HIGHBEAM: u8 = 1 << 1;
    pub const INDICATOR_LEFT: u8 = 1 << 2;
    pub const INDICATOR_RIGHT: u8 = 1 << 3;
    pub const BRAKE: u8 = 1 << 4;
    pub const REVERSE: u8 = 1 << 5;
    pub const ALL_KNOWN: u8 =
        HEADLIGHT | HIGHBEAM | INDICATOR_LEFT | INDICATOR_RIGHT | BRAKE | REVERSE;
}

/// Bitmask constants for [`VehiclePhysicsStateV2::siren_stage`].
pub mod vehicle_siren {
    /// Siren stage level (`0..=3`, bits `0..=1`).
    pub const STAGE_MASK: u8 = 0x03;
    /// Horn active bit (`bit 2`).
    pub const HORN_BIT: u8 = 0x04;
    /// All valid bits (`0..=2`).
    pub const ALL_KNOWN: u8 = STAGE_MASK | HORN_BIT;

    /// Packs a siren stage (`0..=3`) and horn flag into a single wire byte.
    #[inline]
    pub const fn pack(stage: u8, horn: bool) -> u8 {
        (stage & STAGE_MASK) | if horn { HORN_BIT } else { 0 }
    }
}

/// Maximum valid value for [`VehiclePhysicsStateV2::roof_state`] (`0=closed, 1=opening, 2=open, 3=closing`).
pub const MAX_ROOF_STATE: u8 = 3;

/// Maximum valid value for [`VehiclePhysicsStateV2::landing_gear_state`]
/// (`0=deployed, 1=closing, 2=opening, 3=retracted, 4=broken`).
pub const MAX_LANDING_GEAR_STATE: u8 = 4;

/// Compact 16-byte V3.2 extended vehicle physics, damage, lighting, siren, and cosmetics state.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct VehiclePhysicsStateV2 {
    pub engine_health_q8: u8,
    pub body_health_q8: u8,
    pub fuel_q8: u8,
    pub tire_burst_mask: u8,
    pub broken_window_mask: u8,
    pub door_open_mask: u8,
    pub door_detached_mask: u8,
    /// Bitmask of [`vehicle_light_flags`].
    pub light_flags: u8,
    /// Packed siren stage (`0..=3`) + horn bit (`bit 2`), see [`vehicle_siren`].
    pub siren_stage: u8,
    pub roof_state: u8,
    pub dirt_level: u8,
    pub paint_primary: u8,
    pub paint_secondary: u8,
    pub paint_pearlescent: u8,
    pub rotor_rpm_q8: u8,
    pub landing_gear_state: u8,
}

impl VehiclePhysicsStateV2 {
    /// Returns the siren stage level (`0..=3`).
    #[inline]
    pub const fn siren_level(self) -> u8 {
        self.siren_stage & vehicle_siren::STAGE_MASK
    }

    /// Returns `true` if the siren horn bit is active.
    #[inline]
    pub const fn horn_active(self) -> bool {
        (self.siren_stage & vehicle_siren::HORN_BIT) != 0
    }

    /// Validates all bounded/bitmask fields.
    pub fn validate(&self) -> Result<(), ActionSyncError> {
        if (self.light_flags & !vehicle_light_flags::ALL_KNOWN) != 0 {
            return Err(ActionSyncError::InvalidFlags {
                field: "VehiclePhysicsStateV2::light_flags",
                bits: u16::from(self.light_flags),
            });
        }
        if (self.siren_stage & !vehicle_siren::ALL_KNOWN) != 0 {
            return Err(ActionSyncError::InvalidFlags {
                field: "VehiclePhysicsStateV2::siren_stage",
                bits: u16::from(self.siren_stage),
            });
        }
        if self.roof_state > MAX_ROOF_STATE {
            return Err(ActionSyncError::OutOfBounds {
                field: "VehiclePhysicsStateV2::roof_state",
            });
        }
        if self.landing_gear_state > MAX_LANDING_GEAR_STATE {
            return Err(ActionSyncError::OutOfBounds {
                field: "VehiclePhysicsStateV2::landing_gear_state",
            });
        }
        Ok(())
    }

    /// Encodes into a fixed 16-byte array after validating bounded fields.
    pub fn encode_array(&self) -> Result<[u8; VEHICLE_PHYSICS_V2_WIRE_SIZE], ActionSyncError> {
        self.validate()?;
        Ok([
            self.engine_health_q8,
            self.body_health_q8,
            self.fuel_q8,
            self.tire_burst_mask,
            self.broken_window_mask,
            self.door_open_mask,
            self.door_detached_mask,
            self.light_flags,
            self.siren_stage,
            self.roof_state,
            self.dirt_level,
            self.paint_primary,
            self.paint_secondary,
            self.paint_pearlescent,
            self.rotor_rpm_q8,
            self.landing_gear_state,
        ])
    }

    /// Appends the 16-byte wire representation to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ActionSyncError> {
        let arr = self.encode_array()?;
        out.extend_from_slice(&arr);
        Ok(())
    }

    /// Decodes from an exact 16-byte wire slice.
    pub fn decode(bytes: &[u8]) -> Result<Self, ActionSyncError> {
        if bytes.len() < VEHICLE_PHYSICS_V2_WIRE_SIZE {
            return Err(ActionSyncError::Truncated {
                needed: VEHICLE_PHYSICS_V2_WIRE_SIZE,
                remaining: bytes.len(),
            });
        }
        if bytes.len() > VEHICLE_PHYSICS_V2_WIRE_SIZE {
            return Err(ActionSyncError::TrailingBytes(
                bytes.len() - VEHICLE_PHYSICS_V2_WIRE_SIZE,
            ));
        }
        let state = Self {
            engine_health_q8: bytes[0],
            body_health_q8: bytes[1],
            fuel_q8: bytes[2],
            tire_burst_mask: bytes[3],
            broken_window_mask: bytes[4],
            door_open_mask: bytes[5],
            door_detached_mask: bytes[6],
            light_flags: bytes[7],
            siren_stage: bytes[8],
            roof_state: bytes[9],
            dirt_level: bytes[10],
            paint_primary: bytes[11],
            paint_secondary: bytes[12],
            paint_pearlescent: bytes[13],
            rotor_rpm_q8: bytes[14],
            landing_gear_state: bytes[15],
        };
        state.validate()?;
        Ok(state)
    }
}

/// Quantizes a float in `[0.0, max_val]` into `0..=255` (`NaN` / negative -> `0`).
#[inline]
pub fn quantize_q8(val: f32, max_val: f32) -> u8 {
    if !val.is_finite() || !max_val.is_finite() || max_val <= 0.0 {
        return 0;
    }
    ((val.clamp(0.0, max_val) / max_val) * 255.0).round() as u8
}

/// Dequantizes a `0..=255` value back into `[0.0, max_val]`.
#[inline]
pub fn dequantize_q8(q: u8, max_val: f32) -> f32 {
    if !max_val.is_finite() || max_val <= 0.0 {
        return 0.0;
    }
    (f32::from(q) / 255.0) * max_val
}

/// Directed parent->child entity attachment edge (tow trucks, trailers, hand props, riding on boats/trucks).
///
/// Wire layout (27 bytes, little-endian):
/// - `child_net_id: u32`
/// - `parent_net_id: u32`
/// - `bone_index: u16`
/// - `local_offset: [f32; 3]` (12 bytes)
/// - `local_rot_q40: [u8; 5]` (40-bit smallest-three unit quaternion from [`pack_quat_40`])
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct EntityAttachmentEdge {
    pub child_net_id: NetEntityId,
    pub parent_net_id: NetEntityId,
    pub bone_index: u16,
    pub local_offset: [f32; 3],
    pub local_rot_q40: [u8; 5],
}

impl EntityAttachmentEdge {
    /// Constructs an attachment edge, packing `local_quat` via [`pack_quat_40`].
    pub fn from_quat(
        child_net_id: NetEntityId,
        parent_net_id: NetEntityId,
        bone_index: u16,
        local_offset: [f32; 3],
        local_quat: [f32; 4],
    ) -> Result<Self, ActionSyncError> {
        let edge = Self {
            child_net_id,
            parent_net_id,
            bone_index,
            local_offset,
            local_rot_q40: pack_quat_40(local_quat),
        };
        edge.validate()?;
        Ok(edge)
    }

    /// Unpacks [`Self::local_rot_q40`] into a unit quaternion `[x, y, z, w]`.
    #[inline]
    pub fn local_quat(&self) -> [f32; 4] {
        unpack_quat_40(self.local_rot_q40)
    }

    /// Validates entity IDs, non-self-attachment, finite bounded offset, and reserved q40 bits.
    pub fn validate(&self) -> Result<(), ActionSyncError> {
        if !self.child_net_id.is_valid() {
            return Err(ActionSyncError::InvalidEntityId {
                field: "EntityAttachmentEdge::child_net_id",
            });
        }
        if !self.parent_net_id.is_valid() {
            return Err(ActionSyncError::InvalidEntityId {
                field: "EntityAttachmentEdge::parent_net_id",
            });
        }
        if self.child_net_id == self.parent_net_id {
            return Err(ActionSyncError::SelfAttachment(self.child_net_id));
        }
        validate_vec3(
            self.local_offset,
            MAX_ATTACHMENT_OFFSET_M,
            "EntityAttachmentEdge::local_offset",
        )?;
        if (self.local_rot_q40[4] & 0xC0) != 0 {
            return Err(ActionSyncError::InvalidFlags {
                field: "EntityAttachmentEdge::local_rot_q40",
                bits: u16::from(self.local_rot_q40[4]),
            });
        }
        Ok(())
    }

    /// Encodes into a fixed 27-byte array.
    pub fn encode_array(&self) -> Result<[u8; ENTITY_ATTACHMENT_EDGE_WIRE_SIZE], ActionSyncError> {
        self.validate()?;
        let mut out = [0u8; ENTITY_ATTACHMENT_EDGE_WIRE_SIZE];
        out[0..4].copy_from_slice(&self.child_net_id.raw().to_le_bytes());
        out[4..8].copy_from_slice(&self.parent_net_id.raw().to_le_bytes());
        out[8..10].copy_from_slice(&self.bone_index.to_le_bytes());
        out[10..14].copy_from_slice(&self.local_offset[0].to_le_bytes());
        out[14..18].copy_from_slice(&self.local_offset[1].to_le_bytes());
        out[18..22].copy_from_slice(&self.local_offset[2].to_le_bytes());
        out[22..27].copy_from_slice(&self.local_rot_q40);
        Ok(out)
    }

    /// Appends the 27-byte wire representation to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ActionSyncError> {
        let arr = self.encode_array()?;
        out.extend_from_slice(&arr);
        Ok(())
    }

    /// Decodes from an exact 27-byte wire slice.
    pub fn decode(bytes: &[u8]) -> Result<Self, ActionSyncError> {
        let mut cursor = SliceReader::new(bytes);
        let child_net_id = NetEntityId(cursor.read_u32()?);
        let parent_net_id = NetEntityId(cursor.read_u32()?);
        let bone_index = cursor.read_u16()?;
        let local_offset = [cursor.read_f32()?, cursor.read_f32()?, cursor.read_f32()?];
        let local_rot_q40 = cursor.read_array::<5>()?;
        cursor.finish()?;
        let edge = Self {
            child_net_id,
            parent_net_id,
            bone_index,
            local_offset,
            local_rot_q40,
        };
        edge.validate()?;
        Ok(edge)
    }
}

/// Synchronized world explosion event with strict coordinate, scale, and radius bounds.
///
/// Wire layout (28 bytes, little-endian):
/// - `source_player: u16`
/// - `explosion_type: u8`
/// - `flags: u8` (`bit 0 = audible`, `bit 1 = invisible`)
/// - `pos: [f32; 3]` (12 bytes)
/// - `damage_scale: f32` (4 bytes)
/// - `radius: f32` (4 bytes)
/// - `camera_shake: f32` (4 bytes)
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SyncedExplosionEvent {
    pub source_player: PlayerId,
    pub explosion_type: u8,
    pub pos: [f32; 3],
    pub damage_scale: f32,
    pub radius: f32,
    pub audible: bool,
    pub invisible: bool,
    pub camera_shake: f32,
}

impl SyncedExplosionEvent {
    /// Validates all coordinates, scales, radius, and type bounds.
    pub fn validate(&self) -> Result<(), ActionSyncError> {
        if self.explosion_type > MAX_EXPLOSION_TYPE {
            return Err(ActionSyncError::OutOfBounds {
                field: "SyncedExplosionEvent::explosion_type",
            });
        }
        validate_vec3(self.pos, MAX_ACTION_COORD_ABS, "SyncedExplosionEvent::pos")?;
        validate_non_negative_f32(
            self.damage_scale,
            MAX_EXPLOSION_DAMAGE_SCALE,
            "SyncedExplosionEvent::damage_scale",
        )?;
        validate_non_negative_f32(
            self.radius,
            MAX_EXPLOSION_RADIUS_M,
            "SyncedExplosionEvent::radius",
        )?;
        validate_non_negative_f32(
            self.camera_shake,
            MAX_EXPLOSION_CAMERA_SHAKE,
            "SyncedExplosionEvent::camera_shake",
        )?;
        Ok(())
    }

    /// Encodes into a fixed 28-byte array.
    pub fn encode_array(&self) -> Result<[u8; SYNCED_EXPLOSION_WIRE_SIZE], ActionSyncError> {
        self.validate()?;
        let mut flags = 0u8;
        if self.audible {
            flags |= EXPLOSION_FLAG_AUDIBLE;
        }
        if self.invisible {
            flags |= EXPLOSION_FLAG_INVISIBLE;
        }
        let mut out = [0u8; SYNCED_EXPLOSION_WIRE_SIZE];
        out[0..2].copy_from_slice(&self.source_player.raw().to_le_bytes());
        out[2] = self.explosion_type;
        out[3] = flags;
        out[4..8].copy_from_slice(&self.pos[0].to_le_bytes());
        out[8..12].copy_from_slice(&self.pos[1].to_le_bytes());
        out[12..16].copy_from_slice(&self.pos[2].to_le_bytes());
        out[16..20].copy_from_slice(&self.damage_scale.to_le_bytes());
        out[20..24].copy_from_slice(&self.radius.to_le_bytes());
        out[24..28].copy_from_slice(&self.camera_shake.to_le_bytes());
        Ok(out)
    }

    /// Appends the 28-byte wire representation to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ActionSyncError> {
        let arr = self.encode_array()?;
        out.extend_from_slice(&arr);
        Ok(())
    }

    /// Decodes from an exact 28-byte wire slice.
    pub fn decode(bytes: &[u8]) -> Result<Self, ActionSyncError> {
        let mut cursor = SliceReader::new(bytes);
        let source_player = PlayerId(cursor.read_u16()?);
        let explosion_type = cursor.read_u8()?;
        let flags = cursor.read_u8()?;
        if (flags & !EXPLOSION_FLAGS_KNOWN) != 0 {
            return Err(ActionSyncError::InvalidFlags {
                field: "SyncedExplosionEvent::flags",
                bits: u16::from(flags),
            });
        }
        let pos = [cursor.read_f32()?, cursor.read_f32()?, cursor.read_f32()?];
        let damage_scale = cursor.read_f32()?;
        let radius = cursor.read_f32()?;
        let camera_shake = cursor.read_f32()?;
        cursor.finish()?;
        let ev = Self {
            source_player,
            explosion_type,
            pos,
            damage_scale,
            radius,
            audible: (flags & EXPLOSION_FLAG_AUDIBLE) != 0,
            invisible: (flags & EXPLOSION_FLAG_INVISIBLE) != 0,
            camera_shake,
        };
        ev.validate()?;
        Ok(ev)
    }
}

/// Synchronized thrown/launched projectile event (grenades, rockets, flares, molotovs).
///
/// Wire layout (40 bytes, little-endian):
/// - `shooter_id: u16`
/// - `weapon_hash: u32`
/// - `projectile_hash: u32`
/// - `origin: [f32; 3]` (12 bytes)
/// - `velocity: [f32; 3]` (12 bytes)
/// - `target_net_id: u32` (`0` = `None`)
/// - `fuse_ms: u16`
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SyncedProjectileEvent {
    pub shooter_id: PlayerId,
    pub weapon_hash: u32,
    pub projectile_hash: u32,
    pub origin: [f32; 3],
    pub velocity: [f32; 3],
    pub target_net_id: Option<NetEntityId>,
    pub fuse_ms: u16,
}

impl SyncedProjectileEvent {
    /// Validates origin, velocity magnitude, target entity ID, and fuse duration.
    pub fn validate(&self) -> Result<(), ActionSyncError> {
        validate_vec3(
            self.origin,
            MAX_ACTION_COORD_ABS,
            "SyncedProjectileEvent::origin",
        )?;
        if !self.velocity.iter().all(|v| v.is_finite()) {
            return Err(ActionSyncError::NonFiniteFloat);
        }
        let speed_sq = self.velocity[0] * self.velocity[0]
            + self.velocity[1] * self.velocity[1]
            + self.velocity[2] * self.velocity[2];
        if !speed_sq.is_finite() || speed_sq > MAX_PROJECTILE_SPEED_MPS * MAX_PROJECTILE_SPEED_MPS {
            return Err(ActionSyncError::OutOfBounds {
                field: "SyncedProjectileEvent::velocity",
            });
        }
        if let Some(target) = self.target_net_id
            && !target.is_valid()
        {
            return Err(ActionSyncError::InvalidEntityId {
                field: "SyncedProjectileEvent::target_net_id",
            });
        }
        if self.fuse_ms > MAX_PROJECTILE_FUSE_MS {
            return Err(ActionSyncError::OutOfBounds {
                field: "SyncedProjectileEvent::fuse_ms",
            });
        }
        Ok(())
    }

    /// Encodes into a fixed 40-byte array.
    pub fn encode_array(&self) -> Result<[u8; SYNCED_PROJECTILE_WIRE_SIZE], ActionSyncError> {
        self.validate()?;
        let mut out = [0u8; SYNCED_PROJECTILE_WIRE_SIZE];
        out[0..2].copy_from_slice(&self.shooter_id.raw().to_le_bytes());
        out[2..6].copy_from_slice(&self.weapon_hash.to_le_bytes());
        out[6..10].copy_from_slice(&self.projectile_hash.to_le_bytes());
        out[10..14].copy_from_slice(&self.origin[0].to_le_bytes());
        out[14..18].copy_from_slice(&self.origin[1].to_le_bytes());
        out[18..22].copy_from_slice(&self.origin[2].to_le_bytes());
        out[22..26].copy_from_slice(&self.velocity[0].to_le_bytes());
        out[26..30].copy_from_slice(&self.velocity[1].to_le_bytes());
        out[30..34].copy_from_slice(&self.velocity[2].to_le_bytes());
        let target_raw = self.target_net_id.map_or(0u32, NetEntityId::raw);
        out[34..38].copy_from_slice(&target_raw.to_le_bytes());
        out[38..40].copy_from_slice(&self.fuse_ms.to_le_bytes());
        Ok(out)
    }

    /// Appends the 40-byte wire representation to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ActionSyncError> {
        let arr = self.encode_array()?;
        out.extend_from_slice(&arr);
        Ok(())
    }

    /// Decodes from an exact 40-byte wire slice.
    pub fn decode(bytes: &[u8]) -> Result<Self, ActionSyncError> {
        let mut cursor = SliceReader::new(bytes);
        let shooter_id = PlayerId(cursor.read_u16()?);
        let weapon_hash = cursor.read_u32()?;
        let projectile_hash = cursor.read_u32()?;
        let origin = [cursor.read_f32()?, cursor.read_f32()?, cursor.read_f32()?];
        let velocity = [cursor.read_f32()?, cursor.read_f32()?, cursor.read_f32()?];
        let raw_target = cursor.read_u32()?;
        let target_net_id = (raw_target != 0).then_some(NetEntityId(raw_target));
        let fuse_ms = cursor.read_u16()?;
        cursor.finish()?;
        let ev = Self {
            shooter_id,
            weapon_hash,
            projectile_hash,
            origin,
            velocity,
            target_net_id,
            fuse_ms,
        };
        ev.validate()?;
        Ok(ev)
    }
}

/// Full deterministic traffic-light cycle length (`30 s` = `12 s Green + 3 s Yellow + 15 s Red`).
pub const TRAFFIC_LIGHT_CYCLE_MS: u64 = 30_000;
/// Duration of the `Green` phase (`12 s`).
pub const TRAFFIC_LIGHT_GREEN_MS: u64 = 12_000;
/// Duration of the `Yellow` phase (`3 s`).
pub const TRAFFIC_LIGHT_YELLOW_MS: u64 = 3_000;
/// Half-cycle offset separating orthogonal intersection axes (`15 s`).
const TRAFFIC_LIGHT_ORTHO_OFFSET_MS: u64 = 15_000;
/// Green-wave stagger between distinct intersection pairs (`5 s`).
const TRAFFIC_LIGHT_PAIR_STAGGER_MS: u64 = 5_000;

/// Deterministic zero-bandwidth traffic-light phase derived purely from synchronized server epoch.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TrafficLightPhase {
    Green = 0,
    Yellow = 1,
    Red = 2,
}

impl TrafficLightPhase {
    /// Computes the deterministic traffic-light phase for `intersection_group` at `epoch_ms`.
    ///
    /// Orthogonal pairs `(2k, 2k + 1)` are shifted by half a cycle (`15 s`) so cross-streets
    /// never show simultaneous `Green`/`Yellow`, while distinct intersection pairs stagger by `5 s`.
    #[inline]
    pub const fn from_server_epoch_ms(epoch_ms: u64, intersection_group: u8) -> Self {
        let pos = Self::cycle_pos_ms(epoch_ms, intersection_group);
        if pos < TRAFFIC_LIGHT_GREEN_MS {
            Self::Green
        } else if pos < TRAFFIC_LIGHT_GREEN_MS + TRAFFIC_LIGHT_YELLOW_MS {
            Self::Yellow
        } else {
            Self::Red
        }
    }

    /// Returns milliseconds remaining until the next phase transition for `intersection_group`.
    #[inline]
    pub const fn remaining_ms_in_phase(epoch_ms: u64, intersection_group: u8) -> u64 {
        let pos = Self::cycle_pos_ms(epoch_ms, intersection_group);
        if pos < TRAFFIC_LIGHT_GREEN_MS {
            TRAFFIC_LIGHT_GREEN_MS - pos
        } else if pos < TRAFFIC_LIGHT_GREEN_MS + TRAFFIC_LIGHT_YELLOW_MS {
            (TRAFFIC_LIGHT_GREEN_MS + TRAFFIC_LIGHT_YELLOW_MS) - pos
        } else {
            TRAFFIC_LIGHT_CYCLE_MS - pos
        }
    }

    #[inline]
    const fn cycle_pos_ms(epoch_ms: u64, intersection_group: u8) -> u64 {
        let pair_idx = (intersection_group >> 1) as u64;
        let axis = (intersection_group & 1) as u64;
        let phase_offset = (pair_idx
            .wrapping_mul(TRAFFIC_LIGHT_PAIR_STAGGER_MS)
            .wrapping_add(axis * TRAFFIC_LIGHT_ORTHO_OFFSET_MS))
            % TRAFFIC_LIGHT_CYCLE_MS;
        (epoch_ms % TRAFFIC_LIGHT_CYCLE_MS + phase_offset) % TRAFFIC_LIGHT_CYCLE_MS
    }
}

// ---- Internal validation & slice reading helpers ----

#[inline]
fn validate_vec3(v: [f32; 3], max_abs: f32, field: &'static str) -> Result<(), ActionSyncError> {
    for axis in v {
        if !axis.is_finite() {
            return Err(ActionSyncError::NonFiniteFloat);
        }
        if axis.abs() > max_abs {
            return Err(ActionSyncError::OutOfBounds { field });
        }
    }
    Ok(())
}

#[inline]
fn validate_non_negative_f32(
    val: f32,
    max_val: f32,
    field: &'static str,
) -> Result<(), ActionSyncError> {
    if !val.is_finite() {
        return Err(ActionSyncError::NonFiniteFloat);
    }
    if val < 0.0 || val > max_val {
        return Err(ActionSyncError::OutOfBounds { field });
    }
    Ok(())
}

fn quantize_aim_point(pt: [f32; 3]) -> Result<[i32; 3], ActionSyncError> {
    validate_vec3(pt, MAX_ACTION_COORD_ABS, "PedActionStateV2::aim_target")?;
    Ok([
        (pt[0] * AIM_QUANT_SCALE).round() as i32,
        (pt[1] * AIM_QUANT_SCALE).round() as i32,
        (pt[2] * AIM_QUANT_SCALE).round() as i32,
    ])
}

fn quantize_impulse(imp: [f32; 3]) -> Result<[i16; 3], ActionSyncError> {
    validate_vec3(imp, MAX_HIT_IMPULSE_ABS, "HitReaction::impulse")?;
    Ok([
        (imp[0] * IMPULSE_QUANT_SCALE).round() as i16,
        (imp[1] * IMPULSE_QUANT_SCALE).round() as i16,
        (imp[2] * IMPULSE_QUANT_SCALE).round() as i16,
    ])
}

struct SliceReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SliceReader<'a> {
    #[inline]
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], ActionSyncError> {
        let remaining = self.buf.len().saturating_sub(self.pos);
        if remaining < N {
            return Err(ActionSyncError::Truncated {
                needed: N,
                remaining,
            });
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.pos..self.pos + N]);
        self.pos += N;
        Ok(out)
    }

    #[inline]
    fn read_u8(&mut self) -> Result<u8, ActionSyncError> {
        Ok(self.read_array::<1>()?[0])
    }

    #[inline]
    fn read_u16(&mut self) -> Result<u16, ActionSyncError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    #[inline]
    fn read_i16(&mut self) -> Result<i16, ActionSyncError> {
        Ok(i16::from_le_bytes(self.read_array::<2>()?))
    }

    #[inline]
    fn read_u32(&mut self) -> Result<u32, ActionSyncError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    #[inline]
    fn read_i32(&mut self) -> Result<i32, ActionSyncError> {
        Ok(i32::from_le_bytes(self.read_array::<4>()?))
    }

    #[inline]
    fn read_f32(&mut self) -> Result<f32, ActionSyncError> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    #[inline]
    fn finish(self) -> Result<(), ActionSyncError> {
        let rem = self.buf.len().saturating_sub(self.pos);
        if rem != 0 {
            return Err(ActionSyncError::TrailingBytes(rem));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::quat_angular_error_rad;

    #[test]
    fn ped_action_state_v2_roundtrip_minimal_and_full() {
        let minimal = PedActionStateV2 {
            flags: PedActionFlags::JUMPING | PedActionFlags::CROUCHING,
            aim_target: None,
            weapon_hash: 0x1b06_d571,
            hit_reaction: None,
        };
        let bytes = minimal.encode().expect("encode minimal");
        assert_eq!(bytes.len(), 7);
        let decoded = PedActionStateV2::decode(&bytes).expect("decode minimal");
        assert_eq!(decoded, minimal);

        let full = PedActionStateV2 {
            flags: PedActionFlags::AIMING | PedActionFlags::IN_COVER | PedActionFlags::RELOADING,
            aim_target: Some([123.456, -987.654, 42.125]),
            weapon_hash: 0x83bf_0278,
            hit_reaction: Some(HitReaction {
                bone_index: 31086,
                impulse: [12.34, -5.67, 0.89],
            }),
        };
        let full_bytes = full.encode().expect("encode full");
        assert_eq!(full_bytes.len(), 27);
        let full_dec = PedActionStateV2::decode(&full_bytes).expect("decode full");
        assert_eq!(full_dec.flags, full.flags);
        assert_eq!(full_dec.weapon_hash, full.weapon_hash);
        let aim = full_dec.aim_target.expect("aim_target present");
        for i in 0..3 {
            assert!((aim[i] - full.aim_target.unwrap()[i]).abs() <= 0.0011);
        }
        let hr = full_dec.hit_reaction.expect("hit_reaction present");
        assert_eq!(hr.bone_index, 31086);
        for i in 0..3 {
            assert!((hr.impulse[i] - full.hit_reaction.unwrap().impulse[i]).abs() <= 0.011);
        }
    }

    #[test]
    fn ped_action_state_v2_rejects_nan_inf_bounds_and_malformed_wire() {
        let nan_aim = PedActionStateV2 {
            aim_target: Some([f32::NAN, 0.0, 0.0]),
            ..Default::default()
        };
        assert_eq!(nan_aim.encode(), Err(ActionSyncError::NonFiniteFloat));

        let inf_hit = PedActionStateV2 {
            hit_reaction: Some(HitReaction {
                bone_index: 1,
                impulse: [0.0, f32::INFINITY, 0.0],
            }),
            ..Default::default()
        };
        assert_eq!(inf_hit.encode(), Err(ActionSyncError::NonFiniteFloat));

        let oob_aim = PedActionStateV2 {
            aim_target: Some([25_000.0, 0.0, 0.0]),
            ..Default::default()
        };
        assert!(matches!(
            oob_aim.encode(),
            Err(ActionSyncError::OutOfBounds { .. })
        ));

        // Unknown reserved flag bit on wire.
        let mut bad_flags = PedActionStateV2::default().encode().unwrap();
        bad_flags[0..2].copy_from_slice(&0x8000u16.to_le_bytes());
        assert!(matches!(
            PedActionStateV2::decode(&bad_flags),
            Err(ActionSyncError::InvalidFlags { .. })
        ));

        // Trailing bytes rejected.
        let mut trailing = PedActionStateV2::default().encode().unwrap();
        trailing.push(0xAA);
        assert_eq!(
            PedActionStateV2::decode(&trailing),
            Err(ActionSyncError::TrailingBytes(1))
        );

        // Truncated buffer rejected.
        assert!(matches!(
            PedActionStateV2::decode(&[0u8; 3]),
            Err(ActionSyncError::Truncated { .. })
        ));

        // Out-of-bounds quantized aim coord on wire rejected.
        let mut oob_wire = PedActionStateV2 {
            aim_target: Some([1.0, 2.0, 3.0]),
            ..Default::default()
        }
        .encode()
        .unwrap();
        oob_wire[7..11].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(matches!(
            PedActionStateV2::decode(&oob_wire),
            Err(ActionSyncError::OutOfBounds { .. })
        ));
    }

    #[test]
    fn vehicle_physics_state_v2_roundtrip_and_guards() {
        let st = VehiclePhysicsStateV2 {
            engine_health_q8: quantize_q8(850.0, 1000.0),
            body_health_q8: quantize_q8(920.0, 1000.0),
            fuel_q8: quantize_q8(64.5, 100.0),
            tire_burst_mask: 0b0000_0101,
            broken_window_mask: 0b0001_0010,
            door_open_mask: 0b0000_0011,
            door_detached_mask: 0b0000_0100,
            light_flags: vehicle_light_flags::HEADLIGHT
                | vehicle_light_flags::BRAKE
                | vehicle_light_flags::INDICATOR_LEFT,
            siren_stage: vehicle_siren::pack(2, true),
            roof_state: 2,
            dirt_level: 140,
            paint_primary: 27,
            paint_secondary: 0,
            paint_pearlescent: 111,
            rotor_rpm_q8: 200,
            landing_gear_state: 3,
        };
        assert_eq!(st.siren_level(), 2);
        assert!(st.horn_active());

        let wire = st.encode_array().expect("encode vehicle");
        assert_eq!(wire.len(), VEHICLE_PHYSICS_V2_WIRE_SIZE);
        let dec = VehiclePhysicsStateV2::decode(&wire).expect("decode vehicle");
        assert_eq!(dec, st);

        // Reject invalid light flags, siren bits, roof state, landing gear state.
        let mut bad_light = wire;
        bad_light[7] = 0x80;
        assert!(matches!(
            VehiclePhysicsStateV2::decode(&bad_light),
            Err(ActionSyncError::InvalidFlags { .. })
        ));
        let mut bad_siren = wire;
        bad_siren[8] = 0x08;
        assert!(matches!(
            VehiclePhysicsStateV2::decode(&bad_siren),
            Err(ActionSyncError::InvalidFlags { .. })
        ));
        let mut bad_roof = wire;
        bad_roof[9] = 4;
        assert!(matches!(
            VehiclePhysicsStateV2::decode(&bad_roof),
            Err(ActionSyncError::OutOfBounds { .. })
        ));
        let mut bad_gear = wire;
        bad_gear[15] = 5;
        assert!(matches!(
            VehiclePhysicsStateV2::decode(&bad_gear),
            Err(ActionSyncError::OutOfBounds { .. })
        ));
        assert!(matches!(
            VehiclePhysicsStateV2::decode(&wire[..10]),
            Err(ActionSyncError::Truncated { .. })
        ));
    }

    #[test]
    fn entity_attachment_edge_roundtrip_and_guards() {
        let q = [
            0.0,
            0.0,
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
        ];
        let edge = EntityAttachmentEdge::from_quat(
            NetEntityId(101),
            NetEntityId(55),
            24818,
            [0.5, -2.25, 1.1],
            q,
        )
        .expect("construct edge");

        let wire = edge.encode_array().expect("encode edge");
        assert_eq!(wire.len(), ENTITY_ATTACHMENT_EDGE_WIRE_SIZE);
        let dec = EntityAttachmentEdge::decode(&wire).expect("decode edge");
        assert_eq!(dec, edge);
        assert!(quat_angular_error_rad(dec.local_quat(), q) < 0.002);

        // Self-attachment rejected.
        assert_eq!(
            EntityAttachmentEdge::from_quat(
                NetEntityId(7),
                NetEntityId(7),
                0,
                [0.0; 3],
                [0.0, 0.0, 0.0, 1.0],
            ),
            Err(ActionSyncError::SelfAttachment(NetEntityId(7)))
        );

        // NaN offset rejected.
        assert_eq!(
            EntityAttachmentEdge::from_quat(
                NetEntityId(1),
                NetEntityId(2),
                0,
                [f32::NAN, 0.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ),
            Err(ActionSyncError::NonFiniteFloat)
        );

        // Reserved q40 top bits rejected on decode.
        let mut bad_q40 = wire;
        bad_q40[26] |= 0x80;
        assert!(matches!(
            EntityAttachmentEdge::decode(&bad_q40),
            Err(ActionSyncError::InvalidFlags { .. })
        ));
    }

    #[test]
    fn explosion_and_projectile_roundtrip_and_fuzz_guards() {
        let exp = SyncedExplosionEvent {
            source_player: PlayerId(12),
            explosion_type: 4,
            pos: [100.0, -250.5, 31.25],
            damage_scale: 1.5,
            radius: 12.0,
            audible: true,
            invisible: false,
            camera_shake: 0.75,
        };
        let exp_wire = exp.encode_array().expect("encode explosion");
        assert_eq!(exp_wire.len(), SYNCED_EXPLOSION_WIRE_SIZE);
        assert_eq!(
            SyncedExplosionEvent::decode(&exp_wire).expect("decode explosion"),
            exp
        );

        let mut bad_exp = exp;
        bad_exp.radius = -1.0;
        assert!(matches!(
            bad_exp.encode_array(),
            Err(ActionSyncError::OutOfBounds { .. })
        ));
        bad_exp.radius = f32::NAN;
        assert_eq!(bad_exp.encode_array(), Err(ActionSyncError::NonFiniteFloat));

        let proj = SyncedProjectileEvent {
            shooter_id: PlayerId(9),
            weapon_hash: 0x93e2_20bd,
            projectile_hash: 0x1111_2222,
            origin: [10.0, 20.0, 30.0],
            velocity: [15.0, -10.0, 8.5],
            target_net_id: Some(NetEntityId(404)),
            fuse_ms: 3500,
        };
        let proj_wire = proj.encode_array().expect("encode projectile");
        assert_eq!(proj_wire.len(), SYNCED_PROJECTILE_WIRE_SIZE);
        assert_eq!(
            SyncedProjectileEvent::decode(&proj_wire).expect("decode projectile"),
            proj
        );

        let mut fast_proj = proj;
        fast_proj.velocity = [3000.0, 0.0, 0.0];
        assert!(matches!(
            fast_proj.encode_array(),
            Err(ActionSyncError::OutOfBounds { .. })
        ));

        let mut nan_proj = proj;
        nan_proj.origin[2] = f32::NEG_INFINITY;
        assert_eq!(
            nan_proj.encode_array(),
            Err(ActionSyncError::NonFiniteFloat)
        );
    }

    #[test]
    fn traffic_light_phase_is_deterministic_and_orthogonal() {
        // Group 0 (North-South) and Group 1 (East-West) must never both be Green or Yellow.
        for t in (0..60_000u64).step_by(250) {
            let ns = TrafficLightPhase::from_server_epoch_ms(t, 0);
            let ew = TrafficLightPhase::from_server_epoch_ms(t, 1);
            assert!(
                !(ns != TrafficLightPhase::Red && ew != TrafficLightPhase::Red),
                "conflicting non-red lights at t={t}ms: ns={ns:?}, ew={ew:?}"
            );
            // Cross-client determinism check: identical inputs always yield identical output.
            assert_eq!(ns, TrafficLightPhase::from_server_epoch_ms(t, 0));
            assert_eq!(ew, TrafficLightPhase::from_server_epoch_ms(t, 1));
        }

        // Exact phase boundaries for group 0.
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(0, 0),
            TrafficLightPhase::Green
        );
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(11_999, 0),
            TrafficLightPhase::Green
        );
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(12_000, 0),
            TrafficLightPhase::Yellow
        );
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(14_999, 0),
            TrafficLightPhase::Yellow
        );
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(15_000, 0),
            TrafficLightPhase::Red
        );
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(29_999, 0),
            TrafficLightPhase::Red
        );
        assert_eq!(
            TrafficLightPhase::from_server_epoch_ms(30_000, 0),
            TrafficLightPhase::Green
        );
    }
}

//! Fas c world synchronization, combat lag-compensation, environment, and RP character types.

use crate::types::{NetEntityId, PlayerId};

/// Maximum seat occupancy entries encoded in a single [`VehicleState`].
pub const MAX_VEHICLE_SEATS: usize = 16;

/// Maximum [`VehicleState`] records per unreliable `VehicleSnapshot` datagram (MTU safe:
/// `25 + 9 * 121 = 1114 <= 1200` B guaranteed even with all `MAX_VEHICLE_SEATS = 16` seats filled).
pub const MAX_VEHICLES_PER_SNAPSHOT_PACKET: usize = 9;

/// Bitflags for [`VehicleState::flags`].
pub mod vehicle_flags {
    pub const HEADLIGHTS: u16 = 1 << 0;
    pub const HIGHBEAMS: u16 = 1 << 1;
    pub const SIREN_LIGHTS: u16 = 1 << 2;
    pub const SIREN_AUDIO: u16 = 1 << 3;
    pub const BRAKE_LIGHTS: u16 = 1 << 4;
    pub const ENGINE_ON: u16 = 1 << 5;
    pub const LOCKED: u16 = 1 << 6;
}

/// Full 6-DOF networked vehicle state (quaternion rotation, angular velocity, steering,
/// lights/siren, and multi-seat occupancy).
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleState {
    pub net_id: NetEntityId,
    pub owner: PlayerId,
    pub model: u64,
    pub pos: [f32; 3],
    /// Unit quaternion `[x, y, z, w]`.
    pub rot_quat: [f32; 4],
    pub vel: [f32; 3],
    pub ang_vel: [f32; 3],
    /// Front-wheel steering angle in radians.
    pub steer_angle: f32,
    /// [`vehicle_flags`] bitmask.
    pub flags: u16,
    /// Occupied `(seat_idx, occupant_player_id)` pairs (`0` = driver, `1..` = passengers).
    pub seat_occupants: Vec<(i8, PlayerId)>,
}

impl Default for VehicleState {
    fn default() -> Self {
        Self {
            net_id: NetEntityId::NONE,
            owner: PlayerId::NONE,
            model: 0,
            pos: [0.0; 3],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [0.0; 3],
            ang_vel: [0.0; 3],
            steer_angle: 0.0,
            flags: 0,
            seat_occupants: Vec::new(),
        }
    }
}

/// Authoritative notification that network ownership of `net_id` migrated to `new_owner`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnershipTransfer {
    pub net_id: NetEntityId,
    pub old_owner: PlayerId,
    pub new_owner: PlayerId,
    pub reason: String,
}

/// Client->server weapon discharge report validated against server lag-compensation history.
#[derive(Clone, Debug, PartialEq)]
pub struct WeaponFireEvent {
    pub shooter_id: PlayerId,
    pub shot_seq: u32,
    pub client_time_ms: u32,
    pub weapon_hash: u32,
    pub origin: [f32; 3],
    pub dir: [f32; 3],
    pub claimed_target: Option<PlayerId>,
    pub claimed_hit_pos: [f32; 3],
    pub headshot: bool,
}

/// Server-authoritative hit & damage confirmation broadcast after lag-comp validation.
#[derive(Clone, Debug, PartialEq)]
pub struct DamageAck {
    pub shot_seq: u32,
    pub shooter_id: PlayerId,
    pub victim_id: PlayerId,
    pub weapon_hash: u32,
    pub accepted: bool,
    pub damage: f32,
    pub remaining_health: f32,
    pub lethal: bool,
    pub hit_pos: [f32; 3],
}

/// Death notification triggering server-driven respawn flow.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerDied {
    pub player_id: PlayerId,
    pub killer_id: Option<PlayerId>,
    pub weapon_hash: u32,
    pub pos: [f32; 3],
}

/// Authoritative server-driven respawn directive.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerRespawn {
    pub player_id: PlayerId,
    pub pos: [f32; 3],
    pub heading: f32,
    pub ped_model: u64,
    pub health: f32,
}

/// Synchronized ped animation clip state.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimSync {
    pub player_id: PlayerId,
    pub dict_hash: u32,
    pub clip_hash: u32,
    pub phase: f32,
    pub speed: f32,
    pub flags: u32,
}

/// Networked world door lock & open ratio state.
#[derive(Clone, Debug, PartialEq)]
pub struct DoorState {
    pub door_hash: u32,
    pub locked: bool,
    pub open_ratio: f32,
}

/// Synchronized world clock, weather, and opt-in population control state.
///
/// `server_controls_population` defaults to `false` so local ambient NPCs, traffic,
/// and police remain active unless a server explicitly enables population control.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldEnvState {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weather_hash: u32,
    pub next_weather_hash: u32,
    pub transition_pct: f32,
    pub freeze_clock: bool,
    pub population_density: f32,
    pub server_controls_population: bool,
    /// Opt-in local SP wanted/police enable flag (`false` by default for RP servers).
    pub enable_wanted_police: bool,
}

impl Default for WorldEnvState {
    fn default() -> Self {
        Self {
            hour: 12,
            minute: 0,
            second: 0,
            weather_hash: 0x36a8_3d84, // CLEAR
            next_weather_hash: 0x36a8_3d84,
            transition_pct: 0.0,
            freeze_clock: false,
            population_density: 1.0,
            server_controls_population: false,
            enable_wanted_police: false,
        }
    }
}

/// Allowed RP appearance-modification shop categories.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ShopKind {
    Clothing = 0,
    Barber = 1,
}

impl ShopKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Clothing),
            1 => Some(Self::Barber),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clothing => "clothing",
            Self::Barber => "barber",
        }
    }
}

/// Server-registered shop zone required before a player may edit clothing or hair/beard.
#[derive(Clone, Debug, PartialEq)]
pub struct ShopZone {
    pub id: String,
    pub name: String,
    pub kind: ShopKind,
    pub pos: [f32; 3],
    pub radius: f32,
}

/// Persistent RP character identity & appearance (permanently locked after creation except
/// clothing/hair edits inside registered [`ShopZone`]s).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CharacterAppearance {
    pub first_name: String,
    pub last_name: String,
    pub ped_model: u64,
    pub hair_style: u16,
    pub hair_color: u8,
    pub beard_style: u16,
    pub top_drawable: u16,
    pub top_texture: u8,
    pub pants_drawable: u16,
    pub pants_texture: u8,
    pub shoes_drawable: u16,
    pub shoes_texture: u8,
    pub accessories_drawable: u16,
    pub accessories_texture: u8,
    /// Hat picked on its own, worn together with the accessory: 1-based index into the
    /// gender's Hats & Caps items, 0 = none. Sent after the older fields, so it is optional.
    pub hat: u16,
    /// Glasses picked on their own: 1-based index into the gender's Glasses items, 0 = none.
    pub glasses: u16,
    /// T-shirt worn under an open top: 1-based index into the gender's T-Shirts & Tops items,
    /// 0 = the plain white T-shirt.
    pub undershirt: u16,
    /// Outfit of a game character (any [`crate::ped_catalog`] model but the player bodies): the
    /// engine outfit hash it wears under any chosen pieces, 0 = its default outfit. Every client
    /// builds the same look from it. Sent after the older fields, so it is optional.
    pub outfit: u32,
}

impl CharacterAppearance {
    /// Compact JSON representation replicated via State Bags (`character:appearance`).
    pub fn to_state_bag_json(&self) -> String {
        format!(
            r#"{{"first":"{}","last":"{}","model":"0x{:016x}","hair":[{},{}],"beard":{},"top":[{},{}],"pants":[{},{}],"shoes":[{},{}],"acc":[{},{}],"hat":{},"glasses":{},"under":{},"outfit":{}}}"#,
            escape_json_inline(&self.first_name),
            escape_json_inline(&self.last_name),
            self.ped_model,
            self.hair_style,
            self.hair_color,
            self.beard_style,
            self.top_drawable,
            self.top_texture,
            self.pants_drawable,
            self.pants_texture,
            self.shoes_drawable,
            self.shoes_texture,
            self.accessories_drawable,
            self.accessories_texture,
            self.hat,
            self.glasses,
            self.undershirt,
            self.outfit,
        )
    }
}

/// One-time initial character creation request (rejected once locked for an Ed25519 `cta:` ID).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CharacterCreateRequest {
    pub appearance: CharacterAppearance,
}

/// Shop-gated appearance update request (`Clothing` or `Barber` zone required on server).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShopAppearanceRequest {
    pub shop_id: String,
    pub kind: ShopKind,
    pub hair_style: Option<u16>,
    pub hair_color: Option<u8>,
    pub beard_style: Option<u16>,
    pub top_drawable: Option<u16>,
    pub top_texture: Option<u8>,
    pub pants_drawable: Option<u16>,
    pub pants_texture: Option<u8>,
    pub shoes_drawable: Option<u16>,
    pub shoes_texture: Option<u8>,
    pub accessories_drawable: Option<u16>,
    pub accessories_texture: Option<u8>,
    /// See [`CharacterAppearance::hat`]; clothing stores only.
    pub hat: Option<u16>,
    /// See [`CharacterAppearance::glasses`]; clothing stores only.
    pub glasses: Option<u16>,
    /// See [`CharacterAppearance::undershirt`]; clothing stores only.
    pub undershirt: Option<u16>,
    /// See [`CharacterAppearance::outfit`]; clothing stores only.
    pub outfit: Option<u32>,
}

impl ShopAppearanceRequest {
    pub fn clothing(shop_id: impl Into<String>) -> Self {
        Self {
            shop_id: shop_id.into(),
            kind: ShopKind::Clothing,
            hair_style: None,
            hair_color: None,
            beard_style: None,
            top_drawable: None,
            top_texture: None,
            pants_drawable: None,
            pants_texture: None,
            shoes_drawable: None,
            shoes_texture: None,
            accessories_drawable: None,
            accessories_texture: None,
            hat: None,
            glasses: None,
            undershirt: None,
            outfit: None,
        }
    }

    pub fn barber(shop_id: impl Into<String>) -> Self {
        Self {
            shop_id: shop_id.into(),
            kind: ShopKind::Barber,
            hair_style: None,
            hair_color: None,
            beard_style: None,
            top_drawable: None,
            top_texture: None,
            pants_drawable: None,
            pants_texture: None,
            shoes_drawable: None,
            shoes_texture: None,
            accessories_drawable: None,
            accessories_texture: None,
            hat: None,
            glasses: None,
            undershirt: None,
            outfit: None,
        }
    }
}

/// Server reply to [`CharacterCreateRequest`] or [`ShopAppearanceRequest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CharacterResult {
    pub accepted: bool,
    pub locked: bool,
    pub appearance: Option<CharacterAppearance>,
    pub reason: String,
}

/// Maximum compressed voice frame payload bytes per LMP2 unreliable datagram (MTU safe).
pub const MAX_VOICE_PAYLOAD_BYTES: usize = 640;

/// Proximity voice talk distance presets (`Whisper` 3 m / `Normal` 12 m / `Shout` 30 m).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum VoiceRange {
    Whisper = 0,
    #[default]
    Normal = 1,
    Shout = 2,
}

impl VoiceRange {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Whisper),
            1 => Some(Self::Normal),
            2 => Some(Self::Shout),
            _ => None,
        }
    }

    /// Maximum audible proximity radius in meters.
    pub const fn max_distance_m(self) -> f32 {
        match self {
            Self::Whisper => 3.0,
            Self::Normal => 12.0,
            Self::Shout => 30.0,
        }
    }
}

/// Encrypted LMP2 unreliable positional/radio voice frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VoiceFrame {
    pub speaker_id: PlayerId,
    pub seq: u32,
    /// Codec identifier (`0 = Opus`, `1 = IMA-ADPCM`, `2 = PCM16`).
    pub codec_id: u8,
    pub sample_rate: u16,
    pub channels: u8,
    pub range: VoiceRange,
    /// `0` = 3D proximity voice; `> 0` = radio frequency channel ID.
    pub radio_freq: u32,
    pub data: Vec<u8>,
}

fn escape_json_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

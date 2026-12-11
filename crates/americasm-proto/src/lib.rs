//! Pure-Rust N-player multiplayer wire protocol (`LMP2` ChaCha20-Poly1305 AEAD +
//! Ed25519 identity + X25519 forward-secret handshake), State Bags, server browser/LAN
//! discovery, reliable UDP client transport, snapshot interpolation, and `multiplayer.ini`.
//!
//! Contains **zero** unsafe code and **zero** game-memory references.

#![forbid(unsafe_code)]

pub mod action_sync;
pub mod asi_sign;
pub mod browser;
pub mod client;
pub mod codec;
pub mod combat_sync;
pub mod compat;
pub mod config;
pub mod crypto;
pub mod game_weapons;
pub mod identity;
pub mod impair;
pub mod interp;
pub mod lmp3;
pub mod net_timeline;
pub mod ped_catalog;
pub mod quant;
pub mod reliability;
pub mod state_bag;
pub mod sync;
pub mod types;

pub use action_sync::{
    ActionSyncError, ENTITY_ATTACHMENT_EDGE_WIRE_SIZE, EntityAttachmentEdge, HitReaction,
    MAX_ACTION_COORD_ABS, MAX_ATTACHMENT_OFFSET_M, MAX_EXPLOSION_CAMERA_SHAKE,
    MAX_EXPLOSION_DAMAGE_SCALE, MAX_EXPLOSION_RADIUS_M, MAX_EXPLOSION_TYPE, MAX_HIT_IMPULSE_ABS,
    MAX_LANDING_GEAR_STATE, MAX_PROJECTILE_FUSE_MS, MAX_PROJECTILE_SPEED_MPS, MAX_ROOF_STATE,
    PedActionFlags, PedActionStateV2, SYNCED_EXPLOSION_WIRE_SIZE, SYNCED_PROJECTILE_WIRE_SIZE,
    SyncedExplosionEvent, SyncedProjectileEvent, TRAFFIC_LIGHT_CYCLE_MS, TRAFFIC_LIGHT_GREEN_MS,
    TRAFFIC_LIGHT_YELLOW_MS, TrafficLightPhase, VEHICLE_PHYSICS_V2_WIRE_SIZE,
    VehiclePhysicsStateV2, dequantize_q8, quantize_q8, vehicle_light_flags, vehicle_siren,
};
pub use asi_sign::{
    ASI_RELEASE_DOMAIN, AsiReleaseSignature, AsiSignError, MAX_ASI_FILENAME_LEN,
    MAX_ASI_SIDECAR_BYTES, MAX_ASI_VERSION_LEN, asi_release_transcript, sign_asi_bytes,
    sign_asi_file, verify_asi_bytes, verify_asi_file_with_sidecar,
};
pub use browser::{
    DEFAULT_MASTERLIST_PORT, HEARTBEAT_MAX_SKEW_SECS, LanServerEntry, ServerListing,
    SignedHeartbeat, discover_lan_servers, encode_server_listings_json, parse_server_listings_json,
};
pub use client::{
    ClientEvent, ClientSession, ClientSummary, ClientTransport, ConnectionStatus,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IDLE_TIMEOUT, InterpStats, MAX_REMOTE_PLAYERS, PollOutput,
    TransportError, WorldSyncEvent, normalize_server_endpoint,
};
pub use codec::{
    CodecError, DecodedPacket, MAX_COMPACT_STATES_PER_PACKET, MAX_COMPACT_VEHICLES_PER_PACKET,
    MAX_STATE_BAGS_PER_BATCH, SkippedPacket, append_compact_player_state_wire,
    append_compact_vehicle_state_wire, append_player_state_wire, begin_compact_state_snapshot,
    begin_compact_vehicle_snapshot, decode_packet, decode_packet_compat, encode_ack_only_into,
    encode_packet, encode_packet_into, encode_reliable_msg_into, encode_state_snapshot_into,
    encode_state_snapshot_preencoded_into, encode_vehicle_snapshot_indexed_into,
    encode_vehicle_snapshot_into, encode_voice_frame_into, estimate_state_bag_delta_wire_len,
    finish_compact_snapshot_packet, pack_pos_compact_7b, pack_pos_submm_10b, pack_quat35_5b,
    patch_packet_header_in_place, reliable_tag_known, unpack_pos_compact_7b, unpack_pos_submm_10b,
    unpack_quat35_5b, unreliable_tag_known,
};
pub use compat::{
    BUILD_INFO_MAGIC, BuildInfo, CompatReport, EVENT_COMPAT_BUILD, FORK_ID, HOST_ENV,
    MAX_BUILD_INFO_LEN, MAX_BUILD_INFO_STR_LEN, WIRE_SCHEMA_REV, WIRE_SCHEMA_REV_TOLERANT,
    host_runtime_name, local_host_runtime,
};
pub use config::{DEFAULT_PUBLIC_MASTERLIST_URL, MpConfig, parse_u64_hex_or_dec};
pub use crypto::{
    COOKIE_EPOCH_SECS, CryptoError, DEFAULT_GAME_BUILD_HASH, KnownServerMeta, KnownServersStore,
    LMP2_DATA_HEADER_SIZE, LMP2_MAGIC, LMP2_TAG_SIZE, LMP2_VERSION, Lmp2Frame,
    MAX_WIRE_PACKET_SIZE, MIN_DISCOVER_FRAME_BYTES, RELEASE_VERSION, ReplayWindow,
    ServerHandshakeContext, ServerHandshakeResult, SessionCipher, TofuError, TofuOutcome,
    client_finish_handshake, decode_ed25519_pubkey_hex, encode_client_auth, encode_client_hello,
    encode_discover_request, encode_discover_response, encode_ed25519_pubkey_hex,
    encode_handshake_reject, encode_server_challenge, encode_server_hello, generate_random_8,
    generate_x25519_keypair, handshake_transcript_hash, handshake_transcript_hash_with_context,
    parse_lmp2_frame, server_hello_digest,
};
pub use identity::{
    IDENTITY_PREFIX, IdentityError, PlayerIdentity, PlayerIdentityId, verify_ed25519_strict,
};
pub use impair::{
    DEFAULT_IMPAIR_MTU, ImpairedUdpSocket, ImpairmentStats, NetImpairmentConfig, WanImpairmentProxy,
};
pub use interp::{
    DEFAULT_INTERP_DELAY_MS, DEFAULT_SNAPSHOT_INTERVAL_MS, InterpolatedState, MAX_EXTRAPOLATION_MS,
    RemotePlayer, lerp_angle,
};
pub use lmp3::{
    LMP3_CAP_TLV_LEN, LMP3_CAP_TLV_MAGIC, LMP3_VERSION, Lmp3Capabilities, ProtocolNegotiation,
    decode_capability_tlv, encode_capability_tlv, negotiate_capabilities, negotiate_protocol,
};
pub use net_timeline::{
    MAX_RELAY_EXTRAPOLATION_MS, RENDER_DELAY_MAX_MS, RENDER_DELAY_MIN_MS, RenderClock,
    SenderTimeline, angular_velocity_between, integrate_angular_velocity,
    quat_from_rotation_columns, relay_age_ms, resample_player_state, resample_vehicle_state,
};
pub use quant::{
    DELTA_FRAME_HEADER_SIZE, DELTA_POS16_MAX_METERS, DeltaPos16, EntityDelta, EntityDeltaFrame,
    EntitySnapshot, MAX_ENTITIES_PER_DELTA_FRAME, QuantError, UNCOMPRESSED_ENTITY_WIRE_SIZE,
    encode_uncompressed_snapshot_frame, entity_dirty, pack_quat_40, pack_vel_16,
    quat_angular_error_rad, unpack_quat_40, unpack_vel_16,
};
pub use reliability::{
    DEFAULT_RESEND_INTERVAL, MAX_IN_FLIGHT, MAX_IN_FLIGHT_BYTES, MAX_RETRANSMITS_PER_TICK,
    ReliableChannel, ReliableError,
};
pub use state_bag::{
    BagTarget, BagValue, MAX_BAG_BYTES_LEN, MAX_BAG_KEY_LEN, MAX_BAG_STR_LEN,
    MAX_CLIENT_BAG_VALUE_BYTES, MAX_CLIENT_KEYS_PER_PLAYER, MAX_CLIENT_STATE_BAG_ENTRIES,
    MAX_STATE_BAG_ENTRIES, StateBagDelta, StateBagError, StateBagStore,
};
pub use sync::{
    AnimSync, CharacterAppearance, CharacterCreateRequest, CharacterResult, DamageAck, DoorState,
    MAX_VEHICLE_SEATS, MAX_VEHICLES_PER_SNAPSHOT_PACKET, MAX_VOICE_PAYLOAD_BYTES,
    OwnershipTransfer, PlayerDied, ServerRespawn, ShopAppearanceRequest, ShopKind, ShopZone,
    VehicleState, VoiceFrame, VoiceRange, WeaponFireEvent, WorldEnvState, vehicle_flags,
};
pub use types::{
    BotMode, DEFAULT_MAX_PLAYERS, DEFAULT_PORT, EVENT_ADMIN_BOT_ADD, EVENT_ADMIN_BOT_CLEAR,
    EVENT_VEHICLE_REMOVED, EventTarget, ForceTeleport, HIGH_DEFAULT_MAX_PLAYERS,
    MAX_ALLOWED_PLAYERS, MAX_EVENT_PAYLOAD_LEN, MAX_MANIFEST_FILES_PER_PACKET,
    MAX_MANIFEST_PATH_LEN, MAX_MANIFEST_RESOURCE_LEN, MAX_PACKET_SIZE, MAX_PEERS_IN_WELCOME,
    MAX_RESOURCES_IN_WELCOME, MAX_STATES_PER_SNAPSHOT_PACKET, MAX_STRING_LEN,
    MAX_VEHICLES_REMOVED_PER_EVENT, MIN_SUPPORTED_PROTOCOL_VERSION, NPC_MODELS, NetEntityId,
    PACKET_HEADER_SIZE, PLAYER_STATE_WIRE_SIZE, PROTOCOL_MAGIC, PROTOCOL_VERSION, Packet,
    PacketHeader, PacketPayload, PeerInfo, PlayerId, PlayerState, ReliableLane, ReliableMsg,
    ResourceManifestFile, ResourceManifestPacket, STANDARD_DEFAULT_MAX_PLAYERS, ServerInfo,
    ServerProfile, SpDisableSwitches, UnreliableMsg, decode_admin_bot_add, decode_vehicle_removed,
    encode_admin_bot_add, encode_vehicle_removed, header_flags, npc_model_for_index,
    npc_model_name, player_flags, protocol_version_supported,
};

/// Where the Character Creator stands a new player's ped while they make their character:
/// standing position and heading in radians, measured in-game in a bright, quiet spot with room
/// for the Creator camera. The client moves the ped there and back; the server accepts those two
/// moves for players without a finished character. `None` keeps the ped where it spawned.
///
/// A downtown rooftop (roof at z 81.21, ped stands 1.05 m above it), facing the camera with the
/// skyline behind. Picked in game on 2026-12-11 from four rooftops and the old Harbor courtyard:
/// open roof, front-lit at the Creator's fixed 1 PM. The first pick 8 m north-east had a roof
/// duct between camera and ped once the roof fully streamed in; this spot has 10 m of open roof.
pub const CREATOR_STAGE: Option<([f32; 3], f32)> =
    Some(([-822.0, -676.0, 82.26], std::f32::consts::PI));

/// How close to [`CREATOR_STAGE`] a position counts as on the stage, across the ground.
pub const CREATOR_STAGE_RADIUS_M: f32 = 6.0;

/// How far above or below [`CREATOR_STAGE`] a position still counts as on the stage. The first
/// position the game reports after the move can still carry the old height for a frame (seen
/// live on 2026-12-11: z 66.7 under the rooftop stage at 82.3, which the anticheat snapped back).
pub const CREATOR_STAGE_HEIGHT_M: f32 = 30.0;

/// Where a new character lands after pressing Create: the sidewalk outside the airport
/// terminal's E1 entrance doors, under the canopy, clear of the road and the canopy columns.
/// Tested in game on 2026-12-11: the ped stands at z 10.19 (sidewalk 9.14). Heading 0 faces
/// north along the terminal front with the doors on the left; a freshly unfrozen ped turns back
/// to that heading anyway, so another heading would show as a spin on arrival.
/// A server that sets its own join spawn (spawnmanager `/setdefaultspawn` or `amspawn_default`)
/// lands new characters there instead. `None` returns them to where the Creator opened.
pub const NEW_CHARACTER_SPAWN: Option<([f32; 3], f32)> = Some(([-2309.5, -718.0, 10.25], 0.0));

/// Landing spots around [`NEW_CHARACTER_SPAWN`] as (east, north) offsets in metres, so new
/// players who press Create at the same time do not land inside each other (seen live on
/// 2026-12-11). They lie between the canopy columns (east) and the terminal glass (west), 1.5 m
/// apart, all north of the first spot: south of it are the entrance doors, where a player put
/// 1.5 m west and 1.5 m south was pushed up onto the door canopy (z 15.6) live. The client moves
/// a player who still ends up on top of something to [`NEW_CHARACTER_SPAWN`] itself.
pub const NEW_CHARACTER_SLOTS: [[f32; 2]; 6] = [
    [0.0, 0.0],
    [-1.5, 0.0],
    [0.0, 1.5],
    [-1.5, 1.5],
    [0.0, 3.0],
    [-1.5, 3.0],
];

/// Where a new character with player id `player_slot` lands after Create: a spot from
/// [`NEW_CHARACTER_SLOTS`] around [`NEW_CHARACTER_SPAWN`].
pub fn new_character_landing(player_slot: u16) -> Option<([f32; 3], f32)> {
    NEW_CHARACTER_SPAWN.map(|(base, heading)| {
        let o = NEW_CHARACTER_SLOTS[usize::from(player_slot) % NEW_CHARACTER_SLOTS.len()];
        ([base[0] + o[0], base[1] + o[1], base[2]], heading)
    })
}

/// Whether `pos` is on the Character Creator stage.
pub fn on_creator_stage(pos: [f32; 3]) -> bool {
    CREATOR_STAGE.is_some_and(|(stage, _)| {
        let d = [pos[0] - stage[0], pos[1] - stage[1], pos[2] - stage[2]];
        d[0] * d[0] + d[1] * d[1] <= CREATOR_STAGE_RADIUS_M * CREATOR_STAGE_RADIUS_M
            && d[2].abs() <= CREATOR_STAGE_HEIGHT_M
    })
}

#[cfg(test)]
mod landing_tests {
    use super::*;

    #[test]
    fn new_character_landings_are_apart_and_near_the_spawn() {
        let Some((base, _)) = NEW_CHARACTER_SPAWN else {
            return;
        };
        let spots: Vec<[f32; 3]> = (0..NEW_CHARACTER_SLOTS.len() as u16)
            .map(|i| new_character_landing(i).unwrap().0)
            .collect();
        for (i, a) in spots.iter().enumerate() {
            assert!(!on_creator_stage(*a));
            let d = ((a[0] - base[0]).powi(2) + (a[1] - base[1]).powi(2)).sqrt();
            assert!(d <= 3.5, "slot {i} is {d} m from the spawn");
            for b in &spots[i + 1..] {
                let d = ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
                assert!(d >= 1.4, "two landing slots are {d} m apart");
            }
        }
        assert_eq!(
            new_character_landing(NEW_CHARACTER_SLOTS.len() as u16).map(|l| l.0),
            Some(spots[0])
        );
    }
}

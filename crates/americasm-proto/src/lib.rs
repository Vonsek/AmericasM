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
pub mod config;
pub mod crypto;
pub mod identity;
pub mod impair;
pub mod interp;
pub mod lmp3;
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
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IDLE_TIMEOUT, MAX_REMOTE_PLAYERS, PollOutput, TransportError,
    WorldSyncEvent, normalize_server_endpoint,
};
pub use codec::{
    CodecError, MAX_COMPACT_STATES_PER_PACKET, MAX_COMPACT_VEHICLES_PER_PACKET,
    MAX_STATE_BAGS_PER_BATCH, append_compact_player_state_wire, append_compact_vehicle_state_wire,
    append_player_state_wire, begin_compact_state_snapshot, begin_compact_vehicle_snapshot,
    decode_packet, encode_ack_only_into, encode_packet, encode_packet_into,
    encode_reliable_msg_into, encode_state_snapshot_into, encode_state_snapshot_preencoded_into,
    encode_vehicle_snapshot_indexed_into, encode_vehicle_snapshot_into, encode_voice_frame_into,
    estimate_state_bag_delta_wire_len, finish_compact_snapshot_packet, pack_pos_compact_7b,
    pack_pos_submm_10b, pack_quat35_5b, patch_packet_header_in_place, unpack_pos_compact_7b,
    unpack_pos_submm_10b, unpack_quat35_5b,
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
    DEFAULT_INTERP_DELAY_MS, InterpolatedState, MAX_EXTRAPOLATION_MS, RemotePlayer, lerp_angle,
};
pub use lmp3::{
    LMP3_CAP_TLV_LEN, LMP3_CAP_TLV_MAGIC, LMP3_VERSION, Lmp3Capabilities, ProtocolNegotiation,
    decode_capability_tlv, encode_capability_tlv, negotiate_capabilities, negotiate_protocol,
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
    EventTarget, ForceTeleport, HIGH_DEFAULT_MAX_PLAYERS, MAX_ALLOWED_PLAYERS,
    MAX_EVENT_PAYLOAD_LEN, MAX_MANIFEST_FILES_PER_PACKET, MAX_MANIFEST_PATH_LEN,
    MAX_MANIFEST_RESOURCE_LEN, MAX_PACKET_SIZE, MAX_PEERS_IN_WELCOME, MAX_RESOURCES_IN_WELCOME,
    MAX_STATES_PER_SNAPSHOT_PACKET, MAX_STRING_LEN, NPC_MODELS, NetEntityId, PACKET_HEADER_SIZE,
    PLAYER_STATE_WIRE_SIZE, PROTOCOL_MAGIC, PROTOCOL_VERSION, Packet, PacketHeader, PacketPayload,
    PeerInfo, PlayerId, PlayerState, ReliableLane, ReliableMsg, ResourceManifestFile,
    ResourceManifestPacket, STANDARD_DEFAULT_MAX_PLAYERS, ServerInfo, ServerProfile,
    SpDisableSwitches, UnreliableMsg, decode_admin_bot_add, encode_admin_bot_add, header_flags,
    npc_model_for_index, npc_model_name, player_flags,
};

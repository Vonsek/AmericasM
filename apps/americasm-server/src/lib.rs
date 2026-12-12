//! Library root for `americasm-server` (re-exported for integration tests and `main.rs`).

#![forbid(unsafe_code)]

pub mod admin;
pub mod admin_http;
pub mod anticheat;
pub mod asset_http;
pub mod bans;
pub mod character_store;
pub mod config;
pub mod db;
pub mod economy;
pub mod entity_authority;
pub mod interest;
pub mod lag_comp;
pub mod log_buffer;
pub mod pg_mirror;
pub mod pg_wire;
pub mod rcon;
pub mod resource_mgr;
pub mod security;
pub mod server;
pub mod storage_pg;
pub mod voice_router;
pub mod webhook;
pub mod world_state;

pub use admin::{AdminAuditEntry, AdminAuditLog};
pub use admin_http::{
    AdminApiRequest, AdminHttpServer, BUILTIN_PANEL_CSS, BUILTIN_PANEL_HTML, BUILTIN_PANEL_JS,
    BUILTIN_SETUP_HTML, DEFAULT_ADMIN_API_BIND, MAX_PENDING_ADMIN_CONNS, SetupWizardPatch,
    SwitchesPatch, VALID_WORLD_WEATHERS, WhitelistPatch, WorldPolicyPatch, admin_http_request,
    verify_token_hash_ct,
};
pub use anticheat::{
    AntiCheatAction, AntiCheatEngine, AntiCheatFinding, AntiCheatPolicy, AntiCheatRule,
    DEFAULT_QUEUE_GRACE_DURATION, DEFAULT_RAGDOLL_GRACE, DEFAULT_TELEPORT_GRACE, MovementMode,
    PhysicsEnvelope, QueueGraceTable, SaltedBanMatcher, SaltedBanRecord,
};
pub use asset_http::{
    AssetCdnUrlError, AssetHttpServer, ByteRange, DEFAULT_ASSET_HTTP_BIND, RangeParseError,
    download_and_verify_asset, fetch_manifest, http_get, http_get_with_headers, parse_byte_range,
    validate_asset_cdn_url,
};
pub use bans::{BanEntry, BanList};
pub use character_store::{CHARACTER_BAG_KEY, CharacterRecord, CharacterStore, default_shop_zones};
pub use config::{
    AntiCheatConfig, DEFAULT_ADMIN_TOKEN_FILE, DEFAULT_CLIENT_TIMEOUT_MS,
    DEFAULT_MAX_EGRESS_BYTES_PER_SEC, DEFAULT_SERVER_TOML, DEFAULT_TICK_RATE_HZ,
    DEFAULT_WEB_PANEL_BIND, MAX_ALLOWED_CLIENT_BUILDS, OneSyncPopulationMode, ServerConfig,
    ServerVisibility, SetupWizardConfig, WorldPreset, derive_asset_http_bind,
    ensure_admin_token_file, format_port_forwarding_hint, format_startup_summary_card,
    format_startup_summary_card_with_asset_port, generate_admin_token, parse_anticheat_action,
    parse_bind_port, render_server_toml, render_server_toml_from_config, resolve_client_build_hash,
};
pub use db::{
    CURRENT_SCHEMA_VERSION, DB_QUEUE_CAPACITY, DEFAULT_DB_FILENAME, LEGACY_DB_FILENAME,
    LUA_DB_TIMEOUT, LUA_DB_WRITE_TIMEOUT, LoadedDbSnapshot, PersistedWorldProp, PersistedWorldVehicle, ServerDb,
    ServerDbHandle, backup_sqlite_database, backup_sqlite_database_named,
    format_utc_backup_timestamp, resolve_default_db_path,
};
pub use economy::{
    DEFAULT_MAX_INVENTORY_WEIGHT, DEFAULT_STARTING_BANK, DEFAULT_STARTING_CASH, ECONOMY_BAG_KEY,
    EconomyError, EconomyStore, InventoryItem, MAX_BALANCE, MAX_ITEM_STACK, PlayerAccount,
};
pub use entity_authority::{
    DRIVER_SEAT_IDX, EntityAuthority, EntityOrphanMode, EntityOwnershipLease,
    EpochOwnershipTransfer, INFINITY_MIGRATION_DISTANCE_M, MAX_AUTHORITATIVE_VEHICLES,
    MAX_SERVER_PEDS, MAX_SERVER_PEDS_PER_ZONE, MAX_VEHICLE_SEAT_IDX, MAX_VEHICLES_PER_PLAYER,
    MAX_WORLD_PROPS, MAX_WORLD_PROPS_PER_ZONE, MIGRATION_HYSTERESIS_M,
    OWNERSHIP_MIGRATION_DISTANCE_M, SERVER_PED_META_BAG_KEY, ServerPed, VehicleAuthError,
    WORLD_PROP_META_BAG_KEY, WorldProp,
};
pub use interest::{
    CREATOR_ROUTING_BUCKET_BASE, DEFAULT_MAX_SCOPED_PEDS, DEFAULT_MAX_SCOPED_PROPS,
    DEFAULT_MAX_SCOPED_VEHICLES, DEFAULT_ROUTING_BUCKET, EVENT_ENTITY_ENTERED_SCOPE,
    EVENT_ENTITY_LEFT_SCOPE, GridCell, INFINITY_CELL_SIZE_M, INTEREST_CELL_SIZE_M, InterestGrid,
    InterestTier, LOD_FAR_RADIUS_M, LOD_MID_RADIUS_M, LOD_NEAR_RADIUS_M, LodTier, MID_RADIUS_M,
    NEAR_RADIUS_M, POPULATION_ZONE_SIZE_M, ScopeCaps, ScopeDelta, ScopeEntry, ScopedEntity,
    ScopedEntityKind, SpatialHashGrid, ZonePopulationOwner,
};
pub use lag_comp::{
    BASE_SHOT_DAMAGE, DEFAULT_INTERP_DELAY_MS, DEFAULT_MAX_HEALTH, DEFAULT_MIN_FIRE_INTERVAL_MS,
    HEADSHOT_DAMAGE, HistorySample, LAG_COMP_HISTORY_MS, LagCompensator, MAX_LAG_COMP_REWIND_MS,
    MAX_SHOT_ORIGIN_OFFSET_M, MAX_SHOT_RANGE_M, PED_CAPSULE_HEIGHT_M, PED_CAPSULE_RADIUS_M,
    PED_HEAD_CENTER_Z, PED_HEAD_MIN_Z, PED_HEAD_RADIUS_M, ValidatedShotHit, WeaponProfile,
    max_rewind_window_ms, weapon_profile,
};
pub use log_buffer::{
    LogEntry, LogRingBuffer, LogRingLayer, MAX_LOG_RING_ENTRIES, global_log_buffer,
};
pub use rcon::{
    DEFAULT_RCON_BIND, RconClient, RconServer, compute_rcon_frame_mac, compute_rcon_mac,
    derive_rcon_key, derive_rcon_session_key,
};
pub use resource_mgr::{
    EVENT_RESOURCE_HOT_RELOAD, EVENT_RESOURCE_STOPPED, ResourceManager, ScriptFlush,
};
pub use security::{
    AnticheatViolation, ClientGuard, IpGuard, MAX_FOOT_SPEED_MPS, MAX_VEHICLE_SPEED_MPS,
    MAX_WORLD_XY, MAX_WORLD_Z, MIN_WORLD_Z, RateLimitPolicy, StrikeAction, TokenBucket,
    is_authorized_admin,
};
pub use server::{
    AntiCheatViolationRecord, EVENT_LMP3_ACK, EVENT_LMP3_HELLO, EVENT_LMP3_SCOPE,
    EVENT_LMP3_TELEMETRY, EVENT_SERVER_POLICY, PlayerListEntry, Server, ServerCommand, ServerStats,
    encode_lmp3_caps_payload, is_allowed_client_relay_event, is_client_writable_entity_bag_key,
    is_client_writable_player_bag_key, parse_lmp3_caps_payload,
};
pub use storage_pg::{
    DEFAULT_POSTGRES_PORT, KeyValueStore, POSTGRES_MIGRATIONS_V7, POSTGRES_REQUIRED_TABLES,
    PostgresMigration, SqliteKeyValueStore, StorageBackendInfo, StorageBackendKind, StorageDsn,
    StorageDsnError, StorageError, render_postgres_schema_v7_ddl, resolve_storage_backend,
};
pub use voice_router::{
    DEFAULT_MAX_VOICE_BYTES_PER_SEC, DEFAULT_VOICE_BURST_BYTES, VoiceDropReason, VoiceRouter,
};
pub use webhook::{
    MAX_WEBHOOK_BODY_BYTES, MAX_WEBHOOK_HEADER_LEN, MAX_WEBHOOK_HEADERS, MAX_WEBHOOK_URL_LEN,
    ParsedWebhookUrl, WEBHOOK_QUEUE_CAPACITY, WebhookDispatcher, WebhookHandle,
    is_forbidden_webhook_ip, is_host_allowlisted, parse_and_validate_webhook_url,
    resolve_and_validate_ssrf, resolve_and_validate_ssrf_with, validate_webhook_request_parts,
};
pub use world_state::{DEFAULT_RESPAWN_POINTS, MAX_DOOR_INTERACT_DIST_M, WorldStateManager};

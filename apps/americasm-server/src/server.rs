//! Core N-player UDP server engine running over LMP2 ChaCha20-Poly1305 AEAD,
//! with Ed25519 identity authentication, admin authorization, rate limiting,
//! persistent bans, anticheat sanity checks, vehicle entity registry, and simulated ghost bots.

pub(crate) mod history;
pub mod maintenance;
mod moderation;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::f32::consts::TAU;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use americasm_browser::masterlist_v2::{
    FederatedIdentity, MAX_HEARTBEAT_PLAYERS, MAX_HEARTBEAT_TAGS, MasterlistV2Error,
    ServerHeartbeatPayload, SignedServerHeartbeat, sanitize_tag,
};
use americasm_proto::{
    BagTarget, BagValue, BotMode, COOKIE_EPOCH_SECS, CharacterResult, CryptoError,
    DEFAULT_GAME_BUILD_HASH, DEFAULT_MASTERLIST_PORT, DEFAULT_RESEND_INTERVAL, DamageAck,
    DoorState, EVENT_ADMIN_BOT_ADD, EVENT_ADMIN_BOT_CLEAR, EventTarget, ForceTeleport,
    LMP2_DATA_HEADER_SIZE, LMP2_TAG_SIZE, LMP3_CAP_TLV_LEN, LMP3_CAP_TLV_MAGIC, Lmp2Frame,
    Lmp3Capabilities, MAX_CLIENT_BAG_VALUE_BYTES, MAX_CLIENT_KEYS_PER_PLAYER,
    MAX_COMPACT_STATES_PER_PACKET, MAX_COMPACT_VEHICLES_PER_PACKET, MAX_PACKET_SIZE,
    MAX_PEERS_IN_WELCOME, MAX_RESOURCES_IN_WELCOME, MAX_STATE_BAGS_PER_BATCH, MAX_WIRE_PACKET_SIZE,
    NetEntityId, OwnershipTransfer, PACKET_HEADER_SIZE, PROTOCOL_VERSION, Packet, PacketHeader,
    PacketPayload, PeerInfo, PlayerDied, PlayerId, PlayerIdentity, PlayerIdentityId, PlayerState,
    RELEASE_VERSION, ReliableChannel, ReliableLane, ReliableMsg, ResourceManifestFile,
    ResourceManifestPacket, SenderTimeline, ServerHandshakeContext, ServerInfo, ServerProfile,
    ServerRespawn, SessionCipher, SignedHeartbeat, SpDisableSwitches, StateBagDelta, StateBagStore,
    UnreliableMsg, VehicleState, VoiceFrame, WorldEnvState, append_compact_player_state_wire,
    append_compact_vehicle_state_wire, begin_compact_state_snapshot,
    begin_compact_vehicle_snapshot, decode_admin_bot_add, decode_capability_tlv,
    decode_ed25519_pubkey_hex, decode_packet, encode_ack_only_into, encode_discover_response,
    encode_handshake_reject, encode_packet_into, encode_reliable_msg_into, encode_voice_frame_into,
    estimate_state_bag_delta_wire_len, finish_compact_snapshot_packet, generate_random_8,
    header_flags, negotiate_capabilities, npc_model_for_index, pack_vel_16, parse_lmp2_frame,
    parse_u64_hex_or_dec, patch_packet_header_in_place, player_flags, relay_age_ms,
    resample_player_state, resample_vehicle_state, vehicle_flags,
};
// Combat sync: shots relayed to nearby players, clients' own health reports.
use americasm_proto::WeaponFireEvent;
use americasm_proto::combat_sync::{
    EVENT_REMOTE_SHOT, EVENT_VITALS, REMOTE_SHOT_RELAY_RANGE_M, RemoteShot, Vitals,
};
// Crossplay: forward-compatible decoding and the post-handshake build descriptor.
use americasm_proto::{
    BuildInfo, DecodedPacket, EVENT_COMPAT_BUILD, SkippedPacket, decode_packet_compat,
    protocol_version_supported,
};
// Deleted vehicles leave every client at once.
use americasm_proto::{
    EVENT_VEHICLE_REMOVED, MAX_VEHICLES_REMOVED_PER_EVENT, encode_vehicle_removed,
};
use americasm_scripting::{
    CapabilityPolicy, DeferralAction, DeferralKind, EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE,
    EconomyBridge, MAX_RPC_INFLIGHT_PER_PLAYER, MAX_RPC_REQUESTS_PER_SEC, OutboundEvent,
    RESERVED_SYSTEM_EVENT_PREFIX, RoutingBucketOp, ScriptValue, ServerWorldOp, decode_script_args,
    encode_script_args,
};

use crate::admin::AdminAuditLog;
use crate::admin_http::{
    AdminApiRequest, AdminHttpServer, SwitchesPatch, UploadedPack, WhitelistPatch, WorldPolicyPatch,
};
use crate::anticheat::{
    AntiCheatAction, AntiCheatEngine, AntiCheatFinding, AntiCheatRule, DEFAULT_TELEPORT_GRACE,
    QueueGraceTable, SaltedBanMatcher,
};
use crate::asset_http::AssetHttpServer;
use crate::bans::{BanEntry, BanList, canonicalize_ip};
use crate::character_store::{CHARACTER_BAG_KEY, CharacterStore};
use crate::config::{
    OneSyncPopulationMode, ServerConfig, ServerVisibility, WorldPreset, is_setup_toml_string_safe,
    patch_server_toml_keys, resolve_client_build_hash, write_config_atomically,
};
use crate::db::{
    PersistedWorldProp, PersistedWorldVehicle, ServerDb, ServerDbHandle, backup_sqlite_database,
};
use crate::economy::{ECONOMY_BAG_KEY, EconomyStore, PlayerAccount};
use crate::entity_authority::{
    EntityAuthority, MAX_AMBIENT_VEHICLES_PER_ZONE, MAX_SERVER_PEDS_PER_ZONE,
    ONESYNC_ZONE_RADIUS_M, SERVER_PED_META_BAG_KEY, ServerPed, VEHICLE_FLAG_AMBIENT_PROMOTE,
    VehicleAuthError, WORLD_PROP_META_BAG_KEY, WorldProp,
};
use crate::interest::{
    CREATOR_ROUTING_BUCKET_BASE, DEFAULT_ROUTING_BUCKET, EVENT_ENTITY_ENTERED_SCOPE,
    EVENT_ENTITY_LEFT_SCOPE, LodTier, ScopeCaps, ScopeEntry, ScopedEntity, ScopedEntityKind,
    SpatialHashGrid, ZonePopulationOwner,
};
use crate::lag_comp::{FireRateVerdict, LagCompensator, weapon_profile};
use crate::log_buffer::LogRingBuffer;
use crate::rcon::{RconServer, rcon_bind_is_loopback};
use crate::resource_mgr::{EVENT_RESOURCE_HOT_RELOAD, EVENT_RESOURCE_STOPPED, ResourceManager};
use crate::security::{
    AnticheatViolation, ClientGuard, IpGuard, MAX_WORLD_XY, MAX_WORLD_Z, MIN_WORLD_Z, StrikeAction,
    TokenBucket, fell_out_of_world, is_authorized_admin,
};
use crate::voice_router::VoiceRouter;
use crate::webhook::{WebhookDispatcher, WebhookHandle};
use crate::world_state::WorldStateManager;

/// Maximum incoming UDP datagrams processed per `step()` call.
const MAX_RECV_PER_STEP: usize = 4096;

/// Periodic server telemetry log interval when players are connected.
const TELEMETRY_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum lifetime of an established LMP2 crypto session awaiting encrypted `ReliableMsg::Hello`.
const PENDING_SESSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum concurrent unjoined pending LMP2 sessions to bound memory under floods.
const MAX_PENDING_SESSIONS: usize = 256;
/// Percent fill at which a capped table is flagged (log warning, webpanel warning).
const CAPACITY_WARN_PCT: usize = 80;
/// Minimum gap between slow-tick reports.
const SLOW_TICK_LOG_INTERVAL: Duration = Duration::from_secs(10);
/// Phases of [`Server::step`] timed for the slow-tick report.
const STEP_PHASES: [&str; 6] = [
    "udp_recv",
    "evict_housekeeping",
    "tick_broadcast",
    "reliable_resends",
    "rcon_http_admin",
    "heartbeat_telemetry",
];

fn take_lap_us(lap: &mut Instant) -> u64 {
    let us = lap.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    *lap = Instant::now();
    us
}

fn capacity_json(gauges: &[(&'static str, usize, usize)]) -> String {
    let items: Vec<String> = gauges
        .iter()
        .map(|(n, u, c)| format!(r#"{{"name":"{n}","used":{u},"cap":{c}}}"#))
        .collect();
    format!("[{}]", items.join(","))
}

/// `"name=1234us, ..."` for the three largest phases.
fn top_phases(phases: &[u64; STEP_PHASES.len()]) -> String {
    let mut idx: Vec<usize> = (0..phases.len()).collect();
    idx.sort_by_key(|&i| std::cmp::Reverse(phases[i]));
    idx.iter()
        .take(3)
        .map(|&i| format!("{}={}us", STEP_PHASES[i], phases[i]))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Masterlist signed heartbeat interval.
/// Built-in reliable NetEvent name broadcast whenever server world policy (`SpDisableSwitches`) changes.
pub const EVENT_SERVER_POLICY: &str = "cta:server_policy";

/// Encrypted post-handshake LMP3 capability negotiation request (`client -> server`).
pub const EVENT_LMP3_HELLO: &str = "__americasm:lmp3:hello";
/// Encrypted post-handshake LMP3 capability negotiation reply (`server -> client`).
pub const EVENT_LMP3_ACK: &str = "__americasm:lmp3:ack";
/// Compact LMP3 delta/quantized telemetry event sent to negotiated V3 peers (`server -> client`).
pub const EVENT_LMP3_TELEMETRY: &str = "__americasm:lmp3:telemetry";
/// Compact LMP3 OneSync Infinity scope delta event sent to negotiated V3 peers (`server -> client`).
pub const EVENT_LMP3_SCOPE: &str = "__americasm:lmp3:scope";
/// Prefix of all engine LMP3 events. The historic names stay on the wire for V2/V3 compatibility,
/// but clients and resources may not use the prefix (wire-07).
const LMP3_EVENT_PREFIX: &str = "__americasm:lmp3:";

/// Max entity ids per `__americasm:lmp3:scope` event. An id is at most 10 digits plus a comma,
/// so 64 ids stay well under the 900-byte `MAX_EVENT_PAYLOAD_LEN`; a bigger delta is split
/// across several events instead of producing one that can never be encoded.
const SCOPE_EVENT_MAX_IDS: usize = 64;

fn scope_event_payloads(tick: u32, entered: &[u32], left: &[u32]) -> Vec<Vec<u8>> {
    const PLAYER_SCOPE_TAG: u32 = 0x8000_0000;
    let join = |ids: &[u32]| {
        ids.iter()
            .map(|id| (id & !PLAYER_SCOPE_TAG).to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let one = |e: &[u32], l: &[u32]| {
        format!(
            r#"{{"tick":{tick},"entered":[{}],"left":[{}]}}"#,
            join(e),
            join(l)
        )
        .into_bytes()
    };
    if entered.len() + left.len() <= SCOPE_EVENT_MAX_IDS {
        return vec![one(entered, left)];
    }
    entered
        .chunks(SCOPE_EVENT_MAX_IDS)
        .map(|c| one(c, &[]))
        .chain(left.chunks(SCOPE_EVENT_MAX_IDS).map(|c| one(&[], c)))
        .collect()
}

/// Parses an LMP3 capability bitmask from `"__americasm:lmp3:hello"` / `"__americasm:lmp3:ack"` payloads.
///
/// Supports:
/// - 10-byte `"L3" || u64_le` capability TLV (`encode_capability_tlv`)
/// - UTF-8 hex (`"0x3f"` / `"3f"`) or decimal (`"63"`) strings
/// - Raw 8-byte little-endian `u64`
pub fn parse_lmp3_caps_payload(payload: &[u8]) -> Option<Lmp3Capabilities> {
    if payload.is_empty() {
        return Some(Lmp3Capabilities::NONE);
    }
    if payload.len() == LMP3_CAP_TLV_LEN && payload[..2] == LMP3_CAP_TLV_MAGIC {
        return decode_capability_tlv(payload).ok();
    }
    if let Ok(text) = std::str::from_utf8(payload) {
        let trimmed = text.trim();
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            && !hex.is_empty()
            && let Ok(bits) = u64::from_str_radix(hex, 16)
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
        if !trimmed.is_empty()
            && trimmed.bytes().all(|b| b.is_ascii_digit())
            && let Ok(bits) = trimmed.parse::<u64>()
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
        if payload.len() != 8
            && !trimmed.is_empty()
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(bits) = u64::from_str_radix(trimmed, 16)
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
    }
    if payload.len() == 8 {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(payload);
        return Some(Lmp3Capabilities::from_raw(u64::from_le_bytes(raw)));
    }
    None
}

/// Encodes negotiated LMP3 capability bits as canonical lowercase `"0x<hex>"` bytes.
#[inline]
pub fn encode_lmp3_caps_payload(caps: Lmp3Capabilities) -> Vec<u8> {
    format!("0x{:x}", caps.bits()).into_bytes()
}

const MASTERLIST_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

/// Console / admin commands handled by [`Server::execute_command`].
#[derive(Clone, Debug, PartialEq)]
pub enum ServerCommand {
    Status,
    Players,
    Say(String),
    Kick(PlayerId),
    Ban {
        player_id: PlayerId,
        reason: String,
        /// `Some`: a timed ban (`tempban`) that ends by itself.
        minutes: Option<u32>,
    },
    Unban(String),
    Bans,
    BotAdd {
        mode: BotMode,
        ped_model: u64,
    },
    BotStress {
        count: u16,
        mode: BotMode,
    },
    BotClear,
    Start(String),
    Stop(String),
    Restart(String),
    Ensure(String),
    Refresh,
    Resources,
    Mute(PlayerId),
    Unmute(PlayerId),
    Tp {
        player_id: PlayerId,
        pos: [f32; 3],
    },
    Bring {
        player_id: PlayerId,
        target_id: Option<PlayerId>,
    },
    Freeze {
        player_id: PlayerId,
        frozen: bool,
    },
    Spectate {
        admin_id: PlayerId,
        target_id: Option<PlayerId>,
    },
    GiveCash {
        player_id: PlayerId,
        amount: i64,
    },
    GiveWeapon {
        player_id: PlayerId,
        weapon_hash: u32,
    },
    Bucket {
        player_id: PlayerId,
        bucket: u32,
    },
    Announce(String),
    WhitelistOn,
    WhitelistOff,
    WhitelistAdd(String),
    WhitelistRemove(String),
    WhitelistList,
    AddAce {
        principal: String,
        object: String,
        allow: bool,
    },
    RemoveAce {
        principal: String,
        object: String,
    },
    AddPrincipal {
        child: String,
        parent: String,
    },
    RemovePrincipal {
        child: String,
        parent: String,
    },
    PcapStart(Option<PlayerId>),
    PcapStop,
    Backup,
    SetConvar {
        key: String,
        value: String,
        scope: americasm_scripting::ConVarScope,
    },
    GetConvar(String),
    ListConvars,
    Help,
    Quit,
}

impl ServerCommand {
    /// Parses a line from the interactive server console.
    pub fn parse(line: &str) -> Result<Option<Self>, String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let mut parts = trimmed.split_whitespace();
        let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
        match cmd.as_str() {
            "status" => Ok(Some(Self::Status)),
            "players" | "list" => Ok(Some(Self::Players)),
            "say" => {
                let msg = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or("");
                if msg.is_empty() {
                    Err("usage: say <message>".to_owned())
                } else {
                    Ok(Some(Self::Say(msg.to_owned())))
                }
            }
            "kick" => {
                let Some(id_str) = parts.next() else {
                    return Err("usage: kick <player_id>".to_owned());
                };
                let id = id_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid player id '{id_str}'"))?;
                if id == 0 {
                    return Err("player id must be >= 1".to_owned());
                }
                Ok(Some(Self::Kick(PlayerId(id))))
            }
            "ban" => {
                let Some(id_str) = parts.next() else {
                    return Err("usage: ban <player_id> [reason]".to_owned());
                };
                let id = id_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid player id '{id_str}'"))?;
                if id == 0 {
                    return Err("player id must be >= 1".to_owned());
                }
                let reason_parts: Vec<&str> = parts.collect();
                let reason = if reason_parts.is_empty() {
                    "banned by server console".to_owned()
                } else {
                    reason_parts.join(" ")
                };
                Ok(Some(Self::Ban {
                    player_id: PlayerId(id),
                    reason,
                    minutes: None,
                }))
            }
            "tempban" => {
                const USAGE: &str = "usage: tempban <player_id> <minutes> [reason]";
                let id = parts
                    .next()
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|&id| id > 0)
                    .ok_or_else(|| USAGE.to_owned())?;
                let minutes = parts
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|m| (1..=crate::admin_http::MAX_BAN_MINUTES).contains(m))
                    .ok_or_else(|| format!("{USAGE} (minutes 1 to 525600)"))?;
                let reason_parts: Vec<&str> = parts.collect();
                let reason = if reason_parts.is_empty() {
                    "banned by server console".to_owned()
                } else {
                    reason_parts.join(" ")
                };
                Ok(Some(Self::Ban {
                    player_id: PlayerId(id),
                    reason,
                    minutes: Some(minutes),
                }))
            }
            "unban" => {
                let Some(target) = parts.next() else {
                    return Err("usage: unban <cta_id|ip>".to_owned());
                };
                Ok(Some(Self::Unban(target.to_owned())))
            }
            "bans" => Ok(Some(Self::Bans)),
            "bot" => {
                let sub = parts.next().unwrap_or("").to_ascii_lowercase();
                match sub.as_str() {
                    "add" => {
                        let mode = match parts.next() {
                            Some(m) => m.parse::<BotMode>().map_err(|e| e.to_owned())?,
                            None => BotMode::Crowd,
                        };
                        let ped_model = match parts.next() {
                            Some(m) => parse_u64_hex_or_dec(m)
                                .ok_or_else(|| format!("invalid ped_model '{m}'"))?,
                            None => 0,
                        };
                        Ok(Some(Self::BotAdd { mode, ped_model }))
                    }
                    "stress" => {
                        let Some(cnt_str) = parts.next() else {
                            return Err("usage: bot stress <count> [mirror|orbit|crowd|drive|hop|ghost]".to_owned());
                        };
                        let count = cnt_str
                            .parse::<u16>()
                            .map_err(|_| format!("invalid bot count '{cnt_str}'"))?;
                        let mode = match parts.next() {
                            Some(m) => m.parse::<BotMode>().map_err(|e| e.to_owned())?,
                            None => BotMode::Crowd,
                        };
                        Ok(Some(Self::BotStress { count, mode }))
                    }
                    "clear" => Ok(Some(Self::BotClear)),
                    _ => Err(
                        "usage: bot <add [mirror|orbit|crowd|drive|hop|ghost] [ped_model_hex] | stress <count> [mode] | clear>"
                            .to_owned(),
                    ),
                }
            }
            "help" | "?" => Ok(Some(Self::Help)),
            "start" => {
                let Some(name) = parts.next() else {
                    return Err("usage: start <resource>".to_owned());
                };
                Ok(Some(Self::Start(name.to_owned())))
            }
            "stop" => match parts.next() {
                Some(name) => Ok(Some(Self::Stop(name.to_owned()))),
                None => Ok(Some(Self::Quit)),
            },
            "restart" => {
                let Some(name) = parts.next() else {
                    return Err("usage: restart <resource>".to_owned());
                };
                Ok(Some(Self::Restart(name.to_owned())))
            }
            "ensure" => {
                let Some(name) = parts.next() else {
                    return Err("usage: ensure <resource>".to_owned());
                };
                Ok(Some(Self::Ensure(name.to_owned())))
            }
            "refresh" => Ok(Some(Self::Refresh)),
            "resources" => Ok(Some(Self::Resources)),
            "mute" => {
                let Some(id_str) = parts.next() else {
                    return Err("usage: mute <player_id>".to_owned());
                };
                let id = id_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid player id '{id_str}'"))?;
                if id == 0 {
                    return Err("player id must be >= 1".to_owned());
                }
                Ok(Some(Self::Mute(PlayerId(id))))
            }
            "unmute" => {
                let Some(id_str) = parts.next() else {
                    return Err("usage: unmute <player_id>".to_owned());
                };
                let id = id_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid player id '{id_str}'"))?;
                if id == 0 {
                    return Err("player id must be >= 1".to_owned());
                }
                Ok(Some(Self::Unmute(PlayerId(id))))
            }
            "tp" => {
                let Some(id_s) = parts.next() else {
                    return Err("usage: tp <player_id> <x> <y> <z>".to_owned());
                };
                let id = id_s
                    .parse::<u16>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("invalid player id '{id_s}'"))?;
                let (Some(xs), Some(ys), Some(zs)) = (parts.next(), parts.next(), parts.next())
                else {
                    return Err("usage: tp <player_id> <x> <y> <z>".to_owned());
                };
                let x = xs.parse::<f32>().map_err(|_| format!("invalid x '{xs}'"))?;
                let y = ys.parse::<f32>().map_err(|_| format!("invalid y '{ys}'"))?;
                let z = zs.parse::<f32>().map_err(|_| format!("invalid z '{zs}'"))?;
                if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                    return Err("tp coordinates must be finite".to_owned());
                }
                Ok(Some(Self::Tp {
                    player_id: PlayerId(id),
                    pos: [x, y, z],
                }))
            }
            "bring" => {
                let Some(id_s) = parts.next() else {
                    return Err("usage: bring <player_id> [dest_player_id]".to_owned());
                };
                let id = id_s
                    .parse::<u16>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("invalid player id '{id_s}'"))?;
                let target_id = match parts.next() {
                    Some(ts) => Some(PlayerId(
                        ts.parse::<u16>()
                            .ok()
                            .filter(|&v| v > 0)
                            .ok_or_else(|| format!("invalid target id '{ts}'"))?,
                    )),
                    None => None,
                };
                Ok(Some(Self::Bring {
                    player_id: PlayerId(id),
                    target_id,
                }))
            }
            "freeze" => {
                let (Some(id_s), Some(flag)) = (parts.next(), parts.next()) else {
                    return Err("usage: freeze <player_id> <on|off>".to_owned());
                };
                let id = id_s
                    .parse::<u16>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("invalid player id '{id_s}'"))?;
                let frozen = match flag.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    _ => return Err("usage: freeze <player_id> <on|off>".to_owned()),
                };
                Ok(Some(Self::Freeze {
                    player_id: PlayerId(id),
                    frozen,
                }))
            }
            "spectate" => {
                let (Some(adm_s), Some(tgt_s)) = (parts.next(), parts.next()) else {
                    return Err("usage: spectate <admin_id> <target_id|off>".to_owned());
                };
                let admin_id = PlayerId(
                    adm_s
                        .parse::<u16>()
                        .ok()
                        .filter(|&v| v > 0)
                        .ok_or_else(|| format!("invalid admin id '{adm_s}'"))?,
                );
                let target_id = if tgt_s.eq_ignore_ascii_case("off") {
                    None
                } else {
                    Some(PlayerId(
                        tgt_s
                            .parse::<u16>()
                            .ok()
                            .filter(|&v| v > 0)
                            .ok_or_else(|| format!("invalid target id '{tgt_s}'"))?,
                    ))
                };
                Ok(Some(Self::Spectate {
                    admin_id,
                    target_id,
                }))
            }
            "givecash" => {
                let (Some(id_s), Some(amt_s)) = (parts.next(), parts.next()) else {
                    return Err("usage: givecash <player_id> <amount>".to_owned());
                };
                let id = id_s
                    .parse::<u16>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("invalid player id '{id_s}'"))?;
                let amount = amt_s
                    .parse::<i64>()
                    .map_err(|_| format!("invalid amount '{amt_s}'"))?;
                Ok(Some(Self::GiveCash {
                    player_id: PlayerId(id),
                    amount,
                }))
            }
            "giveweapon" => {
                let (Some(id_s), Some(hash_s)) = (parts.next(), parts.next()) else {
                    return Err("usage: giveweapon <player_id> <weapon_hash>".to_owned());
                };
                let id = id_s
                    .parse::<u16>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("invalid player id '{id_s}'"))?;
                let hash64 = parse_u64_hex_or_dec(hash_s)
                    .ok_or_else(|| format!("invalid weapon hash '{hash_s}'"))?;
                let weapon_hash = u32::try_from(hash64)
                    .map_err(|_| format!("weapon hash exceeds u32: '{hash_s}'"))?;
                Ok(Some(Self::GiveWeapon {
                    player_id: PlayerId(id),
                    weapon_hash,
                }))
            }
            "bucket" => {
                let Some(id_str) = parts.next() else {
                    return Err("usage: bucket <player_id> <bucket_id>".to_owned());
                };
                let id = id_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid player id '{id_str}'"))?;
                if id == 0 {
                    return Err("player id must be >= 1".to_owned());
                }
                let Some(b_str) = parts.next() else {
                    return Err("usage: bucket <player_id> <bucket_id>".to_owned());
                };
                let bucket = b_str
                    .parse::<u32>()
                    .map_err(|_| format!("invalid bucket id '{b_str}'"))?;
                Ok(Some(Self::Bucket {
                    player_id: PlayerId(id),
                    bucket,
                }))
            }
            "announce" => {
                let msg = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or("");
                if msg.is_empty() {
                    Err("usage: announce <message>".to_owned())
                } else {
                    Ok(Some(Self::Announce(msg.to_owned())))
                }
            }
            "whitelist" => {
                let sub = parts.next().map(|s| s.to_ascii_lowercase());
                match sub.as_deref() {
                    Some("on") => Ok(Some(Self::WhitelistOn)),
                    Some("off") => Ok(Some(Self::WhitelistOff)),
                    Some("list") | None => Ok(Some(Self::WhitelistList)),
                    Some("add") => {
                        let Some(id) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                            return Err("usage: whitelist add <cta:id>".to_owned());
                        };
                        if id.len() > 128 || id.chars().any(|c| c.is_control()) {
                            return Err("invalid whitelist identity ID".to_owned());
                        }
                        Ok(Some(Self::WhitelistAdd(id.to_ascii_lowercase())))
                    }
                    Some("remove" | "rm" | "del") => {
                        let Some(id) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                            return Err("usage: whitelist remove <cta:id>".to_owned());
                        };
                        Ok(Some(Self::WhitelistRemove(id.to_ascii_lowercase())))
                    }
                    _ => Err(
                        "usage: whitelist <on|off|add <cta:id>|remove <cta:id>|list>".to_owned(),
                    ),
                }
            }
            "add_ace" => {
                let (Some(p), Some(o), Some(mode)) = (parts.next(), parts.next(), parts.next())
                else {
                    return Err("usage: add_ace <principal> <object> <allow|deny>".to_owned());
                };
                let allow = match mode.to_ascii_lowercase().as_str() {
                    "allow" | "true" | "1" => true,
                    "deny" | "false" | "0" => false,
                    _ => return Err("usage: add_ace <principal> <object> <allow|deny>".to_owned()),
                };
                Ok(Some(Self::AddAce {
                    principal: p.to_owned(),
                    object: o.to_owned(),
                    allow,
                }))
            }
            "remove_ace" => {
                let (Some(p), Some(o)) = (parts.next(), parts.next()) else {
                    return Err("usage: remove_ace <principal> <object>".to_owned());
                };
                Ok(Some(Self::RemoveAce {
                    principal: p.to_owned(),
                    object: o.to_owned(),
                }))
            }
            "add_principal" => {
                let (Some(c), Some(p)) = (parts.next(), parts.next()) else {
                    return Err("usage: add_principal <child> <parent>".to_owned());
                };
                Ok(Some(Self::AddPrincipal {
                    child: c.to_owned(),
                    parent: p.to_owned(),
                }))
            }
            "remove_principal" => {
                let (Some(c), Some(p)) = (parts.next(), parts.next()) else {
                    return Err("usage: remove_principal <child> <parent>".to_owned());
                };
                Ok(Some(Self::RemovePrincipal {
                    child: c.to_owned(),
                    parent: p.to_owned(),
                }))
            }
            "pcap" => {
                let sub = parts.next().unwrap_or("").to_ascii_lowercase();
                match sub.as_str() {
                    "start" => {
                        let filter_pid = match parts.next() {
                            Some(id_s) => {
                                let id = id_s
                                    .parse::<u16>()
                                    .ok()
                                    .filter(|&v| v > 0)
                                    .ok_or_else(|| format!("invalid player id '{id_s}'"))?;
                                Some(PlayerId(id))
                            }
                            None => None,
                        };
                        Ok(Some(Self::PcapStart(filter_pid)))
                    }
                    "stop" => Ok(Some(Self::PcapStop)),
                    _ => Err("usage: pcap <start [player_id]|stop>".to_owned()),
                }
            }
            "backup" => Ok(Some(Self::Backup)),
            "set" | "setr" | "sets" => {
                let scope = match cmd.as_str() {
                    "setr" => americasm_scripting::ConVarScope::Replicated,
                    "sets" => americasm_scripting::ConVarScope::ServerInfo,
                    _ => americasm_scripting::ConVarScope::ServerOnly,
                };
                let Some(key) = parts.next() else {
                    return Err(format!("usage: {cmd} <key> <value>"));
                };
                let rest: Vec<&str> = parts.collect();
                if rest.is_empty() {
                    return Err(format!("usage: {cmd} <key> <value>"));
                }
                let raw_val = rest.join(" ");
                let val = raw_val
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| {
                        raw_val
                            .strip_prefix('\'')
                            .and_then(|s| s.strip_suffix('\''))
                    })
                    .unwrap_or(&raw_val)
                    .to_owned();
                Ok(Some(Self::SetConvar {
                    key: key.to_owned(),
                    value: val,
                    scope,
                }))
            }
            "get" => {
                let Some(key) = parts.next() else {
                    return Err("usage: get <key>".to_owned());
                };
                Ok(Some(Self::GetConvar(key.to_owned())))
            }
            "convars" => Ok(Some(Self::ListConvars)),
            "quit" | "exit" => Ok(Some(Self::Quit)),
            other => Err(format!("unknown command '{other}' (type 'help')")),
        }
    }
}

/// Summary statistics returned by [`Server::stats`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerStats {
    pub name: String,
    pub bind_addr: String,
    pub server_profile: ServerProfile,
    pub uptime_secs: u64,
    pub real_players: usize,
    pub bots: usize,
    pub max_players: u16,
    pub tick_rate_hz: u16,
    pub server_tick: u32,
    pub active_vehicles: usize,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub active_bans: usize,
}

/// Snapshot row for `players` console listing and tests.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerListEntry {
    pub player_id: PlayerId,
    pub nickname: String,
    pub identity_id: Option<String>,
    pub addr: Option<SocketAddr>,
    pub bot_mode: Option<BotMode>,
    pub rtt_ms: u32,
    pub pos: [f32; 3],
    pub ped_model: u64,
    pub veh_net_id: NetEntityId,
}

struct PendingSession {
    auth_digest: [u8; 32],
    identity_id: PlayerIdentityId,
    cipher: SessionCipher,
    server_hello_packet: Vec<u8>,
    established_at: Instant,
}

struct ConnectingEntry {
    src: SocketAddr,
    pending: PendingSession,
    hello_seq: u32,
    protocol_version: u8,
    nickname: String,
    ped_model: u64,
    started_at: Instant,
    last_update_msg: Option<String>,
}

struct SharedEconomyState {
    store: EconomyStore,
    player_to_cta: HashMap<PlayerId, String>,
    dirty: Vec<(PlayerId, PlayerAccount)>,
    db: Option<ServerDbHandle>,
}

struct ServerEconomyBridge {
    inner: Mutex<SharedEconomyState>,
}

impl ServerEconomyBridge {
    fn new(initial_accounts: Vec<PlayerAccount>, db: Option<ServerDbHandle>) -> Self {
        Self {
            inner: Mutex::new(SharedEconomyState {
                store: EconomyStore::from_accounts(initial_accounts),
                player_to_cta: HashMap::new(),
                dirty: Vec::new(),
                db,
            }),
        }
    }

    fn register_player(&self, player_id: PlayerId, account: PlayerAccount) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.player_to_cta.insert(player_id, account.cta_id.clone());
        st.store.upsert_account_in_memory(account);
    }

    fn unregister_player(&self, player_id: PlayerId) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .player_to_cta
            .remove(&player_id);
    }

    fn mirror_account(&self, account: PlayerAccount) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .upsert_account_in_memory(account);
    }

    fn drain_dirty(&self) -> Vec<(PlayerId, PlayerAccount)> {
        std::mem::take(&mut self.inner.lock().unwrap_or_else(|e| e.into_inner()).dirty)
    }
}

impl EconomyBridge for ServerEconomyBridge {
    fn get_money(&self, player_id: PlayerId, account: &str) -> Result<i64, String> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cta = st
            .player_to_cta
            .get(&player_id)
            .ok_or_else(|| format!("player #{player_id} is not connected"))?;
        st.store.get_money(cta, account).map_err(|e| e.to_string())
    }

    fn set_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cta = st
            .player_to_cta
            .get(&player_id)
            .cloned()
            .ok_or_else(|| format!("player #{player_id} is not connected"))?;
        let new_bal = st
            .store
            .set_money(&cta, account, amount)
            .map_err(|e| e.to_string())?;
        if let Some(acc) = st.store.get(&cta).cloned() {
            if let Some(db) = &st.db {
                db.enqueue_upsert_economy(acc.clone());
            }
            st.dirty.push((player_id, acc));
        }
        Ok(new_bal)
    }

    fn add_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cta = st
            .player_to_cta
            .get(&player_id)
            .cloned()
            .ok_or_else(|| format!("player #{player_id} is not connected"))?;
        let new_bal = st
            .store
            .add_money(&cta, account, delta)
            .map_err(|e| e.to_string())?;
        if let Some(acc) = st.store.get(&cta).cloned() {
            if let Some(db) = &st.db {
                db.enqueue_upsert_economy(acc.clone());
            }
            st.dirty.push((player_id, acc));
        }
        Ok(new_bal)
    }

    fn remove_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cta = st
            .player_to_cta
            .get(&player_id)
            .cloned()
            .ok_or_else(|| format!("player #{player_id} is not connected"))?;
        let new_bal = st
            .store
            .remove_money(&cta, account, delta)
            .map_err(|e| e.to_string())?;
        if let Some(acc) = st.store.get(&cta).cloned() {
            if let Some(db) = &st.db {
                db.enqueue_upsert_economy(acc.clone());
            }
            st.dirty.push((player_id, acc));
        }
        Ok(new_bal)
    }

    fn transfer_money(
        &self,
        from: PlayerId,
        to: PlayerId,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let from_cta = st
            .player_to_cta
            .get(&from)
            .cloned()
            .ok_or_else(|| format!("sender #{from} is not connected"))?;
        let to_cta = st
            .player_to_cta
            .get(&to)
            .cloned()
            .ok_or_else(|| format!("recipient #{to} is not connected"))?;
        let res = st
            .store
            .transfer_money(&from_cta, &to_cta, account, amount)
            .map_err(|e| e.to_string())?;
        let sender = st
            .store
            .get(&from_cta)
            .cloned()
            .ok_or("missing sender account")?;
        let recipient = st
            .store
            .get(&to_cta)
            .cloned()
            .ok_or("missing recipient account")?;
        if let Some(db) = &st.db {
            db.enqueue_transfer([sender.clone(), recipient.clone()]);
        }
        st.dirty.extend([(from, sender), (to, recipient)]);
        Ok(res)
    }
}

/// Minimum connected client count at which snapshot / vehicle / reliable fanout uses
/// multi-core `std::thread::scope` parallel AEAD + UDP send workers.
const PARALLEL_FANOUT_THRESHOLD: usize = 96;

/// Global State Bag key carrying the TCP port of this server's asset HTTP endpoint on the
/// server's own address (`0` = no asset server). Clients use it instead of UDP port + 2.
pub const ASSET_HTTP_PORT_BAG_KEY: &str = "__americasm:asset_http_port";

/// Movement-validator grace after a server respawn: the client fades out, loads and places the
/// body before it reports the new spot, so this matches the legacy guard's 5 s instead of the
/// 1.5 s used for instant teleports.
const RESPAWN_TELEPORT_GRACE: Duration = Duration::from_secs(5);

/// Player State Bag key holding the radio channel the player is tuned to (`0`/absent = off).
const VOICE_RADIO_FREQ_BAG_KEY: &str = "voice:radio_freq";

/// Share of each tick's egress refill that vehicles may not spend while players share the
/// recipient's routing bucket, so a street full of moving cars can never starve player motion.
const ACTOR_EGRESS_RESERVE_SHARE: f64 = 0.5;

/// A driver sends its vehicle update and its `LocalState` from the same frame, with the same
/// vehicle position, as separate datagrams that jitter independently. A vehicle update is paired
/// with the `LocalState` whose `veh_pos` lies within this distance (frames of a moving car are
/// far further apart), and that state's `tick_ms` then stamps the vehicle exactly.
const VEHICLE_STAMP_MATCH_DIST_SQ: f32 = 0.05 * 0.05;
/// How long a vehicle update waits for its `LocalState` (arriving in either order).
const VEHICLE_STAMP_PAIR_WINDOW: Duration = Duration::from_millis(250);
/// Recent seated `LocalState`s kept per client for pairing.
const VEHICLE_STAMP_RECENT_FRAMES: usize = 8;

/// A fixed centre for the drive bots' circle (`AMERICASM_DRIVE_BOT_CENTER=x,y,z`), so test runs
/// can put the car on open ground instead of around the player's spawn point.
fn drive_bot_fixed_center() -> Option<[f32; 3]> {
    static CENTER: std::sync::OnceLock<Option<[f32; 3]>> = std::sync::OnceLock::new();
    *CENTER.get_or_init(|| {
        std::env::var("AMERICASM_DRIVE_BOT_CENTER")
            .ok()
            .and_then(|v| parse_drive_bot_center(&v))
    })
}

fn parse_drive_bot_center(raw: &str) -> Option<[f32; 3]> {
    let v: Vec<f32> = raw
        .split(',')
        .map(|p| p.trim().parse::<f32>())
        .collect::<Result<_, _>>()
        .ok()?;
    match v.as_slice() {
        &[x, y, z] if x.is_finite() && y.is_finite() && z.is_finite() => Some([x, y, z]),
        _ => None,
    }
}

/// Ped models for the start-up bots (`AMERICASM_BOT_MODELS=hex,hex,…`, one bot each), so a test
/// can stand chosen characters next to the player, such as the story leads for a size check.
fn parse_bot_models(raw: &str) -> Vec<u64> {
    raw.split(',')
        .filter_map(|p| parse_u64_hex_or_dec(p.trim()))
        .filter(|&m| m != 0)
        .take(8)
        .collect()
}

/// `BotMode::Drive`: circle radius (m) around the anchor player and speed (m/s).
const DRIVE_BOT_RADIUS_M: f32 = 15.0;
const DRIVE_BOT_SPEED_MPS: f32 = 10.0;
/// A driving bot moves its circle to the anchor player once they are this far (m) from its centre.
const DRIVE_BOT_RECENTER_M: f32 = 120.0;
/// How far below the anchor player's height the bot's car rides. Measured in game: a car placed
/// 0.5 m below a standing player was pushed back up by 0.41-0.48 m by the engine, so a car on its
/// wheels sits at about a standing player's height.
const DRIVE_BOT_CAR_BELOW_PED_M: f32 = 0.05;

/// `BotMode::Hop`: how far in front of the anchor player it stands (m), the length
/// of its cycle (s), when its two jumps start (s into the cycle), its take-off speed (m/s, a jump
/// of about 0.8 m that lasts 0.8 s), and the ledge it then stands on (height in m, from, to).
const HOP_BOT_AHEAD_M: f32 = 4.0;
/// `BotMode::Hop`: it moves its spot in front of the anchor player once they stopped this far (m)
/// from it, so a tester can take it to an open place.
const HOP_BOT_RECENTER_M: f32 = 8.0;
const HOP_BOT_CYCLE_S: f32 = 10.0;
const HOP_BOT_JUMPS_AT_S: [f32; 2] = [1.0, 3.0];
const HOP_BOT_TAKEOFF_MPS: f32 = 4.0;
const HOP_BOT_GRAVITY_MPS2: f32 = 9.81;
const HOP_BOT_LEDGE_M: f32 = 1.4;
const HOP_BOT_LEDGE_S: (f32, f32) = (5.0, 9.0);

/// `BotMode::Hop`: (height above its spot, vertical speed) `t` seconds after it started.
fn hop_bot_height(t: f32) -> (f32, f32) {
    let t = if t.is_finite() {
        t.rem_euclid(HOP_BOT_CYCLE_S)
    } else {
        0.0
    };
    let air_s = 2.0 * HOP_BOT_TAKEOFF_MPS / HOP_BOT_GRAVITY_MPS2;
    for start in HOP_BOT_JUMPS_AT_S {
        let tau = t - start;
        if (0.0..air_s).contains(&tau) {
            let z = HOP_BOT_TAKEOFF_MPS * tau - 0.5 * HOP_BOT_GRAVITY_MPS2 * tau * tau;
            return (z.max(0.0), HOP_BOT_TAKEOFF_MPS - HOP_BOT_GRAVITY_MPS2 * tau);
        }
    }
    if (HOP_BOT_LEDGE_S.0..HOP_BOT_LEDGE_S.1).contains(&t) {
        return (HOP_BOT_LEDGE_M, 0.0);
    }
    (0.0, 0.0)
}
/// Wheelbase used for the drive bot's front-wheel angle (`atan(wheelbase / radius)`, turning left).
const DRIVE_BOT_WHEELBASE_M: f32 = 2.9;
/// Car model a driving bot uses when no player car or server car shows which models this game
/// build has (a model live-verified to spawn as a remote car).
const DRIVE_BOT_FALLBACK_MODEL: u64 = 0xc5d7_b9cd_1ca9_d5de;

/// Idle player heartbeat cadence (ticks): unchanged stationary players still emit a refresh
/// every 15 ticks (~2 Hz @ 30 Hz) so late-recovering clients stay synced with zero invisibility.
const IDLE_HEARTBEAT_DIVISOR: u32 = 15;

/// Staggered `ped_model` refresh cadence (ticks, ~3 s @ 30 Hz). Chosen as a multiple of
/// `lcm(1, 2, 5, 15) = 30` and phase-aligned with `(recipient + subject)` so Near, Mid, Far,
/// and Idle peers all recover non-zero `ped_model` automatically after any dropped UDP packet.
const PLAYER_MODEL_REFRESH_DIVISOR: u32 = 90;

/// Staggered vehicle `model` refresh cadence (ticks, ~2 s @ 30 Hz). Multiple of `lcm(1, 2, 5) = 10`
/// and phase-aligned with `(recipient + veh_id)` so Near, Mid, and Far vehicles all recover
/// non-zero `vehicle.model` automatically if the initial unreliable `VehicleSnapshot` is dropped.
const VEHICLE_MODEL_REFRESH_DIVISOR: u32 = 60;

/// Inline flat lookup table size for O(1) `PlayerId -> ClientTable` slot indexing.
const CLIENT_TABLE_INLINE_CAP: usize = 2048;

/// Dense contiguous `ClientSlot` storage with O(1) `PlayerId` lookup and zero-alloc slice splitting
/// for parallel multi-core AEAD fanout at 128–1024 players.
struct ClientTable {
    slots: Vec<ClientSlot>,
    id_to_idx: Vec<u32>,
    overflow: HashMap<PlayerId, usize>,
}

impl ClientTable {
    fn new() -> Self {
        Self {
            slots: Vec::with_capacity(64),
            id_to_idx: vec![u32::MAX; CLIENT_TABLE_INLINE_CAP],
            overflow: HashMap::new(),
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        self.slots.len()
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[inline(always)]
    fn index_of(&self, id: PlayerId) -> Option<usize> {
        let raw = usize::from(id.raw());
        if raw < self.id_to_idx.len() {
            let idx = self.id_to_idx[raw];
            (idx != u32::MAX).then_some(idx as usize)
        } else {
            self.overflow.get(&id).copied()
        }
    }

    #[inline(always)]
    fn contains_key(&self, id: &PlayerId) -> bool {
        self.index_of(*id).is_some()
    }

    #[inline(always)]
    fn get(&self, id: &PlayerId) -> Option<&ClientSlot> {
        let idx = self.index_of(*id)?;
        Some(&self.slots[idx])
    }

    #[inline(always)]
    fn get_mut(&mut self, id: &PlayerId) -> Option<&mut ClientSlot> {
        let idx = self.index_of(*id)?;
        Some(&mut self.slots[idx])
    }

    fn insert(&mut self, id: PlayerId, slot: ClientSlot) {
        if let Some(idx) = self.index_of(id) {
            self.slots[idx] = slot;
            return;
        }
        let idx = self.slots.len();
        self.slots.push(slot);
        let raw = usize::from(id.raw());
        if raw < self.id_to_idx.len() {
            self.id_to_idx[raw] = idx as u32;
        } else {
            self.overflow.insert(id, idx);
        }
    }

    fn remove(&mut self, id: &PlayerId) -> Option<ClientSlot> {
        let idx = self.index_of(*id)?;
        let raw = usize::from(id.raw());
        if raw < self.id_to_idx.len() {
            self.id_to_idx[raw] = u32::MAX;
        } else {
            self.overflow.remove(id);
        }
        let removed = self.slots.swap_remove(idx);
        if idx < self.slots.len() {
            let moved_id = self.slots[idx].player_id;
            let moved_raw = usize::from(moved_id.raw());
            if moved_raw < self.id_to_idx.len() {
                self.id_to_idx[moved_raw] = idx as u32;
            } else {
                self.overflow.insert(moved_id, idx);
            }
        }
        Some(removed)
    }

    #[inline]
    fn values(&self) -> std::slice::Iter<'_, ClientSlot> {
        self.slots.iter()
    }

    #[inline]
    fn values_mut(&mut self) -> std::slice::IterMut<'_, ClientSlot> {
        self.slots.iter_mut()
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [ClientSlot] {
        &mut self.slots
    }

    fn keys(&self) -> impl Iterator<Item = PlayerId> + '_ {
        self.slots.iter().map(|c| c.player_id)
    }
}

/// Per-session NAT-rebind rate-limit window (prevents address churn/hijack amplification).
const NAT_REBIND_WINDOW: Duration = Duration::from_secs(10);
/// Maximum authenticated NAT IP:port rebinds allowed per session within `NAT_REBIND_WINDOW`.
const MAX_NAT_REBINDS_PER_WINDOW: u32 = 4;
/// Minimum cooldown between consecutive NAT rebinds for a single session.
const NAT_REBIND_COOLDOWN: Duration = Duration::from_millis(50);

/// Per-worker reusable TX/AEAD scratch buffers for zero-allocation parallel fanout.
struct WorkerTxScratch {
    tx_buf: Vec<u8>,
    wire_tx_buf: Vec<u8>,
    prio_candidates: Vec<(usize, u32, f32, bool, bool)>,
}

impl WorkerTxScratch {
    fn new() -> Self {
        Self {
            tx_buf: Vec::with_capacity(MAX_PACKET_SIZE),
            wire_tx_buf: Vec::with_capacity(MAX_WIRE_PACKET_SIZE),
            prio_candidates: Vec::with_capacity(128),
        }
    }
}

/// Pre-encoded per-tick compact quantized player snapshot tables (encoded ONCE per actor).
#[derive(Default)]
struct CompactActorBuffers {
    /// `(player_id, pos, is_dirty, routing_bucket, last_changed_tick)`
    meta: Vec<(PlayerId, [f32; 3], bool, u32, u32)>,
    near_steady: Vec<u8>,
    near_steady_spans: Vec<(u32, u32)>,
    far_steady: Vec<u8>,
    far_steady_spans: Vec<(u32, u32)>,
    near_first: Vec<u8>,
    near_first_spans: Vec<(u32, u32)>,
}

impl CompactActorBuffers {
    fn clear(&mut self) {
        self.meta.clear();
        self.near_steady.clear();
        self.near_steady_spans.clear();
        self.far_steady.clear();
        self.far_steady_spans.clear();
        self.near_first.clear();
        self.near_first_spans.clear();
    }

    fn push_actor(
        &mut self,
        state: &PlayerState,
        dirty: bool,
        routing_bucket: u32,
        last_changed_tick: u32,
    ) {
        let ns_start = self.near_steady.len() as u32;
        if append_compact_player_state_wire(state, true, false, &mut self.near_steady).is_err() {
            self.near_steady.truncate(ns_start as usize);
            return;
        }
        let ns_end = self.near_steady.len() as u32;

        let fs_start = self.far_steady.len() as u32;
        if append_compact_player_state_wire(state, false, false, &mut self.far_steady).is_err() {
            self.near_steady.truncate(ns_start as usize);
            self.far_steady.truncate(fs_start as usize);
            return;
        }
        let fs_end = self.far_steady.len() as u32;

        let nf_start = self.near_first.len() as u32;
        if append_compact_player_state_wire(state, true, true, &mut self.near_first).is_err() {
            self.near_steady.truncate(ns_start as usize);
            self.far_steady.truncate(fs_start as usize);
            self.near_first.truncate(nf_start as usize);
            return;
        }
        let nf_end = self.near_first.len() as u32;

        self.meta.push((
            state.player_id,
            state.pos,
            dirty,
            routing_bucket,
            last_changed_tick,
        ));
        self.near_steady_spans.push((ns_start, ns_end));
        self.far_steady_spans.push((fs_start, fs_end));
        self.near_first_spans.push((nf_start, nf_end));
    }
}

/// Maximum reliable join-burst packets sent synchronously inside `finalize_client_join`
/// (keeps initial burst well below `ReplayWindow::WINDOW_SIZE = 256` and OS `SO_RCVBUF`).
const JOIN_INITIAL_BURST_PACKETS: usize = 48;

/// Number of queued post-join reliable messages (overflow peers / state bags / doors) drained
/// per client per server broadcast tick (~600 pkt/s at 25 Hz).
const JOIN_DRAIN_PER_TICK: usize = 24;

/// Pre-encoded per-tick compact quantized vehicle snapshot tables (encoded ONCE per vehicle).
#[derive(Default)]
struct CompactVehicleBuffers {
    /// `(net_id_raw, pos, is_dirty, routing_bucket)`
    meta: Vec<(u32, [f32; 3], bool, u32)>,
    near_steady: Vec<u8>,
    near_steady_spans: Vec<(u32, u32)>,
    far_steady: Vec<u8>,
    far_steady_spans: Vec<(u32, u32)>,
    near_first: Vec<u8>,
    near_first_spans: Vec<(u32, u32)>,
}

impl CompactVehicleBuffers {
    fn clear(&mut self) {
        self.meta.clear();
        self.near_steady.clear();
        self.near_steady_spans.clear();
        self.far_steady.clear();
        self.far_steady_spans.clear();
        self.near_first.clear();
        self.near_first_spans.clear();
    }

    fn push_vehicle(&mut self, veh: &VehicleState, dirty: bool, routing_bucket: u32) {
        let ns_start = self.near_steady.len() as u32;
        if append_compact_vehicle_state_wire(veh, true, false, &mut self.near_steady).is_err() {
            self.near_steady.truncate(ns_start as usize);
            return;
        }
        let ns_end = self.near_steady.len() as u32;

        let fs_start = self.far_steady.len() as u32;
        if append_compact_vehicle_state_wire(veh, false, false, &mut self.far_steady).is_err() {
            self.near_steady.truncate(ns_start as usize);
            self.far_steady.truncate(fs_start as usize);
            return;
        }
        let fs_end = self.far_steady.len() as u32;

        let nf_start = self.near_first.len() as u32;
        if append_compact_vehicle_state_wire(veh, true, true, &mut self.near_first).is_err() {
            self.near_steady.truncate(ns_start as usize);
            self.far_steady.truncate(fs_start as usize);
            self.near_first.truncate(nf_start as usize);
            return;
        }
        let nf_end = self.near_first.len() as u32;

        self.meta
            .push((veh.net_id.raw(), veh.pos, dirty, routing_bucket));
        self.near_steady_spans.push((ns_start, ns_end));
        self.far_steady_spans.push((fs_start, fs_end));
        self.near_first_spans.push((nf_start, nf_end));
    }
}

/// Checks whether a `VehicleState` meaningfully changed compared to its last broadcast pose.
#[inline]
fn vehicle_state_changed(prev: &([f32; 3], [f32; 4], [f32; 3], u16), cur: &VehicleState) -> bool {
    let dx = cur.pos[0] - prev.0[0];
    let dy = cur.pos[1] - prev.0[1];
    let dz = cur.pos[2] - prev.0[2];
    if dx * dx + dy * dy + dz * dz > 2.5e-5 {
        return true;
    }
    let dq = (cur.rot_quat[0] - prev.1[0]).abs()
        + (cur.rot_quat[1] - prev.1[1]).abs()
        + (cur.rot_quat[2] - prev.1[2]).abs()
        + (cur.rot_quat[3] - prev.1[3]).abs();
    if dq > 2e-3 {
        return true;
    }
    let dvx = cur.vel[0] - prev.2[0];
    let dvy = cur.vel[1] - prev.2[1];
    let dvz = cur.vel[2] - prev.2[2];
    if dvx * dvx + dvy * dvy + dvz * dvz > 1e-3 {
        return true;
    }
    cur.flags != prev.3
}

/// Checks whether `PlayerState` meaningfully changed compared to its last broadcast snapshot.
#[inline]
/// Driver clock time of a vehicle update at `to`, from the vehicle position `from` of a
/// `LocalState` stamped `from_ms`: the signed travel time along the car's velocity (the update
/// may be from an earlier frame than the state when the datagrams were reordered). `None` for
/// slow cars (where the stamp barely matters) or implausible offsets.
fn stamp_from_motion(from_ms: u64, from: [f32; 3], to: [f32; 3], vel: [f32; 3]) -> Option<u64> {
    let speed_sq = vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2];
    if !speed_sq.is_finite() || speed_sq < 0.5 * 0.5 {
        return None;
    }
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let offset_ms = ((d[0] * vel[0] + d[1] * vel[1] + d[2] * vel[2]) / speed_sq * 1000.0).round();
    let window_ms = VEHICLE_STAMP_PAIR_WINDOW.as_millis() as f32;
    if !offset_ms.is_finite() || offset_ms.abs() > window_ms {
        return None;
    }
    let stamp = from_ms as i64 + offset_ms as i64;
    u64::try_from(stamp).ok().filter(|&ms| ms > 0)
}

/// Whether a vehicle update and a seated `LocalState` carry the same frame's vehicle position.
fn same_vehicle_frame(a: [f32; 3], b: [f32; 3]) -> bool {
    let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let sq = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
    sq.is_finite() && sq <= VEHICLE_STAMP_MATCH_DIST_SQ
}

fn player_state_changed(prev: &PlayerState, cur: &PlayerState) -> bool {
    let dx = cur.pos[0] - prev.pos[0];
    let dy = cur.pos[1] - prev.pos[1];
    let dz = cur.pos[2] - prev.pos[2];
    if dx * dx + dy * dy + dz * dz > 2.5e-7 {
        return true;
    }
    let dvx = cur.vel[0] - prev.vel[0];
    let dvy = cur.vel[1] - prev.vel[1];
    let dvz = cur.vel[2] - prev.vel[2];
    if dvx * dvx + dvy * dvy + dvz * dvz > 1e-4 {
        return true;
    }
    if (cur.heading - prev.heading).abs() > 1e-3
        || cur.flags != prev.flags
        || cur.weapon_hash != prev.weapon_hash
        || cur.ped_model != prev.ped_model
        || cur.veh_net_id != prev.veh_net_id
        || cur.veh_model != prev.veh_model
        || cur.seat_idx != prev.seat_idx
    {
        return true;
    }
    if cur.veh_model != 0 || cur.seat_idx >= 0 {
        let vdx = cur.veh_pos[0] - prev.veh_pos[0];
        let vdy = cur.veh_pos[1] - prev.veh_pos[1];
        let vdz = cur.veh_pos[2] - prev.veh_pos[2];
        if vdx * vdx + vdy * vdy + vdz * vdz > 2.5e-7
            || (cur.veh_heading - prev.veh_heading).abs() > 1e-3
        {
            return true;
        }
    }
    false
}

/// Compact inline bitset for O(1) zero-hash, zero-allocation first-sync tracking
/// (covers IDs `0..1024` inline in 128 bytes, with small fallback Vec for IDs `>= 1024`).
#[derive(Default)]
struct SeenIdBitset {
    inline_bits: [u64; 16],
    overflow: Vec<u32>,
}

impl SeenIdBitset {
    #[inline(always)]
    fn contains(&self, raw_id: u32) -> bool {
        let idx = (raw_id as usize) >> 6;
        if idx < self.inline_bits.len() {
            (self.inline_bits[idx] & (1u64 << (raw_id & 63))) != 0
        } else {
            self.overflow.contains(&raw_id)
        }
    }

    #[inline(always)]
    fn insert(&mut self, raw_id: u32) {
        let idx = (raw_id as usize) >> 6;
        if idx < self.inline_bits.len() {
            self.inline_bits[idx] |= 1u64 << (raw_id & 63);
        } else if !self.overflow.contains(&raw_id) {
            self.overflow.push(raw_id);
        }
    }

    #[inline(always)]
    fn remove(&mut self, raw_id: u32) {
        let idx = (raw_id as usize) >> 6;
        if idx < self.inline_bits.len() {
            self.inline_bits[idx] &= !(1u64 << (raw_id & 63));
        } else if let Some(pos) = self.overflow.iter().position(|&v| v == raw_id) {
            self.overflow.swap_remove(pos);
        }
    }

    #[inline(always)]
    fn clear(&mut self) {
        self.inline_bits.fill(0);
        self.overflow.clear();
    }
}

/// Weapon hash relayed to peers for a player when the server economy is on (`wsync-03`): an
/// unowned weapon is relayed as unarmed (`0`), matching the `WeaponFire` ownership rule. Handheld
/// items (rod, binoculars, flashlight) are not weapons and are always relayed.
fn relayed_weapon_hash(weapon_hash: u32, owns: impl FnOnce(u32) -> bool) -> u32 {
    if weapon_hash == 0
        || americasm_proto::game_weapons::is_handheld_item(weapon_hash)
        || owns(weapon_hash)
    {
        weapon_hash
    } else {
        0
    }
}

/// The player an account or purchase State Bag belongs to, when `delta` is one. Those keys go
/// to that player only (joins, live updates, script and admin writes): the client HUD and the
/// bundled resources read them for the local player alone, and other players, in any routing
/// bucket, have no use for someone else's balance.
fn owner_private_bag_owner(delta: &StateBagDelta) -> Option<PlayerId> {
    let BagTarget::Player(owner) = delta.target else {
        return None;
    };
    let key = delta.key.as_str();
    (key.starts_with("economy:")
        || key.starts_with("player:economy:")
        || matches!(key, "cash" | "bank" | "shop:last_purchase"))
    .then_some(owner)
}

/// True when the client's ack state (`acked` tick + 64-bit receipt mask) covers snapshot tick `t`.
fn snapshot_received(acked: u32, bits: u64, t: u32) -> bool {
    t == acked || (acked.wrapping_sub(t) < 64 && bits & (1u64 << acked.wrapping_sub(t)) != 0)
}

/// True when every float of a client-reported vehicle state is finite.
fn vehicle_state_finite(s: &VehicleState) -> bool {
    s.pos
        .iter()
        .chain(&s.rot_quat)
        .chain(&s.vel)
        .chain(&s.ang_vel)
        .chain([&s.steer_angle])
        .all(|v| v.is_finite())
}

/// True when position, heading and vehicle pose of a client-reported player state are finite
/// (`vel` is sanitized separately).
fn player_state_finite(s: &PlayerState) -> bool {
    s.pos
        .iter()
        .chain(&s.veh_pos)
        .chain([&s.heading, &s.veh_heading])
        .all(|v| v.is_finite())
}

/// True when a client's acked snapshot tick is not ahead of the server's own tick (wrapping).
fn snapshot_ack_plausible(acked: u32, server_tick: u32) -> bool {
    (acked.wrapping_sub(server_tick) as i32) <= 0
}

/// True when `seq` is not newer than `last` (wrapping compare).
fn seq_is_stale(last: u32, seq: u32) -> bool {
    (seq.wrapping_sub(last) as i32) <= 0
}

/// Windows reports a UDP datagram larger than the receive buffer as WSAEMSGSIZE (10040) after it
/// has been consumed; other platforms truncate it and return `Ok`.
fn is_oversized_datagram_error(e: &io::Error) -> bool {
    cfg!(windows) && e.raw_os_error() == Some(10040)
}

/// Deletes `ac-clip-*` files in `dir` last modified more than `max_age` ago and returns how many
/// `ac-clip-*` entries remain (`usize::MAX` if `dir` cannot be read, so no clip is written).
fn prune_ac_clips(dir: &std::path::Path, max_age: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return usize::MAX;
    };
    let now = std::time::SystemTime::now();
    let mut kept = 0usize;
    for entry in rd.filter_map(Result::ok) {
        if !entry.file_name().to_string_lossy().starts_with("ac-clip-") {
            continue;
        }
        let expired = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > max_age);
        if expired && std::fs::remove_file(entry.path()).is_ok() {
            continue;
        }
        kept += 1;
    }
    kept
}

struct ClientSlot {
    player_id: PlayerId,
    addr: SocketAddr,
    identity_id: PlayerIdentityId,
    nickname: String,
    ped_model: u64,
    handshake_auth_digest: [u8; 32],
    cipher: SessionCipher,
    reliable: ReliableChannel,
    guard: ClientGuard,
    last_heard: Instant,
    rtt_ms: u32,
    has_state: bool,
    latest_state: PlayerState,
    last_broadcast_state: Option<PlayerState>,
    last_changed_tick: u32,
    acked_snapshot_tick: u32,
    /// Receipt bitmask relative to `acked_snapshot_tick` (bit `n` = tick - n received).
    acked_bits: u64,
    has_acked_snapshot: bool,
    egress_budget_bytes: f64,
    egress_bytes_sent: u64,
    peer_priority: HashMap<u32, (f32, u32)>,
    nat_rebind_window_start: Instant,
    nat_rebinds_in_window: u32,
    last_nat_rebind: Option<Instant>,
    pending_cross_ip_rebind: Option<(SocketAddr, u32, Instant)>,
    /// Per-vehicle last accepted update timestamp so owning multiple vehicles never cross-contaminates `dt_s`.
    last_vehicle_update_at: HashMap<NetEntityId, Instant>,
    /// Last accepted unreliable header seq per vehicle; drops reordered/duplicate states.
    vehicle_rx_seq: HashMap<NetEntityId, u32>,
    /// Maps this client's own clock (`PlayerState::tick_ms`) onto the server clock so relayed
    /// states can be projected to the relay instant (no send/tick aliasing for observers).
    send_timeline: SenderTimeline,
    /// Client clock stamp (`tick_ms`) of `latest_state`; `0` = unknown (relayed as-is).
    latest_state_client_ms: u64,
    /// Vehicle update still waiting for the `LocalState` of its frame (matched on position).
    pending_vehicle_stamp: Option<(NetEntityId, [f32; 3], Instant)>,
    /// `(tick_ms, veh_pos, received)` of this client's recent seated `LocalState`s.
    recent_seated_frames: VecDeque<(u64, [f32; 3], Instant)>,
    /// Paced post-join reliable messages (overflow peers / state bags / doors) drained smoothly
    /// across ticks so large 64-player servers never overflow `ReplayWindow` (256) on join.
    pending_join_msgs: VecDeque<ReliableMsg>,
    last_self_death_report: Option<Instant>,
    seen_peers: SeenIdBitset,
    seen_vehicles: SeenIdBitset,
    /// Index into the per-tick vehicle table where the next vehicle pass starts: the first
    /// vehicle the last pass could not afford, so a saturated budget rotates through every car.
    vehicle_cursor: usize,
    routing_bucket: u32,
    rpc_bucket: TokenBucket,
    rpc_in_flight: usize,
    negotiated_lmp3_caps: Lmp3Capabilities,
    /// Build descriptor the client sent after `Welcome`; `None` for clients up to 2.0.0.
    build_info: Option<BuildInfo>,
    /// Set once the handshake build descriptor was taken (it is exempt from the event budget once).
    build_info_seen: bool,
    federated_identities: Vec<String>,
}

/// Natural neighborhood spawn spread & independent waypoint wander bounds for `BotMode::Crowd`.
const CROWD_SPAWN_MIN_RADIUS_M: f32 = 12.0;
const CROWD_SPAWN_MAX_RADIUS_M: f32 = 65.0;
const CROWD_WAYPOINT_MIN_RADIUS_M: f32 = 8.0;
const CROWD_WAYPOINT_MAX_RADIUS_M: f32 = 22.0;
const CROWD_WALK_SPEED_MIN_MPS: f32 = 1.3;
const CROWD_WALK_SPEED_MAX_MPS: f32 = 2.1;
const CROWD_IDLE_PAUSE_MIN_S: f32 = 2.5;
const CROWD_IDLE_PAUSE_MAX_S: f32 = 6.5;

/// Returns `true` when `pos` is a finite, non-zero-elevation world anchor suitable for
/// anchoring `BotMode::Crowd` bots (blocks uninitialized `[0, 0, 0]` / `z == 0.0` coords).
#[inline]
fn is_valid_crowd_anchor(pos: [f32; 3]) -> bool {
    pos.iter().all(|v| v.is_finite()) && pos[2].abs() > 0.05
}

/// World-anchored free-roam waypoint state for `BotMode::Crowd` (never tethered to moving players).
#[derive(Clone, Debug)]
struct CrowdRoamState {
    bot_num: u32,
    anchor: Option<[f32; 3]>,
    pos: [f32; 3],
    heading: f32,
    vel: [f32; 3],
    target_xy: [f32; 2],
    walk_speed: f32,
    idle_remaining_s: f32,
    last_step: Instant,
    rng: u64,
}

impl CrowdRoamState {
    fn new(bot_num: u32, initial_origin: Option<[f32; 3]>, now: Instant) -> Self {
        // Unique deterministic SplitMix64 seed per bot.
        let seed = (u64::from(bot_num).wrapping_mul(0x9e37_79b9_7f4a_7c15)) ^ 0x517c_c1b7_2722_0a95;
        let mut st = Self {
            bot_num,
            anchor: None,
            pos: [0.0; 3],
            heading: 0.0,
            vel: [0.0; 3],
            target_xy: [0.0; 2],
            walk_speed: 1.6,
            idle_remaining_s: 0.0,
            last_step: now,
            rng: seed,
        };
        if let Some(origin) = initial_origin.filter(|&p| is_valid_crowd_anchor(p)) {
            st.lock_anchor(origin);
        }
        st
    }

    #[inline]
    fn is_anchored(&self) -> bool {
        self.anchor.is_some()
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[inline]
    fn next_unit(&mut self) -> f32 {
        // Uniform [0.0, 1.0) using top 24 bits of SplitMix64 output.
        ((self.next_u64() >> 40) as f32) * (1.0 / 16_777_216.0)
    }

    #[inline]
    fn next_range(&mut self, min: f32, max: f32) -> f32 {
        min + self.next_unit() * (max - min)
    }

    fn sample_spawn_around(&mut self, origin: [f32; 3]) -> ([f32; 3], f32) {
        // Golden angle + per-bot jitter spreads bots naturally across a 12–65 m neighborhood.
        let golden = (self.bot_num as f32) * 2.399_963_2 + self.next_range(-0.35, 0.35);
        // Square-root radius distribution gives uniform area density across [12 m, 65 m].
        let r_min_sq = CROWD_SPAWN_MIN_RADIUS_M * CROWD_SPAWN_MIN_RADIUS_M;
        let r_max_sq = CROWD_SPAWN_MAX_RADIUS_M * CROWD_SPAWN_MAX_RADIUS_M;
        let radius = (r_min_sq + self.next_unit() * (r_max_sq - r_min_sq)).sqrt();
        let (sin_a, cos_a) = golden.sin_cos();
        let pos = [
            origin[0] + radius * cos_a,
            origin[1] + radius * sin_a,
            origin[2],
        ];
        let heading = self.next_range(0.0, TAU);
        (pos, heading)
    }

    /// Permanently locks this bot's world anchor ONCE around `origin` (`12–65 m` spread).
    fn lock_anchor(&mut self, origin: [f32; 3]) {
        if self.anchor.is_some() || !is_valid_crowd_anchor(origin) {
            return;
        }
        let (anchor, heading) = self.sample_spawn_around(origin);
        self.anchor = Some(anchor);
        self.pos = anchor;
        self.heading = heading;
        self.vel = [0.0; 3];
        self.pick_next_waypoint();
        // Stagger initial idle pauses so bots don't start walking in unison (~40% start walking immediately).
        self.idle_remaining_s = if self.next_unit() < 0.4 {
            0.0
        } else {
            self.next_range(0.5, 4.0)
        };
    }

    fn pick_next_waypoint(&mut self) {
        let anchor = self.anchor.unwrap_or(self.pos);
        let angle = self.next_range(0.0, TAU);
        let dist = self.next_range(CROWD_WAYPOINT_MIN_RADIUS_M, CROWD_WAYPOINT_MAX_RADIUS_M);
        let (sin_a, cos_a) = angle.sin_cos();
        self.target_xy = [anchor[0] + dist * cos_a, anchor[1] + dist * sin_a];
        self.walk_speed = self.next_range(CROWD_WALK_SPEED_MIN_MPS, CROWD_WALK_SPEED_MAX_MPS);
    }

    /// Advances smooth independent waypoint wandering around the fixed world anchor.
    fn step(&mut self, now: Instant, first_player_pos: Option<[f32; 3]>) {
        if self.anchor.is_none() {
            if let Some(origin) = first_player_pos.filter(|&p| is_valid_crowd_anchor(p)) {
                self.lock_anchor(origin);
                self.last_step = now;
            }
            return;
        }

        let dt = now
            .saturating_duration_since(self.last_step)
            .as_secs_f32()
            .clamp(0.0, 0.25);
        self.last_step = now;
        if dt <= 0.0 || self.anchor.is_none() {
            return;
        }

        if self.idle_remaining_s > 0.0 {
            self.idle_remaining_s = (self.idle_remaining_s - dt).max(0.0);
            self.vel = [0.0; 3];
            if self.idle_remaining_s == 0.0 {
                self.pick_next_waypoint();
            }
            return;
        }

        let dx = self.target_xy[0] - self.pos[0];
        let dy = self.target_xy[1] - self.pos[1];
        let dist_sq = dx * dx + dy * dy;
        let step_dist = self.walk_speed * dt;
        if dist_sq <= 0.0625 || step_dist * step_dist >= dist_sq {
            self.pos[0] = self.target_xy[0];
            self.pos[1] = self.target_xy[1];
            self.vel = [0.0; 3];
            self.idle_remaining_s = self.next_range(CROWD_IDLE_PAUSE_MIN_S, CROWD_IDLE_PAUSE_MAX_S);
        } else {
            let inv_dist = 1.0 / dist_sq.sqrt();
            let ux = dx * inv_dist;
            let uy = dy * inv_dist;
            self.pos[0] += ux * step_dist;
            self.pos[1] += uy * step_dist;
            self.vel = [ux * self.walk_speed, uy * self.walk_speed, 0.0];
            // host engine forward vector is (-sin(h), cos(h)): 0 = +Y North, +PI/2 = -X West.
            self.heading = (-ux).atan2(uy);
        }
    }
}

struct BotSlot {
    player_id: PlayerId,
    nickname: String,
    mode: BotMode,
    ped_model: u64,
    seq: u32,
    latest_state: PlayerState,
    last_broadcast_state: Option<PlayerState>,
    last_changed_tick: u32,
    roam: CrowdRoamState,
    routing_bucket: u32,
    /// `BotMode::Drive`: the fixed centre of its circle, so the car's path matches its velocity
    /// while the anchor player walks around (re-centred when the anchor gets far away).
    /// `BotMode::Hop`: the spot it jumps on.
    /// `BotMode::Ghost`: where it last replayed the anchor player (set once it has a sample).
    drive_center: Option<[f32; 3]>,
}

/// One recorded state of the anchor player for `BotMode::Ghost`: the state, and its car's
/// rotation, velocities and front-wheel angle while driving.
#[derive(Clone, Debug)]
struct GhostSample {
    at: Instant,
    state: PlayerState,
    car: Option<([f32; 4], [f32; 3], [f32; 3], f32)>,
}

/// `BotMode::Ghost`: how far behind the anchor player the first ghost runs (each further ghost
/// one more step behind). `AMERICASM_GHOST_DELAY_MS` overrides it (250..=10000).
const GHOST_DELAY_DEFAULT_MS: u64 = 2000;

fn ghost_delay() -> Duration {
    let ms = std::env::var("AMERICASM_GHOST_DELAY_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| (250..=10_000).contains(ms))
        .unwrap_or(GHOST_DELAY_DEFAULT_MS);
    Duration::from_millis(ms)
}

/// The newest sample at least `delay` old (`None` while the trail is younger than that).
fn ghost_sample_at(
    trail: &VecDeque<GhostSample>,
    now: Instant,
    delay: Duration,
) -> Option<&GhostSample> {
    let cutoff = now.checked_sub(delay)?;
    trail.iter().rev().find(|s| s.at <= cutoff)
}

/// Drops samples no ghost needs any more, keeping the newest one older than `max_delay`.
fn trim_ghost_trail(trail: &mut VecDeque<GhostSample>, now: Instant, max_delay: Duration) {
    let Some(cutoff) = now.checked_sub(max_delay) else {
        return;
    };
    while trail.len() >= 2 && trail[1].at <= cutoff {
        trail.pop_front();
    }
}

impl BotSlot {
    /// Returns `true` when this bot has a valid world position ready to broadcast in snapshots.
    /// `BotMode::Crowd` bots stay silent until anchored to a valid non-zero elevation (`z != 0`).
    #[inline]
    fn is_ready_for_snapshot(&self) -> bool {
        match self.mode {
            BotMode::Crowd => {
                self.roam.is_anchored() && is_valid_crowd_anchor(self.latest_state.pos)
            }
            BotMode::Drive | BotMode::Hop | BotMode::Ghost => self.drive_center.is_some(),
            BotMode::Mirror | BotMode::Orbit => true,
        }
    }
}

struct VehicleRecord {
    owner: PlayerId,
    model: u64,
}

/// Structured Anti-Cheat v2 violation record retained in memory for `GET /v1/anticheat`.
#[derive(Clone, Debug)]
pub struct AntiCheatViolationRecord {
    pub unix_secs: u64,
    pub player_id: PlayerId,
    pub rule: String,
    pub action: String,
    pub detail: String,
    /// The written `.ampcap` clip: set once the background write has succeeded, never before.
    pub clip_path: Option<String>,
    /// Where the clip is being written, until the write is confirmed.
    pending_clip: Option<String>,
}

/// Anonymized binary `.ampcap` (`AMPCAP01`) ring-buffer packet capture record (zero IPs/PII).
#[derive(Clone, Debug)]
struct PcapFrameRecord {
    timestamp_us: u64,
    tick: u32,
    anon_slot_id: u16,
    direction: u8,
    flags: u8,
    payload: Vec<u8>,
}

/// Bounded in-memory `.ampcap` recorder supporting `pcap start [player_id]` / `pcap stop`
/// and automatic short clip capture on Anti-Cheat v2 violations.
#[derive(Clone, Debug)]
struct ServerPcapRecorder {
    active: bool,
    /// Player the operator's recording is limited to. The rolling ring keeps every player's
    /// frames regardless, so anticheat clips for other players are never empty.
    filter_player: Option<PlayerId>,
    tick_rate_hz: u16,
    start_mono_us: u64,
    /// First frame time of the operator's current recording (earlier frames stay in the ring
    /// for anticheat clips but are not part of the recording).
    capture_since_us: u64,
    capacity: usize,
    ring: VecDeque<PcapFrameRecord>,
    last_written_path: Option<String>,
    clips_captured: u64,
}

impl ServerPcapRecorder {
    fn new(capacity: usize, tick_rate_hz: u16) -> Self {
        Self {
            active: false,
            filter_player: None,
            tick_rate_hz: tick_rate_hz.max(1),
            start_mono_us: 0,
            capture_since_us: 0,
            capacity: capacity.max(64),
            ring: VecDeque::with_capacity(capacity.min(2048)),
            last_written_path: None,
            clips_captured: 0,
        }
    }

    fn start(&mut self, filter_player: Option<PlayerId>, start_mono_us: u64) {
        self.active = true;
        self.filter_player = filter_player;
        self.capture_since_us = start_mono_us;
    }

    /// Ends the operator's recording: its frames (limited to the filtered player, if any) as an
    /// `AMPCAP01` file body. The filter is cleared; the rolling ring keeps recording everyone.
    fn finish_recording(&mut self) -> Vec<u8> {
        self.active = false;
        let slot = self.filter_player.take().map(PlayerId::raw);
        self.encode_ampcap_since(slot, self.capture_since_us)
    }

    fn push_frame(
        &mut self,
        timestamp_us: u64,
        tick: u32,
        player_id: PlayerId,
        direction: u8,
        flags: u8,
        payload: Vec<u8>,
    ) {
        if self.start_mono_us == 0 {
            self.start_mono_us = timestamp_us;
        }
        if self.ring.len() >= self.capacity {
            self.ring.pop_front();
        }
        self.ring.push_back(PcapFrameRecord {
            timestamp_us,
            tick,
            anon_slot_id: player_id.raw(),
            direction,
            flags,
            payload,
        });
    }

    fn encode_ampcap(&self, filter_slot: Option<u16>) -> Vec<u8> {
        self.encode_ampcap_since(filter_slot, 0)
    }

    fn encode_ampcap_since(&self, filter_slot: Option<u16>, since_us: u64) -> Vec<u8> {
        let records: Vec<&PcapFrameRecord> = self
            .ring
            .iter()
            .filter(|r| {
                r.timestamp_us >= since_us && filter_slot.is_none_or(|slot| r.anon_slot_id == slot)
            })
            .collect();
        let mut out = Vec::with_capacity(24 + records.len() * 40);
        out.extend_from_slice(b"AMPCAP01");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&self.tick_rate_hz.to_le_bytes());
        out.extend_from_slice(&self.start_mono_us.max(since_us).to_le_bytes());
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        for rec in records {
            let len = rec.payload.len().min(4096);
            out.extend_from_slice(&rec.timestamp_us.to_le_bytes());
            out.extend_from_slice(&rec.tick.to_le_bytes());
            out.extend_from_slice(&rec.anon_slot_id.to_le_bytes());
            out.push(rec.direction);
            out.push(rec.flags);
            out.extend_from_slice(&(len as u16).to_le_bytes());
            out.extend_from_slice(&rec.payload[..len]);
        }
        out
    }
}

/// Dedicated N-player UDP game server with LMP2 AEAD encryption and security hardening.
/// A session the server ended (kick, ban, timeout): kept briefly so the client is told, also
/// when the first `Disconnect` notices are lost. A client that does not know it was kicked
/// keeps its world and sound running until its own 15 s timeout.
struct EndedSession {
    addr: SocketAddr,
    cipher: SessionCipher,
    notice: Packet,
    until: Instant,
    last_sent: Instant,
    resends: u8,
}

/// How long an ended session answers its client's packets with the `Disconnect` notice.
const ENDED_SESSION_HOLD: Duration = Duration::from_secs(15);
/// Least time between two notices to one ended session, and the most notices it gets.
const ENDED_SESSION_RESEND_GAP: Duration = Duration::from_millis(100);
const ENDED_SESSION_MAX_RESENDS: u8 = 40;

pub struct Server {
    config: ServerConfig,
    socket: UdpSocket,
    local_addr: SocketAddr,
    resources: Vec<String>,
    server_identity: PlayerIdentity,
    handshake_ctx: ServerHandshakeContext,
    allowed_build_hashes: Vec<[u8; 32]>,
    db: Option<ServerDb>,
    bans: BanList,
    whitelist: BTreeSet<String>,
    ip_guard: IpGuard,
    discover_global_bucket: TokenBucket,
    discover_ip_buckets: HashMap<IpAddr, (TokenBucket, Instant)>,
    state_bags: StateBagStore,
    entity_authority: EntityAuthority,
    lag_comp: LagCompensator,
    world_state: WorldStateManager,
    sp_switches: SpDisableSwitches,
    traffic_density: u8,
    ped_density: u8,
    pvp_friendly_fire: bool,
    weather_name: String,
    character_store: CharacterStore,
    economy: EconomyStore,
    economy_bridge: Arc<ServerEconomyBridge>,
    audit_log: AdminAuditLog,
    history: history::History,
    maintenance: Option<maintenance::Maintenance>,
    log_buffer: Arc<LogRingBuffer>,
    /// True once `main.rs` shares the tracing layer's buffer: script prints then already reach
    /// it through `tracing::info!`, and pushing them again showed every line twice in the panel.
    log_buffer_fed_by_tracing: bool,
    tick_ema_us: f64,
    /// Broadcast ticks that fired more than half a tick late (stalls anywhere in the loop).
    tick_deadline_misses: u64,
    /// How late the last broadcast tick fired relative to its deadline.
    tick_last_late_us: u64,
    tick_samples_us: [u64; 64],
    tick_sample_idx: usize,
    tick_sample_count: usize,
    tick_hist_buckets: [u64; 7],
    tick_hist_count: u64,
    tick_hist_sum_secs: f64,
    voice_router: VoiceRouter,
    webhook: WebhookDispatcher,
    resource_mgr: ResourceManager,
    asset_http: Option<AssetHttpServer>,
    admin_http: Option<AdminHttpServer>,
    web_panel: Option<AdminHttpServer>,
    rcon: Option<RconServer>,
    heartbeat_tx: Option<SyncSender<SignedHeartbeat>>,
    /// Outcomes of masterlist deliveries reported by the heartbeat worker.
    heartbeat_result_rx: Option<mpsc::Receiver<Result<u16, String>>>,
    /// When the masterlist last answered a heartbeat with a 2xx status.
    masterlist_last_accepted: Option<Instant>,
    /// The last masterlist delivery failure (connect, unsupported URL, non-2xx status).
    masterlist_last_error: Option<String>,
    last_heartbeat_sent: Option<Instant>,
    heartbeat_v2_seq: u64,
    last_heartbeat_v2: Option<SignedServerHeartbeat>,
    quit_requested: bool,

    started_at: Instant,
    last_broadcast: Instant,
    last_telemetry_log: Instant,
    last_housekeeping: Instant,
    /// Capacity gauges currently at/over the warning ratio (logged once per crossing).
    capacity_warned: std::collections::BTreeSet<&'static str>,
    last_slow_tick_log: Option<Instant>,
    last_pop_owner_sync: Instant,
    world_vehicles_dirty: bool,
    world_props_dirty: bool,
    tick_interval: Duration,
    client_timeout: Duration,
    server_tick: u32,

    next_player_id: u16,
    next_bot_num: u32,
    next_vehicle_id: u32,
    next_connecting_token: u64,
    manifest_revision: u32,

    pending_sessions: HashMap<SocketAddr, PendingSession>,
    connecting_queue: HashMap<u64, ConnectingEntry>,
    connecting_addr_to_token: HashMap<SocketAddr, u64>,
    clients: ClientTable,
    addr_to_id: HashMap<SocketAddr, PlayerId>,
    session_to_id: HashMap<u64, PlayerId>,
    nat_rebinds: u64,
    bots: BTreeMap<PlayerId, BotSlot>,
    /// `BotMode::Ghost`: the anchor player's recent states, oldest first.
    ghost_trail: VecDeque<GhostSample>,

    vehicles: HashMap<NetEntityId, VehicleRecord>,
    owner_vehicle: HashMap<PlayerId, NetEntityId>,
    ephemeral_vehicles: BTreeSet<NetEntityId>,
    last_broadcast_vehicles: HashMap<NetEntityId, ([f32; 3], [f32; 4], [f32; 3], u16)>,
    /// `(owner, owner clock ms)` of the latest accepted update per vehicle, for relaying each
    /// vehicle as of the broadcast instant on its driver's own timeline.
    vehicle_relay_stamps: HashMap<NetEntityId, (PlayerId, u64)>,
    /// Vehicles deleted since the last broadcast; clients that have them are told to drop them.
    pending_vehicle_removals: Vec<NetEntityId>,

    rx_packets: u64,
    tx_packets: u64,
    rx_dropped_packets: u64,
    /// Last time a UDP receive error was logged, and how many were suppressed since (rate limit).
    udp_recv_err_logged_at: Option<Instant>,
    udp_recv_err_suppressed: u64,
    tx_buf: Vec<u8>,
    wire_tx_buf: Vec<u8>,
    plain_rx_buf: Vec<u8>,

    // Pre-allocated scratch buffers reused across 30 Hz `Server::step()` ticks (0 steady-state allocs).
    compact_actors: CompactActorBuffers,
    compact_vehicles: CompactVehicleBuffers,
    worker_scratches: Vec<WorkerTxScratch>,
    scratch_player_positions: Vec<(PlayerId, [f32; 3], u32)>,
    /// Players a script revived while the `playerDied` hook ran (e.g. an instant hospital
    /// respawn); the built-in respawn then stays out of the way.
    script_revived_in_hook: BTreeSet<PlayerId>,
    scratch_voice_listeners: Vec<(PlayerId, Option<[f32; 3]>, u32)>,
    scratch_voice_recipients: Vec<PlayerId>,
    scratch_resends: Vec<Packet>,
    scratch_ordered_msgs: Vec<ReliableMsg>,
    scratch_migrations: Vec<OwnershipTransfer>,
    scratch_timed_out: Vec<PlayerId>,
    scratch_mirror_ids: Vec<PlayerId>,
    scratch_mirror_vehs: Vec<(PlayerId, NetEntityId)>,
    scratch_prio_candidates: Vec<(usize, u32, f32, bool, bool)>,
    pending_state_bag_deltas: BTreeMap<(BagTarget, String), StateBagDelta>,

    // V3 OneSync Infinity spatial hash grid, 4-tier LOD, scope deltas, and zone population owner.
    spatial_grid: SpatialHashGrid,
    zone_pop_owner: ZonePopulationOwner,
    onesync_scope_enters_total: u64,
    onesync_scope_leaves_total: u64,
    onesync_epoch_migrations_total: u64,
    onesync_stale_epoch_rejects_total: u64,
    onesync_last_near_count: usize,
    onesync_last_mid_count: usize,
    onesync_last_far_count: usize,
    scratch_scoped_entities: Vec<ScopedEntity>,
    scratch_scope_entries: Vec<ScopeEntry>,

    // V3 Anti-Cheat v2, 3-min QueueGraceTable, BLAKE3 SaltedBanMatcher, and .ampcap recorder.
    anticheat_v2: AntiCheatEngine,
    anticheat_findings: VecDeque<AntiCheatViolationRecord>,
    /// Last time a finding was emitted (log/audit/clip) per (player, rule); throttles floods.
    anticheat_last_emit: HashMap<(PlayerId, AntiCheatRule), Instant>,
    anticheat_violations_total: u64,
    /// Sessions the server ended, by session id (see [`EndedSession`]).
    ended_sessions: HashMap<u64, EndedSession>,
    queue_grace: QueueGraceTable,
    salted_bans: SaltedBanMatcher,
    pcap_recorder: ServerPcapRecorder,
    /// Paths of anticheat clips whose background write succeeded.
    clip_written_tx: mpsc::Sender<String>,
    clip_written_rx: mpsc::Receiver<String>,
    last_backup_path: Option<String>,
}

impl Server {
    /// Binds a non-blocking UDP socket according to `config` and initializes server state.
    pub fn bind(mut config: ServerConfig) -> io::Result<Self> {
        config.sanitize();
        let socket = UdpSocket::bind(&config.bind)?;
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;
        let mut resources = config.discover_resources();
        for res in &config.ensured_resources {
            if !resources.contains(res) && resources.len() < MAX_RESOURCES_IN_WELCOME {
                resources.push(res.clone());
            }
        }

        let server_identity = match &config.server_key_path {
            Some(path) => PlayerIdentity::load_or_generate(path)
                .map_err(|e| io::Error::other(e.to_string()))?,
            None => PlayerIdentity::generate().map_err(|e| io::Error::other(e.to_string()))?,
        };
        let mut handshake_ctx = ServerHandshakeContext::new(server_identity.clone())
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut allowed_build_hashes: Vec<[u8; 32]> = Vec::new();
        if !config.allowed_client_builds.is_empty() {
            for spec in &config.allowed_client_builds {
                let h = resolve_client_build_hash(spec);
                if !allowed_build_hashes.contains(&h) {
                    allowed_build_hashes.push(h);
                }
            }
            if let Some(build_hash) = config.expected_game_build_hash
                && !allowed_build_hashes.contains(&build_hash)
            {
                allowed_build_hashes.push(build_hash);
            }
        } else if let Some(build_hash) = config.expected_game_build_hash {
            allowed_build_hashes.push(build_hash);
        } else {
            allowed_build_hashes.push(DEFAULT_GAME_BUILD_HASH);
        }
        handshake_ctx.set_game_build_hash(allowed_build_hashes[0]);

        let (
            db,
            bans,
            character_store,
            economy,
            mut whitelist,
            persisted_vehicles,
            persisted_props,
            persisted_ace_principals,
            persisted_ace_rules,
            history,
        ) = if let Some(db_path) = &config.db_path {
            let postgres = match config.validated_storage_dsn() {
                Ok(Some(dsn @ crate::storage_pg::StorageDsn::Postgres { .. })) => {
                    tracing::info!(
                        url = %dsn.redacted_url(),
                        "using PostgreSQL for characters, economy, bans, whitelist, world \
                         and ACE data (local SQLite keeps a working copy)"
                    );
                    Some(crate::pg_wire::PgConfig::from_dsn(&dsn).map_err(io::Error::other)?)
                }
                _ => None,
            };
            let (server_db, snap) = ServerDb::open_with_postgres(
                db_path,
                config.characters_path.as_deref(),
                config.economy_path.as_deref(),
                config.bans_path.as_deref(),
                postgres,
            )
            .map_err(io::Error::other)?;
            if snap.imported_legacy_characters > 0
                || snap.imported_legacy_economy > 0
                || snap.imported_legacy_bans > 0
            {
                tracing::info!(
                    path = %db_path.display(),
                    characters = snap.imported_legacy_characters,
                    economy = snap.imported_legacy_economy,
                    bans = snap.imported_legacy_bans,
                    "auto-imported legacy JSON stores into SQLite WAL database"
                );
            }
            let db_whitelist: BTreeSet<String> = snap
                .whitelist_ids
                .into_iter()
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| !id.is_empty())
                .collect();
            (
                Some(server_db),
                BanList::from_entries(snap.bans),
                CharacterStore::from_records(snap.characters),
                EconomyStore::from_accounts(snap.economy_accounts),
                db_whitelist,
                snap.world_vehicles,
                snap.world_props,
                snap.ace_principals,
                snap.ace_rules,
                snap.history,
            )
        } else {
            let bans = match &config.bans_path {
                Some(path) => BanList::load(path)?,
                None => BanList::new(),
            };
            let character_store = match &config.characters_path {
                Some(path) => CharacterStore::load(path).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!(
                            "{}: {e} (repair it or restore a backup; the server will not start on a damaged save)",
                            path.display()
                        ),
                    )
                })?,
                None => CharacterStore::new(),
            };
            let economy = match &config.economy_path {
                Some(path) => EconomyStore::load(path).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!(
                            "{}: {e} (repair it or restore a backup; the server will not start on a damaged save)",
                            path.display()
                        ),
                    )
                })?,
                None => EconomyStore::new(),
            };
            (
                None,
                bans,
                character_store,
                economy,
                BTreeSet::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                history::History::default(),
            )
        };
        let mut character_store = character_store;
        for zone in &config.shop_zones {
            character_store.register_shop_zone(zone.clone());
        }
        if !config.shop_zones.is_empty() {
            tracing::info!(
                count = config.shop_zones.len(),
                "shop zones from [shop_zones]"
            );
        }
        let mut whitelist_seeded_from_config = false;
        for raw_id in &config.whitelist_ids {
            let norm = raw_id.trim().to_ascii_lowercase();
            if !norm.is_empty()
                && norm.len() <= 128
                && !norm.chars().any(|c| c.is_control())
                && whitelist.insert(norm)
            {
                whitelist_seeded_from_config = true;
            }
        }
        if whitelist_seeded_from_config && let Some(server_db) = &db {
            server_db.enqueue_replace_whitelist(whitelist.iter().cloned().collect());
        }
        let audit_log = AdminAuditLog::new(config.admin_audit_path.clone());
        let ip_guard = IpGuard::new(config.rate_limit);

        let mut state_bags = StateBagStore::new();
        for (k, v) in &config.replicated_convars {
            state_bags.apply_authoritative(
                BagTarget::Global,
                k.clone(),
                BagValue::Str(v.clone()),
                true,
            );
            let norm = k.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                state_bags.apply_authoritative(
                    BagTarget::Global,
                    format!("{}{norm}", americasm_scripting::CONVAR_STATE_BAG_PREFIX),
                    BagValue::Str(v.clone()),
                    true,
                );
                state_bags.apply_authoritative(
                    BagTarget::Global,
                    format!("convar:{norm}"),
                    BagValue::Str(v.clone()),
                    true,
                );
            }
        }
        // The Creator lists the characters this server allows (`[characters]`).
        state_bags.apply_authoritative(
            BagTarget::Global,
            americasm_proto::ped_catalog::CHARACTER_RULES_BAG_KEY.to_owned(),
            BagValue::Str(americasm_proto::ped_catalog::encode_character_rules(
                config.game_characters,
                &config.locked_character_groups,
            )),
            true,
        );
        // Seed customizable [loading_screen] branding into GlobalState["americasm:loading_screen"]
        // (and bounded companion keys when needed, each strictly <= MAX_BAG_STR_LEN).
        for (key, maybe_val) in config.loading_screen.to_state_bag_entries(&config.name) {
            if let Some(val) = maybe_val {
                state_bags.apply_authoritative(BagTarget::Global, key, BagValue::Str(val), true);
            }
        }

        let rcon = match &config.rcon_password {
            Some(pw) if !pw.is_empty() => {
                // Audit rcon-01: one captured RCON session is enough to test password guesses
                // offline, and command output is not encrypted, so RCON stays on loopback unless
                // the operator opts in.
                if !rcon_bind_is_loopback(&config.rcon_bind) {
                    if !config.rcon_allow_remote {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "rcon_bind '{}' is not a loopback address. RCON traffic is not encrypted and its password can be attacked offline from a captured session. Bind it to 127.0.0.1 and use an SSH tunnel, or set rcon_allow_remote = true to accept the risk",
                                config.rcon_bind
                            ),
                        ));
                    }
                    tracing::warn!(
                        rcon_bind = %config.rcon_bind,
                        "RCON listens on a non-loopback address (rcon_allow_remote = true): traffic is not encrypted and the password can be attacked offline from a captured session"
                    );
                }
                Some(RconServer::bind(&config.rcon_bind, pw)?)
            }
            _ => None,
        };
        let asset_http = match &config.asset_http_bind {
            Some(bind) if !bind.trim().is_empty() => {
                // When tests bind an ephemeral UDP port (`*:0`) with the untouched default
                // `asset_http_bind`, bind an ephemeral loopback TCP port so parallel tests never
                // collide on `:30122`.
                let effective_bind = if config.bind.trim().ends_with(":0")
                    && bind.trim() == crate::config::DEFAULT_ASSET_HTTP_BIND
                {
                    "127.0.0.1:0"
                } else {
                    bind.trim()
                };
                Some(AssetHttpServer::bind(effective_bind)?)
            }
            _ => None,
        };
        // Tell clients (over the encrypted join State Bag sync) which TCP port serves assets,
        // instead of leaving them to guess UDP port + 2; 0 means no asset server.
        state_bags.apply_authoritative(
            BagTarget::Global,
            ASSET_HTTP_PORT_BAG_KEY,
            BagValue::Int(
                asset_http
                    .as_ref()
                    .map_or(0, |h| i64::from(h.local_addr().port())),
            ),
            true,
        );
        let admin_http = match &config.admin_api_token {
            Some(tok) if !tok.trim().is_empty() => {
                Some(AdminHttpServer::bind(&config.admin_api_bind, tok)?)
            }
            _ => None,
        };
        let web_panel = match (&config.web_panel_bind, &config.admin_api_token) {
            (Some(bind), Some(tok)) if !bind.trim().is_empty() && !tok.trim().is_empty() => {
                Some(AdminHttpServer::bind_web_panel(bind, tok)?)
            }
            _ => None,
        };
        let webhook = WebhookDispatcher::new(config.webhook_allowed_hosts.clone());
        let economy_bridge = Arc::new(ServerEconomyBridge::new(
            economy.accounts().cloned().collect(),
            db.as_ref().map(ServerDb::handle),
        ));
        let mut resource_mgr =
            ResourceManager::new(&config.resources_dir, config.lua_sandbox);
        resource_mgr.set_signed_resource_policy(
            config.require_signed_resources,
            &config.resource_signing_pubkeys,
        );
        if config.require_signed_resources
            && let Some(db_path) = &config.db_path
        {
            resource_mgr.set_signed_version_floor_file(db_path.with_extension("signed_floor"));
        }
        if let Some(server_db) = &db {
            let db_handle = Arc::new(server_db.handle());
            resource_mgr.set_db_bridge(Some(db_handle.clone()));
            resource_mgr.set_kvp_bridge(Some(db_handle));
        }
        resource_mgr.set_http_bridge(Some(Arc::new(webhook.handle())));
        resource_mgr.set_economy_bridge(Some(economy_bridge.clone()));
        // Initialize native Rust ACE engine with defaults + SQLite WAL + server.toml + admin_identities.
        {
            let ace_arc = resource_mgr.ace();
            let mut ace = ace_arc.lock().unwrap_or_else(|e| e.into_inner());
            let _ = ace.add_ace("group.owner", "*", true, None);
            let _ = ace.add_ace("group.admin", "command.*", true, None);
            let _ = ace.add_ace("group.admin", "admin.*", true, None);
            ace.load_persistent(&persisted_ace_principals, &persisted_ace_rules);
            ace.load_persistent(&config.ace_principals, &config.ace_rules);
            for raw_id in &config.admin_identities {
                let norm = raw_id.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    let principal = if norm.starts_with("identifier.") {
                        norm
                    } else {
                        format!("identifier.{norm}")
                    };
                    let _ = ace.add_principal(&principal, "group.owner", None);
                }
            }
        }
        if config.has_capabilities_section {
            resource_mgr.set_capability_policy(CapabilityPolicy {
                allow_http_resources: Some(config.allow_http_resources.iter().cloned().collect()),
                allow_ace_mutate_resources: Some(
                    config.allow_ace_mutate_resources.iter().cloned().collect(),
                ),
            });
        }
        for (k, v) in &config.convars {
            let _ =
                resource_mgr.set_convar_scoped(k, v, americasm_scripting::ConVarScope::ServerOnly);
        }
        for (k, v) in &config.replicated_convars {
            let _ =
                resource_mgr.set_convar_scoped(k, v, americasm_scripting::ConVarScope::Replicated);
        }
        for (k, v) in &config.server_info_convars {
            let _ =
                resource_mgr.set_convar_scoped(k, v, americasm_scripting::ConVarScope::ServerInfo);
        }
        // Resources switch optional roleplay mechanics on the gameplay preset, so it is always
        // readable through GetConvar("world_preset"), even when server.toml leaves it implicit.
        if !config
            .replicated_convars
            .keys()
            .any(|k| k.eq_ignore_ascii_case("world_preset"))
        {
            let _ = resource_mgr.set_convar_scoped(
                "world_preset",
                &config.preset.to_string(),
                americasm_scripting::ConVarScope::Replicated,
            );
        }
        // FiveM scripts read the server name and slot count through GetConvar("sv_hostname") /
        // GetConvarInt("sv_maxclients"); expose them unless the operator set them explicitly.
        for (key, value) in [
            ("sv_hostname", config.name.clone()),
            ("sv_maxclients", config.max_players.to_string()),
        ] {
            let already = config
                .convars
                .keys()
                .chain(config.replicated_convars.keys())
                .chain(config.server_info_convars.keys())
                .any(|k| k.eq_ignore_ascii_case(key));
            if !already {
                let _ = resource_mgr.set_convar_scoped(
                    key,
                    &value,
                    americasm_scripting::ConVarScope::ServerInfo,
                );
            }
        }
        let (_discovered_count, discover_errs) = resource_mgr.refresh();
        for (dir, err) in discover_errs {
            tracing::warn!(resource_dir = %dir, %err, "skipped invalid resource manifest");
        }

        let mut masterlist_last_error = None;
        let (heartbeat_tx, heartbeat_result_rx) = match config
            .masterlist_url
            .clone()
            .filter(|u| !u.trim().is_empty())
        {
            Some(url) => match masterlist_http_target(&url) {
                Ok(_) => {
                    let (tx, rx) = spawn_heartbeat_worker(url);
                    (Some(tx), Some(rx))
                }
                Err(err) => {
                    tracing::error!(%url, %err, "masterlist heartbeats disabled");
                    masterlist_last_error = Some(err.to_string());
                    (None, None)
                }
            },
            None => (None, None),
        };
        if config.masterlist_v2_enabled {
            // The masterlist protocol has one transport (`POST /v1/heartbeat`). v2 heartbeats are
            // built, validated and kept for `last_heartbeat_v2`, but no masterlist receives them.
            tracing::warn!(
                "masterlist_v2_enabled: v2 heartbeats are built locally only; the public listing \
                 is delivered by the v1 heartbeat"
            );
        }

        let now = Instant::now();
        let tick_interval = Duration::from_secs_f64(1.0 / f64::from(config.tick_rate_hz));
        let client_timeout = Duration::from_millis(config.client_timeout_ms);
        let initial_bot = config.initial_bot_mode;

        let sp_switches = SpDisableSwitches {
            disable_sp_economy: config.disable_sp_economy,
            ..SpDisableSwitches::default()
        };

        let mut entity_authority = EntityAuthority::new();
        let mut max_persisted_vid = 0u32;
        for pv in persisted_vehicles {
            max_persisted_vid = max_persisted_vid.max(pv.net_id);
            let nid = NetEntityId(pv.net_id);
            entity_authority.load_persisted_vehicle(
                nid,
                pv.model,
                pv.pos,
                pv.rot_quat,
                pv.routing_bucket,
                pv.locked,
            );
            let target = BagTarget::Entity(nid);
            let _ =
                state_bags.apply_authoritative(target, "veh:plate", BagValue::Str(pv.plate), true);
            let _ = state_bags.apply_authoritative(
                target,
                "veh:color_primary",
                BagValue::Int(i64::from(pv.color_primary)),
                true,
            );
            let _ = state_bags.apply_authoritative(
                target,
                "veh:color_secondary",
                BagValue::Int(i64::from(pv.color_secondary)),
                true,
            );
            let _ = state_bags.apply_authoritative(
                target,
                "veh:body_hp",
                BagValue::Float(f64::from(pv.body_health)),
                true,
            );
            let _ = state_bags.apply_authoritative(
                target,
                "veh:engine_hp",
                BagValue::Float(f64::from(pv.engine_health)),
                true,
            );
            let _ = state_bags.apply_authoritative(
                target,
                "veh:locked",
                BagValue::Bool(pv.locked),
                true,
            );
            if !pv.owner_identity.is_empty() {
                let _ = state_bags.apply_authoritative(
                    target,
                    "veh:owner_identity",
                    BagValue::Str(pv.owner_identity),
                    true,
                );
            }
        }
        for pp in persisted_props {
            max_persisted_vid = max_persisted_vid.max(pp.net_id);
            let nid = NetEntityId(pp.net_id);
            if let Some(loaded) = entity_authority.load_persisted_prop(
                nid,
                pp.model,
                pp.pos,
                pp.rot_quat,
                pp.routing_bucket,
                pp.frozen,
                pp.owner_resource,
                pp.meta_json,
            ) {
                let meta_json = loaded.to_state_bag_json();
                let _ = state_bags.apply_authoritative(
                    BagTarget::Entity(nid),
                    WORLD_PROP_META_BAG_KEY,
                    BagValue::Str(meta_json),
                    true,
                );
            }
        }
        let next_vehicle_id = max_persisted_vid.saturating_add(1).max(1);
        resource_mgr.sync_next_entity_id(next_vehicle_id);
        if !entity_authority.is_empty() || entity_authority.world_prop_count() > 0 {
            tracing::info!(
                vehicles = entity_authority.len(),
                world_props = entity_authority.world_prop_count(),
                "loaded persisted world entities from SQLite WAL"
            );
        }

        let mut world_state = WorldStateManager::new();
        let mut initial_env = world_state.env().clone();
        initial_env.enable_wanted_police = config.enable_wanted_police;
        world_state.set_env(initial_env);
        let _ = state_bags.apply_authoritative(
            BagTarget::Global,
            "world:wanted_police",
            BagValue::Bool(config.enable_wanted_police),
            true,
        );

        let anticheat_v2 = AntiCheatEngine::new(config.anticheat.policy.clone());
        let salted_bans = {
            let salt = *blake3::hash(&server_identity.verifying_key_bytes()).as_bytes();
            SaltedBanMatcher::new(salt)
        };
        let pcap_recorder = ServerPcapRecorder::new(2048, config.tick_rate_hz);
        let (clip_written_tx, clip_written_rx) = mpsc::channel::<String>();

        let mut server = Self {
            config,
            socket,
            local_addr,
            resources,
            server_identity,
            handshake_ctx,
            allowed_build_hashes,
            db,
            bans,
            whitelist,
            ip_guard,
            discover_global_bucket: TokenBucket::new(100.0, 100.0, now),
            discover_ip_buckets: HashMap::new(),
            state_bags,
            entity_authority,
            lag_comp: LagCompensator::new(),
            world_state,
            sp_switches,
            traffic_density: 100,
            ped_density: 100,
            pvp_friendly_fire: true,
            weather_name: "CLEAR".to_owned(),
            character_store,
            economy,
            economy_bridge,
            audit_log,
            history,
            maintenance: None,
            log_buffer: Arc::new(LogRingBuffer::new()),
            log_buffer_fed_by_tracing: false,
            tick_ema_us: 0.0,
            tick_deadline_misses: 0,
            tick_last_late_us: 0,
            tick_samples_us: [0u64; 64],
            tick_sample_idx: 0,
            tick_sample_count: 0,
            tick_hist_buckets: [0u64; 7],
            tick_hist_count: 0,
            tick_hist_sum_secs: 0.0,
            voice_router: VoiceRouter::default(),
            webhook,
            resource_mgr,
            asset_http,
            admin_http,
            web_panel,
            rcon,
            heartbeat_tx,
            heartbeat_result_rx,
            masterlist_last_accepted: None,
            masterlist_last_error,
            last_heartbeat_sent: None,
            heartbeat_v2_seq: 0,
            last_heartbeat_v2: None,
            quit_requested: false,
            started_at: now,
            last_broadcast: now,
            last_telemetry_log: now,
            last_housekeeping: now,
            capacity_warned: std::collections::BTreeSet::new(),
            last_slow_tick_log: None,
            last_pop_owner_sync: now,
            world_vehicles_dirty: false,
            world_props_dirty: false,
            tick_interval,
            client_timeout,
            server_tick: 0,
            next_player_id: 1,
            next_bot_num: 1,
            next_vehicle_id,
            next_connecting_token: 1,
            manifest_revision: 1,
            pending_sessions: HashMap::new(),
            connecting_queue: HashMap::new(),
            connecting_addr_to_token: HashMap::new(),
            clients: ClientTable::new(),
            addr_to_id: HashMap::new(),
            session_to_id: HashMap::new(),
            nat_rebinds: 0,
            bots: BTreeMap::new(),
            ghost_trail: VecDeque::new(),
            vehicles: HashMap::new(),
            owner_vehicle: HashMap::new(),
            ephemeral_vehicles: BTreeSet::new(),
            last_broadcast_vehicles: HashMap::new(),
            vehicle_relay_stamps: HashMap::new(),
            pending_vehicle_removals: Vec::new(),
            rx_packets: 0,
            tx_packets: 0,
            rx_dropped_packets: 0,
            udp_recv_err_logged_at: None,
            udp_recv_err_suppressed: 0,
            tx_buf: Vec::with_capacity(MAX_PACKET_SIZE),
            wire_tx_buf: Vec::with_capacity(MAX_WIRE_PACKET_SIZE),
            plain_rx_buf: Vec::with_capacity(MAX_PACKET_SIZE),
            compact_actors: CompactActorBuffers::default(),
            compact_vehicles: CompactVehicleBuffers::default(),
            worker_scratches: (0..8).map(|_| WorkerTxScratch::new()).collect(),
            scratch_player_positions: Vec::with_capacity(64),
            script_revived_in_hook: BTreeSet::new(),
            scratch_voice_listeners: Vec::with_capacity(64),
            scratch_voice_recipients: Vec::with_capacity(16),
            scratch_resends: Vec::with_capacity(16),
            scratch_ordered_msgs: Vec::with_capacity(8),
            scratch_migrations: Vec::with_capacity(8),
            scratch_timed_out: Vec::with_capacity(8),
            scratch_mirror_ids: Vec::new(),
            scratch_mirror_vehs: Vec::new(),
            scratch_prio_candidates: Vec::with_capacity(128),
            pending_state_bag_deltas: BTreeMap::new(),
            spatial_grid: SpatialHashGrid::new(),
            zone_pop_owner: ZonePopulationOwner::new(),
            onesync_scope_enters_total: 0,
            onesync_scope_leaves_total: 0,
            onesync_epoch_migrations_total: 0,
            onesync_stale_epoch_rejects_total: 0,
            onesync_last_near_count: 0,
            onesync_last_mid_count: 0,
            onesync_last_far_count: 0,
            scratch_scoped_entities: Vec::with_capacity(128),
            scratch_scope_entries: Vec::with_capacity(128),
            anticheat_v2,
            anticheat_findings: VecDeque::with_capacity(64),
            anticheat_last_emit: HashMap::new(),
            anticheat_violations_total: 0,
            ended_sessions: HashMap::new(),
            queue_grace: QueueGraceTable::default(),
            salted_bans,
            pcap_recorder,
            clip_written_tx,
            clip_written_rx,
            last_backup_path: None,
        };

        if let Some(mode) = initial_bot {
            let models = std::env::var("AMERICASM_BOT_MODELS")
                .map(|v| parse_bot_models(&v))
                .unwrap_or_default();
            if models.is_empty() {
                server.add_bot(mode, 0);
            }
            for model in models {
                server.add_bot(mode, model);
            }
        }

        let ensured = server.config.ensured_resources.clone();
        if !ensured.is_empty() && !server.config.resources_dir.is_dir() {
            tracing::warn!(
                resources_dir = %server.config.resources_dir.display(),
                count = ensured.len(),
                "resources directory not found; skipping auto-ensure of configured resources"
            );
        } else {
            for res_name in ensured {
                if let Err(err) = server.ensure_resource(&res_name) {
                    tracing::warn!(resource = %res_name, %err, "failed to auto-ensure configured resource");
                }
            }
        }

        // defaults-01: warn when nothing enforces movement (legacy guard off and Anti-Cheat v2 off
        // or only logging speed/teleport findings).
        let ac = &server.config.anticheat;
        let v2_enforces_movement = ac.enabled
            && [AntiCheatRule::MovementSpeed, AntiCheatRule::Teleport]
                .into_iter()
                .any(|r| {
                    !matches!(
                        ac.policy.action_for(r),
                        AntiCheatAction::Log | AntiCheatAction::Warn
                    )
                });
        if !server.config.enable_anticheat && !v2_enforces_movement {
            tracing::warn!(
                "no movement enforcement: enable_anticheat = false and Anti-Cheat v2 speed/teleport \
                 actions are log/warn only; modified clients can teleport freely"
            );
        }

        Ok(server)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    pub fn server_identity_id(&self) -> &PlayerIdentityId {
        self.handshake_ctx.identity_id()
    }

    pub fn client_identity(&self, id: PlayerId) -> Option<&PlayerIdentityId> {
        self.clients.get(&id).map(|c| &c.identity_id)
    }

    /// Returns the server's 32-byte Ed25519 public key (for client pinning / TOFU).
    pub fn server_ed_pub(&self) -> [u8; 32] {
        self.handshake_ctx.server_ed_pub()
    }

    /// Total authenticated mid-session NAT IP:port rebinds performed without dropping sessions.
    pub fn nat_rebinds(&self) -> u64 {
        self.nat_rebinds
    }

    /// Returns the latest `StateSnapshot` tick acknowledged by `id`, if connected.
    pub fn client_acked_snapshot_tick(&self, id: PlayerId) -> Option<u32> {
        self.clients.get(&id).map(|c| c.acked_snapshot_tick)
    }

    /// Returns total encrypted snapshot wire bytes sent to `id`, if connected.
    pub fn client_egress_bytes(&self, id: PlayerId) -> Option<u64> {
        self.clients.get(&id).map(|c| c.egress_bytes_sent)
    }

    /// Returns a connected client's current observed UDP `SocketAddr` (reflects live NAT rebinds).
    pub fn client_addr(&self, id: PlayerId) -> Option<SocketAddr> {
        self.clients.get(&id).map(|c| c.addr)
    }

    pub fn ban_list(&self) -> &BanList {
        &self.bans
    }

    pub fn state_bags(&self) -> &StateBagStore {
        &self.state_bags
    }

    pub fn entity_authority(&self) -> &EntityAuthority {
        &self.entity_authority
    }

    pub fn lag_comp(&self) -> &LagCompensator {
        &self.lag_comp
    }

    pub fn lag_comp_mut(&mut self) -> &mut LagCompensator {
        &mut self.lag_comp
    }

    pub fn world_state(&self) -> &WorldStateManager {
        &self.world_state
    }

    pub fn world_state_mut(&mut self) -> &mut WorldStateManager {
        &mut self.world_state
    }

    pub fn character_store(&self) -> &CharacterStore {
        &self.character_store
    }

    pub fn character_store_mut(&mut self) -> &mut CharacterStore {
        &mut self.character_store
    }

    pub fn voice_router(&self) -> &VoiceRouter {
        &self.voice_router
    }

    pub fn voice_router_mut(&mut self) -> &mut VoiceRouter {
        &mut self.voice_router
    }

    /// Updates synchronized world clock/weather/population settings and broadcasts to all clients.
    pub fn set_world_env(&mut self, env: WorldEnvState) -> WorldEnvState {
        let canonical = self.world_state.set_env(env);
        self.broadcast_reliable(
            ReliableMsg::WorldEnvState(canonical.clone()),
            None,
            Instant::now(),
        );
        canonical
    }

    /// Enables or disables opt-in server population control (`false` by default).
    pub fn set_population_control(&mut self, enabled: bool, density: f32) -> WorldEnvState {
        let canonical = self.world_state.set_population_control(enabled, density);
        self.broadcast_reliable(
            ReliableMsg::WorldEnvState(canonical.clone()),
            None,
            Instant::now(),
        );
        canonical
    }

    pub fn rcon_addr(&self) -> Option<SocketAddr> {
        self.rcon.as_ref().map(RconServer::local_addr)
    }

    pub fn asset_http_addr(&self) -> Option<SocketAddr> {
        self.asset_http.as_ref().map(AssetHttpServer::local_addr)
    }

    pub fn admin_http_addr(&self) -> Option<SocketAddr> {
        self.admin_http.as_ref().map(AdminHttpServer::local_addr)
    }

    /// Returns the bound address of the built-in localhost Web Admin Panel + `/setup` wizard, if enabled.
    pub fn web_panel_addr(&self) -> Option<SocketAddr> {
        self.web_panel.as_ref().map(AdminHttpServer::local_addr)
    }

    pub fn economy(&self) -> &EconomyStore {
        &self.economy
    }

    pub fn economy_mut(&mut self) -> &mut EconomyStore {
        &mut self.economy
    }

    /// Returns a cloneable handle to the off-tick SQLite WAL worker, if enabled.
    pub fn db_handle(&self) -> Option<ServerDbHandle> {
        self.db.as_ref().map(ServerDb::handle)
    }

    /// Synchronously flushes all queued off-tick SQLite WAL writes to disk.
    pub fn flush_db(&self) -> Result<(), String> {
        match &self.db {
            Some(db) => db.flush(),
            None => Ok(()),
        }
    }

    /// Returns a cloneable handle to the SSRF-safe outbound webhook dispatcher.
    pub fn webhook_handle(&self) -> WebhookHandle {
        self.webhook.handle()
    }

    /// Number of clients currently held in `playerConnecting` deferrals.
    pub fn connecting_queue_len(&self) -> usize {
        self.connecting_queue.len()
    }

    /// Latest `deferrals.update(msg)` message recorded for a deferred connection token.
    pub fn connecting_status_message(&self, token: u64) -> Option<&str> {
        self.connecting_queue
            .get(&token)
            .and_then(|e| e.last_update_msg.as_deref())
    }

    pub fn audit_log(&self) -> &AdminAuditLog {
        &self.audit_log
    }

    pub fn sp_switches(&self) -> &SpDisableSwitches {
        &self.sp_switches
    }

    /// Returns a player's (or bot's) current resource-based routing bucket (dimension ID).
    pub fn player_routing_bucket(&self, player_id: PlayerId) -> Option<u32> {
        self.clients
            .get(&player_id)
            .map(|c| c.routing_bucket)
            .or_else(|| self.bots.get(&player_id).map(|b| b.routing_bucket))
    }

    /// Moves a player (or bot) into routing bucket `bucket`, sending `PlayerLeave` / `PlayerJoin`
    /// visibility deltas between old and new buckets and resetting peer/vehicle first-sync bitsets
    /// so re-entering any bucket immediately delivers full models (0 invisible players & 0 frozen ghosts!).
    pub fn set_player_routing_bucket(&mut self, player_id: PlayerId, bucket: u32) -> bool {
        let mut old_bucket = None;
        let mut moved_peer: Option<PeerInfo> = None;
        let mut is_real_client = false;
        // Cars the moving client was shown in its old bucket: it is told to drop them before the
        // seen set is cleared, or they stay on its screen until the client's stale timeout.
        let mut stale_vehicles: Vec<NetEntityId> = Vec::new();

        if let Some(client) = self.clients.get_mut(&player_id) {
            old_bucket = Some(client.routing_bucket);
            moved_peer = Some(PeerInfo {
                player_id,
                nickname: client.nickname.clone(),
                ped_model: client.ped_model,
            });
            is_real_client = true;
            if client.routing_bucket != bucket {
                for veh in self.entity_authority.vehicles_slice() {
                    if client.seen_vehicles.contains(veh.net_id.raw())
                        && self.entity_authority.bucket_of(veh.net_id) != bucket
                    {
                        stale_vehicles.push(veh.net_id);
                    }
                }
                client.routing_bucket = bucket;
                client.seen_peers.clear();
                client.seen_vehicles.clear();
            }
        } else if let Some(bot) = self.bots.get_mut(&player_id) {
            old_bucket = Some(bot.routing_bucket);
            moved_peer = Some(PeerInfo {
                player_id,
                nickname: bot.nickname.clone(),
                ped_model: bot.ped_model,
            });
            bot.routing_bucket = bucket;
        }
        let (Some(prev_bucket), Some(peer_info)) = (old_bucket, moved_peer) else {
            return false;
        };
        let raw_id = u32::from(player_id.raw());
        if prev_bucket != bucket {
            self.forget_peer(raw_id);
            if let Some(client) = self.clients.get_mut(&player_id) {
                client
                    .pending_join_msgs
                    .retain(|msg| !matches!(msg, ReliableMsg::PlayerJoin { .. }));
            }
        }
        let now = Instant::now();
        if !stale_vehicles.is_empty() {
            self.send_scoped_vehicle_removals(&[(player_id, stale_vehicles)], now);
        }

        if prev_bucket != bucket {
            // Collect peers in the old bucket and new bucket for bidirectional visibility deltas.
            let mut old_bucket_clients: Vec<PlayerId> = Vec::new();
            let mut new_bucket_clients: Vec<PlayerId> = Vec::new();
            let mut old_bucket_peer_ids: Vec<PlayerId> = Vec::new();
            let mut new_bucket_peers: Vec<PeerInfo> = Vec::new();

            for c in self.clients.values() {
                if c.player_id == player_id {
                    continue;
                }
                if c.routing_bucket == prev_bucket {
                    old_bucket_clients.push(c.player_id);
                    old_bucket_peer_ids.push(c.player_id);
                } else if c.routing_bucket == bucket {
                    new_bucket_clients.push(c.player_id);
                    new_bucket_peers.push(PeerInfo {
                        player_id: c.player_id,
                        nickname: c.nickname.clone(),
                        ped_model: c.ped_model,
                    });
                }
            }
            for b in self.bots.values() {
                if b.player_id == player_id {
                    continue;
                }
                if b.routing_bucket == prev_bucket {
                    old_bucket_peer_ids.push(b.player_id);
                } else if b.routing_bucket == bucket {
                    new_bucket_peers.push(PeerInfo {
                        player_id: b.player_id,
                        nickname: b.nickname.clone(),
                        ped_model: b.ped_model,
                    });
                }
            }

            // 1. Old-bucket peers despawn the departing player.
            for other_id in old_bucket_clients {
                if let Some(pkt) = self.clients.get_mut(&other_id).map(|c| {
                    c.reliable.queue_reliable(
                        ReliableMsg::PlayerLeave {
                            player_id,
                            reason: "routing_bucket".to_owned(),
                        },
                        now,
                    )
                }) {
                    self.send_to_client_id(other_id, &pkt);
                }
            }
            // 2. New-bucket peers spawn the arriving player.
            for other_id in new_bucket_clients {
                if let Some(pkt) = self.clients.get_mut(&other_id).map(|c| {
                    c.reliable.queue_reliable(
                        ReliableMsg::PlayerJoin {
                            player: peer_info.clone(),
                        },
                        now,
                    )
                }) {
                    self.send_to_client_id(other_id, &pkt);
                }
            }
            // 3. Moving real client despawns old-bucket peers and spawns new-bucket peers, and
            //    sees the new bucket's doors.
            if is_real_client {
                for door in self.world_state.door_changes_between(prev_bucket, bucket) {
                    let _ = self.queue_client_reliable(
                        player_id,
                        ReliableLane::Events,
                        ReliableMsg::DoorState(door),
                        now,
                    );
                }
                for old_pid in old_bucket_peer_ids {
                    if let Some(pkt) = self.clients.get_mut(&player_id).map(|c| {
                        c.reliable.queue_reliable(
                            ReliableMsg::PlayerLeave {
                                player_id: old_pid,
                                reason: "routing_bucket".to_owned(),
                            },
                            now,
                        )
                    }) {
                        self.send_to_client_id(player_id, &pkt);
                    }
                }
                for new_peer in new_bucket_peers {
                    if let Some(pkt) = self.clients.get_mut(&player_id).map(|c| {
                        c.reliable
                            .queue_reliable(ReliableMsg::PlayerJoin { player: new_peer }, now)
                    }) {
                        self.send_to_client_id(player_id, &pkt);
                    }
                }
            }
        }

        if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
            BagTarget::Player(player_id),
            "routing_bucket",
            BagValue::Int(i64::from(bucket)),
            true,
        ) {
            self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
        }
        tracing::info!(%player_id, prev_bucket, bucket, "updated player routing bucket");
        true
    }

    /// Reads a server ConVar by name (case-insensitive).
    pub fn get_convar(&self, name: &str) -> Option<String> {
        self.resource_mgr.get_convar(name)
    }

    /// Sets a server ConVar with an explicit [`americasm_scripting::ConVarScope`].
    ///
    /// When `scope == ConVarScope::Replicated`, replicates it to `GlobalState["__convar:<name>"]`
    /// (and V2 compat `"convar:<name>"`). `ServerOnly` ConVars are NEVER replicated!
    pub fn set_convar_scoped(
        &mut self,
        name: &str,
        value: &str,
        scope: americasm_scripting::ConVarScope,
    ) -> Result<(), String> {
        self.resource_mgr
            .set_convar_scoped(name, value, scope)
            .map_err(|e| e.to_string())?;
        let norm = name.trim().to_ascii_lowercase();
        let now = Instant::now();
        if scope == americasm_scripting::ConVarScope::Replicated {
            for bag_key in [
                format!("{}{norm}", americasm_scripting::CONVAR_STATE_BAG_PREFIX),
                format!("convar:{norm}"),
            ] {
                if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                    BagTarget::Global,
                    bag_key,
                    BagValue::Str(value.to_owned()),
                    true,
                ) {
                    self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
                }
            }
        } else {
            // Ensure downgrading a previously replicated ConVar to ServerOnly/ServerInfo
            // removes it from GlobalState so it can never remain replicated.
            for bag_key in [
                format!("{}{norm}", americasm_scripting::CONVAR_STATE_BAG_PREFIX),
                format!("convar:{norm}"),
            ] {
                if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                    BagTarget::Global,
                    bag_key,
                    BagValue::Null,
                    true,
                ) {
                    self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
                }
            }
        }
        Ok(())
    }

    /// Sets a server ConVar and, when `replicated == true`, replicates it to `GlobalState["__convar:<name>"]`.
    pub fn set_convar(&mut self, name: &str, value: &str, replicated: bool) -> Result<(), String> {
        let scope = if replicated {
            americasm_scripting::ConVarScope::Replicated
        } else {
            americasm_scripting::ConVarScope::ServerOnly
        };
        self.set_convar_scoped(name, value, scope)
    }

    /// Serializes all ConVars for `GET /v1/convars`, automatically redacting sensitive `ServerOnly` values.
    pub fn convars_json(&self) -> String {
        let entries = self.resource_mgr.convars_scoped_snapshot();
        let items: Vec<String> = entries
            .iter()
            .map(|(k, v, scope)| {
                let redacted = americasm_scripting::should_redact_convar(k, *scope);
                let display_val = if redacted { "[REDACTED]" } else { v.as_str() };
                format!(
                    r#"{{"key":"{}","value":"{}","scope":"{}","replicated":{},"redacted":{}}}"#,
                    escape_json_str(k),
                    escape_json_str(display_val),
                    scope.as_str(),
                    *scope == americasm_scripting::ConVarScope::Replicated,
                    redacted,
                )
            })
            .collect();
        format!(
            r#"{{"count":{},"convars":[{}]}}"#,
            items.len(),
            items.join(",")
        )
    }

    /// Returns a networked vehicle's current routing bucket, if tracked.
    pub fn entity_routing_bucket(&self, net_id: NetEntityId) -> Option<u32> {
        self.entity_authority
            .vehicle(net_id)
            .map(|_| self.entity_authority.bucket_of(net_id))
    }

    /// Moves a networked vehicle entity into routing bucket `bucket`.
    pub fn set_entity_routing_bucket(&mut self, net_id: NetEntityId, bucket: u32) -> bool {
        if !self.entity_authority.set_entity_bucket(net_id, bucket) {
            return false;
        }
        let raw_vid = net_id.raw();
        // Observers outside the new bucket that were shown the car are told to drop it now;
        // everyone's seen bit is cleared so the new bucket gets a fresh first sync.
        let mut removals: Vec<(PlayerId, Vec<NetEntityId>)> = Vec::new();
        for client in self.clients.values_mut() {
            if client.seen_vehicles.contains(raw_vid) && client.routing_bucket != bucket {
                removals.push((client.player_id, vec![net_id]));
            }
            client.seen_vehicles.remove(raw_vid);
        }
        if !removals.is_empty() {
            self.send_scoped_vehicle_removals(&removals, Instant::now());
        }
        tracing::info!(%net_id, bucket, "updated entity routing bucket");
        true
    }

    /// Sends each listed client a `VehicleRemoved` event for its own list of cars (one event per
    /// [`MAX_VEHICLES_REMOVED_PER_EVENT`]). Callers clear the matching seen bits themselves.
    fn send_scoped_vehicle_removals(
        &mut self,
        removals: &[(PlayerId, Vec<NetEntityId>)],
        now: Instant,
    ) {
        let tick = self.server_tick;
        for (pid, ids) in removals {
            for chunk in ids.chunks(MAX_VEHICLES_REMOVED_PER_EVENT) {
                let _ = self.queue_client_reliable(
                    *pid,
                    ReliableLane::Events,
                    ReliableMsg::NetEvent {
                        sender_id: PlayerId::SERVER,
                        target: EventTarget::Player(*pid),
                        name: EVENT_VEHICLE_REMOVED.to_owned(),
                        payload: encode_vehicle_removed(tick, chunk),
                    },
                    now,
                );
            }
        }
    }

    /// Applies a partial `SpDisableSwitches` patch, syncs economy/population policy,
    /// updates `GlobalState.server_policy`, and broadcasts `cta:server_policy` to all clients.
    pub fn apply_sp_switches_patch(&mut self, patch: &SwitchesPatch) -> Vec<&'static str> {
        let prev_pop = self.sp_switches.server_controls_population;
        let changed = patch.apply_to(&mut self.sp_switches);
        self.config.disable_sp_economy = self.sp_switches.disable_sp_economy;

        let now = Instant::now();
        if self.sp_switches.server_controls_population != prev_pop {
            let density = self.world_state.env().population_density;
            let env = self
                .world_state
                .set_population_control(self.sp_switches.server_controls_population, density);
            self.broadcast_reliable(ReliableMsg::WorldEnvState(env), None, now);
        }

        let policy_json = self.sp_switches_json(false);
        let bag_json = self.sp_switches_bag_json();
        if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
            BagTarget::Global,
            "server_policy",
            BagValue::Str(bag_json),
            true,
        ) {
            self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
        }
        self.broadcast_reliable(
            ReliableMsg::NetEvent {
                target: EventTarget::Broadcast,
                sender_id: PlayerId::SERVER,
                name: EVENT_SERVER_POLICY.to_owned(),
                payload: policy_json.into_bytes(),
            },
            None,
            now,
        );
        changed
    }

    /// Compact policy summary fitting strictly within `MAX_BAG_STR_LEN` (256 B) for `GlobalState`.
    fn sp_switches_bag_json(&self) -> String {
        let sw = &self.sp_switches;
        format!(
            r#"{{"profile":"{}","disable_wanted":{},"disable_sp_economy":{},"server_controls_respawn":{},"server_controls_time_weather":{},"server_controls_population":{},"disable_sp_criminal_profile":{},"disable_sp_story_hud":{}}}"#,
            self.config.profile,
            sw.disable_wanted,
            sw.disable_sp_economy,
            sw.server_controls_respawn,
            sw.server_controls_time_weather,
            sw.server_controls_population,
            sw.disable_sp_criminal_profile,
            sw.disable_sp_story_hud,
        )
    }

    fn sp_switches_json(&self, include_ok: bool) -> String {
        let sw = &self.sp_switches;
        let prefix = if include_ok { r#""ok":true,"# } else { "" };
        format!(
            r#"{{{prefix}"profile":"{}","disable_story_missions":{},"disable_cutscenes":{},"disable_intro_prologue":{},"disable_sp_autosave":{},"disable_character_switch":{},"disable_story_phone_sms":{},"disable_mission_markers_blips":{},"disable_sp_random_events":{},"disable_sp_criminal_profile":{},"disable_sp_story_hud":{},"disable_pause_on_menu_or_focus":{},"disable_slowmo_special_ability":{},"disable_wanted":{},"disable_sp_economy":{},"disable_sp_shops_garages":{},"disable_sp_stats":{},"server_controls_respawn":{},"disable_achievements":{},"block_platform_online":{},"server_controls_time_weather":{},"server_controls_population":{}}}"#,
            self.config.profile,
            sw.disable_story_missions,
            sw.disable_cutscenes,
            sw.disable_intro_prologue,
            sw.disable_sp_autosave,
            sw.disable_character_switch,
            sw.disable_story_phone_sms,
            sw.disable_mission_markers_blips,
            sw.disable_sp_random_events,
            sw.disable_sp_criminal_profile,
            sw.disable_sp_story_hud,
            sw.disable_pause_on_menu_or_focus,
            sw.disable_slowmo_special_ability,
            sw.disable_wanted,
            sw.disable_sp_economy,
            sw.disable_sp_shops_garages,
            sw.disable_sp_stats,
            sw.server_controls_respawn,
            sw.disable_achievements,
            sw.block_platform_online,
            sw.server_controls_time_weather,
            sw.server_controls_population,
        )
    }

    pub fn resource_manager(&self) -> &ResourceManager {
        &self.resource_mgr
    }

    pub fn resource_manager_mut(&mut self) -> &mut ResourceManager {
        &mut self.resource_mgr
    }

    /// Evaluates whether a connected client is authorized for ACE `object` via its verified
    /// Ed25519 `cta:` principal, persistent/ephemeral ACE rules, or `admin_identities` / loopback admin.
    pub fn is_client_ace_allowed(&self, player_id: PlayerId, object: &str) -> bool {
        if player_id == PlayerId::SERVER {
            return true;
        }
        let Some(client) = self.clients.get(&player_id) else {
            return false;
        };
        if is_authorized_admin(
            &client.identity_id,
            client.addr.ip(),
            &self.config.admin_identities,
            self.config.allow_loopback_admin,
        ) {
            return true;
        }
        self.resource_mgr
            .ace()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_identity_allowed(client.identity_id.as_str(), object)
    }

    /// Dispatches a player chat/console Lua command (`RegisterCommand`), enforcing `restricted = true`
    /// via `is_authorized_admin` OR native `AceEngine` (`command.<name>`).
    pub fn dispatch_player_command(
        &mut self,
        player_id: PlayerId,
        command: &str,
        args: &[String],
        raw: &str,
    ) -> Result<bool, String> {
        let now = Instant::now();
        self.sync_script_snapshot();
        let is_admin = if player_id == PlayerId::SERVER {
            true
        } else {
            self.clients.get(&player_id).is_some_and(|c| {
                is_authorized_admin(
                    &c.identity_id,
                    c.addr.ip(),
                    &self.config.admin_identities,
                    self.config.allow_loopback_admin,
                )
            })
        };
        let res = self
            .resource_mgr
            .dispatch_command_checked(player_id, is_admin, command, args, raw)
            .map_err(|e| e.to_string());
        self.flush_script_outputs(now);
        res
    }

    /// Runs a console line that is not a built-in command as a resource command
    /// (`RegisterCommand`), the way the FiveM server console does. `true` when a resource took it.
    pub fn dispatch_console_script_command(&mut self, line: &str) -> bool {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            return false;
        };
        let args: Vec<String> = parts.map(str::to_owned).collect();
        self.dispatch_player_command(PlayerId::SERVER, name, &args, line)
            .unwrap_or(false)
    }

    fn persist_ace(&self) {
        if let Some(db) = &self.db {
            let ace_arc = self.resource_mgr.ace();
            let ace = ace_arc.lock().unwrap_or_else(|e| e.into_inner());
            db.enqueue_replace_ace(ace.persistent_principals(), ace.persistent_rules());
        }
    }

    /// Builds MTU-safe chunked [`ResourceManifestPacket`]s for every running resource (or a single
    /// resource when `filter_name` is `Some`), authenticating every client-downloadable file's
    /// BLAKE3 hash inside the encrypted `LMP2` AEAD channel before HTTP serves any bytes.
    fn build_resource_manifest_packets(
        &self,
        filter_name: Option<&str>,
    ) -> Vec<ResourceManifestPacket> {
        const FILES_PER_CHUNK: usize = 8;
        let mut packets = Vec::new();
        for (res_name, bundle) in self.resource_mgr.catalog().running() {
            if let Some(target) = filter_name
                && res_name != target
            {
                continue;
            }
            let mut files = Vec::new();
            let mut root_hasher = blake3::Hasher::new();
            root_hasher.update(res_name.as_bytes());
            for f in bundle.client_files() {
                let Some(blake3) = decode_ed25519_pubkey_hex(&f.blake3_hex) else {
                    continue;
                };
                root_hasher.update(f.rel_path.as_bytes());
                root_hasher.update(&blake3);
                root_hasher.update(&f.size_bytes.to_le_bytes());
                files.push(ResourceManifestFile {
                    path: f.rel_path.clone(),
                    blake3,
                    size: f.size_bytes,
                });
            }
            let blake3_root = *root_hasher.finalize().as_bytes();
            if files.is_empty() {
                packets.push(ResourceManifestPacket {
                    revision: self.manifest_revision,
                    total_chunks: 1,
                    chunk_index: 0,
                    resource: res_name.clone(),
                    blake3_root,
                    files: Vec::new(),
                });
                continue;
            }
            let total_chunks = files.len().div_ceil(FILES_PER_CHUNK) as u16;
            for (idx, chunk) in files.chunks(FILES_PER_CHUNK).enumerate() {
                packets.push(ResourceManifestPacket {
                    revision: self.manifest_revision,
                    total_chunks,
                    chunk_index: idx as u16,
                    resource: res_name.clone(),
                    blake3_root,
                    files: chunk.to_vec(),
                });
            }
        }
        packets
    }

    /// Starts a resource (with topological dependencies) and flushes script side-effects.
    pub fn start_resource(&mut self, name: &str) -> Result<Vec<String>, String> {
        let now = Instant::now();
        self.sync_script_snapshot();
        let started = self.resource_mgr.start(name).map_err(|e| e.to_string())?;
        self.flush_script_outputs(now);
        if !started.is_empty() {
            self.log_buffer.push(
                "INFO",
                "resources",
                format!("started resources: {}", started.join(", ")),
            );
            self.manifest_revision = self.manifest_revision.wrapping_add(1).max(1);
            for res in &started {
                for pkt in self.build_resource_manifest_packets(Some(res)) {
                    self.broadcast_reliable(ReliableMsg::ResourceManifest(pkt), None, now);
                }
                let payload = self.build_resource_started_payload(res);
                self.broadcast_reliable(
                    ReliableMsg::NetEvent {
                        target: EventTarget::Broadcast,
                        sender_id: PlayerId::SERVER,
                        name: EVENT_RESOURCE_HOT_RELOAD.to_owned(),
                        payload,
                    },
                    None,
                    now,
                );
            }
        }
        Ok(started)
    }

    /// Ensures a resource is running (idempotent).
    pub fn ensure_resource(&mut self, name: &str) -> Result<Vec<String>, String> {
        let now = Instant::now();
        self.sync_script_snapshot();
        let started = self.resource_mgr.ensure(name).map_err(|e| e.to_string())?;
        self.flush_script_outputs(now);
        if !started.is_empty() {
            self.log_buffer.push(
                "INFO",
                "resources",
                format!("started resources: {}", started.join(", ")),
            );
            self.manifest_revision = self.manifest_revision.wrapping_add(1).max(1);
            for res in &started {
                for pkt in self.build_resource_manifest_packets(Some(res)) {
                    self.broadcast_reliable(ReliableMsg::ResourceManifest(pkt), None, now);
                }
                let payload = self.build_resource_started_payload(res);
                self.broadcast_reliable(
                    ReliableMsg::NetEvent {
                        target: EventTarget::Broadcast,
                        sender_id: PlayerId::SERVER,
                        name: EVENT_RESOURCE_HOT_RELOAD.to_owned(),
                        payload,
                    },
                    None,
                    now,
                );
            }
        }
        Ok(started)
    }

    /// Stops a running resource, disposes its owned handles, and broadcasts
    /// `cta:resource_stopped` so connected clients unload ONLY that resource without disconnecting.
    pub fn stop_resource(&mut self, name: &str) -> Result<bool, String> {
        let now = Instant::now();
        self.sync_script_snapshot();
        let stopped = self.resource_mgr.stop(name).map_err(|e| e.to_string())?;
        self.flush_script_outputs(now);
        if stopped {
            self.log_buffer
                .push("INFO", "resources", format!("stopped resource '{name}'"));
            self.manifest_revision = self.manifest_revision.wrapping_add(1).max(1);
            let payload = format!(
                r#"{{"resource":"{}","revision":{}}}"#,
                escape_json_str(name),
                self.manifest_revision
            )
            .into_bytes();
            self.broadcast_reliable(
                ReliableMsg::NetEvent {
                    target: EventTarget::Broadcast,
                    sender_id: PlayerId::SERVER,
                    name: EVENT_RESOURCE_STOPPED.to_owned(),
                    payload,
                },
                None,
                now,
            );
        }
        Ok(stopped)
    }

    /// Installs a resource pack uploaded through the web panel (`POST /v1/resources/upload`).
    ///
    /// Files are written into a staging folder next to `resources_dir` (never inside it, so a
    /// half-written pack is never discovered), then swapped in with renames. Replacing an
    /// existing resource needs `overwrite`; the previous copy is kept until the new one starts
    /// and restored if it fails. Bundled `americasm-*` resources can never be replaced, and the
    /// uploaded `resource.toml` must declare the same name as the upload. Signature, capability
    /// and sandbox checks still apply when the resource starts.
    fn install_uploaded_resource(&mut self, pack: UploadedPack) -> (u16, String) {
        fn err(status: u16, msg: &str) -> (u16, String) {
            (
                status,
                format!(r#"{{"ok":false,"error":"{}"}}"#, escape_json_str(msg)),
            )
        }
        let name = pack.name.clone();
        if name.to_ascii_lowercase().starts_with("americasm") {
            return err(
                400,
                "bundled americasm-* resources cannot be replaced by an upload",
            );
        }
        if let Some(f) = pack.files.iter().find(|f| f.rel_path == "resource.toml") {
            let Ok(text) = std::str::from_utf8(&f.data) else {
                return err(400, "resource.toml is not UTF-8");
            };
            match americasm_resources::parse_resource_toml(text) {
                Ok(m) if m.resource.name == name => {}
                Ok(m) => {
                    return err(
                        400,
                        &format!(
                            "resource.toml declares name '{}' but the upload is named '{name}'",
                            m.resource.name
                        ),
                    );
                }
                Err(e) => return err(400, &format!("invalid resource.toml: {e}")),
            }
        }
        let resources_dir = self.config.resources_dir.clone();
        if !resources_dir.is_dir() {
            return err(500, "resources folder does not exist");
        }
        let _ = self.resource_mgr.refresh();
        let existing_root = self
            .resource_mgr
            .catalog()
            .discovered()
            .get(&name)
            .map(|b| b.root_dir.clone());
        let default_target = resources_dir.join(&name);
        let default_exists = std::fs::symlink_metadata(&default_target).is_ok();
        let target = existing_root
            .clone()
            .unwrap_or_else(|| default_target.clone());
        let exists = existing_root.is_some() || default_exists;
        if exists && !pack.overwrite {
            return err(
                409,
                &format!("resource '{name}' already exists (tick Replace to update it)"),
            );
        }
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return err(
                409,
                &format!("'{}' is not a plain folder", target.display()),
            );
        }
        // The target must stay inside resources_dir.
        match (
            resources_dir.canonicalize(),
            target.parent().map(|p| p.canonicalize()),
        ) {
            (Ok(root), Some(Ok(parent))) if parent.starts_with(&root) => {}
            _ => return err(400, "resource folder is outside the resources directory"),
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir_name = resources_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "resources".to_owned());
        let staging_root = resources_dir.with_file_name(format!(".{dir_name}.upload-{nanos}"));
        let staged = staging_root.join("new");
        let backup = staging_root.join("old");
        let cleanup = |root: &std::path::Path| {
            let _ = std::fs::remove_dir_all(root);
        };
        let mut total_bytes = 0usize;
        for f in &pack.files {
            let dest = staged.join(&f.rel_path);
            let written = dest
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|_| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&dest)
                })
                .and_then(|mut file| file.write_all(&f.data));
            if let Err(e) = written {
                cleanup(&staging_root);
                return err(500, &format!("could not write '{}': {e}", f.rel_path));
            }
            total_bytes += f.data.len();
        }

        let was_running = self.resource_mgr.catalog().is_running(&name);
        if was_running && let Err(e) = self.stop_resource(&name) {
            cleanup(&staging_root);
            return err(500, &format!("could not stop the running copy: {e}"));
        }
        let restore_old = |this: &mut Self| {
            let _ = std::fs::remove_dir_all(&target);
            if std::fs::rename(&backup, &target).is_ok() {
                let _ = this.resource_mgr.refresh();
                if was_running {
                    let _ = this.start_resource(&name);
                }
            }
        };
        if exists && let Err(e) = std::fs::rename(&target, &backup) {
            if was_running {
                let _ = self.start_resource(&name);
            }
            cleanup(&staging_root);
            return err(500, &format!("could not move the old copy aside: {e}"));
        }
        if let Err(e) = std::fs::rename(&staged, &target) {
            if exists {
                restore_old(self);
            }
            cleanup(&staging_root);
            return err(500, &format!("could not install the resource: {e}"));
        }
        let (_, refresh_errs) = self.resource_mgr.refresh();
        let load_err = refresh_errs
            .iter()
            .find(|(dir, _)| {
                target
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy() == *dir)
            })
            .map(|(_, e)| e.to_string());
        let start_result = if let Some(e) = load_err {
            Err(e)
        } else if !self.resource_mgr.catalog().discovered().contains_key(&name) {
            Err(format!(
                "the uploaded folder did not load as resource '{name}'"
            ))
        } else if pack.start || was_running {
            self.start_resource(&name).map(|_| true)
        } else {
            Ok(false)
        };
        match start_result {
            Ok(started) => {
                cleanup(&staging_root);
                self.audit_log.record(
                    "admin_http",
                    "upload_resource",
                    &name,
                    format!(
                        "files={} bytes={total_bytes} replaced={exists} started={started}",
                        pack.files.len()
                    ),
                );
                self.log_buffer.push(
                    "INFO",
                    "resources",
                    format!(
                        "uploaded resource '{name}' ({} files, {total_bytes} bytes{})",
                        pack.files.len(),
                        if started { ", started" } else { "" }
                    ),
                );
                (
                    200,
                    format!(
                        r#"{{"ok":true,"resource":"{}","files":{},"bytes":{},"replaced":{},"started":{}}}"#,
                        escape_json_str(&name),
                        pack.files.len(),
                        total_bytes,
                        exists,
                        started
                    ),
                )
            }
            Err(e) => {
                // Never leave a broken pack in place of a working one.
                let _ = self.stop_resource(&name);
                if exists {
                    restore_old(self);
                } else {
                    let _ = std::fs::remove_dir_all(&target);
                    let _ = self.resource_mgr.refresh();
                }
                cleanup(&staging_root);
                self.audit_log
                    .record("admin_http", "upload_resource_rejected", &name, e.clone());
                err(
                    422,
                    &format!(
                        "upload rejected, nothing was changed{}: {e}",
                        if exists {
                            " (the previous copy was restored)"
                        } else {
                            ""
                        }
                    ),
                )
            }
        }
    }

    /// Restarts (hot-reloads) a resource, broadcasting its LMP2-authenticated `ResourceManifest`
    /// and BLAKE3 delta JSON to connected clients without disconnecting them.
    pub fn restart_resource(
        &mut self,
        name: &str,
    ) -> Result<americasm_resources::ManifestDiff, String> {
        let now = Instant::now();
        self.sync_script_snapshot();
        let diff = self.resource_mgr.restart(name).map_err(|e| e.to_string())?;
        self.flush_script_outputs(now);
        self.log_buffer.push(
            "INFO",
            "resources",
            format!(
                "restarted resource '{name}' (added={}, modified={}, removed={})",
                diff.added.len(),
                diff.modified.len(),
                diff.removed.len()
            ),
        );
        self.manifest_revision = self.manifest_revision.wrapping_add(1).max(1);
        for pkt in self.build_resource_manifest_packets(Some(name)) {
            self.broadcast_reliable(ReliableMsg::ResourceManifest(pkt), None, now);
        }
        let base_json = diff.to_client_json();
        let payload = if let Some(rest) = base_json.strip_prefix('{') {
            format!(r#"{{"revision":{},{rest}"#, self.manifest_revision).into_bytes()
        } else {
            base_json.into_bytes()
        };
        self.broadcast_reliable(
            ReliableMsg::NetEvent {
                target: EventTarget::Broadcast,
                sender_id: PlayerId::SERVER,
                name: EVENT_RESOURCE_HOT_RELOAD.to_owned(),
                payload,
            },
            None,
            now,
        );
        if name.eq_ignore_ascii_case("americasm-loadingscreen") {
            self.reload_loading_screen_from_config(now);
        }
        Ok(diff)
    }

    fn build_resource_started_payload(&self, res_name: &str) -> Vec<u8> {
        let mut changed = Vec::new();
        if let Some(bundle) = self.resource_mgr.catalog().running().get(res_name) {
            for f in bundle.client_files() {
                changed.push(format!(
                    r#"{{"path":"{}","blake3":"{}","size":{},"kind":"{}"}}"#,
                    escape_json_str(&f.rel_path),
                    f.blake3_hex,
                    f.size_bytes,
                    f.kind.as_str(),
                ));
            }
        }
        format!(
            r#"{{"revision":{},"resource":"{}","changed":[{}],"removed":[]}}"#,
            self.manifest_revision,
            escape_json_str(res_name),
            changed.join(","),
        )
        .into_bytes()
    }

    fn sync_player_economy_bag(&mut self, player_id: PlayerId, cta_id: &str, now: Instant) {
        if let Some(acc) = self.economy.get(cta_id) {
            let delta = self.state_bags.apply_authoritative(
                BagTarget::Player(player_id),
                ECONOMY_BAG_KEY,
                BagValue::Str(acc.to_state_bag_json()),
                true,
            );
            self.send_owner_private_bag(player_id, delta, now);
        }
    }

    /// Delivers an owner-private player State Bag delta (see [`owner_private_bag_owner`]) to
    /// that player alone.
    fn send_owner_private_bag(&mut self, owner: PlayerId, delta: StateBagDelta, now: Instant) {
        let msg = ReliableMsg::StateBagDelta(delta);
        let lane = ReliableLane::for_message(&msg);
        let _ = self.queue_client_reliable(owner, lane, msg, now);
    }

    fn handle_admin_api_request(&mut self, req: AdminApiRequest) -> (u16, String) {
        match req {
            AdminApiRequest::Status => {
                let s = self.stats();
                let running = self.resource_mgr.catalog().running().len();
                (
                    200,
                    format!(
                        r#"{{"name":"{}","profile":"{}","players":{},"bots":{},"max_players":{},"tick_rate_hz":{},"server_tick":{},"uptime_secs":{},"active_bans":{},"running_resources":{},"whitelist_only":{},"whitelist_count":{},"capacity":{}}}"#,
                        escape_json_str(&s.name),
                        s.server_profile,
                        s.real_players,
                        s.bots,
                        s.max_players,
                        s.tick_rate_hz,
                        s.server_tick,
                        s.uptime_secs,
                        s.active_bans,
                        running,
                        self.config.whitelist_only,
                        self.whitelist.len(),
                        capacity_json(&self.capacity_gauges()),
                    ),
                )
            }
            AdminApiRequest::Players => {
                let list = self.players_snapshot();
                let mut out = String::from("[");
                for (i, p) in list.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let id_str = p.identity_id.as_deref().unwrap_or("");
                    let rp_locked = !id_str.is_empty()
                        && self.character_store.get(id_str).is_some_and(|r| r.locked);
                    out.push_str(&format!(
                        r#"{{"id":{},"nickname":"{}","identity_id":"{}","rtt_ms":{},"pos":[{:.2},{:.2},{:.2}],"ped_model":"0x{:016x}","rp_locked":{}}}"#,
                        p.player_id.raw(),
                        escape_json_str(&p.nickname),
                        escape_json_str(id_str),
                        p.rtt_ms,
                        p.pos[0],
                        p.pos[1],
                        p.pos[2],
                        p.ped_model,
                        rp_locked,
                    ));
                }
                out.push(']');
                (200, out)
            }
            AdminApiRequest::Resources => {
                let running_names: Vec<String> = self
                    .resource_mgr
                    .catalog()
                    .running()
                    .keys()
                    .cloned()
                    .collect();
                let running: Vec<String> = running_names
                    .iter()
                    .map(|k| format!(r#""{}""#, escape_json_str(k)))
                    .collect();
                let discovered: Vec<String> = self
                    .resource_mgr
                    .catalog()
                    .discovered()
                    .keys()
                    .map(|k| format!(r#""{}""#, escape_json_str(k)))
                    .collect();
                let metrics: Vec<String> = running_names
                    .iter()
                    .filter_map(|k| {
                        let m = self.resource_mgr.metrics(k)?;
                        Some(format!(
                            r#"{{"name":"{}","last_tick_us":{},"tick_p99_us":{},"memory_bytes":{},"warnings":{}}}"#,
                            escape_json_str(k),
                            m.last_tick_us,
                            m.tick_p99_us,
                            m.memory_bytes,
                            m.warnings,
                        ))
                    })
                    .collect();
                (
                    200,
                    format!(
                        r#"{{"running":[{}],"discovered":[{}],"metrics":[{}]}}"#,
                        running.join(","),
                        discovered.join(","),
                        metrics.join(","),
                    ),
                )
            }
            AdminApiRequest::Metrics => (200, self.prometheus_metrics_text()),
            AdminApiRequest::Resmon => (200, self.resmon_json()),
            AdminApiRequest::Convars => (200, self.convars_json()),
            AdminApiRequest::AntiCheat => (200, self.anticheat_status_json()),
            AdminApiRequest::OneSync => (200, self.onesync_stats_json()),
            AdminApiRequest::Backup => match self.trigger_backup() {
                Ok(path) => {
                    self.audit_log
                        .record("admin_api", "backup", "sqlite", &path);
                    (
                        200,
                        format!(r#"{{"ok":true,"path":"{}"}}"#, escape_json_str(&path)),
                    )
                }
                Err(err) => (
                    500,
                    format!(r#"{{"ok":false,"error":"{}"}}"#, escape_json_str(&err)),
                ),
            },
            AdminApiRequest::Logs {
                since,
                before,
                limit,
                level,
                target,
            } => (
                200,
                self.log_buffer
                    .to_json_page(since, before, limit, &level, &target),
            ),
            AdminApiRequest::StageStarter(mode) => {
                crate::config::stage_starter(self.config.config_path.as_deref(), mode)
            }
            AdminApiRequest::GetSetup => (
                200,
                format!(
                    r#"{{"name":"{}","preset":"{}","max_players":{},"visibility":"{}","bind":"{}","onesync_population_mode":"{}","web_panel_bind":"{}"}}"#,
                    escape_json_str(&self.config.name),
                    self.config.preset,
                    self.config.max_players,
                    self.config.visibility,
                    escape_json_str(&self.config.bind),
                    self.config.onesync_population_mode,
                    escape_json_str(self.config.web_panel_bind.as_deref().unwrap_or("")),
                ),
            ),
            AdminApiRequest::SaveSetup { patch }
                if patch
                    .name
                    .as_deref()
                    .is_some_and(|v| !is_setup_toml_string_safe(v))
                    || patch
                        .bind
                        .as_deref()
                        .is_some_and(|v| !is_setup_toml_string_safe(v)) =>
            {
                (
                    400,
                    r#"{"ok":false,"error":"name and bind must not contain quotes, backslashes or control characters"}"#
                        .to_owned(),
                )
            }
            AdminApiRequest::SaveSetup { patch } => {
                // Audit setup-01: write back only the keys the wizard changed. Every other line of
                // server.toml (security keys, comments) is kept, and CLI/env overrides held in
                // self.config are never persisted.
                let mut toml_updates: Vec<(&str, &[&str], String)> = Vec::new();
                if let Some(name) = patch.name {
                    toml_updates.push(("server", &["name"][..], format!("\"{name}\"")));
                    self.config.name = name;
                }
                if let Some(preset_str) = patch.preset
                    && let Ok(p) = preset_str.parse::<WorldPreset>()
                {
                    toml_updates.push(("world", &["preset", "world_preset"][..], format!("\"{p}\"")));
                    self.config.preset = p;
                }
                if let Some(mp) = patch.max_players {
                    self.config.max_players = mp.clamp(1, americasm_proto::MAX_ALLOWED_PLAYERS);
                    toml_updates.push((
                        "server",
                        &["max_players"][..],
                        self.config.max_players.to_string(),
                    ));
                }
                if let Some(vis_str) = patch.visibility
                    && let Ok(v) = vis_str.parse::<ServerVisibility>()
                {
                    self.config.visibility = v;
                    // Visibility decides listing; the whitelist decides who may join. A change of
                    // listing never opens a whitelisted server: only "public-whitelisted" turns
                    // the whitelist on, everything else keeps it as it was. The current value is
                    // still written so a restart reads back the same access rule.
                    if v == ServerVisibility::PublicWhitelisted {
                        self.config.whitelist_only = true;
                    }
                    toml_updates.push(("visibility", &["visibility"][..], format!("\"{v}\"")));
                    toml_updates.push((
                        "visibility",
                        &["whitelist_enabled", "whitelist_only", "whitelisted"][..],
                        self.config.whitelist_only.to_string(),
                    ));
                }
                if let Some(bind) = patch.bind {
                    toml_updates.push(("server", &["bind"][..], format!("\"{bind}\"")));
                    self.config.bind = bind;
                }
                if let Some(mode_str) = patch.onesync_population_mode
                    && let Ok(mode) = mode_str.parse::<OneSyncPopulationMode>()
                {
                    toml_updates.push((
                        "world",
                        &["onesync_population_mode"][..],
                        format!("\"{mode}\""),
                    ));
                    self.config.onesync_population_mode = mode;
                }
                let mut saved_file = false;
                if let Some(cfg_path) = &self.config.config_path {
                    // A server.cfg is never rewritten as TOML.
                    let is_cfg = cfg_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("cfg"));
                    let existing = match std::fs::read_to_string(cfg_path) {
                        Ok(text) => Some(text),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(String::new()),
                        Err(_) => None,
                    };
                    if !is_cfg && let Some(existing) = existing {
                        let toml_text = patch_server_toml_keys(&existing, &toml_updates);
                        saved_file = write_config_atomically(cfg_path, &toml_text).is_ok();
                    }
                }
                self.audit_log.record(
                    "admin_http",
                    "setup",
                    "server.toml",
                    format!("saved_file={saved_file}"),
                );
                self.sync_loading_screen_state_bags(Instant::now());
                self.log_buffer.push(
                    "INFO",
                    "setup",
                    format!(
                        "updated server setup (name={}, preset={}, max_players={}, onesync={}, saved_file={saved_file})",
                        self.config.name,
                        self.config.preset,
                        self.config.max_players,
                        self.config.onesync_population_mode
                    ),
                );
                (
                    200,
                    format!(
                        r#"{{"ok":true,"saved_file":{saved_file},"name":"{}","preset":"{}","max_players":{},"visibility":"{}","onesync_population_mode":"{}"}}"#,
                        escape_json_str(&self.config.name),
                        self.config.preset,
                        self.config.max_players,
                        self.config.visibility,
                        self.config.onesync_population_mode,
                    ),
                )
            }
            AdminApiRequest::GetLoadingScreen => (
                200,
                self.config.loading_screen.to_full_json(&self.config.name),
            ),
            AdminApiRequest::SetLoadingScreen { patch } => {
                if let Some(enabled) = patch.enabled {
                    self.config.loading_screen.enabled = enabled;
                }
                if let Some(title) = patch.title {
                    self.config.loading_screen.title = title;
                }
                if let Some(subtitle) = patch.subtitle {
                    self.config.loading_screen.subtitle = subtitle;
                }
                if let Some(accent_hex) = patch.accent_hex {
                    self.config.loading_screen.accent_hex = accent_hex;
                }
                if let Some(bg_hex) = patch.bg_hex {
                    self.config.loading_screen.bg_hex = bg_hex;
                }
                if let Some(discord_url) = patch.discord_url {
                    self.config.loading_screen.discord_url = discord_url;
                }
                if let Some(website_url) = patch.website_url {
                    self.config.loading_screen.website_url = website_url;
                }
                if let Some(tips) = patch.tips {
                    self.config.loading_screen.tips = tips;
                }
                if let Some(rules) = patch.rules {
                    self.config.loading_screen.rules = rules;
                }
                self.config.loading_screen = self.config.loading_screen.sanitized();
                self.sync_loading_screen_state_bags(Instant::now());

                let mut saved_file = false;
                if let Some(cfg_path) = &self.config.config_path {
                    let is_cfg = cfg_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("cfg"));
                    let existing = match std::fs::read_to_string(cfg_path) {
                        Ok(text) => Some(text),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(String::new()),
                        Err(_) => None,
                    };
                    if !is_cfg && let Some(existing) = existing {
                        let toml_updates = self.config.loading_screen.to_toml_updates();
                        let toml_text = patch_server_toml_keys(&existing, &toml_updates);
                        saved_file = write_config_atomically(cfg_path, &toml_text).is_ok();
                    }
                }
                self.audit_log.record(
                    "admin_http",
                    "loading_screen",
                    "server.toml",
                    format!(
                        "enabled={} saved_file={saved_file}",
                        self.config.loading_screen.enabled
                    ),
                );
                self.log_buffer.push(
                    "INFO",
                    "loading_screen",
                    format!(
                        "updated loading screen branding (enabled={}, accent={}, bg={}, saved_file={saved_file})",
                        self.config.loading_screen.enabled,
                        self.config.loading_screen.accent_hex,
                        self.config.loading_screen.bg_hex
                    ),
                );
                let full_json = self.config.loading_screen.to_full_json(&self.config.name);
                (
                    200,
                    format!(
                        r#"{{"ok":true,"saved_file":{saved_file},"loading_screen":{full_json}}}"#
                    ),
                )
            }
            AdminApiRequest::Maintenance { supervisor, body } => {
                self.maintenance_request(supervisor, body)
            }
            AdminApiRequest::Audit { limit } => (200, self.audit_log.tail_json(limit)),
            AdminApiRequest::PlayerHistory { search, event, limit } => {
                (200, self.history.query(&search, &event, limit))
            }
            AdminApiRequest::Bans => {
                self.bans.prune_expired(BanList::now_unix_secs());
                (200, self.bans.to_json_string())
            }
            AdminApiRequest::GetSwitches => (200, self.sp_switches_json(false)),
            AdminApiRequest::SetSwitches { patch } => {
                let changed = self.apply_sp_switches_patch(&patch);
                self.audit_log.record(
                    "admin_http",
                    "switches",
                    "server_policy",
                    if changed.is_empty() {
                        "no-op".to_owned()
                    } else {
                        changed.join(",")
                    },
                );
                (200, self.sp_switches_json(true))
            }
            AdminApiRequest::GetWorldPolicy => (200, self.world_policy_json(false)),
            AdminApiRequest::SetWorldPolicy { patch } => {
                let summary = self.apply_world_policy_patch(&patch);
                self.audit_log
                    .record("admin_http", "world_policy", "world", summary);
                (200, self.world_policy_json(true))
            }
            AdminApiRequest::GetWhitelist => (200, self.whitelist_json(false)),
            AdminApiRequest::SetWhitelist { patch } => {
                let summary = self.apply_whitelist_patch(&patch);
                self.audit_log
                    .record("admin_http", "whitelist", "access", summary);
                (200, self.whitelist_json(true))
            }
            AdminApiRequest::Warn {
                player_id,
                actor,
                reason,
            } => self.warn_player(player_id, &actor, &reason),
            AdminApiRequest::Kick { player_id, reason, actor } => {
                if self.kick_by(player_id, &reason, &actor) {
                    self.audit_log
                        .record("admin_http", "kick", format!("#{player_id}"), &reason);
                    (
                        200,
                        format!(r#"{{"ok":true,"kicked":{}}}"#, player_id.raw()),
                    )
                } else {
                    (404, r#"{"ok":false,"error":"player not found"}"#.to_owned())
                }
            }
            AdminApiRequest::Ban {
                actor,
                player_id,
                reason,
                minutes,
            } => {
                let duration = minutes.map(|m| Duration::from_secs(u64::from(m) * 60));
                if self.ban_by(player_id, &reason, duration, &actor) {
                    self.audit_log
                        .record("admin_http", "ban", format!("#{player_id}"), &reason);
                    (
                        200,
                        format!(r#"{{"ok":true,"banned":{}}}"#, player_id.raw()),
                    )
                } else {
                    (404, r#"{"ok":false,"error":"player not found"}"#.to_owned())
                }
            }
            AdminApiRequest::Unban { target, actor } => {
                if self.unban_by(&target, &actor) {
                    self.audit_log
                        .record("admin_http", "unban", &target, "removed=true");
                    (
                        200,
                        format!(
                            r#"{{"ok":true,"target":"{}","removed":true}}"#,
                            escape_json_str(&target)
                        ),
                    )
                } else {
                    (404, r#"{"ok":false,"error":"ban not found"}"#.to_owned())
                }
            }
            AdminApiRequest::Console { command } => match ServerCommand::parse(&command) {
                Ok(None) => (
                    400,
                    r#"{"ok":false,"error":"empty console command"}"#.to_owned(),
                ),
                Ok(Some(ServerCommand::Quit)) => {
                    self.audit_log.record(
                        "admin_http",
                        "console_blocked",
                        &command,
                        "quit forbidden",
                    );
                    (
                        403,
                        r#"{"ok":false,"error":"quit/stop-server is disabled via HTTP console"}"#
                            .to_owned(),
                    )
                }
                Ok(Some(parsed)) => {
                    let (output, _) = self.execute_command(parsed);
                    let lines: Vec<String> = output
                        .lines()
                        .map(|l| format!(r#""{}""#, escape_json_str(l)))
                        .collect();
                    self.audit_log.record(
                        "admin_http",
                        "console",
                        &command,
                        format!("lines={}", lines.len()),
                    );
                    (
                        200,
                        format!(
                            r#"{{"ok":true,"command":"{}","output":"{}","lines":[{}]}}"#,
                            escape_json_str(&command),
                            escape_json_str(&output),
                            lines.join(",")
                        ),
                    )
                }
                Err(_) if self.dispatch_console_script_command(&command) => {
                    self.audit_log.record(
                        "admin_http",
                        "console",
                        &command,
                        "resource command",
                    );
                    (
                        200,
                        format!(
                            r#"{{"ok":true,"command":"{}","output":"","lines":[]}}"#,
                            escape_json_str(&command)
                        ),
                    )
                }
                Err(err) => (
                    400,
                    format!(r#"{{"ok":false,"error":"{}"}}"#, escape_json_str(&err)),
                ),
            },
            AdminApiRequest::Announce { message } => {
                self.broadcast_server_chat(&message);
                self.audit_log
                    .record("admin_http", "announce", "all", &message);
                (
                    200,
                    format!(r#"{{"ok":true,"message":"{}"}}"#, escape_json_str(&message)),
                )
            }
            AdminApiRequest::UploadResource { pack } => self.install_uploaded_resource(pack),
            AdminApiRequest::StartResource { resource } => match self.start_resource(&resource) {
                Ok(started) => {
                    self.audit_log.record(
                        "admin_http",
                        "start_resource",
                        &resource,
                        format!("started={}", started.len()),
                    );
                    let started_json: Vec<String> = started
                        .iter()
                        .map(|s| format!(r#""{}""#, escape_json_str(s)))
                        .collect();
                    (
                        200,
                        format!(
                            r#"{{"ok":true,"resource":"{}","started":[{}]}}"#,
                            escape_json_str(&resource),
                            started_json.join(",")
                        ),
                    )
                }
                Err(err) => (
                    400,
                    format!(r#"{{"ok":false,"error":"{}"}}"#, escape_json_str(&err)),
                ),
            },
            AdminApiRequest::StopResource { resource } => match self.stop_resource(&resource) {
                Ok(stopped) => {
                    self.audit_log.record(
                        "admin_http",
                        "stop_resource",
                        &resource,
                        format!("stopped={stopped}"),
                    );
                    (
                        200,
                        format!(
                            r#"{{"ok":true,"resource":"{}","stopped":{}}}"#,
                            escape_json_str(&resource),
                            stopped
                        ),
                    )
                }
                Err(err) => (
                    400,
                    format!(r#"{{"ok":false,"error":"{}"}}"#, escape_json_str(&err)),
                ),
            },
            AdminApiRequest::RestartResource { resource } => match self.restart_resource(&resource)
            {
                Ok(diff) => {
                    self.audit_log.record(
                        "admin_http",
                        "restart_resource",
                        &resource,
                        format!("modified={}", diff.modified.len()),
                    );
                    (
                        200,
                        format!(
                            r#"{{"ok":true,"resource":"{}","modified":{}}}"#,
                            escape_json_str(&resource),
                            diff.modified.len()
                        ),
                    )
                }
                Err(err) => (
                    400,
                    format!(r#"{{"ok":false,"error":"{}"}}"#, escape_json_str(&err)),
                ),
            },
        }
    }

    fn sync_script_snapshot(&self) {
        let players: BTreeMap<PlayerId, [f32; 3]> = self
            .clients
            .values()
            .map(|c| (c.player_id, c.latest_state.pos))
            .collect();
        let routing_buckets: BTreeMap<PlayerId, u32> = self
            .clients
            .values()
            .map(|c| (c.player_id, c.routing_bucket))
            .collect();
        let identities: BTreeMap<PlayerId, String> = self
            .clients
            .values()
            .map(|c| (c.player_id, c.identity_id.as_str().to_owned()))
            .collect();
        let federated_identities: BTreeMap<PlayerId, Vec<String>> = self
            .clients
            .values()
            .filter(|c| !c.federated_identities.is_empty())
            .map(|c| (c.player_id, c.federated_identities.clone()))
            .collect();
        // Server Lua reads health from here (`GetPlayerHealth(id)`); without it the value was
        // only ever what a script itself last set, so a heal or a check saw no health at all.
        let healths: HashMap<PlayerId, f32> = self
            .clients
            .values()
            .map(|c| (c.player_id, self.lag_comp.health(c.player_id)))
            .collect();
        self.resource_mgr.sync_player_healths(healths);
        let shop_zones = self.character_store.shop_zones().to_vec();
        self.resource_mgr.sync_player_identities(identities);
        self.resource_mgr
            .sync_player_federated_identities(federated_identities);
        self.resource_mgr
            .sync_snapshot(players, routing_buckets, &self.state_bags, shop_zones);
        self.resource_mgr
            .sync_entity_owners(self.entity_authority.lease_owners());
        self.resource_mgr.sync_next_entity_id(self.next_vehicle_id);
    }

    /// Applies the State Bag writes scripts made since the last drain (the one place they reach
    /// `state_bags`) and queues the replicated ones; radio channel changes retune voice routing.
    fn apply_script_state_bags(&mut self, bags: Vec<(BagTarget, String, BagValue, bool)>) {
        for (target, key, val, replicated) in bags {
            let radio = key == VOICE_RADIO_FREQ_BAG_KEY;
            if let Some(delta) = self
                .state_bags
                .apply_authoritative_if_changed(target, key, val, replicated)
                && delta.replicated
            {
                self.pending_state_bag_deltas
                    .insert((delta.target, delta.key.clone()), delta);
            }
            if radio {
                self.sync_voice_radio_freq(target);
            }
        }
    }

    fn flush_script_outputs(&mut self, now: Instant) {
        let flush = self.resource_mgr.drain_flush();
        for (res, msg) in flush.logs {
            tracing::info!(resource = %res, "[Lua] {msg}");
            if !self.log_buffer_fed_by_tracing {
                self.log_buffer.push("INFO", &format!("lua:{res}"), &msg);
            }
        }
        for op in flush.routing_bucket_ops {
            match op {
                RoutingBucketOp::Player(pid, bucket) => {
                    let _ = self.set_player_routing_bucket(pid, bucket);
                }
                RoutingBucketOp::Entity(nid, bucket) => {
                    let _ = self.set_entity_routing_bucket(nid, bucket);
                }
            }
        }
        // Bridge snapshots precede queued world edits. Publish them first so
        // inventory mutations read and mirror the latest balances.
        let accounts = self.economy_bridge.drain_dirty();
        let save_accounts = !accounts.is_empty() && self.db.is_none();
        for (pid, acc) in accounts {
            let cta = acc.cta_id.clone();
            self.economy.upsert_account_in_memory(acc);
            self.sync_player_economy_bag(pid, &cta, now);
        }
        if save_accounts && let Err(err) = self.economy.save() {
            tracing::error!(%err, "saving script economy changes failed");
        }
        if !flush.world_ops.is_empty() {
            self.process_server_world_ops(flush.world_ops, now);
        }
        if !flush.deferral_actions.is_empty() {
            self.process_deferral_actions(flush.deferral_actions, now);
        }
        self.apply_script_state_bags(flush.dirty_state_bags);
        for (convar_key, convar_val) in flush.replicated_convars {
            for bag_key in [
                format!(
                    "{}{convar_key}",
                    americasm_scripting::CONVAR_STATE_BAG_PREFIX
                ),
                format!("convar:{convar_key}"),
            ] {
                if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                    BagTarget::Global,
                    bag_key,
                    BagValue::Str(convar_val.clone()),
                    true,
                ) {
                    self.pending_state_bag_deltas
                        .insert((delta.target, delta.key.clone()), delta);
                }
            }
        }
        self.flush_pending_state_bags(now);
        for ev in flush.outbound_events {
            if let OutboundEvent::Client {
                name, target, args, ..
            } = ev
            {
                let Ok(payload) = encode_script_args(&args) else {
                    continue;
                };
                match target {
                    EventTarget::Broadcast => {
                        self.broadcast_reliable(
                            ReliableMsg::NetEvent {
                                target: EventTarget::Broadcast,
                                sender_id: PlayerId::SERVER,
                                name,
                                payload,
                            },
                            None,
                            now,
                        );
                    }
                    EventTarget::Player(dest_id) => {
                        let msg = ReliableMsg::NetEvent {
                            target: EventTarget::Player(dest_id),
                            sender_id: PlayerId::SERVER,
                            name,
                            payload,
                        };
                        if !self.clients.contains_key(&dest_id)
                            || !self.reliable_msg_encodes(dest_id, &msg)
                        {
                            continue;
                        }
                        let pkt = self
                            .clients
                            .get_mut(&dest_id)
                            .map(|c| c.reliable.queue_reliable(msg, now));
                        if let Some(pkt) = pkt {
                            self.send_to_client_id(dest_id, &pkt);
                        }
                    }
                    EventTarget::Server => {}
                }
            }
        }
    }

    /// Server-authoritative teleport of a connected player: grants anticheat grace, resets the
    /// accepted position and sends `ForceTeleport`. `heading` `None` keeps the current one.
    /// Returns `false` when no such player is connected.
    fn force_teleport_player(
        &mut self,
        player_id: PlayerId,
        pos: [f32; 3],
        heading: Option<f32>,
        reason: &str,
        now: Instant,
    ) -> bool {
        let Some(client) = self.clients.get_mut(&player_id) else {
            return false;
        };
        client
            .guard
            .grant_teleport_grace(now + Duration::from_secs(5));
        client.guard.reset_accepted_pos(pos, now);
        client.latest_state.pos = pos;
        client.has_state = true;
        let heading = heading.unwrap_or(client.latest_state.heading);
        client.latest_state.heading = heading;
        let force_tp_pkt = client.reliable.queue_reliable_on_lane(
            ReliableLane::Events,
            ReliableMsg::ForceTeleport(ForceTeleport {
                pos,
                heading,
                reason: reason.to_owned(),
            }),
            now,
        );
        self.anticheat_v2
            .grant_teleport_grace(player_id, pos, now, DEFAULT_TELEPORT_GRACE);
        self.send_to_client_id(player_id, &force_tp_pkt);
        let now_ms = self.elapsed_ms_u32(now);
        self.lag_comp.record_sample(player_id, now_ms, pos);
        true
    }

    /// Applies a server script's `SetPlayerAppearance` to the player's saved character, then tells
    /// the player (who swaps model if it changed) and every client (who re-dress the ped).
    fn apply_script_appearance(
        &mut self,
        target_id: PlayerId,
        patch: &americasm_scripting::AppearancePatch,
        now: Instant,
    ) {
        let Some(identity_id) = self.clients.get(&target_id).map(|c| c.identity_id.clone()) else {
            return;
        };
        let res = self
            .character_store
            .apply_script_appearance(identity_id.as_str(), patch);
        let Some(app) = res.appearance.clone().filter(|_| res.accepted) else {
            tracing::info!(player = %target_id, reason = %res.reason, "script appearance change refused");
            return;
        };
        self.persist_character(identity_id.as_str());
        if let Some(client) = self.clients.get_mut(&target_id) {
            client.ped_model = app.ped_model;
            client.latest_state.ped_model = app.ped_model;
        }
        let reply_pkt = self.clients.get_mut(&target_id).map(|c| {
            c.reliable
                .queue_reliable(ReliableMsg::CharacterResult(res.clone()), now)
        });
        if let Some(pkt) = reply_pkt {
            self.send_to_client_id(target_id, &pkt);
        }
        let bag_delta = self.state_bags.apply_authoritative(
            BagTarget::Player(target_id),
            CHARACTER_BAG_KEY,
            BagValue::Str(app.to_state_bag_json()),
            true,
        );
        self.broadcast_reliable(ReliableMsg::StateBagDelta(bag_delta), None, now);
        tracing::info!(
            player = %target_id,
            model = format_args!("0x{:016x}", app.ped_model),
            "appearance set by script"
        );
    }

    fn process_server_world_ops(&mut self, ops: Vec<ServerWorldOp>, now: Instant) {
        for op in ops {
            match op {
                ServerWorldOp::SetPlayerAppearance { target_id, patch } => {
                    self.apply_script_appearance(target_id, &patch, now);
                }
                ServerWorldOp::TeleportPlayer {
                    target_id,
                    pos,
                    heading,
                } => {
                    let _ = self.force_teleport_player(target_id, pos, heading, "script", now);
                }
                ServerWorldOp::RevivePlayer { target_id, health } => {
                    self.script_revived_in_hook.insert(target_id);
                    let Some((pos, heading, ped_model, bucket)) =
                        self.clients.get(&target_id).map(|c| {
                            (
                                c.latest_state.pos,
                                c.latest_state.heading,
                                c.ped_model,
                                c.routing_bucket,
                            )
                        })
                    else {
                        continue;
                    };
                    let clamped_hp = health.clamp(1.0, 200.0);
                    self.lag_comp.reset_player_health(target_id, clamped_hp);
                    self.anticheat_v2.record_authorized_heal(
                        target_id,
                        clamped_hp.round().clamp(0.0, u16::MAX as f32) as u16,
                    );
                    if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                        BagTarget::Player(target_id),
                        "player:downed",
                        BagValue::Bool(false),
                        true,
                    ) {
                        self.pending_state_bag_deltas
                            .insert((delta.target, delta.key.clone()), delta);
                    }
                    if let Some(client) = self.clients.get_mut(&target_id) {
                        client
                            .guard
                            .grant_teleport_grace(now + Duration::from_secs(5));
                        client.guard.reset_accepted_pos(pos, now);
                        client.latest_state.vel = [0.0; 3];
                    }
                    let now_ms = self.elapsed_ms_u32(now);
                    self.lag_comp.record_sample(target_id, now_ms, pos);
                    let respawn = ServerRespawn {
                        player_id: target_id,
                        pos,
                        heading,
                        ped_model,
                        health: clamped_hp,
                    };
                    self.broadcast_reliable_in_bucket(
                        bucket,
                        ReliableMsg::ServerRespawn(respawn),
                        None,
                        now,
                    );
                }
                ServerWorldOp::DropPlayer { target_id, reason } => {
                    if self.kick(target_id, &reason) {
                        self.audit_log
                            .record("lua", "kick", format!("#{target_id}"), &reason);
                    }
                }
                ServerWorldOp::BanPlayer { target_id, reason } => {
                    if self.ban_player(target_id, &reason, None) {
                        self.audit_log
                            .record("lua", "ban", format!("#{target_id}"), &reason);
                    }
                }
                ServerWorldOp::SetPlayerHealth { target_id, health } => {
                    let Some((pos, bucket)) = self
                        .clients
                        .get(&target_id)
                        .map(|c| (c.latest_state.pos, c.routing_bucket))
                    else {
                        continue;
                    };
                    let clamped = self.lag_comp.set_player_health(target_id, health);
                    self.anticheat_v2.record_authorized_heal(
                        target_id,
                        clamped.round().clamp(0.0, u16::MAX as f32) as u16,
                    );
                    let ack = DamageAck {
                        shot_seq: 0,
                        shooter_id: PlayerId::SERVER,
                        victim_id: target_id,
                        weapon_hash: 0,
                        accepted: true,
                        damage: 0.0,
                        remaining_health: clamped,
                        lethal: clamped <= 0.0,
                        hit_pos: pos,
                    };
                    self.broadcast_reliable_in_bucket(
                        bucket,
                        ReliableMsg::DamageAck(ack),
                        None,
                        now,
                    );
                }
                ServerWorldOp::GivePlayerWeapon {
                    target_id,
                    weapon_hash,
                    ammo,
                } => {
                    let Some(identity_id) =
                        self.clients.get(&target_id).map(|c| c.identity_id.clone())
                    else {
                        continue;
                    };
                    if self.economy.grant_weapon(identity_id.as_str(), weapon_hash) {
                        self.persist_economy(identity_id.as_str());
                    }
                    self.sync_player_economy_bag(target_id, identity_id.as_str(), now);
                    if let Ok(payload) = encode_script_args(&[
                        ScriptValue::Int(i64::from(weapon_hash)),
                        ScriptValue::Int(i64::from(ammo)),
                    ]) {
                        let _ = self.queue_client_reliable(
                            target_id,
                            ReliableLane::Events,
                            ReliableMsg::NetEvent {
                                target: EventTarget::Player(target_id),
                                sender_id: PlayerId::SERVER,
                                name: "combat:give_weapon".to_owned(),
                                payload,
                            },
                            now,
                        );
                    }
                }
                ServerWorldOp::RemovePlayerWeapon {
                    target_id,
                    weapon_hash,
                } => {
                    let Some(identity_id) =
                        self.clients.get(&target_id).map(|c| c.identity_id.clone())
                    else {
                        continue;
                    };
                    if self
                        .economy
                        .revoke_weapon(identity_id.as_str(), weapon_hash)
                    {
                        self.persist_economy(identity_id.as_str());
                    }
                    self.sync_player_economy_bag(target_id, identity_id.as_str(), now);
                    if let Ok(payload) =
                        encode_script_args(&[ScriptValue::Int(i64::from(weapon_hash))])
                    {
                        let _ = self.queue_client_reliable(
                            target_id,
                            ReliableLane::Events,
                            ReliableMsg::NetEvent {
                                target: EventTarget::Player(target_id),
                                sender_id: PlayerId::SERVER,
                                name: "combat:remove_weapon".to_owned(),
                                payload,
                            },
                            now,
                        );
                    }
                }
                ServerWorldOp::SpawnServerVehicle {
                    net_id,
                    model_hash,
                    pos,
                    heading,
                    opts,
                    ..
                } => {
                    let flags = if opts.locked {
                        vehicle_flags::LOCKED
                    } else {
                        0
                    };
                    if let Some(actual_id) = self.entity_authority.spawn_server_vehicle(
                        net_id,
                        model_hash,
                        pos,
                        heading,
                        opts.routing_bucket,
                        flags,
                        &mut self.next_vehicle_id,
                    ) {
                        let target = BagTarget::Entity(actual_id);
                        let pairs: [(&str, BagValue); 6] = [
                            ("veh:plate", BagValue::Str(opts.plate)),
                            (
                                "veh:color_primary",
                                BagValue::Int(i64::from(opts.color_primary)),
                            ),
                            (
                                "veh:color_secondary",
                                BagValue::Int(i64::from(opts.color_secondary)),
                            ),
                            ("veh:body_hp", BagValue::Float(f64::from(opts.body_health))),
                            (
                                "veh:engine_hp",
                                BagValue::Float(f64::from(opts.engine_health)),
                            ),
                            ("veh:locked", BagValue::Bool(opts.locked)),
                        ];
                        for (k, v) in pairs {
                            if let Some(delta) = self
                                .state_bags
                                .apply_authoritative_if_changed(target, k, v, true)
                            {
                                self.pending_state_bag_deltas
                                    .insert((delta.target, delta.key.clone()), delta);
                            }
                        }
                        if !opts.owner_identity.is_empty()
                            && let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                                target,
                                "veh:owner_identity",
                                BagValue::Str(opts.owner_identity),
                                true,
                            )
                        {
                            self.pending_state_bag_deltas
                                .insert((delta.target, delta.key.clone()), delta);
                        }
                        if opts.persist {
                            self.ephemeral_vehicles.remove(&actual_id);
                            self.world_vehicles_dirty = true;
                        } else {
                            self.ephemeral_vehicles.insert(actual_id);
                        }
                        self.resource_mgr.sync_next_entity_id(self.next_vehicle_id);
                    }
                }
                ServerWorldOp::DeleteServerVehicle { net_id } => {
                    let removed = self.entity_authority.delete_vehicle(net_id);
                    let was_ephemeral = self.ephemeral_vehicles.remove(&net_id);
                    if removed {
                        self.pending_vehicle_removals.push(net_id);
                        let target = BagTarget::Entity(net_id);
                        for k in [
                            "veh:plate",
                            "veh:color_primary",
                            "veh:color_secondary",
                            "veh:body_hp",
                            "veh:engine_hp",
                            "veh:locked",
                            "veh:owner_identity",
                        ] {
                            if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                                target,
                                k,
                                BagValue::Null,
                                true,
                            ) {
                                self.pending_state_bag_deltas
                                    .insert((delta.target, delta.key.clone()), delta);
                            }
                        }
                        if !was_ephemeral {
                            self.world_vehicles_dirty = true;
                        }
                    }
                }
                ServerWorldOp::SetDoorState {
                    door_hash,
                    locked,
                    open_ratio,
                } => {
                    let canonical = self.world_state.set_door(DoorState {
                        door_hash,
                        locked,
                        open_ratio,
                    });
                    self.broadcast_reliable(ReliableMsg::DoorState(canonical), None, now);
                }
                ServerWorldOp::SpawnWorldProp {
                    resource,
                    net_id,
                    model_hash,
                    pos,
                    heading,
                    opts,
                } => {
                    if let Some(prop) = self.entity_authority.spawn_world_prop(
                        net_id,
                        model_hash,
                        pos,
                        heading,
                        opts.routing_bucket,
                        opts.frozen,
                        resource,
                        opts.meta_json,
                        opts.persist,
                        &mut self.next_vehicle_id,
                    ) {
                        let meta = prop.to_state_bag_json();
                        if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                            BagTarget::Entity(prop.net_id),
                            WORLD_PROP_META_BAG_KEY,
                            BagValue::Str(meta),
                            true,
                        ) {
                            self.pending_state_bag_deltas
                                .insert((delta.target, delta.key.clone()), delta);
                        }
                        if prop.persist {
                            self.world_props_dirty = true;
                        }
                        self.resource_mgr.sync_next_entity_id(self.next_vehicle_id);
                    }
                }
                ServerWorldOp::DeleteWorldProp { net_id } => {
                    if let Some(removed) = self.entity_authority.delete_world_prop(net_id) {
                        if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                            BagTarget::Entity(net_id),
                            WORLD_PROP_META_BAG_KEY,
                            BagValue::Null,
                            true,
                        ) {
                            self.pending_state_bag_deltas
                                .insert((delta.target, delta.key.clone()), delta);
                        }
                        if removed.persist {
                            self.world_props_dirty = true;
                        }
                    }
                }
                ServerWorldOp::SpawnServerPed {
                    resource,
                    net_id,
                    model_hash,
                    pos,
                    heading,
                    opts,
                } => {
                    if let Some(ped) = self.entity_authority.spawn_server_ped(
                        net_id,
                        model_hash,
                        pos,
                        heading,
                        opts.routing_bucket,
                        opts.frozen,
                        opts.invincible,
                        opts.scenario,
                        resource,
                        opts.meta_json,
                        &mut self.next_vehicle_id,
                    ) {
                        let meta = ped.to_state_bag_json();
                        if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                            BagTarget::Entity(ped.net_id),
                            SERVER_PED_META_BAG_KEY,
                            BagValue::Str(meta),
                            true,
                        ) {
                            self.pending_state_bag_deltas
                                .insert((delta.target, delta.key.clone()), delta);
                        }
                        self.resource_mgr.sync_next_entity_id(self.next_vehicle_id);
                    }
                }
                ServerWorldOp::DeleteServerPed { net_id } => {
                    if self.entity_authority.delete_server_ped(net_id).is_some()
                        && let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                            BagTarget::Entity(net_id),
                            SERVER_PED_META_BAG_KEY,
                            BagValue::Null,
                            true,
                        )
                    {
                        self.pending_state_bag_deltas
                            .insert((delta.target, delta.key.clone()), delta);
                    }
                }
                ServerWorldOp::SetEntityOrphanMode { net_id, mode } => {
                    let _ = self.entity_authority.set_entity_orphan_mode(net_id, mode);
                }
            }
        }
    }

    pub fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    /// Sets a replicated global State Bag value and broadcasts it to all connected clients.
    pub fn set_global_state_bag(
        &mut self,
        key: impl Into<String>,
        value: BagValue,
    ) -> StateBagDelta {
        let delta = self
            .state_bags
            .apply_authoritative(BagTarget::Global, key, value, true);
        self.broadcast_reliable(
            ReliableMsg::StateBagDelta(delta.clone()),
            None,
            Instant::now(),
        );
        delta
    }

    /// Replicates the active `[loading_screen]` branding into `GlobalState["americasm:loading_screen"]`
    /// (and bounded companion keys) and broadcasts deltas to connected clients.
    pub fn sync_loading_screen_state_bags(&mut self, now: Instant) {
        let entries = self
            .config
            .loading_screen
            .to_state_bag_entries(&self.config.name);
        for (key, maybe_val) in entries {
            let bag_val = match maybe_val {
                Some(s) => BagValue::Str(s),
                None => {
                    if self.state_bags.get(BagTarget::Global, &key).is_none() {
                        continue;
                    }
                    BagValue::Null
                }
            };
            let delta = self
                .state_bags
                .apply_authoritative(BagTarget::Global, key, bag_val, true);
            self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
        }
    }

    /// Reloads `[loading_screen]` from `self.config.config_path` (if present) and re-seeds
    /// `GlobalState["americasm:loading_screen"]` live.
    pub fn reload_loading_screen_from_config(&mut self, now: Instant) {
        if let Some(cfg_path) = &self.config.config_path
            && let Ok(text) = std::fs::read_to_string(cfg_path)
        {
            let parsed = ServerConfig::parse_toml(&text);
            self.config.loading_screen = parsed.loading_screen.sanitized();
        }
        self.sync_loading_screen_state_bags(now);
    }

    /// Returns all `ServerInfo` ConVars (`sets` / `SetConvarServerInfo` / `SetGameType` / `SetMapName`).
    pub fn server_info_convars(&self) -> Vec<(String, String)> {
        self.resource_mgr.server_info_convars()
    }

    /// Returns the active `gametype` `ServerInfo` ConVar value, if configured via `SetGameType`.
    pub fn gametype(&self) -> Option<String> {
        self.resource_mgr
            .get_convar(americasm_scripting::CONVAR_GAMETYPE)
            .filter(|v| !v.trim().is_empty())
    }

    /// Returns the active `mapname` `ServerInfo` ConVar value, if configured via `SetMapName`.
    pub fn mapname(&self) -> Option<String> {
        self.resource_mgr
            .get_convar(americasm_scripting::CONVAR_MAPNAME)
            .filter(|v| !v.trim().is_empty())
    }

    /// Builds an Ed25519-signed masterlist heartbeat reflecting current server state
    /// (including `gametype` and `mapname` `ServerInfo` metadata when set).
    pub fn build_signed_heartbeat(&self) -> SignedHeartbeat {
        let endpoint = self
            .config
            .public_endpoint
            .clone()
            .unwrap_or_else(|| self.local_addr.to_string());
        let mut tags = self.config.tags.clone();
        if let Some(gt) = self.gametype() {
            let entry = format!("gametype:{gt}");
            if !tags.contains(&entry) {
                tags.push(entry);
            }
        }
        if let Some(mn) = self.mapname() {
            let entry = format!("mapname:{mn}");
            if !tags.contains(&entry) {
                tags.push(entry);
            }
        }
        SignedHeartbeat::sign_with_whitelist(
            &self.server_identity,
            self.config.name.clone(),
            endpoint,
            self.config.profile,
            self.total_player_count().min(usize::from(u16::MAX)) as u16,
            self.config.max_players,
            tags,
            self.config.whitelist_only,
            BanList::now_unix_secs(),
        )
    }

    /// Builds an Ed25519-signed Masterlist v2 [`SignedServerHeartbeat`] reflecting current server state
    /// (including `gametype` and `mapname` `ServerInfo` metadata when set).
    pub fn build_signed_heartbeat_v2(
        &mut self,
    ) -> Result<SignedServerHeartbeat, MasterlistV2Error> {
        self.heartbeat_v2_seq = self.heartbeat_v2_seq.saturating_add(1);
        let endpoint = self
            .config
            .public_endpoint
            .clone()
            .unwrap_or_else(|| self.local_addr.to_string());
        let max_players = self.config.max_players.clamp(1, MAX_HEARTBEAT_PLAYERS);
        let players = (self.total_player_count().min(usize::from(max_players))) as u16;
        let raw_tags = if !self.config.masterlist_tags.is_empty() {
            &self.config.masterlist_tags
        } else {
            &self.config.tags
        };
        let mut tags: Vec<String> = raw_tags
            .iter()
            .filter_map(|t| sanitize_tag(t).ok())
            .take(MAX_HEARTBEAT_TAGS)
            .collect();
        for meta in [
            self.gametype().map(|v| format!("gametype:{v}")),
            self.mapname().map(|v| format!("mapname:{v}")),
        ]
        .into_iter()
        .flatten()
        {
            if tags.len() >= MAX_HEARTBEAT_TAGS {
                break;
            }
            if let Ok(clean) = sanitize_tag(&meta)
                && !tags.contains(&clean)
            {
                tags.push(clean);
            }
        }
        let payload = ServerHeartbeatPayload {
            name: self.config.name.clone(),
            endpoint,
            players,
            max_players,
            tags,
            region: self.config.masterlist_region.clone(),
            language: self.config.masterlist_language.clone(),
            timestamp_s: BanList::now_unix_secs(),
            seq: self.heartbeat_v2_seq,
        };
        payload.validate()?;
        let signature = self.server_identity.sign(&payload.canonical_bytes());
        let hb = SignedServerHeartbeat {
            payload,
            public_key: self.server_identity.verifying_key_bytes(),
            signature,
        };
        self.last_heartbeat_v2 = Some(hb.clone());
        Ok(hb)
    }

    /// When the masterlist last accepted a heartbeat (2xx answer), if ever.
    pub fn masterlist_last_accepted(&self) -> Option<Instant> {
        self.masterlist_last_accepted
    }

    /// The last masterlist delivery failure, cleared by the next accepted heartbeat.
    pub fn masterlist_last_error(&self) -> Option<&str> {
        self.masterlist_last_error.as_deref()
    }

    /// Returns the most recently emitted Masterlist v2 [`SignedServerHeartbeat`], if any.
    pub fn last_heartbeat_v2(&self) -> Option<&SignedServerHeartbeat> {
        self.last_heartbeat_v2.as_ref()
    }

    /// Attaches verified [`FederatedIdentity`] tokens (e.g., `discord:...`, `steam:...`,
    /// `github:...`, `sso:...`) to a connected player and syncs them to Lua `GetPlayerIdentifiers(pid)`.
    pub fn set_client_federated_identities(
        &mut self,
        player_id: PlayerId,
        raw_tokens: &[&str],
    ) -> Result<Vec<String>, String> {
        let mut parsed = Vec::with_capacity(raw_tokens.len());
        for raw in raw_tokens {
            let fed: FederatedIdentity =
                raw.parse().map_err(|e: MasterlistV2Error| e.to_string())?;
            let formatted = fed.to_string();
            if !parsed.contains(&formatted) {
                parsed.push(formatted);
            }
        }
        let Some(client) = self.clients.get_mut(&player_id) else {
            return Err(format!("player {player_id} not connected"));
        };
        client.federated_identities = parsed.clone();
        self.sync_script_snapshot();
        Ok(parsed)
    }

    /// Returns whether this server enforces whitelist-only access.
    pub fn is_whitelist_only(&self) -> bool {
        self.config.whitelist_only
    }

    /// Returns whether `cta_id` is present on this server's whitelist.
    pub fn is_whitelisted(&self, cta_id: &str) -> bool {
        let norm = cta_id.trim().to_ascii_lowercase();
        !norm.is_empty() && self.whitelist.contains(&norm)
    }

    /// Returns a sorted snapshot of all whitelisted `cta:` IDs.
    pub fn whitelist_ids(&self) -> Vec<String> {
        self.whitelist.iter().cloned().collect()
    }

    /// Enables or disables whitelist-only access at runtime.
    pub fn set_whitelist_only(&mut self, enabled: bool) {
        self.config.whitelist_only = enabled;
    }

    /// Adds a `cta:` identity ID to the whitelist and persists it to SQLite WAL if configured.
    /// Returns `true` if the ID was newly added.
    pub fn whitelist_add(&mut self, cta_id: &str) -> bool {
        let norm = cta_id.trim().to_ascii_lowercase();
        if norm.is_empty() || norm.len() > 128 || norm.chars().any(|c| c.is_control()) {
            return false;
        }
        let inserted = self.whitelist.insert(norm);
        if inserted {
            self.persist_whitelist();
        }
        inserted
    }

    /// Removes a `cta:` identity ID from the whitelist and persists the change to SQLite WAL.
    /// Returns `true` if the ID was present and removed.
    pub fn whitelist_remove(&mut self, cta_id: &str) -> bool {
        let norm = cta_id.trim().to_ascii_lowercase();
        let removed = self.whitelist.remove(&norm);
        if removed {
            self.persist_whitelist();
        }
        removed
    }

    fn persist_whitelist(&self) {
        if let Some(db) = &self.db {
            db.enqueue_replace_whitelist(self.whitelist.iter().cloned().collect());
        }
    }

    fn whitelist_json(&self, include_ok: bool) -> String {
        let ids_json: Vec<String> = self
            .whitelist
            .iter()
            .map(|id| format!(r#""{}""#, escape_json_str(id)))
            .collect();
        let prefix = if include_ok { r#""ok":true,"# } else { "" };
        format!(
            r#"{{{prefix}"whitelist_only":{},"count":{},"ids":[{}]}}"#,
            self.config.whitelist_only,
            self.whitelist.len(),
            ids_json.join(",")
        )
    }

    fn apply_whitelist_patch(&mut self, patch: &WhitelistPatch) -> String {
        let mut actions = Vec::new();
        if let Some(enabled) = patch.whitelist_only {
            self.set_whitelist_only(enabled);
            actions.push(format!("whitelist_only={enabled}"));
        }
        if let Some(id) = &patch.add {
            let added = self.whitelist_add(id);
            actions.push(format!("add={}({added})", id.trim()));
        }
        if let Some(id) = &patch.remove {
            let removed = self.whitelist_remove(id);
            actions.push(format!("remove={}({removed})", id.trim()));
        }
        if actions.is_empty() {
            "no-op".to_owned()
        } else {
            actions.join(",")
        }
    }

    pub fn tick_interval(&self) -> Duration {
        self.tick_interval
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    pub fn bot_count(&self) -> usize {
        self.bots.len()
    }

    pub fn total_player_count(&self) -> usize {
        self.clients.len() + self.bots.len()
    }

    pub fn vehicle_pos(&self, net_id: NetEntityId) -> Option<[f32; 3]> {
        self.entity_authority.vehicle(net_id).map(|v| v.pos)
    }

    pub fn vehicle_count(&self) -> usize {
        self.vehicles.len()
    }

    pub fn stats(&self) -> ServerStats {
        ServerStats {
            name: self.config.name.clone(),
            bind_addr: self.local_addr.to_string(),
            server_profile: self.config.profile,
            uptime_secs: self.started_at.elapsed().as_secs(),
            real_players: self.clients.len(),
            bots: self.bots.len(),
            max_players: self.config.max_players,
            tick_rate_hz: self.config.tick_rate_hz,
            server_tick: self.server_tick,
            active_vehicles: self.entity_authority.len().max(self.vehicles.len()),
            rx_packets: self.rx_packets,
            tx_packets: self.tx_packets,
            active_bans: self.bans.entries().len(),
        }
    }

    pub fn players_snapshot(&self) -> Vec<PlayerListEntry> {
        let mut out = Vec::with_capacity(self.total_player_count());
        for client in self.clients.values() {
            out.push(PlayerListEntry {
                player_id: client.player_id,
                nickname: client.nickname.clone(),
                identity_id: Some(client.identity_id.as_str().to_owned()),
                addr: Some(client.addr),
                bot_mode: None,
                rtt_ms: client.rtt_ms,
                pos: client.latest_state.pos,
                ped_model: client.ped_model,
                veh_net_id: client.latest_state.veh_net_id,
            });
        }
        for bot in self.bots.values() {
            out.push(PlayerListEntry {
                player_id: bot.player_id,
                nickname: bot.nickname.clone(),
                identity_id: None,
                addr: None,
                bot_mode: Some(bot.mode),
                rtt_ms: 0,
                pos: bot.latest_state.pos,
                ped_model: bot.ped_model,
                veh_net_id: bot.latest_state.veh_net_id,
            });
        }
        out
    }

    /// Spawns a single simulated remote player ("ghost bot") and broadcasts `PlayerJoin`.
    /// When `ped_model == 0`, selects a varied live-verified NPC hash from `NPC_MODELS`.
    pub fn add_bot(&mut self, mode: BotMode, ped_model: u64) -> Option<PlayerId> {
        let now = Instant::now();
        let id = self.spawn_bot_inner(mode, ped_model, now)?;
        self.update_bots(now);
        Some(id)
    }

    /// Spawns up to `count` simulated bots (clamped by remaining `max_players` capacity).
    pub fn add_bots(&mut self, mode: BotMode, count: u16, ped_model: u64) -> usize {
        let now = Instant::now();
        let mut spawned = 0usize;
        for _ in 0..count {
            if self.spawn_bot_inner(mode, ped_model, now).is_some() {
                spawned += 1;
            } else {
                break;
            }
        }
        if spawned > 0 {
            self.update_bots(now);
        }
        spawned
    }

    fn spawn_bot_inner(&mut self, mode: BotMode, ped_model: u64, now: Instant) -> Option<PlayerId> {
        if self.total_player_count() >= usize::from(self.config.max_players) {
            return None;
        }
        let id = self.alloc_player_id()?;
        let num = self.next_bot_num;
        self.next_bot_num = self.next_bot_num.wrapping_add(1).max(1);
        let nickname = format!("Bot-{num}");
        let anchor_model = (mode == BotMode::Ghost)
            .then(|| {
                self.clients
                    .values()
                    .find(|c| c.has_state && c.latest_state.ped_model != 0)
                    .map(|c| c.latest_state.ped_model)
            })
            .flatten();
        let resolved_model = if ped_model != 0 {
            ped_model
        } else if let Some(model) = anchor_model {
            model
        } else {
            npc_model_for_index(num.saturating_sub(1) as usize)
        };
        let initial_origin = self
            .clients
            .values()
            .find(|c| c.has_state && is_valid_crowd_anchor(c.latest_state.pos))
            .map(|c| c.latest_state.pos);
        let roam = CrowdRoamState::new(num, initial_origin, now);
        let state = PlayerState {
            player_id: id,
            pos: roam.pos,
            heading: roam.heading,
            ped_model: resolved_model,
            ..PlayerState::default()
        };

        let peer = PeerInfo {
            player_id: id,
            nickname: nickname.clone(),
            ped_model: resolved_model,
        };
        self.bots.insert(
            id,
            BotSlot {
                player_id: id,
                nickname: nickname.clone(),
                mode,
                ped_model: resolved_model,
                seq: 0,
                latest_state: state,
                last_broadcast_state: None,
                last_changed_tick: self.server_tick.max(1),
                roam,
                routing_bucket: DEFAULT_ROUTING_BUCKET,
                drive_center: None,
            },
        );

        self.broadcast_reliable_in_bucket(
            DEFAULT_ROUTING_BUCKET,
            ReliableMsg::PlayerJoin { player: peer },
            None,
            now,
        );
        tracing::info!(
            %id,
            %nickname,
            %mode,
            ped_model = format_args!("0x{resolved_model:016x}"),
            "bot spawned"
        );
        Some(id)
    }

    /// Removes all simulated bots and broadcasts `PlayerLeave` for each.
    pub fn clear_bots(&mut self) -> usize {
        if self.bots.is_empty() {
            return 0;
        }
        let ids: Vec<(PlayerId, u32)> = self
            .bots
            .values()
            .map(|b| (b.player_id, b.routing_bucket))
            .collect();
        self.bots.clear();
        let now = Instant::now();
        for (id, bucket) in &ids {
            self.remove_bot_vehicles(*id);
            self.forget_peer(u32::from(id.raw()));
            self.broadcast_reliable_in_bucket(
                *bucket,
                ReliableMsg::PlayerLeave {
                    player_id: *id,
                    reason: "bot cleared".to_owned(),
                },
                None,
                now,
            );
        }
        tracing::info!(cleared = ids.len(), "cleared all simulated bots");
        ids.len()
    }

    /// Kicks a real client or removes a bot by `PlayerId`.
    /// Real clients always delegate full teardown through [`Self::remove_client`] so zero subsystems leak.
    pub fn kick(&mut self, id: PlayerId, reason: &str) -> bool {
        self.kick_by(id, reason, "server")
    }

    fn kick_by(&mut self, id: PlayerId, reason: &str, actor: &str) -> bool {
        let now = Instant::now();
        if let Some(bot) = self.bots.remove(&id) {
            self.remove_bot_vehicles(id);
            self.lag_comp.remove_player(id);
            self.forget_peer(u32::from(id.raw()));
            self.broadcast_reliable_in_bucket(
                bot.routing_bucket,
                ReliableMsg::PlayerLeave {
                    player_id: id,
                    reason: wire_reason(reason.to_owned()),
                },
                None,
                now,
            );
            tracing::info!(%id, reason, "removed bot via kick");
            return true;
        }
        if self.clients.contains_key(&id) {
            self.note_player(id, "kick", actor, reason, None);
            // remove_client tells the client (and keeps telling it, see EndedSession).
            self.remove_client(id, reason, now);
            return true;
        }
        false
    }

    /// Bans a connected player by Ed25519 identity + IP, persists `bans.json`, and kicks them.
    pub fn ban_player(&mut self, id: PlayerId, reason: &str, duration: Option<Duration>) -> bool {
        self.ban_by(id, reason, duration, "server")
    }

    fn ban_by(&mut self, id: PlayerId, reason: &str, duration: Option<Duration>, actor: &str) -> bool {
        let Some((identity_id, ip)) = self
            .clients
            .get(&id)
            .map(|c| (c.identity_id.as_str().to_owned(), c.addr.ip()))
        else {
            return false;
        };
        let now_unix = BanList::now_unix_secs();
        let expires_unix_secs = duration.map(|d| now_unix.saturating_add(d.as_secs()));
        self.bans.add_ban(BanEntry {
            identity_id: Some(identity_id.clone()),
            ip: Some(ip),
            reason: reason.to_owned(),
            created_unix_secs: now_unix,
            expires_unix_secs,
        });
        self.persist_bans();
        let kick_reason = format!("banned: {reason}");
        tracing::warn!(
            security_event = "player_banned",
            %id,
            identity = %identity_id,
            %ip,
            reason,
            ?duration,
            "banned player"
        );
        self.note_player(id, "ban", actor, reason, duration);
        self.remove_client(id, &kick_reason, Instant::now());
        true
    }

    /// Unbans by `cta:...` Ed25519 ID or IP string, persisting `bans.json`.
    pub fn unban(&mut self, target: &str) -> bool {
        self.unban_by(target, "server")
    }

    fn unban_by(&mut self, target: &str, actor: &str) -> bool {
        let mut affected = BTreeSet::new();
        let removed = if let Ok(ip) = target.parse::<IpAddr>() {
            for ban in self.bans.entries() {
                if ban.ip.map(canonicalize_ip) == Some(canonicalize_ip(ip))
                    && let Some(id) = &ban.identity_id
                {
                    affected.insert(id.clone());
                    self.salted_bans.remove_by_id(id);
                }
            }
            self.bans.unban_ip(ip)
        } else {
            let removed = self.bans.unban_identity(target);
            if removed {
                affected.insert(target.to_owned());
                self.salted_bans.remove_by_id(target);
            }
            // A salted record whose plain entry is gone still denies the player: remove it too.
            self.salted_bans.remove_by_token(target) || removed
        };
        if removed {
            self.persist_bans();
            for id in affected {
                self.note_unban(&id, actor);
            }
            tracing::info!(security_event = "player_unbanned", target, "removed ban");
        }
        removed
    }

    /// Broadcasts a server-originated chat message (`say <msg>`) to all connected clients.
    pub fn broadcast_server_chat(&mut self, message: &str) {
        let now = Instant::now();
        self.broadcast_reliable(
            ReliableMsg::Chat {
                sender_id: PlayerId::SERVER,
                sender_name: "Server".to_owned(),
                message: message.to_owned(),
            },
            None,
            now,
        );
        tracing::info!(message, "[Server Chat]");
    }

    /// Executes an interactive console command and returns formatted output + `should_quit`.
    pub fn execute_command(&mut self, cmd: ServerCommand) -> (String, bool) {
        match cmd {
            ServerCommand::Status => {
                let s = self.stats();
                let out = format!(
                    "Server '{}' on {} [profile={}] | uptime {}s | players {}/{} ({} real, {} bots) | tick {} Hz (#{}) | vehicles {} | bans {} | rx {} / tx {} pkts",
                    s.name,
                    s.bind_addr,
                    s.server_profile,
                    s.uptime_secs,
                    s.real_players + s.bots,
                    s.max_players,
                    s.real_players,
                    s.bots,
                    s.tick_rate_hz,
                    s.server_tick,
                    s.active_vehicles,
                    s.active_bans,
                    s.rx_packets,
                    s.tx_packets,
                );
                (out, false)
            }
            ServerCommand::Players => {
                let list = self.players_snapshot();
                if list.is_empty() {
                    return ("No players connected.".to_owned(), false);
                }
                let mut lines = Vec::with_capacity(list.len() + 1);
                lines.push(format!(
                    "Connected ({}/{}):",
                    list.len(),
                    self.config.max_players
                ));
                for p in list {
                    let kind = match p.bot_mode {
                        Some(mode) => format!("[BOT:{mode}]"),
                        None => format!(
                            "{} {} ({} ms)",
                            p.identity_id.as_deref().unwrap_or("?"),
                            p.addr.map_or_else(|| "?".to_owned(), |a| a.to_string()),
                            p.rtt_ms
                        ),
                    };
                    lines.push(format!(
                        "  #{} {} | {} | pos=({:.1}, {:.1}, {:.1}) | model=0x{:016x} | veh={}",
                        p.player_id,
                        p.nickname,
                        kind,
                        p.pos[0],
                        p.pos[1],
                        p.pos[2],
                        p.ped_model,
                        p.veh_net_id,
                    ));
                }
                (lines.join("\n"), false)
            }
            ServerCommand::Say(msg) => {
                self.broadcast_server_chat(&msg);
                (format!("[Server]: {msg}"), false)
            }
            ServerCommand::Kick(id) => {
                if self.kick(id, "kicked by server console") {
                    (format!("Kicked player #{id}."), false)
                } else {
                    (format!("No player or bot with id #{id}."), false)
                }
            }
            ServerCommand::Ban {
                player_id,
                reason,
                minutes,
            } => {
                let duration = minutes.map(|m| Duration::from_secs(u64::from(m) * 60));
                if self.ban_player(player_id, &reason, duration) {
                    match minutes {
                        Some(m) => (
                            format!("Banned player #{player_id} for {m} min: {reason}"),
                            false,
                        ),
                        None => (format!("Banned player #{player_id}: {reason}"), false),
                    }
                } else {
                    (format!("No real player with id #{player_id}."), false)
                }
            }
            ServerCommand::Unban(target) => {
                if self.unban(&target) {
                    (format!("Unbanned '{target}'."), false)
                } else {
                    (format!("No ban entry matching '{target}'."), false)
                }
            }
            ServerCommand::Bans => {
                let now_unix = BanList::now_unix_secs();
                let active: Vec<&BanEntry> = self
                    .bans
                    .entries()
                    .iter()
                    .filter(|e| !e.is_expired(now_unix))
                    .collect();
                if active.is_empty() {
                    return ("No active bans.".to_owned(), false);
                }
                let mut lines = Vec::with_capacity(active.len() + 1);
                lines.push(format!("Active bans ({}):", active.len()));
                for b in active {
                    let exp = match b.expires_unix_secs {
                        Some(ts) => format!("expires in {}s", ts.saturating_sub(now_unix)),
                        None => "permanent".to_owned(),
                    };
                    lines.push(format!(
                        "  id={} | ip={} | {} | {}",
                        b.identity_id.as_deref().unwrap_or("-"),
                        b.ip.map_or_else(|| "-".to_owned(), |i| i.to_string()),
                        exp,
                        b.reason
                    ));
                }
                (lines.join("\n"), false)
            }
            ServerCommand::BotAdd { mode, ped_model } => match self.add_bot(mode, ped_model) {
                Some(id) => (
                    format!(
                        "Spawned bot #{id} (mode={mode}, total={}/{}).",
                        self.total_player_count(),
                        self.config.max_players
                    ),
                    false,
                ),
                None => (
                    format!(
                        "Cannot spawn bot: server full ({}/{}).",
                        self.total_player_count(),
                        self.config.max_players
                    ),
                    false,
                ),
            },
            ServerCommand::BotStress { count, mode } => {
                let spawned = self.add_bots(mode, count, 0);
                (
                    format!(
                        "Spawned {spawned}/{count} {mode} bot(s) (total={}/{}).",
                        self.total_player_count(),
                        self.config.max_players
                    ),
                    false,
                )
            }
            ServerCommand::BotClear => {
                let cleared = self.clear_bots();
                (format!("Cleared {cleared} bot(s)."), false)
            }
            ServerCommand::Start(name) => match self.start_resource(&name) {
                Ok(started) if started.is_empty() => {
                    (format!("Resource '{name}' is already running."), false)
                }
                Ok(started) => (format!("Started resource(s): {}", started.join(", ")), false),
                Err(err) => (format!("Failed to start '{name}': {err}"), false),
            },
            ServerCommand::Stop(name) => match self.stop_resource(&name) {
                Ok(true) => (format!("Stopped resource '{name}'."), false),
                Ok(false) => (format!("Resource '{name}' is not running."), false),
                Err(err) => (format!("Failed to stop '{name}': {err}"), false),
            },
            ServerCommand::Restart(name) => match self.restart_resource(&name) {
                Ok(diff) => (
                    format!(
                        "Restarted '{name}' (added={}, modified={}, removed={}).",
                        diff.added.len(),
                        diff.modified.len(),
                        diff.removed.len()
                    ),
                    false,
                ),
                Err(err) => (format!("Failed to restart '{name}': {err}"), false),
            },
            ServerCommand::Ensure(name) => match self.ensure_resource(&name) {
                Ok(started) if started.is_empty() => {
                    (format!("Resource '{name}' already running."), false)
                }
                Ok(started) => (format!("Ensured resource(s): {}", started.join(", ")), false),
                Err(err) => (format!("Failed to ensure '{name}': {err}"), false),
            },
            ServerCommand::Refresh => {
                let (count, errs) = self.resource_mgr.refresh();
                let mut msg = format!("Refreshed resources: {count} valid manifest(s) discovered.");
                if !errs.is_empty() {
                    msg.push_str(&format!(" ({} invalid skipped)", errs.len()));
                }
                (msg, false)
            }
            ServerCommand::Resources => {
                let running: Vec<String> = self
                    .resource_mgr
                    .catalog()
                    .running()
                    .keys()
                    .cloned()
                    .collect();
                let discovered = self.resource_mgr.catalog().discovered().len();
                if running.is_empty() {
                    (
                        format!("Running resources (0 / {discovered} discovered): none"),
                        false,
                    )
                } else {
                    (
                        format!(
                            "Running resources ({} / {discovered} discovered): {}",
                            running.len(),
                            running.join(", ")
                        ),
                        false,
                    )
                }
            }
            ServerCommand::Mute(id) => {
                self.voice_router.set_muted(id, true);
                self.audit_log
                    .record("console", "mute", format!("#{id}"), "voice muted");
                (format!("Muted voice for player #{id}."), false)
            }
            ServerCommand::Unmute(id) => {
                self.voice_router.set_muted(id, false);
                self.audit_log
                    .record("console", "unmute", format!("#{id}"), "voice unmuted");
                (format!("Unmuted voice for player #{id}."), false)
            }
            ServerCommand::Tp { player_id, pos } => {
                let now = Instant::now();
                if !self.force_teleport_player(player_id, pos, None, "admin tp", now) {
                    return (format!("No real player with id #{player_id}."), false);
                }
                let payload = format!(r#"{{"x":{:.3},"y":{:.3},"z":{:.3}}}"#, pos[0], pos[1], pos[2])
                    .into_bytes();
                if let Some(client) = self.clients.get_mut(&player_id) {
                    let evt_pkt = client.reliable.queue_reliable_on_lane(
                        ReliableLane::Events,
                        ReliableMsg::NetEvent {
                            target: EventTarget::Player(player_id),
                            sender_id: PlayerId::SERVER,
                            name: "admin:tp".to_owned(),
                            payload,
                        },
                        now,
                    );
                    self.send_to_client_id(player_id, &evt_pkt);
                }
                let detail = format!("({:.1}, {:.1}, {:.1})", pos[0], pos[1], pos[2]);
                self.audit_log
                    .record("console", "tp", format!("#{player_id}"), &detail);
                (format!("Teleported player #{player_id} to {detail}."), false)
            }
            ServerCommand::Bring {
                player_id,
                target_id,
            } => {
                let dest_pos = target_id
                    .and_then(|tid| self.clients.get(&tid).map(|c| c.latest_state.pos))
                    .or_else(|| {
                        self.clients
                            .values()
                            .find(|c| c.player_id != player_id)
                            .map(|c| c.latest_state.pos)
                    })
                    .unwrap_or([0.0, 0.0, 10.0]);
                let (out, quit) = self.execute_command(ServerCommand::Tp {
                    player_id,
                    pos: dest_pos,
                });
                self.audit_log.record(
                    "console",
                    "bring",
                    format!("#{player_id}"),
                    format!("to {:?}", target_id),
                );
                (out, quit)
            }
            ServerCommand::Freeze { player_id, frozen } => {
                if !self.clients.contains_key(&player_id) {
                    return (format!("No real player with id #{player_id}."), false);
                }
                let now = Instant::now();
                let delta = self.state_bags.apply_authoritative(
                    BagTarget::Player(player_id),
                    "admin:frozen",
                    BagValue::Bool(frozen),
                    true,
                );
                self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
                self.audit_log.record(
                    "console",
                    "freeze",
                    format!("#{player_id}"),
                    if frozen { "on" } else { "off" },
                );
                (
                    format!(
                        "Player #{player_id} freeze set to {}.",
                        if frozen { "ON" } else { "OFF" }
                    ),
                    false,
                )
            }
            ServerCommand::Spectate {
                admin_id,
                target_id,
            } => {
                if !self.clients.contains_key(&admin_id) {
                    return (format!("No real player with id #{admin_id}."), false);
                }
                if let Some(tid) = target_id
                    && !self.clients.contains_key(&tid)
                    && !self.bots.contains_key(&tid)
                {
                    return (format!("No spectate target #{tid}."), false);
                }
                let now = Instant::now();
                let val = match target_id {
                    Some(tid) => BagValue::Int(i64::from(tid.raw())),
                    None => BagValue::Null,
                };
                let delta = self.state_bags.apply_authoritative(
                    BagTarget::Player(admin_id),
                    "admin:spectate",
                    val,
                    true,
                );
                self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
                let detail = target_id.map_or_else(|| "off".to_owned(), |t| format!("#{t}"));
                self.audit_log
                    .record("console", "spectate", format!("#{admin_id}"), &detail);
                (format!("Spectate for #{admin_id} -> {detail}."), false)
            }
            ServerCommand::GiveCash { player_id, amount } => {
                let Some(cta_id) = self
                    .clients
                    .get(&player_id)
                    .map(|c| c.identity_id.as_str().to_owned())
                else {
                    return (format!("No real player with id #{player_id}."), false);
                };
                match self.economy.give_cash(&cta_id, amount) {
                    Ok(new_cash) => {
                        self.persist_economy(&cta_id);
                        self.sync_player_economy_bag(player_id, &cta_id, Instant::now());
                        self.audit_log.record(
                            "console",
                            "givecash",
                            format!("#{player_id}"),
                            format!("delta={amount} balance={new_cash}"),
                        );
                        (
                            format!("Adjusted cash for #{player_id} by {amount} (balance={new_cash})."),
                            false,
                        )
                    }
                    Err(err) => (format!("givecash failed: {err}"), false),
                }
            }
            ServerCommand::GiveWeapon {
                player_id,
                weapon_hash,
            } => {
                let Some(cta_id) = self
                    .clients
                    .get(&player_id)
                    .map(|c| c.identity_id.as_str().to_owned())
                else {
                    return (format!("No real player with id #{player_id}."), false);
                };
                self.economy.grant_weapon(&cta_id, weapon_hash);
                self.persist_economy(&cta_id);
                let now = Instant::now();
                self.sync_player_economy_bag(player_id, &cta_id, now);
                let pkt = self.clients.get_mut(&player_id).map(|c| {
                    c.reliable.queue_reliable(
                        ReliableMsg::NetEvent {
                            target: EventTarget::Player(player_id),
                            sender_id: PlayerId::SERVER,
                            name: "admin:giveweapon".to_owned(),
                            payload: format!(r#"{{"weapon_hash":{weapon_hash}}}"#).into_bytes(),
                        },
                        now,
                    )
                });
                if let Some(pkt) = pkt {
                    self.send_to_client_id(player_id, &pkt);
                }
                self.audit_log.record(
                    "console",
                    "giveweapon",
                    format!("#{player_id}"),
                    format!("0x{weapon_hash:08x}"),
                );
                (
                    format!("Granted weapon 0x{weapon_hash:08x} to player #{player_id}."),
                    false,
                )
            }
            ServerCommand::Bucket { player_id, bucket } => {
                if self.set_player_routing_bucket(player_id, bucket) {
                    self.audit_log.record(
                        "console",
                        "bucket",
                        format!("#{player_id}"),
                        format!("bucket={bucket}"),
                    );
                    (
                        format!("Moved player #{player_id} to routing bucket {bucket}."),
                        false,
                    )
                } else {
                    (format!("Player #{player_id} not found."), false)
                }
            }
            ServerCommand::Announce(msg) => {
                let now = Instant::now();
                self.broadcast_server_chat(&format!("[ANNOUNCEMENT] {msg}"));
                self.broadcast_reliable(
                    ReliableMsg::NetEvent {
                        target: EventTarget::Broadcast,
                        sender_id: PlayerId::SERVER,
                        name: "admin:announce".to_owned(),
                        payload: msg.as_bytes().to_vec(),
                    },
                    None,
                    now,
                );
                self.audit_log
                    .record("console", "announce", "all", &msg);
                (format!("[Announcement]: {msg}"), false)
            }
            ServerCommand::WhitelistOn => {
                self.set_whitelist_only(true);
                self.audit_log
                    .record("console", "whitelist_on", "access", "enabled=true");
                (
                    format!(
                        "Whitelist enabled ({} allowed ID(s)).",
                        self.whitelist.len()
                    ),
                    false,
                )
            }
            ServerCommand::WhitelistOff => {
                self.set_whitelist_only(false);
                self.audit_log
                    .record("console", "whitelist_off", "access", "enabled=false");
                ("Whitelist disabled (server is now Public).".to_owned(), false)
            }
            ServerCommand::WhitelistAdd(id) => {
                let added = self.whitelist_add(&id);
                self.audit_log.record(
                    "console",
                    "whitelist_add",
                    &id,
                    if added { "added=true" } else { "already_present" },
                );
                if added {
                    (format!("Added '{id}' to whitelist."), false)
                } else {
                    (format!("'{id}' is already on the whitelist."), false)
                }
            }
            ServerCommand::WhitelistRemove(id) => {
                let removed = self.whitelist_remove(&id);
                self.audit_log.record(
                    "console",
                    "whitelist_remove",
                    &id,
                    if removed { "removed=true" } else { "not_found" },
                );
                if removed {
                    (format!("Removed '{id}' from whitelist."), false)
                } else {
                    (format!("'{id}' was not on the whitelist."), false)
                }
            }
            ServerCommand::WhitelistList => {
                let mode = if self.config.whitelist_only {
                    "WHITELISTED"
                } else {
                    "PUBLIC"
                };
                if self.whitelist.is_empty() {
                    (format!("Access mode: {mode} | Whitelist is empty."), false)
                } else {
                    let ids: Vec<&str> = self.whitelist.iter().map(String::as_str).collect();
                    (
                        format!(
                            "Access mode: {mode} | {} allowed ID(s): {}",
                            ids.len(),
                            ids.join(", ")
                        ),
                        false,
                    )
                }
            }
            ServerCommand::AddAce {
                principal,
                object,
                allow,
            } => {
                let res = self
                    .resource_mgr
                    .ace()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .add_ace(&principal, &object, allow, None);
                match res {
                    Ok(()) => {
                        self.persist_ace();
                        self.audit_log.record(
                            "console",
                            "add_ace",
                            &principal,
                            format!("{object} allow={allow}"),
                        );
                        (
                            format!(
                                "Added ACE: {principal} {object} {}",
                                if allow { "allow" } else { "deny" }
                            ),
                            false,
                        )
                    }
                    Err(e) => (format!("Failed to add ACE: {e}"), false),
                }
            }
            ServerCommand::RemoveAce { principal, object } => {
                let removed = self
                    .resource_mgr
                    .ace()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_ace(&principal, &object, None);
                if removed {
                    self.persist_ace();
                    self.audit_log
                        .record("console", "remove_ace", &principal, &object);
                    (format!("Removed ACE: {principal} {object}"), false)
                } else {
                    (format!("ACE rule not found: {principal} {object}"), false)
                }
            }
            ServerCommand::AddPrincipal { child, parent } => {
                let res = self
                    .resource_mgr
                    .ace()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .add_principal(&child, &parent, None);
                match res {
                    Ok(added) => {
                        if added {
                            self.persist_ace();
                            self.audit_log
                                .record("console", "add_principal", &child, &parent);
                        }
                        (
                            if added {
                                format!("Added principal: {child} -> {parent}")
                            } else {
                                format!("Principal link unchanged: {child} -> {parent}")
                            },
                            false,
                        )
                    }
                    Err(e) => (format!("Failed to add principal: {e}"), false),
                }
            }
            ServerCommand::RemovePrincipal { child, parent } => {
                let removed = self
                    .resource_mgr
                    .ace()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_principal(&child, &parent, None);
                if removed {
                    self.persist_ace();
                    self.audit_log
                        .record("console", "remove_principal", &child, &parent);
                    (format!("Removed principal: {child} -> {parent}"), false)
                } else {
                    (
                        format!("Principal link not found: {child} -> {parent}"),
                        false,
                    )
                }
            }
            ServerCommand::PcapStart(filter_pid) => {
                let msg = self.start_pcap(filter_pid, Instant::now());
                self.audit_log.record(
                    "console",
                    "pcap_start",
                    filter_pid.map_or_else(|| "all".to_owned(), |p| p.to_string()),
                    &msg,
                );
                (msg, false)
            }
            ServerCommand::PcapStop => {
                let msg = match self.stop_pcap() {
                    Ok(path) => format!("Stopped pcap capture; wrote {path}"),
                    Err(e) => format!("Failed to stop pcap capture: {e}"),
                };
                self.audit_log.record("console", "pcap_stop", "server", &msg);
                (msg, false)
            }
            ServerCommand::Backup => match self.trigger_backup() {
                Ok(path) => {
                    self.audit_log.record("console", "backup", "sqlite", &path);
                    (format!("SQLite hot backup completed: {path}"), false)
                }
                Err(e) => (format!("SQLite backup failed: {e}"), false),
            },
            ServerCommand::SetConvar { key, value, scope } => {
                match self.set_convar_scoped(&key, &value, scope) {
                    Ok(()) => {
                        let redacted = americasm_scripting::should_redact_convar(&key, scope);
                        let shown = if redacted { "[REDACTED]" } else { value.as_str() };
                        self.audit_log.record(
                            "console",
                            scope.directive(),
                            &key,
                            shown,
                        );
                        (
                            format!("{} {} = {}", scope.directive(), key.to_ascii_lowercase(), shown),
                            false,
                        )
                    }
                    Err(e) => (format!("Failed to set convar '{key}': {e}"), false),
                }
            }
            ServerCommand::GetConvar(key) => match self.get_convar(&key) {
                Some(val) => (format!("{} = {}", key.to_ascii_lowercase(), val), false),
                None => (format!("ConVar '{}' is not set.", key.to_ascii_lowercase()), false),
            },
            ServerCommand::ListConvars => {
                let entries = self.resource_mgr.convars_scoped_snapshot();
                if entries.is_empty() {
                    ("No ConVars set.".to_owned(), false)
                } else {
                    let lines: Vec<String> = entries
                        .iter()
                        .map(|(k, v, scope)| {
                            let shown = if americasm_scripting::should_redact_convar(k, *scope) {
                                "[REDACTED]"
                            } else {
                                v.as_str()
                            };
                            format!("[{}] {} = {}", scope.directive(), k, shown)
                        })
                        .collect();
                    (
                        format!("{} ConVar(s):\n{}", lines.len(), lines.join("\n")),
                        false,
                    )
                }
            }
            ServerCommand::Help => (
                "Commands: status | players | say <msg> | announce <msg> | kick <id> | ban <id> [reason] | tempban <id> <minutes> [reason] | unban <cta_id|ip> | bans | whitelist <on|off|add|remove|list> | add_ace/remove_ace/add_principal/remove_principal | set/setr/sets <k> <v> | get <k> | convars | mute/unmute <id> | bucket <id> <bucket> | tp <id> <x> <y> <z> | bring <id> [dest] | freeze <id> <on|off> | spectate <admin_id> <target|off> | givecash <id> <amt> | giveweapon <id> <hash> | start/stop/restart/ensure <res> | refresh | resources | pcap <start [player_id]|stop> | backup | bot add/stress/clear | quit"
                    .to_owned(),
                false,
            ),
            ServerCommand::Quit => ("Shutting down server...".to_owned(), true),
        }
    }

    /// Logs a UDP receive error at most once per second, with the count suppressed since the last
    /// line, so a datagram flood cannot become a log flood.
    fn note_udp_recv_error(&mut self, e: &io::Error, now: Instant) {
        const UDP_RECV_ERR_LOG_INTERVAL: Duration = Duration::from_secs(1);
        if self
            .udp_recv_err_logged_at
            .is_some_and(|t| now.saturating_duration_since(t) < UDP_RECV_ERR_LOG_INTERVAL)
        {
            self.udp_recv_err_suppressed = self.udp_recv_err_suppressed.saturating_add(1);
            return;
        }
        let suppressed = std::mem::take(&mut self.udp_recv_err_suppressed);
        self.udp_recv_err_logged_at = Some(now);
        tracing::warn!(%e, suppressed, "server UDP recv error");
    }

    /// Runs one non-blocking server iteration: drains UDP, validates LMP2 handshakes & AEAD,
    /// enforces rate limits & anticheat, ticks bots & snapshot broadcasts, and evicts timed-out clients.
    pub fn step(&mut self, now: Instant) {
        let step_started = Instant::now();
        let mut ran_tick = false;
        let mut phases = [0u64; STEP_PHASES.len()];
        let mut lap = step_started;
        // 1. Drain incoming UDP packets directly via stack buffer (0 heap allocations per datagram).
        let mut rx_buf = [0u8; MAX_WIRE_PACKET_SIZE + 64];
        let mut received = 0usize;
        while received < MAX_RECV_PER_STEP {
            match self.socket.recv_from(&mut rx_buf) {
                Ok((len, src)) => {
                    received += 1;
                    self.rx_packets = self.rx_packets.saturating_add(1);
                    self.handle_wire_datagram(src, &rx_buf[..len], now);
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    continue;
                }
                Err(e) if is_oversized_datagram_error(&e) => {
                    // The oversized datagram is already consumed: drop it, count it, keep draining.
                    received += 1;
                    self.rx_dropped_packets = self.rx_dropped_packets.saturating_add(1);
                    self.note_udp_recv_error(&e, now);
                    continue;
                }
                Err(e) => {
                    self.note_udp_recv_error(&e, now);
                    break;
                }
            }
        }

        phases[0] = take_lap_us(&mut lap);
        // 2. Evict timed-out clients, expired connecting deferrals, & stale pending handshake sessions.
        self.evict_timed_out(now);
        self.evict_timed_out_connecting(now);
        if now.saturating_duration_since(self.last_housekeeping) >= Duration::from_secs(5) {
            self.last_housekeeping = now;
            self.pending_sessions.retain(|_, p| {
                now.saturating_duration_since(p.established_at) < PENDING_SESSION_TIMEOUT
            });
            self.ip_guard.prune_stale(now);
            // Instanced door states of buckets nobody is in are dead weight against the cap.
            let live_buckets: std::collections::BTreeSet<u32> = self
                .clients
                .values()
                .map(|c| c.routing_bucket)
                .chain(self.bots.values().map(|b| b.routing_bucket))
                .collect();
            self.world_state.prune_bucket_doors(&live_buckets);
            self.check_capacity_gauges();
            let now_unix = BanList::now_unix_secs();
            if self.bans.prune_expired(now_unix) > 0 {
                self.persist_bans();
            }
            let _ = self.queue_grace.prune_expired(now);
            // GC unoccupied vehicles idle > 60 minutes ONLY when no same-bucket player is within
            // 160 m so parked cars never despawn in front of active players.
            let idle_ttl_ticks = u64::from(self.config.tick_rate_hz)
                .saturating_mul(3600)
                .max(3600);
            let gc_observers: Vec<(PlayerId, [f32; 3], u32)> = self
                .clients
                .values()
                .filter(|c| c.has_state)
                .map(|c| (c.player_id, c.latest_state.pos, c.routing_bucket))
                .collect();
            let evicted = self.entity_authority.gc_idle_unoccupied_with_observers(
                u64::from(self.server_tick),
                idle_ttl_ticks,
                &gc_observers,
                ONESYNC_ZONE_RADIUS_M,
            );
            if !evicted.is_empty() {
                self.world_vehicles_dirty = true;
            }
            for net_id in evicted {
                self.vehicles.remove(&net_id);
                self.ephemeral_vehicles.remove(&net_id);
                self.last_broadcast_vehicles.remove(&net_id);
                self.state_bags.remove_entity(net_id);
                // Clears it from every client's seen set when the removal goes out.
                self.pending_vehicle_removals.push(net_id);
            }
            if self.world_vehicles_dirty {
                self.world_vehicles_dirty = false;
                self.persist_world_vehicles();
            }
            if self.world_props_dirty {
                self.world_props_dirty = false;
                self.persist_world_props();
            }
        }
        if now.saturating_duration_since(self.last_pop_owner_sync) >= Duration::from_secs(1) {
            self.last_pop_owner_sync = now;
            self.sync_onesync_zone_population_owners();
        }

        phases[1] = take_lap_us(&mut lap);
        // 3. Broadcast tick (fixed-phase deadline prevents sawtooth jitter; clamp only on >2 tick overrun).
        if now.saturating_duration_since(self.last_broadcast) >= self.tick_interval {
            ran_tick = true;
            // A broadcast more than half a tick past its deadline is a deadline miss.
            let late = now.saturating_duration_since(self.last_broadcast + self.tick_interval);
            self.tick_last_late_us = late.as_micros().min(u128::from(u64::MAX)) as u64;
            if late > self.tick_interval / 2 {
                self.tick_deadline_misses = self.tick_deadline_misses.saturating_add(1);
            }
            self.last_broadcast += self.tick_interval;
            if now.saturating_duration_since(self.last_broadcast) > self.tick_interval * 2 {
                self.last_broadcast = now;
            }
            self.server_tick = self.server_tick.wrapping_add(1);
            self.entity_authority
                .set_current_tick(u64::from(self.server_tick));
            self.update_bots(now);
            self.step_world_sync(now);
            self.drain_pending_join_msgs(now);
            self.flush_pending_state_bags(now);
            self.broadcast_snapshots_and_vehicles(now);
        }

        phases[2] = take_lap_us(&mut lap);
        // 4. Retransmit unacked reliable packets & flush dirty acks (0 allocations in steady state).
        {
            let socket = &self.socket;
            let tx_buf = &mut self.tx_buf;
            let wire_tx_buf = &mut self.wire_tx_buf;
            let tx_packets = &mut self.tx_packets;
            let scratch_resends = &mut self.scratch_resends;
            for client in self.clients.values_mut() {
                client
                    .reliable
                    .collect_resends_into(now, DEFAULT_RESEND_INTERVAL, scratch_resends);
                for pkt in scratch_resends.iter() {
                    if let Err(err) = encode_packet_into(pkt, tx_buf) {
                        tracing::error!(client_id = %client.player_id, %err, "failed to encode resend packet");
                        continue;
                    }
                    if send_tx_buf_encrypted(
                        socket,
                        tx_buf,
                        wire_tx_buf,
                        tx_packets,
                        client.addr,
                        &mut client.cipher,
                    ) {
                        charge_non_motion_egress(client, wire_tx_buf.len());
                    }
                }
                while client.reliable.needs_ack() {
                    let hdr = client.reliable.next_ack_only_header();
                    if encode_ack_only_into(hdr, tx_buf).is_ok()
                        && send_tx_buf_encrypted(
                            socket,
                            tx_buf,
                            wire_tx_buf,
                            tx_packets,
                            client.addr,
                            &mut client.cipher,
                        )
                    {
                        charge_non_motion_egress(client, wire_tx_buf.len());
                    }
                }
            }
        }

        phases[3] = take_lap_us(&mut lap);
        self.poll_written_clips();

        // 5. Poll authenticated TCP RCON (when enabled via `rcon_password`).
        if let Some(mut rcon) = self.rcon.take() {
            let quit = rcon.poll(now, |line| match ServerCommand::parse(line) {
                Ok(Some(cmd)) => self.execute_command(cmd),
                Ok(None) => (String::new(), false),
                Err(_) if self.dispatch_console_script_command(line) => (String::new(), false),
                Err(err) => (format!("Error: {err}"), false),
            });
            if quit {
                self.quit_requested = true;
            }
            self.rcon = Some(rcon);
        }

        // 5b. Poll pure-Rust HTTP/1.1 BLAKE3 asset server (when enabled).
        if let Some(mut http) = self.asset_http.take() {
            http.poll(self.resource_mgr.catalog(), now);
            self.asset_http = Some(http);
        }

        // 5c. Poll strictly non-blocking token-protected Admin REST API (when enabled).
        if let Some(mut api) = self.admin_http.take() {
            api.poll(now, |req| self.handle_admin_api_request(req));
            self.admin_http = Some(api);
        }

        // 5d. Poll built-in localhost Web Admin Panel + `/setup` wizard (when enabled).
        if let Some(mut panel) = self.web_panel.take() {
            panel.poll(now, |req| self.handle_admin_api_request(req));
            self.web_panel = Some(panel);
        }

        phases[4] = take_lap_us(&mut lap);
        // 6. Periodic signed heartbeat to configured resource-based masterlist (non-blocking).
        if let Some(rx) = &self.heartbeat_result_rx {
            while let Ok(outcome) = rx.try_recv() {
                match outcome {
                    Ok(_) => {
                        self.masterlist_last_accepted = Some(now);
                        self.masterlist_last_error = None;
                    }
                    Err(err) => self.masterlist_last_error = Some(err),
                }
            }
        }
        if let Some(tx) = &self.heartbeat_tx {
            let due = self
                .last_heartbeat_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= MASTERLIST_HEARTBEAT_INTERVAL);
            if due {
                self.last_heartbeat_sent = Some(now);
                let hb = self.build_signed_heartbeat();
                let _ = tx.try_send(hb);
                if self.config.masterlist_v2_enabled
                    && let Err(err) = self.build_signed_heartbeat_v2()
                {
                    tracing::debug!(%err, "Masterlist v2 heartbeat validation skipped");
                }
            }
        } else if self.config.masterlist_v2_enabled {
            let due = self
                .last_heartbeat_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= MASTERLIST_HEARTBEAT_INTERVAL);
            if due {
                self.last_heartbeat_sent = Some(now);
                if let Err(err) = self.build_signed_heartbeat_v2() {
                    tracing::debug!(%err, "Masterlist v2 heartbeat validation skipped");
                }
            }
        }

        // 7. Periodic telemetry log.
        if !self.clients.is_empty()
            && now.saturating_duration_since(self.last_telemetry_log) >= TELEMETRY_LOG_INTERVAL
        {
            self.last_telemetry_log = now;
            tracing::info!(
                real_players = self.clients.len(),
                bots = self.bots.len(),
                max_players = self.config.max_players,
                vehicles = self
                    .entity_authority
                    .vehicles_slice()
                    .len()
                    .max(self.vehicles.len()),
                tick = self.server_tick,
                tick_deadline_misses = self.tick_deadline_misses,
                "server heartbeat"
            );
        }

        // Tick telemetry covers the whole step that ran the broadcast: receive, eviction,
        // housekeeping, the tick itself, retransmits, HTTP, admin and heartbeat work.
        phases[5] = take_lap_us(&mut lap);
        if ran_tick {
            let elapsed_us = step_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            self.record_tick_sample_us(elapsed_us);
            self.report_slow_tick(now, elapsed_us, &phases);
        }
    }

    /// Logs the three slowest step phases when a tick took longer than its interval (at most
    /// once per `SLOW_TICK_LOG_INTERVAL`).
    fn report_slow_tick(&mut self, now: Instant, elapsed_us: u64, phases: &[u64; STEP_PHASES.len()]) {
        if elapsed_us <= self.tick_interval.as_micros() as u64
            || self
                .last_slow_tick_log
                .is_some_and(|t| now.saturating_duration_since(t) < SLOW_TICK_LOG_INTERVAL)
        {
            return;
        }
        self.last_slow_tick_log = Some(now);
        let top = top_phases(phases);
        tracing::warn!(
            tick = self.server_tick,
            elapsed_us,
            budget_us = self.tick_interval.as_micros() as u64,
            top = %top,
            "slow server tick"
        );
    }

    /// `(name, used, cap)` for each capped table.
    pub fn capacity_gauges(&self) -> Vec<(&'static str, usize, usize)> {
        let (global, bucket, cap) = self.world_state.door_usage();
        vec![
            ("global_doors", global, cap),
            ("bucket_doors", bucket, cap),
            ("pending_sessions", self.pending_sessions.len(), MAX_PENDING_SESSIONS),
        ]
    }

    /// Warns once when a table crosses `CAPACITY_WARN_RATIO`; re-arms when it drops below.
    fn check_capacity_gauges(&mut self) {
        for (name, used, cap) in self.capacity_gauges() {
            if used * 100 >= cap * CAPACITY_WARN_PCT {
                if self.capacity_warned.insert(name) {
                    tracing::warn!(table = name, used, cap, "capped table above 80% capacity");
                }
            } else {
                self.capacity_warned.remove(name);
            }
        }
    }

    /// When the next snapshot broadcast is due; the main loop paces itself to this instant.
    pub fn next_broadcast_at(&self) -> Instant {
        self.last_broadcast + self.tick_interval
    }

    /// Broadcast ticks that fired more than half a tick past their deadline since start.
    pub fn tick_deadline_misses(&self) -> u64 {
        self.tick_deadline_misses
    }

    /// Notifies all connected clients that the server is shutting down cleanly.
    pub fn shutdown(&mut self) {
        let now = Instant::now();
        let ids: Vec<PlayerId> = self.clients.keys().collect();
        for id in ids {
            if let Some(mut client) = self.clients.remove(&id) {
                let pkt = client.reliable.queue_reliable(
                    ReliableMsg::Disconnect {
                        reason: "server shutting down".to_owned(),
                    },
                    now,
                );
                self.send_encrypted_raw(client.addr, &mut client.cipher, &pkt);
            }
        }
        self.pending_sessions.clear();
        self.connecting_queue.clear();
        self.connecting_addr_to_token.clear();
        self.addr_to_id.clear();
        self.session_to_id.clear();
        self.bots.clear();
        if self.world_vehicles_dirty {
            self.world_vehicles_dirty = false;
            self.persist_world_vehicles();
        }
        if self.world_props_dirty {
            self.world_props_dirty = false;
            self.persist_world_props();
        }
        self.vehicles.clear();
        self.owner_vehicle.clear();
        self.ephemeral_vehicles.clear();
        self.entity_authority.clear();
        self.lag_comp.clear();
        self.voice_router.clear();
        self.pending_state_bag_deltas.clear();
        if let Some(db) = &mut self.db
            && let Err(err) = db.shutdown()
        {
            tracing::warn!(%err, "SQLite WAL shutdown checkpoint failed");
        }
    }

    fn handle_wire_datagram(&mut self, src: SocketAddr, raw: &[u8], now: Instant) {
        let ip = src.ip();

        // 1. Per-IP packet flood check (drop excess ONLY — NEVER IP-ban or kick NAT peers!).
        //    Datagrams whose (src, session_id) match a live client skip this shared pre-auth
        //    bucket: the hot path below AEAD-verifies them and charges the session's own budget
        //    (or this bucket, if AEAD fails), so forged packets from a player's IP cannot starve
        //    that player's real traffic.
        let live_session = matches!(
            parse_lmp2_frame(raw),
            Ok(Lmp2Frame::EncryptedData { session_id, .. })
                if self
                    .addr_to_id
                    .get(&src)
                    .and_then(|id| self.clients.get(id))
                    .is_some_and(|c| c.cipher.session_id() == session_id)
        );
        let ip_verdict = if live_session {
            StrikeAction::Allow
        } else {
            self.ip_guard.allow_packet(ip, now)
        };
        match ip_verdict {
            StrikeAction::Allow => {}
            StrikeAction::Warn => {
                tracing::debug!(security_event = "ip_packet_rate_warn", %src, "dropping excess UDP packet");
                return;
            }
            StrikeAction::Drop | StrikeAction::Kick | StrikeAction::TempBan(_) => {
                return;
            }
        }

        // 2. Parse outer LMP2 frame (ZERO plaintext packets accepted!).
        //    Unauthenticated / spoofed outer frames are silently dropped so forged UDP traffic
        //    can NEVER kick or IP-ban innocent players behind a shared NAT!
        let frame = match parse_lmp2_frame(raw) {
            Ok(f) => f,
            Err(err) => {
                tracing::debug!(security_event = "malformed_or_plaintext_packet", %src, %err, len = raw.len(), "dropping non-LMP2 packet");
                let _ = self.ip_guard.record_bad_packet(ip, now);
                return;
            }
        };

        match frame {
            Lmp2Frame::EncryptedData {
                session_id,
                nonce,
                aad,
                ciphertext_and_tag,
            } => {
                // Hot path: decrypt using already-parsed outer header (no double parse, no wall-clock syscall).
                if let Some(&client_id) = self.addr_to_id.get(&src) {
                    let decrypt_res = match self.clients.get_mut(&client_id) {
                        Some(c) if c.cipher.session_id() == session_id => {
                            c.cipher.decrypt_frame_into(
                                nonce,
                                aad,
                                ciphertext_and_tag,
                                &mut self.plain_rx_buf,
                            )
                        }
                        Some(_) => Err(americasm_proto::CryptoError::AuthenticationFailed),
                        None => return,
                    };
                    if let Err(err) = decrypt_res {
                        // NEVER kick or IP-ban on failed AEAD/replay — could be spoofed off-path UDP!
                        tracing::debug!(
                            security_event = "aead_or_replay_rejected",
                            %src,
                            %client_id,
                            %err,
                            "silently dropped tampered or replayed LMP2 packet"
                        );
                        if live_session {
                            let _ = self.ip_guard.allow_packet(ip, now);
                        }
                        return;
                    }
                    if live_session
                        && !self
                            .clients
                            .get_mut(&client_id)
                            .is_some_and(|c| c.guard.allow_session_packet(now))
                    {
                        return;
                    }
                    match decode_packet_compat(&self.plain_rx_buf) {
                        Ok(DecodedPacket::Known { packet, .. }) => {
                            self.handle_client_packet(client_id, packet, now);
                        }
                        // A newer client build sent a message tag this server does not know:
                        // consume it without a strike so mixed-version sessions keep working.
                        Ok(DecodedPacket::Skipped(skipped)) => {
                            self.handle_client_skipped_packet(client_id, skipped, now);
                        }
                        Err(err) => {
                            // Inner packet passed AEAD -> authenticated session-only strike!
                            tracing::warn!(security_event = "malformed_inner_packet", %src, %client_id, %err, "dropping malformed inner packet");
                            let policy = self.config.rate_limit;
                            if let Some(action) = self
                                .clients
                                .get_mut(&client_id)
                                .map(|c| c.guard.record_violation(3, &policy, now))
                            {
                                self.apply_client_strike_action(
                                    client_id,
                                    "malformed inner packet",
                                    action,
                                );
                            }
                        }
                    }
                } else if let Some(&client_id) = self.session_to_id.get(&session_id) {
                    // Authenticated NAT-Rebinding Roaming:
                    // 1. Always check IP ban list BEFORE allowing any rebind!
                    // 2. Allow immediate zero-RTT rebind ONLY for same-IP port remappings.
                    // 3. For cross-IP changes, require a verified encrypted path challenge-response
                    //    so a forwarded/replayed packet from another IP can NEVER hijack or blackhole
                    //    the victim's return path!
                    let now_unix = BanList::now_unix_secs();
                    if self.bans.is_banned(None, ip, now_unix).is_some() {
                        tracing::warn!(
                            security_event = "nat_rebind_banned_ip",
                            %client_id,
                            %src,
                            "rejected NAT rebind from banned IP"
                        );
                        return;
                    }
                    enum RebindAction {
                        SameIpMigrated(SocketAddr),
                        CrossIpChallenge(Packet),
                        CrossIpCompleted(SocketAddr),
                        Dropped,
                    }
                    let rebind_result = match self.clients.get_mut(&client_id) {
                        Some(c) => {
                            let same_ip = canonicalize_ip(c.addr.ip()) == canonicalize_ip(ip);
                            if now.saturating_duration_since(c.nat_rebind_window_start)
                                >= NAT_REBIND_WINDOW
                            {
                                c.nat_rebind_window_start = now;
                                c.nat_rebinds_in_window = 0;
                            }
                            let cooldown_ok = c.last_nat_rebind.is_none_or(|last| {
                                now.saturating_duration_since(last) >= NAT_REBIND_COOLDOWN
                            });
                            if same_ip
                                && (c.nat_rebinds_in_window >= MAX_NAT_REBINDS_PER_WINDOW
                                    || !cooldown_ok)
                            {
                                tracing::warn!(
                                    security_event = "nat_rebind_rate_limited",
                                    %client_id,
                                    %src,
                                    session_id,
                                    "rate limited NAT address rebind"
                                );
                                return;
                            }
                            match c.cipher.decrypt_frame_into(
                                nonce,
                                aad,
                                ciphertext_and_tag,
                                &mut self.plain_rx_buf,
                            ) {
                                Ok(()) => {
                                    if same_ip {
                                        let old_addr = c.addr;
                                        c.addr = src;
                                        c.pending_cross_ip_rebind = None;
                                        c.nat_rebinds_in_window =
                                            c.nat_rebinds_in_window.saturating_add(1);
                                        c.last_nat_rebind = Some(now);
                                        Ok(RebindAction::SameIpMigrated(old_addr))
                                    } else {
                                        // Check if this packet proves round-trip reachability of `src`
                                        // by echoing our pending path challenge nonce via Pong.
                                        let validated =
                                            if let Some((cand_addr, expected_nonce, exp)) =
                                                c.pending_cross_ip_rebind
                                                && cand_addr == src
                                                && now <= exp
                                                && let Ok(Packet {
                                                    payload:
                                                        PacketPayload::Reliable(ReliableMsg::Pong {
                                                            nonce: resp_nonce,
                                                            ..
                                                        }),
                                                    ..
                                                }) = decode_packet(&self.plain_rx_buf)
                                                && resp_nonce == expected_nonce
                                            {
                                                true
                                            } else {
                                                false
                                            };
                                        if validated {
                                            let old_addr = c.addr;
                                            c.addr = src;
                                            c.pending_cross_ip_rebind = None;
                                            c.nat_rebinds_in_window =
                                                c.nat_rebinds_in_window.saturating_add(1);
                                            c.last_nat_rebind = Some(now);
                                            Ok(RebindAction::CrossIpCompleted(old_addr))
                                        } else if c.nat_rebinds_in_window
                                            < MAX_NAT_REBINDS_PER_WINDOW
                                            && cooldown_ok
                                            && c.pending_cross_ip_rebind
                                                .is_none_or(|(_, _, exp)| now > exp)
                                        {
                                            let chal_nonce = generate_random_8()
                                                .map(|b| {
                                                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                                                })
                                                .unwrap_or(1)
                                                .max(1);
                                            c.pending_cross_ip_rebind = Some((
                                                src,
                                                chal_nonce,
                                                now + Duration::from_secs(5),
                                            ));
                                            let chal_pkt = c.reliable.queue_reliable(
                                                ReliableMsg::Ping {
                                                    nonce: chal_nonce,
                                                    client_time_ms: 0,
                                                },
                                                now,
                                            );
                                            Ok(RebindAction::CrossIpChallenge(chal_pkt))
                                        } else {
                                            Ok(RebindAction::Dropped)
                                        }
                                    }
                                }
                                Err(err) => Err(err),
                            }
                        }
                        None => return,
                    };
                    match rebind_result {
                        Ok(RebindAction::SameIpMigrated(old_addr))
                        | Ok(RebindAction::CrossIpCompleted(old_addr)) => {
                            self.addr_to_id.remove(&old_addr);
                            self.addr_to_id.insert(src, client_id);
                            self.nat_rebinds = self.nat_rebinds.saturating_add(1);
                            tracing::info!(
                                %client_id,
                                %old_addr,
                                new_addr = %src,
                                session_id,
                                "roamed authenticated session across NAT rebind"
                            );
                            match decode_packet_compat(&self.plain_rx_buf) {
                                Ok(DecodedPacket::Known { packet, .. }) => {
                                    self.handle_client_packet(client_id, packet, now);
                                }
                                Ok(DecodedPacket::Skipped(skipped)) => {
                                    self.handle_client_skipped_packet(client_id, skipped, now);
                                }
                                Err(err) => {
                                    tracing::warn!(security_event = "malformed_inner_packet", %src, %client_id, %err, "dropping malformed inner packet after NAT rebind");
                                }
                            }
                        }
                        Ok(RebindAction::CrossIpChallenge(chal_pkt)) => {
                            if let Some(c) = self.clients.get_mut(&client_id)
                                && encode_packet_into(&chal_pkt, &mut self.tx_buf).is_ok()
                            {
                                send_tx_buf_encrypted(
                                    &self.socket,
                                    &self.tx_buf,
                                    &mut self.wire_tx_buf,
                                    &mut self.tx_packets,
                                    src,
                                    &mut c.cipher,
                                );
                            }
                        }
                        Ok(RebindAction::Dropped) => {}
                        Err(err) => {
                            // Forged packet claiming a valid session_id from spoofed IP -> silent drop!
                            tracing::debug!(
                                security_event = "nat_rebind_aead_rejected",
                                %src,
                                %client_id,
                                %err,
                                "silently dropped unauthenticated NAT rebind attempt"
                            );
                        }
                    }
                } else if let Some(pending) = self.pending_sessions.get_mut(&src) {
                    if pending.cipher.session_id() != session_id {
                        return;
                    }
                    if let Err(err) = pending.cipher.decrypt_frame_into(
                        nonce,
                        aad,
                        ciphertext_and_tag,
                        &mut self.plain_rx_buf,
                    ) {
                        tracing::debug!(security_event = "pending_aead_rejected", %src, %err, "silently dropped bad packet on pending session");
                        return;
                    }
                    // Compat decode: a newer client may append fields to `Hello`.
                    match decode_packet_compat(&self.plain_rx_buf).map(DecodedPacket::into_known) {
                        Ok(Some(pkt)) => self.handle_pending_packet(src, pkt, now),
                        Ok(None) => {}
                        Err(err) => {
                            tracing::debug!(%src, %err, "dropping malformed pending packet");
                        }
                    }
                } else if let Some(&token) = self.connecting_addr_to_token.get(&src) {
                    // Client is parked in a `playerConnecting` deferral; accept encrypted retries
                    // cleanly (and cancel deferral immediately if the client disconnects).
                    let should_cancel = if let Some(entry) = self.connecting_queue.get_mut(&token) {
                        if entry.pending.cipher.session_id() != session_id {
                            return;
                        }
                        if entry
                            .pending
                            .cipher
                            .decrypt_frame_into(
                                nonce,
                                aad,
                                ciphertext_and_tag,
                                &mut self.plain_rx_buf,
                            )
                            .is_err()
                        {
                            return;
                        }
                        matches!(
                            decode_packet(&self.plain_rx_buf),
                            Ok(Packet {
                                payload: PacketPayload::Reliable(ReliableMsg::Disconnect { .. }),
                                ..
                            })
                        )
                    } else {
                        false
                    };
                    if should_cancel {
                        self.connecting_queue.remove(&token);
                        self.connecting_addr_to_token.remove(&src);
                    }
                } else if self.answer_ended_session(src, session_id, now) {
                    // A kicked client that has not heard yet: told again above.
                } else {
                    // Unknown encrypted session -> silently drop (no NAT IP ban!).
                    let _ = self.ip_guard.record_bad_packet(ip, now);
                }
            }
            Lmp2Frame::ClientHello {
                client_random,
                client_eph_pub,
                client_ed_pub,
            } => {
                if !self.ip_guard.allow_handshake(ip, now) {
                    tracing::warn!(security_event = "handshake_rate_limit", %src, "dropping ClientHello flood");
                    return;
                }
                let now_unix = BanList::now_unix_secs();
                if self.bans.is_banned(None, ip, now_unix).is_some() {
                    // Silent drop before cookie verification to prevent reflection.
                    return;
                }
                let now_epoch = now_unix / COOKIE_EPOCH_SECS;
                let challenge = self.handshake_ctx.build_challenge(
                    src,
                    now_epoch,
                    client_random,
                    client_eph_pub,
                    client_ed_pub,
                );
                self.send_wire_bytes(src, &challenge);
            }
            Lmp2Frame::ClientAuth {
                client_random,
                cookie_epoch,
                cookie_mac,
                client_eph_pub,
                client_ed_pub,
                client_sig,
            } => {
                if !self.ip_guard.allow_handshake(ip, now) {
                    tracing::warn!(security_event = "handshake_rate_limit", %src, "dropping ClientAuth flood");
                    return;
                }
                let mut auth_hasher = blake3::Hasher::new();
                auth_hasher.update(&client_random);
                auth_hasher.update(&cookie_epoch.to_le_bytes());
                auth_hasher.update(&cookie_mac);
                auth_hasher.update(&client_eph_pub);
                auth_hasher.update(&client_ed_pub);
                auth_hasher.update(&client_sig);
                let auth_digest = *auth_hasher.finalize().as_bytes();

                // Idempotent WAN retry handling: if this exact authenticated `ClientAuth` already
                // succeeded on a pending session (e.g. RTT > 250 ms resend or dropped ServerHello),
                // re-send the cached `ServerHello` WITHOUT regenerating ephemeral keys/cipher!
                if let Some(existing) = self
                    .pending_sessions
                    .get(&src)
                    .filter(|p| p.auth_digest == auth_digest)
                {
                    let cached = existing.server_hello_packet.clone();
                    self.send_wire_bytes(src, &cached);
                    return;
                }
                // Ignore delayed duplicate `ClientAuth` for an already-promoted active session.
                if let Some(&cid) = self.addr_to_id.get(&src)
                    && self
                        .clients
                        .get(&cid)
                        .is_some_and(|c| c.handshake_auth_digest == auth_digest)
                {
                    return;
                }
                let now_unix = BanList::now_unix_secs();
                let now_epoch = now_unix / COOKIE_EPOCH_SECS;
                let mut auth_res = None;
                let mut last_err = CryptoError::InvalidSignature;
                for &build_hash in &self.allowed_build_hashes {
                    self.handshake_ctx.set_game_build_hash(build_hash);
                    match self.handshake_ctx.verify_client_auth(
                        src,
                        now_epoch,
                        client_random,
                        cookie_epoch,
                        cookie_mac,
                        client_eph_pub,
                        client_ed_pub,
                        client_sig,
                    ) {
                        Ok(r) => {
                            auth_res = Some(r);
                            break;
                        }
                        Err(CryptoError::InvalidCookie) => {
                            last_err = CryptoError::InvalidCookie;
                            break;
                        }
                        Err(err) => {
                            last_err = err;
                        }
                    }
                }
                let res = match auth_res {
                    Some(r) => r,
                    None => {
                        tracing::debug!(security_event = "handshake_auth_failed", %src, err = %last_err, "dropping invalid ClientAuth");
                        let _ = self.ip_guard.record_bad_packet(ip, now);
                        return;
                    }
                };

                // Cookie + Ed25519 signature verified — now check Ed25519 & IP ban list!
                if let Some(ban) = self
                    .bans
                    .is_banned(Some(res.identity_id.as_str()), ip, now_unix)
                {
                    let reason = wire_reason(format!("banned: {}", ban.reason));
                    tracing::warn!(
                        security_event = "banned_connect_rejected",
                        %src,
                        identity = %res.identity_id,
                        reason = %ban.reason,
                        "rejected banned player"
                    );
                    let reject = encode_handshake_reject(client_random, &reason);
                    self.send_wire_bytes(src, &reject);
                    return;
                }

                // Enforce whitelist-only access on verified Ed25519 identity.
                if self.config.whitelist_only && !self.is_whitelisted(res.identity_id.as_str()) {
                    const WHITELIST_REJECT_MSG: &str =
                        "This server is whitelisted. Ask an admin to add your ID.";
                    tracing::warn!(
                        security_event = "whitelist_connect_rejected",
                        %src,
                        identity = %res.identity_id,
                        "rejected non-whitelisted player"
                    );
                    let reject = encode_handshake_reject(client_random, WHITELIST_REJECT_MSG);
                    self.send_wire_bytes(src, &reject);
                    return;
                }

                // Check server capacity (unless reconnecting from same socket or holding a crash-grace slot).
                let is_existing = self.addr_to_id.contains_key(&src);
                let has_crash_grace = self
                    .queue_grace
                    .has_active_grace(res.identity_id.as_str(), now);
                if !is_existing
                    && !has_crash_grace
                    && self.total_player_count() >= usize::from(self.config.max_players)
                {
                    let reject = encode_handshake_reject(client_random, "server full");
                    self.send_wire_bytes(src, &reject);
                    return;
                }

                // Bound pending session table size.
                if self.pending_sessions.len() >= MAX_PENDING_SESSIONS
                    && !self.pending_sessions.contains_key(&src)
                    && let Some(oldest_addr) = self
                        .pending_sessions
                        .iter()
                        .min_by_key(|(_, p)| p.established_at)
                        .map(|(&k, _)| k)
                {
                    self.pending_sessions.remove(&oldest_addr);
                }

                self.send_wire_bytes(src, &res.server_hello_packet);
                self.pending_sessions.insert(
                    src,
                    PendingSession {
                        auth_digest,
                        identity_id: res.identity_id,
                        cipher: res.cipher,
                        server_hello_packet: res.server_hello_packet.to_vec(),
                        established_at: now,
                    },
                );
            }
            Lmp2Frame::Discover { nonce } => {
                let canon_ip = canonicalize_ip(ip);
                if !self.config.enable_wan_discovery && !is_local_or_lan_ip(canon_ip) {
                    return;
                }
                if !self.allow_discover(canon_ip, now) {
                    return;
                }
                let resp = encode_discover_response(
                    nonce,
                    self.config.profile,
                    self.total_player_count().min(usize::from(u16::MAX)) as u16,
                    self.config.max_players,
                    &self.config.name,
                );
                self.send_wire_bytes(src, &resp);
            }
            Lmp2Frame::ServerChallenge { .. }
            | Lmp2Frame::ServerHello { .. }
            | Lmp2Frame::HandshakeReject { .. }
            | Lmp2Frame::DiscoverResponse { .. } => {
                let _ = self.ip_guard.record_bad_packet(ip, now);
            }
        }
    }

    fn apply_client_strike_action(
        &mut self,
        client_id: PlayerId,
        reason: &str,
        action: StrikeAction,
    ) {
        let category = if reason.contains("anticheat")
            || reason.contains("teleport")
            || reason.contains("speed")
        {
            "movement"
        } else if reason.contains("state bag") {
            "spoofed_bag"
        } else if reason.contains("unowned weapon") {
            "unowned_weapon"
        } else if reason.contains("flood") {
            "flood"
        } else {
            "security"
        };
        self.fire_suspicious_action(client_id, category, reason, Instant::now());
        match action {
            StrikeAction::Allow | StrikeAction::Drop => {}
            StrikeAction::Warn => {
                tracing::warn!(security_event = "client_strike_warn", %client_id, reason, "client security warning");
            }
            StrikeAction::Kick => {
                tracing::warn!(security_event = "client_strike_kick", %client_id, reason, "kicking client for repeated violations");
                self.kick(client_id, reason);
            }
            StrikeAction::TempBan(duration) => {
                // Session/identity-only temp-ban (ip: None) so abusive clients NEVER ban innocent NAT peers!
                if let Some(identity_id) = self
                    .clients
                    .get(&client_id)
                    .map(|c| c.identity_id.as_str().to_owned())
                {
                    let now_unix = BanList::now_unix_secs();
                    self.bans.add_ban(BanEntry {
                        identity_id: Some(identity_id),
                        ip: None,
                        reason: reason.to_owned(),
                        created_unix_secs: now_unix,
                        expires_unix_secs: Some(now_unix.saturating_add(duration.as_secs())),
                    });
                    self.persist_bans();
                    self.kick(client_id, &format!("temp-banned: {reason}"));
                }
            }
        }
    }

    fn handle_pending_packet(&mut self, src: SocketAddr, pkt: Packet, now: Instant) {
        let PacketPayload::Reliable(ReliableMsg::Hello {
            protocol_version,
            nickname,
            ped_model,
        }) = pkt.payload
        else {
            return;
        };
        let Some(mut pending) = self.pending_sessions.remove(&src) else {
            return;
        };

        if !protocol_version_supported(protocol_version) {
            let mut ch = ReliableChannel::new();
            ch.on_receive_reliable(
                pkt.header.seq,
                ReliableMsg::Hello {
                    protocol_version,
                    nickname,
                    ped_model,
                },
            );
            let _ = ch.drain_ordered();
            let disc = ch.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: format!(
                        "Client outdated (protocol v{protocol_version}, server requires v{PROTOCOL_VERSION} / AmericasM v{RELEASE_VERSION}). Start AmericasM from its shortcut to update it."
                    ),
                },
                now,
            );
            self.send_encrypted_raw(src, &mut pending.cipher, &disc);
            return;
        }

        // Peek only: `finalize_client_join` consumes the hold and re-checks capacity (grace-01).
        let has_crash_grace = self
            .queue_grace
            .has_active_grace(pending.identity_id.as_str(), now);
        if self.total_player_count() >= usize::from(self.config.max_players) && !has_crash_grace {
            let mut ch = ReliableChannel::new();
            let disc = ch.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: "server full".to_owned(),
                },
                now,
            );
            self.send_encrypted_raw(src, &mut pending.cipher, &disc);
            return;
        }

        // Dispatch `playerConnecting` deferral hook before finalizing join!
        let token = self.next_connecting_token;
        self.next_connecting_token = self.next_connecting_token.wrapping_add(1).max(1);
        let identity_str = pending.identity_id.as_str().to_owned();
        let hook_nickname = if nickname.trim().is_empty() {
            format!("Connecting-{token}")
        } else {
            nickname.clone()
        };

        let _ = self.resource_mgr.dispatch_server_hook(
            "playerConnecting",
            None,
            vec![
                ScriptValue::Str(hook_nickname),
                ScriptValue::Str(identity_str),
                ScriptValue::Int(i64::try_from(token).unwrap_or(i64::MAX)),
            ],
        );
        let flush = self.resource_mgr.drain_flush();
        let mut deferred = false;
        let mut last_update: Option<String> = None;
        let mut done_action: Option<Option<String>> = None;
        let mut other_deferrals = Vec::new();
        for act in flush.deferral_actions {
            if act.token == token {
                match act.kind {
                    DeferralKind::Defer => deferred = true,
                    DeferralKind::Update(msg) => last_update = Some(msg),
                    DeferralKind::Done(reason) => done_action = Some(reason),
                }
            } else {
                other_deferrals.push(act);
            }
        }
        // Flush any logs/state bags/other deferral actions emitted during `playerConnecting`.
        for (res, msg) in flush.logs {
            tracing::info!(resource = %res, "[Lua] {msg}");
            if !self.log_buffer_fed_by_tracing {
                self.log_buffer.push("INFO", &format!("lua:{res}"), &msg);
            }
        }
        self.apply_script_state_bags(flush.dirty_state_bags);
        for (convar_key, convar_val) in flush.replicated_convars {
            for bag_key in [
                format!(
                    "{}{convar_key}",
                    americasm_scripting::CONVAR_STATE_BAG_PREFIX
                ),
                format!("convar:{convar_key}"),
            ] {
                if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                    BagTarget::Global,
                    bag_key,
                    BagValue::Str(convar_val.clone()),
                    true,
                ) {
                    self.pending_state_bag_deltas
                        .insert((delta.target, delta.key.clone()), delta);
                }
            }
        }
        self.flush_pending_state_bags(now);
        if !other_deferrals.is_empty() {
            self.process_deferral_actions(other_deferrals, now);
        }

        match done_action {
            Some(Some(reject_reason)) => {
                let mut ch = ReliableChannel::new();
                let disc = ch.queue_reliable(
                    ReliableMsg::Disconnect {
                        reason: wire_reason(reject_reason),
                    },
                    now,
                );
                self.send_encrypted_raw(src, &mut pending.cipher, &disc);
                return;
            }
            Some(None) => {
                // Explicitly accepted synchronously -> finalize join immediately!
            }
            None if deferred => {
                if self.connecting_queue.len() >= self.config.max_connecting_queue {
                    let mut ch = ReliableChannel::new();
                    let disc = ch.queue_reliable(
                        ReliableMsg::Disconnect {
                            reason: "connection queue full".to_owned(),
                        },
                        now,
                    );
                    self.send_encrypted_raw(src, &mut pending.cipher, &disc);
                    return;
                }
                // A re-handshake from the same address supersedes its parked attempt: left in
                // place, the old entry's timeout would unmap this new token's address.
                if let Some(old) = self.connecting_addr_to_token.insert(src, token) {
                    self.connecting_queue.remove(&old);
                }
                self.connecting_queue.insert(
                    token,
                    ConnectingEntry {
                        src,
                        pending,
                        hello_seq: pkt.header.seq,
                        protocol_version,
                        nickname,
                        ped_model,
                        started_at: now,
                        last_update_msg: last_update,
                    },
                );
                return;
            }
            None => {
                // No script deferred the connection -> zero-overhead immediate join!
            }
        }

        self.finalize_client_join(
            src,
            pending,
            pkt.header.seq,
            protocol_version,
            nickname,
            ped_model,
            now,
        );
    }

    fn process_deferral_actions(&mut self, actions: Vec<DeferralAction>, now: Instant) {
        for act in actions {
            match act.kind {
                DeferralKind::Defer => {}
                DeferralKind::Update(msg) => {
                    if let Some(entry) = self.connecting_queue.get_mut(&act.token) {
                        entry.last_update_msg = Some(msg);
                    }
                }
                DeferralKind::Done(None) => {
                    if let Some(entry) = self.connecting_queue.remove(&act.token) {
                        self.connecting_addr_to_token.remove(&entry.src);
                        self.finalize_client_join(
                            entry.src,
                            entry.pending,
                            entry.hello_seq,
                            entry.protocol_version,
                            entry.nickname,
                            entry.ped_model,
                            now,
                        );
                    }
                }
                DeferralKind::Done(Some(reason)) => {
                    if let Some(mut entry) = self.connecting_queue.remove(&act.token) {
                        self.connecting_addr_to_token.remove(&entry.src);
                        let mut ch = ReliableChannel::new();
                        let disc = ch.queue_reliable(
                            ReliableMsg::Disconnect {
                                reason: wire_reason(reason),
                            },
                            now,
                        );
                        self.send_encrypted_raw(entry.src, &mut entry.pending.cipher, &disc);
                    }
                }
            }
        }
    }

    fn evict_timed_out_connecting(&mut self, now: Instant) {
        if self.connecting_queue.is_empty() {
            return;
        }
        let max_age = Duration::from_millis(self.config.connecting_timeout_ms);
        let expired: Vec<u64> = self
            .connecting_queue
            .iter()
            .filter(|(_, e)| now.saturating_duration_since(e.started_at) >= max_age)
            .map(|(&tok, _)| tok)
            .collect();
        for tok in expired {
            if let Some(mut entry) = self.connecting_queue.remove(&tok) {
                self.connecting_addr_to_token.remove(&entry.src);
                let mut ch = ReliableChannel::new();
                let disc = ch.queue_reliable(
                    ReliableMsg::Disconnect {
                        reason: "connection deferral timed out".to_owned(),
                    },
                    now,
                );
                self.send_encrypted_raw(entry.src, &mut entry.pending.cipher, &disc);
            }
        }
    }

    fn fire_suspicious_action(
        &mut self,
        client_id: PlayerId,
        category: &str,
        details: &str,
        now: Instant,
    ) {
        if self.resource_mgr.catalog().running().is_empty() {
            return;
        }
        let strikes = self
            .clients
            .get(&client_id)
            .map_or(0u32, |c| c.guard.strikes());
        let _ = self.resource_mgr.dispatch_server_hook(
            "OnSuspiciousAction",
            None,
            vec![
                ScriptValue::Int(i64::from(client_id.raw())),
                ScriptValue::Str(category.to_owned()),
                ScriptValue::Str(details.to_owned()),
                ScriptValue::Int(i64::from(strikes)),
            ],
        );
        self.flush_script_outputs(now);
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_client_join(
        &mut self,
        src: SocketAddr,
        mut pending: PendingSession,
        hello_seq: u32,
        protocol_version: u8,
        nickname: String,
        ped_model: u64,
        now: Instant,
    ) {
        // Re-verify ban list and whitelist at deferral/join completion so enabling whitelist or
        // banning a player while parked in `playerConnecting` can never be bypassed (`SEC-22`).
        let now_unix = BanList::now_unix_secs();
        if let Some(ban) =
            self.bans
                .is_banned(Some(pending.identity_id.as_str()), src.ip(), now_unix)
        {
            let mut ch = ReliableChannel::new();
            let disc = ch.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: wire_reason(format!("banned: {}", ban.reason)),
                },
                now,
            );
            self.send_encrypted_raw(src, &mut pending.cipher, &disc);
            return;
        }
        let ip_str = src.ip().to_string();
        if let Some(salted_ban) = self
            .salted_bans
            .match_tokens(&[pending.identity_id.as_str(), ip_str.as_str()])
        {
            let mut ch = ReliableChannel::new();
            let disc = ch.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: wire_reason(format!("banned: {}", salted_ban.reason)),
                },
                now,
            );
            self.send_encrypted_raw(src, &mut pending.cipher, &disc);
            return;
        }
        if self.config.whitelist_only && !self.is_whitelisted(pending.identity_id.as_str()) {
            let mut ch = ReliableChannel::new();
            let disc = ch.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: "This server is whitelisted. Ask an admin to add your ID.".to_owned(),
                },
                now,
            );
            self.send_encrypted_raw(src, &mut pending.cipher, &disc);
            return;
        }

        // Evict any stale session with the same Ed25519 identity OR same UDP socket before joining
        // so fast reconnects never duplicate accounts or orphan `addr_to_id` (`P1-07`).
        let stale_ids: Vec<PlayerId> = self
            .clients
            .values()
            .filter(|c| c.identity_id == pending.identity_id || c.addr == src)
            .map(|c| c.player_id)
            .collect();
        for old_id in stale_ids {
            self.remove_client(old_id, "reconnected", now);
        }

        let has_crash_grace = self
            .queue_grace
            .consume_grace(pending.identity_id.as_str(), now);
        if self.total_player_count() >= usize::from(self.config.max_players) && !has_crash_grace {
            let mut ch = ReliableChannel::new();
            let disc = ch.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: "server full".to_owned(),
                },
                now,
            );
            self.send_encrypted_raw(src, &mut pending.cipher, &disc);
            return;
        }
        if has_crash_grace {
            tracing::info!(
                identity = %pending.identity_id,
                "honored 3-minute crash-grace slot hold on reconnect"
            );
        }

        let Some(player_id) = self.alloc_player_id() else {
            return;
        };

        let nickname = if nickname.trim().is_empty() {
            format!("Player-{player_id}")
        } else {
            nickname
        };

        let identity_id = pending.identity_id;
        let persisted_char = self
            .character_store
            .get(identity_id.as_str())
            .map(|r| r.appearance.clone());
        let effective_ped_model = persisted_char
            .as_ref()
            .filter(|a| a.ped_model != 0)
            .map_or(ped_model, |a| a.ped_model);

        let initial_bucket =
            if self.config.isolate_character_creator_bucket && persisted_char.is_none() {
                CREATOR_ROUTING_BUCKET_BASE + u32::from(player_id.raw())
            } else {
                DEFAULT_ROUTING_BUCKET
            };

        // Filter `Welcome.existing_players` strictly by `initial_bucket` so Creator-bucket joins
        // never leak bucket-0 ghost avatars (`P0-10`).
        let existing_peers: Vec<PeerInfo> = self
            .clients
            .values()
            .filter(|c| c.routing_bucket == initial_bucket)
            .map(|c| PeerInfo {
                player_id: c.player_id,
                nickname: c.nickname.clone(),
                ped_model: c.ped_model,
            })
            .chain(
                self.bots
                    .values()
                    .filter(|b| b.routing_bucket == initial_bucket)
                    .map(|b| PeerInfo {
                        player_id: b.player_id,
                        nickname: b.nickname.clone(),
                        ped_model: b.ped_model,
                    }),
            )
            .collect();

        // Advertise live running resources in `ServerInfo` (falling back to static config list, `P1-03`).
        let mut live_resources: Vec<String> = {
            let mut running: Vec<String> = self
                .resource_mgr
                .catalog()
                .running()
                .keys()
                .cloned()
                .collect();
            running.sort();
            if running.is_empty() {
                self.resources.clone()
            } else {
                running
            }
        };

        let mut welcome_peers = Vec::new();
        let mut overflow_peers = Vec::new();
        // ServerInfo is a preview. Full resource manifests follow independently.
        let mut approx_bytes = 64 + self.config.name.len();
        live_resources.truncate(MAX_RESOURCES_IN_WELCOME);
        live_resources.retain(|name| {
            let bytes = name.len() + 2;
            if name.len() > americasm_proto::MAX_STRING_LEN
                || approx_bytes + bytes > MAX_PACKET_SIZE - 64
            {
                return false;
            }
            approx_bytes += bytes;
            true
        });
        for peer in existing_peers {
            let entry_bytes = 12 + peer.nickname.len();
            if welcome_peers.len() < MAX_PEERS_IN_WELCOME
                && approx_bytes + entry_bytes <= MAX_PACKET_SIZE - 64
            {
                approx_bytes += entry_bytes;
                welcome_peers.push(peer);
            } else {
                overflow_peers.push(peer);
            }
        }

        let mut reliable = ReliableChannel::new();
        reliable.on_receive_reliable(
            hello_seq,
            ReliableMsg::Hello {
                protocol_version,
                nickname: nickname.clone(),
                ped_model,
            },
        );
        let _ = reliable.drain_ordered();

        let server_info = ServerInfo {
            name: self.config.name.clone(),
            max_players: self.config.max_players,
            tick_rate_hz: self.config.tick_rate_hz,
            server_profile: self.config.profile,
            resources: live_resources,
        };

        let welcome_pkt = reliable.queue_reliable(
            ReliableMsg::Welcome {
                player_id,
                server_info,
                existing_players: welcome_peers,
            },
            now,
        );

        let mut extra_msgs: Vec<ReliableMsg> = Vec::with_capacity(overflow_peers.len() + 16);
        for peer in overflow_peers {
            extra_msgs.push(ReliableMsg::PlayerJoin { player: peer });
        }
        // Authenticate all running client resource file BLAKE3 hashes INSIDE LMP2 AEAD right after Welcome!
        for manifest_pkt in self.build_resource_manifest_packets(None) {
            extra_msgs.push(ReliableMsg::ResourceManifest(manifest_pkt));
        }
        // Full-sync all replicated State Bags in MTU-safe `StateBagBatch` chunks so large servers
        // never overflow the client's ReplayWindow or MAX_IN_FLIGHT on join (`P1-03`).
        {
            let max_body = MAX_PACKET_SIZE.saturating_sub(PACKET_HEADER_SIZE + 2);
            let mut batch: Vec<StateBagDelta> = Vec::new();
            let mut batch_bytes = 0usize;
            for delta in self.state_bags.replicated_snapshot() {
                if owner_private_bag_owner(&delta).is_some_and(|owner| owner != player_id) {
                    continue;
                }
                if let BagTarget::Entity(nid) = delta.target
                    && ((delta.key == WORLD_PROP_META_BAG_KEY
                        && self
                            .entity_authority
                            .world_prop(nid)
                            .is_some_and(|p| p.routing_bucket != initial_bucket))
                        || (delta.key == SERVER_PED_META_BAG_KEY
                            && self
                                .entity_authority
                                .server_ped(nid)
                                .is_some_and(|p| p.routing_bucket != initial_bucket)))
                {
                    continue;
                }
                let item_bytes = estimate_state_bag_delta_wire_len(&delta);
                if !batch.is_empty()
                    && (batch.len() >= MAX_STATE_BAGS_PER_BATCH
                        || batch_bytes + item_bytes > max_body)
                {
                    let to_send = std::mem::take(&mut batch);
                    batch_bytes = 0;
                    let msg = if to_send.len() == 1 {
                        ReliableMsg::StateBagDelta(to_send.into_iter().next().unwrap())
                    } else {
                        ReliableMsg::StateBagBatch(to_send)
                    };
                    extra_msgs.push(msg);
                }
                batch_bytes += item_bytes;
                batch.push(delta);
            }
            if !batch.is_empty() {
                let msg = if batch.len() == 1 {
                    ReliableMsg::StateBagDelta(batch.into_iter().next().unwrap())
                } else {
                    ReliableMsg::StateBagBatch(batch)
                };
                extra_msgs.push(msg);
            }
        }
        extra_msgs.push(ReliableMsg::WorldEnvState(self.world_state.env().clone()));
        for door in self.world_state.doors_in_bucket(initial_bucket) {
            extra_msgs.push(ReliableMsg::DoorState(door));
        }

        if let Some(app) = &persisted_char {
            extra_msgs.push(ReliableMsg::CharacterResult(CharacterResult {
                accepted: true,
                locked: true,
                appearance: Some(app.clone()),
                reason: "loaded persisted character".to_owned(),
            }));
        }

        // Send only the first `JOIN_INITIAL_BURST_PACKETS` (48) synchronously on join so
        // 64-player servers with hundreds of state bags never overflow `ReplayWindow` (256)
        // or OS UDP receive buffers; drain the tail smoothly over subsequent ticks.
        let mut extra_packets =
            Vec::with_capacity(extra_msgs.len().min(JOIN_INITIAL_BURST_PACKETS));
        let mut pending_join_msgs = VecDeque::new();
        for (i, msg) in extra_msgs.into_iter().enumerate() {
            if i < JOIN_INITIAL_BURST_PACKETS {
                extra_packets.push(reliable.queue_reliable(msg, now));
            } else {
                pending_join_msgs.push_back(msg);
            }
        }

        let initial_state = PlayerState {
            player_id,
            ped_model: effective_ped_model,
            ..PlayerState::default()
        };

        let new_peer = PeerInfo {
            player_id,
            nickname: nickname.clone(),
            ped_model: effective_ped_model,
        };

        let guard = ClientGuard::new(&self.config.rate_limit, now);

        let session_id = pending.cipher.session_id();
        let initial_budget = if self.config.max_egress_bytes_per_sec > 0 {
            (f64::from(self.config.max_egress_bytes_per_sec) * 0.25)
                .max((MAX_WIRE_PACKET_SIZE * 2) as f64)
        } else {
            f64::INFINITY
        };
        self.clients.insert(
            player_id,
            ClientSlot {
                player_id,
                addr: src,
                identity_id: identity_id.clone(),
                nickname: nickname.clone(),
                ped_model: effective_ped_model,
                handshake_auth_digest: pending.auth_digest,
                cipher: pending.cipher,
                reliable,
                guard,
                last_heard: now,
                rtt_ms: 0,
                has_state: false,
                latest_state: initial_state,
                last_broadcast_state: None,
                last_changed_tick: self.server_tick.max(1),
                acked_snapshot_tick: 0,
                acked_bits: 0,
                has_acked_snapshot: false,
                egress_budget_bytes: initial_budget,
                egress_bytes_sent: 0,
                peer_priority: HashMap::new(),
                nat_rebind_window_start: now,
                nat_rebinds_in_window: 0,
                last_nat_rebind: None,
                pending_cross_ip_rebind: None,
                last_vehicle_update_at: HashMap::new(),
                vehicle_rx_seq: HashMap::new(),
                send_timeline: SenderTimeline::new(),
                latest_state_client_ms: 0,
                pending_vehicle_stamp: None,
                recent_seated_frames: VecDeque::new(),
                pending_join_msgs,
                last_self_death_report: None,
                seen_peers: SeenIdBitset::default(),
                seen_vehicles: SeenIdBitset::default(),
                vehicle_cursor: 0,
                routing_bucket: initial_bucket,
                rpc_bucket: TokenBucket::new(
                    MAX_RPC_REQUESTS_PER_SEC,
                    MAX_RPC_REQUESTS_PER_SEC,
                    now,
                ),
                rpc_in_flight: 0,
                negotiated_lmp3_caps: Lmp3Capabilities::NONE,
                build_info: None,
                build_info_seen: false,
                federated_identities: Vec::new(),
            },
        );
        self.addr_to_id.insert(src, player_id);
        self.session_to_id.insert(session_id, player_id);
        self.note_player(player_id, "join", "system", "", None);

        self.send_to_client_id(player_id, &welcome_pkt);
        for extra in extra_packets {
            self.send_to_client_id(player_id, &extra);
        }

        // Broadcast `PlayerJoin` strictly to peers in `initial_bucket` (`P0-10`).
        let same_bucket_peers: Vec<PlayerId> = self
            .clients
            .values()
            .filter(|c| c.player_id != player_id && c.routing_bucket == initial_bucket)
            .map(|c| c.player_id)
            .collect();
        for other_id in same_bucket_peers {
            if let Some(pkt) = self.clients.get_mut(&other_id).map(|c| {
                c.reliable.queue_reliable(
                    ReliableMsg::PlayerJoin {
                        player: new_peer.clone(),
                    },
                    now,
                )
            }) {
                self.send_to_client_id(other_id, &pkt);
            }
        }

        if let Some(app) = persisted_char {
            let bag_delta = self.state_bags.apply_authoritative(
                BagTarget::Player(player_id),
                CHARACTER_BAG_KEY,
                BagValue::Str(app.to_state_bag_json()),
                true,
            );
            self.broadcast_reliable(ReliableMsg::StateBagDelta(bag_delta), None, now);
        }
        let cta_str = identity_id.as_str().to_owned();
        let created_account = self.economy.get(&cta_str).is_none();
        let acc_snapshot = self.economy.ensure_account(&cta_str).clone();
        self.economy_bridge.register_player(player_id, acc_snapshot);
        if created_account {
            self.persist_economy(&cta_str);
        }
        self.sync_player_economy_bag(player_id, &cta_str, now);

        // FiveM-style `playerJoining`: refresh the script snapshot first so GetPlayers,
        // GetPlayerIdentifier and friends already see the new player inside the handlers.
        self.sync_script_snapshot();
        self.resource_mgr
            .dispatch_player_joining(player_id, &nickname);
        self.flush_script_outputs(now);

        tracing::info!(
            %player_id,
            %nickname,
            identity = %identity_id,
            %src,
            players = self.total_player_count(),
            max_players = self.config.max_players,
            "player joined (LMP2 AEAD authenticated)"
        );
    }

    /// Consumes a packet whose message tag this build does not know (sent by a newer client).
    ///
    /// The header ACK still counts, and a reliable sequence is acknowledged and skipped so the
    /// client's later messages on that lane are not stuck behind it.
    fn handle_client_skipped_packet(
        &mut self,
        client_id: PlayerId,
        skipped: SkippedPacket,
        now: Instant,
    ) {
        let header = skipped.header;
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        client.last_heard = now;
        let _ =
            client
                .reliable
                .process_ack_for_flags(header.flags, header.ack, header.ack_bits, now);
        tracing::debug!(
            %client_id,
            tag = skipped.tag,
            reliable = skipped.reliable,
            "skipping message tag unknown to this build"
        );
        if !skipped.reliable {
            return;
        }
        let lane = ReliableLane::from_flag_bits(header.flags);
        client.reliable.on_receive_skipped_on_lane(lane, header.seq);
        client
            .reliable
            .drain_ordered_into(&mut self.scratch_ordered_msgs);
        let mut ordered = std::mem::take(&mut self.scratch_ordered_msgs);
        for msg in ordered.drain(..) {
            self.handle_client_reliable(client_id, msg, now);
            if !self.clients.contains_key(&client_id) {
                break;
            }
        }
        ordered.clear();
        self.scratch_ordered_msgs = ordered;
    }

    fn handle_client_packet(&mut self, client_id: PlayerId, pkt: Packet, now: Instant) {
        let mut immediate_reply: Option<Packet> = None;
        let has_reliable = {
            let Some(client) = self.clients.get_mut(&client_id) else {
                return;
            };
            client.last_heard = now;
            if let Some(rtt) = client.reliable.process_ack_for_flags(
                pkt.header.flags,
                pkt.header.ack,
                pkt.header.ack_bits,
                now,
            ) {
                let sample = rtt.as_millis().min(u128::from(u32::MAX)) as u32;
                client.rtt_ms = if client.rtt_ms == 0 {
                    sample
                } else {
                    (client.rtt_ms.saturating_mul(3).saturating_add(sample)) / 4
                };
            }

            match pkt.payload {
                PacketPayload::Reliable(msg) => {
                    let lane = ReliableLane::from_flag_bits(pkt.header.flags);
                    client
                        .reliable
                        .on_receive_reliable_on_lane(lane, pkt.header.seq, msg);
                    client
                        .reliable
                        .drain_ordered_into(&mut self.scratch_ordered_msgs);
                    !self.scratch_ordered_msgs.is_empty()
                }
                PacketPayload::Unreliable(UnreliableMsg::LocalState(state)) => {
                    self.handle_local_state(client_id, state, now);
                    return;
                }
                PacketPayload::Unreliable(UnreliableMsg::LocalStateAcked {
                    state,
                    acked_snapshot_tick,
                    ack_bits,
                }) => {
                    // A tick the server has not sent yet would pin the baseline in the future
                    // (later real acks are then never newer), so every peer stays "dirty".
                    if !snapshot_ack_plausible(acked_snapshot_tick, self.server_tick) {
                        self.handle_local_state(client_id, state, now);
                        return;
                    }
                    client.has_acked_snapshot = true;
                    if acked_snapshot_tick > client.acked_snapshot_tick {
                        client.acked_snapshot_tick = acked_snapshot_tick;
                        client.acked_bits = ack_bits;
                    } else if acked_snapshot_tick == client.acked_snapshot_tick {
                        client.acked_bits |= ack_bits;
                    }
                    self.handle_local_state(client_id, state, now);
                    return;
                }
                PacketPayload::Unreliable(UnreliableMsg::LocalVehicleState(state)) => {
                    self.handle_local_vehicle_state(client_id, state, pkt.header.seq, now);
                    return;
                }
                PacketPayload::Unreliable(UnreliableMsg::VoiceFrame(frame)) => {
                    self.handle_voice_frame(client_id, frame, now);
                    return;
                }
                PacketPayload::Unreliable(UnreliableMsg::Keepalive {
                    nonce,
                    client_time_ms,
                }) => {
                    let server_time_ms =
                        now.saturating_duration_since(self.started_at).as_millis() as u32;
                    let ack_pkt = client
                        .reliable
                        .build_unreliable(UnreliableMsg::KeepaliveAck {
                            nonce,
                            client_time_ms,
                            server_time_ms,
                        });
                    immediate_reply = Some(ack_pkt);
                    false
                }
                PacketPayload::Unreliable(
                    UnreliableMsg::StateSnapshot { .. }
                    | UnreliableMsg::VehicleSnapshot { .. }
                    | UnreliableMsg::KeepaliveAck { .. },
                )
                | PacketPayload::AckOnly => {
                    return;
                }
            }
        };

        if let Some(reply_pkt) = immediate_reply {
            self.send_to_client_id(client_id, &reply_pkt);
            return;
        }

        if has_reliable {
            let mut ordered = std::mem::take(&mut self.scratch_ordered_msgs);
            for msg in ordered.drain(..) {
                self.handle_client_reliable(client_id, msg, now);
                if !self.clients.contains_key(&client_id) {
                    break;
                }
            }
            ordered.clear();
            self.scratch_ordered_msgs = ordered;
        }
    }

    fn handle_local_state(&mut self, client_id: PlayerId, mut state: PlayerState, now: Instant) {
        // Also with the anticheat off: NaN/inf must never reach grids, history or peers.
        if !player_state_finite(&state) {
            return;
        }
        // Reordered/duplicate UDP state must not roll back seat/vehicle/lag-comp.
        if let Some(c) = self.clients.get(&client_id)
            && c.has_state
            && state.seq != 0
            && c.latest_state.seq != 0
            && (state.seq.wrapping_sub(c.latest_state.seq) as i32) <= 0
        {
            return;
        }
        // A ragdoll or crash can hand the game an absurd velocity for a frame. Velocity only
        // feeds the peers' extrapolation, so cap it rather than refuse the whole state.
        {
            let v = state.vel;
            let speed = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            let cap = crate::security::MAX_VEHICLE_SPEED_MPS;
            if !speed.is_finite() {
                state.vel = [0.0; 3];
            } else if speed > cap {
                let k = cap / speed;
                state.vel = [v[0] * k, v[1] * k, v[2] * k];
            }
        }
        // Staff noclip (americasm-admin-menu sets the server-owned `admin:noclip` bag): free
        // flight is allowed, so keep both movement checks re-anchored on every packet.
        if matches!(
            self.state_bags
                .get(BagTarget::Player(client_id), "admin:noclip"),
            Some(BagValue::Bool(true))
        ) {
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.guard.grant_teleport_grace(now + Duration::from_secs(2));
            }
            self.anticheat_v2.grant_teleport_grace(
                client_id,
                state.pos,
                now,
                DEFAULT_TELEPORT_GRACE,
            );
        }
        let enable_anticheat = self.config.enable_anticheat;
        let character_store = &self.character_store;
        let client_bucket = self
            .clients
            .get(&client_id)
            .map_or(DEFAULT_ROUTING_BUCKET, |c| c.routing_bucket);
        // The Character Creator moves a player without a finished character to the Creator stage
        // and back. Accept exactly those moves: onto the stage, or off it.
        if let Some(c) = self.clients.get(&client_id)
            && (americasm_proto::on_creator_stage(state.pos)
                || c.guard
                    .last_accepted_pos()
                    .is_some_and(americasm_proto::on_creator_stage))
            && !self
                .character_store
                .get(c.identity_id.as_str())
                .is_some_and(|r| r.locked)
        {
            if let Some(c) = self.clients.get_mut(&client_id) {
                c.guard.grant_teleport_grace(now + Duration::from_secs(5));
                c.guard.reset_accepted_pos(state.pos, now);
            }
            self.anticheat_v2.grant_teleport_grace(
                client_id,
                state.pos,
                now,
                DEFAULT_TELEPORT_GRACE,
            );
        }

        // Resolve authoritative vehicle/passenger status EXCLUSIVELY from server-tracked
        // `entity_authority.player_seat(client_id)` in matching routing bucket (NEVER fall back
        // to untrusted client-reported `state.seat_idx`/`state.veh_net_id` — `SEC-02`).
        let authoritative_seat = self
            .entity_authority
            .player_seat(client_id)
            .filter(|&(vid, _)| self.entity_authority.bucket_of(vid) == client_bucket);
        let server_in_veh = authoritative_seat.is_some();
        let tracked_vehicle_pos: Option<[f32; 3]> = authoritative_seat
            .filter(|&(_, seat)| seat > 0)
            .and_then(|(vid, _)| {
                self.entity_authority
                    .vehicle(vid)
                    .map(|v| v.pos)
                    .or_else(|| {
                        self.entity_authority
                            .seat_occupant(vid, 0)
                            .and_then(|drv| self.clients.get(&drv))
                            .filter(|c| c.has_state && c.routing_bucket == client_bucket)
                            .map(|c| c.latest_state.pos)
                    })
                    .or_else(|| {
                        self.vehicles
                            .get(&vid)
                            .and_then(|rec| self.clients.get(&rec.owner))
                            .filter(|c| c.has_state && c.routing_bucket == client_bucket)
                            .map(|c| c.latest_state.pos)
                    })
            });

        // Single lookup for anticheat validation + locked character model check (0 String clones on happy path!).
        let locked_model_or_err = {
            let Some(client) = self.clients.get_mut(&client_id) else {
                return;
            };
            if enable_anticheat
                && let Err(violation) = client.guard.validate_state_authoritative(
                    client_id,
                    &state,
                    server_in_veh,
                    tracked_vehicle_pos,
                    now,
                )
            {
                if violation == AnticheatViolation::PendingSnapBack {
                    // Drop stale in-flight UDP packet without mutating state or piling up strikes.
                    return;
                }
                // A fall through the world (ground not streamed in yet) is no cheat: no strike,
                // and back to the last ground, not to a spot further down the fall. Putting a
                // player back into the void and striking each time kicked one (12:59Z).
                let fell = matches!(
                    violation,
                    AnticheatViolation::OutOfWorldBounds { pos } if fell_out_of_world(pos)
                );
                // Movement is never a strike: the packet is dropped and the player snapped back.
                // Only a client that ignores several snap-backs in a row is kicked; malformed
                // values (NaN, a wrong player id) are just dropped.
                let action = match violation {
                    _ if fell => StrikeAction::Drop,
                    AnticheatViolation::ImpossibleSpeed { .. }
                    | AnticheatViolation::OutOfWorldBounds { .. } => {
                        client.guard.movement_verdict()
                    }
                    _ => StrikeAction::Drop,
                };
                let snap_back = if fell {
                    client
                        .guard
                        .last_grounded_pos()
                        .map(|pos| (pos, client.latest_state.heading, state.pos))
                } else if matches!(
                    violation,
                    AnticheatViolation::ImpossibleSpeed { .. }
                        | AnticheatViolation::OutOfWorldBounds { .. }
                ) {
                    client
                        .guard
                        .last_accepted_pos()
                        .or_else(|| client.has_state.then_some(client.latest_state.pos))
                        .map(|pos| (pos, client.latest_state.heading, state.pos))
                } else {
                    None
                };
                Err((violation, action, client.identity_id.clone(), snap_back))
            } else {
                let locked = character_store
                    .get(client.identity_id.as_str())
                    .filter(|rec| rec.locked && rec.appearance.ped_model != 0)
                    .map(|rec| rec.appearance.ped_model);
                Ok(locked)
            }
        };

        let locked_model = match locked_model_or_err {
            Ok(m) => m,
            Err((violation, action, identity, snap_back)) => {
                tracing::warn!(
                    security_event = "anticheat_violation",
                    %client_id,
                    %identity,
                    ?violation,
                    "rejected invalid PlayerState"
                );
                if let Some((snap_pos, heading, rejected_pos)) = snap_back
                    && let Some(c) = self.clients.get_mut(&client_id)
                {
                    // Set a BOUNDED snap-back target (accepts ONLY packets within 12 m of
                    // `snap_pos`, drops 1-RTT in-flight packets near `rejected_pos`, and rejects
                    // arbitrary new teleport targets immediately!).
                    c.guard.set_snap_back_target_with_origin(
                        snap_pos,
                        Some(rejected_pos),
                        now,
                        now + crate::security::SNAP_BACK_WINDOW,
                    );
                    c.guard.reset_accepted_pos(snap_pos, now);
                    self.anticheat_v2.grant_teleport_grace(
                        client_id,
                        snap_pos,
                        now,
                        DEFAULT_TELEPORT_GRACE,
                    );
                    let _ = self.queue_client_reliable(
                        client_id,
                        ReliableLane::Events,
                        ReliableMsg::ForceTeleport(ForceTeleport {
                            pos: snap_pos,
                            heading,
                            reason: "anticheat snap-back".to_owned(),
                        }),
                        now,
                    );
                }
                let reason = if action == StrikeAction::Kick {
                    "Kicked by the anticheat: the server corrected your position several times \
                     and your game did not follow (movement)"
                } else {
                    "anticheat movement correction"
                };
                self.apply_client_strike_action(client_id, reason, action);
                return;
            }
        };

        state.player_id = client_id;
        if let Some(m) = locked_model {
            state.ped_model = m;
        }
        // wsync-03: with the server economy on, relay only a weapon this player owns, so peers
        // never equip an arbitrary weapon hash on this player's avatar.
        if self.config.disable_sp_economy {
            state.weapon_hash = relayed_weapon_hash(state.weapon_hash, |hash| {
                self.clients
                    .get(&client_id)
                    .is_some_and(|c| self.economy.owns_weapon(c.identity_id.as_str(), hash))
            });
        }

        // Record anonymized movement frame into .ampcap ring buffer (always when pcap active or AC v2 enabled).
        {
            let ts_us = now
                .saturating_duration_since(self.started_at)
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
            // Same 31-byte layout as `americasm-pcap`'s TransformSample (server_time_us, pos,
            // vel_q16, quat_40); the old 18-byte frame made `americasm-pcap replay` reject every
            // capture the server wrote.
            let mut frame = Vec::with_capacity(31);
            frame.extend_from_slice(&ts_us.to_le_bytes());
            frame.extend_from_slice(&state.pos[0].to_le_bytes());
            frame.extend_from_slice(&state.pos[1].to_le_bytes());
            frame.extend_from_slice(&state.pos[2].to_le_bytes());
            let qv = pack_vel_16(state.vel).unwrap_or([0, 0, 0]);
            frame.extend_from_slice(&qv[0].to_le_bytes());
            frame.extend_from_slice(&qv[1].to_le_bytes());
            frame.extend_from_slice(&qv[2].to_le_bytes());
            let half = if state.heading.is_finite() {
                state.heading * 0.5
            } else {
                0.0
            };
            frame.extend_from_slice(&americasm_proto::pack_quat_40([
                0.0,
                0.0,
                half.sin(),
                half.cos(),
            ]));
            self.pcap_recorder
                .push_frame(ts_us, self.server_tick, client_id, 0, 1, frame);
        }

        // V3 Anti-Cheat v2 live movement envelope validation (default safe Warn/Log mode).
        if self.config.anticheat.enabled {
            let rtt_ms = self.clients.get(&client_id).map_or(0, |c| c.rtt_ms);
            // Strictly server-authoritative mode & ragdoll state (NEVER trust client seat_idx or DEAD flag!).
            // A seat change only switches the envelope after SEAT_ENVELOPE_GRACE (ac2-02).
            // A seat the server tracks, else a vehicle the client reports (a taxi or bus driven
            // by the game, which the server never tracks): riding one must not be judged as
            // running. Claiming a vehicle only buys the vehicle envelope, after the seat grace.
            let claimed_vehicle = (state.veh_model != 0).then(|| {
                if state.veh_net_id.is_valid() {
                    state.veh_net_id
                } else {
                    NetEntityId(u32::MAX)
                }
            });
            let tracked_seat = authoritative_seat.map(|(vid, _)| vid);
            let mut mode = self.anticheat_v2.movement_mode_for_seat(
                client_id,
                tracked_seat.or(claimed_vehicle),
                now,
            );
            // The seat grace guards server-tracked seats against seat toggling; a claimed
            // vehicle is unverified either way, so it gets the vehicle envelope at once (a
            // taxi already moving when the game reports the seat).
            if tracked_seat.is_none() && claimed_vehicle.is_some() {
                mode = crate::anticheat::MovementMode::GroundVehicle;
            }
            let is_ragdoll = self.lag_comp.is_dead(client_id);
            if let Err(finding) = self
                .anticheat_v2
                .validate_movement(client_id, state.pos, mode, rtt_ms, is_ragdoll, now)
            {
                let should_drop = self.record_anticheat_finding(finding, now);
                if should_drop {
                    return;
                }
            }

            // Live godmode discrepancy check against server-authoritative damage & reported health/alive state.
            let observed_hp = match self
                .state_bags
                .get(BagTarget::Player(client_id), "player:health")
            {
                Some(BagValue::Int(h)) => (*h).clamp(0, i64::from(u16::MAX)) as u16,
                Some(BagValue::Float(h)) if h.is_finite() => {
                    h.round().clamp(0.0, f64::from(u16::MAX)) as u16
                }
                _ => {
                    if self.lag_comp.is_dead(client_id) && (state.flags & player_flags::DEAD) == 0 {
                        200
                    } else if (state.flags & player_flags::DEAD) != 0 {
                        0
                    } else {
                        self.lag_comp
                            .health(client_id)
                            .round()
                            .clamp(0.0, f32::from(u16::MAX)) as u16
                    }
                }
            };
            if let Err(finding) = self
                .anticheat_v2
                .report_observed_health(client_id, observed_hp)
            {
                let should_drop = self.record_anticheat_finding(finding, now);
                if should_drop {
                    return;
                }
            }
        }

        // Authoritative vehicle NetEntityId allocation, exclusive seat locking (bucket + 15 m
        // proximity checked), & driver handoff.
        let seat_check_pos = state.pos;
        if state.seat_idx == 0 && (state.veh_model != 0 || state.veh_net_id.is_valid()) {
            let existing_tracked = state.veh_net_id.is_valid()
                && (self.entity_authority.vehicle(state.veh_net_id).is_some()
                    || self
                        .entity_authority
                        .seat_occupant(state.veh_net_id, 0)
                        .is_some());
            if existing_tracked {
                let claim = if self.vehicle_seat_locked_out(client_id, state.veh_net_id) {
                    Err(PlayerId::NONE)
                } else {
                    self.entity_authority.try_reserve_seat_checked(
                        client_id,
                        client_bucket,
                        seat_check_pos,
                        state.veh_net_id,
                        0,
                    )
                };
                match claim {
                    Ok(maybe_transfer) => {
                        if let Some(transfer) = maybe_transfer {
                            if self.owner_vehicle.get(&transfer.old_owner) == Some(&transfer.net_id)
                            {
                                self.owner_vehicle.remove(&transfer.old_owner);
                            }
                            self.owner_vehicle.insert(client_id, transfer.net_id);
                            self.broadcast_reliable_in_bucket(
                                client_bucket,
                                ReliableMsg::OwnershipTransfer(transfer),
                                None,
                                now,
                            );
                        } else {
                            self.owner_vehicle.insert(client_id, state.veh_net_id);
                        }
                    }
                    Err(existing_driver) => {
                        tracing::warn!(
                            security_event = "seat_collision_rejected",
                            %client_id,
                            net_id = state.veh_net_id.0,
                            seat_idx = 0,
                            %existing_driver,
                            "rejected invalid/cross-bucket/distant/duplicate driver seat claim"
                        );
                        state.seat_idx = -1;
                        state.veh_net_id = NetEntityId::NONE;
                        state.veh_model = 0;
                    }
                }
            } else if state.veh_model != 0 {
                let net_id = self.ensure_owner_vehicle(client_id, state.veh_model);
                state.veh_net_id = net_id;
                // Checked: a seat (and with it the vehicle envelope) only for a vehicle the server
                // tracks, in this bucket, near the player. The legacy fallback id gets no seat.
                let _ = self.entity_authority.try_reserve_seat_checked(
                    client_id,
                    client_bucket,
                    seat_check_pos,
                    net_id,
                    0,
                );
            }
        } else if state.seat_idx > 0 && state.veh_net_id.is_valid() {
            let claim = if self.vehicle_seat_locked_out(client_id, state.veh_net_id) {
                Err(PlayerId::NONE)
            } else {
                self.entity_authority.try_reserve_seat_checked(
                    client_id,
                    client_bucket,
                    seat_check_pos,
                    state.veh_net_id,
                    state.seat_idx,
                )
            };
            if let Err(existing_occupant) = claim {
                tracing::warn!(
                    security_event = "seat_collision_rejected",
                    %client_id,
                    net_id = state.veh_net_id.0,
                    seat_idx = state.seat_idx,
                    %existing_occupant,
                    "rejected invalid/cross-bucket/distant/duplicate passenger seat claim"
                );
                state.seat_idx = -1;
                state.veh_net_id = NetEntityId::NONE;
                state.veh_model = 0;
            }
        } else if state.seat_idx < 0 || (state.veh_model == 0 && !state.veh_net_id.is_valid()) {
            let prev_seat_veh =
                if self.config.onesync_population_mode == OneSyncPopulationMode::Infinity {
                    self.entity_authority
                        .player_seat(client_id)
                        .map(|(net_id, _)| net_id)
                } else {
                    None
                };
            if let Some(prev_veh_id) = prev_seat_veh {
                let candidates: Vec<(PlayerId, [f32; 3], u32)> = self
                    .clients
                    .values()
                    .filter(|c| c.has_state)
                    .map(|c| (c.player_id, c.latest_state.pos, c.routing_bucket))
                    .collect();
                if let Some(transfer) = self.entity_authority.handoff_on_vehicle_exit(
                    client_id,
                    prev_veh_id,
                    &candidates,
                ) {
                    self.onesync_epoch_migrations_total =
                        self.onesync_epoch_migrations_total.saturating_add(1);
                    let bucket = self.entity_authority.bucket_of(transfer.net_id);
                    self.broadcast_reliable_in_bucket(
                        bucket,
                        ReliableMsg::OwnershipTransfer(OwnershipTransfer {
                            net_id: transfer.net_id,
                            old_owner: transfer.old_owner,
                            new_owner: transfer.new_owner,
                            reason: transfer.reason,
                        }),
                        None,
                        now,
                    );
                }
            } else {
                let _ = self.entity_authority.release_player_seat(client_id);
            }
            self.park_owner_vehicle(client_id);
            state.veh_net_id = NetEntityId::NONE;
        }

        let pos = state.pos;
        let server_ms = self.elapsed_ms_u64(now);
        let mut exact_vehicle_stamp: Option<(NetEntityId, u64)> = None;
        if let Some(client) = self.clients.get_mut(&client_id) {
            if state.ped_model != 0 {
                client.ped_model = state.ped_model;
            }
            let client_ms = u64::from(state.tick_ms);
            if client_ms != 0 {
                client.send_timeline.observe(client_ms, server_ms);
                if state.seat_idx >= 0 || state.veh_net_id.is_valid() {
                    if let Some((vid, veh_pos, at)) = client.pending_vehicle_stamp
                        && now.saturating_duration_since(at) <= VEHICLE_STAMP_PAIR_WINDOW
                        && same_vehicle_frame(veh_pos, state.veh_pos)
                    {
                        exact_vehicle_stamp = Some((vid, client_ms));
                        client.pending_vehicle_stamp = None;
                    }
                    if client.recent_seated_frames.len() >= VEHICLE_STAMP_RECENT_FRAMES {
                        client.recent_seated_frames.pop_front();
                    }
                    client
                        .recent_seated_frames
                        .push_back((client_ms, state.veh_pos, now));
                } else {
                    client.recent_seated_frames.clear();
                }
            }
            client.latest_state_client_ms = client_ms;
            client.has_state = true;
            client.latest_state = state;
        }
        if let Some((vid, client_ms)) = exact_vehicle_stamp
            && let Some(stamp) = self.vehicle_relay_stamps.get_mut(&vid)
            && stamp.0 == client_id
        {
            stamp.1 = client_ms;
        }
        let now_ms = self.elapsed_ms_u32(now);
        self.lag_comp.record_sample(client_id, now_ms, pos);
    }

    /// `veh:locked` when a script set it, otherwise the server-held `LOCKED` flag.
    fn vehicle_is_locked(&self, net_id: NetEntityId) -> bool {
        match self.state_bags.get(BagTarget::Entity(net_id), "veh:locked") {
            Some(BagValue::Bool(locked)) => *locked,
            _ => self
                .entity_authority
                .vehicle(net_id)
                .is_some_and(|v| v.flags & vehicle_flags::LOCKED != 0),
        }
    }

    /// True when `client_id`'s identity equals the vehicle's recorded `veh:owner_identity`.
    fn is_vehicle_owner_identity(&self, client_id: PlayerId, net_id: NetEntityId) -> bool {
        match (
            self.state_bags
                .get(BagTarget::Entity(net_id), "veh:owner_identity"),
            self.clients.get(&client_id),
        ) {
            (Some(BagValue::Str(owner)), Some(c)) => {
                !owner.is_empty() && owner.as_str() == c.identity_id.as_str()
            }
            _ => false,
        }
    }

    /// A locked vehicle only seats its owner identity (and players already seated in it).
    fn vehicle_seat_locked_out(&self, client_id: PlayerId, net_id: NetEntityId) -> bool {
        self.entity_authority
            .player_seat(client_id)
            .is_none_or(|(vid, _)| vid != net_id)
            && self.vehicle_is_locked(net_id)
            && !self.is_vehicle_owner_identity(client_id, net_id)
    }

    fn handle_local_vehicle_state(
        &mut self,
        client_id: PlayerId,
        mut state: VehicleState,
        pkt_seq: u32,
        now: Instant,
    ) {
        // Non-finite values are dropped even with the anticheat off: they must never reach the
        // entity tables, interest buckets or peers.
        if !vehicle_state_finite(&state) {
            return;
        }
        if self.config.enable_anticheat
            && (state.pos[0].abs() > MAX_WORLD_XY
                || state.pos[1].abs() > MAX_WORLD_XY
                || state.pos[2] < MIN_WORLD_Z
                || state.pos[2] > MAX_WORLD_Z)
        {
            return;
        }
        if pkt_seq != 0
            && state.net_id.is_valid()
            && self
                .clients
                .get(&client_id)
                .and_then(|c| c.vehicle_rx_seq.get(&state.net_id))
                .is_some_and(|&last| seq_is_stale(last, pkt_seq))
        {
            return;
        }
        // Handle OneSync zone population-owner ambient street vehicle promotion (unowned `PlayerId::NONE`
        // so any player can walk up, enter, and drive it without consuming per-player vehicle quota!).
        if !state.net_id.is_valid() && (state.flags & VEHICLE_FLAG_AMBIENT_PROMOTE) != 0 {
            let is_pop_owner = matches!(
                self.state_bags
                    .get(BagTarget::Player(client_id), "world:pop_owner"),
                Some(BagValue::Bool(true))
            );
            if !is_pop_owner {
                return;
            }
            // Promotions are rate limited per client and must lie inside the population owner's
            // own zone (its server-known position), never anywhere on the map.
            let Some(c) = self.clients.get_mut(&client_id) else {
                return;
            };
            if !c.guard.allow_ambient_promote(now) {
                return;
            }
            let (sender_bucket, sender_pos) =
                (c.routing_bucket, c.has_state.then_some(c.latest_state.pos));
            let near_sender = sender_pos.is_some_and(|p| {
                let d_sq = (p[0] - state.pos[0]).powi(2)
                    + (p[1] - state.pos[1]).powi(2)
                    + (p[2] - state.pos[2]).powi(2);
                d_sq <= ONESYNC_ZONE_RADIUS_M * ONESYNC_ZONE_RADIUS_M
            });
            if !near_sender {
                return;
            }
            if let Some(net_id) = self.entity_authority.promote_ambient_vehicle(
                sender_bucket,
                state,
                &mut self.next_vehicle_id,
            ) {
                // Ambient street traffic is not a parked car: keep it out of the DB (onesync-01).
                self.ephemeral_vehicles.insert(net_id);
            }
            return;
        }

        // Vehicle locks are enforced server-side: a player whose identity is not the recorded
        // `veh:owner_identity` can neither adopt a locked vehicle nor set/clear its LOCKED flag.
        if let Some(existing_owner) = self.entity_authority.owner_of(state.net_id)
            && !self.is_vehicle_owner_identity(client_id, state.net_id)
        {
            let locked = self.vehicle_is_locked(state.net_id);
            if locked
                && existing_owner != client_id
                && self.entity_authority.seat_occupant(state.net_id, 0) != Some(client_id)
            {
                return;
            }
            state.flags &= !vehicle_flags::LOCKED;
            if locked {
                state.flags |= vehicle_flags::LOCKED;
            }
        }

        // Rate-limit NEW vehicle entity registrations to prevent entity-table DoS floods.
        let is_new_spawn =
            !state.net_id.is_valid() || self.entity_authority.vehicle(state.net_id).is_none();
        if is_new_spawn {
            let policy = self.config.rate_limit;
            let action = match self.clients.get_mut(&client_id) {
                Some(c) => c.guard.allow_event(&policy, now),
                None => return,
            };
            if action != StrikeAction::Allow {
                tracing::warn!(
                    security_event = "vehicle_spawn_rate_limit",
                    %client_id,
                    "rate limited new vehicle entity registration"
                );
                self.apply_client_strike_action(client_id, "vehicle spawn flood", action);
                return;
            }
            // Cancellable server anti-cheat hook: `OnEntityCreating(src, entityType, modelHash, x, y, z)`.
            if !self.resource_mgr.catalog().running().is_empty() {
                let canceled = self
                    .resource_mgr
                    .dispatch_server_hook(
                        "OnEntityCreating",
                        None,
                        vec![
                            ScriptValue::Int(i64::from(client_id.raw())),
                            ScriptValue::Str("vehicle".to_owned()),
                            ScriptValue::Int(state.model as i64),
                            ScriptValue::Float(f64::from(state.pos[0])),
                            ScriptValue::Float(f64::from(state.pos[1])),
                            ScriptValue::Float(f64::from(state.pos[2])),
                        ],
                    )
                    .unwrap_or(false);
                self.flush_script_outputs(now);
                if canceled {
                    tracing::info!(
                        security_event = "entity_creating_canceled",
                        %client_id,
                        model_hash = format_args!("0x{:x}", state.model),
                        "blocked new vehicle spawn via OnEntityCreating CancelEvent()"
                    );
                    return;
                }
            }
        }
        let req_net_id = state.net_id;
        let rejected_pos = state.pos;
        let (sender_bucket, sender_pos, dt_s) = match self.clients.get(&client_id) {
            Some(c) => {
                let dt = if req_net_id.is_valid() {
                    c.last_vehicle_update_at
                        .get(&req_net_id)
                        .map_or(1.0, |prev| {
                            now.saturating_duration_since(*prev).as_secs_f32()
                        })
                } else {
                    1.0
                };
                (
                    c.routing_bucket,
                    c.has_state.then_some(c.latest_state.pos),
                    dt,
                )
            }
            None => return,
        };
        let (update_pos, update_vel) = (state.pos, state.vel);
        // With anticheat off only the seated driver keeps the unchecked fast path. Adopting an
        // existing vehicle (or moving one obtained through a distance-migration claim) always
        // gets the proximity, quota and teleport checks.
        let res = if self.config.enable_anticheat
            || (self.entity_authority.vehicle(state.net_id).is_some()
                && self.entity_authority.seat_occupant(state.net_id, 0) != Some(client_id))
        {
            self.entity_authority.register_or_update_checked(
                client_id,
                sender_bucket,
                sender_pos,
                state,
                dt_s,
                &mut self.next_vehicle_id,
            )
        } else {
            self.entity_authority.register_or_update_in_bucket(
                client_id,
                sender_bucket,
                state,
                &mut self.next_vehicle_id,
            )
        };
        match res {
            Ok((net_id, created)) => {
                self.world_vehicles_dirty = true;
                {
                    let authority = &self.entity_authority;
                    if let Some(c) = self.clients.get_mut(&client_id) {
                        // Stamp the car with the `tick_ms` of the LocalState from the same frame
                        // (matched on position, whichever datagram came first). Until that
                        // arrives, estimate it from how far the car moved since the driver's
                        // newest LocalState; the arrival time on the driver's clock is the last
                        // resort, as it runs late by this packet's share of the uplink jitter.
                        let fresh = |at: &Instant| {
                            now.saturating_duration_since(*at) <= VEHICLE_STAMP_PAIR_WINDOW
                        };
                        let exact =
                            c.recent_seated_frames.iter().rev().find(|(_, pos, at)| {
                                fresh(at) && same_vehicle_frame(*pos, update_pos)
                            });
                        if let Some(&(client_ms, _, _)) = exact {
                            self.vehicle_relay_stamps
                                .insert(net_id, (client_id, client_ms.max(1)));
                            c.pending_vehicle_stamp = None;
                        } else {
                            let by_motion = c
                                .recent_seated_frames
                                .back()
                                .filter(|(_, _, at)| fresh(at))
                                .and_then(|&(client_ms, pos, _)| {
                                    stamp_from_motion(client_ms, pos, update_pos, update_vel)
                                });
                            let server_ms =
                                now.saturating_duration_since(self.started_at).as_millis() as u64;
                            let by_arrival = || {
                                c.send_timeline
                                    .receiver_to_sender_ms(server_ms)
                                    .map(|ms| ms.max(1) as u64)
                            };
                            if let Some(client_ms) = by_motion.or_else(by_arrival) {
                                self.vehicle_relay_stamps
                                    .insert(net_id, (client_id, client_ms.max(1)));
                                c.pending_vehicle_stamp = Some((net_id, update_pos, now));
                            }
                        }
                        c.last_vehicle_update_at.insert(net_id, now);
                        if c.last_vehicle_update_at.len() > 16 {
                            c.last_vehicle_update_at
                                .retain(|id, _| authority.owner_of(*id) == Some(client_id));
                        }
                        if pkt_seq != 0 {
                            c.vehicle_rx_seq.insert(net_id, pkt_seq);
                            if c.vehicle_rx_seq.len() > 16 {
                                c.vehicle_rx_seq
                                    .retain(|id, _| authority.owner_of(*id) == Some(client_id));
                            }
                        }
                    }
                }
                if created {
                    if self.config.anticheat.enabled
                        && let Err(finding) = self.anticheat_v2.check_entity_spawn(client_id, now)
                    {
                        let _ = self.record_anticheat_finding(finding, now);
                    }
                    self.broadcast_reliable_in_bucket(
                        sender_bucket,
                        ReliableMsg::OwnershipTransfer(OwnershipTransfer {
                            net_id,
                            old_owner: PlayerId::NONE,
                            new_owner: client_id,
                            reason: "entity_created".to_owned(),
                        }),
                        None,
                        now,
                    );
                }
            }
            Err(VehicleAuthError::NotOwner(actual_owner)) => {
                tracing::debug!(
                    %client_id,
                    %actual_owner,
                    "dropped LocalVehicleState from non-owner"
                );
            }
            Err(VehicleAuthError::CapacityReached) => {
                tracing::warn!(
                    security_event = "vehicle_capacity_cap",
                    %client_id,
                    "rejected LocalVehicleState: MAX_AUTHORITATIVE_VEHICLES reached"
                );
            }
            Err(VehicleAuthError::OwnerQuotaReached) => {
                tracing::warn!(
                    security_event = "vehicle_owner_quota",
                    %client_id,
                    "rejected LocalVehicleState: per-player vehicle creation quota reached"
                );
                if let Some(action) = self.clients.get_mut(&client_id).map(|_| StrikeAction::Drop) {
                    self.apply_client_strike_action(
                        client_id,
                        "vehicle creation quota exceeded",
                        action,
                    );
                }
            }
            Err(VehicleAuthError::ImpossibleTeleport { prev_pos }) => {
                tracing::warn!(
                    security_event = "vehicle_teleport_rejected",
                    %client_id,
                    ?prev_pos,
                    "rejected impossible vehicle teleport delta"
                );
                let heading = self
                    .clients
                    .get(&client_id)
                    .map_or(0.0, |c| c.latest_state.heading);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.guard.set_snap_back_target_with_origin(
                        prev_pos,
                        Some(rejected_pos),
                        now,
                        now + Duration::from_secs(3),
                    );
                    c.guard.reset_accepted_pos(prev_pos, now);
                }
                self.anticheat_v2.grant_teleport_grace(
                    client_id,
                    prev_pos,
                    now,
                    DEFAULT_TELEPORT_GRACE,
                );
                let _ = self.queue_client_reliable(
                    client_id,
                    ReliableLane::Events,
                    ReliableMsg::ForceTeleport(ForceTeleport {
                        pos: prev_pos,
                        heading,
                        reason: "vehicle teleport snap-back".to_owned(),
                    }),
                    now,
                );
                if let Some(action) = self.clients.get_mut(&client_id).map(|_| StrikeAction::Drop) {
                    self.apply_client_strike_action(
                        client_id,
                        "vehicle teleport violation",
                        action,
                    );
                }
            }
            Err(VehicleAuthError::StaleEpoch { provided, current }) => {
                tracing::debug!(
                    client = client_id.raw(),
                    provided,
                    current,
                    "dropped stale-epoch vehicle update"
                );
            }
        }
    }

    /// Tunes the voice router to a player's current `voice:radio_freq` State Bag: a whole
    /// non-negative number is the channel; anything else (null, removed, negative) is off.
    fn sync_voice_radio_freq(&mut self, target: BagTarget) {
        let BagTarget::Player(pid) = target else {
            return;
        };
        let freq = match self.state_bags.get(target, VOICE_RADIO_FREQ_BAG_KEY) {
            Some(BagValue::Int(v)) => u32::try_from(*v).unwrap_or(0),
            Some(BagValue::Float(f))
                if f.is_finite() && *f >= 0.0 && f.fract() == 0.0 && *f <= f64::from(u32::MAX) =>
            {
                *f as u32
            }
            _ => 0,
        };
        self.voice_router.set_radio_freq(pid, freq);
    }

    fn handle_voice_frame(&mut self, client_id: PlayerId, mut frame: VoiceFrame, now: Instant) {
        frame.speaker_id = client_id;
        let (speaker_pos, speaker_bucket) = match self.clients.get(&client_id) {
            Some(c) => (c.has_state.then_some(c.latest_state.pos), c.routing_bucket),
            None => return,
        };

        self.scratch_voice_listeners.clear();
        for c in self.clients.values() {
            self.scratch_voice_listeners.push((
                c.player_id,
                c.has_state.then_some(c.latest_state.pos),
                c.routing_bucket,
            ));
        }

        if let Err(reason) = self.voice_router.route_recipients_in_bucket_into(
            client_id,
            speaker_pos,
            speaker_bucket,
            &frame,
            &self.scratch_voice_listeners,
            now,
            &mut self.scratch_voice_recipients,
        ) {
            tracing::debug!(%client_id, ?reason, "dropped VoiceFrame");
            return;
        }

        // Zero-alloc fan-out: borrow `&frame` directly into `tx_buf` without cloning audio `Vec<u8>`.
        let socket = &self.socket;
        let tx_buf = &mut self.tx_buf;
        let wire_tx_buf = &mut self.wire_tx_buf;
        let tx_packets = &mut self.tx_packets;
        for &dest_id in &self.scratch_voice_recipients {
            let Some(client) = self.clients.get_mut(&dest_id) else {
                continue;
            };
            let hdr = client.reliable.next_unreliable_header();
            if let Err(err) = encode_voice_frame_into(hdr, &frame, tx_buf) {
                tracing::error!(%dest_id, %err, "failed to encode voice frame");
                continue;
            }
            send_tx_buf_encrypted(
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                client.addr,
                &mut client.cipher,
            );
        }
    }

    fn handle_client_reliable(&mut self, client_id: PlayerId, msg: ReliableMsg, now: Instant) {
        match msg {
            ReliableMsg::Disconnect { reason } => {
                self.end_client_session(client_id, &reason, now, true);
            }
            ReliableMsg::SetModel { ped_model, .. } => {
                let policy = self.config.rate_limit;
                let (action, identity_id) = match self.clients.get_mut(&client_id) {
                    Some(c) => (c.guard.allow_event(&policy, now), c.identity_id.clone()),
                    None => return,
                };
                if action != StrikeAction::Allow {
                    tracing::warn!(security_event = "event_rate_limit", %client_id, "rate limited SetModel");
                    self.apply_client_strike_action(client_id, "event rate limit", action);
                    return;
                }
                if self
                    .character_store
                    .get(identity_id.as_str())
                    .is_some_and(|rec| rec.locked)
                {
                    tracing::warn!(
                        security_event = "locked_character_set_model_rejected",
                        %client_id,
                        identity = %identity_id,
                        "rejected SetModel for RP-locked character"
                    );
                    return;
                }
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.ped_model = ped_model;
                    client.latest_state.ped_model = ped_model;
                }
                let bucket = self
                    .clients
                    .get(&client_id)
                    .map_or(DEFAULT_ROUTING_BUCKET, |c| c.routing_bucket);
                self.broadcast_reliable_in_bucket(
                    bucket,
                    ReliableMsg::SetModel {
                        player_id: client_id,
                        ped_model,
                    },
                    Some(client_id),
                    now,
                );
                tracing::info!(
                    %client_id,
                    ped_model = format_args!("0x{ped_model:016x}"),
                    "player changed model"
                );
            }
            ReliableMsg::Ping {
                nonce,
                client_time_ms,
            } => {
                let allowed = self
                    .clients
                    .get_mut(&client_id)
                    .is_some_and(|c| c.guard.allow_ping(now));
                if !allowed {
                    return;
                }
                let server_time_ms = self.elapsed_ms_u32(now);
                let _ = self.queue_client_reliable(
                    client_id,
                    ReliableLane::Events,
                    ReliableMsg::Pong {
                        nonce,
                        client_time_ms,
                        server_time_ms,
                    },
                    now,
                );
            }
            ReliableMsg::Chat { message, .. } => {
                let policy = self.config.rate_limit;
                let (action, nickname, identity) = match self.clients.get_mut(&client_id) {
                    Some(c) => (
                        c.guard.allow_chat(&policy, now),
                        c.nickname.clone(),
                        c.identity_id.clone(),
                    ),
                    None => return,
                };
                // Chat shows the character's name ("Gargamel Smith"), not the profile nickname,
                // which is "Player" for most players.
                let sender_name = self
                    .character_store
                    .get(identity.as_str())
                    .and_then(|r| {
                        chat_character_name(&r.appearance.first_name, &r.appearance.last_name)
                    })
                    .unwrap_or(nickname);
                if action != StrikeAction::Allow {
                    tracing::warn!(security_event = "chat_rate_limit", %client_id, "rate limited chat message");
                    self.apply_client_strike_action(client_id, "chat flood", action);
                    return;
                }
                let trimmed = message.trim();
                if let Some(rest) = trimmed.strip_prefix('/') {
                    let mut parts = rest.split_whitespace();
                    if let Some(cmd) = parts.next() {
                        let args: Vec<String> = parts.map(str::to_owned).collect();
                        match self.dispatch_player_command(client_id, cmd, &args, trimmed) {
                            Ok(true) => {
                                tracing::info!(%client_id, %sender_name, %cmd, "[ChatCommand]");
                            }
                            Ok(false) => {
                                let _ = self.queue_client_reliable(
                                    client_id,
                                    ReliableLane::Events,
                                    ReliableMsg::Chat {
                                        sender_id: PlayerId::SERVER,
                                        sender_name: "System".to_owned(),
                                        message: format!("Unknown command: /{cmd}"),
                                    },
                                    now,
                                );
                            }
                            Err(err) => {
                                tracing::warn!(%client_id, %sender_name, %cmd, %err, "[ChatCommand] failed");
                                let _ = self.queue_client_reliable(
                                    client_id,
                                    ReliableLane::Events,
                                    ReliableMsg::Chat {
                                        sender_id: PlayerId::SERVER,
                                        sender_name: "System".to_owned(),
                                        message: format!("[Command] {err}"),
                                    },
                                    now,
                                );
                            }
                        }
                        return;
                    }
                }
                tracing::info!(%client_id, %sender_name, %message, "[Chat]");
                self.broadcast_reliable(
                    ReliableMsg::Chat {
                        sender_id: client_id,
                        sender_name,
                        message,
                    },
                    None,
                    now,
                );
            }
            ReliableMsg::NetEvent {
                target,
                name,
                payload,
                ..
            } => {
                let policy = self.config.rate_limit;
                // The first build descriptor of a session is part of the handshake, sent by the
                // client itself on Welcome, so it must not spend the script-event budget.
                let handshake_descriptor = target == EventTarget::Server
                    && name == EVENT_COMPAT_BUILD
                    && self
                        .clients
                        .get(&client_id)
                        .is_some_and(|c| c.build_info.is_none() && !c.build_info_seen);
                let action = match self.clients.get_mut(&client_id) {
                    Some(c) if handshake_descriptor => {
                        c.build_info_seen = true;
                        StrikeAction::Allow
                    }
                    Some(c) => c.guard.allow_event(&policy, now),
                    None => return,
                };
                if action != StrikeAction::Allow {
                    tracing::warn!(security_event = "event_rate_limit", %client_id, %name, "rate limited NetEvent");
                    self.apply_client_strike_action(client_id, "event flood", action);
                    return;
                }
                self.handle_net_event(client_id, target, name, payload, now);
            }
            ReliableMsg::StateBagDelta(delta) => {
                let policy = self.config.rate_limit;
                let action = match self.clients.get_mut(&client_id) {
                    Some(c) => c.guard.allow_event(&policy, now),
                    None => return,
                };
                if action != StrikeAction::Allow {
                    tracing::warn!(security_event = "state_bag_rate_limit", %client_id, "rate limited StateBagDelta");
                    self.apply_client_strike_action(client_id, "state bag flood", action);
                    return;
                }
                self.handle_state_bag_write(client_id, delta, now);
            }
            ReliableMsg::WeaponFire(mut ev) => {
                let policy = self.config.rate_limit;
                let (action, shooter_rtt_ms, shooter_pos, identity_id, shooter_bucket) =
                    match self.clients.get_mut(&client_id) {
                        Some(c) => (
                            c.guard.allow_event(&policy, now),
                            c.rtt_ms,
                            c.has_state.then_some(c.latest_state.pos),
                            c.identity_id.clone(),
                            c.routing_bucket,
                        ),
                        None => return,
                    };
                if action != StrikeAction::Allow {
                    self.apply_client_strike_action(client_id, "weapon fire flood", action);
                    return;
                }
                ev.shooter_id = client_id;
                let victim_id = ev.claimed_target.unwrap_or(PlayerId::NONE);
                // Reject dead shooters immediately (unicast DamageAck to shooter only — `SEC-11`).
                if self.lag_comp.is_dead(client_id) || self.lag_comp.health(client_id) <= 0.0 {
                    let reject_ack = DamageAck {
                        shot_seq: ev.shot_seq,
                        shooter_id: client_id,
                        victim_id,
                        weapon_hash: ev.weapon_hash,
                        accepted: false,
                        damage: 0.0,
                        remaining_health: self.lag_comp.health(victim_id),
                        lethal: false,
                        hit_pos: ev.claimed_hit_pos,
                    };
                    let _ = self.queue_client_reliable(
                        client_id,
                        ReliableLane::Events,
                        ReliableMsg::DamageAck(reject_ack),
                        now,
                    );
                    return;
                }
                // Enforce PvP policy and matching routing bucket before validating damage (`P0-13`/`SEC-11`).
                // The shot itself is still real (seen and heard by the players around it), so
                // the rejection is sent once it has passed the fire checks below and was relayed.
                let mut pvp_reject: Option<DamageAck> = None;
                if victim_id.is_valid() {
                    let victim_bucket = self.player_routing_bucket(victim_id);
                    let pvp_blocked =
                        !self.pvp_friendly_fire && self.clients.contains_key(&victim_id);
                    let bucket_mismatch = victim_bucket.is_some_and(|vb| shooter_bucket != vb);
                    if pvp_blocked || bucket_mismatch {
                        pvp_reject = Some(DamageAck {
                            shot_seq: ev.shot_seq,
                            shooter_id: client_id,
                            victim_id,
                            weapon_hash: ev.weapon_hash,
                            accepted: false,
                            damage: 0.0,
                            remaining_health: self.lag_comp.health(victim_id),
                            lethal: false,
                            hit_pos: ev.claimed_hit_pos,
                        });
                    }
                }
                if self.config.disable_sp_economy
                    && ev.weapon_hash != 0
                    && !self
                        .economy
                        .owns_weapon(identity_id.as_str(), ev.weapon_hash)
                {
                    tracing::warn!(
                        security_event = "unowned_weapon_fire",
                        %client_id,
                        identity = %identity_id,
                        weapon_hash = format_args!("0x{:08x}", ev.weapon_hash),
                        "rejected WeaponFire for unowned weapon"
                    );
                    let reject_ack = DamageAck {
                        shot_seq: ev.shot_seq,
                        shooter_id: client_id,
                        victim_id,
                        weapon_hash: ev.weapon_hash,
                        accepted: false,
                        damage: 0.0,
                        remaining_health: self.lag_comp.health(victim_id),
                        lethal: false,
                        hit_pos: ev.claimed_hit_pos,
                    };
                    let _ = self.queue_client_reliable(
                        client_id,
                        ReliableLane::Events,
                        ReliableMsg::DamageAck(reject_ack),
                        now,
                    );
                    if let Some(strike_act) =
                        self.clients.get_mut(&client_id).map(|_| StrikeAction::Drop)
                    {
                        self.apply_client_strike_action(
                            client_id,
                            "unowned weapon fire spoof",
                            strike_act,
                        );
                    }
                    return;
                }
                let now_ms = self.elapsed_ms_u32(now);
                // Too-fast shots are dropped before anything else sees them: clicking faster than
                // a weapon fires is no cheat (a player was kicked for punching fast, 12:48Z).
                // Only a flood no weapon or client makes counts against the player.
                if self.config.enable_anticheat {
                    let verdict = self
                        .lag_comp
                        .check_fire_rate(client_id, ev.weapon_hash, now_ms);
                    if verdict != FireRateVerdict::Allowed {
                        let reject_ack = DamageAck {
                            shot_seq: ev.shot_seq,
                            shooter_id: client_id,
                            victim_id,
                            weapon_hash: ev.weapon_hash,
                            accepted: false,
                            damage: 0.0,
                            remaining_health: self.lag_comp.health(victim_id),
                            lethal: false,
                            hit_pos: ev.claimed_hit_pos,
                        };
                        let _ = self.queue_client_reliable(
                            client_id,
                            ReliableLane::Events,
                            ReliableMsg::DamageAck(reject_ack),
                            now,
                        );
                        if verdict == FireRateVerdict::Flood {
                            tracing::warn!(
                                security_event = "shot_flood_rejected",
                                %client_id,
                                identity = %identity_id,
                                weapon_hash = format_args!("0x{:08x}", ev.weapon_hash),
                                "rejected WeaponFire flood beyond any weapon's fire rate"
                            );
                            if let Some(strike_act) = self
                                .clients
                                .get_mut(&client_id)
                                .map(|c| c.guard.record_flood(now))
                            {
                                self.fire_suspicious_action(
                                    client_id,
                                    "rapid_fire",
                                    &format!("weapon=0x{:08x}", ev.weapon_hash),
                                    now,
                                );
                                self.apply_client_strike_action(
                                    client_id,
                                    "rapid fire rate limit",
                                    strike_act,
                                );
                            }
                        } else {
                            tracing::debug!(
                                %client_id,
                                weapon_hash = format_args!("0x{:08x}", ev.weapon_hash),
                                "dropped WeaponFire sooner than the weapon's fire rate"
                            );
                        }
                        return;
                    }
                }
                if self.config.anticheat.enabled {
                    let prof = weapon_profile(ev.weapon_hash);
                    // A miss claims no hit (clients send a zero hit position), so only the
                    // fire rate is checked; measuring to (0,0,0) flagged every missed punch.
                    let reported_dist = if ev.claimed_target.is_none() {
                        0.0
                    } else {
                        shooter_pos.map_or(0.0, |sp| {
                            let dx = ev.claimed_hit_pos[0] - sp[0];
                            let dy = ev.claimed_hit_pos[1] - sp[1];
                            let dz = ev.claimed_hit_pos[2] - sp[2];
                            (dx * dx + dy * dy + dz * dz).sqrt()
                        })
                    };
                    if let Err(finding) = self.anticheat_v2.validate_weapon_shot(
                        client_id,
                        prof.min_fire_interval_ms,
                        prof.max_range_m,
                        reported_dist,
                        now,
                    ) {
                        let should_drop = self.record_anticheat_finding(finding, now);
                        if should_drop {
                            return;
                        }
                    }
                }
                self.relay_remote_shot(client_id, shooter_bucket, shooter_pos, &ev, now);
                if let Some(reject_ack) = pvp_reject {
                    let _ = self.queue_client_reliable(
                        client_id,
                        ReliableLane::Events,
                        ReliableMsg::DamageAck(reject_ack),
                        now,
                    );
                    return;
                }
                let ack = match self
                    .lag_comp
                    .preview_shot(&ev, shooter_pos, shooter_rtt_ms, now_ms)
                {
                    Ok(hit) => {
                        // Cancellable server anti-cheat hook:
                        // `OnWeaponDamage(attacker, victim, weaponHash, damage, hitBone)`.
                        let canceled = if !self.resource_mgr.catalog().running().is_empty() {
                            let c = self
                                .resource_mgr
                                .dispatch_server_hook(
                                    "OnWeaponDamage",
                                    None,
                                    vec![
                                        ScriptValue::Int(i64::from(hit.shooter_id.raw())),
                                        ScriptValue::Int(i64::from(hit.victim_id.raw())),
                                        ScriptValue::Int(i64::from(hit.weapon_hash)),
                                        ScriptValue::Float(f64::from(hit.damage)),
                                        ScriptValue::Int(i64::from(hit.hit_bone)),
                                    ],
                                )
                                .unwrap_or(false);
                            self.flush_script_outputs(now);
                            c
                        } else {
                            false
                        };
                        if canceled {
                            DamageAck {
                                shot_seq: hit.shot_seq,
                                shooter_id: hit.shooter_id,
                                victim_id: hit.victim_id,
                                weapon_hash: hit.weapon_hash,
                                accepted: false,
                                damage: 0.0,
                                remaining_health: self.lag_comp.health(hit.victim_id),
                                lethal: false,
                                hit_pos: hit.hit_pos,
                            }
                        } else {
                            self.lag_comp.apply_validated_hit(hit)
                        }
                    }
                    Err(reject_ack) => reject_ack,
                };
                if ev.claimed_target.is_some() {
                    tracing::info!(
                        shooter = %client_id,
                        victim = %ack.victim_id,
                        weapon_hash = format_args!("0x{:08x}", ack.weapon_hash),
                        accepted = ack.accepted,
                        damage = ack.damage,
                        remaining_health = ack.remaining_health,
                        lethal = ack.lethal,
                        "shot hit claim"
                    );
                }
                if ack.accepted {
                    self.lag_comp.note_damage(ack.victim_id, now_ms);
                    if self.config.anticheat.enabled && ack.damage > 0.0 {
                        self.anticheat_v2.record_expected_damage(
                            ack.victim_id,
                            ack.damage.round().clamp(0.0, f32::from(u16::MAX)) as u16,
                        );
                    }
                    self.broadcast_reliable_in_bucket(
                        shooter_bucket,
                        ReliableMsg::DamageAck(ack.clone()),
                        None,
                        now,
                    );
                } else {
                    // Rejected DamageAck sent UNICAST to shooter only (never leaks cross-bucket or amplifies N×!).
                    let _ = self.queue_client_reliable(
                        client_id,
                        ReliableLane::Events,
                        ReliableMsg::DamageAck(ack.clone()),
                        now,
                    );
                }
                if ack.accepted && ack.lethal {
                    let (victim_pos, victim_name) = self.clients.get(&ack.victim_id).map_or(
                        (ack.hit_pos, format!("Player {}", ack.victim_id.raw())),
                        |c| (c.latest_state.pos, c.nickname.clone()),
                    );
                    let killer_name = self.clients.get(&client_id).map_or_else(
                        || format!("Player {}", client_id.raw()),
                        |c| c.nickname.clone(),
                    );
                    self.broadcast_reliable_in_bucket(
                        shooter_bucket,
                        ReliableMsg::PlayerDied(PlayerDied {
                            player_id: ack.victim_id,
                            killer_id: Some(client_id),
                            weapon_hash: ack.weapon_hash,
                            pos: victim_pos,
                        }),
                        None,
                        now,
                    );
                    // Server-originated structured `combat:kill_feed` NetEvent.
                    let mut feed_map = BTreeMap::new();
                    feed_map.insert(
                        "victimId".to_owned(),
                        ScriptValue::Int(i64::from(ack.victim_id.raw())),
                    );
                    feed_map.insert("victimName".to_owned(), ScriptValue::Str(victim_name));
                    feed_map.insert(
                        "killerId".to_owned(),
                        ScriptValue::Int(i64::from(client_id.raw())),
                    );
                    feed_map.insert("killerName".to_owned(), ScriptValue::Str(killer_name));
                    feed_map.insert(
                        "weaponHash".to_owned(),
                        ScriptValue::Int(i64::from(ack.weapon_hash)),
                    );
                    feed_map.insert("x".to_owned(), ScriptValue::Float(f64::from(victim_pos[0])));
                    feed_map.insert("y".to_owned(), ScriptValue::Float(f64::from(victim_pos[1])));
                    feed_map.insert("z".to_owned(), ScriptValue::Float(f64::from(victim_pos[2])));
                    if let Ok(payload) = encode_script_args(&[ScriptValue::Map(feed_map)]) {
                        self.broadcast_reliable_in_bucket(
                            shooter_bucket,
                            ReliableMsg::NetEvent {
                                target: EventTarget::Broadcast,
                                sender_id: PlayerId::SERVER,
                                name: "combat:kill_feed".to_owned(),
                                payload,
                            },
                            None,
                            now,
                        );
                    }
                    // Server Lua `playerDied(victimId, killerId, weaponHash, x, y, z)` hook so
                    // `americasm-death-respawn` activates downed state without trusting client reports.
                    self.script_revived_in_hook.clear();
                    if !self.resource_mgr.catalog().running().is_empty() {
                        let _ = self.resource_mgr.dispatch_server_hook(
                            "playerDied",
                            None,
                            vec![
                                ScriptValue::Int(i64::from(ack.victim_id.raw())),
                                ScriptValue::Int(i64::from(client_id.raw())),
                                ScriptValue::Int(i64::from(ack.weapon_hash)),
                                ScriptValue::Float(f64::from(victim_pos[0])),
                                ScriptValue::Float(f64::from(victim_pos[1])),
                                ScriptValue::Float(f64::from(victim_pos[2])),
                            ],
                        );
                        self.flush_script_outputs(now);
                    }
                    if !self.script_owns_respawn(ack.victim_id) {
                        self.trigger_server_respawn(ack.victim_id, now);
                    }
                }
            }
            ReliableMsg::PlayerDied(mut died) => {
                let policy = self.config.rate_limit;
                let (action, last_self_report, client_bucket) =
                    match self.clients.get_mut(&client_id) {
                        Some(c) => (
                            c.guard.allow_event(&policy, now),
                            c.last_self_death_report,
                            c.routing_bucket,
                        ),
                        None => return,
                    };
                if action != StrikeAction::Allow {
                    self.apply_client_strike_action(client_id, "death event flood", action);
                    return;
                }
                let server_confirmed_dead =
                    self.lag_comp.is_dead(client_id) || self.lag_comp.health(client_id) <= 0.0;
                let env_cooldown_ok = last_self_report.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= Duration::from_secs(10)
                });
                if !server_confirmed_dead && !env_cooldown_ok {
                    tracing::warn!(
                        security_event = "spoofed_player_died",
                        %client_id,
                        "ignored rapid self-reported PlayerDied while player is alive"
                    );
                    return;
                }
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.last_self_death_report = Some(now);
                }
                died.player_id = client_id;
                let death_pos = self
                    .clients
                    .get(&client_id)
                    .filter(|c| c.has_state)
                    .map_or(died.pos, |c| c.latest_state.pos);
                self.broadcast_reliable_in_bucket(
                    client_bucket,
                    ReliableMsg::PlayerDied(died),
                    None,
                    now,
                );
                // Environmental deaths (falls, crashes, NPCs) run the same server Lua
                // `playerDied(victimId, killerId = 0, weaponHash = 0, x, y, z)` hook as PvP kills,
                // so `americasm-death-respawn` puts the player into its downed state.
                self.script_revived_in_hook.clear();
                if !self.resource_mgr.catalog().running().is_empty() {
                    let _ = self.resource_mgr.dispatch_server_hook(
                        "playerDied",
                        None,
                        vec![
                            ScriptValue::Int(i64::from(client_id.raw())),
                            ScriptValue::Int(0),
                            ScriptValue::Int(0),
                            ScriptValue::Float(f64::from(death_pos[0])),
                            ScriptValue::Float(f64::from(death_pos[1])),
                            ScriptValue::Float(f64::from(death_pos[2])),
                        ],
                    );
                    self.flush_script_outputs(now);
                }
                let claimed = self.script_owns_respawn(client_id);
                if self.sp_switches.server_controls_respawn && !claimed {
                    self.trigger_server_respawn(client_id, now);
                } else if server_confirmed_dead
                    && let Some(client) = self.clients.get_mut(&client_id)
                {
                    // Only grant hospital respawn teleport grace when death is server-verified
                    // (never granting free unlimited teleport grace on live self-reports — `SEC-02`).
                    client
                        .guard
                        .grant_teleport_grace(now + Duration::from_secs(10));
                }
            }
            ReliableMsg::AnimSync(mut anim) => {
                let policy = self.config.rate_limit;
                let action = match self.clients.get_mut(&client_id) {
                    Some(c) => c.guard.allow_event(&policy, now),
                    None => return,
                };
                if action != StrikeAction::Allow {
                    self.apply_client_strike_action(client_id, "anim sync flood", action);
                    return;
                }
                anim.player_id = client_id;
                let bucket = self
                    .clients
                    .get(&client_id)
                    .map_or(DEFAULT_ROUTING_BUCKET, |c| c.routing_bucket);
                self.broadcast_reliable_in_bucket(
                    bucket,
                    ReliableMsg::AnimSync(anim),
                    Some(client_id),
                    now,
                );
            }
            ReliableMsg::DoorState(door) => {
                let policy = self.config.rate_limit;
                let (action, actor_pos, is_admin, bucket) = match self.clients.get_mut(&client_id) {
                    Some(c) => {
                        let act = c.guard.allow_event(&policy, now);
                        let pos = c.has_state.then_some(c.latest_state.pos);
                        let adm = is_authorized_admin(
                            &c.identity_id,
                            c.addr.ip(),
                            &self.config.admin_identities,
                            self.config.allow_loopback_admin,
                        );
                        (act, pos, adm, c.routing_bucket)
                    }
                    None => return,
                };
                if action != StrikeAction::Allow {
                    self.apply_client_strike_action(client_id, "door event flood", action);
                    return;
                }
                match self
                    .world_state
                    .validate_and_set_door(door, actor_pos, is_admin, bucket)
                {
                    Ok(None) => {
                        tracing::warn!(%client_id, "door table full; player door state not stored");
                    }
                    Ok(Some(canonical)) => {
                        // A player's door belongs to the instance it was used in.
                        self.broadcast_reliable_in_bucket(
                            bucket,
                            ReliableMsg::DoorState(canonical),
                            None,
                            now,
                        );
                    }
                    Err(dist_m) => {
                        tracing::warn!(
                            security_event = "door_distance_violation",
                            %client_id,
                            dist_m,
                            "rejected remote DoorState beyond 12 m interaction radius"
                        );
                        if let Some(strike_act) =
                            self.clients.get_mut(&client_id).map(|_| StrikeAction::Drop)
                        {
                            self.apply_client_strike_action(
                                client_id,
                                "remote door interaction spoof",
                                strike_act,
                            );
                        }
                    }
                }
            }
            ReliableMsg::CharacterCreate(req) => {
                let policy = self.config.rate_limit;
                let (action, identity_id) = match self.clients.get_mut(&client_id) {
                    Some(c) => (c.guard.allow_event(&policy, now), c.identity_id.clone()),
                    None => return,
                };
                if action != StrikeAction::Allow {
                    self.apply_client_strike_action(client_id, "character create flood", action);
                    return;
                }
                let res = match self.character_model_refusal(client_id, req.appearance.ped_model) {
                    Some(reason) => CharacterResult {
                        accepted: false,
                        locked: false,
                        appearance: None,
                        reason,
                    },
                    None => self
                        .character_store
                        .create_character(identity_id.as_str(), &req),
                };
                let reply_pkt = self.clients.get_mut(&client_id).map(|c| {
                    c.reliable
                        .queue_reliable(ReliableMsg::CharacterResult(res.clone()), now)
                });
                if let Some(pkt) = reply_pkt {
                    self.send_to_client_id(client_id, &pkt);
                }
                if res.accepted
                    && let Some(app) = &res.appearance
                {
                    self.persist_character(identity_id.as_str());
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.ped_model = app.ped_model;
                        client.latest_state.ped_model = app.ped_model;
                    }
                    let bag_delta = self.state_bags.apply_authoritative(
                        BagTarget::Player(client_id),
                        CHARACTER_BAG_KEY,
                        BagValue::Str(app.to_state_bag_json()),
                        true,
                    );
                    self.broadcast_reliable(ReliableMsg::StateBagDelta(bag_delta), None, now);
                    // Auto-return from private Creator bucket (`10_000 + id`) to default world bucket `0`!
                    let creator_bucket = CREATOR_ROUTING_BUCKET_BASE + u32::from(client_id.raw());
                    if self.config.isolate_character_creator_bucket
                        && self.player_routing_bucket(client_id) == Some(creator_bucket)
                    {
                        self.set_player_routing_bucket(client_id, DEFAULT_ROUTING_BUCKET);
                    }
                    // The client now moves the player back from the Creator stage.
                    if let Some(pos) = self
                        .clients
                        .get(&client_id)
                        .map(|c| c.latest_state.pos)
                        .filter(|&p| americasm_proto::on_creator_stage(p))
                    {
                        if let Some(c) = self.clients.get_mut(&client_id) {
                            c.guard.grant_teleport_grace(now + Duration::from_secs(5));
                        }
                        self.anticheat_v2.grant_teleport_grace(
                            client_id,
                            pos,
                            now,
                            Duration::from_secs(5),
                        );
                    }
                }
            }
            ReliableMsg::ShopAppearance(req) => {
                let policy = self.config.rate_limit;
                let (action, identity_id, has_state, player_pos) =
                    match self.clients.get_mut(&client_id) {
                        Some(c) => (
                            c.guard.allow_event(&policy, now),
                            c.identity_id.clone(),
                            c.has_state,
                            c.latest_state.pos,
                        ),
                        None => return,
                    };
                if action != StrikeAction::Allow {
                    self.apply_client_strike_action(client_id, "shop appearance flood", action);
                    return;
                }
                let res = if !has_state {
                    let existing = self.character_store.get(identity_id.as_str());
                    CharacterResult {
                        accepted: false,
                        locked: existing.is_some_and(|r| r.locked),
                        appearance: existing.map(|r| r.appearance.clone()),
                        reason: "player position not yet synchronized".to_owned(),
                    }
                } else {
                    self.character_store.apply_shop_appearance(
                        identity_id.as_str(),
                        player_pos,
                        &req,
                    )
                };
                let reply_pkt = self.clients.get_mut(&client_id).map(|c| {
                    c.reliable
                        .queue_reliable(ReliableMsg::CharacterResult(res.clone()), now)
                });
                if let Some(pkt) = reply_pkt {
                    self.send_to_client_id(client_id, &pkt);
                }
                if res.accepted
                    && let Some(app) = &res.appearance
                {
                    self.persist_character(identity_id.as_str());
                    let bag_delta = self.state_bags.apply_authoritative(
                        BagTarget::Player(client_id),
                        CHARACTER_BAG_KEY,
                        BagValue::Str(app.to_state_bag_json()),
                        true,
                    );
                    self.broadcast_reliable(ReliableMsg::StateBagDelta(bag_delta), None, now);
                    // Auto-return from private Creator bucket (`10_000 + id`) to default world bucket `0`!
                    let creator_bucket = CREATOR_ROUTING_BUCKET_BASE + u32::from(client_id.raw());
                    if self.config.isolate_character_creator_bucket
                        && self.player_routing_bucket(client_id) == Some(creator_bucket)
                    {
                        self.set_player_routing_bucket(client_id, DEFAULT_ROUTING_BUCKET);
                    }
                }
            }
            ReliableMsg::Hello { .. }
            | ReliableMsg::Welcome { .. }
            | ReliableMsg::PlayerJoin { .. }
            | ReliableMsg::PlayerLeave { .. }
            | ReliableMsg::Pong { .. }
            | ReliableMsg::OwnershipTransfer(_)
            | ReliableMsg::DamageAck(_)
            | ReliableMsg::ServerRespawn(_)
            | ReliableMsg::StateBagBatch(_)
            | ReliableMsg::WorldEnvState(_)
            | ReliableMsg::CharacterResult(_)
            | ReliableMsg::ResourceManifest(_)
            | ReliableMsg::ForceTeleport(_) => {}
        }
    }

    fn send_rpc_response(
        &mut self,
        dest_id: PlayerId,
        req_id: u32,
        ok: bool,
        payload: ScriptValue,
        now: Instant,
    ) {
        let encoded = match encode_script_args(&[
            ScriptValue::Int(i64::from(req_id)),
            ScriptValue::Bool(ok),
            payload,
        ]) {
            // Larger than one NetEvent can carry: answer with the error instead of a reply
            // the reliable channel would have to drop.
            Ok(bytes) if bytes.len() <= americasm_proto::MAX_EVENT_PAYLOAD_LEN => bytes,
            _ => encode_script_args(&[
                ScriptValue::Int(i64::from(req_id)),
                ScriptValue::Bool(false),
                ScriptValue::Str("rpc response payload exceeded wire limit".to_owned()),
            ])
            .unwrap_or_default(),
        };
        let _ = self.queue_client_reliable(
            dest_id,
            ReliableLane::Events,
            ReliableMsg::NetEvent {
                target: EventTarget::Player(dest_id),
                sender_id: PlayerId::SERVER,
                name: EVENT_RPC_RESPONSE.to_owned(),
                payload: encoded,
            },
            now,
        );
    }

    fn handle_rpc_request(&mut self, sender_id: PlayerId, payload: &[u8], now: Instant) {
        let decoded = match decode_script_args(payload) {
            Ok(args) if args.len() >= 2 => args,
            _ => {
                tracing::warn!(%sender_id, bytes = payload.len(), "malformed __am:rpc:req payload");
                return;
            }
        };
        let (ScriptValue::Int(req_i64), ScriptValue::Str(cb_name)) = (&decoded[0], &decoded[1])
        else {
            return;
        };
        let Ok(req_id) = u32::try_from(*req_i64) else {
            return;
        };
        let cb_args = match decoded.get(2) {
            Some(ScriptValue::Array(arr)) => arr.clone(),
            Some(other) => vec![other.clone()],
            None => Vec::new(),
        };

        // Enforce per-player 20 req/s token bucket and max 16 in-flight cap!
        let (rate_ok, inflight_ok) = match self.clients.get_mut(&sender_id) {
            Some(c) => {
                if !c.rpc_bucket.allow(1.0, now) {
                    (false, true)
                } else if c.rpc_in_flight >= MAX_RPC_INFLIGHT_PER_PLAYER {
                    (true, false)
                } else {
                    c.rpc_in_flight += 1;
                    (true, true)
                }
            }
            None => return,
        };
        if !rate_ok {
            tracing::warn!(
                security_event = "rpc_rate_limited",
                %sender_id,
                callback = %cb_name,
                "rate limited __am:rpc:req (> 20 req/s)"
            );
            self.send_rpc_response(
                sender_id,
                req_id,
                false,
                ScriptValue::Str("rate_limited".to_owned()),
                now,
            );
            return;
        }
        if !inflight_ok {
            self.send_rpc_response(
                sender_id,
                req_id,
                false,
                ScriptValue::Str("too_many_inflight".to_owned()),
                now,
            );
            return;
        }

        self.sync_script_snapshot();
        let outcome = self
            .resource_mgr
            .dispatch_server_callback(sender_id, req_id, cb_name, cb_args);
        if let Some(c) = self.clients.get_mut(&sender_id) {
            c.rpc_in_flight = c.rpc_in_flight.saturating_sub(1);
        }
        self.flush_script_outputs(now);

        match outcome {
            Ok((ok, res_val)) => {
                self.send_rpc_response(sender_id, req_id, ok, res_val, now);
            }
            Err(err) => {
                self.send_rpc_response(
                    sender_id,
                    req_id,
                    false,
                    ScriptValue::Str(err.to_string()),
                    now,
                );
            }
        }
    }

    fn handle_net_event(
        &mut self,
        sender_id: PlayerId,
        target: EventTarget,
        name: String,
        payload: Vec<u8>,
        now: Instant,
    ) {
        // Encrypted post-handshake LMP3 capability negotiation (100% V2 <-> V3 cross-compatible).
        if target == EventTarget::Server && name == EVENT_LMP3_HELLO {
            let client_caps = parse_lmp3_caps_payload(&payload).unwrap_or(Lmp3Capabilities::NONE);
            // Only capabilities this build acts on: an advertised but unimplemented bit (zstd
            // frames, quantized quaternions, ownership epochs, voice DSP) would let a peer
            // assume a wire path that does not exist.
            let negotiation = negotiate_capabilities(client_caps, Lmp3Capabilities::IMPLEMENTED);
            if let Some(client) = self.clients.get_mut(&sender_id) {
                client.negotiated_lmp3_caps = negotiation.active_caps;
            }
            let ack_payload = encode_lmp3_caps_payload(negotiation.active_caps);
            let _ = self.queue_client_reliable(
                sender_id,
                ReliableLane::Events,
                ReliableMsg::NetEvent {
                    sender_id: PlayerId::NONE,
                    target: EventTarget::Player(sender_id),
                    name: EVENT_LMP3_ACK.to_owned(),
                    payload: ack_payload,
                },
                now,
            );
            tracing::debug!(
                %sender_id,
                version = negotiation.negotiated_version,
                caps = %negotiation.active_caps,
                legacy_fallback = negotiation.legacy_lmp2_fallback,
                "negotiated post-handshake LMP3 capabilities"
            );
            return;
        }

        // The client's own health: damage the server never saw (falls, crashes, NPC hits).
        if target == EventTarget::Server && name == EVENT_VITALS {
            if let Some(vitals) = Vitals::decode(&payload) {
                let now_ms = self.elapsed_ms_u32(now);
                if let Some(hp) =
                    self.lag_comp
                        .apply_client_health_report(sender_id, vitals.health, now_ms)
                {
                    tracing::debug!(%sender_id, health = hp, armor = ?vitals.armor, "client health applied");
                }
            }
            return;
        }

        // Crossplay build descriptor: remember what the client runs and answer with ours. Only
        // clients new enough to send it get the reply, so older clients never see the event.
        if target == EventTarget::Server && name == EVENT_COMPAT_BUILD {
            match BuildInfo::decode(&payload) {
                Ok(info) => {
                    let local = BuildInfo::local();
                    let report = local.negotiate(&info);
                    tracing::info!(
                        %sender_id,
                        client_build = %info,
                        same_release = report.same_release,
                        tolerant = report.tolerates_unknown(),
                        "client build descriptor"
                    );
                    if let Some(client) = self.clients.get_mut(&sender_id) {
                        client.build_info = Some(info);
                    }
                    let _ = self.queue_client_reliable(
                        sender_id,
                        ReliableLane::Events,
                        ReliableMsg::NetEvent {
                            sender_id: PlayerId::NONE,
                            target: EventTarget::Player(sender_id),
                            name: EVENT_COMPAT_BUILD.to_owned(),
                            payload: local.encode(),
                        },
                        now,
                    );
                }
                Err(err) => {
                    tracing::debug!(%sender_id, %err, "ignoring malformed client build descriptor");
                }
            }
            return;
        }

        // Handle reserved internal `__am:*` system events exclusively in Rust before Lua dispatch!
        let name_lc = name.to_ascii_lowercase();
        // LMP3 `ack`/`scope`/`telemetry` only travel server -> client; drop client copies before
        // relay or Lua (no strike: older clients must keep working).
        if name_lc.starts_with(LMP3_EVENT_PREFIX) {
            return;
        }
        if name_lc.starts_with(RESERVED_SYSTEM_EVENT_PREFIX) {
            if target == EventTarget::Server && name == EVENT_RPC_REQUEST {
                self.handle_rpc_request(sender_id, &payload, now);
                return;
            }
            tracing::warn!(
                security_event = "reserved_system_event_spoof",
                %sender_id,
                event = %name,
                "rejected client NetEvent targeting reserved __am:* namespace"
            );
            if let Some(action) = self.clients.get_mut(&sender_id).map(|_| StrikeAction::Drop) {
                self.apply_client_strike_action(sender_id, "reserved system event spoof", action);
            }
            return;
        }

        // Authenticate ALL `admin:*` events case-insensitively (`SEC-22`) via admin_identities or ACE!
        if name_lc.starts_with("admin:") {
            let Some((identity_id, src_ip)) = self
                .clients
                .get(&sender_id)
                .map(|c| (c.identity_id.clone(), c.addr.ip()))
            else {
                return;
            };
            let ace_allowed = self.is_client_ace_allowed(sender_id, &format!("event.{name_lc}"))
                || self.is_client_ace_allowed(sender_id, "admin.*");
            if !ace_allowed {
                tracing::warn!(
                    security_event = "unauthorized_admin",
                    %sender_id,
                    identity = %identity_id,
                    %src_ip,
                    event = %name,
                    "rejected unauthorized admin NetEvent"
                );
                if let Some(action) = self.clients.get_mut(&sender_id).map(|_| StrikeAction::Drop) {
                    self.apply_client_strike_action(
                        sender_id,
                        "unauthorized admin attempt",
                        action,
                    );
                }
                return;
            }
        }

        // Built-in admin / stress-test events (shared contract with F10 -> Multiplayer UI).
        if name == EVENT_ADMIN_BOT_ADD {
            if let Some((mode, count)) = decode_admin_bot_add(&payload) {
                let spawned = self.add_bots(mode, count, 0);
                tracing::info!(
                    %sender_id,
                    %mode,
                    requested = count,
                    spawned,
                    total_bots = self.bots.len(),
                    "handled admin:bot_add"
                );
            } else {
                tracing::warn!(%sender_id, len = payload.len(), "invalid admin:bot_add payload");
            }
            return;
        }
        if name == EVENT_ADMIN_BOT_CLEAR {
            let cleared = self.clear_bots();
            tracing::info!(%sender_id, cleared, "handled admin:bot_clear");
            return;
        }

        // General resource-based NetEvent routing.
        match target {
            EventTarget::Server => {
                tracing::debug!(%sender_id, %name, bytes = payload.len(), "received server NetEvent");
                if !self.resource_mgr.catalog().running().is_empty() {
                    self.sync_script_snapshot();
                    if let Err(err) = self
                        .resource_mgr
                        .dispatch_client_net_event(sender_id, &name, &payload)
                    {
                        tracing::warn!(%sender_id, event = %name, %err, "Lua server NetEvent error");
                    }
                    self.flush_script_outputs(now);
                }
            }
            EventTarget::Broadcast => {
                let (is_admin, sender_bucket) = match self.clients.get(&sender_id) {
                    Some(c) => (
                        is_authorized_admin(
                            &c.identity_id,
                            c.addr.ip(),
                            &self.config.admin_identities,
                            self.config.allow_loopback_admin,
                        ),
                        c.routing_bucket,
                    ),
                    None => return,
                };
                if !is_admin
                    && !is_allowed_client_relay_event(
                        &name,
                        &self.config.client_relay_event_allowlist,
                    )
                {
                    tracing::warn!(
                        security_event = "disallowed_relay_event",
                        %sender_id,
                        event = %name,
                        "rejected non-allowlisted client Broadcast NetEvent"
                    );
                    if let Some(action) =
                        self.clients.get_mut(&sender_id).map(|_| StrikeAction::Drop)
                    {
                        self.apply_client_strike_action(
                            sender_id,
                            "disallowed client relay event",
                            action,
                        );
                    }
                    return;
                }
                let msg = ReliableMsg::NetEvent {
                    target: EventTarget::Broadcast,
                    sender_id,
                    name,
                    payload,
                };
                if is_admin {
                    self.broadcast_reliable(msg, Some(sender_id), now);
                } else {
                    self.broadcast_reliable_in_bucket(sender_bucket, msg, Some(sender_id), now);
                }
            }
            EventTarget::Player(dest_id) => {
                let (is_admin, sender_bucket) = match self.clients.get(&sender_id) {
                    Some(c) => (
                        is_authorized_admin(
                            &c.identity_id,
                            c.addr.ip(),
                            &self.config.admin_identities,
                            self.config.allow_loopback_admin,
                        ),
                        c.routing_bucket,
                    ),
                    None => return,
                };
                if !is_admin
                    && !is_allowed_client_relay_event(
                        &name,
                        &self.config.client_relay_event_allowlist,
                    )
                {
                    tracing::warn!(
                        security_event = "disallowed_relay_event",
                        %sender_id,
                        %dest_id,
                        event = %name,
                        "rejected non-allowlisted client Player NetEvent"
                    );
                    if let Some(action) =
                        self.clients.get_mut(&sender_id).map(|_| StrikeAction::Drop)
                    {
                        self.apply_client_strike_action(
                            sender_id,
                            "disallowed client relay event",
                            action,
                        );
                    }
                    return;
                }
                if !is_admin
                    && self
                        .clients
                        .get(&dest_id)
                        .is_some_and(|dest| dest.routing_bucket != sender_bucket)
                {
                    return;
                }
                let _ = self.queue_client_reliable(
                    dest_id,
                    ReliableLane::Events,
                    ReliableMsg::NetEvent {
                        target: EventTarget::Player(dest_id),
                        sender_id,
                        name,
                        payload,
                    },
                    now,
                );
            }
        }
    }

    fn handle_state_bag_write(&mut self, sender_id: PlayerId, delta: StateBagDelta, _now: Instant) {
        let Some((identity_id, src_ip)) = self
            .clients
            .get(&sender_id)
            .map(|c| (c.identity_id.clone(), c.addr.ip()))
        else {
            return;
        };
        let is_admin = is_authorized_admin(
            &identity_id,
            src_ip,
            &self.config.admin_identities,
            self.config.allow_loopback_admin,
        );
        let authorized = match delta.target {
            BagTarget::Global => is_admin,
            BagTarget::Player(target_id) => {
                is_admin
                    || (target_id == sender_id && is_client_writable_player_bag_key(&delta.key))
            }
            BagTarget::Entity(net_id) => {
                is_admin
                    || ((self
                        .vehicles
                        .get(&net_id)
                        .is_some_and(|v| v.owner == sender_id)
                        || self.entity_authority.owner_of(net_id) == Some(sender_id))
                        && is_client_writable_entity_bag_key(&delta.key))
            }
        };
        if !authorized {
            tracing::warn!(
                security_event = "unauthorized_state_bag",
                %sender_id,
                identity = %identity_id,
                target = ?delta.target,
                key = %delta.key,
                "rejected unauthorized State Bag write"
            );
            if let Some(action) = self.clients.get_mut(&sender_id).map(|_| StrikeAction::Drop) {
                self.apply_client_strike_action(sender_id, "unauthorized state bag write", action);
            }
            return;
        }

        // Route unprivileged client writes through per-player & global client quotas so a
        // single client can NEVER exhaust server-authoritative State Bags (`SEC-10`).
        if is_admin {
            let (target, radio) = (delta.target, delta.key == VOICE_RADIO_FREQ_BAG_KEY);
            if let Some(canonical) = self.state_bags.try_apply_authoritative_if_changed(
                delta.target,
                delta.key,
                delta.value,
                delta.replicated,
            ) && canonical.replicated
            {
                self.pending_state_bag_deltas
                    .insert((canonical.target, canonical.key.clone()), canonical);
            }
            if radio {
                self.sync_voice_radio_freq(target);
            }
        } else {
            match self.state_bags.apply_client_write_with_quota(
                sender_id,
                delta.target,
                delta.key,
                delta.value,
                MAX_CLIENT_KEYS_PER_PLAYER,
                MAX_CLIENT_BAG_VALUE_BYTES,
            ) {
                Ok(Some(canonical)) => {
                    if canonical.replicated {
                        self.pending_state_bag_deltas
                            .insert((canonical.target, canonical.key.clone()), canonical);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        security_event = "state_bag_quota_exceeded",
                        %sender_id,
                        identity = %identity_id,
                        %err,
                        "rejected client State Bag write exceeding quota"
                    );
                    if let Some(action) =
                        self.clients.get_mut(&sender_id).map(|_| StrikeAction::Drop)
                    {
                        self.apply_client_strike_action(
                            sender_id,
                            "state bag quota exceeded",
                            action,
                        );
                    }
                }
            }
        }
    }

    fn flush_pending_state_bags(&mut self, now: Instant) {
        if self.pending_state_bag_deltas.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_state_bag_deltas);
        let mut global_pending: Vec<StateBagDelta> = Vec::with_capacity(pending.len());
        let mut bucket_pending: BTreeMap<u32, Vec<StateBagDelta>> = BTreeMap::new();
        let mut private_pending: Vec<(PlayerId, StateBagDelta)> = Vec::new();
        for (_, delta) in pending {
            if let BagTarget::Entity(nid) = delta.target
                && !matches!(delta.value, BagValue::Null)
                && delta.key == WORLD_PROP_META_BAG_KEY
                && let Some(prop) = self.entity_authority.world_prop(nid)
            {
                bucket_pending
                    .entry(prop.routing_bucket)
                    .or_default()
                    .push(delta);
            } else if let BagTarget::Entity(nid) = delta.target
                && !matches!(delta.value, BagValue::Null)
                && delta.key == SERVER_PED_META_BAG_KEY
                && let Some(ped) = self.entity_authority.server_ped(nid)
            {
                bucket_pending
                    .entry(ped.routing_bucket)
                    .or_default()
                    .push(delta);
            } else if let Some(owner) = owner_private_bag_owner(&delta) {
                private_pending.push((owner, delta));
            } else {
                global_pending.push(delta);
            }
        }
        for (owner, delta) in private_pending {
            self.send_owner_private_bag(owner, delta, now);
        }

        let max_body = MAX_PACKET_SIZE.saturating_sub(PACKET_HEADER_SIZE + 2);
        // 1. Broadcast routing-bucket-scoped `WorldProp` state bags strictly to peers in that bucket.
        for (bucket, deltas) in bucket_pending {
            let mut batch: Vec<StateBagDelta> =
                Vec::with_capacity(deltas.len().min(MAX_STATE_BAGS_PER_BATCH));
            let mut batch_bytes = 0usize;
            for delta in deltas {
                let item_bytes = estimate_state_bag_delta_wire_len(&delta);
                if !batch.is_empty()
                    && (batch.len() >= MAX_STATE_BAGS_PER_BATCH
                        || batch_bytes + item_bytes > max_body)
                {
                    let to_send = std::mem::take(&mut batch);
                    batch_bytes = 0;
                    let msg = if to_send.len() == 1 {
                        ReliableMsg::StateBagDelta(to_send.into_iter().next().unwrap())
                    } else {
                        ReliableMsg::StateBagBatch(to_send)
                    };
                    self.broadcast_reliable_in_bucket(bucket, msg, None, now);
                }
                batch_bytes += item_bytes;
                batch.push(delta);
            }
            if !batch.is_empty() {
                let msg = if batch.len() == 1 {
                    ReliableMsg::StateBagDelta(batch.into_iter().next().unwrap())
                } else {
                    ReliableMsg::StateBagBatch(batch)
                };
                self.broadcast_reliable_in_bucket(bucket, msg, None, now);
            }
        }

        // 2. Broadcast global/player/vehicle state bags in MTU-safe `StateBagBatch` datagrams.
        if global_pending.is_empty() {
            return;
        }
        let mut batch: Vec<StateBagDelta> =
            Vec::with_capacity(global_pending.len().min(MAX_STATE_BAGS_PER_BATCH));
        let mut batch_bytes = 0usize;

        for delta in global_pending {
            let item_bytes = estimate_state_bag_delta_wire_len(&delta);
            if !batch.is_empty()
                && (batch.len() >= MAX_STATE_BAGS_PER_BATCH || batch_bytes + item_bytes > max_body)
            {
                let to_send = std::mem::take(&mut batch);
                batch_bytes = 0;
                if to_send.len() == 1 {
                    if let Some(single) = to_send.into_iter().next() {
                        self.broadcast_reliable(ReliableMsg::StateBagDelta(single), None, now);
                    }
                } else {
                    self.broadcast_reliable(ReliableMsg::StateBagBatch(to_send), None, now);
                }
            }
            batch_bytes += item_bytes;
            batch.push(delta);
        }

        if batch.len() == 1 {
            if let Some(single) = batch.into_iter().next() {
                self.broadcast_reliable(ReliableMsg::StateBagDelta(single), None, now);
            }
        } else if !batch.is_empty() {
            self.broadcast_reliable(ReliableMsg::StateBagBatch(batch), None, now);
        }
    }

    fn update_bots(&mut self, now: Instant) {
        if self.bots.is_empty() {
            return;
        }
        let elapsed_s = now.saturating_duration_since(self.started_at).as_secs_f32();
        let tick_ms = self.elapsed_ms_u32(now);

        let first_real_player_pos = self
            .clients
            .values()
            .find(|c| c.has_state && is_valid_crowd_anchor(c.latest_state.pos))
            .map(|c| c.latest_state.pos);

        let anchor_state = self
            .clients
            .values()
            .find(|c| c.has_state)
            .or_else(|| self.clients.values().next())
            .map(|c| c.latest_state.clone())
            .unwrap_or_default();

        let anchor_pos = anchor_state.pos;
        let anchor_heading = anchor_state.heading;
        let anchor_vel = anchor_state.vel;
        let anchor_driving = anchor_state.veh_model != 0 && anchor_state.seat_idx >= 0;

        let orbit_total = self
            .bots
            .values()
            .filter(|b| b.mode == BotMode::Orbit)
            .count()
            .max(1);

        self.scratch_mirror_ids.clear();
        for b in self.bots.values() {
            if b.mode == BotMode::Mirror {
                self.scratch_mirror_ids.push(b.player_id);
            }
        }
        self.scratch_mirror_vehs.clear();
        for i in 0..self.scratch_mirror_ids.len() {
            let bot_id = self.scratch_mirror_ids[i];
            if anchor_driving {
                let net_id = self.ensure_owner_vehicle(bot_id, anchor_state.veh_model);
                self.scratch_mirror_vehs.push((bot_id, net_id));
            } else if self.owner_vehicle.contains_key(&bot_id) {
                self.release_owner_vehicle(bot_id);
            }
        }

        // Driving bots: each keeps its own car (the model it already has, else the anchor's car,
        // else one of the server's cars, so the model exists in this game build). A driving bot
        // waits for a real player with a valid position, so its car never appears at the origin.
        let drive_ids: Vec<PlayerId> = self
            .bots
            .values()
            .filter(|b| {
                b.mode == BotMode::Drive
                    && (b.drive_center.is_some() || first_real_player_pos.is_some())
            })
            .map(|b| b.player_id)
            .collect();
        let drive_total = drive_ids.len().max(1);
        let default_drive_model = if anchor_driving {
            anchor_state.veh_model
        } else {
            self.entity_authority
                .vehicles_slice()
                .iter()
                .find(|v| v.model != 0 && !self.bots.contains_key(&v.owner))
                .map_or(DRIVE_BOT_FALLBACK_MODEL, |v| v.model)
        };
        let mut drive_vehs: Vec<(PlayerId, NetEntityId, u64)> = Vec::with_capacity(drive_ids.len());
        for bot_id in drive_ids {
            let model = self
                .owner_vehicle
                .get(&bot_id)
                .and_then(|net_id| self.vehicles.get(net_id))
                .map(|rec| rec.model)
                .filter(|&m| m != 0)
                .unwrap_or(default_drive_model);
            let net_id = self.ensure_owner_vehicle(bot_id, model);
            drive_vehs.push((bot_id, net_id, model));
        }
        // A mirror bot's car copies the anchor car's rotation and velocities.
        let anchor_motion = anchor_driving
            .then(|| self.entity_authority.vehicle(anchor_state.veh_net_id))
            .flatten()
            .map(|v| (v.rot_quat, v.vel, v.ang_vel, v.steer_angle));
        // (car, pos, rotation, velocity, angular velocity, front-wheel angle) applied once the
        // bots are stepped.
        let mut car_motion: Vec<(NetEntityId, [f32; 3], [f32; 4], [f32; 3], [f32; 3], f32)> =
            Vec::with_capacity(drive_vehs.len() + self.scratch_mirror_vehs.len());

        // Ghost bots replay the anchor player a few seconds late: record the anchor, pick each
        // ghost's sample, and give a ghost that drives its own copy of the car.
        let ghost_ids: Vec<PlayerId> = self
            .bots
            .values()
            .filter(|b| b.mode == BotMode::Ghost)
            .map(|b| b.player_id)
            .collect();
        let mut ghost_plan: Vec<(PlayerId, GhostSample, NetEntityId)> = Vec::new();
        if ghost_ids.is_empty() {
            self.ghost_trail.clear();
        } else {
            let delay = ghost_delay();
            if self.clients.values().any(|c| c.has_state) {
                self.ghost_trail.push_back(GhostSample {
                    at: now,
                    state: anchor_state.clone(),
                    car: anchor_motion,
                });
            }
            let steps = u32::try_from(ghost_ids.len()).unwrap_or(u32::MAX);
            trim_ghost_trail(&mut self.ghost_trail, now, delay.saturating_mul(steps));
            for (k, &bot_id) in (1u32..).zip(ghost_ids.iter()) {
                let Some(sample) =
                    ghost_sample_at(&self.ghost_trail, now, delay.saturating_mul(k)).cloned()
                else {
                    continue;
                };
                let car = if sample.state.veh_model != 0 && sample.state.seat_idx >= 0 {
                    self.ensure_owner_vehicle(bot_id, sample.state.veh_model)
                } else {
                    if self.owner_vehicle.contains_key(&bot_id) {
                        self.release_owner_vehicle(bot_id);
                    }
                    NetEntityId::NONE
                };
                ghost_plan.push((bot_id, sample, car));
            }
        }

        let mut mirror_idx = 0usize;
        let mut orbit_idx = 0usize;
        let mut drive_idx = 0usize;

        for bot in self.bots.values_mut() {
            bot.seq = bot.seq.wrapping_add(1).max(1);
            bot.latest_state.player_id = bot.player_id;
            bot.latest_state.seq = bot.seq;
            bot.latest_state.tick_ms = tick_ms;
            bot.latest_state.ped_model = bot.ped_model;
            bot.latest_state.flags = 0;
            bot.latest_state.seat_idx = -1;
            bot.latest_state.veh_net_id = NetEntityId::NONE;
            bot.latest_state.veh_model = 0;
            bot.latest_state.veh_pos = [0.0; 3];
            bot.latest_state.veh_heading = 0.0;

            match bot.mode {
                BotMode::Mirror => {
                    if anchor_driving {
                        let (sin_h, cos_h) = anchor_state.veh_heading.sin_cos();
                        let lat = 5.0 * (mirror_idx as f32 + 1.0);
                        let veh_pos = [
                            anchor_state.veh_pos[0] + lat * cos_h,
                            anchor_state.veh_pos[1] + lat * sin_h,
                            anchor_state.veh_pos[2],
                        ];
                        bot.latest_state.pos = veh_pos;
                        bot.latest_state.heading = anchor_state.veh_heading;
                        bot.latest_state.vel = anchor_vel;
                        bot.latest_state.flags = player_flags::IN_VEHICLE;
                        bot.latest_state.veh_net_id = self
                            .scratch_mirror_vehs
                            .iter()
                            .find_map(|&(id, nid)| (id == bot.player_id).then_some(nid))
                            .unwrap_or(NetEntityId::NONE);
                        bot.latest_state.veh_model = anchor_state.veh_model;
                        bot.latest_state.veh_pos = veh_pos;
                        bot.latest_state.veh_heading = anchor_state.veh_heading;
                        bot.latest_state.seat_idx = 0;
                        if let Some((rot, vel, ang_vel, steer)) = anchor_motion
                            && bot.latest_state.veh_net_id.is_valid()
                        {
                            car_motion.push((
                                bot.latest_state.veh_net_id,
                                veh_pos,
                                rot,
                                vel,
                                ang_vel,
                                steer,
                            ));
                        }
                    } else {
                        let offset_x = 3.0 * (mirror_idx as f32 + 1.0);
                        bot.latest_state.pos =
                            [anchor_pos[0] + offset_x, anchor_pos[1], anchor_pos[2]];
                        bot.latest_state.heading = anchor_heading;
                        bot.latest_state.vel = anchor_vel;
                    }
                    mirror_idx += 1;
                }
                BotMode::Orbit => {
                    let radius = 4.0f32;
                    let speed = 3.0f32;
                    let omega = speed / radius;
                    let phase = (orbit_idx as f32) * (TAU / orbit_total as f32);
                    let angle = elapsed_s * omega + phase;
                    let (sin_a, cos_a) = angle.sin_cos();
                    let vx = -speed * sin_a;
                    let vy = speed * cos_a;
                    bot.latest_state.pos = [
                        anchor_pos[0] + radius * cos_a,
                        anchor_pos[1] + radius * sin_a,
                        anchor_pos[2],
                    ];
                    bot.latest_state.vel = [vx, vy, 0.0];
                    // host engine forward vector is (-sin(h), cos(h)): 0 = +Y North, +PI/2 = -X West.
                    bot.latest_state.heading = (-vx).atan2(vy);
                    orbit_idx += 1;
                }
                BotMode::Drive => {
                    let fixed = drive_bot_fixed_center();
                    if let (Some(c), Some(_)) = (fixed, first_real_player_pos) {
                        bot.drive_center = Some(c);
                    }
                    let center = match (bot.drive_center, first_real_player_pos) {
                        (Some(c), Some(_)) if fixed.is_some() => c,
                        (Some(c), Some(p))
                            if (c[0] - p[0]).hypot(c[1] - p[1]) > DRIVE_BOT_RECENTER_M =>
                        {
                            bot.drive_center = Some(p);
                            p
                        }
                        (Some(c), _) => c,
                        (None, Some(p)) => {
                            bot.drive_center = Some(p);
                            p
                        }
                        // No real player to drive around yet: stay hidden (not ready).
                        (None, None) => {
                            drive_idx += 1;
                            continue;
                        }
                    };
                    let (radius, speed) = (DRIVE_BOT_RADIUS_M, DRIVE_BOT_SPEED_MPS);
                    let omega = speed / radius;
                    let phase = (drive_idx as f32) * (TAU / drive_total as f32);
                    let angle = elapsed_s * omega + phase;
                    let (sin_a, cos_a) = angle.sin_cos();
                    let veh_pos = [
                        center[0] + radius * cos_a,
                        center[1] + radius * sin_a,
                        center[2] - DRIVE_BOT_CAR_BELOW_PED_M,
                    ];
                    let vel = [-speed * sin_a, speed * cos_a, 0.0];
                    // Forward is (-sin(h), cos(h)), as for the orbit bot.
                    let heading = (-vel[0]).atan2(vel[1]);
                    let (sin_h, cos_h) = (heading * 0.5).sin_cos();
                    let (net_id, model) = drive_vehs
                        .iter()
                        .find_map(|&(id, nid, m)| (id == bot.player_id).then_some((nid, m)))
                        .unwrap_or((NetEntityId::NONE, 0));
                    bot.latest_state.pos = veh_pos;
                    bot.latest_state.heading = heading;
                    bot.latest_state.vel = vel;
                    if net_id.is_valid() {
                        bot.latest_state.flags = player_flags::IN_VEHICLE;
                        bot.latest_state.veh_net_id = net_id;
                        bot.latest_state.veh_model = model;
                        bot.latest_state.veh_pos = veh_pos;
                        bot.latest_state.veh_heading = heading;
                        bot.latest_state.seat_idx = 0;
                        car_motion.push((
                            net_id,
                            veh_pos,
                            [0.0, 0.0, sin_h, cos_h],
                            vel,
                            [0.0, 0.0, omega],
                            (DRIVE_BOT_WHEELBASE_M / radius).atan(),
                        ));
                    }
                    drive_idx += 1;
                }
                BotMode::Hop => {
                    // In front of where the anchor player stopped (so in their camera's view),
                    // facing them.
                    let stopped = anchor_vel[0].hypot(anchor_vel[1]) < 0.3;
                    let (sin_h, cos_h) = anchor_heading.sin_cos();
                    let ahead = |p: [f32; 3]| {
                        [
                            p[0] - sin_h * HOP_BOT_AHEAD_M,
                            p[1] + cos_h * HOP_BOT_AHEAD_M,
                            p[2],
                        ]
                    };
                    let spot = match (bot.drive_center, first_real_player_pos) {
                        (Some(c), Some(p))
                            if stopped && (c[0] - p[0]).hypot(c[1] - p[1]) > HOP_BOT_RECENTER_M =>
                        {
                            let s = ahead(p);
                            bot.drive_center = Some(s);
                            s
                        }
                        (Some(c), _) => c,
                        (None, Some(p)) => {
                            let s = ahead(p);
                            bot.drive_center = Some(s);
                            s
                        }
                        (None, None) => continue,
                    };
                    let (up, vz) = hop_bot_height(elapsed_s);
                    bot.latest_state.pos = [spot[0], spot[1], spot[2] + up];
                    bot.latest_state.vel = [0.0, 0.0, vz];
                    bot.latest_state.heading = (anchor_heading + std::f32::consts::PI)
                        .rem_euclid(TAU)
                        - std::f32::consts::PI;
                }
                BotMode::Ghost => {
                    let Some((_, sample, car)) =
                        ghost_plan.iter().find(|(id, _, _)| *id == bot.player_id)
                    else {
                        continue;
                    };
                    let (seq, tick) = (bot.latest_state.seq, bot.latest_state.tick_ms);
                    bot.latest_state = sample.state.clone();
                    bot.latest_state.player_id = bot.player_id;
                    bot.latest_state.seq = seq;
                    bot.latest_state.tick_ms = tick;
                    bot.latest_state.veh_net_id = *car;
                    if sample.state.ped_model != 0 {
                        bot.ped_model = sample.state.ped_model;
                    }
                    bot.drive_center = Some(sample.state.pos);
                    if car.is_valid()
                        && let Some((rot, vel, ang_vel, steer)) = sample.car
                    {
                        car_motion.push((*car, sample.state.veh_pos, rot, vel, ang_vel, steer));
                    }
                }
                BotMode::Crowd => {
                    bot.roam.step(now, first_real_player_pos);
                    if bot.roam.is_anchored() {
                        bot.latest_state.pos = bot.roam.pos;
                        bot.latest_state.vel = bot.roam.vel;
                        bot.latest_state.heading = bot.roam.heading;
                    }
                }
            }
        }
        for (net_id, pos, rot, vel, ang_vel, steer) in car_motion {
            let _ = self
                .entity_authority
                .set_server_driven_motion(net_id, pos, rot, vel, ang_vel, steer);
        }
        // Ghosts wear the anchor player's clothes (the character bag), sent only when it changes.
        if !ghost_ids.is_empty()
            && let Some(anchor_id) = self
                .clients
                .values()
                .find(|c| c.has_state)
                .map(|c| c.player_id)
            && let Some(look) = self
                .state_bags
                .get(BagTarget::Player(anchor_id), CHARACTER_BAG_KEY)
                .cloned()
        {
            for &ghost in &ghost_ids {
                if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
                    BagTarget::Player(ghost),
                    CHARACTER_BAG_KEY,
                    look.clone(),
                    true,
                ) {
                    self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);
                }
            }
        }
        // Record bot positions in lag-compensation history so shots at bots validate accurately (`P0-13`).
        let bot_now_ms = self.elapsed_ms_u32(now);
        for bot in self.bots.values() {
            if bot.is_ready_for_snapshot() {
                self.lag_comp
                    .record_sample(bot.player_id, bot_now_ms, bot.latest_state.pos);
            }
        }
    }

    fn ensure_owner_vehicle(&mut self, owner: PlayerId, model: u64) -> NetEntityId {
        let (bucket, pos, heading) = self
            .clients
            .get(&owner)
            .map(|c| (c.routing_bucket, c.latest_state.pos, c.latest_state.heading))
            .or_else(|| {
                self.bots
                    .get(&owner)
                    .map(|b| (b.routing_bucket, b.latest_state.pos, b.latest_state.heading))
            })
            .unwrap_or((DEFAULT_ROUTING_BUCKET, [0.0; 3], 0.0));

        // Unify driver `StateSnapshot.veh_net_id` and `VehicleSnapshot.net_id` under `EntityAuthority` (`P0-08`).
        if let Ok(net_id) = self.entity_authority.ensure_driver_vehicle(
            owner,
            bucket,
            model,
            pos,
            heading,
            &mut self.next_vehicle_id,
        ) {
            self.owner_vehicle.insert(owner, net_id);
            self.vehicles.insert(net_id, VehicleRecord { owner, model });
            return net_id;
        }

        let net_id = match self.owner_vehicle.get(&owner).copied() {
            Some(existing)
                if self
                    .vehicles
                    .get(&existing)
                    .is_some_and(|v| v.model == model) =>
            {
                existing
            }
            Some(old) => {
                self.vehicles.remove(&old);
                let id = self.alloc_vehicle_id();
                self.owner_vehicle.insert(owner, id);
                id
            }
            None => {
                let id = self.alloc_vehicle_id();
                self.owner_vehicle.insert(owner, id);
                id
            }
        };
        self.vehicles.insert(net_id, VehicleRecord { owner, model });
        net_id
    }

    fn script_owns_respawn(&mut self, player_id: PlayerId) -> bool {
        self.script_revived_in_hook.remove(&player_id)
            || ["player:downed", "death:respawnPending"].iter().any(|key| {
                matches!(
                    self.state_bags.get(BagTarget::Player(player_id), key),
                    Some(BagValue::Bool(true))
                )
            })
    }

    fn trigger_server_respawn(&mut self, player_id: PlayerId, now: Instant) {
        let Some(ped_model) = self.clients.get(&player_id).map(|c| c.ped_model) else {
            return;
        };
        let respawn = self.world_state.build_respawn(player_id, ped_model);
        self.anticheat_v2
            .grant_teleport_grace(player_id, respawn.pos, now, RESPAWN_TELEPORT_GRACE);
        self.lag_comp.reset_player_health(player_id, respawn.health);
        self.anticheat_v2.record_authorized_heal(
            player_id,
            respawn.health.round().clamp(0.0, f32::from(u16::MAX)) as u16,
        );
        if let Some(client) = self.clients.get_mut(&player_id) {
            client
                .guard
                .grant_teleport_grace(now + Duration::from_secs(5));
            client.guard.reset_accepted_pos(respawn.pos, now);
            client.latest_state.pos = respawn.pos;
            client.latest_state.heading = respawn.heading;
            client.latest_state.vel = [0.0; 3];
            client.has_state = true;
        }
        let now_ms = self.elapsed_ms_u32(now);
        self.lag_comp.record_sample(player_id, now_ms, respawn.pos);
        let bucket = self
            .clients
            .get(&player_id)
            .map_or(DEFAULT_ROUTING_BUCKET, |c| c.routing_bucket);
        self.broadcast_reliable_in_bucket(bucket, ReliableMsg::ServerRespawn(respawn), None, now);
    }

    fn step_world_sync(&mut self, now: Instant) {
        let now_ms = self.elapsed_ms_u32(now);
        self.scratch_player_positions.clear();
        for c in self.clients.values() {
            if c.has_state {
                self.scratch_player_positions.push((
                    c.player_id,
                    c.latest_state.pos,
                    c.routing_bucket,
                ));
            }
        }

        for &(pid, pos, _) in &self.scratch_player_positions {
            self.lag_comp.record_sample(pid, now_ms, pos);
        }

        if !self.entity_authority.is_empty()
            || self.entity_authority.server_ped_count() > 0
            || self.entity_authority.world_prop_count() > 0
        {
            if self.config.onesync_population_mode == OneSyncPopulationMode::Infinity {
                let epoch_transfers = self
                    .entity_authority
                    .check_infinity_migrations_with_epoch(&self.scratch_player_positions);
                for transfer in epoch_transfers {
                    self.onesync_epoch_migrations_total =
                        self.onesync_epoch_migrations_total.saturating_add(1);
                    let bucket = self.entity_authority.bucket_of(transfer.net_id);
                    self.broadcast_reliable_in_bucket(
                        bucket,
                        ReliableMsg::OwnershipTransfer(OwnershipTransfer {
                            net_id: transfer.net_id,
                            old_owner: transfer.old_owner,
                            new_owner: transfer.new_owner,
                            reason: transfer.reason,
                        }),
                        None,
                        now,
                    );
                }
            } else if !self.entity_authority.is_empty() {
                self.entity_authority
                    .check_distance_migrations_in_bucket_into(
                        &self.scratch_player_positions,
                        &mut self.scratch_migrations,
                    );
                if !self.scratch_migrations.is_empty() {
                    let mut migrations = std::mem::take(&mut self.scratch_migrations);
                    for transfer in migrations.drain(..) {
                        let bucket = self.entity_authority.bucket_of(transfer.net_id);
                        self.broadcast_reliable_in_bucket(
                            bucket,
                            ReliableMsg::OwnershipTransfer(transfer),
                            None,
                            now,
                        );
                    }
                    self.scratch_migrations = migrations;
                }
            }
        }

        // V3 OneSync Infinity spatial hash grid + 4-tier LOD + ScopeDelta dispatch.
        self.step_onesync_spatial_scope(now);

        if self
            .world_state
            .advance_clock(self.tick_interval.as_secs_f32())
            && !self.clients.is_empty()
        {
            self.broadcast_reliable(
                ReliableMsg::WorldEnvState(self.world_state.env().clone()),
                None,
                now,
            );
        }

        if !self.resource_mgr.catalog().running().is_empty() {
            self.sync_script_snapshot();
            let dt_ms = self.tick_interval.as_millis().min(u128::from(u32::MAX)) as u32;
            if let Err(err) = self.resource_mgr.tick(dt_ms) {
                tracing::debug!(%err, "Lua resource tick isolated error");
            }
            self.flush_script_outputs(now);
        }
    }

    /// Rebuilds the V3 OneSync Infinity 80 m spatial hash grid, computes per-observer
    /// capped 4-tier LOD scopes, dispatches `entityEnteredScope`/`entityLeftScope` Lua
    /// server hooks, and sends optional LMP3 scope/telemetry events to negotiated V3 peers
    /// without altering legacy V2 snapshots.
    fn step_onesync_spatial_scope(&mut self, now: Instant) {
        const PLAYER_SCOPE_TAG: u32 = 0x8000_0000;

        self.scratch_scoped_entities.clear();
        for c in self.clients.values() {
            if !c.has_state {
                continue;
            }
            self.scratch_scoped_entities.push(ScopedEntity {
                entity_id: u32::from(c.player_id.raw()) | PLAYER_SCOPE_TAG,
                kind: ScopedEntityKind::Player,
                pos: c.latest_state.pos,
                routing_bucket: c.routing_bucket,
                voice_active: false,
                combat_relevant: false,
                owner_player: Some(c.player_id),
            });
        }
        for bot in self.bots.values() {
            if !bot.is_ready_for_snapshot() {
                continue;
            }
            self.scratch_scoped_entities.push(ScopedEntity {
                entity_id: u32::from(bot.player_id.raw()) | PLAYER_SCOPE_TAG,
                kind: ScopedEntityKind::Ped,
                pos: bot.latest_state.pos,
                routing_bucket: bot.routing_bucket,
                voice_active: false,
                combat_relevant: false,
                owner_player: None,
            });
        }
        for veh in self.entity_authority.vehicles_slice() {
            self.scratch_scoped_entities.push(ScopedEntity {
                entity_id: veh.net_id.raw() & !PLAYER_SCOPE_TAG,
                kind: ScopedEntityKind::Vehicle,
                pos: veh.pos,
                routing_bucket: self.entity_authority.bucket_of(veh.net_id),
                voice_active: false,
                combat_relevant: false,
                owner_player: None,
            });
        }
        for ped in self.entity_authority.server_peds() {
            self.scratch_scoped_entities.push(ScopedEntity {
                entity_id: ped.net_id.raw() & !PLAYER_SCOPE_TAG,
                kind: ScopedEntityKind::Ped,
                pos: ped.pos,
                routing_bucket: ped.routing_bucket,
                voice_active: false,
                combat_relevant: false,
                owner_player: None,
            });
        }
        for prop in self.entity_authority.world_props() {
            self.scratch_scoped_entities.push(ScopedEntity {
                entity_id: prop.net_id.raw() & !PLAYER_SCOPE_TAG,
                kind: ScopedEntityKind::Prop,
                pos: prop.pos,
                routing_bucket: prop.routing_bucket,
                voice_active: false,
                combat_relevant: false,
                owner_player: None,
            });
        }

        self.spatial_grid.rebuild(&self.scratch_scoped_entities);

        let caps = ScopeCaps::default();
        let observers: Vec<(PlayerId, [f32; 3], [f32; 3], u32, Lmp3Capabilities)> = self
            .clients
            .values()
            .filter(|c| c.has_state)
            .map(|c| {
                (
                    c.player_id,
                    c.latest_state.pos,
                    c.latest_state.vel,
                    c.routing_bucket,
                    c.negotiated_lmp3_caps,
                )
            })
            .collect();

        let mut near_total = 0usize;
        let mut mid_total = 0usize;
        let mut far_total = 0usize;
        // Each hook dispatch locks the bridge and every VM; only dispatch scope hooks a resource
        // actually handles (scope-01).
        let has_enter_hook = self
            .resource_mgr
            .has_server_hook_handler(EVENT_ENTITY_ENTERED_SCOPE);
        let has_leave_hook = self
            .resource_mgr
            .has_server_hook_handler(EVENT_ENTITY_LEFT_SCOPE);
        let mut lua_dispatched = false;

        for (observer, obs_pos, obs_vel, obs_bucket, lmp3_caps) in observers {
            let delta = self.spatial_grid.compute_observer_scope(
                observer,
                obs_pos,
                obs_bucket,
                caps,
                &mut self.scratch_scope_entries,
            );
            for entry in &self.scratch_scope_entries {
                match entry.tier {
                    LodTier::Near => near_total += 1,
                    LodTier::Mid => mid_total += 1,
                    LodTier::Far => far_total += 1,
                    LodTier::Culled => {}
                }
            }

            if !delta.is_empty() {
                self.onesync_scope_enters_total = self
                    .onesync_scope_enters_total
                    .saturating_add(delta.entered.len() as u64);
                self.onesync_scope_leaves_total = self
                    .onesync_scope_leaves_total
                    .saturating_add(delta.left.len() as u64);

                if has_enter_hook {
                    for &ent_id in &delta.entered {
                        let raw_id = ent_id & !PLAYER_SCOPE_TAG;
                        let _ = self.resource_mgr.dispatch_server_hook(
                            EVENT_ENTITY_ENTERED_SCOPE,
                            None,
                            vec![
                                ScriptValue::Int(i64::from(observer.raw())),
                                ScriptValue::Int(i64::from(raw_id)),
                            ],
                        );
                        lua_dispatched = true;
                    }
                }
                if has_leave_hook {
                    for &ent_id in &delta.left {
                        let raw_id = ent_id & !PLAYER_SCOPE_TAG;
                        let _ = self.resource_mgr.dispatch_server_hook(
                            EVENT_ENTITY_LEFT_SCOPE,
                            None,
                            vec![
                                ScriptValue::Int(i64::from(observer.raw())),
                                ScriptValue::Int(i64::from(raw_id)),
                            ],
                        );
                        lua_dispatched = true;
                    }
                }

                // V3 peers advertising `SCOPE_EVENTS` receive compact scope transition notifications.
                if lmp3_caps.contains(Lmp3Capabilities::SCOPE_EVENTS) {
                    for payload in
                        scope_event_payloads(self.server_tick, &delta.entered, &delta.left)
                    {
                        let _ = self.queue_client_reliable(
                            observer,
                            ReliableLane::Events,
                            ReliableMsg::NetEvent {
                                sender_id: PlayerId::NONE,
                                target: EventTarget::Player(observer),
                                name: EVENT_LMP3_SCOPE.to_owned(),
                                payload,
                            },
                            now,
                        );
                    }
                }
            }

            // V3 peers advertising `DELTA_BITPACK` additionally receive compact quantized LMP3 telemetry.
            if lmp3_caps.contains(Lmp3Capabilities::DELTA_BITPACK)
                && self.server_tick.is_multiple_of(10)
            {
                let [qvx, qvy, qvz] = pack_vel_16(obs_vel).unwrap_or([0, 0, 0]);
                let payload = format!(
                    r#"{{"tick":{},"caps":"0x{:x}","scoped":{},"qvel":[{},{},{}]}}"#,
                    self.server_tick,
                    lmp3_caps.bits(),
                    self.scratch_scope_entries.len(),
                    qvx,
                    qvy,
                    qvz,
                )
                .into_bytes();
                let _ = self.queue_client_reliable(
                    observer,
                    ReliableLane::Events,
                    ReliableMsg::NetEvent {
                        sender_id: PlayerId::NONE,
                        target: EventTarget::Player(observer),
                        name: EVENT_LMP3_TELEMETRY.to_owned(),
                        payload,
                    },
                    now,
                );
            }
        }

        self.onesync_last_near_count = near_total;
        self.onesync_last_mid_count = mid_total;
        self.onesync_last_far_count = far_total;

        if lua_dispatched {
            self.flush_script_outputs(now);
        }
    }

    /// Returns the negotiated LMP3 capability bitmask for `player_id` (`NONE` for legacy V2 peers).
    pub fn client_lmp3_caps(&self, player_id: PlayerId) -> Option<Lmp3Capabilities> {
        self.clients.get(&player_id).map(|c| c.negotiated_lmp3_caps)
    }

    /// Build descriptor a connected client sent, or `None` when it predates the exchange.
    pub fn client_build_info(&self, player_id: PlayerId) -> Option<&BuildInfo> {
        self.clients
            .get(&player_id)
            .and_then(|c| c.build_info.as_ref())
    }

    /// Applies a vehicle update guarded by monotonic `owner_epoch`, rejecting stale epochs cleanly.
    /// Not on the live packet path: the LMP2 wire carries no epoch, so live updates are guarded by
    /// owner-id equality only and `stale_epoch_rejects_total` stays 0 in production (epoch-01).
    pub fn apply_vehicle_update_with_epoch(
        &mut self,
        sender: PlayerId,
        epoch: u32,
        state: VehicleState,
        dt_s: f32,
    ) -> Result<(NetEntityId, u32), VehicleAuthError> {
        let (bucket, pos) = match self.clients.get(&sender) {
            Some(c) => (c.routing_bucket, c.has_state.then_some(c.latest_state.pos)),
            None => return Err(VehicleAuthError::NotOwner(PlayerId::NONE)),
        };
        let res = self.entity_authority.apply_vehicle_update_with_epoch(
            sender,
            bucket,
            pos,
            epoch,
            state,
            dt_s,
            &mut self.next_vehicle_id,
        );
        if matches!(res, Err(VehicleAuthError::StaleEpoch { .. })) {
            self.onesync_stale_epoch_rejects_total =
                self.onesync_stale_epoch_rejects_total.saturating_add(1);
        }
        res
    }

    /// Applies a `ServerPed` transform update guarded by monotonic `owner_epoch`.
    /// Not on the live packet path (no epoch on the wire); see `apply_vehicle_update_with_epoch`.
    pub fn apply_ped_state_with_epoch(
        &mut self,
        net_id: NetEntityId,
        sender: PlayerId,
        epoch: u32,
        pos: [f32; 3],
        heading: f32,
    ) -> Result<u32, VehicleAuthError> {
        let res = self
            .entity_authority
            .apply_ped_state_with_epoch(net_id, sender, epoch, pos, heading);
        if matches!(res, Err(VehicleAuthError::StaleEpoch { .. })) {
            self.onesync_stale_epoch_rejects_total =
                self.onesync_stale_epoch_rejects_total.saturating_add(1);
        }
        res
    }

    /// Formats live OneSync Infinity spatial grid & epoch-migration stats as JSON for `GET /v1/onesync`.
    pub fn onesync_stats_json(&self) -> String {
        let lmp3_clients = self
            .clients
            .values()
            .filter(|c| !c.negotiated_lmp3_caps.is_empty())
            .count();
        format!(
            r#"{{"mode":"{}","entities":{},"cells":{},"population_zones":{},"near_scoped":{},"mid_scoped":{},"far_scoped":{},"scope_enters_total":{},"scope_leaves_total":{},"epoch_migrations_total":{},"stale_epoch_rejects_total":{},"max_peds_cap":{},"max_vehicles_cap":{},"lmp3_clients":{},"v2_clients":{}}}"#,
            self.config.onesync_population_mode,
            self.spatial_grid.entity_count(),
            self.spatial_grid.cell_count(),
            self.zone_pop_owner.zone_count(),
            self.onesync_last_near_count,
            self.onesync_last_mid_count,
            self.onesync_last_far_count,
            self.onesync_scope_enters_total,
            self.onesync_scope_leaves_total,
            self.onesync_epoch_migrations_total,
            self.onesync_stale_epoch_rejects_total,
            crate::interest::DEFAULT_MAX_SCOPED_PEDS,
            crate::interest::DEFAULT_MAX_SCOPED_VEHICLES,
            lmp3_clients,
            self.clients.len().saturating_sub(lmp3_clients),
        )
    }

    /// Grants a server-authorized teleport grace window in Anti-Cheat v2 so legitimate spawns
    /// and teleports produce 0 false positives.
    pub fn grant_anticheat_teleport_grace(
        &mut self,
        player_id: PlayerId,
        target_pos: [f32; 3],
        now: Instant,
    ) {
        self.anticheat_v2
            .grant_teleport_grace(player_id, target_pos, now, DEFAULT_TELEPORT_GRACE);
    }

    /// Mutable access to the keyed BLAKE3 `SaltedBanMatcher` for tests/admin tooling.
    pub fn salted_bans_mut(&mut self) -> &mut SaltedBanMatcher {
        &mut self.salted_bans
    }

    /// Read-only access to the 3-minute crash-grace slot table.
    pub fn queue_grace(&self) -> &QueueGraceTable {
        &self.queue_grace
    }

    /// Read-only access to recent Anti-Cheat v2 findings.
    pub fn anticheat_findings(&self) -> &VecDeque<AntiCheatViolationRecord> {
        &self.anticheat_findings
    }

    /// Records an Anti-Cheat v2 finding, captures anonymized `.ampcap` clip metadata, and
    /// enforces the configured [`AntiCheatAction`]. Returns `true` if the offending packet
    /// should be dropped/rejected.
    fn record_anticheat_finding(&mut self, finding: AntiCheatFinding, now: Instant) -> bool {
        if finding.action == AntiCheatAction::Drop {
            return true;
        }
        self.anticheat_violations_total = self.anticheat_violations_total.saturating_add(1);
        // Throttle the side effects (log, audit append, clip thread + file, findings ring) to one
        // per (player, rule) per window. Enforcement below always runs.
        const EMIT_WINDOW: Duration = Duration::from_secs(5);
        let key = (finding.player_id, finding.rule);
        let throttled = self
            .anticheat_last_emit
            .get(&key)
            .is_some_and(|&t| now.saturating_duration_since(t) < EMIT_WINDOW);
        if !throttled {
            self.anticheat_last_emit.insert(key, now);
            self.emit_anticheat_finding(&finding);
        }
        self.enforce_anticheat_finding(finding, now)
    }

    fn emit_anticheat_finding(&mut self, finding: &AntiCheatFinding) {
        /// Max auto clips kept in `pcap_dir`; further clips are skipped until old ones age out.
        const MAX_AC_CLIPS: usize = 500;
        /// Auto clips older than this are deleted before a new clip is written.
        const AC_CLIP_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
        let unix_secs = BanList::now_unix_secs();

        // Auto-capture anonymized .ampcap clip metadata (never fails or blocks tick).
        let clip_name = format!(
            "ac-clip-slot{}-{:?}-{}.ampcap",
            finding.player_id.raw(),
            finding.rule,
            unix_secs
        );
        // The clip is reported (`clip_path`) only after its background write succeeded, which
        // `poll_written_clips` picks up; a player with no recorded frames gets no clip.
        let has_frames = self
            .pcap_recorder
            .ring
            .iter()
            .any(|r| r.anon_slot_id == finding.player_id.raw());
        let pending_clip = if has_frames {
            let bytes = self
                .pcap_recorder
                .encode_ampcap(Some(finding.player_id.raw()));
            let pcap_dir = self.config.pcap_dir.clone();
            let full_path = pcap_dir.join(&clip_name);
            let out_path = full_path.to_string_lossy().into_owned();
            let done_tx = self.clip_written_tx.clone();
            let done_path = out_path.clone();
            // Dispatch .ampcap clip write asynchronously off the UDP tick thread.
            let spawned = std::thread::Builder::new()
                .name("am-pcap-clip".to_owned())
                .spawn(move || {
                    if std::fs::create_dir_all(&pcap_dir).is_err() {
                        return;
                    }
                    let kept = prune_ac_clips(&pcap_dir, AC_CLIP_MAX_AGE);
                    if kept < MAX_AC_CLIPS && std::fs::write(&full_path, &bytes).is_ok() {
                        let _ = done_tx.send(done_path);
                    }
                });
            spawned.is_ok().then_some(out_path)
        } else {
            None
        };
        if pending_clip.is_some() {
            self.pcap_recorder.clips_captured = self.pcap_recorder.clips_captured.saturating_add(1);
        }

        let rule_str = format!("{:?}", finding.rule);
        let action_str = format!("{:?}", finding.action);
        tracing::warn!(
            security_event = "anticheat_v2_finding",
            player_id = %finding.player_id,
            rule = %rule_str,
            action = %action_str,
            detail = %finding.detail,
            clip = ?pending_clip,
            "Anti-Cheat v2 violation recorded"
        );
        self.audit_log.record(
            "anticheat_v2",
            &action_str,
            finding.player_id.to_string(),
            format!("{rule_str}: {}", finding.detail),
        );

        while self.anticheat_findings.len() >= 128 {
            self.anticheat_findings.pop_front();
        }
        self.anticheat_findings.push_back(AntiCheatViolationRecord {
            unix_secs,
            player_id: finding.player_id,
            rule: rule_str,
            action: action_str,
            detail: finding.detail.clone(),
            clip_path: None,
            pending_clip,
        });
    }

    /// Attaches every anticheat clip whose background write has finished to its finding.
    fn poll_written_clips(&mut self) {
        while let Ok(path) = self.clip_written_rx.try_recv() {
            if let Some(rec) = self
                .anticheat_findings
                .iter_mut()
                .find(|r| r.pending_clip.as_deref() == Some(path.as_str()))
            {
                rec.pending_clip = None;
                rec.clip_path = Some(path);
            }
        }
    }

    fn enforce_anticheat_finding(&mut self, finding: AntiCheatFinding, now: Instant) -> bool {
        match finding.action {
            AntiCheatAction::Log | AntiCheatAction::Warn => false,
            AntiCheatAction::Drop => true,
            AntiCheatAction::Snapback => {
                if let Some(snap_pos) = finding.snapback_pos {
                    let heading = self
                        .clients
                        .get(&finding.player_id)
                        .map_or(0.0, |c| c.latest_state.heading);
                    self.anticheat_v2.record_snapback(
                        finding.player_id,
                        snap_pos,
                        now,
                        DEFAULT_TELEPORT_GRACE,
                    );
                    let _ = self.queue_client_reliable(
                        finding.player_id,
                        ReliableLane::Events,
                        ReliableMsg::ForceTeleport(ForceTeleport {
                            pos: snap_pos,
                            heading,
                            reason: "anticheat_v2 snapback".to_owned(),
                        }),
                        now,
                    );
                }
                true
            }
            AntiCheatAction::Kick => {
                self.remove_client(
                    finding.player_id,
                    &format!("Kicked by the anticheat ({})", finding.rule.player_facing()),
                    now,
                );
                true
            }
            AntiCheatAction::Ban => {
                if let Some(c) = self.clients.get(&finding.player_id) {
                    let id_str = c.identity_id.as_str().to_owned();
                    let ip = canonicalize_ip(c.addr.ip());
                    let reason = format!("by the anticheat ({})", finding.rule.player_facing());
                    self.salted_bans
                        .add_ban_tokens(&id_str, &reason, &[id_str.as_str()]);
                    self.bans.add_ban(BanEntry {
                        identity_id: Some(id_str),
                        ip: Some(ip),
                        reason: reason.clone(),
                        created_unix_secs: BanList::now_unix_secs(),
                        expires_unix_secs: None,
                    });
                    self.persist_bans();
                    self.remove_client(finding.player_id, &format!("banned: {reason}"), now);
                }
                true
            }
        }
    }

    /// Starts anonymized `.ampcap` packet recording (all players or a single `filter_player`).
    pub fn start_pcap(&mut self, filter_player: Option<PlayerId>, now: Instant) -> String {
        let start_us = now
            .saturating_duration_since(self.started_at)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        self.pcap_recorder.start(filter_player, start_us);
        match filter_player {
            Some(pid) => format!("Started .ampcap recording for player {pid}"),
            None => "Started .ampcap recording for all players".to_owned(),
        }
    }

    /// Stops `.ampcap` recording and writes the anonymized `AMPCAP01` capture file to `pcap_dir`.
    pub fn stop_pcap(&mut self) -> Result<String, String> {
        let bytes = self.pcap_recorder.finish_recording();
        std::fs::create_dir_all(&self.config.pcap_dir)
            .map_err(|e| format!("create pcap_dir '{}': {e}", self.config.pcap_dir.display()))?;
        let ts = BanList::now_unix_secs();
        let path = self.config.pcap_dir.join(format!("capture-{ts}.ampcap"));
        std::fs::write(&path, &bytes).map_err(|e| format!("write '{}': {e}", path.display()))?;
        let display = path.to_string_lossy().into_owned();
        self.pcap_recorder.last_written_path = Some(display.clone());
        Ok(display)
    }

    /// Performs an online SQLite hot backup via [`backup_sqlite_database`] into `config.backup_dir`.
    pub fn trigger_backup(&mut self) -> Result<String, String> {
        if let Some(db) = &self.db {
            db.flush()?;
        }
        let Some(db_path) = self.config.db_path.as_deref() else {
            return Err("no SQLite database path configured (db_path is None)".to_owned());
        };
        let out_path = backup_sqlite_database(db_path, &self.config.backup_dir)?;
        let display = out_path.to_string_lossy().into_owned();
        self.last_backup_path = Some(display.clone());
        Ok(display)
    }

    /// Formats live Anti-Cheat v2 status, policy, recent violations, and pcap state as JSON
    /// for `GET /v1/anticheat`.
    pub fn anticheat_status_json(&self) -> String {
        let mut recent_json = String::from("[");
        for (i, rec) in self.anticheat_findings.iter().rev().take(32).enumerate() {
            if i > 0 {
                recent_json.push(',');
            }
            let clip_json = match &rec.clip_path {
                Some(p) => format!(r#""{}""#, escape_json_str(p)),
                None => "null".to_owned(),
            };
            recent_json.push_str(&format!(
                r#"{{"unix_secs":{},"player_id":{},"rule":"{}","action":"{}","detail":"{}","clip_path":{}}}"#,
                rec.unix_secs,
                rec.player_id.raw(),
                escape_json_str(&rec.rule),
                escape_json_str(&rec.action),
                escape_json_str(&rec.detail),
                clip_json,
            ));
        }
        recent_json.push(']');
        let last_pcap = match &self.pcap_recorder.last_written_path {
            Some(p) => format!(r#""{}""#, escape_json_str(p)),
            None => "null".to_owned(),
        };
        let last_backup = match &self.last_backup_path {
            Some(p) => format!(r#""{}""#, escape_json_str(p)),
            None => "null".to_owned(),
        };
        let pol = self.anticheat_v2.policy();
        format!(
            r#"{{"enabled":{},"violations_total":{},"salted_ban_records":{},"pcap_active":{},"pcap_clips_captured":{},"last_pcap_path":{},"last_backup_path":{},"policy":{{"movement_speed":"{:?}","movement_acceleration":"{:?}","teleport":"{:?}","fire_rate":"{:?}","weapon_range":"{:?}","godmode":"{:?}","entity_spam":"{:?}"}},"recent":{}}}"#,
            self.config.anticheat.enabled,
            self.anticheat_violations_total,
            self.salted_bans.len(),
            self.pcap_recorder.active,
            self.pcap_recorder.clips_captured,
            last_pcap,
            last_backup,
            pol.movement_speed,
            pol.movement_acceleration,
            pol.teleport,
            pol.fire_rate,
            pol.weapon_range,
            pol.godmode,
            pol.entity_spam,
            recent_json,
        )
    }

    /// Drains up to [`JOIN_DRAIN_PER_TICK`] queued post-join reliable messages per client per tick
    /// so 64-player servers with large state-bag tables never overflow `ReplayWindow` (256) on join.
    fn drain_pending_join_msgs(&mut self, now: Instant) {
        let mut to_send: Vec<(PlayerId, ReliableMsg)> = Vec::new();
        for c in self.clients.values_mut() {
            if c.pending_join_msgs.is_empty() {
                continue;
            }
            for _ in 0..JOIN_DRAIN_PER_TICK {
                let Some(msg) = c.pending_join_msgs.pop_front() else {
                    break;
                };
                to_send.push((c.player_id, msg));
            }
        }
        for (pid, msg) in to_send {
            let _ = self.queue_client_reliable(pid, ReliableLane::Events, msg, now);
        }
    }

    /// Tells each client that has a deleted vehicle to drop it now, instead of after its 10 s
    /// stale timeout: one reliable event per client and tick (more only past 224 vehicles).
    fn flush_vehicle_removals(&mut self, now: Instant) {
        if self.pending_vehicle_removals.is_empty() {
            return;
        }
        let removed = std::mem::take(&mut self.pending_vehicle_removals);
        let tick = self.server_tick;
        let mut sends: Vec<(PlayerId, Vec<u8>)> = Vec::new();
        for c in self.clients.values_mut() {
            let mut had: Vec<NetEntityId> = Vec::new();
            for &id in &removed {
                if c.seen_vehicles.contains(id.raw()) {
                    c.seen_vehicles.remove(id.raw());
                    had.push(id);
                }
            }
            for chunk in had.chunks(MAX_VEHICLES_REMOVED_PER_EVENT) {
                sends.push((c.player_id, encode_vehicle_removed(tick, chunk)));
            }
        }
        for (pid, payload) in sends {
            let _ = self.queue_client_reliable(
                pid,
                ReliableLane::Events,
                ReliableMsg::NetEvent {
                    sender_id: PlayerId::SERVER,
                    target: EventTarget::Player(pid),
                    name: EVENT_VEHICLE_REMOVED.to_owned(),
                    payload,
                },
                now,
            );
        }
    }

    fn broadcast_snapshots_and_vehicles(&mut self, now: Instant) {
        self.flush_vehicle_removals(now);
        if self.clients.is_empty() {
            return;
        }
        let server_time_ms = self.elapsed_ms_u32(now);
        let server_tick = self.server_tick;

        // 1. Pre-encode every active vehicle ONCE per tick into compact quantized tables,
        //    tracking per-vehicle dirty state so stationary parked cars use idle heartbeat cadence.
        self.compact_vehicles.clear();
        let relay_ms = self.elapsed_ms_u64(now);
        if !self.entity_authority.is_empty() {
            for stored in self.entity_authority.vehicles_slice() {
                // Relay as of this instant on the driver's own clock (see `net_timeline`).
                let resampled = self
                    .vehicle_relay_stamps
                    .get(&stored.net_id)
                    .filter(|(owner, _)| *owner == stored.owner)
                    .and_then(|&(owner, client_ms)| {
                        let timeline = &self.clients.get(&owner)?.send_timeline;
                        relay_age_ms(timeline, client_ms, relay_ms)
                    })
                    .filter(|&age| age > 0)
                    .map(|age| resample_vehicle_state(stored, age));
                let veh = resampled.as_ref().unwrap_or(stored);
                let bucket = self.entity_authority.bucket_of(veh.net_id);
                let dirty = self
                    .last_broadcast_vehicles
                    .get(&veh.net_id)
                    .is_none_or(|prev| vehicle_state_changed(prev, veh));
                if dirty {
                    self.last_broadcast_vehicles
                        .insert(veh.net_id, (veh.pos, veh.rot_quat, veh.vel, veh.flags));
                }
                self.compact_vehicles.push_vehicle(veh, dirty, bucket);
            }
            if self.last_broadcast_vehicles.len() > self.entity_authority.len() {
                let auth = &self.entity_authority;
                self.last_broadcast_vehicles
                    .retain(|id, _| auth.vehicle(*id).is_some());
            }
            if self.vehicle_relay_stamps.len() > self.entity_authority.len() {
                let auth = &self.entity_authority;
                self.vehicle_relay_stamps
                    .retain(|id, _| auth.vehicle(*id).is_some());
            }
        } else if !self.last_broadcast_vehicles.is_empty() {
            self.last_broadcast_vehicles.clear();
        }

        // 2. Pre-encode every active actor's compact quantized wire representations ONCE per tick
        //    (Near sub-mm 0.488 mm, Mid/Far compact 3.125 cm, and FirstSync with ped_model).
        self.compact_actors.clear();
        for client in self.clients.values_mut() {
            if !client.has_state {
                continue;
            }
            // Relay the state as of this instant on the sender's own clock, so observers get
            // evenly spaced positions however the sender's frame rate beats against our tick.
            let resampled = (client.latest_state_client_ms != 0)
                .then(|| {
                    relay_age_ms(
                        &client.send_timeline,
                        client.latest_state_client_ms,
                        relay_ms,
                    )
                })
                .flatten()
                .filter(|&age| age > 0)
                .map(|age| resample_player_state(&client.latest_state, age));
            let relayed = resampled.as_ref().unwrap_or(&client.latest_state);
            let dirty = client
                .last_broadcast_state
                .as_ref()
                .is_none_or(|prev| player_state_changed(prev, relayed));
            if dirty {
                client.last_broadcast_state = Some(relayed.clone());
                client.last_changed_tick = server_tick.max(1);
            }
            self.compact_actors.push_actor(
                relayed,
                dirty,
                client.routing_bucket,
                client.last_changed_tick,
            );
        }
        for bot in self.bots.values_mut() {
            if !bot.is_ready_for_snapshot() {
                continue;
            }
            let dirty = bot
                .last_broadcast_state
                .as_ref()
                .is_none_or(|prev| player_state_changed(prev, &bot.latest_state));
            if dirty {
                bot.last_broadcast_state = Some(bot.latest_state.clone());
                bot.last_changed_tick = server_tick.max(1);
            }
            self.compact_actors.push_actor(
                &bot.latest_state,
                dirty,
                bot.routing_bucket,
                bot.last_changed_tick,
            );
        }

        let has_actors = !self.compact_actors.meta.is_empty();
        let has_vehicles = !self.compact_vehicles.meta.is_empty();
        if !has_actors && !has_vehicles {
            return;
        }

        // 3. Single combined fanout pass (both vehicles + players per client while `ClientSlot`
        //    & its `SessionCipher` stay hot in L1 cache; 1 parallel scope instead of 2!).
        let compact_actors = &self.compact_actors;
        let compact_vehicles = &self.compact_vehicles;
        let socket = &self.socket;
        let client_count = self.clients.len();
        let max_egress_bps = self.config.max_egress_bytes_per_sec;
        let dt_secs = self.tick_interval.as_secs_f64();

        if client_count >= PARALLEL_FANOUT_THRESHOLD && self.worker_scratches.len() >= 2 {
            let max_workers = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .min(self.worker_scratches.len())
                .min(client_count / 32)
                .max(2);
            let chunk_size = client_count.div_ceil(max_workers);
            let scratches = &mut self.worker_scratches[..max_workers];
            let clients_slice = self.clients.as_mut_slice();

            let sent_total: u64 = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(max_workers);
                for (client_chunk, scratch) in clients_slice
                    .chunks_mut(chunk_size)
                    .zip(scratches.iter_mut())
                {
                    handles.push(scope.spawn(move || {
                        let mut local_tx = 0u64;
                        for client in client_chunk {
                            refill_client_egress_budget(client, max_egress_bps, dt_secs);
                            if has_vehicles {
                                send_compact_vehicles_for_client(
                                    client,
                                    compact_vehicles,
                                    compact_actors,
                                    server_tick,
                                    max_egress_bps,
                                    dt_secs,
                                    socket,
                                    &mut scratch.tx_buf,
                                    &mut scratch.wire_tx_buf,
                                    &mut local_tx,
                                );
                            }
                            if has_actors {
                                send_compact_snapshots_for_client(
                                    client,
                                    compact_actors,
                                    server_tick,
                                    server_time_ms,
                                    max_egress_bps,
                                    socket,
                                    &mut scratch.tx_buf,
                                    &mut scratch.wire_tx_buf,
                                    &mut scratch.prio_candidates,
                                    &mut local_tx,
                                );
                            }
                        }
                        local_tx
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(n) => n,
                        Err(_) => {
                            tracing::error!("snapshot fanout worker panicked");
                            0
                        }
                    })
                    .sum()
            });
            self.tx_packets = self.tx_packets.saturating_add(sent_total);
        } else {
            let tx_buf = &mut self.tx_buf;
            let wire_tx_buf = &mut self.wire_tx_buf;
            let prio_candidates = &mut self.scratch_prio_candidates;
            let tx_packets = &mut self.tx_packets;
            for client in self.clients.values_mut() {
                refill_client_egress_budget(client, max_egress_bps, dt_secs);
                if has_vehicles {
                    send_compact_vehicles_for_client(
                        client,
                        compact_vehicles,
                        compact_actors,
                        server_tick,
                        max_egress_bps,
                        dt_secs,
                        socket,
                        tx_buf,
                        wire_tx_buf,
                        tx_packets,
                    );
                }
                if has_actors {
                    send_compact_snapshots_for_client(
                        client,
                        compact_actors,
                        server_tick,
                        server_time_ms,
                        max_egress_bps,
                        socket,
                        tx_buf,
                        wire_tx_buf,
                        prio_candidates,
                        tx_packets,
                    );
                }
            }
        }
    }

    fn evict_timed_out(&mut self, now: Instant) {
        if !self.ended_sessions.is_empty() {
            self.ended_sessions.retain(|_, e| now < e.until);
        }
        self.scratch_timed_out.clear();
        let mut overflowed: Vec<PlayerId> = Vec::new();
        let mut reorder_stalled: Vec<PlayerId> = Vec::new();
        for c in self.clients.values_mut() {
            if c.reliable.is_overflowed() {
                overflowed.push(c.player_id);
            } else if now.saturating_duration_since(c.last_heard) >= self.client_timeout {
                self.scratch_timed_out.push(c.player_id);
            } else if c
                .reliable
                .reorder_gap_expired(now, americasm_proto::reliability::REORDER_GAP_TIMEOUT)
            {
                // A peer that never sends the missing reliable sequence must not keep its
                // out-of-order buffer for the whole session.
                reorder_stalled.push(c.player_id);
            }
        }
        for id in overflowed {
            self.remove_client(id, "reliable queue overflow", now);
        }
        for id in reorder_stalled {
            self.remove_client(id, "reliable reorder gap timeout", now);
        }
        if !self.scratch_timed_out.is_empty() {
            let mut timed_out = std::mem::take(&mut self.scratch_timed_out);
            for id in timed_out.drain(..) {
                self.remove_client(id, "timeout", now);
            }
            self.scratch_timed_out = timed_out;
        }
    }

    fn allow_discover(&mut self, ip: IpAddr, now: Instant) -> bool {
        if !self.discover_global_bucket.allow(1.0, now) {
            return false;
        }
        if self.discover_ip_buckets.len() >= 1024 && !self.discover_ip_buckets.contains_key(&ip) {
            self.discover_ip_buckets.retain(|_, (_, last)| {
                now.saturating_duration_since(*last) < Duration::from_secs(60)
            });
            if self.discover_ip_buckets.len() >= 1024 {
                return false;
            }
        }
        let (bucket, last) = self
            .discover_ip_buckets
            .entry(ip)
            .or_insert_with(|| (TokenBucket::new(5.0, 5.0, now), now));
        *last = now;
        bucket.allow(1.0, now)
    }

    /// Sends a shot to every other player in the shooter's routing bucket within
    /// [`REMOTE_SHOT_RELAY_RANGE_M`] whose client negotiated combat sync, so their game shows it
    /// (aim, muzzle flash, sound). Damage stays with the `DamageAck`.
    fn relay_remote_shot(
        &mut self,
        shooter_id: PlayerId,
        shooter_bucket: u32,
        shooter_pos: Option<[f32; 3]>,
        ev: &WeaponFireEvent,
        now: Instant,
    ) {
        let Some(spos) = shooter_pos else {
            return;
        };
        let dir_len = (ev.dir[0].powi(2) + ev.dir[1].powi(2) + ev.dir[2].powi(2)).sqrt();
        let near_shooter = ev.origin.iter().all(|v| v.is_finite())
            && (0..3)
                .map(|i| (ev.origin[i] - spos[i]).powi(2))
                .sum::<f32>()
                <= crate::lag_comp::MAX_SHOT_ORIGIN_OFFSET_M.powi(2);
        if !near_shooter || !dir_len.is_finite() || dir_len < 1e-4 {
            return;
        }
        let claimed = ev.claimed_target.is_some()
            && ev.claimed_hit_pos.iter().all(|v| v.is_finite())
            && ev.claimed_hit_pos.iter().any(|v| v.abs() > 1e-3);
        let reach = crate::lag_comp::weapon_profile(ev.weapon_hash)
            .max_range_m
            .min(100.0);
        let target = if claimed {
            ev.claimed_hit_pos
        } else {
            [
                ev.origin[0] + ev.dir[0] / dir_len * reach,
                ev.origin[1] + ev.dir[1] / dir_len * reach,
                ev.origin[2] + ev.dir[2] / dir_len * reach,
            ]
        };
        let payload = RemoteShot {
            shooter_id,
            weapon_hash: ev.weapon_hash,
            origin: ev.origin,
            target,
        }
        .encode();
        let range_sq = REMOTE_SHOT_RELAY_RANGE_M * REMOTE_SHOT_RELAY_RANGE_M;
        let listeners: Vec<PlayerId> = self
            .clients
            .values()
            .filter(|c| {
                c.player_id != shooter_id
                    && c.has_state
                    && c.routing_bucket == shooter_bucket
                    && c.negotiated_lmp3_caps
                        .contains(Lmp3Capabilities::COMBAT_SYNC)
                    && (0..3)
                        .map(|i| (c.latest_state.pos[i] - spos[i]).powi(2))
                        .sum::<f32>()
                        <= range_sq
            })
            .map(|c| c.player_id)
            .collect();
        for id in listeners {
            let _ = self.queue_client_reliable(
                id,
                ReliableLane::Events,
                ReliableMsg::NetEvent {
                    sender_id: PlayerId::SERVER,
                    target: EventTarget::Player(id),
                    name: EVENT_REMOTE_SHOT.to_owned(),
                    payload: payload.clone(),
                },
                now,
            );
        }
    }

    fn queue_client_reliable(
        &mut self,
        client_id: PlayerId,
        lane: ReliableLane,
        msg: ReliableMsg,
        now: Instant,
    ) -> bool {
        if !self.clients.contains_key(&client_id) || !self.reliable_msg_encodes(client_id, &msg) {
            return false;
        }
        let res = match self.clients.get_mut(&client_id) {
            Some(c) => c.reliable.try_queue_reliable_on_lane(lane, msg, now),
            None => return false,
        };
        match res {
            Ok(pkt) => {
                self.send_to_client_id(client_id, &pkt);
                true
            }
            Err(err) => {
                tracing::warn!(
                    security_event = "reliable_queue_overflow",
                    %client_id,
                    %err,
                    "disconnecting stalled peer after reliable queue overflow"
                );
                self.remove_client(client_id, "reliable queue overflow", now);
                false
            }
        }
    }

    /// Encodes `msg` into `tx_buf` before a reliable sequence is consumed for it. A message that
    /// cannot be encoded (e.g. a script payload over the wire limit) would sit in `in_flight`
    /// forever and block every later message on its lane, so it is dropped with a log line.
    fn reliable_msg_encodes(&mut self, client_id: PlayerId, msg: &ReliableMsg) -> bool {
        let placeholder = PacketHeader {
            version: PROTOCOL_VERSION,
            flags: header_flags::RELIABLE,
            seq: 0,
            ack: 0,
            ack_bits: 0,
        };
        match encode_reliable_msg_into(placeholder, msg, &mut self.tx_buf) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(
                    %client_id,
                    %err,
                    "dropped unicast reliable message that does not fit the wire format"
                );
                false
            }
        }
    }

    fn forget_peer(&mut self, raw: u32) {
        for other in self.clients.values_mut() {
            other.seen_peers.remove(raw);
            other.pending_join_msgs.retain(|msg| {
                !matches!(msg, ReliableMsg::PlayerJoin { player } if u32::from(player.player_id.raw()) == raw)
            });
            other.peer_priority.remove(&raw);
        }
    }

    fn broadcast_reliable_in_bucket(
        &mut self,
        bucket: u32,
        msg: ReliableMsg,
        exclude: Option<PlayerId>,
        now: Instant,
    ) {
        if self.clients.is_empty() {
            return;
        }
        let lane = ReliableLane::for_message(&msg);
        let placeholder = PacketHeader {
            version: PROTOCOL_VERSION,
            flags: header_flags::RELIABLE,
            seq: 0,
            ack: 0,
            ack_bits: 0,
        };
        if let Err(err) = encode_reliable_msg_into(placeholder, &msg, &mut self.tx_buf) {
            tracing::error!(%err, "failed to encode bucket broadcast reliable msg");
            return;
        }
        let msg = Arc::new(msg);
        let socket = &self.socket;
        let tx_buf = &mut self.tx_buf;
        let wire_tx_buf = &mut self.wire_tx_buf;
        let tx_packets = &mut self.tx_packets;
        let mut overflowed = Vec::new();
        for client in self.clients.values_mut() {
            if client.routing_bucket != bucket || exclude == Some(client.player_id) {
                continue;
            }
            match client
                .reliable
                .try_queue_reliable_header_on_lane(lane, Arc::clone(&msg), now)
            {
                Ok(hdr) => {
                    patch_packet_header_in_place(tx_buf, hdr);
                    if send_tx_buf_encrypted(
                        socket,
                        tx_buf,
                        wire_tx_buf,
                        tx_packets,
                        client.addr,
                        &mut client.cipher,
                    ) {
                        charge_non_motion_egress(client, wire_tx_buf.len());
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        security_event = "reliable_queue_overflow",
                        client_id = %client.player_id,
                        %err,
                        "disconnecting stalled peer after reliable queue overflow"
                    );
                    overflowed.push(client.player_id);
                }
            }
        }
        for cid in overflowed {
            self.remove_client(cid, "reliable queue overflow", now);
        }
    }

    fn remove_client(&mut self, client_id: PlayerId, reason: &str, now: Instant) {
        self.end_client_session(client_id, reason, now, false);
    }

    /// Re-sends the `Disconnect` notice to a client still sending on a session the server
    /// ended. Only to the address the session had, at most every 100 ms and 40 times.
    fn answer_ended_session(&mut self, src: SocketAddr, session_id: u64, now: Instant) -> bool {
        let Some(mut ended) = self.ended_sessions.remove(&session_id) else {
            return false;
        };
        if now >= ended.until || ended.addr != src {
            if now < ended.until {
                self.ended_sessions.insert(session_id, ended);
            }
            return false;
        }
        if now.saturating_duration_since(ended.last_sent) >= ENDED_SESSION_RESEND_GAP
            && ended.resends < ENDED_SESSION_MAX_RESENDS
        {
            ended.last_sent = now;
            ended.resends += 1;
            let notice = ended.notice.clone();
            self.send_encrypted_raw(ended.addr, &mut ended.cipher, &notice);
        }
        self.ended_sessions.insert(session_id, ended);
        true
    }

    /// Ends a client's session. `client_quit` is set when the client itself said Disconnect.
    fn end_client_session(
        &mut self,
        client_id: PlayerId,
        reason: &str,
        now: Instant,
        client_quit: bool,
    ) {
        let Some(mut client) = self.clients.remove(&client_id) else {
            return;
        };
        self.addr_to_id.remove(&client.addr);
        self.session_to_id.remove(&client.cipher.session_id());
        let _ = self.entity_authority.release_player_seat(client_id);
        self.park_owner_vehicle(client_id);
        self.lag_comp.remove_player(client_id);
        self.voice_router.remove_player(client_id);
        self.economy_bridge.unregister_player(client_id);
        self.state_bags.remove_player(client_id);
        let orphan_client_bags = self.state_bags.remove_client_owned_keys(client_id);
        for delta in orphan_client_bags {
            self.pending_state_bag_deltas
                .insert((delta.target, delta.key.clone()), delta);
        }
        self.pending_state_bag_deltas
            .retain(|(target, _), _| *target != BagTarget::Player(client_id));
        let raw_cid = u32::from(client_id.raw());
        self.forget_peer(raw_cid);
        let _ = self.spatial_grid.remove_observer(client_id);
        self.anticheat_v2.remove_player(client_id);
        self.anticheat_last_emit.retain(|(p, _), _| *p != client_id);
        if reason != "kicked"
            && !reason.starts_with("banned")
            && !reason.starts_with("temp-banned")
            && reason != "reconnected"
        {
            self.queue_grace
                .record_disconnect(client.identity_id.as_str(), now);
        }
        let remaining_players: Vec<(PlayerId, [f32; 3], u32)> = self
            .clients
            .values()
            .map(|c| (c.player_id, c.latest_state.pos, c.routing_bucket))
            .collect();
        let pruned_orphans = self
            .entity_authority
            .prune_orphaned_on_disconnect(client_id);
        for net_id in pruned_orphans {
            self.vehicles.remove(&net_id);
        }
        let ownership_transfers = self
            .entity_authority
            .migrate_all_on_disconnect_with_epoch(client_id, &remaining_players);
        for transfer in ownership_transfers {
            self.onesync_epoch_migrations_total =
                self.onesync_epoch_migrations_total.saturating_add(1);
            let bucket = self.entity_authority.bucket_of(transfer.net_id);
            self.broadcast_reliable_in_bucket(
                bucket,
                ReliableMsg::OwnershipTransfer(OwnershipTransfer {
                    net_id: transfer.net_id,
                    old_owner: transfer.old_owner,
                    new_owner: transfer.new_owner,
                    reason: transfer.reason,
                }),
                None,
                now,
            );
        }
        // Every ending the server decides is told to the client: kicks, bans and anticheat
        // kicks used to drop the session silently, so the kicked game kept running (and kept
        // playing sound) until its own timeout. The notice is sent three times now and again
        // whenever the client still sends on the dead session (see `answer_ended_session`).
        // `client_quit` (the client said Disconnect) and `reconnected` (a newer session of the
        // same identity took over) need no notice.
        if !client_quit && reason != "reconnected" {
            let notice = client.reliable.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: wire_reason(player_facing_disconnect_reason(reason)),
                },
                now,
            );
            for _ in 0..3 {
                self.send_encrypted_raw(client.addr, &mut client.cipher, &notice);
            }
            if self.ended_sessions.len() >= 4096 {
                self.ended_sessions.retain(|_, e| now < e.until);
            }
            if self.ended_sessions.len() < 4096 {
                let session_id = client.cipher.session_id();
                self.ended_sessions.insert(
                    session_id,
                    EndedSession {
                        addr: client.addr,
                        cipher: client.cipher,
                        notice,
                        until: now + ENDED_SESSION_HOLD,
                        last_sent: now,
                        resends: 0,
                    },
                );
            }
        }
        // Broadcast `PlayerLeave` strictly to peers in the departing client's routing bucket.
        let departing_bucket = client.routing_bucket;
        let same_bucket_peers: Vec<PlayerId> = self
            .clients
            .values()
            .filter(|c| c.routing_bucket == departing_bucket)
            .map(|c| c.player_id)
            .collect();
        for other_id in same_bucket_peers {
            if let Some(pkt) = self.clients.get_mut(&other_id).map(|c| {
                c.reliable.queue_reliable(
                    ReliableMsg::PlayerLeave {
                        player_id: client_id,
                        reason: wire_reason(reason.to_owned()),
                    },
                    now,
                )
            }) {
                self.send_to_client_id(other_id, &pkt);
            }
        }
        // Dispatch standard Lua `playerDropped` event so resources clean up per-player state (`P0-15`).
        self.resource_mgr.dispatch_player_dropped(client_id, reason);
        self.flush_script_outputs(now);
        tracing::info!(
            %client_id,
            nickname = %client.nickname,
            identity = %client.identity_id,
            src = %client.addr,
            reason,
            players = self.total_player_count(),
            "player left"
        );
    }

    /// Unlinks the player's active-driver mapping in the legacy driven-vehicle map while preserving
    /// the parked 6-DOF vehicle and its entity state bags inside `entity_authority` until idle GC
    /// evicts it (5 minutes) or another player enters and takes ownership.
    fn park_owner_vehicle(&mut self, owner: PlayerId) {
        if let Some(net_id) = self.owner_vehicle.remove(&owner)
            && self.vehicles.get(&net_id).is_some_and(|v| v.owner == owner)
        {
            self.vehicles.remove(&net_id);
        }
    }

    /// Deletes the cars a removed bot was driving, so `bot clear` leaves no parked bot cars
    /// behind (bots never get real cars: ownership only migrates to connected players).
    fn remove_bot_vehicles(&mut self, bot: PlayerId) {
        self.release_owner_vehicle(bot);
        let owned: Vec<NetEntityId> = self
            .entity_authority
            .vehicles_slice()
            .iter()
            .filter(|v| v.owner == bot)
            .map(|v| v.net_id)
            .collect();
        for net_id in owned {
            if self.entity_authority.delete_vehicle(net_id) {
                self.state_bags.remove_entity(net_id);
                self.vehicle_relay_stamps.remove(&net_id);
                self.last_broadcast_vehicles.remove(&net_id);
                self.pending_vehicle_removals.push(net_id);
            }
        }
        let _ = self.entity_authority.release_player_seat(bot);
    }

    fn release_owner_vehicle(&mut self, owner: PlayerId) {
        if let Some(net_id) = self.owner_vehicle.remove(&owner)
            && self.vehicles.get(&net_id).is_some_and(|v| v.owner == owner)
        {
            self.vehicles.remove(&net_id);
            self.state_bags.remove_entity(net_id);
        }
    }

    fn broadcast_reliable(&mut self, msg: ReliableMsg, exclude: Option<PlayerId>, now: Instant) {
        if self.clients.is_empty() {
            return;
        }
        // Encode the reliable message body ONCE into `tx_buf`, then patch only the 12-byte
        // per-client `(seq, ack, ack_bits)` header slice for each recipient!
        let placeholder = PacketHeader {
            version: PROTOCOL_VERSION,
            flags: header_flags::RELIABLE,
            seq: 0,
            ack: 0,
            ack_bits: 0,
        };
        if let Err(err) = encode_reliable_msg_into(placeholder, &msg, &mut self.tx_buf) {
            tracing::error!(%err, "failed to encode broadcast reliable msg");
            return;
        }

        let msg = Arc::new(msg);
        let socket = &self.socket;
        let client_count = self.clients.len();
        if client_count >= PARALLEL_FANOUT_THRESHOLD && self.worker_scratches.len() >= 2 {
            let template: &[u8] = &self.tx_buf;
            let msg_ref = &msg;
            let max_workers = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .min(self.worker_scratches.len())
                .min(client_count / 32)
                .max(2);
            let chunk_size = client_count.div_ceil(max_workers);
            let scratches = &mut self.worker_scratches[..max_workers];
            let clients_slice = self.clients.as_mut_slice();

            let sent_total: u64 = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(max_workers);
                for (client_chunk, scratch) in clients_slice
                    .chunks_mut(chunk_size)
                    .zip(scratches.iter_mut())
                {
                    handles.push(scope.spawn(move || {
                        let mut local_tx = 0u64;
                        scratch.tx_buf.clear();
                        scratch.tx_buf.extend_from_slice(template);
                        for client in client_chunk {
                            if exclude == Some(client.player_id) {
                                continue;
                            }
                            let hdr = client
                                .reliable
                                .queue_reliable_header(Arc::clone(msg_ref), now);
                            patch_packet_header_in_place(&mut scratch.tx_buf, hdr);
                            if send_tx_buf_encrypted(
                                socket,
                                &scratch.tx_buf,
                                &mut scratch.wire_tx_buf,
                                &mut local_tx,
                                client.addr,
                                &mut client.cipher,
                            ) {
                                charge_non_motion_egress(client, scratch.wire_tx_buf.len());
                            }
                        }
                        local_tx
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(n) => n,
                        Err(_) => {
                            tracing::error!("reliable fanout worker panicked");
                            0
                        }
                    })
                    .sum()
            });
            self.tx_packets = self.tx_packets.saturating_add(sent_total);
        } else {
            let tx_buf = &mut self.tx_buf;
            let wire_tx_buf = &mut self.wire_tx_buf;
            let tx_packets = &mut self.tx_packets;
            for client in self.clients.values_mut() {
                if exclude == Some(client.player_id) {
                    continue;
                }
                let hdr = client.reliable.queue_reliable_header(Arc::clone(&msg), now);
                patch_packet_header_in_place(tx_buf, hdr);
                if send_tx_buf_encrypted(
                    socket,
                    tx_buf,
                    wire_tx_buf,
                    tx_packets,
                    client.addr,
                    &mut client.cipher,
                ) {
                    charge_non_motion_egress(client, wire_tx_buf.len());
                }
            }
        }
    }

    fn send_to_client_id(&mut self, client_id: PlayerId, pkt: &Packet) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if let Err(err) = encode_packet_into(pkt, &mut self.tx_buf) {
            tracing::error!(%client_id, %err, "failed to encode outgoing server packet");
            return;
        }
        if send_tx_buf_encrypted(
            &self.socket,
            &self.tx_buf,
            &mut self.wire_tx_buf,
            &mut self.tx_packets,
            client.addr,
            &mut client.cipher,
        ) {
            charge_non_motion_egress(client, self.wire_tx_buf.len());
        }
    }

    fn send_encrypted_raw(&mut self, addr: SocketAddr, cipher: &mut SessionCipher, pkt: &Packet) {
        if let Err(err) = encode_packet_into(pkt, &mut self.tx_buf) {
            tracing::error!(%addr, %err, "failed to encode outgoing packet");
            return;
        }
        send_tx_buf_encrypted(
            &self.socket,
            &self.tx_buf,
            &mut self.wire_tx_buf,
            &mut self.tx_packets,
            addr,
            cipher,
        );
    }

    fn send_wire_bytes(&mut self, addr: SocketAddr, bytes: &[u8]) {
        match self.socket.send_to(bytes, addr) {
            Ok(_) => {
                self.tx_packets = self.tx_packets.saturating_add(1);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => {
                tracing::debug!(%addr, %e, "server UDP handshake send error");
            }
        }
    }

    fn persist_bans(&self) {
        if let Some(db) = &self.db {
            db.enqueue_replace_bans(self.bans.entries().to_vec());
            return;
        }
        if let Some(path) = &self.config.bans_path
            && let Err(err) = self.bans.save(path)
        {
            tracing::error!(path = %path.display(), %err, "failed to persist bans.json");
        }
    }

    fn persist_world_vehicles(&self) {
        let Some(db) = &self.db else {
            return;
        };
        let list: Vec<PersistedWorldVehicle> = self
            .entity_authority
            .vehicles_slice()
            .iter()
            .filter(|v| {
                v.net_id.is_valid()
                    && v.model != 0
                    && v.pos.iter().all(|c| c.is_finite())
                    && !self.ephemeral_vehicles.contains(&v.net_id)
            })
            .map(|v| {
                let target = BagTarget::Entity(v.net_id);
                let plate = match self.state_bags.get(target, "veh:plate") {
                    Some(BagValue::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                let color_primary = match self.state_bags.get(target, "veh:color_primary") {
                    Some(BagValue::Int(i)) => (*i).clamp(0, i64::from(i32::MAX)) as i32,
                    _ => 0,
                };
                let color_secondary = match self.state_bags.get(target, "veh:color_secondary") {
                    Some(BagValue::Int(i)) => (*i).clamp(0, i64::from(i32::MAX)) as i32,
                    _ => 0,
                };
                let body_health = match self.state_bags.get(target, "veh:body_hp") {
                    Some(BagValue::Float(f)) if f.is_finite() => (*f as f32).clamp(0.0, 1000.0),
                    Some(BagValue::Int(i)) => (*i as f32).clamp(0.0, 1000.0),
                    _ => 1000.0,
                };
                let engine_health = match self.state_bags.get(target, "veh:engine_hp") {
                    Some(BagValue::Float(f)) if f.is_finite() => (*f as f32).clamp(0.0, 1000.0),
                    Some(BagValue::Int(i)) => (*i as f32).clamp(0.0, 1000.0),
                    _ => 1000.0,
                };
                let locked = (v.flags & vehicle_flags::LOCKED) != 0
                    || matches!(
                        self.state_bags.get(target, "veh:locked"),
                        Some(BagValue::Bool(true))
                    );
                let owner_identity = match self.state_bags.get(target, "veh:owner_identity") {
                    Some(BagValue::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                PersistedWorldVehicle {
                    net_id: v.net_id.raw(),
                    model: v.model,
                    pos: v.pos,
                    rot_quat: v.rot_quat,
                    routing_bucket: self.entity_authority.bucket_of(v.net_id),
                    plate,
                    color_primary,
                    color_secondary,
                    body_health,
                    engine_health,
                    locked,
                    owner_identity,
                }
            })
            .collect();
        db.enqueue_replace_world_vehicles(list);
    }

    fn persist_world_props(&self) {
        let Some(db) = &self.db else {
            return;
        };
        let list: Vec<PersistedWorldProp> = self
            .entity_authority
            .world_props()
            .filter(|p| {
                p.persist
                    && p.net_id.is_valid()
                    && p.model != 0
                    && p.pos.iter().all(|c| c.is_finite())
            })
            .map(|p| PersistedWorldProp {
                net_id: p.net_id.raw(),
                model: p.model,
                pos: p.pos,
                rot_quat: p.rot_quat,
                routing_bucket: p.routing_bucket,
                frozen: p.frozen,
                owner_resource: p.owner_resource.clone(),
                meta_json: p.meta_json.clone(),
            })
            .collect();
        db.enqueue_replace_world_props(list);
    }

    /// Returns the count of active server-authoritative `WorldProp`s.
    pub fn world_prop_count(&self) -> usize {
        self.entity_authority.world_prop_count()
    }

    /// Returns a read-only view of a tracked `WorldProp` by `NetEntityId`.
    pub fn world_prop(&self, net_id: NetEntityId) -> Option<&WorldProp> {
        self.entity_authority.world_prop(net_id)
    }

    /// Returns the count of active server-authoritative replicated `ServerPed`s.
    pub fn server_ped_count(&self) -> usize {
        self.entity_authority.server_ped_count()
    }

    /// Returns a read-only view of a tracked `ServerPed` by `NetEntityId`.
    pub fn server_ped(&self, net_id: NetEntityId) -> Option<&ServerPed> {
        self.entity_authority.server_ped(net_id)
    }

    /// Replaces the live [`LogRingBuffer`] (used by `main.rs` to share the tracing layer's buffer).
    pub fn attach_log_buffer(&mut self, buf: Arc<LogRingBuffer>) {
        self.log_buffer_fed_by_tracing = Arc::ptr_eq(&buf, &crate::log_buffer::global_log_buffer());
        self.log_buffer = buf;
    }

    /// Returns a reference to this server's bounded live [`LogRingBuffer`].
    pub fn log_buffer(&self) -> &Arc<LogRingBuffer> {
        &self.log_buffer
    }

    /// Records a single tick duration sample in microseconds for `GET /v1/resmon` and `/metrics`.
    fn record_tick_sample_us(&mut self, us: u64) {
        if self.tick_sample_count == 0 {
            self.tick_ema_us = us as f64;
        } else {
            self.tick_ema_us = self.tick_ema_us * 0.9 + (us as f64) * 0.1;
        }
        self.tick_samples_us[self.tick_sample_idx] = us;
        self.tick_sample_idx = (self.tick_sample_idx + 1) % self.tick_samples_us.len();
        self.tick_sample_count = (self.tick_sample_count + 1).min(self.tick_samples_us.len());

        // Update cumulative Prometheus histogram buckets (seconds):
        // [0.001, 0.005, 0.01, 0.02, 0.035, 0.05, 0.1]
        const BUCKET_UPPER_US: [u64; 7] = [1_000, 5_000, 10_000, 20_000, 35_000, 50_000, 100_000];
        for (idx, &upper) in BUCKET_UPPER_US.iter().enumerate() {
            if us <= upper {
                self.tick_hist_buckets[idx] = self.tick_hist_buckets[idx].saturating_add(1);
            }
        }
        self.tick_hist_count = self.tick_hist_count.saturating_add(1);
        self.tick_hist_sum_secs += (us as f64) / 1_000_000.0;
    }

    /// Exports Prometheus text exposition format (`0.0.4`) for `GET /metrics` matching
    /// `deploy/grafana/americasm-dashboard.json`.
    pub fn prometheus_metrics_text(&self) -> String {
        use std::fmt::Write as _;

        let s = self.stats();
        let mut out = String::with_capacity(2048);

        // 1. americasm_tick_duration_seconds (histogram)
        let _ = writeln!(
            out,
            "# HELP americasm_tick_duration_seconds Server simulation tick duration in seconds."
        );
        let _ = writeln!(out, "# TYPE americasm_tick_duration_seconds histogram");
        const BUCKET_LABELS: [&str; 7] = ["0.001", "0.005", "0.01", "0.02", "0.035", "0.05", "0.1"];
        for (label, &count) in BUCKET_LABELS.iter().zip(self.tick_hist_buckets.iter()) {
            let _ = writeln!(
                out,
                "americasm_tick_duration_seconds_bucket{{le=\"{label}\"}} {count}"
            );
        }
        let _ = writeln!(
            out,
            "americasm_tick_duration_seconds_bucket{{le=\"+Inf\"}} {}",
            self.tick_hist_count
        );
        let _ = writeln!(
            out,
            "americasm_tick_duration_seconds_sum {:.6}",
            self.tick_hist_sum_secs
        );
        let _ = writeln!(
            out,
            "americasm_tick_duration_seconds_count {}",
            self.tick_hist_count
        );
        let _ = writeln!(
            out,
            "# HELP americasm_tick_deadline_misses_total Broadcast ticks that fired more than half a tick late."
        );
        let _ = writeln!(out, "# TYPE americasm_tick_deadline_misses_total counter");
        let _ = writeln!(
            out,
            "americasm_tick_deadline_misses_total {}",
            self.tick_deadline_misses
        );

        // 2. americasm_players_online (gauge)
        let _ = writeln!(
            out,
            "# HELP americasm_players_online Number of connected human players."
        );
        let _ = writeln!(out, "# TYPE americasm_players_online gauge");
        let _ = writeln!(out, "americasm_players_online {}", s.real_players);

        // 3. americasm_entities_active (gauge by kind)
        let _ = writeln!(
            out,
            "# HELP americasm_entities_active Active networked entities by kind."
        );
        let _ = writeln!(out, "# TYPE americasm_entities_active gauge");
        let _ = writeln!(
            out,
            "americasm_entities_active{{kind=\"players\"}} {}",
            s.real_players + s.bots
        );
        let _ = writeln!(
            out,
            "americasm_entities_active{{kind=\"vehicles\"}} {}",
            self.entity_authority.len()
        );
        let _ = writeln!(
            out,
            "americasm_entities_active{{kind=\"peds\"}} {}",
            self.entity_authority.server_ped_count()
        );
        let _ = writeln!(
            out,
            "americasm_entities_active{{kind=\"props\"}} {}",
            self.entity_authority.world_prop_count()
        );

        // 3b. V3 OneSync Infinity spatial grid & Anti-Cheat v2 counters
        let _ = writeln!(
            out,
            "# HELP americasm_onesync_spatial_entities Entities currently indexed in the OneSync Infinity 80m spatial hash grid."
        );
        let _ = writeln!(out, "# TYPE americasm_onesync_spatial_entities gauge");
        let _ = writeln!(
            out,
            "americasm_onesync_spatial_entities {}",
            self.spatial_grid.entity_count()
        );
        let _ = writeln!(
            out,
            "# HELP americasm_onesync_spatial_cells Active non-empty 80m spatial hash cells."
        );
        let _ = writeln!(out, "# TYPE americasm_onesync_spatial_cells gauge");
        let _ = writeln!(
            out,
            "americasm_onesync_spatial_cells {}",
            self.spatial_grid.cell_count()
        );
        let _ = writeln!(
            out,
            "# HELP americasm_onesync_population_zones Active 160m lowest-RTT population owner zones."
        );
        let _ = writeln!(out, "# TYPE americasm_onesync_population_zones gauge");
        let _ = writeln!(
            out,
            "americasm_onesync_population_zones {}",
            self.zone_pop_owner.zone_count()
        );
        let _ = writeln!(
            out,
            "# HELP americasm_onesync_scope_transitions_total Total entity scope enter/leave transitions."
        );
        let _ = writeln!(
            out,
            "# TYPE americasm_onesync_scope_transitions_total counter"
        );
        let _ = writeln!(
            out,
            "americasm_onesync_scope_transitions_total{{kind=\"enter\"}} {}",
            self.onesync_scope_enters_total
        );
        let _ = writeln!(
            out,
            "americasm_onesync_scope_transitions_total{{kind=\"leave\"}} {}",
            self.onesync_scope_leaves_total
        );
        let _ = writeln!(
            out,
            "# HELP americasm_onesync_epoch_migrations_total Total monotonic owner_epoch ownership migrations."
        );
        let _ = writeln!(
            out,
            "# TYPE americasm_onesync_epoch_migrations_total counter"
        );
        let _ = writeln!(
            out,
            "americasm_onesync_epoch_migrations_total {}",
            self.onesync_epoch_migrations_total
        );
        let _ = writeln!(
            out,
            "# HELP americasm_anticheat_violations_total Total Anti-Cheat v2 violations recorded."
        );
        let _ = writeln!(out, "# TYPE americasm_anticheat_violations_total counter");
        let _ = writeln!(
            out,
            "americasm_anticheat_violations_total {}",
            self.anticheat_violations_total
        );

        // 4. americasm_packet_loss_ratio (gauge 0.0..=1.0)
        let total_pkts = s.rx_packets.saturating_add(self.rx_dropped_packets);
        let bad_ratio = if total_pkts == 0 {
            0.0
        } else {
            ((self.rx_dropped_packets as f64) / (total_pkts as f64)).clamp(0.0, 1.0)
        };
        let _ = writeln!(
            out,
            "# HELP americasm_packet_loss_ratio Observed UDP packet drop/loss ratio (0.0-1.0)."
        );
        let _ = writeln!(out, "# TYPE americasm_packet_loss_ratio gauge");
        let _ = writeln!(out, "americasm_packet_loss_ratio {bad_ratio:.6}");

        // 5. americasm_lua_resource_cpu_us (gauge by resource)
        let _ = writeln!(
            out,
            "# HELP americasm_lua_resource_cpu_us Per-resource Lua 5.4 CPU time in microseconds per tick."
        );
        let _ = writeln!(out, "# TYPE americasm_lua_resource_cpu_us gauge");
        for res_name in self.resource_mgr.catalog().running().keys() {
            let m = self.resource_mgr.metrics(res_name).unwrap_or_default();
            let avg_us = if m.tick_ema_us > 0.0 {
                m.tick_ema_us
            } else {
                m.last_tick_us as f64
            };
            let escaped = res_name
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            let _ = writeln!(
                out,
                "americasm_lua_resource_cpu_us{{resource=\"{escaped}\"}} {avg_us:.2}"
            );
        }

        out
    }

    /// Safely flushes the SQLite WAL worker (if enabled) and writes a consistent standalone backup
    /// into `<backups_root>/americasm-YYYYMMDD-HHMMSS.db` with path traversal protection.
    pub fn backup_database(
        &self,
        backups_root: &std::path::Path,
    ) -> Result<std::path::PathBuf, String> {
        let Some(db_path) = self.config.db_path.as_deref() else {
            return Err("server is running without a configured SQLite db_path".to_owned());
        };
        if let Some(db) = &self.db {
            db.flush()?;
        }
        crate::db::backup_sqlite_database(db_path, backups_root)
    }

    fn tick_p99_us(&self) -> u64 {
        if self.tick_sample_count == 0 {
            return 0;
        }
        let mut sorted = [0u64; 64];
        let n = self.tick_sample_count;
        sorted[..n].copy_from_slice(&self.tick_samples_us[..n]);
        sorted[..n].sort_unstable();
        let idx = ((n * 99) / 100).min(n - 1);
        sorted[idx]
    }

    /// Builds the real-time `GET /v1/resmon` JSON snapshot (server tick health, entity/bag counts,
    /// and per-resource Lua CPU/memory/handle metrics).
    pub fn resmon_json(&self) -> String {
        let s = self.stats();
        let tick_p99 = self.tick_p99_us();
        let state_bag_count = self.state_bags.replicated_snapshot().len();
        let mut resources_json = Vec::new();
        for res_name in self.resource_mgr.catalog().running().keys() {
            let m = self.resource_mgr.metrics(res_name).unwrap_or_default();
            let handles = self.resource_mgr.host().owned_handle_count(res_name);
            let peak_us = m.tick_p99_us.max(m.last_tick_us);
            let avg_us = if m.tick_ema_us > 0.0 {
                m.tick_ema_us
            } else {
                m.last_tick_us as f64
            };
            let memory_kb = (m.memory_bytes as f64) / 1024.0;
            let quarantined = m.throttled_ticks >= 3;
            let status = if quarantined {
                "quarantined"
            } else if m.warnings > 0 {
                "warning"
            } else {
                "running"
            };
            resources_json.push(format!(
                r#"{{"name":"{}","avg_us":{:.1},"last_us":{},"p99_us":{},"peak_us":{},"memory_kb":{:.1},"memory_bytes":{},"handles":{},"warnings":{},"throttled_ticks":{},"quarantined":{},"status":"{}"}}"#,
                escape_json_str(res_name),
                avg_us,
                m.last_tick_us,
                m.tick_p99_us,
                peak_us,
                memory_kb,
                m.memory_bytes,
                handles,
                m.warnings,
                m.throttled_ticks,
                quarantined,
                status,
            ));
        }
        format!(
            r#"{{"tick_rate_hz":{},"server_tick":{},"tick_ema_us":{:.1},"tick_p99_us":{},"tick_deadline_misses":{},"tick_last_late_us":{},"uptime_secs":{},"players":{},"bots":{},"active_vehicles":{},"active_world_props":{},"active_server_peds":{},"state_bag_count":{},"resources":[{}]}}"#,
            s.tick_rate_hz,
            s.server_tick,
            self.tick_ema_us,
            tick_p99,
            self.tick_deadline_misses,
            self.tick_last_late_us,
            s.uptime_secs,
            s.real_players,
            s.bots,
            self.entity_authority.len(),
            self.entity_authority.world_prop_count(),
            self.entity_authority.server_ped_count(),
            state_bag_count,
            resources_json.join(","),
        )
    }

    /// Assigns OneSync zone population ownership (`"world:pop_owner"` replicated player State Bag)
    /// and publishes `world:pop_mode` (`"off" | "vehicles" | "full"`) in `BagTarget::Global`.
    fn sync_onesync_zone_population_owners(&mut self) {
        const ZONE_CELL_M: f32 = 250.0;
        const ZONE_TARGET_MIN_VEHICLES: usize = 6;

        let pop_mode = self.config.onesync_population_mode;
        let pop_mode_str = pop_mode.to_string();
        if let Some(delta) = self.state_bags.apply_authoritative_if_changed(
            BagTarget::Global,
            "world:pop_mode",
            BagValue::Str(pop_mode_str),
            true,
        ) {
            self.pending_state_bag_deltas
                .insert((delta.target, delta.key.clone()), delta);
        }

        let mut zone_lowest: HashMap<(u32, i32, i32), PlayerId> = HashMap::new();
        let mut client_zones: Vec<(PlayerId, [f32; 3], u32, (u32, i32, i32))> =
            Vec::with_capacity(self.clients.len());
        for c in self.clients.values() {
            if !c.has_state {
                continue;
            }
            let key = (
                c.routing_bucket,
                (c.latest_state.pos[0] / ZONE_CELL_M).floor() as i32,
                (c.latest_state.pos[1] / ZONE_CELL_M).floor() as i32,
            );
            zone_lowest
                .entry(key)
                .and_modify(|cur| {
                    if c.player_id.raw() < cur.raw() {
                        *cur = c.player_id;
                    }
                })
                .or_insert(c.player_id);
            client_zones.push((c.player_id, c.latest_state.pos, c.routing_bucket, key));
        }
        self.zone_pop_owner = ZonePopulationOwner::new();
        if pop_mode == OneSyncPopulationMode::Infinity {
            let players_rtt: Vec<(PlayerId, [f32; 3], u32, u32)> = self
                .clients
                .values()
                .filter(|c| c.has_state)
                .map(|c| (c.player_id, c.latest_state.pos, c.routing_bucket, c.rtt_ms))
                .collect();
            self.zone_pop_owner.elect(&players_rtt);
        }

        for (pid, pos, bucket, key) in client_zones {
            let is_lowest = zone_lowest.get(&key) == Some(&pid);
            let want_owner = match pop_mode {
                OneSyncPopulationMode::Off => false,
                OneSyncPopulationMode::Vehicles => {
                    let nearby = self.entity_authority.count_nearby_in_bucket(
                        pos,
                        bucket,
                        ONESYNC_ZONE_RADIUS_M,
                    );
                    is_lowest && nearby < ZONE_TARGET_MIN_VEHICLES
                }
                OneSyncPopulationMode::Full => {
                    let nearby_vehs = self.entity_authority.count_nearby_in_bucket(
                        pos,
                        bucket,
                        ONESYNC_ZONE_RADIUS_M,
                    );
                    let nearby_peds = self.entity_authority.count_server_peds_in_zone(pos, bucket);
                    is_lowest
                        && (nearby_vehs < MAX_AMBIENT_VEHICLES_PER_ZONE
                            || nearby_peds < MAX_SERVER_PEDS_PER_ZONE)
                }
                OneSyncPopulationMode::Infinity => {
                    let is_rtt_owner = self.zone_pop_owner.is_zone_owner(pid, pos, bucket);
                    let nearby_vehs = self.entity_authority.count_nearby_in_bucket(
                        pos,
                        bucket,
                        ONESYNC_ZONE_RADIUS_M,
                    );
                    let nearby_peds = self.entity_authority.count_server_peds_in_zone(pos, bucket);
                    is_rtt_owner
                        && (nearby_vehs < MAX_AMBIENT_VEHICLES_PER_ZONE
                            || nearby_peds < MAX_SERVER_PEDS_PER_ZONE)
                }
            };
            let target = BagTarget::Player(pid);
            let already = matches!(
                self.state_bags.get(target, "world:pop_owner"),
                Some(BagValue::Bool(cur)) if *cur == want_owner
            );
            if !already {
                let delta = self.state_bags.apply_authoritative(
                    target,
                    "world:pop_owner".to_owned(),
                    BagValue::Bool(want_owner),
                    true,
                );
                self.pending_state_bag_deltas
                    .insert((target, "world:pop_owner".to_owned()), delta);
            }
        }
    }

    /// Why `ped_model` may not be this player's new character, or `None` when it may: one of
    /// the four player bodies, or (with `[characters] game_characters`) a listed game character
    /// whose group is open or for which the player holds `character.group.<name>`.
    fn character_model_refusal(&self, client_id: PlayerId, ped_model: u64) -> Option<String> {
        use americasm_proto::ped_catalog::{is_creator_body, ped_model_info};
        if is_creator_body(ped_model) {
            return None;
        }
        let Some(info) = ped_model_info(ped_model) else {
            return Some("that character is not available on this server".to_owned());
        };
        if !self.config.game_characters {
            return Some("this server only allows the player bodies".to_owned());
        }
        if self.config.locked_character_groups.contains(&info.group)
            && !self.is_client_ace_allowed(client_id, &info.group.permission())
        {
            return Some(format!(
                "{} characters are locked on this server",
                info.group.label()
            ));
        }
        None
    }

    fn persist_character(&self, cta_id: &str) {
        if let Some(db) = &self.db
            && let Some(rec) = self.character_store.get(cta_id)
        {
            db.enqueue_upsert_character(rec.clone());
        }
    }

    fn persist_economy(&self, cta_id: &str) {
        if let Some(acc) = self.economy.get(cta_id) {
            self.economy_bridge.mirror_account(acc.clone());
            if let Some(db) = &self.db {
                db.enqueue_upsert_economy(acc.clone());
            }
        }
    }

    fn world_policy_json(&self, include_ok: bool) -> String {
        let env = self.world_state.env();
        let sw = &self.sp_switches;
        let enable_police = !sw.disable_wanted;
        let purge_story = sw.disable_story_missions
            && sw.disable_cutscenes
            && sw.disable_sp_criminal_profile
            && sw.disable_sp_story_hud;
        let prefix = if include_ok { r#""ok":true,"# } else { "" };
        format!(
            r#"{{{prefix}"traffic_density":{},"ped_density":{},"enable_police":{},"purge_story":{},"disable_sp_economy":{},"pvp_friendly_fire":{},"clock_frozen":{},"clock_hour":{},"clock_minute":{},"weather":"{}"}}"#,
            self.traffic_density,
            self.ped_density,
            enable_police,
            purge_story,
            sw.disable_sp_economy,
            self.pvp_friendly_fire,
            env.freeze_clock,
            env.hour,
            env.minute,
            escape_json_str(&self.weather_name),
        )
    }

    fn apply_world_policy_patch(&mut self, patch: &WorldPolicyPatch) -> String {
        let now = Instant::now();
        let mut sw_patch = SwitchesPatch::default();
        if let Some(v) = patch.traffic_density {
            self.traffic_density = v.min(100);
        }
        if let Some(v) = patch.ped_density {
            self.ped_density = v.min(100);
        }
        if patch.traffic_density.is_some() || patch.ped_density.is_some() {
            sw_patch.server_controls_population =
                Some(self.traffic_density < 100 || self.ped_density < 100);
        }
        if let Some(police) = patch.enable_police {
            sw_patch.disable_wanted = Some(!police);
        }
        if let Some(purge) = patch.purge_story {
            sw_patch.disable_story_missions = Some(purge);
            sw_patch.disable_cutscenes = Some(purge);
            sw_patch.disable_sp_criminal_profile = Some(purge);
            sw_patch.disable_sp_story_hud = Some(purge);
        }
        if let Some(econ) = patch.disable_sp_economy {
            sw_patch.disable_sp_economy = Some(econ);
        }
        if let Some(pvp) = patch.pvp_friendly_fire {
            self.pvp_friendly_fire = pvp;
        }
        if patch.clock_frozen.is_some()
            || patch.clock_hour.is_some()
            || patch.clock_minute.is_some()
            || patch.weather.is_some()
        {
            sw_patch.server_controls_time_weather = Some(true);
        }

        if !sw_patch.is_empty() {
            let _ = self.apply_sp_switches_patch(&sw_patch);
        }

        let mut env = self.world_state.env().clone();
        env.server_controls_population = self.sp_switches.server_controls_population;
        env.population_density = f32::from(self.traffic_density.max(self.ped_density)) / 100.0;
        if let Some(police) = patch.enable_police {
            env.enable_wanted_police = police;
            let wanted_delta = self.state_bags.apply_authoritative(
                BagTarget::Global,
                "world:wanted_police",
                BagValue::Bool(police),
                true,
            );
            self.broadcast_reliable(ReliableMsg::StateBagDelta(wanted_delta), None, now);
        }
        if let Some(frozen) = patch.clock_frozen {
            env.freeze_clock = frozen;
        }
        if let Some(h) = patch.clock_hour {
            env.hour = h % 24;
        }
        if let Some(m) = patch.clock_minute {
            env.minute = m % 60;
        }
        if let Some(w) = &patch.weather {
            self.weather_name = w.clone();
            let wh = joaat_ascii_lower(w);
            env.weather_hash = wh;
            env.next_weather_hash = wh;
            env.transition_pct = 0.0;
        }
        let updated_env = self.world_state.set_env(env);
        self.broadcast_reliable(ReliableMsg::WorldEnvState(updated_env), None, now);

        let policy_json = self.world_policy_json(false);
        let delta = self.state_bags.apply_authoritative(
            BagTarget::Global,
            "world:policy",
            BagValue::Str(policy_json),
            true,
        );
        self.broadcast_reliable(ReliableMsg::StateBagDelta(delta), None, now);

        format!(
            "traffic={}%, ped={}%, police={}, purge={}, econ={}, pvp={}, freeze={}, {:02}:{:02} {}",
            self.traffic_density,
            self.ped_density,
            !self.sp_switches.disable_wanted,
            self.sp_switches.disable_story_missions,
            self.sp_switches.disable_sp_economy,
            self.pvp_friendly_fire,
            self.world_state.env().freeze_clock,
            self.world_state.env().hour,
            self.world_state.env().minute,
            self.weather_name
        )
    }
}

fn joaat_ascii_lower(s: &str) -> u32 {
    let mut hash: u32 = 0;
    for b in s.bytes() {
        hash = hash.wrapping_add(u32::from(b.to_ascii_lowercase()));
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash.wrapping_add(hash << 15)
}

impl Server {
    fn alloc_player_id(&mut self) -> Option<PlayerId> {
        for _ in 0..u16::MAX {
            let candidate = PlayerId(self.next_player_id);
            self.next_player_id = self.next_player_id.wrapping_add(1);
            if self.next_player_id == 0 {
                self.next_player_id = 1;
            }
            if candidate.is_valid()
                && !self.clients.contains_key(&candidate)
                && !self.bots.contains_key(&candidate)
            {
                return Some(candidate);
            }
        }
        None
    }

    fn alloc_vehicle_id(&mut self) -> NetEntityId {
        loop {
            let candidate = NetEntityId(self.next_vehicle_id);
            self.next_vehicle_id = self.next_vehicle_id.wrapping_add(1);
            if self.next_vehicle_id == 0 {
                self.next_vehicle_id = 1;
            }
            if candidate.is_valid()
                && !self.vehicles.contains_key(&candidate)
                && self.entity_authority.vehicle(candidate).is_none()
            {
                return candidate;
            }
        }
    }

    fn elapsed_ms_u32(&self, now: Instant) -> u32 {
        now.saturating_duration_since(self.started_at).as_millis() as u32
    }

    fn elapsed_ms_u64(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.started_at).as_millis())
            .unwrap_or(u64::MAX)
    }
}

/// Refills a client's outbound snapshot bandwidth token bucket for the current tick.
#[inline]
fn refill_client_egress_budget(client: &mut ClientSlot, max_egress_bps: u32, dt_secs: f64) {
    if max_egress_bps == 0 {
        client.egress_budget_bytes = f64::INFINITY;
        return;
    }
    let burst_cap = (f64::from(max_egress_bps) * 0.25).max((MAX_WIRE_PACKET_SIZE * 2) as f64);
    client.egress_budget_bytes =
        (client.egress_budget_bytes + f64::from(max_egress_bps) * dt_secs).min(burst_cap);
}

/// Packs and transmits MTU-safe compact quantized player snapshots for a single `client`
/// using acked-baseline dirty tracking, a starvation-proof per-peer priority accumulator,
/// and the per-client outbound bandwidth budget (zero steady-state heap allocations).
#[allow(clippy::too_many_arguments)]
fn send_compact_snapshots_for_client(
    client: &mut ClientSlot,
    actors: &CompactActorBuffers,
    server_tick: u32,
    server_time_ms: u32,
    max_egress_bps: u32,
    socket: &UdpSocket,
    tx_buf: &mut Vec<u8>,
    wire_tx_buf: &mut Vec<u8>,
    candidates: &mut Vec<(usize, u32, f32, bool, bool)>,
    tx_packets: &mut u64,
) {
    let id = client.player_id;
    let recipient_raw = u32::from(id.raw());
    let recipient_pos = client.latest_state.pos;
    let near_sq = crate::interest::NEAR_RADIUS_M * crate::interest::NEAR_RADIUS_M;
    let mid_sq = crate::interest::MID_RADIUS_M * crate::interest::MID_RADIUS_M;
    let recipient_bucket = client.routing_bucket;

    candidates.clear();
    for (idx, &(sid, spos, is_dirty, actor_bucket, actor_changed_tick)) in
        actors.meta.iter().enumerate()
    {
        if sid == id || actor_bucket != recipient_bucket {
            continue;
        }
        let raw_sid = u32::from(sid.raw());
        let first_sync = !client.seen_peers.contains(raw_sid);
        let phase = server_tick.wrapping_sub(recipient_raw.wrapping_add(raw_sid));

        let dx = recipient_pos[0] - spos[0];
        let dy = recipient_pos[1] - spos[1];
        let dist_sq = dx * dx + dy * dy;
        let is_near = dist_sq <= near_sq;

        // Acked-baseline dirty check: if this client has NOT yet acknowledged a snapshot tick
        // covering `actor_changed_tick` (e.g. due to WAN packet loss), keep treating the actor
        // as dirty even after the actor stops moving!
        let entry = client.peer_priority.entry(raw_sid).or_insert((0.0, 0));
        let acked_dirty = first_sync
            || is_dirty
            || actor_changed_tick > entry.1
            || (client.has_acked_snapshot
                && !(entry.1 >= actor_changed_tick
                    && snapshot_received(client.acked_snapshot_tick, client.acked_bits, entry.1)));

        // Starvation-proof priority accumulator: deferred peers keep accumulating priority until sent.
        let delta_prio: f32 = if first_sync {
            1000.0
        } else if acked_dirty {
            if is_near {
                12.0
            } else if dist_sq <= mid_sq {
                5.0
            } else {
                2.0
            }
        } else {
            0.5
        };
        entry.0 = (entry.0 + delta_prio).min(10_000.0);
        let prio = entry.0;

        // Rate-cadence filter (bypassed when accumulated priority reaches threshold so deferred
        // or unacked peers are NEVER starved!).
        if !first_sync && prio < 10.0 {
            if !acked_dirty {
                if phase % IDLE_HEARTBEAT_DIVISOR != 0 {
                    continue;
                }
            } else if !is_near {
                if dist_sq <= mid_sq {
                    if (phase & 1) != 0 {
                        continue;
                    }
                } else if (phase % 5) != 0 {
                    continue;
                }
            }
        }

        candidates.push((idx, raw_sid, prio, first_sync, is_near));
    }

    if candidates.is_empty() {
        return;
    }

    // Order highest-priority actors first (deterministic tie-break by actor index).
    if max_egress_bps > 0 && candidates.len() > 1 {
        candidates.sort_unstable_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    }

    let mut count_offset = 0usize;
    let mut pkt_count = 0usize;
    let overhead = (LMP2_DATA_HEADER_SIZE + LMP2_TAG_SIZE) as f64;
    let mut budget_exhausted = false;
    // Defer `seen_peers` / `peer_priority` commit until the packet passes egress budget & sends (`P0-11`).
    let mut pkt_peers: [(u32, bool); MAX_COMPACT_STATES_PER_PACKET] =
        [(0, false); MAX_COMPACT_STATES_PER_PACKET];

    let commit_sent_peers = |client: &mut ClientSlot, sent: &[(u32, bool)]| {
        for &(raw_sid, first_sync) in sent {
            if first_sync {
                client.seen_peers.insert(raw_sid);
            }
            if let Some(p) = client.peer_priority.get_mut(&raw_sid) {
                p.0 = 0.0;
                p.1 = server_tick;
            }
        }
    };

    for &(idx, raw_sid, _prio, first_sync, is_near) in candidates.iter() {
        let phase = server_tick.wrapping_sub(recipient_raw.wrapping_add(raw_sid));
        // Phase-aligned 3 s model refresh (`90` is a multiple of 1, 2, 5, 15) guarantees recovery
        // of non-zero `ped_model` if the initial unreliable `first_sync` UDP datagram was dropped.
        let send_model = first_sync || (phase % PLAYER_MODEL_REFRESH_DIVISOR == 0);
        let record: &[u8] = if send_model {
            let (s, e) = actors.near_first_spans[idx];
            &actors.near_first[s as usize..e as usize]
        } else if is_near {
            let (s, e) = actors.near_steady_spans[idx];
            &actors.near_steady[s as usize..e as usize]
        } else {
            let (s, e) = actors.far_steady_spans[idx];
            &actors.far_steady[s as usize..e as usize]
        };

        if pkt_count > 0
            && (pkt_count >= MAX_COMPACT_STATES_PER_PACKET
                || tx_buf.len() + record.len() > MAX_PACKET_SIZE)
        {
            let wire_cost = tx_buf.len() as f64 + overhead;
            if max_egress_bps > 0 && client.egress_budget_bytes < wire_cost {
                budget_exhausted = true;
                break;
            }
            if !flush_compact_packet(
                client,
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                count_offset,
                pkt_count,
                overhead,
            ) {
                // Not sent: these peers keep their priority and first-sync state.
                budget_exhausted = true;
                break;
            }
            commit_sent_peers(client, &pkt_peers[..pkt_count]);
            pkt_count = 0;
        }

        if pkt_count == 0 {
            let min_pkt_cost = (PACKET_HEADER_SIZE + 9 + record.len()) as f64 + overhead;
            if max_egress_bps > 0 && client.egress_budget_bytes < min_pkt_cost {
                budget_exhausted = true;
                break;
            }
            let hdr = client.reliable.next_unreliable_header();
            count_offset = begin_compact_state_snapshot(hdr, server_tick, server_time_ms, tx_buf);
        } else if max_egress_bps > 0
            && client.egress_budget_bytes < (tx_buf.len() + record.len()) as f64 + overhead
        {
            // Flush what already fits within the client's bandwidth budget, then stop for this tick!
            if flush_compact_packet(
                client,
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                count_offset,
                pkt_count,
                overhead,
            ) {
                commit_sent_peers(client, &pkt_peers[..pkt_count]);
            }
            pkt_count = 0;
            budget_exhausted = true;
            break;
        }

        pkt_peers[pkt_count] = (raw_sid, first_sync);
        tx_buf.extend_from_slice(record);
        pkt_count += 1;
    }

    if pkt_count > 0 && !budget_exhausted {
        let wire_cost = tx_buf.len() as f64 + overhead;
        if (max_egress_bps == 0 || client.egress_budget_bytes >= wire_cost)
            && flush_compact_packet(
                client,
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                count_offset,
                pkt_count,
                overhead,
            )
        {
            commit_sent_peers(client, &pkt_peers[..pkt_count]);
        }
    }
}

/// Finishes the open compact snapshot packet in `tx_buf`, encrypts and sends it, and charges its
/// wire cost to the client's egress budget. Returns `false` (charging nothing) when the datagram
/// did not leave, so the caller keeps the packet's entities pending for the next tick.
#[allow(clippy::too_many_arguments)]
#[inline]
fn flush_compact_packet(
    client: &mut ClientSlot,
    socket: &UdpSocket,
    tx_buf: &mut [u8],
    wire_tx_buf: &mut Vec<u8>,
    tx_packets: &mut u64,
    count_offset: usize,
    pkt_count: usize,
    overhead: f64,
) -> bool {
    let wire_cost = tx_buf.len() as f64 + overhead;
    finish_compact_snapshot_packet(tx_buf, count_offset, pkt_count as u8);
    if !send_tx_buf_encrypted(
        socket,
        tx_buf,
        wire_tx_buf,
        tx_packets,
        client.addr,
        &mut client.cipher,
    ) {
        return false;
    }
    client.egress_bytes_sent = client.egress_bytes_sent.saturating_add(wire_cost as u64);
    if client.egress_budget_bytes.is_finite() {
        client.egress_budget_bytes = (client.egress_budget_bytes - wire_cost).max(0.0);
    }
    true
}

/// Packs and transmits MTU-safe compact quantized vehicle snapshots for a single `client`
/// from the pre-encoded per-tick `CompactVehicleBuffers` (zero heap allocations).
///
/// Stationary parked vehicles use [`IDLE_HEARTBEAT_DIVISOR`] (15 ticks ~ 0.6 s << 10 s client TTL),
/// cutting parked-car egress by ~93% at 32–64 players while enforcing `max_egress_bps`.
///
/// Vehicles go before players each tick, so while another player shares the recipient's bucket
/// they may not spend the last [`ACTOR_EGRESS_RESERVE_SHARE`] of this tick's refill. The pass
/// starts at the first vehicle the previous pass could not afford (`vehicle_cursor`), so under a
/// saturated budget every car gets its turn instead of the ones stored first.
#[allow(clippy::too_many_arguments)]
fn send_compact_vehicles_for_client(
    client: &mut ClientSlot,
    vehicles: &CompactVehicleBuffers,
    actors: &CompactActorBuffers,
    server_tick: u32,
    max_egress_bps: u32,
    dt_secs: f64,
    socket: &UdpSocket,
    tx_buf: &mut Vec<u8>,
    wire_tx_buf: &mut Vec<u8>,
    tx_packets: &mut u64,
) {
    let total = vehicles.meta.len();
    if total == 0 {
        return;
    }
    let recipient_raw = u32::from(client.player_id.raw());
    let recipient_pos = client.latest_state.pos;
    let near_sq = crate::interest::NEAR_RADIUS_M * crate::interest::NEAR_RADIUS_M;
    let mid_sq = crate::interest::MID_RADIUS_M * crate::interest::MID_RADIUS_M;

    let recipient_bucket = client.routing_bucket;
    let limited = max_egress_bps > 0;
    let actor_reserve = if limited
        && actors
            .meta
            .iter()
            .any(|m| m.0 != client.player_id && m.3 == recipient_bucket)
    {
        f64::from(max_egress_bps) * dt_secs * ACTOR_EGRESS_RESERVE_SHARE
    } else {
        0.0
    };
    let overhead = (LMP2_DATA_HEADER_SIZE + LMP2_TAG_SIZE) as f64;
    let mut count_offset = 0usize;
    let mut pkt_count = 0usize;
    // Table index of the first vehicle in the open packet.
    let mut pkt_start = 0usize;
    // Where the next pass starts when this one runs out of budget (or the socket refuses).
    let mut stopped_at: Option<usize> = None;
    let mut pkt_vehs: [(u32, bool); MAX_COMPACT_VEHICLES_PER_PACKET] =
        [(0, false); MAX_COMPACT_VEHICLES_PER_PACKET];
    let start = client.vehicle_cursor % total;

    for step in 0..total {
        let idx = (start + step) % total;
        let (raw_vid, vpos, is_dirty, veh_bucket) = vehicles.meta[idx];
        if veh_bucket != recipient_bucket {
            continue;
        }
        let first_sync = !client.seen_vehicles.contains(raw_vid);
        let phase = server_tick.wrapping_sub(recipient_raw.wrapping_add(raw_vid & 0xFFFF));
        let dx = recipient_pos[0] - vpos[0];
        let dy = recipient_pos[1] - vpos[1];
        let dist_sq = dx * dx + dy * dy;
        let is_near = dist_sq <= near_sq;

        if !first_sync {
            if !is_dirty {
                if phase % IDLE_HEARTBEAT_DIVISOR != 0 {
                    continue;
                }
            } else if !is_near {
                if dist_sq <= mid_sq {
                    if (phase & 1) != 0 {
                        continue;
                    }
                } else if (phase % 5) != 0 {
                    continue;
                }
            }
        }

        // Phase-aligned 2 s model refresh (`60` is a multiple of 1, 2, 5, 15) guarantees recovery
        // of non-zero `vehicle.model` even if the initial unreliable `VehicleSnapshot` was dropped.
        let send_model = first_sync || (phase % VEHICLE_MODEL_REFRESH_DIVISOR == 0);
        let record: &[u8] = if send_model {
            let (s, e) = vehicles.near_first_spans[idx];
            &vehicles.near_first[s as usize..e as usize]
        } else if is_near {
            let (s, e) = vehicles.near_steady_spans[idx];
            &vehicles.near_steady[s as usize..e as usize]
        } else {
            let (s, e) = vehicles.far_steady_spans[idx];
            &vehicles.far_steady[s as usize..e as usize]
        };

        if pkt_count > 0
            && (pkt_count >= MAX_COMPACT_VEHICLES_PER_PACKET
                || tx_buf.len() + record.len() > MAX_PACKET_SIZE)
        {
            let wire_cost = tx_buf.len() as f64 + overhead;
            if limited && client.egress_budget_bytes - actor_reserve < wire_cost {
                stopped_at = Some(pkt_start);
                pkt_count = 0;
                break;
            }
            let sent = flush_compact_packet(
                client,
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                count_offset,
                pkt_count,
                overhead,
            );
            if !sent {
                stopped_at = Some(pkt_start);
                pkt_count = 0;
                break;
            }
            for &(vid, was_first) in &pkt_vehs[..pkt_count] {
                if was_first {
                    client.seen_vehicles.insert(vid);
                }
            }
            pkt_count = 0;
        }

        if pkt_count == 0 {
            let min_pkt_cost = (PACKET_HEADER_SIZE + 6 + record.len()) as f64 + overhead;
            if limited && client.egress_budget_bytes - actor_reserve < min_pkt_cost {
                stopped_at = Some(idx);
                break;
            }
            let hdr = client.reliable.next_unreliable_header();
            count_offset = begin_compact_vehicle_snapshot(hdr, server_tick, tx_buf);
            pkt_start = idx;
        } else if limited
            && client.egress_budget_bytes - actor_reserve
                < (tx_buf.len() + record.len()) as f64 + overhead
        {
            // Flush what already fits within the budget, then stop for this tick.
            let sent = flush_compact_packet(
                client,
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                count_offset,
                pkt_count,
                overhead,
            );
            if sent {
                for &(vid, was_first) in &pkt_vehs[..pkt_count] {
                    if was_first {
                        client.seen_vehicles.insert(vid);
                    }
                }
            }
            stopped_at = Some(if sent { idx } else { pkt_start });
            pkt_count = 0;
            break;
        }
        pkt_vehs[pkt_count] = (raw_vid, first_sync);
        tx_buf.extend_from_slice(record);
        pkt_count += 1;
    }

    if pkt_count > 0 {
        let wire_cost = tx_buf.len() as f64 + overhead;
        let sent = (!limited || client.egress_budget_bytes - actor_reserve >= wire_cost)
            && flush_compact_packet(
                client,
                socket,
                tx_buf,
                wire_tx_buf,
                tx_packets,
                count_offset,
                pkt_count,
                overhead,
            );
        if sent {
            for &(vid, was_first) in &pkt_vehs[..pkt_count] {
                if was_first {
                    client.seen_vehicles.insert(vid);
                }
            }
        } else {
            stopped_at = Some(pkt_start);
        }
    }
    if let Some(cursor) = stopped_at {
        client.vehicle_cursor = cursor;
    }
}

/// Encrypts `plain_tx_buf` with `cipher` into `wire_tx_buf` and transmits it over `socket`.
/// Split-borrow helper allowing zero-allocation per-client loops directly over `self.clients`.
///
/// Returns `true` only when the encrypted datagram was handed to the socket, so callers commit
/// replication bookkeeping (seen sets, priorities, budget) for packets that actually left.
#[inline]
fn send_tx_buf_encrypted(
    socket: &UdpSocket,
    plain_tx_buf: &[u8],
    wire_tx_buf: &mut Vec<u8>,
    tx_packets: &mut u64,
    addr: SocketAddr,
    cipher: &mut SessionCipher,
) -> bool {
    if let Err(err) = cipher.encrypt_into(plain_tx_buf, wire_tx_buf) {
        tracing::error!(%addr, %err, "failed to encrypt outgoing server packet");
        return false;
    }
    match socket.send_to(wire_tx_buf, addr) {
        Ok(_) => {
            *tx_packets = tx_packets.saturating_add(1);
            true
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
        Err(e) => {
            tracing::debug!(%addr, %e, "server UDP send error");
            false
        }
    }
}

/// Charges a reliable, retransmitted or ack-only datagram against the client's per-tick egress
/// budget, so those bytes are not spent a second time by the next motion snapshot. The budget
/// floors at zero: essential reliable traffic is never refused here, it only shrinks what the
/// following tick may spend on motion (the refill still arrives every tick).
#[inline]
fn charge_non_motion_egress(client: &mut ClientSlot, wire_bytes: usize) {
    if client.egress_budget_bytes.is_finite() {
        client.egress_budget_bytes = (client.egress_budget_bytes - wire_bytes as f64).max(0.0);
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Spawns a single bounded background worker that delivers signed heartbeats to `masterlist_url`
/// without ever blocking the UDP server tick loop. Exits automatically when `Server` drops.
fn spawn_heartbeat_worker(
    base_url: String,
) -> (
    SyncSender<SignedHeartbeat>,
    mpsc::Receiver<Result<u16, String>>,
) {
    let (tx, rx) = mpsc::sync_channel::<SignedHeartbeat>(2);
    let (result_tx, result_rx) = mpsc::sync_channel::<Result<u16, String>>(8);
    let _ = thread::Builder::new()
        .name("americasm-server-masterlist".to_owned())
        .spawn(move || {
            while let Ok(hb) = rx.recv() {
                let outcome = post_signed_heartbeat_http(&base_url, &hb).map_err(|err| {
                    tracing::warn!(url = %base_url, %err, "masterlist heartbeat delivery failed");
                    err.to_string()
                });
                let _ = result_tx.try_send(outcome);
            }
        });
    (tx, result_rx)
}

/// Splits a masterlist URL into `(host:port, base path)`. Only plain `http://` (or no scheme)
/// is supported; any other scheme is an error instead of being sent as a host name.
fn masterlist_http_target(base_url: &str) -> io::Result<(String, String)> {
    let trimmed = base_url.trim();
    let stripped = match trimmed.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
        Some((scheme, _)) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported masterlist URL scheme '{scheme}' (only http:// is supported)"),
            ));
        }
        None => trimmed,
    };
    let (host_port, base_path) = match stripped.split_once('/') {
        Some((h, p)) => (h.to_owned(), format!("/{p}")),
        None => (stripped.to_owned(), String::new()),
    };
    if host_port.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "masterlist URL has no host",
        ));
    }
    let host_port = if host_port.contains(':') {
        host_port
    } else {
        format!("{host_port}:{DEFAULT_MASTERLIST_PORT}")
    };
    Ok((host_port, base_path))
}

/// Posts one heartbeat and returns the masterlist's HTTP status; a non-2xx answer is an error.
fn post_signed_heartbeat_http(base_url: &str, hb: &SignedHeartbeat) -> io::Result<u16> {
    let (host_port, base_path) = masterlist_http_target(base_url)?;
    let addr = host_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, host_port.clone()))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;

    let path = format!("{}/v1/heartbeat", base_path.trim_end_matches('/'));
    let body = hb.to_json();
    let req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    stream.write_all(req.as_bytes())?;
    let mut head = [0u8; 256];
    let mut len = 0usize;
    while len < head.len() && !head[..len].contains(&b'\n') {
        match stream.read(&mut head[len..])? {
            0 => break,
            n => len += n,
        }
    }
    let status = std::str::from_utf8(&head[..len])
        .ok()
        .and_then(|s| s.strip_prefix("HTTP/1."))
        .and_then(|s| s.get(2..5))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "masterlist sent no HTTP status line",
            )
        })?;
    if (200..300).contains(&status) {
        Ok(status)
    } else {
        Err(io::Error::other(format!(
            "masterlist rejected the heartbeat with HTTP {status}"
        )))
    }
}

/// Explicit strict allowlist of State Bag keys a non-admin player may write on their own `Player(id)` bag.
///
/// Server-authoritative keys (`admin:frozen`, `admin:spectate`, `character:*`, `economy:*`,
/// `routing_bucket`, etc.) are strictly forbidden from direct client mutation.
pub fn is_client_writable_player_bag_key(key: &str) -> bool {
    key == "player:anim"
        || key == "player:voice_mode"
        || key
            .strip_prefix("player:custom:")
            .is_some_and(|s| !s.is_empty())
}

/// Explicit strict allowlist of State Bag keys a non-admin entity owner may write on their owned `Entity(id)`.
pub fn is_client_writable_entity_bag_key(key: &str) -> bool {
    key == "entity:anim"
        || key == "entity:lights"
        || key
            .strip_prefix("entity:custom:")
            .is_some_and(|s| !s.is_empty())
}

/// Checks whether a client-relayed `NetEvent` name matches the server's explicit allowlist.
pub fn is_allowed_client_relay_event(name: &str, allowlist: &[String]) -> bool {
    allowlist.iter().any(|rule| {
        if let Some(prefix) = rule.strip_suffix('*') {
            !prefix.is_empty() && name.starts_with(prefix) && name.len() > prefix.len()
        } else {
            name == rule
        }
    })
}

fn is_local_or_lan_ip(ip: IpAddr) -> bool {
    match canonicalize_ip(ip) {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

// Reserve reliable sequence numbers only for encodable leave/disconnect messages.
fn wire_reason(mut reason: String) -> String {
    let mut end = reason.len().min(americasm_proto::MAX_STRING_LEN);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason.truncate(end);
    reason
}

/// The text a player sees on the disconnect card for a server-side ending.
fn player_facing_disconnect_reason(reason: &str) -> String {
    match reason {
        "timeout" => {
            "Lost connection to server (the server stopped hearing from your game).".to_owned()
        }
        "kicked" => "You were kicked from the server.".to_owned(),
        "reliable queue overflow" | "reliable reorder gap timeout" => {
            "Disconnected: the connection to the server broke down (too many lost packets)."
                .to_owned()
        }
        other if other.ends_with(" flood") || other == "event rate limit" => {
            format!("Kicked by the anticheat: your game sent far too many messages ({other}).")
        }
        other if other.starts_with("banned: ") => {
            format!(
                "You are banned from this server ({}).",
                &other["banned: ".len()..]
            )
        }
        other => other.to_owned(),
    }
}


/// The name chat shows for a player with a character: "First Last", trimmed, or `None` when the
/// character has no name yet (the profile nickname is used then).
fn chat_character_name(first: &str, last: &str) -> Option<String> {
    let name = format!("{} {}", first.trim(), last.trim());
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}


#[cfg(test)]
mod chat_name_tests {
    use super::chat_character_name;

    #[test]
    fn chat_uses_the_character_name() {
        assert_eq!(chat_character_name("Gargamel", "Smith").as_deref(), Some("Gargamel Smith"));
        assert_eq!(chat_character_name(" Gargamel ", "").as_deref(), Some("Gargamel"));
        assert_eq!(chat_character_name("", "  "), None);
    }
}
#[cfg(test)]
mod tests {
    /// The setup wizard's visibility edit must never turn the whitelist off: "private" only
    /// unlists the server, it does not let strangers in.
    #[test]
    fn setup_visibility_change_keeps_whitelist() {
        use super::{Server, ServerConfig};
        use crate::admin_http::{AdminApiRequest, SetupWizardPatch};
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            whitelist_only: true,
            ..ServerConfig::default()
        })
        .expect("bind server");
        for (vis, want) in [
            ("private", true),
            ("public", true),
            ("private", true),
            ("public-whitelisted", true),
            ("private", true),
        ] {
            let (status, body) = server.handle_admin_api_request(AdminApiRequest::SaveSetup {
                patch: SetupWizardPatch {
                    visibility: Some(vis.to_owned()),
                    ..SetupWizardPatch::default()
                },
            });
            assert_eq!(status, 200, "{body}");
            assert_eq!(server.is_whitelist_only(), want, "after visibility={vis}");
        }
        // Turning the whitelist off is its own, deliberate action.
        server.set_whitelist_only(false);
        let _ = server.handle_admin_api_request(AdminApiRequest::SaveSetup {
            patch: SetupWizardPatch {
                visibility: Some("public-whitelisted".to_owned()),
                ..SetupWizardPatch::default()
            },
        });
        assert!(server.is_whitelist_only());
        server.shutdown();
    }

    #[test]
    fn slow_tick_top_phases_and_capacity_json() {
        use super::{capacity_json, top_phases};
        assert_eq!(
            top_phases(&[5, 900, 40, 700, 0, 800]),
            "evict_housekeeping=900us, heartbeat_telemetry=800us, reliable_resends=700us"
        );
        assert_eq!(
            capacity_json(&[("a", 3, 10)]),
            r#"[{"name":"a","used":3,"cap":10}]"#
        );
    }

    #[test]
    fn vehicle_updates_pair_with_their_frame_and_stamp_from_motion() {
        use super::{same_vehicle_frame, stamp_from_motion};

        // Same frame: identical position (allowing float noise); the next frame of a moving car
        // is never mistaken for it.
        assert!(same_vehicle_frame([10.0, 5.0, 1.0], [10.01, 5.0, 1.0]));
        assert!(!same_vehicle_frame([10.0, 5.0, 1.0], [10.5, 5.0, 1.0]));
        assert!(!same_vehicle_frame([f32::NAN, 0.0, 0.0], [0.0, 0.0, 0.0]));
        // 20 m/s along +x: 1 m ahead of the state stamped 1000 is 50 ms later, 1 m behind is
        // 50 ms earlier (the update overtook the state on the wire).
        let vel = [20.0, 0.0, 0.0];
        assert_eq!(
            stamp_from_motion(1_000, [0.0; 3], [1.0, 0.0, 0.0], vel),
            Some(1_050)
        );
        assert_eq!(
            stamp_from_motion(1_000, [0.0; 3], [-1.0, 0.0, 0.0], vel),
            Some(950)
        );
        // Slow cars, offsets beyond the pairing window and stamps before zero give nothing.
        assert_eq!(
            stamp_from_motion(1_000, [0.0; 3], [0.1, 0.0, 0.0], [0.2, 0.0, 0.0]),
            None
        );
        assert_eq!(
            stamp_from_motion(1_000, [0.0; 3], [10.0, 0.0, 0.0], vel),
            None
        );
        assert_eq!(stamp_from_motion(10, [0.0; 3], [-1.0, 0.0, 0.0], vel), None);
    }

    #[test]
    fn snapshot_received_uses_bitmask() {
        use super::snapshot_received;
        assert!(snapshot_received(100, 0, 100));
        assert!(snapshot_received(100, 0b101, 98));
        assert!(!snapshot_received(100, 0b101, 99));
        assert!(!snapshot_received(100, u64::MAX, 30));
        assert!(!snapshot_received(100, u64::MAX, 101));
    }

    #[test]
    fn non_finite_client_states_are_detected() {
        use super::{player_state_finite, vehicle_state_finite};
        let mut v = VehicleState::default();
        assert!(vehicle_state_finite(&v));
        v.rot_quat[2] = f32::NAN;
        assert!(!vehicle_state_finite(&v));
        let mut v = VehicleState::default();
        v.pos[0] = f32::INFINITY;
        assert!(!vehicle_state_finite(&v));
        let mut p = PlayerState::default();
        assert!(player_state_finite(&p));
        p.veh_heading = f32::NAN;
        assert!(!player_state_finite(&p));
    }

    #[test]
    fn snapshot_ack_from_the_future_is_rejected() {
        use super::snapshot_ack_plausible;
        assert!(snapshot_ack_plausible(100, 100));
        assert!(snapshot_ack_plausible(90, 100));
        assert!(!snapshot_ack_plausible(u32::MAX / 2, 100));
        assert!(!snapshot_ack_plausible(101, 100));
        // Across the u32 wrap: tick 2 is not ahead of server tick 5, tick 7 is.
        assert!(snapshot_ack_plausible(u32::MAX, 5));
        assert!(!snapshot_ack_plausible(7, 5));
    }

    #[test]
    fn seq_is_stale_handles_equal_older_newer_and_wrap() {
        use super::seq_is_stale;
        assert!(seq_is_stale(5, 5));
        assert!(seq_is_stale(5, 4));
        assert!(!seq_is_stale(5, 6));
        assert!(!seq_is_stale(u32::MAX - 1, 2));
        assert!(seq_is_stale(2, u32::MAX - 1));
    }

    use super::*;

    #[test]
    fn start_up_bot_models_parse_hex_and_skip_junk() {
        assert_eq!(
            parse_bot_models("0xFBF1DAE41545B75D, 0x6B13B6B43F959856"),
            vec![0xFBF1_DAE4_1545_B75D, 0x6B13_B6B4_3F95_9856]
        );
        assert_eq!(parse_bot_models("0,zz,"), Vec::<u64>::new());
    }

    #[test]
    fn a_fixed_drive_bot_centre_parses_three_finite_numbers_only() {
        assert_eq!(
            parse_drive_bot_center("-5284.2, 3466.2,65.9"),
            Some([-5284.2, 3466.2, 65.9])
        );
        assert_eq!(parse_drive_bot_center("-5284.2,3466.2"), None);
        assert_eq!(parse_drive_bot_center("1,2,nan"), None);
        assert_eq!(parse_drive_bot_center("a,b,c"), None);
    }

    #[test]
    fn crowd_roam_locks_world_anchor_walks_independently_and_never_tethers() {
        let t0 = Instant::now();
        let spawn_origin = [100.0f32, -200.0, 25.0];

        // Spawn 20 bots around spawn_origin: every anchor must lie in [12 m, 65 m] radius.
        let mut bots: Vec<CrowdRoamState> = (1..=20)
            .map(|n| CrowdRoamState::new(n, Some(spawn_origin), t0))
            .collect();

        for b in &bots {
            let anchor = b.anchor.expect("anchor locked on spawn");
            let dx = anchor[0] - spawn_origin[0];
            let dy = anchor[1] - spawn_origin[1];
            let r = (dx * dx + dy * dy).sqrt();
            assert!(
                (CROWD_SPAWN_MIN_RADIUS_M - 0.01..=CROWD_SPAWN_MAX_RADIUS_M + 0.01).contains(&r),
                "bot {} anchor radius {r:.2} m outside 12..=65 m",
                b.bot_num
            );
            assert!((anchor[2] - spawn_origin[2]).abs() < 1e-4);
        }

        // Move the "player" 80 m away & +15 m higher in Z, then simulate 30 s of wandering.
        let moved_player = [
            spawn_origin[0] + 80.0,
            spawn_origin[1] + 50.0,
            spawn_origin[2] + 15.0,
        ];
        let mut saw_walking = false;
        let mut saw_idle_pause = false;

        let mut now = t0;
        for _ in 0..300 {
            now += Duration::from_millis(100);
            for b in &mut bots {
                let fixed_anchor = b.anchor.expect("anchor stays locked");
                b.step(now, Some(moved_player));

                // Anchor & Z MUST NEVER drift toward moved_player!
                assert_eq!(b.anchor, Some(fixed_anchor));
                assert!((b.pos[2] - fixed_anchor[2]).abs() < 1e-4);

                let adx = b.pos[0] - fixed_anchor[0];
                let ady = b.pos[1] - fixed_anchor[1];
                let from_anchor = (adx * adx + ady * ady).sqrt();
                assert!(
                    from_anchor <= CROWD_WAYPOINT_MAX_RADIUS_M + 0.5,
                    "bot {} drifted {from_anchor:.2} m from fixed world anchor",
                    b.bot_num
                );

                let speed = (b.vel[0] * b.vel[0] + b.vel[1] * b.vel[1]).sqrt();
                if speed > 0.1 {
                    saw_walking = true;
                    assert!(
                        (CROWD_WALK_SPEED_MIN_MPS - 0.05..=CROWD_WALK_SPEED_MAX_MPS + 0.05)
                            .contains(&speed),
                        "unnatural walk speed {speed:.2} m/s"
                    );
                    let expected_hdg = (-b.vel[0]).atan2(b.vel[1]);
                    assert!((b.heading - expected_hdg).abs() < 1e-3);
                } else if b.idle_remaining_s > 0.0 {
                    saw_idle_pause = true;
                }
            }
        }
        assert!(
            saw_walking,
            "crowd bots must walk smoothly between waypoints"
        );
        assert!(saw_idle_pause, "crowd bots must pause idly between walks");
    }

    fn review_server() -> Server {
        Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            web_panel_bind: None,
            enable_anticheat: true,
            ..ServerConfig::default()
        })
        .unwrap()
    }

    fn review_connect(server: &mut Server) -> (PlayerId, americasm_proto::ClientTransport) {
        let mut client = americasm_proto::ClientTransport::new();
        client
            .connect(&server.local_addr().to_string(), "Tester", 1)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while client.local_player_id().is_none() && Instant::now() < deadline {
            server.step(Instant::now());
            client.poll();
            thread::sleep(Duration::from_millis(2));
        }
        (client.local_player_id().unwrap(), client)
    }

    #[test]
    fn review_large_resource_catalog_allows_join() {
        let mut server = review_server();
        server.resources = (0..MAX_RESOURCES_IN_WELCOME)
            .map(|i| format!("americasm-resource-{i:02}"))
            .collect();
        let (_pid, client) = review_connect(&mut server);
        assert!(client.is_encrypted());
    }

    #[test]
    fn review_script_flush_preserves_balance_and_equipment() {
        use americasm_scripting::ScriptHostApi;
        let mut server = review_server();
        let (pid, _client) = review_connect(&mut server);
        let id = server.clients.get(&pid).unwrap().identity_id.clone();
        server.economy_bridge.set_money(pid, "cash", 1234).unwrap();
        assert!(
            server
                .resource_mgr
                .host()
                .give_player_weapon("test", pid, 123, 1)
                .unwrap()
        );
        server.flush_script_outputs(Instant::now());
        let acc = server.economy.get(id.as_str()).unwrap();
        assert_eq!(acc.cash, 1234);
        assert!(acc.weapons.contains(&123));
        assert_eq!(server.economy_bridge.get_money(pid, "cash").unwrap(), 1234);
    }

    #[test]
    fn review_transfer_is_one_persistence_command() {
        let path = std::env::temp_dir().join(format!("review-transfer-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        let bridge = ServerEconomyBridge::new(vec![], Some(db.handle()));
        for id in [1, 2] {
            let mut account = PlayerAccount::new(format!("cta:review{id}"));
            account.cash = 100;
            bridge.register_player(PlayerId(id), account);
        }
        let before = db.handle().enqueued_writes();
        bridge
            .transfer_money(PlayerId(1), PlayerId(2), "cash", 20)
            .unwrap();
        let writes = db.handle().enqueued_writes() - before;
        db.shutdown().unwrap();
        let (mut reopened, snap) = ServerDb::open(&path, None, None, None).unwrap();
        let mut balances: Vec<_> = snap.economy_accounts.iter().map(|a| a.cash).collect();
        balances.sort_unstable();
        reopened.shutdown().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(balances, [80, 120]);
        assert_eq!(writes, 1);
    }

    #[test]
    fn review_long_kick_reaches_client() {
        let mut server = review_server();
        let (pid, mut client) = review_connect(&mut server);
        let reason = format!("k{}", "\u{e5}".repeat(180));
        assert!(server.kick(pid, &reason));
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if client
                .poll()
                .events
                .iter()
                .any(|e| matches!(e, americasm_proto::ClientEvent::Disconnected { .. }))
            {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("no disconnect notice");
    }

    #[test]
    fn review_departure_cancels_deferred_join() {
        let mut server = review_server();
        let (pid, _client) = review_connect(&mut server);
        let other = PlayerId(42);
        server
            .clients
            .get_mut(&pid)
            .unwrap()
            .pending_join_msgs
            .push_back(ReliableMsg::PlayerJoin {
                player: PeerInfo {
                    player_id: other,
                    nickname: "gone".into(),
                    ped_model: 1,
                },
            });
        server.forget_peer(u32::from(other.raw()));
        assert!(
            !server
                .clients
                .get(&pid)
                .unwrap()
                .pending_join_msgs
                .iter()
                .any(|msg| {
                    matches!(msg, ReliableMsg::PlayerJoin { player } if player.player_id == other)
                })
        );
    }

    #[test]
    fn review_respawn_accepts_first_authorized_position() {
        use crate::anticheat::MovementMode::OnFoot;
        let mut server = review_server();
        let (pid, _client) = review_connect(&mut server);
        let now = Instant::now();
        server
            .anticheat_v2
            .validate_movement(pid, [4000., 1000., 80.], OnFoot, 0, false, now)
            .unwrap();
        server.trigger_server_respawn(pid, now + Duration::from_millis(40));
        let pos = server.clients.get(&pid).unwrap().latest_state.pos;
        server
            .anticheat_v2
            .validate_movement(pid, pos, OnFoot, 0, false, now + Duration::from_millis(80))
            .unwrap();
    }

    #[test]
    fn unban_clears_a_salted_record_whose_plain_ban_is_gone() {
        let mut server = review_server();
        // The plain entry was evicted (ban cap) or replaced; only the salted record remains.
        server
            .salted_bans
            .add_ban_tokens("old-ban-7", "evicted", &["cta:gone"]);
        server
            .salted_bans
            .add_ban_tokens("other", "other", &["cta:other"]);
        assert!(server.salted_bans.match_tokens(&["cta:gone"]).is_some());
        assert!(server.unban("cta:gone"));
        assert!(server.salted_bans.match_tokens(&["cta:gone"]).is_none());
        assert!(server.salted_bans.match_tokens(&["cta:other"]).is_some());
        assert!(!server.unban("cta:never-banned"));
    }

    #[test]
    fn review_unban_revokes_linked_match_only() {
        let mut server = review_server();
        server
            .salted_bans
            .add_ban_tokens("other", "other", &["other"]);
        for target in ["cta:test", "127.0.0.2"] {
            server.bans.add_ban(BanEntry {
                identity_id: Some("cta:test".into()),
                ip: Some("127.0.0.2".parse().unwrap()),
                reason: "test".into(),
                created_unix_secs: BanList::now_unix_secs(),
                expires_unix_secs: None,
            });
            server
                .salted_bans
                .add_ban_tokens("cta:test", "test", &["cta:test", "127.0.0.2"]);
            assert!(server.unban(target));
            assert!(
                server
                    .salted_bans
                    .match_tokens(&["cta:test", "127.0.0.2"])
                    .is_none()
            );
            assert!(server.salted_bans.match_tokens(&["other"]).is_some());
        }
    }

    #[test]
    fn console_tp_emits_force_teleport_updates_authority_and_grants_ac_grace() {
        use americasm_proto::{ClientEvent, ClientTransport, ConnectionStatus};

        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            enable_anticheat: true,
            ..ServerConfig::default()
        };
        cfg.sanitize();
        let mut server = Server::bind(cfg).expect("bind server");
        let addr = server.local_addr().to_string();

        let mut client = ClientTransport::new();
        client.connect(&addr, "TpTester", 0x11).expect("connect");

        let connect_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < connect_deadline && client.status() != ConnectionStatus::Connected {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.status(), ConnectionStatus::Connected);
        let pid = client.local_player_id().expect("local player id");

        client
            .send_local_state(&PlayerState {
                pos: [0.0, 0.0, 10.0],
                heading: 0.75,
                ..PlayerState::default()
            })
            .expect("send initial state");
        for _ in 0..6 {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let _ = client.drain_force_teleports();

        let target_pos = [123.5, -456.25, 42.0];
        let (out, quit) = server.execute_command(
            ServerCommand::parse(&format!(
                "tp {} {} {} {}",
                pid.raw(),
                target_pos[0],
                target_pos[1],
                target_pos[2]
            ))
            .expect("parse tp")
            .expect("some tp"),
        );
        assert!(!quit);
        assert!(out.contains("Teleported"), "out={out}");

        let mut saw_force_tp = None;
        let mut saw_admin_tp_evt = false;
        let tp_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < tp_deadline && (saw_force_tp.is_none() || !saw_admin_tp_evt) {
            server.step(Instant::now());
            for ev in client.poll().events {
                if let ClientEvent::NetEvent { name, .. } = ev
                    && name == "admin:tp"
                {
                    saw_admin_tp_evt = true;
                }
            }
            if let Some(ft) = client.drain_force_teleports().into_iter().next() {
                saw_force_tp = Some(ft);
            }
            thread::sleep(Duration::from_millis(5));
        }

        let ft = saw_force_tp.expect("console tp must emit ReliableMsg::ForceTeleport");
        assert_eq!(ft.pos, target_pos);
        assert!((ft.heading - 0.75).abs() < 1e-3);
        assert!(
            saw_admin_tp_evt,
            "console tp must preserve admin:tp NetEvent"
        );

        // Sending LocalState immediately at target_pos (> 470 m jump) must be accepted under AC grace!
        client
            .send_local_state(&PlayerState {
                pos: target_pos,
                heading: 0.75,
                ..PlayerState::default()
            })
            .expect("send post-tp state");
        for _ in 0..8 {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.status(), ConnectionStatus::Connected);
        assert!(
            client.drain_force_teleports().is_empty(),
            "post-tp state must NOT trigger anticheat snap-back"
        );
        assert_eq!(
            server.clients.get(&pid).map(|c| c.latest_state.pos),
            Some(target_pos)
        );

        client.disconnect("done");
        server.shutdown();
    }

    #[test]
    fn ping_rate_limit_drops_excess_pongs_and_reliable_overflow_disconnects_peer() {
        use americasm_proto::{ClientTransport, ConnectionStatus};

        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            ..ServerConfig::default()
        })
        .expect("bind");
        let addr = server.local_addr().to_string();

        let mut client = ClientTransport::new();
        client.connect(&addr, "FloodPeer", 0x1111).expect("connect");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && client.status() != ConnectionStatus::Connected {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.status(), ConnectionStatus::Connected);
        let pid = client.local_player_id().unwrap();

        // 1. Ping flood: 20 ReliableMsg::Ping within one instant -> <= 4 Pongs queued (`SEC-01`).
        let t0 = Instant::now();
        let before = server.clients.get(&pid).unwrap().reliable.in_flight_count();
        for i in 0..20u32 {
            server.handle_client_reliable(
                pid,
                ReliableMsg::Ping {
                    nonce: i + 1,
                    client_time_ms: i,
                },
                t0,
            );
        }
        let after = server.clients.get(&pid).unwrap().reliable.in_flight_count();
        assert!(
            after.saturating_sub(before) <= 4,
            "ping rate limiter must cap burst to <= 4 Pongs, got {}",
            after.saturating_sub(before)
        );

        // 2. Unacked reliable flood: queuing beyond MAX_IN_FLIGHT_BYTES disconnects stalled peer!
        // Largest encodable NetEvent payload (oversized ones are dropped before queueing).
        let big = vec![0xEEu8; americasm_proto::MAX_EVENT_PAYLOAD_LEN];
        for i in 0..1024 {
            if !server.clients.contains_key(&pid) {
                break;
            }
            let _ = server.queue_client_reliable(
                pid,
                ReliableLane::Events,
                ReliableMsg::NetEvent {
                    sender_id: PlayerId::SERVER,
                    target: EventTarget::Player(pid),
                    name: format!("flood:{i}"),
                    payload: big.clone(),
                },
                t0,
            );
        }
        assert!(
            !server.clients.contains_key(&pid),
            "stalled peer exceeding MAX_IN_FLIGHT_BYTES must be disconnected immediately"
        );

        server.shutdown();
    }

    #[test]
    fn ghost_bot_replays_the_anchor_late_with_its_own_car() {
        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 25,
            enable_anticheat: false,
            ..ServerConfig::default()
        };
        cfg.sanitize();
        let mut server = Server::bind(cfg).expect("bind server");
        let ghost = server.add_bot(BotMode::Ghost, 0).expect("ghost bot");
        let t0 = Instant::now();
        server.step(t0);
        assert!(
            !server.bots[&ghost].is_ready_for_snapshot(),
            "nothing to replay yet"
        );

        // The anchor walks east 1 m every 100 ms for 3 s, then sits in a car.
        let walk = |k: u32| PlayerState {
            pos: [k as f32, 5.0, 30.0],
            heading: 1.0,
            ..PlayerState::default()
        };
        for k in 0..30u32 {
            server.ghost_trail.push_back(GhostSample {
                at: t0 + Duration::from_millis(100 * u64::from(k)),
                state: walk(k),
                car: None,
            });
        }
        server.step(t0 + Duration::from_millis(3000));
        let st = server.bots[&ghost].latest_state.clone();
        assert!(server.bots[&ghost].is_ready_for_snapshot());
        assert_eq!(st.player_id, ghost);
        assert_eq!(
            st.pos,
            walk(10).pos,
            "2 s behind: where the anchor was at 1.0 s"
        );
        assert!(!st.veh_net_id.is_valid());

        let mut driving = walk(30);
        driving.veh_model = DRIVE_BOT_FALLBACK_MODEL;
        driving.seat_idx = 0;
        driving.veh_pos = [30.0, 5.0, 29.5];
        driving.flags = player_flags::IN_VEHICLE;
        server.ghost_trail.push_back(GhostSample {
            at: t0 + Duration::from_millis(3100),
            state: driving,
            car: Some(([0.0, 0.0, 0.0, 1.0], [8.0, 0.0, 0.0], [0.0; 3], 0.1)),
        });
        server.step(t0 + Duration::from_millis(5200));
        let st = server.bots[&ghost].latest_state.clone();
        let car = server
            .entity_authority
            .vehicle(st.veh_net_id)
            .cloned()
            .expect("the ghost drives its own car");
        assert_eq!(car.owner, ghost);
        assert_eq!(car.model, DRIVE_BOT_FALLBACK_MODEL);
        assert_eq!(st.seat_idx, 0);
        server.shutdown();
    }

    #[test]
    fn ghost_trail_keeps_only_what_the_last_ghost_needs() {
        let t0 = Instant::now();
        let mut trail: VecDeque<GhostSample> = (0..50u64)
            .map(|k| GhostSample {
                at: t0 + Duration::from_millis(100 * k),
                state: PlayerState::default(),
                car: None,
            })
            .collect();
        let now = t0 + Duration::from_millis(4900);
        assert!(ghost_sample_at(&trail, t0, Duration::from_secs(2)).is_none());
        let at = ghost_sample_at(&trail, now, Duration::from_secs(2)).map(|s| s.at);
        assert_eq!(at, Some(t0 + Duration::from_millis(2900)));
        trim_ghost_trail(&mut trail, now, Duration::from_secs(4));
        assert_eq!(
            trail.front().map(|s| s.at),
            Some(t0 + Duration::from_millis(900))
        );
        assert!(ghost_sample_at(&trail, now, Duration::from_secs(4)).is_some());
    }

    #[test]
    fn drive_bot_drives_its_own_car_with_a_consistent_motion_state() {
        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 25,
            enable_anticheat: false,
            ..ServerConfig::default()
        };
        cfg.sanitize();
        let mut server = Server::bind(cfg).expect("bind server");
        let bot = server.add_bot(BotMode::Drive, 0).expect("drive bot");
        let t0 = Instant::now();
        // With no real player it waits, hidden and without a car.
        server.step(t0);
        assert!(!server.bots[&bot].is_ready_for_snapshot());
        assert!(server.entity_authority.is_empty());

        let center = [100.0, -50.0, 30.0];
        server.bots.get_mut(&bot).expect("bot").drive_center = Some(center);
        let mut ticks = Vec::new();
        for k in 1..=75u64 {
            let now = t0 + Duration::from_millis(40 * k);
            server.step(now);
            let st = server.bots[&bot].latest_state.clone();
            let car = server
                .entity_authority
                .vehicle(st.veh_net_id)
                .cloned()
                .expect("the drive bot's car exists every tick");
            ticks.push((now, st, car));
        }
        let first_car = ticks[0].2.net_id;
        for (_, st, car) in &ticks {
            assert_ne!(st.flags & player_flags::IN_VEHICLE, 0);
            assert_eq!(st.seat_idx, 0);
            assert_eq!(car.net_id, first_car, "keeps one car");
            assert_eq!(car.owner, bot);
            assert_ne!(car.model, 0);
            assert_eq!(car.model, st.veh_model);
            assert_eq!(car.pos, st.veh_pos);
            let radius = (car.pos[0] - center[0]).hypot(car.pos[1] - center[1]);
            assert!((car.pos[2] - (center[2] - DRIVE_BOT_CAR_BELOW_PED_M)).abs() < 1e-4);
            assert!(
                (radius - DRIVE_BOT_RADIUS_M).abs() < 1e-3,
                "radius {radius}"
            );
            let speed = car.vel[0].hypot(car.vel[1]);
            assert!((speed - DRIVE_BOT_SPEED_MPS).abs() < 1e-3, "speed {speed}");
            // The car faces where it goes: forward is (-sin h, cos h) for yaw h.
            let yaw = 2.0 * car.rot_quat[2].atan2(car.rot_quat[3]);
            let fwd = [-yaw.sin(), yaw.cos()];
            let along = (fwd[0] * car.vel[0] + fwd[1] * car.vel[1]) / speed;
            assert!(along > 0.999, "facing {along}");
            assert!(car.ang_vel[2] > 0.0);
            // It turns left all the time, so its front wheels point left.
            let lock = (DRIVE_BOT_WHEELBASE_M / DRIVE_BOT_RADIUS_M).atan();
            assert!(
                (car.steer_angle - lock).abs() < 1e-5,
                "steer {}",
                car.steer_angle
            );
        }
        // Between ticks it moves as fast as its velocity says.
        for w in ticks.windows(2) {
            let dt = w[1].0.duration_since(w[0].0).as_secs_f32();
            let (a, b) = (w[0].2.pos, w[1].2.pos);
            let step = (b[0] - a[0]).hypot(b[1] - a[1]);
            assert!(
                (step / dt - DRIVE_BOT_SPEED_MPS).abs() < 0.2,
                "{} m/s",
                step / dt
            );
        }
        // Clearing the bot takes its car away too.
        assert_eq!(server.clear_bots(), 1);
        assert!(server.entity_authority.vehicle(first_car).is_none());
    }

    #[test]
    fn v9_bot_clear_removes_the_drive_bot_car_from_clients_at_once() {
        use americasm_proto::{ClientTransport, ConnectionStatus};

        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            enable_anticheat: false,
            ..ServerConfig::default()
        };
        cfg.sanitize();
        let mut server = Server::bind(cfg).expect("bind server");
        let addr = server.local_addr().to_string();
        let mut client = ClientTransport::new();
        client.connect(&addr, "CarWatcher", 0x11).expect("connect");
        let pump = |server: &mut Server, client: &mut ClientTransport| {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && client.status() != ConnectionStatus::Connected {
            pump(&mut server, &mut client);
        }
        assert_eq!(client.status(), ConnectionStatus::Connected);
        let pid = client.local_player_id().unwrap();
        client
            .send_local_state(&PlayerState {
                player_id: pid,
                pos: [-5361.0, 3481.0, 66.68],
                ped_model: 0x11,
                ..PlayerState::default()
            })
            .expect("send anchor state");
        for _ in 0..10 {
            pump(&mut server, &mut client);
        }
        assert_eq!(server.add_bots(BotMode::Drive, 1, 0), 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && client.vehicles().is_empty() {
            pump(&mut server, &mut client);
        }
        let car = *client
            .vehicles()
            .keys()
            .next()
            .expect("client sees the bot car");

        assert_eq!(server.clear_bots(), 1);
        let cleared_at = Instant::now();
        while cleared_at.elapsed() < Duration::from_secs(1) && client.vehicles().contains_key(&car)
        {
            pump(&mut server, &mut client);
        }
        assert!(
            !client.vehicles().contains_key(&car),
            "the cleared bot's car must leave the client now, not after the 10 s stale timeout"
        );
        server.shutdown();
    }

    #[test]
    fn crowd_bots_never_broadcast_pre_anchor_z_zero_snapshots() {
        use americasm_proto::{ClientTransport, ConnectionStatus};

        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            enable_anticheat: false,
            ..ServerConfig::default()
        };
        cfg.sanitize();
        let mut server = Server::bind(cfg).expect("bind server");
        let addr = server.local_addr().to_string();

        // Spawn 8 Crowd bots BEFORE any player connects or sends world coordinates.
        assert_eq!(server.add_bots(BotMode::Crowd, 8, 0), 8);
        assert!(
            server
                .bots
                .values()
                .all(|b| !b.roam.is_anchored() && !b.is_ready_for_snapshot()),
            "crowd bots must remain unanchored and silent before a valid non-zero player anchor"
        );

        let mut client = ClientTransport::new();
        client
            .connect(&addr, "AnchorTester", 0x11)
            .expect("connect");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && client.status() != ConnectionStatus::Connected {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.status(), ConnectionStatus::Connected);

        // 1. Pump ticks BEFORE LocalState arrives: ZERO crowd bot snapshots may be broadcast!
        for _ in 0..20 {
            server.step(Instant::now());
            let _ = client.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.remote_players().len(), 8);
        assert!(
            client
                .remote_players()
                .values()
                .all(|rp| rp.latest_state().is_none()),
            "crowd bots must NEVER broadcast pre-anchor snapshots before LocalState"
        );

        // 2. Send bogus pre-world-load z=0.0 coordinates: STILL ZERO crowd bot snapshots!
        let pid = client.local_player_id().unwrap();
        for bad_pos in [[0.0f32, 0.0, 0.0], [-50.9, 27.3, 0.0]] {
            client
                .send_local_state(&PlayerState {
                    player_id: pid,
                    pos: bad_pos,
                    ped_model: 0x11,
                    ..PlayerState::default()
                })
                .expect("send z=0 state");
            for _ in 0..10 {
                server.step(Instant::now());
                let _ = client.poll();
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(
            client
                .remote_players()
                .values()
                .all(|rp| rp.latest_state().is_none()),
            "z=0.0 coordinates must NEVER anchor or broadcast crowd bot snapshots"
        );

        // 3. Send real Downtown elevation (z = 66.68): all 8 bots anchor and broadcast cleanly!
        let anchor = [-5361.0f32, 3481.0, 66.68];
        client
            .send_local_state(&PlayerState {
                player_id: pid,
                pos: anchor,
                ped_model: 0x11,
                ..PlayerState::default()
            })
            .expect("send valid anchor state");
        let sync_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < sync_deadline {
            server.step(Instant::now());
            let _ = client.poll();
            if client
                .remote_players()
                .values()
                .all(|rp| rp.latest_state().is_some())
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        for rp in client.remote_players().values() {
            let st = rp.latest_state().expect("anchored crowd bot snapshot");
            assert!(
                (st.pos[2] - anchor[2]).abs() < 0.2,
                "anchored crowd bot must broadcast near z={:.2}, got {:?}",
                anchor[2],
                st.pos
            );
        }

        server.shutdown();
    }

    #[test]
    fn v3_7_prometheus_metrics_endpoint_and_onesync_infinity_config() {
        assert_eq!(
            "infinity".parse::<OneSyncPopulationMode>(),
            Ok(OneSyncPopulationMode::Infinity)
        );
        assert_eq!(OneSyncPopulationMode::Infinity.to_string(), "infinity");
        assert_eq!(
            "none".parse::<OneSyncPopulationMode>(),
            Ok(OneSyncPopulationMode::Off)
        );
        assert_eq!(
            "vehicles".parse::<OneSyncPopulationMode>(),
            Ok(OneSyncPopulationMode::Vehicles)
        );
        assert_eq!(
            "full".parse::<OneSyncPopulationMode>(),
            Ok(OneSyncPopulationMode::Full)
        );

        let token = "v3-metrics-test-bearer-token-0123456789abcdef";
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            web_panel_bind: None,
            admin_api_bind: "127.0.0.1:0".to_owned(),
            admin_api_token: Some(token.to_owned()),
            rcon_password: None,
            onesync_population_mode: OneSyncPopulationMode::Infinity,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server with admin api");
        let admin_addr = server.admin_http_addr().expect("admin api bound");

        // Record a sample tick so histogram count > 0.
        server.record_tick_sample_us(1_500);

        let handle = std::thread::spawn(move || {
            let unauth =
                crate::admin_http::admin_http_request(admin_addr, "GET", "/metrics", None, None)
                    .expect("unauth GET /metrics");
            let auth = crate::admin_http::admin_http_request(
                admin_addr,
                "GET",
                "/metrics",
                Some(token),
                None,
            )
            .expect("auth GET /metrics");
            (unauth, auth)
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_finished() && Instant::now() < deadline {
            server.step(Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }

        let ((unauth_status, _), (auth_status, body)) = handle.join().expect("join http client");
        assert_eq!(
            unauth_status, 401,
            "unauthenticated /metrics must be rejected"
        );
        assert_eq!(auth_status, 200, "authenticated /metrics must return 200");
        assert!(body.contains("americasm_tick_duration_seconds_bucket{le=\"0.005\"}"));
        assert!(body.contains("americasm_tick_duration_seconds_sum "));
        assert!(body.contains("americasm_tick_duration_seconds_count "));
        assert!(body.contains("americasm_players_online 0"));
        assert!(body.contains("americasm_entities_active{kind=\"vehicles\"} 0"));
        assert!(body.contains("americasm_packet_loss_ratio "));
        assert!(body.contains("# TYPE americasm_lua_resource_cpu_us gauge"));

        server.shutdown();
    }

    #[test]
    fn scope_event_payloads_always_fit_the_wire_limit() {
        // Audit wire-01: 512 ids in one event could never be encoded and blocked the lane.
        let entered: Vec<u32> = (0..256).map(|i| u32::MAX - i).collect();
        let left: Vec<u32> = (0..256).map(|i| 0x7FFF_FFFF - i).collect();
        let payloads = scope_event_payloads(u32::MAX, &entered, &left);
        assert_eq!(payloads.len(), 8);
        for p in &payloads {
            assert!(
                p.len() <= americasm_proto::MAX_EVENT_PAYLOAD_LEN,
                "{} bytes",
                p.len()
            );
        }
        // Small deltas keep the single-event shape.
        assert_eq!(
            scope_event_payloads(7, &[1, 0x8000_0002], &[3]),
            vec![br#"{"tick":7,"entered":[1,2],"left":[3]}"#.to_vec()]
        );
    }

    #[test]
    fn prune_ac_clips_removes_only_expired_auto_clips() {
        use super::prune_ac_clips;
        use std::time::{Duration, SystemTime};

        let dir = std::env::temp_dir().join(format!(
            "americasm_ac_clip_prune_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("ac-clip-slot1-Teleport-1.ampcap");
        let fresh = dir.join("ac-clip-slot1-Teleport-2.ampcap");
        let manual = dir.join("capture-1.ampcap");
        for p in [&old, &fresh, &manual] {
            std::fs::write(p, b"AMPCAP01").unwrap();
        }
        let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        for p in [&old, &manual] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(eight_days_ago)
                .unwrap();
        }

        assert_eq!(
            prune_ac_clips(&dir, Duration::from_secs(7 * 24 * 60 * 60)),
            1
        );
        assert!(!old.exists(), "expired auto clip must be deleted");
        assert!(fresh.exists(), "recent auto clip must be kept");
        assert!(manual.exists(), "manual captures are never pruned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wsync03_unowned_weapon_is_relayed_as_unarmed() {
        use super::relayed_weapon_hash;
        assert_eq!(relayed_weapon_hash(0x1b06_d571, |_| true), 0x1b06_d571);
        assert_eq!(relayed_weapon_hash(0x1b06_d571, |_| false), 0);
        assert_eq!(relayed_weapon_hash(0, |_| false), 0);
        // Binoculars in hand show for everyone, owned or not.
        assert_eq!(relayed_weapon_hash(0xA120_AF7B, |_| false), 0xA120_AF7B);
    }

    #[test]
    fn audit_vehicle_state_changed_throttles_stationary_parked_cars() {
        use super::{IDLE_HEARTBEAT_DIVISOR, VEHICLE_MODEL_REFRESH_DIVISOR, vehicle_state_changed};
        let v = americasm_proto::VehicleState {
            pos: [100.0, 200.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [0.0, 0.0, 0.0],
            flags: 0,
            ..americasm_proto::VehicleState::default()
        };
        let prev = (v.pos, v.rot_quat, v.vel, v.flags);
        assert!(
            !vehicle_state_changed(&prev, &v),
            "identical parked vehicle must not be marked dirty"
        );
        let mut moved = v.clone();
        moved.pos[0] += 0.05;
        assert!(
            vehicle_state_changed(&prev, &moved),
            "5 cm displacement must mark vehicle dirty"
        );
        let mut locked = v;
        locked.flags |= americasm_proto::vehicle_flags::LOCKED;
        assert!(
            vehicle_state_changed(&prev, &locked),
            "flag change must mark vehicle dirty"
        );
        assert_eq!(
            VEHICLE_MODEL_REFRESH_DIVISOR % IDLE_HEARTBEAT_DIVISOR,
            0,
            "model refresh divisor must stay phase-aligned with idle heartbeat"
        );
    }

    #[test]
    fn audit_join_burst_pacing_caps_initial_burst_below_replay_window() {
        use super::{JOIN_DRAIN_PER_TICK, JOIN_INITIAL_BURST_PACKETS};
        const {
            assert!(JOIN_INITIAL_BURST_PACKETS < 128);
            assert!(JOIN_DRAIN_PER_TICK >= 16 && JOIN_DRAIN_PER_TICK <= 64);
        }
        // Verify runtime pacing math: 200 join messages split into 48 immediate + 152 queued
        // (drained in 7 ticks = 280 ms at 25 Hz).
        let total = 200usize;
        let immediate = total.min(JOIN_INITIAL_BURST_PACKETS);
        let queued = total.saturating_sub(immediate);
        let ticks_to_drain = queued.div_ceil(JOIN_DRAIN_PER_TICK);
        assert_eq!(immediate, 48);
        assert_eq!(queued, 152);
        assert_eq!(ticks_to_drain, 7);
    }

    #[test]
    fn the_hop_bot_jumps_twice_then_stands_on_a_ledge() {
        assert_eq!(hop_bot_height(0.5), (0.0, 0.0));
        // Take-off: on the ground, rising at full speed.
        let (z, vz) = hop_bot_height(1.0);
        assert!(z.abs() < 1e-4 && (vz - HOP_BOT_TAKEOFF_MPS).abs() < 1e-4);
        // Top of the jump: about 0.8 m up, not moving up or down.
        let apex = 1.0 + HOP_BOT_TAKEOFF_MPS / HOP_BOT_GRAVITY_MPS2;
        let (z, vz) = hop_bot_height(apex);
        assert!((z - 0.815).abs() < 0.01 && vz.abs() < 1e-3);
        // Falling, then landed.
        assert!(hop_bot_height(1.7).1 < -2.0);
        assert_eq!(hop_bot_height(2.0), (0.0, 0.0));
        assert!(hop_bot_height(3.2).1 > 2.0);
        assert_eq!(hop_bot_height(6.0), (HOP_BOT_LEDGE_M, 0.0));
        assert_eq!(hop_bot_height(9.5), (0.0, 0.0));
        // The cycle repeats.
        assert_eq!(hop_bot_height(16.0), (HOP_BOT_LEDGE_M, 0.0));
        assert_eq!(hop_bot_height(f32::NAN), (0.0, 0.0));
    }

    /// One connected client whose datagrams go to a socket the test reads, under known keys.
    fn servernet_capture_client() -> (Server, PlayerId, UdpSocket, SessionCipher) {
        let mut server = review_server();
        let (pid, _client) = review_connect(&mut server);
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        // A read waits briefly instead of returning at once: on some systems (macOS) a
        // loopback datagram is not readable the instant `send_to` returns, so a non-blocking
        // drain right after the send would book it to the next tick.
        rx.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
        let c = server.clients.get_mut(&pid).unwrap();
        c.addr = rx.local_addr().unwrap();
        c.cipher = SessionCipher::from_keys(0x5e77, [7u8; 32], [9u8; 32]);
        c.latest_state.pos = [0.0, 0.0, 30.0];
        c.egress_budget_bytes = 0.0;
        let peer = SessionCipher::from_keys(0x5e77, [9u8; 32], [7u8; 32]);
        (server, pid, rx, peer)
    }

    /// Decodes every captured snapshot datagram: `(player ids, vehicle raw ids)` it carried.
    fn servernet_drain(rx: &UdpSocket, peer: &mut SessionCipher) -> (Vec<u16>, Vec<u32>) {
        let mut players = Vec::new();
        let mut vehicles = Vec::new();
        let mut buf = [0u8; MAX_WIRE_PACKET_SIZE + 64];
        let mut plain = Vec::new();
        while let Ok((len, _)) = rx.recv_from(&mut buf) {
            peer.decrypt_into(&buf[..len], &mut plain).unwrap();
            let pkt = americasm_proto::decode_packet(&plain).unwrap();
            match pkt.payload {
                PacketPayload::Unreliable(UnreliableMsg::StateSnapshot { states, .. }) => {
                    players.extend(states.iter().map(|s| s.player_id.raw()));
                }
                PacketPayload::Unreliable(UnreliableMsg::VehicleSnapshot {
                    vehicles: v, ..
                }) => {
                    vehicles.extend(v.iter().map(|s| s.net_id.raw()));
                }
                _ => {}
            }
        }
        (players, vehicles)
    }

    #[test]
    fn servernet_saturated_motion_budget_keeps_players_and_every_vehicle_moving() {
        // R10: 240 moving cars and 40 moving players all near one recipient at the default
        // 131,072 B/s cap. Before, cars stored first took the whole budget every tick: players
        // and the later cars were never sent.
        let (mut server, pid, rx, mut peer) = servernet_capture_client();
        let max_bps = crate::config::DEFAULT_MAX_EGRESS_BYTES_PER_SEC;
        let dt = 1.0 / 25.0;
        const CARS: u32 = 240;
        const PLAYERS: u16 = 40;
        let mut actors = CompactActorBuffers::default();
        let mut vehicles = CompactVehicleBuffers::default();
        let (mut tx_buf, mut wire, mut cands, mut sent) =
            (Vec::new(), Vec::new(), Vec::new(), 0u64);
        let mut last_car = vec![0u32; CARS as usize + 1];
        let mut last_player = vec![0u32; usize::from(PLAYERS) + 1];
        let mut car_gap = 0u32;
        let mut player_gap = 0u32;
        let warmup = 25u32;
        for tick in 1..=300u32 {
            actors.clear();
            vehicles.clear();
            let drift = tick as f32 * 0.4;
            for v in 1..=CARS {
                let veh = VehicleState {
                    net_id: NetEntityId(v),
                    model: 0x1234,
                    pos: [(v % 20) as f32 * 4.0 + drift, (v / 20) as f32 * 4.0, 30.0],
                    rot_quat: [0.0, 0.0, 0.0, 1.0],
                    vel: [10.0, 0.0, 0.0],
                    ..VehicleState::default()
                };
                vehicles.push_vehicle(&veh, true, 0);
            }
            for p in 1..=PLAYERS {
                let st = PlayerState {
                    player_id: PlayerId(500 + p),
                    pos: [f32::from(p) * 2.0 + drift, -10.0, 30.0],
                    vel: [1.5, 0.0, 0.0],
                    ped_model: 0x705E_61F2,
                    ..PlayerState::default()
                };
                actors.push_actor(&st, true, 0, tick);
            }
            let c = server.clients.get_mut(&pid).unwrap();
            refill_client_egress_budget(c, max_bps, dt);
            send_compact_vehicles_for_client(
                c,
                &vehicles,
                &actors,
                tick,
                max_bps,
                dt,
                &server.socket,
                &mut tx_buf,
                &mut wire,
                &mut sent,
            );
            send_compact_snapshots_for_client(
                c,
                &actors,
                tick,
                tick * 40,
                max_bps,
                &server.socket,
                &mut tx_buf,
                &mut wire,
                &mut cands,
                &mut sent,
            );
            let (players, cars) = servernet_drain(&rx, &mut peer);
            for raw in cars {
                last_car[raw as usize] = tick;
            }
            for raw in players {
                last_player[usize::from(raw - 500)] = tick;
            }
            if tick > warmup {
                for v in 1..=CARS as usize {
                    car_gap = car_gap.max(tick - last_car[v]);
                }
                for p in 1..=usize::from(PLAYERS) {
                    player_gap = player_gap.max(tick - last_player[p]);
                }
            }
        }
        let bytes_per_s = server.clients.get(&pid).unwrap().egress_bytes_sent as f64 / (300.0 * dt);
        assert!(
            bytes_per_s <= f64::from(max_bps) * 1.05,
            "cap exceeded: {bytes_per_s:.0} B/s"
        );
        // Players fit in the reserved share: at most one tick between updates past warm-up.
        assert!(player_gap <= 1, "player update gap {player_gap} ticks");
        // The budget cannot carry every car every tick, but rotation reaches each one within a
        // bounded number of ticks (about CARS / cars-per-tick).
        assert!(car_gap <= 8, "vehicle update gap {car_gap} ticks");
    }

    #[test]
    fn servernet_failed_snapshot_send_commits_no_replication_state() {
        // R13: the socket refuses the datagram (IPv6 target on an IPv4 socket). Before, the
        // peer and the car were marked seen anyway, so their models waited for the periodic
        // refresh.
        let (mut server, pid, _rx, _peer) = servernet_capture_client();
        let mut actors = CompactActorBuffers::default();
        let mut vehicles = CompactVehicleBuffers::default();
        actors.push_actor(
            &PlayerState {
                player_id: PlayerId(600),
                pos: [1.0, 1.0, 30.0],
                ped_model: 0x705E_61F2,
                ..PlayerState::default()
            },
            true,
            0,
            1,
        );
        vehicles.push_vehicle(
            &VehicleState {
                net_id: NetEntityId(42),
                model: 0x1234,
                pos: [2.0, 2.0, 30.0],
                rot_quat: [0.0, 0.0, 0.0, 1.0],
                ..VehicleState::default()
            },
            true,
            0,
        );
        let (mut tx_buf, mut wire, mut cands, mut sent) =
            (Vec::new(), Vec::new(), Vec::new(), 0u64);
        let c = server.clients.get_mut(&pid).unwrap();
        c.addr = "[::1]:9".parse().unwrap();
        refill_client_egress_budget(c, 0, 0.04);
        send_compact_vehicles_for_client(
            c,
            &vehicles,
            &actors,
            1,
            0,
            0.04,
            &server.socket,
            &mut tx_buf,
            &mut wire,
            &mut sent,
        );
        send_compact_snapshots_for_client(
            c,
            &actors,
            1,
            40,
            0,
            &server.socket,
            &mut tx_buf,
            &mut wire,
            &mut cands,
            &mut sent,
        );
        assert_eq!(sent, 0, "the test socket must refuse the datagram");
        assert!(!c.seen_vehicles.contains(42));
        assert!(!c.seen_peers.contains(600));
        assert!(
            c.peer_priority
                .get(&600)
                .is_some_and(|p| p.0 >= 1000.0 && p.1 == 0)
        );
        assert_eq!(c.egress_bytes_sent, 0);
    }

    #[test]
    fn servernet_reliable_bytes_are_charged_to_the_motion_budget() {
        // R14: a reliable message sent to the client now comes out of the same per-tick budget
        // the next motion snapshot spends. Before, the budget was untouched.
        let (mut server, pid, _rx, _peer) = servernet_capture_client();
        server.clients.get_mut(&pid).unwrap().egress_budget_bytes = 5_000.0;
        assert!(server.queue_client_reliable(
            pid,
            ReliableLane::Events,
            ReliableMsg::Chat {
                sender_id: PlayerId::SERVER,
                sender_name: String::new(),
                message: "x".repeat(200),
            },
            Instant::now(),
        ));
        let left = server.clients.get(&pid).unwrap().egress_budget_bytes;
        assert!(left <= 5_000.0 - 200.0, "budget left {left}");
        assert!(left >= 0.0);
    }

    /// Vehicle ids in every `VehicleRemoved` event among the captured datagrams.
    fn servernet_drain_removed(rx: &UdpSocket, peer: &mut SessionCipher) -> Vec<u32> {
        let mut out = Vec::new();
        let mut buf = [0u8; MAX_WIRE_PACKET_SIZE + 64];
        let mut plain = Vec::new();
        while let Ok((len, _)) = rx.recv_from(&mut buf) {
            peer.decrypt_into(&buf[..len], &mut plain).unwrap();
            if let Ok(pkt) = americasm_proto::decode_packet(&plain)
                && let PacketPayload::Reliable(ReliableMsg::NetEvent { name, payload, .. }) =
                    pkt.payload
                && name == EVENT_VEHICLE_REMOVED
                && let Some((_, ids)) = americasm_proto::decode_vehicle_removed(&payload)
            {
                out.extend(ids.iter().map(|id| id.raw()));
            }
        }
        out
    }

    #[test]
    fn servernet_bucket_moves_tell_old_observers_to_drop_vehicles() {
        // R11: before, a bucket move only cleared seen bits, so the observer kept the car from
        // the other instance until its 10 s stale timeout.
        let (mut server, pid, rx, mut peer) = servernet_capture_client();
        let mut next_id = 900u32;
        let a = server
            .entity_authority
            .spawn_server_vehicle(
                NetEntityId(901),
                0x1234,
                [1.0, 1.0, 30.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .unwrap();
        let b = server
            .entity_authority
            .spawn_server_vehicle(
                NetEntityId(902),
                0x1234,
                [3.0, 1.0, 30.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .unwrap();
        {
            let c = server.clients.get_mut(&pid).unwrap();
            c.seen_vehicles.insert(a.raw());
            c.seen_vehicles.insert(b.raw());
        }
        servernet_drain_removed(&rx, &mut peer);

        // The car moves to another instance: its observer in bucket 0 drops it.
        assert!(server.set_entity_routing_bucket(b, 5));
        thread::sleep(Duration::from_millis(20));
        assert_eq!(servernet_drain_removed(&rx, &mut peer), vec![b.raw()]);

        // The observer moves to another instance: it drops the car it saw in bucket 0.
        assert!(server.set_player_routing_bucket(pid, 3));
        thread::sleep(Duration::from_millis(20));
        assert_eq!(servernet_drain_removed(&rx, &mut peer), vec![a.raw()]);
        let c = server.clients.get(&pid).unwrap();
        assert!(!c.seen_vehicles.contains(a.raw()) && !c.seen_vehicles.contains(b.raw()));
    }

    fn servernet_pump(server: &mut Server, clients: &mut [&mut americasm_proto::ClientTransport]) {
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            server.step(Instant::now());
            for c in clients.iter_mut() {
                c.poll();
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn scheduled_restart_cannot_silently_remove_whitelist_enforcement() {
        let config = std::env::temp_dir().join(format!("g7-policy-{}.toml", std::process::id()));
        std::fs::write(&config, "[server]\nname=\"G7\"\n[visibility]\nvisibility=\"private\"\nwhitelist_only=false\n").unwrap();
        let mut server = review_server();
        server.config.config_path = Some(config.clone());
        server.supervise(&config, 0, 0).unwrap();
        let body = r#"{"enabled":true,"in_secs":60,"countdown_secs":[30]}"#;
        let arm = |server: &mut Server| server.maintenance_request(false, Some(body.into())).0;
        assert_eq!(arm(&mut server), 200);
        server.set_whitelist_only(true);
        assert!(!server.restart_due(Instant::now() + Duration::from_secs(61)));
        assert_eq!(arm(&mut server), 409);
        std::fs::write(&config, "[server]\nname=\"G7\"\n[visibility]\nvisibility=\"private\"\nwhitelist_only=true\n").unwrap();
        assert_eq!(arm(&mut server), 200);
        assert!(server.restart_due(Instant::now() + Duration::from_secs(61)));
        std::fs::remove_file(config).unwrap();
    }

    #[test]
    fn maintenance_chat_reaches_both_buckets_but_staff_warning_is_private() {
        use americasm_proto::ClientEvent;
        let mut server = review_server();
        let (first, mut a) = review_connect(&mut server);
        let (second, mut b) = review_connect(&mut server);
        assert!(server.set_player_routing_bucket(second, 9));
        let body = r#"{"enabled":true,"in_secs":60,"countdown_secs":[30],"reason":"Maintenance"}"#;
        assert_eq!(server.maintenance_request(false, Some(body.into())).0, 503);
        let path = std::env::temp_dir().join(format!("g7-countdown-{}.toml", std::process::id()));
        server.supervise(&path, 0, 0).unwrap();
        assert_eq!(server.maintenance_request(false, Some(body.into())).0, 200);
        assert_eq!(server.warn_player(first, "owner", "Private").0, 200);
        let now = Instant::now();
        assert!(!server.restart_due(now + Duration::from_secs(30)));
        assert!(!server.restart_due(now + Duration::from_secs(30)));
        let mut chat = [Vec::new(), Vec::new()];
        while now.elapsed() < Duration::from_millis(450) {
            server.step(Instant::now());
            for (index, client) in [&mut a, &mut b].into_iter().enumerate() {
                for event in client.poll().events {
                    if let ClientEvent::Chat { message, .. } = event {
                        chat[index].push(message);
                    }
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        let notice = "Restart in 30s. Maintenance";
        assert_eq!(chat[0], ["Private", notice]);
        assert_eq!(chat[1], [notice]);
        assert!(server.restart_due(now + Duration::from_secs(61)));
        assert!(!server.restart_due(now + Duration::from_secs(62)));
    }

    #[test]
    fn servernet_account_bags_reach_only_their_owner() {
        // R12: before, every client got every player's balance (join snapshot and live).
        let mut server = review_server();
        let (alice, mut ca) = review_connect(&mut server);
        let (_bob, mut cb) = review_connect(&mut server);
        let id = server.clients.get(&alice).unwrap().identity_id.clone();
        server.sync_player_economy_bag(alice, id.as_str(), Instant::now());
        for (key, value) in [
            ("player:economy:cash", BagValue::Int(5)),
            ("job:title", BagValue::Str("medic".to_owned())),
        ] {
            let delta =
                server
                    .state_bags
                    .apply_authoritative(BagTarget::Player(alice), key, value, true);
            server
                .pending_state_bag_deltas
                .insert((delta.target, delta.key.clone()), delta);
        }
        servernet_pump(&mut server, &mut [&mut ca, &mut cb]);
        let (_carol, mut cc) = review_connect(&mut server);
        servernet_pump(&mut server, &mut [&mut ca, &mut cb, &mut cc]);

        let target = BagTarget::Player(alice);
        assert!(ca.get_state_bag(target, ECONOMY_BAG_KEY).is_some());
        assert!(ca.get_state_bag(target, "player:economy:cash").is_some());
        for other in [&cb, &cc] {
            assert!(other.get_state_bag(target, ECONOMY_BAG_KEY).is_none());
            assert!(other.get_state_bag(target, "player:economy:cash").is_none());
            // Public player bags still reach everyone, live and on join.
            assert!(other.get_state_bag(target, "job:title").is_some());
        }
    }

    #[test]
    fn servernet_player_doors_stay_in_their_routing_bucket() {
        // R59: before, a door used in one instance changed for every client and every joiner.
        let mut server = review_server();
        let (alice, mut ca) = review_connect(&mut server);
        let (bob, mut cb) = review_connect(&mut server);
        assert!(server.set_player_routing_bucket(alice, 7));
        let hash = 0x0D00_0001;
        server
            .world_state
            .register_door_position(hash, [10.0, 10.0, 30.0]);
        {
            let c = server.clients.get_mut(&alice).unwrap();
            c.has_state = true;
            c.latest_state.pos = [11.0, 10.0, 30.0];
        }
        server.handle_client_reliable(
            alice,
            ReliableMsg::DoorState(DoorState {
                door_hash: hash,
                locked: false,
                open_ratio: 1.0,
            }),
            Instant::now(),
        );
        servernet_pump(&mut server, &mut [&mut ca, &mut cb]);
        let (_carol, mut cc) = review_connect(&mut server);
        servernet_pump(&mut server, &mut [&mut ca, &mut cb, &mut cc]);
        assert!(ca.doors().get(&hash).is_some_and(|d| d.open_ratio == 1.0));
        assert!(cb.doors().get(&hash).is_none());
        assert!(cc.doors().get(&hash).is_none());
        // Bob enters bucket 7 and is shown its open door.
        assert!(server.set_player_routing_bucket(bob, 7));
        servernet_pump(&mut server, &mut [&mut ca, &mut cb, &mut cc]);
        assert!(cb.doors().get(&hash).is_some_and(|d| d.open_ratio == 1.0));
    }

    #[test]
    fn servernet_filtered_recording_keeps_other_players_clips_and_reports_only_written_ones() {
        // R65: before, `pcap start <p1>` made the shared ring reject every other player for the
        // rest of the run (their anticheat clips came out empty), and a clip path was reported
        // even when the background write failed or nothing was recorded.
        let dir = std::env::temp_dir().join(format!("servernet-r65-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut server = review_server();
        server.config.pcap_dir = dir.clone();
        let (p1, p2) = (PlayerId(31), PlayerId(32));
        server.start_pcap(Some(p1), Instant::now());
        for t in 1..=4u64 {
            for pid in [p1, p2] {
                server.pcap_recorder.push_frame(
                    1_000_000 + t * 40_000,
                    t as u32,
                    pid,
                    0,
                    0,
                    vec![1, 2, 3],
                );
            }
        }
        let path = server.stop_pcap().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // Header count field: only p1's four frames are in the requested recording.
        assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 4);
        assert!(server.pcap_recorder.filter_player.is_none());

        let finding = |pid| AntiCheatFinding {
            player_id: pid,
            rule: AntiCheatRule::Teleport,
            action: AntiCheatAction::Warn,
            detail: "test".to_owned(),
            snapback_pos: None,
        };
        server.emit_anticheat_finding(&finding(p2));
        let deadline = Instant::now() + Duration::from_secs(5);
        while server
            .anticheat_findings
            .back()
            .unwrap()
            .clip_path
            .is_none()
            && Instant::now() < deadline
        {
            server.poll_written_clips();
            thread::sleep(Duration::from_millis(5));
        }
        let clip = server
            .anticheat_findings
            .back()
            .unwrap()
            .clip_path
            .clone()
            .unwrap();
        let clip_bytes = std::fs::read(&clip).unwrap();
        assert_eq!(
            u32::from_le_bytes(clip_bytes[20..24].try_into().unwrap()),
            4
        );

        // No frames for this player: no clip, and nothing claimed.
        server.emit_anticheat_finding(&finding(PlayerId(33)));
        // A write that fails is never reported.
        server.config.pcap_dir = dir.join("not-a-dir.txt");
        std::fs::write(&server.config.pcap_dir, b"x").unwrap();
        server.anticheat_last_emit.clear();
        server.emit_anticheat_finding(&finding(p1));
        thread::sleep(Duration::from_millis(200));
        server.poll_written_clips();
        let recent: Vec<_> = server.anticheat_findings.iter().rev().take(2).collect();
        assert!(recent.iter().all(|r| r.clip_path.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-request HTTP answerer standing in for the masterlist.
    fn servernet_fake_masterlist(status_line: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut s) = stream else { continue };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ =
                    s.write_all(format!("{status_line}\r\nContent-Length: 0\r\n\r\n").as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn servernet_masterlist_delivery_checks_status_and_scheme() {
        // R66: before, any answer (even a 503) and an https:// URL sent as a host name both
        // counted as delivered, with nothing to tell the operator the listing was stale.
        let server = review_server();
        let hb = server.build_signed_heartbeat();
        assert_eq!(
            post_signed_heartbeat_http(&servernet_fake_masterlist("HTTP/1.1 204 No Content"), &hb)
                .unwrap(),
            204
        );
        let rejected =
            post_signed_heartbeat_http(&servernet_fake_masterlist("HTTP/1.1 503 Busy"), &hb)
                .unwrap_err();
        assert!(rejected.to_string().contains("503"), "{rejected}");
        let https = post_signed_heartbeat_http("https://masterlist.example", &hb).unwrap_err();
        assert_eq!(https.kind(), io::ErrorKind::Unsupported);

        // The server records the outcome it is told about.
        let mut live = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            web_panel_bind: None,
            masterlist_url: Some(servernet_fake_masterlist("HTTP/1.1 200 OK")),
            ..ServerConfig::default()
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while live.masterlist_last_accepted().is_none() && Instant::now() < deadline {
            live.step(Instant::now());
            thread::sleep(Duration::from_millis(5));
        }
        assert!(live.masterlist_last_accepted().is_some());
        assert!(live.masterlist_last_error().is_none());
        let bad = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            web_panel_bind: None,
            masterlist_url: Some("https://masterlist.example".to_owned()),
            ..ServerConfig::default()
        })
        .unwrap();
        assert!(bad.masterlist_last_error().unwrap().contains("https"));
    }

    #[test]
    fn servernet_radio_channel_bag_routes_radio_voice_across_buckets() {
        // R57 (server side): `voice:radio_freq` written by a script never reached the voice
        // router, so every radio frame was dropped.
        use americasm_scripting::ScriptHostApi;
        let mut server = review_server();
        let (alice, mut ca) = review_connect(&mut server);
        let (bob, mut cb) = review_connect(&mut server);
        let (carol, mut cc) = review_connect(&mut server);
        assert!(server.set_player_routing_bucket(bob, 5));
        for (pid, pos) in [
            (alice, [0.0, 0.0, 30.0]),
            (bob, [900.0, 0.0, 30.0]),
            (carol, [2.0, 0.0, 30.0]),
        ] {
            let c = server.clients.get_mut(&pid).unwrap();
            c.has_state = true;
            c.latest_state.pos = pos;
        }
        for (pid, value) in [(alice, BagValue::Int(100)), (bob, BagValue::Float(100.0))] {
            server
                .resource_mgr
                .host()
                .set_state_bag(
                    "radio",
                    BagTarget::Player(pid),
                    VOICE_RADIO_FREQ_BAG_KEY,
                    value,
                    true,
                )
                .unwrap();
        }
        server.flush_script_outputs(Instant::now());
        assert_eq!(server.voice_router.radio_freq(alice), 100);
        assert_eq!(server.voice_router.radio_freq(bob), 100);
        assert_eq!(server.voice_router.radio_freq(carol), 0);

        let frame = |seq| VoiceFrame {
            speaker_id: alice,
            seq,
            codec_id: 1,
            sample_rate: 48_000,
            channels: 1,
            range: americasm_proto::VoiceRange::Normal,
            radio_freq: 100,
            data: vec![0x55; 60],
        };
        servernet_pump(&mut server, &mut [&mut ca, &mut cb, &mut cc]);
        let _ = (cb.drain_voice_frames(), cc.drain_voice_frames());
        server.handle_voice_frame(alice, frame(1), Instant::now());
        servernet_pump(&mut server, &mut [&mut ca, &mut cb, &mut cc]);
        assert_eq!(
            cb.drain_voice_frames().len(),
            1,
            "tuned player in another bucket"
        );
        assert!(cc.drain_voice_frames().is_empty(), "nearby untuned player");

        // Switching off (negative or null) stops routing.
        server
            .resource_mgr
            .host()
            .set_state_bag(
                "radio",
                BagTarget::Player(alice),
                VOICE_RADIO_FREQ_BAG_KEY,
                BagValue::Int(-1),
                true,
            )
            .unwrap();
        server.flush_script_outputs(Instant::now());
        assert_eq!(server.voice_router.radio_freq(alice), 0);
        server.handle_voice_frame(alice, frame(2), Instant::now());
        servernet_pump(&mut server, &mut [&mut ca, &mut cb, &mut cc]);
        assert!(cb.drain_voice_frames().is_empty());
        server
            .resource_mgr
            .host()
            .set_state_bag(
                "radio",
                BagTarget::Player(bob),
                VOICE_RADIO_FREQ_BAG_KEY,
                BagValue::Null,
                true,
            )
            .unwrap();
        server.flush_script_outputs(Instant::now());
        assert_eq!(server.voice_router.radio_freq(bob), 0);
    }

    #[test]
    fn servernet_late_broadcast_counts_as_a_deadline_miss() {
        // R17: before, a stall outside the broadcast section left no trace in tick telemetry.
        let mut server = review_server();
        let tick = server.tick_interval();
        let due = server.next_broadcast_at();
        server.step(due);
        assert_eq!(server.tick_deadline_misses(), 0);
        // The next broadcast runs a whole tick late (a stalled loop).
        let late_due = server.next_broadcast_at() + tick;
        server.step(late_due);
        assert_eq!(server.tick_deadline_misses(), 1);
        let json = server.resmon_json();
        assert!(json.contains("\"tick_deadline_misses\":1"), "{json}");
        assert!(
            server
                .prometheus_metrics_text()
                .contains("americasm_tick_deadline_misses_total 1")
        );
        // Back on schedule: no further misses.
        let on_time = server.next_broadcast_at();
        server.step(on_time);
        assert_eq!(server.tick_deadline_misses(), 1);
    }

    #[test]
    fn servernet_join_advertises_the_bound_asset_http_port() {
        // R44: before, nothing told the client where assets are served; it assumed UDP + 2.
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: Some("127.0.0.1:0".to_owned()),
            web_panel_bind: None,
            ..ServerConfig::default()
        })
        .unwrap();
        let port = server.asset_http_addr().unwrap().port();
        let (_pid, mut client) = review_connect(&mut server);
        servernet_pump(&mut server, &mut [&mut client]);
        assert_eq!(
            client.get_state_bag(BagTarget::Global, ASSET_HTTP_PORT_BAG_KEY),
            Some(&BagValue::Int(i64::from(port)))
        );
        // No asset server: advertised as 0.
        let mut off = review_server();
        let (_pid, mut client) = review_connect(&mut off);
        servernet_pump(&mut off, &mut [&mut client]);
        assert_eq!(
            client.get_state_bag(BagTarget::Global, ASSET_HTTP_PORT_BAG_KEY),
            Some(&BagValue::Int(0))
        );
    }
}

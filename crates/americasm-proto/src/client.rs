//! Non-blocking host UDP client session (`ClientTransport` / `ClientSession`)
//! running transparently over LMP2 authenticated encryption (`ChaCha20-Poly1305` + Ed25519 + X25519).
//!
//! Runs strictly on host sockets (`std::net::UdpSocket`), completely isolated from
//! `larp-hle`'s title networking loopback shim.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::net::{Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::codec::{CodecError, decode_packet, encode_packet_into};
use crate::crypto::{
    CryptoError, DEFAULT_GAME_BUILD_HASH, KnownServersStore, Lmp2Frame, MAX_WIRE_PACKET_SIZE,
    SessionCipher, TofuOutcome, client_finish_handshake, encode_client_auth, encode_client_hello,
    generate_random_8, generate_x25519_keypair, handshake_transcript_hash_with_context,
    parse_lmp2_frame,
};
use crate::identity::{IdentityError, PlayerIdentity, PlayerIdentityId};
use crate::impair::{ImpairedUdpSocket, ImpairmentStats, NetImpairmentConfig};
use crate::interp::{InterpolatedState, RemotePlayer};
use crate::reliability::{DEFAULT_RESEND_INTERVAL, ReliableChannel};
use crate::state_bag::{BagTarget, BagValue, StateBagDelta, StateBagStore};
use crate::sync::{
    AnimSync, CharacterAppearance, CharacterCreateRequest, CharacterResult, DamageAck, DoorState,
    OwnershipTransfer, PlayerDied, ServerRespawn, ShopAppearanceRequest, VehicleState, VoiceFrame,
    WeaponFireEvent, WorldEnvState,
};
use crate::types::{
    DEFAULT_PORT, EventTarget, ForceTeleport, MAX_PACKET_SIZE, NetEntityId, PROTOCOL_VERSION,
    Packet, PacketPayload, PeerInfo, PlayerId, PlayerState, ReliableLane, ReliableMsg, ServerInfo,
    ServerProfile, UnreliableMsg,
};

/// Normalizes a user-supplied server endpoint string into a `host:port` form ready for
/// `ToSocketAddrs` and consistent TOFU `known_servers.json` pinning.
///
/// - Trims surrounding whitespace.
/// - Strips optional `americasm://`, `cta://`, or `udp://` scheme (case-insensitively) and trailing `/`.
/// - Appends `:{DEFAULT_PORT}` (`:30120`) when no explicit port is supplied, handling bare hostnames,
///   IPv4 addresses, bracketed IPv6 (`[::1]`), and unbracketed IPv6 (`::1`).
pub fn normalize_server_endpoint(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_scheme = strip_scheme_ascii_ci(trimmed, "americasm://")
        .or_else(|| strip_scheme_ascii_ci(trimmed, "cta://"))
        .or_else(|| strip_scheme_ascii_ci(trimmed, "udp://"))
        .unwrap_or(trimmed);
    let cleaned = without_scheme.trim().trim_end_matches('/').trim();
    if cleaned.is_empty() {
        return String::new();
    }

    if cleaned.starts_with('[') {
        if let Some(close_idx) = cleaned.find(']') {
            let after = &cleaned[close_idx + 1..];
            if after.is_empty() {
                return format!("{cleaned}:{DEFAULT_PORT}");
            }
            if after == ":" {
                return format!("{}:{DEFAULT_PORT}", &cleaned[..=close_idx]);
            }
            return cleaned.to_owned();
        }
        return cleaned.to_owned();
    }

    let colon_count = cleaned.bytes().filter(|&b| b == b':').count();
    match colon_count {
        0 => format!("{cleaned}:{DEFAULT_PORT}"),
        1 => {
            if let Some((host, port)) = cleaned.split_once(':')
                && port.is_empty()
            {
                return format!("{host}:{DEFAULT_PORT}");
            }
            cleaned.to_owned()
        }
        _ => {
            if cleaned.parse::<Ipv6Addr>().is_ok() {
                format!("[{cleaned}]:{DEFAULT_PORT}")
            } else {
                cleaned.to_owned()
            }
        }
    }
}

fn strip_scheme_ascii_ci<'a>(s: &'a str, scheme: &str) -> Option<&'a str> {
    let prefix = s.get(..scheme.len())?;
    if prefix.eq_ignore_ascii_case(scheme) {
        s.get(scheme.len()..)
    } else {
        None
    }
}

/// Default handshake timeout before giving up on `Connecting`.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default server inactivity timeout before declaring connection lost.
/// Generous 15 s window prevents false disconnects during game pauses, loading
/// screens, or 100+ bot spawn bursts.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Handshake packet resend interval while awaiting `ServerChallenge` / `ServerHello`.
const HANDSHAKE_RESEND_INTERVAL: Duration = Duration::from_millis(250);

/// Periodic unblocked keepalive & RTT probe interval.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// Rolling window duration for `rx_packets_per_sec` telemetry.
const RX_RATE_WINDOW: Duration = Duration::from_millis(500);

/// Maximum UDP datagrams drained per `poll()` call (bounds worst-case frame time
/// while easily absorbing 128+ bot snapshot bursts after frame hitches).
const MAX_RECV_PER_POLL: usize = 4096;

/// Bounded per-client queue caps preventing unbounded memory growth if a caller
/// does not drain optional event/voice queues every frame.
const MAX_PENDING_BAG_DELTAS: usize = 512;
const MAX_PENDING_WORLD_EVENTS: usize = 512;
const MAX_PENDING_VOICE_FRAMES: usize = 256;
const MAX_CLIENT_DOORS: usize = 2048;

/// Maximum simultaneous remote players tracked by a [`ClientTransport`] (memory DoS guard).
pub const MAX_REMOTE_PLAYERS: usize = 512;

/// Sanity clamp on computed local-vs-server clock offset (~31 years in ms, preventing `i64` overflow).
const MAX_CLOCK_OFFSET_MS: i64 = 1_000_000_000_000;

/// Metadata tracking consistency across multi-chunk `ResourceManifest` packets for one resource.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ManifestAssemblyMeta {
    revision: u32,
    total_chunks: u16,
    blake3_root: [u8; 32],
}
const MAX_CLIENT_VEHICLES: usize = 512;
const CLIENT_VEHICLE_STALE_TTL: Duration = Duration::from_secs(10);
const MAX_RECENTLY_LEFT: usize = 1024;

#[inline]
fn push_bounded_vec<T>(buf: &mut Vec<T>, item: T, limit: usize) {
    if buf.len() >= limit {
        let drop_n = (buf.len() - limit) + 1;
        buf.drain(..drop_n);
    }
    buf.push(item);
}

/// Transport errors returned by [`ClientTransport`] operations.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("not connected to a server")]
    NotConnected,
    #[error("failed to resolve server address '{addr}': {source}")]
    Resolve { addr: String, source: io::Error },
    #[error("server address '{0}' resolved to no socket addresses")]
    NoAddresses(String),
    #[error("UDP socket error: {0}")]
    Io(#[from] io::Error),
    #[error("packet codec error: {0}")]
    Codec(#[from] CodecError),
    #[error("LMP2 crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("Ed25519 identity error: {0}")]
    Identity(#[from] IdentityError),
}

/// Connection lifecycle state.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
}

impl ConnectionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Connecting => "Connecting...",
            Self::Connected => "Connected",
        }
    }
}

impl fmt::Display for ConnectionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Discrete events produced by [`ClientTransport::poll`].
#[derive(Clone, Debug, PartialEq)]
pub enum ClientEvent {
    Connected {
        local_player_id: PlayerId,
        server_info: ServerInfo,
    },
    Disconnected {
        reason: String,
    },
    PlayerJoined(PeerInfo),
    PlayerLeft {
        player_id: PlayerId,
        reason: String,
    },
    ModelChanged {
        player_id: PlayerId,
        ped_model: u64,
    },
    Chat {
        sender_id: PlayerId,
        sender_name: String,
        message: String,
    },
    NetEvent {
        sender_id: PlayerId,
        name: String,
        payload: Vec<u8>,
    },
    SnapshotReceived {
        server_tick: u32,
        count: usize,
    },
}

/// World-sync, combat, environment, and RP character events drained via
/// [`ClientTransport::drain_world_events`] (kept separate from [`ClientEvent`] for source compatibility).
#[derive(Clone, Debug, PartialEq)]
pub enum WorldSyncEvent {
    OwnershipTransfer(OwnershipTransfer),
    DamageAck(DamageAck),
    PlayerDied(PlayerDied),
    ServerRespawn(ServerRespawn),
    AnimSync(AnimSync),
    DoorState(DoorState),
    WorldEnvState(WorldEnvState),
    CharacterResult(CharacterResult),
    VehicleSnapshot { server_tick: u32, count: usize },
}

/// Compact UI/HUD status snapshot returned by [`ClientTransport::summary`] and [`ClientTransport::poll`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClientSummary {
    pub status: ConnectionStatus,
    pub local_player_id: Option<PlayerId>,
    /// Total players in the session (including local player when connected).
    pub player_count: usize,
    /// Number of remote players (real peers + server bots) currently tracked.
    pub remote_player_count: usize,
    /// Server-advertised player limit (0 when disconnected).
    pub max_players: u16,
    /// Server-advertised capacity profile (`standard` = 32 default, `high` = 64 default).
    pub server_profile: ServerProfile,
    /// Smoothed round-trip time in milliseconds.
    pub rtt_ms: u32,
    /// Observed incoming UDP packet rate (packets/second).
    pub rx_packets_per_sec: u32,
    /// Server display name from `Welcome`.
    pub server_name: String,
    /// Last disconnect or connection error message, if any.
    pub last_error: Option<String>,
}

/// Return value of [`ClientTransport::poll`].
#[derive(Clone, Debug, Default)]
pub struct PollOutput {
    pub events: Vec<ClientEvent>,
    pub summary: ClientSummary,
}

/// Alias requested in the M1 specification.
pub type ClientSession = ClientTransport;

enum HandshakeState {
    Idle,
    SentHello {
        client_random: [u8; 8],
        eph_secret: [u8; 32],
        eph_pub: [u8; 32],
        hello_packet: [u8; 118],
        last_sent: Instant,
    },
    SentAuth {
        client_random: [u8; 8],
        eph_secret: [u8; 32],
        server_static_x25519: [u8; 32],
        server_ed_pub: [u8; 32],
        transcript_hash: [u8; 32],
        auth_packet: [u8; 182],
        last_sent: Instant,
    },
    Established(Box<SessionCipher>),
}

enum ClientSocket {
    Raw(UdpSocket),
    Impaired(Box<ImpairedUdpSocket>),
}

impl ClientSocket {
    fn send_to(&mut self, buf: &[u8], addr: SocketAddr, now: Instant) -> io::Result<usize> {
        match self {
            Self::Raw(s) => s.send_to(buf, addr),
            Self::Impaired(s) => s.send_to(buf, addr, now),
        }
    }

    fn recv_from(&mut self, buf: &mut [u8], now: Instant) -> io::Result<(usize, SocketAddr)> {
        match self {
            Self::Raw(s) => s.recv_from(buf),
            Self::Impaired(s) => s.recv_from(buf, now),
        }
    }

    fn pump(&mut self, now: Instant) {
        if let Self::Impaired(s) = self {
            s.pump(now);
        }
    }

    fn rebind(&mut self, fresh: UdpSocket) {
        match self {
            Self::Raw(s) => *s = fresh,
            Self::Impaired(s) => s.rebind_socket(fresh),
        }
    }

    fn impairment_stats(&self) -> Option<ImpairmentStats> {
        match self {
            Self::Raw(_) => None,
            Self::Impaired(s) => Some(s.stats()),
        }
    }
}

/// Non-blocking UDP client transport managing LMP2 handshake, AEAD encryption,
/// reliability, RTT, and N-player peers.
pub struct ClientTransport {
    socket: Option<ClientSocket>,
    impairment: Option<NetImpairmentConfig>,
    server_addr: Option<SocketAddr>,
    status: ConnectionStatus,
    local_player_id: Option<PlayerId>,
    nickname: String,
    ped_model: u64,
    server_info: ServerInfo,
    last_error: Option<String>,

    identity: Option<PlayerIdentity>,
    pinned_server_ed_pub: Option<[u8; 32]>,
    known_servers_path: Option<PathBuf>,
    authenticated_server_ed_pub: Option<[u8; 32]>,
    server_endpoint_label: String,
    game_build_hash: [u8; 32],
    handshake: HandshakeState,
    reliable: ReliableChannel,
    remote_players: BTreeMap<PlayerId, RemotePlayer>,
    recently_left: BTreeMap<PlayerId, u32>,
    state_bags: StateBagStore,
    pending_bag_deltas: Vec<StateBagDelta>,
    vehicles: BTreeMap<NetEntityId, VehicleState>,
    vehicle_last_seen: BTreeMap<NetEntityId, Instant>,
    doors: BTreeMap<u32, DoorState>,
    world_env: WorldEnvState,
    character: Option<CharacterAppearance>,
    character_locked: bool,
    pending_world_events: Vec<WorldSyncEvent>,
    pending_voice_frames: Vec<VoiceFrame>,
    authenticated_manifests: BTreeMap<String, BTreeMap<String, ([u8; 32], u64)>>,
    manifest_meta: BTreeMap<String, ManifestAssemblyMeta>,
    pending_force_teleports: Vec<ForceTeleport>,

    started_at: Instant,
    connect_started: Instant,
    last_heard: Instant,
    last_ping_sent: Instant,
    next_ping_nonce: u32,
    local_state_seq: u32,
    last_rx_snapshot_tick: u32,
    /// Bit `n` set: snapshot tick `last_rx_snapshot_tick - n` was received.
    rx_tick_bits: u64,
    last_rx_vehicle_tick: u32,
    last_rx_unreliable_seq: u32,
    pending_snapshot_tick: Option<u32>,
    pending_snapshot_seen: BTreeSet<PlayerId>,
    pending_snapshot_had_gap: bool,
    last_server_time_u32: Option<u32>,
    server_time_epoch_ms: u64,
    latest_server_time_ms: Option<u64>,
    server_time_offset_ms: Option<i64>,
    rtt_ms: u32,

    connect_timeout: Duration,
    idle_timeout: Duration,
    resend_interval: Duration,

    rx_window_start: Instant,
    rx_window_packets: u32,
    rx_packets_per_sec: u32,

    tx_buf: Vec<u8>,
    wire_tx_buf: Vec<u8>,
    plain_rx_buf: Vec<u8>,
    rx_buf: [u8; MAX_WIRE_PACKET_SIZE + 64],
}

impl Default for ClientTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientTransport {
    /// Creates an idle, disconnected transport (zero sockets or allocations until `connect`).
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            socket: None,
            impairment: None,
            server_addr: None,
            status: ConnectionStatus::Disconnected,
            local_player_id: None,
            nickname: String::new(),
            ped_model: 0,
            server_info: ServerInfo::default(),
            last_error: None,
            identity: None,
            pinned_server_ed_pub: None,
            known_servers_path: None,
            authenticated_server_ed_pub: None,
            server_endpoint_label: String::new(),
            game_build_hash: DEFAULT_GAME_BUILD_HASH,
            handshake: HandshakeState::Idle,
            reliable: ReliableChannel::new(),
            remote_players: BTreeMap::new(),
            recently_left: BTreeMap::new(),
            state_bags: StateBagStore::new(),
            pending_bag_deltas: Vec::new(),
            vehicles: BTreeMap::new(),
            vehicle_last_seen: BTreeMap::new(),
            doors: BTreeMap::new(),
            world_env: WorldEnvState::default(),
            character: None,
            character_locked: false,
            pending_world_events: Vec::new(),
            pending_voice_frames: Vec::new(),
            authenticated_manifests: BTreeMap::new(),
            manifest_meta: BTreeMap::new(),
            pending_force_teleports: Vec::new(),
            started_at: now,
            connect_started: now,
            last_heard: now,
            last_ping_sent: now,
            next_ping_nonce: 1,
            local_state_seq: 1,
            last_rx_snapshot_tick: 0,
            rx_tick_bits: 0,
            last_rx_vehicle_tick: 0,
            last_rx_unreliable_seq: 0,
            pending_snapshot_tick: None,
            pending_snapshot_seen: BTreeSet::new(),
            pending_snapshot_had_gap: false,
            last_server_time_u32: None,
            server_time_epoch_ms: 0,
            latest_server_time_ms: None,
            server_time_offset_ms: None,
            rtt_ms: 0,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            resend_interval: DEFAULT_RESEND_INTERVAL,
            rx_window_start: now,
            rx_window_packets: 0,
            rx_packets_per_sec: 0,
            tx_buf: Vec::with_capacity(MAX_PACKET_SIZE),
            wire_tx_buf: Vec::with_capacity(MAX_WIRE_PACKET_SIZE),
            plain_rx_buf: Vec::with_capacity(MAX_PACKET_SIZE),
            rx_buf: [0u8; MAX_WIRE_PACKET_SIZE + 64],
        }
    }

    /// Sets an explicit Ed25519 identity keypair for LMP2 authentication.
    pub fn set_identity(&mut self, identity: PlayerIdentity) {
        self.identity = Some(identity);
    }

    /// Loads or generates an Ed25519 identity keypair at `path` (e.g. `<data_dir>/identity.key`).
    pub fn load_or_create_identity(
        &mut self,
        path: &Path,
    ) -> Result<PlayerIdentityId, IdentityError> {
        let id = PlayerIdentity::load_or_generate(path)?;
        let cta_id = id.id().clone();
        self.identity = Some(id);
        Ok(cta_id)
    }

    /// Returns the active Ed25519 `cta:...` identity ID, if an identity has been loaded/generated.
    pub fn identity_id(&self) -> Option<&PlayerIdentityId> {
        self.identity.as_ref().map(PlayerIdentity::id)
    }

    /// Returns true once the LMP2 ChaCha20-Poly1305 encrypted session is established.
    pub fn is_encrypted(&self) -> bool {
        matches!(self.handshake, HandshakeState::Established(_))
    }

    /// Overrides handshake and idle timeouts (useful for integration tests).
    pub fn set_timeouts(&mut self, connect_timeout: Duration, idle_timeout: Duration) {
        self.connect_timeout = connect_timeout;
        self.idle_timeout = idle_timeout;
    }

    /// Overrides the reliable packet retransmission interval.
    pub fn set_resend_interval(&mut self, interval: Duration) {
        self.resend_interval = interval;
    }

    /// Configures a persistent Trust-On-First-Use (TOFU) `known_servers.json` file path.
    ///
    /// On first connect to a server endpoint, its Ed25519 public key is recorded; on any
    /// subsequent connect, a changed server key is rejected immediately with a MITM error.
    pub fn set_known_servers_path(&mut self, path: impl Into<PathBuf>) {
        self.known_servers_path = Some(path.into());
    }

    /// Overrides the 32-byte game-executable build hash bound into the LMP2 handshake/AEAD transcript.
    pub fn set_game_build_hash(&mut self, hash: [u8; 32]) {
        self.game_build_hash = hash;
    }

    /// Configures programmatic WAN impairment (loss, RTT/jitter, reordering, dup, MTU cap)
    /// for subsequent connections (also auto-detected from `CTA_NET_IMPAIR` when unset).
    pub fn set_impairment(&mut self, config: Option<NetImpairmentConfig>) {
        self.impairment = config;
    }

    /// Returns WAN impairment counters when the client socket is running under impairment.
    pub fn impairment_stats(&self) -> Option<ImpairmentStats> {
        self.socket
            .as_ref()
            .and_then(ClientSocket::impairment_stats)
    }

    /// Returns the last `StateSnapshot` server tick received and acknowledged by this client.
    pub fn last_rx_snapshot_tick(&self) -> u32 {
        self.last_rx_snapshot_tick
    }

    /// Returns the latest monotonic unwrapped wire `server_time_ms` observed from the server.
    pub fn latest_server_time_ms(&self) -> Option<u64> {
        self.latest_server_time_ms
    }

    /// Estimates the current server timeline in milliseconds using the tracked clock offset.
    pub fn estimated_server_time_ms(&self) -> Option<u64> {
        let offset = self.server_time_offset_ms?;
        let local_now_ms = self.elapsed_ms_u64(Instant::now()) as i64;
        Some(local_now_ms.saturating_sub(offset).max(0) as u64)
    }

    /// Rebinds the active local UDP socket to a fresh ephemeral port (simulating a live NAT
    /// address/port rebinding mid-session while keeping the established LMP2 AEAD session!).
    pub fn simulate_nat_rebind(&mut self) -> Result<SocketAddr, TransportError> {
        let Some(addr) = self.server_addr else {
            return Err(TransportError::NotConnected);
        };
        let bind_addr = if addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let fresh = UdpSocket::bind(bind_addr)?;
        fresh.set_nonblocking(true)?;
        let new_local = fresh.local_addr()?;
        let Some(sock) = &mut self.socket else {
            return Err(TransportError::NotConnected);
        };
        sock.rebind(fresh);
        Ok(new_local)
    }

    /// Returns the authenticated server Ed25519 public key from the active/last LMP2 handshake.
    pub fn server_ed_pub(&self) -> Option<[u8; 32]> {
        self.authenticated_server_ed_pub
    }

    /// Returns the LMP2-authenticated resource file manifest map (`resource -> path -> (blake3, size)`).
    pub fn authenticated_manifests(&self) -> &BTreeMap<String, BTreeMap<String, ([u8; 32], u64)>> {
        &self.authenticated_manifests
    }

    /// Removes a stopped resource's manifest entry from the authenticated manifest table so
    /// subsequent client resource sync ticks do not resurrect unloaded resources.
    pub fn remove_authenticated_manifest(&mut self, resource: &str) -> bool {
        self.manifest_meta.remove(resource);
        self.authenticated_manifests.remove(resource).is_some()
    }

    /// Verifies raw bytes downloaded over HTTP against the BLAKE3 hash & size already
    /// authenticated inside the encrypted `LMP2` `ResourceManifest` control channel.
    pub fn verify_http_asset_bytes(&self, resource: &str, path: &str, bytes: &[u8]) -> bool {
        let Some((expected_hash, expected_size)) = self
            .authenticated_manifests
            .get(resource)
            .and_then(|files| files.get(path))
        else {
            return false;
        };
        if bytes.len() as u64 != *expected_size {
            return false;
        }
        blake3::hash(bytes) == blake3::Hash::from_bytes(*expected_hash)
    }

    /// Drains any authoritative server `ForceTeleport` snap-back directives received since last call.
    pub fn drain_force_teleports(&mut self) -> Vec<ForceTeleport> {
        std::mem::take(&mut self.pending_force_teleports)
    }

    /// Resolves `server_addr`, opens a non-blocking UDP socket, and initiates the LMP2
    /// authenticated X25519/Ed25519 handshake requiring an exact pinned `expected_server_ed_pub`.
    pub fn connect_pinned(
        &mut self,
        server_addr: &str,
        nickname: impl Into<String>,
        ped_model: u64,
        expected_server_ed_pub: [u8; 32],
    ) -> Result<(), TransportError> {
        self.pinned_server_ed_pub = Some(expected_server_ed_pub);
        self.connect_internal(server_addr, nickname, ped_model)
    }

    /// Resolves `server_addr`, opens a non-blocking UDP socket, and initiates the LMP2
    /// authenticated X25519/Ed25519 handshake followed by encrypted `Hello`.
    pub fn connect(
        &mut self,
        server_addr: &str,
        nickname: impl Into<String>,
        ped_model: u64,
    ) -> Result<(), TransportError> {
        self.pinned_server_ed_pub = None;
        self.connect_internal(server_addr, nickname, ped_model)
    }

    fn connect_internal(
        &mut self,
        server_addr: &str,
        nickname: impl Into<String>,
        ped_model: u64,
    ) -> Result<(), TransportError> {
        let normalized = normalize_server_endpoint(server_addr);
        let addr = match normalized.to_socket_addrs() {
            Ok(mut iter) => match iter.next() {
                Some(a) => a,
                None => {
                    let err = TransportError::NoAddresses(normalized.clone());
                    self.last_error =
                        Some(format!("Could not resolve server address '{normalized}'."));
                    return Err(err);
                }
            },
            Err(source) => {
                self.last_error = Some(format!(
                    "Invalid or unreachable server address '{normalized}': {source}"
                ));
                return Err(TransportError::Resolve {
                    addr: normalized,
                    source,
                });
            }
        };

        let bind_addr = if addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_nonblocking(true)?;

        // Ensure an Ed25519 identity exists (ephemeral in-memory fallback when no file was loaded).
        let client_ed_pub = match &self.identity {
            Some(id) => id.verifying_key_bytes(),
            None => self
                .identity
                .insert(PlayerIdentity::generate()?)
                .verifying_key_bytes(),
        };

        let (eph_secret, eph_pub) = generate_x25519_keypair()?;
        let client_random = generate_random_8()?;
        let hello_packet = encode_client_hello(client_random, eph_pub, client_ed_pub);

        let now = Instant::now();
        let active_impairment = self.impairment.or_else(NetImpairmentConfig::from_env);
        let client_sock = match active_impairment {
            Some(cfg) if cfg.is_active() => {
                ClientSocket::Impaired(Box::new(ImpairedUdpSocket::new(socket, cfg)))
            }
            _ => ClientSocket::Raw(socket),
        };
        self.socket = Some(client_sock);
        self.server_addr = Some(addr);
        self.server_endpoint_label = normalized;
        self.authenticated_server_ed_pub = None;
        self.status = ConnectionStatus::Connecting;
        self.local_player_id = None;
        self.nickname = nickname.into();
        self.ped_model = ped_model;
        self.server_info = ServerInfo::default();
        self.last_error = None;
        self.reliable.reset();
        self.remote_players.clear();
        self.recently_left.clear();
        self.state_bags.clear();
        self.pending_bag_deltas.clear();
        self.vehicles.clear();
        self.vehicle_last_seen.clear();
        self.doors.clear();
        self.world_env = WorldEnvState::default();
        self.character = None;
        self.character_locked = false;
        self.pending_world_events.clear();
        self.pending_voice_frames.clear();
        self.authenticated_manifests.clear();
        self.manifest_meta.clear();
        self.pending_force_teleports.clear();
        self.started_at = now;
        self.connect_started = now;
        self.last_heard = now;
        self.last_ping_sent = now;
        self.local_state_seq = 1;
        self.last_rx_snapshot_tick = 0;
        self.rx_tick_bits = 0;
        self.last_rx_vehicle_tick = 0;
        self.last_rx_unreliable_seq = 0;
        self.pending_snapshot_tick = None;
        self.pending_snapshot_seen.clear();
        self.pending_snapshot_had_gap = false;
        self.last_server_time_u32 = None;
        self.server_time_epoch_ms = 0;
        self.latest_server_time_ms = None;
        self.server_time_offset_ms = None;
        self.rtt_ms = 0;
        self.rx_window_start = now;
        self.rx_window_packets = 0;
        self.rx_packets_per_sec = 0;
        self.handshake = HandshakeState::SentHello {
            client_random,
            eph_secret,
            eph_pub,
            hello_packet,
            last_sent: now,
        };

        self.send_wire_bytes(&hello_packet)?;
        Ok(())
    }

    /// Sends a best-effort encrypted `Disconnect` notice and resets the session to `Disconnected`.
    pub fn disconnect(&mut self, reason: impl Into<String>) {
        if self.status != ConnectionStatus::Disconnected && self.is_encrypted() {
            let pkt = self.reliable.queue_reliable(
                ReliableMsg::Disconnect {
                    reason: reason.into(),
                },
                Instant::now(),
            );
            let _ = self.send_packet(&pkt);
        }
        self.reset_disconnected(None);
    }

    pub fn status(&self) -> ConnectionStatus {
        self.status
    }

    /// Returns the most recent human-readable disconnect or rejection reason, if any.
    pub fn last_disconnect_reason(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns `true` if the most recent disconnect was caused by a TOFU server-key mismatch.
    pub fn last_disconnect_is_tofu_mismatch(&self) -> bool {
        self.last_error.as_deref().is_some_and(|msg| {
            let lc = msg.to_ascii_lowercase();
            lc.contains("tofu")
                || lc.contains("known_servers")
                || lc.contains("public key mismatch")
        })
    }

    pub fn local_player_id(&self) -> Option<PlayerId> {
        self.local_player_id
    }

    pub fn server_addr(&self) -> Option<SocketAddr> {
        self.server_addr
    }

    pub fn server_info(&self) -> &ServerInfo {
        &self.server_info
    }

    pub fn rtt_ms(&self) -> u32 {
        self.rtt_ms
    }

    pub fn max_players(&self) -> u16 {
        if self.status == ConnectionStatus::Connected {
            self.server_info.max_players
        } else {
            0
        }
    }

    pub fn server_profile(&self) -> ServerProfile {
        self.server_info.server_profile
    }

    /// Periodic unblocked keepalive & RTT probe interval.
    pub fn send_keepalive_heartbeat(&mut self, now: Instant) -> bool {
        if self.status != ConnectionStatus::Connected || !self.is_encrypted() {
            return false;
        }
        if now.saturating_duration_since(self.last_ping_sent) < KEEPALIVE_INTERVAL {
            return false;
        }
        self.last_ping_sent = now;
        let nonce = self.next_ping_nonce;
        self.next_ping_nonce = self.next_ping_nonce.wrapping_add(1).max(1);
        let pkt = self.reliable.build_unreliable(UnreliableMsg::Keepalive {
            nonce,
            client_time_ms: self.elapsed_ms_u32(now),
        });
        let sent = self.send_packet(&pkt).is_ok();
        if self.reliable.needs_ack() {
            for ack_pkt in self.reliable.build_all_pending_acks() {
                let _ = self.send_packet(&ack_pkt);
            }
        }
        sent
    }

    /// Returns `true` when the LMP2 handshake has verified `ServerChallenge` and sent `ClientAuth`.
    pub fn is_authenticating(&self) -> bool {
        matches!(self.handshake, HandshakeState::SentAuth { .. })
    }

    /// Returns the server's advertised tick rate in Hz (e.g. `25`).
    pub fn server_tick_hz(&self) -> u16 {
        self.server_info.tick_rate_hz
    }

    /// Estimates recent downlink packet loss percentage (`0.0..=100.0`) from the 64-tick
    /// snapshot receive window (`rx_tick_bits`). Returns `0.0` when disconnected or before
    /// enough snapshots have arrived.
    pub fn packet_loss_pct(&self) -> f32 {
        if self.status != ConnectionStatus::Connected || self.last_rx_snapshot_tick < 4 {
            return 0.0;
        }
        let window = (self.last_rx_snapshot_tick as usize).min(64);
        let mask: u64 = if window >= 64 {
            u64::MAX
        } else {
            (1u64 << window) - 1
        };
        let received = (self.rx_tick_bits & mask).count_ones() as usize;
        let lost = window.saturating_sub(received);
        ((lost as f32) * 100.0 / (window as f32)).clamp(0.0, 100.0)
    }

    pub fn rx_packets_per_sec(&self) -> u32 {
        self.rx_packets_per_sec
    }

    pub fn remote_players(&self) -> &BTreeMap<PlayerId, RemotePlayer> {
        &self.remote_players
    }

    pub fn remote_player(&self, id: PlayerId) -> Option<&RemotePlayer> {
        self.remote_players.get(&id)
    }

    /// Returns the replicated State Bag store synced from the server.
    pub fn state_bags(&self) -> &StateBagStore {
        &self.state_bags
    }

    /// Reads a replicated State Bag value locally.
    pub fn get_state_bag(&self, target: BagTarget, key: &str) -> Option<&BagValue> {
        self.state_bags.get(target, key)
    }

    /// Drains all State Bag deltas applied since the last call.
    pub fn drain_state_bag_deltas(&mut self) -> Vec<StateBagDelta> {
        std::mem::take(&mut self.pending_bag_deltas)
    }

    /// Drains all world-sync, combat, environment, and RP character events received since last call.
    pub fn drain_world_events(&mut self) -> Vec<WorldSyncEvent> {
        std::mem::take(&mut self.pending_world_events)
    }

    /// Drains all encrypted LMP2 positional/radio voice frames received since last call.
    pub fn drain_voice_frames(&mut self) -> Vec<VoiceFrame> {
        std::mem::take(&mut self.pending_voice_frames)
    }

    /// Returns the latest replicated 6-DOF vehicle states keyed by [`NetEntityId`].
    pub fn vehicles(&self) -> &BTreeMap<NetEntityId, VehicleState> {
        &self.vehicles
    }

    /// Returns the latest replicated world door states keyed by door hash.
    pub fn doors(&self) -> &BTreeMap<u32, DoorState> {
        &self.doors
    }

    /// Returns the latest synchronized world environment state (clock, weather, population flag).
    pub fn world_env(&self) -> &WorldEnvState {
        &self.world_env
    }

    /// Returns the local player's server-confirmed RP character appearance, if created/loaded.
    pub fn character(&self) -> Option<&CharacterAppearance> {
        self.character.as_ref()
    }

    /// Returns true once the local player's RP character is permanently locked on the server.
    pub fn character_locked(&self) -> bool {
        self.character_locked
    }

    /// Requests a State Bag write (validated & stamped with canonical revision by the server).
    pub fn set_state_bag(
        &mut self,
        target: BagTarget,
        key: impl Into<String>,
        value: BagValue,
        replicated: bool,
    ) -> Result<(), TransportError> {
        if self.local_player_id.is_none() {
            return Err(TransportError::NotConnected);
        }
        let delta = StateBagDelta {
            target,
            key: key.into(),
            value,
            revision: 0,
            replicated,
        };
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::StateBagDelta(delta), Instant::now());
        self.send_packet(&pkt)
    }

    /// Samples smoothly interpolated transforms for all remote players at the current instant.
    pub fn sample_remote_players(&self) -> Vec<(PlayerId, InterpolatedState)> {
        if let Some(server_now_ms) = self.estimated_server_time_ms() {
            return self
                .remote_players
                .iter()
                .filter_map(|(&id, rp)| rp.sample_server_timeline(server_now_ms).map(|st| (id, st)))
                .collect();
        }
        let now_ms = self.elapsed_ms_u64(Instant::now());
        self.remote_players
            .iter()
            .filter_map(|(&id, rp)| rp.sample(now_ms).map(|st| (id, st)))
            .collect()
    }

    /// Builds a compact UI/HUD status snapshot.
    pub fn summary(&self) -> ClientSummary {
        let remote_player_count = self.remote_players.len();
        let player_count = if self.status == ConnectionStatus::Connected {
            remote_player_count + 1
        } else {
            0
        };
        ClientSummary {
            status: self.status,
            local_player_id: self.local_player_id,
            player_count,
            remote_player_count,
            max_players: self.max_players(),
            server_profile: self.server_info.server_profile,
            rtt_ms: self.rtt_ms,
            rx_packets_per_sec: self.rx_packets_per_sec,
            server_name: self.server_info.name.clone(),
            last_error: self.last_error.clone(),
        }
    }

    /// Sends the local player's latest transform/vehicle state over the encrypted unreliable channel.
    pub fn send_local_state(&mut self, state: &PlayerState) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let mut stamped = state.clone();
        stamped.player_id = local_id;
        if stamped.seq == 0 {
            stamped.seq = self.local_state_seq;
            self.local_state_seq = self.local_state_seq.wrapping_add(1).max(1);
        }
        if stamped.tick_ms == 0 {
            stamped.tick_ms = self.elapsed_ms_u32(Instant::now());
        }
        let pkt = self
            .reliable
            .build_unreliable(UnreliableMsg::LocalStateAcked {
                state: stamped,
                acked_snapshot_tick: self.last_rx_snapshot_tick,
                ack_bits: self.rx_tick_bits,
            });
        self.send_packet(&pkt)
    }

    /// Announces a local NPC ped model change over the encrypted reliable channel.
    pub fn send_set_model(&mut self, ped_model: u64) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        self.ped_model = ped_model;
        let pkt = self.reliable.queue_reliable(
            ReliableMsg::SetModel {
                player_id: local_id,
                ped_model,
            },
            Instant::now(),
        );
        self.send_packet(&pkt)
    }

    /// Sends a chat message over the encrypted reliable channel.
    pub fn send_chat(&mut self, message: &str) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let pkt = self.reliable.queue_reliable(
            ReliableMsg::Chat {
                sender_id: local_id,
                sender_name: self.nickname.clone(),
                message: message.to_owned(),
            },
            Instant::now(),
        );
        self.send_packet(&pkt)
    }

    /// Sends a resource-based reliable `NetEvent` targeting the server (`EventTarget::Server`).
    pub fn send_net_event(&mut self, name: &str, payload: &[u8]) -> Result<(), TransportError> {
        self.send_net_event_to(EventTarget::Server, name, payload)
    }

    /// Sends a resource-based reliable `NetEvent` with an explicit routing target.
    pub fn send_net_event_to(
        &mut self,
        target: EventTarget,
        name: &str,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let pkt = self.reliable.queue_reliable(
            ReliableMsg::NetEvent {
                target,
                sender_id: local_id,
                name: name.to_owned(),
                payload: payload.to_vec(),
            },
            Instant::now(),
        );
        self.send_packet(&pkt)
    }

    /// Sends an LMP2 encrypted unreliable 3D proximity or radio voice frame to the server.
    pub fn send_voice_frame(&mut self, frame: &VoiceFrame) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let mut stamped = frame.clone();
        stamped.speaker_id = local_id;
        let pkt = self
            .reliable
            .build_unreliable(UnreliableMsg::VoiceFrame(stamped));
        self.send_packet(&pkt)
    }

    /// Sends a 6-DOF vehicle state update for an entity owned by the local player.
    pub fn send_vehicle_state(&mut self, state: &VehicleState) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let mut stamped = state.clone();
        stamped.owner = local_id;
        let pkt = self
            .reliable
            .build_unreliable(UnreliableMsg::LocalVehicleState(stamped));
        self.send_packet(&pkt)
    }

    /// Sends a weapon fire event for server lag-compensation validation.
    pub fn send_weapon_fire(&mut self, event: &WeaponFireEvent) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let mut stamped = event.clone();
        stamped.shooter_id = local_id;
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::WeaponFire(stamped), Instant::now());
        self.send_packet(&pkt)
    }

    /// Reports local player death to trigger server-authoritative respawn flow.
    pub fn send_player_died(&mut self, event: &PlayerDied) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let mut stamped = event.clone();
        stamped.player_id = local_id;
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::PlayerDied(stamped), Instant::now());
        self.send_packet(&pkt)
    }

    /// Broadcasts a synchronized ped animation clip state.
    pub fn send_anim_sync(&mut self, anim: &AnimSync) -> Result<(), TransportError> {
        let Some(local_id) = self.local_player_id else {
            return Err(TransportError::NotConnected);
        };
        let mut stamped = anim.clone();
        stamped.player_id = local_id;
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::AnimSync(stamped), Instant::now());
        self.send_packet(&pkt)
    }

    /// Requests a networked world door lock/open-ratio update.
    pub fn send_door_state(&mut self, door: &DoorState) -> Result<(), TransportError> {
        if self.local_player_id.is_none() {
            return Err(TransportError::NotConnected);
        }
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::DoorState(door.clone()), Instant::now());
        self.send_packet(&pkt)
    }

    /// Sends the one-time RP character creation request (permanently locked once accepted).
    pub fn send_character_create(
        &mut self,
        req: &CharacterCreateRequest,
    ) -> Result<(), TransportError> {
        if self.local_player_id.is_none() {
            return Err(TransportError::NotConnected);
        }
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::CharacterCreate(req.clone()), Instant::now());
        self.send_packet(&pkt)
    }

    /// Sends a shop-gated clothing or barber appearance update request.
    pub fn send_shop_appearance(
        &mut self,
        req: &ShopAppearanceRequest,
    ) -> Result<(), TransportError> {
        if self.local_player_id.is_none() {
            return Err(TransportError::NotConnected);
        }
        let pkt = self
            .reliable
            .queue_reliable(ReliableMsg::ShopAppearance(req.clone()), Instant::now());
        self.send_packet(&pkt)
    }

    /// Non-blocking poll: drains UDP socket, advances LMP2 handshake / decrypts AEAD packets,
    /// handles resends/keepalives/timeouts, and returns events plus updated UI summary.
    pub fn poll(&mut self) -> PollOutput {
        let mut events = Vec::new();
        if self.status == ConnectionStatus::Disconnected {
            return PollOutput {
                events,
                summary: self.summary(),
            };
        }

        let now = Instant::now();
        let now_ms = self.elapsed_ms_u64(now);

        // 1. Drain pending datagrams from our non-blocking UDP socket.
        let mut raw_datagrams: Vec<Vec<u8>> = Vec::new();
        if let (Some(socket), Some(expected_server)) = (&mut self.socket, self.server_addr) {
            socket.pump(now);
            let mut received = 0usize;
            while received < MAX_RECV_PER_POLL {
                match socket.recv_from(&mut self.rx_buf, now) {
                    Ok((len, src)) => {
                        received += 1;
                        if src != expected_server {
                            continue;
                        }
                        self.rx_window_packets = self.rx_window_packets.saturating_add(1);
                        raw_datagrams.push(self.rx_buf[..len].to_vec());
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted =>
                    {
                        break;
                    }
                    // Windows UDP sockets return WSAECONNRESET (10054) on ICMP Port Unreachable.
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                        continue;
                    }
                    Err(e) => {
                        tracing::debug!(%e, "UDP recv error");
                        break;
                    }
                }
            }
        }

        for raw in raw_datagrams {
            self.handle_wire_datagram(&raw, now, now_ms, &mut events);
            if self.status == ConnectionStatus::Disconnected {
                return PollOutput {
                    events,
                    summary: self.summary(),
                };
            }
        }

        // 2. Update rolling incoming packet-rate gauge.
        let rate_elapsed = now.saturating_duration_since(self.rx_window_start);
        if rate_elapsed >= RX_RATE_WINDOW {
            let secs = rate_elapsed.as_secs_f64();
            self.rx_packets_per_sec = if secs > 0.0 {
                (f64::from(self.rx_window_packets) / secs).round() as u32
            } else {
                0
            };
            self.rx_window_packets = 0;
            self.rx_window_start = now;
        }

        // 3. Enforce handshake / idle timeouts.
        match self.status {
            ConnectionStatus::Connecting => {
                if now.saturating_duration_since(self.connect_started) >= self.connect_timeout {
                    let reason =
                        "Handshake failed or timed out (client may be outdated) — run Play-AmericasM.cmd (or AmericasM-Setup.exe) to update to the latest AmericasM release."
                            .to_owned();
                    self.reset_disconnected(Some(reason.clone()));
                    events.push(ClientEvent::Disconnected { reason });
                    return PollOutput {
                        events,
                        summary: self.summary(),
                    };
                }
            }
            ConnectionStatus::Connected => {
                if now.saturating_duration_since(self.last_heard) >= self.idle_timeout {
                    let reason = "Lost connection to server (timed out).".to_owned();
                    self.reset_disconnected(Some(reason.clone()));
                    events.push(ClientEvent::Disconnected { reason });
                    return PollOutput {
                        events,
                        summary: self.summary(),
                    };
                }
            }
            ConnectionStatus::Disconnected => {}
        }

        // 4. Retransmit handshake frame if LMP2 session isn't established yet.
        let mut resend_handshake: Option<Vec<u8>> = None;
        match &mut self.handshake {
            HandshakeState::SentHello {
                hello_packet,
                last_sent,
                ..
            } => {
                if now.saturating_duration_since(*last_sent) >= HANDSHAKE_RESEND_INTERVAL {
                    *last_sent = now;
                    resend_handshake = Some(hello_packet.to_vec());
                }
            }
            HandshakeState::SentAuth {
                auth_packet,
                last_sent,
                ..
            } => {
                if now.saturating_duration_since(*last_sent) >= HANDSHAKE_RESEND_INTERVAL {
                    *last_sent = now;
                    resend_handshake = Some(auth_packet.to_vec());
                }
            }
            HandshakeState::Idle | HandshakeState::Established(_) => {}
        }
        if let Some(bytes) = resend_handshake {
            let _ = self.send_wire_bytes(&bytes);
            return PollOutput {
                events,
                summary: self.summary(),
            };
        }

        if !self.is_encrypted() {
            return PollOutput {
                events,
                summary: self.summary(),
            };
        }

        // 5. Retransmit any unacked reliable packets over encrypted session.
        let resends = self.reliable.collect_resends(now, self.resend_interval);
        for pkt in resends {
            let _ = self.send_packet(&pkt);
        }
        if self.reliable.is_overflowed() {
            let reason = "Reliable send queue overflow.".to_owned();
            self.reset_disconnected(Some(reason.clone()));
            events.push(ClientEvent::Disconnected { reason });
            return PollOutput {
                events,
                summary: self.summary(),
            };
        }

        // 6. Periodic unblocked keepalive & RTT probe while connected (piggybacks ACKs
        //    and cannot be head-of-line blocked by large reliable join/leave bursts).
        if self.status == ConnectionStatus::Connected
            && now.saturating_duration_since(self.last_ping_sent) >= KEEPALIVE_INTERVAL
        {
            self.last_ping_sent = now;
            let nonce = self.next_ping_nonce;
            self.next_ping_nonce = self.next_ping_nonce.wrapping_add(1).max(1);
            let pkt = self.reliable.build_unreliable(UnreliableMsg::Keepalive {
                nonce,
                client_time_ms: self.elapsed_ms_u32(now),
            });
            let _ = self.send_packet(&pkt);
        }

        // 7. Evict stale vehicles that have not received a snapshot within TTL.
        if self.status == ConnectionStatus::Connected && !self.vehicles.is_empty() {
            let last_seen = &mut self.vehicle_last_seen;
            self.vehicles.retain(|net_id, _| {
                let keep = last_seen.get(net_id).is_some_and(|&ts| {
                    now.saturating_duration_since(ts) < CLIENT_VEHICLE_STALE_TTL
                });
                if !keep {
                    last_seen.remove(net_id);
                }
                keep
            });
        }

        // 8. Flush pending ACKs across ALL dirty reliable lanes promptly.
        if self.reliable.needs_ack() {
            for ack_pkt in self.reliable.build_all_pending_acks() {
                let _ = self.send_packet(&ack_pkt);
            }
        }

        PollOutput {
            events,
            summary: self.summary(),
        }
    }

    fn handle_wire_datagram(
        &mut self,
        raw: &[u8],
        now: Instant,
        now_ms: u64,
        events: &mut Vec<ClientEvent>,
    ) {
        let frame = match parse_lmp2_frame(raw) {
            Ok(f) => f,
            Err(err) => {
                tracing::debug!(%err, len = raw.len(), "dropping non-LMP2 or malformed datagram");
                return;
            }
        };

        match frame {
            Lmp2Frame::HandshakeReject {
                client_random,
                reason,
            } => {
                // Only honor HandshakeReject once we have received ServerChallenge and sent
                // ClientAuth (after cookie verification). Ignore unauthenticated rejects during
                // SentHello so off-path spoofed datagrams cannot trivially abort a handshake.
                match &self.handshake {
                    HandshakeState::SentAuth {
                        client_random: r, ..
                    } if *r == client_random => {
                        let clean_reason = if reason.trim().is_empty() {
                            "Connection rejected by server.".to_owned()
                        } else {
                            reason
                        };
                        self.reset_disconnected(Some(clean_reason.clone()));
                        events.push(ClientEvent::Disconnected {
                            reason: clean_reason,
                        });
                    }
                    HandshakeState::SentHello {
                        client_random: r, ..
                    } if *r == client_random => {
                        tracing::debug!(
                            reason = %reason,
                            "ignoring unauthenticated HandshakeReject during SentHello"
                        );
                    }
                    _ => {}
                }
            }
            Lmp2Frame::ServerChallenge {
                client_random,
                cookie_epoch,
                cookie_mac,
                server_static_x25519,
                server_ed_pub,
            } => {
                let HandshakeState::SentHello {
                    client_random: expected_rand,
                    eph_secret,
                    eph_pub,
                    ..
                } = self.handshake
                else {
                    return;
                };
                if client_random != expected_rand {
                    return;
                }
                // Check existing pinned/TOFU server identity READ-ONLY before signing ClientAuth.
                // Never persist a new TOFU pin or set `authenticated_server_ed_pub` until
                // `ServerHello` proves Ed25519 key possession over the full handshake transcript!
                if let Some(expected_key) = self.pinned_server_ed_pub {
                    if blake3::Hash::from_bytes(expected_key)
                        != blake3::Hash::from_bytes(server_ed_pub)
                    {
                        let reason =
                            "server Ed25519 public key mismatch (pinned key rejected — possible MITM)"
                                .to_owned();
                        self.reset_disconnected(Some(reason.clone()));
                        events.push(ClientEvent::Disconnected { reason });
                        return;
                    }
                } else if let Some(tofu_path) = self.known_servers_path.clone() {
                    let endpoint_key = self.tofu_endpoint_key();
                    match KnownServersStore::load(&tofu_path) {
                        Ok(store) => {
                            if let Err(err) = store.verify_existing(&endpoint_key, &server_ed_pub) {
                                let reason = format!(
                                    "Server identity key changed (TOFU mismatch): {err}. Use 'Reset Server Key & Retry' if the server was reinstalled."
                                );
                                self.reset_disconnected(Some(reason.clone()));
                                events.push(ClientEvent::Disconnected { reason });
                                return;
                            }
                        }
                        Err(err) => {
                            let reason = format!(
                                "failed to read TOFU known_servers store {}: {err}",
                                tofu_path.display()
                            );
                            self.reset_disconnected(Some(reason.clone()));
                            events.push(ClientEvent::Disconnected { reason });
                            return;
                        }
                    }
                }

                let Some(identity) = &self.identity else {
                    return;
                };
                let client_ed_pub = identity.verifying_key_bytes();
                let transcript_hash = handshake_transcript_hash_with_context(
                    &client_random,
                    &eph_pub,
                    &client_ed_pub,
                    &server_static_x25519,
                    &server_ed_pub,
                    cookie_epoch,
                    &cookie_mac,
                    PROTOCOL_VERSION,
                    &self.game_build_hash,
                );
                let sig = identity.sign(&transcript_hash);
                let auth_packet = encode_client_auth(
                    client_random,
                    cookie_epoch,
                    cookie_mac,
                    eph_pub,
                    client_ed_pub,
                    sig,
                );
                self.last_heard = now;
                self.handshake = HandshakeState::SentAuth {
                    client_random,
                    eph_secret,
                    server_static_x25519,
                    server_ed_pub,
                    transcript_hash,
                    auth_packet,
                    last_sent: now,
                };
                let _ = self.send_wire_bytes(&auth_packet);
            }
            Lmp2Frame::ServerHello {
                client_random,
                session_id,
                server_eph_pub,
                server_sig,
            } => {
                let HandshakeState::SentAuth {
                    client_random: expected_rand,
                    eph_secret,
                    server_static_x25519,
                    server_ed_pub,
                    transcript_hash,
                    ..
                } = self.handshake
                else {
                    return;
                };
                if client_random != expected_rand {
                    return;
                }
                match client_finish_handshake(
                    eph_secret,
                    server_static_x25519,
                    server_ed_pub,
                    transcript_hash,
                    session_id,
                    server_eph_pub,
                    server_sig,
                ) {
                    Ok(cipher) => {
                        // ServerHello Ed25519 signature verified! Now (and ONLY now) commit new
                        // TOFU key pins and expose `authenticated_server_ed_pub`.
                        if self.pinned_server_ed_pub.is_none()
                            && let Some(tofu_path) = self.known_servers_path.clone()
                        {
                            let endpoint_key = self.tofu_endpoint_key();
                            match KnownServersStore::load(&tofu_path) {
                                Ok(mut store) => {
                                    match store.verify_or_trust(&endpoint_key, &server_ed_pub) {
                                        Ok(TofuOutcome::Matched) => {}
                                        Ok(TofuOutcome::TrustedNew) => {
                                            if let Err(err) = store.save(&tofu_path) {
                                                tracing::warn!(%err, path = %tofu_path.display(), "failed to persist TOFU known_servers.json");
                                            }
                                        }
                                        Err(err) => {
                                            let reason = format!(
                                                "Server identity key changed (TOFU mismatch): {err}. Use 'Reset Server Key & Retry' if the server was reinstalled."
                                            );
                                            self.reset_disconnected(Some(reason.clone()));
                                            events.push(ClientEvent::Disconnected { reason });
                                            return;
                                        }
                                    }
                                }
                                Err(err) => {
                                    let reason = format!(
                                        "failed to read TOFU known_servers store {}: {err}",
                                        tofu_path.display()
                                    );
                                    self.reset_disconnected(Some(reason.clone()));
                                    events.push(ClientEvent::Disconnected { reason });
                                    return;
                                }
                            }
                        }
                        self.authenticated_server_ed_pub = Some(server_ed_pub);
                        self.last_heard = now;
                        self.handshake = HandshakeState::Established(Box::new(cipher));
                        let hello = self.reliable.queue_reliable(
                            ReliableMsg::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                nickname: self.nickname.clone(),
                                ped_model: self.ped_model,
                            },
                            now,
                        );
                        let _ = self.send_packet(&hello);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "LMP2 ServerHello verification failed");
                        let reason = format!(
                            "Handshake failed or client outdated ({err}) — run Play-AmericasM.cmd (or AmericasM-Setup.exe) to update to the latest AmericasM release."
                        );
                        self.reset_disconnected(Some(reason.clone()));
                        events.push(ClientEvent::Disconnected { reason });
                    }
                }
            }
            Lmp2Frame::EncryptedData { .. } => {
                let HandshakeState::Established(cipher) = &mut self.handshake else {
                    return;
                };
                if let Err(err) = cipher.decrypt_into(raw, &mut self.plain_rx_buf) {
                    tracing::debug!(%err, "dropping tampered/replayed LMP2 packet");
                    return;
                }
                match decode_packet(&self.plain_rx_buf) {
                    Ok(pkt) => self.handle_packet(pkt, now, now_ms, events),
                    Err(err) => {
                        tracing::debug!(%err, "dropping malformed inner server packet");
                    }
                }
            }
            Lmp2Frame::ClientHello { .. }
            | Lmp2Frame::ClientAuth { .. }
            | Lmp2Frame::Discover { .. }
            | Lmp2Frame::DiscoverResponse { .. } => {}
        }
    }

    fn handle_packet(
        &mut self,
        pkt: Packet,
        now: Instant,
        now_ms: u64,
        events: &mut Vec<ClientEvent>,
    ) {
        self.last_heard = now;
        if let Some(rtt) = self.reliable.process_ack_for_flags(
            pkt.header.flags,
            pkt.header.ack,
            pkt.header.ack_bits,
            now,
        ) {
            self.record_rtt_ms(rtt.as_millis().min(u128::from(u32::MAX)) as u32);
        }

        // Track unreliable packet sequence continuity to detect dropped chunks in multi-packet ticks.
        let mut unreliable_seq_gap = false;
        if matches!(pkt.payload, PacketPayload::Unreliable(_)) && pkt.header.seq != 0 {
            if self.last_rx_unreliable_seq != 0 {
                let delta = pkt.header.seq.wrapping_sub(self.last_rx_unreliable_seq) as i32;
                if delta > 1 {
                    unreliable_seq_gap = true;
                    if self.pending_snapshot_tick.is_some() {
                        self.pending_snapshot_had_gap = true;
                    }
                }
                if delta > 0 {
                    self.last_rx_unreliable_seq = pkt.header.seq;
                }
            } else {
                self.last_rx_unreliable_seq = pkt.header.seq;
            }
        }

        match pkt.payload {
            PacketPayload::Reliable(msg) => {
                let lane = ReliableLane::from_flag_bits(pkt.header.flags);
                self.reliable
                    .on_receive_reliable_on_lane(lane, pkt.header.seq, msg);
                let ordered = self.reliable.drain_ordered();
                for msg in ordered {
                    self.handle_reliable(msg, now, now_ms, events);
                    if self.status == ConnectionStatus::Disconnected {
                        return;
                    }
                }
            }
            PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick,
                server_time_ms,
                states,
            }) => {
                if self.status != ConnectionStatus::Connected {
                    return;
                }
                let wire_server_ms = self.unwrap_server_time_ms(server_time_ms, now_ms);

                // Chunked snapshot ACK fence: if a newer tick arrives after a previous pending tick,
                // only promote the previous pending tick when NO unreliable packet gap occurred
                // (proving no chunk of that tick was dropped on the wire).
                if let Some(prev_tick) = self.pending_snapshot_tick
                    && server_tick != prev_tick
                {
                    if (server_tick.wrapping_sub(prev_tick) as i32) > 0 {
                        if !self.pending_snapshot_had_gap && !unreliable_seq_gap {
                            self.promote_acked_snapshot_tick(prev_tick);
                        }
                        self.pending_snapshot_tick = Some(server_tick);
                        self.pending_snapshot_seen.clear();
                        self.pending_snapshot_had_gap = false;
                    }
                } else if self.pending_snapshot_tick.is_none()
                    && (self.last_rx_snapshot_tick == 0
                        || (server_tick.wrapping_sub(self.last_rx_snapshot_tick) as i32) > 0)
                {
                    self.pending_snapshot_tick = Some(server_tick);
                    self.pending_snapshot_seen.clear();
                    self.pending_snapshot_had_gap = false;
                }

                let count = states.len();
                for state in states {
                    if Some(state.player_id) == self.local_player_id || !state.player_id.is_valid()
                    {
                        continue;
                    }
                    let id = state.player_id;
                    // Never resurrect a recently-left or unknown peer from unreliable snapshots.
                    if self.recently_left.contains_key(&id) {
                        continue;
                    }
                    let Some(peer) = self.remote_players.get_mut(&id) else {
                        continue;
                    };
                    if self.pending_snapshot_tick == Some(server_tick) {
                        self.pending_snapshot_seen.insert(id);
                    }
                    peer.push_snapshot_with_server_time(state, now_ms, wire_server_ms);
                }

                // Promote immediately once all currently known remote peers have been covered
                // (single-packet tick or final chunk of a multi-packet tick).
                if self.pending_snapshot_tick == Some(server_tick)
                    && !self.pending_snapshot_had_gap
                    && self.pending_snapshot_seen.len() >= self.remote_players.len()
                {
                    self.promote_acked_snapshot_tick(server_tick);
                    self.pending_snapshot_tick = None;
                    self.pending_snapshot_seen.clear();
                }

                events.push(ClientEvent::SnapshotReceived { server_tick, count });
            }
            PacketPayload::Unreliable(UnreliableMsg::KeepaliveAck {
                client_time_ms,
                server_time_ms,
                ..
            }) => {
                let _ = self.unwrap_server_time_ms(server_time_ms, now_ms);
                if let Some(prev_tick) = self.pending_snapshot_tick
                    && !self.pending_snapshot_had_gap
                    && !unreliable_seq_gap
                {
                    self.promote_acked_snapshot_tick(prev_tick);
                    self.pending_snapshot_tick = None;
                    self.pending_snapshot_seen.clear();
                }
                let sample = self.elapsed_ms_u32(now).saturating_sub(client_time_ms);
                self.record_rtt_ms(sample);
            }
            PacketPayload::Unreliable(UnreliableMsg::VehicleSnapshot {
                server_tick,
                vehicles,
                ..
            }) => {
                if self.status != ConnectionStatus::Connected {
                    return;
                }
                if self.last_rx_vehicle_tick != 0
                    && server_tick != 0
                    && (server_tick.wrapping_sub(self.last_rx_vehicle_tick) as i32) < 0
                {
                    // Reordered packet: drop its stale pose, but keep a model we have not learned yet.
                    for v in &vehicles {
                        if v.model != 0
                            && let Some(known) = self.vehicles.get_mut(&v.net_id)
                            && known.model == 0
                        {
                            known.model = v.model;
                        }
                    }
                    return;
                }
                if server_tick != 0
                    && (self.last_rx_vehicle_tick == 0
                        || (server_tick.wrapping_sub(self.last_rx_vehicle_tick) as i32) > 0)
                {
                    self.last_rx_vehicle_tick = server_tick;
                }
                let count = vehicles.len();
                for mut vehicle in vehicles {
                    if !vehicle.net_id.is_valid() {
                        continue;
                    }
                    let exists = self.vehicles.contains_key(&vehicle.net_id);
                    if !exists && self.vehicles.len() >= MAX_CLIENT_VEHICLES {
                        continue;
                    }
                    if vehicle.model == 0
                        && let Some(prev) = self.vehicles.get(&vehicle.net_id)
                    {
                        vehicle.model = prev.model;
                    }
                    self.vehicle_last_seen.insert(vehicle.net_id, now);
                    self.vehicles.insert(vehicle.net_id, vehicle);
                }
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::VehicleSnapshot { server_tick, count },
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            PacketPayload::Unreliable(UnreliableMsg::VoiceFrame(frame)) => {
                if self.status != ConnectionStatus::Connected {
                    return;
                }
                if Some(frame.speaker_id) != self.local_player_id && frame.speaker_id.is_valid() {
                    push_bounded_vec(
                        &mut self.pending_voice_frames,
                        frame,
                        MAX_PENDING_VOICE_FRAMES,
                    );
                }
            }
            PacketPayload::Unreliable(
                UnreliableMsg::LocalState(_)
                | UnreliableMsg::LocalStateAcked { .. }
                | UnreliableMsg::LocalVehicleState(_)
                | UnreliableMsg::Keepalive { .. },
            )
            | PacketPayload::AckOnly => {}
        }
    }

    fn handle_reliable(
        &mut self,
        msg: ReliableMsg,
        now: Instant,
        now_ms: u64,
        events: &mut Vec<ClientEvent>,
    ) {
        match msg {
            ReliableMsg::Welcome {
                player_id,
                server_info,
                existing_players,
            } => {
                self.status = ConnectionStatus::Connected;
                self.local_player_id = Some(player_id);
                self.server_info = server_info.clone();
                self.last_error = None;
                self.last_ping_sent = now;
                self.recently_left.clear();
                for peer in existing_players {
                    if peer.player_id != player_id
                        && peer.player_id.is_valid()
                        && (self.remote_players.len() < MAX_REMOTE_PLAYERS
                            || self.remote_players.contains_key(&peer.player_id))
                    {
                        self.remote_players
                            .entry(peer.player_id)
                            .or_insert_with(|| RemotePlayer::from_peer_info(peer));
                    }
                }
                events.push(ClientEvent::Connected {
                    local_player_id: player_id,
                    server_info,
                });
            }
            ReliableMsg::PlayerJoin { player } => {
                if Some(player.player_id) == self.local_player_id || !player.player_id.is_valid() {
                    return;
                }
                if self.remote_players.len() >= MAX_REMOTE_PLAYERS
                    && !self.remote_players.contains_key(&player.player_id)
                {
                    tracing::warn!(
                        player_id = player.player_id.raw(),
                        cap = MAX_REMOTE_PLAYERS,
                        "ignoring PlayerJoin beyond MAX_REMOTE_PLAYERS cap"
                    );
                    return;
                }
                self.recently_left.remove(&player.player_id);
                let entry = self
                    .remote_players
                    .entry(player.player_id)
                    .or_insert_with(|| RemotePlayer::from_peer_info(player.clone()));
                entry.nickname = player.nickname.clone();
                if player.ped_model != 0 {
                    entry.ped_model = player.ped_model;
                }
                events.push(ClientEvent::PlayerJoined(player));
            }
            ReliableMsg::PlayerLeave { player_id, reason } => {
                self.remote_players.remove(&player_id);
                self.state_bags.remove_player(player_id);
                for veh in self.vehicles.values_mut() {
                    veh.seat_occupants.retain(|&(_, pid)| pid != player_id);
                    if veh.owner == player_id {
                        veh.owner = PlayerId::NONE;
                    }
                }
                if self.recently_left.len() >= MAX_RECENTLY_LEFT
                    && let Some(&oldest) = self.recently_left.keys().next()
                {
                    self.recently_left.remove(&oldest);
                }
                self.recently_left
                    .insert(player_id, self.last_rx_snapshot_tick);
                events.push(ClientEvent::PlayerLeft { player_id, reason });
            }
            ReliableMsg::Disconnect { reason } => {
                let clean_reason = if reason.trim().is_empty() {
                    "Disconnected by server.".to_owned()
                } else {
                    reason
                };
                self.reset_disconnected(Some(clean_reason.clone()));
                events.push(ClientEvent::Disconnected {
                    reason: clean_reason,
                });
            }
            ReliableMsg::SetModel {
                player_id,
                ped_model,
            } => {
                if let Some(peer) = self.remote_players.get_mut(&player_id) {
                    peer.ped_model = ped_model;
                }
                events.push(ClientEvent::ModelChanged {
                    player_id,
                    ped_model,
                });
            }
            ReliableMsg::Pong {
                client_time_ms,
                server_time_ms,
                ..
            } => {
                let _ = self.unwrap_server_time_ms(server_time_ms, now_ms);
                let elapsed = self.elapsed_ms_u32(now);
                let sample = elapsed.saturating_sub(client_time_ms);
                self.record_rtt_ms(sample);
            }
            ReliableMsg::Chat {
                sender_id,
                sender_name,
                message,
            } => {
                events.push(ClientEvent::Chat {
                    sender_id,
                    sender_name,
                    message,
                });
            }
            ReliableMsg::NetEvent {
                sender_id,
                name,
                payload,
                ..
            } => {
                events.push(ClientEvent::NetEvent {
                    sender_id,
                    name,
                    payload,
                });
            }
            ReliableMsg::StateBagDelta(delta) => {
                if self.state_bags.apply_remote(&delta) {
                    push_bounded_vec(&mut self.pending_bag_deltas, delta, MAX_PENDING_BAG_DELTAS);
                }
            }
            ReliableMsg::StateBagBatch(deltas) => {
                for delta in deltas {
                    if self.state_bags.apply_remote(&delta) {
                        push_bounded_vec(
                            &mut self.pending_bag_deltas,
                            delta,
                            MAX_PENDING_BAG_DELTAS,
                        );
                    }
                }
            }
            ReliableMsg::OwnershipTransfer(transfer) => {
                if let Some(veh) = self.vehicles.get_mut(&transfer.net_id) {
                    veh.owner = transfer.new_owner;
                }
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::OwnershipTransfer(transfer),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::DamageAck(ack) => {
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::DamageAck(ack),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::PlayerDied(died) => {
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::PlayerDied(died),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::ServerRespawn(respawn) => {
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::ServerRespawn(respawn),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::AnimSync(anim) => {
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::AnimSync(anim),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::DoorState(door) => {
                if self.doors.len() < MAX_CLIENT_DOORS || self.doors.contains_key(&door.door_hash) {
                    self.doors.insert(door.door_hash, door.clone());
                }
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::DoorState(door),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::WorldEnvState(env) => {
                self.world_env = env.clone();
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::WorldEnvState(env),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::CharacterResult(res) => {
                if let Some(app) = &res.appearance {
                    self.character = Some(app.clone());
                }
                if res.locked {
                    self.character_locked = true;
                }
                push_bounded_vec(
                    &mut self.pending_world_events,
                    WorldSyncEvent::CharacterResult(res),
                    MAX_PENDING_WORLD_EVENTS,
                );
            }
            ReliableMsg::ResourceManifest(manifest) => {
                const MAX_MANIFEST_RESOURCES: usize = 128;
                const MAX_MANIFEST_FILES_PER_RESOURCE: usize = 1024;
                if manifest.total_chunks == 0 || manifest.chunk_index >= manifest.total_chunks {
                    tracing::warn!(
                        resource = %manifest.resource,
                        chunk_index = manifest.chunk_index,
                        total_chunks = manifest.total_chunks,
                        "dropping malformed ResourceManifest chunk bounds"
                    );
                    return;
                }
                if self.authenticated_manifests.len() >= MAX_MANIFEST_RESOURCES
                    && !self
                        .authenticated_manifests
                        .contains_key(&manifest.resource)
                {
                    return;
                }
                let incoming_meta = ManifestAssemblyMeta {
                    revision: manifest.revision,
                    total_chunks: manifest.total_chunks,
                    blake3_root: manifest.blake3_root,
                };
                if manifest.chunk_index == 0 {
                    // Reject stale downgrades to an older manifest revision for the same resource.
                    if let Some(prev) = self.manifest_meta.get(&manifest.resource)
                        && manifest.revision < prev.revision
                    {
                        return;
                    }
                    self.manifest_meta
                        .insert(manifest.resource.clone(), incoming_meta);
                    let entry = self
                        .authenticated_manifests
                        .entry(manifest.resource)
                        .or_default();
                    entry.clear();
                    for file in manifest.files {
                        if entry.len() < MAX_MANIFEST_FILES_PER_RESOURCE
                            || entry.contains_key(&file.path)
                        {
                            entry.insert(file.path, (file.blake3, file.size));
                        }
                    }
                } else {
                    // Continuation chunk MUST match chunk 0's (revision, total_chunks, blake3_root).
                    let Some(expected_meta) = self.manifest_meta.get(&manifest.resource) else {
                        return;
                    };
                    if *expected_meta != incoming_meta {
                        tracing::warn!(
                            resource = %manifest.resource,
                            chunk_index = manifest.chunk_index,
                            "dropping inconsistent ResourceManifest continuation chunk"
                        );
                        return;
                    }
                    let entry = self
                        .authenticated_manifests
                        .entry(manifest.resource)
                        .or_default();
                    for file in manifest.files {
                        if entry.len() < MAX_MANIFEST_FILES_PER_RESOURCE
                            || entry.contains_key(&file.path)
                        {
                            entry.insert(file.path, (file.blake3, file.size));
                        }
                    }
                }
            }
            ReliableMsg::ForceTeleport(tp) => {
                let payload = format!(
                    r#"{{"x":{:.3},"y":{:.3},"z":{:.3},"heading":{:.4}}}"#,
                    tp.pos[0], tp.pos[1], tp.pos[2], tp.heading
                )
                .into_bytes();
                push_bounded_vec(&mut self.pending_force_teleports, tp, 64);
                // Read-only notification event; `pending_force_teleports` is the single
                // authoritative warp trigger (do NOT emit `"admin:tp"` command event).
                events.push(ClientEvent::NetEvent {
                    sender_id: PlayerId::SERVER,
                    name: "cta:teleported".to_owned(),
                    payload,
                });
            }
            ReliableMsg::Hello { .. }
            | ReliableMsg::Ping { .. }
            | ReliableMsg::WeaponFire(_)
            | ReliableMsg::CharacterCreate(_)
            | ReliableMsg::ShopAppearance(_) => {}
        }
    }

    fn send_packet(&mut self, pkt: &Packet) -> Result<(), TransportError> {
        encode_packet_into(pkt, &mut self.tx_buf)?;
        let HandshakeState::Established(cipher) = &mut self.handshake else {
            return Err(TransportError::NotConnected);
        };
        cipher.encrypt_into(&self.tx_buf, &mut self.wire_tx_buf)?;
        let (Some(socket), Some(addr)) = (&mut self.socket, self.server_addr) else {
            return Err(TransportError::NotConnected);
        };
        match socket.send_to(&self.wire_tx_buf, addr, Instant::now()) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(TransportError::Io(e)),
        }
    }

    fn send_wire_bytes(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        let (Some(socket), Some(addr)) = (&mut self.socket, self.server_addr) else {
            return Err(TransportError::NotConnected);
        };
        match socket.send_to(bytes, addr, Instant::now()) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(TransportError::Io(e)),
        }
    }

    fn promote_acked_snapshot_tick(&mut self, tick: u32) {
        if tick == 0 {
            return;
        }
        if self.last_rx_snapshot_tick == 0 {
            self.last_rx_snapshot_tick = tick;
            self.rx_tick_bits = 1;
            return;
        }
        let d = tick.wrapping_sub(self.last_rx_snapshot_tick) as i32;
        if d > 0 {
            self.rx_tick_bits = if d >= 64 { 0 } else { self.rx_tick_bits << d } | 1;
            self.last_rx_snapshot_tick = tick;
        } else if d > -64 {
            self.rx_tick_bits |= 1u64 << d.unsigned_abs();
        }
    }

    fn unwrap_server_time_ms(&mut self, wire_ms: u32, local_now_ms: u64) -> u64 {
        let unwrapped = match self.last_server_time_u32 {
            None => {
                self.last_server_time_u32 = Some(wire_ms);
                self.server_time_epoch_ms = 0;
                u64::from(wire_ms)
            }
            Some(prev) => {
                let diff = wire_ms.wrapping_sub(prev) as i32;
                if diff > 0 {
                    if wire_ms < prev {
                        self.server_time_epoch_ms =
                            self.server_time_epoch_ms.saturating_add(1u64 << 32);
                    }
                    self.last_server_time_u32 = Some(wire_ms);
                    self.server_time_epoch_ms + u64::from(wire_ms)
                } else if wire_ms > prev && self.server_time_epoch_ms >= (1u64 << 32) {
                    // Reordered packet just before a 32-bit epoch rollover.
                    (self.server_time_epoch_ms - (1u64 << 32)) + u64::from(wire_ms)
                } else {
                    self.server_time_epoch_ms + u64::from(wire_ms)
                }
            }
        };
        self.latest_server_time_ms = Some(
            self.latest_server_time_ms
                .map_or(unwrapped, |prev| prev.max(unwrapped)),
        );
        let local_i64 = i64::try_from(local_now_ms).unwrap_or(i64::MAX);
        let server_i64 = i64::try_from(unwrapped).unwrap_or(i64::MAX);
        let sample_offset = local_i64
            .saturating_sub(server_i64)
            .clamp(-MAX_CLOCK_OFFSET_MS, MAX_CLOCK_OFFSET_MS);
        self.server_time_offset_ms = Some(match self.server_time_offset_ms {
            None => sample_offset,
            Some(prev) if sample_offset.abs_diff(prev) > 2000 => sample_offset,
            Some(prev) => prev.saturating_add(sample_offset.saturating_sub(prev) / 8),
        });
        unwrapped
    }

    fn tofu_endpoint_key(&self) -> String {
        if self.server_endpoint_label.is_empty() {
            self.server_addr
                .map(|a| a.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        } else {
            normalize_server_endpoint(&self.server_endpoint_label).to_ascii_lowercase()
        }
    }

    fn reset_disconnected(&mut self, error: Option<String>) {
        self.socket = None;
        self.server_addr = None;
        self.status = ConnectionStatus::Disconnected;
        self.local_player_id = None;
        self.server_info = ServerInfo::default();
        self.authenticated_server_ed_pub = None;
        self.pinned_server_ed_pub = None;
        self.server_endpoint_label.clear();
        self.handshake = HandshakeState::Idle;
        self.reliable.reset();
        self.remote_players.clear();
        self.recently_left.clear();
        self.state_bags.clear();
        self.pending_bag_deltas.clear();
        self.vehicles.clear();
        self.vehicle_last_seen.clear();
        self.doors.clear();
        self.world_env = WorldEnvState::default();
        self.character = None;
        self.character_locked = false;
        self.pending_world_events.clear();
        self.pending_voice_frames.clear();
        self.authenticated_manifests.clear();
        self.manifest_meta.clear();
        self.pending_force_teleports.clear();
        self.last_rx_snapshot_tick = 0;
        self.rx_tick_bits = 0;
        self.last_rx_vehicle_tick = 0;
        self.last_rx_unreliable_seq = 0;
        self.pending_snapshot_tick = None;
        self.pending_snapshot_seen.clear();
        self.pending_snapshot_had_gap = false;
        self.last_server_time_u32 = None;
        self.server_time_epoch_ms = 0;
        self.latest_server_time_ms = None;
        self.server_time_offset_ms = None;
        self.rtt_ms = 0;
        self.rx_window_packets = 0;
        self.rx_packets_per_sec = 0;
        self.last_error = error;
    }

    fn record_rtt_ms(&mut self, sample_ms: u32) {
        if self.rtt_ms == 0 {
            self.rtt_ms = sample_ms;
        } else {
            self.rtt_ms = (self.rtt_ms.saturating_mul(3).saturating_add(sample_ms)) / 4;
        }
    }

    fn elapsed_ms_u64(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started_at).as_millis() as u64
    }

    fn elapsed_ms_u32(&self, now: Instant) -> u32 {
        self.elapsed_ms_u64(now) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PacketHeader, header_flags};

    #[test]
    fn rx_tick_bits_shift_and_set_on_promote() {
        let mut c = ClientTransport::new();
        c.promote_acked_snapshot_tick(100);
        assert_eq!((c.last_rx_snapshot_tick, c.rx_tick_bits), (100, 1));
        c.promote_acked_snapshot_tick(103);
        assert_eq!(c.rx_tick_bits, 0b1001);
        c.promote_acked_snapshot_tick(101);
        assert_eq!(c.rx_tick_bits, 0b1101);
        c.promote_acked_snapshot_tick(103 - 64);
        assert_eq!(c.rx_tick_bits, 0b1101, "tick outside 64 window is ignored");
        c.promote_acked_snapshot_tick(103 + 64);
        assert_eq!((c.last_rx_snapshot_tick, c.rx_tick_bits), (167, 1));
    }

    fn connected_client_with_peers(peers: &[u16]) -> ClientTransport {
        let mut client = ClientTransport::new();
        let now = Instant::now();
        let mut events = Vec::new();
        let existing_players = peers
            .iter()
            .map(|&id| PeerInfo {
                player_id: PlayerId(id),
                nickname: format!("Peer-{id}"),
                ped_model: 0x1234,
            })
            .collect();
        client.handle_reliable(
            ReliableMsg::Welcome {
                player_id: PlayerId(1),
                server_info: ServerInfo::default(),
                existing_players,
            },
            now,
            100,
            &mut events,
        );
        client
    }

    fn make_state(id: u16, seq: u32, x: f32) -> PlayerState {
        PlayerState {
            player_id: PlayerId(id),
            seq,
            tick_ms: 1000 + seq * 40,
            pos: [x, 0.0, 10.0],
            heading: 0.0,
            vel: [0.0, 0.0, 0.0],
            ped_model: 0x1234,
            weapon_hash: 0,
            flags: 0,
            veh_net_id: NetEntityId::NONE,
            veh_model: 0,
            veh_pos: [0.0; 3],
            veh_heading: 0.0,
            seat_idx: -1,
        }
    }

    #[test]
    fn p0_10_late_snapshot_after_player_leave_does_not_resurrect_ghost() {
        let mut client = connected_client_with_peers(&[2, 3]);
        let now = Instant::now();
        let mut events = Vec::new();

        // Player 2 leaves cleanly.
        client.handle_reliable(
            ReliableMsg::PlayerLeave {
                player_id: PlayerId(2),
                reason: "quit".to_owned(),
            },
            now,
            200,
            &mut events,
        );
        assert!(client.remote_player(PlayerId(2)).is_none());

        // Late unreliable snapshot still carrying Player 2 and an unknown Player 99 must NOT resurrect/insert them.
        let pkt = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::UNRELIABLE,
                seq: 1,
                ack: 0,
                ack_bits: 0,
            },
            payload: PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick: 10,
                server_time_ms: 400,
                states: vec![
                    make_state(2, 1, 5.0),
                    make_state(99, 1, 5.0),
                    make_state(3, 1, 8.0),
                ],
            }),
        };
        client.handle_packet(pkt, now, 210, &mut events);
        assert!(client.remote_player(PlayerId(2)).is_none());
        assert!(client.remote_player(PlayerId(99)).is_none());
        assert!(client.remote_player(PlayerId(3)).is_some());

        // If Player 2 later joins again via reliable PlayerJoin, snapshots resume normally.
        client.handle_reliable(
            ReliableMsg::PlayerJoin {
                player: PeerInfo {
                    player_id: PlayerId(2),
                    nickname: "Peer-2-Rejoined".to_owned(),
                    ped_model: 0x5678,
                },
            },
            now,
            300,
            &mut events,
        );
        let pkt2 = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::UNRELIABLE,
                seq: 2,
                ack: 0,
                ack_bits: 0,
            },
            payload: PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick: 11,
                server_time_ms: 440,
                states: vec![make_state(2, 2, 12.0)],
            }),
        };
        client.handle_packet(pkt2, now, 310, &mut events);
        assert_eq!(
            client
                .remote_player(PlayerId(2))
                .and_then(|rp| rp.latest_state())
                .map(|s| s.pos[0]),
            Some(12.0)
        );
    }

    #[test]
    fn p0_11_chunked_snapshot_packet2_drop_does_not_prematurely_ack_tick() {
        // 30 remote peers split across 2 packets per tick (15 + 15).
        let peers: Vec<u16> = (2..=31).collect();
        let mut client = connected_client_with_peers(&peers);
        let now = Instant::now();
        let mut events = Vec::new();

        // Tick 1 arrives complete in 2 chunks (seq 1, 2) -> ACK advances to 1.
        let p1_a = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::UNRELIABLE,
                seq: 1,
                ack: 0,
                ack_bits: 0,
            },
            payload: PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick: 1,
                server_time_ms: 40,
                states: (2..=16).map(|id| make_state(id, 1, 1.0)).collect(),
            }),
        };
        let p1_b = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::UNRELIABLE,
                seq: 2,
                ack: 0,
                ack_bits: 0,
            },
            payload: PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick: 1,
                server_time_ms: 40,
                states: (17..=31).map(|id| make_state(id, 1, 1.0)).collect(),
            }),
        };
        client.handle_packet(p1_a, now, 100, &mut events);
        assert_eq!(
            client.last_rx_snapshot_tick(),
            0,
            "chunk 1 of 2 must NOT prematurely advance last_rx_snapshot_tick"
        );
        client.handle_packet(p1_b, now, 100, &mut events);
        assert_eq!(client.last_rx_snapshot_tick(), 1);

        // Tick 2: chunk 1 (seq 3) arrives, chunk 2 (seq 4) is DROPPED, then Tick 3 chunk 1 (seq 5) arrives.
        let p2_a = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::UNRELIABLE,
                seq: 3,
                ack: 0,
                ack_bits: 0,
            },
            payload: PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick: 2,
                server_time_ms: 80,
                states: (2..=16).map(|id| make_state(id, 2, 2.0)).collect(),
            }),
        };
        let p3_a = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::UNRELIABLE,
                seq: 5, // gap: seq 4 (tick 2 chunk 2) was lost!
                ack: 0,
                ack_bits: 0,
            },
            payload: PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                server_tick: 3,
                server_time_ms: 120,
                states: (2..=16).map(|id| make_state(id, 3, 3.0)).collect(),
            }),
        };
        client.handle_packet(p2_a, now, 140, &mut events);
        assert_eq!(client.last_rx_snapshot_tick(), 1);
        client.handle_packet(p3_a, now, 180, &mut events);
        assert_eq!(
            client.last_rx_snapshot_tick(),
            1,
            "tick 2 with dropped chunk 2 must NOT be promoted on seq gap"
        );
    }

    #[test]
    fn p0_08_vehicle_snapshot_ordering_cap_and_player_leave_seat_cleanup() {
        let mut client = connected_client_with_peers(&[2]);
        let now = Instant::now();
        let mut events = Vec::new();

        let mk_veh = |id: u32, x: f32| VehicleState {
            net_id: NetEntityId(id),
            owner: PlayerId(2),
            model: 0xabcd,
            pos: [x, 0.0, 5.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [0.0; 3],
            ang_vel: [0.0; 3],
            steer_angle: 0.0,
            flags: 0,
            seat_occupants: vec![(0, PlayerId(2)), (1, PlayerId(1))],
        };

        // Tick 20 arrives first.
        client.handle_packet(
            Packet {
                header: PacketHeader {
                    version: PROTOCOL_VERSION,
                    flags: header_flags::UNRELIABLE,
                    seq: 1,
                    ack: 0,
                    ack_bits: 0,
                },
                payload: PacketPayload::Unreliable(UnreliableMsg::VehicleSnapshot {
                    server_tick: 20,
                    vehicles: vec![mk_veh(10, 50.0)],
                }),
            },
            now,
            100,
            &mut events,
        );
        assert_eq!(client.vehicles()[&NetEntityId(10)].pos[0], 50.0);

        // Out-of-order older tick 15 must be rejected!
        client.handle_packet(
            Packet {
                header: PacketHeader {
                    version: PROTOCOL_VERSION,
                    flags: header_flags::UNRELIABLE,
                    seq: 2,
                    ack: 0,
                    ack_bits: 0,
                },
                payload: PacketPayload::Unreliable(UnreliableMsg::VehicleSnapshot {
                    server_tick: 15,
                    vehicles: vec![mk_veh(10, 1.0)],
                }),
            },
            now,
            110,
            &mut events,
        );
        assert_eq!(client.vehicles()[&NetEntityId(10)].pos[0], 50.0);

        // PlayerLeave scrubs player 2 from vehicle seat_occupants and clears ownership.
        client.handle_reliable(
            ReliableMsg::PlayerLeave {
                player_id: PlayerId(2),
                reason: "left".to_owned(),
            },
            now,
            120,
            &mut events,
        );
        let veh = &client.vehicles()[&NetEntityId(10)];
        assert_eq!(veh.owner, PlayerId::NONE);
        assert_eq!(veh.seat_occupants, vec![(1, PlayerId(1))]);
    }

    #[test]
    fn p1_06_and_p2_02_reset_disconnected_clears_all_session_fields_and_force_teleport_event() {
        let mut client = connected_client_with_peers(&[2]);
        let now = Instant::now();
        let mut events = Vec::new();

        client.authenticated_server_ed_pub = Some([0x11; 32]);
        client.pinned_server_ed_pub = Some([0x22; 32]);
        client.server_endpoint_label = "server-a.example:30120".to_owned();
        client
            .authenticated_manifests
            .entry("freeroam".to_owned())
            .or_default()
            .insert("client.lua".to_owned(), ([0x33; 32], 128));

        // P2-02: ForceTeleport pushes pending_force_teleports and emits read-only "cta:teleported" (NOT "admin:tp").
        client.handle_reliable(
            ReliableMsg::ForceTeleport(ForceTeleport {
                pos: [100.0, 200.0, 30.0],
                heading: 1.5,
                reason: "test".to_owned(),
            }),
            now,
            150,
            &mut events,
        );
        assert_eq!(client.pending_force_teleports.len(), 1);
        assert!(events.iter().any(|ev| matches!(
            ev,
            ClientEvent::NetEvent { name, .. } if name == "cta:teleported"
        )));
        assert!(!events.iter().any(|ev| matches!(
            ev,
            ClientEvent::NetEvent { name, .. } if name == "admin:tp"
        )));

        // P1-06: disconnect() / reset_disconnected() clears all 5 previously leaked fields.
        client.disconnect("switch server");
        assert!(client.authenticated_manifests().is_empty());
        assert!(client.drain_force_teleports().is_empty());
        assert!(client.server_ed_pub().is_none());
        assert!(client.pinned_server_ed_pub.is_none());
        assert!(client.server_endpoint_label.is_empty());
        assert!(client.latest_server_time_ms().is_none());
    }

    #[test]
    fn unverified_server_challenge_does_not_persist_tofu_pin() {
        let now = Instant::now();
        let tofu_path = std::env::temp_dir().join(format!(
            "cta_sec09_tofu_{}_{}.json",
            std::process::id(),
            now.elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&tofu_path);

        let mut client = ClientTransport::new();
        client.set_identity(PlayerIdentity::generate().unwrap());
        client.set_known_servers_path(&tofu_path);
        client.server_endpoint_label = "example.org:30120".to_owned();
        let client_random = [0x42u8; 8];
        let (eph_secret, eph_pub) = generate_x25519_keypair().unwrap();
        let hello_packet = encode_client_hello(client_random, eph_pub, [0x11; 32]);
        client.status = ConnectionStatus::Connecting;
        client.handshake = HandshakeState::SentHello {
            client_random,
            eph_secret,
            eph_pub,
            hello_packet,
            last_sent: now,
        };

        // 1. Unauthenticated HandshakeReject during SentHello MUST be ignored (no disconnect).
        let spoof_reject = crate::crypto::encode_handshake_reject(client_random, "spoofed");
        let mut events = Vec::new();
        client.handle_wire_datagram(&spoof_reject, now, 100, &mut events);
        assert_eq!(client.status(), ConnectionStatus::Connecting);
        assert!(events.is_empty());

        // 2. Unsigned ServerChallenge advances to SentAuth, but MUST NOT persist TOFU pin or
        //    expose `authenticated_server_ed_pub` before ServerHello signature verification!
        let attacker_ed = [0x99u8; 32];
        let challenge = crate::crypto::encode_server_challenge(
            client_random,
            1,
            [0x55; 32],
            [0x77; 32],
            attacker_ed,
        );
        client.handle_wire_datagram(&challenge, now, 110, &mut events);
        assert!(
            client.server_ed_pub().is_none(),
            "authenticated_server_ed_pub must stay None until ServerHello verifies"
        );
        assert!(
            !tofu_path.exists(),
            "known_servers.json must NOT be created from unverified ServerChallenge"
        );
        let _ = std::fs::remove_file(&tofu_path);
    }

    #[test]
    fn extreme_server_timestamp_does_not_overflow_clock_offset() {
        let mut client = ClientTransport::new();
        // Force extreme epoch + local time values that would previously panic on `prev * 7 + sample`.
        client.server_time_offset_ms = Some(i64::MAX / 2);
        let _ = client.unwrap_server_time_ms(u32::MAX, u64::MAX);
        client.server_time_offset_ms = Some(i64::MIN / 2);
        let _ = client.unwrap_server_time_ms(0, 0);

        // Verify remote_players respects MAX_REMOTE_PLAYERS cap.
        let now = Instant::now();
        let mut events = Vec::new();
        client.local_player_id = Some(PlayerId(1));
        for pid in 2u16..=(MAX_REMOTE_PLAYERS as u16 + 50) {
            client.handle_reliable(
                ReliableMsg::PlayerJoin {
                    player: PeerInfo {
                        player_id: PlayerId(pid),
                        nickname: format!("p{pid}"),
                        ped_model: 0,
                    },
                },
                now,
                100,
                &mut events,
            );
        }
        assert_eq!(client.remote_players().len(), MAX_REMOTE_PLAYERS);

        // Verify ResourceManifest rejects inconsistent continuation chunks.
        client.handle_reliable(
            ReliableMsg::ResourceManifest(crate::types::ResourceManifestPacket {
                resource: "res_a".to_owned(),
                revision: 2,
                chunk_index: 0,
                total_chunks: 2,
                blake3_root: [0x11; 32],
                files: vec![crate::types::ResourceManifestFile {
                    path: "a.lua".to_owned(),
                    blake3: [0xAA; 32],
                    size: 10,
                }],
            }),
            now,
            110,
            &mut events,
        );
        // Mismatched blake3_root on chunk 1 -> dropped!
        client.handle_reliable(
            ReliableMsg::ResourceManifest(crate::types::ResourceManifestPacket {
                resource: "res_a".to_owned(),
                revision: 2,
                chunk_index: 1,
                total_chunks: 2,
                blake3_root: [0x22; 32],
                files: vec![crate::types::ResourceManifestFile {
                    path: "evil.lua".to_owned(),
                    blake3: [0xBB; 32],
                    size: 10,
                }],
            }),
            now,
            120,
            &mut events,
        );
        let files = client.authenticated_manifests().get("res_a").unwrap();
        assert!(files.contains_key("a.lua"));
        assert!(!files.contains_key("evil.lua"));
    }

    #[test]
    fn normalize_server_endpoint_appends_default_port_and_unifies_tofu_keys() {
        assert_eq!(
            normalize_server_endpoint("play.americasm.tech"),
            format!("play.americasm.tech:{DEFAULT_PORT}")
        );
        assert_eq!(
            normalize_server_endpoint("136.148.214.244"),
            format!("136.148.214.244:{DEFAULT_PORT}")
        );
        assert_eq!(
            normalize_server_endpoint("play.americasm.tech:30125"),
            "play.americasm.tech:30125"
        );
        assert_eq!(
            normalize_server_endpoint("americasm://play.americasm.tech"),
            format!("play.americasm.tech:{DEFAULT_PORT}")
        );
        assert_eq!(
            normalize_server_endpoint("  AMERICASM://play.americasm.tech/  "),
            format!("play.americasm.tech:{DEFAULT_PORT}")
        );
        assert_eq!(
            normalize_server_endpoint("cta://136.148.214.244/"),
            format!("136.148.214.244:{DEFAULT_PORT}")
        );
        assert_eq!(
            normalize_server_endpoint("udp://play.americasm.tech:30125/"),
            "play.americasm.tech:30125"
        );
        assert_eq!(
            normalize_server_endpoint("[::1]"),
            format!("[::1]:{DEFAULT_PORT}")
        );
        assert_eq!(normalize_server_endpoint("[::1]:30125"), "[::1]:30125");
        assert_eq!(
            normalize_server_endpoint("::1"),
            format!("[::1]:{DEFAULT_PORT}")
        );
        assert_eq!(normalize_server_endpoint("   "), "");
        assert_eq!(normalize_server_endpoint("americasm://"), "");

        // TOFU endpoint key must match identically across bare host, scheme URL, and explicit default port.
        let mut c1 = ClientTransport::new();
        c1.server_endpoint_label = "play.americasm.tech".to_owned();
        let mut c2 = ClientTransport::new();
        c2.server_endpoint_label = "AMERICASM://PLAY.AMERICASM.TECH/".to_owned();
        let mut c3 = ClientTransport::new();
        c3.server_endpoint_label = format!("play.americasm.tech:{DEFAULT_PORT}");
        assert_eq!(
            c1.tofu_endpoint_key(),
            format!("play.americasm.tech:{DEFAULT_PORT}")
        );
        assert_eq!(c1.tofu_endpoint_key(), c2.tofu_endpoint_key());
        assert_eq!(c1.tofu_endpoint_key(), c3.tofu_endpoint_key());

        // Real socket resolution via connect() accepts bare IPv4 without explicit port.
        let mut live = ClientTransport::new();
        live.connect("127.0.0.1", "BareIp", 0)
            .expect("bare IPv4 should resolve with DEFAULT_PORT");
        assert_eq!(
            live.server_addr,
            Some(SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)))
        );
        assert_eq!(
            live.tofu_endpoint_key(),
            format!("127.0.0.1:{DEFAULT_PORT}")
        );
        live.disconnect("test cleanup");
    }
}

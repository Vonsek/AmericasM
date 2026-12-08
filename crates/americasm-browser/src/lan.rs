//! Non-blocking LAN UDP discovery scanner (`CTA_LAN_PING` / LMP2 Discover broadcast) with RTT measurement.

use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::Instant;

use americasm_proto::{
    DEFAULT_PORT, Lmp2Frame, ServerProfile, encode_discover_request, generate_random_8,
    parse_lmp2_frame,
};

use crate::BrowserError;

/// Default UDP port probed during LAN broadcast discovery.
pub const CTA_LAN_PING_PORT: u16 = DEFAULT_PORT;

/// Hard cap on distinct LAN servers stored per scan (prevents UDP flood memory DoS).
pub const MAX_LAN_SERVERS: usize = 128;

/// LAN server discovered by [`LanScanner`] with measured UDP round-trip time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanDiscoveryEntry {
    pub addr: SocketAddr,
    pub profile: ServerProfile,
    pub players: u16,
    pub max_players: u16,
    pub name: String,
    pub rtt_ms: u32,
}

/// Non-blocking incremental LAN scanner suitable for per-frame polling inside the client UI.
pub struct LanScanner {
    socket: Option<UdpSocket>,
    nonce: [u8; 8],
    scan_started: Option<Instant>,
    discovered: BTreeMap<SocketAddr, LanDiscoveryEntry>,
}

impl Default for LanScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl LanScanner {
    pub fn new() -> Self {
        Self {
            socket: None,
            nonce: [0u8; 8],
            scan_started: None,
            discovered: BTreeMap::new(),
        }
    }

    /// Starts (or restarts) a non-blocking LAN discovery scan targeting `target` (e.g.
    /// `255.255.255.255:30120` or a specific test server `127.0.0.1:<port>`).
    pub fn start_scan(&mut self, target: SocketAddr) -> Result<(), BrowserError> {
        let bind_addr = if target.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let sock = UdpSocket::bind(bind_addr)?;
        sock.set_nonblocking(true)?;
        if target.is_ipv4() {
            let _ = sock.set_broadcast(true);
        }
        let nonce = generate_random_8().unwrap_or([0x43, 0x54, 0x41, 0x50, 0x49, 0x4e, 0x47, 1]);
        let probe = encode_discover_request(nonce);
        sock.send_to(&probe, target)?;

        self.socket = Some(sock);
        self.nonce = nonce;
        self.scan_started = Some(Instant::now());
        self.discovered.clear();
        Ok(())
    }

    /// Non-blocking poll draining all LAN discovery responses received since the last call.
    pub fn poll(&mut self) -> Vec<LanDiscoveryEntry> {
        let Some(sock) = &self.socket else {
            return Vec::new();
        };
        let started = self.scan_started.unwrap_or_else(Instant::now);
        let mut buf = [0u8; 512];
        let mut newly_found = Vec::new();

        for _ in 0..64 {
            match sock.recv_from(&mut buf) {
                Ok((len, src)) => {
                    if let Ok(Lmp2Frame::DiscoverResponse {
                        nonce,
                        profile,
                        players,
                        max_players,
                        name,
                    }) = parse_lmp2_frame(&buf[..len])
                        && nonce == self.nonce
                    {
                        let rtt_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                        let entry = LanDiscoveryEntry {
                            addr: src,
                            profile,
                            players,
                            max_players,
                            name,
                            rtt_ms,
                        };
                        if insert_lan_entry(&mut self.discovered, src, entry.clone()) {
                            newly_found.push(entry);
                        }
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        newly_found
    }

    /// Inserts or updates a discovered LAN server while strictly enforcing [`MAX_LAN_SERVERS`].
    /// Returns `false` if a brand-new source exceeds the cap and was dropped.
    pub fn insert_entry(&mut self, src: SocketAddr, entry: LanDiscoveryEntry) -> bool {
        insert_lan_entry(&mut self.discovered, src, entry)
    }

    /// Returns all servers discovered during the active scan.
    pub fn entries(&self) -> Vec<LanDiscoveryEntry> {
        self.discovered.values().cloned().collect()
    }
}

fn insert_lan_entry(
    discovered: &mut BTreeMap<SocketAddr, LanDiscoveryEntry>,
    src: SocketAddr,
    entry: LanDiscoveryEntry,
) -> bool {
    if !discovered.contains_key(&src) && discovered.len() >= MAX_LAN_SERVERS {
        return false;
    }
    discovered.insert(src, entry);
    true
}

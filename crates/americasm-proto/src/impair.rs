//! Deterministic WAN network impairment simulator for UDP transport testing & soak gates.
//!
//! Configurable programmatically via [`NetImpairmentConfig`] or via the `CTA_NET_IMPAIR`
//! environment variable (e.g. `CTA_NET_IMPAIR="loss=3,rtt=100,jitter=20,reorder=5,dup=1,mtu=1280,seed=42"`).
//! Supports packet loss, one-way latency (`rtt / 2`) + `±jitter`, out-of-order delivery,
//! packet duplication, strict MTU enforcement (`1280` B default), and mid-session NAT IP:port
//! rebinding simulation via [`WanImpairmentProxy`].

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// Default simulated WAN MTU cap (IPv6 minimum link MTU).
pub const DEFAULT_IMPAIR_MTU: usize = 1280;

/// Configuration for simulated WAN packet impairment.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct NetImpairmentConfig {
    /// Percentage of datagrams dropped per direction (`0.0..=100.0`, e.g. `3.0` = 3%).
    pub loss_pct: f32,
    /// Total round-trip latency in milliseconds (`one_way = rtt_ms / 2`).
    pub rtt_ms: u32,
    /// Symmetric one-way latency jitter in milliseconds (`±jitter_ms`).
    pub jitter_ms: u32,
    /// Additional explicit reorder burst probability (`0.0..=100.0`).
    pub reorder_pct: f32,
    /// Percentage of datagrams duplicated with a slight delay (`0.0..=100.0`).
    pub duplicate_pct: f32,
    /// Maximum wire datagram size in bytes; larger datagrams are dropped (`0` = unlimited).
    pub mtu_bytes: usize,
    /// Deterministic PRNG seed for reproducible chaos runs.
    pub seed: u64,
}

impl Default for NetImpairmentConfig {
    fn default() -> Self {
        Self {
            loss_pct: 0.0,
            rtt_ms: 0,
            jitter_ms: 0,
            reorder_pct: 0.0,
            duplicate_pct: 0.0,
            mtu_bytes: DEFAULT_IMPAIR_MTU,
            seed: 0x4354_415F_5741_4E31,
        }
    }
}

impl NetImpairmentConfig {
    /// Parses a comma-separated spec such as `"loss=3,rtt=100,jitter=20,reorder=5,dup=1,mtu=1280,seed=42"`.
    pub fn parse_spec(spec: &str) -> Option<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") {
            return None;
        }
        let mut cfg = Self::default();
        let mut any = false;
        for part in trimmed.split(',') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "loss" | "loss_pct" => {
                    if let Ok(f) = val.parse::<f32>()
                        && f.is_finite()
                    {
                        cfg.loss_pct = f.clamp(0.0, 100.0);
                        any = true;
                    }
                }
                "rtt" | "rtt_ms" => {
                    if let Ok(ms) = val.parse::<u32>() {
                        cfg.rtt_ms = ms.min(10_000);
                        any = true;
                    }
                }
                "jitter" | "jitter_ms" => {
                    if let Ok(ms) = val.parse::<u32>() {
                        cfg.jitter_ms = ms.min(5_000);
                        any = true;
                    }
                }
                "reorder" | "reorder_pct" => {
                    if let Ok(f) = val.parse::<f32>()
                        && f.is_finite()
                    {
                        cfg.reorder_pct = f.clamp(0.0, 100.0);
                        any = true;
                    }
                }
                "dup" | "duplicate" | "duplicate_pct" => {
                    if let Ok(f) = val.parse::<f32>()
                        && f.is_finite()
                    {
                        cfg.duplicate_pct = f.clamp(0.0, 100.0);
                        any = true;
                    }
                }
                "mtu" | "mtu_bytes" => {
                    if let Ok(m) = val.parse::<usize>() {
                        cfg.mtu_bytes = m;
                        any = true;
                    }
                }
                "seed" => {
                    if let Ok(s) = val.parse::<u64>() {
                        cfg.seed = if s == 0 { 1 } else { s };
                        any = true;
                    }
                }
                _ => {}
            }
        }
        any.then_some(cfg)
    }

    /// Reads [`NetImpairmentConfig`] from the `CTA_NET_IMPAIR` environment variable, if set.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("AMERICASM_NET_IMPAIR")
            .or_else(|_| std::env::var("CTA_NET_IMPAIR"))
            .ok()?;
        Self::parse_spec(&raw)
    }

    /// Returns true if any impairment (loss, delay, jitter, reorder, duplication, or MTU cap) is active.
    pub fn is_active(&self) -> bool {
        self.loss_pct > 0.0
            || self.rtt_ms > 0
            || self.jitter_ms > 0
            || self.reorder_pct > 0.0
            || self.duplicate_pct > 0.0
            || self.mtu_bytes > 0
    }
}

/// Telemetry counters collected by [`ImpairedUdpSocket`] and [`WanImpairmentProxy`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ImpairmentStats {
    pub tx_delivered: u64,
    pub tx_dropped: u64,
    pub tx_duplicated: u64,
    pub tx_reordered: u64,
    pub tx_mtu_dropped: u64,
    pub rx_delivered: u64,
    pub rx_dropped: u64,
    pub rx_duplicated: u64,
    pub rx_reordered: u64,
    pub rx_mtu_dropped: u64,
}

#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[inline]
    fn chance_pct(&mut self, pct: f32) -> bool {
        if pct <= 0.0 {
            return false;
        }
        if pct >= 100.0 {
            return true;
        }
        let threshold = ((pct as f64) * 100.0).round() as u64;
        (self.next_u64() % 10_000) < threshold
    }

    #[inline]
    fn sample_delay_ms(&mut self, cfg: &NetImpairmentConfig) -> u64 {
        let base = u64::from(cfg.rtt_ms / 2);
        let jitter = u64::from(cfg.jitter_ms);
        let mut delay = if jitter == 0 {
            base
        } else {
            let span = jitter.saturating_mul(2).saturating_add(1);
            let offset = self.next_u64() % span;
            base.saturating_add(offset).saturating_sub(jitter)
        };
        if self.chance_pct(cfg.reorder_pct) {
            delay = delay.saturating_add(15 + (self.next_u64() % 35));
        }
        delay
    }
}

struct QueuedPacket {
    deliver_at: Instant,
    addr: SocketAddr,
    data: Vec<u8>,
}

/// Non-blocking UDP socket wrapper injecting deterministic WAN impairment (loss, RTT/jitter,
/// reordering, duplication, and MTU enforcement) on outbound and inbound datagrams.
pub struct ImpairedUdpSocket {
    inner: UdpSocket,
    config: NetImpairmentConfig,
    rng: SplitMix64,
    tx_queue: Vec<QueuedPacket>,
    rx_queue: Vec<QueuedPacket>,
    last_tx_deliver: Option<Instant>,
    last_rx_deliver: Option<Instant>,
    stats: ImpairmentStats,
}

impl ImpairedUdpSocket {
    /// Wraps an existing non-blocking [`UdpSocket`] with the given [`NetImpairmentConfig`].
    pub fn new(inner: UdpSocket, config: NetImpairmentConfig) -> Self {
        Self {
            inner,
            config,
            rng: SplitMix64::new(config.seed),
            tx_queue: Vec::with_capacity(64),
            rx_queue: Vec::with_capacity(64),
            last_tx_deliver: None,
            last_rx_deliver: None,
            stats: ImpairmentStats::default(),
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    pub fn stats(&self) -> ImpairmentStats {
        self.stats
    }

    pub fn config(&self) -> NetImpairmentConfig {
        self.config
    }

    /// Replaces the underlying UDP socket (simulating a live mid-session NAT IP:port rebind!).
    pub fn rebind_socket(&mut self, new_socket: UdpSocket) {
        self.inner = new_socket;
    }

    /// Flushes any due outbound datagrams and ingests new OS socket datagrams into the RX delay queue.
    pub fn pump(&mut self, now: Instant) {
        self.flush_tx(now);
        self.ingest_rx(now);
    }

    /// Sends a datagram through the TX impairment pipeline (MTU, loss, delay/jitter, reorder, dup).
    pub fn send_to(&mut self, buf: &[u8], target: SocketAddr, now: Instant) -> io::Result<usize> {
        self.flush_tx(now);
        if self.config.mtu_bytes > 0 && buf.len() > self.config.mtu_bytes {
            self.stats.tx_mtu_dropped += 1;
            return Ok(buf.len());
        }
        if self.rng.chance_pct(self.config.loss_pct) {
            self.stats.tx_dropped += 1;
            return Ok(buf.len());
        }
        let delay_ms = self.rng.sample_delay_ms(&self.config);
        let dup = self.rng.chance_pct(self.config.duplicate_pct);
        if delay_ms == 0 && !dup && self.tx_queue.is_empty() {
            let n = self.inner.send_to(buf, target)?;
            self.stats.tx_delivered += 1;
            return Ok(n);
        }
        let deliver_at = now + Duration::from_millis(delay_ms);
        if let Some(prev) = self.last_tx_deliver
            && deliver_at < prev
        {
            self.stats.tx_reordered += 1;
        }
        self.last_tx_deliver = Some(deliver_at);
        if self.tx_queue.len() < 4096 {
            self.tx_queue.push(QueuedPacket {
                deliver_at,
                addr: target,
                data: buf.to_vec(),
            });
        }
        if dup && self.tx_queue.len() < 4096 {
            let dup_delay = delay_ms.saturating_add(5 + (self.rng.next_u64() % 20));
            self.stats.tx_duplicated += 1;
            self.tx_queue.push(QueuedPacket {
                deliver_at: now + Duration::from_millis(dup_delay),
                addr: target,
                data: buf.to_vec(),
            });
        }
        self.flush_tx(now);
        Ok(buf.len())
    }

    /// Receives the next due datagram after applying RX impairment (or `WouldBlock` if none ready).
    pub fn recv_from(&mut self, out: &mut [u8], now: Instant) -> io::Result<(usize, SocketAddr)> {
        self.flush_tx(now);
        self.ingest_rx(now);
        // Find the earliest due packet in `rx_queue`.
        let mut best_idx: Option<usize> = None;
        for (idx, pkt) in self.rx_queue.iter().enumerate() {
            if pkt.deliver_at <= now {
                match best_idx {
                    None => best_idx = Some(idx),
                    Some(prev) if pkt.deliver_at < self.rx_queue[prev].deliver_at => {
                        best_idx = Some(idx);
                    }
                    _ => {}
                }
            }
        }
        let Some(idx) = best_idx else {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        };
        let pkt = self.rx_queue.swap_remove(idx);
        let n = pkt.data.len().min(out.len());
        out[..n].copy_from_slice(&pkt.data[..n]);
        self.stats.rx_delivered += 1;
        Ok((n, pkt.addr))
    }

    fn flush_tx(&mut self, now: Instant) {
        let mut i = 0;
        while i < self.tx_queue.len() {
            if self.tx_queue[i].deliver_at <= now {
                let pkt = self.tx_queue.swap_remove(i);
                let _ = self.inner.send_to(&pkt.data, pkt.addr);
                self.stats.tx_delivered += 1;
            } else {
                i += 1;
            }
        }
    }

    fn ingest_rx(&mut self, now: Instant) {
        let mut scratch = [0u8; 2048];
        for _ in 0..256 {
            match self.inner.recv_from(&mut scratch) {
                Ok((len, src)) => {
                    if self.config.mtu_bytes > 0 && len > self.config.mtu_bytes {
                        self.stats.rx_mtu_dropped += 1;
                        continue;
                    }
                    if self.rng.chance_pct(self.config.loss_pct) {
                        self.stats.rx_dropped += 1;
                        continue;
                    }
                    let delay_ms = self.rng.sample_delay_ms(&self.config);
                    let deliver_at = now + Duration::from_millis(delay_ms);
                    if let Some(prev) = self.last_rx_deliver
                        && deliver_at < prev
                    {
                        self.stats.rx_reordered += 1;
                    }
                    self.last_rx_deliver = Some(deliver_at);
                    if self.rx_queue.len() < 4096 {
                        self.rx_queue.push(QueuedPacket {
                            deliver_at,
                            addr: src,
                            data: scratch[..len].to_vec(),
                        });
                    }
                    if self.rng.chance_pct(self.config.duplicate_pct) && self.rx_queue.len() < 4096
                    {
                        let dup_delay = delay_ms.saturating_add(5 + (self.rng.next_u64() % 20));
                        self.stats.rx_duplicated += 1;
                        self.rx_queue.push(QueuedPacket {
                            deliver_at: now + Duration::from_millis(dup_delay),
                            addr: src,
                            data: scratch[..len].to_vec(),
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProxyDir {
    C2S,
    S2C,
}

struct ProxyDatagram {
    deliver_at: Instant,
    dir: ProxyDir,
    client_idx: usize,
    data: Vec<u8>,
}

/// Multi-client in-process WAN impairment proxy supporting per-client upstream sockets
/// (distinct server-observed `SocketAddr`s) AND live mid-session NAT IP:port rebinding!
pub struct WanImpairmentProxy {
    server_addr: SocketAddr,
    config: NetImpairmentConfig,
    rng: SplitMix64,
    client_facing: Vec<UdpSocket>,
    server_facing: Vec<UdpSocket>,
    client_addrs: Vec<Option<SocketAddr>>,
    last_c2s_deliver: Vec<Option<Instant>>,
    last_s2c_deliver: Vec<Option<Instant>>,
    queue: Vec<ProxyDatagram>,
    stats: ImpairmentStats,
}

impl WanImpairmentProxy {
    pub fn new(
        num_clients: usize,
        server_addr: SocketAddr,
        config: NetImpairmentConfig,
    ) -> io::Result<Self> {
        let mut client_facing = Vec::with_capacity(num_clients);
        let mut server_facing = Vec::with_capacity(num_clients);
        for _ in 0..num_clients {
            let cf = UdpSocket::bind("127.0.0.1:0")?;
            cf.set_nonblocking(true)?;
            let sf = UdpSocket::bind("127.0.0.1:0")?;
            sf.set_nonblocking(true)?;
            client_facing.push(cf);
            server_facing.push(sf);
        }
        Ok(Self {
            server_addr,
            config,
            rng: SplitMix64::new(config.seed),
            client_facing,
            server_facing,
            client_addrs: vec![None; num_clients],
            last_c2s_deliver: vec![None; num_clients],
            last_s2c_deliver: vec![None; num_clients],
            queue: Vec::with_capacity(2048),
            stats: ImpairmentStats::default(),
        })
    }

    pub fn client_endpoint(&self, idx: usize) -> io::Result<String> {
        Ok(self.client_facing[idx].local_addr()?.to_string())
    }

    pub fn upstream_addr(&self, idx: usize) -> io::Result<SocketAddr> {
        self.server_facing[idx].local_addr()
    }

    pub fn stats(&self) -> ImpairmentStats {
        self.stats
    }

    /// Simulates a live mid-session NAT port/address rebind for `client_idx` by replacing
    /// its upstream server-facing UDP socket with a brand-new ephemeral port!
    pub fn rebind_client_nat(&mut self, client_idx: usize) -> io::Result<SocketAddr> {
        let fresh = UdpSocket::bind("127.0.0.1:0")?;
        fresh.set_nonblocking(true)?;
        let new_addr = fresh.local_addr()?;
        self.server_facing[client_idx] = fresh;
        Ok(new_addr)
    }

    pub fn pump(&mut self, now: Instant) {
        let mut buf = [0u8; 2048];
        for idx in 0..self.client_facing.len() {
            // Ingest C -> S
            loop {
                match self.client_facing[idx].recv_from(&mut buf) {
                    Ok((len, src)) => {
                        self.client_addrs[idx] = Some(src);
                        if self.config.mtu_bytes > 0 && len > self.config.mtu_bytes {
                            self.stats.tx_mtu_dropped += 1;
                            continue;
                        }
                        if self.rng.chance_pct(self.config.loss_pct) {
                            self.stats.tx_dropped += 1;
                            continue;
                        }
                        let delay_ms = self.rng.sample_delay_ms(&self.config);
                        let deliver_at = now + Duration::from_millis(delay_ms);
                        if let Some(prev) = self.last_c2s_deliver[idx]
                            && deliver_at < prev
                        {
                            self.stats.tx_reordered += 1;
                        }
                        self.last_c2s_deliver[idx] = Some(deliver_at);
                        self.queue.push(ProxyDatagram {
                            deliver_at,
                            dir: ProxyDir::C2S,
                            client_idx: idx,
                            data: buf[..len].to_vec(),
                        });
                        if self.rng.chance_pct(self.config.duplicate_pct) {
                            let dup_delay = delay_ms.saturating_add(5 + (self.rng.next_u64() % 20));
                            self.stats.tx_duplicated += 1;
                            self.queue.push(ProxyDatagram {
                                deliver_at: now + Duration::from_millis(dup_delay),
                                dir: ProxyDir::C2S,
                                client_idx: idx,
                                data: buf[..len].to_vec(),
                            });
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            // Ingest S -> C
            loop {
                match self.server_facing[idx].recv_from(&mut buf) {
                    Ok((len, _src)) => {
                        if self.config.mtu_bytes > 0 && len > self.config.mtu_bytes {
                            self.stats.rx_mtu_dropped += 1;
                            continue;
                        }
                        if self.rng.chance_pct(self.config.loss_pct) {
                            self.stats.rx_dropped += 1;
                            continue;
                        }
                        let delay_ms = self.rng.sample_delay_ms(&self.config);
                        let deliver_at = now + Duration::from_millis(delay_ms);
                        if let Some(prev) = self.last_s2c_deliver[idx]
                            && deliver_at < prev
                        {
                            self.stats.rx_reordered += 1;
                        }
                        self.last_s2c_deliver[idx] = Some(deliver_at);
                        self.queue.push(ProxyDatagram {
                            deliver_at,
                            dir: ProxyDir::S2C,
                            client_idx: idx,
                            data: buf[..len].to_vec(),
                        });
                        if self.rng.chance_pct(self.config.duplicate_pct) {
                            let dup_delay = delay_ms.saturating_add(5 + (self.rng.next_u64() % 20));
                            self.stats.rx_duplicated += 1;
                            self.queue.push(ProxyDatagram {
                                deliver_at: now + Duration::from_millis(dup_delay),
                                dir: ProxyDir::S2C,
                                client_idx: idx,
                                data: buf[..len].to_vec(),
                            });
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        let mut i = 0;
        while i < self.queue.len() {
            if self.queue[i].deliver_at <= now {
                let dgram = self.queue.swap_remove(i);
                match dgram.dir {
                    ProxyDir::C2S => {
                        let _ = self.server_facing[dgram.client_idx]
                            .send_to(&dgram.data, self.server_addr);
                        self.stats.tx_delivered += 1;
                    }
                    ProxyDir::S2C => {
                        if let Some(dst) = self.client_addrs[dgram.client_idx] {
                            let _ = self.client_facing[dgram.client_idx].send_to(&dgram.data, dst);
                            self.stats.rx_delivered += 1;
                        }
                    }
                }
            } else {
                i += 1;
            }
        }
    }
}

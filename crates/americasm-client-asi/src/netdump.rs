//! In-memory anonymized `AMPCAP01` client packet ring recorder for `F8 netdump [start|stop]`.
//!
//! Privacy & SP Isolation guarantees:
//! - Stores ONLY monotonic timestamps, tick numbers, anonymized `u16` slot IDs, direction/flag
//!   bytes, and bounded telemetry payloads — ZERO IP addresses, session tokens, or player PII.
//! - Binary-compatible with `tools/americasm-pcap` (`AMPCAP01`, version 1, 24-byte header).
//! - Always writes exclusively inside `<data-mp>\netdumps\capture-<ts>.ampcap` (never touches
//!   singleplayer `data\`).

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 8-byte binary magic matching `tools/americasm-pcap`.
pub const AMPCAP_MAGIC: [u8; 8] = *b"AMPCAP01";

/// Binary format version (`1`).
pub const AMPCAP_VERSION: u16 = 1;

/// Fixed file header size (`magic(8) + ver(2) + hz(2) + start_us(8) + count(4)`).
pub const AMPCAP_HEADER_SIZE: usize = 24;

/// Default ring capacity (~60 seconds at ~64 records/sec).
pub const DEFAULT_NETDUMP_CAPACITY: usize = 4096;

/// Hard per-record payload cap (`4096` bytes, matching `tools/americasm-pcap`).
pub const MAX_NETDUMP_RECORD_PAYLOAD: usize = 4096;

/// Subdirectory under `<data-mp>` where `.ampcap` files are written.
pub const NETDUMPS_SUBDIR: &str = "netdumps";

/// Direction of a captured record (matching `tools/americasm-pcap::PcapDirection`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum NetdumpDirection {
    ClientToServer = 0,
    ServerToClient = 1,
    Internal = 2,
}

/// Single anonymized `AMPCAP01` capture record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetdumpRecord {
    pub timestamp_us: u64,
    pub tick: u32,
    pub anon_slot_id: u16,
    pub direction: NetdumpDirection,
    pub flags: u8,
    pub payload: Vec<u8>,
}

/// Bounded in-memory anonymized `AMPCAP01` ring recorder toggled by `F8 netdump [start|stop]`.
pub struct ClientNetdumpRecorder {
    active: bool,
    capacity: usize,
    tick_rate_hz: u16,
    started_at: Option<Instant>,
    start_mono_us: u64,
    ring: VecDeque<NetdumpRecord>,
    total_recorded: u64,
    evicted: u64,
}

impl Default for ClientNetdumpRecorder {
    fn default() -> Self {
        Self::new(DEFAULT_NETDUMP_CAPACITY, 30)
    }
}

impl ClientNetdumpRecorder {
    pub fn new(capacity: usize, tick_rate_hz: u16) -> Self {
        Self {
            active: false,
            capacity: capacity.max(1),
            tick_rate_hz: tick_rate_hz.max(1),
            started_at: None,
            start_mono_us: 0,
            ring: VecDeque::with_capacity(capacity.min(4096)),
            total_recorded: 0,
            evicted: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    pub fn total_recorded(&self) -> u64 {
        self.total_recorded
    }

    /// Starts (or restarts) an in-memory anonymized capture session.
    pub fn start(&mut self, tick_rate_hz: u16) {
        self.ring.clear();
        self.total_recorded = 0;
        self.evicted = 0;
        self.tick_rate_hz = tick_rate_hz.max(1);
        self.started_at = Some(Instant::now());
        self.start_mono_us = 0;
        self.active = true;
    }

    /// Records one anonymized packet/telemetry sample when recording is active.
    pub fn record(
        &mut self,
        tick: u32,
        anon_slot_id: u16,
        direction: NetdumpDirection,
        flags: u8,
        payload: &[u8],
    ) {
        if !self.active {
            return;
        }
        let timestamp_us = self
            .started_at
            .map_or(0, |t| t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
        let bounded_len = payload.len().min(MAX_NETDUMP_RECORD_PAYLOAD);
        if self.ring.len() >= self.capacity {
            self.ring.pop_front();
            self.evicted = self.evicted.saturating_add(1);
        }
        self.ring.push_back(NetdumpRecord {
            timestamp_us,
            tick,
            anon_slot_id,
            direction,
            flags,
            payload: payload[..bounded_len].to_vec(),
        });
        self.total_recorded = self.total_recorded.saturating_add(1);
    }

    /// Encodes the current ring buffer into a binary `AMPCAP01` byte vector.
    pub fn encode_ampcap(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(AMPCAP_HEADER_SIZE + self.ring.len() * 48);
        out.extend_from_slice(&AMPCAP_MAGIC);
        out.extend_from_slice(&AMPCAP_VERSION.to_le_bytes());
        out.extend_from_slice(&self.tick_rate_hz.to_le_bytes());
        out.extend_from_slice(&self.start_mono_us.to_le_bytes());
        out.extend_from_slice(&(self.ring.len() as u32).to_le_bytes());
        for rec in &self.ring {
            let len = rec.payload.len().min(MAX_NETDUMP_RECORD_PAYLOAD);
            out.extend_from_slice(&rec.timestamp_us.to_le_bytes());
            out.extend_from_slice(&rec.tick.to_le_bytes());
            out.extend_from_slice(&rec.anon_slot_id.to_le_bytes());
            out.push(rec.direction as u8);
            out.push(rec.flags);
            out.extend_from_slice(&(len as u16).to_le_bytes());
            out.extend_from_slice(&rec.payload[..len]);
        }
        out
    }

    /// Stops recording and atomically writes `<data-mp>\netdumps\capture-<ts>.ampcap`.
    ///
    /// Returns `(written_path, record_count)`.
    pub fn stop_and_write(&mut self, data_mp_dir: &Path) -> io::Result<(PathBuf, usize)> {
        self.active = false;
        let dir = crate::sp_isolation::guard_mp_write_path_io(&data_mp_dir.join(NETDUMPS_SUBDIR))?;
        fs::create_dir_all(&dir)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = crate::sp_isolation::guard_mp_write_path_io(
            &dir.join(format!("capture-{ts}.ampcap")),
        )?;
        let bytes = self.encode_ampcap();
        let count = self.ring.len();
        let tmp = crate::sp_isolation::guard_mp_write_path_io(
            &dir.join(format!("capture-{ts}.ampcap.tmp")),
        )?;
        fs::write(&tmp, &bytes)?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp, &path)?;
        Ok((path, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netdump_writes_valid_anonymized_ampcap01_file() {
        let dir = std::env::temp_dir().join(format!(
            "americasm_netdump_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");

        let mut rec = ClientNetdumpRecorder::new(4, 30);
        assert!(!rec.is_active());
        rec.record(1, 7, NetdumpDirection::ClientToServer, 0, b"ignored");
        assert_eq!(rec.len(), 0);

        rec.start(30);
        assert!(rec.is_active());
        for tick in 1u32..=6 {
            rec.record(
                tick,
                (tick as u16) % 3,
                NetdumpDirection::ServerToClient,
                1,
                &tick.to_le_bytes(),
            );
        }
        // Bounded ring capacity evicts oldest 2 records.
        assert_eq!(rec.len(), 4);
        assert_eq!(rec.total_recorded(), 6);

        let (path, count) = rec.stop_and_write(&dir).expect("write ampcap");
        assert!(!rec.is_active());
        assert_eq!(count, 4);
        assert!(path.starts_with(dir.join(NETDUMPS_SUBDIR)));
        assert_eq!(path.extension().and_then(|s| s.to_str()), Some("ampcap"));

        let raw = fs::read(&path).expect("read ampcap");
        assert!(raw.len() >= AMPCAP_HEADER_SIZE);
        assert_eq!(&raw[0..8], b"AMPCAP01");
        assert_eq!(u16::from_le_bytes([raw[8], raw[9]]), 1);
        assert_eq!(u16::from_le_bytes([raw[10], raw[11]]), 30);
        assert_eq!(
            u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]),
            4
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

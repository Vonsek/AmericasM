//! Deterministic anonymized packet capture (`.ampcap`) ring-buffer recorder and offline
//! desync replay analyzer (Hermite position interpolation, quaternion SLERP, and
//! lag-compensation rewind verification).
//!
//! Privacy guarantee: `.ampcap` stores only monotonic timestamps, ticks, anonymized
//! `u16` slot IDs, direction/flag bytes, and opaque payloads — never IP addresses,
//! session tokens, or player PII.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;

use americasm_proto::{pack_quat_40, pack_vel_16, quat_angular_error_rad, unpack_quat_40, unpack_vel_16};
use thiserror::Error;

/// 8-byte binary magic header for `.ampcap` files.
pub const AMPCAP_MAGIC: [u8; 8] = *b"AMPCAP01";

/// Current `.ampcap` binary format version.
pub const AMPCAP_VERSION: u16 = 1;

/// Fixed `.ampcap` file header size in bytes (`magic(8) + ver(2) + hz(2) + start_us(8) + count(4)`).
pub const AMPCAP_HEADER_SIZE: usize = 24;

/// Maximum payload length per `.ampcap` record (prevents unbounded allocations on untrusted files).
pub const MAX_PCAP_RECORD_PAYLOAD: usize = 4096;

/// Maximum records allowed in a single `.ampcap` file.
pub const MAX_PCAP_RECORDS: usize = 1_000_000;

/// Maximum `.ampcap` file size read from disk (64 MiB), preventing OOM on untrusted inputs.
pub const MAX_PCAP_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Record flag bit indicating payload contains a compact `TransformSample` (29 bytes).
pub const PCAP_FLAG_TRANSFORM_SAMPLE: u8 = 1 << 0;

/// Errors returned by `.ampcap` encoding, decoding, or replay analysis.
#[derive(Debug, Error)]
pub enum PcapError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid .ampcap magic header")]
    BadMagic,
    #[error("unsupported .ampcap version {0}")]
    UnsupportedVersion(u16),
    #[error("invalid direction byte {0}")]
    InvalidDirection(u8),
    #[error("truncated .ampcap buffer (need {needed} bytes, have {remaining})")]
    Truncated { needed: usize, remaining: usize },
    #[error("record count {count} exceeds maximum {max}")]
    TooManyRecords { count: usize, max: usize },
    #[error("record payload length {len} exceeds maximum {max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error(".ampcap file size {len} bytes exceeds maximum {max} bytes")]
    FileTooLarge { len: u64, max: u64 },
    #[error("unexpected {0} trailing byte(s) in .ampcap file")]
    TrailingBytes(usize),
    #[error("non-finite float encountered during replay")]
    NonFiniteFloat,
}

/// Direction of a captured packet.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PcapDirection {
    ClientToServer = 0,
    ServerToClient = 1,
    Internal = 2,
}

impl PcapDirection {
    pub fn from_u8(v: u8) -> Result<Self, PcapError> {
        match v {
            0 => Ok(Self::ClientToServer),
            1 => Ok(Self::ServerToClient),
            2 => Ok(Self::Internal),
            other => Err(PcapError::InvalidDirection(other)),
        }
    }
}

/// Single anonymized packet capture record (zero IPs, tokens, or PII).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PcapRecord {
    /// Monotonic capture/arrival timestamp in microseconds.
    pub timestamp_us: u64,
    /// Server or simulation tick associated with this frame.
    pub tick: u32,
    /// Anonymized player/entity slot ID (`0` = server/broadcast).
    pub anon_slot_id: u16,
    /// Packet direction.
    pub direction: PcapDirection,
    /// Format/payload flags.
    pub flags: u8,
    /// Opaque wire or quantized telemetry payload.
    pub payload: Vec<u8>,
}

/// Complete deserialized `.ampcap` capture.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PcapFile {
    pub version: u16,
    pub tick_rate_hz: u16,
    pub start_mono_us: u64,
    pub records: Vec<PcapRecord>,
}

/// Fixed-capacity in-memory ring-buffer packet recorder.
#[derive(Clone, Debug)]
pub struct PcapRingRecorder {
    capacity: usize,
    tick_rate_hz: u16,
    start_mono_us: u64,
    ring: VecDeque<PcapRecord>,
    total_recorded: u64,
    evicted: u64,
}

impl PcapRingRecorder {
    /// Creates a new ring recorder holding at most `capacity` most recent records.
    pub fn new(capacity: usize, tick_rate_hz: u16) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            tick_rate_hz,
            start_mono_us: 0,
            ring: VecDeque::with_capacity(cap),
            total_recorded: 0,
            evicted: 0,
        }
    }

    /// Appends an anonymized packet record, evicting the oldest record if at capacity.
    pub fn record(
        &mut self,
        timestamp_us: u64,
        tick: u32,
        anon_slot_id: u16,
        direction: PcapDirection,
        flags: u8,
        payload: &[u8],
    ) {
        if self.total_recorded == 0 {
            self.start_mono_us = timestamp_us;
        }
        if self.ring.len() == self.capacity {
            self.ring.pop_front();
            self.evicted += 1;
        }
        let clipped = &payload[..payload.len().min(MAX_PCAP_RECORD_PAYLOAD)];
        self.ring.push_back(PcapRecord {
            timestamp_us,
            tick,
            anon_slot_id,
            direction,
            flags,
            payload: clipped.to_vec(),
        });
        self.total_recorded += 1;
    }

    /// Number of records currently buffered in the ring.
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// Returns `true` if no records are buffered.
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    /// Total records pushed over the lifetime of this recorder.
    pub fn total_recorded(&self) -> u64 {
        self.total_recorded
    }

    /// Number of oldest records evicted due to ring capacity.
    pub fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Clears buffered records while keeping capacity and tick rate.
    pub fn clear(&mut self) {
        self.ring.clear();
        self.total_recorded = 0;
        self.evicted = 0;
        self.start_mono_us = 0;
    }

    /// Snapshots the current ring contents into a serializable [`PcapFile`].
    pub fn to_pcap_file(&self) -> PcapFile {
        PcapFile {
            version: AMPCAP_VERSION,
            tick_rate_hz: self.tick_rate_hz,
            start_mono_us: self.start_mono_us,
            records: self.ring.iter().cloned().collect(),
        }
    }
}

/// Serializes a [`PcapFile`] into the binary `.ampcap` format.
pub fn write_ampcap(file: &PcapFile, out: &mut Vec<u8>) -> Result<(), PcapError> {
    if file.records.len() > MAX_PCAP_RECORDS {
        return Err(PcapError::TooManyRecords {
            count: file.records.len(),
            max: MAX_PCAP_RECORDS,
        });
    }
    out.clear();
    out.reserve(AMPCAP_HEADER_SIZE + file.records.len() * 48);
    out.extend_from_slice(&AMPCAP_MAGIC);
    out.extend_from_slice(&file.version.to_le_bytes());
    out.extend_from_slice(&file.tick_rate_hz.to_le_bytes());
    out.extend_from_slice(&file.start_mono_us.to_le_bytes());
    out.extend_from_slice(&(file.records.len() as u32).to_le_bytes());

    for rec in &file.records {
        if rec.payload.len() > MAX_PCAP_RECORD_PAYLOAD {
            return Err(PcapError::PayloadTooLarge {
                len: rec.payload.len(),
                max: MAX_PCAP_RECORD_PAYLOAD,
            });
        }
        out.extend_from_slice(&rec.timestamp_us.to_le_bytes());
        out.extend_from_slice(&rec.tick.to_le_bytes());
        out.extend_from_slice(&rec.anon_slot_id.to_le_bytes());
        out.push(rec.direction as u8);
        out.push(rec.flags);
        out.extend_from_slice(&(rec.payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&rec.payload);
    }
    Ok(())
}

/// Record-vector pre-allocation bound: never trust the header count beyond what the remaining
/// input can hold (each record is at least 18 bytes).
fn prealloc_records(count: usize, remaining: usize) -> usize {
    count.min(remaining / 18)
}

/// Deserializes a binary `.ampcap` buffer with strict bounds and version checks.
pub fn read_ampcap(buf: &[u8]) -> Result<PcapFile, PcapError> {
    if buf.len() < AMPCAP_HEADER_SIZE {
        return Err(PcapError::Truncated {
            needed: AMPCAP_HEADER_SIZE,
            remaining: buf.len(),
        });
    }
    if buf[0..8] != AMPCAP_MAGIC {
        return Err(PcapError::BadMagic);
    }
    let version = u16::from_le_bytes([buf[8], buf[9]]);
    if version != AMPCAP_VERSION {
        return Err(PcapError::UnsupportedVersion(version));
    }
    let tick_rate_hz = u16::from_le_bytes([buf[10], buf[11]]);
    let start_mono_us = u64::from_le_bytes([
        buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
    ]);
    let count = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]) as usize;
    if count > MAX_PCAP_RECORDS {
        return Err(PcapError::TooManyRecords {
            count,
            max: MAX_PCAP_RECORDS,
        });
    }

    let mut pos = AMPCAP_HEADER_SIZE;
    let mut records = Vec::with_capacity(prealloc_records(count, buf.len() - pos));
    for _ in 0..count {
        const REC_HDR: usize = 18; // 8 + 4 + 2 + 1 + 1 + 2
        if buf.len().saturating_sub(pos) < REC_HDR {
            return Err(PcapError::Truncated {
                needed: REC_HDR,
                remaining: buf.len().saturating_sub(pos),
            });
        }
        let timestamp_us = u64::from_le_bytes([
            buf[pos],
            buf[pos + 1],
            buf[pos + 2],
            buf[pos + 3],
            buf[pos + 4],
            buf[pos + 5],
            buf[pos + 6],
            buf[pos + 7],
        ]);
        let tick = u32::from_le_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]]);
        let anon_slot_id = u16::from_le_bytes([buf[pos + 12], buf[pos + 13]]);
        let direction = PcapDirection::from_u8(buf[pos + 14])?;
        let flags = buf[pos + 15];
        let payload_len = u16::from_le_bytes([buf[pos + 16], buf[pos + 17]]) as usize;
        pos += REC_HDR;

        if payload_len > MAX_PCAP_RECORD_PAYLOAD {
            return Err(PcapError::PayloadTooLarge {
                len: payload_len,
                max: MAX_PCAP_RECORD_PAYLOAD,
            });
        }
        if buf.len().saturating_sub(pos) < payload_len {
            return Err(PcapError::Truncated {
                needed: payload_len,
                remaining: buf.len().saturating_sub(pos),
            });
        }
        let payload = buf[pos..pos + payload_len].to_vec();
        pos += payload_len;

        records.push(PcapRecord {
            timestamp_us,
            tick,
            anon_slot_id,
            direction,
            flags,
            payload,
        });
    }

    if pos != buf.len() {
        return Err(PcapError::TrailingBytes(buf.len() - pos));
    }

    Ok(PcapFile {
        version,
        tick_rate_hz,
        start_mono_us,
        records,
    })
}

/// Writes a [`PcapFile`] to disk.
pub fn write_ampcap_file(path: &Path, file: &PcapFile) -> Result<(), PcapError> {
    let mut bytes = Vec::new();
    write_ampcap(file, &mut bytes)?;
    fs::write(path, bytes)?;
    Ok(())
}

/// Reads and parses a [`PcapFile`] from disk with a strict file size cap.
pub fn read_ampcap_file(path: &Path) -> Result<PcapFile, PcapError> {
    use std::io::Read;

    let file = fs::File::open(path)?;
    let meta_len = file.metadata()?.len();
    if meta_len > MAX_PCAP_FILE_BYTES {
        return Err(PcapError::FileTooLarge {
            len: meta_len,
            max: MAX_PCAP_FILE_BYTES,
        });
    }
    let mut bytes = Vec::with_capacity(meta_len as usize);
    file.take(MAX_PCAP_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PCAP_FILE_BYTES {
        return Err(PcapError::FileTooLarge {
            len: bytes.len() as u64,
            max: MAX_PCAP_FILE_BYTES,
        });
    }
    read_ampcap(&bytes)
}

/// Compact transform telemetry sample stored in `.ampcap` payloads (31 bytes).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct TransformSample {
    pub server_time_us: u64,
    pub tick: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub quat: [f32; 4],
}

impl TransformSample {
    /// Wire size: `server_time_us(8) + pos(12) + vel_q16(6) + quat_40(5) = 31` bytes.
    pub const WIRE_SIZE: usize = 31;

    pub fn encode(&self) -> Result<[u8; Self::WIRE_SIZE], PcapError> {
        if !self.pos.iter().all(|v| v.is_finite())
            || !self.vel.iter().all(|v| v.is_finite())
            || !self.quat.iter().all(|v| v.is_finite())
        {
            return Err(PcapError::NonFiniteFloat);
        }
        let vel_q = pack_vel_16(self.vel).map_err(|_| PcapError::NonFiniteFloat)?;
        let quat_q = pack_quat_40(self.quat);

        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.server_time_us.to_le_bytes());
        out[8..12].copy_from_slice(&self.pos[0].to_le_bytes());
        out[12..16].copy_from_slice(&self.pos[1].to_le_bytes());
        out[16..20].copy_from_slice(&self.pos[2].to_le_bytes());
        out[20..22].copy_from_slice(&vel_q[0].to_le_bytes());
        out[22..24].copy_from_slice(&vel_q[1].to_le_bytes());
        out[24..26].copy_from_slice(&vel_q[2].to_le_bytes());
        out[26..31].copy_from_slice(&quat_q);
        Ok(out)
    }

    pub fn decode(tick: u32, bytes: &[u8]) -> Result<Self, PcapError> {
        if bytes.len() < Self::WIRE_SIZE {
            return Err(PcapError::Truncated {
                needed: Self::WIRE_SIZE,
                remaining: bytes.len(),
            });
        }
        let server_time_us = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let pos = [
            f32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            f32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            f32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        ];
        if !pos.iter().all(|v| v.is_finite()) {
            return Err(PcapError::NonFiniteFloat);
        }
        let vel_q = [
            i16::from_le_bytes([bytes[20], bytes[21]]),
            i16::from_le_bytes([bytes[22], bytes[23]]),
            i16::from_le_bytes([bytes[24], bytes[25]]),
        ];
        let quat_q = [bytes[26], bytes[27], bytes[28], bytes[29], bytes[30]];

        Ok(Self {
            server_time_us,
            tick,
            pos,
            vel: unpack_vel_16(vel_q),
            quat: unpack_quat_40(quat_q),
        })
    }
}

/// Cubic Hermite spline position interpolation between `(p0, v0)` and `(p1, v1)` over `dt_secs`.
#[inline]
pub fn hermite_pos(
    p0: [f32; 3],
    v0: [f32; 3],
    p1: [f32; 3],
    v1: [f32; 3],
    dt_secs: f32,
    t: f32,
) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
    let h10 = t3 - 2.0 * t2 + t;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h11 = t3 - t2;
    [
        h00 * p0[0] + h10 * dt_secs * v0[0] + h01 * p1[0] + h11 * dt_secs * v1[0],
        h00 * p0[1] + h10 * dt_secs * v0[1] + h01 * p1[1] + h11 * dt_secs * v1[1],
        h00 * p0[2] + h10 * dt_secs * v0[2] + h01 * p1[2] + h11 * dt_secs * v1[2],
    ]
}

/// Shortest-arc spherical linear interpolation (SLERP) between two unit quaternions.
#[inline]
pub fn slerp_quat(q0: [f32; 4], q1: [f32; 4], t: f32) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    let a = normalize_quat(q0);
    let mut b = normalize_quat(q1);
    let mut dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    if dot < 0.0 {
        dot = -dot;
        b = [-b[0], -b[1], -b[2], -b[3]];
    }
    if dot > 0.9995 {
        // Near-parallel: NLERP avoids division by ~0.
        return normalize_quat([
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
            a[3] + (b[3] - a[3]) * t,
        ]);
    }
    let theta_0 = dot.clamp(-1.0, 1.0).acos();
    let sin_theta_0 = theta_0.sin();
    let s0 = ((1.0 - t) * theta_0).sin() / sin_theta_0;
    let s1 = (t * theta_0).sin() / sin_theta_0;
    normalize_quat([
        a[0] * s0 + b[0] * s1,
        a[1] * s0 + b[1] * s1,
        a[2] * s0 + b[2] * s1,
        a[3] * s0 + b[3] * s1,
    ])
}

#[inline]
fn normalize_quat(q: [f32; 4]) -> [f32; 4] {
    let len_sq = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
    if !len_sq.is_finite() || len_sq < 1e-12 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let inv = len_sq.sqrt().recip();
    [q[0] * inv, q[1] * inv, q[2] * inv, q[3] * inv]
}

/// Time-ordered transform history supporting Hermite/SLERP interpolation and lag-compensation rewind.
#[derive(Clone, Debug)]
pub struct LagCompHistory {
    max_samples: usize,
    samples: Vec<TransformSample>,
}

impl LagCompHistory {
    pub fn new(max_samples: usize) -> Self {
        Self {
            max_samples: max_samples.max(4),
            samples: Vec::with_capacity(max_samples.max(4)),
        }
    }

    /// Inserts a sample in ascending `server_time_us` order (deduplicating identical timestamps).
    pub fn push(&mut self, sample: TransformSample) {
        match self
            .samples
            .binary_search_by_key(&sample.server_time_us, |s| s.server_time_us)
        {
            Ok(idx) => self.samples[idx] = sample,
            Err(idx) => self.samples.insert(idx, sample),
        }
        if self.samples.len() > self.max_samples {
            let excess = self.samples.len() - self.max_samples;
            self.samples.drain(0..excess);
        }
    }

    /// Evaluates interpolated `(pos, quat)` at `target_time_us` using Hermite + SLERP.
    ///
    /// If `target_time_us` is slightly ahead of the newest sample, performs bounded linear
    /// dead-reckoning up to 150 ms.
    pub fn sample_at(&self, target_time_us: u64) -> Option<([f32; 3], [f32; 4])> {
        if self.samples.is_empty() {
            return None;
        }
        if target_time_us <= self.samples[0].server_time_us {
            let s = &self.samples[0];
            return Some((s.pos, s.quat));
        }
        let last = self.samples.last()?;
        if target_time_us >= last.server_time_us {
            let dt_us = (target_time_us - last.server_time_us).min(150_000);
            let dt = dt_us as f32 / 1_000_000.0;
            let pos = [
                last.pos[0] + last.vel[0] * dt,
                last.pos[1] + last.vel[1] * dt,
                last.pos[2] + last.vel[2] * dt,
            ];
            return Some((pos, last.quat));
        }

        // Binary search for bracketing pair [s0, s1].
        let idx = self
            .samples
            .partition_point(|s| s.server_time_us <= target_time_us);
        let s0 = &self.samples[idx - 1];
        let s1 = &self.samples[idx];
        let span_us = s1.server_time_us.saturating_sub(s0.server_time_us).max(1);
        let dt_secs = span_us as f32 / 1_000_000.0;
        let alpha = (target_time_us - s0.server_time_us) as f32 / span_us as f32;
        let pos = hermite_pos(s0.pos, s0.vel, s1.pos, s1.vel, dt_secs, alpha);
        let quat = slerp_quat(s0.quat, s1.quat, alpha);
        Some((pos, quat))
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// Configuration for the deterministic offline desync replay self-test.
#[derive(Copy, Clone, Debug)]
pub struct ReplayConfig {
    pub seed: u64,
    pub duration_ticks: u32,
    pub tick_rate_hz: u16,
    pub jitter_ms: u32,
    pub loss_pct: f32,
    pub interp_delay_ms: u32,
    pub rewind_offset_ms: u32,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            seed: 0xA3E1_C45E_0000_0042,
            duration_ticks: 300,
            tick_rate_hz: 30,
            jitter_ms: 150,
            loss_pct: 5.0,
            interp_delay_ms: 200,
            rewind_offset_ms: 100,
        }
    }
}

/// Summary report emitted by deterministic replay / self-test.
#[derive(Clone, Debug)]
pub struct ReplayReport {
    pub passed: bool,
    /// `true` when too few interpolation windows were measured to say anything (not a PASS).
    pub insufficient_evidence: bool,
    /// Number of 3-sample interpolation windows actually measured.
    pub windows_measured: u32,
    pub tick_rate_hz: u16,
    pub total_sent: u32,
    pub delivered: u32,
    pub dropped_frames: u32,
    pub drop_rate_pct: f32,
    pub jitter_ms: u32,
    pub max_pos_error_m: f32,
    pub p95_pos_error_m: f32,
    pub max_ang_error_rad: f32,
    pub max_rewind_pos_error_m: f32,
    pub ampcap_bytes: usize,
}

impl ReplayReport {
    /// `PASS`, `FAIL`, or `INSUFFICIENT` (no/too few measured windows: unusable as evidence).
    pub fn verdict(&self) -> &'static str {
        if self.insufficient_evidence {
            "INSUFFICIENT"
        } else if self.passed {
            "PASS"
        } else {
            "FAIL"
        }
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"verdict\":\"{}\",\"windows_measured\":{},\"tick_rate_hz\":{},\"total_sent\":{},\"delivered\":{},\"dropped_frames\":{},\"drop_rate_pct\":{:.3},\"jitter_ms\":{},\"max_pos_error_m\":{:.6},\"p95_pos_error_m\":{:.6},\"max_ang_error_rad\":{:.6},\"max_rewind_pos_error_m\":{:.6},\"ampcap_bytes\":{}}}",
            self.verdict(),
            self.windows_measured,
            self.tick_rate_hz,
            self.total_sent,
            self.delivered,
            self.dropped_frames,
            self.drop_rate_pct,
            self.jitter_ms,
            self.max_pos_error_m,
            self.p95_pos_error_m,
            self.max_ang_error_rad,
            self.max_rewind_pos_error_m,
            self.ampcap_bytes,
        )
    }
}

/// Deterministic xorshift64* PRNG (zero external dependencies).
struct DetRng(u64);

impl DetRng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }
}

/// Smooth analytic ground-truth trajectory (curved figure-8 road + yaw/roll rotation).
fn ground_truth_at(time_us: u64) -> ([f32; 3], [f32; 3], [f32; 4]) {
    let t = time_us as f64 / 1_000_000.0;
    let w = 0.55; // rad/s
    let radius = 18.0;
    let x = radius * (w * t).sin();
    let y = radius * 0.5 * (2.0 * w * t).sin();
    let z = 10.0 + 1.2 * (0.4 * t).sin();

    let vx = radius * w * (w * t).cos();
    let vy = radius * w * (2.0 * w * t).cos();
    let vz = 1.2 * 0.4 * (0.4 * t).cos();

    let yaw = vy.atan2(vx) as f32;
    let half = yaw * 0.5;
    let quat = [0.0, 0.0, half.sin(), half.cos()];

    ([x as f32, y as f32, z as f32], [vx as f32, vy as f32, vz as f32], quat)
}

#[inline]
fn vec3_dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Runs the built-in deterministic 150 ms jitter + 5% packet-loss self-test through
/// `.ampcap` ring capture, binary round-trip, Hermite/SLERP interpolation, and
/// lag-compensation rewind verification.
pub fn run_self_test(cfg: ReplayConfig) -> Result<ReplayReport, PcapError> {
    let tick_rate_hz = cfg.tick_rate_hz.max(1);
    let tick_us = 1_000_000u64 / u64::from(tick_rate_hz);
    let mut rng = DetRng::new(cfg.seed);
    let mut recorder = PcapRingRecorder::new(cfg.duration_ticks as usize + 64, tick_rate_hz);

    let mut dropped = 0u32;
    let mut delivered_packets: Vec<(u64, u32, [u8; TransformSample::WIRE_SIZE])> = Vec::new();

    for tick in 0..cfg.duration_ticks {
        let server_time_us = u64::from(tick) * tick_us;
        let (pos, vel, quat) = ground_truth_at(server_time_us);

        // Deterministic packet loss.
        if rng.next_f32() * 100.0 < cfg.loss_pct {
            dropped += 1;
            continue;
        }

        // Deterministic one-way latency (30 ms base) + [0..jitter_ms] jitter.
        let jitter_us = (rng.next_f32() * (cfg.jitter_ms as f32 * 1000.0)) as u64;
        let arrival_us = server_time_us + 30_000 + jitter_us;

        let sample = TransformSample {
            server_time_us,
            tick,
            pos,
            vel,
            quat,
        };
        delivered_packets.push((arrival_us, tick, sample.encode()?));
    }

    // Sort by arrival time to simulate out-of-order network delivery under 150 ms jitter.
    delivered_packets.sort_by_key(|(arr, _, _)| *arr);

    for (arrival_us, tick, payload) in &delivered_packets {
        recorder.record(
            *arrival_us,
            *tick,
            1, // anonymized slot 1
            PcapDirection::ServerToClient,
            PCAP_FLAG_TRANSFORM_SAMPLE,
            payload,
        );
    }

    // Serialize to .ampcap binary format and read back to verify zero-loss persistence.
    let pcap_file = recorder.to_pcap_file();
    let mut wire = Vec::new();
    write_ampcap(&pcap_file, &mut wire)?;
    let decoded_file = read_ampcap(&wire)?;

    // Offline replay: ingest packets in arrival order and evaluate Hermite/SLERP at render time
    // and lag-compensation rewind at `render_time - rewind_offset`.
    let mut history = LagCompHistory::new(64);
    let mut pos_errors = Vec::with_capacity(cfg.duration_ticks as usize);
    let mut max_pos_err = 0.0f32;
    let mut max_ang_err = 0.0f32;
    let mut max_rewind_err = 0.0f32;

    let interp_delay_us = u64::from(cfg.interp_delay_ms) * 1000;
    let rewind_offset_us = u64::from(cfg.rewind_offset_ms) * 1000;

    let mut rec_idx = 0usize;
    // Start measuring after warmup (interp_delay + rewind_offset + 2 ticks) so buffer is primed.
    let warmup_us = interp_delay_us + rewind_offset_us + 2 * tick_us;

    for tick in 0..cfg.duration_ticks {
        let local_now_us = u64::from(tick) * tick_us + 30_000;
        while rec_idx < decoded_file.records.len()
            && decoded_file.records[rec_idx].timestamp_us <= local_now_us
        {
            let rec = &decoded_file.records[rec_idx];
            if (rec.flags & PCAP_FLAG_TRANSFORM_SAMPLE) != 0 {
                let sample = TransformSample::decode(rec.tick, &rec.payload)?;
                history.push(sample);
            }
            rec_idx += 1;
        }

        if local_now_us < warmup_us || history.len() < 2 {
            continue;
        }

        let render_server_us = local_now_us.saturating_sub(interp_delay_us + 30_000);
        if let Some((est_pos, est_quat)) = history.sample_at(render_server_us) {
            let (gt_pos, _, gt_quat) = ground_truth_at(render_server_us);
            let pos_err = vec3_dist(est_pos, gt_pos);
            let ang_err = quat_angular_error_rad(est_quat, gt_quat);
            pos_errors.push(pos_err);
            if pos_err > max_pos_err {
                max_pos_err = pos_err;
            }
            if ang_err > max_ang_err {
                max_ang_err = ang_err;
            }
        }

        let rewind_server_us = render_server_us.saturating_sub(rewind_offset_us);
        if let Some((rw_pos, _)) = history.sample_at(rewind_server_us) {
            let (gt_pos, _, _) = ground_truth_at(rewind_server_us);
            let rw_err = vec3_dist(rw_pos, gt_pos);
            if rw_err > max_rewind_err {
                max_rewind_err = rw_err;
            }
        }
    }

    pos_errors.sort_by(|a, b| a.total_cmp(b));
    let p95_pos_err = if pos_errors.is_empty() {
        0.0
    } else {
        let idx = ((pos_errors.len() - 1) * 95) / 100;
        pos_errors[idx]
    };

    let delivered = decoded_file.records.len() as u32;
    let total_sent = cfg.duration_ticks;
    let drop_rate_pct = if total_sent > 0 {
        (dropped as f32 / total_sent as f32) * 100.0
    } else {
        0.0
    };

    // Pass thresholds for 150 ms jitter + 5% loss:
    // Hermite/SLERP should stay well under 0.25 m position error and 0.05 rad orientation error.
    let passed = !pos_errors.is_empty()
        && max_pos_err < 0.25
        && max_ang_err < 0.05
        && max_rewind_err < 0.25;

    Ok(ReplayReport {
        passed,
        insufficient_evidence: pos_errors.is_empty(),
        windows_measured: pos_errors.len() as u32,
        tick_rate_hz,
        total_sent,
        delivered,
        dropped_frames: dropped,
        drop_rate_pct,
        jitter_ms: cfg.jitter_ms,
        max_pos_error_m: max_pos_err,
        p95_pos_error_m: p95_pos_err,
        max_ang_error_rad: max_ang_err,
        max_rewind_pos_error_m: max_rewind_err,
        ampcap_bytes: wire.len(),
    })
}

/// Estimates p95 one-way arrival jitter in milliseconds across per-slot tracks.
///
/// For each track, computes signed transit offsets `arrival_us - send_us` (immune to arbitrary
/// constant clock offsets between sender and recorder), subtracts the track's minimum transit
/// time to isolate delay variation, and returns the p95 across all samples rounded to ms.
fn estimate_jitter_ms(
    tracks: &std::collections::BTreeMap<u16, Vec<(u64, TransformSample)>>,
    raw_tracks: &std::collections::BTreeMap<u16, Vec<(u64, u32)>>,
    tick_rate_hz: u16,
) -> u32 {
    let mut delay_vars_us: Vec<u64> = Vec::new();
    for entries in tracks.values() {
        if entries.len() < 2 {
            continue;
        }
        let transits: Vec<i128> = entries
            .iter()
            .map(|(arrival_us, s)| i128::from(*arrival_us) - i128::from(s.server_time_us))
            .collect();
        if let Some(min_transit) = transits.iter().copied().min() {
            for t in transits {
                let var = (t - min_transit).max(0);
                delay_vars_us.push(u64::try_from(var).unwrap_or(u64::MAX));
            }
        }
    }
    if delay_vars_us.is_empty() && tick_rate_hz > 0 {
        let tick_us = 1_000_000i128 / i128::from(tick_rate_hz);
        for entries in raw_tracks.values() {
            if entries.len() < 2 {
                continue;
            }
            let base_tick = entries[0].1;
            let transits: Vec<i128> = entries
                .iter()
                .map(|(arrival_us, tick)| {
                    let rel_tick = tick.wrapping_sub(base_tick) as i32;
                    i128::from(*arrival_us) - i128::from(rel_tick) * tick_us
                })
                .collect();
            if let Some(min_transit) = transits.iter().copied().min() {
                for t in transits {
                    let var = (t - min_transit).max(0);
                    delay_vars_us.push(u64::try_from(var).unwrap_or(u64::MAX));
                }
            }
        }
    }
    if delay_vars_us.is_empty() {
        return 0;
    }
    delay_vars_us.sort_unstable();
    let idx = ((delay_vars_us.len() - 1) * 95) / 100;
    let p95_us = delay_vars_us[idx];
    u32::try_from(p95_us.saturating_add(500) / 1000).unwrap_or(u32::MAX)
}

/// Offline replay analyzer for an existing `.ampcap` capture file.
///
/// Reconstructs per-slot transform continuity, detects dropped tick gaps, estimates p95 arrival
/// jitter, and measures Hermite/SLERP prediction residuals across consecutive captured samples.
pub fn analyze_ampcap(file: &PcapFile) -> Result<ReplayReport, PcapError> {
    // A server capture holds every player's frames interleaved: replay each player's track on
    // its own, or neighbouring samples from different players look like 40 m teleports.
    let mut tracks: std::collections::BTreeMap<u16, Vec<(u64, TransformSample)>> =
        std::collections::BTreeMap::new();
    let mut raw_tracks: std::collections::BTreeMap<u16, Vec<(u64, u32)>> =
        std::collections::BTreeMap::new();
    for rec in &file.records {
        raw_tracks
            .entry(rec.anon_slot_id)
            .or_default()
            .push((rec.timestamp_us, rec.tick));
        if (rec.flags & PCAP_FLAG_TRANSFORM_SAMPLE) != 0 {
            let s = TransformSample::decode(rec.tick, &rec.payload)?;
            tracks
                .entry(rec.anon_slot_id)
                .or_default()
                .push((rec.timestamp_us, s));
        }
    }

    let jitter_ms = estimate_jitter_ms(&tracks, &raw_tracks, file.tick_rate_hz);

    let mut pos_errors = Vec::new();
    let mut max_pos_err = 0.0f32;
    let mut max_ang_err = 0.0f32;
    let mut delivered = 0u32;
    let mut total_sent = 0u64;
    let mut unmeasured_tracks = 0usize;

    for entries in tracks.values_mut() {
        entries.sort_by_key(|(_, s)| s.server_time_us);
        entries.dedup_by_key(|(_, s)| s.server_time_us);
        delivered = delivered.saturating_add(entries.len() as u32);
        // Wrap-aware tick span from the first to the last sample in time order (u64 so the
        // +1 can never overflow); a backwards jump falls back to the sample count.
        let span = match (entries.first(), entries.last()) {
            (Some((_, first)), Some((_, last))) => {
                let d = last.tick.wrapping_sub(first.tick) as i32;
                if d >= 0 { d as u64 + 1 } else { 0 }
            }
            _ => 0,
        };
        total_sent += span.max(entries.len() as u64);
        if entries.len() < 3 {
            unmeasured_tracks += 1;
        }
        // Leave-one-out interpolation check across interior samples of this player.
        for win in entries.windows(3) {
            let s0 = &win[0].1;
            let mid = &win[1].1;
            let s2 = &win[2].1;
            let span_us = s2.server_time_us.saturating_sub(s0.server_time_us).max(1);
            let dt_secs = span_us as f32 / 1_000_000.0;
            let alpha =
                (mid.server_time_us.saturating_sub(s0.server_time_us)) as f32 / span_us as f32;
            let pred_pos = hermite_pos(s0.pos, s0.vel, s2.pos, s2.vel, dt_secs, alpha);
            let pred_quat = slerp_quat(s0.quat, s2.quat, alpha);
            let perr = vec3_dist(pred_pos, mid.pos);
            let aerr = quat_angular_error_rad(pred_quat, mid.quat);
            pos_errors.push(perr);
            max_pos_err = max_pos_err.max(perr);
            max_ang_err = max_ang_err.max(aerr);
        }
    }

    pos_errors.sort_by(|a, b| a.total_cmp(b));
    let p95_pos_err = if pos_errors.is_empty() {
        0.0
    } else {
        pos_errors[((pos_errors.len() - 1) * 95) / 100]
    };

    let total_sent = u32::try_from(total_sent).unwrap_or(u32::MAX);
    let dropped_frames = total_sent.saturating_sub(delivered);
    let drop_rate_pct = if total_sent > 0 {
        (dropped_frames as f32 / total_sent as f32) * 100.0
    } else {
        0.0
    };

    let mut wire = Vec::new();
    write_ampcap(file, &mut wire)?;

    // Every captured actor needs at least one measured window, otherwise a zero error means
    // "nothing was measured", not "no stutter".
    let insufficient_evidence = pos_errors.is_empty() || unmeasured_tracks > 0;
    Ok(ReplayReport {
        passed: !insufficient_evidence && max_pos_err < 0.5 && max_ang_err < 0.1,
        insufficient_evidence,
        windows_measured: pos_errors.len() as u32,
        tick_rate_hz: file.tick_rate_hz,
        total_sent,
        delivered,
        dropped_frames,
        drop_rate_pct,
        jitter_ms,
        max_pos_error_m: max_pos_err,
        p95_pos_error_m: p95_pos_err,
        max_ang_error_rad: max_ang_err,
        max_rewind_pos_error_m: max_pos_err,
        ampcap_bytes: wire.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ampcap_does_not_preallocate_from_untrusted_count() {
        // Header-only file claiming 1,000,000 records: bounded by the (empty) remaining input.
        assert_eq!(prealloc_records(1_000_000, 0), 0);
        assert_eq!(prealloc_records(1_000_000, 18 * 3 + 17), 3);
        assert_eq!(prealloc_records(2, 10_000), 2);
        let mut buf = Vec::new();
        buf.extend_from_slice(&AMPCAP_MAGIC);
        buf.extend_from_slice(&AMPCAP_VERSION.to_le_bytes());
        buf.extend_from_slice(&30u16.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&1_000_000u32.to_le_bytes());
        assert!(matches!(read_ampcap(&buf), Err(PcapError::Truncated { .. })));
    }

    #[test]
    fn ring_recorder_evicts_oldest_and_round_trips_ampcap_binary() {
        let mut rec = PcapRingRecorder::new(3, 30);
        for i in 0..5u32 {
            rec.record(
                u64::from(i) * 33_333,
                i,
                (i as u16) + 1,
                PcapDirection::ServerToClient,
                0,
                &[i as u8; 4],
            );
        }
        assert_eq!(rec.len(), 3);
        assert_eq!(rec.total_recorded(), 5);
        assert_eq!(rec.evicted(), 2);

        let file = rec.to_pcap_file();
        assert_eq!(file.records[0].tick, 2);
        assert_eq!(file.records[2].tick, 4);

        let mut buf = Vec::new();
        write_ampcap(&file, &mut buf).unwrap();
        assert_eq!(&buf[0..8], &AMPCAP_MAGIC);

        let parsed = read_ampcap(&buf).unwrap();
        assert_eq!(parsed, file);

        // Corrupt magic is rejected.
        buf[0] = b'Z';
        assert!(matches!(read_ampcap(&buf), Err(PcapError::BadMagic)));
    }

    #[test]
    fn deterministic_self_test_150ms_jitter_5pct_loss_passes() {
        let report = run_self_test(ReplayConfig::default()).unwrap();
        assert!(
            report.passed,
            "self-test failed: {}",
            report.to_json()
        );
        assert!(report.dropped_frames > 0, "expected non-zero simulated packet drops");
        assert!(report.max_pos_error_m < 0.25);
        assert!(report.max_ang_error_rad < 0.05);
        assert!(report.max_rewind_pos_error_m < 0.25);

        // Determinism check: identical seed produces byte-identical report JSON.
        let report2 = run_self_test(ReplayConfig::default()).unwrap();
        assert_eq!(report.to_json(), report2.to_json());
    }

    fn capture_of(samples: &[(u64, u32)]) -> PcapFile {
        let records = samples
            .iter()
            .map(|&(t, tick)| {
                let sample = TransformSample {
                    server_time_us: t,
                    tick,
                    pos: [0.0; 3],
                    vel: [0.0; 3],
                    quat: [0.0, 0.0, 0.0, 1.0],
                };
                PcapRecord {
                    timestamp_us: t,
                    tick,
                    anon_slot_id: 1,
                    direction: PcapDirection::ServerToClient,
                    flags: PCAP_FLAG_TRANSFORM_SAMPLE,
                    payload: sample.encode().unwrap().to_vec(),
                }
            })
            .collect();
        PcapFile {
            version: AMPCAP_VERSION,
            tick_rate_hz: 30,
            start_mono_us: 0,
            records,
        }
    }

    #[test]
    fn replay_with_too_few_samples_is_insufficient_not_pass() {
        for n in [1usize, 2] {
            let pts: Vec<(u64, u32)> = (0..n).map(|i| (i as u64 * 33_333_000, i as u32 * 1_000)).collect();
            let report = analyze_ampcap(&capture_of(&pts)).unwrap();
            assert!(report.insufficient_evidence, "n={n}");
            assert!(!report.passed, "n={n}");
            assert_eq!(report.verdict(), "INSUFFICIENT");
            assert_eq!(report.windows_measured, 0);
        }
        let pts: Vec<(u64, u32)> = (0..5).map(|i| (i as u64 * 33_333, i as u32)).collect();
        let ok = analyze_ampcap(&capture_of(&pts)).unwrap();
        assert!(!ok.insufficient_evidence);
        assert_eq!(ok.windows_measured, 3);
        assert_eq!(ok.verdict(), "PASS");
    }

    #[test]
    fn tick_span_does_not_overflow_at_u32_wrap() {
        // Ticks u32::MAX then 0 (rollover), then a reversed order, then the extreme spread.
        let wrapped = analyze_ampcap(&capture_of(&[(0, u32::MAX), (33_333, 0)])).unwrap();
        assert_eq!(wrapped.total_sent, 2);
        assert_eq!(wrapped.dropped_frames, 0);
        let spread = analyze_ampcap(&capture_of(&[(0, 0), (33_333, u32::MAX)])).unwrap();
        assert_eq!(spread.total_sent, 2);
        let long = analyze_ampcap(&capture_of(&[(0, 0), (33_333, 0x7FFF_FFFF)])).unwrap();
        assert_eq!(long.total_sent, 0x8000_0000);
    }

    #[test]
    fn analyze_ampcap_computes_real_jitter_and_ignores_constant_latency() {
        // Regression for M3-PCAP-01: analyze_ampcap previously hardcoded `jitter_ms: 0`.
        let tick_us = 33_333u64;

        // 1. Constant 45 ms one-way latency (zero delay variation) -> 0 ms jitter.
        let mut const_records = Vec::new();
        for tick in 0..20u32 {
            let server_time_us = u64::from(tick) * tick_us;
            let (pos, vel, quat) = ground_truth_at(server_time_us);
            let sample = TransformSample {
                server_time_us,
                tick,
                pos,
                vel,
                quat,
            };
            const_records.push(PcapRecord {
                timestamp_us: server_time_us + 45_000,
                tick,
                anon_slot_id: 1,
                direction: PcapDirection::ServerToClient,
                flags: PCAP_FLAG_TRANSFORM_SAMPLE,
                payload: sample.encode().unwrap().to_vec(),
            });
        }
        let const_report = analyze_ampcap(&PcapFile {
            version: AMPCAP_VERSION,
            tick_rate_hz: 30,
            start_mono_us: 45_000,
            records: const_records,
        })
        .unwrap();
        assert_eq!(const_report.jitter_ms, 0);

        // 2. Deterministic 0..150 ms jitter (same pattern as run_self_test) -> real p95 jitter.
        let mut rng = DetRng::new(0xA3E1_C45E_0000_0042);
        let mut jitter_records = Vec::new();
        for tick in 0..100u32 {
            let server_time_us = u64::from(tick) * tick_us;
            let jitter_us = (rng.next_f32() * 150_000.0) as u64;
            let arrival_us = server_time_us + 30_000 + jitter_us;
            let (pos, vel, quat) = ground_truth_at(server_time_us);
            let sample = TransformSample {
                server_time_us,
                tick,
                pos,
                vel,
                quat,
            };
            jitter_records.push(PcapRecord {
                timestamp_us: arrival_us,
                tick,
                anon_slot_id: 1,
                direction: PcapDirection::ServerToClient,
                flags: PCAP_FLAG_TRANSFORM_SAMPLE,
                payload: sample.encode().unwrap().to_vec(),
            });
        }
        jitter_records.sort_by_key(|r| r.timestamp_us);
        let jitter_report = analyze_ampcap(&PcapFile {
            version: AMPCAP_VERSION,
            tick_rate_hz: 30,
            start_mono_us: jitter_records[0].timestamp_us,
            records: jitter_records,
        })
        .unwrap();
        assert!(
            (120..=155).contains(&jitter_report.jitter_ms),
            "expected p95 jitter in 120..=155 ms for 150 ms uniform jitter, got {} ms",
            jitter_report.jitter_ms
        );
        assert!(
            jitter_report
                .to_json()
                .contains(&format!("\"jitter_ms\":{}", jitter_report.jitter_ms))
        );
    }

    #[test]
    fn read_ampcap_file_rejects_oversized_input() {
        let dir = std::env::temp_dir().join(format!(
            "americasm-pcap-oversize-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.ampcap");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_PCAP_FILE_BYTES + 1).unwrap();
        drop(file);

        let err = read_ampcap_file(&path).expect_err("oversized .ampcap must be rejected");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            matches!(
                err,
                PcapError::FileTooLarge { len, max }
                    if len == MAX_PCAP_FILE_BYTES + 1 && max == MAX_PCAP_FILE_BYTES
            ),
            "unexpected error: {err:?}"
        );
    }
}

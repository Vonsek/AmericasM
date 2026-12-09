//! Lightweight, strictly non-blocking pure-Rust HTTP/1.1 BLAKE3-verified client asset server.
//!
//! Security & anti-lag guarantees:
//! - **Zero blocking on the UDP game loop:** every accepted `TcpStream` stays strictly
//!   non-blocking in a bounded pending table (`MAX_PENDING_HTTP_CONNS = 32`, short idle deadline)
//!   so Slowloris / half-open clients NEVER stall `Server::step()`!
//! - Serves **ONLY** client-downloadable files explicitly registered in the active
//!   [`ResourceCatalog`] manifest index (server-only scripts are NEVER exposed).
//! - Requests are addressed strictly by 64-character lowercase hex BLAKE3 digest
//!   (`/asset/<blake3_hex>`) — zero filesystem path input, zero path traversal!
//! - Re-verifies the file's BLAKE3 digest on read before transmitting.
//! - Enforces per-IP token-bucket rate limiting and bounded header sizes.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use americasm_resources::ResourceCatalog;

use crate::security::TokenBucket;

/// Default bind address when HTTP asset delivery is enabled.
pub const DEFAULT_ASSET_HTTP_BIND: &str = "127.0.0.1:30122";

/// Maximum incoming HTTP request header size accepted (4 KiB).
const MAX_HTTP_REQ_BYTES: usize = 4096;

/// Maximum new connections accepted per server step tick.
const MAX_ACCEPT_PER_POLL: usize = 16;

/// Maximum concurrent in-flight non-blocking HTTP connections (Slowloris memory bound).
pub const MAX_PENDING_HTTP_CONNS: usize = 32;

/// Maximum concurrently open connections per client IP (IPv6: per /64) in the pending table.
pub const MAX_PENDING_HTTP_CONNS_PER_IP: usize = 8;

/// Maximum lifetime of an incomplete non-blocking HTTP header read before eviction.
const CONN_DEADLINE: Duration = Duration::from_secs(2);

/// Extended lifetime for active asset reads / chunked response writes.
const ASSET_IO_DEADLINE: Duration = Duration::from_secs(10);

/// Chunk size used by the off-tick asset reader when streaming & hashing files (64 KiB).
const ASSET_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum single asset file size served over HTTP (64 MiB).
pub const MAX_ASSET_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum HTTP client response size accepted by [`http_get`] (64 MiB + header allowance).
const MAX_HTTP_CLIENT_RESP_BYTES: usize = MAX_ASSET_FILE_BYTES + 8192;

/// Maximum tracked distinct client IPs in the HTTP rate limiter.
const MAX_TRACKED_HTTP_IPS: usize = 2048;

struct AssetReadJob {
    job_id: u64,
    hash: String,
    rel_path: String,
    disk_path: PathBuf,
}

enum AssetWorkerResult {
    Immediate(Vec<u8>),
    VerifiedStream {
        headers: Vec<u8>,
        file: File,
        remaining: u64,
    },
}

enum ConnPhase {
    ReadingHeaders,
    LoadingAsset {
        job_id: u64,
    },
    WritingResponse,
    StreamingAsset {
        file: File,
        remaining: u64,
        chunk_buf: Vec<u8>,
        chunk_pos: usize,
        chunk_len: usize,
    },
}

struct TrackedHttpBucket {
    bucket: TokenBucket,
    last_seen: Instant,
    /// Last time this bucket denied a request (such entries are evicted last).
    throttled_at: Option<Instant>,
}

/// Limiter / lockout table key: IPv4 as-is, IPv6 aggregated to its /64 prefix.
pub(crate) fn limiter_key(ip: IpAddr) -> IpAddr {
    match crate::bans::canonicalize_ip(ip) {
        IpAddr::V6(v6) => IpAddr::V6(std::net::Ipv6Addr::from((u128::from(v6) >> 64) << 64)),
        v4 => v4,
    }
}

struct PendingHttpConn {
    stream: TcpStream,
    ip: IpAddr,
    req_buf: Vec<u8>,
    resp_buf: Vec<u8>,
    resp_written: usize,
    phase: ConnPhase,
    deadline: Instant,
    /// Token already denied when the connection was accepted (answered with 429 once read).
    rate_limited: bool,
}

/// Strictly non-blocking pure-Rust HTTP/1.1 BLAKE3 asset delivery server with off-tick chunked I/O.
pub struct AssetHttpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    ip_buckets: HashMap<IpAddr, TrackedHttpBucket>,
    pending: Vec<PendingHttpConn>,
    io_tx: SyncSender<AssetReadJob>,
    io_rx: Receiver<(u64, AssetWorkerResult)>,
    next_job_id: u64,
}

impl AssetHttpServer {
    /// Binds a non-blocking TCP listener at `bind_addr` and spawns a bounded off-tick asset I/O worker.
    pub fn bind(bind_addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let (io_tx, job_rx) = mpsc::sync_channel::<AssetReadJob>(MAX_PENDING_HTTP_CONNS);
        let (res_tx, io_rx) = mpsc::channel::<(u64, AssetWorkerResult)>();
        let _ = thread::Builder::new()
            .name("larp-asset-io".to_owned())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let resp = verify_asset_streaming_job(&job);
                    if res_tx.send((job.job_id, resp)).is_err() {
                        break;
                    }
                }
            });
        Ok(Self {
            listener,
            local_addr,
            ip_buckets: HashMap::new(),
            pending: Vec::with_capacity(MAX_PENDING_HTTP_CONNS),
            io_tx,
            io_rx,
            next_job_id: 1,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Accepts and advances pending non-blocking HTTP/1.1 connections without ever blocking!
    pub fn poll(&mut self, catalog: &ResourceCatalog, now: Instant) {
        // 0. Drain completed off-tick BLAKE3 asset verifications into matching waiting connections.
        while let Ok((job_id, res)) = self.io_rx.try_recv() {
            if let Some(conn) = self
                .pending
                .iter_mut()
                .find(|c| matches!(c.phase, ConnPhase::LoadingAsset { job_id: j } if j == job_id))
            {
                match res {
                    AssetWorkerResult::Immediate(resp) => {
                        conn.resp_buf = resp;
                        conn.resp_written = 0;
                        conn.phase = ConnPhase::WritingResponse;
                        conn.deadline = now + ASSET_IO_DEADLINE;
                    }
                    AssetWorkerResult::VerifiedStream {
                        headers,
                        file,
                        remaining,
                    } => {
                        conn.resp_buf = headers;
                        conn.resp_written = 0;
                        conn.phase = ConnPhase::StreamingAsset {
                            file,
                            remaining,
                            chunk_buf: vec![0u8; ASSET_READ_CHUNK_BYTES],
                            chunk_pos: 0,
                            chunk_len: 0,
                        };
                        conn.deadline = now + ASSET_IO_DEADLINE;
                    }
                }
            }
        }

        // 1. Accept new non-blocking connections up to bounded capacity.
        for _ in 0..MAX_ACCEPT_PER_POLL {
            if self.pending.len() >= MAX_PENDING_HTTP_CONNS {
                break;
            }
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    // Per-IP (IPv6: /64) concurrent connection cap; excess sockets are closed.
                    let key = limiter_key(peer.ip());
                    let open = self
                        .pending
                        .iter()
                        .filter(|c| limiter_key(c.ip) == key)
                        .count();
                    if open >= MAX_PENDING_HTTP_CONNS_PER_IP {
                        continue;
                    }
                    // Charge the rate limiter at accept time, before any request bytes are read.
                    let rate_limited = !self.allow_ip(peer.ip(), now);
                    self.pending.push(PendingHttpConn {
                        stream,
                        ip: peer.ip(),
                        req_buf: Vec::with_capacity(512),
                        resp_buf: Vec::new(),
                        resp_written: 0,
                        phase: ConnPhase::ReadingHeaders,
                        deadline: now + CONN_DEADLINE,
                        rate_limited,
                    });
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(e) => {
                    tracing::debug!(%e, "asset HTTP accept error");
                    break;
                }
            }
        }

        // 2. Advance every active connection with strictly non-blocking read/write!
        let mut idx = 0usize;
        while idx < self.pending.len() {
            if now >= self.pending[idx].deadline {
                let _ = self.pending[idx].stream.shutdown(Shutdown::Both);
                self.pending.swap_remove(idx);
                continue;
            }

            let mut done = false;
            let mut ready_to_build = false;

            if matches!(self.pending[idx].phase, ConnPhase::ReadingHeaders) {
                let mut tmp = [0u8; 1024];
                loop {
                    let remaining =
                        MAX_HTTP_REQ_BYTES.saturating_sub(self.pending[idx].req_buf.len());
                    if remaining == 0 {
                        ready_to_build = true;
                        break;
                    }
                    let cap = tmp.len().min(remaining);
                    match self.pending[idx].stream.read(&mut tmp[..cap]) {
                        Ok(0) => {
                            ready_to_build = true;
                            break;
                        }
                        Ok(n) => {
                            self.pending[idx].req_buf.extend_from_slice(&tmp[..n]);
                            if self.pending[idx]
                                .req_buf
                                .windows(4)
                                .any(|w| w == b"\r\n\r\n")
                            {
                                ready_to_build = true;
                                break;
                            }
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if !done && ready_to_build {
                let allowed = !self.pending[idx].rate_limited;
                if !allowed {
                    self.pending[idx].resp_buf = build_http_response(
                        "429 Too Many Requests",
                        "text/plain",
                        &[],
                        b"rate limit exceeded",
                    );
                    self.pending[idx].resp_written = 0;
                    self.pending[idx].phase = ConnPhase::WritingResponse;
                } else {
                    match route_request(&self.pending[idx].req_buf, catalog) {
                        RouteDecision::Immediate(resp) => {
                            self.pending[idx].resp_buf = resp;
                            self.pending[idx].resp_written = 0;
                            self.pending[idx].phase = ConnPhase::WritingResponse;
                        }
                        RouteDecision::ReadAsset {
                            hash,
                            rel_path,
                            disk_path,
                        } => {
                            let job_id = self.next_job_id;
                            self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
                            let job = AssetReadJob {
                                job_id,
                                hash,
                                rel_path,
                                disk_path,
                            };
                            if self.io_tx.try_send(job).is_ok() {
                                self.pending[idx].phase = ConnPhase::LoadingAsset { job_id };
                                self.pending[idx].deadline = now + ASSET_IO_DEADLINE;
                            } else {
                                self.pending[idx].resp_buf = build_http_response(
                                    "503 Service Unavailable",
                                    "text/plain",
                                    &[],
                                    b"asset I/O queue busy",
                                );
                                self.pending[idx].resp_written = 0;
                                self.pending[idx].phase = ConnPhase::WritingResponse;
                            }
                        }
                    }
                }
            }

            if !done && matches!(self.pending[idx].phase, ConnPhase::WritingResponse) {
                loop {
                    let conn = &mut self.pending[idx];
                    if conn.resp_written >= conn.resp_buf.len() {
                        let _ = conn.stream.flush();
                        let _ = conn.stream.shutdown(Shutdown::Write);
                        done = true;
                        break;
                    }
                    match conn.stream.write(&conn.resp_buf[conn.resp_written..]) {
                        Ok(0) => {
                            done = true;
                            break;
                        }
                        Ok(n) => {
                            conn.resp_written += n;
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if !done && matches!(self.pending[idx].phase, ConnPhase::StreamingAsset { .. }) {
                loop {
                    let conn = &mut self.pending[idx];
                    // First flush HTTP headers in resp_buf.
                    if conn.resp_written < conn.resp_buf.len() {
                        match conn.stream.write(&conn.resp_buf[conn.resp_written..]) {
                            Ok(0) => {
                                done = true;
                                break;
                            }
                            Ok(n) => {
                                conn.resp_written += n;
                                continue;
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                done = true;
                                break;
                            }
                        }
                    }
                    let ConnPhase::StreamingAsset {
                        file,
                        remaining,
                        chunk_buf,
                        chunk_pos,
                        chunk_len,
                    } = &mut conn.phase
                    else {
                        break;
                    };
                    if *chunk_pos < *chunk_len {
                        match conn.stream.write(&chunk_buf[*chunk_pos..*chunk_len]) {
                            Ok(0) => {
                                done = true;
                                break;
                            }
                            Ok(n) => {
                                *chunk_pos += n;
                                continue;
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                done = true;
                                break;
                            }
                        }
                    }
                    if *remaining == 0 {
                        let _ = conn.stream.flush();
                        let _ = conn.stream.shutdown(Shutdown::Write);
                        done = true;
                        break;
                    }
                    let to_read = (*remaining).min(chunk_buf.len() as u64) as usize;
                    match file.read(&mut chunk_buf[..to_read]) {
                        Ok(0) => {
                            let _ = conn.stream.flush();
                            let _ = conn.stream.shutdown(Shutdown::Write);
                            done = true;
                            break;
                        }
                        Ok(n) => {
                            *chunk_pos = 0;
                            *chunk_len = n;
                            *remaining = remaining.saturating_sub(n as u64);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if done {
                self.pending.swap_remove(idx);
            } else {
                idx += 1;
            }
        }
    }

    fn allow_ip(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = limiter_key(ip);
        if self.ip_buckets.len() >= MAX_TRACKED_HTTP_IPS && !self.ip_buckets.contains_key(&ip) {
            self.ip_buckets.retain(|_, b| {
                now.saturating_duration_since(b.last_seen) < Duration::from_secs(60)
            });
            if self.ip_buckets.len() >= MAX_TRACKED_HTTP_IPS {
                // Admit the new source by evicting the least-recently-seen entry, sparing
                // recently throttled ones so an IP rotation flood cannot reset active limits.
                let victim = self
                    .ip_buckets
                    .iter()
                    .min_by_key(|(_, b)| {
                        let throttled = b.throttled_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < Duration::from_secs(60)
                        });
                        (throttled, b.last_seen)
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = victim {
                    self.ip_buckets.remove(&k);
                }
            }
        }
        let tracked = self
            .ip_buckets
            .entry(ip)
            .or_insert_with(|| TrackedHttpBucket {
                bucket: TokenBucket::new(60.0, 30.0, now),
                last_seen: now,
                throttled_at: None,
            });
        tracked.last_seen = now;
        let ok = tracked.bucket.allow(1.0, now);
        if !ok {
            tracked.throttled_at = Some(now);
        }
        ok
    }
}

enum RouteDecision {
    Immediate(Vec<u8>),
    ReadAsset {
        hash: String,
        rel_path: String,
        disk_path: PathBuf,
    },
}

fn route_request(req_buf: &[u8], catalog: &ResourceCatalog) -> RouteDecision {
    if req_buf.is_empty() {
        return RouteDecision::Immediate(build_http_response(
            "400 Bad Request",
            "text/plain",
            &[],
            b"empty request",
        ));
    }
    let Ok(req_str) = std::str::from_utf8(req_buf) else {
        return RouteDecision::Immediate(build_http_response(
            "400 Bad Request",
            "text/plain",
            &[],
            b"invalid utf-8",
        ));
    };
    let Some(first_line) = req_str.lines().next() else {
        return RouteDecision::Immediate(build_http_response(
            "400 Bad Request",
            "text/plain",
            &[],
            b"malformed request",
        ));
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or("");

    if method != "GET" {
        return RouteDecision::Immediate(build_http_response(
            "405 Method Not Allowed",
            "text/plain",
            &[],
            b"only GET is supported",
        ));
    }

    if path == "/manifest" {
        let body = catalog.active_client_manifest_json();
        return RouteDecision::Immediate(build_http_response(
            "200 OK",
            "application/json",
            &[("Cache-Control", "no-cache")],
            body.as_bytes(),
        ));
    }

    if let Some(hash) = path.strip_prefix("/asset/") {
        // Strict 64-hex lookup rejects any path traversal (`..`, `/`, `\`, unknown hash).
        let Some(entry) = catalog.lookup_client_asset_by_hash(hash) else {
            return RouteDecision::Immediate(build_http_response(
                "404 Not Found",
                "text/plain",
                &[],
                b"asset not found in active manifest",
            ));
        };
        return RouteDecision::ReadAsset {
            hash: hash.to_owned(),
            rel_path: entry.rel_path.clone(),
            disk_path: entry.disk_path.clone(),
        };
    }

    RouteDecision::Immediate(build_http_response(
        "404 Not Found",
        "text/plain",
        &[],
        b"not found",
    ))
}

fn verify_asset_streaming_job(job: &AssetReadJob) -> AssetWorkerResult {
    use std::io::{Seek, SeekFrom};

    let Ok(mut file) = File::open(&job.disk_path) else {
        return AssetWorkerResult::Immediate(build_http_response(
            "404 Not Found",
            "text/plain",
            &[],
            b"asset file unavailable",
        ));
    };
    let mut hasher = blake3::Hasher::new();
    let mut chunk = [0u8; ASSET_READ_CHUNK_BYTES];
    let mut total_bytes: u64 = 0;
    {
        let mut limited = (&mut file).take((MAX_ASSET_FILE_BYTES as u64) + 1);
        loop {
            match limited.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n as u64);
                    if total_bytes > MAX_ASSET_FILE_BYTES as u64 {
                        return AssetWorkerResult::Immediate(build_http_response(
                            "413 Payload Too Large",
                            "text/plain",
                            &[],
                            b"asset exceeds maximum allowed size",
                        ));
                    }
                    hasher.update(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return AssetWorkerResult::Immediate(build_http_response(
                        "404 Not Found",
                        "text/plain",
                        &[],
                        b"asset file read failed",
                    ));
                }
            }
        }
    }

    let actual_hash = hasher.finalize().to_hex().to_string();
    if actual_hash != job.hash {
        tracing::warn!(
            expected = %job.hash,
            actual = %actual_hash,
            path = %job.rel_path,
            "refusing to serve asset whose disk contents changed since manifest hash"
        );
        return AssetWorkerResult::Immediate(build_http_response(
            "409 Conflict",
            "text/plain",
            &[],
            b"asset hash mismatch (run refresh/restart)",
        ));
    }
    if file.seek(SeekFrom::Start(0)).is_err() {
        return AssetWorkerResult::Immediate(build_http_response(
            "500 Internal Server Error",
            "text/plain",
            &[],
            b"asset seek failed",
        ));
    }

    let etag = format!("\"{}\"", job.hash);
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {total_bytes}\r\nConnection: close\r\nETag: {etag}\r\nX-Content-BLAKE3: {}\r\nCache-Control: public, max-age=31536000, immutable\r\n\r\n",
        job.hash
    )
    .into_bytes();

    AssetWorkerResult::VerifiedStream {
        headers,
        file,
        remaining: total_bytes,
    }
}

/// Client-side helper: fetches `GET /manifest` JSON from an [`AssetHttpServer`].
pub fn fetch_manifest(addr: SocketAddr) -> io::Result<String> {
    let (status, body) = http_get(addr, "/manifest")?;
    if status != 200 {
        return Err(io::Error::other(format!("HTTP {status} fetching manifest")));
    }
    String::from_utf8(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Client-side helper: downloads `/asset/<blake3_hex>` and verifies its BLAKE3 hash!
pub fn download_and_verify_asset(addr: SocketAddr, blake3_hex: &str) -> io::Result<Vec<u8>> {
    let (status, body) = http_get(addr, &format!("/asset/{blake3_hex}"))?;
    if status != 200 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("HTTP {status} downloading asset {blake3_hex}"),
        ));
    }
    let actual = blake3::hash(&body).to_hex().to_string();
    if actual != blake3_hex {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("BLAKE3 verification failed: expected {blake3_hex}, got {actual}"),
        ));
    }
    Ok(body)
}

/// Minimal pure-Rust HTTP/1.1 GET client returning `(status_code, body_bytes)`.
pub fn http_get(addr: SocketAddr, path: &str) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut resp = Vec::new();
    (&mut stream)
        .take((MAX_HTTP_CLIENT_RESP_BYTES as u64) + 1)
        .read_to_end(&mut resp)?;
    if resp.len() > MAX_HTTP_CLIENT_RESP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP response exceeds maximum allowed size",
        ));
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let header_str = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = header_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status code"))?;
    Ok((status, resp[split + 4..].to_vec()))
}

fn build_http_response(
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ip_bucket_table_full_admits_new_ips_without_clearing_active_limits() {
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let now = Instant::now();
        let throttled_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9));

        // Exhaust throttled_ip's 60-request burst.
        for _ in 0..60 {
            assert!(srv.allow_ip(throttled_ip, now));
        }
        assert!(!srv.allow_ip(throttled_ip, now));

        // Flood with MAX_TRACKED_HTTP_IPS + 200 distinct IPs.
        for i in 0..(MAX_TRACKED_HTTP_IPS + 200) {
            let decoy = IpAddr::V4(Ipv4Addr::new(
                10,
                ((i >> 16) & 0xFF) as u8,
                ((i >> 8) & 0xFF) as u8,
                (i & 0xFF) as u8,
            ));
            let _ = srv.allow_ip(decoy, now + Duration::from_millis(1));
        }

        // Existing throttled IP MUST STILL be rate-limited (table never cleared!).
        assert!(
            !srv.allow_ip(throttled_ip, now + Duration::from_millis(2)),
            "active rate limit must survive IP flood"
        );
        // Brand-new IP beyond MAX_TRACKED_HTTP_IPS is admitted (an idle entry is evicted), so a
        // source flood cannot lock legitimate new clients out.
        assert!(
            srv.allow_ip(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)),
                now + Duration::from_millis(2)
            ),
            "full bucket table must still admit a new source"
        );
        assert!(srv.ip_buckets.len() <= MAX_TRACKED_HTTP_IPS);
    }

    #[test]
    fn ipv6_sources_in_one_slash64_share_a_bucket() {
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let now = Instant::now();
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        for _ in 0..60 {
            assert!(srv.allow_ip(a, now));
        }
        // Different interface id, same /64: must hit the same exhausted bucket.
        assert!(!srv.allow_ip("2001:db8:1:2:ffff::9".parse().unwrap(), now));
        // A different /64 is independent.
        assert!(srv.allow_ip("2001:db8:1:3::1".parse().unwrap(), now));
        // IPv4-mapped addresses still collapse onto the IPv4 key.
        assert_eq!(
            limiter_key("::ffff:192.0.2.7".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))
        );
    }

    #[test]
    fn per_ip_open_connection_cap_and_accept_time_charge_and_read_deadline() {
        let cat_dir = std::env::temp_dir().join(format!("asset_http_cap_{}", std::process::id()));
        std::fs::create_dir_all(&cat_dir).unwrap();
        let catalog = ResourceCatalog::new(&cat_dir);
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let addr = srv.local_addr();
        let now = Instant::now();

        // 20 idle sockets from one IP: only MAX_PENDING_HTTP_CONNS_PER_IP may hold slots.
        let socks: Vec<TcpStream> = (0..20).map(|_| TcpStream::connect(addr).unwrap()).collect();
        for _ in 0..5 {
            srv.poll(&catalog, now);
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(srv.pending_count(), MAX_PENDING_HTTP_CONNS_PER_IP);

        // Each accepted connection was charged one token before any request byte was read
        // (burst is 60): exactly 60 - MAX tokens remain for this IP.
        let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let mut left = 0;
        while srv.allow_ip(loopback, now) {
            left += 1;
        }
        assert_eq!(left, 60 - MAX_PENDING_HTTP_CONNS_PER_IP);

        // Idle sockets never hold a slot past the read deadline.
        srv.poll(&catalog, now + CONN_DEADLINE + Duration::from_millis(1));
        assert_eq!(srv.pending_count(), 0);
        drop(socks);
        let _ = std::fs::remove_dir_all(&cat_dir);
    }
}

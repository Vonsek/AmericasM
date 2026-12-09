//! Authenticated non-blocking TCP RCON endpoint for `americasm-server`.
//!
//! Disabled unless `rcon_password` is configured! Uses per-session salted BLAKE3 MAC
//! (`session_key = blake3(salt || nonce || password)`) for challenge-response authentication
//! AND authenticates EVERY post-login command and response with monotonic sequence numbers
//! (preventing plaintext command replay & response forgery over LAN/WAN), alongside per-IP
//! brute-force rate limiting, per-connection command rate limits, and 60 s idle eviction.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use americasm_proto::generate_random_8;

use crate::security::TokenBucket;

/// Default local RCON bind address when `rcon_password` is configured.
pub const DEFAULT_RCON_BIND: &str = "127.0.0.1:30121";

const MAX_RCON_CLIENTS: usize = 8;
const MAX_RCON_ACCEPT_PER_POLL: usize = 16;
const MAX_TRACKED_RCON_IPS: usize = 2048;
const MAX_LINE_BYTES: usize = 1024;
const MAX_RCON_TX_BYTES: usize = 1024 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PRE_AUTH_PER_IP: usize = 2;
const MAX_AUTH_FAILURES_PER_MIN: u32 = 5;

#[cfg(test)]
const MIN_RCON_PASSWORD_LEN: usize = 8;
#[cfg(not(test))]
const MIN_RCON_PASSWORD_LEN: usize = 16;

struct RconConn {
    stream: TcpStream,
    peer: SocketAddr,
    challenge: [u8; 16],
    session_key: [u8; 32],
    authenticated: bool,
    connected_at: Instant,
    next_rx_seq: u64,
    rx_buf: Vec<u8>,
    tx_buf: Vec<u8>,
    tx_offset: usize,
    close_after_flush: bool,
    cmd_bucket: TokenBucket,
    last_active: Instant,
}

impl RconConn {
    fn queue_tx(&mut self, bytes: &[u8]) -> bool {
        let unread = self.tx_buf.len().saturating_sub(self.tx_offset);
        if unread.saturating_add(bytes.len()) > MAX_RCON_TX_BYTES {
            return false;
        }
        if self.tx_offset > 0 && self.tx_offset == self.tx_buf.len() {
            self.tx_buf.clear();
            self.tx_offset = 0;
        }
        self.tx_buf.extend_from_slice(bytes);
        true
    }

    /// Incrementally flushes queued outbound bytes without ever blocking or truncating on `WouldBlock`.
    /// Returns `false` if the socket errored or closed and should be removed.
    fn flush_tx(&mut self) -> bool {
        while self.tx_offset < self.tx_buf.len() {
            match self.stream.write(&self.tx_buf[self.tx_offset..]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.tx_offset += n;
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(_) => return false,
            }
        }
        if self.tx_offset >= self.tx_buf.len() {
            self.tx_buf.clear();
            self.tx_offset = 0;
            if self.close_after_flush {
                return false;
            }
        }
        true
    }
}

struct AuthFailureWindow {
    count: u32,
    window_start: Instant,
}

/// Non-blocking TCP RCON listener polled inside [`crate::Server::step`].
pub struct RconServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    password: String,
    conns: Vec<RconConn>,
    auth_failures: HashMap<IpAddr, AuthFailureWindow>,
}

impl RconServer {
    /// Binds a non-blocking TCP RCON listener authenticated with `password`.
    ///
    /// Rejects empty or weak passwords (`< 16` chars in production, `< 8` in unit tests).
    pub fn bind(bind_addr: &str, password: &str) -> io::Result<Self> {
        let trimmed = password.trim();
        if trimmed.len() < MIN_RCON_PASSWORD_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("RCON password must be at least {MIN_RCON_PASSWORD_LEN} characters"),
            ));
        }
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        Ok(Self {
            listener,
            local_addr,
            password: password.to_owned(),
            conns: Vec::new(),
            auth_failures: HashMap::new(),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Accepts pending connections, completes challenge/HMAC auth, and runs authenticated
    /// console lines through `exec_line`.
    pub fn poll<F>(&mut self, now: Instant, mut exec_line: F) -> bool
    where
        F: FnMut(&str) -> (String, bool),
    {
        // 1. Accept new TCP connections (bounded per poll, non-blocking before any write).
        for _ in 0..MAX_RCON_ACCEPT_PER_POLL {
            match self.listener.accept() {
                Ok((mut stream, peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let peer_ip = crate::bans::canonicalize_ip(peer.ip());
                    if self.is_ip_locked_out(peer_ip, now) {
                        let _ = stream.write_all(b"ERR rate_limited\n");
                        continue;
                    }
                    let ip_pre_auth = self
                        .conns
                        .iter()
                        .filter(|c| {
                            !c.authenticated && crate::bans::canonicalize_ip(c.peer.ip()) == peer_ip
                        })
                        .count();
                    if ip_pre_auth >= MAX_PRE_AUTH_PER_IP {
                        let _ = stream.write_all(b"ERR too_many_pre_auth\n");
                        continue;
                    }
                    if self.conns.len() >= MAX_RCON_CLIENTS {
                        // Evict the oldest unauthenticated peer so unauthenticated sockets can
                        // never permanently starve real administrators.
                        if let Some((evict_idx, _)) = self
                            .conns
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| !c.authenticated)
                            .min_by_key(|(_, c)| c.connected_at)
                        {
                            self.conns.swap_remove(evict_idx);
                        } else {
                            let _ = stream.write_all(b"ERR too_many_connections\n");
                            continue;
                        }
                    }
                    let (Ok(challenge), Ok(salt)) = (make_challenge(), make_challenge()) else {
                        tracing::error!(
                            "OS CSPRNG failure generating RCON challenge; rejecting peer"
                        );
                        let _ = stream.write_all(b"ERR rng_unavailable\n");
                        continue;
                    };
                    let session_key = derive_rcon_session_key(&salt, &challenge, &self.password);
                    let greeting = format!(
                        "CHALLENGE {} {}\n",
                        encode_hex(&challenge),
                        encode_hex(&salt)
                    );
                    let mut conn = RconConn {
                        stream,
                        peer,
                        challenge,
                        session_key,
                        authenticated: false,
                        connected_at: now,
                        next_rx_seq: 1,
                        rx_buf: Vec::with_capacity(256),
                        tx_buf: Vec::with_capacity(256),
                        tx_offset: 0,
                        close_after_flush: false,
                        cmd_bucket: TokenBucket::new(10.0, 5.0, now),
                        last_active: now,
                    };
                    if !conn.queue_tx(greeting.as_bytes()) || !conn.flush_tx() {
                        continue;
                    }
                    self.conns.push(conn);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        // 2. Service existing connections.
        let mut quit_requested = false;
        let mut idx = 0usize;
        while idx < self.conns.len() {
            let expired_pre_auth = !self.conns[idx].authenticated
                && now.saturating_duration_since(self.conns[idx].connected_at) >= PRE_AUTH_TIMEOUT;
            let expired_idle =
                now.saturating_duration_since(self.conns[idx].last_active) >= IDLE_TIMEOUT;
            if expired_pre_auth || expired_idle {
                self.conns.swap_remove(idx);
                continue;
            }

            let mut closed = !self.conns[idx].flush_tx();
            let mut tmp = [0u8; 512];
            while !closed && !self.conns[idx].close_after_flush {
                match self.conns[idx].stream.read(&mut tmp) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        if self.conns[idx].authenticated {
                            self.conns[idx].last_active = now;
                        }
                        if self.conns[idx].rx_buf.len().saturating_add(n) > MAX_LINE_BYTES * 2 {
                            let _ = self.conns[idx].queue_tx(b"ERR line_too_long\n");
                            self.conns[idx].close_after_flush = true;
                            break;
                        }
                        self.conns[idx].rx_buf.extend_from_slice(&tmp[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }

            // Process complete newline-delimited lines.
            while !closed && !self.conns[idx].close_after_flush {
                let Some(nl) = self.conns[idx].rx_buf.iter().position(|&b| b == b'\n') else {
                    break;
                };
                let raw_line: Vec<u8> = self.conns[idx].rx_buf.drain(..=nl).collect();
                let Ok(line_str) = std::str::from_utf8(&raw_line) else {
                    let _ = self.conns[idx].queue_tx(b"ERR invalid_utf8\n");
                    self.conns[idx].close_after_flush = true;
                    break;
                };
                let line = line_str.trim();
                if line.is_empty() {
                    continue;
                }

                if !self.conns[idx].authenticated {
                    let peer_ip = crate::bans::canonicalize_ip(self.conns[idx].peer.ip());
                    let challenge = self.conns[idx].challenge;
                    let session_key = self.conns[idx].session_key;
                    let expected = compute_rcon_mac(&session_key, &challenge);
                    let supplied = line
                        .strip_prefix("AUTH ")
                        .or_else(|| line.strip_prefix("auth "))
                        .map(str::trim)
                        .and_then(decode_hex_32);

                    match supplied {
                        Some(mac)
                            if blake3::Hash::from_bytes(expected)
                                == blake3::Hash::from_bytes(mac) =>
                        {
                            self.conns[idx].authenticated = true;
                            self.conns[idx].next_rx_seq = 1;
                            tracing::info!(security_event = "rcon_auth_ok", peer = %self.conns[idx].peer, "RCON client authenticated");
                            if !self.conns[idx].queue_tx(b"OK authenticated\n") {
                                closed = true;
                            }
                        }
                        _ => {
                            self.record_auth_failure(peer_ip, now);
                            tracing::warn!(security_event = "rcon_auth_failed", peer = %self.conns[idx].peer, "rejected invalid RCON authentication");
                            let _ = self.conns[idx].queue_tx(b"ERR auth_failed\n");
                            self.conns[idx].close_after_flush = true;
                        }
                    }
                } else {
                    if !self.conns[idx].cmd_bucket.allow(1.0, now) {
                        if !self.conns[idx].queue_tx(b"ERR rate_limited\n") {
                            closed = true;
                        }
                        continue;
                    }
                    let Some((seq, supplied_mac, cmd_text)) = parse_signed_cmd_line(line) else {
                        if !self.conns[idx].queue_tx(b"ERR mac_required\n") {
                            closed = true;
                        }
                        continue;
                    };
                    if seq != self.conns[idx].next_rx_seq {
                        if !self.conns[idx].queue_tx(b"ERR replay_or_bad_seq\n") {
                            closed = true;
                        }
                        continue;
                    }
                    let session_key = self.conns[idx].session_key;
                    let expected_mac =
                        compute_rcon_frame_mac(&session_key, b"C2S", seq, cmd_text.as_bytes());
                    if blake3::Hash::from_bytes(expected_mac)
                        != blake3::Hash::from_bytes(supplied_mac)
                    {
                        let peer_ip = crate::bans::canonicalize_ip(self.conns[idx].peer.ip());
                        self.record_auth_failure(peer_ip, now);
                        tracing::warn!(security_event = "rcon_cmd_mac_failed", peer = %self.conns[idx].peer, seq, "rejected forged RCON command; disconnecting");
                        let _ = self.conns[idx].queue_tx(b"ERR bad_mac\n");
                        self.conns[idx].close_after_flush = true;
                        break;
                    }
                    let Some(next_seq) = seq.checked_add(1) else {
                        let _ = self.conns[idx].queue_tx(b"ERR seq_exhausted\n");
                        self.conns[idx].close_after_flush = true;
                        break;
                    };
                    self.conns[idx].next_rx_seq = next_seq;
                    self.conns[idx].last_active = now;
                    let (output, should_quit) = exec_line(cmd_text);
                    if should_quit {
                        quit_requested = true;
                    }
                    let resp_mac =
                        compute_rcon_frame_mac(&session_key, b"S2C", seq, output.as_bytes());
                    let resp = format!("OK {seq} {}\n{output}\nEND\n", encode_hex(&resp_mac));
                    if !self.conns[idx].queue_tx(resp.as_bytes()) {
                        closed = true;
                    }
                }
            }

            if !closed && !self.conns[idx].flush_tx() {
                closed = true;
            }

            if closed {
                self.conns.swap_remove(idx);
            } else {
                idx += 1;
            }
        }

        // Prune expired IP failure windows.
        self.auth_failures
            .retain(|_, w| now.saturating_duration_since(w.window_start) < Duration::from_secs(60));

        quit_requested
    }

    fn is_ip_locked_out(&self, ip: IpAddr, now: Instant) -> bool {
        self.auth_failures.get(&ip).is_some_and(|w| {
            now.saturating_duration_since(w.window_start) < Duration::from_secs(60)
                && w.count >= MAX_AUTH_FAILURES_PER_MIN
        })
    }

    fn record_auth_failure(&mut self, ip: IpAddr, now: Instant) {
        if self.auth_failures.len() >= MAX_TRACKED_RCON_IPS && !self.auth_failures.contains_key(&ip)
        {
            self.auth_failures.retain(|_, w| {
                now.saturating_duration_since(w.window_start) < Duration::from_secs(60)
            });
            if self.auth_failures.len() >= MAX_TRACKED_RCON_IPS {
                return;
            }
        }
        let entry = self
            .auth_failures
            .entry(ip)
            .or_insert_with(|| AuthFailureWindow {
                count: 0,
                window_start: now,
            });
        if now.saturating_duration_since(entry.window_start) >= Duration::from_secs(60) {
            entry.count = 0;
            entry.window_start = now;
        }
        entry.count = entry.count.saturating_add(1);
    }
}

/// Lightweight blocking RCON client helper for CLI admin tools & integration tests.
pub struct RconClient {
    reader: BufReader<TcpStream>,
    session_key: [u8; 32],
    next_seq: u64,
}

impl RconClient {
    /// Connects to an RCON endpoint and completes salted BLAKE3 challenge-response auth.
    pub fn connect_and_auth(addr: SocketAddr, password: &str) -> io::Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut reader = BufReader::new(stream);

        let mut challenge_line = String::new();
        reader.read_line(&mut challenge_line)?;
        let rest = challenge_line
            .trim()
            .strip_prefix("CHALLENGE ")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, challenge_line.trim()))?;
        let mut parts = rest.split_whitespace();
        let challenge_hex = parts
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing RCON challenge"))?;
        let salt_hex = parts
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing RCON salt"))?;
        let challenge = decode_hex_16(challenge_hex)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad RCON challenge"))?;
        let salt = decode_hex_16(salt_hex)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad RCON salt"))?;

        let session_key = derive_rcon_session_key(&salt, &challenge, password);
        let mac = compute_rcon_mac(&session_key, &challenge);
        let auth_cmd = format!("AUTH {}\n", encode_hex(&mac));
        reader.get_mut().write_all(auth_cmd.as_bytes())?;

        let mut auth_resp = String::new();
        reader.read_line(&mut auth_resp)?;
        if !auth_resp.starts_with("OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                auth_resp.trim().to_owned(),
            ));
        }
        Ok(Self {
            reader,
            session_key,
            next_seq: 1,
        })
    }

    /// Sends one per-session BLAKE3-MAC-authenticated command and verifies the response MAC.
    pub fn command(&mut self, cmd: &str) -> io::Result<String> {
        let seq = self.next_seq;
        let trimmed = cmd.trim();
        let cmd_mac = compute_rcon_frame_mac(&self.session_key, b"C2S", seq, trimmed.as_bytes());
        let line = format!("CMD {seq} {} {trimmed}\n", encode_hex(&cmd_mac));
        self.reader.get_mut().write_all(line.as_bytes())?;
        self.next_seq = seq.saturating_add(1);

        let mut header = String::new();
        self.reader.read_line(&mut header)?;
        let header_trim = header.trim();
        let Some(ok_rest) = header_trim.strip_prefix("OK ") else {
            return Err(io::Error::other(header_trim.to_owned()));
        };
        let mut hparts = ok_rest.split_whitespace();
        let resp_seq = hparts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad RCON response seq"))?;
        let resp_mac = hparts
            .next()
            .and_then(decode_hex_32)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad RCON response MAC"))?;
        if resp_seq != seq {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RCON response sequence mismatch",
            ));
        }

        let mut lines = Vec::new();
        loop {
            let mut l = String::new();
            let n = self.reader.read_line(&mut l)?;
            if n == 0 {
                break;
            }
            let trimmed_line = l.trim_end_matches(['\r', '\n']);
            if trimmed_line == "END" {
                break;
            }
            lines.push(trimmed_line.to_owned());
        }
        let output = lines.join("\n");
        let expected_resp_mac =
            compute_rcon_frame_mac(&self.session_key, b"S2C", seq, output.as_bytes());
        if blake3::Hash::from_bytes(expected_resp_mac) != blake3::Hash::from_bytes(resp_mac) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RCON response MAC verification failed",
            ));
        }
        Ok(output)
    }
}

/// Returns true when every address `bind_addr` resolves to is loopback. Unresolvable input
/// returns false so the caller treats it as remote (audit rcon-01).
pub fn rcon_bind_is_loopback(bind_addr: &str) -> bool {
    use std::net::ToSocketAddrs;
    let Ok(addrs) = bind_addr.to_socket_addrs() else {
        return false;
    };
    let mut any = false;
    for addr in addrs {
        if !addr.ip().is_loopback() {
            return false;
        }
        any = true;
    }
    any
}

/// Derives a 32-byte BLAKE3 RCON base key from the configured password.
pub fn derive_rcon_key(password: &str) -> [u8; 32] {
    blake3::derive_key("LMP2 v2 RCON authentication key", password.as_bytes())
}

/// Derives a unique per-session 32-byte BLAKE3 key: `blake3(salt || nonce || password)`.
pub fn derive_rcon_session_key(salt: &[u8; 16], nonce: &[u8; 16], password: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(salt);
    h.update(nonce);
    h.update(password.as_bytes());
    *h.finalize().as_bytes()
}

/// Computes the BLAKE3 keyed MAC over a 16-byte RCON challenge nonce.
pub fn compute_rcon_mac(key: &[u8; 32], challenge: &[u8; 16]) -> [u8; 32] {
    *blake3::keyed_hash(key, challenge).as_bytes()
}

/// Computes a direction- and sequence-bound BLAKE3 MAC for a post-login RCON command/response.
pub fn compute_rcon_frame_mac(
    session_key: &[u8; 32],
    direction: &[u8; 3],
    seq: u64,
    payload: &[u8],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new_keyed(session_key);
    h.update(direction);
    h.update(&seq.to_le_bytes());
    h.update(payload);
    *h.finalize().as_bytes()
}

fn parse_signed_cmd_line(line: &str) -> Option<(u64, [u8; 32], &str)> {
    let rest = line.strip_prefix("CMD ")?;
    let (seq_str, after_seq) = rest.split_once(' ')?;
    let seq = seq_str.parse::<u64>().ok()?;
    let (mac_hex, cmd_text) = after_seq.split_once(' ')?;
    let mac = decode_hex_32(mac_hex)?;
    let cmd = cmd_text.trim();
    if cmd.is_empty() {
        return None;
    }
    Some((seq, mac, cmd))
}

fn make_challenge() -> io::Result<[u8; 16]> {
    let a = generate_random_8().map_err(|e| io::Error::other(e.to_string()))?;
    let b = generate_random_8().map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&a);
    out[8..].copy_from_slice(&b);
    Ok(out)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = (hex_val(b[i * 2])? << 4) | hex_val(b[i * 2 + 1])?;
    }
    Some(out)
}

fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = (hex_val(b[i * 2])? << 4) | hex_val(b[i * 2 + 1])?;
    }
    Some(out)
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;

    #[test]
    fn salted_rcon_mac_authenticates_commands_and_rejects_replay_and_forgery() {
        let k1 = derive_rcon_session_key(&[1u8; 16], &[2u8; 16], "pw");
        let k2 = derive_rcon_session_key(&[3u8; 16], &[2u8; 16], "pw");
        let k3 = derive_rcon_session_key(&[1u8; 16], &[4u8; 16], "pw");
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);

        let mut server = RconServer::bind("127.0.0.1:0", "salted-secret").expect("bind rcon");
        let addr = server.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                server.poll(Instant::now(), |cmd| (format!("echo:{cmd}"), false));
                thread::sleep(Duration::from_millis(2));
            }
        });

        // 1. Standard RconClient verifies salted auth + per-command & per-response MACs.
        let mut client = RconClient::connect_and_auth(addr, "salted-secret").expect("auth ok");
        assert_eq!(client.command("status").unwrap(), "echo:status");
        assert_eq!(client.command("players").unwrap(), "echo:players");

        // 2. Raw TCP adversarial client tests plaintext rejection, forged MAC rejection, and replay rejection!
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);

        let mut challenge_line = String::new();
        reader.read_line(&mut challenge_line).unwrap();
        let mut parts = challenge_line
            .trim()
            .strip_prefix("CHALLENGE ")
            .unwrap()
            .split_whitespace();
        let challenge = decode_hex_16(parts.next().unwrap()).unwrap();
        let salt = decode_hex_16(parts.next().unwrap()).unwrap();
        let sk = derive_rcon_session_key(&salt, &challenge, "salted-secret");

        let auth_mac = compute_rcon_mac(&sk, &challenge);
        reader
            .get_mut()
            .write_all(format!("AUTH {}\n", encode_hex(&auth_mac)).as_bytes())
            .unwrap();
        let mut auth_resp = String::new();
        reader.read_line(&mut auth_resp).unwrap();
        assert!(auth_resp.starts_with("OK "));

        // Unsigned plaintext command MUST be rejected!
        reader.get_mut().write_all(b"status\n").unwrap();
        let mut plain_resp = String::new();
        reader.read_line(&mut plain_resp).unwrap();
        assert_eq!(plain_resp.trim(), "ERR mac_required");

        // Valid signed CMD 1 succeeds AND returns a valid S2C MAC!
        let cmd1_mac = compute_rcon_frame_mac(&sk, b"C2S", 1, b"status");
        let cmd1_wire = format!("CMD 1 {} status\n", encode_hex(&cmd1_mac));
        reader.get_mut().write_all(cmd1_wire.as_bytes()).unwrap();
        let mut ok_hdr = String::new();
        let mut body_line = String::new();
        let mut end_line = String::new();
        reader.read_line(&mut ok_hdr).unwrap();
        reader.read_line(&mut body_line).unwrap();
        reader.read_line(&mut end_line).unwrap();
        assert!(ok_hdr.starts_with("OK 1 "), "hdr={ok_hdr}");
        assert_eq!(body_line.trim(), "echo:status");
        assert_eq!(end_line.trim(), "END");

        // Replaying the EXACT valid CMD 1 wire line MUST be rejected!
        reader.get_mut().write_all(cmd1_wire.as_bytes()).unwrap();
        let mut replay_resp = String::new();
        reader.read_line(&mut replay_resp).unwrap();
        assert_eq!(replay_resp.trim(), "ERR replay_or_bad_seq");

        // Forged MAC on CMD 2 MUST be rejected AND disconnect the peer immediately!
        reader
            .get_mut()
            .write_all(format!("CMD 2 {} status\n", "00".repeat(32)).as_bytes())
            .unwrap();
        let mut forged_resp = String::new();
        reader.read_line(&mut forged_resp).unwrap();
        assert_eq!(forged_resp.trim(), "ERR bad_mac");

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn nonblocking_rcon_delivers_256kib_response_without_truncation() {
        let big_payload = "X".repeat(256 * 1024);
        let expected = big_payload.clone();
        let mut server = RconServer::bind("127.0.0.1:0", "big-resp-pw").expect("bind");
        let addr = server.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                server.poll(Instant::now(), |_| (big_payload.clone(), false));
                thread::sleep(Duration::from_millis(1));
            }
        });

        let mut client = RconClient::connect_and_auth(addr, "big-resp-pw").expect("auth");
        let got = client
            .command("dump")
            .expect("256 KiB response must verify MAC intact");
        assert_eq!(got.len(), expected.len());
        assert_eq!(got, expected);

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn bind_rejects_empty_or_short_password() {
        assert!(RconServer::bind("127.0.0.1:0", "").is_err());
        assert!(RconServer::bind("127.0.0.1:0", "   ").is_err());
        assert!(RconServer::bind("127.0.0.1:0", "short").is_err());
    }

    #[test]
    fn unauthenticated_newline_keepalive_expires_at_pre_auth_timeout() {
        let mut server = RconServer::bind("127.0.0.1:0", "preauth-timeout-pw").expect("bind");
        let addr = server.local_addr();
        let t0 = Instant::now();
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_nonblocking(true).unwrap();

        server.poll(t0, |_| (String::new(), false));
        assert_eq!(server.conns.len(), 1);

        // Sending empty newlines MUST NOT extend PRE_AUTH_TIMEOUT!
        let _ = s.write_all(b"\n\n");
        server.poll(t0 + Duration::from_secs(3), |_| (String::new(), false));
        assert_eq!(server.conns.len(), 1);
        let _ = s.write_all(b"\n");
        server.poll(t0 + PRE_AUTH_TIMEOUT + Duration::from_millis(10), |_| {
            (String::new(), false)
        });
        assert_eq!(
            server.conns.len(),
            0,
            "unauthenticated peer must expire at PRE_AUTH_TIMEOUT despite newlines"
        );
    }

    #[test]
    fn post_auth_bad_mac_disconnects_immediately() {
        let mut server = RconServer::bind("127.0.0.1:0", "bad-mac-disconnect").expect("bind");
        let addr = server.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                server.poll(Instant::now(), |_| ("ok".to_owned(), false));
                thread::sleep(Duration::from_millis(2));
            }
        });

        let mut client = RconClient::connect_and_auth(addr, "bad-mac-disconnect").expect("auth");
        // Send a forged MAC on seq=1 directly on the raw TCP socket.
        client
            .reader
            .get_mut()
            .write_all(
                b"CMD 1 0000000000000000000000000000000000000000000000000000000000000000 status\n",
            )
            .unwrap();
        let mut resp = String::new();
        client.reader.read_line(&mut resp).unwrap();
        assert!(resp.contains("ERR bad_mac"), "got: {resp}");
        // Server must close the connection immediately after flushing ERR bad_mac.
        let mut eof_buf = String::new();
        let n = client.reader.read_line(&mut eof_buf).unwrap_or(0);
        assert_eq!(n, 0, "connection must be closed after forged post-auth MAC");

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn rcon_bind_loopback_detection() {
        assert!(rcon_bind_is_loopback("127.0.0.1:30121"));
        assert!(rcon_bind_is_loopback("[::1]:30121"));
        assert!(!rcon_bind_is_loopback("0.0.0.0:30121"));
        assert!(!rcon_bind_is_loopback("192.168.1.20:30121"));
        assert!(!rcon_bind_is_loopback("not-an-address"));
    }
}

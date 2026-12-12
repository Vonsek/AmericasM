//! Direct Connect `ip:port` validation and live UDP RTT ping probe.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use americasm_proto::{
    DEFAULT_PORT, Lmp2Frame, ServerProfile, encode_discover_request, generate_random_8,
    parse_lmp2_frame,
};

use crate::BrowserError;

/// Normalized Direct Connect endpoint ready for `ClientTransport::connect`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectConnectTarget {
    pub host: String,
    pub port: u16,
    pub endpoint: String,
}

/// Live UDP ping probe result returned by [`ping_server_udp`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerPingResult {
    pub addr: SocketAddr,
    pub name: String,
    pub profile: ServerProfile,
    pub players: u16,
    pub max_players: u16,
    pub rtt_ms: u32,
}

/// Validates and normalizes a Direct Connect string (`host`, `host:port`, `1.2.3.4:30120`, `[::1]:30120`).
///
/// Defaults port to `30120` when omitted. Rejects empty strings, whitespace, control characters,
/// URLs with paths/schemes (unless stripped `cta://`), or port `0`.
pub fn validate_direct_connect(raw: &str) -> Result<DirectConnectTarget, BrowserError> {
    let mut s = raw.trim();
    if let Some(stripped) = s.strip_prefix("cta://") {
        s = stripped;
    }
    if s.is_empty()
        || s.len() > 255
        || s.chars().any(|c| c.is_whitespace() || (c as u32) < 0x20)
        || s.contains('/')
        || s.contains('\\')
        || s.contains('@')
    {
        return Err(BrowserError::InvalidEndpoint(raw.to_owned()));
    }

    let (host, port) = if let Some(after_open) = s.strip_prefix('[') {
        let Some((ipv6, rest)) = after_open.split_once(']') else {
            return Err(BrowserError::InvalidEndpoint(raw.to_owned()));
        };
        if ipv6.is_empty() {
            return Err(BrowserError::InvalidEndpoint(raw.to_owned()));
        }
        let port = if rest.is_empty() {
            DEFAULT_PORT
        } else if let Some(p_str) = rest.strip_prefix(':') {
            parse_nonzero_port(p_str, raw)?
        } else {
            return Err(BrowserError::InvalidEndpoint(raw.to_owned()));
        };
        (format!("[{ipv6}]"), port)
    } else if let Some((h, p_str)) = s.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return Err(BrowserError::InvalidEndpoint(raw.to_owned()));
        }
        let port = parse_nonzero_port(p_str, raw)?;
        (h.to_owned(), port)
    } else {
        (s.to_owned(), DEFAULT_PORT)
    };

    let endpoint = format!("{host}:{port}");
    Ok(DirectConnectTarget {
        host,
        port,
        endpoint,
    })
}

/// Resolves `endpoint` and measures live UDP RTT & server metadata via LMP2 Discover probe.
pub fn ping_server_udp(
    endpoint: &str,
    timeout: Duration,
) -> Result<ServerPingResult, BrowserError> {
    let target = validate_direct_connect(endpoint)?;
    let addr = target
        .endpoint
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| BrowserError::InvalidEndpoint(endpoint.to_owned()))?;

    let bind_addr = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr)?;
    sock.set_read_timeout(Some(timeout))?;
    let nonce = generate_random_8().unwrap_or([0x50, 0x49, 0x4e, 0x47, 1, 2, 3, 4]);
    let req = encode_discover_request(nonce);

    let sent_at = Instant::now();
    sock.send_to(&req, addr)?;

    let mut buf = [0u8; 512];
    let deadline = sent_at + timeout;
    loop {
        // Shrink the read timeout to the time left so a stray datagram near the deadline
        // cannot grant a whole extra `timeout`.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        sock.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        match sock.recv_from(&mut buf) {
            Ok((len, src)) => {
                if let Ok(Lmp2Frame::DiscoverResponse {
                    nonce: resp_nonce,
                    profile,
                    players,
                    max_players,
                    name,
                }) = parse_lmp2_frame(&buf[..len])
                    && resp_nonce == nonce
                {
                    let rtt_ms = sent_at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                    return Ok(ServerPingResult {
                        addr: src,
                        name,
                        profile,
                        players,
                        max_players,
                        rtt_ms,
                    });
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(e) => return Err(BrowserError::Io(e)),
        }
    }
    Err(BrowserError::Timeout)
}

fn parse_nonzero_port(s: &str, raw: &str) -> Result<u16, BrowserError> {
    let p = s
        .parse::<u16>()
        .map_err(|_| BrowserError::InvalidEndpoint(raw.to_owned()))?;
    if p == 0 {
        return Err(BrowserError::InvalidEndpoint(raw.to_owned()));
    }
    Ok(p)
}

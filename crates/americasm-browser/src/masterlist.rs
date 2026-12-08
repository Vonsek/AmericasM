//! Pure-Rust HTTP/1.1 client for fetching server listings from `americasm-masterlist` (`GET /v1/servers`).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use americasm_proto::{DEFAULT_MASTERLIST_PORT, ServerListing, parse_server_listings_json};

use crate::BrowserError;

/// Hard response size cap (2 MiB) to prevent unbounded memory usage from untrusted masterlists.
pub const MAX_MASTERLIST_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Fetches the active server listing array from `<base_url>/v1/servers`.
pub fn fetch_masterlist_servers(
    base_url: &str,
    timeout: Duration,
) -> Result<Vec<ServerListing>, BrowserError> {
    let (host_port, base_path) = parse_http_base_url(base_url)?;
    let addr = host_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| BrowserError::InvalidMasterlistUrl(base_url.to_owned()))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let path = format!("{}/v1/servers", base_path.trim_end_matches('/'));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > MAX_MASTERLIST_RESPONSE_BYTES {
                    return Err(BrowserError::ResponseTooLarge {
                        max: MAX_MASTERLIST_RESPONSE_BYTES,
                    });
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(BrowserError::Io(e)),
        }
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            BrowserError::MalformedResponse("missing HTTP header terminator".to_owned())
        })?;
    let header_str = std::str::from_utf8(&raw[..split])
        .map_err(|_| BrowserError::MalformedResponse("non-UTF8 HTTP headers".to_owned()))?;
    let status = header_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| BrowserError::MalformedResponse("missing HTTP status code".to_owned()))?;
    if status != 200 {
        return Err(BrowserError::HttpStatus { status });
    }

    let body = std::str::from_utf8(&raw[split + 4..])
        .map_err(|_| BrowserError::MalformedResponse("non-UTF8 JSON body".to_owned()))?;
    parse_server_listings_json(body).map_err(|e| BrowserError::MalformedResponse(e.to_owned()))
}

fn parse_http_base_url(url: &str) -> Result<(String, String), BrowserError> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
    }
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if trimmed.contains("://") {
        return Err(BrowserError::InvalidMasterlistUrl(format!(
            "only http:// masterlists supported by built-in client: '{url}'"
        )));
    } else {
        trimmed
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
        || path.contains('?')
        || path.contains('#')
    {
        return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
    }

    let host_port = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        };
        if ipv6.is_empty() {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        }
        if tail.is_empty() {
            format!("[{ipv6}]:{DEFAULT_MASTERLIST_PORT}")
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let port = port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| BrowserError::InvalidMasterlistUrl(url.to_owned()))?;
            format!("[{ipv6}]:{port}")
        } else {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        }
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        }
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| BrowserError::InvalidMasterlistUrl(url.to_owned()))?;
        format!("{host}:{port}")
    } else {
        format!("{authority}:{DEFAULT_MASTERLIST_PORT}")
    };
    Ok((host_port, path.to_owned()))
}

//! Showcase (icon and banner URLs) of a server reached by address (Direct Connect, saved or
//! recent), read from the server's own `GET /info.json`. The page is fetched over plain HTTP from
//! the address the player chose (LAN and private addresses have no certificate); the image URLs
//! inside it still go through the usual public-`https://` media rules before anything is drawn.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use americasm_proto::ServerMetadata;

/// Largest `/info.json` accepted (the server embeds its icon as base64 in it).
const MAX_INFO_BYTES: usize = 1 << 20;

/// Splits a plain `host:port` endpoint; anything else (join links, schemes, paths) is `None`.
fn host_port(endpoint: &str) -> Option<(&str, u16)> {
    let e = endpoint.trim();
    if e.is_empty() || e.contains(['/', '@', '\\', ' ', '?', '#']) {
        return None;
    }
    let (host, port) = e.rsplit_once(':')?;
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    if host.is_empty() || host.contains(['<', '>', '"', '\'', '\r', '\n']) {
        return None;
    }
    Some((host, port))
}

/// Pulls the sanitized showcase out of an HTTP response (headers + `/info.json` body).
pub fn parse_info_response(raw: &[u8]) -> Option<ServerMetadata> {
    let text = std::str::from_utf8(raw).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.lines().next()?;
    if !status.split_whitespace().nth(1).is_some_and(|c| c == "200") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_owned);
    let meta = ServerMetadata {
        icon_url: get("icon_url"),
        banner_url: get("banner_url"),
        description: get("description"),
        website: get("website"),
        discord: get("discord"),
    }
    .sanitized();
    meta.is_any_some().then_some(meta)
}

/// Fetches `http://<endpoint>/info.json`. No redirects, bounded size and time.
pub fn fetch_direct_showcase(endpoint: &str, timeout: Duration) -> Option<ServerMetadata> {
    let (host, port) = host_port(endpoint)?;
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let req = format!(
        "GET /info.json HTTP/1.0\r\nHost: {host}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream
        .take(MAX_INFO_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_INFO_BYTES {
        return None;
    }
    parse_info_response(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branding_and_drops_unsafe_urls() {
        let ok = b"HTTP/1.0 200 OK\r\n\r\n{\"icon_url\":\"https://cdn.example.com/i.png\",\"banner_url\":\"http://x.example.com/b.png\",\"vars\":{}}";
        let m = parse_info_response(ok).expect("branding");
        assert_eq!(m.icon_url.as_deref(), Some("https://cdn.example.com/i.png"));
        assert_eq!(m.banner_url, None);
    }

    #[test]
    fn nothing_without_branding_or_on_error() {
        assert!(parse_info_response(b"HTTP/1.0 200 OK\r\n\r\n{\"vars\":{}}").is_none());
        assert!(parse_info_response(b"HTTP/1.0 404 Not Found\r\n\r\n{\"icon_url\":\"https://a.example.com/i.png\"}").is_none());
    }

    #[test]
    fn only_plain_host_port() {
        assert_eq!(host_port("192.168.1.20:30120"), Some(("192.168.1.20", 30120)));
        assert!(host_port("americasm://join/abc").is_none());
        assert!(host_port("host:0").is_none());
        assert!(host_port("user@host:1").is_none());
    }
}

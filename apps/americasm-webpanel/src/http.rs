//! Pure-Rust HTTP/1.1 response builders, strict security headers, JSON helpers, and upstream proxy client.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Strict Content-Security-Policy applied to all SPA HTML/JS/CSS responses (`default-src 'self'`).
pub const STRICT_CSP_HEADER: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// Maximum upstream HTTP response size accepted by the reverse proxy (1 MiB).
const MAX_UPSTREAM_RESP_BYTES: usize = 1024 * 1024;

/// Tight loopback timeout for proxying to `americasm-server` / `americasm-masterlist`.
const UPSTREAM_TIMEOUT: Duration = Duration::from_millis(750);

/// Builds an HTTP/1.1 response with strict CSP and anti-clickjacking/anti-sniff headers.
pub fn build_http_response(
    status: u16,
    content_type: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> Vec<u8> {
    let reason = status_reason(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Security-Policy: {STRICT_CSP_HEADER}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n"
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));

    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body.as_bytes());
    out
}

/// Builds an HTTP/1.1 binary response (e.g. self-hosted WOFF2 fonts) with strict CSP and custom `Cache-Control`.
pub fn build_binary_http_response(
    status: u16,
    content_type: &str,
    cache_control: &str,
    body: &[u8],
) -> Vec<u8> {
    let reason = status_reason(status);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Security-Policy: {STRICT_CSP_HEADER}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: {cache_control}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    out
}

pub fn build_json_response(status: u16, json_body: &str) -> Vec<u8> {
    build_http_response(status, "application/json; charset=utf-8", json_body, &[])
}

pub fn build_json_response_with_headers(
    status: u16,
    json_body: &str,
    extra_headers: &[(&str, &str)],
) -> Vec<u8> {
    build_http_response(
        status,
        "application/json; charset=utf-8",
        json_body,
        extra_headers,
    )
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// Parses `Content-Length` header value from raw HTTP header bytes.
pub fn parse_content_length(headers: &[u8]) -> Option<usize> {
    let s = std::str::from_utf8(headers).ok()?;
    for line in s.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            return v.trim().parse::<usize>().ok();
        }
    }
    None
}

/// Parses an `http://host:port[/base_path]` URL into `(host_port, base_path)`.
///
/// Explicitly rejects `https://` to prevent silent plaintext downgrade of Bearer tokens (`SEC-26`),
/// rejects ASCII control characters / whitespace, and supports bracketed IPv6 literals (`[::1]:port`).
pub fn parse_http_url(url: &str, default_port: u16) -> io::Result<(String, String)> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid characters in upstream URL",
        ));
    }
    if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS upstream (https://) is not supported; bind admin_http on loopback http:// or terminate TLS via reverse proxy",
        ));
    }
    let stripped = if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else if trimmed.contains("://") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported URL scheme (only http:// is permitted)",
        ));
    } else {
        trimmed
    };
    let (raw_host_port, path) = match stripped.split_once('/') {
        Some((h, p)) => (h, format!("/{}", p.trim_end_matches('/'))),
        None => (stripped, String::new()),
    };
    if raw_host_port.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty URL host",
        ));
    }
    let host_port = if raw_host_port.starts_with('[') {
        let Some(close) = raw_host_port.find(']') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unterminated IPv6 literal in URL",
            ));
        };
        let rest = &raw_host_port[close + 1..];
        if rest.is_empty() {
            format!("{raw_host_port}:{default_port}")
        } else if let Some(port_s) = rest.strip_prefix(':') {
            port_s.parse::<u16>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid IPv6 port in URL")
            })?;
            raw_host_port.to_owned()
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed IPv6 host:port in URL",
            ));
        }
    } else if let Some((h, port_s)) = raw_host_port.rsplit_once(':') {
        if h.is_empty() || h.contains(':') || port_s.parse::<u16>().is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid host:port in URL",
            ));
        }
        raw_host_port.to_owned()
    } else {
        format!("{raw_host_port}:{default_port}")
    };
    Ok((host_port, path))
}

/// Performs a bounded pure-Rust HTTP/1.1 request to an upstream service (`americasm-server` or `americasm-masterlist`).
pub fn upstream_http_request(
    base_url: &str,
    default_port: u16,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&str>,
) -> io::Result<(u16, String)> {
    upstream_http_request_with_timeout(
        base_url,
        default_port,
        method,
        path,
        bearer_token,
        body,
        UPSTREAM_TIMEOUT,
    )
}

/// Performs a bounded pure-Rust HTTP/1.1 request to an upstream service with custom headers.
pub fn upstream_http_request_with_headers(
    base_url: &str,
    default_port: u16,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> io::Result<(u16, String)> {
    upstream_http_request_with_headers_and_timeout(
        base_url,
        default_port,
        method,
        path,
        bearer_token,
        extra_headers,
        body,
        UPSTREAM_TIMEOUT,
    )
}

/// Performs a bounded pure-Rust HTTP/1.1 request with an explicit connect/read/write timeout.
pub fn upstream_http_request_with_timeout(
    base_url: &str,
    default_port: u16,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&str>,
    timeout: Duration,
) -> io::Result<(u16, String)> {
    upstream_http_request_with_headers_and_timeout(
        base_url,
        default_port,
        method,
        path,
        bearer_token,
        &[],
        body,
        timeout,
    )
}

/// Performs a bounded pure-Rust HTTP/1.1 request with custom headers and an explicit timeout.
#[allow(clippy::too_many_arguments)]
pub fn upstream_http_request_with_headers_and_timeout(
    base_url: &str,
    default_port: u16,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
    timeout: Duration,
) -> io::Result<(u16, String)> {
    let (host_port, base_path) = parse_http_url(base_url, default_port)?;
    let full_path = if base_path.is_empty() || base_path == "/" {
        path.to_owned()
    } else {
        format!("{base_path}{path}")
    };

    if method.is_empty()
        || method.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || full_path.is_empty()
        || full_path.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid characters in upstream request line",
        ));
    }
    if let Some(tok) = bearer_token
        && tok.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid characters in upstream Authorization token",
        ));
    }

    let started = Instant::now();
    let addr = resolve_first_addr(&host_port)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req =
        format!("{method} {full_path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
    if let Some(tok) = bearer_token
        && !tok.is_empty()
    {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    for (k, v) in extra_headers {
        if !k.is_empty()
            && !v.is_empty()
            && !k.chars().any(|c| c.is_control() || c == ':')
            && !v.chars().any(|c| c.is_control())
        {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    if !body_bytes.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes)?;
    }
    stream.flush()?;

    let mut resp = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    loop {
        let remaining = MAX_UPSTREAM_RESP_BYTES.saturating_sub(resp.len());
        if remaining == 0 {
            // Exactly at the cap: only a clean EOF is acceptable, more data means truncation.
            let mut probe = [0u8; 1];
            return match stream.read(&mut probe) {
                Ok(0) => break,
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "upstream response exceeded maximum size",
                )),
            };
        }
        // The per-read timeout alone lets an upstream that drips one byte at a time stall the
        // single-threaded panel poll loop indefinitely; bound the whole exchange.
        if started.elapsed() > timeout.saturating_mul(2) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "upstream response exceeded total deadline",
            ));
        }
        let cap = chunk.len().min(remaining);
        let n = match stream.read(&mut chunk[..cap]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if !resp.is_empty() && e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        };
        resp.extend_from_slice(&chunk[..n]);
    }

    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed upstream HTTP response",
            )
        })?;
    let hdr = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing upstream HTTP status")
        })?;
    let resp_body = String::from_utf8_lossy(&resp[split + 4..]).into_owned();
    Ok((status, resp_body))
}

fn resolve_first_addr(host_port: &str) -> io::Result<SocketAddr> {
    host_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, host_port))
}

/// Escapes a string for safe embedding inside a JSON string literal.
pub fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Decodes the escapes of a JSON string body (the text between the quotes) the way a conforming
/// parser does: `\\uXXXX` (including surrogate pairs) and the single-character escapes.
/// Returns `None` for malformed escapes.
fn decode_json_string_body(raw: &str) -> Option<String> {
    if !raw.contains('\\') {
        return Some(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let read_hex = |chars: &mut std::str::Chars<'_>| -> Option<u32> {
                    let mut v = 0u32;
                    for _ in 0..4 {
                        v = v * 16 + chars.next()?.to_digit(16)?;
                    }
                    Some(v)
                };
                let first = read_hex(&mut chars)?;
                let cp = if (0xD800..0xDC00).contains(&first) {
                    if chars.next()? != '\\' || chars.next()? != 'u' {
                        return None;
                    }
                    let low = read_hex(&mut chars)?;
                    if !(0xDC00..0xE000).contains(&low) {
                        return None;
                    }
                    0x10000 + ((first - 0xD800) << 10) + (low - 0xDC00)
                } else {
                    first
                };
                out.push(char::from_u32(cp)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Returns the value slices (each immediately following `:`) of every top-level JSON object
/// property whose decoded name equals `key`, in document order.
///
/// Tracks string literals, backslash escapes, and `{}`/`[]` nesting depth so string values equal
/// to `key` or embedded `\"key\":...` text inside earlier strings can never spoof a field. Keys are
/// compared after decoding escapes, so `"act\u0069on"` is the key `action`.
fn find_json_field_values<'a>(json: &'a str, key: &str) -> Vec<&'a str> {
    let bytes = json.as_bytes();
    let mut found = Vec::new();
    let mut i = 0usize;
    let mut depth = 0i32;

    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                let mut escaped = false;
                let mut end = None;
                while i < bytes.len() {
                    if escaped {
                        escaped = false;
                    } else if bytes[i] == b'\\' {
                        escaped = true;
                    } else if bytes[i] == b'"' {
                        end = Some(i);
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let Some(end_idx) = end else { break };
                if depth == 1 {
                    let rest = json[i..].trim_start();
                    if let Some(after_colon) = rest.strip_prefix(':')
                        && decode_json_string_body(&json[start..end_idx]).as_deref() == Some(key)
                    {
                        found.push(after_colon.trim_start());
                    }
                }
            }
            _ => i += 1,
        }
    }
    found
}

/// Locates the value slice of the first top-level JSON object property `key`.
fn find_json_field_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    find_json_field_values(json, key).into_iter().next()
}

/// Returns whether the top-level JSON object defines `key` more than once (after decoding
/// escapes in key names). Parsers disagree on which duplicate wins, so callers should reject it.
pub(crate) fn has_duplicate_json_field(json: &str, key: &str) -> bool {
    find_json_field_values(json, key).len() > 1
}

/// Returns whether a top-level JSON object property `key` is present (regardless of value type).
pub(crate) fn has_json_field(json: &str, key: &str) -> bool {
    find_json_field_value(json, key).is_some()
}

/// Extracts a JSON string property value from a top-level JSON object.
pub fn parse_json_str(json: &str, key: &str) -> Option<String> {
    let val = find_json_field_value(json, key)?;
    let after_quote = val.strip_prefix('"')?;
    let bytes = after_quote.as_bytes();
    let mut i = 0usize;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
        } else if bytes[i] == b'\\' {
            escaped = true;
        } else if bytes[i] == b'"' {
            return decode_json_string_body(&after_quote[..i]);
        }
        i += 1;
    }
    None
}

/// Extracts a JSON `u16` property value from a top-level JSON object.
pub fn parse_json_u16(json: &str, key: &str) -> Option<u16> {
    parse_json_u64(json, key).and_then(|v| u16::try_from(v).ok())
}

/// Extracts a JSON `u64` property value from a top-level JSON object.
pub fn parse_json_u64(json: &str, key: &str) -> Option<u64> {
    let after = find_json_field_value(json, key)?;
    let digit_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 || !is_json_delimiter_or_end(&after[digit_len..]) {
        return None;
    }
    after[..digit_len].parse::<u64>().ok()
}

/// The server treats an omitted interval as permanent. Never silently omit a supplied value.
pub(crate) fn ban_minutes(body: &str) -> Result<Option<u64>, &'static str> {
    let mut minutes = None;
    for key in ["minutes", "duration_mins", "duration_secs"] {
        if find_json_field_value(body, key).is_none() {
            continue;
        }
        if minutes.is_some() {
            return Err("supply only one ban duration");
        }
        let value = parse_json_u64(body, key).ok_or("invalid ban duration")?;
        let amount = if key == "duration_secs" {
            if value % 60 != 0 {
                return Err("duration must be in whole minutes");
            }
            value / 60
        } else {
            value
        };
        if !(1..=525_600).contains(&amount) {
            return Err("minutes must be 1 to 525600");
        }
        minutes = Some(amount);
    }
    Ok(minutes)
}

/// Extracts a JSON `bool` property value from a top-level JSON object.
pub fn parse_json_bool(json: &str, key: &str) -> Option<bool> {
    let after = find_json_field_value(json, key)?;
    if let Some(rest) = after.strip_prefix("true")
        && is_json_delimiter_or_end(rest)
    {
        return Some(true);
    }
    if let Some(rest) = after.strip_prefix("false")
        && is_json_delimiter_or_end(rest)
    {
        return Some(false);
    }
    None
}

fn is_json_delimiter_or_end(rest: &str) -> bool {
    matches!(
        rest.as_bytes().first(),
        None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
    )
}

/// Validates that a resource identifier contains only safe `[a-zA-Z0-9_-]` characters.
pub fn is_valid_resource_name(name: &str) -> bool {
    let s = name.trim();
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Issues a raw HTTP/1.1 request and returns `(status, headers_string, body_string)` for tests.
pub fn raw_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> io::Result<(u16, String, String)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let body_bytes = body.unwrap_or("").as_bytes();
    let has_custom_host = extra_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("host"));
    let mut req = if has_custom_host {
        format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n")
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n")
    };
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes)?;
    }
    stream.flush()?;

    let mut resp = Vec::new();
    stream
        .take(MAX_UPSTREAM_RESP_BYTES as u64 + 1)
        .read_to_end(&mut resp)?;
    if resp.len() > MAX_UPSTREAM_RESP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP response exceeded maximum size",
        ));
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let hdr = String::from_utf8(resp[..split].to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;
    let resp_body = String::from_utf8(resp[split + 4..].to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((status, hdr, resp_body))
}

#[cfg(test)]
mod tests {
    #[test]
    fn escaped_keys_match_and_unicode_escapes_decode_in_values() {
        let body = r#"{"act\u0069on":"kick","name":"caf\u00e9 \ud83d\ude00 \/ \b"}"#;
        assert_eq!(parse_json_str(body, "action").as_deref(), Some("kick"));
        assert_eq!(
            parse_json_str(body, "name").as_deref(),
            Some("caf\u{e9} \u{1F600} / \u{8}")
        );
        assert!(has_json_field(body, "action"));
        // Malformed escapes and lone surrogates are rejected, not passed through as text.
        assert_eq!(parse_json_str(r#"{"a":"\u12"}"#, "a"), None);
        assert_eq!(parse_json_str(r#"{"a":"\ud83d"}"#, "a"), None);
        assert_eq!(parse_json_str(r#"{"a":"\q"}"#, "a"), None);
    }

    #[test]
    fn duplicate_action_keys_are_detected_including_escaped_spellings() {
        assert!(has_duplicate_json_field(
            r#"{"action":"a","action":"b"}"#,
            "action"
        ));
        assert!(has_duplicate_json_field(
            r#"{"action":"a","act\u0069on":"b"}"#,
            "action"
        ));
        assert!(!has_duplicate_json_field(
            r#"{"action":"a","x":{"action":"b"}}"#,
            "action"
        ));
        assert!(!has_duplicate_json_field(
            r#"{"x":"action","action":"b"}"#,
            "action"
        ));
    }

    use super::*;

    #[test]
    fn json_parser_ignores_matching_values_and_embedded_strings() {
        let collision = r#"{"actor":"detail","action":"kick","detail":"real"}"#;
        assert_eq!(parse_json_str(collision, "detail").as_deref(), Some("real"));
        assert_eq!(
            parse_json_str(collision, "actor").as_deref(),
            Some("detail")
        );

        let spoofed = r#"{"reason":"\"player_id\":999, \"detail\":\"fake\"","player_id":2,"detail":"real_detail"}"#;
        assert_eq!(parse_json_u64(spoofed, "player_id"), Some(2));
        assert_eq!(
            parse_json_str(spoofed, "detail").as_deref(),
            Some("real_detail")
        );

        let nested = r#"{"nested":{"detail":"inner"},"detail":"outer"}"#;
        assert_eq!(parse_json_str(nested, "detail").as_deref(), Some("outer"));

        let switches = r#"{"note":"disable_wanted:true","disable_wanted":false,"server_controls_respawn":true}"#;
        assert_eq!(parse_json_bool(switches, "disable_wanted"), Some(false));
        assert_eq!(
            parse_json_bool(switches, "server_controls_respawn"),
            Some(true)
        );
        assert_eq!(parse_json_bool(switches, "disable_sp_economy"), None);
    }

    #[test]
    fn oversized_upstream_response_is_an_error_not_truncated() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let blob = vec![b'x'; 64 * 1024];
            for _ in 0..(MAX_UPSTREAM_RESP_BYTES / blob.len() + 2) {
                if s.write_all(&blob).is_err() {
                    break;
                }
            }
        });
        let res = upstream_http_request_with_timeout(
            &format!("http://127.0.0.1:{port}"),
            port,
            "GET",
            "/",
            None,
            None,
            Duration::from_secs(3),
        );
        assert!(
            res.is_err(),
            "oversized body must not be silently truncated"
        );
        let _ = srv.join();
    }

    #[test]
    fn slow_drip_upstream_hits_total_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n");
            // One byte every 50 ms (well inside the 300 ms read timeout) for far longer than allowed.
            for _ in 0..200 {
                if s.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t = Instant::now();
        let res = upstream_http_request_with_timeout(
            &format!("http://127.0.0.1:{port}"),
            port,
            "GET",
            "/",
            None,
            None,
            Duration::from_millis(300),
        );
        assert!(res.is_err());
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "stalled for {:?}",
            t.elapsed()
        );
        drop(srv);
    }

    #[test]
    fn parse_http_url_does_not_panic_on_non_ascii() {
        // multi-byte char straddles byte 7 / 8
        assert!(parse_http_url("http://\u{e5}\u{e5}\u{e5}", 80).is_ok());
        assert!(parse_http_url("a\u{e5}\u{e5}\u{e5}\u{e5}", 80).is_ok());
        assert!(parse_http_url("https://x", 80).is_err());
    }

    #[test]
    fn upstream_request_rejects_crlf_injection_in_request_line_and_bearer() {
        let cases = [
            ("GET\r\nX-Inj: 1", "/", None),
            ("GET", "/a\r\nX-Inj: 1", None),
            ("GET", "/", Some("tok\r\nX-Inj: 1")),
            ("GET /", "/", None),
            ("GET", "/has space", None),
            ("GET", "/del\x7f", None),
            ("GET", "/nul\0", None),
            ("GET", "/", Some("tok\x7f")),
            ("GET", "/", Some("tok\0")),
        ];
        for (method, path, bearer) in cases {
            let err = upstream_http_request("http://127.0.0.1:9", 9, method, path, bearer, None)
                .unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "expected InvalidInput for ({method:?}, {path:?}, {bearer:?}), got {err:?}"
            );
        }
    }
}

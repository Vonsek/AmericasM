//! HTTPS (native Windows WinHTTP TLS) and HTTP/1.1 client for fetching server listings from
//! `americasm-masterlist` (`GET /v1/servers`, with automatic `/api/v1/servers` fallback on 404).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use americasm_proto::{DEFAULT_MASTERLIST_PORT, ServerListing, parse_server_listings_json};

use crate::BrowserError;

/// Hard response size cap (2 MiB) to prevent unbounded memory usage from untrusted masterlists.
pub const MAX_MASTERLIST_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Default HTTPS port used when an `https://` masterlist URL omits an explicit port.
pub const DEFAULT_HTTPS_PORT: u16 = 443;

/// Parsed and validated masterlist base URL (`https://` or `http://`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MasterlistEndpoint {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub base_path: String,
}

impl MasterlistEndpoint {
    /// Returns the `<host>:<port>` authority string (bracketing IPv6 literals).
    pub fn host_port(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Returns the primary server-list request path (`<base_path>/v1/servers`).
    pub fn servers_path(&self) -> String {
        format!("{}/v1/servers", self.base_path.trim_end_matches('/'))
    }
}

/// Validates and parses a masterlist base URL supporting both `https://` and `http://`.
///
/// Rejects CRLF/control/whitespace injection, userinfo (`@`), query/fragment suffixes, invalid
/// ports (`0`), and non-HTTP(S) schemes.
pub fn parse_masterlist_base_url(url: &str) -> Result<MasterlistEndpoint, BrowserError> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
    }

    let (https, rest) = if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        (true, &trimmed[8..])
    } else if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        (false, &trimmed[7..])
    } else if trimmed.contains("://") {
        return Err(BrowserError::InvalidMasterlistUrl(format!(
            "unsupported masterlist scheme (expected https:// or http://): '{url}'"
        )));
    } else {
        // No scheme: default to TLS. Plain HTTP must be asked for explicitly with `http://`.
        (true, trimmed)
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('\\')
        || path.contains('?')
        || path.contains('#')
    {
        return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
    }

    let default_port = if https {
        DEFAULT_HTTPS_PORT
    } else {
        DEFAULT_MASTERLIST_PORT
    };

    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        };
        if ipv6.is_empty() {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        }
        let port = if tail.is_empty() {
            default_port
        } else if let Some(port_str) = tail.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| BrowserError::InvalidMasterlistUrl(url.to_owned()))?
        } else {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return Err(BrowserError::InvalidMasterlistUrl(url.to_owned()));
        }
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| BrowserError::InvalidMasterlistUrl(url.to_owned()))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };

    Ok(MasterlistEndpoint {
        https,
        host,
        port,
        base_path: path.to_owned(),
    })
}

/// Fetches the active server listing array from `<base_url>/v1/servers` (or `<base_url>/api/v1/servers`
/// on HTTP 404 when `base_url` has no path prefix).
pub fn fetch_masterlist_servers(
    base_url: &str,
    timeout: Duration,
) -> Result<Vec<ServerListing>, BrowserError> {
    let endpoint = parse_masterlist_base_url(base_url)?;
    let primary_path = endpoint.servers_path();

    let body = if endpoint.https {
        match fetch_https_body(&endpoint, &primary_path, timeout) {
            Ok(b) => b,
            Err(BrowserError::HttpStatus { status: 404 })
                if endpoint.base_path.trim_matches('/').is_empty() =>
            {
                fetch_https_body(&endpoint, "/api/v1/servers", timeout)?
            }
            Err(e) => return Err(e),
        }
    } else {
        match fetch_http_body(&endpoint, &primary_path, base_url, timeout) {
            Ok(b) => b,
            Err(BrowserError::HttpStatus { status: 404 })
                if endpoint.base_path.trim_matches('/').is_empty() =>
            {
                fetch_http_body(&endpoint, "/api/v1/servers", base_url, timeout)?
            }
            Err(e) => return Err(e),
        }
    };

    parse_server_listings_json(&body).map_err(|e| BrowserError::MalformedResponse(e.to_owned()))
}

fn fetch_http_body(
    endpoint: &MasterlistEndpoint,
    path: &str,
    orig_url: &str,
    timeout: Duration,
) -> Result<String, BrowserError> {
    let host_port = endpoint.host_port();
    let addr = host_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| BrowserError::InvalidMasterlistUrl(orig_url.to_owned()))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    // HTTP/1.0: a server must not answer with `Transfer-Encoding: chunked`, whose framing this
    // reader does not strip (it would corrupt the JSON body).
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    // Total wall-clock cap so a trickling server cannot hold the thread via per-read timeouts.
    let deadline = Instant::now() + timeout.saturating_mul(4);
    loop {
        if Instant::now() >= deadline {
            return Err(BrowserError::Io(std::io::ErrorKind::TimedOut.into()));
        }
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

    String::from_utf8(raw[split + 4..].to_vec())
        .map_err(|_| BrowserError::MalformedResponse("non-UTF8 JSON body".to_owned()))
}

/// Maps Windows WinHTTP error codes (`12000..=12199`) to concise human-readable messages
/// instead of raw `FormatMessageW() returned error 317 (os error 12007)` strings.
pub fn format_winhttp_error(code: u32) -> String {
    match code {
        12002 => "request timed out".to_owned(),
        12007 => "DNS not resolved yet".to_owned(),
        12029 => "server unreachable".to_owned(),
        12030 => "connection closed by server".to_owned(),
        12175 => "TLS security error".to_owned(),
        0 => "unknown WinHTTP error".to_owned(),
        other => format!("WinHTTP error {other}"),
    }
}

/// Fetches a UTF-8 response body over strict TLS HTTPS using native Windows WinHTTP
/// (`WINHTTP_FLAG_SECURE`, zero certificate-ignore flags, HTTPS->HTTP redirect downgrade blocked).
#[cfg(windows)]
#[allow(unsafe_code)]
fn fetch_https_body(
    endpoint: &MasterlistEndpoint,
    path: &str,
    timeout: Duration,
) -> Result<String, BrowserError> {
    use std::ffi::c_void;

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP: u32 = 1;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
    }

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            agent: *const u16,
            access_type: u32,
            proxy: *const u16,
            proxy_bypass: *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSetTimeouts(
            handle: *mut c_void,
            resolve_ms: i32,
            connect_ms: i32,
            send_ms: i32,
            receive_ms: i32,
        ) -> i32;
        fn WinHttpSetOption(
            handle: *mut c_void,
            option: u32,
            buffer: *const c_void,
            buffer_len: u32,
        ) -> i32;
        fn WinHttpConnect(
            session: *mut c_void,
            server_name: *const u16,
            server_port: u16,
            reserved: u32,
        ) -> *mut c_void;
        fn WinHttpOpenRequest(
            connect: *mut c_void,
            verb: *const u16,
            object_name: *const u16,
            version: *const u16,
            referrer: *const u16,
            accept_types: *const *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSendRequest(
            request: *mut c_void,
            headers: *const u16,
            headers_len: u32,
            optional: *mut c_void,
            optional_len: u32,
            total_len: u32,
            context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            request: *mut c_void,
            info_level: u32,
            name: *const u16,
            buffer: *mut c_void,
            buffer_len: *mut u32,
            index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            request: *mut c_void,
            buffer: *mut c_void,
            bytes_to_read: u32,
            bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
    }

    struct WinHttpGuard(*mut c_void);
    impl Drop for WinHttpGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: handle exclusively owned by this RAII guard.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let agent_w = to_wide("AmericasM-Browser/1.1");
    let verb_w = to_wide("GET");
    let host_w = to_wide(&endpoint.host);
    let path_w = to_wide(path);
    let headers_w = to_wide("Accept: application/json\r\n");
    let timeout_ms = timeout.as_millis().clamp(1_000, 30_000) as i32;

    // SAFETY: all wide buffers are NUL-terminated; every WinHTTP handle is closed via WinHttpGuard.
    unsafe {
        let session = WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session.is_null() {
            let err = format_winhttp_error(GetLastError());
            return Err(BrowserError::Io(std::io::Error::other(format!(
                "WinHttpOpen failed: {err}"
            ))));
        }
        let session = WinHttpGuard(session);
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let connect = WinHttpConnect(session.0, host_w.as_ptr(), endpoint.port, 0);
        if connect.is_null() {
            let err = format_winhttp_error(GetLastError());
            return Err(BrowserError::Io(std::io::Error::other(format!(
                "failed to connect to {}:{}: {err}",
                endpoint.host, endpoint.port
            ))));
        }
        let connect = WinHttpGuard(connect);

        let request = WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            let err = format_winhttp_error(GetLastError());
            return Err(BrowserError::Io(std::io::Error::other(format!(
                "WinHttpOpenRequest failed: {err}"
            ))));
        }
        let request = WinHttpGuard(request);

        let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        let _ = WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&raw const policy).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );

        if WinHttpSendRequest(
            request.0,
            headers_w.as_ptr(),
            u32::MAX,
            std::ptr::null_mut(),
            0,
            0,
            0,
        ) == 0
        {
            let err = format_winhttp_error(GetLastError());
            return Err(BrowserError::Io(std::io::Error::other(format!(
                "HTTPS request failed for {}: {err}",
                endpoint.host
            ))));
        }
        if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
            let err = format_winhttp_error(GetLastError());
            return Err(BrowserError::Io(std::io::Error::other(format!(
                "HTTPS response failed for {}: {err}",
                endpoint.host
            ))));
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&raw mut status_code).cast::<c_void>(),
            &raw mut status_len,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(BrowserError::MalformedResponse(
                "failed to query HTTPS status code".to_owned(),
            ));
        }
        if status_code != 200 {
            return Err(BrowserError::HttpStatus {
                status: status_code as u16,
            });
        }

        let mut body = Vec::new();
        let mut chunk = [0u8; 8192];
        // Total wall-clock cap, as on the plain-HTTP path: per-read timeouts alone let a
        // trickling server hold this thread for up to 2 MiB of reads.
        let deadline = Instant::now() + timeout.saturating_mul(4);
        loop {
            if Instant::now() >= deadline {
                return Err(BrowserError::Io(std::io::ErrorKind::TimedOut.into()));
            }
            let mut bytes_read: u32 = 0;
            if WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as u32,
                &raw mut bytes_read,
            ) == 0
            {
                let err = format_winhttp_error(GetLastError());
                return Err(BrowserError::Io(std::io::Error::other(format!(
                    "HTTPS read failed for {}: {err}",
                    endpoint.host
                ))));
            }
            if bytes_read == 0 {
                break;
            }
            let n = bytes_read as usize;
            if body.len().saturating_add(n) > MAX_MASTERLIST_RESPONSE_BYTES {
                return Err(BrowserError::ResponseTooLarge {
                    max: MAX_MASTERLIST_RESPONSE_BYTES,
                });
            }
            body.extend_from_slice(&chunk[..n]);
        }

        String::from_utf8(body)
            .map_err(|_| BrowserError::MalformedResponse("non-UTF8 JSON body".to_owned()))
    }
}

#[cfg(not(windows))]
fn fetch_https_body(
    _endpoint: &MasterlistEndpoint,
    _path: &str,
    _timeout: Duration,
) -> Result<String, BrowserError> {
    Err(BrowserError::InvalidMasterlistUrl(
        "https:// masterlist fetch requires Windows WinHTTP TLS".to_owned(),
    ))
}

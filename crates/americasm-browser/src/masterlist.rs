//! HTTPS (native Windows WinHTTP TLS) and HTTP/1.1 client for fetching server listings from
//! `americasm-masterlist` (`GET /v1/servers`, with automatic `/api/v1/servers` fallback on 404).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

    /// Canonical source identifier used to scope last-good cache entries to one masterlist URL.
    pub fn canonical_source_url(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!(
            "{scheme}://{}{}",
            self.host_port().to_ascii_lowercase(),
            self.servers_path()
        )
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
    match fetch_body(base_url, timeout, None)? {
        Fetched::Body { body, .. } => parse_listings(&body),
        Fetched::NotModified => Err(BrowserError::HttpStatus { status: 304 }),
    }
}

/// Listings plus whether they came from the on-disk last-good cache because the fetch failed.
#[derive(Clone, Debug)]
pub struct MasterlistResult {
    pub servers: Vec<ServerListing>,
    pub stale: bool,
    pub fetched_unix: Option<u64>,
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Like [`fetch_masterlist_servers`], but keeps a source-scoped last-good copy at `cache_path`
/// (atomic write). Sends `If-None-Match`/`If-Modified-Since` (plain HTTP only) and uses the cache
/// on 304; on any fetch/parse failure returns the cached list with `stale = true` ONLY if a valid
/// cache exists for the same canonical masterlist URL. A successful empty directory replaces the
/// cached list.
pub fn fetch_masterlist_servers_cached(
    base_url: &str,
    timeout: Duration,
    cache_path: &Path,
) -> Result<MasterlistResult, BrowserError> {
    let endpoint = parse_masterlist_base_url(base_url)?;
    let source_url = endpoint.canonical_source_url();
    let cache = load_cache(cache_path)
        .filter(|c| c.source.as_deref() == Some(source_url.as_str()));
    let fresh = |body: &str| parse_listings(body);
    let cached_ok = |c: &Cache, stale, fetched_unix| {
        fresh(&c.body).ok().map(|servers| MasterlistResult {
            servers,
            stale,
            fetched_unix,
        })
    };
    let validators = cache
        .as_ref()
        .map(|c| (c.etag.clone(), c.last_modified.clone()));
    let fetched = fetch_body(base_url, timeout, validators.as_ref());
    let err = match fetched {
        Ok(Fetched::NotModified) => {
            let now = current_unix_secs();
            if let Some(c) = cache.as_ref()
                && let Some(r) = cached_ok(c, false, Some(now))
            {
                let _ = save_cache(
                    cache_path,
                    &Cache {
                        source: Some(source_url.clone()),
                        fetched_unix: Some(now),
                        etag: c.etag.clone(),
                        last_modified: c.last_modified.clone(),
                        body: c.body.clone(),
                    },
                );
                return Ok(r);
            }
            BrowserError::HttpStatus { status: 304 }
        }
        Ok(Fetched::Body {
            body,
            etag,
            last_modified,
        }) => match parse_listings(&body) {
            Ok(servers) => {
                let now = current_unix_secs();
                let _ = save_cache(
                    cache_path,
                    &Cache {
                        source: Some(source_url),
                        fetched_unix: Some(now),
                        etag,
                        last_modified,
                        body,
                    },
                );
                return Ok(MasterlistResult {
                    servers,
                    stale: false,
                    fetched_unix: Some(now),
                });
            }
            Err(e) => e,
        },
        Err(e) => e,
    };
    cache
        .as_ref()
        .and_then(|c| cached_ok(c, true, c.fetched_unix))
        .ok_or(err)
}

fn parse_listings(body: &str) -> Result<Vec<ServerListing>, BrowserError> {
    let servers = parse_server_listings_json(body)
        .map_err(|e| BrowserError::MalformedResponse(e.to_owned()))?;
    // Every entry bad: an error, so the last-good cache is not overwritten by an empty list.
    if servers.is_empty() && !body.chars().filter(|c| !c.is_whitespace()).eq("[]".chars()) {
        return Err(BrowserError::MalformedResponse(
            "directory answer holds no valid listings".to_owned(),
        ));
    }
    Ok(servers)
}

type Validators = (Option<String>, Option<String>);

enum Fetched {
    NotModified,
    Body {
        body: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

struct Cache {
    source: Option<String>,
    fetched_unix: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    body: String,
}

/// Cache file: `source: ..\nfetched-unix: ..\netag: ..\nlast-modified: ..\n\n<body>`; any
/// malformed or oversized file is ignored.
fn load_cache(path: &Path) -> Option<Cache> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > (MAX_MASTERLIST_RESPONSE_BYTES + 4096) as u64 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let (head, body) = text.split_once("\n\n")?;
    let mut c = Cache {
        source: None,
        fetched_unix: None,
        etag: None,
        last_modified: None,
        body: body.to_owned(),
    };
    for l in head.lines() {
        if let Some(v) = l.strip_prefix("source: ") {
            c.source = Some(v.to_owned());
        } else if let Some(v) = l.strip_prefix("fetched-unix: ") {
            c.fetched_unix = Some(v.parse::<u64>().ok()?);
        } else if let Some(v) = l.strip_prefix("etag: ") {
            c.etag = Some(v.to_owned());
        } else {
            let v = l.strip_prefix("last-modified: ")?;
            c.last_modified = Some(v.to_owned());
        }
    }
    Some(c)
}

/// Endpoints the directory owner marked verified in the last list saved at `cache_path`.
/// Only a list fetched over HTTPS counts, so nobody on the network path can add a server.
pub fn cached_verified_endpoints(cache_path: &Path) -> Vec<String> {
    load_cache(cache_path)
        .filter(|c| c.source.as_deref().is_some_and(|s| s.starts_with("https://")))
        .map(|c| americasm_proto::parse_verified_endpoints_json(&c.body))
        .unwrap_or_default()
}

fn save_cache(path: &Path, c: &Cache) -> std::io::Result<()> {
    if c.body.len() > MAX_MASTERLIST_RESPONSE_BYTES {
        return Ok(());
    }
    let mut out = String::new();
    if let Some(v) = &c.source {
        out += &format!("source: {v}\n");
    }
    if let Some(v) = c.fetched_unix {
        out += &format!("fetched-unix: {v}\n");
    }
    if let Some(v) = &c.etag {
        out += &format!("etag: {v}\n");
    }
    if let Some(v) = &c.last_modified {
        out += &format!("last-modified: {v}\n");
    }
    out += "\n";
    out += &c.body;
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    let res = std::fs::write(&tmp, out).and_then(|()| {
        // Windows rename fails if target exists on some setups; remove first as a fallback.
        std::fs::rename(&tmp, path).or_else(|_| {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)
        })
    });
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn fetch_body(
    base_url: &str,
    timeout: Duration,
    validators: Option<&Validators>,
) -> Result<Fetched, BrowserError> {
    let endpoint = parse_masterlist_base_url(base_url)?;
    let primary_path = endpoint.servers_path();
    let get = |path: &str| -> Result<Fetched, BrowserError> {
        if endpoint.https {
            fetch_https_body(&endpoint, path, timeout).map(|body| Fetched::Body {
                body,
                etag: None,
                last_modified: None,
            })
        } else {
            fetch_http_body(&endpoint, path, base_url, timeout, validators)
        }
    };
    match get(&primary_path) {
        Err(BrowserError::HttpStatus { status: 404 })
            if endpoint.base_path.trim_matches('/').is_empty() =>
        {
            get("/api/v1/servers")
        }
        r => r,
    }
}

fn fetch_http_body(
    endpoint: &MasterlistEndpoint,
    path: &str,
    orig_url: &str,
    timeout: Duration,
    validators: Option<&Validators>,
) -> Result<Fetched, BrowserError> {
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
    let mut cond = String::new();
    if let Some((etag, lm)) = validators {
        // Header values come from a previous response line, so they contain no CR/LF.
        if let Some(v) = etag {
            cond += &format!("If-None-Match: {v}\r\n");
        }
        if let Some(v) = lm {
            cond += &format!("If-Modified-Since: {v}\r\n");
        }
    }
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {host_port}\r\nAccept: application/json\r\n{cond}Connection: close\r\n\r\n"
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
    if status == 304 && validators.is_some() {
        return Ok(Fetched::NotModified);
    }
    if status != 200 {
        return Err(BrowserError::HttpStatus { status });
    }
    let hdr = |name: &str| {
        header_str.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_owned())
        })
    };
    // This reader does not decode transfer framing; a chunked body would corrupt the JSON.
    if hdr("transfer-encoding").is_some() {
        return Err(BrowserError::MalformedResponse(
            "unsupported Transfer-Encoding in masterlist response".to_owned(),
        ));
    }
    let body = String::from_utf8(raw[split + 4..].to_vec())
        .map_err(|_| BrowserError::MalformedResponse("non-UTF8 JSON body".to_owned()))?;
    Ok(Fetched::Body {
        body,
        etag: hdr("etag"),
        last_modified: hdr("last-modified"),
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::{ServerProfile, encode_server_listings_json};
    use std::net::TcpListener;
    use std::thread;

    fn serve_once(responses: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut reqs = Vec::new();
            for resp in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap();
                reqs.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                stream.write_all(resp.as_bytes()).unwrap();
            }
            reqs
        });
        (url, handle)
    }

    #[test]
    fn chunked_plain_http_response_is_rejected_and_cache_is_used() {
        let cache = std::env::temp_dir().join(format!("am_te_ml_cache_{}", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let sample = vec![ServerListing {
            server_id: "srv-a".into(),
            name: "Alpha".into(),
            endpoint: "198.51.100.10:30120".into(),
            profile: ServerProfile::High,
            players: 1,
            max_players: 8,
            last_seen_unix: 1_750_000_000,
            ..ServerListing::default()
        }];
        let body = encode_server_listings_json(&sample);
        let ok = format!("HTTP/1.0 200 OK\r\n\r\n{body}");
        let chunked = format!(
            "HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        );
        let bad = "[{\"name\":\"x\",\"players\":-1}]";
        let bad_resp = format!("HTTP/1.0 200 OK\r\n\r\n{bad}");
        let (url, h) = serve_once(vec![ok, chunked.clone(), bad_resp]);
        let r1 = fetch_masterlist_servers_cached(&url, Duration::from_secs(2), &cache).unwrap();
        assert!(!r1.stale);
        // Chunked answer: the cached path falls back to the last-good Alpha row, marked stale.
        let r2 = fetch_masterlist_servers_cached(&url, Duration::from_secs(2), &cache).unwrap();
        assert!(r2.stale);
        assert_eq!(r2.servers[0].name, "Alpha");
        // An answer whose entries are all bad must not replace the last-good cache either.
        let r3 = fetch_masterlist_servers_cached(&url, Duration::from_secs(2), &cache).unwrap();
        assert!(r3.stale);
        assert_eq!(r3.servers[0].name, "Alpha");
        let _ = h.join();
        // The plain fetch reports a clean error.
        let (url2, h2) = serve_once(vec![chunked]);
        assert!(matches!(
            fetch_masterlist_servers(&url2, Duration::from_secs(2)),
            Err(BrowserError::MalformedResponse(_))
        ));
        let _ = h2.join();
        let _ = std::fs::remove_file(&cache);
    }

    #[test]
    fn f10_masterlist_cache_is_scoped_by_source_url_and_empty_replaces_old() {
        let cache = std::env::temp_dir().join(format!(
            "am_f10_ml_cache_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cache);

        let sample = vec![ServerListing {
            server_id: "srv-a".into(),
            name: "Alpha".into(),
            endpoint: "198.51.100.10:30120".into(),
            profile: ServerProfile::High,
            players: 12,
            max_players: 64,
            tags: vec!["rp".into()],
            last_seen_unix: 1_750_000_000,
            ..ServerListing::default()
        }];
        let body_a = encode_server_listings_json(&sample);
        let resp_a = format!("HTTP/1.0 200 OK\r\nETag: \"v-a\"\r\n\r\n{body_a}");

        // 1. Healthy refresh from masterlist A populates cache.
        let (url_a, h_a) = serve_once(vec![resp_a]);
        let r1 = fetch_masterlist_servers_cached(&url_a, Duration::from_secs(2), &cache).unwrap();
        assert!(!r1.stale);
        assert_eq!(r1.servers.len(), 1);
        assert_eq!(r1.servers[0].name, "Alpha");
        let _ = h_a.join().unwrap();

        // 2. Outage on same masterlist A returns cached list as stale.
        let r2 = fetch_masterlist_servers_cached(&url_a, Duration::from_millis(200), &cache).unwrap();
        assert!(r2.stale);
        assert_eq!(r2.servers.len(), 1);
        assert_eq!(r2.servers[0].name, "Alpha");

        // 3. Switching to a DIFFERENT unreachable masterlist URL must NOT leak A's cached rows!
        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_url_b = format!("http://{}", unused.local_addr().unwrap());
        drop(unused);
        let cross = fetch_masterlist_servers_cached(&dead_url_b, Duration::from_millis(200), &cache);
        assert!(
            cross.is_err(),
            "cache from {url_a} leaked into different masterlist {dead_url_b}: {cross:?}"
        );

        // 4. Healthy empty directory from masterlist B must not send A's ETag and replaces old cache.
        let (url_b, h_b) = serve_once(vec!["HTTP/1.0 200 OK\r\n\r\n[]".to_owned()]);
        let r3 = fetch_masterlist_servers_cached(&url_b, Duration::from_secs(2), &cache).unwrap();
        assert!(!r3.stale);
        assert!(r3.servers.is_empty());
        let reqs_b = h_b.join().unwrap();
        assert!(
            !reqs_b[0].contains("If-None-Match: \"v-a\""),
            "ETag from masterlist A leaked to masterlist B: {}",
            reqs_b[0]
        );

        // 5. Outage on B now returns B's empty cached list (stale=true), never A's rows.
        let r4 = fetch_masterlist_servers_cached(&url_b, Duration::from_millis(200), &cache).unwrap();
        assert!(r4.stale);
        assert!(r4.servers.is_empty());

        let _ = std::fs::remove_file(&cache);
    }
}

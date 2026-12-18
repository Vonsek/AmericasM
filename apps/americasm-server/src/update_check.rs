//! Tells the server operator when this server runs behind the latest stable AmericasM release
//! (#290). The server asks GitHub for the release marked "Latest" (never pre-releases) at startup
//! and every 24 hours, logs a warning while it is behind, and shows it in the admin panel. It
//! only informs: nothing is downloaded or installed.

use std::cmp::Ordering;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often a running server checks again.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const API_HOST: &str = "api.github.com";
const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest answer read: the latest-release JSON with its notes and asset list.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// What the last check found.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdateStatus {
    /// Release this server runs.
    pub running: String,
    /// Latest stable release, once a check succeeded.
    pub latest: Option<String>,
    /// Release page of `latest`.
    pub url: Option<String>,
    /// `running` is semver-lower than `latest`.
    pub behind: bool,
    /// Unix seconds of the last check attempt.
    pub last_check_unix: Option<u64>,
    /// Why the last check failed, if it did.
    pub last_error: Option<String>,
    /// The check is switched off (`update_check = false`).
    pub disabled: bool,
}

impl UpdateStatus {
    pub fn new(running: &str, disabled: bool) -> Self {
        Self {
            running: running.to_owned(),
            disabled,
            ..Self::default()
        }
    }

    /// Records a successful check of `tag` (`v3.6.2`) at `url`.
    pub fn record_latest(&mut self, tag: &str, url: &str, now_unix: u64) {
        let latest = tag.trim().trim_start_matches('v').to_owned();
        self.behind = is_behind(&self.running, &latest);
        self.latest = Some(latest);
        self.url = Some(url.to_owned()).filter(|u| u.starts_with("https://"));
        self.last_check_unix = Some(now_unix);
        self.last_error = None;
    }

    /// Records a failed check; what an earlier check found stays.
    pub fn record_error(&mut self, err: &str, now_unix: u64) {
        self.last_check_unix = Some(now_unix);
        self.last_error = Some(err.to_owned());
    }

    /// The warning logged while the server is behind.
    pub fn behind_warning(&self) -> Option<String> {
        let latest = self.latest.as_deref().filter(|_| self.behind)?;
        Some(format!(
            "This server runs AmericasM {}, the latest release is {latest}: {}",
            self.running,
            self.url.as_deref().unwrap_or("update the server to it")
        ))
    }

    /// The `"update"` object of the admin status JSON.
    pub fn to_json(&self) -> String {
        let opt = |v: &Option<String>| match v {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_owned(),
        };
        format!(
            r#"{{"running":"{}","latest":{},"url":{},"behind":{},"last_check_unix":{},"last_error":{},"disabled":{}}}"#,
            json_escape(&self.running),
            opt(&self.latest),
            opt(&self.url),
            self.behind,
            self.last_check_unix
                .map_or_else(|| "null".to_owned(), |t| t.to_string()),
            opt(&self.last_error),
            self.disabled
        )
    }
}

/// `running` is behind `latest`: semver-lower. An equal or newer build, including an
/// experimental build newer than the stable release (`3.6.1-exp.41` against `3.6.0`), is not.
pub fn is_behind(running: &str, latest: &str) -> bool {
    !latest.trim().is_empty()
        && americasm_proto::compare_semver(running, latest) == Ordering::Less
}

/// `tag_name` and `html_url` of a `GET /repos/{repo}/releases/latest` answer.
pub fn parse_latest_release(body: &str) -> Option<(String, String)> {
    let tag = json_string_field(body, "tag_name")?;
    let url = json_string_field(body, "html_url").unwrap_or_default();
    (!tag.is_empty()).then_some((tag, url))
}

/// The first top-level-or-nested `"key": "string"` value in `body` (enough for the two flat
/// fields read here; `html_url` of the release comes before the assets' own URLs).
fn json_string_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = body.find(&needle)? + needle.len();
    let rest = body[at..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The shared status the admin API reads.
pub type SharedUpdateStatus = Arc<Mutex<UpdateStatus>>;

static CURRENT: std::sync::OnceLock<SharedUpdateStatus> = std::sync::OnceLock::new();

/// What the update check knows now; `None` when it was never started (tests, embedded servers).
pub fn current() -> Option<UpdateStatus> {
    CURRENT
        .get()
        .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

/// Starts the background check (startup, then every [`CHECK_INTERVAL`]) unless `enabled` is
/// false. The admin API then shows its status. Call once, from the server binary.
pub fn start(enabled: bool) -> SharedUpdateStatus {
    let running = americasm_proto::RELEASE_VERSION;
    let status = Arc::new(Mutex::new(UpdateStatus::new(running, !enabled)));
    let _ = CURRENT.set(Arc::clone(&status));
    if !enabled {
        tracing::info!("update check is off (update_check = false)");
        return status;
    }
    let shared = Arc::clone(&status);
    let spawned = std::thread::Builder::new()
        .name("update-check".to_owned())
        .spawn(move || {
            loop {
                let result = fetch_latest(americasm_proto::RELEASE_REPO);
                let now = now_unix();
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok((tag, url)) => {
                        st.record_latest(&tag, &url, now);
                        if let Some(w) = st.behind_warning() {
                            tracing::warn!("{w}");
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "could not check for a newer AmericasM release");
                        st.record_error(&err.to_string(), now);
                    }
                }
                drop(st);
                std::thread::sleep(CHECK_INTERVAL);
            }
        });
    if let Err(err) = spawned {
        tracing::warn!(%err, "could not start the update check");
        status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_error(&err.to_string(), now_unix());
    }
    status
}

/// One HTTPS GET of the latest stable release: short timeout, no redirects.
fn fetch_latest(repo: &str) -> io::Result<(String, String)> {
    let addr = (API_HOST, 443)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other("api.github.com did not resolve"))?;
    let tcp = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    tcp.set_read_timeout(Some(TIMEOUT))?;
    tcp.set_write_timeout(Some(TIMEOUT))?;
    let name = rustls::pki_types::ServerName::try_from(API_HOST.to_owned())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Same provider as the masterlist heartbeat (see `post_masterlist_json`).
    #[allow(deprecated)]
    let config = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tls = rustls::ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    let mut stream = rustls::StreamOwned::new(tls, tcp);
    let req = format!(
        "GET /repos/{repo}/releases/latest HTTP/1.1\r\n\
         Host: {API_HOST}\r\n\
         User-Agent: AmericasM-server/{}\r\n\
         Accept: application/vnd.github+json\r\n\
         Connection: close\r\n\r\n",
        americasm_proto::RELEASE_VERSION
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::with_capacity(16 * 1024);
    let mut buf = [0u8; 8192];
    while raw.len() < MAX_RESPONSE_BYTES {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n.min(MAX_RESPONSE_BYTES - raw.len())]);
                if crate::masterlist::http_response_complete(&raw) {
                    break;
                }
            }
            Err(err) if raw.windows(4).any(|w| w == b"\r\n\r\n") => {
                tracing::debug!(%err, "update check connection ended without a clean close");
                break;
            }
            Err(err) => return Err(err),
        }
    }
    let resp = crate::masterlist::parse_http_response(&raw)?;
    if resp.status != 200 {
        return Err(io::Error::other(format!(
            "GitHub answered HTTP {} for the latest release",
            resp.status
        )));
    }
    parse_latest_release(&resp.body)
        .ok_or_else(|| io::Error::other("GitHub's answer has no tag_name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behind_only_when_semver_lower() {
        assert!(is_behind("3.6.0", "3.6.2"));
        assert!(is_behind("3.6.2-exp.4", "3.6.2"));
        assert!(!is_behind("3.6.2", "3.6.2"));
        assert!(!is_behind("3.6.3", "3.6.2"));
        assert!(!is_behind("3.6.1-exp.41", "3.6.0"));
        assert!(!is_behind("3.6.0", ""));
    }

    #[test]
    fn latest_release_answer_is_parsed() {
        let body = r#"{"url":"https://api.github.com/repos/Vonsek/AmericasM/releases/1","html_url":"https://github.com/Vonsek/AmericasM/releases/tag/v3.6.2","id":1,"tag_name":"v3.6.2","name":"AmericasM 3.6.2","prerelease":false,"assets":[{"browser_download_url":"https://x"}]}"#;
        let (tag, url) = parse_latest_release(body).unwrap();
        assert_eq!(tag, "v3.6.2");
        assert_eq!(url, "https://github.com/Vonsek/AmericasM/releases/tag/v3.6.2");
        assert!(parse_latest_release(r#"{"message":"Not Found"}"#).is_none());
    }

    #[test]
    fn status_records_checks_and_renders_json() {
        let mut st = UpdateStatus::new("3.6.0", false);
        assert!(st.behind_warning().is_none());
        st.record_latest("v3.6.2", "https://github.com/x/y/releases/tag/v3.6.2", 100);
        assert!(st.behind);
        let w = st.behind_warning().unwrap();
        assert!(w.contains("3.6.0") && w.contains("3.6.2") && w.contains("https://github.com"));
        st.record_error("timed \"out\"", 200);
        // A failed check keeps what the last good one found.
        assert!(st.behind && st.latest.as_deref() == Some("3.6.2"));
        let json = st.to_json();
        assert!(json.contains(r#""latest":"3.6.2""#) && json.contains(r#""behind":true"#));
        assert!(json.contains(r#"timed \"out\""#) && json.contains(r#""last_check_unix":200"#));
        let off = UpdateStatus::new("3.6.2", true).to_json();
        assert!(off.contains(r#""disabled":true"#) && off.contains(r#""latest":null"#));
        // Only https release links are passed to the panel.
        st.record_latest("v3.6.2", "javascript:alert(1)", 300);
        assert!(st.url.is_none());
    }
}

#[cfg(test)]
mod live {
    /// Network check against GitHub: `cargo test -p americasm-server --lib update_check::live -- --ignored`.
    #[test]
    #[ignore = "needs network"]
    fn fetches_the_latest_release() {
        let (tag, url) = super::fetch_latest(americasm_proto::RELEASE_REPO).expect("fetch");
        assert!(tag.starts_with('v'), "{tag}");
        assert!(url.starts_with("https://github.com/"), "{url}");
        eprintln!("latest {tag} {url}");
    }
}

//! Masterlist reporting helpers: monotonic timestamps, HTTP response parsing, and the
//! `POST /v1/server-info` schedule (coalescing, periodic refresh and backoff).
//!
//! Everything here is pure so the timing rules can be unit-tested without sockets. The server
//! tick in `server.rs` owns the worker thread and calls into these helpers.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use americasm_proto::{
    MAX_SERVER_INFO_PLAYER_NAME_LEN, MAX_SERVER_INFO_PLAYERS, MAX_SERVER_INFO_RESOURCES,
    ReportedResource, SERVER_INFO_MIN_INTERVAL_SECS, SERVER_INFO_REFRESH_SECS,
    is_valid_resource_name,
};

/// How often a heartbeat is sent. The masterlist drops a server after 150 s without one.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Largest HTTP body sent to or read from the masterlist.
pub const MAX_MASTERLIST_BODY_BYTES: usize = 256 * 1024;

/// Minimum socket connect, read and write timeout for masterlist requests.
pub const MASTERLIST_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the tick looks for resource or player changes worth a new report.
pub const SERVER_INFO_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The unchanged report is re-sent a little before [`SERVER_INFO_REFRESH_SECS`], so a slow
/// request never lets the website mark the player list out of date.
pub const SERVER_INFO_REFRESH: Duration = Duration::from_secs(SERVER_INFO_REFRESH_SECS - 5);

/// Smallest wait after a rejected or failed report.
pub const SERVER_INFO_MIN_BACKOFF: Duration = Duration::from_secs(SERVER_INFO_MIN_INTERVAL_SECS);

/// Wait before asking again when the masterlist has no server-info endpoint.
pub const SERVER_INFO_UNSUPPORTED_RETRY: Duration = Duration::from_secs(60 * 60);

/// Longest wait after repeated rejected or failed reports.
pub const SERVER_INFO_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Unix timestamps that never go backwards, so a clock step back never makes the masterlist
/// answer `stale_heartbeat` or `stale_report`.
#[derive(Debug, Default)]
pub struct MonotonicUnix {
    last: AtomicU64,
}

impl MonotonicUnix {
    /// `now_unix`, or the previous value when the clock went back (never smaller than before).
    pub fn next(&self, now_unix: u64) -> u64 {
        let prev = self.last.fetch_max(now_unix, Ordering::Relaxed);
        prev.max(now_unix)
    }

    /// Like [`Self::next`] but always strictly larger than the previous value.
    pub fn next_strict(&self, now_unix: u64) -> u64 {
        let mut prev = self.last.load(Ordering::Relaxed);
        loop {
            let next = now_unix.max(prev.saturating_add(1));
            match self
                .last
                .compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }
}

/// Status code and body of one masterlist answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MasterlistResponse {
    pub status: u16,
    pub body: String,
}

impl MasterlistResponse {
    /// The JSON `"error"` code of a rejection, if any.
    pub fn error_code(&self) -> Option<String> {
        json_string_field(&self.body, "error")
    }

    /// The `"join_url"` the masterlist returns for a server with `sv_privacy` on.
    pub fn join_url(&self) -> Option<String> {
        json_string_field(&self.body, "join_url").filter(|u| u.starts_with("https://"))
    }

    /// The body shortened for a log line.
    pub fn body_for_log(&self) -> String {
        let body = self.body.trim();
        let mut end = body.len().min(512);
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body[..end].to_owned()
    }
}

/// Parses a complete `HTTP/1.x` response (the connection was closed by the masterlist).
/// Handles `Content-Length`, chunked transfer encoding and bodies read until close.
pub fn parse_http_response(raw: &[u8]) -> io::Result<MasterlistResponse> {
    let bad = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_owned());
    let line_end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let status = std::str::from_utf8(&raw[..line_end])
        .ok()
        .and_then(|s| s.strip_prefix("HTTP/1."))
        .and_then(|s| s.get(2..5))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| bad("masterlist sent no HTTP status line"))?;
    let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(MasterlistResponse {
            status,
            body: String::new(),
        });
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
    let mut body = &raw[head_end + 4..];
    let header = |name: &str| {
        head.lines()
            .find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_owned()))
    };
    let decoded;
    if header("transfer-encoding:").is_some_and(|v| v.contains("chunked")) {
        decoded = decode_chunked(body)
            .ok_or_else(|| bad("masterlist sent a chunked body over the size limit"))?;
        body = &decoded;
    } else if let Some(len) = header("content-length:").and_then(|v| v.parse::<usize>().ok()) {
        body = &body[..len.min(body.len())];
    }
    Ok(MasterlistResponse {
        status,
        body: String::from_utf8_lossy(body).into_owned(),
    })
}

/// Whether `raw` already holds the whole answer: headers and a `Content-Length` body, or the
/// final chunk of a chunked body. Without either, the answer ends when the connection closes.
pub fn http_response_complete(raw: &[u8]) -> bool {
    let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
    let body = &raw[head_end + 4..];
    if head.contains("transfer-encoding:") && head.contains("chunked") {
        return body.ends_with(b"0\r\n\r\n");
    }
    head.lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .is_some_and(|len| body.len() >= len)
}

/// The decoded body, or `None` when the chunk sizes add up past [`MAX_MASTERLIST_BODY_BYTES`]
/// (a hostile size such as `ffffffffffffffff` must not overflow the sum).
fn decode_chunked(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") {
        let size_text = String::from_utf8_lossy(&data[..line_end]);
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if out
            .len()
            .checked_add(size)
            .is_none_or(|total| total > MAX_MASTERLIST_BODY_BYTES)
        {
            return None;
        }
        let take = size.min(data.len());
        out.extend_from_slice(&data[..take]);
        data = data.get(take + 2..).unwrap_or(&[]);
    }
    Some(out)
}

/// Reads a top-level string field from a JSON object (full escape decoding, never matches
/// inside another value).
fn json_string_field(body: &str, key: &str) -> Option<String> {
    // First JSON value only: a stray byte after the object must not hide the answer.
    let value: serde_json::Value = serde_json::Deserializer::from_str(body.trim())
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    value.as_object()?.get(key)?.as_str().map(str::to_owned)
}

/// The player list for a report: real names only when the owner chose to publish them, else
/// `"Player"` once per player, so names never leave this server and the count stays right.
pub fn reported_players(
    names: impl IntoIterator<Item = String>,
    publish_names: bool,
) -> impl Iterator<Item = String> {
    names.into_iter().map(move |name| {
        if publish_names {
            name
        } else {
            "Player".to_owned()
        }
    })
}

/// Keeps resources the masterlist accepts (valid names, at most 1024) sorted by name, and
/// player names cut to 64 bytes (at most 2048), so one odd name never gets the whole report
/// refused.
pub fn prepare_server_info(
    resources: impl IntoIterator<Item = (String, bool)>,
    players: impl IntoIterator<Item = String>,
) -> (Vec<ReportedResource>, Vec<String>) {
    let mut resources: Vec<ReportedResource> = resources
        .into_iter()
        .filter(|(name, _)| is_valid_resource_name(name))
        .map(|(name, started)| ReportedResource { name, started })
        .collect();
    resources.sort_by(|a, b| a.name.cmp(&b.name));
    resources.dedup_by(|a, b| a.name == b.name);
    resources.truncate(MAX_SERVER_INFO_RESOURCES);
    let mut players: Vec<String> = players
        .into_iter()
        .take(MAX_SERVER_INFO_PLAYERS)
        .map(|mut name| {
            let mut end = name.len().min(MAX_SERVER_INFO_PLAYER_NAME_LEN);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            name.truncate(end);
            name
        })
        .collect();
    players.sort();
    (resources, players)
}

/// Hash of the report contents, to tell whether anything changed since the last report.
pub fn server_info_fingerprint(resources: &[ReportedResource], players: &[String]) -> u64 {
    let mut h = DefaultHasher::new();
    for r in resources {
        r.name.hash(&mut h);
        r.started.hash(&mut h);
    }
    players.hash(&mut h);
    h.finish()
}

/// What the masterlist said about one server-info report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReportOutcome {
    /// 2xx: stored.
    Stored,
    /// 409 `send_heartbeat_first`: the listing is gone; send a heartbeat, then the report.
    SendHeartbeatFirst,
    /// 409 `stale_report`: the timestamp was not newer than the last report.
    Stale,
    /// 429 (`report_too_frequent`): wait before the next report.
    TooFrequent,
    /// 404, 405 or 501: this masterlist has no server-info endpoint. Not an error.
    Unsupported,
    /// Any other answer, or no answer at all.
    Failed(String),
}

impl ReportOutcome {
    /// Classifies a masterlist answer (or a transport error) to `POST /v1/server-info`.
    pub fn classify(result: Result<&MasterlistResponse, &str>) -> Self {
        let resp = match result {
            Ok(resp) => resp,
            Err(err) => return Self::Failed(err.to_owned()),
        };
        let code = resp.error_code().unwrap_or_default();
        match resp.status {
            200..=299 => Self::Stored,
            409 if code == "send_heartbeat_first" => Self::SendHeartbeatFirst,
            409 if code == "stale_report" => Self::Stale,
            429 => Self::TooFrequent,
            404 | 405 | 501 => Self::Unsupported,
            status => Self::Failed(format!("HTTP {status}: {}", resp.body_for_log())),
        }
    }
}

/// What the tick must do after a report answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerAction {
    None,
    /// Send a heartbeat now; the report follows once it is accepted.
    SendHeartbeat,
}

/// Decides when the next `POST /v1/server-info` goes out.
///
/// Reports start after the first accepted heartbeat. A change is sent at most once every
/// [`SERVER_INFO_MIN_INTERVAL_SECS`] (changes in between are coalesced into the next report),
/// and the same report is re-sent every [`SERVER_INFO_REFRESH`]. Only one report is in flight
/// at a time.
#[derive(Debug, Default)]
pub struct ServerInfoScheduler {
    heartbeat_accepted: bool,
    in_flight: Option<u64>,
    last_sent: Option<Instant>,
    last_checked: Option<Instant>,
    stored_fingerprint: Option<u64>,
    retry_at: Option<Instant>,
    backoff: Duration,
}

impl ServerInfoScheduler {
    /// A heartbeat got a 2xx answer.
    pub fn on_heartbeat_accepted(&mut self) {
        self.heartbeat_accepted = true;
    }

    /// Whether the tick should gather resources and players now. Cheap; rate-limits itself to
    /// one check per [`SERVER_INFO_CHECK_INTERVAL`].
    pub fn check_due(&mut self, now: Instant) -> bool {
        let elapsed = |t: Option<Instant>, d: Duration| {
            t.is_none_or(|t| now.saturating_duration_since(t) >= d)
        };
        let due = self.heartbeat_accepted
            && self.in_flight.is_none()
            && self.retry_at.is_none_or(|t| now >= t)
            && elapsed(
                self.last_sent,
                Duration::from_secs(SERVER_INFO_MIN_INTERVAL_SECS),
            )
            && elapsed(self.last_checked, SERVER_INFO_CHECK_INTERVAL);
        if due {
            self.last_checked = Some(now);
        }
        due
    }

    /// Whether a report with `fingerprint` should be sent now (changed, or due for a refresh).
    pub fn wants(&self, now: Instant, fingerprint: u64) -> bool {
        self.stored_fingerprint != Some(fingerprint)
            || self
                .last_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= SERVER_INFO_REFRESH)
    }

    /// A report with `fingerprint` was handed to the worker.
    pub fn mark_sent(&mut self, now: Instant, fingerprint: u64) {
        self.in_flight = Some(fingerprint);
        self.last_sent = Some(now);
    }

    /// The worker could not take the report (queue full); try again on the next check.
    pub fn mark_not_sent(&mut self) {
        self.in_flight = None;
    }

    /// Applies the answer to the report in flight.
    pub fn on_outcome(&mut self, now: Instant, outcome: &ReportOutcome) -> SchedulerAction {
        let sent = self.in_flight.take();
        match outcome {
            ReportOutcome::Stored => {
                self.stored_fingerprint = sent;
                self.backoff = Duration::ZERO;
                self.retry_at = None;
                SchedulerAction::None
            }
            ReportOutcome::Stale => {
                // The next report carries a newer timestamp; send it on the next check.
                self.stored_fingerprint = None;
                SchedulerAction::None
            }
            ReportOutcome::SendHeartbeatFirst => {
                self.stored_fingerprint = None;
                self.heartbeat_accepted = false;
                self.back_off(now);
                SchedulerAction::SendHeartbeat
            }
            ReportOutcome::TooFrequent | ReportOutcome::Failed(_) => {
                self.stored_fingerprint = None;
                self.back_off(now);
                SchedulerAction::None
            }
            ReportOutcome::Unsupported => {
                // Heartbeats alone keep the listing. Ask again much later, so a masterlist
                // that gains the endpoint gets reports without a server restart.
                self.stored_fingerprint = None;
                self.backoff = Duration::ZERO;
                self.retry_at = Some(now + SERVER_INFO_UNSUPPORTED_RETRY);
                SchedulerAction::None
            }
        }
    }

    fn back_off(&mut self, now: Instant) {
        self.backoff = (self.backoff * 2).clamp(SERVER_INFO_MIN_BACKOFF, SERVER_INFO_MAX_BACKOFF);
        self.retry_at = Some(now + self.backoff);
    }

    /// The current wait after failures (zero when the last report was stored).
    pub fn backoff(&self) -> Duration {
        self.backoff
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_string_field_decodes_unicode_and_ignores_values() {
        assert_eq!(
            super::json_string_field(r#"{"error":"caf\u00e9 \"x\""}"#, "error").as_deref(),
            Some("caf\u{e9} \"x\"")
        );
        // The key name inside another value must not match.
        assert_eq!(
            super::json_string_field(r#"{"msg":"\"error\": \"fake\"","error":"real"}"#, "error")
                .as_deref(),
            Some("real")
        );
        assert_eq!(super::json_string_field(r#"{"msg":"\"error\": \"fake\""}"#, "error"), None);
        assert_eq!(super::json_string_field("not json", "error"), None);
    }

    use super::*;

    fn resp(status: u16, body: &str) -> MasterlistResponse {
        MasterlistResponse {
            status,
            body: body.to_owned(),
        }
    }

    #[test]
    fn chunked_size_overflow_fails_instead_of_panicking() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
2\r\nok\r\nffffffffffffffff\r\nxx\r\n0\r\n\r\n";
        assert!(parse_http_response(raw).is_err());
        let fine = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(fine).unwrap().body, "ok");
    }

    #[test]
    fn timestamps_never_go_backwards() {
        let clock = MonotonicUnix::default();
        assert_eq!(clock.next(1_000), 1_000);
        assert_eq!(clock.next(990), 1_000);
        assert_eq!(clock.next(1_005), 1_005);
        assert_eq!(clock.next_strict(1_005), 1_006);
        assert_eq!(clock.next_strict(1_000), 1_007);
        assert_eq!(clock.next_strict(2_000), 2_000);
        assert_eq!(clock.next(1_500), 2_000);
    }

    #[test]
    fn http_answers_are_parsed_with_body() {
        let r = parse_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 63\r\n\r\n{\"status\":\"ok\",\"join_url\":\"https://americasm.tech/join/abcd\"}xx",
        )
        .unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(
            r.join_url().as_deref(),
            Some("https://americasm.tech/join/abcd")
        );
        let chunked = parse_http_response(
            b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n10\r\n{\"error\":\"endpoi\r\n10\r\nnt_ip_mismatch\"}\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(chunked.status, 403);
        assert_eq!(
            chunked.error_code().as_deref(),
            Some("endpoint_ip_mismatch")
        );
        assert!(http_response_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
        ));
        assert!(!http_response_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}"
        ));
        assert!(!http_response_complete(b"HTTP/1.1 200 OK\r\n\r\n{}"));
        assert!(http_response_complete(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n"
        ));
        let bare = parse_http_response(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        assert_eq!((bare.status, bare.body.as_str()), (204, ""));
        assert!(parse_http_response(b"garbage").is_err());
        assert_eq!(resp(200, r#"{"status":"ok"}"#).join_url(), None);
        assert_eq!(resp(200, r#"{"join_url":"javascript:x"}"#).join_url(), None);
    }

    #[test]
    fn report_answers_are_classified() {
        use ReportOutcome::*;
        let c = |s, b| ReportOutcome::classify(Ok(&resp(s, b)));
        assert_eq!(c(200, "{}"), Stored);
        assert_eq!(
            c(409, r#"{"error":"send_heartbeat_first"}"#),
            SendHeartbeatFirst
        );
        assert_eq!(c(409, r#"{"error": "stale_report"}"#), Stale);
        assert_eq!(c(429, r#"{"error":"report_too_frequent"}"#), TooFrequent);
        assert!(matches!(c(401, r#"{"error":"bad sig"}"#), Failed(m) if m.contains("bad sig")));
        assert!(matches!(ReportOutcome::classify(Err("refused")), Failed(_)));
        for status in [404, 405, 501] {
            assert_eq!(c(status, "not found"), Unsupported);
        }
    }

    #[test]
    fn a_masterlist_without_server_info_is_left_alone_for_an_hour() {
        let t0 = Instant::now();
        let mut s = ServerInfoScheduler::default();
        s.on_heartbeat_accepted();
        assert!(s.check_due(t0));
        s.mark_sent(t0, 1);
        assert_eq!(
            s.on_outcome(t0, &ReportOutcome::Unsupported),
            SchedulerAction::None
        );
        // Later heartbeats are still accepted and do not bring the report back early.
        s.on_heartbeat_accepted();
        assert!(!s.check_due(t0 + SERVER_INFO_UNSUPPORTED_RETRY - Duration::from_secs(1)));
        assert!(s.check_due(t0 + SERVER_INFO_UNSUPPORTED_RETRY));
        assert!(s.wants(t0 + SERVER_INFO_UNSUPPORTED_RETRY, 1));
    }

    #[test]
    fn player_names_are_replaced_unless_published() {
        let names = || ["Zed".to_owned(), "Alice".to_owned()];
        let hidden: Vec<String> = reported_players(names(), false).collect();
        assert_eq!(hidden, ["Player", "Player"]);
        let shown: Vec<String> = reported_players(names(), true).collect();
        assert_eq!(shown, names());
    }

    #[test]
    fn reports_wait_for_the_first_heartbeat_and_coalesce_changes() {
        let t0 = Instant::now();
        let mut s = ServerInfoScheduler::default();
        assert!(!s.check_due(t0), "no report before an accepted heartbeat");
        s.on_heartbeat_accepted();
        assert!(s.check_due(t0));
        assert!(s.wants(t0, 1));
        s.mark_sent(t0, 1);
        // Nothing while the report is in flight.
        assert!(!s.check_due(t0 + Duration::from_secs(5)));
        assert_eq!(
            s.on_outcome(t0, &ReportOutcome::Stored),
            SchedulerAction::None
        );
        // Changes within 2 s of the last report wait (and coalesce) until 2 s have passed.
        assert!(!s.check_due(t0 + Duration::from_millis(1_500)));
        let t2 = t0 + Duration::from_secs(2);
        assert!(s.check_due(t2));
        assert!(!s.wants(t2, 1), "unchanged report is not re-sent early");
        assert!(s.wants(t2, 2), "a change is sent");
        // Checks are rate-limited to one per second.
        assert!(!s.check_due(t2 + Duration::from_millis(500)));
        // An unchanged report is refreshed before the 60 s deadline.
        let refresh = t0 + SERVER_INFO_REFRESH;
        assert!(s.check_due(refresh));
        assert!(s.wants(refresh, 1));
        assert!(SERVER_INFO_REFRESH < Duration::from_secs(SERVER_INFO_REFRESH_SECS));
    }

    #[test]
    fn rejections_back_off_and_heartbeat_first_resends_heartbeat() {
        let t0 = Instant::now();
        let mut s = ServerInfoScheduler::default();
        s.on_heartbeat_accepted();
        assert!(s.check_due(t0));
        s.mark_sent(t0, 7);
        assert_eq!(
            s.on_outcome(t0, &ReportOutcome::TooFrequent),
            SchedulerAction::None
        );
        assert_eq!(s.backoff(), SERVER_INFO_MIN_BACKOFF);
        assert!(!s.check_due(t0 + Duration::from_secs(1)));
        let t1 = t0 + Duration::from_secs(2);
        assert!(s.check_due(t1));
        assert!(s.wants(t1, 7), "a refused report is sent again");
        s.mark_sent(t1, 7);
        s.on_outcome(t1, &ReportOutcome::Failed("HTTP 500".into()));
        assert_eq!(s.backoff(), SERVER_INFO_MIN_BACKOFF * 2);
        // Backoff doubles up to the cap.
        let mut t = t1;
        for _ in 0..10 {
            t += s.backoff();
            assert!(s.check_due(t));
            s.mark_sent(t, 7);
            s.on_outcome(t, &ReportOutcome::Failed("down".into()));
        }
        assert_eq!(s.backoff(), SERVER_INFO_MAX_BACKOFF);
        t += s.backoff();
        assert!(s.check_due(t));
        s.mark_sent(t, 7);
        assert_eq!(
            s.on_outcome(t, &ReportOutcome::SendHeartbeatFirst),
            SchedulerAction::SendHeartbeat
        );
        // No report until the next heartbeat is accepted.
        t += SERVER_INFO_MAX_BACKOFF;
        assert!(!s.check_due(t));
        s.on_heartbeat_accepted();
        assert!(s.check_due(t));
        s.mark_sent(t, 7);
        s.on_outcome(t, &ReportOutcome::Stored);
        assert_eq!(s.backoff(), Duration::ZERO);
        // A full worker queue drops nothing permanently.
        let t = t + Duration::from_secs(60);
        assert!(s.check_due(t));
        s.mark_sent(t, 8);
        s.mark_not_sent();
        assert!(s.check_due(t + Duration::from_secs(2)));
    }

    #[test]
    fn report_contents_are_trimmed_to_what_the_masterlist_accepts() {
        let long = "é".repeat(40);
        let (resources, players) = prepare_server_info(
            vec![
                ("chat".to_owned(), true),
                ("<bad>".to_owned(), true),
                ("[jobs]/police".to_owned(), false),
                ("chat".to_owned(), true),
            ],
            vec!["Zed".to_owned(), long, "Al".to_owned()],
        );
        let names: Vec<_> = resources
            .iter()
            .map(|r| (r.name.as_str(), r.started))
            .collect();
        assert_eq!(names, [("[jobs]/police", false), ("chat", true)]);
        assert_eq!(players[0], "Al");
        assert_eq!(players[1], "Zed");
        assert_eq!(players[2].len(), 64);
        let fp = server_info_fingerprint(&resources, &players);
        let mut stopped = resources.clone();
        stopped[1].started = false;
        assert_ne!(fp, server_info_fingerprint(&stopped, &players));
        assert_ne!(fp, server_info_fingerprint(&resources, &players[..2]));
    }
}

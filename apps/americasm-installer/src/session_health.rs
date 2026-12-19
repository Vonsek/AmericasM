//! Session health: did the last game session end cleanly?
//!
//! When the launcher starts the game it writes `session.txt` in its app folder (time, game
//! process, AmericasM version, host, the multiplayer data folder). The next time the launcher
//! opens or starts the game, it settles that session:
//!
//! - **clean** when the client wrote `stage=clean_exit` to `boot-state.txt` during it,
//! - **abnormal** when the client got further than loading but never exited cleanly, or a new
//!   `asi-crash.log` report was written,
//! - **unknown** otherwise (the mod never loaded; the launcher's own start watcher reports that).
//!
//! An abnormal session leaves a notice (`crash-notice.txt`) the launcher shows once, with the
//! crash ID from [`crate::crash_id`]. Every settled session is counted per AmericasM version,
//! host and title build in `session-stats.txt`; with bug reports on, those counts go to the
//! developers as an `americasm.sessions/1` report so they can see the crash-free rate of each
//! build. A fatal problem the client explains itself (`last-error.txt` in the data folder) is
//! shown on the next start instead of a game that silently closed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::crash_id::{self, CrashInfo};

/// The running session, in the launcher's app folder.
pub const SESSION_FILENAME: &str = "session.txt";
/// The notice about the last session, shown once.
pub const NOTICE_FILENAME: &str = "crash-notice.txt";
/// Settled sessions not yet reported.
pub const STATS_FILENAME: &str = "session-stats.txt";
/// Written by the client into the data folder when it stops on a problem it understands.
pub const LAST_ERROR_FILENAME: &str = "last-error.txt";
/// Written by the client into the data folder when the game dies (`crash_dump.rs`).
pub const DUMP_FILENAME: &str = "last-crash.dmp";
/// Written by the client when the game process ends normally with no crash before it (for
/// example the window's close button), in `<data-mp>`.
pub const EXIT_MARK_FILENAME: &str = "exit-clean.txt";
/// Folder in the launcher's app folder where crash dumps are kept until sent or replaced.
pub const DUMPS_DIR: &str = "crash-dumps";
/// Persisted baseline/dedup ledger across settled sessions in `app_dir`.
const SESSION_LEDGER_FILENAME: &str = "session-ledger.txt";
/// Crash dumps kept on the PC.
pub const MAX_KEPT_DUMPS: usize = 3;
/// Largest dump that goes out with "Send this crash" (a bigger one stays on the PC).
pub const MAX_SENT_DUMP_BYTES: u64 = 300 * 1024;
/// Largest dump file the launcher reads to compress for sending.
pub const MAX_DUMP_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Written by the client into the data folder: the title build it is running on.
pub const TITLE_BUILD_FILENAME: &str = "title-build.txt";
/// Schema of the session counts report.
pub const STATS_SCHEMA: &str = "americasm.sessions/1";
/// Rows kept in the stats file (one per version, host and title build).
const MAX_STATS_ROWS: usize = 64;
/// Largest file this module reads.
const MAX_READ: u64 = 256 * 1024;
/// File times may lag the session start a little (FAT, network drives).
const CLOCK_SLACK_SECS: u64 = 2;

/// A game start, as the launcher recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStart {
    pub started_utc: String,
    pub started_unix: u64,
    pub pid: u32,
    pub client_version: String,
    pub host: String,
    pub os: String,
    pub data_mp_dir: PathBuf,
}

/// How a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Clean,
    Abnormal,
    Unknown,
}

impl Outcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Abnormal => "abnormal",
            Self::Unknown => "unknown",
        }
    }
}

/// A problem the client explained itself before it stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastError {
    pub code: String,
    pub text: String,
}

/// A settled session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionResult {
    pub start: SessionStart,
    pub outcome: Outcome,
    /// Last `boot-state.txt` stage of the session (`in_world`, `connected`, ...), or
    /// `not_started` when the client never wrote one.
    pub stage: String,
    pub title_build: String,
    pub crash: Option<CrashInfo>,
    pub error: Option<LastError>,
}

/// What the launcher shows after an abnormal session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrashNotice {
    pub when_utc: String,
    pub client_version: String,
    pub stage: String,
    pub crash_id: String,
    pub signature: String,
    pub kind: String,
    pub error_text: String,
    /// The local crash dump of this crash, when the client wrote one.
    pub dump_path: String,
    /// The crash log the notice was made from (for "Send this crash").
    pub crash_log: String,
    pub sent: bool,
}

/// One row of session counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatRow {
    pub client_version: String,
    pub host: String,
    pub title_build: String,
    pub clean: u32,
    pub abnormal: u32,
}

/// `key=value` lines: values are single-line, `=`-safe in the value part.
fn kv_text(pairs: &[(&str, &str)]) -> String {
    let mut s = String::new();
    for (k, v) in pairs {
        let v: String = v
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        s.push_str(k);
        s.push('=');
        s.push_str(&v);
        s.push('\n');
    }
    s
}

fn kv_get<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

fn read_small(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_READ {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

fn mtime_unix(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Seconds since 1970 for `t`.
pub fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl SessionStart {
    fn to_text(&self) -> String {
        kv_text(&[
            ("started_utc", &self.started_utc),
            ("started_unix", &self.started_unix.to_string()),
            ("pid", &self.pid.to_string()),
            ("client_version", &self.client_version),
            ("host", &self.host),
            ("os", &self.os),
            ("data_mp_dir", &self.data_mp_dir.to_string_lossy()),
        ])
    }

    fn parse(text: &str) -> Option<Self> {
        Some(Self {
            started_utc: kv_get(text, "started_utc")?.to_owned(),
            started_unix: kv_get(text, "started_unix")?.parse().ok()?,
            pid: kv_get(text, "pid")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            client_version: kv_get(text, "client_version").unwrap_or("").to_owned(),
            host: kv_get(text, "host").unwrap_or("").to_owned(),
            os: kv_get(text, "os").unwrap_or("").to_owned(),
            data_mp_dir: PathBuf::from(kv_get(text, "data_mp_dir")?),
        })
    }
}

impl CrashNotice {
    fn to_text(&self) -> String {
        let mut s = kv_text(&[
            ("when_utc", &self.when_utc),
            ("client_version", &self.client_version),
            ("stage", &self.stage),
            ("crash_id", &self.crash_id),
            ("signature", &self.signature),
            ("kind", &self.kind),
            ("error_text", &self.error_text),
            ("dump_path", &self.dump_path),
            ("sent", if self.sent { "1" } else { "0" }),
        ]);
        s.push_str("crash_log=\n");
        s.push_str(&self.crash_log);
        s
    }

    fn parse(text: &str) -> Option<Self> {
        let (head, log) = text.split_once("crash_log=\n").unwrap_or((text, ""));
        Some(Self {
            when_utc: kv_get(head, "when_utc")?.to_owned(),
            client_version: kv_get(head, "client_version").unwrap_or("").to_owned(),
            stage: kv_get(head, "stage").unwrap_or("").to_owned(),
            crash_id: kv_get(head, "crash_id").unwrap_or("").to_owned(),
            signature: kv_get(head, "signature").unwrap_or("").to_owned(),
            kind: kv_get(head, "kind").unwrap_or("").to_owned(),
            error_text: kv_get(head, "error_text").unwrap_or("").to_owned(),
            dump_path: kv_get(head, "dump_path").unwrap_or("").to_owned(),
            crash_log: log.to_owned(),
            sent: kv_get(head, "sent") == Some("1"),
        })
    }

    /// The stage as words for the player.
    pub fn stage_words(&self) -> &'static str {
        match self.stage.as_str() {
            "attached" | "hooks_installed" | "not_started" => "while the game was starting",
            "overlay_first_present" => "while connecting to a server",
            "connected" => "while downloading server resources",
            "resources_done" => "while loading the world",
            _ => "while playing",
        }
    }

    /// Deterministic fingerprint of this notice for deduplication across runs.
    pub fn fingerprint(&self) -> String {
        let mut h = blake3::Hasher::new();
        for part in [
            self.when_utc.as_str(),
            self.client_version.as_str(),
            self.stage.as_str(),
            self.crash_id.as_str(),
            self.signature.as_str(),
            self.kind.as_str(),
            self.error_text.as_str(),
        ] {
            h.update(part.as_bytes());
            h.update(&[0]);
        }
        h.finalize().to_hex()[..16].to_owned()
    }
}

/// Reads the client's `last-error.txt` (`code=`, `text=`).
pub fn parse_last_error(text: &str) -> Option<LastError> {
    let text_v = kv_get(text, "text")?.trim();
    if text_v.is_empty() {
        return None;
    }
    Some(LastError {
        code: kv_get(text, "code")
            .unwrap_or("error")
            .chars()
            .take(40)
            .collect(),
        text: text_v.chars().take(600).collect(),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionLedger {
    pending_crash_offset: u64,
    pending_boot_stamp: String,
    last_abnormal_boot_stamp: String,
}

impl SessionLedger {
    fn load(app_dir: &Path) -> Self {
        let Some(text) = read_small(&app_dir.join(SESSION_LEDGER_FILENAME)) else {
            return Self::default();
        };
        Self {
            pending_crash_offset: kv_get(&text, "pending_crash_offset")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            pending_boot_stamp: kv_get(&text, "pending_boot_stamp")
                .unwrap_or("")
                .to_owned(),
            last_abnormal_boot_stamp: kv_get(&text, "last_abnormal_boot_stamp")
                .unwrap_or("")
                .to_owned(),
        }
    }

    fn save(&self, app_dir: &Path) {
        let text = kv_text(&[
            (
                "pending_crash_offset",
                &self.pending_crash_offset.to_string(),
            ),
            ("pending_boot_stamp", &self.pending_boot_stamp),
            ("last_abnormal_boot_stamp", &self.last_abnormal_boot_stamp),
        ]);
        let _ = write_atomic(&app_dir.join(SESSION_LEDGER_FILENAME), &text);
    }
}

fn file_stamp(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_READ {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map_or(0, |d| d.as_nanos());
    let bytes = fs::read(path).ok()?;
    let hash = &blake3::hash(&bytes).to_hex()[..16];
    Some(format!("{mtime_ns}:{}:{hash}", meta.len()))
}

fn read_crash_since(path: &Path, offset: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let base = if offset <= len { offset } else { 0 };
    if base >= len {
        return None;
    }
    let start = base.max(len.saturating_sub(MAX_READ));
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((len - start).min(MAX_READ) as usize);
    file.take(MAX_READ).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Records that the game was just started. Settles a session left from an earlier start first.
pub fn begin(app_dir: &Path, start: &SessionStart, is_running: &dyn Fn(u32) -> bool) {
    let _ = finish_previous(app_dir, is_running);
    let mut ledger = SessionLedger::load(app_dir);
    let crash_path = start.data_mp_dir.join(crate::ASI_CRASH_LOG_FILENAME);
    ledger.pending_crash_offset = fs::symlink_metadata(&crash_path)
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len());
    ledger.pending_boot_stamp =
        file_stamp(&start.data_mp_dir.join(crate::launch_watch::BOOT_STATE_FILENAME))
            .unwrap_or_default();
    ledger.save(app_dir);
    let _ = write_atomic(&app_dir.join(SESSION_FILENAME), &start.to_text());
}

/// Settles the recorded session if its game is no longer running: counts it, and leaves a
/// notice when it ended abnormally. `None` when there is nothing to settle yet.
pub fn finish_previous(app_dir: &Path, is_running: &dyn Fn(u32) -> bool) -> Option<SessionResult> {
    let path = app_dir.join(SESSION_FILENAME);
    let text = read_small(&path)?;
    let Some(start) = SessionStart::parse(&text) else {
        let _ = fs::remove_file(&path);
        return None;
    };
    if start.pid != 0 && is_running(start.pid) {
        return None;
    }
    let mut ledger = SessionLedger::load(app_dir);
    let (result, crash_slice, boot_stamp) = evaluate_with_baseline(
        &start,
        ledger.pending_crash_offset,
        &ledger.pending_boot_stamp,
        &ledger.last_abnormal_boot_stamp,
    );
    let _ = fs::remove_file(&path);
    ledger.pending_crash_offset = 0;
    ledger.pending_boot_stamp.clear();
    if result.outcome == Outcome::Abnormal
        && let Some(stamp) = boot_stamp
    {
        ledger.last_abnormal_boot_stamp = stamp;
    }
    ledger.save(app_dir);

    record_stats(app_dir, &result);
    if result.outcome == Outcome::Abnormal || result.error.is_some() {
        let notice = CrashNotice {
            when_utc: result.start.started_utc.clone(),
            client_version: result.start.client_version.clone(),
            stage: result.stage.clone(),
            crash_id: result
                .crash
                .as_ref()
                .map(|c| c.crash_id.clone())
                .unwrap_or_default(),
            signature: result
                .crash
                .as_ref()
                .map(|c| c.signature.clone())
                .unwrap_or_default(),
            kind: result
                .crash
                .as_ref()
                .map(|c| c.kind.clone())
                .unwrap_or_default(),
            error_text: result
                .error
                .as_ref()
                .map(|e| e.text.clone())
                .unwrap_or_default(),
            dump_path: keep_dump(app_dir, &result)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            crash_log: if result.crash.is_some() {
                tail_lines(&crash_slice.unwrap_or_default(), 200)
            } else {
                String::new()
            },
            sent: false,
        };
        let already_sent = load_notice(app_dir)
            .is_some_and(|prev| prev.sent && prev.fingerprint() == notice.fingerprint());
        if !already_sent {
            let _ = write_atomic(&app_dir.join(NOTICE_FILENAME), &notice.to_text());
        }
    }
    Some(result)
}

/// Moves the client's dump of this session's crash into the launcher's folder, keeping the
/// newest [`MAX_KEPT_DUMPS`]. A dump without a crash report of this session is deleted.
fn keep_dump(app_dir: &Path, r: &SessionResult) -> Option<PathBuf> {
    let src = r.start.data_mp_dir.join(DUMP_FILENAME);
    let fresh = mtime_unix(&src)
        .is_some_and(|t| t >= r.start.started_unix.saturating_sub(CLOCK_SLACK_SECS));
    if !fresh || r.crash.is_none() {
        let _ = fs::remove_file(&src);
        return None;
    }
    let dir = app_dir.join(DUMPS_DIR);
    fs::create_dir_all(&dir).ok()?;
    let dst = dir.join(format!("crash-{}.dmp", r.start.started_unix));
    if fs::rename(&src, &dst).is_err() {
        fs::copy(&src, &dst).ok()?;
        let _ = fs::remove_file(&src);
    }
    let mut all: Vec<(u64, PathBuf)> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "dmp"))
        .map(|p| (mtime_unix(&p).unwrap_or(0), p))
        .collect();
    all.sort();
    while all.len() > MAX_KEPT_DUMPS {
        let _ = fs::remove_file(all.remove(0).1);
    }
    Some(dst)
}

/// The notice's dump, when it exists and is small enough to send.
pub fn dump_to_send(n: &CrashNotice) -> Option<DumpToSend> {
    if n.dump_path.is_empty() {
        return None;
    }
    let p = Path::new(&n.dump_path);
    let meta = fs::symlink_metadata(p).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_DUMP_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(p).ok()?;
    // A minidump starts with "MDMP".
    if !bytes.starts_with(b"MDMP") {
        return None;
    }
    // Filtered dumps are mostly zeroes and compress well; only the gzip size counts.
    use std::io::Write;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(&bytes).ok()?;
    let gz = gz.finish().ok()?;
    (gz.len() as u64 <= MAX_SENT_DUMP_BYTES).then_some(DumpToSend {
        raw_bytes: bytes.len(),
        gzip: gz,
    })
}

/// A dump ready to send: gzip of the minidump file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DumpToSend {
    pub raw_bytes: usize,
    pub gzip: Vec<u8>,
}

/// Standard base64 (RFC 4648, with padding).
pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The last `max` lines of `text`.
fn tail_lines(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(max)..].join("\n")
}

/// Works out how the session in `start` ended from the files the client left.
pub fn evaluate(start: &SessionStart) -> SessionResult {
    evaluate_with_baseline(start, 0, "", "").0
}

fn evaluate_with_baseline(
    start: &SessionStart,
    crash_offset: u64,
    pending_boot_stamp: &str,
    last_abnormal_boot_stamp: &str,
) -> (SessionResult, Option<String>, Option<String>) {
    let since = start.started_unix.saturating_sub(CLOCK_SLACK_SECS);
    let fresh = |p: &Path| mtime_unix(p).is_some_and(|t| t >= since);
    let dir = &start.data_mp_dir;

    let boot = dir.join(crate::launch_watch::BOOT_STATE_FILENAME);
    let current_boot_stamp = file_stamp(&boot);
    let stale_boot = !pending_boot_stamp.is_empty()
        && !last_abnormal_boot_stamp.is_empty()
        && current_boot_stamp
            .as_deref()
            .is_some_and(|s| s == pending_boot_stamp && s == last_abnormal_boot_stamp);
    let stage = if !stale_boot && fresh(&boot) {
        read_small(&boot)
            .and_then(|t| kv_get(&t, "stage").map(str::to_owned))
            .unwrap_or_else(|| "not_started".to_owned())
    } else {
        "not_started".to_owned()
    };

    let crash_path = dir.join(crate::ASI_CRASH_LOG_FILENAME);
    let crash_slice = if fresh(&crash_path) {
        read_crash_since(&crash_path, crash_offset)
    } else {
        None
    };
    let crash = crash_slice
        .as_deref()
        .and_then(|t| crash_id::parse_crash_log(t, &start.client_version));

    let err_path = dir.join(LAST_ERROR_FILENAME);
    let error = if fresh(&err_path) {
        read_small(&err_path).and_then(|t| parse_last_error(&t))
    } else {
        None
    };
    let _ = fs::remove_file(&err_path);

    let title_build = crash
        .as_ref()
        .map(|c| c.title_build.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| {
            read_small(&dir.join(TITLE_BUILD_FILENAME)).map(|t| {
                t.trim()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .take(40)
                    .collect()
            })
        })
        .unwrap_or_default();

    // The client saw the process end normally (close button) with no crash before it.
    let exit_mark = dir.join(EXIT_MARK_FILENAME);
    let exited_clean = fresh(&exit_mark);
    let _ = fs::remove_file(&exit_mark);

    // A first-chance exception the game survived is not a crash on its own.
    let crashed = crash.as_ref().is_some_and(|c| c.fatal);
    let outcome = if (stage == "clean_exit" || exited_clean) && !crashed {
        Outcome::Clean
    } else if stage != "not_started" || crashed {
        Outcome::Abnormal
    } else {
        Outcome::Unknown
    };
    (
        SessionResult {
            start: start.clone(),
            outcome,
            stage,
            title_build,
            crash,
            error,
        },
        crash_slice,
        current_boot_stamp,
    )
}

fn parse_stats(text: &str) -> Vec<StatRow> {
    text.lines()
        .filter_map(|l| {
            let mut p = l.split('|');
            if p.next()? != "v1" {
                return None;
            }
            Some(StatRow {
                client_version: p.next()?.to_owned(),
                host: p.next()?.to_owned(),
                title_build: p.next()?.to_owned(),
                clean: p.next()?.parse().ok()?,
                abnormal: p.next()?.parse().ok()?,
            })
        })
        .collect()
}

fn stats_text(rows: &[StatRow]) -> String {
    rows.iter()
        .map(|r| {
            format!(
                "v1|{}|{}|{}|{}|{}\n",
                r.client_version, r.host, r.title_build, r.clean, r.abnormal
            )
        })
        .collect()
}

fn stat_field(s: &str) -> String {
    let v: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ' '))
        .take(40)
        .collect();
    if v.is_empty() {
        "unknown".to_owned()
    } else {
        v
    }
}

/// Counts a settled session (unknown outcomes are not counted).
pub fn record_stats(app_dir: &Path, r: &SessionResult) {
    if r.outcome == Outcome::Unknown {
        return;
    }
    let path = app_dir.join(STATS_FILENAME);
    let mut rows = read_small(&path)
        .map(|t| parse_stats(&t))
        .unwrap_or_default();
    let key = (
        stat_field(&r.start.client_version),
        stat_field(&r.start.host),
        stat_field(&r.title_build),
    );
    let row = match rows.iter_mut().position(|x| {
        (
            x.client_version.clone(),
            x.host.clone(),
            x.title_build.clone(),
        ) == key
    }) {
        Some(i) => &mut rows[i],
        None => {
            if rows.len() >= MAX_STATS_ROWS {
                rows.remove(0);
            }
            rows.push(StatRow {
                client_version: key.0,
                host: key.1,
                title_build: key.2,
                clean: 0,
                abnormal: 0,
            });
            rows.last_mut().expect("just pushed")
        }
    };
    if r.outcome == Outcome::Clean {
        row.clean = row.clean.saturating_add(1);
    } else {
        row.abnormal = row.abnormal.saturating_add(1);
    }
    let _ = write_atomic(&path, &stats_text(&rows));
}

/// Session counts not yet reported.
pub fn pending_stats(app_dir: &Path) -> Vec<StatRow> {
    read_small(&app_dir.join(STATS_FILENAME))
        .map(|t| parse_stats(&t))
        .unwrap_or_default()
}

/// Forgets the counts once they are queued for sending.
pub fn clear_stats(app_dir: &Path) {
    let _ = fs::remove_file(app_dir.join(STATS_FILENAME));
}

/// The `americasm.sessions/1` report for `rows` (no player, PC or server details).
pub fn stats_report(
    rows: &[StatRow],
    report_id: &str,
    launcher_version: &str,
    now: &str,
) -> String {
    use crate::bug_report::json_str;
    let mut j = format!(
        "{{\"schema\":{},\"report_id\":{},\"created_utc\":{},\"launcher_version\":{},\"os\":{},\"sessions\":[",
        json_str(STATS_SCHEMA),
        json_str(report_id),
        json_str(now),
        json_str(launcher_version),
        json_str(std::env::consts::OS)
    );
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        j.push_str(&format!(
            "{{\"client_version\":{},\"host\":{},\"title_build\":{},\"clean\":{},\"abnormal\":{}}}",
            json_str(&r.client_version),
            json_str(&r.host),
            json_str(&r.title_build),
            r.clean,
            r.abnormal
        ));
    }
    j.push_str("]}");
    j
}

/// The notice about the last session, if one is waiting.
pub fn load_notice(app_dir: &Path) -> Option<CrashNotice> {
    read_small(&app_dir.join(NOTICE_FILENAME)).and_then(|t| CrashNotice::parse(&t))
}

/// The player closed the notice.
pub fn dismiss_notice(app_dir: &Path) {
    let _ = fs::remove_file(app_dir.join(NOTICE_FILENAME));
}

/// Marks the notice's crash as sent (the "Send" button turns into "Sent").
pub fn mark_notice_sent(app_dir: &Path) {
    if let Some(mut n) = load_notice(app_dir) {
        n.sent = true;
        let _ = write_atomic(&app_dir.join(NOTICE_FILENAME), &n.to_text());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("am-session-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn start(dir: &Path, pid: u32) -> SessionStart {
        SessionStart {
            started_utc: "2026-12-18T10:00:00.000Z".to_owned(),
            started_unix: unix_secs(SystemTime::now()).saturating_sub(5),
            pid,
            client_version: "4.0.0".to_owned(),
            host: "VODKA".to_owned(),
            os: "windows".to_owned(),
            data_mp_dir: dir.join("data-mp"),
        }
    }

    const CRASH: &str = "[americasm-veh] UNHANDLED process terminating exception=0xc0000005 (ACCESS_VIOLATION) sha=abc rip=0x1 (title+0x00613b56) rsp=0x1 fault_addr=n/a title_base=0x0 title_build=675b2000-9a3000\n  context: asi=4.0.0 title_build=675b2000-9a3000 last_resource=qb-core last_native=0x0000000000000001\n";

    #[test]
    fn clean_exit_counts_clean_and_leaves_no_notice() {
        let app = tmp("clean");
        let s = start(&app, 42);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        begin(&app, &s, &|_| false);
        // Still running: nothing is settled.
        assert!(finish_previous(&app, &|pid| pid == 42).is_none());
        fs::write(
            s.data_mp_dir.join(TITLE_BUILD_FILENAME),
            "675b2000-9a3000\n",
        )
        .unwrap();
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=clean_exit\n").unwrap();
        let r = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r.outcome, Outcome::Clean);
        assert_eq!(r.title_build, "675b2000-9a3000");
        assert!(load_notice(&app).is_none());
        assert_eq!(
            pending_stats(&app),
            vec![StatRow {
                client_version: "4.0.0".into(),
                host: "VODKA".into(),
                title_build: "675b2000-9a3000".into(),
                clean: 1,
                abnormal: 0
            }]
        );
        // Settled once only.
        assert!(finish_previous(&app, &|_| false).is_none());
    }

    #[test]
    fn closing_the_window_in_world_is_a_clean_end() {
        let app = tmp("closebtn");
        let s = start(&app, 11);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        begin(&app, &s, &|_| false);
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=in_world\n").unwrap();
        fs::write(s.data_mp_dir.join(EXIT_MARK_FILENAME), "clean\n").unwrap();
        let r = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r.outcome, Outcome::Clean);
        assert!(load_notice(&app).is_none());
        assert!(!s.data_mp_dir.join(EXIT_MARK_FILENAME).exists());
        // Without the mark the same session is abnormal.
        let s2 = start(&app, 12);
        begin(&app, &s2, &|_| false);
        fs::write(s2.data_mp_dir.join("boot-state.txt"), "stage=in_world\n").unwrap();
        let r2 = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r2.outcome, Outcome::Abnormal);
    }

    #[test]
    fn crash_in_world_leaves_a_notice_with_the_crash_id() {
        let app = tmp("crash");
        let s = start(&app, 7);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        begin(&app, &s, &|_| false);
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=in_world\n").unwrap();
        fs::write(s.data_mp_dir.join("asi-crash.log"), CRASH).unwrap();
        let r = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r.outcome, Outcome::Abnormal);
        let c = r.crash.unwrap();
        assert_eq!(c.signature, "title-675b2000-9a3000+0x00613b56");
        let n = load_notice(&app).unwrap();
        assert_eq!(n.crash_id, c.crash_id);
        assert_eq!(n.stage_words(), "while playing");
        assert!(n.crash_log.contains("UNHANDLED"));
        assert!(n.dump_path.is_empty(), "no dump written");
        assert!(!n.sent);
        mark_notice_sent(&app);
        assert!(load_notice(&app).unwrap().sent);
        dismiss_notice(&app);
        assert!(load_notice(&app).is_none());
        let st = pending_stats(&app);
        assert_eq!((st[0].clean, st[0].abnormal), (0, 1));
    }

    #[test]
    fn hang_or_kill_without_crash_log_is_abnormal_and_old_files_dont_count() {
        let app = tmp("hang");
        let s = start(&app, 9);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        // Files from before the session: ignored.
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=connected\n").unwrap();
        fs::write(s.data_mp_dir.join("asi-crash.log"), CRASH).unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        for f in ["boot-state.txt", "asi-crash.log"] {
            let file = fs::File::options()
                .write(true)
                .open(s.data_mp_dir.join(f))
                .unwrap();
            file.set_modified(old).unwrap();
        }
        let r = evaluate(&s);
        assert_eq!(r.outcome, Outcome::Unknown);
        assert!(r.crash.is_none());
        // Written during the session, no clean exit, no crash report: abnormal (a hang or kill).
        fs::write(
            s.data_mp_dir.join("boot-state.txt"),
            "stage=resources_done\n",
        )
        .unwrap();
        let r = evaluate(&s);
        assert_eq!(r.outcome, Outcome::Abnormal);
        assert_eq!(r.stage, "resources_done");
    }

    #[test]
    fn client_error_is_shown_once_even_after_a_clean_exit() {
        let app = tmp("err");
        let s = start(&app, 3);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        begin(&app, &s, &|_| false);
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=clean_exit\n").unwrap();
        fs::write(
            s.data_mp_dir.join(LAST_ERROR_FILENAME),
            "code=signatures_missing\ntext=americasm-signatures.toml is missing. Open Setup and choose Repair.\n",
        )
        .unwrap();
        let r = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r.outcome, Outcome::Clean);
        assert_eq!(r.error.as_ref().unwrap().code, "signatures_missing");
        assert!(load_notice(&app).unwrap().error_text.contains("Repair"));
        assert!(!s.data_mp_dir.join(LAST_ERROR_FILENAME).exists());
    }

    #[test]
    fn crash_dump_is_kept_locally_and_only_small_ones_are_sent() {
        let app = tmp("dump");
        let s = start(&app, 11);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        begin(&app, &s, &|_| false);
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=in_world\n").unwrap();
        fs::write(s.data_mp_dir.join("asi-crash.log"), CRASH).unwrap();
        let mut dmp = b"MDMP".to_vec();
        dmp.extend_from_slice(&[7u8; 100]);
        fs::write(s.data_mp_dir.join(DUMP_FILENAME), &dmp).unwrap();
        finish_previous(&app, &|_| false).unwrap();
        let n = load_notice(&app).unwrap();
        assert!(n.dump_path.contains(DUMPS_DIR), "{}", n.dump_path);
        assert!(!s.data_mp_dir.join(DUMP_FILENAME).exists(), "moved out of data-mp");
        let sent = dump_to_send(&n).unwrap();
        assert_eq!(sent.raw_bytes, dmp.len());
        let mut back = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&sent.gzip[..]), &mut back)
            .unwrap();
        assert_eq!(back, dmp);
        // A big but mostly-zero dump compresses under the limit.
        let mut big = b"MDMP".to_vec();
        big.resize(600 * 1024, 0);
        fs::write(&n.dump_path, &big).unwrap();
        assert!(dump_to_send(&n).unwrap().gzip.len() < 32 * 1024);
        // Too big after compression, or not a minidump: stays on the PC.
        let mut noisy = b"MDMP".to_vec();
        let mut x = 0x1234_5678u32;
        for _ in 0..(400 * 1024) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            noisy.push(x as u8);
        }
        fs::write(&n.dump_path, &noisy).unwrap();
        assert!(dump_to_send(&n).is_none());
        fs::write(&n.dump_path, b"junk").unwrap();
        assert!(dump_to_send(&n).is_none());
    }

    #[test]
    fn dump_without_a_crash_report_is_deleted() {
        let app = tmp("dump2");
        let s = start(&app, 12);
        fs::create_dir_all(&s.data_mp_dir).unwrap();
        begin(&app, &s, &|_| false);
        fs::write(s.data_mp_dir.join("boot-state.txt"), "stage=in_world\n").unwrap();
        fs::write(s.data_mp_dir.join(DUMP_FILENAME), b"MDMPxx").unwrap();
        finish_previous(&app, &|_| false).unwrap();
        assert!(load_notice(&app).unwrap().dump_path.is_empty());
        assert!(!s.data_mp_dir.join(DUMP_FILENAME).exists());
    }

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn stats_report_has_counts_only() {
        let rows = vec![StatRow {
            client_version: "4.0.0".into(),
            host: "VODKA".into(),
            title_build: "unknown".into(),
            clean: 9,
            abnormal: 1,
        }];
        let j = stats_report(&rows, "abc", "4.0.0", "2026-12-18T10:00:00.000Z");
        assert!(j.starts_with("{\"schema\":\"americasm.sessions/1\""));
        assert!(j.contains("\"clean\":9,\"abnormal\":1"));
        assert!(!j.contains("server") && !j.contains("system"));
    }

    #[test]
    fn stale_crash_log_and_boot_state_do_not_duplicate_notices_across_sessions() {
        let app = tmp("stale-dedup");
        let s1 = start(&app, 101);
        fs::create_dir_all(&s1.data_mp_dir).unwrap();
        begin(&app, &s1, &|_| false);
        fs::write(s1.data_mp_dir.join("boot-state.txt"), "stage=in_world\n").unwrap();
        fs::write(s1.data_mp_dir.join("asi-crash.log"), CRASH).unwrap();
        let r1 = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r1.outcome, Outcome::Abnormal);
        assert!(r1.crash.is_some());
        let n1 = load_notice(&app).unwrap();
        assert!(!n1.crash_id.is_empty());

        // Session 2 starts, appends only a non-fatal stall line to asi-crash.log, and dies at
        // resources_done without writing a new crash block. Session 1's crash must NOT leak.
        let s2 = start(&app, 102);
        begin(&app, &s2, &|_| false);
        fs::write(
            s2.data_mp_dir.join("boot-state.txt"),
            "stage=resources_done\n",
        )
        .unwrap();
        let mut crash_bytes = fs::read_to_string(s2.data_mp_dir.join("asi-crash.log")).unwrap();
        crash_bytes.push_str("[americasm-stall] sha=62ff589b threads=9\n");
        fs::write(s2.data_mp_dir.join("asi-crash.log"), crash_bytes).unwrap();
        let r2 = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r2.outcome, Outcome::Abnormal);
        assert!(
            r2.crash.is_none(),
            "session 2 must not inherit session 1's UNHANDLED crash: {:?}",
            r2.crash
        );
        let n2 = load_notice(&app).unwrap();
        assert!(n2.crash_id.is_empty(), "n2 inherited crash_id: {n2:?}");
        assert!(n2.crash_log.is_empty(), "n2 inherited crash_log: {n2:?}");
        assert_eq!(n2.stage, "resources_done");

        // Session 3 dies immediately before touching boot-state.txt or asi-crash.log. Even within
        // CLOCK_SLACK_SECS, the unchanged boot-state.txt must not emit a duplicate notice.
        dismiss_notice(&app);
        let s3 = start(&app, 103);
        begin(&app, &s3, &|_| false);
        let r3 = finish_previous(&app, &|_| false).unwrap();
        assert_eq!(r3.outcome, Outcome::Unknown);
        assert!(load_notice(&app).is_none());
        let _ = fs::remove_dir_all(app);
    }
}

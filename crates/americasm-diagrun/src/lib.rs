//! Opt-in diagnostics run recorder shared by the client (`americasm.asi`) and the server.
//!
//! Off unless the process starts with `AMERICASM_DIAG` set; when off every probe costs one relaxed
//! atomic load and nothing is allocated, opened or spawned. When on, each process writes one
//! participant folder of a run bundle:
//!
//! ```text
//! <AMERICASM_DIAG_DIR>/<run id>/<tag>/
//!     manifest.json     who, build, settings, start time, where crash files go
//!     <stream>.jsonl    one JSON object per line: {"event":"..","mono_us":..,"utc_us":..,"rec":n,
//!                       "frame_id":..,"client_id":"<tag>",..fields} (docs/DIAG_SCHEMA.md)
//!     summary.json      counts per stream/event, errors, drops; rewritten every 10 s and at exit
//!     files/            copies of crash logs, dumps and other attached files
//! ```
//!
//! Every process of one test run (server, client A, client B) uses the same run id
//! (`AMERICASM_DIAG_RUN`), so the folders land side by side and line up by `t` (wall clock, ms).
//! See `docs/DIAG_RUNS.md`.

pub mod detect;
pub mod json;
pub mod sync;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use json::{Rec, debug_to_json, variant_name};

/// Environment switch. `1`/`on`/`basic`: events plus one sample per interval. `2`/`full`/`all`:
/// also every packet, script event, sent pose and frame-level detail.
pub const ENV_DIAG: &str = "AMERICASM_DIAG";
/// Parent folder of run bundles.
pub const ENV_DIR: &str = "AMERICASM_DIAG_DIR";
/// Run id shared by every process of one test run.
pub const ENV_RUN: &str = "AMERICASM_DIAG_RUN";
/// This process's folder name inside the run (`A`, `B`, `server`).
pub const ENV_TAG: &str = "AMERICASM_DIAG_TAG";
/// Sampler interval in milliseconds (default 1000, at least 50).
pub const ENV_SAMPLE_MS: &str = "AMERICASM_DIAG_SAMPLE_MS";
/// Disk cap for this process's folder in MiB (default 1024).
pub const ENV_MAX_MB: &str = "AMERICASM_DIAG_MAX_MB";
/// On-screen debug HUD (`1`: FPS, perf, netgraph and the diag panel; `all`: also the developer
/// overlays). Default off; client only.
pub const ENV_HUD: &str = "AMERICASM_DIAG_HUD";
/// Comma list of streams to leave out (`AMERICASM_DIAG_SKIP=frame,net`).
pub const ENV_SKIP: &str = "AMERICASM_DIAG_SKIP";

/// Recording level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    Off = 0,
    Basic = 1,
    Full = 2,
}

impl Level {
    /// Parses the `AMERICASM_DIAG` value.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" | "basic" => Self::Basic,
            "2" | "full" | "all" | "max" | "verbose" => Self::Full,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Basic => "basic",
            Self::Full => "full",
        }
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(0);
static HUD: AtomicU8 = AtomicU8::new(0);
static SEQ: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static LINES: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static SAMPLE_MS: AtomicU64 = AtomicU64::new(1000);
static FINISHED: AtomicBool = AtomicBool::new(false);
static STATE: OnceLock<RunState> = OnceLock::new();

struct RunState {
    info: RunInfo,
    tx: SyncSender<Msg>,
    epoch: Instant,
    skip: Vec<String>,
    /// Joined by [`finish`] so the last lines and the summary reach the disk.
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Where this process records.
#[derive(Clone, Debug)]
pub struct RunInfo {
    pub run_id: String,
    pub tag: String,
    pub role: String,
    pub dir: PathBuf,
    pub level: Level,
    pub started_unix_ms: u64,
}

enum Msg {
    Line {
        stream: &'static str,
        ev: String,
        line: String,
        err: bool,
    },
    Attach {
        src: PathBuf,
        name: String,
    },
    Checkpoint,
    Finish,
}

/// Lines waiting for the writer; beyond this new lines are dropped (and counted), never blocking.
const QUEUE_LINES: usize = 1 << 16;

/// True when recording at any level. One relaxed load: callers may check it on hot paths.
#[inline(always)]
pub fn enabled() -> bool {
    COMPILED && LEVEL.load(Ordering::Relaxed) != 0
}

/// True in builds made with the `enabled` feature (`--features diag` on the client and server).
pub const COMPILED: bool = cfg!(feature = "enabled");

/// True when recording at [`Level::Full`].
#[inline(always)]
pub fn full() -> bool {
    COMPILED && LEVEL.load(Ordering::Relaxed) >= Level::Full as u8
}

/// Current level.
pub fn level() -> Level {
    match LEVEL.load(Ordering::Relaxed) {
        0 => Level::Off,
        1 => Level::Basic,
        _ => Level::Full,
    }
}

/// `0` off, `1` HUD, `2` HUD with all developer overlays.
#[inline]
pub fn hud_level() -> u8 {
    HUD.load(Ordering::Relaxed)
}

/// Sampler interval.
pub fn sample_interval() -> Duration {
    Duration::from_millis(SAMPLE_MS.load(Ordering::Relaxed))
}

/// The run this process records into, once [`init`] succeeded.
pub fn info() -> Option<&'static RunInfo> {
    STATE.get().map(|s| &s.info)
}

/// Lines written, lines dropped (queue full or disk cap), bytes written.
pub fn counters() -> (u64, u64, u64) {
    (
        LINES.load(Ordering::Relaxed),
        DROPPED.load(Ordering::Relaxed),
        BYTES.load(Ordering::Relaxed),
    )
}

/// Microseconds since the Unix epoch.
pub fn unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// Milliseconds since the Unix epoch.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Settings read from the environment (split out for tests).
#[derive(Clone, Debug)]
pub struct Settings {
    pub level: Level,
    pub dir: Option<PathBuf>,
    pub run_id: Option<String>,
    pub tag: Option<String>,
    pub sample_ms: u64,
    pub max_mb: u64,
    pub hud: u8,
    pub skip: Vec<String>,
}

impl Settings {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        // A diagnostics build records by default (basic); `AMERICASM_DIAG=0` turns it off.
        let level = get(ENV_DIAG).map_or(if COMPILED { Level::Basic } else { Level::Off }, |v| {
            Level::parse(&v)
        });
        let hud = match get(ENV_HUD)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "1" | "on" | "true" | "yes" => 1,
            "2" | "all" | "full" => 2,
            _ => 0,
        };
        Self {
            level,
            dir: get(ENV_DIR)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            run_id: get(ENV_RUN)
                .map(|s| sanitize_name(&s))
                .filter(|s| !s.is_empty()),
            tag: get(ENV_TAG)
                .map(|s| sanitize_name(&s))
                .filter(|s| !s.is_empty()),
            sample_ms: get(ENV_SAMPLE_MS)
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(1000u64)
                .clamp(50, 60_000),
            max_mb: get(ENV_MAX_MB)
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(1024u64)
                .clamp(4, 64 * 1024),
            hud,
            skip: get(ENV_SKIP)
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }
}

/// Keeps `[A-Za-z0-9._-]` (folder-safe), at most 64 characters.
pub fn sanitize_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect::<String>()
        .trim_matches(['-', '.'])
        .to_owned()
}

/// A new run id: `YYYYMMDDTHHMMSSZ-xxxx`.
pub fn new_run_id(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let (y, mo, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    let mix = (unix_ms ^ (u64::from(std::process::id()) << 20)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!(
        "{y:04}{mo:02}{d:02}T{:02}{:02}{:02}Z-{:04x}",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        (mix >> 48) as u16
    )
}

/// ISO-8601 UTC time for a Unix millisecond stamp.
pub fn iso_utc(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let (y, mo, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        unix_ms % 1000
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Starts recording when `AMERICASM_DIAG` asks for it. `role` is `client` or `server`;
/// `default_parent` is used when `AMERICASM_DIAG_DIR` is not set (run bundles go in
/// `<default_parent>/diag-runs`). `manifest` adds role-specific fields to `manifest.json`.
///
/// Returns the participant folder, or `None` when off or when the folder cannot be created.
/// Calling it again after a successful start returns the same folder.
pub fn init(
    role: &str,
    default_parent: Option<&Path>,
    manifest: impl FnOnce(&mut Rec),
) -> Option<PathBuf> {
    init_with(Settings::from_env(), role, default_parent, manifest)
}

/// [`init`] with explicit settings.
pub fn init_with(
    settings: Settings,
    role: &str,
    default_parent: Option<&Path>,
    manifest: impl FnOnce(&mut Rec),
) -> Option<PathBuf> {
    if let Some(s) = STATE.get() {
        return Some(s.info.dir.clone());
    }
    if settings.level == Level::Off || !COMPILED {
        return None;
    }
    let started = unix_ms();
    let parent = settings
        .dir
        .clone()
        .or_else(|| default_parent.map(|p| p.join("diag-runs")))
        .unwrap_or_else(|| PathBuf::from("diag-runs"));
    let run_id = settings
        .run_id
        .clone()
        .unwrap_or_else(|| new_run_id(started));
    let pid = std::process::id();
    let base_tag = settings
        .tag
        .clone()
        .unwrap_or_else(|| format!("{role}-{pid}"));
    // Two processes with the same tag in one run (a restart) each get their own folder.
    let mut tag = base_tag.clone();
    let mut dir = parent.join(&run_id).join(&tag);
    let mut n = 2;
    while dir.join("manifest.json").exists() && n < 100 {
        tag = format!("{base_tag}.{n}");
        dir = parent.join(&run_id).join(&tag);
        n += 1;
    }
    fs::create_dir_all(dir.join("files")).ok()?;

    let info = RunInfo {
        run_id: run_id.clone(),
        tag: tag.clone(),
        role: role.to_owned(),
        dir: dir.clone(),
        level: settings.level,
        started_unix_ms: started,
    };

    // manifest.json
    let mut m = Rec::new(String::new());
    m.str("run_id", &run_id)
        .str("tag", &tag)
        .str("role", role)
        .uint("pid", u64::from(pid))
        .str("level", settings.level.as_str())
        .uint("started_unix_ms", started)
        .str("started_utc", &iso_utc(started))
        .uint("sample_ms", settings.sample_ms)
        .uint("max_mb", settings.max_mb)
        .uint("hud", u64::from(settings.hud))
        .strs("skip_streams", settings.skip.iter().map(String::as_str))
        .str("os", std::env::consts::OS)
        .str("arch", std::env::consts::ARCH)
        .str("diagrun_version", env!("CARGO_PKG_VERSION"));
    // Every AMERICASM_* / LARP_* setting the process started with, minus anything secret-looking.
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            k.starts_with("AMERICASM_")
                || k.starts_with("LARP_")
                || k.starts_with("CTA_")
                || k.starts_with("VICTORY_")
        })
        .map(|(k, v)| {
            let secret = ["TOKEN", "KEY", "SECRET", "PASS", "AUTH", "COOKIE"]
                .iter()
                .any(|s| k.to_ascii_uppercase().contains(s));
            (k, if secret { "<redacted>".to_owned() } else { v })
        })
        .collect();
    env.sort();
    m.obj("env", |o| {
        for (k, v) in &env {
            o.str(k, v);
        }
    });
    manifest(&mut m);
    let manifest_json = format!("{{{}}}\n", m.buf.strip_prefix(',').unwrap_or(&m.buf));
    fs::write(dir.join("manifest.json"), manifest_json).ok()?;

    let (tx, rx) = mpsc::sync_channel::<Msg>(QUEUE_LINES);
    let writer_dir = dir.clone();
    let cap = settings.max_mb * 1024 * 1024;
    let summary_info = info.clone();
    let handle = std::thread::Builder::new()
        .name("americasm-diagrun".into())
        .spawn(move || writer_loop(rx, writer_dir, cap, summary_info))
        .ok()?;

    let state = RunState {
        info,
        tx,
        epoch: Instant::now(),
        skip: settings.skip.clone(),
        writer: Mutex::new(Some(handle)),
    };
    if STATE.set(state).is_err() {
        return STATE.get().map(|s| s.info.dir.clone());
    }
    SAMPLE_MS.store(settings.sample_ms, Ordering::Relaxed);
    HUD.store(settings.hud, Ordering::Relaxed);
    LEVEL.store(settings.level as u8, Ordering::Release);
    emit("run", "start", |r| {
        r.str("role", role)
            .str("run_id", &run_id)
            .str("tag", &tag)
            .str("level", settings.level.as_str());
    });
    Some(dir)
}

/// Event names that count as errors in the summary.
fn is_error_event(stream: &str, ev: &str) -> bool {
    let e = ev.to_ascii_lowercase();
    stream == "crashes"
        || stream == "incidents"
        || e.contains("error")
        || e.contains("panic")
        || e.contains("crash")
        || e.contains("fail")
        || e.contains("quarantin")
        || e.contains("stall")
        || e.contains("kick")
        || e.contains("refused")
        || e == "warn"
}

/// Records one event on `stream` (`net`, `sync`, `script`, ...). `fill` adds the fields; it runs
/// only when recording, so building the line costs nothing when off.
#[inline]
pub fn emit(stream: &'static str, ev: &str, fill: impl FnOnce(&mut Rec)) {
    if !enabled() {
        return;
    }
    emit_slow(stream, ev, false, fill);
}

/// [`emit`] only at [`Level::Full`].
#[inline]
pub fn emit_full(stream: &'static str, ev: &str, fill: impl FnOnce(&mut Rec)) {
    if !full() {
        return;
    }
    emit_slow(stream, ev, false, fill);
}

/// [`emit`] that always counts as an error in the summary.
#[inline]
pub fn emit_error(stream: &'static str, ev: &str, fill: impl FnOnce(&mut Rec)) {
    if !enabled() {
        return;
    }
    emit_slow(stream, ev, true, fill);
}

#[cold]
fn emit_slow(stream: &'static str, ev: &str, force_err: bool, fill: impl FnOnce(&mut Rec)) {
    let Some(state) = STATE.get() else {
        return;
    };
    if FINISHED.load(Ordering::Relaxed) || state.skip.iter().any(|s| s == stream) {
        return;
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut buf = String::with_capacity(200);
    // Envelope (docs/DIAG_SCHEMA.md): event, mono_us, utc_us, rec, frame_id, client_id.
    buf.push_str("{\"event\":");
    json::push_str_lit(&mut buf, ev);
    buf.push_str(",\"mono_us\":");
    buf.push_str(&(state.epoch.elapsed().as_micros() as u64).to_string());
    buf.push_str(",\"utc_us\":");
    buf.push_str(&unix_us().to_string());
    buf.push_str(",\"rec\":");
    buf.push_str(&seq.to_string());
    buf.push_str(",\"frame_id\":");
    buf.push_str(&sync::frame().to_string());
    buf.push_str(",\"client_id\":");
    json::push_str_lit(&mut buf, &state.info.tag);
    let mut rec = Rec::new(buf);
    fill(&mut rec);
    let mut line = rec.buf;
    line.push_str("}\n");
    let err = force_err || is_error_event(stream, ev);
    match state.tx.try_send(Msg::Line {
        stream,
        ev: ev.to_owned(),
        line,
        err,
    }) {
        Ok(()) => {}
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Copies `src` into the participant's `files/` folder (as `name`, or its own file name) on the
/// writer thread. For crash logs, dumps and other evidence.
pub fn attach_file(src: &Path, name: Option<&str>) {
    let Some(state) = STATE.get() else {
        return;
    };
    let name = name
        .map(sanitize_name)
        .or_else(|| src.file_name().map(|n| sanitize_name(&n.to_string_lossy())))
        .unwrap_or_else(|| "file".into());
    let _ = state.tx.try_send(Msg::Attach {
        src: src.to_owned(),
        name,
    });
}

/// Rewrites `summary.json` now (it is also rewritten every 10 s).
pub fn checkpoint() {
    if let Some(state) = STATE.get() {
        let _ = state.tx.try_send(Msg::Checkpoint);
    }
}

/// Writes the last lines and the final summary, waiting up to `timeout`. Call once at process
/// exit; later events are ignored.
pub fn finish(timeout: Duration) {
    let Some(state) = STATE.get() else {
        return;
    };
    if FINISHED.load(Ordering::Relaxed) {
        return;
    }
    detect::flush();
    emit("run", "finish", |r| {
        let (l, d, b) = counters();
        r.uint("lines", l).uint("dropped", d).uint("bytes", b);
    });
    FINISHED.store(true, Ordering::Relaxed);
    // `send` (not `try_send`): finishing must not be lost to a full queue.
    let _ = state.tx.send(Msg::Finish);
    let handle = state.writer.lock().ok().and_then(|mut h| h.take());
    if let Some(h) = handle {
        let deadline = Instant::now() + timeout;
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }
}

/// One line for an on-screen panel: run, tag, level, lines and drops.
pub fn hud_line() -> Option<String> {
    let info = info()?;
    let (l, d, b) = counters();
    Some(format!(
        "DIAG {} {} [{}] {} lines {:.1} MiB | incidents {}{}",
        info.run_id,
        info.tag,
        info.level.as_str(),
        l,
        b as f64 / (1024.0 * 1024.0),
        detect::started(),
        if d > 0 {
            format!(" DROPPED {d}")
        } else {
            String::new()
        }
    ))
}

#[derive(Default)]
struct EvCount {
    n: u64,
    first_t: u64,
    last_t: u64,
}

struct Summary {
    counts: BTreeMap<(&'static str, String), EvCount>,
    stream_bytes: BTreeMap<&'static str, u64>,
    errors: std::collections::VecDeque<String>,
    errors_total: u64,
}

const MAX_SUMMARY_ERRORS: usize = 200;

/// `utc_us` of a recorded line, in ms.
fn line_t(line: &str) -> u64 {
    line.find("\"utc_us\":")
        .and_then(|i| line[i + 9..].split(',').next())
        .and_then(|n| n.parse::<u64>().ok())
        .map_or(0, |us| us / 1000)
}

fn writer_loop(rx: Receiver<Msg>, dir: PathBuf, cap: u64, info: RunInfo) {
    let mut files: BTreeMap<&'static str, BufWriter<File>> = BTreeMap::new();
    let mut summary = Summary {
        counts: BTreeMap::new(),
        stream_bytes: BTreeMap::new(),
        errors: std::collections::VecDeque::new(),
        errors_total: 0,
    };
    let mut last_flush = Instant::now();
    let mut last_summary = Instant::now();
    let mut capped = false;
    loop {
        let msg = rx.recv_timeout(Duration::from_millis(100));
        let mut finish = false;
        match msg {
            Ok(Msg::Line {
                stream,
                ev,
                line,
                err,
            }) => {
                let t = line_t(&line);
                let c = summary.counts.entry((stream, ev)).or_default();
                if c.n == 0 {
                    c.first_t = t;
                }
                c.n += 1;
                c.last_t = t;
                if err {
                    summary.errors_total += 1;
                    if summary.errors.len() >= MAX_SUMMARY_ERRORS {
                        summary.errors.pop_front();
                    }
                    let mut short = line.trim_end().to_owned();
                    if short.len() > 2048 {
                        let mut end = 2048;
                        while !short.is_char_boundary(end) {
                            end -= 1;
                        }
                        short.truncate(end);
                        short.push_str("…\"}");
                    }
                    summary.errors.push_back(short);
                }
                let total = BYTES.load(Ordering::Relaxed);
                if total + line.len() as u64 > cap {
                    if !capped {
                        capped = true;
                        let note = format!(
                            "{{\"event\":\"disk_cap_reached\",\"utc_us\":{},\"cap_bytes\":{cap}}}\n",
                            unix_us()
                        );
                        let _ = fs::write(dir.join("CAPPED.json"), note);
                    }
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                } else {
                    let f = files.entry(stream).or_insert_with(|| {
                        let path = dir.join(format!("{stream}.jsonl"));
                        let file = fs::OpenOptions::new().create(true).append(true).open(&path);
                        BufWriter::with_capacity(
                            64 * 1024,
                            file.unwrap_or_else(|_| {
                                // Fall back to a sink file name that cannot clash.
                                File::create(dir.join(format!("{stream}.unwritable")))
                                    .unwrap_or_else(|_| tempfile_sink())
                            }),
                        )
                    });
                    if f.write_all(line.as_bytes()).is_ok() {
                        LINES.fetch_add(1, Ordering::Relaxed);
                        BYTES.fetch_add(line.len() as u64, Ordering::Relaxed);
                        *summary.stream_bytes.entry(stream).or_default() += line.len() as u64;
                    } else {
                        DROPPED.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Ok(Msg::Attach { src, name }) => {
                let dst = dir.join("files").join(&name);
                let ok = fs::copy(&src, &dst).is_ok();
                let line = format!(
                    "{{\"event\":\"attach\",\"utc_us\":{},\"src\":{},\"name\":{},\"ok\":{ok}}}\n",
                    unix_us(),
                    json_lit(&src.to_string_lossy()),
                    json_lit(&name)
                );
                if let Ok(mut f) = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("files.jsonl"))
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
            Ok(Msg::Checkpoint) => {
                last_summary = Instant::now() - Duration::from_secs(3600);
            }
            Ok(Msg::Finish) | Err(mpsc::RecvTimeoutError::Disconnected) => finish = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Flush often: a crash must not take more than a moment of history with it.
        if finish || last_flush.elapsed() >= Duration::from_millis(200) {
            for f in files.values_mut() {
                let _ = f.flush();
            }
            last_flush = Instant::now();
        }
        if finish || last_summary.elapsed() >= Duration::from_secs(10) {
            write_summary(&dir, &info, &summary, finish);
            last_summary = Instant::now();
        }
        if finish {
            return;
        }
    }
}

fn tempfile_sink() -> File {
    // Only reached when the run folder vanished; write to the null device.
    #[cfg(windows)]
    let null = "NUL";
    #[cfg(not(windows))]
    let null = "/dev/null";
    File::create(null).expect("null device")
}

fn json_lit(s: &str) -> String {
    let mut o = String::new();
    json::push_str_lit(&mut o, s);
    o
}

fn write_summary(dir: &Path, info: &RunInfo, s: &Summary, finished: bool) {
    let now = unix_ms();
    let (lines, dropped, bytes) = counters();
    let mut r = Rec::new(String::new());
    r.str("run_id", &info.run_id)
        .str("tag", &info.tag)
        .str("role", &info.role)
        .str("level", info.level.as_str())
        .uint("started_unix_ms", info.started_unix_ms)
        .uint("updated_unix_ms", now)
        .num(
            "duration_s",
            (now.saturating_sub(info.started_unix_ms)) as f64 / 1000.0,
        )
        .bool("finished", finished)
        .uint("lines", lines)
        .uint("dropped", dropped)
        .uint("bytes", bytes)
        .uint("errors_total", s.errors_total);
    r.obj("stream_bytes", |o| {
        for (k, v) in &s.stream_bytes {
            o.uint(k, *v);
        }
    });
    r.objs("events", s.counts.iter(), |o, ((stream, ev), c)| {
        o.str("stream", stream)
            .str("event", ev)
            .uint("n", c.n)
            .uint("first_t", c.first_t)
            .uint("last_t", c.last_t);
    });
    let errs: Vec<&str> = s.errors.iter().map(String::as_str).collect();
    r.raw("last_errors", &format!("[{}]", errs.join(",")));
    let body = format!("{{{}}}\n", r.buf.strip_prefix(',').unwrap_or(&r.buf));
    let tmp = dir.join("summary.json.tmp");
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::rename(&tmp, dir.join("summary.json"));
    }
}

/// A once-per-interval gate for samplers: `due(now)` is true at most once per
/// [`sample_interval`] (or a fixed period).
#[derive(Debug)]
pub struct Every {
    next: Option<Instant>,
    period: Option<Duration>,
}

impl Every {
    /// Follows [`sample_interval`].
    pub const fn sample() -> Self {
        Self {
            next: None,
            period: None,
        }
    }

    pub const fn period(p: Duration) -> Self {
        Self {
            next: None,
            period: Some(p),
        }
    }

    pub fn due(&mut self, now: Instant) -> bool {
        if !enabled() {
            return false;
        }
        if self.next.is_some_and(|n| now < n) {
            return false;
        }
        self.next = Some(now + self.period.unwrap_or_else(sample_interval));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_parse() {
        let s = Settings::from_lookup(|k| match k {
            ENV_DIAG => Some("full".into()),
            ENV_RUN => Some("run 1/../x".into()),
            ENV_TAG => Some("A".into()),
            ENV_SAMPLE_MS => Some("5".into()),
            ENV_SKIP => Some("frame, NET".into()),
            ENV_HUD => Some("all".into()),
            _ => None,
        });
        assert_eq!(s.level, Level::Full);
        assert_eq!(s.run_id.as_deref(), Some("run-1-..-x"));
        assert_eq!(s.sample_ms, 50);
        assert_eq!(s.skip, vec!["frame", "net"]);
        assert_eq!(s.hud, 2);
        let unset = Settings::from_lookup(|_| None);
        assert_eq!(
            unset.level,
            if COMPILED { Level::Basic } else { Level::Off }
        );
        assert_eq!(Level::parse("0"), Level::Off);
        assert_eq!(Level::parse("yes"), Level::Basic);
    }

    #[test]
    fn run_ids_and_times() {
        // 2026-12-17T13:08:07Z
        let ms = 1_797_512_887_000;
        assert_eq!(iso_utc(ms), "2026-12-17T13:08:07.000Z");
        assert!(new_run_id(ms).starts_with("20261217T130807Z-"));
    }

    #[test]
    #[cfg(feature = "enabled")]
    fn records_a_bundle() {
        // Off: nothing happens.
        emit("test", "ignored", |_| panic!("must not run when off"));
        let tmp = std::env::temp_dir().join(format!("diagrun-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let settings = Settings {
            level: Level::Basic,
            dir: Some(tmp.clone()),
            run_id: Some("r1".into()),
            tag: Some("A".into()),
            sample_ms: 1000,
            max_mb: 4,
            hud: 0,
            skip: vec!["skipme".into()],
        };
        let dir = init_with(settings, "client", None, |m| {
            m.str("version", "9.9.9");
        })
        .expect("started");
        assert_eq!(dir, tmp.join("r1").join("A"));
        assert!(enabled() && !full());
        emit("sync", "tp", |r| {
            r.v3("pos", [1.0, 2.0, 3.0]);
        });
        emit_full("sync", "not_full", |_| panic!("basic level"));
        emit("skipme", "x", |_| {});
        emit("script", "error", |r| {
            r.str("msg", "boom");
        });
        finish(Duration::from_secs(5));
        let sync = fs::read_to_string(dir.join("sync.jsonl")).unwrap();
        assert!(
            sync.contains("\"event\":\"tp\"")
                && sync.contains("\"client_id\":\"A\",\"pos\":[1,2,3]}"),
            "{sync}"
        );
        assert!(!dir.join("skipme.jsonl").exists());
        let summary = fs::read_to_string(dir.join("summary.json")).unwrap();
        assert!(summary.contains("\"finished\":true"), "{summary}");
        // Other tests (detectors) may add errors to the shared recorder in parallel.
        assert!(!summary.contains("\"errors_total\":0"), "{summary}");
        assert!(summary.contains("boom"));
        let manifest = fs::read_to_string(dir.join("manifest.json")).unwrap();
        assert!(manifest.contains("\"version\":\"9.9.9\""));
        let _ = fs::remove_dir_all(&tmp);
    }
}

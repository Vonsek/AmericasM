//! Crash-loop guard: remembers how far the last start got, tells the player when it ended early,
//! and turns the in-game D3D12 drawing layer off after repeated failed starts while auto-joining.
//!
//! State lives in `<data-mp>/boot-state.txt` as plain `key=value` lines, written only through
//! [`crate::sp_isolation::guard_mp_write_path`] and replaced atomically (`.tmp` + rename). MP only:
//! nothing here runs unless the runtime attaches in multiplayer mode.
//!
//! A start counts as failed when it ended before the player was in the world, and it was either
//! auto-joining or had already connected. A player who quits from the server browser is not a
//! failure: without a join we cannot tell that apart from a normal exit. One good start (in the
//! world) resets the streak, and so does a new client build.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

/// Filename inside `<data-mp>` that holds the last start's progress.
pub const BOOT_STATE_FILENAME: &str = "boot-state.txt";

/// Environment override for the in-game drawing layer: `0` forces it off, `1` forces it on.
pub const OVERLAY_ENV: &str = "AMERICASM_OVERLAY";

/// Failed starts in a row (while auto-joining with the overlay active) after which the overlay is
/// left off for one start.
pub const OVERLAY_OFF_AFTER_FAILED_STARTS: u32 = 2;

/// How far a start got, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Attached,
    HooksInstalled,
    OverlayFirstPresent,
    Connected,
    ResourcesDone,
    InWorld,
    CleanExit,
}

impl Stage {
    pub const ALL: [Stage; 7] = [
        Stage::Attached,
        Stage::HooksInstalled,
        Stage::OverlayFirstPresent,
        Stage::Connected,
        Stage::ResourcesDone,
        Stage::InWorld,
        Stage::CleanExit,
    ];

    /// Key written to the state file.
    pub const fn as_str(self) -> &'static str {
        match self {
            Stage::Attached => "attached",
            Stage::HooksInstalled => "hooks_installed",
            Stage::OverlayFirstPresent => "overlay_first_present",
            Stage::Connected => "connected",
            Stage::ResourcesDone => "resources_done",
            Stage::InWorld => "in_world",
            Stage::CleanExit => "clean_exit",
        }
    }

    pub fn parse(raw: &str) -> Option<Stage> {
        let raw = raw.trim();
        Stage::ALL.into_iter().find(|s| s.as_str() == raw)
    }

    /// `true` once the player reached the world (or the client shut down on purpose).
    pub const fn reached_world(self) -> bool {
        matches!(self, Stage::InWorld | Stage::CleanExit)
    }

    /// What the client was doing after reaching this stage, for the player-facing notice.
    pub const fn phase_after(self) -> &'static str {
        match self {
            Stage::Attached | Stage::HooksInstalled => "starting up",
            Stage::OverlayFirstPresent => "connecting to the server",
            Stage::Connected => "downloading server resources",
            Stage::ResourcesDone => "loading the world",
            Stage::InWorld | Stage::CleanExit => "playing",
        }
    }
}

/// Contents of `boot-state.txt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub stage: Stage,
    /// The in-game drawing layer was installed or drew a frame during this start.
    pub overlay_active: bool,
    /// This start was set to join a server on its own (`multiplayer.ini` or `AMERICASM_SERVER`).
    pub auto_join: bool,
    /// Failed starts in a row before this one.
    pub fail_streak: u32,
    /// Client build that wrote the file.
    pub sha: String,
    /// Unique monotonic session ID stamped into both `boot-state.txt` and `americasm.log`.
    pub session_id: String,
    /// Final or latest non-empty disconnect/failure/exit reason for this session.
    pub exit_reason: Option<String>,
}

const MAX_EXIT_REASON_CHARS: usize = 160;

/// Sanitizes and bounds an exit reason for single-line `boot-state.txt` persistence.
pub fn sanitize_exit_reason(raw: &str) -> Option<String> {
    let cleaned = crate::diag_log::redact_diagnostics_text(&crate::diag_log::sanitize_log_text(raw));
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded: String = trimmed.chars().take(MAX_EXIT_REASON_CHARS).collect();
    Some(bounded)
}

impl State {
    /// Resets `exit_reason` and, if a prior connection in this process already reached
    /// `Connected` or further, rewinds `stage` back to `OverlayFirstPresent` / `HooksInstalled`
    /// so a subsequent retry failure accurately reports the retry's stage.
    pub fn reset_for_connect_attempt(&mut self) -> (bool, Option<Stage>) {
        let mut changed = self.exit_reason.take().is_some();
        let mut rewound = None;
        if self.stage >= Stage::Connected && self.stage != Stage::CleanExit {
            let base_stage = if self.overlay_active {
                Stage::OverlayFirstPresent
            } else {
                Stage::HooksInstalled
            };
            if self.stage != base_stage {
                self.stage = base_stage;
                changed = true;
                rewound = Some(base_stage);
            }
        }
        (changed, rewound)
    }

    /// Serialises to the `key=value` file format.
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "stage={}\noverlay_active={}\nauto_join={}\nfail_streak={}\nsha={}\n",
            self.stage.as_str(),
            u8::from(self.overlay_active),
            u8::from(self.auto_join),
            self.fail_streak,
            self.sha
        );
        if !self.session_id.is_empty() {
            out.push_str(&format!("session_id={}\n", self.session_id));
        }
        if let Some(ref reason) = self.exit_reason
            && !reason.is_empty()
        {
            out.push_str(&format!("exit_reason={reason}\n"));
        }
        out
    }
}

/// Parses `boot-state.txt`. Unknown keys are ignored; a file without a valid `stage` gives `None`
/// (treated like a first start).
pub fn parse(text: &str) -> Option<State> {
    let mut stage = None;
    let mut overlay_active = false;
    let mut auto_join = false;
    let mut fail_streak = 0u32;
    let mut sha = String::new();
    let mut session_id = String::new();
    let mut exit_reason = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "stage" => stage = Stage::parse(value),
            "overlay_active" => overlay_active = value == "1",
            "auto_join" => auto_join = value == "1",
            "fail_streak" => fail_streak = value.parse().unwrap_or(0),
            "sha" => {
                sha = value
                    .chars()
                    .filter(char::is_ascii_alphanumeric)
                    .take(40)
                    .collect()
            }
            "session_id" => {
                session_id = value
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .take(40)
                    .collect()
            }
            "exit_reason" => exit_reason = sanitize_exit_reason(value),
            _ => {}
        }
    }
    Some(State {
        stage: stage?,
        overlay_active,
        auto_join,
        fail_streak,
        sha,
        session_id,
        exit_reason,
    })
}

/// What the previous start left behind, as seen by this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviousRun {
    /// Last stage the previous start reached; `None` on a first start (or an unreadable file).
    pub stage: Option<Stage>,
    /// The previous start failed (see the module docs).
    pub abnormal: bool,
    /// The previous start had the in-game drawing layer active.
    pub overlay_active: bool,
    /// Failed starts in a row, counting the previous one.
    pub fail_streak: u32,
}

impl PreviousRun {
    /// No previous start on record.
    pub const FIRST_START: PreviousRun = PreviousRun {
        stage: None,
        abnormal: false,
        overlay_active: false,
        fail_streak: 0,
    };
}

/// `true` when `prev` counts as a failed start.
pub fn is_failed_start(prev: &State) -> bool {
    !prev.stage.reached_world() && (prev.auto_join || prev.stage >= Stage::Connected)
}

/// Computes this start's initial state (`stage=attached`) from the previous file, and what the
/// previous start looked like. A different client build starts a new streak.
pub fn next_state(prev: Option<&State>, sha: &str, auto_join: bool) -> (State, PreviousRun) {
    let previous = match prev {
        None => PreviousRun::FIRST_START,
        Some(p) => {
            let abnormal = is_failed_start(p);
            let same_build = p.sha == sha;
            let fail_streak = match (abnormal, same_build) {
                (false, _) => 0,
                (true, true) => p.fail_streak.saturating_add(1),
                (true, false) => 1,
            };
            PreviousRun {
                stage: Some(p.stage),
                abnormal,
                overlay_active: p.overlay_active,
                fail_streak,
            }
        }
    };
    let state = State {
        stage: Stage::Attached,
        overlay_active: false,
        auto_join,
        fail_streak: previous.fail_streak,
        sha: sha.to_owned(),
        session_id: String::new(),
        exit_reason: None,
    };
    (state, previous)
}

/// Whether this start installs the in-game drawing layer, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayPolicy {
    /// Normal start.
    Enabled,
    /// `AMERICASM_OVERLAY=1`.
    ForcedOn,
    /// `AMERICASM_OVERLAY=0`.
    ForcedOff,
    /// Off for this start after repeated failed starts with the overlay active.
    DisabledAfterFailedStarts,
}

impl OverlayPolicy {
    pub const fn overlay_enabled(self) -> bool {
        matches!(self, OverlayPolicy::Enabled | OverlayPolicy::ForcedOn)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            OverlayPolicy::Enabled => "enabled",
            OverlayPolicy::ForcedOn => "forced_on",
            OverlayPolicy::ForcedOff => "forced_off",
            OverlayPolicy::DisabledAfterFailedStarts => "disabled_after_failed_starts",
        }
    }
}

/// Decides the overlay for this start. `env` is the raw `AMERICASM_OVERLAY` value. Without an
/// auto-join target the overlay stays on, because it is the only way to pick a server.
pub fn overlay_policy(
    prev: &PreviousRun,
    env: Option<&str>,
    has_auto_connect: bool,
) -> OverlayPolicy {
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false") => return OverlayPolicy::ForcedOff,
        Some("1" | "on" | "true") => return OverlayPolicy::ForcedOn,
        _ => {}
    }
    let crashed_with_overlay =
        prev.abnormal && prev.overlay_active && prev.stage.is_some_and(|s| !s.reached_world());
    if has_auto_connect
        && crashed_with_overlay
        && prev.fail_streak >= OVERLAY_OFF_AFTER_FAILED_STARTS
    {
        OverlayPolicy::DisabledAfterFailedStarts
    } else {
        OverlayPolicy::Enabled
    }
}

/// One line for the console and a toast when the previous start failed.
pub fn previous_run_notice(prev: &PreviousRun) -> Option<String> {
    let stage = prev.stage?;
    if !prev.abnormal {
        return None;
    }
    Some(format!(
        "Last session ended unexpectedly while {}. Report: asi-crash.log",
        stage.phase_after()
    ))
}

/// One line explaining why the overlay is off for this start, if the guard turned it off.
pub fn overlay_policy_notice(policy: OverlayPolicy, prev: &PreviousRun) -> Option<String> {
    (policy == OverlayPolicy::DisabledAfterFailedStarts).then(|| {
        format!(
            "In-game overlay is off for this start after {} failed starts in a row. Set {OVERLAY_ENV}=1 to force it on.",
            prev.fail_streak
        )
    })
}

/// Writes `state` to `path` through the MP write guard, atomically (`.tmp` + rename).
pub fn write_state(path: &Path, state: &State) -> std::io::Result<()> {
    let safe = crate::sp_isolation::guard_mp_write_path_io(path)?;
    let mut tmp_name = safe.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = crate::sp_isolation::guard_mp_write_path_io(Path::new(&tmp_name))?;
    if let Some(parent) = safe.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&tmp, state.to_text())?;
    std::fs::rename(&tmp, &safe)
}

/// Reads and parses `path`; `None` when missing or unreadable.
pub fn read_state(path: &Path) -> Option<State> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse(&text))
}

struct Tracker {
    path: PathBuf,
    state: State,
    previous: PreviousRun,
}

static TRACKER: Mutex<Option<Tracker>> = Mutex::new(None);

static MIRROR_STAGE: AtomicU8 = AtomicU8::new(0);
static MIRROR_OVERLAY: AtomicBool = AtomicBool::new(false);
static MIRROR_AUTO_JOIN: AtomicBool = AtomicBool::new(false);
static MIRROR_FAIL_STREAK: AtomicU32 = AtomicU32::new(0);

#[cfg(windows)]
const MAX_BOOT_PATH_U16: usize = 520;
#[cfg(windows)]
static BOOT_STATE_UTF16: [std::sync::atomic::AtomicU16; MAX_BOOT_PATH_U16] =
    [const { std::sync::atomic::AtomicU16::new(0) }; MAX_BOOT_PATH_U16];
#[cfg(windows)]
static BOOT_STATE_UTF16_READY: AtomicBool = AtomicBool::new(false);

fn sync_mirror(state: &State) {
    let idx = Stage::ALL
        .iter()
        .position(|s| *s == state.stage)
        .unwrap_or(0) as u8;
    MIRROR_STAGE.store(idx, Ordering::Release);
    MIRROR_OVERLAY.store(state.overlay_active, Ordering::Release);
    MIRROR_AUTO_JOIN.store(state.auto_join, Ordering::Release);
    MIRROR_FAIL_STREAK.store(state.fail_streak, Ordering::Release);
}

#[cfg(windows)]
fn store_boot_path_utf16(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    let Ok(safe) = crate::sp_isolation::guard_mp_write_path(path) else {
        return;
    };
    BOOT_STATE_UTF16_READY.store(false, Ordering::Release);
    let mut i = 0usize;
    for unit in safe.as_os_str().encode_wide() {
        if i + 1 >= MAX_BOOT_PATH_U16 {
            return;
        }
        BOOT_STATE_UTF16[i].store(unit, Ordering::Relaxed);
        i += 1;
    }
    BOOT_STATE_UTF16[i].store(0, Ordering::Relaxed);
    BOOT_STATE_UTF16_READY.store(i > 0, Ordering::Release);
}

/// Formats `boot-state.txt` for an unhandled fatal exception into `dst` with zero heap
/// allocations and zero locks.
pub fn format_crash_boot_state_buf(
    dst: &mut [u8],
    stage: Stage,
    overlay_active: bool,
    auto_join: bool,
    fail_streak: u32,
    exception_code: u32,
    title_rva: Option<usize>,
) -> usize {
    let mut pos = 0usize;
    let push = |dst: &mut [u8], pos: &mut usize, src: &[u8]| {
        let avail = dst.len().saturating_sub(*pos);
        let n = src.len().min(avail);
        if n > 0 {
            dst[*pos..*pos + n].copy_from_slice(&src[..n]);
            *pos += n;
        }
    };
    let push_dec = |dst: &mut [u8], pos: &mut usize, mut v: u64| {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        loop {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        push(dst, pos, &tmp[i..]);
    };
    let push_hex = |dst: &mut [u8], pos: &mut usize, v: u64, digits: usize| {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut tmp = [b'0'; 16];
        let d = digits.min(16);
        for i in 0..d {
            let shift = (d - 1 - i) * 4;
            tmp[i] = HEX[((v >> shift) & 0x0f) as usize];
        }
        push(dst, pos, &tmp[..d]);
    };

    push(dst, &mut pos, b"stage=");
    push(dst, &mut pos, stage.as_str().as_bytes());
    push(dst, &mut pos, b"\noverlay_active=");
    push(dst, &mut pos, if overlay_active { b"1" } else { b"0" });
    push(dst, &mut pos, b"\nauto_join=");
    push(dst, &mut pos, if auto_join { b"1" } else { b"0" });
    push(dst, &mut pos, b"\nfail_streak=");
    push_dec(dst, &mut pos, u64::from(fail_streak));
    push(dst, &mut pos, b"\nsha=");
    push(dst, &mut pos, crate::diag_log::BUILD_GIT_SHA.as_bytes());
    let mut sid = [0u8; 32];
    let sid_n = crate::diag_log::copy_session_id_lockfree(&mut sid);
    if sid_n > 0 {
        push(dst, &mut pos, b"\nsession_id=");
        push(dst, &mut pos, &sid[..sid_n]);
    }
    push(dst, &mut pos, b"\nexit_reason=crash:0x");
    push_hex(dst, &mut pos, u64::from(exception_code), 8);
    if let Some(rva) = title_rva {
        push(dst, &mut pos, b":title+0x");
        push_hex(dst, &mut pos, rva as u64, 8);
    }
    push(dst, &mut pos, b"\n");
    pos
}

/// Flushes the final crash exit reason into `boot-state.txt` using zero heap allocations and zero
/// Rust locks, safe for calling inside the Windows unhandled-exception filter before termination.
pub fn record_crash_exit_lockfree(exception_code: u32, title_rva: Option<usize>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const CREATE_ALWAYS: u32 = 2;
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x0080;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileW(
                lp_file_name: *const u16,
                dw_desired_access: u32,
                dw_share_mode: u32,
                lp_security_attributes: *const core::ffi::c_void,
                dw_creation_disposition: u32,
                dw_flags_and_attributes: u32,
                h_template_file: *mut core::ffi::c_void,
            ) -> *mut core::ffi::c_void;
            fn WriteFile(
                h_file: *mut core::ffi::c_void,
                lp_buffer: *const u8,
                n_number_of_bytes_to_write: u32,
                lp_number_of_bytes_written: *mut u32,
                lp_overlapped: *mut core::ffi::c_void,
            ) -> i32;
        }

        if !BOOT_STATE_UTF16_READY.load(Ordering::Acquire) {
            return;
        }
        let stage_idx = usize::from(MIRROR_STAGE.load(Ordering::Acquire));
        let stage = Stage::ALL.get(stage_idx).copied().unwrap_or(Stage::Attached);
        let mut buf = [0u8; 512];
        let n = format_crash_boot_state_buf(
            &mut buf,
            stage,
            MIRROR_OVERLAY.load(Ordering::Acquire),
            MIRROR_AUTO_JOIN.load(Ordering::Acquire),
            MIRROR_FAIL_STREAK.load(Ordering::Acquire),
            exception_code,
            title_rva,
        );
        if n == 0 {
            return;
        }
        let mut path = [0u16; MAX_BOOT_PATH_U16];
        for (dst, src) in path.iter_mut().zip(BOOT_STATE_UTF16.iter()) {
            let v = src.load(Ordering::Relaxed);
            *dst = v;
            if v == 0 {
                break;
            }
        }
        path[MAX_BOOT_PATH_U16 - 1] = 0;
        // SAFETY: `BOOT_STATE_UTF16_READY` was set only after `guard_mp_write_path`.
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                0,
                core::ptr::null(),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                core::ptr::null_mut(),
            )
        };
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            let mut written = 0u32;
            unsafe {
                let _ = WriteFile(
                    h,
                    buf.as_ptr(),
                    n as u32,
                    &mut written,
                    core::ptr::null_mut(),
                );
                let _ = CloseHandle(h);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (exception_code, title_rva);
    }
}

/// Starts tracking this start in `<mp_dir>/boot-state.txt` and returns how the previous start
/// ended. Called once per attach; a second call in the same process returns the first answer
/// (and restarts tracking after a clean in-process detach).
pub fn begin(mp_dir: &Path, auto_join: bool) -> PreviousRun {
    let Ok(mut guard) = TRACKER.lock() else {
        return PreviousRun::FIRST_START;
    };
    if let Some(t) = guard.as_mut() {
        if t.state.stage == Stage::CleanExit {
            t.state.stage = Stage::Attached;
            t.state.overlay_active = false;
            t.state.auto_join = auto_join;
            t.state.session_id = crate::diag_log::rotate_session_id();
            t.state.exit_reason = None;
            sync_mirror(&t.state);
            let _ = write_state(&t.path, &t.state);
        }
        return t.previous.clone();
    }
    let path = mp_dir.join(BOOT_STATE_FILENAME);
    #[cfg(windows)]
    store_boot_path_utf16(&path);
    let prev = read_state(&path);
    let (mut state, previous) =
        next_state(prev.as_ref(), crate::diag_log::BUILD_GIT_SHA, auto_join);
    state.session_id = crate::diag_log::ensure_session_id();
    sync_mirror(&state);
    let _ = write_state(&path, &state);
    *guard = Some(Tracker {
        path,
        state,
        previous: previous.clone(),
    });
    previous
}

/// Records progress. Only moves forward; [`Stage::OverlayFirstPresent`] also marks the overlay
/// active. A no-op before [`begin`] (singleplayer) and when nothing changes.
pub fn mark(stage: Stage) {
    let mut transition_log: Option<(String, &'static str)> = None;
    update(|state| {
        let mut changed = false;
        if stage > state.stage {
            state.stage = stage;
            changed = true;
            transition_log = Some((state.session_id.clone(), stage.as_str()));
        }
        if stage == Stage::OverlayFirstPresent && !state.overlay_active {
            state.overlay_active = true;
            changed = true;
        }
        if stage == Stage::CleanExit && state.exit_reason.is_none() {
            state.exit_reason = Some("clean_exit".to_owned());
            changed = true;
        }
        changed
    });
    if let Some((sid, st)) = transition_log {
        crate::diag_log::log("boot_stage", &format!("session_id={sid} stage={st}"));
    }
}

/// Prepares `boot-state.txt` for a new connection attempt or retry in the same process:
/// clears any prior `exit_reason`, and if a previous connection already reached `Connected` or
/// further (and is not `CleanExit`), resets `stage` back to `OverlayFirstPresent` / `HooksInstalled`
/// so a subsequent retry failure in `LoadingWorld` is not misattributed to an older `InWorld`.
pub fn begin_connect_attempt() {
    let mut reset_log: Option<(String, &'static str)> = None;
    update(|state| {
        let (changed, rewound) = state.reset_for_connect_attempt();
        if let Some(base_stage) = rewound {
            reset_log = Some((state.session_id.clone(), base_stage.as_str()));
        }
        changed
    });
    if let Some((sid, st)) = reset_log {
        crate::diag_log::log("boot_stage_reset", &format!("session_id={sid} stage={st}"));
    }
}

/// Records the latest disconnect/failure/exit reason into `boot-state.txt` and `americasm.log`.
pub fn note_exit_reason(reason: &str) {
    let Some(clean) = sanitize_exit_reason(reason) else {
        return;
    };
    let mut sid_out = String::new();
    update(|state| {
        if state.exit_reason.as_deref() == Some(clean.as_str()) {
            return false;
        }
        state.exit_reason = Some(clean.clone());
        sid_out = state.session_id.clone();
        true
    });
    if !sid_out.is_empty() {
        crate::diag_log::log(
            "boot_exit_reason",
            &format!("session_id={sid_out} reason={clean}"),
        );
    }
}

/// Marks the in-game drawing layer as installed for this start (a hang before its first frame
/// still counts against it).
pub fn note_overlay_active() {
    update(|state| {
        let changed = !state.overlay_active;
        state.overlay_active = true;
        changed
    });
}

/// Set by the render thread on the first composited overlay frame; turned into a file write by
/// [`apply_deferred_marks`] on the runtime thread, so the present path never does file I/O.
static FIRST_OVERLAY_FRAME_PENDING: AtomicBool = AtomicBool::new(false);
static FIRST_OVERLAY_FRAME_SEEN: AtomicBool = AtomicBool::new(false);

/// Lock-free and allocation-free: call from the present path after a frame was composited.
pub fn note_first_overlay_frame() {
    if !FIRST_OVERLAY_FRAME_SEEN.swap(true, Ordering::AcqRel) {
        FIRST_OVERLAY_FRAME_PENDING.store(true, Ordering::Release);
    }
}

/// Applies marks deferred from other threads (see [`note_first_overlay_frame`]).
pub fn apply_deferred_marks() {
    if FIRST_OVERLAY_FRAME_PENDING.swap(false, Ordering::AcqRel) {
        mark(Stage::OverlayFirstPresent);
    }
}

/// How the previous start ended, once [`begin`] ran.
pub fn previous_run() -> Option<PreviousRun> {
    TRACKER
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|t| t.previous.clone()))
}

/// One diagnostic log line describing the previous start.
pub fn describe_previous_run(prev: &PreviousRun) -> String {
    format!(
        "stage={} abnormal={} streak={} overlay={}",
        prev.stage.map_or("none", Stage::as_str),
        prev.abnormal,
        prev.fail_streak,
        prev.overlay_active
    )
}

/// Current tracked stage, if tracking.
pub fn current_stage() -> Option<Stage> {
    TRACKER
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|t| t.state.stage))
}

fn update(apply: impl FnOnce(&mut State) -> bool) {
    // A leaf lock held only for one small file write, and never from the render thread (see
    // `note_first_overlay_frame`), so waiting is safe and no mark is lost to contention.
    let Ok(mut guard) = TRACKER.lock() else {
        return;
    };
    let Some(t) = guard.as_mut() else {
        return;
    };
    if apply(&mut t.state) {
        sync_mirror(&t.state);
        let _ = write_state(&t.path, &t.state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(stage: Stage, overlay: bool, auto_join: bool, streak: u32, sha: &str) -> State {
        State {
            stage,
            overlay_active: overlay,
            auto_join,
            fail_streak: streak,
            sha: sha.to_owned(),
            session_id: String::new(),
            exit_reason: None,
        }
    }

    #[test]
    fn state_round_trips_through_text() {
        for stage in Stage::ALL {
            let s = state(stage, true, false, 3, "abc1234");
            assert_eq!(parse(&s.to_text()), Some(s));
        }
        assert_eq!(parse(""), None);
        assert_eq!(parse("stage=bogus\nfail_streak=9\n"), None);
        let tolerant = parse("junk\r\nstage = connected \r\nfail_streak=x\r\nextra=1\r\n").unwrap();
        assert_eq!(tolerant.stage, Stage::Connected);
        assert_eq!(tolerant.fail_streak, 0);
        assert!(!tolerant.overlay_active);
        assert_eq!(
            parse("stage=attached\nsha=ab cd/..\\\n").unwrap().sha,
            "abcd"
        );
    }

    #[test]
    fn first_start_has_no_previous_run() {
        let (s, prev) = next_state(None, "sha1", true);
        assert_eq!(prev, PreviousRun::FIRST_START);
        assert_eq!(s.stage, Stage::Attached);
        assert_eq!(s.fail_streak, 0);
        assert!(s.auto_join && !s.overlay_active);
        assert_eq!(previous_run_notice(&prev), None);
    }

    #[test]
    fn failed_starts_build_a_streak_and_a_good_start_resets_it() {
        let crashed = state(Stage::Connected, true, true, 0, "sha1");
        let (s1, p1) = next_state(Some(&crashed), "sha1", true);
        assert!(p1.abnormal);
        assert_eq!(p1.fail_streak, 1);
        assert_eq!(s1.fail_streak, 1);

        let crashed_again = State {
            stage: Stage::OverlayFirstPresent,
            overlay_active: true,
            ..s1
        };
        let (s2, p2) = next_state(Some(&crashed_again), "sha1", true);
        assert_eq!(p2.fail_streak, 2);

        let good = State {
            stage: Stage::InWorld,
            ..s2
        };
        let (s3, p3) = next_state(Some(&good), "sha1", true);
        assert!(!p3.abnormal);
        assert_eq!(p3.fail_streak, 0);
        assert_eq!(s3.fail_streak, 0);

        let quit = state(Stage::CleanExit, true, true, 5, "sha1");
        assert!(!next_state(Some(&quit), "sha1", true).1.abnormal);
    }

    #[test]
    fn quitting_from_the_server_browser_is_not_a_failure() {
        let browser = state(Stage::OverlayFirstPresent, true, false, 1, "sha1");
        let (_, prev) = next_state(Some(&browser), "sha1", false);
        assert!(!prev.abnormal);
        assert_eq!(prev.fail_streak, 0);
        // Once connected through the browser, dying before the world counts.
        let joined = state(Stage::Connected, true, false, 0, "sha1");
        assert!(next_state(Some(&joined), "sha1", false).1.abnormal);
    }

    #[test]
    fn a_new_build_starts_a_new_streak() {
        let crashed = state(Stage::Attached, true, true, 4, "old");
        let (_, prev) = next_state(Some(&crashed), "new", true);
        assert!(prev.abnormal);
        assert_eq!(prev.fail_streak, 1);
    }

    #[test]
    fn overlay_turns_off_after_two_failed_auto_join_starts_with_overlay() {
        let two = PreviousRun {
            stage: Some(Stage::Connected),
            abnormal: true,
            overlay_active: true,
            fail_streak: 2,
        };
        assert_eq!(
            overlay_policy(&two, None, true),
            OverlayPolicy::DisabledAfterFailedStarts
        );
        assert!(!overlay_policy(&two, None, true).overlay_enabled());
        // One failure is not enough.
        let one = PreviousRun {
            fail_streak: 1,
            ..two.clone()
        };
        assert_eq!(overlay_policy(&one, None, true), OverlayPolicy::Enabled);
        // No auto-join target: keep the overlay, it is the only way to pick a server.
        assert_eq!(overlay_policy(&two, None, false), OverlayPolicy::Enabled);
        // The overlay was not active in the failed start: not its fault.
        let no_overlay = PreviousRun {
            overlay_active: false,
            ..two.clone()
        };
        assert_eq!(
            overlay_policy(&no_overlay, None, true),
            OverlayPolicy::Enabled
        );
        // A good previous start never disables it.
        assert_eq!(
            overlay_policy(&PreviousRun::FIRST_START, None, true),
            OverlayPolicy::Enabled
        );
    }

    #[test]
    fn overlay_env_override_wins() {
        let two = PreviousRun {
            stage: Some(Stage::Connected),
            abnormal: true,
            overlay_active: true,
            fail_streak: 2,
        };
        assert_eq!(
            overlay_policy(&two, Some("1"), true),
            OverlayPolicy::ForcedOn
        );
        assert_eq!(
            overlay_policy(&two, Some(" on "), true),
            OverlayPolicy::ForcedOn
        );
        assert_eq!(
            overlay_policy(&PreviousRun::FIRST_START, Some("0"), false),
            OverlayPolicy::ForcedOff
        );
        assert_eq!(
            overlay_policy(&PreviousRun::FIRST_START, Some("OFF"), false),
            OverlayPolicy::ForcedOff
        );
        assert_eq!(
            overlay_policy(&two, Some("maybe"), true),
            OverlayPolicy::DisabledAfterFailedStarts
        );
    }

    #[test]
    fn notices_name_the_phase_and_the_report() {
        let prev = PreviousRun {
            stage: Some(Stage::Connected),
            abnormal: true,
            overlay_active: true,
            fail_streak: 2,
        };
        assert_eq!(
            previous_run_notice(&prev).as_deref(),
            Some(
                "Last session ended unexpectedly while downloading server resources. Report: asi-crash.log"
            )
        );
        let notice =
            overlay_policy_notice(OverlayPolicy::DisabledAfterFailedStarts, &prev).unwrap();
        assert!(notice.contains("2 failed starts") && notice.contains("AMERICASM_OVERLAY=1"));
        assert_eq!(overlay_policy_notice(OverlayPolicy::Enabled, &prev), None);
    }

    #[test]
    fn state_file_is_written_atomically_under_data_mp() {
        let dir = std::env::temp_dir()
            .join(format!("americasm_boot_guard_{}", std::process::id()))
            .join("data-mp");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(BOOT_STATE_FILENAME);
        let s = state(Stage::ResourcesDone, true, true, 1, "abc");
        write_state(&path, &s).expect("write boot state");
        assert_eq!(read_state(&path), Some(s));
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        assert!(!Path::new(&tmp).exists());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn session_id_and_exit_reason_round_trip_and_sanitize() {
        let s = State {
            stage: Stage::ResourcesDone,
            overlay_active: true,
            auto_join: false,
            fail_streak: 0,
            sha: "abc1234".to_owned(),
            session_id: "s123-abc-1".to_owned(),
            exit_reason: sanitize_exit_reason(
                "disconnected: Server key changed\ntoken=secret123 203.0.113.42:30120",
            ),
        };
        let text = s.to_text();
        assert!(text.contains("session_id=s123-abc-1\n"));
        assert!(text.contains("exit_reason=disconnected: Server key changed"));
        assert!(!text.contains("secret123"));
        assert!(!text.contains("203.0.113.42"));
        assert_eq!(parse(&text), Some(s));

        // Backward-compatible with legacy files lacking session_id and exit_reason.
        let legacy = "stage=connected\noverlay_active=1\nauto_join=0\nfail_streak=1\nsha=abc\n";
        let parsed = parse(legacy).unwrap();
        assert_eq!(parsed.stage, Stage::Connected);
        assert_eq!(parsed.session_id, "");
        assert_eq!(parsed.exit_reason, None);
    }

    #[test]
    fn crash_boot_state_formatter_stamps_session_id_and_crash_rva() {
        let sid = crate::diag_log::ensure_session_id();
        let mut buf = [0u8; 512];
        let n = format_crash_boot_state_buf(
            &mut buf,
            Stage::ResourcesDone,
            true,
            false,
            2,
            0xC000_0005,
            Some(0x03DE_5770),
        );
        let text = std::str::from_utf8(&buf[..n]).unwrap();
        let parsed = parse(text).expect("crash boot-state must parse cleanly");
        assert_eq!(parsed.stage, Stage::ResourcesDone);
        assert!(parsed.overlay_active);
        assert_eq!(parsed.fail_streak, 2);
        assert_eq!(parsed.session_id, sid);
        assert_eq!(
            parsed.exit_reason.as_deref(),
            Some("crash:0xc0000005:title+0x03de5770")
        );
    }

    #[test]
    fn retry_resets_prior_in_world_stage_and_clears_exit_reason() {
        let mut s = state(Stage::InWorld, true, false, 0, "abc");
        s.session_id = "s1-1-1".to_owned();
        s.exit_reason = Some("disconnected: kicked".to_owned());
        let (changed, rewound) = s.reset_for_connect_attempt();
        assert!(changed);
        assert_eq!(rewound, Some(Stage::OverlayFirstPresent));
        assert_eq!(s.stage, Stage::OverlayFirstPresent);
        assert_eq!(s.exit_reason, None);

        // Without overlay active, rewinds to HooksInstalled.
        let mut headless = state(Stage::ResourcesDone, false, true, 1, "abc");
        headless.exit_reason = Some("disconnected: timeout".to_owned());
        let (changed2, rewound2) = headless.reset_for_connect_attempt();
        assert!(changed2);
        assert_eq!(rewound2, Some(Stage::HooksInstalled));
        assert_eq!(headless.stage, Stage::HooksInstalled);
        assert_eq!(headless.exit_reason, None);
    }
}

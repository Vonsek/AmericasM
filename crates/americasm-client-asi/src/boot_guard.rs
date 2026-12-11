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
use std::sync::atomic::{AtomicBool, Ordering};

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
}

impl State {
    /// Serialises to the `key=value` file format.
    pub fn to_text(&self) -> String {
        format!(
            "stage={}\noverlay_active={}\nauto_join={}\nfail_streak={}\nsha={}\n",
            self.stage.as_str(),
            u8::from(self.overlay_active),
            u8::from(self.auto_join),
            self.fail_streak,
            self.sha
        )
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
            _ => {}
        }
    }
    Some(State {
        stage: stage?,
        overlay_active,
        auto_join,
        fail_streak,
        sha,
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
            let _ = write_state(&t.path, &t.state);
        }
        return t.previous.clone();
    }
    let path = mp_dir.join(BOOT_STATE_FILENAME);
    let prev = read_state(&path);
    let (state, previous) = next_state(prev.as_ref(), crate::diag_log::BUILD_GIT_SHA, auto_join);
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
    update(|state| {
        let mut changed = false;
        if stage > state.stage {
            state.stage = stage;
            changed = true;
        }
        if stage == Stage::OverlayFirstPresent && !state.overlay_active {
            state.overlay_active = true;
            changed = true;
        }
        changed
    });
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
}

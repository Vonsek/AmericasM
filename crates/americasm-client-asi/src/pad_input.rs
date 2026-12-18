//! The mouse on the game's pause map and pause menu, through the pad the title reads.
//!
//! The title reads pads only, through GameInput: once a frame its pad update asks each device's
//! latest reading for a 28-byte gamepad state (`mov rax, [r12]; call [rax+0xb0]`, pattern
//! `pad_get_gamepad_state_site`) and merges the devices (buttons OR-ed, each axis the larger
//! magnitude). Those two instructions jump to a small thunk of ours ([`build_thunk`]) that reads
//! the same vtable slot and calls [`pad_get_state`] with it, with the stack exactly as the title
//! left it for its own call; [`pad_get_state`] makes the real call and then adds what the mouse
//! means:
//!
//! - on the pause map ([`crate::map_mouse`]): drag to pan (left stick), wheel to zoom
//!   (triggers), left or right click for a waypoint (the click point goes under the reticle,
//!   then X), middle button to centre on the player (left stick click);
//! - on the pause menu's first screen ([`crate::pause_mouse`]): the pointer over an entry
//!   selects it, a left click picks it, a right click goes back (d-pad, A and B taps).
//!
//! While either is up the Windows cursor is shown. The wheel comes from the overlay's window
//! procedure ([`on_wheel`]); position and buttons are read at each pad reading.
//!
//! `AMERICASM_MAP_MOUSE=0` turns the map part off, `AMERICASM_PAUSE_MOUSE=0` the menu part,
//! `AMERICASM_PAD_HOOK=0` the whole hook. `AMERICASM_PAUSE_MOUSE_ROWS` sets how many entries the
//! pause menu shows (default 2 while [`crate::pause_trim`] trims it, else
//! [`crate::pause_mouse::DEFAULT_ROWS`]). `AMERICASM_MAP_MOUSE_TEST`
//! names a file of scripted mouse steps for the map (see [`crate::map_mouse::Script`]), and
//! `AMERICASM_PAD_TRACE=1` logs the hook's readings every two seconds.
//!
//! The map's "Set Destination" is the pad's A, but larp's mouse-and-keyboard controls ignore an
//! injected A there and take Space instead, and Space right after a working A takes the
//! destination away again. Which one works cannot be told from larp's settings (`auto`), so a map
//! click presses A, watches the blips, and taps Space (tagged `SendInput`, as hold-to-run does)
//! only when no destination came within [`SPACE_AFTER_MS`]. A click with the reticle on the
//! current destination presses nothing. `AMERICASM_MAP_SPACE=1` uses Space only, `=0` A only.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::time::Instant;

use americasm_hook::trampoline::TrampolineMem;

use crate::map_mouse::{Event, MapMouse, Sample, Script};
use crate::pause_mouse::{Act, PauseMouse, Pointer};

/// GameInput's gamepad state.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PadState {
    pub buttons: u32,
    /// LT, RT, LX, LY (up positive), RX, RY.
    pub axes: [f32; 6],
}

pub const BTN_A: u32 = 0x0004;
pub const BTN_LS: u32 = 0x1000;
const AXIS_LT: usize = 0;
const AXIS_RT: usize = 1;
const AXIS_LX: usize = 2;
const AXIS_LY: usize = 3;

/// The hooked instructions: `mov rax, [r12]; call qword ptr [rax+0xb0]` (the reading's
/// `GetGamepadState`, `rcx` the reading, `rdx` the state). Checked before they are patched.
const SITE_BYTES: [u8; 10] = [0x49, 0x8B, 0x04, 0x24, 0xFF, 0x90, 0xB0, 0x00, 0x00, 0x00];

/// The thunk the site jumps to:
///
/// ```text
/// mov rax, [r12]          ; the reading's vtable, as the title loads it
/// mov r8, [rax+0xb0]      ; its GetGamepadState
/// mov rax, imm64          ; pad_get_state(rcx = reading, rdx = state, r8 = real)
/// call rax
/// jmp [rip+0] ; dq back   ; the title's next instruction
/// ```
///
/// It is entered by a jump where the title would make its call, so `rsp` is 16-byte aligned with
/// the title's shadow space above it, exactly as for the call it replaces.
pub fn build_thunk(target: usize, back: usize) -> Vec<u8> {
    let mut c = Vec::with_capacity(40);
    c.extend_from_slice(&SITE_BYTES[..4]);
    c.extend_from_slice(&[0x4C, 0x8B, 0x80, 0xB0, 0x00, 0x00, 0x00]);
    c.extend_from_slice(&[0x48, 0xB8]);
    c.extend_from_slice(&(target as u64).to_le_bytes());
    c.extend_from_slice(&[0xFF, 0xD0]);
    c.extend_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    c.extend_from_slice(&(back as u64).to_le_bytes());
    c
}

/// The patch over [`SITE_BYTES`]: `jmp rel32` to the thunk, then `nop`s.
pub fn build_site_patch(disp: i32) -> [u8; 10] {
    let mut p = [0x90u8; 10];
    p[0] = 0xE9;
    p[1..5].copy_from_slice(&disp.to_le_bytes());
    p
}

/// How long an injected button is held, and the pause after it (ms): long enough for the title
/// to see a press and a release between two taps.
const TAP_HOLD_MS: u64 = 70;
const TAP_GAP_MS: u64 = 90;

/// Buttons tapped for us, one at a time: pressed for [`TAP_HOLD_MS`], then released for
/// [`TAP_GAP_MS`].
#[derive(Debug, Default)]
pub struct TapQueue {
    queue: VecDeque<u32>,
    /// The tap in progress: buttons and when it started.
    current: Option<(u32, u64)>,
}

impl TapQueue {
    pub fn push(&mut self, buttons: u32) {
        if self.queue.len() < 64 {
            self.queue.push_back(buttons);
        }
    }

    pub fn is_idle(&self) -> bool {
        self.queue.is_empty() && self.current.is_none()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.current = None;
    }

    /// The buttons to add to the reading taken at `now_ms`.
    pub fn step(&mut self, now_ms: u64) -> u32 {
        if let Some((b, t)) = self.current {
            let age = now_ms.saturating_sub(t);
            if age < TAP_HOLD_MS {
                return b;
            }
            if age < TAP_HOLD_MS + TAP_GAP_MS {
                return 0;
            }
            self.current = None;
        }
        match self.queue.pop_front() {
            Some(b) => {
                self.current = Some((b, now_ms));
                b
            }
            None => 0,
        }
    }
}

/// Puts the mouse's map output onto a reading: an axis only where it is further out.
pub fn merge_map_out(state: &mut PadState, out: &crate::map_mouse::Out) {
    let further = |s: &mut f32, v: f32| {
        if v.abs() > s.abs() {
            *s = v;
        }
    };
    further(&mut state.axes[AXIS_LX], out.lx);
    further(&mut state.axes[AXIS_LY], out.ly);
    further(&mut state.axes[AXIS_LT], out.lt);
    further(&mut state.axes[AXIS_RT], out.rt);
    if out.accept {
        state.buttons |= BTN_A;
    }
    if out.ls {
        state.buttons |= BTN_LS;
    }
}

// --- Live state ---------------------------------------------------------------------------

static INSTALLED: AtomicBool = AtomicBool::new(false);
/// Cleared on detach: the hook then only makes the real call.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static MAP_ENABLED: AtomicBool = AtomicBool::new(true);
static PAUSE_ENABLED: AtomicBool = AtomicBool::new(true);
static TRACE: AtomicBool = AtomicBool::new(false);
/// The entry count `AMERICASM_PAUSE_MOUSE_ROWS` sets, 0 when unset (see [`rows`]).
static ROWS_SET: AtomicUsize = AtomicUsize::new(0);
/// Set by the runtime tick from the game's UI apps.
static MAP_OPEN: AtomicBool = AtomicBool::new(false);
static PAUSE_UP: AtomicBool = AtomicBool::new(false);
static PAUSE_FIRST: AtomicBool = AtomicBool::new(false);
/// The mouse is ours at the last reading (game window in front, no UI of ours has the input).
static MOUSE_OURS: AtomicBool = AtomicBool::new(false);
/// Wheel movement (`WHEEL_DELTA` units, away from the player positive) not yet read.
static WHEEL: AtomicI32 = AtomicI32::new(0);
/// Pad readings seen, and the buttons of the last one (ours included), for the log.
static READINGS: AtomicU64 = AtomicU64::new(0);
static LAST_BUTTONS: AtomicU32 = AtomicU32::new(0);
static TRACE_AT: AtomicU64 = AtomicU64::new(0);

/// Mouse buttons (left, right, middle) that went down since the last pad reading. The title
/// reads the pad only about every 100 ms, so a short click can begin and end between two
/// readings; the window procedure latches each press here ([`on_button_down`]).
static PRESSED: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
/// A map click was seen (pad thread); the tick then notes the blips as they were.
static CLICKED: AtomicBool = AtomicBool::new(false);
/// Monotonic generation for each map click, pairing `Event::Click` with its `Event::Waypoint`
/// press timestamps even if both happen before `probe_click` runs.
static CLICK_GEN: AtomicU64 = AtomicU64::new(0);
static CLICK_AT: AtomicU64 = AtomicU64::new(0);
/// When A, or Space, was last pressed for a click (ms on [`now_ms`]'s clock) and its generation.
static CLICK_A_GEN: AtomicU64 = AtomicU64::new(0);
static CLICK_A_AT: AtomicU64 = AtomicU64::new(0);
static CLICK_SPACE_GEN: AtomicU64 = AtomicU64::new(0);
static CLICK_SPACE_AT: AtomicU64 = AtomicU64::new(0);
/// The tick's word on the current click: not given yet, press, or skip (the reticle rests on the
/// current destination, and pressing again would take it away).
static CLICK_VERDICT: AtomicU8 = AtomicU8::new(VERDICT_PENDING);
const VERDICT_PENDING: u8 = 0;
const VERDICT_PRESS: u8 = 1;
const VERDICT_SKIP: u8 = 2;
/// Maximum time (ms) the pad thread defers a map click press while waiting for `probe_click` on
/// the script-tick thread to check whether the reticle hovers the current destination (`M3-PR41-02`).
pub const VERDICT_WAIT_CAP_MS: u64 = 150;
/// How long a deferred A press is held (ms) once `CLICK_VERDICT` resolves.
const DEFERRED_A_HOLD_MS: u64 = 80;

/// Decision for a map waypoint press while `CLICK_VERDICT` is resolved on the script-tick thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictDecision {
    Wait,
    Press,
    Skip,
}

/// Decides whether to wait for `probe_click`, press, or skip given `verdict` and `waited_ms`.
pub fn resolve_verdict_wait(verdict: u8, waited_ms: u64) -> VerdictDecision {
    match verdict {
        VERDICT_SKIP => VerdictDecision::Skip,
        VERDICT_PRESS => VerdictDecision::Press,
        _ if waited_ms >= VERDICT_WAIT_CAP_MS => VerdictDecision::Press,
        _ => VerdictDecision::Wait,
    }
}
/// The destination blip a click last set (its handle), 0 when none is known.
static DEST_HANDLE: AtomicU32 = AtomicU32::new(0);
/// [`DestMode`] as set at install.
static DEST_MODE: AtomicU8 = AtomicU8::new(DestMode::Auto as u8);
/// How long the Space fallback is held (ms): over one key read of the title (about 100 ms).
const DEST_SPACE_MS: u64 = 150;
/// After A, how long to wait for the destination blip before tapping Space instead (ms): three
/// or four pad readings (A set it within 90 ms where it works).
pub const SPACE_AFTER_MS: u64 = 350;
/// How long after a click the tick looks for the destination blip (ms).
pub const PROBE_MS: u64 = 3_000;

/// How a map click sets the destination. Which press works depends on larp's controls: with its
/// pad (or `auto`) controls the pad's A does, with its mouse-and-keyboard controls the injected A
/// is ignored and Space does, and Space right after a working A takes the destination away again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DestMode {
    /// A, then Space only when no destination came within [`SPACE_AFTER_MS`].
    Auto = 0,
    /// Space only (`AMERICASM_MAP_SPACE=1`).
    SpaceOnly = 1,
    /// A only (`AMERICASM_MAP_SPACE=0`).
    PadOnly = 2,
}

impl DestMode {
    /// From `AMERICASM_MAP_SPACE`.
    pub fn from_env(over: Option<&str>) -> Self {
        match over.map(str::trim) {
            Some("1") => Self::SpaceOnly,
            Some("0") => Self::PadOnly,
            _ => Self::Auto,
        }
    }
}

fn dest_mode() -> DestMode {
    match DEST_MODE.load(Ordering::Relaxed) {
        1 => DestMode::SpaceOnly,
        2 => DestMode::PadOnly,
        _ => DestMode::Auto,
    }
}

/// Whether larp says it runs its mouse-and-keyboard controls (`LARP_CONTROLS=mnk` or
/// `LARP_MNK=1`). Only logged: with `auto` controls this cannot tell.
pub fn larp_mnk(controls: Option<&str>, mnk: Option<&str>) -> bool {
    controls.is_some_and(|c| c.trim().eq_ignore_ascii_case("mnk"))
        || mnk.is_some_and(|m| m.trim() == "1")
}

/// What a click did to the blips.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DestChange {
    /// A blip came, or moved, to a world position: the destination.
    Set { handle: u32, pos: [f32; 3] },
    /// A blip went away, or to the origin: the destination taken away.
    Cleared { handle: u32 },
}

/// The first destination change between `before` and `now`.
pub fn dest_change(before: &HashMap<u32, [f32; 3]>, now: &[(u32, [f32; 3])]) -> Option<DestChange> {
    let finite = |p: &[f32; 3]| p.iter().all(|v| v.is_finite());
    let at_origin = |p: &[f32; 3]| finite(p) && p.iter().all(|v| v.abs() < 0.01);
    if let Some(&(handle, pos)) = changed_blips(before, now)
        .iter()
        .find(|(_, p)| finite(p) && !at_origin(p))
    {
        return Some(DestChange::Set { handle, pos });
    }
    for (&handle, p) in before {
        if !finite(p) || at_origin(p) {
            continue;
        }
        match now.iter().find(|(h, _)| *h == handle) {
            None => return Some(DestChange::Cleared { handle }),
            Some((_, q)) if at_origin(q) => return Some(DestChange::Cleared { handle }),
            _ => {}
        }
    }
    None
}

/// What the tick does next for a click.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProbeStep {
    Wait,
    /// A brought nothing in time: tap Space.
    TapSpace,
    /// Map closed or game lost focus: stop watching and do not tap Space.
    Cancelled,
    /// Settled: what changed (by Space when it was tapped), or nothing within [`PROBE_MS`].
    Done {
        change: Option<DestChange>,
        by_space: bool,
    },
}

/// After a map click: the blips before it, to find the destination blip it makes.
#[derive(Debug)]
pub struct ClickProbe {
    pub click_gen: u64,
    pub at_ms: u64,
    pub before: HashMap<u32, [f32; 3]>,
    pub mode: DestMode,
    pub space_at: Option<u64>,
}

impl ClickProbe {
    /// One tick at `now`: `a_at` / `space_at` when A / Space was pressed for this click, `blips`
    /// the live blips.
    pub fn step(
        &mut self,
        now: u64,
        a_at: Option<u64>,
        space_at: Option<u64>,
        blips: &[(u32, [f32; 3])],
    ) -> ProbeStep {
        self.step_if_active(true, now, a_at, space_at, blips)
    }

    /// Same as [`Self::step`], cancelling immediately when `active` is `false` (map closed or
    /// focus lost) so the delayed Space fallback never fires outside the pause map.
    pub fn step_if_active(
        &mut self,
        active: bool,
        now: u64,
        a_at: Option<u64>,
        space_at: Option<u64>,
        blips: &[(u32, [f32; 3])],
    ) -> ProbeStep {
        if !active {
            return ProbeStep::Cancelled;
        }
        if space_at.is_some() {
            self.space_at = self.space_at.or(space_at);
        }
        let by_space = self.space_at.is_some();
        if (a_at.is_some() || by_space)
            && let Some(change) = dest_change(&self.before, blips)
        {
            return ProbeStep::Done {
                change: Some(change),
                by_space,
            };
        }
        if self.mode == DestMode::Auto
            && !by_space
            && let Some(a) = a_at
            && now.saturating_sub(a) >= SPACE_AFTER_MS
        {
            self.space_at = Some(now);
            return ProbeStep::TapSpace;
        }
        if now.saturating_sub(self.at_ms) >= PROBE_MS {
            return ProbeStep::Done {
                change: None,
                by_space,
            };
        }
        ProbeStep::Wait
    }
}

static PROBE: Mutex<Option<ClickProbe>> = Mutex::new(None);

/// The thunk's memory, kept for the life of the process.
static THUNK: Mutex<Option<TrampolineMem>> = Mutex::new(None);
static TAPS: Mutex<TapQueue> = Mutex::new(TapQueue {
    queue: VecDeque::new(),
    current: None,
});
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Explicit owner of synthetic pad-input injection on the pause menu vs pause map.
///
/// Any other owner (gameplay, settings sub-screens, Creator, chat/console text entry, focused
/// NUI, keybind capture, or an unfocused window) resolves to [`Self::None`], which immediately
/// clears queued synthetic buttons and latched mouse clicks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PadInputOwner {
    #[default]
    None,
    PauseMenu,
    PauseMap,
}

fn resolve_owner(
    map_open: bool,
    pause_first: bool,
    has_mouse: bool,
    has_map_test: bool,
) -> PadInputOwner {
    if map_open && (has_mouse || has_map_test) {
        PadInputOwner::PauseMap
    } else if pause_first && has_mouse {
        PadInputOwner::PauseMenu
    } else {
        PadInputOwner::None
    }
}

fn clear_latched_mouse_inputs() {
    for p in &PRESSED {
        p.store(false, Ordering::Relaxed);
    }
    WHEEL.store(0, Ordering::Relaxed);
}

struct MouseState {
    map: MapMouse,
    pause: PauseMouse,
    settings: crate::settings_mouse::SettingsMouse,
    last: Option<Instant>,
    /// The scripted mouse (`AMERICASM_MAP_MOUSE_TEST`) and when the map opened.
    test: Option<(Script, Option<Instant>)>,
    events: Vec<Event>,
    map_was_open: bool,
    settings_was_up: bool,
    /// Generation of the most recent `Event::Click` on the pause map.
    click_gen: u64,
    /// Deferred waypoint `(click_gen, ready_at_ms)` waiting for `CLICK_VERDICT` on tick hitches.
    pending_waypoint: Option<(u64, u64)>,
    /// End timestamp (ms) for a deferred A press once `CLICK_VERDICT` resolved to `Press`.
    deferred_a_until: Option<u64>,
    /// The current click's A is not pressed (see [`Event::Waypoint`] handling).
    suppress_a: bool,
    last_owner: PadInputOwner,
    /// Left button at the last pause-menu reading (for clicks on "Report a bug").
    bug_prev_left: bool,
}

static MOUSE: Mutex<Option<MouseState>> = Mutex::new(None);

type GetStateFn = unsafe extern "system" fn(usize, *mut PadState) -> bool;
type PadGetStateFn = unsafe extern "system" fn(usize, *mut PadState, usize) -> bool;

fn now_ms() -> u64 {
    use std::sync::OnceLock;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn note(s: String) {
    if let Ok(mut n) = NOTES.lock()
        && n.len() < 256
    {
        n.push(s);
    }
}

fn env_off(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("0")
}

/// The entries the pause menu shows now (2 while it is trimmed, unless set).
fn rows() -> usize {
    crate::pause_mouse::menu_rows(
        ROWS_SET.load(Ordering::Relaxed),
        crate::pause_trim::active(),
    )
}

/// Whether the pad hook is in.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// Pad readings the hook has seen.
pub fn readings() -> u64 {
    READINGS.load(Ordering::Relaxed)
}

/// Points the pad update's `GetGamepadState` call at `base + site_rva` through the thunk.
pub fn install(base: usize, site_rva: usize) -> Result<(), String> {
    if env_off("AMERICASM_PAD_HOOK") {
        return Err("off (AMERICASM_PAD_HOOK=0)".into());
    }
    if INSTALLED.load(Ordering::Acquire) {
        return Ok(());
    }
    let site = base + site_rva;
    if !crate::discovery::is_readable_range(site, SITE_BYTES.len()) {
        return Err(format!("site {site_rva:#x} not readable"));
    }
    // SAFETY: the range was checked readable.
    let bytes = unsafe { std::slice::from_raw_parts(site as *const u8, SITE_BYTES.len()) };
    if bytes != SITE_BYTES {
        return Err(format!(
            "site {site_rva:#x} holds {bytes:02x?}, not the expected call"
        ));
    }
    MAP_ENABLED.store(!env_off("AMERICASM_MAP_MOUSE"), Ordering::Relaxed);
    PAUSE_ENABLED.store(!env_off("AMERICASM_PAUSE_MOUSE"), Ordering::Relaxed);
    TRACE.store(
        std::env::var("AMERICASM_PAD_TRACE").as_deref() == Ok("1"),
        Ordering::Relaxed,
    );
    if let Some(n) = std::env::var("AMERICASM_PAUSE_MOUSE_ROWS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| (1..=16).contains(n))
    {
        ROWS_SET.store(n, Ordering::Relaxed);
    }
    let controls = std::env::var("LARP_CONTROLS").ok();
    let mnk_env = std::env::var("LARP_MNK").ok();
    let mnk = larp_mnk(controls.as_deref(), mnk_env.as_deref());
    let mode = DestMode::from_env(std::env::var("AMERICASM_MAP_SPACE").ok().as_deref());
    DEST_MODE.store(mode as u8, Ordering::Relaxed);
    note(format!(
        "larp controls: mouse_and_keyboard={mnk} (LARP_CONTROLS={} LARP_MNK={}); map destination \
         by {}",
        controls.as_deref().unwrap_or("unset"),
        mnk_env.as_deref().unwrap_or("unset"),
        match mode {
            DestMode::Auto => "A, then Space if A set nothing within 350 ms",
            DestMode::SpaceOnly => "Space only (AMERICASM_MAP_SPACE=1)",
            DestMode::PadOnly => "A only (AMERICASM_MAP_SPACE=0)",
        }
    ));
    let code = build_thunk(
        pad_get_state as PadGetStateFn as usize,
        site + SITE_BYTES.len(),
    );
    let thunk = TrampolineMem::allocate_and_seal(site, &code).map_err(|e| format!("{e:?}"))?;
    let disp =
        americasm_hook::trampoline::rel32(site + 5, thunk.addr()).map_err(|e| format!("{e:?}"))?;
    // Active before the jump goes in: the thunk may run as soon as it is written.
    ACTIVE.store(true, Ordering::Release);
    // SAFETY: `site` holds the 10 checked bytes (two whole instructions, nothing jumps between
    // them); `patch_code` suspends the other threads and refuses while one is inside them.
    if let Err(e) = unsafe { americasm_hook::trampoline::patch_code(site, &build_site_patch(disp)) }
    {
        ACTIVE.store(false, Ordering::Release);
        return Err(format!("{e:?}"));
    }
    if let Ok(mut t) = THUNK.lock() {
        *t = Some(thunk);
    }
    INSTALLED.store(true, Ordering::Release);
    Ok(())
}

/// Detach: the hook lets every reading through untouched from now on.
pub fn deactivate() {
    ACTIVE.store(false, Ordering::Release);
    MAP_OPEN.store(false, Ordering::Relaxed);
    PAUSE_UP.store(false, Ordering::Relaxed);
    PAUSE_FIRST.store(false, Ordering::Relaxed);
    MOUSE_OURS.store(false, Ordering::Relaxed);
    clear_latched_mouse_inputs();
    CLICKED.store(false, Ordering::Release);
    CLICK_VERDICT.store(VERDICT_PENDING, Ordering::Release);
    CLICK_GEN.store(0, Ordering::Release);
    CLICK_AT.store(0, Ordering::Release);
    CLICK_A_GEN.store(0, Ordering::Release);
    CLICK_A_AT.store(0, Ordering::Release);
    CLICK_SPACE_GEN.store(0, Ordering::Release);
    CLICK_SPACE_AT.store(0, Ordering::Release);
    DEST_HANDLE.store(0, Ordering::Release);
    if let Ok(mut p) = PROBE.lock() {
        *p = None;
    }
    if let Ok(mut t) = TAPS.lock() {
        t.clear();
    }
    if let Ok(mut g) = MOUSE.lock()
        && let Some(m) = g.as_mut()
    {
        m.last_owner = PadInputOwner::None;
        m.pause = PauseMouse::default();
    }
    crate::settings_mouse::reset();
}

/// Called by the thunk in place of the reading's `GetGamepadState` (`real`, read from the same
/// vtable slot the title calls): the real call with the title's own arguments, then the mouse on
/// top. When detaching, nothing is added.
unsafe extern "system" fn pad_get_state(reading: usize, state: *mut PadState, real: usize) -> bool {
    if real == 0 {
        return false;
    }
    // SAFETY: the call the title was about to make, with its arguments.
    let ok = unsafe { std::mem::transmute::<usize, GetStateFn>(real)(reading, state) };
    if !ok || state.is_null() || !ACTIVE.load(Ordering::Acquire) {
        return ok;
    }
    READINGS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the title's 28-byte state, just filled in by the real call.
    let state = unsafe { &mut *state };
    americasm_hook::ffi_guard("asi::pad_get_state", (), || on_reading(state));
    ok
}

fn on_reading(state: &mut PadState) {
    let now = now_ms();
    let map_open = MAP_OPEN.load(Ordering::Relaxed) && MAP_ENABLED.load(Ordering::Relaxed);
    let pause_up = PAUSE_UP.load(Ordering::Relaxed);
    let first = PAUSE_FIRST.load(Ordering::Relaxed) && PAUSE_ENABLED.load(Ordering::Relaxed);
    let settings = crate::settings_mouse::current();
    // Never let script `DisableControlAction` / `DisableAllControlActions` block pad navigation
    // inside the pause menu, map, or settings screens.
    // A test's held buttons go in first, so scripts and their blocks see them as a real press.
    if now < TEST_HOLD_UNTIL.load(Ordering::Acquire) {
        apply_test_hold(
            state,
            TEST_HOLD_BUTTONS.load(Ordering::Relaxed),
            TEST_HOLD_LT.load(Ordering::Relaxed),
            TEST_HOLD_RT.load(Ordering::Relaxed),
        );
    }
    if !(pause_up || map_open || settings.is_some()) {
        qa_walk(state, now);
    }
    script_reading(state, now, !(pause_up || map_open || settings.is_some()));
    // What the game gets when nothing below adds to it (the mouse only adds on its own screens).
    LAST_BUTTONS.store(state.buttons, Ordering::Relaxed);
    let Ok(mut taps) = TAPS.lock() else { return };
    if !pause_up && !map_open && settings.is_none() {
        taps.clear();
    }
    let Ok(mut g) = MOUSE.lock() else { return };
    let m = g.get_or_insert_with(mouse_init);
    if m.settings_was_up && settings.is_none() {
        // Settings just closed: drop any queued settings taps so they cannot fire on the pause
        // menu's first screen.
        taps.clear();
    }
    m.settings_was_up = settings.is_some();
    let wall = Instant::now();
    let mouse = if map_open || first || settings.is_some() {
        read_mouse()
    } else {
        clear_latched_mouse_inputs();
        None
    };
    if mouse.is_none() && !map_open && settings.is_none() {
        WHEEL.store(0, Ordering::Relaxed);
    }
    MOUSE_OURS.store(mouse.is_some(), Ordering::Relaxed);
    let rows = rows();
    if settings.is_some() {
        let dt = m.last.map_or(0.0, |l| wall.duration_since(l).as_secs_f32());
        m.last = Some(wall);
        state.buttons |= taps.step(now);
        map_step(m, state, false, None, dt, wall);
        let pointer = mouse.map(|s| s.pointer);
        let wheel = mouse.map_or(0, |s| s.sample.wheel);
        if let Some((what, taps_for)) =
            m.settings
                .step(settings.as_ref(), pointer, wheel, taps.is_idle())
        {
            note(format!("settings: {what} (taps {taps_for:x?})"));
            for b in taps_for {
                taps.push(b);
            }
        }
    } else {
        let _ = step_reading_with_mouse(
            m,
            &mut taps,
            state,
            map_open,
            pause_up,
            first,
            rows,
            now,
            wall,
            mouse,
        );
    }
    LAST_BUTTONS.store(state.buttons, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn step_reading_with_mouse(
    m: &mut MouseState,
    taps: &mut TapQueue,
    state: &mut PadState,
    map_open: bool,
    pause_up: bool,
    first: bool,
    rows: usize,
    now: u64,
    wall: Instant,
    mouse: Option<RealMouse>,
) -> PadInputOwner {
    let player_buttons = state.buttons;
    let dt = m.last.map_or(0.0, |l| wall.duration_since(l).as_secs_f32());
    m.last = Some(wall);

    let owner = resolve_owner(map_open, first, mouse.is_some(), m.test.is_some());
    if owner != m.last_owner {
        // Clear queued synthetic buttons and latched mouse inputs on every owner change
        // so taps/clicks never leak into gameplay, settings, map, overlay, or NUI.
        taps.clear();
        if owner == PadInputOwner::None {
            clear_latched_mouse_inputs();
        }
        m.last_owner = owner;
    }
    if owner != PadInputOwner::PauseMenu {
        taps.clear();
    }
    state.buttons |= taps.step(now);

    map_step(
        m,
        state,
        owner == PadInputOwner::PauseMap,
        if owner == PadInputOwner::PauseMap {
            mouse
        } else {
            None
        },
        dt,
        wall,
    );

    let mut pointer = (owner == PadInputOwner::PauseMenu)
        .then(|| mouse.map(|s| s.pointer))
        .flatten();
    // "Report a bug" (drawn by the overlay under the entries): B closes the menu, then the F8
    // console opens on a `bug ` line. The click never reaches the menu.
    if let Some(p) = pointer.filter(|_| first)
        && crate::pause_mouse::on_bug_button(&p)
    {
        let click = p.left && !m.bug_prev_left;
        m.bug_prev_left = p.left;
        if click && taps.is_idle() {
            note("click on Report a bug: closing the menu".to_owned());
            taps.push(crate::pause_mouse::BTN_B);
            crate::overlay_d3d12::request_bug_prompt();
        }
        pointer = None;
    } else {
        m.bug_prev_left = pointer.is_some_and(|p| p.left);
    }
    if let Some(act) = m.pause.step(
        pause_up,
        first,
        rows,
        player_buttons,
        now,
        pointer,
        taps.is_idle(),
    ) {
        let (what, taps_for) = match act {
            Act::Hover { row, taps } => (format!("pointer on row {row}"), taps),
            Act::Pick { row, taps } => (format!("click on row {row}: picking it"), taps),
            Act::Back => (
                "right click: back".to_owned(),
                vec![crate::pause_mouse::BTN_B],
            ),
        };
        note(format!(
            "{what} (taps {taps_for:x?}, now on row {} of {rows})",
            m.pause.selected()
        ));
        for b in taps_for {
            taps.push(b);
        }
    }
    owner
}

fn map_step(
    m: &mut MouseState,
    state: &mut PadState,
    map_open: bool,
    mouse: Option<RealMouse>,
    dt: f32,
    wall: Instant,
) {
    let (sample, aspect) = if let Some((script, since)) = m.test.as_mut() {
        if map_open {
            let t0 = *since.get_or_insert(wall);
            let ms = wall.duration_since(t0).as_millis() as u64;
            (script.sample(ms), 16.0 / 9.0)
        } else {
            if since.take().is_some() {
                script.rewind();
            }
            (Sample::default(), 16.0 / 9.0)
        }
    } else if map_open && let Some(r) = mouse {
        (r.sample, r.aspect)
    } else {
        (Sample::default(), 16.0 / 9.0)
    };
    let open = map_open && (mouse.is_some() || m.test.is_some());
    if open != m.map_was_open {
        m.map_was_open = open;
        if !open {
            m.suppress_a = false;
            m.pending_waypoint = None;
            m.deferred_a_until = None;
            CLICKED.store(false, Ordering::Release);
            CLICK_VERDICT.store(VERDICT_PENDING, Ordering::Release);
        }
        note(format!("map {}", if open { "open" } else { "shut" }));
    }
    let mut events = std::mem::take(&mut m.events);
    let mut out = m
        .map
        .step(open, sample, dt, (aspect / 2.0, 0.5), &mut events);
    let fire_waypoint = |m: &mut MouseState, now: u64, deferred: bool| -> String {
        if dest_mode() == DestMode::SpaceOnly {
            m.suppress_a = true;
            if crate::sprint_assist::tap_space_for(DEST_SPACE_MS) {
                CLICK_SPACE_AT.store(now, Ordering::Release);
                CLICK_SPACE_GEN.store(m.click_gen, Ordering::Release);
                "set destination: Space tapped (AMERICASM_MAP_SPACE=1)".into()
            } else {
                "set destination: Space skipped (game window not foreground)".into()
            }
        } else {
            m.suppress_a = false;
            if deferred {
                m.deferred_a_until = Some(now.saturating_add(DEFERRED_A_HOLD_MS));
            }
            CLICK_A_AT.store(now, Ordering::Release);
            CLICK_A_GEN.store(m.click_gen, Ordering::Release);
            "set destination: A pressed".into()
        }
    };
    for e in events.drain(..) {
        note(match e {
            Event::DragStart => format!("drag from {:.3} {:.3}", sample.x, sample.y),
            Event::DragEnd => format!("drag ended at {:.3} {:.3}", sample.x, sample.y),
            Event::Click(x, y) => {
                m.suppress_a = false;
                m.pending_waypoint = None;
                m.deferred_a_until = None;
                let click_gen = CLICK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
                m.click_gen = click_gen;
                CLICK_AT.store(now_ms(), Ordering::Release);
                CLICK_VERDICT.store(VERDICT_PENDING, Ordering::Release);
                CLICKED.store(true, Ordering::Release);
                if m.map.slides() {
                    format!("click at {x:.3} {y:.3}: moving it under the reticle")
                } else {
                    format!("click at {x:.3} {y:.3}: reticle under the cursor")
                }
            }
            Event::Waypoint => {
                let now = now_ms();
                match resolve_verdict_wait(CLICK_VERDICT.load(Ordering::Acquire), 0) {
                    VerdictDecision::Skip => {
                        // Pressing again would take the destination away.
                        m.suppress_a = true;
                        "set destination: the reticle is on the current destination, nothing pressed"
                            .into()
                    }
                    VerdictDecision::Wait => {
                        // Script tick has not evaluated `on_dest` yet: defer up to VERDICT_WAIT_CAP_MS.
                        m.suppress_a = true;
                        m.pending_waypoint = Some((m.click_gen, now));
                        "set destination: waiting for tick verdict".into()
                    }
                    VerdictDecision::Press => fire_waypoint(m, now, false),
                }
            }
            Event::Zoom(n) => format!("wheel {n:+}"),
            Event::Centre => "middle button: centre on the player".into(),
        });
    }
    if open
        && let Some((click_gen, since)) = m.pending_waypoint
        && click_gen == m.click_gen
    {
        let now = now_ms();
        match resolve_verdict_wait(
            CLICK_VERDICT.load(Ordering::Acquire),
            now.saturating_sub(since),
        ) {
            VerdictDecision::Wait => {
                m.suppress_a = true;
            }
            VerdictDecision::Skip => {
                m.pending_waypoint = None;
                m.suppress_a = true;
                note(
                    "set destination: the reticle is on the current destination, nothing pressed"
                        .into(),
                );
            }
            VerdictDecision::Press => {
                m.pending_waypoint = None;
                note(fire_waypoint(m, now, true));
            }
        }
    }
    m.events = events;
    if let Some(until) = m.deferred_a_until {
        if open && now_ms() < until {
            out.accept = true;
        } else {
            m.deferred_a_until = None;
        }
    }
    if m.suppress_a {
        out.accept = false;
    }
    merge_map_out(state, &out);
}

fn mouse_init() -> MouseState {
    let test = std::env::var_os("AMERICASM_MAP_MOUSE_TEST").and_then(|p| {
        let text = std::fs::read_to_string(&p).ok()?;
        match Script::parse(&text) {
            Ok(s) => {
                note("scripted map mouse on (AMERICASM_MAP_MOUSE_TEST)".into());
                Some((s, None))
            }
            Err(e) => {
                note(format!("AMERICASM_MAP_MOUSE_TEST: {e}"));
                None
            }
        }
    });
    MouseState {
        map: MapMouse::with_slide(std::env::var("AMERICASM_MAP_CLICK_SLIDE").as_deref() == Ok("1")),
        pause: PauseMouse::default(),
        settings: crate::settings_mouse::SettingsMouse::default(),
        last: None,
        test,
        events: Vec::new(),
        map_was_open: false,
        settings_was_up: false,
        click_gen: 0,
        pending_waypoint: None,
        deferred_a_until: None,
        suppress_a: false,
        last_owner: PadInputOwner::None,
        bug_prev_left: false,
    }
}

/// The mouse at one reading.
#[derive(Debug, Clone, Copy)]
struct RealMouse {
    /// For the map: client heights, buttons, whole wheel notches.
    sample: Sample,
    /// Client width / height.
    aspect: f32,
    /// For the pause menu: pixels.
    pointer: Pointer,
}

/// The mouse now, when it is ours: the game window is in front and no UI of ours (chat, console,
/// focused NUI, overlay) has the input.
#[cfg(all(windows, target_arch = "x86_64"))]
fn read_mouse() -> Option<RealMouse> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetCursorPos, GetForegroundWindow,
    };
    let hwnd = crate::overlay_d3d12::captured_game_hwnd();
    if hwnd == 0
        || crate::input_gate::ui_owns_keyboard()
        || crate::overlay_d3d12::is_overlay_capturing_input()
    {
        clear_latched_mouse_inputs();
        return None;
    }
    let hwnd = hwnd as *mut core::ffi::c_void;
    let mut p = POINT { x: 0, y: 0 };
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: plain Win32 queries on the game's window.
    unsafe {
        if GetForegroundWindow() != hwnd
            || GetCursorPos(&mut p) == 0
            || ScreenToClient(hwnd, &mut p) == 0
            || GetClientRect(hwnd, &mut r) == 0
        {
            clear_latched_mouse_inputs();
            return None;
        }
    }
    if r.right <= r.left || r.bottom <= r.top {
        return None;
    }
    // SAFETY: reads key state only.
    let down = |vk: i32| unsafe { GetAsyncKeyState(vk) } < 0;
    let w = (r.right - r.left) as f32;
    let h = (r.bottom - r.top) as f32;
    // Whole notches; a fine-scrolling wheel's rest stays for later.
    let notches = WHEEL.load(Ordering::Relaxed) / 120;
    WHEEL.fetch_sub(notches * 120, Ordering::Relaxed);
    // Held now, or pressed since the last reading (a click shorter than the reading interval).
    let pressed = |i: usize| PRESSED[i].swap(false, Ordering::AcqRel);
    let (left, right, middle) = (
        down(0x01) | pressed(0),
        down(0x02) | pressed(1),
        down(0x04) | pressed(2),
    );
    Some(RealMouse {
        sample: Sample {
            x: p.x as f32 / h,
            y: p.y as f32 / h,
            left,
            right,
            middle,
            wheel: notches,
        },
        aspect: w / h,
        pointer: Pointer {
            x: p.x as f32,
            y: p.y as f32,
            w,
            h,
            left,
            right,
        },
    })
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn read_mouse() -> Option<RealMouse> {
    None
}

/// A mouse button went down on the game window (0 left, 1 right, 2 middle): kept for the next
/// pad reading while the map or the pause menu's first screen is up and no overlay/NUI owns input.
pub fn on_button_down(button: usize) {
    if button < PRESSED.len()
        && INSTALLED.load(Ordering::Relaxed)
        && (MAP_OPEN.load(Ordering::Relaxed)
            || PAUSE_FIRST.load(Ordering::Relaxed)
            || crate::settings_mouse::is_up())
        && !crate::input_gate::ui_owns_keyboard()
        && !crate::overlay_d3d12::is_overlay_capturing_input()
    {
        PRESSED[button].store(true, Ordering::Release);
    }
}

/// A `WM_MOUSEWHEEL` on the game window (`delta` in `WHEEL_DELTA` units).
pub fn on_wheel(delta: i32) {
    if (MAP_OPEN.load(Ordering::Relaxed) || crate::settings_mouse::is_up())
        && INSTALLED.load(Ordering::Relaxed)
        && !crate::input_gate::ui_owns_keyboard()
        && !crate::overlay_d3d12::is_overlay_capturing_input()
    {
        WHEEL.fetch_add(delta, Ordering::Relaxed);
    }
}

/// The Windows cursor should show: the mouse works on the screen that is up.
pub fn wants_cursor() -> bool {
    ACTIVE.load(Ordering::Acquire)
        && MOUSE_OURS.load(Ordering::Relaxed)
        && ((MAP_OPEN.load(Ordering::Relaxed) && MAP_ENABLED.load(Ordering::Relaxed))
            || (PAUSE_FIRST.load(Ordering::Relaxed) && PAUSE_ENABLED.load(Ordering::Relaxed))
            || crate::settings_mouse::is_up())
}

/// Runtime tick: which pause screens are up, what a map click did, then what the mouse did since
/// the last tick goes to the log. `blip_pool_global` is the address of the blip pool pointer.
pub fn sync_from_tick(base: usize, blip_pool_global: usize) {
    if !INSTALLED.load(Ordering::Acquire) || !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let map = crate::pause_ui::map_open(base);
    let up = crate::pause_ui::pause_menu_visible(base) || map;
    let first = crate::pause_ui::pause_first_screen_open(base);
    MAP_OPEN.store(map, Ordering::Relaxed);
    PAUSE_UP.store(up, Ordering::Relaxed);
    let focus_ok = MOUSE_OURS.load(Ordering::Relaxed)
        && !crate::input_gate::ui_owns_keyboard()
        && !crate::overlay_d3d12::is_overlay_capturing_input();
    probe_click(base, blip_pool_global, map, focus_ok);
    if PAUSE_FIRST.swap(first, Ordering::Relaxed) != first {
        note(format!(
            "pause menu {} (rows {})",
            if first { "open" } else { "left" },
            rows()
        ));
    }
    let notes = NOTES
        .lock()
        .map(|mut n| std::mem::take(&mut *n))
        .unwrap_or_default();
    for n in notes {
        crate::diag_log::log("pad_mouse", &n);
    }
    if TRACE.load(Ordering::Relaxed) {
        let now = now_ms();
        if now.saturating_sub(TRACE_AT.load(Ordering::Relaxed)) >= 2_000 {
            TRACE_AT.store(now, Ordering::Relaxed);
            crate::diag_log::log(
                "pad_trace",
                &format!(
                    "readings={} buttons={:#06x} map_open={map} pause_up={up} first={first} mouse_ours={}",
                    readings(),
                    LAST_BUTTONS.load(Ordering::Relaxed),
                    MOUSE_OURS.load(Ordering::Relaxed)
                ),
            );
        }
    }
}

/// After a map click: notes the blips as they were, and once A went in, logs the blip that came
/// or moved (the destination) with its world position, or that none did within [`PROBE_MS`].
fn probe_click(base: usize, blip_pool_global: usize, map_open: bool, focus_ok: bool) {
    let Ok(mut probe) = PROBE.lock() else { return };
    let now = now_ms();
    let log = |s: String| crate::diag_log::log("pad_mouse", &s);
    if !map_open || !focus_ok {
        CLICKED.store(false, Ordering::Release);
        CLICK_VERDICT.store(VERDICT_PENDING, Ordering::Release);
        if probe.take().is_some() {
            log(format!(
                "destination: probe cancelled (map_open={map_open} focus_ok={focus_ok})"
            ));
        }
        return;
    }
    if CLICKED.swap(false, Ordering::AcqRel) {
        let click_gen = CLICK_GEN.load(Ordering::Acquire);
        let click_at = CLICK_AT.load(Ordering::Acquire);
        let hovered = crate::pause_ui::map_hovered_blip_handle(base);
        let blips = live_blips(blip_pool_global);
        let before: HashMap<u32, [f32; 3]> = blips.iter().map(|&(h, p, _)| (h, p)).collect();
        let dest = DEST_HANDLE.load(Ordering::Acquire);
        let on_dest = dest != 0
            && hovered == Some(dest)
            && before
                .get(&dest)
                .is_some_and(|p| p.iter().any(|v| v.abs() >= 0.01));
        CLICK_VERDICT.store(
            if on_dest { VERDICT_SKIP } else { VERDICT_PRESS },
            Ordering::Release,
        );
        log(format!(
            "click: reticle on blip {} ({} blips before{})",
            hovered.map_or("none".to_owned(), |h| format!("{h:#x}")),
            before.len(),
            if on_dest {
                "; it is the current destination: no press"
            } else {
                ""
            }
        ));
        *probe = (!on_dest).then_some(ClickProbe {
            click_gen,
            at_ms: if click_at != 0 { click_at } else { now },
            before,
            mode: dest_mode(),
            space_at: None,
        });
        return;
    }
    let Some(p) = probe.as_mut() else { return };
    let a_at = (CLICK_A_GEN.load(Ordering::Acquire) == p.click_gen)
        .then(|| CLICK_A_AT.load(Ordering::Acquire));
    let space_at = (CLICK_SPACE_GEN.load(Ordering::Acquire) == p.click_gen)
        .then(|| CLICK_SPACE_AT.load(Ordering::Acquire));
    let blips = live_blips(blip_pool_global);
    let now_blips: Vec<(u32, [f32; 3])> = blips.iter().map(|&(h, p, _)| (h, p)).collect();
    match p.step_if_active(map_open && focus_ok, now, a_at, space_at, &now_blips) {
        ProbeStep::Wait => {}
        ProbeStep::Cancelled => {
            log("destination: probe cancelled".into());
            *probe = None;
        }
        ProbeStep::TapSpace => {
            if crate::sprint_assist::tap_space_for(DEST_SPACE_MS) {
                log(format!(
                    "destination: A set nothing within {SPACE_AFTER_MS} ms, Space tapped"
                ));
            } else {
                log("destination: Space fallback skipped (game window not foreground)".into());
                *probe = None;
            }
        }
        ProbeStep::Done { change, by_space } => {
            let by = if by_space { "Space" } else { "A" };
            let pressed = p.space_at.or(a_at).unwrap_or(p.at_ms);
            let after = now.saturating_sub(pressed);
            let hash = |h: u32| blips.iter().find(|b| b.0 == h).map_or(0, |b| b.2);
            log(match change {
                Some(DestChange::Set {
                    handle,
                    pos: [x, y, z],
                }) => {
                    DEST_HANDLE.store(handle, Ordering::Release);
                    format!(
                        "destination set by {by}: blip {handle:#x} (name hash {:#010x}) at world \
                         {x:.1} {y:.1} {z:.1} ({after} ms after the press)",
                        hash(handle)
                    )
                }
                Some(DestChange::Cleared { handle }) => {
                    let _ = DEST_HANDLE.compare_exchange(
                        handle,
                        0,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    format!("destination cleared by {by}: blip {handle:#x} ({after} ms after)")
                }
                None => format!(
                    "destination: no blip came or moved within {PROBE_MS} ms of the click (A {}, \
                     Space {})",
                    if a_at.is_some() {
                        "pressed"
                    } else {
                        "not pressed"
                    },
                    if by_space { "tapped" } else { "not tapped" }
                ),
            });
            *probe = None;
        }
    }
}

/// Blips that are in `now` but not in `before`, or moved more than 1 m.
pub fn changed_blips(
    before: &HashMap<u32, [f32; 3]>,
    now: &[(u32, [f32; 3])],
) -> Vec<(u32, [f32; 3])> {
    now.iter()
        .filter(|(h, p)| {
            before.get(h).is_none_or(|b| {
                let d = (0..3).map(|i| (b[i] - p[i]).powi(2)).sum::<f32>();
                d > 1.0
            })
        })
        .copied()
        .collect()
}

/// Blip slot layout (build b99f876b; the same reads as the story-blip sweep): pool pointer at the
/// global (low 4 bits tagged), storage +0, stride +8, capacity +0xc, slot flags +0x28, allocated
/// mask +0x30; in a blip, name hash +0x88, world position +0xd0, handle +0x140, pending delete
/// +0x14a.
const BLIP_STRIDE: usize = 0x150;
const BLIP_POS_OFF: usize = 0xd0;
const BLIP_HANDLE_OFF: usize = 0x140;
const BLIP_PENDING_DELETE_OFF: usize = 0x14a;
const BLIP_NAME_HASH_OFF: usize = 0x88;

/// Every live blip: handle, world position and name hash (+0x88, the blip's kind).
fn live_blips(blip_pool_global: usize) -> Vec<(u32, [f32; 3], u32)> {
    use crate::discovery::is_readable_range;
    let rd64 = |a: usize| {
        // SAFETY: each caller checks the range first.
        unsafe { std::ptr::read_unaligned(a as *const u64) as usize & !0xf }
    };
    let rd32 = |a: usize| {
        // SAFETY: each caller checks the range first.
        unsafe { std::ptr::read_unaligned(a as *const u32) }
    };
    let mut out = Vec::new();
    if !is_readable_range(blip_pool_global, 8) {
        return out;
    }
    let pool = rd64(blip_pool_global);
    if pool < 0x1_0000 || !is_readable_range(pool, 0x38) {
        return out;
    }
    let (storage, stride, cap) = (
        rd64(pool),
        rd32(pool + 8) as usize,
        rd32(pool + 0xc) as usize,
    );
    let (flags, mask) = (rd64(pool + 0x28), rd32(pool + 0x30));
    if storage == 0
        || flags == 0
        || mask == 0
        || stride != BLIP_STRIDE
        || cap == 0
        || cap > 8192
        || !is_readable_range(flags, cap * 4)
        || !is_readable_range(storage, cap * BLIP_STRIDE)
    {
        return out;
    }
    for i in 0..cap {
        if (!rd32(flags + i * 4)) & mask != 0 {
            continue;
        }
        let b = storage + i * BLIP_STRIDE;
        // SAFETY: inside the storage range checked above.
        if unsafe { *((b + BLIP_PENDING_DELETE_OFF) as *const u8) } != 0 {
            continue;
        }
        let pos = [0, 4, 8].map(|o| f32::from_bits(rd32(b + BLIP_POS_OFF + o)));
        if !pos.iter().all(|v| v.is_finite()) {
            continue;
        }
        out.push((rd32(b + BLIP_HANDLE_OFF), pos, rd32(b + BLIP_NAME_HASH_OFF)));
    }
    out
}

// --- Script controls (`IsControlPressed`, `DisableControlAction`) ---------------------------

/// The player's own pad buttons and triggers at the last reading, before anything is added.
static SCRIPT_BUTTONS: AtomicU32 = AtomicU32::new(0);
static SCRIPT_LT: AtomicU32 = AtomicU32::new(0);
static SCRIPT_RT: AtomicU32 = AtomicU32::new(0);
/// Sticks for scripts: left X, left Y, right X, right Y (`f32` bits, up positive).
static SCRIPT_STICKS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static SCRIPT_READ_AT: AtomicU64 = AtomicU64::new(0);
/// Buttons and triggers client scripts disable, hidden from the game until `BLOCK_UNTIL`.
static BLOCK_BUTTONS: AtomicU32 = AtomicU32::new(0);
static BLOCK_LT: AtomicBool = AtomicBool::new(false);
static BLOCK_RT: AtomicBool = AtomicBool::new(false);
static BLOCK_UNTIL: AtomicU64 = AtomicU64::new(0);
/// A pad reading older than this is not the player's pad any more (unplugged, hook off).
const SCRIPT_READING_MAX_AGE_MS: u64 = 500;
/// How long a block set holds without being published again.
const BLOCK_HOLD_MS: u64 = 500;

/// Records the reading for scripts, then hides the buttons scripts disabled when `apply_blocks`
/// is true (suppressed while pause/map/settings own the pad so scripts cannot soft-lock menus).
fn script_reading(state: &mut PadState, now: u64, apply_blocks: bool) {
    SCRIPT_BUTTONS.store(state.buttons, Ordering::Relaxed);
    SCRIPT_LT.store(state.axes[AXIS_LT].to_bits(), Ordering::Relaxed);
    SCRIPT_RT.store(state.axes[AXIS_RT].to_bits(), Ordering::Relaxed);
    for (slot, v) in SCRIPT_STICKS.iter().zip(&state.axes[AXIS_LX..]) {
        slot.store(v.to_bits(), Ordering::Relaxed);
    }
    SCRIPT_READ_AT.store(now.max(1), Ordering::Relaxed);
    if apply_blocks && now < BLOCK_UNTIL.load(Ordering::Acquire) {
        apply_script_block(
            state,
            BLOCK_BUTTONS.load(Ordering::Relaxed),
            BLOCK_LT.load(Ordering::Relaxed),
            BLOCK_RT.load(Ordering::Relaxed),
        );
    }
}

/// Test setting `AMERICASM_QA_WALK=<delay seconds>`: after the delay (counted from the first
/// in-play pad reading) the left stick walks, runs and turns the local player in a repeating
/// pattern, so a second test client can watch a real walker without anyone at the keyboard.
/// Unset or not a number: off. Read once.
fn qa_walk(state: &mut PadState, now: u64) {
    static DELAY_MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    static FIRST_MS: AtomicU64 = AtomicU64::new(0);
    let Some(delay) = *DELAY_MS.get_or_init(|| {
        std::env::var("AMERICASM_QA_WALK")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|s| s * 1_000)
    }) else {
        return;
    };
    let first = match FIRST_MS.load(Ordering::Relaxed) {
        0 => {
            FIRST_MS.store(now.max(1), Ordering::Relaxed);
            now.max(1)
        }
        t => t,
    };
    let Some(since) = now.checked_sub(first).and_then(|e| e.checked_sub(delay)) else {
        return;
    };
    if let Some((lx, ly)) = qa_walk_stick(since) {
        state.axes[AXIS_LX] = lx;
        state.axes[AXIS_LY] = ly;
    }
}

/// The QA walk pattern at `ms` into it: `(stick x, stick y)`, or `None` while standing.
/// Walk straight, stand, run on a curve, stand, walk on the other curve, stand; 33 s a round.
pub fn qa_walk_stick(ms: u64) -> Option<(f32, f32)> {
    const STEPS: [(u64, Option<(f32, f32)>); 6] = [
        (8_000, Some((0.0, 0.5))),
        (3_000, None),
        (8_000, Some((0.25, 1.0))),
        (3_000, None),
        (8_000, Some((-0.35, 0.5))),
        (3_000, None),
    ];
    let round: u64 = STEPS.iter().map(|s| s.0).sum();
    let mut t = ms % round;
    for (len, stick) in STEPS {
        if t < len {
            return stick;
        }
        t -= len;
    }
    None
}

/// Buttons and triggers a test holds down for the game until `TEST_HOLD_UNTIL`
/// ([`crate::ability_probe`]).
static TEST_HOLD_BUTTONS: AtomicU32 = AtomicU32::new(0);
static TEST_HOLD_LT: AtomicBool = AtomicBool::new(false);
static TEST_HOLD_RT: AtomicBool = AtomicBool::new(false);
static TEST_HOLD_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Test only: holds pad buttons and triggers down for the game for `ms`, as if pressed on the
/// pad. Needs a pad reading to add to, so it does nothing while the game reads no pad at all.
pub fn hold_for_test(buttons: u32, lt: bool, rt: bool, ms: u64) {
    TEST_HOLD_BUTTONS.store(buttons, Ordering::Relaxed);
    TEST_HOLD_LT.store(lt, Ordering::Relaxed);
    TEST_HOLD_RT.store(rt, Ordering::Relaxed);
    TEST_HOLD_UNTIL.store(now_ms() + ms, Ordering::Release);
}

/// Adds held buttons and fully pressed triggers to a reading.
pub fn apply_test_hold(state: &mut PadState, buttons: u32, lt: bool, rt: bool) {
    state.buttons |= buttons;
    if lt {
        state.axes[AXIS_LT] = 1.0;
    }
    if rt {
        state.axes[AXIS_RT] = 1.0;
    }
}

/// The pad buttons the game was given at the last reading.
pub fn last_buttons() -> u32 {
    LAST_BUTTONS.load(Ordering::Relaxed)
}

/// Clears the blocked buttons and zeroes the blocked triggers of a reading.
pub fn apply_script_block(state: &mut PadState, buttons: u32, lt: bool, rt: bool) {
    state.buttons &= !buttons;
    if lt {
        state.axes[AXIS_LT] = 0.0;
    }
    if rt {
        state.axes[AXIS_RT] = 0.0;
    }
}

/// The player's pad for scripts: buttons and the two triggers (zero without a recent reading).
pub fn script_pad() -> (u32, [f32; 2]) {
    let at = SCRIPT_READ_AT.load(Ordering::Relaxed);
    if at == 0 || now_ms().saturating_sub(at) > SCRIPT_READING_MAX_AGE_MS {
        return (0, [0.0; 2]);
    }
    (
        SCRIPT_BUTTONS.load(Ordering::Relaxed),
        [
            f32::from_bits(SCRIPT_LT.load(Ordering::Relaxed)),
            f32::from_bits(SCRIPT_RT.load(Ordering::Relaxed)),
        ],
    )
}

/// The player's pad sticks for scripts (left X, left Y, right X, right Y; up positive), zero
/// without a recent reading.
pub fn script_sticks() -> [f32; 4] {
    let at = SCRIPT_READ_AT.load(Ordering::Relaxed);
    if at == 0 || now_ms().saturating_sub(at) > SCRIPT_READING_MAX_AGE_MS {
        return [0.0; 4];
    }
    std::array::from_fn(|i| f32::from_bits(SCRIPT_STICKS[i].load(Ordering::Relaxed)))
}

/// Runtime tick: the pad buttons and triggers scripts disabled, hidden from the game for
/// [`BLOCK_HOLD_MS`] unless published again.
pub fn set_script_block(buttons: u32, lt: bool, rt: bool) {
    BLOCK_BUTTONS.store(buttons, Ordering::Relaxed);
    BLOCK_LT.store(lt, Ordering::Relaxed);
    BLOCK_RT.store(rt, Ordering::Relaxed);
    let until = if buttons == 0 && !lt && !rt {
        0
    } else {
        now_ms() + BLOCK_HOLD_MS
    };
    BLOCK_UNTIL.store(until, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_hold_presses_buttons_and_triggers_and_a_script_block_still_hides_them() {
        let mut state = PadState {
            buttons: BTN_A,
            axes: [0.0, 0.2, 0.5, 0.0, 0.0, 0.0],
        };
        apply_test_hold(&mut state, 0x3000, true, false);
        assert_eq!(state.buttons, BTN_A | 0x3000);
        assert_eq!(state.axes[AXIS_LT], 1.0);
        assert_eq!(state.axes[AXIS_RT], 0.2);
        assert_eq!(state.axes[AXIS_LX], 0.5);
        // A script that disabled the right stick click hides the held one too.
        apply_script_block(&mut state, 0x2000, false, false);
        assert_eq!(state.buttons, BTN_A | BTN_LS);
    }

    #[test]
    fn larp_mouse_and_keyboard_mode_is_read_from_either_variable() {
        assert!(larp_mnk(Some("mnk"), None));
        assert!(larp_mnk(Some(" MNK "), Some("0")));
        assert!(larp_mnk(None, Some("1")));
        assert!(!larp_mnk(Some("pad"), Some("0")));
        assert!(!larp_mnk(None, None));
    }

    #[test]
    fn the_space_override_picks_the_mode() {
        assert_eq!(DestMode::from_env(None), DestMode::Auto);
        assert_eq!(DestMode::from_env(Some("1")), DestMode::SpaceOnly);
        assert_eq!(DestMode::from_env(Some(" 0")), DestMode::PadOnly);
        assert_eq!(DestMode::from_env(Some("x")), DestMode::Auto);
    }

    const WP: u32 = 0x502;
    const SPOT: [f32; 3] = [-5166.5, 3651.7, 55.8];

    fn probe(mode: DestMode, before: &[(u32, [f32; 3])]) -> ClickProbe {
        ClickProbe {
            click_gen: 1,
            at_ms: 1_000,
            before: before.iter().copied().collect(),
            mode,
            space_at: None,
        }
    }

    #[test]
    fn a_that_sets_the_destination_gets_no_space() {
        let mut p = probe(DestMode::Auto, &[(WP, [0.0; 3]), (7, [1.0, 2.0, 3.0])]);
        let still = [(WP, [0.0; 3]), (7, [1.0, 2.0, 3.0])];
        assert_eq!(p.step(1_100, None, None, &still), ProbeStep::Wait);
        assert_eq!(p.step(1_200, Some(1_150), None, &still), ProbeStep::Wait);
        let set = [(WP, SPOT), (7, [1.0, 2.0, 3.0])];
        assert_eq!(
            p.step(1_240, Some(1_150), None, &set),
            ProbeStep::Done {
                change: Some(DestChange::Set {
                    handle: WP,
                    pos: SPOT
                }),
                by_space: false
            }
        );
    }

    #[test]
    fn space_follows_only_when_a_set_nothing() {
        let mut p = probe(DestMode::Auto, &[(WP, [0.0; 3])]);
        let still = [(WP, [0.0; 3])];
        assert_eq!(p.step(1_300, Some(1_150), None, &still), ProbeStep::Wait);
        assert_eq!(
            p.step(1_150 + SPACE_AFTER_MS, Some(1_150), None, &still),
            ProbeStep::TapSpace
        );
        // Only once.
        assert_eq!(p.step(1_600, Some(1_150), None, &still), ProbeStep::Wait);
        assert_eq!(
            p.step(1_700, Some(1_150), None, &[(WP, SPOT)]),
            ProbeStep::Done {
                change: Some(DestChange::Set {
                    handle: WP,
                    pos: SPOT
                }),
                by_space: true
            }
        );
    }

    #[test]
    fn forced_modes_never_add_the_other_press() {
        for mode in [DestMode::PadOnly, DestMode::SpaceOnly] {
            let mut p = probe(mode, &[]);
            let (a, s) = match mode {
                DestMode::PadOnly => (Some(1_150), None),
                _ => (None, Some(1_150)),
            };
            for t in (1_200..1_000 + PROBE_MS).step_by(50) {
                assert_eq!(p.step(t, a, s, &[]), ProbeStep::Wait, "{mode:?} at {t}");
            }
            assert_eq!(
                p.step(1_000 + PROBE_MS, a, s, &[]),
                ProbeStep::Done {
                    change: None,
                    by_space: mode == DestMode::SpaceOnly
                }
            );
        }
    }

    #[test]
    fn a_destination_going_to_the_origin_or_away_is_cleared() {
        let before: HashMap<u32, [f32; 3]> = [(WP, SPOT)].into_iter().collect();
        assert_eq!(
            dest_change(&before, &[(WP, [0.0; 3])]),
            Some(DestChange::Cleared { handle: WP })
        );
        assert_eq!(
            dest_change(&before, &[]),
            Some(DestChange::Cleared { handle: WP })
        );
        assert_eq!(dest_change(&before, &[(WP, SPOT)]), None);
        // Non-finite coordinates are never reported as a valid destination.
        assert_eq!(dest_change(&HashMap::new(), &[(WP, [f32::NAN, 1.0, 2.0])]), None);
    }

    #[test]
    fn map_close_or_focus_loss_cancels_space_fallback() {
        let mut p = probe(DestMode::Auto, &[(WP, [0.0; 3])]);
        let still = [(WP, [0.0; 3])];
        assert_eq!(
            p.step_if_active(true, 1_300, Some(1_150), None, &still),
            ProbeStep::Wait
        );
        // Map closes or focus is lost right at/after SPACE_AFTER_MS: cancelled, never TapSpace.
        assert_eq!(
            p.step_if_active(false, 1_150 + SPACE_AFTER_MS, Some(1_150), None, &still),
            ProbeStep::Cancelled
        );
        assert_eq!(p.space_at, None);
    }

    #[test]
    fn a_pressed_before_probe_tick_still_triggers_space_fallback() {
        // Simulates Event::Click + Event::Waypoint firing on the pad thread (t=1000) before
        // probe_click runs on the script tick thread: generation matching passes a_at=Some(1000)
        // even when a_at == at_ms.
        let mut p = probe(DestMode::Auto, &[(WP, [0.0; 3])]);
        let still = [(WP, [0.0; 3])];
        assert_eq!(p.step(1_050, Some(1_000), None, &still), ProbeStep::Wait);
        assert_eq!(
            p.step(1_000 + SPACE_AFTER_MS, Some(1_000), None, &still),
            ProbeStep::TapSpace
        );
    }

    #[test]
    fn verdict_pending_waits_up_to_cap_then_resolves_cleanly() {
        assert_eq!(
            resolve_verdict_wait(VERDICT_PENDING, 0),
            VerdictDecision::Wait
        );
        assert_eq!(
            resolve_verdict_wait(VERDICT_PENDING, VERDICT_WAIT_CAP_MS - 1),
            VerdictDecision::Wait
        );
        assert_eq!(
            resolve_verdict_wait(VERDICT_PENDING, VERDICT_WAIT_CAP_MS),
            VerdictDecision::Press
        );
        assert_eq!(
            resolve_verdict_wait(VERDICT_SKIP, 0),
            VerdictDecision::Skip
        );
        assert_eq!(
            resolve_verdict_wait(VERDICT_PRESS, 0),
            VerdictDecision::Press
        );
    }

    #[test]
    fn script_blocks_clear_buttons_and_triggers() {
        let mut s = PadState {
            buttons: BTN_A | 0x0800,
            axes: [0.8, 0.9, 0.1, 0.2, 0.0, 0.0],
        };
        apply_script_block(&mut s, 0x0800, false, true);
        assert_eq!(s.buttons, BTN_A);
        assert_eq!(s.axes[AXIS_LT], 0.8);
        assert_eq!(s.axes[AXIS_RT], 0.0);
        assert_eq!(s.axes[AXIS_LX], 0.1);
    }

    #[test]
    fn qa_walk_pattern_walks_stands_and_runs() {
        assert_eq!(qa_walk_stick(0), Some((0.0, 0.5)));
        assert_eq!(qa_walk_stick(9_000), None);
        assert_eq!(qa_walk_stick(12_000), Some((0.25, 1.0)));
        assert_eq!(qa_walk_stick(33_000), Some((0.0, 0.5)));
    }

    #[test]
    fn script_reading_skips_blocks_when_menu_owns_pad() {
        let now = now_ms();
        set_script_block(BTN_A | 0x0800, true, true);
        let mut menu_state = PadState {
            buttons: BTN_A | 0x0800,
            axes: [0.8, 0.9, 0.0, 0.0, 0.0, 0.0],
        };
        script_reading(&mut menu_state, now, false);
        assert_eq!(menu_state.buttons, BTN_A | 0x0800);
        assert_eq!(menu_state.axes[AXIS_LT], 0.8);
        assert_eq!(menu_state.axes[AXIS_RT], 0.9);

        let mut play_state = PadState {
            buttons: BTN_A | 0x0800,
            axes: [0.8, 0.9, 0.0, 0.0, 0.0, 0.0],
        };
        script_reading(&mut play_state, now, true);
        assert_eq!(play_state.buttons, 0);
        assert_eq!(play_state.axes[AXIS_LT], 0.0);
        assert_eq!(play_state.axes[AXIS_RT], 0.0);
        set_script_block(0, false, false);
    }

    #[test]
    fn only_new_or_moved_blips_count() {
        let before: HashMap<u32, [f32; 3]> = [(1, [0.0, 0.0, 0.0]), (2, [10.0, 10.0, 0.0])]
            .into_iter()
            .collect();
        let now = [
            (1, [0.2, 0.0, 0.0]),
            (2, [50.0, 10.0, 0.0]),
            (3, [-5.0, 7.0, 1.0]),
        ];
        assert_eq!(
            changed_blips(&before, &now),
            vec![(2, [50.0, 10.0, 0.0]), (3, [-5.0, 7.0, 1.0])]
        );
    }

    #[test]
    fn taps_are_held_then_released_one_at_a_time() {
        let mut q = TapQueue::default();
        assert!(q.is_idle());
        q.push(0x40);
        q.push(0x04);
        assert_eq!(q.step(0), 0x40);
        assert_eq!(q.step(TAP_HOLD_MS - 1), 0x40);
        assert_eq!(q.step(TAP_HOLD_MS), 0);
        assert_eq!(q.step(TAP_HOLD_MS + TAP_GAP_MS), 0x04);
        assert!(!q.is_idle());
        assert_eq!(q.step(2 * (TAP_HOLD_MS + TAP_GAP_MS)), 0);
        assert!(q.is_idle());
        q.push(0x08);
        q.clear();
        assert!(q.is_idle());
    }

    #[test]
    fn u13_owner_change_and_deactivate_clear_queued_taps_and_latched_clicks() {
        // Queue pause-menu taps, then leave the first screen into another pause sub-screen
        // (e.g. Settings: `PAUSE_UP = true`, `PAUSE_FIRST = false`, `MAP_OPEN = false`).
        PAUSE_UP.store(true, Ordering::Relaxed);
        PAUSE_FIRST.store(false, Ordering::Relaxed);
        MAP_OPEN.store(false, Ordering::Relaxed);
        {
            let mut taps = TAPS.lock().unwrap();
            taps.clear();
            taps.push(crate::pause_mouse::BTN_DOWN);
            taps.push(BTN_A);
        }
        let mut state = PadState::default();
        on_reading(&mut state);
        assert_eq!(
            state.buttons, 0,
            "queued pause-menu taps must be cleared when leaving the pause first screen"
        );
        assert!(
            TAPS.lock().unwrap().is_idle(),
            "tap queue must be empty after owner change"
        );

        // Deactivate must also clear any queued taps and latched mouse clicks.
        {
            let mut taps = TAPS.lock().unwrap();
            taps.push(BTN_A);
        }
        PRESSED[0].store(true, Ordering::Relaxed);
        WHEEL.store(240, Ordering::Relaxed);
        deactivate();
        assert!(TAPS.lock().unwrap().is_idle());
        assert!(!PRESSED[0].load(Ordering::Relaxed));
        assert_eq!(WHEEL.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn u13_owner_transitions_clear_taps_between_pause_menu_map_overlay_and_gameplay() {
        let mut m = mouse_init();
        let mut taps = TapQueue::default();
        let wall = Instant::now();
        let make_mouse = |lx: f32, ly: f32, left: bool| {
            Some(RealMouse {
                sample: Sample {
                    x: lx / 2160.0,
                    y: ly / 2160.0,
                    left,
                    right: false,
                    middle: false,
                    wheel: 0,
                },
                aspect: 16.0 / 9.0,
                pointer: Pointer {
                    x: lx / 2.0,
                    y: ly / 2.0,
                    w: 1920.0,
                    h: 1080.0,
                    left,
                    right: false,
                },
            })
        };

        // 1. Pause menu opens with pointer off-row, then hovers row 3 -> queues 3 DOWN taps.
        let mut state = PadState::default();
        let o = step_reading_with_mouse(
            &mut m,
            &mut taps,
            &mut state,
            false,
            true,
            true,
            6,
            0,
            wall,
            make_mouse(200.0, 300.0, false),
        );
        assert_eq!(o, PadInputOwner::PauseMenu);
        let o = step_reading_with_mouse(
            &mut m,
            &mut taps,
            &mut state,
            false,
            true,
            true,
            6,
            16,
            wall,
            make_mouse(200.0, 448.0 + 48.0 + 144.0 * 3.0, false),
        );
        assert_eq!(o, PadInputOwner::PauseMenu);
        assert!(!taps.is_idle(), "hover should have queued DOWN taps");

        // 2. Owner changes to PauseMap while taps are pending -> taps cleared immediately, 0 injected.
        let mut map_state = PadState::default();
        let o = step_reading_with_mouse(
            &mut m,
            &mut taps,
            &mut map_state,
            true,
            true,
            false,
            6,
            32,
            wall,
            make_mouse(500.0, 500.0, false),
        );
        assert_eq!(o, PadInputOwner::PauseMap);
        assert!(taps.is_idle());
        assert_eq!(map_state.buttons, 0);

        // 3. Re-enter PauseMenu, queue taps, then overlay/Alt-Tab takes mouse (`mouse = None`) -> cleared.
        taps.push(BTN_A);
        m.last_owner = PadInputOwner::PauseMenu;
        let mut overlay_state = PadState::default();
        let o = step_reading_with_mouse(
            &mut m,
            &mut taps,
            &mut overlay_state,
            false,
            true,
            true,
            6,
            48,
            wall,
            None,
        );
        assert_eq!(o, PadInputOwner::None);
        assert!(taps.is_idle());
        assert_eq!(overlay_state.buttons, 0);
    }

    #[test]
    fn the_map_output_only_pushes_further() {
        let mut s = PadState {
            buttons: 0x0040,
            axes: [0.0, 0.0, 0.9, -0.1, 0.0, 0.0],
        };
        let out = crate::map_mouse::Out {
            lx: -0.5,
            ly: 0.4,
            lt: 0.0,
            rt: 1.0,
            accept: true,
            ls: false,
        };
        merge_map_out(&mut s, &out);
        assert_eq!(s.axes, [0.0, 1.0, 0.9, 0.4, 0.0, 0.0]);
        assert_eq!(s.buttons, 0x0040 | BTN_A);
    }

    #[test]
    fn the_site_patch_is_a_jump_then_nops() {
        let p = build_site_patch(-0x10);
        assert_eq!(
            p,
            [0xE9, 0xF0, 0xFF, 0xFF, 0xFF, 0x90, 0x90, 0x90, 0x90, 0x90]
        );
        assert_eq!(std::mem::size_of::<PadState>(), 28);
    }

    static SEEN_REAL: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn fake_get_state(reading: usize, state: *mut PadState) -> bool {
        // SAFETY: the test's own state.
        unsafe { (*state).buttons = 0x55 };
        reading != 0
    }

    unsafe extern "system" fn spy(reading: usize, state: *mut PadState, real: usize) -> bool {
        SEEN_REAL.store(real, Ordering::Relaxed);
        // SAFETY: `real` is `fake_get_state`, read by the thunk from the object's vtable.
        let ok = unsafe { std::mem::transmute::<usize, GetStateFn>(real)(reading, state) };
        // SAFETY: the test's own state.
        unsafe { (*state).buttons |= 0x0100 };
        ok
    }

    /// Runs the thunk as the title would reach it: `r12` the reading, `rcx` the reading, `rdx`
    /// the state, the reading's vtable slot `+0xb0` the real function; the thunk must call the
    /// target with the real function and come back to the code after the site.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn the_thunk_calls_the_target_with_the_real_function_and_comes_back() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // push r12; sub rsp, 0x20; mov r12, rcx
        let pro: [u8; 9] = [0x41, 0x54, 0x48, 0x83, 0xEC, 0x20, 0x49, 0x89, 0xCC];
        // add rsp, 0x20; pop r12; ret
        let epi: [u8; 7] = [0x48, 0x83, 0xC4, 0x20, 0x41, 0x5C, 0xC3];
        let mut vtable = [0usize; 0xB0 / 8 + 1];
        vtable[0xB0 / 8] = fake_get_state as GetStateFn as usize;
        let object = [vtable.as_ptr() as usize];
        let reading = object.as_ptr() as usize;
        // SAFETY: a fresh page of our own, then calling the code written there.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_EXECUTE_READWRITE,
            ) as usize;
            assert_ne!(page, 0);
            let thunk_len = build_thunk(0, 0).len();
            let back = page + pro.len() + thunk_len;
            let mut code = pro.to_vec();
            code.extend(build_thunk(spy as PadGetStateFn as usize, back));
            code.extend_from_slice(&epi);
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            let run: extern "C" fn(usize, *mut PadState) -> bool = std::mem::transmute(page);
            let mut state = PadState::default();
            assert!(run(reading, &mut state));
            assert_eq!(state.buttons, 0x55 | 0x0100);
            assert_eq!(
                SEEN_REAL.load(Ordering::Relaxed),
                fake_get_state as GetStateFn as usize
            );
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
    }
}

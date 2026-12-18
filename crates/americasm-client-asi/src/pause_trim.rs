//! The game's pause menu, trimmed for multiplayer: only Map and Settings stay. Game (the story's
//! saves), Store, Help and Photo Studio go. Emptying the Photo Studio button prompt at the
//! bottom of the menu is opt-in (`AMERICASM_PAUSE_TRIM_PROMPT=1`): with it, larp's menu came up
//! without its left column (logo and entries), and with keyboard prompts that prompt is not
//! shown anyway.
//!
//! The menu is built anew from its data each time it opens. Each entry is a UI panel with a data
//! id of its own (the same in every run) and the game's own "shown" bytes; with those cleared
//! before the list is laid out the game leaves the entry out: no gap, and it cannot be selected.
//! The panels' calls come through [`crate::ui_panels`] (shared with the settings tabs). The
//! Photo Studio prompt is a record of the menu's input prompts (action, label, input): emptied
//! before the menu takes it over, neither the prompt nor its button is there. The prompt class's
//! vtable is hooked here.
//!
//! The pause menu's mouse ([`crate::pause_mouse`]) counts 2 rows while entries are taken out.
//!
//! On by default in multiplayer, with every pattern of [`ResolvedPauseTrim`] resolved;
//! `AMERICASM_PAUSE_TRIM=0` turns it off. `AMERICASM_PAUSE_TRIM_ENTRIES=0` keeps the entries,
//! `AMERICASM_PAUSE_TRIM_PROMPT=1` empties the prompt too (its class is otherwise not
//! hooked), and `AMERICASM_PAUSE_TRIM_TRACE=1` logs each distinct panel id and prompt seen, per menu
//! opening.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use americasm_hook::{HookCriticality, HookSlot, ffi_guard_slot, register_hook};

use crate::discovery::ResolvedPauseTrim;
use crate::ui_panels::heap;

fn panel_hook_slot() -> &'static Arc<HookSlot> {
    static SLOT: OnceLock<Arc<HookSlot>> = OnceLock::new();
    SLOT.get_or_init(|| register_hook("asi::pause_trim_panel", HookCriticality::NonCritical))
}

/// Where a panel's "shown" bytes are (u16; 0 leaves the entry out of the list).
const PANEL_SHOWN: usize = 0x154;
/// The entries taken out (data ids), with names for the log.
const DROP: [(u64, &str); 4] = [
    (0x2455_b2a6_770f_1a11, "game"),
    (0x5575_29ee_770f_1a11, "store"),
    (0x8f20_3e8d_770f_1a11, "help"),
    (0xd59d_f070_770f_1a11, "photo_studio"),
];

/// Slots of the input prompt class's vtable: its constructor stores the next vptr (a base's) at
/// vtable + 0xe0.
const PROMPT_VT_SLOTS: usize = 28;
/// An input prompt's action, label, "has a label" and input (u32 each).
const PROMPT_ACTION: usize = 0x78;
const PROMPT_LABEL: usize = 0x88;
const PROMPT_LABELLED: usize = 0x8c;
const PROMPT_INPUT: usize = 0x98;
/// The Photo Studio prompt's action and label.
const PHOTO_STUDIO: (u32, u32) = (0x7b52_6a93, 0x343a_a933);

static INSTALLED: AtomicBool = AtomicBool::new(false);
/// The entries are taken out.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The Photo Studio prompt is emptied.
static PROMPT_ON: AtomicBool = AtomicBool::new(false);
static TRACING: AtomicBool = AtomicBool::new(false);
/// Some pause screen is up (from the runtime tick).
static MENU_UP: AtomicBool = AtomicBool::new(false);
/// The title's base and the two panel classes' vtables (absolute), for the trace.
static IMAGE: AtomicUsize = AtomicUsize::new(0);
static VT_PANEL: AtomicUsize = AtomicUsize::new(0);
static VT_HOLDER: AtomicUsize = AtomicUsize::new(0);
static REPORT: Mutex<Report> = Mutex::new(Report::new());
static TRACE: Mutex<Trace> = Mutex::new(Trace::new());

/// The menu's entries are taken out (installed and on).
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Installed (some part of it may be off).
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

/// The name of a pause menu entry that is taken out, by its data id.
pub fn dropped(id: u64) -> Option<&'static str> {
    DROP.iter().find(|d| d.0 == id).map(|d| d.1)
}

/// Whether an input prompt (action, label) is the Photo Studio's.
pub fn is_photo_studio_prompt(action: u32, label: u32) -> bool {
    (action, label) == PHOTO_STUDIO
}

/// What is on: (entries taken out, prompt emptied, trace).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Parts {
    pub entries: bool,
    pub prompt: bool,
    pub trace: bool,
}

impl Parts {
    /// From the environment (`AMERICASM_PAUSE_TRIM_ENTRIES=0`, `_PROMPT=1`, `_TRACE=1`).
    pub fn from_env() -> Self {
        let var = |n: &str| std::env::var(n).ok();
        Self::from_values(
            var("AMERICASM_PAUSE_TRIM_ENTRIES").as_deref(),
            var("AMERICASM_PAUSE_TRIM_PROMPT").as_deref(),
            var("AMERICASM_PAUSE_TRIM_TRACE").as_deref(),
        )
    }

    fn from_values(entries: Option<&str>, prompt: Option<&str>, trace: Option<&str>) -> Self {
        Self {
            entries: entries != Some("0"),
            prompt: prompt == Some("1"),
            trace: trace == Some("1"),
        }
    }
}

/// Takes the Photo Studio prompt out of the menu and has the pause menu's entries looked at (see
/// [`panel_called`]), as far as `parts` says. Returns the vtable slots watched. Called once the
/// title is attached, before the pause menu is first built.
///
/// # Safety
/// `image` must be the running title the addresses were resolved from.
pub unsafe fn install(image: usize, r: &ResolvedPauseTrim, parts: Parts) -> Result<usize, String> {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return Err("already installed".into());
    }
    IMAGE.store(image, Ordering::Relaxed);
    VT_PANEL.store(image + r.vtable_panel, Ordering::Relaxed);
    VT_HOLDER.store(image + r.vtable_holder_part, Ordering::Relaxed);
    TRACING.store(parts.trace, Ordering::Relaxed);
    // SAFETY: the caller's promise; the vtables were resolved from the running title.
    let mut n = unsafe {
        crate::ui_panels::hook_panels(image, image + r.vtable_panel, image + r.vtable_holder_part)?
    };
    if parts.prompt {
        // SAFETY: as above; the prompt class's vtable has `PROMPT_VT_SLOTS` slots.
        n += unsafe {
            crate::ui_panels::hook_vtable(
                image,
                image + r.vtable_input_prompt,
                PROMPT_VT_SLOTS,
                on_prompt_call,
            )?
        };
        PROMPT_ON.store(true, Ordering::Relaxed);
    }
    ACTIVE.store(parts.entries, Ordering::Relaxed);
    Ok(n)
}

/// A UI panel the game is calling, from [`crate::ui_panels`], with its data id: an entry taken
/// out is left out of the list, and any Pause Menu first-screen (`0x770f_1a11`) header emblem
/// panel has its `PART_NODE` opacity zeroed on frame 0 so our transparent AmericasM logo replaces
/// it cleanly with zero flash and zero layout collapse.
pub(crate) fn panel_called(id: u64, this: usize) {
    let tracing = TRACING.load(Ordering::Relaxed);
    let name = dropped(id).filter(|_| active());
    let check_logo = name.is_none()
        && (id & 0xFFFF_FFFF) == u64::from(crate::pause_ui::PAUSE_FIRST_SCREEN_HASH)
        && crate::pause_ui::pause_logo_hide_active();
    if name.is_none() && !tracing && !check_logo {
        return;
    }
    ffi_guard_slot(panel_hook_slot(), (), || {
        let shown = (this + PANEL_SHOWN) as *mut u16;
        if tracing {
            // SAFETY: a live panel the game is calling; all are 0x1c8 bytes or more.
            let (vt, was) = unsafe { ((this as *const usize).read(), shown.read()) };
            TRACE.lock().unwrap_or_else(|e| e.into_inner()).panel(
                id,
                this,
                vt,
                was,
                name.is_some(),
            );
        }
        if let Some(name) = name {
            // SAFETY: as above.
            unsafe { shown.write(0) };
            REPORT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hidden(this, name);
        } else if check_logo {
            let part_node_vt = crate::pause_ui::part_node_vtable_abs() as u64;
            if part_node_vt != 0
                && let Some(rect) = crate::pause_ui::read_part_layout_rect(this)
                && crate::pause_ui::is_pause_header_logo_rect(rect)
            {
                crate::pause_ui::register_pause_logo_panel(this, id, rect);
                let changed = crate::pause_ui::hide_part_node_tree_opacity(this, part_node_vt);
                if changed > 0 {
                    REPORT
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .hidden(this, "stock_logo");
                }
            }
        }
    });
}

/// Before each call on an input prompt: the Photo Studio's is emptied.
extern "system" fn on_prompt_call(slot: u32, this: usize) {
    // The game calls this on its UI thread: a panic must never unwind into it.
    americasm_hook::ffi_guard("asi::on_prompt_call", (), || prompt_called(slot, this));
}

fn prompt_called(slot: u32, this: usize) {
    if slot == 0 || !heap(this) {
        return;
    }
    let at = |o: usize| (this + o) as *mut u32;
    // SAFETY: a live prompt the game is calling; all are 0xa8 bytes.
    let (action, label) = unsafe { (at(PROMPT_ACTION).read(), at(PROMPT_LABEL).read()) };
    let empty = PROMPT_ON.load(Ordering::Relaxed) && is_photo_studio_prompt(action, label);
    if TRACING.load(Ordering::Relaxed) {
        // SAFETY: as above.
        let (labelled, input) = unsafe { (at(PROMPT_LABELLED).read(), at(PROMPT_INPUT).read()) };
        TRACE.lock().unwrap_or_else(|e| e.into_inner()).prompt(
            [action, label, labelled, input],
            this,
            empty,
        );
    }
    if !empty {
        return;
    }
    for o in [PROMPT_ACTION, PROMPT_LABEL, PROMPT_LABELLED, PROMPT_INPUT] {
        // SAFETY: as above.
        unsafe { at(o).write(0) };
    }
    REPORT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .hidden(this, "photo_studio_prompt");
}

/// Runtime tick: `menu_up` whether some pause screen is up. Logs what a menu build hid, once
/// the build is over, and the trace's new lines.
pub fn tick(menu_up: bool) {
    if !installed() {
        return;
    }
    MENU_UP.store(menu_up, Ordering::Relaxed);
    if TRACING.load(Ordering::Relaxed) {
        let lines = TRACE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tick(menu_up);
        for l in lines {
            crate::diag_log::log("pause_trim_trace", &l);
        }
    }
    let line = REPORT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tick(menu_up);
    if let Some(line) = line {
        crate::diag_log::log("pause_trim", &format!("menu built: hidden {line}"));
    }
}

/// Each distinct panel id and prompt (action, label) seen, one line each, with its class, shown
/// bytes and address. What was seen is forgotten when the menu closes, so the next opening's
/// build is logged in full (the HUD's panels again with it). Lines say whether a pause screen
/// was up when they were seen (`up`, as the last tick saw it: the build itself may come just
/// before).
#[derive(Debug)]
struct Trace {
    ids: Vec<u64>,
    prompts: Vec<(u32, u32)>,
    lines: Vec<String>,
    was_up: bool,
    opens: u32,
}

/// Most ids kept per menu opening (and lines per tick).
const TRACE_MAX: usize = 4096;

impl Trace {
    const fn new() -> Self {
        Self {
            ids: Vec::new(),
            prompts: Vec::new(),
            lines: Vec::new(),
            was_up: false,
            opens: 0,
        }
    }

    fn panel(&mut self, id: u64, this: usize, vt: usize, shown: u16, hid: bool) {
        if self.ids.len() >= TRACE_MAX || self.ids.contains(&id) {
            return;
        }
        self.ids.push(id);
        let class = if vt == VT_PANEL.load(Ordering::Relaxed) {
            "panel".to_owned()
        } else if vt == VT_HOLDER.load(Ordering::Relaxed) {
            "holder".to_owned()
        } else {
            format!("vt={:#x}", vt.wrapping_sub(IMAGE.load(Ordering::Relaxed)))
        };
        self.push(format!(
            "panel id={id:#018x} {class} shown={shown:#06x} this={this:#x} hid={hid}{}",
            dropped(id).map(|n| format!(" ({n})")).unwrap_or_default()
        ));
    }

    fn prompt(&mut self, [action, label, labelled, input]: [u32; 4], this: usize, emptied: bool) {
        if self.prompts.len() >= TRACE_MAX || self.prompts.contains(&(action, label)) {
            return;
        }
        self.prompts.push((action, label));
        self.push(format!(
            "prompt action={action:#010x} label={label:#010x} labelled={labelled:#x} \
             input={input:#x} this={this:#x} emptied={emptied}"
        ));
    }

    fn push(&mut self, line: String) {
        if self.lines.len() < TRACE_MAX {
            let up = MENU_UP.load(Ordering::Relaxed);
            self.lines.push(format!("up={} {line}", u8::from(up)));
        }
    }

    /// The lines to log now; the menu's opening and closing are marked, and closing forgets
    /// what was seen.
    fn tick(&mut self, menu_up: bool) -> Vec<String> {
        let mut out = std::mem::take(&mut self.lines);
        if menu_up && !self.was_up {
            self.opens += 1;
            out.push(format!("menu open #{}", self.opens));
        } else if !menu_up && self.was_up {
            self.ids.clear();
            self.prompts.clear();
            out.push(format!("menu closed #{} (seen ids forgotten)", self.opens));
        }
        self.was_up = menu_up;
        out
    }
}

/// What the menu builds hid, for one log line per build: the objects already counted (until the
/// menu closes), and the names not logged yet.
#[derive(Debug)]
struct Report {
    known: Vec<usize>,
    pending: Vec<&'static str>,
    /// Something was hidden since the last tick (the build is still going on).
    fresh: bool,
    was_up: bool,
}

impl Report {
    const fn new() -> Self {
        Self {
            known: Vec::new(),
            pending: Vec::new(),
            fresh: false,
            was_up: false,
        }
    }

    /// The object at `at` (`what`) was hidden; counted once.
    fn hidden(&mut self, at: usize, what: &'static str) {
        if self.known.contains(&at) {
            return;
        }
        if self.known.len() >= 64 {
            self.known.clear();
        }
        self.known.push(at);
        self.pending.push(what);
        self.fresh = true;
    }

    /// A tick: the names hidden, once nothing more was hidden for a whole tick. The menu closing
    /// forgets the objects counted (the next build makes new ones, maybe at the same places).
    fn tick(&mut self, menu_up: bool) -> Option<String> {
        if self.was_up && !menu_up {
            self.known.clear();
        }
        self.was_up = menu_up;
        if std::mem::take(&mut self.fresh) || self.pending.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.pending).join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_singleplayer_entries_are_dropped() {
        assert_eq!(dropped(0x2455_b2a6_770f_1a11), Some("game"));
        assert_eq!(dropped(0x5575_29ee_770f_1a11), Some("store"));
        assert_eq!(dropped(0x8f20_3e8d_770f_1a11), Some("help"));
        assert_eq!(dropped(0xd59d_f070_770f_1a11), Some("photo_studio"));
        // Map and Settings (their selected icons' ids, and another entry of the menu) stay.
        assert_eq!(dropped(0xe60b_1b93_770f_1a11), None);
        assert_eq!(dropped(0xc9f2_196a_770f_1a11), None);
        assert_eq!(dropped(0x7ea7_5d29_770f_1a11), None);
        // The same hash in another screen is another panel.
        assert_eq!(dropped(0x2455_b2a6_0000_0000), None);
    }

    #[test]
    fn only_the_photo_studio_prompt_matches() {
        assert!(is_photo_studio_prompt(0x7b52_6a93, 0x343a_a933));
        assert!(!is_photo_studio_prompt(0x7b52_6a93, 0xd7ed_7f0c));
        assert!(!is_photo_studio_prompt(0, 0x343a_a933));
        assert!(!is_photo_studio_prompt(0, 0));
    }

    #[test]
    fn a_panel_is_left_out_through_its_shown_bytes() {
        ACTIVE.store(true, Ordering::Relaxed);
        let mut panel = vec![0u64; 0x1d0 / 8];
        let at = panel.as_mut_ptr() as usize;
        let shown = |p: &[u64]| (p[PANEL_SHOWN / 8] >> 32) & 0xffff_ffff;
        for (id, want) in [
            (DROP[1].0, 0x6400_0000),
            (0x7ea7_5d29_770f_1a11, 0x6400_0101),
            // Only the exact id: the same low or high half is another panel.
            (DROP[1].0 & 0xffff_ffff, 0x6400_0101),
            (DROP[1].0 ^ (1 << 32), 0x6400_0101),
            (0, 0x6400_0101),
        ] {
            panel[0x80 / 8] = id;
            panel[PANEL_SHOWN / 8] = 0x6400_0101_0100_0000;
            panel_called(id, at);
            assert_eq!(shown(&panel), want);
        }
    }

    #[test]
    fn every_pattern_is_in_the_signatures_file() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../americasm-signatures.toml");
        let toml = std::fs::read_to_string(path).expect("americasm-signatures.toml");
        let mut map = std::collections::HashMap::new();
        for (i, name) in ResolvedPauseTrim::NAMES.iter().enumerate() {
            assert!(
                toml.contains(&format!("name = \"{name}\"")),
                "{name} missing"
            );
            map.insert((*name).to_owned(), 0x1000 * (i + 1));
        }
        let r = ResolvedPauseTrim::from_symbol_map(&map).unwrap();
        assert_eq!(
            (r.vtable_panel, r.vtable_holder_part, r.vtable_input_prompt),
            (0x1000, 0x2000, 0x3000)
        );
        map.remove("vtable_ui_input_prompt");
        assert_eq!(ResolvedPauseTrim::from_symbol_map(&map), None);
    }

    #[test]
    fn the_parts_come_from_the_environment() {
        let all = Parts::from_values(None, None, None);
        assert_eq!(
            all,
            Parts {
                entries: true,
                prompt: false,
                trace: false
            }
        );
        let p = Parts::from_values(Some("0"), Some("1"), Some("1"));
        assert!(!p.entries && p.prompt && p.trace);
        let p = Parts::from_values(Some("1"), Some("0"), Some("0"));
        assert!(p.entries && !p.prompt && !p.trace);
    }

    #[test]
    fn the_trace_logs_each_id_once_per_opening() {
        let mut t = Trace::new();
        t.panel(0x11, 0x2_0000_0000, 0, 0x0101, false);
        t.panel(0x11, 0x2_0000_0008, 0, 0x0101, false);
        t.prompt([1, 2, 1, 3], 0x2_0000_0100, false);
        t.prompt([1, 2, 1, 3], 0x2_0000_0100, false);
        let lines = t.tick(true);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("id=0x0000000000000011"));
        assert!(lines[1].contains("action=0x00000001 label=0x00000002"));
        assert_eq!(lines[2], "menu open #1");
        t.panel(0x11, 0x2_0000_0000, 0, 0, false);
        assert!(t.tick(true).is_empty());
        assert_eq!(t.tick(false), vec!["menu closed #1 (seen ids forgotten)"]);
        t.panel(0x11, 0x2_0000_0000, 0, 0, true);
        assert_eq!(t.tick(false).len(), 1);
    }

    #[test]
    fn one_line_per_menu_build() {
        let mut r = Report::new();
        assert_eq!(r.tick(true), None);
        r.hidden(0x100, "game");
        r.hidden(0x200, "store");
        // Still building.
        assert_eq!(r.tick(true), None);
        r.hidden(0x100, "game");
        r.hidden(0x300, "help");
        assert_eq!(r.tick(true), None);
        assert_eq!(r.tick(true), Some("game,store,help".to_owned()));
        // The same panels called again: nothing new.
        r.hidden(0x100, "game");
        assert_eq!(r.tick(true), None);
        assert_eq!(r.tick(true), None);
        // Closed and opened again: a new build, maybe at the same places.
        assert_eq!(r.tick(false), None);
        r.hidden(0x100, "game");
        assert_eq!(r.tick(true), None);
        assert_eq!(r.tick(true), Some("game".to_owned()));
    }
}

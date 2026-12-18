//! The mouse on the game's pause menu (its first screen, the list of entries): the pointer over
//! an entry selects it, a left click picks it, a right click goes back.
//!
//! The menu knows only the pad, so the mouse becomes pad presses: up or down until the selection
//! is on the entry under the pointer, then A to pick it, B to go back. The menu does not say
//! where its selection is, so it is followed here: it opens on the first entry, every up or down
//! the player presses (keyboard through larp, or a pad) moves it, and so do our own presses.
//! Coming back from an entry (the map, the settings) the selection stays on that entry.
//!
//! Platform-free; the pad hook ([`crate::pad_input`]) feeds it.

/// Pad buttons (GameInput's gamepad state).
pub const BTN_A: u32 = 0x0004;
pub const BTN_B: u32 = 0x0008;
pub const BTN_UP: u32 = 0x0040;
pub const BTN_DOWN: u32 = 0x0080;

/// The menu is laid out for a 3840 x 2160 screen, scaled to the window (letter-boxed to 16:9).
const LAYOUT_W: f32 = 3840.0;
const LAYOUT_H: f32 = 2160.0;
/// Entry rows in layout pixels: left edge, width, first row's top, row pitch, row height
/// (measured on build b99f876b).
const ROW_X: f32 = 64.0;
const ROW_W: f32 = 960.0;
const ROW_Y: f32 = 448.0;
const ROW_PITCH: f32 = 144.0;
const ROW_H: f32 = 96.0;

/// Entries the menu shows by default (`AMERICASM_PAUSE_MOUSE_ROWS` changes it).
pub const DEFAULT_ROWS: usize = 6;
/// Entries the trimmed menu shows (Map, Settings; see [`crate::pause_trim`]).
pub const TRIMMED_ROWS: usize = 2;

/// The entries the menu shows: the count set by `AMERICASM_PAUSE_MOUSE_ROWS` (`set`, 0 when
/// none), else 2 while the menu is trimmed, else [`DEFAULT_ROWS`].
pub fn menu_rows(set: usize, trimmed: bool) -> usize {
    match set {
        0 if trimmed => TRIMMED_ROWS,
        0 => DEFAULT_ROWS,
        n => n,
    }
}

/// A pad button the player held counts as pressed again only after this long unseen (ms). One
/// frame can read several devices (larp's keyboard pad, a real pad), so a held button is seen
/// several times a frame and a release is a gap of at least one frame.
const RELEASE_MS: u64 = 40;

/// A point of the window (`w` x `h` pixels) in layout coordinates.
pub fn to_layout(x: f32, y: f32, w: f32, h: f32) -> Option<(f32, f32)> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (w / LAYOUT_W).min(h / LAYOUT_H);
    let (ox, oy) = ((w - LAYOUT_W * scale) / 2.0, (h - LAYOUT_H * scale) / 2.0);
    Some(((x - ox) / scale, (y - oy) / scale))
}

/// Our "Report a bug" button on the pause menu's first screen, in layout pixels (x, y, w, h):
/// bottom of the left rail, under the game's own entries. The overlay draws it
/// ([`bug_button_rect`]) and a left click on it closes the menu and opens the `F8` console on a
/// `bug ` line.
pub const BUG_BUTTON: (f32, f32, f32, f32) = (64.0, 1890.0, 960.0, 110.0);

/// [`BUG_BUTTON`] in a `w` x `h` surface (window or overlay canvas), letter-boxed like the menu.
pub fn bug_button_rect(w: f32, h: f32) -> Option<(f32, f32, f32, f32)> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (w / LAYOUT_W).min(h / LAYOUT_H);
    let (ox, oy) = ((w - LAYOUT_W * scale) / 2.0, (h - LAYOUT_H * scale) / 2.0);
    let (x, y, bw, bh) = BUG_BUTTON;
    Some((ox + x * scale, oy + y * scale, bw * scale, bh * scale))
}

/// The pointer is on the "Report a bug" button.
pub fn on_bug_button(p: &Pointer) -> bool {
    to_layout(p.x, p.y, p.w, p.h).is_some_and(|(lx, ly)| {
        let (x, y, w, h) = BUG_BUTTON;
        lx >= x && lx < x + w && ly >= y && ly < y + h
    })
}

/// The entry row under a layout point, out of `rows`. The gap between two rows counts for the
/// nearer one.
pub fn row_at(lx: f32, ly: f32, rows: usize) -> Option<usize> {
    if !(ROW_X..ROW_X + ROW_W).contains(&lx) {
        return None;
    }
    let gap = (ROW_PITCH - ROW_H) / 2.0;
    let rel = ly - (ROW_Y - gap);
    if rel < 0.0 {
        return None;
    }
    let i = (rel / ROW_PITCH) as usize;
    (i < rows).then_some(i)
}

/// The pad presses that move the selection from row `from` to `to` (straight there, never
/// round the end of the list, so it works whether the list wraps or not), then A when `pick`.
pub fn moves(from: usize, to: usize, pick: bool) -> Vec<u32> {
    let mut p = if to >= from {
        vec![BTN_DOWN; to - from]
    } else {
        vec![BTN_UP; from - to]
    };
    if pick {
        p.push(BTN_A);
    }
    p
}

/// The mouse at one pad reading: pointer in window pixels, the window's client size, buttons.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pointer {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub left: bool,
    pub right: bool,
}

/// What the mouse asks of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// The pointer moved onto `row`: these presses move the selection there.
    Hover { row: usize, taps: Vec<u32> },
    /// A left click on `row`: these presses move there and pick it.
    Pick { row: usize, taps: Vec<u32> },
    /// A right click: B.
    Back,
}

/// Follows the menu's selection and turns the mouse into presses.
#[derive(Debug, Default)]
pub struct PauseMouse {
    /// Some pause screen (menu, map, settings) is up: while it is, the selection is kept.
    pause_up: bool,
    /// The first screen was up at the last reading.
    first_up: bool,
    /// Whether the pause menu owned the mouse on the previous reading.
    mouse_owned: bool,
    /// Where the selection is.
    sel: usize,
    /// The row under the pointer at the last reading.
    hover: Option<usize>,
    prev_left: bool,
    prev_right: bool,
    /// Targeted row reserved by a left click while synthetic navigation taps were still pending.
    pending_pick: Option<usize>,
    /// Right-click Back reserved while synthetic navigation taps were still pending.
    pending_back: bool,
    /// When up and down were last seen held, in ms.
    up_seen: Option<u64>,
    down_seen: Option<u64>,
}

impl PauseMouse {
    /// Where the selection is believed to be.
    pub fn selected(&self) -> usize {
        self.sel
    }

    /// One pad reading. `pause_up`: some pause screen is up; `first`: its first screen (the
    /// entry list) is; `rows`: the entries it shows; `pad`: the buttons the player holds (before
    /// ours); `mouse`: the pointer, `None` when the mouse is not ours now; `idle`: none of our
    /// presses is still pending.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        pause_up: bool,
        first: bool,
        rows: usize,
        pad: u32,
        now_ms: u64,
        mouse: Option<Pointer>,
        idle: bool,
    ) -> Option<Act> {
        if !pause_up {
            *self = Self::default();
            return None;
        }
        self.pause_up = true;
        let rows = rows.max(1);
        let opened = first && !self.first_up;
        self.first_up = first;
        if !first {
            self.mouse_owned = false;
            self.hover = None;
            self.pending_pick = None;
            self.pending_back = false;
            self.up_seen = None;
            self.down_seen = None;
            return None;
        }
        self.sel = self.sel.min(rows - 1);

        // The player's own presses move the selection (the list wraps round).
        if Self::pressed(&mut self.up_seen, pad & BTN_UP != 0, now_ms) {
            self.sel = (self.sel + rows - 1) % rows;
        }
        if Self::pressed(&mut self.down_seen, pad & BTN_DOWN != 0, now_ms) {
            self.sel = (self.sel + 1) % rows;
        }

        let Some(m) = mouse else {
            self.mouse_owned = false;
            self.hover = None;
            self.pending_pick = None;
            self.pending_back = false;
            return None;
        };
        let gained_owner = opened || !self.mouse_owned;
        self.mouse_owned = true;
        let (left_down, right_down) = (m.left && !self.prev_left, m.right && !self.prev_right);
        self.prev_left = m.left;
        self.prev_right = m.right;
        let row = to_layout(m.x, m.y, m.w, m.h).and_then(|(lx, ly)| row_at(lx, ly, rows));
        if gained_owner {
            // A button held as the menu opened or regained mouse ownership is not a click on it,
            // and where the pointer already rests is not a move onto an entry.
            self.hover = row;
            self.pending_pick = None;
            self.pending_back = false;
            return None;
        }
        if !idle {
            // Reserve a click for the targeted row (or right-click back) until pending taps finish.
            if right_down {
                self.pending_back = true;
                self.pending_pick = None;
            } else if left_down && let Some(r) = row {
                self.pending_pick = Some(r);
                self.pending_back = false;
            }
            return None;
        }
        if right_down || std::mem::take(&mut self.pending_back) {
            self.pending_pick = None;
            return Some(Act::Back);
        }
        let reserved = self.pending_pick.take().filter(|&r| r < rows);
        let pick_row = if left_down { row.or(reserved) } else { reserved };
        if let Some(r) = pick_row {
            let taps = moves(self.sel, r, true);
            self.sel = r;
            self.hover = Some(r);
            return Some(Act::Pick { row: r, taps });
        }
        if row != self.hover {
            self.hover = row;
            if let Some(r) = row
                && r != self.sel
            {
                let taps = moves(self.sel, r, false);
                self.sel = r;
                return Some(Act::Hover { row: r, taps });
            }
        }
        None
    }

    /// A button seen held now counts as a press when it was not seen for [`RELEASE_MS`].
    fn pressed(seen: &mut Option<u64>, down: bool, now_ms: u64) -> bool {
        if !down {
            return false;
        }
        let fresh = seen.is_none_or(|t| now_ms.saturating_sub(t) >= RELEASE_MS);
        *seen = Some(now_ms);
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_button_is_below_the_entries_and_hit_in_window_pixels() {
        // 1920x1080: layout scale 0.5, no letter-box.
        let (x, y, w, h) = bug_button_rect(1920.0, 1080.0).unwrap();
        assert_eq!((x, y, w, h), (32.0, 945.0, 480.0, 55.0));
        let p = |px: f32, py: f32| Pointer {
            x: px,
            y: py,
            w: 1920.0,
            h: 1080.0,
            ..Pointer::default()
        };
        assert!(on_bug_button(&p(100.0, 970.0)));
        assert!(!on_bug_button(&p(100.0, 900.0)));
        assert!(!on_bug_button(&p(600.0, 970.0)));
        // Never over an entry row.
        assert!(BUG_BUTTON.1 > ROW_Y + ROW_PITCH * (DEFAULT_ROWS as f32) + ROW_H);
    }

    /// A 1920 x 1080 pointer at layout point (`lx`, `ly`).
    fn at(lx: f32, ly: f32, left: bool, right: bool) -> Option<Pointer> {
        Some(Pointer {
            x: lx / 2.0,
            y: ly / 2.0,
            w: 1920.0,
            h: 1080.0,
            left,
            right,
        })
    }

    /// The layout y of the middle of `row`.
    fn row_y(row: usize) -> f32 {
        ROW_Y + ROW_H / 2.0 + ROW_PITCH * row as f32
    }

    #[test]
    fn window_points_map_to_rows() {
        let (lx, ly) = to_layout(100.0, 250.0, 1920.0, 1080.0).unwrap();
        assert_eq!((lx, ly), (200.0, 500.0));
        assert_eq!(row_at(lx, ly, 2), Some(0));
        let (lx, ly) = to_layout(100.0, 300.0, 1920.0, 1080.0).unwrap();
        assert_eq!(row_at(lx, ly, 2), Some(1));
        assert_eq!(row_at(lx, ly, 1), None);
        assert_eq!(row_at(1500.0, 500.0, 6), None);
        assert_eq!(row_at(200.0, 300.0, 6), None);
        // A wider window: bars left and right.
        let (lx, _) = to_layout(240.0, 0.0, 2400.0, 1080.0).unwrap();
        assert_eq!(lx, 0.0);
        assert_eq!(to_layout(1.0, 1.0, 0.0, 1080.0), None);
    }

    #[test]
    fn the_trimmed_menu_has_two_rows_unless_set() {
        assert_eq!(menu_rows(0, false), DEFAULT_ROWS);
        assert_eq!(menu_rows(0, true), 2);
        assert_eq!(menu_rows(4, true), 4);
        assert_eq!(menu_rows(3, false), 3);
    }

    #[test]
    fn two_rows_wrap_round() {
        let mut m = PauseMouse::default();
        m.step(true, true, 2, BTN_DOWN, 0, None, true);
        assert_eq!(m.selected(), 1);
        m.step(true, true, 2, BTN_DOWN, 100, None, true);
        assert_eq!(m.selected(), 0);
        m.step(true, true, 2, BTN_UP, 200, None, true);
        assert_eq!(m.selected(), 1);
        // The pointer below Settings is on no entry.
        let a = m.step(
            true,
            true,
            2,
            0,
            300,
            at(200.0, row_y(2), false, false),
            true,
        );
        assert_eq!(a, None);
        let a = m.step(
            true,
            true,
            2,
            0,
            316,
            at(200.0, row_y(0), true, false),
            true,
        );
        assert_eq!(
            a,
            Some(Act::Pick {
                row: 0,
                taps: vec![BTN_UP, BTN_A]
            })
        );
    }

    #[test]
    fn moves_go_straight_to_the_row() {
        assert_eq!(moves(0, 0, true), vec![BTN_A]);
        assert_eq!(moves(0, 2, true), vec![BTN_DOWN, BTN_DOWN, BTN_A]);
        assert_eq!(moves(4, 1, false), vec![BTN_UP, BTN_UP, BTN_UP]);
    }

    #[test]
    fn a_click_picks_the_row_from_where_the_selection_is() {
        let mut m = PauseMouse::default();
        assert_eq!(
            m.step(true, true, 6, 0, 0, at(200.0, 300.0, false, false), true),
            None
        );
        let a = m.step(
            true,
            true,
            6,
            0,
            16,
            at(200.0, row_y(3), false, false),
            true,
        );
        assert_eq!(
            a,
            Some(Act::Hover {
                row: 3,
                taps: vec![BTN_DOWN; 3]
            })
        );
        let a = m.step(true, true, 6, 0, 32, at(200.0, row_y(1), true, false), true);
        assert_eq!(
            a,
            Some(Act::Pick {
                row: 1,
                taps: vec![BTN_UP, BTN_UP, BTN_A]
            })
        );
        assert_eq!(m.selected(), 1);
        // Held, it does not pick again.
        assert_eq!(
            m.step(true, true, 6, 0, 48, at(200.0, row_y(1), true, false), true),
            None
        );
    }

    #[test]
    fn the_players_presses_move_the_selection_once_per_press() {
        let mut m = PauseMouse::default();
        m.step(true, true, 6, 0, 0, None, true);
        // Down held for 100 ms, read by two devices a frame.
        for t in 1..=12u64 {
            m.step(true, true, 6, BTN_DOWN, t * 8, None, true);
        }
        assert_eq!(m.selected(), 1);
        for t in 13..=20u64 {
            m.step(true, true, 6, 0, t * 8, None, true);
        }
        m.step(true, true, 6, BTN_DOWN, 200, None, true);
        assert_eq!(m.selected(), 2);
        // Up from the top wraps round.
        let mut m = PauseMouse::default();
        m.step(true, true, 6, BTN_UP, 0, None, true);
        assert_eq!(m.selected(), 5);
    }

    #[test]
    fn the_selection_stays_on_the_entry_through_its_screen() {
        let mut m = PauseMouse::default();
        m.step(true, true, 6, 0, 0, at(200.0, row_y(0), false, false), true);
        m.step(true, true, 6, 0, 16, at(200.0, row_y(2), true, false), true);
        // The entry's screen (the map), then back.
        m.step(
            true,
            false,
            6,
            0,
            32,
            at(200.0, row_y(2), false, false),
            true,
        );
        assert_eq!(m.selected(), 2);
        m.step(
            true,
            true,
            6,
            0,
            48,
            at(200.0, row_y(2), false, false),
            true,
        );
        assert_eq!(m.selected(), 2);
        // The pause menu closed: it opens on the first entry again.
        m.step(false, false, 6, 0, 64, None, true);
        assert_eq!(m.selected(), 0);
    }

    #[test]
    fn a_button_held_at_opening_is_no_click_and_right_goes_back() {
        let mut m = PauseMouse::default();
        assert_eq!(
            m.step(true, true, 6, 0, 0, at(200.0, row_y(2), true, false), true),
            None
        );
        assert_eq!(
            m.step(true, true, 6, 0, 16, at(200.0, row_y(2), true, false), true),
            None
        );
        assert_eq!(m.selected(), 0);
        assert_eq!(
            m.step(true, true, 6, 0, 32, at(200.0, row_y(2), false, true), true),
            Some(Act::Back)
        );
    }

    #[test]
    fn nothing_is_pressed_while_presses_are_pending() {
        let mut m = PauseMouse::default();
        m.step(true, true, 6, 0, 0, at(200.0, 300.0, false, false), true);
        assert_eq!(
            m.step(
                true,
                true,
                6,
                0,
                16,
                at(200.0, row_y(1), true, false),
                false
            ),
            None
        );
        assert_eq!(m.selected(), 0);
    }

    #[test]
    fn u13_click_during_pending_hover_is_reserved_for_targeted_row() {
        let mut m = PauseMouse::default();
        // Menu opens with pointer off-row.
        assert_eq!(
            m.step(true, true, 6, 0, 0, at(200.0, 300.0, false, false), true),
            None
        );
        // Hover onto row 3 queues 3 DOWN taps.
        assert_eq!(
            m.step(true, true, 6, 0, 16, at(200.0, row_y(3), false, false), true),
            Some(Act::Hover {
                row: 3,
                taps: vec![BTN_DOWN; 3],
            })
        );
        // Immediately click row 3 while hover taps are still pending (`idle = false`).
        assert_eq!(
            m.step(true, true, 6, 0, 32, at(200.0, row_y(3), true, false), false),
            None
        );
        // Mouse released and drifts off-row before the hover taps finish.
        assert_eq!(
            m.step(true, true, 6, 0, 48, at(200.0, 300.0, false, false), false),
            None
        );
        // Once taps finish (`idle = true`), the reserved click on row 3 must fire.
        assert_eq!(
            m.step(true, true, 6, 0, 500, at(200.0, 300.0, false, false), true),
            Some(Act::Pick {
                row: 3,
                taps: vec![BTN_A],
            })
        );
        assert_eq!(m.selected(), 3);
    }

    #[test]
    fn u13_owner_loss_clears_reserved_click_and_ignores_held_button_on_return() {
        let mut m = PauseMouse::default();
        m.step(true, true, 6, 0, 0, at(200.0, 300.0, false, false), true);
        m.step(true, true, 6, 0, 16, at(200.0, row_y(2), false, false), true);
        // Click row 2 while pending.
        assert_eq!(
            m.step(true, true, 6, 0, 32, at(200.0, row_y(2), true, false), false),
            None
        );
        // Overlay / NUI / Alt-Tab takes ownership (`mouse = None`).
        assert_eq!(m.step(true, true, 6, 0, 48, None, true), None);
        // Mouse returns with left button still held: must NOT fire the stale click or a new pick.
        assert_eq!(
            m.step(true, true, 6, 0, 64, at(200.0, row_y(2), true, false), true),
            None
        );

        // Even when left was up before owner loss, returning with left already held must not click.
        assert_eq!(
            m.step(true, true, 6, 0, 80, at(200.0, row_y(2), false, false), true),
            None
        );
        assert_eq!(m.step(true, true, 6, 0, 96, None, true), None);
        assert_eq!(
            m.step(true, true, 6, 0, 112, at(200.0, row_y(1), true, false), true),
            None
        );
    }

    #[test]
    fn u13_reserved_click_targets_different_row_and_right_click_back() {
        let mut m = PauseMouse::default();
        m.step(true, true, 6, 0, 0, at(200.0, 300.0, false, false), true);
        // Hover row 3 -> queues 3 DOWN taps (`sel` is now 3).
        assert!(matches!(
            m.step(true, true, 6, 0, 16, at(200.0, row_y(3), false, false), true),
            Some(Act::Hover { row: 3, .. })
        ));
        // Click row 1 while pending (`idle = false`), then release.
        assert_eq!(
            m.step(true, true, 6, 0, 32, at(200.0, row_y(1), true, false), false),
            None
        );
        // Once idle, must move UP 2 from row 3 to row 1 and press A.
        assert_eq!(
            m.step(true, true, 6, 0, 500, at(200.0, row_y(1), false, false), true),
            Some(Act::Pick {
                row: 1,
                taps: vec![BTN_UP, BTN_UP, BTN_A],
            })
        );
        assert_eq!(m.selected(), 1);
        // Right-click while pending reserves Back.
        assert_eq!(
            m.step(true, true, 6, 0, 520, at(200.0, row_y(1), false, true), false),
            None
        );
        assert_eq!(
            m.step(true, true, 6, 0, 700, at(200.0, row_y(1), false, false), true),
            Some(Act::Back)
        );
    }
}

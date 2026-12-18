//! Mouse look sensitivity in multiplayer, set with the game's own sliders.
//!
//! larp turns the camera straight from Raw Input mouse counts (its direct camera hook: a fixed
//! 0.0015 rad per count times the `sensitivity` in larp's `controls.ini`). The game's own
//! Pause > Settings > Controller sliders (Horizontal/Vertical Look and Aim Sensitivity, 0 to 14,
//! default 7) only shape the gamepad stick: measured live, the mouse camera turned 181 deg/s
//! with Horizontal Look at 14, the same as at 7.
//!
//! This module makes those sliders work for the mouse. It scales the relative movement larp reads
//! through `GetRawInputData` (the host executable's import), per axis, so it acts like larp's own
//! sensitivity: on foot, in vehicles and in the stick-drag puzzles. Sub-count remainders are
//! carried, so slow movement is not lost at low settings and stays smooth at high ones. While the
//! player holds the aim button with a weapon in hand on foot, the Aim sliders apply instead.
//! The game keeps the sliders in its own profile save, so each player's choice persists.
//!
//! `AMERICASM_MOUSE_SENS` and `AMERICASM_AIM_SENS` (plain multipliers) override the sliders, and
//! `AMERICASM_MOUSE_SENS_HOOK=0` leaves the mouse untouched.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::discovery::{ResolvedCombatVehicleSync, is_readable_range};

/// Lowest and highest multiplier the hook applies.
pub const MIN_MULT: f32 = 0.1;
pub const MAX_MULT: f32 = 10.0;

/// Slider default and top position of the game's look and aim sensitivity options.
pub const SLIDER_DEFAULT: u32 = 7;
pub const SLIDER_MAX: u32 = 14;
/// Multiplier per slider step: 0 is about 0.30x, 7 is 1x (singleplayer speed), 14 about 3.4x.
pub const STEP: f32 = 1.19;

/// The four sensitivity sliders in the settings block, in menu order (u32 each): horizontal look,
/// vertical look, horizontal aim, vertical aim. Look and aim acceleration follow at +0x198.
const SLIDERS_OFF: usize = 0x188;
/// The settings object sits at `+8` of the global; its vtable slot 9 returns the settings block
/// (the same path as [`crate::minimap`]).
const SETTINGS_OBJ_OFF: usize = 8;
const SETTINGS_BLOCK_VFUNC_OFF: usize = 0x48;

const ONE: u32 = 0x3F80_0000;
static ORIG_GET_RAW_INPUT_DATA: AtomicUsize = AtomicUsize::new(0);
/// `f32` bits of the look multipliers per axis (1.0 = larp unchanged).
static LOOK_X: AtomicU32 = AtomicU32::new(ONE);
static LOOK_Y: AtomicU32 = AtomicU32::new(ONE);
/// `f32` bits of the aim multipliers, used while [`ARMED_ON_FOOT`] and the aim button is held.
static AIM_X: AtomicU32 = AtomicU32::new(ONE);
static AIM_Y: AtomicU32 = AtomicU32::new(ONE);
/// Runtime tick: the local player is on foot with a weapon in hand and owns the mouse.
static ARMED_ON_FOOT: AtomicBool = AtomicBool::new(false);
/// Set once the environment fixed the multipliers: the sliders no longer change them.
static ENV_OVERRIDE: AtomicBool = AtomicBool::new(false);
/// Last slider values applied, packed one byte each (`u32::MAX` before the first read).
static LAST_SLIDERS: AtomicU32 = AtomicU32::new(u32::MAX);
/// Mouse reports scaled since install (diagnostics).
pub static SCALED_REPORTS: AtomicU64 = AtomicU64::new(0);
/// Mouse reports whose movement was dropped because the pause menu, map or settings were open.
pub static PAUSED_DROPPED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Sub-count remainder per axis, kept on the thread that reads Raw Input.
    static CARRY: Cell<[f64; 2]> = const { Cell::new([0.0, 0.0]) };
}

const RID_INPUT: u32 = 0x1000_0003;
const RIM_TYPEMOUSE: u32 = 0;
const MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;
/// `RAWINPUTHEADER` (24 bytes on x64) followed by `RAWMOUSE` (24 bytes).
const RAWINPUT_MOUSE_LEN: usize = 48;
const OFF_USFLAGS: usize = 24;
const OFF_LAST_X: usize = 36;
const OFF_LAST_Y: usize = 40;

type GetRawInputDataFn =
    unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut u32, u32) -> u32;

/// Multipliers per axis, look and aim.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Multipliers {
    pub look: [f32; 2],
    pub aim: [f32; 2],
}

/// Clamps a multiplier into [`MIN_MULT`]..=[`MAX_MULT`]; anything not finite becomes 1.0.
pub fn clamp_mult(m: f32) -> f32 {
    if m.is_finite() {
        m.clamp(MIN_MULT, MAX_MULT)
    } else {
        1.0
    }
}

/// A sensitivity slider position to a mouse multiplier: the default gives 1.0, each step above
/// multiplies by [`STEP`], each step below divides.
pub fn slider_multiplier(slider: u32) -> f32 {
    let steps = slider.min(SLIDER_MAX) as i32 - SLIDER_DEFAULT as i32;
    clamp_mult(STEP.powi(steps))
}

/// The four sliders (h look, v look, h aim, v aim) to multipliers.
pub fn multipliers_from_sliders(s: [u32; 4]) -> Multipliers {
    Multipliers {
        look: [slider_multiplier(s[0]), slider_multiplier(s[1])],
        aim: [slider_multiplier(s[2]), slider_multiplier(s[3])],
    }
}

/// Sets the multipliers the hook applies.
pub fn set_multipliers(m: Multipliers) {
    LOOK_X.store(clamp_mult(m.look[0]).to_bits(), Ordering::Release);
    LOOK_Y.store(clamp_mult(m.look[1]).to_bits(), Ordering::Release);
    AIM_X.store(clamp_mult(m.aim[0]).to_bits(), Ordering::Release);
    AIM_Y.store(clamp_mult(m.aim[1]).to_bits(), Ordering::Release);
}

/// The multipliers in force.
pub fn multipliers() -> Multipliers {
    let f = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Acquire));
    Multipliers {
        look: [f(&LOOK_X), f(&LOOK_Y)],
        aim: [f(&AIM_X), f(&AIM_Y)],
    }
}

/// Reads `AMERICASM_MOUSE_SENS` (look) and `AMERICASM_AIM_SENS` (aim, defaults to the look
/// value). Returns the multipliers when either is set; the sliders are ignored from then on.
pub fn apply_env_override() -> Option<Multipliers> {
    let read = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
    };
    let look = read("AMERICASM_MOUSE_SENS");
    let aim = read("AMERICASM_AIM_SENS");
    if look.is_none() && aim.is_none() {
        return None;
    }
    let look = look.unwrap_or(1.0);
    let aim = aim.unwrap_or(look);
    set_multipliers(Multipliers {
        look: [look, look],
        aim: [aim, aim],
    });
    ENV_OVERRIDE.store(true, Ordering::Release);
    Some(multipliers())
}

/// Runtime tick: whether the aim multiplier may apply (weapon in hand, on foot, gameplay owns
/// the mouse). The aim button itself is read per mouse report.
pub fn set_armed_on_foot(armed: bool) {
    ARMED_ON_FOOT.store(armed, Ordering::Release);
}

/// Scales one relative mouse report per axis, carrying the sub-count remainder in `carry`.
pub fn scale_with_carry(dx: i32, dy: i32, mult: [f64; 2], carry: &mut [f64; 2]) -> (i32, i32) {
    let mut out = [0i32; 2];
    for (axis, d) in [dx, dy].into_iter().enumerate() {
        let v = f64::from(d) * mult[axis] + carry[axis];
        let whole = v.trunc();
        carry[axis] = v - whole;
        out[axis] = whole.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    }
    (out[0], out[1])
}

fn read_ptr(addr: usize) -> Option<usize> {
    if !is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: the 8 bytes were checked readable just above.
    let v = unsafe { (addr as *const usize).read_unaligned() };
    (v >= 0x10000).then_some(v)
}

/// Reads the four sensitivity sliders from the game's live settings block.
///
/// # Safety
/// Main thread only, inside the script tick (calls the settings object's own getter).
pub unsafe fn read_sliders(base: usize, cv: &ResolvedCombatVehicleSync) -> Option<[u32; 4]> {
    let global = read_ptr(base + cv.game_settings_global?)?;
    let obj = read_ptr(global + SETTINGS_OBJ_OFF)?;
    let get = read_ptr(read_ptr(obj)? + SETTINGS_BLOCK_VFUNC_OFF)?;
    if get < base {
        return None;
    }
    type GetBlockFn = unsafe extern "C" fn(usize) -> usize;
    // SAFETY: the settings object's own getter, called the way the game calls it.
    let get_block: GetBlockFn = unsafe { std::mem::transmute(get) };
    // SAFETY: main thread; `obj` is the live settings object read just above.
    let block = unsafe { get_block(obj) };
    let at = block.checked_add(SLIDERS_OFF)?;
    if block < 0x10000 || !is_readable_range(at, 16) {
        return None;
    }
    // SAFETY: four u32 fields of the live settings block, checked readable just above.
    let s: [u32; 4] = unsafe { (at as *const [u32; 4]).read_unaligned() };
    s.iter().all(|&v| v <= SLIDER_MAX).then_some(s)
}

/// Script tick: applies the game's sliders to the mouse. Returns the sliders when they changed
/// (for the log).
///
/// # Safety
/// Main thread only, inside the script tick.
pub unsafe fn tick(base: usize, cv: &ResolvedCombatVehicleSync) -> Option<[u32; 4]> {
    if ENV_OVERRIDE.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: forwarded caller contract.
    let s = unsafe { read_sliders(base, cv) }?;
    let packed = u32::from_le_bytes(s.map(|v| v as u8));
    if LAST_SLIDERS.swap(packed, Ordering::AcqRel) == packed {
        return None;
    }
    set_multipliers(multipliers_from_sliders(s));
    Some(s)
}

#[cfg(windows)]
fn aim_button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_RBUTTON: i32 = 0x02;
    // SAFETY: plain Win32 call; mouse buttons are never filtered by `input_gate`.
    (unsafe { GetAsyncKeyState(VK_RBUTTON) } as u16 & 0x8000) != 0
}

#[cfg(not(windows))]
fn aim_button_down() -> bool {
    false
}

fn current_mult() -> [f32; 2] {
    let m = multipliers();
    if ARMED_ON_FOOT.load(Ordering::Acquire) && aim_button_down() {
        m.aim
    } else {
        m.look
    }
}

/// Mouse movement since [`take_script_mouse`] last ran, in raw counts before any scaling.
static SCRIPT_MOUSE_X: AtomicI32 = AtomicI32::new(0);
static SCRIPT_MOUSE_Y: AtomicI32 = AtomicI32::new(0);

/// The mouse movement client scripts read on their look axes since the last call (counts,
/// right and down positive). Nothing is counted while the pause menu, map or settings are open.
pub fn take_script_mouse() -> [i32; 2] {
    [
        SCRIPT_MOUSE_X.swap(0, Ordering::Relaxed),
        SCRIPT_MOUSE_Y.swap(0, Ordering::Relaxed),
    ]
}

/// Adds a relative mouse report's movement to the scripts' count.
fn count_for_scripts(data: *mut c_void, ret: u32) {
    if data.is_null() || ret == u32::MAX || (ret as usize) < RAWINPUT_MOUSE_LEN {
        return;
    }
    if crate::overlay_d3d12::is_game_paused() {
        return;
    }
    let p = data as *const u8;
    // SAFETY: `GetRawInputData` just wrote `ret` (>= 48) bytes of a RAWINPUT at `data`.
    unsafe {
        if std::ptr::read_unaligned(p as *const u32) != RIM_TYPEMOUSE
            || std::ptr::read_unaligned(p.add(OFF_USFLAGS) as *const u16) & MOUSE_MOVE_ABSOLUTE != 0
        {
            return;
        }
        let dx = std::ptr::read_unaligned(p.add(OFF_LAST_X) as *const i32);
        let dy = std::ptr::read_unaligned(p.add(OFF_LAST_Y) as *const i32);
        SCRIPT_MOUSE_X.fetch_add(dx, Ordering::Relaxed);
        SCRIPT_MOUSE_Y.fetch_add(dy, Ordering::Relaxed);
    }
}

unsafe extern "system" fn get_raw_input_data_hook(
    raw: *mut c_void,
    command: u32,
    data: *mut c_void,
    size: *mut u32,
    header_size: u32,
) -> u32 {
    let orig = ORIG_GET_RAW_INPUT_DATA.load(Ordering::Acquire);
    if orig == 0 {
        return u32::MAX;
    }
    // SAFETY: `orig` is the import-table target this hook replaced, same signature.
    let f: GetRawInputDataFn = unsafe { std::mem::transmute::<usize, GetRawInputDataFn>(orig) };
    // A panic must never unwind into the game's input loop: hand the game the unscaled report.
    americasm_hook::ffi_guard_else(
        "asi::get_raw_input_data",
        // SAFETY: forwards the caller's own arguments to the original.
        || unsafe { f(raw, command, data, size, header_size) },
        // SAFETY: forwards the caller's own arguments; `data`/`ret` as `GetRawInputData` set them.
        || unsafe { scale_raw_input(f, raw, command, data, size, header_size) },
    )
}

/// The scaling body of [`get_raw_input_data_hook`], run under its panic guard.
///
/// # Safety
/// The arguments are the ones the game passed to `GetRawInputData`, and `f` is that function.
unsafe fn scale_raw_input(
    f: GetRawInputDataFn,
    raw: *mut c_void,
    command: u32,
    data: *mut c_void,
    size: *mut u32,
    header_size: u32,
) -> u32 {
    // SAFETY: forwards the caller's own arguments.
    let ret = unsafe { f(raw, command, data, size, header_size) };
    if command != RID_INPUT
        || data.is_null()
        || ret == u32::MAX
        || (ret as usize) < RAWINPUT_MOUSE_LEN
    {
        return ret;
    }
    count_for_scripts(data, ret);
    // In MP the game keeps running under the pause menu, map and settings, so its camera would
    // still turn with the mouse: hand it no movement while any of them is open.
    let paused = crate::overlay_d3d12::is_game_paused();
    let mult = if paused { [0.0, 0.0] } else { current_mult() };
    if !paused && mult.iter().all(|m| (m - 1.0).abs() < 1e-4) {
        return ret;
    }
    let p = data as *mut u8;
    // SAFETY: `GetRawInputData` just wrote `ret` (>= 48) bytes of a RAWINPUT at `data`.
    unsafe {
        if std::ptr::read_unaligned(p as *const u32) != RIM_TYPEMOUSE
            || std::ptr::read_unaligned(p.add(OFF_USFLAGS) as *const u16) & MOUSE_MOVE_ABSOLUTE != 0
        {
            return ret;
        }
        let dx = std::ptr::read_unaligned(p.add(OFF_LAST_X) as *const i32);
        let dy = std::ptr::read_unaligned(p.add(OFF_LAST_Y) as *const i32);
        if dx == 0 && dy == 0 {
            return ret;
        }
        if paused {
            std::ptr::write_unaligned(p.add(OFF_LAST_X) as *mut i32, 0);
            std::ptr::write_unaligned(p.add(OFF_LAST_Y) as *mut i32, 0);
            PAUSED_DROPPED.fetch_add(1, Ordering::Relaxed);
            return ret;
        }
        let (nx, ny) = CARRY.with(|c| {
            let mut carry = c.get();
            let out = scale_with_carry(dx, dy, mult.map(f64::from), &mut carry);
            c.set(carry);
            out
        });
        std::ptr::write_unaligned(p.add(OFF_LAST_X) as *mut i32, nx);
        std::ptr::write_unaligned(p.add(OFF_LAST_Y) as *mut i32, ny);
    }
    SCALED_REPORTS.fetch_add(1, Ordering::Relaxed);
    ret
}

/// Points the host executable's `user32!GetRawInputData` import at the scaler. Idempotent;
/// returns whether the import is hooked.
#[cfg(windows)]
pub fn install() -> bool {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: a null name returns the host executable's own module handle.
    let host = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if host == 0 {
        return false;
    }
    // SAFETY: `host` is the mapped host image; the walk reads its own PE headers.
    unsafe {
        crate::input_gate::patch_import(
            host,
            b"GetRawInputData",
            get_raw_input_data_hook as GetRawInputDataFn as usize,
            &ORIG_GET_RAW_INPUT_DATA,
        )
    }
}

#[cfg(not(windows))]
pub fn install() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_mouse_ignores_only_relative_movement_and_resumes_on_close() {
        // The real hook gets the report from user32. Provide a prefilled one instead.
        unsafe extern "system" fn read_report(
            _: *mut c_void,
            _: u32,
            _: *mut c_void,
            _: *mut u32,
            _: u32,
        ) -> u32 {
            RAWINPUT_MOUSE_LEN as u32
        }
        let mut relative = [0u8; RAWINPUT_MOUSE_LEN];
        relative[28..32].copy_from_slice(&0x0078_0400u32.to_ne_bytes()); // wheel
        relative[OFF_LAST_X..OFF_LAST_X + 4].copy_from_slice(&123i32.to_ne_bytes());
        relative[OFF_LAST_Y..OFF_LAST_Y + 4].copy_from_slice(&(-42i32).to_ne_bytes());
        let mut absolute = relative;
        absolute[OFF_USFLAGS..OFF_USFLAGS + 2].copy_from_slice(&MOUSE_MOVE_ABSOLUTE.to_ne_bytes());
        let report = |mut bytes: [u8; RAWINPUT_MOUSE_LEN]| {
            let mut size = RAWINPUT_MOUSE_LEN as u32;
            // SAFETY: the stub and the buffer agree on the signature and length.
            let ret = unsafe {
                get_raw_input_data_hook(
                    std::ptr::null_mut(),
                    RID_INPUT,
                    bytes.as_mut_ptr().cast(),
                    &mut size,
                    24,
                )
            };
            (ret, bytes)
        };
        let original =
            ORIG_GET_RAW_INPUT_DATA.swap(read_report as *const () as usize, Ordering::AcqRel);
        let was_paused = crate::overlay_d3d12::is_game_paused();
        crate::overlay_d3d12::set_game_paused(true);
        let paused = report(relative);
        let cursor = report(absolute);
        crate::overlay_d3d12::set_game_paused(false);
        let resumed = report(relative);
        crate::overlay_d3d12::set_game_paused(was_paused);
        ORIG_GET_RAW_INPUT_DATA.store(original, Ordering::Release);
        let mut expected = relative;
        expected[OFF_LAST_X..OFF_LAST_Y + 4].fill(0);
        assert_eq!(paused, (RAWINPUT_MOUSE_LEN as u32, expected));
        assert_eq!(cursor.1, absolute);
        assert_eq!(resumed.1, relative);
    }

    #[test]
    fn unit_multiplier_passes_counts_through() {
        let mut c = [0.0; 2];
        for d in [-7, -1, 0, 1, 3, 250] {
            assert_eq!(scale_with_carry(d, -d, [1.0, 1.0], &mut c), (d, -d));
        }
        assert_eq!(c, [0.0, 0.0]);
    }

    #[test]
    fn fractions_are_carried_not_lost() {
        let mut c = [0.0; 2];
        let mut sum = (0, 0);
        for _ in 0..1000 {
            let (x, y) = scale_with_carry(1, -1, [0.3, 0.3], &mut c);
            sum.0 += x;
            sum.1 += y;
        }
        assert!((sum.0 - 300).abs() <= 1, "{sum:?}");
        assert!((sum.1 + 300).abs() <= 1, "{sum:?}");
        let mut c = [0.0; 2];
        let mut s = (0, 0);
        for _ in 0..1000 {
            let (x, y) = scale_with_carry(3, 2, [1.7, 0.5], &mut c);
            s.0 += x;
            s.1 += y;
        }
        assert!((s.0 - 5100).abs() <= 1, "{s:?}");
        assert!((s.1 - 1000).abs() <= 1, "{s:?}");
    }

    #[test]
    fn multipliers_are_clamped() {
        assert_eq!(clamp_mult(0.0), MIN_MULT);
        assert_eq!(clamp_mult(100.0), MAX_MULT);
        assert_eq!(clamp_mult(f32::NAN), 1.0);
        assert_eq!(clamp_mult(2.5), 2.5);
    }

    #[test]
    fn slider_default_is_singleplayer_speed_and_steps_are_monotonic() {
        assert_eq!(slider_multiplier(SLIDER_DEFAULT), 1.0);
        let mut last = 0.0;
        for s in 0..=SLIDER_MAX {
            let m = slider_multiplier(s);
            assert!(m > last, "{s}: {m}");
            last = m;
        }
        assert!(slider_multiplier(SLIDER_MAX) > 3.3);
        assert!(slider_multiplier(0) < 0.31);
        assert_eq!(slider_multiplier(99), slider_multiplier(SLIDER_MAX));
    }

    #[test]
    fn sliders_map_per_axis_in_menu_order() {
        let m = multipliers_from_sliders([14, 7, 0, 10]);
        assert!(m.look[0] > 3.3 && m.look[1] == 1.0);
        assert!(m.aim[0] < 0.31 && (m.aim[1] - 1.19f32.powi(3)).abs() < 1e-5);
    }
}

//! Safe Win32 `WndProc` subclass (`SetWindowLongPtrW(GWLP_WNDPROC)`) & clipboard paste for
//! standalone cross-fork `americasm.asi` UI input.
//!
//! - Completely dormant in Singleplayer (`0` hooks installed when `!enabled` or host UI active).
//! - All FFI callbacks wrapped inside [`americasm_hook::ffi_guard`].
//! - Restores original `WndProc` and cursor visibility cleanly on [`uninstall_wndproc_hook`].

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
use std::time::Instant;

use crate::overlay_ui::{OverlayCommand, OverlayScreen, StandaloneOverlayUi};

/// Maximum characters accepted from a single `Ctrl+V` clipboard paste.
pub const MAX_CLIPBOARD_PASTE_LEN: usize = 256;

/// Win32 message & virtual-key constants shared between live `WndProc` and unit tests.
pub const WM_MOVE: u32 = 0x0003;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_KILLFOCUS: u32 = 0x0008;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_CHAR: u32 = 0x0102;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MOUSEWHEEL: u32 = 0x020A;

pub const VK_BACK: u32 = 0x08;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_UP: u32 = 0x26;
pub const VK_DOWN: u32 = 0x28;
pub const VK_A: u32 = 0x41;
pub const VK_N: u32 = 0x4E;
pub const VK_T: u32 = 0x54;
pub const VK_V: u32 = 0x56;
pub const VK_Z: u32 = 0x5A;
pub const VK_F8: u32 = 0x77;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RSHIFT: u32 = 0xA1;

/// Live WebView2 NUI focus gate consulted by [`process_window_message_with_nui`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NuiInputGate {
    pub has_focus: bool,
    pub has_cursor: bool,
    pub keep_input: bool,
}

/// Sanitizes pasted clipboard text by stripping ASCII/Unicode control characters (including CR/LF)
/// and bounding length to `max_len` characters.
pub fn sanitize_clipboard_text(raw: &str, max_len: usize) -> String {
    let cap = max_len.min(MAX_CLIPBOARD_PASTE_LEN);
    raw.chars()
        .filter(|c| !c.is_control())
        .take(cap)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Pure, unit-testable keyboard/mouse state tracker for [`process_window_message`].
#[derive(Default)]
pub struct InputTracker {
    pub ctrl_held: bool,
    pub shift_held: bool,
    /// Suppresses the trailing `WM_CHAR('t')` emitted right after pressing `T` to open chat.
    pub skip_next_char: bool,
}

impl InputTracker {
    /// Clears all tracked modifier flags so Alt+Tab or overlay close can never leave stuck keys.
    pub fn reset_modifiers(&mut self) {
        self.ctrl_held = false;
        self.shift_held = false;
        self.skip_next_char = false;
    }
}

/// Result of dispatching a Win32 window message into the standalone overlay UI.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InputDispatchResult {
    /// `true` when the overlay consumed the message so it MUST NOT pass through to the host game.
    pub consumed: bool,
    /// Optional high-level command emitted (e.g., Connect, Cancel, SendChat, SetPtt).
    pub command: Option<OverlayCommand>,
}

/// Extracts signed 16-bit `(x, y)` coordinates from a Win32 mouse `LPARAM`.
#[inline]
pub const fn unpack_mouse_lparam(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

/// Scales Win32 client-area mouse coordinates `(x, y)` from `(client_w, client_h)` into
/// swapchain/overlay canvas pixel coordinates `(canvas_w, canvas_h)`.
///
/// Prevents DPI-scaling and windowed-mode hitbox offsets where the OS client rect dimensions
/// differ from the D3D12 swapchain backbuffer dimensions. Falls back to identity if any
/// dimension is non-positive.
#[inline]
pub fn scale_client_to_canvas(
    x: i32,
    y: i32,
    client_w: i32,
    client_h: i32,
    canvas_w: u32,
    canvas_h: u32,
) -> (f32, f32) {
    if client_w <= 0 || client_h <= 0 || canvas_w == 0 || canvas_h == 0 {
        return (x as f32, y as f32);
    }
    let sx = (x as f32) * (canvas_w as f32) / (client_w as f32);
    let sy = (y as f32) * (canvas_h as f32) / (client_h as f32);
    (sx, sy)
}

/// Extracts signed wheel delta from a Win32 `WM_MOUSEWHEEL` `WPARAM`.
#[inline]
pub const fn unpack_wheel_delta(wparam: usize) -> i32 {
    ((wparam >> 16) & 0xFFFF) as i16 as i32
}

/// Dispatches a Win32 window message against [`StandaloneOverlayUi`] using `clipboard_reader`
/// for `Ctrl+V` paste (1:1 coordinates; see [`process_window_message_scaled`] for DPI/client scaling).
pub fn process_window_message<F>(
    ui: &mut StandaloneOverlayUi,
    tracker: &mut InputTracker,
    msg: u32,
    wparam: usize,
    lparam: isize,
    now: Instant,
    clipboard_reader: F,
) -> InputDispatchResult
where
    F: FnOnce() -> Option<String>,
{
    process_window_message_scaled(
        ui,
        tracker,
        msg,
        wparam,
        lparam,
        None,
        (0, 0),
        now,
        clipboard_reader,
    )
}

/// Dispatches a Win32 window message against [`StandaloneOverlayUi`], scaling mouse `(x, y)`
/// coordinates from `client_size` (`GetClientRect`) to `canvas_size` (swapchain backbuffer)
/// via [`scale_client_to_canvas`] before hit-testing.
#[allow(clippy::too_many_arguments)]
pub fn process_window_message_scaled<F>(
    ui: &mut StandaloneOverlayUi,
    tracker: &mut InputTracker,
    msg: u32,
    wparam: usize,
    lparam: isize,
    client_size: Option<(i32, i32)>,
    canvas_size: (u32, u32),
    now: Instant,
    clipboard_reader: F,
) -> InputDispatchResult
where
    F: FnOnce() -> Option<String>,
{
    process_window_message_with_nui(
        ui,
        tracker,
        NuiInputGate::default(),
        msg,
        wparam,
        lparam,
        client_size,
        canvas_size,
        now,
        clipboard_reader,
    )
}

/// Dispatches a Win32 window message with WebView2 NUI focus gating, `WM_SIZE`/`WM_MOVE`
/// forwarding, and unblockable `F8` (console) + `Shift+Esc` (emergency NUI focus release)
/// escape hatches enforced BEFORE WebView2 focus gating.
#[allow(clippy::too_many_arguments)]
pub fn process_window_message_with_nui<F>(
    ui: &mut StandaloneOverlayUi,
    tracker: &mut InputTracker,
    nui: NuiInputGate,
    msg: u32,
    wparam: usize,
    lparam: isize,
    client_size: Option<(i32, i32)>,
    canvas_size: (u32, u32),
    now: Instant,
    clipboard_reader: F,
) -> InputDispatchResult
where
    F: FnOnce() -> Option<String>,
{
    let map_mouse = |lp: isize| -> (i32, i32) {
        let (raw_x, raw_y) = unpack_mouse_lparam(lp);
        if let Some((cw, ch)) = client_size {
            let (sx, sy) =
                scale_client_to_canvas(raw_x, raw_y, cw, ch, canvas_size.0, canvas_size.1);
            (sx.round() as i32, sy.round() as i32)
        } else {
            (raw_x, raw_y)
        }
    };
    let capturing = ui.captures_input();
    let nui_mouse_blocks_game = !capturing && nui.has_focus && nui.has_cursor && !nui.keep_input;
    let nui_key_blocks_game = !capturing && nui.has_focus && !nui.keep_input;
    match msg {
        WM_KILLFOCUS => {
            tracker.reset_modifiers();
            InputDispatchResult::default()
        }
        WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if msg == WM_SYSKEYUP {
                tracker.reset_modifiers();
            }
            InputDispatchResult {
                consumed: capturing || nui_key_blocks_game,
                command: None,
            }
        }
        WM_SIZE => {
            let lw = (lparam & 0xFFFF) as u32;
            let lh = ((lparam >> 16) & 0xFFFF) as u32;
            let (width, height) = if lw > 0 && lh > 0 {
                (lw, lh)
            } else if let Some((cw, ch)) = client_size {
                (cw.max(0) as u32, ch.max(0) as u32)
            } else {
                (0, 0)
            };
            InputDispatchResult {
                consumed: false,
                command: Some(OverlayCommand::NuiWindowResized { width, height }),
            }
        }
        WM_MOVE => {
            let (width, height) = client_size
                .map(|(cw, ch)| (cw.max(0) as u32, ch.max(0) as u32))
                .unwrap_or((0, 0));
            InputDispatchResult {
                consumed: false,
                command: Some(OverlayCommand::NuiWindowResized { width, height }),
            }
        }
        WM_MOUSEMOVE => {
            let (x, y) = map_mouse(lparam);
            ui.on_mouse_move(x, y);
            InputDispatchResult {
                consumed: capturing || nui_mouse_blocks_game,
                command: None,
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if !capturing {
                return InputDispatchResult {
                    consumed: nui_mouse_blocks_game,
                    command: None,
                };
            }
            let (x, y) = map_mouse(lparam);
            let command = ui.on_left_click(x, y, now);
            InputDispatchResult {
                consumed: true,
                command,
            }
        }
        WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP => InputDispatchResult {
            consumed: capturing || nui_mouse_blocks_game,
            command: None,
        },
        WM_MOUSEWHEEL => {
            if !capturing {
                return InputDispatchResult {
                    consumed: nui_mouse_blocks_game,
                    command: None,
                };
            }
            ui.on_mouse_wheel(unpack_wheel_delta(wparam));
            InputDispatchResult {
                consumed: true,
                command: None,
            }
        }
        WM_KEYDOWN => {
            let vk = (wparam & 0xFFFF) as u32;
            if matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
                tracker.shift_held = true;
                return InputDispatchResult {
                    consumed: capturing || nui_key_blocks_game,
                    command: None,
                };
            }
            // UNBLOCKABLE ESCAPE HATCH #1: F8 console ALWAYS fires before WebView2 focus gating!
            if vk == VK_F8 {
                ui.toggle_console();
                if !ui.console_open {
                    tracker.reset_modifiers();
                }
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            // UNBLOCKABLE ESCAPE HATCH #2: Shift+Esc ALWAYS releases NUI focus before WebView2 gating!
            if tracker.shift_held && vk == VK_ESCAPE {
                tracker.reset_modifiers();
                return InputDispatchResult {
                    consumed: true,
                    command: Some(OverlayCommand::EmergencyReleaseNuiFocus),
                };
            }
            if vk == VK_CONTROL {
                tracker.ctrl_held = true;
                return InputDispatchResult {
                    consumed: capturing || nui_key_blocks_game,
                    command: None,
                };
            }
            if capturing {
                if ui.console_open && vk == VK_UP {
                    ui.console_history_up();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if ui.console_open && vk == VK_DOWN {
                    ui.console_history_down();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if tracker.ctrl_held && vk == VK_V {
                    if let Some(raw) = clipboard_reader() {
                        let clean = sanitize_clipboard_text(&raw, MAX_CLIPBOARD_PASTE_LEN);
                        ui.on_paste(&clean);
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if tracker.ctrl_held && vk == VK_A {
                    ui.on_select_all();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if vk == VK_BACK {
                    ui.on_backspace();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if vk == VK_RETURN {
                    let command = ui.on_enter();
                    return InputDispatchResult {
                        consumed: true,
                        command,
                    };
                }
                if vk == VK_ESCAPE {
                    let command = ui.on_escape();
                    if !ui.captures_input() {
                        tracker.reset_modifiers();
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command,
                    };
                }
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }

            if nui.has_focus {
                return InputDispatchResult {
                    consumed: !nui.keep_input,
                    command: None,
                };
            }

            // In-world hotkeys (Browser/Loading/Chat/NUI focus closed).
            if ui.screen == OverlayScreen::InWorld {
                if vk == VK_T {
                    ui.chat_open = true;
                    ui.chat_input.clear();
                    ui.chat_select_all = false;
                    tracker.skip_next_char = true;
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if vk == VK_Z {
                    ui.scoreboard_open = true;
                    return InputDispatchResult {
                        consumed: false,
                        command: None,
                    };
                }
                if vk == VK_N {
                    return InputDispatchResult {
                        consumed: false,
                        command: Some(OverlayCommand::SetPtt(true)),
                    };
                }
            }
            InputDispatchResult::default()
        }
        WM_KEYUP => {
            let vk = (wparam & 0xFFFF) as u32;
            if matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
                tracker.shift_held = false;
            }
            if vk == VK_CONTROL {
                tracker.ctrl_held = false;
            }
            if ui.screen == OverlayScreen::InWorld && !capturing && !nui.has_focus {
                if vk == VK_Z {
                    ui.scoreboard_open = false;
                }
                if vk == VK_N {
                    return InputDispatchResult {
                        consumed: false,
                        command: Some(OverlayCommand::SetPtt(false)),
                    };
                }
            }
            InputDispatchResult {
                consumed: capturing || nui_key_blocks_game,
                command: None,
            }
        }
        WM_CHAR => {
            if tracker.skip_next_char {
                tracker.skip_next_char = false;
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            if !capturing {
                return InputDispatchResult {
                    consumed: nui_key_blocks_game,
                    command: None,
                };
            }
            if !tracker.ctrl_held
                && let Some(ch) = char::from_u32(wparam as u32)
                && !ch.is_control()
            {
                ui.on_text_char(ch);
            }
            InputDispatchResult {
                consumed: true,
                command: None,
            }
        }
        _ => InputDispatchResult::default(),
    }
}

// ---------------------------------------------------------------------------
// Live Win32 WndProc subclass + CF_UNICODETEXT clipboard reader
// ---------------------------------------------------------------------------

static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
static ORIGINAL_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static CURSOR_FORCED_VISIBLE: AtomicBool = AtomicBool::new(false);
static CURSOR_SHOW_BALANCE: AtomicI32 = AtomicI32::new(0);

/// Returns `true` if a Win32 `WndProc` subclass is currently installed.
pub fn is_wndproc_hooked() -> bool {
    SUBCLASSED_HWND.load(Ordering::Acquire) != 0 && ORIGINAL_WNDPROC.load(Ordering::Acquire) != 0
}

/// Reads UTF-16 clipboard text safely via `OpenClipboard` / `GetClipboardData(CF_UNICODETEXT)` /
/// `GlobalLock` / `CloseClipboard` (bounded to [`MAX_CLIPBOARD_PASTE_LEN`] UTF-16 units).
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn read_clipboard_text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    // SAFETY: standard Win32 clipboard lock/unlock sequence with guaranteed CloseClipboard.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let result = if handle.is_null() {
            None
        } else {
            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() {
                None
            } else {
                let mut len = 0usize;
                while len < MAX_CLIPBOARD_PASTE_LEN && *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                let _ = GlobalUnlock(handle);
                Some(sanitize_clipboard_text(&text, MAX_CLIPBOARD_PASTE_LEN))
            }
        };
        let _ = CloseClipboard();
        result
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn read_clipboard_text() -> Option<String> {
    None
}

/// Copies UTF-16 text into the Windows clipboard (`CF_UNICODETEXT`), returning `true` on success.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn write_clipboard_text(text: &str) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes_len = wide.len().saturating_mul(std::mem::size_of::<u16>());
    // SAFETY: standard Win32 clipboard ownership transfer via GlobalAlloc(GMEM_MOVEABLE).
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = !SetClipboardData(CF_UNICODETEXT, hmem).is_null();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn write_clipboard_text(_text: &str) -> bool {
    false
}

/// Keeps the Windows cursor visible when the standalone overlay needs pointer interaction
/// and restores the exact balanced `ShowCursor` display count when closed or detaching
/// (preventing stuck visible cursors).
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn sync_cursor_visibility(want_visible: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::ShowCursor;
    let prev = CURSOR_FORCED_VISIBLE.swap(want_visible, Ordering::AcqRel);
    if prev == want_visible {
        return;
    }
    // SAFETY: balanced Win32 ShowCursor call on the UI/render thread.
    unsafe {
        if want_visible {
            let mut added = 0i32;
            let mut count = ShowCursor(1);
            added += 1;
            while count < 0 && added < 8 {
                count = ShowCursor(1);
                added += 1;
            }
            CURSOR_SHOW_BALANCE.fetch_add(added, Ordering::AcqRel);
        } else {
            let balance = CURSOR_SHOW_BALANCE.swap(0, Ordering::AcqRel);
            let to_hide = balance.max(1);
            for _ in 0..to_hide {
                let _ = ShowCursor(0);
            }
        }
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn sync_cursor_visibility(_want_visible: bool) {}

/// Installs a panic-safe `SetWindowLongPtrW(GWLP_WNDPROC)` subclass on `hwnd` if not yet hooked.
///
/// # Safety
/// `hwnd` must be a valid top-level window handle belonging to the current process.
#[cfg(all(windows, target_arch = "x86_64"))]
pub unsafe fn ensure_wndproc_hooked(hwnd: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_WNDPROC, SetWindowLongPtrW};

    if hwnd == 0 || crate::runtime::is_detaching() || crate::host_abi::is_host_ui_active() {
        return false;
    }
    let cur = SUBCLASSED_HWND.load(Ordering::Acquire);
    if cur == hwnd {
        return true;
    }
    if cur != 0 {
        uninstall_wndproc_hook();
    }
    // SAFETY: subclassing the active swapchain's process window with `overlay_wndproc`.
    let prev = unsafe {
        SetWindowLongPtrW(
            hwnd as *mut core::ffi::c_void,
            GWLP_WNDPROC,
            overlay_wndproc as *const () as usize as isize,
        )
    };
    if prev == 0 {
        crate::diag_log::log("wndproc", &format!("hooked=false hwnd=0x{hwnd:x}"));
        return false;
    }
    ORIGINAL_WNDPROC.store(prev, Ordering::Release);
    SUBCLASSED_HWND.store(hwnd, Ordering::Release);
    crate::diag_log::log("wndproc", &format!("hooked=true hwnd=0x{hwnd:x}"));
    true
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub unsafe fn ensure_wndproc_hooked(_hwnd: isize) -> bool {
    false
}

/// Restores the original `WndProc` and cursor state cleanly on detach/shutdown.
pub fn uninstall_wndproc_hook() {
    sync_cursor_visibility(false);
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_WNDPROC, SetWindowLongPtrW};

        let hwnd = SUBCLASSED_HWND.swap(0, Ordering::AcqRel);
        let orig = ORIGINAL_WNDPROC.swap(0, Ordering::AcqRel);
        if hwnd != 0 && orig != 0 {
            // SAFETY: restoring the exact `WndProc` previously returned by `SetWindowLongPtrW`.
            unsafe {
                let _ = SetWindowLongPtrW(hwnd as *mut core::ffi::c_void, GWLP_WNDPROC, orig);
            }
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe extern "system" fn overlay_wndproc(
    hwnd: *mut core::ffi::c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CallWindowProcW, GetClientRect};

    let orig = ORIGINAL_WNDPROC.load(Ordering::Acquire);
    let consumed = americasm_hook::ffi_guard("asi::overlay_wndproc", false, || {
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `hwnd` is the live subclassed window handle passed by Windows.
        let client_size = if !hwnd.is_null() && unsafe { GetClientRect(hwnd, &mut rc) } != 0 {
            let cw = rc.right - rc.left;
            let ch = rc.bottom - rc.top;
            (cw > 0 && ch > 0).then_some((cw, ch))
        } else {
            None
        };
        crate::overlay_d3d12::handle_live_wndproc_message(msg, wparam, lparam, client_size)
    });
    if consumed {
        return 0;
    }
    if orig != 0 {
        // SAFETY: forwarding unhandled message to the original window procedure.
        let proc_fn: unsafe extern "system" fn(*mut core::ffi::c_void, u32, usize, isize) -> isize =
            unsafe { std::mem::transmute(orig as usize) };
        unsafe { CallWindowProcW(Some(proc_fn), hwnd, msg, wparam, lparam) }
    } else {
        0
    }
}

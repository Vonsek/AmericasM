//! Native Win32 Flat Industrial (Design #2) Setup Wizard, Silent GUI Launcher Splash,
//! COM `IFileOpenDialog` / `IShellLinkW` wrappers, and parent console attachment for CLI mode.
//!
//! All Win32/COM `unsafe` calls are strictly confined to this module behind safe Rust wrappers.

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::thread;

use americasm_installer::{
    AppDataLayout, ConnectTarget, FolderValidation, HubPingResult, HubServerEntry, HubTab,
    LauncherConfig, PLAY_SHORTCUT_FILENAME, START_MENU_SUBDIR, ShortcutSpec, WizardAction,
    WizardMode, WizardOutcome, WizardPage, WizardState, apply_ping_result,
    auto_detect_install_dirs, build_game_launch_spec_with_appdata, build_shortcut_specs,
    cleanup_stale_old_files, default_saved_path_file, ensure_setup_exe_in_target,
    export_redacted_crash_bundle, filter_hub_servers, guard_installer_mp_write_path,
    inspect_install, is_portable_mode_enabled, known_servers_path_for_target, load_hub_servers,
    load_saved_install_path, mark_ping_offline, perform_signed_github_update_with_progress,
    prepare_isolated_launch_dirs_with_appdata, probe_server_udp, read_appdata_launcher_config,
    read_installed_version, read_launcher_config, record_hub_recent_connection,
    register_americasm_url_protocol_hkcu, resolve_active_appdata_for_target,
    resolve_release_pubkey, sanitize_direct_connect_addr, save_install_path,
    set_hub_server_favorite, uninstall, write_appdata_launcher_config, write_launcher_config,
    write_launcher_script,
};
use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    FileOpenDialog, IFileOpenDialog, IShellItem, IShellLinkW, KF_FLAG_DEFAULT,
    SHCreateItemFromParsingName, SHGetKnownFolderPath, SIGDN_FILESYSPATH, ShellLink,
};
use windows::core::{HSTRING, Interface, PCWSTR};
use windows_sys::Win32::Foundation::{
    COLORREF, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, HBRUSH,
    HFONT, InvalidateRect, LineTo, MoveToEx, PAINTSTRUCT, PS_SOLID, Polygon, Rectangle, SRCCOPY,
    SelectObject, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
    VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, DrawIconEx, EN_CHANGE,
    GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowTextW, HICON, HMENU, IDC_ARROW, IDC_HAND, IMAGE_ICON, LR_SHARED, LoadCursorW,
    LoadImageW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE,
    SW_SHOW, SendMessageW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCCREATE, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WM_SETICON, WM_TIMER,
    WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_POPUP, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

// -----------------------------------------------------------------------------
// Design #2: Flat Industrial Color Tokens (ZERO gradients, ZERO glow halos)
// -----------------------------------------------------------------------------

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

const COL_BG_TOPBAR: COLORREF = rgb(23, 26, 33); // #171A21
const COL_BG_CANVAS: COLORREF = rgb(27, 34, 44); // #1B222C
const COL_BG_SURFACE: COLORREF = rgb(35, 44, 57); // #232C39
const COL_BG_SURFACE_HOVER: COLORREF = rgb(42, 53, 69); // #2A3545
const COL_BG_INSET: COLORREF = rgb(17, 22, 30); // #11161E
const COL_BORDER: COLORREF = rgb(46, 58, 75); // #2E3A4B
const COL_BORDER_SUBTLE: COLORREF = rgb(35, 44, 58); // #232C3A
const COL_TEXT_PRIMARY: COLORREF = rgb(240, 244, 248); // #F0F4F8
const COL_TEXT_SECONDARY: COLORREF = rgb(154, 176, 196); // #9AB0C4
const COL_TEXT_MUTED: COLORREF = rgb(107, 126, 145); // #6B7E91
const COL_ACCENT_PLAY: COLORREF = rgb(91, 142, 28); // #5B8E1C
const COL_ACCENT_PLAY_HOVER: COLORREF = rgb(107, 163, 34); // #6BA322
const COL_ACCENT_PLAY_PRESS: COLORREF = rgb(75, 119, 22); // #4B7716
const COL_ACCENT_BLUE: COLORREF = rgb(76, 163, 232); // #4CA3E8
const COL_STATUS_OK: COLORREF = rgb(56, 178, 97); // #38B261
const COL_STATUS_WARN: COLORREF = rgb(224, 163, 38); // #E0A326
const COL_STATUS_DANGER: COLORREF = rgb(217, 68, 68); // #D94444
const COL_STATUS_DANGER_HOVER: COLORREF = rgb(232, 84, 84);

const DWMWA_BORDER_COLOR_ATTR: u32 = 34;
const DWMWA_CAPTION_COLOR_ATTR: u32 = 35;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DT_LEFT: u32 = 0x0000_0000;
const DT_CENTER: u32 = 0x0000_0001;
const DT_RIGHT: u32 = 0x0000_0002;
const DT_VCENTER: u32 = 0x0000_0004;
const DT_WORDBREAK: u32 = 0x0000_0010;
const DT_SINGLELINE: u32 = 0x0000_0020;
const DT_NOPREFIX: u32 = 0x0000_0800;
const DT_END_ELLIPSIS: u32 = 0x0000_8000;
const ES_AUTOHSCROLL: u32 = 0x0080;

const WM_APP_WORKER_EVENT: u32 = WM_APP + 1;
const TIMER_SMOOTH_PROGRESS: usize = 1;
const EDIT_PATH_ID: i32 = 1001;

// -----------------------------------------------------------------------------
// Parent Console Attachment for Explicit CLI Invocations
// -----------------------------------------------------------------------------

/// Attaches to the parent console ONLY when standard output/error are NOT already redirected
/// (e.g. piped by scripts or `Command::output()`) so interactive terminal CLI invocations print
/// cleanly while double-clicking `AmericasM-Setup.exe` or `--launch` opens ZERO console window.
pub fn attach_parent_console_if_needed() {
    unsafe {
        let out_h = GetStdHandle(STD_OUTPUT_HANDLE);
        let err_h = GetStdHandle(STD_ERROR_HANDLE);
        let out_redirected = !out_h.is_null()
            && out_h != INVALID_HANDLE_VALUE
            && GetFileType(out_h) != FILE_TYPE_UNKNOWN;
        let err_redirected = !err_h.is_null()
            && err_h != INVALID_HANDLE_VALUE
            && GetFileType(err_h) != FILE_TYPE_UNKNOWN;
        if !out_redirected && !err_redirected {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

// -----------------------------------------------------------------------------
// COM Wrappers: Modern IFileOpenDialog, Known Folders, IShellLinkW Shortcuts
// -----------------------------------------------------------------------------

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn pick_folder_modern(owner: HWND, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let _com = ComGuard::init();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        let title = HSTRING::from("Select your AmericasM host runtime folder");
        let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));

        if let Some(dir) = initial_dir
            && dir.is_dir()
        {
            let dir_h = HSTRING::from(dir.as_os_str());
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&dir_h, None) {
                let _ = dialog.SetFolder(&item);
            }
        }

        if dialog.Show(Some(WinHwnd(owner))).is_err() {
            return None;
        }
        let result = dialog.GetResult().ok()?;
        let pwstr = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from).filter(|p| p.is_dir())
    }
}

fn known_desktop_dir() -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from)
    }
}

fn known_start_menu_programs_dir() -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from)
    }
}

fn create_windows_shortcut(spec: &ShortcutSpec) -> Result<()> {
    let _com = ComGuard::init();
    if let Some(parent) = spec.link_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create shortcut folder '{}'", parent.display()))?;
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .context("CoCreateInstance(ShellLink)")?;
        let target_h = HSTRING::from(spec.target_exe.as_os_str());
        let args_h = HSTRING::from(&spec.arguments);
        let work_h = HSTRING::from(spec.working_dir.as_os_str());
        let icon_h = HSTRING::from(spec.icon_path.as_os_str());
        let desc_h = HSTRING::from(&spec.description);

        link.SetPath(PCWSTR(target_h.as_ptr()))
            .context("IShellLinkW::SetPath")?;
        link.SetArguments(PCWSTR(args_h.as_ptr()))
            .context("IShellLinkW::SetArguments")?;
        link.SetWorkingDirectory(PCWSTR(work_h.as_ptr()))
            .context("IShellLinkW::SetWorkingDirectory")?;
        link.SetIconLocation(PCWSTR(icon_h.as_ptr()), spec.icon_index)
            .context("IShellLinkW::SetIconLocation")?;
        link.SetDescription(PCWSTR(desc_h.as_ptr()))
            .context("IShellLinkW::SetDescription")?;

        let persist: IPersistFile = link.cast().context("QueryInterface(IPersistFile)")?;
        let link_h = HSTRING::from(spec.link_path.as_os_str());
        persist
            .Save(PCWSTR(link_h.as_ptr()), true)
            .with_context(|| format!("save shortcut '{}'", spec.link_path.display()))?;
    }
    Ok(())
}

fn remove_user_shortcuts() {
    if let Some(desktop) = known_desktop_dir() {
        let _ = std::fs::remove_file(desktop.join(PLAY_SHORTCUT_FILENAME));
    }
    if let Some(programs) = known_start_menu_programs_dir() {
        let dir = programs.join(START_MENU_SUBDIR);
        let _ = std::fs::remove_file(dir.join(PLAY_SHORTCUT_FILENAME));
        let _ = std::fs::remove_dir(&dir);
    }
}

// -----------------------------------------------------------------------------
// Silent Game Spawner (Zero Console Flash, LARP_MP=0, Isolated data-mp\)
// -----------------------------------------------------------------------------

/// Spawns `larp.exe run <game_exe> --execute -- -skipToIIS` silently with `LARP_MP=0`,
/// `AMERICASM_MP=1`, `CTA_MP=1`, and isolated `data-mp\` — zero terminal flash.
pub fn spawn_game_silent(target_dir: &Path) -> Result<()> {
    spawn_game_silent_with_server(target_dir, None)
}

/// Spawns `larp.exe` silently with optional `AMERICASM_SERVER` forwarded from a validated
/// `americasm://connect/` deep link (never touches SP `data\`).
pub fn spawn_game_silent_with_server(
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
) -> Result<()> {
    let series_s = read_launcher_config(target_dir)
        .map(|c| c.series_s_mode)
        .unwrap_or(false);
    spawn_game_silent_with_options(target_dir, connect_target, series_s)
}

/// Spawns `larp.exe` silently with optional `AMERICASM_SERVER` and optional Series S Mode
/// (`LARP_SERIES_S=1`, `AMERICASM_SERIES_S=1`), strictly isolated in `data-mp\`.
pub fn spawn_game_silent_with_options(
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
    series_s_mode: bool,
) -> Result<()> {
    let appdata = resolve_active_appdata_for_target(target_dir, connect_target.is_some());
    spawn_game_silent_with_appdata(target_dir, connect_target, series_s_mode, appdata.as_ref())
}

/// Spawns `larp.exe` silently with an explicit optional [`AppDataLayout`] (used by Quick-Play Hub
/// and deep-link launches so `LARP_DATA_DIR`, `AMERICASM_DATA_DIR`, and `americasm-play.log`
/// strictly follow AppData mode when active).
pub fn spawn_game_silent_with_appdata(
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
    series_s_mode: bool,
    appdata_layout: Option<&AppDataLayout>,
) -> Result<()> {
    let spec = build_game_launch_spec_with_appdata(
        target_dir,
        connect_target,
        series_s_mode,
        appdata_layout,
    )
    .context("prepare isolated MP launch spec")?;
    prepare_isolated_launch_dirs_with_appdata(target_dir, appdata_layout)
        .context("prepare isolated data-mp directories")?;

    let log_out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&spec.log_file)
        .with_context(|| format!("open launch log '{}'", spec.log_file.display()))?;
    let log_err = log_out.try_clone().context("clone launch log handle")?;

    let mut cmd = Command::new(&spec.larp_exe);
    cmd.current_dir(&spec.working_dir);
    cmd.args(&spec.args);
    // Strip any inherited LARP_* variables so SP settings never leak into MP.
    for (k, _) in std::env::vars() {
        if k.to_ascii_uppercase().starts_with("LARP_") {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(log_out));
    cmd.stderr(Stdio::from(log_err));
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn()
        .with_context(|| format!("launch '{}'", spec.larp_exe.display()))?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Shared Win32 / GDI Helpers
// -----------------------------------------------------------------------------

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn to_wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn scale(px: i32, dpi: u32) -> i32 {
    (px * dpi as i32 + 48) / 96
}

fn mk_rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn apply_dark_titlebar(hwnd: HWND) {
    let dark: u32 = 1;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&raw const dark).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    let caption = COL_BG_TOPBAR;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR_ATTR,
            (&raw const caption).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    let border = COL_BORDER;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR_ATTR,
            (&raw const border).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
}

unsafe fn load_app_icon(hinstance: *mut core::ffi::c_void, size: i32) -> HICON {
    // Win32 MAKEINTRESOURCEW(1) — resource ID 1 embedded by americasm-setup.rc.
    let icon_id = std::ptr::without_provenance::<u16>(1);
    unsafe { LoadImageW(hinstance, icon_id, IMAGE_ICON, size, size, LR_SHARED) as HICON }
}

struct FontSet {
    title: HFONT,
    section: HFONT,
    body: HFONT,
    body_bold: HFONT,
    micro: HFONT,
    mono: HFONT,
}

impl FontSet {
    fn create(dpi: u32) -> Self {
        let make = |face: &str, px: i32, weight: i32| -> HFONT {
            let face_w = to_wide(face);
            unsafe {
                CreateFontW(
                    -scale(px, dpi),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    CLEARTYPE_QUALITY as u32,
                    0,
                    face_w.as_ptr(),
                )
            }
        };
        Self {
            title: make("Segoe UI", 19, 700),
            section: make("Segoe UI", 14, 700),
            body: make("Segoe UI", 13, 400),
            body_bold: make("Segoe UI", 13, 600),
            micro: make("Segoe UI", 11, 700),
            mono: make("Consolas", 12, 400),
        }
    }
}

impl Drop for FontSet {
    fn drop(&mut self) {
        for f in [
            self.title,
            self.section,
            self.body,
            self.body_bold,
            self.micro,
            self.mono,
        ] {
            if !f.is_null() {
                unsafe { DeleteObject(f) };
            }
        }
    }
}

unsafe fn fill_solid(hdc: *mut core::ffi::c_void, r: &RECT, col: COLORREF) {
    unsafe {
        let br = CreateSolidBrush(col);
        FillRect(hdc, r, br);
        DeleteObject(br);
    }
}

unsafe fn draw_flat_box(
    hdc: *mut core::ffi::c_void,
    r: &RECT,
    fill: COLORREF,
    border: COLORREF,
) {
    unsafe {
        let br = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_br = SelectObject(hdc, br);
        let old_pen = SelectObject(hdc, pen);
        Rectangle(hdc, r.left, r.top, r.right, r.bottom);
        SelectObject(hdc, old_br);
        SelectObject(hdc, old_pen);
        DeleteObject(br);
        DeleteObject(pen);
    }
}

unsafe fn draw_hline(hdc: *mut core::ffi::c_void, x1: i32, x2: i32, y: i32, col: COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, col);
        let old = SelectObject(hdc, pen);
        MoveToEx(hdc, x1, y, null_mut());
        LineTo(hdc, x2, y);
        SelectObject(hdc, old);
        DeleteObject(pen);
    }
}

unsafe fn draw_text(
    hdc: *mut core::ffi::c_void,
    font: HFONT,
    color: COLORREF,
    text: &str,
    mut rect: RECT,
    flags: u32,
) {
    unsafe {
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        let w = to_wide(text);
        DrawTextW(hdc, w.as_ptr(), (w.len() - 1) as i32, &raw mut rect, flags | DT_NOPREFIX);
        SelectObject(hdc, old_font);
    }
}

/// Draws the crisp Flat Industrial geometric "A" emblem directly if no icon handle is loaded.
unsafe fn draw_brand_mark(
    hdc: *mut core::ffi::c_void,
    icon: HICON,
    x: i32,
    y: i32,
    size: i32,
) {
    if !icon.is_null() {
        unsafe {
            DrawIconEx(hdc, x, y, icon, size, size, 0, null_mut(), 0x0003);
        }
        return;
    }
    let box_r = mk_rect(x, y, size, size);
    unsafe {
        draw_flat_box(hdc, &box_r, COL_BG_INSET, COL_BORDER);
        let bar = mk_rect(x + 1, y + 1, size - 2, (size / 7).max(2));
        fill_solid(hdc, &bar, COL_ACCENT_PLAY);
        let pts = [
            POINT {
                x: x + size / 2,
                y: y + size / 4,
            },
            POINT {
                x: x + (size * 3) / 4,
                y: y + (size * 4) / 5,
            },
            POINT {
                x: x + size / 4,
                y: y + (size * 4) / 5,
            },
        ];
        let br = CreateSolidBrush(COL_TEXT_PRIMARY);
        let pen = CreatePen(PS_SOLID, 1, COL_TEXT_PRIMARY);
        let old_b = SelectObject(hdc, br);
        let old_p = SelectObject(hdc, pen);
        Polygon(hdc, pts.as_ptr(), 3);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        DeleteObject(br);
        DeleteObject(pen);
    }
}

// -----------------------------------------------------------------------------
// Native 5-Page Flat Industrial Setup Wizard (`640x460` DPI-scaled)
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlId {
    BtnBack,
    BtnPrimary,
    BtnSecondary,
    BtnOpenHub,
    BtnBrowse,
    ActionUpdate,
    ActionRepair,
    ActionUninstall,
    OptDesktop,
    OptStartMenu,
    OptAutoUpdate,
    OptPurgeDataMp,
    Candidate(usize),
}

#[derive(Clone, Copy)]
struct HitRegion {
    id: ControlId,
    rect: RECT,
}

enum WizardWorkerEvent {
    Progress(u8, String),
    Done(WizardOutcome),
}

struct WizardWindowState {
    hwnd: HWND,
    edit_hwnd: HWND,
    edit_bg_brush: HBRUSH,
    icon_small: HICON,
    dpi: u32,
    fonts: FontSet,
    wizard: WizardState,
    pubkey_override: Option<String>,
    force_install: bool,
    display_progress: f32,
    hits: Vec<HitRegion>,
    hovered: Option<ControlId>,
    pressed: Option<ControlId>,
    tracking_mouse: bool,
    suppress_edit_change: bool,
    launch_after_close: bool,
    open_hub_after_close: bool,
}

impl WizardWindowState {
    fn sync_edit_visibility(&mut self) {
        if self.edit_hwnd.is_null() {
            return;
        }
        unsafe {
            if self.wizard.page == WizardPage::InstallFolder {
                let x = scale(24, self.dpi);
                let y = scale(136, self.dpi);
                let w = scale(486, self.dpi);
                let h = scale(30, self.dpi);
                windows_sys::Win32::UI::WindowsAndMessaging::MoveWindow(
                    self.edit_hwnd,
                    x + scale(8, self.dpi),
                    y + scale(6, self.dpi),
                    w - scale(16, self.dpi),
                    h - scale(10, self.dpi),
                    1,
                );
                let cur_text = self.read_edit_text();
                let want_text = self.wizard.target_dir.to_string_lossy().into_owned();
                if cur_text != want_text {
                    self.suppress_edit_change = true;
                    let w_str = to_wide(&want_text);
                    SetWindowTextW(self.edit_hwnd, w_str.as_ptr());
                    self.suppress_edit_change = false;
                }
                ShowWindow(self.edit_hwnd, SW_SHOW);
            } else {
                ShowWindow(self.edit_hwnd, SW_HIDE);
            }
        }
    }

    fn read_edit_text(&self) -> String {
        if self.edit_hwnd.is_null() {
            return String::new();
        }
        unsafe {
            let len = GetWindowTextLengthW(self.edit_hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let got = GetWindowTextW(self.edit_hwnd, buf.as_mut_ptr(), buf.len() as i32);
            String::from_utf16_lossy(&buf[..got.max(0) as usize])
        }
    }

    fn trigger_worker(&mut self) {
        let hwnd_raw = self.hwnd as usize;
        let target_dir = self.wizard.target_dir.clone();
        let action = self.wizard.action;
        let options = self.wizard.options.clone();
        let pubkey_override = self.pubkey_override.clone();
        let force = self.force_install
            || matches!(action, WizardAction::Install | WizardAction::Repair);

        self.display_progress = 5.0;
        unsafe {
            SetTimer(self.hwnd, TIMER_SMOOTH_PROGRESS, 50, None);
        }

        thread::spawn(move || {
            let send = |ev: WizardWorkerEvent| {
                let boxed = Box::into_raw(Box::new(ev));
                unsafe {
                    let ok = PostMessageW(hwnd_raw as HWND, WM_APP_WORKER_EVENT, 0, boxed as LPARAM);
                    if ok == 0 {
                        drop(Box::from_raw(boxed));
                    }
                }
            };

            if action == WizardAction::Uninstall {
                send(WizardWorkerEvent::Progress(
                    25,
                    "Removing AmericasM modules and markers (SP data\\ untouched)...".to_owned(),
                ));
                match uninstall(&target_dir, options.purge_data_mp_on_uninstall) {
                    Ok(rep) => {
                        send(WizardWorkerEvent::Progress(
                            75,
                            "Cleaning up Desktop and Start Menu shortcuts...".to_owned(),
                        ));
                        remove_user_shortcuts();
                        send(WizardWorkerEvent::Progress(
                            100,
                            "Uninstall complete. Singleplayer data\\ untouched.".to_owned(),
                        ));
                        send(WizardWorkerEvent::Done(WizardOutcome::Uninstalled {
                            removed_asi: rep.removed_asi,
                            purged_data_mp: rep.removed_data_mp,
                        }));
                    }
                    Err(err) => {
                        send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                            message: format!("Uninstall failed: {err}"),
                        }));
                    }
                }
                return;
            }

            // Install / Update / Repair flow
            let pubkey = match resolve_release_pubkey(pubkey_override.as_deref()) {
                Ok(pk) => pk,
                Err(err) => {
                    send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                        message: format!("Invalid Ed25519 release public key: {err}"),
                    }));
                    return;
                }
            };

            if let Some(sf) = default_saved_path_file() {
                let _ = save_install_path(&sf, &target_dir);
            }

            let update_res = perform_signed_github_update_with_progress(
                &target_dir,
                &pubkey,
                None,
                force,
                |pct, msg| send(WizardWorkerEvent::Progress(pct, msg.to_owned())),
            );

            match update_res {
                Ok(maybe_report) => {
                    send(WizardWorkerEvent::Progress(
                        94,
                        "Saving launcher preferences & Play-AmericasM.cmd...".to_owned(),
                    ));
                    let _ = write_launcher_config(
                        &target_dir,
                        &LauncherConfig {
                            auto_update_on_launch: options.auto_update_on_launch,
                            series_s_mode: false,
                        },
                    );
                    let _ = write_launcher_script(&target_dir);
                    if let Ok(setup_exe) = ensure_setup_exe_in_target(&target_dir) {
                        let _ = register_americasm_url_protocol_hkcu(&setup_exe);
                    }

                    send(WizardWorkerEvent::Progress(
                        97,
                        "Creating silent Windows launcher shortcuts (.lnk)...".to_owned(),
                    ));
                    let specs = build_shortcut_specs(
                        &target_dir,
                        &options,
                        known_desktop_dir().as_deref(),
                        known_start_menu_programs_dir().as_deref(),
                    );
                    let mut created = 0usize;
                    for spec in &specs {
                        if create_windows_shortcut(spec).is_ok() {
                            created += 1;
                        }
                    }

                    let (version, blake3_short, already_up_to_date) = match maybe_report {
                        Some(rep) => {
                            let short = rep.asi_blake3_hex.chars().take(16).collect();
                            (rep.installed_version, short, false)
                        }
                        None => {
                            let ver = read_installed_version(&target_dir);
                            let short = inspect_install(&target_dir, None)
                                .ok()
                                .and_then(|s| s.blake3_hex)
                                .map(|h| h.chars().take(16).collect())
                                .unwrap_or_else(|| "verified".to_owned());
                            (ver, short, true)
                        }
                    };

                    send(WizardWorkerEvent::Progress(
                        100,
                        format!("AmericasM v{version} ready ({created} shortcut(s) created)."),
                    ));
                    send(WizardWorkerEvent::Done(WizardOutcome::Installed {
                        version,
                        blake3_short,
                        already_up_to_date,
                        shortcuts_created: created,
                    }));
                }
                Err(err) => {
                    send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                        message: format!("{err}"),
                    }));
                }
            }
        });
    }

    fn handle_click(&mut self, id: ControlId) {
        match id {
            ControlId::BtnBack => {
                if self.wizard.back() {
                    self.sync_edit_visibility();
                    self.invalidate();
                }
            }
            ControlId::BtnPrimary => match self.wizard.page {
                WizardPage::Welcome | WizardPage::InstallFolder | WizardPage::Options => {
                    let started = self.wizard.advance();
                    self.sync_edit_visibility();
                    if started {
                        self.trigger_worker();
                    }
                    self.invalidate();
                }
                WizardPage::Progress => {}
                WizardPage::Complete => {
                    if matches!(self.wizard.outcome, Some(WizardOutcome::Installed { .. })) {
                        self.launch_after_close = true;
                        unsafe { DestroyWindow(self.hwnd) };
                    } else {
                        unsafe { DestroyWindow(self.hwnd) };
                    }
                }
            },
            ControlId::BtnSecondary => match self.wizard.page {
                WizardPage::Complete => {
                    if matches!(self.wizard.outcome, Some(WizardOutcome::Installed { .. })) {
                        // "Repair / Uninstall" returns cleanly to Welcome manage screen
                        self.wizard.return_to_manage();
                        self.sync_edit_visibility();
                        self.invalidate();
                    } else {
                        unsafe { DestroyWindow(self.hwnd) };
                    }
                }
                WizardPage::Progress => {}
                _ => {
                    unsafe { DestroyWindow(self.hwnd) };
                }
            },
            ControlId::BtnOpenHub => {
                if self.wizard.page == WizardPage::Complete {
                    self.open_hub_after_close = true;
                    unsafe { DestroyWindow(self.hwnd) };
                }
            }
            ControlId::BtnBrowse => {
                let init = self
                    .wizard
                    .target_dir
                    .is_dir()
                    .then_some(self.wizard.target_dir.as_path());
                if let Some(chosen) = pick_folder_modern(self.hwnd, init) {
                    self.wizard.set_target_dir(chosen);
                    self.sync_edit_visibility();
                    self.invalidate();
                }
            }
            ControlId::ActionUpdate => {
                self.wizard.select_action(WizardAction::Update);
                self.invalidate();
            }
            ControlId::ActionRepair => {
                self.wizard.select_action(WizardAction::Repair);
                self.invalidate();
            }
            ControlId::ActionUninstall => {
                self.wizard.select_action(WizardAction::Uninstall);
                self.invalidate();
            }
            ControlId::OptDesktop => {
                self.wizard.options.create_desktop_shortcut =
                    !self.wizard.options.create_desktop_shortcut;
                self.invalidate();
            }
            ControlId::OptStartMenu => {
                self.wizard.options.create_start_menu_shortcut =
                    !self.wizard.options.create_start_menu_shortcut;
                self.invalidate();
            }
            ControlId::OptAutoUpdate => {
                self.wizard.options.auto_update_on_launch =
                    !self.wizard.options.auto_update_on_launch;
                self.invalidate();
            }
            ControlId::OptPurgeDataMp => {
                self.wizard.options.purge_data_mp_on_uninstall =
                    !self.wizard.options.purge_data_mp_on_uninstall;
                self.invalidate();
            }
            ControlId::Candidate(idx) => {
                if let Some(path) = self.wizard.detected_candidates.get(idx).cloned() {
                    self.wizard.set_target_dir(path);
                    self.sync_edit_visibility();
                    self.invalidate();
                }
            }
        }
    }

    fn invalidate(&self) {
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    fn paint(&mut self, hdc: *mut core::ffi::c_void, client: RECT) {
        self.hits.clear();
        let dpi = self.dpi;
        let w = client.right - client.left;
        let h = client.bottom - client.top;

        let header_h = scale(56, dpi);
        let footer_h = scale(62, dpi);
        let content_top = header_h;
        let content_bottom = h - footer_h;

        unsafe {
            // 1. Canvas background
            fill_solid(hdc, &client, COL_BG_CANVAS);

            // 2. Top header bar (#171A21) + 1px border (#2E3A4B)
            let top_r = mk_rect(0, 0, w, header_h);
            fill_solid(hdc, &top_r, COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, header_h - 1, COL_BORDER);

            // Brand logo + title
            draw_brand_mark(
                hdc,
                self.icon_small,
                scale(18, dpi),
                scale(14, dpi),
                scale(28, dpi),
            );
            draw_text(
                hdc,
                self.fonts.section,
                COL_TEXT_PRIMARY,
                "AmericasM Setup",
                mk_rect(scale(54, dpi), scale(10, dpi), scale(160, dpi), scale(20, dpi)),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.micro,
                COL_ACCENT_BLUE,
                "V2.0 · FLAT INDUSTRIAL",
                mk_rect(scale(54, dpi), scale(31, dpi), scale(170, dpi), scale(16, dpi)),
                DT_LEFT | DT_SINGLELINE,
            );

            // Stepper bar on right side of header
            let step_start_x = scale(240, dpi);
            let step_w = (w - step_start_x - scale(14, dpi)) / 5;
            for (i, page) in WizardPage::ALL.iter().enumerate() {
                let sx = step_start_x + (i as i32) * step_w;
                let is_cur = *page == self.wizard.page;
                let is_done = page.index() < self.wizard.page.index();
                let col = if is_cur {
                    COL_TEXT_PRIMARY
                } else if is_done {
                    COL_STATUS_OK
                } else {
                    COL_TEXT_MUTED
                };
                draw_text(
                    hdc,
                    self.fonts.micro,
                    col,
                    page.short_label(),
                    mk_rect(sx, scale(18, dpi), step_w, scale(18, dpi)),
                    DT_CENTER | DT_SINGLELINE,
                );
                if is_cur {
                    let underline = mk_rect(
                        sx + scale(6, dpi),
                        header_h - scale(3, dpi),
                        step_w - scale(12, dpi),
                        scale(2, dpi),
                    );
                    fill_solid(hdc, &underline, COL_ACCENT_BLUE);
                }
            }

            // 3. Page Content
            match self.wizard.page {
                WizardPage::Welcome => self.paint_welcome(hdc, w, content_top),
                WizardPage::InstallFolder => self.paint_folder(hdc, w, content_top),
                WizardPage::Options => self.paint_options(hdc, w, content_top),
                WizardPage::Progress => self.paint_progress(hdc, w, content_top, content_bottom),
                WizardPage::Complete => self.paint_complete(hdc, w, content_top),
            }

            // 4. Bottom footer bar (#171A21) + 1px top border
            let foot_r = mk_rect(0, content_bottom, w, footer_h);
            fill_solid(hdc, &foot_r, COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, content_bottom, COL_BORDER);

            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                "AGPL-3.0 · SP data\\ UNTOUCHED",
                mk_rect(
                    scale(20, dpi),
                    content_bottom + scale(23, dpi),
                    scale(220, dpi),
                    scale(18, dpi),
                ),
                DT_LEFT | DT_SINGLELINE,
            );

            self.paint_footer_buttons(hdc, w, content_bottom, footer_h);
        }
    }

    unsafe fn paint_welcome(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32) {
        let dpi = self.dpi;
        let pad = scale(24, dpi);
        let cw = w - pad * 2;

        let (headline, subtitle) = match &self.wizard.mode {
            WizardMode::ExistingInstall {
                installed_version, ..
            } => {
                let ver = installed_version
                    .as_deref()
                    .map(|v| format!(" (v{v} detected)"))
                    .unwrap_or_default();
                (
                    format!("Manage AmericasM Installation{ver}"),
                    "Existing installation detected. Choose Update, Repair, or Uninstall below.",
                )
            }
            WizardMode::FreshInstall => (
                "Install AmericasM Multiplayer".to_owned(),
                "Standalone multiplayer client for Leonida — clean, verified, and isolated.",
            ),
        };

        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                &headline,
                mk_rect(pad, top + scale(18, dpi), cw, scale(28, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                subtitle,
                mk_rect(pad, top + scale(48, dpi), cw, scale(20, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            // What AmericasM installs card (#232C39)
            let card_y = top + scale(76, dpi);
            let card_h = scale(110, dpi);
            let card_r = mk_rect(pad, card_y, cw, card_h);
            draw_flat_box(hdc, &card_r, COL_BG_SURFACE, COL_BORDER);
            draw_text(
                hdc,
                self.fonts.micro,
                COL_ACCENT_BLUE,
                "FILES INSTALLED (STRICTLY ISOLATED)",
                mk_rect(
                    pad + scale(14, dpi),
                    card_y + scale(10, dpi),
                    cw - scale(28, dpi),
                    scale(16, dpi),
                ),
                DT_LEFT | DT_SINGLELINE,
            );

            let items = [
                ("mods\\americasm.asi", "Verified standalone multiplayer client runtime"),
                (
                    "mods\\americasm-signatures.toml",
                    "Game compatibility signatures",
                ),
                (
                    "data-mp\\",
                    "Isolated multiplayer cache, NUI profile & config",
                ),
            ];
            for (idx, (path, desc)) in items.iter().enumerate() {
                let ry = card_y + scale(32 + (idx as i32) * 24, dpi);
                draw_text(
                    hdc,
                    self.fonts.mono,
                    COL_TEXT_PRIMARY,
                    path,
                    mk_rect(pad + scale(14, dpi), ry, scale(236, dpi), scale(18, dpi)),
                    DT_LEFT | DT_SINGLELINE,
                );
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_SECONDARY,
                    desc,
                    mk_rect(
                        pad + scale(252, dpi),
                        ry,
                        cw - scale(266, dpi),
                        scale(18, dpi),
                    ),
                    DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }

            // Two crisp guarantee cards side-by-side
            let badge_y = card_y + card_h + scale(12, dpi);
            let badge_h = scale(64, dpi);
            let gap = scale(12, dpi);
            let half_w = (cw - gap) / 2;

            // Left: Singleplayer Isolation guarantee
            let sp_r = mk_rect(pad, badge_y, half_w, badge_h);
            draw_flat_box(hdc, &sp_r, COL_BG_SURFACE, COL_BORDER);
            fill_solid(
                hdc,
                &mk_rect(sp_r.left + 1, sp_r.top + 1, scale(3, dpi), badge_h - 2),
                COL_STATUS_OK,
            );
            draw_text(
                hdc,
                self.fonts.body_bold,
                COL_STATUS_OK,
                "Singleplayer Saves Protected",
                mk_rect(
                    sp_r.left + scale(14, dpi),
                    sp_r.top + scale(10, dpi),
                    half_w - scale(22, dpi),
                    scale(18, dpi),
                ),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                "Singleplayer saves (data\\) are NEVER modified.",
                mk_rect(
                    sp_r.left + scale(14, dpi),
                    sp_r.top + scale(30, dpi),
                    half_w - scale(22, dpi),
                    scale(28, dpi),
                ),
                DT_LEFT | DT_WORDBREAK,
            );

            // Right: Cryptographic verification guarantee
            let sig_r = mk_rect(pad + half_w + gap, badge_y, cw - half_w - gap, badge_h);
            draw_flat_box(hdc, &sig_r, COL_BG_SURFACE, COL_BORDER);
            fill_solid(
                hdc,
                &mk_rect(sig_r.left + 1, sig_r.top + 1, scale(3, dpi), badge_h - 2),
                COL_ACCENT_BLUE,
            );
            draw_text(
                hdc,
                self.fonts.body_bold,
                COL_ACCENT_BLUE,
                "Ed25519 + BLAKE3 Verified",
                mk_rect(
                    sig_r.left + scale(14, dpi),
                    sig_r.top + scale(10, dpi),
                    (cw - half_w - gap) - scale(22, dpi),
                    scale(18, dpi),
                ),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                "Cryptographically verified releases before any write.",
                mk_rect(
                    sig_r.left + scale(14, dpi),
                    sig_r.top + scale(30, dpi),
                    (cw - half_w - gap) - scale(22, dpi),
                    scale(28, dpi),
                ),
                DT_LEFT | DT_WORDBREAK,
            );

            // Existing install action switcher (Update / Repair / Uninstall)
            if matches!(self.wizard.mode, WizardMode::ExistingInstall { .. }) {
                let row_y = badge_y + badge_h + scale(14, dpi);
                let btn_h = scale(34, dpi);
                let bw = (cw - gap * 2) / 3;
                let actions = [
                    (ControlId::ActionUpdate, WizardAction::Update, "Update"),
                    (ControlId::ActionRepair, WizardAction::Repair, "Repair"),
                    (
                        ControlId::ActionUninstall,
                        WizardAction::Uninstall,
                        "Uninstall",
                    ),
                ];
                for (i, (cid, act, label)) in actions.iter().enumerate() {
                    let r = mk_rect(pad + (i as i32) * (bw + gap), row_y, bw, btn_h);
                    let selected = self.wizard.action == *act;
                    let hovered = self.hovered == Some(*cid);
                    let fill = if selected || hovered {
                        COL_BG_SURFACE_HOVER
                    } else {
                        COL_BG_INSET
                    };
                    let border = if selected {
                        if *act == WizardAction::Uninstall {
                            COL_STATUS_DANGER
                        } else {
                            COL_ACCENT_BLUE
                        }
                    } else {
                        COL_BORDER
                    };
                    let text_col = if selected {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    };
                    draw_flat_box(hdc, &r, fill, border);
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        text_col,
                        label,
                        r,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                    self.hits.push(HitRegion { id: *cid, rect: r });
                }
            }
        }
    }

    unsafe fn paint_folder(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32) {
        let dpi = self.dpi;
        let pad = scale(24, dpi);
        let cw = w - pad * 2;

        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                "Choose Install Folder",
                mk_rect(pad, top + scale(18, dpi), cw, scale(28, dpi)),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                "Select your host runtime directory (containing bin\\larp.exe and game-dir.txt).",
                mk_rect(pad, top + scale(48, dpi), cw, scale(20, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            // Path input frame around the Win32 EDIT control + Browse button
            let row_y = top + scale(80, dpi);
            let row_h = scale(30, dpi);
            let edit_w = scale(486, dpi);
            let edit_frame = mk_rect(pad, row_y, edit_w, row_h);
            draw_flat_box(hdc, &edit_frame, COL_BG_INSET, COL_BORDER);

            let browse_x = pad + edit_w + scale(10, dpi);
            let browse_w = cw - edit_w - scale(10, dpi);
            let browse_r = mk_rect(browse_x, row_y, browse_w, row_h);
            let b_fill = if self.hovered == Some(ControlId::BtnBrowse) {
                COL_BG_SURFACE_HOVER
            } else {
                COL_BG_SURFACE
            };
            draw_flat_box(hdc, &browse_r, b_fill, COL_BORDER);
            draw_text(
                hdc,
                self.fonts.body_bold,
                COL_TEXT_PRIMARY,
                "Browse...",
                browse_r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            self.hits.push(HitRegion {
                id: ControlId::BtnBrowse,
                rect: browse_r,
            });

            // Live validation status card
            let val_y = row_y + row_h + scale(16, dpi);
            let val_h = scale(74, dpi);
            let val_r = mk_rect(pad, val_y, cw, val_h);
            let (accent, badge_title) = match &self.wizard.validation {
                FolderValidation::Valid { .. } => (COL_STATUS_OK, "READY — VALID HOST RUNTIME"),
                FolderValidation::NeedsAttention { .. } => {
                    (COL_STATUS_WARN, "NEEDS ATTENTION — VERIFY FOLDER")
                }
                FolderValidation::Invalid { .. } => (COL_STATUS_DANGER, "INVALID FOLDER"),
            };
            draw_flat_box(hdc, &val_r, COL_BG_SURFACE, COL_BORDER);
            fill_solid(
                hdc,
                &mk_rect(val_r.left + 1, val_r.top + 1, scale(4, dpi), val_h - 2),
                accent,
            );
            draw_text(
                hdc,
                self.fonts.micro,
                accent,
                badge_title,
                mk_rect(
                    val_r.left + scale(16, dpi),
                    val_r.top + scale(10, dpi),
                    cw - scale(28, dpi),
                    scale(16, dpi),
                ),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                self.wizard.validation.summary(),
                mk_rect(
                    val_r.left + scale(16, dpi),
                    val_r.top + scale(29, dpi),
                    cw - scale(28, dpi),
                    scale(36, dpi),
                ),
                DT_LEFT | DT_WORDBREAK,
            );

            // Auto-detected candidate quick-pick list (up to 3)
            let cand_y = val_y + val_h + scale(16, dpi);
            if !self.wizard.detected_candidates.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    COL_TEXT_MUTED,
                    "AUTO-DETECTED FOLDERS",
                    mk_rect(pad, cand_y, cw, scale(16, dpi)),
                    DT_LEFT | DT_SINGLELINE,
                );
                for (i, cand) in self.wizard.detected_candidates.iter().take(3).enumerate() {
                    let cy = cand_y + scale(20 + (i as i32) * 28, dpi);
                    let cr = mk_rect(pad, cy, cw, scale(24, dpi));
                    let is_sel = *cand == self.wizard.target_dir;
                    let is_hov = self.hovered == Some(ControlId::Candidate(i));
                    let fill = if is_sel || is_hov {
                        COL_BG_SURFACE_HOVER
                    } else {
                        COL_BG_INSET
                    };
                    let bdr = if is_sel { COL_ACCENT_BLUE } else { COL_BORDER_SUBTLE };
                    draw_flat_box(hdc, &cr, fill, bdr);
                    let label = cand.to_string_lossy();
                    draw_text(
                        hdc,
                        self.fonts.mono,
                        if is_sel {
                            COL_TEXT_PRIMARY
                        } else {
                            COL_TEXT_SECONDARY
                        },
                        &label,
                        mk_rect(
                            cr.left + scale(10, dpi),
                            cr.top + scale(4, dpi),
                            cw - scale(20, dpi),
                            scale(18, dpi),
                        ),
                        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                    self.hits.push(HitRegion {
                        id: ControlId::Candidate(i),
                        rect: cr,
                    });
                }
            }
        }
    }

    unsafe fn paint_options(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32) {
        let dpi = self.dpi;
        let pad = scale(24, dpi);
        let cw = w - pad * 2;
        let is_uninstall = self.wizard.action.is_uninstall();

        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                if is_uninstall {
                    "Uninstall Options"
                } else {
                    "Installation Options"
                },
                mk_rect(pad, top + scale(18, dpi), cw, scale(28, dpi)),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                if is_uninstall {
                    "Choose whether to keep or remove isolated multiplayer cache in data-mp\\."
                } else {
                    "Configure shortcuts and silent signed auto-updates (all recommended enabled)."
                },
                mk_rect(pad, top + scale(48, dpi), cw, scale(20, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            if is_uninstall {
                self.paint_checkbox_card(
                    hdc,
                    ControlId::OptPurgeDataMp,
                    mk_rect(pad, top + scale(84, dpi), cw, scale(64, dpi)),
                    self.wizard.options.purge_data_mp_on_uninstall,
                    "Also purge isolated data-mp\\ folder",
                    "Deletes multiplayer cache, NUI profile, and config. Singleplayer data\\ is NEVER touched.",
                );
            } else {
                let opts = [
                    (
                        ControlId::OptDesktop,
                        self.wizard.options.create_desktop_shortcut,
                        "Create Desktop shortcut (\"Play AmericasM\")",
                        "One-click silent launcher shortcut on your Windows Desktop.",
                    ),
                    (
                        ControlId::OptStartMenu,
                        self.wizard.options.create_start_menu_shortcut,
                        "Create Start Menu shortcut",
                        "Adds Play AmericasM to Start Menu \\ Programs \\ AmericasM.",
                    ),
                    (
                        ControlId::OptAutoUpdate,
                        self.wizard.options.auto_update_on_launch,
                        "Automatic signed updates on launch",
                        "Silently checks Ed25519 + BLAKE3 verified GitHub Releases before starting.",
                    ),
                ];
                for (i, (cid, checked, title, desc)) in opts.iter().enumerate() {
                    let cy = top + scale(82 + (i as i32) * 74, dpi);
                    self.paint_checkbox_card(
                        hdc,
                        *cid,
                        mk_rect(pad, cy, cw, scale(64, dpi)),
                        *checked,
                        title,
                        desc,
                    );
                }
            }
        }
    }

    unsafe fn paint_checkbox_card(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: ControlId,
        rect: RECT,
        checked: bool,
        title: &str,
        desc: &str,
    ) {
        let dpi = self.dpi;
        let fill = if self.hovered == Some(id) {
            COL_BG_SURFACE_HOVER
        } else {
            COL_BG_SURFACE
        };
        let border = if checked { COL_ACCENT_BLUE } else { COL_BORDER };
        unsafe {
            draw_flat_box(hdc, &rect, fill, border);

            // Crisp flat square checkbox
            let cb_sz = scale(18, dpi);
            let cb_x = rect.left + scale(16, dpi);
            let cb_y = rect.top + (rect.bottom - rect.top - cb_sz) / 2;
            let cb_r = mk_rect(cb_x, cb_y, cb_sz, cb_sz);
            if checked {
                draw_flat_box(hdc, &cb_r, COL_ACCENT_BLUE, COL_ACCENT_BLUE);
                let pen = CreatePen(PS_SOLID, scale(2, dpi).max(2), COL_BG_INSET);
                let old_p = SelectObject(hdc, pen);
                MoveToEx(hdc, cb_x + scale(4, dpi), cb_y + scale(9, dpi), null_mut());
                LineTo(hdc, cb_x + scale(7, dpi), cb_y + scale(13, dpi));
                LineTo(hdc, cb_x + scale(14, dpi), cb_y + scale(5, dpi));
                SelectObject(hdc, old_p);
                DeleteObject(pen);
            } else {
                draw_flat_box(hdc, &cb_r, COL_BG_INSET, COL_BORDER);
            }

            let tx = cb_x + cb_sz + scale(14, dpi);
            let tw = rect.right - tx - scale(14, dpi);
            draw_text(
                hdc,
                self.fonts.body_bold,
                COL_TEXT_PRIMARY,
                title,
                mk_rect(tx, rect.top + scale(11, dpi), tw, scale(18, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                desc,
                mk_rect(tx, rect.top + scale(33, dpi), tw, scale(20, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
        self.hits.push(HitRegion { id, rect });
    }

    unsafe fn paint_progress(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        top: i32,
        bottom: i32,
    ) {
        let dpi = self.dpi;
        let pad = scale(24, dpi);
        let cw = w - pad * 2;
        let pct_int = self.display_progress.round().clamp(0.0, 100.0) as i32;

        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                self.wizard.action.progress_heading(),
                mk_rect(pad, top + scale(18, dpi), cw - scale(64, dpi), scale(28, dpi)),
                DT_LEFT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.section,
                COL_ACCENT_BLUE,
                &format!("{pct_int}%"),
                mk_rect(w - pad - scale(60, dpi), top + scale(21, dpi), scale(60, dpi), scale(22, dpi)),
                DT_RIGHT | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                &self.wizard.status_headline,
                mk_rect(pad, top + scale(49, dpi), cw, scale(20, dpi)),
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            // Flat Industrial progress bar (#11161E well, 1px #2E3A4B border, solid #4CA3E8 fill)
            let bar_y = top + scale(78, dpi);
            let bar_h = scale(14, dpi);
            let bar_r = mk_rect(pad, bar_y, cw, bar_h);
            draw_flat_box(hdc, &bar_r, COL_BG_INSET, COL_BORDER);
            let fill_w = ((cw - 2) * pct_int) / 100;
            if fill_w > 0 {
                let fill_r = mk_rect(pad + 1, bar_y + 1, fill_w, bar_h - 2);
                fill_solid(hdc, &fill_r, COL_ACCENT_BLUE);
            }

            // Step-by-step readable log panel (#11161E)
            let log_y = bar_y + bar_h + scale(16, dpi);
            let log_h = (bottom - log_y - scale(16, dpi)).max(scale(120, dpi));
            let log_r = mk_rect(pad, log_y, cw, log_h);
            draw_flat_box(hdc, &log_r, COL_BG_INSET, COL_BORDER);

            let line_h = scale(19, dpi);
            let max_lines = ((log_h - scale(16, dpi)) / line_h).max(1) as usize;
            let total = self.wizard.log_lines.len();
            let start = total.saturating_sub(max_lines);
            for (i, line) in self.wizard.log_lines[start..].iter().enumerate() {
                let ly = log_y + scale(8, dpi) + (i as i32) * line_h;
                let is_last = start + i + 1 == total;
                draw_text(
                    hdc,
                    self.fonts.mono,
                    if is_last {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    &format!("> {line}"),
                    mk_rect(pad + scale(12, dpi), ly, cw - scale(24, dpi), line_h),
                    DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }
    }

    unsafe fn paint_complete(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32) {
        let dpi = self.dpi;
        let pad = scale(24, dpi);
        let cw = w - pad * 2;

        unsafe {
            match &self.wizard.outcome {
                Some(WizardOutcome::Installed {
                    version,
                    blake3_short,
                    already_up_to_date,
                    shortcuts_created,
                }) => {
                    let banner_r = mk_rect(pad, top + scale(18, dpi), cw, scale(66, dpi));
                    draw_flat_box(hdc, &banner_r, COL_BG_SURFACE, COL_BORDER);
                    fill_solid(
                        hdc,
                        &mk_rect(
                            banner_r.left + 1,
                            banner_r.top + 1,
                            scale(4, dpi),
                            scale(64, dpi),
                        ),
                        COL_STATUS_OK,
                    );
                    draw_text(
                        hdc,
                        self.fonts.title,
                        COL_STATUS_OK,
                        if *already_up_to_date {
                            "AmericasM Is Up To Date"
                        } else {
                            "AmericasM Installed Successfully"
                        },
                        mk_rect(
                            pad + scale(16, dpi),
                            top + scale(26, dpi),
                            cw - scale(28, dpi),
                            scale(26, dpi),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_TEXT_SECONDARY,
                        "Ed25519 + BLAKE3 verification passed. Click Launch AmericasM to play.",
                        mk_rect(
                            pad + scale(16, dpi),
                            top + scale(55, dpi),
                            cw - scale(28, dpi),
                            scale(20, dpi),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );

                    let card_y = top + scale(100, dpi);
                    let card_r = mk_rect(pad, card_y, cw, scale(152, dpi));
                    draw_flat_box(hdc, &card_r, COL_BG_SURFACE, COL_BORDER);

                    let folder_str = self.wizard.target_dir.to_string_lossy().into_owned();
                    let rows = [
                        ("Installed Version", format!("v{version}"), COL_TEXT_PRIMARY),
                        ("Module BLAKE3", format!("{blake3_short}..."), COL_ACCENT_BLUE),
                        ("Install Folder", folder_str, COL_TEXT_PRIMARY),
                        (
                            "Shortcuts Created",
                            format!("{shortcuts_created} (.lnk silent launcher)"),
                            COL_TEXT_SECONDARY,
                        ),
                        (
                            "Singleplayer data\\",
                            "UNTOUCHED".to_owned(),
                            COL_STATUS_OK,
                        ),
                    ];
                    for (i, (k, v, col)) in rows.iter().enumerate() {
                        let ry = card_y + scale(14 + (i as i32) * 26, dpi);
                        draw_text(
                            hdc,
                            self.fonts.body_bold,
                            COL_TEXT_MUTED,
                            k,
                            mk_rect(pad + scale(16, dpi), ry, scale(160, dpi), scale(20, dpi)),
                            DT_LEFT | DT_SINGLELINE,
                        );
                        draw_text(
                            hdc,
                            self.fonts.mono,
                            *col,
                            v,
                            mk_rect(
                                pad + scale(180, dpi),
                                ry,
                                cw - scale(196, dpi),
                                scale(20, dpi),
                            ),
                            DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
                        );
                    }
                }
                Some(WizardOutcome::Uninstalled {
                    removed_asi,
                    purged_data_mp,
                }) => {
                    let banner_r = mk_rect(pad, top + scale(18, dpi), cw, scale(66, dpi));
                    draw_flat_box(hdc, &banner_r, COL_BG_SURFACE, COL_BORDER);
                    fill_solid(
                        hdc,
                        &mk_rect(
                            banner_r.left + 1,
                            banner_r.top + 1,
                            scale(4, dpi),
                            scale(64, dpi),
                        ),
                        COL_STATUS_OK,
                    );
                    draw_text(
                        hdc,
                        self.fonts.title,
                        COL_TEXT_PRIMARY,
                        "AmericasM Uninstalled",
                        mk_rect(
                            pad + scale(16, dpi),
                            top + scale(26, dpi),
                            cw - scale(28, dpi),
                            scale(26, dpi),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_TEXT_SECONDARY,
                        "AmericasM files and shortcuts were cleanly removed.",
                        mk_rect(
                            pad + scale(16, dpi),
                            top + scale(55, dpi),
                            cw - scale(28, dpi),
                            scale(20, dpi),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );

                    let card_y = top + scale(100, dpi);
                    let card_r = mk_rect(pad, card_y, cw, scale(104, dpi));
                    draw_flat_box(hdc, &card_r, COL_BG_SURFACE, COL_BORDER);
                    let rows = [
                        (
                            "Removed americasm.asi",
                            if *removed_asi { "Yes" } else { "Already absent" },
                            COL_TEXT_PRIMARY,
                        ),
                        (
                            "Purged data-mp\\",
                            if *purged_data_mp { "Yes" } else { "Preserved" },
                            COL_TEXT_SECONDARY,
                        ),
                        ("Singleplayer data\\", "UNTOUCHED", COL_STATUS_OK),
                    ];
                    for (i, (k, v, col)) in rows.iter().enumerate() {
                        let ry = card_y + scale(14 + (i as i32) * 26, dpi);
                        draw_text(
                            hdc,
                            self.fonts.body_bold,
                            COL_TEXT_MUTED,
                            k,
                            mk_rect(pad + scale(16, dpi), ry, scale(180, dpi), scale(20, dpi)),
                            DT_LEFT | DT_SINGLELINE,
                        );
                        draw_text(
                            hdc,
                            self.fonts.mono,
                            *col,
                            v,
                            mk_rect(
                                pad + scale(200, dpi),
                                ry,
                                cw - scale(216, dpi),
                                scale(20, dpi),
                            ),
                            DT_LEFT | DT_SINGLELINE,
                        );
                    }
                }
                Some(WizardOutcome::Failed { message }) => {
                    let banner_r = mk_rect(pad, top + scale(18, dpi), cw, scale(140, dpi));
                    draw_flat_box(hdc, &banner_r, COL_BG_SURFACE, COL_STATUS_DANGER);
                    fill_solid(
                        hdc,
                        &mk_rect(
                            banner_r.left + 1,
                            banner_r.top + 1,
                            scale(4, dpi),
                            scale(138, dpi),
                        ),
                        COL_STATUS_DANGER,
                    );
                    draw_text(
                        hdc,
                        self.fonts.title,
                        COL_STATUS_DANGER,
                        "Operation Did Not Complete",
                        mk_rect(
                            pad + scale(16, dpi),
                            top + scale(28, dpi),
                            cw - scale(28, dpi),
                            scale(26, dpi),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_TEXT_PRIMARY,
                        message,
                        mk_rect(
                            pad + scale(16, dpi),
                            top + scale(62, dpi),
                            cw - scale(28, dpi),
                            scale(84, dpi),
                        ),
                        DT_LEFT | DT_WORDBREAK,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_STATUS_OK,
                        "No files were corrupted — Singleplayer data\\ remains UNTOUCHED.",
                        mk_rect(pad, top + scale(174, dpi), cw, scale(22, dpi)),
                        DT_LEFT | DT_SINGLELINE,
                    );
                }
                None => {}
            }
        }
    }

    unsafe fn paint_footer_buttons(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        footer_top: i32,
        footer_h: i32,
    ) {
        let dpi = self.dpi;
        let btn_h = scale(34, dpi);
        let by = footer_top + (footer_h - btn_h) / 2;
        let gap = scale(10, dpi);
        let mut right_edge = w - scale(20, dpi);

        // Helper closure to paint a flat industrial button right-to-left
        let mut draw_btn = |id: ControlId,
                            label: &str,
                            btn_w: i32,
                            kind: u8,
                            enabled: bool| {
            right_edge -= btn_w;
            let r = mk_rect(right_edge, by, btn_w, btn_h);
            let hovered = enabled && self.hovered == Some(id);
            let pressed = enabled && self.pressed == Some(id);
            let (fill, border, text_col) = if !enabled {
                (COL_BG_INSET, COL_BORDER_SUBTLE, COL_TEXT_MUTED)
            } else {
                match kind {
                    1 => {
                        // Primary green CTA (#5B8E1C)
                        let f = if pressed {
                            COL_ACCENT_PLAY_PRESS
                        } else if hovered {
                            COL_ACCENT_PLAY_HOVER
                        } else {
                            COL_ACCENT_PLAY
                        };
                        (f, f, COL_TEXT_PRIMARY)
                    }
                    2 => {
                        // Danger CTA (#D94444)
                        let f = if hovered {
                            COL_STATUS_DANGER_HOVER
                        } else {
                            COL_STATUS_DANGER
                        };
                        (f, f, COL_TEXT_PRIMARY)
                    }
                    _ => {
                        // Secondary flat industrial button
                        let f = if hovered {
                            COL_BG_SURFACE_HOVER
                        } else {
                            COL_BG_SURFACE
                        };
                        (f, COL_BORDER, COL_TEXT_PRIMARY)
                    }
                }
            };
            unsafe {
                draw_flat_box(hdc, &r, fill, border);
                draw_text(
                    hdc,
                    self.fonts.body_bold,
                    text_col,
                    label,
                    r,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            if enabled {
                self.hits.push(HitRegion { id, rect: r });
            }
            right_edge -= gap;
        };

        match self.wizard.page {
            WizardPage::Welcome => {
                draw_btn(ControlId::BtnPrimary, "Next", scale(104, dpi), 1, true);
                draw_btn(ControlId::BtnSecondary, "Cancel", scale(88, dpi), 0, true);
            }
            WizardPage::InstallFolder => {
                draw_btn(
                    ControlId::BtnPrimary,
                    "Next",
                    scale(104, dpi),
                    1,
                    self.wizard.can_go_next(),
                );
                draw_btn(ControlId::BtnBack, "Back", scale(88, dpi), 0, true);
                draw_btn(ControlId::BtnSecondary, "Cancel", scale(88, dpi), 0, true);
            }
            WizardPage::Options => {
                let kind = if self.wizard.action.is_uninstall() {
                    2
                } else {
                    1
                };
                draw_btn(
                    ControlId::BtnPrimary,
                    self.wizard.action.primary_verb(),
                    scale(152, dpi),
                    kind,
                    self.wizard.can_go_next(),
                );
                draw_btn(ControlId::BtnBack, "Back", scale(88, dpi), 0, true);
                draw_btn(ControlId::BtnSecondary, "Cancel", scale(88, dpi), 0, true);
            }
            WizardPage::Progress => {
                draw_btn(ControlId::BtnPrimary, "Working...", scale(116, dpi), 0, false);
            }
            WizardPage::Complete => {
                if matches!(self.wizard.outcome, Some(WizardOutcome::Installed { .. })) {
                    draw_btn(
                        ControlId::BtnPrimary,
                        "Launch AmericasM",
                        scale(150, dpi),
                        1,
                        true,
                    );
                    draw_btn(
                        ControlId::BtnOpenHub,
                        "Quick-Play Hub",
                        scale(124, dpi),
                        0,
                        true,
                    );
                    draw_btn(
                        ControlId::BtnSecondary,
                        "Repair / Uninstall",
                        scale(130, dpi),
                        0,
                        true,
                    );
                } else {
                    draw_btn(ControlId::BtnPrimary, "Close", scale(104, dpi), 1, true);
                    if self.wizard.can_go_back() {
                        draw_btn(ControlId::BtnBack, "Back", scale(88, dpi), 0, true);
                    }
                }
            }
        }
    }
}

/// Launches the native Win32 Flat Industrial 5-page Setup Wizard (`640×460` DPI-scaled).
pub fn run_setup_wizard(pubkey_override: Option<String>, force: bool) -> Result<()> {
    let remembered = default_saved_path_file()
        .as_deref()
        .and_then(load_saved_install_path);
    let detected = auto_detect_install_dirs();
    let wizard = WizardState::new(remembered, detected);

    let (launch_target, open_hub_target) = run_wizard_window(wizard, pubkey_override, force)?;
    if let Some(target_dir) = open_hub_target {
        return run_quick_play_hub(Some(target_dir));
    }
    if let Some(target_dir) = launch_target {
        // Hand off directly to the silent game launch (zero console window).
        spawn_game_silent(&target_dir)?;
    }
    Ok(())
}

fn run_wizard_window(
    wizard: WizardState,
    pubkey_override: Option<String>,
    force_install: bool,
) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("AmericasMSetupWizardWnd");
        let icon_big = load_app_icon(hinstance, 32);
        let icon_small = load_app_icon(hinstance, 16);
        let cursor = LoadCursorW(null_mut(), IDC_ARROW);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0x0003, // CS_HREDRAW | CS_VREDRAW
            lpfnWndProc: Some(wizard_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_big,
            hCursor: cursor,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&wc);

        let sys_dpi = GetDpiForSystem().max(96);
        let win_w = scale(640, sys_dpi);
        let win_h = scale(460, sys_dpi);
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        let x = work.left + ((work.right - work.left) - win_w) / 2;
        let y = work.top + ((work.bottom - work.top) - win_h) / 2;

        let state = Box::new(WizardWindowState {
            hwnd: null_mut(),
            edit_hwnd: null_mut(),
            edit_bg_brush: CreateSolidBrush(COL_BG_INSET),
            icon_small: load_app_icon(hinstance, scale(28, sys_dpi)),
            dpi: sys_dpi,
            fonts: FontSet::create(sys_dpi),
            wizard,
            pubkey_override,
            force_install,
            display_progress: 0.0,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            tracking_mouse: false,
            suppress_edit_change: false,
            launch_after_close: false,
            open_hub_after_close: false,
        });
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM Setup");
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            x,
            y,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            hinstance,
            state_ptr.cast(),
        );
        if hwnd.is_null() {
            let st = Box::from_raw(state_ptr);
            DeleteObject(st.edit_bg_brush);
            anyhow::bail!("failed to create AmericasM Setup window");
        }

        apply_dark_titlebar(hwnd);
        if !icon_big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1, icon_big as LPARAM);
        }
        if !icon_small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0, icon_small as LPARAM);
        }
        ShowWindow(hwnd, SW_SHOW);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }

        let final_state = Box::from_raw(state_ptr);
        DeleteObject(final_state.edit_bg_brush);
        let launch_dir = if final_state.launch_after_close {
            Some(final_state.wizard.target_dir.clone())
        } else {
            None
        };
        let hub_dir = if final_state.open_hub_after_close {
            Some(final_state.wizard.target_dir.clone())
        } else {
            None
        };
        Ok((launch_dir, hub_dir))
    }
}

unsafe extern "system" fn wizard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !cs.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WizardWindowState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_CREATE => {
                st.hwnd = hwnd;
                let dpi = GetDpiForWindow(hwnd).max(96);
                if dpi != st.dpi {
                    st.dpi = dpi;
                    st.fonts = FontSet::create(dpi);
                }
                let edit_cls = to_wide("EDIT");
                let init_text = to_wide_path(&st.wizard.target_dir);
                let hinst = GetModuleHandleW(null());
                st.edit_hwnd = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    init_text.as_ptr(),
                    WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL,
                    0,
                    0,
                    100,
                    24,
                    hwnd,
                    EDIT_PATH_ID as usize as HMENU,
                    hinst,
                    null(),
                );
                if !st.edit_hwnd.is_null() {
                    SendMessageW(st.edit_hwnd, WM_SETFONT, st.fonts.mono as WPARAM, 1);
                }
                st.sync_edit_visibility();
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &raw mut client);
                let w = (client.right - client.left).max(1);
                let h = (client.bottom - client.top).max(1);

                // Double-buffered offscreen bitmap paint -> ZERO flicker!
                let mem_dc = CreateCompatibleDC(hdc);
                let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);
                st.paint(mem_dc, client);
                BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(mem_bmp);
                DeleteDC(mem_dc);
                EndPaint(hwnd, &ps);
                0
            }
            WM_CTLCOLOREDIT => {
                let hdc = wparam as *mut core::ffi::c_void;
                SetTextColor(hdc, COL_TEXT_PRIMARY);
                SetBkColor(hdc, COL_BG_INSET);
                st.edit_bg_brush as LRESULT
            }
            WM_COMMAND => {
                let id = (wparam & 0xFFFF) as i32;
                let code = ((wparam >> 16) & 0xFFFF) as u32;
                if id == EDIT_PATH_ID && code == EN_CHANGE && !st.suppress_edit_change {
                    let txt = st.read_edit_text();
                    st.wizard.set_target_dir(PathBuf::from(txt.trim()));
                    st.invalidate();
                }
                0
            }
            WM_MOUSEMOVE => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                if !st.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&raw mut tme);
                    st.tracking_mouse = true;
                }
                let hit = st
                    .hits
                    .iter()
                    .rev()
                    .find(|h| pt_in_rect(&h.rect, x, y))
                    .map(|h| h.id);
                if hit != st.hovered {
                    st.hovered = hit;
                    st.invalidate();
                }
                0
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                if st.hovered.is_some() {
                    st.hovered = None;
                    st.invalidate();
                }
                0
            }
            WM_SETCURSOR => {
                if (lparam & 0xFFFF) as u32 == 1 {
                    let cur_id = if st.hovered.is_some() {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    };
                    SetCursor(LoadCursorW(null_mut(), cur_id));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let hit = st
                    .hits
                    .iter()
                    .rev()
                    .find(|h| pt_in_rect(&h.rect, x, y))
                    .map(|h| h.id);
                if hit.is_some() {
                    SetFocus(hwnd);
                    SetCapture(hwnd);
                    st.pressed = hit;
                    st.invalidate();
                }
                0
            }
            WM_LBUTTONUP => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let pressed = st.pressed.take();
                ReleaseCapture();
                if let Some(pid) = pressed {
                    let still_over = st
                        .hits
                        .iter()
                        .rev()
                        .find(|h| pt_in_rect(&h.rect, x, y))
                        .map(|h| h.id)
                        == Some(pid);
                    if still_over {
                        st.handle_click(pid);
                    } else {
                        st.invalidate();
                    }
                }
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if vk == VK_RETURN {
                    st.handle_click(ControlId::BtnPrimary);
                    return 0;
                }
                if vk == VK_ESCAPE && !st.wizard.operation_running {
                    DestroyWindow(hwnd);
                    return 0;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER => {
                if wparam == TIMER_SMOOTH_PROGRESS && st.wizard.operation_running {
                    let target = st.wizard.progress_pct as f32;
                    if (target - st.display_progress).abs() > 0.4 {
                        st.display_progress += (target - st.display_progress) * 0.28;
                        st.invalidate();
                    }
                }
                0
            }
            WM_APP_WORKER_EVENT => {
                let ev = Box::from_raw(lparam as *mut WizardWorkerEvent);
                match *ev {
                    WizardWorkerEvent::Progress(pct, text) => {
                        st.wizard.push_progress(pct, text);
                        st.invalidate();
                    }
                    WizardWorkerEvent::Done(outcome) => {
                        st.display_progress = 100.0;
                        st.wizard.finish(outcome);
                        st.sync_edit_visibility();
                        st.invalidate();
                    }
                }
                0
            }
            WM_CLOSE => {
                if !st.wizard.operation_running {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// -----------------------------------------------------------------------------
// Compact Silent GUI Launcher Splash (`420x180` DPI-scaled, Zero Console Flash)
// -----------------------------------------------------------------------------

enum SplashWorkerEvent {
    Progress(u8, String),
    Launched,
    Failed(String),
}

struct SplashState {
    hwnd: HWND,
    icon: HICON,
    dpi: u32,
    fonts: FontSet,
    target_pct: u8,
    display_pct: f32,
    status: String,
    error_message: Option<String>,
    close_rect: RECT,
    close_hovered: bool,
}

/// Runs the sleek `420×180` Flat Industrial silent launcher splash:
/// checks/applies signed updates (when enabled), then spawns `larp.exe` with `LARP_MP=0`,
/// `AMERICASM_MP=1`, `CTA_MP=1`, `LARP_DATA_DIR=<target>\data-mp` and zero console window!
pub fn run_silent_launcher_splash(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
) -> Result<()> {
    run_silent_launcher_splash_with_server(target_override, pubkey_override, None)
}

/// Runs the silent launcher splash and forwards an optional validated `americasm://connect/`
/// server target via `AMERICASM_SERVER` (never touching SP `data\`).
pub fn run_silent_launcher_splash_with_server(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
) -> Result<()> {
    let target_dir = resolve_launch_target(target_override)?;

    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("AmericasMLaunchSplashWnd");
        let icon_big = load_app_icon(hinstance, 32);
        let icon_small = load_app_icon(hinstance, 16);
        let cursor = LoadCursorW(null_mut(), IDC_ARROW);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0x0003,
            lpfnWndProc: Some(splash_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_big,
            hCursor: cursor,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&wc);

        let sys_dpi = GetDpiForSystem().max(96);
        let win_w = scale(420, sys_dpi);
        let win_h = scale(180, sys_dpi);
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        let x = work.left + ((work.right - work.left) - win_w) / 2;
        let y = work.top + ((work.bottom - work.top) - win_h) / 2;

        let state = Box::new(SplashState {
            hwnd: null_mut(),
            icon: load_app_icon(hinstance, scale(32, sys_dpi)),
            dpi: sys_dpi,
            fonts: FontSet::create(sys_dpi),
            target_pct: 12,
            display_pct: 8.0,
            status: "Preparing isolated multiplayer environment...".to_owned(),
            error_message: None,
            close_rect: mk_rect(0, 0, 0, 0),
            close_hovered: false,
        });
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            hinstance,
            state_ptr.cast(),
        );
        if hwnd.is_null() {
            drop(Box::from_raw(state_ptr));
            anyhow::bail!("failed to create AmericasM launcher splash window");
        }
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, TIMER_SMOOTH_PROGRESS, 40, None);

        // Background update + silent launch worker thread
        let hwnd_raw = hwnd as usize;
        thread::spawn(move || {
            let send = |ev: SplashWorkerEvent| {
                let boxed = Box::into_raw(Box::new(ev));
                if PostMessageW(hwnd_raw as HWND, WM_APP_WORKER_EVENT, 0, boxed as LPARAM) == 0 {
                    drop(Box::from_raw(boxed));
                }
            };

            let _ = cleanup_stale_old_files(&target_dir);
            let cfg = read_launcher_config(&target_dir).unwrap_or_default();
            if cfg.auto_update_on_launch {
                send(SplashWorkerEvent::Progress(
                    25,
                    "Checking for signed Ed25519 + BLAKE3 updates...".to_owned(),
                ));
                if let Ok(pubkey) = resolve_release_pubkey(pubkey_override.as_deref()) {
                    let installed_already = inspect_install(&target_dir, None)
                        .map(|s| s.installed)
                        .unwrap_or(false);
                    let res = perform_signed_github_update_with_progress(
                        &target_dir,
                        &pubkey,
                        None,
                        !installed_already,
                        |pct, msg| {
                            let mapped = 25 + ((pct as u16 * 50) / 100) as u8;
                            send(SplashWorkerEvent::Progress(mapped, msg.to_owned()));
                        },
                    );
                    if let Err(err) = res {
                        if installed_already {
                            // Offline / GitHub unreachable -> continue launching installed version!
                            send(SplashWorkerEvent::Progress(
                                78,
                                "Offline mode — launching installed AmericasM build...".to_owned(),
                            ));
                        } else {
                            send(SplashWorkerEvent::Failed(format!(
                                "Initial signed download failed: {err}"
                            )));
                            return;
                        }
                    }
                }
            }

            send(SplashWorkerEvent::Progress(
                90,
                "Starting AmericasM (isolated data-mp\\, SP data\\ untouched)...".to_owned(),
            ));
            match spawn_game_silent_with_server(&target_dir, connect_target.as_ref()) {
                Ok(()) => {
                    send(SplashWorkerEvent::Progress(100, "Launching game...".to_owned()));
                    thread::sleep(std::time::Duration::from_millis(250));
                    send(SplashWorkerEvent::Launched);
                }
                Err(err) => {
                    send(SplashWorkerEvent::Failed(format!("{err:#}")));
                }
            }
        });

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }

        drop(Box::from_raw(state_ptr));
        Ok(())
    }
}

fn resolve_launch_target(target_override: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = target_override {
        return Ok(dir);
    }
    if let Some(layout) = AppDataLayout::resolve()
        && let Ok(cfg) = read_appdata_launcher_config(&layout)
        && let Some(dir) = cfg.target_runtime_dir
        && dir.is_dir()
    {
        return Ok(dir);
    }
    if let Some(saved) = default_saved_path_file()
        .as_deref()
        .and_then(load_saved_install_path)
    {
        return Ok(saved);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        return Ok(parent.to_path_buf());
    }
    anyhow::bail!("could not determine AmericasM install folder — run AmericasM-Setup.exe first")
}

unsafe extern "system" fn splash_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !cs.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SplashState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_CREATE => {
                st.hwnd = hwnd;
                let dpi = GetDpiForWindow(hwnd).max(96);
                if dpi != st.dpi {
                    st.dpi = dpi;
                    st.fonts = FontSet::create(dpi);
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &raw mut client);
                let w = (client.right - client.left).max(1);
                let h = (client.bottom - client.top).max(1);

                let mem_dc = CreateCompatibleDC(hdc);
                let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);

                let dpi = st.dpi;
                draw_flat_box(mem_dc, &client, COL_BG_TOPBAR, COL_BORDER);
                // Top 3px industrial green accent bar
                fill_solid(mem_dc, &mk_rect(1, 1, w - 2, scale(3, dpi)), COL_ACCENT_PLAY);

                let pad = scale(22, dpi);
                draw_brand_mark(mem_dc, st.icon, pad, scale(22, dpi), scale(32, dpi));
                draw_text(
                    mem_dc,
                    st.fonts.title,
                    COL_TEXT_PRIMARY,
                    "AmericasM",
                    mk_rect(pad + scale(42, dpi), scale(20, dpi), w - pad * 2, scale(24, dpi)),
                    DT_LEFT | DT_SINGLELINE,
                );
                draw_text(
                    mem_dc,
                    st.fonts.micro,
                    COL_ACCENT_BLUE,
                    "SILENT MULTIPLAYER LAUNCHER · SP DATA UNTOUCHED",
                    mk_rect(pad + scale(42, dpi), scale(43, dpi), w - pad * 2, scale(16, dpi)),
                    DT_LEFT | DT_SINGLELINE,
                );

                if let Some(err) = &st.error_message {
                    draw_text(
                        mem_dc,
                        st.fonts.body_bold,
                        COL_STATUS_DANGER,
                        "Launch Failed",
                        mk_rect(pad, scale(74, dpi), w - pad * 2, scale(18, dpi)),
                        DT_LEFT | DT_SINGLELINE,
                    );
                    draw_text(
                        mem_dc,
                        st.fonts.body,
                        COL_TEXT_SECONDARY,
                        err,
                        mk_rect(pad, scale(94, dpi), w - pad * 2, scale(42, dpi)),
                        DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS,
                    );
                    let close_r = mk_rect(
                        w - pad - scale(84, dpi),
                        h - scale(40, dpi),
                        scale(84, dpi),
                        scale(28, dpi),
                    );
                    st.close_rect = close_r;
                    draw_flat_box(
                        mem_dc,
                        &close_r,
                        if st.close_hovered {
                            COL_BG_SURFACE_HOVER
                        } else {
                            COL_BG_SURFACE
                        },
                        COL_BORDER,
                    );
                    draw_text(
                        mem_dc,
                        st.fonts.body_bold,
                        COL_TEXT_PRIMARY,
                        "Close",
                        close_r,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                } else {
                    st.close_rect = mk_rect(0, 0, 0, 0);
                    draw_text(
                        mem_dc,
                        st.fonts.body,
                        COL_TEXT_SECONDARY,
                        &st.status,
                        mk_rect(pad, scale(88, dpi), w - pad * 2, scale(20, dpi)),
                        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );

                    let bar_y = scale(116, dpi);
                    let bar_h = scale(10, dpi);
                    let bar_w = w - pad * 2;
                    let bar_r = mk_rect(pad, bar_y, bar_w, bar_h);
                    draw_flat_box(mem_dc, &bar_r, COL_BG_INSET, COL_BORDER);
                    let pct = st.display_pct.round().clamp(0.0, 100.0) as i32;
                    let fill_w = ((bar_w - 2) * pct) / 100;
                    if fill_w > 0 {
                        fill_solid(
                            mem_dc,
                            &mk_rect(pad + 1, bar_y + 1, fill_w, bar_h - 2),
                            COL_ACCENT_BLUE,
                        );
                    }
                    draw_text(
                        mem_dc,
                        st.fonts.micro,
                        COL_TEXT_MUTED,
                        "Ed25519 + BLAKE3 Verified · data-mp\\ isolated",
                        mk_rect(pad, scale(140, dpi), w - pad * 2, scale(16, dpi)),
                        DT_LEFT | DT_SINGLELINE,
                    );
                }

                BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(mem_bmp);
                DeleteDC(mem_dc);
                EndPaint(hwnd, &ps);
                0
            }
            WM_MOUSEMOVE => {
                if st.error_message.is_some() {
                    let x = (lparam & 0xFFFF) as i16 as i32;
                    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                    let hov = pt_in_rect(&st.close_rect, x, y);
                    if hov != st.close_hovered {
                        st.close_hovered = hov;
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                0
            }
            WM_LBUTTONUP => {
                if st.error_message.is_some() {
                    let x = (lparam & 0xFFFF) as i16 as i32;
                    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                    if pt_in_rect(&st.close_rect, x, y) {
                        DestroyWindow(hwnd);
                    }
                }
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if (vk == VK_ESCAPE || vk == VK_RETURN) && st.error_message.is_some() {
                    DestroyWindow(hwnd);
                    return 0;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER => {
                if wparam == TIMER_SMOOTH_PROGRESS && st.error_message.is_none() {
                    let target = st.target_pct as f32;
                    if (target - st.display_pct).abs() > 0.4 {
                        st.display_pct += (target - st.display_pct) * 0.28;
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                0
            }
            WM_APP_WORKER_EVENT => {
                let ev = Box::from_raw(lparam as *mut SplashWorkerEvent);
                match *ev {
                    SplashWorkerEvent::Progress(pct, msg) => {
                        st.target_pct = pct;
                        st.status = msg;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    SplashWorkerEvent::Launched => {
                        DestroyWindow(hwnd);
                    }
                    SplashWorkerEvent::Failed(err) => {
                        st.error_message = Some(err);
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}


// -----------------------------------------------------------------------------
// Track V3: Ultra-Lightweight Native Win32 Flat Industrial Quick-Play Server Hub
// (0% GPU, <15 MB RAM, ZERO gradients, #171A21 / #1B222C / #5B8E1C / #4CA3E8)
// -----------------------------------------------------------------------------

const WM_APP_HUB_PING: u32 = WM_APP + 2;
const EDIT_HUB_SEARCH_ID: i32 = 2001;
const EDIT_HUB_DIRECT_ID: i32 = 2002;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HubControlId {
    TabAll,
    TabFavorites,
    TabRecents,
    BtnRefreshPing,
    RowSelect(usize),
    RowFavToggle(usize),
    CheckSeriesS,
    BtnConnectNow,
    BtnLaunchBrowser,
    BtnExportCrash,
}

#[derive(Clone, Copy)]
struct HubHitRegion {
    id: HubControlId,
    rect: RECT,
}

enum HubPingEvent {
    Online(HubPingResult),
    Offline(String),
}

struct HubWindowState {
    hwnd: HWND,
    search_edit: HWND,
    direct_edit: HWND,
    edit_bg_brush: HBRUSH,
    icon_small: HICON,
    dpi: u32,
    fonts: FontSet,
    target_dir: Option<PathBuf>,
    known_servers_path: Option<PathBuf>,
    all_entries: Vec<HubServerEntry>,
    filtered_entries: Vec<HubServerEntry>,
    selected_endpoint: Option<String>,
    tab: HubTab,
    search_query: String,
    direct_addr: String,
    series_s_mode: bool,
    status_line: String,
    status_is_error: bool,
    hits: Vec<HubHitRegion>,
    hovered: Option<HubControlId>,
    pressed: Option<HubControlId>,
    tracking_mouse: bool,
    suppress_edit_change: bool,
}

impl HubWindowState {
    fn refresh_filtered(&mut self) {
        self.filtered_entries = filter_hub_servers(&self.all_entries, &self.search_query, self.tab);
    }

    fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn set_direct_text(&mut self, text: &str) {
        self.direct_addr = text.to_owned();
        if !self.direct_edit.is_null() {
            self.suppress_edit_change = true;
            let w = to_wide(text);
            unsafe {
                SetWindowTextW(self.direct_edit, w.as_ptr());
            }
            self.suppress_edit_change = false;
        }
    }

    fn start_background_pings(&self) {
        if self.hwnd.is_null() || self.all_entries.is_empty() {
            return;
        }
        let hwnd_raw = self.hwnd as usize;
        let endpoints: Vec<String> = self
            .all_entries
            .iter()
            .take(32)
            .map(|e| e.endpoint.clone())
            .collect();
        let _ = thread::spawn(move || {
            for ep in endpoints {
                let ev = match probe_server_udp(&ep, std::time::Duration::from_millis(550)) {
                    Some(res) => HubPingEvent::Online(res),
                    None => HubPingEvent::Offline(ep),
                };
                let boxed = Box::into_raw(Box::new(ev));
                unsafe {
                    let posted = PostMessageW(hwnd_raw as HWND, WM_APP_HUB_PING, 0, boxed as LPARAM);
                    if posted == 0 {
                        drop(Box::from_raw(boxed));
                        break;
                    }
                }
            }
        });
    }

    fn toggle_favorite(&mut self, row_idx: usize) {
        let Some(entry) = self.filtered_entries.get(row_idx).cloned() else {
            return;
        };
        let new_fav = !entry.favorite;
        if let Some(ref ks_path) = self.known_servers_path
            && let Err(err) =
                set_hub_server_favorite(ks_path, &entry.endpoint, new_fav, Some(&entry.name))
        {
            self.status_line = format!("Failed to save favorite: {err}");
            self.status_is_error = true;
            self.invalidate();
            return;
        }
        for e in &mut self.all_entries {
            if e.endpoint.eq_ignore_ascii_case(&entry.endpoint) {
                e.favorite = new_fav;
            }
        }
        self.refresh_filtered();
        self.status_line = if new_fav {
            format!("Added {} to Favorites.", entry.display_name())
        } else {
            format!("Removed {} from Favorites.", entry.display_name())
        };
        self.status_is_error = false;
        self.invalidate();
    }

    fn handle_connect_now(&mut self) {
        let Some(target_dir) = self.target_dir.clone() else {
            self.status_line =
                "No AmericasM installation folder found. Run setup wizard first.".to_owned();
            self.status_is_error = true;
            self.invalidate();
            return;
        };
        let raw = self.direct_addr.trim().to_owned();
        let target = match sanitize_direct_connect_addr(&raw) {
            Ok(t) => t,
            Err(err) => {
                self.status_line = format!("Invalid server address: {err}");
                self.status_is_error = true;
                self.invalidate();
                return;
            }
        };
        let normalized_addr = target.to_server_addr();
        self.set_direct_text(&normalized_addr);

        if let Some(ref ks_path) = self.known_servers_path {
            let existing_name = self
                .all_entries
                .iter()
                .find(|e| e.endpoint.eq_ignore_ascii_case(&normalized_addr))
                .map(|e| e.name.clone());
            let _ = record_hub_recent_connection(
                ks_path,
                &normalized_addr,
                existing_name.as_deref(),
            );
        }

        let appdata = resolve_active_appdata_for_target(&target_dir, true);
        match spawn_game_silent_with_appdata(
            &target_dir,
            Some(&target),
            self.series_s_mode,
            appdata.as_ref(),
        ) {
            Ok(()) => {
                unsafe { DestroyWindow(self.hwnd) };
            }
            Err(err) => {
                self.status_line = format!("Launch failed: {err}");
                self.status_is_error = true;
                self.invalidate();
            }
        }
    }

    fn handle_launch_browser(&mut self) {
        let Some(ref target_dir) = self.target_dir else {
            self.status_line =
                "No AmericasM installation folder found. Run setup wizard first.".to_owned();
            self.status_is_error = true;
            self.invalidate();
            return;
        };
        let appdata = resolve_active_appdata_for_target(target_dir, true);
        match spawn_game_silent_with_appdata(
            target_dir,
            None,
            self.series_s_mode,
            appdata.as_ref(),
        ) {
            Ok(()) => {
                unsafe { DestroyWindow(self.hwnd) };
            }
            Err(err) => {
                self.status_line = format!("Launch failed: {err}");
                self.status_is_error = true;
                self.invalidate();
            }
        }
    }

    fn handle_export_crash_bundle(&mut self) {
        let Some(ref target_dir) = self.target_dir else {
            self.status_line =
                "No AmericasM installation folder found. Run setup wizard first.".to_owned();
            self.status_is_error = true;
            self.invalidate();
            return;
        };
        let out_dir = known_desktop_dir().unwrap_or_else(|| target_dir.join("logs"));
        match export_redacted_crash_bundle(target_dir, &out_dir) {
            Ok(report) => {
                self.status_line = format!(
                    "Crash bundle exported ({} files, {} redactions): {}",
                    report.files_collected,
                    report.redactions_applied,
                    report.bundle_path.display()
                );
                self.status_is_error = false;
            }
            Err(err) => {
                self.status_line = format!("Export crash bundle failed: {err}");
                self.status_is_error = true;
            }
        }
        self.invalidate();
    }

    fn handle_click(&mut self, id: HubControlId) {
        match id {
            HubControlId::TabAll => {
                self.tab = HubTab::All;
                self.refresh_filtered();
                self.invalidate();
            }
            HubControlId::TabFavorites => {
                self.tab = HubTab::Favorites;
                self.refresh_filtered();
                self.invalidate();
            }
            HubControlId::TabRecents => {
                self.tab = HubTab::Recents;
                self.refresh_filtered();
                self.invalidate();
            }
            HubControlId::BtnRefreshPing => {
                for e in &mut self.all_entries {
                    e.ping_ms = None;
                    e.online = None;
                }
                self.refresh_filtered();
                self.status_line = "Pinging saved servers...".to_owned();
                self.status_is_error = false;
                self.invalidate();
                self.start_background_pings();
            }
            HubControlId::RowSelect(idx) => {
                if let Some(entry) = self.filtered_entries.get(idx).cloned() {
                    self.selected_endpoint = Some(entry.endpoint.clone());
                    self.set_direct_text(&entry.endpoint);
                    self.status_line = format!("Selected {} ({})", entry.display_name(), entry.endpoint);
                    self.status_is_error = false;
                    self.invalidate();
                }
            }
            HubControlId::RowFavToggle(idx) => {
                self.toggle_favorite(idx);
            }
            HubControlId::CheckSeriesS => {
                self.series_s_mode = !self.series_s_mode;
                if let Some(ref target_dir) = self.target_dir {
                    if let Some(layout) = resolve_active_appdata_for_target(target_dir, true) {
                        let mut cfg = read_appdata_launcher_config(&layout).unwrap_or_default();
                        cfg.series_s_mode = self.series_s_mode;
                        if cfg.target_runtime_dir.is_none() {
                            cfg.target_runtime_dir = Some(target_dir.clone());
                        }
                        let _ = write_appdata_launcher_config(&layout, &cfg);
                    } else {
                        let mut cfg = read_launcher_config(target_dir).unwrap_or_default();
                        cfg.series_s_mode = self.series_s_mode;
                        let _ = write_launcher_config(target_dir, &cfg);
                    }
                }
                self.invalidate();
            }
            HubControlId::BtnConnectNow => self.handle_connect_now(),
            HubControlId::BtnLaunchBrowser => self.handle_launch_browser(),
            HubControlId::BtnExportCrash => self.handle_export_crash_bundle(),
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<HubControlId> {
        self.hits
            .iter()
            .rev()
            .find(|h| pt_in_rect(&h.rect, x, y))
            .map(|h| h.id)
    }

    unsafe fn paint(&mut self, hdc: *mut core::ffi::c_void, w: i32, h: i32) {
        self.hits.clear();
        let dpi = self.dpi;
        let pad = scale(18, dpi);

        // Background canvas (#1B222C)
        let full = mk_rect(0, 0, w, h);
        unsafe { fill_solid(hdc, &full, COL_BG_CANVAS) };

        // Top bar (#171A21)
        let top_h = scale(52, dpi);
        let top_r = mk_rect(0, 0, w, top_h);
        unsafe {
            fill_solid(hdc, &top_r, COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, top_h - 1, COL_BORDER);
            draw_brand_mark(hdc, self.icon_small, pad, scale(12, dpi), scale(28, dpi));
            draw_text(
                hdc,
                self.fonts.section,
                COL_TEXT_PRIMARY,
                "AmericasM Quick-Play Hub",
                mk_rect(pad + scale(36, dpi), scale(8, dpi), scale(280, dpi), scale(20, dpi)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let sub = match &self.target_dir {
                Some(p) => format!("Isolated MP: {}", p.display()),
                None => "Install folder not configured".to_owned(),
            };
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                &sub,
                mk_rect(pad + scale(36, dpi), scale(28, dpi), w - pad * 2 - scale(140, dpi), scale(16, dpi)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }

        // Refresh Ping button in topbar
        let ping_btn_r = mk_rect(w - pad - scale(100, dpi), scale(12, dpi), scale(100, dpi), scale(28, dpi));
        self.draw_hub_button(hdc, HubControlId::BtnRefreshPing, ping_btn_r, "Refresh Ping", 0);

        // Filter tabs row + Search label
        let tab_y = top_h + scale(12, dpi);
        let tab_h = scale(28, dpi);
        let mut tab_x = pad;
        for (id, label, active) in [
            (HubControlId::TabAll, "All Servers", self.tab == HubTab::All),
            (HubControlId::TabFavorites, "Favorites", self.tab == HubTab::Favorites),
            (HubControlId::TabRecents, "Recents", self.tab == HubTab::Recents),
        ] {
            let tw = scale(92, dpi);
            let r = mk_rect(tab_x, tab_y, tw, tab_h);
            let is_hov = self.hovered == Some(id);
            let fill = if active {
                COL_ACCENT_BLUE
            } else if is_hov {
                COL_BG_SURFACE_HOVER
            } else {
                COL_BG_SURFACE
            };
            let border = if active { COL_ACCENT_BLUE } else { COL_BORDER };
            let txt = if active { COL_BG_TOPBAR } else { COL_TEXT_PRIMARY };
            unsafe {
                draw_flat_box(hdc, &r, fill, border);
                draw_text(hdc, self.fonts.body_bold, txt, label, r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            self.hits.push(HubHitRegion { id, rect: r });
            tab_x += tw + scale(6, dpi);
        }

        unsafe {
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_SECONDARY,
                "FILTER:",
                mk_rect(tab_x + scale(10, dpi), tab_y, scale(48, dpi), tab_h),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }

        // Server list container (#11161E inset box)
        let list_y = tab_y + tab_h + scale(12, dpi);
        let list_h = scale(194, dpi);
        let list_r = mk_rect(pad, list_y, w - pad * 2, list_h);
        unsafe { draw_flat_box(hdc, &list_r, COL_BG_INSET, COL_BORDER) };

        let row_h = scale(36, dpi);
        let max_rows = (list_h / row_h).max(1) as usize;
        if self.filtered_entries.is_empty() {
            unsafe {
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_MUTED,
                    "No saved servers match this filter. Enter a server address in Direct Connect below.",
                    list_r,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        } else {
            for (i, entry) in self.filtered_entries.iter().take(max_rows).enumerate() {
                let ry = list_y + 1 + (i as i32) * row_h;
                let row_r = mk_rect(list_r.left + 1, ry, (list_r.right - list_r.left) - 2, row_h - 1);
                let is_sel = self
                    .selected_endpoint
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&entry.endpoint));
                let is_hov = self.hovered == Some(HubControlId::RowSelect(i));
                let row_bg = if is_sel {
                    COL_BG_SURFACE_HOVER
                } else if is_hov {
                    COL_BG_SURFACE
                } else if i % 2 == 0 {
                    COL_BG_INSET
                } else {
                    COL_BG_TOPBAR
                };
                unsafe {
                    fill_solid(hdc, &row_r, row_bg);
                    draw_hline(hdc, row_r.left, row_r.right, row_r.bottom, COL_BORDER_SUBTLE);
                }

                // Favorite star hit area
                let star_r = mk_rect(row_r.left + scale(6, dpi), ry + scale(4, dpi), scale(26, dpi), row_h - scale(8, dpi));
                let star_col = if entry.favorite {
                    COL_STATUS_WARN
                } else {
                    COL_TEXT_MUTED
                };
                unsafe {
                    draw_text(
                        hdc,
                        self.fonts.section,
                        star_col,
                        if entry.favorite { "*" } else { "o" },
                        star_r,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                self.hits.push(HubHitRegion {
                    id: HubControlId::RowSelect(i),
                    rect: row_r,
                });
                self.hits.push(HubHitRegion {
                    id: HubControlId::RowFavToggle(i),
                    rect: star_r,
                });

                // Name + Endpoint
                let name_x = star_r.right + scale(6, dpi);
                let ping_w = scale(78, dpi);
                let players_w = scale(70, dpi);
                let name_w = (row_r.right - name_x - ping_w - players_w - scale(12, dpi)).max(80);
                unsafe {
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        COL_TEXT_PRIMARY,
                        entry.display_name(),
                        mk_rect(name_x, ry + scale(2, dpi), name_w, scale(17, dpi)),
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                    draw_text(
                        hdc,
                        self.fonts.mono,
                        COL_TEXT_MUTED,
                        &entry.endpoint,
                        mk_rect(name_x, ry + scale(18, dpi), name_w, scale(15, dpi)),
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                }

                // Players column
                let players_txt = match entry.players {
                    Some((cur, max)) => format!("{cur}/{max}"),
                    None => "--".to_owned(),
                };
                unsafe {
                    draw_text(
                        hdc,
                        self.fonts.mono,
                        COL_TEXT_SECONDARY,
                        &players_txt,
                        mk_rect(row_r.right - ping_w - players_w - scale(6, dpi), ry, players_w, row_h),
                        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                    );
                }

                // Ping badge
                let (ping_txt, ping_col) = match (entry.online, entry.ping_ms) {
                    (Some(true), Some(ms)) => {
                        let col = if ms <= 60 {
                            COL_STATUS_OK
                        } else if ms <= 140 {
                            COL_STATUS_WARN
                        } else {
                            COL_STATUS_DANGER
                        };
                        (format!("{ms} ms"), col)
                    }
                    (Some(false), _) => ("OFFLINE".to_owned(), COL_STATUS_DANGER),
                    _ => ("-- ms".to_owned(), COL_TEXT_MUTED),
                };
                unsafe {
                    draw_text(
                        hdc,
                        self.fonts.mono,
                        ping_col,
                        &ping_txt,
                        mk_rect(row_r.right - ping_w - scale(6, dpi), ry, ping_w, row_h),
                        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                    );
                }
            }
        }

        // Direct Connect section
        let dc_y = list_y + list_h + scale(14, dpi);
        unsafe {
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_SECONDARY,
                "DIRECT CONNECT (<host>:<port> or americasm://connect/...):",
                mk_rect(pad, dc_y, scale(420, dpi), scale(16, dpi)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }

        // Series S Mode checkbox on right of Direct Connect row
        let cb_y = dc_y + scale(22, dpi);
        let cb_r = mk_rect(w - pad - scale(148, dpi), cb_y, scale(148, dpi), scale(28, dpi));
        let box_r = mk_rect(cb_r.left, cb_r.top + scale(6, dpi), scale(16, dpi), scale(16, dpi));
        unsafe {
            draw_flat_box(
                hdc,
                &box_r,
                if self.series_s_mode {
                    COL_ACCENT_BLUE
                } else {
                    COL_BG_INSET
                },
                if self.series_s_mode {
                    COL_ACCENT_BLUE
                } else {
                    COL_BORDER
                },
            );
            if self.series_s_mode {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    COL_BG_TOPBAR,
                    "X",
                    box_r,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                "Series S Mode",
                mk_rect(box_r.right + scale(8, dpi), cb_r.top, scale(120, dpi), scale(28, dpi)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }
        self.hits.push(HubHitRegion {
            id: HubControlId::CheckSeriesS,
            rect: cb_r,
        });

        // Status line
        let status_y = cb_y + scale(36, dpi);
        if !self.status_line.is_empty() {
            unsafe {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    if self.status_is_error {
                        COL_STATUS_DANGER
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    &self.status_line,
                    mk_rect(pad, status_y, w - pad * 2, scale(18, dpi)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }

        // Footer bar (#171A21)
        let foot_h = scale(54, dpi);
        let foot_y = h - foot_h;
        let foot_r = mk_rect(0, foot_y, w, foot_h);
        unsafe {
            fill_solid(hdc, &foot_r, COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, foot_y, COL_BORDER);
        }

        let btn_h = scale(32, dpi);
        let btn_y = foot_y + scale(11, dpi);
        let export_r = mk_rect(pad, btn_y, scale(152, dpi), btn_h);
        self.draw_hub_button(hdc, HubControlId::BtnExportCrash, export_r, "Export Crash Bundle", 0);

        let connect_w = scale(140, dpi);
        let browser_w = scale(186, dpi);
        let connect_r = mk_rect(w - pad - connect_w, btn_y, connect_w, btn_h);
        let browser_r = mk_rect(connect_r.left - scale(10, dpi) - browser_w, btn_y, browser_w, btn_h);
        self.draw_hub_button(
            hdc,
            HubControlId::BtnLaunchBrowser,
            browser_r,
            "Launch to In-Game Browser",
            0,
        );
        self.draw_hub_button(hdc, HubControlId::BtnConnectNow, connect_r, "Connect Now", 1);
    }

    fn draw_hub_button(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: HubControlId,
        rect: RECT,
        label: &str,
        style: u8,
    ) {
        let is_hov = self.hovered == Some(id);
        let is_prs = self.pressed == Some(id);
        let (fill, border) = if style == 1 {
            if is_prs {
                (COL_ACCENT_PLAY_PRESS, COL_ACCENT_PLAY_PRESS)
            } else if is_hov {
                (COL_ACCENT_PLAY_HOVER, COL_ACCENT_PLAY_HOVER)
            } else {
                (COL_ACCENT_PLAY, COL_ACCENT_PLAY)
            }
        } else if is_prs || is_hov {
            (COL_BG_SURFACE_HOVER, COL_ACCENT_BLUE)
        } else {
            (COL_BG_SURFACE, COL_BORDER)
        };
        unsafe {
            draw_flat_box(hdc, &rect, fill, border);
            draw_text(
                hdc,
                self.fonts.body_bold,
                COL_TEXT_PRIMARY,
                label,
                rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
        self.hits.push(HubHitRegion { id, rect });
    }
}

/// Launches the ultra-lightweight native Win32 Flat Industrial Quick-Play Server Hub (`680x480` DPI-scaled).
pub fn run_quick_play_hub(target_override: Option<PathBuf>) -> Result<()> {
    let appdata_from_env = AppDataLayout::resolve();
    let target_dir = target_override
        .or_else(|| {
            appdata_from_env
                .as_ref()
                .and_then(|layout| read_appdata_launcher_config(layout).ok())
                .and_then(|c| c.target_runtime_dir)
                .filter(|d| d.is_dir())
        })
        .or_else(|| default_saved_path_file().as_deref().and_then(load_saved_install_path))
        .or_else(|| auto_detect_install_dirs().into_iter().next());

    let active_appdata = match target_dir.as_deref() {
        Some(d) => resolve_active_appdata_for_target(d, true),
        None if !is_portable_mode_enabled() => appdata_from_env,
        None => None,
    };

    let known_servers_path = if let Some(ref layout) = active_appdata {
        let p = layout.known_servers_path();
        guard_installer_mp_write_path(&p).ok().map(|()| p)
    } else {
        target_dir
            .as_deref()
            .and_then(|d| known_servers_path_for_target(d).ok())
    };
    let all_entries = known_servers_path
        .as_deref()
        .and_then(|p| load_hub_servers(p).ok())
        .unwrap_or_default();
    let series_s_mode = active_appdata
        .as_ref()
        .and_then(|layout| read_appdata_launcher_config(layout).ok())
        .map(|c| c.series_s_mode)
        .or_else(|| {
            target_dir
                .as_deref()
                .and_then(|d| read_launcher_config(d).ok())
                .map(|c| c.series_s_mode)
        })
        .unwrap_or(false);

    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("AmericasMQuickPlayHubWnd");
        let icon_big = load_app_icon(hinstance, 32);
        let icon_small = load_app_icon(hinstance, 16);
        let cursor = LoadCursorW(null_mut(), IDC_ARROW);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0x0003,
            lpfnWndProc: Some(hub_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_big,
            hCursor: cursor,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&raw const wc);

        let dpi = GetDpiForSystem().max(96);
        let win_w = scale(680, dpi);
        let win_h = scale(508, dpi);
        let icon_header = load_app_icon(hinstance, scale(28, dpi));
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        let x = work.left + ((work.right - work.left) - win_w) / 2;
        let y = work.top + ((work.bottom - work.top) - win_h) / 2;

        let initial_direct = all_entries
            .first()
            .map(|e| e.endpoint.clone())
            .unwrap_or_default();
        let initial_sel = all_entries.first().map(|e| e.endpoint.clone());

        let mut state = Box::new(HubWindowState {
            hwnd: null_mut(),
            search_edit: null_mut(),
            direct_edit: null_mut(),
            edit_bg_brush: CreateSolidBrush(COL_BG_INSET),
            icon_small: if !icon_header.is_null() { icon_header } else { icon_big },
            dpi,
            fonts: FontSet::create(dpi),
            target_dir,
            known_servers_path,
            all_entries,
            filtered_entries: Vec::new(),
            selected_endpoint: initial_sel,
            tab: HubTab::All,
            search_query: String::new(),
            direct_addr: initial_direct,
            series_s_mode,
            status_line: "Select a server or enter an address to Connect Now.".to_owned(),
            status_is_error: false,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            tracking_mouse: false,
            suppress_edit_change: false,
        });
        state.refresh_filtered();
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM Quick-Play Hub");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            x,
            y,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            hinstance,
            state_ptr.cast(),
        );
        if hwnd.is_null() {
            let final_state = Box::from_raw(state_ptr);
            DeleteObject(final_state.edit_bg_brush);
            anyhow::bail!("CreateWindowExW failed for AmericasM Quick-Play Hub");
        }

        apply_dark_titlebar(hwnd);
        if !icon_big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1, icon_big as LPARAM);
        }
        if !icon_small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0, icon_small as LPARAM);
        }
        ShowWindow(hwnd, SW_SHOW);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }

        let final_state = Box::from_raw(state_ptr);
        DeleteObject(final_state.edit_bg_brush);
        Ok(())
    }
}

unsafe extern "system" fn hub_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
            let ptr = cs.lpCreateParams as *mut HubWindowState;
            if !ptr.is_null() {
                (*ptr).hwnd = hwnd;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HubWindowState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_CREATE => {
                st.dpi = GetDpiForWindow(hwnd).max(96);
                let dpi = st.dpi;
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &raw mut rc);
                let cw = rc.right - rc.left;
                let pad = scale(18, dpi);
                let top_h = scale(52, dpi);
                let tab_y = top_h + scale(12, dpi);
                let tab_h = scale(28, dpi);
                let search_x = pad + scale(92 * 3 + 6 * 3 + 58, dpi);
                let search_w = (cw - pad - search_x).max(scale(120, dpi));

                let edit_cls = to_wide("EDIT");
                let hinstance = GetModuleHandleW(null());
                let search_hwnd = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    to_wide("").as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
                    search_x,
                    tab_y + scale(2, dpi),
                    search_w,
                    tab_h - scale(4, dpi),
                    hwnd,
                    EDIT_HUB_SEARCH_ID as isize as HMENU,
                    hinstance,
                    null(),
                );
                SendMessageW(search_hwnd, WM_SETFONT, st.fonts.body as WPARAM, 1);
                st.search_edit = search_hwnd;

                let list_y = tab_y + tab_h + scale(12, dpi);
                let list_h = scale(194, dpi);
                let dc_y = list_y + list_h + scale(14, dpi);
                let direct_y = dc_y + scale(22, dpi);
                let direct_w = (cw - pad * 2 - scale(160, dpi)).max(scale(200, dpi));
                let direct_hwnd = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    to_wide(&st.direct_addr).as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
                    pad,
                    direct_y,
                    direct_w,
                    scale(28, dpi),
                    hwnd,
                    EDIT_HUB_DIRECT_ID as isize as HMENU,
                    hinstance,
                    null(),
                );
                SendMessageW(direct_hwnd, WM_SETFONT, st.fonts.mono as WPARAM, 1);
                st.direct_edit = direct_hwnd;

                st.start_background_pings();
                0
            }
            WM_ERASEBKGND => 1,
            WM_CTLCOLOREDIT => {
                let hdc = wparam as *mut core::ffi::c_void;
                SetTextColor(hdc, COL_TEXT_PRIMARY);
                SetBkColor(hdc, COL_BG_INSET);
                st.edit_bg_brush as LRESULT
            }
            WM_COMMAND => {
                let ctrl_id = (wparam & 0xFFFF) as i32;
                let notify = ((wparam >> 16) & 0xFFFF) as u32;
                if notify == EN_CHANGE && !st.suppress_edit_change {
                    let edit_hwnd = if ctrl_id == EDIT_HUB_SEARCH_ID {
                        st.search_edit
                    } else if ctrl_id == EDIT_HUB_DIRECT_ID {
                        st.direct_edit
                    } else {
                        null_mut()
                    };
                    if !edit_hwnd.is_null() {
                        let len = GetWindowTextLengthW(edit_hwnd);
                        let mut buf = vec![0u16; (len.max(0) as usize) + 1];
                        let copied = GetWindowTextW(edit_hwnd, buf.as_mut_ptr(), buf.len() as i32);
                        let text = String::from_utf16_lossy(&buf[..copied.max(0) as usize]);
                        if ctrl_id == EDIT_HUB_SEARCH_ID {
                            st.search_query = text;
                            st.refresh_filtered();
                            st.invalidate();
                        } else if ctrl_id == EDIT_HUB_DIRECT_ID {
                            st.direct_addr = text;
                        }
                    }
                }
                0
            }
            WM_MOUSEMOVE => {
                if !st.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&raw mut tme);
                    st.tracking_mouse = true;
                }
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let hit = st.hit_test(x, y);
                if hit != st.hovered {
                    st.hovered = hit;
                    st.invalidate();
                }
                0
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                if st.hovered.is_some() {
                    st.hovered = None;
                    st.invalidate();
                }
                0
            }
            WM_SETCURSOR => {
                if st.hovered.is_some() {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                st.pressed = st.hit_test(x, y);
                if st.pressed.is_some() {
                    SetCapture(hwnd);
                    st.invalidate();
                }
                0
            }
            WM_LBUTTONUP => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let prev = st.pressed.take();
                if prev.is_some() {
                    ReleaseCapture();
                }
                let hit = st.hit_test(x, y);
                if let Some(id) = prev
                    && Some(id) == hit
                {
                    st.handle_click(id);
                } else {
                    st.invalidate();
                }
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if vk == VK_ESCAPE {
                    DestroyWindow(hwnd);
                    return 0;
                }
                if vk == VK_RETURN {
                    st.handle_connect_now();
                    return 0;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_APP_HUB_PING => {
                let ev = Box::from_raw(lparam as *mut HubPingEvent);
                match *ev {
                    HubPingEvent::Online(res) => apply_ping_result(&mut st.all_entries, &res),
                    HubPingEvent::Offline(ep) => mark_ping_offline(&mut st.all_entries, &ep),
                }
                st.refresh_filtered();
                st.invalidate();
                0
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &raw mut rc);
                let cw = (rc.right - rc.left).max(1);
                let ch = (rc.bottom - rc.top).max(1);
                let mem_dc = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, cw, ch);
                let old_bmp = SelectObject(mem_dc, bmp);

                st.paint(mem_dc, cw, ch);

                BitBlt(hdc, 0, 0, cw, ch, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(bmp);
                DeleteDC(mem_dc);
                EndPaint(hwnd, &raw const ps);
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

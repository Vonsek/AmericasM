//! Native Win32 screens: Setup (install, update, repair, uninstall), the Play launcher window,
//! Quick Play (saved servers and direct connect), COM `IFileOpenDialog` / `IShellLinkW` wrappers,
//! and parent console attachment for CLI mode.
//!
//! Flat design: solid fills and 1px borders only, no gradients or glows. Every screen scales with
//! the monitor's DPI, works with the keyboard (Tab, Enter, Esc, Space) and explains errors in
//! plain words with a way to retry.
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

use americasm_installer::hub::{
    catalog::confirms_selection,
    refresh::{self, Update},
};
use americasm_installer::{
    AppDataLayout, ConnectTarget, FolderValidation, FriendlyError, HubServerEntry,
    HubTab, LauncherConfig, PLAY_SHORTCUT_FILENAME, START_MENU_SUBDIR, ShortcutSpec, WizardAction,
    WizardMode, WizardOutcome, WizardPage, WizardState,
    auto_detect_install_dirs, backup_player_id, build_game_launch_spec_with_appdata,
    build_shortcut_specs, cleanup_stale_old_files, default_saved_path_file,
    export_redacted_crash_bundle, filter_hub_servers, friendly_error,
    guard_installer_mp_write_path, inspect_install, is_portable_mode_enabled,
    known_servers_path_for_target, launch_watch, load_hub_servers, load_saved_install_path,
    perform_signed_github_update_with_progress, player_id_key_path,
    prepare_isolated_launch_dirs_with_appdata, program,
    read_appdata_launcher_config, read_installed_version, read_launcher_config, read_player_id,
    record_hub_recent_connection, refresh_keeps_shortcut, resolve_active_appdata_for_target,
    resolve_release_pubkey, restore_player_id, sanitize_direct_connect_addr, save_install_path,
    set_hub_server_favorite, shortcut_belongs_to, uninstall, write_appdata_launcher_config,
    write_launcher_config,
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
    COLORREF, GlobalFree, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetTextExtentPoint32W, HBRUSH, HFONT, InvalidateRect, PAINTSTRUCT, PS_SOLID, Polygon,
    Rectangle, SRCCOPY, ScreenToClient, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Controls::{EM_SETCUEBANNER, EM_SETSEL, WM_MOUSELEAVE};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, DrawIconEx, EN_CHANGE,
    EN_KILLFOCUS, EN_SETFOCUS, GWLP_USERDATA, GetClientRect, GetMessageW, GetParent,
    GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, HICON, HMENU, HTCAPTION, HTCLIENT,
    IDC_ARROW, IDC_HAND, IMAGE_ICON, KillTimer, LR_SHARED, LoadCursorW, LoadImageW, MSG,
    MoveWindow, PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetCursor, SetTimer, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, SystemParametersInfoW, TranslateMessage, WM_APP,
    WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WM_SETICON,
    WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

// -----------------------------------------------------------------------------
// Color tokens (flat fills only: no gradients, no glow)
// -----------------------------------------------------------------------------

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

const COL_BG_TOPBAR: COLORREF = rgb(16, 24, 33);
const COL_BG_CANVAS: COLORREF = rgb(22, 34, 48);
const COL_BG_SURFACE: COLORREF = rgb(32, 48, 66);
const COL_BG_SURFACE_HOVER: COLORREF = rgb(43, 64, 85);
const COL_BG_INSET: COLORREF = rgb(13, 22, 32);
const COL_BORDER: COLORREF = rgb(59, 80, 100);
const COL_BORDER_SUBTLE: COLORREF = rgb(38, 57, 76);
const COL_TEXT_PRIMARY: COLORREF = rgb(244, 247, 251);
const COL_TEXT_SECONDARY: COLORREF = rgb(196, 210, 223);
const COL_TEXT_MUTED: COLORREF = rgb(165, 185, 203);
const COL_ACCENT_PLAY: COLORREF = rgb(173, 226, 100);
const COL_ACCENT_PLAY_HOVER: COLORREF = rgb(193, 238, 133);
const COL_ACCENT_PLAY_PRESS: COLORREF = rgb(154, 207, 83);
const COL_ACCENT_BLUE: COLORREF = rgb(149, 198, 240);
const COL_STATUS_OK: COLORREF = rgb(138, 220, 171);
const COL_STATUS_WARN: COLORREF = rgb(255, 202, 114);
const COL_STATUS_DANGER: COLORREF = rgb(255, 149, 135);
const COL_STATUS_DANGER_HOVER: COLORREF = rgb(255, 173, 158);

#[path = "cover.rs"]
mod cover;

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
const DT_EDITCONTROL: u32 = 0x0000_2000;
const DT_PATH_ELLIPSIS: u32 = 0x0000_4000;
const DT_END_ELLIPSIS: u32 = 0x0000_8000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const CF_UNICODETEXT_FORMAT: u32 = 13;
const CS_DBLCLKS_STYLE: u32 = 0x0008;

/// Windows' built-in icon font (Windows 10 and 11): crisp, anti-aliased glyphs at any DPI.
const ICON_FONT_FACE: &str = "Segoe MDL2 Assets";
const ICON_CHECK: &str = "\u{E73E}";
const ICON_STAR: &str = "\u{E734}";
const ICON_STAR_FILL: &str = "\u{E735}";
const ICON_COMPLETED: &str = "\u{E930}";
const ICON_ERROR: &str = "\u{E783}";
const ICON_SEARCH: &str = "\u{E721}";

const WM_APP_WORKER_EVENT: u32 = WM_APP + 1;
const TIMER_SMOOTH_PROGRESS: usize = 1;
const EDIT_PATH_ID: i32 = 1001;

// -----------------------------------------------------------------------------
// Parent Console Attachment for Explicit CLI Invocations
// -----------------------------------------------------------------------------

/// Attaches to the parent console ONLY when standard output/error are NOT already redirected
/// (e.g. piped by scripts or `Command::output()`) so interactive terminal CLI invocations print
/// cleanly while double-clicking `AmericasM-Setup.exe` or `--launch` opens ZERO console window.
/// Returns `true` when output reaches a console or a pipe: started from a terminal or a script,
/// not from Explorer or Settings.
pub fn attach_parent_console_if_needed() -> bool {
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
            return AttachConsole(ATTACH_PARENT_PROCESS) != 0;
        }
        true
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

/// Asks for one file with the Windows file dialog.
fn pick_file_modern(owner: HWND, title: &str) -> Option<PathBuf> {
    let _com = ComGuard::init();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        let title = HSTRING::from(title);
        let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
        if let Some(desk) = known_desktop_dir() {
            let dir_h = HSTRING::from(desk.as_os_str());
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
        text.map(PathBuf::from).filter(|p| p.is_file())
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

/// Points the Desktop and Start menu shortcuts of the install in `target_dir` at
/// `AmericasM.exe` (earlier versions started `AmericasM-Setup.exe`). Shortcuts that already
/// start this folder are rewritten and a missing Start menu entry is added back (see
/// `refresh_keeps_shortcut`). Returns how many were written.
pub fn refresh_own_shortcuts(target_dir: &Path) -> usize {
    let all = americasm_installer::InstallOptions {
        create_desktop_shortcut: true,
        create_start_menu_shortcut: true,
        ..americasm_installer::InstallOptions::default()
    };
    let programs = known_start_menu_programs_dir();
    build_shortcut_specs(
        target_dir,
        &all,
        known_desktop_dir().as_deref(),
        programs.as_deref(),
    )
    .iter()
    .filter(|s| refresh_keeps_shortcut(s, target_dir, programs.as_deref()))
    .filter(|s| create_windows_shortcut(s).is_ok())
    .count()
}

/// Removes the Desktop and Start menu shortcuts of the install in `target_dir`. Shortcuts that
/// start another AmericasM install are left alone.
pub fn remove_user_shortcuts(target_dir: &Path) {
    if let Some(desktop) = known_desktop_dir() {
        let link = desktop.join(PLAY_SHORTCUT_FILENAME);
        if shortcut_belongs_to(&link, target_dir) {
            let _ = std::fs::remove_file(link);
        }
    }
    if let Some(programs) = known_start_menu_programs_dir() {
        let dir = programs.join(START_MENU_SUBDIR);
        let link = dir.join(PLAY_SHORTCUT_FILENAME);
        if shortcut_belongs_to(&link, target_dir) {
            let _ = std::fs::remove_file(link);
            // Only removed when empty.
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

// -----------------------------------------------------------------------------
// Silent Game Spawner (Zero Console Flash, LARP_MP=0, Isolated data-mp\)
// -----------------------------------------------------------------------------

/// The game of this folder already runs: the launcher switched to its window instead of
/// starting a second copy.
#[derive(Debug)]
pub struct GameAlreadyRunning;

impl std::fmt::Display for GameAlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The game is already running.")
    }
}

impl std::error::Error for GameAlreadyRunning {}

/// `true` when two program paths name the same file (case and slashes ignored).
fn same_program_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// A visible top-level window of a running `exe` (the same file), if there is one.
fn running_program_window(exe: &Path) -> Option<HWND> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Search<'a> {
        exe: &'a Path,
        own_pid: u32,
        found: HWND,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
        let search = unsafe { &mut *(lparam as *mut Search) };
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        if pid == 0 || pid == search.own_pid {
            return 1;
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return 1;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &raw mut len)
        };
        unsafe { CloseHandle(process) };
        if ok != 0 {
            let path = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
            if same_program_path(&path, search.exe) {
                search.found = hwnd;
                return 0;
            }
        }
        1
    }

    let mut search = Search {
        exe,
        own_pid: std::process::id(),
        found: null_mut(),
    };
    unsafe { EnumWindows(Some(each), (&raw mut search) as LPARAM) };
    (!search.found.is_null()).then_some(search.found)
}

/// Shows `hwnd` (restored if minimised) in front of other windows.
fn bring_to_front(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, SetForegroundWindow};
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
}

/// A game the launcher started: its process, the multiplayer data folder where the mod reports
/// how far the start got, and the log that gets the game's output.
pub struct LaunchedGame {
    pub child: std::process::Child,
    pub data_dir: Option<PathBuf>,
    pub log_file: PathBuf,
    pub started: std::time::SystemTime,
}

/// Spawns `larp.exe` silently with optional `AMERICASM_SERVER` forwarded from a validated
/// `americasm://connect/` deep link (never touches SP `data\`).
pub fn spawn_game_silent_with_server(
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
) -> Result<LaunchedGame> {
    let series_s = read_launcher_config(target_dir)
        .map(|c| c.series_s_mode)
        .unwrap_or(false);
    spawn_game_silent_with_options(target_dir, connect_target, series_s)
}

/// Spawns `larp.exe` silently with optional `AMERICASM_SERVER` and optional Series S Mode
/// (`--console series-s`, else `--console series-x`), strictly isolated in `data-mp\`.
pub fn spawn_game_silent_with_options(
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
    series_s_mode: bool,
) -> Result<LaunchedGame> {
    let appdata = resolve_active_appdata_for_target(target_dir, connect_target.is_some());
    spawn_game_silent_with_appdata(target_dir, connect_target, series_s_mode, appdata.as_ref())
}

/// Release key given with `--pubkey` for this run, used by the check before every launch.
static LAUNCH_PUBKEY_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the `--pubkey` of this run for the launch check.
pub fn set_launch_pubkey_override(pubkey: Option<&str>) {
    if let Some(pk) = pubkey.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = LAUNCH_PUBKEY_OVERRIDE.set(pk.to_owned());
    }
}

/// Before a launch: the files the game will load must match the installed release signatures
/// (`verify_installed_release`). A mismatch refuses the launch and points to Repair, unless the
/// developer switch `AMERICASM_ALLOW_UNVERIFIED_LAUNCH=1` is set.
fn check_installed_files_before_launch(target_dir: &Path) -> Result<()> {
    if americasm_installer::unverified_launch_allowed() {
        return Ok(());
    }
    // An update cut short is finished or undone first; if that fails, the check below refuses.
    let _ = americasm_installer::recover_interrupted_update(target_dir);
    let pubkey = resolve_release_pubkey(LAUNCH_PUBKEY_OVERRIDE.get().map(String::as_str))
        .context("invalid Ed25519 release public key")?;
    americasm_installer::verify_installed_release(target_dir, &pubkey).map_err(|e| {
        anyhow::anyhow!("{e}. Open Setup and choose Repair to download a fresh copy.")
    })?;
    Ok(())
}

/// Spawns `larp.exe` silently with an explicit optional [`AppDataLayout`] (used by Quick-Play Hub
/// and deep-link launches so `LARP_DATA_DIR`, `AMERICASM_DATA_DIR`, and `americasm-play.log`
/// strictly follow AppData mode when active).
pub fn spawn_game_silent_with_appdata(
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
    series_s_mode: bool,
    appdata_layout: Option<&AppDataLayout>,
) -> Result<LaunchedGame> {
    check_installed_files_before_launch(target_dir)?;
    let spec = build_game_launch_spec_with_appdata(
        target_dir,
        connect_target,
        series_s_mode,
        appdata_layout,
    )
    .context("prepare isolated MP launch spec")?;
    // A second copy of the game would fight the first over its files: switch to the running one.
    if let Some(window) = running_program_window(&spec.larp_exe) {
        bring_to_front(window);
        return Err(GameAlreadyRunning.into());
    }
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
    // Strip inherited LARP_* variables (SP settings never leak into MP) and a stray host-UI flag
    // (it would switch AmericasM off).
    for (k, _) in std::env::vars() {
        if americasm_installer::wizard::is_inherited_env_to_strip(&k) {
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

    let started = std::time::SystemTime::now();
    let child = cmd
        .spawn()
        .with_context(|| format!("launch '{}'", spec.larp_exe.display()))?;
    Ok(LaunchedGame {
        child,
        data_dir: spec.env.get("AMERICASM_DATA_DIR").map(PathBuf::from),
        log_file: spec.log_file,
        started,
    })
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

fn inflate(r: &RECT, d: i32) -> RECT {
    RECT {
        left: r.left - d,
        top: r.top - d,
        right: r.right + d,
        bottom: r.bottom + d,
    }
}

fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    (
        (lparam & 0xFFFF) as i16 as i32,
        ((lparam >> 16) & 0xFFFF) as i16 as i32,
    )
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

/// Outer window size for a client area of `w`×`h` logical pixels at `dpi`.
fn outer_window_size(w: i32, h: i32, style: u32, dpi: u32) -> (i32, i32) {
    let mut r = mk_rect(0, 0, scale(w, dpi), scale(h, dpi));
    unsafe {
        AdjustWindowRectExForDpi(&raw mut r, style, 0, 0, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// Top-left corner that centers a `w`×`h` window in the primary work area.
fn centered_origin(w: i32, h: i32) -> (i32, i32) {
    let mut work = mk_rect(0, 0, 1920, 1080);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
    }
    (
        work.left + ((work.right - work.left) - w).max(0) / 2,
        work.top + ((work.bottom - work.top) - h).max(0) / 2,
    )
}

/// Moves a window to the rectangle Windows suggests in `WM_DPICHANGED`.
unsafe fn apply_suggested_rect(hwnd: HWND, lparam: LPARAM) {
    if lparam == 0 {
        return;
    }
    let r = unsafe { &*(lparam as *const RECT) };
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Resizes a freshly created window when it landed on a monitor whose DPI differs from the
/// system DPI used to size it.
unsafe fn fit_window_to_dpi(hwnd: HWND, client_w: i32, client_h: i32, style: u32, dpi: u32) {
    let (w, h) = outer_window_size(client_w, client_h, style, dpi);
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
    }
}

/// Runs the message loop for one top-level window. Tab, Enter and Escape typed into a child
/// edit box go to the window itself, so the keyboard works the same everywhere; Ctrl+A selects
/// all text in an edit box. `arrow_child` also forwards Up/Down from that edit box.
unsafe fn run_window_loop(main: HWND, arrow_child: HWND) {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            if !msg.hwnd.is_null() && msg.hwnd != main && GetParent(msg.hwnd) == main {
                if msg.message == WM_KEYDOWN
                    && msg.wParam == usize::from(b'A')
                    && GetKeyState(i32::from(VK_CONTROL)) < 0
                {
                    SendMessageW(msg.hwnd, EM_SETSEL, 0, -1);
                    continue;
                }
                if msg.message == WM_CHAR && msg.wParam == 1 {
                    // Ctrl+A character: already handled above; swallow it so the edit doesn't beep.
                    continue;
                }
                let forward = match msg.message {
                    WM_KEYDOWN => {
                        let vk = msg.wParam as u16;
                        matches!(vk, VK_TAB | VK_RETURN | VK_ESCAPE)
                            || (msg.hwnd == arrow_child && matches!(vk, VK_UP | VK_DOWN))
                    }
                    WM_CHAR => matches!(msg.wParam, 9 | 13 | 27),
                    _ => false,
                };
                if forward {
                    msg.hwnd = main;
                }
            }
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

/// Puts `text` on the clipboard. Returns `false` when the clipboard is busy.
fn copy_text_to_clipboard(owner: HWND, text: &str) -> bool {
    let wide = to_wide(text);
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let mut ok = false;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * std::mem::size_of::<u16>());
        if !hmem.is_null() {
            let dst = GlobalLock(hmem).cast::<u16>();
            if !dst.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                GlobalUnlock(hmem);
                ok = !SetClipboardData(CF_UNICODETEXT_FORMAT, hmem).is_null();
            }
            if !ok {
                GlobalFree(hmem);
            }
        }
        CloseClipboard();
        ok
    }
}

struct FontSet {
    title: HFONT,
    section: HFONT,
    body: HFONT,
    body_bold: HFONT,
    small: HFONT,
    micro: HFONT,
    mono: HFONT,
    icon_small: HFONT,
    icon: HFONT,
    icon_large: HFONT,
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
            title: make("Segoe UI", 21, 600),
            section: make("Segoe UI", 15, 600),
            body: make("Segoe UI", 13, 400),
            body_bold: make("Segoe UI", 13, 600),
            small: make("Segoe UI", 12, 400),
            micro: make("Segoe UI", 11, 700),
            mono: make("Consolas", 12, 400),
            icon_small: make(ICON_FONT_FACE, 11, 400),
            icon: make(ICON_FONT_FACE, 15, 400),
            icon_large: make(ICON_FONT_FACE, 40, 400),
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
            self.small,
            self.micro,
            self.mono,
            self.icon_small,
            self.icon,
            self.icon_large,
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

unsafe fn draw_flat_box(hdc: *mut core::ffi::c_void, r: &RECT, fill: COLORREF, border: COLORREF) {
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

/// Draws a `t`-pixel outline (no fill) inside `r`.
unsafe fn draw_frame(hdc: *mut core::ffi::c_void, r: &RECT, col: COLORREF, t: i32) {
    unsafe {
        fill_solid(hdc, &mk_rect(r.left, r.top, r.right - r.left, t), col);
        fill_solid(
            hdc,
            &mk_rect(r.left, r.bottom - t, r.right - r.left, t),
            col,
        );
        fill_solid(hdc, &mk_rect(r.left, r.top, t, r.bottom - r.top), col);
        fill_solid(hdc, &mk_rect(r.right - t, r.top, t, r.bottom - r.top), col);
    }
}

unsafe fn draw_hline(hdc: *mut core::ffi::c_void, x1: i32, x2: i32, y: i32, col: COLORREF) {
    unsafe { fill_solid(hdc, &mk_rect(x1, y, x2 - x1, 1), col) };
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
        DrawTextW(
            hdc,
            w.as_ptr(),
            (w.len() - 1) as i32,
            &raw mut rect,
            flags | DT_NOPREFIX,
        );
        SelectObject(hdc, old_font);
    }
}

unsafe fn measure_text(hdc: *mut core::ffi::c_void, font: HFONT, text: &str) -> i32 {
    unsafe {
        let old_font = SelectObject(hdc, font);
        let w = to_wide(text);
        let mut size = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(hdc, w.as_ptr(), (w.len() - 1) as i32, &raw mut size);
        SelectObject(hdc, old_font);
        size.cx
    }
}

/// Draws the app icon, or a flat "A" emblem when no icon resource is available.
unsafe fn draw_brand_mark(hdc: *mut core::ffi::c_void, icon: HICON, x: i32, y: i32, size: i32) {
    if !icon.is_null() {
        unsafe {
            DrawIconEx(hdc, x, y, icon, size, size, 0, null_mut(), 0x0003);
        }
        return;
    }
    // The test executable and unpackaged builds may not carry the icon.
    // These are the six folds of assets/americasm-logo.svg in its 256px viewBox.
    for (color, points) in [
        (rgb(67, 108, 18), &[(148, 44), (126, 96), (138, 122)][..]),
        (
            COL_ACCENT_PLAY,
            &[(148, 44), (182, 122), (138, 122), (126, 96)],
        ),
        (
            rgb(220, 226, 232),
            &[(82, 212), (104, 158), (144, 136), (156, 168)],
        ),
        (rgb(181, 192, 204), &[(82, 212), (104, 158), (112, 174)]),
        (
            COL_TEXT_PRIMARY,
            &[(144, 136), (196, 154), (218, 212), (174, 212), (156, 168)],
        ),
        (
            COL_TEXT_PRIMARY,
            &[(38, 212), (108, 44), (148, 44), (82, 212)],
        ),
    ] {
        let mut scaled = [POINT { x: 0, y: 0 }; 5];
        for (pt, (px, py)) in scaled.iter_mut().zip(points) {
            *pt = POINT {
                x: x + (px * size + 128) / 256,
                y: y + (py * size + 128) / 256,
            };
        }
        unsafe {
            let brush = CreateSolidBrush(color);
            let pen = CreatePen(PS_SOLID, 1, color);
            let old_b = SelectObject(hdc, brush);
            let old_p = SelectObject(hdc, pen);
            Polygon(hdc, scaled.as_ptr(), points.len() as i32);
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
            DeleteObject(brush);
            DeleteObject(pen);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BtnKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

#[derive(Clone, Copy, Default)]
struct BtnState {
    hovered: bool,
    pressed: bool,
    focused: bool,
    disabled: bool,
}

unsafe fn button_width(
    hdc: *mut core::ffi::c_void,
    fonts: &FontSet,
    label: &str,
    kind: BtnKind,
    dpi: u32,
) -> i32 {
    let text_w = unsafe { measure_text(hdc, fonts.body_bold, label) };
    if kind == BtnKind::Ghost {
        text_w + scale(24, dpi)
    } else {
        (text_w + scale(36, dpi)).max(scale(96, dpi))
    }
}

unsafe fn paint_button(
    hdc: *mut core::ffi::c_void,
    fonts: &FontSet,
    dpi: u32,
    r: &RECT,
    label: &str,
    kind: BtnKind,
    st: BtnState,
) {
    let (fill, border, text) = if st.disabled {
        (Some(COL_BG_INSET), COL_BORDER_SUBTLE, COL_TEXT_MUTED)
    } else {
        match kind {
            BtnKind::Primary => {
                let f = if st.pressed {
                    COL_ACCENT_PLAY_PRESS
                } else if st.hovered {
                    COL_ACCENT_PLAY_HOVER
                } else {
                    COL_ACCENT_PLAY
                };
                (Some(f), f, COL_BG_INSET)
            }
            BtnKind::Danger => {
                let f = if st.hovered || st.pressed {
                    COL_STATUS_DANGER_HOVER
                } else {
                    COL_STATUS_DANGER
                };
                (Some(f), f, COL_BG_INSET)
            }
            BtnKind::Secondary => {
                let f = if st.pressed {
                    COL_BG_INSET
                } else if st.hovered {
                    COL_BG_SURFACE_HOVER
                } else {
                    COL_BG_SURFACE
                };
                let b = if st.hovered {
                    COL_TEXT_MUTED
                } else {
                    COL_BORDER
                };
                (Some(f), b, COL_TEXT_PRIMARY)
            }
            BtnKind::Ghost => {
                if st.hovered || st.pressed {
                    (
                        Some(COL_BG_SURFACE_HOVER),
                        COL_BG_SURFACE_HOVER,
                        COL_TEXT_PRIMARY,
                    )
                } else {
                    (None, COL_BORDER, COL_ACCENT_BLUE)
                }
            }
        }
    };
    unsafe {
        if let Some(fill) = fill {
            draw_flat_box(hdc, r, fill, border);
        }
        draw_text(
            hdc,
            fonts.body_bold,
            text,
            label,
            *r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        if st.focused {
            draw_frame(hdc, &inflate(r, scale(3, dpi)), COL_ACCENT_BLUE, 1);
        }
    }
}

/// Square checkbox; returns its rectangle.
unsafe fn paint_checkbox(
    hdc: *mut core::ffi::c_void,
    fonts: &FontSet,
    dpi: u32,
    x: i32,
    cy: i32,
    checked: bool,
    hovered: bool,
) -> RECT {
    let sz = scale(18, dpi);
    let r = mk_rect(x, cy - sz / 2, sz, sz);
    unsafe {
        if checked {
            draw_flat_box(hdc, &r, COL_ACCENT_BLUE, COL_ACCENT_BLUE);
            draw_text(
                hdc,
                fonts.icon_small,
                COL_BG_INSET,
                ICON_CHECK,
                r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else {
            draw_flat_box(
                hdc,
                &r,
                COL_BG_INSET,
                if hovered { COL_TEXT_MUTED } else { COL_BORDER },
            );
        }
    }
    r
}

/// Square radio marker (flat style): a filled inner square when selected.
unsafe fn paint_radio(
    hdc: *mut core::ffi::c_void,
    dpi: u32,
    x: i32,
    cy: i32,
    selected: bool,
    accent: COLORREF,
    hovered: bool,
) {
    let sz = scale(16, dpi);
    let r = mk_rect(x, cy - sz / 2, sz, sz);
    let border = if selected {
        accent
    } else if hovered {
        COL_TEXT_MUTED
    } else {
        COL_BORDER
    };
    unsafe {
        draw_flat_box(hdc, &r, COL_BG_INSET, border);
        if selected {
            let inset = scale(4, dpi);
            fill_solid(
                hdc,
                &mk_rect(
                    r.left + inset,
                    r.top + inset,
                    sz - inset * 2,
                    sz - inset * 2,
                ),
                accent,
            );
        }
    }
}

fn validation_color(v: &FolderValidation) -> COLORREF {
    match v {
        FolderValidation::Valid { .. } => COL_STATUS_OK,
        FolderValidation::NeedsAttention { .. } => COL_STATUS_WARN,
        FolderValidation::Invalid { .. } => COL_STATUS_DANGER,
    }
}

/// Which "Play AmericasM" shortcuts exist right now, in words.
fn shortcut_summary(target_dir: &Path) -> String {
    let desktop = desktop_shortcut_exists(target_dir);
    let start = known_start_menu_programs_dir().is_some_and(|d| {
        shortcut_belongs_to(
            &d.join(START_MENU_SUBDIR).join(PLAY_SHORTCUT_FILENAME),
            target_dir,
        )
    });
    match (desktop, start) {
        (true, true) => "Desktop and Start menu",
        (true, false) => "Desktop",
        (false, true) => "Start menu",
        (false, false) => "In the game folder only",
    }
    .to_owned()
}

fn desktop_shortcut_exists(target_dir: &Path) -> bool {
    known_desktop_dir()
        .is_some_and(|d| shortcut_belongs_to(&d.join(PLAY_SHORTCUT_FILENAME), target_dir))
}

/// A plain Windows message box with an information icon and OK.
fn show_info_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    let title = to_wide(title);
    let text = to_wide(text);
    unsafe {
        MessageBoxW(
            null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// A Windows Yes/No question; true on Yes.
fn ask_yes_no(owner: HWND, title: &str, text: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_YESNO, MessageBoxW,
    };
    let title = to_wide(title);
    let text = to_wide(text);
    unsafe {
        MessageBoxW(
            owner,
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        ) == IDYES
    }
}

/// Starts this program again on its Setup window.
fn open_setup_window() -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| Command::new(exe).arg("--setup").spawn().is_ok())
}

// -----------------------------------------------------------------------------
// Setup Wizard: one-click install, manage (update / repair / uninstall), progress, result
// -----------------------------------------------------------------------------

const WIZARD_CLIENT_W: i32 = 680;
const WIZARD_CLIENT_H: i32 = 500;
const WIZARD_HEADER_H: i32 = 64;
const WIZARD_FOOTER_H: i32 = 68;
const WIZARD_PAD: i32 = 28;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlId {
    BtnPrimary,
    BtnClose,
    BtnBack,
    BtnPlay,
    BtnOpenHub,
    BtnChangeFolder,
    BtnBrowse,
    BtnManage,
    BtnCopyDetails,
    ActionUpdate,
    ActionRepair,
    ActionUninstall,
    OptDesktop,
    OptStartMenu,
    OptAutoUpdate,
    OptPurgeDataMp,
    Candidate(usize),
    EditPath,
}

impl ControlId {
    fn shows_hand(self) -> bool {
        self != ControlId::EditPath
    }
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
    focus: Option<ControlId>,
    focus_visible: bool,
    tracking_mouse: bool,
    suppress_edit_change: bool,
    launch_after_close: bool,
    launch_just_updated: bool,
    open_hub_after_close: bool,
    candidate_tags: Vec<&'static str>,
    details_copied: bool,
    shortcut_summary: String,
}

impl WizardWindowState {
    fn s(&self, px: i32) -> i32 {
        scale(px, self.dpi)
    }

    fn client_size(&self) -> (i32, i32) {
        let mut rc = mk_rect(0, 0, 0, 0);
        unsafe {
            GetClientRect(self.hwnd, &raw mut rc);
        }
        (rc.right - rc.left, rc.bottom - rc.top)
    }

    fn edit_frame_rect(&self, w: i32) -> RECT {
        let pad = self.s(WIZARD_PAD);
        let top = self.s(WIZARD_HEADER_H);
        let browse_w = self.s(116);
        mk_rect(
            pad,
            top + self.s(96),
            w - pad * 2 - browse_w - self.s(10),
            self.s(38),
        )
    }

    fn set_dpi(&mut self, dpi: u32) {
        if dpi == self.dpi {
            return;
        }
        self.dpi = dpi;
        let old = std::mem::replace(&mut self.fonts, FontSet::create(dpi));
        if !self.edit_hwnd.is_null() {
            unsafe {
                SendMessageW(self.edit_hwnd, WM_SETFONT, self.fonts.mono as WPARAM, 1);
            }
        }
        drop(old);
    }

    /// Shows the folder edit box on the folder page (inside its painted frame) and hides it
    /// everywhere else.
    fn sync_edit(&mut self) {
        if self.edit_hwnd.is_null() {
            return;
        }
        unsafe {
            if self.wizard.page == WizardPage::InstallFolder {
                let (w, _) = self.client_size();
                let f = self.edit_frame_rect(w);
                let eh = self.s(20);
                let ex = f.left + self.s(12);
                MoveWindow(
                    self.edit_hwnd,
                    ex,
                    f.top + (f.bottom - f.top - eh) / 2,
                    f.right - ex - self.s(10),
                    eh,
                    1,
                );
                let cur = self.read_edit_text();
                let want = self.wizard.target_dir.to_string_lossy().into_owned();
                if cur != want {
                    self.suppress_edit_change = true;
                    SetWindowTextW(self.edit_hwnd, to_wide(&want).as_ptr());
                    self.suppress_edit_change = false;
                }
                ShowWindow(self.edit_hwnd, SW_SHOW);
            } else {
                if GetFocus() == self.edit_hwnd {
                    SetFocus(self.hwnd);
                }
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

    fn focus_edit(&mut self) {
        if self.edit_hwnd.is_null() || self.wizard.page != WizardPage::InstallFolder {
            return;
        }
        self.focus = Some(ControlId::EditPath);
        unsafe {
            SetFocus(self.edit_hwnd);
            SendMessageW(self.edit_hwnd, EM_SETSEL, 0, -1);
        }
        self.invalidate();
    }

    fn after_page_change(&mut self) {
        self.focus = None;
        self.hovered = None;
        self.pressed = None;
        self.details_copied = false;
        self.sync_edit();
        self.invalidate();
    }

    fn trigger_worker(&mut self) {
        let hwnd_raw = self.hwnd as usize;
        let target_dir = self.wizard.target_dir.clone();
        let action = self.wizard.action;
        let options = self.wizard.options.clone();
        let pubkey_override = self.pubkey_override.clone();
        let force =
            self.force_install || matches!(action, WizardAction::Install | WizardAction::Repair);

        self.display_progress = 2.0;
        unsafe {
            SetTimer(self.hwnd, TIMER_SMOOTH_PROGRESS, 30, None);
        }

        thread::spawn(move || {
            let send = |ev: WizardWorkerEvent| {
                let boxed = Box::into_raw(Box::new(ev));
                unsafe {
                    let ok =
                        PostMessageW(hwnd_raw as HWND, WM_APP_WORKER_EVENT, 0, boxed as LPARAM);
                    if ok == 0 {
                        drop(Box::from_raw(boxed));
                    }
                }
            };

            if action == WizardAction::Uninstall {
                send(WizardWorkerEvent::Progress(
                    20,
                    "Removing AmericasM files...".to_owned(),
                ));
                match uninstall(&target_dir, options.purge_data_mp_on_uninstall) {
                    Ok(rep) if !rep.failed.is_empty() => {
                        // Files of ours are still there (in use): the Installed apps entry and
                        // the record stay, so Uninstall can be run again to finish.
                        let _ = program::remove_after_exit(&rep.pending_after_exit);
                        let list: Vec<String> =
                            rep.failed.iter().map(|p| p.display().to_string()).collect();
                        send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                            message: format!(
                                "Uninstall could not remove {} file(s), probably because the game is still running. Close the game and run Uninstall again.\n{}",
                                list.len(),
                                list.join("\n")
                            ),
                        }));
                    }
                    Ok(rep) => {
                        send(WizardWorkerEvent::Progress(
                            70,
                            "Removing shortcuts and the Installed apps entry...".to_owned(),
                        ));
                        remove_user_shortcuts(&target_dir);
                        let _ = program::remove_registry_entries(&target_dir);
                        // The running AmericasM.exe goes once this window closes.
                        let _ = program::remove_after_exit(&rep.pending_after_exit);
                        let done = if rep.kept_modified.is_empty() {
                            "AmericasM was removed.".to_owned()
                        } else {
                            format!(
                                "AmericasM was removed. {} changed file(s) were kept.",
                                rep.kept_modified.len()
                            )
                        };
                        send(WizardWorkerEvent::Progress(100, done));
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

            // Install / Update / Repair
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
                        "Saving your settings...".to_owned(),
                    ));
                    let _ = write_launcher_config(
                        &target_dir,
                        &LauncherConfig {
                            auto_update_on_launch: options.auto_update_on_launch,
                            series_s_mode: read_launcher_config(&target_dir)
                                .map(|c| c.series_s_mode)
                                .unwrap_or(false),
                        },
                    );
                    // AmericasM.exe in the game folder, files of earlier versions removed,
                    // the record of installed files, then the protocol and Installed apps entry.
                    let tidy = program::tidy_install(&target_dir, true);
                    if let Some(exe) = &tidy.program_exe {
                        program::register_program(&target_dir, exe);
                    }

                    send(WizardWorkerEvent::Progress(
                        97,
                        "Creating shortcuts...".to_owned(),
                    ));
                    let programs = known_start_menu_programs_dir();
                    let mut specs = build_shortcut_specs(
                        &target_dir,
                        &options,
                        known_desktop_dir().as_deref(),
                        programs.as_deref(),
                    );
                    if action == WizardAction::Install {
                        // The player ticked these: replace a shortcut only if it is this
                        // folder's own or nothing is there yet.
                        specs.retain(|s| {
                            s.link_path.starts_with(&target_dir)
                                || !s.link_path.exists()
                                || shortcut_belongs_to(&s.link_path, &target_dir)
                        });
                    } else {
                        // Update and Repair refresh the shortcuts this folder already has and
                        // bring back a missing Start menu entry (Windows Search needs it). They
                        // don't bring back a deleted Desktop shortcut or take over another
                        // install's.
                        specs.retain(|s| {
                            refresh_keeps_shortcut(s, &target_dir, programs.as_deref())
                        });
                    }
                    let created = specs
                        .iter()
                        .filter(|spec| create_windows_shortcut(spec).is_ok())
                        .count();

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
                        format!("AmericasM {version} is ready."),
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

    fn close(&self) {
        if !self.wizard.operation_running {
            unsafe { DestroyWindow(self.hwnd) };
        }
    }

    /// The main button of each page (also what Enter does).
    fn primary_action(&mut self) {
        match self.wizard.page {
            WizardPage::Welcome | WizardPage::Options => {
                if self.wizard.start_now() {
                    self.after_page_change();
                    self.trigger_worker();
                } else if !self.wizard.operation_running {
                    self.wizard.open_folder_page();
                    self.after_page_change();
                    self.focus_edit();
                }
            }
            WizardPage::InstallFolder => {
                if self.wizard.confirm_folder() {
                    self.after_page_change();
                }
            }
            WizardPage::Progress => {}
            WizardPage::Complete => match &self.wizard.outcome {
                Some(WizardOutcome::Installed { .. }) => {
                    self.launch_after_close = true;
                    self.launch_just_updated = true;
                    self.close();
                }
                Some(WizardOutcome::Failed { .. }) => {
                    if self.wizard.retry() {
                        self.after_page_change();
                        self.trigger_worker();
                    }
                }
                _ => self.close(),
            },
        }
    }

    fn escape(&mut self) {
        if self.wizard.operation_running {
            return;
        }
        if self.wizard.page == WizardPage::InstallFolder {
            if self.wizard.back() {
                self.after_page_change();
            }
        } else {
            self.close();
        }
    }

    fn handle_click(&mut self, id: ControlId) {
        match id {
            ControlId::BtnPrimary => self.primary_action(),
            ControlId::BtnClose => self.close(),
            ControlId::BtnBack => {
                if self.wizard.back() {
                    self.after_page_change();
                }
            }
            ControlId::BtnPlay => {
                self.launch_after_close = true;
                self.close();
            }
            ControlId::BtnOpenHub => {
                self.open_hub_after_close = true;
                self.close();
            }
            ControlId::BtnChangeFolder => {
                self.wizard.open_folder_page();
                self.after_page_change();
                self.focus_edit();
            }
            ControlId::BtnBrowse => {
                let init = self
                    .wizard
                    .target_dir
                    .is_dir()
                    .then_some(self.wizard.target_dir.as_path());
                if let Some(chosen) = pick_folder_modern(self.hwnd, init) {
                    self.wizard.set_target_dir(chosen);
                    self.sync_edit();
                    self.invalidate();
                }
            }
            ControlId::BtnManage => {
                self.wizard.return_to_manage();
                self.after_page_change();
            }
            ControlId::BtnCopyDetails => {
                if let Some(WizardOutcome::Failed { message }) = &self.wizard.outcome {
                    let text = format!(
                        "AmericasM Setup {}\nFolder: {}\n{}",
                        env!("CARGO_PKG_VERSION"),
                        self.wizard.target_dir.display(),
                        message
                    );
                    self.details_copied = copy_text_to_clipboard(self.hwnd, &text);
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
                    self.sync_edit();
                    self.invalidate();
                }
            }
            ControlId::EditPath => self.focus_edit(),
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<ControlId> {
        self.hits
            .iter()
            .rev()
            .find(|h| pt_in_rect(&h.rect, x, y))
            .map(|h| h.id)
    }

    /// Tab / Shift+Tab through everything clickable on the page, in reading order.
    fn move_focus(&mut self, backwards: bool) {
        let mut order: Vec<ControlId> = Vec::new();
        for h in &self.hits {
            if !order.contains(&h.id) {
                order.push(h.id);
            }
        }
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match self.focus.and_then(|f| order.iter().position(|x| *x == f)) {
            Some(i) if backwards => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if backwards => n - 1,
            None => 0,
        };
        let id = order[next];
        self.focus_visible = true;
        if id == ControlId::EditPath {
            self.focus_edit();
        } else {
            self.focus = Some(id);
            unsafe {
                SetFocus(self.hwnd);
            }
        }
        self.invalidate();
    }

    fn is_focused(&self, id: ControlId) -> bool {
        self.focus_visible && self.focus == Some(id)
    }

    fn invalidate(&self) {
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    unsafe fn button(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: ControlId,
        r: RECT,
        label: &str,
        kind: BtnKind,
        enabled: bool,
    ) {
        let st = BtnState {
            hovered: enabled && self.hovered == Some(id),
            pressed: enabled && self.pressed == Some(id),
            focused: enabled && self.is_focused(id),
            disabled: !enabled,
        };
        unsafe { paint_button(hdc, &self.fonts, self.dpi, &r, label, kind, st) };
        if enabled {
            self.hits.push(HitRegion { id, rect: r });
        }
    }

    /// Checkbox plus label; the whole row is clickable.
    unsafe fn check_row(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: ControlId,
        x: i32,
        y: i32,
        checked: bool,
        label: &str,
    ) {
        let row_h = self.s(28);
        let hovered = self.hovered == Some(id);
        unsafe {
            paint_checkbox(
                hdc,
                &self.fonts,
                self.dpi,
                x,
                y + row_h / 2,
                checked,
                hovered,
            );
            let tx = x + self.s(30);
            let tw = measure_text(hdc, self.fonts.body, label);
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                label,
                mk_rect(tx, y, tw + self.s(4), row_h),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let hit = mk_rect(x - self.s(6), y, tx - x + tw + self.s(14), row_h);
            if self.is_focused(id) {
                draw_frame(hdc, &hit, COL_ACCENT_BLUE, 1);
            }
            self.hits.push(HitRegion { id, rect: hit });
        }
    }

    fn paint(&mut self, hdc: *mut core::ffi::c_void, client: RECT) {
        self.hits.clear();
        let w = client.right - client.left;
        let h = client.bottom - client.top;
        let header_h = self.s(WIZARD_HEADER_H);
        let footer_h = self.s(WIZARD_FOOTER_H);
        let content_bottom = h - footer_h;

        unsafe {
            fill_solid(hdc, &client, COL_BG_CANVAS);

            // Header: brand, version, steps
            fill_solid(hdc, &mk_rect(0, 0, w, header_h), COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, header_h - 1, COL_BORDER);
            let pad = self.s(WIZARD_PAD);
            draw_brand_mark(hdc, self.icon_small, pad, self.s(18), self.s(28));
            draw_text(
                hdc,
                self.fonts.section,
                COL_TEXT_PRIMARY,
                "AmericasM Setup",
                mk_rect(pad + self.s(40), self.s(13), self.s(220), self.s(22)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_MUTED,
                &format!("Version {}", env!("CARGO_PKG_VERSION")),
                mk_rect(pad + self.s(40), self.s(34), self.s(220), self.s(18)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            self.paint_steps(hdc, w, header_h);

            match self.wizard.page {
                WizardPage::Welcome | WizardPage::Options => {
                    self.paint_welcome(hdc, w, header_h);
                }
                WizardPage::InstallFolder => self.paint_folder(hdc, w, header_h, content_bottom),
                WizardPage::Progress => self.paint_progress(hdc, w, header_h, content_bottom),
                WizardPage::Complete => self.paint_complete(hdc, w, header_h, content_bottom),
            }

            fill_solid(hdc, &mk_rect(0, content_bottom, w, footer_h), COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, content_bottom, COL_BORDER);
            self.paint_footer(hdc, w, content_bottom, footer_h);
        }
    }

    unsafe fn paint_steps(&mut self, hdc: *mut core::ffi::c_void, w: i32, header_h: i32) {
        let labels: [&str; 3] = if self.wizard.action.is_uninstall() {
            ["Choose", "Remove", "Done"]
        } else {
            ["Set up", "Install", "Play"]
        };
        let (current, failed) = match self.wizard.page {
            WizardPage::Welcome | WizardPage::InstallFolder | WizardPage::Options => {
                (0usize, false)
            }
            WizardPage::Progress => (1, false),
            WizardPage::Complete => match self.wizard.outcome {
                Some(WizardOutcome::Failed { .. }) => (1, true),
                _ => (3, false),
            },
        };
        let tile = self.s(20);
        let gap = self.s(8);
        let conn = self.s(16);
        let conn_margin = self.s(8);
        let widths: Vec<i32> = labels
            .iter()
            .map(|l| unsafe { measure_text(hdc, self.fonts.small, l) })
            .collect();
        let total: i32 = widths.iter().map(|lw| tile + gap + lw).sum::<i32>()
            + (labels.len() as i32 - 1) * (conn + conn_margin * 2);
        let mut x = w - self.s(WIZARD_PAD) - total;
        let cy = header_h / 2;
        for (i, label) in labels.iter().enumerate() {
            let r = mk_rect(x, cy - tile / 2, tile, tile);
            let done = i < current;
            let is_cur = i == current;
            let center = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
            unsafe {
                if done {
                    draw_flat_box(hdc, &r, COL_STATUS_OK, COL_STATUS_OK);
                    draw_text(
                        hdc,
                        self.fonts.icon_small,
                        COL_BG_INSET,
                        ICON_CHECK,
                        r,
                        center,
                    );
                } else if is_cur && failed {
                    draw_flat_box(hdc, &r, COL_STATUS_DANGER, COL_STATUS_DANGER);
                    draw_text(hdc, self.fonts.body_bold, COL_BG_INSET, "!", r, center);
                } else if is_cur {
                    draw_flat_box(hdc, &r, COL_ACCENT_BLUE, COL_ACCENT_BLUE);
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        COL_BG_INSET,
                        &(i + 1).to_string(),
                        r,
                        center,
                    );
                } else {
                    draw_flat_box(hdc, &r, COL_BG_INSET, COL_BORDER);
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_MUTED,
                        &(i + 1).to_string(),
                        r,
                        center,
                    );
                }
                let label_col = if is_cur {
                    COL_TEXT_PRIMARY
                } else if done {
                    COL_TEXT_SECONDARY
                } else {
                    COL_TEXT_MUTED
                };
                draw_text(
                    hdc,
                    self.fonts.small,
                    label_col,
                    label,
                    mk_rect(x + tile + gap, cy - self.s(10), widths[i] + 2, self.s(20)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            x += tile + gap + widths[i];
            if i + 1 < labels.len() {
                let col = if done { COL_STATUS_OK } else { COL_BORDER };
                unsafe { draw_hline(hdc, x + conn_margin, x + conn_margin + conn, cy, col) };
                x += conn + conn_margin * 2;
            }
        }
    }

    unsafe fn paint_title(
        &self,
        hdc: *mut core::ffi::c_void,
        x: i32,
        top: i32,
        width: i32,
        title: &str,
        subtitle: &str,
    ) {
        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                title,
                mk_rect(x, top + self.s(22), width, self.s(32)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                subtitle,
                mk_rect(x, top + self.s(56), width, self.s(20)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    }

    unsafe fn paint_folder_card(&mut self, hdc: *mut core::ffi::c_void, r: RECT) {
        let dpi = self.dpi;
        unsafe {
            draw_flat_box(hdc, &r, COL_BG_SURFACE, COL_BORDER);
            let inner_l = r.left + self.s(16);
            let label = "Change…";
            let btn_w = button_width(hdc, &self.fonts, label, BtnKind::Secondary, dpi);
            let btn_h = self.s(34);
            let btn_r = mk_rect(
                r.right - self.s(16) - btn_w,
                r.top + (r.bottom - r.top - btn_h) / 2,
                btn_w,
                btn_h,
            );
            let text_w = btn_r.left - self.s(16) - inner_l;
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                "Game folder",
                mk_rect(inner_l, r.top + self.s(12), text_w, self.s(14)),
                DT_LEFT | DT_SINGLELINE,
            );
            let path = self.wizard.target_dir.to_string_lossy().into_owned();
            let path_r = mk_rect(inner_l, r.top + self.s(29), text_w, self.s(22));
            if path.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_SECONDARY,
                    "No game folder found yet",
                    path_r,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            } else {
                draw_text(
                    hdc,
                    self.fonts.mono,
                    COL_TEXT_PRIMARY,
                    &path,
                    path_r,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_PATH_ELLIPSIS,
                );
            }
            let line_y = r.top + self.s(54);
            let dot = self.s(8);
            fill_solid(
                hdc,
                &mk_rect(inner_l, line_y + (self.s(18) - dot) / 2, dot, dot),
                validation_color(&self.wizard.validation),
            );
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_SECONDARY,
                self.wizard.validation.summary(),
                mk_rect(
                    inner_l + self.s(16),
                    line_y,
                    text_w - self.s(16),
                    self.s(18),
                ),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            self.button(
                hdc,
                ControlId::BtnChangeFolder,
                btn_r,
                label,
                BtnKind::Secondary,
                true,
            );
        }
    }

    unsafe fn paint_welcome(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32) {
        let dpi = self.dpi;
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        let existing = matches!(self.wizard.mode, WizardMode::ExistingInstall { .. });

        let title = match &self.wizard.mode {
            WizardMode::ExistingInstall {
                installed_version: Some(v),
                ..
            } => format!("AmericasM {v} is installed"),
            WizardMode::ExistingInstall { .. } => "AmericasM is installed".to_owned(),
            WizardMode::FreshInstall => "Install AmericasM".to_owned(),
        };
        let subtitle = if existing {
            "Update to the newest version, repair a broken install, or remove it."
        } else {
            "Choose the game folder and options, then press Install."
        };

        unsafe {
            self.paint_title(hdc, pad, top, cw, &title, subtitle);
            self.paint_folder_card(hdc, mk_rect(pad, top + self.s(92), cw, self.s(80)));

            let sec_y = top + self.s(194);
            if existing {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    COL_TEXT_MUTED,
                    "Manage installation",
                    mk_rect(pad, sec_y, cw, self.s(14)),
                    DT_LEFT | DT_SINGLELINE,
                );
                let gap = self.s(12);
                let tile_w = (cw - gap * 2) / 3;
                let tile_y = sec_y + self.s(22);
                let tile_h = self.s(78);
                let tiles = [
                    (
                        ControlId::ActionUpdate,
                        WizardAction::Update,
                        "Update",
                        "Get the newest version.",
                    ),
                    (
                        ControlId::ActionRepair,
                        WizardAction::Repair,
                        "Repair",
                        "Download and replace every AmericasM file.",
                    ),
                    (
                        ControlId::ActionUninstall,
                        WizardAction::Uninstall,
                        "Uninstall",
                        "Remove AmericasM from this game folder.",
                    ),
                ];
                for (i, (id, act, name, desc)) in tiles.iter().enumerate() {
                    let r = mk_rect(pad + (i as i32) * (tile_w + gap), tile_y, tile_w, tile_h);
                    let selected = self.wizard.action == *act;
                    let hovered = self.hovered == Some(*id);
                    let accent = if *act == WizardAction::Uninstall {
                        COL_STATUS_DANGER
                    } else {
                        COL_ACCENT_BLUE
                    };
                    let fill = if selected || hovered {
                        COL_BG_SURFACE_HOVER
                    } else {
                        COL_BG_SURFACE
                    };
                    let border = if selected {
                        accent
                    } else if hovered {
                        COL_TEXT_MUTED
                    } else {
                        COL_BORDER
                    };
                    draw_flat_box(hdc, &r, fill, border);
                    if selected {
                        draw_frame(hdc, &inflate(&r, -1), accent, 1);
                    }
                    paint_radio(
                        hdc,
                        dpi,
                        r.left + self.s(14),
                        r.top + self.s(22),
                        selected,
                        accent,
                        hovered,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        COL_TEXT_PRIMARY,
                        name,
                        mk_rect(
                            r.left + self.s(38),
                            r.top + self.s(12),
                            tile_w - self.s(50),
                            self.s(20),
                        ),
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_SECONDARY,
                        desc,
                        mk_rect(
                            r.left + self.s(14),
                            r.top + self.s(38),
                            tile_w - self.s(28),
                            self.s(34),
                        ),
                        DT_LEFT | DT_WORDBREAK,
                    );
                    if self.is_focused(*id) {
                        draw_frame(hdc, &inflate(&r, self.s(3)), COL_ACCENT_BLUE, 1);
                    }
                    self.hits.push(HitRegion { id: *id, rect: r });
                }
                let opt_y = tile_y + tile_h + self.s(18);
                if self.wizard.action.is_uninstall() {
                    self.check_row(
                        hdc,
                        ControlId::OptPurgeDataMp,
                        pad,
                        opt_y,
                        self.wizard.options.purge_data_mp_on_uninstall,
                        "Also delete multiplayer settings and saved servers",
                    );
                } else {
                    self.check_row(
                        hdc,
                        ControlId::OptAutoUpdate,
                        pad,
                        opt_y,
                        self.wizard.options.auto_update_on_launch,
                        "Keep AmericasM up to date automatically",
                    );
                }
            } else {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    COL_TEXT_MUTED,
                    "Installation options",
                    mk_rect(pad, sec_y, cw, self.s(14)),
                    DT_LEFT | DT_SINGLELINE,
                );
                let art = mk_rect(w - pad - self.s(278), sec_y, self.s(278), self.s(124));
                if !cover::draw(hdc, art) {
                    draw_brand_mark(
                        hdc,
                        self.icon_small,
                        art.left + self.s(91),
                        art.top + self.s(14),
                        self.s(96),
                    );
                }
                let rows = [
                    (
                        ControlId::OptDesktop,
                        self.wizard.options.create_desktop_shortcut,
                        "Create a desktop shortcut",
                    ),
                    (
                        ControlId::OptStartMenu,
                        self.wizard.options.create_start_menu_shortcut,
                        "Add to the Start menu",
                    ),
                    (
                        ControlId::OptAutoUpdate,
                        self.wizard.options.auto_update_on_launch,
                        "Keep AmericasM up to date automatically",
                    ),
                ];
                for (i, (id, checked, label)) in rows.iter().enumerate() {
                    let y = sec_y + self.s(22) + (i as i32) * self.s(34);
                    self.check_row(hdc, *id, pad, y, *checked, label);
                }
            }
        }
    }

    unsafe fn paint_folder(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32, bottom: i32) {
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        unsafe {
            self.paint_title(
                hdc,
                pad,
                top,
                cw,
                "Choose your game folder",
                "Pick the folder your game runs from. It usually has a bin folder with larp.exe in it.",
            );

            let f = self.edit_frame_rect(w);
            let edit_focused = !self.edit_hwnd.is_null() && GetFocus() == self.edit_hwnd;
            let frame_border = if edit_focused {
                COL_ACCENT_BLUE
            } else if self.hovered == Some(ControlId::EditPath) {
                COL_TEXT_MUTED
            } else {
                COL_BORDER
            };
            draw_flat_box(hdc, &f, COL_BG_INSET, frame_border);
            self.hits.push(HitRegion {
                id: ControlId::EditPath,
                rect: f,
            });
            let browse_r = mk_rect(f.right + self.s(10), f.top, self.s(116), f.bottom - f.top);
            self.button(
                hdc,
                ControlId::BtnBrowse,
                browse_r,
                "Browse…",
                BtnKind::Secondary,
                true,
            );

            let val_y = f.bottom + self.s(14);
            let dot = self.s(8);
            fill_solid(
                hdc,
                &mk_rect(pad, val_y + (self.s(20) - dot) / 2, dot, dot),
                validation_color(&self.wizard.validation),
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                self.wizard.validation.summary(),
                mk_rect(pad + self.s(16), val_y, cw - self.s(16), self.s(40)),
                DT_LEFT | DT_WORDBREAK,
            );

            let label_y = top + self.s(196);
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                "FOUND ON THIS PC",
                mk_rect(pad, label_y, cw, self.s(14)),
                DT_LEFT | DT_SINGLELINE,
            );
            let rows_top = label_y + self.s(22);
            if self.wizard.detected_candidates.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_SECONDARY,
                    "Setup didn't find a game on this PC. Use Browse… to pick the folder.",
                    mk_rect(pad, rows_top, cw, self.s(20)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                return;
            }
            let row_h = self.s(36);
            let step = self.s(42);
            let max_rows =
                (((bottom - self.s(10)) - rows_top + (step - row_h)) / step).max(1) as usize;
            let candidates = self.wizard.detected_candidates.clone();
            for (i, cand) in candidates.iter().take(max_rows).enumerate() {
                let id = ControlId::Candidate(i);
                let r = mk_rect(pad, rows_top + (i as i32) * step, cw, row_h);
                let selected = *cand == self.wizard.target_dir;
                let hovered = self.hovered == Some(id);
                let fill = if selected || hovered {
                    COL_BG_SURFACE_HOVER
                } else {
                    COL_BG_SURFACE
                };
                let border = if selected {
                    COL_ACCENT_BLUE
                } else if hovered {
                    COL_TEXT_MUTED
                } else {
                    COL_BORDER_SUBTLE
                };
                draw_flat_box(hdc, &r, fill, border);
                let cy = r.top + row_h / 2;
                paint_radio(
                    hdc,
                    self.dpi,
                    r.left + self.s(14),
                    cy,
                    selected,
                    COL_ACCENT_BLUE,
                    hovered,
                );
                let tag = self.candidate_tags.get(i).copied().unwrap_or("");
                let tag_w = measure_text(hdc, self.fonts.small, tag);
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_MUTED,
                    tag,
                    mk_rect(r.right - self.s(14) - tag_w, r.top, tag_w + 2, row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                let text_l = r.left + self.s(40);
                draw_text(
                    hdc,
                    self.fonts.mono,
                    if selected {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    &cand.to_string_lossy(),
                    mk_rect(text_l, r.top, r.right - self.s(28) - tag_w - text_l, row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_PATH_ELLIPSIS,
                );
                if self.is_focused(id) {
                    draw_frame(hdc, &inflate(&r, self.s(3)), COL_ACCENT_BLUE, 1);
                }
                self.hits.push(HitRegion { id, rect: r });
            }
        }
    }

    unsafe fn paint_progress(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        top: i32,
        bottom: i32,
    ) {
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        let pct = self.display_progress.round().clamp(0.0, 100.0) as i32;
        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                self.wizard.action.progress_heading(),
                mk_rect(pad, top + self.s(22), cw - self.s(90), self.s(32)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.section,
                COL_ACCENT_BLUE,
                &format!("{pct}%"),
                mk_rect(
                    w - pad - self.s(90),
                    top + self.s(22),
                    self.s(90),
                    self.s(32),
                ),
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                &self.wizard.status_headline,
                mk_rect(pad, top + self.s(56), cw, self.s(20)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            let bar = mk_rect(pad, top + self.s(92), cw, self.s(8));
            draw_flat_box(hdc, &bar, COL_BG_INSET, COL_BORDER);
            let fill_w = ((cw - 2) * pct) / 100;
            if fill_w > 0 {
                fill_solid(
                    hdc,
                    &mk_rect(bar.left + 1, bar.top + 1, fill_w, bar.bottom - bar.top - 2),
                    COL_ACCENT_BLUE,
                );
            }

            // What has happened so far: finished steps get a check, the current one a dot.
            let mut steps: Vec<&str> = Vec::new();
            for line in &self.wizard.log_lines {
                if steps.last() != Some(&line.as_str()) {
                    steps.push(line.as_str());
                }
            }
            let list_top = top + self.s(124);
            let row_h = self.s(28);
            let max_rows = ((bottom - self.s(10) - list_top) / row_h).max(1) as usize;
            let start = steps.len().saturating_sub(max_rows);
            let running = self.wizard.operation_running;
            for (i, line) in steps[start..].iter().enumerate() {
                let y = list_top + (i as i32) * row_h;
                let is_current = running && start + i + 1 == steps.len();
                let icon_r = mk_rect(pad, y, self.s(20), row_h);
                if is_current {
                    let d = self.s(8);
                    fill_solid(
                        hdc,
                        &mk_rect(
                            icon_r.left + (self.s(20) - d) / 2,
                            y + (row_h - d) / 2,
                            d,
                            d,
                        ),
                        COL_ACCENT_BLUE,
                    );
                } else {
                    draw_text(
                        hdc,
                        self.fonts.icon_small,
                        COL_STATUS_OK,
                        ICON_CHECK,
                        icon_r,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                draw_text(
                    hdc,
                    self.fonts.body,
                    if is_current {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    line,
                    mk_rect(pad + self.s(30), y, cw - self.s(30), row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }
    }

    unsafe fn paint_detail_rows(
        &self,
        hdc: *mut core::ffi::c_void,
        x: i32,
        y: i32,
        width: i32,
        rows: &[(&str, String, COLORREF)],
    ) {
        let row_h = self.s(30);
        let pad_v = self.s(8);
        let card = mk_rect(x, y, width, pad_v * 2 + row_h * rows.len() as i32);
        unsafe {
            draw_flat_box(hdc, &card, COL_BG_SURFACE, COL_BORDER);
            for (i, (label, value, col)) in rows.iter().enumerate() {
                let ry = y + pad_v + (i as i32) * row_h;
                if i > 0 {
                    draw_hline(
                        hdc,
                        x + self.s(16),
                        x + width - self.s(16),
                        ry,
                        COL_BORDER_SUBTLE,
                    );
                }
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_MUTED,
                    label,
                    mk_rect(x + self.s(16), ry, self.s(150), row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_text(
                    hdc,
                    self.fonts.body,
                    *col,
                    value,
                    mk_rect(x + self.s(170), ry, width - self.s(186), row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_PATH_ELLIPSIS,
                );
            }
        }
    }

    unsafe fn paint_complete(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        top: i32,
        bottom: i32,
    ) {
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        let text_x = pad + self.s(60);
        let text_w = w - pad - text_x;
        let icon_r = mk_rect(pad, top + self.s(24), self.s(44), self.s(44));
        let center = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
        let outcome = self.wizard.outcome.clone();
        unsafe {
            match outcome {
                Some(WizardOutcome::Installed {
                    version,
                    already_up_to_date,
                    ..
                }) => {
                    draw_text(
                        hdc,
                        self.fonts.icon_large,
                        COL_STATUS_OK,
                        ICON_COMPLETED,
                        icon_r,
                        center,
                    );
                    let title = if already_up_to_date {
                        "AmericasM is up to date"
                    } else {
                        match self.wizard.action {
                            WizardAction::Update => "AmericasM was updated",
                            WizardAction::Repair => "AmericasM was repaired",
                            _ => "AmericasM is installed",
                        }
                    };
                    let subtitle = if desktop_shortcut_exists(&self.wizard.target_dir) {
                        "Start it with Play, or with the Play AmericasM shortcut."
                    } else {
                        "Start it with Play."
                    };
                    self.paint_title(hdc, text_x, top, text_w, title, subtitle);
                    let rows = [
                        ("Version", version, COL_TEXT_PRIMARY),
                        (
                            "Game folder",
                            self.wizard.target_dir.to_string_lossy().into_owned(),
                            COL_TEXT_PRIMARY,
                        ),
                        ("Shortcuts", self.shortcut_summary.clone(), COL_TEXT_PRIMARY),
                        (
                            "Updates",
                            if self.wizard.options.auto_update_on_launch {
                                "Automatic, checked each time you play".to_owned()
                            } else {
                                "Manual, run Setup to update".to_owned()
                            },
                            COL_TEXT_PRIMARY,
                        ),
                        ("Singleplayer saves", "Untouched".to_owned(), COL_STATUS_OK),
                    ];
                    self.paint_detail_rows(hdc, pad, top + self.s(100), cw, &rows);
                }
                Some(WizardOutcome::Uninstalled {
                    removed_asi,
                    purged_data_mp,
                }) => {
                    draw_text(
                        hdc,
                        self.fonts.icon_large,
                        COL_STATUS_OK,
                        ICON_COMPLETED,
                        icon_r,
                        center,
                    );
                    self.paint_title(
                        hdc,
                        text_x,
                        top,
                        text_w,
                        "AmericasM was removed",
                        "Your game and singleplayer saves were not changed.",
                    );
                    let rows = [
                        (
                            "AmericasM files",
                            if removed_asi {
                                "Removed"
                            } else {
                                "Already gone"
                            }
                            .to_owned(),
                            COL_TEXT_PRIMARY,
                        ),
                        (
                            "Multiplayer settings",
                            if purged_data_mp {
                                "Deleted"
                            } else {
                                "Kept in the data-mp folder"
                            }
                            .to_owned(),
                            COL_TEXT_PRIMARY,
                        ),
                        ("Shortcuts", "Removed".to_owned(), COL_TEXT_PRIMARY),
                        ("Singleplayer saves", "Untouched".to_owned(), COL_STATUS_OK),
                    ];
                    self.paint_detail_rows(hdc, pad, top + self.s(100), cw, &rows);
                }
                Some(WizardOutcome::Failed { message }) => {
                    let fe = friendly_error(&message);
                    draw_text(
                        hdc,
                        self.fonts.icon_large,
                        COL_STATUS_DANGER,
                        ICON_ERROR,
                        icon_r,
                        center,
                    );
                    draw_text(
                        hdc,
                        self.fonts.title,
                        COL_TEXT_PRIMARY,
                        fe.title,
                        mk_rect(text_x, top + self.s(22), text_w, self.s(32)),
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_TEXT_SECONDARY,
                        fe.hint,
                        mk_rect(text_x, top + self.s(56), text_w, self.s(40)),
                        DT_LEFT | DT_WORDBREAK,
                    );

                    let box_top = top + self.s(112);
                    let box_h = (bottom - self.s(18) - box_top).min(self.s(200));
                    let details = mk_rect(pad, box_top, cw, box_h);
                    draw_flat_box(hdc, &details, COL_BG_INSET, COL_BORDER);
                    draw_text(
                        hdc,
                        self.fonts.micro,
                        COL_TEXT_MUTED,
                        "DETAILS",
                        mk_rect(
                            details.left + self.s(14),
                            details.top + self.s(12),
                            self.s(120),
                            self.s(14),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );
                    let copy_label = if self.details_copied {
                        "Copied"
                    } else {
                        "Copy details"
                    };
                    let bw = button_width(hdc, &self.fonts, copy_label, BtnKind::Ghost, self.dpi);
                    let copy_r = mk_rect(
                        details.right - self.s(8) - bw,
                        details.top + self.s(6),
                        bw,
                        self.s(28),
                    );
                    self.button(
                        hdc,
                        ControlId::BtnCopyDetails,
                        copy_r,
                        copy_label,
                        BtnKind::Ghost,
                        true,
                    );
                    draw_text(
                        hdc,
                        self.fonts.mono,
                        COL_TEXT_SECONDARY,
                        &message,
                        mk_rect(
                            details.left + self.s(14),
                            details.top + self.s(40),
                            cw - self.s(28),
                            box_h - self.s(50),
                        ),
                        DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                    );
                }
                None => {}
            }
        }
    }

    unsafe fn paint_footer(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        foot_top: i32,
        foot_h: i32,
    ) {
        let can = self.wizard.validation.can_proceed();
        let existing = matches!(self.wizard.mode, WizardMode::ExistingInstall { .. });
        let needs_attention = matches!(
            self.wizard.validation,
            FolderValidation::NeedsAttention { .. }
        );
        let mut manage_link = false;
        let (buttons, note): (Vec<(ControlId, &str, BtnKind, bool)>, &str) = match self.wizard.page
        {
            WizardPage::Welcome | WizardPage::Options => {
                let primary = if !can {
                    (
                        ControlId::BtnPrimary,
                        "Choose folder…",
                        BtnKind::Primary,
                        true,
                    )
                } else if existing {
                    let kind = if self.wizard.action.is_uninstall() {
                        BtnKind::Danger
                    } else {
                        BtnKind::Primary
                    };
                    (
                        ControlId::BtnPrimary,
                        self.wizard.action.primary_verb(),
                        kind,
                        true,
                    )
                } else if needs_attention {
                    (
                        ControlId::BtnPrimary,
                        "Install anyway",
                        BtnKind::Primary,
                        true,
                    )
                } else {
                    (ControlId::BtnPrimary, "Install", BtnKind::Primary, true)
                };
                if existing {
                    (
                        vec![
                            primary,
                            (ControlId::BtnPlay, "Play", BtnKind::Secondary, true),
                            (ControlId::BtnClose, "Close", BtnKind::Secondary, true),
                        ],
                        "",
                    )
                } else {
                    (
                        vec![
                            primary,
                            (ControlId::BtnClose, "Cancel", BtnKind::Secondary, true),
                        ],
                        "Takes about a minute. Needs an internet connection.",
                    )
                }
            }
            WizardPage::InstallFolder => (
                vec![
                    (
                        ControlId::BtnPrimary,
                        "Use this folder",
                        BtnKind::Primary,
                        can,
                    ),
                    (ControlId::BtnBack, "Back", BtnKind::Secondary, true),
                ],
                "",
            ),
            WizardPage::Progress => (
                vec![(ControlId::BtnPrimary, "Working…", BtnKind::Secondary, false)],
                "Please keep this window open.",
            ),
            WizardPage::Complete => match self.wizard.outcome {
                Some(WizardOutcome::Installed { .. }) => {
                    manage_link = true;
                    (
                        vec![
                            (ControlId::BtnPrimary, "Play now", BtnKind::Primary, true),
                            (
                                ControlId::BtnOpenHub,
                                "Server browser",
                                BtnKind::Secondary,
                                true,
                            ),
                            (ControlId::BtnClose, "Close", BtnKind::Secondary, true),
                        ],
                        "",
                    )
                }
                Some(WizardOutcome::Failed { .. }) => (
                    vec![
                        (ControlId::BtnPrimary, "Try again", BtnKind::Primary, can),
                        (
                            ControlId::BtnChangeFolder,
                            "Change folder",
                            BtnKind::Secondary,
                            true,
                        ),
                        (ControlId::BtnClose, "Close", BtnKind::Secondary, true),
                    ],
                    "Your singleplayer saves were not changed.",
                ),
                _ => (
                    vec![(ControlId::BtnPrimary, "Close", BtnKind::Primary, true)],
                    "",
                ),
            },
        };

        let btn_h = self.s(36);
        let by = foot_top + (foot_h - btn_h) / 2;
        let mut right = w - self.s(WIZARD_PAD);
        unsafe {
            for (id, label, kind, enabled) in &buttons {
                let bw = button_width(hdc, &self.fonts, label, *kind, self.dpi);
                let r = mk_rect(right - bw, by, bw, btn_h);
                self.button(hdc, *id, r, label, *kind, *enabled);
                right -= bw + self.s(10);
            }
            let pad = self.s(WIZARD_PAD);
            if manage_link {
                let label = "Repair or uninstall";
                let bw = button_width(hdc, &self.fonts, label, BtnKind::Ghost, self.dpi);
                self.button(
                    hdc,
                    ControlId::BtnManage,
                    mk_rect(pad - self.s(12), by, bw, btn_h),
                    label,
                    BtnKind::Ghost,
                    true,
                );
            } else if !note.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_MUTED,
                    note,
                    mk_rect(pad, foot_top, (right - pad).max(0), foot_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }
    }
}

/// Opens Setup: one click installs into the detected game folder; an existing install offers
/// Update, Repair and Uninstall.
pub fn run_setup_wizard(
    target: Option<PathBuf>,
    pubkey_override: Option<String>,
    force: bool,
) -> Result<()> {
    // A folder named with `--target` comes first, shown as it is even when no game is there,
    // so Setup never quietly works on another folder. Then Setup started from a game folder (or
    // its bin\) works on that folder, so a player with two installs manages the one they opened
    // Setup from. Otherwise: the remembered folder.
    let own_folder = std::env::current_exe()
        .ok()
        .and_then(|exe| program::own_install_folder(&exe));
    let remembered = default_saved_path_file()
        .as_deref()
        .and_then(load_saved_install_path);
    let detected = auto_detect_install_dirs();
    let wizard = WizardState::new(target.or(own_folder).or(remembered), detected);
    run_setup_wizard_with(wizard, pubkey_override, force)
}

/// Uninstall from Installed apps: Setup opens on `target_dir` with Uninstall chosen, so the
/// player sees what goes and confirms. A folder where AmericasM is no longer installed only
/// loses its Installed apps entry.
pub fn run_uninstall_wizard(target_dir: PathBuf) -> Result<()> {
    let installed = inspect_install(&target_dir, None)
        .map(|s| s.installed)
        .unwrap_or(false);
    if !installed {
        let _ = program::remove_registry_entries(&target_dir);
        remove_user_shortcuts(&target_dir);
        let leftovers = program::remove_program_files(&target_dir);
        let _ = program::remove_after_exit(&leftovers);
        show_info_box(
            "AmericasM",
            &format!(
                "AmericasM is not installed in {}.

It was removed from Installed apps.",
                target_dir.display()
            ),
        );
        return Ok(());
    }
    let mut wizard = WizardState::new(Some(target_dir), Vec::new());
    wizard.select_action(WizardAction::Uninstall);
    run_setup_wizard_with(wizard, None, false)
}

fn run_setup_wizard_with(
    wizard: WizardState,
    pubkey_override: Option<String>,
    force: bool,
) -> Result<()> {
    let (launch_target, open_hub_target) =
        run_wizard_window(wizard, pubkey_override.clone(), force)?;
    if let Some(target_dir) = open_hub_target {
        return run_quick_play_hub(Some(target_dir));
    }
    if let Some((target_dir, just_updated)) = launch_target {
        // Same path as the Play shortcut (visible progress and errors), without a second update
        // check right after Setup installed or updated.
        return run_launch_splash(Some(target_dir), pubkey_override, None, !just_updated);
    }
    Ok(())
}

fn run_wizard_window(
    wizard: WizardState,
    pubkey_override: Option<String>,
    force_install: bool,
) -> Result<(Option<(PathBuf, bool)>, Option<PathBuf>)> {
    let candidate_tags = wizard
        .detected_candidates
        .iter()
        .map(|p| {
            if inspect_install(p, None)
                .map(|s| s.installed)
                .unwrap_or(false)
            {
                "AmericasM installed"
            } else if americasm_installer::host::detect_host(p).is_some() {
                "Game found"
            } else {
                "Possible game"
            }
        })
        .collect();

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
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let (win_w, win_h) = outer_window_size(WIZARD_CLIENT_W, WIZARD_CLIENT_H, style, sys_dpi);
        let (x, y) = centered_origin(win_w, win_h);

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
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
            suppress_edit_change: false,
            launch_after_close: false,
            launch_just_updated: false,
            open_hub_after_close: false,
            candidate_tags,
            details_copied: false,
            shortcut_summary: String::new(),
        });
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM Setup");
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

        run_window_loop(hwnd, null_mut());

        let final_state = Box::from_raw(state_ptr);
        DeleteObject(final_state.edit_bg_brush);
        let launch_dir = final_state.launch_after_close.then(|| {
            (
                final_state.wizard.target_dir.clone(),
                final_state.launch_just_updated,
            )
        });
        let hub_dir = final_state
            .open_hub_after_close
            .then(|| final_state.wizard.target_dir.clone());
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
                    st.set_dpi(dpi);
                    fit_window_to_dpi(
                        hwnd,
                        WIZARD_CLIENT_W,
                        WIZARD_CLIENT_H,
                        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                        dpi,
                    );
                }
                let edit_cls = to_wide("EDIT");
                let init_text = to_wide_path(&st.wizard.target_dir);
                let hinst = GetModuleHandleW(null());
                st.suppress_edit_change = true;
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
                st.suppress_edit_change = false;
                if !st.edit_hwnd.is_null() {
                    SendMessageW(st.edit_hwnd, WM_SETFONT, st.fonts.mono as WPARAM, 1);
                    let cue = to_wide("Paste or type the folder path");
                    SendMessageW(st.edit_hwnd, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                }
                st.sync_edit();
                0
            }
            WM_DPICHANGED => {
                let dpi = (((wparam >> 16) & 0xFFFF) as u32).max(96);
                st.set_dpi(dpi);
                apply_suggested_rect(hwnd, lparam);
                st.sync_edit();
                st.invalidate();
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

                // Double-buffered paint: no flicker.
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
                if id == EDIT_PATH_ID && !st.edit_hwnd.is_null() && lparam as HWND == st.edit_hwnd {
                    match code {
                        EN_CHANGE if !st.suppress_edit_change => {
                            let txt = st.read_edit_text();
                            st.wizard.set_target_dir(PathBuf::from(txt.trim()));
                            st.invalidate();
                        }
                        EN_SETFOCUS => {
                            st.focus = Some(ControlId::EditPath);
                            st.invalidate();
                        }
                        EN_KILLFOCUS => st.invalidate(),
                        _ => {}
                    }
                }
                0
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_point(lparam);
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
                if (lparam & 0xFFFF) as u32 == HTCLIENT {
                    let cur_id = if st.hovered.is_some_and(ControlId::shows_hand) {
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
                let (x, y) = lparam_point(lparam);
                st.focus_visible = false;
                let hit = st.hit_test(x, y);
                if hit != Some(ControlId::EditPath) {
                    SetFocus(hwnd);
                }
                if hit.is_some() {
                    SetCapture(hwnd);
                    st.pressed = hit;
                }
                st.invalidate();
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_point(lparam);
                let pressed = st.pressed.take();
                ReleaseCapture();
                if let Some(pid) = pressed {
                    if st.hit_test(x, y) == Some(pid) {
                        st.focus = Some(pid);
                        st.handle_click(pid);
                    } else {
                        st.invalidate();
                    }
                }
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                match vk {
                    VK_TAB => {
                        st.move_focus(GetKeyState(i32::from(VK_SHIFT)) < 0);
                        0
                    }
                    VK_RETURN => {
                        match st.focus {
                            Some(id) if st.focus_visible && id != ControlId::EditPath => {
                                st.handle_click(id);
                            }
                            _ => st.primary_action(),
                        }
                        0
                    }
                    VK_SPACE => {
                        if let Some(id) = st.focus
                            && st.focus_visible
                            && id != ControlId::EditPath
                        {
                            st.handle_click(id);
                        }
                        0
                    }
                    VK_ESCAPE => {
                        st.escape();
                        0
                    }
                    _ => DefWindowProcW(hwnd, msg, wparam, lparam),
                }
            }
            WM_CHAR => 0,
            WM_TIMER => {
                if wparam == TIMER_SMOOTH_PROGRESS && st.wizard.operation_running {
                    let target = st.wizard.progress_pct as f32;
                    if (target - st.display_progress).abs() > 0.4 {
                        st.display_progress += (target - st.display_progress) * 0.2;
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
                        KillTimer(hwnd, TIMER_SMOOTH_PROGRESS);
                        st.display_progress = 100.0;
                        st.wizard.finish(outcome);
                        st.shortcut_summary = shortcut_summary(&st.wizard.target_dir);
                        st.after_page_change();
                    }
                }
                0
            }
            WM_CLOSE => {
                st.close();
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
// Launcher splash: update check, then a silent game start with visible progress and errors
// -----------------------------------------------------------------------------

/// Follows `game` until its first frame: sends its start step every time it changes, then
/// `Launched` (the game is open, or there is no word from it to wait for) or `GameClosed` (it
/// exited first).
fn watch_game_start(mut game: LaunchedGame, send: &dyn Fn(SplashWorkerEvent)) {
    use launch_watch::{BootStep, NO_REPORT_GIVE_UP, WATCH_LIMIT};
    use std::time::{Duration, Instant};

    let begun = Instant::now();
    let mut step = BootStep::Starting;
    let mut step_since = begun;
    let mut shown: Option<(BootStep, Option<&'static str>)> = None;
    let read_step = |game: &LaunchedGame| {
        game.data_dir
            .as_deref()
            .and_then(|dir| launch_watch::read_boot_step(dir, game.started))
    };
    loop {
        if let Some(now) = read_step(&game)
            && now > step
        {
            step = now;
            step_since = Instant::now();
        }
        if step == BootStep::Open {
            send(SplashWorkerEvent::Watching(
                BootStep::Open.percent(),
                launch_watch::describe(BootStep::Open, Duration::ZERO).0,
                None,
            ));
            thread::sleep(Duration::from_millis(700));
            send(SplashWorkerEvent::Launched);
            return;
        }
        match game.child.try_wait() {
            Ok(Some(status)) => {
                // The last report can land just before the exit.
                if read_step(&game) == Some(BootStep::Open) {
                    send(SplashWorkerEvent::Launched);
                    return;
                }
                let tail = launch_watch::log_tail(&game.log_file, 12);
                send(SplashWorkerEvent::GameClosed(launch_watch::exit_report(
                    step,
                    status.code(),
                    &tail,
                )));
                return;
            }
            Ok(None) => {}
            Err(_) => {
                send(SplashWorkerEvent::Launched);
                return;
            }
        }
        let elapsed = begun.elapsed();
        if (step == BootStep::Starting && elapsed >= NO_REPORT_GIVE_UP) || elapsed >= WATCH_LIMIT {
            send(SplashWorkerEvent::Launched);
            return;
        }
        let (text, note) = launch_watch::describe(step, step_since.elapsed());
        if shown != Some((step, note)) {
            send(SplashWorkerEvent::Watching(step.percent(), text, note));
            shown = Some((step, note));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

const SPLASH_CLIENT_W: i32 = 500;
const SPLASH_CLIENT_H: i32 = 204;

enum SplashWorkerEvent {
    Progress(u8, String),
    /// The game runs: its start step in words, and a note on why it can take a while.
    Watching(u8, String, Option<&'static str>),
    Launched,
    Failed(String),
    /// The game exited before its first frame ([`launch_watch::exit_report`]).
    GameClosed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SplashControl {
    Retry,
    OpenSetup,
    Close,
    CopyDetails,
}

struct SplashState {
    hwnd: HWND,
    icon: HICON,
    dpi: u32,
    fonts: FontSet,
    target_dir: PathBuf,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
    check_updates: bool,
    target_pct: u8,
    display_pct: f32,
    status: String,
    /// Shown under the bar while the game starts slowly.
    note: Option<&'static str>,
    /// The game runs and the window follows its start.
    watching: bool,
    /// A game Quick Play already started: the window only follows it.
    pending_watch: Option<LaunchedGame>,
    error_message: Option<String>,
    /// The error is a game that closed while starting.
    game_closed: bool,
    details_copied: bool,
    hits: Vec<(SplashControl, RECT)>,
    hovered: Option<SplashControl>,
    pressed: Option<SplashControl>,
    focus: Option<SplashControl>,
    focus_visible: bool,
    tracking_mouse: bool,
}

impl SplashState {
    fn s(&self, px: i32) -> i32 {
        scale(px, self.dpi)
    }

    fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<SplashControl> {
        self.hits
            .iter()
            .rev()
            .find(|(_, r)| pt_in_rect(r, x, y))
            .map(|(id, _)| *id)
    }

    fn set_dpi(&mut self, dpi: u32) {
        if dpi != self.dpi {
            self.dpi = dpi;
            self.fonts = FontSet::create(dpi);
        }
    }

    /// Checks for updates (when enabled, or installs when nothing is installed yet), then starts
    /// the game. Also used by "Try again".
    fn start_worker(&mut self) {
        self.error_message = None;
        self.game_closed = false;
        self.note = None;
        self.watching = false;
        self.details_copied = false;
        self.hits.clear();
        self.hovered = None;
        self.pressed = None;
        self.focus = None;
        self.target_pct = 6;
        self.display_pct = 2.0;
        self.status = "Getting ready...".to_owned();
        self.invalidate();

        let hwnd_raw = self.hwnd as usize;
        let target_dir = self.target_dir.clone();
        let pubkey_override = self.pubkey_override.clone();
        let connect_target = self.connect_target.clone();
        let check_updates = self.check_updates;
        let pending_watch = self.pending_watch.take();
        thread::spawn(move || {
            let send = |ev: SplashWorkerEvent| {
                let boxed = Box::into_raw(Box::new(ev));
                unsafe {
                    if PostMessageW(hwnd_raw as HWND, WM_APP_WORKER_EVENT, 0, boxed as LPARAM) == 0
                    {
                        drop(Box::from_raw(boxed));
                    }
                }
            };

            if let Some(game) = pending_watch {
                watch_game_start(game, &send);
                return;
            }

            let _ = cleanup_stale_old_files(&target_dir);
            let cfg = read_launcher_config(&target_dir).unwrap_or_default();
            let installed = inspect_install(&target_dir, None)
                .map(|s| s.installed)
                .unwrap_or(false);
            let mut updated = false;
            if !installed || (check_updates && cfg.auto_update_on_launch) {
                send(SplashWorkerEvent::Progress(
                    12,
                    if installed {
                        "Checking for updates..."
                    } else {
                        "Downloading AmericasM..."
                    }
                    .to_owned(),
                ));
                let res = resolve_release_pubkey(pubkey_override.as_deref())
                    .map_err(|e| (false, format!("Invalid Ed25519 release public key: {e}")))
                    .and_then(|pubkey| {
                        perform_signed_github_update_with_progress(
                            &target_dir,
                            &pubkey,
                            None,
                            !installed,
                            |pct, msg| {
                                let mapped = 12 + ((u16::from(pct) * 70) / 100) as u8;
                                send(SplashWorkerEvent::Progress(mapped, msg.to_owned()));
                            },
                        )
                        .map(|report| report.is_some())
                        .map_err(|e| {
                            let applying =
                                matches!(e, americasm_installer::InstallerError::UpdateApply(_));
                            (applying, e.to_string())
                        })
                    });
                updated = matches!(res, Ok(true));
                if let Err((applying, err)) = res {
                    if installed && !applying {
                        // Offline or the download server is down: nothing was changed, and the
                        // installed version is checked again before it starts.
                        send(SplashWorkerEvent::Progress(
                            84,
                            "Couldn't check for updates. Starting your installed version..."
                                .to_owned(),
                        ));
                    } else if installed {
                        // The download was fine but installing it failed. The update undoes
                        // itself; the check before the start shows whether the installed
                        // version is whole again.
                        send(SplashWorkerEvent::Progress(
                            84,
                            "The update could not be installed. Checking your installed version..."
                                .to_owned(),
                        ));
                    } else {
                        send(SplashWorkerEvent::Failed(err));
                        return;
                    }
                }
            }

            // The first start of a new version (an older updater may have installed it) moves
            // the folder to AmericasM.exe and removes files of earlier versions; an update also
            // refreshes the record of installed files and the Installed apps entry.
            let tidy = program::tidy_install(&target_dir, updated);
            if (tidy.program_exe_created || updated)
                && let Some(exe) = &tidy.program_exe
            {
                program::register_program(&target_dir, exe);
            }
            if tidy.program_exe_created {
                let _ = refresh_own_shortcuts(&target_dir);
            }

            send(SplashWorkerEvent::Progress(
                90,
                "Starting the game...".to_owned(),
            ));
            match spawn_game_silent_with_server(&target_dir, connect_target.as_ref()) {
                Ok(game) => watch_game_start(game, &send),
                Err(err) if err.downcast_ref::<GameAlreadyRunning>().is_some() => {
                    send(SplashWorkerEvent::Progress(
                        100,
                        "The game is already running. Switching to it...".to_owned(),
                    ));
                    thread::sleep(std::time::Duration::from_millis(1200));
                    send(SplashWorkerEvent::Launched);
                }
                Err(err) => {
                    send(SplashWorkerEvent::Failed(format!("{err:#}")));
                }
            }
        });
    }

    fn click(&mut self, id: SplashControl) {
        match id {
            SplashControl::Retry => self.start_worker(),
            SplashControl::OpenSetup => {
                if open_setup_window() {
                    unsafe { DestroyWindow(self.hwnd) };
                }
            }
            SplashControl::Close => unsafe {
                DestroyWindow(self.hwnd);
            },
            SplashControl::CopyDetails => {
                if let Some(err) = &self.error_message {
                    let text = format!(
                        "AmericasM {}\nFolder: {}\n{}",
                        env!("CARGO_PKG_VERSION"),
                        self.target_dir.display(),
                        err
                    );
                    self.details_copied = copy_text_to_clipboard(self.hwnd, &text);
                    self.invalidate();
                }
            }
        }
    }

    fn move_focus(&mut self, backwards: bool) {
        let order: Vec<SplashControl> = self.hits.iter().map(|(id, _)| *id).collect();
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match self.focus.and_then(|f| order.iter().position(|x| *x == f)) {
            Some(i) if backwards => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if backwards => n - 1,
            None => 0,
        };
        self.focus = Some(order[next]);
        self.focus_visible = true;
        self.invalidate();
    }

    unsafe fn button(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: SplashControl,
        r: RECT,
        label: &str,
        kind: BtnKind,
    ) {
        let st = BtnState {
            hovered: self.hovered == Some(id),
            pressed: self.pressed == Some(id),
            focused: self.focus_visible && self.focus == Some(id),
            disabled: false,
        };
        unsafe { paint_button(hdc, &self.fonts, self.dpi, &r, label, kind, st) };
        self.hits.push((id, r));
    }

    unsafe fn paint(&mut self, hdc: *mut core::ffi::c_void, w: i32, h: i32) {
        self.hits.clear();
        let pad = self.s(24);
        let failed = self.error_message.is_some();
        unsafe {
            draw_flat_box(hdc, &mk_rect(0, 0, w, h), COL_BG_TOPBAR, COL_BORDER);
            fill_solid(
                hdc,
                &mk_rect(1, 1, w - 2, self.s(3)),
                if failed {
                    COL_STATUS_DANGER
                } else {
                    COL_ACCENT_PLAY
                },
            );
            // Keep the full width for recovery actions and multi-line notices.
            let w = if !failed && self.note.is_none() && !self.watching {
                let edge = w - self.s(172);
                if cover::draw(hdc, mk_rect(edge, 1, w - edge - 1, h - 2)) {
                    edge
                } else {
                    w
                }
            } else {
                w
            };
            draw_brand_mark(hdc, self.icon, pad, self.s(24), self.s(32));
            let text_x = pad + self.s(44);
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                "AmericasM",
                mk_rect(text_x, self.s(18), w - text_x - pad, self.s(28)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let subtitle = match &self.connect_target {
                Some(t) => format!("Joining {}", t.to_server_addr()),
                None => "Starting multiplayer".to_owned(),
            };
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_SECONDARY,
                &subtitle,
                mk_rect(text_x, self.s(44), w - text_x - pad, self.s(18)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            if let Some(err) = self.error_message.clone() {
                let fe = if self.game_closed {
                    FriendlyError {
                        title: "The game closed while starting",
                        hint: "It closed before its window opened. Try again. If it keeps happening, press Copy details and share the text when you ask for help.",
                    }
                } else {
                    friendly_error(&err)
                };
                draw_text(
                    hdc,
                    self.fonts.body_bold,
                    COL_STATUS_DANGER,
                    fe.title,
                    mk_rect(pad, self.s(80), w - pad * 2, self.s(22)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_SECONDARY,
                    fe.hint,
                    mk_rect(pad, self.s(104), w - pad * 2, self.s(34)),
                    DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                );
                let btn_h = self.s(32);
                let by = h - self.s(20) - btn_h;
                let mut right = w - pad;
                for (id, label, kind) in [
                    (SplashControl::Retry, "Try again", BtnKind::Primary),
                    (SplashControl::OpenSetup, "Open Setup", BtnKind::Secondary),
                    (SplashControl::Close, "Close", BtnKind::Secondary),
                ] {
                    let bw = button_width(hdc, &self.fonts, label, kind, self.dpi);
                    self.button(hdc, id, mk_rect(right - bw, by, bw, btn_h), label, kind);
                    right -= bw + self.s(10);
                }
                let copy_label = if self.details_copied {
                    "Copied"
                } else {
                    "Copy details"
                };
                let bw = button_width(hdc, &self.fonts, copy_label, BtnKind::Ghost, self.dpi);
                self.button(
                    hdc,
                    SplashControl::CopyDetails,
                    mk_rect(pad - self.s(12), by, bw, btn_h),
                    copy_label,
                    BtnKind::Ghost,
                );
            } else {
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_SECONDARY,
                    &self.status,
                    mk_rect(pad, self.s(94), w - pad * 2, self.s(22)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                let bar = mk_rect(pad, self.s(126), w - pad * 2, self.s(6));
                draw_flat_box(hdc, &bar, COL_BG_INSET, COL_BORDER);
                let pct = self.display_pct.round().clamp(0.0, 100.0) as i32;
                let fill_w = ((bar.right - bar.left - 2) * pct) / 100;
                if fill_w > 0 {
                    fill_solid(
                        hdc,
                        &mk_rect(bar.left + 1, bar.top + 1, fill_w, bar.bottom - bar.top - 2),
                        COL_ACCENT_PLAY,
                    );
                }
                // While the game starts, Close leaves it running and closes this window.
                let mut note_right = w - pad;
                if self.watching {
                    let btn_h = self.s(32);
                    let bw = button_width(hdc, &self.fonts, "Close", BtnKind::Ghost, self.dpi);
                    let r = mk_rect(w - pad - bw + self.s(12), h - self.s(16) - btn_h, bw, btn_h);
                    self.button(hdc, SplashControl::Close, r, "Close", BtnKind::Ghost);
                    note_right = r.left - self.s(8);
                }
                if let Some(note) = self.note {
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_SECONDARY,
                        note,
                        mk_rect(pad, self.s(144), (note_right - pad).max(0), self.s(36)),
                        DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                    );
                }
            }
        }
    }
}

/// Play shortcut: checks for signed updates (when enabled), then starts the game with
/// multiplayer settings kept apart from singleplayer, showing progress and any error.
pub fn run_silent_launcher_splash(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
) -> Result<()> {
    run_launch_splash(target_override, pubkey_override, None, true)
}

/// Same as [`run_silent_launcher_splash`], joining the validated `americasm://connect/` server.
pub fn run_silent_launcher_splash_with_server(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
) -> Result<()> {
    run_launch_splash(target_override, pubkey_override, connect_target, true)
}

fn run_launch_splash(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
    check_updates: bool,
) -> Result<()> {
    run_splash_window(
        target_override,
        pubkey_override,
        connect_target,
        check_updates,
        None,
    )
}

/// Follows a game that Quick Play started until its first frame, in the launcher window.
fn run_game_watch_splash(
    target_dir: PathBuf,
    connect_target: Option<ConnectTarget>,
    game: LaunchedGame,
) -> Result<()> {
    run_splash_window(Some(target_dir), None, connect_target, false, Some(game))
}

fn run_splash_window(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
    check_updates: bool,
    pending_watch: Option<LaunchedGame>,
) -> Result<()> {
    set_launch_pubkey_override(pubkey_override.as_deref());
    // A second Play (a double-click on the shortcut) shows the launcher that is already open
    // instead of starting the game twice.
    let class = to_wide("AmericasMLaunchSplashWnd");
    let open =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(class.as_ptr(), null()) };
    if !open.is_null() && pending_watch.is_none() {
        bring_to_front(open);
        return Ok(());
    }
    // No game folder to start: Setup finds the game or installs AmericasM, instead of a launcher
    // that closes without a word.
    let target_dir = match resolve_launch_target(target_override) {
        Ok(dir) => dir,
        Err(err) => {
            if open_setup_window() {
                return Ok(());
            }
            return Err(err);
        }
    };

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
        let (win_w, win_h) = outer_window_size(SPLASH_CLIENT_W, SPLASH_CLIENT_H, WS_POPUP, sys_dpi);
        let (x, y) = centered_origin(win_w, win_h);

        let state = Box::new(SplashState {
            hwnd: null_mut(),
            icon: load_app_icon(hinstance, scale(32, sys_dpi)),
            dpi: sys_dpi,
            fonts: FontSet::create(sys_dpi),
            target_dir,
            pubkey_override,
            connect_target,
            check_updates,
            target_pct: 6,
            display_pct: 2.0,
            status: "Getting ready...".to_owned(),
            note: None,
            watching: false,
            pending_watch,
            error_message: None,
            game_closed: false,
            details_copied: false,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
        });
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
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
            anyhow::bail!("failed to create AmericasM launcher window");
        }
        if !icon_big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1, icon_big as LPARAM);
        }
        if !icon_small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0, icon_small as LPARAM);
        }
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, TIMER_SMOOTH_PROGRESS, 30, None);
        (*state_ptr).start_worker();

        run_window_loop(hwnd, null_mut());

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
    anyhow::bail!("could not find the game folder: open AmericasM Setup to install or pick it")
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
                let ptr = (*cs).lpCreateParams as *mut SplashState;
                if !ptr.is_null() {
                    (*ptr).hwnd = hwnd;
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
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
                    st.set_dpi(dpi);
                    fit_window_to_dpi(hwnd, SPLASH_CLIENT_W, SPLASH_CLIENT_H, WS_POPUP, dpi);
                }
                0
            }
            WM_DPICHANGED => {
                st.set_dpi((((wparam >> 16) & 0xFFFF) as u32).max(96));
                apply_suggested_rect(hwnd, lparam);
                st.invalidate();
                0
            }
            WM_NCHITTEST => {
                // The window has no title bar: drag it from anywhere that isn't a button.
                let hit = DefWindowProcW(hwnd, msg, wparam, lparam);
                if hit == HTCLIENT as LRESULT {
                    let (sx, sy) = lparam_point(lparam);
                    let mut pt = POINT { x: sx, y: sy };
                    ScreenToClient(hwnd, &raw mut pt);
                    if st.hit_test(pt.x, pt.y).is_none() {
                        return HTCAPTION as LRESULT;
                    }
                }
                hit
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
                st.paint(mem_dc, w, h);
                BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(mem_bmp);
                DeleteDC(mem_dc);
                EndPaint(hwnd, &ps);
                0
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_point(lparam);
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
                if (lparam & 0xFFFF) as u32 == HTCLIENT && st.hovered.is_some() {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_point(lparam);
                st.focus_visible = false;
                st.pressed = st.hit_test(x, y);
                if st.pressed.is_some() {
                    SetCapture(hwnd);
                    st.invalidate();
                }
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_point(lparam);
                let pressed = st.pressed.take();
                ReleaseCapture();
                if let Some(id) = pressed {
                    if st.hit_test(x, y) == Some(id) {
                        st.click(id);
                    } else {
                        st.invalidate();
                    }
                }
                0
            }
            WM_KEYDOWN => {
                if st.error_message.is_none() && st.watching && wparam as u16 == VK_ESCAPE {
                    DestroyWindow(hwnd);
                } else if st.error_message.is_some() {
                    match wparam as u16 {
                        VK_ESCAPE => {
                            DestroyWindow(hwnd);
                        }
                        VK_RETURN => match st.focus {
                            Some(id) if st.focus_visible => st.click(id),
                            _ => st.click(SplashControl::Retry),
                        },
                        VK_SPACE => {
                            if let Some(id) = st.focus
                                && st.focus_visible
                            {
                                st.click(id);
                            }
                        }
                        VK_TAB => st.move_focus(GetKeyState(i32::from(VK_SHIFT)) < 0),
                        _ => {}
                    }
                }
                0
            }
            WM_TIMER => {
                if wparam == TIMER_SMOOTH_PROGRESS && st.error_message.is_none() {
                    let target = f32::from(st.target_pct);
                    if (target - st.display_pct).abs() > 0.4 {
                        st.display_pct += (target - st.display_pct) * 0.2;
                        st.invalidate();
                    }
                }
                0
            }
            WM_APP_WORKER_EVENT => {
                let ev = Box::from_raw(lparam as *mut SplashWorkerEvent);
                match *ev {
                    SplashWorkerEvent::Progress(pct, text) => {
                        st.target_pct = pct;
                        st.status = text;
                        st.invalidate();
                    }
                    SplashWorkerEvent::Watching(pct, text, note) => {
                        st.watching = true;
                        st.target_pct = pct;
                        st.status = text;
                        st.note = note;
                        st.invalidate();
                    }
                    SplashWorkerEvent::Launched => {
                        DestroyWindow(hwnd);
                    }
                    SplashWorkerEvent::Failed(err) => {
                        st.watching = false;
                        st.error_message = Some(err);
                        st.invalidate();
                    }
                    SplashWorkerEvent::GameClosed(report) => {
                        st.watching = false;
                        st.game_closed = true;
                        st.error_message = Some(report);
                        st.invalidate();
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
// Quick Play: Internet, LAN, favorites, recent servers and direct connect
// -----------------------------------------------------------------------------

const WM_APP_HUB_PING: u32 = WM_APP + 2;
const EDIT_HUB_SEARCH_ID: i32 = 2001;
const EDIT_HUB_DIRECT_ID: i32 = 2002;
const HUB_CLIENT_W: i32 = 720;
const HUB_CLIENT_H: i32 = 548;
const HUB_HEADER_H: i32 = 64;
const HUB_FOOTER_H: i32 = 68;
const HUB_PAD: i32 = 24;
const HUB_ROW_H: i32 = 44;
const HUB_VISIBLE_ROWS: usize = 5;
const HUB_CHECKING_STATUS: &str = "Checking servers...";
const HUB_NO_INSTALL_STATUS: &str = "AmericasM isn't installed yet. Run AmericasM Setup first.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HubControlId {
    TabAll,
    TabInternet,
    TabLan,
    TabFavorites,
    TabRecents,
    BtnRefreshPing,
    RowSelect(usize),
    RowFavToggle(usize),
    CheckSeriesS,
    BtnConnectNow,
    BtnLaunchBrowser,
    BtnExportCrash,
    BtnBackupId,
    BtnRestoreId,
    EditSearch,
    EditDirect,
}

impl HubControlId {
    fn shows_hand(self) -> bool {
        !matches!(self, Self::EditSearch | Self::EditDirect)
    }

    fn is_edit(self) -> bool {
        matches!(self, Self::EditSearch | Self::EditDirect)
    }

    fn in_tab_order(self) -> bool {
        !matches!(self, Self::RowSelect(_) | Self::RowFavToggle(_))
    }
}

#[derive(Clone, Copy)]
struct HubHitRegion {
    id: HubControlId,
    rect: RECT,
}

struct HubLayout {
    tabs_y: i32,
    search: RECT,
    list: RECT,
    addr_label_y: i32,
    addr: RECT,
    series: RECT,
    status: RECT,
    footer_top: i32,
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
    focus: Option<HubControlId>,
    focus_visible: bool,
    tracking_mouse: bool,
    suppress_edit_change: bool,
    scroll: usize,
    updates: Option<std::sync::mpsc::Receiver<Update>>,
    tab_counts: [usize; 5],
    /// The game Quick Play started, followed in the launcher window once Quick Play closes.
    launched: Option<(LaunchedGame, Option<ConnectTarget>)>,
}

impl HubWindowState {
    fn s(&self, px: i32) -> i32 {
        scale(px, self.dpi)
    }

    fn client_size(&self) -> (i32, i32) {
        let mut rc = mk_rect(0, 0, 0, 0);
        unsafe {
            GetClientRect(self.hwnd, &raw mut rc);
        }
        (rc.right - rc.left, rc.bottom - rc.top)
    }

    fn layout(&self, w: i32, h: i32) -> HubLayout {
        let pad = self.s(HUB_PAD);
        let tabs_y = self.s(HUB_HEADER_H) + self.s(16);
        let search_w = self.s(188);
        let search = mk_rect(w - pad - search_w, tabs_y, search_w, self.s(34));
        let list_top = tabs_y + self.s(34) + self.s(28);
        let list = mk_rect(
            pad,
            list_top,
            w - pad * 2,
            self.s(HUB_ROW_H) * HUB_VISIBLE_ROWS as i32 + 2,
        );
        let addr_label_y = list.bottom + self.s(12);
        let series_w = self.s(170);
        let addr = mk_rect(
            pad,
            addr_label_y + self.s(20),
            w - pad * 2 - series_w - self.s(12),
            self.s(36),
        );
        let series = mk_rect(
            addr.right + self.s(12),
            addr.top,
            series_w,
            addr.bottom - addr.top,
        );
        let status = mk_rect(pad, addr.bottom + self.s(10), w - pad * 2, self.s(34));
        HubLayout {
            tabs_y,
            search,
            list,
            addr_label_y,
            addr,
            series,
            status,
            footer_top: h - self.s(HUB_FOOTER_H),
        }
    }

    fn layout_edits(&self) {
        if self.hwnd.is_null() {
            return;
        }
        let (w, h) = self.client_size();
        let l = self.layout(w, h);
        let eh = self.s(20);
        unsafe {
            if !self.search_edit.is_null() {
                let x = l.search.left + self.s(34);
                MoveWindow(
                    self.search_edit,
                    x,
                    l.search.top + (l.search.bottom - l.search.top - eh) / 2,
                    l.search.right - self.s(10) - x,
                    eh,
                    1,
                );
            }
            if !self.direct_edit.is_null() {
                let x = l.addr.left + self.s(12);
                MoveWindow(
                    self.direct_edit,
                    x,
                    l.addr.top + (l.addr.bottom - l.addr.top - eh) / 2,
                    l.addr.right - self.s(10) - x,
                    eh,
                    1,
                );
            }
        }
    }

    fn set_dpi(&mut self, dpi: u32) {
        if dpi == self.dpi {
            return;
        }
        self.dpi = dpi;
        let old = std::mem::replace(&mut self.fonts, FontSet::create(dpi));
        unsafe {
            if !self.search_edit.is_null() {
                SendMessageW(self.search_edit, WM_SETFONT, self.fonts.body as WPARAM, 1);
            }
            if !self.direct_edit.is_null() {
                SendMessageW(self.direct_edit, WM_SETFONT, self.fonts.mono as WPARAM, 1);
            }
        }
        drop(old);
    }

    fn refresh_filtered(&mut self) {
        let next = filter_hub_servers(&self.all_entries, &self.search_query, self.tab);
        // Keep a press through ordinary status changes, but never activate a different row.
        fn endpoint(entry: &HubServerEntry) -> &str {
            &entry.endpoint
        }
        if !self
            .filtered_entries
            .iter()
            .map(endpoint)
            .eq(next.iter().map(endpoint))
        {
            self.hits.retain(|hit| hit.id.in_tab_order());
            if matches!(
                self.pressed,
                Some(HubControlId::RowSelect(_) | HubControlId::RowFavToggle(_))
            ) {
                self.pressed = None;
            }
        }
        self.filtered_entries = next;
        self.tab_counts = [self.all_entries.len(), 0, 0, 0, 0];
        for row in &self.all_entries {
            self.tab_counts[1] += usize::from(row.listed);
            self.tab_counts[2] += usize::from(row.lan);
            self.tab_counts[3] += usize::from(row.favorite);
            self.tab_counts[4] += usize::from(row.last_connected_unix != 0);
        }
        let max_scroll = self.filtered_entries.len().saturating_sub(HUB_VISIBLE_ROWS);
        self.scroll = self.scroll.min(max_scroll);
    }

    fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn set_status(&mut self, text: impl Into<String>, is_error: bool) {
        self.status_line = text.into();
        self.status_is_error = is_error;
        self.invalidate();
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

    fn refresh_servers(&mut self) {
        if self.updates.is_some() || self.hwnd.is_null() {
            return;
        }
        let window = self.hwnd as usize;
        let result = refresh::start(self.all_entries.clone(), move || unsafe {
            // The message carries no pointer. Only this window's channel owns results.
            PostMessageW(window as HWND, WM_APP_HUB_PING, 0, 0);
        });
        match result {
            Ok(receiver) => {
                self.updates = Some(receiver);
                if self.target_dir.is_some() {
                    self.set_status(HUB_CHECKING_STATUS, false);
                }
            }
            Err(_) => self.set_status(
                "Could not start discovery. Direct Connect is available.",
                true,
            ),
        }
    }

    fn apply_updates(&mut self) {
        let Some(rx) = &self.updates else { return };
        let mut changed = false;
        let mut finished = false;
        let mut issue = None;
        for update in rx.try_iter() {
            match &update {
                Update::Discovered {
                    directory_failed,
                    lan_failed,
                    ..
                } => {
                    issue = match (*directory_failed, *lan_failed) {
                        (true, true) => {
                            Some("Discovery unavailable. Use saved servers or Direct Connect.")
                        }
                        (true, false) => {
                            Some("Internet list unavailable. LAN and Direct Connect still work.")
                        }
                        (false, true) => Some(
                            "LAN discovery unavailable. Use the Internet list or Direct Connect.",
                        ),
                        _ => None,
                    };
                }
                Update::Finished => finished = true,
                Update::Status(_) => {}
            }
            update.apply(&mut self.all_entries);
            changed = true;
        }
        if !changed {
            return;
        }
        if finished {
            self.updates = None;
        }
        if self.status_line == HUB_CHECKING_STATUS {
            if let Some(message) = issue {
                self.set_status(message, true);
            } else if finished {
                self.set_status("Server list refreshed. Pick a server to connect.", false);
            }
        }
        self.refresh_filtered();
        self.invalidate();
    }

    fn toggle_favorite(&mut self, idx: usize) {
        let Some(entry) = self.filtered_entries.get(idx).cloned() else {
            return;
        };
        let new_fav = !entry.favorite;
        let Some(ks_path) = &self.known_servers_path else {
            self.set_status(
                "No multiplayer profile is available to save favorites.",
                true,
            );
            return;
        };
        if let Err(err) =
                set_hub_server_favorite(ks_path, &entry.endpoint, new_fav, Some(&entry.name))
        {
            self.set_status(format!("Couldn't save your favorite: {err}"), true);
            return;
        }
        for e in &mut self.all_entries {
            if e.endpoint.eq_ignore_ascii_case(&entry.endpoint) {
                e.favorite = new_fav;
                e.saved = true;
            }
        }
        self.refresh_filtered();
        let text = if new_fav {
            format!("Added {} to favorites.", entry.display_name())
        } else {
            format!("Removed {} from favorites.", entry.display_name())
        };
        self.set_status(text, false);
    }

    fn selected_index(&self) -> Option<usize> {
        let sel = self.selected_endpoint.as_deref()?;
        self.filtered_entries
            .iter()
            .position(|e| e.endpoint.eq_ignore_ascii_case(sel))
    }

    fn ensure_visible(&mut self, idx: usize) {
        if idx < self.scroll {
            self.scroll = idx;
        } else if idx >= self.scroll + HUB_VISIBLE_ROWS {
            self.scroll = idx + 1 - HUB_VISIBLE_ROWS;
        }
    }

    fn select_row(&mut self, idx: usize) {
        let Some(entry) = self.filtered_entries.get(idx).cloned() else {
            return;
        };
        self.selected_endpoint = Some(entry.endpoint.clone());
        self.set_direct_text(&entry.endpoint);
        self.ensure_visible(idx);
        self.set_status(
            format!("Press Connect to join {}.", entry.display_name()),
            false,
        );
    }

    fn move_selection(&mut self, delta: i32) {
        if self.filtered_entries.is_empty() {
            return;
        }
        let last = self.filtered_entries.len() as i32 - 1;
        let next = match self.selected_index() {
            Some(i) => (i as i32 + delta).clamp(0, last),
            None => 0,
        };
        self.select_row(next as usize);
    }

    fn scroll_by(&mut self, rows: i32) {
        let max = self.filtered_entries.len().saturating_sub(HUB_VISIBLE_ROWS) as i32;
        let next = (self.scroll as i32 + rows).clamp(0, max) as usize;
        if next != self.scroll {
            self.scroll = next;
            self.invalidate();
        }
    }

    fn handle_connect_now(&mut self) {
        let Some(target_dir) = self.target_dir.clone() else {
            self.set_status(HUB_NO_INSTALL_STATUS, true);
            return;
        };
        let raw = self.direct_addr.trim().to_owned();
        if raw.is_empty() {
            self.set_status(
                "Enter a server address first, or pick a server from the list.",
                true,
            );
            return;
        }
        let target = match sanitize_direct_connect_addr(&raw) {
            Ok(t) => t,
            Err(_) => {
                self.set_status(
                    "That address doesn't look right. Use host:port, for example play.example.com:30120.",
                    true,
                );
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
            let _ =
                record_hub_recent_connection(ks_path, &normalized_addr, existing_name.as_deref());
        }

        let appdata = resolve_active_appdata_for_target(&target_dir, true);
        match spawn_game_silent_with_appdata(
            &target_dir,
            Some(&target),
            self.series_s_mode,
            appdata.as_ref(),
        ) {
            Ok(game) => unsafe {
                self.launched = Some((game, Some(target)));
                DestroyWindow(self.hwnd);
            },
            // The running game was brought to the front.
            Err(err) if err.downcast_ref::<GameAlreadyRunning>().is_some() => unsafe {
                DestroyWindow(self.hwnd);
            },
            Err(err) => {
                let fe = friendly_error(&format!("{err:#}"));
                self.set_status(format!("Couldn't start the game. {}", fe.hint), true);
            }
        }
    }

    fn handle_launch_browser(&mut self) {
        let Some(target_dir) = self.target_dir.clone() else {
            self.set_status(HUB_NO_INSTALL_STATUS, true);
            return;
        };
        let appdata = resolve_active_appdata_for_target(&target_dir, true);
        match spawn_game_silent_with_appdata(
            &target_dir,
            None,
            self.series_s_mode,
            appdata.as_ref(),
        ) {
            Ok(game) => unsafe {
                self.launched = Some((game, None));
                DestroyWindow(self.hwnd);
            },
            // The running game was brought to the front.
            Err(err) if err.downcast_ref::<GameAlreadyRunning>().is_some() => unsafe {
                DestroyWindow(self.hwnd);
            },
            Err(err) => {
                let fe = friendly_error(&format!("{err:#}"));
                self.set_status(format!("Couldn't start the game. {}", fe.hint), true);
            }
        }
    }

    fn handle_export_crash_bundle(&mut self) {
        let Some(target_dir) = self.target_dir.clone() else {
            self.set_status(HUB_NO_INSTALL_STATUS, true);
            return;
        };
        let out_dir = known_desktop_dir().unwrap_or_else(|| target_dir.join("logs"));
        match export_redacted_crash_bundle(&target_dir, &out_dir) {
            Ok(report) => self.set_status(
                format!(
                    "Crash report saved to {} (personal details removed).",
                    report.bundle_path.display()
                ),
                false,
            ),
            Err(err) => self.set_status(format!("Couldn't save the crash report: {err}"), true),
        }
    }

    fn player_id_key(&self) -> Option<PathBuf> {
        player_id_key_path(self.target_dir.as_deref())
    }

    fn handle_backup_player_id(&mut self) {
        let Some(key) = self.player_id_key() else {
            self.set_status("Couldn't find where this PC keeps its player ID.", true);
            return;
        };
        let Some(out_dir) = known_desktop_dir() else {
            self.set_status("Couldn't find your Desktop folder.", true);
            return;
        };
        match backup_player_id(&key, &out_dir) {
            Ok(file) => self.set_status(
                format!(
                    "Player ID saved to {}. Keep it private: whoever has it plays as you.",
                    file.display()
                ),
                false,
            ),
            Err(err) => self.set_status(format!("Couldn't back up the player ID: {err}"), true),
        }
    }

    fn handle_restore_player_id(&mut self) {
        let Some(key) = self.player_id_key() else {
            self.set_status("Couldn't find where this PC keeps its player ID.", true);
            return;
        };
        let Some(src) = pick_file_modern(self.hwnd, "Choose your AmericasM player ID backup")
        else {
            return;
        };
        let Some(id) = read_player_id(&src) else {
            self.set_status("That file is not an AmericasM player ID backup.", true);
            return;
        };
        if read_player_id(&key).as_deref() == Some(id.as_str()) {
            self.set_status("This PC already plays with that player ID.", false);
            return;
        }
        let ask = format!(
            "Play as the player in this backup?\n\n{}\n\nYour characters on each server follow this ID. The player ID this PC has now is kept next to it, not deleted.",
            src.display()
        );
        if !ask_yes_no(self.hwnd, "Restore player ID", &ask) {
            return;
        }
        match restore_player_id(&key, &src) {
            Ok(done) => self.set_status(
                format!(
                    "Player ID restored. Join a server to get your characters back ({}).",
                    &done.id[..done.id.len().min(12)]
                ),
                false,
            ),
            Err(err) => self.set_status(format!("Couldn't restore the player ID: {err}"), true),
        }
    }

    fn handle_click(&mut self, id: HubControlId) {
        match id {
            HubControlId::TabAll
            | HubControlId::TabInternet
            | HubControlId::TabLan
            | HubControlId::TabFavorites
            | HubControlId::TabRecents => {
                self.tab = match id {
                    HubControlId::TabInternet => HubTab::Internet,
                    HubControlId::TabLan => HubTab::Lan,
                    HubControlId::TabFavorites => HubTab::Favorites,
                    HubControlId::TabRecents => HubTab::Recents,
                    _ => HubTab::All,
                };
                self.scroll = 0;
                self.refresh_filtered();
                self.invalidate();
            }
            HubControlId::BtnRefreshPing => self.refresh_servers(),
            HubControlId::RowSelect(idx) => self.select_row(idx),
            HubControlId::RowFavToggle(idx) => self.toggle_favorite(idx),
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
            HubControlId::BtnBackupId => self.handle_backup_player_id(),
            HubControlId::BtnRestoreId => self.handle_restore_player_id(),
            HubControlId::EditSearch => unsafe {
                SetFocus(self.search_edit);
            },
            HubControlId::EditDirect => unsafe {
                SetFocus(self.direct_edit);
                SendMessageW(self.direct_edit, EM_SETSEL, 0, -1);
            },
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<HubControlId> {
        self.hits
            .iter()
            .rev()
            .find(|h| pt_in_rect(&h.rect, x, y))
            .map(|h| h.id)
    }

    fn move_focus(&mut self, backwards: bool) {
        let mut order: Vec<HubControlId> = Vec::new();
        for h in &self.hits {
            if h.id.in_tab_order() && !order.contains(&h.id) {
                order.push(h.id);
            }
        }
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match self.focus.and_then(|f| order.iter().position(|x| *x == f)) {
            Some(i) if backwards => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if backwards => n - 1,
            None => 0,
        };
        let id = order[next];
        self.focus = Some(id);
        self.focus_visible = true;
        unsafe {
            match id {
                HubControlId::EditSearch => {
                    SetFocus(self.search_edit);
                    SendMessageW(self.search_edit, EM_SETSEL, 0, -1);
                }
                HubControlId::EditDirect => {
                    SetFocus(self.direct_edit);
                    SendMessageW(self.direct_edit, EM_SETSEL, 0, -1);
                }
                _ => {
                    SetFocus(self.hwnd);
                }
            }
        }
        self.invalidate();
    }

    fn is_focused(&self, id: HubControlId) -> bool {
        self.focus_visible && self.focus == Some(id)
    }

    unsafe fn button(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: HubControlId,
        r: RECT,
        label: &str,
        kind: BtnKind,
    ) {
        let st = BtnState {
            hovered: self.hovered == Some(id),
            pressed: self.pressed == Some(id),
            focused: self.is_focused(id),
            disabled: false,
        };
        unsafe { paint_button(hdc, &self.fonts, self.dpi, &r, label, kind, st) };
        self.hits.push(HubHitRegion { id, rect: r });
    }

    unsafe fn edit_frame(
        &self,
        hdc: *mut core::ffi::c_void,
        r: &RECT,
        id: HubControlId,
        edit: HWND,
    ) {
        let focused = !edit.is_null() && unsafe { GetFocus() } == edit;
        let border = if focused {
            COL_ACCENT_BLUE
        } else if self.hovered == Some(id) {
            COL_TEXT_MUTED
        } else {
            COL_BORDER
        };
        unsafe { draw_flat_box(hdc, r, COL_BG_INSET, border) };
    }

    unsafe fn paint(&mut self, hdc: *mut core::ffi::c_void, w: i32, h: i32) {
        self.hits.clear();
        let l = self.layout(w, h);
        let pad = self.s(HUB_PAD);
        let header_h = self.s(HUB_HEADER_H);
        let single = DT_LEFT | DT_VCENTER | DT_SINGLELINE;

        unsafe {
            fill_solid(hdc, &mk_rect(0, 0, w, h), COL_BG_CANVAS);

            // Header
            fill_solid(hdc, &mk_rect(0, 0, w, header_h), COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, header_h - 1, COL_BORDER);
            draw_brand_mark(hdc, self.icon_small, pad, self.s(18), self.s(28));
            let refresh_label = if self.updates.is_some() {
                "Refreshing..."
            } else {
                "Refresh"
            };
            let rbw = button_width(
                hdc,
                &self.fonts,
                refresh_label,
                BtnKind::Secondary,
                self.dpi,
            );
            let refresh_r = mk_rect(w - pad - rbw, (header_h - self.s(34)) / 2, rbw, self.s(34));
            let text_x = pad + self.s(40);
            let text_w = refresh_r.left - text_x - self.s(12);
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                "Quick Play",
                mk_rect(text_x, self.s(6), text_w, self.s(28)),
                single,
            );
            let sub = match &self.target_dir {
                Some(p) => format!("Game folder: {}", p.display()),
                None => HUB_NO_INSTALL_STATUS.to_owned(),
            };
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_MUTED,
                &sub,
                mk_rect(text_x, self.s(34), text_w, self.s(18)),
                single | DT_PATH_ELLIPSIS,
            );
            self.button(
                hdc,
                HubControlId::BtnRefreshPing,
                refresh_r,
                refresh_label,
                BtnKind::Secondary,
            );

            // Tabs
            let tab_h = self.s(34);
            draw_hline(
                hdc,
                pad,
                l.search.left - self.s(16),
                l.tabs_y + tab_h - 1,
                COL_BORDER_SUBTLE,
            );
            let mut x = pad - self.s(7);
            for (id, label, tab, ci) in [
                (HubControlId::TabAll, "All", HubTab::All, 0usize),
                (HubControlId::TabInternet, "Internet", HubTab::Internet, 1),
                (HubControlId::TabLan, "LAN", HubTab::Lan, 2),
                (
                    HubControlId::TabFavorites,
                    "Favorites",
                    HubTab::Favorites,
                    3,
                ),
                (HubControlId::TabRecents, "Recent", HubTab::Recents, 4),
            ] {
                let count = self.tab_counts[ci].to_string();
                let lw = measure_text(hdc, self.fonts.body_bold, label);
                let cwid = measure_text(hdc, self.fonts.small, &count);
                let tw = self.s(7) + lw + self.s(6) + cwid + self.s(7);
                let r = mk_rect(x, l.tabs_y, tw, tab_h);
                let active = self.tab == tab;
                let hovered = self.hovered == Some(id);
                if hovered && !active {
                    fill_solid(hdc, &mk_rect(r.left, r.top, tw, tab_h - 1), COL_BG_SURFACE);
                }
                draw_text(
                    hdc,
                    self.fonts.body_bold,
                    if active || hovered {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    label,
                    mk_rect(x + self.s(7), r.top, lw + 2, tab_h),
                    single,
                );
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_MUTED,
                    &count,
                    mk_rect(x + self.s(7) + lw + self.s(6), r.top, cwid + 2, tab_h),
                    single,
                );
                if active {
                    fill_solid(
                        hdc,
                        &mk_rect(
                            x + self.s(7),
                            r.bottom - self.s(2),
                            tw - self.s(14),
                            self.s(2),
                        ),
                        COL_ACCENT_PLAY,
                    );
                }
                if self.is_focused(id) {
                    draw_frame(hdc, &r, COL_ACCENT_BLUE, 1);
                }
                self.hits.push(HubHitRegion { id, rect: r });
                x += tw + self.s(4);
            }

            // Search box
            self.edit_frame(hdc, &l.search, HubControlId::EditSearch, self.search_edit);
            draw_text(
                hdc,
                self.fonts.icon_small,
                COL_TEXT_MUTED,
                ICON_SEARCH,
                mk_rect(
                    l.search.left + self.s(10),
                    l.search.top,
                    self.s(18),
                    l.search.bottom - l.search.top,
                ),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            self.hits.push(HubHitRegion {
                id: HubControlId::EditSearch,
                rect: l.search,
            });

            // Server list
            draw_flat_box(hdc, &l.list, COL_BG_INSET, COL_BORDER);
            let row_h = self.s(HUB_ROW_H);
            let total = self.filtered_entries.len();
            if total == 0 {
                let query = self.search_query.trim();
                let msg = if self.updates.is_some() && self.all_entries.is_empty() {
                    "Looking for Internet and LAN servers...".to_owned()
                } else if !query.is_empty() {
                    format!("No servers match \"{query}\".")
                } else {
                    match self.tab {
                        HubTab::Favorites => {
                            "No favorites yet. Click the star next to a server to add it."
                        }
                        HubTab::Recents => "Servers you join will show up here.",
                        HubTab::Internet => {
                            "No Internet listings. Refresh or enter a server address."
                        }
                        HubTab::Lan => {
                            "No LAN servers found. Check the game port or use Direct Connect."
                        }
                        HubTab::All => "Enter a server address below to connect.",
                    }
                    .to_owned()
                };
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_MUTED,
                    &msg,
                    inflate(&l.list, -self.s(16)),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            } else {
                let scrollable = total > HUB_VISIBLE_ROWS;
                let sb_w = if scrollable { self.s(12) } else { 0 };
                let stat_w = self.s(84);
                let ping_x = l.list.right - 1 - sb_w - self.s(14) - stat_w;
                let players_x = ping_x - self.s(8) - stat_w;
                let mode_x = players_x - self.s(134);
                let server_x = l.list.left + 1 + self.s(8) + self.s(30) + self.s(8);
                let name_w = mode_x - server_x - self.s(12);
                let numeric = DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
                for (title, left, width, flags) in [
                    ("Server", server_x, name_w, single),
                    ("Mode", mode_x, players_x - mode_x, single),
                    ("Players", players_x, stat_w, numeric),
                    ("Ping", ping_x, stat_w, numeric),
                ] {
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_MUTED,
                        title,
                        mk_rect(left, l.list.top - self.s(25), width, self.s(22)),
                        flags,
                    );
                }
                let entries = &self.filtered_entries;
                let end = (self.scroll + HUB_VISIBLE_ROWS).min(total);
                for (vis, idx) in (self.scroll..end).enumerate() {
                    let e = &entries[idx];
                    let row = mk_rect(
                        l.list.left + 1,
                        l.list.top + 1 + (vis as i32) * row_h,
                        (l.list.right - l.list.left) - 2 - sb_w,
                        row_h,
                    );
                    let selected = self
                        .selected_endpoint
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(&e.endpoint));
                    let row_hovered = matches!(
                        self.hovered,
                        Some(HubControlId::RowSelect(i) | HubControlId::RowFavToggle(i)) if i == idx
                    );
                    let bg = if selected {
                        COL_BG_SURFACE_HOVER
                    } else if row_hovered {
                        COL_BG_SURFACE
                    } else {
                        COL_BG_INSET
                    };
                    fill_solid(hdc, &row, bg);
                    if vis > 0 {
                        draw_hline(hdc, row.left, row.right, row.top, COL_BORDER_SUBTLE);
                    }
                    if selected {
                        fill_solid(
                            hdc,
                            &mk_rect(row.left, row.top, self.s(3), row_h),
                            COL_ACCENT_PLAY,
                        );
                    }

                    let star = mk_rect(row.left + self.s(8), row.top, self.s(30), row_h);
                    let star_hovered = self.hovered == Some(HubControlId::RowFavToggle(idx));
                    draw_text(
                        hdc,
                        self.fonts.icon,
                        if e.favorite {
                            COL_STATUS_WARN
                        } else if star_hovered {
                            COL_TEXT_SECONDARY
                        } else {
                            COL_TEXT_MUTED
                        },
                        if e.favorite {
                            ICON_STAR_FILL
                        } else {
                            ICON_STAR
                        },
                        star,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );

                    let ping_r = mk_rect(ping_x, row.top, stat_w, row_h);
                    let players_r = mk_rect(players_x, row.top, stat_w, row_h);
                    let mode_r = mk_rect(mode_x, row.top, players_x - mode_x - self.s(8), row_h);
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_TEXT_SECONDARY,
                        if e.gamemode.is_empty() {
                            "—"
                        } else {
                            &e.gamemode
                        },
                        mode_r,
                        single | DT_END_ELLIPSIS,
                    );
                    if e.name.trim().is_empty() {
                        // No name saved yet: the address alone, on one line.
                        draw_text(
                            hdc,
                            self.fonts.mono,
                            COL_TEXT_PRIMARY,
                            &e.endpoint,
                            mk_rect(server_x, row.top, name_w, row_h),
                            single | DT_END_ELLIPSIS,
                        );
                    } else {
                        draw_text(
                            hdc,
                            self.fonts.body_bold,
                            COL_TEXT_PRIMARY,
                            e.display_name(),
                            mk_rect(server_x, row.top + self.s(5), name_w, self.s(18)),
                            single | DT_END_ELLIPSIS,
                        );
                        draw_text(
                            hdc,
                            self.fonts.mono,
                            COL_TEXT_MUTED,
                            &e.endpoint,
                            mk_rect(server_x, row.top + self.s(23), name_w, self.s(16)),
                            single | DT_END_ELLIPSIS,
                        );
                    }

                    let (players, players_col) = match e.players {
                        Some((cur, max)) => (format!("{cur}/{max}"), COL_TEXT_PRIMARY),
                        None => ("—".to_owned(), COL_TEXT_MUTED),
                    };
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        players_col,
                        &players,
                        players_r,
                        numeric,
                    );
                    let (ping, ping_col) = match (e.online, e.ping_ms) {
                        (Some(true), Some(ms)) => (
                            format!("{ms} ms"),
                            if ms <= 60 {
                                COL_STATUS_OK
                            } else if ms <= 140 {
                                COL_STATUS_WARN
                            } else {
                                COL_STATUS_DANGER
                            },
                        ),
                        (Some(false), _) => ("No reply".to_owned(), COL_TEXT_MUTED),
                        _ if e.listed => ("Listed".to_owned(), COL_TEXT_MUTED),
                        _ => ("—".to_owned(), COL_TEXT_MUTED),
                    };
                    draw_text(hdc, self.fonts.body_bold, ping_col, &ping, ping_r, numeric);

                    self.hits.push(HubHitRegion {
                        id: HubControlId::RowSelect(idx),
                        rect: row,
                    });
                    self.hits.push(HubHitRegion {
                        id: HubControlId::RowFavToggle(idx),
                        rect: star,
                    });
                }
                if scrollable {
                    let track = mk_rect(
                        l.list.right - self.s(9),
                        l.list.top + self.s(4),
                        self.s(4),
                        (l.list.bottom - l.list.top) - self.s(8),
                    );
                    fill_solid(hdc, &track, COL_BORDER_SUBTLE);
                    let track_h = track.bottom - track.top;
                    let thumb_h =
                        ((track_h * HUB_VISIBLE_ROWS as i32) / total as i32).max(self.s(20));
                    let max_scroll = (total - HUB_VISIBLE_ROWS) as i32;
                    let thumb_y =
                        track.top + ((track_h - thumb_h) * self.scroll as i32) / max_scroll.max(1);
                    fill_solid(
                        hdc,
                        &mk_rect(track.left, thumb_y, self.s(4), thumb_h),
                        COL_TEXT_MUTED,
                    );
                }
            }

            // Direct connect
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                "Direct connect",
                mk_rect(pad, l.addr_label_y, self.s(300), self.s(14)),
                DT_LEFT | DT_SINGLELINE,
            );
            self.edit_frame(hdc, &l.addr, HubControlId::EditDirect, self.direct_edit);
            self.hits.push(HubHitRegion {
                id: HubControlId::EditDirect,
                rect: l.addr,
            });

            let series_hovered = self.hovered == Some(HubControlId::CheckSeriesS);
            let cy = l.series.top + (l.series.bottom - l.series.top) / 2;
            paint_checkbox(
                hdc,
                &self.fonts,
                self.dpi,
                l.series.left + self.s(6),
                cy,
                self.series_s_mode,
                series_hovered,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                "Series S mode",
                mk_rect(
                    l.series.left + self.s(34),
                    l.series.top,
                    l.series.right - l.series.left - self.s(34),
                    l.series.bottom - l.series.top,
                ),
                single,
            );
            if self.is_focused(HubControlId::CheckSeriesS) {
                draw_frame(hdc, &l.series, COL_ACCENT_BLUE, 1);
            }
            self.hits.push(HubHitRegion {
                id: HubControlId::CheckSeriesS,
                rect: l.series,
            });

            if !self.status_line.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.small,
                    if self.status_is_error {
                        COL_STATUS_DANGER
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    &self.status_line,
                    l.status,
                    DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                );
            }

            // Footer
            let foot_h = self.s(HUB_FOOTER_H);
            fill_solid(hdc, &mk_rect(0, l.footer_top, w, foot_h), COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, l.footer_top, COL_BORDER);
            let btn_h = self.s(36);
            let by = l.footer_top + (foot_h - btn_h) / 2;
            let mut right = w - pad;
            for (id, label, kind) in [
                (HubControlId::BtnConnectNow, "Connect", BtnKind::Primary),
                (
                    HubControlId::BtnLaunchBrowser,
                    "Open in-game browser",
                    BtnKind::Secondary,
                ),
            ] {
                let bw = button_width(hdc, &self.fonts, label, kind, self.dpi);
                self.button(hdc, id, mk_rect(right - bw, by, bw, btn_h), label, kind);
                right -= bw + self.s(10);
            }
            let mut left = pad - self.s(12);
            for (id, label) in [
                (HubControlId::BtnExportCrash, "Crash report"),
                (HubControlId::BtnBackupId, "Back up player ID"),
                (HubControlId::BtnRestoreId, "Restore player ID"),
            ] {
                let bw = button_width(hdc, &self.fonts, label, BtnKind::Ghost, self.dpi);
                if left + bw > right {
                    break;
                }
                self.button(hdc, id, mk_rect(left, by, bw, btn_h), label, BtnKind::Ghost);
                left += bw;
            }
        }
    }
}

/// Opens Quick Play: Internet and LAN servers with live ping, favorites, recent servers and direct connect.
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
        .or_else(|| {
            default_saved_path_file()
                .as_deref()
                .and_then(load_saved_install_path)
        })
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
            style: 0x0003 | CS_DBLCLKS_STYLE,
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
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let (win_w, win_h) = outer_window_size(HUB_CLIENT_W, HUB_CLIENT_H, style, dpi);
        let (x, y) = centered_origin(win_w, win_h);
        let icon_header = load_app_icon(hinstance, scale(28, dpi));

        let initial_direct = all_entries
            .first()
            .map(|e| e.endpoint.clone())
            .unwrap_or_default();
        let initial_sel = all_entries.first().map(|e| e.endpoint.clone());
        let initial_status = if target_dir.is_none() {
            HUB_NO_INSTALL_STATUS
        } else if all_entries.is_empty() {
            "Enter a server address to connect, or open the in-game server browser."
        } else {
            "Pick a server and press Connect, or double-click it."
        };
        let status_is_error = target_dir.is_none();

        let mut state = Box::new(HubWindowState {
            hwnd: null_mut(),
            search_edit: null_mut(),
            direct_edit: null_mut(),
            edit_bg_brush: CreateSolidBrush(COL_BG_INSET),
            icon_small: if !icon_header.is_null() {
                icon_header
            } else {
                icon_big
            },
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
            status_line: initial_status.to_owned(),
            status_is_error,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
            suppress_edit_change: false,
            scroll: 0,
            updates: None,
            tab_counts: [0; 5],
            launched: None,
        });
        state.refresh_filtered();
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM Quick Play");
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
            let final_state = Box::from_raw(state_ptr);
            DeleteObject(final_state.edit_bg_brush);
            anyhow::bail!("failed to create the AmericasM Quick Play window");
        }

        apply_dark_titlebar(hwnd);
        if !icon_big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1, icon_big as LPARAM);
        }
        if !icon_small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0, icon_small as LPARAM);
        }
        ShowWindow(hwnd, SW_SHOW);

        let search_edit = (*state_ptr).search_edit;
        run_window_loop(hwnd, search_edit);

        let mut final_state = Box::from_raw(state_ptr);
        DeleteObject(final_state.edit_bg_brush);
        // A started game: the launcher window shows how its start goes, like Play does.
        if let (Some((game, connect_target)), Some(target_dir)) =
            (final_state.launched.take(), final_state.target_dir.clone())
        {
            return run_game_watch_splash(target_dir, connect_target, game);
        }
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
            let cs =
                &*(lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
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
                let dpi = GetDpiForWindow(hwnd).max(96);
                if dpi != st.dpi {
                    st.set_dpi(dpi);
                    fit_window_to_dpi(
                        hwnd,
                        HUB_CLIENT_W,
                        HUB_CLIENT_H,
                        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                        dpi,
                    );
                }
                let edit_cls = to_wide("EDIT");
                let hinstance = GetModuleHandleW(null());
                st.suppress_edit_change = true;
                st.search_edit = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    to_wide("").as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
                    0,
                    0,
                    100,
                    20,
                    hwnd,
                    EDIT_HUB_SEARCH_ID as isize as HMENU,
                    hinstance,
                    null(),
                );
                st.direct_edit = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    to_wide(&st.direct_addr).as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
                    0,
                    0,
                    100,
                    20,
                    hwnd,
                    EDIT_HUB_DIRECT_ID as isize as HMENU,
                    hinstance,
                    null(),
                );
                st.suppress_edit_change = false;
                if !st.search_edit.is_null() {
                    SendMessageW(st.search_edit, WM_SETFONT, st.fonts.body as WPARAM, 1);
                    let cue = to_wide("Search servers");
                    SendMessageW(st.search_edit, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                }
                if !st.direct_edit.is_null() {
                    SendMessageW(st.direct_edit, WM_SETFONT, st.fonts.mono as WPARAM, 1);
                    let cue = to_wide("host:port, for example play.example.com:30120");
                    SendMessageW(st.direct_edit, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                }
                st.layout_edits();
                st.refresh_servers();
                0
            }
            WM_DPICHANGED => {
                st.set_dpi((((wparam >> 16) & 0xFFFF) as u32).max(96));
                apply_suggested_rect(hwnd, lparam);
                st.layout_edits();
                st.invalidate();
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
                let from = lparam as HWND;
                let which = if ctrl_id == EDIT_HUB_SEARCH_ID
                    && from == st.search_edit
                    && !from.is_null()
                {
                    Some(HubControlId::EditSearch)
                } else if ctrl_id == EDIT_HUB_DIRECT_ID && from == st.direct_edit && !from.is_null()
                {
                    Some(HubControlId::EditDirect)
                } else {
                    None
                };
                if let Some(which) = which {
                    match notify {
                        EN_CHANGE if !st.suppress_edit_change => {
                            let len = GetWindowTextLengthW(from);
                            let mut buf = vec![0u16; (len.max(0) as usize) + 1];
                            let copied = GetWindowTextW(from, buf.as_mut_ptr(), buf.len() as i32);
                            let text = String::from_utf16_lossy(&buf[..copied.max(0) as usize]);
                            if which == HubControlId::EditSearch {
                                st.search_query = text;
                                st.scroll = 0;
                                st.refresh_filtered();
                                st.invalidate();
                            } else {
                                // Typing another address deselects the list row it no longer
                                // matches.
                                if st
                                    .selected_endpoint
                                    .as_deref()
                                    .is_some_and(|s| !s.eq_ignore_ascii_case(text.trim()))
                                {
                                    st.selected_endpoint = None;
                                    st.invalidate();
                                }
                                st.direct_addr = text;
                            }
                        }
                        EN_SETFOCUS => {
                            st.focus = Some(which);
                            st.invalidate();
                        }
                        EN_KILLFOCUS => st.invalidate(),
                        _ => {}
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
                let (x, y) = lparam_point(lparam);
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
            WM_MOUSEWHEEL => {
                let delta = i32::from(((wparam >> 16) & 0xFFFF) as u16 as i16);
                let notches = (delta.abs() / 120).max(1);
                st.scroll_by(if delta > 0 { -notches } else { notches });
                0
            }
            WM_SETCURSOR => {
                if (lparam & 0xFFFF) as u32 == HTCLIENT
                    && st.hovered.is_some_and(HubControlId::shows_hand)
                {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_point(lparam);
                st.focus_visible = false;
                let hit = st.hit_test(x, y);
                if !hit.is_some_and(HubControlId::is_edit) {
                    SetFocus(hwnd);
                }
                st.pressed = hit;
                if hit.is_some() {
                    SetCapture(hwnd);
                }
                st.invalidate();
                0
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = lparam_point(lparam);
                match st.hit_test(x, y) {
                    Some(HubControlId::RowSelect(idx)) => {
                        if confirms_selection(
                            &st.filtered_entries,
                            idx,
                            st.selected_endpoint.as_deref(),
                        ) {
                            st.select_row(idx);
                            st.handle_connect_now();
                        } else {
                            st.select_row(idx);
                        }
                    }
                    Some(id) => {
                        // Any other control: a fast second click counts as a normal click.
                        st.pressed = Some(id);
                        SetCapture(hwnd);
                        st.invalidate();
                    }
                    None => {}
                }
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_point(lparam);
                let prev = st.pressed.take();
                ReleaseCapture();
                if let Some(id) = prev
                    && st.hit_test(x, y) == Some(id)
                {
                    st.focus = Some(id);
                    st.handle_click(id);
                } else {
                    st.invalidate();
                }
                0
            }
            WM_KEYDOWN => {
                match wparam as u16 {
                    VK_ESCAPE => {
                        DestroyWindow(hwnd);
                    }
                    VK_RETURN => match st.focus {
                        Some(id) if st.focus_visible && !id.is_edit() => st.handle_click(id),
                        _ => st.handle_connect_now(),
                    },
                    VK_SPACE => {
                        if let Some(id) = st.focus
                            && st.focus_visible
                            && !id.is_edit()
                        {
                            st.handle_click(id);
                        }
                    }
                    VK_TAB => st.move_focus(GetKeyState(i32::from(VK_SHIFT)) < 0),
                    VK_UP => st.move_selection(-1),
                    VK_DOWN => st.move_selection(1),
                    _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
                }
                0
            }
            WM_CHAR => 0,
            WM_APP_HUB_PING => {
                st.apply_updates();
                0
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut rc = mk_rect(0, 0, 0, 0);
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

#[cfg(test)]
#[path = "hub/paint_tests.rs"]
mod hub_paint_tests;

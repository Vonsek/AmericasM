//! Live Windows WebView2 NUI Compositor Backend (`americasm-nui-sta`).
//!
//! - All `unsafe` FFI / COM code in `americasm-nui` is strictly isolated inside this module.
//! - Runs on a dedicated STA thread (`americasm-nui-sta`, `COINIT_APARTMENTTHREADED`) with its
//!   own Win32 message pump so D3D12 `Present()` and the game's `script_tick` thread NEVER block.
//! - Uses an isolated `user_data_folder` (`<data-mp>\nui-cache\`) — zero writes to SP `data\`.
//! - Borderless transparent child `HWND` (`WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS`, with
//!   `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` toggled on whenever unfocused) and
//!   `ICoreWebView2Controller2::put_DefaultBackgroundColor(0, 0, 0, 0)`.
//! - 100% URL & navigation interception locked strictly to `https://americasm-nui.local/*`
//!   served via [`crate::VirtualHostMapper`] (BLAKE3 + strict CSP/CSS verified).
//! - Falls back cleanly to [`crate::NuiBackendMode::HeadlessFallback`] when `WebView2Loader.dll`
//!   or Edge WebView2 runtime is absent, on invalid `HWND`, or in non-Windows/unit test builds.

#![allow(unsafe_code)]

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};

use americasm_resources::NuiLayer;

use crate::NuiError;
use crate::host::VirtualAssetResponse;
use crate::security::{
    contains_xss_or_unsafe_script, validate_callback_name, validate_nui_json_payload,
    validate_nui_origin,
};

/// Callback function resolving verified `https://americasm-nui.local/*` virtual-host assets.
pub type AssetResolver = Arc<dyn Fn(&str) -> Result<VirtualAssetResponse, NuiError> + Send + Sync>;

/// Maximum Win32 Raw Input device registrations captured in a single snapshot (anti-DoS cap).
pub const MAX_RAW_INPUT_DEVICES: usize = 1024;

/// Win32 `RAWINPUTDEVICE` ABI-compatible record (`usUsagePage`, `usUsage`, `dwFlags`, `hwndTarget`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RawInputDeviceRecord {
    pub usage_page: u16,
    pub usage: u16,
    pub flags: u32,
    pub target_hwnd: usize,
}

const _: () = {
    assert!(std::mem::size_of::<RawInputDeviceRecord>() == 8 + std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(RawInputDeviceRecord, usage_page) == 0);
    assert!(std::mem::offset_of!(RawInputDeviceRecord, usage) == 2);
    assert!(std::mem::offset_of!(RawInputDeviceRecord, flags) == 4);
    assert!(std::mem::offset_of!(RawInputDeviceRecord, target_hwnd) == 8);
};

/// Snapshot of process-wide Win32 Raw Input registrations captured before WebView2 initialization.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RawInputSnapshot {
    devices: Vec<RawInputDeviceRecord>,
}

impl RawInputSnapshot {
    pub fn new(devices: Vec<RawInputDeviceRecord>) -> Self {
        Self { devices }
    }

    pub fn devices(&self) -> &[RawInputDeviceRecord] {
        &self.devices
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    pub fn len(&self) -> usize {
        self.devices.len()
    }
}

/// Outcome of querying process Raw Input registrations via [`RawInputApi`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RawInputQueryResult {
    /// Query succeeded and wrote `count` entries (or reported required `count` for a size query).
    Count(u32),
    /// Provided buffer was too small (`ERROR_INSUFFICIENT_BUFFER`); `required` holds the new count.
    InsufficientBuffer { required: u32 },
    /// Underlying OS call failed with Win32 error code.
    Error(u32),
}

/// Chromium feature that moves sandboxed iframes into their own renderer process. Requests made
/// from such an out-of-process frame do not raise `WebResourceRequested`, so every NUI frame's
/// stylesheet and script went to the network and failed after ~5 s: on a fresh WebView2 profile
/// (no variations seed yet) the first join showed raw unstyled HTML over the game.
pub const ISOLATE_SANDBOXED_IFRAMES_FEATURE: &str = "IsolateSandboxedIframes";

/// `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` value that keeps NUI frames in-process: `current`
/// with [`ISOLATE_SANDBOXED_IFRAMES_FEATURE`] added to its `--disable-features` list (or a new
/// switch). Returns `None` when `current` already disables it.
pub fn browser_args_keeping_frames_in_process(current: &str) -> Option<String> {
    const SWITCH: &str = "--disable-features=";
    if current
        .split_whitespace()
        .filter_map(|arg| arg.strip_prefix(SWITCH))
        .any(|list| {
            list.split(',')
                .any(|f| f == ISOLATE_SANDBOXED_IFRAMES_FEATURE)
        })
    {
        return None;
    }
    let mut merged = false;
    let mut args: Vec<String> = current
        .split_whitespace()
        .map(|arg| match arg.strip_prefix(SWITCH) {
            Some(list) if !merged => {
                merged = true;
                if list.is_empty() {
                    format!("{SWITCH}{ISOLATE_SANDBOXED_IFRAMES_FEATURE}")
                } else {
                    format!("{SWITCH}{list},{ISOLATE_SANDBOXED_IFRAMES_FEATURE}")
                }
            }
            _ => arg.to_owned(),
        })
        .collect();
    if !merged {
        args.push(format!("{SWITCH}{ISOLATE_SANDBOXED_IFRAMES_FEATURE}"));
    }
    Some(args.join(" "))
}

/// Abstraction over Win32 `GetRegisteredRawInputDevices` / `RegisterRawInputDevices`
/// so snapshot/restore retry, clamping, and empty-snapshot semantics are 100% unit-testable.
pub trait RawInputApi {
    fn query_registered(&mut self, buf: Option<&mut [RawInputDeviceRecord]>)
    -> RawInputQueryResult;
    fn register_devices(&mut self, devices: &[RawInputDeviceRecord]) -> Result<(), u32>;
}

/// Snapshots all active process Raw Input registrations using the two-step size/data query pattern
/// with bounded retries if devices are registered concurrently between calls.
pub fn snapshot_raw_input_with<A: RawInputApi>(api: &mut A) -> Result<RawInputSnapshot, u32> {
    let mut expected = match api.query_registered(None) {
        RawInputQueryResult::Count(0) => return Ok(RawInputSnapshot::default()),
        RawInputQueryResult::Count(n) | RawInputQueryResult::InsufficientBuffer { required: n } => {
            n
        }
        RawInputQueryResult::Error(code) => return Err(code),
    };

    const MAX_ATTEMPTS: usize = 4;
    for _ in 0..MAX_ATTEMPTS {
        if expected == 0 {
            return Ok(RawInputSnapshot::default());
        }
        let cap = (expected as usize).min(MAX_RAW_INPUT_DEVICES);
        let mut buf = vec![RawInputDeviceRecord::default(); cap];
        match api.query_registered(Some(&mut buf)) {
            RawInputQueryResult::Count(written) => {
                buf.truncate((written as usize).min(buf.len()));
                return Ok(RawInputSnapshot::new(buf));
            }
            RawInputQueryResult::InsufficientBuffer { required } => {
                if cap >= MAX_RAW_INPUT_DEVICES && (required as usize) > MAX_RAW_INPUT_DEVICES {
                    return Err(122); // ERROR_INSUFFICIENT_BUFFER
                }
                expected = required;
            }
            RawInputQueryResult::Error(code) => return Err(code),
        }
    }
    Err(122)
}

/// Restores a previously captured [`RawInputSnapshot`] via [`RawInputApi::register_devices`].
/// An empty snapshot is a strict no-op (never clobbers anything).
pub fn restore_raw_input_with<A: RawInputApi>(
    api: &mut A,
    snapshot: &RawInputSnapshot,
) -> Result<usize, u32> {
    if snapshot.is_empty() {
        return Ok(0);
    }
    api.register_devices(snapshot.devices())?;
    Ok(snapshot.len())
}

/// Configuration for launching a live Windows WebView2 NUI compositor host.
#[derive(Clone, Debug)]
pub struct WebView2Config {
    pub parent_hwnd: usize,
    pub user_data_folder: PathBuf,
    pub allow_devtools: bool,
    /// Optional directory containing `americasm.asi` to check for a bundled `WebView2Loader.dll`.
    pub loader_search_dir: Option<PathBuf>,
}

/// Discovered installed Microsoft Edge WebView2 Runtime DLL and parsed version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdgeWebViewRuntime {
    pub version: String,
    pub semver: (u32, u32, u32, u32),
    pub dll_path: PathBuf,
}

/// Parses an Edge WebView2 version directory name (e.g. `"134.0.3124.93"`) into a sortable
/// 4-part semver tuple. Rejects empty, non-numeric, or malformed directory names.
pub fn parse_edge_webview_semver(dir_name: &str) -> Option<(u32, u32, u32, u32)> {
    if dir_name.is_empty() || dir_name.len() > 48 || dir_name.trim() != dir_name {
        return None;
    }
    let mut parts = dir_name.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let build = parts.next()?.parse::<u32>().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse::<u32>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, build, patch))
}

/// Strictly validates that `path` is an absolute `.dll` path with zero `..` traversal or NUL bytes
/// (prevents CWD/PATH DLL planting).
pub fn is_verified_absolute_dll_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return false;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return false;
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
}

/// Strictly validates that `path` is a verified absolute `.dll` path pointing to an existing file.
pub fn is_verified_existing_dll(path: &Path) -> bool {
    is_verified_absolute_dll_path(path) && path.is_file()
}

/// Scans the given Edge WebView2 `Application` root directories and returns the highest-semver
/// version directory containing a verified `EBWebView\x64\EmbeddedBrowserWebView.dll`.
pub fn select_best_edge_webview_runtime_in_roots(roots: &[PathBuf]) -> Option<EdgeWebViewRuntime> {
    let mut best: Option<EdgeWebViewRuntime> = None;
    for root in roots {
        if !root.is_absolute() || root.components().any(|c| matches!(c, Component::ParentDir)) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Some(semver) = parse_edge_webview_semver(name_str) else {
                continue;
            };
            let dll_path = entry
                .path()
                .join("EBWebView")
                .join("x64")
                .join("EmbeddedBrowserWebView.dll");
            if !is_verified_existing_dll(&dll_path) {
                continue;
            }
            let replace = best.as_ref().is_none_or(|cur| semver > cur.semver);
            if replace {
                best = Some(EdgeWebViewRuntime {
                    version: name_str.to_owned(),
                    semver,
                    dll_path,
                });
            }
        }
    }
    best
}

/// Picks the WebView2 runtime from the admin-writable machine roots first. The user-writable
/// per-user roots are used only when no machine-wide runtime exists, so a same-user process cannot
/// plant a higher "version" under `%LOCALAPPDATA%` to get its DLL loaded instead.
pub fn select_edge_webview_runtime_preferring_machine(
    machine_roots: &[PathBuf],
    user_roots: &[PathBuf],
) -> Option<EdgeWebViewRuntime> {
    select_best_edge_webview_runtime_in_roots(machine_roots)
        .or_else(|| select_best_edge_webview_runtime_in_roots(user_roots))
}

/// Discovers the installed Microsoft Edge WebView2 Runtime: the highest version under the
/// machine-wide roots (`ProgramFiles(x86)`, `ProgramFiles`), else the per-user `LOCALAPPDATA` root.
pub fn discover_edge_webview_runtime() -> Option<EdgeWebViewRuntime> {
    let root_for = |var: &str| -> Option<PathBuf> {
        let candidate = PathBuf::from(std::env::var_os(var)?)
            .join("Microsoft")
            .join("EdgeWebView")
            .join("Application");
        candidate.is_absolute().then_some(candidate)
    };
    let mut machine_roots: Vec<PathBuf> = Vec::with_capacity(2);
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(candidate) = root_for(var)
            && !machine_roots.contains(&candidate)
        {
            machine_roots.push(candidate);
        }
    }
    let user_roots: Vec<PathBuf> = root_for("LOCALAPPDATA").into_iter().collect();
    select_edge_webview_runtime_preferring_machine(&machine_roots, &user_roots)
}

/// Lock-free command sent from Rust/Lua to the dedicated `americasm-nui-sta` thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NuiHostCmd {
    MountFrame {
        resource: String,
        url: String,
        layer: NuiLayer,
        z_index: u32,
    },
    UnmountFrame {
        resource: String,
    },
    ReloadFrame {
        resource: String,
        rev: u64,
    },
    PostResourceMessage {
        resource: String,
        json: String,
    },
    CallbackReply {
        resource: String,
        req_id: u64,
        ok: bool,
        payload_json: String,
    },
    SetFocus {
        has_focus: bool,
        has_cursor: bool,
        keep_input: bool,
        focus_owner: Option<String>,
    },
    Resize {
        width: u32,
        height: u32,
    },
    Shutdown,
}

/// Inbound NUI callback request sent from sandboxed JavaScript (`WebMessageReceived`) to Rust/Lua.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NuiCallbackRequest {
    pub resource: String,
    pub callback: String,
    pub req_id: u64,
    pub payload_json: String,
}

/// Escapes a Rust `&str` as a JSON string literal (including surrounding quotes).
pub(crate) fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Serializes a [`NuiHostCmd`] into the `__host__` JSON envelope delivered via `PostWebMessageAsJson`.
pub fn encode_host_cmd_json(cmd: &NuiHostCmd) -> Option<String> {
    match cmd {
        NuiHostCmd::MountFrame {
            resource,
            url,
            layer,
            z_index,
        } => Some(format!(
            r#"{{"type":"__host:mountFrame","resource":{},"url":{},"layer":{},"zIndex":{}}}"#,
            json_quote(resource),
            json_quote(url),
            json_quote(layer.as_str()),
            z_index
        )),
        NuiHostCmd::UnmountFrame { resource } => Some(format!(
            r#"{{"type":"__host:unmountFrame","resource":{}}}"#,
            json_quote(resource)
        )),
        NuiHostCmd::ReloadFrame { resource, rev } => Some(format!(
            r#"{{"type":"__host:reloadFrame","resource":{},"rev":{}}}"#,
            json_quote(resource),
            rev
        )),
        // Resource-supplied JSON is embedded only as a JSON *string* (`dataJson`) that the host
        // shell parses, so it can never add or override envelope keys.
        NuiHostCmd::PostResourceMessage { resource, json } => Some(format!(
            r#"{{"type":"__host:postMessage","resource":{},"dataJson":{}}}"#,
            json_quote(resource),
            json_quote(json)
        )),
        NuiHostCmd::CallbackReply {
            resource,
            req_id,
            ok,
            payload_json,
        } => Some(format!(
            r#"{{"type":"__host:reply","resource":{},"reqId":{},"ok":{},"dataJson":{}}}"#,
            json_quote(resource),
            req_id,
            if *ok { "true" } else { "false" },
            json_quote(payload_json)
        )),
        NuiHostCmd::SetFocus {
            has_focus,
            has_cursor,
            focus_owner,
            ..
        } => Some(format!(
            r#"{{"type":"__host:setFocus","hasFocus":{},"hasCursor":{},"focusOwner":{}}}"#,
            if *has_focus { "true" } else { "false" },
            if *has_cursor { "true" } else { "false" },
            json_quote(focus_owner.as_deref().unwrap_or(""))
        )),
        NuiHostCmd::Resize { .. } | NuiHostCmd::Shutdown => None,
    }
}

/// Maps a `WebMessageReceived` source document URI to the origin checked by
/// [`parse_inbound_web_message`].
/// Only the embedded host shell document itself maps to the trusted origin; any other
/// source (a resource page, a look-alike host) yields `""`, which the origin check rejects.
pub fn inbound_message_origin(source_uri: &str) -> &'static str {
    match source_uri.strip_prefix(crate::security::VIRTUAL_HOST_SHELL_URL) {
        Some(rest) if rest.is_empty() || rest.starts_with(['?', '#']) => {
            crate::security::VIRTUAL_HOST_ORIGIN
        }
        _ => "",
    }
}

/// Validates and parses an inbound `WebMessageReceived` JSON envelope into [`NuiCallbackRequest`].
///
/// Enforces exact `https://americasm-nui.local` origin, `<= 64 KiB` payload limit, XSS screening,
/// and strict callback/resource name validation.
pub fn parse_inbound_web_message(
    origin: &str,
    raw_json: &str,
) -> Result<NuiCallbackRequest, NuiError> {
    validate_nui_origin(origin)?;
    validate_nui_json_payload(raw_json)?;
    if contains_xss_or_unsafe_script(raw_json) {
        return Err(NuiError::InvalidPayload(
            "rejected potential XSS/script injection in WebView2 message".to_owned(),
        ));
    }

    // The host shell is the only legitimate sender and always emits this exact prefix
    // (`JSON.stringify` keeps insertion order) plus the frame-derived resource name.
    if !raw_json
        .trim_start()
        .starts_with(r#"{"__nuiCallback":true,"#)
    {
        return Err(NuiError::InvalidPayload(
            "WebView2 message was not produced by the host shell".to_owned(),
        ));
    }

    let callback = extract_json_string_field(raw_json, "callback")
        .ok_or_else(|| NuiError::InvalidPayload("missing 'callback' string field".to_owned()))?;
    validate_callback_name(&callback)?;

    let resource = extract_json_string_field(raw_json, "resource").unwrap_or_default();
    // An empty resource would dispatch to every resource's callbacks.
    if resource.is_empty()
        || (resource.len() > 64
            || !resource
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    {
        return Err(NuiError::InvalidPayload(format!(
            "invalid resource name '{resource}' in WebView2 message"
        )));
    }

    let req_id = extract_json_u64_field(raw_json, "reqId").unwrap_or(0);
    let payload_json =
        extract_json_raw_field(raw_json, "payload").unwrap_or_else(|| "{}".to_owned());
    validate_nui_json_payload(&payload_json)?;

    Ok(NuiCallbackRequest {
        resource,
        callback,
        req_id,
        payload_json,
    })
}

fn find_json_field_value_start(json: &str, field: &str) -> Option<usize> {
    let bytes = json.as_bytes();
    let needle = format!("\"{field}\"");
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b'"' => {
                if depth == 1 && json[i..].starts_with(&needle) {
                    let mut j = i + needle.len();
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b':' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        return Some(j);
                    }
                }
                in_str = true;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_json_string_field(json: &str, field: &str) -> Option<String> {
    let start = find_json_field_value_start(json, field)?;
    let bytes = json.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some(out);
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                _ => return None,
            }
            i += 1;
            continue;
        }
        let ch = json[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn extract_json_u64_field(json: &str, field: &str) -> Option<u64> {
    let start = find_json_field_value_start(json, field)?;
    let rest = &json[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u64>().ok()
}

fn extract_json_raw_field(json: &str, field: &str) -> Option<String> {
    let start = find_json_field_value_start(json, field)?;
    let bytes = json.as_bytes();
    let open = *bytes.get(start)?;
    if open != b'{' && open != b'[' {
        return None;
    }
    let close = if open == b'{' { b'}' } else { b']' };
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(json[start..=i].to_owned());
            }
        }
        i += 1;
    }
    None
}

/// Safely probes whether `dll_name` exists in `%SystemRoot%\System32` without searching CWD/PATH
/// and without executing `DllMain` (`LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_AS_DATAFILE`).
pub fn probe_system32_dll_datafile(dll_name: &str) -> bool {
    if dll_name.is_empty()
        || dll_name.contains('\0')
        || dll_name.contains('/')
        || dll_name.contains('\\')
        || dll_name.contains(':')
        || dll_name.contains("..")
    {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let wide: Vec<u16> = dll_name.encode_utf16().chain(std::iter::once(0)).collect();
        let hmod = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_AS_DATAFILE,
            )
        };
        if !hmod.is_null() {
            unsafe {
                FreeLibrary(hmod);
            }
            return true;
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns `true` if `hwnd` is a valid live Win32 window handle.
pub fn is_valid_window(hwnd: usize) -> bool {
    if hwnd == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
        unsafe { IsWindow(hwnd as *mut core::ffi::c_void) != 0 }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Live WebView2 STA bridge handle owned by [`crate::NuiManager`].
pub struct WebView2Bridge {
    cmd_tx: Sender<NuiHostCmd>,
    cb_rx: Receiver<NuiCallbackRequest>,
    backend_description: String,
    #[cfg(windows)]
    sta_hwnd: Arc<std::sync::atomic::AtomicIsize>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for WebView2Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebView2Bridge")
            .field("backend", &self.backend_description)
            .finish_non_exhaustive()
    }
}

impl WebView2Bridge {
    /// Returns a human-readable description of the loaded WebView2 backend/version.
    pub fn backend_description(&self) -> &str {
        &self.backend_description
    }
    /// Spawns the dedicated `americasm-nui-sta` WebView2 host attached to `config.parent_hwnd`.
    ///
    /// Returns `Err` cleanly when WebView2Loader.dll / runtime is unavailable, when `parent_hwnd`
    /// is invalid, or on non-Windows platforms — allowing [`crate::NuiManager`] to fall back to
    /// [`crate::NuiBackendMode::HeadlessFallback`].
    #[cfg(windows)]
    pub fn spawn(config: WebView2Config, resolver: AssetResolver) -> Result<Self, String> {
        win_impl::spawn_webview2_sta(config, resolver)
    }

    #[cfg(not(windows))]
    pub fn spawn(_config: WebView2Config, _resolver: AssetResolver) -> Result<Self, String> {
        Err("WebView2 compositor is only available on Windows".to_owned())
    }

    /// Sends a lock-free [`NuiHostCmd`] to the `americasm-nui-sta` thread and wakes its pump.
    pub fn send(&self, cmd: NuiHostCmd) {
        if self.cmd_tx.send(cmd).is_ok() {
            #[cfg(windows)]
            {
                let hwnd = self.sta_hwnd.load(std::sync::atomic::Ordering::Acquire);
                if hwnd != 0 {
                    unsafe {
                        let _ = windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                            hwnd as *mut core::ffi::c_void,
                            win_impl::WM_APP_NUI_CMD,
                            0,
                            0,
                        );
                    }
                }
            }
        }
    }

    /// Drains up to `max_count` inbound JS->Rust callback requests without blocking.
    pub fn drain_callbacks(&self, max_count: usize) -> Vec<NuiCallbackRequest> {
        let mut out = Vec::with_capacity(max_count.min(16));
        while out.len() < max_count {
            match self.cb_rx.try_recv() {
                Ok(req) => out.push(req),
                Err(_) => break,
            }
        }
        out
    }
}

impl Drop for WebView2Bridge {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(NuiHostCmd::Shutdown);
        #[cfg(windows)]
        {
            let hwnd = self.sta_hwnd.load(std::sync::atomic::Ordering::Acquire);
            if hwnd != 0 {
                unsafe {
                    let _ = windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        hwnd as *mut core::ffi::c_void,
                        win_impl::WM_APP_NUI_CMD,
                        0,
                        0,
                    );
                    let _ = windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        hwnd as *mut core::ffi::c_void,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(windows)]
mod win_impl {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;

    use windows_sys::Win32::Foundation::{
        E_NOINTERFACE, ERROR_INSUFFICIENT_BUFFER, FreeLibrary, GetLastError, HMODULE, HWND, LPARAM,
        LRESULT, RECT, S_OK, WPARAM,
    };
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
    };
    use windows_sys::Win32::UI::Shell::SHCreateMemStream;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
        GetClientRect, GetMessageW, GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SetWindowLongPtrW, SetWindowPos, TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY, WNDCLASSW,
        WS_CHILD, WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT, WS_VISIBLE,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyState(n_virt_key: i32) -> i16;
        fn EnableWindow(hwnd: HWND, enable: BOOL) -> BOOL;
        fn ClientToScreen(hwnd: HWND, point: *mut [i32; 2]) -> BOOL;
        fn SetLayeredWindowAttributes(hwnd: HWND, key: u32, alpha: u8, flags: u32) -> BOOL;
        fn SetParent(hwnd: HWND, new_parent: HWND) -> HWND;
        fn IsWindow(hwnd: HWND) -> BOOL;
        fn IsWindowVisible(hwnd: HWND) -> BOOL;
        fn IsIconic(hwnd: HWND) -> BOOL;
        fn GetForegroundWindow() -> HWND;
        fn ShowWindow(hwnd: HWND, cmd: i32) -> BOOL;
        fn SetTimer(hwnd: HWND, id: usize, elapse_ms: u32, func: *const c_void) -> usize;
        fn GetFocus() -> HWND;
        fn SetFocus(hwnd: HWND) -> HWND;
        fn IsChild(hwnd_parent: HWND, hwnd: HWND) -> BOOL;
        fn GetRegisteredRawInputDevices(
            p_raw_input_devices: *mut super::RawInputDeviceRecord,
            pui_num_devices: *mut u32,
            cb_size: u32,
        ) -> u32;
        fn RegisterRawInputDevices(
            p_raw_input_devices: *const super::RawInputDeviceRecord,
            ui_num_devices: u32,
            cb_size: u32,
        ) -> BOOL;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetEnvironmentVariableW(name: *const u16, buffer: *mut u16, size: u32) -> u32;
        fn SetEnvironmentVariableW(name: *const u16, value: *const u16) -> BOOL;
    }

    /// Keeps sandboxed NUI frames in the host's renderer so `WebResourceRequested` serves their
    /// stylesheets and scripts (see [`super::browser_args_keeping_frames_in_process`]). The
    /// WebView2 runtime reads this variable when the environment is created.
    fn keep_nui_frames_in_process() {
        let name = to_wide("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS");
        let current = unsafe {
            let len = GetEnvironmentVariableW(name.as_ptr(), ptr::null_mut(), 0);
            if len == 0 {
                String::new()
            } else {
                let mut buf = vec![0u16; len as usize];
                let written = GetEnvironmentVariableW(name.as_ptr(), buf.as_mut_ptr(), len);
                String::from_utf16_lossy(&buf[..(written as usize).min(buf.len())])
            }
        };
        if let Some(args) = super::browser_args_keeping_frames_in_process(&current) {
            let value = to_wide(&args);
            unsafe {
                SetEnvironmentVariableW(name.as_ptr(), value.as_ptr());
            }
        }
    }

    struct Win32RawInputApi;

    impl super::RawInputApi for Win32RawInputApi {
        fn query_registered(
            &mut self,
            buf: Option<&mut [super::RawInputDeviceRecord]>,
        ) -> super::RawInputQueryResult {
            let cb_size = std::mem::size_of::<super::RawInputDeviceRecord>() as u32;
            match buf {
                None => {
                    let mut count: u32 = 0;
                    let ret = unsafe {
                        GetRegisteredRawInputDevices(ptr::null_mut(), &mut count, cb_size)
                    };
                    if ret == u32::MAX {
                        let err = unsafe { GetLastError() };
                        if err == ERROR_INSUFFICIENT_BUFFER {
                            super::RawInputQueryResult::InsufficientBuffer { required: count }
                        } else {
                            super::RawInputQueryResult::Error(err)
                        }
                    } else {
                        super::RawInputQueryResult::Count(count)
                    }
                }
                Some(slice) => {
                    let mut count = slice.len() as u32;
                    let ret = unsafe {
                        GetRegisteredRawInputDevices(slice.as_mut_ptr(), &mut count, cb_size)
                    };
                    if ret == u32::MAX {
                        let err = unsafe { GetLastError() };
                        if err == ERROR_INSUFFICIENT_BUFFER {
                            super::RawInputQueryResult::InsufficientBuffer { required: count }
                        } else {
                            super::RawInputQueryResult::Error(err)
                        }
                    } else {
                        super::RawInputQueryResult::Count(ret)
                    }
                }
            }
        }

        fn register_devices(&mut self, devices: &[super::RawInputDeviceRecord]) -> Result<(), u32> {
            let cb_size = std::mem::size_of::<super::RawInputDeviceRecord>() as u32;
            let ok =
                unsafe { RegisterRawInputDevices(devices.as_ptr(), devices.len() as u32, cb_size) };
            if ok != 0 {
                Ok(())
            } else {
                Err(unsafe { GetLastError() })
            }
        }
    }

    fn capture_process_raw_input() -> super::RawInputSnapshot {
        let mut api = Win32RawInputApi;
        match super::snapshot_raw_input_with(&mut api) {
            Ok(snap) => snap,
            Err(err) => {
                tracing::warn!(
                    target: "americasm::nui",
                    win32_err = err,
                    "GetRegisteredRawInputDevices snapshot failed; continuing without raw-input backup"
                );
                super::RawInputSnapshot::default()
            }
        }
    }

    fn restore_process_raw_input(snapshot: &super::RawInputSnapshot) {
        if snapshot.is_empty() {
            return;
        }
        let mut api = Win32RawInputApi;
        match super::restore_raw_input_with(&mut api, snapshot) {
            Ok(count) => {
                tracing::debug!(
                    target: "americasm::nui",
                    restored_devices = count,
                    "Restored process Raw Input registrations after WebView2 setup"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "americasm::nui",
                    win32_err = err,
                    devices = snapshot.len(),
                    "RegisterRawInputDevices restore failed after WebView2 setup"
                );
            }
        }
    }

    /// Custom `WM_APP` messages posted to the parent game `HWND` when WebView2 intercepts
    /// unblockable escape keys (`F8` console toggle / `Shift+Esc` emergency NUI focus release).
    pub const WM_APP_NUI_F8_TOGGLE: u32 = 0x8041;
    pub const WM_APP_NUI_SHIFT_ESC: u32 = 0x8042;
    use windows_sys::core::BOOL;

    use super::{
        AssetResolver, NuiCallbackRequest, NuiHostCmd, WebView2Bridge, WebView2Config,
        encode_host_cmd_json, parse_inbound_web_message,
    };
    use crate::security::{VIRTUAL_HOST_PREFIX, VIRTUAL_HOST_SHELL_URL};

    pub const WM_APP_NUI_CMD: u32 = WM_APP + 0x4E;
    const COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL: i32 = 0;

    #[repr(C)]
    #[derive(Copy, Clone, Eq, PartialEq)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const IID_IUNKNOWN: Guid = Guid {
        data1: 0x0000_0000,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    /// `ICoreWebView2Controller2` IID `{c979903e-d4ca-4228-92eb-47ee3fa96eab}`.
    const IID_ICOREWEBVIEW2_CONTROLLER2: Guid = Guid {
        data1: 0xC979_903E,
        data2: 0xD4CA,
        data3: 0x4228,
        data4: [0x92, 0xEB, 0x47, 0xEE, 0x3F, 0xA9, 0x6E, 0xAB],
    };

    // Handler interface IIDs (WebView2.h). A `CallbackHandler` answers QueryInterface only for
    // `IUnknown` and the one IID it was created with.

    /// `ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler` `{4e8a3389-c9d8-4bd2-b6b5-124fee6cc14d}`.
    const IID_ENVIRONMENT_COMPLETED_HANDLER: Guid = Guid {
        data1: 0x4E8A_3389,
        data2: 0xC9D8,
        data3: 0x4BD2,
        data4: [0xB6, 0xB5, 0x12, 0x4F, 0xEE, 0x6C, 0xC1, 0x4D],
    };

    /// `ICoreWebView2CreateCoreWebView2ControllerCompletedHandler` `{6c4819f3-c9b7-4260-8127-c9f5bde7f68c}`.
    const IID_CONTROLLER_COMPLETED_HANDLER: Guid = Guid {
        data1: 0x6C48_19F3,
        data2: 0xC9B7,
        data3: 0x4260,
        data4: [0x81, 0x27, 0xC9, 0xF5, 0xBD, 0xE7, 0xF6, 0x8C],
    };

    /// `ICoreWebView2WebResourceRequestedEventHandler` `{ab00b74c-15f1-4646-80e8-e76341d25d71}`.
    const IID_ICOREWEBVIEW2_WEB_RESOURCE_REQUESTED_EVENT_HANDLER: Guid = Guid {
        data1: 0xAB00_B74C,
        data2: 0x15F1,
        data3: 0x4646,
        data4: [0x80, 0xE8, 0xE7, 0x63, 0x41, 0xD2, 0x5D, 0x71],
    };

    /// `ICoreWebView2NavigationStartingEventHandler` `{9adbe429-f36d-432b-9ddc-f8881fbd76e3}`.
    const IID_ICOREWEBVIEW2_NAVIGATION_STARTING_EVENT_HANDLER: Guid = Guid {
        data1: 0x9ADB_E429,
        data2: 0xF36D,
        data3: 0x432B,
        data4: [0x9D, 0xDC, 0xF8, 0x88, 0x1F, 0xBD, 0x76, 0xE3],
    };

    /// `ICoreWebView2NewWindowRequestedEventHandler` `{d4c185fe-c81c-4989-97af-2d3fa7ab5651}`.
    const IID_ICOREWEBVIEW2_NEW_WINDOW_REQUESTED_EVENT_HANDLER: Guid = Guid {
        data1: 0xD4C1_85FE,
        data2: 0xC81C,
        data3: 0x4989,
        data4: [0x97, 0xAF, 0x2D, 0x3F, 0xA7, 0xAB, 0x56, 0x51],
    };

    /// `ICoreWebView2WebMessageReceivedEventHandler` `{57213f19-00e6-49fa-8e07-898ea01ecbd2}`.
    /// `ICoreWebView2NavigationCompletedEventHandler` `{d33a35bf-1c49-4f98-93ab-006e0533fe1c}`.
    const IID_ICOREWEBVIEW2_NAVIGATION_COMPLETED_EVENT_HANDLER: Guid = Guid {
        data1: 0xD33A_35BF,
        data2: 0x1C49,
        data3: 0x4F98,
        data4: [0x93, 0xAB, 0x00, 0x6E, 0x05, 0x33, 0xFE, 0x1C],
    };

    const IID_ICOREWEBVIEW2_WEB_MESSAGE_RECEIVED_EVENT_HANDLER: Guid = Guid {
        data1: 0x5721_3F19,
        data2: 0x00E6,
        data3: 0x49FA,
        data4: [0x8E, 0x07, 0x89, 0x8E, 0xA0, 0x1E, 0xCB, 0xD2],
    };

    /// `ICoreWebView2AcceleratorKeyPressedEventHandler` `{b29c7e28-fa79-41a8-8e44-65811c76dcb2}`.
    const IID_ICOREWEBVIEW2_ACCELERATOR_KEY_PRESSED_EVENT_HANDLER: Guid = Guid {
        data1: 0xB29C_7E28,
        data2: 0xFA79,
        data3: 0x41A8,
        data4: [0x8E, 0x44, 0x65, 0x81, 0x1C, 0x76, 0xDC, 0xB2],
    };

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct EventRegistrationToken {
        value: i64,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CoreWebView2Color {
        a: u8,
        r: u8,
        g: u8,
        b: u8,
    }

    type HResult = i32;

    // -----------------------------------------------------------------------
    // Lean vendored COM vtables matching Microsoft Edge WebView2.h ABI
    // -----------------------------------------------------------------------

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct ComPtr {
        vtbl: *const IUnknownVtbl,
    }

    unsafe fn com_release(ptr: *mut c_void) {
        if !ptr.is_null() {
            let obj = ptr as *mut ComPtr;
            unsafe {
                ((*(*obj).vtbl).release)(ptr);
            }
        }
    }

    unsafe fn com_add_ref(ptr: *mut c_void) {
        if !ptr.is_null() {
            let obj = ptr as *mut ComPtr;
            unsafe {
                ((*(*obj).vtbl).add_ref)(ptr);
            }
        }
    }

    /// Owns one COM reference and releases it when dropped (for pointers captured by handlers).
    /// Read it with [`ComRefGuard::get`] inside closures so the whole guard is captured.
    struct ComRefGuard(*mut c_void);

    impl ComRefGuard {
        fn get(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for ComRefGuard {
        fn drop(&mut self) {
            unsafe { com_release(self.0) };
        }
    }

    #[repr(C)]
    struct ICoreWebView2EnvironmentVtbl {
        base: IUnknownVtbl,
        create_controller: unsafe extern "system" fn(*mut c_void, HWND, *mut c_void) -> HResult,
        create_web_resource_response: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            i32,
            *const u16,
            *const u16,
            *mut *mut c_void,
        ) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2ControllerVtbl {
        base: IUnknownVtbl,
        get_is_visible: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> HResult,
        put_is_visible: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_bounds: unsafe extern "system" fn(*mut c_void, *mut RECT) -> HResult,
        put_bounds: unsafe extern "system" fn(*mut c_void, RECT) -> HResult,
        get_zoom_factor: *const c_void,
        put_zoom_factor: *const c_void,
        add_zoom_factor_changed: *const c_void,
        remove_zoom_factor_changed: *const c_void,
        set_bounds_and_zoom_factor: *const c_void,
        move_focus: unsafe extern "system" fn(*mut c_void, i32) -> HResult,
        add_move_focus_requested: *const c_void,
        remove_move_focus_requested: *const c_void,
        add_got_focus: *const c_void,
        remove_got_focus: *const c_void,
        add_lost_focus: *const c_void,
        remove_lost_focus: *const c_void,
        add_accelerator_key_pressed: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_accelerator_key_pressed: *const c_void,
        get_parent_window: *const c_void,
        put_parent_window: *const c_void,
        notify_parent_window_position_changed: unsafe extern "system" fn(*mut c_void) -> HResult,
        close: unsafe extern "system" fn(*mut c_void) -> HResult,
        get_core_webview2: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2Controller2Vtbl {
        base: ICoreWebView2ControllerVtbl,
        get_default_background_color:
            unsafe extern "system" fn(*mut c_void, *mut CoreWebView2Color) -> HResult,
        put_default_background_color:
            unsafe extern "system" fn(*mut c_void, CoreWebView2Color) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2SettingsVtbl {
        base: IUnknownVtbl,
        get_is_script_enabled: *const c_void,
        put_is_script_enabled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_is_web_message_enabled: *const c_void,
        put_is_web_message_enabled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_are_default_script_dialogs_enabled: *const c_void,
        put_are_default_script_dialogs_enabled:
            unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_is_status_bar_enabled: *const c_void,
        put_is_status_bar_enabled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_are_dev_tools_enabled: *const c_void,
        put_are_dev_tools_enabled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_are_default_context_menus_enabled: *const c_void,
        put_are_default_context_menus_enabled:
            unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_are_host_objects_allowed: *const c_void,
        put_are_host_objects_allowed: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_is_zoom_control_enabled: *const c_void,
        put_is_zoom_control_enabled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
        get_is_built_in_error_page_enabled: *const c_void,
        put_is_built_in_error_page_enabled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2Vtbl {
        base: IUnknownVtbl,
        get_settings: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
        get_source: *const c_void,
        navigate: unsafe extern "system" fn(*mut c_void, *const u16) -> HResult,
        navigate_to_string: *const c_void,
        add_navigation_starting: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_navigation_starting: *const c_void,
        add_content_loading: *const c_void,
        remove_content_loading: *const c_void,
        add_source_changed: *const c_void,
        remove_source_changed: *const c_void,
        add_history_changed: *const c_void,
        remove_history_changed: *const c_void,
        add_navigation_completed: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_navigation_completed: *const c_void,
        add_frame_navigation_starting: *const c_void,
        remove_frame_navigation_starting: *const c_void,
        add_frame_navigation_completed: *const c_void,
        remove_frame_navigation_completed: *const c_void,
        add_script_dialog_opening: *const c_void,
        remove_script_dialog_opening: *const c_void,
        add_permission_requested: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_permission_requested: *const c_void,
        add_process_failed: *const c_void,
        remove_process_failed: *const c_void,
        add_script_to_execute_on_document_created: *const c_void,
        remove_script_to_execute_on_document_created: *const c_void,
        execute_script: *const c_void,
        capture_preview: *const c_void,
        reload: *const c_void,
        post_web_message_as_json: unsafe extern "system" fn(*mut c_void, *const u16) -> HResult,
        post_web_message_as_string: *const c_void,
        add_web_message_received: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_web_message_received: *const c_void,
        call_dev_tools_protocol_method: *const c_void,
        get_browser_process_id: *const c_void,
        get_can_go_back: *const c_void,
        get_can_go_forward: *const c_void,
        go_back: *const c_void,
        go_forward: *const c_void,
        get_dev_tools_protocol_event_receiver: *const c_void,
        stop: *const c_void,
        add_new_window_requested: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_new_window_requested: *const c_void,
        add_document_title_changed: *const c_void,
        remove_document_title_changed: *const c_void,
        get_document_title: *const c_void,
        add_host_object_to_script: *const c_void,
        remove_host_object_from_script: *const c_void,
        open_dev_tools_window: *const c_void,
        add_contains_full_screen_element_changed: *const c_void,
        remove_contains_full_screen_element_changed: *const c_void,
        get_contains_full_screen_element: *const c_void,
        add_web_resource_requested: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_web_resource_requested: *const c_void,
        add_web_resource_requested_filter:
            unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HResult,
        remove_web_resource_requested_filter: *const c_void,
    }

    // Compile-time ABI guards matching official Microsoft Edge WebView2.h vtable indices.
    const _: () = {
        const PTR: usize = std::mem::size_of::<*const c_void>();
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, get_settings) == 3 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, navigate) == 5 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, add_navigation_starting) == 7 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, add_navigation_completed) == 15 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, post_web_message_as_json) == 32 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, add_web_message_received) == 34 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, add_new_window_requested) == 44 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, add_web_resource_requested) == 55 * PTR);
        assert!(
            std::mem::offset_of!(ICoreWebView2Vtbl, add_web_resource_requested_filter) == 57 * PTR
        );
        assert!(
            std::mem::offset_of!(ICoreWebView2ControllerVtbl, add_accelerator_key_pressed)
                == 19 * PTR
        );
        assert!(std::mem::offset_of!(ICoreWebView2ControllerVtbl, get_core_webview2) == 25 * PTR);
        assert!(
            std::mem::offset_of!(ICoreWebView2Controller2Vtbl, put_default_background_color)
                == 27 * PTR
        );
        assert!(
            std::mem::offset_of!(
                ICoreWebView2AcceleratorKeyPressedEventArgsVtbl,
                get_key_event_kind
            ) == 3 * PTR
        );
        assert!(
            std::mem::offset_of!(
                ICoreWebView2AcceleratorKeyPressedEventArgsVtbl,
                get_virtual_key
            ) == 4 * PTR
        );
        assert!(
            std::mem::offset_of!(ICoreWebView2AcceleratorKeyPressedEventArgsVtbl, put_handled)
                == 8 * PTR
        );
    };

    #[repr(C)]
    struct ICoreWebView2AcceleratorKeyPressedEventArgsVtbl {
        base: IUnknownVtbl,
        get_key_event_kind: unsafe extern "system" fn(*mut c_void, *mut i32) -> HResult,
        get_virtual_key: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
        get_key_event_lparam: *const c_void,
        get_physical_key_status: *const c_void,
        get_handled: *const c_void,
        put_handled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2WebResourceRequestVtbl {
        base: IUnknownVtbl,
        get_uri: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2WebResourceRequestedEventArgsVtbl {
        base: IUnknownVtbl,
        get_request: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
        get_response: *const c_void,
        put_response: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2WebMessageReceivedEventArgsVtbl {
        base: IUnknownVtbl,
        get_source: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
        get_web_message_as_json: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
        try_get_web_message_as_string:
            unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2NavigationStartingEventArgsVtbl {
        base: IUnknownVtbl,
        get_uri: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
        get_is_user_initiated: *const c_void,
        get_is_redirected: *const c_void,
        get_request_headers: *const c_void,
        get_cancel: *const c_void,
        put_cancel: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
    }

    /// `ICoreWebView2_4` `{20d02d59-6df2-42dc-bd06-f98a694b1302}`.
    const IID_ICOREWEBVIEW2_4: Guid = Guid {
        data1: 0x20D0_2D59,
        data2: 0x6DF2,
        data3: 0x42DC,
        data4: [0xBD, 0x06, 0xF9, 0x8A, 0x69, 0x4B, 0x13, 0x02],
    };

    /// `ICoreWebView2DownloadStartingEventHandler` `{efedc989-c396-41ca-83f7-07f845a55724}`.
    const IID_ICOREWEBVIEW2_DOWNLOAD_STARTING_EVENT_HANDLER: Guid = Guid {
        data1: 0xEFED_C989,
        data2: 0xC396,
        data3: 0x41CA,
        data4: [0x83, 0xF7, 0x07, 0xF8, 0x45, 0xA5, 0x57, 0x24],
    };

    /// `ICoreWebView2PermissionRequestedEventHandler` `{15e1c6a3-c72a-4df3-91d7-d097fbec6bfd}`.
    const IID_ICOREWEBVIEW2_PERMISSION_REQUESTED_EVENT_HANDLER: Guid = Guid {
        data1: 0x15E1_C6A3,
        data2: 0xC72A,
        data3: 0x4DF3,
        data4: [0x91, 0xD7, 0xD0, 0x97, 0xFB, 0xEC, 0x6B, 0xFD],
    };

    /// `COREWEBVIEW2_PERMISSION_STATE_DENY`.
    const COREWEBVIEW2_PERMISSION_STATE_DENY: i32 = 2;

    /// `ICoreWebView2_4` = `ICoreWebView2` + `_2` + `_3` + `_4` slots (WebView2.h order).
    #[repr(C)]
    struct ICoreWebView2_4Vtbl {
        base: ICoreWebView2Vtbl,
        add_window_close_requested: *const c_void,
        remove_window_close_requested: *const c_void,
        // ICoreWebView2_2
        add_web_resource_response_received: *const c_void,
        remove_web_resource_response_received: *const c_void,
        navigate_with_web_resource_request: *const c_void,
        add_dom_content_loaded: *const c_void,
        remove_dom_content_loaded: *const c_void,
        get_cookie_manager: *const c_void,
        get_environment: *const c_void,
        // ICoreWebView2_3
        try_suspend: *const c_void,
        resume: *const c_void,
        get_is_suspended: *const c_void,
        set_virtual_host_name_to_folder_mapping: *const c_void,
        clear_virtual_host_name_to_folder_mapping: *const c_void,
        // ICoreWebView2_4
        add_frame_created: *const c_void,
        remove_frame_created: *const c_void,
        add_download_starting: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut EventRegistrationToken,
        ) -> HResult,
        remove_download_starting: *const c_void,
    }

    #[repr(C)]
    struct ICoreWebView2DownloadStartingEventArgsVtbl {
        base: IUnknownVtbl,
        get_download_operation: *const c_void,
        get_cancel: *const c_void,
        put_cancel: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
    }

    #[repr(C)]
    struct ICoreWebView2PermissionRequestedEventArgsVtbl {
        base: IUnknownVtbl,
        get_uri: *const c_void,
        get_permission_kind: *const c_void,
        get_is_user_initiated: *const c_void,
        get_state: *const c_void,
        put_state: unsafe extern "system" fn(*mut c_void, i32) -> HResult,
    }

    // Compile-time ABI guards for the slots above (indexes from WebView2.h 1.0.2903.40).
    const _: () = {
        const PTR: usize = std::mem::size_of::<*const c_void>();
        assert!(std::mem::offset_of!(ICoreWebView2Vtbl, add_permission_requested) == 23 * PTR);
        assert!(std::mem::size_of::<ICoreWebView2Vtbl>() == 59 * PTR);
        assert!(std::mem::offset_of!(ICoreWebView2_4Vtbl, add_download_starting) == 75 * PTR);
        assert!(
            std::mem::offset_of!(ICoreWebView2DownloadStartingEventArgsVtbl, put_cancel) == 5 * PTR
        );
        assert!(
            std::mem::offset_of!(ICoreWebView2PermissionRequestedEventArgsVtbl, put_state)
                == 7 * PTR
        );
    };

    #[repr(C)]
    struct ICoreWebView2NewWindowRequestedEventArgsVtbl {
        base: IUnknownVtbl,
        get_uri: *const c_void,
        put_new_window: *const c_void,
        get_new_window: *const c_void,
        put_handled: unsafe extern "system" fn(*mut c_void, BOOL) -> HResult,
    }

    // -----------------------------------------------------------------------
    // Generic single-Invoke COM callback wrapper
    // -----------------------------------------------------------------------

    #[repr(C)]
    struct CallbackHandlerVtbl<A, B> {
        base: IUnknownVtbl,
        invoke: unsafe extern "system" fn(*mut c_void, A, B) -> HResult,
    }

    #[repr(C)]
    struct CallbackHandler<A: 'static, B: 'static> {
        vtbl: *const CallbackHandlerVtbl<A, B>,
        refs: AtomicU32,
        /// The one WebView2 handler interface this object implements (besides `IUnknown`).
        iid: Guid,
        func: Box<dyn FnMut(A, B) -> HResult>,
    }

    impl<A: 'static, B: 'static> CallbackHandler<A, B> {
        const VTBL: CallbackHandlerVtbl<A, B> = CallbackHandlerVtbl {
            base: IUnknownVtbl {
                query_interface: Self::qi,
                add_ref: Self::add_ref,
                release: Self::release,
            },
            invoke: Self::invoke,
        };

        fn into_com_ptr<F: FnMut(A, B) -> HResult + 'static>(iid: Guid, f: F) -> *mut c_void {
            let obj = Box::new(Self {
                vtbl: &Self::VTBL,
                refs: AtomicU32::new(1),
                iid,
                func: Box::new(f),
            });
            Box::into_raw(obj) as *mut c_void
        }

        unsafe extern "system" fn qi(
            this: *mut c_void,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult {
            if ppv.is_null() {
                return E_NOINTERFACE;
            }
            unsafe {
                *ppv = ptr::null_mut();
            }
            if riid.is_null() {
                return E_NOINTERFACE;
            }
            let me = unsafe { &*(this as *const Self) };
            let requested = unsafe { *riid };
            // Never claim IAgileObject, IMarshal or any other interface: they would let COM call
            // this STA-bound object from another thread or through slots it does not have.
            if requested == IID_IUNKNOWN || requested == me.iid {
                unsafe {
                    *ppv = this;
                    Self::add_ref(this);
                }
                return S_OK;
            }
            E_NOINTERFACE
        }

        unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
            let me = unsafe { &*(this as *const Self) };
            me.refs.fetch_add(1, Ordering::Relaxed) + 1
        }

        unsafe extern "system" fn release(this: *mut c_void) -> u32 {
            let me = unsafe { &*(this as *const Self) };
            let prev = me.refs.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 {
                unsafe {
                    drop(Box::from_raw(this as *mut Self));
                }
                0
            } else {
                prev - 1
            }
        }

        unsafe extern "system" fn invoke(this: *mut c_void, a: A, b: B) -> HResult {
            let me = unsafe { &mut *(this as *mut Self) };
            (me.func)(a, b)
        }
    }

    type CreateEnvWithOptionsFn = unsafe extern "system" fn(
        browser_executable_folder: *const u16,
        user_data_folder: *const u16,
        environment_options: *mut c_void,
        environment_created_handler: *mut c_void,
    ) -> HResult;

    type CreateEnvWithOptionsInternalFn = unsafe extern "system" fn(
        check_running_instance: bool,
        runtime_type: u32,
        user_data_folder: *const u16,
        environment_options: *mut c_void,
        environment_created_handler: *mut c_void,
    ) -> HResult;

    enum WebView2CreateFn {
        Loader(CreateEnvWithOptionsFn),
        DirectRuntime(CreateEnvWithOptionsInternalFn),
    }

    struct LoadedWebView2Backend {
        hmod: HMODULE,
        create_fn: WebView2CreateFn,
        description: String,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn take_cotaskmem_string(ptr: *mut u16) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while len < 128 * 1024 && unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        let s = String::from_utf16_lossy(slice);
        unsafe {
            CoTaskMemFree(ptr as *const c_void);
        }
        Some(s)
    }

    fn try_load_loader_dll(hmod: HMODULE, label: &str) -> Result<LoadedWebView2Backend, String> {
        if hmod.is_null() {
            return Err(format!("{label}: LoadLibraryExW returned null"));
        }
        let sym = b"CreateCoreWebView2EnvironmentWithOptions\0";
        let proc_addr = unsafe { GetProcAddress(hmod, sym.as_ptr()) };
        let Some(f) = proc_addr else {
            unsafe {
                FreeLibrary(hmod);
            }
            return Err(format!(
                "{label}: missing export CreateCoreWebView2EnvironmentWithOptions"
            ));
        };
        let func: CreateEnvWithOptionsFn = unsafe { std::mem::transmute(f) };
        Ok(LoadedWebView2Backend {
            hmod,
            create_fn: WebView2CreateFn::Loader(func),
            description: format!("WebView2Loader({label})"),
        })
    }

    fn load_webview2_backend(
        loader_search_dir: Option<&std::path::Path>,
    ) -> Result<LoadedWebView2Backend, String> {
        let mut reasons: Vec<String> = Vec::new();

        // 1. Try System32 explicitly (zero CWD/PATH DLL planting).
        let sys_wide = to_wide("WebView2Loader.dll");
        let sys_mod = unsafe {
            LoadLibraryExW(
                sys_wide.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if !sys_mod.is_null() {
            match try_load_loader_dll(sys_mod, "System32") {
                Ok(b) => return Ok(b),
                Err(e) => reasons.push(e),
            }
        }

        // 2. Try alongside `americasm.asi` (strictly verified absolute path).
        if let Some(asi_dir) = loader_search_dir {
            let candidate = asi_dir.join("WebView2Loader.dll");
            if super::is_verified_existing_dll(&candidate) {
                let w = to_wide(&candidate.to_string_lossy());
                let hmod = unsafe {
                    LoadLibraryExW(w.as_ptr(), ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
                };
                match try_load_loader_dll(hmod, "asi_dir") {
                    Ok(b) => return Ok(b),
                    Err(e) => reasons.push(e),
                }
            }
        }

        // 3. Try alongside current executable (strictly verified absolute path).
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let candidate = dir.join("WebView2Loader.dll");
            if super::is_verified_existing_dll(&candidate) {
                let w = to_wide(&candidate.to_string_lossy());
                let hmod = unsafe {
                    LoadLibraryExW(w.as_ptr(), ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
                };
                match try_load_loader_dll(hmod, "exe_dir") {
                    Ok(b) => return Ok(b),
                    Err(e) => reasons.push(e),
                }
            }
        }

        // 4. Direct Edge WebView2 Runtime discovery (`EmbeddedBrowserWebView.dll`).
        if let Some(rt) = super::discover_edge_webview_runtime() {
            let w = to_wide(&rt.dll_path.to_string_lossy());
            let hmod = unsafe {
                LoadLibraryExW(w.as_ptr(), ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
            };
            if hmod.is_null() {
                reasons.push(format!(
                    "EmbeddedBrowserWebView({}): LoadLibraryExW failed",
                    rt.version
                ));
            } else {
                let sym = b"CreateWebViewEnvironmentWithOptionsInternal\0";
                let proc_addr = unsafe { GetProcAddress(hmod, sym.as_ptr()) };
                if let Some(f) = proc_addr {
                    let func: CreateEnvWithOptionsInternalFn = unsafe { std::mem::transmute(f) };
                    return Ok(LoadedWebView2Backend {
                        hmod,
                        create_fn: WebView2CreateFn::DirectRuntime(func),
                        description: format!("EmbeddedBrowserWebView({})", rt.version),
                    });
                }
                unsafe {
                    FreeLibrary(hmod);
                }
                reasons.push(format!(
                    "EmbeddedBrowserWebView({}): missing export CreateWebViewEnvironmentWithOptionsInternal",
                    rt.version
                ));
            }
        } else {
            reasons.push("EdgeWebView runtime not found in ProgramFiles/LocalAppData".to_owned());
        }

        Err(format!(
            "WebView2 backend unavailable ({})",
            reasons.join("; ")
        ))
    }

    struct StaRuntime {
        child_hwnd: HWND,
        parent_hwnd: HWND,
        allow_devtools: bool,
        resolver: AssetResolver,
        cb_tx: Sender<NuiCallbackRequest>,
        env: *mut c_void,
        controller: *mut c_void,
        webview: *mut c_void,
        pending_cmds: Vec<NuiHostCmd>,
        /// `__host__.html` finished loading. Messages posted before that are dropped by WebView2
        /// (they reach the old blank document), so commands wait in `pending_cmds` until then.
        shell_ready: bool,
        cmd_rx: Receiver<NuiHostCmd>,
        focused: bool,
        raw_input_snapshot: super::RawInputSnapshot,
        /// The host floats over the game as a click-through top-level popup while the NUI is
        /// unfocused (default; `AMERICASM_NUI_HOST=child` keeps the old always-child host).
        ///
        /// Why: a child window owned by another thread attaches its input queue to the game
        /// window's thread, and WebView2 adds Edge's own cross-process windows under it, so the
        /// game window shared one input queue with the Edge browser and GPU processes. Live, the
        /// mouse camera then skipped 16% of frames and lost 3% of the mouse movement (4% and none
        /// without the NUI). A focused NUI docks back as a child, where Win32 keyboard focus works
        /// as before; mouse look does not run while it is focused.
        toplevel: bool,
        /// The host is currently the game window's child (always when `!toplevel`).
        docked: bool,
        /// Undocked host currently shown (it hides while the game is minimised or in the background).
        shown: bool,
        /// Last screen rect the undocked host was placed at: `[x, y, w, h]`.
        last_place: Option<[i32; 4]>,
    }

    impl Drop for StaRuntime {
        fn drop(&mut self) {
            if !self.controller.is_null() {
                unsafe {
                    let vtbl = *(self.controller as *const *const ICoreWebView2ControllerVtbl);
                    ((*vtbl).close)(self.controller);
                    com_release(self.controller);
                }
                self.controller = ptr::null_mut();
            }
            if !self.webview.is_null() {
                unsafe {
                    com_release(self.webview);
                }
                self.webview = ptr::null_mut();
            }
            if !self.env.is_null() {
                unsafe {
                    com_release(self.env);
                }
                self.env = ptr::null_mut();
            }
        }
    }

    impl StaRuntime {
        fn apply_window_focus_style(&mut self, focused: bool) {
            if focused && self.toplevel {
                self.set_docked(true);
            }
            self.apply_focus_style_inner(focused);
            if !focused && self.toplevel {
                self.set_docked(false);
            }
        }

        /// Moves the host between "child of the game window" (focused NUI) and "click-through
        /// top-level popup over it" (unfocused), see [`StaRuntime::toplevel`].
        fn set_docked(&mut self, dock: bool) {
            if self.docked == dock || self.child_hwnd.is_null() || self.parent_hwnd.is_null() {
                return;
            }
            const WS_POPUP: u32 = 0x8000_0000;
            const GWL_STYLE: i32 = -16;
            // Layered child windows need a Windows 8 manifest the host exe may lack, so the
            // layered bit is only set while the host is a top-level popup.
            const WS_EX_LAYERED: isize = 0x0008_0000;
            let host = self.child_hwnd;
            unsafe {
                if IsWindow(self.parent_hwnd) == 0 {
                    return;
                }
                let style = GetWindowLongPtrW(host, GWL_STYLE) as u32;
                if dock {
                    let _ = SetWindowPos(
                        host,
                        HWND_NOTOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                    let ex = GetWindowLongPtrW(host, GWL_EXSTYLE);
                    SetWindowLongPtrW(host, GWL_EXSTYLE, ex & !WS_EX_LAYERED);
                    // SetParent docs: set WS_CHILD before parenting a former top-level window.
                    SetWindowLongPtrW(
                        host,
                        GWL_STYLE,
                        ((style & !WS_POPUP) | WS_CHILD | WS_CLIPSIBLINGS) as i32 as isize,
                    );
                    let _ = SetParent(host, self.parent_hwnd);
                } else {
                    // ...and clear it after un-parenting.
                    let _ = SetParent(host, ptr::null_mut());
                    SetWindowLongPtrW(
                        host,
                        GWL_STYLE,
                        ((style & !(WS_CHILD | WS_CLIPSIBLINGS)) | WS_POPUP) as i32 as isize,
                    );
                    let ex = GetWindowLongPtrW(host, GWL_EXSTYLE);
                    SetWindowLongPtrW(host, GWL_EXSTYLE, ex | WS_EX_LAYERED);
                    // LWA_ALPHA, fully opaque: per-pixel transparency comes from WebView2.
                    SetLayeredWindowAttributes(host, 0, 255, 0x2);
                }
            }
            self.docked = dock;
            self.shown = true;
            self.last_place = None;
            unsafe {
                let _ = ShowWindow(host, SW_SHOWNOACTIVATE);
            }
            self.apply_resize(0, 0);
        }

        /// Timer tick for the undocked host: follow the game window's client area, stay above
        /// it, and hide while the game is minimised or another app is in front.
        fn follow_game_window(&mut self) {
            if !self.toplevel
                || self.docked
                || self.child_hwnd.is_null()
                || self.parent_hwnd.is_null()
            {
                return;
            }
            let (host, game) = (self.child_hwnd, self.parent_hwnd);
            unsafe {
                if IsWindow(game) == 0 {
                    return;
                }
                let fg = GetForegroundWindow();
                let show =
                    IsWindowVisible(game) != 0 && IsIconic(game) == 0 && (fg == game || fg == host);
                if show != self.shown {
                    self.shown = show;
                    let _ = ShowWindow(host, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
                    if show {
                        let _ = SetWindowPos(
                            host,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                        );
                    }
                }
                if !show {
                    return;
                }
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetClientRect(game, &mut rc) == 0 {
                    return;
                }
                let origin = toplevel_origin(game);
                let place = [
                    origin[0],
                    origin[1],
                    (rc.right - rc.left).max(1),
                    (rc.bottom - rc.top).max(1),
                ];
                if self.last_place == Some(place) {
                    return;
                }
                self.last_place = Some(place);
                let _ = SetWindowPos(
                    host,
                    HWND_TOPMOST,
                    place[0],
                    place[1],
                    place[2],
                    place[3],
                    SWP_NOACTIVATE,
                );
                if !self.controller.is_null() {
                    let vtbl = *(self.controller as *const *const ICoreWebView2ControllerVtbl);
                    let _ = ((*vtbl).put_bounds)(
                        self.controller,
                        RECT {
                            left: 0,
                            top: 0,
                            right: place[2],
                            bottom: place[3],
                        },
                    );
                    let _ = ((*vtbl).notify_parent_window_position_changed)(self.controller);
                }
            }
        }

        fn apply_focus_style_inner(&mut self, focused: bool) {
            self.focused = focused;
            if self.child_hwnd.is_null() {
                return;
            }
            unsafe {
                let cur = GetWindowLongPtrW(self.child_hwnd, GWL_EXSTYLE);
                let click_through = (WS_EX_TRANSPARENT | WS_EX_NOACTIVATE) as isize;
                let next = if focused {
                    cur & !click_through
                } else {
                    cur | click_through
                };
                if next != cur {
                    SetWindowLongPtrW(self.child_hwnd, GWL_EXSTYLE, next);
                    SetWindowPos(
                        self.child_hwnd,
                        ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                    );
                }
                // Keep the WebView2 child window disabled whenever unfocused so its internal
                // Chromium child HWND can never steal Win32 keyboard focus from the game/overlay.
                let _ = EnableWindow(self.child_hwnd, BOOL::from(focused));
                // A focused NUI page needs Win32 keyboard focus too, or its own Enter / Esc
                // handlers never fire (the welcome card stayed open on Enter).
                if focused && !self.controller.is_null() {
                    let vtbl = *(self.controller as *const *const ICoreWebView2ControllerVtbl);
                    // COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC
                    let _ = ((*vtbl).move_focus)(self.controller, 0);
                }
                // Hand Win32 keyboard focus back to the game, so a released NUI never keeps the
                // keyboard.
                if !focused && !self.parent_hwnd.is_null() {
                    let cur_focus = GetFocus();
                    if !cur_focus.is_null()
                        && (cur_focus == self.child_hwnd
                            || IsChild(self.child_hwnd, cur_focus) != 0)
                    {
                        let _ = SetFocus(self.parent_hwnd);
                    }
                }
            }
        }

        fn apply_resize(&mut self, width: u32, height: u32) {
            if self.toplevel && !self.docked {
                // The undocked host always covers the game window's client area.
                self.last_place = None;
                self.follow_game_window();
                return;
            }
            let (w, h) = if width > 0 && height > 0 {
                (width as i32, height as i32)
            } else {
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if !self.parent_hwnd.is_null()
                    && unsafe { GetClientRect(self.parent_hwnd, &mut rc) } != 0
                {
                    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
                } else {
                    return;
                }
            };
            if !self.child_hwnd.is_null() {
                unsafe {
                    SetWindowPos(
                        self.child_hwnd,
                        ptr::null_mut(),
                        0,
                        0,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
            }
            if !self.controller.is_null() {
                unsafe {
                    let vtbl = *(self.controller as *const *const ICoreWebView2ControllerVtbl);
                    let _ = ((*vtbl).put_bounds)(
                        self.controller,
                        RECT {
                            left: 0,
                            top: 0,
                            right: w,
                            bottom: h,
                        },
                    );
                    let _ = ((*vtbl).notify_parent_window_position_changed)(self.controller);
                }
            }
        }

        fn post_json(&self, json: &str) {
            if self.webview.is_null() {
                return;
            }
            let wide = to_wide(json);
            unsafe {
                let vtbl = *(self.webview as *const *const ICoreWebView2Vtbl);
                let _ = ((*vtbl).post_web_message_as_json)(self.webview, wide.as_ptr());
            }
        }

        fn execute_cmd(&mut self, cmd: NuiHostCmd) -> bool {
            match &cmd {
                NuiHostCmd::Shutdown => {
                    if !self.child_hwnd.is_null() {
                        unsafe {
                            let _ = DestroyWindow(self.child_hwnd);
                        }
                    }
                    return false;
                }
                NuiHostCmd::Resize { width, height } => {
                    self.apply_resize(*width, *height);
                    return true;
                }
                NuiHostCmd::SetFocus { has_focus, .. } => {
                    self.apply_window_focus_style(*has_focus);
                }
                _ => {}
            }
            if self.webview.is_null() || !self.shell_ready {
                if self.pending_cmds.len() < 512 {
                    self.pending_cmds.push(cmd);
                }
                return true;
            }
            if let Some(json) = encode_host_cmd_json(&cmd) {
                self.post_json(&json);
            }
            true
        }

        fn drain_commands(&mut self) -> bool {
            let mut batch = Vec::new();
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                batch.push(cmd);
            }
            for cmd in batch {
                if !self.execute_cmd(cmd) {
                    return false;
                }
            }
            true
        }

        fn flush_pending_after_ready(&mut self) {
            let pending = std::mem::take(&mut self.pending_cmds);
            for cmd in pending {
                let _ = self.execute_cmd(cmd);
            }
        }
    }

    thread_local! {
        static TLS_STA: RefCell<Option<Rc<RefCell<StaRuntime>>>> = const { RefCell::new(None) };
    }

    const FOLLOW_TIMER_ID: usize = 0x4E55;
    const WM_TIMER: u32 = 0x0113;
    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const HWND_TOPMOST: HWND = -1isize as HWND;
    const HWND_NOTOPMOST: HWND = -2isize as HWND;

    /// Screen position of `parent`'s client-area origin (where the undocked host goes).
    fn toplevel_origin(parent: HWND) -> [i32; 2] {
        let mut pt = [0i32; 2];
        if !parent.is_null() {
            unsafe {
                ClientToScreen(parent, &mut pt);
            }
        }
        pt
    }

    unsafe extern "system" fn sta_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_APP_NUI_CMD => {
                TLS_STA.with(|cell| {
                    if let Some(rt) = cell.borrow().as_ref() {
                        let _ = rt.borrow_mut().drain_commands();
                    }
                });
                0
            }
            WM_TIMER if wparam == FOLLOW_TIMER_ID => {
                TLS_STA.with(|cell| {
                    if let Some(rt) = cell.borrow().as_ref()
                        && let Ok(mut rt) = rt.try_borrow_mut()
                    {
                        rt.follow_game_window();
                    }
                });
                0
            }
            WM_CLOSE => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn setup_webview_instance(
        rt_rc: Rc<RefCell<StaRuntime>>,
        env: *mut c_void,
        controller: *mut c_void,
    ) {
        unsafe {
            com_add_ref(controller);
            let ctrl_vtbl = *(controller as *const *const ICoreWebView2ControllerVtbl);

            // Enable 0-alpha transparent hardware composition via ICoreWebView2Controller2.
            let mut ctrl2: *mut c_void = ptr::null_mut();
            if ((*ctrl_vtbl).base.query_interface)(
                controller,
                &IID_ICOREWEBVIEW2_CONTROLLER2,
                &mut ctrl2,
            ) == S_OK
                && !ctrl2.is_null()
            {
                let vtbl2 = *(ctrl2 as *const *const ICoreWebView2Controller2Vtbl);
                let _ = ((*vtbl2).put_default_background_color)(
                    ctrl2,
                    CoreWebView2Color {
                        a: 0,
                        r: 0,
                        g: 0,
                        b: 0,
                    },
                );
                com_release(ctrl2);
            }

            let mut webview: *mut c_void = ptr::null_mut();
            if ((*ctrl_vtbl).get_core_webview2)(controller, &mut webview) != S_OK
                || webview.is_null()
            {
                com_release(controller);
                return;
            }
            // `get_CoreWebView2` already returned an AddRef'd pointer; `StaRuntime::drop` releases it.

            let (allow_devtools, resolver, cb_tx) = {
                let mut rt = rt_rc.borrow_mut();
                rt.controller = controller;
                rt.webview = webview;
                rt.apply_resize(0, 0);
                (
                    rt.allow_devtools,
                    Arc::clone(&rt.resolver),
                    rt.cb_tx.clone(),
                )
            };

            let wv_vtbl = *(webview as *const *const ICoreWebView2Vtbl);

            // Harden WebView2 settings (disable context menus, status bar, zoom, error pages, devtools).
            let mut settings: *mut c_void = ptr::null_mut();
            if ((*wv_vtbl).get_settings)(webview, &mut settings) == S_OK && !settings.is_null() {
                let s_vtbl = *(settings as *const *const ICoreWebView2SettingsVtbl);
                let _ = ((*s_vtbl).put_is_script_enabled)(settings, 1);
                let _ = ((*s_vtbl).put_is_web_message_enabled)(settings, 1);
                let _ = ((*s_vtbl).put_are_default_script_dialogs_enabled)(settings, 0);
                let _ = ((*s_vtbl).put_is_status_bar_enabled)(settings, 0);
                let _ = ((*s_vtbl).put_are_dev_tools_enabled)(
                    settings,
                    if allow_devtools { 1 } else { 0 },
                );
                let _ = ((*s_vtbl).put_are_default_context_menus_enabled)(settings, 0);
                let _ = ((*s_vtbl).put_are_host_objects_allowed)(settings, 0);
                let _ = ((*s_vtbl).put_is_zoom_control_enabled)(settings, 0);
                let _ = ((*s_vtbl).put_is_built_in_error_page_enabled)(settings, 0);
                com_release(settings);
            }

            // Intercept 100% of web requests (`https://americasm-nui.local/*` AND catch-all `*`).
            let vhost_filter = to_wide("https://americasm-nui.local/*");
            let all_filter = to_wide("*");
            let _ = ((*wv_vtbl).add_web_resource_requested_filter)(
                webview,
                vhost_filter.as_ptr(),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            );
            let _ = ((*wv_vtbl).add_web_resource_requested_filter)(
                webview,
                all_filter.as_ptr(),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            );

            // WebResourceRequested handler: serve ONLY verified BLAKE3+CSP virtual-host assets.
            com_add_ref(env);
            // Released when WebView2 destroys the handler (the closure owns the guard).
            let env_guard = ComRefGuard(env);
            let res_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_WEB_RESOURCE_REQUESTED_EVENT_HANDLER,
                move |_sender, args| {
                    if args.is_null() {
                        return S_OK;
                    }
                    let env_for_req = env_guard.get();
                    let args_vtbl =
                        *(args as *const *const ICoreWebView2WebResourceRequestedEventArgsVtbl);
                    let mut req: *mut c_void = ptr::null_mut();
                    if ((*args_vtbl).get_request)(args, &mut req) != S_OK || req.is_null() {
                        return S_OK;
                    }
                    let req_vtbl = *(req as *const *const ICoreWebView2WebResourceRequestVtbl);
                    let mut uri_ptr: *mut u16 = ptr::null_mut();
                    let uri = if ((*req_vtbl).get_uri)(req, &mut uri_ptr) == S_OK {
                        take_cotaskmem_string(uri_ptr).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    com_release(req);

                    let env_vtbl = *(env_for_req as *const *const ICoreWebView2EnvironmentVtbl);
                    let mut response: *mut c_void = ptr::null_mut();
                    if uri.starts_with(VIRTUAL_HOST_PREFIX)
                        && let Ok(asset) = (resolver)(&uri)
                    {
                        let stream =
                            SHCreateMemStream(asset.body.as_ptr(), asset.body.len() as u32);
                        // Sandboxed frames have an opaque origin, so their CORS-mode loads (fonts) need
                        // an explicit allow. Every virtual-host asset is public resource data.
                        let headers = format!(
                            "Content-Type: {}\r\nContent-Security-Policy: {}\r\nX-Content-Type-Options: {}\r\nReferrer-Policy: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *",
                            asset.content_type,
                            asset.csp_header,
                            asset.x_content_type_options,
                            asset.referrer_policy
                        );
                        let ok_reason = to_wide("OK");
                        let headers_w = to_wide(&headers);
                        let hr = ((*env_vtbl).create_web_resource_response)(
                            env_for_req,
                            stream,
                            200,
                            ok_reason.as_ptr(),
                            headers_w.as_ptr(),
                            &mut response,
                        );
                        if !stream.is_null() {
                            com_release(stream);
                        }
                        if hr == S_OK && !response.is_null() {
                            let _ = ((*args_vtbl).put_response)(args, response);
                            com_release(response);
                        }
                    } else {
                        let forbidden = to_wide("Forbidden");
                        let headers_w =
                            to_wide("Content-Type: text/plain\r\nX-Content-Type-Options: nosniff");
                        let hr = ((*env_vtbl).create_web_resource_response)(
                            env_for_req,
                            ptr::null_mut(),
                            403,
                            forbidden.as_ptr(),
                            headers_w.as_ptr(),
                            &mut response,
                        );
                        if hr == S_OK && !response.is_null() {
                            let _ = ((*args_vtbl).put_response)(args, response);
                            com_release(response);
                        }
                    }
                    S_OK
                },
            );
            let mut tok = EventRegistrationToken { value: 0 };
            let _ = ((*wv_vtbl).add_web_resource_requested)(webview, res_handler, &mut tok);
            com_release(res_handler);

            // NavigationStarting handler: hard-cancel any non-virtual-host navigation.
            let nav_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_NAVIGATION_STARTING_EVENT_HANDLER,
                move |_sender, args| {
                    if args.is_null() {
                        return S_OK;
                    }
                    let args_vtbl =
                        *(args as *const *const ICoreWebView2NavigationStartingEventArgsVtbl);
                    let mut uri_ptr: *mut u16 = ptr::null_mut();
                    let allowed = if ((*args_vtbl).get_uri)(args, &mut uri_ptr) == S_OK {
                        take_cotaskmem_string(uri_ptr)
                            .is_some_and(|u| u.starts_with(VIRTUAL_HOST_PREFIX))
                    } else {
                        false
                    };
                    if !allowed {
                        let _ = ((*args_vtbl).put_cancel)(args, 1);
                    }
                    S_OK
                },
            );
            let _ = ((*wv_vtbl).add_navigation_starting)(webview, nav_handler, &mut tok);
            com_release(nav_handler);

            // NewWindowRequested handler: unconditionally block all popups.
            let popup_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_NEW_WINDOW_REQUESTED_EVENT_HANDLER,
                move |_sender, args| {
                    if !args.is_null() {
                        let args_vtbl =
                            *(args as *const *const ICoreWebView2NewWindowRequestedEventArgsVtbl);
                        let _ = ((*args_vtbl).put_handled)(args, 1);
                    }
                    S_OK
                },
            );
            let _ = ((*wv_vtbl).add_new_window_requested)(webview, popup_handler, &mut tok);
            com_release(popup_handler);

            // PermissionRequested: deny every permission (mic, camera, geolocation, clipboard...).
            let perm_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_PERMISSION_REQUESTED_EVENT_HANDLER,
                move |_sender, args| {
                    if !args.is_null() {
                        let args_vtbl =
                            *(args as *const *const ICoreWebView2PermissionRequestedEventArgsVtbl);
                        let _ = ((*args_vtbl).put_state)(args, COREWEBVIEW2_PERMISSION_STATE_DENY);
                    }
                    S_OK
                },
            );
            let _ = ((*wv_vtbl).add_permission_requested)(webview, perm_handler, &mut tok);
            com_release(perm_handler);

            // DownloadStarting (ICoreWebView2_4): cancel every download. blob:/data: links bypass
            // WebResourceRequested and CSP and would otherwise land in the user's Downloads folder.
            let mut wv4: *mut c_void = ptr::null_mut();
            if ((*wv_vtbl).base.query_interface)(webview, &IID_ICOREWEBVIEW2_4, &mut wv4) == S_OK
                && !wv4.is_null()
            {
                let wv4_vtbl = *(wv4 as *const *const ICoreWebView2_4Vtbl);
                let download_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                    IID_ICOREWEBVIEW2_DOWNLOAD_STARTING_EVENT_HANDLER,
                    move |_sender, args| {
                        if !args.is_null() {
                            let args_vtbl =
                                *(args as *const *const ICoreWebView2DownloadStartingEventArgsVtbl);
                            let _ = ((*args_vtbl).put_cancel)(args, 1);
                        }
                        S_OK
                    },
                );
                let _ = ((*wv4_vtbl).add_download_starting)(wv4, download_handler, &mut tok);
                com_release(download_handler);
                com_release(wv4);
            }

            // WebMessageReceived handler: verify origin + XSS + bounds and forward to mpsc.
            let msg_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_WEB_MESSAGE_RECEIVED_EVENT_HANDLER,
                move |_sender, args| {
                    if args.is_null() {
                        return S_OK;
                    }
                    let args_vtbl =
                        *(args as *const *const ICoreWebView2WebMessageReceivedEventArgsVtbl);
                    let mut src_ptr: *mut u16 = ptr::null_mut();
                    let origin = if ((*args_vtbl).get_source)(args, &mut src_ptr) == S_OK {
                        take_cotaskmem_string(src_ptr).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let origin_only = super::inbound_message_origin(&origin);
                    let mut msg_ptr: *mut u16 = ptr::null_mut();
                    let raw = if ((*args_vtbl).try_get_web_message_as_string)(args, &mut msg_ptr)
                        == S_OK
                        || ((*args_vtbl).get_web_message_as_json)(args, &mut msg_ptr) == S_OK
                    {
                        take_cotaskmem_string(msg_ptr).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    if let Ok(req) = parse_inbound_web_message(origin_only, &raw) {
                        let _ = cb_tx.send(req);
                    }
                    S_OK
                },
            );
            let _ = ((*wv_vtbl).add_web_message_received)(webview, msg_handler, &mut tok);
            com_release(msg_handler);

            // AcceleratorKeyPressed handler: intercept unblockable F8 (console toggle) and
            // Shift+Esc (emergency NUI focus release) even when WebView2 child HWND holds focus!
            let parent_hwnd_for_keys = rt_rc.borrow().parent_hwnd;
            let accel_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_ACCELERATOR_KEY_PRESSED_EVENT_HANDLER,
                move |_sender, args| {
                    if args.is_null() {
                        return S_OK;
                    }
                    let args_vtbl =
                        *(args as *const *const ICoreWebView2AcceleratorKeyPressedEventArgsVtbl);
                    let mut kind: i32 = -1;
                    let mut vk: u32 = 0;
                    if ((*args_vtbl).get_key_event_kind)(args, &mut kind) == S_OK
                        && ((*args_vtbl).get_virtual_key)(args, &mut vk) == S_OK
                        && (kind == 0 || kind == 2)
                    {
                        const VK_F8: u32 = 0x77;
                        const VK_ESCAPE: u32 = 0x1B;
                        const VK_SHIFT: i32 = 0x10;
                        if vk == VK_F8 {
                            let _ = ((*args_vtbl).put_handled)(args, 1);
                            if !parent_hwnd_for_keys.is_null() {
                                let _ =
                                    PostMessageW(parent_hwnd_for_keys, WM_APP_NUI_F8_TOGGLE, 0, 0);
                            }
                        } else if vk == VK_ESCAPE && (GetKeyState(VK_SHIFT) as u16 & 0x8000) != 0 {
                            let _ = ((*args_vtbl).put_handled)(args, 1);
                            if !parent_hwnd_for_keys.is_null() {
                                let _ =
                                    PostMessageW(parent_hwnd_for_keys, WM_APP_NUI_SHIFT_ESC, 0, 0);
                            }
                        }
                    }
                    S_OK
                },
            );
            let _ = ((*ctrl_vtbl).add_accelerator_key_pressed)(controller, accel_handler, &mut tok);
            com_release(accel_handler);

            // Frame mounts, focus and resource messages queued so far (and any sent while the
            // shell loads) are delivered once `__host__.html` has loaded and its script listens.
            let nav_handler = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_ICOREWEBVIEW2_NAVIGATION_COMPLETED_EVENT_HANDLER,
                move |_sender, _args| {
                    TLS_STA.with(|cell| {
                        if let Some(rt) = cell.borrow().as_ref()
                            && let Ok(mut rt) = rt.try_borrow_mut()
                        {
                            rt.shell_ready = true;
                            rt.flush_pending_after_ready();
                        }
                    });
                    S_OK
                },
            );
            let _ = ((*wv_vtbl).add_navigation_completed)(webview, nav_handler, &mut tok);
            com_release(nav_handler);

            let _ = ((*ctrl_vtbl).put_is_visible)(controller, 1);
            let shell_url = to_wide(VIRTUAL_HOST_SHELL_URL);
            let _ = ((*wv_vtbl).navigate)(webview, shell_url.as_ptr());
            let raw_input_snapshot = rt_rc.borrow().raw_input_snapshot.clone();
            restore_process_raw_input(&raw_input_snapshot);
        }
    }

    pub fn spawn_webview2_sta(
        config: WebView2Config,
        resolver: AssetResolver,
    ) -> Result<WebView2Bridge, String> {
        if !super::is_valid_window(config.parent_hwnd) {
            return Err("invalid parent HWND for WebView2".to_owned());
        }
        // Fail fast before spawning a thread if neither WebView2Loader.dll nor EdgeWebView runtime is available.
        let probe = load_webview2_backend(config.loader_search_dir.as_deref())?;
        let backend_description = probe.description.clone();
        unsafe {
            FreeLibrary(probe.hmod);
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<NuiHostCmd>();
        let (cb_tx, cb_rx) = mpsc::channel::<NuiCallbackRequest>();
        let sta_hwnd_slot = Arc::new(AtomicIsize::new(0));
        let sta_hwnd_bg = Arc::clone(&sta_hwnd_slot);

        let handle = thread::Builder::new()
            .name("americasm-nui-sta".to_owned())
            .spawn(move || {
                let hr_com =
                    unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
                let com_inited = hr_com >= 0;

                let loaded = match load_webview2_backend(config.loader_search_dir.as_deref()) {
                    Ok(b) => b,
                    Err(_err) => {
                        if com_inited {
                            unsafe { CoUninitialize() };
                        }
                        return;
                    }
                };
                let loader_mod = loaded.hmod;
                let _loaded_desc = loaded.description;

                let _ = std::fs::create_dir_all(&config.user_data_folder);
                let class_name = to_wide("AmericasmNuiHostWnd");
                let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(sta_wndproc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinstance,
                    hIcon: ptr::null_mut(),
                    hCursor: ptr::null_mut(),
                    hbrBackground: ptr::null_mut(),
                    lpszMenuName: ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                };
                unsafe {
                    RegisterClassW(&wc);
                }

                let parent_hwnd = config.parent_hwnd as HWND;
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 1280,
                    bottom: 720,
                };
                unsafe {
                    let _ = GetClientRect(parent_hwnd, &mut rc);
                }
                let w = (rc.right - rc.left).max(1);
                let h = (rc.bottom - rc.top).max(1);

                // Snapshot process Raw Input registrations right before creating the WebView2
                // child HWND / controller so NUI never steals raw mouse camera look from the game.
                let raw_input_snapshot = capture_process_raw_input();

                // Default: start as the click-through top-level popup (see `StaRuntime::toplevel`).
                let toplevel = std::env::var("AMERICASM_NUI_HOST").as_deref() != Ok("child");
                let child_hwnd = if toplevel {
                    // WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP
                    // | WS_EX_NOPARENTNOTIFY
                    const EX_TOPLEVEL: u32 =
                        0x0008_0000 | 0x0000_0080 | 0x0000_0008 | 0x0020_0000 | 0x0000_0004;
                    const WS_POPUP: u32 = 0x8000_0000;
                    let origin = toplevel_origin(parent_hwnd);
                    let hwnd = unsafe {
                        CreateWindowExW(
                            WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | EX_TOPLEVEL,
                            class_name.as_ptr(),
                            ptr::null(),
                            WS_POPUP | WS_VISIBLE | WS_DISABLED,
                            origin[0],
                            origin[1],
                            w,
                            h,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            hinstance,
                            ptr::null(),
                        )
                    };
                    if !hwnd.is_null() {
                        // LWA_ALPHA, fully opaque: per-pixel transparency comes from WebView2.
                        // The timer keeps the popup on the game window (`follow_game_window`).
                        unsafe {
                            SetLayeredWindowAttributes(hwnd, 0, 255, 0x2);
                            SetTimer(hwnd, FOLLOW_TIMER_ID, 100, ptr::null());
                        }
                    }
                    hwnd
                } else {
                    unsafe {
                        CreateWindowExW(
                            WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                            class_name.as_ptr(),
                            ptr::null(),
                            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_DISABLED,
                            0,
                            0,
                            w,
                            h,
                            parent_hwnd,
                            ptr::null_mut(),
                            hinstance,
                            ptr::null(),
                        )
                    }
                };
                if child_hwnd.is_null() {
                    restore_process_raw_input(&raw_input_snapshot);
                    unsafe {
                        FreeLibrary(loader_mod);
                        if com_inited {
                            CoUninitialize();
                        }
                    }
                    return;
                }
                restore_process_raw_input(&raw_input_snapshot);

                sta_hwnd_bg.store(child_hwnd as isize, Ordering::Release);
                let rt_rc = Rc::new(RefCell::new(StaRuntime {
                    child_hwnd,
                    parent_hwnd,
                    allow_devtools: config.allow_devtools,
                    resolver,
                    cb_tx,
                    env: ptr::null_mut(),
                    controller: ptr::null_mut(),
                    webview: ptr::null_mut(),
                    pending_cmds: Vec::new(),
                    shell_ready: false,
                    cmd_rx,
                    focused: false,
                    raw_input_snapshot,
                    toplevel,
                    docked: !toplevel,
                    shown: true,
                    last_place: None,
                }));
                TLS_STA.with(|cell| {
                    *cell.borrow_mut() = Some(Rc::clone(&rt_rc));
                });

                let user_data_w =
                    to_wide(&PathBuf::from(&config.user_data_folder).to_string_lossy());
                let rt_for_env = Rc::clone(&rt_rc);
                let env_handler = CallbackHandler::<HResult, *mut c_void>::into_com_ptr(
                    IID_ENVIRONMENT_COMPLETED_HANDLER,
                    move |hr, env| {
                        if hr != S_OK || env.is_null() {
                            return S_OK;
                        }
                        unsafe {
                            com_add_ref(env);
                        }
                        rt_for_env.borrow_mut().env = env;
                        let rt_for_ctrl = Rc::clone(&rt_for_env);
                        let env_copy = env;
                        let ctrl_handler = CallbackHandler::<HResult, *mut c_void>::into_com_ptr(
                            IID_CONTROLLER_COMPLETED_HANDLER,
                            move |hr2, ctrl| {
                                if hr2 == S_OK && !ctrl.is_null() {
                                    setup_webview_instance(Rc::clone(&rt_for_ctrl), env_copy, ctrl);
                                }
                                S_OK
                            },
                        );
                        unsafe {
                            let env_vtbl = *(env as *const *const ICoreWebView2EnvironmentVtbl);
                            let _ = ((*env_vtbl).create_controller)(env, child_hwnd, ctrl_handler);
                            com_release(ctrl_handler);
                        }
                        S_OK
                    },
                );

                keep_nui_frames_in_process();
                let hr_env = match loaded.create_fn {
                    WebView2CreateFn::Loader(create_env) => unsafe {
                        create_env(
                            ptr::null(),
                            user_data_w.as_ptr(),
                            ptr::null_mut(),
                            env_handler,
                        )
                    },
                    WebView2CreateFn::DirectRuntime(create_env_internal) => unsafe {
                        create_env_internal(
                            true,
                            0, // Installed Edge WebView2 Runtime
                            user_data_w.as_ptr(),
                            ptr::null_mut(),
                            env_handler,
                        )
                    },
                };
                unsafe {
                    com_release(env_handler);
                }
                if hr_env != S_OK {
                    TLS_STA.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                    unsafe {
                        let _ = DestroyWindow(child_hwnd);
                        FreeLibrary(loader_mod);
                        if com_inited {
                            CoUninitialize();
                        }
                    }
                    return;
                }

                // Flush any NUI commands queued while the STA thread was creating the child HWND.
                unsafe {
                    PostMessageW(child_hwnd, WM_APP_NUI_CMD, 0, 0);
                }

                let mut msg = MSG {
                    hwnd: ptr::null_mut(),
                    message: 0,
                    wParam: 0,
                    lParam: 0,
                    time: 0,
                    pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
                };
                while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                TLS_STA.with(|cell| {
                    *cell.borrow_mut() = None;
                });
                drop(rt_rc);
                sta_hwnd_bg.store(0, Ordering::Release);
                // `loader_mod` stays loaded on purpose: in DirectRuntime mode it is
                // EmbeddedBrowserWebView.dll itself, and the runtime can still own objects and
                // threads after `Close()`. Unloading it here can crash the game on exit.
                unsafe {
                    if com_inited {
                        CoUninitialize();
                    }
                }
            })
            .map_err(|e| format!("failed to spawn americasm-nui-sta thread: {e}"))?;

        // Non-blocking return (0ms on Game Main Thread): avoids the cross-thread Win32
        // `CreateWindowExW(WS_CHILD, parent_hwnd)` <-> `tick()` deadlock on late post-world_ready
        // connects while queued commands drain automatically once `americasm-nui-sta` is ready.
        Ok(WebView2Bridge {
            cmd_tx,
            cb_rx,
            backend_description,
            sta_hwnd: sta_hwnd_slot,
            thread: Some(handle),
        })
    }

    #[cfg(test)]
    mod com_ref_guard_regression {
        use std::ffi::c_void;

        use windows_sys::Win32::Foundation::S_OK;

        use super::{CallbackHandler, ComRefGuard, Guid, IUnknownVtbl, com_add_ref, com_release};

        const IID_TEST_HANDLER: Guid = Guid {
            data1: 0x6A1D_0F42,
            data2: 0x3B7C,
            data3: 0x4E59,
            data4: [0x9C, 0x21, 0x5D, 0x88, 0x0E, 0x17, 0xA4, 0x63],
        };

        /// AddRefs `p` and returns the new count (the caller releases it again).
        fn add_ref_count(p: *mut c_void) -> u32 {
            unsafe {
                let vtbl = *(p as *const *const IUnknownVtbl);
                ((*vtbl).add_ref)(p)
            }
        }

        #[test]
        fn nui_08_captured_com_ref_is_released_when_the_handler_dies() {
            let target = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_TEST_HANDLER,
                |_sender, _args| S_OK,
            );
            unsafe { com_add_ref(target) }; // refs = 2: one is owned by the guard below
            let guard = ComRefGuard(target);
            let owner = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_TEST_HANDLER,
                move |_sender, _args| {
                    let _p = guard.get();
                    S_OK
                },
            );
            assert_eq!(
                add_ref_count(target),
                3,
                "the guard must hold its reference while the handler lives"
            );
            unsafe { com_release(target) };
            unsafe { com_release(owner) }; // handler refs 1 -> 0: drops the closure and the guard
            assert_eq!(
                add_ref_count(target),
                2,
                "dropping the handler must release the captured reference"
            );
            unsafe {
                com_release(target);
                com_release(target);
            }
        }
    }

    #[cfg(test)]
    mod com_handler_regression {
        use std::ffi::c_void;

        use windows_sys::Win32::Foundation::{E_NOINTERFACE, S_OK};

        use super::{CallbackHandler, Guid, HResult, IID_IUNKNOWN, IUnknownVtbl, com_release};

        const IID_TEST_HANDLER: Guid = Guid {
            data1: 0x1D5E_0A77,
            data2: 0x52C4,
            data3: 0x4F0B,
            data4: [0x8A, 0x3E, 0x61, 0x09, 0xD2, 0x4C, 0x7B, 0x15],
        };
        /// `IAgileObject` `{94ea2b94-e9cc-49e0-c0ff-ee64ca8f5b90}`.
        const IID_IAGILE_OBJECT: Guid = Guid {
            data1: 0x94EA_2B94,
            data2: 0xE9CC,
            data3: 0x49E0,
            data4: [0xC0, 0xFF, 0xEE, 0x64, 0xCA, 0x8F, 0x5B, 0x90],
        };
        /// `IMarshal` `{00000003-0000-0000-c000-000000000046}`.
        const IID_IMARSHAL: Guid = Guid {
            data1: 0x0000_0003,
            data2: 0x0000,
            data3: 0x0000,
            data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
        };

        fn query(obj: *mut c_void, iid: &Guid) -> (HResult, *mut c_void) {
            let mut out: *mut c_void = obj; // non-null sentinel: a refused QI must null it
            let hr = unsafe {
                let vtbl = *(obj as *const *const IUnknownVtbl);
                ((*vtbl).query_interface)(obj, iid, &mut out)
            };
            (hr, out)
        }

        #[test]
        fn nui_07_qi_answers_only_iunknown_and_the_handler_iid() {
            let obj = CallbackHandler::<*mut c_void, *mut c_void>::into_com_ptr(
                IID_TEST_HANDLER,
                |_sender, _args| S_OK,
            );
            for refused in [IID_IAGILE_OBJECT, IID_IMARSHAL] {
                let (hr, out) = query(obj, &refused);
                assert_eq!(hr, E_NOINTERFACE);
                assert!(out.is_null());
            }
            for accepted in [IID_IUNKNOWN, IID_TEST_HANDLER] {
                let (hr, out) = query(obj, &accepted);
                assert_eq!(hr, S_OK);
                assert_eq!(out, obj);
                unsafe { com_release(out) };
            }
            unsafe { com_release(obj) };
        }
    }
}

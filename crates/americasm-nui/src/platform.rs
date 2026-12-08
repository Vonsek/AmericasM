//! Windows WebView2 runtime detection and zero-copy transparent child-HWND overlay surface
//! metadata with graceful no-op fallback when WebView2 is unavailable or in headless tests.
//!
//! Contains **zero** `unsafe` code; all Win32 / COM FFI is isolated in [`crate::webview2`].

use crate::webview2;

/// Detected NUI rendering backend mode.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NuiBackendMode {
    /// WebView2 Edge runtime detected & transparent composition child HWND ready (0 ms game render cost).
    WebView2DirectComposition,
    /// Headless or WebView2 runtime unavailable — safe no-op fallback (D3D12 overlay & F8 console still work!).
    HeadlessFallback,
}

/// Probes whether Microsoft Edge WebView2 runtime / `WebView2Loader.dll` is present on this host.
pub fn detect_webview2_runtime() -> bool {
    #[cfg(windows)]
    {
        // Check standard system-wide & per-user Edge WebView2 runtime directories without spawning processes.
        let candidates = [
            std::env::var_os("ProgramFiles(x86)")
                .map(|p| std::path::PathBuf::from(p).join(r"Microsoft\EdgeWebView\Application")),
            std::env::var_os("ProgramFiles")
                .map(|p| std::path::PathBuf::from(p).join(r"Microsoft\EdgeWebView\Application")),
            std::env::var_os("LOCALAPPDATA")
                .map(|p| std::path::PathBuf::from(p).join(r"Microsoft\EdgeWebView\Application")),
        ];
        for dir in candidates.into_iter().flatten() {
            if dir.is_dir() {
                return true;
            }
        }
        // Probe `WebView2Loader.dll` strictly from System32 as a datafile (zero CWD/PATH DLL
        // planting and zero `DllMain` execution).
        probe_system32_dll_datafile("WebView2Loader.dll")
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Safely probes whether `dll_name` exists in `%SystemRoot%\System32` without searching CWD/PATH
/// and without executing `DllMain` (`LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_AS_DATAFILE`).
pub fn probe_system32_dll_datafile(dll_name: &str) -> bool {
    webview2::probe_system32_dll_datafile(dll_name)
}

/// Platform overlay host handle (holds attached game HWND & visibility state; zero render-thread locks).
#[derive(Clone, Debug)]
pub struct OverlaySurface {
    pub backend: NuiBackendMode,
    pub parent_hwnd: usize,
    pub visible: bool,
    pub input_transparent: bool,
    pub width: u32,
    pub height: u32,
}

impl OverlaySurface {
    /// Creates a headless no-op surface (always safe in unit tests & non-Windows environments).
    pub fn headless() -> Self {
        Self {
            backend: NuiBackendMode::HeadlessFallback,
            parent_hwnd: 0,
            visible: false,
            input_transparent: true,
            width: 0,
            height: 0,
        }
    }

    /// Attempts to attach to a Windows game `HWND`. Falls back cleanly to [`NuiBackendMode::HeadlessFallback`]
    /// if `parent_hwnd == 0`, the window handle is invalid, or the WebView2 runtime is not installed.
    pub fn attach_to_hwnd(parent_hwnd: usize) -> Self {
        if parent_hwnd == 0 || !detect_webview2_runtime() || !webview2::is_valid_window(parent_hwnd) {
            return Self::headless();
        }
        Self {
            backend: NuiBackendMode::WebView2DirectComposition,
            parent_hwnd,
            visible: false,
            input_transparent: true,
            width: 0,
            height: 0,
        }
    }

    /// Updates visibility & click-through input routing (when unfocused, `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`).
    pub fn apply_focus_state(&mut self, visible: bool, has_focus: bool) {
        self.visible = visible;
        self.input_transparent = !visible || !has_focus;
    }

    /// Updates tracked viewport dimensions after `WM_SIZE` / `WM_MOVE`.
    pub fn set_size(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
    }
}

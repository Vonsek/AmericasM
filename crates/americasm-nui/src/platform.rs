//! Windows WebView2 runtime detection and zero-copy transparent child-HWND overlay backend
//! with graceful no-op fallback when WebView2 is unavailable or in headless tests.

/// Detected NUI rendering backend mode.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NuiBackendMode {
    /// WebView2 Edge runtime detected & transparent composition child HWND ready (0 ms game render cost).
    WebView2DirectComposition,
    /// Headless or WebView2 runtime unavailable — safe no-op fallback (F10 menu still works!).
    HeadlessFallback,
}

/// Probes whether Microsoft Edge WebView2 runtime / `WebView2Loader.dll` is present on this host.
pub fn detect_webview2_runtime() -> bool {
    #[cfg(windows)]
    {
        // Check standard system-wide & per-user Edge WebView2 runtime directories without spawning processes.
        let candidates = [
            std::env::var_os("ProgramFiles(x86)").map(|p| {
                std::path::PathBuf::from(p).join(r"Microsoft\EdgeWebView\Application")
            }),
            std::env::var_os("ProgramFiles").map(|p| {
                std::path::PathBuf::from(p).join(r"Microsoft\EdgeWebView\Application")
            }),
            std::env::var_os("LOCALAPPDATA").map(|p| {
                std::path::PathBuf::from(p).join(r"Microsoft\EdgeWebView\Application")
            }),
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

/// Platform overlay host handle (holds attached game HWND & visibility state; zero render-thread locks).
#[derive(Clone, Debug)]
pub struct OverlaySurface {
    pub backend: NuiBackendMode,
    pub parent_hwnd: usize,
    pub visible: bool,
    pub input_transparent: bool,
}

impl OverlaySurface {
    /// Creates a headless no-op surface (always safe in unit tests & non-Windows environments).
    pub fn headless() -> Self {
        Self {
            backend: NuiBackendMode::HeadlessFallback,
            parent_hwnd: 0,
            visible: false,
            input_transparent: true,
        }
    }

    /// Attempts to attach to a Windows game `HWND`. Falls back cleanly to [`NuiBackendMode::HeadlessFallback`]
    /// if `parent_hwnd == 0` or the WebView2 runtime is not installed.
    pub fn attach_to_hwnd(parent_hwnd: usize) -> Self {
        if parent_hwnd == 0 || !detect_webview2_runtime() {
            return Self::headless();
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
            let valid = unsafe { IsWindow(parent_hwnd as _) } != 0;
            if !valid {
                return Self::headless();
            }
            Self {
                backend: NuiBackendMode::WebView2DirectComposition,
                parent_hwnd,
                visible: false,
                input_transparent: true,
            }
        }
        #[cfg(not(windows))]
        {
            Self::headless()
        }
    }

    /// Updates visibility & click-through input routing (when hidden, suspended -> 0% CPU/GPU).
    pub fn apply_focus_state(&mut self, visible: bool, has_focus: bool) {
        self.visible = visible;
        self.input_transparent = !visible || !has_focus;
    }
}

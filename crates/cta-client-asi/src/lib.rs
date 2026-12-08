//! Standalone host-agnostic Rust `.asi` / `.dll` multiplayer client (`cta_mp.dll`).
//!
//! Stays dormant in singleplayer unless `CTA_MP=1`, `LARP_MP=1`, or a `cta-mp.enabled`
//! marker file is present beside the DLL. Host binary signatures are supplied at runtime
//! via `CTA_SIGNATURES_PATH` or a `cta-signatures.toml` file beside the DLL; if absent,
//! the client logs cleanly and remains unattached without crashing.

pub mod discovery;
pub mod isolation;
pub mod pause_ui;
pub mod runtime;

use std::ptr;

/// Layer 1 host fast-path export: attaches directly to a mapped host PE image at
/// `[base, base + size)` using the runtime TOML signature profile. Returns `false` if
/// the isolation gate is closed, no signature profile is configured, or matching fails.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_attach(base: usize, size: usize) -> bool {
    runtime::try_attach_host(base, size)
}

/// Connects the embedded LMP2 encrypted UDP client to `addr` with `nick` and `ped_model`.
///
/// # Safety
/// `addr_utf8` must be valid for `addr_len` bytes and `nick_utf8` for `nick_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_connect(
    addr_utf8: *const u8,
    addr_len: usize,
    nick_utf8: *const u8,
    nick_len: usize,
    ped_model: u64,
) -> bool {
    if addr_utf8.is_null() || addr_len == 0 || addr_len > 256 || nick_len > 256 {
        return false;
    }
    // SAFETY: validated non-null and bounded by caller contract.
    let addr_bytes = unsafe { std::slice::from_raw_parts(addr_utf8, addr_len) };
    let Ok(addr) = std::str::from_utf8(addr_bytes) else {
        return false;
    };
    let nick = if nick_utf8.is_null() || nick_len == 0 {
        "Player"
    } else {
        // SAFETY: validated non-null and bounded by caller contract.
        let nick_bytes = unsafe { std::slice::from_raw_parts(nick_utf8, nick_len) };
        match std::str::from_utf8(nick_bytes) {
            Ok(s) => s,
            Err(_) => return false,
        }
    };
    runtime::connect(addr, nick, ped_model)
}

/// Disconnects any active multiplayer session cleanly.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_disconnect() -> bool {
    runtime::disconnect("user disconnect")
}

/// Writes a UTF-8 JSON status snapshot into `out_buf` (up to `out_cap` bytes, NUL-terminated
/// when `out_cap > 0`). Returns the full JSON byte length (excluding NUL); pass `null, 0`
/// to query required buffer size.
///
/// # Safety
/// If `out_buf` is non-null, it must be writable for `out_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_status_json(out_buf: *mut u8, out_cap: usize) -> usize {
    let json = match runtime::runtime_lock().lock() {
        Ok(rt) => rt.status_json(),
        Err(_) => r#"{"enabled":false,"attached":false,"error":"lock_poisoned"}"#.to_owned(),
    };
    let bytes = json.as_bytes();
    if !out_buf.is_null() && out_cap > 0 {
        let copy_len = bytes.len().min(out_cap.saturating_sub(1));
        // SAFETY: caller guarantees `out_buf` is writable for `out_cap` bytes.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, copy_len);
            *out_buf.add(copy_len) = 0;
        }
    }
    bytes.len()
}

/// Windows DLL entry point for standalone `.asi` loading.
///
/// # Safety
/// Invoked exclusively by the Windows OS loader with a valid `HINSTANCE`.
#[cfg(all(windows, target_arch = "x86_64", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    hinst: *mut core::ffi::c_void,
    reason: u32,
    _reserved: *mut core::ffi::c_void,
) -> i32 {
    use std::thread;
    use std::time::Duration;
    use windows_sys::Win32::System::LibraryLoader::DisableThreadLibraryCalls;

    const DLL_PROCESS_ATTACH: u32 = 1;
    const DLL_PROCESS_DETACH: u32 = 0;

    match reason {
        DLL_PROCESS_ATTACH => {
            // SAFETY: standard `DllMain` optimization preventing thread-attach churn.
            unsafe {
                let _ = DisableThreadLibraryCalls(hinst);
            }
            let dll_dir = unsafe { runtime::dll_dir_from_hmodule(hinst) };
            if !runtime::init_isolation(dll_dir) {
                return 1;
            }
            let _ = thread::Builder::new()
                .name("cta-mp-discovery".to_owned())
                .spawn(|| {
                    let Some(profile) = runtime::load_runtime_signature_profile() else {
                        return;
                    };
                    while !runtime::is_detaching() {
                        if let Ok(rt) = runtime::runtime_lock().lock()
                            && rt.is_attached()
                        {
                            break;
                        }
                        if let Some(host) = discovery::discover_host_in_process(&profile) {
                            let _ = runtime::attach_discovered(host, &profile);
                            break;
                        }
                        thread::sleep(Duration::from_millis(250));
                    }
                });
        }
        DLL_PROCESS_DETACH => {
            if _reserved.is_null() {
                runtime::detach();
            } else {
                runtime::mark_detaching();
            }
        }
        _ => {}
    }
    1
}

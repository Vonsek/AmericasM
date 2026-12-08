//! Standalone host-agnostic Rust `.asi` / `.dll` multiplayer client (`americasm.dll`).
//!
//! Drop `americasm.asi` into any compatible host runtime's `mods\` directory.
//! Stays 100% dormant in singleplayer unless `AMERICASM_MP=1`, `CTA_MP=1`, `LARP_MP=1`,
//! or an `americasm-mp.enabled` / `cta-mp.enabled` marker file is present beside the DLL.

pub mod crash;
pub mod discovery;
pub mod host_abi;
pub mod isolation;
pub mod overlay_d3d12;
pub mod overlay_input;
pub mod overlay_ui;
pub mod pause_ui;
pub mod runtime;
pub mod world_sync;

use std::ptr;

/// Optional versioned C-ABI handoff export for emulator forks.
///
/// Accepts a [`host_abi::HostAbi`] descriptor supplying optional `(module_base, module_size,
/// register_tick_cb, near_alloc, data_mp_dir)`. If `module_base == 0`, automatic PEB/VAD
/// discovery remains active as seamless fallback.
///
/// # Safety
/// `abi` must point to a valid [`host_abi::HostAbi`] struct (with valid `data_mp_dir_utf8` if non-null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_init_host_abi(abi: *const host_abi::HostAbi) -> bool {
    americasm_hook::ffi_guard("cta_mp_init_host_abi", false, || {
        // SAFETY: `validate_host_abi` checks null, version, struct_size, and bounded UTF-8.
        let Ok(validated) = (unsafe { host_abi::validate_host_abi(abi) }) else {
            return false;
        };
        runtime::init_host_abi(validated)
    })
}

/// Layer 1 host-emulator fast-path export: attaches directly to a known mapped title PE image
/// at `[base, base + size)`. Returns `false` if SP isolation gate is closed or AOB fails.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_attach(base: usize, size: usize) -> bool {
    americasm_hook::ffi_guard("cta_mp_attach", false, || runtime::try_attach_host(base, size))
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
    americasm_hook::ffi_guard("cta_mp_connect", false, || {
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
    })
}

/// Disconnects any active multiplayer session cleanly.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_disconnect() -> bool {
    americasm_hook::ffi_guard("cta_mp_disconnect", false, || {
        runtime::disconnect("user disconnect")
    })
}

/// Enables or disables 48 kHz Opus voice capture/playback in `americasm.asi`.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_set_voice_enabled(enabled: bool) -> bool {
    americasm_hook::ffi_guard("cta_mp_set_voice_enabled", false, || {
        runtime::set_voice_enabled(enabled)
    })
}

/// Sets Push-to-Talk state for 48 kHz Opus proximity voice transmission.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_set_ptt(active: bool) -> bool {
    americasm_hook::ffi_guard("cta_mp_set_ptt", false, || {
        runtime::set_push_to_talk(active)
    })
}

/// Marks whether the host emulator fork already renders its own built-in MP UI so the standalone
/// D3D12 overlay stays cleanly idle (zero double-draw).
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_set_host_ui_active(active: bool) {
    americasm_hook::ffi_guard("cta_mp_set_host_ui_active", (), || {
        host_abi::set_host_ui_active(active);
        if active {
            overlay_d3d12::uninstall_overlay_hooks();
        }
    })
}

/// Writes a UTF-8 JSON status snapshot into `out_buf` (up to `out_cap` bytes, NUL-terminated
/// when `out_cap > 0`). Returns the full JSON byte length (excluding NUL); pass `null, 0`
/// to query required buffer size.
///
/// # Safety
/// If `out_buf` is non-null, it must be writable for `out_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_status_json(out_buf: *mut u8, out_cap: usize) -> usize {
    americasm_hook::ffi_guard("cta_mp_status_json", 0, || {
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
    })
}

/// Optional export to start background PEB/VAD title discovery safely outside `DllMain`.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_start_discovery() -> bool {
    americasm_hook::ffi_guard("cta_mp_start_discovery", false, runtime::start_discovery_thread)
}

/// Windows DLL entry point for standalone `.asi` loading across any emulator fork.
///
/// Strictly Loader-Lock safe: performs ZERO filesystem I/O, ZERO mutex locking, and ZERO
/// `thread::spawn` calls inside `DllMain`.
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
    use windows_sys::Win32::System::LibraryLoader::DisableThreadLibraryCalls;

    const DLL_PROCESS_ATTACH: u32 = 1;
    const DLL_PROCESS_DETACH: u32 = 0;

    match reason {
        DLL_PROCESS_ATTACH => {
            // SAFETY: standard `DllMain` optimization preventing thread-attach churn.
            unsafe {
                let _ = DisableThreadLibraryCalls(hinst);
            }
            // Capture HINSTANCE atomically; defer all I/O, mutexes, and thread spawns
            // until host export (`cta_mp_init_host_abi` / `cta_mp_attach` / `cta_mp_start_discovery`).
            runtime::record_dll_hinst(hinst);
        }
        DLL_PROCESS_DETACH => {
            // Never acquire `runtime_lock()` inside `DllMain` (prevents Windows Loader-Lock deadlock).
            runtime::mark_detaching();
        }
        _ => {}
    }
    1
}

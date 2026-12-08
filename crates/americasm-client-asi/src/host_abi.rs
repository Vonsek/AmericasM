//! Versioned C-ABI [`HostAbi`] handoff contract for emulator forks.
//!
//! Any emulator fork can optionally call `cta_mp_init_host_abi(&abi)` to supply:
//! - `module_base` / `module_size` (optional; `0` falls back seamlessly to PEB/VAD discovery!)
//! - `register_tick_cb` (optional host tick hook callback)
//! - `near_alloc` (optional ±2 GiB trampoline allocator)
//! - `data_mp_dir_utf8` / `data_mp_dir_len` (optional explicit MP data directory, strictly isolated from SP `data\`)

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Current binary layout version of [`HostAbi`].
pub const CTA_HOST_ABI_VERSION: u32 = 1;

/// Environment variable set by a host fork that already renders its own built-in MP UI.
pub const ENV_HOST_UI_ACTIVE: &str = "CTA_MP_HOST_UI_ACTIVE";

/// Explicit runtime flag set via `cta_mp_set_host_ui_active(true)` by a host fork with built-in UI.
static HOST_UI_ACTIVE_FLAG: AtomicBool = AtomicBool::new(false);

/// Marks whether the host emulator fork already renders its own built-in MP UI.
pub fn set_host_ui_active(active: bool) {
    HOST_UI_ACTIVE_FLAG.store(active, Ordering::Release);
}

/// Returns `true` if the host fork renders its own built-in MP UI (via `CTA_MP_HOST_UI_ACTIVE`
/// env var or `cta_mp_set_host_ui_active(true)`), keeping the standalone overlay idle.
pub fn is_host_ui_active() -> bool {
    is_host_ui_active_with_env(
        std::env::var(ENV_HOST_UI_ACTIVE).ok().as_deref(),
        HOST_UI_ACTIVE_FLAG.load(Ordering::Acquire),
    )
}

/// Pure testable helper for [`is_host_ui_active`].
pub fn is_host_ui_active_with_env(env_val: Option<&str>, flag: bool) -> bool {
    if flag {
        return true;
    }
    matches!(
        env_val.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Optional host-supplied tick registration callback (`cb(user)` invoked once per game tick).
pub type HostRegisterTickFn = unsafe extern "C" fn(cb: extern "C" fn(usize), user: usize) -> bool;

/// Optional host-supplied ±2 GiB near trampoline memory allocator.
pub type HostNearAllocFn = unsafe extern "C" fn(near_target: usize, size: usize) -> *mut u8;

/// Structured, versioned C-ABI descriptor passed by an emulator host into `cta_mp_init_host_abi`.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct HostAbi {
    /// Must equal [`CTA_HOST_ABI_VERSION`].
    pub abi_version: u32,
    /// Must be `>= size_of::<HostAbi>() as u32` (enables forward-compatible extensions).
    pub struct_size: u32,
    /// Optional mapped title PE image base (`0` = fall back to automatic PEB/VAD discovery).
    pub module_base: usize,
    /// Optional mapped title PE image size in bytes (`0` = fall back to PEB/VAD discovery).
    pub module_size: usize,
    /// Optional host-provided tick callback registration.
    pub register_tick_cb: Option<HostRegisterTickFn>,
    /// Optional host-provided ±2 GiB trampoline allocator.
    pub near_alloc: Option<HostNearAllocFn>,
    /// Optional UTF-8 path to the isolated MP data directory (NEVER singleplayer `data\`).
    pub data_mp_dir_utf8: *const u8,
    /// Byte length of `data_mp_dir_utf8` (`0` if omitted).
    pub data_mp_dir_len: usize,
}

/// Validated, safe Rust view of a [`HostAbi`] descriptor.
#[derive(Clone, Debug, Default)]
pub struct ValidatedHostAbi {
    pub module_base: Option<(usize, usize)>,
    pub register_tick_cb: Option<HostRegisterTickFn>,
    pub near_alloc: Option<HostNearAllocFn>,
    pub data_mp_dir: Option<PathBuf>,
}

/// Leading 8-byte ABI header read BEFORE dereferencing the full [`HostAbi`] struct so a smaller
/// or truncated caller buffer cannot cause an out-of-bounds read.
#[repr(C)]
#[derive(Copy, Clone)]
struct HostAbiHeader {
    abi_version: u32,
    struct_size: u32,
}

/// Validates a raw C-ABI `HostAbi` pointer (`abi_version`, `struct_size`, bounded UTF-8 `data_mp_dir`).
///
/// Reads ONLY the leading 8-byte header (`abi_version`, `struct_size`) first, verifies
/// `struct_size >= size_of::<HostAbi>()` and page readability before reading the full struct.
///
/// # Safety
/// If `raw` is non-null, it must point to at least an 8-byte header (`abi_version`, `struct_size`),
/// and if `struct_size >= size_of::<HostAbi>()`, a readable `HostAbi` struct; if `data_mp_dir_utf8`
/// is non-null, it must be readable for `data_mp_dir_len` bytes.
pub unsafe fn validate_host_abi(raw: *const HostAbi) -> Result<ValidatedHostAbi, &'static str> {
    if raw.is_null() {
        return Err("HostAbi pointer is null");
    }
    let raw_addr = raw as usize;
    if !crate::discovery::is_readable_range(raw_addr, std::mem::size_of::<HostAbiHeader>()) {
        return Err("HostAbi header is not readable");
    }
    // SAFETY: verified leading 8-byte header is readable; read unaligned to avoid UB on misaligned callers.
    let hdr = unsafe { std::ptr::read_unaligned(raw.cast::<HostAbiHeader>()) };
    if hdr.abi_version != CTA_HOST_ABI_VERSION {
        return Err("unsupported HostAbi version");
    }
    if (hdr.struct_size as usize) < std::mem::size_of::<HostAbi>() {
        return Err("HostAbi struct_size too small");
    }
    if !crate::discovery::is_readable_range(raw_addr, std::mem::size_of::<HostAbi>()) {
        return Err("HostAbi struct is not readable");
    }
    // SAFETY: `struct_size >= size_of::<HostAbi>()` and full struct range is verified readable.
    let abi = unsafe { std::ptr::read_unaligned(raw) };
    if abi.data_mp_dir_len > 1024 {
        return Err("HostAbi data_mp_dir_len exceeds 1024 bytes");
    }

    let data_mp_dir = if !abi.data_mp_dir_utf8.is_null() && abi.data_mp_dir_len > 0 {
        if !crate::discovery::is_readable_range(abi.data_mp_dir_utf8 as usize, abi.data_mp_dir_len)
        {
            return Err("HostAbi data_mp_dir_utf8 is not readable");
        }
        // SAFETY: validated non-null, readable, and bounded `<= 1024` bytes.
        let slice =
            unsafe { std::slice::from_raw_parts(abi.data_mp_dir_utf8, abi.data_mp_dir_len) };
        let s = std::str::from_utf8(slice).map_err(|_| "HostAbi data_mp_dir is not valid UTF-8")?;
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    } else {
        None
    };

    let module_base = if abi.module_base != 0 && abi.module_size != 0 {
        Some((abi.module_base, abi.module_size))
    } else {
        None
    };

    Ok(ValidatedHostAbi {
        module_base,
        register_tick_cb: abi.register_tick_cb,
        near_alloc: abi.near_alloc,
        data_mp_dir,
    })
}

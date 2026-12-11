//! Save-Free Native RAGE9 Boot & Early `JustNoScript` Stock Script Suppression.
//!
//! Boots standalone `americasm.asi` straight into live Leonida freeroam from a completely empty
//! `data-mp\` directory (zero embedded save blobs, zero Prologue, zero loading-screen hang):
//!
//! 1. **Early `JustNoScript` Suppression (`JustNoScriptHooks`, MP-only / SP dormant):**
//!    - Hooks `scr_thread_run_call_site` (5-byte `E8` skippable call-site redirect).
//!      CRITICAL RAGE9 ABI: `RCX = scrVMContext*` (NOT `scrThread*`!).
//!      `thread = *(scrVMContext* + 0x08)`, `prog_hash = *(thread + 0x2b8)` (fallback `*(m_pProgram + 0x10)`).
//!      For non-allowlisted stock SP scripts, writes `*(u8*)(rcx + 0x10) = 3` (`m_VmState`, avoiding
//!      both `1` = runnable and `2` = return-copy) and `*(u8*)(thread + 0x344) = 5` (`m_State = killed`)
//!      and sets `regs.skip_call = 1` so `scrVMContext::vt[17]` cleanly restores TLS without running VM bytecode.
//!    - Hooks `start_startup_script_call_site` (5-byte `E8` skippable call-site redirect) to skip
//!      `CTheScripts::StartStartupScript()` completely in MP mode.
//! 2. **Bounded Non-Blocking Boot State Machine (`SaveFreeBootMachine`):**
//!    `WaitSession -> StreamWorld -> EnsureLocalPlayer -> DismissLoadingScreen -> FadeIn -> Ready`
//!    - Writes 16-byte aligned `g_DefaultSpawnPos` early when available.
//!    - Waits for `g_session_started == 1` or `LOCAL_PLAYER != null`.
//!    - Drives `CFocusEntityMgr::SetPosAndVel` + `CStreaming::RequestCollisionAtCoord([x,y,z,100.0], 2, true)`
//!      + bounded `LoadAllRequestedObjects` / `HasCollisionLoadedAround(..., 50.0)` with a 5 s timeout.
//!    - Ensures `LOCAL_PLAYER` exists (`CGame::CreatePlayer` or `CWorld::FindGroundZForCoord` +
//!      `CPed::Teleport`), calls `CPhysical::UnfreezePhysics` + `CFocusEntityMgr::ClearFocus`.
//!    - Dismisses native `CLoadingScreens` via `ShutdownLoadingScreen()`, falling back to forced
//!      `Shutdown(1)` if `g_loading_screen_context != 0` persists after 2 ticks.
//!    - Fades in **BOTH** camera fader layers: `camInterface::FadeIn(500)` (layer 0) AND
//!      `camInterface::FadeInEx(500, &0xff000000, 2, 0)` (layer 2), and clears stuck pause flags.
//!
//! Zero hardcoded RVAs: every symbol is AOB-resolved via [`ResolvedSaveFreeBoot`].

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use americasm_hook::{CallSiteHook, HookRegs, ffi_guard};

use crate::discovery::{
    DiscoveredTitle, ResolvedSaveFreeBoot, is_readable_range, is_writable_range,
};
use crate::overlay_ui::DEFAULT_RP_PED_MODEL;
use crate::process_mem::{ProcessMemory, SelfProcessMemory};
use crate::runtime::untag_ptr;

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;

/// Default Leonida freeroam spawn coordinates (open sunlit Starlet Motel parking lot center).
pub const DEFAULT_SAVEFREE_SPAWN_POS: [f32; 3] = [-5351.0, 3492.5, 66.8];

/// Maximum bounded time spent waiting for world collision streaming before proceeding.
pub const STREAM_WORLD_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimum interval between bounded synchronous `LoadAllRequestedObjects()` pumps during `StreamWorld`.
pub const STREAM_PUMP_INTERVAL: Duration = Duration::from_millis(250);

/// Number of `DismissLoadingScreen` ticks before escalating from graceful `ShutdownLoadingScreen()`
/// to forced `CLoadingScreens::Shutdown(1)`.
pub const LOADING_DISMISS_FORCE_TICKS: u32 = 2;

/// Maximum ticks spent in `DismissLoadingScreen` before advancing to `FadeIn` unconditionally.
pub const LOADING_DISMISS_MAX_TICKS: u32 = 10;

/// Duration (ms) passed to both `camInterface::FadeIn` (layer 0) and `FadeInEx` (layer 2).
pub const CAM_FADE_IN_DURATION_MS: u32 = 500;

/// Opaque black ARGB color (`0xFF000000`) passed by pointer to `camInterface::FadeInEx`.
pub const CAM_FADE_BLACK_ARGB: u32 = 0xFF00_0000;

/// Loading screen transition fader layer index in `camInterface::ms_FadeLayers`.
pub const CAM_FADE_LAYER_LOADING: u32 = 2;

/// Streaming collision request radius (`100.0 m`).
pub const STREAM_COLLISION_REQ_RADIUS: f32 = 100.0;

/// Streaming collision readiness check radius (`50.0 m`).
pub const STREAM_COLLISION_CHECK_RADIUS: f32 = 50.0;

/// `CStreaming::RequestCollisionAtCoord` request type (`2 = switch/scene`).
pub const STREAM_COLLISION_TYPE_SCENE: u32 = 2;

// ---- Verified RAGE9 `scrVMContext` & `scrThread` (`GtaThread`) Struct Offsets ----

/// `scrVMContext::m_pOwnerThread` (`scrThread*`, offset `+0x08`).
pub const SCR_VM_CTX_OWNER_THREAD_OFF: usize = 0x08;

/// `scrVMContext::m_VmState` (`u8`, offset `+0x10`).
pub const SCR_VM_CTX_STATE_OFF: usize = 0x10;

/// Value written to `scrVMContext::m_VmState` (`3`: skips `scrThread::Run` AND skips `m_VmState == 2` return-copy).
pub const SCR_VM_STATE_SUPPRESSED: u8 = 3;

/// `scrThread::m_pProgram` (`scrProgram*`, offset `+0x270`).
pub const SCR_THREAD_PROGRAM_OFF: usize = 0x270;

/// `scrProgram::m_ProgHash` (`u32`, offset `+0x10`).
pub const SCR_PROGRAM_HASH_OFF: usize = 0x10;

/// `scrThread::m_ProgHash` (cached `u32`, offset `+0x2b8`).
pub const SCR_THREAD_PROG_HASH_OFF: usize = 0x2b8;

/// `scrThread::m_State` (`u8`, offset `+0x344`).
pub const SCR_THREAD_STATE_OFF: usize = 0x344;

/// Value written to `scrThread::m_State` (`5`: terminated/killable; `GtaThread::Tick` skips and `CreateThread` recycles).
pub const SCR_THREAD_STATE_KILLED: u8 = 5;

/// Allowlist of core engine persistent script hashes permitted to run under `JustNoScript`.
///
/// - `0xb407_af85`: core engine persistent/world-render-init script (required for full 3D world
///   drawcalls; blocking it leaves the renderer stuck at ~36 draws/frame).
///
/// All SP Story / Prologue scripts (including `Story000` `0x5b5e_effe`) remain 100% suppressed.
pub const MP_SCRIPT_ALLOWLIST: &[u32] = &[0xb407_af85];

/// 16-byte aligned `Vec4` required by RAGE9 `vmovaps` calls (`SetPosAndVel`, `RequestCollisionAtCoord`,
/// `HasCollisionLoadedAround`, `CGame::CreatePlayer`, `CPed::Teleport`, `g_DefaultSpawnPos`).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlignedVec4(pub [f32; 4]);

const _: () = assert!(std::mem::align_of::<AlignedVec4>() == 16);
const _: () = assert!(std::mem::size_of::<AlignedVec4>() == 16);

static JUST_NO_SCRIPT_ACTIVE: AtomicBool = AtomicBool::new(false);
static JUST_NO_SCRIPT_OBSERVE_ONLY: AtomicBool = AtomicBool::new(false);
static EMPTY_BOOT_BYPASS_ACTIVE: AtomicBool = AtomicBool::new(false);
static JUST_NO_SCRIPT_SUPPRESSED_COUNT: AtomicU64 = AtomicU64::new(0);
static STARTUP_SCRIPT_SKIPPED_COUNT: AtomicU64 = AtomicU64::new(0);
static BOOT_FASTSKIP_HITS: AtomicU64 = AtomicU64::new(0);
static BOOT_LEGAL_SKIP_HITS: AtomicU64 = AtomicU64::new(0);
static BOOT_PAIR_PAD_FN_ADDR: AtomicUsize = AtomicUsize::new(0);
static BOOT_ACTIVE_PAD_IDX_ADDR: AtomicUsize = AtomicUsize::new(0);
static BOOT_PAD_AUTOPAIR_HITS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn is_plausible_user_ptr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

#[inline]
fn sanitize_f32(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// One more script allowed under `JustNoScript` at run time (0 = none): a game script we start
/// ourselves (`hud_script_probe`).
static EXTRA_ALLOWED_SCRIPT: AtomicU32 = AtomicU32::new(0);

/// Lets `prog_hash` run under `JustNoScript` from now on.
pub fn allow_extra_script(prog_hash: u32) {
    EXTRA_ALLOWED_SCRIPT.store(prog_hash, Ordering::Relaxed);
}

/// Returns `true` if `prog_hash` is explicitly allowlisted to execute under MP `JustNoScript`.
#[inline]
pub fn is_allowlisted_script(prog_hash: u32) -> bool {
    MP_SCRIPT_ALLOWLIST.contains(&prog_hash)
        || (prog_hash != 0 && EXTRA_ALLOWED_SCRIPT.load(Ordering::Relaxed) == prog_hash)
}

/// Total stock SP script executions suppressed by `JustNoScript` in this session.
pub fn suppressed_script_count() -> u64 {
    JUST_NO_SCRIPT_SUPPRESSED_COUNT.load(Ordering::Relaxed)
}

/// Total `CTheScripts::StartStartupScript` calls skipped by `JustNoScript` in this session.
pub fn skipped_startup_script_count() -> u64 {
    STARTUP_SCRIPT_SKIPPED_COUNT.load(Ordering::Relaxed)
}

/// Total times slot-0 boot pad auto-pairing fired in this session.
pub fn boot_pad_autopair_count() -> u64 {
    BOOT_PAD_AUTOPAIR_HITS.load(Ordering::Relaxed)
}

/// Pure, [`ProcessMemory`]-guarded decision helper for save-free MP boot pad auto-pairing.
///
/// Returns `true` ONLY when `mp_enabled == true` and the engine's `g_active_pad_index`
/// (`i32`) is readable and currently negative (`< 0`, i.e., unpaired `-1`).
/// Returns `false` in Singleplayer, when already paired (`>= 0`), or when unreadable.
pub fn should_auto_pair_pad_slot0<M: ProcessMemory>(
    mem: &M,
    active_pad_idx_addr: usize,
    mp_enabled: bool,
) -> bool {
    if !mp_enabled || !is_plausible_user_ptr(active_pad_idx_addr) {
        return false;
    }
    mem.read_i32(active_pad_idx_addr).is_some_and(|idx| idx < 0)
}

/// Pure, memory-guarded core of the `scr_thread_run_call_site` `JustNoScript` handler.
///
/// Takes `vm_ctx` (`RCX = scrVMContext*`, NOT `scrThread*`!). Reads `thread = *(vm_ctx + 0x08)`
/// and `prog_hash = *(thread + 0x2b8)` (falling back to `*(m_pProgram + 0x10)` if zero).
/// If `enabled` is true and `prog_hash` is not allowlisted:
/// - Writes `*(u8*)(vm_ctx + 0x10) = 3` (`SCR_VM_STATE_SUPPRESSED`)
/// - Writes `*(u8*)(thread + 0x344) = 5` (`SCR_THREAD_STATE_KILLED`)
/// - Returns `Some(prog_hash)` so the caller skips `scrThread::Run` cleanly.
///
/// Returns `None` when `enabled == false` (SP dormant), allowlisted, or pointers fail bounds checks.
pub fn suppress_vm_context_if_blocked(vm_ctx: usize, enabled: bool) -> Option<u32> {
    if !enabled || !is_plausible_user_ptr(vm_ctx) || !is_readable_range(vm_ctx, 0x18) {
        return None;
    }
    // SAFETY: verified `[vm_ctx, vm_ctx + 0x18)` is committed & readable.
    let thread =
        unsafe { ((vm_ctx + SCR_VM_CTX_OWNER_THREAD_OFF) as *const usize).read_unaligned() };
    if !is_plausible_user_ptr(thread) || !is_readable_range(thread, SCR_THREAD_STATE_OFF + 4) {
        return None;
    }
    // SAFETY: verified `[thread, thread + 0x348)` is committed & readable.
    let mut prog_hash =
        unsafe { ((thread + SCR_THREAD_PROG_HASH_OFF) as *const u32).read_unaligned() };
    if prog_hash == 0 {
        let prog_ptr =
            unsafe { ((thread + SCR_THREAD_PROGRAM_OFF) as *const usize).read_unaligned() };
        if is_plausible_user_ptr(prog_ptr) && is_readable_range(prog_ptr + SCR_PROGRAM_HASH_OFF, 4)
        {
            prog_hash =
                unsafe { ((prog_ptr + SCR_PROGRAM_HASH_OFF) as *const u32).read_unaligned() };
        }
    }
    if is_allowlisted_script(prog_hash) {
        return None;
    }

    let vm_state_addr = vm_ctx + SCR_VM_CTX_STATE_OFF;
    let thread_state_addr = thread + SCR_THREAD_STATE_OFF;
    if is_writable_range(vm_state_addr, 1) {
        // SAFETY: verified writable byte at `scrVMContext::m_VmState (+0x10)`.
        unsafe { (vm_state_addr as *mut u8).write_unaligned(SCR_VM_STATE_SUPPRESSED) };
    }
    if is_writable_range(thread_state_addr, 1) {
        // SAFETY: verified writable byte at `scrThread::m_State (+0x344)`.
        unsafe { (thread_state_addr as *mut u8).write_unaligned(SCR_THREAD_STATE_KILLED) };
    }
    Some(prog_hash)
}

/// Active AOB-resolved `JustNoScript` + Empty-`data-mp\` boot bypass hooks
/// (MP-only; automatically unhooked & deactivated on `Drop`).
pub struct JustNoScriptHooks {
    _scr_thread_run_hook: Option<CallSiteHook>,
    _start_startup_script_hook: Option<CallSiteHook>,
    _boot_profile_fastskip_hook: Option<CallSiteHook>,
    _boot_legal_check_a_hook: Option<CallSiteHook>,
    _boot_legal_check_b_hook: Option<CallSiteHook>,
    _boot_pair_pads_hook: Option<CallSiteHook>,
    installed_count: usize,
}

impl JustNoScriptHooks {
    /// Installs `scr_thread_run_call_site`, `start_startup_script_call_site`, and empty-`data-mp\`
    /// `boot_flow` calibration/legal fast-skip hooks when `mp_enabled == true` (100% no-op in Singleplayer).
    ///
    /// # Safety
    /// `title_base` and `sfb` must come from a verified mapped title module.
    pub unsafe fn install(title_base: usize, sfb: &ResolvedSaveFreeBoot, mp_enabled: bool) -> Self {
        if !mp_enabled {
            JUST_NO_SCRIPT_ACTIVE.store(false, Ordering::Release);
            JUST_NO_SCRIPT_OBSERVE_ONLY.store(false, Ordering::Release);
            EMPTY_BOOT_BYPASS_ACTIVE.store(false, Ordering::Release);
            BOOT_PAIR_PAD_FN_ADDR.store(0, Ordering::Release);
            BOOT_ACTIVE_PAD_IDX_ADDR.store(0, Ordering::Release);
            return Self {
                _scr_thread_run_hook: None,
                _start_startup_script_hook: None,
                _boot_profile_fastskip_hook: None,
                _boot_legal_check_a_hook: None,
                _boot_legal_check_b_hook: None,
                _boot_pair_pads_hook: None,
                installed_count: 0,
            };
        }

        // Empty `data-mp\` bypass hooks: skip First-Time Calibration (`0x4bcd2941`) and Legal/EULA
        // modal (`0x027e90d0`) so `boot_flow` closes cleanly into `CGame::InitSession` with ZERO
        // save files and ZERO manual clicks.
        BOOT_FASTSKIP_HITS.store(0, Ordering::Relaxed);
        BOOT_LEGAL_SKIP_HITS.store(0, Ordering::Relaxed);
        EMPTY_BOOT_BYPASS_ACTIVE.store(true, Ordering::Release);

        let mut storage_alert_ok = false;
        if let Some(rva) = sfb.g_storage_alert_dismissed {
            let addr = title_base.wrapping_add(rva);
            if is_plausible_user_ptr(addr) && is_writable_range(addr, 1) {
                // SAFETY: verified writable byte at AOB-resolved `g_storage_alert_dismissed`.
                unsafe { (addr as *mut u8).write_unaligned(1u8) };
                storage_alert_ok = true;
            }
        }
        let mut installed = 0usize;
        let boot_profile_fastskip_hook = sfb.boot_profile_fastskip_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe {
                CallSiteHook::install_before_skippable(site, on_boot_profile_fastskip_before, 0)
            }
            .ok()
            .inspect(|_| installed += 1)
        });
        let boot_legal_check_a_hook = sfb.boot_legal_check_site_a.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe { CallSiteHook::install_before_skippable(site, on_boot_legal_check_before, 0) }
                .ok()
                .inspect(|_| installed += 1)
        });
        let boot_legal_check_b_hook = sfb.boot_legal_check_site_b.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe { CallSiteHook::install_before_skippable(site, on_boot_legal_check_before, 0) }
                .ok()
                .inspect(|_| installed += 1)
        });
        // Boot pad auto-pairing (slot 0): hooks the per-frame `pair_pads` call site so save-free
        // MP boot pairs pad slot 0 immediately without waiting for a gamepad button press.
        BOOT_PAD_AUTOPAIR_HITS.store(0, Ordering::Relaxed);
        let boot_pair_pads_hook = match (
            sfb.boot_pair_pads_site,
            sfb.fn_pair_pad_slot,
            sfb.g_active_pad_index,
        ) {
            (Some(site_rva), Some(pair_fn_rva), Some(idx_rva)) => {
                let site = title_base.wrapping_add(site_rva);
                let pair_fn = title_base.wrapping_add(pair_fn_rva);
                let idx_addr = title_base.wrapping_add(idx_rva);
                BOOT_PAIR_PAD_FN_ADDR.store(pair_fn, Ordering::Release);
                BOOT_ACTIVE_PAD_IDX_ADDR.store(idx_addr, Ordering::Release);
                unsafe { CallSiteHook::install_before(site, on_boot_pair_pads_before, 0) }
                    .ok()
                    .inspect(|_| installed += 1)
            }
            _ => {
                BOOT_PAIR_PAD_FN_ADDR.store(0, Ordering::Release);
                BOOT_ACTIVE_PAD_IDX_ADDR.store(0, Ordering::Release);
                None
            }
        };
        crate::diag_log::log(
            "empty_boot_bypass",
            &format!(
                "profile_fastskip={} legal_a={} legal_b={} pair_pads={} storage_alert={}",
                boot_profile_fastskip_hook.is_some(),
                boot_legal_check_a_hook.is_some(),
                boot_legal_check_b_hook.is_some(),
                boot_pair_pads_hook.is_some(),
                storage_alert_ok
            ),
        );

        let env_mode = std::env::var("AMERICASM_JUST_NO_SCRIPT").unwrap_or_default();
        if env_mode.eq_ignore_ascii_case("0") || env_mode.eq_ignore_ascii_case("off") {
            JUST_NO_SCRIPT_ACTIVE.store(false, Ordering::Release);
            JUST_NO_SCRIPT_OBSERVE_ONLY.store(false, Ordering::Release);
            return Self {
                _scr_thread_run_hook: None,
                _start_startup_script_hook: None,
                _boot_profile_fastskip_hook: boot_profile_fastskip_hook,
                _boot_legal_check_a_hook: boot_legal_check_a_hook,
                _boot_legal_check_b_hook: boot_legal_check_b_hook,
                _boot_pair_pads_hook: boot_pair_pads_hook,
                installed_count: installed,
            };
        }
        let observe_only = env_mode.eq_ignore_ascii_case("log");
        JUST_NO_SCRIPT_OBSERVE_ONLY.store(observe_only, Ordering::Release);
        JUST_NO_SCRIPT_SUPPRESSED_COUNT.store(0, Ordering::Relaxed);
        STARTUP_SCRIPT_SKIPPED_COUNT.store(0, Ordering::Relaxed);
        JUST_NO_SCRIPT_ACTIVE.store(true, Ordering::Release);

        let scr_thread_run_hook = sfb.scr_thread_run_call_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            match unsafe {
                CallSiteHook::install_before_skippable(site, on_scr_thread_run_before, 0)
            } {
                Ok(h) => {
                    installed += 1;
                    Some(h)
                }
                Err(err) => {
                    crate::diag_log::log(
                        "just_no_script",
                        &format!("scr_thread_run_call_site hook failed: {err}"),
                    );
                    None
                }
            }
        });

        // Do NOT skip `CTheScripts::StartStartupScript` itself — its internal
        // `CStreaming::LoadAllRequestedObjects()` call (`0x029df361`) runs at the engine's safe
        // post-InitSession boundary and finishes initial world/collision/population streaming.
        // Instead, let `StartStartupScript` flush streaming and suppress `Story000` (`0x5b5eeffe`)
        // cleanly inside `scr_thread_run_call_site` (keeping core engine script `0xb407af85` alive).
        let start_startup_script_hook: Option<CallSiteHook> = None;
        let _ = sfb.start_startup_script_call_site;

        crate::diag_log::log(
            "just_no_script",
            &format!(
                "hooks_installed={installed} scr_run={} startup_gate={}",
                scr_thread_run_hook.is_some(),
                start_startup_script_hook.is_some()
            ),
        );

        Self {
            _scr_thread_run_hook: scr_thread_run_hook,
            _start_startup_script_hook: start_startup_script_hook,
            _boot_profile_fastskip_hook: boot_profile_fastskip_hook,
            _boot_legal_check_a_hook: boot_legal_check_a_hook,
            _boot_legal_check_b_hook: boot_legal_check_b_hook,
            _boot_pair_pads_hook: boot_pair_pads_hook,
            installed_count: installed,
        }
    }

    pub fn installed_count(&self) -> usize {
        self.installed_count
    }
}

impl Drop for JustNoScriptHooks {
    fn drop(&mut self) {
        deactivate_just_no_script();
    }
}

/// Lock-free deactivation signal for `JustNoScript` and empty-boot bypass hooks (called on detach / drop).
pub fn deactivate_just_no_script() {
    JUST_NO_SCRIPT_ACTIVE.store(false, Ordering::SeqCst);
    EMPTY_BOOT_BYPASS_ACTIVE.store(false, Ordering::SeqCst);
    BOOT_PAIR_PAD_FN_ADDR.store(0, Ordering::SeqCst);
    BOOT_ACTIVE_PAD_IDX_ADDR.store(0, Ordering::SeqCst);
}

extern "C" fn on_boot_pair_pads_before(_regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::boot_pair_pads", (), || {
        if !EMPTY_BOOT_BYPASS_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let idx_addr = BOOT_ACTIVE_PAD_IDX_ADDR.load(Ordering::Acquire);
        let pair_fn_addr = BOOT_PAIR_PAD_FN_ADDR.load(Ordering::Acquire);
        if !is_plausible_user_ptr(pair_fn_addr) {
            return;
        }
        let mem = SelfProcessMemory::new();
        if !should_auto_pair_pad_slot0(&mem, idx_addr, true) {
            return;
        }
        type PairPadSlotFn = unsafe extern "C" fn(u32);
        // SAFETY: `pair_fn_addr` is the AOB-verified `fn_pair_pad_slot(pad_idx)` helper,
        // invoked on the engine's own per-frame user/pad update thread with `pad_idx = 0`.
        let pair_fn: PairPadSlotFn = unsafe { std::mem::transmute(pair_fn_addr) };
        unsafe { pair_fn(0) };
        let count = BOOT_PAD_AUTOPAIR_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if count <= 3 {
            crate::diag_log::log(
                "boot_pair_pads",
                &format!("auto-paired slot 0 count={count}"),
            );
        }
    });
}

extern "C" fn on_boot_profile_fastskip_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::boot_profile_fastskip", (), || {
        if regs.is_null() || !EMPTY_BOOT_BYPASS_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame.
        let r = unsafe { &mut *regs };
        r.rax = 1;
        r.skip_call = 1;
        let count = BOOT_FASTSKIP_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if count <= 3 {
            crate::diag_log::log(
                "empty_boot_bypass",
                &format!("boot_profile_fastskip triggered count={count}"),
            );
        }
    });
}

extern "C" fn on_boot_legal_check_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::boot_legal_check_skip", (), || {
        if regs.is_null() || !EMPTY_BOOT_BYPASS_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame.
        let r = unsafe { &mut *regs };
        r.rax = 0;
        r.skip_call = 1;
        let count = BOOT_LEGAL_SKIP_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if count <= 3 {
            crate::diag_log::log(
                "empty_boot_bypass",
                &format!("boot_legal_check skipped count={count}"),
            );
        }
    });
}

extern "C" fn on_scr_thread_run_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::just_no_script_run", (), || {
        if regs.is_null() || !JUST_NO_SCRIPT_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame; `rcx = scrVMContext*`.
        let r = unsafe { &mut *regs };
        if JUST_NO_SCRIPT_OBSERVE_ONLY.load(Ordering::Relaxed) {
            let vm_ctx = r.rcx as usize;
            if is_plausible_user_ptr(vm_ctx) && is_readable_range(vm_ctx, 0x18) {
                let thread = unsafe {
                    ((vm_ctx + SCR_VM_CTX_OWNER_THREAD_OFF) as *const usize).read_unaligned()
                };
                if is_plausible_user_ptr(thread)
                    && is_readable_range(thread, SCR_THREAD_STATE_OFF + 4)
                {
                    let prog_hash = unsafe {
                        ((thread + SCR_THREAD_PROG_HASH_OFF) as *const u32).read_unaligned()
                    };
                    let count = JUST_NO_SCRIPT_SUPPRESSED_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                    if count <= 32 || count.is_multiple_of(256) {
                        crate::diag_log::log(
                            "just_no_script",
                            &format!("observe prog_hash=0x{prog_hash:08x} total={count}"),
                        );
                    }
                }
            }
            return;
        }
        if let Some(prog_hash) = suppress_vm_context_if_blocked(r.rcx as usize, true) {
            r.skip_call = 1;
            let count = JUST_NO_SCRIPT_SUPPRESSED_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
            if count <= 8 || count.is_multiple_of(128) {
                crate::diag_log::log(
                    "just_no_script",
                    &format!("suppressed prog_hash=0x{prog_hash:08x} total={count}"),
                );
            }
        }
    });
}

#[allow(dead_code)]
extern "C" fn on_start_startup_script_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::just_no_script_startup", (), || {
        if regs.is_null() || !JUST_NO_SCRIPT_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame.
        let r = unsafe { &mut *regs };
        if JUST_NO_SCRIPT_OBSERVE_ONLY.load(Ordering::Relaxed) {
            let count = STARTUP_SCRIPT_SKIPPED_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
            crate::diag_log::log(
                "just_no_script",
                &format!("observe CTheScripts::StartStartupScript count={count}"),
            );
            return;
        }
        r.skip_call = 1;
        let count = STARTUP_SCRIPT_SKIPPED_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        crate::diag_log::log(
            "just_no_script",
            &format!("skipped CTheScripts::StartStartupScript count={count}"),
        );
    });
}

// ---- Bounded Non-Blocking Save-Free Boot State Machine ----

/// Sequential phases of the save-free native RAGE9 boot pipeline.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BootPhase {
    WaitSession,
    StreamWorld,
    EnsureLocalPlayer,
    DismissLoadingScreen,
    FadeIn,
    Ready,
}

impl BootPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WaitSession => "WaitSession",
            Self::StreamWorld => "StreamWorld",
            Self::EnsureLocalPlayer => "EnsureLocalPlayer",
            Self::DismissLoadingScreen => "DismissLoadingScreen",
            Self::FadeIn => "FadeIn",
            Self::Ready => "Ready",
        }
    }
}

/// Engine operations abstraction for [`SaveFreeBootMachine`], enabling deterministic unit tests
/// of every state transition, timeout, loading-screen fallback, and dual-layer fade-in.
pub trait BootEngineOps {
    fn write_default_spawn_pos(&mut self, pos: [f32; 3]) -> bool;
    fn is_session_started(&self) -> bool;
    fn read_local_player(&self) -> usize;
    fn set_focus_pos_and_vel(&mut self, pos: [f32; 3], vel: [f32; 3]) -> bool;
    fn request_collision_at_coord(
        &mut self,
        pos: [f32; 3],
        radius: f32,
        req_type: u32,
        immediate: bool,
    ) -> bool;
    fn load_all_requested_objects(&mut self) -> bool;
    fn has_collision_loaded_around(&self, pos: [f32; 3], radius: f32) -> Option<bool>;
    fn create_local_player(&mut self, pos: [f32; 3], model_hash: u64) -> usize;
    fn find_ground_z(&self, x: f32, y: f32) -> Option<f32>;
    fn teleport_ped(&mut self, ped: usize, pos: [f32; 3]) -> bool;
    fn unfreeze_physics(&mut self, ped: usize) -> bool;
    fn clear_focus(&mut self) -> bool;
    fn loading_screen_context(&self) -> u32;
    fn loading_screen_shutdown_native(&mut self) -> bool;
    fn loading_screen_shutdown_force(&mut self, mode: u32) -> bool;
    fn cam_fade_in_layer0(&mut self, duration_ms: u32) -> bool;
    fn cam_fade_in_layer2(&mut self, duration_ms: u32, argb_color: u32) -> bool;
    fn clear_stuck_pause_flags(&mut self) -> u32;
    /// Unlocks full 3D world rendering when stock `Story000` is suppressed: sets
    /// `g_force_render_when_faded_out = 1`, clears `g_force_faded_render_override` &
    /// `g_render_switch_pause`, clears any remaining faded-out camera layers, and calls
    /// `render_thread_clear_override()`.
    fn unlock_world_render(&mut self) -> bool {
        true
    }
    /// Enables RAGE9 world streaming (`CStreaming::ms_bEnableStreaming` / `fn_enable_world_streaming`
    /// native `0x098b4fcd5ac5bbc7`) cleared to 0 by `CGame::InitSession (INIT_SESSION=8)`.
    /// Unlocks `CStreaming`, `CBoxStreamer` collision bounds, `CPopulation`, and `CRenderPhaseGBuf`
    /// 3D world drawcalls on an empty `data-mp\` when `Story000` is suppressed.
    fn enable_world_streaming(&mut self) -> bool {
        true
    }
}

/// Bounded, non-blocking save-free native boot state machine.
pub struct SaveFreeBootMachine {
    phase: BootPhase,
    spawn_pos: [f32; 3],
    ped_model: u64,
    started_at: Instant,
    phase_entered_at: Instant,
    default_spawn_written: bool,
    stream_focus_requested: bool,
    last_stream_pump_at: Option<Instant>,
    dismiss_ticks: u32,
    dismiss_forced: bool,
}

impl SaveFreeBootMachine {
    pub fn new(spawn_pos: [f32; 3], ped_model: u64, now: Instant) -> Self {
        let model = if ped_model == 0 {
            DEFAULT_RP_PED_MODEL
        } else {
            ped_model
        };
        Self {
            phase: BootPhase::WaitSession,
            spawn_pos: [
                sanitize_f32(spawn_pos[0]),
                sanitize_f32(spawn_pos[1]),
                sanitize_f32(spawn_pos[2]),
            ],
            ped_model: model,
            started_at: now,
            phase_entered_at: now,
            default_spawn_written: false,
            stream_focus_requested: false,
            last_stream_pump_at: None,
            dismiss_ticks: 0,
            dismiss_forced: false,
        }
    }

    pub fn phase(&self) -> BootPhase {
        self.phase
    }

    pub fn is_ready(&self) -> bool {
        self.phase == BootPhase::Ready
    }

    pub fn spawn_pos(&self) -> [f32; 3] {
        self.spawn_pos
    }

    /// Updates target spawn coordinates if the machine has not yet spawned/teleported the player.
    pub fn set_spawn_pos(&mut self, pos: [f32; 3]) {
        if matches!(self.phase, BootPhase::WaitSession | BootPhase::StreamWorld) {
            self.spawn_pos = [
                sanitize_f32(pos[0]),
                sanitize_f32(pos[1]),
                sanitize_f32(pos[2]),
            ];
            self.default_spawn_written = false;
        }
    }

    fn transition(&mut self, next: BootPhase, now: Instant, detail: &str) {
        let prev = self.phase;
        self.phase = next;
        self.phase_entered_at = now;
        crate::diag_log::log(
            "savefree_boot",
            &format!("{} -> {} ({detail})", prev.as_str(), next.as_str()),
        );
    }

    /// Advances the save-free boot state machine by at most one non-blocking step on the main
    /// script tick thread. Returns the current [`BootPhase`] after stepping.
    pub fn step<O: BootEngineOps>(&mut self, ops: &mut O, now: Instant) -> BootPhase {
        match self.phase {
            BootPhase::WaitSession => {
                if !self.default_spawn_written {
                    self.default_spawn_written = ops.write_default_spawn_pos(self.spawn_pos);
                    if self.default_spawn_written {
                        crate::diag_log::log(
                            "savefree_boot",
                            &format!(
                                "wrote g_DefaultSpawnPos=[{:.1},{:.1},{:.1}]",
                                self.spawn_pos[0], self.spawn_pos[1], self.spawn_pos[2]
                            ),
                        );
                    }
                }
                let session_started = ops.is_session_started();
                let local_ped = ops.read_local_player();
                if session_started || local_ped != 0 {
                    self.stream_focus_requested = false;
                    self.last_stream_pump_at = None;
                    self.transition(
                        BootPhase::StreamWorld,
                        now,
                        &format!("session_started={session_started} local_ped=0x{local_ped:x}"),
                    );
                }
            }
            BootPhase::StreamWorld => {
                // Enable RAGE9 world streaming (`fn_enable_world_streaming` -> `g_world_streaming_enabled = 1`)
                // as soon as `CGame::InitSession` finishes (`is_session_started()`), unlocking
                // `CStreaming`, `CBoxStreamer` collision, `CPopulation`, and `CRenderPhaseGBuf` 3D geometry.
                if ops.is_session_started() {
                    let _ = ops.enable_world_streaming();
                }
                if !self.stream_focus_requested {
                    self.stream_focus_requested = true;
                    let _ = ops.set_focus_pos_and_vel(self.spawn_pos, [0.0; 3]);
                    let _ = ops.request_collision_at_coord(
                        self.spawn_pos,
                        STREAM_COLLISION_REQ_RADIUS,
                        STREAM_COLLISION_TYPE_SCENE,
                        true,
                    );
                }
                let pump_due = self
                    .last_stream_pump_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= STREAM_PUMP_INTERVAL);
                if pump_due {
                    self.last_stream_pump_at = Some(now);
                    let _ = ops.load_all_requested_objects();
                }

                let elapsed = now.saturating_duration_since(self.phase_entered_at);
                let col_status =
                    ops.has_collision_loaded_around(self.spawn_pos, STREAM_COLLISION_CHECK_RADIUS);
                let timed_out = elapsed >= STREAM_WORLD_TIMEOUT;
                let done = match col_status {
                    Some(true) => true,
                    Some(false) => timed_out,
                    // If collision query AOB is absent, advance cleanly after a single pump.
                    None => true,
                };
                if done {
                    self.transition(
                        BootPhase::EnsureLocalPlayer,
                        now,
                        &format!(
                            "collision_loaded={col_status:?} timed_out={timed_out} elapsed_ms={}",
                            elapsed.as_millis()
                        ),
                    );
                }
            }
            BootPhase::EnsureLocalPlayer => {
                let mut local_ped = ops.read_local_player();
                let created = if local_ped == 0 {
                    local_ped = ops.create_local_player(self.spawn_pos, self.ped_model);
                    true
                } else {
                    let resolved_z = ops
                        .find_ground_z(self.spawn_pos[0], self.spawn_pos[1])
                        .filter(|z| z.is_finite() && *z > -200.0 && *z < 2000.0)
                        .map_or(self.spawn_pos[2], |gz| gz + 1.05);
                    let _ = ops.teleport_ped(
                        local_ped,
                        [self.spawn_pos[0], self.spawn_pos[1], resolved_z],
                    );
                    false
                };
                let unfrozen = if local_ped != 0 {
                    ops.unfreeze_physics(local_ped)
                } else {
                    false
                };
                let cleared_focus = ops.clear_focus();
                self.dismiss_ticks = 0;
                self.dismiss_forced = false;
                self.transition(
                    BootPhase::DismissLoadingScreen,
                    now,
                    &format!(
                        "local_ped=0x{local_ped:x} created={created} unfrozen={unfrozen} cleared_focus={cleared_focus}"
                    ),
                );
            }
            BootPhase::DismissLoadingScreen => {
                let ctx = ops.loading_screen_context();
                if ctx == 0 {
                    crate::diag_log::log(
                        "loading_screen_dismissed",
                        &format!(
                            "ctx=0 ticks={} forced={}",
                            self.dismiss_ticks, self.dismiss_forced
                        ),
                    );
                    self.transition(BootPhase::FadeIn, now, "loading_screen_inactive");
                } else {
                    if self.dismiss_ticks == 0 {
                        let _ = ops.loading_screen_shutdown_native();
                    } else if self.dismiss_ticks >= LOADING_DISMISS_FORCE_TICKS
                        && !self.dismiss_forced
                    {
                        self.dismiss_forced = true;
                        let _ = ops.loading_screen_shutdown_force(1);
                        crate::diag_log::log(
                            "loading_screen_dismissed",
                            &format!("ctx={ctx} forced=true ticks={}", self.dismiss_ticks),
                        );
                    }
                    self.dismiss_ticks = self.dismiss_ticks.saturating_add(1);
                    let post_ctx = ops.loading_screen_context();
                    if post_ctx == 0 || self.dismiss_ticks >= LOADING_DISMISS_MAX_TICKS {
                        crate::diag_log::log(
                            "loading_screen_dismissed",
                            &format!(
                                "post_ctx={post_ctx} ticks={} forced={}",
                                self.dismiss_ticks, self.dismiss_forced
                            ),
                        );
                        self.transition(
                            BootPhase::FadeIn,
                            now,
                            &format!(
                                "post_ctx={post_ctx} ticks={} forced={}",
                                self.dismiss_ticks, self.dismiss_forced
                            ),
                        );
                    }
                }
            }
            BootPhase::FadeIn => {
                let _ = ops.enable_world_streaming();
                let l0 = ops.cam_fade_in_layer0(CAM_FADE_IN_DURATION_MS);
                let l2 = ops.cam_fade_in_layer2(CAM_FADE_IN_DURATION_MS, CAM_FADE_BLACK_ARGB);
                let render_unlocked = ops.unlock_world_render();
                let cleared_pause = ops.clear_stuck_pause_flags();
                crate::diag_log::log(
                    "cam_fade_in",
                    &format!(
                        "layer0_ok={l0} layer2_ok={l2} render_unlocked={render_unlocked} duration_ms={CAM_FADE_IN_DURATION_MS} cleared_pause_flags={cleared_pause}"
                    ),
                );
                let total_ms = now.saturating_duration_since(self.started_at).as_millis();
                self.transition(
                    BootPhase::Ready,
                    now,
                    &format!("total_ms={total_ms} cleared_pause={cleared_pause} render_unlocked={render_unlocked}"),
                );
            }
            BootPhase::Ready => {}
        }
        self.phase
    }
}

/// Live AOB-resolved RAGE9 engine implementation of [`BootEngineOps`].
pub struct EngineBootOps<'a> {
    title: &'a DiscoveredTitle,
}

impl<'a> EngineBootOps<'a> {
    pub fn log_post_boot_render_state(&self) {
        let sfb = &self.title.save_free_boot;
        let base = self.title.base;
        let ru8 = |opt: Option<usize>| -> Option<u8> {
            let addr = base.wrapping_add(opt?);
            (is_plausible_user_ptr(addr) && is_readable_range(addr, 1))
                .then(|| unsafe { (addr as *const u8).read_unaligned() })
        };
        let ru32 = |opt: Option<usize>| -> Option<u32> {
            let addr = base.wrapping_add(opt?);
            (is_plausible_user_ptr(addr) && is_readable_range(addr, 4))
                .then(|| unsafe { (addr as *const u32).read_unaligned() })
        };
        let ru64 = |opt: Option<usize>, off: usize| -> Option<u64> {
            let addr = base.wrapping_add(opt?).wrapping_add(off);
            (is_plausible_user_ptr(addr) && is_readable_range(addr, 8))
                .then(|| unsafe { (addr as *const u64).read_unaligned() })
        };
        let sess = ru8(sfb.g_session_started);
        let lctx = ru32(sfb.g_loading_screen_context);
        let rcb_lo = ru64(sfb.g_render_override_cb, 0);
        let rcb_hi = ru64(sfb.g_render_override_cb, 16);
        let force_faded = ru8(sfb.g_force_render_when_faded_out);
        let force_ov = ru8(sfb.g_force_faded_render_override);
        let sw_pause = ru8(sfb.g_render_switch_pause);
        let fade_flags = ru8(sfb.g_cam_fade_flags);
        let fade_layer = ru32(sfb.g_cam_active_fade_layer).map(|v| v as i32);
        let local_ped = self.read_local_player();
        crate::diag_log::log(
            "render_state_probe",
            &format!(
                "sess={sess:?} lctx={lctx:?} rcb=({rcb_lo:#x?},{rcb_hi:#x?}) force_faded={force_faded:?} force_ov={force_ov:?} sw_pause={sw_pause:?} fade_flags={fade_flags:#x?} fade_layer={fade_layer:?} ped=0x{local_ped:x}"
            ),
        );
    }

    pub fn new(title: &'a DiscoveredTitle) -> Self {
        Self { title }
    }
}

impl BootEngineOps for EngineBootOps<'_> {
    fn write_default_spawn_pos(&mut self, pos: [f32; 3]) -> bool {
        let Some(rva) = self.title.save_free_boot.g_default_spawn_pos else {
            return false;
        };
        let addr = self.title.base.wrapping_add(rva);
        if !is_plausible_user_ptr(addr) || !is_writable_range(addr, 16) {
            return false;
        }
        let v = AlignedVec4([
            sanitize_f32(pos[0]),
            sanitize_f32(pos[1]),
            sanitize_f32(pos[2]),
            0.0,
        ]);
        // SAFETY: verified writable 16-byte `Vec4` global at AOB-resolved `g_DefaultSpawnPos`.
        unsafe { std::ptr::write_unaligned(addr as *mut [f32; 4], v.0) };
        true
    }

    fn is_session_started(&self) -> bool {
        let Some(rva) = self.title.save_free_boot.g_session_started else {
            return false;
        };
        let addr = self.title.base.wrapping_add(rva);
        if !is_plausible_user_ptr(addr) || !is_readable_range(addr, 1) {
            return false;
        }
        // SAFETY: verified readable `u8` global at AOB-resolved `g_bSessionStarted`.
        unsafe { (addr as *const u8).read_unaligned() == 1 }
    }

    fn read_local_player(&self) -> usize {
        let addr = self
            .title
            .base
            .wrapping_add(self.title.resolved.local_player);
        if !is_plausible_user_ptr(addr) || !is_readable_range(addr, 8) {
            return 0;
        }
        // SAFETY: verified readable `u64` global at AOB-resolved `LOCAL_PLAYER`.
        let raw = unsafe { (addr as *const u64).read_unaligned() };
        let ped = untag_ptr(raw);
        if is_plausible_user_ptr(ped) { ped } else { 0 }
    }

    fn set_focus_pos_and_vel(&mut self, pos: [f32; 3], vel: [f32; 3]) -> bool {
        let Some(rva) = self.title.save_free_boot.focus_entity_mgr_set_pos_and_vel else {
            return false;
        };
        type SetPosVelFn = unsafe extern "C" fn(*const AlignedVec4, *const AlignedVec4);
        let f: SetPosVelFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        let p = AlignedVec4([pos[0], pos[1], pos[2], 0.0]);
        let v = AlignedVec4([vel[0], vel[1], vel[2], 0.0]);
        // SAFETY: 16-byte aligned `AlignedVec4` pointers satisfy RAGE9 `vmovaps` requirement.
        unsafe { f(&p, &v) };
        true
    }

    fn request_collision_at_coord(
        &mut self,
        pos: [f32; 3],
        radius: f32,
        req_type: u32,
        immediate: bool,
    ) -> bool {
        let Some(rva) = self
            .title
            .save_free_boot
            .streaming_request_collision_at_coord
        else {
            return false;
        };
        type ReqColFn = unsafe extern "C" fn(*const AlignedVec4, u32, u8);
        let f: ReqColFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        let v = AlignedVec4([pos[0], pos[1], pos[2], sanitize_f32(radius)]);
        // SAFETY: 16-byte aligned `AlignedVec4` satisfies `vmovaps` requirement on main thread.
        unsafe { f(&v, req_type, u8::from(immediate)) };
        true
    }

    fn load_all_requested_objects(&mut self) -> bool {
        // NOTE: Do NOT call synchronous `CStreaming::LoadAllRequestedObjects` (`0x01dc36e0` /
        // `0x01c82b20`) from inside `on_script_tick`! On Scarlett master builds its internal
        // render-flush helper (`0x01e10090`) triggers an `int3` (`0x80000003`) assertion when
        // invoked mid-script-tick. Instead, rely on the engine's own per-frame asynchronous
        // streaming pump driven by `CFocusEntityMgr::SetPosAndVel` + `RequestCollisionAtCoord`,
        // polling `HasCollisionLoadedAround` cleanly across ticks.
        self.title
            .save_free_boot
            .streaming_load_all_requested
            .is_some()
    }

    fn has_collision_loaded_around(&self, pos: [f32; 3], radius: f32) -> Option<bool> {
        let rva = self
            .title
            .save_free_boot
            .streaming_has_collision_loaded_around?;
        type HasColFn = unsafe extern "C" fn(*const AlignedVec4, *const f32) -> u8;
        let f: HasColFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        let v = AlignedVec4([pos[0], pos[1], pos[2], 0.0]);
        let r = sanitize_f32(radius);
        // SAFETY: 16-byte aligned `AlignedVec4` + valid `f32` pointer on main thread.
        Some(unsafe { f(&v, &r) != 0 })
    }

    fn create_local_player(&mut self, pos: [f32; 3], model_hash: u64) -> usize {
        type CreatePlayerFn = unsafe extern "C" fn(*const AlignedVec4, u64) -> u64;
        let f: CreatePlayerFn = unsafe {
            std::mem::transmute(
                self.title
                    .base
                    .wrapping_add(self.title.resolved.create_player),
            )
        };
        let v = AlignedVec4([pos[0], pos[1], pos[2], 0.0]);
        // SAFETY: main script tick thread with 16-byte aligned `AlignedVec4`.
        let _ = unsafe { f(&v, model_hash) };
        self.read_local_player()
    }

    fn find_ground_z(&self, x: f32, y: f32) -> Option<f32> {
        let rva = self.title.save_free_boot.world_find_ground_z?;
        type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
        let f: FindGroundZFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // SAFETY: main script tick thread with sanitized float coordinates.
        let z = unsafe { f(sanitize_f32(x), sanitize_f32(y)) };
        z.is_finite().then_some(z)
    }

    fn teleport_ped(&mut self, ped: usize, pos: [f32; 3]) -> bool {
        if !is_plausible_user_ptr(ped) {
            return false;
        }
        type TeleportFn = unsafe extern "C" fn(*mut u8, *const AlignedVec4);
        let f: TeleportFn = unsafe {
            std::mem::transmute(
                self.title
                    .base
                    .wrapping_add(self.title.resolved.ped_teleport),
            )
        };
        let v = AlignedVec4([pos[0], pos[1], pos[2], 0.0]);
        // SAFETY: verified live `LOCAL_PLAYER` pointer and 16-byte aligned `AlignedVec4`.
        unsafe { f(ped as *mut u8, &v) };
        true
    }

    fn unfreeze_physics(&mut self, ped: usize) -> bool {
        let Some(rva) = self.title.save_free_boot.physical_unfreeze_physics else {
            return false;
        };
        if !is_plausible_user_ptr(ped) {
            return false;
        }
        type UnfreezeFn = unsafe extern "C" fn(*mut u8) -> u8;
        let f: UnfreezeFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // SAFETY: verified live `CPhysical*` (`LOCAL_PLAYER`) on main thread.
        unsafe { f(ped as *mut u8) != 0 }
    }

    fn clear_focus(&mut self) -> bool {
        let Some(rva) = self.title.save_free_boot.focus_entity_mgr_clear_focus else {
            return false;
        };
        type ClearFocusFn = unsafe extern "C" fn();
        let f: ClearFocusFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // SAFETY: main script tick thread.
        unsafe { f() };
        true
    }

    fn loading_screen_context(&self) -> u32 {
        let Some(rva) = self.title.save_free_boot.g_loading_screen_context else {
            return 0;
        };
        let addr = self.title.base.wrapping_add(rva);
        if !is_plausible_user_ptr(addr) || !is_readable_range(addr, 4) {
            return 0;
        }
        // SAFETY: verified readable `u32` global at AOB-resolved `g_LoadingScreenContext`.
        unsafe { (addr as *const u32).read_unaligned() }
    }

    fn loading_screen_shutdown_native(&mut self) -> bool {
        let Some(rva) = self.title.save_free_boot.loading_screen_shutdown_native else {
            return false;
        };
        type ShutdownNativeFn = unsafe extern "C" fn();
        let f: ShutdownNativeFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // SAFETY: main script tick thread.
        unsafe { f() };
        true
    }

    fn loading_screen_shutdown_force(&mut self, mode: u32) -> bool {
        let Some(rva) = self.title.save_free_boot.loading_screen_shutdown else {
            return false;
        };
        type ShutdownFn = unsafe extern "C" fn(u32);
        let f: ShutdownFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // SAFETY: main script tick thread; safe no-op if `g_LoadingScreenContext == 0`.
        unsafe { f(mode) };
        true
    }

    fn cam_fade_in_layer0(&mut self, duration_ms: u32) -> bool {
        let Some(rva) = self.title.save_free_boot.cam_fade_in else {
            return false;
        };
        type FadeInFn = unsafe extern "C" fn(u32);
        let f: FadeInFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // SAFETY: main script tick thread (`camInterface::FadeIn`, layer 0).
        unsafe { f(duration_ms) };
        true
    }

    fn cam_fade_in_layer2(&mut self, duration_ms: u32, argb_color: u32) -> bool {
        let Some(rva) = self.title.save_free_boot.cam_fade_in_ex else {
            return false;
        };
        type FadeInExFn = unsafe extern "C" fn(u32, *const u32, u32, u32);
        let f: FadeInExFn = unsafe { std::mem::transmute(self.title.base.wrapping_add(rva)) };
        // Fade in ALL 4 RAGE9 camera fader layers (3, 2, 1, 0) in descending priority order so
        // `camInterface::IsFadedOut()` never remains latched on layer 1 or 3.
        for layer in [3u32, CAM_FADE_LAYER_LOADING, 1u32, 0u32] {
            // SAFETY: main script tick thread (`camInterface::FadeInEx`).
            unsafe { f(duration_ms, &argb_color, layer, 0) };
        }
        true
    }

    fn unlock_world_render(&mut self) -> bool {
        let sfb = &self.title.save_free_boot;
        let base = self.title.base;
        let mut force_faded_ok = false;
        if let Some(rva) = sfb.g_force_render_when_faded_out {
            let addr = base.wrapping_add(rva);
            if is_plausible_user_ptr(addr) && is_writable_range(addr, 1) {
                // SAFETY: verified writable byte at AOB-resolved `g_force_render_when_faded_out`.
                unsafe { (addr as *mut u8).write_unaligned(1u8) };
                force_faded_ok = true;
            }
        }
        if let Some(rva) = sfb.g_force_faded_render_override {
            let addr = base.wrapping_add(rva);
            if is_plausible_user_ptr(addr) && is_writable_range(addr, 1) {
                // SAFETY: verified writable byte at AOB-resolved `g_force_faded_render_override`.
                unsafe { (addr as *mut u8).write_unaligned(0u8) };
            }
        }
        if let Some(rva) = sfb.g_render_switch_pause {
            let addr = base.wrapping_add(rva);
            if is_plausible_user_ptr(addr) && is_writable_range(addr, 1) {
                // SAFETY: verified writable byte at AOB-resolved `g_render_switch_pause`.
                unsafe { (addr as *mut u8).write_unaligned(0u8) };
            }
        }
        let mut cam_cleared = false;
        if let Some(rva) = sfb.cam_clear_active_fade {
            // `cam_clear_active_fade` indexes `ms_FadeLayers[g_cam_active_fade_layer]` without
            // bounds checking, so ONLY invoke it when `g_cam_active_fade_layer` is in `0..4`!
            let active_layer = sfb.g_cam_active_fade_layer.and_then(|lrva| {
                let laddr = base.wrapping_add(lrva);
                (is_plausible_user_ptr(laddr) && is_readable_range(laddr, 4))
                    .then(|| unsafe { (laddr as *const i32).read_unaligned() })
            });
            if active_layer.is_some_and(|l| (0..4).contains(&l)) {
                type CamClearFn = unsafe extern "C" fn();
                let f: CamClearFn = unsafe { std::mem::transmute(base.wrapping_add(rva)) };
                // SAFETY: main script tick thread with verified `active_layer in 0..4`.
                unsafe { f() };
                cam_cleared = true;
            }
        }
        if let Some(rva) = sfb.g_cam_fade_flags {
            let addr = base.wrapping_add(rva);
            if is_plausible_user_ptr(addr)
                && is_readable_range(addr, 1)
                && is_writable_range(addr, 1)
            {
                // SAFETY: clear `IS_FADING | IS_FADED_OUT` bits (`0x03`) so black overlay clears immediately.
                unsafe {
                    let cur = (addr as *const u8).read_unaligned();
                    (addr as *mut u8).write_unaligned(cur & !0x03);
                }
            }
        }
        let mut clear_override_ok = false;
        if let Some(rva) = sfb.render_thread_clear_override {
            type ClearOverrideFn = unsafe extern "C" fn();
            let f: ClearOverrideFn = unsafe { std::mem::transmute(base.wrapping_add(rva)) };
            // SAFETY: main script tick thread (`render_thread_clear_override` -> zeroes `g_RenderOverrideCb`).
            unsafe { f() };
            clear_override_ok = true;
        }
        crate::diag_log::log(
            "world_render_unlock",
            &format!(
                "force_render_faded={force_faded_ok} cam_cleared={cam_cleared} clear_override={clear_override_ok}"
            ),
        );
        force_faded_ok || clear_override_ok
    }

    fn enable_world_streaming(&mut self) -> bool {
        let sfb = &self.title.save_free_boot;
        let base = self.title.base;

        // Clear `g_streaming_disabled` (`0x077ae3a2`) if set.
        if let Some(rva) = sfb.g_streaming_disabled {
            let addr = base.wrapping_add(rva);
            if is_plausible_user_ptr(addr) && is_writable_range(addr, 1) {
                unsafe { (addr as *mut u8).write_unaligned(0u8) };
            }
        }

        // Check whether `g_world_streaming_enabled` (`0x0aa552d0`) is already 1.
        let already_enabled = sfb.g_world_streaming_enabled.is_some_and(|rva| {
            let addr = base.wrapping_add(rva);
            is_plausible_user_ptr(addr)
                && is_readable_range(addr, 1)
                && unsafe { (addr as *const u8).read_unaligned() != 0 }
        });
        if already_enabled {
            return true;
        }

        // Invoke native `fn_enable_world_streaming()` (`0x05bbef30`) when `g_world_event_mgr != 0`,
        // which sets `g_world_streaming_enabled = 1` AND dispatches `0x05bbef50([g_world_event_mgr], 0)`.
        let mut called_fn = false;
        let mgr_non_null = sfb.g_world_event_mgr.is_some_and(|rva| {
            let addr = base.wrapping_add(rva);
            is_plausible_user_ptr(addr)
                && is_readable_range(addr, 8)
                && unsafe { (addr as *const usize).read_unaligned() >= MIN_USER_ADDR }
        });
        if mgr_non_null && let Some(rva) = sfb.fn_enable_world_streaming {
            type EnableWorldStreamingFn = unsafe extern "C" fn();
            let f: EnableWorldStreamingFn = unsafe { std::mem::transmute(base.wrapping_add(rva)) };
            // SAFETY: main script tick thread with verified non-null `g_world_event_mgr`.
            unsafe { f() };
            called_fn = true;
        }

        // Belt-and-suspenders: ensure `g_world_streaming_enabled` byte is 1.
        let mut flag_set = false;
        if let Some(rva) = sfb.g_world_streaming_enabled {
            let addr = base.wrapping_add(rva);
            if is_plausible_user_ptr(addr) && is_writable_range(addr, 1) {
                unsafe { (addr as *mut u8).write_unaligned(1u8) };
                flag_set = true;
            }
        }
        crate::diag_log::log(
            "world_streaming_enabled",
            &format!("called_fn={called_fn} mgr_non_null={mgr_non_null} flag_set={flag_set}"),
        );
        called_fn || flag_set
    }

    fn clear_stuck_pause_flags(&mut self) -> u32 {
        let ext = &self.title.extended_sync;
        let mut cleared = 0u32;
        for opt_rva in [ext.user_pause, ext.menu_pause, ext.sys_pause] {
            let Some(rva) = opt_rva else {
                continue;
            };
            let addr = self.title.base.wrapping_add(rva);
            if is_plausible_user_ptr(addr)
                && is_readable_range(addr, 1)
                && is_writable_range(addr, 1)
            {
                // SAFETY: verified readable & writable byte at AOB-resolved pause flag global.
                unsafe {
                    if (addr as *const u8).read_unaligned() != 0 {
                        (addr as *mut u8).write_unaligned(0);
                        cleared += 1;
                    }
                }
            }
        }
        cleared
    }
}

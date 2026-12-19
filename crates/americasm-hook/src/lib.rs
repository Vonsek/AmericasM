//! Self-contained Windows x64 hooking crate (`americasm-hook`, zero dependency on `larp-loader`).
//!
//! Provides:
//! - ±2 GiB `VirtualAlloc` W^X trampoline allocation (`TrampolineMem`)
//! - Atomic 5-byte `E8 rel32` call-site redirect hooks (`CallSiteHook::install_before`,
//!   `install_after`, `install_before_after`)
//! - Function-entry detour hooks (`EntryDetour::install`) with `iced-x86` instruction
//!   boundary decoding and automatic original-byte restoration on `Drop`

pub mod asm;
pub mod clash;
pub mod registry;
pub mod trampoline;

use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use iced_x86::{Decoder, DecoderOptions, FlowControl};

pub use asm::{HookCallback, HookRegs};
pub use clash::{
    ForeignPatchKind, HostConflict, detect_foreign_entry, foreign_patches, verify_patches,
};
pub use registry::{
    DEFAULT_CIRCUIT_BREAKER_THRESHOLD, HookCriticality, HookMetricsSnapshot, HookRegistry,
    HookSlot, ffi_guard_slot, global_registry, register_hook,
};
pub use trampoline::{
    HookError, NearAllocCallback, TrampolineMem, is_code_readable, patch_code,
    register_near_allocator, rel32, retired_trampoline_count,
};

// Retired `SafeCallbackBox`es and `SafeCallbackPair`s must stay boxed so their heap pointers
// embedded in retired trampolines remain stably pinned for process lifetime.
#[allow(clippy::vec_box)]
static RETIRED_SAFE_BOXES: OnceLock<Mutex<Vec<Box<SafeCallbackBox>>>> = OnceLock::new();
#[allow(clippy::vec_box)]
static RETIRED_SAFE_PAIRS: OnceLock<Mutex<Vec<Box<SafeCallbackPair>>>> = OnceLock::new();

fn retire_safe_box(boxed: Option<Box<SafeCallbackBox>>) {
    if let Some(b) = boxed {
        let cell = RETIRED_SAFE_BOXES.get_or_init(|| Mutex::new(Vec::new()));
        if let Ok(mut guard) = cell.lock() {
            guard.push(b);
        }
    }
}

fn retire_safe_pair(boxed: Option<Box<SafeCallbackPair>>) {
    if let Some(b) = boxed {
        let cell = RETIRED_SAFE_PAIRS.get_or_init(|| Mutex::new(Vec::new()));
        if let Ok(mut guard) = cell.lock() {
            guard.push(b);
        }
    }
}

/// Rust-ABI hook callback wrapped automatically inside `catch_unwind` at the FFI boundary.
pub type SafeHookCallback = fn(regs: &mut HookRegs, user_data: usize);

pub(crate) static CAUGHT_PANICS: AtomicU64 = AtomicU64::new(0);

/// Total panics safely caught across FFI hook boundaries in this process.
pub fn caught_panics_count() -> u64 {
    CAUGHT_PANICS.load(Ordering::Relaxed)
}

/// Executes `f` inside `std::panic::catch_unwind(AssertUnwindSafe(...))` so a Rust panic can
/// NEVER unwind across a Win64/C-ABI boundary (which would be UB or abort the host title).
/// Logs any caught panic to `stderr`, increments [`caught_panics_count`], and returns `default`.
#[inline]
pub fn ffi_guard<R, F: FnOnce() -> R>(hook_name: &'static str, default: R, f: F) -> R {
    ffi_guard_else(hook_name, move || default, f)
}

/// Like [`ffi_guard`], but the fallback is computed only when `f` panics. Use it where the safe
/// fallback is itself work (for example forwarding a hooked API call to the original function),
/// so the happy path pays nothing for it.
#[inline]
pub fn ffi_guard_else<R, F: FnOnce() -> R, D: FnOnce() -> R>(
    hook_name: &'static str,
    on_panic: D,
    f: F,
) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            let count = CAUGHT_PANICS.fetch_add(1, Ordering::Relaxed) + 1;
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                *s
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else {
                "non-string panic payload"
            };
            let _ = std::io::stderr().write_all(
                format!("[americasm-hook] PANIC caught at FFI boundary '{hook_name}' (#{count}): {msg}\n")
                    .as_bytes(),
            );
            on_panic()
        }
    }
}

struct SafeCallbackBox {
    slot: Arc<HookSlot>,
    cb: SafeHookCallback,
    user_data: usize,
}

struct SafeCallbackPair {
    before: Box<SafeCallbackBox>,
    after: Box<SafeCallbackBox>,
}

extern "C" fn safe_callback_trampoline(regs: *mut HookRegs, ctx_ptr: usize) {
    if regs.is_null() || ctx_ptr == 0 {
        return;
    }
    // SAFETY: `ctx_ptr` points to a heap-allocated `SafeCallbackBox` kept alive for the
    // entire active lifetime of `CallSiteHook`/`EntryDetour` (unhooked before drop).
    let ctx = unsafe { &*(ctx_ptr as *const SafeCallbackBox) };
    let completed = ctx.slot.execute(false, || {
        // SAFETY: `regs` is a valid 16-byte aligned `HookRegs` frame constructed by `asm`.
        let r = unsafe { &mut *regs };
        (ctx.cb)(r, ctx.user_data);
        true
    });
    if !completed {
        // If a skippable callback panicked after setting `skip_call = 1` (or was bypassed),
        // restore `skip_call = 0` so the original callee still executes normally.
        // SAFETY: `regs` was validated non-null above and points to the live `HookRegs` frame.
        unsafe {
            (*regs).skip_call = 0;
        }
    }
}

extern "C" fn safe_pair_before_trampoline(regs: *mut HookRegs, pair_ptr: usize) {
    if regs.is_null() || pair_ptr == 0 {
        return;
    }
    // SAFETY: `pair_ptr` points to a heap-allocated `SafeCallbackPair` kept alive for the
    // entire active lifetime of `CallSiteHook` (and retired on drop).
    let pair = unsafe { &*(pair_ptr as *const SafeCallbackPair) };
    let ctx = &pair.before;
    let completed = ctx.slot.execute(false, || {
        // SAFETY: `regs` is a valid 16-byte aligned `HookRegs` frame constructed by `asm`.
        let r = unsafe { &mut *regs };
        (ctx.cb)(r, ctx.user_data);
        true
    });
    if !completed {
        // SAFETY: `regs` was validated non-null above and points to the live `HookRegs` frame.
        unsafe {
            (*regs).skip_call = 0;
        }
    }
}

extern "C" fn safe_pair_after_trampoline(regs: *mut HookRegs, pair_ptr: usize) {
    if regs.is_null() || pair_ptr == 0 {
        return;
    }
    // SAFETY: `pair_ptr` points to a heap-allocated `SafeCallbackPair` kept alive for the
    // entire active lifetime of `CallSiteHook` (and retired on drop).
    let pair = unsafe { &*(pair_ptr as *const SafeCallbackPair) };
    let ctx = &pair.after;
    ctx.slot.execute((), || {
        // SAFETY: `regs` is a valid 16-byte aligned `HookRegs` frame constructed by `asm`.
        let r = unsafe { &mut *regs };
        (ctx.cb)(r, ctx.user_data);
    });
}

/// Active 5-byte `E8 rel32` call-site redirect hook. Automatically restores the original
/// 5 bytes on [`Drop`] (or explicit [`Self::unhook`]).
pub struct CallSiteHook {
    call_site: usize,
    original_target: usize,
    original_bytes: [u8; 5],
    _trampoline: TrampolineMem,
    _safe_boxes: [Option<Box<SafeCallbackBox>>; 2],
    _safe_pair: Option<Box<SafeCallbackPair>>,
    active: bool,
}

// SAFETY: `CallSiteHook` owns its trampoline memory and immutable `SafeCallbackBox` allocations;
// unhooking and dropping require `&mut self`.
unsafe impl Send for CallSiteHook {}

impl CallSiteHook {
    /// Redirects the 5-byte `E8 rel32` instruction at `call_site` so `before_cb` runs
    /// right before the original callee (preserving all volatile GPR + XMM registers).
    ///
    /// # Safety
    /// `call_site` must point to a valid 5-byte `E8 rel32` instruction in executable memory,
    /// and `user_data` must remain valid for the lifetime of this hook.
    pub unsafe fn install_before(
        call_site: usize,
        before_cb: HookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let stub = asm::build_before_stub(original_target, before_cb, user_data);
        unsafe { Self::patch_with_stub(call_site, original_target, &stub, [None, None], None) }
    }

    /// Redirects the 5-byte `E8 rel32` instruction at `call_site` so `before_cb` runs
    /// before the original callee and may set `regs.skip_call = 1` to skip calling the
    /// original callee and return directly to `call_site + 5`.
    ///
    /// # Safety
    /// `call_site` must point to a valid 5-byte `E8 rel32` instruction in executable memory,
    /// and `user_data` must remain valid for the lifetime of this hook.
    pub unsafe fn install_before_skippable(
        call_site: usize,
        before_cb: HookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let stub = asm::build_skippable_before_stub(original_target, before_cb, user_data);
        unsafe { Self::patch_with_stub(call_site, original_target, &stub, [None, None], None) }
    }

    /// Panic-safe variant of [`Self::install_before`] that runs a Rust [`SafeHookCallback`]
    /// inside `std::panic::catch_unwind` at the FFI boundary (registered as [`HookCriticality::Critical`]).
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_before`].
    pub unsafe fn install_before_safe(
        call_site: usize,
        name: &'static str,
        before_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::install_before_guarded(
                call_site,
                name,
                HookCriticality::Critical,
                before_cb,
                user_data,
            )
        }
    }

    /// Registry-tracked, panic-safe variant of [`Self::install_before`] with explicit
    /// [`HookCriticality`] circuit-breaking.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_before`].
    pub unsafe fn install_before_guarded(
        call_site: usize,
        name: &'static str,
        criticality: HookCriticality,
        before_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let boxed = Box::new(SafeCallbackBox {
            slot: register_hook(name, criticality),
            cb: before_cb,
            user_data,
        });
        let ctx_ptr = (&*boxed as *const SafeCallbackBox) as usize;
        let stub = asm::build_before_stub(original_target, safe_callback_trampoline, ctx_ptr);
        unsafe {
            Self::patch_with_stub(call_site, original_target, &stub, [Some(boxed), None], None)
        }
    }

    /// Panic-safe variant of [`Self::install_before_skippable`] wrapping `before_cb` in
    /// [`HookRegistry`] panic containment (`HookCriticality::Critical`).
    ///
    /// If `before_cb` panics (or is bypassed via circuit-breaker in
    /// [`Self::install_before_skippable_guarded`]), `regs.skip_call` remains `0` so the original
    /// callee executes normally.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_before_skippable`].
    pub unsafe fn install_before_skippable_safe(
        call_site: usize,
        name: &'static str,
        before_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::install_before_skippable_guarded(
                call_site,
                name,
                HookCriticality::Critical,
                before_cb,
                user_data,
            )
        }
    }

    /// Registry-tracked, panic-safe variant of [`Self::install_before_skippable`] with explicit
    /// [`HookCriticality`] circuit-breaking.
    ///
    /// When a [`HookCriticality::NonCritical`] callback trips its circuit breaker, future calls
    /// cleanly auto-bypass the callback and execute the original callee without skipping.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_before_skippable`].
    pub unsafe fn install_before_skippable_guarded(
        call_site: usize,
        name: &'static str,
        criticality: HookCriticality,
        before_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let boxed = Box::new(SafeCallbackBox {
            slot: register_hook(name, criticality),
            cb: before_cb,
            user_data,
        });
        let ctx_ptr = (&*boxed as *const SafeCallbackBox) as usize;
        let stub =
            asm::build_skippable_before_stub(original_target, safe_callback_trampoline, ctx_ptr);
        unsafe {
            Self::patch_with_stub(call_site, original_target, &stub, [Some(boxed), None], None)
        }
    }

    /// Redirects the 5-byte `E8 rel32` instruction at `call_site` so `after_cb` runs
    /// immediately after the original callee returns (with `rax`/`xmm0` intact).
    ///
    /// # Safety
    /// `call_site` must point to a valid 5-byte `E8 rel32` instruction whose callee takes
    /// register arguments (`<= 4` args, no stack-arg frame offset dependency), and `user_data`
    /// must remain valid for the lifetime of this hook.
    pub unsafe fn install_after(
        call_site: usize,
        after_cb: HookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let (stub, rf_off) =
            asm::build_after_stub_with_unwind(original_target, None, after_cb, user_data);
        unsafe {
            Self::patch_with_stub(call_site, original_target, &stub, [None, None], Some(rf_off))
        }
    }

    /// Panic-safe variant of [`Self::install_after`] wrapping `after_cb` in `catch_unwind`.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_after`].
    pub unsafe fn install_after_safe(
        call_site: usize,
        name: &'static str,
        after_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::install_after_guarded(
                call_site,
                name,
                HookCriticality::Critical,
                after_cb,
                user_data,
            )
        }
    }

    /// Registry-tracked, panic-safe variant of [`Self::install_after`] with explicit
    /// [`HookCriticality`] circuit-breaking.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_after`].
    pub unsafe fn install_after_guarded(
        call_site: usize,
        name: &'static str,
        criticality: HookCriticality,
        after_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let boxed = Box::new(SafeCallbackBox {
            slot: register_hook(name, criticality),
            cb: after_cb,
            user_data,
        });
        let ctx_ptr = (&*boxed as *const SafeCallbackBox) as usize;
        let (stub, rf_off) = asm::build_after_stub_with_unwind(
            original_target,
            None,
            safe_callback_trampoline,
            ctx_ptr,
        );
        unsafe {
            Self::patch_with_stub(
                call_site,
                original_target,
                &stub,
                [None, Some(boxed)],
                Some(rf_off),
            )
        }
    }

    /// Redirects `call_site` to invoke `before_cb`, then the original callee, then `after_cb`.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_after`].
    pub unsafe fn install_before_after(
        call_site: usize,
        before_cb: HookCallback,
        after_cb: HookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let (stub, rf_off) = asm::build_after_stub_with_unwind(
            original_target,
            Some(before_cb),
            after_cb,
            user_data,
        );
        unsafe {
            Self::patch_with_stub(call_site, original_target, &stub, [None, None], Some(rf_off))
        }
    }

    /// Panic-safe variant of [`Self::install_before_after`] wrapping both callbacks in
    /// [`HookRegistry`] panic containment (`HookCriticality::Critical`).
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_after`].
    pub unsafe fn install_before_after_safe(
        call_site: usize,
        before_name: &'static str,
        before_cb: SafeHookCallback,
        after_name: &'static str,
        after_cb: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::install_before_after_guarded(
                call_site,
                before_name,
                before_cb,
                after_name,
                after_cb,
                HookCriticality::Critical,
                user_data,
            )
        }
    }

    /// Registry-tracked, panic-safe variant of [`Self::install_before_after`] with explicit
    /// [`HookCriticality`] circuit-breaking.
    ///
    /// Note: both callbacks receive the same `SafeBeforeAfterCtx` pointer via `user_data` and
    /// dispatch to their respective registered [`HookSlot`]s independently.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install_after`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn install_before_after_guarded(
        call_site: usize,
        before_name: &'static str,
        before_cb: SafeHookCallback,
        after_name: &'static str,
        after_cb: SafeHookCallback,
        criticality: HookCriticality,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let original_target = unsafe { decode_call_site(call_site)? };
        let before_box = Box::new(SafeCallbackBox {
            slot: register_hook(before_name, criticality),
            cb: before_cb,
            user_data,
        });
        let after_box = Box::new(SafeCallbackBox {
            slot: register_hook(after_name, criticality),
            cb: after_cb,
            user_data,
        });
        // `build_after_stub_with_unwind` passes one shared `user_data` to both callbacks; pack
        // both stable `SafeCallbackBox` pointers into a dedicated pair wrapper so each callback
        // tracks its own `HookSlot` cleanly without aliasing.
        let pair = Box::new(SafeCallbackPair {
            before: before_box,
            after: after_box,
        });
        let pair_ptr = (&*pair as *const SafeCallbackPair) as usize;
        let (stub, rf_off) = asm::build_after_stub_with_unwind(
            original_target,
            Some(safe_pair_before_trampoline),
            safe_pair_after_trampoline,
            pair_ptr,
        );
        unsafe {
            Self::patch_with_stub_pair(call_site, original_target, &stub, pair, Some(rf_off))
        }
    }

    unsafe fn patch_with_stub(
        call_site: usize,
        original_target: usize,
        stub: &[u8],
        safe_boxes: [Option<Box<SafeCallbackBox>>; 2],
        unwind_rf_off: Option<usize>,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::patch_with_stub_inner(
                call_site,
                original_target,
                stub,
                safe_boxes,
                None,
                unwind_rf_off,
            )
        }
    }

    unsafe fn patch_with_stub_pair(
        call_site: usize,
        original_target: usize,
        stub: &[u8],
        safe_pair: Box<SafeCallbackPair>,
        unwind_rf_off: Option<usize>,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::patch_with_stub_inner(
                call_site,
                original_target,
                stub,
                [None, None],
                Some(safe_pair),
                unwind_rf_off,
            )
        }
    }

    unsafe fn patch_with_stub_inner(
        call_site: usize,
        original_target: usize,
        stub: &[u8],
        safe_boxes: [Option<Box<SafeCallbackBox>>; 2],
        safe_pair: Option<Box<SafeCallbackPair>>,
        unwind_rf_off: Option<usize>,
    ) -> Result<Self, HookError> {
        let trampoline = TrampolineMem::allocate_and_seal(call_site, stub)?;
        if let Some(rf_off) = unwind_rf_off {
            // Register before the call site is patched, so no thread can run in the frame first.
            // Best effort: on failure the hook still works on the non-exception path (hook-03).
            let _ = crate::trampoline::register_trampoline_unwind(trampoline.addr(), rf_off);
        }
        let disp = rel32(call_site + 5, trampoline.addr())?;
        let mut patch = [0u8; 5];
        patch[0] = 0xE8;
        patch[1..5].copy_from_slice(&disp.to_le_bytes());

        let orig = unsafe { patch_code(call_site, &patch)? };
        let name = safe_boxes
            .iter()
            .flatten()
            .map(|b| b.slot.name())
            .next()
            .or_else(|| safe_pair.as_ref().map(|p| p.before.slot.name()));
        clash::remember_own_patch(clash::feature_name(name, call_site), call_site, &patch);
        let mut original_bytes = [0u8; 5];
        original_bytes.copy_from_slice(&orig);

        Ok(Self {
            call_site,
            original_target,
            original_bytes,
            _trampoline: trampoline,
            _safe_boxes: safe_boxes,
            _safe_pair: safe_pair,
            active: true,
        })
    }

    pub fn call_site(&self) -> usize {
        self.call_site
    }

    pub fn original_target(&self) -> usize {
        self.original_target
    }

    pub fn trampoline_addr(&self) -> usize {
        self._trampoline.addr()
    }

    /// Restores the original 5-byte `E8` instruction immediately.
    pub fn unhook(&mut self) -> Result<(), HookError> {
        if self.active {
            // SAFETY: restoring the exact original 5 bytes at `self.call_site`.
            unsafe {
                let _ = patch_code(self.call_site, &self.original_bytes)?;
            }
            clash::forget_own_patch(self.call_site);
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for CallSiteHook {
    fn drop(&mut self) {
        let _ = self.unhook();
        retire_safe_box(self._safe_boxes[0].take());
        retire_safe_box(self._safe_boxes[1].take());
        retire_safe_pair(self._safe_pair.take());
    }
}

/// Active function-entry detour hook (`E9 rel32` + NOP pad). Automatically restores
/// the original prologue bytes on [`Drop`] (or explicit [`Self::unhook`]).
pub struct EntryDetour {
    target_fn: usize,
    original_bytes: Vec<u8>,
    _trampoline: TrampolineMem,
    _safe_box: Option<Box<SafeCallbackBox>>,
    active: bool,
}

// SAFETY: `EntryDetour` owns its trampoline memory and immutable `SafeCallbackBox` allocation.
unsafe impl Send for EntryDetour {}

impl EntryDetour {
    /// Installs an entry detour at `target_fn`, using `iced-x86` to find the minimal
    /// clean `>= 5`-byte instruction boundary and verifying no PC-relative instructions
    /// are split or broken.
    ///
    /// # Safety
    /// `target_fn` must point to a valid x64 function entry with at least 5 bytes of
    /// position-independent prologue instructions, and `user_data` must remain valid for
    /// the lifetime of this detour.
    pub unsafe fn install(
        target_fn: usize,
        callback: HookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        unsafe { Self::install_inner(target_fn, callback, user_data, None) }
    }

    /// Panic-safe variant of [`Self::install`] wrapping a Rust [`SafeHookCallback`] in `catch_unwind`
    /// (`HookCriticality::Critical`).
    ///
    /// # Safety
    /// Same preconditions as [`Self::install`].
    pub unsafe fn install_safe(
        target_fn: usize,
        name: &'static str,
        callback: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::install_guarded(
                target_fn,
                name,
                HookCriticality::Critical,
                callback,
                user_data,
            )
        }
    }

    /// Registry-tracked, panic-safe variant of [`Self::install`] with explicit [`HookCriticality`]
    /// circuit-breaking.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install`].
    pub unsafe fn install_guarded(
        target_fn: usize,
        name: &'static str,
        criticality: HookCriticality,
        callback: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let boxed = Box::new(SafeCallbackBox {
            slot: register_hook(name, criticality),
            cb: callback,
            user_data,
        });
        let ctx_ptr = (&*boxed as *const SafeCallbackBox) as usize;
        unsafe { Self::install_inner(target_fn, safe_callback_trampoline, ctx_ptr, Some(boxed)) }
    }

    /// Like [`Self::install_safe`], but the callback may set `regs.skip_call = 1` to make the
    /// hooked function return to its caller at once, without running. `rax` is then whatever
    /// the callback left in it. A callback that panics never skips.
    ///
    /// # Safety
    /// Same preconditions as [`Self::install`]. Skipping is only sound for a function whose
    /// caller needs nothing from it: no return value it reads, no state it expects changed.
    pub unsafe fn install_skippable_safe(
        target_fn: usize,
        name: &'static str,
        callback: SafeHookCallback,
        user_data: usize,
    ) -> Result<Self, HookError> {
        let boxed = Box::new(SafeCallbackBox {
            slot: register_hook(name, HookCriticality::Critical),
            cb: callback,
            user_data,
        });
        let ctx_ptr = (&*boxed as *const SafeCallbackBox) as usize;
        unsafe {
            Self::install_with(
                target_fn,
                safe_callback_trampoline,
                ctx_ptr,
                Some(boxed),
                asm::build_skippable_detour_stub,
            )
        }
    }

    unsafe fn install_inner(
        target_fn: usize,
        callback: HookCallback,
        user_data: usize,
        safe_box: Option<Box<SafeCallbackBox>>,
    ) -> Result<Self, HookError> {
        unsafe {
            Self::install_with(
                target_fn,
                callback,
                user_data,
                safe_box,
                asm::build_detour_stub,
            )
        }
    }

    unsafe fn install_with(
        target_fn: usize,
        callback: HookCallback,
        user_data: usize,
        safe_box: Option<Box<SafeCallbackBox>>,
        build_stub: fn(&[u8], usize, HookCallback, usize) -> Vec<u8>,
    ) -> Result<Self, HookError> {
        if !is_code_readable(target_fn, 32) {
            return Err(HookError::UnreadableCode {
                addr: target_fn,
                len: 32,
            });
        }
        // SAFETY: `is_code_readable` verified all 32 bytes are committed & readable.
        let entry_slice = unsafe { std::slice::from_raw_parts(target_fn as *const u8, 32) };
        let feature = clash::feature_name(safe_box.as_ref().map(|b| b.slot.name()), target_fn);
        // H6: never overwrite another program's hook at this entry.
        let before: &[u8] = if target_fn >= 5 && is_code_readable(target_fn - 5, 5) {
            // SAFETY: `is_code_readable` verified the 5 bytes in front of the entry.
            unsafe { std::slice::from_raw_parts((target_fn - 5) as *const u8, 5) }
        } else {
            &[]
        };
        let own_base = clash::allocation_base(target_fn);
        if let Some((kind, dest)) =
            clash::detect_foreign_entry(entry_slice, before, target_fn, |d| {
                own_base.is_none() || clash::allocation_base(d) == own_base
            })
        {
            clash::record_conflict(clash::HostConflict {
                feature,
                addr: target_fn,
                kind: Some(kind),
                dest,
            });
            return Err(HookError::ForeignPatch {
                addr: target_fn,
                kind,
            });
        }
        let prologue_len = compute_safe_prologue_len(target_fn, entry_slice)?;
        let prologue_bytes = &entry_slice[..prologue_len];
        let resume_addr = target_fn + prologue_len;

        let stub = build_stub(prologue_bytes, resume_addr, callback, user_data);
        let trampoline = TrampolineMem::allocate_and_seal(target_fn, &stub)?;
        let disp = rel32(target_fn + 5, trampoline.addr())?;

        let mut patch = vec![0x90u8; prologue_len];
        patch[0] = 0xE9;
        patch[1..5].copy_from_slice(&disp.to_le_bytes());

        // The prologue window holds several original instructions: always suspend peers (hook-02).
        let original_bytes =
            unsafe { crate::trampoline::patch_code_multi_insn(target_fn, &patch)? };
        clash::remember_own_patch(feature, target_fn, &patch);

        Ok(Self {
            target_fn,
            original_bytes,
            _trampoline: trampoline,
            _safe_box: safe_box,
            active: true,
        })
    }

    pub fn target_fn(&self) -> usize {
        self.target_fn
    }

    pub fn trampoline_addr(&self) -> usize {
        self._trampoline.addr()
    }

    pub fn prologue_len(&self) -> usize {
        self.original_bytes.len()
    }

    /// Restores the original function prologue bytes immediately.
    pub fn unhook(&mut self) -> Result<(), HookError> {
        if self.active {
            // SAFETY: restoring the exact original prologue bytes at `self.target_fn`.
            unsafe {
                let _ = patch_code(self.target_fn, &self.original_bytes)?;
            }
            clash::forget_own_patch(self.target_fn);
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for EntryDetour {
    fn drop(&mut self) {
        let _ = self.unhook();
        retire_safe_box(self._safe_box.take());
    }
}

unsafe fn decode_call_site(call_site: usize) -> Result<usize, HookError> {
    if !is_code_readable(call_site, 5) {
        return Err(HookError::UnreadableCode {
            addr: call_site,
            len: 5,
        });
    }
    // SAFETY: `is_code_readable` verified all 5 bytes are committed & readable.
    let bytes = unsafe { std::slice::from_raw_parts(call_site as *const u8, 5) };
    if bytes[0] != 0xE8 {
        return Err(HookError::NotACallSite {
            addr: call_site,
            actual: bytes[0],
        });
    }
    let disp = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    Ok((call_site + 5).wrapping_add_signed(disp as isize))
}

fn compute_safe_prologue_len(target_fn: usize, bytes: &[u8]) -> Result<usize, HookError> {
    let mut decoder = Decoder::with_ip(64, bytes, target_fn as u64, DecoderOptions::NONE);
    let mut total = 0usize;
    while total < 5 {
        if !decoder.can_decode() {
            return Err(HookError::InvalidPrologue { addr: target_fn });
        }
        let instr = decoder.decode();
        if instr.is_invalid() {
            return Err(HookError::InvalidPrologue { addr: target_fn });
        }
        if matches!(
            instr.flow_control(),
            FlowControl::Return | FlowControl::Interrupt
        ) {
            return Err(HookError::InvalidPrologue { addr: target_fn });
        }
        let pc_rel = instr.is_ip_rel_memory_operand()
            || matches!(
                instr.flow_control(),
                FlowControl::Call
                    | FlowControl::UnconditionalBranch
                    | FlowControl::ConditionalBranch
            );
        if pc_rel {
            return Err(HookError::PcRelativePrologue { addr: target_fn });
        }
        total += instr.len();
    }
    Ok(total)
}

#[cfg(test)]
mod panic_skip_reset_tests {
    use super::*;

    fn panicking_skip_cb(regs: &mut HookRegs, _user_data: usize) {
        regs.skip_call = 1;
        panic!("simulated skippable hook panic after setting skip_call = 1");
    }

    #[test]
    fn skippable_callback_panic_resets_skip_call_to_zero() {
        let reg = HookRegistry::new();
        let slot = reg.register("test_skip_reset", HookCriticality::Critical);
        let boxed = Box::new(SafeCallbackBox {
            slot,
            cb: panicking_skip_cb,
            user_data: 0,
        });
        let ctx_ptr = (&*boxed as *const SafeCallbackBox) as usize;
        let mut regs: HookRegs = unsafe { std::mem::zeroed() };
        safe_callback_trampoline(&mut regs as *mut HookRegs, ctx_ptr);
        assert_eq!(
            regs.skip_call, 0,
            "panic after setting skip_call = 1 must reset skip_call to 0"
        );
    }

    #[test]
    fn registry_re_register_updates_changed_criticality() {
        let reg = HookRegistry::new();
        let s1 = reg.register("re_reg_hook", HookCriticality::NonCritical);
        assert_eq!(s1.criticality(), HookCriticality::NonCritical);
        let s2 = reg.register("re_reg_hook", HookCriticality::Critical);
        assert_eq!(s2.criticality(), HookCriticality::Critical);
        assert_eq!(reg.len(), 1);
        assert_eq!(
            reg.get("re_reg_hook").unwrap().criticality(),
            HookCriticality::Critical
        );
    }
}

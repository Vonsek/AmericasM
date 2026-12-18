#![cfg(all(windows, target_arch = "x86_64"))]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use americasm_hook::asm::{build_after_stub, build_before_stub, build_detour_stub};
use americasm_hook::{CallSiteHook, EntryDetour, HookError, HookRegs, TrampolineMem, rel32};
use iced_x86::{Decoder, DecoderOptions};

extern "C" fn dummy_cb(_regs: *mut HookRegs, _user: usize) {}

#[test]
fn emitted_x64_trampolines_decode_with_zero_invalid_instructions() {
    let stubs = [
        build_before_stub(0x1400_1000, dummy_cb, 0x1234),
        build_after_stub(0x1400_1000, None, dummy_cb, 0x1234),
        build_after_stub(0x1400_1000, Some(dummy_cb), dummy_cb, 0x1234),
        build_detour_stub(
            &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x20],
            0x1400_1006,
            dummy_cb,
            0x1234,
        ),
    ];
    for (idx, stub) in stubs.iter().enumerate() {
        let mut decoder = Decoder::with_ip(64, stub, 0x1400_0000, DecoderOptions::NONE);
        let mut count = 0usize;
        while decoder.can_decode() {
            let instr = decoder.decode();
            // Stop decoding once we hit the trailing 8-byte data pointer after `jmp [rip+0]` or `ret`.
            if instr.mnemonic() == iced_x86::Mnemonic::Jmp
                || instr.mnemonic() == iced_x86::Mnemonic::Ret
            {
                count += 1;
                break;
            }
            assert!(
                !instr.is_invalid(),
                "stub #{idx} emitted invalid instruction at offset 0x{:x}",
                instr.ip() - 0x1400_0000
            );
            count += 1;
        }
        assert!(
            count > 10,
            "stub #{idx} decoded unexpectedly few instructions ({count})"
        );
    }
}

#[inline(never)]
extern "C" fn real_target_mixed(a: u64, b: f64, c: u64, d: f64) -> f64 {
    (a as f64) + b * 2.0 + (c as f64) * 3.0 + d * 4.0
}

#[test]
fn live_e8_call_site_before_after_hooks_preserve_regs_xmm_and_stack_align() {
    // Emit a tiny executable caller wrapper containing an `E8 rel32` call to `real_target_mixed`:
    //   sub rsp, 0x28          ; 48 83 EC 28
    //   call rel32(target)     ; E8 <disp32>   <-- call_site is at offset +4!
    //   add rsp, 0x28          ; 48 83 C4 28
    //   ret                    ; C3
    let target_addr = real_target_mixed as *const () as usize;
    let placeholder = [
        0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
        0xE8, 0x00, 0x00, 0x00, 0x00, // call rel32 (patched below)
        0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
        0xC3, // ret
    ];
    let caller_mem = TrampolineMem::allocate_and_seal(target_addr, &placeholder).unwrap();
    let call_site = caller_mem.addr() + 4;
    let disp = rel32(call_site + 5, target_addr).unwrap();
    let mut e8 = [0xE8, 0, 0, 0, 0];
    e8[1..5].copy_from_slice(&disp.to_le_bytes());
    // SAFETY: patching the freshly allocated wrapper's `E8` displacement.
    unsafe {
        americasm_hook::patch_code(call_site, &e8).unwrap();
    }

    let call_wrapper: extern "C" fn(u64, f64, u64, f64) -> f64 =
        unsafe { std::mem::transmute(caller_mem.addr()) };

    // Baseline unhooked call: 10 + 1.5*2 + 20*3 + 0.25*4 = 10 + 3 + 60 + 1 = 74.0
    assert!((call_wrapper(10, 1.5, 20, 0.25) - 74.0).abs() < 1e-9);

    // 1. Test `install_before`: verifies 16B alignment, XMM args, and mutates `rcx` (+100).
    struct BeforeState {
        hits: AtomicUsize,
        aligned_ok: AtomicUsize,
        seen_xmm1_bits: AtomicU64,
    }
    let state = BeforeState {
        hits: AtomicUsize::new(0),
        aligned_ok: AtomicUsize::new(0),
        seen_xmm1_bits: AtomicU64::new(0),
    };
    extern "C" fn on_before(regs: *mut HookRegs, user: usize) {
        // SAFETY: `regs` is our 16-byte aligned HookRegs frame; `user` points to `BeforeState`.
        unsafe {
            let r = &mut *regs;
            let st = &*(user as *const BeforeState);
            st.hits.fetch_add(1, Ordering::SeqCst);
            if (regs as usize).is_multiple_of(16) {
                st.aligned_ok.fetch_add(1, Ordering::SeqCst);
            }
            let xmm1_f64 = f64::from_le_bytes(r.xmm1[..8].try_into().unwrap());
            st.seen_xmm1_bits
                .store(xmm1_f64.to_bits(), Ordering::SeqCst);
            r.rcx += 100;
        }
    }

    {
        let _hook = unsafe {
            CallSiteHook::install_before(
                call_site,
                on_before,
                (&state as *const BeforeState) as usize,
            )
            .expect("install_before")
        };
        let res = call_wrapper(10, 1.5, 20, 0.25);
        assert!(
            (res - 174.0).abs() < 1e-9,
            "expected 174.0 after rcx+=100, got {res}"
        );
        assert_eq!(state.hits.load(Ordering::SeqCst), 1);
        assert_eq!(state.aligned_ok.load(Ordering::SeqCst), 1);
        assert!((f64::from_bits(state.seen_xmm1_bits.load(Ordering::SeqCst)) - 1.5).abs() < 1e-9);
    }
    // After Drop, original call site is restored cleanly.
    assert!((call_wrapper(10, 1.5, 20, 0.25) - 74.0).abs() < 1e-9);

    // 2. Test `install_before_after`: verifies before -> callee -> after order & XMM0 preservation.
    struct BothState {
        seq: AtomicUsize,
        before_order: AtomicUsize,
        after_order: AtomicUsize,
        seen_ret_bits: AtomicU64,
    }
    let both = BothState {
        seq: AtomicUsize::new(0),
        before_order: AtomicUsize::new(0),
        after_order: AtomicUsize::new(0),
        seen_ret_bits: AtomicU64::new(0),
    };
    extern "C" fn both_before(_regs: *mut HookRegs, user: usize) {
        unsafe {
            let st = &*(user as *const BothState);
            let n = st.seq.fetch_add(1, Ordering::SeqCst) + 1;
            st.before_order.store(n, Ordering::SeqCst);
        }
    }
    extern "C" fn both_after(regs: *mut HookRegs, user: usize) {
        unsafe {
            let r = &*regs;
            let st = &*(user as *const BothState);
            let n = st.seq.fetch_add(1, Ordering::SeqCst) + 1;
            st.after_order.store(n, Ordering::SeqCst);
            let ret = f64::from_le_bytes(r.xmm0[..8].try_into().unwrap());
            st.seen_ret_bits.store(ret.to_bits(), Ordering::SeqCst);
        }
    }

    {
        let _hook = unsafe {
            CallSiteHook::install_before_after(
                call_site,
                both_before,
                both_after,
                (&both as *const BothState) as usize,
            )
            .expect("install_before_after")
        };
        let res = call_wrapper(10, 1.5, 20, 0.25);
        assert!((res - 74.0).abs() < 1e-9);
        assert_eq!(both.before_order.load(Ordering::SeqCst), 1);
        assert_eq!(both.after_order.load(Ordering::SeqCst), 2);
        assert!((f64::from_bits(both.seen_ret_bits.load(Ordering::SeqCst)) - 74.0).abs() < 1e-9);
    }
    assert!((call_wrapper(10, 1.5, 20, 0.25) - 74.0).abs() < 1e-9);
}

#[test]
fn live_entry_detour_hooks_and_restores_cleanly() {
    // Emit a real position-independent x64 target function:
    //   sub rsp, 0x28          ; 48 83 EC 28  (4 bytes)
    //   mov rax, rcx           ; 48 89 C8     (3 bytes -> boundary at 7 bytes >= 5!)
    //   add rax, rdx           ; 48 01 D0
    //   add rax, r8            ; 4C 01 C0
    //   add rax, r9            ; 4C 01 C8
    //   add rsp, 0x28          ; 48 83 C4 28
    //   ret                    ; C3
    let fn_code: [u8; 21] = [
        0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
        0x48, 0x89, 0xC8, // mov rax, rcx
        0x48, 0x01, 0xD0, // add rax, rdx
        0x4C, 0x01, 0xC0, // add rax, r8
        0x4C, 0x01, 0xC8, // add rax, r9
        0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
        0xC3, // ret
    ];
    let fn_mem =
        TrampolineMem::allocate_and_seal(real_target_mixed as *const () as usize, &fn_code)
            .unwrap();
    let target_fn: extern "C" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(fn_mem.addr()) };

    assert_eq!(target_fn(1, 2, 3, 4), 10);

    let hits = AtomicUsize::new(0);
    extern "C" fn detour_cb(regs: *mut HookRegs, user: usize) {
        unsafe {
            let r = &mut *regs;
            let h = &*(user as *const AtomicUsize);
            h.fetch_add(1, Ordering::SeqCst);
            r.r8 += 1000;
        }
    }

    {
        let detour = unsafe {
            EntryDetour::install(
                fn_mem.addr(),
                detour_cb,
                (&hits as *const AtomicUsize) as usize,
            )
            .expect("install EntryDetour")
        };
        assert_eq!(detour.prologue_len(), 7);
        assert_eq!(target_fn(1, 2, 3, 4), 1010);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    // After Drop, original prologue bytes are restored cleanly!
    assert_eq!(target_fn(1, 2, 3, 4), 10);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn entry_detour_rejects_tiny_returning_function_under_5_bytes() {
    // `xor eax, eax; ret` = 3 bytes (< 5 bytes before RET -> must be rejected!).
    let tiny_fn: [u8; 8] = [0x31, 0xC0, 0xC3, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC];
    let mem = TrampolineMem::allocate_and_seal(real_target_mixed as *const () as usize, &tiny_fn)
        .unwrap();
    let res = unsafe { EntryDetour::install(mem.addr(), dummy_cb, 0) };
    assert!(matches!(
        res,
        Err(americasm_hook::HookError::InvalidPrologue { .. })
    ));
}

#[test]
fn ffi_guard_else_computes_the_fallback_only_after_a_panic() {
    use std::cell::Cell;
    let fallback_runs = Cell::new(0u32);
    let ok = americasm_hook::ffi_guard_else(
        "unit_test_else_ok",
        || {
            fallback_runs.set(fallback_runs.get() + 1);
            0u32
        },
        || 5u32,
    );
    assert_eq!(ok, 5);
    assert_eq!(
        fallback_runs.get(),
        0,
        "happy path must not pay for the fallback"
    );

    let before = americasm_hook::caught_panics_count();
    let caught = americasm_hook::ffi_guard_else(
        "unit_test_else_panic",
        || {
            fallback_runs.set(fallback_runs.get() + 1);
            9u32
        },
        || -> u32 { panic!("synthetic panic in a hooked call") },
    );
    assert_eq!(caught, 9);
    assert_eq!(fallback_runs.get(), 1);
    assert!(americasm_hook::caught_panics_count() > before);
}

#[test]
fn live_safe_call_site_and_entry_detour_catch_panics_without_unwinding() {
    let before_panics = americasm_hook::caught_panics_count();

    // 1. Direct `ffi_guard` catches a panic cleanly and returns the safe fallback value.
    let val = americasm_hook::ffi_guard("unit_test_direct", 77u32, || {
        panic!("synthetic direct FFI panic");
    });
    assert_eq!(val, 77);
    assert!(americasm_hook::caught_panics_count() > before_panics);

    // 2. Live x64 `CallSiteHook::install_before_safe`: callback panics, trampoline catches it,
    //    registers remain intact, and the original target still executes and returns 74.0!
    let target_addr = real_target_mixed as *const () as usize;
    let placeholder = [
        0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
        0xE8, 0x00, 0x00, 0x00, 0x00, // call rel32
        0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
        0xC3, // ret
    ];
    let caller_mem = TrampolineMem::allocate_and_seal(target_addr, &placeholder).unwrap();
    let call_site = caller_mem.addr() + 4;
    let disp = rel32(call_site + 5, target_addr).unwrap();
    let mut e8 = [0xE8, 0, 0, 0, 0];
    e8[1..5].copy_from_slice(&disp.to_le_bytes());
    unsafe {
        americasm_hook::patch_code(call_site, &e8).unwrap();
    }
    let call_wrapper: extern "C" fn(u64, f64, u64, f64) -> f64 =
        unsafe { std::mem::transmute(caller_mem.addr()) };

    fn panicking_before_cb(_regs: &mut HookRegs, _user: usize) {
        panic!("synthetic call-site hook panic");
    }

    let c1 = americasm_hook::caught_panics_count();
    {
        let _hook = unsafe {
            CallSiteHook::install_before_safe(call_site, "test_call_site", panicking_before_cb, 0)
                .expect("install_before_safe")
        };
        let res = call_wrapper(10, 1.5, 20, 0.25);
        assert!(
            (res - 74.0).abs() < 1e-9,
            "target must still return 74.0, got {res}"
        );
    }
    assert!(americasm_hook::caught_panics_count() > c1);

    // 3. Live x64 `EntryDetour::install_safe`: panicking entry detour is caught cleanly!
    let fn_code: [u8; 18] = [
        0x53, // push rbx
        0x56, // push rsi
        0x48, 0x89, 0xC8, // mov rax, rcx
        0x48, 0x01, 0xD0, // add rax, rdx
        0x4C, 0x01, 0xC0, // add rax, r8
        0x4C, 0x01, 0xC8, // add rax, r9
        0x5E, // pop rsi
        0x5B, // pop rbx
        0xC3, // ret
        0x90, // nop
    ];
    let fn_mem = TrampolineMem::allocate_and_seal(target_addr, &fn_code).unwrap();
    let target_fn: extern "C" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(fn_mem.addr()) };

    fn panicking_detour_cb(_regs: &mut HookRegs, _user: usize) {
        panic!("synthetic entry-detour panic");
    }

    let c2 = americasm_hook::caught_panics_count();
    {
        let _detour = unsafe {
            EntryDetour::install_safe(fn_mem.addr(), "test_entry_detour", panicking_detour_cb, 0)
                .expect("install_safe")
        };
        assert_eq!(target_fn(1, 2, 3, 4), 10);
    }
    assert!(americasm_hook::caught_panics_count() > c2);
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn p0_18_concurrent_hook_unhook_stress_and_p2_06_near_allocator_callback() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    // 1. P2-06: Verify `register_near_allocator` invokes registered host callback and falls back cleanly on null.
    static HOST_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn mock_host_alloc(_near_target: usize, _size: usize) -> *mut u8 {
        HOST_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        std::ptr::null_mut()
    }
    let target_addr = real_target_mixed as *const () as usize;
    americasm_hook::register_near_allocator(Some(mock_host_alloc));
    let probe = TrampolineMem::allocate_and_seal(target_addr, &[0xC3]).expect("fallback alloc");
    assert!(HOST_ALLOC_CALLS.load(Ordering::Relaxed) >= 1);
    americasm_hook::register_near_allocator(None);
    let before_retire = americasm_hook::retired_trampoline_count();
    drop(probe);
    assert!(
        americasm_hook::retired_trampoline_count() > before_retire,
        "dropped trampoline must retire instead of immediate VirtualFree UAF"
    );

    // 2. P0-18: Multi-threaded concurrent install/unhook stress test on CallSiteHook & EntryDetour.
    let fn_code: [u8; 18] = [
        0x53, // push rbx
        0x56, // push rsi
        0x48, 0x89, 0xC8, // mov rax, rcx
        0x48, 0x01, 0xD0, // add rax, rdx
        0x4C, 0x01, 0xC0, // add rax, r8
        0x4C, 0x01, 0xC8, // add rax, r9
        0x5E, // pop rsi
        0x5B, // pop rbx
        0xC3, // ret
        0x90, // nop
    ];
    let fn_mem = TrampolineMem::allocate_and_seal(target_addr, &fn_code).unwrap();
    let fn_addr = fn_mem.addr();

    let mut wrapper_code = vec![0x48, 0x83, 0xEC, 0x28]; // sub rsp, 0x28
    wrapper_code.extend_from_slice(&[0xE8, 0, 0, 0, 0]); // call rel32
    wrapper_code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0xC3]); // add rsp, 0x28; ret
    let wrapper_mem = TrampolineMem::allocate_and_seal(fn_addr, &wrapper_code).unwrap();
    let call_site = wrapper_mem.addr() + 4;
    let disp = americasm_hook::rel32(call_site + 5, fn_addr).unwrap();
    let mut e8 = [0u8; 5];
    e8[0] = 0xE8;
    e8[1..5].copy_from_slice(&disp.to_le_bytes());
    unsafe {
        americasm_hook::patch_code(call_site, &e8).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let wrapper_addr = wrapper_mem.addr();

    let mut workers = Vec::new();
    for _ in 0..2 {
        let stop_c = Arc::clone(&stop);
        let hits_c = Arc::clone(&hits);
        workers.push(thread::spawn(move || {
            let call_fn: extern "C" fn(u64, u64, u64, u64) -> u64 =
                unsafe { std::mem::transmute(wrapper_addr) };
            while !stop_c.load(Ordering::Relaxed) {
                let sum = call_fn(10, 20, 30, 40);
                assert_eq!(sum, 100);
                hits_c.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    extern "C" fn noop_cb(_regs: *mut HookRegs, user: usize) {
        let ctr = unsafe { &*(user as *const AtomicUsize) };
        ctr.fetch_add(1, Ordering::Relaxed);
    }
    let cb_hits = AtomicUsize::new(0);
    let cb_ptr = (&cb_hits as *const AtomicUsize) as usize;

    // Installing refuses (`PeerThreadInPatchWindow`) while a worker is inside the bytes being
    // patched; the workers loop on this code, so on a busy CI machine that is routine. Retry
    // that one error, as a caller would.
    fn retry_busy<T>(mut install: impl FnMut() -> Result<T, HookError>) -> T {
        for _ in 0..10_000 {
            match install() {
                Ok(v) => return v,
                Err(HookError::PeerThreadInPatchWindow { .. }) => thread::yield_now(),
                Err(e) => panic!("hook install failed: {e:?}"),
            }
        }
        panic!("a worker stayed inside the patch window for 10,000 attempts");
    }
    for _ in 0..8 {
        let detour = retry_busy(|| unsafe { EntryDetour::install(fn_addr, noop_cb, cb_ptr) });
        let call_hook =
            retry_busy(|| unsafe { CallSiteHook::install_before(call_site, noop_cb, cb_ptr) });
        thread::yield_now();
        drop(call_hook);
        drop(detour);
    }

    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.join().expect("stress worker must exit without crashing");
    }
    assert!(hits.load(Ordering::Relaxed) > 0);
}

#[test]
fn sec28_entry_detour_and_patch_code_reject_null_or_unreadable_addresses() {
    assert!(!americasm_hook::is_code_readable(0, 32));
    assert!(!americasm_hook::is_code_readable(0x1000, 32));
    assert!(americasm_hook::is_code_readable(
        real_target_mixed as *const () as usize,
        16
    ));

    let res = unsafe { EntryDetour::install(0, dummy_cb, 0) };
    assert!(matches!(
        res,
        Err(americasm_hook::HookError::UnreadableCode { addr: 0, len: 32 })
    ));

    let res2 = unsafe { CallSiteHook::install_before(0x1000, dummy_cb, 0) };
    assert!(matches!(
        res2,
        Err(americasm_hook::HookError::UnreadableCode {
            addr: 0x1000,
            len: 5
        })
    ));

    let res3 = unsafe { americasm_hook::patch_code(0, &[0x90, 0x90]) };
    assert!(matches!(
        res3,
        Err(americasm_hook::HookError::UnreadableCode { addr: 0, len: 2 })
    ));
}

#[test]
fn skippable_call_site_hook_runs_or_skips_callee_cleanly() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    static CALLEE_RUNS: AtomicUsize = AtomicUsize::new(0);
    static SHOULD_SKIP: AtomicBool = AtomicBool::new(false);

    extern "C" fn target_callee(a: u64, b: u64) -> u64 {
        CALLEE_RUNS.fetch_add(1, Ordering::Relaxed);
        a.wrapping_add(b)
    }

    extern "C" fn skippable_cb(regs: *mut HookRegs, _user: usize) {
        let r = unsafe { &mut *regs };
        if SHOULD_SKIP.load(Ordering::Relaxed) {
            r.rax = 0xBEEF;
            r.skip_call = 1;
        }
    }

    let callee_addr = target_callee as *const () as usize;
    let mut wrapper_code = vec![0x48, 0x83, 0xEC, 0x28]; // sub rsp, 0x28
    wrapper_code.extend_from_slice(&[0xE8, 0, 0, 0, 0]); // call rel32
    wrapper_code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0xC3]); // add rsp, 0x28; ret
    let wrapper_mem = TrampolineMem::allocate_and_seal(callee_addr, &wrapper_code).unwrap();
    let call_site = wrapper_mem.addr() + 4;
    let disp = rel32(call_site + 5, callee_addr).unwrap();
    let mut e8 = [0u8; 5];
    e8[0] = 0xE8;
    e8[1..5].copy_from_slice(&disp.to_le_bytes());
    unsafe { americasm_hook::patch_code(call_site, &e8).unwrap() };

    let call_fn: extern "C" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(wrapper_mem.addr()) };

    let hook = unsafe { CallSiteHook::install_before_skippable(call_site, skippable_cb, 0).unwrap() };

    // 1. `skip_call == 0` -> original callee runs with intact args.
    SHOULD_SKIP.store(false, Ordering::Relaxed);
    CALLEE_RUNS.store(0, Ordering::Relaxed);
    assert_eq!(call_fn(17, 25), 42);
    assert_eq!(CALLEE_RUNS.load(Ordering::Relaxed), 1);

    // 2. `skip_call == 1` -> original callee is skipped and callback's `rax` is returned cleanly.
    SHOULD_SKIP.store(true, Ordering::Relaxed);
    assert_eq!(call_fn(17, 25), 0xBEEF);
    assert_eq!(CALLEE_RUNS.load(Ordering::Relaxed), 1);

    drop(hook);
    assert_eq!(call_fn(10, 20), 30);
    assert_eq!(CALLEE_RUNS.load(Ordering::Relaxed), 2);
}

#[test]
fn entry_detour_install_waits_for_threads_inside_the_prologue() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    // Five 1-byte instructions form the 5-byte patch window, so a running thread can be parked
    // on any inner boundary (target+1..target+4). The allocation is 64 KiB aligned, which used
    // to select the unsuspended single-store path in `patch_code` (hook-02).
    let fn_code: [u8; 12] = [
        0x50, // push rax
        0x58, // pop rax
        0x50, // push rax
        0x58, // pop rax
        0x90, // nop
        0x48, 0x89, 0xC8, // mov rax, rcx
        0x48, 0x01, 0xD0, // add rax, rdx
        0xC3, // ret
    ];
    let fn_mem =
        TrampolineMem::allocate_and_seal(real_target_mixed as *const () as usize, &fn_code)
            .unwrap();
    let fn_addr = fn_mem.addr();

    let stop = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for _ in 0..3 {
        let stop_c = Arc::clone(&stop);
        workers.push(thread::spawn(move || {
            let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(fn_addr) };
            while !stop_c.load(Ordering::Relaxed) {
                assert_eq!(f(2, 3), 5);
            }
        }));
    }

    for _ in 0..200 {
        let detour = loop {
            match unsafe { EntryDetour::install(fn_addr, dummy_cb, 0) } {
                Ok(d) => break d,
                // A worker stayed inside the window for every retry: try again.
                Err(americasm_hook::HookError::PeerThreadInPatchWindow { .. }) => {
                    thread::yield_now()
                }
                Err(e) => panic!("install failed: {e}"),
            }
        };
        assert_eq!(detour.prologue_len(), 5);
        drop(detour);
    }

    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.join().expect("worker must not crash");
    }
}

#[test]
fn after_hook_trampoline_registers_unwind_info_for_call_original_frame() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn RtlLookupFunctionEntry(
            control_pc: u64,
            image_base: *mut u64,
            history_table: *mut core::ffi::c_void,
        ) -> *const u32;
    }

    let target_addr = real_target_mixed as *const () as usize;
    let placeholder = [
        0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
        0xE8, 0x00, 0x00, 0x00, 0x00, // call rel32
        0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
        0xC3, // ret
    ];
    let caller_mem = TrampolineMem::allocate_and_seal(target_addr, &placeholder).unwrap();
    let call_site = caller_mem.addr() + 4;
    let disp = rel32(call_site + 5, target_addr).unwrap();
    let mut e8 = [0xE8, 0, 0, 0, 0];
    e8[1..5].copy_from_slice(&disp.to_le_bytes());
    unsafe { americasm_hook::patch_code(call_site, &e8).unwrap() };

    let hook =
        unsafe { CallSiteHook::install_after(call_site, dummy_cb, 0).expect("install_after") };
    // With no before block the stub starts with `sub rsp, 0x28` (4 bytes) and
    // `call [rip+x]` (6 bytes), so the callee's return address is trampoline + 10.
    let return_addr = (hook.trampoline_addr() + 10) as u64;
    let mut image_base = 0u64;
    let rf = unsafe {
        RtlLookupFunctionEntry(return_addr, &mut image_base, std::ptr::null_mut())
    };
    assert!(!rf.is_null(), "no RUNTIME_FUNCTION covers the call-original frame");
    assert_eq!(image_base, hook.trampoline_addr() as u64);
    // BeginAddress is the `sub rsp, 0x28` at stub offset 0.
    assert_eq!(unsafe { *rf }, 0);
    drop(hook);
}

#[test]
fn hook_registry_trips_noncritical_circuit_breaker_at_threshold_and_never_bypasses_critical() {
    use americasm_hook::{DEFAULT_CIRCUIT_BREAKER_THRESHOLD, HookCriticality, HookRegistry};

    let reg = HookRegistry::new();
    assert!(reg.is_empty());

    // 1. NonCritical cosmetic hook: trips circuit breaker after 3 caught panics.
    let cosmetic = reg.register("test::cosmetic_pause", HookCriticality::NonCritical);
    assert_eq!(cosmetic.circuit_breaker_threshold(), DEFAULT_CIRCUIT_BREAKER_THRESHOLD);
    // Re-registering the same name returns the existing slot without duplicating.
    let cosmetic_dup = reg.register("test::cosmetic_pause", HookCriticality::NonCritical);
    assert_eq!(reg.len(), 1);
    assert!(std::sync::Arc::ptr_eq(&cosmetic, &cosmetic_dup));

    // Healthy call succeeds and increments hits.
    assert_eq!(cosmetic.execute(0u32, || 42u32), 42);
    assert_eq!(cosmetic.hits(), 1);
    assert_eq!(cosmetic.panics(), 0);
    assert!(!cosmetic.is_bypassed());

    let mut body_runs = 0u32;
    for i in 1..=DEFAULT_CIRCUIT_BREAKER_THRESHOLD {
        let out = cosmetic.execute(99u32, || {
            body_runs += 1;
            panic!("synthetic cosmetic panic #{i}");
        });
        assert_eq!(out, 99);
    }
    assert_eq!(body_runs, 3);
    assert_eq!(cosmetic.panics(), 3);
    assert!(cosmetic.is_bypassed(), "NonCritical hook must trip after 3 panics");
    assert_eq!(reg.tripped_count(), 1);

    // Subsequent calls MUST auto-bypass without invoking the body or incrementing hits/panics.
    let hits_at_trip = cosmetic.hits();
    for _ in 0..5 {
        let out = cosmetic.execute(77u32, || {
            body_runs += 1;
            1234u32
        });
        assert_eq!(out, 77);
    }
    assert_eq!(body_runs, 3, "bypassed hook body must not execute");
    assert_eq!(cosmetic.hits(), hits_at_trip);
    assert_eq!(cosmetic.panics(), 3);

    // Explicit reset re-arms the hook cleanly.
    cosmetic.reset_circuit_breaker();
    assert!(!cosmetic.is_bypassed());
    assert_eq!(cosmetic.execute(0u32, || 555u32), 555);
    assert_eq!(reg.tripped_count(), 0);

    // 2. Critical hook: panics are caught & counted, NEVER auto-bypassed.
    let critical = reg.register("test::critical_tick", HookCriticality::Critical);
    let mut crit_runs = 0u32;
    for i in 1..=6 {
        let out = critical.execute(11u32, || {
            crit_runs += 1;
            panic!("synthetic critical panic #{i}");
        });
        assert_eq!(out, 11);
        assert!(
            !critical.is_bypassed(),
            "Critical hook must NEVER auto-bypass (after panic #{i})"
        );
    }
    assert_eq!(crit_runs, 6);
    assert_eq!(critical.panics(), 6);
    assert_eq!(critical.hits(), 6);
    // Still runs normally on the 7th call.
    assert_eq!(critical.execute(0u32, || 888u32), 888);
    assert_eq!(critical.hits(), 7);
}

#[test]
fn hook_registry_tracks_deterministic_max_and_p99_latency_us() {
    use americasm_hook::{HookCriticality, HookRegistry};

    let reg = HookRegistry::new();
    let slot = reg.register("test::latency_probe", HookCriticality::NonCritical);

    // Feed 100 deterministic samples: 1, 2, ..., 99, 5000 µs.
    for us in 1..=99u64 {
        slot.record_latency_us(us);
    }
    slot.record_latency_us(5_000);

    let snap = slot.snapshot();
    assert_eq!(snap.name, "test::latency_probe");
    assert_eq!(snap.max_latency_us, 5_000);
    // Nearest-rank p99 of 100 sorted values [1..=99, 5000] is index 98 => 99 µs.
    assert_eq!(snap.p99_latency_us, 99);

    let all = reg.snapshots();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0], snap);
}

#[test]
fn live_skippable_safe_and_before_after_guarded_circuit_break_cleanly() {
    use americasm_hook::{HookCriticality, global_registry};

    static CALLEE_RUNS: AtomicUsize = AtomicUsize::new(0);
    static SKIP_MODE: AtomicUsize = AtomicUsize::new(0); // 0=pass, 1=skip, 2=panic

    extern "C" fn target_add(a: u64, b: u64) -> u64 {
        CALLEE_RUNS.fetch_add(1, Ordering::Relaxed);
        a.wrapping_add(b)
    }

    fn skippable_guarded_cb(regs: &mut HookRegs, _user: usize) {
        match SKIP_MODE.load(Ordering::Relaxed) {
            1 => {
                regs.rax = 0xCAFE;
                regs.skip_call = 1;
            }
            2 => panic!("synthetic skippable panic"),
            _ => {}
        }
    }

    let callee_addr = target_add as *const () as usize;
    let mut wrapper_code = vec![0x48, 0x83, 0xEC, 0x28]; // sub rsp, 0x28
    wrapper_code.extend_from_slice(&[0xE8, 0, 0, 0, 0]); // call rel32
    wrapper_code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0xC3]); // add rsp, 0x28; ret
    let wrapper_mem = TrampolineMem::allocate_and_seal(callee_addr, &wrapper_code).unwrap();
    let call_site = wrapper_mem.addr() + 4;
    let disp = rel32(call_site + 5, callee_addr).unwrap();
    let mut e8 = [0u8; 5];
    e8[0] = 0xE8;
    e8[1..5].copy_from_slice(&disp.to_le_bytes());
    unsafe { americasm_hook::patch_code(call_site, &e8).unwrap() };

    let call_fn: extern "C" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(wrapper_mem.addr()) };

    // 1. `install_before_skippable_safe` works cleanly for skip and pass-through.
    {
        CALLEE_RUNS.store(0, Ordering::Relaxed);
        SKIP_MODE.store(1, Ordering::Relaxed);
        let _hook = unsafe {
            CallSiteHook::install_before_skippable_safe(
                call_site,
                "test::live_skippable_safe",
                skippable_guarded_cb,
                0,
            )
            .expect("install_before_skippable_safe")
        };
        assert_eq!(call_fn(3, 4), 0xCAFE);
        assert_eq!(CALLEE_RUNS.load(Ordering::Relaxed), 0);
        SKIP_MODE.store(0, Ordering::Relaxed);
        assert_eq!(call_fn(3, 4), 7);
        assert_eq!(CALLEE_RUNS.load(Ordering::Relaxed), 1);
    }

    // 2. `install_before_skippable_guarded` (`NonCritical`) trips after 3 panics and auto-bypasses
    //    so subsequent calls run the original callee cleanly even if `SKIP_MODE` is set to 1!
    {
        CALLEE_RUNS.store(0, Ordering::Relaxed);
        SKIP_MODE.store(2, Ordering::Relaxed);
        let _hook = unsafe {
            CallSiteHook::install_before_skippable_guarded(
                call_site,
                "test::live_skippable_noncritical_trip",
                HookCriticality::NonCritical,
                skippable_guarded_cb,
                0,
            )
            .expect("install_before_skippable_guarded")
        };
        for _ in 0..3 {
            assert_eq!(call_fn(10, 20), 30);
        }
        let slot = global_registry()
            .get("test::live_skippable_noncritical_trip")
            .expect("registered slot");
        assert!(slot.is_bypassed());
        assert_eq!(slot.panics(), 3);
        let hits_at_trip = slot.hits();

        // Even with SKIP_MODE=1, bypassed callback is never invoked and callee runs normally.
        SKIP_MODE.store(1, Ordering::Relaxed);
        assert_eq!(call_fn(100, 23), 123);
        assert_eq!(slot.hits(), hits_at_trip);
        assert_eq!(CALLEE_RUNS.load(Ordering::Relaxed), 4);
    }

    // 3. `install_before_after_guarded`: independent slots for before & after.
    static BEFORE_RUNS: AtomicUsize = AtomicUsize::new(0);
    fn before_ok(_regs: &mut HookRegs, _user: usize) {
        BEFORE_RUNS.fetch_add(1, Ordering::Relaxed);
    }
    fn after_panics(_regs: &mut HookRegs, _user: usize) {
        panic!("synthetic after panic");
    }
    {
        BEFORE_RUNS.store(0, Ordering::Relaxed);
        let _hook = unsafe {
            CallSiteHook::install_before_after_guarded(
                call_site,
                "test::pair_before_ok",
                before_ok,
                "test::pair_after_trips",
                after_panics,
                HookCriticality::NonCritical,
                0,
            )
            .expect("install_before_after_guarded")
        };
        for _ in 0..5 {
            assert_eq!(call_fn(5, 6), 11);
        }
        let bslot = global_registry().get("test::pair_before_ok").unwrap();
        let aslot = global_registry().get("test::pair_after_trips").unwrap();
        assert_eq!(BEFORE_RUNS.load(Ordering::Relaxed), 5);
        assert!(!bslot.is_bypassed());
        assert!(aslot.is_bypassed());
        assert_eq!(aslot.panics(), 3);
        assert_eq!(aslot.hits(), 3);
    }
}

#[test]
fn live_skippable_entry_detour_skips_the_function_or_lets_it_run() {
    use std::sync::atomic::AtomicBool;

    // The same target as the plain entry detour test: returns rcx + rdx + r8 + r9.
    let fn_code: [u8; 21] = [
        0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
        0x48, 0x89, 0xC8, // mov rax, rcx
        0x48, 0x01, 0xD0, // add rax, rdx
        0x4C, 0x01, 0xC0, // add rax, r8
        0x4C, 0x01, 0xC8, // add rax, r9
        0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
        0xC3, // ret
    ];
    let fn_mem =
        TrampolineMem::allocate_and_seal(real_target_mixed as *const () as usize, &fn_code)
            .unwrap();
    let target_fn: extern "C" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(fn_mem.addr()) };
    assert_eq!(target_fn(1, 2, 3, 4), 10);

    static SKIP: AtomicBool = AtomicBool::new(false);
    static HITS: AtomicUsize = AtomicUsize::new(0);
    fn cb(regs: &mut HookRegs, _user: usize) {
        HITS.fetch_add(1, Ordering::SeqCst);
        if SKIP.load(Ordering::SeqCst) {
            regs.rax = 777;
            regs.skip_call = 1;
        }
    }

    {
        let _detour = unsafe {
            EntryDetour::install_skippable_safe(fn_mem.addr(), "test_skippable_entry", cb, 0)
                .expect("install_skippable_safe")
        };
        // Not skipped: the function runs with its arguments intact.
        assert_eq!(target_fn(1, 2, 3, 4), 10);
        // Skipped: it returns at once with the callback's rax, and the caller's stack is whole
        // (the next call still works).
        SKIP.store(true, Ordering::SeqCst);
        assert_eq!(target_fn(1, 2, 3, 4), 777);
        assert_eq!(target_fn(5, 6, 7, 8), 777);
        SKIP.store(false, Ordering::SeqCst);
        assert_eq!(target_fn(5, 6, 7, 8), 26);
        assert_eq!(HITS.load(Ordering::SeqCst), 4);
    }
    // Unhooked on drop.
    assert_eq!(target_fn(1, 2, 3, 4), 10);
    assert_eq!(HITS.load(Ordering::SeqCst), 4);
}

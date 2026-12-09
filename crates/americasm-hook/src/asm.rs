//! Windows x64 ABI-safe trampoline code generator.
//!
//! Preserves ALL volatile integer registers (`RCX, RDX, R8, R9, RAX, R10, R11`) and
//! ALL volatile XMM registers (`XMM0..XMM5`) inside a 16-byte-aligned [`HookRegs`] frame,
//! maintains strict 16-byte `RSP` alignment + 32-byte Win64 shadow space before invoking
//! Rust `extern "C"` callbacks, and jumps via register-clobber-free `jmp qword ptr [rip+0]`.

/// Volatile x64 register snapshot passed to hook callbacks.
///
/// Callbacks may inspect OR mutate any field (for example rewriting `rcx` before a target
/// runs, or inspecting `rax` / `xmm0` after a target returns).
#[repr(C, align(16))]
#[derive(Clone, Debug, Default)]
pub struct HookRegs {
    pub rcx: u64,
    pub rdx: u64,
    pub r8: u64,
    pub r9: u64,
    pub rax: u64,
    pub r10: u64,
    pub r11: u64,
    /// When set to non-zero inside a [`crate::CallSiteHook::install_before_skippable`] callback,
    /// the trampoline skips calling the original target and returns directly to `call_site + 5`.
    pub skip_call: u64,
    pub xmm0: [u8; 16],
    pub xmm1: [u8; 16],
    pub xmm2: [u8; 16],
    pub xmm3: [u8; 16],
    pub xmm4: [u8; 16],
    pub xmm5: [u8; 16],
}

/// Callback signature invoked by generated x64 hook trampolines.
pub type HookCallback = extern "C" fn(regs: *mut HookRegs, user_data: usize);

/// Emits the register-saving callback invocation block (expects `RSP = 16n + 8` on entry
/// and restores `RSP = 16n + 8` on exit with all volatile GPR + XMM registers intact).
pub fn emit_callback_block(out: &mut Vec<u8>, callback: HookCallback, user_data: usize) {
    // sub rsp, 0xC8 (32B Win64 shadow + 160B HookRegs + 8B alignment -> RSP is 16-byte aligned!)
    out.extend_from_slice(&[0x48, 0x81, 0xEC, 0xC8, 0x00, 0x00, 0x00]);

    // Save volatile integer registers into HookRegs at [rsp + 0x20..0x58].
    out.extend_from_slice(&[0x48, 0x89, 0x4C, 0x24, 0x20]); // mov [rsp+0x20], rcx
    out.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x28]); // mov [rsp+0x28], rdx
    out.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], r8
    out.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x38]); // mov [rsp+0x38], r9
    out.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // mov [rsp+0x40], rax
    out.extend_from_slice(&[0x4C, 0x89, 0x54, 0x24, 0x48]); // mov [rsp+0x48], r10
    out.extend_from_slice(&[0x4C, 0x89, 0x5C, 0x24, 0x50]); // mov [rsp+0x50], r11
    out.extend_from_slice(&[0x48, 0xC7, 0x44, 0x24, 0x58, 0x00, 0x00, 0x00, 0x00]); // mov qword ptr [rsp+0x58], 0

    // Save volatile XMM0..XMM5 into HookRegs at [rsp + 0x60..0xC0] (16-byte aligned!).
    for n in 0u8..6 {
        let disp = 0x60u32 + u32::from(n) * 0x10;
        let modrm = 0x84 | (n << 3);
        out.extend_from_slice(&[0x0F, 0x29, modrm, 0x24]); // movaps [rsp+disp32], xmmN
        out.extend_from_slice(&disp.to_le_bytes());
    }

    // Invoke `callback(&mut HookRegs, user_data)` with Win64 ABI (rcx, rdx, 32B shadow at [rsp]).
    out.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x20]); // lea rcx, [rsp+0x20]
    out.extend_from_slice(&[0x48, 0xBA]); // mov rdx, imm64(user_data)
    out.extend_from_slice(&(user_data as u64).to_le_bytes());
    out.extend_from_slice(&[0x48, 0xB8]); // mov rax, imm64(callback)
    out.extend_from_slice(&(callback as usize as u64).to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xD0]); // call rax

    // Restore volatile XMM0..XMM5.
    for n in 0u8..6 {
        let disp = 0x60u32 + u32::from(n) * 0x10;
        let modrm = 0x84 | (n << 3);
        out.extend_from_slice(&[0x0F, 0x28, modrm, 0x24]); // movaps xmmN, [rsp+disp32]
        out.extend_from_slice(&disp.to_le_bytes());
    }

    // Restore volatile integer registers (including any mutations made by callback!).
    out.extend_from_slice(&[0x4C, 0x8B, 0x5C, 0x24, 0x50]); // mov r11, [rsp+0x50]
    out.extend_from_slice(&[0x4C, 0x8B, 0x54, 0x24, 0x48]); // mov r10, [rsp+0x48]
    out.extend_from_slice(&[0x48, 0x8B, 0x44, 0x24, 0x40]); // mov rax, [rsp+0x40]
    out.extend_from_slice(&[0x4C, 0x8B, 0x4C, 0x24, 0x38]); // mov r9,  [rsp+0x38]
    out.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x24, 0x30]); // mov r8,  [rsp+0x30]
    out.extend_from_slice(&[0x48, 0x8B, 0x54, 0x24, 0x28]); // mov rdx, [rsp+0x28]
    out.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x20]); // mov rcx, [rsp+0x20]

    // add rsp, 0xC8 (restores RSP = 16n + 8)
    out.extend_from_slice(&[0x48, 0x81, 0xC4, 0xC8, 0x00, 0x00, 0x00]);
}

/// Emits a register-clobber-free absolute 64-bit jump (`jmp qword ptr [rip + 0]; dq target`).
pub fn emit_abs_jmp(out: &mut Vec<u8>, target: usize) {
    out.extend_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    out.extend_from_slice(&(target as u64).to_le_bytes());
}

/// Builds a `before` trampoline: runs `before_cb`, then tail-jumps to `original_target`.
pub fn build_before_stub(
    original_target: usize,
    before_cb: HookCallback,
    user_data: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    emit_callback_block(&mut out, before_cb, user_data);
    emit_abs_jmp(&mut out, original_target);
    out
}

/// Builds a skippable `before` trampoline for an `E8` call-site redirect: runs `before_cb`,
/// and if `regs.skip_call != 0`, returns directly to `call_site + 5` (with all restored GPR/XMM
/// registers including any `rax` set by the callback) instead of tail-jumping to `original_target`.
pub fn build_skippable_before_stub(
    original_target: usize,
    before_cb: HookCallback,
    user_data: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(288);
    // sub rsp, 0xC8 (32B Win64 shadow + 160B HookRegs + 8B alignment -> RSP is 16-byte aligned!)
    out.extend_from_slice(&[0x48, 0x81, 0xEC, 0xC8, 0x00, 0x00, 0x00]);

    // Save volatile integer registers into HookRegs at [rsp + 0x20..0x58].
    out.extend_from_slice(&[0x48, 0x89, 0x4C, 0x24, 0x20]); // mov [rsp+0x20], rcx
    out.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x28]); // mov [rsp+0x28], rdx
    out.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], r8
    out.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x38]); // mov [rsp+0x38], r9
    out.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // mov [rsp+0x40], rax
    out.extend_from_slice(&[0x4C, 0x89, 0x54, 0x24, 0x48]); // mov [rsp+0x48], r10
    out.extend_from_slice(&[0x4C, 0x89, 0x5C, 0x24, 0x50]); // mov [rsp+0x50], r11
    out.extend_from_slice(&[0x48, 0xC7, 0x44, 0x24, 0x58, 0x00, 0x00, 0x00, 0x00]); // skip_call = 0

    // Save volatile XMM0..XMM5 into HookRegs at [rsp + 0x60..0xC0] (16-byte aligned!).
    for n in 0u8..6 {
        let disp = 0x60u32 + u32::from(n) * 0x10;
        let modrm = 0x84 | (n << 3);
        out.extend_from_slice(&[0x0F, 0x29, modrm, 0x24]); // movaps [rsp+disp32], xmmN
        out.extend_from_slice(&disp.to_le_bytes());
    }

    // Invoke `before_cb(&mut HookRegs, user_data)` with Win64 ABI.
    out.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x20]); // lea rcx, [rsp+0x20]
    out.extend_from_slice(&[0x48, 0xBA]); // mov rdx, imm64(user_data)
    out.extend_from_slice(&(user_data as u64).to_le_bytes());
    out.extend_from_slice(&[0x48, 0xB8]); // mov rax, imm64(before_cb)
    out.extend_from_slice(&(before_cb as usize as u64).to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xD0]); // call rax

    // Restore volatile XMM0..XMM5.
    for n in 0u8..6 {
        let disp = 0x60u32 + u32::from(n) * 0x10;
        let modrm = 0x84 | (n << 3);
        out.extend_from_slice(&[0x0F, 0x28, modrm, 0x24]); // movaps xmmN, [rsp+disp32]
        out.extend_from_slice(&disp.to_le_bytes());
    }

    // Restore volatile integer registers (including any mutations made by callback!).
    out.extend_from_slice(&[0x4C, 0x8B, 0x5C, 0x24, 0x50]); // mov r11, [rsp+0x50]
    out.extend_from_slice(&[0x4C, 0x8B, 0x54, 0x24, 0x48]); // mov r10, [rsp+0x48]
    out.extend_from_slice(&[0x48, 0x8B, 0x44, 0x24, 0x40]); // mov rax, [rsp+0x40]
    out.extend_from_slice(&[0x4C, 0x8B, 0x4C, 0x24, 0x38]); // mov r9,  [rsp+0x38]
    out.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x24, 0x30]); // mov r8,  [rsp+0x30]
    out.extend_from_slice(&[0x48, 0x8B, 0x54, 0x24, 0x28]); // mov rdx, [rsp+0x28]
    out.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x20]); // mov rcx, [rsp+0x20]

    // Check `regs.skip_call != 0` at [rsp + 0x58] BEFORE tearing down the stack frame.
    out.extend_from_slice(&[0x48, 0x83, 0x7C, 0x24, 0x58, 0x00]); // cmp qword ptr [rsp+0x58], 0
    // jne +21 (skip 7B `add rsp, 0xC8` + 14B `emit_abs_jmp` -> jump to skip path).
    out.extend_from_slice(&[0x75, 21]);
    // Normal path: restore RSP = 16n + 8 and tail-jump to original_target.
    out.extend_from_slice(&[0x48, 0x81, 0xC4, 0xC8, 0x00, 0x00, 0x00]); // add rsp, 0xC8
    emit_abs_jmp(&mut out, original_target);
    // Skip path: restore RSP = 16n + 8 and return directly to `call_site + 5`.
    out.extend_from_slice(&[0x48, 0x81, 0xC4, 0xC8, 0x00, 0x00, 0x00]); // add rsp, 0xC8
    out.push(0xC3); // ret
    out
}

/// Builds an `after` (or `before + after`) trampoline for an `E8` call-site redirect:
/// optionally runs `before_cb`, calls `original_target` with 16-byte aligned stack & 32 B
/// shadow space, runs `after_cb` (with `rax`/`xmm0` holding return value), and returns to caller.
pub fn build_after_stub(
    original_target: usize,
    before_cb: Option<HookCallback>,
    after_cb: HookCallback,
    user_data: usize,
) -> Vec<u8> {
    build_after_stub_with_unwind(original_target, before_cb, after_cb, user_data).0
}

/// Same as [`build_after_stub`], plus an x64 `UNWIND_INFO` and one `RUNTIME_FUNCTION` appended
/// after the code. They describe the `sub rsp, 0x28; call [original]; add rsp, 0x28` frame that
/// is live while the original callee runs, so the system unwinder can walk from the callee back
/// to `call_site + 5` (hook-03). Returns the stub and the byte offset of that `RUNTIME_FUNCTION`;
/// its RVAs are relative to the stub start. Register it with
/// [`crate::trampoline::register_trampoline_unwind`] once the stub is sealed.
pub fn build_after_stub_with_unwind(
    original_target: usize,
    before_cb: Option<HookCallback>,
    after_cb: HookCallback,
    user_data: usize,
) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(512);
    if let Some(before) = before_cb {
        emit_callback_block(&mut out, before, user_data);
    }

    let frame_begin = out.len();
    // sub rsp, 0x28 (32B shadow + 8B alignment -> 16B aligned before `call`)
    out.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]);

    // call qword ptr [rip + disp32_to_target_slot]
    out.extend_from_slice(&[0xFF, 0x15]);
    let disp_pos = out.len();
    out.extend_from_slice(&0i32.to_le_bytes());
    let next_rip_off = out.len();

    // add rsp, 0x28 (back to RSP = 16n + 8)
    out.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28]);
    // The callee's return address (`next_rip_off`) must fall inside the registered range.
    let frame_end = out.len();

    // Invoke `after_cb` (preserves RAX & XMM0 return values!).
    emit_callback_block(&mut out, after_cb, user_data);

    // ret (back to original caller after `call_site + 5`)
    out.push(0xC3);

    // 8-byte aligned data slot holding `original_target`.
    while !out.len().is_multiple_of(8) {
        out.push(0xCC);
    }
    let slot_off = out.len();
    let disp = (slot_off - next_rip_off) as i32;
    out[disp_pos..disp_pos + 4].copy_from_slice(&disp.to_le_bytes());
    out.extend_from_slice(&(original_target as u64).to_le_bytes());

    // UNWIND_INFO (DWORD aligned: `out.len()` is a multiple of 8 here).
    let unwind_info_off = out.len();
    out.extend_from_slice(&[
        0x01, // Version 1, no flags
        0x04, // SizeOfProlog: `sub rsp, 0x28` is 4 bytes
        0x01, // CountOfCodes
        0x00, // no frame register
        0x04, // UNWIND_CODE.CodeOffset: end of `sub rsp, 0x28`
        0x42, // UnwindOp = UWOP_ALLOC_SMALL (2), OpInfo = 4 -> 4 * 8 + 8 = 0x28 bytes
        0x00, 0x00, // pad the code array to an even count
    ]);
    // RUNTIME_FUNCTION { BeginAddress, EndAddress, UnwindData } as RVAs from the stub start.
    let runtime_function_off = out.len();
    out.extend_from_slice(&(frame_begin as u32).to_le_bytes());
    out.extend_from_slice(&(frame_end as u32).to_le_bytes());
    out.extend_from_slice(&(unwind_info_off as u32).to_le_bytes());
    (out, runtime_function_off)
}

/// Builds an entry-detour trampoline: runs `callback`, executes the copied `prologue_bytes`,
/// and jumps to `resume_addr` (`target_fn + prologue_bytes.len()`).
pub fn build_detour_stub(
    prologue_bytes: &[u8],
    resume_addr: usize,
    callback: HookCallback,
    user_data: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + prologue_bytes.len());
    emit_callback_block(&mut out, callback, user_data);
    out.extend_from_slice(prologue_bytes);
    emit_abs_jmp(&mut out, resume_addr);
    out
}

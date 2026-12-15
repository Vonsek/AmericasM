//! Every game native by hash: resolves handlers from the unified `.pdata` boot index in
//! [`crate::native_invoker`] and provides the synchronous caller for client scripts
//! (`InvokeNative` and friends).
//!
//! [`invoke`] calls a handler the way the script VM does (`NativeCallContext`), only while the
//! client is inside an active (non-paused) script tick on this thread ([`ScriptTickScope`]) and
//! `native_invoker::is_active()` is true.

use std::cell::Cell;
use std::ffi::CString;

use americasm_script_lua::{NativeArg, NativeResult, pack_args};

use crate::native_invoker::NativeCallContext;
use crate::process_mem::{MAX_USER_ADDR, MIN_USER_ADDR, ProcessMemory};

/// Argument slots given to every call: the script's arguments, then zeros, so a native that
/// reads more arguments than it was given reads zeros, not our stack.
const ARG_SLOTS: usize = 32;
/// Longest string read back for `InvokeNativeString`.
const MAX_RESULT_STRING: usize = 1024;

/// Number of natives currently indexed in the unified `.pdata` boot index (`crate::native_invoker`).
pub fn active_count() -> Option<usize> {
    let pdata_len = crate::native_invoker::native_index_len();
    (pdata_len > 0).then_some(pdata_len)
}

/// Resolves a 64-bit native hash from the unified `.pdata` boot index (`crate::native_invoker`).
pub fn lookup(hash: u64) -> Option<usize> {
    crate::native_invoker::resolve_native_handler(hash)
}

thread_local! {
    static IN_SCRIPT_TICK: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as inside the game's active script tick while it lives; natives are only
/// called inside one.
pub struct ScriptTickScope {
    prev: bool,
}

impl ScriptTickScope {
    pub fn enter(active: bool) -> Self {
        let prev = IN_SCRIPT_TICK.with(|c| c.replace(active));
        Self { prev }
    }
}

impl Drop for ScriptTickScope {
    fn drop(&mut self) {
        IN_SCRIPT_TICK.with(|c| c.set(self.prev));
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct Slot16([u64; 2]);

/// 16-byte aligned argument slots buffer passed as `NativeCallContext::args` so SSE/AVX `movaps`
/// reads inside RAGE9 native handlers can never `#GP` fault (P1-3).
#[repr(C, align(16))]
struct AlignedArgSlots([u64; ARG_SLOTS]);

impl Default for AlignedArgSlots {
    fn default() -> Self {
        Self([0u64; ARG_SLOTS])
    }
}

const _: () = assert!(std::mem::align_of::<Slot16>() == 16);
const _: () = assert!(std::mem::align_of::<AlignedArgSlots>() == 16);
const _: () = assert!(std::mem::align_of::<Slot16Ret>() == 16);

/// Calls the native `hash` with `args` (see `americasm_script_lua::natives_lua`).
pub fn invoke(
    hash: u64,
    args: &[NativeArg],
    want_string: bool,
    return_count: u32,
) -> Result<NativeResult, String> {
    if !IN_SCRIPT_TICK.with(Cell::get) {
        return Err("game natives run only during the script tick".to_owned());
    }
    if !crate::native_invoker::is_active() {
        return Err("game natives are inactive".to_owned());
    }
    if active_count().is_none() {
        return Err("the native table is still being built".to_owned());
    }
    let handler = lookup(hash)
        .ok_or_else(|| format!("no game native with hash 0x{hash:016x}"))?;
    let (packed, ptr_slots) = pack_args(args);
    if packed.len() > ARG_SLOTS {
        return Err(format!("a native takes at most {ARG_SLOTS} argument slots"));
    }
    let strings: Vec<CString> = args
        .iter()
        .filter_map(|a| match a {
            NativeArg::Str(s) => Some(CString::new(s.as_str()).map_err(|_| "NUL in a string")),
            _ => None,
        })
        .collect::<Result<_, _>>()?;
    let out_count = args
        .iter()
        .filter(|a| {
            matches!(
                a,
                NativeArg::OutInt | NativeArg::OutFloat | NativeArg::OutVector
            )
        })
        .count();
    let mut outs = vec![Slot16::default(); out_count];
    let mut slots = AlignedArgSlots::default();
    slots.0[..packed.len()].copy_from_slice(&packed);
    // Pointer slots in argument order: strings and out-buffers interleaved as the args are.
    let (mut si, mut oi) = (0usize, 0usize);
    let mut pi = ptr_slots.iter();
    for a in args {
        let addr = match a {
            NativeArg::Str(_) => {
                let p = strings[si].as_ptr() as u64;
                si += 1;
                p
            }
            NativeArg::OutInt | NativeArg::OutFloat | NativeArg::OutVector => {
                let p = outs[oi].0.as_mut_ptr() as u64;
                oi += 1;
                p
            }
            _ => continue,
        };
        if let Some(&slot) = pi.next() {
            slots.0[slot] = addr;
        }
    }
    let mut ret = Slot16Ret::default();
    let mut ctx = NativeCallContext {
        args: slots.0.as_ptr(),
        return_value: ret.0.as_mut_ptr(),
        arg_count: packed.len() as u32,
        return_count: return_count.clamp(1, 4),
        scratch_ptrs: [0; 4],
        scratch_vecs: [[0.0; 4]; 4],
    };
    type Handler = unsafe extern "C" fn(*mut NativeCallContext);
    // SAFETY: `handler` is a function the image's own exception directory lists, whose code
    // writes this hash for itself (a native handler); we are on the game's script thread inside
    // its active script tick (checked above), where the VM calls handlers the same way.
    unsafe {
        let f: Handler = std::mem::transmute::<usize, Handler>(handler);
        f(&mut ctx);
    }
    let string = if want_string {
        read_c_string(ret.0[0] as usize)
    } else {
        None
    };
    Ok(NativeResult {
        ret: ret.0,
        outs: outs.iter().map(|o| o.0).collect(),
        string,
    })
}

#[repr(C, align(16))]
#[derive(Default)]
struct Slot16Ret([u64; 4]);

fn read_c_string(addr: usize) -> Option<String> {
    let mem = crate::process_mem::SelfProcessMemory::new();
    read_c_string_from(&mem, addr)
}

/// Reads a NUL-terminated UTF-8 string from `mem` at `addr`, clamping each chunk to the current
/// 4 KiB page boundary so a valid string terminating near an unmapped next page succeeds cleanly.
fn read_c_string_from<M: ProcessMemory>(mem: &M, addr: usize) -> Option<String> {
    if !(MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr) {
        return None;
    }
    let mut buf = [0u8; MAX_RESULT_STRING];
    let mut len = 0;
    while len < MAX_RESULT_STRING {
        let cur_addr = addr.checked_add(len)?;
        let page_rem = 4096 - (cur_addr & 0xFFF);
        let chunk = (MAX_RESULT_STRING - len).min(64).min(page_rem);
        if !mem.read_bytes(cur_addr, &mut buf[len..len + chunk]) {
            break;
        }
        if let Some(nul) = buf[len..len + chunk].iter().position(|&b| b == 0) {
            return Some(String::from_utf8_lossy(&buf[..len + nul]).into_owned());
        }
        len += chunk;
    }
    (len > 0).then(|| String::from_utf8_lossy(&buf[..len]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_mem::FakeMemory;

    #[test]
    fn p1_3_invoke_slot_buffers_are_16_byte_aligned() {
        assert_eq!(std::mem::align_of::<AlignedArgSlots>(), 16);
        assert_eq!(std::mem::align_of::<Slot16>(), 16);
        assert_eq!(std::mem::align_of::<Slot16Ret>(), 16);
        let slots = AlignedArgSlots::default();
        assert_eq!((slots.0.as_ptr() as usize) % 16, 0);
    }

    #[test]
    fn natives_refuse_outside_script_tick_or_when_inactive() {
        let err = invoke(0x1111, &[], false, 1).unwrap_err();
        assert!(err.contains("script tick"), "{err}");

        let _scope = ScriptTickScope::enter(true);
        if !crate::native_invoker::is_active() {
            let err = invoke(0x1111, &[], false, 1).unwrap_err();
            assert!(err.contains("inactive"), "{err}");
        }
    }

    #[test]
    fn p2_1_read_c_string_succeeds_across_end_of_mapped_page() {
        let mut mem = FakeMemory::new();
        // Place "hello\0" right at the end of a 4 KiB page (`0x2000_0FFA..=0x2000_0FFF`), leaving
        // the next page (`0x2000_1000..`) completely unmapped!
        let addr = 0x2000_0FFAusize;
        mem.write_bytes(addr, b"hello\0");
        assert_eq!(read_c_string_from(&mem, addr).as_deref(), Some("hello"));
    }
}

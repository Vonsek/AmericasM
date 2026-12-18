//! Calls the game makes on its UI objects, watched: each slot of a class's vtable goes through a
//! small thunk that hands the object to us and goes on into the game's function with every
//! argument as it was.
//!
//! The UI panel classes (the panel and its holder part) are shared: a pause menu entry, a part of
//! the settings screen, a map row are all such panels. Their vtables are hooked once, whichever
//! feature asks first ([`hook_panels`]), and each call is handed to every feature that wants
//! panels ([`crate::settings_tabs`], [`crate::pause_trim`]) from one place ([`on_panel_call`]).
//! Other classes are hooked with a callback of their own ([`hook_vtable`]); a vtable is never
//! hooked twice.

use std::sync::Mutex;

/// Where a UI panel's data id is.
pub const PANEL_ID: usize = 0x80;
/// Slots of the two panel classes' vtables that are hooked (at most; the walk stops at an entry
/// that is not the title's code).
pub const PANEL_VT_SLOTS: usize = 107;

/// A callback before a slot's call: `(slot, this)`. Slot 0 is the destructor.
pub type SlotCallback = extern "system" fn(u32, usize);

/// The vtables hooked so far: (vtable, callback, slots hooked).
#[cfg_attr(not(windows), allow(dead_code))]
static HOOKED: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());
/// Keeps the thunks alive for the process.
#[cfg_attr(not(windows), allow(dead_code))]
static CODE: Mutex<Vec<americasm_hook::TrampolineMem>> = Mutex::new(Vec::new());

/// Could be an object of the game's heap (which sits above 4 GiB).
pub fn heap(p: usize) -> bool {
    (0x1_0000_0000..0x7fff_0000_0000).contains(&p) && p.is_multiple_of(8)
}

/// Has [`on_panel_call`] called before every call on the two UI panel classes (`vt_panel`,
/// `vt_holder_part`, absolute). Once: a later call finds them hooked and returns the same count.
/// Returns the slots hooked.
///
/// # Safety
/// `image` must be the running title and both vtables its UI panel classes'.
pub unsafe fn hook_panels(
    image: usize,
    vt_panel: usize,
    vt_holder_part: usize,
) -> Result<usize, String> {
    let cb: SlotCallback = on_panel_call;
    // SAFETY: the caller's promise.
    unsafe {
        Ok(hook_vtable(image, vt_panel, PANEL_VT_SLOTS, cb)?
            + hook_vtable(image, vt_holder_part, PANEL_VT_SLOTS, cb)?)
    }
}

/// Before each call on a UI panel: hands it to the features that want panels.
extern "system" fn on_panel_call(slot: u32, this: usize) {
    // The game calls this on its UI thread: a panic must never unwind into it.
    americasm_hook::ffi_guard("asi::on_panel_call", (), || {
        if slot == 0 || !heap(this) {
            return;
        }
        // SAFETY: a live panel the game is calling; all are 0x1c8 bytes or more.
        let id = unsafe { ((this + PANEL_ID) as *const u64).read() };
        crate::pause_trim::panel_called(id, this);
        crate::settings_tabs::panel_called(id, this);
    });
}

/// One vtable slot's thunk size.
#[cfg_attr(not(windows), allow(dead_code))]
const THUNK: usize = 112;

/// A thunk that keeps every argument register (and rax, r10, r11, xmm0-3), calls
/// `callback(slot, rcx)` and jumps on to the original entry stored in its last 8 bytes.
/// Position independent.
#[cfg_attr(not(windows), allow(dead_code))]
fn slot_thunk(slot: u32, callback: usize, orig: usize) -> Vec<u8> {
    let mut c: Vec<u8> = vec![
        0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x50, 0x41, 0x52, 0x41, 0x53, // pushes
        0x48, 0x83, 0xec, 0x60, // sub rsp, 0x60
        0xf3, 0x0f, 0x7f, 0x44, 0x24, 0x20, // movdqu [rsp+0x20], xmm0
        0xf3, 0x0f, 0x7f, 0x4c, 0x24, 0x30, // xmm1
        0xf3, 0x0f, 0x7f, 0x54, 0x24, 0x40, // xmm2
        0xf3, 0x0f, 0x7f, 0x5c, 0x24, 0x50, // xmm3
        0x48, 0x89, 0xca, // mov rdx, rcx
        0xb9, // mov ecx, slot
    ];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[0x48, 0xb8]); // mov rax, callback
    c.extend_from_slice(&(callback as u64).to_le_bytes());
    c.extend_from_slice(&[0xff, 0xd0]); // call rax
    c.extend_from_slice(&[
        0xf3, 0x0f, 0x6f, 0x44, 0x24, 0x20, // movdqu xmm0, [rsp+0x20]
        0xf3, 0x0f, 0x6f, 0x4c, 0x24, 0x30, 0xf3, 0x0f, 0x6f, 0x54, 0x24, 0x40, 0xf3, 0x0f, 0x6f,
        0x5c, 0x24, 0x50, 0x48, 0x83, 0xc4, 0x60, // add rsp, 0x60
        0x41, 0x5b, 0x41, 0x5a, 0x58, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, // pops
        0xff, 0x25, // jmp [rip+d]
    ]);
    let d = (THUNK - 8) as i64 - (c.len() + 4) as i64;
    c.extend_from_slice(&(d as i32).to_le_bytes());
    c.resize(THUNK - 8, 0xcc);
    c.extend_from_slice(&(orig as u64).to_le_bytes());
    c
}

/// What hooking `vt` with `callback` comes to, given the vtables hooked so far: `Some(n)` when
/// it is hooked already with the same callback (`n` slots), an error when with another one,
/// `None` when it is not hooked yet.
#[cfg_attr(not(windows), allow(dead_code))]
fn already_hooked(
    hooked: &[(usize, usize, usize)],
    vt: usize,
    callback: usize,
) -> Option<Result<usize, String>> {
    let &(_, cb, n) = hooked.iter().find(|h| h.0 == vt)?;
    Some(if cb == callback {
        Ok(n)
    } else {
        Err(format!("vtable {vt:#x} is hooked with another callback"))
    })
}

/// Has `callback(slot, this)` called before every slot of the vtable at `vt` (at most
/// `max_slots`; it ends early at an entry that is not the title's code). A vtable already hooked
/// with the same callback is left as it is. Returns the slots hooked.
///
/// # Safety
/// `vt` must be a vtable of the running title (`image`) with at least the slots it walks.
#[cfg(windows)]
pub unsafe fn hook_vtable(
    image: usize,
    vt: usize,
    max_slots: usize,
    callback: SlotCallback,
) -> Result<usize, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    let cb = callback as *const () as usize;
    let mut hooked = HOOKED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = already_hooked(&hooked, vt, cb) {
        return r;
    }
    // The title's code lies below its vtables.
    let code = image + 0x1000..vt;
    // SAFETY: reading the title's vtable.
    let n = (0..max_slots)
        .take_while(|&i| code.contains(&unsafe { ((vt + i * 8) as *const usize).read() }))
        .count();
    if n == 0 {
        return Err(format!("vtable {:#x}: no code entries", vt - image));
    }
    let mut block = Vec::with_capacity(n * THUNK);
    for i in 0..n {
        // SAFETY: an entry counted above.
        let orig = unsafe { ((vt + i * 8) as *const usize).read() };
        block.extend(slot_thunk(i as u32, cb, orig));
    }
    let mem =
        americasm_hook::TrampolineMem::allocate_and_seal(vt, &block).map_err(|e| e.to_string())?;
    let mut old = 0u32;
    // SAFETY: the title's vtable, unprotected around our writes; aligned 8-byte stores.
    unsafe {
        if VirtualProtect(vt as *const _, n * 8, PAGE_READWRITE, &mut old) == 0 {
            return Err("vtable protect failed".into());
        }
        for i in 0..n {
            let slot = &*((vt + i * 8) as *const AtomicUsize);
            slot.store(mem.addr() + i * THUNK, Ordering::Release);
        }
        let mut tmp = 0u32;
        VirtualProtect(vt as *const _, n * 8, old, &mut tmp);
    }
    CODE.lock().unwrap_or_else(|e| e.into_inner()).push(mem);
    hooked.push((vt, cb, n));
    Ok(n)
}

/// See the Windows one.
///
/// # Safety
/// None needed: nothing is hooked here.
#[cfg(not(windows))]
pub unsafe fn hook_vtable(
    _image: usize,
    _vt: usize,
    _max_slots: usize,
    _callback: SlotCallback,
) -> Result<usize, String> {
    Err("windows only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_thunk_jumps_on_to_the_entry_it_replaced() {
        let t = slot_thunk(7, 0x1122_3344_5566_7788, 0x0000_7ff6_1234_5678);
        assert_eq!(t.len(), THUNK);
        assert_eq!(&t[THUNK - 8..], &0x0000_7ff6_1234_5678u64.to_le_bytes());
        // `jmp [rip+d]` lands on the stored entry, wherever the thunk is.
        let at = t.windows(2).rposition(|w| w == [0xff, 0x25]).unwrap();
        let d = i32::from_le_bytes(t[at + 2..at + 6].try_into().unwrap()) as usize;
        assert_eq!(at + 6 + d, THUNK - 8);
        // The slot goes in ecx.
        let ecx = t.iter().position(|&b| b == 0xb9).unwrap();
        assert_eq!(&t[ecx + 1..ecx + 5], &7u32.to_le_bytes());
    }

    #[test]
    fn a_vtable_is_hooked_once() {
        let hooked = [(0x1000, 0xaa, 107), (0x2000, 0xbb, 28)];
        assert_eq!(already_hooked(&hooked, 0x1000, 0xaa), Some(Ok(107)));
        assert!(matches!(
            already_hooked(&hooked, 0x2000, 0xaa),
            Some(Err(_))
        ));
        assert_eq!(already_hooked(&hooked, 0x3000, 0xaa), None);
    }

    #[test]
    fn only_heap_objects_are_looked_at() {
        assert!(!heap(0x7ff6_0000_0000 + 1));
        assert!(!heap(0x1000));
        assert!(heap(0x2_0000_0000));
    }
}

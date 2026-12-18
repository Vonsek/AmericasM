//! #258: a dead listener in the ped event relay for component 37.
//!
//! A ped job on a worker thread (`0x86EF90`) toggles each ped's active bit; the relay listener
//! (vtable `0x6567B60`, vfunc `0x20A4500`) maps the ped index to a component-37 index and calls
//! `event_list_broadcast` (`0x4E98DD0`) on its child list at `relay + 0x28`. That function calls
//! `vtbl[1]` of every entry without checking it, so an entry freed without being unregistered
//! (seen with a garbage vtable) crashes reading `[vtbl+8]` at `0x4E98E1A`.
//!
//! The list is an `atArray<Listener*>`: data at `+0x00`, `u16` count at `+0x08`, `u16`
//! capacity at `+0x0A`, plain 8-byte pointers. It is built once at start (`0x1F45850`) and never
//! changed while the game runs, and the broadcast takes no lock, so dropping dead entries right
//! before the call is safe. The two call sites are copies of a template that exists 52 and 87
//! times; the right copy is the one whose earlier call goes to `comp37_handle_to_index`
//! (`americasm-signatures.toml`).

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "listener-list",
    issue: "#258 (#284, #286)",
    signature: "title-<build>+0x04e98e1a (read, ACCESS_VIOLATION)",
    summary: "A ped event relay calls a listener that was freed without being unregistered, and the game reads its broken vtable.",
    reproduce: "Not reproduced on demand: seen once on a busy RP server (remote cars spawning and despawning) on 3.6.0.",
    engine_site: "event_list_broadcast 0x4E98DD0 from relay vfunc 0x20A4500, call sites 0x20A45AD and 0x20A4628 (ENGINE_ATLAS CRASH40)",
    fix: "stability_hooks::on_before_listener_broadcast (crash_fixes::listener_list::compact)",
    test: "crash_fixes::listener_list::tests",
};

/// Broadcast call site template (`0x20A4568` on Series X 1.0.2.1).
pub const BROADCAST_TEMPLATE: &str = "8B 8C 0A 9C 00 00 00 48 8D 54 24 2C E8 ?? ?? ?? ?? 84 C0 75 21 48 83 C4 30 5B 5F 5E C3 41 89 D0 48 8D 0D ?? ?? ?? ?? 48 89 F2 48 83 C4 30 5B 5F 5E E9 ?? ?? ?? ?? 0F B7 54 24 2C 48 83 C6 28 41 89 F8 48 89 F1 E8 ?? ?? ?? ?? EB";
/// Offset of the call to `comp37_handle_to_index` in [`BROADCAST_TEMPLATE`].
pub const BROADCAST_CALLEE_AT: usize = 12;
/// Offset of the hooked broadcast call in [`BROADCAST_TEMPLATE`].
pub const BROADCAST_HOOK_AT: usize = 69;

/// Deferred broadcast template (`0x20A45D0`).
pub const DEFERRED_TEMPLATE: &str = "56 48 83 EC 30 48 8B 05 ?? ?? ?? ?? 48 89 CE 0F B7 CA 4C 8B 40 28 41 8B 14 88 C4 E2 68 F2 50 30 75 21 48 8B 10 48 85 D2 74 19 0F AF 48 08 8B 8C 0A 9C 00 00 00 48 8D 54 24 2C E8 ?? ?? ?? ?? 84 C0 75 06 48 83 C4 30 5E C3 0F B7 54 24 2C 48 83 C6 28 45 31 C0 48 89 F1 E8 ?? ?? ?? ?? EB";
pub const DEFERRED_CALLEE_AT: usize = 58;
pub const DEFERRED_HOOK_AT: usize = 88;

/// Largest list the fix touches (the real one holds a handful of sets).
const MAX_ENTRIES: usize = 1024;

fn parse(template: &str) -> Vec<Option<u8>> {
    template
        .split_whitespace()
        .map(|t| u8::from_str_radix(t, 16).ok())
        .collect()
}

/// The hook RVA in `text` (loaded at `text_rva`): the one copy of `template` whose call at
/// `callee_at` goes to `callee_rva`. `None` unless exactly one copy matches.
pub fn find_site(
    text: &[u8],
    text_rva: usize,
    template: &str,
    callee_at: usize,
    hook_at: usize,
    callee_rva: usize,
) -> Option<usize> {
    let pat = parse(template);
    if pat.get(callee_at) != Some(&Some(0xE8)) || pat.get(hook_at) != Some(&Some(0xE8)) {
        return None;
    }
    let mut found = None;
    for i in callee_at..text.len().saturating_sub(5) {
        if text[i] != 0xE8 {
            continue;
        }
        let rel = i32::from_le_bytes([text[i + 1], text[i + 2], text[i + 3], text[i + 4]]);
        let next = (text_rva + i + 5) as i64;
        if next + i64::from(rel) != callee_rva as i64 {
            continue;
        }
        let start = i - callee_at;
        let Some(window) = text.get(start..start + pat.len()) else {
            continue;
        };
        if pat
            .iter()
            .zip(window)
            .all(|(p, b)| p.is_none_or(|p| p == *b))
        {
            if found.is_some() {
                return None;
            }
            found = Some(text_rva + start + hook_at);
        }
    }
    found
}

/// Drops entries that are no longer live objects from the listener list at `list`: null,
/// unreadable, or a vtable / `vtbl[1]` outside the title image `(base, size)`. `readable` and
/// `writable` check address ranges. Returns the number removed.
///
/// # Safety
/// `readable`/`writable` must only say yes for memory that can be read/written.
pub unsafe fn compact(
    list: usize,
    image: (usize, usize),
    readable: &dyn Fn(usize, usize) -> bool,
    writable: &dyn Fn(usize, usize) -> bool,
) -> usize {
    let (base, size) = image;
    if base == 0 || size == 0 || list < 0x1_0000 || !readable(list, 0x0c) {
        return 0;
    }
    let in_image = |p: usize| p >= base && p < base.saturating_add(size);
    // SAFETY: every read and write is preceded by a range check.
    unsafe {
        let data = (list as *const usize).read_unaligned();
        let count = usize::from(((list + 8) as *const u16).read_unaligned());
        let cap = usize::from(((list + 0x0a) as *const u16).read_unaligned());
        if count == 0 || count > MAX_ENTRIES || count > cap {
            return 0;
        }
        let bytes = count * 8;
        if data < 0x1_0000
            || !readable(data, bytes)
            || !writable(data, bytes)
            || !writable(list + 8, 2)
        {
            return 0;
        }
        let mut w = 0usize;
        for r in 0..count {
            let obj = ((data + r * 8) as *const usize).read_unaligned();
            let keep = obj >= 0x1_0000 && readable(obj, 8) && {
                let vt = (obj as *const usize).read_unaligned();
                in_image(vt)
                    && readable(vt + 8, 8)
                    && in_image(((vt + 8) as *const usize).read_unaligned())
            };
            if keep {
                if w != r {
                    ((data + w * 8) as *mut usize).write_unaligned(obj);
                }
                w += 1;
            }
        }
        if w != count {
            ((list + 8) as *mut u16).write_unaligned(w as u16);
        }
        count - w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(template: &str, fill: u8) -> Vec<u8> {
        parse(template)
            .into_iter()
            .map(|b| b.unwrap_or(fill))
            .collect()
    }

    fn put_call(text: &mut [u8], at: usize, text_rva: usize, target: usize) {
        let rel = (target as i64 - (text_rva + at + 5) as i64) as i32;
        text[at] = 0xE8;
        text[at + 1..at + 5].copy_from_slice(&rel.to_le_bytes());
    }

    #[test]
    fn finds_only_the_copy_that_calls_the_component_37_helper() {
        let rva = 0x1000;
        let one = bytes(BROADCAST_TEMPLATE, 0x90);
        let mut text = vec![0xCCu8; 64];
        let a = text.len();
        text.extend_from_slice(&one);
        let b = text.len();
        text.extend_from_slice(&one);
        text.extend_from_slice(&[0xCC; 64]);
        put_call(&mut text, a + BROADCAST_CALLEE_AT, rva, 0x9000); // another component
        put_call(&mut text, b + BROADCAST_CALLEE_AT, rva, 0x8000);
        let site = find_site(
            &text,
            rva,
            BROADCAST_TEMPLATE,
            BROADCAST_CALLEE_AT,
            BROADCAST_HOOK_AT,
            0x8000,
        );
        assert_eq!(site, Some(rva + b + BROADCAST_HOOK_AT));
        // Two copies calling it: ambiguous, no hook.
        put_call(&mut text, a + BROADCAST_CALLEE_AT, rva, 0x8000);
        assert_eq!(
            find_site(
                &text,
                rva,
                BROADCAST_TEMPLATE,
                BROADCAST_CALLEE_AT,
                BROADCAST_HOOK_AT,
                0x8000
            ),
            None
        );
        let d = bytes(DEFERRED_TEMPLATE, 0x90);
        let mut text = vec![0xCCu8; 8];
        text.extend_from_slice(&d);
        put_call(&mut text, 8 + DEFERRED_CALLEE_AT, rva, 0x8000);
        assert_eq!(
            find_site(
                &text,
                rva,
                DEFERRED_TEMPLATE,
                DEFERRED_CALLEE_AT,
                DEFERRED_HOOK_AT,
                0x8000
            ),
            Some(rva + 8 + DEFERRED_HOOK_AT)
        );
    }

    #[test]
    fn drops_freed_listeners_and_keeps_live_ones() {
        // A fake image holding a vtable whose slot 1 points into the image.
        let mut image = vec![0usize; 8];
        let base = image.as_ptr() as usize;
        let size = image.len() * 8;
        image[1] = base + 0x30;
        let vt_ok = base;
        let live_a: Box<usize> = Box::new(vt_ok);
        let live_b: Box<usize> = Box::new(vt_ok);
        let garbage: Box<usize> = Box::new(0x4141_4141_4141_4141); // freed: junk vtable
        let mut data = vec![
            &*live_a as *const usize as usize,
            0,
            &*garbage as *const usize as usize,
            &*live_b as *const usize as usize,
        ];
        let mut list = [0u8; 12];
        list[..8].copy_from_slice(&(data.as_mut_ptr() as usize).to_le_bytes());
        list[8..10].copy_from_slice(&4u16.to_le_bytes());
        list[10..12].copy_from_slice(&16u16.to_le_bytes());
        let mem = |p: usize, _n: usize| p >= 0x1_0000 && p != 0x4141_4141_4141_4141;
        let removed = unsafe { compact(list.as_ptr() as usize, (base, size), &mem, &mem) };
        assert_eq!(removed, 2);
        assert_eq!(u16::from_le_bytes([list[8], list[9]]), 2);
        assert_eq!(data[0], &*live_a as *const usize as usize);
        assert_eq!(data[1], &*live_b as *const usize as usize);
        // Nothing to drop the second time.
        assert_eq!(
            unsafe { compact(list.as_ptr() as usize, (base, size), &mem, &mem) },
            0
        );
        drop(image);
    }
}

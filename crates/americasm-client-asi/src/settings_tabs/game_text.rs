//! Texts of ours in the game's own text table, so the settings screen can show our labels
//! (build b99f876b layouts).
//!
//! - A table starts with [`MAGIC`] (u32), then its entry count shifted left by 4 (u32), the
//!   entry array at +0x08 and the lookup at +0x28.
//! - An entry is 16 bytes: the entries' vtable (in the image) at +0, the text (a NUL-terminated
//!   UTF-8 string) at +8. Our entries copy the vtable from the table's first entry.
//! - The lookup is 4096 groups of 0x110 bytes: 16 tag bytes, then 16 slots of 16 bytes (key u32
//!   at +0, entry pointer at +8). A key's group is `(key >> 7) & 0xfff`.
//!
//! Our keys are a hash of our own ([`our_key`]), so they never meet the game's. The table is
//! rebuilt when the game's language changes, so [`keep`] finds it again and puts our entries
//! back every few seconds.

use std::ffi::CString;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// First u32 of a text table.
const MAGIC: u32 = 0xa847_8889;
/// Smaller tables (mission text) also exist; the game's main one has tens of thousands.
const MIN_ENTRIES: u32 = 0x1000;
/// Entry count above which a table is likely the game's main global text table rather than an
/// early-loaded secondary/mission table. While below this threshold, [`keep`] rescans on every
/// tick so latching an early non-main table never leaves Settings tab labels permanently blank.
const MAIN_TABLE_CONFIDENT_ENTRIES: u32 = 0x8000;
const GROUP: usize = 0x110;
/// A lookup slot's tag when the slot is empty.
const EMPTY: u8 = 0x80;

/// Memory to read: the process itself, or a fake one in tests.
pub trait Memory {
    /// Committed readable regions (base, size).
    fn regions(&self) -> Vec<(usize, usize)>;
    fn read(&self, at: usize, buf: &mut [u8]) -> bool;
}

/// This process, read without faulting.
#[cfg(windows)]
pub struct SelfProcess;

#[cfg(windows)]
impl Memory for SelfProcess {
    fn regions(&self) -> Vec<(usize, usize)> {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
            PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
        };
        let mut out = Vec::new();
        let mut at = 0x1_0000usize;
        while at < 0x7fff_ffff_0000 {
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: `VirtualQuery` only fills `mbi`.
            let n = unsafe {
                VirtualQuery(
                    at as *const _,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if n == 0 || mbi.RegionSize == 0 {
                break;
            }
            // The text table and its lookup are written to (our entries go in): only writable
            // memory can hold them. The image's read-only data can hold bytes that look like a
            // table header, and writing there crashed the game at boot.
            let writable = mbi.Protect
                & (PAGE_READWRITE
                    | PAGE_WRITECOPY
                    | PAGE_EXECUTE_READWRITE
                    | PAGE_EXECUTE_WRITECOPY)
                != 0;
            let usable = mbi.State == MEM_COMMIT
                && mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS) == 0
                && writable;
            if usable {
                out.push((mbi.BaseAddress as usize, mbi.RegionSize));
            }
            at = mbi.BaseAddress as usize + mbi.RegionSize;
        }
        out
    }

    fn read(&self, at: usize, buf: &mut [u8]) -> bool {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut got = 0usize;
        // SAFETY: `ReadProcessMemory` checks the source range and never faults.
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                at as *const _,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut got,
            )
        };
        ok != 0 && got == buf.len()
    }
}

fn read_usize(mem: &impl Memory, at: usize) -> Option<usize> {
    let mut b = [0u8; 8];
    mem.read(at, &mut b)
        .then(|| u64::from_le_bytes(b) as usize)
        .filter(|&v| v != 0)
}

/// The entry count and the entries' vtable of the table at `at`, if one is there (its first
/// entry's vtable inside the image `[image, image_end)`).
fn table_at(mem: &impl Memory, at: usize, image: (usize, usize)) -> Option<(u32, usize)> {
    let mut h = [0u8; 0x30];
    if !mem.read(at, &mut h) || h[..4] != MAGIC.to_le_bytes() {
        return None;
    }
    let count = u32::from_le_bytes(h[4..8].try_into().ok()?) >> 4;
    let entries = u64::from_le_bytes(h[8..16].try_into().ok()?) as usize;
    let lookup = u64::from_le_bytes(h[0x28..0x30].try_into().ok()?) as usize;
    // The table, its entries and its lookup are the game's heap; our entries are written into
    // the lookup, so none of them may lie inside the image.
    let in_image = |p: usize| (image.0..image.1).contains(&p);
    if in_image(at) || in_image(entries) || in_image(lookup) {
        return None;
    }
    let vt = read_usize(mem, entries)?;
    let mut probe = [0u8; 1];
    (count >= MIN_ENTRIES && in_image(vt) && mem.read(lookup, &mut probe)).then_some((count, vt))
}

/// The game's main text table: the largest one in memory, with its entries' vtable and entry count.
pub fn find_table_with_count(
    mem: &impl Memory,
    image: (usize, usize),
) -> Option<(usize, usize, u32)> {
    let mut best: Option<(u32, usize, usize)> = None;
    let mut buf = vec![0u8; 1 << 20];
    let magic = MAGIC.to_le_bytes();
    for (base, size) in mem.regions() {
        let mut at = base;
        let end = base + size;
        while at < end {
            let k = buf.len().min(end - at);
            if mem.read(at, &mut buf[..k]) {
                for i in (0..k.saturating_sub(3)).step_by(8) {
                    if buf[i..i + 4] != magic {
                        continue;
                    }
                    if let Some((n, vt)) = table_at(mem, at + i, image)
                        && best.is_none_or(|(m, ..)| n > m)
                    {
                        best = Some((n, at + i, vt));
                    }
                }
            }
            at += k;
        }
    }
    best.map(|(n, at, vt)| (at, vt, n))
}

/// The game's main text table: the largest one in memory, with its entries' vtable.
pub fn find_table(mem: &impl Memory, image: (usize, usize)) -> Option<(usize, usize)> {
    find_table_with_count(mem, image).map(|(at, vt, _)| (at, vt))
}

/// Reconciles the currently latched text table against live memory.
///
/// Prevents [`keep`] from staying permanently latched to an early-loaded non-main table during
/// startup: whenever the latched table has fewer than [`MAIN_TABLE_CONFIDENT_ENTRIES`] entries
/// (or on periodic `rescan`), scans for a strictly larger table and switches immediately.
pub fn refresh_table(
    mem: &impl Memory,
    image: (usize, usize),
    current: Option<(usize, usize, u32)>,
    rescan: bool,
) -> Option<(usize, usize, u32)> {
    let Some((cur_at, _cur_vt, _cur_n)) = current else {
        return find_table_with_count(mem, image);
    };
    let Some((live_n, live_vt)) = table_at(mem, cur_at, image) else {
        return find_table_with_count(mem, image);
    };
    if (rescan || live_n < MAIN_TABLE_CONFIDENT_ENTRIES)
        && let Some((best_at, best_vt, best_n)) = find_table_with_count(mem, image)
        && best_n > live_n
    {
        return Some((best_at, best_vt, best_n));
    }
    Some((cur_at, live_vt, live_n))
}

/// The entry for `key` in the table at `table`.
pub fn entry(mem: &impl Memory, table: usize, key: u32) -> Option<usize> {
    let lookup = read_usize(mem, table + 0x28)?;
    let mut g = [0u8; GROUP];
    if !mem.read(lookup + ((key >> 7) & 0xfff) as usize * GROUP, &mut g) {
        return None;
    }
    (0..16).find_map(|i| {
        let s: &[u8; 16] = g[16 + i * 16..32 + i * 16].try_into().ok()?;
        let k = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        let e = u64::from_le_bytes([s[8], s[9], s[10], s[11], s[12], s[13], s[14], s[15]]);
        (k == key && e != 0).then_some(e as usize)
    })
}

/// The game's main table once [`keep`] has found it (0 until then), and its entries' vtable.
static TABLE: AtomicUsize = AtomicUsize::new(0);
static ENTRY_VT: AtomicUsize = AtomicUsize::new(0);

/// A text entry of ours, laid out as the game's: the vtable then the text. Lives for the
/// process; the text pointer is swapped when the text changes.
#[repr(C)]
struct Entry {
    vt: AtomicUsize,
    text: AtomicUsize,
}

/// The texts added under keys of ours (see [`set`]): name, key, our entry, and the text itself
/// (kept so that its pointer stays valid).
type Added = (String, u32, &'static Entry, CString);
static ADDED: Mutex<Vec<Added>> = Mutex::new(Vec::new());

/// Our key for our text `name`: a hash of our own, not the game's, so the two do not meet.
pub fn our_key(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in b"americasm:".iter().chain(name.as_bytes()) {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h.max(1)
}

/// Puts `text` into the game's text under a key of ours for `name`, now if the table is known
/// (and again by [`keep`] whenever the table is rebuilt); a text set again is changed in place.
/// Returns the key: the first of `name`'s keys ([`our_key`] of "name", "name#1", ...) whose
/// place in the table has room, as the table's places hold 16 keys each and many are full.
pub fn set(name: &str, text: &str) -> u32 {
    let mut added = ADDED.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(text) = CString::new(text.replace('\0', "")) else {
        return added
            .iter()
            .find(|a| a.0 == name)
            .map_or_else(|| our_key(name), |a| a.1);
    };
    let table = TABLE.load(Ordering::Acquire);
    let vt = ENTRY_VT.load(Ordering::Acquire);
    let (key, entry) = match added.iter_mut().find(|a| a.0 == name) {
        Some((_, key, e, t)) => {
            if t.as_bytes() != text.as_bytes() {
                e.text.store(text.as_ptr() as usize, Ordering::Release);
                // The old text stays alive: a reader may still hold its pointer.
                let old = std::mem::replace(t, text);
                std::mem::forget(old);
            }
            (*key, *e)
        }
        None => {
            let key = (0..64)
                .map(|n| {
                    if n == 0 {
                        our_key(name)
                    } else {
                        our_key(&format!("{name}#{n}"))
                    }
                })
                .find(|&k| {
                    !added.iter().any(|a| a.1 == k)
                        && (table == 0
                            // SAFETY: the table `keep` found and checks.
                            || (live_entry(table, k).is_none() && unsafe { room(table, k) }))
                })
                .unwrap_or_else(|| our_key(name));
            let e: &'static Entry = Box::leak(Box::new(Entry {
                vt: AtomicUsize::new(vt),
                text: AtomicUsize::new(text.as_ptr() as usize),
            }));
            added.push((name.to_owned(), key, e, text));
            (key, e)
        }
    };
    if table != 0 && vt != 0 {
        entry.vt.store(vt, Ordering::Release);
        // SAFETY: the table `keep` found and checks; `entry` lives forever.
        unsafe { insert(table, key, entry as *const Entry as usize) };
    }
    key
}

/// Longest game text read back (street and zone names are short).
const MAX_TEXT: usize = 512;

/// The text under `key` in the table at `table`: the entry's NUL-terminated UTF-8 string.
pub fn text_in(mem: &impl Memory, table: usize, key: u32) -> Option<String> {
    let e = entry(mem, table, key)?;
    let at = read_usize(mem, e + 8)?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 64];
    while out.len() < MAX_TEXT {
        // A string can end near the end of its page: read byte by byte when a chunk fails.
        let from = at.checked_add(out.len())?;
        let n = if mem.read(from, &mut chunk) {
            chunk.len()
        } else if mem.read(from, &mut chunk[..1]) {
            1
        } else {
            return None;
        };
        if let Some(end) = chunk[..n].iter().position(|b| *b == 0) {
            out.extend_from_slice(&chunk[..end]);
            return Some(String::from_utf8_lossy(&out).into_owned());
        }
        out.extend_from_slice(&chunk[..n]);
    }
    None
}

/// The game's own text under `key` (a street name hash, for example), once [`keep`] has found
/// the game's text table.
#[cfg(windows)]
pub fn game_text(key: u32) -> Option<String> {
    let table = TABLE.load(Ordering::Acquire);
    (table != 0).then(|| text_in(&SelfProcess, table, key))?
}

#[cfg(not(windows))]
pub fn game_text(_key: u32) -> Option<String> {
    None
}

#[cfg(windows)]
fn live_entry(table: usize, key: u32) -> Option<usize> {
    entry(&SelfProcess, table, key)
}

#[cfg(not(windows))]
fn live_entry(_table: usize, _key: u32) -> Option<usize> {
    None
}

/// Whether `key`'s place in the table has room for one more.
///
/// # Safety
/// `table` is the game's live text table.
unsafe fn room(table: usize, key: u32) -> bool {
    // SAFETY: the caller's promise; as `insert` reads it.
    unsafe {
        let lookup = *((table + 0x28) as *const usize);
        if lookup == 0 {
            return false;
        }
        let tags = (lookup + ((key >> 7) & 0xfff) as usize * GROUP) as *const u8;
        (0..16).any(|i| *tags.add(i) == EMPTY)
    }
}

/// Adds `key` -> `entry` to the lookup of the table at `table`: in a free slot of the key's
/// group, the tag written last (a reader sees the slot only once it is whole). False when the
/// key is taken or the group has no free slot.
///
/// # Safety
/// `table` must be the game's live main table.
unsafe fn insert(table: usize, key: u32, entry: usize) -> bool {
    // SAFETY: the caller's promise; the lookup is 4096 groups of GROUP bytes, the group picked
    // by the key as the game picks it.
    unsafe {
        let lookup = *((table + 0x28) as *const usize);
        if lookup == 0 {
            return false;
        }
        let g = lookup + ((key >> 7) & 0xfff) as usize * GROUP;
        let tags = g as *mut u8;
        let slot = |i: usize| g + 16 + i * 16;
        for i in 0..16 {
            if *tags.add(i) != EMPTY && *(slot(i) as *const u32) == key {
                return *((slot(i) + 8) as *const usize) == entry;
            }
        }
        for i in 0..16 {
            if *tags.add(i) == EMPTY {
                std::ptr::write_volatile(slot(i) as *mut u32, key);
                std::ptr::write_volatile((slot(i) + 8) as *mut usize, entry);
                std::sync::atomic::fence(Ordering::Release);
                std::ptr::write_volatile(tags.add(i), (key & 0x7f) as u8);
                return true;
            }
        }
        false
    }
}

/// Puts every added text into the table at `table`; the count added now.
#[cfg(windows)]
fn insert_added(table: usize, vt: usize) -> usize {
    let added = ADDED.lock().unwrap_or_else(|e| e.into_inner());
    let mut n = 0;
    for (_, key, e, _) in added.iter() {
        e.vt.store(vt, Ordering::Release);
        let ours = *e as *const Entry as usize;
        if entry(&SelfProcess, table, *key) != Some(ours) {
            // SAFETY: `table` was just checked by `keep`; the entry lives forever.
            if unsafe { insert(table, *key, ours) } {
                n += 1;
            }
        }
    }
    n
}

/// Off Windows (unit tests) there is no game text table.
#[cfg(not(windows))]
pub fn keep(_image: (usize, usize)) {}

/// Keeps our texts in the game's text table, for the life of the process (its own thread).
/// `image` is the title's span `[base, base + size)`.
#[cfg(windows)]
pub fn keep(image: (usize, usize)) {
    let mem = SelfProcess;
    let mut table: Option<(usize, usize, u32)> = None;
    let mut tick: u32 = 0;
    loop {
        let prev = table;
        let rescan = tick.is_multiple_of(5);
        table = refresh_table(&mem, image, table, rescan);
        if table.map(|(t, _, n)| (t, n)) != prev.map(|(t, _, n)| (t, n)) {
            match (prev, table) {
                (_, Some((t, _, n))) => {
                    crate::diag_log::log(
                        "settings_tabs_text",
                        &format!("table={t:#x} entries={n}"),
                    );
                }
                (Some(_), None) => {
                    crate::diag_log::log("settings_tabs_text", "table lost; rescanning");
                }
                (None, None) => {
                    if tick.is_multiple_of(5) {
                        crate::diag_log::log("settings_tabs_text", "table not found yet");
                    }
                }
            }
        }
        if let Some((t, vt, _)) = table {
            ENTRY_VT.store(vt, Ordering::Release);
            TABLE.store(t, Ordering::Release);
            let n = insert_added(t, vt);
            if n > 0 {
                crate::diag_log::log("settings_tabs_text", &format!("added={n}"));
            }
        } else {
            TABLE.store(0, Ordering::Release);
        }
        tick = tick.wrapping_add(1);
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// One flat block of memory at `base`.
    struct Fake {
        base: usize,
        bytes: RefCell<Vec<u8>>,
    }

    impl Fake {
        fn put(&self, at: usize, v: &[u8]) {
            let o = at - self.base;
            self.bytes.borrow_mut()[o..o + v.len()].copy_from_slice(v);
        }
    }

    impl Memory for Fake {
        fn regions(&self) -> Vec<(usize, usize)> {
            vec![(self.base, self.bytes.borrow().len())]
        }
        fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
            let b = self.bytes.borrow();
            let Some(o) = addr.checked_sub(self.base) else {
                return false;
            };
            if o + buf.len() > b.len() {
                return false;
            }
            buf.copy_from_slice(&b[o..o + buf.len()]);
            true
        }
    }

    const IMAGE: (usize, usize) = (0x7000_0000, 0x7b00_0000);
    const VT: usize = 0x7650_1a20;

    fn table(m: &Fake, at: usize, count: u32, entries: usize, lookup: usize) {
        m.put(at, &MAGIC.to_le_bytes());
        m.put(at + 4, &(count << 4).to_le_bytes());
        m.put(at + 8, &(entries as u64).to_le_bytes());
        m.put(at + 0x28, &(lookup as u64).to_le_bytes());
        m.put(entries, &(VT as u64).to_le_bytes());
    }

    #[test]
    fn the_largest_table_is_the_games_and_a_key_finds_its_entry() {
        let base = 0x1_0000_0000;
        let m = Fake {
            base,
            bytes: RefCell::new(vec![0; 0x20_0000]),
        };
        let lookup = base + 0x10_0000;
        table(&m, base + 0x100, 0x2000, base + 0x1000, lookup);
        table(&m, base + 0x200, 0x9000, base + 0x2000, lookup);
        // Too small to be the main table.
        table(&m, base + 0x300, 0x10, base + 0x3000, lookup);
        // Entries whose vtable is not the image's: not a table.
        table(&m, base + 0x400, 0xa000, base + 0x4000, lookup);
        m.put(base + 0x4000, &0x1234u64.to_le_bytes());
        assert_eq!(find_table(&m, IMAGE), Some((base + 0x200, VT)));

        let key = our_key("tab:voice");
        let group = lookup + ((key >> 7) & 0xfff) as usize * GROUP;
        let e = base + 0x2010;
        m.put(group + 16 + 3 * 16, &key.to_le_bytes());
        m.put(group + 16 + 3 * 16 + 8, &(e as u64).to_le_bytes());
        assert_eq!(entry(&m, base + 0x200, key), Some(e));
        assert_eq!(entry(&m, base + 0x200, key ^ 1), None);
        // The entry's text.
        let text = base + 0x8000;
        m.put(e + 8, &(text as u64).to_le_bytes());
        m.put(text, b"Vespucci Blvd\0");
        assert_eq!(
            text_in(&m, base + 0x200, key).as_deref(),
            Some("Vespucci Blvd")
        );
        assert_eq!(text_in(&m, base + 0x200, key ^ 1), None);
        // A text with no end within reach is not read.
        let long = base + 0x9000;
        m.put(e + 8, &(long as u64).to_le_bytes());
        m.put(long, &[b'a'; 600]);
        assert_eq!(text_in(&m, base + 0x200, key), None);
    }

    #[test]
    fn a_table_that_points_into_the_image_is_never_taken() {
        // Bytes in the image's read-only data that look like a table header: writing our
        // entries through such a lookup crashed the game at boot.
        let base = IMAGE.0;
        let m = Fake {
            base,
            bytes: RefCell::new(vec![0; 0x20_0000]),
        };
        table(&m, base + 0x100, 0x9000, base + 0x1000, base + 0x10_0000);
        assert_eq!(find_table(&m, IMAGE), None);
        // A heap table whose lookup lies in the image is refused too.
        let heap = 0x1_0000_0000;
        let h = Fake {
            base: heap,
            bytes: RefCell::new(vec![0; 0x20_0000]),
        };
        table(&h, heap + 0x100, 0x9000, heap + 0x1000, IMAGE.0 + 0x10);
        assert_eq!(table_at(&h, heap + 0x100, IMAGE), None);
    }

    #[test]
    fn our_keys_are_stable_and_never_zero() {
        assert_eq!(our_key("tab:voice"), our_key("tab:voice"));
        assert_ne!(our_key("tab:voice"), our_key("tab:binds"));
        assert_ne!(our_key(""), 0);
    }

    #[test]
    fn refresh_table_upgrades_from_early_secondary_table_to_main_table_when_loaded() {
        let base = 0x1_0000_0000;
        let m = Fake {
            base,
            bytes: RefCell::new(vec![0; 0x20_0000]),
        };
        let lookup = base + 0x10_0000;

        // Boot phase: only a smaller non-main table (0x2000 entries) exists in memory.
        table(&m, base + 0x100, 0x2000, base + 0x1000, lookup);
        let latched = refresh_table(&m, IMAGE, None, false);
        assert_eq!(latched, Some((base + 0x100, VT, 0x2000)));

        // Later during load: the real main text table (0x12000 entries) finishes loading at a
        // different address while the smaller secondary table remains valid in memory.
        table(&m, base + 0x400, 0x12000, base + 0x2000, lookup);

        // Even with `rescan = false`, because the latched table is below
        // MAIN_TABLE_CONFIDENT_ENTRIES, refresh_table must immediately upgrade to the main table.
        let upgraded = refresh_table(&m, IMAGE, latched, false);
        assert_eq!(upgraded, Some((base + 0x400, VT, 0x12000)));

        // Once on the main table, steady-state refresh stays pinned without churning.
        assert_eq!(
            refresh_table(&m, IMAGE, upgraded, false),
            Some((base + 0x400, VT, 0x12000))
        );

        // If a language switch builds an even larger main table while the old one is still mapped,
        // periodic `rescan = true` picks up the new table.
        table(&m, base + 0x800, 0x13000, base + 0x3000, lookup);
        assert_eq!(
            refresh_table(&m, IMAGE, upgraded, true),
            Some((base + 0x800, VT, 0x13000))
        );

        // If the latched table's header is invalidated/overwritten, refresh_table falls back cleanly.
        m.put(base + 0x800, &0u32.to_le_bytes());
        assert_eq!(
            refresh_table(&m, IMAGE, Some((base + 0x800, VT, 0x13000)), false),
            Some((base + 0x400, VT, 0x12000))
        );
    }
}

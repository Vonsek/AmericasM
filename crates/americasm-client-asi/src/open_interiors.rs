//! Opens the doors the game keeps locked for its story (motel rooms and the like), switched for
//! every player by the server's `[story] disable_open_interiors`.
//!
//! The rooms behind those doors are loaded like any other interior; only the door is locked.
//! The game keeps every door it knows in one hash map, keyed by the door's hash, whether the door
//! is streamed in or not. Bit 0 of a door record's flags is the lock: while it is set, the game
//! lets the door close but never open. Clearing it unlocks the door for good (the door update
//! writes back the bits it read), so one pass is enough; a pass runs every few seconds anyway to
//! catch doors the game adds later. Doors this client unlocked are locked again when the server
//! turns the switch on.
//!
//! Door map (build b99f876b): header `+0 u32` group count (a power of two), `+8 u64` groups.
//! A group is 16 control bytes (bit 7 set: empty slot) and then 16 `{u64 door hash, u64 record}`
//! slots. Record: `+16 u64` door hash, `+52 u32` flags.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Bit 0 of a door's flags: the door is locked.
pub const LOCKED: u32 = 1;
/// Offset of the door hash in a door record.
pub const REC_HASH: usize = 16;
/// Offset of the flags in a door record.
pub const REC_FLAGS: usize = 52;
/// Bytes in one group of the door map.
pub const GROUP_BYTES: usize = 272;
/// Slots in one group.
pub const GROUP_SLOTS: usize = 16;
/// More groups than this means the header was misread.
pub const MAX_GROUPS: u32 = 1 << 16;
/// How often the door map is walked.
pub const PASS_EVERY: Duration = Duration::from_secs(5);

/// Memory the door pass reads and writes.
pub trait DoorMem {
    fn read_u32(&self, addr: usize) -> Option<u32>;
    fn read_u64(&self, addr: usize) -> Option<u64>;
    fn write_u32(&mut self, addr: usize, val: u32) -> bool;
}

/// What one pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    /// Doors in the map.
    pub doors: usize,
    /// Doors unlocked by this pass.
    pub unlocked: usize,
    /// Doors locked again by this pass.
    pub relocked: usize,
}

/// The doors this client unlocked: record address to door hash.
#[derive(Debug, Default)]
pub struct Opener {
    opened: HashMap<usize, u64>,
    last_pass: Option<Instant>,
    last_want: Option<bool>,
    last_doors: Option<usize>,
}

impl Opener {
    /// Whether a pass is due: every [`PASS_EVERY`], and at once when the switch changes.
    pub fn due(&self, want_open: bool, now: Instant) -> bool {
        self.last_want != Some(want_open)
            || self
                .last_pass
                .is_none_or(|t| now.saturating_duration_since(t) >= PASS_EVERY)
    }

    /// Unlocks every locked door in the map at `map` (`want_open`), or locks again the doors
    /// this client unlocked (`!want_open`).
    pub fn pass(
        &mut self,
        mem: &mut impl DoorMem,
        map: usize,
        want_open: bool,
        now: Instant,
    ) -> PassReport {
        self.last_pass = Some(now);
        self.last_want = Some(want_open);
        let mut report = PassReport::default();
        if !want_open {
            for (rec, hash) in self.opened.drain() {
                let (Some(hash_addr), Some(flags_addr)) =
                    (rec.checked_add(REC_HASH), rec.checked_add(REC_FLAGS))
                else {
                    continue;
                };
                // The record must still be the same door.
                if mem.read_u64(hash_addr) != Some(hash) {
                    continue;
                }
                if let Some(flags) = mem.read_u32(flags_addr)
                    && mem.write_u32(flags_addr, flags | LOCKED)
                {
                    report.relocked += 1;
                }
            }
            return report;
        }
        let Some(groups) = mem.read_u32(map) else {
            return report;
        };
        if groups == 0 || groups > MAX_GROUPS || !groups.is_power_of_two() {
            return report;
        }
        let Some(base_addr) = map.checked_add(8) else {
            return report;
        };
        let Some(base) = mem.read_u64(base_addr).map(|p| p as usize) else {
            return report;
        };
        if base == 0 {
            return report;
        }
        for g in 0..groups as usize {
            let Some(grp) = (g.checked_mul(GROUP_BYTES)).and_then(|off| base.checked_add(off))
            else {
                break;
            };
            for i in 0..GROUP_SLOTS {
                // Control bytes, four at a time.
                let Some(ctrl_addr) = grp.checked_add(i & !3) else {
                    break;
                };
                let Some(ctrl) = mem.read_u32(ctrl_addr) else {
                    break;
                };
                if (ctrl >> ((i & 3) * 8)) & 0x80 != 0 {
                    continue;
                }
                let Some(slot) = grp.checked_add(16 + 16 * i) else {
                    continue;
                };
                let Some(slot_rec) = slot.checked_add(8) else {
                    continue;
                };
                let (Some(key), Some(rec)) = (mem.read_u64(slot), mem.read_u64(slot_rec)) else {
                    continue;
                };
                let rec = rec as usize;
                let (Some(hash_addr), Some(flags_addr)) =
                    (rec.checked_add(REC_HASH), rec.checked_add(REC_FLAGS))
                else {
                    continue;
                };
                if rec == 0 || mem.read_u64(hash_addr) != Some(key) {
                    continue;
                }
                report.doors += 1;
                let Some(flags) = mem.read_u32(flags_addr) else {
                    continue;
                };
                if flags & LOCKED != 0 && mem.write_u32(flags_addr, flags & !LOCKED) {
                    self.opened.insert(rec, key);
                    report.unlocked += 1;
                }
            }
        }
        report
    }
}

static OPENER: Mutex<Option<Opener>> = Mutex::new(None);

/// The game's own memory.
struct GameMem;

impl DoorMem for GameMem {
    fn read_u32(&self, addr: usize) -> Option<u32> {
        crate::world_sync::read_u32_safe(addr)
    }
    fn read_u64(&self, addr: usize) -> Option<u64> {
        crate::world_sync::read_u64_safe(addr)
    }
    fn write_u32(&mut self, addr: usize, val: u32) -> bool {
        if !crate::discovery::is_writable_range(addr, 4) {
            return false;
        }
        // SAFETY: the range was just checked as committed and writable.
        unsafe { (addr as *mut u32).write_unaligned(val) };
        true
    }
}

/// Runs a pass when one is due. `map` is the door map's address in the running game.
///
/// # Safety
/// Runs on the game's script thread (the game takes the door map's lock there), with `map`
/// from the verified `door_system_map` signature.
pub unsafe fn tick(map: usize, want_open: bool, now: Instant) {
    let Ok(mut guard) = OPENER.lock() else {
        return;
    };
    let opener = guard.get_or_insert_with(Opener::default);
    if !opener.due(want_open, now) {
        return;
    }
    let first = opener.last_pass.is_none();
    let prev_doors = opener.last_doors;
    let report = opener.pass(&mut GameMem, map, want_open, now);
    if want_open {
        opener.last_doors = Some(report.doors);
    }
    if first
        || report.unlocked > 0
        || report.relocked > 0
        || (want_open && prev_doors != Some(report.doors))
    {
        crate::diag_log::log(
            "open_interiors",
            &format!(
                "open={want_open} doors={} unlocked={} relocked={}",
                report.doors, report.unlocked, report.relocked
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeMem(HashMap<usize, u8>);

    impl FakeMem {
        fn put(&mut self, addr: usize, bytes: &[u8]) {
            for (i, b) in bytes.iter().enumerate() {
                self.0.insert(addr + i, *b);
            }
        }
        fn get<const N: usize>(&self, addr: usize) -> Option<[u8; N]> {
            let mut out = [0u8; N];
            for (i, b) in out.iter_mut().enumerate() {
                *b = *self.0.get(&(addr + i))?;
            }
            Some(out)
        }
    }

    impl DoorMem for FakeMem {
        fn read_u32(&self, addr: usize) -> Option<u32> {
            self.get::<4>(addr).map(u32::from_le_bytes)
        }
        fn read_u64(&self, addr: usize) -> Option<u64> {
            self.get::<8>(addr).map(u64::from_le_bytes)
        }
        fn write_u32(&mut self, addr: usize, val: u32) -> bool {
            self.put(addr, &val.to_le_bytes());
            true
        }
    }

    const MAP: usize = 0x1000;
    const GROUPS: usize = 0x2000;

    /// A map of two groups; `doors` are `(group, slot, hash, record, flags)`.
    fn world(doors: &[(usize, usize, u64, usize, u32)]) -> FakeMem {
        let mut m = FakeMem::default();
        m.put(MAP, &2u32.to_le_bytes());
        m.put(MAP + 8, &(GROUPS as u64).to_le_bytes());
        for g in 0..2 {
            m.put(GROUPS + g * GROUP_BYTES, &[0x80; 16]);
        }
        for &(g, i, hash, rec, flags) in doors {
            let grp = GROUPS + g * GROUP_BYTES;
            m.put(grp + i, &[0x11]);
            m.put(grp + 16 + 16 * i, &hash.to_le_bytes());
            m.put(grp + 24 + 16 * i, &(rec as u64).to_le_bytes());
            m.put(rec + REC_HASH, &hash.to_le_bytes());
            m.put(rec + REC_FLAGS, &flags.to_le_bytes());
        }
        m
    }

    #[test]
    fn locked_doors_are_unlocked_and_open_ones_left_alone() {
        let mut m = world(&[
            (0, 3, 0x69E8_EEC0_24F6_B258, 0x9000, 0x0100_0001),
            (1, 15, 0xF2E2_66B2_0EA2_A426, 0x9100, 0x0107_0000),
        ]);
        let mut o = Opener::default();
        let r = o.pass(&mut m, MAP, true, Instant::now());
        assert_eq!(
            r,
            PassReport {
                doors: 2,
                unlocked: 1,
                relocked: 0
            }
        );
        assert_eq!(m.read_u32(0x9000 + REC_FLAGS), Some(0x0100_0000));
        assert_eq!(m.read_u32(0x9100 + REC_FLAGS), Some(0x0107_0000));
        // A second pass finds nothing left to unlock.
        assert_eq!(o.pass(&mut m, MAP, true, Instant::now()).unlocked, 0);
    }

    #[test]
    fn switch_on_locks_again_only_the_doors_this_client_opened() {
        let mut m = world(&[
            (0, 0, 0xAAAA, 0x9000, 0x0100_0001),
            (0, 1, 0xBBBB, 0x9100, 0x0100_0000),
            (1, 2, 0xCCCC, 0x9200, 0x0100_0001),
        ]);
        let mut o = Opener::default();
        o.pass(&mut m, MAP, true, Instant::now());
        // The game reused one record for another door in the meantime.
        m.put(0x9200 + REC_HASH, &0xDDDDu64.to_le_bytes());
        let r = o.pass(&mut m, MAP, false, Instant::now());
        assert_eq!(r.relocked, 1);
        assert_eq!(m.read_u32(0x9000 + REC_FLAGS), Some(0x0100_0001));
        assert_eq!(m.read_u32(0x9100 + REC_FLAGS), Some(0x0100_0000));
        assert_eq!(m.read_u32(0x9200 + REC_FLAGS), Some(0x0100_0000));
    }

    #[test]
    fn a_bad_header_or_mismatched_record_is_skipped() {
        let mut m = world(&[(0, 0, 0xAAAA, 0x9000, 1)]);
        m.put(MAP, &3u32.to_le_bytes());
        assert_eq!(
            Opener::default().pass(&mut m, MAP, true, Instant::now()),
            PassReport::default()
        );
        let mut m = world(&[(0, 0, 0xAAAA, 0x9000, 1)]);
        m.put(0x9000 + REC_HASH, &0xBBBBu64.to_le_bytes());
        let r = Opener::default().pass(&mut m, MAP, true, Instant::now());
        assert_eq!(r.unlocked, 0);
        assert_eq!(m.read_u32(0x9000 + REC_FLAGS), Some(1));
    }

    #[test]
    fn passes_run_every_five_seconds_and_on_a_switch_change() {
        let mut o = Opener::default();
        let t = Instant::now();
        assert!(o.due(true, t));
        let mut m = world(&[]);
        o.pass(&mut m, MAP, true, t);
        assert!(!o.due(true, t + Duration::from_secs(1)));
        assert!(o.due(false, t + Duration::from_secs(1)));
        assert!(o.due(true, t + PASS_EVERY));
    }

    #[test]
    fn overflowing_record_pointer_is_skipped_without_panicking() {
        let mut m = world(&[(0, 0, 0xAAAA, 0x9000, LOCKED)]);
        let grp = GROUPS;
        m.put(grp + 1, &[0x22]);
        m.put(grp + 16 + 16, &0xBBBBu64.to_le_bytes());
        m.put(grp + 24 + 16, &((usize::MAX - 4) as u64).to_le_bytes());
        let r = Opener::default().pass(&mut m, MAP, true, Instant::now());
        assert_eq!(
            r,
            PassReport {
                doors: 1,
                unlocked: 1,
                relocked: 0
            }
        );
    }

    #[test]
    fn late_streamed_interior_doors_are_unlocked_on_subsequent_pass() {
        let mut m = world(&[(0, 0, 0xAAAA, 0x9000, LOCKED)]);
        let mut o = Opener::default();
        let t0 = Instant::now();
        let r1 = o.pass(&mut m, MAP, true, t0);
        assert_eq!(r1.doors, 1);
        assert_eq!(r1.unlocked, 1);

        // Simulate a custom streamed `.zmap`/`.ztyp` MLO adding a locked door later.
        let grp = GROUPS + GROUP_BYTES;
        m.put(grp + 4, &[0x33]);
        m.put(grp + 16 + 16 * 4, &0xBEEF_1234u64.to_le_bytes());
        m.put(grp + 24 + 16 * 4, &0x9500u64.to_le_bytes());
        m.put(0x9500 + REC_HASH, &0xBEEF_1234u64.to_le_bytes());
        m.put(0x9500 + REC_FLAGS, &LOCKED.to_le_bytes());

        let r2 = o.pass(&mut m, MAP, true, t0 + PASS_EVERY);
        assert_eq!(r2.doors, 2);
        assert_eq!(r2.unlocked, 1);
        assert_eq!(m.read_u32(0x9500 + REC_FLAGS), Some(0));
    }
}

//! Host patch clashes (plan H6): some host programs patch the same game functions we hook.
//!
//! Before an entry detour is installed, [`detect_foreign_entry`] looks for another hooker's
//! jump at the target; the install then fails with [`crate::HookError::ForeignPatch`] instead
//! of overwriting it, and the clash is kept for [`foreign_patches`]. After install, every patch
//! we wrote is remembered so [`verify_patches`] can tell when someone overwrote ours later.
//! The mod logs both as `host_conflict feature=<name> host=<host>`.

use std::sync::{Mutex, OnceLock};

/// How a foreign hook was written at a function entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForeignPatchKind {
    /// `E9 rel32` into another module or private memory.
    JmpRel32,
    /// Hot-patch: `EB F9` back to an `E9 rel32` in the padding above the function.
    HotPatch,
    /// `FF 25 00000000` + absolute address (MinHook / Detours style).
    JmpAbs,
    /// `mov rax|r11, imm64` + `jmp rax|r11`.
    MovJmp,
    /// `push imm32` (+ `mov [rsp+4], imm32`) + `ret`.
    PushRet,
    /// `int3` breakpoint at the entry.
    Breakpoint,
}

impl ForeignPatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::JmpRel32 => "jmp_rel32",
            Self::HotPatch => "hot_patch",
            Self::JmpAbs => "jmp_abs",
            Self::MovJmp => "mov_jmp",
            Self::PushRet => "push_ret",
            Self::Breakpoint => "int3",
        }
    }
}

/// A clash found at install time or by [`verify_patches`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostConflict {
    /// Hook name from the registry, or `0x<addr>` for unnamed hooks.
    pub feature: String,
    pub addr: usize,
    /// `Some` at install time, `None` when our own patch was overwritten afterwards.
    pub kind: Option<ForeignPatchKind>,
    /// Where the foreign jump goes, when known.
    pub dest: Option<usize>,
}

impl std::fmt::Display for HostConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "feature={} addr=0x{:x}", self.feature, self.addr)?;
        match self.kind {
            Some(k) => write!(f, " kind={}", k.as_str())?,
            None => write!(f, " kind=overwritten")?,
        }
        if let Some(d) = self.dest {
            write!(f, " dest=0x{d:x}")?;
        }
        Ok(())
    }
}

/// Looks for another hooker's patch in the first bytes of a function at `at`.
///
/// `before` holds up to 5 bytes immediately in front of `at` (for hot-patch pads); pass an
/// empty slice when unknown. `same_module(dest)` says whether a relative jump stays inside the
/// target's own image: a game function that starts with a jump inside its own image is a
/// thunk, not a hook.
pub fn detect_foreign_entry(
    entry: &[u8],
    before: &[u8],
    at: usize,
    same_module: impl Fn(usize) -> bool,
) -> Option<(ForeignPatchKind, Option<usize>)> {
    let rel32_dest = |from_end: usize, b: &[u8]| -> Option<usize> {
        let disp = i32::from_le_bytes(b.get(..4)?.try_into().ok()?);
        Some(from_end.wrapping_add_signed(disp as isize))
    };
    match entry {
        [0xE9, rest @ ..] => {
            let dest = rel32_dest(at + 5, rest)?;
            (!same_module(dest)).then_some((ForeignPatchKind::JmpRel32, Some(dest)))
        }
        [0xEB, 0xF9, ..] if before.len() == 5 && before[0] == 0xE9 => {
            let dest = rel32_dest(at, &before[1..])?;
            (!same_module(dest)).then_some((ForeignPatchKind::HotPatch, Some(dest)))
        }
        [0xFF, 0x25, 0, 0, 0, 0, rest @ ..] if rest.len() >= 8 => {
            let dest = usize::from_le_bytes(rest[..8].try_into().ok()?);
            Some((ForeignPatchKind::JmpAbs, Some(dest)))
        }
        [0x48, 0xB8, rest @ ..] if rest.len() >= 10 && rest[8..10] == [0xFF, 0xE0] => {
            let dest = usize::from_le_bytes(rest[..8].try_into().ok()?);
            Some((ForeignPatchKind::MovJmp, Some(dest)))
        }
        [0x49, 0xBB, rest @ ..] if rest.len() >= 11 && rest[8..11] == [0x41, 0xFF, 0xE3] => {
            let dest = usize::from_le_bytes(rest[..8].try_into().ok()?);
            Some((ForeignPatchKind::MovJmp, Some(dest)))
        }
        [0x68, a, b, c, d, 0xC3, ..] => Some((
            ForeignPatchKind::PushRet,
            Some(u32::from_le_bytes([*a, *b, *c, *d]) as usize),
        )),
        [
            0x68,
            a,
            b,
            c,
            d,
            0xC7,
            0x44,
            0x24,
            0x04,
            e,
            f,
            g,
            h,
            0xC3,
            ..,
        ] => {
            let lo = u32::from_le_bytes([*a, *b, *c, *d]) as u64;
            let hi = u32::from_le_bytes([*e, *f, *g, *h]) as u64;
            Some((ForeignPatchKind::PushRet, Some((hi << 32 | lo) as usize)))
        }
        [0xCC, ..] => Some((ForeignPatchKind::Breakpoint, None)),
        _ => None,
    }
}

struct OwnPatch {
    feature: String,
    addr: usize,
    bytes: Vec<u8>,
}

fn own_patches() -> &'static Mutex<Vec<OwnPatch>> {
    static CELL: OnceLock<Mutex<Vec<OwnPatch>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Vec::new()))
}

fn conflicts() -> &'static Mutex<Vec<HostConflict>> {
    static CELL: OnceLock<Mutex<Vec<HostConflict>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) fn feature_name(name: Option<&str>, addr: usize) -> String {
    name.map_or_else(|| format!("0x{addr:x}"), str::to_owned)
}

pub(crate) fn remember_own_patch(feature: String, addr: usize, bytes: &[u8]) {
    if let Ok(mut list) = own_patches().lock() {
        list.retain(|p| p.addr != addr);
        list.push(OwnPatch {
            feature,
            addr,
            bytes: bytes.to_vec(),
        });
    }
}

pub(crate) fn forget_own_patch(addr: usize) {
    if let Ok(mut list) = own_patches().lock() {
        list.retain(|p| p.addr != addr);
    }
}

pub(crate) fn record_conflict(c: HostConflict) {
    if let Ok(mut list) = conflicts().lock()
        && !list.iter().any(|x| x.addr == c.addr && x.kind == c.kind)
    {
        list.push(c);
    }
}

/// Every hook that refused to install because another program had already patched it.
pub fn foreign_patches() -> Vec<HostConflict> {
    conflicts().lock().map(|l| l.clone()).unwrap_or_default()
}

/// Checks that every patch we wrote is still in place, with `read(addr, len)` returning the
/// current bytes. Returns (and remembers) the ones someone else overwrote.
pub fn verify_patches_with(read: impl Fn(usize, usize) -> Option<Vec<u8>>) -> Vec<HostConflict> {
    let Ok(list) = own_patches().lock() else {
        return Vec::new();
    };
    let found: Vec<HostConflict> = list
        .iter()
        .filter(|p| read(p.addr, p.bytes.len()).is_some_and(|now| now != p.bytes))
        .map(|p| HostConflict {
            feature: p.feature.clone(),
            addr: p.addr,
            kind: None,
            dest: None,
        })
        .collect();
    drop(list);
    for c in &found {
        record_conflict(c.clone());
    }
    found
}

/// [`verify_patches_with`] on this process's memory.
pub fn verify_patches() -> Vec<HostConflict> {
    verify_patches_with(|addr, len| {
        crate::is_code_readable(addr, len).then(|| {
            // SAFETY: `is_code_readable` verified the range is committed and readable.
            unsafe { std::slice::from_raw_parts(addr as *const u8, len) }.to_vec()
        })
    })
}

/// Allocation base of the region holding `addr` (the module base for image memory).
pub(crate) fn allocation_base(addr: usize) -> Option<usize> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: VirtualQuery only inspects the address space layout.
        let n = unsafe {
            VirtualQuery(
                addr as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        (n != 0).then_some(mbi.AllocationBase as usize)
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = addr;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: usize = 0x1_4000_1000;

    fn in_game(dest: usize) -> bool {
        (0x1_4000_0000..0x1_5000_0000).contains(&dest)
    }

    #[test]
    fn plain_prologue_is_not_foreign() {
        let entry = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x20];
        assert_eq!(detect_foreign_entry(&entry, &[], AT, in_game), None);
    }

    #[test]
    fn jump_inside_the_game_is_a_thunk() {
        let entry = [0xE9, 0x00, 0x10, 0x00, 0x00, 0xCC];
        assert_eq!(detect_foreign_entry(&entry, &[], AT, in_game), None);
    }

    #[test]
    fn jump_out_of_the_game_is_a_host_hook() {
        // E9 to AT + 5 + 0x7000_0000 (outside the image).
        let entry = [0xE9, 0x00, 0x00, 0x00, 0x70, 0x90];
        let (kind, dest) = detect_foreign_entry(&entry, &[], AT, in_game).unwrap();
        assert_eq!(kind, ForeignPatchKind::JmpRel32);
        assert_eq!(dest, Some(AT + 5 + 0x7000_0000));
    }

    #[test]
    fn absolute_and_register_jumps() {
        let mut minhook = vec![0xFF, 0x25, 0, 0, 0, 0];
        minhook.extend(0x7FF8_1234_0000usize.to_le_bytes());
        assert_eq!(
            detect_foreign_entry(&minhook, &[], AT, in_game),
            Some((ForeignPatchKind::JmpAbs, Some(0x7FF8_1234_0000)))
        );
        let mut movrax = vec![0x48, 0xB8];
        movrax.extend(0x7FF8_0000_1000usize.to_le_bytes());
        movrax.extend([0xFF, 0xE0]);
        assert_eq!(
            detect_foreign_entry(&movrax, &[], AT, in_game).map(|x| x.0),
            Some(ForeignPatchKind::MovJmp)
        );
        let mut movr11 = vec![0x49, 0xBB];
        movr11.extend(0x7FF8_0000_1000usize.to_le_bytes());
        movr11.extend([0x41, 0xFF, 0xE3]);
        assert_eq!(
            detect_foreign_entry(&movr11, &[], AT, in_game).map(|x| x.0),
            Some(ForeignPatchKind::MovJmp)
        );
        let pushret = [
            0x68, 0x00, 0x10, 0x34, 0x12, 0xC7, 0x44, 0x24, 0x04, 0xF8, 0x7F, 0, 0, 0xC3,
        ];
        assert_eq!(
            detect_foreign_entry(&pushret, &[], AT, in_game),
            Some((ForeignPatchKind::PushRet, Some(0x7FF8_1234_1000)))
        );
    }

    #[test]
    fn hot_patch_and_breakpoint() {
        let before = [0xE9, 0x00, 0x00, 0x00, 0x70];
        assert_eq!(
            detect_foreign_entry(&[0xEB, 0xF9, 0x90], &before, AT, in_game).map(|x| x.0),
            Some(ForeignPatchKind::HotPatch)
        );
        assert_eq!(
            detect_foreign_entry(&[0xCC, 0x90], &[], AT, in_game).map(|x| x.0),
            Some(ForeignPatchKind::Breakpoint)
        );
    }

    #[test]
    fn overwritten_patch_is_reported_once() {
        remember_own_patch("weather".to_owned(), 0xDEAD_0000, &[0xE9, 1, 2, 3, 4]);
        remember_own_patch("radio".to_owned(), 0xDEAD_1000, &[0xE8, 1, 2, 3, 4]);
        let read = |addr: usize, len: usize| {
            Some(if addr == 0xDEAD_0000 {
                vec![0xFF; len]
            } else {
                vec![0xE8, 1, 2, 3, 4]
            })
        };
        let found = verify_patches_with(read);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].feature, "weather");
        assert!(found[0].to_string().contains("kind=overwritten"));
        let _ = verify_patches_with(read);
        assert_eq!(
            foreign_patches()
                .iter()
                .filter(|c| c.addr == 0xDEAD_0000)
                .count(),
            1
        );
        forget_own_patch(0xDEAD_0000);
        forget_own_patch(0xDEAD_1000);
    }
}

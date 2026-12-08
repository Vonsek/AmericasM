//! Generic 3-layer PE64 host module discovery backed by user-supplied [`SignatureProfile`]s:
//! - Layer 1: Explicit host export `cta_mp_attach(base, size)`
//! - Layer 2: PEB / `EnumProcessModules` + `GetModuleInformation` scan
//! - Layer 3: VAD `VirtualQuery` scan for manually-mapped `MZ`/`PE` images

use std::collections::BTreeMap;

use cta_aob::SignatureProfile;

/// Default minimum virtual image size filter (64 MiB) to skip small system DLLs.
pub const DEFAULT_MIN_IMAGE_SIZE: usize = 64 * 1024 * 1024;

/// Which discovery layer located the host PE module.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DiscoverySource {
    HostExport,
    PebModuleScan,
    VadManualMap,
}

impl DiscoverySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostExport => "host_export",
            Self::PebModuleScan => "peb_module_scan",
            Self::VadManualMap => "vad_manual_map",
        }
    }
}

/// Parsed in-memory PE64 header metadata for a mapped module.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MappedPeInfo {
    pub size_of_image: usize,
    pub text_rva: usize,
    pub text_virtual_size: usize,
}

/// Named symbol RVAs resolved dynamically from a user-supplied [`SignatureProfile`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedSymbols {
    pub symbols: BTreeMap<String, usize>,
}

impl ResolvedSymbols {
    /// Resolves all signatures declared in `profile` against `text` starting at `text_rva`.
    pub fn resolve_from_text(
        text: &[u8],
        text_rva: usize,
        profile: &SignatureProfile,
    ) -> Option<Self> {
        let symbols = profile.resolve_all(text, text_rva).ok()?;
        Some(Self { symbols })
    }

    pub fn get(&self, name: &str) -> Option<usize> {
        self.symbols.get(name).copied()
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }
}

/// Confirmed host PE module located in the current process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredHost {
    pub base: usize,
    pub size: usize,
    pub source: DiscoverySource,
    pub resolved: ResolvedSymbols,
}

/// Parses an in-memory PE64 header slice (e.g. first 4096 bytes of a mapped module)
/// and locates its virtual `.text` section (`VirtualAddress`, `VirtualSize`, `SizeOfImage`).
pub fn parse_mapped_pe_info(header: &[u8], min_image_size: usize) -> Option<MappedPeInfo> {
    if header.len() < 0x100 || &header[0..2] != b"MZ" {
        return None;
    }
    let lfanew =
        u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as usize;
    if lfanew.checked_add(0x108)? > header.len() || &header[lfanew..lfanew + 4] != b"PE\0\0" {
        return None;
    }
    let num_sections = u16::from_le_bytes([header[lfanew + 6], header[lfanew + 7]]) as usize;
    let opt_size = u16::from_le_bytes([header[lfanew + 20], header[lfanew + 21]]) as usize;
    let opt_off = lfanew.checked_add(24)?;
    if opt_size < 0x40 || opt_off.checked_add(opt_size)? > header.len() {
        return None;
    }
    // Require PE32+ (64-bit) optional header magic 0x020B.
    let magic = u16::from_le_bytes([header[opt_off], header[opt_off + 1]]);
    if magic != 0x020B {
        return None;
    }
    let size_of_image = u32::from_le_bytes([
        header[opt_off + 56],
        header[opt_off + 57],
        header[opt_off + 58],
        header[opt_off + 59],
    ]) as usize;
    if size_of_image < min_image_size {
        return None;
    }

    let sec_table = opt_off + opt_size;
    if sec_table.checked_add(num_sections.checked_mul(40)?)? > header.len() {
        return None;
    }
    for i in 0..num_sections {
        let o = sec_table + i * 40;
        let name = &header[o..o + 8];
        if name.starts_with(b".text\0") || name == b".text\0\0\0" {
            let vsize = u32::from_le_bytes([
                header[o + 8],
                header[o + 9],
                header[o + 10],
                header[o + 11],
            ]) as usize;
            let vaddr = u32::from_le_bytes([
                header[o + 12],
                header[o + 13],
                header[o + 14],
                header[o + 15],
            ]) as usize;
            if vaddr > 0 && vsize > 0 && vaddr.saturating_add(vsize) <= size_of_image {
                return Some(MappedPeInfo {
                    size_of_image,
                    text_rva: vaddr,
                    text_virtual_size: vsize,
                });
            }
        }
    }
    None
}

/// Validates a mapped candidate PE image at `[base, base + size)` via PE header inspection
/// and pattern resolution against `profile`.
///
/// # Safety
/// Caller must ensure `base` is a candidate process address checked via `VirtualQuery` or
/// `GetModuleInformation`.
pub unsafe fn validate_mapped_candidate(
    base: usize,
    reported_size: usize,
    source: DiscoverySource,
    profile: &SignatureProfile,
) -> Option<DiscoveredHost> {
    let min_size = profile.min_image_size.unwrap_or(DEFAULT_MIN_IMAGE_SIZE);
    if base == 0 || reported_size < min_size {
        return None;
    }
    if !is_readable_range(base, 0x1000) {
        return None;
    }
    // SAFETY: verified first 4 KiB page is committed & readable.
    let header = unsafe { std::slice::from_raw_parts(base as *const u8, 0x1000) };
    let pe = parse_mapped_pe_info(header, min_size)?;
    let image_size = pe.size_of_image.min(reported_size.max(pe.size_of_image));
    let text_addr = base.checked_add(pe.text_rva)?;
    if !is_readable_range(text_addr, pe.text_virtual_size) {
        return None;
    }
    // SAFETY: `.text` virtual span verified committed & readable.
    let text_slice =
        unsafe { std::slice::from_raw_parts(text_addr as *const u8, pe.text_virtual_size) };
    let resolved = ResolvedSymbols::resolve_from_text(text_slice, pe.text_rva, profile)?;
    Some(DiscoveredHost {
        base,
        size: image_size,
        source,
        resolved,
    })
}

/// Layer 2 + Layer 3 discovery: first scans loaded PEB modules (`EnumProcessModules`),
/// then falls back to `VirtualQuery` VAD scan for manually-mapped images.
pub fn discover_host_in_process(profile: &SignatureProfile) -> Option<DiscoveredHost> {
    scan_peb_modules(profile).or_else(|| scan_vad_manual_maps(profile))
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn scan_peb_modules(profile: &SignatureProfile) -> Option<DiscoveredHost> {
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::ProcessStatus::{
        EnumProcessModules, GetModuleInformation, MODULEINFO,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let min_size = profile.min_image_size.unwrap_or(DEFAULT_MIN_IMAGE_SIZE);

    // SAFETY: querying current process module handles via Win32 PSAPI.
    unsafe {
        let proc_handle = GetCurrentProcess();
        let mut modules: Vec<HMODULE> = vec![std::ptr::null_mut(); 1024];
        let mut needed = 0u32;
        let ok = EnumProcessModules(
            proc_handle,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<HMODULE>()) as u32,
            &mut needed,
        );
        if ok == 0 {
            return None;
        }
        let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
        for &hmod in &modules[..count] {
            if hmod.is_null() {
                continue;
            }
            let mut info: MODULEINFO = std::mem::zeroed();
            if GetModuleInformation(
                proc_handle,
                hmod,
                &mut info,
                std::mem::size_of::<MODULEINFO>() as u32,
            ) == 0
            {
                continue;
            }
            let base = info.lpBaseOfDll as usize;
            let size = info.SizeOfImage as usize;
            if size < min_size {
                continue;
            }
            if let Some(found) =
                validate_mapped_candidate(base, size, DiscoverySource::PebModuleScan, profile)
            {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn scan_peb_modules(_profile: &SignatureProfile) -> Option<DiscoveredHost> {
    None
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn scan_vad_manual_maps(profile: &SignatureProfile) -> Option<DiscoveredHost> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };

    let min_size = profile.min_image_size.unwrap_or(DEFAULT_MIN_IMAGE_SIZE);
    let mut addr: usize = 0x0000_0000_0001_0000;
    let max_user: usize = 0x0000_7FFF_FFFF_0000;
    let mut steps = 0usize;

    while addr < max_user && steps < 250_000 {
        steps += 1;
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `VirtualQuery` safely inspects virtual address ranges.
        let ret = unsafe {
            VirtualQuery(
                addr as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 || mbi.RegionSize == 0 {
            break;
        }
        let base = mbi.BaseAddress as usize;
        let alloc_base = mbi.AllocationBase as usize;
        let readable = (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) == 0
            && (mbi.Protect
                & (PAGE_READONLY
                    | PAGE_READWRITE
                    | PAGE_EXECUTE_READ
                    | PAGE_EXECUTE_READWRITE))
                != 0;

        if mbi.State == MEM_COMMIT && base == alloc_base && readable && mbi.RegionSize >= 0x1000 {
            // SAFETY: verified committed readable region of >= 4 KiB.
            let hdr = unsafe { std::slice::from_raw_parts(base as *const u8, 0x1000) };
            if &hdr[0..2] == b"MZ"
                && let Some(pe) = parse_mapped_pe_info(hdr, min_size)
                && let Some(found) = unsafe {
                    validate_mapped_candidate(
                        base,
                        pe.size_of_image,
                        DiscoverySource::VadManualMap,
                        profile,
                    )
                }
            {
                return Some(found);
            }
        }

        match base.checked_add(mbi.RegionSize) {
            Some(next) if next > addr => addr = next,
            _ => break,
        }
    }
    None
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn scan_vad_manual_maps(_profile: &SignatureProfile) -> Option<DiscoveredHost> {
    None
}

/// Checks via `VirtualQuery` that `[addr, addr + len)` is entirely committed & readable.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn is_readable_range(addr: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };

    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cursor = addr;
    let mut hops = 0usize;
    while cursor < end && hops < 1024 {
        hops += 1;
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `VirtualQuery` never faults on arbitrary user addresses.
        let ret = unsafe {
            VirtualQuery(
                cursor as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        let prot = mbi.Protect;
        if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
            return false;
        }
        let readable = (prot
            & (PAGE_READONLY | PAGE_READWRITE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE))
            != 0;
        if !readable {
            return false;
        }
        let Some(region_end) = (mbi.BaseAddress as usize).checked_add(mbi.RegionSize) else {
            return false;
        };
        if region_end <= cursor {
            return false;
        }
        cursor = region_end;
    }
    cursor >= end
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn is_readable_range(_addr: usize, _len: usize) -> bool {
    false
}

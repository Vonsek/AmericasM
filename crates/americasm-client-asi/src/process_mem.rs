//! Safe speculative process-memory reader abstraction (`ProcessMemory`),
//! Win32 `SelfProcessMemory` (`ReadProcessMemory(GetCurrentProcess(), ...)`),
//! and deterministic sparse `FakeMemory` for unit testing RAGE9 struct walkers.

#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::HashMap;

/// Lowest plausible user-space virtual address on Windows x64.
pub const MIN_USER_ADDR: usize = 0x1_0000;

/// Highest plausible user-space virtual address on Windows x64.
pub const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;

/// Read-only abstraction over a virtual address space so speculative RAGE9 struct
/// readers never dereference stale pointers in production and remain 100% unit-testable
/// against sparse synthetic memory maps.
pub trait ProcessMemory {
    /// Attempts to read exactly `dst.len()` bytes starting at `addr` into `dst`.
    /// Returns `true` if every byte was readable and copied, or `false` if any part
    /// of `[addr, addr + dst.len())` is unmapped, guarded, or overflows.
    fn read_bytes(&self, addr: usize, dst: &mut [u8]) -> bool;

    /// Reads a fixed-size byte array `[u8; N]` from `addr`.
    #[inline]
    fn read_array<const N: usize>(&self, addr: usize) -> Option<[u8; N]> {
        let mut buf = [0u8; N];
        self.read_bytes(addr, &mut buf).then_some(buf)
    }

    /// Reads a single `u8` from `addr`.
    #[inline]
    fn read_u8(&self, addr: usize) -> Option<u8> {
        self.read_array::<1>(addr).map(|b| b[0])
    }

    /// Reads a little-endian `u16` from `addr`.
    #[inline]
    fn read_u16(&self, addr: usize) -> Option<u16> {
        self.read_array::<2>(addr).map(u16::from_le_bytes)
    }

    /// Reads a little-endian `u32` from `addr`.
    #[inline]
    fn read_u32(&self, addr: usize) -> Option<u32> {
        self.read_array::<4>(addr).map(u32::from_le_bytes)
    }

    /// Reads a little-endian `i32` from `addr`.
    #[inline]
    fn read_i32(&self, addr: usize) -> Option<i32> {
        self.read_array::<4>(addr).map(i32::from_le_bytes)
    }

    /// Reads a little-endian `u64` from `addr`.
    #[inline]
    fn read_u64(&self, addr: usize) -> Option<u64> {
        self.read_array::<8>(addr).map(u64::from_le_bytes)
    }

    /// Reads a native-width little-endian `usize` from `addr`.
    #[inline]
    fn read_usize(&self, addr: usize) -> Option<usize> {
        self.read_array::<{ std::mem::size_of::<usize>() }>(addr)
            .map(usize::from_le_bytes)
    }

    /// Reads a little-endian IEEE-754 `f32` from `addr`.
    #[inline]
    fn read_f32(&self, addr: usize) -> Option<f32> {
        self.read_u32(addr).map(f32::from_bits)
    }
}

/// Production [`ProcessMemory`] backed by Win32 `ReadProcessMemory(GetCurrentProcess(), ...)`.
///
/// Unlike raw pointer dereferences, `ReadProcessMemory` safely returns `false` on unmapped,
/// guarded, or concurrently freed pages without raising an access violation.
#[derive(Copy, Clone, Debug, Default)]
pub struct SelfProcessMemory;

impl SelfProcessMemory {
    /// Creates a handle to the current process's virtual address space.
    #[inline]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
impl ProcessMemory for SelfProcessMemory {
    fn read_bytes(&self, addr: usize, dst: &mut [u8]) -> bool {
        use core::ffi::c_void;
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        if dst.is_empty() {
            return true;
        }
        let Some(end) = addr.checked_add(dst.len()) else {
            return false;
        };
        if addr < MIN_USER_ADDR || end > MAX_USER_ADDR {
            return false;
        }

        let mut bytes_read: usize = 0;
        // SAFETY: `GetCurrentProcess()` returns the pseudo-handle for this process; `dst` is a
        // valid writable slice of `dst.len()` bytes; `ReadProcessMemory` kernel-probes `addr`
        // safely without faulting on unmapped pages.
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                addr as *const c_void,
                dst.as_mut_ptr() as *mut c_void,
                dst.len(),
                &mut bytes_read,
            )
        };
        ok != 0 && bytes_read == dst.len()
    }
}

#[cfg(not(windows))]
impl ProcessMemory for SelfProcessMemory {
    fn read_bytes(&self, _addr: usize, dst: &mut [u8]) -> bool {
        dst.is_empty()
    }
}

/// Deterministic sparse byte-map [`ProcessMemory`] implementation for unit testing
/// RAGE9 struct walkers (ECS tables, native handler prologues, anim graphs) without a live game.
#[derive(Clone, Debug, Default)]
pub struct FakeMemory {
    bytes: HashMap<usize, u8>,
}

impl FakeMemory {
    /// Creates an empty sparse address space.
    pub fn new() -> Self {
        Self {
            bytes: HashMap::new(),
        }
    }

    /// Returns the number of mapped bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns `true` when no bytes are mapped.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Writes `data` contiguously starting at `addr`.
    pub fn write_bytes(&mut self, addr: usize, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            if let Some(a) = addr.checked_add(i) {
                self.bytes.insert(a, b);
            }
        }
    }

    /// Unmaps `[addr, addr + len)`.
    pub fn remove_range(&mut self, addr: usize, len: usize) {
        for i in 0..len {
            if let Some(a) = addr.checked_add(i) {
                self.bytes.remove(&a);
            }
        }
    }

    /// Writes a `u8` at `addr`.
    pub fn write_u8(&mut self, addr: usize, val: u8) {
        self.write_bytes(addr, &[val]);
    }

    /// Writes a little-endian `u16` at `addr`.
    pub fn write_u16(&mut self, addr: usize, val: u16) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    /// Writes a little-endian `u32` at `addr`.
    pub fn write_u32(&mut self, addr: usize, val: u32) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    /// Writes a little-endian `i32` at `addr`.
    pub fn write_i32(&mut self, addr: usize, val: i32) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    /// Writes a little-endian `u64` at `addr`.
    pub fn write_u64(&mut self, addr: usize, val: u64) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    /// Writes a little-endian `usize` at `addr`.
    pub fn write_usize(&mut self, addr: usize, val: usize) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    /// Writes a little-endian `f32` at `addr`.
    pub fn write_f32(&mut self, addr: usize, val: f32) {
        self.write_bytes(addr, &val.to_le_bytes());
    }
}

impl ProcessMemory for FakeMemory {
    fn read_bytes(&self, addr: usize, dst: &mut [u8]) -> bool {
        if dst.is_empty() {
            return true;
        }
        if addr.checked_add(dst.len()).is_none() {
            return false;
        }
        // Validate every byte is mapped before mutating `dst`.
        for i in 0..dst.len() {
            if !self.bytes.contains_key(&(addr + i)) {
                return false;
            }
        }
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = self.bytes[&(addr + i)];
        }
        true
    }
}

//! What the client was doing, kept where the crash reporter can read it without a lock.
//!
//! The crash report (`crash.rs`) ends with one `context:` line built from these slots: the
//! title build, the last resource that started and the last game native a script called. The
//! launcher turns the report into a crash signature and a crash ID (`crash_id.rs` in the
//! installer); these fields make two reports with the same signature easy to tell apart.
//!
//! Writers store plain bytes into fixed atomic slots. A reader that races a writer may see a mix
//! of two values; that is fine for a diagnostic line and never unsafe.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Bytes kept for the title build (`<pe timestamp>-<image size>`, hex).
pub const TITLE_BUILD_LEN: usize = 24;
/// Bytes kept for the last resource name.
pub const RESOURCE_LEN: usize = 64;

static TITLE_BUILD: [AtomicU8; TITLE_BUILD_LEN] = [const { AtomicU8::new(0) }; TITLE_BUILD_LEN];
static LAST_RESOURCE: [AtomicU8; RESOURCE_LEN] = [const { AtomicU8::new(0) }; RESOURCE_LEN];
static LAST_NATIVE: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SCRIPT_PROG: AtomicU32 = AtomicU32::new(0);
static ACTIVE_SCRIPT_TID: AtomicU32 = AtomicU32::new(0);
static SCRIPT_VM_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_SCRIPT_PROG: AtomicU32 = AtomicU32::new(0);
static LAST_SCRIPT_TID: AtomicU32 = AtomicU32::new(0);

/// Lock-free snapshot of the RAGE9 script VM execution state for VEH crash diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScriptVmSnapshot {
    pub active_prog_hash: u32,
    pub active_thread_id: u32,
    pub vm_active: bool,
    pub last_prog_hash: u32,
    pub last_thread_id: u32,
}

/// Records entry into `scrThread::Run` for a RAGE9 script program and thread ID (lock-free).
#[inline]
pub fn enter_script_vm(prog_hash: u32, thread_id: u32) {
    ACTIVE_SCRIPT_PROG.store(prog_hash, Ordering::Relaxed);
    ACTIVE_SCRIPT_TID.store(thread_id, Ordering::Relaxed);
    if prog_hash != 0 {
        LAST_SCRIPT_PROG.store(prog_hash, Ordering::Relaxed);
        LAST_SCRIPT_TID.store(thread_id, Ordering::Relaxed);
    }
    SCRIPT_VM_ACTIVE.store(true, Ordering::Release);
}

/// Marks exit from `scrThread::Run` at the end of the game script tick (lock-free).
#[inline]
pub fn leave_script_vm() {
    SCRIPT_VM_ACTIVE.store(false, Ordering::Release);
    ACTIVE_SCRIPT_PROG.store(0, Ordering::Relaxed);
    ACTIVE_SCRIPT_TID.store(0, Ordering::Relaxed);
}

/// Returns the current RAGE9 script VM snapshot with zero heap allocations and zero locks.
pub fn script_vm_snapshot() -> ScriptVmSnapshot {
    let vm_active = SCRIPT_VM_ACTIVE.load(Ordering::Acquire);
    ScriptVmSnapshot {
        active_prog_hash: if vm_active {
            ACTIVE_SCRIPT_PROG.load(Ordering::Relaxed)
        } else {
            0
        },
        active_thread_id: if vm_active {
            ACTIVE_SCRIPT_TID.load(Ordering::Relaxed)
        } else {
            0
        },
        vm_active,
        last_prog_hash: LAST_SCRIPT_PROG.load(Ordering::Relaxed),
        last_thread_id: LAST_SCRIPT_TID.load(Ordering::Relaxed),
    }
}

/// The title build as the crash report names it: PE time stamp and image size, both in hex.
pub fn title_build_id(time_date_stamp: u32, size_of_image: u32) -> String {
    format!("{time_date_stamp:08x}-{size_of_image:x}")
}

/// Keeps only bytes that are safe in a one-line `key=value` report field.
fn field_byte(b: u8) -> u8 {
    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'@') {
        b
    } else {
        b'_'
    }
}

fn store(slot: &[AtomicU8], value: &str) {
    let bytes = value.as_bytes();
    let n = bytes.len().min(slot.len());
    for (i, cell) in slot.iter().enumerate() {
        let b = if i < n { field_byte(bytes[i]) } else { 0 };
        cell.store(b, Ordering::Relaxed);
    }
}

/// Copies a slot into `dst` up to the first zero. Returns the bytes copied.
fn load_into(slot: &[AtomicU8], dst: &mut [u8]) -> usize {
    let mut n = 0;
    for cell in slot {
        if n >= dst.len() {
            break;
        }
        let b = cell.load(Ordering::Relaxed);
        if b == 0 {
            break;
        }
        dst[n] = b;
        n += 1;
    }
    n
}

/// Records the title build once discovery has read the title's PE header.
pub fn set_title_build(id: &str) {
    store(&TITLE_BUILD, id);
}

/// Records a resource that just started.
pub fn note_resource_started(name: &str) {
    store(&LAST_RESOURCE, name);
}

/// Records a game native a script is about to call. One relaxed store: cheap on every call.
#[inline]
pub fn note_native(hash: u64) {
    LAST_NATIVE.store(hash, Ordering::Relaxed);
}

/// The title build recorded so far (empty when unknown).
pub fn title_build() -> String {
    let mut buf = [0u8; TITLE_BUILD_LEN];
    let n = load_into(&TITLE_BUILD, &mut buf);
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Writes ` title_build=<id>` (nothing when unknown) into `dst`, for the report's first line.
/// No heap, no lock. Returns the bytes written.
pub fn write_title_build_field(dst: &mut [u8]) -> usize {
    const KEY: &[u8] = b" title_build=";
    if dst.len() <= KEY.len() {
        return 0;
    }
    let mut tmp = [0u8; TITLE_BUILD_LEN];
    let n = load_into(&TITLE_BUILD, &mut tmp);
    if n == 0 {
        return 0;
    }
    let n = n.min(dst.len() - KEY.len());
    dst[..KEY.len()].copy_from_slice(KEY);
    dst[KEY.len()..KEY.len() + n].copy_from_slice(&tmp[..n]);
    KEY.len() + n
}

/// Writes the `  context: ...` line (with its newline) into `dst`. No heap, no lock. Returns the
/// bytes written; 0 when `dst` is too small for the whole line.
pub fn write_context_line(dst: &mut [u8]) -> usize {
    let mut line = [0u8; 64 + TITLE_BUILD_LEN + RESOURCE_LEN + 32];
    let mut pos = 0usize;
    let mut push = |bytes: &[u8], pos: &mut usize| {
        let end = (*pos + bytes.len()).min(line.len());
        line[*pos..end].copy_from_slice(&bytes[..end - *pos]);
        *pos = end;
    };
    push(b"  context: asi=", &mut pos);
    push(crate::diag_log::CLIENT_VERSION.as_bytes(), &mut pos);
    push(b" title_build=", &mut pos);
    let mut tmp = [0u8; RESOURCE_LEN];
    let n = load_into(&TITLE_BUILD, &mut tmp);
    push(if n == 0 { b"unknown" } else { &tmp[..n] }, &mut pos);
    push(b" last_resource=", &mut pos);
    let n = load_into(&LAST_RESOURCE, &mut tmp);
    push(if n == 0 { b"none" } else { &tmp[..n] }, &mut pos);
    push(b" last_native=0x", &mut pos);
    let native = LAST_NATIVE.load(Ordering::Relaxed);
    let mut hex = [0u8; 16];
    for (i, h) in hex.iter_mut().enumerate() {
        let nib = ((native >> ((15 - i) * 4)) & 0xF) as u8;
        *h = if nib < 10 {
            b'0' + nib
        } else {
            b'a' + nib - 10
        };
    }
    push(&hex, &mut pos);
    push(b"\n", &mut pos);
    if pos > dst.len() {
        return 0;
    }
    dst[..pos].copy_from_slice(&line[..pos]);
    pos
}

/// File in the data folder the launcher reads the title build from (`session_health.rs`).
pub const TITLE_BUILD_FILENAME: &str = "title-build.txt";
/// File in the data folder the launcher shows on its next start (`session_health.rs`).
pub const LAST_ERROR_FILENAME: &str = "last-error.txt";

fn write_mp_file(mp_dir: &std::path::Path, name: &str, text: &str) {
    let Ok(path) = crate::sp_isolation::guard_mp_write_path(&mp_dir.join(name)) else {
        return;
    };
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Saves the title build beside `boot-state.txt`, so the launcher can count sessions per build.
pub fn persist_title_build(mp_dir: &std::path::Path, id: &str) {
    write_mp_file(mp_dir, TITLE_BUILD_FILENAME, &format!("{id}\n"));
}

/// The text of `last-error.txt`.
pub fn last_error_text(code: &str, text: &str) -> String {
    let one_line = |s: &str| s.replace(['\r', '\n'], " ");
    format!("code={}\ntext={}\n", one_line(code), one_line(text))
}

/// Leaves a problem the client understands for the launcher to explain on its next start,
/// instead of a game that only closed or stayed dormant.
pub fn record_last_error(mp_dir: &std::path::Path, code: &str, text: &str) {
    write_mp_file(mp_dir, LAST_ERROR_FILENAME, &last_error_text(code, text));
}

/// The game's own hang watchdog (`title+0x2215C35` on Series X 1.0.2.1, see `ENGINE_ATLAS.md`
/// "CRASH40") kills the process on purpose when its main loop heartbeat is 30 s old:
/// `mov dword ptr [0], 0` followed by `int3`. Recognised by the instruction bytes, so it holds on
/// any build.
pub const HANG_KILL_BYTES: [u8; 11] = [0xC7, 0x04, 0x25, 0, 0, 0, 0, 0, 0, 0, 0];

/// The line a crash report gets when the faulting instruction is the game's hang kill.
pub const HANG_KILL_VERDICT: &[u8] =
    b"  verdict: hang_kill (the game's own watchdog: its main loop did not tick for 30 s)\n";

/// True when `code` (the bytes at the faulting rip) is the hang kill and the fault was a write
/// to address 0.
pub fn is_hang_kill(code: &[u8], write_to_zero: bool) -> bool {
    write_to_zero && code.starts_with(&HANG_KILL_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hang_kill_is_recognised_by_its_bytes() {
        let mut code = HANG_KILL_BYTES.to_vec();
        code.push(0xCC);
        assert!(is_hang_kill(&code, true));
        assert!(!is_hang_kill(&code, false));
        code[3] = 8;
        assert!(!is_hang_kill(&code, true));
        assert!(!is_hang_kill(&HANG_KILL_BYTES[..5], true));
    }

    // One test touches the global slots, so parallel tests can't race on them.
    #[test]
    fn context_line_names_build_resource_and_native() {
        let mut buf = [0u8; 256];
        set_title_build(&title_build_id(0x675b_2000, 0x3000));
        note_resource_started("my res\nwith junk");
        note_native(0x61E3_F9C2_08A4_F29D);
        let n = write_context_line(&mut buf);
        let line = std::str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(
            line,
            format!(
                "  context: asi={} title_build=675b2000-3000 last_resource=my_res_with_junk last_native=0x61e3f9c208a4f29d\n",
                crate::diag_log::CLIENT_VERSION
            )
        );
        assert_eq!(title_build(), "675b2000-3000");

        let n = write_title_build_field(&mut buf);
        assert_eq!(&buf[..n], b" title_build=675b2000-3000");
        // Too small: nothing, never a cut line.
        let mut small = [0u8; 10];
        assert_eq!(write_context_line(&mut small), 0);
        assert_eq!(write_title_build_field(&mut small), 0);

        // A long resource name is cut to the slot, not past it.
        note_resource_started(&"r".repeat(200));
        let n = write_context_line(&mut buf);
        let line = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(line.contains(&format!("last_resource={} ", "r".repeat(RESOURCE_LEN))));
    }

    #[test]
    fn last_error_is_two_single_lines() {
        assert_eq!(
            last_error_text("signatures_missing", "line one\nline two"),
            "code=signatures_missing\ntext=line one line two\n"
        );
    }

    #[test]
    fn script_vm_snapshot_tracks_active_and_last_script() {
        leave_script_vm();
        enter_script_vm(0x5b5e_effe, 42);
        let active = script_vm_snapshot();
        assert!(active.vm_active);
        assert_eq!(active.active_prog_hash, 0x5b5e_effe);
        assert_eq!(active.active_thread_id, 42);
        assert_eq!(active.last_prog_hash, 0x5b5e_effe);
        assert_eq!(active.last_thread_id, 42);

        leave_script_vm();
        let after = script_vm_snapshot();
        assert!(!after.vm_active);
        assert_eq!(after.active_prog_hash, 0);
        assert_eq!(after.active_thread_id, 0);
        assert_eq!(after.last_prog_hash, 0x5b5e_effe);
        assert_eq!(after.last_thread_id, 42);
    }
}

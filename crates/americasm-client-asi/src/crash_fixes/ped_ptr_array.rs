//! #26: a ped destroyed while it is still listed in an engine `CPed*` array.
//!
//! About a second after the world loads, the engine walks a container's `CPed*` array and
//! calls a virtual type check on every entry. A ped the client destroyed during the local
//! model swap could still be listed; its vtable is then null or garbage and the call faults.
//! The fix (`stability_hooks`) drops entries that are no longer live objects right before
//! the scan: null, unreadable, a vtable or its slot 1 outside the title image, or a
//! `PED_POOL` slot that is no longer allocated.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "ped-ptr-array",
    issue: "#26",
    signature: "title-<Series X 1.0.2.1>+0x00613b56 (ACCESS_VIOLATION reading 0x8 or a non-canonical address)",
    summary: "The engine type-checks a destroyed ped still listed in a container's CPed* array.",
    reproduce: "Join any server with the fix off: the game closes 0.3-1 s after world_ready, right after the local model swap.",
    engine_site: "title+0x6f9a40 loops the array (data +0x78, u16 count +0x80) and calls title+0x6fa320 -> title+0x613b40 (vtbl[1] type check); site ped_ptr_array_scan_site",
    fix: "stability_hooks::compact_ped_ptr_array",
    test: "asi_tests::stale_ped_ptr_array_compaction_drops_dead_and_null_entries_only",
};

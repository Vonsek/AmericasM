//! Clean-room unit tests for V3 RAGE9 RE additions:
//! - `ProcessMemory` (`SelfProcessMemory` + `FakeMemory`)
//! - `NativeInvoker` / `NativeCallQueue` + handler prologue hash verification
//! - Boot pad auto-pairing (`should_auto_pair_pad_slot0` + AOB discovery)
//! - ECS Component 51 (`0x33`, `+0xbf4`) death detection
//! - Animation-graph locomotion fallback + 16-slot hash table reader
//! - Spawn-visibility grace window, `KIND_DRESSED` (`0x22`) fallback, and 1500 ms local swap cooldown

use std::collections::HashMap;
use std::time::{Duration, Instant};

use americasm::boot_spawn::should_auto_pair_pad_slot0;
use americasm::discovery::{ResolvedExtendedSync, ResolvedSaveFreeBoot};
use americasm::native_invoker::{
    MAX_DRAIN_PER_TICK, MAX_QUEUED_NATIVES, NativeCallContext, NativeCallOutcome, NativeCallQueue,
    NativeInvoker, extract_handler_prologue_hash, verify_handler_prologue_hash,
};
use americasm::process_mem::{FakeMemory, ProcessMemory, SelfProcessMemory};
use americasm::world_sync::{
    ANIM_GRAPH_SLOT_STRIDE, ANIM_GRAPH_STATE_MOVING, ANIM_GRAPH_STATE_STANDING, AnimGraphLocoState,
    LOCAL_MODEL_SWAP_COOLDOWN, PED_COMP_DEATH_FLAG_OFF, PED_COMP_DEATH_SLOT,
    PED_CREATE_KIND_DRESSED, PED_CREATE_KIND_METAPED, REMOTE_PED_SPAWN_GRACE_DURATION,
    find_anim_graph_param_slot, is_in_spawn_visibility_grace, is_local_model_swap_cooling_down,
    read_ped_ecs_death_flag, select_ped_create_kind,
};

// ---------------------------------------------------------------------------
// 1. ProcessMemory (`FakeMemory` & `SelfProcessMemory`)
// ---------------------------------------------------------------------------

#[test]
fn fake_memory_reads_primitives_and_rejects_partial_or_overflow() {
    let mut mem = FakeMemory::new();
    assert!(mem.is_empty());

    let base = 0x0000_0001_4000_0000usize;
    mem.write_u8(base, 0xAB);
    mem.write_u16(base + 2, 0x1234);
    mem.write_u32(base + 4, 0xDEAD_BEEF);
    mem.write_i32(base + 8, -1);
    mem.write_u64(base + 16, 0x0123_4567_89AB_CDEF);
    mem.write_f32(base + 24, 3.5);

    assert_eq!(mem.read_u8(base), Some(0xAB));
    assert_eq!(mem.read_u16(base + 2), Some(0x1234));
    assert_eq!(mem.read_u32(base + 4), Some(0xDEAD_BEEF));
    assert_eq!(mem.read_i32(base + 8), Some(-1));
    assert_eq!(mem.read_u64(base + 16), Some(0x0123_4567_89AB_CDEF));
    assert_eq!(mem.read_f32(base + 24), Some(3.5));

    // Partial unmapped read must return false without mutating dst.
    let mut dst = [0x55u8; 4];
    assert!(!mem.read_bytes(base, &mut dst));
    assert_eq!(dst, [0x55u8; 4]);

    // Address wraparound must return false cleanly.
    assert!(!mem.read_bytes(usize::MAX - 2, &mut dst));

    // Removing a range makes it unreadable again.
    mem.remove_range(base + 4, 4);
    assert_eq!(mem.read_u32(base + 4), None);
}

#[test]
fn self_process_memory_reads_stack_and_rejects_null_or_unmapped() {
    let mem = SelfProcessMemory::new();
    let local_val: u64 = 0xCAFE_BABE_1234_5678;
    let addr = (&local_val as *const u64) as usize;

    #[cfg(windows)]
    assert_eq!(mem.read_u64(addr), Some(local_val));

    // Null / low addresses must never fault and must return None.
    assert_eq!(mem.read_u64(0), None);
    assert_eq!(mem.read_u64(0x1000), None);
    assert_eq!(mem.read_u64(usize::MAX - 4), None);
}

// ---------------------------------------------------------------------------
// 2. NativeInvoker & Handler Prologue Hash Verification
// ---------------------------------------------------------------------------

#[test]
fn native_prologue_hash_extraction_supports_canonical_and_fallback() {
    let mut mem = FakeMemory::new();
    let handler_a = 0x0000_0001_4200_1000usize;
    let expected_hash: u64 = 0x098B_4FCD_5AC5_BBC7;

    // Canonical RAGE9 pattern: `48 8B 01; 48 B9 <imm64>; 48 89 08` padded to 48 bytes.
    let mut prologue = [0x90u8; 48];
    prologue[0..3].copy_from_slice(&[0x48, 0x8B, 0x01]);
    prologue[3..5].copy_from_slice(&[0x48, 0xB9]);
    prologue[5..13].copy_from_slice(&expected_hash.to_le_bytes());
    prologue[13..16].copy_from_slice(&[0x48, 0x89, 0x08]);
    mem.write_bytes(handler_a, &prologue);

    assert_eq!(
        extract_handler_prologue_hash(&mem, handler_a),
        Some(expected_hash)
    );
    assert!(verify_handler_prologue_hash(&mem, handler_a, expected_hash));
    assert!(!verify_handler_prologue_hash(
        &mem,
        handler_a,
        expected_hash ^ 1
    ));

    // Fallback pattern: `48 B9 <imm64>` without trailing `48 89 08`.
    let handler_b = 0x0000_0001_4200_2000usize;
    let hash_b: u64 = 0x1122_3344_5566_7788;
    let mut prologue_b = [0x90u8; 48];
    prologue_b[10..12].copy_from_slice(&[0x48, 0xB9]);
    prologue_b[12..20].copy_from_slice(&hash_b.to_le_bytes());
    mem.write_bytes(handler_b, &prologue_b);
    assert_eq!(extract_handler_prologue_hash(&mem, handler_b), Some(hash_b));

    // Unmapped handler returns None cleanly.
    assert_eq!(
        extract_handler_prologue_hash(&mem, 0x0000_0001_4999_0000),
        None
    );
}

#[test]
fn native_call_queue_enforces_sp_dormancy_bounds_and_hash_verification() {
    let mut mem = FakeMemory::new();
    let handler_addr = 0x0000_0001_4300_0000usize;
    let good_hash: u64 = 0xABCD_EF01_2345_6789;
    let mut prologue = [0x90u8; 48];
    prologue[0..2].copy_from_slice(&[0x48, 0xB9]);
    prologue[2..10].copy_from_slice(&good_hash.to_le_bytes());
    prologue[10..13].copy_from_slice(&[0x48, 0x89, 0x08]);
    mem.write_bytes(handler_addr, &prologue);

    let mut q = NativeCallQueue::new();

    // 1. SP-dormant (`active == false`): rejects enqueue immediately.
    assert_eq!(
        q.enqueue_native(false, handler_addr, Some(good_hash), &[1, 2])
            .unwrap_err(),
        NativeCallOutcome::Inactive
    );
    assert!(q.is_empty());

    // 2. Hash mismatch prevents execution and reports HashMismatch.
    let mismatch_handle = q
        .enqueue_native(true, handler_addr, Some(0x9999), &[42])
        .expect("enqueue mismatch");
    let ok_handle = q
        .enqueue_native(true, handler_addr, Some(good_hash), &[10, 20])
        .expect("enqueue ok");

    let executed = q.drain_with(
        true,
        MAX_DRAIN_PER_TICK,
        &mem,
        |_addr, ctx: &mut NativeCallContext| {
            // SAFETY: `ctx.args` and `ctx.return_value` point to valid stack buffers created by `drain_with`.
            let a0 = unsafe { *ctx.args };
            let a1 = unsafe { *ctx.args.add(1) };
            unsafe {
                *ctx.return_value = a0 + a1;
                *ctx.return_value.add(1) = u64::from(ctx.arg_count);
            }
        },
    );
    assert_eq!(executed, 1);
    assert_eq!(
        *mismatch_handle.lock().unwrap(),
        Some(NativeCallOutcome::HashMismatch {
            expected: 0x9999,
            actual: Some(good_hash),
        })
    );
    assert_eq!(
        *ok_handle.lock().unwrap(),
        Some(NativeCallOutcome::Ok([30, 2, 0]))
    );

    // 3. Queue capacity bound (`MAX_QUEUED_NATIVES`) and per-tick drain bound (`MAX_DRAIN_PER_TICK`).
    for i in 0..MAX_QUEUED_NATIVES {
        assert!(
            q.enqueue_native(true, handler_addr, None, &[i as u64])
                .is_ok()
        );
    }
    assert_eq!(
        q.enqueue_native(true, handler_addr, None, &[999])
            .unwrap_err(),
        NativeCallOutcome::QueueFull
    );
    let drained = q.drain_with(true, MAX_QUEUED_NATIVES, &mem, |_addr, _ctx| {});
    assert_eq!(drained, MAX_DRAIN_PER_TICK);
    assert_eq!(q.len(), MAX_QUEUED_NATIVES - MAX_DRAIN_PER_TICK);

    // 4. `clear_with_inactive` flushes remaining entries cleanly.
    q.clear_with_inactive();
    assert!(q.is_empty());

    // 5. `NativeInvoker::install` with `mp_enabled == false` installs zero hooks.
    let inv = unsafe { NativeInvoker::install(0x0001_4000_0000, Some(0x03de_7503), false) };
    assert!(inv.is_none());
}

// ---------------------------------------------------------------------------
// 3. Boot Pad Auto-Pairing + AOB Symbol Map Resolution
// ---------------------------------------------------------------------------

#[test]
fn boot_pad_auto_pairing_decision_and_aob_discovery() {
    let mut mem = FakeMemory::new();
    let active_pad_addr = 0x0000_0001_46DD_5858usize;

    // Unmapped address -> false.
    assert!(!should_auto_pair_pad_slot0(&mem, active_pad_addr, true));

    // Unpaired (`-1`) in SP -> false (strictly SP-dormant!).
    mem.write_i32(active_pad_addr, -1);
    assert!(!should_auto_pair_pad_slot0(&mem, active_pad_addr, false));

    // Unpaired (`-1`) in MP -> true (should pair slot 0!).
    assert!(should_auto_pair_pad_slot0(&mem, active_pad_addr, true));

    // Already paired to slot 0 (`0`) or slot 1 (`1`) -> false (idempotent).
    mem.write_i32(active_pad_addr, 0);
    assert!(!should_auto_pair_pad_slot0(&mem, active_pad_addr, true));
    mem.write_i32(active_pad_addr, 1);
    assert!(!should_auto_pair_pad_slot0(&mem, active_pad_addr, true));

    // Discovery symbol map wiring for all 4 new AOBs.
    let mut map = HashMap::new();
    map.insert("script_vm_native_dispatch_site".to_owned(), 0x03de_7503);
    map.insert("boot_pair_pads_site".to_owned(), 0x0053_8a0b);
    map.insert("fn_pair_pad_slot".to_owned(), 0x0223_45f0);
    map.insert("g_active_pad_index".to_owned(), 0x06dd_5858);

    let ext = ResolvedExtendedSync::from_symbol_map(&map);
    assert_eq!(ext.script_vm_native_dispatch_site, Some(0x03de_7503));

    let sfb = ResolvedSaveFreeBoot::from_symbol_map(&map);
    assert_eq!(sfb.boot_pair_pads_site, Some(0x0053_8a0b));
    assert_eq!(sfb.fn_pair_pad_slot, Some(0x0223_45f0));
    assert_eq!(sfb.g_active_pad_index, Some(0x06dd_5858));
    assert_eq!(sfb.resolved_count(), 3);
}

// ---------------------------------------------------------------------------
// 4. ECS Component-51 Death Detection via FakeMemory
// ---------------------------------------------------------------------------

#[test]
fn ecs_component_51_death_flag_reader_walks_fake_memory_safely() {
    let mut mem = FakeMemory::new();
    let base = 0x0000_0001_4000_0000usize;
    let stride_rva = 0x0ABB_EECCusize;
    let map_rva = 0x0ABB_EED8usize;
    let pools_rva = 0x0ABB_EEE8usize;

    let ext = ResolvedExtendedSync {
        ped_comp_stride: Some(stride_rva),
        ped_comp_map: Some(map_rva),
        ped_comp_pools: Some(pools_rva),
        ..ResolvedExtendedSync::default()
    };

    let stride: u32 = 80;
    let map_ptr: usize = 0x0000_0002_1000_0000;
    let pools_ptr: usize = 0x0000_0002_2000_0000;
    let pool51_base: usize = 0x0000_0002_3000_0000;
    let elem_size: usize = 0x1000;

    // Include RAGE9 low 4-bit pointer tags to verify `untag_ptr` (`ptr & !0x0f`) works cleanly.
    let tagged_map_ptr = (map_ptr as u64) | 0x05;
    let tagged_pools_ptr = (pools_ptr as u64) | 0x0A;
    let tagged_pool51_base = (pool51_base as u64) | 0x0C;

    mem.write_u32(base + stride_rva, stride);
    mem.write_u64(base + map_rva, tagged_map_ptr);
    mem.write_u64(base + pools_rva, tagged_pools_ptr);

    // Ped handle: type bits `0x0006_0000` (PED) | ped_idx = 7.
    let ped_idx: usize = 7;
    let ped_handle: u32 = 0x0006_0000 | (ped_idx as u32);
    let comp_idx: u16 = 3;

    mem.write_u16(
        map_ptr + (ped_idx * (stride as usize) + PED_COMP_DEATH_SLOT) * 2,
        comp_idx,
    );
    mem.write_u64(pools_ptr + PED_COMP_DEATH_SLOT * 16, tagged_pool51_base);
    mem.write_u64(pools_ptr + PED_COMP_DEATH_SLOT * 16 + 8, elem_size as u64);

    let flag_addr = pool51_base + usize::from(comp_idx) * elem_size + PED_COMP_DEATH_FLAG_OFF;

    // Alive (`0`) -> Some(false).
    mem.write_u8(flag_addr, 0);
    assert_eq!(
        read_ped_ecs_death_flag(&mem, base, &ext, ped_handle),
        Some(false)
    );

    // Dead (`1`) -> Some(true).
    mem.write_u8(flag_addr, 1);
    assert_eq!(
        read_ped_ecs_death_flag(&mem, base, &ext, ped_handle),
        Some(true)
    );

    // Non-ped handle (vehicle type `0x0004_0000`) -> None.
    assert_eq!(read_ped_ecs_death_flag(&mem, base, &ext, 0x0004_0007), None);

    // Missing AOBs -> None.
    assert_eq!(
        read_ped_ecs_death_flag(&mem, base, &ResolvedExtendedSync::default(), ped_handle),
        None
    );

    // Unassigned component slot (`0xffff`) -> None.
    mem.write_u16(
        map_ptr + (ped_idx * (stride as usize) + PED_COMP_DEATH_SLOT) * 2,
        0xffff,
    );
    assert_eq!(read_ped_ecs_death_flag(&mem, base, &ext, ped_handle), None);
}

// ---------------------------------------------------------------------------
// 5. Animation-Graph Locomotion Fallback & 16-Slot Hash Table Reader
// ---------------------------------------------------------------------------

#[test]
fn anim_graph_loco_state_smoothly_transitions_standing_and_moving() {
    let mut loco = AnimGraphLocoState::new();
    assert_eq!(loco.smoothed_speed, 0.0);
    assert_eq!(loco.loco_state, ANIM_GRAPH_STATE_STANDING);

    // Ramp up toward 3.5 m/s over 1 second (10 ticks @ 0.1s).
    for _ in 0..10 {
        loco.step(3.5, 0.1);
    }
    assert_eq!(loco.loco_state, ANIM_GRAPH_STATE_MOVING);
    assert!(loco.smoothed_speed > 3.0 && loco.smoothed_speed <= 3.5);

    // NaN / negative targets are safely clamped and decay back to standing.
    for _ in 0..20 {
        loco.step(f32::NAN, 0.1);
    }
    assert_eq!(loco.loco_state, ANIM_GRAPH_STATE_STANDING);
    assert!(loco.smoothed_speed < 0.20);

    // Reset returns to exact idle standing.
    loco.reset();
    assert_eq!(loco.smoothed_speed, 0.0);
    assert_eq!(loco.loco_state, ANIM_GRAPH_STATE_STANDING);
}

#[test]
fn anim_graph_hash_table_reader_finds_keys_via_fake_memory() {
    let mut mem = FakeMemory::new();
    let table = 0x0000_0003_0000_1000usize;
    let target_key: u32 = 0x4E1A_9921;

    // Populate all 16 slots so the linear scan can safely read each slot key.
    for slot in 0..16usize {
        let entry = table + slot * ANIM_GRAPH_SLOT_STRIDE;
        let key = if slot == 11 {
            target_key
        } else {
            0x1000 + slot as u32
        };
        mem.write_u32(entry, key);
        mem.write_u32(entry + 4, ANIM_GRAPH_STATE_MOVING);
    }

    let val_addr = find_anim_graph_param_slot(&mem, table, target_key);
    assert_eq!(val_addr, Some(table + 11 * ANIM_GRAPH_SLOT_STRIDE + 4));
    assert_eq!(
        mem.read_u32(val_addr.unwrap()),
        Some(ANIM_GRAPH_STATE_MOVING)
    );

    // Unknown key or zero key -> None.
    assert_eq!(find_anim_graph_param_slot(&mem, table, 0xFFFF_EEEE), None);
    assert_eq!(find_anim_graph_param_slot(&mem, table, 0), None);
}

// ---------------------------------------------------------------------------
// 6. Spawn-Visibility Grace Window, KIND_DRESSED & 1500 ms Local Swap Cooldown
// ---------------------------------------------------------------------------

#[test]
fn spawn_visibility_grace_kind_dressed_and_local_swap_cooldown() {
    let t0 = Instant::now();

    // Grace window active on ticks 0 and 1 within 200 ms.
    assert!(is_in_spawn_visibility_grace(t0, t0, 0));
    assert!(is_in_spawn_visibility_grace(
        t0,
        t0 + Duration::from_millis(50),
        1
    ));
    // Grace window expires at tick 2 OR once duration >= 200 ms.
    assert!(!is_in_spawn_visibility_grace(
        t0,
        t0 + Duration::from_millis(50),
        2
    ));
    assert!(!is_in_spawn_visibility_grace(
        t0,
        t0 + REMOTE_PED_SPAWN_GRACE_DURATION,
        0
    ));

    // KIND_DRESSED (`0x22`) fallback only when `var12` is all-zero; MetaPed (`6`) preserved otherwise.
    assert_eq!(select_ped_create_kind(&[0u8; 12]), PED_CREATE_KIND_DRESSED);
    let mut metaped_var12 = [0u8; 12];
    metaped_var12[0x0a] = 1;
    assert_eq!(
        select_ped_create_kind(&metaped_var12),
        PED_CREATE_KIND_METAPED
    );

    // Local model swap 1500 ms minimum cooldown (#690 playtest fix).
    assert!(!is_local_model_swap_cooling_down(None, t0));
    assert!(is_local_model_swap_cooling_down(
        Some(t0),
        t0 + Duration::from_millis(800)
    ));
    assert!(!is_local_model_swap_cooling_down(
        Some(t0),
        t0 + LOCAL_MODEL_SWAP_COOLDOWN
    ));
}

// ---------------------------------------------------------------------------
// 7. Live MetaPed SwissTable Scanner & Branded Window Title
// ---------------------------------------------------------------------------

#[test]
fn metaped_swisstable_scanner_and_window_title_branding() {
    use americasm::overlay_input::format_americasm_window_title;
    use americasm::world_sync::{
        MetapedCatalogCache, MetapedSlotKind, classify_metaped_category,
        scan_metaped_item_table_items,
    };

    assert_eq!(format_americasm_window_title(None), "AmericasM");
    assert_eq!(format_americasm_window_title(Some("   ")), "AmericasM");
    assert_eq!(
        format_americasm_window_title(Some("Leonida RP\r\n")),
        "AmericasM - Leonida RP"
    );

    assert_eq!(
        classify_metaped_category(0x864b_03ae),
        Some(MetapedSlotKind::Hair)
    );
    assert_eq!(
        classify_metaped_category(0x4c5d_d09a),
        Some(MetapedSlotKind::Top)
    );
    assert_eq!(
        classify_metaped_category(0xeee0_a2b6),
        Some(MetapedSlotKind::Bottom)
    );
    assert_eq!(
        classify_metaped_category(0xd7c6_badd),
        Some(MetapedSlotKind::Shoes)
    );
    assert_eq!(
        classify_metaped_category(0x9925_c067),
        Some(MetapedSlotKind::Accessories)
    );

    let mut mem = FakeMemory::new();
    let table_addr = 0x0000_0004_0000_1000usize;
    let groups_addr = 0x0000_0004_0000_2000usize;
    mem.write_u8(table_addr + 0x28, 1);
    mem.write_u32(table_addr + 0x18, 1);
    mem.write_u64(table_addr + 0x20, (groups_addr as u64) | 0x03); // tagged pointer

    // Group 0: 16 control bytes (empty = 0x80, occupied slots 2 and 9).
    let mut ctrl = [0x80u8; 16];
    ctrl[2] = 0x1A;
    ctrl[9] = 0x7F;
    mem.write_bytes(groups_addr, &ctrl);
    mem.write_u32(groups_addr + 0x10 + 2 * 12, 0xBEEF_0002);
    mem.write_u32(groups_addr + 0x10 + 9 * 12, 0xCAFE_0009);

    let items = scan_metaped_item_table_items(&mem, table_addr, 64);
    assert_eq!(items, vec![0xBEEF_0002, 0xCAFE_0009]);

    let cache = MetapedCatalogCache {
        hair: vec![0x1111_0001, 0x1111_0002],
        tops: vec![0x2222_0001],
        ..MetapedCatalogCache::default()
    };
    assert_eq!(cache.resolve_item_hash(MetapedSlotKind::Hair, 0), None);
    assert_eq!(
        cache.resolve_item_hash(MetapedSlotKind::Hair, 1),
        Some(0x1111_0001)
    );
    assert_eq!(
        cache.resolve_item_hash(MetapedSlotKind::Hair, 3),
        Some(0x1111_0001)
    );
    assert_eq!(
        cache.resolve_item_hash(MetapedSlotKind::Top, 1),
        Some(0x2222_0001)
    );
}

#[test]
fn diag_log_rotates_prev_session_and_records_lockfree_crash_breadcrumbs() {
    use americasm::crash::exception_code_name;
    use americasm::diag_log::{
        BUILD_GIT_SHA, DIAGNOSTIC_PREV_LOG_FILENAME, copy_crash_breadcrumbs_lockfree,
        record_crash_breadcrumb, reset_file_with_line,
    };

    assert!(!BUILD_GIT_SHA.is_empty());
    assert_eq!(exception_code_name(0xC000_0005), "ACCESS_VIOLATION");
    assert_eq!(exception_code_name(0x8000_0003), "BREAKPOINT_ASSERT");

    let dir = std::env::temp_dir().join(format!("americasm_diag_rot_{}", std::process::id()));
    let mp_logs = dir.join("data-mp").join("logs");
    let _ = std::fs::remove_dir_all(&dir);
    let log_path = mp_logs.join("americasm.log");

    assert!(reset_file_with_line(&log_path, "session-one-line"));
    assert!(reset_file_with_line(&log_path, "session-two-line"));

    let cur = std::fs::read_to_string(&log_path).expect("read current log");
    let prev = std::fs::read_to_string(mp_logs.join(DIAGNOSTIC_PREV_LOG_FILENAME))
        .expect("read rotated prev log");
    assert!(cur.contains("session-two-line"));
    assert!(prev.contains("session-one-line"));
    let _ = std::fs::remove_dir_all(&dir);

    record_crash_breadcrumb("bc_marker_alpha");
    record_crash_breadcrumb("bc_marker_beta");
    let mut buf = [0u8; 2048];
    let n = copy_crash_breadcrumbs_lockfree(&mut buf);
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.contains("bc_marker_alpha"));
    assert!(text.contains("bc_marker_beta"));
}

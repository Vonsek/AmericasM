//! Integration tests for F09 (Independent Instance Environments) and F10 (Instance-Specific
//! Shared Variables).

use std::collections::BTreeSet;
use std::sync::Arc;

use americasm_proto::instance_state::{
    CAP_INSTANCE_STATE, ClientInstanceEnvFence, ClientInstanceVarChange, ClientInstanceVarStore,
    InstanceEnvSyncFrame, InstanceVarClearFrame, InstanceVarDeltaBatch, InstanceVarSnapshotChunk,
    InstanceVarWriteRequest, MAX_INSTANCE_VAR_WIRE_PAYLOAD, both_peers_support_instance_state,
    canonical_weather_hash, peer_supports_instance_state, weather_name_hash,
};
use americasm_proto::{BagValue, Lmp3Capabilities, PlayerId, WorldEnvState};
use americasm_resources::CapabilitiesManifest;
use americasm_scripting::CapabilityPolicy;
use americasm_scripting::instance_world_api::{
    InstanceEnvOp, InstanceEnvOpQueue, InstanceVarOp, InstanceVarOpQueue, QueuedInstanceEnvOp,
    QueuedInstanceVarOp, validate_instance_var_value, validate_script_time,
    validate_script_time_scale, validate_script_transition_secs, validate_script_weather_name,
};
use americasm_server::instance_env::{
    EnvBroadcastTarget, InstanceEnvError, InstanceEnvManager, MAX_INSTANCE_ENVS,
};
use americasm_server::instance_state::{
    InstanceStateConfig, InstanceStateError, InstanceStateManager, InstanceVarChangeEvent,
    InstanceVarDelivery, InstanceVarOutbound, InstanceVarSource,
};

/// F09 Core: Two players at identical world coordinates in separate routing buckets experience
/// completely independent weather, time of day, and clock freeze/progression without interfering.
#[test]
fn f09_two_players_same_coords_different_instances_have_isolated_env() {
    let mut mgr = InstanceEnvManager::new();
    let sunny = canonical_weather_hash("EXTRASUNNY").unwrap();
    let thunder = canonical_weather_hash("THUNDER").unwrap();
    let foggy = canonical_weather_hash("FOGGY").unwrap();

    // Global world: sunny midday at 12:00, ticking normally.
    mgr.set_global_weather(sunny, 0.0);
    mgr.set_global_time(12, 0, 0);
    mgr.set_global_freeze_clock(false);

    // Instance 101: midnight thunderstorm, frozen clock.
    mgr.set_instance_weather(101, thunder, 0.0).unwrap();
    mgr.set_instance_time(101, 23, 45, 0).unwrap();
    mgr.set_instance_freeze_clock(101, true).unwrap();

    // Instance 202: foggy dawn at 05:10, ticking at 2x speed.
    mgr.set_instance_weather(202, foggy, 0.0).unwrap();
    mgr.set_instance_time(202, 5, 10, 0).unwrap();
    mgr.set_instance_freeze_clock(202, false).unwrap();
    mgr.set_instance_time_scale(202, 2.0).unwrap();

    let shared_pos = [-2309.5_f32, -718.0, 10.25];
    let p1 = (PlayerId(1), 101u32, shared_pos);
    let p2 = (PlayerId(2), 202u32, shared_pos);
    let p3 = (PlayerId(3), 0u32, shared_pos);
    assert_eq!(p1.2, p2.2);

    let (env1, gen1) = mgr.sync_for_join(p1.1);
    let (env2, gen2) = mgr.sync_for_join(p2.1);
    let (env3, gen3) = mgr.sync_for_join(p3.1);

    assert_ne!(gen1, gen2);
    assert_ne!(gen1, gen3);
    assert_eq!((env1.hour, env1.minute, env1.weather_hash, env1.freeze_clock), (23, 45, thunder, true));
    assert_eq!((env2.hour, env2.minute, env2.weather_hash, env2.freeze_clock), (5, 10, foggy, false));
    assert_eq!((env3.hour, env3.minute, env3.weather_hash, env3.freeze_clock), (12, 0, sunny, false));

    // Advance 2.0 real seconds:
    // - Global (bucket 0) advances +1 min -> 12:01
    // - Bucket 101 is frozen -> stays 23:45 (NOT included in broadcasts)
    // - Bucket 202 is 2x speed -> advances +2 min -> 05:12
    let players = [(p1.0, p1.1), (p2.0, p2.1), (p3.0, p3.1)];
    let mut broadcasts: Vec<EnvBroadcastTarget> = Vec::with_capacity(8);
    assert!(mgr.tick_and_plan_broadcasts(2.0, &players, &mut broadcasts));

    // Player 1 (frozen bucket 101) receives NO spurious tick broadcast.
    assert!(broadcasts.iter().all(|b| b.player_id != p1.0));
    let b2 = broadcasts.iter().find(|b| b.player_id == p2.0).expect("p2 updated");
    let b3 = broadcasts.iter().find(|b| b.player_id == p3.0).expect("p3 updated");
    assert_eq!((b2.env.hour, b2.env.minute, b2.env.weather_hash), (5, 12, foggy));
    assert_eq!((b3.env.hour, b3.env.minute, b3.env.weather_hash), (12, 1, sunny));

    // Verify p1's bucket is completely untouched.
    let env1_after = mgr.resolve_env(101);
    assert_eq!((env1_after.hour, env1_after.minute, env1_after.weather_hash), (23, 45, thunder));
}

/// F09 Late Join: A player joining mid-way through a smooth weather transition and independent
/// clock progression receives the exact live transition_pct and elapsed instance clock.
#[test]
fn f09_late_joiner_receives_exact_mid_transition_weather_and_clock() {
    let mut mgr = InstanceEnvManager::new();
    let clear = weather_name_hash("CLEAR");
    let rain = weather_name_hash("RAIN");

    mgr.set_global_weather(clear, 0.0);
    mgr.set_global_time(9, 0, 0);

    // Bucket 44 starts at 20:00 and transitions CLEAR -> RAIN over 20 seconds.
    mgr.set_instance_time(44, 20, 0, 0).unwrap();
    mgr.set_instance_weather(44, rain, 20.0).unwrap();

    // First player joins at t=0.
    let (early_env, early_gen) = mgr.sync_for_join(44);
    assert_eq!(early_env.weather_hash, clear);
    assert_eq!(early_env.next_weather_hash, rain);
    assert_eq!(early_env.transition_pct, 0.0);

    // Advance 8.0 real seconds (+4 in-game minutes, 40% weather transition).
    for _ in 0..80 {
        let _ = mgr.tick(0.1);
    }

    // Late joiner enters bucket 44 at t=8s.
    let (late_env, late_gen) = mgr.sync_for_join(44);
    assert_eq!(late_gen, early_gen);
    assert_eq!((late_env.hour, late_env.minute), (20, 4));
    assert_eq!(late_env.weather_hash, clear);
    assert_eq!(late_env.next_weather_hash, rain);
    assert!(
        (late_env.transition_pct - 0.4).abs() < 0.01,
        "expected ~0.4 transition_pct, got {}",
        late_env.transition_pct
    );

    // Finish remaining 12.0s: weather completes to solid RAIN with transition_pct == 0.0.
    for _ in 0..120 {
        let _ = mgr.tick(0.1);
    }
    let finished = mgr.resolve_env(44);
    assert_eq!(finished.weather_hash, rain);
    assert_eq!(finished.next_weather_hash, rain);
    assert_eq!(finished.transition_pct, 0.0);
    assert_eq!((finished.hour, finished.minute), (20, 10));

    // Global bucket 0 remained CLEAR the entire time and only ticked from 09:00 -> 09:10.
    let global = mgr.resolve_env(0);
    assert_eq!(global.weather_hash, clear);
    assert_eq!((global.hour, global.minute), (9, 10));
}

/// F09 Bucket Transitions & Restoration + Clean Reused Bucket Slate + Generation Fencing.
#[test]
fn f09_bucket_transition_restores_global_and_reused_bucket_starts_clean() {
    let mut mgr = InstanceEnvManager::new();
    let sunny = weather_name_hash("EXTRASUNNY");
    let thunder = weather_name_hash("THUNDER");
    let snow = weather_name_hash("SNOW");

    mgr.set_global_weather(sunny, 0.0);
    mgr.set_global_time(14, 30, 0);

    // Configure bucket 7 (heist interior: frozen 01:00 THUNDER) and bucket 8 (frozen 06:00 SNOW).
    mgr.set_instance_weather(7, thunder, 0.0).unwrap();
    mgr.set_instance_time(7, 1, 0, 0).unwrap();
    mgr.set_instance_freeze_clock(7, true).unwrap();

    mgr.set_instance_weather(8, snow, 0.0).unwrap();
    mgr.set_instance_time(8, 6, 0, 0).unwrap();
    mgr.set_instance_freeze_clock(8, true).unwrap();

    // Capable client tracks its generation fence.
    let mut client_fence = ClientInstanceEnvFence::new();
    let join_frame = mgr.sync_player_join(PlayerId(1), 0);
    assert!(client_fence.apply_fenced_frame(join_frame).is_some());

    // Move 0 -> 7 (entering stormy midnight instance).
    let plan_to_7 = mgr.on_player_moved_bucket(PlayerId(1), 0, 7, 10);
    assert!(plan_to_7.env_changed);
    assert!(!plan_to_7.from_bucket_cleaned);
    assert_eq!(plan_to_7.new_env.weather_hash, thunder);
    assert_eq!(plan_to_7.new_env.hour, 1);
    let bucket7_first_gen = plan_to_7.to_generation;
    let bucket7_first_frame = plan_to_7.to_sync_frame();
    assert!(client_fence.apply_fenced_frame(bucket7_first_frame.clone()).is_some());

    // Move 7 -> 8 (switching directly between two custom instances; player was the last one in 7).
    let plan_to_8 = mgr.on_player_moved_bucket(PlayerId(1), 7, 8, 0);
    assert!(plan_to_8.env_changed);
    assert!(plan_to_8.from_bucket_cleaned, "last occupant leaving bucket 7 must auto-clean it");
    assert!(!mgr.has_override(7));
    assert_eq!(plan_to_8.new_env.weather_hash, snow);
    assert_eq!(plan_to_8.new_env.hour, 6);
    assert!(client_fence.apply_fenced_frame(plan_to_8.to_sync_frame()).is_some());

    // Move 8 -> 0 (returning to global world restores global sunny 14:30!).
    let plan_to_0 = mgr.on_player_moved_bucket(PlayerId(1), 8, 0, 0);
    assert!(plan_to_0.env_changed);
    assert!(plan_to_0.from_bucket_cleaned);
    assert_eq!(plan_to_0.new_env.weather_hash, sunny);
    assert_eq!((plan_to_0.new_env.hour, plan_to_0.new_env.minute), (14, 30));
    assert!(!plan_to_0.new_env.freeze_clock);

    assert_eq!(
        client_fence.apply_fenced_frame(plan_to_0.to_sync_frame()),
        Some(&plan_to_0.new_env)
    );

    // Now REUSE bucket 7: must start completely clean (inheriting global sunny 14:30)
    // and get a strictly newer generation than bucket7_first_gen!
    let plan_reuse_7 = mgr.on_player_moved_bucket(PlayerId(1), 0, 7, 5);
    assert_eq!(plan_reuse_7.new_env, mgr.global_env().clone());
    assert!(!plan_reuse_7.env_changed);
    assert!(
        plan_reuse_7.to_generation > bucket7_first_gen,
        "reused bucket 7 must have strictly newer generation ({} > {})",
        plan_reuse_7.to_generation,
        bucket7_first_gen
    );

    // Wire-only transition into reused bucket 7 advances the client fence even when env_changed==false;
    // a stale delayed packet from bucket 7's FIRST generation must be rejected!
    assert!(client_fence.apply_fenced_frame(plan_reuse_7.to_sync_frame()).is_some());
    assert!(client_fence.apply_fenced_frame(bucket7_first_frame).is_none());
    assert_eq!(client_fence.effective_env().weather_hash, sunny);
}

/// F09 Wire-Only Transition & Stale Frame Fencing + O(1) Huge-dt Clock Safety.
#[test]
fn f09_wire_only_bucket_transitions_and_o1_extreme_dt_safety() {
    let mut mgr = InstanceEnvManager::new();
    let clear = weather_name_hash("CLEAR");
    let thunder = weather_name_hash("THUNDER");
    let rain = weather_name_hash("RAIN");
    mgr.set_global_weather(clear, 0.0);
    mgr.set_global_time(12, 0, 0);

    let pid = PlayerId(9);
    let mut fence = ClientInstanceEnvFence::new();

    // Helper simulating wire encode -> UDP transit -> decode -> apply (NO out-of-band enter_bucket!).
    let deliver = |fence: &mut ClientInstanceEnvFence, frame: &InstanceEnvSyncFrame| -> bool {
        let bytes = frame.encode();
        let decoded = InstanceEnvSyncFrame::decode(&bytes).expect("valid wire frame");
        fence.apply_fenced_frame(decoded).is_some()
    };

    // 1. Initial join in bucket 0.
    let f0 = mgr.sync_player_join(pid, 0);
    assert!(deliver(&mut fence, &f0));
    assert_eq!((fence.active_bucket(), fence.transition_epoch()), (0, 1));

    // 2. Move 0 -> 7 (custom THUNDER 02:00).
    mgr.set_instance_weather(7, thunder, 0.0).unwrap();
    mgr.set_instance_time(7, 2, 0, 0).unwrap();
    let move_0_7 = mgr.on_player_moved_bucket(pid, 0, 7, 1).to_sync_frame();
    assert!(deliver(&mut fence, &move_0_7));
    assert_eq!((fence.active_bucket(), fence.effective_env().weather_hash), (7, thunder));

    // Delayed tick frame from bucket 0 (epoch 1) is rejected on the wire.
    assert!(!deliver(&mut fence, &f0));

    // 3. Move 7 -> 0 (restores CLEAR 12:00 even though bucket 0 has lower generation).
    let move_7_0 = mgr.on_player_moved_bucket(pid, 7, 0, 0).to_sync_frame();
    assert!(deliver(&mut fence, &move_7_0));
    assert_eq!((fence.active_bucket(), fence.effective_env().weather_hash), (0, clear));

    // Delayed frame from departed bucket 7 is rejected.
    assert!(!deliver(&mut fence, &move_0_7));

    // 4. Move 0 -> reused bucket 7 (clean slate, env_changed == false, STILL advances epoch!).
    let move_0_7_reused = mgr.on_player_moved_bucket(pid, 0, 7, 1);
    assert!(!move_0_7_reused.env_changed);
    assert!(move_0_7_reused.to_generation > move_0_7.generation);
    assert!(deliver(&mut fence, &move_0_7_reused.to_sync_frame()));
    assert_eq!(fence.active_bucket(), 7);
    assert_eq!(fence.active_generation(), move_0_7_reused.to_generation);

    // Forged/stale frame carrying current epoch but OLD generation or wrong bucket is rejected.
    let stale_old_gen_same_epoch = InstanceEnvSyncFrame {
        routing_bucket: 7,
        generation: move_0_7.generation,
        transition_epoch: move_0_7_reused.transition_epoch,
        env: WorldEnvState {
            weather_hash: thunder,
            ..WorldEnvState::default()
        },
    };
    assert!(!deliver(&mut fence, &stale_old_gen_same_epoch));
    let wrong_bucket_same_epoch = InstanceEnvSyncFrame {
        routing_bucket: 99,
        generation: move_0_7_reused.to_generation,
        transition_epoch: move_0_7_reused.transition_epoch,
        env: WorldEnvState {
            weather_hash: rain,
            ..WorldEnvState::default()
        },
    };
    assert!(!deliver(&mut fence, &wrong_bucket_same_epoch));

    // Subsequent in-bucket tick update at same epoch & current generation is accepted.
    mgr.set_instance_weather(7, rain, 0.0).unwrap();
    let mut bcast = Vec::new();
    mgr.plan_bucket_broadcasts(7, &[(pid, 7)], &mut bcast);
    assert_eq!(bcast.len(), 1);
    assert!(deliver(&mut fence, &bcast[0].to_sync_frame()));
    assert_eq!(fence.effective_env().weather_hash, rain);

    // 5. Disconnect cleans player epoch and empty bucket 7.
    assert!(mgr.on_player_disconnected(pid, 7, 0));
    assert_eq!(mgr.player_transition_epoch(pid), 0);
    assert!(!mgr.has_override(7));

    // 6. Extreme dt_secs (1e30, f32::MAX) completes in O(1) without hanging or corrupting clock.
    let _ = mgr.tick(1e30_f32);
    let _ = mgr.tick(f32::MAX);
    let env_after = mgr.global_env();
    assert!(env_after.hour < 24 && env_after.minute < 60 && env_after.second < 60);
}

/// F09 Default Inheritance, Partial Override Clearing, and Pre-Join Grace vs Housekeeping Prune.
#[test]
fn f09_inheritance_clearing_and_pre_join_grace_housekeeping() {
    let mut mgr = InstanceEnvManager::new();
    mgr.set_pre_join_grace_secs(30.0);
    let clear = weather_name_hash("CLEAR");
    let overcast = weather_name_hash("OVERCAST");

    mgr.set_global_weather(clear, 0.0);
    mgr.set_global_time(15, 0, 0);

    // Script pre-configures bucket 55 before moving a player in.
    mgr.set_instance_weather(55, overcast, 0.0).unwrap();
    let inspect = mgr.inspect_instance(55);
    assert!(!inspect.inherits_weather);
    assert!(inspect.inherits_time);
    assert!(inspect.inherits_freeze_clock);

    // Housekeeping after 10s (within 30s grace) must NOT prematurely wipe pre-configured bucket 55.
    let live = BTreeSet::from([0u32]);
    assert_eq!(mgr.prune_empty_buckets(&live, 10.0), 0);
    assert!(mgr.has_override(55));

    // Housekeeping after another 25s (total 35s >= 30s grace) prunes the never-occupied bucket 55.
    assert_eq!(mgr.prune_empty_buckets(&live, 25.0), 1);
    assert!(!mgr.has_override(55));
    assert_eq!(mgr.resolve_env(55).weather_hash, clear);

    // Explicit clear of weather override restores inheritance cleanly.
    mgr.set_instance_weather(66, overcast, 0.0).unwrap();
    mgr.set_instance_time(66, 3, 15, 0).unwrap();
    let after_clear_weather = mgr.clear_instance_weather(66);
    assert_eq!(after_clear_weather.weather_hash, clear);
    assert_eq!((after_clear_weather.hour, after_clear_weather.minute), (3, 15));
    assert!(mgr.has_override(66));

    // Clearing time too leaves zero overrides and automatically removes the empty entry.
    let after_clear_time = mgr.clear_instance_time(66);
    assert_eq!((after_clear_time.hour, after_clear_time.minute), (15, 0));
    assert!(!mgr.has_override(66));
}

/// F09 Scripting API Queue: end-to-end validation, capability enforcement, and server application.
#[test]
fn f09_script_api_queue_and_server_execution() {
    let mut queue = InstanceEnvOpQueue::new();
    let policy = CapabilityPolicy::default();
    let res: Arc<str> = Arc::from("race_instances");
    let caps = CapabilitiesManifest {
        routing_buckets: true,
        ..Default::default()
    };

    let rain = validate_script_weather_name("rain").unwrap();
    let tr = validate_script_transition_secs(12.0).unwrap();
    let (h, m, s) = validate_script_time(21, 15, 30).unwrap();
    let scale = validate_script_time_scale(3.0).unwrap();

    queue
        .push_checked(
            &policy,
            &res,
            2,
            &caps,
            InstanceEnvOp::SetWeather {
                bucket: 90,
                weather_hash: rain,
                transition_secs: tr,
            },
        )
        .unwrap();
    queue
        .push_checked(
            &policy,
            &res,
            2,
            &caps,
            InstanceEnvOp::SetTime {
                bucket: 90,
                hour: h,
                minute: m,
                second: s,
            },
        )
        .unwrap();
    queue
        .push_checked(
            &policy,
            &res,
            2,
            &caps,
            InstanceEnvOp::SetTimeScale { bucket: 90, scale },
        )
        .unwrap();

    let mut mgr = InstanceEnvManager::new();
    let mut drained: Vec<QueuedInstanceEnvOp> = Vec::with_capacity(16);
    queue.drain_into(&mut drained);
    assert_eq!(drained.len(), 3);

    for item in &drained {
        let applied = mgr.apply_script_op(&item.op).unwrap();
        assert!(applied.is_some());
    }

    let insp = mgr.inspect_instance(90);
    assert_eq!(insp.effective_env.next_weather_hash, rain);
    assert_eq!((insp.effective_env.hour, insp.effective_env.minute, insp.effective_env.second), (21, 15, 30));
    assert!((insp.time_scale - 3.0).abs() < 1e-6);
    assert!(insp.has_active_transition);

    // Explicit DestroyInstance via script clears everything cleanly.
    let res_destroy = mgr
        .apply_script_op(&InstanceEnvOp::DestroyInstance { bucket: 90 })
        .unwrap();
    assert!(res_destroy.is_some());
    assert!(!mgr.has_override(90));
    assert_eq!(mgr.bucket_generation(90), 0);
}

/// P10: `SetInstancePopulation` / FiveM `SetRoutingBucketPopulationEnabled` empties one bucket's
/// streets, leaves the others alone, and hands the bucket back to the server's values.
#[test]
fn p10_bucket_population_off_and_back_on() {
    use americasm_script_lua::population_override;
    let mut mgr = InstanceEnvManager::new();
    let op = |bucket, enabled, density| {
        let (controls, density) = population_override(enabled, density);
        InstanceEnvOp::SetPopulation {
            bucket,
            server_controls_population: controls,
            population_density: density,
        }
    };

    mgr.apply_script_op(&op(7, false, None)).unwrap();
    let env = mgr.resolve_env(7);
    assert!(env.server_controls_population);
    assert_eq!(env.population_density, 0.0);
    // Another bucket keeps the server's own population.
    assert!(!mgr.resolve_env(0).server_controls_population);

    mgr.apply_script_op(&op(7, true, Some(0.4))).unwrap();
    let env = mgr.resolve_env(7);
    assert!(env.server_controls_population);
    assert!((env.population_density - 0.4).abs() < 1e-6);

    // On with no density: the override goes, and the bucket inherits the server again.
    mgr.apply_script_op(&op(7, true, None)).unwrap();
    assert!(!mgr.resolve_env(7).server_controls_population);
    assert!(!mgr.has_override(7));
}

/// F09 Bounds, Legacy Peer Compatibility, and Zero Steady-State Allocations.
#[test]
fn f09_capacity_bounds_legacy_compat_and_steady_state_zero_realloc() {
    let mut mgr = InstanceEnvManager::new();
    let rain = weather_name_hash("RAIN");

    // Fill override table to exact MAX_INSTANCE_ENVS cap.
    for b in 1..=(MAX_INSTANCE_ENVS as u32) {
        mgr.set_instance_weather(b, rain, 0.0).unwrap();
    }
    assert_eq!(mgr.override_count(), MAX_INSTANCE_ENVS);

    // New bucket beyond cap fails cleanly without mutating state.
    assert_eq!(
        mgr.set_instance_weather(MAX_INSTANCE_ENVS as u32 + 99, rain, 0.0),
        Err(InstanceEnvError::CapacityFull {
            limit: MAX_INSTANCE_ENVS
        })
    );
    // Updating an existing overridden bucket still succeeds!
    assert!(mgr.set_instance_time(1, 8, 0, 0).is_ok());

    // Steady-state tick + broadcast planning with pre-sized buffers does not reallocate.
    let players: Vec<(PlayerId, u32)> = (1..=32).map(|i| (PlayerId(i), u32::from(i))).collect();
    let mut out = Vec::with_capacity(64);
    // Warm up one tick.
    assert!(mgr.tick_and_plan_broadcasts(2.0, &players, &mut out));
    let cap_before = out.capacity();
    let ptr_before = out.as_ptr();
    for _ in 0..100 {
        assert!(mgr.tick_and_plan_broadcasts(2.0, &players, &mut out));
    }
    assert_eq!(out.capacity(), cap_before);
    assert_eq!(out.as_ptr(), ptr_before);

    // Wire compatibility: legacy peer receives standard WorldEnvState, never gated NetEvent.
    let legacy_caps = Lmp3Capabilities::NONE;
    let modern_caps = Lmp3Capabilities::IMPLEMENTED | CAP_INSTANCE_STATE;
    assert!(!peer_supports_instance_state(legacy_caps));
    assert!(peer_supports_instance_state(modern_caps));
    assert!(!both_peers_support_instance_state(legacy_caps, modern_caps));
    assert!(both_peers_support_instance_state(modern_caps, modern_caps));

    // Legacy client fence fallback accepts plain WorldEnvState cleanly.
    let mut legacy_fence = ClientInstanceEnvFence::new();
    let env = WorldEnvState {
        hour: 4,
        minute: 20,
        weather_hash: rain,
        next_weather_hash: rain,
        ..WorldEnvState::default()
    };
    assert_eq!(legacy_fence.apply_legacy_env(env.clone()), &env);
}

// ============================================================================
// F10: Instance-Specific Shared Variables
// ============================================================================

fn deliver_wire_snapshot(
    client: &mut ClientInstanceVarStore,
    chunks: &[InstanceVarSnapshotChunk],
    changes: &mut Vec<ClientInstanceVarChange>,
) -> usize {
    let mut accepted = 0usize;
    for chunk in chunks {
        let bytes = chunk.encode().expect("snapshot chunk must fit wire MTU");
        assert!(bytes.len() <= MAX_INSTANCE_VAR_WIRE_PAYLOAD);
        let decoded = InstanceVarSnapshotChunk::decode(&bytes).expect("valid snapshot decode");
        if client.apply_snapshot_chunk(decoded, changes) {
            accepted += 1;
        }
    }
    accepted
}

fn deliver_wire_outbound(
    client: &mut ClientInstanceVarStore,
    payload: &InstanceVarOutbound,
    changes: &mut Vec<ClientInstanceVarChange>,
) -> bool {
    match payload {
        InstanceVarOutbound::Delta(batch) => {
            let bytes = batch.encode().expect("delta batch must fit wire MTU");
            assert!(bytes.len() <= MAX_INSTANCE_VAR_WIRE_PAYLOAD);
            let decoded = InstanceVarDeltaBatch::decode(&bytes).expect("valid delta decode");
            client.apply_delta_batch(decoded, changes)
        }
        InstanceVarOutbound::Clear(clear) => {
            let bytes = clear.encode();
            let decoded = InstanceVarClearFrame::decode(&bytes).expect("valid clear decode");
            client.apply_clear(decoded, changes)
        }
    }
}

/// F10 Core: Identical variable names in separate instances hold independent values, replicate
/// strictly within their routing bucket, and never leak to other buckets or legacy LMP2 peers.
#[test]
fn f10_identical_variable_names_in_separate_instances_isolated_replication() {
    let mut mgr = InstanceStateManager::default();
    let modern = Lmp3Capabilities::IMPLEMENTED | CAP_INSTANCE_STATE;
    let legacy = Lmp3Capabilities::NONE;

    let mut c10 = ClientInstanceVarStore::new();
    let mut c20 = ClientInstanceVarStore::new();
    let mut c0 = ClientInstanceVarStore::new();
    let mut snaps = Vec::new();
    let mut changes = Vec::new();

    // Join 3 capable clients in buckets 10, 20, 0 + 1 legacy client in bucket 10.
    mgr.on_player_join(PlayerId(1), 10, modern, &mut snaps);
    assert_eq!(deliver_wire_snapshot(&mut c10, &snaps, &mut changes), 1);

    mgr.on_player_join(PlayerId(2), 20, modern, &mut snaps);
    assert_eq!(deliver_wire_snapshot(&mut c20, &snaps, &mut changes), 1);

    mgr.on_player_join(PlayerId(3), 0, modern, &mut snaps);
    assert_eq!(deliver_wire_snapshot(&mut c0, &snaps, &mut changes), 1);

    // Legacy peer receives ZERO F10 snapshot chunks (wire-compatible isolation).
    mgr.on_player_join(PlayerId(4), 10, legacy, &mut snaps);
    assert!(snaps.is_empty());

    // Write identical variable names with completely different values in buckets 10, 20, and 0.
    mgr.set_server_var(10, "mission_stage", BagValue::Str("stealth".into()), 100)
        .unwrap();
    mgr.set_server_var(10, "loot_value", BagValue::Int(250_000), 100)
        .unwrap();
    mgr.set_server_var(20, "mission_stage", BagValue::Str("escape".into()), 100)
        .unwrap();
    mgr.set_server_var(20, "loot_value", BagValue::Int(900_000), 100)
        .unwrap();
    mgr.set_server_var(0, "mission_stage", BagValue::Str("freeroam".into()), 100)
        .unwrap();

    // Flush bucket-scoped deltas.
    let players = [
        (PlayerId(1), 10u32, modern),
        (PlayerId(2), 20u32, modern),
        (PlayerId(3), 0u32, modern),
        (PlayerId(4), 10u32, legacy),
    ];
    let mut deliveries: Vec<InstanceVarDelivery> = Vec::new();
    mgr.flush_pending_deltas(&players, &mut deliveries);

    // Legacy peer PlayerId(4) receives ZERO deliveries.
    assert!(deliveries.iter().all(|d| d.player_id != PlayerId(4)));
    assert_eq!(deliveries.len(), 3);

    changes.clear();
    for d in &deliveries {
        let target = match d.player_id {
            PlayerId(1) => &mut c10,
            PlayerId(2) => &mut c20,
            PlayerId(3) => &mut c0,
            other => panic!("unexpected recipient {other:?}"),
        };
        assert!(deliver_wire_outbound(target, &d.payload, &mut changes));
    }

    assert_eq!(c10.get("mission_stage"), Some(&BagValue::Str("stealth".into())));
    assert_eq!(c10.get("loot_value"), Some(&BagValue::Int(250_000)));
    assert_eq!(c20.get("mission_stage"), Some(&BagValue::Str("escape".into())));
    assert_eq!(c20.get("loot_value"), Some(&BagValue::Int(900_000)));
    assert_eq!(c0.get("mission_stage"), Some(&BagValue::Str("freeroam".into())));
    assert_eq!(c0.get("loot_value"), None);
}

/// F10 Bucket Transfer Fencing: In-flight client writes AND in-flight server deltas sent before
/// a bucket transfer are strictly rejected after the player moves to another bucket.
#[test]
fn f10_inflight_updates_during_bucket_transfer_rejected_both_directions() {
    let mut mgr = InstanceStateManager::default();
    mgr.allow_client_writable_key("ready");
    let modern = Lmp3Capabilities::IMPLEMENTED | CAP_INSTANCE_STATE;

    mgr.set_server_var(10, "phase", BagValue::Str("lobby_10".into()), 100)
        .unwrap();
    mgr.set_server_var(20, "phase", BagValue::Str("arena_20".into()), 100)
        .unwrap();

    let mut client = ClientInstanceVarStore::new();
    let mut snaps = Vec::new();
    let mut changes = Vec::new();

    // Player 1 joins bucket 10.
    mgr.on_player_join(PlayerId(1), 10, modern, &mut snaps);
    assert_eq!(deliver_wire_snapshot(&mut client, &snaps, &mut changes), 1);
    assert_eq!(client.get("phase"), Some(&BagValue::Str("lobby_10".into())));

    // While in bucket 10, client encodes an allowlisted write request (still in flight).
    let inflight_client_req = client
        .build_write_request("ready", BagValue::Bool(true))
        .expect("fenced client can build write request");
    let inflight_req_bytes = inflight_client_req.encode().expect("valid write wire");

    // Simultaneously, server produces a bucket-10 delta for Player 1 (still in flight).
    mgr.set_server_var(10, "phase", BagValue::Str("stale_10_update".into()), 200)
        .unwrap();
    let mut stale_deliveries = Vec::new();
    mgr.flush_pending_deltas(&[(PlayerId(1), 10, modern)], &mut stale_deliveries);
    assert_eq!(stale_deliveries.len(), 1);

    // BEFORE either packet arrives, Player 1 transfers 10 -> 20 (another player remains in 10).
    let (_gen20, epoch2, cleaned10) =
        mgr.on_player_moved_bucket(PlayerId(1), 10, 20, 1, modern, &mut snaps);
    assert!(!cleaned10);
    assert_eq!(epoch2, 2);

    // 1. Server receives the delayed in-flight client write from bucket 10 -> REJECTED!
    let decoded_req = InstanceVarWriteRequest::decode(&inflight_req_bytes).unwrap();
    assert!(matches!(
        mgr.handle_client_write(PlayerId(1), &decoded_req, 250),
        Err(InstanceStateError::StaleFence {
            expected_bucket: 20,
            got_bucket: 10,
            ..
        })
    ));
    assert_eq!(mgr.get(10, "ready"), None);
    assert_eq!(mgr.get(20, "ready"), None);

    // 2. Client receives the bucket-20 transition snapshot -> clears bucket 10 & loads bucket 20.
    changes.clear();
    assert_eq!(deliver_wire_snapshot(&mut client, &snaps, &mut changes), 1);
    assert_eq!(client.active_bucket(), 20);
    assert_eq!(client.get("phase"), Some(&BagValue::Str("arena_20".into())));

    // 3. Delayed server->client delta from bucket 10 arrives AFTER transition -> REJECTED!
    changes.clear();
    assert!(!deliver_wire_outbound(
        &mut client,
        &stale_deliveries[0].payload,
        &mut changes
    ));
    assert!(changes.is_empty());
    assert_eq!(client.get("phase"), Some(&BagValue::Str("arena_20".into())));

    // 4. Client now writes "ready" bound to bucket 20's new generation & epoch -> ACCEPTED!
    let fresh_req = client
        .build_write_request("ready", BagValue::Bool(true))
        .unwrap();
    assert!(mgr.handle_client_write(PlayerId(1), &fresh_req, 300).is_ok());
    assert_eq!(mgr.get(20, "ready"), Some(&BagValue::Bool(true)));
    assert_eq!(mgr.get(10, "ready"), None);

    // 5. Return 20 -> 0 (lower-generation empty global bucket): clears bucket 20 cleanly!
    let (_gen0, epoch3, cleaned20) =
        mgr.on_player_moved_bucket(PlayerId(1), 20, 0, 0, modern, &mut snaps);
    assert!(cleaned20);
    assert_eq!(epoch3, 3);
    // Regression (#87 BLOCKING-1): leaving an emptied bucket retires its generation to 0 and
    // queues zero spurious `Clear` frames even if a new player immediately re-enters bucket 20.
    assert_eq!(mgr.bucket_generation(20), 0);
    let mut reuse_snaps = Vec::new();
    mgr.on_player_join(PlayerId(2), 20, modern, &mut reuse_snaps);
    assert!(mgr.bucket_generation(20) > 0);
    let mut post_move_deliveries = Vec::new();
    mgr.flush_pending_deltas(&[(PlayerId(2), 20, modern)], &mut post_move_deliveries);
    assert!(
        post_move_deliveries.is_empty(),
        "must not emit spurious Clear frame to a newly arrived player in a cleaned bucket"
    );

    assert_eq!(deliver_wire_snapshot(&mut client, &snaps, &mut changes), 1);
    assert_eq!(client.active_bucket(), 0);
    assert!(client.is_empty());
}

/// F10 Clean Reuse & Occupied Destruction: Reused instance numbers start completely empty with
/// a strictly greater generation, fencing stale packets from the prior lifetime; destroying an
/// occupied bucket bumps generation and wipes remaining occupants' clients immediately.
#[test]
fn f10_reused_instance_starts_clean_and_occupied_destroy_wipes_clients() {
    let mut mgr = InstanceStateManager::default();
    mgr.allow_client_writable_key("note");
    let modern = Lmp3Capabilities::IMPLEMENTED | CAP_INSTANCE_STATE;

    let mut c_old = ClientInstanceVarStore::new();
    let mut snaps = Vec::new();
    let mut changes = Vec::new();

    // First lifetime of bucket 77.
    mgr.set_server_var(77, "vault_open", BagValue::Bool(true), 100)
        .unwrap();
    mgr.set_server_var(77, "pin", BagValue::Str("9482".into()), 100)
        .unwrap();
    let epoch_old = mgr.on_player_join(PlayerId(1), 77, modern, &mut snaps);
    let gen_first = mgr.bucket_generation(77);
    assert_eq!(deliver_wire_snapshot(&mut c_old, &snaps, &mut changes), 1);
    assert_eq!(c_old.get("pin"), Some(&BagValue::Str("9482".into())));

    // Capture a stale delta & client write request from bucket 77's first lifetime.
    let stale_client_write = c_old
        .build_write_request("note", BagValue::Str("old_gen".into()))
        .unwrap();
    let mut first_gen_deltas = Vec::new();
    mgr.flush_pending_deltas(&[(PlayerId(1), 77, modern)], &mut first_gen_deltas);
    assert_eq!(first_gen_deltas.len(), 1);

    // Explicit destroy while Player 1 is STILL in bucket 77 -> bumps gen & sends Clear frame!
    assert!(mgr.destroy_instance(77));
    let gen_after_occupied_destroy = mgr.bucket_generation(77);
    assert!(gen_after_occupied_destroy > gen_first);
    assert_eq!(mgr.bucket_key_count(77), 0);

    let mut clear_deliveries = Vec::new();
    mgr.flush_pending_deltas(&[(PlayerId(1), 77, modern)], &mut clear_deliveries);
    assert_eq!(clear_deliveries.len(), 1);
    assert!(matches!(
        clear_deliveries[0].payload,
        InstanceVarOutbound::Clear(_)
    ));
    changes.clear();
    assert!(deliver_wire_outbound(
        &mut c_old,
        &clear_deliveries[0].payload,
        &mut changes
    ));
    assert!(c_old.is_empty());
    assert_eq!(c_old.active_generation(), gen_after_occupied_destroy);

    // Player 1 disconnects (bucket 77 now empty and retired).
    assert!(mgr.on_player_disconnected(PlayerId(1), 77, 0));
    assert_eq!(mgr.bucket_generation(77), 0);

    // New Player 2 REUSES bucket 77 -> starts 100% clean with strictly newer generation!
    let mut c_new = ClientInstanceVarStore::new();
    let epoch_new = mgr.on_player_join(PlayerId(2), 77, modern, &mut snaps);
    let gen_reused = mgr.bucket_generation(77);
    assert!(gen_reused > gen_after_occupied_destroy);
    assert_eq!(deliver_wire_snapshot(&mut c_new, &snaps, &mut changes), 1);
    assert!(c_new.is_empty());
    assert_eq!(mgr.get(77, "vault_open"), None);
    assert_eq!(mgr.get(77, "pin"), None);

    // Stale client write carrying first generation fails fence on reused bucket 77.
    let forged_old_gen_write = InstanceVarWriteRequest {
        routing_bucket: 77,
        generation: gen_first,
        transition_epoch: epoch_new,
        key: "note".into(),
        value: BagValue::Str("injected".into()),
    };
    assert!(matches!(
        mgr.handle_client_write(PlayerId(2), &forged_old_gen_write, 500),
        Err(InstanceStateError::StaleFence { .. })
    ));
    assert!(matches!(
        mgr.handle_client_write(PlayerId(1), &stale_client_write, 500),
        Err(InstanceStateError::UnknownPlayer { .. })
    ));
    assert!(matches!(
        mgr.handle_client_write(PlayerId(2), &stale_client_write, 500),
        Err(InstanceStateError::StaleFence { .. })
    ));
    let _ = epoch_old;

    // Stale delayed wire delta from bucket 77's first generation is rejected by c_new!
    changes.clear();
    assert!(!deliver_wire_outbound(
        &mut c_new,
        &first_gen_deltas[0].payload,
        &mut changes
    ));
    assert!(c_new.is_empty());
}

/// F10 Late Join Chunked Snapshot, Change Handlers, Clear Revision Floor, and Script Queue.
#[test]
fn f10_late_join_chunked_snapshot_change_handlers_and_script_api() {
    let mut mgr = InstanceStateManager::default();
    let modern = Lmp3Capabilities::IMPLEMENTED | CAP_INSTANCE_STATE;

    // Register filtered server change handlers.
    let res: Arc<str> = Arc::from("heist_script");
    let h_all_33 = mgr.add_change_handler(Arc::clone(&res), None, Some(33)).unwrap();
    let h_key_0 = mgr
        .add_change_handler(Arc::clone(&res), Some("k_00".into()), None)
        .unwrap();
    let h_other_bucket = mgr
        .add_change_handler(Arc::from("other_res"), None, Some(99))
        .unwrap();

    // Populate bucket 33 with 40 entries (~100B each -> forces multiple MTU-safe chunks).
    for i in 0..40usize {
        mgr.set_server_var(
            33,
            format!("k_{i:02}"),
            BagValue::Str(format!("payload_{i:02}_{}", "v".repeat(64))),
            1000 + (i as u64) * 20,
        )
        .unwrap();
    }

    // Verify change handlers matched exactly right.
    let mut events: Vec<InstanceVarChangeEvent> = Vec::new();
    mgr.drain_change_events(&mut events);
    assert_eq!(events.len(), 40);
    assert_eq!(events[0].matched_handler_ids, vec![h_all_33, h_key_0]);
    assert_eq!(events[1].matched_handler_ids, vec![h_all_33]);
    assert!(events.iter().all(|e| !e.matched_handler_ids.contains(&h_other_bucket)));
    assert!(events.iter().all(|e| e.source == InstanceVarSource::Server));

    // Late joiner enters bucket 33 and receives multi-chunk snapshot over wire codec.
    let mut snaps = Vec::new();
    mgr.on_player_join(PlayerId(10), 33, modern, &mut snaps);
    assert!(snaps.len() >= 2, "40 large entries must split across >= 2 MTU-safe chunks");
    for (idx, chunk) in snaps.iter().enumerate() {
        assert_eq!(chunk.chunk_index, idx as u16);
        assert_eq!(chunk.total_chunks, snaps.len() as u16);
    }

    let mut late_client = ClientInstanceVarStore::new();
    let mut client_changes = Vec::new();
    assert_eq!(
        deliver_wire_snapshot(&mut late_client, &snaps, &mut client_changes),
        snaps.len()
    );
    assert_eq!(late_client.len(), 40);
    assert_eq!(client_changes.len(), 40);
    assert_eq!(
        late_client.get("k_39"),
        Some(&BagValue::Str(format!("payload_39_{}", "v".repeat(64))))
    );

    // Execute script ops via capability-checked InstanceVarOpQueue (remove + clear).
    let mut op_q = InstanceVarOpQueue::new();
    let policy = CapabilityPolicy::default();
    let caps = CapabilitiesManifest {
        routing_buckets: true,
        ..Default::default()
    };
    op_q.push_checked(
        &policy,
        &res,
        2,
        &caps,
        InstanceVarOp::Remove {
            bucket: 33,
            key: "k_00".into(),
        },
    )
    .unwrap();
    op_q.push_checked(
        &policy,
        &res,
        2,
        &caps,
        InstanceVarOp::ClearBucket { bucket: 33 },
    )
    .unwrap();

    let mut drained: Vec<QueuedInstanceVarOp> = Vec::new();
    op_q.drain_into(&mut drained);
    for qop in &drained {
        assert!(mgr.apply_script_op(&qop.op, 5000).unwrap());
    }
    assert_eq!(mgr.bucket_key_count(33), 0);

    // Flush Clear frame to late_client and confirm all 40 keys wipe cleanly.
    let mut deliveries = Vec::new();
    mgr.flush_pending_deltas(&[(PlayerId(10), 33, modern)], &mut deliveries);
    assert_eq!(deliveries.len(), 1);
    assert!(deliver_wire_outbound(
        &mut late_client,
        &deliveries[0].payload,
        &mut client_changes
    ));
    assert!(late_client.is_empty());

    // Stopping resource removes only its handlers.
    assert_eq!(mgr.remove_resource_handlers("heist_script"), 2);
}

/// F10 Configurable Payload Size, Per-Bucket & Per-Client Rate Limits, Pre-Join Grace, and
/// Zero Steady-State Flush Allocations.
#[test]
fn f10_configurable_size_rate_limits_grace_and_zero_idle_alloc() {
    let cfg = InstanceStateConfig {
        max_buckets: 8,
        max_keys_per_bucket: 3,
        max_total_entries: 16,
        max_key_len: 16,
        max_value_bytes: 16,
        bucket_writes_per_sec: 2.0,
        bucket_write_burst: 3.0,
        client_writes_per_sec: 1.0,
        client_write_burst: 1.0,
        pre_join_grace_secs: 20.0,
        ..InstanceStateConfig::default()
    };
    let mut mgr = InstanceStateManager::new(cfg);

    // Key length & payload size & NaN limits enforced.
    assert!(matches!(
        mgr.set_server_var(5, "k".repeat(17), BagValue::Int(1), 100),
        Err(InstanceStateError::InvalidKey { limit: 16 })
    ));
    assert!(matches!(
        mgr.set_server_var(5, "ok", BagValue::Bytes(vec![0; 17]), 100),
        Err(InstanceStateError::ValueTooLarge {
            got_bytes: 17,
            limit_bytes: 16
        })
    ));
    assert!(matches!(
        mgr.set_server_var(5, "ok", BagValue::Float(f64::INFINITY), 100),
        Err(InstanceStateError::NonFiniteFloat)
    ));

    // Per-bucket burst = 3 writes at t=100; 4th write at t=100 is rate-limited!
    assert!(mgr.set_server_var(5, "a", BagValue::Int(1), 100).is_ok());
    assert!(mgr.set_server_var(5, "b", BagValue::Int(2), 100).is_ok());
    assert!(mgr.set_server_var(5, "c", BagValue::Int(3), 100).is_ok());
    // Per-bucket key cap = 3 blocks a 4th distinct key.
    assert!(matches!(
        mgr.set_server_var(5, "d", BagValue::Int(4), 100),
        Err(InstanceStateError::BucketKeyLimitExceeded { bucket: 5, limit: 3 })
    ));
    // Updating existing key "a" at same timestamp hits bucket rate limit (burst exhausted).
    assert!(matches!(
        mgr.set_server_var(5, "a", BagValue::Int(99), 100),
        Err(InstanceStateError::RateLimited { scope: "bucket" })
    ));
    // Regression (#87): backwards clock timestamp must never rewind `last_ms` to grant free refill!
    assert!(matches!(
        mgr.set_server_var(5, "a", BagValue::Int(98), 50),
        Err(InstanceStateError::RateLimited { scope: "bucket" })
    ));
    assert!(matches!(
        mgr.set_server_var(5, "a", BagValue::Int(97), 100),
        Err(InstanceStateError::RateLimited { scope: "bucket" })
    ));
    // Regression (#87): script validator enforces MAX_BAG_STR_LEN (256 B) even when max_bytes=512.
    assert!(validate_instance_var_value(&BagValue::Str("s".repeat(257)), 512).is_err());
    assert!(validate_instance_var_value(&BagValue::Bytes(vec![0; 512]), 512).is_ok());

    // After 500ms at 2.0 writes/sec (+1.0 token), updating "a" succeeds!
    assert!(mgr.set_server_var(5, "a", BagValue::Int(99), 600).is_ok());
    // Unchanged no-op write does NOT consume tokens or return a delta!
    assert_eq!(
        mgr.set_server_var(5, "a", BagValue::Int(99), 600).unwrap(),
        None
    );

    // Pre-join grace protects script-populated bucket 5 for 20s, then prunes cleanly.
    let live = BTreeSet::from([0u32]);
    assert_eq!(mgr.prune_empty_buckets(&live, 10.0), 0);
    assert_eq!(mgr.bucket_key_count(5), 3);
    assert_eq!(mgr.prune_empty_buckets(&live, 15.0), 1);
    assert_eq!(mgr.bucket_key_count(5), 0);
    assert_eq!(mgr.total_entries(), 0);

    // Idle flush performs zero reallocations on pre-allocated output vector.
    let mut out: Vec<InstanceVarDelivery> = Vec::with_capacity(16);
    let ptr_before = out.as_ptr();
    let cap_before = out.capacity();
    let players = [(PlayerId(1), 0u32, CAP_INSTANCE_STATE)];
    for _ in 0..100 {
        mgr.flush_pending_deltas(&players, &mut out);
        assert!(out.is_empty());
    }
    assert_eq!(out.as_ptr(), ptr_before);
    assert_eq!(out.capacity(), cap_before);
}

#[test]
fn m2_lmp3_01_replayed_lmp3_hello_never_resets_rate_limiter_or_floods_snapshots() {
    use americasm_server::Lmp3HelloGuard;

    let mut cfg = InstanceStateConfig {
        client_writes_per_sec: 1.0,
        client_write_burst: 1.0,
        ..Default::default()
    };
    cfg.client_writable_keys.insert("ready".to_owned());

    let mut state_mgr = InstanceStateManager::new(cfg);
    let mut env_mgr = InstanceEnvManager::new();
    let mut guard = Lmp3HelloGuard::new();

    state_mgr
        .set_server_var(15, "stage", BagValue::Str("briefing".to_owned()), 100)
        .unwrap();
    env_mgr
        .set_instance_weather(15, weather_name_hash("RAIN"), 0.0)
        .unwrap();

    let mut snaps = Vec::new();
    // 1. Welcome registers player with `Lmp3Capabilities::NONE`.
    let _welcome_epoch = state_mgr.on_player_join(PlayerId(7), 15, Lmp3Capabilities::NONE, &mut snaps);
    assert!(snaps.is_empty());
    assert!(!state_mgr.has_completed_lmp3_hello(PlayerId(7)));

    // 2. First `EVENT_LMP3_HELLO` succeeds once across guard, F09, and F10!
    assert!(guard.try_accept_once(PlayerId(7)));
    let env_frame = env_mgr
        .on_lmp3_hello(PlayerId(7), 15, CAP_INSTANCE_STATE)
        .expect("first F09 lmp3 hello emits sync frame");
    assert_eq!(env_frame.routing_bucket, 15);
    let hello_epoch = state_mgr
        .on_lmp3_hello(PlayerId(7), 15, CAP_INSTANCE_STATE, &mut snaps)
        .expect("first F10 lmp3 hello emits snapshot");
    assert_eq!(snaps.len(), 1);
    assert!(state_mgr.has_completed_lmp3_hello(PlayerId(7)));

    // 3. Drain the player's F10 TokenRateLimiter (burst = 1.0).
    let gen15 = state_mgr.bucket_generation(15);
    let req1 = InstanceVarWriteRequest {
        routing_bucket: 15,
        generation: gen15,
        transition_epoch: hello_epoch,
        key: "ready".to_owned(),
        value: BagValue::Bool(true),
    };
    assert!(state_mgr.handle_client_write(PlayerId(7), &req1, 500).is_ok());

    let req2 = InstanceVarWriteRequest {
        value: BagValue::Bool(false),
        ..req1.clone()
    };
    assert!(matches!(
        state_mgr.handle_client_write(PlayerId(7), &req2, 510),
        Err(InstanceStateError::RateLimited { scope: "client" })
    ));

    // 4. Malicious client replays `EVENT_LMP3_HELLO` trying to reset TokenRateLimiter and flood snapshots!
    assert!(!guard.try_accept_once(PlayerId(7)));
    assert!(env_mgr.on_lmp3_hello(PlayerId(7), 15, CAP_INSTANCE_STATE).is_none());
    assert!(state_mgr
        .on_lmp3_hello(PlayerId(7), 15, CAP_INSTANCE_STATE, &mut snaps)
        .is_none());
    assert!(snaps.is_empty(), "replay MUST emit zero snapshot chunks");

    // Even direct duplicate `on_player_join` MUST NOT reset an active player's rate limiter!
    let _ = state_mgr.on_player_join(PlayerId(7), 15, CAP_INSTANCE_STATE, &mut snaps);
    let req3 = InstanceVarWriteRequest {
        transition_epoch: state_mgr.player_transition_epoch(PlayerId(7)),
        ..req2
    };
    assert!(
        matches!(
            state_mgr.handle_client_write(PlayerId(7), &req3, 520),
            Err(InstanceStateError::RateLimited { scope: "client" })
        ),
        "replayed hello MUST NOT reset F10 TokenRateLimiter"
    );

    // 5. After disconnect, slot PlayerId(7) resets cleanly for the next connecting player.
    guard.on_player_disconnected(PlayerId(7));
    env_mgr.on_player_disconnected(PlayerId(7), 15, 1);
    state_mgr.on_player_disconnected(PlayerId(7), 15, 1);
    assert!(guard.try_accept_once(PlayerId(7)));
    assert!(env_mgr.on_lmp3_hello(PlayerId(7), 15, CAP_INSTANCE_STATE).is_some());
    assert!(state_mgr
        .on_lmp3_hello(PlayerId(7), 15, CAP_INSTANCE_STATE, &mut snaps)
        .is_some());
}

#[test]
fn m2_f09_03_legacy_1_1_x_world_env_state_omits_12th_byte_wanted_police() {
    use americasm_proto::{
        PROTOCOL_VERSION, PacketHeader, ReliableMsg, WorldEnvState, encode_reliable_msg_into,
    };
    use americasm_server::WorldStateManager;

    let env = WorldEnvState {
        hour: 14,
        minute: 30,
        enable_wanted_police: true,
        ..Default::default()
    };

    let mut ws = WorldStateManager::new();
    ws.set_env(env.clone());
    assert!(!ws.env_for_peer(false).enable_wanted_police);
    assert!(ws.env_for_peer(true).enable_wanted_police);

    let mut mgr = InstanceEnvManager::new();
    mgr.set_global_env(env);
    let frame = mgr.sync_player_join(PlayerId(4), 0);

    // Legacy 1.1.x peer (`caps == NONE`, `peer_supports_2_0_env == false`) MUST have
    // `enable_wanted_police = false` so the 12th byte is NOT emitted on wire!
    let msg_1_1_x = frame.to_wire_msg(PlayerId(4), Lmp3Capabilities::NONE, false);
    let msg_2_0_legacy = frame.to_wire_msg(PlayerId(4), Lmp3Capabilities::NONE, true);
    assert!(matches!(
        msg_1_1_x,
        ReliableMsg::WorldEnvState(ref e) if !e.enable_wanted_police
    ));
    assert!(matches!(
        msg_2_0_legacy,
        ReliableMsg::WorldEnvState(ref e) if e.enable_wanted_police
    ));

    let hdr = PacketHeader {
        version: PROTOCOL_VERSION,
        flags: 0,
        seq: 1,
        ack: 0,
        ack_bits: 0,
    };
    let mut bytes_1_1_x = Vec::new();
    encode_reliable_msg_into(hdr, &msg_1_1_x, &mut bytes_1_1_x).unwrap();
    let mut bytes_2_0 = Vec::new();
    encode_reliable_msg_into(hdr, &msg_2_0_legacy, &mut bytes_2_0).unwrap();
    assert_eq!(
        bytes_2_0.len(),
        bytes_1_1_x.len() + 1,
        "1.1.x WorldEnvState wire frame must omit conditional 12th enable_wanted_police byte"
    );

    // Capable 2.0 peer (`CAP_INSTANCE_STATE`) receives fenced `EVENT_INSTANCE_ENV_SYNC` preserving the flag!
    let msg_fenced = frame.to_wire_msg(PlayerId(4), CAP_INSTANCE_STATE, true);
    match msg_fenced {
        ReliableMsg::NetEvent { name, payload, .. } => {
            assert_eq!(name, americasm_proto::instance_state::EVENT_INSTANCE_ENV_SYNC);
            let decoded = InstanceEnvSyncFrame::decode(&payload).unwrap();
            assert!(decoded.env.enable_wanted_police);
        }
        other => panic!("expected fenced NetEvent, got {other:?}"),
    }
}

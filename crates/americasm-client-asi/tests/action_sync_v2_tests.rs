use std::collections::{HashMap, HashSet};
use std::f32::consts::FRAC_1_SQRT_2;

use americasm::locomotion::{
    AIM_MAX_JUMP_DIST_M, PedActionTransitionState, RAGDOLL_RECOVERY_DURATION_SECS,
};
use americasm::world_sync::{
    AttachmentError, AttachmentGraph, EntityTransform, MAX_ATTACHMENT_DEPTH, VehicleStateV2Tracker,
};
use americasm_proto::{
    EntityAttachmentEdge, HitReaction, NetEntityId, PedActionFlags, PedActionStateV2,
    TrafficLightPhase, VehiclePhysicsStateV2, vehicle_light_flags, vehicle_siren,
};

fn assert_vec3_near(actual: [f32; 3], expected: [f32; 3], tol: f32) {
    for i in 0..3 {
        assert!(
            (actual[i] - expected[i]).abs() <= tol,
            "axis {i}: expected {}, got {} (tol {tol})",
            expected[i],
            actual[i]
        );
    }
}

#[test]
fn attachment_graph_composes_multi_level_transforms() {
    let mut graph = AttachmentGraph::new();
    let truck = NetEntityId(1);
    let trailer = NetEntityId(2);
    let crate_prop = NetEntityId(3);

    // Truck at (10, 20, 0), rotated +90 deg around Z: local +X maps to world +Y, local +Y maps to world -X.
    let q_z90 = [0.0, 0.0, FRAC_1_SQRT_2, FRAC_1_SQRT_2];
    let mut bases = HashMap::new();
    bases.insert(
        truck,
        EntityTransform {
            pos: [10.0, 20.0, 0.0],
            quat: q_z90,
        },
    );

    // Trailer attached to truck at local offset (4, 0, 1) with another +90 deg Z rotation (total 180 deg Z).
    graph
        .attach(
            EntityAttachmentEdge::from_quat(trailer, truck, 0, [4.0, 0.0, 1.0], q_z90)
                .expect("valid trailer edge"),
        )
        .expect("attach trailer");

    // Crate attached to trailer at local offset (2, 0, 0.5) with identity rotation.
    graph
        .attach(
            EntityAttachmentEdge::from_quat(
                crate_prop,
                trailer,
                12,
                [2.0, 0.0, 0.5],
                [0.0, 0.0, 0.0, 1.0],
            )
            .expect("valid crate edge"),
        )
        .expect("attach crate");

    // Trailer world pos: (10, 20, 0) + rotZ90((4, 0, 1)) = (10, 24, 1)
    let trailer_world = graph
        .resolve_world_transform(trailer, &bases)
        .expect("resolve trailer");
    assert_vec3_near(trailer_world.pos, [10.0, 24.0, 1.0], 0.02);

    // Crate world pos: (10, 24, 1) + rotZ180((2, 0, 0.5)) = (8, 24, 1.5)
    let crate_world = graph
        .resolve_world_transform(crate_prop, &bases)
        .expect("resolve crate");
    assert_vec3_near(crate_world.pos, [8.0, 24.0, 1.5], 0.03);
}

#[test]
fn attachment_graph_rejects_cycles_and_enforces_max_depth() {
    let mut graph = AttachmentGraph::new();
    let id = [0u32, 1, 2, 3, 4, 5, 6].map(NetEntityId);
    let q_id = [0.0, 0.0, 0.0, 1.0];

    // Direct 2-node cycle: 2 -> 1, then 1 -> 2 rejected.
    graph
        .attach(EntityAttachmentEdge::from_quat(id[2], id[1], 0, [0.0; 3], q_id).unwrap())
        .unwrap();
    assert_eq!(
        graph.attach(EntityAttachmentEdge::from_quat(id[1], id[2], 0, [0.0; 3], q_id).unwrap()),
        Err(AttachmentError::CycleDetected)
    );

    // 3-node cycle: 3 -> 2 -> 1, then 1 -> 3 rejected.
    graph
        .attach(EntityAttachmentEdge::from_quat(id[3], id[2], 0, [0.0; 3], q_id).unwrap())
        .unwrap();
    assert_eq!(
        graph.attach(EntityAttachmentEdge::from_quat(id[1], id[3], 0, [0.0; 3], q_id).unwrap()),
        Err(AttachmentError::CycleDetected)
    );

    // Build up to MAX_ATTACHMENT_DEPTH = 4: 5 -> 4 -> 3 -> 2 -> 1 (depth 4).
    assert_eq!(MAX_ATTACHMENT_DEPTH, 4);
    graph
        .attach(EntityAttachmentEdge::from_quat(id[4], id[3], 0, [0.0; 3], q_id).unwrap())
        .unwrap();
    graph
        .attach(EntityAttachmentEdge::from_quat(id[5], id[4], 0, [0.0; 3], q_id).unwrap())
        .unwrap();

    // Depth 5 (6 -> 5 -> 4 -> 3 -> 2 -> 1) must be rejected.
    assert_eq!(
        graph.attach(EntityAttachmentEdge::from_quat(id[6], id[5], 0, [0.0; 3], q_id).unwrap()),
        Err(AttachmentError::MaxDepthExceeded)
    );
    assert_eq!(graph.len(), 4);
}

#[test]
fn attachment_graph_drops_orphans_cleanly() {
    let mut graph = AttachmentGraph::new();
    let root = NetEntityId(10);
    let mid = NetEntityId(11);
    let leaf = NetEntityId(12);
    let other_root = NetEntityId(20);
    let other_child = NetEntityId(21);
    let q_id = [0.0, 0.0, 0.0, 1.0];

    graph
        .attach(EntityAttachmentEdge::from_quat(mid, root, 0, [1.0, 0.0, 0.0], q_id).unwrap())
        .unwrap();
    graph
        .attach(EntityAttachmentEdge::from_quat(leaf, mid, 0, [0.0, 1.0, 0.0], q_id).unwrap())
        .unwrap();
    graph
        .attach(
            EntityAttachmentEdge::from_quat(other_child, other_root, 0, [0.0, 0.0, 1.0], q_id)
                .unwrap(),
        )
        .unwrap();

    // Missing root in base_transforms resolves to None without panicking.
    let bases: HashMap<NetEntityId, EntityTransform> = HashMap::new();
    assert!(graph.resolve_world_transform(leaf, &bases).is_none());

    // Removing `root` drops both `mid` and `leaf`, preserving `other_child -> other_root`.
    let removed = graph.remove_entity(root);
    assert_eq!(removed, 2);
    assert_eq!(graph.len(), 1);
    assert!(graph.get(other_child).is_some());

    // `prune_orphans` drops `other_child` when `other_root` is no longer live.
    let live: HashSet<NetEntityId> = [other_child].into_iter().collect();
    assert_eq!(graph.prune_orphans(&live), 1);
    assert!(graph.is_empty());
}

#[test]
fn traffic_light_phase_cross_client_determinism() {
    let epochs = [
        0u64,
        5_432,
        12_000,
        14_999,
        15_000,
        27_500,
        1_712_345_678_901,
    ];
    for epoch in epochs {
        for group in 0u8..16 {
            let client_a = TrafficLightPhase::from_server_epoch_ms(epoch, group);
            let client_b = TrafficLightPhase::from_server_epoch_ms(epoch, group);
            assert_eq!(client_a, client_b);
        }
        // Every orthogonal pair (2k, 2k+1) is mutually safe (never both non-Red).
        for pair in 0u8..8 {
            let p0 = TrafficLightPhase::from_server_epoch_ms(epoch, pair * 2);
            let p1 = TrafficLightPhase::from_server_epoch_ms(epoch, pair * 2 + 1);
            assert!(!(p0 != TrafficLightPhase::Red && p1 != TrafficLightPhase::Red));
        }
    }
}

#[test]
fn ped_action_transition_ragdoll_recovery_and_aim_filtering() {
    let mut tracker = PedActionTransitionState::new();

    // 1. Enter ragdoll + vault transition.
    let ragdoll_state = PedActionStateV2 {
        flags: PedActionFlags::RAGDOLL,
        aim_target: None,
        weapon_hash: 0x1b06_d571,
        hit_reaction: Some(HitReaction {
            bone_index: 24818,
            impulse: [3.0, -1.5, 0.5],
        }),
    };
    let t0 = tracker.update(&ragdoll_state, 0.016);
    assert_eq!(t0.entered_flags, PedActionFlags::RAGDOLL);
    assert!((t0.ragdoll_blend - 1.0).abs() < 1e-6);
    assert!(t0.ragdoll_or_recovering);
    assert!(!tracker.is_recovering_from_ragdoll());
    assert!((tracker.locomotion_blend_weight() - 0.0).abs() < 1e-6);

    // 2. Exit ragdoll -> smooth stand-up blend over RAGDOLL_RECOVERY_DURATION_SECS.
    let standing = PedActionStateV2 {
        flags: PedActionFlags::NONE,
        aim_target: None,
        weapon_hash: 0x1b06_d571,
        hit_reaction: None,
    };
    let half_step = RAGDOLL_RECOVERY_DURATION_SECS * 0.25;
    let t1 = tracker.update(&standing, half_step);
    assert_eq!(t1.exited_flags, PedActionFlags::RAGDOLL);
    assert!(tracker.is_recovering_from_ragdoll());
    assert!(t1.ragdoll_blend > 0.5 && t1.ragdoll_blend < 0.9);
    assert!(tracker.locomotion_blend_weight() > 0.1 && tracker.locomotion_blend_weight() < 0.5);

    // Continue ticking until fully recovered.
    for _ in 0..8 {
        tracker.update(&standing, 0.1);
    }
    assert!(!tracker.is_recovering_from_ragdoll());
    assert!((tracker.ragdoll_blend - 0.0).abs() < 1e-6);
    assert!((tracker.locomotion_blend_weight() - 1.0).abs() < 1e-6);

    // 3. Vault / jump / swim suppress ground-Z.
    for flag in [
        PedActionFlags::JUMPING,
        PedActionFlags::VAULTING,
        PedActionFlags::SWIMMING,
    ] {
        let tr = tracker.update(
            &PedActionStateV2 {
                flags: flag,
                ..Default::default()
            },
            0.033,
        );
        assert!(tr.suppress_ground_z);
    }

    // 4. Aim-target interpolation + NaN & extreme jump rejection.
    let aim_a = PedActionStateV2 {
        flags: PedActionFlags::AIMING,
        aim_target: Some([10.0, 20.0, 5.0]),
        weapon_hash: 0x83bf_0278,
        hit_reaction: None,
    };
    let ta = tracker.update(&aim_a, 0.033);
    assert_eq!(ta.smoothed_aim_target, Some([10.0, 20.0, 5.0]));

    // Normal target shift interpolates smoothly toward [20, 20, 5].
    let aim_b = PedActionStateV2 {
        aim_target: Some([20.0, 20.0, 5.0]),
        ..aim_a
    };
    let tb = tracker.update(&aim_b, 0.05);
    let smoothed = tb.smoothed_aim_target.unwrap();
    assert!(smoothed[0] > 10.0 && smoothed[0] < 20.0);

    // NaN aim target is ignored (preserves previous smoothed target).
    let aim_nan = PedActionStateV2 {
        aim_target: Some([f32::NAN, 0.0, 0.0]),
        ..aim_a
    };
    let t_nan = tracker.update(&aim_nan, 0.05);
    assert_eq!(t_nan.smoothed_aim_target, Some(smoothed));

    // Extreme jump (> AIM_MAX_JUMP_DIST_M) is rejected and counted.
    let aim_jump = PedActionStateV2 {
        aim_target: Some([smoothed[0] + AIM_MAX_JUMP_DIST_M + 50.0, 20.0, 5.0]),
        ..aim_a
    };
    let t_jump = tracker.update(&aim_jump, 0.05);
    assert_eq!(t_jump.smoothed_aim_target, Some(smoothed));
    assert_eq!(tracker.rejected_aim_jumps, 1);
}

#[test]
fn vehicle_state_v2_tracker_emits_exact_deltas_only_on_changes() {
    let mut tracker = VehicleStateV2Tracker::new();
    let vid = NetEntityId(77);

    let base = VehiclePhysicsStateV2 {
        engine_health_q8: 255,
        body_health_q8: 255,
        fuel_q8: 200,
        tire_burst_mask: 0b0000_0001,
        broken_window_mask: 0,
        door_open_mask: 0b0000_0001,
        door_detached_mask: 0,
        light_flags: vehicle_light_flags::HEADLIGHT,
        siren_stage: vehicle_siren::pack(1, false),
        roof_state: 0,
        dirt_level: 10,
        paint_primary: 12,
        paint_secondary: 0,
        paint_pearlescent: 5,
        rotor_rpm_q8: 0,
        landing_gear_state: 0,
    };

    // Initial observation marks `is_initial = true`.
    let d0 = tracker.update(vid, base);
    assert!(d0.is_initial);
    assert!(d0.has_any_change());
    assert_eq!(d0.newly_burst_tires, 0b0000_0001);
    assert_eq!(d0.newly_opened_doors, 0b0000_0001);
    assert_eq!(d0.siren_stage_changed, Some(vehicle_siren::pack(1, false)));

    // Identical state produces zero changes (suppresses redundant native calls).
    let d1 = tracker.update(vid, base);
    assert!(!d1.is_initial);
    assert!(!d1.has_any_change());

    // Mutate tires, doors, siren, and lights -> exact diff bits.
    let mut next = base;
    next.tire_burst_mask = 0b0000_0100; // tire 0 repaired, tire 2 newly burst
    next.door_open_mask = 0b0000_0010; // door 0 closed, door 1 opened
    next.door_detached_mask = 0b0000_0100; // door 2 newly detached
    next.light_flags = vehicle_light_flags::HEADLIGHT | vehicle_light_flags::BRAKE;
    next.siren_stage = vehicle_siren::pack(3, true);

    let d2 = tracker.update(vid, next);
    assert!(d2.has_any_change());
    assert_eq!(d2.newly_burst_tires, 0b0000_0100);
    assert_eq!(d2.repaired_tires, 0b0000_0001);
    assert_eq!(d2.newly_opened_doors, 0b0000_0010);
    assert_eq!(d2.newly_closed_doors, 0b0000_0001);
    assert_eq!(d2.newly_detached_doors, 0b0000_0100);
    assert_eq!(d2.light_flags_changed, vehicle_light_flags::BRAKE);
    assert_eq!(d2.siren_stage_changed, Some(vehicle_siren::pack(3, true)));
    assert!(!d2.paint_changed);
    assert!(!d2.engine_health_changed);

    assert!(tracker.remove(vid));
    assert!(tracker.is_empty());
}

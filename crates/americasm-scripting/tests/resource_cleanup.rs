use americasm_proto::NetEntityId;
use americasm_scripting::{
    InMemoryHostApi, ScriptHostApi, ServerWorldOp, SpawnVehicleOpts, SpawnWorldPropOpts,
};

const LIMIT: usize = 512;

fn fill(host: &InMemoryHostApi, n: usize) {
    for i in 1..=n {
        assert!(
            host.set_vehicle_dirt("traffic", NetEntityId(i as u32), 0.5)
                .unwrap()
        );
    }
}

fn spawn(host: &InMemoryHostApi) -> [NetEntityId; 3] {
    [
        host.spawn_server_vehicle("test", 1, [0.0; 3], 0.0, Default::default())
            .unwrap(),
        host.spawn_world_prop("test", 2, [0.0; 3], 0.0, Default::default())
            .unwrap(),
        host.spawn_server_ped("test", 3, [0.0; 3], 0.0, Default::default())
            .unwrap(),
    ]
}

fn assert_deletes(ops: &[ServerWorldOp], [car, prop, ped]: [NetEntityId; 3]) {
    assert_eq!(ops.len(), 3);
    assert!(matches!(ops[0], ServerWorldOp::DeleteServerVehicle { net_id } if net_id == car));
    assert!(matches!(ops[1], ServerWorldOp::DeleteWorldProp { net_id } if net_id == prop));
    assert!(matches!(ops[2], ServerWorldOp::DeleteServerPed { net_id } if net_id == ped));
}

#[test]
fn full_queue_does_not_allocate_phantom_entities() {
    let host = InMemoryHostApi::default();
    fill(&host, LIMIT);
    let next = host.next_entity_id_hint();
    assert_eq!(spawn(&host), [NetEntityId::NONE; 3]);
    assert_eq!(host.next_entity_id_hint(), next);
    assert_eq!(host.total_owned_handles(), 0);
    assert_eq!(host.drain_world_ops().len(), LIMIT);
    assert!(host.dispose_resource("test").is_empty());
}

#[test]
fn refused_deletes_keep_ownership_until_retry() {
    let host = InMemoryHostApi::default();
    let ids = spawn(&host);
    assert_eq!(host.drain_world_ops().len(), 3);
    fill(&host, LIMIT);
    for accepted in [false, true] {
        assert_eq!(
            host.delete_server_vehicle("test", ids[0]).unwrap(),
            accepted
        );
        assert_eq!(host.delete_world_prop("test", ids[1]).unwrap(), accepted);
        assert_eq!(host.delete_server_ped("test", ids[2]).unwrap(), accepted);
        if !accepted {
            assert_eq!(host.total_owned_handles(), 3);
            assert_eq!(host.drain_world_ops().len(), LIMIT);
        }
    }
    assert_deletes(&host.drain_world_ops(), ids);
    assert!(host.dispose_resource("test").is_empty());
    assert!(host.drain_world_ops().is_empty());
}

#[test]
fn stop_drains_exactly_once_across_a_hundred_saturated_cycles() {
    let host = InMemoryHostApi::default();
    let survivor = host
        .spawn_server_ped("other", 1, [0.0; 3], 0.0, Default::default())
        .unwrap();
    assert_eq!(host.drain_world_ops().len(), 1);
    for _ in 0..100 {
        let ids = spawn(&host);
        host.spawn_server_vehicle(
            "test",
            1,
            [0.0; 3],
            0.0,
            SpawnVehicleOpts {
                persist: true,
                ..Default::default()
            },
        )
        .unwrap();
        host.spawn_world_prop(
            "test",
            2,
            [0.0; 3],
            0.0,
            SpawnWorldPropOpts {
                persist: true,
                ..Default::default()
            },
        )
        .unwrap();
        fill(&host, LIMIT - 5);
        assert_eq!(host.dispose_resource("test").total_disposed(), 3);
        assert!(host.dispose_resource("test").is_empty());
        assert_eq!(host.total_owned_handles(), 1);
        let batch = host.drain_world_ops();
        assert_eq!(batch.len(), LIMIT);
        assert!(
            matches!(batch[0], ServerWorldOp::SpawnServerVehicle { net_id, .. } if net_id == ids[0])
        );
        assert!(
            matches!(batch[1], ServerWorldOp::SpawnWorldProp { net_id, .. } if net_id == ids[1])
        );
        assert!(
            matches!(batch[2], ServerWorldOp::SpawnServerPed { net_id, .. } if net_id == ids[2])
        );
        fill(&host, 1);
        let next = host.drain_world_ops();
        assert_eq!(next.len(), 4);
        assert_deletes(&next[..3], ids);
        assert!(matches!(next[3], ServerWorldOp::SetVehicleDirt { .. }));
        assert!(host.drain_world_ops().is_empty());
    }
    assert_eq!(host.dispose_resource("other").total_disposed(), 1);
    assert!(
        matches!(host.drain_world_ops().as_slice(), [ServerWorldOp::DeleteServerPed { net_id }] if *net_id == survivor)
    );
}

#[test]
fn disposal_spans_more_than_two_batches_without_starvation() {
    let host = InMemoryHostApi::default();
    let mut ids = Vec::new();
    for _ in 0..2 {
        for _ in 0..LIMIT {
            ids.push(
                host.spawn_server_ped("large", 1, [0.0; 3], 0.0, Default::default())
                    .unwrap(),
            );
        }
        assert_eq!(host.drain_world_ops().len(), LIMIT);
    }
    fill(&host, LIMIT - 1);
    assert_eq!(host.dispose_resource("large").total_disposed(), 2 * LIMIT);
    let first = host.drain_world_ops();
    assert_eq!(first.len(), LIMIT);
    assert!(
        first[..LIMIT - 1]
            .iter()
            .all(|op| matches!(op, ServerWorldOp::SetVehicleDirt { .. }))
    );
    assert_eq!(spawn(&host), [NetEntityId::NONE; 3]);
    let second = host.drain_world_ops();
    let third = host.drain_world_ops();
    assert_eq!((second.len(), third.len()), (LIMIT, LIMIT - 1));
    for (op, id) in first[LIMIT - 1..]
        .iter()
        .chain(&second)
        .chain(&third)
        .zip(ids)
    {
        assert!(matches!(op, ServerWorldOp::DeleteServerPed { net_id } if *net_id == id));
    }
    assert!(host.drain_world_ops().is_empty());
}

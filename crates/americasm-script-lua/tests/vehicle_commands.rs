use americasm_proto::{BagTarget, BagValue, NetEntityId, PlayerId, VehicleState};
use americasm_resources::ResourceBundle;
use americasm_script_lua::{LuaScriptRuntime, sandbox::LuaSandboxConfig};
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptHostApi, ScriptRuntime, ScriptSide,
    ScriptValue, ServerWorldOp,
};
use std::collections::BTreeMap;
use std::path::Path;

const DRIVER: PlayerId = PlayerId(7);
const BUCKET: u32 = 12;

fn load(can_spawn: bool) -> (LuaScriptRuntime, InMemoryHostApi) {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..Default::default()
        },
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
    let mut loaded = BTreeMap::new();
    for name in [
        "americasm-lib",
        "americasm-permissions",
        "americasm-admin-menu",
        "americasm-vehicles",
    ] {
        let mut bundle = ResourceBundle::load_from_dir(&root.join(name)).unwrap();
        bundle.resolve_imports_from(&loaded).unwrap();
        if !can_spawn {
            bundle.manifest.capabilities.entity_spawn = false;
        }
        host.register_resource_capabilities(
            name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        rt.load_resource(&bundle, &host).unwrap();
        loaded.insert(name.to_owned(), bundle);
    }
    let id = String::from("cta:test_driver");
    host.set_player_identifier(DRIVER, id.clone());
    host.ace_engine()
        .unwrap()
        .lock()
        .unwrap()
        .add_ace(&id, "admin.car", true, None)
        .unwrap();
    rt.sync_player_identifiers([(DRIVER, id)].into());
    rt.sync_host_cache([(DRIVER, [40.0, 12.0, 32.0])].into(), []);
    rt.sync_routing_buckets([(DRIVER, BUCKET)].into());
    (rt, host)
}

fn run(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, command: &str) -> Vec<OutboundEvent> {
    let handled = rt
        .dispatch_command_checked(
            DRIVER,
            true,
            command,
            &["sultan".into()],
            &format!("/{command} sultan"),
            host,
        )
        .unwrap();
    assert!(handled);
    host.drain_outbound_events()
}

fn failed_spawn(command: &str) {
    let (mut rt, host) = load(false);
    let events = run(&mut rt, &host, command);
    assert!(host.drain_world_ops().is_empty());
    assert!(events.iter().any(|e| matches!(e,OutboundEvent::Client {name,args,..}
        if name=="cta:ui:chatMessage" && matches!(args.last(),Some(ScriptValue::Str(msg)) if msg.to_lowercase().contains("failed")))), "{events:#?}");
    assert!(!events.iter().any(|e| matches!(e,OutboundEvent::Client {name,..} if matches!(name.as_str(),"cta:vehicles:spawned"|"cta:adminmenu:spawnVehicle"))));
    assert_eq!(
        rt.call_export("americasm-vehicles", "getActiveVehicleCount", vec![], &host)
            .unwrap(),
        ScriptValue::Int(0)
    );
}

#[test]
fn failed_personal_spawn_has_no_phantom_vehicle() {
    failed_spawn("veh")
}
#[test]
fn failed_staff_spawn_never_confirms_success() {
    failed_spawn("car")
}

#[test]
fn both_commands_spawn_in_the_actors_world_and_use_the_spawn_id() {
    for command in ["car", "veh"] {
        let (mut rt, host) = load(true);
        let events = run(&mut rt, &host, command);
        let ops = host.drain_world_ops();
        let [
            ServerWorldOp::SpawnServerVehicle {
                net_id,
                model_hash,
                opts,
                ..
            },
        ] = ops.as_slice()
        else {
            panic!("expected a car for {command}, got {ops:?}, {events:?}");
        };
        assert_eq!(*model_hash, 0x17E4_7FD6_41C9_4862);
        assert_eq!(opts.routing_bucket, BUCKET, "/{command}");
        if command == "veh" {
            let ScriptValue::Map(rec) = rt
                .call_export(
                    "americasm-vehicles",
                    "getPlayerVehicle",
                    vec![ScriptValue::Int(7)],
                    &host,
                )
                .unwrap()
            else {
                panic!("no vehicle")
            };
            assert_eq!(rec.get("id"), Some(&ScriptValue::Int(net_id.raw().into())));
            assert_eq!(
                host.get_state_bag(BagTarget::Entity(*net_id), "vehicle:owner"),
                Some(BagValue::Int(7))
            );
        }
    }
}

#[test]
fn no_position_cannot_spawn_at_an_unrelated_fallback_or_replace_the_last_car() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let before = rt
        .call_export(
            "americasm-vehicles",
            "getPlayerVehicle",
            vec![ScriptValue::Int(7)],
            &host,
        )
        .unwrap();
    assert!(matches!(before, ScriptValue::Map(_)));
    host.drain_world_ops();
    rt.sync_host_cache(Default::default(), []);
    let events = run(&mut rt, &host, "veh");
    assert!(host.drain_world_ops().is_empty(), "{events:?}");
    assert_eq!(
        rt.call_export(
            "americasm-vehicles",
            "getPlayerVehicle",
            vec![ScriptValue::Int(7)],
            &host
        )
        .unwrap(),
        before
    );
}

#[test]
fn an_unseated_driver_cannot_claim_a_seat_in_a_different_world() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let ScriptValue::Map(rec) = rt
        .call_export(
            "americasm-vehicles",
            "getPlayerVehicle",
            vec![ScriptValue::Int(7)],
            &host,
        )
        .unwrap()
    else {
        panic!("no vehicle")
    };
    accept_spawn(&rt, &host);
    let other = PlayerId(8);
    rt.sync_host_cache(
        [(DRIVER, [40.0, 12.0, 32.0]), (other, [40.0, 12.0, 32.0])].into(),
        [],
    );
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET + 1)].into());
    let attempt = |rt: &mut LuaScriptRuntime| {
        let ScriptValue::Map(result) = rt
            .call_export(
                "americasm-vehicles",
                "enterSeat",
                vec![ScriptValue::Int(8), rec["id"].clone(), ScriptValue::Int(1)],
                &host,
            )
            .unwrap()
        else {
            panic!("missing seat decision")
        };
        result["ok"].clone()
    };
    assert_eq!(attempt(&mut rt), ScriptValue::Bool(false));
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    assert_eq!(attempt(&mut rt), ScriptValue::Bool(true));
}

#[test]
fn vehicle_announcements_only_reach_players_in_the_same_world() {
    let (mut rt, host) = load(true);
    rt.sync_host_cache(
        (7..=9)
            .map(|id| (PlayerId(id), [40.0, 12.0, 32.0]))
            .collect(),
        [],
    );
    rt.sync_routing_buckets(
        [
            (DRIVER, BUCKET),
            (PlayerId(8), BUCKET + 1),
            (PlayerId(9), BUCKET),
        ]
        .into(),
    );
    for (command, suffix) in [
        ("veh", "spawned"),
        ("vlock", "lockChanged"),
        ("dv", "despawned"),
    ] {
        let events = if command == "veh" {
            run(&mut rt, &host, command)
        } else {
            assert!(
                rt.dispatch_command_checked(
                    DRIVER,
                    true,
                    command,
                    &[],
                    &format!("/{command}"),
                    &host
                )
                .unwrap()
            );
            host.drain_outbound_events()
        };
        let matching: Vec<_> = events
            .into_iter()
            .filter_map(|e| match e {
                OutboundEvent::Client { name, target, .. }
                    if name == format!("cta:vehicles:{suffix}") =>
                {
                    Some(target)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            matching,
            [
                americasm_proto::EventTarget::Player(DRIVER),
                americasm_proto::EventTarget::Player(PlayerId(9))
            ]
        );
    }
}

fn personal_car(
    rt: &mut LuaScriptRuntime,
    host: &InMemoryHostApi,
) -> BTreeMap<String, ScriptValue> {
    let ScriptValue::Map(rec) = rt
        .call_export(
            "americasm-vehicles",
            "getPlayerVehicle",
            vec![ScriptValue::Int(7)],
            host,
        )
        .unwrap()
    else {
        panic!("no personal vehicle")
    };
    rec
}

#[test]
fn spawning_a_personal_vehicle_does_not_seat_its_owner() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let car = personal_car(&mut rt, &host);
    assert_eq!(car["seats"], ScriptValue::Map(BTreeMap::new()));
    assert_ne!(
        host.get_state_bag(BagTarget::Player(DRIVER), "vehicle:seat"),
        Some(BagValue::Int(0))
    );
}

#[test]
fn a_missing_vehicle_cannot_report_success_at_its_old_spawn() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    assert!(
        rt.dispatch_command_checked(DRIVER, false, "seat", &["1".into()], "/seat 1", &host)
            .unwrap()
    );
    let events = host.drain_outbound_events();
    assert!(events.iter().any(|e| matches!(e, OutboundEvent::Client {name,args,..}
        if name=="cta:ui:chatMessage" && matches!(args.last(),Some(ScriptValue::Str(msg)) if msg.contains("[DENIED]")))), "{events:#?}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OutboundEvent::Client {name,..}
        if name=="cta:vehicles:seatChanged"))
    );
}

fn accept_spawn(rt: &LuaScriptRuntime, host: &InMemoryHostApi) -> VehicleState {
    let ops = host.drain_world_ops();
    let [
        ServerWorldOp::SpawnServerVehicle {
            resource,
            net_id,
            pos,
            opts,
            ..
        },
    ] = ops.as_slice()
    else {
        panic!("no spawn queued: {ops:?}")
    };
    rt.track_spawned_vehicle(resource, *net_id, *pos, opts.routing_bucket);
    VehicleState {
        net_id: *net_id,
        pos: *pos,
        ..VehicleState::default()
    }
}

fn request(
    rt: &mut LuaScriptRuntime,
    host: &InMemoryHostApi,
    player: u16,
    car: NetEntityId,
) -> BTreeMap<String, ScriptValue> {
    let ScriptValue::Map(out) = rt
        .call_export(
            "americasm-vehicles",
            "enterSeat",
            vec![
                ScriptValue::Int(player.into()),
                ScriptValue::Int(car.raw().into()),
                ScriptValue::Int(1),
            ],
            host,
        )
        .unwrap()
    else {
        panic!("no decision")
    };
    out
}

#[test]
fn seat_intents_use_live_coordinates_and_do_not_create_occupants() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let mut car = accept_spawn(&rt, &host);
    let start = car.pos;
    car.pos[0] += 60.;
    car.owner = DRIVER;
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.sync_host_cache(
        [
            (DRIVER, start),
            (PlayerId(8), car.pos),
            (PlayerId(9), car.pos),
        ]
        .into(),
        [],
    );
    rt.sync_routing_buckets(
        [
            (DRIVER, BUCKET),
            (PlayerId(8), BUCKET),
            (PlayerId(9), BUCKET),
        ]
        .into(),
    );
    assert_eq!(
        request(&mut rt, &host, 7, car.net_id)["ok"],
        ScriptValue::Bool(false)
    );
    let accepted = request(&mut rt, &host, 8, car.net_id);
    assert_eq!(accepted["ok"], ScriptValue::Bool(true));
    assert_eq!(accepted["status"], ScriptValue::Str("pending".into()));
    assert_eq!(
        personal_car(&mut rt, &host)["seats"],
        ScriptValue::Map(BTreeMap::new())
    );
    assert_eq!(
        request(&mut rt, &host, 9, car.net_id)["ok"],
        ScriptValue::Bool(false)
    );
    assert!(
        !host.drain_outbound_events().iter().any(
            |e| matches!(e, OutboundEvent::Client {name,..} if name=="cta:vehicles:seatChanged")
        )
    );
    rt.tick(5100, &host).unwrap();
    assert_eq!(
        request(&mut rt, &host, 9, car.net_id)["ok"],
        ScriptValue::Bool(true)
    );
}

#[test]
fn native_seats_override_pending_intents_and_release_once() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let mut car = accept_spawn(&rt, &host);
    let other = PlayerId(8);
    rt.sync_host_cache([(DRIVER, car.pos), (other, car.pos)].into(), []);
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    assert_eq!(
        request(&mut rt, &host, 7, car.net_id)["ok"],
        ScriptValue::Bool(true)
    );
    host.drain_outbound_events();
    car.seat_occupants = vec![(1, other)];
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Player(other), "vehicle:seat"),
        Some(BagValue::Int(1))
    );
    assert_eq!(
        request(&mut rt, &host, 7, car.net_id)["ok"],
        ScriptValue::Bool(false)
    );
    assert_eq!(
        request(&mut rt, &host, 8, car.net_id)["status"],
        ScriptValue::Str("occupied".into())
    );
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.drain_outbound_events()
            .iter()
            .filter(
                |e| matches!(e, OutboundEvent::Client {name,..} if name=="cta:vehicles:seatChanged")
            )
            .count(),
        1
    );
    rt.sync_spawned_vehicles(|_| None);
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Player(other), "vehicle:seat"),
        Some(BagValue::Int(-1))
    );
    assert_eq!(
        request(&mut rt, &host, 8, car.net_id)["ok"],
        ScriptValue::Bool(false)
    );
}

#[test]
fn seat_intents_cancel_on_world_change_death_disconnect_and_lock() {
    for cancel in ["world", "playerDied", "playerDropped", "lock"] {
        let (mut rt, host) = load(true);
        run(&mut rt, &host, "veh");
        let car = accept_spawn(&rt, &host);
        let other = PlayerId(8);
        rt.sync_host_cache([(DRIVER, car.pos), (other, car.pos)].into(), []);
        rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
        assert_eq!(
            request(&mut rt, &host, 8, car.net_id)["ok"],
            ScriptValue::Bool(true)
        );
        match cancel {
            "world" => {
                rt.sync_spawned_vehicles(|_| Some((&car, BUCKET + 1)));
                rt.sync_routing_buckets([(DRIVER, BUCKET + 1), (other, BUCKET + 1)].into());
            }
            "lock" => {
                run(&mut rt, &host, "vlock");
                assert_eq!(
                    request(&mut rt, &host, 8, car.net_id)["ok"],
                    ScriptValue::Bool(false)
                );
            }
            name => rt
                .dispatch_event(
                    &ScriptEvent {
                        name: name.into(),
                        source: None,
                        args: vec![ScriptValue::Int(8)],
                    },
                    &host,
                )
                .unwrap(),
        }
        rt.tick(40, &host).unwrap();
        assert_eq!(
            request(&mut rt, &host, 7, car.net_id)["ok"],
            ScriptValue::Bool(true),
            "{cancel}"
        );
    }
}

#[test]
fn seat_request_obeys_a_lock_set_outside_the_resource() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let car = accept_spawn(&rt, &host);
    let other = PlayerId(8);
    rt.sync_host_cache(
        [(DRIVER, car.pos), (other, car.pos)].into(),
        [(
            BagTarget::Entity(car.net_id),
            "veh:locked".into(),
            BagValue::Bool(true),
        )],
    );
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    assert_eq!(
        request(&mut rt, &host, 8, car.net_id)["ok"],
        ScriptValue::Bool(false)
    );
}

#[test]
fn stale_seat_cannot_announce_a_rider_in_a_different_world() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let mut car = accept_spawn(&rt, &host);
    let other = PlayerId(8);
    car.seat_occupants = vec![(1, other)];
    rt.sync_host_cache([(DRIVER, car.pos), (other, car.pos)].into(), []);
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET + 1)].into());
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.tick(40, &host).unwrap();
    assert!(
        !host.drain_outbound_events().iter().any(
            |e| matches!(e, OutboundEvent::Client {name,..} if name=="cta:vehicles:seatChanged")
        )
    );
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Player(other), "vehicle:seat"),
        Some(BagValue::Int(1))
    );
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET + 1)].into());
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Player(other), "vehicle:seat"),
        Some(BagValue::Int(-1))
    );
}

#[test]
fn seat_command_and_event_acknowledge_only_a_pending_request() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let car = accept_spawn(&rt, &host);
    assert!(
        rt.dispatch_command_checked(DRIVER, false, "seat", &["1".into()], "/seat 1", &host)
            .unwrap()
    );
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:vehicles:enterSeat".into(),
            source: Some(DRIVER),
            args: vec![
                ScriptValue::Int(car.net_id.raw().into()),
                ScriptValue::Int(1),
            ],
        },
        &host,
    )
    .unwrap();
    let replies = host.drain_outbound_events();
    assert_eq!(replies.len(), 2);
    for event in replies {
        let OutboundEvent::Client { name, args, .. } = event else {
            panic!("no seat response")
        };
        assert_eq!(name, "cta:ui:chatMessage");
        assert!(matches!(args.last(), Some(ScriptValue::Str(msg)) if msg.starts_with("[PENDING]")));
    }
    assert!(host.drain_world_ops().is_empty());
}

#[test]
fn externally_deleted_vehicle_is_pruned_from_registry_and_active_count() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let car = accept_spawn(&rt, &host);
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "active_vehicles"),
        Some(BagValue::Int(1))
    );
    // Server deletes the vehicle externally (idle GC / admin delete) without /dv.
    rt.sync_spawned_vehicles(|_| None);
    rt.tick(40, &host).unwrap();
    let count = rt
        .call_export("americasm-vehicles", "getActiveVehicleCount", vec![], &host)
        .unwrap();
    assert_eq!(count, ScriptValue::Int(0));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "active_vehicles"),
        Some(BagValue::Int(0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Player(DRIVER), "vehicle:active_id"),
        Some(BagValue::Int(0))
    );
    let mine = rt
        .call_export(
            "americasm-vehicles",
            "getPlayerVehicle",
            vec![ScriptValue::Int(DRIVER.raw().into())],
            &host,
        )
        .unwrap();
    assert_eq!(mine, ScriptValue::Null);
    host.drain_outbound_events();
    let msgs = run(&mut rt, &host, "vlock");
    assert!(msgs.iter().any(|e| matches!(
        e,
        OutboundEvent::Client { name, args, .. }
            if name == "cta:ui:chatMessage"
                && args.iter().any(|a| matches!(a, ScriptValue::Str(s) if s.contains("do not own")))
    )));
}

#[test]
fn voluntary_exit_emits_seat_changed_minus_one_and_clears_committed() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let mut car = accept_spawn(&rt, &host);
    let other = PlayerId(8);
    rt.sync_host_cache([(DRIVER, car.pos), (other, car.pos)].into(), []);
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    car.seat_occupants = vec![(1, other)];
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.tick(40, &host).unwrap();
    host.drain_outbound_events();

    // Passenger exits voluntarily.
    car.seat_occupants.clear();
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Player(other), "vehicle:seat"),
        Some(BagValue::Int(-1))
    );
    let exit_events: Vec<_> = host
        .drain_outbound_events()
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                OutboundEvent::Client { name, args, .. }
                    if name == "cta:vehicles:seatChanged"
                        && args.as_slice() == [
                            ScriptValue::Int(car.net_id.raw().into()),
                            ScriptValue::Int(other.raw().into()),
                            ScriptValue::Int(-1),
                        ]
            )
        })
        .collect();
    assert!(
        !exit_events.is_empty(),
        "expected cta:vehicles:seatChanged with seat -1 on voluntary exit"
    );
}

#[test]
fn creator_identity_is_forwarded_only_in_private_spawn_options() {
    let (mut rt, host) = load(true);
    let events = run(&mut rt, &host, "veh");
    let ops = host.drain_world_ops();
    let [ServerWorldOp::SpawnServerVehicle { net_id, opts, .. }] = ops.as_slice() else {
        panic!("no personal spawn")
    };
    assert_eq!(opts.owner_identity, "cta:test_driver");
    let rec = personal_car(&mut rt, &host);
    assert!(!format!("{rec:?}{events:?}").contains("cta:test_driver"));
    assert_eq!(
        host.get_state_bag(BagTarget::Entity(*net_id), "veh:owner_identity"),
        None
    );
}

#[test]
fn recycled_player_slot_does_not_inherit_owner_access() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let car = accept_spawn(&rt, &host);
    run(&mut rt, &host, "vlock");
    assert_eq!(
        request(&mut rt, &host, 7, car.net_id)["status"],
        ScriptValue::Str("pending".into())
    );
    let replacement = String::from("cta:replacement");
    host.set_player_identifier(DRIVER, replacement.clone());
    rt.sync_player_identifiers([(DRIVER, replacement)].into());
    assert_eq!(
        request(&mut rt, &host, 7, car.net_id)["message"],
        ScriptValue::Str("vehicle is locked".into())
    );
    for command in ["vlock", "vlights", "vengine", "dv", "veh"] {
        rt.dispatch_command_checked(DRIVER, false, command, &[], &format!("/{command}"), &host)
            .unwrap();
    }
    assert!(host.drain_world_ops().is_empty());
    let target = BagTarget::Entity(car.net_id);
    assert_eq!(
        host.get_state_bag(target, "veh:locked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(host.get_state_bag(target, "vehicle:headlights"), None);
    assert_eq!(host.get_state_bag(target, "vehicle:engine"), None);
}

#[test]
fn explicit_unlock_beats_cached_lock_for_requests_queries_and_next_toggle() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let car = accept_spawn(&rt, &host);
    run(&mut rt, &host, "vlock");
    let other = PlayerId(8);
    let target = BagTarget::Entity(car.net_id);
    rt.sync_host_cache(
        [(DRIVER, car.pos), (other, car.pos)].into(),
        [(target, "veh:locked".into(), BagValue::Bool(false))],
    );
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    assert_eq!(
        request(&mut rt, &host, 8, car.net_id)["status"],
        ScriptValue::Str("pending".into())
    );
    assert_eq!(
        personal_car(&mut rt, &host)["locked"],
        ScriptValue::Bool(false)
    );
    assert_eq!(
        rt.call_export(
            "americasm-vehicles",
            "isVehicleLocked",
            vec![ScriptValue::Int(car.net_id.raw().into())],
            &host
        )
        .unwrap(),
        ScriptValue::Bool(false)
    );
    // Change the bag again after the query refreshed the resource's cached lock.
    rt.sync_host_cache(
        [(DRIVER, car.pos), (other, car.pos)].into(),
        [(target, "veh:locked".into(), BagValue::Bool(true))],
    );
    run(&mut rt, &host, "vlock");
    assert_eq!(
        host.get_state_bag(target, "veh:locked"),
        Some(BagValue::Bool(false))
    );
}

#[test]
fn locked_vehicle_only_exempts_current_server_confirmed_occupants_and_owner() {
    let (mut rt, host) = load(true);
    run(&mut rt, &host, "veh");
    let mut car = accept_spawn(&rt, &host);
    let other = PlayerId(8);
    rt.sync_host_cache([(DRIVER, car.pos), (other, car.pos)].into(), []);
    rt.sync_routing_buckets([(DRIVER, BUCKET), (other, BUCKET)].into());
    run(&mut rt, &host, "vlock");
    car.owner = other;
    car.seat_occupants = vec![(2, other)];
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    rt.tick(40, &host).unwrap();
    assert_eq!(
        request(&mut rt, &host, 8, car.net_id)["status"],
        ScriptValue::Str("pending".into())
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Player(other), "vehicle:seat"),
        Some(BagValue::Int(2))
    );
    // Before the next publish, the committed seat and request are both stale.
    car.seat_occupants.clear();
    rt.sync_spawned_vehicles(|_| Some((&car, BUCKET)));
    assert_eq!(
        request(&mut rt, &host, 8, car.net_id)["message"],
        ScriptValue::Str("vehicle is locked".into())
    );
}

#[test]
fn missing_identity_does_not_grant_an_owner_exception_for_locked_entry() {
    let (mut rt, host) = load(true);
    host.set_player_identifiers(BTreeMap::new());
    rt.sync_player_identifiers(Default::default());
    run(&mut rt, &host, "veh");
    let car = accept_spawn(&rt, &host);
    run(&mut rt, &host, "vlock");
    assert_eq!(
        request(&mut rt, &host, 7, car.net_id)["message"],
        ScriptValue::Str("vehicle is locked".into())
    );
}

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use americasm_proto::{BagTarget, BagValue, PlayerId, ShopKind, ShopZone};
use americasm_resources::ResourceCatalog;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    DbBridge, DbRow, DbValue, EconomyBridge, InMemoryHostApi, OutboundEvent, ScriptEvent,
    ScriptRuntime, ScriptSide, ScriptValue,
};

/// The sandbox defaults with a roomy watchdog: these tests check what the bundled resources do,
/// not timing, and the 2 ms default trips on a busy shared CI machine (cross-resource export
/// calls then fail and read as "service unavailable").
fn roomy_config() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    }
}

const ALL_CORE_RESOURCES: &[&str] = &[
    "americasm-freeroam-template",
    "americasm-core-ui",
    "americasm-spawnmanager",
    "americasm-chat",
    "americasm-admin",
    "americasm-shops",
    "americasm-vehicles",
    "americasm-lib",
    "americasm-economy",
    "americasm-permissions",
    "americasm-character-creator",
    "americasm-voice-ui",
    "americasm-inventory",
    "americasm-jobs-starter",
    "americasm-garage",
    "americasm-death-respawn",
    "americasm-admin-menu",
    "americasm-resmon",
    "americasm-queue",
];

fn repo_resources_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
}

fn sample_shop_zones() -> Vec<ShopZone> {
    vec![
        ShopZone {
            id: "downtown_clothing_1".to_owned(),
            name: "Downtown Boutique".to_owned(),
            kind: ShopKind::Clothing,
            pos: [-5333.0, 3481.0, 66.8],
            radius: 12.0,
        },
        ShopZone {
            id: "harbor_barber_1".to_owned(),
            name: "Harbor Barber".to_owned(),
            kind: ShopKind::Barber,
            pos: [-5361.0, 3451.0, 66.5],
            radius: 12.0,
        },
    ]
}

#[test]
fn all_core_resources_parse_index_blake3_and_boot_cleanly() {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (count, errors) = catalog.refresh();
    assert!(
        errors.is_empty(),
        "resource.toml parse/index errors: {errors:?}"
    );
    assert!(
        count >= ALL_CORE_RESOURCES.len(),
        "expected at least {} resources, found {count}",
        ALL_CORE_RESOURCES.len()
    );

    let host_server = InMemoryHostApi::new();
    host_server.set_shop_zones(sample_shop_zones());
    let mut server_rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());

    let host_client = InMemoryHostApi::new();
    let mut client_rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());

    for &res_name in ALL_CORE_RESOURCES {
        assert!(
            catalog.discovered().contains_key(res_name),
            "missing core resource '{res_name}'"
        );
        let was_running = catalog.is_running(res_name);
        let bundles = catalog
            .start_with_deps(res_name)
            .unwrap_or_else(|e| panic!("failed to start '{res_name}': {e}"));
        if !was_running {
            assert!(!bundles.is_empty(), "expected bundle for '{res_name}'");
        }
        assert!(
            catalog.is_running(res_name),
            "resource '{res_name}' should be running after start_with_deps"
        );

        for bundle in bundles {
            // Every bundled V2.5 resource must declare api_version = 2 and semver 2.0.0.
            assert_eq!(
                bundle.manifest.resource.api_version, 2,
                "resource '{}' must declare api_version = 2",
                bundle.name()
            );
            assert_eq!(
                bundle.manifest.resource.version, "2.0.0",
                "resource '{}' must declare version = \"2.0.0\"",
                bundle.name()
            );
            assert!(
                !bundle.manifest.resource.author.contains("CTA"),
                "resource '{}' must not use legacy CTA author branding",
                bundle.name()
            );
            // Verify every declared file was indexed with a real non-zero BLAKE3 digest.
            assert!(
                !bundle.files.is_empty(),
                "resource '{}' has no indexed files",
                bundle.name()
            );
            for f in bundle.files.values() {
                assert_eq!(
                    f.blake3_hex.len(),
                    64,
                    "file '{}' in '{}' has invalid BLAKE3 hex hash '{}'",
                    f.rel_path,
                    bundle.name(),
                    f.blake3_hex
                );
                assert!(
                    f.blake3_hex.bytes().all(|b| b.is_ascii_hexdigit()),
                    "non-hex BLAKE3 digest in '{}'",
                    f.rel_path
                );
                assert!(
                    f.size_bytes > 0,
                    "empty file '{}' in '{}'",
                    f.rel_path,
                    bundle.name()
                );
            }

            server_rt
                .load_resource(&bundle, &host_server)
                .unwrap_or_else(|e| panic!("server Lua load failed for '{}': {e}", bundle.name()));
            client_rt
                .load_resource(&bundle, &host_client)
                .unwrap_or_else(|e| panic!("client Lua load failed for '{}': {e}", bundle.name()));

            let start_ev = ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(bundle.name().to_owned())],
            };
            server_rt
                .dispatch_event(&start_ev, &host_server)
                .unwrap_or_else(|e| {
                    panic!("server onResourceStart failed for '{}': {e}", bundle.name())
                });
            client_rt
                .dispatch_event(&start_ev, &host_client)
                .unwrap_or_else(|e| {
                    panic!("client onResourceStart failed for '{}': {e}", bundle.name())
                });
        }
    }

    // Tick both server and client VMs to ensure 0 runtime/watchdog errors.
    server_rt.tick(33, &host_server).expect("server tick");
    client_rt.tick(33, &host_client).expect("client tick");

    // Exercise client notification events cleanly (graceful `if ShowNotification then ... end` path).
    client_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:ui:shopZoneChanged".to_owned(),
                source: Some(PlayerId(0)),
                args: vec![
                    ScriptValue::Str("downtown_clothing_1".to_owned()),
                    ScriptValue::Str("clothing".to_owned()),
                ],
            },
            &host_client,
        )
        .expect("client shopZoneChanged event");
    client_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:chat:appearanceRejected".to_owned(),
                source: Some(PlayerId(0)),
                args: vec![ScriptValue::Str("RP-locked character".to_owned())],
            },
            &host_client,
        )
        .expect("client appearanceRejected event");
    assert_eq!(
        client_rt
            .call_export(
                "americasm-chat",
                "getChatHistoryCount",
                vec![],
                &host_client
            )
            .expect("chat history count"),
        ScriptValue::Int(1)
    );

    for &res_name in ALL_CORE_RESOURCES {
        assert!(
            server_rt.metrics(res_name).is_some(),
            "server metrics missing for {res_name}"
        );
        assert!(
            client_rt.metrics(res_name).is_some(),
            "client metrics missing for {res_name}"
        );
    }
}

#[test]
fn core_resource_pack_gameplay_and_security_invariants() {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let host = InMemoryHostApi::new();
    host.set_shop_zones(sample_shop_zones());
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());

    for &res_name in ALL_CORE_RESOURCES {
        let bundles = catalog.start_with_deps(res_name).expect("start resource");
        for bundle in bundles {
            rt.load_resource(&bundle, &host).expect("load resource");
            rt.dispatch_event(
                &ScriptEvent {
                    name: "onResourceStart".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(bundle.name().to_owned())],
                },
                &host,
            )
            .expect("onResourceStart");
        }
    }

    let p1 = PlayerId(1);
    let p2 = PlayerId(2);
    host.set_player_identifier(p1, "cta:11111111111111111111111111111111".to_owned());
    host.set_player_identifier(p2, "cta:22222222222222222222222222222222".to_owned());
    let mut coords = BTreeMap::new();
    coords.insert(p1, [-5361.0_f32, 3481.0, 66.8]); // At Downtown (outside clothing shop)
    coords.insert(p2, [-5333.0_f32, 3481.0, 66.8]); // Inside Downtown Boutique
    host.set_player_snapshot(coords.clone());
    let coords_hm: HashMap<PlayerId, [f32; 3]> = coords.into_iter().collect();
    rt.sync_host_cache(coords_hm.clone(), std::iter::empty());

    // Grant p1 admin group in americasm-permissions for restricted admin command tests (SEC-07).
    assert_eq!(
        rt.call_export(
            "americasm-permissions",
            "SetGroup",
            vec![ScriptValue::Int(1), ScriptValue::Str("admin".to_owned())],
            &host,
        )
        .expect("SetGroup admin"),
        ScriptValue::Bool(true)
    );

    // 1. americasm-spawnmanager: 4 walked Harbor spawns + ServerRespawn handler
    let spawns = rt
        .call_export("americasm-spawnmanager", "getSpawnPoints", vec![], &host)
        .expect("getSpawnPoints");
    let ScriptValue::Array(spawn_arr) = spawns else {
        panic!("expected spawn array");
    };
    assert!(spawn_arr.len() >= 4, "expected multi-location spawns");

    let _ = host.drain_outbound_events();
    // Server-originated authoritative ServerRespawn (source: None)
    rt.dispatch_event(
        &ScriptEvent {
            name: "ServerRespawn".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Int(1),
                ScriptValue::Str("harbor_plaza".to_owned()),
            ],
        },
        &host,
    )
    .expect("ServerRespawn");
    let evs = host.drain_outbound_events();
    assert!(
        evs.iter().any(
            |e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:spawn:ServerRespawn")
        ),
        "expected ServerRespawn client directive"
    );

    // Client-originated requestRespawn while alive MUST be rejected (SEC-12).
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:spawn:requestRespawn".to_owned(),
            source: Some(p1),
            args: vec![ScriptValue::Str("vice_docks".to_owned())],
        },
        &host,
    )
    .expect("requestRespawn while alive");
    let evs = host.drain_outbound_events();
    assert!(
        !evs.iter().any(
            |e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:spawn:ServerRespawn")
        ),
        "requestRespawn while alive must be rejected"
    );

    // After playerDied marks spawn:alive=false (and not downed in americasm-death-respawn), requestRespawn succeeds once.
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDied".to_owned(),
            source: Some(p1),
            args: vec![ScriptValue::Int(1)],
        },
        &host,
    )
    .expect("playerDied");
    rt.sync_host_cache(
        coords_hm.clone(),
        vec![(
            BagTarget::Player(p1),
            "spawn:alive".to_owned(),
            BagValue::Bool(false),
        )],
    );
    let _ = host.drain_outbound_events();
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:spawn:requestRespawn".to_owned(),
            source: Some(p1),
            args: vec![ScriptValue::Str("vice_docks".to_owned())],
        },
        &host,
    )
    .expect("requestRespawn after death");
    let evs = host.drain_outbound_events();
    assert!(
        evs.iter().any(
            |e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:spawn:ServerRespawn")
        ),
        "expected ServerRespawn client directive from requestRespawn after death"
    );

    // 2. americasm-chat: /me, /do, /ooc, /players, /id, /pos & explicit /appearance RP-lock rejection
    let _ = host.drain_outbound_events();
    assert!(
        rt.dispatch_command(p1, "appearance", &[], "/appearance", &host)
            .expect("/appearance")
    );
    let evs = host.drain_outbound_events();
    assert!(
        evs.iter().any(|e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:chat:appearanceRejected")),
        "/appearance must emit RP-lock rejection event"
    );
    assert!(
        evs.iter().any(|e| matches!(
            e,
            OutboundEvent::Client { name, args, .. }
            if name == "cta:ui:chatMessage"
                && args.iter().any(|a| matches!(a, ScriptValue::Str(s) if s.contains("RP-LOCK")))
        )),
        "/appearance must send RP-LOCK chat message"
    );

    for (cmd, args) in [
        ("me", vec!["checks".to_owned(), "watch".to_owned()]),
        ("do", vec!["engine".to_owned(), "idles".to_owned()]),
        ("ooc", vec!["hello".to_owned()]),
        ("players", vec![]),
        ("id", vec![]),
        ("pos", vec![]),
    ] {
        assert!(
            rt.dispatch_command(p1, cmd, &args, cmd, &host)
                .unwrap_or_else(|e| panic!("/{cmd} failed: {e}")),
            "/{cmd} must be registered"
        );
    }

    // 3. americasm-admin: all 9 restricted commands registered with restricted=true
    let cmds = host.commands();
    for expected in [
        "tp", "bring", "freeze", "kick", "ban", "givecash", "time", "weather", "announce",
    ] {
        let found = cmds
            .iter()
            .find(|c| c.resource == "americasm-admin" && c.name == expected)
            .unwrap_or_else(|| panic!("missing restricted admin command '/{expected}'"));
        assert!(
            found.restricted,
            "admin command '/{expected}' must be restricted"
        );
    }
    // Non-admin player MUST be denied restricted admin commands (`SEC-07`)!
    assert!(matches!(
        rt.dispatch_command(p2, "weather", &["RAIN".to_owned()], "/weather RAIN", &host),
        Err(americasm_scripting::ScriptError::PermissionDenied(_))
    ));
    assert!(
        rt.dispatch_command_checked(
            p1,
            true,
            "weather",
            &["RAIN".to_owned()],
            "/weather RAIN",
            &host
        )
        .expect("/weather")
    );
    assert!(
        rt.dispatch_command_checked(
            p1,
            true,
            "time",
            &["18".to_owned(), "30".to_owned()],
            "/time 18 30",
            &host
        )
        .expect("/time")
    );
    assert!(
        rt.dispatch_command_checked(
            p1,
            true,
            "freeze",
            &["2".to_owned(), "on".to_owned()],
            "/freeze 2 on",
            &host
        )
        .expect("/freeze")
    );
    assert!(
        rt.dispatch_command_checked(
            p1,
            true,
            "announce",
            &["Event".to_owned(), "now!".to_owned()],
            "/announce Event now!",
            &host
        )
        .expect("/announce")
    );

    // 4. americasm-shops: enforce GetShopZones() proximity + RP lock + economy balance
    // 4a. Player 1 is OUTSIDE Clothing zone -> rejected
    let res_outside = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("outfit_street".to_owned()),
            ],
            &host,
        )
        .expect("purchase outside");
    assert_purchase_ok(&res_outside, false);

    // 4b. Player 2 is INSIDE Clothing zone, but NOT RP-locked -> rejected
    let res_unlocked = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Str("outfit_street".to_owned()),
            ],
            &host,
        )
        .expect("purchase unlocked");
    assert_purchase_ok(&res_unlocked, false);

    // 4c. Give Player 2 RP lock (`character:appearance`) + insufficient authoritative cash ($50 < $150) -> rejected
    rt.sync_host_cache(
        coords_hm.clone(),
        vec![(
            BagTarget::Player(p2),
            "character:appearance".to_owned(),
            BagValue::Str(r#"{"first":"Sam","last":"Morgan","locked":true}"#.to_owned()),
        )],
    );
    let set_broke = rt
        .call_export(
            "americasm-economy",
            "SetMoney",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Str("cash".to_owned()),
                ScriptValue::Int(50),
            ],
            &host,
        )
        .expect("set cash 50");
    assert_purchase_ok(&set_broke, true);
    // Shops pay by card when cash is short (3.0.0), so empty the bank too for the broke case.
    rt.call_export(
        "americasm-economy",
        "SetMoney",
        vec![
            ScriptValue::Int(2),
            ScriptValue::Str("bank".to_owned()),
            ScriptValue::Int(0),
        ],
        &host,
    )
    .expect("set bank 0");
    let res_broke = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Str("outfit_street".to_owned()),
            ],
            &host,
        )
        .expect("purchase insufficient funds");
    assert_purchase_ok(&res_broke, false);

    // 4d. Give Player 2 $500 authoritative cash -> purchase succeeds and debits $150!
    let set_rich = rt
        .call_export(
            "americasm-economy",
            "SetMoney",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Str("cash".to_owned()),
                ScriptValue::Int(500),
            ],
            &host,
        )
        .expect("set cash 500");
    assert_purchase_ok(&set_rich, true);
    let res_ok = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Str("outfit_street".to_owned()),
            ],
            &host,
        )
        .expect("purchase valid");
    assert_purchase_ok(&res_ok, true);
    // Styling is charged once the server has applied the change (the new look appears).
    rt.sync_host_cache(
        coords_hm.clone(),
        vec![(
            BagTarget::Player(p2),
            "character:appearance".to_owned(),
            BagValue::Str(r#"{"first":"Sam","last":"Morgan","locked":true,"top":[4,0]}"#.to_owned()),
        )],
    );
    rt.tick(600, &host).expect("confirm styling order");
    assert_eq!(
        rt.call_export(
            "americasm-economy",
            "GetMoney",
            vec![ScriptValue::Int(2), ScriptValue::Str("cash".to_owned())],
            &host,
        )
        .expect("cash after shop"),
        ScriptValue::Int(350)
    );

    // 5. americasm-vehicles: spawn (/veh), lock (/vlock), seat enforcement, despawn (/dv)
    assert!(
        rt.dispatch_command(p1, "veh", &["cheetah".to_owned()], "/veh cheetah", &host)
            .expect("/veh")
    );
    assert_eq!(
        rt.call_export("americasm-vehicles", "getActiveVehicleCount", vec![], &host)
            .expect("veh count"),
        ScriptValue::Int(1)
    );
    let veh_info = rt
        .call_export(
            "americasm-vehicles",
            "getPlayerVehicle",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("getPlayerVehicle");
    let net_id = match veh_info {
        ScriptValue::Map(m) => match m.get("id") {
            Some(ScriptValue::Int(id)) => *id,
            other => panic!("unexpected vehicle id: {other:?}"),
        },
        other => panic!("unexpected vehicle map: {other:?}"),
    };

    // Mirror the host accepting /veh in this in-memory fixture.
    rt.track_spawned_vehicle(
        "americasm-vehicles",
        americasm_proto::NetEntityId(u32::try_from(net_id).unwrap()),
        [-5361.0, 3485.8, 67.15],
        0,
    );

    // Lock vehicle -> non-owner cannot enter seat 1
    assert!(
        rt.dispatch_command(p1, "vlock", &[], "/vlock", &host)
            .expect("/vlock")
    );
    assert_eq!(
        rt.call_export(
            "americasm-vehicles",
            "isVehicleLocked",
            vec![ScriptValue::Int(net_id)],
            &host
        )
        .expect("isLocked"),
        ScriptValue::Bool(true)
    );
    let locked_seat = rt
        .call_export(
            "americasm-vehicles",
            "enterSeat",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Int(net_id),
                ScriptValue::Int(1),
            ],
            &host,
        )
        .expect("enter locked seat");
    assert_purchase_ok(&locked_seat, false);

    // Unlock vehicle -> distant non-owner (28m away) is rejected by 15m proximity check (SEC-33),
    // then moving within 15m allows entering seat 1 cleanly.
    assert!(
        rt.dispatch_command(p1, "vlock", &[], "/vlock", &host)
            .expect("/vlock unlock")
    );
    let far_seat = rt
        .call_export(
            "americasm-vehicles",
            "enterSeat",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Int(net_id),
                ScriptValue::Int(1),
            ],
            &host,
        )
        .expect("enter unlocked seat too far");
    assert_purchase_ok(&far_seat, false);

    let mut near_coords = BTreeMap::new();
    near_coords.insert(p1, [-5361.0_f32, 3481.0, 66.8]);
    near_coords.insert(p2, [-5358.0_f32, 3481.0, 66.8]); // 3m away
    host.set_player_snapshot(near_coords.clone());
    rt.sync_host_cache(near_coords.into_iter().collect(), std::iter::empty());
    let unlocked_seat = rt
        .call_export(
            "americasm-vehicles",
            "enterSeat",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Int(net_id),
                ScriptValue::Int(1),
            ],
            &host,
        )
        .expect("enter unlocked seat");
    assert_purchase_ok(&unlocked_seat, true);

    // Despawn via public player /dv (no longer shadowed by americasm-admin-menu!) -> active count returns to 0
    assert!(
        rt.dispatch_command(p1, "dv", &[], "/dv", &host)
            .expect("/dv")
    );
    assert_eq!(
        rt.call_export("americasm-vehicles", "getActiveVehicleCount", vec![], &host)
            .expect("veh count after dv"),
        ScriptValue::Int(0)
    );
}

fn assert_purchase_ok(val: &ScriptValue, expected: bool) {
    match val {
        ScriptValue::Map(m) => {
            assert_eq!(
                m.get("ok"),
                Some(&ScriptValue::Bool(expected)),
                "unexpected result map: {m:?}"
            );
        }
        other => panic!("expected map with 'ok' field, got {other:?}"),
    }
}

#[test]
fn modular_addon_resources_e2e_callbacks_economy_perms_creator_voice() {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let server_host = InMemoryHostApi::new();
    let client_host = InMemoryHostApi::new();
    let mut server_rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let mut client_rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());

    let addons = [
        "americasm-lib",
        "americasm-permissions",
        "americasm-economy",
        "americasm-character-creator",
        "americasm-voice-ui",
    ];
    for res_name in addons {
        let bundles = catalog.start_with_deps(res_name).expect("start addon");
        for bundle in bundles {
            server_rt
                .load_resource(&bundle, &server_host)
                .expect("server load");
            client_rt
                .load_resource(&bundle, &client_host)
                .expect("client load");
            let start_ev = ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(bundle.name().to_owned())],
            };
            server_rt
                .dispatch_event(&start_ev, &server_host)
                .expect("server start");
            client_rt
                .dispatch_event(&start_ev, &client_host)
                .expect("client start");
        }
    }

    let p1 = PlayerId(1);
    let p2 = PlayerId(2);
    server_host.set_player_identifier(p1, "cta:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned());
    server_host.set_player_identifier(p2, "cta:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned());
    let mut online_coords = BTreeMap::new();
    online_coords.insert(p1, [-5361.0_f32, 3481.0, 66.8]);
    // Within the 3 m cash hand-over range.
    online_coords.insert(p2, [-5359.0_f32, 3481.0, 66.8]);
    server_host.set_player_snapshot(online_coords.clone());
    server_rt.sync_host_cache(online_coords.into_iter().collect(), std::iter::empty());

    // 1. americasm-lib: Client->Server->Client async callback roundtrip + [E] interaction zone helper
    let _ = client_host.drain_outbound_events();
    let req_id_val = client_rt
        .call_export(
            "americasm-lib",
            "TriggerCallback",
            vec![ScriptValue::Str("cta:lib:serverInfo".to_owned())],
            &client_host,
        )
        .expect("TriggerCallback");
    let ScriptValue::Int(req_id) = req_id_val else {
        panic!("expected integer req_id, got {req_id_val:?}");
    };
    assert!(req_id >= 1);

    let client_evs = client_host.drain_outbound_events();
    let req_ev = client_evs
        .into_iter()
        .find_map(|e| match e {
            OutboundEvent::Server { name, args, .. } if name == "cta:lib:callbackRequest" => {
                Some(args)
            }
            _ => None,
        })
        .expect("expected cta:lib:callbackRequest server event");

    let _ = server_host.drain_outbound_events();
    server_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:lib:callbackRequest".to_owned(),
                source: Some(p1),
                args: req_ev,
            },
            &server_host,
        )
        .expect("server handle callbackRequest");

    let srv_evs = server_host.drain_outbound_events();
    let resp_args = srv_evs
        .into_iter()
        .find_map(|e| match e {
            OutboundEvent::Client { name, args, .. } if name == "cta:lib:callbackResponse" => {
                Some(args)
            }
            _ => None,
        })
        .expect("expected cta:lib:callbackResponse client event");

    client_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:lib:callbackResponse".to_owned(),
                source: Some(PlayerId(0)),
                args: resp_args,
            },
            &client_host,
        )
        .expect("client handle callbackResponse");

    let cb_res = client_rt
        .call_export(
            "americasm-lib",
            "GetCallbackResult",
            vec![ScriptValue::Int(req_id)],
            &client_host,
        )
        .expect("GetCallbackResult");
    assert_purchase_ok(&cb_res, true);

    assert_eq!(
        client_rt
            .call_export(
                "americasm-lib",
                "RegisterInteractZone",
                vec![
                    ScriptValue::Str("harbor_atm".to_owned()),
                    ScriptValue::Float(10.0),
                    ScriptValue::Float(20.0),
                    ScriptValue::Float(5.0),
                    ScriptValue::Float(3.0),
                    ScriptValue::Str("[E] Open ATM".to_owned()),
                    ScriptValue::Str("harbor:openAtm".to_owned()),
                ],
                &client_host,
            )
            .expect("RegisterInteractZone"),
        ScriptValue::Bool(true)
    );
    let near = client_rt
        .call_export(
            "americasm-lib",
            "FindNearestZone",
            vec![
                ScriptValue::Float(11.0),
                ScriptValue::Float(20.0),
                ScriptValue::Float(5.0),
            ],
            &client_host,
        )
        .expect("FindNearestZone near");
    assert!(
        matches!(near, ScriptValue::Map(m) if m.get("id") == Some(&ScriptValue::Str("harbor_atm".to_owned())))
    );
    let far = client_rt
        .call_export(
            "americasm-lib",
            "FindNearestZone",
            vec![
                ScriptValue::Float(500.0),
                ScriptValue::Float(500.0),
                ScriptValue::Float(5.0),
            ],
            &client_host,
        )
        .expect("FindNearestZone far");
    assert_eq!(far, ScriptValue::Null);

    // 2. americasm-economy: multi-account ledger (cash, bank, custom 'crypto'), /pay, /givemoney, /setmoney, paychecks
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("cash".to_owned())],
                &server_host,
            )
            .expect("GetMoney cash"),
        ScriptValue::Int(500)
    );
    let add_crypto = server_rt
        .call_export(
            "americasm-economy",
            "AddMoney",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("crypto".to_owned()),
                ScriptValue::Int(42),
            ],
            &server_host,
        )
        .expect("AddMoney crypto");
    assert_purchase_ok(&add_crypto, true);
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("crypto".to_owned())],
                &server_host,
            )
            .expect("GetMoney crypto"),
        ScriptValue::Int(42)
    );

    assert!(
        server_rt
            .dispatch_command(p2, "balance", &[], "/balance", &server_host)
            .expect("/balance")
    );
    assert!(
        server_rt
            .dispatch_command(
                p1,
                "pay",
                &["2".to_owned(), "200".to_owned(), "cash".to_owned()],
                "/pay 2 200 cash",
                &server_host,
            )
            .expect("/pay")
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("cash".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Int(300)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(2), ScriptValue::Str("cash".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Int(700)
    );
    let overdraw = server_rt
        .call_export(
            "americasm-economy",
            "TransferMoney",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Int(2),
                ScriptValue::Str("cash".to_owned()),
                ScriptValue::Int(99_999),
            ],
            &server_host,
        )
        .unwrap();
    assert_purchase_ok(&overdraw, false);

    // Adversarial NaN / Inf checks: `/pay 2 nan`, `/pay nan 10`, `/pay 2 inf` must NEVER corrupt balances or panic!
    for (args, raw) in [
        (vec!["2".to_owned(), "nan".to_owned()], "/pay 2 nan"),
        (vec!["nan".to_owned(), "10".to_owned()], "/pay nan 10"),
        (vec!["2".to_owned(), "inf".to_owned()], "/pay 2 inf"),
        (vec!["2".to_owned(), "-inf".to_owned()], "/pay 2 -inf"),
    ] {
        assert!(
            server_rt
                .dispatch_command(p1, "pay", &args, raw, &server_host)
                .unwrap_or_else(|e| panic!("adversarial '{raw}' must not error: {e}"))
        );
    }
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("cash".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Int(300)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(2), ScriptValue::Str("cash".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Int(700)
    );

    // Non-admin player MUST be denied restricted `/givemoney` (`SEC-07`)!
    assert!(matches!(
        server_rt.dispatch_command(
            p2,
            "givemoney",
            &["2".to_owned(), "savings".to_owned(), "1000".to_owned()],
            "/givemoney 2 savings 1000",
            &server_host,
        ),
        Err(americasm_scripting::ScriptError::PermissionDenied(_))
    ));
    // Grant p1 admin group before running restricted /givemoney & /setmoney (SEC-07 defense-in-depth).
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "SetGroup",
                vec![ScriptValue::Int(1), ScriptValue::Str("admin".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert!(
        server_rt
            .dispatch_command_checked(
                p1,
                true,
                "givemoney",
                &["2".to_owned(), "savings".to_owned(), "1000".to_owned()],
                "/givemoney 2 savings 1000",
                &server_host,
            )
            .expect("/givemoney")
    );
    assert!(
        server_rt
            .dispatch_command_checked(
                p1,
                true,
                "setmoney",
                &["2".to_owned(), "savings".to_owned(), "2500".to_owned()],
                "/setmoney 2 savings 2500",
                &server_host,
            )
            .expect("/setmoney")
    );
    // Reset p1 back to default "user" group before section 3 tests default-user ACE behavior.
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "SetGroup",
                vec![ScriptValue::Int(1), ScriptValue::Str("user".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(2), ScriptValue::Str("savings".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Int(2500)
    );
    let paid_count = server_rt
        .call_export("americasm-economy", "RunPaychecks", vec![], &server_host)
        .expect("RunPaychecks");
    assert_eq!(paid_count, ScriptValue::Int(2));
    assert_eq!(
        server_rt
            .call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("bank".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Int(5250)
    );

    // 3. americasm-permissions: ACE hierarchy, wildcards, multi-principal & explicit deny override
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("chat.basic".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("admin.kick".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(false)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "SetGroup",
                vec![ScriptValue::Int(1), ScriptValue::Str("mod".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("admin.kick".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("admin.ban".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(false)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "SetGroup",
                vec![ScriptValue::Int(1), ScriptValue::Str("admin".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "AddPrincipal",
                vec![ScriptValue::Int(1), ScriptValue::Str("police".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("job.police".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("admin.ban".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "DenyPermission",
                vec![
                    ScriptValue::Str("player:1".to_owned()),
                    ScriptValue::Str("admin.ban".to_owned()),
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("admin.ban".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(false)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "SetGroup",
                vec![ScriptValue::Int(2), ScriptValue::Str("owner".to_owned())],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        server_rt
            .call_export(
                "americasm-permissions",
                "IsAllowed",
                vec![
                    ScriptValue::Int(2),
                    ScriptValue::Str("custom.anything".to_owned())
                ],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );

    // 4. americasm-character-creator: RP lock, JSON-injection rejection, admin enable/disable toggle, starter grant
    let begin_ok = server_rt
        .call_export(
            "americasm-character-creator",
            "BeginCreator",
            vec![ScriptValue::Int(1)],
            &server_host,
        )
        .expect("BeginCreator");
    assert_purchase_ok(&begin_ok, true);

    // Reject JSON-injection payloads in pedModel and character name!
    let bad_model = server_rt
        .call_export(
            "americasm-character-creator",
            "CompleteCreator",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("Alex".to_owned()),
                ScriptValue::Str("Vega".to_owned()),
                ScriptValue::Str(r#"human","locked":false,"x":""#.to_owned()),
            ],
            &server_host,
        )
        .expect("CompleteCreator bad model");
    assert_purchase_ok(&bad_model, false);

    let bad_name = server_rt
        .call_export(
            "americasm-character-creator",
            "CompleteCreator",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("Alex\"Inject".to_owned()),
                ScriptValue::Str("Vega".to_owned()),
                ScriptValue::Str("human_a".to_owned()),
            ],
            &server_host,
        )
        .expect("CompleteCreator bad name");
    assert_purchase_ok(&bad_name, false);

    // The creator never forges the lock: without the server character store's record it refuses.
    let no_record = server_rt
        .call_export(
            "americasm-character-creator",
            "CompleteCreator",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("Alex".to_owned()),
                ScriptValue::Str("Vega".to_owned()),
                ScriptValue::Str("human_a".to_owned()),
            ],
            &server_host,
        )
        .expect("CompleteCreator without record");
    assert_purchase_ok(&no_record, false);
    server_rt.sync_host_cache(
        [
            (PlayerId(1), [-5361.0_f32, 3481.0, 66.8]),
            (PlayerId(2), [-5355.0_f32, 3481.0, 66.8]),
        ]
        .into_iter()
        .collect(),
        [(
            BagTarget::Player(PlayerId(1)),
            "character:appearance".to_owned(),
            BagValue::Str(r#"{"first":"Alex","last":"Vega","model":"0x0000000000000001"}"#.to_owned()),
        )],
    );
    let done_ok = server_rt
        .call_export(
            "americasm-character-creator",
            "CompleteCreator",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("Alex".to_owned()),
                ScriptValue::Str("Vega".to_owned()),
                ScriptValue::Str("human_a".to_owned()),
            ],
            &server_host,
        )
        .expect("CompleteCreator");
    assert_purchase_ok(&done_ok, true);
    assert_eq!(
        server_rt
            .call_export(
                "americasm-character-creator",
                "IsCharacterLocked",
                vec![ScriptValue::Int(1)],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(true)
    );
    // Second creator attempt MUST be rejected (permanent RP lock)!
    let second_try = server_rt
        .call_export(
            "americasm-character-creator",
            "BeginCreator",
            vec![ScriptValue::Int(1)],
            &server_host,
        )
        .expect("BeginCreator locked");
    assert_purchase_ok(&second_try, false);

    // Admin toggle disable/re-enable
    assert_eq!(
        server_rt
            .call_export(
                "americasm-character-creator",
                "SetEnabled",
                vec![ScriptValue::Bool(false)],
                &server_host,
            )
            .unwrap(),
        ScriptValue::Bool(false)
    );
    let disabled_try = server_rt
        .call_export(
            "americasm-character-creator",
            "BeginCreator",
            vec![ScriptValue::Int(2)],
            &server_host,
        )
        .unwrap();
    assert_purchase_ok(&disabled_try, false);

    // 5. americasm-voice-ui: /radio, /voicerange, and client F11 keybind range cycling
    assert!(
        server_rt
            .dispatch_command(p1, "radio", &["911".to_owned()], "/radio 911", &server_host)
            .expect("/radio 911")
    );
    assert!(
        server_rt
            .dispatch_command(
                p1,
                "voicerange",
                &["shout".to_owned()],
                "/voicerange shout",
                &server_host
            )
            .expect("/voicerange shout")
    );
    let vst = server_rt
        .call_export(
            "americasm-voice-ui",
            "GetPlayerVoiceState",
            vec![ScriptValue::Int(1)],
            &server_host,
        )
        .expect("GetPlayerVoiceState");
    let ScriptValue::Map(vmap) = vst else {
        panic!("expected voice state map");
    };
    assert_eq!(vmap.get("radioFreq"), Some(&ScriptValue::Int(911)));
    assert_eq!(
        vmap.get("rangeId"),
        Some(&ScriptValue::Str("shout".to_owned()))
    );
    assert_eq!(vmap.get("meters"), Some(&ScriptValue::Int(30)));

    assert!(
        server_rt
            .dispatch_command(p1, "radio", &["off".to_owned()], "/radio off", &server_host)
            .expect("/radio off")
    );
    let vst_off = server_rt
        .call_export(
            "americasm-voice-ui",
            "GetPlayerVoiceState",
            vec![ScriptValue::Int(1)],
            &server_host,
        )
        .unwrap();
    let ScriptValue::Map(vmap_off) = vst_off else {
        panic!("expected voice state map");
    };
    assert_eq!(vmap_off.get("radioFreq"), Some(&ScriptValue::Int(0)));

    // Client F11 range cycle: Normal -> Shout -> Whisper
    assert!(
        client_rt
            .dispatch_command(
                p1,
                "+americasm_voice_range",
                &[],
                "+americasm_voice_range",
                &client_host
            )
            .expect("+americasm_voice_range 1")
    );
    let hud1 = client_rt
        .call_export(
            "americasm-voice-ui",
            "GetVoiceHudState",
            vec![],
            &client_host,
        )
        .unwrap();
    let ScriptValue::Map(hmap1) = hud1 else {
        panic!("expected hud map");
    };
    assert_eq!(
        hmap1.get("range_id"),
        Some(&ScriptValue::Str("shout".to_owned()))
    );
    assert!(
        client_rt
            .dispatch_command(
                p1,
                "+americasm_voice_range",
                &[],
                "+americasm_voice_range",
                &client_host
            )
            .expect("+americasm_voice_range 2")
    );
    let hud2 = client_rt
        .call_export(
            "americasm-voice-ui",
            "GetVoiceHudState",
            vec![],
            &client_host,
        )
        .unwrap();
    let ScriptValue::Map(hmap2) = hud2 else {
        panic!("expected hud map");
    };
    assert_eq!(
        hmap2.get("range_id"),
        Some(&ScriptValue::Str("whisper".to_owned()))
    );
}

#[derive(Default)]
struct MockEconomyBridge {
    balances: Mutex<HashMap<(u16, String), i64>>,
}

impl MockEconomyBridge {
    fn seed(&self, pid: u16, account: &str, amount: i64) {
        self.balances
            .lock()
            .unwrap()
            .insert((pid, account.to_owned()), amount);
    }
}

impl EconomyBridge for MockEconomyBridge {
    fn get_money(&self, player_id: PlayerId, account: &str) -> Result<i64, String> {
        Ok(*self
            .balances
            .lock()
            .unwrap()
            .get(&(player_id.0, account.to_owned()))
            .unwrap_or(&0))
    }

    fn set_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String> {
        self.balances
            .lock()
            .unwrap()
            .insert((player_id.0, account.to_owned()), amount);
        Ok(amount)
    }

    fn add_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
        let mut guard = self.balances.lock().unwrap();
        let entry = guard.entry((player_id.0, account.to_owned())).or_insert(0);
        *entry = entry
            .checked_add(delta)
            .ok_or_else(|| "overflow".to_owned())?;
        Ok(*entry)
    }

    fn remove_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
        let mut guard = self.balances.lock().unwrap();
        let entry = guard.entry((player_id.0, account.to_owned())).or_insert(0);
        if *entry < delta {
            return Err("insufficient funds".to_owned());
        }
        *entry -= delta;
        Ok(*entry)
    }

    fn transfer_money(
        &self,
        from: PlayerId,
        to: PlayerId,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), String> {
        let mut guard = self.balances.lock().unwrap();
        let from_bal = *guard.get(&(from.0, account.to_owned())).unwrap_or(&0);
        if from_bal < amount {
            return Err("insufficient funds".to_owned());
        }
        let to_bal = *guard.get(&(to.0, account.to_owned())).unwrap_or(&0);
        let next_from = from_bal - amount;
        let next_to = to_bal + amount;
        guard.insert((from.0, account.to_owned()), next_from);
        guard.insert((to.0, account.to_owned()), next_to);
        Ok((next_from, next_to))
    }
}

#[derive(Clone, Debug)]
struct StoredGarageVehicle {
    plate: String,
    owner_cta_id: String,
    model: String,
    garage_id: String,
    stored: i64,
    locked: i64,
}

#[derive(Default)]
struct MockResourceDb {
    inv_items: Mutex<BTreeMap<(String, String), i64>>,
    garage_vehicles: Mutex<BTreeMap<String, StoredGarageVehicle>>,
    creator_grants: Mutex<BTreeMap<String, (String, String, i64)>>,
    created_tables: Mutex<Vec<String>>,
    /// Saved job per owner identity (americasm-jobs-starter).
    jobs: Mutex<BTreeMap<String, String>>,
    /// Owners whose inventory row writes fail (simulated database error).
    failing_inventory_owners: Mutex<Vec<String>>,
    fail_inventory_init: Mutex<bool>,
    fail_inventory_read: Mutex<bool>,
    /// When set, garage row UPDATEs fail.
    fail_garage_updates: Mutex<bool>,
    garage_insert_result: Mutex<Option<Result<u64, String>>>,
}

impl DbBridge for MockResourceDb {
    fn query(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, String> {
        if resource == "americasm-inventory" && sql.contains("res_americasm_inventory_items") {
            if *self.fail_inventory_read.lock().unwrap() {
                return Err("simulated inventory read timeout".to_owned());
            }
            let Some(DbValue::Text(owner_cta_id)) = params.first() else {
                return Err("expected owner_cta_id text param".to_owned());
            };
            let guard = self.inv_items.lock().unwrap();
            let mut rows = Vec::new();
            for ((row_owner, item_id), qty) in guard.iter() {
                if row_owner == owner_cta_id {
                    rows.push(vec![
                        ("item_id".to_owned(), DbValue::Text(item_id.clone())),
                        ("qty".to_owned(), DbValue::Int(*qty)),
                    ]);
                }
            }
            return Ok(rows);
        }
        if resource == "americasm-garage" && sql.contains("res_americasm_garage_vehicles") {
            let guard = self.garage_vehicles.lock().unwrap();
            if sql.contains("WHERE plate = ?") {
                let Some(DbValue::Text(plate)) = params.first() else {
                    return Err("expected plate text param".to_owned());
                };
                if let Some(v) = guard.get(plate) {
                    return Ok(vec![vec![(
                        "owner_cta_id".to_owned(),
                        DbValue::Text(v.owner_cta_id.clone()),
                    )]]);
                }
                return Ok(Vec::new());
            }
            if sql.contains("WHERE owner_cta_id = ?") {
                let Some(DbValue::Text(owner)) = params.first() else {
                    return Err("expected owner_cta_id text param".to_owned());
                };
                let mut rows = Vec::new();
                for v in guard.values().filter(|v| v.owner_cta_id == *owner) {
                    rows.push(vec![
                        ("plate".to_owned(), DbValue::Text(v.plate.clone())),
                        (
                            "owner_cta_id".to_owned(),
                            DbValue::Text(v.owner_cta_id.clone()),
                        ),
                        ("model".to_owned(), DbValue::Text(v.model.clone())),
                        ("garage_id".to_owned(), DbValue::Text(v.garage_id.clone())),
                        ("stored".to_owned(), DbValue::Int(v.stored)),
                        ("locked".to_owned(), DbValue::Int(v.locked)),
                    ]);
                }
                return Ok(rows);
            }
        }
        if resource == "americasm-character-creator"
            && sql.contains("res_americasm_character_creator_grants")
        {
            let Some(DbValue::Text(owner_cta_id)) = params.first() else {
                return Err("expected owner_cta_id text param".to_owned());
            };
            let guard = self.creator_grants.lock().unwrap();
            if let Some((full_name, model, granted_at)) = guard.get(owner_cta_id) {
                return Ok(vec![vec![
                    (
                        "owner_cta_id".to_owned(),
                        DbValue::Text(owner_cta_id.clone()),
                    ),
                    ("full_name".to_owned(), DbValue::Text(full_name.clone())),
                    ("model".to_owned(), DbValue::Text(model.clone())),
                    ("granted_at".to_owned(), DbValue::Int(*granted_at)),
                ]]);
            }
            return Ok(Vec::new());
        }
        if resource == "americasm-jobs-starter" && sql.contains("res_americasm_jobs_starter_jobs") {
            let Some(DbValue::Text(owner_cta_id)) = params.first() else {
                return Err("expected owner_cta_id text param".to_owned());
            };
            return Ok(self
                .jobs
                .lock()
                .unwrap()
                .get(owner_cta_id)
                .map(|job| vec![vec![("job".to_owned(), DbValue::Text(job.clone()))]])
                .unwrap_or_default());
        }
        Err(format!("unsupported mock query for {resource}: {sql}"))
    }

    fn execute(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<u64, String> {
        let up = sql.trim().to_ascii_uppercase();
        if up.starts_with("CREATE TABLE") {
            if resource == "americasm-inventory" && *self.fail_inventory_init.lock().unwrap() {
                return Err("simulated inventory initialization failure".to_owned());
            }
            self.created_tables
                .lock()
                .unwrap()
                .push(format!("{resource}:{sql}"));
            return Ok(0);
        }
        if resource == "americasm-inventory"
            && sql.contains("res_americasm_inventory_items")
            && let Some(DbValue::Text(owner)) = params.first()
            && self.failing_inventory_owners.lock().unwrap().contains(owner)
        {
            return Err("simulated inventory write failure".to_owned());
        }
        if resource == "americasm-garage"
            && up.starts_with("UPDATE")
            && *self.fail_garage_updates.lock().unwrap()
        {
            return Err("simulated garage write failure".to_owned());
        }
        if resource == "americasm-jobs-starter"
            && sql.contains("res_americasm_jobs_starter_jobs")
            && up.starts_with("INSERT")
        {
            let [DbValue::Text(owner), DbValue::Text(job)] = params else {
                return Err("invalid job insert params".to_owned());
            };
            self.jobs.lock().unwrap().insert(owner.clone(), job.clone());
            return Ok(1);
        }
        if resource == "americasm-inventory" && sql.contains("res_americasm_inventory_items") {
            if up.starts_with("INSERT") {
                let [DbValue::Text(owner), DbValue::Text(item), DbValue::Int(qty)] = params else {
                    return Err("invalid inventory insert params".to_owned());
                };
                self.inv_items
                    .lock()
                    .unwrap()
                    .insert((owner.clone(), item.clone()), *qty);
                return Ok(1);
            }
            if up.starts_with("DELETE") {
                let [DbValue::Text(owner), DbValue::Text(item)] = params else {
                    return Err("invalid inventory delete params".to_owned());
                };
                let removed = self
                    .inv_items
                    .lock()
                    .unwrap()
                    .remove(&(owner.clone(), item.clone()))
                    .is_some();
                return Ok(u64::from(removed));
            }
        }
        if resource == "americasm-garage" && sql.contains("res_americasm_garage_vehicles") {
            if up.starts_with("INSERT") {
                if let Some(result) = self.garage_insert_result.lock().unwrap().clone() {
                    return result;
                }
                let [
                    DbValue::Text(plate),
                    DbValue::Text(owner_cta_id),
                    DbValue::Text(model),
                    DbValue::Text(garage_id),
                    DbValue::Int(stored),
                    DbValue::Int(locked),
                ] = params
                else {
                    return Err("invalid garage insert params".to_owned());
                };
                self.garage_vehicles.lock().unwrap().insert(
                    plate.clone(),
                    StoredGarageVehicle {
                        plate: plate.clone(),
                        owner_cta_id: owner_cta_id.clone(),
                        model: model.clone(),
                        garage_id: garage_id.clone(),
                        stored: *stored,
                        locked: *locked,
                    },
                );
                return Ok(1);
            }
            if up.starts_with("UPDATE") {
                let [
                    DbValue::Int(stored),
                    DbValue::Int(locked),
                    DbValue::Text(garage_id),
                    DbValue::Text(plate),
                    DbValue::Text(owner_cta_id),
                ] = params
                else {
                    return Err("invalid garage update params".to_owned());
                };
                if let Some(v) = self.garage_vehicles.lock().unwrap().get_mut(plate)
                    && v.owner_cta_id == *owner_cta_id
                {
                    v.stored = *stored;
                    v.locked = *locked;
                    v.garage_id = garage_id.clone();
                    return Ok(1);
                }
                return Ok(0);
            }
        }
        if resource == "americasm-character-creator"
            && sql.contains("res_americasm_character_creator_grants")
            && up.starts_with("INSERT")
        {
            let [
                DbValue::Text(owner_cta_id),
                DbValue::Text(full_name),
                DbValue::Text(model),
                DbValue::Int(granted_at),
            ] = params
            else {
                return Err("invalid creator grant insert params".to_owned());
            };
            self.creator_grants
                .lock()
                .unwrap()
                .entry(owner_cta_id.clone())
                .or_insert_with(|| (full_name.clone(), model.clone(), *granted_at));
            return Ok(1);
        }
        Err(format!("unsupported mock execute for {resource}: {sql}"))
    }
}

fn boot_persistence_runtime(
    econ: Arc<MockEconomyBridge>,
    db: Arc<MockResourceDb>,
) -> (LuaScriptRuntime, InMemoryHostApi) {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.set_economy_bridge(Some(econ));
    rt.set_db_bridge(Some(db));

    for res_name in [
        "americasm-economy",
        "americasm-inventory",
        "americasm-garage",
    ] {
        let bundles = catalog.start_with_deps(res_name).expect("start addon");
        for bundle in bundles {
            rt.load_resource(&bundle, &host).expect("load resource");
            rt.dispatch_event(
                &ScriptEvent {
                    name: "onResourceStart".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(bundle.name().to_owned())],
                },
                &host,
            )
            .expect("onResourceStart");
        }
    }
    (rt, host)
}

fn inventory_grant_after_outage(fail_init: bool) {
    let db = Arc::new(MockResourceDb::default());
    let owner = "cta:aaaa0000000000000000000000000001";
    let key = (owner.to_owned(), "water_bottle".to_owned());
    db.inv_items.lock().unwrap().insert(key.clone(), 7);
    *db.fail_inventory_init.lock().unwrap() = fail_init;
    *db.fail_inventory_read.lock().unwrap() = !fail_init;
    let (mut rt, host) = boot_persistence_runtime(Default::default(), Arc::clone(&db));
    host.set_player_identifier(PlayerId(1), owner.to_owned());
    let inv = "americasm-inventory";
    let grant = |rt: &mut LuaScriptRuntime| {
        rt.call_export(
            inv,
            "AddItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str(key.1.clone()),
                ScriptValue::Int(2),
            ],
            &host,
        )
        .unwrap()
    };
    let refused = grant(&mut rt);
    assert_eq!(db.inv_items.lock().unwrap()[&key], 7, "{refused:?}");
    assert_purchase_ok(&refused, false);
    assert_eq!(
        rt.call_export(inv, "GetInventory", vec![ScriptValue::Int(1)], &host)
            .unwrap(),
        ScriptValue::Null
    );
    rt.dispatch_command(PlayerId(1), "inv", &[], "/inv", &host)
        .unwrap();
    let events = host.drain_outbound_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OutboundEvent::Client { name, .. }
        if name == "cta:inventory:updated"))
    );
    assert!(events.iter().any(|e| matches!(e, OutboundEvent::Client { name, args, .. }
        if name == "cta:ui:chatMessage" && matches!(args.last(), Some(ScriptValue::Str(s)) if s.contains("database")))));

    *db.fail_inventory_init.lock().unwrap() = false;
    *db.fail_inventory_read.lock().unwrap() = false;
    assert_purchase_ok(&grant(&mut rt), true);
    assert_eq!(db.inv_items.lock().unwrap()[&key], 9);
    let (mut fresh, host) = boot_persistence_runtime(Default::default(), db);
    host.set_player_identifier(PlayerId(2), owner.to_owned());
    let ScriptValue::Map(snapshot) = fresh
        .call_export(inv, "GetInventory", vec![ScriptValue::Int(2)], &host)
        .unwrap()
    else {
        panic!("missing inventory after reconnect")
    };
    let ScriptValue::Map(items) = &snapshot["items"] else {
        panic!("missing items after reconnect")
    };
    assert_eq!(items["water_bottle"], ScriptValue::Int(9));
}

#[test]
fn d03_failed_inventory_query_does_not_replace_persisted_items() {
    inventory_grant_after_outage(false);
}

#[test]
fn d03_failed_inventory_initialization_does_not_acknowledge_ephemeral_grants() {
    inventory_grant_after_outage(true);
}

#[test]
fn d03_inventory_without_a_db_bridge_still_accepts_in_memory_grants() {
    let (mut rt, host) = boot_all_server_resources(None);
    host.set_player_identifier(PlayerId(1), "cta:aaaa0000000000000000000000000001".into());
    let grant = rt
        .call_export(
            "americasm-inventory",
            "AddItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("water_bottle".into()),
                ScriptValue::Int(2),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&grant, true);
}

#[test]
fn d03_failed_offline_owner_read_preserves_drop_and_escrow() {
    let db = Arc::new(MockResourceDb::default());
    let (mut rt, host) = boot_persistence_runtime(Default::default(), Arc::clone(&db));
    let owner = "cta:aaaa0000000000000000000000000001";
    let picker = "cta:bbbb0000000000000000000000000002";
    let key = (owner.to_owned(), "water_bottle".to_owned());
    db.inv_items.lock().unwrap().insert(key.clone(), 7);
    host.set_player_identifier(PlayerId(1), owner.to_owned());
    host.set_player_identifier(PlayerId(2), picker.to_owned());
    let pos = [0.0, 0.0, 70.0];
    rt.sync_host_cache([(PlayerId(1), pos), (PlayerId(2), pos)].into(), []);
    let inv = "americasm-inventory";
    let drop = rt
        .call_export(
            inv,
            "DropItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str(key.1.clone()),
                ScriptValue::Int(2),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&drop, true);
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDropped".into(),
            source: None,
            args: vec![ScriptValue::Int(1)],
        },
        &host,
    )
    .unwrap();
    // The picker already has a valid cache. Only the absent owner's read fails.
    rt.call_export(inv, "GetInventory", vec![ScriptValue::Int(2)], &host)
        .unwrap();
    let pickup = |rt: &mut LuaScriptRuntime| {
        rt.call_export(
            inv,
            "PickupDrop",
            vec![ScriptValue::Int(2), ScriptValue::Int(1)],
            &host,
        )
        .unwrap()
    };
    *db.fail_inventory_read.lock().unwrap() = true;
    assert_purchase_ok(&pickup(&mut rt), false);
    assert_eq!(db.inv_items.lock().unwrap()[&key], 7);
    *db.fail_inventory_read.lock().unwrap() = false;
    assert_purchase_ok(&pickup(&mut rt), true);
    assert_eq!(db.inv_items.lock().unwrap()[&key], 5);
    assert_eq!(db.inv_items.lock().unwrap()[&(picker.to_owned(), key.1)], 2);
}

#[test]
fn economy_inventory_garage_native_and_db_bridge_persistence() {
    let econ = Arc::new(MockEconomyBridge::default());
    econ.seed(1, "cash", 1_000);
    econ.seed(1, "bank", 5_000);
    econ.seed(2, "cash", 250);
    let db = Arc::new(MockResourceDb::default());

    // Phase 1: mutate economy, inventory, and garage through Lua exports with bridges attached.
    {
        let (mut rt, host) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
        host.set_player_identifier(
            PlayerId(1),
            "cta:11111111111111111111111111111111".to_owned(),
        );
        host.set_player_identifier(
            PlayerId(2),
            "cta:22222222222222222222222222222222".to_owned(),
        );
        let mut garage_coords = BTreeMap::new();
        garage_coords.insert(PlayerId(1), [-5365.0_f32, 3468.0, 66.8]); // At harbor_central garage
        garage_coords.insert(PlayerId(2), [-5365.0_f32, 3468.0, 66.8]);
        host.set_player_snapshot(garage_coords.clone());
        rt.sync_host_cache(garage_coords.into_iter().collect(), std::iter::empty());

        // Economy delegates straight to native EconomyBridge!
        assert_eq!(
            rt.call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("cash".to_owned())],
                &host,
            )
            .unwrap(),
            ScriptValue::Int(1_000)
        );
        let add_crypto = rt
            .call_export(
                "americasm-economy",
                "AddMoney",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("crypto".to_owned()),
                    ScriptValue::Int(77),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&add_crypto, true);
        let xfer = rt
            .call_export(
                "americasm-economy",
                "TransferMoney",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Int(2),
                    ScriptValue::Str("cash".to_owned()),
                    ScriptValue::Int(300),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&xfer, true);
        assert_eq!(econ.get_money(PlayerId(1), "cash").unwrap(), 700);
        assert_eq!(econ.get_money(PlayerId(2), "cash").unwrap(), 550);
        assert_eq!(econ.get_money(PlayerId(1), "crypto").unwrap(), 77);

        // Inventory persists into res_americasm_inventory_items!
        let added = rt
            .call_export(
                "americasm-inventory",
                "AddItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("water_bottle".to_owned()),
                    ScriptValue::Int(4),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&added, true);
        let removed = rt
            .call_export(
                "americasm-inventory",
                "RemoveItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("water_bottle".to_owned()),
                    ScriptValue::Int(1),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&removed, true);

        // Garage persists into res_americasm_garage_vehicles!
        let reg = rt
            .call_export(
                "americasm-garage",
                "RegisterVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("sultan".to_owned()),
                    ScriptValue::Str("HARBOR-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&reg, true);
        let spawned = rt
            .call_export(
                "americasm-garage",
                "SpawnVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("HARBOR-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&spawned, true);
        let unlocked = rt
            .call_export(
                "americasm-garage",
                "ToggleLock",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("HARBOR-01".to_owned()),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&unlocked, true);

        // Simulate player disconnect (drops in-memory cache; persisted SQL rows MUST remain!).
        rt.dispatch_event(
            &ScriptEvent {
                name: "playerDropped".to_owned(),
                source: Some(PlayerId(1)),
                args: vec![ScriptValue::Int(1)],
            },
            &host,
        )
        .unwrap();
    }

    // Phase 2: Fresh LuaScriptRuntime restart backed by the SAME bridges -> full state reloads!
    {
        let (mut rt2, host2) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
        host2.set_player_identifier(
            PlayerId(1),
            "cta:11111111111111111111111111111111".to_owned(),
        );
        host2.set_player_identifier(
            PlayerId(2),
            "cta:22222222222222222222222222222222".to_owned(),
        );
        let mut garage_coords2 = BTreeMap::new();
        garage_coords2.insert(PlayerId(1), [-5365.0_f32, 3468.0, 66.8]);
        garage_coords2.insert(PlayerId(2), [-5365.0_f32, 3468.0, 66.8]);
        host2.set_player_snapshot(garage_coords2.clone());
        rt2.sync_host_cache(garage_coords2.into_iter().collect(), std::iter::empty());

        assert_eq!(
            rt2.call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("cash".to_owned())],
                &host2,
            )
            .unwrap(),
            ScriptValue::Int(700)
        );
        assert_eq!(
            rt2.call_export(
                "americasm-economy",
                "GetMoney",
                vec![ScriptValue::Int(1), ScriptValue::Str("crypto".to_owned())],
                &host2,
            )
            .unwrap(),
            ScriptValue::Int(77)
        );

        // Inventory reloaded 3x water_bottle from res_americasm_inventory_items!
        assert_eq!(
            rt2.call_export(
                "americasm-inventory",
                "HasItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("water_bottle".to_owned()),
                    ScriptValue::Int(3),
                ],
                &host2,
            )
            .unwrap(),
            ScriptValue::Bool(true)
        );

        // Garage reloaded HARBOR-01 owned by #1 (spawned & unlocked), rejecting player #2!
        assert_eq!(
            rt2.call_export(
                "americasm-garage",
                "IsOwner",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("HARBOR-01".to_owned())
                ],
                &host2,
            )
            .unwrap(),
            ScriptValue::Bool(true)
        );
        let steal = rt2
            .call_export(
                "americasm-garage",
                "ToggleLock",
                vec![
                    ScriptValue::Int(2),
                    ScriptValue::Str("HARBOR-01".to_owned()),
                ],
                &host2,
            )
            .unwrap();
        assert_purchase_ok(&steal, false);
        let dup_plate = rt2
            .call_export(
                "americasm-garage",
                "RegisterVehicle",
                vec![
                    ScriptValue::Int(2),
                    ScriptValue::Str("sultan".to_owned()),
                    ScriptValue::Str("HARBOR-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host2,
            )
            .unwrap();
        assert_purchase_ok(&dup_plate, false);
        let stored_back = rt2
            .call_export(
                "americasm-garage",
                "StoreVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("HARBOR-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host2,
            )
            .unwrap();
        assert_purchase_ok(&stored_back, true);
    }

    assert!(
        db.created_tables
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("res_americasm_inventory_items"))
    );
    assert!(
        db.created_tables
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("res_americasm_garage_vehicles"))
    );
}

/// Boots every bundled resource under the rp-starter preset (the full roleplay pack).
fn boot_all_server_resources(
    db: Option<Arc<MockResourceDb>>,
) -> (LuaScriptRuntime, InMemoryHostApi) {
    boot_all_server_resources_with_preset(db, "rp-starter")
}

fn boot_all_server_resources_with_preset(
    db: Option<Arc<MockResourceDb>>,
    preset: &str,
) -> (LuaScriptRuntime, InMemoryHostApi) {
    boot_all_server_resources_with_convars(db, preset, &[])
}

/// As [`boot_all_server_resources_with_preset`], with extra server convars set before the
/// resources start.
fn boot_all_server_resources_with_convars(
    db: Option<Arc<MockResourceDb>>,
    preset: &str,
    convars: &[(&str, &str)],
) -> (LuaScriptRuntime, InMemoryHostApi) {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let host = InMemoryHostApi::new();
    host.set_shop_zones(sample_shop_zones());
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    if let Some(db_bridge) = db {
        rt.set_db_bridge(Some(db_bridge));
    }
    // The server always publishes the gameplay preset; optional roleplay mechanics follow it.
    rt.sync_convars([("world_preset".to_owned(), preset.to_owned(), true)]);
    rt.sync_convars(
        convars
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned(), false)),
    );

    for &res_name in ALL_CORE_RESOURCES {
        let bundles = catalog.start_with_deps(res_name).expect("start resource");
        for bundle in bundles {
            rt.load_resource(&bundle, &host).expect("load resource");
            rt.dispatch_event(
                &ScriptEvent {
                    name: "onResourceStart".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(bundle.name().to_owned())],
                },
                &host,
            )
            .expect("onResourceStart");
        }
    }
    (rt, host)
}

#[test]
fn w4_sec05_inventory_and_garage_session_slot_swap_isolation() {
    let econ = Arc::new(MockEconomyBridge::default());
    let db = Arc::new(MockResourceDb::default());
    let id_alice = "cta:aaaa0000000000000000000000000001";
    let id_bob = "cta:bbbb0000000000000000000000000002";

    // Phase 1: Alice connects on slot 1, stores items and registers a vehicle.
    {
        let (mut rt, host) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
        // Unauthenticated player (no cta_id) MUST fail closed!
        let unauth_inv = rt
            .call_export(
                "americasm-inventory",
                "AddItem",
                vec![
                    ScriptValue::Int(9),
                    ScriptValue::Str("water_bottle".to_owned()),
                    ScriptValue::Int(1),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&unauth_inv, false);
        let unauth_gar = rt
            .call_export(
                "americasm-garage",
                "RegisterVehicle",
                vec![
                    ScriptValue::Int(9),
                    ScriptValue::Str("sultan".to_owned()),
                    ScriptValue::Str("UNAUTH-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&unauth_gar, false);

        host.set_player_identifier(PlayerId(1), id_alice.to_owned());
        let mut coords = BTreeMap::new();
        coords.insert(PlayerId(1), [-5365.0_f32, 3468.0, 66.8]);
        host.set_player_snapshot(coords.clone());
        rt.sync_host_cache(coords.into_iter().collect(), std::iter::empty());

        let added = rt
            .call_export(
                "americasm-inventory",
                "AddItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(2),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&added, true);
        let reg = rt
            .call_export(
                "americasm-garage",
                "RegisterVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("cheetah".to_owned()),
                    ScriptValue::Str("ALICE-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&reg, true);

        rt.dispatch_event(
            &ScriptEvent {
                name: "playerDropped".to_owned(),
                source: Some(PlayerId(1)),
                args: vec![ScriptValue::Int(1)],
            },
            &host,
        )
        .unwrap();
    }

    // Phase 2: Fresh runtime where Bob gets slot 1 and Alice reconnects on slot 2!
    {
        let (mut rt2, host2) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
        host2.set_player_identifier(PlayerId(1), id_bob.to_owned());
        host2.set_player_identifier(PlayerId(2), id_alice.to_owned());
        let mut coords2 = BTreeMap::new();
        coords2.insert(PlayerId(1), [-5365.0_f32, 3468.0, 66.8]);
        coords2.insert(PlayerId(2), [-5365.0_f32, 3468.0, 66.8]);
        host2.set_player_snapshot(coords2.clone());
        rt2.sync_host_cache(coords2.into_iter().collect(), std::iter::empty());

        // Bob on slot 1 MUST NOT inherit Alice's inventory or vehicle!
        assert_eq!(
            rt2.call_export(
                "americasm-inventory",
                "HasItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(1),
                ],
                &host2,
            )
            .unwrap(),
            ScriptValue::Bool(false)
        );
        assert_eq!(
            rt2.call_export(
                "americasm-garage",
                "IsOwner",
                vec![ScriptValue::Int(1), ScriptValue::Str("ALICE-01".to_owned())],
                &host2,
            )
            .unwrap(),
            ScriptValue::Bool(false)
        );
        let bob_spawn = rt2
            .call_export(
                "americasm-garage",
                "SpawnVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("ALICE-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host2,
            )
            .unwrap();
        assert_purchase_ok(&bob_spawn, false);

        // Alice on slot 2 retains BOTH her medkits and her ALICE-01 vehicle!
        assert_eq!(
            rt2.call_export(
                "americasm-inventory",
                "HasItem",
                vec![
                    ScriptValue::Int(2),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(2),
                ],
                &host2,
            )
            .unwrap(),
            ScriptValue::Bool(true)
        );
        assert_eq!(
            rt2.call_export(
                "americasm-garage",
                "IsOwner",
                vec![ScriptValue::Int(2), ScriptValue::Str("ALICE-01".to_owned())],
                &host2,
            )
            .unwrap(),
            ScriptValue::Bool(true)
        );
        let alice_spawn = rt2
            .call_export(
                "americasm-garage",
                "SpawnVehicle",
                vec![
                    ScriptValue::Int(2),
                    ScriptValue::Str("ALICE-01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host2,
            )
            .unwrap();
        assert_purchase_ok(&alice_spawn, true);
    }
}

#[test]
fn w4_sec06_shops_authoritative_debit_qty_bounds_rollback_and_ring_buffer() {
    let (mut rt, host) = boot_all_server_resources(None);
    let p1 = PlayerId(1);
    let p2 = PlayerId(2);
    host.set_player_identifier(p1, "cta:11111111111111111111111111111111".to_owned());
    // p2 deliberately has NO cta_id so americasm-inventory AddItem fails and triggers rollback!
    let mut coords = BTreeMap::new();
    coords.insert(p1, [-5348.0_f32, 3505.0, 66.8]); // Inside downtown_convenience_1
    coords.insert(p2, [-5348.0_f32, 3505.0, 66.8]);
    host.set_player_snapshot(coords.clone());
    // Spoof huge economy:balance StateBag for p1 while actual americasm-economy cash is $5.
    rt.sync_host_cache(
        coords.into_iter().collect(),
        vec![(
            BagTarget::Player(p1),
            "economy:balance".to_owned(),
            BagValue::Str(r#"{"cash":999999,"bank":999999}"#.to_owned()),
        )],
    );

    rt.call_export(
        "americasm-economy",
        "SetMoney",
        vec![
            ScriptValue::Int(1),
            ScriptValue::Str("cash".to_owned()),
            ScriptValue::Int(5),
        ],
        &host,
    )
    .unwrap();
    // Shops pay by card when cash is short (3.0.0): the real bank must be empty for this check.
    rt.call_export(
        "americasm-economy",
        "SetMoney",
        vec![
            ScriptValue::Int(1),
            ScriptValue::Str("bank".to_owned()),
            ScriptValue::Int(0),
        ],
        &host,
    )
    .unwrap();

    // StateBag forgery MUST NOT bypass authoritative americasm-economy debit ($5 < $10 item_water).
    let forged = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("item_water".to_owned()),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&forged, false);

    // Invalid quantities (-1, 0, 51, NaN, Inf, fractional) MUST be rejected.
    rt.call_export(
        "americasm-economy",
        "SetMoney",
        vec![
            ScriptValue::Int(1),
            ScriptValue::Str("cash".to_owned()),
            ScriptValue::Int(100_000),
        ],
        &host,
    )
    .unwrap();
    for bad_qty in [
        ScriptValue::Int(-1),
        ScriptValue::Int(0),
        ScriptValue::Int(51),
        ScriptValue::Float(f64::NAN),
        ScriptValue::Float(f64::INFINITY),
        ScriptValue::Float(1.5),
    ] {
        let res = rt
            .call_export(
                "americasm-shops",
                "purchaseItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("item_water".to_owned()),
                    bad_qty,
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&res, false);
    }

    // Inventory add failure MUST refund cash debit atomically (p2 has no cta_id -> inventory fails).
    rt.call_export(
        "americasm-economy",
        "SetMoney",
        vec![
            ScriptValue::Int(2),
            ScriptValue::Str("cash".to_owned()),
            ScriptValue::Int(200),
        ],
        &host,
    )
    .unwrap();
    let rolled_back = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(2),
                ScriptValue::Str("item_water".to_owned()),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&rolled_back, false);
    assert_eq!(
        rt.call_export(
            "americasm-economy",
            "GetMoney",
            vec![ScriptValue::Int(2), ScriptValue::Str("cash".to_owned())],
            &host,
        )
        .unwrap(),
        ScriptValue::Int(200)
    );

    // Ring buffer caps purchaseHistory at 256 even after 270 purchases!
    for _ in 0..270 {
        let buy = rt
            .call_export(
                "americasm-shops",
                "purchaseItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("item_burger".to_owned()),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&buy, true);
        // Burgers go into the inventory (stack of 10): eat each one so the next buy fits.
        let eaten = rt
            .call_export(
                "americasm-inventory",
                "RemoveItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("harbor_burger".to_owned()),
                    ScriptValue::Int(1),
                ],
                &host,
            )
            .unwrap();
        assert_purchase_ok(&eaten, true);
    }
    assert_eq!(
        rt.call_export("americasm-shops", "getPurchaseHistoryCount", vec![], &host)
            .unwrap(),
        ScriptValue::Int(256)
    );
}

#[test]
fn w4_sec07_defense_in_depth_lua_permission_checks_block_non_admins() {
    let (mut rt, host) = boot_all_server_resources(None);
    let p1 = PlayerId(1);
    let p2 = PlayerId(2);
    let mut coords = BTreeMap::new();
    coords.insert(p1, [-5361.0_f32, 3481.0, 66.8]);
    coords.insert(p2, [-5350.0_f32, 3481.0, 66.8]);
    host.set_player_snapshot(coords.clone());
    rt.sync_host_cache(coords.into_iter().collect(), std::iter::empty());

    // Even if host check were bypassed (is_admin=true), Lua callbacks MUST still deny non-admin p2!
    rt.dispatch_command_checked(
        p2,
        true,
        "setgroup",
        &["2".to_owned(), "owner".to_owned()],
        "/setgroup 2 owner",
        &host,
    )
    .unwrap();
    assert_eq!(
        rt.call_export(
            "americasm-permissions",
            "GetGroup",
            vec![ScriptValue::Int(2)],
            &host
        )
        .unwrap(),
        ScriptValue::Str("user".to_owned())
    );

    rt.dispatch_command_checked(
        p2,
        true,
        "givemoney",
        &["2".to_owned(), "cash".to_owned(), "99999".to_owned()],
        "/givemoney 2 cash 99999",
        &host,
    )
    .unwrap();
    rt.dispatch_command_checked(
        p2,
        true,
        "setmoney",
        &["2".to_owned(), "cash".to_owned(), "99999".to_owned()],
        "/setmoney 2 cash 99999",
        &host,
    )
    .unwrap();
    assert_eq!(
        rt.call_export(
            "americasm-economy",
            "GetMoney",
            vec![ScriptValue::Int(2), ScriptValue::Str("cash".to_owned())],
            &host,
        )
        .unwrap(),
        ScriptValue::Int(500)
    );

    let before_actions = rt
        .call_export("americasm-admin", "getAdminActionCount", vec![], &host)
        .unwrap();
    for (cmd, args) in [
        ("tp", vec!["1", "0", "0", "70"]),
        ("bring", vec!["1"]),
        ("freeze", vec!["1", "on"]),
        ("kick", vec!["1", "spoof"]),
        ("ban", vec!["1", "spoof"]),
        ("givecash", vec!["2", "5000"]),
        ("time", vec!["12", "0"]),
        ("weather", vec!["RAIN"]),
        ("announce", vec!["spoofed"]),
    ] {
        let owned: Vec<String> = args.into_iter().map(str::to_owned).collect();
        rt.dispatch_command_checked(p2, true, cmd, &owned, cmd, &host)
            .unwrap();
    }
    assert_eq!(
        rt.call_export("americasm-admin", "getAdminActionCount", vec![], &host)
            .unwrap(),
        before_actions,
        "non-admin p2 must trigger zero admin actions across all 9 commands"
    );
}

#[test]
fn w4_sec12_jobs_creator_spawnmanager_economy_exploit_guards() {
    let db = Arc::new(MockResourceDb::default());
    let (mut rt, host) = boot_all_server_resources(Some(Arc::clone(&db)));
    let p1 = PlayerId(1);
    let p2 = PlayerId(2);
    let id_alice = "cta:cccc0000000000000000000000000001";
    host.set_player_identifier(p1, id_alice.to_owned());
    let mut coords = BTreeMap::new();
    coords.insert(p1, [0.0_f32, 0.0, 70.0]); // Far (>5000m) from Harbor Depot checkpoint
    host.set_player_snapshot(coords.clone());
    rt.sync_host_cache(coords.into_iter().collect(), std::iter::empty());

    // 1. americasm-jobs-starter: reject distant checkpoint, allow when at checkpoint, reject immediate repeat!
    rt.call_export(
        "americasm-jobs-starter",
        "SetPlayerJob",
        vec![ScriptValue::Int(1), ScriptValue::Str("delivery".to_owned())],
        &host,
    )
    .unwrap();
    assert_eq!(
        db.jobs.lock().unwrap().get(id_alice).map(String::as_str),
        Some("delivery"),
        "the chosen job is saved per identity"
    );
    rt.call_export(
        "americasm-jobs-starter",
        "SetOnDuty",
        vec![ScriptValue::Int(1), ScriptValue::Bool(true)],
        &host,
    )
    .unwrap();
    let far_cp = rt
        .call_export(
            "americasm-jobs-starter",
            "AdvanceCheckpoint",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&far_cp, false);

    // Move p1 onto delivery route checkpoint #1 (-5340.0, 3495.0, 66.8) -> succeeds!
    let mut at_cp = BTreeMap::new();
    at_cp.insert(p1, [-5340.0_f32, 3495.0, 66.8]);
    host.set_player_snapshot(at_cp.clone());
    rt.sync_host_cache(at_cp.into_iter().collect(), std::iter::empty());
    let near_cp = rt
        .call_export(
            "americasm-jobs-starter",
            "AdvanceCheckpoint",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&near_cp, true);

    // Teleport immediately to checkpoint #2 (-5180.0, 3560.0, 67.2) -> blocked by travel time / cooldown!
    let mut at_cp2 = BTreeMap::new();
    at_cp2.insert(p1, [-5180.0_f32, 3560.0, 67.2]);
    host.set_player_snapshot(at_cp2.clone());
    rt.sync_host_cache(at_cp2.into_iter().collect(), std::iter::empty());
    let instant_cp2 = rt
        .call_export(
            "americasm-jobs-starter",
            "AdvanceCheckpoint",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&instant_cp2, false);

    // 2. americasm-economy: /pay 65000 1 MUST reject offline target without growing activePlayers!
    let active_before = rt
        .call_export("americasm-economy", "GetActivePlayerCount", vec![], &host)
        .unwrap();
    let offline_xfer = rt
        .call_export(
            "americasm-economy",
            "TransferMoney",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Int(65_000),
                ScriptValue::Str("cash".to_owned()),
                ScriptValue::Int(1),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&offline_xfer, false);
    assert_eq!(
        rt.call_export("americasm-economy", "GetActivePlayerCount", vec![], &host)
            .unwrap(),
        active_before
    );

    // 3. americasm-character-creator: never overwrites non-zero balance, persists lock across slot swap!
    rt.call_export(
        "americasm-economy",
        "SetMoney",
        vec![
            ScriptValue::Int(1),
            ScriptValue::Str("cash".to_owned()),
            ScriptValue::Int(9_999),
        ],
        &host,
    )
    .unwrap();
    // Completing needs an open creator session.
    let begun = rt
        .call_export(
            "americasm-character-creator",
            "BeginCreator",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&begun, true);
    // The server character store's record (replicated bag) exists before the creator completes.
    rt.sync_host_cache(
        HashMap::new(),
        [(
            BagTarget::Player(PlayerId(1)),
            "character:appearance".to_owned(),
            BagValue::Str(r#"{"first":"Elena","last":"Cruz","model":"0x0000000000000002"}"#.to_owned()),
        )],
    );
    let created = rt
        .call_export(
            "americasm-character-creator",
            "CompleteCreator",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("Elena".to_owned()),
                ScriptValue::Str("Cruz".to_owned()),
                ScriptValue::Str("human_b".to_owned()),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&created, true);
    assert_eq!(
        rt.call_export(
            "americasm-economy",
            "GetMoney",
            vec![ScriptValue::Int(1), ScriptValue::Str("cash".to_owned())],
            &host,
        )
        .unwrap(),
        ScriptValue::Int(9_999),
        "character creator must never overwrite existing non-zero cash"
    );

    // Disconnect p1 and reconnect SAME cta_id on slot 2 -> MUST stay locked!
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDropped".to_owned(),
            source: Some(p1),
            args: vec![ScriptValue::Int(1)],
        },
        &host,
    )
    .unwrap();
    host.set_player_identifier(p2, id_alice.to_owned());
    assert_eq!(
        rt.call_export(
            "americasm-character-creator",
            "IsCharacterLocked",
            vec![ScriptValue::Int(2)],
            &host,
        )
        .unwrap(),
        ScriptValue::Bool(true)
    );
    let replay_begin = rt
        .call_export(
            "americasm-character-creator",
            "BeginCreator",
            vec![ScriptValue::Int(2)],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&replay_begin, false);
}

#[test]
fn w4_sec17_sec25_sec33_nui_origin_nan_queue_lib_resmon_and_zero_command_collisions() {
    // 1. SEC-17: NUI app.js enforces event.origin allowlist on window message listener.
    let app_js_path = repo_resources_dir()
        .join("americasm-core-ui")
        .join("ui")
        .join("app.js");
    let app_js = std::fs::read_to_string(&app_js_path).expect("read app.js");
    assert!(
        app_js.contains(r#"event.origin !== window.location.origin && event.origin !== "https://americasm-nui.local""#),
        "app.js must validate event.origin before calling handleHostMessage"
    );

    let (mut rt, host) = boot_all_server_resources(None);
    let p1 = PlayerId(1);
    let p2 = PlayerId(2);
    host.set_player_identifier(p1, "cta:11111111111111111111111111111111".to_owned());
    host.set_player_identifier(p2, "cta:22222222222222222222222222222222".to_owned());
    let mut coords = BTreeMap::new();
    coords.insert(p1, [0.0_f32, 0.0, 70.0]); // Far from harbor_central garage
    coords.insert(p2, [0.0_f32, 0.0, 70.0]);
    host.set_player_snapshot(coords.clone());
    rt.sync_host_cache(coords.into_iter().collect(), std::iter::empty());

    // 2. SEC-33: Zero duplicate command registrations across all 19 core resources!
    let mut seen_cmds: HashMap<String, String> = HashMap::new();
    for cmd in host.commands() {
        if let Some(prev_res) = seen_cmds.insert(cmd.name.clone(), cmd.resource.clone()) {
            panic!(
                "duplicate server command '/{}' registered by both '{}' and '{}'",
                cmd.name, prev_res, cmd.resource
            );
        }
    }

    // 3. SEC-25: NaN / Inf rejected across americasm-vehicles, americasm-voice-ui, americasm-admin, americasm-permissions.
    rt.dispatch_command(p1, "veh", &["sultan".to_owned()], "/veh sultan", &host)
        .unwrap();
    for bad in ["nan", "inf", "-inf"] {
        rt.dispatch_command(p1, "seat", &[bad.to_owned()], "/seat bad", &host)
            .unwrap();
        rt.dispatch_command(p1, "dv", &[bad.to_owned()], "/dv bad", &host)
            .unwrap();
        rt.dispatch_command(p1, "radio", &[bad.to_owned()], "/radio bad", &host)
            .unwrap();
    }
    assert_eq!(
        rt.call_export("americasm-vehicles", "getActiveVehicleCount", vec![], &host)
            .unwrap(),
        ScriptValue::Int(1),
        "/dv nan/inf must not despawn or crash"
    );
    let vst = rt
        .call_export(
            "americasm-voice-ui",
            "GetPlayerVoiceState",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
    let ScriptValue::Map(vmap) = vst else {
        panic!("expected voice map");
    };
    assert_eq!(vmap.get("radioFreq"), Some(&ScriptValue::Int(0)));

    // 4. SEC-25: americasm-queue uses cryptographic ctaId (4th param), NEVER spoofable playerName!
    assert_eq!(
        rt.call_export(
            "americasm-queue",
            "SetPriorityTier",
            vec![
                ScriptValue::Str("cta:owner00000000000000000000000000".to_owned()),
                ScriptValue::Str("owner".to_owned()),
            ],
            &host,
        )
        .unwrap(),
        ScriptValue::Bool(true)
    );
    // Saturate server slots so playerConnecting stays queued for inspection.
    rt.sync_host_cache(
        HashMap::new(),
        vec![(
            BagTarget::Global,
            "net:player_count".to_owned(),
            BagValue::Int(64),
        )],
    );
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerConnecting".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Str("cta:owner00000000000000000000000000".to_owned()), // Spoofed display name!
                ScriptValue::Null,
                ScriptValue::Null,
                ScriptValue::Str("cta:regular000000000000000000000001".to_owned()), // Real ctaId
            ],
        },
        &host,
    )
    .unwrap();
    let snap = rt
        .call_export("americasm-queue", "GetQueueSnapshot", vec![], &host)
        .unwrap();
    let ScriptValue::Array(entries) = snap else {
        panic!("expected queue snapshot array");
    };
    assert_eq!(entries.len(), 1);
    let ScriptValue::Map(first) = &entries[0] else {
        panic!("expected queue entry map");
    };
    assert_eq!(
        first.get("id"),
        Some(&ScriptValue::Str(
            "cta:regular000000000000000000000001".to_owned()
        ))
    );
    assert_eq!(
        first.get("tier"),
        Some(&ScriptValue::Str("default".to_owned())),
        "spoofed display name must NEVER inherit owner priority tier"
    );

    // 5. SEC-25: americasm-resmon requires admin.resmon AND rate-limits to <= 1 per 2s!
    let _ = host.drain_outbound_events();
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:resmon:requestSnapshot".to_owned(),
            source: Some(p2), // regular user
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert!(
        host.drain_outbound_events().iter().all(
            |e| !matches!(e, OutboundEvent::Client { name, .. } if name == "cta:resmon:snapshot")
        ),
        "non-admin must not receive resmon snapshot"
    );

    rt.call_export(
        "americasm-permissions",
        "SetGroup",
        vec![ScriptValue::Int(1), ScriptValue::Str("admin".to_owned())],
        &host,
    )
    .unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:resmon:requestSnapshot".to_owned(),
            source: Some(p1),
            args: vec![],
        },
        &host,
    )
    .unwrap();
    let first_ev = host.drain_outbound_events();
    assert!(
        first_ev.iter().any(
            |e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:resmon:snapshot")
        ),
        "admin first resmon snapshot request should succeed"
    );
    // Immediate 2nd request within 2s MUST be rate-limited!
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:resmon:requestSnapshot".to_owned(),
            source: Some(p1),
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert!(
        host.drain_outbound_events().iter().all(
            |e| !matches!(e, OutboundEvent::Client { name, .. } if name == "cta:resmon:snapshot")
        ),
        "rapid second resmon snapshot request within 2s must be rate-limited"
    );

    // 6. SEC-33: americasm-garage rejects spawn/store when player is > 15m from garage!
    let reg = rt
        .call_export(
            "americasm-garage",
            "RegisterVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("sultan".to_owned()),
                ScriptValue::Str("DIST-01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&reg, true);
    let far_spawn = rt
        .call_export(
            "americasm-garage",
            "SpawnVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("DIST-01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .unwrap();
    assert_purchase_ok(&far_spawn, false);
}

#[test]
fn rp_resource_audit_jobs_spawn_admin_inventory_regressions() {
    let (mut rt, host) = boot_all_server_resources(None);
    let (p1, p2, p3) = (PlayerId(1), PlayerId(2), PlayerId(3));
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    let set_coords = |rt: &mut LuaScriptRuntime, pts: &[(PlayerId, [f32; 3])]| {
        let m: BTreeMap<PlayerId, [f32; 3]> = pts.iter().copied().collect();
        host.set_player_snapshot(m.clone());
        rt.sync_host_cache(m.into_iter().collect(), std::iter::empty());
    };
    set_coords(&mut rt, &[(p1, [-5340.0, 3495.0, 66.8]), (p2, [0.0, 0.0, 70.0]), (p3, [0.0, 0.0, 70.0])]);

    // jobs-01: toggling duty must not reset route progress; /duty has a cooldown.
    rt.call_export("americasm-jobs-starter", "SetPlayerJob", vec![ScriptValue::Int(1), s("delivery")], &host).unwrap();
    rt.dispatch_command_checked(p1, false, "duty", &[], "/duty", &host).unwrap();
    let r = rt.call_export("americasm-jobs-starter", "AdvanceCheckpoint", vec![ScriptValue::Int(1)], &host).unwrap();
    assert_purchase_ok(&r, true);
    let job = |rt: &mut LuaScriptRuntime| {
        format!("{:?}", rt.call_export("americasm-jobs-starter", "GetPlayerJob", vec![ScriptValue::Int(1)], &host).unwrap())
    };
    for on in [false, true] {
        rt.call_export("americasm-jobs-starter", "SetOnDuty", vec![ScriptValue::Int(1), ScriptValue::Bool(on)], &host).unwrap();
    }
    assert!(job(&mut rt).contains("\"routeIndex\": Int(2)"), "duty toggle reset route: {}", job(&mut rt));
    // Immediate /duty again is refused by the cooldown (player stays on duty).
    rt.dispatch_command_checked(p1, false, "duty", &[], "/duty", &host).unwrap();
    assert!(job(&mut rt).contains("\"onDuty\": Bool(true)"), "{}", job(&mut rt));

    // spawn-01: after a revive the player is alive again, so requestRespawn cannot be used as a heal.
    rt.dispatch_event(
        &ScriptEvent { name: "playerDied".to_owned(), source: None, args: vec![ScriptValue::Int(1)] },
        &host,
    )
    .unwrap();
    let last_alive = || {
        host.drain_dirty_state_bags()
            .into_iter()
            .rfind(|(_, k, _, _)| k == "spawn:alive")
            .map(|(_, _, v, _)| v)
    };
    assert_eq!(last_alive(), Some(BagValue::Bool(false)));
    rt.call_export("americasm-death-respawn", "RevivePlayer", vec![ScriptValue::Int(0), ScriptValue::Int(1)], &host).unwrap();
    assert_eq!(last_alive(), Some(BagValue::Bool(true)));

    // admin-01: a mod cannot kick/freeze/ban an owner or an equal-rank mod; owner can act on a mod.
    let perm = "americasm-permissions";
    for (pid, grp) in [(1, "owner"), (2, "mod"), (3, "mod")] {
        rt.call_export(perm, "SetGroup", vec![ScriptValue::Int(pid), s(grp)], &host).unwrap();
    }
    let actions = |rt: &mut LuaScriptRuntime| {
        rt.call_export("americasm-admin", "getAdminActionCount", vec![], &host).unwrap()
    };
    let base = actions(&mut rt);
    let ScriptValue::Int(base_n) = base else { panic!("count: {base:?}") };
    for (cmd, args) in [("kick", vec!["1", "x"]), ("freeze", vec!["1", "on"]), ("ban", vec!["1", "x"]), ("kick", vec!["3", "x"]), ("freeze", vec!["3", "on"])] {
        let owned: Vec<String> = args.into_iter().map(str::to_owned).collect();
        rt.dispatch_command_checked(p2, true, cmd, &owned, cmd, &host).unwrap();
    }
    assert_eq!(actions(&mut rt), base, "mod must not act on owner or equal rank");
    rt.dispatch_command_checked(p2, true, "freeze", &["2".to_owned(), "on".to_owned()], "freeze", &host).unwrap();
    rt.dispatch_command_checked(p1, true, "freeze", &["2".to_owned(), "on".to_owned()], "freeze", &host).unwrap();
    assert_eq!(actions(&mut rt), ScriptValue::Int(2 + base_n), "self and higher-rank actions must still work");

    // inv-01: world-drop pickup fails closed when the caller's coordinates are unavailable.
    host.set_player_identifier(p1, "cta:dddd0000000000000000000000000001".to_owned());
    set_coords(&mut rt, &[(p1, [-5340.0, 3495.0, 66.8])]);
    rt.call_export("americasm-inventory", "AddItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(2)], &host).unwrap();
    let drop = rt
        .call_export("americasm-inventory", "DropItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(1)], &host)
        .unwrap();
    assert!(format!("{drop:?}").contains("\"ok\": Bool(true)"), "{drop:?}");
    set_coords(&mut rt, &[]);
    let pick = rt
        .call_export("americasm-inventory", "PickupDrop", vec![ScriptValue::Int(1), ScriptValue::Int(1)], &host)
        .unwrap();
    assert!(format!("{pick:?}").contains("coordinates unavailable"), "{pick:?}");
}

#[test]
fn inv02_world_drops_stay_escrowed_and_are_capped_per_player() {
    let econ = Arc::new(MockEconomyBridge::default());
    let db = Arc::new(MockResourceDb::default());
    let (a, b) = (
        "cta:cdcd0000000000000000000000000001",
        "cta:cdcd0000000000000000000000000002",
    );
    let inv = "americasm-inventory";
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    let row = |owner: &str| {
        db.inv_items
            .lock()
            .unwrap()
            .get(&(owner.to_owned(), "water_bottle".to_owned()))
            .copied()
    };
    let setup = |rt: &mut LuaScriptRuntime, host: &InMemoryHostApi| {
        host.set_player_identifier(PlayerId(1), a.to_owned());
        host.set_player_identifier(PlayerId(2), b.to_owned());
        let pts: BTreeMap<PlayerId, [f32; 3]> = [
            (PlayerId(1), [0.0_f32, 0.0, 70.0]),
            (PlayerId(2), [0.0_f32, 0.0, 70.0]),
        ]
        .into_iter()
        .collect();
        host.set_player_snapshot(pts.clone());
        rt.sync_host_cache(pts.into_iter().collect(), std::iter::empty());
    };

    {
        let (mut rt, host) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
        setup(&mut rt, &host);
        rt.call_export(inv, "AddItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(20)], &host)
            .unwrap();

        // 1. A drop stays in the owner's persisted row until someone picks it up.
        let d = rt
            .call_export(inv, "DropItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(2)], &host)
            .unwrap();
        assert!(format!("{d:?}").contains("\"ok\": Bool(true)"), "{d:?}");
        assert_eq!(row(a), Some(20), "dropped items must stay in the owner's row");
        let p = rt
            .call_export(inv, "PickupDrop", vec![ScriptValue::Int(2), ScriptValue::Int(1)], &host)
            .unwrap();
        assert!(format!("{p:?}").contains("\"ok\": Bool(true)"), "{p:?}");
        assert_eq!(row(a), Some(18));
        assert_eq!(row(b), Some(2));

        // 2. At the per-player cap the owner's own oldest drop goes back to them to make room.
        for i in 0..16 {
            let d = rt
                .call_export(inv, "DropItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(1)], &host)
                .unwrap();
            assert!(format!("{d:?}").contains("\"ok\": Bool(true)"), "drop {i}: {d:?}");
        }
        let over = rt
            .call_export(inv, "DropItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(1)], &host)
            .unwrap();
        assert!(format!("{over:?}").contains("\"ok\": Bool(true)"), "{over:?}");
        assert_eq!(
            rt.call_export(inv, "HasItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(2)], &host)
                .unwrap(),
            ScriptValue::Bool(true)
        );
        assert_eq!(row(a), Some(18));

        // 3. Stopping the resource removes the props, not the items.
        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStop".to_owned(),
                source: None,
                args: vec![s(inv)],
            },
            &host,
        )
        .unwrap();
    }

    // 4. After a restart the owner holds the 16 unpicked items again (2 kept + 16 returned).
    let (mut rt2, host2) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
    setup(&mut rt2, &host2);
    assert_eq!(
        rt2.call_export(inv, "HasItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(18)], &host2)
            .unwrap(),
        ScriptValue::Bool(true)
    );
}

#[test]
fn dos01_broadcasting_net_events_are_throttled_per_player() {
    fn count_client_events(evs: &[OutboundEvent], wanted: &str) -> usize {
        evs.iter()
            .filter(|e| matches!(e, OutboundEvent::Client { name, .. } if name == wanted))
            .count()
    }
    let (mut rt, host) = boot_all_server_resources(None);
    let fire = |rt: &mut LuaScriptRuntime, who: PlayerId, name: &str, args: Vec<ScriptValue>| {
        rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source: Some(who),
                args,
            },
            &host,
        )
        .unwrap();
    };

    let _ = host.drain_outbound_events();
    for _ in 0..20 {
        fire(&mut rt, PlayerId(1), "cta:chat:say", vec![ScriptValue::Str("spam".to_owned())]);
    }
    let said = count_client_events(&host.drain_outbound_events(), "cta:ui:chatMessage");
    assert!((1..=6).contains(&said), "chat broadcasts in one burst: {said}");
    fire(&mut rt, PlayerId(2), "cta:chat:say", vec![ScriptValue::Str("hello".to_owned())]);
    assert_eq!(
        count_client_events(&host.drain_outbound_events(), "cta:ui:chatMessage"),
        1,
        "another player keeps its own budget"
    );

    // Vehicle spawns require an in-world owner and notify only players in that world.
    let players = BTreeMap::from([
        (PlayerId(1), [-5361.0, 3481.0, 66.8]),
        (PlayerId(2), [-5363.0, 3481.0, 66.8]),
    ]);
    host.set_player_snapshot(players.clone());
    rt.sync_host_cache(players.into_iter().collect(), std::iter::empty());
    rt.dispatch_command(PlayerId(1), "veh", &["sultan".to_owned()], "/veh sultan", &host)
        .unwrap();
    assert_eq!(
        count_client_events(&host.drain_outbound_events(), "cta:vehicles:spawned"),
        1,
        "the owner needs a live vehicle before the lock burst"
    );
    for _ in 0..20 {
        fire(&mut rt, PlayerId(1), "cta:vehicles:toggleLock", vec![]);
    }
    let locks = count_client_events(&host.drain_outbound_events(), "cta:vehicles:lockChanged");
    assert!((1..=5).contains(&locks), "lock broadcasts in one burst: {locks}");
}

#[test]
fn perm02_default_group_lookup_hits_the_db_once_per_identity() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingPermsDb {
        selects: AtomicUsize,
    }
    impl DbBridge for CountingPermsDb {
        fn query(&self, resource: &str, sql: &str, _params: &[DbValue]) -> Result<Vec<DbRow>, String> {
            if resource == "americasm-permissions" && sql.contains("res_americasm_permissions_groups") {
                self.selects.fetch_add(1, Ordering::SeqCst);
                return Ok(Vec::new());
            }
            Err(format!("unsupported mock query for {resource}: {sql}"))
        }
        fn execute(&self, _resource: &str, _sql: &str, _params: &[DbValue]) -> Result<u64, String> {
            Ok(1)
        }
    }

    let db = Arc::new(CountingPermsDb::default());
    let mut catalog = ResourceCatalog::new(repo_resources_dir());
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.set_db_bridge(Some(Arc::clone(&db) as Arc<dyn DbBridge>));
    for bundle in catalog.start_with_deps("americasm-permissions").expect("start") {
        rt.load_resource(&bundle, &host).expect("load");
        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(bundle.name().to_owned())],
            },
            &host,
        )
        .expect("onResourceStart");
    }
    host.set_player_identifier(PlayerId(1), "cta:9999000000000000000000000000aaaa".to_owned());
    let perm = "americasm-permissions";
    let allowed = |rt: &mut LuaScriptRuntime| {
        rt.call_export(perm, "IsAllowed", vec![ScriptValue::Int(1), ScriptValue::Str("admin.kick".to_owned())], &host)
            .unwrap()
    };
    let selects = || db.selects.load(Ordering::SeqCst);

    for _ in 0..10 {
        assert_eq!(allowed(&mut rt), ScriptValue::Bool(false));
    }
    assert_eq!(selects(), 1, "default-group checks must be served from the cache");

    // setGroup invalidates and needs no further SELECT.
    rt.call_export(perm, "SetGroup", vec![ScriptValue::Int(1), ScriptValue::Str("mod".to_owned())], &host)
        .unwrap();
    assert_eq!(allowed(&mut rt), ScriptValue::Bool(true));
    assert_eq!(selects(), 1);

    // playerDropped invalidates: the next check reloads once.
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDropped".to_owned(),
            source: None,
            args: vec![ScriptValue::Int(1)],
        },
        &host,
    )
    .unwrap();
    assert_eq!(allowed(&mut rt), ScriptValue::Bool(false));
    assert_eq!(allowed(&mut rt), ScriptValue::Bool(false));
    assert_eq!(selects(), 2);

    // A different identity on the same slot is looked up again.
    host.set_player_identifier(PlayerId(1), "cta:9999000000000000000000000000bbbb".to_owned());
    assert_eq!(allowed(&mut rt), ScriptValue::Bool(false));
    assert_eq!(selects(), 3);
}

#[test]
fn garage01_spawned_vehicles_are_ephemeral_and_removed_on_stop() {
    use americasm_scripting::ServerWorldOp;

    let econ = Arc::new(MockEconomyBridge::default());
    let db = Arc::new(MockResourceDb::default());
    let (mut rt, host) = boot_persistence_runtime(econ, db);
    host.set_player_identifier(PlayerId(1), "cta:ffff0000000000000000000000000001".to_owned());
    let pts: BTreeMap<PlayerId, [f32; 3]> = [(PlayerId(1), [-5365.0_f32, 3468.0, 66.8])].into_iter().collect();
    host.set_player_snapshot(pts.clone());
    rt.sync_host_cache(pts.into_iter().collect(), std::iter::empty());
    let s = |v: &str| ScriptValue::Str(v.to_owned());

    let reg = rt
        .call_export("americasm-garage", "RegisterVehicle", vec![ScriptValue::Int(1), s("sultan"), s("DUPE-01"), s("harbor_central")], &host)
        .unwrap();
    assert_purchase_ok(&reg, true);
    rt.sync_routing_buckets([(PlayerId(1), 7)].into());
    let _ = host.drain_world_ops();
    let spawned = rt
        .call_export("americasm-garage", "SpawnVehicle", vec![ScriptValue::Int(1), s("DUPE-01"), s("harbor_central")], &host)
        .unwrap();
    assert_purchase_ok(&spawned, true);

    let (net_id, persist) = host
        .drain_world_ops()
        .iter()
        .find_map(|op| match op {
            ServerWorldOp::SpawnServerVehicle { resource, net_id, opts, .. } if resource == "americasm-garage" => {
                assert_eq!(opts.routing_bucket, 7, "garage car escaped its owner's world");
                Some((*net_id, opts.persist))
            }
            _ => None,
        })
        .expect("garage spawn op");
    assert!(!persist, "a persisted garage car survives the restart that resets stored = 1");

    rt.unload_resource_with_host("americasm-garage", &host).unwrap();
    let stop_ops = host.drain_world_ops();
    assert!(
        stop_ops
            .iter()
            .any(|op| matches!(op, ServerWorldOp::DeleteServerVehicle { net_id: id } if *id == net_id)),
        "stopping the garage must delete its spawned car: {stop_ops:?}"
    );
}

#[test]
fn info01_admin_checks_fall_back_to_native_ace_without_permissions() {
    let econ = Arc::new(MockEconomyBridge::default());
    let db = Arc::new(MockResourceDb::default());
    let (mut rt, host) = boot_persistence_runtime(econ, db);
    let cta = "cta:abab0000000000000000000000000001";
    host.set_player_identifier(PlayerId(1), cta.to_owned());
    host.ace()
        .lock()
        .unwrap()
        .add_ace(&format!("identifier.{cta}"), "admin.inventory", true, None)
        .unwrap();
    let args: Vec<String> = ["1", "water_bottle", "2"].iter().map(|v| (*v).to_owned()).collect();
    // is_admin = true only passes the engine's restricted-command gate; the Lua check still runs.
    rt.dispatch_command_checked(PlayerId(1), true, "giveitem", &args, "/giveitem 1 water_bottle 2", &host)
        .unwrap();
    assert_eq!(
        rt.call_export(
            "americasm-inventory",
            "HasItem",
            vec![ScriptValue::Int(1), ScriptValue::Str("water_bottle".to_owned()), ScriptValue::Int(2)],
            &host,
        )
        .unwrap(),
        ScriptValue::Bool(true),
        "native ACE must apply when americasm-permissions is not running"
    );
}

#[test]
fn info02_restricted_radio_channels_require_the_matching_permission() {
    let (mut rt, host) = boot_all_server_resources(None);
    let radio = |rt: &mut LuaScriptRuntime| -> ScriptValue {
        match rt
            .call_export("americasm-voice-ui", "GetPlayerVoiceState", vec![ScriptValue::Int(1)], &host)
            .unwrap()
        {
            ScriptValue::Map(m) => m.get("radioFreq").cloned().unwrap_or(ScriptValue::Null),
            other => panic!("voice state: {other:?}"),
        }
    };
    let tune = |rt: &mut LuaScriptRuntime, freq: i64| {
        rt.dispatch_event(
            &ScriptEvent {
                name: "cta:voice:setRadio".to_owned(),
                source: Some(PlayerId(1)),
                args: vec![ScriptValue::Int(freq)],
            },
            &host,
        )
        .unwrap();
    };

    tune(&mut rt, 5);
    assert_eq!(radio(&mut rt), ScriptValue::Int(0), "default group must not join a government channel");
    tune(&mut rt, 500);
    assert_eq!(radio(&mut rt), ScriptValue::Int(500), "open channels stay open");

    rt.call_export(
        "americasm-permissions",
        "SetGroup",
        vec![ScriptValue::Int(1), ScriptValue::Str("police".to_owned())],
        &host,
    )
    .unwrap();
    tune(&mut rt, 5);
    assert_eq!(radio(&mut rt), ScriptValue::Int(5));
    tune(&mut rt, 15);
    assert_eq!(radio(&mut rt), ScriptValue::Int(5), "police must not join the EMS channels");
}

#[test]
fn freeroam_death_lies_downed_briefly_by_default() {
    let (mut rt, host) = boot_all_server_resources_with_preset(None, "freeroam");
    let p1 = PlayerId(1);
    let positions: BTreeMap<PlayerId, [f32; 3]> = [(p1, [-5340.0, 3495.0, 66.8])].into_iter().collect();
    host.set_player_snapshot(positions.clone());
    rt.sync_host_cache(positions.into_iter().collect(), std::iter::empty());
    let _ = host.drain_outbound_events();
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDied".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Int(1),
                ScriptValue::Int(0),
                ScriptValue::Int(0),
                ScriptValue::Float(-5340.0),
                ScriptValue::Float(3495.0),
                ScriptValue::Float(66.8),
            ],
        },
        &host,
    )
    .unwrap();
    // The player lies on the floor (playtest 2026-12-10), with the short freeroam wait.
    rt.tick(3_100, &host).expect("server tick");
    assert_eq!(
        rt.call_export(
            "americasm-death-respawn",
            "IsDowned",
            vec![ScriptValue::Int(1)],
            &host
        )
        .unwrap(),
        ScriptValue::Bool(true)
    );
    let downed = host
        .drain_outbound_events()
        .into_iter()
        .find_map(|e| match e {
            OutboundEvent::Client { name, args, .. } if name == "cta:death:downed" => Some(args),
            _ => None,
        })
        .expect("downed event");
    let info = format!("{downed:?}");
    assert!(
        info.contains("respawnTimerSecs") && info.contains("10"),
        "{info}"
    );
}

#[test]
fn freeroam_death_respawns_at_once_and_join_spawn_is_configurable() {
    let (mut rt, host) = boot_all_server_resources_with_convars(
        None,
        "freeroam",
        &[("amdeath_downed_state", "off")],
    );
    let p1 = PlayerId(1);
    let positions: BTreeMap<PlayerId, [f32; 3]> =
        [(p1, [-5340.0, 3495.0, 66.8])].into_iter().collect();
    host.set_player_snapshot(positions.clone());
    rt.sync_host_cache(positions.into_iter().collect(), std::iter::empty());
    let _ = host.drain_dirty_state_bags();

    // Downed state off: the player is respawned and stays flagged alive.
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDied".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Int(1),
                ScriptValue::Int(0),
                ScriptValue::Int(0),
                ScriptValue::Float(-5340.0),
                ScriptValue::Float(3495.0),
                ScriptValue::Float(66.8),
            ],
        },
        &host,
    )
    .unwrap();
    // The hospital respawn follows after the freeroam delay (3 s), once the death has played out.
    rt.tick(3_100, &host).expect("server tick");
    assert_eq!(
        rt.call_export("americasm-death-respawn", "IsDowned", vec![ScriptValue::Int(1)], &host).unwrap(),
        ScriptValue::Bool(false)
    );
    let last_alive = host
        .drain_dirty_state_bags()
        .into_iter()
        .rfind(|(_, k, _, _)| k == "spawn:alive")
        .map(|(_, _, v, _)| v);
    assert_eq!(last_alive, Some(BagValue::Bool(true)));

    // No join spawn by default: the client keeps its own boot spawn.
    assert_eq!(
        rt.call_export("americasm-spawnmanager", "getDefaultSpawn", vec![], &host).unwrap(),
        ScriptValue::Null
    );
    // The console sets one; a joining player is sent there.
    rt.dispatch_command_checked(
        PlayerId::NONE,
        true,
        "setdefaultspawn",
        &["-5200.5".into(), "3600.25".into(), "70".into(), "90".into()],
        "setdefaultspawn -5200.5 3600.25 70 90",
        &host,
    )
    .unwrap();
    let spawn = format!("{:?}", rt.call_export("americasm-spawnmanager", "getDefaultSpawn", vec![], &host).unwrap());
    assert!(spawn.contains("-5200.5") && spawn.contains("3600.25"), "{spawn}");
    let _ = host.drain_outbound_events();
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerJoining".to_owned(),
            source: None,
            args: vec![ScriptValue::Int(2), ScriptValue::Str("Joiner".into())],
        },
        &host,
    )
    .unwrap();
    assert!(
        host.drain_outbound_events().iter().any(
            |e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:spawn:ServerRespawn")
        ),
        "joining player gets the default spawn"
    );
    // Invalid input is refused and the saved spawn stays.
    rt.dispatch_command_checked(
        PlayerId::NONE,
        true,
        "setdefaultspawn",
        &["nan".into(), "1".into(), "1".into()],
        "setdefaultspawn nan 1 1",
        &host,
    )
    .unwrap();
    let spawn = format!("{:?}", rt.call_export("americasm-spawnmanager", "getDefaultSpawn", vec![], &host).unwrap());
    assert!(spawn.contains("-5200.5"), "{spawn}");
}

#[test]
fn review_voice_range_is_local() {
    let mut catalog = ResourceCatalog::new(repo_resources_dir());
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty());
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    for bundle in catalog.start_with_deps("americasm-voice-ui").unwrap() {
        rt.load_resource(&bundle, &host).unwrap();
    }
    let local = americasm_scripting::LocalPlayerSnapshot {
        player_id: PlayerId(1),
        ..Default::default()
    };
    host.set_local_player_snapshot(local.clone());
    rt.sync_local_player_snapshot(local);
    for (id, range, expected) in [(2, "shout", "normal"), (1, "whisper", "whisper")] {
        rt.sync_host_cache(
            HashMap::new(),
            [(
                BagTarget::Player(PlayerId(id)),
                "player:voice_mode".into(),
                BagValue::Str(range.into()),
            )],
        );
        rt.dispatch_state_bag_changes(&host).unwrap();
        let ScriptValue::Map(hud) = rt
            .call_export("americasm-voice-ui", "GetVoiceHudState", vec![], &host)
            .unwrap()
        else {
            panic!("expected voice HUD");
        };
        assert_eq!(
            hud.get("range_id"),
            Some(&ScriptValue::Str(expected.into()))
        );
    }
}

#[test]
fn review_freeroam_death_claims_and_releases_the_delay() {
    let (mut rt, host) = boot_all_server_resources_with_convars(
        None,
        "freeroam",
        &[("amdeath_downed_state", "off")],
    );
    let me = PlayerId(1);
    let pos = [-5340., 3495., 66.8];
    host.set_player_snapshot([(me, pos)].into_iter().collect());
    rt.sync_host_cache([(me, pos)].into_iter().collect(), std::iter::empty());
    let _ = host.drain_dirty_state_bags();
    let _ = host.drain_world_ops();
    rt.dispatch_command(me, "respawn", &[], "/respawn", &host)
        .unwrap();
    assert!(host.drain_world_ops().is_empty(), "alive player moved");
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDied".into(),
            source: None,
            args: vec![
                ScriptValue::Int(1),
                ScriptValue::Float(-5340.),
                ScriptValue::Float(3495.),
                ScriptValue::Float(66.8),
            ],
        },
        &host,
    )
    .unwrap();
    let pending = |expected| {
        host.drain_dirty_state_bags()
            .into_iter()
            .any(|(target, key, value, replicated)| {
                target == BagTarget::Player(me)
                    && key == "death:respawnPending"
                    && value == BagValue::Bool(expected)
                    && !replicated
            })
    };
    assert!(pending(true));
    assert!(host.drain_world_ops().is_empty());
    rt.tick(3_100, &host).unwrap();
    assert!(pending(false));
    assert_eq!(
        host.drain_world_ops()
            .iter()
            .filter(|op| matches!(op,
        americasm_scripting::ServerWorldOp::RevivePlayer {target_id, ..} if *target_id == me))
            .count(),
        1
    );
}

fn ok_is(value: &ScriptValue, expected: bool) -> bool {
    format!("{value:?}").contains(&format!("\"ok\": Bool({expected})"))
}

#[test]
fn review_r52_r58_pickup_never_leaves_two_copies_and_respects_buckets() {
    let econ = Arc::new(MockEconomyBridge::default());
    let db = Arc::new(MockResourceDb::default());
    let (a, b, c) = (
        "cta:cdcd0000000000000000000000000011",
        "cta:cdcd0000000000000000000000000012",
        "cta:cdcd0000000000000000000000000013",
    );
    let inv = "americasm-inventory";
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    let row = |owner: &str| {
        db.inv_items
            .lock()
            .unwrap()
            .get(&(owner.to_owned(), "water_bottle".to_owned()))
            .copied()
    };
    let (mut rt, host) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
    for (pid, id) in [(1u16, a), (2, b), (3, c)] {
        host.set_player_identifier(PlayerId(pid), id.to_owned());
    }
    let pts: BTreeMap<PlayerId, [f32; 3]> = (1..=3)
        .map(|p| (PlayerId(p), [0.0_f32, 0.0, 70.0]))
        .collect();
    host.set_player_snapshot(pts.clone());
    rt.sync_host_cache(pts.into_iter().collect(), std::iter::empty());
    // Player 2 is in a parallel instance at the very same coordinates.
    rt.sync_routing_buckets(
        [(PlayerId(1), 0), (PlayerId(2), 7), (PlayerId(3), 0)]
            .into_iter()
            .collect(),
    );
    rt.call_export(inv, "AddItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(20)], &host)
        .unwrap();
    let d = rt
        .call_export(inv, "DropItem", vec![ScriptValue::Int(1), s("water_bottle"), ScriptValue::Int(2)], &host)
        .unwrap();
    assert!(ok_is(&d, true), "{d:?}");
    let pick = |rt: &mut LuaScriptRuntime, pid: i64| {
        rt.call_export(inv, "PickupDrop", vec![ScriptValue::Int(pid), ScriptValue::Int(1)], &host)
            .unwrap()
    };

    // R58: the other bucket cannot see or take the drop, even standing on top of it.
    assert!(ok_is(&pick(&mut rt, 2), false));
    assert_eq!(row(b), None);
    assert_eq!(row(a), Some(20));

    // R52: the owner's row cannot be rewritten -> the pickup fails and nothing is duplicated.
    db.failing_inventory_owners.lock().unwrap().push(a.to_owned());
    assert!(ok_is(&pick(&mut rt, 3), false));
    assert_eq!(row(c), None, "picker must not be credited before the owner's escrow is released");
    assert_eq!(row(a), Some(20));
    db.failing_inventory_owners.lock().unwrap().clear();

    // The picker's credit fails -> the drop and the owner's escrow are restored.
    db.failing_inventory_owners.lock().unwrap().push(c.to_owned());
    assert!(ok_is(&pick(&mut rt, 3), false));
    assert_eq!(row(a), Some(20), "owner keeps the escrowed item");
    assert_eq!(row(c), None);
    db.failing_inventory_owners.lock().unwrap().clear();

    // With the failures gone the very same drop can still be picked up exactly once.
    assert!(ok_is(&pick(&mut rt, 3), true));
    assert_eq!(row(a), Some(18));
    assert_eq!(row(c), Some(2));
    assert!(ok_is(&pick(&mut rt, 3), false), "a drop can only be taken once");
    assert_eq!(row(c), Some(2));
}

#[test]
fn review_r53_styling_purchase_is_confirmed_or_refunded() {
    let (mut rt, host) = boot_all_server_resources(None);
    let p2 = PlayerId(2);
    host.set_player_identifier(p2, "cta:22222222222222222222222222222222".to_owned());
    let pos: HashMap<PlayerId, [f32; 3]> = [(p2, [-5333.0_f32, 3481.0, 66.8])].into_iter().collect();
    host.set_player_snapshot(pos.iter().map(|(k, v)| (*k, *v)).collect());
    let locked_with = |look: &str| {
        [(
            BagTarget::Player(p2),
            "character:appearance".to_owned(),
            BagValue::Str(look.to_owned()),
        )]
    };
    rt.sync_host_cache(pos.clone(), locked_with(r#"{"first":"Sam","last":"Morgan","top":[1,0]}"#));
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    let cash = |rt: &mut LuaScriptRuntime| {
        rt.call_export("americasm-economy", "GetMoney", vec![ScriptValue::Int(2), s("cash")], &host)
            .unwrap()
    };
    rt.call_export("americasm-economy", "SetMoney", vec![ScriptValue::Int(2), s("cash"), ScriptValue::Int(500)], &host)
        .unwrap();
    let buy = |rt: &mut LuaScriptRuntime| {
        rt.call_export("americasm-shops", "purchaseItem", vec![ScriptValue::Int(2), s("outfit_street")], &host)
            .unwrap()
    };
    let shop_events = || {
        host.drain_outbound_events()
            .into_iter()
            .filter_map(|e| match e {
                OutboundEvent::Client { name, args, .. } if name == "cta:shops:purchaseResult" => {
                    Some(format!("{args:?}"))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let wait = |rt: &mut LuaScriptRuntime, ms: u64| {
        for _ in 0..(ms / 500) {
            rt.tick(500, &host).unwrap();
        }
    };

    // 1. The server never applies the change: the player is never charged, no success notice.
    let _ = shop_events();
    assert!(ok_is(&buy(&mut rt), true));
    assert_eq!(cash(&mut rt), ScriptValue::Int(500), "nothing is charged before the result");
    let first = shop_events();
    assert!(first.len() == 1 && first[0].contains("pending"), "{first:?}");
    assert!(ok_is(&buy(&mut rt), false), "a second purchase while one is pending");
    wait(&mut rt, 16_000);
    assert_eq!(cash(&mut rt), ScriptValue::Int(500));
    let failed = shop_events();
    assert!(
        failed.len() == 1 && failed[0].contains("not charged") && !failed[0].contains("pending"),
        "{failed:?}"
    );
    assert_eq!(
        rt.call_export("americasm-shops", "getPurchaseHistoryCount", vec![], &host).unwrap(),
        ScriptValue::Int(0)
    );

    // 2. The server accepts the change (new authoritative appearance): charge, then success.
    assert!(ok_is(&buy(&mut rt), true));
    let _ = shop_events();
    rt.sync_host_cache(pos.clone(), locked_with(r#"{"first":"Sam","last":"Morgan","top":[4,0]}"#));
    wait(&mut rt, 1_000);
    let done = shop_events();
    assert!(
        done.len() == 1 && done[0].contains("cash_remaining") && !done[0].contains("pending"),
        "{done:?}"
    );
    assert_eq!(cash(&mut rt), ScriptValue::Int(350));
    assert_eq!(
        rt.call_export("americasm-shops", "getPurchaseHistoryCount", vec![], &host).unwrap(),
        ScriptValue::Int(1)
    );

    // 3. Leaving or a shop restart while an order is pending charges nothing.
    assert!(ok_is(&buy(&mut rt), true));
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDropped".to_owned(),
            source: None,
            args: vec![ScriptValue::Int(2)],
        },
        &host,
    )
    .unwrap();
    rt.sync_host_cache(pos.clone(), locked_with(r#"{"first":"Sam","last":"Morgan","top":[9,0]}"#));
    wait(&mut rt, 16_000);
    assert_eq!(
        rt.call_export("americasm-shops", "getPurchaseHistoryCount", vec![], &host).unwrap(),
        ScriptValue::Int(1),
        "a dropped order is never charged or recorded"
    );
}

#[test]
fn review_r60_unpaid_job_stop_does_not_advance() {
    let (mut rt, host) = boot_all_server_resources(None);
    let p1 = PlayerId(1);
    host.set_player_identifier(p1, "cta:cccc0000000000000000000000000044".to_owned());
    let at: BTreeMap<PlayerId, [f32; 3]> = [(p1, [-5340.0_f32, 3495.0, 66.8])].into_iter().collect();
    host.set_player_snapshot(at.clone());
    rt.sync_host_cache(at.into_iter().collect(), std::iter::empty());
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    rt.call_export("americasm-jobs-starter", "SetPlayerJob", vec![ScriptValue::Int(1), s("delivery")], &host)
        .unwrap();
    rt.call_export("americasm-jobs-starter", "SetOnDuty", vec![ScriptValue::Int(1), ScriptValue::Bool(true)], &host)
        .unwrap();
    // Payroll is down.
    rt.unload_resource_with_host("americasm-economy", &host).unwrap();
    for _ in 0..2 {
        let res = rt
            .call_export("americasm-jobs-starter", "AdvanceCheckpoint", vec![ScriptValue::Int(1)], &host)
            .unwrap();
        let text = format!("{res:?}");
        assert!(ok_is(&res, false) && text.contains("payroll"), "{text}");
    }
    let job = format!(
        "{:?}",
        rt.call_export("americasm-jobs-starter", "GetPlayerJob", vec![ScriptValue::Int(1)], &host)
            .unwrap()
    );
    assert!(job.contains("\"completed\": Int(0)") && job.contains("\"routeIndex\": Int(1)"), "{job}");
}

#[test]
fn garage_failed_registration_refunds_bank_and_never_grants_ownership() {
    for failed_insert in [Err("garage write failed".to_owned()), Ok(0)] {
        let econ = Arc::new(MockEconomyBridge::default());
        econ.seed(1, "bank", 5000);
        let db = Arc::new(MockResourceDb::default());
        let (mut rt, host) = boot_persistence_runtime(Arc::clone(&econ), Arc::clone(&db));
        let pid = PlayerId(1);
        host.set_player_identifier(pid, "cta:ffff0000000000000000000000000071".to_owned());
        let pts = BTreeMap::from([(pid, [-5365.0_f32, 3468.0, 66.8])]);
        host.set_player_snapshot(pts.clone());
        rt.sync_host_cache(pts.into_iter().collect(), std::iter::empty());
        *db.garage_insert_result.lock().unwrap() = Some(failed_insert);
        host.drain_outbound_events();

        assert!(rt.dispatch_command_checked(pid, true, "garage", &["buy".into(), "sultan".into()], "/garage buy sultan", &host).unwrap());
        let events = host.drain_outbound_events();
        assert_eq!(econ.get_money(pid, "bank").unwrap(), 5000, "{events:?}");
        assert!(db.garage_vehicles.lock().unwrap().is_empty());
        assert!(!events.iter().any(|e| matches!(e, OutboundEvent::Client { name, .. } if name == "cta:garage:listUpdated")));
        assert!(events.iter().any(|e| matches!(e, OutboundEvent::Client { name, args, .. }
            if name == "cta:ui:chatMessage" && matches!(args.last(), Some(ScriptValue::Str(msg)) if msg.contains("payment refunded")))), "{events:?}");
    }
}

#[test]
fn review_r61_garage_spawn_is_rolled_back_when_not_persisted() {
    use americasm_scripting::ServerWorldOp;
    let econ = Arc::new(MockEconomyBridge::default());
    let db = Arc::new(MockResourceDb::default());
    let (mut rt, host) = boot_persistence_runtime(econ, Arc::clone(&db));
    host.set_player_identifier(PlayerId(1), "cta:ffff0000000000000000000000000071".to_owned());
    let pts: BTreeMap<PlayerId, [f32; 3]> = [(PlayerId(1), [-5365.0_f32, 3468.0, 66.8])].into_iter().collect();
    host.set_player_snapshot(pts.clone());
    rt.sync_host_cache(pts.into_iter().collect(), std::iter::empty());
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    let g = "americasm-garage";
    let reg = rt
        .call_export(g, "RegisterVehicle", vec![ScriptValue::Int(1), s("sultan"), s("ROLL-01"), s("harbor_central")], &host)
        .unwrap();
    assert!(ok_is(&reg, true), "{reg:?}");
    let _ = host.drain_world_ops();

    *db.fail_garage_updates.lock().unwrap() = true;
    let spawn = |rt: &mut LuaScriptRuntime| {
        rt.call_export(g, "SpawnVehicle", vec![ScriptValue::Int(1), s("ROLL-01"), s("harbor_central")], &host)
            .unwrap()
    };
    assert!(ok_is(&spawn(&mut rt), false), "unconfirmed spawn must not mark the car outside");
    let ops = host.drain_world_ops();
    let spawned = ops.iter().find_map(|op| match op {
        ServerWorldOp::SpawnServerVehicle { net_id, .. } => Some(*net_id),
        _ => None,
    });
    let spawned = spawned.expect("the entity was created");
    assert!(
        ops.iter().any(|op| matches!(op, ServerWorldOp::DeleteServerVehicle { net_id } if *net_id == spawned)),
        "the orphaned entity must be removed: {ops:?}"
    );

    // Still stored, so the player keeps access and a later spawn works.
    *db.fail_garage_updates.lock().unwrap() = false;
    let original = db.garage_vehicles.lock().unwrap().remove("ROLL-01").unwrap();
    assert!(ok_is(&spawn(&mut rt), false), "zero affected rows must roll back a spawn");
    db.garage_vehicles.lock().unwrap().insert("ROLL-01".to_owned(), original);
    assert!(ok_is(&spawn(&mut rt), true));
}

#[test]
fn review_r62_creator_needs_the_authoritative_record_and_grants_from_it() {
    let db = Arc::new(MockResourceDb::default());
    let (mut rt, host) = boot_all_server_resources(Some(Arc::clone(&db)));
    let p1 = PlayerId(1);
    let cta = "cta:cccc0000000000000000000000000062";
    host.set_player_identifier(p1, cta.to_owned());
    let pos: HashMap<PlayerId, [f32; 3]> = [(p1, [0.0_f32, 0.0, 70.0])].into_iter().collect();
    host.set_player_snapshot(pos.iter().map(|(k, v)| (*k, *v)).collect());
    rt.sync_host_cache(pos.clone(), std::iter::empty());
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    let locked = |rt: &mut LuaScriptRuntime| {
        rt.call_export("americasm-character-creator", "IsCharacterLocked", vec![ScriptValue::Int(1)], &host)
            .unwrap()
    };

    // The Lua submit path alone cannot create a lock the server store does not know.
    let forged = rt
        .call_export(
            "americasm-character-creator",
            "CompleteCreator",
            vec![ScriptValue::Int(1), s("Ana"), s("Diaz"), s("human_a")],
            &host,
        )
        .unwrap();
    assert!(ok_is(&forged, false), "{forged:?}");
    assert_eq!(locked(&mut rt), ScriptValue::Bool(false));
    assert!(db.creator_grants.lock().unwrap().is_empty());

    // A character created by the native path (replicated store bag) is granted and locked.
    rt.sync_host_cache(
        pos,
        [(
            BagTarget::Player(p1),
            "character:appearance".to_owned(),
            BagValue::Str(r#"{"first":"Ana","last":"Diaz","model":"0x0000000000000003"}"#.to_owned()),
        )],
    );
    rt.dispatch_state_bag_changes(&host).unwrap();
    assert_eq!(locked(&mut rt), ScriptValue::Bool(true));
    assert!(db.creator_grants.lock().unwrap().contains_key(cta));
}

#[test]
fn review_death_resource_stop_releases_the_respawn_claim() {
    let (mut rt, host) = boot_all_server_resources_with_convars(
        None,
        "freeroam",
        &[("amdeath_downed_state", "off")],
    );
    let me = PlayerId(1);
    let pos = [-5340., 3495., 66.8];
    host.set_player_snapshot([(me, pos)].into_iter().collect());
    rt.sync_host_cache([(me, pos)].into_iter().collect(), std::iter::empty());
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerDied".into(),
            source: None,
            args: vec![
                ScriptValue::Int(1),
                ScriptValue::Float(-5340.),
                ScriptValue::Float(3495.),
                ScriptValue::Float(66.8),
            ],
        },
        &host,
    )
    .unwrap();
    let _ = host.drain_dirty_state_bags();
    rt.dispatch_event(
        &ScriptEvent {
            name: "onResourceStop".to_owned(),
            source: None,
            args: vec![ScriptValue::Str("americasm-death-respawn".to_owned())],
        },
        &host,
    )
    .unwrap();
    rt.unload_resource_with_host("americasm-death-respawn", &host).unwrap();
    let released = host
        .drain_dirty_state_bags()
        .into_iter()
        .any(|(target, key, value, replicated)| {
            target == BagTarget::Player(me)
                && key == "death:respawnPending"
                && value == BagValue::Bool(false)
                && !replicated
        });
    assert!(released, "a restart must not leave the claim set");
}

#[test]
fn m4_radio_and_inventory_handset_end_to_end() {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let server_host = InMemoryHostApi::new();
    let client_host = InMemoryHostApi::new();
    let mut server_rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let mut client_rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());

    let addons = [
        "americasm-lib",
        "americasm-permissions",
        "americasm-voice-ui",
        "americasm-inventory",
    ];
    for res_name in addons {
        let bundles = catalog.start_with_deps(res_name).expect("start addon");
        for bundle in bundles {
            if server_rt.loaded_resources().iter().all(|r| r != bundle.name()) {
                server_rt
                    .load_resource(&bundle, &server_host)
                    .expect("server load");
                client_rt
                    .load_resource(&bundle, &client_host)
                    .expect("client load");
                let start_ev = ScriptEvent {
                    name: "onResourceStart".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(bundle.name().to_owned())],
                };
                server_rt
                    .dispatch_event(&start_ev, &server_host)
                    .expect("server start");
                client_rt
                    .dispatch_event(&start_ev, &client_host)
                    .expect("client start");
            }
        }
    }

    let p1 = PlayerId(1);
    server_host.set_player_identifier(p1, "cta:11111111111111111111111111111111".to_owned());
    let online: BTreeMap<PlayerId, [f32; 3]> = [(p1, [0.0_f32, 0.0, 70.0])].into_iter().collect();
    server_host.set_player_snapshot(online.clone());
    server_rt.sync_host_cache(online.into_iter().collect(), std::iter::empty());

    // RAD-01 & RES-KEY-02: Default "P" keybind opens radio, and no duplicate "N" PTT bind exists.
    let mappings = client_host.key_mappings();
    assert!(
        mappings.iter().any(|m| {
            m.resource == "americasm-voice-ui"
                && m.command == "+americasm_radio"
                && m.key.eq_ignore_ascii_case("P")
        }),
        "RAD-01: americasm-voice-ui must bind +americasm_radio to P, got {mappings:?}"
    );
    assert!(
        !mappings
            .iter()
            .any(|m| m.resource == "americasm-voice-ui" && m.command == "+americasm_voice_ptt"),
        "RES-KEY-02: americasm-voice-ui must not register duplicate N +americasm_voice_ptt"
    );

    let pump_client_local = |rt: &mut LuaScriptRuntime, host: &InMemoryHostApi| {
        for _ in 0..4 {
            let mut pumped = false;
            for ev in host.drain_outbound_events() {
                if let OutboundEvent::Local { name, args, .. } = ev {
                    rt.dispatch_event(
                        &ScriptEvent {
                            name,
                            source: None,
                            args,
                        },
                        host,
                    )
                    .expect("pump local event");
                    pumped = true;
                }
            }
            if !pumped {
                break;
            }
        }
    };

    // RAD-01: Pressing +americasm_radio opens the radio context menu NUI.
    let _ = client_host.drain_outbound_events();
    let _ = client_host.drain_nui_messages();
    assert!(
        client_rt
            .dispatch_command(
                p1,
                "+americasm_radio",
                &[],
                "+americasm_radio",
                &client_host
            )
            .expect("+americasm_radio")
    );
    pump_client_local(&mut client_rt, &client_host);
    let nui_msgs = client_host.drain_nui_messages();
    assert!(
        nui_msgs
            .iter()
            .any(|m| m.payload_json.contains("americasm_radio_menu")
                && m.payload_json.contains("Handheld Radio")),
        "RAD-01: +americasm_radio must open Handheld Radio context menu, got {nui_msgs:?}"
    );

    // RAD-02: /radio with no args fires cta:voice:openRadio to client instead of chat status.
    let _ = server_host.drain_outbound_events();
    assert!(
        server_rt
            .dispatch_command(p1, "radio", &[], "/radio", &server_host)
            .expect("/radio")
    );
    let srv_evs = server_host.drain_outbound_events();
    assert!(
        srv_evs.iter().any(|e| matches!(
            e,
            OutboundEvent::Client { target, name, .. }
                if *target == americasm_proto::EventTarget::Player(p1) && name == "cta:voice:openRadio"
        )),
        "RAD-02: /radio with no args must emit cta:voice:openRadio, got {srv_evs:?}"
    );

    // RAD-04: Restricted channel (1..20) via cta:voice:setRadio returns explicit error to client.
    let _ = server_host.drain_outbound_events();
    server_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:voice:setRadio".to_owned(),
                source: Some(p1),
                args: vec![ScriptValue::Int(1)],
            },
            &server_host,
        )
        .expect("cta:voice:setRadio restricted");
    let radio_evs = server_host.drain_outbound_events();
    let err_args = radio_evs
        .into_iter()
        .find_map(|e| match e {
            OutboundEvent::Client {
                target,
                name,
                args,
                ..
            } if target == americasm_proto::EventTarget::Player(p1) && name == "cta:voice:radioResult" => Some(args),
            _ => None,
        })
        .expect("RAD-04: cta:voice:setRadio must send cta:voice:radioResult on restricted channel");
    assert_eq!(err_args.first(), Some(&ScriptValue::Bool(false)));
    assert!(
        matches!(err_args.get(1), Some(ScriptValue::Str(s)) if s.to_ascii_lowercase().contains("restricted")),
        "RAD-04: error reason must mention restricted, got {err_args:?}"
    );

    // Deliver cta:voice:radioResult error to client and verify error toast is surfaced via NUI.
    let _ = client_host.drain_outbound_events();
    let _ = client_host.drain_nui_messages();
    client_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:voice:radioResult".to_owned(),
                source: None,
                args: err_args,
            },
            &client_host,
        )
        .expect("client cta:voice:radioResult");
    pump_client_local(&mut client_rt, &client_host);
    let toast_msgs = client_host.drain_nui_messages();
    assert!(
        toast_msgs
            .iter()
            .any(|m| m.payload_json.contains("restricted") && m.payload_json.contains("error")),
        "RAD-04: client must surface restricted-channel error toast, got {toast_msgs:?}"
    );

    // RAD-03: Give player radio_handset, verify /use radio_handset opens radio without consuming it.
    let add_res = server_rt
        .call_export(
            "americasm-inventory",
            "AddItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("radio_handset".to_owned()),
                ScriptValue::Int(1),
            ],
            &server_host,
        )
        .expect("AddItem radio_handset");
    assert!(ok_is(&add_res, true), "AddItem failed: {add_res:?}");

    let _ = server_host.drain_outbound_events();
    assert!(
        server_rt
            .dispatch_command(
                p1,
                "use",
                &["radio_handset".to_owned()],
                "/use radio_handset",
                &server_host
            )
            .expect("/use radio_handset")
    );
    let use_evs = server_host.drain_outbound_events();
    assert!(
        use_evs.iter().any(|e| matches!(
            e,
            OutboundEvent::Client { target, name, .. }
                if *target == americasm_proto::EventTarget::Player(p1) && name == "cta:voice:openRadio"
        )),
        "RAD-03: /use radio_handset must emit cta:voice:openRadio, got {use_evs:?}"
    );
    let still_has = server_rt
        .call_export(
            "americasm-inventory",
            "HasItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("radio_handset".to_owned()),
                ScriptValue::Int(1),
            ],
            &server_host,
        )
        .expect("HasItem radio_handset");
    assert_eq!(
        still_has,
        ScriptValue::Bool(true),
        "RAD-03: using radio_handset must NOT consume it"
    );

    // RAD-03: Client C2S cta:inventory:use for radio_handset also opens radio without dropping it.
    let _ = server_host.drain_outbound_events();
    server_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:inventory:use".to_owned(),
                source: Some(p1),
                args: vec![ScriptValue::Str("radio_handset".to_owned())],
            },
            &server_host,
        )
        .expect("cta:inventory:use radio_handset");
    let c2s_use_evs = server_host.drain_outbound_events();
    assert!(
        c2s_use_evs.iter().any(|e| matches!(
            e,
            OutboundEvent::Client { target, name, .. }
                if *target == americasm_proto::EventTarget::Player(p1) && name == "cta:voice:openRadio"
        )),
        "RAD-03: cta:inventory:use radio_handset must emit cta:voice:openRadio, got {c2s_use_evs:?}"
    );

    // RAD-03 + RES-PERF-05: Sync inventory to client (initial sync silent), open [I] Inventory,
    // click Handheld Radio -> opens item action submenu (Open/Drop) instead of dropping on ground!
    let _ = client_host.drain_outbound_events();
    let _ = client_host.drain_nui_messages();
    let mut inv_items = BTreeMap::new();
    inv_items.insert("radio_handset".to_owned(), ScriptValue::Int(1));
    let mut inv_payload = BTreeMap::new();
    inv_payload.insert("items".to_owned(), ScriptValue::Map(inv_items));
    inv_payload.insert("slots".to_owned(), ScriptValue::Int(1));
    inv_payload.insert("maxSlots".to_owned(), ScriptValue::Int(30));
    inv_payload.insert("weightGrams".to_owned(), ScriptValue::Int(600));
    inv_payload.insert("maxWeightGrams".to_owned(), ScriptValue::Int(50000));
    client_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:inventory:updated".to_owned(),
                source: None,
                args: vec![ScriptValue::Map(inv_payload)],
            },
            &client_host,
        )
        .expect("initial cta:inventory:updated");
    pump_client_local(&mut client_rt, &client_host);
    assert!(
        client_host.drain_nui_messages().is_empty(),
        "RES-PERF-05: initial inventory sync must not spam toast"
    );

    assert!(
        client_rt
            .dispatch_command(
                p1,
                "+americasm_inventory",
                &[],
                "+americasm_inventory",
                &client_host
            )
            .expect("+americasm_inventory")
    );
    pump_client_local(&mut client_rt, &client_host);
    let inv_menu_msgs = client_host.drain_nui_messages();
    assert!(
        inv_menu_msgs
            .iter()
            .any(|m| m.payload_json.contains("americasm_inventory_grid")
                && m.payload_json.contains("Handheld Radio x1")
                && m.payload_json.contains("click to use or drop")),
        "RAD-03: inventory grid must show use-or-drop hint, got {inv_menu_msgs:?}"
    );

    // Selecting option 1 in americasm_inventory_grid must open item action submenu, NOT drop!
    let mut sel_payload = BTreeMap::new();
    sel_payload.insert(
        "caller".to_owned(),
        ScriptValue::Str("americasm-inventory".to_owned()),
    );
    sel_payload.insert(
        "id".to_owned(),
        ScriptValue::Str("americasm_inventory_grid".to_owned()),
    );
    sel_payload.insert("index".to_owned(), ScriptValue::Int(1));
    let _ = client_host.drain_outbound_events();
    let _ = client_host.drain_nui_messages();
    client_rt
        .dispatch_event(
            &ScriptEvent {
                name: "americasm:lib:nui:reply".to_owned(),
                source: None,
                args: vec![
                    ScriptValue::Str("contextSelect".to_owned()),
                    ScriptValue::Map(sel_payload),
                ],
            },
            &client_host,
        )
        .expect("select Handheld Radio in inventory grid");
    let after_select_evs = client_host.drain_outbound_events();
    assert!(
        !after_select_evs
            .iter()
            .any(|e| matches!(e, OutboundEvent::Server { name, .. } if name == "cta:inventory:drop")),
        "RAD-03: clicking Handheld Radio in [I] Inventory must NOT immediately drop it! got {after_select_evs:?}"
    );
    for ev in after_select_evs {
        if let OutboundEvent::Local { name, args, .. } = ev {
            client_rt
                .dispatch_event(
                    &ScriptEvent {
                        name,
                        source: None,
                        args,
                    },
                    &client_host,
                )
                .expect("deliver submenu local event");
        }
    }
    let submenu_msgs = client_host.drain_nui_messages();
    assert!(
        submenu_msgs.iter().any(|m| {
            m.payload_json.contains("americasm_inventory_item_actions")
                && m.payload_json.contains("Open Handheld Radio")
                && m.payload_json.contains("Drop 1x Handheld Radio")
        }),
        "RAD-03: clicking Handheld Radio must open Use/Drop submenu, got {submenu_msgs:?}"
    );
}

#[test]
fn m4_in_car_q_radio_wheel_gated_on_vehicle() {
    let dir = repo_resources_dir();
    let mut catalog = ResourceCatalog::new(&dir);
    let (_, errors) = catalog.refresh();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let server_host = InMemoryHostApi::new();
    let client_host = InMemoryHostApi::new();
    let mut server_rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let mut client_rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());

    for res_name in ["americasm-lib", "americasm-permissions", "americasm-voice-ui"] {
        let bundles = catalog.start_with_deps(res_name).expect("start addon");
        for bundle in bundles {
            if server_rt.loaded_resources().iter().all(|r| r != bundle.name()) {
                server_rt
                    .load_resource(&bundle, &server_host)
                    .expect("server load");
                client_rt
                    .load_resource(&bundle, &client_host)
                    .expect("client load");
                let start_ev = ScriptEvent {
                    name: "onResourceStart".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(bundle.name().to_owned())],
                };
                server_rt
                    .dispatch_event(&start_ev, &server_host)
                    .expect("server start");
                client_rt
                    .dispatch_event(&start_ev, &client_host)
                    .expect("client start");
            }
        }
    }

    let p1 = PlayerId(1);
    server_host.set_player_identifier(p1, "cta:22222222222222222222222222222222".to_owned());
    let online: BTreeMap<PlayerId, [f32; 3]> = [(p1, [0.0_f32, 0.0, 70.0])].into_iter().collect();
    server_host.set_player_snapshot(online.clone());
    server_rt.sync_host_cache(online.into_iter().collect(), std::iter::empty());

    // RAD-05: Q in a car belongs to the game's own radio wheel, so this resource binds no car
    // radio key and has no car radio command.
    let mappings = client_host.key_mappings();
    assert!(
        !mappings.iter().any(|m| m.resource == "americasm-voice-ui"
            && (m.command == "+americasm_car_radio" || m.key.eq_ignore_ascii_case("Q"))),
        "RAD-05: americasm-voice-ui must leave Q to the game's radio wheel, got {mappings:?}"
    );
    let snap_car = americasm_scripting::LocalPlayerSnapshot {
        player_id: p1,
        pos: [0.0, 0.0, 70.0],
        heading: 0.0,
        in_vehicle: true,
        ..Default::default()
    };
    client_host.set_local_player_snapshot(snap_car.clone());
    client_rt.sync_local_player_snapshot(snap_car);
    let _ = client_rt.dispatch_command(
        p1,
        "+americasm_car_radio",
        &[],
        "+americasm_car_radio",
        &client_host,
    );
    let hud_car = client_rt
        .call_export("americasm-voice-ui", "GetVoiceHudState", vec![], &client_host)
        .expect("GetVoiceHudState in vehicle");
    let ScriptValue::Map(m_car) = hud_car else {
        panic!("expected hud map");
    };
    assert_eq!(
        m_car.get("car_wheel_open"),
        Some(&ScriptValue::Bool(false)),
        "RAD-05: nothing of ours opens over the game's radio wheel in a car"
    );

    // The server only lets a seated player tune the car radio.
    server_rt.sync_world_vehicles(vec![americasm_scripting::ScriptVehicle {
        net_id: 1,
        occupants: vec![(0, p1)],
        ..Default::default()
    }]);
    // Server validates and syncs cta:voice:setCarStation.
    server_rt
        .dispatch_event(
            &ScriptEvent {
                name: "cta:voice:setCarStation".to_owned(),
                source: Some(p1),
                args: vec![ScriptValue::Str("vice_fm".to_owned())],
            },
            &server_host,
        )
        .expect("cta:voice:setCarStation valid");
    let vst = server_rt
        .call_export(
            "americasm-voice-ui",
            "GetPlayerVoiceState",
            vec![ScriptValue::Int(1)],
            &server_host,
        )
        .expect("GetPlayerVoiceState");
    let ScriptValue::Map(vmap) = vst else {
        panic!("expected voice state map");
    };
    assert_eq!(
        vmap.get("carStation"),
        Some(&ScriptValue::Str("vice_fm".to_owned()))
    );
}

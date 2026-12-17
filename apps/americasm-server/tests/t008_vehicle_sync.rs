//! T-008 Sync fix batch 2 regression tests:
//! - Vehicle sender capture timestamp gated behind `V3_VEHICLE_TIMESTAMP`
//! - `V3_OWNERSHIP_EPOCH` enabled in `CLIENT_IMPLEMENTED` (and `V3_VEHICLE_EXTENDED`, now that the client reads and applies car condition)
//! - Mixed-version compatibility (new client + old server, old client + new server)
//! - Fast driver handoff epoch fencing rejecting stale owner updates (including A -> B -> A race)

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    ClientTransport, ConnectionStatus, Lmp3Capabilities, NetEntityId, PlayerIdentity, PlayerState,
    VehicleState, player_flags,
};
use americasm_server::{EVENT_LMP3_HELLO, Server, ServerConfig, encode_lmp3_caps_payload};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_t008_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn step_all(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    iters: usize,
    sleep_ms: u64,
) {
    for _ in 0..iters {
        let now = Instant::now();
        server.step(now);
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        if sleep_ms > 0 {
            thread::sleep(Duration::from_millis(sleep_ms));
        }
    }
}

fn connect_client(server: &mut Server, addr: SocketAddr, nick: &str) -> ClientTransport {
    let id = PlayerIdentity::generate().expect("generate client identity");
    let mut client = ClientTransport::new();
    client.set_identity(id);
    client
        .connect(&addr.to_string(), nick, 0x1001)
        .expect("connect");
    for _ in 0..120 {
        let now = Instant::now();
        let _ = client.poll();
        server.step(now);
        if client.status() == ConnectionStatus::Connected {
            return client;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("client '{nick}' failed to connect to {addr}");
}

fn negotiate_caps(server: &mut Server, client: &mut ClientTransport, caps: Lmp3Capabilities) {
    let payload = encode_lmp3_caps_payload(caps);
    client
        .send_net_event(EVENT_LMP3_HELLO, &payload)
        .expect("send lmp3 hello");
    step_all(server, &mut [client], 25, 4);
}

#[test]
fn t008_client_implemented_enables_ownership_epoch_and_vehicle_extended() {
    assert!(
        Lmp3Capabilities::CLIENT_IMPLEMENTED.contains(Lmp3Capabilities::V3_OWNERSHIP_EPOCH),
        "CLIENT_IMPLEMENTED must enable V3_OWNERSHIP_EPOCH"
    );
    assert!(
        Lmp3Capabilities::CLIENT_IMPLEMENTED.contains(Lmp3Capabilities::V3_VEHICLE_TIMESTAMP),
        "CLIENT_IMPLEMENTED must enable V3_VEHICLE_TIMESTAMP"
    );
    assert!(
        Lmp3Capabilities::CLIENT_IMPLEMENTED.contains(Lmp3Capabilities::V3_VEHICLE_EXTENDED),
        "CLIENT_IMPLEMENTED must enable V3_VEHICLE_EXTENDED (car condition sync)"
    );
}

#[test]
fn t008_vehicle_capture_timestamp_bypasses_motion_heuristic_and_jitter() {
    let tmp = unique_temp_dir("veh_capture_stamp");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut driver = connect_client(&mut server, addr, "StampDriver");
    negotiate_caps(
        &mut server,
        &mut driver,
        Lmp3Capabilities::CLIENT_IMPLEMENTED,
    );
    assert!(
        driver
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_VEHICLE_TIMESTAMP)
    );

    let driver_pid = driver.local_player_id().expect("driver pid");
    let car_model = americasm_server::rage9_archetype_hash("sultan");

    // Establish initial car + timeline.
    let t0 = driver.local_tick_ms();
    let _ = driver.send_local_state(&PlayerState {
        tick_ms: t0,
        pos: [0.0, 0.0, 10.0],
        veh_pos: [0.0, 0.0, 10.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    let _ = driver.send_vehicle_state_at(
        &VehicleState {
            net_id: NetEntityId::NONE,
            owner: driver_pid,
            model: car_model,
            pos: [0.0, 0.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [20.0, 0.0, 0.0],
            seat_occupants: vec![(0, driver_pid)],
            ..VehicleState::default()
        },
        t0,
    );
    step_all(&mut server, &mut [&mut driver], 25, 4);
    let veh_id = *driver.vehicles().keys().next().expect("vehicle spawned");

    // Simulate a sharp turn + 80 ms sender hitch with NO paired LocalState: capture_ms was taken
    // before the stall, while wall arrival is ~80 ms later. Server MUST record the exact capture_ms.
    let explicit_capture_ms = t0.wrapping_add(45);
    thread::sleep(Duration::from_millis(80));
    let _ = driver.send_vehicle_state_at(
        &VehicleState {
            net_id: veh_id,
            owner: driver_pid,
            model: car_model,
            pos: [1.5, 0.9, 10.0],
            rot_quat: [0.0, 0.0, 0.382_683_43, 0.923_879_5],
            vel: [12.0, 14.0, 0.0],
            ang_vel: [0.0, 0.0, 1.2],
            seat_occupants: vec![(0, driver_pid)],
            ..VehicleState::default()
        },
        explicit_capture_ms,
    );
    step_all(&mut server, &mut [&mut driver], 15, 4);

    assert_eq!(
        server.vehicle_relay_stamp(veh_id),
        Some((driver_pid, u64::from(explicit_capture_ms))),
        "server must record the sender's exact capture timestamp instead of motion heuristic or arrival time"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t008_mixed_version_old_client_and_new_server_sync_cars_and_ignore_unnegotiated_stamp() {
    let tmp = unique_temp_dir("mixed_old_client_new_server");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    // Old client: never negotiates V3_VEHICLE_TIMESTAMP (legacy V2.0 peer).
    let mut old_driver = connect_client(&mut server, addr, "LegacyDriver");
    let mut observer = connect_client(&mut server, addr, "NewObserver");
    negotiate_caps(
        &mut server,
        &mut observer,
        Lmp3Capabilities::CLIENT_IMPLEMENTED,
    );

    let old_pid = old_driver.local_player_id().expect("old pid");
    let car_model = americasm_server::rage9_archetype_hash("cheetah");

    let _ = observer.send_local_state(&PlayerState {
        pos: [5.0, 0.0, 10.0],
        ..PlayerState::default()
    });
    let _ = old_driver.send_local_state(&PlayerState {
        tick_ms: 500,
        pos: [0.0, 0.0, 10.0],
        veh_pos: [0.0, 0.0, 10.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    let _ = old_driver.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        owner: old_pid,
        model: car_model,
        pos: [0.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        vel: [10.0, 0.0, 0.0],
        seat_occupants: vec![(0, old_pid)],
        ..VehicleState::default()
    });
    step_all(&mut server, &mut [&mut old_driver, &mut observer], 30, 4);

    let veh_id = *observer
        .vehicles()
        .keys()
        .next()
        .expect("new server must replicate legacy client's vehicle to observers");

    // Drive forward with legacy LocalVehicleState and verify observer receives updated pose.
    let _ = old_driver.send_local_state(&PlayerState {
        tick_ms: 550,
        pos: [0.5, 0.0, 10.0],
        veh_net_id: veh_id,
        veh_pos: [0.5, 0.0, 10.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    // Even if an unnegotiated peer injects a bogus explicit stamp, server must ignore it because
    // the peer did NOT advertise `V3_VEHICLE_TIMESTAMP`.
    let _ = old_driver.send_vehicle_state_with_stamp_and_epoch(
        &VehicleState {
            net_id: veh_id,
            owner: old_pid,
            model: car_model,
            pos: [0.5, 0.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [10.0, 0.0, 0.0],
            seat_occupants: vec![(0, old_pid)],
            ..VehicleState::default()
        },
        999_999,
        0,
    );
    step_all(&mut server, &mut [&mut old_driver, &mut observer], 20, 4);

    let (_, stamp_ms) = server
        .vehicle_relay_stamp(veh_id)
        .expect("legacy relay stamp");
    assert_ne!(
        stamp_ms, 999_999,
        "server must ignore vehicle capture stamp unless peer negotiated V3_VEHICLE_TIMESTAMP"
    );
    let obs_car = observer.vehicles().get(&veh_id).expect("observer car");
    assert!(
        obs_car.pos[0] >= 0.4,
        "observer must track legacy car pos: {:?}",
        obs_car.pos
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t008_mixed_version_new_client_and_old_server_syncs_cars_without_v3_stamp() {
    let tmp = unique_temp_dir("mixed_new_client_old_server");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    // Simulate an older server that only negotiates legacy 2.0 caps (0x1D1: no V3_VEHICLE_TIMESTAMP
    // and no V3_OWNERSHIP_EPOCH).
    let legacy_server_caps = Lmp3Capabilities::from_raw(0x1D1);
    let mut new_driver = connect_client(&mut server, addr, "NewDriver");
    let mut observer = connect_client(&mut server, addr, "LegacyObserver");
    negotiate_caps(&mut server, &mut new_driver, legacy_server_caps);

    assert!(
        !new_driver
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_VEHICLE_TIMESTAMP),
        "new client connected to old server must not negotiate V3_VEHICLE_TIMESTAMP"
    );
    assert!(
        !new_driver
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_OWNERSHIP_EPOCH),
        "new client connected to old server must not negotiate V3_OWNERSHIP_EPOCH"
    );

    let driver_pid = new_driver.local_player_id().expect("driver pid");
    let car_model = americasm_server::rage9_archetype_hash("sultan");

    let _ = observer.send_local_state(&PlayerState {
        pos: [15.0, 0.0, 10.0],
        ..PlayerState::default()
    });
    let _ = new_driver.send_local_state(&PlayerState {
        tick_ms: 1_000,
        pos: [10.0, 0.0, 10.0],
        veh_pos: [10.0, 0.0, 10.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    // Even when caller passes explicit capture_ms, send_vehicle_state_at strips it on the wire
    // because the server did not advertise V3_VEHICLE_TIMESTAMP; car still syncs cleanly!
    let _ = new_driver.send_vehicle_state_at(
        &VehicleState {
            net_id: NetEntityId::NONE,
            owner: driver_pid,
            model: car_model,
            pos: [10.0, 0.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [12.0, 0.0, 0.0],
            seat_occupants: vec![(0, driver_pid)],
            ..VehicleState::default()
        },
        777_777,
    );
    step_all(&mut server, &mut [&mut new_driver, &mut observer], 30, 4);

    let veh_id = *observer
        .vehicles()
        .keys()
        .next()
        .expect("old server must still sync vehicle from new client");
    let (_, stamp_ms) = server
        .vehicle_relay_stamp(veh_id)
        .expect("relay stamp present");
    assert_ne!(
        stamp_ms, 777_777,
        "client must not send V3 capture stamp to a server without V3_VEHICLE_TIMESTAMP"
    );

    let _ = new_driver.send_vehicle_state_at(
        &VehicleState {
            net_id: veh_id,
            owner: driver_pid,
            model: car_model,
            pos: [14.0, 0.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [12.0, 0.0, 0.0],
            seat_occupants: vec![(0, driver_pid)],
            ..VehicleState::default()
        },
        777_888,
    );
    step_all(&mut server, &mut [&mut new_driver, &mut observer], 20, 4);
    let obs_car = observer.vehicles().get(&veh_id).expect("observer car");
    assert!(
        obs_car.pos[0] >= 13.5,
        "observer must receive updated car position from new client on old server: {:?}",
        obs_car.pos
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t008_fast_driver_handoff_epoch_fencing_rejects_stale_owner_and_aba_race() {
    let tmp = unique_temp_dir("fast_handoff_epoch");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut alice = connect_client(&mut server, addr, "Alice");
    let mut bob = connect_client(&mut server, addr, "Bob");
    negotiate_caps(
        &mut server,
        &mut alice,
        Lmp3Capabilities::CLIENT_IMPLEMENTED,
    );
    negotiate_caps(&mut server, &mut bob, Lmp3Capabilities::CLIENT_IMPLEMENTED);

    let alice_pid = alice.local_player_id().expect("alice pid");
    let bob_pid = bob.local_player_id().expect("bob pid");
    let car_model = americasm_server::rage9_archetype_hash("sultan");

    // 1. Alice spawns and drives the car -> learns owner_epoch == 1.
    let _ = alice.send_local_state(&PlayerState {
        pos: [10.0, 0.0, 10.0],
        veh_pos: [10.0, 0.0, 10.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    let _ = bob.send_local_state(&PlayerState {
        pos: [12.0, 0.0, 10.0],
        ..PlayerState::default()
    });
    let _ = alice.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        owner: alice_pid,
        model: car_model,
        pos: [10.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        seat_occupants: vec![(0, alice_pid)],
        ..VehicleState::default()
    });
    step_all(&mut server, &mut [&mut alice, &mut bob], 30, 5);

    let veh_id = *alice
        .vehicles()
        .keys()
        .chain(bob.vehicles().keys())
        .next()
        .expect("vehicle must spawn");
    let epoch1 = alice
        .entity_owner_epoch(veh_id)
        .expect("creator must receive initial owner_epoch = 1");
    assert_eq!(epoch1, 1);

    // 2. Fast driver handoff: Alice exits and Bob immediately enters seat 0 -> epoch >= 2.
    let _ = alice.send_local_state(&PlayerState {
        pos: [10.0, 2.0, 10.0],
        seat_idx: -1,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut alice, &mut bob], 8, 4);

    let _ = bob.send_local_state(&PlayerState {
        pos: [10.0, 0.0, 10.0],
        veh_net_id: veh_id,
        veh_model: car_model,
        veh_pos: [10.0, 0.0, 10.0],
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut alice, &mut bob], 25, 4);

    let epoch2 = bob
        .entity_owner_epoch(veh_id)
        .expect("new driver must receive EVENT_LMP3_OWNERSHIP_EPOCH on fast handoff");
    assert!(epoch2 >= 2, "expected epoch >= 2, got {epoch2}");
    assert_eq!(server.entity_authority().owner_of(veh_id), Some(bob_pid));

    // 3. Stale in-flight unreliable vehicle update from Alice (epoch 1) vs Bob's fresh update (epoch 2).
    let _ = alice.send_vehicle_state_with_stamp_and_epoch(
        &VehicleState {
            net_id: veh_id,
            owner: alice_pid,
            model: car_model,
            pos: [999.0, 999.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            ..VehicleState::default()
        },
        alice.local_tick_ms(),
        epoch1,
    );
    let _ = bob.send_vehicle_state(&VehicleState {
        net_id: veh_id,
        owner: bob_pid,
        model: car_model,
        pos: [14.0, 1.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        vel: [4.0, 0.0, 0.0],
        seat_occupants: vec![(0, bob_pid)],
        ..VehicleState::default()
    });
    step_all(&mut server, &mut [&mut alice, &mut bob], 20, 4);

    let pos_after_bob = server.vehicle_pos(veh_id).expect("vehicle pos");
    assert!(
        (pos_after_bob[0] - 14.0).abs() < 0.5 && (pos_after_bob[1] - 1.0).abs() < 0.5,
        "Bob's fresh-epoch update must win over Alice's stale-epoch update; got {pos_after_bob:?}"
    );
    let stats_json = server.onesync_stats_json();
    assert!(
        !stats_json.contains(r#""stale_epoch_rejects_total":0"#),
        "stale-epoch unreliable update must increment stale_epoch_rejects_total: {stats_json}"
    );

    // 4. Rapid A -> B -> A handoff: Alice re-enters driver seat (epoch >= 3). Even though Alice
    // is the current owner again, a delayed packet stamped with Alice's old epoch1 MUST still be
    // rejected by epoch fencing!
    let _ = bob.send_local_state(&PlayerState {
        pos: [14.0, 3.0, 10.0],
        seat_idx: -1,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut alice, &mut bob], 8, 4);
    let _ = alice.send_local_state(&PlayerState {
        pos: [14.0, 1.0, 10.0],
        veh_net_id: veh_id,
        veh_model: car_model,
        veh_pos: [14.0, 1.0, 10.0],
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut alice, &mut bob], 25, 4);

    let epoch3 = alice
        .entity_owner_epoch(veh_id)
        .expect("Alice must receive bumped epoch on A->B->A handoff");
    assert!(
        epoch3 > epoch2,
        "expected epoch3 > epoch2 ({epoch3} vs {epoch2})"
    );

    let _ = alice.send_vehicle_state_with_stamp_and_epoch(
        &VehicleState {
            net_id: veh_id,
            owner: alice_pid,
            model: car_model,
            pos: [-500.0, -500.0, 10.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            ..VehicleState::default()
        },
        alice.local_tick_ms(),
        epoch1,
    );
    step_all(&mut server, &mut [&mut alice, &mut bob], 15, 4);

    let pos_after_aba = server
        .vehicle_pos(veh_id)
        .expect("vehicle pos after A->B->A");
    assert!(
        (pos_after_aba[0] - 14.0).abs() < 1.0,
        "delayed epoch1 packet from re-acquired owner Alice must be rejected; got {pos_after_aba:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

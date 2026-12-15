//! T-023 Direct Position Relay (`<= 10 ms` batching) regression & latency tests.
//!
//! Verifies Sync Gap #10:
//! 1. Incoming player position updates relay to visible observers well before the 25 Hz (40 ms)
//!    server tick fires (`<= 10 ms` batching window).
//! 2. Incoming vehicle position updates (both paired with driver `LocalState` and standalone
//!    `LocalVehicleState`) relay well before the 25 Hz tick with accurate server timestamps.
//! 3. Spatial scoping (`SpatialHashGrid`), routing bucket isolation, and `Mid`/`Far` LOD cadence
//!    throttling remain strictly intact on the direct relay path.
//! 4. Per-client `max_egress_bytes_per_sec` bandwidth caps and `<= 10 ms` burst coalescing are
//!    enforced without exceeding configured egress budgets.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    ClientTransport, ConnectionStatus, Lmp3Capabilities, NetEntityId, PlayerIdentity, PlayerState,
    VehicleState, player_flags,
};
use americasm_server::{
    BlipMode, EVENT_LMP3_HELLO, OneSyncPopulationMode, RateLimitPolicy, Server, ServerConfig,
    encode_lmp3_caps_payload,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_t023_{}_{}_{}",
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

fn connect_client(server: &mut Server, addr: SocketAddr, nick: &str) -> ClientTransport {
    let id = PlayerIdentity::generate().expect("generate client identity");
    let mut client = ClientTransport::new();
    client.set_identity(id);
    client
        .connect(&addr.to_string(), nick, 0x1001)
        .expect("connect");
    for _ in 0..160 {
        let now = Instant::now();
        let _ = client.poll();
        server.step(now);
        if client.status() == ConnectionStatus::Connected {
            return client;
        }
        thread::sleep(Duration::from_millis(3));
    }
    panic!("client '{nick}' failed to connect to {addr}");
}

fn negotiate_caps(server: &mut Server, client: &mut ClientTransport, caps: Lmp3Capabilities) {
    let payload = encode_lmp3_caps_payload(caps);
    client
        .send_net_event(EVENT_LMP3_HELLO, &payload)
        .expect("send lmp3 hello");
    for _ in 0..40 {
        server.step(Instant::now());
        let _ = client.poll();
        if client.negotiated_lmp3_caps().contains(caps) {
            break;
        }
        thread::sleep(Duration::from_millis(3));
    }
}

fn step_all(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    duration: Duration,
    step_sleep: Duration,
) {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        if !step_sleep.is_zero() {
            thread::sleep(step_sleep);
        }
    }
}

/// Advances until the next 25 Hz server tick has JUST fired so the following tick is a full
/// ~40 ms away, giving a clean window to prove direct relay does not wait for the 25 Hz tick.
fn align_right_after_server_tick(server: &mut Server, clients: &mut [&mut ClientTransport]) -> u32 {
    let start_tick = server.stats().server_tick;
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        let cur = server.stats().server_tick;
        if cur > start_tick {
            return cur;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("server tick did not advance");
}

#[test]
fn t023_player_position_relays_within_10ms_between_25hz_ticks() {
    let tmp = unique_temp_dir("player_relay_10ms");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut mover = connect_client(&mut server, addr, "RelayMover");
    let mut observer = connect_client(&mut server, addr, "RelayObserver");
    let mover_pid = mover.local_player_id().expect("mover pid");

    // Seed initial poses and let spatial scope establish over a couple of 25 Hz ticks.
    let _ = mover.send_local_state(&PlayerState {
        pos: [10.0, 0.0, 20.0],
        vel: [5.0, 0.0, 0.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = observer.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    step_all(
        &mut server,
        &mut [&mut mover, &mut observer],
        Duration::from_millis(150),
        Duration::from_millis(2),
    );
    assert!(
        observer.remote_players().contains_key(&mover_pid),
        "observer must have mover in scope before measuring relay delay"
    );

    // Align right after a 25 Hz tick fires so the next 25 Hz tick is ~40 ms away.
    let tick_before = align_right_after_server_tick(&mut server, &mut [&mut mover, &mut observer]);
    thread::sleep(Duration::from_millis(2));

    // Send a fresh position update inside the 40 ms inter-tick gap.
    let target_x = 12.5f32;
    let sent_at = Instant::now();
    let _ = mover.send_local_state(&PlayerState {
        pos: [target_x, 0.0, 20.0],
        vel: [5.0, 0.0, 0.0],
        seq: 2,
        ..PlayerState::default()
    });

    // Step for at most 20 ms (strictly before the next 25 Hz tick at ~40 ms).
    let mut received_latency: Option<Duration> = None;
    let mut tick_when_received = tick_before;
    while sent_at.elapsed() < Duration::from_millis(20) {
        server.step(Instant::now());
        let _ = observer.poll();
        let _ = mover.poll();
        if let Some(rp) = observer.remote_players().get(&mover_pid)
            && let Some(st) = rp.latest_state()
            && st.pos[0] >= target_x - 0.1
        {
            received_latency = Some(sent_at.elapsed());
            tick_when_received = server.stats().server_tick;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }

    let latency = received_latency.expect(
        "player position update must relay before the next 25 Hz tick (within <= 10 ms batching)",
    );
    assert_eq!(
        tick_when_received, tick_before,
        "relay must happen BEFORE the next 25 Hz server tick fires (tick_before={tick_before}, got {tick_when_received})"
    );
    assert!(
        latency <= Duration::from_millis(18),
        "direct player relay latency must stay well below 25 Hz tick wait (got {latency:?})"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t023_vehicle_position_relays_within_10ms_between_25hz_ticks() {
    let tmp = unique_temp_dir("vehicle_relay_10ms");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut driver = connect_client(&mut server, addr, "RelayDriver");
    let mut observer = connect_client(&mut server, addr, "RelayVehObserver");
    negotiate_caps(&mut server, &mut driver, Lmp3Capabilities::CLIENT_IMPLEMENTED);
    negotiate_caps(
        &mut server,
        &mut observer,
        Lmp3Capabilities::CLIENT_IMPLEMENTED,
    );

    let driver_pid = driver.local_player_id().expect("driver pid");
    let car_model = americasm_server::rage9_archetype_hash("sultan");

    let _ = observer.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    let t0 = driver.local_tick_ms();
    let _ = driver.send_local_state(&PlayerState {
        tick_ms: t0,
        pos: [15.0, 0.0, 20.0],
        vel: [15.0, 0.0, 0.0],
        veh_pos: [15.0, 0.0, 20.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        seq: 1,
        ..PlayerState::default()
    });
    let _ = driver.send_vehicle_state_at(
        &VehicleState {
            net_id: NetEntityId::NONE,
            owner: driver_pid,
            model: car_model,
            pos: [15.0, 0.0, 20.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [15.0, 0.0, 0.0],
            seat_occupants: vec![(0, driver_pid)],
            ..VehicleState::default()
        },
        t0,
    );
    step_all(
        &mut server,
        &mut [&mut driver, &mut observer],
        Duration::from_millis(160),
        Duration::from_millis(2),
    );
    let veh_id = *observer
        .vehicles()
        .keys()
        .next()
        .expect("observer must see vehicle before measuring relay latency");
    let initial_veh_ms = observer
        .vehicle_server_time_ms(veh_id)
        .expect("initial vehicle server time");

    // Align right after a 25 Hz tick fires so the next 25 Hz tick is ~40 ms away.
    let tick_before =
        align_right_after_server_tick(&mut server, &mut [&mut driver, &mut observer]);
    thread::sleep(Duration::from_millis(2));

    // Send a standalone vehicle position update (no paired LocalState) well before the next tick.
    let target_x = 18.0f32;
    let capture_ms = driver.local_tick_ms();
    let sent_at = Instant::now();
    let _ = driver.send_vehicle_state_at(
        &VehicleState {
            net_id: veh_id,
            owner: driver_pid,
            model: car_model,
            pos: [target_x, 0.0, 20.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [15.0, 0.0, 0.0],
            seat_occupants: vec![(0, driver_pid)],
            ..VehicleState::default()
        },
        capture_ms,
    );

    let mut received_latency: Option<Duration> = None;
    let mut tick_when_received = tick_before;
    while sent_at.elapsed() < Duration::from_millis(20) {
        server.step(Instant::now());
        let _ = observer.poll();
        let _ = driver.poll();
        if let Some(v) = observer.vehicles().get(&veh_id)
            && v.pos[0] >= target_x - 0.1
        {
            received_latency = Some(sent_at.elapsed());
            tick_when_received = server.stats().server_tick;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }

    let latency = received_latency.expect(
        "vehicle position update must relay before the next 25 Hz tick (within <= 10 ms batching)",
    );
    assert_eq!(
        tick_when_received, tick_before,
        "vehicle relay must happen BEFORE the next 25 Hz server tick fires"
    );
    assert!(
        latency <= Duration::from_millis(18),
        "direct vehicle relay latency must stay well below 25 Hz tick wait (got {latency:?})"
    );
    let updated_veh_ms = observer
        .vehicle_server_time_ms(veh_id)
        .expect("updated vehicle server time");
    assert!(
        updated_veh_ms > initial_veh_ms,
        "direct-relayed vehicle must receive a strictly newer server timestamp ({updated_veh_ms} vs {initial_veh_ms})"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t023_direct_relay_preserves_spatial_scoping_and_routing_buckets() {
    let tmp = unique_temp_dir("scope_and_buckets");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut mover = connect_client(&mut server, addr, "ScopedMover");
    let mut near_obs = connect_client(&mut server, addr, "NearObs");
    let mut far_obs = connect_client(&mut server, addr, "FarObs");
    let mut bucket_obs = connect_client(&mut server, addr, "BucketObs");

    let mover_pid = mover.local_player_id().expect("mover pid");
    let bucket_obs_pid = bucket_obs.local_player_id().expect("bucket obs pid");
    assert!(
        server.set_player_routing_bucket(bucket_obs_pid, 7),
        "move observer to routing bucket 7"
    );

    let _ = mover.send_local_state(&PlayerState {
        pos: [10.0, 0.0, 20.0],
        vel: [4.0, 0.0, 0.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = near_obs.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = far_obs.send_local_state(&PlayerState {
        pos: [900.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = bucket_obs.send_local_state(&PlayerState {
        pos: [5.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });

    step_all(
        &mut server,
        &mut [&mut mover, &mut near_obs, &mut far_obs, &mut bucket_obs],
        Duration::from_millis(160),
        Duration::from_millis(2),
    );

    let tick_before = align_right_after_server_tick(
        &mut server,
        &mut [&mut mover, &mut near_obs, &mut far_obs, &mut bucket_obs],
    );
    thread::sleep(Duration::from_millis(2));

    let target_x = 13.0f32;
    let sent_at = Instant::now();
    let _ = mover.send_local_state(&PlayerState {
        pos: [target_x, 0.0, 20.0],
        vel: [4.0, 0.0, 0.0],
        seq: 2,
        ..PlayerState::default()
    });

    let mut near_got = false;
    while sent_at.elapsed() < Duration::from_millis(20) {
        server.step(Instant::now());
        let _ = near_obs.poll();
        let _ = far_obs.poll();
        let _ = bucket_obs.poll();
        let _ = mover.poll();
        if let Some(rp) = near_obs.remote_players().get(&mover_pid)
            && let Some(st) = rp.latest_state()
            && st.pos[0] >= target_x - 0.1
        {
            near_got = true;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }

    assert!(
        near_got,
        "in-scope same-bucket observer must receive direct relay before the next 25 Hz tick"
    );
    assert_eq!(
        server.stats().server_tick,
        tick_before,
        "relay must complete before next 25 Hz tick"
    );
    assert!(
        far_obs
            .remote_players()
            .get(&mover_pid)
            .and_then(|rp| rp.latest_state())
            .is_none(),
        "out-of-scope observer at 900 m must NEVER receive direct-relayed state"
    );
    assert!(
        bucket_obs
            .remote_players()
            .get(&mover_pid)
            .and_then(|rp| rp.latest_state())
            .is_none(),
        "different-bucket observer must NEVER receive direct-relayed state"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t023_direct_relay_respects_egress_bandwidth_cap_and_batches_bursts() {
    const MOVERS: usize = 10;
    const CAP_BPS: u32 = 4_096;

    let tmp = unique_temp_dir("egress_cap_and_batch");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 32,
        tick_rate_hz: 25,
        max_egress_bytes_per_sec: CAP_BPS,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        rate_limit: RateLimitPolicy {
            handshake_burst: 64.0,
            handshakes_per_sec: 64.0,
            ..RateLimitPolicy::default()
        },
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut movers: Vec<ClientTransport> = (0..MOVERS)
        .map(|i| connect_client(&mut server, addr, &format!("CapMover{i}")))
        .collect();
    let mut observer = connect_client(&mut server, addr, "CapObserver");

    let _ = observer.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    for (i, m) in movers.iter_mut().enumerate() {
        let _ = m.send_local_state(&PlayerState {
            pos: [10.0 + i as f32, 0.0, 20.0],
            vel: [3.0, 0.0, 0.0],
            seq: 1,
            ..PlayerState::default()
        });
    }
    let settle_end = Instant::now() + Duration::from_millis(250);
    while Instant::now() < settle_end {
        server.step(Instant::now());
        for m in &mut movers {
            let _ = m.poll();
        }
        let _ = observer.poll();
        thread::sleep(Duration::from_millis(2));
    }

    // Measure observer wire bytes over 1.0 s while 10 movers send staggered updates every 30 ms.
    let rx_start = observer.rx_wire_bytes();
    let measure_start = Instant::now();
    let mut next_send: Vec<Instant> = (0..MOVERS)
        .map(|i| measure_start + Duration::from_millis((i as u64) * 3))
        .collect();
    let mut seqs = [2u32; MOVERS];
    while measure_start.elapsed() < Duration::from_secs(1) {
        let now = Instant::now();
        let t = now.saturating_duration_since(measure_start).as_secs_f32();
        for (i, m) in movers.iter_mut().enumerate() {
            if now >= next_send[i] {
                next_send[i] += Duration::from_millis(30);
                seqs[i] += 1;
                let _ = m.send_local_state(&PlayerState {
                    pos: [10.0 + i as f32 + t * 3.0, 0.0, 20.0],
                    vel: [3.0, 0.0, 0.0],
                    seq: seqs[i],
                    ..PlayerState::default()
                });
            }
        }
        server.step(Instant::now());
        for m in &mut movers {
            let _ = m.poll();
        }
        let _ = observer.poll();
        thread::sleep(Duration::from_millis(2));
    }

    let rx_bytes = observer.rx_wire_bytes().saturating_sub(rx_start);
    let elapsed_s = measure_start.elapsed().as_secs_f64().max(0.5);
    // Allowed: 1.0 s of `CAP_BPS` + 0.25 s burst bucket (minimum 2x MAX_WIRE_PACKET_SIZE = 2480 B)
    // plus small keepalive/ack allowance.
    let max_allowed = (f64::from(CAP_BPS) * elapsed_s) as u64 + 3_200;
    assert!(
        rx_bytes > 0,
        "observer must receive movement snapshots under egress cap"
    );
    assert!(
        rx_bytes <= max_allowed,
        "direct relay must respect max_egress_bytes_per_sec={CAP_BPS} (got {rx_bytes} B in {elapsed_s:.2} s, max_allowed={max_allowed} B)"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t023_direct_relay_preserves_far_lod_throttling() {
    let tmp = unique_temp_dir("far_lod_throttle");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut mover = connect_client(&mut server, addr, "LodMover");
    let mut near_obs = connect_client(&mut server, addr, "LodNearObs");
    let mut far_obs = connect_client(&mut server, addr, "LodFarObs");
    let mover_pid = mover.local_player_id().expect("mover pid");

    let _ = mover.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        vel: [3.0, 0.0, 0.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = near_obs.send_local_state(&PlayerState {
        pos: [20.0, 0.0, 20.0], // Near (<= 60 m)
        seq: 1,
        ..PlayerState::default()
    });
    let _ = far_obs.send_local_state(&PlayerState {
        pos: [220.0, 0.0, 20.0], // Far (160..320 m, divisor 5 -> 5 Hz)
        seq: 1,
        ..PlayerState::default()
    });
    step_all(
        &mut server,
        &mut [&mut mover, &mut near_obs, &mut far_obs],
        Duration::from_millis(200),
        Duration::from_millis(2),
    );

    let start = Instant::now();
    let mut next_send = start;
    let mut seq = 2u32;
    let mut near_updates = 0u32;
    let mut far_updates = 0u32;
    let mut near_last_ms = near_obs
        .remote_players()
        .get(&mover_pid)
        .and_then(|rp| rp.newest_server_time_ms());
    let mut far_last_ms = far_obs
        .remote_players()
        .get(&mover_pid)
        .and_then(|rp| rp.newest_server_time_ms());

    while start.elapsed() < Duration::from_secs(1) {
        let now = Instant::now();
        if now >= next_send {
            next_send += Duration::from_millis(25);
            seq += 1;
            let t = now.saturating_duration_since(start).as_secs_f32();
            let _ = mover.send_local_state(&PlayerState {
                pos: [t * 3.0, 0.0, 20.0],
                vel: [3.0, 0.0, 0.0],
                seq,
                ..PlayerState::default()
            });
        }
        server.step(Instant::now());
        let _ = mover.poll();
        let _ = near_obs.poll();
        let _ = far_obs.poll();
        if let Some(ms) = near_obs
            .remote_players()
            .get(&mover_pid)
            .and_then(|rp| rp.newest_server_time_ms())
            && near_last_ms.is_none_or(|prev| ms > prev)
        {
            near_last_ms = Some(ms);
            near_updates += 1;
        }
        if let Some(ms) = far_obs
            .remote_players()
            .get(&mover_pid)
            .and_then(|rp| rp.newest_server_time_ms())
            && far_last_ms.is_none_or(|prev| ms > prev)
        {
            far_last_ms = Some(ms);
            far_updates += 1;
        }
        thread::sleep(Duration::from_millis(2));
    }

    assert!(
        near_updates >= 20,
        "Near observer must receive high-rate direct updates (got {near_updates})"
    );
    assert!(
        far_updates > 0 && far_updates <= 12 && far_updates * 2 <= near_updates,
        "Far LOD observer must remain throttled (~5 Hz) vs Near observer (far={far_updates}, near={near_updates})"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t023_end_to_end_relay_latency_distribution_stays_below_10ms_batch_bound() {
    let tmp = unique_temp_dir("latency_distribution");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut mover = connect_client(&mut server, addr, "LatMover");
    let mut observer = connect_client(&mut server, addr, "LatObserver");
    negotiate_caps(&mut server, &mut mover, Lmp3Capabilities::CLIENT_IMPLEMENTED);
    negotiate_caps(
        &mut server,
        &mut observer,
        Lmp3Capabilities::CLIENT_IMPLEMENTED,
    );
    let mover_pid = mover.local_player_id().expect("mover pid");
    let car_model = americasm_server::rage9_archetype_hash("sultan");

    let _ = observer.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    let t0 = mover.local_tick_ms();
    let _ = mover.send_local_state(&PlayerState {
        tick_ms: t0,
        pos: [10.0, 0.0, 20.0],
        vel: [10.0, 0.0, 0.0],
        veh_pos: [10.0, 0.0, 20.0],
        veh_model: car_model,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        seq: 1,
        ..PlayerState::default()
    });
    let _ = mover.send_vehicle_state_at(
        &VehicleState {
            net_id: NetEntityId::NONE,
            owner: mover_pid,
            model: car_model,
            pos: [10.0, 0.0, 20.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [10.0, 0.0, 0.0],
            seat_occupants: vec![(0, mover_pid)],
            ..VehicleState::default()
        },
        t0,
    );
    step_all(
        &mut server,
        &mut [&mut mover, &mut observer],
        Duration::from_millis(160),
        Duration::from_millis(2),
    );
    let veh_id = *observer
        .vehicles()
        .keys()
        .next()
        .expect("observer must see vehicle");

    // Measure 32 updates sent at coprime 23 ms intervals so arrivals uniformly sweep every phase
    // of the 40 ms (25 Hz) tick and 10 ms relay slot grid.
    const SAMPLES: usize = 32;
    let mut player_lat_ms: Vec<f64> = Vec::with_capacity(SAMPLES);
    let mut vehicle_lat_ms: Vec<f64> = Vec::with_capacity(SAMPLES);
    for i in 0..SAMPLES {
        let target_x = 12.0 + (i as f32) * 0.6;
        let capture_ms = mover.local_tick_ms();
        let sent_at = Instant::now();
        let _ = mover.send_vehicle_state_at(
            &VehicleState {
                net_id: veh_id,
                owner: mover_pid,
                model: car_model,
                pos: [target_x, 0.0, 20.0],
                rot_quat: [0.0, 0.0, 0.0, 1.0],
                vel: [10.0, 0.0, 0.0],
                seat_occupants: vec![(0, mover_pid)],
                ..VehicleState::default()
            },
            capture_ms,
        );
        let _ = mover.send_local_state(&PlayerState {
            tick_ms: capture_ms,
            pos: [target_x, 0.0, 20.0],
            vel: [10.0, 0.0, 0.0],
            veh_net_id: veh_id,
            veh_pos: [target_x, 0.0, 20.0],
            veh_model: car_model,
            seat_idx: 0,
            flags: player_flags::IN_VEHICLE,
            seq: (i as u32) + 2,
            ..PlayerState::default()
        });
        let mut p_lat = None;
        let mut v_lat = None;
        let deadline = sent_at + Duration::from_millis(50);
        while Instant::now() < deadline && (p_lat.is_none() || v_lat.is_none()) {
            server.step(Instant::now());
            let _ = observer.poll();
            let _ = mover.poll();
            if p_lat.is_none()
                && observer
                    .remote_players()
                    .get(&mover_pid)
                    .and_then(|rp| rp.latest_state())
                    .is_some_and(|st| st.pos[0] >= target_x - 0.1)
            {
                p_lat = Some(sent_at.elapsed().as_secs_f64() * 1000.0);
            }
            if v_lat.is_none()
                && observer
                    .vehicles()
                    .get(&veh_id)
                    .is_some_and(|v| v.pos[0] >= target_x - 0.1)
            {
                v_lat = Some(sent_at.elapsed().as_secs_f64() * 1000.0);
            }
            thread::sleep(Duration::from_millis(1));
        }
        player_lat_ms.push(p_lat.expect("player update relayed"));
        vehicle_lat_ms.push(v_lat.expect("vehicle update relayed"));
        // Advance to next 23 ms coprime phase.
        let next_send = sent_at + Duration::from_millis(23);
        while Instant::now() < next_send {
            server.step(Instant::now());
            let _ = observer.poll();
            let _ = mover.poll();
            thread::sleep(Duration::from_millis(1));
        }
    }

    player_lat_ms.sort_by(f64::total_cmp);
    vehicle_lat_ms.sort_by(f64::total_cmp);
    let summarize = |v: &[f64]| {
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        let p50 = v[v.len() / 2];
        let p95 = v[(v.len() * 95) / 100];
        let max = *v.last().unwrap();
        (mean, p50, p95, max)
    };
    let (p_mean, p_p50, p_p95, p_max) = summarize(&player_lat_ms);
    let (v_mean, v_p50, v_p95, v_max) = summarize(&vehicle_lat_ms);
    eprintln!(
        "[t023_relay_latency] player mean={p_mean:.2}ms p50={p_p50:.2}ms p95={p_p95:.2}ms max={p_max:.2}ms | vehicle mean={v_mean:.2}ms p50={v_p50:.2}ms p95={v_p95:.2}ms max={v_max:.2}ms"
    );

    assert!(
        p_mean < 12.0 && p_p95 < 18.0,
        "direct player relay mean/p95 must stay well below 25 Hz tick wait (mean={p_mean:.2}ms, p95={p_p95:.2}ms)"
    );
    assert!(
        v_mean < 12.0 && v_p95 < 18.0,
        "direct vehicle relay mean/p95 must stay well below 25 Hz tick wait (mean={v_mean:.2}ms, p95={v_p95:.2}ms)"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, Lmp2Frame, MAX_WIRE_PACKET_SIZE, NetEntityId, PROTOCOL_VERSION, Packet,
    PacketPayload, PlayerId, PlayerIdentity, PlayerState, ReliableChannel, ReliableMsg,
    ServerProfile, SessionCipher, StateBagDelta, StateBagStore, UnreliableMsg, VehicleState,
    VoiceFrame, VoiceRange, client_finish_handshake, decode_packet, encode_client_auth,
    encode_client_hello, encode_packet_into, generate_random_8, generate_x25519_keypair,
    handshake_transcript_hash, parse_lmp2_frame,
};
use americasm_server::{InterestGrid, RateLimitPolicy, Server, ServerConfig, VoiceRouter};

struct BenchClient {
    socket: UdpSocket,
    server_addr: SocketAddr,
    player_id: PlayerId,
    cipher: SessionCipher,
    reliable: ReliableChannel,
    tx_plain: Vec<u8>,
    tx_wire: Vec<u8>,
    rx_plain: Vec<u8>,
    rx_wire: [u8; MAX_WIRE_PACKET_SIZE + 64],
    seen_peers: HashSet<PlayerId>,
    rx_bytes: u64,
    rx_packets: u64,
    rx_state_bags: u64,
    rx_vehicle_snaps: u64,
    rx_voice_frames: u64,
}

impl BenchClient {
    fn connect_batch(server: &mut Server, count: usize, now: &mut Instant) -> Vec<Self> {
        let server_addr = server.local_addr();
        let mut clients: Vec<Self> = Vec::with_capacity(count);

        // Connect in small waves of 16 so Windows loopback UDP buffers never overflow during handshakes.
        let mut idx = 0usize;
        while idx < count {
            let wave = (count - idx).min(16);
            let mut wave_clients = Vec::with_capacity(wave);

            for w in 0..wave {
                let n = idx + w;
                let socket = UdpSocket::bind("127.0.0.1:0").expect("bind client udp");
                socket.set_nonblocking(true).expect("nonblocking");
                let identity = PlayerIdentity::generate().expect("ed25519");
                let (eph_sec, eph_pub) = generate_x25519_keypair().expect("x25519");
                let client_random = generate_random_8().expect("random8");
                let hello =
                    encode_client_hello(client_random, eph_pub, identity.verifying_key_bytes());
                socket.send_to(&hello, server_addr).expect("send hello");
                wave_clients.push((n, socket, identity, eph_sec, eph_pub, client_random));
            }

            server.step(*now);
            *now += Duration::from_millis(2);

            let mut authed = Vec::with_capacity(wave);
            let mut rx_buf = [0u8; MAX_WIRE_PACKET_SIZE + 64];
            for (n, socket, identity, eph_sec, eph_pub, client_random) in wave_clients {
                let (len, _) = recv_spin(&socket, &mut rx_buf, server, now);
                let Lmp2Frame::ServerChallenge {
                    cookie_epoch,
                    cookie_mac,
                    server_static_x25519,
                    server_ed_pub,
                    ..
                } = parse_lmp2_frame(&rx_buf[..len]).expect("challenge frame")
                else {
                    panic!("expected ServerChallenge");
                };
                let transcript = handshake_transcript_hash(
                    &client_random,
                    &eph_pub,
                    &identity.verifying_key_bytes(),
                    &server_static_x25519,
                    &server_ed_pub,
                    cookie_epoch,
                    &cookie_mac,
                );
                let sig = identity.sign(&transcript);
                let auth = encode_client_auth(
                    client_random,
                    cookie_epoch,
                    cookie_mac,
                    eph_pub,
                    identity.verifying_key_bytes(),
                    sig,
                );
                socket.send_to(&auth, server_addr).expect("send auth");
                authed.push((
                    n,
                    socket,
                    eph_sec,
                    server_static_x25519,
                    server_ed_pub,
                    transcript,
                ));
            }

            server.step(*now);
            *now += Duration::from_millis(2);

            let mut joined = Vec::with_capacity(wave);
            for (n, socket, eph_sec, server_static_x25519, server_ed_pub, transcript) in authed {
                let (len, _) = recv_spin(&socket, &mut rx_buf, server, now);
                let Lmp2Frame::ServerHello {
                    session_id,
                    server_eph_pub,
                    server_sig,
                    ..
                } = parse_lmp2_frame(&rx_buf[..len]).expect("server hello")
                else {
                    panic!("expected ServerHello");
                };
                let mut cipher = client_finish_handshake(
                    eph_sec,
                    server_static_x25519,
                    server_ed_pub,
                    transcript,
                    session_id,
                    server_eph_pub,
                    server_sig,
                )
                .expect("finish handshake");
                let mut reliable = ReliableChannel::new();
                let hello_pkt = reliable.queue_reliable(
                    ReliableMsg::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        nickname: format!("Bench-{n}"),
                        ped_model: 0x0000_0000_0000_1002,
                    },
                    *now,
                );
                let mut tx_plain = Vec::with_capacity(256);
                let mut tx_wire = Vec::with_capacity(256);
                encode_packet_into(&hello_pkt, &mut tx_plain).expect("encode hello");
                cipher
                    .encrypt_into(&tx_plain, &mut tx_wire)
                    .expect("encrypt hello");
                socket
                    .send_to(&tx_wire, server_addr)
                    .expect("send inner hello");

                joined.push(Self {
                    socket,
                    server_addr,
                    player_id: PlayerId::NONE,
                    cipher,
                    reliable,
                    tx_plain,
                    tx_wire,
                    rx_plain: Vec::with_capacity(MAX_WIRE_PACKET_SIZE),
                    rx_wire: [0u8; MAX_WIRE_PACKET_SIZE + 64],
                    seen_peers: HashSet::new(),
                    rx_bytes: 0,
                    rx_packets: 0,
                    rx_state_bags: 0,
                    rx_vehicle_snaps: 0,
                    rx_voice_frames: 0,
                });
            }

            // Pump server and drain all clients until this wave has Welcome + assigned PlayerIds.
            for _ in 0..40 {
                server.step(*now);
                *now += Duration::from_millis(2);
                for c in &mut clients {
                    c.drain_incoming(*now);
                }
                for c in &mut joined {
                    c.drain_incoming(*now);
                }
                if joined.iter().all(|c| c.player_id.is_valid()) {
                    break;
                }
                // Give loopback UDP real time to deliver: 40 tight iterations can finish before
                // the macOS kernel hands the inner Hello / Welcome over.
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                joined.iter().all(|c| c.player_id.is_valid()),
                "all clients in wave must receive Welcome"
            );
            clients.extend(joined);
            idx += wave;
        }

        // Flush reliable ACKs so steady-state ticks start clean.
        for _ in 0..5 {
            for c in &mut clients {
                c.flush_ack();
            }
            server.step(*now);
            *now += Duration::from_millis(5);
            for c in &mut clients {
                c.drain_incoming(*now);
            }
        }

        assert_eq!(server.client_count(), count);
        clients
    }

    fn send_packet(&mut self, pkt: &Packet) {
        encode_packet_into(pkt, &mut self.tx_plain).expect("encode");
        self.cipher
            .encrypt_into(&self.tx_plain, &mut self.tx_wire)
            .expect("encrypt");
        let _ = self.socket.send_to(&self.tx_wire, self.server_addr);
    }

    fn flush_ack(&mut self) {
        if self.reliable.needs_ack() {
            let pkt = self.reliable.build_ack_only();
            self.send_packet(&pkt);
        }
    }

    fn send_local_state(&mut self, state: PlayerState) {
        let pkt = self
            .reliable
            .build_unreliable(UnreliableMsg::LocalState(state));
        self.send_packet(&pkt);
    }

    fn send_vehicle_state(&mut self, state: VehicleState) {
        let pkt = self
            .reliable
            .build_unreliable(UnreliableMsg::LocalVehicleState(state));
        self.send_packet(&pkt);
    }

    fn send_voice_frame(&mut self, frame: VoiceFrame) {
        let pkt = self
            .reliable
            .build_unreliable(UnreliableMsg::VoiceFrame(frame));
        self.send_packet(&pkt);
    }

    fn send_state_bag(&mut self, target: BagTarget, key: &str, value: BagValue, now: Instant) {
        let pkt = self.reliable.queue_reliable(
            ReliableMsg::StateBagDelta(StateBagDelta {
                target,
                key: key.to_owned(),
                value,
                revision: 0,
                replicated: true,
            }),
            now,
        );
        self.send_packet(&pkt);
    }

    fn reset_counters(&mut self) {
        self.rx_bytes = 0;
        self.rx_packets = 0;
        self.rx_state_bags = 0;
        self.rx_vehicle_snaps = 0;
        self.rx_voice_frames = 0;
    }

    fn drain_incoming(&mut self, now: Instant) {
        loop {
            match self.socket.recv_from(&mut self.rx_wire) {
                Ok((len, _)) => {
                    self.rx_bytes += len as u64;
                    self.rx_packets += 1;
                    self.cipher
                        .decrypt_into(&self.rx_wire[..len], &mut self.rx_plain)
                        .expect("client AEAD decrypt");
                    let pkt = decode_packet(&self.rx_plain).expect("decode server packet");
                    let _ = self
                        .reliable
                        .process_ack(pkt.header.ack, pkt.header.ack_bits, now);
                    match pkt.payload {
                        PacketPayload::Reliable(msg) => {
                            self.reliable.on_receive_reliable(pkt.header.seq, msg);
                            for ordered in self.reliable.drain_ordered() {
                                match ordered {
                                    ReliableMsg::Welcome { player_id, .. } => {
                                        self.player_id = player_id;
                                    }
                                    ReliableMsg::StateBagDelta(_) => {
                                        self.rx_state_bags += 1;
                                    }
                                    ReliableMsg::StateBagBatch(deltas) => {
                                        self.rx_state_bags += deltas.len() as u64;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                            states, ..
                        }) => {
                            for s in states {
                                self.seen_peers.insert(s.player_id);
                            }
                        }
                        PacketPayload::Unreliable(UnreliableMsg::VehicleSnapshot { .. }) => {
                            self.rx_vehicle_snaps += 1;
                        }
                        PacketPayload::Unreliable(UnreliableMsg::VoiceFrame(_)) => {
                            self.rx_voice_frames += 1;
                        }
                        _ => {}
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(e) => panic!("client recv error: {e}"),
            }
        }
    }
}

fn recv_spin(
    socket: &UdpSocket,
    buf: &mut [u8],
    server: &mut Server,
    now: &mut Instant,
) -> (usize, SocketAddr) {
    for _ in 0..200 {
        match socket.recv_from(buf) {
            Ok(res) => return res,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                server.step(*now);
                *now += Duration::from_millis(1);
                std::thread::yield_now();
            }
            Err(e) => panic!("handshake recv failed: {e}"),
        }
    }
    panic!("timed out waiting for handshake response");
}

struct ScenarioResult {
    players: usize,
    vehicles: usize,
    ticks: usize,
    mean_us: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    max_us: f64,
    bytes_per_player_per_sec: f64,
    tx_pkts_per_tick: f64,
    state_bag_pkts_total: u64,
    min_visible_peers: usize,
}

/// Computes deterministic position for player `i` at tick `t` spanning Near / Mid / Far tiers
/// so InterestGrid's 128 m cells and 120 m / 350 m tiers are realistically exercised.
fn player_pos(i: usize, total: usize, tick: usize) -> ([f32; 3], [f32; 3], f32) {
    let frac = (i as f32) / (total.max(1) as f32);
    let base_radius = if frac < 0.25 {
        25.0 + (i as f32) * 1.2 // Near cluster (<100 m)
    } else if frac < 0.60 {
        160.0 + ((i % 16) as f32) * 9.0 // Mid ring (160..304 m)
    } else {
        420.0 + ((i % 32) as f32) * 24.0 // Far ring (420..1188 m)
    };
    let angle = (i as f32) * 0.71 + (tick as f32) * 0.015;
    let (s, c) = angle.sin_cos();
    let pos = [base_radius * c, base_radius * s, 25.0];
    let vel = [-4.0 * s, 4.0 * c, 0.0];
    (pos, vel, angle)
}

fn run_server_scenario(
    players: usize,
    warmup_ticks: usize,
    measured_ticks: usize,
) -> ScenarioResult {
    let profile = if players <= 32 {
        ServerProfile::Standard
    } else {
        ServerProfile::High
    };
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        profile,
        max_players: players as u16,
        name: format!("PerfBench-{players}"),
        tick_rate_hz: 30,
        client_timeout_ms: 60_000,
        enable_anticheat: true,
        rate_limit: RateLimitPolicy {
            handshake_burst: 10_000.0,
            handshakes_per_sec: 10_000.0,
            packet_burst: 1_000_000.0,
            packets_per_sec: 1_000_000.0,
            event_burst: 100_000.0,
            events_per_sec: 100_000.0,
            chat_burst: 10_000.0,
            chat_per_sec: 10_000.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind bench server");
    let mut sim_now = Instant::now();
    let mut clients = BenchClient::connect_batch(&mut server, players, &mut sim_now);

    let tick_dt = server.tick_interval(); // exact 30 Hz tick interval so every measured step broadcasts
    let vehicle_stride = (players / 16).max(4); // 8 veh @ 32p, 16 @ 64p, 16 @ 256p (keeps loopback recv < 64 KB)
    let voice_stride = (players / 8).max(4);
    let bag_stride = (players / 8).max(4);

    let mut step_times_us: Vec<f64> = Vec::with_capacity(measured_ticks);
    let mut tx_pkts_before = 0u64;
    let mut server_tick_before = 0u32;

    let total_ticks = warmup_ticks + measured_ticks;
    for tick in 0..total_ticks {
        sim_now += tick_dt;

        if tick == warmup_ticks {
            // Verify zero invisible players after warmup (every player has seen all N-1 peers).
            let min_vis = clients
                .iter()
                .map(|c| c.seen_peers.len())
                .min()
                .unwrap_or(0);
            assert_eq!(
                min_vis,
                players - 1,
                "ZERO invisible players invariant violated at {players} players (min_visible={min_vis})"
            );
            for c in &mut clients {
                c.reset_counters();
            }
            tx_pkts_before = server.stats().tx_packets;
            server_tick_before = server.stats().server_tick;
        }

        // 1. All players send active movement (`LocalState`), plus vehicles, State Bags, and 3D voice.
        for (i, c) in clients.iter_mut().enumerate() {
            let (pos, vel, heading) = player_pos(i, players, tick);
            c.send_local_state(PlayerState {
                player_id: c.player_id,
                seq: (tick + 1) as u32,
                tick_ms: ((tick + 1) * 33) as u32,
                pos,
                heading,
                vel,
                ped_model: 0x0000_0000_0000_1002,
                ..PlayerState::default()
            });

            if i % vehicle_stride == 0 {
                c.send_vehicle_state(VehicleState {
                    net_id: NetEntityId((i / vehicle_stride + 1) as u32),
                    owner: c.player_id,
                    model: 0x1122_3344_5566_7788,
                    pos,
                    rot_quat: [0.0, 0.0, (heading * 0.5).sin(), (heading * 0.5).cos()],
                    vel,
                    ang_vel: [0.0, 0.0, 0.05],
                    steer_angle: 0.1,
                    flags: 0,
                    seat_occupants: vec![(0, c.player_id)],
                });
            }

            if i % bag_stride == 0 {
                // 75% redundant unchanged writes (common in scripts), 25% real updates.
                let status = if tick % 4 == 0 {
                    format!("tick-{}", tick / 4)
                } else {
                    "steady-duty".to_owned()
                };
                c.send_state_bag(
                    BagTarget::Player(c.player_id),
                    "rp:duty",
                    BagValue::Str(status),
                    sim_now,
                );
            }

            if i % voice_stride == 0 {
                c.send_voice_frame(VoiceFrame {
                    speaker_id: c.player_id,
                    seq: (tick + 1) as u32,
                    codec_id: 1,
                    sample_rate: 16_000,
                    channels: 1,
                    range: VoiceRange::Normal,
                    radio_freq: 0,
                    data: vec![0x5Au8; 96],
                });
            }
        }

        // 2. Time ONLY `Server::step()`!
        let t0 = Instant::now();
        server.step(sim_now);
        let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        if tick >= warmup_ticks {
            step_times_us.push(elapsed_us);
        }

        // 3. Drain all clients (outside timer) to measure exact wire bytes & keep loopback clear.
        for c in &mut clients {
            c.drain_incoming(sim_now);
            c.flush_ack();
        }
    }

    let stats_after = server.stats();
    assert_eq!(
        stats_after.server_tick.wrapping_sub(server_tick_before),
        measured_ticks as u32,
        "every measured step must run a full broadcast tick"
    );
    let tx_pkts_delta = stats_after.tx_packets.saturating_sub(tx_pkts_before);
    let total_rx_bytes: u64 = clients.iter().map(|c| c.rx_bytes).sum();
    let total_state_bags: u64 = clients.iter().map(|c| c.rx_state_bags).sum();
    let min_visible_peers = clients
        .iter()
        .map(|c| c.seen_peers.len())
        .min()
        .unwrap_or(0);

    step_times_us.sort_by(|a, b| a.total_cmp(b));
    let mean_us = step_times_us.iter().sum::<f64>() / (step_times_us.len() as f64);
    let p50_us = percentile(&step_times_us, 0.50);
    let p95_us = percentile(&step_times_us, 0.95);
    let p99_us = percentile(&step_times_us, 0.99);
    let max_us = *step_times_us.last().unwrap_or(&0.0);

    let sim_seconds = (measured_ticks as f64) / 30.0;
    let bytes_per_player_per_sec = (total_rx_bytes as f64) / (players as f64) / sim_seconds;
    let tx_pkts_per_tick = (tx_pkts_delta as f64) / (measured_ticks as f64);

    ScenarioResult {
        players,
        vehicles: server.entity_authority().len(),
        ticks: measured_ticks,
        mean_us,
        p50_us,
        p95_us,
        p99_us,
        max_us,
        bytes_per_player_per_sec,
        tx_pkts_per_tick,
        state_bag_pkts_total: total_state_bags,
        min_visible_peers,
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_micro_subsystems() {
    // 1. InterestGrid rebuild + O(N^2) should_send @ 256 players (500 ticks)
    let mut grid = InterestGrid::new();
    let actors: Vec<(PlayerId, [f32; 3])> = (0..256usize)
        .map(|i| {
            let (pos, _, _) = player_pos(i, 256, 10);
            (PlayerId((i + 1) as u16), pos)
        })
        .collect();
    let t0 = Instant::now();
    let mut sent_count = 0usize;
    for tick in 0..500u32 {
        grid.rebuild(actors.iter().copied());
        for &(r_id, r_pos) in &actors {
            for &(s_id, s_pos) in &actors {
                if grid.should_send(r_id, r_pos, s_id, s_pos, tick, false) {
                    sent_count += 1;
                }
            }
        }
    }
    let grid_us_per_tick = t0.elapsed().as_secs_f64() * 1_000_000.0 / 500.0;

    // 2. StateBagStore 10,000 get() + 10,000 unchanged writes
    let mut bags = StateBagStore::new();
    for i in 0..256u16 {
        bags.apply_authoritative(
            BagTarget::Player(PlayerId(i + 1)),
            "rp:duty",
            BagValue::Str("on-duty".to_owned()),
            true,
        );
    }
    let t1 = Instant::now();
    let mut hits = 0usize;
    for _ in 0..10_000usize {
        if bags
            .get(BagTarget::Player(PlayerId(128)), "rp:duty")
            .is_some()
        {
            hits += 1;
        }
    }
    let bag_get_ns = t1.elapsed().as_secs_f64() * 1e9 / 10_000.0;

    // 3. VoiceRouter 3D proximity routing @ 256 listeners (2,000 frames)
    let mut router = VoiceRouter::new(10_000_000.0, 10_000_000.0);
    let listeners: Vec<(PlayerId, Option<[f32; 3]>)> =
        actors.iter().map(|&(id, pos)| (id, Some(pos))).collect();
    let frame = VoiceFrame {
        speaker_id: PlayerId(1),
        seq: 1,
        codec_id: 1,
        sample_rate: 16_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![0x5Au8; 96],
    };
    let now = Instant::now();
    let t2 = Instant::now();
    let mut routed = 0usize;
    for _ in 0..2_000usize {
        let recips = router
            .route_recipients(PlayerId(1), Some(actors[0].1), &frame, &listeners, now)
            .expect("route");
        routed += recips.len();
    }
    let voice_ns = t2.elapsed().as_secs_f64() * 1e9 / 2_000.0;

    println!("\n=== Micro-Benchmarks ===");
    println!(
        "InterestGrid (256p rebuild + 65,536 queries): {grid_us_per_tick:.2} us/tick (sent={sent_count})"
    );
    println!("StateBagStore::get(): {bag_get_ns:.1} ns/op (hits={hits})");
    println!(
        "VoiceRouter::route_recipients (256 listeners): {voice_ns:.1} ns/frame (routed={routed})"
    );
}

#[test]
fn perf_smoke_zero_culling_and_invariants() {
    let res = run_server_scenario(16, 12, 10);
    assert_eq!(res.min_visible_peers, 15);
    assert!(res.bytes_per_player_per_sec > 0.0);
    assert!(res.mean_us > 0.0);
}

#[test]
fn dropped_first_sync_recovers_vehicle_and_player_models_via_periodic_refresh() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: 16,
        name: "ModelRefreshRecovery".to_owned(),
        tick_rate_hz: 30,
        client_timeout_ms: 60_000,
        enable_anticheat: true,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let mut sim_now = Instant::now();
    let mut clients = BenchClient::connect_batch(&mut server, 2, &mut sim_now);
    let c0_id = clients[0].player_id;
    let c1_id = clients[1].player_id;

    let tick_dt = server.tick_interval();
    let expected_veh_model = 0x3d45_e1e6_9ec0_9232u64;
    let expected_ped_model = 0x0000_0000_0000_1003u64;

    // Place Client 1 far (>500 m, Far tier) & stationary (Idle) from Client 0, with a Far vehicle!
    let p0 = [0.0f32, 0.0, 25.0];
    let p1 = [600.0f32, 0.0, 25.0];

    // Tick 1: initial `first_sync` broadcast for both player & vehicle.
    sim_now += tick_dt;
    clients[0].send_local_state(PlayerState {
        player_id: c0_id,
        seq: 1,
        tick_ms: 33,
        pos: p0,
        ped_model: 0x0000_0000_0000_1002,
        ..PlayerState::default()
    });
    clients[1].send_local_state(PlayerState {
        player_id: c1_id,
        seq: 1,
        tick_ms: 33,
        pos: p1,
        ped_model: expected_ped_model,
        ..PlayerState::default()
    });
    clients[1].send_vehicle_state(VehicleState {
        net_id: NetEntityId(1),
        owner: c1_id,
        model: expected_veh_model,
        pos: p1,
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        seat_occupants: vec![(0, c1_id)],
        ..VehicleState::default()
    });
    server.step(sim_now);

    // Simulate UDP packet loss: DISCARD ALL initial `first_sync` packets arriving at Client 0!
    {
        let mut discard = [0u8; MAX_WIRE_PACKET_SIZE + 64];
        loop {
            match clients[0].socket.recv_from(&mut discard) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("discard recv error: {e}"),
            }
        }
    }
    clients[1].drain_incoming(sim_now);

    // Now advance up to 95 ticks (~3.17 s @ 30 Hz) while Client 1 stays idle & Far (>500 m) and
    // keeps updating its vehicle. Client 0 MUST recover BOTH non-zero `vehicle.model` (<= 60 ticks)
    // AND non-zero `ped_model` (<= 90 ticks) despite dropping the initial `first_sync` datagrams!
    let mut recovered_veh_model = 0u64;
    let mut recovered_ped_model = 0u64;
    let mut veh_recovered_tick = None;
    let mut ped_recovered_tick = None;

    for tick in 1..=95usize {
        sim_now += tick_dt;
        clients[0].send_local_state(PlayerState {
            player_id: c0_id,
            seq: (tick + 1) as u32,
            tick_ms: ((tick + 1) * 33) as u32,
            pos: p0,
            ped_model: 0x0000_0000_0000_1002,
            ..PlayerState::default()
        });
        clients[1].send_local_state(PlayerState {
            player_id: c1_id,
            seq: (tick + 1) as u32,
            tick_ms: ((tick + 1) * 33) as u32,
            pos: p1,
            ped_model: expected_ped_model,
            ..PlayerState::default()
        });
        clients[1].send_vehicle_state(VehicleState {
            net_id: NetEntityId(1),
            owner: c1_id,
            model: expected_veh_model,
            pos: p1,
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            seat_occupants: vec![(0, c1_id)],
            ..VehicleState::default()
        });
        server.step(sim_now);
        // Let loopback deliver this tick's datagrams before reading, so a refresh is counted in
        // the tick it was sent (macOS runners otherwise see it one or two ticks late).
        std::thread::sleep(Duration::from_millis(1));

        // Inspect decoded packets on Client 0 for recovered models.
        let c0 = &mut clients[0];
        loop {
            match c0.socket.recv_from(&mut c0.rx_wire) {
                Ok((len, _)) => {
                    c0.cipher
                        .decrypt_into(&c0.rx_wire[..len], &mut c0.rx_plain)
                        .expect("decrypt");
                    let pkt = decode_packet(&c0.rx_plain).expect("decode");
                    match pkt.payload {
                        PacketPayload::Unreliable(UnreliableMsg::VehicleSnapshot {
                            vehicles,
                            ..
                        }) => {
                            for v in vehicles {
                                if v.net_id == NetEntityId(1) && v.model != 0 {
                                    recovered_veh_model = v.model;
                                    veh_recovered_tick.get_or_insert(tick);
                                }
                            }
                        }
                        PacketPayload::Unreliable(UnreliableMsg::StateSnapshot {
                            states, ..
                        }) => {
                            for s in states {
                                if s.player_id == c1_id && s.ped_model != 0 {
                                    recovered_ped_model = s.ped_model;
                                    ped_recovered_tick.get_or_insert(tick);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(e) => panic!("recv error: {e}"),
            }
        }
        clients[1].drain_incoming(sim_now);
    }

    assert_eq!(
        recovered_veh_model, expected_veh_model,
        "client that dropped initial VehicleSnapshot must recover vehicle.model via periodic refresh"
    );
    assert!(
        veh_recovered_tick.is_some_and(|t| t <= 60),
        "vehicle.model refresh took {:?} ticks (expected <= 60)",
        veh_recovered_tick
    );
    assert_eq!(
        recovered_ped_model, expected_ped_model,
        "client that dropped initial StateSnapshot must recover ped_model via periodic refresh"
    );
    assert!(
        ped_recovered_tick.is_some_and(|t| t <= 90),
        "ped_model refresh took {:?} ticks (expected <= 90)",
        ped_recovered_tick
    );
}

fn run_megascale_scenario(
    players: usize,
    warmup_ticks: usize,
    measured_ticks: usize,
) -> ScenarioResult {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: players as u16,
        name: format!("MegaBench-{players}"),
        tick_rate_hz: 30,
        client_timeout_ms: 120_000,
        enable_anticheat: true,
        rate_limit: RateLimitPolicy {
            handshake_burst: 50_000.0,
            handshakes_per_sec: 50_000.0,
            packet_burst: 5_000_000.0,
            packets_per_sec: 5_000_000.0,
            event_burst: 500_000.0,
            events_per_sec: 500_000.0,
            chat_burst: 50_000.0,
            chat_per_sec: 50_000.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind mega bench server");
    let mut sim_now = Instant::now();
    let mut clients = BenchClient::connect_batch(&mut server, players, &mut sim_now);

    let tick_dt = server.tick_interval();
    let wave_size = 160usize; // Paced across the 33.3 ms tick so Windows 64 KB loopback SO_RCVBUF never drops
    let vehicle_stride = (players / 16).max(4);
    let bag_stride = (players / 8).max(4);

    let mut step_times_us: Vec<f64> = Vec::with_capacity(measured_ticks);
    let mut tx_pkts_before = 0u64;
    let mut server_tick_before = 0u32;

    let total_ticks = warmup_ticks + measured_ticks;
    for tick in 0..total_ticks {
        if tick == warmup_ticks {
            let min_vis = clients
                .iter()
                .map(|c| c.seen_peers.len())
                .min()
                .unwrap_or(0);
            assert_eq!(
                min_vis,
                players - 1,
                "ZERO invisible players violated at {players} players (min_visible={min_vis})"
            );
            for c in &mut clients {
                c.reset_counters();
            }
            tx_pkts_before = server.stats().tx_packets;
            server_tick_before = server.stats().server_tick;
        }

        let tick_start_sim = sim_now;
        let mut tick_cpu_us = 0.0f64;

        // Pace incoming client UDP datagrams in realistic sub-waves across the 33.3 ms tick,
        // summing ALL `server.step()` CPU time (recv+AEAD decrypt + anticheat + parallel fanout).
        let waves = players.div_ceil(wave_size);
        for w in 0..waves {
            let start = w * wave_size;
            let end = (start + wave_size).min(players);
            let is_last = w + 1 == waves;
            let step_now = if is_last {
                tick_start_sim + tick_dt
            } else {
                tick_start_sim + Duration::from_millis(((w + 1) * 4) as u64)
            };

            for (i, c) in clients.iter_mut().enumerate().skip(start).take(end - start) {
                let (pos, vel, heading) = player_pos(i, players, tick);
                c.send_local_state(PlayerState {
                    player_id: c.player_id,
                    seq: (tick + 1) as u32,
                    tick_ms: ((tick + 1) * 33) as u32,
                    pos,
                    heading,
                    vel,
                    ped_model: 0x0000_0000_0000_1002,
                    ..PlayerState::default()
                });
                if i % vehicle_stride == 0 {
                    c.send_vehicle_state(VehicleState {
                        net_id: NetEntityId((i / vehicle_stride + 1) as u32),
                        owner: c.player_id,
                        model: 0x1122_3344_5566_7788,
                        pos,
                        rot_quat: [0.0, 0.0, (heading * 0.5).sin(), (heading * 0.5).cos()],
                        vel,
                        ang_vel: [0.0, 0.0, 0.05],
                        steer_angle: 0.1,
                        flags: 0,
                        seat_occupants: vec![(0, c.player_id)],
                    });
                }
                if i % bag_stride == 0 {
                    let status = if tick % 4 == 0 {
                        format!("tick-{}", tick / 4)
                    } else {
                        "steady-duty".to_owned()
                    };
                    c.send_state_bag(
                        BagTarget::Player(c.player_id),
                        "rp:duty",
                        BagValue::Str(status),
                        step_now,
                    );
                }
            }

            let t0 = Instant::now();
            server.step(step_now);
            tick_cpu_us += t0.elapsed().as_secs_f64() * 1_000_000.0;
        }
        sim_now = tick_start_sim + tick_dt;

        if tick >= warmup_ticks {
            step_times_us.push(tick_cpu_us);
        }

        for c in &mut clients {
            c.drain_incoming(sim_now);
            c.flush_ack();
        }
    }

    let stats_after = server.stats();
    assert_eq!(
        stats_after.server_tick.wrapping_sub(server_tick_before),
        measured_ticks as u32,
        "every measured mega-scale tick must run a full broadcast tick"
    );
    let tx_pkts_delta = stats_after.tx_packets.saturating_sub(tx_pkts_before);
    let total_rx_bytes: u64 = clients.iter().map(|c| c.rx_bytes).sum();
    let total_state_bags: u64 = clients.iter().map(|c| c.rx_state_bags).sum();
    let min_visible_peers = clients
        .iter()
        .map(|c| c.seen_peers.len())
        .min()
        .unwrap_or(0);

    step_times_us.sort_by(|a, b| a.total_cmp(b));
    let mean_us = step_times_us.iter().sum::<f64>() / (step_times_us.len() as f64);
    let p50_us = percentile(&step_times_us, 0.50);
    let p95_us = percentile(&step_times_us, 0.95);
    let p99_us = percentile(&step_times_us, 0.99);
    let max_us = *step_times_us.last().unwrap_or(&0.0);

    let sim_seconds = (measured_ticks as f64) / 30.0;
    let bytes_per_player_per_sec = (total_rx_bytes as f64) / (players as f64) / sim_seconds;
    let tx_pkts_per_tick = (tx_pkts_delta as f64) / (measured_ticks as f64);

    ScenarioResult {
        players,
        vehicles: server.entity_authority().len(),
        ticks: measured_ticks,
        mean_us,
        p50_us,
        p95_us,
        p99_us,
        max_us,
        bytes_per_player_per_sec,
        tx_pkts_per_tick,
        state_bag_pkts_total: total_state_bags,
        min_visible_peers,
    }
}

#[test]
#[ignore = "run explicitly in --release mode: cargo test --release -p americasm-server --test perf_bench -- --ignored --nocapture"]
fn perf_bench_32_64_256_release() {
    println!("\n=== LARP Server 30 Hz Hot-Path Benchmark (LMP2 AEAD + Anticheat ON) ===");
    println!(
        "| Players | Vehicles | Ticks | Mean (us/tick) | p50 (us) | p95 (us) | p99 (us) | Max (us) | B/player/s | TX pkts/tick | StateBag RX | Visible Peers |"
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

    for &players in &[32usize, 64, 256] {
        let r = run_server_scenario(players, 25, 120);
        println!(
            "| {} | {} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.0} | {:.1} | {} | {}/{} |",
            r.players,
            r.vehicles,
            r.ticks,
            r.mean_us,
            r.p50_us,
            r.p95_us,
            r.p99_us,
            r.max_us,
            r.bytes_per_player_per_sec,
            r.tx_pkts_per_tick,
            r.state_bag_pkts_total,
            r.min_visible_peers,
            r.players - 1,
        );
        assert_eq!(r.min_visible_peers, r.players - 1);
    }

    for &(players, ticks) in &[(512usize, 60usize), (1024, 30)] {
        let r = run_megascale_scenario(players, 20, ticks);
        println!(
            "| {} | {} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.0} | {:.1} | {} | {}/{} |",
            r.players,
            r.vehicles,
            r.ticks,
            r.mean_us,
            r.p50_us,
            r.p95_us,
            r.p99_us,
            r.max_us,
            r.bytes_per_player_per_sec,
            r.tx_pkts_per_tick,
            r.state_bag_pkts_total,
            r.min_visible_peers,
            r.players - 1,
        );
        assert_eq!(r.min_visible_peers, r.players - 1);
    }

    bench_micro_subsystems();
}

#[test]
fn reordered_vehicle_state_is_dropped_by_header_seq() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: 16,
        name: "VehicleReorder".to_owned(),
        tick_rate_hz: 30,
        client_timeout_ms: 60_000,
        enable_anticheat: false,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let mut sim_now = Instant::now();
    let mut clients = BenchClient::connect_batch(&mut server, 1, &mut sim_now);
    let id = clients[0].player_id;
    let tick_dt = server.tick_interval();
    let veh = |pos: [f32; 3]| VehicleState {
        net_id: NetEntityId(1),
        owner: id,
        model: 0x3d45_e1e6_9ec0_9232,
        pos,
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        seat_occupants: vec![(0, id)],
        ..VehicleState::default()
    };
    // Like a real client, report a position so the vehicle stays with its creator.
    clients[0].send_local_state(PlayerState {
        player_id: id,
        pos: [0.0, 0.0, 25.0],
        ..PlayerState::default()
    });
    clients[0].send_vehicle_state(veh([0.0, 0.0, 25.0]));
    // Loopback UDP is not instant on every OS (macOS runners lag by a tick at times), so step
    // until the datagram has landed instead of assuming it arrives within one tick.
    for _ in 0..50 {
        sim_now += tick_dt;
        server.step(sim_now);
        if server.vehicle_pos(NetEntityId(1)).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(server.vehicle_pos(NetEntityId(1)).is_some());

    let p1 = [1.0f32, 0.0, 25.0];
    let p2 = [2.0f32, 0.0, 25.0];
    let a = clients[0]
        .reliable
        .build_unreliable(UnreliableMsg::LocalVehicleState(veh(p1)));
    let b = clients[0]
        .reliable
        .build_unreliable(UnreliableMsg::LocalVehicleState(veh(p2)));
    clients[0].send_packet(&b);
    clients[0].send_packet(&a);
    // Step until both datagrams are drained; `a` must be dropped whichever tick it lands in.
    for _ in 0..10 {
        sim_now += tick_dt;
        server.step(sim_now);
        std::thread::sleep(Duration::from_millis(2));
    }
    sim_now += tick_dt;
    server.step(sim_now);
    assert_eq!(server.vehicle_pos(NetEntityId(1)), Some(p2));
}

//! T-021 Shared NPCs integration tests:
//! - Nearest 24 on-foot NPCs within 120 m owned & replicated across clients
//! - Late-join full descriptor snapshot
//! - Owner disconnect migration (reusing T-008 monotonic `owner_epoch`) & stale-epoch fencing
//! - Owner disconnect orphan cleanup when no nearby peer exists
//! - Legacy crossplay isolation (peers without `V3_SHARED_NPCS` unaffected)

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    ClientTransport, ConnectionStatus, Lmp3Capabilities, LocalNpcBatch, LocalNpcEntry,
    MAX_OWNED_NPCS_PER_PLAYER, NetEntityId, NpcDamageWire, PlayerIdentity, PlayerState, npc_flags,
    player_flags,
};
use americasm_server::{
    EVENT_LMP3_HELLO, RateLimitPolicy, Server, ServerConfig, encode_lmp3_caps_payload,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_t021_{}_{}_{}",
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

fn test_server(tmp: &Path, max_players: u16) -> Server {
    Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players,
        tick_rate_hz: 25,
        rate_limit: RateLimitPolicy {
            handshake_burst: 128.0,
            handshakes_per_sec: 128.0,
            packet_burst: 8_000.0,
            packets_per_sec: 6_000.0,
            ..RateLimitPolicy::default()
        },
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    })
    .expect("bind server")
}

fn connect_client(server: &mut Server, addr: SocketAddr, nick: &str) -> ClientTransport {
    let id = PlayerIdentity::generate().expect("generate identity");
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
        thread::sleep(Duration::from_millis(4));
    }
    panic!("client '{nick}' failed to connect");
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

fn negotiate_caps(server: &mut Server, client: &mut ClientTransport, caps: Lmp3Capabilities) {
    let payload = encode_lmp3_caps_payload(caps);
    client
        .send_net_event(EVENT_LMP3_HELLO, &payload)
        .expect("send lmp3 hello");
    step_all(server, &mut [client], 20, 4);
}

fn make_local_npc(local_id: u32, model: u64, x: f32, y: f32) -> LocalNpcEntry {
    LocalNpcEntry {
        local_id,
        net_id: NetEntityId::NONE,
        owner_epoch: 0,
        model,
        pos: [x, y, 20.0],
        heading: 0.75,
        vel: [1.4, 0.2, 0.0],
        health: 100,
        flags: npc_flags::WALKING,
    }
}

#[test]
fn t021_nearest_24_within_120m_replicated_and_late_join_receives_snapshot() {
    let tmp = unique_temp_dir("nearest24_latejoin");
    let mut server = test_server(&tmp, 32);
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "NpcOwner");
    let mut viewer = connect_client(&mut server, addr, "NpcViewer");
    let mut legacy = connect_client(&mut server, addr, "LegacyViewer");
    negotiate_caps(&mut server, &mut owner, Lmp3Capabilities::IMPLEMENTED);
    negotiate_caps(&mut server, &mut viewer, Lmp3Capabilities::IMPLEMENTED);
    negotiate_caps(&mut server, &mut legacy, Lmp3Capabilities::from_raw(0x1D1));

    assert!(
        owner
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_SHARED_NPCS)
    );
    assert!(
        !legacy
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_SHARED_NPCS)
    );

    let owner_pid = owner.local_player_id().expect("owner pid");
    for c in [&mut owner, &mut viewer, &mut legacy] {
        let _ = c.send_local_state(&PlayerState {
            pos: [0.0, 0.0, 20.0],
            ..PlayerState::default()
        });
    }
    step_all(
        &mut server,
        &mut [&mut owner, &mut viewer, &mut legacy],
        10,
        5,
    );

    // Report 24 NPCs inside 120 m plus 2 beyond 120 m (in two batches to test cap & cutoff).
    let mut batch_npcs = Vec::new();
    for i in 0..24u32 {
        batch_npcs.push(make_local_npc(
            i + 1,
            0xA000_0001 + u64::from(i),
            4.0 + (i as f32) * 4.0,
            0.0,
        ));
    }
    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 100,
            npcs: batch_npcs,
        })
        .expect("send batch");
    step_all(
        &mut server,
        &mut [&mut owner, &mut viewer, &mut legacy],
        25,
        10,
    );

    let assigns = owner.drain_npc_assignments();
    assert_eq!(assigns.len(), MAX_OWNED_NPCS_PER_PLAYER);
    assert_eq!(server.shared_npc_count(), MAX_OWNED_NPCS_PER_PLAYER);
    assert_eq!(viewer.shared_npcs().len(), MAX_OWNED_NPCS_PER_PLAYER);
    assert!(
        legacy.shared_npcs().is_empty(),
        "legacy peer without V3_SHARED_NPCS must never receive shared NPC snapshots"
    );

    for npc in viewer.shared_npcs().values() {
        assert_eq!(npc.owner, owner_pid);
        assert_eq!(npc.owner_epoch, 1);
        assert_ne!(npc.model, 0);
    }

    // Late-joining V3 peer connects AFTER NPCs were already spawned & steady.
    let mut late = connect_client(&mut server, addr, "LateJoiner");
    negotiate_caps(&mut server, &mut late, Lmp3Capabilities::IMPLEMENTED);
    let _ = late.send_local_state(&PlayerState {
        pos: [10.0, 0.0, 20.0],
        ..PlayerState::default()
    });
    step_all(
        &mut server,
        &mut [&mut owner, &mut viewer, &mut late],
        25,
        10,
    );

    assert_eq!(
        late.shared_npcs().len(),
        MAX_OWNED_NPCS_PER_PLAYER,
        "late joiner must receive full snapshot of all 24 in-scope shared NPCs"
    );
    for npc in late.shared_npcs().values() {
        assert_ne!(npc.model, 0, "late joiner must receive full model hash");
        assert_eq!(npc.owner, owner_pid);
        assert_eq!(npc.owner_epoch, 1);
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t021_owner_disconnect_migrates_with_epoch_bump_and_cleans_up_orphans() {
    let tmp = unique_temp_dir("disconnect_migrate");
    let mut server = test_server(&tmp, 32);
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "OldOwner");
    let mut heir = connect_client(&mut server, addr, "NewOwner");
    negotiate_caps(&mut server, &mut owner, Lmp3Capabilities::IMPLEMENTED);
    negotiate_caps(&mut server, &mut heir, Lmp3Capabilities::IMPLEMENTED);

    let heir_pid = heir.local_player_id().expect("heir pid");
    let _ = owner.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        ..PlayerState::default()
    });
    let _ = heir.send_local_state(&PlayerState {
        pos: [15.0, 0.0, 20.0],
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut owner, &mut heir], 10, 5);

    // Owner reports 1 NPC near heir (x=10) and 1 NPC far from heir (x=-110 -> 125 m from heir).
    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![
                make_local_npc(1, 0xBEEF_0001, 10.0, 0.0),
                make_local_npc(2, 0xBEEF_0002, -110.0, 0.0),
            ],
        })
        .expect("send batch");
    step_all(&mut server, &mut [&mut owner, &mut heir], 20, 10);

    let assigns = owner.drain_npc_assignments();
    assert_eq!(assigns.len(), 2);
    let near_id = assigns.iter().find(|a| a.local_id == 1).unwrap().net_id;
    let far_id = assigns.iter().find(|a| a.local_id == 2).unwrap().net_id;
    assert_eq!(server.shared_npc_count(), 2);

    // Old owner disconnects.
    owner.disconnect("quit");
    step_all(&mut server, &mut [&mut heir], 25, 10);

    // Near NPC migrated to heir with epoch=2; far NPC (> 120 m from heir) cleaned up!
    assert_eq!(server.shared_npc_count(), 1);
    assert!(server.shared_npc(far_id).is_none());
    let migrated = server.shared_npc(near_id).expect("near npc migrated");
    assert_eq!(migrated.owner, heir_pid);
    assert_eq!(migrated.owner_epoch, 2);
    assert_eq!(server.shared_npc_migrations(), 1);

    let transfers = heir.drain_npc_ownership_transfers();
    assert!(
        transfers
            .iter()
            .any(|t| t.net_id == near_id && t.new_owner == heir_pid && t.owner_epoch == 2),
        "heir must receive EVENT_LMP3_OWNERSHIP_EPOCH with owner_epoch=2: {transfers:?}"
    );

    // Heir sends a stale epoch=1 update -> must be rejected by server!
    heir.send_local_npc_batch(&LocalNpcBatch {
        tick_ms: 300,
        npcs: vec![LocalNpcEntry {
            local_id: 99,
            net_id: near_id,
            owner_epoch: 1,
            model: 0xBEEF_0001,
            pos: [55.0, 0.0, 20.0],
            ..LocalNpcEntry::default()
        }],
    })
    .expect("send stale");
    step_all(&mut server, &mut [&mut heir], 10, 10);
    assert!(server.shared_npc_stale_epoch_rejects() >= 1);
    assert!((server.shared_npc(near_id).unwrap().pos[0] - 10.0).abs() < 0.05);

    // Heir sends valid epoch=2 update -> accepted!
    heir.send_local_npc_batch(&LocalNpcBatch {
        tick_ms: 340,
        npcs: vec![LocalNpcEntry {
            local_id: 99,
            net_id: near_id,
            owner_epoch: 2,
            model: 0xBEEF_0001,
            pos: [14.0, 0.0, 20.0],
            ..LocalNpcEntry::default()
        }],
    })
    .expect("send fresh");
    step_all(&mut server, &mut [&mut heir], 10, 10);
    assert!((server.shared_npc(near_id).unwrap().pos[0] - 14.0).abs() < 0.05);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t021_damage_routing_attacker_to_server_to_owner_and_death_replicates() {
    let tmp = unique_temp_dir("damage_routing");
    let mut server = test_server(&tmp, 32);
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "Owner");
    let mut attacker = connect_client(&mut server, addr, "Attacker");
    let mut viewer = connect_client(&mut server, addr, "Viewer");
    let mut far_attacker = connect_client(&mut server, addr, "FarAttacker");
    let shared_npc_caps = Lmp3Capabilities::CLIENT_IMPLEMENTED | Lmp3Capabilities::V3_SHARED_NPCS;
    for c in [&mut owner, &mut attacker, &mut viewer, &mut far_attacker] {
        negotiate_caps(&mut server, c, shared_npc_caps);
    }

    let attacker_pid = attacker.local_player_id().expect("attacker pid");
    const SHOTGUN_HASH: u32 = 0x1D07_3A89;
    let _ = owner.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        ..PlayerState::default()
    });
    let _ = attacker.send_local_state(&PlayerState {
        pos: [12.0, 0.0, 20.0],
        weapon_hash: SHOTGUN_HASH,
        ..PlayerState::default()
    });
    let _ = viewer.send_local_state(&PlayerState {
        pos: [20.0, 5.0, 20.0],
        ..PlayerState::default()
    });
    let _ = far_attacker.send_local_state(&PlayerState {
        pos: [500.0, 0.0, 20.0],
        weapon_hash: SHOTGUN_HASH,
        ..PlayerState::default()
    });
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer, &mut far_attacker],
        10,
        5,
    );

    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![make_local_npc(1, 0xDADA_0001, 10.0, 0.0)],
        })
        .expect("send npc");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer, &mut far_attacker],
        20,
        10,
    );
    let assign = owner.drain_npc_assignments()[0];
    let npc_id = assign.net_id;
    assert_eq!(viewer.shared_npcs().get(&npc_id).unwrap().health, 100);

    // Out-of-range attacker (> 160 m) must be rejected cleanly by server.
    far_attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: far_attacker.local_player_id().unwrap(),
            damage: 50,
            weapon_hash: 0x1B06_D571,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send far dmg");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer, &mut far_attacker],
        10,
        5,
    );
    assert!(owner.drain_npc_damage().is_empty());
    assert_eq!(server.shared_npc_damage_routed(), 0);

    // Valid in-range attacker deals 45 damage -> routed to owner with authoritative epoch=1.
    attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: attacker_pid,
            damage: 45,
            weapon_hash: 0x1B06_D571,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send valid dmg");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer, &mut far_attacker],
        15,
        8,
    );
    assert_eq!(server.shared_npc_damage_routed(), 1);
    assert!(viewer.drain_npc_damage().is_empty());
    let fwd1 = owner.drain_npc_damage();
    assert_eq!(fwd1.len(), 1);
    assert_eq!(fwd1[0].net_id, npc_id);
    assert_eq!(fwd1[0].owner_epoch, 1);
    assert_eq!(fwd1[0].attacker, attacker_pid);
    assert_eq!(fwd1[0].damage, 45);

    // Owner applies non-lethal damage (100 -> 55) and replicates updated health.
    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 200,
            npcs: vec![LocalNpcEntry {
                local_id: 1,
                net_id: npc_id,
                owner_epoch: 1,
                model: 0xDADA_0001,
                pos: [10.0, 0.0, 20.0],
                health: 55,
                flags: npc_flags::WALKING,
                ..LocalNpcEntry::default()
            }],
        })
        .expect("send wounded");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer],
        15,
        8,
    );
    assert_eq!(viewer.shared_npcs().get(&npc_id).unwrap().health, 55);
    assert_eq!(attacker.shared_npcs().get(&npc_id).unwrap().health, 55);

    // Lethal hit (60 dmg) routed to owner -> owner kills NPC -> death replicates to everyone!
    attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: attacker_pid,
            damage: 60,
            weapon_hash: 0x1B06_D571,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send lethal dmg");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer],
        15,
        8,
    );
    let fwd2 = owner.drain_npc_damage();
    assert_eq!(fwd2.len(), 1);
    assert_eq!(fwd2[0].damage, 60);

    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 300,
            npcs: vec![LocalNpcEntry {
                local_id: 1,
                net_id: npc_id,
                owner_epoch: 1,
                model: 0xDADA_0001,
                pos: [10.0, 0.0, 20.0],
                health: 0,
                flags: npc_flags::DEAD,
                ..LocalNpcEntry::default()
            }],
        })
        .expect("send dead");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer],
        15,
        8,
    );
    let v_npc = viewer.shared_npcs().get(&npc_id).unwrap();
    assert_eq!(v_npc.health, 0);
    assert_ne!(v_npc.flags & npc_flags::DEAD, 0);
    let a_npc = attacker.shared_npcs().get(&npc_id).unwrap();
    assert_eq!(a_npc.health, 0);
    assert_ne!(a_npc.flags & npc_flags::DEAD, 0);

    // Further hits on already-dead NPC are rejected cleanly.
    attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: attacker_pid,
            damage: 25,
            weapon_hash: 0x1B06_D571,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send overkill dmg");
    step_all(
        &mut server,
        &mut [&mut owner, &mut attacker, &mut viewer],
        10,
        5,
    );
    assert!(owner.drain_npc_damage().is_empty());
    assert_eq!(server.shared_npc_damage_routed(), 2);

    let _ = fs::remove_dir_all(&tmp);
}

struct BandwidthMetrics {
    players: usize,
    clusters: usize,
    active_npcs: usize,
    avg_visible_npcs: f64,
    total_rx_bps_per_client: f64,
    npc_egress_bps_per_client: f64,
    max_tick_ms: f64,
    p95_tick_ms: f64,
}

fn measure_shared_npc_bandwidth(
    tag: &str,
    player_count: usize,
    cluster_origins: &[[f32; 3]],
    owned_per_player: usize,
) -> BandwidthMetrics {
    let tmp = unique_temp_dir(tag);
    let mut server = test_server(&tmp, (player_count as u16).max(32) + 8);
    let addr = server.local_addr();

    let mut clients: Vec<ClientTransport> = Vec::with_capacity(player_count);
    let shared_npc_caps = Lmp3Capabilities::CLIENT_IMPLEMENTED | Lmp3Capabilities::V3_SHARED_NPCS;
    for i in 0..player_count {
        let mut c = connect_client(&mut server, addr, &format!("Bot{i:02}"));
        let payload = encode_lmp3_caps_payload(shared_npc_caps);
        c.send_net_event(EVENT_LMP3_HELLO, &payload)
            .expect("send lmp3 hello");
        clients.push(c);
    }

    // Complete LMP3 negotiation & send initial positions.
    let mut player_positions: Vec<[f32; 3]> = Vec::with_capacity(player_count);
    for i in 0..player_count {
        let origin = cluster_origins[i % cluster_origins.len()];
        let local_idx = i / cluster_origins.len();
        let angle = (local_idx as f32) * (std::f32::consts::TAU / 16.0);
        let radius = 12.0 + ((local_idx % 4) as f32) * 8.0;
        let pos = [
            origin[0] + angle.cos() * radius,
            origin[1] + angle.sin() * radius,
            origin[2],
        ];
        player_positions.push(pos);
    }
    for _ in 0..40 {
        let now = Instant::now();
        server.step(now);
        for (i, c) in clients.iter_mut().enumerate() {
            let _ = c.poll();
            let _ = c.send_local_state(&PlayerState {
                pos: player_positions[i],
                ..PlayerState::default()
            });
        }
        thread::sleep(Duration::from_millis(4));
    }
    for c in &clients {
        assert!(
            c.negotiated_lmp3_caps()
                .contains(Lmp3Capabilities::V3_SHARED_NPCS),
            "every bot must negotiate V3_SHARED_NPCS"
        );
    }

    // Each player owns `owned_per_player` ambient on-foot NPCs (simulating crowd-thinned share so
    // each 120 m cluster carries ~24 shared NPCs total, half walking @ 1.5 m/s, half standing).
    struct BotNpc {
        local_id: u32,
        net_id: NetEntityId,
        epoch: u32,
        model: u64,
        origin: [f32; 3],
        phase: f32,
        moving: bool,
    }
    let mut bot_npcs: Vec<Vec<BotNpc>> = Vec::with_capacity(player_count);
    for i in 0..player_count {
        let ppos = player_positions[i];
        let mut owned = Vec::with_capacity(owned_per_player);
        for j in 0..owned_per_player {
            let a = ((i * owned_per_player + j) as f32) * 0.73;
            let r = 8.0 + ((j % 6) as f32) * 10.0;
            owned.push(BotNpc {
                local_id: (j as u32) + 1,
                net_id: NetEntityId::NONE,
                epoch: 0,
                model: 0xC000_0001 + ((i * 32 + j) as u64),
                origin: [ppos[0] + a.cos() * r, ppos[1] + a.sin() * r, ppos[2]],
                phase: a,
                moving: (j % 2) == 0,
            });
        }
        bot_npcs.push(owned);
    }

    // Warmup 1.0 s so assignments settle and steady-state snapshots begin.
    let warmup_start = Instant::now();
    let mut next_npc_send = warmup_start;
    let mut next_state_send = warmup_start;
    while Instant::now().saturating_duration_since(warmup_start) < Duration::from_secs(1) {
        let now = Instant::now();
        let t = now.saturating_duration_since(warmup_start).as_secs_f32();
        server.step(now);
        for (i, c) in clients.iter_mut().enumerate() {
            let _ = c.poll();
            for assign in c.drain_npc_assignments() {
                if let Some(n) = bot_npcs[i]
                    .iter_mut()
                    .find(|n| n.local_id == assign.local_id)
                {
                    n.net_id = assign.net_id;
                    n.epoch = assign.owner_epoch;
                }
            }
        }
        if now >= next_state_send {
            next_state_send = now + Duration::from_millis(40);
            for (i, c) in clients.iter_mut().enumerate() {
                let _ = c.send_local_state(&PlayerState {
                    pos: player_positions[i],
                    ..PlayerState::default()
                });
            }
        }
        if now >= next_npc_send {
            next_npc_send = now + Duration::from_millis(100);
            for (i, c) in clients.iter_mut().enumerate() {
                let npcs: Vec<LocalNpcEntry> = bot_npcs[i]
                    .iter()
                    .map(|n| {
                        let (pos, vel, flags) = if n.moving {
                            let ang = n.phase + t * 0.3;
                            (
                                [
                                    n.origin[0] + ang.cos() * 4.0,
                                    n.origin[1] + ang.sin() * 4.0,
                                    n.origin[2],
                                ],
                                [-ang.sin() * 1.2, ang.cos() * 1.2, 0.0],
                                npc_flags::WALKING,
                            )
                        } else {
                            (n.origin, [0.0; 3], 0)
                        };
                        LocalNpcEntry {
                            local_id: n.local_id,
                            net_id: n.net_id,
                            owner_epoch: n.epoch,
                            model: if n.net_id.is_valid() { 0 } else { n.model },
                            pos,
                            heading: n.phase + t * 0.3,
                            vel,
                            health: 100,
                            flags,
                        }
                    })
                    .collect();
                if !npcs.is_empty() {
                    let _ = c.send_local_npc_batch(&LocalNpcBatch {
                        tick_ms: (t * 1000.0) as u32,
                        npcs,
                    });
                }
            }
        }
        thread::sleep(Duration::from_millis(4));
    }

    // Measure steady state for 3.0 s.
    let measure_start = Instant::now();
    let rx_before: Vec<u64> = clients.iter().map(ClientTransport::rx_wire_bytes).collect();
    let npc_egress_before = server.shared_npc_egress_bytes();
    let mut tick_samples_ms: Vec<f64> = Vec::with_capacity(200);
    while Instant::now().saturating_duration_since(measure_start) < Duration::from_secs(3) {
        let now = Instant::now();
        let t = now.saturating_duration_since(warmup_start).as_secs_f32();
        let s0 = Instant::now();
        server.step(now);
        tick_samples_ms.push(s0.elapsed().as_secs_f64() * 1000.0);
        for (i, c) in clients.iter_mut().enumerate() {
            let _ = c.poll();
            for assign in c.drain_npc_assignments() {
                if let Some(n) = bot_npcs[i]
                    .iter_mut()
                    .find(|n| n.local_id == assign.local_id)
                {
                    n.net_id = assign.net_id;
                    n.epoch = assign.owner_epoch;
                }
            }
        }
        if now >= next_state_send {
            next_state_send = now + Duration::from_millis(40);
            for (i, c) in clients.iter_mut().enumerate() {
                let _ = c.send_local_state(&PlayerState {
                    pos: player_positions[i],
                    ..PlayerState::default()
                });
            }
        }
        if now >= next_npc_send {
            next_npc_send = now + Duration::from_millis(100);
            for (i, c) in clients.iter_mut().enumerate() {
                let npcs: Vec<LocalNpcEntry> = bot_npcs[i]
                    .iter()
                    .map(|n| {
                        let (pos, vel, flags) = if n.moving {
                            let ang = n.phase + t * 0.3;
                            (
                                [
                                    n.origin[0] + ang.cos() * 4.0,
                                    n.origin[1] + ang.sin() * 4.0,
                                    n.origin[2],
                                ],
                                [-ang.sin() * 1.2, ang.cos() * 1.2, 0.0],
                                npc_flags::WALKING,
                            )
                        } else {
                            (n.origin, [0.0; 3], 0)
                        };
                        LocalNpcEntry {
                            local_id: n.local_id,
                            net_id: n.net_id,
                            owner_epoch: n.epoch,
                            model: if n.net_id.is_valid() { 0 } else { n.model },
                            pos,
                            heading: n.phase + t * 0.3,
                            vel,
                            health: 100,
                            flags,
                        }
                    })
                    .collect();
                if !npcs.is_empty() {
                    let _ = c.send_local_npc_batch(&LocalNpcBatch {
                        tick_ms: (t * 1000.0) as u32,
                        npcs,
                    });
                }
            }
        }
        thread::sleep(Duration::from_millis(4));
    }

    let elapsed_s = measure_start.elapsed().as_secs_f64().max(0.1);
    let total_rx_delta: u64 = clients
        .iter()
        .enumerate()
        .map(|(i, c)| c.rx_wire_bytes().saturating_sub(rx_before[i]))
        .sum();
    let npc_egress_delta = server
        .shared_npc_egress_bytes()
        .saturating_sub(npc_egress_before);
    let avg_visible_npcs = clients
        .iter()
        .map(|c| c.shared_npcs().len() as f64)
        .sum::<f64>()
        / (player_count as f64);

    for c in &clients {
        assert_eq!(c.status(), ConnectionStatus::Connected);
        assert!(
            c.shared_npcs().len() <= MAX_OWNED_NPCS_PER_PLAYER,
            "viewer saw {} shared NPCs (> cap 24)",
            c.shared_npcs().len()
        );
    }

    tick_samples_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_idx = ((tick_samples_ms.len() as f64) * 0.95) as usize;
    let p95_tick_ms = tick_samples_ms
        .get(p95_idx.min(tick_samples_ms.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0);
    let max_tick_ms = tick_samples_ms.last().copied().unwrap_or(0.0);
    let active_npcs = server.shared_npc_count();

    let _ = fs::remove_dir_all(&tmp);
    BandwidthMetrics {
        players: player_count,
        clusters: cluster_origins.len(),
        active_npcs,
        avg_visible_npcs,
        total_rx_bps_per_client: (total_rx_delta as f64) / (player_count as f64) / elapsed_s,
        npc_egress_bps_per_client: (npc_egress_delta as f64) / (player_count as f64) / elapsed_s,
        max_tick_ms,
        p95_tick_ms,
    }
}

#[test]
fn t021_bandwidth_budget_8_and_32_players_shared_npcs() {
    // 8 players in 1 shared 120 m cluster (each owns 3 thinned NPCs => 24 shared NPCs total).
    let m8 = measure_shared_npc_bandwidth("bw_8p_cluster", 8, &[[0.0, 0.0, 20.0]], 3);
    // 32 players across 4 urban clusters (8 players/cluster, 3 NPCs/player => 96 NPCs total, 24/cluster).
    let m32_urban = measure_shared_npc_bandwidth(
        "bw_32p_urban",
        32,
        &[
            [0.0, 0.0, 20.0],
            [700.0, 0.0, 20.0],
            [0.0, 700.0, 20.0],
            [700.0, 700.0, 20.0],
        ],
        3,
    );
    // 32 players all packed in 1 single dense 120 m cluster (worst-case density: 1 NPC/player = 32 -> viewer capped at 24).
    let m32_dense = measure_shared_npc_bandwidth("bw_32p_dense", 32, &[[0.0, 0.0, 20.0]], 1);

    for m in [&m8, &m32_urban, &m32_dense] {
        println!(
            "T-021 BW [{}p / {} cluster(s)]: active_npcs={} avg_visible={:.1} npc_egress={:.0} B/s/client ({:.2} KB/s) total_rx={:.0} B/s/client ({:.2} KB/s) step_p95={:.2}ms step_max={:.2}ms",
            m.players,
            m.clusters,
            m.active_npcs,
            m.avg_visible_npcs,
            m.npc_egress_bps_per_client,
            m.npc_egress_bps_per_client / 1024.0,
            m.total_rx_bps_per_client,
            m.total_rx_bps_per_client / 1024.0,
            m.p95_tick_ms,
            m.max_tick_ms,
        );
        assert!(
            m.active_npcs >= 20,
            "expected active shared NPCs: {}",
            m.active_npcs
        );
        assert!(
            m.avg_visible_npcs >= 16.0,
            "expected visible shared NPCs: {}",
            m.avg_visible_npcs
        );
        assert!(
            m.npc_egress_bps_per_client > 100.0,
            "expected non-zero measured shared NPC egress bytes/s, got {:.1}",
            m.npc_egress_bps_per_client
        );
        assert!(
            m.npc_egress_bps_per_client < 12_000.0,
            "shared NPC bandwidth {:.0} B/s exceeds 12 KB/s budget",
            m.npc_egress_bps_per_client
        );
        assert!(
            m.total_rx_bps_per_client < 48_000.0,
            "total client bandwidth {:.0} B/s exceeds 48 KB/s budget",
            m.total_rx_bps_per_client
        );
    }
}

#[test]
fn t021_fix2_default_client_caps_leave_shared_npcs_disabled() {
    let tmp = unique_temp_dir("fix2_default_off");
    let mut server = test_server(&tmp, 16);
    let addr = server.local_addr();

    let mut default_client = connect_client(&mut server, addr, "DefaultClient");
    let mut opt_in_owner = connect_client(&mut server, addr, "OptInOwner");
    negotiate_caps(
        &mut server,
        &mut default_client,
        Lmp3Capabilities::CLIENT_IMPLEMENTED,
    );
    negotiate_caps(
        &mut server,
        &mut opt_in_owner,
        Lmp3Capabilities::CLIENT_IMPLEMENTED | Lmp3Capabilities::V3_SHARED_NPCS,
    );

    assert!(
        !default_client
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_SHARED_NPCS),
        "default CLIENT_IMPLEMENTED must NOT negotiate V3_SHARED_NPCS"
    );
    assert!(
        opt_in_owner
            .negotiated_lmp3_caps()
            .contains(Lmp3Capabilities::V3_SHARED_NPCS),
        "explicit V3_SHARED_NPCS opt-in must negotiate cleanly"
    );

    for c in [&mut default_client, &mut opt_in_owner] {
        let _ = c.send_local_state(&PlayerState {
            pos: [0.0, 0.0, 20.0],
            ..PlayerState::default()
        });
    }
    step_all(
        &mut server,
        &mut [&mut default_client, &mut opt_in_owner],
        10,
        5,
    );

    opt_in_owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![make_local_npc(1, 0xABCD_0001, 8.0, 0.0)],
        })
        .expect("send batch");
    step_all(
        &mut server,
        &mut [&mut default_client, &mut opt_in_owner],
        20,
        8,
    );

    assert_eq!(server.shared_npc_count(), 1);
    assert!(
        default_client.shared_npcs().is_empty(),
        "default client without V3_SHARED_NPCS must never receive shared NPC snapshots"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t021_fix6_server_rejects_dead_attacker_and_caps_damage_by_held_weapon() {
    let tmp = unique_temp_dir("fix6_damage_auth");
    let mut server = test_server(&tmp, 16);
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "Owner");
    let mut attacker = connect_client(&mut server, addr, "Attacker");
    let shared_caps = Lmp3Capabilities::CLIENT_IMPLEMENTED | Lmp3Capabilities::V3_SHARED_NPCS;
    negotiate_caps(&mut server, &mut owner, shared_caps);
    negotiate_caps(&mut server, &mut attacker, shared_caps);

    let attacker_pid = attacker.local_player_id().expect("attacker pid");
    let _ = owner.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        ..PlayerState::default()
    });
    // Attacker starts unarmed (`weapon_hash = 0`) next to the NPC.
    let _ = attacker.send_local_state(&PlayerState {
        pos: [12.0, 0.0, 20.0],
        weapon_hash: 0,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut owner, &mut attacker], 10, 5);

    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![make_local_npc(1, 0xBEEF_0001, 10.0, 0.0)],
        })
        .expect("send npc");
    step_all(&mut server, &mut [&mut owner, &mut attacker], 20, 8);
    let npc_id = owner.drain_npc_assignments()[0].net_id;

    // 1. Unarmed attacker claims 100 damage & sniper hash -> server MUST cap to 15 & stamp weapon 0.
    attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: attacker_pid,
            damage: 100,
            weapon_hash: 0x05FC_3C11,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send forged dmg");
    step_all(&mut server, &mut [&mut owner, &mut attacker], 15, 8);
    let fwd_unarmed = owner.drain_npc_damage();
    assert_eq!(fwd_unarmed.len(), 1);
    assert_eq!(fwd_unarmed[0].damage, 15);
    assert_eq!(fwd_unarmed[0].weapon_hash, 0);

    // 2. Attacker equips Pistol (`0x1B06_D571`, cap 50) and claims 100 dmg -> capped to 50.
    let _ = attacker.send_local_state(&PlayerState {
        pos: [12.0, 0.0, 20.0],
        weapon_hash: 0x1B06_D571,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut owner, &mut attacker], 8, 5);
    attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: attacker_pid,
            damage: 100,
            weapon_hash: 0x05FC_3C11,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send pistol dmg");
    step_all(&mut server, &mut [&mut owner, &mut attacker], 15, 8);
    let fwd_pistol = owner.drain_npc_damage();
    assert_eq!(fwd_pistol.len(), 1);
    assert_eq!(fwd_pistol[0].damage, 50);
    assert_eq!(fwd_pistol[0].weapon_hash, 0x1B06_D571);

    // 3. Dead attacker (`player_flags::DEAD`) MUST be rejected completely.
    let _ = attacker.send_local_state(&PlayerState {
        pos: [12.0, 0.0, 20.0],
        weapon_hash: 0x1B06_D571,
        flags: player_flags::DEAD,
        ..PlayerState::default()
    });
    step_all(&mut server, &mut [&mut owner, &mut attacker], 8, 5);
    attacker
        .send_npc_damage(&NpcDamageWire {
            net_id: npc_id,
            owner_epoch: 0,
            attacker: attacker_pid,
            damage: 25,
            weapon_hash: 0x1B06_D571,
            hit_pos: [10.0, 0.0, 20.5],
        })
        .expect("send dead dmg");
    step_all(&mut server, &mut [&mut owner, &mut attacker], 15, 8);
    assert!(
        owner.drain_npc_damage().is_empty(),
        "dead attacker damage report must be rejected by server"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t021_owner_returning_after_the_stale_timeout_syncs_the_npc_again() {
    let tmp = unique_temp_dir("stale_reentry");
    let mut server = test_server(&tmp, 32);
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "EdgeOwner");
    let mut viewer = connect_client(&mut server, addr, "EdgeViewer");
    negotiate_caps(&mut server, &mut owner, Lmp3Capabilities::IMPLEMENTED);
    // The viewer sees shared NPCs but, without a state packet, cannot take one over, so a stale
    // NPC is removed instead of handed on.
    negotiate_caps(&mut server, &mut viewer, Lmp3Capabilities::IMPLEMENTED);
    let owner_state = PlayerState {
        pos: [0.0, 0.0, 20.0],
        ..PlayerState::default()
    };
    let _ = owner.send_local_state(&owner_state);
    step_all(&mut server, &mut [&mut owner, &mut viewer], 10, 5);

    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![make_local_npc(1, 0xCAFE_0001, 10.0, 0.0)],
        })
        .expect("send batch");
    step_all(&mut server, &mut [&mut owner, &mut viewer], 20, 10);
    let assigns = owner.drain_npc_assignments();
    assert_eq!(assigns.len(), 1);
    let old_id = assigns[0].net_id;
    assert_eq!(server.shared_npc_count(), 1);

    // The pedestrian drops out of the owner's nearest 24: no update for the whole stale
    // timeout. The owner itself stays connected and keeps sending its own state.
    // Keep going past the timeout until the server sweeps it; slow CI runners need longer.
    let quiet_until = Instant::now() + Duration::from_secs(6) + Duration::from_millis(400);
    let give_up = quiet_until + Duration::from_secs(10);
    while Instant::now() < quiet_until
        || (server.shared_npc_count() != 0 && Instant::now() < give_up)
    {
        let _ = owner.send_local_state(&owner_state);
        step_all(&mut server, &mut [&mut owner, &mut viewer], 5, 10);
    }
    assert_eq!(
        server.shared_npc_count(),
        0,
        "the unreported NPC is removed"
    );
    let _ = owner.drain_npc_despawns();

    // The pedestrian walks back in and the owner still reports it under the old id.
    let mut told = false;
    for i in 0..30u32 {
        owner
            .send_local_npc_batch(&LocalNpcBatch {
                tick_ms: 7_000 + i * 100,
                npcs: vec![LocalNpcEntry {
                    net_id: old_id,
                    owner_epoch: 1,
                    model: 0,
                    ..make_local_npc(1, 0, 11.0, 0.0)
                }],
            })
            .expect("send dead id");
        step_all(&mut server, &mut [&mut owner, &mut viewer], 3, 10);
        if owner.drain_npc_despawns().contains(&old_id) {
            told = true;
            break;
        }
    }
    assert!(
        told,
        "the owner must be told that the server dropped the NPC it still reports"
    );
    assert_eq!(server.shared_npc_count(), 0);

    // Told so, the owner registers the pedestrian again, and it syncs from then on.
    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 11_000,
            npcs: vec![make_local_npc(1, 0xCAFE_0001, 11.5, 0.0)],
        })
        .expect("send registration");
    step_all(&mut server, &mut [&mut owner, &mut viewer], 20, 10);
    let assigns = owner.drain_npc_assignments();
    assert_eq!(assigns.len(), 1, "the pedestrian is registered again");
    let new_id = assigns[0].net_id;
    assert_ne!(new_id, old_id);

    owner
        .send_local_npc_batch(&LocalNpcBatch {
            tick_ms: 11_200,
            npcs: vec![LocalNpcEntry {
                net_id: new_id,
                owner_epoch: assigns[0].owner_epoch,
                model: 0,
                ..make_local_npc(1, 0, 13.0, 0.0)
            }],
        })
        .expect("send update");
    step_all(&mut server, &mut [&mut owner, &mut viewer], 20, 10);
    let npc = server
        .shared_npc(new_id)
        .expect("npc is back on the server");
    assert!(
        (npc.pos[0] - 13.0).abs() < 0.05,
        "updates are applied again"
    );

    let _ = fs::remove_dir_all(&tmp);
}

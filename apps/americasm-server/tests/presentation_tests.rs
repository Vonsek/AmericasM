//! End-to-end integration tests for F11 Synchronized Cinematic & Presentation Events.
//!
//! Exercises full wire encoding/decoding, multi-FPS client simulation (30/60/144 FPS),
//! latency/jitter/packet-loss/reordering resilience, clock drift slewing & snap recovery,
//! late-arrival policies, capability gating, bucket/recipient targeting, automatic cancellation,
//! hook evaluation, scripting bridge 1:1 handle sync, bounded quotas, and zero-alloc tick loops.

use std::collections::VecDeque;

use americasm_proto::{
    CAP_PRESENTATION_SYNC, ClientPlaybackState, DriftCorrectionConfig, EVENT_PRESENTATION_SYNC,
    LateArrivalPolicy, Lmp3Capabilities, MAX_ACTIVE_CLIENT_PRESENTATIONS, NetEntityId, PlayerId,
    PresentationCancelReason, PresentationControlCaps, PresentationFrameEvent,
    PresentationHookSample, PresentationKind, PresentationTimelinePlayer, PresentationWireMsg,
    ReliableMsg, evaluate_hook_sample,
};
use americasm_scripting::{PresentationBridge, QueuedPresentationBridge, ScriptPresentationTarget};
use americasm_server::{
    MAX_ACTIVE_SERVER_PRESENTATIONS, MAX_PRESENTATIONS_PER_RESOURCE, PresentationDelivery,
    PresentationPeer, PresentationScheduler, PresentationSchedulerError, PresentationTarget,
    SNAP_TO_END_GRACE_MS, SchedulePresentationRequest,
};

fn capable_peer(id: u16, bucket: u32) -> PresentationPeer {
    PresentationPeer {
        player_id: PlayerId(id),
        routing_bucket: bucket,
        capabilities: Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
    }
}

fn legacy_lmp2_peer(id: u16, bucket: u32) -> PresentationPeer {
    PresentationPeer {
        player_id: PlayerId(id),
        routing_bucket: bucket,
        capabilities: Lmp3Capabilities::NONE,
    }
}

fn legacy_200_lmp3_peer(id: u16, bucket: u32) -> PresentationPeer {
    PresentationPeer {
        player_id: PlayerId(id),
        routing_bucket: bucket,
        // Pre-F11 early-2.0 LMP3 peer (bits 0..=6 only — lacks bit 8 PRESENTATION_SYNC).
        capabilities: Lmp3Capabilities::from_bits_truncate(0x7F),
    }
}

/// Wire round-trip helper that verifies every message survives `ReliableMsg::NetEvent` encoding.
fn wire_round_trip(delivery: &PresentationDelivery, scratch: &mut Vec<u8>) -> PresentationWireMsg {
    let reliable = delivery
        .to_reliable_net_event(scratch)
        .expect("encode presentation delivery");
    match reliable {
        ReliableMsg::NetEvent {
            sender_id,
            target,
            name,
            payload,
        } => {
            assert_eq!(sender_id, PlayerId::SERVER);
            assert_eq!(
                target,
                americasm_proto::EventTarget::Player(delivery.recipient)
            );
            assert_eq!(name, EVENT_PRESENTATION_SYNC);
            PresentationWireMsg::decode(&payload).expect("decode presentation payload")
        }
        other => panic!("expected ReliableMsg::NetEvent, got {other:?}"),
    }
}

struct SimClient {
    player_id: PlayerId,
    fps_frame_ms: f64,
    clock_offset_ms: i64,
    clock_rate: f64, // 1.0 = exact, 1.02 = +2% fast, 0.98 = -2% slow
    base_one_way_ms: u64,
    jitter_max_ms: u64,
    loss_mod: u64, // 0 = no loss, e.g. 5 = drop every 5th ClockSync
    next_frame_server_f: f64,
    last_poll_local_ms: u64,
    player: PresentationTimelinePlayer,
    in_flight: VecDeque<(
        u64, /* deliver_at_server_ms */
        u32, /* rtt_ms */
        Vec<u8>,
    )>,
    rng: u64,
    pkt_counter: u64,
}

struct SimClientConfig {
    id: u16,
    fps: f64,
    clock_offset_ms: i64,
    clock_rate: f64,
    base_one_way_ms: u64,
    jitter_max_ms: u64,
    loss_mod: u64,
    seed: u64,
}

impl SimClient {
    fn new(cfg: SimClientConfig) -> Self {
        Self {
            player_id: PlayerId(cfg.id),
            fps_frame_ms: 1000.0 / cfg.fps,
            clock_offset_ms: cfg.clock_offset_ms,
            clock_rate: cfg.clock_rate,
            base_one_way_ms: cfg.base_one_way_ms,
            jitter_max_ms: cfg.jitter_max_ms,
            loss_mod: cfg.loss_mod,
            next_frame_server_f: 0.0,
            last_poll_local_ms: 0,
            player: PresentationTimelinePlayer::new(40.0),
            in_flight: VecDeque::new(),
            rng: cfg.seed.max(1),
            pkt_counter: 0,
        }
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn server_to_local_ms(&self, server_ms: u64) -> u64 {
        let scaled = (server_ms as f64 * self.clock_rate).round() as i64;
        (scaled + self.clock_offset_ms).max(0) as u64
    }

    fn enqueue_server_msg(&mut self, sent_server_ms: u64, msg: &PresentationWireMsg) {
        self.pkt_counter += 1;
        if self.loss_mod > 0
            && matches!(msg, PresentationWireMsg::ClockSync { .. })
            && self.pkt_counter.is_multiple_of(self.loss_mod)
        {
            return; // Simulated packet loss on unreliable/periodic clock beacon.
        }
        let jitter = if self.jitter_max_ms > 0 {
            self.next_rand() % (self.jitter_max_ms + 1)
        } else {
            0
        };
        let bytes = msg.encode().expect("wire encode");
        let rtt_ms = (self.base_one_way_ms * 2 + jitter).min(u64::from(u32::MAX)) as u32;
        self.in_flight.push_back((
            sent_server_ms + self.base_one_way_ms + jitter,
            rtt_ms,
            bytes,
        ));
    }

    /// Advances client frames up to `server_now_ms`, appending any countdown step ticks
    /// emitted across all rendered frames and returning the latest frame output.
    fn step_to(
        &mut self,
        server_now_ms: u64,
        out: &mut Vec<PresentationFrameEvent>,
        seen_steps: &mut Vec<u32>,
    ) -> Option<PresentationFrameEvent> {
        let mut latest = None;
        while self.next_frame_server_f <= server_now_ms as f64 {
            let frame_srv = self.next_frame_server_f.round() as u64;
            let local_ms = self.server_to_local_ms(frame_srv);
            let poll_gap = local_ms.saturating_sub(self.last_poll_local_ms);
            self.last_poll_local_ms = local_ms;

            // Deliver all packets that arrived on or before this frame poll.
            let mut remaining = VecDeque::new();
            while let Some((arrive_srv, rtt_ms, bytes)) = self.in_flight.pop_front() {
                if arrive_srv <= frame_srv {
                    self.player.observe_rtt_ms(rtt_ms);
                    let decoded = PresentationWireMsg::decode(&bytes).expect("wire decode");
                    self.player.apply_wire_msg(decoded, local_ms, poll_gap);
                } else {
                    remaining.push_back((arrive_srv, rtt_ms, bytes));
                }
            }
            self.in_flight = remaining;

            self.player.tick(local_ms, out);
            if let Some(ev) = out.first().copied() {
                if let Some(step) = ev.countdown_step_index {
                    seen_steps.push(step);
                }
                latest = Some(ev);
            }
            self.next_frame_server_f += self.fps_frame_ms;
        }
        latest
    }
}

#[test]
fn multi_fps_30_60_144_clients_stay_synchronized_under_latency_and_jitter() {
    let mut scheduler = PresentationScheduler::new();
    scheduler.set_clock_sync_interval_ms(40); // simulates 25 Hz server tick clock observations
    let peers = [capable_peer(1, 0), capable_peer(2, 0), capable_peer(3, 0)];

    // Three clients: 30 FPS (15ms latency), 60 FPS (55ms latency + jitter), 144 FPS (110ms latency + jitter)
    let mut clients = [
        SimClient::new(SimClientConfig {
            id: 1,
            fps: 30.0,
            clock_offset_ms: 50_000,
            clock_rate: 1.0,
            base_one_way_ms: 15,
            jitter_max_ms: 10,
            loss_mod: 0,
            seed: 0x1111,
        }),
        SimClient::new(SimClientConfig {
            id: 2,
            fps: 60.0,
            clock_offset_ms: 12_345,
            clock_rate: 1.0,
            base_one_way_ms: 55,
            jitter_max_ms: 25,
            loss_mod: 0,
            seed: 0x2222,
        }),
        SimClient::new(SimClientConfig {
            id: 3,
            fps: 144.0,
            clock_offset_ms: 999_000,
            clock_rate: 1.0,
            base_one_way_ms: 110,
            jitter_max_ms: 35,
            loss_mod: 0,
            seed: 0x3333,
        }),
    ];

    let mut tick_deliveries = Vec::with_capacity(16);
    let mut frame_buf = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);

    // Warm up RenderClocks over 1.2s of server ticks (40ms cadence).
    let mut dummy_steps = Vec::new();
    for step in 0..30u64 {
        let srv_ms = step * 40;
        let sync = PresentationWireMsg::ClockSync {
            server_ms: srv_ms,
            sequence: step as u32,
        };
        for c in &mut clients {
            c.enqueue_server_msg(srv_ms, &sync);
            let _ = c.step_to(srv_ms, &mut frame_buf, &mut dummy_steps);
        }
    }

    // Schedule a 3000ms countdown starting 400ms in the future (at server_ms = 1600).
    let schedule_at = 1_200u64;
    let start_server_ms = 1_600u64;
    let (event_id, deliveries) = scheduler
        .schedule(
            "core_presentation",
            SchedulePresentationRequest {
                start_server_ms,
                duration_ms: 3_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Countdown {
                    step_interval_ms: 1_000,
                    label: "sync_countdown".to_owned(),
                },
                target: PresentationTarget::All,
            },
            &peers,
        )
        .expect("schedule succeeds");
    assert_eq!(deliveries.len(), 3);

    for d in &deliveries {
        if let Some(c) = clients.iter_mut().find(|c| c.player_id == d.recipient) {
            c.enqueue_server_msg(schedule_at, &d.msg);
        }
    }

    let mut max_cross_client_spread_ms: u32 = 0;
    let mut seen_steps: [Vec<u32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut completed_at_srv: [Option<u64>; 3] = [None; 3];

    for srv_ms in (1_240..=5_000).step_by(40) {
        scheduler.tick(srv_ms, &peers, &mut tick_deliveries);
        for d in &tick_deliveries {
            if let Some(c) = clients.iter_mut().find(|c| c.player_id == d.recipient) {
                c.enqueue_server_msg(srv_ms, &d.msg);
            }
        }

        let mut playing_positions = Vec::new();
        for (idx, c) in clients.iter_mut().enumerate() {
            if let Some(ev) = c.step_to(srv_ms, &mut frame_buf, &mut seen_steps[idx]) {
                assert_eq!(ev.event_id, event_id);
                if ev.state == ClientPlaybackState::Playing {
                    playing_positions.push(ev.media_pos_ms);
                }
                if ev.state == ClientPlaybackState::Completed && completed_at_srv[idx].is_none() {
                    completed_at_srv[idx] = Some(srv_ms);
                }
            }
        }
        if playing_positions.len() == 3 {
            let min_p = *playing_positions.iter().min().unwrap();
            let max_p = *playing_positions.iter().max().unwrap();
            max_cross_client_spread_ms = max_cross_client_spread_ms.max(max_p - min_p);
        }
    }

    // All three clients (30, 60, 144 FPS with 15..110ms latency + jitter) stayed tightly aligned.
    assert!(
        max_cross_client_spread_ms <= 60,
        "cross-FPS spread too high: {max_cross_client_spread_ms} ms"
    );
    // All three clients observed every countdown step 0, 1, 2, 3 and completed cleanly.
    for (idx, steps) in seen_steps.iter().enumerate() {
        assert_eq!(steps, &[0, 1, 2, 3], "client {idx} missed countdown steps");
        assert!(
            completed_at_srv[idx].is_some(),
            "client {idx} never completed"
        );
    }
    let min_done = completed_at_srv.iter().flatten().min().copied().unwrap();
    let max_done = completed_at_srv.iter().flatten().max().copied().unwrap();
    assert!(
        max_done - min_done <= 80,
        "completion spread too wide: {min_done} vs {max_done}"
    );
}

#[test]
fn packet_loss_reordered_controls_and_duplicates_converge_cleanly() {
    let mut scheduler = PresentationScheduler::new();
    let peers = [capable_peer(1, 0)];
    let mut scratch = Vec::with_capacity(256);
    let mut frame_buf = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);

    // Case A: Pause(rev=2) arrives BEFORE Schedule(rev=1) due to packet reordering.
    let (id_a, sched_a) = scheduler
        .schedule(
            "cine",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 5_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::CameraHook {
                    hook_id: 10,
                    pos: [0.0, 0.0, 10.0],
                    look_at: [10.0, 0.0, 10.0],
                    fov_deg: 60.0,
                    blend_in_ms: 500,
                    blend_out_ms: 500,
                },
                target: PresentationTarget::All,
            },
            &peers,
        )
        .unwrap();
    let pause_a = scheduler.pause("cine", id_a, 2_200, &peers).unwrap();

    let mut player = PresentationTimelinePlayer::new(40.0);
    player.observe_server_clock(10_000, 2_250, 16);

    // Deliver Pause FIRST, then Schedule SECOND (complete reversal!), plus duplicate Schedule.
    let decoded_pause = wire_round_trip(&pause_a[0], &mut scratch);
    let decoded_sched = wire_round_trip(&sched_a[0], &mut scratch);
    assert!(player.apply_wire_msg(decoded_pause, 10_000, 16));
    assert!(player.apply_wire_msg(decoded_sched.clone(), 10_020, 20));
    assert!(!player.apply_wire_msg(decoded_sched, 10_040, 20)); // duplicate rejected

    player.tick(10_050, &mut frame_buf);
    assert_eq!(frame_buf.len(), 1);
    assert_eq!(frame_buf[0].state, ClientPlaybackState::Paused);
    assert_eq!(frame_buf[0].media_pos_ms, 1_200);

    // Case B: Seek(rev=2) arrives BEFORE Schedule(rev=1).
    let (id_b, sched_b) = scheduler
        .schedule(
            "cine",
            SchedulePresentationRequest {
                start_server_ms: 3_000,
                duration_ms: 6_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Animation {
                    entity_net_id: NetEntityId(5),
                    dict_hash: 0x1010,
                    clip_hash: 0x2020,
                    playback_rate: 1.0,
                    flags: 0,
                },
                target: PresentationTarget::All,
            },
            &peers,
        )
        .unwrap();
    let seek_b = scheduler.seek("cine", id_b, 4_000, 3_100, &peers).unwrap();

    let mut player_b = PresentationTimelinePlayer::new(40.0);
    player_b.observe_server_clock(20_000, 3_100, 16);
    assert!(player_b.apply_wire_msg(wire_round_trip(&seek_b[0], &mut scratch), 20_000, 16));
    assert!(player_b.apply_wire_msg(wire_round_trip(&sched_b[0], &mut scratch), 20_000, 16));
    player_b.tick(20_000, &mut frame_buf);
    assert_eq!(frame_buf.len(), 1);
    assert_eq!(frame_buf[0].state, ClientPlaybackState::Playing);
    assert_eq!(frame_buf[0].media_pos_ms, 4_000);

    // Case C: Cancel(rev=3) arrives BEFORE Seek(rev=2) and Schedule(rev=1) -> NEVER resurrects!
    let cancel_b = scheduler
        .cancel(
            "cine",
            id_b,
            PresentationCancelReason::ScriptRequested,
            3_200,
            &peers,
        )
        .unwrap();
    let mut player_c = PresentationTimelinePlayer::new(40.0);
    player_c.observe_server_clock(30_000, 3_200, 16);
    assert!(player_c.apply_wire_msg(wire_round_trip(&cancel_b[0], &mut scratch), 30_000, 16));
    assert!(!player_c.apply_wire_msg(wire_round_trip(&seek_b[0], &mut scratch), 30_016, 16));
    assert!(!player_c.apply_wire_msg(wire_round_trip(&sched_b[0], &mut scratch), 30_032, 16));
    assert_eq!(player_c.active_count(), 0);
}

#[test]
fn clock_drift_slews_smoothly_and_hard_snaps_on_host_stall() {
    // Client A runs 2% slow (0.98x), with 20% ClockSync packet loss -> must smoothly slew & stay synced.
    let mut slow_client = SimClient::new(SimClientConfig {
        id: 1,
        fps: 60.0,
        clock_offset_ms: 10_000,
        clock_rate: 0.98,
        base_one_way_ms: 25,
        jitter_max_ms: 10,
        loss_mod: 5,
        seed: 0xabcd,
    });
    let mut frame_buf = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);

    let mut dummy_steps = Vec::new();
    for step in 0..25u64 {
        let srv_ms = step * 40;
        let sync = PresentationWireMsg::ClockSync {
            server_ms: srv_ms,
            sequence: step as u32,
        };
        slow_client.enqueue_server_msg(srv_ms, &sync);
        let _ = slow_client.step_to(srv_ms, &mut frame_buf, &mut dummy_steps);
    }

    let spec = americasm_proto::PresentationEventSpec {
        event_id: 500,
        revision: 1,
        start_server_ms: 1_200,
        duration_ms: 10_000,
        initial_media_ms: 0,
        paused: false,
        looping: false,
        control_caps: PresentationControlCaps::STANDARD,
        late_policy: LateArrivalPolicy::SeekToLive,
        drift_config: DriftCorrectionConfig {
            deadband_ms: 20,
            max_slew_rate: 0.10,
            snap_threshold_ms: 250,
        },
        kind: PresentationKind::CinematicCue {
            cue_tag: "timeline:drift_test".to_owned(),
            metadata: vec![0xde, 0xad],
        },
    };
    slow_client.enqueue_server_msg(1_000, &PresentationWireMsg::Schedule(spec));

    let mut saw_slew = false;
    let mut max_err_ms = 0i32;
    for srv_ms in (1_040..=8_000).step_by(40) {
        let sync = PresentationWireMsg::ClockSync {
            server_ms: srv_ms,
            sequence: (srv_ms / 40) as u32,
        };
        slow_client.enqueue_server_msg(srv_ms, &sync);
        if let Some(ev) = slow_client.step_to(srv_ms, &mut frame_buf, &mut dummy_steps)
            && ev.state == ClientPlaybackState::Playing
        {
            if (ev.playback_speed - 1.0).abs() > 0.001 {
                saw_slew = true;
                assert!(
                    (0.89..=1.11).contains(&ev.playback_speed),
                    "slew out of bounds: {}",
                    ev.playback_speed
                );
            }
            let expected = srv_ms.saturating_sub(1_200) as i32;
            max_err_ms = max_err_ms.max((expected - ev.media_pos_ms as i32).abs());
        }
    }
    assert!(
        saw_slew,
        "slow-oscillator client should slew to stay synced"
    );
    assert!(
        max_err_ms <= 120,
        "clock drift error grew too large despite slewing: {max_err_ms} ms"
    );

    // Sudden 600ms host stall must trigger a hard snap cleanly back to live server media time.
    let mut stall_player = PresentationTimelinePlayer::new(40.0);
    stall_player.observe_server_clock(1_000, 1_000, 16);
    assert!(stall_player.apply_wire_msg(
        PresentationWireMsg::Schedule(americasm_proto::PresentationEventSpec {
            event_id: 501,
            revision: 1,
            start_server_ms: 1_000,
            duration_ms: 10_000,
            initial_media_ms: 0,
            paused: false,
            looping: false,
            control_caps: PresentationControlCaps::STANDARD,
            late_policy: LateArrivalPolicy::SeekToLive,
            drift_config: DriftCorrectionConfig::default(),
            kind: PresentationKind::CinematicCue {
                cue_tag: "stall_test".to_owned(),
                metadata: Vec::new(),
            },
        }),
        1_000,
        16,
    ));
    stall_player.tick(1_000, &mut frame_buf);
    assert_eq!(frame_buf[0].media_pos_ms, 0);
    // Simulate a 600ms OS stall where server advanced to 1600ms while local tick only saw capped dt.
    stall_player.observe_server_clock(1_600, 1_600, 600);
    stall_player.tick(1_600, &mut frame_buf);
    assert!(frame_buf[0].snapped_this_frame);
    assert_eq!(frame_buf[0].media_pos_ms, 600);
    assert_eq!(stall_player.stats().total_drift_snaps, 1);
}

#[test]
fn late_join_policies_bucket_transitions_auto_cancel_and_legacy_isolation() {
    let mut sched = PresentationScheduler::new();
    let p1 = capable_peer(1, 7);
    let p2 = capable_peer(2, 7);
    let p3_bucket9 = capable_peer(3, 9);
    let legacy_v2 = legacy_lmp2_peer(4, 7);
    let legacy_200 = legacy_200_lmp3_peer(5, 7);
    let all_peers = [p1, p2, p3_bucket9, legacy_v2, legacy_200];

    // Schedule bucket 7 event with SkipIfLate(500ms) and bucket 9 looping animation.
    let (ev_b7, d_b7) = sched
        .schedule(
            "res_one",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 4_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SkipIfLate { max_late_ms: 500 },
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::AudioCue {
                    bank_hash: 0x10,
                    cue_hash: 0x20,
                    volume: 1.0,
                    pitch: 1.0,
                    spatial_pos: None,
                    max_distance_m: 0.0,
                },
                target: PresentationTarget::Bucket(7),
            },
            &all_peers,
        )
        .unwrap();
    // Only p1 and p2 (capable & bucket 7) receive it; legacy v2 & 2.0.0 peers receive NOTHING.
    assert_eq!(d_b7.len(), 2);
    assert!(
        d_b7.iter()
            .all(|d| d.recipient == PlayerId(1) || d.recipient == PlayerId(2))
    );

    // AudioCue default caps reject Pause but allow Seek & Cancel.
    assert!(matches!(
        sched.pause("res_one", ev_b7, 1_200, &all_peers),
        Err(PresentationSchedulerError::UnsupportedOperation { op: "pause", .. })
    ));

    let (ev_b9, _) = sched
        .schedule(
            "res_two",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 2_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: true,
                control_caps: Some(PresentationControlCaps::ALL),
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Animation {
                    entity_net_id: NetEntityId(99),
                    dict_hash: 1,
                    clip_hash: 2,
                    playback_rate: 1.0,
                    flags: 1,
                },
                target: PresentationTarget::Bucket(9),
            },
            &all_peers,
        )
        .unwrap();

    // Late joiner into bucket 7 at server_ms = 2000 (1000ms late > 500ms SkipIfLate) gets nothing.
    let late_b7 = sched.on_player_join(
        PlayerId(20),
        7,
        Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
        2_000,
    );
    assert!(late_b7.is_empty());

    // Legacy pre-F11 peer joining bucket 9 gets nothing.
    let late_legacy = sched.on_player_join(
        PlayerId(21),
        9,
        Lmp3Capabilities::from_bits_truncate(0x7F),
        2_000,
    );
    assert!(late_legacy.is_empty());

    // Player 1 moves from bucket 7 -> bucket 9 at server_ms = 3500:
    // Receives Cancel(WorldOrBucketChanged) for ev_b7 AND late-join Schedule for looping ev_b9!
    let move_deliveries = sched.on_player_bucket_change(
        PlayerId(1),
        7,
        9,
        Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
        3_500,
    );
    assert_eq!(move_deliveries.len(), 2);
    assert!(move_deliveries.iter().any(|d| matches!(
        d.msg,
        PresentationWireMsg::Cancel {
            event_id,
            reason: PresentationCancelReason::WorldOrBucketChanged,
            ..
        } if event_id == ev_b7
    )));
    assert!(move_deliveries.iter().any(|d| matches!(
        &d.msg,
        PresentationWireMsg::Schedule(spec) if spec.event_id == ev_b9 && spec.looping
    )));

    // Verify client wraps looping ev_b9 at server_ms = 3500 (2500 % 2000 == 500ms).
    let mut p1_player = PresentationTimelinePlayer::new(40.0);
    p1_player.observe_server_clock(50_000, 3_500, 16);
    for d in move_deliveries {
        p1_player.apply_wire_msg(d.msg, 50_000, 16);
    }
    let mut out = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);
    p1_player.tick(50_000, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].event_id, ev_b9);
    assert_eq!(out[0].media_pos_ms, 500);

    // SnapToEndState event retained during grace window after completion, then reaped by tick().
    let (ev_snap, _) = sched
        .schedule(
            "res_two",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 1_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SnapToEndState,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::CinematicCue {
                    cue_tag: "curtain_drop".to_owned(),
                    metadata: Vec::new(),
                },
                target: PresentationTarget::All,
            },
            &all_peers,
        )
        .unwrap();
    let mut tick_out = Vec::new();
    sched.tick(2_100, &all_peers, &mut tick_out);
    // Still within SNAP_TO_END_GRACE_MS -> late joiner receives terminal snapshot.
    let snap_join = sched.on_player_join(
        PlayerId(30),
        0,
        Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
        2_500,
    );
    assert!(snap_join.iter().any(|d| matches!(
        &d.msg,
        PresentationWireMsg::Schedule(s) if s.event_id == ev_snap
    )));
    // Past grace window -> reaped automatically.
    sched.tick(2_100 + SNAP_TO_END_GRACE_MS + 1, &all_peers, &mut tick_out);
    assert!(sched.get_spec(ev_snap).is_none());

    // World change cancels all remaining active events across all resources.
    let world_cancel = sched.on_world_change(6_000, &all_peers);
    assert!(!world_cancel.is_empty());
    assert_eq!(sched.active_count(), 0);
}

#[test]
fn hook_evaluator_camera_blend_and_scripting_bridge_1_to_1_handles() {
    let bridge = QueuedPresentationBridge::new();
    let handle = bridge
        .schedule_presentation(
            "cam_director",
            100,
            2_000,
            PresentationKind::CameraHook {
                hook_id: 42,
                pos: [100.0, 200.0, 30.0],
                look_at: [110.0, 205.0, 31.0],
                fov_deg: 50.0,
                blend_in_ms: 400,
                blend_out_ms: 400,
            },
            LateArrivalPolicy::SeekToLive,
            ScriptPresentationTarget::Bucket(3),
        )
        .unwrap();
    bridge.pause_presentation("cam_director", handle).unwrap();
    bridge
        .resume_presentation("cam_director", handle, 50)
        .unwrap();
    bridge
        .seek_presentation("cam_director", handle, 200)
        .unwrap();

    let peers = [capable_peer(1, 3)];
    let mut sched = PresentationScheduler::new();
    let mut ops = bridge.drain_ops();
    // Apply schedule op first at t = 1000.
    let (scheduled_id, d_sched) = sched
        .apply_script_op(ops.remove(0), 1_000, &peers)
        .expect("apply schedule");
    assert_eq!(scheduled_id, Some(handle));
    assert_eq!(d_sched.len(), 1);

    // Apply pause (at 1200), resume (at 1500), seek (at 1600 -> media 200ms) using exact handle!
    let _ = sched.apply_script_op(ops.remove(0), 1_200, &peers).unwrap();
    let _ = sched.apply_script_op(ops.remove(0), 1_500, &peers).unwrap();
    let d_seek = sched
        .apply_script_op(ops.remove(0), 1_600, &peers)
        .unwrap()
        .1;
    assert!(matches!(
        d_seek[0].msg,
        PresentationWireMsg::Seek {
            event_id,
            target_media_ms: 200,
            ..
        } if event_id == handle
    ));

    // Verify camera blend weights at 200ms (halfway through 400ms blend-in => 0.5),
    // 1000ms (steady => 1.0), and 1800ms (halfway through 400ms blend-out => 0.5).
    let spec = sched.get_spec(handle).unwrap();
    for (media_pos_ms, expected_weight) in [(200u32, 0.5f32), (1_000, 1.0), (1_800, 0.5)] {
        let frame = PresentationFrameEvent {
            event_id: handle,
            state: ClientPlaybackState::Playing,
            media_pos_ms,
            progress: media_pos_ms as f32 / 2_000.0,
            playback_speed: 1.0,
            drift_ms: 0,
            started_this_frame: false,
            countdown_step_index: None,
            snapped_this_frame: false,
            cancel_reason: None,
        };
        match evaluate_hook_sample(&spec, &frame) {
            PresentationHookSample::CameraHook {
                hook_id,
                blend_weight,
                ..
            } => {
                assert_eq!(hook_id, 42);
                assert!(
                    (blend_weight - expected_weight).abs() < 1e-4,
                    "pos={media_pos_ms} got {blend_weight}, expected {expected_weight}"
                );
            }
            other => panic!("expected CameraHook sample, got {other:?}"),
        }
    }
}

#[test]
fn bounded_quotas_and_zero_per_frame_allocations() {
    let mut sched = PresentationScheduler::new();
    let peers = [capable_peer(1, 0)];

    // Verify per-resource quota (MAX_PRESENTATIONS_PER_RESOURCE = 32) and global cap (256).
    let req = || SchedulePresentationRequest {
        start_server_ms: 10_000,
        duration_ms: 60_000,
        initial_media_ms: 0,
        start_paused: false,
        looping: false,
        control_caps: None,
        late_policy: LateArrivalPolicy::SeekToLive,
        drift_config: DriftCorrectionConfig::default(),
        kind: PresentationKind::CinematicCue {
            cue_tag: "quota".to_owned(),
            metadata: Vec::new(),
        },
        target: PresentationTarget::All,
    };

    for i in 0..MAX_PRESENTATIONS_PER_RESOURCE {
        assert!(sched.schedule("res_0", req(), &peers).is_ok(), "slot {i}");
    }
    assert!(matches!(
        sched.schedule("res_0", req(), &peers),
        Err(PresentationSchedulerError::ResourceQuotaReached { .. })
    ));

    // Fill global capacity across 8 resources (8 * 32 = 256).
    for r in 1..(MAX_ACTIVE_SERVER_PRESENTATIONS / MAX_PRESENTATIONS_PER_RESOURCE) {
        let name = format!("res_{r}");
        for _ in 0..MAX_PRESENTATIONS_PER_RESOURCE {
            assert!(sched.schedule(&name, req(), &peers).is_ok());
        }
    }
    assert_eq!(sched.active_count(), MAX_ACTIVE_SERVER_PRESENTATIONS);
    assert!(matches!(
        sched.schedule("res_extra", req(), &peers),
        Err(PresentationSchedulerError::GlobalCapacityReached { .. })
    ));

    // Stopping res_0 frees 32 slots immediately.
    let stop_msgs = sched.on_resource_stop("res_0", 1_000, &peers);
    assert_eq!(stop_msgs.len(), MAX_PRESENTATIONS_PER_RESOURCE);
    assert_eq!(
        sched.active_count(),
        MAX_ACTIVE_SERVER_PRESENTATIONS - MAX_PRESENTATIONS_PER_RESOURCE
    );

    // Zero per-frame allocation verification on client PresentationTimelinePlayer::tick
    // and server PresentationScheduler::tick using pre-sized output buffers.
    let mut player = PresentationTimelinePlayer::new(40.0);
    player.observe_server_clock(1_000, 1_000, 16);
    let (_, d) = sched.schedule("res_0", req(), &peers).unwrap();
    player.apply_wire_msg(d[0].msg.clone(), 1_000, 16);

    let mut client_out: Vec<PresentationFrameEvent> =
        Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);
    let client_ptr = client_out.as_ptr();
    let client_cap = client_out.capacity();
    for frame in 0..1_000u64 {
        player.tick(1_000 + frame * 16, &mut client_out);
        assert_eq!(client_out.as_ptr(), client_ptr);
        assert_eq!(client_out.capacity(), client_cap);
    }

    let mut server_out: Vec<PresentationDelivery> = Vec::with_capacity(16);
    let server_ptr = server_out.as_ptr();
    let server_cap = server_out.capacity();
    for tick in 0..1_000u64 {
        sched.tick(1_000 + tick * 40, &peers, &mut server_out);
        assert_eq!(server_out.as_ptr(), server_ptr);
        assert_eq!(server_out.capacity(), server_cap);
    }
}

#[test]
fn bucket_leave_and_reenter_resumes_live_and_fences_stale_packets() {
    let mut sched = PresentationScheduler::new();
    let caps = Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC;
    let p1 = capable_peer(1, 7);
    let p2 = capable_peer(2, 7);
    let peers = [p1, p2];

    let (ev_id, initial) = sched
        .schedule(
            "cine_bucket",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 8_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Countdown {
                    step_interval_ms: 1_000,
                    label: "bucket7".to_owned(),
                },
                target: PresentationTarget::Bucket(7),
            },
            &peers,
        )
        .unwrap();

    let mut client1 = PresentationTimelinePlayer::new(40.0);
    let mut client2 = PresentationTimelinePlayer::new(40.0);
    client1.observe_server_clock(10_000, 1_000, 16);
    client2.observe_server_clock(20_000, 1_000, 16);
    let initial_msg = initial[0].msg.clone();
    assert!(client1.apply_wire_msg(initial_msg.clone(), 10_000, 16));
    assert!(client2.apply_wire_msg(initial_msg.clone(), 20_000, 16));

    let mut out = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);
    client1.tick(10_500, &mut out);
    assert_eq!(out[0].media_pos_ms, 500);

    // Player 1 leaves bucket 7 -> bucket 0 at server_ms = 2000.
    let leave_msgs = sched.on_player_bucket_change(PlayerId(1), 7, 0, caps, 2_000);
    assert_eq!(leave_msgs.len(), 1);
    let cancel_msg = leave_msgs[0].msg.clone();
    assert!(client1.apply_wire_msg(cancel_msg.clone(), 11_000, 16));
    client1.tick(11_000, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].state, ClientPlaybackState::Cancelled);
    assert_eq!(
        out[0].cancel_reason,
        Some(PresentationCancelReason::WorldOrBucketChanged)
    );
    // Stale initial Schedule(rev=1) arriving while in bucket 0 MUST be rejected!
    assert!(!client1.apply_wire_msg(initial_msg, 11_016, 16));
    assert_eq!(client1.active_count(), 0);

    // Player 1 re-enters bucket 7 from bucket 0 at server_ms = 3500 while event is still active!
    let rejoin_msgs = sched.on_player_bucket_change(PlayerId(1), 0, 7, caps, 3_500);
    assert_eq!(rejoin_msgs.len(), 1);
    assert!(client1.apply_wire_msg(rejoin_msgs[0].msg.clone(), 12_500, 16));
    client1.tick(12_500, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].event_id, ev_id);
    assert_eq!(out[0].state, ClientPlaybackState::Playing);
    assert_eq!(out[0].media_pos_ms, 2_500);

    // Delayed earlier Cancel(rev=2) arriving after re-entry MUST be rejected!
    assert!(!client1.apply_wire_msg(cancel_msg, 12_516, 16));
    assert_eq!(client1.active_count(), 1);

    // Subsequent server Pause applies cleanly to BOTH client1 (re-entered) and client2 (stayed)!
    let pause_msgs = sched.pause("cine_bucket", ev_id, 4_000, &peers).unwrap();
    assert_eq!(pause_msgs.len(), 2);
    assert!(client1.apply_wire_msg(pause_msgs[0].msg.clone(), 13_000, 16));
    assert!(client2.apply_wire_msg(pause_msgs[1].msg.clone(), 23_000, 16));
    client1.tick(13_000, &mut out);
    assert_eq!(out[0].state, ClientPlaybackState::Paused);
    assert_eq!(out[0].media_pos_ms, 3_000);
    client2.tick(23_000, &mut out);
    assert_eq!(out[0].state, ClientPlaybackState::Paused);
    assert_eq!(out[0].media_pos_ms, 3_000);
}

#[test]
fn future_delayed_resume_preserves_render_clock_and_other_active_events() {
    let mut sched = PresentationScheduler::new();
    let peers = [capable_peer(1, 0)];

    // Schedule two concurrent events: ev1 (stays playing) and ev2 (paused then resumed with +2000ms delay).
    let (ev1, d1) = sched
        .schedule(
            "res",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 10_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::CinematicCue {
                    cue_tag: "bg_cue".to_owned(),
                    metadata: Vec::new(),
                },
                target: PresentationTarget::All,
            },
            &peers,
        )
        .unwrap();
    let (ev2, d2) = sched
        .schedule(
            "res",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 10_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Countdown {
                    step_interval_ms: 1_000,
                    label: "delayed_resume".to_owned(),
                },
                target: PresentationTarget::All,
            },
            &peers,
        )
        .unwrap();

    let mut player = PresentationTimelinePlayer::new(40.0);
    player.observe_server_clock(10_000, 1_000, 16);
    assert!(player.apply_wire_msg(d1[0].msg.clone(), 10_000, 16));
    assert!(player.apply_wire_msg(d2[0].msg.clone(), 10_000, 16));

    let mut out = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);
    player.tick(11_000, &mut out);
    assert_eq!(player.estimated_server_ms(11_000), Some(2_000));

    // Pause ev2 at server_ms = 2000 (media 1000ms), then schedule a future Resume at server_ms = 4000 (+2000ms delay!).
    let pause_d = sched.pause("res", ev2, 2_000, &peers).unwrap();
    assert!(player.apply_wire_msg(pause_d[0].msg.clone(), 11_000, 16));
    let resume_d = sched.resume("res", ev2, 4_000, &peers).unwrap();
    assert!(player.apply_wire_msg(resume_d[0].msg.clone(), 11_016, 16));

    // estimated_server_ms MUST NOT have jumped by +2000ms!
    assert_eq!(player.estimated_server_ms(11_016), Some(2_016));

    // Advance at realistic 60 FPS frames up to local 12_000 (server 3_000 < 4_000):
    // ev1 must progress smoothly with ZERO drift snaps, and ev2 must stay Scheduled at 1_000ms.
    let mut t = 11_016u64;
    while t <= 12_000 {
        player.tick(t, &mut out);
        let f1 = out.iter().find(|f| f.event_id == ev1).expect("ev1 active");
        let f2 = out.iter().find(|f| f.event_id == ev2).expect("ev2 active");
        assert_eq!(f1.state, ClientPlaybackState::Playing);
        assert!(!f1.snapped_this_frame);
        assert_eq!(f2.state, ClientPlaybackState::Scheduled);
        assert_eq!(f2.media_pos_ms, 1_000);
        t += 16;
    }
    player.tick(12_000, &mut out);
    let f1 = out.iter().find(|f| f.event_id == ev1).expect("ev1 active");
    assert_eq!(f1.media_pos_ms, 2_000);
    assert_eq!(player.stats().total_drift_snaps, 0);

    // Advance smoothly across server 4_000 -> 4_500 (local 13_500): ev2 resumes cleanly at 4_000
    // and reaches 1_500ms at local 13_500 with ZERO snaps on either event!
    let mut t2 = 12_016u64;
    while t2 <= 13_500 {
        player.tick(t2, &mut out);
        t2 += 16;
    }
    player.tick(13_500, &mut out);
    let f2_now = out.iter().find(|f| f.event_id == ev2).expect("ev2 resumed");
    assert_eq!(f2_now.state, ClientPlaybackState::Playing);
    assert_eq!(f2_now.media_pos_ms, 1_500);
    assert_eq!(player.stats().total_drift_snaps, 0);
}

#[test]
fn same_frame_cancel_and_reschedule_stays_alive_at_live_position() {
    let mut sched = PresentationScheduler::new();
    let caps = Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC;
    let peers = [capable_peer(1, 7)];

    let (ev_id, d_sched) = sched
        .schedule(
            "rapid_bucket",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 10_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: None,
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::CinematicCue {
                    cue_tag: "rapid".to_owned(),
                    metadata: Vec::new(),
                },
                target: PresentationTarget::Bucket(7),
            },
            &peers,
        )
        .unwrap();

    let mut player = PresentationTimelinePlayer::new(40.0);
    player.observe_server_clock(10_000, 1_000, 16);
    assert!(player.apply_wire_msg(d_sched[0].msg.clone(), 10_000, 16));
    let mut out = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);
    player.tick(10_500, &mut out);
    assert_eq!(out[0].media_pos_ms, 500);

    // Rapid bucket leave (Cancel rev=2) AND re-enter (Schedule rev=3) arrive in the SAME frame
    // poll before `tick()` runs!
    let leave_d = sched.on_player_bucket_change(PlayerId(1), 7, 0, caps, 3_000);
    let rejoin_d = sched.on_player_bucket_change(PlayerId(1), 0, 7, caps, 3_000);
    assert!(player.apply_wire_msg(leave_d[0].msg.clone(), 12_000, 16));
    assert!(player.apply_wire_msg(rejoin_d[0].msg.clone(), 12_000, 16));

    // Next tick MUST NOT cancel/delete the re-scheduled event and MUST play at live 2_000ms with 0 snaps.
    player.tick(12_000, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].event_id, ev_id);
    assert_eq!(out[0].state, ClientPlaybackState::Playing);
    assert_eq!(out[0].media_pos_ms, 2_000);
    assert!(!out[0].snapped_this_frame);
    assert_eq!(player.active_count(), 1);
    assert_eq!(player.stats().total_cancelled, 0);
}

#[test]
fn capability_bit_is_distinct_bit_8_and_play_from_start_zeros_nonzero_initial_offset() {
    // Bit 8 (1 << 8) does not collide with early LMP3 bits 0..=6 or F09/F10 bit 7 (1 << 7),
    // and is registered in Lmp3Capabilities::ALL_KNOWN & IMPLEMENTED.
    assert_eq!(CAP_PRESENTATION_SYNC.bits(), 1u64 << 8);
    assert_eq!(CAP_PRESENTATION_SYNC.bits() & (1u64 << 7), 0);
    assert_eq!(CAP_PRESENTATION_SYNC.bits() & 0x7F, 0);
    assert!(Lmp3Capabilities::ALL_KNOWN.contains(CAP_PRESENTATION_SYNC));
    assert!(Lmp3Capabilities::IMPLEMENTED.contains(CAP_PRESENTATION_SYNC));

    // PlayFromStartIfActive with non-zero initial_media_ms = 800 arriving 500ms late MUST play from 0ms.
    let mut player = PresentationTimelinePlayer::new(40.0);
    player.observe_server_clock(10_000, 1_500, 16);
    assert!(player.apply_wire_msg(
        PresentationWireMsg::Schedule(americasm_proto::PresentationEventSpec {
            event_id: 901,
            revision: 1,
            start_server_ms: 1_000,
            duration_ms: 5_000,
            initial_media_ms: 800,
            paused: false,
            looping: false,
            control_caps: PresentationControlCaps::STANDARD,
            late_policy: LateArrivalPolicy::PlayFromStartIfActive,
            drift_config: DriftCorrectionConfig::default(),
            kind: PresentationKind::CinematicCue {
                cue_tag: "stinger".to_owned(),
                metadata: Vec::new(),
            },
        }),
        10_000,
        16,
    ));

    let mut out = Vec::with_capacity(MAX_ACTIVE_CLIENT_PRESENTATIONS);
    player.tick(10_000, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].media_pos_ms, 0);
    player.tick(10_250, &mut out);
    assert_eq!(out[0].media_pos_ms, 250);
}

#[test]
fn m2_f11_01_late_join_catches_up_on_lmp3_hello_not_welcome_and_rejects_replay() {
    let mut sched = PresentationScheduler::new();
    let p1 = PresentationPeer {
        player_id: PlayerId(1),
        routing_bucket: 10,
        capabilities: Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC,
    };

    let (ev_seek, _) = sched
        .schedule(
            "cinematics",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 10_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: Some(PresentationControlCaps::ALL),
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Countdown {
                    step_interval_ms: 1_000,
                    label: "heist".to_owned(),
                },
                target: PresentationTarget::Bucket(10),
            },
            &[p1],
        )
        .unwrap();

    let (_ev_skip, _) = sched
        .schedule(
            "cinematics",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 10_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: Some(PresentationControlCaps::ALL),
                late_policy: LateArrivalPolicy::SkipIfLate { max_late_ms: 500 },
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::CinematicCue {
                    cue_tag: "brief_intro".to_owned(),
                    metadata: Vec::new(),
                },
                target: PresentationTarget::Bucket(10),
            },
            &[p1],
        )
        .unwrap();

    // 1. At Welcome (`caps == NONE`), `on_player_join` emits 0 deliveries and does NOT consume
    //    single-shot `EVENT_LMP3_HELLO` state (`M2-F11-01`).
    let at_welcome = sched.on_player_join(PlayerId(2), 10, Lmp3Capabilities::NONE, 2_500);
    assert!(at_welcome.is_empty());
    assert!(!sched.has_completed_lmp3_hello(PlayerId(2)));

    // 2. Post-handshake `EVENT_LMP3_HELLO` arrives at 2500ms (1500ms late):
    //    `ev_seek` (SeekToLive) is delivered, while `_ev_skip` (SkipIfLate 500ms) is skipped!
    let caps = Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC;
    let first_hello = sched.on_lmp3_hello(PlayerId(2), 10, caps, 2_500);
    assert!(sched.has_completed_lmp3_hello(PlayerId(2)));
    assert_eq!(first_hello.len(), 1);
    assert!(matches!(
        first_hello[0].msg,
        PresentationWireMsg::Schedule(ref spec) if spec.event_id == ev_seek
    ));

    // 3. Replaying `EVENT_LMP3_HELLO` MUST emit zero deliveries (`M2-LMP3-01` anti-flood).
    let replay_hello = sched.on_lmp3_hello(PlayerId(2), 10, caps, 2_600);
    assert!(replay_hello.is_empty());

    // 4. Another player in a DIFFERENT bucket (bucket 99) receives zero cross-world replay!
    let other_bucket = sched.on_lmp3_hello(PlayerId(3), 99, caps, 2_600);
    assert!(other_bucket.is_empty());

    // 5. After PlayerId(2) disconnects, a new player reusing slot PlayerId(2) CAN negotiate!
    sched.on_player_disconnect(PlayerId(2));
    assert!(!sched.has_completed_lmp3_hello(PlayerId(2)));
    let reused_slot = sched.on_lmp3_hello(PlayerId(2), 10, caps, 3_000);
    assert_eq!(reused_slot.len(), 1);
    assert!(matches!(
        reused_slot[0].msg,
        PresentationWireMsg::Schedule(ref spec) if spec.event_id == ev_seek
    ));
}

#[test]
fn m2_f11_02_resource_unload_and_disconnect_cancellation_prevent_phantom_replay() {
    let mut sched = PresentationScheduler::new();
    let caps = Lmp3Capabilities::IMPLEMENTED | CAP_PRESENTATION_SYNC;
    let p1 = PresentationPeer {
        player_id: PlayerId(1),
        routing_bucket: 4,
        capabilities: caps,
    };
    let p2 = PresentationPeer {
        player_id: PlayerId(2),
        routing_bucket: 4,
        capabilities: caps,
    };

    let (solo_id, _) = sched
        .schedule(
            "story_res",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 8_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: Some(PresentationControlCaps::ALL),
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::CinematicCue {
                    cue_tag: "solo_cutscene".to_owned(),
                    metadata: Vec::new(),
                },
                target: PresentationTarget::Players(vec![PlayerId(1)]),
            },
            &[p1, p2],
        )
        .unwrap();

    let (bucket_id, _) = sched
        .schedule(
            "story_res",
            SchedulePresentationRequest {
                start_server_ms: 1_000,
                duration_ms: 8_000,
                initial_media_ms: 0,
                start_paused: false,
                looping: false,
                control_caps: Some(PresentationControlCaps::ALL),
                late_policy: LateArrivalPolicy::SeekToLive,
                drift_config: DriftCorrectionConfig::default(),
                kind: PresentationKind::Countdown {
                    step_interval_ms: 1_000,
                    label: "bucket_event".to_owned(),
                },
                target: PresentationTarget::Bucket(4),
            },
            &[p1, p2],
        )
        .unwrap();

    // Disconnecting player 1 auto-cancels solo_id immediately.
    assert_eq!(sched.on_player_disconnect(PlayerId(1)), vec![solo_id]);
    assert_eq!(sched.active_count(), 1);

    // Unloading `story_res` cancels remaining bucket_id and broadcasts Cancel(ResourceStopped).
    let cancels = sched.cancel_owned_by_resource("story_res", 2_000, &[p2]);
    assert_eq!(cancels.len(), 1);
    assert!(matches!(
        cancels[0].msg,
        PresentationWireMsg::Cancel {
            event_id,
            reason: PresentationCancelReason::ResourceStopped,
            ..
        } if event_id == bucket_id
    ));
    assert_eq!(sched.active_count(), 0);

    // A late joiner arriving after resource unload MUST receive zero phantom presentations!
    let late = sched.on_lmp3_hello(PlayerId(3), 4, caps, 2_500);
    assert!(late.is_empty());
}

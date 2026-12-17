//! Periodic snapshots for the diagnostics run recorder (`AMERICASM_DIAG`, see
//! `docs/DIAG_RUNS.md`). Read-only: nothing here changes what the client or its sync does.
//!
//! - [`tick_net`] runs from every transport poll (also while loading): `net` and `perf` samples,
//!   resources and NUI.
//! - [`tick`] runs from the in-world game tick: local player, remote players, vehicles and the
//!   world sync smoothness counters.

use std::sync::Mutex;
use std::time::Instant;

use americasm_diagrun::{self as dr, Every};
use americasm_proto::{PlayerId, PlayerState};

use super::AsiRuntime;
use crate::diag_probes;

static NET_GATE: Mutex<Every> = Mutex::new(Every::sample());
static WORLD_GATE: Mutex<Every> = Mutex::new(Every::sample());

fn due(gate: &Mutex<Every>, now: Instant) -> bool {
    dr::enabled() && gate.lock().is_ok_and(|mut g| g.due(now))
}

/// Network, performance, resource and NUI sample (at most once per sample interval).
pub(super) fn tick_net(rt: &mut AsiRuntime, now: Instant) {
    if !due(&NET_GATE, now) {
        return;
    }
    let t = &rt.transport;
    let clock = t.render_clock();
    let (backlog_msgs, backlog_bytes) = t.script_event_backlog();
    let (rx_bps, tx_bps) = rates(now, t.rx_wire_bytes(), t.tx_wire_bytes());
    dr::emit("transport", "net.stats", |r| {
        r.str("channel", "all")
            .num("rx_bytes_per_s", rx_bps)
            .num("tx_bytes_per_s", tx_bps)
            .debug("status", &t.status())
            .opt_str(
                "player_id",
                t.local_player_id().map(|p| p.raw().to_string()).as_deref(),
            )
            .uint("rtt_ms", u64::from(t.rtt_ms()))
            .num("loss_pct", f64::from(t.packet_loss_pct()))
            .uint("rx_pps", u64::from(t.rx_packets_per_sec()))
            .uint("rx_bytes_total", t.rx_wire_bytes())
            .uint("rx_packets_total", t.rx_wire_packets())
            .uint("tx_bytes_total", t.tx_wire_bytes())
            .uint("tx_packets_total", t.tx_wire_packets())
            .uint("replay_drops_total", t.replay_window_drops())
            .uint("skipped_unknown_total", t.skipped_unknown_packets())
            .uint(
                "vehicle_motion_overflows_total",
                t.vehicle_motion_overflows(),
            )
            .uint("server_tick_hz", u64::from(t.server_tick_hz()))
            .uint(
                "last_rx_snapshot_tick",
                u64::from(t.last_rx_snapshot_tick()),
            )
            .opt_str(
                "est_server_time_ms",
                t.estimated_server_time_ms()
                    .map(|v| v.to_string())
                    .as_deref(),
            )
            .num("render_delay_ms", f64::from(clock.delay_ms()))
            .num("render_jitter_ms", f64::from(clock.jitter_ms()))
            .uint("render_clock_snaps_total", u64::from(clock.snap_count()))
            .uint("script_backlog_msgs", backlog_msgs as u64)
            .uint("script_backlog_bytes", backlog_bytes as u64)
            .debug("interp", &t.interp_stats())
            .debug("impairment", &t.impairment_stats())
            .debug("lmp3_caps", &t.negotiated_lmp3_caps())
            .uint("remote_players", t.remote_players().len() as u64)
            .uint("vehicles", t.vehicles().len() as u64)
            .uint("shared_npcs", t.shared_npcs().len() as u64);
        diag_probes::flush_counters(r);
    });
    if let Some(est) = t.estimated_server_time_ms() {
        let rtt = t.rtt_ms();
        dr::emit(dr::sync::streams::CLOCK, "clock", |r| {
            r.uint("server_time_ms_est", est)
                .uint("rtt_ms", u64::from(rtt))
                .num("uncertainty_ms", f64::from(rtt) / 2.0);
        });
    }
    diag_probes::sample_perf(crate::overlay_d3d12::current_fps());

    let (synced, total) = rt.resources.sync_progress();
    let metrics = rt.resources.resource_metrics_snapshot();
    dr::emit("scripts", "script.resources", |r| {
        r.uint("synced", synced as u64)
            .uint("total", total as u64)
            .bool("syncing", rt.resources.is_syncing())
            .objs("res", metrics.iter(), |o, (name, m, handles)| {
                o.str("name", name)
                    .uint("last_tick_us", m.last_tick_us)
                    .num("tick_ema_us", m.tick_ema_us)
                    .uint("tick_p99_us", m.tick_p99_us)
                    .uint("warnings", m.warnings)
                    .uint("throttled_ticks", m.throttled_ticks)
                    .uint("mem_kib", (m.memory_bytes / 1024) as u64)
                    .uint("handles", *handles as u64);
            });
    });

    let nui = rt.resources.nui();
    let frames = nui.mounted_frames();
    dr::emit("nui", "nui.state", |r| {
        r.debug("backend", &nui.backend_mode())
            .debug("focus", &nui.focus())
            .opt_str("focus_owner", nui.focus_owner())
            .opt_str("active_url", nui.active_url())
            .str("attach_detail", nui.last_attach_detail())
            .debug("frames", &frames)
            .strs("hidden", nui.hidden_frames().iter().map(String::as_str))
            .uint("duis", nui.mounted_duis().len() as u64);
    });
}

static LAST_TOTALS: Mutex<Option<(Instant, u64, u64)>> = Mutex::new(None);

/// Received and sent bytes per second since the previous sample.
fn rates(now: Instant, rx: u64, tx: u64) -> (f64, f64) {
    let Ok(mut last) = LAST_TOTALS.lock() else {
        return (0.0, 0.0);
    };
    let out = match *last {
        Some((at, prx, ptx)) => {
            let secs = now.saturating_duration_since(at).as_secs_f64().max(1e-3);
            (
                rx.saturating_sub(prx) as f64 / secs,
                tx.saturating_sub(ptx) as f64 / secs,
            )
        }
        None => (0.0, 0.0),
    };
    *last = Some((now, rx, tx));
    out
}

/// In-world sample: local player, remote players, vehicles, world sync counters.
pub(super) fn tick(rt: &mut AsiRuntime, local: Option<&PlayerState>, now: Instant) {
    if !due(&WORLD_GATE, now) {
        return;
    }
    // Scenario validity: a run step only counts while both sides are really in the world.
    dr::sync::scenario_state(|r| {
        r.bool("in_creator", crate::overlay_d3d12::is_creator_open())
            .bool("world_ready", rt.world_ready)
            .bool("loading", !rt.entered_world_notified)
            .bool(
                "connected",
                rt.transport.status() == americasm_proto::ConnectionStatus::Connected,
            )
            .debug("routing_bucket", &rt.world_sync.current_routing_bucket())
            .bool("downed", rt.local_downed)
            .uint("remote_players", rt.transport.remote_players().len() as u64);
    });
    dr::emit("sync", "sync.snapshot.local", |r| {
        r.bool("world_ready", rt.world_ready)
            .bool("entered_world", rt.entered_world_notified)
            .bool("downed", rt.local_downed)
            .num("health", f64::from(rt.local_health));
        if let Some(s) = local {
            r.obj("engine", |o| diag_probes::put_player_state(o, s));
        }
        diag_probes::last_sent(r);
    });

    let t = &rt.transport;
    let est = t.estimated_server_time_ms();
    let peers: Vec<_> = t.remote_players().values().collect();
    dr::emit("sync", "sync.snapshot.remote_players", |r| {
        r.objs("peers", peers.iter(), |o, p| {
            o.uint("id", u64::from(p.player_id.raw()))
                .str("nick", &p.nickname)
                .str("model", &format!("{:#x}", p.ped_model))
                .uint("last_seq", u64::from(p.last_seq))
                .uint("last_recv_ms", p.last_recv_ms)
                .uint("snapshots", p.snapshot_count() as u64)
                .num("peer_delay_ms", f64::from(p.peer_delay_ms()))
                .uint("newest_server_ms", p.latest_server_time_ms());
            if let Some(e) = est {
                o.int(
                    "behind_server_ms",
                    e as i64 - p.latest_server_time_ms() as i64,
                );
            }
            if let Some(s) = p.latest_state() {
                o.obj("latest", |l| diag_probes::put_player_state(l, s));
            }
        });
    });

    let vehicles: Vec<_> = t.vehicles().iter().collect();
    dr::emit("sync", "sync.snapshot.vehicles", |r| {
        r.objs("veh", vehicles.iter(), |o, (id, v)| {
            diag_probes::put_vehicle_state(o, v);
            if let Some(epoch) = t.entity_owner_epoch(**id) {
                o.uint("owner_epoch", u64::from(epoch));
            }
            if let Some(ms) = t.vehicle_server_time_ms(**id) {
                o.uint("server_ms", ms);
            }
            o.bool(
                "spawned_here",
                rt.world_sync.veh_ptr_for_net_id(**id).is_some(),
            );
        });
    });

    let ws = &rt.world_sync;
    let (tracked_peds, tracked_vehs) = ws.tracked_counts();
    dr::emit("sync", "sync.snapshot.world", |r| {
        r.uint("active_peds", ws.active_ped_count() as u64)
            .uint("active_vehicles", ws.active_vehicle_count() as u64)
            .uint("active_props", ws.active_prop_count() as u64)
            .uint("tracked_avatars", ws.tracked_avatar_count() as u64)
            .uint("tracked_vehicles", ws.tracked_vehicle_count() as u64)
            .uint("tracked_peds_total", tracked_peds as u64)
            .uint("tracked_vehs_total", tracked_vehs as u64)
            .uint("replicated_peds", ws.replicated_ped_count() as u64)
            .uint("shared_npcs_owned", ws.shared_owned_npc_count() as u64)
            .uint("shared_npcs_remote", ws.shared_remote_npc_count() as u64)
            .uint("engine_props", ws.engine_prop_count() as u64)
            .uint("weapon_drop_props", ws.weapon_drop_prop_count() as u64)
            .debug("metaped_lru", &ws.metaped_lru_stats())
            .debug("feel_since_30s_report", ws.feel_stats());
    });
}

/// Last physical position for a single traced entity, only while its body is continuous.
struct BodyPoint {
    instance: u32,
    generation: Option<u32>,
    model: Option<u64>,
    frame: u64,
    pos: [f32; 3],
    at: Instant,
}

#[derive(Default)]
struct SampleHistory {
    session: Option<Instant>,
    // A replacement body can keep receiving the same peer's buffered poses.
    // The source cursor belongs to the peer visit, not to the physical body.
    sources: std::collections::HashMap<u16, (u32, u32)>,
    bodies: std::collections::HashMap<(dr::sync::Kind, u32), BodyPoint>,
}

static HISTORY: Mutex<Option<SampleHistory>> = Mutex::new(None);
static REPLAY_CFG: Mutex<Option<u64>> = Mutex::new(None);

impl SampleHistory {
    fn begin_session(&mut self, session: Option<Instant>) {
        if self.session != session {
            self.sources.clear();
            self.bodies.clear();
            self.session = session;
        }
    }

    fn observe_source(&mut self, id: u16, generation: u32, seq: u32) -> bool {
        if let Some(&(visit, previous)) = self.sources.get(&id)
            && visit == generation
        {
            // Compact snapshots wrap through zero. Interpolation also inserts
            // synthetic idle holds carrying the previous source sequence.
            let delta = seq.wrapping_sub(previous);
            if delta == 0 || delta >= 1 << 31 {
                return false;
            }
        }
        self.sources.insert(id, (generation, seq));
        true
    }

    fn velocity(
        &mut self,
        e: &dr::sync::Ent,
        pos: [f32; 3],
        now: Instant,
        frame: u64,
    ) -> Option<[f32; 3]> {
        let instance = e.instance?;
        let prev = self.bodies.insert(
            (e.kind, e.net_id),
            BodyPoint {
                instance,
                generation: e.generation,
                model: e.model,
                frame,
                pos,
                at: now,
            },
        )?;
        if prev.instance != instance
            || prev.generation != e.generation
            || prev.model != e.model
            || prev.frame.wrapping_add(1) != frame
        {
            return None;
        }
        let dt = now.saturating_duration_since(prev.at).as_secs_f32();
        (dt > 1e-3 && dt < 1.0).then(|| {
            [
                (pos[0] - prev.pos[0]) / dt,
                (pos[1] - prev.pos[1]) / dt,
                (pos[2] - prev.pos[2]) / dt,
            ]
        })
    }

    fn finish_frame(&mut self, frame: u64, tracked: impl Fn(u16) -> bool) {
        self.sources.retain(|id, _| tracked(*id));
        self.bodies.retain(|_, point| point.frame == frame);
    }
}

/// Per-game-tick sync trace (every tick, traced entities only; `AMERICASM_DIAG_TRACE`):
/// local engine state, newly received remote states, and for each remote avatar and vehicle the
/// network target the sync drew towards versus the physical body read back from the engine.
/// Read-only: engine memory is read with the same checked readers the sync uses.
pub(super) fn body_tick(rt: &AsiRuntime, local: Option<&PlayerState>, now: Instant) {
    use americasm_diagrun::sync::{self, Body, Ent, Pose, Src, Stage};
    if !dr::enabled() {
        return;
    }
    let frame = sync::next_frame();
    let t = &rt.transport;
    let me = t.local_player_id().map(|p| u32::from(p.raw()));

    if let (Some(s), Some(id)) = (local, me) {
        let ent = Ent {
            model: Some(s.ped_model),
            ..Ent::player(id)
        };
        sync::stage(
            Stage::LocalSample,
            &ent,
            &Src {
                source_tick: Some(s.tick_ms),
                seq: Some(s.seq),
                ..Src::default()
            },
            &Pose {
                pos: s.pos,
                vel: Some(s.vel),
                yaw_rad: Some(s.heading),
                rot: None,
            },
            |r| {
                r.int("seat", i64::from(s.seat_idx))
                    .str("flags", &format!("{:#x}", s.flags));
            },
        );
    }

    // Replay config, recorded again whenever the snapshot interval changes (full level only).
    if dr::full() {
        let interval = t.snapshot_interval_ms();
        let mut g = REPLAY_CFG.lock().unwrap_or_else(|p| p.into_inner());
        if *g != Some(interval) {
            *g = Some(interval);
            sync::replay_input("cfg", None, |r| {
                r.uint(
                    "interp_delay_ms",
                    americasm_proto::interp::DEFAULT_INTERP_DELAY_MS,
                )
                .uint("snapshot_interval_ms", interval)
                .bool("interp_delay_is_default", true);
            });
        }
    }

    let mut guard = HISTORY.lock().unwrap_or_else(|p| p.into_inner());
    let history = guard.get_or_insert_with(SampleHistory::default);
    history.begin_session(rt.connected_at);
    // Observe each source pose exactly once, including multiple arrivals in one frame.
    {
        for (pid, p) in t.remote_players() {
            let key = pid.raw();
            let generation = t.peer_visibility_gen(*pid);
            for (recv_ms, server_ms, s) in p.snapshots_iter() {
                if !history.observe_source(key, generation, s.seq) {
                    continue;
                }
                let ent = Ent {
                    generation: Some(generation),
                    model: Some(s.ped_model),
                    ..Ent::player(u32::from(key))
                };
                sync::stage(
                    Stage::RemoteReceive,
                    &ent,
                    &Src {
                        source_tick: Some(s.tick_ms),
                        seq: Some(s.seq),
                        server_ms: Some(server_ms),
                        ..Src::default()
                    },
                    &Pose {
                        pos: s.pos,
                        vel: Some(s.vel),
                        yaw_rad: Some(s.heading),
                        rot: None,
                    },
                    |r| {
                        r.uint("arrival_ms", recv_ms)
                            .int("seat", i64::from(s.seat_idx));
                    },
                );
                // Replay inputs: observed after the fact (once per game tick), so the arrival's
                // clock delay is the current one and poll_gap_ms is not available from here.
                sync::replay_input("arrival", Some(&ent), |r| {
                    r.uint("recv_ms", recv_ms)
                        .uint("server_time_ms", server_ms)
                        .num("clock_delay_ms", f64::from(t.render_clock().delay_ms()))
                        .num("peer_delay_ms", f64::from(p.peer_delay_ms()))
                        .bool("approx", true);
                });
                sync::replay_input("snap", Some(&ent), |r| {
                    r.uint("recv_ms", recv_ms)
                        .uint("server_time_ms", server_ms)
                        .uint("sequence", u64::from(s.seq))
                        .uint("source_tick", u64::from(s.tick_ms))
                        .v3("pos", s.pos)
                        .v3("vel", s.vel)
                        .num("yaw_rad", f64::from(s.heading))
                        .uint("flags", u64::from(s.flags))
                        .str("model_hash", &format!("{:#x}", s.ped_model))
                        .uint("weapon_hash", u64::from(s.weapon_hash))
                        .uint("veh_net_id", u64::from(s.veh_net_id.0))
                        .str("veh_model", &format!("{:#x}", s.veh_model))
                        .v3("veh_pos", s.veh_pos)
                        .num("veh_yaw_rad", f64::from(s.veh_heading))
                        .int("seat_idx", i64::from(s.seat_idx));
                });
            }
        }
    }

    let render_ms = t.peek_render_server_time_ms();
    for a in rt.world_sync.diag_avatars() {
        let id = u32::from(a.player.raw());
        let peer = t.remote_player(a.player);
        let latest = peer.and_then(|p| p.latest_state());
        let mut ent = Ent {
            model: Some(a.model),
            generation: Some(t.peer_visibility_gen(a.player)),
            entity_valid: Some(a.ped_ptr != 0),
            ..Ent::player(id)
        };
        if !sync::traced(&ent) {
            continue;
        }
        ent.instance = sync::instance_id(a.ped_ptr);
        let body_pos = crate::world_sync::read_entity_pos(a.ped_ptr);
        let body_yaw = crate::world_sync::read_entity_heading(a.ped_ptr);
        let body_v = body_pos
            .filter(|_| peer.is_some())
            .and_then(|p| history.velocity(&ent, p, now, frame));
        let loco = a.loco;
        let gait = format!("{:?}", loco.last_gait).to_ascii_lowercase();
        let command = if loco.active_move_task {
            "move_task"
        } else {
            "none"
        };
        let target = Pose {
            pos: a.net_pos,
            vel: latest.map(|s| s.vel),
            yaw_rad: latest.map(|s| s.heading),
            rot: None,
        };
        let src = Src {
            source_tick: latest.map(|s| s.tick_ms),
            seq: latest.map(|s| s.seq),
            ..Src::default()
        };
        // The rendered target at the current render time (same sampling the live code uses).
        let rendered = render_ms.and_then(|ms| {
            t.remote_player(a.player)
                .and_then(|p| p.sample_rendered(ms))
                .map(|st| (ms, st.pos))
        });
        sync::stage(Stage::RemoteInterpolate, &ent, &src, &target, |r| {
            if let Some((ms, pos)) = rendered {
                r.uint("render_ms", ms).v3("target_pos", pos);
            }
            r.v3("written_pos", a.written_pos)
                .num("written_yaw_rad", f64::from(a.written_heading))
                .num("smoothed_yaw_rad", f64::from(loco.smoothed_heading))
                .num("applied_yaw_rad", f64::from(loco.last_applied_heading));
        });
        sync::body(
            &ent,
            &Body {
                target,
                body_after: body_pos,
                body_yaw_rad: body_yaw,
                body_vel: body_v,
                command: Some(command),
                command_age_ms: loco
                    .last_task_at
                    .map(|at| now.saturating_duration_since(at).as_millis() as u32),
                gait: Some(&gait),
                src,
                ..Body::default()
            },
        );
        dr::emit_full(sync::streams::LOCOMOTION, "sync.remote.loco_state", |r| {
            r.str("entity", &ent.key())
                .str("action_flags", &format!("{:#x}", a.action_flags))
                .debug("loco", loco);
        });
    }

    for v in rt.world_sync.diag_vehicles() {
        let mut ent = Ent {
            model: Some(v.model),
            entity_valid: Some(v.veh_ptr != 0),
            ..Ent::vehicle(v.net_id.0)
        };
        if !sync::traced(&ent) {
            continue;
        }
        ent.instance = sync::instance_id(v.veh_ptr);
        let net = t.vehicles().get(&v.net_id);
        let body_pos = crate::world_sync::read_entity_pos(v.veh_ptr);
        let body_v = body_pos
            .filter(|_| net.is_some())
            .and_then(|p| history.velocity(&ent, p, now, frame));
        sync::vehicle(
            &ent,
            &sync::VehBody {
                target: net.map(|n| Pose {
                    pos: n.pos,
                    vel: Some(n.vel),
                    yaw_rad: None,
                    rot: Some(n.rot_quat),
                }),
                body: body_pos.map(|p| Pose {
                    pos: p,
                    vel: body_v,
                    yaw_rad: crate::world_sync::read_entity_heading(v.veh_ptr),
                    rot: None,
                }),
                ang_vel: net.map(|n| n.ang_vel),
                steer: net.map(|n| n.steer_angle),
                engine_health: v.engine_hp,
                body_health: v.body_hp,
                src: Src {
                    server_ms: t.vehicle_server_time_ms(v.net_id),
                    ..Src::default()
                },
                ..sync::VehBody::default()
            },
            |r| {
                r.v3("written_pos", v.written_pos)
                    .raw(
                        "written_rot",
                        &americasm_diagrun::debug_to_json(&format!("{:?}", v.written_rot)),
                    )
                    .str("flags", &format!("{:#x}", v.flags));
                if let Some(n) = net {
                    r.uint("owner_id_net", u64::from(n.owner.raw()))
                        .debug("seats", &n.seat_occupants);
                }
            },
        );
    }
    history.finish_frame(frame, |id| t.remote_players().contains_key(&PlayerId(id)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use dr::sync::Ent;
    use std::time::Duration;

    #[test]
    fn source_observations_advance_inside_each_poll_and_across_wrap() {
        let mut history = SampleHistory::default();
        let mut accept = |batch: &[u32]| {
            batch
                .iter()
                .copied()
                .filter(|&seq| history.observe_source(7, 2, seq))
                .collect::<Vec<_>>()
        };
        let m = u32::MAX;
        assert_eq!(accept(&[m - 2, m - 2, m, m - 1]), [m - 2, m]);
        assert_eq!(accept(&[m, 0, 0, 1, m, 2]), [0, 1, 2]);
        assert!(accept(&[2, 1, 2 + (1 << 31)]).is_empty());
    }

    #[test]
    fn peer_rejoin_departure_and_reconnect_reset_only_the_correct_sources() {
        let mut h = SampleHistory::default();
        assert!(h.observe_source(7, 2, 84));
        assert!(h.observe_source(8, 2, 84));
        assert!(h.observe_source(7, 4, 1));
        assert!(!h.observe_source(8, 2, 1));
        h.finish_frame(1, |id| id == 8);
        assert_eq!(h.sources.len(), 1);
        assert!(h.observe_source(7, 4, 0));
        assert!(!h.observe_source(8, 2, 84));
        h.begin_session(Some(Instant::now()));
        assert!(h.sources.is_empty());
        assert!(h.observe_source(8, 2, 1));
    }

    #[test]
    fn velocity_requires_one_continuous_traced_body() {
        let mut h = SampleHistory::default();
        let t = Instant::now();
        let mut e = Ent {
            instance: Some(11),
            generation: Some(2),
            model: Some(6),
            ..Ent::player(7)
        };
        let sample = |h: &mut SampleHistory, e: &Ent, frame: u64| {
            h.velocity(
                e,
                [frame as f32 * 0.25, 0., 0.],
                t + Duration::from_millis(frame * 50),
                frame,
            )
        };
        assert_eq!(sample(&mut h, &e, 1), None);
        assert_eq!(sample(&mut h, &e, 2), Some([5., 0., 0.]));
        e.instance = Some(12);
        assert_eq!(sample(&mut h, &e, 3), None);
        e.generation = Some(4);
        assert_eq!(sample(&mut h, &e, 4), None);
        e.model = Some(9);
        assert_eq!(sample(&mut h, &e, 5), None);
        assert_eq!(h.bodies.len(), 1);
        let car = Ent {
            kind: dr::sync::Kind::Vehicle,
            ..e
        };
        assert_eq!(sample(&mut h, &car, 6), None);
        h.finish_frame(6, |_| true);
        assert_eq!(h.bodies.len(), 1);
        assert_eq!(sample(&mut h, &e, 7), None);
        h.finish_frame(8, |_| false);
        assert!(h.bodies.is_empty());
    }
}

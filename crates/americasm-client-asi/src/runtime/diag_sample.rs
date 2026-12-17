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
use americasm_proto::PlayerState;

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
            .opt_str("player_id", t.local_player_id().map(|p| p.raw().to_string()).as_deref())
            .uint("rtt_ms", u64::from(t.rtt_ms()))
            .num("loss_pct", f64::from(t.packet_loss_pct()))
            .uint("rx_pps", u64::from(t.rx_packets_per_sec()))
            .uint("rx_bytes_total", t.rx_wire_bytes())
            .uint("rx_packets_total", t.rx_wire_packets())
            .uint("tx_bytes_total", t.tx_wire_bytes())
            .uint("tx_packets_total", t.tx_wire_packets())
            .uint("replay_drops_total", t.replay_window_drops())
            .uint("skipped_unknown_total", t.skipped_unknown_packets())
            .uint("vehicle_motion_overflows_total", t.vehicle_motion_overflows())
            .uint("server_tick_hz", u64::from(t.server_tick_hz()))
            .uint("last_rx_snapshot_tick", u64::from(t.last_rx_snapshot_tick()))
            .opt_str("est_server_time_ms", t.estimated_server_time_ms().map(|v| v.to_string()).as_deref())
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
            (rx.saturating_sub(prx) as f64 / secs, tx.saturating_sub(ptx) as f64 / secs)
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
                o.int("behind_server_ms", e as i64 - p.latest_server_time_ms() as i64);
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
            o.bool("spawned_here", rt.world_sync.veh_ptr_for_net_id(**id).is_some());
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

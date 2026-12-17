//! Server probes for the diagnostics run recorder (`americasm-diagrun`, build with
//! `--features diag`; see `docs/DIAG_SCHEMA.md`). Read-only: nothing here changes what the server
//! decides or sends. Streams: `timeline` (sync.server.receive/accept/publish), `entities`
//! (corrections, kicks, session ends), `scripts` (events in/out), `authority` (per-sample client
//! table), `resources` (resmon snapshot), `frames` (every tick at full level), `clock-sync`.

use std::sync::Mutex;
use std::time::Instant;

use americasm_diagrun::sync::{self, Ent, Pose, Src, Stage};
use americasm_diagrun::{self as dr, Every};
use americasm_proto::{PlayerId, PlayerState};

use super::Server;

static SAMPLE_GATE: Mutex<Every> = Mutex::new(Every::sample());

fn ent(id: PlayerId, s: &PlayerState, bucket: Option<u32>) -> Ent {
    Ent {
        owner: Some(u32::from(id.raw())),
        bucket,
        model: Some(s.ped_model),
        ..Ent::player(u32::from(id.raw()))
    }
}

fn pose(s: &PlayerState) -> Pose {
    Pose { pos: s.pos, vel: Some(s.vel), yaw_rad: Some(s.heading), rot: None }
}

fn src(s: &PlayerState) -> Src {
    Src { source_tick: Some(s.tick_ms), seq: Some(s.seq), ..Src::default() }
}

/// A player state arrived (before any validation).
pub(super) fn receive(id: PlayerId, s: &PlayerState, pkt_seq: u32) {
    if !dr::enabled() {
        return;
    }
    sync::stage(Stage::ServerReceive, &ent(id, s, None), &src(s), &pose(s), |r| {
        r.uint("packet_seq", u64::from(pkt_seq))
            .int("seat", i64::from(s.seat_idx))
            .str("flags", &format!("{:#x}", s.flags));
    });
}

/// A player state became the authoritative state.
pub(super) fn accept(id: PlayerId, s: &PlayerState, bucket: u32) {
    if !dr::enabled() {
        return;
    }
    sync::stage(Stage::ServerAccept, &ent(id, s, Some(bucket)), &src(s), &pose(s), |r| {
        r.int("seat", i64::from(s.seat_idx)).str("flags", &format!("{:#x}", s.flags));
    });
}

/// The state relayed for `id` this tick (`resampled` to the tick instant, `dirty` = changed).
pub(super) fn publish(id: PlayerId, s: &PlayerState, dirty: bool, resampled: bool, bucket: u32, server_tick: u32, server_ms: u32) {
    if !dr::enabled() {
        return;
    }
    let src = Src {
        server_tick: Some(server_tick),
        server_ms: Some(u64::from(server_ms)),
        ..src(s)
    };
    sync::stage(Stage::ServerPublish, &ent(id, s, Some(bucket)), &src, &pose(s), |r| {
        r.bool("dirty", dirty).bool("resampled", resampled);
    });
}

/// The server moved a player (anticheat snap-back, script teleport, respawn).
pub(super) fn force_teleport(id: PlayerId, pos: [f32; 3], reason: &str) {
    dr::emit("entities", "correction.server_teleport", |r| {
        r.str("entity", &format!("player:{}", id.raw())).v3("pos", pos).str("reason", reason);
    });
}

/// A player was kicked (any reason, anticheat included).
pub(super) fn kick(id: PlayerId, reason: &str, actor: &str) {
    dr::emit_error("entities", "player.kick", |r| {
        r.str("entity", &format!("player:{}", id.raw())).str("reason", reason).str("actor", actor);
    });
}

/// A client session ended.
pub(super) fn session_end(id: PlayerId, reason: &str, client_quit: bool) {
    dr::emit("entities", "player.session_end", |r| {
        r.str("entity", &format!("player:{}", id.raw())).str("reason", reason).bool("client_quit", client_quit);
    });
}

/// A net event from a client (or the server itself) reached the server.
pub(super) fn event_in(sender: PlayerId, name: &str, bytes: usize) {
    dr::emit_full("scripts", "script.event_in", |r| {
        r.uint("from", u64::from(sender.raw())).str("name", name).uint("bytes", bytes as u64);
    });
}

/// A reliable script message queued for a client.
pub(super) fn event_out(dest: PlayerId, msg: &americasm_proto::ReliableMsg) {
    dr::emit_full("scripts", "script.event_out", |r| {
        r.uint("to", u64::from(dest.raw())).str("kind", &dr::variant_name(msg));
    });
}

impl Server {
    /// Once per tick that broadcast: tick timing (every tick at full level) and the per-sample
    /// snapshots.
    pub(super) fn diag_after_tick(&mut self, now: Instant, elapsed_us: u64, phases: &[u64]) {
        if !dr::enabled() {
            return;
        }
        sync::next_frame();
        dr::emit_full("frames", "server.tick", |r| {
            r.uint("server_tick", u64::from(self.server_tick))
                .uint("elapsed_us", elapsed_us)
                .uint("late_us", self.tick_last_late_us)
                .raw("phases_us", &format!("{phases:?}").replace(' ', ""));
        });
        if elapsed_us > self.tick_interval.as_micros() as u64 {
            dr::emit("perf", "server.tick_overrun", |r| {
                r.uint("server_tick", u64::from(self.server_tick))
                    .uint("elapsed_us", elapsed_us)
                    .uint("budget_us", self.tick_interval.as_micros() as u64)
                    .raw("phases_us", &format!("{phases:?}").replace(' ', ""));
            });
        }
        if !SAMPLE_GATE.lock().is_ok_and(|mut g| g.due(now)) {
            return;
        }
        let server_ms = self.elapsed_ms_u64(now);
        dr::emit(sync::streams::CLOCK, "clock", |r| {
            r.uint("server_time_ms", server_ms).uint("server_tick", u64::from(self.server_tick));
        });
        let clients: Vec<_> = self.clients.values().collect();
        dr::emit("authority", "server.clients", |r| {
            r.uint("server_tick", u64::from(self.server_tick))
                .uint("tick_deadline_misses", self.tick_deadline_misses)
                .uint("bots", self.bots.len() as u64)
                .uint("vehicles", self.entity_authority.vehicles_slice().len().max(self.vehicles.len()) as u64)
                .objs("clients", clients.iter(), |o, c| {
                    o.uint("player_id", u64::from(c.player_id.raw()))
                        .str("nick", &c.nickname)
                        .uint("rtt_ms", u64::from(c.rtt_ms))
                        .uint("routing_bucket", u64::from(c.routing_bucket))
                        .bool("in_character_creator", c.in_character_creator)
                        .bool("has_state", c.has_state)
                        .uint("last_heard_ms", now.saturating_duration_since(c.last_heard).as_millis() as u64)
                        .uint("outbox", c.outbox.len() as u64)
                        .uint("script_backlog", c.script_backlog.len() as u64)
                        .uint("script_backlog_bytes", c.script_backlog_bytes as u64)
                        .uint("script_backlog_drops", c.script_backlog_drops)
                        .uint("egress_bytes_sent", c.egress_bytes_sent)
                        .uint("acked_snapshot_tick", u64::from(c.acked_snapshot_tick));
                    if c.has_state {
                        o.obj("state", |s| {
                            let st = &c.latest_state;
                            s.uint("sequence", u64::from(st.seq))
                                .uint("source_tick", u64::from(st.tick_ms))
                                .v3("pos", st.pos)
                                .v3("vel", st.vel)
                                .num("yaw_rad", f64::from(st.heading))
                                .int("seat", i64::from(st.seat_idx))
                                .str("flags", &format!("{:#x}", st.flags));
                        });
                    }
                });
        });
        // Scenario validity from the server's point of view.
        sync::scenario_state(|r| {
            r.objs("clients", clients.iter(), |o, c| {
                o.uint("player_id", u64::from(c.player_id.raw()))
                    .bool("in_creator", c.in_character_creator)
                    .uint("routing_bucket", u64::from(c.routing_bucket))
                    .bool("has_state", c.has_state);
            });
        });
        let resmon = self.resmon_json();
        dr::emit("resources", "server.resmon", |r| {
            r.raw("resmon", &resmon);
        });
    }
}

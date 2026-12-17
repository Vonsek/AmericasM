//! `am-diag synth`: writes a synthetic run bundle in the recorder's layout (docs/DIAG_SCHEMA.md)
//! so the tools can be tried and tested without the game. Client A walks, pivots, sprints and
//! vaults; client B observes it and drives a car client A observes. `--quality bad` injects the
//! failure modes the detectors look for.

use std::fs;
use std::io::Write;
use std::path::Path;

use americasm_proto::interp::RemotePlayer;
use americasm_proto::types::PlayerId;
use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::replay::state_from;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Quality {
    Good,
    Bad,
}

/// Tiny deterministic PRNG (xorshift) so output is reproducible per seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn noise(&mut self, amp: f64) -> f64 {
        (self.next() * 2.0 - 1.0) * amp
    }
}

const UTC0: i64 = 1_797_514_068_000_000;

struct Writer {
    dir: std::path::PathBuf,
    tag: String,
    /// This participant's mono clock = true time + offset.
    mono_offset_us: i64,
    rec: u64,
    files: std::collections::BTreeMap<String, Vec<u8>>,
}

impl Writer {
    fn new(root: &Path, tag: &str, mono_offset_us: i64) -> Result<Self> {
        let dir = root.join(tag);
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            tag: tag.into(),
            mono_offset_us,
            rec: 0,
            files: Default::default(),
        })
    }
    fn emit(&mut self, stream: &str, event: &str, true_us: i64, frame: u64, fields: Value) {
        self.rec += 1;
        let mut m = Map::new();
        m.insert("event".into(), json!(event));
        m.insert("mono_us".into(), json!(true_us + self.mono_offset_us));
        m.insert("utc_us".into(), json!(UTC0 + true_us));
        m.insert("rec".into(), json!(self.rec));
        m.insert("frame_id".into(), json!(frame));
        m.insert("client_id".into(), json!(self.tag));
        if let Value::Object(f) = fields {
            m.extend(f);
        }
        let buf = self.files.entry(stream.into()).or_default();
        serde_json::to_writer(&mut *buf, &Value::Object(m)).unwrap();
        buf.push(b'\n');
    }
    fn finish(self, role: &str, extra: Value) -> Result<()> {
        let mut events = Vec::new();
        for (stream, data) in &self.files {
            fs::write(self.dir.join(format!("{stream}.jsonl")), data)?;
            events
                .push(json!({"stream": stream, "n": data.iter().filter(|b| **b == b'\n').count()}));
        }
        let mut manifest = json!({
            "run_id": "synthetic", "tag": self.tag, "role": role, "level": "full",
            "diagrun_version": 1, "os": "synthetic", "env": {"AMERICASM_DIAG": "full"},
        });
        if let (Value::Object(m), Value::Object(e)) = (&mut manifest, extra) {
            m.extend(e);
        }
        fs::write(
            self.dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        fs::write(
            self.dir.join("summary.json"),
            serde_json::to_vec_pretty(
                &json!({"tag": self.tag, "lines": self.rec, "dropped": 0, "finished": true, "events": events}),
            )?,
        )?;
        Ok(())
    }
}

/// Sender path: position, yaw (rad), speed, z, gait at time `t` seconds.
fn path(t: f64) -> ([f64; 3], f64, f64, &'static str) {
    // 0-4 s walk east at 1.6 m/s; 4-4.5 s pivot to west; 4.5-10 s sprint west at 6 m/s;
    // ledge at x=-12 (reached ~7 s) raises z by 0.75 m.
    let (x, yaw, spd, gait) = if t < 4.0 {
        (1.6 * t, 0.0, 1.6, "walk")
    } else if t < 4.5 {
        let a = (t - 4.0) / 0.5;
        (6.4, std::f64::consts::PI * a, 0.3, "walk")
    } else {
        (6.4 - 6.0 * (t - 4.5), std::f64::consts::PI, 6.0, "sprint")
    };
    let z = if x < -12.0 { 30.75 } else { 30.0 };
    ([x, 2.0 * (t * 0.7).sin(), z], yaw, spd, gait)
}

fn wrap(a: f64) -> f64 {
    let mut a = a % std::f64::consts::TAU;
    if a > std::f64::consts::PI {
        a -= std::f64::consts::TAU;
    }
    if a < -std::f64::consts::PI {
        a += std::f64::consts::TAU;
    }
    a
}

/// Stage at which `--fault` shifts player 2 by 0.8 m during 4.9-5.8 s (inside the frozen
/// window of a bad run), so the walk has a known first divergent stage to find.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Fault {
    None,
    /// Stage 9: the server accepts a different position than it received.
    Server,
    /// Stage 12: the receiver decodes a different position than was published.
    Decode,
    /// Stage 15: the rendered target is off from the network truth.
    Interp,
    /// A 0.6 s jump at 1.0 s: the actor tucks its legs but the observer's copy keeps both feet
    /// level (legs not animated), which `leg_pose_mismatch` must catch.
    Jump,
    /// Control case for `jump`: the same jump with the legs animated on the observer too.
    JumpOk,
}

/// Jump window used by `Fault::Jump` / `Fault::JumpOk`, seconds.
const JUMP: (f64, f64) = (1.0, 1.6);

/// Ankle positions during the jump: (left, right). `tuck` scales how far the legs fold.
fn jump_feet(pos: [f64; 3], t: f64, tuck: f64) -> ([f64; 3], [f64; 3]) {
    let a = ((t - JUMP.0) / (JUMP.1 - JUMP.0)).clamp(0.0, 1.0);
    let arc = (std::f64::consts::PI * a).sin();
    let z = pos[2] - 0.95 + 0.45 * arc;
    (
        [pos[0] + 0.1, pos[1] + 0.1, z + tuck * 0.25 * arc],
        [pos[0] - 0.1, pos[1] - 0.1, z + tuck * 0.03 * arc],
    )
}

pub fn write_with(root: &Path, q: Quality, seconds: f64, seed: u64, fault: Fault) -> Result<()> {
    let bad = q == Quality::Bad;
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    fs::create_dir_all(root)?;
    let mut srv = Writer::new(root, "server", 0)?;
    let mut a = Writer::new(root, "client-A", 1_200_000)?;
    let mut b = Writer::new(root, "client-B", -400_000)?;
    let ent = |net: u32| json!({"entity": format!("player:{net}"), "entity_type": "player", "net_id": net, "owner_id": net, "routing_bucket": 0, "model_hash": "0x705e61f2", "generation": 1, "instance_id": 7});
    let merge = |base: Value, extra: Value| {
        let (Value::Object(mut x), Value::Object(y)) = (base, extra) else {
            unreachable!()
        };
        x.extend(y);
        Value::Object(x)
    };
    let scenario = json!({"name": "walk_pivot_sprint_vault", "route": "synthetic", "seed": seed, "quality": format!("{q:?}").to_lowercase()});
    fs::write(
        root.join("scenario.json"),
        serde_json::to_vec_pretty(&scenario)?,
    )?;

    for w in [&mut a, &mut b] {
        w.emit(
            "scenario",
            "state",
            0,
            0,
            json!({"in_creator": false, "world_ready": true, "bucket": 0, "loading": false}),
        );
    }
    srv.emit("scenario", "state", 0, 0, json!({"bucket": 0}));
    a.emit(
        "scenario",
        "marker",
        10_000,
        0,
        json!({"name": "scenario_start"}),
    );
    a.emit(
        "scenario",
        "marker",
        4_000_000,
        120,
        json!({"name": "pivot_180"}),
    );
    a.emit(
        "scenario",
        "marker",
        4_500_000,
        135,
        json!({"name": "sprint_start"}),
    );
    a.emit(
        "scenario",
        "marker",
        6_950_000,
        208,
        json!({"name": "vault_attempt"}),
    );

    let mut rp = RemotePlayer::new(PlayerId(2), "A", 0x705e61f2);
    b.emit(
        "replay",
        "cfg",
        0,
        0,
        merge(
            ent(2),
            json!({"interp_delay_ms": 100, "snapshot_interval_ms": 33}),
        ),
    );

    let dt = 1.0 / 30.0;
    let frames = (seconds / dt) as u64;
    let lat_a = 22_000i64; // client A -> server
    let lat_b = 27_000i64; // server -> client B
    let mut body = [0.0, 0.0, 30.0];
    let mut body_yaw = 0.0f64;
    let mut prev_body = body;
    let mut foot_anchor = body;
    let mut last_contact = false;
    let mut hard_snaps = 0;
    for f in 0..frames {
        let t = f as f64 * dt;
        let tu = (t * 1e6) as i64;
        let (pos, yaw, spd, gait) = path(t);
        let (pos_n, _, _, _) = path(t + dt);
        let vel = [
            (pos_n[0] - pos[0]) / dt,
            (pos_n[1] - pos[1]) / dt,
            (pos_n[2] - pos[2]) / dt,
        ];
        let seq = f as u32 + 1;
        let src = json!({"source_tick": (t * 1000.0) as u64, "sequence": seq, "pos": pos, "vel": vel, "speed_mps": spd, "yaw_rad": yaw});
        let e2 = merge(ent(2), src.clone());
        let in_fault = (4.9..5.8).contains(&t);
        let shifted = |v: &Value| {
            let mut v = v.clone();
            v["pos"] = json!([pos[0] + 0.8, pos[1], pos[2]]);
            v
        };
        // Like the real recorder: the sample is taken before seq is stamped (seq 0), and
        // receiver rows from compact snapshots carry the server tick in `sequence`.
        let tick = f + 5000;
        let e2rx = merge(e2.clone(), json!({"sequence": tick}));
        a.emit(
            "timeline",
            "sync.local.sample",
            tu,
            f,
            merge(e2.clone(), json!({"sequence": 0})),
        );
        a.emit("timeline", "sync.local.publish", tu + 300, f, e2.clone());
        let jitter = (rng.noise(4000.0)) as i64
            + if bad && (5.0..5.2).contains(&t) {
                60_000
            } else {
                0
            };
        let rs = tu + lat_a + jitter;
        srv.emit(
            "timeline",
            "sync.server.receive",
            rs,
            f,
            merge(e2.clone(), json!({"server_tick": tick, "from": 2})),
        );
        let e2 = if in_fault && fault == Fault::Server {
            shifted(&e2)
        } else {
            e2
        };
        let e2rx = if in_fault && fault == Fault::Server {
            shifted(&e2rx)
        } else {
            e2rx
        };
        srv.emit(
            "timeline",
            "sync.server.accept",
            rs + 150,
            f,
            merge(e2.clone(), json!({"server_tick": tick})),
        );

        srv.emit(
            "timeline",
            "sync.server.publish",
            rs + 400,
            f,
            merge(e2.clone(), json!({"server_tick": tick, "observer": 3, "server_time_ms": (rs + 400) as f64 / 1000.0})),
        );
        let rr = rs + 400 + lat_b + rng.noise(3000.0) as i64;
        if matches!(fault, Fault::Jump | Fault::JumpOk) && (JUMP.0..=JUMP.1).contains(&t) {
            // Feet rows carry contact (airborne) so the position-only foot screen stays out.
            let feet = |l: [f64; 3], r: [f64; 3]| {
                merge(
                    ent(2),
                    json!({"left_foot_pos": l, "right_foot_pos": r,
                           "left_contact": false, "right_contact": false, "action": "jump"}),
                )
            };
            let (l, r) = jump_feet(pos, t, 1.0);
            a.emit("locomotion", "sync.local.feet", tu + 100, f, feet(l, r));
            let tuck = if fault == Fault::JumpOk { 1.0 } else { 0.0 };
            let (l, r) = jump_feet(pos, t, tuck);
            b.emit("locomotion", "sync.remote.feet", rr + 1300, f, feet(l, r));
        }
        let e2 = if in_fault && fault == Fault::Decode {
            shifted(&e2rx)
        } else {
            e2rx
        };
        b.emit("timeline", "sync.remote.receive", rr, f, e2.clone());
        b.emit("replay", "snap", rr, f, merge(e2.clone(), json!({"recv_ms": rr / 1000, "server_time_ms": (rs + 400) / 1000, "server_tick": tick})));
        let st = state_from(e2.as_object().unwrap(), 2);
        rp.push_snapshot_with_server_time(st, (rr / 1000) as u64, ((rs + 400) / 1000) as u64);

        // Receiver render: server time estimate minus 100 ms.
        let render_t = ((tu + lat_a) / 1000 - 100).max(0) as u64;
        let interp = rp.sample_rendered(render_t);
        let mut target = interp
            .as_ref()
            .map(|s| [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64])
            .unwrap_or(pos);
        if in_fault && fault == Fault::Interp {
            target[0] += 0.8;
        }
        let target_yaw = interp.as_ref().map(|s| s.heading as f64).unwrap_or(yaw);
        b.emit(
            "replay",
            "render",
            rr + 500,
            f,
            merge(
                ent(2),
                json!({"render_server_time_ms": render_t, "pos": target}),
            ),
        );
        b.emit("interpolation", "interp", rr + 600, f, merge(e2.clone(), json!({"interp_delay_ms": 100, "render_ms": render_t, "target_pos": target, "buffer_depth": rp.snapshot_count(), "alpha": 0.5, "extrapolation_ms": 0, "accepted": true})));
        b.emit(
            "timeline",
            "sync.remote.interpolate",
            rr + 700,
            f,
            merge(
                e2.clone(),
                json!({"target_pos": target, "target_yaw_rad": target_yaw}),
            ),
        );
        b.emit(
            "timeline",
            "sync.remote.apply",
            rr + 900,
            f,
            merge(e2.clone(), json!({"command": "GoToPoint"})),
        );

        // Physical body model.
        let frozen = bad && (5.0..5.7).contains(&t);
        let mut correction = Value::Null;
        if frozen {
            // body does not move
        } else {
            let k = if bad { 0.55 } else { 0.85 };
            for i in 0..3 {
                body[i] += (target[i] - body[i]) * k;
            }
            body[0] += rng.noise(0.01);
        }
        if bad && (7.0..8.4).contains(&t) {
            body[2] = 30.0; // copy never climbed the ledge
        }
        let snap_now = bad && [5.7, 6.25, 6.9].iter().any(|s| (t - s).abs() < dt / 2.0);
        if snap_now {
            let v = [target[0] - body[0], target[1] - body[1], 0.0];
            correction = json!({"vector": v, "magnitude_m": (v[0] * v[0] + v[1] * v[1]).sqrt(), "reason": "stall_recovery", "hard": true});
            body = target;
            hard_snaps += 1;
        }
        // Heading: lags 250 ms behind on the bad run.
        let yaw_rate = if bad { 0.18 } else { 0.6 };
        body_yaw = wrap(body_yaw + wrap(target_yaw - body_yaw) * yaw_rate);
        let bvel = [
            (body[0] - prev_body[0]) / dt,
            (body[1] - prev_body[1]) / dt,
            (body[2] - prev_body[2]) / dt,
        ];
        let espd = (bvel[0] * bvel[0] + bvel[1] * bvel[1]).sqrt();
        let err = ((target[0] - body[0]).powi(2)
            + (target[1] - body[1]).powi(2)
            + (target[2] - body[2]).powi(2))
        .sqrt();
        let herr = wrap(target_yaw - body_yaw).abs().to_degrees();
        // Feet: planted foot drifts when the body is dragged by forced writes.
        let phase = (t * if gait == "sprint" { 3.0 } else { 1.8 }) % 1.0;
        let contact = phase < 0.5;
        if contact && !last_contact {
            foot_anchor = body;
        }
        let slide_extra = if bad && (3.9..4.6).contains(&t) {
            0.45 * ((t - 3.9).max(0.0) / 0.6)
        } else {
            0.0
        };
        let lf = if contact {
            [
                foot_anchor[0] + slide_extra,
                foot_anchor[1] + 0.1,
                body[2] - 0.98,
            ]
        } else {
            [body[0], body[1] + 0.1, body[2] - 0.9]
        };
        let rf = [body[0] - 0.2, body[1] - 0.1, body[2] - 0.98];
        last_contact = contact;
        let mut rec = merge(
            e2.clone(),
            json!({
                "target_pos": target, "target_yaw_rad": target_yaw, "target_vel": vel,
                "network_speed_mps": spd, "body_before": prev_body, "body_after": body,
                "position_error_m": err, "body_yaw_rad": body_yaw, "heading_error_deg": herr,
                "body_vel": bvel, "engine_speed_mps": espd, "command": "GoToPoint",
                "native_accepted": true, "native_executing": !frozen, "gait": gait,
                "forced_write": snap_now, "grounded": true,
                // Recorder spellings (americasm-diagschema). The right foot is modelled as
                // never planted so only the left foot's native contact spans are judged.
                "left_foot_pos": lf, "right_foot_pos": rf,
                "left_contact": contact, "right_contact": false,
                "anim_phase": phase,
            }),
        );
        if !correction.is_null() {
            rec.as_object_mut()
                .unwrap()
                .insert("correction".into(), correction);
        }
        b.emit("locomotion", "sync.remote.body", rr + 1200, f, rec);
        prev_body = body;
        let _ = hard_snaps;

        // Vehicle 17, owned by B, observed by A.
        if t >= 8.0 {
            let vt = t - 8.0;
            let vpos = [20.0 + 12.0 * vt, -5.0, 30.2];
            let mut vbody = vpos;
            if bad && (1.0..1.6).contains(&vt) {
                vbody[0] -= 1.9;
            }
            let ve = json!({"entity": "vehicle:17", "entity_type": "vehicle", "net_id": 17, "owner_id": 3, "routing_bucket": 0, "model_hash": "0xb779a091", "generation": 1, "ownership_epoch": 1, "sequence": f});
            b.emit(
                "timeline",
                "sync.local.publish",
                tu,
                f,
                merge(ve.clone(), json!({"pos": vpos})),
            );
            srv.emit(
                "timeline",
                "sync.server.accept",
                tu + 20_000,
                f,
                merge(ve.clone(), json!({"pos": vpos})),
            );
            a.emit("vehicles", "vehicle.body", tu + 50_000, f, merge(ve.clone(), json!({
                "target_pos": vpos, "body_pos": vbody, "target_speed_mps": 12.0, "body_speed_mps": 12.0, "throttle": 0.7, "steer": 0.0, "gear": 3, "rpm": 0.6,
                "engine_health": 1000.0, "body_health": 1000.0,
            })));
            if f % 15 == 0 {
                let phys = if bad && (2.0..3.0).contains(&vt) {
                    1
                } else {
                    0
                };
                a.emit(
                    "entities",
                    "seat.state",
                    tu + 50_000,
                    f,
                    merge(
                        ve.clone(),
                        json!({"occupant": 3, "protocol_seat": 0, "physical_seat": phys}),
                    ),
                );
            }
        }
        if f == (8.0 / dt) as u64 {
            a.emit("entities", "entity.spawned", tu + 50_000, f, json!({"entity": "vehicle:17", "entity_type": "vehicle", "net_id": 17, "generation": 1, "instance": 1, "reason": "remote_vehicle"}));
            if bad {
                a.emit("entities", "entity.spawned", tu + 90_000, f, json!({"entity": "vehicle:17", "entity_type": "vehicle", "net_id": 17, "generation": 1, "instance": 2, "reason": "late_snapshot"}));
            }
        }

        // Once per second: perf, net, clock.
        if f % 30 == 0 {
            for (w, base_ms, ram) in [(&mut a, 15.5, 9100.0), (&mut b, 16.8, 10400.0)] {
                let hitch = if bad && w.tag == "client-B" && (5.0..6.0).contains(&t) {
                    38.0
                } else {
                    0.0
                };
                let fm = base_ms + rng.noise(1.5) + hitch;
                w.emit("perf", "frame.stats", tu, f, json!({"fps": 1000.0 / fm, "frame_ms": fm, "ram_mb": ram + t * 12.0, "vram_mb": 5200.0 + t * 4.0}));
                w.emit("transport", "net.stats", tu, f, json!({"channel": "all", "tx_bytes_per_s": 9000.0 + rng.noise(800.0), "rx_bytes_per_s": 14000.0 + rng.noise(1500.0), "rtt_ms": 48.0, "loss": 0.0}));
                let mono = tu + w.mono_offset_us;
                w.emit("clock-sync", "clock", tu, f, json!({"server_time_ms_est": (tu as f64 + rng.noise(1500.0)) / 1000.0, "rtt_ms": 48.0, "uncertainty_ms": 2.0, "mono_check": mono}));
            }
            srv.emit(
                "clock-sync",
                "clock",
                tu,
                f,
                json!({"server_time_ms": tu as f64 / 1000.0, "rtt_ms": 0}),
            );
            srv.emit(
                "perf",
                "frame.stats",
                tu,
                f,
                json!({"frame_ms": 2.1 + rng.noise(0.3), "ram_mb": 310.0}),
            );
        }
    }

    // Vault action on the observer.
    let ae = |id: u32| merge(ent(2), json!({"action_id": id, "action": "vault"}));
    a.emit(
        "actions",
        "action.detected",
        6_950_000,
        208,
        merge(ae(1), json!({"pos": path(6.95).0})),
    );
    a.emit("actions", "action.published", 6_951_000, 208, ae(1));
    b.emit("actions", "action.received", 7_000_000, 210, ae(1));
    b.emit(
        "actions",
        "action.requested",
        7_001_000,
        210,
        merge(ae(1), json!({"motion_request": "TaskClimb"})),
    );
    b.emit(
        "actions",
        "action.accepted",
        7_002_000,
        210,
        merge(ae(1), json!({"native_result": "ok"})),
    );
    b.emit("actions", "action.started", 7_040_000, 211, ae(1));
    let landing = path(7.9).0;
    let actual = if bad {
        [landing[0], landing[1], 30.0]
    } else {
        landing
    };
    b.emit(
        "actions",
        "action.completed",
        7_900_000,
        237,
        merge(
            ae(1),
            json!({"expected_landing": landing, "actual_landing": actual}),
        ),
    );
    b.emit(
        "actions",
        "action.received",
        2_000_000,
        60,
        merge(ent(2), json!({"action_id": 2, "action": "jump"})),
    );
    b.emit(
        "actions",
        "action.completed",
        2_600_000,
        78,
        merge(
            ent(2),
            json!({"action_id": 2, "action": "jump", "vertical_mismatch_m": 0.03}),
        ),
    );

    if bad {
        b.emit("scripts", "script.error", 5_400_000, 162, json!({"resource": "race-hud", "message": "client.lua:88: attempt to index a nil value (field 'checkpoint')", "kind": "lua"}));
        b.emit(
            "perf",
            "frame.hitch",
            5_300_000,
            159,
            json!({"thread": "main", "frame_ms": 61.0}),
        );
    }

    // Screenshots at markers.
    for (w, tag) in [(&mut a, "A"), (&mut b, "B")] {
        let cap = w.dir.join("captures");
        fs::create_dir_all(&cap)?;
        for (i, (t, marker)) in [
            (4.0, "pivot_180"),
            (5.4, "incident"),
            (7.2, "vault_attempt"),
        ]
        .iter()
        .enumerate()
        {
            let name = format!("{tag}-{i:02}-{marker}.png");
            let hue = if tag == "A" {
                [60, 110, 170]
            } else {
                [170, 90, 60]
            };
            fs::write(cap.join(&name), tiny_png(320, 180, hue, i as u32))?;
            w.emit(
                "captures",
                "capture",
                (t * 1e6) as i64,
                (t * 30.0) as u64,
                json!({"file": format!("captures/{name}"), "marker": marker}),
            );
        }
    }

    a.emit("run", "finish", (seconds * 1e6) as i64, frames, json!({}));
    b.emit("run", "finish", (seconds * 1e6) as i64, frames, json!({}));
    srv.emit("run", "finish", (seconds * 1e6) as i64, frames, json!({}));
    let client_extra = json!({"client_version": "synthetic", "git_sha": if bad { "synthbad" } else { "synthgood" }, "build_profile": "diag"});
    a.finish("client", client_extra.clone())?;
    b.finish("client", client_extra)?;
    srv.finish("server", json!({"tick_rate": 30}))?;
    Ok(())
}

/// Minimal PNG writer (RGB, zlib via flate2) for synthetic screenshots.
fn tiny_png(w: u32, h: u32, rgb: [u8; 3], variant: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity(((w * 3 + 1) * h) as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let sky = y < h / 2;
            let figure =
                (x as i32 - (100 + variant as i32 * 50)).abs() < 8 && (60..140).contains(&y);
            let px = if figure {
                [240, 240, 240]
            } else if sky {
                [
                    rgb[0] / 2 + (y as u8 / 2),
                    rgb[1] / 2 + (y as u8 / 2),
                    rgb[2],
                ]
            } else {
                [rgb[0] / 3 + 30, rgb[1] / 3 + 40, rgb[2] / 3 + 10]
            };
            raw.extend_from_slice(&px);
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&raw).unwrap();
    let data = z.finish().unwrap();
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |ty: &[u8], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let mut c = ty.to_vec();
        c.extend_from_slice(body);
        out.extend_from_slice(&c);
        out.extend_from_slice(&crc32(&c).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &data);
    chunk(b"IEND", &[]);
    out
}

fn crc32(d: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for b in d {
        c ^= *b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

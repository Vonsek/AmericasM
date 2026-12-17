//! Client probes for the diagnostics run recorder (`americasm-diagrun`, see `docs/DIAG_RUNS.md`).
//!
//! Every function here returns at once unless the game started with `AMERICASM_DIAG` set; the
//! probes only read state, they never change what the client does. Streams written by the client:
//!
//! - `log`: every `americasm.log` line (category as `ev`, full untruncated detail).
//! - `net`: connection events, received events and packets (counts per sample; each one at full).
//! - `sync`: life events (teleports, respawns, deaths, damage), world sync events, the pose we
//!   send (each one at full), per-sample local/remote/vehicle state and smoothness counters.
//! - `script`: script errors (all of them, unthrottled), watchdog stops, prints, events in/out with
//!   sizes, NUI callbacks, per-resource tick time and memory.
//! - `nui`: page JavaScript errors, focus and mounted frames.
//! - `perf`: frame and tick times per sample (p50/p95/p99/max), hitches, RAM and VRAM.
//! - `frame`: every frame time at full.
//! - `crash`: crash/stall reports as they are written.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use americasm_diagrun as dr;

pub use americasm_diagrun::{emit, emit_error, emit_full, enabled, full};

/// Starts recording if `AMERICASM_DIAG` asks for it. `log_dir` is the folder of
/// `americasm.log` (bundles default to `<log_dir>\diag-runs`).
pub fn init(log_dir: Option<&Path>, data_mp_dir: Option<&Path>) {
    let settings = dr::Settings::from_env();
    if settings.level == dr::Level::Off {
        return;
    }
    let crash_logs: Vec<PathBuf> = [log_dir, data_mp_dir]
        .into_iter()
        .flatten()
        .map(|d| d.join(crate::crash::CRASH_LOG_FILENAME))
        .collect();
    let exe = std::env::current_exe().ok();
    let started = dr::init_with(settings, "client", log_dir, |m| {
        m.str("client_version", crate::diag_log::CLIENT_VERSION)
            .str("git_sha", crate::diag_log::BUILD_GIT_SHA)
            .str("build_profile", crate::diag_log::BUILD_PROFILE)
            .uint("protocol", u64::from(americasm_proto::PROTOCOL_VERSION))
            .opt_str("exe", exe.as_ref().map(|p| p.to_string_lossy()).as_deref())
            .opt_str("log_dir", log_dir.map(|p| p.to_string_lossy()).as_deref())
            .opt_str(
                "data_mp_dir",
                data_mp_dir.map(|p| p.to_string_lossy()).as_deref(),
            )
            .strs(
                "crash_logs",
                crash_logs.iter().map(|p| p.to_str().unwrap_or_default()),
            );
    });
    if let Some(dir) = started {
        if let Ok(mut w) = CRASH_WATCH.lock() {
            *w = crash_logs
                .into_iter()
                .map(|p| {
                    let len = std::fs::metadata(&p).map_or(0, |m| m.len());
                    (p, len)
                })
                .collect();
        }
        crate::diag_log::log(
            "diag_run",
            &format!(
                "recording to {} (level={})",
                dir.display(),
                dr::level().as_str()
            ),
        );
    }
}

/// Mirrors one `americasm.log` line (called by [`crate::diag_log::log`]).
pub fn mirror_log(category: &str, detail: &str) {
    if !dr::enabled() {
        return;
    }
    dr::emit("log", category, |r| {
        r.str("msg", &crate::diag_log::redact_diagnostics_text(detail));
    });
}

// ---------------------------------------------------------------------------------------------
// Frame and tick timing
// ---------------------------------------------------------------------------------------------

/// Samples kept per interval (a 1 s interval at 240 FPS fits).
const MAX_TIMES: usize = 4096;
/// A frame or tick longer than this is a hitch, recorded on its own line.
pub const HITCH_MS: f64 = 50.0;

#[derive(Default)]
struct Times {
    v: Vec<f32>,
    max: f32,
    n: u64,
    sum: f64,
    hitches: u32,
}

impl Times {
    fn push(&mut self, ms: f32) {
        self.n += 1;
        self.sum += f64::from(ms);
        self.max = self.max.max(ms);
        if f64::from(ms) >= HITCH_MS {
            self.hitches += 1;
        }
        if self.v.len() < MAX_TIMES {
            self.v.push(ms);
        }
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

fn pct(sorted: &[f32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    f64::from(sorted[i.min(sorted.len() - 1)])
}

fn put_times(r: &mut dr::Rec, key: &str, mut t: Times) {
    t.v.sort_by(f32::total_cmp);
    r.obj(key, |o| {
        o.uint("n", t.n)
            .num("avg_ms", if t.n > 0 { t.sum / t.n as f64 } else { 0.0 })
            .num("p50_ms", pct(&t.v, 0.5))
            .num("p95_ms", pct(&t.v, 0.95))
            .num("p99_ms", pct(&t.v, 0.99))
            .num("max_ms", f64::from(t.max))
            .uint("hitches", u64::from(t.hitches));
    });
}

struct Timing {
    present: Times,
    last_present: Option<Instant>,
    tick_gap: Times,
    tick_cost: Times,
    last_tick: Option<Instant>,
}

static TIMING: Mutex<Timing> = Mutex::new(Timing {
    present: Times {
        v: Vec::new(),
        max: 0.0,
        n: 0,
        sum: 0.0,
        hitches: 0,
    },
    last_present: None,
    tick_gap: Times {
        v: Vec::new(),
        max: 0.0,
        n: 0,
        sum: 0.0,
        hitches: 0,
    },
    tick_cost: Times {
        v: Vec::new(),
        max: 0.0,
        n: 0,
        sum: 0.0,
        hitches: 0,
    },
    last_tick: None,
});

/// The render thread entered `Present` (one game frame).
#[inline]
pub fn note_present(entered: Instant) {
    if !dr::enabled() {
        return;
    }
    let ms = {
        let Ok(mut t) = TIMING.try_lock() else {
            return;
        };
        let ms = t
            .last_present
            .map(|last| entered.saturating_duration_since(last).as_secs_f32() * 1000.0);
        t.last_present = Some(entered);
        if let Some(ms) = ms {
            t.present.push(ms);
        }
        ms
    };
    if let Some(ms) = ms {
        dr::emit_full("frames", "frame.present", |r| {
            r.num("frame_ms", f64::from(ms));
        });
        if f64::from(ms) >= HITCH_MS {
            dr::emit("perf", "frame.hitch", |r| {
                r.str("thread", "render").num("frame_ms", f64::from(ms));
            });
        }
    }
}

/// One main-thread script tick ran (`entered`, and what our own hook cost).
#[inline]
pub fn note_tick(entered: Instant, cost: Duration) {
    if !dr::enabled() {
        return;
    }
    let gap = {
        let Ok(mut t) = TIMING.try_lock() else {
            return;
        };
        let gap = t
            .last_tick
            .map(|last| entered.saturating_duration_since(last).as_secs_f32() * 1000.0);
        t.last_tick = Some(entered);
        if let Some(g) = gap {
            t.tick_gap.push(g);
        }
        t.tick_cost.push(cost.as_secs_f32() * 1000.0);
        gap
    };
    let cost_ms = cost.as_secs_f64() * 1000.0;
    dr::emit_full("frames", "frame.tick", |r| {
        r.num("gap_ms", gap.map_or(0.0, f64::from))
            .num("cost_ms", cost_ms);
    });
    if gap.is_some_and(|g| f64::from(g) >= HITCH_MS) || cost_ms >= 16.0 {
        dr::emit("perf", "frame.hitch", |r| {
            r.str("thread", "main")
                .num("frame_ms", gap.map_or(0.0, f64::from))
                .num("our_cost_ms", cost_ms);
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Net, sync and script counters between samples
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Counters {
    /// `(kind, name)` → (count, bytes).
    net_in: BTreeMap<(String, String), (u64, u64)>,
    script_in: BTreeMap<String, (u64, u64)>,
    script_out: BTreeMap<String, (u64, u64)>,
    local_sends: u64,
    script_errors: u64,
}

static COUNTERS: Mutex<Counters> = Mutex::new(Counters {
    net_in: BTreeMap::new(),
    script_in: BTreeMap::new(),
    script_out: BTreeMap::new(),
    local_sends: 0,
    script_errors: 0,
});

fn count(map: &mut BTreeMap<String, (u64, u64)>, name: &str, bytes: usize) {
    let e = map.entry(name.to_owned()).or_default();
    e.0 += 1;
    e.1 += bytes as u64;
}

/// Client events returned by one transport poll.
pub fn net_events(events: &[americasm_proto::ClientEvent]) {
    use americasm_proto::ClientEvent as E;
    if !dr::enabled() || events.is_empty() {
        return;
    }
    let mut c = COUNTERS.lock().ok();
    for ev in events {
        match ev {
            E::NetEvent {
                sender_id,
                name,
                payload,
            } => {
                if let Some(c) = c.as_mut() {
                    let e = c
                        .net_in
                        .entry(("NetEvent".into(), name.clone()))
                        .or_default();
                    e.0 += 1;
                    e.1 += payload.len() as u64;
                }
                dr::emit_full("transport", "net.event_in", |r| {
                    r.uint("from", u64::from(sender_id.raw()))
                        .str("name", name)
                        .uint("bytes", payload.len() as u64);
                });
            }
            E::SnapshotReceived { server_tick, count } => {
                if let Some(c) = c.as_mut() {
                    let e = c
                        .net_in
                        .entry(("Snapshot".into(), String::new()))
                        .or_default();
                    e.0 += 1;
                    e.1 += *count as u64;
                }
                dr::emit_full("transport", "net.snapshot", |r| {
                    r.uint("server_tick", u64::from(*server_tick))
                        .uint("count", *count as u64);
                });
            }
            E::Chat {
                sender_id, message, ..
            } => {
                dr::emit("transport", "net.chat", |r| {
                    r.uint("from", u64::from(sender_id.raw()))
                        .uint("chars", message.chars().count() as u64);
                });
            }
            other => {
                // Connected, Disconnected, joins, leaves, model changes: rare, always recorded.
                let name = format!("net.{}", dr::variant_name(other));
                dr::emit("transport", &name, |r| {
                    r.debug("detail", other);
                });
            }
        }
    }
}

/// Life events from one poll (teleports, respawns, deaths, damage, script spawns).
pub fn life_events(events: &[americasm_proto::client::LifeEvent]) {
    if !dr::enabled() {
        return;
    }
    for ev in events {
        let name = format!("life.{}", dr::variant_name(ev));
        dr::emit("entities", &name, |r| {
            r.debug("detail", ev);
        });
    }
}

/// One world sync event (ownership, doors, anims, explosions, character results, ...).
pub fn world_event(ev: &americasm_proto::client::WorldSyncEvent) {
    if !dr::enabled() {
        return;
    }
    let name = format!("world_{}", dr::variant_name(ev));
    dr::emit("sync", &name, |r| {
        r.debug("detail", ev);
    });
}

static LAST_SENT: Mutex<Option<(Instant, americasm_proto::PlayerState)>> = Mutex::new(None);

/// The local pose that went to the server.
pub fn local_state_sent(state: &americasm_proto::PlayerState) {
    if !dr::enabled() {
        return;
    }
    if let Ok(mut c) = COUNTERS.lock() {
        c.local_sends += 1;
    }
    if let Ok(mut l) = LAST_SENT.lock() {
        *l = Some((Instant::now(), state.clone()));
    }
    dr::emit_full("transport", "net.local_tx", |r| {
        put_player_state(r, state);
    });
}

/// The local vehicle state that went to the server.
pub fn local_vehicle_sent(state: &americasm_proto::VehicleState, tick_ms: u32) {
    dr::emit_full("transport", "net.local_veh_tx", |r| {
        r.uint("tick_ms", u64::from(tick_ms));
        put_vehicle_state(r, state);
    });
}

pub(crate) fn put_player_state(r: &mut dr::Rec, s: &americasm_proto::PlayerState) {
    r.uint("id", u64::from(s.player_id.raw()))
        .uint("seq", u64::from(s.seq))
        .uint("tick_ms", u64::from(s.tick_ms))
        .v3("pos", s.pos)
        .num("hdg", f64::from(s.heading))
        .v3("vel", s.vel)
        .num(
            "speed",
            f64::from((s.vel[0] * s.vel[0] + s.vel[1] * s.vel[1] + s.vel[2] * s.vel[2]).sqrt()),
        )
        .str("model", &format!("{:#x}", s.ped_model))
        .str("weapon", &format!("{:#x}", s.weapon_hash))
        .str("flags", &format!("{:#x}", s.flags))
        .int("seat", i64::from(s.seat_idx));
    if s.seat_idx >= 0 {
        r.debug("veh", &s.veh_net_id)
            .str("veh_model", &format!("{:#x}", s.veh_model))
            .v3("veh_pos", s.veh_pos)
            .num("veh_hdg", f64::from(s.veh_heading));
    }
}

pub(crate) fn put_vehicle_state(r: &mut dr::Rec, v: &americasm_proto::VehicleState) {
    let speed = (v.vel[0] * v.vel[0] + v.vel[1] * v.vel[1] + v.vel[2] * v.vel[2]).sqrt();
    r.debug("net_id", &v.net_id)
        .uint("owner", u64::from(v.owner.raw()))
        .str("model", &format!("{:#x}", v.model))
        .v3("pos", v.pos)
        .raw(
            "rot",
            &format!(
                "[{},{},{},{}]",
                fmt_f(v.rot_quat[0]),
                fmt_f(v.rot_quat[1]),
                fmt_f(v.rot_quat[2]),
                fmt_f(v.rot_quat[3])
            ),
        )
        .v3("vel", v.vel)
        .num("speed", f64::from(speed))
        .v3("ang_vel", v.ang_vel)
        .num("steer", f64::from(v.steer_angle))
        .str("flags", &format!("{:#x}", v.flags))
        .debug("seats", &v.seat_occupants)
        .debug("inputs", &v.inputs);
}

fn fmt_f(v: f32) -> String {
    let mut s = String::new();
    americasm_diagrun::json::push_f64(&mut s, f64::from(v));
    s
}

// ---------------------------------------------------------------------------------------------
// Scripts and NUI
// ---------------------------------------------------------------------------------------------

/// A script error or watchdog stop (every one, before the console's repeat filter).
pub fn script_error(err: &americasm_scripting::ScriptError, quarantined: &[String]) {
    use americasm_scripting::ScriptError as E;
    if !dr::enabled() {
        return;
    }
    if let Ok(mut c) = COUNTERS.lock() {
        c.script_errors += 1;
    }
    let resource = match err {
        E::Runtime { resource, .. }
        | E::WatchdogTimeout { resource, .. }
        | E::ExportNotFound { resource, .. } => resource.as_str(),
        E::ResourceNotLoaded(r) => r.as_str(),
        _ => "",
    };
    dr::emit_error("scripts", "script.error", |r| {
        r.str("resource", resource)
            .str("message", &err.to_string())
            .str("kind", &dr::variant_name(err))
            .debug("detail", err)
            .strs("quarantined", quarantined.iter().map(String::as_str));
    });
}

/// A `print` or log line from a script.
pub fn script_print(resource: &str, text: &str) {
    dr::emit("scripts", "script.print", |r| {
        r.str("resource", resource).str("message", text);
    });
}

/// A server event delivered to client scripts.
pub fn script_event_in(sender: u16, name: &str, bytes: usize) {
    if !dr::enabled() {
        return;
    }
    if let Ok(mut c) = COUNTERS.lock() {
        count(&mut c.script_in, name, bytes);
    }
    dr::emit_full("scripts", "script.event_in", |r| {
        r.uint("from", u64::from(sender))
            .str("name", name)
            .uint("bytes", bytes as u64);
    });
}

/// A client-local event fired at every client resource.
pub fn script_event_local(name: &str) {
    dr::emit_full("scripts", "script.event_local", |r| {
        r.str("name", name);
    });
}

/// An event a client script sent to the server.
pub fn script_event_out(name: &str, bytes: usize) {
    if !dr::enabled() {
        return;
    }
    if let Ok(mut c) = COUNTERS.lock() {
        count(&mut c.script_out, name, bytes);
    }
    dr::emit_full("scripts", "script.event_out", |r| {
        r.str("name", name).uint("bytes", bytes as u64);
    });
}

/// A JS → Lua NUI callback.
pub fn nui_callback(resource: &str, callback: &str, bytes: usize) {
    dr::emit_full("nui", "nui.callback", |r| {
        r.str("resource", resource)
            .str("callback", callback)
            .uint("bytes", bytes as u64);
    });
}

/// NUI callback name the diagnostics page script (`americasm_nui::DIAG_INIT_SCRIPT`) reports
/// JavaScript errors on. Never reaches Lua.
pub const NUI_DIAG_CALLBACK: &str = americasm_nui::DIAG_JS_CALLBACK;

/// A JavaScript error, rejection or `console.error` reported by a page.
pub fn nui_js_error(resource: &str, payload_json: &str) {
    dr::emit_error("nui", "nui.js_error", |r| {
        r.str("resource", resource).raw("detail", payload_json);
    });
}

// ---------------------------------------------------------------------------------------------
// Per-sample snapshots (called by the runtime's sampler)
// ---------------------------------------------------------------------------------------------

/// Writes the counters gathered since the last sample and resets them.
pub fn flush_counters(r: &mut dr::Rec) {
    let c = COUNTERS
        .lock()
        .map(|mut c| std::mem::take(&mut *c))
        .unwrap_or_default();
    r.uint("local_sends", c.local_sends)
        .uint("script_errors", c.script_errors);
    r.objs("net_in", c.net_in.iter(), |o, ((kind, name), (n, b))| {
        o.str("kind", kind)
            .str("name", name)
            .uint("n", *n)
            .uint("bytes", *b);
    });
    r.objs("script_in", c.script_in.iter(), |o, (name, (n, b))| {
        o.str("name", name).uint("n", *n).uint("bytes", *b);
    });
    r.objs("script_out", c.script_out.iter(), |o, (name, (n, b))| {
        o.str("name", name).uint("n", *n).uint("bytes", *b);
    });
}

/// The last pose sent and how old it is.
pub fn last_sent(r: &mut dr::Rec) {
    if let Ok(l) = LAST_SENT.lock()
        && let Some((at, s)) = l.as_ref()
    {
        r.obj("last_tx", |o| {
            o.uint("age_ms", at.elapsed().as_millis() as u64);
            put_player_state(o, s);
        });
    }
}

/// Frame and tick times since the last sample, plus memory.
pub fn sample_perf(fps: u32) {
    if !dr::enabled() {
        return;
    }
    let (present, gap, cost) = match TIMING.lock() {
        Ok(mut t) => (t.present.take(), t.tick_gap.take(), t.tick_cost.take()),
        Err(_) => return,
    };
    let frame_ms = if present.n > 0 {
        present.sum / present.n as f64
    } else {
        0.0
    };
    dr::emit("perf", "frame.stats", |r| {
        r.uint("fps", u64::from(fps)).num("frame_ms", frame_ms);
        put_times(r, "render_frame", present);
        put_times(r, "main_tick_gap", gap);
        put_times(r, "our_tick_cost", cost);
        mem::put(r);
    });
    watch_crash_logs();
}

static CRASH_WATCH: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());

/// Attaches `asi-crash.log` whenever it grows (stall snapshots and reports written while the
/// game keeps running); a crash that ends the process is picked up by the analyser instead.
fn watch_crash_logs() {
    let Ok(mut w) = CRASH_WATCH.lock() else {
        return;
    };
    for (path, seen) in w.iter_mut() {
        let len = std::fs::metadata(&*path).map_or(0, |m| m.len());
        if len > *seen {
            let grew = len - *seen;
            *seen = len;
            dr::emit_error("crashes", "crash.log_grew", |r| {
                r.str("path", &path.to_string_lossy())
                    .uint("bytes_added", grew);
            });
            let name = format!("asi-crash-{}.log", dr::unix_ms());
            dr::attach_file(path, Some(&name));
        }
    }
}

mod mem {
    use americasm_diagrun::Rec;

    #[cfg(windows)]
    pub fn put(r: &mut Rec) {
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        const MIB: f64 = 1024.0 * 1024.0;
        // SAFETY: plain Win32 queries into zeroed, correctly sized out structs.
        unsafe {
            let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut pmc).cast(), pmc.cb) != 0 {
                r.num("ram_mb", pmc.PrivateUsage as f64 / MIB);
                r.obj("ram", |o| {
                    o.num("working_set_mib", pmc.WorkingSetSize as f64 / MIB)
                        .num("private_mib", pmc.PrivateUsage as f64 / MIB)
                        .num("peak_working_set_mib", pmc.PeakWorkingSetSize as f64 / MIB)
                        .uint("page_faults", u64::from(pmc.PageFaultCount));
                });
            }
            let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
            ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut ms) != 0 {
                r.obj("system", |o| {
                    o.uint("mem_load_pct", u64::from(ms.dwMemoryLoad))
                        .num("avail_phys_mib", ms.ullAvailPhys as f64 / MIB)
                        .num("total_phys_mib", ms.ullTotalPhys as f64 / MIB)
                        .num("avail_pagefile_mib", ms.ullAvailPageFile as f64 / MIB);
                });
            }
        }
        vram(r);
    }

    #[cfg(windows)]
    fn vram(r: &mut Rec) {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
            DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
            IDXGIFactory4,
        };
        use windows::core::Interface;
        const MIB: f64 = 1024.0 * 1024.0;
        // One factory for the whole run; DXGI calls are free-threaded.
        static FACTORY: std::sync::OnceLock<Option<SendFactory>> = std::sync::OnceLock::new();
        struct SendFactory(IDXGIFactory4);
        // SAFETY: DXGI factories are free-threaded COM objects.
        unsafe impl Send for SendFactory {}
        unsafe impl Sync for SendFactory {}
        // SAFETY: plain DXGI factory creation.
        let factory = FACTORY
            .get_or_init(|| unsafe { CreateDXGIFactory1::<IDXGIFactory4>().ok().map(SendFactory) });
        let Some(SendFactory(factory)) = factory else {
            return;
        };
        let mut gpus = Vec::new();
        for i in 0..4u32 {
            // SAFETY: enumerating adapters of a live factory.
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
                break;
            };
            let Ok(a3) = adapter.cast::<IDXGIAdapter3>() else {
                continue;
            };
            let mut local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let mut nonlocal = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: out-params are valid; the query reports this process's own usage.
            let ok = unsafe {
                a3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut local)
                    .is_ok()
                    && a3
                        .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nonlocal)
                        .is_ok()
            };
            // SAFETY: plain descriptor read.
            let name = unsafe { adapter.GetDesc1() }
                .map(|d| {
                    let end = d
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..end])
                })
                .unwrap_or_default();
            if ok && (local.Budget > 0 || local.CurrentUsage > 0) {
                gpus.push((name, local, nonlocal));
            }
        }
        let used: u64 = gpus.iter().map(|(_, l, _)| l.CurrentUsage).sum();
        r.num("vram_mb", used as f64 / MIB);
        r.objs("vram", gpus.iter(), |o, (name, l, nl)| {
            o.str("gpu", name)
                .num("used_mib", l.CurrentUsage as f64 / MIB)
                .num("budget_mib", l.Budget as f64 / MIB)
                .num(
                    "pct_of_budget",
                    if l.Budget > 0 {
                        l.CurrentUsage as f64 * 100.0 / l.Budget as f64
                    } else {
                        0.0
                    },
                )
                .num("shared_used_mib", nl.CurrentUsage as f64 / MIB);
        });
    }

    #[cfg(not(windows))]
    pub fn put(_r: &mut Rec) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_are_silent_when_off() {
        // Recording is off in tests (no AMERICASM_DIAG): nothing may run or panic.
        note_present(Instant::now());
        note_tick(Instant::now(), Duration::from_millis(1));
        script_print("r", "x");
        local_state_sent(&americasm_proto::PlayerState::default());
        sample_perf(60);
        assert!(!enabled());
    }

    #[test]
    fn player_state_fields() {
        let mut r = americasm_diagrun::json::Rec::detached();
        let mut s = americasm_proto::PlayerState::default();
        s.pos = [1.0, 2.0, 3.0];
        s.vel = [3.0, 4.0, 0.0];
        put_player_state(&mut r, &s);
        let j = r.into_object();
        assert!(j.contains("\"pos\":[1,2,3]"), "{j}");
        assert!(j.contains("\"speed\":5"), "{j}");
    }
}

/// `AMERICASM_DIAG_HUD=all`: the netgraph strip is forced on as well.
pub fn hud_all() -> bool {
    dr::COMPILED && dr::enabled() && dr::hud_level() >= 2
}

static HUD_TEXT: Mutex<Option<(Instant, String)>> = Mutex::new(None);

/// The diagnostics HUD strip text (`AMERICASM_DIAG_HUD=1`), refreshed twice a second so the
/// overlay does not redraw every frame. `None` when recording or the HUD is off.
pub fn hud_text() -> Option<String> {
    if !dr::COMPILED || !dr::enabled() || dr::hud_level() == 0 {
        return None;
    }
    let now = Instant::now();
    let mut g = HUD_TEXT.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, text)) = g.as_ref()
        && now.duration_since(*at) < Duration::from_millis(500)
    {
        return Some(text.clone());
    }
    let text = dr::hud_line()?;
    *g = Some((now, text.clone()));
    Some(text)
}

/// `diagmark [note]` console command: a marker the analyser shows on the timeline ("here it
/// broke"). Returns the console reply.
pub fn mark(note: &str) -> String {
    if !dr::COMPILED {
        return "DIAGMARK: this build has no diagnostics recorder".into();
    }
    if !dr::enabled() {
        return "DIAGMARK: recording is off (AMERICASM_DIAG=0)".into();
    }
    let note: String = note.chars().take(200).collect();
    // `diagmark scenario_start` / `scenario_end` frame the window the analyser checks.
    let name = match note.as_str() {
        "scenario_start" | "scenario_end" => note.as_str(),
        _ => "console",
    };
    dr::sync::marker(name, |r| {
        r.str("note", &note);
    });
    format!("DIAGMARK: marked \"{note}\"")
}

//! Deterministic synthetic load and performance regression harness for AmericasM V3.
//!
//! Exercises LMP3 delta quantization, spatial AOI packet fan-out serialization, and
//! client-side packet decode + apply across `64`, `128`, and `256` simulated clients.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_proto::{
    EntityDelta, EntityDeltaFrame, EntitySnapshot, Lmp3Capabilities, UNCOMPRESSED_ENTITY_WIRE_SIZE,
    negotiate_capabilities,
};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "americasm-bench",
    about = "Synthetic load & performance regression harness for AmericasM V3 LMP3 wire protocol"
)]
struct Cli {
    /// Run a single client count (e.g. 64, 128, or 256). Omit to run the full 64/128/256 suite.
    #[arg(long)]
    clients: Option<usize>,

    /// Number of simulated server ticks per scenario.
    #[arg(long, default_value_t = 100)]
    ticks: u32,

    /// Simulated server tick rate (Hz) used to compute bytes/sec/client.
    #[arg(long, default_value_t = 30)]
    tick_rate_hz: u32,

    /// Spatial Area-of-Interest (AOI) radius in meters for per-client fan-out.
    #[arg(long, default_value_t = 160.0)]
    aoi_radius_m: f32,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,

    /// Write qualification.py-compatible run artifacts into this directory.
    #[arg(long)]
    run_dir: Option<PathBuf>,
}

fn json_f64_non_negative(value: f64) -> String {
    if value.is_finite() && value >= 0.0 {
        let normalized = if value == 0.0 { 0.0 } else { value };
        format!("{normalized:.3}")
    } else {
        "null".to_string()
    }
}

fn json_f64_signed(value: f64) -> String {
    if value.is_finite() {
        let normalized = if value == 0.0 { 0.0 } else { value };
        format!("{normalized:.2}")
    } else {
        "null".to_string()
    }
}

fn validate_aoi_radius(radius_m: f32) -> Result<f32, String> {
    if radius_m.is_finite() && radius_m >= 0.0 {
        Ok(radius_m)
    } else {
        Err(format!(
            "invalid --aoi-radius-m value {radius_m}: expected finite number >= 0"
        ))
    }
}

fn format_rfc3339_utc_micros(total_us: u128) -> String {
    let total_secs = (total_us / 1_000_000) as i64;
    let micros = (total_us % 1_000_000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil_from_days (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}Z")
}

struct MonotonicClock {
    base_unix_us: u128,
    base_instant: Instant,
    last_us: u128,
}

impl MonotonicClock {
    fn now() -> Self {
        let base_unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        Self {
            base_unix_us,
            base_instant: Instant::now(),
            last_us: base_unix_us,
        }
    }

    fn next_us(&mut self) -> u128 {
        let elapsed_us = self.base_instant.elapsed().as_micros();
        let ts = self.base_unix_us.saturating_add(elapsed_us);
        let monotonic = ts.max(self.last_us.saturating_add(1));
        self.last_us = monotonic;
        monotonic
    }

    fn next_rfc3339(&mut self) -> String {
        format_rfc3339_utc_micros(self.next_us())
    }
}

#[derive(Clone, Debug)]
struct BenchMetrics {
    clients: usize,
    ticks: u32,
    tick_rate_hz: u32,
    avg_aoi_peers: f64,
    tick_p50_us: f64,
    tick_p95_us: f64,
    tick_p99_us: f64,
    tick_max_us: f64,
    decode_p50_us: f64,
    decode_p95_us: f64,
    decode_p99_us: f64,
    bytes_per_sec_per_client: f64,
    avg_bytes_per_tick_per_client: f64,
    compression_reduction_pct: f64,
    total_elapsed_ms: f64,
}

impl BenchMetrics {
    fn to_json_object(&self) -> String {
        format!(
            "{{\"clients\":{},\"ticks\":{},\"tick_rate_hz\":{},\"avg_aoi_peers\":{},\"tick_p50_us\":{},\"tick_p95_us\":{},\"tick_p99_us\":{},\"tick_max_us\":{},\"decode_p50_us\":{},\"decode_p95_us\":{},\"decode_p99_us\":{},\"bytes_per_sec_per_client\":{},\"avg_bytes_per_tick_per_client\":{},\"compression_reduction_pct\":{},\"total_elapsed_ms\":{}}}",
            self.clients,
            self.ticks,
            self.tick_rate_hz,
            json_f64_non_negative(self.avg_aoi_peers),
            json_f64_non_negative(self.tick_p50_us),
            json_f64_non_negative(self.tick_p95_us),
            json_f64_non_negative(self.tick_p99_us),
            json_f64_non_negative(self.tick_max_us),
            json_f64_non_negative(self.decode_p50_us),
            json_f64_non_negative(self.decode_p95_us),
            json_f64_non_negative(self.decode_p99_us),
            json_f64_non_negative(self.bytes_per_sec_per_client),
            json_f64_non_negative(self.avg_bytes_per_tick_per_client),
            json_f64_signed(self.compression_reduction_pct),
            json_f64_non_negative(self.total_elapsed_ms),
        )
    }

    fn to_stage_summary_json(&self, tick_deadline_misses: u64) -> String {
        format!(
            "{{\"players\":{},\"clients\":{},\"ticks\":{},\"tick_rate_hz\":{},\"avg_aoi_peers\":{},\"tick_p50_us\":{},\"tick_p95_us\":{},\"tick_p99_us\":{},\"tick_max_us\":{},\"decode_p50_us\":{},\"decode_p95_us\":{},\"decode_p99_us\":{},\"bytes_per_sec_per_client\":{},\"avg_bytes_per_tick_per_client\":{},\"compression_reduction_pct\":{},\"total_elapsed_ms\":{},\"tick_deadline_misses\":{}}}",
            self.clients,
            self.clients,
            self.ticks,
            self.tick_rate_hz,
            json_f64_non_negative(self.avg_aoi_peers),
            json_f64_non_negative(self.tick_p50_us),
            json_f64_non_negative(self.tick_p95_us),
            json_f64_non_negative(self.tick_p99_us),
            json_f64_non_negative(self.tick_max_us),
            json_f64_non_negative(self.decode_p50_us),
            json_f64_non_negative(self.decode_p95_us),
            json_f64_non_negative(self.decode_p99_us),
            json_f64_non_negative(self.bytes_per_sec_per_client),
            json_f64_non_negative(self.avg_bytes_per_tick_per_client),
            json_f64_signed(self.compression_reduction_pct),
            json_f64_non_negative(self.total_elapsed_ms),
            tick_deadline_misses,
        )
    }
}

#[derive(Clone, Debug)]
struct ResmonSnapshot {
    ts: String,
    tick_rate_hz: u32,
    tick_p99_us: f64,
    tick_deadline_misses: u64,
}

#[derive(Clone, Debug)]
struct StageRun {
    stage_name: String,
    metrics: BenchMetrics,
    start_ts: String,
    end_ts: String,
    stage_deadline_misses: u64,
    resmon_snapshots: Vec<ResmonSnapshot>,
}

fn axis_z_quat(yaw: f32) -> [f32; 4] {
    let half = yaw * 0.5;
    [0.0, 0.0, half.sin(), half.cos()]
}

fn init_entities(count: usize) -> Vec<EntitySnapshot> {
    let mut out = Vec::with_capacity(count);
    // Distribute entities deterministically across a 400m x 400m downtown grid so AOI
    // fan-out exercises realistic partial-visibility clustering.
    let cols = (count as f32).sqrt().ceil().max(1.0) as usize;
    let spacing = 22.0f32;
    for i in 0..count {
        let row = i / cols;
        let col = i % cols;
        let x = (col as f32 - (cols as f32) * 0.5) * spacing;
        let y = (row as f32 - (cols as f32) * 0.5) * spacing;
        let z = 12.0 + ((i % 7) as f32) * 0.5;
        let yaw = (i as f32) * 0.17;
        let speed = 4.5 + ((i % 5) as f32) * 1.1;
        out.push(EntitySnapshot {
            entity_id: (i as u32) + 1,
            pos: [x, y, z],
            quat: axis_z_quat(yaw),
            vel: [yaw.cos() * speed, yaw.sin() * speed, 0.0],
            flags: 0x04,
            owner_epoch: 1,
        });
    }
    out
}

fn step_entities(entities: &mut [EntitySnapshot], tick: u32, dt: f32) {
    let t = tick as f32 * dt;
    for (i, e) in entities.iter_mut().enumerate() {
        let phase = i as f32 * 0.31 + t * 0.8;
        let yaw = phase.sin() * std::f32::consts::PI;
        let speed = 4.5 + ((i % 5) as f32) * 1.1;
        let vx = yaw.cos() * speed;
        let vy = yaw.sin() * speed;
        let vz = (phase * 0.5).cos() * 0.15;

        e.pos[0] += vx * dt;
        e.pos[1] += vy * dt;
        e.pos[2] += vz * dt;
        e.vel = [vx, vy, vz];
        e.quat = axis_z_quat(yaw);
    }
}

fn percentile_us(sorted_us: &[f64], pct: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() - 1) * pct) / 100;
    sorted_us[idx]
}

/// Filters a sparse `EntityDeltaFrame` down to peers within `aoi_sq` of `current[viewer_idx]`,
/// mapping each delta by its 1-based `entity_id` rather than its dense slice position.
fn collect_aoi_deltas(
    current: &[EntitySnapshot],
    full_delta: &EntityDeltaFrame,
    viewer_idx: usize,
    aoi_sq: f32,
    out: &mut Vec<EntityDelta>,
) {
    let origin = current[viewer_idx].pos;
    out.clear();
    for delta in &full_delta.deltas {
        let Some(other_idx) = (delta.entity_id as usize).checked_sub(1) else {
            continue;
        };
        if other_idx == viewer_idx || other_idx >= current.len() {
            continue;
        }
        let p = current[other_idx].pos;
        let dx = p[0] - origin[0];
        let dy = p[1] - origin[1];
        let dz = p[2] - origin[2];
        if dx * dx + dy * dy + dz * dz <= aoi_sq {
            out.push(*delta);
        }
    }
}

fn rolling_p99(samples: &[f64]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    percentile_us(&sorted, 99)
}

fn run_scenario_with_artifacts(
    clients: usize,
    ticks: u32,
    tick_rate_hz: u32,
    aoi_radius_m: f32,
    clock: &mut MonotonicClock,
    cumulative_misses: &mut u64,
) -> StageRun {
    // Verify LMP3 capability negotiation once up front using only implemented capability bits.
    let caps = Lmp3Capabilities::IMPLEMENTED;
    let neg = negotiate_capabilities(caps, caps);
    assert!(neg.is_lmp3());
    assert_eq!(neg.active_caps, Lmp3Capabilities::IMPLEMENTED);

    let clients = clients.max(1);
    let ticks = ticks.max(1);
    let tick_rate_hz = tick_rate_hz.max(1);
    let dt = 1.0 / (tick_rate_hz as f32);
    let aoi_sq = aoi_radius_m * aoi_radius_m;
    let budget_us = 1_000_000.0 / f64::from(tick_rate_hz);

    let mut baseline = init_entities(clients);
    let mut current = baseline.clone();
    let mut client_reconstructed = baseline.clone();

    let mut tick_latencies_us = Vec::with_capacity(ticks as usize);
    let mut decode_latencies_us = Vec::with_capacity(ticks as usize);

    let mut total_fanout_bytes: u64 = 0;
    let mut total_uncompressed_bytes: u64 = 0;
    let mut total_aoi_peers: u64 = 0;
    let mut stage_deadline_misses: u64 = 0;
    let mut resmon_snapshots = Vec::new();

    let mut wire_buf = Vec::with_capacity(4096);
    let mut fanout_buf = Vec::with_capacity(4096);
    let mut aoi_deltas = Vec::with_capacity(clients);

    let start_ts = clock.next_rfc3339();
    let suite_start = Instant::now();
    let mut last_snap_at = suite_start;
    let mid_tick = if ticks >= 2 { Some(ticks / 2) } else { None };

    for tick in 1..=ticks {
        step_entities(&mut current, tick, dt);

        let tick_start = Instant::now();

        // 1. Server computes canonical LMP3 delta frame across all simulated entities.
        let full_delta = EntityDeltaFrame::diff(&baseline, &current, tick - 1, tick)
            .expect("synthetic delta diff failed");
        full_delta
            .encode_into(&mut wire_buf)
            .expect("delta encode failed");

        // 2. Spatial AOI fan-out serialization per client.
        for c_idx in 0..clients {
            collect_aoi_deltas(&current, &full_delta, c_idx, aoi_sq, &mut aoi_deltas);
            let peer_count = aoi_deltas.len();
            total_aoi_peers += peer_count as u64;
            total_uncompressed_bytes +=
                (10 + peer_count * UNCOMPRESSED_ENTITY_WIRE_SIZE) as u64;

            let client_frame = EntityDeltaFrame {
                tick,
                base_tick: tick - 1,
                deltas: aoi_deltas.clone(),
            };
            client_frame
                .encode_into(&mut fanout_buf)
                .expect("client fanout encode failed");
            total_fanout_bytes += fanout_buf.len() as u64;
        }

        let tick_us = tick_start.elapsed().as_secs_f64() * 1_000_000.0;
        if tick_us >= budget_us {
            *cumulative_misses += 1;
            stage_deadline_misses += 1;
        }
        tick_latencies_us.push(tick_us);

        if ticks >= 2
            && (Some(tick) == mid_tick
                || tick == ticks
                || last_snap_at.elapsed() >= Duration::from_secs(5))
        {
            resmon_snapshots.push(ResmonSnapshot {
                ts: clock.next_rfc3339(),
                tick_rate_hz,
                tick_p99_us: rolling_p99(&tick_latencies_us),
                tick_deadline_misses: *cumulative_misses,
            });
            last_snap_at = Instant::now();
        }

        // 3. Measure client-side packet decode + apply latency on the canonical delta frame.
        let decode_start = Instant::now();
        let decoded = EntityDeltaFrame::decode(&wire_buf).expect("delta decode failed");
        decoded.apply(&mut client_reconstructed);
        let decode_us = decode_start.elapsed().as_secs_f64() * 1_000_000.0;
        decode_latencies_us.push(decode_us);

        baseline.copy_from_slice(&current);
    }

    let total_elapsed_ms = suite_start.elapsed().as_secs_f64() * 1_000.0;
    let end_ts = clock.next_rfc3339();

    tick_latencies_us.sort_by(|a, b| a.total_cmp(b));
    decode_latencies_us.sort_by(|a, b| a.total_cmp(b));

    let denom_client_ticks = (clients as f64) * (ticks as f64);
    let avg_bytes_per_tick_per_client = (total_fanout_bytes as f64) / denom_client_ticks;
    let bytes_per_sec_per_client = avg_bytes_per_tick_per_client * f64::from(tick_rate_hz);
    let avg_aoi_peers = (total_aoi_peers as f64) / denom_client_ticks;
    let compression_reduction_pct = if total_uncompressed_bytes > 0 {
        (1.0 - (total_fanout_bytes as f64 / total_uncompressed_bytes as f64)) * 100.0
    } else {
        0.0
    };

    let metrics = BenchMetrics {
        clients,
        ticks,
        tick_rate_hz,
        avg_aoi_peers,
        tick_p50_us: percentile_us(&tick_latencies_us, 50),
        tick_p95_us: percentile_us(&tick_latencies_us, 95),
        tick_p99_us: percentile_us(&tick_latencies_us, 99),
        tick_max_us: *tick_latencies_us.last().unwrap_or(&0.0),
        decode_p50_us: percentile_us(&decode_latencies_us, 50),
        decode_p95_us: percentile_us(&decode_latencies_us, 95),
        decode_p99_us: percentile_us(&decode_latencies_us, 99),
        bytes_per_sec_per_client,
        avg_bytes_per_tick_per_client,
        compression_reduction_pct,
        total_elapsed_ms,
    };

    StageRun {
        stage_name: format!("p{clients:04}"),
        metrics,
        start_ts,
        end_ts,
        stage_deadline_misses,
        resmon_snapshots,
    }
}

#[cfg(test)]
fn run_scenario(clients: usize, ticks: u32, tick_rate_hz: u32, aoi_radius_m: f32) -> BenchMetrics {
    let mut clock = MonotonicClock::now();
    let mut misses = 0;
    run_scenario_with_artifacts(clients, ticks, tick_rate_hz, aoi_radius_m, &mut clock, &mut misses)
        .metrics
}

fn escape_json_str(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_run_artifacts(
    dir: &Path,
    stages: &[StageRun],
    clock: &mut MonotonicClock,
) -> std::io::Result<()> {
    let stages_dir = dir.join("stages");
    let resmon_dir = dir.join("monitor").join("api");
    fs::create_dir_all(&stages_dir)?;
    fs::create_dir_all(&resmon_dir)?;

    let stage_list: Vec<String> = stages
        .iter()
        .map(|s| s.metrics.clients.to_string())
        .collect();
    let ticks = stages.first().map_or(0, |s| s.metrics.ticks);
    let tick_hz = stages.first().map_or(0, |s| s.metrics.tick_rate_hz);
    let stamp = stages
        .first()
        .map_or_else(|| clock.next_rfc3339(), |s| s.start_ts.clone());

    let env_txt = format!(
        "run: {stamp}  onesync=lmp3-synthetic  net=synthetic-inproc  stages=[{}]  ticks={ticks}  tick={tick_hz}\ncaps: mode=synthetic-lmp3\n",
        stage_list.join(" ")
    );
    fs::write(dir.join("environment.txt"), env_txt)?;

    let mut marks = String::new();
    let mut resmon_lines = String::new();
    for stage in stages {
        let stage_dir = stages_dir.join(&stage.stage_name);
        fs::create_dir_all(&stage_dir)?;
        marks.push_str(&format!(
            "{} start {} players={}\n{} end {} rc=0\n",
            stage.start_ts, stage.stage_name, stage.metrics.clients, stage.end_ts, stage.stage_name
        ));
        fs::write(
            stage_dir.join("summary.json"),
            stage
                .metrics
                .to_stage_summary_json(stage.stage_deadline_misses)
                + "\n",
        )?;
        for snap in &stage.resmon_snapshots {
            let body = format!(
                "{{\"tick_rate_hz\":{},\"tick_p99_us\":{},\"tick_deadline_misses\":{}}}",
                snap.tick_rate_hz,
                json_f64_non_negative(snap.tick_p99_us),
                snap.tick_deadline_misses
            );
            resmon_lines.push_str(&format!(
                "{{\"ts\":\"{}\",\"body\":\"{}\"}}\n",
                snap.ts,
                escape_json_str(&body)
            ));
        }
    }

    fs::write(stages_dir.join("marks.txt"), marks)?;
    fs::write(resmon_dir.join("resmon.jsonl"), resmon_lines)?;
    fs::write(dir.join("crashes.txt"), "")?;

    let start_hms = &stamp[11..19];
    let done_ts = clock.next_rfc3339();
    let done_hms = &done_ts[11..19];
    let run_log = format!("{start_hms} starting synthetic americasm-bench\n{done_hms} summarising\n");
    fs::write(dir.join("run.log"), run_log)?;

    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let aoi_radius_m = match validate_aoi_radius(cli.aoi_radius_m) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    };
    let client_counts: Vec<usize> = match cli.clients {
        Some(n) => vec![n],
        None => vec![64, 128, 256],
    };

    let mut clock = MonotonicClock::now();
    let mut cumulative_misses = 0u64;
    let stage_runs: Vec<StageRun> = client_counts
        .into_iter()
        .map(|n| {
            run_scenario_with_artifacts(
                n,
                cli.ticks,
                cli.tick_rate_hz,
                aoi_radius_m,
                &mut clock,
                &mut cumulative_misses,
            )
        })
        .collect();

    if let Some(ref run_dir) = cli.run_dir
        && let Err(err) = write_run_artifacts(run_dir, &stage_runs, &mut clock)
    {
        eprintln!(
            "failed to write qualification artifacts to {}: {err}",
            run_dir.display()
        );
        std::process::exit(1);
    }

    let results: Vec<BenchMetrics> = stage_runs.into_iter().map(|s| s.metrics).collect();

    if cli.json {
        if results.len() == 1 {
            println!("{}", results[0].to_json_object());
        } else {
            let items: Vec<String> = results.iter().map(BenchMetrics::to_json_object).collect();
            println!("{{\"scenarios\":[{}]}}", items.join(","));
        }
    } else {
        println!(
            "AmericasM V3 Synthetic Load Bench (LMP3 delta quantization + AOI fan-out @ {} Hz)",
            cli.tick_rate_hz
        );
        println!(
            "{:<8} {:<6} {:<8} {:<10} {:<10} {:<10} {:<11} {:<12} {:<8}",
            "Clients",
            "Ticks",
            "AOI",
            "Tick p50",
            "Tick p95",
            "Tick p99",
            "Decode p99",
            "B/s/client",
            "Saved"
        );
        for r in &results {
            println!(
                "{:<8} {:<6} {:<8.1} {:<10} {:<10} {:<10} {:<11} {:<12.0} {:<7.1}%",
                r.clients,
                r.ticks,
                r.avg_aoi_peers,
                format!("{:.0} us", r.tick_p50_us),
                format!("{:.0} us", r.tick_p95_us),
                format!("{:.0} us", r.tick_p99_us),
                format!("{:.0} us", r.decode_p99_us),
                r.bytes_per_sec_per_client,
                r.compression_reduction_pct,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_runs_deterministically_for_64_clients_and_achieves_compression() {
        let m = run_scenario(64, 20, 30, 160.0);
        assert_eq!(m.clients, 64);
        assert_eq!(m.ticks, 20);
        assert!(m.tick_p50_us <= m.tick_p95_us);
        assert!(m.tick_p95_us <= m.tick_p99_us);
        assert!(m.bytes_per_sec_per_client > 0.0);
        assert!(
            m.compression_reduction_pct >= 55.0,
            "expected >= 55% compression, got {:.2}%",
            m.compression_reduction_pct
        );

        let json = m.to_json_object();
        assert!(json.starts_with('{') && json.ends_with('}'));
        assert!(json.contains("\"clients\":64"));
        assert!(json.contains("\"tick_p99_us\":"));
        assert!(json.contains("\"bytes_per_sec_per_client\":"));
    }

    #[test]
    fn sparse_delta_aoi_fanout_indexes_by_entity_id_and_excludes_self() {
        // Regression for M3-BENCH-01: when entity 1 (slot 0) is stationary, `full_delta.deltas`
        // is sparse and holds entity 2 at slice index 0 and entity 3 at slice index 1.
        let baseline = vec![
            EntitySnapshot {
                entity_id: 1,
                pos: [0.0, 0.0, 10.0],
                quat: [0.0, 0.0, 0.0, 1.0],
                vel: [0.0, 0.0, 0.0],
                flags: 0x04,
                owner_epoch: 1,
            },
            EntitySnapshot {
                entity_id: 2,
                pos: [10.0, 0.0, 10.0],
                quat: [0.0, 0.0, 0.0, 1.0],
                vel: [0.0, 0.0, 0.0],
                flags: 0x04,
                owner_epoch: 1,
            },
            EntitySnapshot {
                entity_id: 3,
                pos: [500.0, 0.0, 10.0],
                quat: [0.0, 0.0, 0.0, 1.0],
                vel: [0.0, 0.0, 0.0],
                flags: 0x04,
                owner_epoch: 1,
            },
        ];
        let mut current = baseline.clone();
        // Entity 1 stays stationary; entities 2 (nearby) and 3 (far) move.
        current[1].pos[0] = 12.0;
        current[2].pos[0] = 502.0;

        let full_delta = EntityDeltaFrame::diff(&baseline, &current, 0, 1).unwrap();
        assert_eq!(full_delta.deltas.len(), 2, "expected sparse delta frame");
        assert_eq!(full_delta.deltas[0].entity_id, 2);
        assert_eq!(full_delta.deltas[1].entity_id, 3);

        let aoi_sq = 50.0f32 * 50.0f32;
        let mut out = Vec::new();

        // Viewer 0 (entity 1 at x=0) must see nearby entity 2, NOT far entity 3.
        collect_aoi_deltas(&current, &full_delta, 0, aoi_sq, &mut out);
        assert_eq!(
            out.iter().map(|d| d.entity_id).collect::<Vec<_>>(),
            vec![2]
        );

        // Viewer 1 (entity 2 at x=12) must exclude itself and NOT see far entity 3.
        collect_aoi_deltas(&current, &full_delta, 1, aoi_sq, &mut out);
        assert!(
            out.is_empty(),
            "viewer must never receive its own delta or out-of-AOI peers, got {:?}",
            out.iter().map(|d| d.entity_id).collect::<Vec<_>>()
        );

        // Viewer 2 (entity 3 at x=502) must exclude itself and NOT see far entity 2.
        collect_aoi_deltas(&current, &full_delta, 2, aoi_sq, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn utc_timestamp_formatter_produces_valid_rfc3339_micros() {
        assert_eq!(format_rfc3339_utc_micros(0), "1970-01-01T00:00:00.000000Z");
        // 2024-02-29T23:59:59.123456Z = 19782 days * 86400 + 86399 seconds + 123456 us
        let leap_us: u128 = ((19_782u128 * 86_400) + 86_399) * 1_000_000 + 123_456;
        assert_eq!(
            format_rfc3339_utc_micros(leap_us),
            "2024-02-29T23:59:59.123456Z"
        );
    }

    #[test]
    fn json_f64_and_aoi_validation_reject_non_finite_and_negative() {
        assert_eq!(json_f64_non_negative(f64::NAN), "null");
        assert_eq!(json_f64_non_negative(f64::INFINITY), "null");
        assert_eq!(json_f64_non_negative(-0.5), "null");
        assert_eq!(json_f64_non_negative(-0.0), "0.000");
        assert_eq!(json_f64_signed(f64::NAN), "null");
        assert_eq!(json_f64_signed(-12.345), "-12.35");
        assert!(validate_aoi_radius(160.0).is_ok());
        assert!(validate_aoi_radius(-1.0).is_err());
        assert!(validate_aoi_radius(f32::NAN).is_err());
        assert!(validate_aoi_radius(f32::INFINITY).is_err());
    }

    #[test]
    fn artifact_writer_emits_qualification_compatible_run_dir() {
        let dir = std::env::temp_dir().join(format!(
            "americasm-bench-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let mut clock = MonotonicClock::now();
        let mut misses = 0u64;
        let stage = run_scenario_with_artifacts(64, 20, 30, 160.0, &mut clock, &mut misses);
        write_run_artifacts(&dir, &[stage], &mut clock).expect("write artifacts");

        let env_txt = std::fs::read_to_string(dir.join("environment.txt")).unwrap();
        assert!(env_txt.contains("net=synthetic-inproc"));
        assert!(!env_txt.contains("max-players="));

        let marks = std::fs::read_to_string(dir.join("stages/marks.txt")).unwrap();
        assert!(marks.contains(" start p0064 players=64\n"));
        assert!(marks.contains(" end p0064 rc=0\n"));

        let summary = std::fs::read_to_string(dir.join("stages/p0064/summary.json")).unwrap();
        assert!(summary.contains("\"players\":64"));
        assert!(summary.contains("\"tick_p99_us\":"));
        assert!(!summary.contains("rtt_ms"));
        assert!(!summary.contains("peak_online"));
        assert!(!summary.contains("generator_overloaded"));

        let resmon = std::fs::read_to_string(dir.join("monitor/api/resmon.jsonl")).unwrap();
        let lines: Vec<&str> = resmon.lines().collect();
        assert!(lines.len() >= 2, "expected at least 2 resmon snapshots");
        assert!(lines[0].contains("tick_p99_us"));
        assert!(lines[0].contains("tick_rate_hz"));
        assert!(lines[0].contains("tick_deadline_misses"));

        let run_log = std::fs::read_to_string(dir.join("run.log")).unwrap();
        assert!(run_log.contains(" summarising\n"));
        assert_eq!(std::fs::read_to_string(dir.join("crashes.txt")).unwrap(), "");
        assert!(!dir.join("monitor/proc.csv").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

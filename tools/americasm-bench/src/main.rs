//! Deterministic synthetic load and performance regression harness for AmericasM V3.
//!
//! Exercises LMP3 delta quantization, spatial AOI packet fan-out serialization, and
//! client-side packet decode + apply across `64`, `128`, and `256` simulated clients.

#![forbid(unsafe_code)]

use std::time::Instant;

use americasm_proto::{
    EntityDeltaFrame, EntitySnapshot, Lmp3Capabilities, UNCOMPRESSED_ENTITY_WIRE_SIZE,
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
            "{{\"clients\":{},\"ticks\":{},\"tick_rate_hz\":{},\"avg_aoi_peers\":{:.2},\"tick_p50_us\":{:.2},\"tick_p95_us\":{:.2},\"tick_p99_us\":{:.2},\"tick_max_us\":{:.2},\"decode_p50_us\":{:.2},\"decode_p95_us\":{:.2},\"decode_p99_us\":{:.2},\"bytes_per_sec_per_client\":{:.2},\"avg_bytes_per_tick_per_client\":{:.2},\"compression_reduction_pct\":{:.2},\"total_elapsed_ms\":{:.2}}}",
            self.clients,
            self.ticks,
            self.tick_rate_hz,
            self.avg_aoi_peers,
            self.tick_p50_us,
            self.tick_p95_us,
            self.tick_p99_us,
            self.tick_max_us,
            self.decode_p50_us,
            self.decode_p95_us,
            self.decode_p99_us,
            self.bytes_per_sec_per_client,
            self.avg_bytes_per_tick_per_client,
            self.compression_reduction_pct,
            self.total_elapsed_ms,
        )
    }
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

fn run_scenario(clients: usize, ticks: u32, tick_rate_hz: u32, aoi_radius_m: f32) -> BenchMetrics {
    // Verify LMP3 capability negotiation once up front.
    let caps = Lmp3Capabilities::DELTA_BITPACK
        | Lmp3Capabilities::QUANTIZED_QUAT
        | Lmp3Capabilities::OWNERSHIP_EPOCH;
    let neg = negotiate_capabilities(caps, caps);
    assert!(neg.is_lmp3());

    let clients = clients.max(1);
    let ticks = ticks.max(1);
    let dt = 1.0 / (tick_rate_hz.max(1) as f32);
    let aoi_sq = aoi_radius_m * aoi_radius_m;

    let mut baseline = init_entities(clients);
    let mut current = baseline.clone();
    let mut client_reconstructed = baseline.clone();

    let mut tick_latencies_us = Vec::with_capacity(ticks as usize);
    let mut decode_latencies_us = Vec::with_capacity(ticks as usize);

    let mut total_fanout_bytes: u64 = 0;
    let mut total_uncompressed_bytes: u64 = 0;
    let mut total_aoi_peers: u64 = 0;

    let mut wire_buf = Vec::with_capacity(4096);
    let mut fanout_buf = Vec::with_capacity(4096);
    let mut aoi_deltas = Vec::with_capacity(clients);

    let suite_start = Instant::now();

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
            let origin = current[c_idx].pos;
            aoi_deltas.clear();
            for (other_idx, delta) in full_delta.deltas.iter().enumerate() {
                if other_idx == c_idx {
                    continue;
                }
                let p = current[other_idx].pos;
                let dx = p[0] - origin[0];
                let dy = p[1] - origin[1];
                let dz = p[2] - origin[2];
                if dx * dx + dy * dy + dz * dz <= aoi_sq {
                    aoi_deltas.push(*delta);
                }
            }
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
        tick_latencies_us.push(tick_us);

        // 3. Measure client-side packet decode + apply latency on the canonical delta frame.
        let decode_start = Instant::now();
        let decoded = EntityDeltaFrame::decode(&wire_buf).expect("delta decode failed");
        decoded.apply(&mut client_reconstructed);
        let decode_us = decode_start.elapsed().as_secs_f64() * 1_000_000.0;
        decode_latencies_us.push(decode_us);

        baseline.copy_from_slice(&current);
    }

    let total_elapsed_ms = suite_start.elapsed().as_secs_f64() * 1_000.0;

    tick_latencies_us.sort_by(|a, b| a.total_cmp(b));
    decode_latencies_us.sort_by(|a, b| a.total_cmp(b));

    let denom_client_ticks = (clients as f64) * (ticks as f64);
    let avg_bytes_per_tick_per_client = (total_fanout_bytes as f64) / denom_client_ticks;
    let bytes_per_sec_per_client = avg_bytes_per_tick_per_client * (tick_rate_hz as f64);
    let avg_aoi_peers = (total_aoi_peers as f64) / denom_client_ticks;
    let compression_reduction_pct = if total_uncompressed_bytes > 0 {
        (1.0 - (total_fanout_bytes as f64 / total_uncompressed_bytes as f64)) * 100.0
    } else {
        0.0
    };

    BenchMetrics {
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
    }
}

fn main() {
    let cli = Cli::parse();
    let client_counts: Vec<usize> = match cli.clients {
        Some(n) => vec![n],
        None => vec![64, 128, 256],
    };

    let results: Vec<BenchMetrics> = client_counts
        .into_iter()
        .map(|n| run_scenario(n, cli.ticks, cli.tick_rate_hz, cli.aoi_radius_m))
        .collect();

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
}

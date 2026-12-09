//! CLI entrypoint for `americasm-pcap` deterministic packet capture and offline desync replay.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use americasm_pcap::{ReplayConfig, analyze_ampcap, read_ampcap_file, run_self_test};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "americasm-pcap",
    about = "Deterministic anonymized packet capture (.ampcap) and offline desync replay analyzer"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run built-in 150 ms jitter + 5% packet-loss Hermite/SLERP & lag-comp rewind self-test.
    SelfTest {
        #[arg(long, default_value_t = 0xA3E1_C45E_0000_0042)]
        seed: u64,
        #[arg(long, default_value_t = 300)]
        ticks: u32,
        #[arg(long, default_value_t = 30)]
        tick_rate_hz: u16,
        #[arg(long, default_value_t = 150)]
        jitter_ms: u32,
        #[arg(long, default_value_t = 5.0)]
        loss_pct: f32,
        #[arg(long, default_value_t = 200)]
        interp_delay_ms: u32,
        #[arg(long, default_value_t = 100)]
        rewind_offset_ms: u32,
        #[arg(long)]
        json: bool,
    },
    /// Analyze an existing `.ampcap` file via offline Hermite/SLERP replay.
    Replay {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Inspect header and summary metadata of an `.ampcap` file.
    Inspect { path: PathBuf },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::SelfTest {
            seed,
            ticks,
            tick_rate_hz,
            jitter_ms,
            loss_pct,
            interp_delay_ms,
            rewind_offset_ms,
            json,
        } => {
            let cfg = ReplayConfig {
                seed,
                duration_ticks: ticks,
                tick_rate_hz,
                jitter_ms,
                loss_pct,
                interp_delay_ms,
                rewind_offset_ms,
            };
            match run_self_test(cfg) {
                Ok(report) => {
                    if json {
                        println!("{}", report.to_json());
                    } else {
                        println!(
                            "americasm-pcap self-test: {} (jitter={}ms, loss={:.2}%, sent={}, delivered={}, dropped={})",
                            if report.passed { "PASS" } else { "FAIL" },
                            report.jitter_ms,
                            report.drop_rate_pct,
                            report.total_sent,
                            report.delivered,
                            report.dropped_frames,
                        );
                        println!(
                            "  max_pos_error={:.4} m | p95_pos_error={:.4} m | max_ang_error={:.5} rad | max_rewind_error={:.4} m | ampcap={} B",
                            report.max_pos_error_m,
                            report.p95_pos_error_m,
                            report.max_ang_error_rad,
                            report.max_rewind_pos_error_m,
                            report.ampcap_bytes,
                        );
                    }
                    if report.passed {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Replay { path, json } => match read_ampcap_file(&path)
            .and_then(|file| analyze_ampcap(&file))
        {
            Ok(report) => {
                if json {
                    println!("{}", report.to_json());
                } else {
                    println!(
                        "americasm-pcap replay {}: {} (delivered={}/{}, dropped={}, max_pos_err={:.4} m, max_ang_err={:.5} rad)",
                        path.display(),
                        if report.passed { "PASS" } else { "FAIL" },
                        report.delivered,
                        report.total_sent,
                        report.dropped_frames,
                        report.max_pos_error_m,
                        report.max_ang_error_rad,
                    );
                }
                if report.passed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Inspect { path } => match read_ampcap_file(&path) {
            Ok(file) => {
                println!(
                    "ampcap v{} | tick_rate={} Hz | start_mono_us={} | records={}",
                    file.version,
                    file.tick_rate_hz,
                    file.start_mono_us,
                    file.records.len()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

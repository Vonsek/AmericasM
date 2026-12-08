//! `americasm-diag.exe` — AmericasM Diagnostics, Flight-Recorder & Support Bundle CLI.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use americasm_diag::{analyze_runtime, collect_support_bundle, write_bundle};

/// AmericasM Diagnostics, Flight-Recorder & Support Bundle Tool.
#[derive(Debug, Parser)]
#[command(name = "americasm-diag", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Collects a strictly secret-redacted support bundle (binary SHA-256s, sanitized configs,
    /// log tails, flight-recorder telemetry, SQLite WAL sizes, and SP data/ BLAKE3 manifest).
    Collect {
        /// Runtime directory containing binaries, configs, logs, data-mp/, and optional data/.
        #[arg(long)]
        runtime_dir: PathBuf,
        /// Output bundle file path (`.json` or `.txt`).
        #[arg(long)]
        out: PathBuf,
    },
    /// Analyzes crash logs, flight-recorder JSONL sessions, audit logs, and SQLite WALs
    /// and prints a Red-Flag Health Summary (exit 0 = healthy, exit 2 = red flags found).
    Analyze {
        /// Runtime directory to inspect.
        #[arg(long)]
        runtime_dir: PathBuf,
        /// Emit machine-readable JSON instead of plain-text summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Collect { runtime_dir, out } => match collect_support_bundle(&runtime_dir) {
            Ok(bundle) => match write_bundle(&bundle, &out) {
                Ok(()) => {
                    println!(
                        "Support bundle written to {} (binaries={}, configs={}, logs={}, wals={}, sp_data={}, secrets_skipped={})",
                        out.display(),
                        bundle.binaries.len(),
                        bundle.configs.len(),
                        bundle.log_tails.len(),
                        bundle.sqlite_wals.len(),
                        bundle.sp_data_manifest.len(),
                        bundle.skipped_secret_files.len()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!(
                        "americasm-diag collect failed writing '{}': {err}",
                        out.display()
                    );
                    ExitCode::from(1)
                }
            },
            Err(err) => {
                eprintln!("americasm-diag collect failed: {err}");
                ExitCode::from(1)
            }
        },
        Command::Analyze { runtime_dir, json } => match analyze_runtime(&runtime_dir) {
            Ok(report) => {
                if json {
                    print!("{}", report.to_json());
                } else {
                    print!("{}", report.format_summary());
                }
                if report.is_healthy() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(2)
                }
            }
            Err(err) => {
                eprintln!("americasm-diag analyze failed: {err}");
                ExitCode::from(1)
            }
        },
    }
}

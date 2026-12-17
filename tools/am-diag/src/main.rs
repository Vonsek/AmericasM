//! `am-diag`: offline analysis for AmericasM diagnostics run bundles.

#![forbid(unsafe_code)]

mod bundle;
mod detect;
mod diff;
mod metrics;
mod replay;
mod report;
mod summary;
mod synth;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

/// Offline analysis for AmericasM diagnostics run bundles (the folders the diag build writes).
#[derive(Debug, Parser)]
#[command(name = "am-diag", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Short machine-readable digest of a run (for AI agents and CI). Exit 0 ok, 3 warn, 4 fail.
    Summary {
        run: PathBuf,
        /// Print JSON (schema am-diag.summary/1) instead of text.
        #[arg(long)]
        json: bool,
        /// Only report this entity, e.g. player:2.
        #[arg(long)]
        entity: Option<String>,
        /// Also write <run>/incidents.jsonl with merged recorder + offline incidents.
        #[arg(long)]
        write_incidents: bool,
    },
    /// Self-contained HTML report (timelines, incidents, graphs, screenshots).
    Report {
        run: PathBuf,
        /// Output file (default <run>/report.html).
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Embed screenshots up to this many MB in total (rest are linked).
        #[arg(long, default_value_t = 40)]
        embed_mb: u64,
    },
    /// Compare two runs: before/after metric table with regressions.
    Diff {
        reference: PathBuf,
        candidate: PathBuf,
        /// Entity to compare, e.g. player:2 (default: all tracked entities in both runs).
        #[arg(long)]
        entity: Option<String>,
        #[arg(long)]
        json: bool,
        /// Compare even if scenario/network conditions differ.
        #[arg(long)]
        force: bool,
    },
    /// Re-run the real interpolation code over recorded inputs, without the game.
    Replay {
        run: PathBuf,
        /// Only this entity.
        #[arg(long)]
        entity: Option<String>,
        /// Write every decision to this JSONL file (for replay-diff between code versions).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Compare against decisions written earlier by another build (--out of that build).
        #[arg(long)]
        compare: Option<PathBuf>,
        /// Position difference (m) that counts as a divergence.
        #[arg(long, default_value_t = 0.01)]
        tolerance_m: f64,
        #[arg(long)]
        json: bool,
    },
    /// List the desync detectors and their thresholds.
    Detectors {
        #[arg(long)]
        json: bool,
    },
    /// Write a synthetic two-client run bundle (for trying the tools or tests).
    Synth {
        out: PathBuf,
        /// Make the receiver's copy go wrong (freeze, snaps, failed vault, foot slide).
        #[arg(long, default_value = "bad")]
        quality: synth::Quality,
        #[arg(long, default_value_t = 12.0)]
        seconds: f64,
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("am-diag: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn verdict_code(v: &str) -> ExitCode {
    match v {
        "ok" => ExitCode::SUCCESS,
        "warn" => ExitCode::from(3),
        _ => ExitCode::from(4),
    }
}

fn run() -> Result<ExitCode> {
    let th = detect::Thresholds::default();
    match Cli::parse().command {
        Command::Summary {
            run,
            json,
            entity,
            write_incidents,
        } => {
            let b = bundle::load(&run)?;
            let s = summary::build(&b, &th, entity.as_deref());
            if write_incidents {
                let mut out = String::new();
                for i in &s.incidents {
                    out.push_str(&serde_json::to_string(i)?);
                    out.push('\n');
                }
                std::fs::write(run.join("incidents.jsonl"), out)?;
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                print!("{}", summary::to_text(&s));
            }
            Ok(verdict_code(&s.verdict))
        }
        Command::Report { run, out, embed_mb } => {
            let b = bundle::load(&run)?;
            let out = out.unwrap_or_else(|| run.join("report.html"));
            let html = report::render(&b, &th, embed_mb * 1024 * 1024)?;
            std::fs::write(&out, html)?;
            println!("{}", out.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::Diff {
            reference,
            candidate,
            entity,
            json,
            force,
        } => {
            let a = bundle::load(&reference)?;
            let b = bundle::load(&candidate)?;
            let d = diff::diff(&a, &b, &th, entity.as_deref(), force)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&d)?);
            } else {
                print!("{}", diff::to_text(&d));
            }
            Ok(if d.regressions > 0 {
                ExitCode::from(4)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Replay {
            run,
            entity,
            out,
            compare,
            tolerance_m,
            json,
        } => {
            let r = replay::run(
                &run,
                entity.as_deref(),
                out.as_deref(),
                compare.as_deref(),
                tolerance_m,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", replay::to_text(&r));
            }
            Ok(if r.divergences > 0 {
                ExitCode::from(4)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Detectors { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&th)?);
            } else {
                print!("{}", detect::describe(&th));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Synth {
            out,
            quality,
            seconds,
            seed,
        } => {
            synth::write(&out, quality, seconds, seed)?;
            println!("{}", out.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

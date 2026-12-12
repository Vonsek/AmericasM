//! Developer CLI binary for AmericasM (`new`, `validate`, `test`, `docgen`, `sig-verify`, `asset-check`, `dev`, `stress`).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use americasm_cli::{
    DEFAULT_DEV_POLL_INTERVAL_MS, DEFAULT_DISCONTINUITY_THRESHOLD_M, DEFAULT_SNAPBACK_THRESHOLD_M,
    DEFAULT_STRESS_ADDR, DEFAULT_STRESS_CLIENTS, DEFAULT_STRESS_DURATION_SECS,
    DEFAULT_STRESS_RAMP_MS, DEFAULT_STRESS_TICK_HZ, DevWatchConfig, ImportOutcome, StressConfig,
    TemplateKind, check_assets, generate_docs, import_fivem, run_dev_watch, run_resource_tests,
    run_stress_test, scaffold_resource, validate_path, verify_signatures,
};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "americasm-cli",
    about = "AmericasM V2.0 developer CLI toolkit (scaffold, validate, headless test, docgen, AOB sig-verify)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scaffold a new api_version = 2 resource with Flat Industrial strict-CSP NUI and smoke tests.
    New {
        /// Canonical resource name (e.g. "my-coffee-shop").
        name: String,
        /// Resource template kind.
        #[arg(long, value_enum, default_value_t = TemplateKind::Basic)]
        template: TemplateKind,
        /// Parent directory where the new resource folder will be created.
        #[arg(long, default_value = "resources")]
        out_dir: PathBuf,
    },
    /// Validate a single resource directory or a resources collection directory.
    Validate {
        /// Path to a resource directory or collection directory.
        path: PathBuf,
        /// Optional additional resources directory used to resolve external dependencies & @dep imports.
        #[arg(long)]
        resources_dir: Option<PathBuf>,
    },
    /// Offline health checks for a server directory (limits, symlinks, duplicates, dependency graph, globs).
    Doctor {
        /// Server directory (uses `<dir>/resources` when present) or a resources directory.
        server_dir: PathBuf,
    },
    /// Convert FiveM-style fxmanifest.lua / __resource.lua resources into resource.toml.
    ImportFivem {
        /// A resource folder, or a resources folder (`[category]` folders are scanned too).
        path: PathBuf,
        /// Regenerate resource.toml files that this command generated earlier.
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Print the generated resource.toml files instead of writing them.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Sign a resource folder for servers with `require_signed_resources = true`
    /// (writes resource.toml.sig.json covering every file in the folder).
    SignResource {
        /// The resource folder to sign (the one holding resource.toml).
        path: PathBuf,
        /// Ed25519 key file from `americasm-sign keygen --out <file>`.
        #[arg(long)]
        key: PathBuf,
        /// Version recorded in the signature; defaults to [resource] version.
        #[arg(long)]
        version: Option<String>,
    },
    /// Run headless Server + Client Lua resource tests checking budgets and zero handle leaks.
    Test {
        /// Path to the target resource directory.
        path: PathBuf,
        /// Optional resources directory containing dependencies (e.g. americasm-lib).
        #[arg(long)]
        resources_dir: Option<PathBuf>,
    },
    /// Generate AMERICASM_LUA_API.md and americasm_natives.lua (+ legacy CTA aliases) from bindings & [exports].
    Docgen {
        /// Output directory for generated docs and LuaLS stubs.
        #[arg(long, default_value = "docs/generated")]
        out_dir: PathBuf,
        /// Optional resources directory scanned for [exports] blocks.
        #[arg(long)]
        resources_dir: Option<PathBuf>,
    },
    /// Verify every [[signatures]] entry in an AOB TOML profile against a PE binary's .text section.
    SigVerify {
        /// Path to the target PE binary (.exe / .dll).
        #[arg(long)]
        pe: PathBuf,
        /// Path to the AOB signature profile TOML file.
        #[arg(long)]
        toml: PathBuf,
    },
    /// Validate streamable assets (DDS/OGG/WAV headers, forbidden shaders/PE smuggling, VRAM budget).
    AssetCheck {
        /// Path to a resource directory, stream/ directory, or single asset file.
        path: PathBuf,
        /// Maximum cumulative streaming VRAM budget in MiB (defaults to 256 MiB).
        #[arg(long)]
        max_vram_mb: Option<u64>,
    },
    /// Watch a local resource directory (<150ms detection) and trigger zero-reconnect hot-reload via Admin REST.
    Dev {
        /// Path to the resource directory to watch.
        resource_dir: PathBuf,
        /// Server Admin REST base URL (e.g. http://127.0.0.1:40120).
        #[arg(long, default_value = "http://127.0.0.1:40120")]
        server: String,
        /// Path to the file containing the Admin REST Bearer token.
        #[arg(long)]
        token_file: PathBuf,
        /// Trigger a single deterministic POST /v1/resource/restart and exit.
        #[arg(long, default_value_t = false)]
        once: bool,
    },
    /// Spawn N independent encrypted LMP2/LMP3 UDP clients to verify throughput, RTT, and zero rubber-banding.
    Stress {
        /// Target server UDP address (`host:port`).
        #[arg(long, default_value = DEFAULT_STRESS_ADDR)]
        addr: String,
        /// Number of simultaneous independent encrypted clients.
        #[arg(long, default_value_t = DEFAULT_STRESS_CLIENTS)]
        clients: usize,
        /// Steady-state measurement duration in seconds (after all clients connect).
        #[arg(long, default_value_t = DEFAULT_STRESS_DURATION_SECS)]
        duration: u64,
        /// Movement send rate per client in Hz (5..=120).
        #[arg(long, default_value_t = DEFAULT_STRESS_TICK_HZ)]
        tick_hz: u16,
        /// Handshake stagger interval in ms after initial burst of 5 clients.
        #[arg(long, default_value_t = DEFAULT_STRESS_RAMP_MS)]
        ramp_ms: u64,
        /// Backward direction reversal (rubber-banding) threshold in meters.
        #[arg(long, default_value_t = DEFAULT_SNAPBACK_THRESHOLD_M)]
        snapback_threshold_m: f32,
        /// Single-step position discontinuity threshold in meters.
        #[arg(long, default_value_t = DEFAULT_DISCONTINUITY_THRESHOLD_M)]
        discontinuity_threshold_m: f32,
        /// Emit only the compact JSON summary line (omit the human-readable table).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Commands::New {
            name,
            template,
            out_dir,
        } => match scaffold_resource(&name, template, &out_dir) {
            Ok(report) => {
                println!(
                    "Scaffolded '{}' (template={}) in {} ({} files created)",
                    report.name,
                    report.template.as_str(),
                    report.root_dir.display(),
                    report.created_files.len()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Doctor { server_dir } => {
            let findings = americasm_cli::run_doctor(&server_dir);
            for f in &findings {
                println!("{f}");
            }
            if americasm_cli::has_errors(&findings) {
                ExitCode::FAILURE
            } else {
                println!("OK: no errors found");
                ExitCode::SUCCESS
            }
        }
        Commands::Validate {
            path,
            resources_dir,
        } => match validate_path(&path, resources_dir.as_deref()) {
            Ok(report) => {
                for warning in &report.warnings {
                    eprintln!("WARN: {warning}");
                }
                if report.is_ok() {
                    println!(
                        "PASS: validated {} resource(s), {} Lua file(s), {} NUI file(s) with 0 errors",
                        report.resources_checked, report.lua_files_checked, report.nui_files_checked
                    );
                    ExitCode::SUCCESS
                } else {
                    eprintln!(
                        "FAIL: {} error(s) across {} resource(s):",
                        report.errors.len(),
                        report.resources_checked
                    );
                    for err in &report.errors {
                        eprintln!("  - {err}");
                    }
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::ImportFivem {
            path,
            force,
            dry_run,
        } => match import_fivem(&path, force, dry_run) {
            Ok(report) => {
                for res in &report.resources {
                    match &res.outcome {
                        ImportOutcome::Converted { notes } => {
                            println!("CONVERTED {} ({})", res.name, res.dir.display());
                            for note in notes {
                                println!("  note: {note}");
                            }
                            if dry_run && let Some(text) = &res.toml {
                                println!("----- {}/resource.toml -----\n{text}", res.name);
                            }
                        }
                        ImportOutcome::Skipped { reason } => {
                            println!("SKIPPED   {} ({reason})", res.name);
                        }
                        ImportOutcome::Failed { error } => {
                            eprintln!("FAILED    {}: {error}", res.name);
                        }
                    }
                }
                println!(
                    "{} converted, {} failed, {} total",
                    report.converted(),
                    report.failed(),
                    report.resources.len()
                );
                if report.failed() == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::SignResource { path, key, version } => match sign_resource(&path, &key, version) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Test {
            path,
            resources_dir,
        } => match run_resource_tests(&path, resources_dir.as_deref()) {
            Ok(report) => {
                println!(
                    "PASS: '{}' ({} test file(s), {} ticks, loaded=[{}], leaks=0/0)",
                    report.target_resource,
                    report.test_files_executed,
                    report.ticks_executed,
                    report.loaded_resources.join(", ")
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("FAIL: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Docgen {
            out_dir,
            resources_dir,
        } => {
            let default_res = PathBuf::from("resources");
            let scan_dir = match resources_dir.as_deref() {
                Some(d) => Some(d),
                None if default_res.is_dir() => Some(default_res.as_path()),
                None => None,
            };
            match generate_docs(&out_dir, scan_dir) {
                Ok(report) => {
                    println!(
                        "Generated {} file(s) in {} ({} bindings, {} resources, {} exports)",
                        report.written_files.len(),
                        out_dir.display(),
                        report.binding_count,
                        report.resource_count,
                        report.export_count
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::SigVerify { pe, toml } => match verify_signatures(&pe, &toml) {
            Ok(report) => {
                println!(
                    "Profile '{}' (.text RVA=0x{:x}, size={} bytes): {}/{} verified",
                    report.profile_name,
                    report.text_rva,
                    report.text_size,
                    report.passed_count(),
                    report.outcomes.len()
                );
                for outcome in &report.outcomes {
                    match &outcome.status {
                        Ok(rva) => println!("  [PASS] {:<40} -> 0x{:08x}", outcome.name, rva),
                        Err(reason) => eprintln!("  [FAIL] {:<40} -> {reason}", outcome.name),
                    }
                }
                if report.all_passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::AssetCheck { path, max_vram_mb } => match check_assets(&path, max_vram_mb) {
            Ok(report) => {
                println!(
                    "Asset check '{}' ({}): {}/{} passed, total estimated VRAM = {:.2} MiB / {} MiB",
                    report.resource_name,
                    report.scan_root.display(),
                    report.passed_count(),
                    report.outcomes.len(),
                    report.total_vram_mb(),
                    report.max_vram_mb
                );
                for outcome in &report.outcomes {
                    match &outcome.status {
                        Ok(_) => {
                            let vram_mb = (outcome.estimated_vram_bytes as f64) / (1024.0 * 1024.0);
                            println!("  [PASS] {:<48} ({:.2} MiB)", outcome.virtual_path, vram_mb);
                        }
                        Err(reason) => {
                            eprintln!("  [FAIL] {:<48} -> {reason}", outcome.virtual_path);
                        }
                    }
                }
                if report.all_passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Dev {
            resource_dir,
            server,
            token_file,
            once,
        } => {
            let cfg = DevWatchConfig {
                resource_dir,
                server_url: server,
                token_file,
                poll_interval_ms: DEFAULT_DEV_POLL_INTERVAL_MS,
                once,
            };
            match run_dev_watch(&cfg) {
                Ok(report) => {
                    println!(
                        "PASS: '{}' restarted ({} file(s) tracked, HTTP {})",
                        report.resource_name, report.files_tracked, report.last_status_code
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Stress {
            addr,
            clients,
            duration,
            tick_hz,
            ramp_ms,
            snapback_threshold_m,
            discontinuity_threshold_m,
            json,
        } => {
            let cfg = StressConfig {
                addr,
                clients,
                duration_secs: duration,
                tick_hz,
                ramp_ms,
                snapback_threshold_m,
                discontinuity_threshold_m,
                ..StressConfig::default()
            };
            match run_stress_test(&cfg) {
                Ok(report) => {
                    if json {
                        println!("{}", report.to_json());
                    } else {
                        print!("{}", report.format_table());
                        println!("JSON: {}", report.to_json());
                    }
                    if report.passed() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn sign_resource(
    dir: &std::path::Path,
    key: &std::path::Path,
    version: Option<String>,
) -> Result<String, String> {
    let manifest_text = std::fs::read_to_string(dir.join("resource.toml"))
        .map_err(|e| format!("cannot read {}: {e}", dir.join("resource.toml").display()))?;
    let manifest = americasm_resources::parse_resource_toml(&manifest_text)
        .map_err(|e| format!("invalid resource.toml: {e}"))?;
    let version = version.unwrap_or_else(|| manifest.resource.version.to_string());
    let signer = americasm_proto::PlayerIdentity::load(key)
        .map_err(|e| format!("cannot load key file {}: {e}", key.display()))?;
    let tree = americasm_resources::bundle_tree::compute_bundle_tree_manifest_bytes(dir)
        .map_err(|e| format!("cannot hash the resource folder: {e}"))?;
    let sig = americasm_proto::sign_asi_bytes(&tree, "resource.toml", &version, &signer)
        .map_err(|e| format!("signing failed: {e}"))?;
    let out = dir.join("resource.toml.sig.json");
    sig.save_json(&out)
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Ok(format!(
        "SIGNED {} v{version} -> {}\npublic_key_hex={} (add it to resource_signing_pubkeys)",
        manifest.resource.name,
        out.display(),
        americasm_proto::encode_ed25519_pubkey_hex(&signer.verifying_key_bytes())
    ))
}

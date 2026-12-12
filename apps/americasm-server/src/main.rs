//! Dedicated headless N-player UDP server binary (`americasm-server.exe`).

mod supervisor;

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{BotMode, ServerProfile};
use americasm_server::{
    DEFAULT_ADMIN_TOKEN_FILE, LogRingLayer, OneSyncPopulationMode, Server, ServerCommand,
    ServerConfig, ServerVisibility, SetupWizardConfig, WorldPreset, derive_asset_http_bind,
    ensure_admin_token_file, format_port_forwarding_hint,
    format_startup_summary_card_with_asset_port, global_log_buffer, parse_bind_port,
    render_server_toml, resolve_default_db_path,
};
use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Parser)]
#[command(
    name = "americasm-server",
    about = "Dedicated headless N-player UDP multiplayer server for LARP"
)]
struct Cli {
    /// Run under a parent process for scheduled restarts and optional crash recovery.
    #[arg(long, conflicts_with = "init")]
    supervise: bool,

    #[arg(long, hide = true, requires = "supervise")]
    worker_crash_count: Option<u32>,

    #[arg(long, hide = true, requires = "worker_crash_count", default_value_t = 0)]
    worker_last_crash: u64,

    /// Path to optional TOML (`server.toml`) or resource-based CFG (`server.cfg`) config file.
    #[arg(long, default_value = "server.toml")]
    config: PathBuf,

    /// UDP bind address (`ip:port`), overrides `server.toml`.
    #[arg(long)]
    bind: Option<String>,

    /// Capacity tier profile (`standard` = 32 default, `high` = 64 default), overrides `server.toml`.
    #[arg(long)]
    profile: Option<ServerProfile>,

    /// Maximum concurrent players (1..=1024), overrides profile default and `server.toml`.
    #[arg(long)]
    max_players: Option<u16>,

    /// Server display name, overrides `server.toml`.
    #[arg(long)]
    name: Option<String>,

    /// Snapshot broadcast tick rate in Hz (5..=120), overrides `server.toml`.
    #[arg(long)]
    tick_rate: Option<u16>,

    /// Resource packages directory (resource-based `resources/`), overrides `server.toml`.
    #[arg(long)]
    resources_dir: Option<PathBuf>,

    /// Optional simulated remote player ("ghost bot") mode for solo testing (`mirror`, `orbit`, `crowd`).
    #[arg(long)]
    bot: Option<BotMode>,

    /// Optional RCON password (prefer `--rcon-password-file` or `LARP_RCON_PASSWORD` env var).
    #[arg(long)]
    rcon_password: Option<String>,

    /// Path to a file containing the RCON password.
    #[arg(long)]
    rcon_password_file: Option<PathBuf>,

    /// Optional TCP bind address for RCON (default `127.0.0.1:30121`).
    #[arg(long)]
    rcon_bind: Option<String>,

    /// Optional TCP bind address for HTTP/1.1 BLAKE3 asset delivery (e.g. `0.0.0.0:30122`).
    #[arg(long)]
    asset_http_bind: Option<String>,

    /// Optional bearer token enabling the loopback-default Admin REST API
    /// (prefer `--admin-api-token-file` or `LARP_ADMIN_API_TOKEN` env var).
    #[arg(long)]
    admin_api_token: Option<String>,

    /// Path to a file containing the Admin REST API bearer token.
    #[arg(long)]
    admin_api_token_file: Option<PathBuf>,

    /// Optional TCP bind address for the Admin REST API (default `127.0.0.1:30123`).
    #[arg(long)]
    admin_api_bind: Option<String>,

    /// Optional TCP bind address for the built-in localhost Web Admin Panel + `/setup` wizard
    /// (default `127.0.0.1:40120`; pass `""` or `"off"` to disable).
    #[arg(long)]
    web_panel_bind: Option<String>,

    /// Run guided first-run server setup (`server.toml` + `admin_token.txt`) and exit cleanly.
    #[arg(long, default_value_t = false)]
    init: bool,

    /// Select a starter for a new config (rp-starter, freeroam, blank-sandbox or custom).
    #[arg(long, requires = "init")]
    preset: Option<WorldPreset>,

    /// Never prompt on stdin (generate safe default `server.toml` + `admin_token.txt` automatically).
    #[arg(long, default_value_t = false)]
    non_interactive: bool,

    /// Optional resource-based master server list URL (e.g. `http://127.0.0.1:30130`).
    #[arg(long)]
    masterlist_url: Option<String>,

    /// Local development opt-in: grant automatic admin privileges to loopback UDP clients.
    #[arg(long, default_value_t = false)]
    dev_loopback_admin: bool,
}

fn main() -> Result<()> {
    init_logging();
    install_ctrlc_handler();

    let cli = Cli::parse();
    if cli.supervise && cli.worker_crash_count.is_none() {
        return supervisor::run(&cli.config);
    }

    if cli.init {
        run_init_setup(&cli)?;
        return Ok(());
    }

    let mut cfg = if cli.config.exists() {
        ServerConfig::load(&cli.config)
            .with_context(|| format!("failed to load {}", cli.config.display()))?
    } else if cli.config == Path::new("server.toml") && Path::new("server.cfg").exists() {
        ServerConfig::load(Path::new("server.cfg")).context("failed to load server.cfg")?
    } else if cli.config == Path::new("server.toml") {
        match americasm_server::config::write_default_server_toml(&cli.config) {
            Ok(true) => {
                let abs = std::env::current_dir()
                    .map(|d| d.join(&cli.config))
                    .unwrap_or_else(|_| cli.config.clone());
                tracing::info!(
                    path = %abs.display(),
                    "generated default server.toml on first launch (edit to customize visibility, world AI, and Lua scripts)"
                );
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    path = %cli.config.display(),
                    %err,
                    "could not auto-generate default server.toml; using built-in defaults"
                );
            }
        }
        if cli.config.exists() {
            ServerConfig::load(&cli.config)
                .with_context(|| format!("failed to load {}", cli.config.display()))?
        } else {
            ServerConfig::default()
        }
    } else {
        ServerConfig::default()
    };

    if let Some(bind) = cli.bind {
        let old_derived = derive_asset_http_bind(&cfg.bind);
        let was_default_asset = cfg
            .asset_http_bind
            .as_deref()
            .is_some_and(|a| a == old_derived || a == "0.0.0.0:30122");
        cfg.bind = bind;
        if cli.asset_http_bind.is_none() && was_default_asset {
            cfg.asset_http_bind = Some(derive_asset_http_bind(&cfg.bind));
        }
    }
    if let Some(profile) = cli.profile {
        cfg.profile = profile;
        if cli.max_players.is_none() {
            cfg.max_players = profile.default_max_players();
        }
    }
    if let Some(max_players) = cli.max_players {
        cfg.max_players = max_players;
    }
    if let Some(name) = cli.name {
        cfg.name = name;
    }
    if let Some(tick_rate) = cli.tick_rate {
        cfg.tick_rate_hz = tick_rate;
    }
    if let Some(resources_dir) = cli.resources_dir {
        cfg.resources_dir = resources_dir;
    }
    if let Some(bot) = cli.bot {
        cfg.initial_bot_mode = Some(bot);
    }
    if let Some(ref path) = cli.rcon_password_file {
        cfg.rcon_password =
            Some(read_secret_file(path).with_context(|| {
                format!("failed to read --rcon-password-file {}", path.display())
            })?);
    } else if let Some(pw) = cli.rcon_password {
        tracing::warn!(
            "passing --rcon-password on the CLI exposes secrets in process listings; prefer --rcon-password-file, server.cfg, or LARP_RCON_PASSWORD"
        );
        cfg.rcon_password = Some(pw);
    } else if cfg.rcon_password.is_none()
        && let Ok(env_pw) = std::env::var("AMERICASM_RCON_PASSWORD")
            .or_else(|_| std::env::var("LARP_RCON_PASSWORD"))
        && !env_pw.trim().is_empty()
    {
        cfg.rcon_password = Some(env_pw.trim().to_owned());
    }
    if let Some(rcon_bind) = cli.rcon_bind {
        cfg.rcon_bind = rcon_bind;
    }
    if let Some(asset_bind) = cli.asset_http_bind {
        let trimmed = asset_bind.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("disabled")
        {
            cfg.asset_http_bind = None;
        } else {
            cfg.asset_http_bind = Some(trimmed.to_owned());
        }
    }
    if let Some(ref path) = cli.admin_api_token_file {
        cfg.admin_api_token = Some(read_secret_file(path).with_context(|| {
            format!("failed to read --admin-api-token-file {}", path.display())
        })?);
    } else if let Some(tok) = cli.admin_api_token {
        tracing::warn!(
            "passing --admin-api-token on the CLI exposes secrets in process listings; prefer --admin-api-token-file, server.cfg, or LARP_ADMIN_API_TOKEN"
        );
        cfg.admin_api_token = Some(tok);
    } else if cfg.admin_api_token.is_none()
        && let Ok(env_tok) = std::env::var("AMERICASM_ADMIN_API_TOKEN")
            .or_else(|_| std::env::var("LARP_ADMIN_API_TOKEN"))
            .or_else(|_| std::env::var("CTA_ADMIN_API_TOKEN"))
        && !env_tok.trim().is_empty()
    {
        cfg.admin_api_token = Some(env_tok.trim().to_owned());
    }
    if let Some(api_bind) = cli.admin_api_bind {
        cfg.admin_api_bind = api_bind;
    }
    if let Some(panel_bind) = cli.web_panel_bind {
        let trimmed = panel_bind.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("disabled")
        {
            cfg.web_panel_bind = None;
        } else {
            cfg.web_panel_bind = Some(trimmed.to_owned());
        }
    }
    let mut token_file_used: Option<PathBuf> = cli.admin_api_token_file.clone();
    if cfg.web_panel_bind.is_some() && cfg.admin_api_token.is_none() {
        let default_tok_path = PathBuf::from(DEFAULT_ADMIN_TOKEN_FILE);
        match ensure_admin_token_file(&default_tok_path) {
            Ok((tok, created)) => {
                if created {
                    tracing::info!(
                        path = %default_tok_path.display(),
                        "generated strong random admin token for built-in localhost Web Admin Panel"
                    );
                }
                cfg.admin_api_token = Some(tok);
                token_file_used = Some(default_tok_path);
            }
            Err(err) => {
                tracing::warn!(
                    path = %default_tok_path.display(),
                    %err,
                    "could not create admin_token.txt; disabling built-in localhost Web Admin Panel"
                );
                cfg.web_panel_bind = None;
            }
        }
    }
    if let Some(url) = cli.masterlist_url {
        cfg.masterlist_url = Some(url);
    }
    if cli.dev_loopback_admin {
        cfg.allow_loopback_admin = true;
    }
    // Audit setup-01: if the server.cfg fallback was loaded, point the setup wizard at it (it
    // refuses to write .cfg files) instead of creating a server.toml that would shadow it.
    cfg.config_path = Some(
        if !cli.config.exists()
            && cli.config == Path::new("server.toml")
            && Path::new("server.cfg").exists()
        {
            PathBuf::from("server.cfg")
        } else {
            cli.config.clone()
        },
    );
    if cfg.db_path.is_none() {
        cfg.db_path = Some(resolve_default_db_path(Path::new(".")));
    }
    if cfg.bans_path.is_none() {
        cfg.bans_path = Some(PathBuf::from("bans.json"));
    }
    if cfg.characters_path.is_none() {
        cfg.characters_path = Some(PathBuf::from("characters.json"));
    }
    if cfg.economy_path.is_none() {
        cfg.economy_path = Some(PathBuf::from("economy.json"));
    }
    if cfg.admin_audit_path.is_none() {
        cfg.admin_audit_path = Some(PathBuf::from("admin_audit.jsonl"));
    }
    if cfg.server_key_path.is_none() {
        cfg.server_key_path = Some(PathBuf::from("server_identity.key"));
    }
    let configured_db_url = cfg.database_url.clone().or_else(|| {
        std::env::var("AMERICASM_DATABASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });
    cfg.sanitize();
    if let Some(raw) = configured_db_url.as_deref()
        && cfg.database_url.is_none()
    {
        // sanitize() drops an unparsable URL; never fall back to SQLite silently.
        let reason = americasm_server::storage_pg::StorageDsn::parse(raw)
            .err()
            .map_or_else(|| "invalid".to_owned(), |e| e.to_string());
        anyhow::bail!("database_url is not valid ({reason}); fix it or remove it to use SQLite");
    }

    let mut server = Server::bind(cfg).context("americasm-server failed to start")?;
    server.attach_log_buffer(global_log_buffer());
    let supervised = cli.worker_crash_count.is_some();
    if let Some(count) = cli.worker_crash_count {
        server.supervise(&cli.config, count, cli.worker_last_crash)?;
    }

    let panel_url = server.web_panel_addr().map(|addr| format!("http://{addr}"));
    let asset_port = server.asset_http_addr().map(|a| a.port());
    let summary_card = format_startup_summary_card_with_asset_port(
        &server.config().name,
        &server.local_addr().to_string(),
        asset_port,
        panel_url.as_deref(),
        token_file_used.as_deref(),
        server.config().db_path.as_deref(),
        server.resource_manager().catalog().running().len(),
        server.config().max_players,
        server.config().profile,
        server.config().onesync_population_mode,
    );
    let _ = writeln!(io::stdout(), "\n{summary_card}\n");

    tracing::info!(
        name = %server.config().name,
        addr = %server.local_addr(),
        server_id = %server.server_identity_id(),
        profile = %server.config().profile,
        max_players = server.config().max_players,
        tick_rate_hz = server.config().tick_rate_hz,
        bots = server.bot_count(),
        bans = server.ban_list().entries().len(),
        "americasm-server listening over LMP2 AEAD (type 'help' for console commands, Ctrl-C to stop)"
    );

    let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
    thread::Builder::new()
        .name("americasm-server-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match lock.read_line(&mut line) {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        if cmd_tx.send(line.clone()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if supervised {
                SHUTDOWN.store(true, Ordering::Relaxed);
            }
        })
        .context("failed to spawn stdin console thread")?;

    // Hybrid coarse-sleep + fine yield/spin pacer: sleep in 1 ms steps, spin only for the last
    // stretch before a tick so 25–30 Hz broadcast ticks keep sub-millisecond cadence.
    let sleep_margin = measured_sleep_margin();
    tracing::info!(
        sleep_margin_ms = sleep_margin.as_millis() as u64,
        "tick pacer ready"
    );
    let mut scheduled = false;
    while !SHUTDOWN.load(Ordering::Relaxed) {
        let now = Instant::now();
        server.step(now);
        if server.quit_requested() {
            SHUTDOWN.store(true, Ordering::Relaxed);
            break;
        }

        while let Ok(line) = cmd_rx.try_recv() {
            match ServerCommand::parse(&line) {
                Ok(Some(cmd)) => {
                    let (output, quit) = server.execute_command(cmd);
                    if !output.is_empty() {
                        let _ = writeln!(io::stdout(), "{output}");
                    }
                    if quit {
                        SHUTDOWN.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                Ok(None) => {}
                Err(_) if server.dispatch_console_script_command(&line) => {}
                Err(err) => {
                    let _ = writeln!(io::stdout(), "Error: {err}");
                }
            }
        }

        if supervised && !SHUTDOWN.load(Ordering::Relaxed) && server.restart_due(now) {
            scheduled = true;
            break;
        }

        // Pace to the server's own broadcast deadline. Far from it, sleep 1 ms and step again
        // (that step receives input). In the last `sleep_margin` before it, wait without
        // stepping: a step per spin iteration re-ran the whole server loop (eviction scans,
        // retransmit scans, HTTP and admin polls) thousands of times per tick while idle.
        let deadline = server.next_broadcast_at();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }
        if remaining > sleep_margin {
            thread::sleep(Duration::from_millis(1));
        } else {
            while Instant::now() < deadline && !SHUTDOWN.load(Ordering::Relaxed) {
                thread::yield_now();
                std::hint::spin_loop();
            }
        }
    }

    tracing::info!("shutting down americasm-server...");
    server.shutdown();
    if scheduled && !SHUTDOWN.load(Ordering::Relaxed) {
        drop(server);
        std::process::exit(americasm_server::server::maintenance::RESTART_EXIT);
    }
    Ok(())
}

/// How long before a tick the main loop stops sleeping and spins. With the high-resolution
/// timer (Windows 10 1803 and later, and every other OS) a 1 ms sleep takes about 1 ms; an older
/// Windows timer rounds it up to 15.6 ms and needs the long margin. A fixed 16 ms margin spun for
/// half of every 33 ms tick: 40% of a CPU core with one player (measured 2026-12-11).
fn measured_sleep_margin() -> Duration {
    let mut samples = [Duration::ZERO; 5];
    for sample in &mut samples {
        let started = Instant::now();
        thread::sleep(Duration::from_millis(1));
        *sample = started.elapsed();
    }
    sleep_margin_for(&mut samples)
}

/// The spin margin for these measured 1 ms sleeps (their median decides).
fn sleep_margin_for(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    let median = samples
        .get(samples.len() / 2)
        .copied()
        .unwrap_or(Duration::MAX);
    if median <= Duration::from_millis(4) {
        Duration::from_millis(2)
    } else {
        Duration::from_millis(16)
    }
}

fn read_secret_file(path: &Path) -> io::Result<String> {
    use std::io::Read;
    const MAX_SECRET_FILE_BYTES: usize = 4096;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take((MAX_SECRET_FILE_BYTES as u64) + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_SECRET_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "secret file exceeds 4096 bytes",
        ));
    }
    let text = std::str::from_utf8(&buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "secret file is not UTF-8"))?;
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "secret file is empty",
        ));
    }
    Ok(trimmed)
}

fn run_init_setup(cli: &Cli) -> Result<()> {
    let interactive = !cli.non_interactive && io::stdin().is_terminal();
    let mut setup = SetupWizardConfig::default();
    if let Some(preset) = cli.preset {
        setup.preset = preset;
    }
    if let Some(ref name) = cli.name {
        setup.name = name.clone();
    }
    if let Some(mp) = cli.max_players {
        setup.max_players = mp;
    }
    if let Some(ref bind) = cli.bind {
        setup.bind = bind.clone();
    }
    if let Some(ref panel) = cli.web_panel_bind {
        setup.web_panel_bind = panel.clone();
    }

    if interactive {
        let mut stdout = io::stdout();
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        let _ = writeln!(stdout, "\n=== AmericasM Guided Server Setup (--init) ===");

        let ask = |lock: &mut io::StdinLock<'_>,
                   stdout: &mut io::Stdout,
                   label: &str,
                   default: &str|
         -> String {
            let _ = write!(stdout, "{label} [{default}]: ");
            let _ = stdout.flush();
            let mut buf = String::new();
            if lock.read_line(&mut buf).is_ok() {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
            default.to_owned()
        };

        setup.name = ask(&mut lock, &mut stdout, "Server Name", &setup.name);
        let preset_in = ask(
            &mut lock,
            &mut stdout,
            "Preset (rp-starter / freeroam / blank-sandbox)",
            &setup.preset.to_string(),
        );
        if let Ok(p) = preset_in.parse::<WorldPreset>() {
            setup.preset = p;
        }
        let mp_in = ask(
            &mut lock,
            &mut stdout,
            "Max Players (1..1024)",
            &setup.max_players.to_string(),
        );
        if let Ok(n) = mp_in.parse::<u16>() {
            setup.max_players = n.clamp(1, 1024);
        }
        let vis_in = ask(
            &mut lock,
            &mut stdout,
            "Visibility (private / public / public-whitelisted)",
            &setup.visibility.to_string(),
        );
        if let Ok(v) = vis_in.parse::<ServerVisibility>() {
            setup.visibility = v;
        }
        setup.bind = ask(&mut lock, &mut stdout, "UDP Bind Address", &setup.bind);
        let os_in = ask(
            &mut lock,
            &mut stdout,
            "OneSync Population Mode (vehicles / full / off)",
            &setup.onesync_population_mode.to_string(),
        );
        if let Ok(m) = os_in.parse::<OneSyncPopulationMode>() {
            setup.onesync_population_mode = m;
        }
    }

    let toml_text = render_server_toml(&setup);
    if cli.preset.is_some() {
        let mut file = std::fs::File::create_new(&cli.config)
            .with_context(|| format!("--preset needs a new config path: {}", cli.config.display()))?;
        file.write_all(toml_text.as_bytes())
            .with_context(|| format!("failed to write {}", cli.config.display()))?;
    } else {
        std::fs::write(&cli.config, toml_text)
            .with_context(|| format!("failed to write {}", cli.config.display()))?;
    }
    let token_path = cli
        .config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join(DEFAULT_ADMIN_TOKEN_FILE))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ADMIN_TOKEN_FILE));
    let (_token, created) = ensure_admin_token_file(&token_path)
        .with_context(|| format!("failed to write {}", token_path.display()))?;

    let udp_port = parse_bind_port(&setup.bind, americasm_proto::DEFAULT_PORT);
    let asset_port = cli
        .asset_http_bind
        .as_deref()
        .map(|b| parse_bind_port(b, udp_port.saturating_add(2)))
        .unwrap_or_else(|| udp_port.saturating_add(2));
    let port_hint = format_port_forwarding_hint(udp_port, asset_port);

    let _ = writeln!(
        io::stdout(),
        "AmericasM setup complete:\n  Config : {}\n  Token  : {} ({})\n  Panel  : http://{}\n  {}\nRun `americasm-server` to start.",
        cli.config.display(),
        token_path.display(),
        if created { "generated" } else { "existing" },
        if setup.web_panel_bind.is_empty() {
            "disabled"
        } else {
            &setup.web_panel_bind
        },
        port_hint,
    );
    Ok(())
}

fn init_logging() {
    let filter = EnvFilter::try_from_env("AMERICASM_LOG")
        .or_else(|_| EnvFilter::try_from_env("LARP_LOG"))
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .with(LogRingLayer::new(global_log_buffer()))
        .try_init();
}

#[cfg(windows)]
fn install_ctrlc_handler() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
        SHUTDOWN.store(true, Ordering::Relaxed);
        1
    }

    // SAFETY: `handler` is a valid `PHANDLER_ROUTINE` touching only an `AtomicBool`.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(not(windows))]
fn install_ctrlc_handler() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    type SigHandler = extern "C" fn(i32);

    unsafe extern "C" {
        fn signal(sig: i32, handler: SigHandler) -> usize;
    }

    extern "C" fn handler(_sig: i32) {
        SHUTDOWN.store(true, Ordering::Relaxed);
    }

    // SAFETY: `handler` is async-signal-safe (only performs an atomic store to `SHUTDOWN`).
    unsafe {
        let _ = signal(SIGINT, handler);
        let _ = signal(SIGTERM, handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_spins_long_only_on_a_coarse_timer() {
        let ms = Duration::from_millis;
        // High-resolution timer: 1 ms sleeps take about 1 ms, one late outlier is ignored.
        let mut fine = [ms(1), ms(1), ms(2), ms(1), ms(15)];
        assert_eq!(sleep_margin_for(&mut fine), ms(2));
        // Old 15.6 ms timer quantum: keep the long spin so ticks stay on time.
        let mut coarse = [ms(15), ms(16), ms(15), ms(1), ms(16)];
        assert_eq!(sleep_margin_for(&mut coarse), ms(16));
        assert_eq!(sleep_margin_for(&mut []), ms(16));
    }
}

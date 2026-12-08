//! Dedicated headless N-player UDP server binary (`americasm-server.exe`).

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use americasm_proto::{BotMode, ServerProfile};
use americasm_server::{Server, ServerCommand, ServerConfig};
use tracing_subscriber::EnvFilter;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Parser)]
#[command(
    name = "americasm-server",
    about = "Dedicated headless N-player UDP multiplayer server for LARP"
)]
struct Cli {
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
        cfg.bind = bind;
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
        cfg.rcon_password = Some(
            read_secret_file(path)
                .with_context(|| format!("failed to read --rcon-password-file {}", path.display()))?,
        );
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
        cfg.asset_http_bind = Some(asset_bind);
    }
    if let Some(ref path) = cli.admin_api_token_file {
        cfg.admin_api_token = Some(
            read_secret_file(path)
                .with_context(|| format!("failed to read --admin-api-token-file {}", path.display()))?,
        );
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
    if let Some(url) = cli.masterlist_url {
        cfg.masterlist_url = Some(url);
    }
    if cli.dev_loopback_admin {
        cfg.allow_loopback_admin = true;
    }
    if cfg.db_path.is_none() {
        cfg.db_path = Some(PathBuf::from("cta_server.db"));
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
    cfg.sanitize();

    let mut server =
        Server::bind(cfg).context("failed to bind UDP socket for americasm-server")?;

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
        })
        .context("failed to spawn stdin console thread")?;

    // Hybrid coarse-sleep + fine yield/spin pacer eliminates Windows 15.6 ms timer quantization
    // so 25–30 Hz broadcast ticks fire with sub-millisecond cadence while servicing UDP packets!
    let tick_interval = server.tick_interval();
    let sleep_margin = if cfg!(windows) {
        Duration::from_millis(16)
    } else {
        Duration::from_millis(2)
    };
    let mut next_tick = Instant::now() + tick_interval;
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
                Err(err) => {
                    let _ = writeln!(io::stdout(), "Error: {err}");
                }
            }
        }

        let after = Instant::now();
        if after >= next_tick {
            next_tick += tick_interval;
            if after.saturating_duration_since(next_tick) > tick_interval * 2 {
                next_tick = after + tick_interval;
            }
            continue;
        }

        let remaining = next_tick.saturating_duration_since(after);
        if remaining > sleep_margin {
            thread::sleep(Duration::from_millis(1));
        } else {
            thread::yield_now();
            std::hint::spin_loop();
        }
    }

    tracing::info!("shutting down americasm-server...");
    server.shutdown();
    Ok(())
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

fn init_logging() {
    let filter = EnvFilter::try_from_env("AMERICASM_LOG")
        .or_else(|_| EnvFilter::try_from_env("LARP_LOG"))
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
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
fn install_ctrlc_handler() {}

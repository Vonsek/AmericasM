//! AmericasM Client Installer, Native Flat Industrial GUI Wizard, Signed Auto-Updater,
//! and Silent Launcher (`AmericasM-Setup.exe`).
//!
//! Zero Console Flash:
//! - Compiled with `#![cfg_attr(windows, windows_subsystem = "windows")]`.
//! - Double-clicking `AmericasM-Setup.exe` (zero args) opens the native Win32 Flat Industrial
//!   5-page Setup Wizard with ZERO console window.
//! - Running `AmericasM-Setup.exe --launch [--target <dir>]` opens the sleek `420x180` silent
//!   launcher splash, checks signed updates, and launches `larp.exe` with `LARP_MP=0`,
//!   `AMERICASM_MP=1`, `CTA_MP=1`, and isolated `data-mp\` — ZERO console window.
//! - Passing explicit CLI flags/subcommands (`--check-update`, `--update`, `install`, `uninstall`,
//!   `check-update`, `update`, `status`, `interactive`, `--help`, `--version`) attaches to the
//!   parent terminal console (unless stdout/stderr are already redirected pipes) so scripting works
//!   cleanly.

#![cfg_attr(windows, windows_subsystem = "windows")]
#![deny(unsafe_code)]

#[cfg(windows)]
mod gui;

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use americasm_installer::{
    AppDataLayout, InstallRequest, auto_detect_install_dirs,
    bootstrap_single_exe_appdata_with_registration, check_github_latest_release,
    check_update_from_url, cleanup_stale_old_files, default_saved_path_file,
    ensure_setup_exe_in_target, export_redacted_crash_bundle, inspect_appdata_status,
    inspect_install, install_verified, load_saved_install_path, parse_americasm_deep_link,
    perform_signed_github_update, read_appdata_launcher_config, read_installed_version,
    register_americasm_url_protocol_hkcu, resolve_release_pubkey, uninstall,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "AmericasM-Setup",
    version,
    about = "AmericasM verified client installer, uninstaller, signed auto-updater, and silent launcher"
)]
struct Cli {
    /// Launch AmericasM silently via the compact Flat Industrial splash (zero console window).
    #[arg(long, default_value_t = false)]
    launch: bool,

    /// Open the ultra-lightweight native Win32 Quick-Play Server Hub (zero console window).
    #[arg(long, default_value_t = false)]
    hub: bool,

    /// Handle an `americasm://connect/<host>[:<port>]` deep link and launch isolated MP with AMERICASM_SERVER.
    #[arg(long)]
    connect_uri: Option<String>,

    /// Bootstrap the canonical `%LOCALAPPDATA%\AmericasM\` single-EXE AppData layout,
    /// migrate legacy `data-mp\` user files read-only, persist target runtime dir, and register HKCU protocol.
    #[arg(long, default_value_t = false)]
    bootstrap_appdata: bool,

    /// Print the current status of the `%LOCALAPPDATA%\AmericasM\` single-EXE AppData layout.
    #[arg(long, default_value_t = false)]
    appdata_status: bool,

    /// Check GitHub Releases (https://api.github.com/repos/Vonsek/AmericasM/releases/latest) for updates.
    #[arg(long, default_value_t = false)]
    check_update: bool,

    /// Download, cryptographically verify (Ed25519 + BLAKE3), and atomically apply the latest signed GitHub release.
    #[arg(long, default_value_t = false)]
    update: bool,

    /// Host runtime installation directory (used with --launch, --check-update, --update, or automatic outdated-install upgrade).
    #[arg(long)]
    target: Option<PathBuf>,

    /// Expected 64-character lowercase hex Ed25519 release signing public key (optional override of pinned official key).
    #[arg(long)]
    pubkey: Option<String>,

    /// Override current installed version when running --check-update without --target.
    #[arg(long)]
    current_version: Option<String>,

    /// Force re-applying the latest signed release even if already up to date.
    #[arg(long, default_value_t = false)]
    force: bool,

    /// Export a redacted crash & diagnostics bundle from `<target>/data-mp/` into `<output_dir>` (never touches SP `data/`).
    #[arg(long)]
    export_crash_bundle: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch interactive terminal setup wizard.
    Interactive,

    /// Verify Ed25519 + BLAKE3 release signature and install AmericasM into a host runtime directory.
    Install {
        /// Host runtime installation directory (singleplayer data/ is never modified).
        #[arg(long)]
        target: PathBuf,
        /// Path to the release americasm.asi binary.
        #[arg(long)]
        asi: PathBuf,
        /// Path to the detached Ed25519 + BLAKE3 JSON sidecar (e.g. americasm.asi.sig.json).
        #[arg(long)]
        sig: PathBuf,
        /// Expected 64-character lowercase hex Ed25519 release signing public key.
        #[arg(long)]
        pubkey: String,
        /// Optional expected release version string to pin during verification.
        #[arg(long)]
        version: Option<String>,
    },

    /// Cleanly uninstall AmericasM without touching singleplayer data/.
    Uninstall {
        /// Host runtime installation directory.
        #[arg(long)]
        target: PathBuf,
        /// Also remove the isolated data-mp/ multiplayer cache and config directory.
        #[arg(long, default_value_t = false)]
        purge_data_mp: bool,
    },

    /// Check GitHub Releases (default) or a custom manifest URL for a newer AmericasM release.
    CheckUpdate {
        /// Optional legacy HTTP manifest URL (defaults to GitHub Releases HTTPS API).
        #[arg(long)]
        manifest_url: Option<String>,
        /// Optional host runtime directory to read americasm_version.txt from.
        #[arg(long)]
        target: Option<PathBuf>,
        /// Currently installed version string for comparison.
        #[arg(long)]
        current_version: Option<String>,
        /// Optional pinned 64-hex Ed25519 public key to enforce on a legacy manifest.
        #[arg(long)]
        pubkey: Option<String>,
    },

    /// Download, verify Ed25519 + BLAKE3 signatures, and atomically upgrade an existing install.
    Update {
        /// Host runtime installation directory.
        #[arg(long)]
        target: PathBuf,
        /// Optional 64-character hex Ed25519 release signing public key (defaults to pinned official key).
        #[arg(long)]
        pubkey: Option<String>,
        /// Force re-applying the latest signed release even if already up to date.
        #[arg(long, default_value_t = false)]
        force: bool,
    },

    /// Inspect installation health and optionally re-verify installed americasm.asi.
    Status {
        /// Host runtime installation directory.
        #[arg(long)]
        target: PathBuf,
        /// Optional 64-hex Ed25519 public key to verify the installed binary.
        #[arg(long)]
        pubkey: Option<String>,
    },
}

/// Returns `true` when raw CLI arguments indicate an explicit terminal CLI invocation
/// (as opposed to double-click zero-args GUI wizard or `--launch` silent GUI splash).
fn is_explicit_cli_invocation(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    if args.iter().any(|a| {
        a == "--launch"
            || a == "--hub"
            || a == "--connect-uri"
            || a.starts_with("--connect-uri=")
    }) {
        return false;
    }
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--check-update"
                | "--update"
                | "--bootstrap-appdata"
                | "--appdata-status"
                | "--export-crash-bundle"
                | "--target"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
                | "install"
                | "uninstall"
                | "check-update"
                | "update"
                | "status"
                | "interactive"
                | "help"
        ) || a.starts_with("--target=")
            || a.starts_with("--export-crash-bundle=")
    })
}

fn main() -> Result<()> {
    #[cfg(windows)]
    {
        let raw_args: Vec<String> = std::env::args().skip(1).collect();
        if is_explicit_cli_invocation(&raw_args) {
            gui::attach_parent_console_if_needed();
        }
    }

    let cli = Cli::parse();

    if cli.appdata_status && cli.command.is_none() {
        let layout = AppDataLayout::resolve()
            .context("unable to resolve %LOCALAPPDATA%\\AmericasM or AMERICASM_APPDATA_DIR")?;
        let st = inspect_appdata_status(&layout);
        println!("AppData root:         {}", st.layout.root.display());
        println!("AppData app_dir:      {}", st.layout.app_dir.display());
        println!("AppData data_mp_dir:  {}", st.layout.data_mp_dir.display());
        println!("AppData logs_dir:     {}", st.layout.logs_dir.display());
        println!("Initialized:          {}", st.initialized);
        println!("AmericasM.exe:        {}", st.app_exe_present);
        println!("data-mp/ present:     {}", st.data_mp_present);
        println!("data-mp/kvp/ present: {}", st.kvp_dir_present);
        println!("logs/ present:        {}", st.logs_dir_present);
        println!("known_servers.json:   {}", st.known_servers_present);
        println!("keybinds.json:        {}", st.keybinds_present);
        println!("identity.key:         {}", st.identity_key_present);
        println!("Portable mode env:    {}", st.portable_mode_env);
        if let Some(dir) = st.target_runtime_dir {
            println!("Target runtime dir:   {}", dir.display());
        } else {
            println!("Target runtime dir:   (unset)");
        }
        return Ok(());
    }

    if cli.bootstrap_appdata && cli.command.is_none() {
        let layout = AppDataLayout::resolve()
            .context("unable to resolve %LOCALAPPDATA%\\AmericasM or AMERICASM_APPDATA_DIR")?;
        let current_exe = std::env::current_exe().context("resolve current executable path")?;
        let target_dir = cli
            .target
            .clone()
            .or_else(|| {
                read_appdata_launcher_config(&layout)
                    .ok()
                    .and_then(|c| c.target_runtime_dir)
                    .filter(|d| d.is_dir())
            })
            .or_else(|| default_saved_path_file().and_then(|p| load_saved_install_path(&p)))
            .or_else(|| auto_detect_install_dirs().into_iter().next());
        let report = bootstrap_single_exe_appdata_with_registration(
            &current_exe,
            target_dir.as_deref(),
            &layout,
            true,
        )
        .context("bootstrap single-EXE AppData layout")?;
        println!("AmericasM single-EXE AppData bootstrap complete!");
        println!("  AppData root:       {}", report.layout.root.display());
        println!("  Executable:         {}", report.layout.app_exe_path().display());
        println!("  Copied exe:         {}", report.copied_exe);
        println!("  Skipped same exe:   {}", report.skipped_same_exe);
        println!("  Migrated files:     {:?}", report.migrated_files);
        if let Some(dir) = report.persisted_target_dir {
            println!("  Target runtime dir: {}", dir.display());
        }
        println!("  HKCU protocol reg:  {}", report.protocol_registered);
        println!("  Singleplayer data/: UNTOUCHED");
        return Ok(());
    }

    if let Some(uri) = cli.connect_uri.as_deref()
        && cli.command.is_none()
    {
        let raw_args: Vec<String> = std::env::args().skip(1).collect();
        americasm_installer::deeplink::protocol_handler_args_are_exact(&raw_args)
            .map_err(|e| anyhow::anyhow!("invalid americasm:// protocol launch: {e}"))?;
        let connect_target = parse_americasm_deep_link(uri)
            .map_err(|e| anyhow::anyhow!("invalid americasm:// deep link: {e}"))?;
        #[cfg(windows)]
        {
            return gui::run_silent_launcher_splash_with_server(
                None,
                None,
                Some(connect_target),
            );
        }
        #[cfg(not(windows))]
        {
            let _ = connect_target;
            anyhow::bail!("americasm:// deep link launcher (--connect-uri) requires Windows");
        }
    }

    if cli.hub && cli.command.is_none() {
        #[cfg(windows)]
        {
            return gui::run_quick_play_hub(cli.target);
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("Quick-Play Server Hub (--hub) requires Windows");
        }
    }

    if cli.launch && cli.command.is_none() {
        #[cfg(windows)]
        {
            return gui::run_silent_launcher_splash(cli.target, cli.pubkey);
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("silent GUI launcher (--launch) requires Windows");
        }
    }

    if let Some(output_dir) = cli.export_crash_bundle.as_deref()
        && cli.command.is_none()
    {
        let target = cli
            .target
            .clone()
            .or_else(|| default_saved_path_file().and_then(|p| load_saved_install_path(&p)))
            .context("--export-crash-bundle requires --target <dir> (or a saved install path)")?;
        let report = export_redacted_crash_bundle(&target, output_dir)
            .context("export redacted crash bundle")?;
        println!(
            "Exported redacted crash bundle: {} (files={}, redactions={}, bytes={})",
            report.bundle_path.display(),
            report.files_collected,
            report.redactions_applied,
            report.total_bytes
        );
        return Ok(());
    }

    if cli.check_update && cli.command.is_none() {
        return run_github_check_update(cli.target.as_deref(), cli.current_version.as_deref());
    }
    if cli.update && cli.command.is_none() {
        let target = cli
            .target
            .as_deref()
            .context("--update requires --target <dir>")?;
        let pubkey = resolve_release_pubkey(cli.pubkey.as_deref())
            .context("invalid Ed25519 release public key")?;
        return run_signed_update(target, &pubkey, cli.force);
    }

    // Automatic default mandatory upgrade when invoked with `--target <dir>` on an existing
    // installation (uses pinned official Ed25519 release key unless `--pubkey` overrides).
    if cli.command.is_none()
        && let Some(target) = cli.target.as_deref()
    {
        let _ = cleanup_stale_old_files(target);
        let pubkey = resolve_release_pubkey(cli.pubkey.as_deref())
            .context("invalid Ed25519 release public key")?;
        let st = inspect_install(target, None).context("inspect existing install")?;
        return run_signed_update(target, &pubkey, cli.force || !st.installed);
    }

    match cli.command {
        None => {
            #[cfg(windows)]
            {
                gui::run_setup_wizard(cli.pubkey, cli.force)
            }
            #[cfg(not(windows))]
            {
                run_zero_cli_setup_fallback(cli.pubkey.as_deref(), cli.force)
            }
        }
        Some(Commands::Interactive) => run_interactive_wizard(),
        Some(Commands::Install {
            target,
            asi,
            sig,
            pubkey,
            version,
        }) => {
            let _ = cleanup_stale_old_files(&target);
            let receipt = install_verified(&InstallRequest {
                target_dir: target.clone(),
                asi_path: asi,
                sig_path: sig,
                expected_pubkey_hex: pubkey,
                expected_version: version,
            })
            .context("verified installation failed")?;
            if let Ok(setup_exe) = ensure_setup_exe_in_target(&target) {
                let _ = register_americasm_url_protocol_hkcu(&setup_exe);
            }
            println!("AmericasM {} installed and verified!", receipt.version);
            println!("  Module:  {}", receipt.installed_asi_path.display());
            println!("  Sidecar: {}", receipt.installed_sig_path.display());
            println!("  Marker:  {}", receipt.marker_path.display());
            println!("  Data-MP: {}", receipt.data_mp_dir.display());
            println!("  BLAKE3:  {}", receipt.blake3_hex);
            println!("  Signer:  {}", receipt.signer_pubkey_hex);
            println!("  Singleplayer data/: UNTOUCHED");
            Ok(())
        }
        Some(Commands::Uninstall {
            target,
            purge_data_mp,
        }) => {
            let report = uninstall(&target, purge_data_mp).context("uninstall failed")?;
            println!("AmericasM uninstall complete for {}", target.display());
            println!("  Removed americasm.asi:   {}", report.removed_asi);
            println!("  Removed sidecar:      {}", report.removed_sig);
            println!("  Removed marker:       {}", report.removed_marker);
            println!("  Purged data-mp/:      {}", report.removed_data_mp);
            println!("  Singleplayer data/:   UNTOUCHED");
            Ok(())
        }
        Some(Commands::CheckUpdate {
            manifest_url,
            target,
            current_version,
            pubkey,
        }) => {
            if let Some(url) = manifest_url {
                let cur = current_version
                    .or_else(|| target.as_deref().map(read_installed_version))
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
                let res = check_update_from_url(&url, &cur, pubkey.as_deref())
                    .context("update check failed")?;
                println!("Current version: {}", res.current_version);
                println!("Latest version:  {}", res.latest_version);
                println!("Update available: {}", res.update_available);
                println!("Artifact:        {}", res.manifest.filename);
                println!("BLAKE3:          {}", res.manifest.blake3_hex);
                println!("Signer pubkey:   {}", res.manifest.signer_pubkey_hex);
                if let Some(dl) = &res.manifest.download_url {
                    println!("Download URL:    {dl}");
                }
                Ok(())
            } else {
                run_github_check_update(target.as_deref(), current_version.as_deref())
            }
        }
        Some(Commands::Update {
            target,
            pubkey,
            force,
        }) => {
            let resolved = resolve_release_pubkey(pubkey.as_deref())
                .context("invalid Ed25519 release public key")?;
            run_signed_update(&target, &resolved, force)
        }
        Some(Commands::Status { target, pubkey }) => {
            let _ = cleanup_stale_old_files(&target);
            let st = inspect_install(&target, pubkey.as_deref()).context("status check failed")?;
            println!("Target directory:   {}", target.display());
            println!("Installed:          {}", st.installed);
            println!("Marker present:     {}", st.marker_present);
            println!("data-mp/ present:   {}", st.data_mp_present);
            println!("SP data/ present:   {}", st.sp_data_present);
            if let Some(v) = st.version {
                println!("Version:            {v}");
            }
            if let Some(h) = st.blake3_hex {
                println!("Module BLAKE3:      {h}");
            }
            if let Some(valid) = st.signature_valid {
                println!("Signature valid:    {valid}");
            }
            Ok(())
        }
    }
}

fn run_github_check_update(target: Option<&Path>, current_override: Option<&str>) -> Result<()> {
    let cur = match current_override {
        Some(v) => v.to_owned(),
        None => target
            .map(read_installed_version)
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()),
    };
    let check = check_github_latest_release(&cur, None).context("GitHub release check failed")?;
    println!("Current version:  {}", check.current_version);
    println!(
        "Latest release:   {} ({})",
        check.latest_version, check.tag_name
    );
    println!("Update available: {}", check.update_available);
    println!("Release assets:   {}", check.release.assets.len());
    for asset in &check.release.assets {
        println!("  - {} -> {}", asset.name, asset.browser_download_url);
    }
    Ok(())
}

fn run_signed_update(target: &Path, pubkey: &str, force: bool) -> Result<()> {
    match perform_signed_github_update(target, pubkey, None, force)
        .context("mandatory signed auto-update failed")?
    {
        Some(rep) => {
            println!(
                "AmericasM upgraded: {} -> {}",
                rep.previous_version, rep.installed_version
            );
            println!("  Updated ASI:        {}", rep.updated_asi);
            println!("  Updated signatures: {}", rep.updated_signatures_toml);
            println!("  Updated Setup.exe:  {}", rep.updated_setup_exe);
            println!("  Module BLAKE3:      {}", rep.asi_blake3_hex);
            println!("  Singleplayer data/: UNTOUCHED");
        }
        None => {
            println!(
                "AmericasM is already up to date ({}).",
                read_installed_version(target)
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn run_zero_cli_setup_fallback(pubkey_override: Option<&str>, force: bool) -> Result<()> {
    use americasm_installer::{
        auto_detect_install_dirs, default_saved_path_file, load_saved_install_path,
        pick_folder_dialog, save_install_path, write_launcher_script,
    };

    let pubkey =
        resolve_release_pubkey(pubkey_override).context("invalid Ed25519 release public key")?;
    let state_file = default_saved_path_file();
    let saved_dir = state_file.as_deref().and_then(load_saved_install_path);
    let target_dir = if let Some(remembered) = saved_dir {
        remembered
    } else {
        let detected = auto_detect_install_dirs();
        let initial_hint = detected.first().map(PathBuf::as_path);
        let Some(picked) = pick_folder_dialog(initial_hint) else {
            println!("Setup cancelled — no files were modified.");
            return Ok(());
        };
        if let Some(ref sf) = state_file {
            let _ = save_install_path(sf, &picked);
        }
        picked
    };

    let _ = cleanup_stale_old_files(&target_dir);
    let st = inspect_install(&target_dir, None).context("inspect target directory")?;
    run_signed_update(&target_dir, &pubkey, !st.installed || force)?;
    let _ = write_launcher_script(&target_dir)?;
    Ok(())
}

fn run_interactive_wizard() -> Result<()> {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();

    writeln!(
        stdout,
        "===================================================="
    )?;
    writeln!(stdout, "  AmericasM Client Setup & Auto-Updater (v2.0.0)")?;
    writeln!(stdout, "  Ed25519 + BLAKE3 Verified · Isolated data-mp/")?;
    writeln!(
        stdout,
        "===================================================="
    )?;
    writeln!(stdout, "  [1] Install AmericasM (verified signature)")?;
    writeln!(stdout, "  [2] Check Installation Status")?;
    writeln!(stdout, "  [3] Uninstall AmericasM")?;
    writeln!(stdout, "  [4] Check for Updates")?;
    writeln!(stdout, "  [0] Exit")?;

    let choice = prompt_line(&mut reader, &mut stdout, "Select option [1]: ")?;
    let choice = if choice.is_empty() {
        "1"
    } else {
        choice.as_str()
    };

    match choice {
        "1" => {
            let target = PathBuf::from(prompt_required(
                &mut reader,
                &mut stdout,
                "Host runtime folder path: ",
            )?);
            let asi = PathBuf::from(prompt_required(
                &mut reader,
                &mut stdout,
                "Path to americasm.asi: ",
            )?);
            let default_sig = default_sidecar_for(&asi);
            let sig_in = prompt_line(
                &mut reader,
                &mut stdout,
                &format!("Path to signature sidecar [{}]: ", default_sig.display()),
            )?;
            let sig = if sig_in.is_empty() {
                default_sig
            } else {
                PathBuf::from(sig_in)
            };
            let pubkey = prompt_required(
                &mut reader,
                &mut stdout,
                "Expected Ed25519 release public key (64 hex chars): ",
            )?;
            let ver_in = prompt_line(
                &mut reader,
                &mut stdout,
                "Pin expected version (leave blank for any signed version): ",
            )?;
            let expected_version = if ver_in.is_empty() {
                None
            } else {
                Some(ver_in)
            };

            let receipt = install_verified(&InstallRequest {
                target_dir: target,
                asi_path: asi,
                sig_path: sig,
                expected_pubkey_hex: pubkey,
                expected_version,
            })
            .context("installation aborted — target directory was not modified")?;

            writeln!(stdout, "\nSUCCESS: Installed AmericasM {}", receipt.version)?;
            writeln!(
                stdout,
                "  Module:  {}",
                receipt.installed_asi_path.display()
            )?;
            writeln!(stdout, "  Marker:  {}", receipt.marker_path.display())?;
            writeln!(stdout, "  Data-MP: {}", receipt.data_mp_dir.display())?;
            writeln!(stdout, "  Singleplayer data/ was NOT modified.")?;
        }
        "2" => {
            let target = PathBuf::from(prompt_required(
                &mut reader,
                &mut stdout,
                "Host runtime folder path: ",
            )?);
            let pk = prompt_line(
                &mut reader,
                &mut stdout,
                "Optional Ed25519 pubkey hex to verify signature: ",
            )?;
            let st = inspect_install(&target, (!pk.is_empty()).then_some(pk.as_str()))?;
            writeln!(
                stdout,
                "Installed: {} | Marker: {} | data-mp/: {} | Version: {:?} | Sig valid: {:?}",
                st.installed, st.marker_present, st.data_mp_present, st.version, st.signature_valid
            )?;
        }
        "3" => {
            let target = PathBuf::from(prompt_required(
                &mut reader,
                &mut stdout,
                "Host runtime folder path to uninstall from: ",
            )?);
            let purge_in = prompt_line(
                &mut reader,
                &mut stdout,
                "Also delete isolated data-mp/ folder? [y/N]: ",
            )?;
            let purge = matches!(purge_in.to_ascii_lowercase().as_str(), "y" | "yes");
            let rep = uninstall(&target, purge)?;
            writeln!(
                stdout,
                "Uninstall complete (removed_asi={}, removed_marker={}, purged_data_mp={}). Singleplayer data/ untouched.",
                rep.removed_asi, rep.removed_marker, rep.removed_data_mp
            )?;
        }
        "4" => {
            let url = prompt_required(
                &mut reader,
                &mut stdout,
                "Update manifest URL (http:// or file://): ",
            )?;
            let cur = prompt_line(&mut reader, &mut stdout, "Current version [0.1.0]: ")?;
            let cur = if cur.is_empty() {
                "0.1.0"
            } else {
                cur.as_str()
            };
            let pk = prompt_line(&mut reader, &mut stdout, "Optional pinned pubkey hex: ")?;
            let res = check_update_from_url(&url, cur, (!pk.is_empty()).then_some(pk.as_str()))?;
            writeln!(
                stdout,
                "Latest: {} | Update available: {} | BLAKE3: {}",
                res.latest_version, res.update_available, res.manifest.blake3_hex
            )?;
        }
        _ => {
            writeln!(stdout, "Exiting setup.")?;
        }
    }
    Ok(())
}

fn default_sidecar_for(asi: &Path) -> PathBuf {
    let mut os = asi.as_os_str().to_os_string();
    os.push(".sig.json");
    PathBuf::from(os)
}

fn prompt_line<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
) -> io::Result<String> {
    write!(writer, "{prompt}")?;
    writer.flush()?;
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

fn prompt_required<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
) -> Result<String> {
    let val = prompt_line(reader, writer, prompt)?;
    if val.is_empty() {
        anyhow::bail!("required input was empty");
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::{Cli, is_explicit_cli_invocation};
    use clap::Parser;

    #[test]
    fn cli_console_attachment_classification() {
        assert!(!is_explicit_cli_invocation(&[]));
        assert!(!is_explicit_cli_invocation(&["--launch".to_owned()]));
        assert!(!is_explicit_cli_invocation(&["--hub".to_owned()]));
        assert!(!is_explicit_cli_invocation(&[
            "--hub".to_owned(),
            "--target".to_owned(),
            r"K:\Larp Game".to_owned()
        ]));
        assert!(!is_explicit_cli_invocation(&[
            "--launch".to_owned(),
            "--target".to_owned(),
            r"K:\Larp Game".to_owned()
        ]));
        assert!(is_explicit_cli_invocation(&["--help".to_owned()]));
        assert!(is_explicit_cli_invocation(&["--version".to_owned()]));
        assert!(is_explicit_cli_invocation(&["--check-update".to_owned()]));
        assert!(is_explicit_cli_invocation(&["--update".to_owned()]));
        assert!(is_explicit_cli_invocation(&[
            "--bootstrap-appdata".to_owned()
        ]));
        assert!(is_explicit_cli_invocation(&[
            "--appdata-status".to_owned()
        ]));
        assert!(is_explicit_cli_invocation(&["status".to_owned()]));
        assert!(is_explicit_cli_invocation(&["install".to_owned()]));
        assert!(is_explicit_cli_invocation(&["uninstall".to_owned()]));
    }

    #[test]
    fn cli_parses_hub_launch_and_connect_uri_flags() {
        let hub_cli = Cli::try_parse_from(["AmericasM-Setup", "--hub", "--target", r"K:\Larp Game"])
            .expect("parse --hub");
        assert!(hub_cli.hub);
        assert!(!hub_cli.launch);
        assert_eq!(
            hub_cli.target.as_deref(),
            Some(std::path::Path::new(r"K:\Larp Game"))
        );

        let launch_cli = Cli::try_parse_from(["AmericasM-Setup", "--launch"]).expect("parse --launch");
        assert!(launch_cli.launch);
        assert!(!launch_cli.hub);

        let uri_cli = Cli::try_parse_from([
            "AmericasM-Setup",
            "--connect-uri",
            "americasm://connect/127.0.0.1:30120",
        ])
        .expect("parse --connect-uri");
        assert_eq!(
            uri_cli.connect_uri.as_deref(),
            Some("americasm://connect/127.0.0.1:30120")
        );
        assert!(!uri_cli.hub);

        let boot_cli = Cli::try_parse_from([
            "AmericasM-Setup",
            "--bootstrap-appdata",
            "--target",
            r"K:\Larp Game",
        ])
        .expect("parse --bootstrap-appdata");
        assert!(boot_cli.bootstrap_appdata);
        assert!(!boot_cli.appdata_status);

        let status_cli =
            Cli::try_parse_from(["AmericasM-Setup", "--appdata-status"]).expect("parse --appdata-status");
        assert!(status_cli.appdata_status);
        assert!(!status_cli.bootstrap_appdata);
    }
}

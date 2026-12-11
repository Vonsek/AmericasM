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
    AppDataLayout, InstallRequest, auto_detect_install_dirs, backup_player_id,
    bootstrap_single_exe_appdata_with_registration, check_github_latest_release,
    check_update_from_url, cleanup_stale_old_files, default_saved_path_file,
    export_redacted_crash_bundle, inspect_appdata_status, inspect_install, install_verified,
    load_saved_install_path, parse_americasm_deep_link, perform_signed_github_update,
    player_id_key_path, program, read_appdata_launcher_config, read_installed_version,
    resolve_release_pubkey, restore_player_id, uninstall,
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

    /// Open Setup (install, update, repair or uninstall). `AmericasM-Setup.exe` does this without
    /// arguments; `AmericasM.exe` without arguments plays.
    #[arg(long, default_value_t = false)]
    setup: bool,

    /// Install the pass-through library (`americasm_proxy.dll`) beside the host program of
    /// `--target`, for hosts without a mod loader. The value is the path of that library.
    #[arg(long, value_name = "FILE")]
    install_proxy: Option<PathBuf>,

    /// Remove the pass-through library from `--target`.
    #[arg(long, default_value_t = false)]
    remove_proxy: bool,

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

    /// Copy this PC's player ID (the key your characters are saved under) into `<output_dir>`.
    #[arg(long)]
    backup_player_id: Option<PathBuf>,

    /// Use the player ID in `<file>` on this PC (the old one is kept beside it, never deleted).
    #[arg(long)]
    restore_player_id: Option<PathBuf>,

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

    /// Release tooling: write the signed delta patch from an earlier americasm.asi to the new one
    /// (`<out-dir>/americasm.asi.<old hash prefix>.amdpatch`), so Setup downloads only the changes.
    MakeDeltaPatch {
        #[arg(long)]
        old: PathBuf,
        #[arg(long)]
        new: PathBuf,
        /// Release Ed25519 key file (the key that signs the release files).
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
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
        a == "--launch" || a == "--hub" || a == "--connect-uri" || a.starts_with("--connect-uri=")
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
                | "--backup-player-id"
                | "--restore-player-id"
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
            || a.starts_with("--backup-player-id=")
            || a.starts_with("--restore-player-id=")
    })
}

fn main() -> Result<()> {
    // Started from a terminal or a script (output goes somewhere), not from Explorer or Settings.
    #[cfg(windows)]
    let has_console = {
        let raw_args: Vec<String> = std::env::args().skip(1).collect();
        is_explicit_cli_invocation(&raw_args) && gui::attach_parent_console_if_needed()
    };

    let cli = Cli::parse();
    #[cfg(windows)]
    gui::set_launch_pubkey_override(cli.pubkey.as_deref());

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
        println!(
            "  Executable:         {}",
            report.layout.app_exe_path().display()
        );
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
            return gui::run_silent_launcher_splash_with_server(None, None, Some(connect_target));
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

    if (cli.install_proxy.is_some() || cli.remove_proxy) && cli.command.is_none() {
        let Some(target) = cli.target.as_deref() else {
            anyhow::bail!("--install-proxy / --remove-proxy need --target <folder>");
        };
        if let Some(file) = cli.install_proxy.as_deref() {
            let bytes =
                std::fs::read(file).with_context(|| format!("read '{}'", file.display()))?;
            let dest = americasm_installer::install_load_proxy(target, &bytes)?;
            println!("Pass-through library installed: {}", dest.display());
        } else {
            for path in americasm_installer::remove_load_proxy(target)? {
                println!("Removed: {}", path.display());
            }
        }
        return Ok(());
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

    if cli.command.is_none() && (cli.backup_player_id.is_some() || cli.restore_player_id.is_some())
    {
        let target = cli
            .target
            .clone()
            .or_else(|| default_saved_path_file().and_then(|p| load_saved_install_path(&p)));
        let key = player_id_key_path(target.as_deref())
            .context("could not find where this PC keeps its player ID")?;
        if let Some(out_dir) = cli.backup_player_id.as_deref() {
            let file = backup_player_id(&key, out_dir).context("back up player ID")?;
            println!("Player ID saved to {}", file.display());
        }
        if let Some(src) = cli.restore_player_id.as_deref() {
            let done = restore_player_id(&key, src).context("restore player ID")?;
            println!("This PC now plays as {}", done.id);
            if let Some(old) = done.previous_saved_to {
                println!("The previous player ID was kept at {}", old.display());
            }
        }
        return Ok(());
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
        && !cli.setup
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
                // The program in the game folder plays when started without arguments (a
                // double-click on AmericasM.exe). Setup opens with `--setup`, under any other name
                // (the downloaded AmericasM-Setup.exe) and outside a game folder.
                let exe = std::env::current_exe().ok();
                if !cli.setup
                    && exe.as_deref().is_some_and(program::is_program_exe_name)
                    && let Some(own_folder) = exe.as_deref().and_then(program::own_install_folder)
                {
                    return gui::run_silent_launcher_splash(Some(own_folder), cli.pubkey);
                }
                gui::run_setup_wizard(cli.target, cli.pubkey, cli.force)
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
            let tidy = program::tidy_install(&target, true);
            if let Some(exe) = &tidy.program_exe {
                program::register_program(&target, exe);
            }
            // Shortcuts of an earlier version start the AmericasM-Setup.exe just removed.
            #[cfg(windows)]
            let _ = gui::refresh_own_shortcuts(&target);
            println!("AmericasM {} installed and verified!", receipt.version);
            println!("  Module:  {}", receipt.installed_asi_path.display());
            println!("  Sidecar: {}", receipt.installed_sig_path.display());
            println!("  Marker:  {}", receipt.marker_path.display());
            println!("  Data-MP: {}", receipt.data_mp_dir.display());
            println!("  BLAKE3:  {}", receipt.blake3_hex);
            println!("  Signer:  {}", receipt.signer_pubkey_hex);
            if receipt.installed_profile {
                println!("  Profile: americasm-signatures.toml (verified)");
            }
            println!("  Singleplayer data/: UNTOUCHED");
            Ok(())
        }
        Some(Commands::MakeDeltaPatch {
            old,
            new,
            key,
            out_dir,
        }) => {
            match americasm_installer::write_release_delta_patch(&old, &new, &key, &out_dir)
                .map_err(anyhow::Error::msg)?
            {
                Some((path, len)) => println!("PATCH {} ({len} bytes)", path.display()),
                None => println!("SKIPPED: the patch is not much smaller than the full file"),
            }
            Ok(())
        }
        Some(Commands::Uninstall {
            target,
            purge_data_mp,
        }) => {
            // From Installed apps (no console): Setup opens with Uninstall chosen.
            #[cfg(windows)]
            if !has_console {
                return gui::run_uninstall_wizard(target);
            }
            let report = uninstall(&target, purge_data_mp).context("uninstall failed")?;
            let _ = program::remove_after_exit(&report.pending_after_exit);
            for path in &report.kept_modified {
                println!("  Kept (changed since install): {}", path.display());
            }
            if !report.failed.is_empty() {
                for path in &report.failed {
                    eprintln!("  Could not remove: {}", path.display());
                }
                anyhow::bail!(
                    "uninstall could not remove {} file(s) (in use?); close the game and run it again",
                    report.failed.len()
                );
            }
            #[cfg(windows)]
            gui::remove_user_shortcuts(&target);
            let (entry_removed, _) = program::remove_registry_entries(&target);
            println!("AmericasM uninstall complete for {}", target.display());
            println!("  Removed americasm.asi:   {}", report.removed_asi);
            println!("  Removed sidecar:      {}", report.removed_sig);
            println!("  Removed marker:       {}", report.removed_marker);
            println!("  Purged data-mp/:      {}", report.removed_data_mp);
            println!(
                "  Installed apps entry: {}",
                if entry_removed {
                    "removed"
                } else {
                    "none for this folder"
                }
            );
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
            // With a key: the same check that runs before every launch (every file the game
            // loads against its signature). A failure is an error exit.
            if let Some(pk) = pubkey.as_deref()
                && st.installed
            {
                match americasm_installer::verify_installed_release(&target, pk) {
                    Ok(v) => println!("Launch check:       ok (version {v})"),
                    Err(e) => {
                        println!("Launch check:       FAILED");
                        anyhow::bail!("{e}");
                    }
                }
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
    let outcome = perform_signed_github_update(target, pubkey, None, force)
        .context("mandatory signed auto-update failed")?;
    let tidy = program::tidy_install(target, true);
    if let Some(exe) = &tidy.program_exe {
        program::register_program(target, exe);
    }
    // Shortcuts of an earlier version start the AmericasM-Setup.exe just removed.
    #[cfg(windows)]
    let _ = gui::refresh_own_shortcuts(target);
    match outcome {
        Some(rep) => {
            println!(
                "AmericasM upgraded: {} -> {}",
                rep.previous_version, rep.installed_version
            );
            println!("  Updated ASI:        {}", rep.updated_asi);
            println!("  Updated signatures: {}", rep.updated_signatures_toml);
            println!("  Updated program:    {}", rep.updated_setup_exe);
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
        pick_folder_dialog, save_install_path,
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
    writeln!(
        stdout,
        "  AmericasM Client Setup & Auto-Updater (v{})",
        env!("CARGO_PKG_VERSION")
    )?;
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
                "Uninstall complete (removed_asi={}, removed_marker={}, purged_data_mp={}, kept_changed={}, failed={:?}). Singleplayer data/ untouched.",
                rep.removed_asi,
                rep.removed_marker,
                rep.removed_data_mp,
                rep.kept_modified.len(),
                rep.failed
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
        assert!(is_explicit_cli_invocation(&["--appdata-status".to_owned()]));
        assert!(is_explicit_cli_invocation(&["status".to_owned()]));
        assert!(is_explicit_cli_invocation(&["install".to_owned()]));
        assert!(is_explicit_cli_invocation(&["uninstall".to_owned()]));
    }

    #[test]
    fn cli_parses_hub_launch_and_connect_uri_flags() {
        let hub_cli =
            Cli::try_parse_from(["AmericasM-Setup", "--hub", "--target", r"K:\Larp Game"])
                .expect("parse --hub");
        assert!(hub_cli.hub);
        assert!(!hub_cli.launch);
        assert_eq!(
            hub_cli.target.as_deref(),
            Some(std::path::Path::new(r"K:\Larp Game"))
        );

        let launch_cli =
            Cli::try_parse_from(["AmericasM-Setup", "--launch"]).expect("parse --launch");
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

        let status_cli = Cli::try_parse_from(["AmericasM-Setup", "--appdata-status"])
            .expect("parse --appdata-status");
        assert!(status_cli.appdata_status);
        assert!(!status_cli.bootstrap_appdata);
    }
}

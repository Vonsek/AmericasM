//! AmericasM Client Installer & Signed Auto-Updater (`AmericasM-Setup.exe`).
//!
//! Supports interactive guided setup, automatic signed upgrade on outdated installs,
//! top-level flags (`--check-update`, `--update`), and scripted CLI subcommands:
//! - `--check-update [--target <dir>] [--current-version <ver>]`
//! - `--update --target <dir> --pubkey <hex> [--force]`
//! - `install --target <dir> --asi <path> --sig <path> --pubkey <hex> [--version <ver>]`
//! - `uninstall --target <dir> [--purge-data-mp]`
//! - `check-update [--manifest-url <url>] [--target <dir>] [--current-version <ver>] [--pubkey <hex>]`
//! - `update --target <dir> --pubkey <hex> [--force]`
//! - `status --target <dir> [--pubkey <hex>]`

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use americasm_installer::{
    InstallRequest, auto_detect_install_dirs, check_github_latest_release, check_update_from_url,
    cleanup_stale_old_files, default_saved_path_file, inspect_install, install_verified,
    load_saved_install_path, perform_signed_github_update, pick_folder_dialog,
    read_installed_version, resolve_release_pubkey, save_install_path, uninstall,
    write_launcher_script,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "AmericasM-Setup",
    version,
    about = "AmericasM verified client installer, uninstaller, and signed auto-updater"
)]
struct Cli {
    /// Check GitHub Releases (https://api.github.com/repos/Vonsek/AmericasM/releases/latest) for updates.
    #[arg(long, default_value_t = false)]
    check_update: bool,

    /// Download, cryptographically verify (Ed25519 + BLAKE3), and atomically apply the latest signed GitHub release.
    #[arg(long, default_value_t = false)]
    update: bool,

    /// Host runtime installation directory (used with --check-update, --update, or automatic outdated-install upgrade).
    #[arg(long)]
    target: Option<PathBuf>,

    /// Expected 64-character lowercase hex Ed25519 release signing public key (required for signed --update).
    #[arg(long)]
    pubkey: Option<String>,

    /// Override current installed version when running --check-update without --target.
    #[arg(long)]
    current_version: Option<String>,

    /// Force re-applying the latest signed release even if already up to date.
    #[arg(long, default_value_t = false)]
    force: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch interactive guided setup wizard.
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

fn main() -> Result<()> {
    let cli = Cli::parse();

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
        None => run_zero_cli_setup(cli.pubkey.as_deref(), cli.force),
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
                target_dir: target,
                asi_path: asi,
                sig_path: sig,
                expected_pubkey_hex: pubkey,
                expected_version: version,
            })
            .context("verified installation failed")?;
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

/// Zero-CLI double-click setup & auto-update flow:
/// 1. Checks `%LOCALAPPDATA%\AmericasM\install_path.txt` — if found, auto-updates with 0 prompts!
/// 2. Otherwise runs bounded shallow auto-detection and opens the native Windows Folder Picker
///    pre-seeded to the best detected candidate so the player picks their folder in 1 click.
/// 3. Saves the chosen path, downloads & verifies Ed25519 + BLAKE3 release from `Vonsek/AmericasM`
///    using the built-in pinned key (overridable via `--pubkey`), and creates `Play-AmericasM.cmd`.
fn run_zero_cli_setup(pubkey_override: Option<&str>, force: bool) -> Result<()> {
    let pubkey =
        resolve_release_pubkey(pubkey_override).context("invalid Ed25519 release public key")?;
    let state_file = default_saved_path_file();

    let saved_dir = state_file.as_deref().and_then(load_saved_install_path);

    let target_dir = if let Some(remembered) = saved_dir {
        println!(
            "AmericasM: Using remembered install folder: {}",
            remembered.display()
        );
        remembered
    } else {
        println!("AmericasM Setup — Ed25519 + BLAKE3 Verified Installer & Auto-Updater");
        let detected = auto_detect_install_dirs();
        let initial_hint = detected.first().map(PathBuf::as_path);
        if let Some(hint) = initial_hint {
            println!("Detected game / build folder: {}", hint.display());
        }
        println!("Select your game / build folder for AmericasM...");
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
    let need_install = !st.installed || force;
    run_signed_update(&target_dir, &pubkey, need_install)?;
    let launcher = write_launcher_script(&target_dir).context("write Play-AmericasM.cmd")?;
    println!("  Launcher:           {}", launcher.display());
    println!("  Singleplayer data/: UNTOUCHED");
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
    writeln!(stdout, "  AmericasM Client Setup & Auto-Updater (v0.1.0)")?;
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

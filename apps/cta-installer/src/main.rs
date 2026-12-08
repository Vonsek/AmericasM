//! AmericasM Client Installer & Auto-Updater (`AmericasM-Setup.exe`).
//!
//! Supports both an interactive guided setup mode (no arguments) and scripted CLI commands:
//! - `install --target <dir> --asi <path> --sig <path> --pubkey <hex> [--version <ver>]`
//! - `uninstall --target <dir> [--purge-data-mp]`
//! - `check-update --manifest-url <url> [--current-version <ver>] [--pubkey <hex>]`
//! - `status --target <dir> [--pubkey <hex>]`

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use cta_installer::{
    InstallRequest, check_update_from_url, inspect_install, install_verified, uninstall,
};

#[derive(Debug, Parser)]
#[command(
    name = "AmericasM-Setup",
    version,
    about = "AmericasM verified client installer, uninstaller, and auto-updater"
)]
struct Cli {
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
        /// Path to the release cta_mp.asi binary.
        #[arg(long)]
        asi: PathBuf,
        /// Path to the detached Ed25519 + BLAKE3 JSON sidecar (e.g. cta_mp.asi.sig.json).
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

    /// Check an update manifest URL for a newer AmericasM release.
    CheckUpdate {
        /// HTTP or file:// URL returning the signed release manifest JSON.
        #[arg(long)]
        manifest_url: String,
        /// Currently installed version string for comparison.
        #[arg(long, default_value = "0.1.0")]
        current_version: String,
        /// Optional pinned 64-hex Ed25519 public key to enforce on the manifest.
        #[arg(long)]
        pubkey: Option<String>,
    },

    /// Inspect installation health and optionally re-verify installed cta_mp.asi.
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
    match cli.command {
        None | Some(Commands::Interactive) => run_interactive_wizard(),
        Some(Commands::Install {
            target,
            asi,
            sig,
            pubkey,
            version,
        }) => {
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
            println!("  Removed cta_mp.asi:   {}", report.removed_asi);
            println!("  Removed sidecar:      {}", report.removed_sig);
            println!("  Removed marker:       {}", report.removed_marker);
            println!("  Purged data-mp/:      {}", report.removed_data_mp);
            println!("  Singleplayer data/:   UNTOUCHED");
            Ok(())
        }
        Some(Commands::CheckUpdate {
            manifest_url,
            current_version,
            pubkey,
        }) => {
            let res = check_update_from_url(&manifest_url, &current_version, pubkey.as_deref())
                .context("update check failed")?;
            println!("Current version: {}", res.current_version);
            println!("Latest version:  {}", res.latest_version);
            println!("Update available: {}", res.update_available);
            println!("Artifact:        {}", res.manifest.filename);
            println!("BLAKE3:          {}", res.manifest.blake3_hex);
            println!("Signer pubkey:   {}", res.manifest.signer_pubkey_hex);
            if let Some(url) = &res.manifest.download_url {
                println!("Download URL:    {url}");
            }
            Ok(())
        }
        Some(Commands::Status { target, pubkey }) => {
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

fn run_interactive_wizard() -> Result<()> {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();

    writeln!(stdout, "====================================================")?;
    writeln!(stdout, "  AmericasM Client Setup & Auto-Updater (v0.1.0)")?;
    writeln!(stdout, "  Ed25519 + BLAKE3 Verified · Isolated data-mp/")?;
    writeln!(stdout, "====================================================")?;
    writeln!(stdout, "  [1] Install AmericasM (verified signature)")?;
    writeln!(stdout, "  [2] Check Installation Status")?;
    writeln!(stdout, "  [3] Uninstall AmericasM")?;
    writeln!(stdout, "  [4] Check for Updates")?;
    writeln!(stdout, "  [0] Exit")?;

    let choice = prompt_line(&mut reader, &mut stdout, "Select option [1]: ")?;
    let choice = if choice.is_empty() { "1" } else { choice.as_str() };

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
                "Path to cta_mp.asi: ",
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
            writeln!(stdout, "  Module:  {}", receipt.installed_asi_path.display())?;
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
            let cur = if cur.is_empty() { "0.1.0" } else { cur.as_str() };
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

fn prompt_line<R: BufRead, W: Write>(reader: &mut R, writer: &mut W, prompt: &str) -> io::Result<String> {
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

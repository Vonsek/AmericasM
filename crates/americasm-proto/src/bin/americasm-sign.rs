//! Release signing and verification CLI for detached Ed25519 + BLAKE3 `.asi` sidecars.
//!
//! Subcommands:
//! - `americasm-sign keygen [--out <keyfile>] [--force]`
//! - `americasm-sign sign <file> --key <keyfile> --version <ver> [--out <sigfile>]`
//! - `americasm-sign verify <file> --sig <sigfile> --pubkey <hex> [--version <ver>]`

#![forbid(unsafe_code)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use americasm_proto::{
    AsiReleaseSignature, PlayerIdentity, decode_ed25519_pubkey_hex, encode_ed25519_pubkey_hex,
    sign_asi_file, verify_asi_file_with_sidecar,
};

const USAGE: &str = "\
Usage:
  americasm-sign keygen [--out <keyfile>] [--force]
  americasm-sign sign <file> --key <keyfile> --version <ver> [--out <sigfile>]
  americasm-sign verify <file> --sig <sigfile> --pubkey <hex> [--version <ver>]";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run_cli(&args) {
        Ok(msg) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli(args: &[String]) -> Result<String, String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(USAGE.to_owned());
    };
    match cmd {
        "keygen" => cmd_keygen(&args[1..]),
        "sign" => cmd_sign(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "-h" | "--help" | "help" => Ok(USAGE.to_owned()),
        other => Err(format!("unknown subcommand '{other}'\n{USAGE}")),
    }
}

fn cmd_keygen(args: &[String]) -> Result<String, String> {
    let mut out_path: Option<PathBuf> = None;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                let val = next_arg(args, &mut i, "--out")?;
                out_path = Some(PathBuf::from(val));
            }
            "--force" => {
                force = true;
            }
            other => {
                return Err(format!("unexpected argument '{other}' for keygen\n{USAGE}"));
            }
        }
        i += 1;
    }

    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("OS CSPRNG failure: {e}"))?;
    let identity = PlayerIdentity::from_secret_bytes(seed);
    let pubkey_hex = encode_ed25519_pubkey_hex(&identity.verifying_key_bytes());

    if let Some(path) = out_path {
        if path.exists() && !force {
            return Err(format!(
                "refusing to overwrite existing key file '{}' (pass --force to overwrite)",
                path.display()
            ));
        }
        identity
            .save(&path)
            .map_err(|e| format!("failed saving key file '{}': {e}", path.display()))?;
        Ok(format!(
            "Generated release signing key: {}\npublic_key_hex={pubkey_hex}\nidentity_id={}",
            path.display(),
            identity.id()
        ))
    } else {
        let secret_hex = encode_hex_32(&seed);
        Ok(format!(
            "secret_key_hex={secret_hex}\npublic_key_hex={pubkey_hex}\nidentity_id={}",
            identity.id()
        ))
    }
}

fn cmd_sign(args: &[String]) -> Result<String, String> {
    let mut file_path: Option<PathBuf> = None;
    let mut key_path: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--key" => {
                let val = next_arg(args, &mut i, "--key")?;
                key_path = Some(PathBuf::from(val));
            }
            "--version" => {
                let val = next_arg(args, &mut i, "--version")?;
                version = Some(val.to_owned());
            }
            "--out" => {
                let val = next_arg(args, &mut i, "--out")?;
                out_path = Some(PathBuf::from(val));
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option '{flag}' for sign\n{USAGE}"));
            }
            positional => {
                if file_path.is_some() {
                    return Err(format!(
                        "unexpected extra positional argument '{positional}'\n{USAGE}"
                    ));
                }
                file_path = Some(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    let file_path = file_path.ok_or_else(|| format!("missing <file> argument\n{USAGE}"))?;
    let key_path = key_path.ok_or_else(|| format!("missing required --key <keyfile>\n{USAGE}"))?;
    let version = version.ok_or_else(|| format!("missing required --version <ver>\n{USAGE}"))?;

    let signer = PlayerIdentity::load(&key_path)
        .map_err(|e| format!("failed loading signing key '{}': {e}", key_path.display()))?;
    let sig = sign_asi_file(&file_path, &version, &signer)
        .map_err(|e| format!("failed signing '{}': {e}", file_path.display()))?;
    let sidecar = out_path.unwrap_or_else(|| AsiReleaseSignature::default_sidecar_path(&file_path));
    sig.save_json(&sidecar)
        .map_err(|e| format!("failed writing sidecar '{}': {e}", sidecar.display()))?;

    Ok(format!(
        "Signed {} v{} -> {}\nblake3_hex={}\nsigner_pubkey_hex={}",
        sig.filename,
        sig.version,
        sidecar.display(),
        sig.blake3_hex,
        sig.signer_pubkey_hex
    ))
}

fn cmd_verify(args: &[String]) -> Result<String, String> {
    let mut file_path: Option<PathBuf> = None;
    let mut sig_path: Option<PathBuf> = None;
    let mut pubkey_hex: Option<String> = None;
    let mut expected_version: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sig" => {
                let val = next_arg(args, &mut i, "--sig")?;
                sig_path = Some(PathBuf::from(val));
            }
            "--pubkey" => {
                let val = next_arg(args, &mut i, "--pubkey")?;
                pubkey_hex = Some(val.to_owned());
            }
            "--version" => {
                let val = next_arg(args, &mut i, "--version")?;
                expected_version = Some(val.to_owned());
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option '{flag}' for verify\n{USAGE}"));
            }
            positional => {
                if file_path.is_some() {
                    return Err(format!(
                        "unexpected extra positional argument '{positional}'\n{USAGE}"
                    ));
                }
                file_path = Some(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    let file_path = file_path.ok_or_else(|| format!("missing <file> argument\n{USAGE}"))?;
    let pubkey_hex =
        pubkey_hex.ok_or_else(|| format!("missing required --pubkey <hex>\n{USAGE}"))?;
    let expected_pubkey = decode_ed25519_pubkey_hex(&pubkey_hex)
        .ok_or_else(|| "invalid --pubkey (expected 64 hex characters)".to_owned())?;

    let sidecar_ref: Option<&Path> = sig_path.as_deref();
    let verified = verify_asi_file_with_sidecar(
        &file_path,
        sidecar_ref,
        expected_version.as_deref(),
        &expected_pubkey,
    )
    .map_err(|e| format!("verification failed for '{}': {e}", file_path.display()))?;

    Ok(format!(
        "OK: verified {} v{} (blake3={}, signer={})",
        verified.filename, verified.version, verified.blake3_hex, verified.signer_pubkey_hex
    ))
}

fn next_arg<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}\n{USAGE}"))
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn cli_keygen_sign_verify_and_reject_tamper() {
        let mut rnd = [0u8; 4];
        getrandom::fill(&mut rnd).unwrap();
        let dir = env::temp_dir().join(format!(
            "americasm-sign-cli-test-{}-{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3]
        ));
        fs::create_dir_all(&dir).unwrap();

        let key_path = dir.join("release.key");
        let asi_path = dir.join("americasm.asi");
        let sig_path = dir.join("americasm.asi.sig.json");
        fs::write(&asi_path, b"MZ\x90\x00cli-end-to-end-asi-payload").unwrap();

        // 1. Keygen writes keyfile and prints public_key_hex.
        let key_str = key_path.to_str().unwrap();
        let out = run_cli(&sv(&["keygen", "--out", key_str])).expect("keygen succeeds");
        let pubkey_hex = out
            .lines()
            .find_map(|l| l.strip_prefix("public_key_hex="))
            .expect("public_key_hex printed")
            .to_owned();
        assert_eq!(pubkey_hex.len(), 64);

        // Refuses overwrite without --force.
        assert!(run_cli(&sv(&["keygen", "--out", key_str])).is_err());

        // 2. Sign generates default americasm.asi.sig.json sidecar.
        let asi_str = asi_path.to_str().unwrap();
        let sig_str = sig_path.to_str().unwrap();
        let sign_out = run_cli(&sv(&[
            "sign",
            asi_str,
            "--key",
            key_str,
            "--version",
            "1.4.0",
        ]))
        .expect("sign succeeds");
        assert!(sign_out.contains("Signed americasm.asi v1.4.0"));
        assert!(sig_path.exists());

        // 3. Verify passes with matching pubkey and version.
        let verify_out = run_cli(&sv(&[
            "verify",
            asi_str,
            "--sig",
            sig_str,
            "--pubkey",
            &pubkey_hex,
            "--version",
            "1.4.0",
        ]))
        .expect("verify succeeds");
        assert!(verify_out.starts_with("OK: verified americasm.asi v1.4.0"));

        // 4. Wrong version rejected.
        assert!(
            run_cli(&sv(&[
                "verify",
                asi_str,
                "--sig",
                sig_str,
                "--pubkey",
                &pubkey_hex,
                "--version",
                "1.4.1",
            ]))
            .is_err()
        );

        // 5. Wrong pubkey rejected.
        let other = PlayerIdentity::from_secret_bytes([0x99; 32]);
        let wrong_pk = encode_ed25519_pubkey_hex(&other.verifying_key_bytes());
        assert!(
            run_cli(&sv(&[
                "verify",
                asi_str,
                "--sig",
                sig_str,
                "--pubkey",
                &wrong_pk,
            ]))
            .is_err()
        );

        // 6. 1-bit tamper on disk rejected.
        let mut bytes = fs::read(&asi_path).unwrap();
        bytes[5] ^= 0x01;
        fs::write(&asi_path, &bytes).unwrap();
        assert!(
            run_cli(&sv(&[
                "verify",
                asi_str,
                "--sig",
                sig_str,
                "--pubkey",
                &pubkey_hex,
            ]))
            .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

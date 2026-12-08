use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/americasm.ico");
    println!("cargo:rerun-if-changed=assets/americasm-setup.manifest");
    println!("cargo:rerun-if-changed=assets/americasm-setup.rc");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = manifest_dir.join("assets").join("americasm-setup.rc");
    let res_path = out_dir.join("americasm-setup.res");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".to_owned());

    if target_env == "msvc" {
        let rc_exe = find_rc_exe(&target_arch).unwrap_or_else(|| PathBuf::from("rc.exe"));
        let status = Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status();
        match status {
            Ok(s) if s.success() => {
                println!(
                    "cargo:rustc-link-arg-bin=AmericasM-Setup={}",
                    res_path.display()
                );
            }
            Ok(s) => {
                panic!(
                    "Windows resource compiler '{}' failed with status {s}",
                    rc_exe.display()
                );
            }
            Err(err) => {
                panic!(
                    "failed to invoke Windows resource compiler '{}': {err}",
                    rc_exe.display()
                );
            }
        }
    } else if let Some(windres) = find_windres(&target_arch) {
        let status = Command::new(&windres)
            .arg("-i")
            .arg(&rc_path)
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&res_path)
            .status();
        if let Ok(s) = status
            && s.success()
        {
            println!(
                "cargo:rustc-link-arg-bin=AmericasM-Setup={}",
                res_path.display()
            );
        }
    }
}

fn find_rc_exe(target_arch: &str) -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let arch_dir = match target_arch {
        "x86_64" => "x64",
        "x86" => "x86",
        "aarch64" => "arm64",
        _ => "x64",
    };

    let roots = [
        env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        env::var_os("ProgramFiles").map(PathBuf::from),
        Some(PathBuf::from(r"C:\Program Files (x86)")),
    ];

    for root in roots.into_iter().flatten() {
        let kits_bin = root.join("Windows Kits").join("10").join("bin");
        if !kits_bin.is_dir() {
            continue;
        }
        let mut versions: Vec<PathBuf> = std::fs::read_dir(&kits_bin)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        for ver_dir in versions.into_iter().rev() {
            let candidate = ver_dir.join(arch_dir).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let direct = kits_bin.join(arch_dir).join("rc.exe");
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

fn find_windres(target_arch: &str) -> Option<PathBuf> {
    let candidates: &[&str] = match target_arch {
        "x86_64" => &["x86_64-w64-mingw32-windres", "windres"],
        "x86" => &["i686-w64-mingw32-windres", "windres"],
        _ => &["windres"],
    };
    for name in candidates {
        if Command::new(name).arg("--version").output().is_ok() {
            return Some(Path::new(name).to_path_buf());
        }
    }
    None
}

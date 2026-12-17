//! `americasm-cli protect` / `unprotect`: pack a resource folder into one encrypted `.amprot`
//! file (P13). The key is printed once; register it with the key service (docs/PROTECTED_RESOURCES.md).

use std::fs;
use std::path::{Path, PathBuf};

use americasm_platform::protect::{MAX_BUNDLE_BYTES, MAX_FILES, ResourceKey, open, seal};

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, Vec<u8>)>,
    total: &mut usize,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        let ty = e.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            return Err(format!(
                "{} is a link; links are not packed",
                path.display()
            ));
        }
        if ty.is_dir() {
            collect(root, &path, out, total)?;
        } else if ty.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let data =
                fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            *total += data.len();
            if out.len() >= MAX_FILES || *total > MAX_BUNDLE_BYTES {
                return Err("the resource is too big to protect".to_owned());
            }
            out.push((rel, data));
        }
    }
    Ok(())
}

/// Packs `dir` into `out`. Returns the text to print, which holds the new key (shown once).
pub fn protect(dir: &Path, name: Option<&str>, out: Option<PathBuf>) -> Result<String, String> {
    let resource = match name {
        Some(n) => n.to_owned(),
        None => dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("give the resource a name with --name")?
            .to_owned(),
    };
    let mut files = Vec::new();
    collect(dir, dir, &mut files, &mut 0)?;
    if files.is_empty() {
        return Err("the folder has no files".to_owned());
    }
    let key = ResourceKey::generate().map_err(|e| e.to_string())?;
    let blob = seal(&resource, &key, &files).map_err(|e| e.to_string())?;
    let out = out.unwrap_or_else(|| dir.with_file_name(format!("{resource}.amprot")));
    fs::write(&out, blob).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Ok(format!(
        "Protected {} files into {}\nResource name: {resource}\nKey (shown once, keep it safe): {}\n\
         Register it: POST /v1/admin/protect/register {{\"resource\":\"{resource}\",\"key\":\"<key>\"}}\n\
         Note: this stops copying of server files. Client files must reach players and are only obscured.",
        files.len(),
        out.display(),
        key.to_hex()
    ))
}

/// Opens a protected file with its key into `out_dir` (for the creator's own checks).
pub fn unprotect(file: &Path, name: &str, key_hex: &str, out_dir: &Path) -> Result<String, String> {
    let key = ResourceKey::from_hex(key_hex).ok_or("the key must be 64 hex characters")?;
    let blob = fs::read(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let files = open(name, &key, &blob).map_err(|e| e.to_string())?;
    for (rel, data) in &files {
        let dest = out_dir.join(rel);
        if let Some(p) = dest.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        fs::write(&dest, data).map_err(|e| e.to_string())?;
    }
    Ok(format!(
        "Unpacked {} files into {}",
        files.len(),
        out_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protect_then_unprotect_gives_back_the_files() {
        let base = std::env::temp_dir().join(format!("am-protect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("shop");
        fs::create_dir_all(src.join("server")).unwrap();
        fs::write(src.join("fxmanifest.lua"), "fx_version 'cerulean'").unwrap();
        fs::write(src.join("server/main.lua"), "print('hi')").unwrap();
        let msg = protect(&src, None, None).unwrap();
        let key = msg
            .split("shown once, keep it safe): ")
            .nth(1)
            .unwrap()
            .lines()
            .next()
            .unwrap();
        let blob = base.join("shop.amprot");
        assert!(blob.exists());
        let raw = fs::read(&blob).unwrap();
        assert!(!raw.windows(5).any(|w| w == b"print"));
        let out = base.join("out");
        unprotect(&blob, "shop", key, &out).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("server/main.lua")).unwrap(),
            "print('hi')"
        );
        assert!(unprotect(&blob, "other", key, &out).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}

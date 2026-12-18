//! Canonical file-tree digest that signed resources (`resource.toml.sig.json`) cover. Shared by
//! the server (verify) and `americasm-cli sign-resource` (sign) so both always agree.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// Domain separator for canonical sorted BLAKE3 resource bundle tree digests.
pub const RESOURCE_BUNDLE_TREE_DOMAIN: &[u8] = b"AMERICASM-RESOURCE-BUNDLE-TREE-V1\0";

pub fn collect_bundle_tree_hashes(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, [u8; 32]>,
) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("symlink forbidden inside signed resource bundle: {}", path.display()),
            ));
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let rel_posix = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if rel_posix == "resource.toml.sig.json" || rel_posix == "resource.toml.sig.json.tmp" {
            continue;
        }
        if meta.is_dir() {
            collect_bundle_tree_hashes(root, &path, out)?;
        } else if meta.is_file() {
            let mut file = std::fs::File::open(&path)?;
            let mut hasher = blake3::Hasher::new();
            hasher.update_reader(&mut file)?;
            let digest = hasher.finalize();
            out.insert(rel_posix, *digest.as_bytes());
        }
    }
    Ok(())
}

/// Computes a canonical, domain-separated, sorted byte representation of every file's
/// relative POSIX path and BLAKE3 digest in `root_dir` (excluding `resource.toml.sig.json`).
pub fn compute_bundle_tree_manifest_bytes(root_dir: &Path) -> io::Result<Vec<u8>> {
    let mut entries = BTreeMap::new();
    collect_bundle_tree_hashes(root_dir, root_dir, &mut entries)?;
    encode_bundle_tree_entries(&entries)
}

/// Encodes collected `(relative POSIX path, BLAKE3 digest)` entries in the signed tree format.
pub fn encode_bundle_tree_entries(entries: &BTreeMap<String, [u8; 32]>) -> io::Result<Vec<u8>> {
    if !entries.contains_key("resource.toml") {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "resource.toml missing from resource bundle",
        ));
    }
    let mut out = Vec::with_capacity(RESOURCE_BUNDLE_TREE_DOMAIN.len() + 4 + entries.len() * 64);
    out.extend_from_slice(RESOURCE_BUNDLE_TREE_DOMAIN);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (rel_path, hash) in entries {
        out.extend_from_slice(&(rel_path.len() as u32).to_le_bytes());
        out.extend_from_slice(rel_path.as_bytes());
        out.extend_from_slice(hash);
    }
    Ok(out)
}


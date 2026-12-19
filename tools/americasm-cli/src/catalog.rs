//! Signed catalogs the launcher reads between releases, and game-file identity.
//!
//! - `americasm-cli title-id <game_scarlett_master.exe>` prints the SHA-256, size and PE
//!   identity of a game program, and which known build (`title-builds.toml`) it is: what a
//!   tester sends after a title update, and the line to paste into `title-builds.toml`.
//! - `americasm-cli sign-catalog <file> --key <release.key>` writes `<file>.sig` for
//!   `host-profiles.toml` or `title-builds.toml`, using the same domain-separated transcript the
//!   launcher verifies (`AMERICASM-HOST-PROFILES-V3` / `AMERICASM-TITLE-BUILDS-V1`). Offline: run
//!   it on the PC that holds the release key.

use std::io::Read;
use std::path::Path;

use americasm_aob::title_builds::{MAX_TITLE_BUILDS_LEN, TitleBuildTable};
use americasm_proto::{PlayerIdentity, verify_ed25519_strict};
use sha2::{Digest, Sha256};

/// Domain of `host-profiles.toml` signatures (must match the launcher's `host_profiles.rs`).
pub const HOST_PROFILES_DOMAIN: &[u8] = b"AMERICASM-HOST-PROFILES-V3\0";
/// Domain of `title-builds.toml` signatures (must match the launcher's `title_build.rs`).
pub const TITLE_BUILDS_DOMAIN: &[u8] = b"AMERICASM-TITLE-BUILDS-V1\0";

/// Which catalog a file is, from its name.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CatalogKind {
    /// `host-profiles.toml`: host forks the launcher knows.
    HostProfiles,
    /// `title-builds.toml`: known game builds.
    TitleBuilds,
}

impl CatalogKind {
    /// From the file name (`host-profiles.toml` / `title-builds.toml`).
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.file_name()?.to_str()?.to_ascii_lowercase().as_str() {
            "host-profiles.toml" => Some(Self::HostProfiles),
            "title-builds.toml" => Some(Self::TitleBuilds),
            _ => None,
        }
    }

    fn domain(self) -> &'static [u8] {
        match self {
            Self::HostProfiles => HOST_PROFILES_DOMAIN,
            Self::TitleBuilds => TITLE_BUILDS_DOMAIN,
        }
    }
}

/// The BLAKE3 transcript the launcher verifies for a catalog.
pub fn transcript(kind: CatalogKind, bytes: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(kind.domain());
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
    *h.finalize().as_bytes()
}

/// Signs `bytes`, returning the lowercase hex signature written to the `.sig` file.
pub fn sign(kind: CatalogKind, signer: &PlayerIdentity, bytes: &[u8]) -> String {
    hex(&signer.sign(&transcript(kind, bytes)))
}

/// Checks a catalog before signing it: size and, for title builds, that it parses.
pub fn check(kind: CatalogKind, bytes: &[u8]) -> Result<String, String> {
    if bytes.len() > MAX_TITLE_BUILDS_LEN {
        return Err(format!("file is over {MAX_TITLE_BUILDS_LEN} bytes"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "file is not UTF-8".to_owned())?;
    match kind {
        CatalogKind::TitleBuilds => {
            let t = TitleBuildTable::parse(text).map_err(|e| e.to_string())?;
            if t.builds.is_empty() {
                return Err("no [[build]] entries".to_owned());
            }
            Ok(format!("{} build(s)", t.builds.len()))
        }
        CatalogKind::HostProfiles => {
            let hosts = text.lines().filter(|l| l.trim() == "[[host]]").count();
            if hosts == 0 {
                return Err("no [[host]] entries".to_owned());
            }
            Ok(format!("{hosts} host(s)"))
        }
    }
}

/// Signs `file` with the key at `key_path` and writes `<file>.sig`. Returns a summary line.
pub fn sign_file(file: &Path, key_path: &Path) -> Result<String, String> {
    let kind = CatalogKind::from_path(file)
        .ok_or("file must be named host-profiles.toml or title-builds.toml")?;
    let bytes = std::fs::read(file).map_err(|e| format!("read {}: {e}", file.display()))?;
    let summary = check(kind, &bytes)?;
    let signer = PlayerIdentity::load(key_path).map_err(|e| format!("load key: {e}"))?;
    let sig = sign(kind, &signer, &bytes);
    // Verify what we wrote, the way the launcher will.
    let sig_bytes = unhex_64(&sig).ok_or("internal: bad signature hex")?;
    if !verify_ed25519_strict(
        &signer.verifying_key_bytes(),
        &transcript(kind, &bytes),
        &sig_bytes,
    ) {
        return Err("signature did not verify".to_owned());
    }
    let mut out = file.as_os_str().to_owned();
    out.push(".sig");
    std::fs::write(&out, format!("{sig}\n")).map_err(|e| format!("write .sig: {e}"))?;
    Ok(format!(
        "signed {} ({summary}) -> {}",
        file.display(),
        Path::new(&out).display()
    ))
}

/// Identity of a game program file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TitleId {
    /// Lowercase hex SHA-256.
    pub sha256: String,
    /// Size in bytes.
    pub size: u64,
    /// PE `TimeDateStamp` / `SizeOfImage`, when the file has a PE header.
    pub pe: Option<(u32, u32)>,
    /// Name of the matching known build.
    pub build: Option<String>,
}

/// Hashes and identifies `exe` against `table`.
pub fn title_id(exe: &Path, table: &TitleBuildTable) -> Result<TitleId, String> {
    let mut f = std::fs::File::open(exe).map_err(|e| format!("open {}: {e}", exe.display()))?;
    let mut hasher = Sha256::new();
    let mut head = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        if head.len() < 0x1000 {
            let take = (0x1000 - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let sha256 = hex(hasher.finalize().as_slice());
    let pe = americasm_aob::read_pe_identity(&head)
        .ok()
        .map(|p| (p.time_date_stamp, p.size_of_image));
    let build = table
        .find_by_file(&sha256, size)
        .or_else(|| pe.and_then(|(t, s)| table.find_by_pe(t, s)))
        .map(|b| b.name.clone());
    Ok(TitleId {
        sha256,
        size,
        pe,
        build,
    })
}

/// The `[[build]]` block to add to `title-builds.toml` for an unknown build.
pub fn table_entry(id: &TitleId, name: &str) -> String {
    let mut s = format!(
        "[[build]]\nname = \"{name}\"\nsha256 = \"{}\"\nsize = {}\n",
        id.sha256, id.size
    );
    if let Some((stamp, image)) = id.pe {
        s.push_str(&format!(
            "pe_time_date_stamp = 0x{stamp:08x}\npe_size_of_image = 0x{image:x}\n"
        ));
    }
    s.push_str("status = \"untested\"\n");
    s
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex_64(s: &str) -> Option<[u8; 64]> {
    if s.len() != 128 {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, c) in s.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same key and bytes as the launcher's golden test: both sides must produce one transcript.
    #[test]
    fn transcript_is_domain_separated() {
        let a = transcript(CatalogKind::HostProfiles, b"x");
        let b = transcript(CatalogKind::TitleBuilds, b"x");
        assert_ne!(a, b);
        let mut h = blake3::Hasher::new();
        h.update(b"AMERICASM-TITLE-BUILDS-V1\0");
        h.update(&1u64.to_le_bytes());
        h.update(b"x");
        assert_eq!(b, *h.finalize().as_bytes());
    }

    #[test]
    fn sign_file_writes_a_verifiable_sig() {
        let dir = std::env::temp_dir().join(format!("am-cli-cat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("release.key");
        let signer = PlayerIdentity::from_secret_bytes([7; 32]);
        signer.save(&key).unwrap();
        let file = dir.join("title-builds.toml");
        std::fs::write(&file, americasm_aob::title_builds::BUILTIN_TITLE_BUILDS).unwrap();
        let line = sign_file(&file, &key).unwrap();
        assert!(line.contains("1 build(s)"), "{line}");
        let sig = std::fs::read_to_string(dir.join("title-builds.toml.sig")).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        assert!(verify_ed25519_strict(
            &signer.verifying_key_bytes(),
            &transcript(CatalogKind::TitleBuilds, &bytes),
            &unhex_64(sig.trim()).unwrap()
        ));
        // Wrong file name and broken tables are refused.
        let other = dir.join("other.toml");
        std::fs::write(&other, "x").unwrap();
        assert!(sign_file(&other, &key).is_err());
        std::fs::write(&file, "[[build]]\nname = \"x\"\n").unwrap();
        assert!(sign_file(&file, &key).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn title_id_hashes_and_writes_an_entry() {
        let dir = std::env::temp_dir().join(format!("am-cli-tid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("game_scarlett_master.exe");
        std::fs::write(&exe, b"abc").unwrap();
        let id = title_id(&exe, &TitleBuildTable::builtin()).unwrap();
        assert_eq!(
            id.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(id.size, 3);
        assert!(id.pe.is_none() && id.build.is_none());
        let entry = table_entry(&id, "1.0.3.0");
        let t = TitleBuildTable::parse(&entry).unwrap();
        assert_eq!(t.find_by_file(&id.sha256, 3).unwrap().name, "1.0.3.0");
        std::fs::remove_dir_all(&dir).ok();
    }
}

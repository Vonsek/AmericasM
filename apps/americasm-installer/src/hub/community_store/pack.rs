use std::{collections::HashSet, time::Duration};

use serde_json::Value;

use super::CatalogItem;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_FILES: usize = 4096;
const MAX_TREE_BYTES: usize = 8 * 1024 * 1024;
const INVALID: &str = "GitHub returned incomplete or invalid resource metadata.";
const TOO_LARGE: &str = "The resource exceeds the 64 MiB or 4096 file upload limit.";

pub(super) fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    (1..=39).contains(&owner.len())
        && (1..=100).contains(&name.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && name != "."
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn valid_sha(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Resolve HEAD once. An update carries the existing resource name and its recorded commit.
pub fn download_pack(
    item: &CatalogItem,
    installed: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
    build_pack(item, installed, |url, limit| {
        let (host, accept) = if url.starts_with("https://api.github.com/") {
            ("api.github.com", "application/vnd.github+json")
        } else {
            ("raw.githubusercontent.com", "application/octet-stream")
        };
        crate::winhttp::https_get_bytes(url, &[host], accept, limit, Duration::from_secs(20))
            .map_err(|e| format!("GitHub download failed: {e}"))
    })
}

fn build_pack(
    item: &CatalogItem,
    installed: Option<(&str, &str)>,
    mut get: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    let repo = item
        .repo
        .as_deref()
        .filter(|r| item.id != 0 && valid_repo(r))
        .ok_or("This listing has no valid GitHub repository.")?;
    let previous = installed.map_or("-", |(_, old)| old);
    if installed.is_some() && !valid_sha(previous) {
        return Err("Invalid installed resource revision.".into());
    }
    let api = format!("https://api.github.com/repos/{repo}");
    let head: Value = serde_json::from_slice(&get(&format!("{api}/commits/HEAD"), MAX_TREE_BYTES)?)
        .map_err(|_| INVALID)?;
    let sha = head["sha"]
        .as_str()
        .filter(|s| valid_sha(s))
        .ok_or(INVALID)?;
    if sha == previous {
        return Err("This resource is already up to date.".into());
    }
    let tree_sha = head["commit"]["tree"]["sha"]
        .as_str()
        .filter(|s| valid_sha(s))
        .ok_or(INVALID)?;
    let tree: Value = serde_json::from_slice(&get(
        &format!("{api}/git/trees/{tree_sha}?recursive=1"),
        MAX_TREE_BYTES,
    )?)
    .map_err(|_| INVALID)?;
    if tree["sha"] != tree_sha || tree["truncated"] != false {
        return Err(INVALID.into());
    }
    let entries = tree["tree"].as_array().ok_or(INVALID)?;
    let prefix = resource_prefix(entries)?;
    let files = plan_files(entries, prefix)?;
    let mut name = None;
    let mut body = Vec::new();
    for file in files {
        let url = format!(
            "https://raw.githubusercontent.com/{repo}/{sha}/{}",
            encoded_path(file.path)
        );
        let bytes = get(&url, file.size)?;
        if bytes.len() != file.size
            || bytes.starts_with(b"version https://git-lfs.github.com/spec/v1")
        {
            return Err(format!("Missing or incomplete file: {}", file.relative));
        }
        if bytes.starts_with(b"MZ") || bytes.starts_with(b"\x7fELF") {
            return Err(format!("Native executable refused: {}", file.relative));
        }
        if file.relative == "resource.toml" {
            name = manifest_name(&bytes)?;
        }
        body.extend_from_slice(file.header.as_bytes());
        body.extend_from_slice(&bytes);
    }
    let fallback = if prefix.is_empty() {
        repo
    } else {
        prefix.trim_end_matches('/')
    };
    let name = name.unwrap_or_else(|| {
        if let Some((current, _)) = installed {
            return current.to_owned();
        }
        fallback
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .chars()
            .take(64)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    });
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || reserved(&name)
    {
        return Err("Invalid resource name.".into());
    }
    if installed.is_some_and(|(current, _)| current != name) {
        return Err("The resource name changed. Review it in the server panel.".into());
    }
    let overwrite = u8::from(installed.is_some());
    let mut pack = format!(
        "AMPACK1\nname {name}\noverwrite {overwrite}\nstart 1\nstore {} {repo} {sha} {previous}\n",
        item.id
    )
    .into_bytes();
    if pack.len() + body.len() + 4 > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    pack.append(&mut body);
    pack.extend_from_slice(b"end\n");
    Ok(pack)
}

fn resource_prefix(entries: &[Value]) -> Result<&str, String> {
    let mut root = None;
    for entry in entries {
        let path = entry["path"].as_str().ok_or(INVALID)?;
        if path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || path.split('/').any(|p| matches!(p, "" | "." | ".."))
        {
            return Err(INVALID.into());
        }
        let base = path.rsplit('/').next().ok_or(INVALID)?;
        if entry["type"] == "blob"
            && matches!(base, "resource.toml" | "fxmanifest.lua" | "__resource.lua")
            && !hidden(path)
        {
            let prefix = &path[..path.len() - base.len()];
            if root.replace(prefix).is_some_and(|old| old != prefix) {
                return Err("Multiple resources found. Choose one in the server panel.".into());
            }
        }
    }
    root.ok_or_else(|| "This repository has no resource manifest.".into())
}

struct File<'a> {
    path: &'a str,
    relative: &'a str,
    header: String,
    size: usize,
}

fn plan_files<'a>(entries: &'a [Value], prefix: &str) -> Result<Vec<File<'a>>, String> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut remaining = MAX_BYTES;
    for entry in entries {
        let path = entry["path"].as_str().ok_or(INVALID)?;
        let Some(relative) = path.strip_prefix(prefix) else {
            continue;
        };
        if hidden(relative) || entry["type"] == "tree" {
            continue;
        }
        if entry["type"] != "blob" || !matches!(entry["mode"].as_str(), Some("100644" | "100755")) {
            return Err("Links, submodules and non-regular files are unsupported.".into());
        }
        if !allowed(relative) || !seen.insert(relative.to_ascii_lowercase()) {
            return Err(format!("Unsafe or duplicate resource file: {relative}"));
        }
        let size =
            usize::try_from(entry["size"].as_u64().ok_or(INVALID)?).map_err(|_| TOO_LARGE)?;
        let header = format!("file {size} {relative}\n");
        if files.len() >= MAX_FILES || size.saturating_add(header.len()) > remaining {
            return Err(TOO_LARGE.into());
        }
        remaining -= size + header.len();
        files.push(File {
            path,
            relative,
            header,
            size,
        });
    }
    Ok(files)
}

// Match the panel's exclusion of repository metadata and other dot files.
fn hidden(path: &str) -> bool {
    path.split('/').any(|part| part.starts_with('.'))
}

fn reserved(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_bytes(),
        b"CON"
            | b"PRN"
            | b"AUX"
            | b"NUL"
            | [b'C', b'O', b'M', b'1'..=b'9']
            | [b'L', b'P', b'T', b'1'..=b'9']
    )
}

fn allowed(path: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "exe", "dll", "asi", "sys", "drv", "ocx", "cpl", "scr", "com", "msi", "msp", "bat", "cmd",
        "ps1", "psm1", "vbs", "vbe", "wsf", "wsh", "hta", "lnk", "reg", "jar", "so", "dylib", "sh",
    ];
    path.len() <= 240
        && path.trim() == path
        && path.split('/').count() <= 16
        && !path
            .split('/')
            .any(|p| p.ends_with(['.', ' ']) || reserved(p))
        && !path
            .rsplit_once('.')
            .is_some_and(|(_, ext)| BLOCKED.contains(&ext.to_ascii_lowercase().as_str()))
}

fn encoded_path(path: &str) -> String {
    let mut encoded = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(b));
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    encoded
}

// Read only [resource].name. The server validates the entire manifest before installation.
fn manifest_name(bytes: &[u8]) -> Result<Option<String>, String> {
    let invalid = "Invalid resource.toml name.";
    let mut resource = false;
    let mut name = None;
    for raw in std::str::from_utf8(bytes).map_err(|_| invalid)?.lines() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            resource = line
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("resource"));
        } else if resource
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "name"
        {
            let value = value.trim();
            let inner = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .ok_or(invalid)?;
            if name.replace(inner.to_owned()).is_some() {
                return Err(invalid.into());
            }
        }
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn item(repo: &str) -> CatalogItem {
        let catalog = json!({"scripts":[{"id":42,"repo":repo,"title":"Script","category":"scripts","summary":"Example","author":{"name":"Author"},"comment_count":0}],"total":1,"page":1,"pages":1});
        super::super::parse_catalog(catalog.to_string().as_bytes())
            .unwrap()
            .items
            .remove(0)
    }

    #[test]
    fn only_repository_slugs_enable_install() {
        for invalid in [
            "a",
            "a/b/c",
            "a/b%20",
            "a/..",
            "a/b?x",
            "https://github.com/a/b",
            "a/b\nstore x",
        ] {
            assert_eq!(item(invalid).repo, None);
        }
        assert_eq!(
            item("team-1/my.res_2").repo.as_deref(),
            Some("team-1/my.res_2")
        );
    }
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD: &str = "abcdeabcdeabcdeabcdeabcdeabcdeabcdeabcde";
    const MANIFEST: &str = "[resource]\nname = \"shop\" # primary\n[other]\nname = \"ignored\"";

    fn blob(path: &str, size: usize) -> Value {
        json!({"type":"blob","mode":"100644","path":path,"size":size})
    }

    fn fixture(files: Value, installed: Option<(&str, &str)>) -> Result<Vec<u8>, String> {
        let listing = item("Team/Store");
        build_pack(&listing, installed, |url, limit| {
            let bytes = if url == "https://api.github.com/repos/Team/Store/commits/HEAD" {
                json!({"sha":HEAD,"commit":{"tree":{"sha":OLD}}})
                    .to_string()
                    .into_bytes()
            } else if url
                == format!("https://api.github.com/repos/Team/Store/git/trees/{OLD}?recursive=1")
            {
                files.to_string().into_bytes()
            } else {
                let path = url
                    .strip_prefix(&format!(
                        "https://raw.githubusercontent.com/Team/Store/{HEAD}/"
                    ))
                    .unwrap();
                match path {
                    "sub/resource.toml" => MANIFEST.as_bytes().to_vec(),
                    "sub/a%20%23.lua" => vec![255, 0, 10],
                    "sub/b.lua" => b"MZ".to_vec(),
                    "sub/fxmanifest.lua" => vec![],
                    _ => panic!("unexpected download {url}"),
                }
            };
            assert!(bytes.len() <= limit);
            Ok(bytes)
        })
    }

    fn tree(files: Vec<Value>) -> Value {
        json!({"truncated":false,"sha":OLD,"tree":files})
    }

    #[test]
    fn fxmanifest_update_preserves_the_panel_install_name() {
        let files = tree(vec![blob("sub/fxmanifest.lua", 0)]);
        let pack = fixture(files.clone(), Some(("renamed", OLD))).unwrap();
        assert!(pack.starts_with(b"AMPACK1\nname renamed\noverwrite 1\n"));
        assert!(fixture(files, Some(("unsafe\nname", OLD))).is_err());
    }

    #[test]
    fn pins_files_and_frames_install_and_update() {
        let files = tree(vec![
            blob("README.md", 42),
            blob("sub/resource.toml", MANIFEST.len()),
            blob("sub/a #.lua", 3),
        ]);
        for (installed, overwrite, previous) in [(None, 0, "-"), (Some(("shop", OLD)), 1, OLD)] {
            let mut expected = format!("AMPACK1\nname shop\noverwrite {overwrite}\nstart 1\nstore 42 Team/Store {HEAD} {previous}\nfile {} resource.toml\n{MANIFEST}file 3 a #.lua\n",MANIFEST.len()).into_bytes();
            expected.extend_from_slice(b"\xff\0\nend\n");
            assert_eq!(fixture(files.clone(), installed).unwrap(), expected);
        }
        assert!(fixture(files.clone(), Some(("shop", HEAD))).is_err());
        assert!(fixture(files, Some(("different", OLD))).is_err());
        assert!(
            fixture(tree(vec![blob("sub/fxmanifest.lua", 0)]), None)
                .unwrap()
                .starts_with(b"AMPACK1\nname sub\n")
        );
    }

    #[test]
    fn refuses_ambiguous_partial_unsafe_or_oversized_downloads() {
        let root = blob("sub/fxmanifest.lua", 0);
        let mut truncated = tree(vec![root.clone()]);
        truncated["truncated"] = json!(true);
        assert!(fixture(truncated, None).is_err());
        for extra in [
            blob("other/resource.toml", 0),
            blob("sub/../exit", 0),
            blob("sub/a\nend", 0),
            blob("sub/FXMANIFEST.lua", 0),
            blob("sub/x.cmd", 1),
            blob("sub/b.lua", 2),
            blob("sub/a #.lua", 4),
            blob("sub/huge", 64 * 1024 * 1024),
            json!({"type":"blob","mode":"120000","path":"sub/link","size":1}),
            json!({"type":"commit","mode":"160000","path":"sub/module"}),
        ] {
            assert!(
                fixture(tree(vec![root.clone(), extra.clone()]), None).is_err(),
                "{extra}"
            );
        }
        let mut files = vec![root];
        files.extend((0..4096).map(|i| blob(&format!("sub/file{i}"), 0)));
        assert!(fixture(tree(files), None).is_err());
    }
}

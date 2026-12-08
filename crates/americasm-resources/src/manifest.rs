//! `resource.toml` manifest parser and strict path-traversal containment validator.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::ResourceError;

/// Top-level `[resource]` metadata.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResourceMeta {
    pub name: String,
    pub version: String,
    pub author: String,
    pub dependencies: Vec<String>,
}

/// `[scripts]` lists of shared, server, and client script files.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScriptsManifest {
    pub shared: Vec<String>,
    pub server: Vec<String>,
    pub client: Vec<String>,
}

/// `[nui]` UI page and static web asset declarations.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NuiManifest {
    pub page: Option<String>,
    pub files: Vec<String>,
}

/// `[stream]` custom asset files delivered to clients.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamManifest {
    pub assets: Vec<String>,
}

/// Complete parsed `resource.toml` manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResourceManifest {
    pub resource: ResourceMeta,
    pub scripts: ScriptsManifest,
    pub nui: NuiManifest,
    pub stream: StreamManifest,
}

impl ResourceManifest {
    /// Parses and validates a `resource.toml` file from disk.
    pub fn load(path: &Path) -> Result<Self, ResourceError> {
        let text = fs::read_to_string(path).map_err(|source| ResourceError::Io {
            path: path.display().to_string(),
            source,
        })?;
        parse_resource_toml(&text)
    }

    /// Validates resource name, dependency names, and every referenced relative path.
    pub fn validate(&mut self) -> Result<(), ResourceError> {
        validate_resource_name(&self.resource.name)?;
        for dep in &self.resource.dependencies {
            validate_resource_name(dep)?;
        }

        normalize_list(&mut self.scripts.shared)?;
        normalize_list(&mut self.scripts.server)?;
        normalize_list(&mut self.scripts.client)?;
        normalize_list(&mut self.nui.files)?;
        normalize_list(&mut self.stream.assets)?;

        if let Some(page) = &mut self.nui.page {
            *page = validate_relative_path(page)?;
            if !self.nui.files.contains(page) {
                self.nui.files.push(page.clone());
            }
        }

        // Reject duplicate relative paths declared across conflicting file categories
        // (prevents e.g. a server-only script from being overwritten/leaked as a client script).
        let mut seen: std::collections::HashMap<String, &'static str> =
            std::collections::HashMap::new();
        let groups: [(&'static str, &[String]); 5] = [
            ("scripts.shared", &self.scripts.shared),
            ("scripts.server", &self.scripts.server),
            ("scripts.client", &self.scripts.client),
            ("nui.files", &self.nui.files),
            ("stream.assets", &self.stream.assets),
        ];
        for (group_name, list) in groups {
            for path in list {
                let lc = path.to_ascii_lowercase();
                if let Some(&prev_group) = seen.get(&lc)
                    && prev_group != group_name
                {
                    return Err(ResourceError::InvalidManifest(format!(
                        "file '{path}' cannot be declared in both '{prev_group}' and '{group_name}'"
                    )));
                }
                seen.insert(lc, group_name);
            }
        }
        Ok(())
    }
}

/// Validates that a resource identifier is safe (non-empty ASCII `[a-zA-Z0-9_-]`, <= 64 chars).
pub fn validate_resource_name(name: &str) -> Result<(), ResourceError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ResourceError::InvalidResourceName(name.to_owned()));
    }
    Ok(())
}

/// Strictly validates a relative resource file path and returns its normalized `/`-separated form.
///
/// Rejects:
/// - empty paths or NUL bytes
/// - Windows drive prefixes (`C:...`), UNC paths (`\\server\...`), leading `/` or `\`
/// - parent directory segments (`..`) or current-dir ambiguity
/// - control characters (`< 0x20`)
pub fn validate_relative_path(raw: &str) -> Result<String, ResourceError> {
    if raw != raw.trim() {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }
    let trimmed = raw;
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.chars().any(|c| (c as u32) < 0x20 || c == '\x7f')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }

    let normalized_slashes = trimmed.replace('\\', "/");
    let mut clean_parts: Vec<&str> = Vec::new();
    for part in normalized_slashes.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with('.')
            || part.ends_with(' ')
            || is_windows_reserved_device_name(part)
        {
            return Err(ResourceError::UnsafePath(raw.to_owned()));
        }
        clean_parts.push(part);
    }
    if clean_parts.is_empty() {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }

    let candidate = Path::new(&normalized_slashes);
    if candidate.is_absolute() {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }
    for comp in candidate.components() {
        match comp {
            Component::Normal(_) => {}
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => {
                return Err(ResourceError::UnsafePath(raw.to_owned()));
            }
        }
    }

    Ok(clean_parts.join("/"))
}

/// Returns `true` if `segment` (ignoring any extension after the first `.`) is a Windows
/// reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end();
    if stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
    {
        return true;
    }
    let bytes = stem.as_bytes();
    if bytes.len() == 4 {
        let prefix = &stem[..3];
        let digit = bytes[3];
        if (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
            && (b'1'..=b'9').contains(&digit)
        {
            return true;
        }
    }
    false
}

/// Resolves `rel_path` inside `resource_root` and verifies via canonicalization that the
/// target file stays strictly confined inside `resource_root` (blocking symlinks/junctions
/// pointing outside the resource directory!).
pub fn resolve_confined_path(
    resource_root: &Path,
    rel_path: &str,
) -> Result<(String, PathBuf), ResourceError> {
    let normalized = validate_relative_path(rel_path)?;
    let canon_root = fs::canonicalize(resource_root).map_err(|source| ResourceError::Io {
        path: resource_root.display().to_string(),
        source,
    })?;
    let joined = canon_root.join(&normalized);
    let canon_target = fs::canonicalize(&joined).map_err(|source| ResourceError::Io {
        path: joined.display().to_string(),
        source,
    })?;
    if !canon_target.starts_with(&canon_root) || !canon_target.is_file() {
        return Err(ResourceError::UnsafePath(rel_path.to_owned()));
    }
    Ok((normalized, canon_target))
}

/// Pure-Rust zero-dependency parser for `resource.toml` (`[resource]`, `[scripts]`, `[nui]`, `[stream]`).
pub fn parse_resource_toml(text: &str) -> Result<ResourceManifest, ResourceError> {
    let mut manifest = ResourceManifest::default();
    let mut section = String::new();
    let mut pending_key: Option<String> = None;
    let mut pending_val = String::new();

    let flush_kv = |sec: &str,
                    key: &str,
                    val: &str,
                    manifest: &mut ResourceManifest|
     -> Result<(), ResourceError> {
        let key_lc = key.trim().to_ascii_lowercase();
        let val = val.trim();
        match (sec, key_lc.as_str()) {
            ("resource", "name") => manifest.resource.name = parse_toml_string(val)?,
            ("resource", "version") => manifest.resource.version = parse_toml_string(val)?,
            ("resource", "author") => manifest.resource.author = parse_toml_string(val)?,
            ("resource", "dependencies") => {
                manifest.resource.dependencies = parse_toml_string_array(val)?;
            }
            ("scripts", "shared") => manifest.scripts.shared = parse_toml_string_array(val)?,
            ("scripts", "server") => manifest.scripts.server = parse_toml_string_array(val)?,
            ("scripts", "client") => manifest.scripts.client = parse_toml_string_array(val)?,
            ("nui", "page") => {
                let s = parse_toml_string(val)?;
                manifest.nui.page = if s.is_empty() { None } else { Some(s) };
            }
            ("nui", "files") => manifest.nui.files = parse_toml_string_array(val)?,
            ("stream", "assets") => manifest.stream.assets = parse_toml_string_array(val)?,
            _ => {}
        }
        Ok(())
    };

    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(key) = pending_key.as_ref() {
            pending_val.push(' ');
            pending_val.push_str(line);
            if brackets_balanced(&pending_val) {
                let k = key.clone();
                let v = std::mem::take(&mut pending_val);
                pending_key = None;
                flush_kv(&section, &k, &v, &mut manifest)?;
            }
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(ResourceError::InvalidManifest(format!(
                "expected key = value, got '{line}'"
            )));
        };
        let v = v.trim();
        if v.starts_with('[') && !brackets_balanced(v) {
            pending_key = Some(k.trim().to_owned());
            pending_val = v.to_owned();
        } else {
            flush_kv(&section, k, v, &mut manifest)?;
        }
    }

    if let Some(k) = pending_key {
        return Err(ResourceError::InvalidManifest(format!(
            "unclosed array for key '{k}'"
        )));
    }

    if manifest.resource.version.is_empty() {
        manifest.resource.version = "0.1.0".to_owned();
    }
    manifest.validate()?;
    Ok(manifest)
}

fn normalize_list(list: &mut Vec<String>) -> Result<(), ResourceError> {
    let mut out = Vec::with_capacity(list.len());
    for item in list.iter() {
        let norm = validate_relative_path(item)?;
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    *list = out;
    Ok(())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn brackets_balanced(s: &str) -> bool {
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '[' if !in_double && !in_single => depth += 1,
            ']' if !in_double && !in_single => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

fn parse_toml_string(val: &str) -> Result<String, ResourceError> {
    let trimmed = val.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        return Err(ResourceError::InvalidManifest(format!(
                            "unsupported escape \\{other}"
                        )));
                    }
                    None => {
                        return Err(ResourceError::InvalidManifest(
                            "trailing backslash in string".to_owned(),
                        ));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        Ok(inner.to_owned())
    } else {
        Err(ResourceError::InvalidManifest(format!(
            "expected quoted string, got '{trimmed}'"
        )))
    }
}

fn parse_toml_string_array(val: &str) -> Result<Vec<String>, ResourceError> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(ResourceError::InvalidManifest(format!(
            "expected string array [...], got '{trimmed}'"
        )));
    };
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => {
                cur.push(ch);
                escaped = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(ch);
            }
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(ch);
            }
            ',' if !in_double && !in_single => {
                let piece = cur.trim();
                if !piece.is_empty() {
                    items.push(parse_toml_string(piece)?);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        items.push(parse_toml_string(tail)?);
    }
    Ok(items)
}

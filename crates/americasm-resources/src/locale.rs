//! F17: Resource Translation Toolkit for AmericasM resource authors.
//!
//! Provides zero-dependency, `#![forbid(unsafe_code)]` localization support and static validation:
//! - Resource-scoped translation catalogs (`locales/<lang>.json`, nested or flat JSON, strict UTF-8).
//! - BCP-47 language tag normalization & deterministic fallback chains (`pt-BR -> pt -> fallback -> en`).
//! - Placeholder parsing & cross-locale parity checks (`{name}`, `%{name}`, `{0}`, `%s`, `%d`, `%f`, `%1$s`).
//! - Missing translation detection, empty translation warnings, and reliable static unused-key
//!   detection across `.lua` and `.js` files (with honest dynamic-key call site reporting).
//! - Automatic translator template generation annotated with exact `file:line` source references.
//! - Per-player language preferences & resource-namespace isolation.
//!
//! **Product scope guardrail:** AmericasM core product UI (`americasm-webpanel`, `americasm-installer`,
//! `americasm-core-ui` chrome) remains strictly 100% English. This toolkit serves resource authors only.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::manifest::validate_resource_name;

/// Default base language for resource translation catalogs.
pub const DEFAULT_BASE_LOCALE: &str = "en";

/// Maximum single locale JSON file size (2 MiB).
pub const MAX_LOCALE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum JSON nesting depth for translation catalogs.
const MAX_JSON_DEPTH: usize = 16;

/// Errors returned while loading, parsing, or generating resource translation catalogs.
#[derive(Debug, Error)]
pub enum LocaleError {
    #[error("I/O error at '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid locale tag '{0}'")]
    InvalidLocaleTag(String),
    #[error("invalid namespace '{0}'")]
    InvalidNamespace(String),
    #[error("invalid UTF-8 in locale file '{0}'")]
    InvalidUtf8(String),
    #[error("locale file '{path}' exceeds maximum size of {max} bytes")]
    FileTooLarge { path: String, max: u64 },
    #[error("JSON parse error in '{path}' at line {line}, col {col}: {message}")]
    JsonSyntax {
        path: String,
        line: usize,
        col: usize,
        message: String,
    },
    #[error("duplicate translation key '{key}' in '{path}'")]
    DuplicateKey { path: String, key: String },
    #[error(
        "duplicate locale catalog for '{locale}': '{first_path}' conflicts with '{second_path}'"
    )]
    DuplicateLocaleCatalog {
        locale: String,
        first_path: String,
        second_path: String,
    },
    #[error("non-string translation value at key '{key}' in '{path}'")]
    NonStringValue { path: String, key: String },
    #[error("unsafe symlink or path traversal rejected at '{0}'")]
    UnsafePath(String),
}

/// Validates and normalizes a BCP-47-style locale tag (e.g. `en`, `pt_br` -> `pt-BR`, `zh-hans-cn` -> `zh-Hans-CN`).
pub fn normalize_locale_tag(raw: &str) -> Result<String, LocaleError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 35 {
        return Err(LocaleError::InvalidLocaleTag(raw.to_owned()));
    }
    if trimmed.contains("..") || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(LocaleError::InvalidLocaleTag(raw.to_owned()));
    }
    let normalized = trimmed.replace('_', "-");
    let parts: Vec<&str> = normalized.split('-').collect();
    if parts.is_empty() || parts.len() > 4 {
        return Err(LocaleError::InvalidLocaleTag(raw.to_owned()));
    }

    let lang = parts[0];
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(LocaleError::InvalidLocaleTag(raw.to_owned()));
    }

    let mut out = vec![lang.to_ascii_lowercase()];
    for &part in &parts[1..] {
        if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(LocaleError::InvalidLocaleTag(raw.to_owned()));
        }
        if part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
            // ISO 15924 script subtag (e.g. Hans, Latn)
            let mut chars = part.chars();
            let first = chars.next().unwrap().to_ascii_uppercase();
            let rest: String = chars.map(|c| c.to_ascii_lowercase()).collect();
            out.push(format!("{first}{rest}"));
        } else if (part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()))
            || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
        {
            // ISO 3166-1 alpha-2 or UN M.49 region subtag (e.g. US, BR, 419)
            out.push(part.to_ascii_uppercase());
        } else {
            out.push(part.to_ascii_lowercase());
        }
    }
    Ok(out.join("-"))
}

/// Builds an ordered, deduplicated fallback chain for `preferred`.
///
/// For example, `preferred = "pt-BR"`, `explicit_fallbacks = ["es"]`, `default_locale = "en"`
/// yields `["pt-BR", "pt", "es", "en"]`.
pub fn build_fallback_chain(
    preferred: &str,
    explicit_fallbacks: &[String],
    default_locale: &str,
) -> Vec<String> {
    let mut chain = Vec::new();
    let mut push_with_parents = |tag: &str| {
        if let Ok(norm) = normalize_locale_tag(tag) {
            let parts: Vec<&str> = norm.split('-').collect();
            for len in (1..=parts.len()).rev() {
                let candidate = parts[..len].join("-");
                if !chain.contains(&candidate) {
                    chain.push(candidate);
                }
            }
        }
    };

    push_with_parents(preferred);
    for fb in explicit_fallbacks {
        push_with_parents(fb);
    }
    push_with_parents(default_locale);
    if chain.is_empty() {
        chain.push(DEFAULT_BASE_LOCALE.to_owned());
    }
    chain
}

/// Splits an optionally namespaced translation key (`"my-shop:checkout.total"` or `"checkout.total"`).
pub fn split_namespaced_key<'a>(
    default_namespace: &'a str,
    raw_key: &'a str,
) -> (&'a str, &'a str) {
    if let Some((ns, key)) = raw_key.split_once(':')
        && !ns.is_empty()
        && !key.is_empty()
        && validate_resource_name(ns).is_ok()
    {
        return (ns, key);
    }
    (default_namespace, raw_key)
}

/// Placeholder kind extracted from a translation template.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Placeholder {
    /// Named brace placeholder (`{name}` or compat `%{name}`).
    Named(String),
    /// Zero-based positional brace placeholder (`{0}`, `{1}`).
    Positional(usize),
    /// Sequential printf-style placeholder (`%s`, `%d`, `%.2f` -> canonical specifier char).
    Printf { index: usize, spec: char },
    /// Explicitly numbered printf positional placeholder (`%1$s`, `%2$d`).
    PrintfPositional { position: usize, spec: char },
}

impl Placeholder {
    pub fn display_token(&self) -> String {
        match self {
            Self::Named(n) => format!("{{{n}}}"),
            Self::Positional(i) => format!("{{{i}}}"),
            Self::Printf { spec, .. } => format!("%{spec}"),
            Self::PrintfPositional { position, spec } => format!("%{position}${spec}"),
        }
    }
}

/// Result of parsing placeholders inside one translation template string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPlaceholders {
    pub placeholders: Vec<Placeholder>,
    pub syntax_errors: Vec<String>,
}

/// Extracts named (`{name}`, `%{name}`), positional (`{0}`, `%1$s`), and printf (`%s`, `%d`, `%.2f`)
/// placeholders while reporting malformed/unclosed tokens.
pub fn extract_placeholders(template: &str) -> ParsedPlaceholders {
    let mut placeholders = Vec::new();
    let mut syntax_errors = Vec::new();
    let chars: Vec<char> = template.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut seq_printf_idx = 0usize;

    while i < len {
        match chars[i] {
            '{' => {
                if i + 1 < len && chars[i + 1] == '{' {
                    // Escaped literal `{{`
                    i += 2;
                    continue;
                }
                let start = i + 1;
                let mut end = None;
                let mut j = start;
                while j < len {
                    if chars[j] == '}' {
                        end = Some(j);
                        break;
                    }
                    if chars[j] == '{' {
                        break;
                    }
                    j += 1;
                }
                let Some(close_idx) = end else {
                    syntax_errors.push(format!("unclosed '{{' placeholder at char {i}"));
                    i += 1;
                    continue;
                };
                let inner: String = chars[start..close_idx].iter().collect();
                let inner_trimmed = inner.trim();
                if inner_trimmed.is_empty() {
                    syntax_errors.push(format!("empty '{{}}' placeholder at char {i}"));
                } else if inner_trimmed.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(pos) = inner_trimmed.parse::<usize>() {
                        placeholders.push(Placeholder::Positional(pos));
                    } else {
                        syntax_errors.push(format!(
                            "positional placeholder '{{{inner_trimmed}}}' out of range"
                        ));
                    }
                } else if is_valid_placeholder_ident(inner_trimmed) {
                    placeholders.push(Placeholder::Named(inner_trimmed.to_owned()));
                } else {
                    syntax_errors.push(format!(
                        "invalid placeholder name '{{{inner}}}' at char {i}"
                    ));
                }
                i = close_idx + 1;
            }
            '}' => {
                if i + 1 < len && chars[i + 1] == '}' {
                    // Escaped literal `}}`
                    i += 2;
                    continue;
                }
                syntax_errors.push(format!("stray closing '}}' at char {i}"));
                i += 1;
            }
            '%' => {
                if i + 1 >= len {
                    syntax_errors.push(format!("dangling '%' at end of string (char {i})"));
                    break;
                }
                if chars[i + 1] == '%' {
                    // Escaped literal `%%`
                    i += 2;
                    continue;
                }
                // QBCore compat named placeholder `%{name}`
                if chars[i + 1] == '{' {
                    let start = i + 2;
                    let mut end = None;
                    let mut j = start;
                    while j < len {
                        if chars[j] == '}' {
                            end = Some(j);
                            break;
                        }
                        if chars[j] == '{' {
                            break;
                        }
                        j += 1;
                    }
                    let Some(close_idx) = end else {
                        syntax_errors.push(format!("unclosed '%{{' placeholder at char {i}"));
                        i += 2;
                        continue;
                    };
                    let inner: String = chars[start..close_idx].iter().collect();
                    if is_valid_placeholder_ident(&inner) {
                        placeholders.push(Placeholder::Named(inner));
                    } else {
                        syntax_errors.push(format!(
                            "invalid compat placeholder '%{{{inner}}}' at char {i}"
                        ));
                    }
                    i = close_idx + 1;
                    continue;
                }

                // Printf positional `%1$s` or sequential `%s`, `%.2f`, `%04d`, etc.
                let mut j = i + 1;
                let mut pos_num: Option<usize> = None;
                let num_start = j;
                while j < len && chars[j].is_ascii_digit() {
                    j += 1;
                }
                if j > num_start && j < len && chars[j] == '$' {
                    let num_str: String = chars[num_start..j].iter().collect();
                    pos_num = num_str.parse::<usize>().ok();
                    j += 1;
                } else {
                    j = i + 1;
                }
                // Optional flags, width, precision (`-`, `+`, ` `, `#`, `0`, digits, `.digits`)
                while j < len && matches!(chars[j], '-' | '+' | ' ' | '#' | '0'..='9' | '.') {
                    j += 1;
                }
                if j < len && is_printf_spec(chars[j]) {
                    let spec = canonical_printf_spec(chars[j]);
                    if let Some(position) = pos_num {
                        if position == 0 {
                            syntax_errors
                                .push(format!("printf positional index must be >= 1 at char {i}"));
                        } else {
                            placeholders.push(Placeholder::PrintfPositional { position, spec });
                        }
                    } else {
                        placeholders.push(Placeholder::Printf {
                            index: seq_printf_idx,
                            spec,
                        });
                        seq_printf_idx += 1;
                    }
                    i = j + 1;
                } else {
                    syntax_errors.push(format!("invalid printf specifier at char {i}"));
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }

    ParsedPlaceholders {
        placeholders,
        syntax_errors,
    }
}

fn is_valid_placeholder_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

fn is_printf_spec(c: char) -> bool {
    matches!(
        c,
        's' | 'd' | 'i' | 'u' | 'f' | 'e' | 'E' | 'g' | 'G' | 'x' | 'X' | 'o' | 'c' | 'q'
    )
}

fn canonical_printf_spec(c: char) -> char {
    match c {
        'i' | 'u' | 'x' | 'X' | 'o' => 'd',
        'e' | 'E' | 'g' | 'G' => 'f',
        'q' => 's',
        other => other,
    }
}

/// Validates that `target_text` preserves all placeholders declared in `base_text`.
///
/// Named (`{name}` / `%{name}`) and explicitly positional (`{0}`, `%1$s`) placeholders may appear
/// in any order in the translation; sequential printf specifiers (`%s`, `%d`, `%f`) must match in
/// count and canonical type order.
pub fn validate_placeholder_parity(base_text: &str, target_text: &str) -> Vec<String> {
    let mut issues = Vec::new();
    let base = extract_placeholders(base_text);
    let target = extract_placeholders(target_text);

    for err in &base.syntax_errors {
        issues.push(format!("base template syntax error: {err}"));
    }
    for err in &target.syntax_errors {
        issues.push(format!("translation syntax error: {err}"));
    }

    let base_named: BTreeSet<&str> = base
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::Named(n) => Some(n.as_str()),
            _ => None,
        })
        .collect();
    let target_named: BTreeSet<&str> = target
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::Named(n) => Some(n.as_str()),
            _ => None,
        })
        .collect();

    for missing in base_named.difference(&target_named) {
        issues.push(format!("missing named placeholder '{{{missing}}}'"));
    }
    for extra in target_named.difference(&base_named) {
        issues.push(format!("unexpected named placeholder '{{{extra}}}'"));
    }

    let base_pos: BTreeSet<usize> = base
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::Positional(i) => Some(*i),
            _ => None,
        })
        .collect();
    let target_pos: BTreeSet<usize> = target
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::Positional(i) => Some(*i),
            _ => None,
        })
        .collect();
    for missing in base_pos.difference(&target_pos) {
        issues.push(format!("missing positional placeholder '{{{missing}}}'"));
    }
    for extra in target_pos.difference(&base_pos) {
        issues.push(format!("unexpected positional placeholder '{{{extra}}}'"));
    }

    let base_ppos: BTreeMap<usize, char> = base
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::PrintfPositional { position, spec } => Some((*position, *spec)),
            _ => None,
        })
        .collect();
    let target_ppos: BTreeMap<usize, char> = target
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::PrintfPositional { position, spec } => Some((*position, *spec)),
            _ => None,
        })
        .collect();
    for (&pos, &spec) in &base_ppos {
        match target_ppos.get(&pos) {
            None => issues.push(format!("missing positional printf placeholder '%{pos}${spec}'")),
            Some(&t_spec) if t_spec != spec => issues.push(format!(
                "type mismatch for positional printf placeholder %{pos}: expected '%{pos}${spec}', found '%{pos}${t_spec}'"
            )),
            _ => {}
        }
    }
    for (&pos, &spec) in &target_ppos {
        if !base_ppos.contains_key(&pos) {
            issues.push(format!(
                "unexpected positional printf placeholder '%{pos}${spec}'"
            ));
        }
    }

    let base_seq: Vec<char> = base
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::Printf { spec, .. } => Some(*spec),
            _ => None,
        })
        .collect();
    let target_seq: Vec<char> = target
        .placeholders
        .iter()
        .filter_map(|p| match p {
            Placeholder::Printf { spec, .. } => Some(*spec),
            _ => None,
        })
        .collect();
    if base_seq != target_seq {
        issues.push(format!(
            "printf placeholder mismatch: base expects [{}], translation has [{}]",
            base_seq
                .iter()
                .map(|c| format!("%{c}"))
                .collect::<Vec<_>>()
                .join(", "),
            target_seq
                .iter()
                .map(|c| format!("%{c}"))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }

    issues
}

/// Formats a translation template substituting named (`{name}`, `%{name}`), positional (`{0}`, `%1$s`),
/// and sequential printf (`%s`, `%d`, `%f`) placeholders safely across arbitrary UTF-8 strings.
pub fn format_translation(
    template: &str,
    named: &BTreeMap<String, String>,
    positional: &[String],
) -> String {
    let chars: Vec<char> = template.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(template.len());
    let mut i = 0usize;
    let mut seq_idx = 0usize;

    while i < len {
        match chars[i] {
            '{' => {
                if i + 1 < len && chars[i + 1] == '{' {
                    out.push('{');
                    i += 2;
                    continue;
                }
                if let Some(close) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let close_idx = i + 1 + close;
                    let key: String = chars[i + 1..close_idx].iter().collect();
                    let k = key.trim();
                    if let Ok(pos) = k.parse::<usize>() {
                        if let Some(val) = positional.get(pos) {
                            out.push_str(val);
                        } else {
                            out.push('{');
                            out.push_str(&key);
                            out.push('}');
                        }
                    } else if let Some(val) = named.get(k) {
                        out.push_str(val);
                    } else {
                        out.push('{');
                        out.push_str(&key);
                        out.push('}');
                    }
                    i = close_idx + 1;
                } else {
                    out.push('{');
                    i += 1;
                }
            }
            '}' => {
                if i + 1 < len && chars[i + 1] == '}' {
                    out.push('}');
                    i += 2;
                } else {
                    out.push('}');
                    i += 1;
                }
            }
            '%' => {
                if i + 1 < len && chars[i + 1] == '%' {
                    out.push('%');
                    i += 2;
                    continue;
                }
                if i + 1 < len
                    && chars[i + 1] == '{'
                    && let Some(close) = chars[i + 2..].iter().position(|&c| c == '}')
                {
                    let close_idx = i + 2 + close;
                    let key: String = chars[i + 2..close_idx].iter().collect();
                    if let Some(val) = named.get(key.trim()) {
                        out.push_str(val);
                    } else {
                        out.push_str("%{");
                        out.push_str(&key);
                        out.push('}');
                    }
                    i = close_idx + 1;
                    continue;
                }
                let mut j = i + 1;
                let mut pos_num: Option<usize> = None;
                let num_start = j;
                while j < len && chars[j].is_ascii_digit() {
                    j += 1;
                }
                if j > num_start && j < len && chars[j] == '$' {
                    let num_str: String = chars[num_start..j].iter().collect();
                    pos_num = num_str.parse::<usize>().ok();
                    j += 1;
                } else {
                    j = i + 1;
                }
                while j < len && matches!(chars[j], '-' | '+' | ' ' | '#' | '0'..='9' | '.') {
                    j += 1;
                }
                if j < len && is_printf_spec(chars[j]) {
                    let idx = match pos_num {
                        Some(p) if p > 0 => p - 1,
                        _ => {
                            let cur = seq_idx;
                            seq_idx += 1;
                            cur
                        }
                    };
                    if let Some(val) = positional.get(idx) {
                        out.push_str(val);
                    } else {
                        for &c in &chars[i..=j] {
                            out.push(c);
                        }
                    }
                    i = j + 1;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }

    out
}

/// One parsed language catalog (flattened dot-separated keys -> UTF-8 strings).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocaleCatalog {
    pub locale: String,
    pub source_path: Option<PathBuf>,
    pub entries: BTreeMap<String, String>,
}

impl LocaleCatalog {
    pub fn new(locale: &str) -> Result<Self, LocaleError> {
        Ok(Self {
            locale: normalize_locale_tag(locale)?,
            source_path: None,
            entries: BTreeMap::new(),
        })
    }

    /// Parses a flat or nested UTF-8 JSON object into a [`LocaleCatalog`].
    pub fn from_json_str(locale: &str, json: &str, path_label: &str) -> Result<Self, LocaleError> {
        let norm_locale = normalize_locale_tag(locale)?;
        let mut parser = JsonCatalogParser::new(json, path_label);
        let entries = parser.parse_root_object()?;
        Ok(Self {
            locale: norm_locale,
            source_path: Some(PathBuf::from(path_label)),
            entries,
        })
    }

    /// Loads and strictly validates a UTF-8 JSON catalog file (rejecting symlinks & oversized files).
    pub fn load_file(locale: &str, path: &Path) -> Result<Self, LocaleError> {
        let meta = fs::symlink_metadata(path).map_err(|e| LocaleError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        if meta.file_type().is_symlink() {
            return Err(LocaleError::UnsafePath(path.display().to_string()));
        }
        if meta.len() > MAX_LOCALE_FILE_BYTES {
            return Err(LocaleError::FileTooLarge {
                path: path.display().to_string(),
                max: MAX_LOCALE_FILE_BYTES,
            });
        }
        let raw = fs::read(path).map_err(|e| LocaleError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        let text = String::from_utf8(raw)
            .map_err(|_| LocaleError::InvalidUtf8(path.display().to_string()))?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let mut cat = Self::from_json_str(locale, text, &path.display().to_string())?;
        cat.source_path = Some(path.to_path_buf());
        Ok(cat)
    }

    pub fn to_pretty_json(&self) -> String {
        let mut out = String::from("{\n");
        for (idx, (k, v)) in self.entries.iter().enumerate() {
            let comma = if idx + 1 < self.entries.len() {
                ","
            } else {
                ""
            };
            out.push_str(&format!(
                "  \"{}\": \"{}\"{comma}\n",
                escape_json_str(k),
                escape_json_str(v)
            ));
        }
        out.push('}');
        out.push('\n');
        out
    }
}

/// Collection of translation catalogs scoped to one resource namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceLocaleSet {
    pub namespace: String,
    pub default_locale: String,
    pub fallbacks: Vec<String>,
    pub catalogs: BTreeMap<String, LocaleCatalog>,
}

impl ResourceLocaleSet {
    pub fn new(namespace: &str) -> Result<Self, LocaleError> {
        if validate_resource_name(namespace).is_err() {
            return Err(LocaleError::InvalidNamespace(namespace.to_owned()));
        }
        Ok(Self {
            namespace: namespace.to_owned(),
            default_locale: DEFAULT_BASE_LOCALE.to_owned(),
            fallbacks: Vec::new(),
            catalogs: BTreeMap::new(),
        })
    }

    pub fn set_default_locale(&mut self, locale: &str) -> Result<(), LocaleError> {
        self.default_locale = normalize_locale_tag(locale)?;
        Ok(())
    }

    pub fn set_fallbacks(&mut self, fallbacks: &[String]) -> Result<(), LocaleError> {
        let mut clean = Vec::with_capacity(fallbacks.len());
        for fb in fallbacks {
            clean.push(normalize_locale_tag(fb)?);
        }
        self.fallbacks = clean;
        Ok(())
    }

    pub fn insert_catalog(&mut self, catalog: LocaleCatalog) {
        self.catalogs.insert(catalog.locale.clone(), catalog);
    }

    /// Loads `<resource_dir>/locales/*.json` into a namespace-isolated [`ResourceLocaleSet`].
    pub fn load_from_resource_dir(
        namespace: &str,
        resource_dir: &Path,
    ) -> Result<Self, LocaleError> {
        let mut set = Self::new(namespace)?;
        let locales_dir = resource_dir.join("locales");
        if !locales_dir.exists() {
            return Ok(set);
        }
        let dir_meta = fs::symlink_metadata(&locales_dir).map_err(|e| LocaleError::Io {
            path: locales_dir.display().to_string(),
            source: e,
        })?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(LocaleError::UnsafePath(locales_dir.display().to_string()));
        }

        let mut entries: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(&locales_dir).map_err(|e| LocaleError::Io {
            path: locales_dir.display().to_string(),
            source: e,
        })? {
            let entry = entry.map_err(|e| LocaleError::Io {
                path: locales_dir.display().to_string(),
                source: e,
            })?;
            let path = entry.path();
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            {
                entries.push(path);
            }
        }
        entries.sort();

        for path in entries {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| LocaleError::InvalidLocaleTag(path.display().to_string()))?;
            let cat = LocaleCatalog::load_file(stem, &path)?;
            if let Some(existing) = set.catalogs.get(&cat.locale) {
                return Err(LocaleError::DuplicateLocaleCatalog {
                    locale: cat.locale.clone(),
                    first_path: existing
                        .source_path
                        .as_ref()
                        .map_or_else(|| existing.locale.clone(), |p| p.display().to_string()),
                    second_path: path.display().to_string(),
                });
            }
            set.insert_catalog(cat);
        }
        Ok(set)
    }

    /// Resolves a key through `preferred -> parent -> fallbacks -> default_locale`.
    pub fn resolve<'a>(&'a self, preferred_locale: &str, key: &str) -> Option<(&'a str, &'a str)> {
        let chain = build_fallback_chain(preferred_locale, &self.fallbacks, &self.default_locale);
        for lang in &chain {
            if let Some(cat) = self.catalogs.get(lang.as_str())
                && let Some(val) = cat.entries.get(key)
                && !val.is_empty()
            {
                return Some((cat.locale.as_str(), val.as_str()));
            }
        }
        None
    }
}

/// Result of resolving and formatting a translation for a player.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslationResult {
    pub text: String,
    pub namespace: String,
    pub key: String,
    pub resolved_locale: String,
    pub used_fallback: bool,
}

/// Multi-resource registry keeping each resource's translations isolated by namespace
/// while tracking per-player language preferences.
#[derive(Clone, Debug, Default)]
pub struct LocaleRegistry {
    namespaces: BTreeMap<String, ResourceLocaleSet>,
    player_locales: BTreeMap<String, String>,
    global_default_locale: String,
}

impl LocaleRegistry {
    pub fn new() -> Self {
        Self {
            namespaces: BTreeMap::new(),
            player_locales: BTreeMap::new(),
            global_default_locale: DEFAULT_BASE_LOCALE.to_owned(),
        }
    }

    pub fn register_resource(&mut self, set: ResourceLocaleSet) {
        self.namespaces.insert(set.namespace.clone(), set);
    }

    pub fn namespace(&self, namespace: &str) -> Option<&ResourceLocaleSet> {
        self.namespaces.get(namespace)
    }

    pub fn set_player_locale(
        &mut self,
        player_key: impl Into<String>,
        locale: &str,
    ) -> Result<String, LocaleError> {
        let norm = normalize_locale_tag(locale)?;
        self.player_locales.insert(player_key.into(), norm.clone());
        Ok(norm)
    }

    pub fn get_player_locale(&self, player_key: &str) -> &str {
        self.player_locales
            .get(player_key)
            .map(String::as_str)
            .unwrap_or(&self.global_default_locale)
    }

    pub fn clear_player_locale(&mut self, player_key: &str) -> bool {
        self.player_locales.remove(player_key).is_some()
    }

    /// Cleans up a player's cached locale preference when disconnecting.
    pub fn on_player_disconnect(&mut self, player_key: &str) -> bool {
        self.clear_player_locale(player_key)
    }

    /// Cleans up stale locale state when a numeric player slot is reused by a new connection.
    pub fn on_player_reuse(&mut self, player_key: &str, previous_key: Option<&str>) -> bool {
        let prev_cleared = previous_key.is_some_and(|prev| self.clear_player_locale(prev));
        let cur_cleared = self.clear_player_locale(player_key);
        prev_cleared || cur_cleared
    }

    /// Translates `raw_key` (supporting `"namespace:key"` or local `"key"`) for `player_key`.
    pub fn translate_for_player(
        &self,
        player_key: &str,
        calling_namespace: &str,
        raw_key: &str,
        named: &BTreeMap<String, String>,
        positional: &[String],
    ) -> Option<TranslationResult> {
        let (ns, local_key) = split_namespaced_key(calling_namespace, raw_key);
        let set = self.namespaces.get(ns)?;
        let preferred = self.get_player_locale(player_key);
        let norm_pref =
            normalize_locale_tag(preferred).unwrap_or_else(|_| set.default_locale.clone());
        let (resolved_locale, template) = set.resolve(&norm_pref, local_key)?;
        let text = format_translation(template, named, positional);
        Some(TranslationResult {
            text,
            namespace: ns.to_owned(),
            key: local_key.to_owned(),
            resolved_locale: resolved_locale.to_owned(),
            used_fallback: resolved_locale != norm_pref,
        })
    }
}

/// Source `file:line` location where a translation key is referenced.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyReference {
    pub file: String,
    pub line: usize,
    pub namespace: Option<String>,
}

/// Call site where a translation helper was invoked with a dynamic (non-literal) expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicKeySite {
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

/// Result of statically scanning resource `.lua` and `.js` source files for translation keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyExtractionReport {
    pub files_scanned: usize,
    pub keys: BTreeMap<String, Vec<KeyReference>>,
    pub dynamic_sites: Vec<DynamicKeySite>,
}

/// Scans a single `.lua` or `.js` source text for static translation key literals and dynamic sites.
pub fn extract_keys_from_source(
    rel_file: &str,
    source: &str,
    is_lua: bool,
    report: &mut KeyExtractionReport,
) {
    report.files_scanned += 1;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let stripped = if is_lua {
        strip_lua_comments_preserving_lines(source)
    } else {
        strip_js_comments_preserving_lines(source)
    };

    const CALL_PATTERNS: &[(&str, usize)] = &[
        // (callee suffix, 0-based argument index carrying the translation key)
        ("AmericasMLocale.tFor", 1),
        ("AmericasMLocale.tNs", 1),
        ("AmericasMLocale.t", 0),
        ("AmericasMLocale.has", 0),
        ("lib.locale:tFor", 1),
        ("lib.locale:tNs", 1),
        ("lib.locale:t", 0),
        ("lib.locale:has", 0),
        ("lib.locale.tFor", 1),
        ("lib.locale.tNs", 1),
        ("lib.locale.t", 0),
        ("lib.locale.has", 0),
        ("locale:tFor", 1),
        ("locale:tNs", 1),
        ("locale:t", 0),
        ("locale:has", 0),
        ("locale.tFor", 1),
        ("locale.tNs", 1),
        ("locale.t", 0),
        ("locale.has", 0),
        ("i18n:tFor", 1),
        ("i18n:t", 0),
        ("i18n.tFor", 1),
        ("i18n.t", 0),
        ("Locale:tFor", 1),
        ("Locale:t", 0),
        ("Locale.tFor", 1),
        ("Locale.t", 0),
        ("L.tFor", 1),
        ("L.t", 0),
        ("L.has", 0),
        ("Lang:t", 0),
        ("TranslateCap", 0),
        ("Translate", 0),
        ("_U", 0),
        ("_", 0),
    ];

    let bytes = stripped.as_bytes();
    let mut line = 1usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        // Skip non-ASCII UTF-8 lead/continuation bytes safely (all callees are pure ASCII).
        if b >= 0x80 {
            i += 1;
            continue;
        }
        // Skip Lua long-bracket strings `[[...]]` / `[=[...]=]` so calls inside them aren't extracted.
        if is_lua
            && b == b'['
            && let Some((content_start, close_bytes)) = match_lua_long_bracket(bytes, i)
        {
            i = content_start;
            while i < bytes.len() {
                if bytes[i..].starts_with(&close_bytes) {
                    i += close_bytes.len();
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            continue;
        }
        // Skip string literals so calls mentioned inside strings are never falsely matched.
        if b == b'"' || b == b'\'' || (!is_lua && b == b'`') {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        let mut matched = false;
        for &(callee, key_arg_idx) in CALL_PATTERNS {
            if bytes[i..].starts_with(callee.as_bytes()) {
                // Ensure identifier boundary before callee (also allow `window.` / `globalThis.`
                // before `lib.locale.*` or `AmericasMLocale.*`).
                let allow_global_prefix =
                    callee.starts_with("lib.locale.") || callee.starts_with("AmericasMLocale.");
                let prev_ok = i == 0
                    || !is_ident_char(bytes[i - 1])
                    || (allow_global_prefix
                        && (bytes[..i].ends_with(b"window.")
                            || bytes[..i].ends_with(b"globalThis.")));
                let after_callee = i + callee.len();
                if !prev_ok || is_preceded_by_function_keyword(&bytes[..i]) {
                    continue;
                }
                // Skip whitespace between callee and `(`
                let mut k = after_callee;
                while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'(' {
                    matched = true;
                    let args_start = k + 1;
                    let arg_outcome =
                        extract_nth_call_arg(&stripped[args_start..], key_arg_idx, is_lua);
                    let ns_arg = if callee.ends_with(".tNs") || callee.ends_with(":tNs") {
                        match extract_nth_call_arg(&stripped[args_start..], 0, is_lua) {
                            CallArgKind::StaticLiteral(s) => Some(s),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    match arg_outcome {
                        CallArgKind::StaticLiteral(raw_key) => {
                            if !raw_key.is_empty() {
                                let (explicit_ns, final_key) = if let Some(ns) = ns_arg {
                                    (Some(ns), raw_key)
                                } else if let Some((ns, local)) = raw_key.split_once(':')
                                    && validate_resource_name(ns).is_ok()
                                    && !local.is_empty()
                                {
                                    (Some(ns.to_owned()), local.to_owned())
                                } else {
                                    (None, raw_key)
                                };
                                report
                                    .keys
                                    .entry(final_key)
                                    .or_default()
                                    .push(KeyReference {
                                        file: rel_file.to_owned(),
                                        line,
                                        namespace: explicit_ns,
                                    });
                            }
                        }
                        CallArgKind::Dynamic(snippet) => {
                            report.dynamic_sites.push(DynamicKeySite {
                                file: rel_file.to_owned(),
                                line,
                                snippet,
                            });
                        }
                        CallArgKind::Missing => {}
                    }
                    i = args_start;
                    break;
                }
            }
        }
        if !matched {
            i += 1;
        }
    }
}

/// Skips a JS template literal starting at the opening backtick, respecting `${...}` expressions.
fn skip_js_template_literal(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            i += 2;
            let mut expr_depth = 1i32;
            while i < bytes.len() && expr_depth > 0 {
                match bytes[i] {
                    b'"' | b'\'' => {
                        let q = bytes[i];
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                                i += 2;
                                continue;
                            }
                            if bytes[i] == q {
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                    }
                    b'`' => {
                        i = skip_js_template_literal(bytes, i);
                    }
                    b'{' => {
                        expr_depth += 1;
                        i += 1;
                    }
                    b'}' => {
                        expr_depth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        if bytes[i] == b'`' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn match_lua_long_bracket(bytes: &[u8], i: usize) -> Option<(usize, Vec<u8>)> {
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = i + 1;
    let mut eqs = 0usize;
    while j < bytes.len() && bytes[j] == b'=' {
        eqs += 1;
        j += 1;
    }
    if bytes.get(j) == Some(&b'[') {
        let mut close = Vec::with_capacity(eqs + 2);
        close.push(b']');
        close.resize(eqs + 1, b'=');
        close.push(b']');
        Some((j + 1, close))
    } else {
        None
    }
}

enum CallArgKind {
    StaticLiteral(String),
    Dynamic(String),
    Missing,
}

fn extract_nth_call_arg(
    after_open_paren: &str,
    target_arg_idx: usize,
    is_lua: bool,
) -> CallArgKind {
    let bytes = after_open_paren.as_bytes();
    let mut i = 0usize;
    let mut arg_idx = 0usize;
    let mut depth = 0i32;

    while arg_idx < target_arg_idx && i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'`' if !is_lua => {
                i = skip_js_template_literal(bytes, i);
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                if depth == 0 {
                    return CallArgKind::Missing;
                }
                depth -= 1;
                i += 1;
            }
            b',' if depth == 0 => {
                arg_idx += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }

    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] == b')' {
        return CallArgKind::Missing;
    }

    // Grab the argument slice up to next top-level `,` or `)`
    let arg_start = i;
    let mut j = i;
    let mut arg_depth = 0i32;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'"' || b == b'\'' {
            j += 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b {
                    j += 1;
                    break;
                }
                j += 1;
            }
            continue;
        }
        if !is_lua && b == b'`' {
            j = skip_js_template_literal(bytes, j);
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => arg_depth += 1,
            b')' | b']' | b'}' => {
                if arg_depth == 0 {
                    break;
                }
                arg_depth -= 1;
            }
            b',' if arg_depth == 0 => break,
            _ => {}
        }
        j += 1;
    }

    let raw_arg = after_open_paren[arg_start..j].trim();
    if raw_arg.is_empty() {
        return CallArgKind::Missing;
    }

    // Check if the ENTIRE argument is a single quoted literal (no `..` or `+` concatenation).
    if let Some(lit) = parse_exact_string_literal(raw_arg) {
        return CallArgKind::StaticLiteral(lit);
    }

    let snippet: String = raw_arg.chars().take(64).collect();
    CallArgKind::Dynamic(snippet)
}

fn parse_exact_string_literal(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if q != b'"' && q != b'\'' {
        return None;
    }
    let mut out = String::new();
    let mut i = 1usize;
    while i < bytes.len() {
        let ch = raw[i..].chars().next()?;
        if ch as u32 == u32::from(q) {
            return if i + 1 == bytes.len() {
                Some(out)
            } else {
                None // trailing expression like `"prefix." .. x` -> dynamic!
            };
        }
        if ch == '\\' {
            i += 1;
            let esc = raw[i..].chars().next()?;
            i += esc.len_utf8();
            match esc {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                other => out.push(other),
            }
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b':'
}

/// Returns true when the token immediately preceding `prefix` is the `function` keyword
/// (so `function Locale.t(key)` / `function Translate(key)` declarations are never treated as call sites).
fn is_preceded_by_function_keyword(prefix: &[u8]) -> bool {
    let mut end = prefix.len();
    while end > 0 && matches!(prefix[end - 1], b' ' | b'\t' | b'\r' | b'\n') {
        end -= 1;
    }
    if end == prefix.len() || end < b"function".len() {
        return false;
    }
    let kw_start = end - b"function".len();
    &prefix[kw_start..end] == b"function" && (kw_start == 0 || !is_ident_char(prefix[kw_start - 1]))
}

fn strip_lua_comments_preserving_lines(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Quoted string literal (`"..."` or `'...'`): copy verbatim.
        if b == b'"' || b == b'\'' {
            let q = b;
            out.push(q);
            i += 1;
            while i < bytes.len() {
                let cur = bytes[i];
                out.push(cur);
                i += 1;
                if cur == b'\\' && i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                } else if cur == q {
                    break;
                }
            }
            continue;
        }
        // Long-bracket string literal (`[[...]]` / `[=[...]=]`): copy verbatim so `--` inside
        // long strings is never stripped as a comment.
        if b == b'['
            && let Some((content_start, close_bytes)) = match_lua_long_bracket(bytes, i)
        {
            out.extend_from_slice(&bytes[i..content_start]);
            i = content_start;
            while i < bytes.len() {
                if bytes[i..].starts_with(&close_bytes) {
                    out.extend_from_slice(&close_bytes);
                    i += close_bytes.len();
                    break;
                }
                out.push(bytes[i]);
                i += 1;
            }
            continue;
        }
        // Lua comments (`--...` or `--[[...]]` / `--[=[...]=]`): strip while preserving `\n`.
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            if let Some((content_start, close_bytes)) = match_lua_long_bracket(bytes, i + 2) {
                i = content_start;
                while i < bytes.len() {
                    if bytes[i..].starts_with(&close_bytes) {
                        i += close_bytes.len();
                        break;
                    }
                    if bytes[i] == b'\n' {
                        out.push(b'\n');
                    }
                    i += 1;
                }
                continue;
            }
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_owned())
}

fn strip_js_comments_preserving_lines(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' || b == b'`' {
            let q = b;
            out.push(q);
            i += 1;
            while i < bytes.len() {
                let cur = bytes[i];
                out.push(cur);
                i += 1;
                if cur == b'\\' && i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                } else if cur == q {
                    break;
                }
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_owned())
}

/// Recursively scans all `.lua`, `.js`, `.mjs`, `.cjs`, `.ts`, `.jsx`, and `.tsx` files inside `resource_dir`.
///
/// Surfaces symlinks and oversized script files explicitly rather than silently skipping them.
pub fn scan_resource_sources(resource_dir: &Path) -> Result<KeyExtractionReport, LocaleError> {
    let mut report = KeyExtractionReport::default();
    let mut files = Vec::new();
    collect_script_files(resource_dir, resource_dir, &mut files)?;
    files.sort();
    for (rel, full, is_lua) in files {
        let meta = fs::symlink_metadata(&full).map_err(|e| LocaleError::Io {
            path: full.display().to_string(),
            source: e,
        })?;
        if meta.file_type().is_symlink() {
            return Err(LocaleError::UnsafePath(full.display().to_string()));
        }
        if meta.len() > MAX_LOCALE_FILE_BYTES {
            return Err(LocaleError::FileTooLarge {
                path: full.display().to_string(),
                max: MAX_LOCALE_FILE_BYTES,
            });
        }
        let raw = fs::read(&full).map_err(|e| LocaleError::Io {
            path: full.display().to_string(),
            source: e,
        })?;
        let text = String::from_utf8(raw)
            .map_err(|_| LocaleError::InvalidUtf8(full.display().to_string()))?;
        extract_keys_from_source(&rel, &text, is_lua, &mut report);
    }
    Ok(report)
}

fn collect_script_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf, bool)>,
) -> Result<(), LocaleError> {
    for entry in fs::read_dir(dir).map_err(|e| LocaleError::Io {
        path: dir.display().to_string(),
        source: e,
    })? {
        let entry = entry.map_err(|e| LocaleError::Io {
            path: dir.display().to_string(),
            source: e,
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| LocaleError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        if meta.file_type().is_symlink() {
            return Err(LocaleError::UnsafePath(path.display().to_string()));
        }
        if meta.is_dir() {
            let name = entry.file_name();
            if name == "locales" || name == "node_modules" || name == ".git" {
                continue;
            }
            collect_script_files(root, &path, out)?;
        } else if meta.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_lua = match ext.as_str() {
                "lua" => true,
                "js" | "mjs" | "cjs" | "ts" | "jsx" | "tsx" => false,
                _ => continue,
            };
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path, is_lua));
        }
    }
    Ok(())
}

/// Severity level for i18n validation diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum I18nSeverity {
    Error,
    Warning,
}

impl I18nSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Machine-readable diagnostic category for F17 resource translation validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum I18nDiagnosticKind {
    MissingInBase,
    MissingTranslation,
    EmptyTranslation,
    PlaceholderMismatch,
    PlaceholderSyntax,
    UnusedKey,
    DynamicKeyUsage,
    MissingBaseCatalog,
}

impl I18nDiagnosticKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingInBase => "missing_in_base",
            Self::MissingTranslation => "missing_translation",
            Self::EmptyTranslation => "empty_translation",
            Self::PlaceholderMismatch => "placeholder_mismatch",
            Self::PlaceholderSyntax => "placeholder_syntax",
            Self::UnusedKey => "unused_key",
            Self::DynamicKeyUsage => "dynamic_key_usage",
            Self::MissingBaseCatalog => "missing_base_catalog",
        }
    }
}

/// Single diagnostic emitted by [`validate_resource_i18n`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct I18nDiagnostic {
    pub severity: I18nSeverity,
    pub kind: I18nDiagnosticKind,
    pub resource: String,
    pub locale: Option<String>,
    pub key: Option<String>,
    pub location: Option<String>,
    pub message: String,
}

impl fmt::Display for I18nDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}][{}][{}]",
            self.severity.as_str().to_uppercase(),
            self.kind.as_str(),
            self.resource
        )?;
        if let Some(loc) = &self.locale {
            write!(f, "[{loc}]")?;
        }
        if let Some(k) = &self.key {
            write!(f, " key='{k}'")?;
        }
        if let Some(at) = &self.location {
            write!(f, " ({at})")?;
        }
        write!(f, ": {}", self.message)
    }
}

/// Complete i18n validation report for one resource directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct I18nValidationReport {
    pub resource: String,
    pub base_locale: String,
    pub locales_checked: Vec<String>,
    pub base_key_count: usize,
    pub extracted_key_count: usize,
    pub dynamic_sites: Vec<DynamicKeySite>,
    pub diagnostics: Vec<I18nDiagnostic>,
}

impl I18nValidationReport {
    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == I18nSeverity::Error)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == I18nSeverity::Warning)
            .count()
    }

    pub fn is_ok(&self, strict: bool) -> bool {
        self.error_count() == 0 && (!strict || self.warning_count() == 0)
    }

    pub fn to_json(&self) -> String {
        let locales_json: Vec<String> = self
            .locales_checked
            .iter()
            .map(|l| format!(r#""{}""#, escape_json_str(l)))
            .collect();
        let diags_json: Vec<String> = self
            .diagnostics
            .iter()
            .map(|d| {
                let loc = d
                    .locale
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), |s| format!(r#""{}""#, escape_json_str(s)));
                let key = d
                    .key
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), |s| format!(r#""{}""#, escape_json_str(s)));
                let at = d
                    .location
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), |s| format!(r#""{}""#, escape_json_str(s)));
                format!(
                    r#"{{"severity":"{}","kind":"{}","resource":"{}","locale":{},"key":{},"location":{},"message":"{}"}}"#,
                    d.severity.as_str(),
                    d.kind.as_str(),
                    escape_json_str(&d.resource),
                    loc,
                    key,
                    at,
                    escape_json_str(&d.message),
                )
            })
            .collect();
        format!(
            r#"{{"resource":"{}","base_locale":"{}","locales_checked":[{}],"base_key_count":{},"extracted_key_count":{},"dynamic_site_count":{},"error_count":{},"warning_count":{},"diagnostics":[{}]}}"#,
            escape_json_str(&self.resource),
            escape_json_str(&self.base_locale),
            locales_json.join(","),
            self.base_key_count,
            self.extracted_key_count,
            self.dynamic_sites.len(),
            self.error_count(),
            self.warning_count(),
            diags_json.join(","),
        )
    }
}

/// Validates a resource directory's translation catalogs and static source key usage.
pub fn validate_resource_i18n(
    resource_name: &str,
    resource_dir: &Path,
    base_locale: &str,
) -> Result<I18nValidationReport, LocaleError> {
    let norm_base = normalize_locale_tag(base_locale)?;
    let set = ResourceLocaleSet::load_from_resource_dir(resource_name, resource_dir)?;
    let extraction = scan_resource_sources(resource_dir)?;

    let mut diagnostics = Vec::new();
    let locales_checked: Vec<String> = set.catalogs.keys().cloned().collect();

    // Filter extracted keys belonging to this resource's own namespace (or unqualified).
    let mut own_extracted: BTreeMap<&str, &[KeyReference]> = BTreeMap::new();
    for (key, refs) in &extraction.keys {
        if refs
            .iter()
            .any(|r| r.namespace.is_none() || r.namespace.as_deref() == Some(resource_name))
        {
            own_extracted.insert(key.as_str(), refs.as_slice());
        }
    }

    for site in &extraction.dynamic_sites {
        diagnostics.push(I18nDiagnostic {
            severity: I18nSeverity::Warning,
            kind: I18nDiagnosticKind::DynamicKeyUsage,
            resource: resource_name.to_owned(),
            locale: None,
            key: None,
            location: Some(format!("{}:{}", site.file, site.line)),
            message: format!(
                "dynamic translation key expression '{}' cannot be statically verified for unused-key detection",
                site.snippet
            ),
        });
    }

    let Some(base_cat) = set.catalogs.get(&norm_base) else {
        if !set.catalogs.is_empty() || !own_extracted.is_empty() {
            diagnostics.push(I18nDiagnostic {
                severity: I18nSeverity::Error,
                kind: I18nDiagnosticKind::MissingBaseCatalog,
                resource: resource_name.to_owned(),
                locale: Some(norm_base.clone()),
                key: None,
                location: None,
                message: format!("base locale catalog 'locales/{norm_base}.json' is missing"),
            });
        }
        return Ok(I18nValidationReport {
            resource: resource_name.to_owned(),
            base_locale: norm_base,
            locales_checked,
            base_key_count: 0,
            extracted_key_count: own_extracted.len(),
            dynamic_sites: extraction.dynamic_sites,
            diagnostics,
        });
    };

    // 1. Validate base catalog placeholder syntax.
    for (key, base_text) in &base_cat.entries {
        let parsed = extract_placeholders(base_text);
        for err in parsed.syntax_errors {
            diagnostics.push(I18nDiagnostic {
                severity: I18nSeverity::Error,
                kind: I18nDiagnosticKind::PlaceholderSyntax,
                resource: resource_name.to_owned(),
                locale: Some(norm_base.clone()),
                key: Some(key.clone()),
                location: base_cat
                    .source_path
                    .as_ref()
                    .map(|p| p.display().to_string()),
                message: err,
            });
        }
    }

    // 2. Check statically extracted keys exist in base catalog.
    for (key, refs) in &own_extracted {
        if !base_cat.entries.contains_key(*key) {
            let loc = refs.first().map(|r| format!("{}:{}", r.file, r.line));
            diagnostics.push(I18nDiagnostic {
                severity: I18nSeverity::Error,
                kind: I18nDiagnosticKind::MissingInBase,
                resource: resource_name.to_owned(),
                locale: Some(norm_base.clone()),
                key: Some((*key).to_owned()),
                location: loc,
                message: format!(
                    "key '{key}' is referenced in code but missing from base catalog '{norm_base}'"
                ),
            });
        }
    }

    // 3. Check every non-base locale catalog against base catalog.
    for (lang, target_cat) in &set.catalogs {
        if lang == &norm_base {
            continue;
        }
        let target_loc = target_cat
            .source_path
            .as_ref()
            .map(|p| p.display().to_string());

        for (key, base_text) in &base_cat.entries {
            match target_cat.entries.get(key) {
                None => {
                    diagnostics.push(I18nDiagnostic {
                        severity: I18nSeverity::Error,
                        kind: I18nDiagnosticKind::MissingTranslation,
                        resource: resource_name.to_owned(),
                        locale: Some(lang.clone()),
                        key: Some(key.clone()),
                        location: target_loc.clone(),
                        message: format!("missing translation for key '{key}' in locale '{lang}'"),
                    });
                }
                Some(target_text)
                    if target_text.trim().is_empty() && !base_text.trim().is_empty() =>
                {
                    diagnostics.push(I18nDiagnostic {
                        severity: I18nSeverity::Warning,
                        kind: I18nDiagnosticKind::EmptyTranslation,
                        resource: resource_name.to_owned(),
                        locale: Some(lang.clone()),
                        key: Some(key.clone()),
                        location: target_loc.clone(),
                        message: format!("empty translation for key '{key}' in locale '{lang}'"),
                    });
                }
                Some(target_text) => {
                    for issue in validate_placeholder_parity(base_text, target_text) {
                        diagnostics.push(I18nDiagnostic {
                            severity: I18nSeverity::Error,
                            kind: I18nDiagnosticKind::PlaceholderMismatch,
                            resource: resource_name.to_owned(),
                            locale: Some(lang.clone()),
                            key: Some(key.clone()),
                            location: target_loc.clone(),
                            message: issue,
                        });
                    }
                }
            }
        }

        // Extra keys in target catalog not in base catalog.
        for key in target_cat.entries.keys() {
            if !base_cat.entries.contains_key(key) {
                diagnostics.push(I18nDiagnostic {
                    severity: I18nSeverity::Warning,
                    kind: I18nDiagnosticKind::UnusedKey,
                    resource: resource_name.to_owned(),
                    locale: Some(lang.clone()),
                    key: Some(key.clone()),
                    location: target_loc.clone(),
                    message: format!(
                        "key '{key}' exists in locale '{lang}' but not in base locale '{norm_base}'"
                    ),
                });
            }
        }
    }

    // 4. Static unused-key detection in base catalog (only when source files were scanned).
    if extraction.files_scanned > 0 {
        for key in base_cat.entries.keys() {
            if !own_extracted.contains_key(key.as_str()) {
                let dynamic_note = if extraction.dynamic_sites.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (note: {} dynamic key site(s) present)",
                        extraction.dynamic_sites.len()
                    )
                };
                diagnostics.push(I18nDiagnostic {
                    severity: I18nSeverity::Warning,
                    kind: I18nDiagnosticKind::UnusedKey,
                    resource: resource_name.to_owned(),
                    locale: Some(norm_base.clone()),
                    key: Some(key.clone()),
                    location: base_cat
                        .source_path
                        .as_ref()
                        .map(|p| p.display().to_string()),
                    message: format!(
                        "key '{key}' is defined in '{norm_base}' but has no static call site{dynamic_note}"
                    ),
                });
            }
        }
    }

    Ok(I18nValidationReport {
        resource: resource_name.to_owned(),
        base_locale: norm_base,
        locales_checked,
        base_key_count: base_cat.entries.len(),
        extracted_key_count: own_extracted.len(),
        dynamic_sites: extraction.dynamic_sites,
        diagnostics,
    })
}

/// Entry inside a generated translator template with source `file:line` references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatorTemplateEntry {
    pub key: String,
    pub source_text: String,
    pub translation: String,
    pub placeholders: Vec<String>,
    pub references: Vec<String>,
}

/// Generated translator template for one target locale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatorTemplate {
    pub resource: String,
    pub base_locale: String,
    pub target_locale: String,
    pub entries: Vec<TranslatorTemplateEntry>,
}

impl TranslatorTemplate {
    /// Serializes the full annotated translator template JSON (including `source_text`, `placeholders`, and `file:line` references).
    pub fn to_pretty_json(&self) -> String {
        let mut out = format!(
            "{{\n  \"_meta\": {{\n    \"resource\": \"{}\",\n    \"base_locale\": \"{}\",\n    \"target_locale\": \"{}\",\n    \"entry_count\": {}\n  }},\n  \"entries\": {{\n",
            escape_json_str(&self.resource),
            escape_json_str(&self.base_locale),
            escape_json_str(&self.target_locale),
            self.entries.len(),
        );
        for (idx, e) in self.entries.iter().enumerate() {
            let phs: Vec<String> = e
                .placeholders
                .iter()
                .map(|p| format!(r#""{}""#, escape_json_str(p)))
                .collect();
            let refs: Vec<String> = e
                .references
                .iter()
                .map(|r| format!(r#""{}""#, escape_json_str(r)))
                .collect();
            let comma = if idx + 1 < self.entries.len() {
                ","
            } else {
                ""
            };
            out.push_str(&format!(
                "    \"{}\": {{\n      \"source_text\": \"{}\",\n      \"translation\": \"{}\",\n      \"placeholders\": [{}],\n      \"references\": [{}]\n    }}{comma}\n",
                escape_json_str(&e.key),
                escape_json_str(&e.source_text),
                escape_json_str(&e.translation),
                phs.join(", "),
                refs.join(", "),
            ));
        }
        out.push_str("  }\n}\n");
        out
    }

    /// Exports a flat runtime-ready `locales/<target_locale>.json` catalog preserving existing translations.
    pub fn to_flat_catalog_json(&self) -> String {
        let mut cat = LocaleCatalog {
            locale: self.target_locale.clone(),
            source_path: None,
            entries: BTreeMap::new(),
        };
        for e in &self.entries {
            cat.entries.insert(e.key.clone(), e.translation.clone());
        }
        cat.to_pretty_json()
    }
}

/// Generates an annotated translator template combining base catalog entries, existing target
/// translations (if present), placeholder metadata, and exact source `file:line` references.
pub fn generate_translator_template(
    resource_name: &str,
    resource_dir: &Path,
    base_locale: &str,
    target_locale: &str,
) -> Result<TranslatorTemplate, LocaleError> {
    let norm_base = normalize_locale_tag(base_locale)?;
    let norm_target = normalize_locale_tag(target_locale)?;
    let set = ResourceLocaleSet::load_from_resource_dir(resource_name, resource_dir)?;
    let extraction = scan_resource_sources(resource_dir)?;

    let base_entries = set.catalogs.get(&norm_base).map(|c| &c.entries);
    let target_entries = set.catalogs.get(&norm_target).map(|c| &c.entries);

    let mut all_keys = BTreeSet::new();
    if let Some(base) = base_entries {
        for k in base.keys() {
            all_keys.insert(k.clone());
        }
    }
    for (k, refs) in &extraction.keys {
        if refs
            .iter()
            .any(|r| r.namespace.is_none() || r.namespace.as_deref() == Some(resource_name))
        {
            all_keys.insert(k.clone());
        }
    }

    let mut entries = Vec::with_capacity(all_keys.len());
    for key in all_keys {
        let source_text = base_entries
            .and_then(|b| b.get(&key))
            .cloned()
            .unwrap_or_default();
        let translation = target_entries
            .and_then(|t| t.get(&key))
            .cloned()
            .unwrap_or_default();
        let placeholders: Vec<String> = extract_placeholders(&source_text)
            .placeholders
            .into_iter()
            .map(|p| p.display_token())
            .collect();
        let mut refs: Vec<String> = extraction
            .keys
            .get(&key)
            .map(|list| {
                list.iter()
                    .filter(|r| {
                        r.namespace.is_none() || r.namespace.as_deref() == Some(resource_name)
                    })
                    .map(|r| format!("{}:{}", r.file, r.line))
                    .collect()
            })
            .unwrap_or_default();
        refs.sort();
        refs.dedup();

        entries.push(TranslatorTemplateEntry {
            key,
            source_text,
            translation,
            placeholders,
            references: refs,
        });
    }

    Ok(TranslatorTemplate {
        resource: resource_name.to_owned(),
        base_locale: norm_base,
        target_locale: norm_target,
        entries,
    })
}

/// Pure-Rust recursive descent JSON parser for flat & nested translation catalogs.
struct JsonCatalogParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
    path_label: &'a str,
}

impl<'a> JsonCatalogParser<'a> {
    fn new(src: &'a str, path_label: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
            path_label,
        }
    }

    fn err(&self, message: impl Into<String>) -> LocaleError {
        LocaleError::JsonSyntax {
            path: self.path_label.to_owned(),
            line: self.line,
            col: self.col,
            message: message.into(),
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' => {
                    self.pos += 1;
                    self.col += 1;
                }
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                    self.col = 1;
                }
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(b)
    }

    fn parse_root_object(&mut self) -> Result<BTreeMap<String, String>, LocaleError> {
        self.skip_ws();
        let mut out = BTreeMap::new();
        self.parse_object("", 0, &mut out)?;
        self.skip_ws();
        if self.pos < self.bytes.len() {
            return Err(self.err("unexpected trailing characters after JSON object"));
        }
        Ok(out)
    }

    fn parse_object(
        &mut self,
        prefix: &str,
        depth: usize,
        out: &mut BTreeMap<String, String>,
    ) -> Result<(), LocaleError> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.err("JSON catalog nesting depth exceeded"));
        }
        self.skip_ws();
        if self.advance_byte() != Some(b'{') {
            return Err(self.err("expected '{'"));
        }
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.advance_byte();
            return Ok(());
        }
        let mut seen_in_object = BTreeSet::new();
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            let full_key = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            if !seen_in_object.insert(key) {
                return Err(LocaleError::DuplicateKey {
                    path: self.path_label.to_owned(),
                    key: full_key,
                });
            }
            self.skip_ws();
            if self.advance_byte() != Some(b':') {
                return Err(self.err("expected ':' after object key"));
            }
            self.skip_ws();
            match self.peek() {
                Some(b'"') => {
                    let val = self.parse_string()?;
                    if out.contains_key(&full_key)
                        || out.keys().any(|k| k.starts_with(&format!("{full_key}.")))
                    {
                        return Err(LocaleError::DuplicateKey {
                            path: self.path_label.to_owned(),
                            key: full_key,
                        });
                    }
                    out.insert(full_key, val);
                }
                Some(b'{') => {
                    if out.contains_key(&full_key) {
                        return Err(LocaleError::DuplicateKey {
                            path: self.path_label.to_owned(),
                            key: full_key,
                        });
                    }
                    self.parse_object(&full_key, depth + 1, out)?;
                }
                _ => {
                    return Err(LocaleError::NonStringValue {
                        path: self.path_label.to_owned(),
                        key: full_key,
                    });
                }
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.advance_byte();
                }
                Some(b'}') => {
                    self.advance_byte();
                    return Ok(());
                }
                _ => return Err(self.err("expected ',' or '}' in JSON object")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, LocaleError> {
        if self.advance_byte() != Some(b'"') {
            return Err(self.err("expected '\"' to start JSON string"));
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let ch = self.src[self.pos..]
                .chars()
                .next()
                .ok_or_else(|| self.err("unterminated string"))?;
            self.pos += ch.len_utf8();
            if ch == '\n' {
                return Err(self.err("unescaped newline inside JSON string"));
            }
            self.col += 1;
            if ch == '"' {
                return Ok(out);
            }
            if ch == '\\' {
                let esc = self.src[self.pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| self.err("unterminated escape sequence"))?;
                self.pos += esc.len_utf8();
                self.col += 1;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex = self
                            .src
                            .get(self.pos..self.pos + 4)
                            .ok_or_else(|| self.err("truncated \\uXXXX escape"))?;
                        let code = u16::from_str_radix(hex, 16)
                            .map_err(|_| self.err("invalid hex in \\uXXXX escape"))?;
                        self.pos += 4;
                        self.col += 4;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.src.get(self.pos..self.pos + 2) != Some("\\u") {
                                return Err(self.err("unpaired UTF-16 high surrogate"));
                            }
                            let low_hex = self
                                .src
                                .get(self.pos + 2..self.pos + 6)
                                .ok_or_else(|| self.err("truncated UTF-16 low surrogate"))?;
                            let low = u16::from_str_radix(low_hex, 16)
                                .map_err(|_| self.err("invalid UTF-16 low surrogate hex"))?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(self.err("invalid UTF-16 low surrogate range"));
                            }
                            self.pos += 6;
                            self.col += 6;
                            let cp = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            let c = char::from_u32(cp)
                                .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                            out.push(c);
                        } else {
                            let c = char::from_u32(u32::from(code))
                                .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                            out.push(c);
                        }
                    }
                    other => return Err(self.err(format!("invalid JSON escape '\\{other}'"))),
                }
            } else if (ch as u32) < 0x20 {
                return Err(self.err("unescaped control character inside JSON string"));
            } else {
                out.push(ch);
            }
        }
        Err(self.err("unterminated JSON string"))
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_bcp47_tags_and_builds_fallback_chains() {
        assert_eq!(normalize_locale_tag("pt_br").unwrap(), "pt-BR");
        assert_eq!(normalize_locale_tag("zh-hans-cn").unwrap(), "zh-Hans-CN");
        assert_eq!(normalize_locale_tag("ES_419").unwrap(), "es-419");
        assert!(normalize_locale_tag("../etc").is_err());
        assert!(normalize_locale_tag("").is_err());

        let chain = build_fallback_chain("pt-BR", &["es-MX".to_owned()], "en");
        assert_eq!(chain, vec!["pt-BR", "pt", "es-MX", "es", "en"]);
    }

    #[test]
    fn validates_named_positional_and_printf_placeholders_including_unicode() {
        assert!(
            validate_placeholder_parity(
                "Hello {player}, you paid ${amount} (%d items, {0})",
                "Olá {player}, você pagou ${amount} (%d itens, {0}) — 日本語 🎉"
            )
            .is_empty()
        );
        // Reordered named placeholders are valid.
        assert!(
            validate_placeholder_parity(
                "{buyer} bought {item} from {seller}",
                "{seller} vendeu {item} para {buyer}"
            )
            .is_empty()
        );
        // Missing named placeholder caught.
        let issues = validate_placeholder_parity("Hello {player}", "Olá amigo");
        assert!(
            issues
                .iter()
                .any(|m| m.contains("missing named placeholder"))
        );

        // Printf type mismatch caught.
        let issues = validate_placeholder_parity("Balance: %d", "Saldo: %s");
        assert!(
            issues
                .iter()
                .any(|m| m.contains("printf placeholder mismatch"))
        );

        // Malformed unclosed brace caught.
        let issues = validate_placeholder_parity("Hello {player}", "Olá {player");
        assert!(issues.iter().any(|m| m.contains("unclosed")));
    }

    #[test]
    fn formats_unicode_named_positional_and_printf_strings() {
        let mut named = BTreeMap::new();
        named.insert("name".to_owned(), "José 日本語".to_owned());
        let pos = vec!["3".to_owned(), "Harbor City".to_owned()];
        let out = format_translation(
            "Welcome {name}! Slot {0} in %2$s (100%% ready, {{ok}})",
            &named,
            &pos,
        );
        assert_eq!(
            out,
            "Welcome José 日本語! Slot 3 in Harbor City (100% ready, {ok})"
        );
    }

    #[test]
    fn parses_nested_json_catalog_with_unicode_surrogate_pairs_and_rejects_dups() {
        let json = r#"{
            "shop": {
                "greeting": "Bem-vindo, {name}! \uD83D\uDE00",
                "price": "Preço: R$%s"
            }
        }"#;
        let cat = LocaleCatalog::from_json_str("pt-BR", json, "locales/pt-BR.json").unwrap();
        assert_eq!(
            cat.entries.get("shop.greeting").unwrap(),
            "Bem-vindo, {name}! 😀"
        );
        assert_eq!(cat.entries.get("shop.price").unwrap(), "Preço: R$%s");

        let dup = r#"{"a": {"b": "1"}, "a.b": "2"}"#;
        assert!(matches!(
            LocaleCatalog::from_json_str("en", dup, "dup.json"),
            Err(LocaleError::DuplicateKey { .. })
        ));
    }

    #[test]
    fn extracts_static_keys_and_flags_dynamic_sites_without_comment_false_positives() {
        let lua = r#"
            -- lib.locale.t("commented.out")
            --[[
                _U("block.commented")
            ]]
            local a = lib.locale.t("shop.welcome", { name = "Kai" })
            local b = lib.locale.tFor(src, "shop.paid", { amount = 50 })
            local c = lib.locale.t("other-res:shared.ok")
            local d = lib.locale.t(dynamicKey)
            local e = _U("legacy.item")
        "#;
        let mut rep = KeyExtractionReport::default();
        extract_keys_from_source("server/main.lua", lua, true, &mut rep);

        assert!(!rep.keys.contains_key("commented.out"));
        assert!(!rep.keys.contains_key("block.commented"));
        assert_eq!(rep.keys["shop.welcome"][0].line, 6);
        assert_eq!(rep.keys["shop.paid"][0].line, 7);
        assert_eq!(
            rep.keys["shared.ok"][0].namespace.as_deref(),
            Some("other-res")
        );
        assert_eq!(rep.keys["legacy.item"][0].line, 10);
        assert_eq!(rep.dynamic_sites.len(), 1);
        assert_eq!(rep.dynamic_sites[0].line, 9);
    }

    #[test]
    fn extractor_handles_utf8_bom_multibyte_comments_long_strings_js_templates_and_americasm_locale()
     {
        let lua = "\u{feff}--[[ Tradução Português / 日本語 🎉 ]]\n\
            local doc = [[ lib.locale.t(\"inside.long.string\") -- Olá ]]\n\
            local doc2 = [=[ lib.locale.t(\"inside.eq.long\") ]=]\n\
            local msg = lib.locale.t(\"real.lua.key\")\n";
        let mut lua_rep = KeyExtractionReport::default();
        extract_keys_from_source("server/i18n.lua", lua, true, &mut lua_rep);
        assert!(!lua_rep.keys.contains_key("inside.long.string"));
        assert!(!lua_rep.keys.contains_key("inside.eq.long"));
        assert_eq!(lua_rep.keys["real.lua.key"][0].line, 4);

        let js = "\u{feff}/* Olá 日本語 🎉 */\n\
            const preço = 10;\n\
            const a = locale.tFor(`id,${preço},extra`, \"js.template.arg0\");\n\
            const b = AmericasMLocale.t(\"js.global.key\");\n\
            const c = window.lib.locale.t(\"js.window.key\");\n\
            const d = globalThis.AmericasMLocale.tFor(src, \"js.globalthis.key\");\n";
        let mut js_rep = KeyExtractionReport::default();
        extract_keys_from_source("client/i18n.js", js, false, &mut js_rep);
        assert_eq!(js_rep.keys["js.template.arg0"][0].line, 3);
        assert_eq!(js_rep.keys["js.global.key"][0].line, 4);
        assert_eq!(js_rep.keys["js.window.key"][0].line, 5);
        assert_eq!(js_rep.keys["js.globalthis.key"][0].line, 6);
    }

    #[test]
    fn registry_isolates_resource_namespaces_and_honors_per_player_locale_fallback() {
        let mut reg = LocaleRegistry::new();

        let mut shop = ResourceLocaleSet::new("my-shop").unwrap();
        shop.insert_catalog(
            LocaleCatalog::from_json_str(
                "en",
                r#"{"title":"Shop","only_en":"English item"}"#,
                "en.json",
            )
            .unwrap(),
        );
        shop.insert_catalog(
            LocaleCatalog::from_json_str("pt", r#"{"title":"Loja"}"#, "pt.json").unwrap(),
        );

        let mut jobs = ResourceLocaleSet::new("my-jobs").unwrap();
        jobs.insert_catalog(
            LocaleCatalog::from_json_str("en", r#"{"title":"Jobs"}"#, "en.json").unwrap(),
        );
        jobs.insert_catalog(
            LocaleCatalog::from_json_str("pt-BR", r#"{"title":"Empregos"}"#, "pt-BR.json").unwrap(),
        );

        reg.register_resource(shop);
        reg.register_resource(jobs);
        reg.set_player_locale("cta:player1", "pt-BR").unwrap();

        let empty_named = BTreeMap::new();
        // pt-BR falls back to pt for my-shop:title
        let r1 = reg
            .translate_for_player("cta:player1", "my-shop", "title", &empty_named, &[])
            .unwrap();
        assert_eq!(r1.text, "Loja");
        assert_eq!(r1.resolved_locale, "pt");
        assert!(r1.used_fallback);

        // pt-BR matches directly for my-jobs:title (no namespace collision!)
        let r2 = reg
            .translate_for_player("cta:player1", "my-jobs", "title", &empty_named, &[])
            .unwrap();
        assert_eq!(r2.text, "Empregos");
        assert_eq!(r2.resolved_locale, "pt-BR");
        assert!(!r2.used_fallback);

        // Cross-namespace call `my-shop:only_en` falls back all the way to `en`
        let r3 = reg
            .translate_for_player(
                "cta:player1",
                "my-jobs",
                "my-shop:only_en",
                &empty_named,
                &[],
            )
            .unwrap();
        assert_eq!(r3.text, "English item");
        assert_eq!(r3.resolved_locale, "en");
        assert!(r3.used_fallback);
    }
}

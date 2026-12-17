//! Pure-Rust AOB byte-pattern scanner, RIP-rel32 / `E8 rel32` target extractor,
//! TLS-redirect-safe pattern sanitizer, and generic TOML [`SignatureProfile`] loader.
//!
//! This crate contains no target-specific byte patterns, offsets, or binary hashes;
//! all signature definitions are supplied at runtime by the caller or loaded from a
//! user-provided TOML profile.

#![forbid(unsafe_code)]

pub mod pe_version;
pub mod title_builds;

pub use title_builds::{TitleBuild, TitleBuildTable, TitleStatus};

use std::collections::BTreeMap;
use std::path::Path;

use memchr::memmem;
use thiserror::Error;

/// Errors returned while parsing AOB patterns, loading profiles, or resolving signatures.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum AobError {
    #[error("AOB pattern is empty")]
    EmptyPattern,
    #[error("invalid hex token '{0}' in AOB pattern")]
    InvalidHexToken(String),
    #[error("AOB pattern must contain at least one non-wildcard byte")]
    NoAnchorBytes,
    #[error("signature '{name}' not found")]
    NotFound { name: String },
    #[error("signature '{name}' matched {count} times (expected 1 unique match)")]
    Ambiguous { name: String, count: usize },
    #[error("signature '{name}' resolved out of section bounds")]
    OutOfBounds { name: String },
    #[error("signature '{name}' expected opcode 0x{expected:02x} but found 0x{actual:02x}")]
    InvalidOpcode {
        name: String,
        expected: u8,
        actual: u8,
    },
    #[error("invalid PE binary: {0}")]
    InvalidPe(&'static str),
    #[error("invalid signature profile: {0}")]
    InvalidProfile(String),
    #[error("failed to read signature profile: {0}")]
    Io(String),
}

/// Compiled AOB pattern with SIMD longest-run anchor acceleration and pre-sliced non-anchor runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pattern {
    bytes: Vec<u8>,
    mask: Vec<bool>,
    anchor_offset: usize,
    anchor_len: usize,
    /// Non-wildcard `(start, end)` byte runs outside the primary anchor run for fast slice compare.
    extra_runs: Vec<(usize, usize)>,
}

impl Pattern {
    /// Parses an IDA-style byte pattern string (e.g. `"48 8B 05 ?? ?? ?? ?? 8B 41 0C"`).
    /// Accepts `?` or `??` as single-byte wildcards.
    pub fn parse(pattern: &str) -> Result<Self, AobError> {
        let mut bytes = Vec::new();
        let mut mask = Vec::new();
        for tok in pattern.split_whitespace() {
            if tok == "?" || tok == "??" {
                bytes.push(0);
                mask.push(false);
            } else if tok.len() == 2 {
                let b = u8::from_str_radix(tok, 16)
                    .map_err(|_| AobError::InvalidHexToken(tok.to_owned()))?;
                bytes.push(b);
                mask.push(true);
            } else {
                return Err(AobError::InvalidHexToken(tok.to_owned()));
            }
        }
        Self::from_parts(bytes, mask)
    }

    /// Parses an IDA-style pattern and wildcards any 9-byte `mov r64, gs:[0x58]`
    /// (`65 48/4C 8B ?? 25 58 00 00 00`) sequences that may be rewritten by host runtimes.
    pub fn parse_tls_safe(pattern: &str) -> Result<Self, AobError> {
        let mut pat = Self::parse(pattern)?;
        pat.wildcard_tls_gs58();
        Self::from_parts(pat.bytes, pat.mask)
    }

    fn from_parts(bytes: Vec<u8>, mask: Vec<bool>) -> Result<Self, AobError> {
        if bytes.is_empty() {
            return Err(AobError::EmptyPattern);
        }
        let (mut best_off, mut best_len) = (0usize, 0usize);
        let (mut cur_off, mut cur_len) = (0usize, 0usize);
        for (i, &solid) in mask.iter().enumerate() {
            if solid {
                if cur_len == 0 {
                    cur_off = i;
                }
                cur_len += 1;
                if cur_len > best_len {
                    best_off = cur_off;
                    best_len = cur_len;
                }
            } else {
                cur_len = 0;
            }
        }
        if best_len == 0 {
            return Err(AobError::NoAnchorBytes);
        }
        let anchor_end = best_off + best_len;
        let mut extra_runs = Vec::new();
        let mut i = 0usize;
        while i < mask.len() {
            if mask[i] && !(i >= best_off && i < anchor_end) {
                let start = i;
                while i < mask.len() && mask[i] && !(i >= best_off && i < anchor_end) {
                    i += 1;
                }
                extra_runs.push((start, i));
            } else {
                i += 1;
            }
        }
        Ok(Self {
            bytes,
            mask,
            anchor_offset: best_off,
            anchor_len: best_len,
            extra_runs,
        })
    }

    /// Wildcards any 9-byte `mov r64, gs:[0x58]` instruction (`65 48/4C 8B ?? 25 58 00 00 00`).
    pub fn wildcard_tls_gs58(&mut self) {
        let mut i = 0usize;
        while i + 9 <= self.bytes.len() {
            let is_gs58 = self.mask[i]
                && self.bytes[i] == 0x65
                && self.mask[i + 1]
                && matches!(self.bytes[i + 1], 0x48 | 0x4C)
                && self.mask[i + 2]
                && self.bytes[i + 2] == 0x8B
                && self.mask[i + 4]
                && self.bytes[i + 4] == 0x25
                && self.mask[i + 5..i + 9].iter().all(|&m| m)
                && self.bytes[i + 5..i + 9] == [0x58, 0x00, 0x00, 0x00];
            if is_gs58 {
                for k in 0..9 {
                    self.bytes[i + k] = 0;
                    self.mask[i + k] = false;
                }
                i += 9;
            } else {
                i += 1;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn mask(&self) -> &[bool] {
        &self.mask
    }

    #[inline]
    fn anchor(&self) -> &[u8] {
        &self.bytes[self.anchor_offset..self.anchor_offset + self.anchor_len]
    }

    /// Scans `haystack` using SIMD `memmem` anchor search and returns all matching byte offsets.
    pub fn find_all(&self, haystack: &[u8]) -> Vec<usize> {
        let plen = self.bytes.len();
        if haystack.len() < plen {
            return Vec::new();
        }
        let finder = memmem::Finder::new(self.anchor());
        let mut out = Vec::new();
        self.scan_window_with_finder(&finder, haystack, haystack.len() - plen + 1, |cand| {
            out.push(cand);
        });
        out
    }

    /// Scans `haystack` for matches whose start offset `cand < max_start` using a pre-built
    /// `memmem::Finder`, invoking `on_match(cand)` for each match with zero heap allocations.
    #[inline]
    fn scan_window_with_finder(
        &self,
        finder: &memmem::Finder<'_>,
        haystack: &[u8],
        max_start: usize,
        mut on_match: impl FnMut(usize),
    ) {
        let plen = self.bytes.len();
        if haystack.len() < plen || max_start == 0 {
            return;
        }
        let effective_max_start = max_start.min(haystack.len() - plen + 1);
        let search_start = self.anchor_offset;
        let search_end = effective_max_start + self.anchor_offset + self.anchor_len - 1;
        let search_slice = &haystack[search_start..search_end];

        let mut pos = 0usize;
        while let Some(rel) = finder.find(&search_slice[pos..]) {
            let cand = pos + rel;
            if self.extra_runs.is_empty() || self.matches_extra_at(&haystack[cand..cand + plen]) {
                on_match(cand);
            }
            pos = cand + 1;
            if pos + self.anchor_len > search_slice.len() {
                break;
            }
        }
    }

    /// Scans `haystack` and succeeds only if there is strictly 1 unique match.
    pub fn find_unique(&self, haystack: &[u8], name: &str) -> Result<usize, AobError> {
        let plen = self.bytes.len();
        if haystack.len() < plen {
            return Err(AobError::NotFound {
                name: name.to_owned(),
            });
        }
        let finder = memmem::Finder::new(self.anchor());
        let mut first = 0usize;
        let mut count = 0usize;
        self.scan_window_with_finder(&finder, haystack, haystack.len() - plen + 1, |cand| {
            if count == 0 {
                first = cand;
            }
            count += 1;
        });
        match count {
            0 => Err(AobError::NotFound {
                name: name.to_owned(),
            }),
            1 => Ok(first),
            _ => Err(AobError::Ambiguous {
                name: name.to_owned(),
                count,
            }),
        }
    }

    #[inline]
    fn matches_extra_at(&self, slice: &[u8]) -> bool {
        for &(start, end) in &self.extra_runs {
            if slice[start..end] != self.bytes[start..end] {
                return false;
            }
        }
        true
    }
}

/// How to turn a matched pattern offset into the target symbol's RVA.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ResolveKind {
    /// Target RVA is `match_rva + offset`.
    Direct { offset: isize },
    /// Reads a signed `i32` RIP-relative displacement at `match + disp_offset` and adds it
    /// to `match_rva + instr_end_offset`.
    RipRel32 {
        disp_offset: usize,
        instr_end_offset: usize,
    },
    /// Verifies an `0xE8` `call rel32` opcode at `match + call_offset` and resolves its target RVA.
    CallRel32 { call_offset: usize },
}

/// Criticality tier of an AOB signature.
///
/// Allows tiered resolution where missing `Cosmetic` / `Optional` (or non-boot `Sync`)
/// signatures degrade cleanly with a single diagnostic entry instead of aborting boot.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum SignatureTier {
    /// Required for client boot; resolution failure aborts startup.
    #[default]
    Critical,
    /// Required for multiplayer world/entity sync; degraded cleanly in tiered resolution.
    Sync,
    /// Cosmetic / UI polish (e.g. pause header branding); missing logs once and degrades cleanly.
    Cosmetic,
    /// Optional / opportunistic hook; missing degrades cleanly without failing boot.
    Optional,
}

impl SignatureTier {
    /// Parses a case-insensitive TOML tier name (`critical`, `sync`, `cosmetic`, `optional`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "critical" => Some(Self::Critical),
            "sync" => Some(Self::Sync),
            "cosmetic" => Some(Self::Cosmetic),
            "optional" => Some(Self::Optional),
            _ => None,
        }
    }

    /// Canonical lowercase name of this tier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Sync => "sync",
            Self::Cosmetic => "cosmetic",
            Self::Optional => "optional",
        }
    }

    /// Compact numeric tag (`0..=3`) for binary serialization.
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Critical => 0,
            Self::Sync => 1,
            Self::Cosmetic => 2,
            Self::Optional => 3,
        }
    }

    /// Decodes a compact numeric tag (`0..=3`).
    pub const fn from_u8(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Critical),
            1 => Some(Self::Sync),
            2 => Some(Self::Cosmetic),
            3 => Some(Self::Optional),
            _ => None,
        }
    }

    /// Returns `true` if failing to resolve this signature must abort client boot.
    pub const fn is_boot_fatal(self) -> bool {
        matches!(self, Self::Critical)
    }
}

/// Declarative runtime AOB signature descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signature {
    pub name: String,
    pub pattern: String,
    pub resolve: ResolveKind,
    pub tier: SignatureTier,
}

impl Signature {
    pub fn new(name: impl Into<String>, pattern: impl Into<String>, resolve: ResolveKind) -> Self {
        Self {
            name: name.into(),
            pattern: pattern.into(),
            resolve,
            tier: SignatureTier::Critical,
        }
    }

    /// Attaches an explicit [`SignatureTier`] to this signature descriptor.
    #[must_use]
    pub fn with_tier(mut self, tier: SignatureTier) -> Self {
        self.tier = tier;
        self
    }
}

/// Non-fatal signature resolution miss recorded during [`resolve_tiered`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MissingSignature {
    pub name: String,
    pub tier: SignatureTier,
    pub reason: String,
}

/// Result of [`resolve_tiered`]: all resolved RVAs, their `.text` match RVAs, plus any non-critical misses.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TieredResolution {
    pub resolved: BTreeMap<String, usize>,
    /// Immutable `.text` match-site RVA for each resolved signature (for warm-boot cache verification).
    pub match_rvas: BTreeMap<String, usize>,
    pub degraded: Vec<MissingSignature>,
}

impl TieredResolution {
    /// Returns a concise single-line diagnostic summary of all degraded non-critical signatures,
    /// or `None` if every signature resolved cleanly.
    pub fn diagnostic_summary(&self) -> Option<String> {
        if self.degraded.is_empty() {
            return None;
        }
        let items: Vec<String> = self
            .degraded
            .iter()
            .map(|m| format!("{}[{}]:{}", m.name, m.tier.as_str(), m.reason))
            .collect();
        Some(format!(
            "degraded_signatures={} ({})",
            self.degraded.len(),
            items.join(", ")
        ))
    }
}

/// Stable PE header identity (`TimeDateStamp`, `SizeOfImage`) used to key validated RVA caches.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct PeImageIdentity {
    pub time_date_stamp: u32,
    pub size_of_image: u32,
}

/// User-supplied runtime signature profile loaded from a TOML file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SignatureProfile {
    pub name: String,
    pub min_image_size: Option<usize>,
    pub signatures: Vec<Signature>,
    pub deny_hashes: Vec<u32>,
}

impl SignatureProfile {
    /// Loads and validates a [`SignatureProfile`] from a TOML file on disk.
    pub fn from_toml_file(path: &Path) -> Result<Self, AobError> {
        let src = std::fs::read_to_string(path)
            .map_err(|e| AobError::Io(format!("{}: {e}", path.display())))?;
        Self::from_toml_str(&src)
    }

    /// Parses and validates a [`SignatureProfile`] from TOML text.
    ///
    /// Expected format:
    /// ```toml
    /// [profile]
    /// name = "my-host"
    /// min_image_size = 67108864
    /// deny_hashes = [0x11112222, 0x33334444]
    ///
    /// [[signatures]]
    /// name = "tick_site"
    /// pattern = "48 83 EC 28 E8 ?? ?? ?? ?? 48 83 C4 28 C3"
    /// resolve = "direct"
    /// offset = 4
    /// ```
    pub fn from_toml_str(src: &str) -> Result<Self, AobError> {
        #[derive(Default)]
        struct PendingSig {
            name: Option<String>,
            pattern: Option<String>,
            resolve: Option<String>,
            tier: Option<SignatureTier>,
            offset: Option<isize>,
            disp_offset: Option<usize>,
            instr_end_offset: Option<usize>,
            call_offset: Option<usize>,
        }

        enum Section {
            Root,
            Profile,
            Signature,
        }

        let flush_sig = |pending: &mut Option<PendingSig>,
                         out: &mut Vec<Signature>|
         -> Result<(), AobError> {
            let Some(raw) = pending.take() else {
                return Ok(());
            };
            let name = raw
                .name
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AobError::InvalidProfile("[[signatures]] missing 'name'".into()))?;
            let pattern = raw.pattern.filter(|s| !s.is_empty()).ok_or_else(|| {
                AobError::InvalidProfile(format!("signature '{name}' missing 'pattern'"))
            })?;
            // Validate pattern syntax eagerly.
            let _ = Pattern::parse_tls_safe(&pattern)?;

            let kind_str = raw.resolve.as_deref().unwrap_or("direct");
            let resolve = match kind_str {
                "direct" => ResolveKind::Direct {
                    offset: raw.offset.unwrap_or(0),
                },
                "rip_rel32" => ResolveKind::RipRel32 {
                    disp_offset: raw.disp_offset.ok_or_else(|| {
                        AobError::InvalidProfile(format!(
                            "signature '{name}' with resolve='rip_rel32' requires 'disp_offset'"
                        ))
                    })?,
                    instr_end_offset: raw.instr_end_offset.ok_or_else(|| {
                        AobError::InvalidProfile(format!(
                            "signature '{name}' with resolve='rip_rel32' requires 'instr_end_offset'"
                        ))
                    })?,
                },
                "call_rel32" => ResolveKind::CallRel32 {
                    call_offset: raw.call_offset.unwrap_or(0),
                },
                other => {
                    return Err(AobError::InvalidProfile(format!(
                        "signature '{name}' has unknown resolve kind '{other}'"
                    )));
                }
            };

            out.push(Signature {
                name,
                pattern,
                resolve,
                tier: raw.tier.unwrap_or_default(),
            });
            Ok(())
        };

        let mut profile = SignatureProfile::default();
        let mut section = Section::Root;
        let mut current_sig: Option<PendingSig> = None;

        for (line_idx, raw_line) in src.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line == "[profile]" {
                flush_sig(&mut current_sig, &mut profile.signatures)?;
                section = Section::Profile;
                continue;
            }
            if line == "[[signatures]]" {
                flush_sig(&mut current_sig, &mut profile.signatures)?;
                section = Section::Signature;
                current_sig = Some(PendingSig::default());
                continue;
            }
            if line.starts_with('[') {
                return Err(AobError::InvalidProfile(format!(
                    "line {}: unsupported section header '{line}'",
                    line_idx + 1
                )));
            }

            let Some((k, v)) = line.split_once('=') else {
                return Err(AobError::InvalidProfile(format!(
                    "line {}: expected 'key = value'",
                    line_idx + 1
                )));
            };
            let key = k.trim();
            let val = v.trim();

            match section {
                Section::Root | Section::Profile => match key {
                    "name" => profile.name = parse_toml_string(val, line_idx + 1)?,
                    "min_image_size" => {
                        profile.min_image_size = Some(parse_usize(val, line_idx + 1)?);
                    }
                    "deny_hashes" => {
                        profile.deny_hashes = parse_u32_array(val, line_idx + 1)?;
                    }
                    other => {
                        return Err(AobError::InvalidProfile(format!(
                            "line {}: unknown [profile] key '{other}'",
                            line_idx + 1
                        )));
                    }
                },
                Section::Signature => {
                    let sig = current_sig.as_mut().expect("active signature section");
                    match key {
                        "name" => sig.name = Some(parse_toml_string(val, line_idx + 1)?),
                        "pattern" => sig.pattern = Some(parse_toml_string(val, line_idx + 1)?),
                        "resolve" => sig.resolve = Some(parse_toml_string(val, line_idx + 1)?),
                        "offset" => sig.offset = Some(parse_isize(val, line_idx + 1)?),
                        "disp_offset" => sig.disp_offset = Some(parse_usize(val, line_idx + 1)?),
                        "instr_end_offset" => {
                            sig.instr_end_offset = Some(parse_usize(val, line_idx + 1)?);
                        }
                        "call_offset" => sig.call_offset = Some(parse_usize(val, line_idx + 1)?),
                        "tier" => {
                            let s = parse_toml_string(val, line_idx + 1)?;
                            let parsed = SignatureTier::parse(&s).ok_or_else(|| {
                                AobError::InvalidProfile(format!(
                                    "line {}: unknown signature tier '{s}' (expected critical|sync|cosmetic|optional)",
                                    line_idx + 1
                                ))
                            })?;
                            sig.tier = Some(parsed);
                        }
                        other => {
                            return Err(AobError::InvalidProfile(format!(
                                "line {}: unknown [[signatures]] key '{other}'",
                                line_idx + 1
                            )));
                        }
                    }
                }
            }
        }
        flush_sig(&mut current_sig, &mut profile.signatures)?;

        if profile.signatures.is_empty() {
            return Err(AobError::InvalidProfile(
                "profile must declare at least one [[signatures]] entry".into(),
            ));
        }

        Ok(profile)
    }

    /// Resolves every signature in this profile against `section` starting at `section_rva`.
    pub fn resolve_all(
        &self,
        section: &[u8],
        section_rva: usize,
    ) -> Result<BTreeMap<String, usize>, AobError> {
        let pairs = resolve_all(section, section_rva, &self.signatures)?;
        Ok(pairs.into_iter().collect())
    }

    /// Locates the `.text` section of `pe` and resolves every signature in this profile.
    pub fn resolve_in_pe(&self, pe: &[u8]) -> Result<BTreeMap<String, usize>, AobError> {
        let (text, text_rva) = find_pe_text_section(pe)?;
        self.resolve_all(text, text_rva)
    }

    /// Resolves every signature in this profile with tier-aware degradation: missing `Critical`
    /// signatures return `Err(AobError)`, while missing `Sync` / `Cosmetic` / `Optional`
    /// signatures are recorded in [`TieredResolution::degraded`].
    pub fn resolve_tiered(
        &self,
        section: &[u8],
        section_rva: usize,
    ) -> Result<TieredResolution, AobError> {
        resolve_tiered(section, section_rva, &self.signatures)
    }

    /// Locates the `.text` section of `pe` and performs tier-aware signature resolution.
    pub fn resolve_tiered_in_pe(&self, pe: &[u8]) -> Result<TieredResolution, AobError> {
        let (text, text_rva) = find_pe_text_section(pe)?;
        self.resolve_tiered(text, text_rva)
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(val: &str, line: usize) -> Result<String, AobError> {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    _ => {
                        return Err(AobError::InvalidProfile(format!(
                            "line {line}: invalid string escape"
                        )));
                    }
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else {
        Err(AobError::InvalidProfile(format!(
            "line {line}: expected quoted string, got '{val}'"
        )))
    }
}

fn parse_usize(val: &str, line: usize) -> Result<usize, AobError> {
    let clean = val.replace('_', "");
    if let Some(hex) = clean
        .strip_prefix("0x")
        .or_else(|| clean.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16)
    } else {
        clean.parse::<usize>()
    }
    .map_err(|_| AobError::InvalidProfile(format!("line {line}: invalid integer '{val}'")))
}

fn parse_isize(val: &str, line: usize) -> Result<isize, AobError> {
    let clean = val.replace('_', "");
    if let Some(rest) = clean.strip_prefix('-') {
        let mag = parse_usize(rest, line)?;
        isize::try_from(mag)
            .ok()
            .and_then(isize::checked_neg)
            .ok_or_else(|| {
                AobError::InvalidProfile(format!("line {line}: integer overflow '{val}'"))
            })
    } else {
        let mag = parse_usize(&clean, line)?;
        isize::try_from(mag)
            .map_err(|_| AobError::InvalidProfile(format!("line {line}: integer overflow '{val}'")))
    }
}

fn parse_u32_array(val: &str, line: usize) -> Result<Vec<u32>, AobError> {
    let inner = val
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| AobError::InvalidProfile(format!("line {line}: expected '[' ... ']'")))?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in inner.split(',') {
        let tok = item.trim();
        if tok.is_empty() {
            continue;
        }
        let n = parse_usize(tok, line)?;
        let u = u32::try_from(n)
            .map_err(|_| AobError::InvalidProfile(format!("line {line}: u32 overflow '{tok}'")))?;
        out.push(u);
    }
    Ok(out)
}

/// Extracts a RIP-relative target RVA from an instruction slice starting at `base_rva`.
pub fn extract_rip_rel32(
    bytes: &[u8],
    base_rva: usize,
    disp_offset: usize,
    instr_end_offset: usize,
) -> Option<usize> {
    let end = disp_offset.checked_add(4)?;
    if end > bytes.len() {
        return None;
    }
    let disp = i32::from_le_bytes([
        bytes[disp_offset],
        bytes[disp_offset + 1],
        bytes[disp_offset + 2],
        bytes[disp_offset + 3],
    ]);
    let next_rip = base_rva.checked_add(instr_end_offset)?;
    next_rip.checked_add_signed(disp as isize)
}

/// Extracts the callee target RVA of a 5-byte `E8 rel32` call instruction at `call_offset`.
pub fn extract_call_rel32(bytes: &[u8], base_rva: usize, call_offset: usize) -> Option<usize> {
    let end = call_offset.checked_add(5)?;
    if end > bytes.len() || bytes[call_offset] != 0xE8 {
        return None;
    }
    extract_rip_rel32(bytes, base_rva, call_offset + 1, call_offset + 5)
}

fn resolve_matched_offset(
    section: &[u8],
    section_rva: usize,
    sig: &Signature,
    match_off: usize,
) -> Result<usize, AobError> {
    let match_rva = section_rva
        .checked_add(match_off)
        .ok_or_else(|| AobError::OutOfBounds {
            name: sig.name.clone(),
        })?;

    match sig.resolve {
        ResolveKind::Direct { offset } => {
            match_rva
                .checked_add_signed(offset)
                .ok_or_else(|| AobError::OutOfBounds {
                    name: sig.name.clone(),
                })
        }
        ResolveKind::RipRel32 {
            disp_offset,
            instr_end_offset,
        } => extract_rip_rel32(
            &section[match_off..],
            match_rva,
            disp_offset,
            instr_end_offset,
        )
        .ok_or_else(|| AobError::OutOfBounds {
            name: sig.name.clone(),
        }),
        ResolveKind::CallRel32 { call_offset } => {
            let pos = match_off
                .checked_add(call_offset)
                .ok_or_else(|| AobError::OutOfBounds {
                    name: sig.name.clone(),
                })?;
            if pos + 5 > section.len() {
                return Err(AobError::OutOfBounds {
                    name: sig.name.clone(),
                });
            }
            if section[pos] != 0xE8 {
                return Err(AobError::InvalidOpcode {
                    name: sig.name.clone(),
                    expected: 0xE8,
                    actual: section[pos],
                });
            }
            extract_call_rel32(&section[match_off..], match_rva, call_offset).ok_or_else(|| {
                AobError::OutOfBounds {
                    name: sig.name.clone(),
                }
            })
        }
    }
}

/// Resolves a single [`Signature`] inside `section` (whose virtual RVA starts at `section_rva`).
pub fn resolve_signature(
    section: &[u8],
    section_rva: usize,
    sig: &Signature,
) -> Result<usize, AobError> {
    let pat = Pattern::parse_tls_safe(&sig.pattern)?;
    let match_off = pat.find_unique(section, &sig.name)?;
    resolve_matched_offset(section, section_rva, sig, match_off)
}

/// Resolves every [`Signature`] in `sigs`, failing fast if any signature is missing or ambiguous.
///
/// For large `.text` sections (`>= 1 MiB`) with multiple signatures, scans the section in
/// parallel L2-cache-friendly `512 KiB` tiles so all signatures share a single DRAM pass.
pub fn resolve_all(
    section: &[u8],
    section_rva: usize,
    sigs: &[Signature],
) -> Result<Vec<(String, usize)>, AobError> {
    if sigs.is_empty() {
        return Ok(Vec::new());
    }
    if sigs.len() == 1 || section.len() < 1024 * 1024 {
        let mut out = Vec::with_capacity(sigs.len());
        for sig in sigs {
            let rva = resolve_signature(section, section_rva, sig)?;
            out.push((sig.name.clone(), rva));
        }
        return Ok(out);
    }

    let patterns: Vec<Pattern> = sigs
        .iter()
        .map(|s| Pattern::parse_tls_safe(&s.pattern))
        .collect::<Result<_, _>>()?;
    let max_pat_len = patterns.iter().map(Pattern::len).max().unwrap_or(1);

    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(16);
    let stripe_len = section.len().div_ceil(workers);
    const L2_TILE_BYTES: usize = 512 * 1024;

    let per_worker: Vec<Vec<(usize, usize)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let stripe_start = w * stripe_len;
            if stripe_start >= section.len() {
                break;
            }
            let stripe_end = (stripe_start + stripe_len).min(section.len());
            let pats = &patterns;
            handles.push(scope.spawn(move || {
                let finders: Vec<memmem::Finder<'_>> = pats
                    .iter()
                    .map(|p| memmem::Finder::new(p.anchor()))
                    .collect();
                // (count, first_match_offset) per signature
                let mut local = vec![(0usize, 0usize); pats.len()];
                let mut tile_start = stripe_start;
                while tile_start < stripe_end {
                    let tile_end = (tile_start + L2_TILE_BYTES).min(stripe_end);
                    let tile_len = tile_end - tile_start;
                    let win_end = (tile_end + max_pat_len - 1).min(section.len());
                    let window = &section[tile_start..win_end];
                    for (idx, (pat, finder)) in pats.iter().zip(finders.iter()).enumerate() {
                        pat.scan_window_with_finder(finder, window, tile_len, |rel_cand| {
                            let entry = &mut local[idx];
                            if entry.0 == 0 {
                                entry.1 = tile_start + rel_cand;
                            }
                            entry.0 += 1;
                        });
                    }
                    tile_start = tile_end;
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("AOB scan worker panicked"))
            .collect()
    });

    let mut out = Vec::with_capacity(sigs.len());
    for (idx, sig) in sigs.iter().enumerate() {
        let mut total_count = 0usize;
        let mut first_off = 0usize;
        for worker_res in &per_worker {
            let (c, off) = worker_res[idx];
            if c > 0 {
                if total_count == 0 {
                    first_off = off;
                }
                total_count += c;
            }
        }
        let match_off = match total_count {
            0 => {
                return Err(AobError::NotFound {
                    name: sig.name.clone(),
                });
            }
            1 => first_off,
            count => {
                return Err(AobError::Ambiguous {
                    name: sig.name.clone(),
                    count,
                });
            }
        };
        let rva = resolve_matched_offset(section, section_rva, sig, match_off)?;
        out.push((sig.name.clone(), rva));
    }
    Ok(out)
}

/// Resolves every [`Signature`] in `sigs` using tier-aware error handling.
///
/// - Any [`SignatureTier::Critical`] miss, ambiguity, or bounds error returns `Err(AobError)`
///   immediately.
/// - Non-critical tiers (`Sync`, `Cosmetic`, `Optional`) degrade cleanly into
///   [`TieredResolution::degraded`] so the caller can log one diagnostic line and proceed.
/// - Reuses the parallel L2-tiled SIMD scanner for sections `>= 1 MiB`.
pub fn resolve_tiered(
    section: &[u8],
    section_rva: usize,
    sigs: &[Signature],
) -> Result<TieredResolution, AobError> {
    if sigs.is_empty() {
        return Ok(TieredResolution::default());
    }
    let mut res = TieredResolution::default();
    if sigs.len() == 1 || section.len() < 1024 * 1024 {
        for sig in sigs {
            let outcome = Pattern::parse_tls_safe(&sig.pattern).and_then(|pat| {
                let match_off = pat.find_unique(section, &sig.name)?;
                let match_rva =
                    section_rva
                        .checked_add(match_off)
                        .ok_or_else(|| AobError::OutOfBounds {
                            name: sig.name.clone(),
                        })?;
                let rva = resolve_matched_offset(section, section_rva, sig, match_off)?;
                Ok((match_rva, rva))
            });
            match outcome {
                Ok((match_rva, rva)) => {
                    res.resolved.insert(sig.name.clone(), rva);
                    res.match_rvas.insert(sig.name.clone(), match_rva);
                }
                Err(err) if sig.tier.is_boot_fatal() => return Err(err),
                Err(err) => res.degraded.push(MissingSignature {
                    name: sig.name.clone(),
                    tier: sig.tier,
                    reason: err.to_string(),
                }),
            }
        }
        return Ok(res);
    }

    let patterns: Vec<Pattern> = sigs
        .iter()
        .map(|s| Pattern::parse_tls_safe(&s.pattern))
        .collect::<Result<_, _>>()?;
    let max_pat_len = patterns.iter().map(Pattern::len).max().unwrap_or(1);

    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(16);
    let stripe_len = section.len().div_ceil(workers);
    const L2_TILE_BYTES: usize = 512 * 1024;

    let per_worker: Vec<Vec<(usize, usize)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let stripe_start = w * stripe_len;
            if stripe_start >= section.len() {
                break;
            }
            let stripe_end = (stripe_start + stripe_len).min(section.len());
            let pats = &patterns;
            handles.push(scope.spawn(move || {
                let finders: Vec<memmem::Finder<'_>> = pats
                    .iter()
                    .map(|p| memmem::Finder::new(p.anchor()))
                    .collect();
                let mut local = vec![(0usize, 0usize); pats.len()];
                let mut tile_start = stripe_start;
                while tile_start < stripe_end {
                    let tile_end = (tile_start + L2_TILE_BYTES).min(stripe_end);
                    let tile_len = tile_end - tile_start;
                    let win_end = (tile_end + max_pat_len - 1).min(section.len());
                    let window = &section[tile_start..win_end];
                    for (idx, (pat, finder)) in pats.iter().zip(finders.iter()).enumerate() {
                        pat.scan_window_with_finder(finder, window, tile_len, |rel_cand| {
                            let entry = &mut local[idx];
                            if entry.0 == 0 {
                                entry.1 = tile_start + rel_cand;
                            }
                            entry.0 += 1;
                        });
                    }
                    tile_start = tile_end;
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("AOB scan worker panicked"))
            .collect()
    });

    for (idx, sig) in sigs.iter().enumerate() {
        let mut total_count = 0usize;
        let mut first_off = 0usize;
        for worker_res in &per_worker {
            let (c, off) = worker_res[idx];
            if c > 0 {
                if total_count == 0 {
                    first_off = off;
                }
                total_count += c;
            }
        }
        let outcome = match total_count {
            0 => Err(AobError::NotFound {
                name: sig.name.clone(),
            }),
            1 => section_rva
                .checked_add(first_off)
                .ok_or_else(|| AobError::OutOfBounds {
                    name: sig.name.clone(),
                })
                .and_then(|match_rva| {
                    resolve_matched_offset(section, section_rva, sig, first_off)
                        .map(|rva| (match_rva, rva))
                }),
            count => Err(AobError::Ambiguous {
                name: sig.name.clone(),
                count,
            }),
        };
        match outcome {
            Ok((match_rva, rva)) => {
                res.resolved.insert(sig.name.clone(), rva);
                res.match_rvas.insert(sig.name.clone(), match_rva);
            }
            Err(err) if sig.tier.is_boot_fatal() => return Err(err),
            Err(err) => res.degraded.push(MissingSignature {
                name: sig.name.clone(),
                tier: sig.tier,
                reason: err.to_string(),
            }),
        }
    }
    Ok(res)
}

/// Reads the PE64 `(TimeDateStamp, SizeOfImage)` identity tuple from a raw PE header slice.
pub fn read_pe_identity(pe: &[u8]) -> Result<PeImageIdentity, AobError> {
    if pe.len() < 0x40 || &pe[0..2] != b"MZ" {
        return Err(AobError::InvalidPe("missing MZ header"));
    }
    let lfanew = u32::from_le_bytes([pe[0x3c], pe[0x3d], pe[0x3e], pe[0x3f]]) as usize;
    if lfanew + 24 > pe.len() || &pe[lfanew..lfanew + 4] != b"PE\0\0" {
        return Err(AobError::InvalidPe("missing PE signature"));
    }
    let time_date_stamp = u32::from_le_bytes([
        pe[lfanew + 8],
        pe[lfanew + 9],
        pe[lfanew + 10],
        pe[lfanew + 11],
    ]);
    let opt_size = u16::from_le_bytes([pe[lfanew + 20], pe[lfanew + 21]]) as usize;
    let opt_off = lfanew + 24;
    // `SizeOfImage` lives at offset +0x38 of the PE32/PE32+ optional header.
    if opt_size < 0x3C || opt_off + 0x3C > pe.len() {
        return Err(AobError::InvalidPe("optional header missing SizeOfImage"));
    }
    let size_of_image = u32::from_le_bytes([
        pe[opt_off + 0x38],
        pe[opt_off + 0x39],
        pe[opt_off + 0x3A],
        pe[opt_off + 0x3B],
    ]);
    Ok(PeImageIdentity {
        time_date_stamp,
        size_of_image,
    })
}

/// Extracts the raw `.text` section bytes and its virtual RVA from a PE64 binary file.
pub fn find_pe_text_section(pe: &[u8]) -> Result<(&[u8], usize), AobError> {
    if pe.len() < 0x40 || &pe[0..2] != b"MZ" {
        return Err(AobError::InvalidPe("missing MZ header"));
    }
    let lfanew = u32::from_le_bytes([pe[0x3c], pe[0x3d], pe[0x3e], pe[0x3f]]) as usize;
    if lfanew + 24 > pe.len() || &pe[lfanew..lfanew + 4] != b"PE\0\0" {
        return Err(AobError::InvalidPe("missing PE signature"));
    }
    let num_sections = u16::from_le_bytes([pe[lfanew + 6], pe[lfanew + 7]]) as usize;
    let opt_size = u16::from_le_bytes([pe[lfanew + 20], pe[lfanew + 21]]) as usize;
    let sec_table = lfanew + 24 + opt_size;
    if sec_table + num_sections * 40 > pe.len() {
        return Err(AobError::InvalidPe("truncated section table"));
    }
    for i in 0..num_sections {
        let o = sec_table + i * 40;
        let name = &pe[o..o + 8];
        if name.starts_with(b".text\0") || name == b".text\0\0\0" {
            let vaddr =
                u32::from_le_bytes([pe[o + 12], pe[o + 13], pe[o + 14], pe[o + 15]]) as usize;
            let raw_size =
                u32::from_le_bytes([pe[o + 16], pe[o + 17], pe[o + 18], pe[o + 19]]) as usize;
            let raw_ptr =
                u32::from_le_bytes([pe[o + 20], pe[o + 21], pe[o + 22], pe[o + 23]]) as usize;
            if raw_ptr + raw_size > pe.len() {
                return Err(AobError::InvalidPe(".text out of file bounds"));
            }
            return Ok((&pe[raw_ptr..raw_ptr + raw_size], vaddr));
        }
    }
    Err(AobError::InvalidPe(".text section not found"))
}

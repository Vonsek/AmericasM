//! Known game builds (`title-builds.toml`): which `game_scarlett_master.exe` a player dumped.
//!
//! Each `[[build]]` names one build by the SHA-256 of its program file (full hash or a prefix
//! of at least 16 hex digits) and, where known, its size and PE header identity. A Rockstar
//! title update then only needs a new entry (and a signature file for it), not a new client.
//!
//! ```toml
//! [[build]]
//! name = "1.0.2.1"
//! sha256 = "b99f876b74d4a77f"
//! size = 120181760
//! status = "supported"
//! signatures = "americasm-signatures.toml"
//! ```
//!
//! The parser is a small line reader for this one shape (no TOML dependency): `[[build]]`
//! tables with `key = "string"` or `key = integer` (decimal or `0x` hex) pairs, `#` comments.

use std::fmt;

/// Shortest accepted SHA-256 prefix, in hex digits.
pub const MIN_SHA256_PREFIX_HEX: usize = 16;

/// Largest accepted `title-builds.toml`, in bytes.
pub const MAX_TITLE_BUILDS_LEN: usize = 256 * 1024;

/// File name the table ships under, beside `americasm-signatures.toml`.
pub const TITLE_BUILDS_FILENAME: &str = "title-builds.toml";

/// The table compiled into this build; a signed `title-builds.toml` beside the mod overrides it.
pub const BUILTIN_TITLE_BUILDS: &str = include_str!("../../../title-builds.toml");

/// How well AmericasM works on a build.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum TitleStatus {
    /// Tested: every signature resolves.
    Supported,
    /// Known, not tested yet (a new title update the table names before the RE work is done).
    #[default]
    Untested,
    /// Known not to work (the launcher says so before Play).
    Unsupported,
}

impl TitleStatus {
    /// Parses `supported` / `untested` / `unsupported`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "supported" => Some(Self::Supported),
            "untested" => Some(Self::Untested),
            "unsupported" => Some(Self::Unsupported),
            _ => None,
        }
    }

    /// Lowercase name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Untested => "untested",
            Self::Unsupported => "unsupported",
        }
    }
}

/// One known game build.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TitleBuild {
    /// Human name (`"1.0.2.1"`).
    pub name: String,
    /// Lowercase SHA-256 of the program file, full or a prefix of ≥16 hex digits.
    pub sha256: String,
    /// Program file size in bytes, when known.
    pub size: Option<u64>,
    /// PE `TimeDateStamp`, when known (lets the mod name the build without hashing).
    pub pe_time_date_stamp: Option<u32>,
    /// PE `SizeOfImage`, when known.
    pub pe_size_of_image: Option<u32>,
    /// Support level.
    pub status: TitleStatus,
    /// Signature file for this build; empty = the default `americasm-signatures.toml`.
    pub signatures: String,
    /// Free text shown to players (`"Series X dump, 23 Nov 2026"`).
    pub note: String,
}

impl TitleBuild {
    /// True when `sha256_hex` (full lowercase or uppercase hex) and `size` match this entry.
    pub fn matches_file(&self, sha256_hex: &str, size: u64) -> bool {
        !self.sha256.is_empty()
            && sha256_hex.len() >= self.sha256.len()
            && sha256_hex[..self.sha256.len()].eq_ignore_ascii_case(&self.sha256)
            && self.size.is_none_or(|s| s == size)
    }

    /// True when the PE identity matches (both fields must be known).
    pub fn matches_pe(&self, time_date_stamp: u32, size_of_image: u32) -> bool {
        self.pe_time_date_stamp == Some(time_date_stamp)
            && self.pe_size_of_image == Some(size_of_image)
    }
}

/// Parse error with the 1-based line it happened on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TitleBuildsError {
    /// Line number (1-based), 0 for whole-file errors.
    pub line: usize,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for TitleBuildsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "title-builds.toml line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for TitleBuildsError {}

/// The parsed table.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TitleBuildTable {
    /// Entries in file order.
    pub builds: Vec<TitleBuild>,
}

impl TitleBuildTable {
    /// The table compiled into this build.
    pub fn builtin() -> Self {
        Self::parse(BUILTIN_TITLE_BUILDS).unwrap_or_default()
    }

    /// Parses `title-builds.toml` text.
    pub fn parse(text: &str) -> Result<Self, TitleBuildsError> {
        if text.len() > MAX_TITLE_BUILDS_LEN {
            return Err(err(0, "file too large"));
        }
        let mut builds: Vec<TitleBuild> = Vec::new();
        let mut current: Option<(usize, TitleBuild)> = None;
        let finish = |cur: Option<(usize, TitleBuild)>,
                      builds: &mut Vec<TitleBuild>|
         -> Result<(), TitleBuildsError> {
            if let Some((line, b)) = cur {
                if b.name.is_empty() {
                    return Err(err(line, "build without a name"));
                }
                if b.sha256.is_empty() && b.pe_time_date_stamp.is_none() {
                    return Err(err(line, "build needs sha256 or pe_time_date_stamp"));
                }
                if builds.iter().any(|o| o.name == b.name) {
                    return Err(err(line, "duplicate build name"));
                }
                builds.push(b);
            }
            Ok(())
        };
        for (idx, raw) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if line == "[[build]]" {
                finish(current.take(), &mut builds)?;
                current = Some((line_no, TitleBuild::default()));
                continue;
            }
            if line.starts_with('[') {
                return Err(err(line_no, "only [[build]] tables are allowed"));
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(err(line_no, "expected key = value"));
            };
            let key = key.trim();
            let value = value.trim();
            let Some((_, b)) = current.as_mut() else {
                return Err(err(line_no, "key outside a [[build]] table"));
            };
            match key {
                "name" => b.name = string(value, line_no)?,
                "sha256" => {
                    let h = string(value, line_no)?.to_ascii_lowercase();
                    if h.len() < MIN_SHA256_PREFIX_HEX
                        || h.len() > 64
                        || !h.bytes().all(|c| c.is_ascii_hexdigit())
                    {
                        return Err(err(line_no, "sha256 must be 16 to 64 hex digits"));
                    }
                    b.sha256 = h;
                }
                "size" => b.size = Some(integer(value, line_no)?),
                "pe_time_date_stamp" => {
                    b.pe_time_date_stamp = Some(u32_value(value, line_no)?);
                }
                "pe_size_of_image" => b.pe_size_of_image = Some(u32_value(value, line_no)?),
                "status" => {
                    let s = string(value, line_no)?;
                    b.status = TitleStatus::parse(&s).ok_or_else(|| {
                        err(line_no, "status must be supported/untested/unsupported")
                    })?;
                }
                "signatures" => {
                    let s = string(value, line_no)?;
                    if s.contains(['/', '\\']) || s.contains("..") || !s.ends_with(".toml") {
                        return Err(err(line_no, "signatures must be a plain .toml file name"));
                    }
                    b.signatures = s;
                }
                "note" => b.note = string(value, line_no)?,
                // Unknown keys are kept for later tables: skipped, not an error.
                _ => {}
            }
        }
        finish(current.take(), &mut builds)?;
        Ok(Self { builds })
    }

    /// Entry for a program file by its SHA-256 (hex) and size.
    pub fn find_by_file(&self, sha256_hex: &str, size: u64) -> Option<&TitleBuild> {
        self.builds
            .iter()
            .find(|b| b.matches_file(sha256_hex, size))
    }

    /// Entry for a mapped image by its PE identity.
    pub fn find_by_pe(&self, time_date_stamp: u32, size_of_image: u32) -> Option<&TitleBuild> {
        self.builds
            .iter()
            .find(|b| b.matches_pe(time_date_stamp, size_of_image))
    }

    /// Entry by name.
    pub fn find_by_name(&self, name: &str) -> Option<&TitleBuild> {
        self.builds.iter().find(|b| b.name == name)
    }
}

fn err(line: usize, message: &str) -> TitleBuildsError {
    TitleBuildsError {
        line,
        message: message.to_owned(),
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

fn string(value: &str, line: usize) -> Result<String, TitleBuildsError> {
    let inner = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .ok_or_else(|| err(line, "expected a \"string\""))?;
    if inner.contains(['"', '\\']) || inner.chars().any(char::is_control) {
        return Err(err(
            line,
            "strings may not contain quotes, backslashes or control characters",
        ));
    }
    if inner.len() > 200 {
        return Err(err(line, "string too long"));
    }
    Ok(inner.to_owned())
}

fn integer(value: &str, line: usize) -> Result<u64, TitleBuildsError> {
    let v = value.replace('_', "");
    let parsed = if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else {
        v.parse::<u64>()
    };
    parsed.map_err(|_| err(line, "expected an integer"))
}

fn u32_value(value: &str, line: usize) -> Result<u32, TitleBuildsError> {
    u32::try_from(integer(value, line)?).map_err(|_| err(line, "value too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_table_parses_and_names_1_0_2_1() {
        let t = TitleBuildTable::parse(BUILTIN_TITLE_BUILDS).expect("builtin table");
        let b = t.find_by_name("1.0.2.1").expect("1.0.2.1");
        assert_eq!(b.status, TitleStatus::Supported);
        assert_eq!(b.size, Some(120_181_760));
        let full = format!("{}{}", b.sha256, "0".repeat(64 - b.sha256.len()));
        assert_eq!(
            t.find_by_file(&full, 120_181_760).map(|b| b.name.as_str()),
            Some("1.0.2.1")
        );
        assert!(t.find_by_file(&full, 120_181_761).is_none());
        assert!(t.find_by_file(&"f".repeat(64), 120_181_760).is_none());
    }

    #[test]
    fn parses_all_fields() {
        let t = TitleBuildTable::parse(
            r#"
# comment
[[build]]
name = "1.0.3.0"   # trailing
sha256 = "ABCDEF0123456789abcdef0123456789"
size = 120_200_000
pe_time_date_stamp = 0x6741A2B3
pe_size_of_image = 0x8B1E000
status = "untested"
signatures = "americasm-signatures-1.0.3.0.toml"
note = "Title update #2"
future_key = 5
"#,
        )
        .unwrap();
        let b = &t.builds[0];
        assert_eq!(b.sha256, "abcdef0123456789abcdef0123456789");
        assert_eq!(b.size, Some(120_200_000));
        assert_eq!(b.status, TitleStatus::Untested);
        assert_eq!(b.note, "Title update #2");
        assert_eq!(
            t.find_by_pe(0x6741_A2B3, 0x8B1_E000)
                .map(|b| b.name.as_str()),
            Some("1.0.3.0")
        );
        assert!(t.find_by_pe(0x6741_A2B3, 0).is_none());
    }

    #[test]
    fn rejects_bad_tables() {
        for (text, why) in [
            ("name = \"x\"", "outside"),
            ("[[build]]\nsha256 = \"abc\"\nname=\"x\"", "short hash"),
            ("[[build]]\nname = \"x\"", "no identity"),
            ("[[build]]\nsha256 = \"0123456789abcdef\"", "no name"),
            (
                "[[build]]\nname=\"a\"\nsha256=\"0123456789abcdef\"\n[[build]]\nname=\"a\"\nsha256=\"0123456789abcdef\"",
                "dup",
            ),
            (
                "[[build]]\nname=\"a\"\nsha256=\"0123456789abcdef\"\nsignatures=\"../x.toml\"",
                "path",
            ),
            (
                "[[build]]\nname=\"a\"\nsha256=\"0123456789abcdef\"\nstatus=\"great\"",
                "status",
            ),
            ("[profile]", "table"),
            ("[[build]]\nname=a", "unquoted"),
        ] {
            assert!(TitleBuildTable::parse(text).is_err(), "{why}");
        }
    }
}

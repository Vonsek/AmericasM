//! Client environment descriptor: what a player's game runs on.
//!
//! [`crate::BuildInfo`] says which AmericasM build a peer runs and is capped at
//! [`crate::MAX_BUILD_INFO_LEN`] bytes because older decoders refuse anything longer. The facts
//! about the player's *environment* (host runtime and its version, game files, Xbox Series X or
//! Series S mode, operating system, signature coverage) travel separately in [`ClientEnv`], on
//! the [`EVENT_CLIENT_ENV`] `NetEvent` the client sends once after it connects.
//!
//! The event lives under `__americasm:lmp3:`, so servers that predate it drop it without a
//! rate-limit strike. The payload is `"CE"` followed by `type(1) len(1) value` records; decoders
//! skip record types they don't know, so the descriptor can grow without breaking anyone.
//!
//! The module also holds the pure detection helpers for the console mode, so the client, the
//! launcher and tests agree on how `--console series-s`, `CONSOLE=series-s` and the launcher's
//! variables are read.

use std::fmt;

use crate::codec::CodecError;

/// `NetEvent` name carrying an encoded [`ClientEnv`] from client to server.
pub const EVENT_CLIENT_ENV: &str = "__americasm:lmp3:env";

/// Magic prefix of an encoded [`ClientEnv`] (`"CE"`).
pub const CLIENT_ENV_MAGIC: [u8; 2] = *b"CE";

/// Longest accepted encoded [`ClientEnv`], in bytes.
pub const MAX_CLIENT_ENV_LEN: usize = 512;

/// Longest accepted string record, in bytes.
pub const MAX_CLIENT_ENV_STR_LEN: usize = 64;

/// Variable the launcher sets to the console mode it asked the host for
/// (`series-x` / `series-s`).
pub const CONSOLE_ENV: &str = "AMERICASM_CONSOLE";

/// Script API level of this client. Resources can ask for a minimum level (`client_api` in
/// `resource.toml`). 1 = every build up to 3.5, 2 = 4.0.
pub const CLIENT_SCRIPT_API_LEVEL: u32 = 2;

const REC_CONSOLE: u8 = 1;
const REC_HOST: u8 = 2;
const REC_HOST_VERSION: u8 = 3;
const REC_HOST_FAMILY: u8 = 4;
const REC_TITLE_NAME: u8 = 5;
const REC_TITLE_ID: u8 = 6;
const REC_OS: u8 = 7;
const REC_SCRIPT_API: u8 = 8;
const REC_SIG_COVERAGE: u8 = 9;
const REC_FLAGS: u8 = 10;
const REC_CONTENT_CLASS: u8 = 11;

const FLAG_PROXY_LOADER: u8 = 1 << 0;

/// Which Xbox Series profile the game runs as.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum ConsoleMode {
    /// Not detected (older clients, hosts without a console switch).
    #[default]
    Unknown,
    /// Series X profile: full-quality models, 6,236 MiB streaming heap.
    SeriesX,
    /// Series S profile: vehicles with a `_lo` model load it, 3,977 MiB streaming heap.
    SeriesS,
}

impl ConsoleMode {
    /// Short label for logs and the panel: `"X"`, `"S"` or `"?"`.
    pub const fn short(self) -> &'static str {
        match self {
            Self::Unknown => "?",
            Self::SeriesX => "X",
            Self::SeriesS => "S",
        }
    }

    /// Name used on command lines and in config files: `series-x`, `series-s` or `unknown`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::SeriesX => "series-x",
            Self::SeriesS => "series-s",
        }
    }

    /// Parses `series-s`, `seriess`, `s`, `xss`, `lockhart`, `series-x`, `x`, `xsx`,
    /// `anaconda` and similar spellings (case and separators ignored).
    pub fn parse(text: &str) -> Option<Self> {
        let norm: String = text
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match norm.as_str() {
            "seriess" | "s" | "xss" | "xboxseriess" | "lockhart" => Some(Self::SeriesS),
            "seriesx" | "x" | "xsx" | "xboxseriesx" | "anaconda" | "scarlett" => {
                Some(Self::SeriesX)
            }
            _ => None,
        }
    }

    const fn to_byte(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::SeriesX => 1,
            Self::SeriesS => 2,
        }
    }

    const fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::SeriesX,
            2 => Self::SeriesS,
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for ConsoleMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a [`ConsoleMode`] was read from, best first.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum ConsoleSource {
    /// Nothing said which mode runs.
    #[default]
    None,
    /// The title's own console flag, read from game memory (what the game really does).
    TitleFlag,
    /// The host's command line (`--console series-s`).
    HostArgs,
    /// A host config file next to the host (`CONSOLE=series-s` in VIctory-xmem's `run.conf`).
    HostConfig,
    /// A variable the launcher or host set (`AMERICASM_CONSOLE`, `*_SERIES_S`).
    Env,
}

impl ConsoleSource {
    /// Name for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::TitleFlag => "title",
            Self::HostArgs => "args",
            Self::HostConfig => "config",
            Self::Env => "env",
        }
    }

    const fn to_byte(self) -> u8 {
        match self {
            Self::None => 0,
            Self::TitleFlag => 1,
            Self::HostArgs => 2,
            Self::HostConfig => 3,
            Self::Env => 4,
        }
    }

    const fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::TitleFlag,
            2 => Self::HostArgs,
            3 => Self::HostConfig,
            4 => Self::Env,
            _ => Self::None,
        }
    }
}

/// Reads `--console <mode>` / `--console=<mode>` from a host command line.
///
/// Also takes yotikz-style `--preset medium` (its "MEDIUM = Series S profile"), only when no
/// `--console` was given.
pub fn console_mode_from_args<S: AsRef<str>>(args: &[S]) -> Option<ConsoleMode> {
    let mut preset = None;
    let mut iter = args.iter().map(AsRef::as_ref);
    while let Some(arg) = iter.next() {
        let lower = arg.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("--console=") {
            if let Some(mode) = ConsoleMode::parse(v) {
                return Some(mode);
            }
        } else if lower == "--console" {
            if let Some(mode) = iter.next().and_then(ConsoleMode::parse) {
                return Some(mode);
            }
        } else if lower == "--series-s" {
            return Some(ConsoleMode::SeriesS);
        } else if lower == "--series-x" {
            return Some(ConsoleMode::SeriesX);
        } else if let Some(v) = lower.strip_prefix("--preset=") {
            preset = preset.or_else(|| preset_console_mode(v));
        } else if lower == "--preset" {
            preset = preset.or_else(|| iter.next().and_then(preset_console_mode));
        }
    }
    preset
}

fn preset_console_mode(v: &str) -> Option<ConsoleMode> {
    match v.trim().to_ascii_lowercase().as_str() {
        "medium" | "low" | "series-s" | "seriess" => Some(ConsoleMode::SeriesS),
        "high" | "ultra" | "series-x" | "seriesx" => Some(ConsoleMode::SeriesX),
        _ => None,
    }
}

/// Reads `CONSOLE=series-s` (or `export CONSOLE="series-s"`) from a shell-style host config
/// such as VIctory-xmem's `run.conf`. Comments (`#`) are ignored; the last assignment wins.
pub fn console_mode_from_conf(text: &str) -> Option<ConsoleMode> {
    let mut found = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_uppercase();
        if key == "CONSOLE" || key.ends_with("_CONSOLE") {
            if let Some(mode) = ConsoleMode::parse(value) {
                found = Some(mode);
            }
        }
    }
    found
}

/// Reads the console mode from process variables: [`CONSOLE_ENV`] first, then any
/// `<PREFIX>_CONSOLE`, then `<PREFIX>_SERIES_S` set to a true value (`1`, `true`, `yes`, `on`).
///
/// `vars` is the whole environment as `(name, value)` pairs.
pub fn console_mode_from_env<K: AsRef<str>, V: AsRef<str>>(vars: &[(K, V)]) -> Option<ConsoleMode> {
    let get = |want: &str| {
        vars.iter()
            .find(|(k, _)| k.as_ref().eq_ignore_ascii_case(want))
            .map(|(_, v)| v.as_ref())
    };
    if let Some(mode) = get(CONSOLE_ENV).and_then(ConsoleMode::parse) {
        return Some(mode);
    }
    let mut series_s = None;
    for (k, v) in vars {
        let key = k.as_ref().to_ascii_uppercase();
        let value = v.as_ref();
        if key.ends_with("_CONSOLE") {
            if let Some(mode) = ConsoleMode::parse(value) {
                return Some(mode);
            }
        } else if key.ends_with("_SERIES_S") {
            let on = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
            let off = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            );
            if on {
                series_s = Some(ConsoleMode::SeriesS);
            } else if off && series_s.is_none() {
                series_s = Some(ConsoleMode::SeriesX);
            }
        }
    }
    series_s
}

/// Resolved-versus-total signature counts per tier, from the client's attach.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SigCoverage {
    /// Critical tier: `(resolved, total)`.
    pub critical: (u16, u16),
    /// Sync tier.
    pub sync: (u16, u16),
    /// Optional tier.
    pub optional: (u16, u16),
    /// Cosmetic tier.
    pub cosmetic: (u16, u16),
}

impl SigCoverage {
    /// True when nothing was recorded.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Signatures that failed to resolve, over all tiers.
    pub fn missing(&self) -> u32 {
        [self.critical, self.sync, self.optional, self.cosmetic]
            .iter()
            .map(|(r, t)| u32::from(t.saturating_sub(*r)))
            .sum()
    }
}

impl fmt::Display for SigCoverage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{} {}/{} {}/{} {}/{}",
            self.critical.0,
            self.critical.1,
            self.sync.0,
            self.sync.1,
            self.optional.0,
            self.optional.1,
            self.cosmetic.0,
            self.cosmetic.1
        )
    }
}

/// What the client tells the server about the environment its game runs in.
///
/// Every field is informational until a server policy uses it; an empty string means unknown.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClientEnv {
    /// Series X or Series S profile.
    pub console: ConsoleMode,
    /// Where [`Self::console`] came from.
    pub console_source: ConsoleSource,
    /// Host runtime name, as in [`crate::BuildInfo::host`] (`vodka`, `larp`, `kelvaroq`, ...).
    pub host: String,
    /// Host version text, from the host program's version resource (`0.7.0`).
    pub host_version: String,
    /// Host family: `larp`, `victory`, `play`, `clean-room`, or empty.
    pub host_family: String,
    /// Known name of the game files (`1.0.2.1`), empty when the build isn't in the table.
    pub title_name: String,
    /// Identity of the game program: `pe:<TimeDateStamp hex>-<SizeOfImage hex>` and/or a
    /// `sha256:<first 16 hex>` prefix.
    pub title_id: String,
    /// Operating system: `windows 10.0.22631`, `wine 9.0`, `proton`, ...
    pub os: String,
    /// Script API level ([`CLIENT_SCRIPT_API_LEVEL`]); 0 = unknown (older client).
    pub script_api: u32,
    /// Signature coverage per tier.
    pub sig_coverage: SigCoverage,
    /// The mod was loaded through `americasm_proxy.dll` instead of the host's mod folder.
    pub proxy_loader: bool,
    /// Game-files class: `full`, `s-only`, `incomplete` or empty (not checked).
    pub content_class: String,
}

impl ClientEnv {
    /// Encodes as `"CE"` followed by `type(1) len(1) value` records. Empty fields are left out.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&CLIENT_ENV_MAGIC);
        out.extend_from_slice(&[
            REC_CONSOLE,
            2,
            self.console.to_byte(),
            self.console_source.to_byte(),
        ]);
        for (kind, value) in [
            (REC_HOST, &self.host),
            (REC_HOST_VERSION, &self.host_version),
            (REC_HOST_FAMILY, &self.host_family),
            (REC_TITLE_NAME, &self.title_name),
            (REC_TITLE_ID, &self.title_id),
            (REC_OS, &self.os),
            (REC_CONTENT_CLASS, &self.content_class),
        ] {
            if !value.is_empty() {
                push_str(&mut out, kind, value);
            }
        }
        if self.script_api != 0 {
            out.extend_from_slice(&[REC_SCRIPT_API, 4]);
            out.extend_from_slice(&self.script_api.to_le_bytes());
        }
        if !self.sig_coverage.is_empty() {
            out.extend_from_slice(&[REC_SIG_COVERAGE, 16]);
            let c = &self.sig_coverage;
            for (r, t) in [c.critical, c.sync, c.optional, c.cosmetic] {
                out.extend_from_slice(&r.to_le_bytes());
                out.extend_from_slice(&t.to_le_bytes());
            }
        }
        let flags = if self.proxy_loader {
            FLAG_PROXY_LOADER
        } else {
            0
        };
        if flags != 0 {
            out.extend_from_slice(&[REC_FLAGS, 1, flags]);
        }
        out
    }

    /// Decodes a descriptor. Unknown record types are skipped; numeric records longer than
    /// expected keep their known prefix.
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() > MAX_CLIENT_ENV_LEN {
            return Err(CodecError::LengthLimitExceeded {
                len: bytes.len(),
                limit: MAX_CLIENT_ENV_LEN,
            });
        }
        let Some(mut rest) = bytes.strip_prefix(&CLIENT_ENV_MAGIC) else {
            return Err(CodecError::BadMagic);
        };
        let mut env = Self::default();
        while let [kind, len, tail @ ..] = rest {
            let len = usize::from(*len);
            if tail.len() < len {
                return Err(CodecError::Truncated {
                    needed: len,
                    remaining: tail.len(),
                });
            }
            let (value, next) = tail.split_at(len);
            rest = next;
            match *kind {
                REC_CONSOLE => {
                    let [mode, source, ..] = value else {
                        return Err(short(2, value.len()));
                    };
                    env.console = ConsoleMode::from_byte(*mode);
                    env.console_source = ConsoleSource::from_byte(*source);
                }
                REC_HOST => env.host = decode_str(value)?,
                REC_HOST_VERSION => env.host_version = decode_str(value)?,
                REC_HOST_FAMILY => env.host_family = decode_str(value)?,
                REC_TITLE_NAME => env.title_name = decode_str(value)?,
                REC_TITLE_ID => env.title_id = decode_str(value)?,
                REC_OS => env.os = decode_str(value)?,
                REC_CONTENT_CLASS => env.content_class = decode_str(value)?,
                REC_SCRIPT_API => {
                    let Some(raw) = value.first_chunk::<4>() else {
                        return Err(short(4, value.len()));
                    };
                    env.script_api = u32::from_le_bytes(*raw);
                }
                REC_SIG_COVERAGE => {
                    let Some(raw) = value.first_chunk::<16>() else {
                        return Err(short(16, value.len()));
                    };
                    let pair = |i: usize| {
                        (
                            u16::from_le_bytes([raw[i], raw[i + 1]]),
                            u16::from_le_bytes([raw[i + 2], raw[i + 3]]),
                        )
                    };
                    env.sig_coverage = SigCoverage {
                        critical: pair(0),
                        sync: pair(4),
                        optional: pair(8),
                        cosmetic: pair(12),
                    };
                }
                REC_FLAGS => {
                    let flags = value.first().copied().unwrap_or(0);
                    env.proxy_loader = flags & FLAG_PROXY_LOADER != 0;
                }
                _ => {}
            }
        }
        if !rest.is_empty() {
            return Err(CodecError::Truncated {
                needed: 2,
                remaining: rest.len(),
            });
        }
        Ok(env)
    }
}

impl fmt::Display for ClientEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let q = |s: &str| if s.is_empty() { "?" } else { s }.to_owned();
        write!(
            f,
            "console={} ({}) host={} {} family={} title={} [{}] os={} api={} sigs={}{}",
            self.console.short(),
            self.console_source.as_str(),
            q(&self.host),
            q(&self.host_version),
            q(&self.host_family),
            q(&self.title_name),
            q(&self.title_id),
            q(&self.os),
            self.script_api,
            self.sig_coverage,
            if self.proxy_loader { " proxy" } else { "" }
        )
    }
}

fn push_str(out: &mut Vec<u8>, kind: u8, value: &str) {
    let mut end = value.len().min(MAX_CLIENT_ENV_STR_LEN);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    out.push(kind);
    out.push(end as u8);
    out.extend_from_slice(&value.as_bytes()[..end]);
}

fn decode_str(value: &[u8]) -> Result<String, CodecError> {
    if value.len() > MAX_CLIENT_ENV_STR_LEN {
        return Err(CodecError::LengthLimitExceeded {
            len: value.len(),
            limit: MAX_CLIENT_ENV_STR_LEN,
        });
    }
    let text = std::str::from_utf8(value).map_err(|_| CodecError::InvalidUtf8)?;
    Ok(text.chars().filter(|c| !c.is_control()).collect())
}

fn short(needed: usize, remaining: usize) -> CodecError {
    CodecError::Truncated { needed, remaining }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ClientEnv {
        ClientEnv {
            console: ConsoleMode::SeriesS,
            console_source: ConsoleSource::TitleFlag,
            host: "vodka".into(),
            host_version: "0.7.0".into(),
            host_family: "larp".into(),
            title_name: "1.0.2.1".into(),
            title_id: "pe:6741a2b3-8b1e000 sha256:b99f876b0123abcd".into(),
            os: "wine 9.0".into(),
            script_api: CLIENT_SCRIPT_API_LEVEL,
            sig_coverage: SigCoverage {
                critical: (13, 13),
                sync: (141, 141),
                optional: (200, 202),
                cosmetic: (110, 110),
            },
            proxy_loader: true,
            content_class: "full".into(),
        }
    }

    #[test]
    fn round_trips_and_fits() {
        let env = sample();
        let wire = env.encode();
        assert!(wire.len() <= MAX_CLIENT_ENV_LEN);
        assert_eq!(ClientEnv::decode(&wire).unwrap(), env);
        assert_eq!(env.sig_coverage.missing(), 2);
        // Longest possible descriptor still fits the cap.
        let mut big = sample();
        let long = "x".repeat(200);
        for s in [
            &mut big.host,
            &mut big.host_version,
            &mut big.host_family,
            &mut big.title_name,
            &mut big.title_id,
            &mut big.os,
            &mut big.content_class,
        ] {
            *s = long.clone();
        }
        assert!(big.encode().len() <= MAX_CLIENT_ENV_LEN);
    }

    #[test]
    fn empty_descriptor_is_two_records() {
        let wire = ClientEnv::default().encode();
        assert_eq!(wire, b"CE\x01\x02\x00\x00");
        assert_eq!(ClientEnv::decode(b"CE").unwrap(), ClientEnv::default());
    }

    #[test]
    fn skips_unknown_and_widened_records() {
        let mut wire = sample().encode();
        wire.extend_from_slice(&[250, 3, 1, 2, 3]);
        wire.extend_from_slice(&[REC_SCRIPT_API, 8, 9, 0, 0, 0, 1, 1, 1, 1]);
        wire.extend_from_slice(&[REC_CONSOLE, 3, 1, 2, 77]);
        let env = ClientEnv::decode(&wire).unwrap();
        assert_eq!(env.script_api, 9);
        assert_eq!(env.console, ConsoleMode::SeriesX);
        assert_eq!(env.console_source, ConsoleSource::HostArgs);
        assert_eq!(env.host, "vodka");
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(ClientEnv::decode(b"BI"), Err(CodecError::BadMagic));
        assert!(matches!(
            ClientEnv::decode(&[b'C', b'E', REC_SCRIPT_API, 4, 1]),
            Err(CodecError::Truncated { .. })
        ));
        assert!(matches!(
            ClientEnv::decode(&[b'C', b'E', REC_SIG_COVERAGE, 2, 1, 1]),
            Err(CodecError::Truncated { .. })
        ));
        assert!(matches!(
            ClientEnv::decode(&[b'C', b'E', 7]),
            Err(CodecError::Truncated { .. })
        ));
        assert!(matches!(
            ClientEnv::decode(&vec![0u8; MAX_CLIENT_ENV_LEN + 1]),
            Err(CodecError::LengthLimitExceeded { .. })
        ));
        assert_eq!(
            ClientEnv::decode(&[b'C', b'E', REC_OS, 2, 0xff, 0xfe]),
            Err(CodecError::InvalidUtf8)
        );
        // Unknown console byte decodes as Unknown instead of failing.
        let env = ClientEnv::decode(&[b'C', b'E', REC_CONSOLE, 2, 9, 9]).unwrap();
        assert_eq!(env.console, ConsoleMode::Unknown);
        assert_eq!(env.console_source, ConsoleSource::None);
    }

    #[test]
    fn control_characters_are_stripped() {
        let env = ClientEnv::decode(&[b'C', b'E', REC_HOST, 4, b'a', b'\n', 0x1b, b'b']).unwrap();
        assert_eq!(env.host, "ab");
    }

    #[test]
    fn console_from_args() {
        let a = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            console_mode_from_args(&a("run game.exe --execute --console series-s -- -x")),
            Some(ConsoleMode::SeriesS)
        );
        assert_eq!(
            console_mode_from_args(&a("play --console=Series-X C:\\g")),
            Some(ConsoleMode::SeriesX)
        );
        assert_eq!(
            console_mode_from_args(&a("play --preset medium C:\\g")),
            Some(ConsoleMode::SeriesS)
        );
        assert_eq!(
            console_mode_from_args(&a("play --preset medium --console series-x g")),
            Some(ConsoleMode::SeriesX)
        );
        assert_eq!(console_mode_from_args(&a("run game.exe --execute")), None);
        assert_eq!(console_mode_from_args(&a("--console")), None);
        assert_eq!(console_mode_from_args(&a("--console bogus")), None);
    }

    #[test]
    fn console_from_conf() {
        let conf = "# run.conf\nGAME_DIR=/g\nCONSOLE=series-x\n# CONSOLE=series-s\nexport CONSOLE=\"series-s\"  # S\n";
        assert_eq!(console_mode_from_conf(conf), Some(ConsoleMode::SeriesS));
        assert_eq!(
            console_mode_from_conf("VICTORY_CONSOLE = xss"),
            Some(ConsoleMode::SeriesS)
        );
        assert_eq!(console_mode_from_conf("GAME_DIR=/g"), None);
    }

    #[test]
    fn console_from_env() {
        assert_eq!(
            console_mode_from_env(&[("AMERICASM_CONSOLE", "series-s"), ("LARP_SERIES_S", "0")]),
            Some(ConsoleMode::SeriesS)
        );
        assert_eq!(
            console_mode_from_env(&[("LARP_SERIES_S", "1")]),
            Some(ConsoleMode::SeriesS)
        );
        assert_eq!(
            console_mode_from_env(&[("AMERICASM_SERIES_S", "0")]),
            Some(ConsoleMode::SeriesX)
        );
        assert_eq!(
            console_mode_from_env(&[("YOTIKZ_CONSOLE", "series-x")]),
            Some(ConsoleMode::SeriesX)
        );
        assert_eq!(console_mode_from_env(&[("PATH", "x")]), None);
    }

    #[test]
    fn parse_spellings() {
        for s in ["series-s", "Series S", "SERIES_S", "xss", "lockhart"] {
            assert_eq!(ConsoleMode::parse(s), Some(ConsoleMode::SeriesS), "{s}");
        }
        for s in ["series-x", "x", "XSX", "anaconda"] {
            assert_eq!(ConsoleMode::parse(s), Some(ConsoleMode::SeriesX), "{s}");
        }
        assert_eq!(ConsoleMode::parse("ps5"), None);
    }
}

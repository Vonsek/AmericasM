//! Anonymous bug reports: the player's one-time choice, finding new problems in the logs, and
//! sending them to the AmericasM developers.
//!
//! Flow (launcher):
//! 1. The first launcher start after this version asks once (big popup). The answer is kept in
//!    `<app_dir>/bug-reports.txt` and can be changed in Settings → Help.
//! 2. With reports on, every launcher start reads what the game logged since the last look
//!    (`americasm.log` lines newer than the saved time stamp, a newer `asi-crash.log`) and picks
//!    out crashes, script errors, refused natives and in-game page (NUI) errors.
//! 3. Found problems become one JSON report (schema `americasm.bugreport/1`) with every line
//!    anonymised (no IPs, tokens, player IDs, Windows user or PC name). It is saved in
//!    `<app_dir>/bug-reports/queue/` first and then sent over HTTPS; a report that can't be sent
//!    stays queued and goes out on a later start. At most [`MAX_QUEUED`] reports are kept.
//!
//! 4. A crash also carries its signature and three-word crash ID ([`crate::crash_id`]) and, when
//!    the launcher settled the session, how it ended ([`crate::session_health`]). Session counts
//!    per version, host and title build go out as a separate `americasm.sessions/1` report.
//! 5. "Send this crash" on the launcher's crash notice sends one report on the player's say-so,
//!    even with automatic reports off ([`send_crash_now`]).
//! 6. "Report a bug" (the game's pause menu, `bug <text>` in the F8 console, or the launcher's
//!    Settings → Help) leaves a request in `<data-mp>\bug-reports\outbox\` (see
//!    [`PlayerRequest`]): the player's one line, the server's name and maybe a JPEG of the
//!    screen. The game starts `AmericasM.exe --send-bug-reports` right away and the launcher
//!    sends whatever is still waiting on its next start ([`send_player_outbox`]). Pressing send
//!    is the player's consent for that one report, with automatic reports off too. The log lines
//!    go anonymised like every report; the screenshot is what the player saw.
//!
//! Nothing here touches singleplayer `data/`.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::crash_bundle::redact_sensitive_line;

/// Where reports are sent.
pub const BUG_REPORT_URL: &str = "https://americasm.tech/api/bug-report";
/// Hosts a report may be sent to.
pub const BUG_REPORT_HOSTS: &[&str] = &["americasm.tech"];
/// Settings file inside the launcher's app folder.
pub const SETTINGS_FILENAME: &str = "bug-reports.txt";
/// Schema name of the JSON report.
pub const SCHEMA: &str = "americasm.bugreport/1";
/// Reports kept on disk waiting to be sent.
pub const MAX_QUEUED: usize = 5;
/// Problems kept in one report.
pub const MAX_PROBLEMS: usize = 40;
/// Characters kept of one problem line (script errors carry their whole stack trace).
const MAX_PROBLEM_CHARS: usize = 4000;
/// Log lines kept as context: everything from two minutes before a problem until shortly after.
const MAX_CONTEXT_LINES: usize = 800;
/// Bytes kept of the context log.
const MAX_CONTEXT_BYTES: usize = 220 * 1024;
/// Context window before a problem.
const CONTEXT_BEFORE_MS: i64 = 120_000;
/// Context window after a problem.
const CONTEXT_AFTER_MS: i64 = 10_000;
/// Bytes read from the end of `americasm.log`.
const MAX_LOG_READ: u64 = 3 * 1024 * 1024;
/// Lines kept of a crash log.
const MAX_CRASH_LINES: usize = 200;
/// Largest report sent, in bytes.
pub const MAX_REPORT_BYTES: usize = 512 * 1024;

/// The player's answer to "send anonymous bug reports?".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Consent {
    /// Not answered yet: the launcher shows the popup.
    Ask,
    Yes,
    No,
}

/// What the launcher remembers about bug reports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BugReportSettings {
    pub consent: Consent,
    /// Time stamp (`2026-12-17T14:00:00.123Z`) of the newest log line already looked at.
    pub last_log_ts: String,
    /// Modified time (unix seconds) of the newest crash log already looked at.
    pub last_crash_mtime: u64,
    /// Short hash of the newest crash report line already sent. A crash log gets newer when a
    /// later session appends stall lines to it; the same old crash must not go out again.
    pub last_crash_key: String,
}

impl Default for BugReportSettings {
    fn default() -> Self {
        Self {
            consent: Consent::Ask,
            last_log_ts: String::new(),
            last_crash_mtime: 0,
            last_crash_key: String::new(),
        }
    }
}

impl BugReportSettings {
    pub fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "consent" => {
                    s.consent = match v {
                        "yes" => Consent::Yes,
                        "no" => Consent::No,
                        _ => Consent::Ask,
                    }
                }
                "last_log_ts" if is_log_ts(v) => s.last_log_ts = v.to_owned(),
                "last_crash_mtime" => s.last_crash_mtime = v.parse().unwrap_or(0),
                "last_crash_key" if v.len() <= 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    s.last_crash_key = v.to_owned()
                }
                _ => {}
            }
        }
        s
    }

    pub fn to_text(&self) -> String {
        let consent = match self.consent {
            Consent::Ask => "ask",
            Consent::Yes => "yes",
            Consent::No => "no",
        };
        format!(
            "# AmericasM anonymous bug reports (change it in the launcher: Settings > Help)\nconsent={consent}\nlast_log_ts={}\nlast_crash_mtime={}\nlast_crash_key={}\n",
            self.last_log_ts, self.last_crash_mtime, self.last_crash_key
        )
    }

    /// Reads the settings from `app_dir`; missing or unreadable means not answered yet.
    pub fn load(app_dir: &Path) -> Self {
        let path = app_dir.join(SETTINGS_FILENAME);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.len() < 4096 => {
                fs::read_to_string(&path).map_or_else(|_| Self::default(), |t| Self::parse(&t))
            }
            _ => Self::default(),
        }
    }

    pub fn save(&self, app_dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(app_dir)?;
        let path = app_dir.join(SETTINGS_FILENAME);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(std::io::Error::other("bug-reports.txt is a link"));
        }
        let tmp = app_dir.join(format!("{SETTINGS_FILENAME}.tmp"));
        fs::write(&tmp, self.to_text())?;
        fs::rename(&tmp, &path)
    }

    /// Sets the answer. Turning reports on starts from now: problems logged before the player
    /// said yes are never sent.
    pub fn set_consent(&mut self, on: bool, now_ts: &str, crash_mtime_now: u64) {
        self.consent = if on { Consent::Yes } else { Consent::No };
        if on {
            self.last_log_ts = now_ts.to_owned();
            self.last_crash_mtime = self.last_crash_mtime.max(crash_mtime_now);
        }
    }
}

/// What kind of problem a line shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ProblemKind {
    Crash,
    Script,
    Native,
    Nui,
    /// The player wrote the report themselves ("Report a bug").
    Player,
}

impl ProblemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Script => "script",
            Self::Native => "native",
            Self::Nui => "nui",
            Self::Player => "player",
        }
    }
}

/// One problem found in the logs, already anonymised.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    pub kind: ProblemKind,
    pub ts: String,
    pub category: String,
    pub text: String,
    /// How often the same line came back.
    pub count: u32,
}

/// Result of one look at the logs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Scan {
    pub problems: Vec<Problem>,
    /// Anonymised newest log lines since the last look (context for the developers).
    pub context: Vec<String>,
    /// Anonymised end of a new crash log.
    pub crash_log: Option<String>,
    /// AmericasM client version seen in the log (`3.5.0`).
    pub client_version: Option<String>,
    /// Time stamp of the newest line read (the next look starts after it).
    pub newest_ts: String,
    /// Short hash of the last server address joined (groups reports per server, never the address).
    pub server_hash: Option<String>,
    /// Resources loaded on the last server (`name@version`).
    pub resources: Vec<String>,
    pub newest_crash_mtime: u64,
    /// Key of the newest crash report line seen (see `BugReportSettings::last_crash_key`).
    pub newest_crash_key: String,
    /// Signature and crash ID of the new crash log's deciding report.
    pub crash: Option<crate::crash_id::CrashInfo>,
    /// How the last game session ended, when the launcher settled one with a problem.
    pub session: Option<SessionNote>,
    /// `auto` (found on a launcher start) or `player` (the player pressed Send).
    pub trigger: String,
}

/// The settled session a report belongs to.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionNote {
    pub outcome: String,
    pub stage: String,
    pub crash_id: String,
}

/// `2026-12-17T14:00:00.123Z`.
pub fn is_log_ts(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19 | 23) || c.is_ascii_digit())
}

/// Milliseconds since 1970 for a log time stamp.
pub fn ts_ms(ts: &str) -> Option<i64> {
    if !is_log_ts(ts) {
        return None;
    }
    let n = |a: usize, b: usize| ts[a..b].parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (hh, mm, ss, ms) = (n(11, 13)?, n(14, 16)?, n(17, 19)?, n(20, 23)?);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + hh * 3600 + mm * 60 + ss) * 1000) + ms)
}

/// Short hash of a server address (`host:port`), lower-cased.
pub fn server_hash(endpoint: &str) -> String {
    blake3::hash(endpoint.trim().to_ascii_lowercase().as_bytes()).to_hex()[..16].to_owned()
}

fn value_of<'a>(detail: &'a str, key: &str) -> Option<&'a str> {
    detail
        .split(' ')
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .filter(|v| !v.is_empty())
}

/// Splits `[ts] [v3.5.0 proto=7] [category] detail` into its parts.
pub fn split_log_line(line: &str) -> Option<(&str, &str, &str, &str)> {
    let rest = line.strip_prefix('[')?;
    let (ts, rest) = rest.split_once("] [")?;
    if !is_log_ts(ts) {
        return None;
    }
    let (ver, rest) = rest.split_once("] [")?;
    let (cat, detail) = rest.split_once(']')?;
    Some((ts, ver, cat, detail.trim_start()))
}

fn starts_ci(s: &str, p: &str) -> bool {
    s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p))
}

fn contains_ci(s: &str, p: &str) -> bool {
    s.to_ascii_lowercase().contains(p)
}

/// Which problem a log line (category + detail) shows, if any.
pub fn classify(category: &str, detail: &str) -> Option<ProblemKind> {
    let cat = category.to_ascii_lowercase();
    if detail.contains("[americasm-panic]")
        || contains_ci(detail, "[americasm-veh] unhandled")
        || contains_ci(detail, "ended unexpectedly")
        || cat == "panic"
        || cat == "crash"
    {
        return Some(ProblemKind::Crash);
    }
    if cat == "script" {
        // `[resource] ERROR: ...`, `[resource] SCRIPT ERROR: ...`, `[resource] stopped: ...`.
        let body = match detail.strip_prefix('[').and_then(|r| r.split_once(']')) {
            Some((_, b)) => b.trim_start(),
            None => detail,
        };
        if starts_ci(body, "error")
            || starts_ci(body, "script error")
            || starts_ci(body, "stopped:")
            || contains_ci(body, "stack traceback")
        {
            return Some(ProblemKind::Script);
        }
        return None;
    }
    if cat.starts_with("script")
        && (cat.ends_with("_err") || cat.ends_with("_error") || cat.contains("fail"))
    {
        return Some(ProblemKind::Script);
    }
    if cat.contains("native")
        && (cat.contains("refused")
            || cat.contains("unresolved")
            || cat.contains("fail")
            || cat.ends_with("_err")
            || cat.ends_with("_error"))
    {
        return Some(ProblemKind::Native);
    }
    if cat.starts_with("nui")
        && (cat.ends_with("_err")
            || cat.ends_with("_error")
            || cat.contains("refused")
            || cat.contains("fail"))
    {
        return Some(ProblemKind::Nui);
    }
    None
}

/// Removes everything that could point at the player: tokens and passwords, IP addresses,
/// Windows user and PC names, player IDs and long numeric account ids, e-mail addresses and
/// `name=` style values.
pub fn anonymise(line: &str, own_names: &[String]) -> String {
    let (mut s, _) = redact_sensitive_line(line);
    for n in own_names {
        if n.chars().count() >= 3 {
            s = replace_ci(&s, n, "<user>");
        }
    }
    s = redact_all_ipv4(&s);
    s = redact_words(&s);
    s
}

/// Case-insensitive replace that matches on the original string. Each original char is folded
/// with `to_lowercase` on the fly, so offsets are always original char boundaries even when the
/// fold changes the byte length (`İ`, U+212A Kelvin, U+212B Angstrom).
fn replace_ci(s: &str, needle: &str, with: &str) -> String {
    let n: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if n.is_empty() {
        return s.to_owned();
    }
    // Byte end of a match starting at `start`, if the folded text there equals the folded needle.
    let match_end = |start: usize| -> Option<usize> {
        let mut k = 0;
        for (off, ch) in s[start..].char_indices() {
            for f in ch.to_lowercase() {
                if n.get(k) != Some(&f) {
                    return None;
                }
                k += 1;
            }
            if k == n.len() {
                return Some(start + off + ch.len_utf8());
            }
        }
        None
    };
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    for (pos, ch) in s.char_indices() {
        if pos < i {
            continue;
        }
        if let Some(end) = match_end(pos) {
            out.push_str(with);
            i = end;
        } else {
            out.push(ch);
            i = pos + ch.len_utf8();
        }
    }
    out
}

/// Every dotted IPv4 address except loopback and 0.0.0.0 becomes `[IP]`.
fn redact_all_ipv4(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let boundary = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'.');
        if boundary && b[i].is_ascii_digit() {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
                j += 1;
            }
            let cand = s[i..j].trim_end_matches('.');
            let end = i + cand.len();
            let parts: Vec<&str> = cand.split('.').collect();
            let is_ip = parts.len() == 4
                && parts.iter().all(|p| {
                    !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|v| v <= 255)
                });
            let after_ok = end >= b.len() || !b[end].is_ascii_alphanumeric();
            if is_ip && after_ok {
                if cand.starts_with("127.") || cand == "0.0.0.0" {
                    out.push_str(cand);
                } else {
                    out.push_str("[IP]");
                }
                i = end;
                continue;
            }
            out.push_str(&s[i..j]);
            i = j;
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Keys whose value names or identifies the player.
const IDENTITY_KEYS: [&str; 23] = [
    "name",
    "player",
    "player_name",
    "display_name",
    "character",
    "char",
    "identity",
    "identity_id",
    "license",
    "steam",
    "discord",
    "user",
    "username",
    "email",
    "nick",
    "nickname",
    // Server addresses (the report carries a hash of the address instead).
    "endpoint",
    "addr",
    "address",
    "host",
    "server_addr",
    "asset_http",
    "target",
];

/// Non-PII hash/build keys whose 32+ hex digests must survive redaction.
const SAFE_HASH_KEYS: [&str; 9] = [
    "script_prog_hash",
    "prog_hash",
    "vm_prog_hash",
    "script_hash",
    "program_hash",
    "bytecode_hash",
    "code_hash",
    "sha",
    "title_build",
];

/// Non-PII VM/crash attribution keys whose offsets/codes/classifications must survive redaction.
const SAFE_DIAG_KEYS: [&str; 24] = [
    "rva",
    "ip_rva",
    "pc_rva",
    "ret_rva",
    "offset",
    "vm_case",
    "vm_op",
    "vm_opcode",
    "case",
    "exception",
    "exception_code",
    "exception_rva",
    "last_script_prog",
    "script_tid",
    "vm_active",
    "session_id",
    "fault_class",
    "fault_offset_class",
    "fault_offset",
    "last_native",
    "native",
    "native_hash",
    "asi",
    "version",
];

/// Register/pointer keys whose `0x...` values above 64 KiB are raw ASLR/heap/stack pointers.
const POINTER_KEYS: [&str; 25] = [
    "rax",
    "rbx",
    "rcx",
    "rdx",
    "rsi",
    "rdi",
    "rbp",
    "rsp",
    "rip",
    "r8",
    "r9",
    "r10",
    "r11",
    "r12",
    "r13",
    "r14",
    "r15",
    "fault_addr",
    "title_base",
    "base",
    "ptr",
    "heap_ptr",
    "stack_ptr",
    "ret_addr",
    "previous",
];

fn is_key_in(key: &str, list: &[&str]) -> bool {
    list.iter().any(|k| key.eq_ignore_ascii_case(k))
}

fn is_hex_str(s: &str, min_len: usize, max_len: usize) -> bool {
    let len = s.len();
    len >= min_len && len <= max_len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_safe_hash_value(key: &str, val: &str) -> bool {
    let v = val.trim_end_matches([',', ';', ')', ']']);
    if v.is_empty() || v.contains('@') {
        return false;
    }
    if key.eq_ignore_ascii_case("title_build") {
        return v.len() <= 32
            && v.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && v.bytes().any(|b| b.is_ascii_hexdigit());
    }
    let hex = v
        .strip_prefix("0x")
        .or_else(|| v.strip_prefix("0X"))
        .unwrap_or(v);
    is_hex_str(hex, 1, 128)
}

fn is_safe_diag_value(key: &str, val: &str) -> bool {
    let v = val.trim_end_matches([',', ';', ')', ']']);
    if v.is_empty() || v.contains('@') {
        return false;
    }
    if is_key_in(key, &["last_native", "native", "native_hash"]) {
        let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) else {
            return false;
        };
        return is_hex_str(hex, 1, 16);
    }
    if is_key_in(
        key,
        &[
            "rva",
            "ip_rva",
            "pc_rva",
            "ret_rva",
            "offset",
            "exception",
            "exception_code",
            "fault_offset",
            "exception_rva",
            "last_script_prog",
        ],
    ) {
        if key.eq_ignore_ascii_case("exception_rva") && v == "outside-title" {
            return true;
        }
        if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
            return is_hex_str(hex, 1, 8);
        }
        return key.eq_ignore_ascii_case("offset")
            && v.len() <= 10
            && v.bytes().all(|b| b.is_ascii_digit());
    }
    if is_key_in(
        key,
        &[
            "vm_case",
            "vm_op",
            "vm_opcode",
            "case",
            "script_tid",
            "vm_active",
        ],
    ) {
        if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
            return is_hex_str(hex, 1, 8);
        }
        return v.len() <= 10 && v.bytes().all(|b| b.is_ascii_digit());
    }
    if key.eq_ignore_ascii_case("session_id") {
        return v.len() <= 32
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    }
    if key.eq_ignore_ascii_case("fault_class") || key.eq_ignore_ascii_case("fault_offset_class") {
        return v.len() <= 40
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    }
    if key.eq_ignore_ascii_case("asi") {
        return v.len() <= 48
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    }
    if key.eq_ignore_ascii_case("version") {
        return v.len() <= 40
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'));
    }
    false
}

fn parse_hex_literal(s: &str) -> Option<(u64, usize)> {
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    let len = hex
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if len == 0 {
        return None;
    }
    let val = u64::from_str_radix(&hex[..len], 16).ok()?;
    Some((val, 2 + len))
}

/// Redacts a raw 64-bit register/pointer hex literal (`> 0xFFFF`) to `[PTR]` while keeping
/// null-page / low-offset (`<= 0xFFFF`) diagnostics intact.
fn redact_pointer_value(val: &str, force_check: bool) -> Option<String> {
    let (n, end) = parse_hex_literal(val)?;
    let hex_len = end.saturating_sub(2);
    let looks_like_x64_va = hex_len >= 9;
    if n > 0xFFFF && (force_check || looks_like_x64_va) {
        Some(format!("[PTR]{}", &val[end..]))
    } else {
        None
    }
}

fn redact_structured_diag(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut start = 0usize;
    for (idx, ch) in val.char_indices() {
        if ch == ',' || ch == ';' {
            out.push_str(&redact_word(&val[start..idx]));
            out.push(ch);
            start = idx + 1;
        }
    }
    out.push_str(&redact_word(&val[start..]));
    out
}

/// Word-level pass: `key=value` identity values, raw heap pointers, long hex ids, long digit ids, e-mails.
fn redact_words(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, word) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&redact_word(word));
    }
    out
}

fn redact_word(word: &str) -> String {
    if let Some((k, v)) = word.split_once('=') {
        let key = k.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if key.eq_ignore_ascii_case("vm_ctx") || key.eq_ignore_ascii_case("vm_context") {
            return format!("{k}={}", redact_structured_diag(v));
        }
        if is_key_in(key, &SAFE_HASH_KEYS) && is_safe_hash_value(key, v) {
            return word.to_owned();
        }
        if is_key_in(key, &SAFE_DIAG_KEYS) && is_safe_diag_value(key, v) {
            return word.to_owned();
        }
        if is_key_in(key, &POINTER_KEYS) || k.is_empty() {
            if let Some(redacted) = redact_pointer_value(v, true) {
                return format!("{k}={redacted}");
            }
            if parse_hex_literal(v).is_some() {
                return word.to_owned();
            }
        }
        if !v.is_empty() && is_key_in(key, &IDENTITY_KEYS) {
            return format!("{k}=[REDACTED]");
        }
        return format!("{k}={}", redact_word(v));
    }
    if let Some((k, v)) = word.split_once(':') {
        let key = k.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if is_key_in(key, &SAFE_HASH_KEYS) {
            if is_safe_hash_value(key, v) {
                return word.to_owned();
            }
            return format!("{k}:{}", redact_word(v));
        }
        if is_key_in(key, &SAFE_DIAG_KEYS) {
            if is_safe_diag_value(key, v) {
                return word.to_owned();
            }
            return format!("{k}:{}", redact_word(v));
        }
    }
    let core = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '@' && c != '.');
    let is_email = core.split_once('@').is_some_and(|(user, dom)| {
        !user.is_empty()
            && dom.contains('.')
            && dom
                .rsplit('.')
                .next()
                .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
    });
    if is_email {
        return word.replace(core, "[EMAIL]");
    }
    let trimmed = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'));
    if let Some(redacted) = redact_pointer_value(trimmed, false) {
        return word.replacen(trimmed, &redacted, 1);
    }
    if let Some((_n, end)) = parse_hex_literal(trimmed)
        && end.saturating_sub(2) <= 8
    {
        return word.to_owned();
    }
    let hex_run = longest_run(word, |c| c.is_ascii_hexdigit());
    if hex_run >= 32 {
        return redact_runs(word, 32, |c| c.is_ascii_hexdigit(), "[ID]");
    }
    if longest_run(word, |c| c.is_ascii_digit()) >= 15 {
        return redact_runs(word, 15, |c| c.is_ascii_digit(), "[ID]");
    }
    word.to_owned()
}

fn longest_run(s: &str, f: impl Fn(char) -> bool) -> usize {
    let (mut best, mut cur) = (0, 0);
    for c in s.chars() {
        if f(c) {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    best
}

fn redact_runs(s: &str, min: usize, f: impl Fn(char) -> bool, with: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for c in s.chars() {
        if f(c) {
            run.push(c);
        } else {
            out.push_str(if run.chars().count() >= min {
                with
            } else {
                &run
            });
            run.clear();
            out.push(c);
        }
    }
    out.push_str(if run.chars().count() >= min {
        with
    } else {
        &run
    });
    out
}

/// Names that identify this PC: the Windows user name and the computer name.
pub fn own_names() -> Vec<String> {
    ["USERNAME", "USER", "COMPUTERNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| v.chars().count() >= 3)
        .collect()
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

/// Same line except for numbers (so `took 12ms` and `took 13ms` count as one problem).
fn shape(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_digit()).collect()
}

fn read_tail(path: &Path, max: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut f = fs::File::open(path).ok()?;
    let len = meta.len();
    if len > max {
        f.seek(SeekFrom::Start(len - max)).ok()?;
    }
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn mtime_secs(path: &Path) -> Option<u64> {
    let m = fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    m.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Notice deduplication ledger in `app_dir` preventing repeated prior-boot or crash notices.
const NOTICE_LEDGER_FILENAME: &str = "bug-reports-ledger.txt";
const MAX_LEDGER_KEYS: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct NoticeLedger {
    boot_notice_keys: Vec<String>,
    crash_notice_keys: Vec<String>,
}

impl NoticeLedger {
    fn load(app_dir: &Path) -> Self {
        let path = app_dir.join(NOTICE_LEDGER_FILENAME);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return Self::default();
        };
        if !meta.is_file() || meta.len() > 16 * 1024 {
            return Self::default();
        }
        let Ok(text) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut out = Self::default();
        let parse_keys = |v: &str| -> Vec<String> {
            v.split(',')
                .map(str::trim)
                .filter(|k| !k.is_empty() && k.len() <= 32 && k.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_owned)
                .collect()
        };
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "boot_notice_keys" => out.boot_notice_keys = parse_keys(v),
                    "crash_notice_keys" => out.crash_notice_keys = parse_keys(v),
                    _ => {}
                }
            }
        }
        out
    }

    fn save(&self, app_dir: &Path) {
        let _ = fs::create_dir_all(app_dir);
        let path = app_dir.join(NOTICE_LEDGER_FILENAME);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return;
        }
        let text = format!(
            "boot_notice_keys={}\ncrash_notice_keys={}\n",
            self.boot_notice_keys.join(","),
            self.crash_notice_keys.join(",")
        );
        let tmp = app_dir.join(format!("{NOTICE_LEDGER_FILENAME}.tmp"));
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    fn push_bounded(list: &mut Vec<String>, key: String) {
        if key.is_empty() {
            return;
        }
        list.retain(|x| x != &key);
        list.push(key);
        if list.len() > MAX_LEDGER_KEYS {
            list.drain(..list.len() - MAX_LEDGER_KEYS);
        }
    }
}

fn boot_notice_ledger_key(text: &str, active_crash_key: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"boot_notice:");
    h.update(shape(text).as_bytes());
    h.update(b":");
    h.update(active_crash_key.as_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

#[derive(Clone, Debug)]
struct ParsedLogLine {
    ts: String,
    ts_ms: Option<i64>,
    ver: String,
    cat: String,
    detail: String,
    raw: String,
}

#[derive(Clone, Debug, Default)]
struct LogSession {
    start_ms: Option<i64>,
    end_ts: String,
    has_explicit_start: bool,
    lines: Vec<ParsedLogLine>,
}

impl LogSession {
    fn has_boot_notice(&self) -> bool {
        self.lines.iter().any(|l| l.cat == "boot_notice")
    }

    fn has_clean_exit(&self) -> bool {
        self.lines
            .iter()
            .any(|l| l.cat == "clean_exit" || (l.cat == "disconnect" && l.detail.contains("game window closed")))
    }

    fn has_post_boot_activity(&self) -> bool {
        self.lines.iter().any(|l| {
            l.cat != "session_start"
                && l.cat != "boot_notice"
                && (matches!(
                    l.cat.as_str(),
                    "connect_started"
                        | "connect_error"
                        | "connected"
                        | "join_step"
                        | "join_resources_failed"
                        | "world_ready"
                        | "disconnect"
                        | "disconnected"
                        | "quit"
                        | "shutdown"
                        | "exit"
                        | "clean_exit"
                        | "last_error"
                        | "health_30s"
                        | "resource_loaded"
                        | "stream_consent_asked"
                ) || classify(&l.cat, &l.detail).is_some())
        })
    }

    fn has_terminating_evidence(&self) -> bool {
        self.lines.iter().any(|l| {
            matches!(
                l.cat.as_str(),
                "disconnect" | "disconnected" | "connect_error" | "join_resources_failed" | "last_error"
            ) || classify(&l.cat, &l.detail)
                .is_some_and(|k| k == ProblemKind::Crash)
        })
    }

    fn terminating_summary(&self) -> Option<String> {
        self.lines
            .iter()
            .rev()
            .find(|l| {
                matches!(
                    l.cat.as_str(),
                    "disconnect" | "disconnected" | "connect_error" | "join_resources_failed" | "last_error"
                )
            })
            .map(|l| format!("[{}] {}", l.cat, l.detail))
            .or_else(|| {
                self.has_post_boot_activity()
                    .then(|| "Session ended before clean exit.".to_owned())
            })
    }
}

fn companion_log_groups(path: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return (Vec::new(), vec![path.to_path_buf()]);
    };
    if name.ends_with(".prev.log") || name.ends_with(".tail.log") {
        return (Vec::new(), vec![path.to_path_buf()]);
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("americasm");
    let prev = vec![
        path.with_file_name(format!("{stem}.prev.log")),
        path.with_file_name(format!("{stem}.prev.tail.log")),
    ];
    let curr = vec![
        path.to_path_buf(),
        path.with_file_name(format!("{stem}.tail.prev.log")),
        path.with_file_name(format!("{stem}.tail.log")),
    ];
    (prev, curr)
}

fn append_parsed_group(files: &[PathBuf], sessions: &mut Vec<LogSession>, force_new_session: bool) {
    let mut started_group = force_new_session;
    let mut seen_tail: Vec<String> = Vec::new();
    for p in files {
        let Some(text) = read_tail(p, MAX_LOG_READ) else {
            continue;
        };
        for line in text.lines() {
            let Some((ts, ver, cat, detail)) = split_log_line(line) else {
                continue;
            };
            if seen_tail.last().is_some_and(|last| last == line)
                || seen_tail.iter().rev().take(32).any(|prev| prev == line)
            {
                continue;
            }
            if seen_tail.len() >= 64 {
                seen_tail.remove(0);
            }
            seen_tail.push(line.to_owned());

            let parsed = ParsedLogLine {
                ts: ts.to_owned(),
                ts_ms: ts_ms(ts),
                ver: ver.to_owned(),
                cat: cat.to_owned(),
                detail: detail.to_owned(),
                raw: line.to_owned(),
            };
            if cat == "session_start" || started_group || sessions.is_empty() {
                sessions.push(LogSession {
                    start_ms: parsed.ts_ms,
                    end_ts: parsed.ts.clone(),
                    has_explicit_start: cat == "session_start",
                    lines: Vec::new(),
                });
                started_group = false;
            }
            if let Some(cur) = sessions.last_mut() {
                if parsed.ts > cur.end_ts {
                    cur.end_ts = parsed.ts.clone();
                }
                cur.lines.push(parsed);
            }
        }
    }
}

fn read_best_log_sessions(log_files: &[PathBuf]) -> Vec<LogSession> {
    let mut best_sessions: Vec<LogSession> = Vec::new();
    let mut best_ts = String::new();
    let mut best_lines = 0usize;
    for p in log_files {
        let (prev_files, curr_files) = companion_log_groups(p);
        let mut sessions = Vec::new();
        append_parsed_group(&prev_files, &mut sessions, false);
        let had_prev = !sessions.is_empty();
        append_parsed_group(&curr_files, &mut sessions, had_prev);
        if sessions.is_empty() {
            continue;
        }
        let last_ts = sessions
            .iter()
            .map(|s| s.end_ts.as_str())
            .max()
            .unwrap_or("")
            .to_owned();
        let line_count: usize = sessions.iter().map(|s| s.lines.len()).sum();
        if best_sessions.is_empty()
            || last_ts > best_ts
            || (last_ts == best_ts && line_count > best_lines)
        {
            best_ts = last_ts;
            best_lines = line_count;
            best_sessions = sessions;
        }
    }
    best_sessions
}

fn is_milestone_line(cat: &str, detail: &str, is_problem: bool) -> bool {
    is_problem
        || matches!(
            cat,
            "session_start"
                | "boot_notice"
                | "overlay_hooks"
                | "connect_started"
                | "connect_error"
                | "connected"
                | "join_step"
                | "join_resources_failed"
                | "world_ready"
                | "disconnect"
                | "disconnected"
                | "quit"
                | "shutdown"
                | "exit"
                | "clean_exit"
                | "last_error"
                | "health_30s"
        )
        || contains_ci(detail, "loadingworld")
        || contains_ci(detail, "world_ready")
        || contains_ci(detail, "key rejected")
        || contains_ci(detail, "key_reject")
        || contains_ci(detail, "pinned")
        || contains_ci(detail, "retry")
        || contains_ci(detail, "fade")
}

/// Preserves session header/key milestones AND the bounded terminating tail within
/// `MAX_CONTEXT_LINES` and `MAX_CONTEXT_BYTES`.
fn select_session_context(entries: &[(Option<i64>, String, bool)]) -> Vec<String> {
    if entries.is_empty() {
        return Vec::new();
    }
    let total_bytes: usize = entries.iter().map(|(_, l, _)| l.len() + 1).sum();
    if entries.len() <= MAX_CONTEXT_LINES && total_bytes <= MAX_CONTEXT_BYTES {
        return entries.iter().map(|(_, l, _)| l.clone()).collect();
    }

    let tail_line_cap = (MAX_CONTEXT_LINES * 3) / 4;
    let tail_byte_cap = (MAX_CONTEXT_BYTES * 3) / 4;
    let mut tail_start = entries.len();
    let mut tail_bytes = 0usize;
    while tail_start > 0 && entries.len() - tail_start < tail_line_cap {
        let next_len = entries[tail_start - 1].1.len() + 1;
        if tail_start < entries.len() && tail_bytes + next_len > tail_byte_cap {
            break;
        }
        tail_start -= 1;
        tail_bytes += next_len;
    }

    let milestone_line_cap = MAX_CONTEXT_LINES.saturating_sub(entries.len() - tail_start);
    let milestone_byte_cap = MAX_CONTEXT_BYTES.saturating_sub(tail_bytes);
    let mut kept_head: Vec<String> = Vec::new();
    let mut head_bytes = 0usize;
    for (_, line, milestone) in &entries[..tail_start] {
        if !*milestone {
            continue;
        }
        if kept_head.len() >= milestone_line_cap {
            break;
        }
        let line_bytes = line.len() + 1;
        if head_bytes + line_bytes > milestone_byte_cap {
            continue;
        }
        head_bytes += line_bytes;
        kept_head.push(line.clone());
    }

    let mut out = kept_head;
    let mut total = head_bytes;
    let mut tail: Vec<String> = entries[tail_start..]
        .iter()
        .map(|(_, l, _)| l.clone())
        .collect();
    total += tail_bytes;
    while (out.len() + tail.len() > MAX_CONTEXT_LINES || total > MAX_CONTEXT_BYTES)
        && tail.len() > 1
    {
        total -= tail.remove(0).len() + 1;
    }
    while total > MAX_CONTEXT_BYTES && out.len() > 1 {
        total -= out.remove(1).len() + 1;
    }
    out.extend(tail);
    out
}

/// Looks at the game's logs for problems newer than `settings`.
///
/// `log_files` are `americasm.log` copies to read (missing ones are skipped); `crash_logs` are
/// `asi-crash.log` candidates.
pub fn scan(
    settings: &BugReportSettings,
    log_files: &[PathBuf],
    crash_logs: &[PathBuf],
    own: &[String],
) -> Scan {
    scan_with(settings, log_files, crash_logs, own, true)
}

fn scan_session(
    session: Option<&LogSession>,
    min_ts: &str,
    include_start_ts: bool,
    crash_logs: &[PathBuf],
    settings: &BugReportSettings,
    own: &[String],
    around_problems: bool,
) -> Scan {
    let mut out = Scan {
        newest_ts: settings.last_log_ts.clone(),
        newest_crash_mtime: settings.last_crash_mtime,
        newest_crash_key: settings.last_crash_key.clone(),
        ..Scan::default()
    };
    let mut entries: Vec<(Option<i64>, String, bool)> = Vec::new();
    let mut problem_times: Vec<i64> = Vec::new();
    let mut boot_notice_times: Vec<i64> = Vec::new();
    let mut has_post_boot_activity = false;

    if let Some(sess) = session {
        for entry in &sess.lines {
            let keep_line = if include_start_ts && entry.cat == "session_start" {
                true
            } else if include_start_ts {
                entry.ts.as_str() >= min_ts
            } else {
                entry.ts.as_str() > min_ts
            };
            if !keep_line {
                continue;
            }
            if entry.ts > out.newest_ts {
                out.newest_ts = entry.ts.clone();
            }
            if let Some(v) = entry
                .ver
                .strip_prefix('v')
                .and_then(|v| v.split(' ').next())
            {
                out.client_version = Some(v.to_owned());
            }
            match entry.cat.as_str() {
                "connect_started" => {
                    has_post_boot_activity = true;
                    if let Some(ep) = value_of(&entry.detail, "endpoint") {
                        out.server_hash = Some(server_hash(ep));
                        out.resources.clear();
                    }
                }
                "resource_loaded" => {
                    has_post_boot_activity = true;
                    if let (Some(r), Some(v)) = (
                        value_of(&entry.detail, "resource"),
                        value_of(&entry.detail, "version"),
                    ) {
                        let item = anonymise(&format!("{r}@{v}"), own);
                        out.resources.retain(|x| x != &item);
                        if out.resources.len() < 300 {
                            out.resources.push(item);
                        }
                    }
                }
                "connect_error"
                | "connected"
                | "join_step"
                | "join_resources_failed"
                | "world_ready"
                | "disconnect"
                | "disconnected"
                | "quit"
                | "shutdown"
                | "exit"
                | "clean_exit"
                | "last_error"
                | "health_30s" => {
                    has_post_boot_activity = true;
                }
                _ => {}
            }
            let prob_kind = classify(&entry.cat, &entry.detail);
            if prob_kind.is_some() && entry.cat != "boot_notice" {
                has_post_boot_activity = true;
            }
            let clean = anonymise(&entry.raw, own);
            let milestone = is_milestone_line(&entry.cat, &entry.detail, prob_kind.is_some());
            entries.push((entry.ts_ms, clean, milestone));
            if let Some(kind) = prob_kind {
                if let Some(t) = entry.ts_ms {
                    if entry.cat == "boot_notice" {
                        boot_notice_times.push(t);
                    } else {
                        problem_times.push(t);
                    }
                }
                let text = clip_chars(&anonymise(&entry.detail, own), MAX_PROBLEM_CHARS);
                let key = shape(&text);
                if let Some(p) = out
                    .problems
                    .iter_mut()
                    .find(|p| p.kind == kind && p.category == entry.cat && shape(&p.text) == key)
                {
                    p.count = p.count.saturating_add(1);
                } else if out.problems.len() < MAX_PROBLEMS {
                    out.problems.push(Problem {
                        kind,
                        ts: entry.ts.clone(),
                        category: entry.cat.clone(),
                        text,
                        count: 1,
                    });
                }
            }
        }
    }

    for p in crash_logs {
        let Some(mt) = mtime_secs(p) else { continue };
        if mt <= settings.last_crash_mtime {
            continue;
        }
        out.newest_crash_mtime = out.newest_crash_mtime.max(mt);
        if out.crash_log.is_some() {
            continue;
        }
        if let Some(text) = read_tail(p, 256 * 1024) {
            // Only stall lines appended since the last report: the crash in it was sent already.
            let key = crash_key(&text);
            if key.is_empty() || key == settings.last_crash_key {
                continue;
            }
            out.newest_crash_key = key;
            // Signature first, from the raw report: anonymising could touch its hex offsets.
            out.crash = crate::crash_id::parse_crash_log(
                &text,
                out.client_version.as_deref().unwrap_or(""),
            );
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(MAX_CRASH_LINES);
            let clean: Vec<String> = lines[start..].iter().map(|l| anonymise(l, own)).collect();
            let first = clean
                .iter()
                .rev()
                .find(|l| l.contains("[americasm-panic]") || contains_ci(l, "[americasm-veh]"))
                .cloned()
                .unwrap_or_else(|| "The game crashed (see crash log).".to_owned());
            out.problems.insert(
                0,
                Problem {
                    kind: ProblemKind::Crash,
                    ts: String::new(),
                    category: "asi-crash.log".to_owned(),
                    text: clip_chars(&first, MAX_PROBLEM_CHARS),
                    count: 1,
                },
            );
            out.problems.truncate(MAX_PROBLEMS);
            out.crash_log = Some(clean.join("\n"));
        }
    }

    // A boot notice describes the previous run. Keep it reportable on its own, but a
    // fresh crash, a player report, or a session with later world/connection activity needs
    // the full milestone + terminating tail rather than only startup lines.
    let keep_tail = !around_problems
        || out.crash_log.is_some()
        || (has_post_boot_activity && problem_times.is_empty());
    if !around_problems || out.crash_log.is_some() {
        out.problems.retain(|p| p.category != "boot_notice");
    } else if !has_post_boot_activity {
        problem_times.extend(boot_notice_times);
    }

    let filtered: Vec<(Option<i64>, String, bool)> = if problem_times.is_empty() || keep_tail {
        entries
    } else {
        entries
            .into_iter()
            .filter(|(t, _, milestone)| {
                *milestone
                    || t.is_none_or(|t| {
                        problem_times
                            .iter()
                            .any(|p| t >= p - CONTEXT_BEFORE_MS && t <= p + CONTEXT_AFTER_MS)
                    })
            })
            .collect()
    };
    out.context = select_session_context(&filtered);
    out
}

fn filter_active_sessions(sessions: Vec<LogSession>, min_ts: &str) -> Vec<LogSession> {
    sessions
        .into_iter()
        .filter(|s| s.lines.iter().any(|l| l.ts.as_str() > min_ts))
        .collect()
}

fn prune_superseded_boot_notices(sessions: &mut Vec<LogSession>) {
    if sessions.len() < 2 {
        return;
    }
    let mut keep = vec![true; sessions.len()];
    for i in 1..sessions.len() {
        let cur = &sessions[i];
        let prev = &sessions[i - 1];
        if cur.has_boot_notice()
            && !cur.has_post_boot_activity()
            && !prev.has_clean_exit()
            && (prev.has_post_boot_activity() || prev.has_terminating_evidence())
        {
            keep[i] = false;
        }
    }
    let mut idx = 0usize;
    sessions.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
}

/// [`scan`]; `around_problems` false keeps the newest log lines instead of only those around
/// the problems found (a player's report is about what happened just now).
fn scan_with(
    settings: &BugReportSettings,
    log_files: &[PathBuf],
    crash_logs: &[PathBuf],
    own: &[String],
    around_problems: bool,
) -> Scan {
    let all_sessions = read_best_log_sessions(log_files);
    let newest_seen_ts = all_sessions
        .iter()
        .map(|s| s.end_ts.as_str())
        .max()
        .unwrap_or("")
        .to_owned();
    let mut active = filter_active_sessions(all_sessions, &settings.last_log_ts);
    prune_superseded_boot_notices(&mut active);

    if active.is_empty() {
        let mut out = scan_session(
            None,
            &settings.last_log_ts,
            false,
            crash_logs,
            settings,
            own,
            around_problems,
        );
        if newest_seen_ts > out.newest_ts {
            out.newest_ts = newest_seen_ts;
        }
        return out;
    }

    if active.len() == 1 {
        let mut out = scan_session(
            Some(&active[0]),
            &settings.last_log_ts,
            false,
            crash_logs,
            settings,
            own,
            around_problems,
        );
        if newest_seen_ts > out.newest_ts {
            out.newest_ts = newest_seen_ts;
        }
        return out;
    }

    // Multiple isolated sessions: never mix lines from two sessions into one Scan.context.
    // Pick the newest session with problems (or the newest session if crash_logs has a fresh crash).
    let mut chosen: Option<Scan> = None;
    let last_idx = active.len() - 1;
    for (i, sess) in active.iter().enumerate() {
        let c_logs = if i == last_idx { crash_logs } else { &[] };
        let s = scan_session(
            Some(sess),
            &settings.last_log_ts,
            false,
            c_logs,
            settings,
            own,
            around_problems,
        );
        if !s.problems.is_empty() || chosen.is_none() {
            chosen = Some(s);
        }
    }
    let mut out = chosen.unwrap_or_default();
    if newest_seen_ts > out.newest_ts {
        out.newest_ts = newest_seen_ts;
    }
    out
}

/// Short hash of the newest crash report line (`[americasm-veh]` / `[americasm-panic]`, which
/// carry rip and rsp), or empty when the log holds no crash report.
fn crash_key(text: &str) -> String {
    text.lines()
        .rev()
        .find(|l| l.starts_with("[americasm-panic]") || l.starts_with("[americasm-veh]"))
        .map(|l| blake3::hash(l.trim_end().as_bytes()).to_hex()[..16].to_owned())
        .unwrap_or_default()
}

/// PC facts that help reproduce a bug and identify no one: Windows build, memory, CPU threads,
/// graphics card and driver version.
pub fn system_info() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    if let Ok(n) = std::thread::available_parallelism() {
        v.push(("cpu_threads".to_owned(), n.get().to_string()));
    }
    #[cfg(windows)]
    win_info::collect(&mut v);
    v.into_iter()
        .map(|(k, val)| (k, anonymise(&clip_chars(&val, 120), &own_names())))
        .collect()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_info {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn reg_str(key: HKEY, sub: &str, name: &str) -> Option<String> {
        let (sub_w, name_w) = (wide(sub), wide(name));
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: buffers are valid and sized; RegGetValueW writes at most `len` bytes.
        let rc = unsafe {
            RegGetValueW(
                key,
                sub_w.as_ptr(),
                name_w.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        let n = (len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..n]);
        let s = s.trim_end_matches('\0').trim().to_owned();
        (!s.is_empty()).then_some(s)
    }

    fn reg_dword(key: HKEY, sub: &str, name: &str) -> Option<u32> {
        let (sub_w, name_w) = (wide(sub), wide(name));
        let mut val: u32 = 0;
        let mut len = 4u32;
        // SAFETY: `val` is a valid 4-byte buffer.
        let rc = unsafe {
            RegGetValueW(
                key,
                sub_w.as_ptr(),
                name_w.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut val).cast(),
                &raw mut len,
            )
        };
        (rc == 0).then_some(val)
    }

    pub fn collect(v: &mut Vec<(String, String)>) {
        const NT: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let product = reg_str(HKEY_LOCAL_MACHINE, NT, "ProductName").unwrap_or_default();
        let display = reg_str(HKEY_LOCAL_MACHINE, NT, "DisplayVersion").unwrap_or_default();
        let build = reg_str(HKEY_LOCAL_MACHINE, NT, "CurrentBuild").unwrap_or_default();
        let ubr = reg_dword(HKEY_LOCAL_MACHINE, NT, "UBR");
        if !build.is_empty() {
            // Windows 11 still says "Windows 10" in ProductName; the build number tells.
            let name = if build.parse::<u32>().is_ok_and(|b| b >= 22_000) {
                product.replace("Windows 10", "Windows 11")
            } else {
                product
            };
            let ubr = ubr.map(|u| format!(".{u}")).unwrap_or_default();
            v.push((
                "windows".to_owned(),
                format!("{name} {display} build {build}{ubr}")
                    .trim()
                    .to_owned(),
            ));
        }
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: `m` is a valid MEMORYSTATUSEX with dwLength set.
        if unsafe { GlobalMemoryStatusEx(&raw mut m) } != 0 {
            let gb = |b: u64| format!("{:.1} GB", b as f64 / 1_073_741_824.0);
            v.push(("ram_total".to_owned(), gb(m.ullTotalPhys)));
            v.push(("ram_free".to_owned(), gb(m.ullAvailPhys)));
        }
        const GPU: &str =
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
        let mut n = 0;
        for i in 0..8 {
            let sub = format!("{GPU}\\{i:04}");
            let Some(desc) = reg_str(HKEY_LOCAL_MACHINE, &sub, "DriverDesc") else {
                continue;
            };
            let drv = reg_str(HKEY_LOCAL_MACHINE, &sub, "DriverVersion").unwrap_or_default();
            let key = if n == 0 {
                "gpu".to_owned()
            } else {
                format!("gpu{}", n + 1)
            };
            v.push((key, format!("{desc} (driver {drv})")));
            n += 1;
            if n >= 3 {
                break;
            }
        }
    }
}

/// JSON string with quotes.
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// UTC time stamp in the log's format.
pub fn utc_ts(t: SystemTime) -> String {
    let ms = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis()) as i64;
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        sod / 3600,
        (sod / 60) % 60,
        sod % 60
    )
}

/// A random-looking report id (not tied to the player or PC).
pub fn new_report_id() -> String {
    let mut h = blake3::Hasher::new();
    h.update(
        &SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            .to_le_bytes(),
    );
    h.update(&std::process::id().to_le_bytes());
    let stack = 0u8;
    h.update(&(std::ptr::addr_of!(stack) as usize).to_le_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// Builds the JSON report for `scan`, or `None` when there's nothing to report.
pub fn build_report(
    scan: &Scan,
    report_id: &str,
    launcher_version: &str,
    now: &str,
) -> Option<String> {
    if scan.problems.is_empty() {
        return None;
    }
    let mut kinds: Vec<ProblemKind> = scan.problems.iter().map(|p| p.kind).collect();
    kinds.sort();
    kinds.dedup();
    let mut j = String::new();
    j.push('{');
    j.push_str(&format!("\"schema\":{},", json_str(SCHEMA)));
    j.push_str(&format!("\"report_id\":{},", json_str(report_id)));
    j.push_str(&format!("\"created_utc\":{},", json_str(now)));
    j.push_str(&format!(
        "\"launcher_version\":{},",
        json_str(launcher_version)
    ));
    j.push_str(&format!(
        "\"client_version\":{},",
        json_str(scan.client_version.as_deref().unwrap_or(""))
    ));
    j.push_str(&format!("\"os\":{},", json_str(std::env::consts::OS)));
    j.push_str(&format!(
        "\"server_hash\":{},",
        json_str(scan.server_hash.as_deref().unwrap_or(""))
    ));
    j.push_str(&format!(
        "\"resources\":[{}],",
        scan.resources
            .iter()
            .map(|r| json_str(r))
            .collect::<Vec<_>>()
            .join(",")
    ));
    j.push_str("\"system\":{");
    for (i, (k, v)) in system_info().iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        j.push_str(&format!("{}:{}", json_str(k), json_str(v)));
    }
    j.push_str("},");
    let trigger = if scan.trigger.is_empty() {
        "auto"
    } else {
        scan.trigger.as_str()
    };
    j.push_str(&format!("\"trigger\":{},", json_str(trigger)));
    match &scan.crash {
        Some(c) => j.push_str(&format!(
            "\"crash\":{{\"signature\":{},\"crash_id\":{},\"kind\":{},\"fatal\":{},\"title_build\":{},\"asi_version\":{},\"last_resource\":{},\"last_native\":{}}},",
            json_str(&c.signature),
            json_str(&c.crash_id),
            json_str(&c.kind),
            c.fatal,
            json_str(&c.title_build),
            json_str(&c.asi_version),
            json_str(&c.last_resource),
            json_str(&c.last_native)
        )),
        None => j.push_str("\"crash\":null,"),
    }
    match &scan.session {
        Some(n) => j.push_str(&format!(
            "\"session\":{{\"outcome\":{},\"stage\":{},\"crash_id\":{}}},",
            json_str(&n.outcome),
            json_str(&n.stage),
            json_str(&n.crash_id)
        )),
        None => j.push_str("\"session\":null,"),
    }
    j.push_str(&format!(
        "\"kinds\":[{}],",
        kinds
            .iter()
            .map(|k| json_str(k.as_str()))
            .collect::<Vec<_>>()
            .join(",")
    ));
    j.push_str("\"problems\":[");
    for (i, p) in scan.problems.iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        j.push_str(&format!(
            "{{\"kind\":{},\"ts\":{},\"category\":{},\"text\":{},\"count\":{}}}",
            json_str(p.kind.as_str()),
            json_str(&p.ts),
            json_str(&p.category),
            json_str(&p.text),
            p.count
        ));
    }
    j.push_str("],");
    j.push_str(&format!(
        "\"log_tail\":{},",
        json_str(&scan.context.join("\n"))
    ));
    match &scan.crash_log {
        Some(c) => j.push_str(&format!("\"crash_log\":{}", json_str(c))),
        None => j.push_str("\"crash_log\":null"),
    }
    j.push('}');
    if j.len() > MAX_REPORT_BYTES {
        // Too big: drop the context, then the crash log tail, then problems. A report that is
        // still too big with nothing left to drop is not sent.
        let mut smaller = scan.clone();
        if !smaller.context.is_empty() {
            let keep = smaller.context.len() / 2;
            smaller.context.drain(..smaller.context.len() - keep);
        } else if smaller.crash_log.is_some() {
            smaller.crash_log = None;
        } else if !smaller.problems.is_empty() {
            smaller.problems.truncate(smaller.problems.len() / 2);
        } else {
            return None;
        }
        return build_report(&smaller, report_id, launcher_version, now);
    }
    Some(j)
}

/// Folder holding reports waiting to be sent.
pub fn queue_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("bug-reports").join("queue")
}

/// Saves a report in the queue, keeping at most [`MAX_QUEUED`] (oldest dropped).
pub fn enqueue(app_dir: &Path, report_id: &str, json: &str) -> std::io::Result<PathBuf> {
    let dir = queue_dir(app_dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{report_id}.json"));
    let tmp = dir.join(format!("{report_id}.json.tmp"));
    fs::write(&tmp, json)?;
    fs::rename(&tmp, &path)?;
    let mut all = queued(app_dir);
    while all.len() > MAX_QUEUED {
        let _ = fs::remove_file(all.remove(0));
    }
    Ok(path)
}

/// Queued reports, oldest first.
pub fn queued(app_dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(queue_dir(app_dir)) else {
        return Vec::new();
    };
    let mut v: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| {
            let m = fs::symlink_metadata(&p).ok()?;
            (m.is_file() && m.len() as usize <= MAX_REPORT_BYTES)
                .then(|| (m.modified().unwrap_or(UNIX_EPOCH), p))
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// Deletes every queued report (used when the player turns reports off).
pub fn clear_queue(app_dir: &Path) {
    for p in queued(app_dir) {
        let _ = fs::remove_file(p);
    }
}

/// What one background run did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunOutcome {
    /// Problems found in this run.
    pub found: usize,
    pub sent: usize,
    pub still_queued: usize,
    pub error: Option<String>,
}

/// Looks for new problems, queues a report and sends every queued one. Call on a worker thread
/// and only when the player said yes.
pub fn run_once(
    app_dir: &Path,
    log_files: &[PathBuf],
    crash_logs: &[PathBuf],
    send: &dyn Fn(&str) -> Result<(), String>,
) -> RunOutcome {
    let mut out = RunOutcome::default();
    let mut settings = BugReportSettings::load(app_dir);
    if settings.consent != Consent::Yes {
        return out;
    }
    let own = own_names();
    let mut ledger = NoticeLedger::load(app_dir);
    let all_sessions = read_best_log_sessions(log_files);
    let newest_seen_ts = all_sessions
        .iter()
        .map(|s| s.end_ts.as_str())
        .max()
        .unwrap_or("")
        .to_owned();
    let active_raw = filter_active_sessions(all_sessions, &settings.last_log_ts);

    // Track which sessions are followed by a boot_notice in the next session so we recover
    // actual terminating sessions instead of sending bare boot_notice duplicates.
    let mut followed_by_boot_notice = vec![false; active_raw.len()];
    for i in 1..active_raw.len() {
        if active_raw[i].has_boot_notice() {
            followed_by_boot_notice[i - 1] = true;
        }
    }

    let mut sessions_to_scan: Vec<(Option<&LogSession>, bool)> = Vec::new();
    for (i, sess) in active_raw.iter().enumerate() {
        let superseded_boot = i > 0
            && sess.has_boot_notice()
            && !sess.has_post_boot_activity()
            && !active_raw[i - 1].has_clean_exit()
            && (active_raw[i - 1].has_post_boot_activity()
                || active_raw[i - 1].has_terminating_evidence());
        if !superseded_boot {
            sessions_to_scan.push((Some(sess), followed_by_boot_notice[i]));
        }
    }
    if sessions_to_scan.is_empty() {
        sessions_to_scan.push((None, false));
    }

    let last_scan_idx = sessions_to_scan.len() - 1;
    let mut newest_ts = settings.last_log_ts.clone();
    let mut newest_crash_mtime = settings.last_crash_mtime;
    let mut newest_crash_key = settings.last_crash_key.clone();
    let pending_notice = crate::session_health::load_notice(app_dir).filter(|n| !n.sent);
    let pending_notice_ms = pending_notice
        .as_ref()
        .and_then(|n| ts_ms(&n.when_utc));
    let notice_target_idx = pending_notice_ms.and_then(|target_ms| {
        sessions_to_scan
            .iter()
            .enumerate()
            .filter_map(|(i, (s, _))| {
                let sess = (*s)?;
                sess.has_explicit_start
                    .then_some((sess.start_ms?.abs_diff(target_ms), i))
            })
            .min_by_key(|(d, _)| *d)
            .filter(|(d, _)| *d <= 120_000)
            .map(|(_, i)| i)
    });
    let mut consumed_notice = false;

    for (idx, (sess_opt, recover_terminating)) in sessions_to_scan.into_iter().enumerate() {
        let c_logs = if idx == last_scan_idx {
            crash_logs
        } else {
            &[]
        };
        let mut s = scan_session(
            sess_opt,
            &settings.last_log_ts,
            false,
            c_logs,
            &settings,
            &own,
            true,
        );
        if s.newest_ts > newest_ts {
            newest_ts = s.newest_ts.clone();
        }
        newest_crash_mtime = newest_crash_mtime.max(s.newest_crash_mtime);
        if !s.newest_crash_key.is_empty() {
            newest_crash_key = s.newest_crash_key.clone();
        }
        if sess_opt.is_some_and(LogSession::has_post_boot_activity) || s.crash_log.is_some() {
            ledger.boot_notice_keys.clear();
        }

        if recover_terminating
            && let Some(sess) = sess_opt
            && !sess.has_clean_exit()
        {
            s.problems.retain(|p| p.category != "boot_notice");
            if s.problems.is_empty()
                && let Some(summary) = sess.terminating_summary()
            {
                s.problems.push(Problem {
                    kind: ProblemKind::Crash,
                    ts: sess.end_ts.clone(),
                    category: "session".to_owned(),
                    text: clip_chars(&anonymise(&summary, &own), MAX_PROBLEM_CHARS),
                    count: 1,
                });
            }
        }

        // Deduplicate repeated standalone boot_notice lines against the persisted notice ledger.
        let only_boot_notice = !s.problems.is_empty()
            && s.problems.iter().all(|p| p.category == "boot_notice")
            && s.crash_log.is_none();
        if only_boot_notice {
            let active_key = if newest_crash_key.is_empty() {
                settings.last_crash_key.as_str()
            } else {
                newest_crash_key.as_str()
            };
            let bn_key = boot_notice_ledger_key(&s.problems[0].text, active_key);
            if ledger.boot_notice_keys.contains(&bn_key) {
                continue;
            }
            NoticeLedger::push_bounded(&mut ledger.boot_notice_keys, bn_key);
        }

        // A crash notice waiting in the launcher goes out with the matching report: its Send
        // button then says it was already sent.
        // An earlier run's notice must not claim a standalone boot_notice or disable its Send button.
        let matches_notice = notice_target_idx.map_or(idx == last_scan_idx, |target| idx == target);
        if !consumed_notice
            && matches_notice
            && !s.problems.iter().any(|p| p.category == "boot_notice")
            && let Some(n) = &pending_notice
        {
            let fp = n.fingerprint();
            if !ledger.crash_notice_keys.contains(&fp) {
                s.session = Some(SessionNote {
                    outcome: "abnormal".to_owned(),
                    stage: n.stage.clone(),
                    crash_id: n.crash_id.clone(),
                });
                if !s.problems.is_empty() {
                    consumed_notice = true;
                    NoticeLedger::push_bounded(&mut ledger.crash_notice_keys, fp);
                    crate::session_health::mark_notice_sent(app_dir);
                }
            }
        }

        out.found += s.problems.len();
        let id = new_report_id();
        if let Some(json) = build_report(
            &s,
            &id,
            env!("CARGO_PKG_VERSION"),
            &utc_ts(SystemTime::now()),
        ) && let Err(e) = enqueue(app_dir, &id, &json)
        {
            out.error = Some(format!("couldn't save the report: {e}"));
        }
    }

    if newest_seen_ts > newest_ts {
        newest_ts = newest_seen_ts;
    }
    // Session counts (crash-free rate per build) go out as their own small report.
    let stats = crate::session_health::pending_stats(app_dir);
    if !stats.is_empty() {
        let sid = new_report_id();
        let json = crate::session_health::stats_report(
            &stats,
            &sid,
            env!("CARGO_PKG_VERSION"),
            &utc_ts(SystemTime::now()),
        );
        if enqueue(app_dir, &sid, &json).is_ok() {
            crate::session_health::clear_stats(app_dir);
        }
    }
    settings.last_log_ts = newest_ts;
    settings.last_crash_mtime = newest_crash_mtime;
    settings.last_crash_key = newest_crash_key;
    // Another window may have changed the answer meanwhile: keep that answer.
    settings.consent = BugReportSettings::load(app_dir).consent;
    let _ = settings.save(app_dir);
    ledger.save(app_dir);
    if settings.consent != Consent::Yes {
        clear_queue(app_dir);
        return out;
    }
    for p in queued(app_dir) {
        let Ok(json) = fs::read_to_string(&p) else {
            let _ = fs::remove_file(&p);
            continue;
        };
        match send(&json) {
            Ok(()) => {
                let _ = fs::remove_file(&p);
                out.sent += 1;
            }
            Err(e) if is_permanent_rejection(&e) => {
                // Refused for good: drop this report and carry on with the next.
                let _ = fs::remove_file(&p);
                out.error = Some(e);
            }
            Err(e) => {
                out.error = Some(e);
                break;
            }
        }
    }
    out.still_queued = queued(app_dir).len();
    out
}

/// Sends the crash on the launcher's notice now, because the player pressed Send. Works with
/// automatic reports off: pressing Send is the player's consent for this one report. The log
/// lines from the session's start are included, anonymised like every report.
pub fn send_crash_now(
    notice: &crate::session_health::CrashNotice,
    log_files: &[PathBuf],
    send: &dyn Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    let settings = BugReportSettings {
        last_log_ts: notice.when_utc.clone(),
        // The crash log comes from the notice, not from disk.
        last_crash_mtime: u64::MAX,
        ..BugReportSettings::default()
    };
    let own = own_names();
    let sessions = read_best_log_sessions(log_files);
    let mut s = if let Some(target_ms) = ts_ms(&notice.when_utc) {
        // Isolate ONLY the single session matching `notice.when_utc` (never pulling an earlier
        // or later `[session_start]` session).
        let explicit: Vec<&LogSession> = sessions.iter().filter(|x| x.has_explicit_start).collect();
        let matched = if !explicit.is_empty() {
            explicit
                .into_iter()
                .filter_map(|x| Some((x.start_ms?.abs_diff(target_ms), x)))
                .min_by_key(|(d, _)| *d)
                .filter(|(d, _)| *d <= 120_000)
                .map(|(_, x)| x)
        } else {
            sessions
                .iter()
                .rfind(|x| x.end_ts >= notice.when_utc)
                .or_else(|| sessions.last())
        };
        if let Some(sess) = matched {
            scan_session(
                Some(sess),
                &notice.when_utc,
                sess.has_explicit_start,
                &[],
                &settings,
                &own,
                false,
            )
        } else {
            Scan::default()
        }
    } else {
        scan_with(&settings, log_files, &[], &own, false)
    };
    if !notice.crash_log.is_empty() {
        s.crash = crate::crash_id::parse_crash_log(&notice.crash_log, &notice.client_version);
        let clean: Vec<String> = notice
            .crash_log
            .lines()
            .map(|l| anonymise(l, &own))
            .collect();
        let first = clean
            .iter()
            .rev()
            .find(|l| l.contains("[americasm-panic]") || contains_ci(l, "[americasm-veh]"))
            .cloned()
            .unwrap_or_else(|| "The game crashed (see crash log).".to_owned());
        s.problems.insert(
            0,
            Problem {
                kind: ProblemKind::Crash,
                ts: String::new(),
                category: "asi-crash.log".to_owned(),
                text: clip_chars(&first, MAX_PROBLEM_CHARS),
                count: 1,
            },
        );
        s.problems.truncate(MAX_PROBLEMS);
        s.crash_log = Some(clean.join("\n"));
    } else {
        // No crash report (a hang, a kill or a client error): still one crash problem.
        let what = if notice.error_text.is_empty() {
            format!("The game closed unexpectedly {}.", notice.stage_words())
        } else {
            anonymise(&notice.error_text, &own)
        };
        s.problems.insert(
            0,
            Problem {
                kind: ProblemKind::Crash,
                ts: String::new(),
                category: "session".to_owned(),
                text: clip_chars(&what, MAX_PROBLEM_CHARS),
                count: 1,
            },
        );
    }
    if s.client_version.is_none() && !notice.client_version.is_empty() {
        s.client_version = Some(notice.client_version.clone());
    }
    s.session = Some(SessionNote {
        outcome: "abnormal".to_owned(),
        stage: notice.stage.clone(),
        crash_id: notice.crash_id.clone(),
    });
    s.trigger = "player".to_owned();
    let json = build_report(
        &s,
        &new_report_id(),
        env!("CARGO_PKG_VERSION"),
        &utc_ts(SystemTime::now()),
    )
    .ok_or_else(|| "nothing to send".to_owned())?;
    // The small crash dump goes only with this report, and only when the report still fits.
    let json = match crate::session_health::dump_to_send(notice) {
        Some(dump) => {
            let with = format!(
                "{},\"dump\":{{\"format\":\"minidump.gz\",\"bytes\":{},\"raw_bytes\":{},\"base64\":{}}}}}",
                &json[..json.len() - 1],
                dump.gzip.len(),
                dump.raw_bytes,
                json_str(&crate::session_health::base64(&dump.gzip))
            );
            if with.len() <= MAX_REPORT_BYTES {
                with
            } else {
                json
            }
        }
        None => json,
    };
    send(&json)
}

/// Folder inside `data-mp` where "Report a bug" leaves requests for the launcher.
pub const PLAYER_OUTBOX: &str = "bug-reports/outbox";
/// First line of a request file.
pub const PLAYER_REQUEST_SCHEMA: &str = "americasm.playerreport/1";
/// Largest screenshot sent with a player's report (JPEG bytes; the intake takes 300 KiB).
pub const MAX_PLAYER_SHOT: usize = 290 * 1024;
/// Longest line a player can write.
pub const MAX_PLAYER_NOTE: usize = 300;
/// How far back the log goes in a player's report.
const PLAYER_LOG_BACK_MS: i64 = 20 * 60 * 1000;
/// Lines of `americasm-play.log` (the host's output) in a player's report.
const PLAYER_PLAY_LOG_LINES: usize = 150;
/// Requests older than this are dropped unsent.
const PLAYER_REQUEST_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 3600);

/// One "Report a bug" waiting in `<data-mp>\bug-reports\outbox\`.
///
/// `<id>.txt` holds `key=value` lines (`schema=americasm.playerreport/1`, `created_utc`,
/// `client_version`, `server`, `note`; values on one line); `<id>.jpg` is the optional
/// screenshot. The game writes the same files (`crates/americasm-client-asi/src/bug_report.rs`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlayerRequest {
    /// 16 lower-case hex digits (the file name).
    pub id: String,
    pub created_utc: String,
    pub client_version: String,
    pub server: String,
    pub note: String,
    /// The JPEG beside the request, when there is one.
    pub shot: Option<PathBuf>,
    /// Folders the game wrote `americasm.log` to (`log_dirs=a|b`): read first, so a game in
    /// its own folder or sandbox sends its own log.
    pub log_dirs: Vec<PathBuf>,
}

fn one_line(s: &str, max: usize) -> String {
    clip_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

fn is_request_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl PlayerRequest {
    pub fn to_text(&self) -> String {
        format!(
            "schema={PLAYER_REQUEST_SCHEMA}\ncreated_utc={}\nclient_version={}\nserver={}\nnote={}\nlog_dirs={}\n",
            one_line(&self.created_utc, 40),
            one_line(&self.client_version, 40),
            one_line(&self.server, 80),
            one_line(&self.note, MAX_PLAYER_NOTE),
            self.log_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("|"),
        )
    }

    /// Reads `<dir>/<id>.txt` (and notes `<id>.jpg`).
    pub fn load(dir: &Path, id: &str) -> Option<Self> {
        if !is_request_id(id) {
            return None;
        }
        let path = dir.join(format!("{id}.txt"));
        let m = fs::symlink_metadata(&path).ok()?;
        if !m.is_file() || m.len() > 8 * 1024 {
            return None;
        }
        let text = fs::read_to_string(&path).ok()?;
        let mut r = Self {
            id: id.to_owned(),
            ..Self::default()
        };
        let mut schema_ok = false;
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            match k.trim() {
                "schema" => schema_ok = v.trim() == PLAYER_REQUEST_SCHEMA,
                "created_utc" => r.created_utc = one_line(v, 40),
                "client_version" => r.client_version = one_line(v, 40),
                "server" => r.server = one_line(v, 80),
                "note" => r.note = one_line(v, MAX_PLAYER_NOTE),
                "log_dirs" => {
                    r.log_dirs = v
                        .trim()
                        .split('|')
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .take(4)
                        .collect();
                }
                _ => {}
            }
        }
        if !schema_ok {
            return None;
        }
        let shot = dir.join(format!("{id}.jpg"));
        r.shot = fs::symlink_metadata(&shot)
            .is_ok_and(|m| m.is_file() && m.len() as usize <= MAX_PLAYER_SHOT)
            .then_some(shot);
        Some(r)
    }

    /// Removes the request and its screenshot.
    pub fn remove(&self, dir: &Path) {
        let _ = fs::remove_file(dir.join(format!("{}.txt", self.id)));
        let _ = fs::remove_file(dir.join(format!("{}.jpg", self.id)));
    }
}

/// Leaves a request in `<data_mp>\bug-reports\outbox\` (the launcher's own "Report a bug").
pub fn write_player_request(
    data_mp: &Path,
    note: &str,
    server: &str,
    client_version: &str,
    shot_jpeg: Option<&[u8]>,
) -> std::io::Result<PlayerRequest> {
    let dir = data_mp.join(PLAYER_OUTBOX);
    fs::create_dir_all(&dir)?;
    let mut r = PlayerRequest {
        id: new_report_id(),
        created_utc: utc_ts(SystemTime::now()),
        client_version: client_version.to_owned(),
        server: server.to_owned(),
        note: note.to_owned(),
        shot: None,
        log_dirs: Vec::new(),
    };
    if let Some(jpg) = shot_jpeg.filter(|j| j.len() <= MAX_PLAYER_SHOT) {
        let p = dir.join(format!("{}.jpg", r.id));
        fs::write(&p, jpg)?;
        r.shot = Some(p);
    }
    // The text goes last: a reader only picks up requests whose `.txt` exists.
    let tmp = dir.join(format!("{}.txt.tmp", r.id));
    fs::write(&tmp, r.to_text())?;
    fs::rename(&tmp, dir.join(format!("{}.txt", r.id)))?;
    Ok(r)
}

/// Requests waiting in `data_mp`'s outbox, oldest first.
pub fn player_requests(data_mp: &Path) -> Vec<PlayerRequest> {
    let dir = data_mp.join(PLAYER_OUTBOX);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut v: Vec<(SystemTime, PlayerRequest)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".txt")?;
            let r = PlayerRequest::load(&dir, id)?;
            let t = e.metadata().ok()?.modified().unwrap_or(UNIX_EPOCH);
            Some((t, r))
        })
        .collect();
    v.sort_by_key(|a| a.0);
    v.into_iter().map(|(_, r)| r).collect()
}

/// The server's name for a report. A bare address (direct connect, a LAN or private server)
/// is not shown: the issue is public.
fn server_label(server: &str, own: &[String]) -> String {
    let s = one_line(server, 80);
    let host = s.rsplit_once(':').map_or(s.as_str(), |(h, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            s.as_str()
        }
    });
    let host = host.trim_matches(['[', ']']);
    let looks_like_address = host.parse::<std::net::IpAddr>().is_ok()
        || (host.contains('.')
            && !host.contains(' ')
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
    if s.is_empty() {
        String::new()
    } else if looks_like_address {
        "direct connect (address not shown)".to_owned()
    } else {
        anonymise(&s, own)
    }
}

/// The JSON report for a player's request. `play_logs` are `americasm-play.log` candidates.
pub fn build_player_report(
    req: &PlayerRequest,
    log_files: &[PathBuf],
    play_logs: &[PathBuf],
    report_id: &str,
    launcher_version: &str,
    now: &str,
) -> Option<String> {
    let own = own_names();
    let from = ts_ms(&req.created_utc)
        .map(|ms| ms - PLAYER_LOG_BACK_MS)
        .and_then(|ms| u64::try_from(ms).ok())
        .map(|ms| utc_ts(UNIX_EPOCH + Duration::from_millis(ms)))
        .unwrap_or_default();
    let settings = BugReportSettings {
        last_log_ts: from,
        last_crash_mtime: u64::MAX,
        ..BugReportSettings::default()
    };
    // The game's own log folders first; `scan` keeps the log with the newest line.
    let mut logs: Vec<PathBuf> = req
        .log_dirs
        .iter()
        .map(|d| d.join("americasm.log"))
        .collect();
    logs.extend(log_files.iter().cloned());
    let mut plays: Vec<PathBuf> = req
        .log_dirs
        .iter()
        .map(|d| d.join("americasm-play.log"))
        .collect();
    plays.extend(play_logs.iter().cloned());
    let mut s = scan_with(&settings, &logs, &[], &own, false);
    let note = anonymise(&one_line(&req.note, MAX_PLAYER_NOTE), &own);
    s.problems.insert(
        0,
        Problem {
            kind: ProblemKind::Player,
            ts: req.created_utc.clone(),
            category: "report".to_owned(),
            text: if note.is_empty() {
                "(no text)".to_owned()
            } else {
                note.clone()
            },
            count: 1,
        },
    );
    s.problems.truncate(MAX_PROBLEMS);
    if s.client_version.is_none() && !req.client_version.is_empty() {
        s.client_version = Some(req.client_version.clone());
    }
    if let Some(text) = plays.iter().find_map(|p| read_tail(p, 64 * 1024)) {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(PLAYER_PLAY_LOG_LINES);
        s.context
            .push("----- americasm-play.log (end) -----".to_owned());
        s.context
            .extend(lines[start..].iter().map(|l| anonymise(l, &own)));
    }
    s.trigger = "player".to_owned();
    let shot = req
        .shot
        .as_ref()
        .and_then(|p| fs::read(p).ok())
        .filter(|b| b.len() <= MAX_PLAYER_SHOT && b.starts_with(&[0xFF, 0xD8, 0xFF]));
    let extra = |with_shot: bool| {
        let mut e = format!(
            ",\"note\":{},\"server_name\":{}",
            json_str(&note),
            json_str(&server_label(&req.server, &own))
        );
        if let (true, Some(b)) = (with_shot, &shot) {
            e.push_str(&format!(
                ",\"screenshot\":{{\"format\":\"jpeg\",\"base64\":{}}}",
                json_str(&crate::session_health::base64(b))
            ));
        }
        e
    };
    // The log shrinks first so the screenshot fits; without room for it, it stays home.
    for with_shot in [true, false] {
        let mut t = s.clone();
        loop {
            let json = build_report(&t, report_id, launcher_version, now)?;
            let full = format!("{}{}}}", &json[..json.len() - 1], extra(with_shot));
            if full.len() <= MAX_REPORT_BYTES {
                return Some(full);
            }
            if t.context.is_empty() {
                break;
            }
            let keep = t.context.len() / 2;
            t.context.drain(..t.context.len() - keep);
        }
    }
    None
}

/// Where "Report a bug" requests and the logs that go with them live: the AppData layout and
/// the install folder (`target`, the game's own `data-mp`/`logs` in older setups).
/// Returns `(data-mp folders, americasm.log candidates, americasm-play.log candidates)`.
pub fn player_paths(
    layouts: &[crate::AppDataLayout],
    target: Option<&Path>,
) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let (mut mps, mut logs, mut plays) = (Vec::new(), Vec::new(), Vec::new());
    for l in layouts {
        mps.push(l.data_mp_dir.clone());
        logs.push(l.logs_dir.join("americasm.log"));
        logs.push(l.root.join("americasm.log"));
        plays.push(l.logs_dir.join("americasm-play.log"));
    }
    if let Some(t) = target {
        mps.push(t.join("data-mp"));
        logs.push(t.join("logs").join("americasm.log"));
        plays.push(t.join("logs").join("americasm-play.log"));
    }
    for v in [&mut mps, &mut logs, &mut plays] {
        let mut seen = Vec::new();
        v.retain(|p| {
            let new = !seen.contains(p);
            seen.push(p.clone());
            new
        });
    }
    (mps, logs, plays)
}

/// What sending the outbox did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlayerOutcome {
    pub sent: usize,
    pub still_waiting: usize,
    pub error: Option<String>,
}

/// Sends every waiting "Report a bug" request in the `data_mps` outboxes, removing each one
/// sent (and any too old or broken to send).
pub fn send_player_outbox(
    data_mps: &[PathBuf],
    log_files: &[PathBuf],
    play_logs: &[PathBuf],
    send: &dyn Fn(&str) -> Result<(), String>,
) -> PlayerOutcome {
    let mut out = PlayerOutcome::default();
    let mut seen: Vec<PathBuf> = Vec::new();
    for d in data_mps {
        let dir = d.join(PLAYER_OUTBOX);
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir.clone());
        for r in player_requests(d) {
            if out.error.is_some() {
                out.still_waiting += 1;
                continue;
            }
            let age = fs::metadata(dir.join(format!("{}.txt", r.id)))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a > PLAYER_REQUEST_MAX_AGE) {
                r.remove(&dir);
                continue;
            }
            let Some(json) = build_player_report(
                &r,
                log_files,
                play_logs,
                &r.id,
                env!("CARGO_PKG_VERSION"),
                &utc_ts(SystemTime::now()),
            ) else {
                r.remove(&dir);
                continue;
            };
            match send(&json) {
                Ok(()) => {
                    r.remove(&dir);
                    out.sent += 1;
                }
                Err(e) => {
                    out.error = Some(e);
                    out.still_waiting += 1;
                }
            }
        }
    }
    out
}

/// True when the server answered with a permanent client error (4xx except 408 and 429): the
/// same report would be refused again, so it must not block the rest of the queue.
fn is_permanent_rejection(err: &str) -> bool {
    let Some(rest) = err.split("answered HTTP ").nth(1) else {
        return false;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    matches!(digits.parse::<u16>(), Ok(400..=499)) && !matches!(digits.as_str(), "408" | "429")
}

/// Sends one report to [`BUG_REPORT_URL`].
pub fn send_report(json: &str) -> Result<(), String> {
    crate::winhttp::https_post_json(
        BUG_REPORT_URL,
        BUG_REPORT_HOSTS,
        json.as_bytes(),
        Duration::from_secs(20),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The newest crash log's modified time (so turning reports on doesn't send an old crash).
pub fn newest_mtime(paths: &[PathBuf]) -> u64 {
    paths
        .iter()
        .filter_map(|p| mtime_secs(p))
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_rejections_are_4xx_except_408_and_429() {
        assert!(is_permanent_rejection("x.example answered HTTP 400"));
        assert!(is_permanent_rejection("x.example answered HTTP 413"));
        assert!(!is_permanent_rejection("x.example answered HTTP 408"));
        assert!(!is_permanent_rejection("x.example answered HTTP 429"));
        assert!(!is_permanent_rejection("x.example answered HTTP 503"));
        assert!(!is_permanent_rejection("couldn't connect to x.example"));
    }

    #[test]
    fn permanent_rejection_drops_report_and_continues_queue() {
        let d = tmp("perm");
        let app = d.join("app");
        let log = d.join("americasm.log");
        fs::write(&log, "[2026-12-17T12:00:01.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: boom\n").unwrap();
        let mut s = BugReportSettings::default();
        s.set_consent(true, "2026-12-17T11:00:00.000Z", 0);
        s.save(&app).unwrap();
        let r = run_once(&app, std::slice::from_ref(&log), &[], &|_| {
            Err("x.example answered HTTP 400".into())
        });
        assert_eq!((r.sent, r.still_queued), (0, 0));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn replace_ci_is_char_boundary_safe_when_lowercase_changes_length() {
        assert_eq!(replace_ci("C:\\Users\\Alice\\x ALICE", "alice", "<user>"), "C:\\Users\\<user>\\x <user>");
        // U+0130 lowercases to two chars and is longer in bytes after folding.
        assert_eq!(replace_ci("path \u{130}stvan end", "\u{130}stvan", "<user>"), "path <user> end");
        assert_eq!(replace_ci("\u{130} alice", "alice", "<user>"), "\u{130} <user>");
        // Kelvin sign and Angstrom sign fold to ASCII k and a-ring.
        assert_eq!(replace_ci("\u{212A}im home", "kim", "<user>"), "<user> home");
        assert_eq!(replace_ci("x \u{212B}ke y", "\u{e5}ke", "<user>"), "x <user> y");
        assert_eq!(replace_ci("nothing here", "", "<user>"), "nothing here");
        assert_eq!(replace_ci("aaa", "aa", "X"), "Xa");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("am-bugrep-{name}-{}", new_report_id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn player_report_carries_note_shot_recent_log_and_play_log() {
        let d = tmp("player");
        let data_mp = d.join("data-mp");
        let logs = d.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let now = utc_ts(SystemTime::now());
        let old = utc_ts(SystemTime::now() - Duration::from_secs(3600));
        fs::write(
            logs.join("americasm.log"),
            format!(
                "[{old}] [v3.6.3 proto=7] [boot] too old to send\n\
                 [{now}] [v3.6.3 proto=7] [story_guard] watch resurrect_ped 10.1.2.3\n\
                 [{now}] [v3.6.3 proto=7] [script] [shop] SCRIPT ERROR: x.lua:1: nil\n"
            ),
        )
        .unwrap();
        fs::write(
            logs.join("americasm-play.log"),
            "host line one\nhost line two\n",
        )
        .unwrap();
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
        let r = write_player_request(
            &data_mp,
            "Car   falls\nthrough the road",
            "SixLife RP",
            "3.6.3",
            Some(&jpg),
        )
        .unwrap();
        let waiting = player_requests(&data_mp);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].note, "Car falls through the road");
        assert!(waiting[0].shot.is_some());
        let j = build_player_report(
            &waiting[0],
            &[logs.join("americasm.log")],
            &[logs.join("americasm-play.log")],
            &r.id,
            "4.0.0",
            &now,
        )
        .unwrap();
        assert!(j.contains("\"trigger\":\"player\""));
        assert!(j.contains("\"kind\":\"player\""));
        assert!(j.contains("\"note\":\"Car falls through the road\""));
        assert!(j.contains("\"server_name\":\"SixLife RP\""));
        assert!(j.contains(&crate::session_health::base64(&jpg)));
        assert!(j.contains("watch resurrect_ped"));
        assert!(j.contains("host line two"));
        assert!(!j.contains("too old to send"));
        assert!(!j.contains("10.1.2.3"));
        // Sending removes it; a failed send keeps it for the next launcher start.
        let fail = send_player_outbox(
            std::slice::from_ref(&data_mp),
            &[logs.join("americasm.log")],
            &[],
            &|_| Err("offline".into()),
        );
        assert_eq!((fail.sent, fail.still_waiting), (0, 1));
        let got = std::sync::Mutex::new(Vec::new());
        let ok = send_player_outbox(
            &[data_mp.clone(), data_mp.clone()],
            &[logs.join("americasm.log")],
            &[],
            &|j| {
                got.lock().unwrap().push(j.to_owned());
                Ok(())
            },
        );
        assert_eq!((ok.sent, ok.still_waiting), (1, 0));
        assert!(got.lock().unwrap()[0].contains(&r.id));
        assert!(player_requests(&data_mp).is_empty());
        assert!(
            !data_mp
                .join(PLAYER_OUTBOX)
                .join(format!("{}.jpg", r.id))
                .exists()
        );
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn server_addresses_stay_out_and_the_games_own_log_folder_is_read() {
        let own: Vec<String> = Vec::new();
        assert_eq!(server_label("SixLife RP", &own), "SixLife RP");
        for addr in ["127.0.0.1:30410", "192.168.1.20", "[2001:db8::1]:30120", "play.example.net:30120"] {
            assert_eq!(server_label(addr, &own), "direct connect (address not shown)", "{addr}");
        }
        assert_eq!(server_label("", &own), "");

        let d = tmp("player-logdir");
        let game_logs = d.join("sandbox-logs");
        fs::create_dir_all(&game_logs).unwrap();
        let now = utc_ts(SystemTime::now());
        fs::write(
            game_logs.join("americasm.log"),
            format!("[{now}] [v4.0.0 proto=7] [story_guard] from the sandbox log\n"),
        )
        .unwrap();
        let mut r = write_player_request(&d, "logs please", "127.0.0.1:30410", "4.0.0", None).unwrap();
        r.log_dirs = vec![game_logs.clone()];
        let dir = d.join(PLAYER_OUTBOX);
        fs::write(dir.join(format!("{}.txt", r.id)), r.to_text()).unwrap();
        let back = PlayerRequest::load(&dir, &r.id).unwrap();
        assert_eq!(back.log_dirs, vec![game_logs]);
        let j = build_player_report(&back, &[], &[], &r.id, "4.0.0", &now).unwrap();
        assert!(j.contains("from the sandbox log"));
        assert!(!j.contains("30410"));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn big_logs_shrink_so_the_screenshot_fits() {
        let d = tmp("player-big");
        let logs = d.join("americasm.log");
        let now = utc_ts(SystemTime::now());
        let line = format!("[{now}] [v3.6.3 proto=7] [boot] {}\n", "x".repeat(250));
        fs::write(&logs, line.repeat(3000)).unwrap();
        let mut jpg = vec![0xFF, 0xD8, 0xFF];
        jpg.resize(MAX_PLAYER_SHOT, 7);
        let r = write_player_request(&d, "big", "", "", Some(&jpg)).unwrap();
        let r = PlayerRequest::load(&d.join(PLAYER_OUTBOX), &r.id).unwrap();
        let j = build_player_report(&r, &[logs], &[], &r.id, "4.0.0", &now).unwrap();
        assert!(j.len() <= MAX_REPORT_BYTES);
        assert!(j.contains("\"screenshot\""));
        // Junk request files are skipped.
        fs::write(
            d.join(PLAYER_OUTBOX).join("0123456789abcdef.txt"),
            "note=x\n",
        )
        .unwrap();
        fs::write(
            d.join(PLAYER_OUTBOX).join("../evil.txt"),
            "schema=americasm.playerreport/1",
        )
        .unwrap();
        assert_eq!(player_requests(&d).len(), 1);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn settings_round_trip_and_default_is_ask() {
        assert_eq!(BugReportSettings::parse("").consent, Consent::Ask);
        let mut s = BugReportSettings::default();
        s.set_consent(true, "2026-12-17T14:00:00.000Z", 5);
        let back = BugReportSettings::parse(&s.to_text());
        assert_eq!(back, s);
        assert_eq!(back.consent, Consent::Yes);
        s.set_consent(false, "x", 0);
        assert_eq!(BugReportSettings::parse(&s.to_text()).consent, Consent::No);
    }

    #[test]
    fn classifies_script_native_nui_and_crash_lines() {
        assert_eq!(
            classify(
                "script",
                "[shop] SCRIPT ERROR: @shop/client.lua:12: attempt to index a nil value"
            ),
            Some(ProblemKind::Script)
        );
        assert_eq!(
            classify("script", "[shop] ERROR: boom"),
            Some(ProblemKind::Script)
        );
        assert_eq!(
            classify("script", "[shop] stopped: watchdog"),
            Some(ProblemKind::Script)
        );
        assert_eq!(classify("script", "[shop] payment error happened"), None);
        assert_eq!(classify("script", "[shop] hello"), None);
        assert_eq!(
            classify("native_call_refused", "0x1234"),
            Some(ProblemKind::Native)
        );
        assert_eq!(
            classify("native_notify_unresolved", "a,b"),
            Some(ProblemKind::Native)
        );
        assert_eq!(classify("native_notify", "route=x"), None);
        assert_eq!(
            classify("nui_mount_err", "resource=x"),
            Some(ProblemKind::Nui)
        );
        assert_eq!(
            classify("nui_asset_refused", "url=x"),
            Some(ProblemKind::Nui)
        );
        assert_eq!(classify("nui_attach", "ok"), None);
        assert_eq!(
            classify(
                "boot",
                "[americasm-panic] sha=abc thread=main at x.rs:1:2: oops"
            ),
            Some(ProblemKind::Crash)
        );
        assert_eq!(classify("connect_error", "endpoint=x err=y"), None);
    }

    #[test]
    fn anonymises_ips_ids_users_and_names() {
        let own = vec!["LucasPC".to_owned(), "lucas".to_owned()];
        let line = r"C:\Users\Lucas\AppData endpoint=192.168.1.20:30120 peer=8.8.8.8 name=Bob token=abc key=7f3a9c2e7f3a9c2e7f3a9c2e7f3a9c2e7f3a host LucasPC discord=123456789012345678 mail a.b@c.se ok 127.0.0.1";
        let out = anonymise(line, &own);
        for bad in [
            "Lucas",
            "lucas",
            "192.168",
            "8.8.8.8",
            "Bob",
            "abc",
            "7f3a9c2e7f3a9c2e7f3a",
            "123456789012345678",
            "a.b@c.se",
        ] {
            assert!(!out.contains(bad), "{bad} left in {out}");
        }
        assert!(out.contains("127.0.0.1"));
        assert!(out.contains("ok"));
        // Versions and plain numbers stay.
        assert_eq!(anonymise("v3.5.0 took 12ms", &[]), "v3.5.0 took 12ms");
    }

    #[test]
    fn scan_finds_only_new_problems_and_dedupes() {
        let d = tmp("scan");
        let log = d.join("americasm.log");
        fs::write(
            &log,
            "[2026-12-17T10:00:00.000Z] [v3.5.0 proto=7] [script] [old] ERROR: before consent\n\
             [2026-12-17T12:00:00.000Z] [v3.5.0 proto=7] [world_ready] ok\n\
             [2026-12-17T12:00:01.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: nil at line 12\n\
             [2026-12-17T12:00:02.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: nil at line 13\n\
             [2026-12-17T12:00:03.000Z] [v3.5.0 proto=7] [nui_mount_err] resource=hud url=x err=404\n\
             [2026-12-17T12:00:04.000Z] [v3.5.0 proto=7] [native_call_refused] 0xDEAD by peer 8.8.4.4\n",
        )
        .unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            last_log_ts: "2026-12-17T11:00:00.000Z".to_owned(),
            last_crash_mtime: 0,
            last_crash_key: String::new(),
        };
        let s = scan(&st, std::slice::from_ref(&log), &[], &[]);
        assert_eq!(s.problems.len(), 3, "{:?}", s.problems);
        assert_eq!(s.problems[0].count, 2);
        assert_eq!(s.problems[0].kind, ProblemKind::Script);
        assert_eq!(s.client_version.as_deref(), Some("3.5.0"));
        assert_eq!(s.newest_ts, "2026-12-17T12:00:04.000Z");
        assert!(!s.context.iter().any(|l| l.contains("before consent")));
        assert!(!s.context.iter().any(|l| l.contains("8.8.4.4")));
        let json = build_report(&s, "abc", "3.5.0", "2026-12-17T12:01:00.000Z").unwrap();
        assert!(json.starts_with("{\"schema\":\"americasm.bugreport/1\""));
        assert!(json.contains("\"kinds\":[\"script\",\"native\",\"nui\"]"));
        // Nothing new the second time.
        let st2 = BugReportSettings {
            last_log_ts: s.newest_ts.clone(),
            ..st
        };
        assert!(scan(&st2, &[log], &[], &[]).problems.is_empty());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn new_crash_log_is_a_crash_problem_once() {
        let d = tmp("crash");
        let c = d.join("asi-crash.log");
        fs::write(
            &c,
            "[americasm-veh] unhandled process terminating exception=0xC0000005\n",
        )
        .unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            ..BugReportSettings::default()
        };
        let s = scan(&st, &[], std::slice::from_ref(&c), &[]);
        assert_eq!(s.problems[0].kind, ProblemKind::Crash);
        assert!(s.crash_log.is_some());
        let st2 = BugReportSettings {
            last_crash_mtime: s.newest_crash_mtime,
            ..st
        };
        assert!(scan(&st2, &[], &[c], &[]).problems.is_empty());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn stall_lines_appended_later_dont_resend_the_old_crash() {
        let d = tmp("crash-stall");
        let c = d.join("asi-crash.log");
        let old = "[americasm-veh] first-chance exception=0xc0000005 (ACCESS_VIOLATION) sha=9c614e34 rip=0x1 (title+0x02215c35) rsp=0xfe3c1ff840\n";
        fs::write(&c, old).unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            ..BugReportSettings::default()
        };
        let s = scan(&st, &[], std::slice::from_ref(&c), &[]);
        assert_eq!(s.problems[0].kind, ProblemKind::Crash);
        // A later session only appends stall snapshots; mtime is newer but the crash is the same.
        let st2 = BugReportSettings {
            last_crash_mtime: 0,
            last_crash_key: s.newest_crash_key.clone(),
            ..st.clone()
        };
        fs::write(
            &c,
            format!("{old}[americasm-stall] sha=62ff589b threads=9\n"),
        )
        .unwrap();
        assert!(
            scan(&st2, &[], std::slice::from_ref(&c), &[])
                .problems
                .is_empty()
        );
        // A real new crash still goes out.
        fs::write(&c, format!("{old}[americasm-veh] first-chance exception=0xc0000005 rip=0x2 (title+0x04e98e1a) rsp=0x5daa3fecc0\n")).unwrap();
        let s3 = scan(&st2, &[], &[c], &[]);
        assert_eq!(s3.problems[0].kind, ProblemKind::Crash);
        let _ = fs::remove_dir_all(d);
    }

    const LOG_AFTER_FAILED_START: &str = concat!(
        "[2026-12-17T12:00:04.000Z] [v3.6.3 proto=2] [boot_notice] Last session ended unexpectedly while downloading server resources. Report: asi-crash.log\n",
        "[2026-12-17T12:00:05.000Z] [v3.6.3 proto=2] [script] [shop] ERROR: early\n",
        "[2026-12-17T12:06:00.000Z] [v3.6.3 proto=3] [health_30s] final world sample\n",
    );

    #[test]
    fn manual_crash_report_keeps_the_current_tail_after_a_prior_boot_notice() {
        let d = tmp("manual-tail");
        let log = d.join("americasm.log");
        fs::write(&log, LOG_AFTER_FAILED_START).unwrap();
        let notice = crate::session_health::CrashNotice {
            when_utc: "2026-12-17T12:00:00.000Z".into(),
            stage: "in_world".into(),
            ..Default::default()
        };
        send_crash_now(&notice, &[log], &|j| {
            assert!(j.contains("final world sample"));
            assert!(j.contains("\"category\":\"session\""));
            assert!(j.contains("\"category\":\"script\""));
            assert!(!j.contains("\"category\":\"boot_notice\""));
            Ok(())
        })
        .unwrap();
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn fresh_crash_log_keeps_the_current_tail_in_automatic_reports() {
        let d = tmp("auto-tail");
        let log = d.join("americasm.log");
        fs::write(&log, LOG_AFTER_FAILED_START).unwrap();
        let crash = d.join("asi-crash.log");
        fs::write(
            &crash,
            "[americasm-panic] sha=abc thread=main at x.rs:1:2: oops\n",
        )
        .unwrap();
        let s = scan(&BugReportSettings::default(), &[log], &[crash], &[]);
        assert!(s.context.last().unwrap().contains("final world sample"));
        assert_eq!(s.problems[0].category, "asi-crash.log");
        assert!(!s.problems.iter().any(|p| p.category == "boot_notice"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_standalone_prior_boot_notice_does_not_consume_a_new_session_notice() {
        let d = tmp("prior-notice");
        let log = d.join("americasm.log");
        fs::write(&log, LOG_AFTER_FAILED_START.lines().next().unwrap()).unwrap();
        let mut settings = BugReportSettings::default();
        settings.set_consent(true, "2026-12-17T11:00:00.000Z", 0);
        settings.save(&d).unwrap();
        fs::write(
            d.join(crate::session_health::NOTICE_FILENAME),
            "when_utc=2026-12-17T12:00:00.000Z\nstage=in_world\nsent=0\n",
        )
        .unwrap();
        let result = run_once(&d, &[log], &[], &|j| {
            assert!(j.contains("\"category\":\"boot_notice\""));
            assert!(j.contains("\"session\":null"));
            Ok(())
        });
        assert_eq!(result.sent, 1);
        assert!(!crate::session_health::load_notice(&d).unwrap().sent);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn crash_report_carries_signature_id_and_session() {
        let d = tmp("crashid");
        let c = d.join("asi-crash.log");
        fs::write(
            &c,
            "[americasm-veh] UNHANDLED process terminating exception=0xc0000005 (ACCESS_VIOLATION) sha=abc rip=0x1 (title+0x00613b56) rsp=0x1 fault_addr=n/a title_base=0x0 title_build=675b2000-9a3000\n  context: asi=4.0.0 title_build=675b2000-9a3000 last_resource=qb-core last_native=0x0000000000000001\n",
        )
        .unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            ..BugReportSettings::default()
        };
        let s = scan(&st, &[], std::slice::from_ref(&c), &[]);
        let crash = s.crash.clone().unwrap();
        assert_eq!(crash.signature, "title-675b2000-9a3000+0x00613b56");
        let j = build_report(&s, "abc", "4.0.0", "now").unwrap();
        assert!(
            j.contains("\"signature\":\"title-675b2000-9a3000+0x00613b56\""),
            "{j}"
        );
        assert!(j.contains(&format!("\"crash_id\":\"{}\"", crash.crash_id)));
        assert!(j.contains("\"trigger\":\"auto\""));
        assert!(j.contains("\"session\":null"));

        // The player presses Send on the notice: one report, even with reports off.
        let notice = crate::session_health::CrashNotice {
            when_utc: "2026-12-17T12:00:00.000Z".into(),
            client_version: "4.0.0".into(),
            stage: "in_world".into(),
            crash_id: crash.crash_id.clone(),
            signature: crash.signature.clone(),
            kind: crash.kind.clone(),
            crash_log: fs::read_to_string(&c).unwrap(),
            ..Default::default()
        };
        let sent = std::cell::RefCell::new(String::new());
        send_crash_now(&notice, &[], &|j| {
            *sent.borrow_mut() = j.to_owned();
            Ok(())
        })
        .unwrap();
        assert!(sent.borrow().contains("\"dump\":null") || !sent.borrow().contains("\"dump\""));
        // With a small local dump it goes along, base64, still valid JSON-shaped.
        let dump = d.join("crash.dmp");
        fs::write(&dump, b"MDMP1234").unwrap();
        let with_dump = crate::session_health::CrashNotice {
            dump_path: dump.to_string_lossy().into_owned(),
            ..notice.clone()
        };
        send_crash_now(&with_dump, &[], &|j| {
            assert!(
                j.contains(",\"dump\":{\"format\":\"minidump.gz\",\"bytes\":")
                    && j.contains(",\"raw_bytes\":8,\"base64\":\"H4sI"),
                "{j}"
            );
            Ok(())
        })
        .unwrap();
        let j = sent.borrow();
        assert!(j.contains("\"trigger\":\"player\""));
        assert!(j.contains("\"stage\":\"in_world\""));
        assert!(j.contains("title-675b2000-9a3000+0x00613b56"));
        // A hang without a crash report still makes one problem.
        let hang = crate::session_health::CrashNotice {
            when_utc: "2026-12-17T12:00:00.000Z".into(),
            stage: "connected".into(),
            ..Default::default()
        };
        send_crash_now(&hang, &[], &|j| {
            assert!(j.contains("closed unexpectedly while downloading server resources"));
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn run_once_queues_sends_and_respects_consent() {
        let d = tmp("run");
        let app = d.join("app");
        let log = d.join("americasm.log");
        fs::write(
            &log,
            "[2026-12-17T12:00:01.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: boom\n",
        )
        .unwrap();
        // No answer yet: nothing happens.
        let r = run_once(&app, std::slice::from_ref(&log), &[], &|_| Ok(()));
        assert_eq!(r, RunOutcome::default());
        let mut s = BugReportSettings::default();
        s.set_consent(true, "2026-12-17T11:00:00.000Z", 0);
        s.save(&app).unwrap();
        // Send fails: report stays queued.
        let r = run_once(&app, std::slice::from_ref(&log), &[], &|_| {
            Err("offline".into())
        });
        assert_eq!((r.found, r.sent, r.still_queued), (1, 0, 1));
        // Next start sends it; the line isn't reported twice.
        let sent = std::cell::RefCell::new(Vec::new());
        let r = run_once(&app, &[log], &[], &|j| {
            sent.borrow_mut().push(j.to_owned());
            Ok(())
        });
        assert_eq!((r.found, r.sent, r.still_queued), (0, 1, 0));
        assert!(sent.borrow()[0].contains("ERROR: boom"));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn deeper_context_server_hash_and_resources() {
        let d = tmp("deep");
        let log = d.join("americasm.log");
        let mut text = String::new();
        // An old line (10 min before), a connect, resources, then an error.
        text.push_str("[2026-12-17T11:50:00.000Z] [v3.5.0 proto=7] [boot] far away\n");
        text.push_str("[2026-12-17T11:58:30.000Z] [v3.5.0 proto=7] [connect_started] endpoint=play.example.com:30120 nick=Lucas\n");
        text.push_str("[2026-12-17T11:58:40.000Z] [v3.5.0 proto=7] [resource_loaded] resource=shop version=1.2.0\n");
        text.push_str("[2026-12-17T11:59:00.000Z] [v3.5.0 proto=7] [nui_js_error] [shop] {\"kind\":\"error\",\"msg\":\"x is undefined\"}\n");
        fs::write(&log, text).unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            last_log_ts: "2026-12-17T11:00:00.000Z".to_owned(),
            last_crash_mtime: 0,
            last_crash_key: String::new(),
        };
        let s = scan(&st, &[log], &[], &[]);
        assert_eq!(s.problems.len(), 1);
        assert_eq!(s.problems[0].kind, ProblemKind::Nui);
        assert_eq!(
            s.server_hash.as_deref(),
            Some(server_hash("play.example.com:30120").as_str())
        );
        assert_eq!(s.resources, vec!["shop@1.2.0".to_owned()]);
        assert!(!s.context.iter().any(|l| l.contains("far away")));
        assert!(s.context.iter().any(|l| l.contains("connect_started")));
        assert!(!s.context.iter().any(|l| l.contains("Lucas")));
        let json = build_report(&s, "id1", "3.5.0", "now").unwrap();
        assert!(json.contains("\"resources\":[\"shop@1.2.0\"]"));
        assert!(json.contains("\"system\":{\"cpu_threads\""));
        assert!(!json.contains("play.example.com"));
        assert_eq!(ts_ms("1970-01-01T00:00:01.500Z"), Some(1500));
        assert_eq!(
            ts_ms("2026-12-17T00:00:00.000Z").map(|m| m / 86_400_000),
            Some(20_804)
        );
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn utc_ts_matches_log_format() {
        let t = UNIX_EPOCH + Duration::from_millis(1_797_516_000_123);
        let s = utc_ts(t);
        assert!(is_log_ts(&s), "{s}");
        assert_eq!(&s[..4], "2026");
    }

    #[test]
    fn redactor_preserves_safe_vm_rva_and_hash_fields_while_redacting_pii_and_raw_pointers() {
        let own = vec!["PlayerPC".to_owned(), "player".to_owned()];
        let profile_path = ["C:", "Users", "Player", "AppData"].join("\\");
        let line = format!(
            concat!(
                r"[americasm-veh] UNHANDLED process terminating exception=0xc0000005 (ACCESS_VIOLATION) ",
                r"sha=abc12345 rip=0x00007ff603de5770 (title+0x03de5770) rsp=0x000000fe3c1ff840 ",
                r"fault_addr=0x0000000000000018 fault_class=low_offset fault_offset_class=null_page ",
                r"title_base=0x00007ff600000000 title_build=675b2000-9a3000 ",
                r"RAX=0x0000024a8f103c40 RBX=0x000000000000003e R8 =0x000000fe3c1ff840 ",
                r"ret [rsp+0x0040] 0x00007ff6006fa435 (title+0x006fa435) ",
                r"vm_ctx=case=62,script_prog_hash=a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90,rva=0x03de5770 ",
                r"script_prog_hash=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ",
                r"last_native=0x61e3f9c208a4f29d ",
                r"{} token=secret_tok endpoint=203.0.113.42:30120 name=Bob ",
                r"key=7f3a9c2e7f3a9c2e7f3a9c2e7f3a9c2e7f3a",
            ),
            profile_path
        );
        let out = anonymise(&line, &own);
        for safe in [
            "exception=0xc0000005",
            "(title+0x03de5770)",
            "(title+0x006fa435)",
            "fault_addr=0x0000000000000018",
            "fault_class=low_offset",
            "fault_offset_class=null_page",
            "title_build=675b2000-9a3000",
            "RBX=0x000000000000003e",
            "case=62",
            "rva=0x03de5770",
            "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "script_prog_hash=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "last_native=0x61e3f9c208a4f29d",
        ] {
            assert!(out.contains(safe), "missing safe field `{safe}` in: {out}");
        }
        for sensitive in [
            "Player",
            "secret_tok",
            "203.0.113.42",
            "Bob",
            "7f3a9c2e7f3a9c2e7f3a",
            "0x0000024a8f103c40",
            "0x000000fe3c1ff840",
            "0x00007ff603de5770",
            "0x00007ff600000000",
            "0x00007ff6006fa435",
        ] {
            assert!(
                !out.contains(sensitive),
                "leaked sensitive/raw-ptr `{sensitive}` in: {out}"
            );
        }
    }

    #[test]
    fn redactor_blocks_allowlist_value_spoofing_and_unpadded_x64_pointers() {
        let own = vec!["PlayerPC".to_owned(), "player".to_owned()];
        let line = concat!(
            "previous=0x7ff612345678 ",
            "(0x00007ff603de5770) ",
            "0xfffff80012345678 ",
            "case=alice@example.com ",
            "offset=0x0000024a8f103c40 ",
            "native:76561198012345678 ",
            "vm_ctx: session_id=s1a2b-1934f-1 script_prog_hash=0x5b5eeffe script_tid=19 vm_active=1 ",
            "last_script_prog=0x5b5eeffe exception_rva=0x03de5770 fault_class=null-page fault_offset=0x003e ",
            "reg_classes: RAX=null-page(0x003e) RCX=title+0x03de2550 RDX=non-canonical RSI=low-offset(0x00020010) RDI=stack(+0x0048)"
        );
        let out = anonymise(line, &own);
        for leaked in [
            "0x7ff612345678",
            "0x00007ff603de5770",
            "0xfffff80012345678",
            "alice@example.com",
            "0x0000024a8f103c40",
            "76561198012345678",
        ] {
            assert!(!out.contains(leaked), "leaked `{leaked}` in: {out}");
        }
        for safe in [
            "session_id=s1a2b-1934f-1",
            "script_prog_hash=0x5b5eeffe",
            "script_tid=19",
            "vm_active=1",
            "last_script_prog=0x5b5eeffe",
            "exception_rva=0x03de5770",
            "fault_class=null-page",
            "fault_offset=0x003e",
            "RAX=null-page(0x003e)",
            "RCX=title+0x03de2550",
            "RDX=non-canonical",
            "RSI=low-offset(0x00020010)",
            "RDI=stack(+0x0048)",
        ] {
            assert!(out.contains(safe), "missing safe field `{safe}` in: {out}");
        }
    }

    #[test]
    fn world_ready_session_preserves_header_milestones_and_terminating_tail() {
        let d = tmp("s311-tail");
        let log = d.join("americasm.log");
        let tail = d.join("americasm.tail.log");

        let mut head_text = String::new();
        head_text.push_str("[2026-12-18T10:00:00.000Z] [v4.0.0 proto=3] [session_start] version=v4.0.0 sha=abc profile=release protocol=3\n");
        head_text.push_str("[2026-12-18T10:00:01.000Z] [v4.0.0 proto=3] [boot_notice] Last session ended unexpectedly while loading the world. Report: asi-crash.log\n");
        for i in 0..450 {
            head_text.push_str(&format!(
                "[2026-12-18T10:00:05.{:03}Z] [v4.0.0 proto=3] [boot] startup noise {i}\n",
                i % 1000
            ));
        }
        fs::write(&log, head_text).unwrap();

        let mut tail_text = String::new();
        tail_text.push_str("[2026-12-18T10:01:00.000Z] [v4.0.0 proto=3] [connect_started] endpoint=127.0.0.1:30210 nick=Tester\n");
        tail_text.push_str("[2026-12-18T10:01:10.000Z] [v4.0.0 proto=3] [join_step] LoadingWorld total=5 syncing=0 downloaded=5\n");
        tail_text.push_str("[2026-12-18T10:01:20.000Z] [v4.0.0 proto=3] [world_ready] local_ped_active=true\n");
        for i in 0..900 {
            let mins = 2 + (i / 60);
            let secs = i % 60;
            tail_text.push_str(&format!(
                "[2026-12-18T10:{mins:02}:{secs:02}.000Z] [v4.0.0 proto=3] [sync] gameplay tick {i}\n"
            ));
        }
        tail_text.push_str("[2026-12-18T10:20:00.000Z] [v4.0.0 proto=3] [health_30s] final world sample\n");
        tail_text.push_str("[2026-12-18T10:20:05.000Z] [v4.0.0 proto=3] [disconnect] reason=unexpected_process_exit\n");
        fs::write(&tail, tail_text).unwrap();

        let s = scan(&BugReportSettings::default(), std::slice::from_ref(&log), &[], &[]);
        assert!(s.context.len() <= MAX_CONTEXT_LINES);
        let joined = s.context.join("\n");
        assert!(joined.contains("[session_start]"), "missing session_start");
        assert!(joined.contains("LoadingWorld"), "missing LoadingWorld");
        assert!(joined.contains("world_ready"), "missing world_ready");
        assert!(joined.contains("final world sample"), "missing final world sample");
        assert!(
            joined.contains("unexpected_process_exit"),
            "missing terminating tail"
        );

        let notice = crate::session_health::CrashNotice {
            when_utc: "2026-12-18T10:00:00.000Z".into(),
            stage: "in_world".into(),
            ..Default::default()
        };
        send_crash_now(&notice, &[log], &|j| {
            assert!(j.contains("[session_start]"), "manual missing session_start");
            assert!(j.contains("LoadingWorld"), "manual missing LoadingWorld");
            assert!(j.contains("world_ready"), "manual missing world_ready");
            assert!(
                j.contains("unexpected_process_exit"),
                "manual missing terminating tail"
            );
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn key_rejection_retry_and_exit_reason_preserved_across_long_session() {
        let d = tmp("s297-299");
        let log = d.join("americasm.log");
        let tail = d.join("americasm.tail.log");

        let mut head = String::new();
        head.push_str("[2026-12-18T11:00:00.000Z] [v4.0.0 proto=3] [session_start] version=v4.0.0 sha=abc profile=release protocol=3\n");
        head.push_str("[2026-12-18T11:00:02.000Z] [v4.0.0 proto=3] [connect_started] endpoint=127.0.0.1:30210 nick=Tester\n");
        head.push_str("[2026-12-18T11:00:03.000Z] [v4.0.0 proto=3] [connect_error] endpoint=127.0.0.1:30210 err=pinned server key rejected\n");
        head.push_str("[2026-12-18T11:00:05.000Z] [v4.0.0 proto=3] [connect_started] endpoint=127.0.0.1:30210 nick=Tester retry=1\n");
        head.push_str("[2026-12-18T11:00:08.000Z] [v4.0.0 proto=3] [join_step] LoadingWorld total=3 syncing=0 downloaded=3\n");
        fs::write(&log, head).unwrap();

        let mut tail_text = String::new();
        for i in 0..900 {
            let mins = 1 + (i / 60);
            let secs = i % 60;
            tail_text.push_str(&format!(
                "[2026-12-18T11:{mins:02}:{secs:02}.000Z] [v4.0.0 proto=3] [stream] loading chunk {i}\n"
            ));
        }
        tail_text.push_str("[2026-12-18T11:18:00.000Z] [v4.0.0 proto=3] [disconnect] reason=world_load_abort\n");
        fs::write(&tail, tail_text).unwrap();

        let notice = crate::session_health::CrashNotice {
            when_utc: "2026-12-18T11:00:00.000Z".into(),
            stage: "resources_done".into(),
            ..Default::default()
        };
        send_crash_now(&notice, &[log], &|j| {
            assert!(j.contains("[session_start]"), "missing session_start");
            assert!(j.contains("pinned server key rejected"), "missing key rejection");
            assert!(j.contains("retry=1"), "missing retry connect");
            assert!(j.contains("LoadingWorld"), "missing LoadingWorld");
            assert!(j.contains("world_load_abort"), "missing exit reason");
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn nine_prior_notices_do_not_resubmit_or_cross_contaminate_sessions() {
        let d = tmp("s295-dedup");
        let app = d.join("app");
        let logs = d.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let log = logs.join("americasm.log");
        let prev = logs.join("americasm.prev.log");
        let prev_tail = logs.join("americasm.prev.tail.log");

        // 1. Multi-session isolation: #299 session and #311 session in rotated + current logs
        //    plus a new session starting with a boot_notice.
        fs::write(
            &prev,
            concat!(
                "[2026-12-18T12:00:00.000Z] [v4.0.0 proto=3] [session_start] version=v4.0.0 sha=s299\n",
                "[2026-12-18T12:00:02.000Z] [v4.0.0 proto=3] [connect_error] endpoint=127.0.0.1:30210 err=key rejected 299\n",
                "[2026-12-18T12:00:05.000Z] [v4.0.0 proto=3] [join_step] LoadingWorld total=1\n",
            ),
        )
        .unwrap();
        fs::write(
            &prev_tail,
            "[2026-12-18T12:01:00.000Z] [v4.0.0 proto=3] [disconnect] reason=exit_299\n",
        )
        .unwrap();
        fs::write(
            &log,
            concat!(
                "[2026-12-18T12:05:00.000Z] [v4.0.0 proto=3] [session_start] version=v4.0.0 sha=s311\n",
                "[2026-12-18T12:05:01.000Z] [v4.0.0 proto=3] [boot_notice] Last session ended unexpectedly while loading the world. Report: asi-crash.log\n",
                "[2026-12-18T12:05:20.000Z] [v4.0.0 proto=3] [world_ready] ok_311\n",
                "[2026-12-18T12:10:00.000Z] [v4.0.0 proto=3] [disconnect] reason=exit_311\n",
                "[2026-12-18T12:12:00.000Z] [v4.0.0 proto=3] [session_start] version=v4.0.0 sha=s_next\n",
                "[2026-12-18T12:12:01.000Z] [v4.0.0 proto=3] [boot_notice] Last session ended unexpectedly while playing. Report: asi-crash.log\n",
            ),
        )
        .unwrap();

        // Manual send for #299 must isolate #299 and NEVER pull lines from #311 or s_next.
        let n299 = crate::session_health::CrashNotice {
            when_utc: "2026-12-18T12:00:00.000Z".into(),
            stage: "resources_done".into(),
            ..Default::default()
        };
        send_crash_now(&n299, std::slice::from_ref(&log), &|j| {
            assert!(j.contains("exit_299"), "missing #299 tail: {j}");
            assert!(!j.contains("ok_311"), "leaked #311 into #299: {j}");
            assert!(!j.contains("exit_311"), "leaked #311 exit into #299: {j}");
            Ok(())
        })
        .unwrap();

        // 2. Repeated 9 previous-session notices with no new session activity must NOT submit 9 times.
        let mut settings = BugReportSettings::default();
        settings.set_consent(true, "2026-12-18T11:59:00.000Z", 0);
        settings.save(&app).unwrap();

        let reports = std::cell::RefCell::new(Vec::<String>::new());
        // First run recovers actual terminating sessions (#299 and #311) without cross-contamination.
        let r1 = run_once(&app, std::slice::from_ref(&log), &[], &|j| {
            reports.borrow_mut().push(j.to_owned());
            Ok(())
        });
        assert!(r1.sent >= 1);
        for j in reports.borrow().iter() {
            if j.contains("exit_299") {
                assert!(!j.contains("exit_311"), "cross-contaminated 299 and 311: {j}");
            }
            if j.contains("exit_311") {
                assert!(!j.contains("exit_299"), "cross-contaminated 311 and 299: {j}");
            }
        }

        // Now simulate 9 subsequent restarts that only emit the exact same boot_notice.
        reports.borrow_mut().clear();
        for i in 1..=9 {
            let sec = 10 + i;
            fs::write(
                &log,
                format!(
                    "[2026-12-18T13:00:{sec:02}.000Z] [v4.0.0 proto=3] [session_start] version=v4.0.0 sha=s_retry_{i}\n\
                     [2026-12-18T13:00:{sec:02}.500Z] [v4.0.0 proto=3] [boot_notice] Last session ended unexpectedly while playing. Report: asi-crash.log\n"
                ),
            )
            .unwrap();
            let _ = run_once(&app, std::slice::from_ref(&log), &[], &|j| {
                reports.borrow_mut().push(j.to_owned());
                Ok(())
            });
        }
        assert!(
            reports.borrow().len() <= 1,
            "identical prior boot_notice was re-submitted {} times!",
            reports.borrow().len()
        );
        let _ = fs::remove_dir_all(d);
    }
}

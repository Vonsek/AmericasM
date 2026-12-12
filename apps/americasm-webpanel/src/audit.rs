//! Read-only `admin_audit.jsonl` viewer + in-memory web panel action receipt buffer.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::http::{escape_json_str, parse_json_str, parse_json_u64};

/// Maximum bytes tailed from the end of `admin_audit.jsonl` per request (256 KiB).
const MAX_AUDIT_TAIL_BYTES: u64 = 256 * 1024;

/// Maximum in-memory panel receipts retained.
const MAX_PANEL_RECEIPTS: usize = 128;

/// Strictly redacts bearer tokens, session cookies, passwords, and secret keys from logs/audit,
/// including JSON-quoted keys (`"admin_token":"..."`) and JSON-escaped values (`token=\"...\"`).
pub fn redact_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    const PREFIX_BEARER: &str = "bearer ";
    const SENSITIVE_KEY_NAMES: &[&str] = &[
        "admin_api_token",
        "admin_token",
        "rcon_password",
        "authorization",
        "cta_session",
        "api_key",
        "password",
        "secret",
        "token",
    ];
    while i < bytes.len() {
        let rest = &input[i..];
        if rest.len() >= PREFIX_BEARER.len()
            && rest.is_char_boundary(PREFIX_BEARER.len())
            && rest[..PREFIX_BEARER.len()].eq_ignore_ascii_case(PREFIX_BEARER)
        {
            out.push_str(&rest[..PREFIX_BEARER.len()]);
            i += PREFIX_BEARER.len();
            i = redact_value_slice(bytes, i, &mut out);
            continue;
        }

        let mut matched_key: Option<usize> = None;
        for &key in SENSITIVE_KEY_NAMES {
            if rest.len() >= key.len()
                && rest.is_char_boundary(key.len())
                && rest[..key.len()].eq_ignore_ascii_case(key)
            {
                let mut probe = i + key.len();
                // Allow optional JSON closing quote (`\"`, `"`, `'`) after key name.
                if probe + 1 < bytes.len() && bytes[probe] == b'\\' && bytes[probe + 1] == b'"' {
                    probe += 2;
                } else if probe < bytes.len() && matches!(bytes[probe], b'"' | b'\'') {
                    probe += 1;
                }
                // Allow optional horizontal whitespace before `=` or `:`.
                while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
                    probe += 1;
                }
                if probe < bytes.len() && matches!(bytes[probe], b'=' | b':') {
                    matched_key = Some(probe + 1);
                    break;
                }
            }
        }
        if let Some(after_sep) = matched_key {
            out.push_str(&input[i..after_sep]);
            i = after_sep;
            // Preserve `"Authorization: <Scheme> "` prefix cleanly before redacting credentials.
            let ws_start = i;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            out.push_str(&input[ws_start..i]);
            let after_ws = &input[i..];
            for scheme in ["bearer ", "basic ", "digest ", "token ", "apikey "] {
                if after_ws.len() >= scheme.len()
                    && after_ws.is_char_boundary(scheme.len())
                    && after_ws[..scheme.len()].eq_ignore_ascii_case(scheme)
                {
                    out.push_str(&after_ws[..scheme.len()]);
                    i += scheme.len();
                    break;
                }
            }
            i = redact_value_slice(bytes, i, &mut out);
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_value_slice(bytes: &[u8], mut i: usize, out: &mut String) -> usize {
    // Skip optional spaces and opening quotes (including JSON-escaped `\"`) without corrupting JSON.
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
            out.push_str("\\\"");
            i += 2;
        } else if matches!(bytes[i], b' ' | b'\t' | b'"' | b'\'') {
            out.push(bytes[i] as char);
            i += 1;
        } else {
            break;
        }
    }
    let start = i;
    while i < bytes.len() {
        // Stop before JSON-escaped closing quote `\"` so JSON structure stays intact.
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
            break;
        }
        if matches!(
            bytes[i],
            b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'"' | b'\'' | b')' | b'}' | b'&'
        ) {
            break;
        }
        i += 1;
    }
    if i > start {
        out.push_str("[REDACTED]");
    }
    i
}

/// Single parsed admin audit receipt matching `americasm-server`'s `AdminAuditEntry` schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditReceipt {
    pub unix_secs: u64,
    pub actor: String,
    pub role: String,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub source: String,
}

impl AuditReceipt {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"unix_secs":{},"actor":"{}","role":"{}","action":"{}","target":"{}","detail":"{}","source":"{}"}}"#,
            self.unix_secs,
            escape_json_str(&self.actor),
            escape_json_str(&self.role),
            escape_json_str(&self.action),
            escape_json_str(&redact_secrets(&self.target)),
            escape_json_str(&redact_secrets(&self.detail)),
            escape_json_str(&self.source),
        )
    }

    pub fn from_jsonl_line(line: &str, source: &str) -> Option<Self> {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
            return None;
        }
        let unix_secs = parse_json_u64(trimmed, "unix_secs").unwrap_or(0);
        let actor = parse_json_str(trimmed, "actor")?;
        let role = parse_json_str(trimmed, "role").unwrap_or_else(|| "admin".to_owned());
        let action = parse_json_str(trimmed, "action")?;
        let target = parse_json_str(trimmed, "target").unwrap_or_default();
        let detail = parse_json_str(trimmed, "detail").unwrap_or_default();
        Some(Self {
            unix_secs,
            actor,
            role,
            action,
            target: redact_secrets(&target),
            detail: redact_secrets(&detail),
            source: source.to_owned(),
        })
    }
}

/// Stores in-panel receipts and reads `admin_audit.jsonl` without contending on writes.
#[derive(Default)]
pub struct AuditBuffer {
    panel_receipts: VecDeque<AuditReceipt>,
    sequence: u64,
}

impl AuditBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, action: &str, target: &str, detail: &str) {
        self.record_as("americasm-webpanel", "superadmin", action, target, detail);
    }

    pub fn record_as(&mut self, actor: &str, role: &str, action: &str, target: &str, detail: &str) {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        while self.panel_receipts.len() >= MAX_PANEL_RECEIPTS {
            self.panel_receipts.pop_front();
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.panel_receipts.push_back(AuditReceipt {
            unix_secs,
            actor: actor.to_owned(),
            role: role.to_owned(),
            action: action.to_owned(),
            target: redact_secrets(target),
            detail: redact_secrets(detail),
            source: "webpanel".to_owned(),
        });
    }

    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The panel dispatches one request at a time. Bind all receipts made by this
    /// request to the authenticated actor, including those from legacy handlers.
    pub(crate) fn finish_request(&mut self, before: u64, actor: &str, role: &str, response: &[u8]) {
        let count = self.sequence.wrapping_sub(before).min(MAX_PANEL_RECEIPTS as u64) as usize;
        let status = response
            .split(|&b| b == b' ')
            .nth(1)
            .and_then(|code| std::str::from_utf8(code).ok());
        for receipt in self.panel_receipts.iter_mut().rev().take(count) {
            actor.clone_into(&mut receipt.actor);
            role.clone_into(&mut receipt.role);
            if let Some(code) = status {
                receipt.detail.push_str(&format!(" (HTTP {code})"));
            }
        }
    }

    /// Collects up to `limit` newest audit receipts from `audit_file` (if readable) plus panel memory,
    /// optionally filtered by substring `query`, `action`, and `actor`.
    pub fn collect_filtered(
        &self,
        audit_file: Option<&Path>,
        upstream: Option<&str>,
        limit: usize,
        query: Option<&str>,
        action: Option<&str>,
        actor: Option<&str>,
    ) -> Vec<AuditReceipt> {
        let mut all = match upstream.and_then(parse_server_receipts) {
            Some(mut entries) => {
                let mut local = self
                    .panel_receipts
                    .iter()
                    .rev()
                    .cloned()
                    .collect::<Vec<_>>();
                entries.reverse();
                local.extend(entries);
                local.sort_by_key(|r| std::cmp::Reverse(r.unix_secs));
                local
            }
            None => self.collect_recent(audit_file, limit.saturating_mul(2).max(100)),
        };
        let q_lc = query.map(|s| s.to_ascii_lowercase());
        let act_lc = action.map(|s| s.to_ascii_lowercase());
        let actor_lc = actor.map(|s| s.to_ascii_lowercase());
        all.retain(|r| {
            if let Some(ref a) = act_lc
                && a != "all"
                && !r.action.eq_ignore_ascii_case(a)
            {
                return false;
            }
            if let Some(ref ac) = actor_lc
                && !r.actor.to_ascii_lowercase().contains(ac)
            {
                return false;
            }
            if let Some(ref q) = q_lc {
                return r.actor.to_ascii_lowercase().contains(q)
                    || r.role.to_ascii_lowercase().contains(q)
                    || r.action.to_ascii_lowercase().contains(q)
                    || r.target.to_ascii_lowercase().contains(q)
                    || r.detail.to_ascii_lowercase().contains(q);
            }
            true
        });
        if all.len() > limit {
            all.truncate(limit);
        }
        all
    }

    /// Collects up to `limit` newest audit receipts from `audit_file` (if readable) plus panel memory.
    pub fn collect_recent(&self, audit_file: Option<&Path>, limit: usize) -> Vec<AuditReceipt> {
        let mut all = Vec::new();
        if let Some(path) = audit_file
            && let Ok(file_entries) = read_jsonl_tail(path, limit)
        {
            all.extend(file_entries);
        }
        all.extend(self.panel_receipts.iter().cloned());
        all.sort_by_key(|a| std::cmp::Reverse(a.unix_secs));
        if all.len() > limit {
            all.truncate(limit);
        }
        all
    }
}

/// The server returns a flat array of the same records it writes to JSONL.
fn parse_server_receipts(body: &str) -> Option<Vec<AuditReceipt>> {
    let mut rest = body.trim().strip_prefix('[')?.strip_suffix(']')?.trim();
    let mut rows = Vec::new();
    while !rest.is_empty() {
        let mut quoted = false;
        let mut escape = false;
        let end = rest.bytes().position(|b| {
            if escape {
                escape = false;
            } else if b == b'\\' && quoted {
                escape = true;
            } else if b == b'"' {
                quoted = !quoted;
            } else if b == b'}' && !quoted {
                return true;
            }
            false
        })?;
        let mut row = AuditReceipt::from_jsonl_line(&rest[..=end], "server")?;
        if row.action == "console" {
            row.detail = "console command".to_owned();
        }
        rows.push(row);
        rest = rest[end + 1..].trim_start();
        if !rest.is_empty() {
            rest = rest.strip_prefix(',')?.trim_start();
        }
    }
    Some(rows)
}

/// Encodes audit receipts as a JSON array.
pub fn encode_audit_json(receipts: &[AuditReceipt]) -> String {
    let mut out = String::from("[");
    for (idx, r) in receipts.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&r.to_json());
    }
    out.push(']');
    out
}

/// Safely reads up to `MAX_AUDIT_TAIL_BYTES` from the end of `path` and parses valid JSONL entries
/// using a bounded `.take(...)` reader (eliminating metadata/read TOCTOU and symlink traversal, `SEC-26`).
pub fn read_jsonl_tail(path: &Path, limit: usize) -> std::io::Result<Vec<AuditReceipt>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to read audit log from symlink",
        ));
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let skip_first_partial = if len > MAX_AUDIT_TAIL_BYTES {
        file.seek(SeekFrom::End(-(MAX_AUDIT_TAIL_BYTES as i64)))?;
        true
    } else {
        false
    };
    // Bounded read prevents unbounded allocation even if the audit file grows concurrently!
    let mut raw_bytes = Vec::new();
    file.take(MAX_AUDIT_TAIL_BYTES + 1)
        .read_to_end(&mut raw_bytes)?;

    let slice: &[u8] = if skip_first_partial {
        match raw_bytes.iter().position(|&b| b == b'\n') {
            Some(pos) => &raw_bytes[pos + 1..],
            None => return Ok(Vec::new()),
        }
    } else {
        &raw_bytes
    };
    let raw = String::from_utf8_lossy(slice);

    let mut entries = Vec::new();
    for line in raw.lines().rev() {
        if let Some(entry) = AuditReceipt::from_jsonl_line(line, "admin_audit.jsonl") {
            entries.push(entry);
            if entries.len() >= limit {
                break;
            }
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_request_owns_legacy_action_receipts() {
        let mut audit = AuditBuffer::new();
        audit.record_as("sam", "moderator", "warn", "#1", "previous request");
        let before = audit.sequence();
        audit.record("stage_starter", "rp_starter", "next server start");
        audit.finish_request(before, "casey", "admin", b"HTTP/1.1 409 Conflict\r\n");
        let receipt = audit.panel_receipts.back().unwrap();
        assert_eq!(receipt.actor, "casey");
        assert_eq!(receipt.role, "admin");
        assert!(receipt.detail.ends_with("(HTTP 409)"));
        assert_eq!(audit.panel_receipts.front().unwrap().actor, "sam");
    }

    #[test]
    fn parses_americasm_server_audit_jsonl_lines() {
        let line = r##"{"unix_secs":1700000042,"actor":"admin_http","action":"kick","target":"#2","detail":"AFK"}"##;
        let rec = AuditReceipt::from_jsonl_line(line, "admin_audit.jsonl").expect("valid jsonl");
        assert_eq!(rec.unix_secs, 1_700_000_042);
        assert_eq!(rec.actor, "admin_http");
        assert_eq!(rec.action, "kick");
        assert_eq!(rec.target, "#2");
        assert_eq!(rec.detail, "AFK");
    }

    #[test]
    fn read_jsonl_tail_handles_multibyte_utf8_at_tail_boundary() {
        let tmp =
            std::env::temp_dir().join(format!("cta_audit_utf8_tail_{}.jsonl", std::process::id()));
        let mut buf = String::new();
        // Repeat multi-byte UTF-8 characters so total size exceeds 256 KiB and End(-256 KiB)
        // lands inside a multi-byte sequence on a line with Unicode text.
        let filler = "éèê€🚀";
        let mut seq = 1u64;
        while buf.len() <= (MAX_AUDIT_TAIL_BYTES as usize) + 4096 {
            buf.push_str(&format!(
                r#"{{"unix_secs":{seq},"actor":"admin_http","action":"announce","target":"all","detail":"{filler} msg {seq}"}}"#
            ));
            buf.push('\n');
            seq += 1;
        }
        std::fs::write(&tmp, buf.as_bytes()).expect("write large utf8 jsonl");

        let entries = read_jsonl_tail(&tmp, 5).expect("tail read must not fail on mid-utf8 seek");
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].unix_secs, seq - 1);
        assert!(entries[0].detail.contains("éèê€🚀"));

        let _ = std::fs::remove_file(&tmp);
    }
}

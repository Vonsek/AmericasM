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

/// Single parsed admin audit receipt matching `americasm-server`'s `AdminAuditEntry` schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditReceipt {
    pub unix_secs: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub source: String,
}

impl AuditReceipt {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"unix_secs":{},"actor":"{}","action":"{}","target":"{}","detail":"{}","source":"{}"}}"#,
            self.unix_secs,
            escape_json_str(&self.actor),
            escape_json_str(&self.action),
            escape_json_str(&self.target),
            escape_json_str(&self.detail),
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
        let action = parse_json_str(trimmed, "action")?;
        let target = parse_json_str(trimmed, "target").unwrap_or_default();
        let detail = parse_json_str(trimmed, "detail").unwrap_or_default();
        Some(Self {
            unix_secs,
            actor,
            action,
            target,
            detail,
            source: source.to_owned(),
        })
    }
}

/// Stores in-panel receipts and reads `admin_audit.jsonl` without contending on writes.
#[derive(Default)]
pub struct AuditBuffer {
    panel_receipts: VecDeque<AuditReceipt>,
}

impl AuditBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, action: &str, target: &str, detail: &str) {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        while self.panel_receipts.len() >= MAX_PANEL_RECEIPTS {
            self.panel_receipts.pop_front();
        }
        self.panel_receipts.push_back(AuditReceipt {
            unix_secs,
            actor: "americasm-webpanel".to_owned(),
            action: action.to_owned(),
            target: target.to_owned(),
            detail: detail.to_owned(),
            source: "webpanel".to_owned(),
        });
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
        let tmp = std::env::temp_dir().join(format!(
            "cta_audit_utf8_tail_{}.jsonl",
            std::process::id()
        ));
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

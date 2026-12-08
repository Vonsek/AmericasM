//! Append-only admin audit receipt log (`admin_audit.jsonl`) recording every privileged
//! admin command, RCON action, and Admin REST API mutation.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::bans::BanList;

/// Maximum in-memory recent audit entries retained for inspection/tests.
const MAX_RECENT_AUDIT: usize = 256;

/// Single immutable admin audit receipt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminAuditEntry {
    pub unix_secs: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
}

impl AdminAuditEntry {
    pub fn to_json_line(&self) -> String {
        format!(
            r#"{{"unix_secs":{},"actor":"{}","action":"{}","target":"{}","detail":"{}"}}"#,
            self.unix_secs,
            escape_json(&self.actor),
            escape_json(&self.action),
            escape_json(&self.target),
            escape_json(&self.detail),
        )
    }
}

/// Append-only JSONL admin audit logger.
pub struct AdminAuditLog {
    path: Option<PathBuf>,
    recent: VecDeque<AdminAuditEntry>,
}

impl Default for AdminAuditLog {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AdminAuditLog {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            recent: VecDeque::with_capacity(64),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn recent(&self) -> &VecDeque<AdminAuditEntry> {
        &self.recent
    }

    /// Formats the most recent `limit` audit entries (clamped to `1..=MAX_RECENT_AUDIT`)
    /// as a compact JSON array without performing blocking disk I/O.
    pub fn tail_json(&self, limit: usize) -> String {
        let cap = limit.clamp(1, MAX_RECENT_AUDIT);
        let skip = self.recent.len().saturating_sub(cap);
        let mut out = String::from("[");
        for (i, entry) in self.recent.iter().skip(skip).enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&entry.to_json_line());
        }
        out.push(']');
        out
    }

    /// Appends one JSONL audit receipt to `admin_audit.jsonl` (if configured) and retains in memory.
    pub fn record(
        &mut self,
        actor: impl Into<String>,
        action: impl Into<String>,
        target: impl Into<String>,
        detail: impl Into<String>,
    ) {
        let entry = AdminAuditEntry {
            unix_secs: BanList::now_unix_secs(),
            actor: actor.into(),
            action: action.into(),
            target: target.into(),
            detail: detail.into(),
        };
        let line = entry.to_json_line();
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
        while self.recent.len() >= MAX_RECENT_AUDIT {
            self.recent.pop_front();
        }
        self.recent.push_back(entry);
    }
}

fn escape_json(s: &str) -> String {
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

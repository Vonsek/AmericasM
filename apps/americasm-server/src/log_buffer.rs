//! Bounded thread-safe live server log ring buffer (`LogRingBuffer`) & `tracing_subscriber::Layer`.
//!
//! Feeds `GET /v1/logs?since=<seq>&limit=<n>` with non-blocking cursor-based log tailing
//! (zero long-lived SSE sockets against `MAX_PENDING_ADMIN_CONNS`).

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// Maximum log entries retained in memory inside [`LogRingBuffer`].
pub const MAX_LOG_RING_ENTRIES: usize = 1024;

/// Maximum UTF-8 byte length stored per log line message.
const MAX_LOG_MESSAGE_BYTES: usize = 512;

/// Single timestamped, monotonically sequenced server log entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogEntry {
    pub seq: u64,
    pub unix_secs: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

#[derive(Default)]
struct RingInner {
    next_seq: u64,
    entries: VecDeque<LogEntry>,
}

/// Thread-safe bounded ring buffer capturing live server & script log entries.
#[derive(Default)]
pub struct LogRingBuffer {
    inner: Mutex<RingInner>,
}

impl LogRingBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a log line into the bounded ring buffer and returns its monotonic `seq` (>= 1).
    pub fn push(&self, level: &str, target: &str, message: impl AsRef<str>) -> u64 {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let msg = truncate_utf8(message.as_ref().trim(), MAX_LOG_MESSAGE_BYTES).to_owned();
        if msg.is_empty() {
            return self.latest_seq();
        }
        let lvl = truncate_utf8(level.trim(), 16).to_ascii_uppercase();
        let tgt = truncate_utf8(target.trim(), 64).to_owned();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_seq = guard.next_seq.saturating_add(1).max(1);
        let seq = guard.next_seq;
        if guard.entries.len() >= MAX_LOG_RING_ENTRIES {
            guard.entries.pop_front();
        }
        guard.entries.push_back(LogEntry {
            seq,
            unix_secs: now_secs,
            level: if lvl.is_empty() {
                "INFO".to_owned()
            } else {
                lvl
            },
            target: if tgt.is_empty() {
                "server".to_owned()
            } else {
                tgt
            },
            message: msg,
        });
        seq
    }

    /// Returns the most recent monotonic sequence number recorded (`0` if empty).
    pub fn latest_seq(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    /// Returns `(latest_seq, entries)` for all entries with `entry.seq > since`, capped at `limit`.
    /// When `since == 0`, returns the most recent `limit` entries in chronological order.
    pub fn tail_since(&self, since: u64, limit: usize) -> (u64, Vec<LogEntry>) {
        let (latest, entries, _) = self.page(since, 0, limit, "", "");
        (latest, entries)
    }

    /// Filtered page `(latest_seq, entries, has_more)`. `before > 0` returns the newest `limit`
    /// entries older than that seq (for "load older"); otherwise as [`Self::tail_since`].
    /// `level` matches exactly (case-insensitive) and `target` as a case-insensitive substring;
    /// empty means any. `has_more` is true when matching entries older than the page remain.
    pub fn page(
        &self,
        since: u64,
        before: u64,
        limit: usize,
        level: &str,
        target: &str,
    ) -> (u64, Vec<LogEntry>, bool) {
        let cap = limit.clamp(1, MAX_LOG_RING_ENTRIES);
        let target = target.to_ascii_lowercase();
        let ok = |e: &&LogEntry| {
            (level.is_empty() || e.level.eq_ignore_ascii_case(level))
                && (target.is_empty() || e.target.to_ascii_lowercase().contains(&target))
        };
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut latest = guard.next_seq;
        let entries: Vec<LogEntry> = if since == 0 || before > 0 {
            let upper = if before > 0 { before } else { u64::MAX };
            let mut v: Vec<LogEntry> = guard
                .entries
                .iter()
                .rev()
                .filter(|e| e.seq < upper)
                .filter(ok)
                .take(cap)
                .cloned()
                .collect();
            v.reverse();
            v
        } else {
            let page: Vec<LogEntry> = guard
                .entries
                .iter()
                .filter(|e| e.seq > since)
                .filter(ok)
                .take(cap)
                .cloned()
                .collect();
            // Page cut short: hand back the last returned seq as the cursor, so a client that
            // continues from `latest_seq` never skips the entries after this page.
            if let Some(last) = page.last()
                && page.len() == cap
                && last.seq < latest
            {
                latest = last.seq;
            }
            page
        };
        let has_more = entries.first().is_some_and(|f| {
            guard
                .entries
                .iter()
                .filter(|e| e.seq < f.seq)
                .any(|e| ok(&e))
        });
        (latest, entries, has_more)
    }

    /// Serializes a filtered page into a compact JSON response for `GET /v1/logs`.
    pub fn to_json_page(
        &self,
        since: u64,
        before: u64,
        limit: usize,
        level: &str,
        target: &str,
    ) -> String {
        let (latest_seq, entries, has_more) = self.page(since, before, limit, level, target);
        let mut out = format!(r#"{{"latest_seq":{latest_seq},"has_more":{has_more},"entries":["#);
        for (i, e) in entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"seq":{},"unix_secs":{},"level":"{}","target":"{}","message":"{}"}}"#,
                e.seq,
                e.unix_secs,
                escape_json(&e.level),
                escape_json(&e.target),
                escape_json(&e.message),
            ));
        }
        out.push_str("]}");
        out
    }

    /// Serializes `(latest_seq, entries)` into a compact JSON response for `GET /v1/logs`.
    pub fn to_json_since(&self, since: u64, limit: usize) -> String {
        self.to_json_page(since, 0, limit, "", "")
    }
}

/// Returns the process-global [`LogRingBuffer`] shared between `main.rs`'s tracing layer and `Server`.
pub fn global_log_buffer() -> Arc<LogRingBuffer> {
    static GLOBAL: OnceLock<Arc<LogRingBuffer>> = OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(LogRingBuffer::new())))
}

/// `tracing_subscriber::Layer` forwarding structured server logs into a [`LogRingBuffer`].
pub struct LogRingLayer {
    buffer: Arc<LogRingBuffer>,
}

impl LogRingLayer {
    pub fn new(buffer: Arc<LogRingBuffer>) -> Self {
        Self { buffer }
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    extras: Vec<String>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.extras.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.extras.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S: Subscriber> Layer<S> for LogRingLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let text = if visitor.message.is_empty() {
            visitor.extras.join(" ")
        } else if visitor.extras.is_empty() {
            visitor.message
        } else {
            format!("{} ({})", visitor.message, visitor.extras.join(", "))
        };
        if !text.is_empty() {
            let meta = event.metadata();
            self.buffer.push(meta.level().as_str(), meta.target(), text);
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_caps_at_1024_and_tails_by_cursor() {
        let ring = LogRingBuffer::new();
        for i in 1..=(MAX_LOG_RING_ENTRIES as u64 + 25) {
            let seq = ring.push("INFO", "server", format!("line {i}"));
            assert_eq!(seq, i);
        }
        let (latest, all) = ring.tail_since(0, 2000);
        assert_eq!(latest, MAX_LOG_RING_ENTRIES as u64 + 25);
        assert_eq!(all.len(), MAX_LOG_RING_ENTRIES);
        assert_eq!(all.first().unwrap().seq, 26);

        let (latest2, delta) = ring.tail_since(latest - 3, 50);
        assert_eq!(latest2, latest);
        assert_eq!(delta.len(), 3);
        assert_eq!(delta[0].seq, latest - 2);
        // A page smaller than the backlog: the cursor stops at its last entry, nothing skipped.
        let (cursor, page) = ring.tail_since(latest - 10, 4);
        assert_eq!(page.len(), 4);
        assert_eq!(cursor, latest - 6);
        let (cursor2, rest) = ring.tail_since(cursor, 50);
        assert_eq!(rest.len(), 6);
        assert_eq!(cursor2, latest);
        assert!(
            ring.to_json_since(latest - 1, 10)
                .contains("\"latest_seq\":")
        );
    }

    #[test]
    fn older_pages_and_filters() {
        let ring = LogRingBuffer::new();
        for i in 1..=10u32 {
            let (lvl, tgt) = if i % 2 == 0 {
                ("WARN", "res::alpha")
            } else {
                ("INFO", "server")
            };
            ring.push(lvl, tgt, format!("m{i}"));
        }
        let (_, p1, more1) = ring.page(0, 0, 3, "", "");
        assert_eq!(p1.iter().map(|e| e.seq).collect::<Vec<_>>(), [8, 9, 10]);
        assert!(more1);
        let (_, p2, more2) = ring.page(0, 8, 10, "", "");
        assert_eq!(p2.len(), 7);
        assert!(!more2);
        let (_, w, more_w) = ring.page(0, 0, 2, "warn", "");
        assert_eq!(w.iter().map(|e| e.seq).collect::<Vec<_>>(), [8, 10]);
        assert!(more_w);
        let (_, t, _) = ring.page(0, 0, 50, "", "ALPHA");
        assert_eq!(t.len(), 5);
        assert!(
            ring.to_json_page(0, 0, 3, "", "")
                .contains("\"has_more\":true")
        );
    }
}

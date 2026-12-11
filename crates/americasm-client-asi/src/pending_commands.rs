//! Console lines typed while a server join is still in progress. Instead of dropping them, the
//! runtime holds them here and sends them, in order, once the player is in the world.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Most lines held at once; a new line past this drops the oldest.
pub const MAX_PENDING_COMMANDS: usize = 16;
/// Longest line held, in bytes. Longer lines are refused, not cut, so a command never changes meaning.
pub const MAX_PENDING_COMMAND_BYTES: usize = 512;
/// How long a held line stays valid. Older lines are dropped instead of sent late.
pub const PENDING_COMMAND_LIFETIME: Duration = Duration::from_secs(120);

/// Result of [`PendingCommands::push`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Queued,
    /// Queued, and the oldest held line was dropped to make room.
    QueuedDroppedOldest,
    /// Refused: empty, or longer than [`MAX_PENDING_COMMAND_BYTES`].
    Refused,
}

/// FIFO of console lines waiting for the join to finish.
#[derive(Debug, Default)]
pub struct PendingCommands {
    queue: VecDeque<(String, Instant)>,
}

impl PendingCommands {
    pub fn new() -> Self {
        Self::default()
    }

    /// Holds `line` (queued at `now`).
    pub fn push(&mut self, line: impl Into<String>, now: Instant) -> PushOutcome {
        let line = line.into();
        if line.trim().is_empty() || line.len() > MAX_PENDING_COMMAND_BYTES {
            return PushOutcome::Refused;
        }
        let mut outcome = PushOutcome::Queued;
        while self.queue.len() >= MAX_PENDING_COMMANDS {
            self.queue.pop_front();
            outcome = PushOutcome::QueuedDroppedOldest;
        }
        self.queue.push_back((line, now));
        outcome
    }

    /// Takes every line still valid at `now`, oldest first, and empties the queue.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<String> {
        self.queue
            .drain(..)
            .filter(|(_, at)| now.saturating_duration_since(*at) <= PENDING_COMMAND_LIFETIME)
            .map(|(line, _)| line)
            .collect()
    }

    /// Drops everything (disconnect).
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_come_back_in_order_and_the_queue_empties() {
        let t0 = Instant::now();
        let mut q = PendingCommands::new();
        assert_eq!(q.push("/me waves", t0), PushOutcome::Queued);
        assert_eq!(q.push("hello", t0), PushOutcome::Queued);
        assert_eq!(q.push(String::from("/e sit"), t0), PushOutcome::Queued);
        assert_eq!(q.len(), 3);
        assert_eq!(q.drain_ready(t0), vec!["/me waves", "hello", "/e sit"]);
        assert!(q.is_empty());
        assert!(q.drain_ready(t0).is_empty());
    }

    #[test]
    fn cap_drops_the_oldest_line() {
        let t0 = Instant::now();
        let mut q = PendingCommands::new();
        for i in 0..MAX_PENDING_COMMANDS {
            assert_eq!(q.push(format!("line{i}"), t0), PushOutcome::Queued);
        }
        assert_eq!(q.push("newest", t0), PushOutcome::QueuedDroppedOldest);
        let out = q.drain_ready(t0);
        assert_eq!(out.len(), MAX_PENDING_COMMANDS);
        assert_eq!(out.first().map(String::as_str), Some("line1"));
        assert_eq!(out.last().map(String::as_str), Some("newest"));
    }

    #[test]
    fn expired_lines_are_dropped_not_sent_late() {
        let t0 = Instant::now();
        let mut q = PendingCommands::new();
        q.push("old", t0);
        q.push("fresh", t0 + Duration::from_secs(100));
        let out = q.drain_ready(t0 + PENDING_COMMAND_LIFETIME + Duration::from_secs(1));
        assert_eq!(out, vec!["fresh"]);
        assert!(q.is_empty());
    }

    #[test]
    fn oversized_and_empty_lines_are_refused() {
        let t0 = Instant::now();
        let mut q = PendingCommands::new();
        assert_eq!(
            q.push("x".repeat(MAX_PENDING_COMMAND_BYTES + 1), t0),
            PushOutcome::Refused
        );
        assert_eq!(q.push("   ", t0), PushOutcome::Refused);
        assert_eq!(
            q.push("x".repeat(MAX_PENDING_COMMAND_BYTES), t0),
            PushOutcome::Queued
        );
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn clear_drops_everything() {
        let t0 = Instant::now();
        let mut q = PendingCommands::new();
        q.push("a", t0);
        q.push("b", t0);
        q.clear();
        assert!(q.drain_ready(t0).is_empty());
    }
}

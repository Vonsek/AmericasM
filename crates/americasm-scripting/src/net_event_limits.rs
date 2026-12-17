//! Per-event limits on client -> server network events (`SetNetEventRateLimit`).
//!
//! A limit belongs to the resource that set it and counts each player separately, over a sliding
//! window: at most `count` accepted events in any `window`. Only events a script named take part,
//! so a client cannot grow the table, and one player keeps at most `count` times per limit.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use americasm_proto::{MAX_STRING_LEN, PlayerId};

/// Raised on the server as `(player, eventName)` when a player goes over a limit.
pub const EVENT_NET_EVENT_RATE_LIMITED: &str = "onNetEventRateLimited";
/// Most events one resource may limit.
pub const MAX_NET_EVENT_LIMITS_PER_RESOURCE: usize = 128;
/// Highest `count`: every accepted event in the window is remembered.
pub const MAX_NET_EVENT_LIMIT_COUNT: u32 = 1_000;
/// Longest window: one hour.
pub const MAX_NET_EVENT_LIMIT_WINDOW_MS: u32 = 3_600_000;
/// Shortest time between two reports of the same player and event, for shorter windows.
const MIN_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// What to do with one received event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetEventVerdict {
    Allow,
    /// Over a limit. `report` is true at most once per window (and once a second) for the player
    /// and event.
    Drop {
        report: bool,
    },
}

#[derive(Default)]
struct PlayerWindow {
    accepted: VecDeque<Instant>,
    reported: Option<Instant>,
}

struct Limit {
    resource: String,
    count: usize,
    window: Duration,
    players: HashMap<PlayerId, PlayerWindow>,
}

/// The limits of all running server resources, by event name.
#[derive(Default)]
pub struct NetEventLimiter {
    events: Mutex<HashMap<String, Vec<Limit>>>,
}

impl NetEventLimiter {
    /// Lets each player send `event` at most `count` times per `window_ms`. Setting it again
    /// changes the numbers and keeps what players already used.
    pub fn set(
        &self,
        resource: &str,
        event: &str,
        count: i64,
        window_ms: i64,
    ) -> Result<(), String> {
        let refuse = |why: String| Err(format!("SetNetEventRateLimit: {why}"));
        if event.trim().is_empty() {
            return refuse("the event name is empty".to_owned());
        }
        if event.len() > MAX_STRING_LEN {
            return refuse(format!(
                "the event name is longer than {MAX_STRING_LEN} bytes"
            ));
        }
        let lower = event.trim().to_ascii_lowercase();
        if lower.starts_with("__am:") || lower.starts_with("__americasm:") {
            return refuse(format!("'{event}' is a reserved system event"));
        }
        let Some(count) = u32::try_from(count)
            .ok()
            .filter(|n| (1..=MAX_NET_EVENT_LIMIT_COUNT).contains(n))
        else {
            return refuse(format!(
                "count must be 1 to {MAX_NET_EVENT_LIMIT_COUNT}, got {count}"
            ));
        };
        let Some(window_ms) = u32::try_from(window_ms)
            .ok()
            .filter(|n| (1..=MAX_NET_EVENT_LIMIT_WINDOW_MS).contains(n))
        else {
            return refuse(format!(
                "windowMs must be 1 to {MAX_NET_EVENT_LIMIT_WINDOW_MS}, got {window_ms}"
            ));
        };
        let count = count as usize;
        let window = Duration::from_millis(u64::from(window_ms));

        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(limit) = events
            .get_mut(event)
            .and_then(|limits| limits.iter_mut().find(|l| l.resource == resource))
        {
            limit.count = count;
            limit.window = window;
            return Ok(());
        }
        let owned = events
            .values()
            .flatten()
            .filter(|l| l.resource == resource)
            .count();
        if owned >= MAX_NET_EVENT_LIMITS_PER_RESOURCE {
            return refuse(format!(
                "a resource can limit at most {MAX_NET_EVENT_LIMITS_PER_RESOURCE} events"
            ));
        }
        events.entry(event.to_owned()).or_default().push(Limit {
            resource: resource.to_owned(),
            count,
            window,
            players: HashMap::new(),
        });
        Ok(())
    }

    /// Counts one `event` received from `player` at `now`. When several resources limit the same
    /// event, it must pass every limit, and a dropped event counts against none of them.
    pub fn check(&self, player: PlayerId, event: &str, now: Instant) -> NetEventVerdict {
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(limits) = events.get_mut(event) else {
            return NetEventVerdict::Allow;
        };
        let mut over = false;
        let mut report = false;
        for limit in limits.iter_mut() {
            let sent = limit.players.entry(player).or_default();
            while sent
                .accepted
                .front()
                .is_some_and(|&at| now.saturating_duration_since(at) >= limit.window)
            {
                sent.accepted.pop_front();
            }
            if sent.accepted.len() < limit.count {
                continue;
            }
            over = true;
            let quiet = limit.window.max(MIN_REPORT_INTERVAL);
            if sent
                .reported
                .is_none_or(|at| now.saturating_duration_since(at) >= quiet)
            {
                sent.reported = Some(now);
                report = true;
            }
        }
        if over {
            return NetEventVerdict::Drop { report };
        }
        for limit in limits {
            limit
                .players
                .entry(player)
                .or_default()
                .accepted
                .push_back(now);
        }
        NetEventVerdict::Allow
    }

    /// Forgets the limits `resource` set.
    pub fn remove_resource(&self, resource: &str) {
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        events.retain(|_, limits| {
            limits.retain(|l| l.resource != resource);
            !limits.is_empty()
        });
    }

    /// Forgets what a player who left had sent.
    pub fn remove_player(&self, player: PlayerId) {
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        for limit in events.values_mut().flatten() {
            limit.players.remove(&player);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: PlayerId = PlayerId(1);
    const B: PlayerId = PlayerId(2);
    const DROP: NetEventVerdict = NetEventVerdict::Drop { report: false };
    const DROP_REPORT: NetEventVerdict = NetEventVerdict::Drop { report: true };
    const ALLOW: NetEventVerdict = NetEventVerdict::Allow;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn tracked(l: &NetEventLimiter) -> usize {
        let events = l.events.lock().unwrap();
        events.values().flatten().map(|l| l.players.len()).sum()
    }

    #[test]
    fn counts_each_player_over_a_sliding_window_and_reports_once() {
        let l = NetEventLimiter::default();
        let t = Instant::now();
        l.set("shop", "shop:buy", 2, 5_000).unwrap();
        assert_eq!(l.check(A, "shop:buy", t), ALLOW);
        assert_eq!(l.check(A, "shop:buy", t + ms(4_000)), ALLOW);
        assert_eq!(l.check(A, "shop:buy", t + ms(4_500)), DROP_REPORT);
        assert_eq!(l.check(A, "shop:buy", t + ms(4_999)), DROP);
        assert_eq!(l.check(B, "shop:buy", t + ms(4_999)), ALLOW);
        assert_eq!(l.check(A, "shop:other", t + ms(4_999)), ALLOW);
        // The first event leaves the window, the second is still in it.
        assert_eq!(l.check(A, "shop:buy", t + ms(5_000)), ALLOW);
        assert_eq!(l.check(A, "shop:buy", t + ms(5_001)), DROP);
        assert_eq!(l.check(A, "shop:buy", t + ms(9_000)), ALLOW);
        // Reported again only a whole window after the last report.
        assert_eq!(l.check(A, "shop:buy", t + ms(9_499)), DROP);
        assert_eq!(l.check(A, "shop:buy", t + ms(9_500)), DROP_REPORT);
    }

    #[test]
    fn short_windows_report_at_most_once_a_second() {
        let l = NetEventLimiter::default();
        let t = Instant::now();
        l.set("r", "e", 1, 10).unwrap();
        let reports = (0..2_000)
            .filter(|&n| l.check(A, "e", t + ms(n)) == DROP_REPORT)
            .count();
        assert_eq!(reports, 2);
    }

    #[test]
    fn unlimited_names_are_not_stored() {
        let l = NetEventLimiter::default();
        let t = Instant::now();
        l.set("r", "e", 1, 1_000).unwrap();
        for n in 0..10_000 {
            assert_eq!(l.check(A, &format!("made:up{n}"), t), ALLOW);
        }
        assert_eq!(l.events.lock().unwrap().len(), 1);
        assert_eq!(tracked(&l), 0);
    }

    #[test]
    fn an_event_must_pass_the_limits_of_every_resource() {
        let l = NetEventLimiter::default();
        let t = Instant::now();
        l.set("loose", "e", 3, 1_000).unwrap();
        l.set("strict", "e", 1, 1_000).unwrap();
        assert_eq!(l.check(A, "e", t), ALLOW);
        for _ in 0..5 {
            assert!(matches!(l.check(A, "e", t), NetEventVerdict::Drop { .. }));
        }
        // The dropped ones did not use up the loose limit, and the strict one goes alone.
        l.remove_resource("strict");
        assert_eq!(l.check(A, "e", t), ALLOW);
        assert_eq!(l.check(A, "e", t), ALLOW);
        assert_eq!(l.check(A, "e", t), DROP_REPORT);
        l.remove_resource("loose");
        assert!(l.events.lock().unwrap().is_empty());
        assert_eq!(l.check(A, "e", t), ALLOW);
    }

    #[test]
    fn setting_a_limit_again_keeps_what_was_used() {
        let l = NetEventLimiter::default();
        let t = Instant::now();
        l.set("r", "e", 1, 1_000).unwrap();
        assert_eq!(l.check(A, "e", t), ALLOW);
        l.set("r", "e", 1, 1_000).unwrap();
        assert_eq!(l.check(A, "e", t), DROP_REPORT);
        l.set("r", "e", 2, 1_000).unwrap();
        assert_eq!(l.check(A, "e", t), ALLOW);
        assert_eq!(l.check(A, "e", t), DROP);
    }

    #[test]
    fn a_player_who_left_is_forgotten() {
        let l = NetEventLimiter::default();
        let t = Instant::now();
        l.set("r", "e", 1, 1_000).unwrap();
        l.check(A, "e", t);
        l.check(B, "e", t);
        assert_eq!(tracked(&l), 2);
        l.remove_player(A);
        assert_eq!(tracked(&l), 1);
        assert_eq!(l.check(A, "e", t), ALLOW);
        assert_eq!(l.check(B, "e", t), DROP_REPORT);
    }

    #[test]
    fn bad_arguments_are_refused() {
        let l = NetEventLimiter::default();
        let long = "x".repeat(MAX_STRING_LEN + 1);
        for (event, count, window) in [
            ("", 1, 1),
            ("  ", 1, 1),
            (long.as_str(), 1, 1),
            ("__am:rpc:req", 1, 1),
            (" __AmericasM:vitals", 1, 1),
            ("e", 0, 1),
            ("e", -1, 1),
            ("e", 1_001, 1),
            ("e", 1, 0),
            ("e", 1, -5),
            ("e", 1, 3_600_001),
            ("e", i64::MAX, i64::MAX),
        ] {
            let err = l.set("r", event, count, window).unwrap_err();
            assert!(err.starts_with("SetNetEventRateLimit: "), "{err}");
        }
        assert!(l.events.lock().unwrap().is_empty());

        for n in 0..MAX_NET_EVENT_LIMITS_PER_RESOURCE {
            l.set("r", &format!("e{n}"), 1, 1).unwrap();
        }
        assert!(l.set("r", "one:more", 1, 1).is_err());
        l.set("r", "e0", 2, 2).unwrap();
        l.set("other", "one:more", 1, 1).unwrap();
    }
}

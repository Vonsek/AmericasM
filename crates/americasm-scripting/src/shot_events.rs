//! Server-originated shot-fired script event (`americasm:shotFired`) and per-player coalescing.
//!
//! When a player fires a weapon and the shot passes server validation, the server emits
//! [`EVENT_SHOT_FIRED`] (`"americasm:shotFired"`) as a server-originated hook (`source: None` on
//! [`crate::ScriptEvent`], so untrusted clients cannot spoof it via `TriggerServerEvent`).
//!
//! Handler signature (Lua & JS/TS):
//! `AddEventHandler("americasm:shotFired", function(source, data) ... end)`
//!
//! Payload (`data` table / object):
//! - `source`: `integer` — shooter player ID (matches first argument `source`)
//! - `weaponHash`: `integer` — unsigned 32-bit weapon hash that fired
//! - `x`, `y`, `z`: `number` — shooter world coordinates
//! - `hit`: `boolean` — `true` if a server-validated hit landed (or any shot in a coalesced batch hit)
//! - `victimId`: `integer | nil` — victim player ID when `hit` is `true`, else `nil` / `null`
//! - `count`: `integer` — number of shots represented by this event (`>= 1`; `> 1` when coalesced)
//!
//! Full-auto weapons are rate-limited to at most `1 / SHOT_FIRED_MIN_INTERVAL` (~10 events/s) per
//! player by [`ShotFiredCoalescer`]. The first shot in an idle window emits immediately with
//! `count = 1`; subsequent shots arriving within [`SHOT_FIRED_MIN_INTERVAL`] are folded into a
//! single pending batch whose `count` accumulates every shot and flushes when the interval elapses
//! or when the player disconnects.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use americasm_proto::PlayerId;

use crate::ScriptValue;

/// Server-originated script event emitted when a player fires a weapon.
pub const EVENT_SHOT_FIRED: &str = "americasm:shotFired";

/// Minimum interval between consecutive [`EVENT_SHOT_FIRED`] script dispatches for the same
/// player (100 ms -> at most ~10 script events/s per player).
pub const SHOT_FIRED_MIN_INTERVAL: Duration = Duration::from_millis(100);

/// One server-verified shot (or coalesced batch of shots) fired by a player.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotFiredEvent {
    /// Shooter player ID.
    pub source: PlayerId,
    /// Unsigned 32-bit weapon hash that fired.
    pub weapon_hash: u32,
    /// Shooter world position `[x, y, z]` (sanitized finite floats).
    pub pos: [f32; 3],
    /// Whether this shot (or any shot in a coalesced batch) produced a validated hit.
    pub hit: bool,
    /// Validated victim player ID if `hit` is `true` and a player was struck.
    pub victim_id: Option<PlayerId>,
    /// Number of shots represented by this event (`>= 1`).
    pub count: u32,
}

impl ShotFiredEvent {
    /// Creates a single-shot event (`count = 1`) with non-finite position components zeroed.
    #[must_use]
    pub fn single(
        source: PlayerId,
        weapon_hash: u32,
        pos: [f32; 3],
        hit: bool,
        victim_id: Option<PlayerId>,
    ) -> Self {
        let sanitize = |v: f32| if v.is_finite() { v } else { 0.0 };
        Self {
            source,
            weapon_hash,
            pos: [sanitize(pos[0]), sanitize(pos[1]), sanitize(pos[2])],
            hit,
            victim_id: if hit { victim_id } else { None },
            count: 1,
        }
    }

    /// Encodes this event into the canonical `(source, data)` script argument list for
    /// [`EVENT_SHOT_FIRED`].
    #[must_use]
    pub fn to_script_args(&self) -> Vec<ScriptValue> {
        let mut data = BTreeMap::new();
        data.insert(
            "source".to_owned(),
            ScriptValue::Int(i64::from(self.source.raw())),
        );
        data.insert(
            "weaponHash".to_owned(),
            ScriptValue::Int(i64::from(self.weapon_hash)),
        );
        data.insert("x".to_owned(), ScriptValue::Float(f64::from(self.pos[0])));
        data.insert("y".to_owned(), ScriptValue::Float(f64::from(self.pos[1])));
        data.insert("z".to_owned(), ScriptValue::Float(f64::from(self.pos[2])));
        data.insert("hit".to_owned(), ScriptValue::Bool(self.hit));
        data.insert(
            "victimId".to_owned(),
            match self.victim_id {
                Some(id) if id.is_valid() => ScriptValue::Int(i64::from(id.raw())),
                _ => ScriptValue::Null,
            },
        );
        data.insert(
            "count".to_owned(),
            ScriptValue::Int(i64::from(self.count.max(1))),
        );
        vec![
            ScriptValue::Int(i64::from(self.source.raw())),
            ScriptValue::Map(data),
        ]
    }

    /// Merges a later shot from the same player into this pending batch.
    fn merge(&mut self, next: Self) {
        self.count = self.count.saturating_add(next.count.max(1));
        self.weapon_hash = next.weapon_hash;
        self.pos = next.pos;
        if next.hit {
            self.hit = true;
            if next.victim_id.is_some() {
                self.victim_id = next.victim_id;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PlayerShotWindow {
    last_emitted_at: Instant,
    pending: Option<ShotFiredEvent>,
}

/// Per-player rate limiter and shot coalescer for [`EVENT_SHOT_FIRED`].
///
/// Guarantees:
/// - Single / semi-auto shots spaced by `>= min_interval` emit immediately with zero latency.
/// - Rapid-fire bursts emit at most once per `min_interval` per player (`<= 10` events/s at the
///   default 100 ms interval), accumulating all intermediate shots into `count`.
/// - Trailing buffered shots flush deterministically via [`Self::flush_due`] on server ticks and
///   via [`Self::remove_player`] on disconnect, so no shot is ever dropped and no per-player
///   state leaks.
#[derive(Debug)]
pub struct ShotFiredCoalescer {
    min_interval: Duration,
    per_player: HashMap<PlayerId, PlayerShotWindow>,
}

impl Default for ShotFiredCoalescer {
    fn default() -> Self {
        Self::new(SHOT_FIRED_MIN_INTERVAL)
    }
}

impl ShotFiredCoalescer {
    /// Creates a coalescer enforcing `min_interval` between consecutive script events per player.
    #[must_use]
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            per_player: HashMap::new(),
        }
    }

    /// Returns `true` when no per-player tracking entries are currently retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.per_player.is_empty()
    }

    /// Returns the number of tracked players (for diagnostics and leak checks).
    #[must_use]
    pub fn tracked_players(&self) -> usize {
        self.per_player.len()
    }

    /// Records a validated shot for `shot.source` at `now`.
    ///
    /// Returns `Some(event)` when an event should be dispatched immediately (either because this
    /// player has not emitted within `min_interval`, or because `min_interval` has elapsed since
    /// the last emit and any pending shots merge with `shot`). Returns `None` when `shot` was
    /// buffered to coalesce with the current window.
    pub fn record(&mut self, shot: ShotFiredEvent, now: Instant) -> Option<ShotFiredEvent> {
        let player_id = shot.source;
        match self.per_player.get_mut(&player_id) {
            None => {
                self.per_player.insert(
                    player_id,
                    PlayerShotWindow {
                        last_emitted_at: now,
                        pending: None,
                    },
                );
                Some(shot)
            }
            Some(entry) => {
                if now.saturating_duration_since(entry.last_emitted_at) >= self.min_interval {
                    let emit = match entry.pending.take() {
                        Some(mut prev) => {
                            prev.merge(shot);
                            prev
                        }
                        None => shot,
                    };
                    entry.last_emitted_at = now;
                    Some(emit)
                } else {
                    match &mut entry.pending {
                        Some(prev) => prev.merge(shot),
                        None => entry.pending = Some(shot),
                    }
                    None
                }
            }
        }
    }

    /// Flushes all buffered trailing shots whose `min_interval` window has elapsed by `now`, and
    /// prunes idle entries with no pending shots whose cooldown has expired.
    pub fn flush_due(&mut self, now: Instant) -> Vec<ShotFiredEvent> {
        let mut out = Vec::new();
        let min_interval = self.min_interval;
        self.per_player.retain(|_, entry| {
            let elapsed = now.saturating_duration_since(entry.last_emitted_at);
            if elapsed >= min_interval {
                if let Some(ev) = entry.pending.take() {
                    entry.last_emitted_at = now;
                    out.push(ev);
                    true
                } else {
                    // Cooldown expired and nothing pending: drop idle entry to keep memory O(active).
                    false
                }
            } else {
                true
            }
        });
        // Deterministic dispatch order across multiple players.
        out.sort_by_key(|ev| ev.source.raw());
        out
    }

    /// Removes all tracking state for `player_id` on disconnect and returns any trailing buffered
    /// shots so callers can flush them before `playerDropped`.
    pub fn remove_player(&mut self, player_id: PlayerId) -> Option<ShotFiredEvent> {
        self.per_player.remove(&player_id).and_then(|e| e.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_shots_past_interval_emit_immediately() {
        let mut c = ShotFiredCoalescer::default();
        let t0 = Instant::now();
        let p1 = PlayerId(7);

        let e1 = c
            .record(
                ShotFiredEvent::single(p1, 0x1b06_d571, [1.0, 2.0, 3.0], false, None),
                t0,
            )
            .expect("first shot emits immediately");
        assert_eq!(e1.count, 1);
        assert!(!e1.hit);
        assert_eq!(e1.victim_id, None);

        let e2 = c
            .record(
                ShotFiredEvent::single(
                    p1,
                    0x1b06_d571,
                    [4.0, 5.0, 6.0],
                    true,
                    Some(PlayerId(9)),
                ),
                t0 + SHOT_FIRED_MIN_INTERVAL,
            )
            .expect("shot at interval boundary emits immediately");
        assert_eq!(e2.count, 1);
        assert!(e2.hit);
        assert_eq!(e2.victim_id, Some(PlayerId(9)));

        // Once cooldown passes with nothing pending, flush_due prunes idle entry.
        assert!(c.flush_due(t0 + SHOT_FIRED_MIN_INTERVAL * 2).is_empty());
        assert!(c.is_empty());
    }

    #[test]
    fn rapid_30hz_burst_caps_at_10hz_and_preserves_total_count_and_hits() {
        let mut c = ShotFiredCoalescer::default();
        let t0 = Instant::now();
        let p1 = PlayerId(3);
        let p2 = PlayerId(4);
        let mut emitted = Vec::new();

        // 30 shots over 1.0s (every 33ms); shot #5 hits p2, all others miss.
        for i in 0..30u32 {
            let now = t0 + Duration::from_millis(u64::from(i) * 33);
            let is_hit = i == 5;
            let shot = ShotFiredEvent::single(
                p1,
                0x1353_2244,
                [i as f32, 0.0, 1.0],
                is_hit,
                is_hit.then_some(p2),
            );
            if let Some(ev) = c.record(shot, now) {
                emitted.push((now, ev));
            }
        }
        // Flush trailing shots after 100ms.
        let flush_at = t0 + Duration::from_millis(1200);
        for ev in c.flush_due(flush_at) {
            emitted.push((flush_at, ev));
        }

        let total_count: u32 = emitted.iter().map(|(_, ev)| ev.count).sum();
        assert_eq!(total_count, 30, "every shot must be counted");
        assert!(
            emitted.len() <= 11,
            "30 shots over 1s must emit <= 11 events including trailing flush (got {})",
            emitted.len()
        );
        // Every consecutive emit is separated by >= 100ms (strict <= 10 events/s).
        for win in emitted.windows(2) {
            assert!(
                win[1].0.saturating_duration_since(win[0].0) >= SHOT_FIRED_MIN_INTERVAL,
                "consecutive emits must respect min_interval"
            );
        }
        // The hit on shot #5 must not be masked by later misses in its batch.
        assert!(
            emitted
                .iter()
                .any(|(_, ev)| ev.hit && ev.victim_id == Some(p2)),
            "hit inside coalesced batch must remain visible"
        );
    }

    #[test]
    fn disconnect_flushes_pending_and_leaves_no_leak() {
        let mut c = ShotFiredCoalescer::default();
        let t0 = Instant::now();
        let p1 = PlayerId(12);

        assert!(c
            .record(
                ShotFiredEvent::single(p1, 0x1353_2244, [0.0; 3], false, None),
                t0
            )
            .is_some());
        assert!(c
            .record(
                ShotFiredEvent::single(p1, 0x1353_2244, [1.0, 0.0, 0.0], false, None),
                t0 + Duration::from_millis(20)
            )
            .is_none());
        assert!(c
            .record(
                ShotFiredEvent::single(p1, 0x1353_2244, [2.0, 0.0, 0.0], true, Some(PlayerId(99))),
                t0 + Duration::from_millis(40)
            )
            .is_none());

        let trailing = c
            .remove_player(p1)
            .expect("buffered trailing shots must flush on disconnect");
        assert_eq!(trailing.count, 2);
        assert!(trailing.hit);
        assert_eq!(trailing.victim_id, Some(PlayerId(99)));
        assert!(c.is_empty());
        assert_eq!(c.remove_player(p1), None);
    }

    #[test]
    fn script_args_schema_matches_contract() {
        let miss = ShotFiredEvent::single(PlayerId(5), 0x1b06_d571, [1.5, -2.5, 3.0], false, None);
        let args = miss.to_script_args();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], ScriptValue::Int(5));
        let ScriptValue::Map(map) = &args[1] else {
            panic!("second arg must be map");
        };
        assert_eq!(map.get("source"), Some(&ScriptValue::Int(5)));
        assert_eq!(map.get("weaponHash"), Some(&ScriptValue::Int(0x1b06_d571)));
        assert_eq!(map.get("x"), Some(&ScriptValue::Float(1.5)));
        assert_eq!(map.get("y"), Some(&ScriptValue::Float(-2.5)));
        assert_eq!(map.get("z"), Some(&ScriptValue::Float(3.0)));
        assert_eq!(map.get("hit"), Some(&ScriptValue::Bool(false)));
        assert_eq!(map.get("victimId"), Some(&ScriptValue::Null));
        assert_eq!(map.get("count"), Some(&ScriptValue::Int(1)));
    }
}

//! Platform-wide player bans (P15).
//!
//! The masterlist holds bans keyed by a hash of the player key. Servers never send or store a
//! clear-text identifier and never send an IP address: they hash the player key and ask
//! `POST /v1/bans/check` which of the hashes are banned. A server owner can switch the check
//! off for a private server (`[bans] platform = false`).

use std::fmt::Write as _;

/// Hashes asked about in one call (the masterlist allows the same).
pub const MAX_HASHES_PER_CHECK: usize = 64;

/// Error code shown to a banned player.
pub const BAN_ERROR_CODE: &str = "AM-401";

/// The hash a ban is keyed by: BLAKE3 key derivation over the 32-byte player key, as 64 hex
/// characters. The domain string keeps these hashes from being reused anywhere else.
pub fn player_ban_hash(player_key: &[u8; 32]) -> String {
    let digest = blake3::derive_key("americasm platform player ban v1", player_key);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// A ban the masterlist reported for a hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanHit {
    pub hash: String,
    pub reason: String,
    /// `0` = permanent.
    pub expires_unix: u64,
    pub appeal: String,
}

impl BanHit {
    /// The text a banned player sees before joining (plain words, with the code).
    pub fn refusal_text(&self) -> String {
        let until = if self.expires_unix == 0 {
            "This ban does not end by itself.".to_owned()
        } else {
            format!("This ban ends at unix time {}.", self.expires_unix)
        };
        format!(
            "[{BAN_ERROR_CODE}] You are banned from all AmericasM servers. Reason: {}. {until} Appeal: {}",
            self.reason, self.appeal
        )
    }
}

/// JSON body for `POST /v1/bans/check`. `None` if the list is empty or too long.
pub fn build_check_body(hashes: &[String]) -> Option<String> {
    if hashes.is_empty() || hashes.len() > MAX_HASHES_PER_CHECK {
        return None;
    }
    if !hashes.iter().all(|h| is_hash(h)) {
        return None;
    }
    Some(serde_json::json!({ "hashes": hashes }).to_string())
}

/// Reads the masterlist answer. Anything malformed means "no hits" (a masterlist problem must
/// never lock players out): the caller logs `None` and lets the player in.
pub fn parse_check_response(body: &str) -> Option<Vec<BanHit>> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let arr = v.get("banned")?.as_array()?;
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_HASHES_PER_CHECK) {
        let hash = item.get("hash")?.as_str()?.to_owned();
        if !is_hash(&hash) {
            return None;
        }
        out.push(BanHit {
            hash,
            reason: item
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .chars()
                .take(160)
                .collect(),
            expires_unix: item
                .get("expires_unix")
                .and_then(|e| e.as_u64())
                .unwrap_or(0),
            appeal: item
                .get("appeal")
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .chars()
                .take(200)
                .collect(),
        });
    }
    Some(out)
}

fn is_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_stable_hex_and_holds_no_key_bytes() {
        let key = [7u8; 32];
        let h = player_ban_hash(&key);
        assert_eq!(h.len(), 64);
        assert!(is_hash(&h));
        assert_eq!(h, player_ban_hash(&key));
        assert_ne!(h, player_ban_hash(&[8u8; 32]));
        assert!(!h.contains("0707070707070707"));
    }

    #[test]
    fn request_and_answer_round_trip() {
        let h = player_ban_hash(&[1u8; 32]);
        let body = build_check_body(std::slice::from_ref(&h)).unwrap();
        assert!(body.contains(&h));
        let answer = format!(
            r#"{{"banned":[{{"hash":"{h}","reason":"aimbot","expires_unix":0,"appeal":"https://americasm.tech/appeal"}}]}}"#
        );
        let hits = parse_check_response(&answer).unwrap();
        assert_eq!(hits.len(), 1);
        let text = hits[0].refusal_text();
        assert!(text.contains("AM-401") && text.contains("aimbot") && text.contains("appeal"));
    }

    #[test]
    fn bad_input_is_refused_and_bad_answers_let_players_in() {
        assert!(build_check_body(&[]).is_none());
        assert!(build_check_body(&["not-a-hash".to_owned()]).is_none());
        assert!(build_check_body(&vec!["a".repeat(64); 65]).is_none());
        assert!(parse_check_response("<html>").is_none());
        assert!(parse_check_response(r#"{"banned":[{"hash":"zz"}]}"#).is_none());
        assert_eq!(parse_check_response(r#"{"banned":[]}"#).unwrap().len(), 0);
    }
}

/// What the cache knows about one hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BanStatus {
    Banned(BanHit),
    Clear,
    /// Not asked yet (or the answer is old): the caller treats the player as clear for now and
    /// the answer, when it comes, kicks them if needed.
    Unknown,
}

/// How long a "clear" answer is trusted before asking again.
pub const CLEAR_TTL_SECS: u64 = 600;
/// Calls to the masterlist at most this often.
pub const MIN_SECS_BETWEEN_BATCHES: u64 = 2;
/// Unanswered or failed batches back off this long.
pub const FAILURE_BACKOFF_SECS: u64 = 30;
/// Hashes remembered (a server with a huge turnover cannot grow this without limit).
pub const MAX_CACHED: usize = 8192;

/// Server-side memory of platform ban answers. Time is passed in (seconds from any steady
/// clock), so tests need no sleeping. The masterlist call itself is made by the caller.
#[derive(Debug, Default)]
pub struct BanCache {
    known: std::collections::HashMap<String, (BanStatus, u64)>,
    pending: Vec<String>,
    in_flight: bool,
    next_allowed: u64,
}

impl BanCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks a hash up. An unknown or stale hash is queued to be asked about.
    pub fn status(&mut self, hash: &str, now: u64) -> BanStatus {
        match self.known.get(hash) {
            // A ban answer is trusted for the same time as a clear one, then asked again, so a
            // timed ban that ended stops applying within ten minutes.
            Some((BanStatus::Banned(hit), at)) if now.saturating_sub(*at) < CLEAR_TTL_SECS => {
                BanStatus::Banned(hit.clone())
            }
            Some((BanStatus::Clear, at)) if now.saturating_sub(*at) < CLEAR_TTL_SECS => {
                BanStatus::Clear
            }
            _ => {
                self.queue(hash);
                BanStatus::Unknown
            }
        }
    }

    fn queue(&mut self, hash: &str) {
        if is_hash(hash)
            && !self.pending.iter().any(|h| h == hash)
            && self.pending.len() < 4 * MAX_HASHES_PER_CHECK
        {
            self.pending.push(hash.to_owned());
        }
    }

    /// The next batch to send, if one is due and none is on its way.
    pub fn take_batch(&mut self, now: u64) -> Option<Vec<String>> {
        if self.in_flight || self.pending.is_empty() || now < self.next_allowed {
            return None;
        }
        let n = self.pending.len().min(MAX_HASHES_PER_CHECK);
        let batch: Vec<String> = self.pending.drain(..n).collect();
        self.in_flight = true;
        self.next_allowed = now + MIN_SECS_BETWEEN_BATCHES;
        Some(batch)
    }

    /// The masterlist answered `hits` for `batch`. Returns the hits (callers kick those players).
    /// `None` means the call failed: the batch is forgotten (players stay in) and we back off.
    pub fn apply(&mut self, batch: &[String], hits: Option<Vec<BanHit>>, now: u64) -> Vec<BanHit> {
        self.in_flight = false;
        let Some(hits) = hits else {
            self.next_allowed = now + FAILURE_BACKOFF_SECS;
            return Vec::new();
        };
        if self.known.len() + batch.len() > MAX_CACHED {
            self.known.clear();
        }
        for h in batch {
            self.known.insert(h.clone(), (BanStatus::Clear, now));
        }
        for hit in &hits {
            if batch.contains(&hit.hash) {
                self.known
                    .insert(hit.hash.clone(), (BanStatus::Banned(hit.clone()), now));
            }
        }
        hits.into_iter()
            .filter(|h| batch.contains(&h.hash))
            .collect()
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn hash(n: u8) -> String {
        player_ban_hash(&[n; 32])
    }
    fn hit(h: &str) -> BanHit {
        BanHit {
            hash: h.to_owned(),
            reason: "cheat".into(),
            expires_unix: 0,
            appeal: "a".into(),
        }
    }

    #[test]
    fn unknown_is_queued_asked_once_and_remembered() {
        let mut c = BanCache::new();
        let (a, b) = (hash(1), hash(2));
        assert_eq!(c.status(&a, 0), BanStatus::Unknown);
        assert_eq!(c.status(&b, 0), BanStatus::Unknown);
        assert_eq!(c.status(&a, 0), BanStatus::Unknown);
        let batch = c.take_batch(0).unwrap();
        assert_eq!(batch.len(), 2, "same hash queued once");
        assert!(c.take_batch(0).is_none(), "one batch at a time");
        let hits = c.apply(&batch, Some(vec![hit(&b)]), 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(c.status(&a, 5), BanStatus::Clear);
        assert!(matches!(c.status(&b, 5), BanStatus::Banned(_)));
    }

    #[test]
    fn a_failed_call_lets_players_in_and_backs_off() {
        let mut c = BanCache::new();
        let a = hash(3);
        c.status(&a, 0);
        let batch = c.take_batch(0).unwrap();
        assert!(c.apply(&batch, None, 0).is_empty());
        assert_eq!(c.status(&a, 1), BanStatus::Unknown);
        assert!(c.take_batch(10).is_none(), "backing off");
        assert!(c.take_batch(FAILURE_BACKOFF_SECS).is_some());
    }

    #[test]
    fn clear_answers_expire_and_are_asked_again() {
        let mut c = BanCache::new();
        let a = hash(4);
        c.status(&a, 0);
        let batch = c.take_batch(0).unwrap();
        c.apply(&batch, Some(vec![]), 0);
        assert_eq!(c.status(&a, CLEAR_TTL_SECS - 1), BanStatus::Clear);
        assert_eq!(c.status(&a, CLEAR_TTL_SECS + 1), BanStatus::Unknown);
    }

    #[test]
    fn answers_about_hashes_we_did_not_ask_are_ignored() {
        let mut c = BanCache::new();
        let (a, other) = (hash(5), hash(6));
        c.status(&a, 0);
        let batch = c.take_batch(0).unwrap();
        assert!(c.apply(&batch, Some(vec![hit(&other)]), 0).is_empty());
        assert_eq!(c.status(&other, 1), BanStatus::Unknown);
    }
}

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

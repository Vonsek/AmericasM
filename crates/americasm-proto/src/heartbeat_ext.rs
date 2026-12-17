//! Heartbeat v3: a signed extension object that rides next to the v2 heartbeat.
//!
//! The v2 heartbeat signs a fixed list of fields, so a new field inside that list makes every
//! older masterlist refuse the server (this happened with `locale` in 3.5). v3 leaves the v2
//! digest alone and puts new facts in `"ext"`: a JSON object sent as a JSON *string*, plus
//! `"ext_sig_hex"`, an Ed25519 signature over the exact bytes of that string (bound to the
//! server ID, the timestamp and the v2 signature, so it cannot be moved to another heartbeat).
//!
//! - Older masterlists skip unknown keys, verify the v2 signature and list the server as before.
//! - Newer masterlists verify the v2 signature, then the ext bytes, then read the ext leniently:
//!   unknown keys are kept in the raw text and ignored, so later releases can add fields freely.
//!
//! This file is shared byte for byte between AmericasM and AmericasM-Ops (no crate-local deps
//! beyond `browser` and `identity`). `tests/heartbeat_golden.json` pins the wire format.

use crate::browser::{JsonReader, SignedHeartbeat, decode_hex_fixed, encode_hex, push_json_str};
use crate::identity::{PlayerIdentity, verify_ed25519_strict};

/// Largest `ext` string accepted, in bytes. The whole heartbeat body must stay under the
/// masterlist's 8 KiB request limit with a full description.
pub const MAX_HEARTBEAT_EXT_BYTES: usize = 1024;

/// Format number written as `"v"` inside the ext object.
pub const HEARTBEAT_EXT_VERSION: u64 = 3;

/// Longest release / policy string kept from an ext, in bytes.
const MAX_EXT_STR_LEN: usize = 32;

const EXT_DOMAIN: &[u8] = b"AmericasM-heartbeat-ext-v3\0";

/// The facts a v3 heartbeat adds. Every field is optional on the wire.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HeartbeatExt {
    /// The server's AmericasM release (`"4.0.0"`).
    pub release: Option<String>,
    /// Oldest / newest packet protocol version the server accepts.
    pub protocol_min: Option<u8>,
    pub protocol_max: Option<u8>,
    /// LMP3 capability bits the server implements.
    pub caps: Option<u64>,
    /// `[compat] min_client_release`: older clients are refused.
    pub min_client_release: Option<String>,
    /// `[compat] console_policy` (`any`, `series-x-only`, ...).
    pub console_policy: Option<String>,
    /// `open` or `restricted` (host allow/block lists set).
    pub host_policy: Option<String>,
    /// `[compat] title_policy` (`warn` or `require-known`).
    pub title_policy: Option<String>,
}

impl HeartbeatExt {
    /// True when there is nothing to send.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Canonical compact JSON for this ext (stable key order, only set fields).
    pub fn to_json(&self) -> String {
        let mut out = format!("{{\"v\":{HEARTBEAT_EXT_VERSION}");
        let push_str = |out: &mut String, k: &str, v: &Option<String>| {
            if let Some(v) = v {
                out.push_str(",\"");
                out.push_str(k);
                out.push_str("\":");
                push_json_str(out, v);
            }
        };
        push_str(&mut out, "release", &self.release);
        if let Some(v) = self.protocol_min {
            out.push_str(&format!(",\"protocol_min\":{v}"));
        }
        if let Some(v) = self.protocol_max {
            out.push_str(&format!(",\"protocol_max\":{v}"));
        }
        if let Some(v) = self.caps {
            out.push_str(&format!(",\"caps\":\"{v:016x}\""));
        }
        push_str(&mut out, "min_client_release", &self.min_client_release);
        push_str(&mut out, "console_policy", &self.console_policy);
        push_str(&mut out, "host_policy", &self.host_policy);
        push_str(&mut out, "title_policy", &self.title_policy);
        out.push('}');
        out
    }

    /// Lenient parse: the text must be one JSON object; unknown keys and known keys with an
    /// unexpected type or an unsafe value are skipped. Errors only on malformed JSON.
    pub fn parse_lenient(text: &str) -> Result<Self, String> {
        let mut out = Self::default();
        let mut p = JsonReader::new(text);
        p.skip_ws();
        p.expect('{')?;
        p.skip_ws();
        if p.peek() != Some('}') {
            loop {
                p.skip_ws();
                let key = p.read_string()?;
                p.skip_ws();
                p.expect(':')?;
                p.skip_ws();
                let is_str = p.peek() == Some('"');
                let is_num = p.peek().is_some_and(|c| c.is_ascii_digit());
                match key.as_str() {
                    "release" if is_str => out.release = safe_str(p.read_string()?),
                    "min_client_release" if is_str => {
                        out.min_client_release = safe_str(p.read_string()?)
                            .filter(|s| parse_release_triple(s).is_some());
                    }
                    "console_policy" if is_str => out.console_policy = safe_str(p.read_string()?),
                    "host_policy" if is_str => out.host_policy = safe_str(p.read_string()?),
                    "title_policy" if is_str => out.title_policy = safe_str(p.read_string()?),
                    "protocol_min" if is_num => out.protocol_min = u8::try_from(p.read_u64()?).ok(),
                    "protocol_max" if is_num => out.protocol_max = u8::try_from(p.read_u64()?).ok(),
                    "caps" if is_str => {
                        let s = p.read_string()?;
                        out.caps = (s.len() == 16)
                            .then(|| u64::from_str_radix(&s, 16).ok())
                            .flatten();
                    }
                    _ => p.skip_value()?,
                }
                p.skip_ws();
                match p.peek() {
                    Some(',') => p.advance(),
                    Some('}') => break,
                    other => return Err(format!("expected ',' or '}}', got {other:?}")),
                }
            }
        }
        p.expect('}')?;
        p.skip_ws();
        if p.peek().is_some() {
            return Err("trailing data after ext object".to_owned());
        }
        Ok(out)
    }
}

/// Keeps short strings made of `[0-9A-Za-z.+_-]` only (they end up in public listings).
fn safe_str(s: String) -> Option<String> {
    (!s.is_empty()
        && s.len() <= MAX_EXT_STR_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'_' | b'-')))
    .then_some(s)
}

/// `"4.0.0"` / `"v3.5.1-exp.2"` -> `(4, 0, 0)`; a pre-release suffix counts as that release.
pub fn parse_release_triple(s: &str) -> Option<(u32, u32, u32)> {
    let core = s.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map_or(Some(0), |p| p.parse().ok())?;
    let patch = it.next().map_or(Some(0), |p| p.parse().ok())?;
    if it.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// True when a client on release `have` is older than a server's `min_client_release`.
/// An unreadable `min` never blocks; an unreadable `have` counts as older.
pub fn client_needs_update(min: &str, have: &str) -> bool {
    match (parse_release_triple(min), parse_release_triple(have)) {
        (Some(m), Some(h)) => h < m,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn ext_digest(server_id: &str, timestamp_unix: u64, v2_sig: &[u8; 64], ext: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(EXT_DOMAIN);
    let server_id = server_id.to_ascii_lowercase();
    h.update(&(server_id.len() as u16).to_le_bytes());
    h.update(server_id.as_bytes());
    h.update(&timestamp_unix.to_le_bytes());
    h.update(v2_sig);
    h.update(&(ext.len() as u32).to_le_bytes());
    h.update(ext.as_bytes());
    *h.finalize().as_bytes()
}

impl SignedHeartbeat {
    /// Adds a signed v3 ext to an already signed heartbeat. The v2 digest and signature are
    /// untouched, so older masterlists accept the result. An empty ext removes it.
    pub fn attach_ext(&mut self, identity: &PlayerIdentity, ext: &HeartbeatExt) {
        if ext.is_empty() {
            self.ext = None;
            self.ext_sig_hex = None;
            return;
        }
        self.attach_ext_raw(identity, ext.to_json());
    }

    /// Signs an exact ext text (tests and future fields). Over-long text is dropped.
    pub fn attach_ext_raw(&mut self, identity: &PlayerIdentity, ext_json: String) {
        let Some(v2_sig) = decode_hex_fixed::<64>(&self.signature_hex) else {
            return;
        };
        if ext_json.len() > MAX_HEARTBEAT_EXT_BYTES {
            self.ext = None;
            self.ext_sig_hex = None;
            return;
        }
        let digest = ext_digest(&self.server_id, self.timestamp_unix, &v2_sig, &ext_json);
        self.ext_sig_hex = Some(encode_hex(&identity.sign(&digest)));
        self.ext = Some(ext_json);
    }

    /// Verifies and reads the v3 ext. Call after [`SignedHeartbeat::verify`] succeeded.
    /// `Ok(None)`: a v1/v2 heartbeat without ext. `Err`: ext present but over-long, unsigned,
    /// badly signed or not a JSON object.
    pub fn verified_ext(&self) -> Result<Option<HeartbeatExt>, &'static str> {
        let (ext, sig_hex) = match (&self.ext, &self.ext_sig_hex) {
            (None, None) => return Ok(None),
            (Some(e), Some(s)) => (e, s),
            _ => return Err("heartbeat ext without its signature"),
        };
        if ext.len() > MAX_HEARTBEAT_EXT_BYTES {
            return Err("oversized heartbeat ext");
        }
        let pubkey =
            decode_hex_fixed::<32>(&self.ed25519_pub_hex).ok_or("invalid ed25519_pub_hex")?;
        let v2_sig = decode_hex_fixed::<64>(&self.signature_hex).ok_or("invalid signature_hex")?;
        let sig = decode_hex_fixed::<64>(sig_hex).ok_or("invalid ext_sig_hex")?;
        let digest = ext_digest(&self.server_id, self.timestamp_unix, &v2_sig, ext);
        if !verify_ed25519_strict(&pubkey, &digest, &sig) {
            return Err("invalid heartbeat ext signature");
        }
        HeartbeatExt::parse_lenient(ext)
            .map(Some)
            .map_err(|_| "heartbeat ext is not a JSON object")
    }
}

//! The player's Discord account for the server ([`crate::player_identity`]).
//!
//! [`start_app`] takes the user id from the `READY` message the running Discord app sends after
//! the IPC handshake under the built-in AmericasM application, and sends that id: no prompt, no
//! browser, at most [`APP_WAIT`]. Nothing is read from Discord's files, cookies or tokens.

use std::time::Duration;

/// How long the app flow waits for Discord's `READY` message.
pub const APP_WAIT: Duration = Duration::from_secs(15);
/// Longest reason kept from Discord's answers.
const MAX_REASON_CHARS: usize = 120;

/// The reason in an IPC `Close` frame (`{"code":4000,"message":"..."}`).
#[must_use]
pub fn close_reason(json: &str) -> String {
    let msg = parse_json(json)
        .and_then(|v| v.get("message").and_then(Json::as_str).map(str::to_owned))
        .unwrap_or_default();
    if msg.is_empty() {
        "the Discord app closed the connection".to_owned()
    } else {
        format!(
            "the Discord app closed the connection: {}",
            clean_reason(&msg)
        )
    }
}

/// Whether `id` looks like a Discord user id (17 to 20 digits).
#[must_use]
pub fn valid_user_id(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// One IPC frame's JSON, read while waiting for the `READY` dispatch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadyFrame {
    /// Something else (another dispatch, not JSON): keep waiting.
    Other,
    /// `READY` with the logged-in user's id.
    User(String),
    /// `READY` without a usable user, or Discord's `ERROR`: stop; the reason, short.
    Failed(String),
}

/// Reads one IPC frame's JSON for the `READY` dispatch
/// (`{"cmd":"DISPATCH","evt":"READY","data":{"user":{"id":".."}}}`).
#[must_use]
pub fn parse_ready(json: &str) -> ReadyFrame {
    let Some(v) = parse_json(json) else {
        return ReadyFrame::Other;
    };
    let data = v.get("data");
    match v.get("evt").and_then(Json::as_str) {
        Some("ERROR") => {
            let msg = data
                .and_then(|d| d.get("message"))
                .and_then(Json::as_str)
                .unwrap_or("Discord refused");
            ReadyFrame::Failed(format!("Discord said: {}", clean_reason(msg)))
        }
        Some("READY") if v.get("cmd").and_then(Json::as_str) == Some("DISPATCH") => {
            match data
                .and_then(|d| d.get("user"))
                .and_then(|u| u.get("id"))
                .and_then(Json::as_str)
            {
                Some(id) if valid_user_id(id) => ReadyFrame::User(id.to_owned()),
                Some(_) => {
                    ReadyFrame::Failed("the Discord app sent an unusable user id".to_owned())
                }
                None => ReadyFrame::Failed("the Discord app sent no user (logged out?)".to_owned()),
            }
        }
        _ => ReadyFrame::Other,
    }
}

fn clean_reason(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_REASON_CHARS)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The flow (background thread).

/// Takes the player's Discord user id from the running Discord app on its own thread (no
/// prompt); on failure logs once. Nothing is shown to the player.
pub fn start_app(client_id: String, generation: u64) {
    let spawned = std::thread::Builder::new()
        .name("am-discord-app".to_owned())
        .spawn(move || {
            americasm_hook::ffi_guard("discord_identity::app", (), || {
                run_app(&client_id, generation);
            });
        });
    if spawned.is_err() {
        crate::player_identity::log("discord: could not start its thread");
    }
}

fn run_app(client_id: &str, generation: u64) {
    use crate::player_identity::{EVENT_DISCORD_APP, log, queue_send};
    use americasm_scripting::ScriptValue;
    match user_from_ready(client_id, generation) {
        Ok(Some(user_id)) => {
            if queue_send(
                generation,
                EVENT_DISCORD_APP,
                vec![ScriptValue::Str(user_id)],
            ) {
                log("discord: the Discord app gave the account, sending");
            }
        }
        // The session ended meanwhile.
        Ok(None) => {}
        Err(reason) => log(&format!(
            "discord: no account from the Discord app: {reason}"
        )),
    }
}

/// The user id from the `READY` dispatch; `Ok(None)` when the session ended while waiting.
/// The connection is dropped (closed) on return.
fn user_from_ready(client_id: &str, generation: u64) -> Result<Option<String>, String> {
    use crate::discord_ipc::{DiscordIpcClient, DiscordIpcError, IpcOpcode};
    use std::time::Instant;
    let (mut ipc, mut pending) =
        DiscordIpcClient::connect_with_first_frame(client_id).map_err(|e| match e {
            DiscordIpcError::PipeUnavailable => "the Discord app is not running".to_owned(),
            other => format!("could not reach the Discord app ({other:?})"),
        })?;
    let deadline = Instant::now() + APP_WAIT;
    while Instant::now() < deadline {
        if !crate::player_identity::is_current(generation) || crate::runtime::is_detaching() {
            return Ok(None);
        }
        let frame = match pending.take() {
            Some(f) => Ok(Some(f)),
            None => ipc.poll_frame(),
        };
        match frame {
            Ok(Some((IpcOpcode::Frame, text))) => match parse_ready(&text) {
                ReadyFrame::User(id) => return Ok(Some(id)),
                ReadyFrame::Failed(why) => return Err(why),
                ReadyFrame::Other => {}
            },
            Ok(Some((IpcOpcode::Close, text))) => return Err(close_reason(&text)),
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("the Discord app closed the connection ({e:?})")),
        }
    }
    Err("no READY from the Discord app within 15 seconds".to_owned())
}

// ---------------------------------------------------------------------------------------------
// A small JSON reader for Discord's IPC answers (no dependency).

/// A parsed JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// The member `key` of an object.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Obj(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// Parses a whole JSON text (nesting limited to 32 levels).
#[must_use]
pub fn parse_json(text: &str) -> Option<Json> {
    let mut p = JsonParser {
        b: text.as_bytes(),
        i: 0,
    };
    let v = p.value(0)?;
    p.ws();
    (p.i == p.b.len()).then_some(v)
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self
            .b
            .get(self.i)
            .is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.i += 1;
        }
    }

    fn eat(&mut self, lit: &[u8]) -> bool {
        if self.b[self.i..].starts_with(lit) {
            self.i += lit.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: u8) -> Option<Json> {
        if depth > 32 {
            return None;
        }
        self.ws();
        match *self.b.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut members = Vec::new();
                self.ws();
                if self.eat(b"}") {
                    return Some(Json::Obj(members));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(b":") {
                        return None;
                    }
                    let v = self.value(depth + 1)?;
                    members.push((k, v));
                    self.ws();
                    if self.eat(b"}") {
                        return Some(Json::Obj(members));
                    }
                    if !self.eat(b",") {
                        return None;
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b"]") {
                    return Some(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat(b"]") {
                        return Some(Json::Arr(items));
                    }
                    if !self.eat(b",") {
                        return None;
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.eat(b"true").then_some(Json::Bool(true)),
            b'f' => self.eat(b"false").then_some(Json::Bool(false)),
            b'n' => self.eat(b"null").then_some(Json::Null),
            _ => {
                let start = self.i;
                while self
                    .b
                    .get(self.i)
                    .is_some_and(|c| matches!(c, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'))
                {
                    self.i += 1;
                }
                std::str::from_utf8(&self.b[start..self.i])
                    .ok()?
                    .parse()
                    .ok()
                    .map(Json::Num)
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
        self.i += 4;
        u32::from_str_radix(h, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat(b"\"") {
            return None;
        }
        let mut out = Vec::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) && self.eat(b"\\u") {
                                let lo = self.hex4()?;
                                0x10000 + ((hi - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF)
                            } else {
                                hi
                            };
                            char::from_u32(cp).unwrap_or('\u{FFFD}')
                        }
                        _ => return None,
                    };
                    let mut tmp = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                }
                c if c < 0x20 => return None,
                c => out.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY_OK: &str = r#"{"cmd":"DISPATCH","data":{"v":1,"config":{"cdn_host":"cdn.example","api_endpoint":"//discord.com/api","environment":"production"},"user":{"id":"123456789012345678","username":"someone","discriminator":"0","global_name":"Some One","avatar":null,"bot":false,"flags":0,"premium_type":0}},"evt":"READY","nonce":null}"#;

    #[test]
    fn ready_with_user_gives_the_id() {
        assert_eq!(
            parse_ready(READY_OK),
            ReadyFrame::User("123456789012345678".into())
        );
        let twenty =
            r#"{"cmd":"DISPATCH","evt":"READY","data":{"user":{"id":"12345678901234567890"}}}"#;
        assert_eq!(
            parse_ready(twenty),
            ReadyFrame::User("12345678901234567890".into())
        );
    }

    #[test]
    fn ready_without_user_or_with_bad_id_fails() {
        let no_user = r#"{"cmd":"DISPATCH","data":{"v":1,"config":{}},"evt":"READY","nonce":null}"#;
        assert!(matches!(parse_ready(no_user), ReadyFrame::Failed(_)));
        let no_data = r#"{"cmd":"DISPATCH","evt":"READY","nonce":null}"#;
        assert!(matches!(parse_ready(no_data), ReadyFrame::Failed(_)));
        for bad in [
            r#""1234567890123456""#,
            r#""123456789012345678901""#,
            r#""12345678901234567a""#,
            r#""""#,
            "123456789012345678",
            "null",
        ] {
            let j =
                format!(r#"{{"cmd":"DISPATCH","evt":"READY","data":{{"user":{{"id":{bad}}}}}}}"#);
            assert!(matches!(parse_ready(&j), ReadyFrame::Failed(_)), "{j}");
        }
        assert!(valid_user_id("12345678901234567"));
        assert!(!valid_user_id("1234567890123456"));
    }

    #[test]
    fn other_frames_keep_waiting_and_error_stops() {
        let other_evt = r#"{"cmd":"DISPATCH","data":{"user":{"id":"123456789012345678"}},"evt":"ACTIVITY_JOIN","nonce":null}"#;
        assert_eq!(parse_ready(other_evt), ReadyFrame::Other);
        let not_dispatch = r#"{"cmd":"AUTHORIZE","data":{"user":{"id":"123456789012345678"}},"evt":"READY","nonce":"x"}"#;
        assert_eq!(parse_ready(not_dispatch), ReadyFrame::Other);
        assert_eq!(parse_ready("not json"), ReadyFrame::Other);
        assert_eq!(parse_ready(""), ReadyFrame::Other);
        let err = r#"{"cmd":"DISPATCH","data":{"code":4000,"message":"Invalid Client ID\n"},"evt":"ERROR","nonce":null}"#;
        assert_eq!(
            parse_ready(err),
            ReadyFrame::Failed("Discord said: Invalid Client ID".into())
        );
        // A close frame (opcode 2) carries only code and message: not READY.
        let close = r#"{"code":4000,"message":"Invalid Client ID"}"#;
        assert_eq!(parse_ready(close), ReadyFrame::Other);
        assert_eq!(
            close_reason(close),
            "the Discord app closed the connection: Invalid Client ID"
        );
    }

    #[test]
    fn close_frame_reason() {
        assert_eq!(
            close_reason(r#"{"code":4000,"message":"Invalid Client ID"}"#),
            "the Discord app closed the connection: Invalid Client ID"
        );
        assert_eq!(close_reason("{}"), "the Discord app closed the connection");
    }

    #[test]
    fn json_reader_handles_escapes_nesting_and_rejects_junk() {
        let v = parse_json(r#" {"a":[1,-2.5e3,true,false,null],"s":"x\"\\\/\u00e9\ud83d\ude00"} "#)
            .unwrap();
        assert_eq!(
            v.get("s").and_then(Json::as_str),
            Some("x\"\\/\u{e9}\u{1F600}")
        );
        assert_eq!(
            v.get("a"),
            Some(&Json::Arr(vec![
                Json::Num(1.0),
                Json::Num(-2500.0),
                Json::Bool(true),
                Json::Bool(false),
                Json::Null
            ]))
        );
        for bad in [
            "",
            "{",
            r#"{"a"}"#,
            r#"{"a":1,}"#,
            "[1 2]",
            "\"a\nb\"",
            "{} x",
        ] {
            assert_eq!(parse_json(bad), None, "{bad:?}");
        }
        assert_eq!(parse_json(&"[".repeat(100)), None, "nesting limit");
    }
}

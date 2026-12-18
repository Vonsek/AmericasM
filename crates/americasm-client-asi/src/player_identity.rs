//! Shows the server which Steam and Discord accounts the player uses, when the server asks.
//!
//! The server asks through two replicated convars: [`CONVAR_STEAM`] (`"true"` when it can check
//! Steam tickets) and [`CONVAR_DISCORD`] (`app:<id>`, the AmericasM Discord application id). Each
//! flow starts at most once per server session and is forgotten on disconnect ([`reset`]):
//!
//! - Steam: a login ticket from the running Steam client ([`crate::steam_identity`]), sent as
//!   [`EVENT_STEAM`]. The server checks it with Steam and answers with [`EVENT_RESULT`].
//! - Discord: the user id comes from the running Discord app's `READY` message
//!   ([`crate::discord_identity::start_app`]) and goes out as [`EVENT_DISCORD_APP`]; no prompt,
//!   no browser.
//!
//! Background threads never touch the connection: they put their event in a queue tagged with
//! the session it belongs to, and the in-world tick ([`tick`]) sends what is still current.
//! Nothing secret is read from disk and no token is ever sent.

use americasm_proto::ClientTransport;
use americasm_proto::state_bag::{BagTarget, BagValue};
use americasm_scripting::ScriptValue;
use std::sync::Mutex;

/// Client -> server: `[Str(ticket_hex)]`.
pub const EVENT_STEAM: &str = "__americasm:identity:steam";
/// Client -> server: `[Str(user_id)]` from the Discord app's `READY`.
pub const EVENT_DISCORD_APP: &str = "__americasm:identity:discord_app";
/// Server -> client: `[Str(kind), Bool(ok), Str(message)]`, kind `"steam"` or `"discord"`.
pub const EVENT_RESULT: &str = "__americasm:identity:result";
/// Replicated convar: `"true"` when the server checks Steam tickets.
pub const CONVAR_STEAM: &str = "__convar:identity_steam";
/// Replicated convar: `app:<id>` (the Discord application id) when the server reads Discord
/// accounts; anything else is off.
pub const CONVAR_DISCORD: &str = "__convar:identity_discord";
/// Times a Steam ticket is sent again when the server answers `ok=false` with `"retry: .."`.
pub const MAX_STEAM_RETRIES: u8 = 2;
/// How the server's answer starts when it asks for a fresh Steam ticket (`"retry: <why>"`).
pub const RETRY_PREFIX: &str = "retry";
/// Longest server message kept for the log and the chat line.
const MAX_MESSAGE_CHARS: usize = 160;

/// Whether the server checks Steam tickets: the convar is exactly `"true"` (or a true bool).
#[must_use]
pub fn steam_wanted(value: Option<&BagValue>) -> bool {
    match value {
        Some(BagValue::Str(s)) => s.trim() == "true",
        Some(BagValue::Bool(b)) => *b,
        _ => false,
    }
}

/// Prefix of [`CONVAR_DISCORD`] before the application id.
pub const APP_PREFIX: &str = "app:";

/// The Discord application id from [`CONVAR_DISCORD`]: `app:<17-20 digits>`, anything else off.
#[must_use]
pub fn discord_app_id(value: Option<&BagValue>) -> Option<String> {
    let Some(BagValue::Str(s)) = value else {
        return None;
    };
    let id = s.trim().strip_prefix(APP_PREFIX)?.trim();
    ((17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_owned())
}

/// What to start after a look at the convars.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Starts {
    pub steam: bool,
    pub discord: Option<String>,
}

/// What to do with the Steam ticket after the server's answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SteamNext {
    /// The server accepted it: cancel the ticket.
    Accepted,
    /// Make a fresh ticket and send it again (retry number, from 1).
    Retry(u8),
    /// Final failure: cancel the ticket.
    Failed,
    /// No ticket was sent this session or the answer came already: nothing to do.
    Ignored,
}

/// One server session's identity flows: each starts once; Steam is retried at most
/// [`MAX_STEAM_RETRIES`] times.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IdentitySession {
    steam_started: bool,
    steam_finished: bool,
    steam_retries: u8,
    discord_started: bool,
}

impl IdentitySession {
    /// Starts each flow the first time the server asks for it.
    pub fn observe(&mut self, steam: bool, discord: Option<&str>) -> Starts {
        let mut out = Starts::default();
        if steam && !self.steam_started {
            self.steam_started = true;
            out.steam = true;
        }
        if let Some(id) = discord
            && !self.discord_started
        {
            self.discord_started = true;
            out.discord = Some(id.to_owned());
        }
        out
    }

    /// The server's answer about the Steam ticket.
    pub fn on_steam_result(&mut self, ok: bool, message: &str) -> SteamNext {
        if !self.steam_started || self.steam_finished {
            return SteamNext::Ignored;
        }
        if ok {
            self.steam_finished = true;
            return SteamNext::Accepted;
        }
        if is_retry(message) && self.steam_retries < MAX_STEAM_RETRIES {
            self.steam_retries += 1;
            return SteamNext::Retry(self.steam_retries);
        }
        self.steam_finished = true;
        SteamNext::Failed
    }
}

/// Whether a failed Steam answer asks for a fresh ticket (`"retry"` or `"retry: <why>"`).
#[must_use]
pub fn is_retry(message: &str) -> bool {
    let m = message.trim_start();
    m.strip_prefix(RETRY_PREFIX)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with(' '))
}

/// A decoded [`EVENT_RESULT`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdentityResult {
    pub kind: String,
    pub ok: bool,
    pub message: String,
}

/// Decodes [`EVENT_RESULT`] args; the message loses control characters and is cut short.
#[must_use]
pub fn parse_result(args: &[ScriptValue]) -> Option<IdentityResult> {
    let kind = match args.first()? {
        ScriptValue::Str(s) if s == "steam" || s == "discord" => s.clone(),
        _ => return None,
    };
    let ok = match args.get(1)? {
        ScriptValue::Bool(b) => *b,
        _ => return None,
    };
    let message = match args.get(2) {
        Some(ScriptValue::Str(s)) => clean_message(s),
        _ => String::new(),
    };
    Some(IdentityResult { kind, ok, message })
}

/// Control characters dropped, at most [`MAX_MESSAGE_CHARS`] characters.
#[must_use]
pub fn clean_message(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_MESSAGE_CHARS)
        .collect()
}

/// The session state shared with the background threads.
struct Shared {
    /// Bumped on every [`reset`]; work of an older session is dropped.
    generation: u64,
    session: IdentitySession,
    outbox: Vec<(u64, &'static str, Vec<ScriptValue>)>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    generation: 1,
    session: IdentitySession {
        steam_started: false,
        steam_finished: false,
        steam_retries: 0,
        discord_started: false,
    },
    outbox: Vec::new(),
});

pub(crate) fn log(detail: &str) {
    crate::diag_log::log("player_identity", detail);
}

/// Whether `generation` is still the current server session.
pub(crate) fn is_current(generation: u64) -> bool {
    SHARED.lock().is_ok_and(|s| s.generation == generation)
}

/// Queues an event for the server; dropped (and `false`) when its session has ended.
pub(crate) fn queue_send(generation: u64, name: &'static str, args: Vec<ScriptValue>) -> bool {
    let Ok(mut s) = SHARED.lock() else {
        return false;
    };
    if s.generation != generation {
        return false;
    }
    s.outbox.push((generation, name, args));
    true
}

/// In-world tick: reads the convars, starts what the server asks for (once per session) and
/// sends the queued events of this session.
pub fn tick(transport: &mut ClientTransport) {
    let bags = transport.state_bags();
    let steam = steam_wanted(bags.get(BagTarget::Global, CONVAR_STEAM));
    let discord = discord_app_id(bags.get(BagTarget::Global, CONVAR_DISCORD));
    let (starts, generation, outbox) = {
        let Ok(mut s) = SHARED.lock() else {
            return;
        };
        let starts = s.session.observe(steam, discord.as_deref());
        let generation = s.generation;
        let outbox: Vec<_> = s
            .outbox
            .drain(..)
            .filter(|(g, _, _)| *g == generation)
            .map(|(_, name, args)| (name, args))
            .collect();
        (starts, generation, outbox)
    };
    if starts.steam {
        log("steam: the server asks for a Steam ticket");
        crate::steam_identity::request(generation, 0);
    }
    if let Some(id) = starts.discord {
        log("discord: the server reads the Discord account from the Discord app; asking it");
        crate::discord_identity::start_app(id, generation);
    }
    for (name, args) in outbox {
        let sent = americasm_scripting::encode_script_args(&args)
            .map_err(|e| e.to_string())
            .and_then(|p| {
                transport
                    .send_net_event(name, &p)
                    .map_err(|e| format!("{e:?}"))
            });
        match sent {
            Ok(()) => log(&format!("sent {name}")),
            Err(e) => log(&format!("could not send {name}: {e}")),
        }
    }
}

/// The server's [`EVENT_RESULT`].
pub fn handle_result(args: &[ScriptValue]) {
    let Some(r) = parse_result(args) else {
        log("result: malformed, ignored");
        return;
    };
    log(&format!(
        "result kind={} ok={} message={}",
        r.kind, r.ok, r.message
    ));
    if r.kind == "steam" {
        let (next, generation) = match SHARED.lock() {
            Ok(mut s) => (s.session.on_steam_result(r.ok, &r.message), s.generation),
            Err(_) => return,
        };
        match next {
            SteamNext::Accepted | SteamNext::Failed => crate::steam_identity::cancel(),
            SteamNext::Retry(n) => {
                log(&format!("steam: retry {n} of {MAX_STEAM_RETRIES}"));
                crate::steam_identity::request(generation, n);
            }
            SteamNext::Ignored => {}
        }
    }
}

/// Forgets the session (disconnect, new connection): flows may start again, queued events and
/// Steam tickets of the old session are dropped.
pub fn reset() {
    if let Ok(mut s) = SHARED.lock() {
        s.generation = s.generation.wrapping_add(1);
        s.session = IdentitySession::default();
        s.outbox.clear();
    }
    crate::steam_identity::cancel();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_convar_is_on_only_for_true() {
        assert!(steam_wanted(Some(&BagValue::Str("true".into()))));
        assert!(steam_wanted(Some(&BagValue::Str(" true ".into()))));
        assert!(steam_wanted(Some(&BagValue::Bool(true))));
        assert!(!steam_wanted(None));
        assert!(!steam_wanted(Some(&BagValue::Bool(false))));
        for other in ["", "false", "1", "yes", "TRUE!", "on"] {
            assert!(!steam_wanted(Some(&BagValue::Str(other.into()))), "{other}");
        }
        assert!(!steam_wanted(Some(&BagValue::Int(1))));
    }

    #[test]
    fn discord_convar_is_app_id_only() {
        let m = |v: &str| discord_app_id(Some(&BagValue::Str(v.into())));
        assert_eq!(
            m("app:123456789012345678").as_deref(),
            Some("123456789012345678")
        );
        assert_eq!(
            m(" app: 12345678901234567 ").as_deref(),
            Some("12345678901234567")
        );
        assert_eq!(
            m("app:12345678901234567890").as_deref(),
            Some("12345678901234567890")
        );
        for off in [
            "123456789012345678",
            "app:",
            "app:1234567890123456",
            "app:123456789012345678901",
            "app:12345678901234567a",
            "APP:123456789012345678",
            "app123456789012345678",
            "web:123456789012345678",
            "app:app:123456789012345678",
            "",
        ] {
            assert_eq!(m(off), None, "{off}");
        }
        assert_eq!(discord_app_id(None), None);
        assert_eq!(
            discord_app_id(Some(&BagValue::Int(123_456_789_012_345_678))),
            None
        );
        assert_eq!(discord_app_id(Some(&BagValue::Bool(true))), None);
    }

    #[test]
    fn discord_starts_once_per_session_and_again_after_reset() {
        let app = discord_app_id(Some(&BagValue::Str("app:123456789012345678".into())));
        let id = app.as_deref();
        let mut s = IdentitySession::default();
        assert_eq!(
            s.observe(false, id).discord.as_deref(),
            Some("123456789012345678")
        );
        assert_eq!(s.observe(false, id), Starts::default());
        // Another id later in the same session does not start a second flow.
        assert_eq!(
            s.observe(false, Some("12345678901234567")),
            Starts::default()
        );
        s = IdentitySession::default();
        assert!(s.observe(false, id).discord.is_some());
    }

    #[test]
    fn each_flow_starts_once_per_session_and_again_after_reset() {
        let mut s = IdentitySession::default();
        assert_eq!(s.observe(false, None), Starts::default());
        let first = s.observe(true, Some("12345678901234567"));
        assert!(first.steam);
        assert_eq!(first.discord.as_deref(), Some("12345678901234567"));
        assert_eq!(
            s.observe(true, Some("12345678901234567")),
            Starts::default()
        );
        // A convar that shows up later still starts its flow, once.
        let mut late = IdentitySession::default();
        assert_eq!(late.observe(false, None), Starts::default());
        assert!(late.observe(true, None).steam);
        assert!(!late.observe(true, None).steam);
        // A new session (reset) starts both again.
        s = IdentitySession::default();
        let again = s.observe(true, Some("12345678901234567"));
        assert!(again.steam && again.discord.is_some());
    }

    #[test]
    fn steam_retries_at_most_twice_then_fails() {
        let mut s = IdentitySession::default();
        assert_eq!(
            s.on_steam_result(false, "retry"),
            SteamNext::Ignored,
            "nothing sent yet"
        );
        s.observe(true, None);
        assert_eq!(
            s.on_steam_result(false, "retry: not valid yet"),
            SteamNext::Retry(1)
        );
        assert_eq!(s.on_steam_result(false, " retry "), SteamNext::Retry(2));
        assert_eq!(s.on_steam_result(false, "retry: again"), SteamNext::Failed);
        assert_eq!(
            s.on_steam_result(true, ""),
            SteamNext::Ignored,
            "already finished"
        );
    }

    #[test]
    fn steam_ok_or_other_failure_is_final() {
        let mut s = IdentitySession::default();
        s.observe(true, None);
        assert_eq!(s.on_steam_result(true, "ok"), SteamNext::Accepted);
        assert_eq!(s.on_steam_result(false, "retry"), SteamNext::Ignored);
        let mut f = IdentitySession::default();
        f.observe(true, None);
        assert_eq!(
            f.on_steam_result(false, "rejected: invalid ticket"),
            SteamNext::Failed
        );
        assert_eq!(f.on_steam_result(false, "retry"), SteamNext::Ignored);
    }

    #[test]
    fn retry_answers_are_recognised() {
        assert!(is_retry("retry"));
        assert!(is_retry("retry: Ticket not valid yet"));
        assert!(is_retry(" retry "));
        assert!(!is_retry("retrying"));
        assert!(!is_retry("rejected: retry later"));
        assert!(!is_retry("unavailable: timeout"));
        assert!(!is_retry(""));
    }

    #[test]
    fn result_args_are_checked() {
        let args = |k: &str, ok: bool, m: &str| {
            vec![
                ScriptValue::Str(k.into()),
                ScriptValue::Bool(ok),
                ScriptValue::Str(m.into()),
            ]
        };
        assert_eq!(
            parse_result(&args("steam", true, "fine")),
            Some(IdentityResult {
                kind: "steam".into(),
                ok: true,
                message: "fine".into()
            })
        );
        assert_eq!(
            parse_result(&args("discord", false, "bad\ncode\u{7}")).map(|r| r.message),
            Some("badcode".into())
        );
        assert_eq!(parse_result(&args("other", true, "")), None);
        assert_eq!(parse_result(&[ScriptValue::Str("steam".into())]), None);
        assert_eq!(
            parse_result(&[ScriptValue::Str("steam".into()), ScriptValue::Int(1)]),
            None
        );
        let long = "x".repeat(500);
        assert_eq!(
            parse_result(&args("steam", false, &long))
                .unwrap()
                .message
                .len(),
            MAX_MESSAGE_CHARS
        );
        assert_eq!(
            parse_result(&[ScriptValue::Str("steam".into()), ScriptValue::Bool(true)])
                .unwrap()
                .message,
            ""
        );
    }
}

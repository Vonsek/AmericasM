//! Client Lua natives for the player's Discord Rich Presence.
//!
//! `SetDiscordAppId`, `SetRichPresence`, `SetDiscordRichPresenceAsset`,
//! `SetDiscordRichPresenceAssetText`, `SetDiscordRichPresenceAssetSmall`,
//! `SetDiscordRichPresenceAssetSmallText` and `SetDiscordRichPresenceAction`. Each call queues a
//! change; the client checks lengths and URLs, keeps Streamer Mode redaction, and sends the
//! presence to Discord at most every few seconds.

use std::sync::Arc;

use americasm_scripting::{ClientWorldOp, DiscordPresenceOp};
use mlua::{Lua, Table, Value};

use crate::{LockRecover, LuaScriptRuntime, MAX_PENDING_OPS};

/// Longest text a call queues (bytes); the client trims further to what Discord shows.
const MAX_ARG_BYTES: usize = 512;

/// A script value as presence text: strings and numbers as Lua prints them, `nil` as empty.
fn text_arg(raw: &Value) -> Option<String> {
    let mut text = match raw {
        Value::Nil => String::new(),
        Value::String(s) => s.to_str().ok()?.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) if n.is_finite() => n.to_string(),
        _ => return None,
    };
    if text.len() > MAX_ARG_BYTES {
        let mut end = MAX_ARG_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Some(text)
}

/// A Discord application id: digits only, given as an integer, a whole number or a string.
fn app_id_arg(raw: &Value) -> Option<String> {
    let id = match raw {
        Value::Integer(i) if *i > 0 => i.to_string(),
        Value::Number(n) if n.is_finite() && *n > 0.0 && n.fract() == 0.0 => format!("{n:.0}"),
        Value::String(s) => s.to_str().ok()?.trim().to_string(),
        _ => return None,
    };
    (!id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

impl LuaScriptRuntime {
    pub(crate) fn install_discord_presence(
        &self,
        globals: &Table,
        lua: &Lua,
        res_arc: &Arc<str>,
    ) -> mlua::Result<()> {
        let queue = {
            let bridge = self.bridge.clone();
            let res = Arc::clone(res_arc);
            move |op: DiscordPresenceOp| {
                let mut br = bridge.lock_recover();
                if br.client_world_ops.len() >= MAX_PENDING_OPS {
                    return false;
                }
                br.client_world_ops
                    .push((Arc::clone(&res), ClientWorldOp::DiscordPresence(op)));
                true
            }
        };
        {
            let queue = queue.clone();
            globals.set(
                "SetDiscordAppId",
                lua.create_function(move |_, raw: Value| {
                    Ok(app_id_arg(&raw).is_some_and(|id| queue(DiscordPresenceOp::AppId(id))))
                })?,
            )?;
        }
        let text_natives: [(&str, fn(String) -> DiscordPresenceOp); 5] = [
            ("SetRichPresence", DiscordPresenceOp::Text),
            ("SetDiscordRichPresenceAsset", DiscordPresenceOp::LargeImage),
            (
                "SetDiscordRichPresenceAssetText",
                DiscordPresenceOp::LargeText,
            ),
            (
                "SetDiscordRichPresenceAssetSmall",
                DiscordPresenceOp::SmallImage,
            ),
            (
                "SetDiscordRichPresenceAssetSmallText",
                DiscordPresenceOp::SmallText,
            ),
        ];
        for (name, make) in text_natives {
            let queue = queue.clone();
            globals.set(
                name,
                lua.create_function(move |_, raw: Value| {
                    Ok(text_arg(&raw).is_some_and(|text| queue(make(text))))
                })?,
            )?;
        }
        globals.set(
            "SetDiscordRichPresenceAction",
            lua.create_function(move |_, (index, label, url): (Value, Value, Value)| {
                let index = match index {
                    Value::Integer(i @ 0..=1) => i as u8,
                    Value::Number(n) if n == 0.0 || n == 1.0 => n as u8,
                    _ => return Ok(false),
                };
                let (Some(label), Some(url)) = (text_arg(&label), text_arg(&url)) else {
                    return Ok(false);
                };
                Ok(queue(DiscordPresenceOp::Button { index, label, url }))
            })?,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_ids_are_digits_from_any_lua_form() {
        let lua = Lua::new();
        let s = |v: &str| Value::String(lua.create_string(v).unwrap());
        assert_eq!(
            app_id_arg(&Value::Integer(1_181_000_000_000_000_001)).as_deref(),
            Some("1181000000000000001")
        );
        assert_eq!(
            app_id_arg(&s(" 1181000000000000001 ")).as_deref(),
            Some("1181000000000000001")
        );
        assert_eq!(
            app_id_arg(&Value::Number(12345.0)).as_deref(),
            Some("12345")
        );
        assert_eq!(app_id_arg(&s("YourApplicationIDHere")), None);
        assert_eq!(app_id_arg(&Value::Nil), None);
        assert_eq!(app_id_arg(&Value::Integer(-5)), None);
        assert_eq!(app_id_arg(&Value::Number(1.5)), None);
    }

    #[test]
    fn text_takes_strings_and_numbers_and_caps_the_length() {
        let lua = Lua::new();
        let s = |v: &str| Value::String(lua.create_string(v).unwrap());
        assert_eq!(text_arg(&s("Jake [12]")).as_deref(), Some("Jake [12]"));
        assert_eq!(text_arg(&Value::Integer(12)).as_deref(), Some("12"));
        assert_eq!(text_arg(&Value::Nil).as_deref(), Some(""));
        assert_eq!(text_arg(&Value::Boolean(true)), None);
        assert_eq!(
            text_arg(&s(&"é".repeat(400))).map(|t| t.len()),
            Some(MAX_ARG_BYTES)
        );
    }
}

//! The built-in chat's script API. While the server's `defaultchat` setting is on and no
//! resource named `chat` runs, `exports.chat:<name>(...)` reaches the functions in
//! `chat_builtin.lua` instead of failing: `addMessage`, `registerMessageHook` and
//! `registerMode` on the server, `addMessage`, `addSuggestion` and friends on the client.
//!
//! Message hooks run while the server relays a typed message: the server puts the message in
//! [`ChatShared`] with [`LuaScriptRuntime::begin_chat_hook`](crate::LuaScriptRuntime::begin_chat_hook),
//! dispatches [`CHAT_HOOK_EVENT`], and every hook reads and changes that one message in turn.

use crate::convert::{lua_to_script_value, script_to_lua_value};
use americasm_scripting::{ScriptSide, ScriptValue};
use mlua::{Function, Lua, Table, Value};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The resource name scripts use for the chat (`exports.chat`, `exports["chat"]`).
pub const CHAT_RESOURCE: &str = "chat";
/// Dispatched by the server for each typed message while message hooks may change it.
pub const CHAT_HOOK_EVENT: &str = "__americasm:chat:hook";

const REGISTRY_KEY: &str = "americasm.chat.builtin";
const BUILTIN_LUA: &str = include_str!("chat_builtin.lua");

/// What the message hooks did with a typed message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatHookOutcome {
    /// The message after the hooks (`{ args = {...}, color = ..., ... }`).
    pub message: ScriptValue,
    /// Where a hook sent it: a player id or a list of ids; `None` means everyone.
    pub routing: Option<ScriptValue>,
    /// A hook dropped the message.
    pub canceled: bool,
}

#[derive(Default)]
struct HookState {
    active: bool,
    outcome: ChatHookOutcome,
}

/// Shared by every resource state of one runtime.
pub struct ChatShared {
    enabled: AtomicBool,
    hook: Mutex<HookState>,
}

impl Default for ChatShared {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            hook: Mutex::new(HookState::default()),
        }
    }
}

impl ChatShared {
    pub(crate) fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn hook(&self) -> std::sync::MutexGuard<'_, HookState> {
        self.hook.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin_hook(&self, message: ScriptValue) {
        *self.hook() = HookState {
            active: true,
            outcome: ChatHookOutcome {
                message,
                routing: None,
                canceled: false,
            },
        };
    }

    pub(crate) fn finish_hook(&self) -> ChatHookOutcome {
        std::mem::take(&mut *self.hook()).outcome
    }
}

/// The built-in `exports.chat` function `name`, or `None` when the built-in chat is off or has
/// no such export.
pub(crate) fn builtin_export(
    lua: &Lua,
    side: ScriptSide,
    shared: &std::sync::Arc<ChatShared>,
    name: &str,
) -> mlua::Result<Option<Function>> {
    if !shared.enabled() {
        return Ok(None);
    }
    let api = match lua.named_registry_value::<Option<Table>>(REGISTRY_KEY)? {
        Some(api) => api,
        None => {
            let get_shared = std::sync::Arc::clone(shared);
            let state_get = lua.create_function(move |lua, ()| {
                let st = get_shared.hook();
                if !st.active || st.outcome.canceled {
                    return Ok((Value::Nil, Value::Nil));
                }
                let routing = match &st.outcome.routing {
                    Some(r) => script_to_lua_value(lua, r)?,
                    None => Value::Nil,
                };
                Ok((script_to_lua_value(lua, &st.outcome.message)?, routing))
            })?;
            let set_shared = std::sync::Arc::clone(shared);
            let state_set =
                lua.create_function(move |_, (message, routing, canceled): (Value, Value, bool)| {
                    let message = lua_to_script_value(message, 0)?;
                    let routing = match routing {
                        Value::Nil => None,
                        other => Some(lua_to_script_value(other, 0)?),
                    };
                    let mut st = set_shared.hook();
                    if st.active && !st.outcome.canceled {
                        st.outcome.message = message;
                        st.outcome.routing = routing;
                        st.outcome.canceled = canceled;
                    }
                    Ok(())
                })?;
            let side_name = match side {
                ScriptSide::Server => "server",
                ScriptSide::Client => "client",
            };
            let api: Table = lua
                .load(BUILTIN_LUA)
                .set_name("=chat")
                .call((side_name, state_get, state_set))?;
            lua.set_named_registry_value(REGISTRY_KEY, &api)?;
            api
        }
    };
    api.get::<Option<Function>>(name)
}

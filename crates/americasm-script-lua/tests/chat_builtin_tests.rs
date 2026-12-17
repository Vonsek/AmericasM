//! The built-in chat's `exports.chat` (used while no resource named `chat` runs).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use americasm_proto::{EventTarget, PlayerId};
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::chat_lua::CHAT_HOOK_EVENT;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue,
};

fn config() -> LuaSandboxConfig {
    LuaSandboxConfig {
        warn_budget_us: 200_000,
        hard_budget_us: 2_000_000,
        ..LuaSandboxConfig::default()
    }
}

fn resource(side: &str, name: &str, lua: &str) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "americasm_chat_builtin_{name}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join(side)).unwrap();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n\n[scripts]\n{side} = [\"{side}/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join(side).join("main.lua"), lua).unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    (dir, bundle)
}

fn event(name: &str, source: Option<PlayerId>, args: Vec<ScriptValue>) -> ScriptEvent {
    ScriptEvent {
        name: name.to_owned(),
        source,
        args,
    }
}

fn s(text: &str) -> ScriptValue {
    ScriptValue::Str(text.to_owned())
}

fn typed(author: &str, text: &str) -> ScriptValue {
    ScriptValue::Map(BTreeMap::from([(
        "args".to_owned(),
        ScriptValue::Array(vec![s(author), s(text)]),
    )]))
}

fn chat_lines(host: &InMemoryHostApi) -> Vec<(EventTarget, Vec<ScriptValue>)> {
    host.drain_outbound_events()
        .into_iter()
        .filter_map(|e| match e {
            OutboundEvent::Client {
                name, target, args, ..
            } if name == "chat:addMessage" => Some((target, args)),
            _ => None,
        })
        .collect()
}

fn logs(host: &InMemoryHostApi) -> Vec<String> {
    host.drain_logs().into_iter().map(|(_, m)| m).collect()
}

const SENDER: &str = r#"
AddEventHandler("test:send", function()
    exports.chat:addMessage(-1, "^1hello")
    exports["chat"].addMessage(2, { args = { "Guide", "welcome" } })
end)
"#;

#[test]
fn server_add_message_sends_chat_add_message_to_the_target() {
    let (_d, sender) = resource("server", "sender", SENDER);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&sender, &host).unwrap();
    rt.dispatch_event(&event("test:send", None, vec![]), &host)
        .unwrap();
    let lines = chat_lines(&host);
    assert_eq!(lines.len(), 2, "{lines:?} {:?}", logs(&host));
    assert_eq!(lines[0].0, EventTarget::Broadcast);
    assert_eq!(
        lines[0].1,
        vec![ScriptValue::Map(BTreeMap::from([(
            "args".to_owned(),
            ScriptValue::Array(vec![s("^1hello")])
        )]))]
    );
    assert_eq!(lines[1].0, EventTarget::Player(PlayerId(2)));
    assert_eq!(lines[1].1, vec![typed("Guide", "welcome")]);
}

#[test]
fn with_the_built_in_chat_off_exports_chat_needs_a_chat_resource() {
    let (_d, sender) = resource("server", "sender", SENDER);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.set_builtin_chat(false);
    rt.load_resource(&sender, &host).unwrap();
    let err = rt
        .dispatch_event(&event("test:send", None, vec![]), &host)
        .unwrap_err();
    assert!(chat_lines(&host).is_empty());
    assert!(
        err.to_string().contains("'chat' is not loaded"),
        "the call fails as before: {err}"
    );
}

#[test]
fn a_resource_named_chat_keeps_its_own_exports() {
    let (_d1, chat) = resource(
        "server",
        "chat",
        r#"exports("addMessage", function(target, message) print("own chat " .. tostring(target)) end)"#,
    );
    let (_d2, sender) = resource("server", "sender", SENDER);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&chat, &host).unwrap();
    rt.load_resource(&sender, &host).unwrap();
    rt.dispatch_event(&event("test:send", None, vec![]), &host)
        .unwrap();
    assert!(chat_lines(&host).is_empty());
    let printed = logs(&host);
    assert!(printed.iter().any(|l| l.contains("own chat -1")), "{printed:?}");
    assert!(printed.iter().any(|l| l.contains("own chat 2")), "{printed:?}");
}

const HOOKS_A: &str = r#"
exports.chat:registerMessageHook(function(source, message, hook)
    if message.args[2] == "drop" then
        hook.cancel()
        return
    end
    if message.args[2] == "team" then
        hook.setRouting({ 4, 5 })
    end
    hook.updateMessage({ color = { 255, 0, 0 } })
end)
"#;

const HOOKS_B: &str = r#"
exports.chat:registerMessageHook(function(source, message, hook)
    message.args[2] = message.args[2] .. " (" .. tostring(source) .. ")"
end)
"#;

fn run_hooks(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, text: &str) -> americasm_script_lua::chat_lua::ChatHookOutcome {
    rt.begin_chat_hook(typed("Ann Lee", text));
    rt.dispatch_event_cancellable(
        &event(CHAT_HOOK_EVENT, None, vec![ScriptValue::Int(3)]),
        host,
    )
    .unwrap();
    rt.finish_chat_hook()
}

#[test]
fn message_hooks_change_route_and_drop_a_typed_message_in_turn() {
    let (_d1, a) = resource("server", "hooks_a", HOOKS_A);
    let (_d2, b) = resource("server", "hooks_b", HOOKS_B);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&a, &host).unwrap();
    rt.load_resource(&b, &host).unwrap();

    let out = run_hooks(&mut rt, &host, "hi");
    assert!(!out.canceled);
    assert_eq!(out.routing, None);
    let ScriptValue::Map(message) = &out.message else {
        panic!("{out:?}");
    };
    assert_eq!(
        message.get("args"),
        Some(&ScriptValue::Array(vec![s("Ann Lee"), s("hi (3)")])),
        "the second hook sees the first one's message"
    );
    assert_eq!(
        message.get("color"),
        Some(&ScriptValue::Array(vec![
            ScriptValue::Int(255),
            ScriptValue::Int(0),
            ScriptValue::Int(0)
        ]))
    );

    let routed = run_hooks(&mut rt, &host, "team");
    assert_eq!(
        routed.routing,
        Some(ScriptValue::Array(vec![ScriptValue::Int(4), ScriptValue::Int(5)]))
    );

    let dropped = run_hooks(&mut rt, &host, "drop");
    assert!(dropped.canceled);
}

#[test]
fn without_hooks_the_message_comes_back_unchanged() {
    let (_d, sender) = resource("server", "sender", SENDER);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&sender, &host).unwrap();
    let out = run_hooks(&mut rt, &host, "plain");
    assert_eq!(out.message, typed("Ann Lee", "plain"));
    assert_eq!(out.routing, None);
    assert!(!out.canceled);
}

#[test]
fn a_registered_mode_is_a_command_that_sends_through_its_callback() {
    let (_d, modes) = resource(
        "server",
        "modes",
        r#"
exports.chat:registerMode({
    name = "staff",
    displayName = "Staff",
    color = { 0, 200, 255 },
    cb = function(source, message, hook)
        hook.setRouting(7)
    end,
})
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&modes, &host).unwrap();
    let suggestion: Vec<_> = host
        .drain_outbound_events()
        .into_iter()
        .filter_map(|e| match e {
            OutboundEvent::Client { name, args, .. } if name == "chat:addSuggestion" => Some(args),
            _ => None,
        })
        .collect();
    assert_eq!(suggestion, vec![vec![s("/staff"), s("Staff")]]);

    let handled = rt
        .dispatch_command(
            PlayerId(3),
            "staff",
            &["need".to_owned(), "help".to_owned()],
            "/staff need help",
            &host,
        )
        .unwrap();
    assert!(handled);
    let lines = chat_lines(&host);
    assert_eq!(lines.len(), 1, "{:?}", logs(&host));
    assert_eq!(lines[0].0, EventTarget::Player(PlayerId(7)));
    let [ScriptValue::Map(message)] = lines[0].1.as_slice() else {
        panic!("{lines:?}");
    };
    assert_eq!(
        message.get("args"),
        Some(&ScriptValue::Array(vec![s("[Staff] Player 3"), s("need help")]))
    );
    assert_eq!(message.get("mode"), Some(&s("staff")));
}

#[test]
fn client_exports_raise_the_local_chat_events() {
    let (_d, ui) = resource(
        "client",
        "ui",
        r#"
exports.chat:addMessage({ args = { "Hi" } })
exports.chat:addSuggestion("/hello", "Says hello", { { name = "who", help = "A name" } })
exports.chat:clear()
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, config());
    rt.load_resource(&ui, &host).unwrap();
    let names: Vec<String> = host
        .drain_outbound_events()
        .into_iter()
        .filter_map(|e| match e {
            OutboundEvent::Local { name, .. } => Some(name),
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        vec!["chat:addMessage", "chat:addSuggestion", "chat:clear"],
        "{:?}",
        logs(&host)
    );
}

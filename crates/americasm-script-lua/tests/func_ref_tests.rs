//! Functions passed between resources (exports and local events), as FiveM scripts do with
//! ox_target options, menus and inventory hooks.

use std::fs;
use std::path::PathBuf;

use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue,
};

fn make(label: &str, name: &str, lua: &str, exports: &[&str]) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "am_funcref_{label}_{name}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("server")).unwrap();
    let ex: Vec<String> = exports
        .iter()
        .map(|e| format!("{{ name = \"{e}\", params = [], returns = \"any\" }}"))
        .collect();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n[exports]\nserver = [{}]\n",
            ex.join(", ")
        ),
    )
    .unwrap();
    fs::write(dir.join("server/main.lua"), lua).unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    (dir, bundle)
}

fn config() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 500_000,
        ..LuaSandboxConfig::default()
    }
}

/// A small ox_target: zones keep their options, `select` runs a zone's `onSelect`.
const TARGET: &str = r#"
local zones = {}
exports("addZone", function(o) zones[o.name] = o; return o.name end)
exports("select", function(name, data)
    local z = zones[name]
    if z.canInteract and not z.canInteract(data) then return "blocked" end
    return z.onSelect(data)
end)
exports("callNow", function(fn, x) return fn(x) end)
exports("both", function(fn) local a, b = fn(); return { a = a, b = b } end)
exports("forget", function() zones = {} end)
exports("drop", function(fn) end)
exports("makeAdder", function(n) return function(x) return x + n end end)
exports("whoCalls", function(fn) return fn() end)
AddEventHandler("user:ping", function(cb, x) cb(x * 3) end)
"#;

const USER: &str = r#"
local got
exports.target:addZone({
    name = "door",
    canInteract = function(d) return d.allowed end,
    onSelect = function(d) return "opened by " .. d.who end,
})
exports("go", function()
    return exports.target:callNow(function(a) return a * 2 end, 21)
end)
exports("two", function() return exports.target:both(function() return 1, "x" end) end)
exports("fails", function() return exports.target:callNow(function() error("boom") end, 1) end)
exports("spam", function(n)
    for i = 1, n do exports.target:drop(function() return i end) end
    return n
end)
exports("adder", function() local add = exports.target:makeAdder(5); return add(10) end)
exports("ping", function() TriggerEvent("user:ping", function(v) got = v end, 7) end)
exports("got", function() return got end)
exports("net", function() TriggerServerEvent("x", function() end) end)
exports("invoker", function()
    return exports.target:whoCalls(function() return GetInvokingResource() end)
end)
"#;

struct Setup {
    rt: LuaScriptRuntime,
    host: InMemoryHostApi,
    dirs: Vec<PathBuf>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        for d in &self.dirs {
            let _ = fs::remove_dir_all(d);
        }
    }
}

fn setup(label: &str) -> Setup {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d1, target) = make(
        label,
        "target",
        TARGET,
        &[
            "addZone",
            "select",
            "callNow",
            "both",
            "forget",
            "drop",
            "makeAdder",
            "whoCalls",
        ],
    );
    rt.load_resource(&target, &host).unwrap();
    let (d2, user) = make(
        label,
        "user",
        USER,
        &[
            "go", "two", "fails", "spam", "adder", "ping", "got", "net", "invoker",
        ],
    );
    rt.load_resource(&user, &host).unwrap();
    Setup {
        rt,
        host,
        dirs: vec![d1, d2],
    }
}

fn map(pairs: &[(&str, ScriptValue)]) -> ScriptValue {
    ScriptValue::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    )
}

#[test]
fn a_zone_option_function_runs_in_the_resource_that_owns_it() {
    let mut s = setup("zone");
    let data = map(&[
        ("who", ScriptValue::Str("ana".into())),
        ("allowed", ScriptValue::Bool(true)),
    ]);
    let out =
        s.rt.call_export(
            "target",
            "select",
            vec![ScriptValue::Str("door".into()), data],
            &s.host,
        )
        .unwrap();
    assert_eq!(out, ScriptValue::Str("opened by ana".into()));
    let blocked = map(&[
        ("who", ScriptValue::Str("bo".into())),
        ("allowed", ScriptValue::Bool(false)),
    ]);
    let out =
        s.rt.call_export(
            "target",
            "select",
            vec![ScriptValue::Str("door".into()), blocked],
            &s.host,
        )
        .unwrap();
    assert_eq!(out, ScriptValue::Str("blocked".into()));
}

#[test]
fn a_function_can_be_called_back_while_its_resource_is_running() {
    let mut s = setup("reentry");
    let out = s.rt.call_export("user", "go", vec![], &s.host).unwrap();
    assert_eq!(out, ScriptValue::Int(42));
}

#[test]
fn several_results_and_returned_functions_cross_too() {
    let mut s = setup("multi");
    let out = s.rt.call_export("user", "two", vec![], &s.host).unwrap();
    assert_eq!(
        out,
        map(&[
            ("a", ScriptValue::Int(1)),
            ("b", ScriptValue::Str("x".into()))
        ])
    );
    let out = s.rt.call_export("user", "adder", vec![], &s.host).unwrap();
    assert_eq!(out, ScriptValue::Int(15));
}

#[test]
fn an_error_in_the_function_names_its_resource() {
    let mut s = setup("error");
    let err =
        s.rt.call_export("user", "fails", vec![], &s.host)
            .unwrap_err()
            .to_string();
    assert!(err.contains("function of resource 'user' failed"), "{err}");
    assert!(err.contains("boom"), "{err}");
}

#[test]
fn the_called_function_sees_who_invoked_it() {
    let mut s = setup("invoker");
    let out =
        s.rt.call_export("user", "invoker", vec![], &s.host)
            .unwrap();
    assert_eq!(out, ScriptValue::Str("target".into()));
}

#[test]
fn functions_of_a_stopped_resource_fail_with_a_clear_error() {
    let mut s = setup("restart");
    s.rt.unload_resource("user").unwrap();
    assert_eq!(s.rt.function_ref_count(), 0, "refs die with the resource");
    let data = map(&[
        ("who", ScriptValue::Str("ana".into())),
        ("allowed", ScriptValue::Bool(true)),
    ]);
    let err =
        s.rt.call_export(
            "target",
            "select",
            vec![ScriptValue::Str("door".into()), data],
            &s.host,
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("resource user stopped"), "{err}");
}

#[test]
fn a_reference_is_released_when_its_proxy_is_collected() {
    let mut s = setup("gc");
    assert!(s.rt.function_ref_count() >= 2, "zone options are held");
    s.rt.call_export("target", "forget", vec![], &s.host)
        .unwrap();
    s.rt.collect_garbage();
    assert_eq!(s.rt.function_ref_count(), 0);
}

#[test]
fn ten_thousand_passed_functions_do_not_leak() {
    let mut s = setup("leak");
    s.rt.call_export("target", "forget", vec![], &s.host)
        .unwrap();
    for _ in 0..10 {
        let out =
            s.rt.call_export("user", "spam", vec![ScriptValue::Int(1000)], &s.host)
                .unwrap();
        assert_eq!(out, ScriptValue::Int(1000));
        s.rt.collect_garbage();
    }
    assert_eq!(s.rt.function_ref_count(), 0);
}

#[test]
fn a_local_event_can_carry_a_callback() {
    let mut s = setup("event");
    s.rt.call_export("user", "ping", vec![], &s.host).unwrap();
    for ev in s.host.drain_outbound_events() {
        if let OutboundEvent::Local { name, args, .. } = ev {
            s.rt.dispatch_event(
                &ScriptEvent {
                    name,
                    args,
                    source: None,
                },
                &s.host,
            )
            .unwrap();
        }
    }
    let out = s.rt.call_export("user", "got", vec![], &s.host).unwrap();
    assert_eq!(out, ScriptValue::Int(21));
}

#[test]
fn functions_never_go_over_the_network() {
    let mut s = setup("net");
    let err =
        s.rt.call_export("user", "net", vec![], &s.host)
            .unwrap_err()
            .to_string();
    assert!(err.contains("cannot pass Lua function"), "{err}");
}

#[test]
fn a_forged_reference_from_the_network_is_never_callable() {
    let mut s = setup("forged");
    // Mint a real reference, then deliver its map as a network event from a player.
    let (d, spy) = make(
        "forged",
        "spy",
        r#"
RegisterNetEvent("spy:get")
AddEventHandler("spy:get", function(v) result = type(v) end)
exports("result", function() return result end)
"#,
        &["result"],
    );
    s.dirs.push(d);
    s.rt.load_resource(&spy, &s.host).unwrap();
    let forged = map(&[(
        "__cfx_functionReference",
        ScriptValue::Str("user:0000000000000001".into()),
    )]);
    s.rt.dispatch_event(
        &ScriptEvent {
            name: "spy:get".into(),
            args: vec![forged],
            source: Some(americasm_proto::PlayerId(3)),
        },
        &s.host,
    )
    .unwrap();
    let out = s.rt.call_export("spy", "result", vec![], &s.host).unwrap();
    assert_eq!(out, ScriptValue::Str("table".into()));
}

#[test]
fn a_resource_can_run_its_own_lua_modules() {
    let (dir, _) = make("module", "modres", "", &[]);
    fs::create_dir_all(dir.join("modules")).unwrap();
    fs::write(
        dir.join("modules/util.lua"),
        "return { twice = function(x) return x * 2 end }",
    )
    .unwrap();
    fs::write(dir.join("modules/notes.txt"), "x").unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
local util = LoadResourceModule("modules/util.lua")
exports("twice", function(x) return util.twice(x) end)
exports("bad", function(p, r) return LoadResourceModule(p, r) end)
"#,
    )
    .unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"modres\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n[nui]\nfiles = [\"modules/util.lua\", \"modules/notes.txt\"]\n[exports]\nserver = [{ name = \"twice\", params = [], returns = \"any\" }, { name = \"bad\", params = [], returns = \"any\" }]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        rt.call_export("modres", "twice", vec![ScriptValue::Int(4)], &host)
            .unwrap(),
        ScriptValue::Int(8)
    );
    for (path, res) in [
        ("../x.lua", ScriptValue::Null),
        ("modules/notes.txt", ScriptValue::Null),
        ("modules/util.lua", ScriptValue::Str("other".into())),
        ("modules/missing.lua", ScriptValue::Null),
    ] {
        let err = rt.call_export(
            "modres",
            "bad",
            vec![ScriptValue::Str(path.into()), res],
            &host,
        );
        assert!(err.is_err(), "{path} must be refused");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn load_resource_module_rewrites_cfx_syntax_and_block_comments() {
    let (dir, _) = make("module_cfx", "modcfx", "", &[]);
    fs::create_dir_all(dir.join("modules")).unwrap();
    fs::write(
        dir.join("modules/cfx.lua"),
        r#"/*
   ox_fuel style block comment
   local ignored <close> = {}
*/
local x = 1
x += 4
return { val = x }
"#,
    )
    .unwrap();
    fs::write(
        dir.join("modules/evil.lua"),
        "local x <close> = {}\nreturn x\n",
    )
    .unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
local cfg = LoadResourceModule("modules/cfx.lua")
exports("val", function() return cfg.val end)
exports("load_evil", function() return LoadResourceModule("modules/evil.lua") end)
"#,
    )
    .unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"modcfx\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n[nui]\nfiles = [\"modules/cfx.lua\", \"modules/evil.lua\"]\n[exports]\nserver = [{ name = \"val\", params = [], returns = \"any\" }, { name = \"load_evil\", params = [], returns = \"any\" }]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        rt.call_export("modcfx", "val", vec![], &host).unwrap(),
        ScriptValue::Int(5)
    );
    assert!(
        rt.call_export("modcfx", "load_evil", vec![], &host).is_err(),
        "to-be-closed <close> must remain rejected inside modules"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_stand_in_answers_for_the_resource_it_provides() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d1, _) = make("provides", "stand-in", TARGET, &["addZone", "select"]);
    let toml = fs::read_to_string(d1.join("resource.toml")).unwrap();
    fs::write(
        d1.join("resource.toml"),
        toml.replace(
            "version = \"1.0.0\"\n",
            "version = \"1.0.0\"\nprovides = [\"ox_target\"]\n",
        ),
    )
    .unwrap();
    let provider = ResourceBundle::load_from_dir(&d1).unwrap();
    rt.load_resource(&provider, &host).unwrap();
    let (d2, user) = make(
        "provides",
        "shop",
        r#"
assert(GetResourceState("ox_target") == "started")
exports.ox_target:addZone({ name = "till", onSelect = function(d) return "paid " .. d end })
"#,
        &[],
    );
    rt.load_resource(&user, &host).unwrap();
    let out = rt
        .call_export(
            "ox_target",
            "select",
            vec![ScriptValue::Str("till".into()), ScriptValue::Int(5)],
            &host,
        )
        .unwrap();
    assert_eq!(out, ScriptValue::Str("paid 5".into()));
    rt.unload_resource("stand-in").unwrap();
    assert!(
        rt.call_export("ox_target", "select", vec![], &host)
            .is_err()
    );
    let _ = fs::remove_dir_all(d1);
    let _ = fs::remove_dir_all(d2);
}

#[test]
fn an_export_returns_every_value_to_a_lua_caller() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d1, inv) = make(
        "multi",
        "inv",
        r#"
exports("AddItem", function(n)
    if n > 0 then return true, { count = n } end
    return false, "invalid_count"
end)
exports("Nothing", function() end)
"#,
        &["AddItem", "Nothing"],
    );
    rt.load_resource(&inv, &host).unwrap();
    let (d2, user) = make(
        "multi",
        "shop",
        r##"
exports("Check", function()
    local ok, res = exports.inv:AddItem(3)
    assert(ok == true and res.count == 3, "first call")
    local bad, why = exports.inv.AddItem(0)
    assert(bad == false and why == "invalid_count", "second call")
    assert(select("#", exports.inv:Nothing()) == 0, "no values")
    return "ok"
end)
"##,
        &["Check"],
    );
    rt.load_resource(&user, &host).unwrap();
    let out = rt.call_export("shop", "Check", vec![], &host).unwrap();
    assert_eq!(out, ScriptValue::Str("ok".into()));
    // Host callers still get the first value.
    let first = rt
        .call_export("inv", "AddItem", vec![ScriptValue::Int(0)], &host)
        .unwrap();
    assert_eq!(first, ScriptValue::Bool(false));
    let _ = fs::remove_dir_all(d1);
    let _ = fs::remove_dir_all(d2);
}

#[test]
fn resource_metadata_comes_from_the_manifest() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d1, lib) = make("meta", "mylib", "", &[]);
    rt.load_resource(&lib, &host).unwrap();
    let (d2, user) = make(
        "meta",
        "user",
        r#"
assert(GetResourceMetadata(GetCurrentResourceName(), "version", 0) == "1.0.0", "own version")
assert(GetResourceMetadata("mylib", "version") == "1.0.0", "other version")
assert(GetResourceMetadata("mylib", "author", 0) == nil, "empty author")
assert(GetResourceMetadata("nope", "version", 0) == nil, "unknown resource")
assert(GetNumResourceMetadata("mylib", "version") == 1, "count")
assert(GetResourceMetadata("mylib", "version", 1) == nil, "index past the end")
"#,
        &[],
    );
    rt.load_resource(&user, &host).unwrap();
    rt.unload_resource("mylib").unwrap();
    let _ = fs::remove_dir_all(d1);
    let _ = fs::remove_dir_all(d2);
}

#[test]
fn resource_metadata_resolves_provides_aliases_with_actual_name_precedence() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());

    // 1. americasm-mysql itself reports compatible oxmysql version metadata through `provides`.
    let mysql_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-mysql");
    let mysql_bundle = ResourceBundle::load_from_dir(&mysql_dir).unwrap();
    rt.load_resource(&mysql_bundle, &host).unwrap();

    let (d_ox_user, ox_user) = make(
        "meta_alias",
        "ox_user",
        r#"
assert(GetResourceState("oxmysql") == "started", "oxmysql alias is started")
assert(GetResourceMetadata("oxmysql", "version", 0) == "2.7.3", "oxmysql metadata resolves via americasm-mysql")
assert(GetNumResourceMetadata("oxmysql", "version") == 1, "oxmysql metadata count")
assert(GetResourceMetadata("americasm-mysql", "version", 0) == "2.7.3", "actual americasm-mysql version")
"#,
        &[],
    );
    rt.load_resource(&ox_user, &host).unwrap();

    // 2. Actual resource name takes precedence over a `provides` alias (even during top-level load).
    let (d_real, _) = make(
        "meta_alias",
        "oxmysql",
        r#"
assert(GetResourceMetadata(GetCurrentResourceName(), "version", 0) == "9.9.9", "own version wins during load")
assert(GetResourceMetadata("oxmysql", "version", 0) == "9.9.9", "actual name wins during load")
"#,
        &[],
    );
    let real_toml = fs::read_to_string(d_real.join("resource.toml")).unwrap();
    fs::write(
        d_real.join("resource.toml"),
        real_toml.replace("version = \"1.0.0\"", "version = \"9.9.9\""),
    )
    .unwrap();
    let real_bundle = ResourceBundle::load_from_dir(&d_real).unwrap();
    rt.load_resource(&real_bundle, &host).unwrap();

    let (d_check, check) = make(
        "meta_alias",
        "precedence_check",
        r#"
assert(GetResourceMetadata("oxmysql", "version", 0) == "9.9.9", "actual resource beats alias")
assert(GetResourceMetadata("americasm-mysql", "version", 0) == "2.7.3", "provider keeps own metadata")
"#,
        &[],
    );
    rt.load_resource(&check, &host).unwrap();

    // Unloading the actual resource falls back to the alias; unloading the provider clears it.
    rt.unload_resource("oxmysql").unwrap();
    let (d_fallback, fallback) = make(
        "meta_alias",
        "fallback_check",
        r#"
assert(GetResourceMetadata("oxmysql", "version", 0) == "2.7.3", "fallback to alias after unload")
"#,
        &[],
    );
    rt.load_resource(&fallback, &host).unwrap();

    rt.unload_resource("americasm-mysql").unwrap();
    let (d_gone, gone) = make(
        "meta_alias",
        "gone_check",
        r#"
assert(GetResourceMetadata("oxmysql", "version", 0) == nil, "cleared after provider unload")
assert(GetNumResourceMetadata("oxmysql", "version") == 0, "count cleared after provider unload")
"#,
        &[],
    );
    rt.load_resource(&gone, &host).unwrap();

    for dir in [d_ox_user, d_real, d_check, d_fallback, d_gone] {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn resources_can_be_listed_by_index() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d1, lib) = make("list", "alpha", "", &[]);
    rt.load_resource(&lib, &host).unwrap();
    let (d2, user) = make(
        "list",
        "beta",
        r#"
assert(GetNumResources() == 2, "count " .. tostring(GetNumResources()))
assert(GetResourceByFindIndex(0) == "alpha", "first")
assert(GetResourceByFindIndex(1) == "beta", "own, second")
assert(GetResourceByFindIndex(2) == nil, "past the end")
assert(GetResourceByFindIndex(-1) == nil, "negative")
"#,
        &[],
    );
    rt.load_resource(&user, &host).unwrap();
    let _ = fs::remove_dir_all(d1);
    let _ = fs::remove_dir_all(d2);
}

#[test]
fn registered_commands_are_listed_per_resource() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d1, a) = make("cmds", "alpha", r#"RegisterCommand("hello", function() end, false)"#, &[]);
    rt.load_resource(&a, &host).unwrap();
    let (d2, b) = make(
        "cmds",
        "beta",
        r#"
RegisterCommand("zap", function() end, false)
local mine = GetResourceCommands("beta")
assert(#mine == 1 and mine[1] == "zap", "own commands")
assert(GetResourceCommands("alpha")[1] == "hello", "other resource")
assert(#GetResourceCommands("nope") == 0, "unknown resource")
local seen = {}
for _, c in ipairs(GetRegisteredCommands()) do seen[c.resource .. ":" .. c.name] = true end
assert(seen["alpha:hello"] and seen["beta:zap"], "listed with resource")
"#,
        &[],
    );
    rt.load_resource(&b, &host).unwrap();
    rt.unload_resource("alpha").unwrap();
    let _ = fs::remove_dir_all(d1);
    let _ = fs::remove_dir_all(d2);
}

#[test]
fn state_bag_keys_list_what_a_bag_holds() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    let (d, r) = make(
        "bagkeys",
        "bags",
        r#"
assert(#GetStateBagKeys("global") == 0, "empty bag")
SetStateBag("global", "zeta", 1, true)
SetStateBag("global", "alpha", "x", true)
local keys = GetStateBagKeys("global")
assert(#keys == 2 and keys[1] == "alpha" and keys[2] == "zeta", "sorted keys")
SetStateBag("global", "alpha", nil, true)
assert(#GetStateBagKeys("global") == 1, "removed key is gone")
"#,
        &[],
    );
    rt.load_resource(&r, &host).unwrap();
    let _ = fs::remove_dir_all(d);
}

#[test]
fn lib_require_preserves_nil_and_false_while_caching_once() {
    let init_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/americasm-lib/init.lua");
    let init_src = fs::read_to_string(&init_path).expect("read americasm-lib/init.lua");
    let (dir, _) = make("req_nil", "reqnil", "", &[]);
    fs::write(dir.join("init_lib.lua"), &init_src).unwrap();
    fs::write(
        dir.join("config.lua"),
        "_G.__cfg_runs = (_G.__cfg_runs or 0) + 1\nif true then return end\nreturn { versionCheck = true }\n",
    )
    .unwrap();
    fs::write(
        dir.join("falsy.lua"),
        "_G.__false_runs = (_G.__false_runs or 0) + 1\nreturn false\n",
    )
    .unwrap();
    fs::write(
        dir.join("tbl.lua"),
        "return { ok = true }\n",
    )
    .unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
local cfg1 = require 'config'
local cfg2 = require 'config'
assert(cfg1 == nil, "early-return module must return nil, got " .. type(cfg1) .. " (" .. tostring(cfg1) .. ")")
assert(cfg2 == nil, "cached early-return module must still return nil")
assert(_G.__cfg_runs == 1, "nil-returning module must stay cached after one run, ran " .. tostring(_G.__cfg_runs))

local f1 = require 'falsy'
local f2 = require 'falsy'
assert(f1 == false and f2 == false, "false-returning module must stay false")
assert(_G.__false_runs == 1, "false-returning module must stay cached")

local t = require 'tbl'
assert(type(t) == "table" and t.ok == true, "table-returning module works")
"#,
    )
    .unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"reqnil\"\nversion = \"1.0.0\"\n[scripts]\nshared = [\"init_lib.lua\"]\nserver = [\"server/main.lua\"]\n[files]\npaths = [\"config.lua\", \"falsy.lua\", \"tbl.lua\"]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&bundle, &host).unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn lib_locale_loads_resource_json_and_exposes_global_locale() {
    let init_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/americasm-lib/init.lua");
    let init_src = fs::read_to_string(&init_path).expect("read americasm-lib/init.lua");
    let (dir, _) = make("ox_locale", "oxloc", "", &[]);
    fs::write(dir.join("init_lib.lua"), &init_src).unwrap();
    fs::create_dir_all(dir.join("locales")).unwrap();
    fs::write(
        dir.join("locales/en.json"),
        r#"{
  "open_dispatch": "Open Dispatch Menu",
  "incident_too_many": "Too many active incidents (%s)",
  "fuel_success": "Fueled to %s - $%s",
  "only_en": "English only %s",
  "percent_lit": "Charge 100%",
  "nested": { "title": "Dispatch \u00e9" }
}"#,
    )
    .unwrap();
    fs::write(
        dir.join("locales/fr.json"),
        r#"{
  "open_dispatch": "Ouvrir le menu",
  "incident_too_many": "Trop d'incidents (%s)"
}"#,
    )
    .unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
-- Implicit load (like ps-dispatch using ox_lib 'locale' directive without calling lib.locale())
assert(type(locale) == "function", "global locale must exist")
assert(locale("open_dispatch") == "Open Dispatch Menu", "default en lookup")
assert(locale("incident_too_many", 5) == "Too many active incidents (5)", "single %s format")
assert(locale("fuel_success", 80, 120) == "Fueled to 80 - $120", "multi %s format")
assert(locale("nested.title") == "Dispatch é", "nested JSON + unicode escape")
assert(locale("percent_lit", "ignored") == "Charge 100%", "malformed % with extra args must not crash")
assert(locale("missing_key_xyz") == "missing_key_xyz", "missing key falls back to key")
local allEn = lib.getLocales()
assert(type(allEn) == "table" and allEn.open_dispatch == "Open Dispatch Menu", "lib.getLocales returns dict")

-- Explicit lib.locale('fr') loads fr.json with en.json fallback
local fn = lib.locale("fr")
assert(type(fn) == "function", "lib.locale returns locale fn")
assert(locale("open_dispatch") == "Ouvrir le menu", "fr lookup")
assert(locale("incident_too_many", 3) == "Trop d'incidents (3)", "fr formatted")
assert(locale("only_en", "ok") == "English only ok", "missing fr key falls back to en")
assert(lib.getLocales().open_dispatch == "Ouvrir le menu", "getLocales reflects active locale")
"#,
    )
    .unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"oxloc\"\nversion = \"1.0.0\"\n[scripts]\nshared = [\"init_lib.lua\"]\nserver = [\"server/main.lua\"]\n[files]\npaths = [\"locales/en.json\", \"locales/fr.json\"]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config());
    rt.load_resource(&bundle, &host).unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn server_resource_file_loads_via_module_on_server_and_is_blocked_on_client() {
    let (dir, _) = make("srv_mod", "srvmod", "", &[]);
    fs::create_dir_all(dir.join("server/service")).unwrap();
    fs::write(
        dir.join("server/service/util.lua"),
        "return { greet = function(n) return 'hi ' .. n end }",
    )
    .unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
local u = LoadResourceModule("server/service/util.lua", "srvmod")
exports("greet", function(n) return u.greet(n) end)
"#,
    )
    .unwrap();
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("client/main.lua"),
        r#"
local ok = pcall(LoadResourceModule, "server/service/util.lua", "srvmod")
exports("can_load", function() return ok end)
"#,
    )
    .unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"srvmod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\nclient = [\"client/main.lua\"]\n[files]\npaths = [\"server/service/util.lua\"]\n[exports]\nserver = [{ name = \"greet\", params = [], returns = \"string\" }]\nclient = [{ name = \"can_load\", params = [], returns = \"boolean\" }]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();

    let mut srv = LuaScriptRuntime::new(ScriptSide::Server, config());
    srv.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        srv.call_export("srvmod", "greet", vec![ScriptValue::Str("wl".into())], &host)
            .unwrap(),
        ScriptValue::Str("hi wl".into())
    );

    let mut cli = LuaScriptRuntime::new(ScriptSide::Client, config());
    cli.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        cli.call_export("srvmod", "can_load", vec![], &host)
            .unwrap(),
        ScriptValue::Bool(false)
    );

    let _ = fs::remove_dir_all(dir);
}

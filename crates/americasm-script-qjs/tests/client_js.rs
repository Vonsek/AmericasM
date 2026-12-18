//! Client JavaScript resources: FiveM's client JS API over the Lua runtime, and Lua and
//! JavaScript in one resource.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_qjs::QuickJsLoader;
use americasm_scripting::{InMemoryHostApi, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue};

fn resource(label: &str, name: &str, files: &[(&str, &str)]) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "am_qjs_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    let list: Vec<String> = files.iter().map(|(p, _)| format!("\"{p}\"")).collect();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nclient = [{}]\n",
            list.join(", ")
        ),
    )
    .unwrap();
    for (p, text) in files {
        fs::write(dir.join(p), text).unwrap();
    }
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    (dir, bundle)
}

fn runtime() -> LuaScriptRuntime {
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.set_client_js_loader(Some(Arc::new(QuickJsLoader::new())));
    rt
}

fn texts(host: &InMemoryHostApi) -> Vec<String> {
    host.drain_logs().into_iter().map(|(_, t)| t).collect()
}

#[test]
fn fivem_client_javascript_runs_with_lua_in_one_resource() {
    let (dir, bundle) = resource(
        "mixed",
        "mixed",
        &[
            (
                "client/a.lua",
                r#"
AddEventHandler("toLua", function(a, b)
    print("lua got " .. a .. " " .. tostring(b))
end)
function LuaAdd(a, b) return a + b, "two" end
"#,
            ),
            (
                "client/b.js",
                r#"
on("fromLua", (n, obj) => {
  console.log(`js got ${n} ${obj.x} ${typeof obj}`);
});
exports("jsDouble", (n) => n * 2);
const r = LuaAdd(2, 3);
console.log("LuaAdd", JSON.stringify(r));
let frames = 0;
const tick = setTick(() => {
  frames++;
  if (frames === 3) { console.log("three frames"); clearTick(tick); }
});
(async () => {
  await Wait(100);
  console.log("waited", frames >= 3);
})();
setTimeout((x) => console.log("timeout", x), 50, "arg");
"#,
            ),
        ],
    );
    let host = InMemoryHostApi::new();
    let mut rt = runtime();
    rt.load_resource(&bundle, &host)
        .expect("a mixed resource loads");
    let ev = |name: &str, args: Vec<ScriptValue>| ScriptEvent {
        name: name.to_owned(),
        args,
        source: None,
    };
    rt.dispatch_event(
        &ev(
            "toLua",
            vec![ScriptValue::Str("hi".into()), ScriptValue::Bool(true)],
        ),
        &host,
    )
    .unwrap();
    rt.dispatch_event(
        &ev(
            "fromLua",
            vec![
                ScriptValue::Int(7),
                ScriptValue::Map(std::collections::BTreeMap::from([(
                    "x".to_owned(),
                    ScriptValue::Int(1),
                )])),
            ],
        ),
        &host,
    )
    .unwrap();
    for _ in 0..10 {
        rt.tick(16, &host).unwrap();
    }
    let logs = texts(&host);
    for want in [
        "lua got hi true",
        "js got 7 1 object",
        "LuaAdd [5,\"two\"]",
        "three frames",
        "timeout arg",
        "waited true",
    ] {
        assert!(
            logs.iter().any(|l| l == want),
            "missing {want:?} in {logs:?}"
        );
    }
    rt.unload_resource("mixed").unwrap();
    // Loading it again after a stop works (nothing left behind).
    rt.load_resource(&bundle, &host).expect("loads again");
    rt.unload_resource("mixed").unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn errors_name_the_file_and_a_runaway_loop_is_stopped() {
    let (dir, bundle) = resource(
        "errors",
        "errs",
        &[(
            "client/main.js",
            "on('boom', () => { null.x; });\non('spin', () => { for (;;) {} });\nconsole.log('loaded');\n",
        )],
    );
    let host = InMemoryHostApi::new();
    let mut rt = runtime();
    rt.load_resource(&bundle, &host).unwrap();
    let ev = |name: &str| ScriptEvent {
        name: name.to_owned(),
        args: Vec::new(),
        source: None,
    };
    let err = rt.dispatch_event(&ev("boom"), &host);
    let text = format!("{err:?}");
    assert!(text.contains("main.js"), "{text}");
    let started = std::time::Instant::now();
    let _ = rt.dispatch_event(&ev("spin"), &host);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "a runaway loop is stopped"
    );
    let _ = fs::remove_dir_all(dir);

    let (dir, bundle) = resource("syntax", "syn", &[("client/main.js", "let = ;\n")]);
    let mut rt = runtime();
    let err = rt.load_resource(&bundle, &host).unwrap_err().to_string();
    assert!(err.contains("client/main.js"), "{err}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn without_a_loader_client_javascript_is_refused_plainly() {
    let (dir, bundle) = resource("refused", "refused", &[("client/main.js", "1;")]);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    let err = rt.load_resource(&bundle, &host).unwrap_err().to_string();
    assert!(err.contains("client JavaScript"), "{err}");
    let _ = fs::remove_dir_all(dir);
}

/// FiveM function references between client resources: a JavaScript function handed to
/// another resource's export (an ox_target-style option) runs later in its own resource; a Lua
/// function returned to JavaScript is callable; JavaScript to JavaScript works too.
#[test]
fn functions_cross_resources_between_javascript_and_lua() {
    let (dir_ui, ui) = resource(
        "fr_ui",
        "fr_ui",
        &[(
            "client/ui.lua",
            r#"
local options = {}
exports("addOption", function(opt) options[#options + 1] = opt end)
exports("select", function(i) return options[i].onSelect({ id = i }) end)
exports("getFormatter", function(prefix)
    return function(s) return prefix .. s end
end)
"#,
        )],
    );
    let (dir_lib, lib) = resource(
        "fr_jslib",
        "fr_jslib",
        &[(
            "client/lib.js",
            r#"
exports("adder", (base) => (n) => base + n);
"#,
        )],
    );
    let (dir_js, js) = resource(
        "fr_js",
        "fr_js",
        &[(
            "client/main.js",
            r#"
let picked = 0;
exports.fr_ui.addOption({ label: "Open", onSelect: (data) => { picked = data.id; return "picked " + data.id; } });
const fmt = exports.fr_ui.getFormatter("> ");
console.log(fmt("hello"));
const add5 = exports.fr_jslib.adder(5);
console.log("add5", add5(2));
exports("picked", () => picked);
"#,
        )],
    );
    let host = InMemoryHostApi::new();
    let mut rt = runtime();
    rt.load_resource(&ui, &host).unwrap();
    rt.load_resource(&lib, &host).unwrap();
    rt.load_resource(&js, &host).unwrap();
    rt.tick(16, &host).unwrap();
    assert_eq!(
        rt.call_export("fr_ui", "select", vec![ScriptValue::Int(1)], &host)
            .unwrap(),
        ScriptValue::Str("picked 1".to_owned())
    );
    assert_eq!(
        rt.call_export("fr_js", "picked", vec![], &host).unwrap(),
        ScriptValue::Int(1)
    );
    let logs = texts(&host);
    for want in ["> hello", "add5 7"] {
        assert!(logs.iter().any(|l| l == want), "missing {want:?} in {logs:?}");
    }
    rt.unload_resource("fr_js").unwrap();
    let err = rt
        .call_export("fr_ui", "select", vec![ScriptValue::Int(1)], &host)
        .unwrap_err()
        .to_string();
    assert!(err.contains("fr_js stopped"), "{err}");
    for d in [dir_ui, dir_lib, dir_js] {
        let _ = fs::remove_dir_all(d);
    }
}

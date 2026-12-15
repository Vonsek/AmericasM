//! Runs JavaScript server scripts with Node.js over a resource's Lua API. Needs `node` 22 or
//! newer on the PATH (or `AMERICASM_NODE`); without it the test is skipped, unless
//! `AMERICASM_NODE_TESTS` is set, when it fails.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use americasm_proto::PlayerId;
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_node::NodeLoader;
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue,
};

fn make_resource(dir: &Path, name: &str, files: &[(&str, &str)], server: &[&str]) -> ResourceBundle {
    for (rel, text) in files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    let list = server
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nserver = [{list}]\n"
        ),
    )
    .unwrap();
    ResourceBundle::load_from_dir(dir).unwrap()
}

fn logs(host: &InMemoryHostApi, out: &mut Vec<String>) {
    out.extend(host.drain_logs().into_iter().map(|(_, line)| line));
}

const JS: &str = r#"
const os = require('os');
const { greet } = require('./lib/greet.cjs');
const dep = require('tiny-dep');
let hits = 0;
onNet('js:hello', (name, n) => {
  console.log(`hi ${name} ${n + 1} from ${source}`);
});
onNet('js:net', (a) => {
  emitNet('js:reply', source, a * 2);
});
on('js:lua', () => {
  const times = MakeTimes(6);
  console.log(`lua says ${times(7)} ${typeof os.cpus}`);
  console.log(`bank ${exports.bank.balance(4)} ${greet('node')} ${dep()}`);
});
on('js:throw', () => { throw new Error('boom'); });
exports('twice', (x) => x * 2);
exports('hits', () => ++hits);
RegisterCommand('jscmd', (src, args, raw) => {
  console.log(`cmd ${src} ${args.length} ${raw}`);
}, false);
setTimeout(() => {
  emit('js:later', 1, { a: [1, 2] });
  console.log('timer ran');
}, 20);
let ticked = 0;
const t = setTick(async () => {
  ticked++;
  if (ticked === 2) { clearTick(t); await Wait(5); console.log('tick done'); }
});
"#;

#[test]
fn node_scripts_run_over_the_lua_api() {
    let node = americasm_script_node::node_command(
        &std::env::var("AMERICASM_NODE").unwrap_or_default(),
    );
    if americasm_script_node::check_node(&node).is_err() {
        assert!(
            std::env::var_os("AMERICASM_NODE_TESTS").is_none(),
            "Node.js 22+ is missing"
        );
        eprintln!("skipped: no Node.js 22+");
        return;
    }
    let root = std::env::temp_dir().join(format!("americasm_node_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let bank = make_resource(
        &root.join("bank"),
        "bank",
        &[(
            "server/main.lua",
            "exports('balance', function(p) return p * 10 end)\n\
             exports('shop', function() return exports.js:twice(21) end)",
        )],
        &["server/main.lua"],
    );
    let js = make_resource(
        &root.join("js"),
        "js",
        &[
            (
                "server/main.lua",
                "function MakeTimes(k) return function(x) return x * k end end",
            ),
            ("server/main.js", JS),
            (
                "lib/greet.cjs",
                "exports.greet = (n) => `hello ${n}`;",
            ),
            // A package as npm leaves it (no install runs: node_modules exists).
            ("package.json", r#"{"name":"js","dependencies":{"tiny-dep":"1.0.0"}}"#),
            (
                "node_modules/tiny-dep/package.json",
                r#"{"name":"tiny-dep","version":"1.0.0","main":"index.js"}"#,
            ),
            ("node_modules/tiny-dep/index.js", "module.exports = () => 'dep ok';"),
        ],
        &["server/main.lua", "server/main.js"],
    );

    let host = InMemoryHostApi::new();
    let config = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };

    // Without a loader a resource with JavaScript does not start.
    let mut plain = LuaScriptRuntime::new(ScriptSide::Server, config);
    let refused = plain.load_resource(&js, &host).unwrap_err().to_string();
    assert!(refused.contains("allow_node_resources"), "{refused}");

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.set_node_loader(Some(Arc::new(NodeLoader { node: node.clone() })));
    rt.load_resource(&bank, &host).unwrap();
    rt.load_resource(&js, &host)
        .unwrap_or_else(|e| panic!("load: {e}"));
    let mut out = Vec::new();
    logs(&host, &mut out);

    for (name, source, args) in [
        (
            "js:hello",
            Some(PlayerId(7)),
            vec![ScriptValue::Str("Lucia".into()), ScriptValue::Int(1)],
        ),
        ("js:lua", None, vec![]),
        ("js:throw", None, vec![]),
    ] {
        let r = rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source,
                args,
            },
            &host,
        );
        if name == "js:throw" {
            let e = format!("{r:?}");
            assert!(e.contains("boom"), "{e}");
        } else {
            r.unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        logs(&host, &mut out);
    }
    assert!(
        rt.dispatch_command(PlayerId(3), "jscmd", &["a".to_owned(), "b".to_owned()], "jscmd a b", &host)
            .unwrap()
    );
    logs(&host, &mut out);

    // A Lua resource calls the JavaScript export, and its state is kept between calls.
    assert_eq!(
        rt.call_export("bank", "shop", vec![], &host).unwrap(),
        ScriptValue::Int(42)
    );
    rt.call_export("js", "hits", vec![], &host).unwrap();
    assert_eq!(
        rt.call_export("js", "hits", vec![], &host).unwrap(),
        ScriptValue::Int(2)
    );

    // Calls Node makes on its own (timers, ticks) are served on later ticks.
    let mut events = Vec::new();
    for _ in 0..40 {
        rt.tick(16, &host).unwrap();
        logs(&host, &mut out);
        events.extend(host.drain_outbound_events());
        std::thread::sleep(Duration::from_millis(10));
    }
    let all = out.join("\n");
    for want in [
        "hi Lucia 2 from 7",
        "lua says 42 function",
        "bank 40 hello node dep ok",
        "cmd 3 2 jscmd a b",
        "timer ran",
        "tick done",
    ] {
        assert!(all.contains(want), "no {want:?} in:\n{all}");
    }
    let later = events
        .iter()
        .find_map(|e| match e {
            OutboundEvent::Local { name, args, .. } if name == "js:later" => Some(args),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no event from the timer in {events:?}"));
    assert_eq!(later[0], ScriptValue::Int(1));

    // Stopping the resource stops its Node process.
    rt.unload_resource_with_host("js", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
    let _: PathBuf = node;
}

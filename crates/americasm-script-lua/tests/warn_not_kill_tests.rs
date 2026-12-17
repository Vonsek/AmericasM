//! 4.0 E5: slow scripts warn, only a runaway is stopped.

use americasm_proto::{BagTarget, BagValue};
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::{
    DEFAULT_HARD_BUDGET_US, DEFAULT_MEMORY_LIMIT_BYTES, LuaSandboxConfig,
};
use americasm_scripting::{InMemoryHostApi, ScriptError, ScriptHostApi, ScriptRuntime, ScriptSide};

fn load(
    tag: &str,
    lua: &str,
    cfg: LuaSandboxConfig,
) -> (std::path::PathBuf, LuaScriptRuntime, InMemoryHostApi) {
    let dir = std::env::temp_dir().join(format!("am_e5_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("server")).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"e5\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    std::fs::write(dir.join("server/main.lua"), lua).unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, cfg);
    rt.load_resource(&bundle, &host).unwrap();
    (dir, rt, host)
}

#[test]
fn defaults_are_lenient() {
    assert_eq!(DEFAULT_HARD_BUDGET_US, 5_000_000);
    assert_eq!(DEFAULT_MEMORY_LIMIT_BYTES, 1024 * 1024 * 1024);
}

#[test]
fn a_30_ms_tick_every_tick_never_stops_the_resource() {
    let (dir, mut rt, _host) = load(
        "slow",
        "OnTick(function() local t = os.clock() while os.clock() - t < 0.03 do end end)",
        LuaSandboxConfig::default(),
    );
    let host = InMemoryHostApi::new();
    for _ in 0..20 {
        rt.tick(50, &host).unwrap();
        assert!(!rt.is_quarantined("e5"));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn long_text_works_with_string_functions() {
    let (dir, _rt, host) = load(
        "str",
        r#"
local big = string.rep("ab ", 8000) .. "needle"
GlobalState.found = (big:find("needle") == 24001)
GlobalState.trimmed = (#big:gsub("%s+$", "") == #big)
"#,
        LuaSandboxConfig::default(),
    );
    for k in ["found", "trimmed"] {
        assert_eq!(
            host.get_state_bag(BagTarget::Global, k),
            Some(BagValue::Bool(true)),
            "{k}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_endless_loop_is_still_stopped() {
    let cfg = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };
    let (dir, mut rt, _host) = load("loop", "OnTick(function() while true do end end)", cfg);
    let host = InMemoryHostApi::new();
    let started = std::time::Instant::now();
    let err = rt.tick(50, &host).expect_err("runaway must be stopped");
    assert!(
        matches!(err, ScriptError::WatchdogTimeout { .. }),
        "{err:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(rt.is_quarantined("e5"));
    let _ = std::fs::remove_dir_all(dir);
}

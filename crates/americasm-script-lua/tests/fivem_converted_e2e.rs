//! A FiveM resource converted from its fxmanifest.lua runs with the compat layer it imports, on
//! both sides: the 4.0 compat names reach it (entity finders, state getters, colshapes), a
//! FiveM native nothing provides yet answers with a warn-once stand-in instead of stopping the
//! script, and `RemoveEventHandler` removes a handler.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::{ResourceBundle, import_fxmanifest_dir};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue};

fn compat_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/americasm-compat-fivem")
}

const CLIENT: &str = r#"
local hits = 0
local handle = AddEventHandler("e2e:ping", function() hits = hits + 1 end)
exports("unhook", function() RemoveEventHandler(handle) end)
-- Not provided anywhere yet: must not stop this script.
PlaySoundFrontend(-1, "SELECT", "HUD_FRONTEND_DEFAULT_SOUNDSET", true)
local loaded = HasStreamedTextureDictLoaded("commonmenu")
local zone = GetNameOfZone(0.0, 0.0, 0.0)
local class = GetVehicleClass and type(GetVehicleClass) or "nil"
exports("e2e", function()
    return {
        hits = hits,
        loaded = loaded,
        zone = zone,
        sin = Sin(90.0),
        build = GetGameBuildNumber(),
        finder = type(FindFirstPed),
        class = class,
        ok = true,
    }
end)
"#;

const SERVER: &str = r#"
local shape = CreateColshapeSphere and CreateColshapeSphere(0.0, 0.0, 0.0, 5.0)
SetVehicleMod(0, 0, 0, false) -- client-only FiveM native called on the server by mistake
exports("e2e", function()
    return {
        colshape = type(CreateColshapeSphere),
        getter = type(GetVehicleLightsState),
        year = select(1, GetUtcTime()),
        ok = true,
    }
end)
"#;

fn map(v: ScriptValue) -> BTreeMap<String, ScriptValue> {
    match v {
        ScriptValue::Map(m) => m,
        other => panic!("not a map: {other:?}"),
    }
}

#[test]
fn converted_fivem_resource_gets_the_whole_compat_layer() {
    let root = std::env::temp_dir().join(format!(
        "am_fivem_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join("e2e_res");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("fxmanifest.lua"),
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\nserver_script 'server.lua'\n",
    )
    .unwrap();
    fs::write(dir.join("client.lua"), CLIENT).unwrap();
    fs::write(dir.join("server.lua"), SERVER).unwrap();
    import_fxmanifest_dir(&dir, "e2e_res").unwrap();

    let compat = ResourceBundle::load_from_dir(&compat_dir()).unwrap();
    let mut deps = BTreeMap::new();
    deps.insert(compat.name().to_owned(), compat.clone());
    let mut bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    bundle.resolve_imports_from(&deps).unwrap();

    for side in [ScriptSide::Client, ScriptSide::Server] {
        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(
            side,
            LuaSandboxConfig {
                hard_budget_us: 2_000_000,
                ..LuaSandboxConfig::default()
            },
        );
        rt.load_resource(&compat, &host).unwrap();
        rt.load_resource(&bundle, &host)
            .unwrap_or_else(|e| panic!("{side:?}: {e}"));
        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                args: vec![ScriptValue::Str("e2e_res".to_owned())],
                source: None,
            },
            &host,
        )
        .unwrap();
        for _ in 0..5 {
            rt.tick(50, &host).unwrap();
        }
        let ping = ScriptEvent {
            name: "e2e:ping".to_owned(),
            args: vec![],
            source: None,
        };
        if side == ScriptSide::Client {
            rt.dispatch_event(&ping, &host).unwrap();
            rt.call_export("e2e_res", "unhook", vec![], &host).unwrap();
            rt.dispatch_event(&ping, &host).unwrap();
        }
        let out = map(rt.call_export("e2e_res", "e2e", vec![], &host).unwrap());
        assert_eq!(out.get("ok"), Some(&ScriptValue::Bool(true)), "{side:?}");
        let logs: Vec<String> = host.drain_logs().into_iter().map(|(_, t)| t).collect();
        if side == ScriptSide::Client {
            assert_eq!(
                out.get("hits"),
                Some(&ScriptValue::Int(1)),
                "removed handler ran again"
            );
            assert_eq!(out.get("loaded"), Some(&ScriptValue::Bool(true)));
            assert_eq!(out.get("zone"), Some(&ScriptValue::Str(String::new())));
            assert!(
                matches!(out.get("sin"), Some(ScriptValue::Float(f)) if (f - 1.0).abs() < 1e-9)
            );
            assert_eq!(out.get("build"), Some(&ScriptValue::Int(3258)));
            assert_eq!(
                out.get("finder"),
                Some(&ScriptValue::Str("function".to_owned()))
            );
            let warned = logs
                .iter()
                .filter(|l| l.contains("PlaySoundFrontend is not available"))
                .count();
            assert_eq!(warned, 1, "{logs:?}");
        } else {
            assert_eq!(
                out.get("colshape"),
                Some(&ScriptValue::Str("function".to_owned()))
            );
            assert_eq!(
                out.get("getter"),
                Some(&ScriptValue::Str("function".to_owned()))
            );
            assert!(matches!(out.get("year"), Some(ScriptValue::Int(y)) if *y >= 2026));
            assert!(
                logs.iter()
                    .any(|l| l.contains("SetVehicleMod is not available")),
                "{logs:?}"
            );
        }
    }
    let _ = fs::remove_dir_all(root);
}

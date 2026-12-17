//! Server Lua natives for the world clock and weather: `SetWorldTime`, `SetWorldWeather`,
//! `FreezeWorldTime`, `GetWorldTime` and `GetWorldWeather`.
//!
//! The server owns the clock and the weather and sends them to every player; these natives
//! change them the same way the web panel's world policy does, and read the server's live values.

use std::sync::Arc;

use americasm_scripting::{ScriptSide, ServerWorldOp, WorldEnvPatch};
use mlua::{Lua, MultiValue, Table, Value};

use crate::{LockRecover, LuaScriptRuntime, MAX_PENDING_OPS};

/// Longest weather preset name accepted (the server checks the name against its list).
const MAX_WEATHER_NAME: usize = 32;

/// A weather preset name as the server takes it: upper case, letters, digits and `_` only.
pub(crate) fn weather_name(raw: &str) -> Option<String> {
    let name = raw.trim().to_ascii_uppercase();
    (!name.is_empty()
        && name.len() <= MAX_WEATHER_NAME
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    .then_some(name)
}

/// An hour (0-23) and minute (0-59) from script numbers; `None` when out of range.
pub(crate) fn clock_time(hour: f64, minute: Option<f64>) -> Option<(u8, u8)> {
    let whole = |v: f64, max: f64| {
        (v.is_finite() && v.fract() == 0.0 && (0.0..=max).contains(&v)).then_some(v as u8)
    };
    Some((whole(hour, 23.0)?, whole(minute.unwrap_or(0.0), 59.0)?))
}

impl LuaScriptRuntime {
    /// Installs the world clock and weather natives (server only) for `res`.
    pub(crate) fn install_world_env(
        &self,
        globals: &Table,
        lua: &Lua,
        res: &Arc<str>,
    ) -> Result<(), mlua::Error> {
        let queue = |bridge: &Arc<std::sync::Mutex<crate::BridgeState>>,
                     res: &Arc<str>,
                     patch: WorldEnvPatch| {
            let mut br = bridge.lock_recover();
            if br.world_ops.len() < MAX_PENDING_OPS {
                br.world_ops
                    .push((Arc::clone(res), ServerWorldOp::SetWorldEnv(patch)));
                true
            } else {
                false
            }
        };
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "SetWorldTime",
                lua.create_function(move |_, (hour, minute): (f64, Option<f64>)| {
                    let Some((h, m)) = clock_time(hour, minute) else {
                        return Ok(false);
                    };
                    Ok(queue(
                        &bridge,
                        &res,
                        WorldEnvPatch {
                            hour: Some(h),
                            minute: Some(m),
                            ..WorldEnvPatch::default()
                        },
                    ))
                })?,
            )?;
        }
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "SetWorldWeather",
                lua.create_function(move |_, raw: String| {
                    let Some(name) = weather_name(&raw) else {
                        return Ok(false);
                    };
                    Ok(queue(
                        &bridge,
                        &res,
                        WorldEnvPatch {
                            weather: Some(name),
                            ..WorldEnvPatch::default()
                        },
                    ))
                })?,
            )?;
        }
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "FreezeWorldTime",
                lua.create_function(move |_, frozen: bool| {
                    Ok(queue(
                        &bridge,
                        &res,
                        WorldEnvPatch {
                            frozen: Some(frozen),
                            ..WorldEnvPatch::default()
                        },
                    ))
                })?,
            )?;
        }
        Ok(())
    }

    /// The clock and weather as scripts read them, on both sides: `GetWorldTime` and
    /// `GetWorldWeather` (on the client, what the server last sent; nothing while the server does
    /// not control them), and on the client `IsPauseMenuActive` (pause menu, map or settings up).
    pub(crate) fn install_world_env_reads(
        &self,
        globals: &Table,
        lua: &Lua,
    ) -> Result<(), mlua::Error> {
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetWorldTime",
                lua.create_function(move |_, ()| {
                    let br = bridge.lock_recover();
                    let mut out = MultiValue::new();
                    if let Some(env) = &br.world_env {
                        out.push_back(Value::Integer(i64::from(env.hour)));
                        out.push_back(Value::Integer(i64::from(env.minute)));
                        out.push_back(Value::Integer(i64::from(env.second)));
                        out.push_back(Value::Boolean(env.frozen));
                    }
                    Ok(out)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetWorldWeather",
                lua.create_function(move |_, ()| {
                    Ok(bridge
                        .lock_recover()
                        .world_env
                        .as_ref()
                        .map(|e| e.weather.clone()))
                })?,
            )?;
        }
        if self.side == ScriptSide::Client {
            let bridge = self.bridge.clone();
            globals.set(
                "IsPauseMenuActive",
                lua.create_function(move |_, ()| {
                    Ok(bridge
                        .lock_recover()
                        .local_player
                        .as_ref()
                        .is_some_and(|l| l.game_paused))
                })?,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weather_names_are_upper_case_words() {
        assert_eq!(weather_name(" rain "), Some("RAIN".into()));
        assert_eq!(weather_name("EXTRASUNNY"), Some("EXTRASUNNY".into()));
        assert_eq!(weather_name(""), None);
        assert_eq!(weather_name("RAIN; DROP"), None);
        assert_eq!(weather_name(&"A".repeat(33)), None);
    }

    #[test]
    fn clock_times_are_whole_and_in_range() {
        assert_eq!(clock_time(13.0, Some(30.0)), Some((13, 30)));
        assert_eq!(clock_time(0.0, None), Some((0, 0)));
        assert_eq!(clock_time(24.0, None), None);
        assert_eq!(clock_time(12.5, None), None);
        assert_eq!(clock_time(12.0, Some(60.0)), None);
        assert_eq!(clock_time(f64::NAN, None), None);
    }

    #[test]
    fn server_lua_world_env_natives_round_trip_and_stay_server_only() {
        use americasm_resources::ResourceBundle;
        use americasm_scripting::{
            InMemoryHostApi, ScriptRuntime, ScriptSide, ScriptValue, WorldEnvView,
        };
        use std::time::{SystemTime, UNIX_EPOCH};

        let root = std::env::temp_dir().join(format!(
            "americasm_world_env_lua_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("server")).unwrap();
        std::fs::create_dir_all(root.join("client")).unwrap();
        std::fs::write(
            root.join("resource.toml"),
            "[resource]\nname = \"env_demo\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\nclient = [\"client/main.lua\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("server/main.lua"),
            r#"
exports("mutate", function()
    local ok1 = SetWorldTime(14, 30)
    local bad1 = SetWorldTime(25, 0)
    local ok2 = SetWorldWeather("rain")
    local bad2 = SetWorldWeather("rain;drop")
    local ok3 = FreezeWorldTime(true)
    return { ok1 = ok1, bad1 = bad1, ok2 = ok2, bad2 = bad2, ok3 = ok3 }
end)
exports("readEnv", function()
    local h, m, s, frozen = GetWorldTime()
    local w = GetWorldWeather()
    return { h = h, m = m, s = s, frozen = frozen, weather = w }
end)
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("client/main.lua"),
            "exports('hasSetWorldTime', function() return type(SetWorldTime) == 'function' end)\n",
        )
        .unwrap();

        let bundle = ResourceBundle::load_from_dir(&root).unwrap();
        let host = InMemoryHostApi::new();
        host.set_world_env_snapshot(WorldEnvView {
            hour: 9,
            minute: 15,
            second: 45,
            weather: "CLEAR".to_owned(),
            frozen: false,
        });

        let mut srv = LuaScriptRuntime::new(
            ScriptSide::Server,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        srv.load_resource(&bundle, &host).unwrap();
        let read = srv
            .call_export("env_demo", "readEnv", vec![], &host)
            .unwrap();
        let ScriptValue::Map(rm) = read else {
            panic!("expected readEnv map");
        };
        assert_eq!(rm.get("h"), Some(&ScriptValue::Int(9)));
        assert_eq!(rm.get("m"), Some(&ScriptValue::Int(15)));
        assert_eq!(rm.get("s"), Some(&ScriptValue::Int(45)));
        assert_eq!(rm.get("frozen"), Some(&ScriptValue::Bool(false)));
        assert_eq!(
            rm.get("weather"),
            Some(&ScriptValue::Str("CLEAR".to_owned()))
        );

        let mut_res = srv
            .call_export("env_demo", "mutate", vec![], &host)
            .unwrap();
        let ScriptValue::Map(mm) = mut_res else {
            panic!("expected mutate map");
        };
        assert_eq!(mm.get("ok1"), Some(&ScriptValue::Bool(true)));
        assert_eq!(mm.get("bad1"), Some(&ScriptValue::Bool(false)));
        assert_eq!(mm.get("ok2"), Some(&ScriptValue::Bool(true)));
        assert_eq!(mm.get("bad2"), Some(&ScriptValue::Bool(false)));
        assert_eq!(mm.get("ok3"), Some(&ScriptValue::Bool(true)));

        let ops = host.drain_world_ops();
        assert_eq!(ops.len(), 3);
        assert!(matches!(
            &ops[0],
            ServerWorldOp::SetWorldEnv(WorldEnvPatch {
                hour: Some(14),
                minute: Some(30),
                weather: None,
                frozen: None
            })
        ));
        assert!(matches!(
            &ops[1],
            ServerWorldOp::SetWorldEnv(WorldEnvPatch { hour: None, minute: None, weather: Some(w), frozen: None }) if w == "RAIN"
        ));
        assert!(matches!(
            &ops[2],
            ServerWorldOp::SetWorldEnv(WorldEnvPatch {
                hour: None,
                minute: None,
                weather: None,
                frozen: Some(true)
            })
        ));

        // Client side must NOT expose server-only world env mutators.
        let mut cli = LuaScriptRuntime::new(
            ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        cli.load_resource(&bundle, &host).unwrap();
        assert_eq!(
            cli.call_export("env_demo", "hasSetWorldTime", vec![], &host)
                .unwrap(),
            ScriptValue::Bool(false)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn client_lua_reads_the_server_clock_and_the_pause_menu() {
        use americasm_resources::ResourceBundle;
        use americasm_scripting::{
            InMemoryHostApi, LocalPlayerSnapshot, ScriptRuntime, ScriptSide, ScriptValue,
            WorldEnvView,
        };

        let root =
            std::env::temp_dir().join(format!("americasm_world_env_client_{}", std::process::id()));
        std::fs::create_dir_all(root.join("client")).unwrap();
        std::fs::write(
            root.join("resource.toml"),
            "[resource]\nname = \"env_client\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("client/main.lua"),
            r#"
exports("read", function()
    local h, m, s, frozen = GetWorldTime()
    return {
        h = h, m = m, s = s, frozen = frozen, weather = GetWorldWeather(),
        paused = IsPauseMenuActive(),
        setters = type(SetWorldTime) == "function" or type(SetWorldWeather) == "function",
    }
end)
"#,
        )
        .unwrap();
        let bundle = ResourceBundle::load_from_dir(&root).unwrap();
        let host = InMemoryHostApi::new();
        let mut cli = LuaScriptRuntime::new(
            ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        cli.load_resource(&bundle, &host).unwrap();
        let read = |cli: &mut LuaScriptRuntime| {
            let ScriptValue::Map(m) = cli
                .call_export("env_client", "read", vec![], &host)
                .unwrap()
            else {
                panic!("expected a map");
            };
            m
        };

        // Before the server sends a clock: nothing to read, and the menu is not up.
        let m = read(&mut cli);
        assert_eq!(m.get("h"), None);
        assert_eq!(m.get("paused"), Some(&ScriptValue::Bool(false)));
        assert_eq!(m.get("setters"), Some(&ScriptValue::Bool(false)));

        host.set_world_env_snapshot(WorldEnvView {
            hour: 21,
            minute: 5,
            second: 30,
            weather: "RAIN".to_owned(),
            frozen: true,
        });
        let snap = LocalPlayerSnapshot {
            game_paused: true,
            ..LocalPlayerSnapshot::default()
        };
        host.set_local_player_snapshot(snap.clone());
        cli.sync_local_player_snapshot(snap);
        cli.tick(50, &host).unwrap();
        let m = read(&mut cli);
        assert_eq!(m.get("h"), Some(&ScriptValue::Int(21)));
        assert_eq!(m.get("m"), Some(&ScriptValue::Int(5)));
        assert_eq!(m.get("s"), Some(&ScriptValue::Int(30)));
        assert_eq!(m.get("frozen"), Some(&ScriptValue::Bool(true)));
        assert_eq!(m.get("weather"), Some(&ScriptValue::Str("RAIN".to_owned())));
        assert_eq!(m.get("paused"), Some(&ScriptValue::Bool(true)));

        let _ = std::fs::remove_dir_all(&root);
    }
}

//! Exercise the real resource VMs with the same hosts across one hundred restarts.
use std::fs;

use americasm_proto::NetEntityId;
use americasm_resources::ResourceBundle;
use americasm_script_lua::{LuaScriptRuntime, sandbox::LuaSandboxConfig};
use americasm_scripting::{
    InMemoryHostApi, ScriptEvent, ScriptHostApi, ScriptRuntime, ScriptSide, ServerWorldOp,
};

const NAME: &str = "restart-check";

#[test]
fn one_hundred_lua_restarts_release_entities_timers_events_and_nui() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_restart_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("resource.toml"),
        r#"
[resource]
name = "restart-check"
api_version = 2
version = "1.0.0"
[capabilities]
entity_spawn = true
nui = true
[scripts]
server = ["server.lua"]
client = ["client.lua"]
"#,
    )
    .unwrap();
    fs::write(
        dir.join("server.lua"),
        r#"
SpawnServerVehicle(0x412894d2, 1.0, 2.0, 3.0, 0.0)
AddEventHandler("probe", function() print("probe") end)
SetTimeout(10, function() print("short") end)
SetTimeout(100, function() print("stale") end)
"#,
    )
    .unwrap();
    fs::write(
        dir.join("client.lua"),
        r#"
RegisterNUICallback("probe", function(_, cb) cb({ok=true}) end)
SetNuiFocus(true, true)
SetNuiFocusKeepInput(true)
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let server = InMemoryHostApi::new();
    let client = InMemoryHostApi::new();
    let mut srv = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    let mut ui = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    let event = ScriptEvent {
        name: "probe".into(),
        source: None,
        args: vec![],
    };
    for cycle in 0..=100 {
        srv.load_resource(&bundle, &server).unwrap();
        ui.load_resource(&bundle, &client).unwrap();
        assert_eq!(client.registered_nui_callbacks().len(), 1);
        assert_eq!(client.nui_focus_owner().as_deref(), Some(NAME));
        assert_eq!(server.total_owned_handles(), 1);
        srv.dispatch_event(&event, &server).unwrap();
        srv.tick(20, &server).unwrap();
        let logs = server.drain_logs();
        let messages: Vec<_> = logs.iter().map(|(_, msg)| msg.as_str()).collect();
        assert_eq!(messages, ["probe", "short"], "cycle {cycle}");
        let ops = server.drain_world_ops();
        let [ServerWorldOp::SpawnServerVehicle { net_id, .. }] = ops.as_slice() else {
            panic!("expected one vehicle at cycle {cycle}")
        };
        for _ in 0..512 {
            assert!(
                server
                    .set_vehicle_dirt("traffic", NetEntityId(1), 0.1)
                    .unwrap()
            );
        }
        srv.unload_resource_with_host(NAME, &server).unwrap();
        ui.unload_resource_with_host(NAME, &client).unwrap();
        assert_eq!(client.total_owned_handles(), 0);
        assert_eq!(server.total_owned_handles(), 0);
        assert!(client.registered_nui_callbacks().is_empty());
        assert_eq!(client.nui_focus_owner(), None);
        let focus = client.drain_nui_focus_updates();
        assert_eq!(focus.len(), 2);
        assert!(focus[0].has_focus && !focus[1].has_focus);
        let input = client.drain_nui_keep_input_updates();
        assert_eq!(input.len(), 2);
        assert!(input[0].keep_input && !input[1].keep_input);
        srv.dispatch_event(&event, &server).unwrap();
        srv.tick(200, &server).unwrap();
        assert!(server.drain_logs().is_empty());
        assert_eq!(server.drain_world_ops().len(), 512);
        assert!(
            matches!(server.drain_world_ops().as_slice(),
                [ServerWorldOp::DeleteServerVehicle { net_id: deleted }] if deleted == net_id
            ),
            "lost vehicle cleanup at cycle {cycle}"
        );
        assert!(server.drain_world_ops().is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

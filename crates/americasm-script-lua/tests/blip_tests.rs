//! FiveM blip natives in client Lua: creation, setters, getters, the name text command and
//! argument checks, against the in-memory host.

use std::fs;

use americasm_proto::{BagTarget, BagValue, PlayerId};
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::blips::joaat;
use americasm_scripting::{
    InMemoryHostApi, LocalPlayerSnapshot, ScriptHostApi, ScriptRuntime, ScriptSide,
};

fn load_client(name: &str, lua: &str) -> (LuaScriptRuntime, InMemoryHostApi) {
    let root = std::env::temp_dir().join(format!(
        "americasm_lua_blips_{name}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = root.join(name);
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        format!(
            "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(res_dir.join("client/main.lua"), lua).unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    let snap = LocalPlayerSnapshot {
        player_id: PlayerId(3),
        pos: [10.0, 20.0, 5.0],
        vehicles: vec![americasm_scripting::ScriptVehicle {
            net_id: 42,
            pos: [70.0, 80.0, 9.0],
            ..Default::default()
        }],
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap.clone());
    rt.sync_local_player_snapshot(snap);
    rt.load_resource(&bundle, &host).unwrap();
    (rt, host)
}

fn bag(host: &InMemoryHostApi, key: &str) -> Option<BagValue> {
    host.get_state_bag(BagTarget::Global, key)
}

#[test]
fn setters_style_a_blip_and_reach_the_host() {
    let (_rt, host) = load_client(
        "blips-style",
        r#"
local b = AddBlipForCoord(100.0, 200.0, 30.0)
GlobalState.sprite_ok = SetBlipSprite(b, 50)
SetBlipColour(b, 3)
SetBlipScale(b, 1.5)
SetBlipAsShortRange(b, true)
SetBlipDisplay(b, 4)
SetBlipCategory(b, 10)
SetBlipAlpha(b, 300)
SetBlipRoute(b, true)
SetBlipRouteColour(b, 5)
BeginTextCommandSetBlipName("STRING")
AddTextComponentString("Main ")
AddTextComponentSubstringPlayerName("Garage")
GlobalState.named = EndTextCommandSetBlipName(b)
GlobalState.sprite = GetBlipSprite(b)
GlobalState.colour = GetBlipColour(b)
GlobalState.alpha = GetBlipAlpha(b)
GlobalState.exists = DoesBlipExist(b)
local c = GetBlipCoords(b)
GlobalState.cx = c.x
"#,
    );
    let blips = host.blips();
    assert_eq!(blips.len(), 1);
    let b = &blips[0];
    assert_eq!(b.sprite, joaat("BLIP_STYLE_GARAGE"));
    assert_eq!(b.label, "Main Garage");
    assert_eq!(b.color, 3);
    assert_eq!(b.look.rgb, Some([93, 182, 229]));
    assert_eq!(b.look.scale, Some(1.5));
    assert!(b.look.short_range);
    assert_eq!(b.look.display, Some(4));
    assert_eq!(b.look.category, Some(10));
    assert_eq!(b.look.alpha, Some(255), "alpha is clamped");
    assert!(b.look.route);
    assert_eq!(b.look.route_colour, Some(5));
    assert_eq!(bag(&host, "sprite_ok"), Some(BagValue::Bool(true)));
    assert_eq!(bag(&host, "named"), Some(BagValue::Bool(true)));
    assert_eq!(bag(&host, "sprite"), Some(BagValue::Int(50)));
    assert_eq!(bag(&host, "colour"), Some(BagValue::Int(3)));
    assert_eq!(bag(&host, "alpha"), Some(BagValue::Int(255)));
    assert_eq!(bag(&host, "exists"), Some(BagValue::Bool(true)));
    assert_eq!(bag(&host, "cx"), Some(BagValue::Float(100.0)));
}

#[test]
fn raw_styles_unknown_ids_and_bad_arguments() {
    let (_rt, host) = load_client(
        "blips-args",
        r#"
local b = AddBlipForCoord(1.0, 2.0, 3.0)
SetBlipSpriteRaw(b, "BLIP_STYLE_ENEMY")
GlobalState.raw = GetBlipSprite(b)
local u = AddBlipForCoord(4.0, 5.0, 6.0)
SetBlipSprite(u, 60)
GlobalState.unknown = GetBlipSprite(u)
SetBlipColour(u, 0xff8800)
GlobalState.bad_id = SetBlipColour(0, 1)
GlobalState.bad_scale = SetBlipScale(u, "big")
GlobalState.bad_alpha = SetBlipAlpha(u, nil)
GlobalState.no_blip = SetBlipSprite(999, 50)
GlobalState.removed = RemoveBlip(b)
GlobalState.gone = DoesBlipExist(b)
GlobalState.set_gone = SetBlipColour(b, 1)
GlobalState.radius_bad = AddBlipForRadius(1.0, 2.0, 3.0, -5.0)
GlobalState.entity_bad = AddBlipForEntity(0)
"#,
    );
    assert_eq!(
        bag(&host, "raw"),
        Some(BagValue::Int(i64::from(joaat("BLIP_STYLE_ENEMY"))))
    );
    // An unlisted FiveM id passes through as it is.
    assert_eq!(bag(&host, "unknown"), Some(BagValue::Int(60)));
    for key in [
        "bad_id",
        "bad_scale",
        "bad_alpha",
        "no_blip",
        "gone",
        "set_gone",
    ] {
        assert_eq!(bag(&host, key), Some(BagValue::Bool(false)), "{key}");
    }
    assert_eq!(bag(&host, "removed"), Some(BagValue::Bool(true)));
    assert_eq!(bag(&host, "radius_bad"), Some(BagValue::Int(0)));
    assert_eq!(bag(&host, "entity_bad"), Some(BagValue::Int(0)));
    let blips = host.blips();
    assert_eq!(blips.len(), 1);
    assert_eq!(blips[0].sprite, 60);
    assert_eq!(blips[0].look.rgb, Some([0xff, 0x88, 0x00]));
}

#[test]
fn entity_and_radius_blips() {
    let (_rt, host) = load_client(
        "blips-entity",
        r#"
local e = AddBlipForEntity(3)
local c = GetBlipCoords(e)
GlobalState.ey = c.y
local r = AddBlipForRadius(50.0, 60.0, 7.0, 120.0)
SetBlipCoords(r, 51.0, 61.0, 8.0)
"#,
    );
    let blips = host.blips();
    assert_eq!(blips.len(), 2);
    let entity = blips.iter().find(|b| b.look.entity.is_some()).unwrap();
    assert_eq!(entity.look.entity, Some(3));
    assert_eq!(entity.pos, [10.0, 20.0, 5.0]);
    let radius = blips.iter().find(|b| b.look.radius.is_some()).unwrap();
    assert_eq!(radius.look.radius, Some(120.0));
    assert_eq!(radius.pos, [51.0, 61.0, 8.0]);
    assert_eq!(bag(&host, "ey"), Some(BagValue::Float(20.0)));
}

#[test]
fn another_resources_blip_cannot_be_styled() {
    let (mut rt, host) = load_client(
        "blips-owner",
        r#"
GlobalState.mine = AddBlipForCoord(1.0, 2.0, 3.0)
"#,
    );
    let id = match bag(&host, "mine") {
        Some(BagValue::Int(id)) => id,
        other => panic!("{other:?}"),
    };
    let root =
        std::env::temp_dir().join(format!("americasm_lua_blips_other_{}", std::process::id()));
    let res_dir = root.join("blips-other");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"blips-other\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        res_dir.join("client/main.lua"),
        format!("GlobalState.stolen = SetBlipColour({id}, 1)\nGlobalState.removed_other = RemoveBlip({id})\n"),
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(bag(&host, "stolen"), Some(BagValue::Bool(false)));
    assert_eq!(bag(&host, "removed_other"), Some(BagValue::Bool(false)));
    assert_eq!(host.blips()[0].look.rgb, None);
}

#[test]
fn coords_bounds_text_truncation_and_unload_cleanup() {
    let (mut rt, host) = load_client(
        "blips-hardening",
        r#"
GlobalState.oob_add = AddBlipForCoord(999999.0, 0.0, 0.0)
local b = AddBlipForCoord(10.0, 20.0, 30.0)
GlobalState.oob_move = SetBlipCoords(b, 999999.0, 0.0, 0.0)
BeginTextCommandSetBlipName("STRING")
AddTextComponentString(string.rep("X", 500) .. "\0\n\t")
GlobalState.named_long = EndTextCommandSetBlipName(b)
GlobalState.blip_id = b
"#,
    );
    assert_eq!(bag(&host, "oob_add"), Some(BagValue::Int(0)));
    assert_eq!(bag(&host, "oob_move"), Some(BagValue::Bool(false)));
    assert_eq!(bag(&host, "named_long"), Some(BagValue::Bool(true)));
    let blips = host.blips();
    assert_eq!(blips.len(), 1);
    assert_eq!(blips[0].pos, [10.0, 20.0, 30.0]);
    assert_eq!(blips[0].label.len(), americasm_scripting::blips::BLIP_NAME_MAX_BYTES);
    assert!(!blips[0].label.chars().any(char::is_control));

    // Disposing the resource removes its blips cleanly from host + runtime.
    let report = rt.unload_resource_with_host("blips-hardening", &host).unwrap();
    assert!(report.total_disposed() >= 1);
    assert!(host.blips().is_empty());
}

#[test]
fn a_vehicle_blip_follows_the_vehicle() {
    let (_rt, host) = load_client(
        "blips-vehicle",
        r#"
local v = AddBlipForEntity(0x100000 + 42)
local c = GetBlipCoords(v)
GlobalState.vx = c.x
GlobalState.unknown = AddBlipForEntity(0x100000 + 7)
"#,
    );
    let blips = host.blips();
    let veh = blips.iter().find(|b| b.look.vehicle == Some(42)).unwrap();
    assert_eq!((veh.look.entity, veh.pos), (None, [70.0, 80.0, 9.0]));
    assert_eq!(bag(&host, "vx"), Some(BagValue::Float(70.0)));
    // A vehicle not known yet still gets its blip; the client places it once it is seen.
    assert!(blips.iter().any(|b| b.look.vehicle == Some(7)));
}

#[test]
fn a_vehicle_blip_reads_where_the_vehicle_is_now() {
    let (mut rt, host) = load_client(
        "blips-vehicle-moves",
        r#"
local v = AddBlipForEntity(0x100000 + 42)
RegisterCommand("where", function()
    GlobalState.wx = GetBlipCoords(v).x
end, false)
"#,
    );
    let moved = LocalPlayerSnapshot {
        player_id: PlayerId(3),
        vehicles: vec![americasm_scripting::ScriptVehicle {
            net_id: 42,
            pos: [75.0, 80.0, 9.0],
            ..Default::default()
        }],
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(moved.clone());
    rt.sync_local_player_snapshot(moved);
    rt.dispatch_command(PlayerId(3), "where", &[], "where", &host)
        .unwrap();
    assert_eq!(bag(&host, "wx"), Some(BagValue::Float(75.0)));
}

#[test]
fn set_blip_coords_detaches_vehicle_blip() {
    let (mut rt, host) = load_client(
        "blips-vehicle-detach",
        r#"
local v = AddBlipForEntity(0x100000 + 42)
GlobalState.before_x = GetBlipCoords(v).x
GlobalState.moved = SetBlipCoords(v, 123.0, 456.0, 7.0)
GlobalState.after_x = GetBlipCoords(v).x
RegisterCommand("check_detached", function()
    local c = GetBlipCoords(v)
    GlobalState.after_move_x = c.x
    GlobalState.after_move_y = c.y
end, false)
"#,
    );
    assert_eq!(bag(&host, "before_x"), Some(BagValue::Float(70.0)));
    assert_eq!(bag(&host, "moved"), Some(BagValue::Bool(true)));
    assert_eq!(bag(&host, "after_x"), Some(BagValue::Float(123.0)));
    let blips = host.blips();
    assert_eq!(blips.len(), 1);
    assert_eq!(blips[0].look.vehicle, None);
    assert_eq!(blips[0].look.entity, None);
    assert_eq!(blips[0].pos, [123.0, 456.0, 7.0]);

    // Even after the vehicle moves, the detached blip stays at the fixed coordinates.
    let moved = LocalPlayerSnapshot {
        player_id: PlayerId(3),
        vehicles: vec![americasm_scripting::ScriptVehicle {
            net_id: 42,
            pos: [999.0, 888.0, 9.0],
            ..Default::default()
        }],
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(moved.clone());
    rt.sync_local_player_snapshot(moved);
    rt.dispatch_command(PlayerId(3), "check_detached", &[], "check_detached", &host)
        .unwrap();
    assert_eq!(bag(&host, "after_move_x"), Some(BagValue::Float(123.0)));
    assert_eq!(bag(&host, "after_move_y"), Some(BagValue::Float(456.0)));
}

#[test]
fn banking_location_vector_creates_a_blip_at_its_coordinates() {
    let (_rt, host) = load_client(
        "banking-blip",
        concat!(
            "local compat = (function()\n",
            include_str!("../../../resources/americasm-compat-fivem/shared/compat.lua"),
            "\nend)()\n",
            r#"
local vector3 = compat.vector3
local Config = { locations = { vector3(149.05, -1041.3, 29.37) } }
for i = 1, #Config.locations do
    local blip = AddBlipForCoord(Config.locations[i])
    assert(DoesBlipExist(blip))
end
local styled = AddBlipForCoord({ x = 1, y = 2, z = 3 }, "Branch", 50, 3)
assert(GetBlipSprite(styled) == 50)
assert(GetBlipColour(styled) == 3)
assert(not pcall(AddBlipForCoord, { x = 10, y = 20 }))
assert(AddBlipForCoord({ x = 0/0, y = 20, z = 30 }) == 0)
"#,
        ),
    );
    let blips = host.blips();
    assert_eq!(blips.len(), 2);
    assert!(blips.iter().any(|b| b.pos == [149.05, -1041.3, 29.37]));
    assert!(
        blips
            .iter()
            .any(|b| b.pos == [1.0, 2.0, 3.0] && b.label == "Branch")
    );
}

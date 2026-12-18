//! Server entity natives of the compatibility layer, as a converted resource sees them: car and
//! ped lists, seats, live car position and heading, player health and rotation.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use americasm_proto::PlayerId;
use americasm_resources::ResourceBundle;
use americasm_script_lua::{LuaScriptRuntime, sandbox::LuaSandboxConfig};
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptRuntime, ScriptSide, ScriptValue, ScriptVehicle,
};

const COMPAT: &str = "americasm-compat-fivem";

const PROBE_TOML: &str = r#"[resource]
api_version = 2
name = "entity-probe"
version = "0.1.0"
dependencies = ["americasm-compat-fivem"]

[imports]
shared = ["@americasm-compat-fivem/shared/compat.lua"]
server = [
    "@americasm-compat-fivem/server/compat.lua",
    "@americasm-compat-fivem/server/install.lua",
]

[scripts]
server = ["server/main.lua"]
"#;

const PROBE_LUA: &str = r#"
exports("probe", function()
    local car = GetEntityCoords(7)
    local list = function(t) return table.concat(t, ",") end
    return {
        vehicles = list(GetAllVehicles()),
        peds = list(GetAllPeds()),
        objects = #GetAllObjects(),
        driverCar = GetVehiclePedIsIn(3, false),
        walkerCar = GetVehiclePedIsIn(5, false),
        driver = GetPedInVehicleSeat(7, -1),
        passenger = GetPedInVehicleSeat(7, 0),
        emptyCar = GetPedInVehicleSeat(8, -1),
        carX = car.x, carY = car.y, carZ = car.z,
        carHeading = GetEntityHeading(7),
        carYaw = GetEntityRotation(7).z,
        playerIsPlayer = IsPedAPlayer(3),
        strangerIsPlayer = IsPedAPlayer(99),
        health = GetEntityHealth(3),
        playerX = GetEntityCoords(5).x,
        carExists = DoesEntityExist(7),
        carType = GetEntityType(7),
        carModel = GetEntityModel(7),
        ghostExists = DoesEntityExist(99),
        ghostType = GetEntityType(99),
    }
end)
"#;

fn probe() -> BTreeMap<String, ScriptValue> {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..Default::default()
        },
    );
    rt.sync_host_cache(
        [(PlayerId(3), [1.0, 2.0, 3.0]), (PlayerId(5), [40.0, 12.0, 32.0])].into(),
        [],
    );
    rt.sync_player_healths([(PlayerId(3), 150.0), (PlayerId(5), 200.0)].into());
    rt.sync_world_vehicles(vec![
        ScriptVehicle {
            net_id: 7,
            model: 0x1234,
            pos: [100.0, 200.0, 30.0],
            // 270 degrees.
            heading: 1.5 * std::f32::consts::PI,
            occupants: vec![(0, PlayerId(3))],
            ..ScriptVehicle::default()
        },
        ScriptVehicle {
            net_id: 8,
            ..ScriptVehicle::default()
        },
    ]);

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
    let compat = ResourceBundle::load_from_dir(&root.join(COMPAT)).unwrap();
    rt.load_resource(&compat, &host).unwrap();
    let mut loaded = BTreeMap::new();
    loaded.insert(COMPAT.to_owned(), compat);

    let dir = std::env::temp_dir().join(format!(
        "americasm_compat_entities_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(dir.join("resource.toml"), PROBE_TOML).unwrap();
    fs::write(dir.join("server/main.lua"), PROBE_LUA).unwrap();
    let mut bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    bundle.resolve_imports_from(&loaded).unwrap();
    rt.load_resource(&bundle, &host).unwrap();
    let out = match rt.call_export("entity-probe", "probe", vec![], &host).unwrap() {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let _ = fs::remove_dir_all(&dir);
    out
}

fn num(m: &BTreeMap<String, ScriptValue>, key: &str) -> f64 {
    match m.get(key) {
        Some(ScriptValue::Int(i)) => *i as f64,
        Some(ScriptValue::Float(f)) => *f,
        other => panic!("{key}: {other:?}"),
    }
}

#[test]
fn server_entity_natives_see_cars_seats_and_players() {
    let m = probe();
    let get = |k: &str| m.get(k).cloned().unwrap_or(ScriptValue::Null);
    assert_eq!(get("vehicles"), ScriptValue::Str("7,8".into()));
    assert_eq!(get("peds"), ScriptValue::Str("3,5".into()));
    assert_eq!(get("objects"), ScriptValue::Int(0));
    assert_eq!(get("driverCar"), ScriptValue::Int(7));
    assert_eq!(get("walkerCar"), ScriptValue::Int(0));
    // Seat -1 is the driver here, seat 0 in AmericasM.
    assert_eq!(get("driver"), ScriptValue::Int(3));
    assert_eq!(get("passenger"), ScriptValue::Int(0));
    assert_eq!(get("emptyCar"), ScriptValue::Int(0));
    assert_eq!(get("playerIsPlayer"), ScriptValue::Bool(true));
    assert_eq!(get("strangerIsPlayer"), ScriptValue::Bool(false));
    assert_eq!(num(&m, "health"), 150.0);
    // A car the resource did not spawn: where the server has it now.
    assert_eq!(
        (num(&m, "carX"), num(&m, "carY"), num(&m, "carZ")),
        (100.0, 200.0, 30.0)
    );
    assert!((num(&m, "carHeading") - 270.0).abs() < 0.01);
    assert!((num(&m, "carYaw") + 90.0).abs() < 0.01);
    // Players still come first.
    assert_eq!(num(&m, "playerX"), 40.0);
    // Cars the server knows but this resource did not spawn exist, with their type and model.
    assert_eq!(get("carExists"), ScriptValue::Bool(true));
    assert_eq!(num(&m, "carType"), 2.0);
    assert_eq!(num(&m, "carModel"), 4660.0);
    assert_eq!(get("ghostExists"), ScriptValue::Bool(false));
    assert_eq!(num(&m, "ghostType"), 0.0);
}

const CLIENT_TOML: &str = r#"[resource]
api_version = 2
name = "client-probe"
version = "0.1.0"
dependencies = ["americasm-compat-fivem"]

[imports]
shared = ["@americasm-compat-fivem/shared/compat.lua"]
client = [
    "@americasm-compat-fivem/client/compat.lua",
    "@americasm-compat-fivem/client/install.lua",
]

[scripts]
client = ["client/main.lua"]
"#;

const CLIENT_LUA: &str = r#"
exports("probe", function()
    TriggerLatentEvent("probe:latent", 50000, "x", "y")
    DoScreenFadeOut(1000)
    local fadingOut = IsScreenFadingOut()
    local notYetOut = not IsScreenFadedOut()
    DoScreenFadeOut(0)
    local fadedOut = IsScreenFadedOut()
    return {
        session = NetworkIsSessionStarted(),
        notYetOut = notYetOut,
        fadingOut = fadingOut, fadedOut = fadedOut,
        compatFadedOut = Compat.IsScreenFadedOut(),
        nuiString = type(SendNuiMessage),
    }
end)

exports("fadeState", function()
    return { fadedIn = IsScreenFadedIn(), fadingIn = IsScreenFadingIn(), fadedOut = IsScreenFadedOut() }
end)
"#;

/// A second resource on the same client: it ends the fade the first one started.
const OTHER_TOML: &str = r#"[resource]
api_version = 2
name = "client-probe-b"
version = "0.1.0"
dependencies = ["americasm-compat-fivem"]

[imports]
shared = ["@americasm-compat-fivem/shared/compat.lua"]
client = [
    "@americasm-compat-fivem/client/compat.lua",
    "@americasm-compat-fivem/client/install.lua",
]

[scripts]
client = ["client/main.lua"]
"#;

const OTHER_LUA: &str = r#"
exports("fadeIn", function()
    local sawOut = IsScreenFadedOut()
    DoScreenFadeIn(0)
    return { sawOut = sawOut }
end)
"#;

#[test]
fn client_session_latent_event_nui_string_and_screen_fades() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..Default::default()
        },
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
    let compat = ResourceBundle::load_from_dir(&root.join(COMPAT)).unwrap();
    rt.load_resource(&compat, &host).unwrap();
    let mut loaded = BTreeMap::new();
    loaded.insert(COMPAT.to_owned(), compat);

    let dir = std::env::temp_dir().join(format!(
        "americasm_compat_client_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(dir.join("resource.toml"), CLIENT_TOML).unwrap();
    fs::write(dir.join("client/main.lua"), CLIENT_LUA).unwrap();
    let mut bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    bundle.resolve_imports_from(&loaded).unwrap();
    rt.load_resource(&bundle, &host).unwrap();
    let other_dir = dir.with_extension("b");
    fs::create_dir_all(other_dir.join("client")).unwrap();
    fs::write(other_dir.join("resource.toml"), OTHER_TOML).unwrap();
    fs::write(other_dir.join("client/main.lua"), OTHER_LUA).unwrap();
    let mut other = ResourceBundle::load_from_dir(&other_dir).unwrap();
    other.resolve_imports_from(&loaded).unwrap();
    rt.load_resource(&other, &host).unwrap();
    let call = |rt: &mut LuaScriptRuntime, res: &str, name: &str| match rt
        .call_export(res, name, vec![], &host)
        .unwrap()
    {
        ScriptValue::Map(m) => m,
        other => panic!("{name}: {other:?}"),
    };
    let m = call(&mut rt, "client-probe", "probe");
    // One fade per client: the other resource sees it, ends it, and the first sees that.
    let b = call(&mut rt, "client-probe-b", "fadeIn");
    let after = call(&mut rt, "client-probe", "fadeState");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&other_dir);
    assert_eq!(b.get("sawOut"), Some(&ScriptValue::Bool(true)), "{b:?}");
    assert_eq!(after.get("fadedIn"), Some(&ScriptValue::Bool(true)), "{after:?}");
    assert_eq!(after.get("fadingIn"), Some(&ScriptValue::Bool(false)), "{after:?}");
    assert_eq!(after.get("fadedOut"), Some(&ScriptValue::Bool(false)), "{after:?}");
    // The latent event goes out as a normal local event, with its arguments.
    assert!(
        host.drain_outbound_events().iter().any(|e| matches!(e,
            OutboundEvent::Local { name, args, .. } if name == "probe:latent"
                && args == &[ScriptValue::Str("x".into()), ScriptValue::Str("y".into())])),
        "latent event not sent"
    );
    let get = |k: &str| m.get(k).cloned().unwrap_or(ScriptValue::Null);
    assert_eq!(get("session"), ScriptValue::Bool(true));
    assert_eq!(get("notYetOut"), ScriptValue::Bool(true), "{m:?}");
    assert_eq!(get("fadingOut"), ScriptValue::Bool(true));
    assert_eq!(get("fadedOut"), ScriptValue::Bool(true));
    assert_eq!(get("compatFadedOut"), ScriptValue::Bool(true));
    assert_eq!(get("nuiString"), ScriptValue::Str("function".into()));
}

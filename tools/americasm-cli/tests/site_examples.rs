//! Execute the exact example scripts. Spies make dropped events and rejected host calls observable.
use std::path::{Path, PathBuf};

use americasm_resources::ResourceManifest;
use mlua::Lua;

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")
}

#[test]
fn readme_hello_sends_a_chat_line_only_to_the_caller() -> mlua::Result<()> {
    let readme = include_str!("../../../README.md").replace("\r\n", "\n");
    let script = readme
        .split_once("```lua\n")
        .and_then(|(_, block)| block.split_once("\n```"))
        .expect("README Lua example")
        .0;
    let lua = Lua::new();
    lua.load(
        r#"
        function RegisterCommand(name, cb) if name == "hello" then hello = cb end end
        function AddEventHandler() end
        function TriggerClientEvent(event, target, who, text)
            assert(event == "cta:ui:chatMessage", "unhandled chat event: " .. event)
            assert(target == 7 and type(who) == "string" and type(text) == "string" and #text > 0)
            sent = (sent or 0) + 1
        end
        "#,
    )
    .exec()?;
    lua.load(script).set_name("README.md").exec()?;
    lua.load("hello(7, {}, 'hello') assert(sent == 1)").exec()
}

#[test]
fn validate_and_run_example_vms() {
    let report = americasm_cli::validate_path(&examples(), None).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.resources_checked, 6);
    for entry in std::fs::read_dir(examples()).unwrap() {
        let path = entry.unwrap().path();
        if path.join("resource.toml").is_file() {
            let report = americasm_cli::run_resource_tests(&path, None).unwrap();
            assert!(
                report.test_files_executed > 0,
                "missing event test in {path:?}"
            );
        }
    }
}

fn scenario(example: &str, client: bool, test: &str) -> mlua::Result<()> {
    let path = examples().join(format!("example-{example}"));
    let manifest = ResourceManifest::load(&path.join("resource.toml")).unwrap();
    let lua = Lua::new();
    lua.load(
        r#"
        events, calls, source, now = {}, {}, 7, 100
        os.time = function() return now end
        function RegisterNetEvent() end
        function AddEventHandler(name, cb) events[name] = cb end
        function RegisterCommand(name, cb) events[name] = cb end
        function RegisterKeyMapping() end
        function RegisterNUICallback(name, cb) events[name] = cb end
        function OnTick(cb) events.tick = cb end
        function TriggerClientEvent(...) calls[#calls+1] = {...} end
        TriggerServerEvent = TriggerClientEvent
        function SetPlayerCoords(_, x, y, z) pos = {x,y,z} return true end
        function GetPlayerCoords(id)
            if pos and (id == nil or id == 7) then return table.unpack(pos) end
        end
        function AddBlipForCoord() return 1 end
        function RemoveBlip() end
        function ShowHelpText() end
        function ShowNotification(msg) toast = msg end
        function GetPlayerRoutingBucket() return bucket or 0 end
        function SetPlayerRoutingBucket(_, id) bucket = id return true end
        function SetStateBag() end
        function SetPlayerHealth() end
        function RevivePlayer() revived = true end
        function AddPlayerMoney(_, _, amount)
            payments = (payments or 0) + 1
            if reject then return false, "offline" end
            return true, amount
        end
        function SendNUIMessage(msg) page = msg end
        function SetNuiFocus(active) focused = active end
    "#,
    )
    .exec()?;
    let scripts = manifest.scripts;
    let side = if client {
        scripts.client
    } else {
        scripts.server
    };
    for file in scripts.shared.iter().chain(&side) {
        let script = path.join(file);
        lua.load(std::fs::read_to_string(&script).unwrap())
            .set_name(script.to_string_lossy())
            .exec()?;
    }
    lua.load(test).exec()
}

#[test]
fn race_checks_local_player_instead_of_slot_zero() -> mlua::Result<()> {
    scenario(
        "race",
        true,
        r#"
        events["example_race:setCheckpoint"](1, #RaceTrack.checkpoints)
        local cp = RaceTrack.checkpoints[1]
        pos = {cp.x,cp.y,cp.z}
        events.tick()
        assert(#calls == 1 and calls[1][1] == "example_race:reachCheckpoint")
    "#,
    )
}

#[test]
fn race_requires_a_position_and_finishes_without_compat_globals() -> mlua::Result<()> {
    scenario(
        "race",
        false,
        r#"
        events["example_race:start"]()
        pos, calls = nil, {}
        events["example_race:reachCheckpoint"](1)
        assert(#calls == 0, "missing position advanced a checkpoint")
        for i,cp in ipairs(RaceTrack.checkpoints) do
            pos = {cp.x,cp.y,cp.z}
            now = now + 5
            events["example_race:reachCheckpoint"](i)
        end
        events["example_race:getTop"]()
        assert(calls[#calls][3]:find('#1', 1, true))
    "#,
    )
}

#[test]
fn failed_delivery_does_not_pay_or_advance() -> mlua::Result<()> {
    scenario(
        "job",
        false,
        r#"
        events["example_job:start"]()
        local stop = CourierConfig.stops[calls[1][3]]
        now = now + 10
        events["example_job:deliver"]()
        assert(not payments, "paid without a position")
        pos, reject = {stop.x,stop.y,stop.z}, true
        events["example_job:deliver"]()
        assert(payments == 1 and not calls[#calls][3]:find("Paid"))
        reject = false
        events["example_job:deliver"]()
        assert(payments == 2 and calls[#calls][3]:find("Paid"))
        events["example_job:deliver"]()
        assert(payments == 2)
    "#,
    )
}

#[test]
fn arena_uses_native_death_hook_and_restores_bucket() -> mlua::Result<()> {
    scenario(
        "deathmatch-buckets",
        false,
        r#"
        pos = {12,13,14}
        events["example_dm:join"]()
        assert(bucket == DmArena.bucket)
        assert(#calls[#calls][3] <= 37, calls[#calls][3])
        events.playerDied(7, 0)
        assert(revived)
        events["example_dm:leave"]()
        assert(bucket == 0 and pos[1] == 12)
    "#,
    )
}

#[test]
fn local_drop_hook_receives_id_as_argument() -> mlua::Result<()> {
    scenario(
        "freeroam",
        false,
        r#"
        events["example_freeroam:requestTeleport"]("station")
        assert(pos)
        source, pos = 0, nil
        events.playerDropped(7)
        source = 7
        events["example_freeroam:requestTeleport"]("station")
        assert(pos, "previous session's cooldown persisted")
    "#,
    )
}

#[test]
fn menu_releases_input_on_cancel() -> mlua::Result<()> {
    scenario(
        "nui-menu",
        true,
        r#"
        events.nui_example()
        assert(focused and page.open)
        events.close()
        assert(not focused and not page.open)
    "#,
    )
}

#[test]
fn prop_api_receives_an_options_table_and_cleans_up() -> mlua::Result<()> {
    scenario(
        "custom-content",
        false,
        r#"
        local active = 0
        function IsPlayerAceAllowed() return true end
        function SpawnWorldProp(_, _, _, _, _, opts)
            assert(type(opts) == "table" and opts.frozen)
            active = active+1
            return active
        end
        function DeleteWorldProp() active = active-1 end
        function GetCurrentResourceName() return "example-custom-content" end
        events["example_custom:spawnProps"]()
        assert(active > 0)
        assert(#calls[#calls][3] <= 31, calls[#calls][3])
        local initial = active
        events["example_custom:spawnProps"]()
        assert(active == initial and #calls[#calls][3] <= 31, calls[#calls][3])
        events.onResourceStop("example-custom-content")
        assert(active == 0)
    "#,
    )
}

#[test]
fn arena_declares_routing_and_menu_uses_numeric_request_ids() {
    let arena =
        ResourceManifest::load(&examples().join("example-deathmatch-buckets/resource.toml"))
            .unwrap();
    assert!(arena.capabilities.routing_buckets);
    let menu = std::fs::read_to_string(examples().join("example-nui-menu/ui/app.js")).unwrap();
    assert!(menu.contains("reqId: reqCounter,"));
}

#[test]
fn menu_choices_are_read_only_and_reply_only_to_the_caller() -> mlua::Result<()> {
    scenario(
        "nui-menu",
        false,
        r#"
        events["example_nui:runAction"]("heal")
        assert(calls[1][3] == false)
        events["example_nui:runAction"]("position")
        assert(calls[2][3] == false)
        pos = {11,12,13}
        events["example_nui:runAction"]("position")
        assert(calls[3][2] == 7 and calls[3][3] == true and calls[3][4]:find("11"))
    "#,
    )
}

#[test]
fn shared_route_avoids_the_motel_interior() -> mlua::Result<()> {
    for (resource, points) in [
        ("race", "RaceTrack.checkpoints"),
        ("deathmatch-buckets", "DmArena.spawns"),
        ("freeroam", "FreeroamConfig.presets"),
        ("job", "CourierConfig.stops"),
    ] {
        scenario(
            resource,
            false,
            &format!(
                r#"
                local exterior = false
                for _, point in pairs({points}) do
                    assert(point.x ~= -5329.7 or point.y ~= 3437, "{resource} puts players indoors")
                    if point.x == -5310 and point.y == 3445 then exterior = true end
                end
                assert(exterior, "{resource} is missing the outdoor stop")
                "#
            ),
        )?;
    }
    Ok(())
}

// The shipped overlay clips notifications at 400 px. Keep these English prompts short
// and check the actual font in game whenever the wording changes.
#[test]
fn freeroam_lists_all_destinations_in_one_short_prompt() -> mlua::Result<()> {
    scenario(
        "freeroam",
        true,
        r#"
        events.fr_places()
        assert(#toast <= 48, toast)
        for key in pairs(FreeroamConfig.presets) do assert(toast:find(key,1,true)) end
        "#,
    )
}

#[test]
fn courier_always_shows_the_next_stop_after_payment() -> mlua::Result<()> {
    scenario(
        "job",
        false,
        r#"
        events["example_job:start"]()
        for i=1,10 do
            local stop = CourierConfig.stops[calls[#calls-1][3]]
            pos = {stop.x,stop.y,stop.z}
            now = now + 10
            events["example_job:deliver"]()
            local nextStop = CourierConfig.stops[calls[#calls-1][3]]
            local message = calls[#calls][3]
            assert(message:find(nextStop.label,1,true) and #message <= 38, message)
        end
        "#,
    )
}

#[test]
fn race_shows_all_five_times_in_at_most_four_short_toasts() -> mlua::Result<()> {
    scenario(
        "race",
        false,
        r#"
        for n=1,5 do
            events["example_race:start"]()
            for i,cp in ipairs(RaceTrack.checkpoints) do
                pos = {cp.x,cp.y,cp.z}
                now = now + 30
                events["example_race:reachCheckpoint"](i)
            end
        end
        calls = {}
        events["example_race:getTop"]()
        assert(#calls <= 4)
        local text = ""
        for _, call in ipairs(calls) do
            assert(call[2] == source and #call[3] <= 42,call[3])
            text = text .. call[3]
        end
        for n=1,5 do assert(text:find('#'..n,1,true)) end
        "#,
    )
}

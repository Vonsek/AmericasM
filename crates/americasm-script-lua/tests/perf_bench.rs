#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use americasm_proto::{BagTarget, BagValue, PlayerId, ShopKind, ShopZone};
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue};

fn make_bench_resource(root: &std::path::Path, idx: usize) -> ResourceBundle {
    let dir = root.join(format!("res_{idx:02}"));
    fs::create_dir_all(dir.join("server")).expect("mkdir");
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"bench-res-{idx:02}\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n"
        ),
    )
    .expect("write toml");
    // Realistic RP resource: reads GlobalState + player coords, does redundant & changing StateBag
    // writes every tick (exercising coalescing), and handles a net event.
    let lua = format!(
        r#"
local tick_n = 0
local key_steady = "res{idx}:steady"
local key_active = "res{idx}:counter"
local ev_hits = 0

OnTick(function(dt)
    tick_n = tick_n + 1
    local cnt = GetPlayersCount()
    local x, y, z = GetPlayerCoords(1)
    local _prev = GlobalState[key_steady]
    -- 4 redundant writes + 1 coalesced active write (changes every 4th tick)
    SetStateBag("global", key_steady, "idle-state", true)
    SetStateBag("global", key_steady, "idle-state", true)
    local active_val = math.floor(tick_n / 4)
    SetStateBag("global", key_active, active_val, true)
    SetStateBag("global", key_active, active_val, true)
    if x and cnt > 0 and (tick_n % 30 == 0) then
        TriggerClientEvent("bench:sync", -1, {idx}, tick_n, math.floor(x))
    end
end)

RegisterNetEvent("bench:ping", function(seq, payload)
    ev_hits = ev_hits + 1
    if (ev_hits % 10 == 0) then
        SetStateBag("global", "res{idx}:last_ping", seq, true)
    end
end)
"#
    );
    fs::write(dir.join("server/main.lua"), lua).expect("write lua");
    ResourceBundle::load_from_dir(&dir).expect("load bundle")
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
#[ignore = "run in --release: cargo test --release -p americasm-script-lua --test perf_bench -- --ignored --nocapture"]
fn perf_bench_lua_10_resources_release() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cta_lua_perf_bench_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("mkdir root");

    let host = InMemoryHostApi::new();
    let mut players_bm = BTreeMap::new();
    let mut players_hm = HashMap::new();
    for i in 1..=64u16 {
        let pos = [f32::from(i) * 5.0, -100.0, 25.0];
        players_bm.insert(PlayerId(i), pos);
        players_hm.insert(PlayerId(i), pos);
    }
    host.set_player_snapshot(players_bm);
    host.set_shop_zones(
        (0..8)
            .map(|i| ShopZone {
                id: format!("shop-{i}"),
                name: format!("Harbor Shop #{i}"),
                kind: ShopKind::Clothing,
                pos: [i as f32 * 100.0, 50.0, 20.0],
                radius: 10.0,
            })
            .collect(),
    );

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    let mut seed_bags = Vec::new();
    for idx in 0..10usize {
        let bundle = make_bench_resource(&root, idx);
        rt.load_resource(&bundle, &host).expect("load res");
        seed_bags.push((
            BagTarget::Global,
            format!("res{idx}:steady"),
            BagValue::Str("idle-state".to_owned()),
        ));
    }
    rt.sync_host_cache(players_hm, seed_bags);

    // Warmup 50 ticks.
    for t in 0..50usize {
        rt.tick(33, &host).expect("warmup tick");
        let _ = host.drain_dirty_state_bags();
        let _ = host.drain_outbound_events();
        if t % 5 == 0 {
            rt.dispatch_event(
                &ScriptEvent {
                    name: "bench:ping".to_owned(),
                    source: Some(PlayerId(1)),
                    args: vec![
                        ScriptValue::Int(t as i64),
                        ScriptValue::Str("ok".to_owned()),
                    ],
                },
                &host,
            )
            .expect("warmup ev");
            let _ = host.drain_dirty_state_bags();
        }
    }

    const TICKS: usize = 400;
    let mut tick_us = Vec::with_capacity(TICKS);
    let mut ev_us = Vec::with_capacity(TICKS);
    let mut total_dirty_bags = 0usize;
    let mut total_events = 0usize;

    for t in 0..TICKS {
        let t0 = Instant::now();
        rt.tick(33, &host).expect("tick");
        let dt_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        tick_us.push(dt_us);
        total_dirty_bags += host.drain_dirty_state_bags().len();
        total_events += host.drain_outbound_events().len();

        let ev = ScriptEvent {
            name: "bench:ping".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![
                ScriptValue::Int(t as i64),
                ScriptValue::Str("ok".to_owned()),
            ],
        };
        let e0 = Instant::now();
        rt.dispatch_event(&ev, &host).expect("dispatch");
        ev_us.push(e0.elapsed().as_secs_f64() * 1_000_000.0);
        total_dirty_bags += host.drain_dirty_state_bags().len();
    }

    tick_us.sort_by(|a, b| a.total_cmp(b));
    ev_us.sort_by(|a, b| a.total_cmp(b));
    let tick_mean = tick_us.iter().sum::<f64>() / TICKS as f64;
    let ev_mean = ev_us.iter().sum::<f64>() / TICKS as f64;

    println!("\n=== americasm-script-lua 10-Resource 30 Hz Benchmark ===");
    println!(
        "tick() (10 VMs): mean={tick_mean:.2} us | p50={:.2} us | p99={:.2} us | max={:.2} us",
        percentile(&tick_us, 0.50),
        percentile(&tick_us, 0.99),
        tick_us.last().copied().unwrap_or(0.0),
    );
    println!(
        "dispatch_event() (10 VMs): mean={ev_mean:.2} us | p50={:.2} us | p99={:.2} us",
        percentile(&ev_us, 0.50),
        percentile(&ev_us, 0.99),
    );
    println!(
        "total_dirty_bags={total_dirty_bags} (coalesced across {TICKS} ticks) | total_events={total_events}"
    );

    let _ = fs::remove_dir_all(&root);
}

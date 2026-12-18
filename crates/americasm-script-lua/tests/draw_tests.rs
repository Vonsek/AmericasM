//! Per-frame drawing through a loaded client resource: the `americasm-draw-demo` resource's
//! `/drawdemo` command, with the player's position stubbed.

use std::fs;
use std::sync::Arc;

use americasm_proto::PlayerId;
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::draw::{DrawHost, DrawItem};
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide};

/// Points with `y > 0` are in front of the camera; `x` and `z` map straight onto the screen.
struct FakeScreen;
impl DrawHost for FakeScreen {
    fn world_to_screen(&self, w: [f32; 3]) -> Option<(f32, f32)> {
        (w[1] > 0.0).then_some((w[0], w[2]))
    }
    fn screen_resolution(&self) -> (u32, u32) {
        (2560, 1440)
    }
}

const STUBS: &str = r#"
function GetPlayerCoords() return 0.5, 5.0, -0.7 end
function GetLocalPlayerServerId() return 7 end
"#;

#[test]
fn drawdemo_draws_hud_text_boxes_and_3d_text_each_tick() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_lua_draw_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join("draw");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\nname = \"draw\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/stubs.lua\", \"client/client.lua\"]\n",
    )
    .unwrap();
    fs::write(res_dir.join("client/stubs.lua"), STUBS).unwrap();
    fs::write(
        res_dir.join("client/client.lua"),
        include_str!("../../../resources/americasm-draw-demo/client/main.lua"),
    )
    .unwrap();

    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.set_draw_host(Some(Arc::new(FakeScreen)));
    rt.load_resource(&bundle, &host).unwrap();
    assert!(
        rt.dispatch_command(PlayerId::SERVER, "drawdemo", &[], "drawdemo", &host)
            .unwrap()
    );
    let _ = rt.take_draw_frame();

    for _ in 0..3 {
        rt.tick(50, &host).unwrap();
        let frame = rt.take_draw_frame();
        let texts: Vec<String> = frame
            .items
            .iter()
            .filter_map(|i| match i {
                DrawItem::Text { lines, .. } => Some(
                    lines
                        .iter()
                        .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
                        .collect::<Vec<_>>()
                        .join("|"),
                ),
                DrawItem::Rect { .. } => None,
            })
            .collect();
        let rects = frame.items.len() - texts.len();
        assert_eq!(rects, 2, "HUD box and 3D text box: {texts:?}");
        assert_eq!(texts.len(), 4, "{texts:?}");
        assert_eq!(
            texts[0], "AmericasM draw demo red blue|second line",
            "colour codes and ~n~"
        );
        assert!(
            texts[1].starts_with("Player 7, ") && texts[1].ends_with(" seconds left"),
            "text entry template: {}",
            texts[1]
        );
        assert!(texts[2].starts_with("3D text "), "{}", texts[2]);
        assert_eq!(texts[3], "draw origin");
        // The 3D text, its box and the draw-origin label follow world points.
        let anchored = frame.items.iter().filter(|i| i.anchor().is_some()).count();
        assert_eq!(anchored, 3);
        assert!(frame.anchored);
    }

    let _ = fs::remove_dir_all(&dir);
}

/// FiveM custom fonts: `RegisterFontFile` reads `stream/<file>.gfx`, `RegisterFontId` takes the
/// font's own name and gives an id the overlay has a font for; a missing or broken file warns
/// and leaves the text in the default font.
#[test]
fn register_font_file_loads_a_gfx_font_for_set_text_font() {
    use americasm_scripting::gfx_font;
    let dir = std::env::temp_dir().join(format!(
        "americasm_lua_font_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join("fonts");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::create_dir_all(res_dir.join("stream")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\nname = \"fonts\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n\n[stream]\nassets = [\"stream/TestFont.gfx\", \"stream/broken.gfx\"]\n",
    )
    .unwrap();
    fs::write(
        res_dir.join("stream/TestFont.gfx"),
        gfx_font::test_support::sample(true),
    )
    .unwrap();
    fs::write(res_dir.join("stream/broken.gfx"), b"GFX\x08\x10\0\0\0garbage!").unwrap();
    fs::write(
        res_dir.join("client/main.lua"),
        r#"
RegisterFontFile("testfont")
FONT = RegisterFontId("Test Sans")
SAME = RegisterFontId("TEST SANS")
RegisterFontFile("broken")
RegisterFontFile("missing")
LATER = RegisterFontId("Not Loaded Yet")
exports("ids", function() return { font = FONT, same = SAME, later = LATER } end)
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host).unwrap();
    let ids = rt.call_export("fonts", "ids", vec![], &host).unwrap();
    let get = |_: &LuaScriptRuntime, name: &str| -> i64 {
        let americasm_scripting::ScriptValue::Map(m) = &ids else {
            panic!("{ids:?}")
        };
        match m.get(&name.to_ascii_lowercase()) {
            Some(americasm_scripting::ScriptValue::Int(n)) => *n,
            other => panic!("{name}: {other:?}"),
        }
    };
    let font = get(&rt, "FONT") as i32;
    assert!(font >= gfx_font::FIRST_CUSTOM_FONT_ID);
    assert_eq!(get(&rt, "SAME") as i32, font);
    assert!(gfx_font::font_bytes(font).is_some(), "the font loaded");
    // The file name works as a name too.
    assert!(gfx_font::font_id("testfont").and_then(gfx_font::font_bytes).is_some());
    let later = get(&rt, "LATER") as i32;
    assert!(gfx_font::font_bytes(later).is_none());
    let logs: Vec<String> = host.drain_logs().into_iter().map(|(_, t)| t).collect();
    assert!(
        logs.iter().any(|l| l.contains("RegisterFontFile('broken')")),
        "{logs:?}"
    );
    assert!(
        logs.iter().any(|l| l.contains("no file 'missing.gfx'")),
        "{logs:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

//! Client Lua side of immediate-mode drawing ([`americasm_scripting::draw`]):
//! the text state setters, the text commands, `DrawRect`, `World3dToScreen2d` and the screen
//! queries. Items drawn during a tick are collected and taken by the client with
//! [`LuaScriptRuntime::take_draw_frame`] after the tick.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use americasm_scripting::draw::{
    DEFAULT_SCREEN, DrawAnchor, DrawCollector, DrawFrame, DrawHost, DrawItem, ProjectionMemo,
    TEXT_LINE_PER_SCALE, TextCommand, approx_text_width, colour_byte, format_float, is_plain_entry,
    on_screen, parse_colour_codes,
};
use mlua::{Lua, MultiValue, Table, Value};

use crate::{LockRecover, LuaScriptRuntime};

/// One resource's drawing state.
#[derive(Default)]
struct ResDraw {
    cmd: TextCommand,
    /// `SetDrawOrigin`: later items are offsets from this world point.
    origin: Option<[f32; 3]>,
    memo: ProjectionMemo,
}

/// Drawing state shared by every client resource of a runtime.
#[derive(Default)]
pub(crate) struct DrawShared {
    collector: DrawCollector,
    host: Option<Arc<dyn DrawHost>>,
    resources: HashMap<Arc<str>, ResDraw>,
    /// The screen fade: one for the whole client, whichever resource started it.
    fade: ScreenFade,
}

/// The screen fade (`DoScreenFadeOut` / `DoScreenFadeIn`): a black box over the whole screen
/// whose alpha runs from `from` to `to` over `ms`. Every resource of the client shares it, so a
/// fade one resource starts (character selection) another can end and query (spawn selector).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScreenFade {
    from: f32,
    to: f32,
    start: Instant,
    ms: u64,
}

impl Default for ScreenFade {
    fn default() -> Self {
        Self {
            from: 0.0,
            to: 0.0,
            start: Instant::now(),
            ms: 0,
        }
    }
}

impl ScreenFade {
    /// Alpha at `now`: 0 clear .. 1 black.
    pub(crate) fn alpha_at(&self, now: Instant) -> f32 {
        if self.ms == 0 {
            return self.to;
        }
        let t = now.saturating_duration_since(self.start).as_secs_f32()
            / Duration::from_millis(self.ms).as_secs_f32();
        self.from + (self.to - self.from) * t.clamp(0.0, 1.0)
    }

    /// Starts a fade to `to` (0 or 1) over `ms`, from wherever the fade is now.
    pub(crate) fn begin(&mut self, to: f32, ms: u64, now: Instant) {
        self.from = self.alpha_at(now);
        self.to = to;
        self.start = now;
        self.ms = ms;
    }

    pub(crate) fn faded_out(&self, now: Instant) -> bool {
        self.alpha_at(now) >= 1.0
    }

    pub(crate) fn faded_in(&self, now: Instant) -> bool {
        self.alpha_at(now) <= 0.0
    }

    pub(crate) fn fading_out(&self, now: Instant) -> bool {
        self.to >= 1.0 && self.alpha_at(now) < 1.0
    }

    pub(crate) fn fading_in(&self, now: Instant) -> bool {
        self.to <= 0.0 && self.alpha_at(now) > 0.0
    }

    /// The black box for a frame at `now`, `None` while the screen is clear.
    fn rect(&self, now: Instant) -> Option<DrawItem> {
        let a = (self.alpha_at(now) * 255.0).round().clamp(0.0, 255.0) as u8;
        (a > 0).then_some(DrawItem::Rect {
            x: 0.5,
            y: 0.5,
            w: 1.0,
            h: 1.0,
            colour: [0, 0, 0, a],
            anchor: None,
        })
    }
}

impl DrawShared {
    fn res(&mut self, res: &Arc<str>) -> &mut ResDraw {
        self.resources.entry(Arc::clone(res)).or_default()
    }

    fn project(&self, world: [f32; 3]) -> Option<(f32, f32)> {
        self.host.as_ref()?.world_to_screen(world)
    }

    fn resolution(&self) -> (u32, u32) {
        self.host
            .as_ref()
            .map(|h| h.screen_resolution())
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or(DEFAULT_SCREEN)
    }

    /// Where an item drawn at `(x, y)` goes: offsets from the draw origin when one is set
    /// (`None` when the origin is behind the camera), else `(x, y)`, following a point the
    /// resource projected this tick when it is drawn right there.
    fn place(&mut self, res: &Arc<str>, x: f64, y: f64) -> Option<(f32, f32, Option<DrawAnchor>)> {
        let origin = self.res(res).origin;
        if let Some(world) = origin {
            let (sx, sy) = self.project(world)?;
            let anchor = DrawAnchor {
                world,
                dx: x as f32,
                dy: y as f32,
            };
            return Some((sx + x as f32, sy + y as f32, Some(anchor)));
        }
        let anchor = self.res(res).memo.anchor_for(x, y);
        Some((x as f32, y as f32, anchor))
    }
}

impl LuaScriptRuntime {
    /// Attaches (or clears) the client's screen behind `World3dToScreen2d`,
    /// `GetActiveScreenResolution` and the 3D-anchored items.
    pub fn set_draw_host(&self, host: Option<Arc<dyn DrawHost>>) {
        self.draw.lock_recover().host = host;
    }

    /// Clears the screen fade (`DoScreenFadeOut` left black): the session ended, so the next
    /// server's join must not start on a black screen. While connected a fade outlives the
    /// resource that started it, as on FiveM.
    pub fn reset_screen_fade(&self) {
        self.draw.lock_recover().fade = ScreenFade::default();
    }

    /// What client scripts drew since the last call (one frame), within the caps. Call once after
    /// each tick: the next tick starts an empty list and forgets draw origins and projections.
    pub fn take_draw_frame(&self) -> DrawFrame {
        let mut d = self.draw.lock_recover();
        for r in d.resources.values_mut() {
            r.origin = None;
            r.memo.clear();
        }
        let frame = d.collector.take_frame();
        // The fade lies under what scripts draw this frame (loading text over a black screen).
        match d.fade.rect(Instant::now()) {
            Some(rect) => {
                let mut items = Vec::with_capacity(frame.items.len() + 1);
                items.push(rect);
                items.extend(frame.items);
                DrawFrame::new(items)
            }
            None => frame,
        }
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Number(n) if n.is_finite() => Some(*n),
        Value::String(s) => s
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite()),
        _ => None,
    }
}

fn arg(args: &MultiValue, i: usize) -> Option<f64> {
    args.get(i).and_then(num)
}

/// A boolean argument: `true`, or a non-zero number.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Boolean(b)) => *b,
        Some(v) => num(v).is_some_and(|n| n != 0.0),
        None => false,
    }
}

/// `(x, y, z)` from three numbers or a vector / table with `x`, `y`, `z`.
fn world_arg(args: &MultiValue) -> Option<[f32; 3]> {
    let p = match args.front() {
        Some(Value::Table(t)) => [
            t.get::<f64>("x").ok()?,
            t.get::<f64>("y").ok()?,
            t.get::<f64>("z").ok()?,
        ],
        _ => [arg(args, 0)?, arg(args, 1)?, arg(args, 2)?],
    };
    p.iter().all(|v| v.is_finite()).then(|| p.map(|v| v as f32))
}

fn text_arg(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.to_string_lossy(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Boolean(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// A named entry's text, from the script's `GetLabelText` (what `AddTextEntry` registered) when
/// it has one; `"NULL"` counts as none.
fn label_text(lua: &Lua, entry: &str) -> Option<String> {
    if is_plain_entry(entry) {
        return None;
    }
    let f: mlua::Function = lua.globals().get("GetLabelText").ok()?;
    let text: String = f.call(entry).ok()?;
    (text != "NULL" && !text.is_empty()).then_some(text)
}

type Shared = Arc<Mutex<DrawShared>>;

/// Sets `name` to a function of the raw arguments that gets this resource's state.
fn set_fn<R, F>(
    globals: &Table,
    lua: &Lua,
    names: &[&str],
    res: &Arc<str>,
    draw: &Shared,
    f: F,
) -> mlua::Result<()>
where
    R: mlua::IntoLuaMulti,
    F: Fn(&Lua, &Arc<str>, &Shared, MultiValue) -> mlua::Result<R> + Send + 'static + Clone,
{
    for name in names {
        let res = Arc::clone(res);
        let draw = Arc::clone(draw);
        let f = f.clone();
        globals.set(
            *name,
            lua.create_function(move |lua, args: MultiValue| f(lua, &res, &draw, args))?,
        )?;
    }
    Ok(())
}

/// Ends the resource's text command: its text, drawn with the current style at `(x, y)`.
fn end_display_text(
    lua: &Lua,
    res: &Arc<str>,
    draw: &Shared,
    args: MultiValue,
) -> mlua::Result<()> {
    let entry = draw
        .lock_recover()
        .res(res)
        .cmd
        .entry()
        .map(str::to_owned)
        .unwrap_or_default();
    let template = label_text(lua, &entry);
    let mut d = draw.lock_recover();
    let r = d.res(res);
    let text = r.cmd.take_text(|_| template);
    let style = r.cmd.style;
    r.cmd.reset_style();
    let (Some(x), Some(y)) = (arg(&args, 0), arg(&args, 1)) else {
        return Ok(());
    };
    if text.is_empty() || style.colour[3] == 0 {
        return Ok(());
    }
    let Some((x, y, anchor)) = d.place(res, x, y) else {
        return Ok(());
    };
    let lines = parse_colour_codes(&text, style.colour);
    d.collector.push(
        res,
        DrawItem::Text {
            x,
            y,
            anchor,
            style,
            lines,
        },
    );
    Ok(())
}

/// Adds a text component to the open blip name command, or else to this resource's text
/// command (both share the `AddTextComponent*` natives).
fn add_component(lua: &Lua, res: &Arc<str>, draw: &Shared, text: String) -> mlua::Result<()> {
    if crate::blip_lua::push_name_part(lua, &Value::String(lua.create_string(&text)?))? {
        return Ok(());
    }
    draw.lock_recover().res(res).cmd.add(text);
    Ok(())
}

/// Installs the drawing natives for client resource `res`.
pub(crate) fn install(
    globals: &Table,
    lua: &Lua,
    res: &Arc<str>,
    draw: &Shared,
) -> mlua::Result<()> {
    // A reloaded resource starts with fresh text state.
    draw.lock_recover().resources.remove(res);

    // ---- Text state (applies to the next drawn text) ----
    set_fn(globals, lua, &["SetTextFont"], res, draw, |_, res, d, a| {
        if let Some(f) = arg(&a, 0) {
            d.lock_recover().res(res).cmd.style.font = f as i32;
        }
        Ok(())
    })?;
    set_fn(
        globals,
        lua,
        &["SetTextScale"],
        res,
        draw,
        |_, res, d, a| {
            let (scale, size) = (arg(&a, 0).unwrap_or(0.0), arg(&a, 1).unwrap_or(0.0));
            d.lock_recover().res(res).cmd.style.set_scale(scale, size);
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &["SetTextColour", "SetTextColor"],
        res,
        draw,
        |_, res, d, a| {
            let c = [
                colour_byte(arg(&a, 0), 255),
                colour_byte(arg(&a, 1), 255),
                colour_byte(arg(&a, 2), 255),
                colour_byte(arg(&a, 3), 255),
            ];
            d.lock_recover().res(res).cmd.style.colour = c;
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &["SetTextCentre"],
        res,
        draw,
        |_, res, d, a| {
            d.lock_recover()
                .res(res)
                .cmd
                .style
                .set_centre(truthy(a.front()));
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &["SetTextRightJustify"],
        res,
        draw,
        |_, res, d, a| {
            d.lock_recover()
                .res(res)
                .cmd
                .style
                .set_right(truthy(a.front()));
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &["SetTextJustification"],
        res,
        draw,
        |_, res, d, a| {
            if let Some(k) = arg(&a, 0) {
                d.lock_recover()
                    .res(res)
                    .cmd
                    .style
                    .set_justification(k as i64);
            }
            Ok(())
        },
    )?;
    set_fn(globals, lua, &["SetTextWrap"], res, draw, |_, res, d, a| {
        if let (Some(s), Some(e)) = (arg(&a, 0), arg(&a, 1)) {
            d.lock_recover().res(res).cmd.style.set_wrap(s, e);
        }
        Ok(())
    })?;
    set_fn(
        globals,
        lua,
        &["SetTextOutline"],
        res,
        draw,
        |_, res, d, _| {
            d.lock_recover().res(res).cmd.style.outline = true;
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &["SetTextDropShadow", "SetTextDropshadow"],
        res,
        draw,
        |_, res, d, a| {
            // `SetTextDropshadow(distance, r, g, b, a)`: a distance of 0 turns it off.
            let on = a.is_empty() || arg(&a, 0).is_none_or(|n| n != 0.0);
            d.lock_recover().res(res).cmd.style.shadow = on;
            Ok(())
        },
    )?;
    set_fn(globals, lua, &["SetTextEdge"], res, draw, |_, res, d, a| {
        // `SetTextEdge(p0, r, g, b, a)`: drawn as the outline (its colour is not used).
        let on = arg(&a, 0).is_none_or(|n| n != 0.0);
        d.lock_recover().res(res).cmd.style.outline = on;
        Ok(())
    })?;
    // Accepted for compatibility; the overlay's fonts are always proportional and lines keep
    // their own spacing.
    set_fn(
        globals,
        lua,
        &["SetTextProportional", "SetTextLeading"],
        res,
        draw,
        |_, _, _, _| Ok(()),
    )?;

    // ---- Text commands ----
    set_fn(
        globals,
        lua,
        &[
            "BeginTextCommandDisplayText",
            "SetTextEntry",
            "BeginTextCommandGetWidth",
            "SetTextEntryForWidth",
        ],
        res,
        draw,
        |lua, res, d, a| {
            crate::blip_lua::close_name_command(lua)?;
            d.lock_recover().res(res).cmd.begin(&text_arg(a.front()));
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &[
            "AddTextComponentString",
            "AddTextComponentSubstringPlayerName",
            "AddTextComponentSubstringPlainText",
            "AddTextComponentSubstringWebsite",
            "AddTextComponentSubstringKeyboardDisplay",
        ],
        res,
        draw,
        |lua, res, d, a| add_component(lua, res, d, text_arg(a.front())),
    )?;
    set_fn(
        globals,
        lua,
        &["AddTextComponentSubstringTextLabel"],
        res,
        draw,
        |lua, res, d, a| {
            let name = text_arg(a.front());
            let text = label_text(lua, &name).unwrap_or(name);
            add_component(lua, res, d, text)
        },
    )?;
    set_fn(
        globals,
        lua,
        &["AddTextComponentInteger"],
        res,
        draw,
        |lua, res, d, a| {
            let text = arg(&a, 0).map_or_else(String::new, |n| (n.trunc() as i64).to_string());
            add_component(lua, res, d, text)
        },
    )?;
    set_fn(
        globals,
        lua,
        &["AddTextComponentFloat"],
        res,
        draw,
        |lua, res, d, a| {
            let text = arg(&a, 0).map_or_else(String::new, |n| {
                format_float(n, arg(&a, 1).map_or(2, |p| p as i64))
            });
            add_component(lua, res, d, text)
        },
    )?;
    set_fn(
        globals,
        lua,
        &["EndTextCommandDisplayText", "DrawText"],
        res,
        draw,
        end_display_text,
    )?;
    set_fn(
        globals,
        lua,
        &["EndTextCommandGetWidth", "GetTextScreenWidth"],
        res,
        draw,
        |lua, res, d, _| {
            let entry = d
                .lock_recover()
                .res(res)
                .cmd
                .entry()
                .map(str::to_owned)
                .unwrap_or_default();
            let template = label_text(lua, &entry);
            let mut d = d.lock_recover();
            let (w, h) = d.resolution();
            let r = d.res(res);
            let text = r.cmd.take_text(|_| template);
            Ok(f64::from(approx_text_width(
                &text,
                &r.cmd.style,
                w as f32 / h as f32,
            )))
        },
    )?;
    set_fn(
        globals,
        lua,
        &["GetTextScaleHeight", "GetRenderedCharacterHeight"],
        res,
        draw,
        |_, _, _, a| {
            let size = arg(&a, 0)
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(0.35);
            Ok(size.min(5.0) * f64::from(TEXT_LINE_PER_SCALE))
        },
    )?;

    // ---- Boxes ----
    // ---- Screen fade (one per client, see `ScreenFade`) ----
    set_fn(globals, lua, &["DoScreenFadeOut"], res, draw, |_, _, d, a| {
        let ms = arg(&a, 0).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
        d.lock_recover().fade.begin(1.0, ms.min(600_000.0) as u64, Instant::now());
        Ok(())
    })?;
    set_fn(globals, lua, &["DoScreenFadeIn"], res, draw, |_, _, d, a| {
        let ms = arg(&a, 0).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
        d.lock_recover().fade.begin(0.0, ms.min(600_000.0) as u64, Instant::now());
        Ok(())
    })?;
    set_fn(globals, lua, &["IsScreenFadedOut"], res, draw, |_, _, d, _| {
        Ok(d.lock_recover().fade.faded_out(Instant::now()))
    })?;
    set_fn(globals, lua, &["IsScreenFadedIn"], res, draw, |_, _, d, _| {
        Ok(d.lock_recover().fade.faded_in(Instant::now()))
    })?;
    set_fn(globals, lua, &["IsScreenFadingOut"], res, draw, |_, _, d, _| {
        Ok(d.lock_recover().fade.fading_out(Instant::now()))
    })?;
    set_fn(globals, lua, &["IsScreenFadingIn"], res, draw, |_, _, d, _| {
        Ok(d.lock_recover().fade.fading_in(Instant::now()))
    })?;

    set_fn(globals, lua, &["DrawRect"], res, draw, |_, res, d, a| {
        let (Some(x), Some(y), Some(w), Some(h)) = (arg(&a, 0), arg(&a, 1), arg(&a, 2), arg(&a, 3))
        else {
            return Ok(());
        };
        let colour = [
            colour_byte(arg(&a, 4), 255),
            colour_byte(arg(&a, 5), 255),
            colour_byte(arg(&a, 6), 255),
            colour_byte(arg(&a, 7), 255),
        ];
        if w <= 0.0 || h <= 0.0 || colour[3] == 0 {
            return Ok(());
        }
        let mut d = d.lock_recover();
        let Some((x, y, anchor)) = d.place(res, x, y) else {
            return Ok(());
        };
        d.collector.push(
            res,
            DrawItem::Rect {
                x,
                y,
                w: w.min(4.0) as f32,
                h: h.min(4.0) as f32,
                colour,
                anchor,
            },
        );
        Ok(())
    })?;

    // ---- World and screen ----
    set_fn(
        globals,
        lua,
        &["World3dToScreen2d", "GetScreenCoordFromWorldCoord"],
        res,
        draw,
        |_, res, d, a| {
            let Some(world) = world_arg(&a) else {
                return Ok((false, -1.0, -1.0));
            };
            let mut d = d.lock_recover();
            let Some((sx, sy)) = d.project(world) else {
                return Ok((false, -1.0, -1.0));
            };
            let (sx, sy) = (f64::from(sx), f64::from(sy));
            let visible = on_screen(sx as f32, sy as f32);
            if visible {
                d.res(res).memo.record(world, sx, sy);
            }
            Ok((visible, sx, sy))
        },
    )?;
    set_fn(
        globals,
        lua,
        &["SetDrawOrigin"],
        res,
        draw,
        |_, res, d, a| {
            if let Some(world) = world_arg(&a) {
                d.lock_recover().res(res).origin = Some(world);
            }
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &["ClearDrawOrigin"],
        res,
        draw,
        |_, res, d, _| {
            d.lock_recover().res(res).origin = None;
            Ok(())
        },
    )?;
    set_fn(
        globals,
        lua,
        &[
            "GetActiveScreenResolution",
            "GetScreenResolution",
            "GetActualScreenResolution",
        ],
        res,
        draw,
        |_, _, d, _| {
            let (w, h) = d.lock_recover().resolution();
            Ok((i64::from(w), i64::from(h)))
        },
    )?;
    set_fn(
        globals,
        lua,
        &["GetAspectRatio"],
        res,
        draw,
        |_, _, d, _| {
            let (w, h) = d.lock_recover().resolution();
            Ok(f64::from(w) / f64::from(h))
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_scripting::draw::{Justify, MAX_DRAW_ITEMS_PER_RESOURCE, TextSpan, TextStyle};

    struct FakeScreen;
    impl DrawHost for FakeScreen {
        fn world_to_screen(&self, w: [f32; 3]) -> Option<(f32, f32)> {
            // Points with y > 0 are in front: x and z map straight onto the screen.
            (w[1] > 0.0).then_some((w[0], w[2]))
        }
        fn screen_resolution(&self) -> (u32, u32) {
            (2560, 1440)
        }
    }

    fn setup() -> (Lua, Shared) {
        let lua = Lua::new();
        let draw: Shared = Arc::default();
        let res: Arc<str> = Arc::from("res");
        install(&lua.globals(), &lua, &res, &draw).expect("install");
        (lua, draw)
    }

    fn take(draw: &Shared) -> DrawFrame {
        let mut d = draw.lock_recover();
        for r in d.resources.values_mut() {
            r.origin = None;
            r.memo.clear();
        }
        d.collector.take_frame()
    }

    #[test]
    fn screen_fade_is_one_per_client_across_resources() {
        // Two resource VMs on one client share the draw state, as on a game client.
        let draw: Shared = Arc::default();
        let a = Lua::new();
        let b = Lua::new();
        install(&a.globals(), &a, &Arc::from("multichar"), &draw).expect("install a");
        install(&b.globals(), &b, &Arc::from("spawnselect"), &draw).expect("install b");
        let out_b: bool = b.load("return IsScreenFadedOut()").eval().expect("b");
        assert!(!out_b, "clear at start");
        a.load("DoScreenFadeOut(0)").exec().expect("a out");
        let (out, fading): (bool, bool) = b
            .load("return IsScreenFadedOut(), IsScreenFadingOut()")
            .eval()
            .expect("b reads");
        assert!(out && !fading, "a fade out in one resource is seen by another");
        let rect = draw.lock_recover().fade.rect(Instant::now());
        assert!(
            matches!(rect, Some(DrawItem::Rect { colour: [0, 0, 0, 255], .. })),
            "one full black box: {rect:?}"
        );
        b.load("DoScreenFadeIn(0)").exec().expect("b in");
        let (out_a, in_a): (bool, bool) = a
            .load("return IsScreenFadedOut(), IsScreenFadedIn()")
            .eval()
            .expect("a reads");
        assert!(!out_a && in_a, "the other resource's fade in clears it for everyone");
        assert!(draw.lock_recover().fade.rect(Instant::now()).is_none());
        // Bad durations act as instant fades.
        a.load("DoScreenFadeOut(-5) DoScreenFadeIn('x') DoScreenFadeOut(0/0)")
            .exec()
            .expect("bad args");
        assert!(draw.lock_recover().fade.faded_out(Instant::now()));
    }

    #[test]
    fn a_reset_screen_fade_draws_nothing_and_reads_clear() {
        let (lua, draw) = setup();
        lua.load("DoScreenFadeOut(0)").exec().expect("out");
        assert!(draw.lock_recover().fade.rect(Instant::now()).is_some());
        draw.lock_recover().fade = ScreenFade::default();
        assert!(draw.lock_recover().fade.rect(Instant::now()).is_none());
        let (out, clear): (bool, bool) = lua
            .load("return IsScreenFadedOut(), IsScreenFadedIn()")
            .eval()
            .expect("reads");
        assert!(!out && clear);
    }

    #[test]
    fn screen_fade_runs_over_its_duration_from_where_it_is() {
        let t0 = Instant::now();
        let mut f = ScreenFade::default();
        f.begin(1.0, 1000, t0);
        let mid = t0 + Duration::from_millis(500);
        assert!((f.alpha_at(mid) - 0.5).abs() < 0.01);
        assert!(f.fading_out(mid) && !f.faded_out(mid));
        assert!(f.faded_out(t0 + Duration::from_millis(1000)));
        // Fading in half way through starts from the current darkness, not from black.
        f.begin(0.0, 1000, mid);
        assert!((f.alpha_at(mid) - 0.5).abs() < 0.01);
        assert!(f.fading_in(mid + Duration::from_millis(500)));
        assert!(f.faded_in(mid + Duration::from_millis(1000)));
        assert!(f.rect(mid + Duration::from_millis(1000)).is_none());
    }

    #[test]
    fn text_command_draws_once_with_state_then_resets() {
        let (lua, draw) = setup();
        lua.load(
            r#"
            SetTextFont(4)
            SetTextScale(0.0, 0.5)
            SetTextColour(255, 0, 0, 200)
            SetTextCentre(true)
            SetTextOutline()
            BeginTextCommandDisplayText("STRING")
            AddTextComponentString("Cash: ~g~")
            AddTextComponentInteger(42.7)
            AddTextComponentFloat(1.256, 1)
            EndTextCommandDisplayText(0.5, 0.1)
            SetTextEntry("STRING")
            AddTextComponentSubstringPlayerName("plain")
            DrawText(0.1, 0.2)
            "#,
        )
        .exec()
        .expect("lua");
        let frame = take(&draw);
        assert_eq!(frame.items.len(), 2);
        let DrawItem::Text {
            x,
            y,
            style,
            lines,
            anchor,
        } = &frame.items[0]
        else {
            panic!("text")
        };
        assert_eq!((*x, *y), (0.5, 0.1));
        assert!(anchor.is_none());
        assert_eq!(style.font, 4);
        assert_eq!(style.scale, 0.5);
        assert_eq!(style.justify, Justify::Centre);
        assert!(style.outline);
        assert_eq!(
            lines[0],
            vec![
                TextSpan {
                    text: "Cash: ".into(),
                    colour: [255, 0, 0, 200]
                },
                TextSpan {
                    text: "421.3".into(),
                    colour: [114, 204, 114, 200]
                },
            ]
        );
        let DrawItem::Text { style, lines, .. } = &frame.items[1] else {
            panic!("text")
        };
        assert_eq!(*style, TextStyle::default());
        assert_eq!(lines[0][0].text, "plain");
        // The next frame starts empty.
        assert!(take(&draw).is_empty());
    }

    #[test]
    fn labels_from_add_text_entry_fill_in() {
        let (lua, draw) = setup();
        lua.load(
            r#"
            local entries = {}
            function AddTextEntry(k, v) entries[k] = v end
            function GetLabelText(k) return entries[k] or "NULL" end
            AddTextEntry("GREET", "Hello ~a~!")
            BeginTextCommandDisplayText("GREET")
            AddTextComponentString("Dom")
            EndTextCommandDisplayText(0.0, 0.0)
            BeginTextCommandDisplayText("MISSING")
            AddTextComponentString("fallback")
            EndTextCommandDisplayText(0.0, 0.0)
            "#,
        )
        .exec()
        .expect("lua");
        let frame = take(&draw);
        let texts: Vec<String> = frame
            .items
            .iter()
            .map(|i| match i {
                DrawItem::Text { lines, .. } => lines[0][0].text.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(texts, vec!["Hello Dom!", "fallback"]);
    }

    #[test]
    fn rects_are_centre_based_and_capped() {
        let (lua, draw) = setup();
        lua.load(
            r#"
            DrawRect(0.5, 0.5, 0.2, 0.1, 0, 0, 0, 150)
            DrawRect(0.5, 0.5, 0.2, 0.1, 0, 0, 0, 0)
            DrawRect(0.5, 0.5, -1, 0.1, 0, 0, 0, 255)
            for i = 1, 2500 do DrawRect(0.1, 0.1, 0.01, 0.01, 255, 255, 255, 255) end
            "#,
        )
        .exec()
        .expect("lua");
        let frame = take(&draw);
        assert_eq!(frame.items.len(), MAX_DRAW_ITEMS_PER_RESOURCE);
        assert_eq!(
            frame.items[0],
            DrawItem::Rect {
                x: 0.5,
                y: 0.5,
                w: 0.2,
                h: 0.1,
                colour: [0, 0, 0, 150],
                anchor: None
            }
        );
    }

    #[test]
    fn world_to_screen_and_3d_text_anchors() {
        let (lua, draw) = setup();
        // No screen yet: nothing projects; the resolution is the default.
        let (ok, sx, sy): (bool, f64, f64) = lua
            .load("return World3dToScreen2d(0.5, 1.0, 0.5)")
            .eval()
            .unwrap();
        assert_eq!((ok, sx, sy), (false, -1.0, -1.0));
        let (w, h): (i64, i64) = lua
            .load("return GetActiveScreenResolution()")
            .eval()
            .unwrap();
        assert_eq!((w, h), (1920, 1080));

        draw.lock_recover().host = Some(Arc::new(FakeScreen));
        let (w, h): (i64, i64) = lua
            .load("return GetActiveScreenResolution()")
            .eval()
            .unwrap();
        assert_eq!((w, h), (2560, 1440));
        let aspect: f64 = lua.load("return GetAspectRatio(false)").eval().unwrap();
        assert!((aspect - 16.0 / 9.0).abs() < 1e-9);
        let (ok, _, _): (bool, f64, f64) = lua
            .load("return GetScreenCoordFromWorldCoord(0.5, -1.0, 0.5)")
            .eval()
            .unwrap();
        assert!(!ok, "behind the camera");
        let (ok, sx, _): (bool, f64, f64) = lua
            .load("return World3dToScreen2d(1.5, 1.0, 0.5)")
            .eval()
            .unwrap();
        assert!(!ok && sx == 1.5, "in front but off screen");

        lua.load(
            r#"
            local on, x, y = World3dToScreen2d(0.25, 5.0, 0.75)
            assert(on)
            SetTextCentre(1)
            SetTextEntry("STRING")
            AddTextComponentString("[E] Open")
            DrawText(x, y)
            DrawRect(x, y + 0.0125, 0.05, 0.03, 0, 0, 0, 100)
            DrawRect(0.9, 0.9, 0.05, 0.03, 0, 0, 0, 100)
            SetDrawOrigin(0.5, 2.0, 0.5, 0)
            DrawRect(0.0, 0.01, 0.05, 0.03, 0, 0, 0, 100)
            SetDrawOrigin(0.5, -2.0, 0.5, 0)
            DrawRect(0.0, 0.0, 0.05, 0.03, 0, 0, 0, 100)
            ClearDrawOrigin()
            "#,
        )
        .exec()
        .expect("lua");
        let frame = take(&draw);
        assert!(frame.anchored);
        assert_eq!(
            frame.items.len(),
            4,
            "the box behind the camera is not drawn"
        );
        let world = |i: usize| frame.items[i].anchor().map(|a| (a.world, a.dx, a.dy));
        assert_eq!(world(0), Some(([0.25, 5.0, 0.75], 0.0, 0.0)));
        let (w1, dx1, dy1) = world(1).unwrap();
        assert_eq!((w1, dx1), ([0.25, 5.0, 0.75], 0.0));
        assert!((dy1 - 0.0125).abs() < 1e-6);
        assert_eq!(world(2), None);
        assert_eq!(world(3), Some(([0.5, 2.0, 0.5], 0.0, 0.01)));
        let DrawItem::Rect { x, y, .. } = frame.items[3] else {
            panic!("rect")
        };
        assert!((x - 0.5).abs() < 1e-6 && (y - 0.51).abs() < 1e-6);
        // Projections and the draw origin do not outlive the frame.
        lua.load("DrawRect(0.25, 0.75, 0.1, 0.1, 0, 0, 0, 255)")
            .exec()
            .unwrap();
        let next = take(&draw);
        assert_eq!(next.items.len(), 1);
        assert!(next.items[0].anchor().is_none());
    }

    #[test]
    fn width_and_height_are_approximate_but_sane() {
        let (lua, _draw) = setup();
        let (w1, w2, h): (f64, f64, f64) = lua
            .load(
                r#"
                SetTextScale(0.35, 0.35)
                BeginTextCommandGetWidth("STRING")
                AddTextComponentString("abcd")
                local a = EndTextCommandGetWidth(true)
                SetTextScale(0.35, 0.35)
                BeginTextCommandGetWidth("STRING")
                AddTextComponentString("abcdabcd")
                local b = EndTextCommandGetWidth(true)
                return a, b, GetTextScaleHeight(0.35, 4)
                "#,
            )
            .eval()
            .unwrap();
        assert!(w1 > 0.0 && w1 < 0.1);
        assert!((w2 - 2.0 * w1).abs() < 1e-9);
        assert!(h > 0.01 && h < 0.05);
    }

    #[test]
    fn bad_arguments_are_ignored() {
        let (lua, draw) = setup();
        lua.load(
            r#"
            SetTextFont(nil)
            SetTextScale("x", nil)
            SetTextColour()
            DrawRect()
            DrawRect("a", 0.5, 0.1, 0.1)
            EndTextCommandDisplayText()
            DrawText(0.1, 0.1)
            AddTextComponentFloat(nil, 2)
            World3dToScreen2d()
            World3dToScreen2d({ x = 1, y = 2 })
            -- P2-3: string "NaN"/"inf"/"-inf" must be rejected as non-finite.
            DrawRect("NaN", 0.5, 0.2, 0.1, 255, 255, 255, 255)
            DrawRect(0.5, 0.5, "NaN", 0.1, 255, 255, 255, 255)
            DrawRect(0.5, 0.5, "inf", 0.1, 255, 255, 255, 255)
            DrawRect(0.5, 0.5, "-inf", 0.1, 255, 255, 255, 255)
            SetTextEntry("STRING")
            AddTextComponentString("bad")
            DrawText("NaN", "inf")
            World3dToScreen2d("NaN", 1.0, 0.0)
            World3dToScreen2d({ x = 0/0, y = 1.0, z = 0.0 })
            SetDrawOrigin("inf", 1.0, 0.0)
            "#,
        )
        .exec()
        .expect("no errors");
        assert!(take(&draw).is_empty());
    }
}

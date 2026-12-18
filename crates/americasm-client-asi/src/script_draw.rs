//! Shows what client scripts draw each frame with the per-frame drawing natives
//! (`DrawText`, `DrawRect`, see [`americasm_scripting::draw`]) on the overlay canvas, and gives
//! those natives the game's screen ([`GameDrawHost`]).
//!
//! The script tick (20 Hz) hands its list to the HUD snapshot; the overlay keeps showing it until
//! the next tick replaces it, so nothing flickers when the overlay renders faster than scripts
//! tick. Items anchored to a world point (3D text) are projected again with the live camera each
//! rendered frame.
//!
//! Script font ids map onto the overlay's fonts: 0 Chalet London -> Segoe UI, 1 House Script ->
//! Outfit, 2 monospace -> Consolas, 4 Chalet Comprime -> Segoe UI semibold, 7 Pricedown -> Outfit
//! extra bold; an id from `RegisterFontId` draws with the `.gfx` font a resource registered
//! (`OverlayFont::Custom`); any other id -> Segoe UI.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use americasm_scripting::draw::{
    DEFAULT_SCREEN, DrawAnchor, DrawHost, DrawItem, Justify, TEXT_LINE_PER_SCALE, TextSpan,
    TextStyle,
};

use crate::overlay_ui::{CameraProjectionSnapshot, InWorldHudSnapshot, OverlayCanvas, OverlayFont};

/// A camera read is reused this long (scripts may project hundreds of points a tick).
const CAMERA_REUSE: Duration = Duration::from_millis(4);

/// The game's screen for client scripts: the live camera and the swapchain size.
#[derive(Default)]
pub struct GameDrawHost {
    camera: Mutex<Option<(Instant, Option<CameraProjectionSnapshot>)>>,
}

impl GameDrawHost {
    fn camera(&self) -> Option<CameraProjectionSnapshot> {
        let mut cached = self.camera.lock().ok()?;
        let now = Instant::now();
        if let Some((at, cam)) = *cached
            && now.saturating_duration_since(at) < CAMERA_REUSE
        {
            return cam;
        }
        let cam = crate::overlay_d3d12::live_camera_snapshot(false);
        *cached = Some((now, cam));
        cam
    }
}

impl DrawHost for GameDrawHost {
    fn world_to_screen(&self, world: [f32; 3]) -> Option<(f32, f32)> {
        let cam = self.camera()?;
        project(&cam, world)
    }

    fn screen_resolution(&self) -> (u32, u32) {
        crate::overlay_d3d12::swapchain_size().unwrap_or(DEFAULT_SCREEN)
    }
}

/// `world` on the screen, normalized (`None` behind the camera).
fn project(cam: &CameraProjectionSnapshot, world: [f32; 3]) -> Option<(f32, f32)> {
    crate::overlay_d3d12::world_to_screen(world, &cam.view_proj, 1.0, 1.0).map(|(x, y, _)| (x, y))
}

/// The overlay font and weight for a script font id.
pub fn font_face(font: i32) -> (OverlayFont, u16) {
    use americasm_scripting::gfx_font::{FIRST_CUSTOM_FONT_ID, font_bytes};
    // A FiveM .gfx font a resource registered and that loaded; else the default face.
    if font >= FIRST_CUSTOM_FONT_ID {
        if font_bytes(font).is_some()
            && let Ok(n) = u16::try_from(font - FIRST_CUSTOM_FONT_ID)
        {
            return (OverlayFont::Custom(n), 400);
        }
        return (OverlayFont::SegoeUi, 500);
    }
    match font {
        1 => (OverlayFont::Outfit, 400),
        2 => (OverlayFont::Consolas, 500),
        4 => (OverlayFont::SegoeUi, 600),
        7 => (OverlayFont::Outfit, 800),
        _ => (OverlayFont::SegoeUi, 500),
    }
}

/// Changes whenever what [`render_script_draws`] paints would change: the frame, the pause
/// state that hides it, and (for items that follow world points) the camera.
pub fn fingerprint(hud: &InWorldHudSnapshot) -> u64 {
    let frame = &hud.script_draws;
    if frame.is_empty() {
        return 0;
    }
    let mut h = frame.hash ^ u64::from(crate::overlay_d3d12::is_game_paused());
    if frame.anchored
        && let Some(cam) = hud.camera
    {
        for v in cam.view_proj.iter().flatten() {
            h = (h ^ u64::from(v.to_bits())).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Where an item goes now (normalized): its anchor's live screen position plus its offset, or
/// where the script drew it. `None` when its anchor is behind the camera.
fn resolve(
    x: f32,
    y: f32,
    anchor: Option<&DrawAnchor>,
    cam: Option<&CameraProjectionSnapshot>,
) -> Option<(f32, f32)> {
    match (anchor, cam) {
        (Some(a), Some(cam)) => project(cam, a.world).map(|(sx, sy)| (sx + a.dx, sy + a.dy)),
        _ => Some((x, y)),
    }
}

/// One laid-out run of a line: text, colour, width in pixels.
type Run = (String, [u8; 4], i32);

/// Breaks coloured lines into lines no wider than `max_w` (a single word wider than that stays
/// whole), measuring with `measure`. Neighbouring pieces of one colour join into one run.
pub fn layout_lines(
    lines: &[Vec<TextSpan>],
    max_w: i32,
    measure: impl Fn(&str) -> i32,
) -> Vec<Vec<Run>> {
    let mut out: Vec<Vec<Run>> = Vec::new();
    for line in lines {
        let mut cur: Vec<Run> = Vec::new();
        let mut cur_w = 0;
        for span in line {
            for word in span.text.split_inclusive(' ') {
                let w = measure(word);
                if cur_w > 0 && cur_w + w > max_w && !word.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                cur_w += w;
                match cur.last_mut() {
                    Some(last) if last.1 == span.colour => {
                        last.0.push_str(word);
                        last.2 += w;
                    }
                    _ => cur.push((word.to_owned(), span.colour, w)),
                }
            }
        }
        out.push(cur);
    }
    out
}

/// Hard cap on `DrawItem::Text` items rasterized on the D3D12 `Present()` thread per frame (P2-3).
pub const MAX_TEXT_ITEMS_PER_FRAME: usize = 256;

/// Hard cap on individual `draw_text_clipped` glyph raster passes per frame across all outlined,
/// shadowed, and multi-line script `DrawText` items so a hostile script cannot stall `Present()` (P2-3).
pub const MAX_TEXT_RASTER_PASSES_PER_FRAME: usize = 2_048;

/// Paints the scripts' items for this frame, in the order they were drawn.
pub fn render_script_draws(canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
    let _ = render_script_draws_with_stats(canvas, hud);
}

fn render_script_draws_with_stats(
    canvas: &mut OverlayCanvas,
    hud: &InWorldHudSnapshot,
) -> (usize, usize) {
    let frame = hud.script_draws.clone();
    let cam = hud.camera.as_ref();
    // The first box painted, for the diagnostic below: its pixels and the colour asked for.
    let mut first_box: Option<([i32; 4], [u8; 4])> = None;
    let mut text_items_drawn = 0usize;
    let mut remaining_raster_passes = MAX_TEXT_RASTER_PASSES_PER_FRAME;
    for item in &frame.items {
        match item {
            DrawItem::Rect {
                x,
                y,
                w,
                h,
                colour,
                anchor,
            } => {
                let Some((x, y)) = resolve(*x, *y, anchor.as_ref(), cam) else {
                    continue;
                };
                let (pw, ph) = (canvas.phys_width as f32, canvas.phys_height as f32);
                let b = [
                    ((x - w / 2.0) * pw).round() as i32,
                    ((y - h / 2.0) * ph).round() as i32,
                    ((x + w / 2.0) * pw).round() as i32,
                    ((y + h / 2.0) * ph).round() as i32,
                ];
                canvas.blend_rect_phys(b[0], b[1], b[2], b[3], *colour);
                first_box.get_or_insert((b, *colour));
            }
            DrawItem::Text {
                x,
                y,
                anchor,
                style,
                lines,
            } => {
                if text_items_drawn >= MAX_TEXT_ITEMS_PER_FRAME || remaining_raster_passes == 0 {
                    continue;
                }
                let Some((x, y)) = resolve(*x, *y, anchor.as_ref(), cam) else {
                    continue;
                };
                text_items_drawn += 1;
                draw_text(canvas, x, y, style, lines, &mut remaining_raster_passes);
            }
        }
    }
    log_first_box(canvas, first_box);
    (
        text_items_drawn,
        MAX_TEXT_RASTER_PASSES_PER_FRAME - remaining_raster_passes,
    )
}

/// Logs, whenever it changes, where the frame's first box went on the canvas and the pixel at
/// its top-left inner corner after everything was painted (`script_draw_box`), so a box that
/// does not show in game can be told apart from one the canvas never held.
fn log_first_box(canvas: &OverlayCanvas, first: Option<([i32; 4], [u8; 4])>) {
    static LAST: Mutex<Option<([i32; 4], [u8; 4])>> = Mutex::new(None);
    let Ok(mut last) = LAST.lock() else {
        return;
    };
    if *last == first {
        return;
    }
    *last = first;
    let Some((b, colour)) = first else {
        return;
    };
    let (px, py) = (b[0].max(0) as u32 + 2, b[1].max(0) as u32 + 2);
    let pixel = (px < canvas.phys_width && py < canvas.phys_height).then(|| {
        let i = ((py * canvas.phys_width + px) * 4) as usize;
        [
            canvas.pixels[i],
            canvas.pixels[i + 1],
            canvas.pixels[i + 2],
            canvas.pixels[i + 3],
        ]
    });
    crate::diag_log::log(
        "script_draw_box",
        &format!(
            "box={b:?} rgba={colour:?} canvas={}x{} pixel={pixel:?} content={:?}",
            canvas.phys_width,
            canvas.phys_height,
            canvas.content_bounds()
        ),
    );
}

fn draw_text(
    canvas: &mut OverlayCanvas,
    x: f32,
    y: f32,
    style: &TextStyle,
    lines: &[Vec<TextSpan>],
    remaining_raster_passes: &mut usize,
) {
    if *remaining_raster_passes == 0 {
        return;
    }
    let (cw, ch) = (canvas.width as f32, canvas.height as f32);
    if !x.is_finite()
        || !y.is_finite()
        || !(-1.0..=2.0).contains(&x)
        || !(-1.0..=2.0).contains(&y)
    {
        return;
    }
    let px = (style.em() * ch).round().clamp(6.0, 200.0) as u16;
    let line_h = (style.scale * TEXT_LINE_PER_SCALE * ch).round().max(1.0) as i32;
    let (font, weight) = font_face(style.font);
    let (wrap0, wrap1) = (style.wrap.0 * cw, style.wrap.1 * cw);
    let max_w = match style.justify {
        Justify::Left => wrap1 - x * cw,
        Justify::Centre | Justify::Right => wrap1 - wrap0,
    }
    .max(f32::from(px)) as i32;
    let laid = layout_lines(lines, max_w, |s| {
        OverlayCanvas::measure_text(s, font, px, weight).0
    });
    let alpha = style.colour[3];
    let shadow_off = (i32::from(px) / 14).max(1);
    let top = (y * ch).round() as i32;
    for (i, runs) in laid.iter().enumerate() {
        if *remaining_raster_passes == 0 {
            return;
        }
        let line_w: i32 = runs.iter().map(|r| r.2).sum();
        let lx = match style.justify {
            Justify::Left => x * cw,
            Justify::Centre => x * cw - line_w as f32 / 2.0,
            Justify::Right => wrap1 - line_w as f32,
        }
        .round() as i32;
        let ly = top + i as i32 * line_h;
        let mut passes: Vec<(i32, i32, Option<[u8; 4]>)> = Vec::new();
        if style.shadow {
            passes.push((
                shadow_off,
                shadow_off,
                Some([0, 0, 0, (u32::from(alpha) * 3 / 4) as u8]),
            ));
        }
        if style.outline {
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                passes.push((dx, dy, Some([0, 0, 0, alpha])));
            }
        }
        passes.push((0, 0, None));
        for (dx, dy, tint) in passes {
            let mut cx = lx + dx;
            for (text, colour, w) in runs {
                if *remaining_raster_passes == 0 {
                    return;
                }
                *remaining_raster_passes -= 1;
                let c = tint.unwrap_or(*colour);
                let room = (canvas.width as i32).saturating_sub(cx).max(1);
                canvas.draw_text_clipped(cx, ly + dy, room, text, font, px, weight, c);
                cx += w;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_scripting::draw::{DrawFrame, parse_colour_codes};
    use std::sync::Arc;

    fn spans(t: &str) -> Vec<Vec<TextSpan>> {
        parse_colour_codes(t, [255, 255, 255, 255])
    }

    /// A FiveM .gfx font registered from a resource draws on the overlay with its own glyphs
    /// and advances (with `GFX_SAMPLE=<file.gfx>` and `OVERLAY_SHOTS=<dir>`, a real font is
    /// drawn to `gfx-font.png` as well).
    #[test]
    fn registered_gfx_font_draws_with_its_own_glyphs() {
        use americasm_scripting::gfx_font;
        let font = gfx_font::gfx_to_ttf(&gfx_font::test_support::sample(false)).unwrap();
        gfx_font::register_font(&[&font.name], font.ttf);
        let id = gfx_font::font_id(&font.name).unwrap();
        let (face, _) = font_face(id);
        assert!(matches!(face, OverlayFont::Custom(_)));
        // A = 1200, O = 1100 units of 2048, kerned -80: about 43 px at 40 px.
        let (w, _) = OverlayCanvas::measure_text("AO", face, 40, 400);
        assert!((41..=46).contains(&w), "width {w}");
        let mut canvas = OverlayCanvas::new(200, 80);
        canvas.draw_text_clipped(10, 10, 180, "AO", face, 40, 400, [255, 255, 255, 255]);
        let lit = canvas.pixels.chunks(4).filter(|p| p[3] > 128).count();
        assert!(lit > 300, "only {lit} pixels drawn");
        if let (Ok(path), Ok(dir)) = (std::env::var("GFX_SAMPLE"), std::env::var("OVERLAY_SHOTS")) {
            let real = gfx_font::gfx_to_ttf(&std::fs::read(path).unwrap()).unwrap();
            gfx_font::register_font(&[&real.name], real.ttf);
            let (face, _) = font_face(gfx_font::font_id(&real.name).unwrap());
            let mut canvas = OverlayCanvas::new(900, 140);
            canvas.draw_text_clipped(10, 10, 880, "Hello FiveM .gfx font! 0123", face, 48, 400, [255, 255, 255, 255]);
            canvas.draw_text_clipped(10, 75, 880, "Hello default font", OverlayFont::SegoeUi, 48, 500, [255, 255, 255, 255]);
            let file = std::fs::File::create(std::path::Path::new(&dir).join("gfx-font.png")).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), canvas.phys_width, canvas.phys_height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&canvas.pixels).unwrap();
        }
    }

    #[test]
    fn words_wrap_and_colours_join() {
        let m = |s: &str| s.chars().count() as i32 * 10;
        let laid = layout_lines(&spans("aaa bbb ccc~r~ddd"), 80, m);
        let texts: Vec<Vec<&str>> = laid
            .iter()
            .map(|l| l.iter().map(|r| r.0.as_str()).collect())
            .collect();
        assert_eq!(texts, vec![vec!["aaa bbb "], vec!["ccc", "ddd"]]);
        assert_eq!(laid[1][1].1, [224, 50, 50, 255]);
        assert_eq!(laid[0][0].2, 80);
        // A word wider than the line stays whole; newlines stay.
        let laid = layout_lines(&spans("abcdefghijkl~n~x"), 50, m);
        assert_eq!(laid.len(), 2);
        assert_eq!(laid[0][0].0, "abcdefghijkl");
    }

    #[test]
    fn fonts_map_to_overlay_faces() {
        assert_eq!(font_face(0).0, OverlayFont::SegoeUi);
        assert_eq!(font_face(1).0, OverlayFont::Outfit);
        assert_eq!(font_face(2).0, OverlayFont::Consolas);
        assert_eq!(font_face(4), (OverlayFont::SegoeUi, 600));
        assert_eq!(font_face(7), (OverlayFont::Outfit, 800));
        assert_eq!(font_face(99).0, OverlayFont::SegoeUi);
        // A registered .gfx font draws with its own face; an id without a font falls back.
        let id = americasm_scripting::gfx_font::font_id("script-draw-test-font").unwrap();
        assert_eq!(font_face(id).0, OverlayFont::SegoeUi);
        americasm_scripting::gfx_font::register_font(&["script-draw-test-font"], vec![0; 4]);
        assert!(matches!(font_face(id).0, OverlayFont::Custom(_)));
    }

    fn camera() -> CameraProjectionSnapshot {
        // Orthographic-like: world (x, z) -> clip (2x - 1, 1 - 2z) with w = 1 for y > 0.
        let mut vp = [[0.0f32; 4]; 4];
        vp[0][0] = 2.0;
        vp[3][0] = -1.0;
        vp[2][1] = -2.0;
        vp[3][1] = 1.0;
        vp[1][3] = 1.0;
        CameraProjectionSnapshot {
            view_proj: vp,
            cam_pos: [0.0; 3],
            cam_fwd: [0.0, 1.0, 0.0],
        }
    }

    #[test]
    fn anchored_items_follow_the_camera() {
        let cam = camera();
        // ndc_x = 2*0.25 - 1 = -0.5 -> 0.25; ndc_y = 1 - 2*0.75 = -0.5 -> 0.75.
        let (sx, sy) = project(&cam, [0.25, 1.0, 0.75]).unwrap();
        assert!((sx - 0.25).abs() < 1e-5 && (sy - 0.75).abs() < 1e-5);
        assert!(project(&cam, [0.25, -1.0, 0.75]).is_none());
        let a = DrawAnchor {
            world: [0.25, 1.0, 0.75],
            dx: 0.0,
            dy: 0.0125,
        };
        let (x, y) = resolve(0.9, 0.9, Some(&a), Some(&cam)).unwrap();
        assert!((x - 0.25).abs() < 1e-5 && (y - 0.7625).abs() < 1e-5);
        assert_eq!(resolve(0.9, 0.9, Some(&a), None), Some((0.9, 0.9)));
        let behind = DrawAnchor {
            world: [0.0, -1.0, 0.0],
            dx: 0.0,
            dy: 0.0,
        };
        assert_eq!(resolve(0.9, 0.9, Some(&behind), Some(&cam)), None);

        let mut hud = InWorldHudSnapshot {
            script_draws: Arc::new(DrawFrame::new(vec![DrawItem::Rect {
                x: 0.5,
                y: 0.5,
                w: 0.1,
                h: 0.1,
                colour: [0; 4],
                anchor: Some(a),
            }])),
            camera: Some(cam),
            ..InWorldHudSnapshot::default()
        };
        let before = fingerprint(&hud);
        hud.camera.as_mut().unwrap().view_proj[3][0] = -0.9;
        assert_ne!(before, fingerprint(&hud));
        assert_eq!(fingerprint(&InWorldHudSnapshot::default()), 0);
    }

    #[test]
    fn rects_blend_and_text_paints() {
        let mut canvas = OverlayCanvas::new(400, 200);
        let hud = InWorldHudSnapshot {
            script_draws: Arc::new(DrawFrame::new(vec![
                DrawItem::Rect {
                    x: 0.5,
                    y: 0.5,
                    w: 0.5,
                    h: 0.5,
                    colour: [255, 0, 0, 255],
                    anchor: None,
                },
                DrawItem::Rect {
                    x: 0.5,
                    y: 0.5,
                    w: 0.1,
                    h: 0.1,
                    colour: [0, 0, 255, 128],
                    anchor: None,
                },
                DrawItem::Text {
                    x: 0.05,
                    y: 0.05,
                    anchor: None,
                    style: TextStyle {
                        scale: 1.0,
                        outline: true,
                        shadow: true,
                        ..TextStyle::default()
                    },
                    lines: spans("Hi ~g~there"),
                },
            ])),
            ..InWorldHudSnapshot::default()
        };
        render_script_draws(&mut canvas, &hud);
        let px = |x: u32, y: u32| {
            let i = ((y * canvas.phys_width + x) * 4) as usize;
            [
                canvas.pixels[i],
                canvas.pixels[i + 1],
                canvas.pixels[i + 2],
                canvas.pixels[i + 3],
            ]
        };
        assert_eq!(px(120, 60), [255, 0, 0, 255], "opaque box");
        let mid = px(200, 100);
        assert_eq!(mid[3], 255);
        assert!(mid[2] > 100 && mid[0] > 100, "half blue over red: {mid:?}");
        assert_eq!(px(4, 196), [0, 0, 0, 0], "outside everything");
        // Some text pixels in the top-left band.
        let painted = (0..45u32)
            .flat_map(|y| (0..200u32).map(move |x| (x, y)))
            .filter(|&(x, y)| px(x, y)[3] > 0)
            .count();
        assert!(painted > 20, "text drew {painted} pixels");
    }

    #[test]
    fn p2_3_text_rasterization_is_strictly_bounded_on_present_thread() {
        let mut canvas = OverlayCanvas::new(320, 180);
        let style = TextStyle {
            scale: 1.0,
            outline: true,
            shadow: true,
            ..TextStyle::default()
        };
        let multi = spans("L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8");
        let items: Vec<DrawItem> = (0..1_000)
            .map(|_| DrawItem::Text {
                x: 0.05,
                y: 0.05,
                anchor: None,
                style,
                lines: multi.clone(),
            })
            .collect();
        let hud = InWorldHudSnapshot {
            script_draws: Arc::new(DrawFrame::new(items)),
            ..InWorldHudSnapshot::default()
        };
        let (items_drawn, raster_passes) = render_script_draws_with_stats(&mut canvas, &hud);
        assert!(
            items_drawn <= MAX_TEXT_ITEMS_PER_FRAME,
            "items_drawn={items_drawn} exceeded {MAX_TEXT_ITEMS_PER_FRAME}"
        );
        assert!(
            raster_passes <= MAX_TEXT_RASTER_PASSES_PER_FRAME,
            "raster_passes={raster_passes} exceeded {MAX_TEXT_RASTER_PASSES_PER_FRAME}"
        );
        assert_eq!(raster_passes, MAX_TEXT_RASTER_PASSES_PER_FRAME);
    }
}

//! The overlay's UI font (Outfit): outlines rasterized with swash at fractional pen
//! positions, with the font's own advances and kerning.
//!
//! GDI drew every glyph on its own, snapped to whole pixels and hinted for GDI, which made
//! letter spacing uneven and shapes blocky. Here glyphs keep their designed advances (summed
//! as fractions, not rounded per letter), pairs are kerned, and each glyph is rasterized at
//! one of [`SUBPIXEL_STEPS`] horizontal offsets so stems land where the layout puts them.

use std::collections::HashMap;
use std::sync::Mutex;

use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Format, Vector};
use swash::{FontRef, GlyphId};

use super::{CachedGlyph, OverlayFont};

/// Embedded Outfit static faces (SIL OFL, Latin subset): Regular, Medium, SemiBold.
pub(super) static UI_TTF_FACES: [&[u8]; 3] = [
    include_bytes!("../../assets/fonts/Outfit-Regular.ttf"),
    include_bytes!("../../assets/fonts/Outfit-Medium.ttf"),
    include_bytes!("../../assets/fonts/Outfit-SemiBold.ttf"),
];

/// Display face for the home headline. Swap this to give the headline its own font.
static DISPLAY_TTF_FACE: &[u8] = UI_TTF_FACES[2];

/// Horizontal positions a glyph can be rasterized at within one pixel.
pub(super) const SUBPIXEL_STEPS: u8 = 4;

/// Slight coverage boost for small text. Plain linear coverage drawn light-on-dark reads thin
/// and grey; this lifts partial pixels the way browsers' text contrast does, without
/// thickening stems that are already fully covered.
fn contrast(cov: u8, px: u16) -> u8 {
    if cov == 0 || cov == 255 {
        return cov;
    }
    // Strongest at small sizes, none from 40 px up.
    let amount = (1.0 - (f32::from(px) - 12.0) / 28.0).clamp(0.0, 1.0) * 0.25;
    let c = f32::from(cov) / 255.0;
    let boosted = c.powf(1.0 / (1.0 + amount));
    (boosted * 255.0).round() as u8
}

/// Index of the embedded face used for `weight` (400, 500 or 600, so bold is never faked);
/// [`DISPLAY_FACE`] for the display face, which has one weight; [`CUSTOM_FACE_BASE`] + n for
/// script font n (`RegisterFontFile`).
pub(super) const fn face_index(weight: u16, font: OverlayFont) -> usize {
    if let OverlayFont::Custom(n) = font {
        CUSTOM_FACE_BASE + n as usize
    } else if matches!(font, OverlayFont::Display) {
        DISPLAY_FACE
    } else if weight < 450 {
        0
    } else if weight < 550 {
        1
    } else {
        2
    }
}

/// [`face_index`] of the display face.
const DISPLAY_FACE: usize = 3;
/// [`face_index`] of script font 0 (`RegisterFontFile` fonts follow).
const CUSTOM_FACE_BASE: usize = 16;

fn face(index: usize) -> Option<FontRef<'static>> {
    if index >= CUSTOM_FACE_BASE {
        let id = americasm_scripting::gfx_font::FIRST_CUSTOM_FONT_ID
            + i32::try_from(index - CUSTOM_FACE_BASE).ok()?;
        return FontRef::from_index(americasm_scripting::gfx_font::font_bytes(id)?, 0);
    }
    if index == DISPLAY_FACE {
        return FontRef::from_index(DISPLAY_TTF_FACE, 0);
    }
    #[cfg(test)]
    if let Some(faces) = test_faces() {
        return FontRef::from_index(faces[index], 0);
    }
    FontRef::from_index(UI_TTF_FACES[index], 0)
}

/// Test renders can swap in other faces: `OVERLAY_FONT_FILES=regular.ttf;medium.ttf;semibold.ttf`.
#[cfg(test)]
fn test_faces() -> Option<&'static [&'static [u8]; 3]> {
    static FACES: std::sync::OnceLock<Option<[&'static [u8]; 3]>> = std::sync::OnceLock::new();
    FACES
        .get_or_init(|| {
            let list = std::env::var("OVERLAY_FONT_FILES").ok()?;
            let files: Vec<&'static [u8]> = list
                .split(';')
                .map(|path| {
                    let bytes = std::fs::read(path).ok()?;
                    Some(&*Box::leak(bytes.into_boxed_slice()))
                })
                .collect::<Option<_>>()?;
            files.try_into().ok()
        })
        .as_ref()
}

struct Engine {
    scale: ScaleContext,
    shape: ShapeContext,
    /// Kerning between two glyphs in font units, per face.
    kern: HashMap<(usize, GlyphId, GlyphId), f32>,
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with_engine<R>(f: impl FnOnce(&mut Engine) -> R) -> R {
    let mut guard = ENGINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let engine = guard.get_or_insert_with(|| Engine {
        scale: ScaleContext::new(),
        shape: ShapeContext::new(),
        kern: HashMap::new(),
    });
    f(engine)
}

/// Font units per em of the embedded faces.
fn units_per_em(font: FontRef<'_>) -> f32 {
    f32::from(font.metrics(&[]).units_per_em.max(1))
}

/// Cell `(ascent, height)` in pixels at `px`, matching what GDI used for the same font size
/// (`CreateFontW(-px)`: rounded Windows ascent plus rounded descent) so layouts don't move.
pub(super) fn cell_metrics(px: u16, font: OverlayFont) -> (i32, i32) {
    let Some(font) = face(face_index(400, font)) else {
        return (i32::from(px), i32::from(px));
    };
    let m = font.metrics(&[]);
    let upem = units_per_em(font);
    let ascent = (m.ascent * f32::from(px) / upem).round() as i32;
    let descent = (m.descent.abs() * f32::from(px) / upem).round() as i32;
    (ascent, (ascent + descent).max(1))
}

/// Glyph for `ch`, or `None` when the font has no glyph for it (the caller falls back).
pub(super) fn glyph_id(weight: u16, font: OverlayFont, ch: char) -> Option<GlyphId> {
    let font = face(face_index(weight, font))?;
    let id = font.charmap().map(ch);
    (id != 0).then_some(id)
}

/// Advance of `id` in pixels at `px`, unrounded.
pub(super) fn advance(weight: u16, font: OverlayFont, px: u16, id: GlyphId) -> f32 {
    let Some(font) = face(face_index(weight, font)) else {
        return 0.0;
    };
    font.glyph_metrics(&[]).advance_width(id) * f32::from(px) / units_per_em(font)
}

/// Kerning in pixels at `px` between the glyphs of `a` and `b` (usually negative).
pub(super) fn kerning(weight: u16, font: OverlayFont, px: u16, a: char, b: char) -> f32 {
    let index = face_index(weight, font);
    let Some(font) = face(index) else {
        return 0.0;
    };
    let charmap = font.charmap();
    let (ga, gb) = (charmap.map(a), charmap.map(b));
    if ga == 0 || gb == 0 {
        return 0.0;
    }
    let units = with_engine(|engine| {
        if let Some(&k) = engine.kern.get(&(index, ga, gb)) {
            return k;
        }
        // Shape the pair once in font units; the first glyph's shaped advance minus its
        // nominal advance is the pair kerning. Substituted glyphs (contextual forms) count as 0.
        let nominal = font.glyph_metrics(&[]).advance_width(ga);
        let mut shaped = None;
        let mut first_id = None;
        let mut pair = [0u8; 8];
        let mut len = a.encode_utf8(&mut pair).len();
        len += b.encode_utf8(&mut pair[len..]).len();
        let text = std::str::from_utf8(&pair[..len]).unwrap_or_default();
        let mut shaper = engine.shape.builder(font).build();
        shaper.add_str(text);
        shaper.shape_with(|cluster| {
            if let Some(g) = cluster.glyphs.first()
                && shaped.is_none()
            {
                shaped = Some(g.advance);
                first_id = Some(g.id);
            }
        });
        let k = match (shaped, first_id) {
            (Some(adv), Some(id)) if id == ga => adv - nominal,
            _ => 0.0,
        };
        engine.kern.insert((index, ga, gb), k);
        k
    });
    units * f32::from(px) / units_per_em(font)
}

/// Rasterizes `id` at `px`, shifted right by `subpx / SUBPIXEL_STEPS` of a pixel, into a
/// cell whose top is the line top and whose `left` is the bitmap's offset from the pen.
pub(super) fn rasterize(
    weight: u16,
    font: OverlayFont,
    px: u16,
    id: GlyphId,
    subpx: u8,
) -> Option<CachedGlyph> {
    let (ascent, cell_h) = cell_metrics(px, font);
    let adv = advance(weight, font, px, id);
    let font = face(face_index(weight, font))?;
    with_engine(|engine| {
        let mut scaler = engine.scale.builder(font).size(f32::from(px)).hint(false).build();
        let offset = f32::from(subpx) / f32::from(SUBPIXEL_STEPS);
        let image = Render::new(&[Source::Outline])
            .format(Format::Alpha)
            .offset(Vector::new(offset, 0.0))
            .render(&mut scaler, id)?;
        let p = image.placement;
        let width = p.width;
        let mut alpha = vec![0u8; width as usize * cell_h as usize];
        if width > 0 {
            for row in 0..p.height as i32 {
                let dy = ascent - p.top + row;
                if !(0..cell_h).contains(&dy) {
                    continue;
                }
                let src = row as usize * width as usize;
                let dst = dy as usize * width as usize;
                for (d, &s) in alpha[dst..dst + width as usize]
                    .iter_mut()
                    .zip(&image.data[src..src + width as usize])
                {
                    *d = contrast(s, px);
                }
            }
        }
        Some(CachedGlyph {
            width,
            height: cell_h as u32,
            advance: adv.ceil() as i32,
            left: p.left,
            alpha,
        })
    })
}

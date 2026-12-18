//! FiveM custom fonts: Scaleform `.gfx` font files (`RegisterFontFile`) turned into TrueType
//! fonts the client overlay draws text with.
//!
//! A `.gfx` font is a Flash movie (`GFX`/`CFX`, or plain `FWS`/`CWS`) holding a `DefineFont3`
//! (or `DefineFont2`) tag: glyph outlines made of straight and quadratic edges, the character
//! of each glyph, and usually the advances, ascent, descent and kerning pairs. TrueType glyphs
//! are quadratic too, so the outlines carry over exactly (scaled to 2048 units per em).
//!
//! Flash fills glyphs even-odd while TrueType fills non-zero, so each contour is turned to the
//! TrueType direction from how deeply it is nested: outlines clockwise, holes counter-clockwise.
//!
//! Registered fonts live for the whole process (a client has a handful); [`MAX_FONTS`] caps it.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};

/// Units per em of the TrueType fonts made here.
pub const UNITS_PER_EM: u16 = 2048;
/// Largest `.gfx` file read (and largest uncompressed movie).
pub const MAX_GFX_BYTES: usize = 16 * 1024 * 1024;
/// Fonts one client can register (all resources together).
pub const MAX_FONTS: usize = 64;
/// First font id `RegisterFontId` hands out; ids below are the game's built-in fonts.
pub const FIRST_CUSTOM_FONT_ID: i32 = 1000;

/// A font read from a `.gfx` file.
#[derive(Clone, Debug)]
pub struct GfxFont {
    /// The font's own name (`DefineFont` name, e.g. `Comic Sans MS`).
    pub name: String,
    /// Glyphs with a character.
    pub glyphs: usize,
    /// A complete TrueType font.
    pub ttf: Vec<u8>,
}

/// Reads the first font in a `.gfx` (or `.swf`) file and makes a TrueType font of it.
pub fn gfx_to_ttf(file: &[u8]) -> Result<GfxFont, String> {
    let movie = movie_body(file)?;
    let mut r = Bits::new(&movie);
    // Frame rect, frame rate, frame count.
    let nbits = r.ub(5)? as u32;
    r.skip_bits(nbits * 4)?;
    r.align();
    r.skip_bytes(4)?;
    let mut best: Option<(Vec<u8>, bool)> = None;
    let mut compacted = false;
    while let Ok(head) = r.u16() {
        let code = head >> 6;
        let mut len = usize::from(head & 0x3f);
        if len == 0x3f {
            len = r.u32()? as usize;
        }
        let body = r.bytes(len)?;
        match code {
            0 => break,
            48 | 75 => {
                let glyphs = body
                    .get(5 + body.get(4).copied().unwrap_or(0) as usize..)
                    .and_then(|b| b.get(..2))
                    .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                let better = best.as_ref().is_none_or(|(b, _)| glyph_count(b) < glyphs);
                if better {
                    best = Some((body.to_vec(), code == 75));
                }
            }
            1005 => compacted = true,
            _ => {}
        }
    }
    let Some((tag, font3)) = best else {
        return Err(if compacted {
            "this .gfx holds a compacted Scaleform font (DefineCompactedFont), which is not supported; export it without font compaction".to_owned()
        } else {
            "no font in this .gfx file".to_owned()
        });
    };
    let font = parse_define_font(&tag, font3)?;
    let ttf = build_ttf(&font)?;
    Ok(GfxFont {
        name: font.name.clone(),
        glyphs: font.glyphs.iter().filter(|g| g.code != 0).count(),
        ttf,
    })
}

fn glyph_count(tag: &[u8]) -> u16 {
    let nl = tag.get(4).copied().unwrap_or(0) as usize;
    tag.get(5 + nl..7 + nl)
        .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
}

/// The movie after the 8-byte header, uncompressed.
fn movie_body(file: &[u8]) -> Result<Vec<u8>, String> {
    if file.len() < 8 || file.len() > MAX_GFX_BYTES {
        return Err("not a .gfx file (size)".to_owned());
    }
    let sig = &file[..3];
    let declared = u32::from_le_bytes([file[4], file[5], file[6], file[7]]) as usize;
    match sig {
        b"GFX" | b"FWS" => Ok(file[8..].to_vec()),
        b"CFX" | b"CWS" => {
            if declared > MAX_GFX_BYTES {
                return Err("the .gfx file is too large".to_owned());
            }
            let mut out = Vec::with_capacity(declared.min(MAX_GFX_BYTES));
            flate2::read::ZlibDecoder::new(&file[8..])
                .take(MAX_GFX_BYTES as u64)
                .read_to_end(&mut out)
                .map_err(|e| format!("the .gfx file is damaged: {e}"))?;
            Ok(out)
        }
        _ => Err("not a .gfx file (no GFX/CFX/FWS/CWS header)".to_owned()),
    }
}

/// One glyph: its character and its outline in font units (y up, [`UNITS_PER_EM`] per em).
#[derive(Clone, Debug, Default)]
struct Glyph {
    code: u16,
    contours: Vec<Vec<Point>>,
    advance: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    x: i32,
    y: i32,
    on: bool,
}

#[derive(Debug, Default)]
struct Font {
    name: String,
    bold: bool,
    italic: bool,
    glyphs: Vec<Glyph>,
    ascent: i32,
    descent: i32,
    leading: i32,
    kerning: Vec<(u16, u16, i32)>,
}

fn parse_define_font(t: &[u8], font3: bool) -> Result<Font, String> {
    let bad = || "the font in this .gfx file is damaged".to_owned();
    let em = if font3 { 20_480.0 } else { 1024.0 };
    let scale = f64::from(UNITS_PER_EM) / em;
    let flags = *t.get(2).ok_or_else(bad)?;
    let has_layout = flags & 0x80 != 0;
    let wide_offsets = flags & 0x08 != 0;
    let wide_codes = flags & 0x04 != 0;
    let name_len = *t.get(4).ok_or_else(bad)? as usize;
    let name_bytes = t.get(5..5 + name_len).ok_or_else(bad)?;
    let name = String::from_utf8_lossy(name_bytes)
        .trim_end_matches('\0')
        .trim()
        .to_owned();
    let mut p = 5 + name_len;
    let n = usize::from(u16::from_le_bytes(
        t.get(p..p + 2)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    ));
    p += 2;
    let table = p;
    let off_size = if wide_offsets { 4 } else { 2 };
    let read_off = |at: usize| -> Option<usize> {
        let b = t.get(at..at + off_size)?;
        Some(if wide_offsets {
            u32::from_le_bytes(b.try_into().ok()?) as usize
        } else {
            usize::from(u16::from_le_bytes(b.try_into().ok()?))
        })
    };
    let mut offsets = Vec::with_capacity(n);
    for i in 0..n {
        offsets.push(read_off(table + i * off_size).ok_or_else(bad)?);
    }
    let code_off = if n > 0 || t.len() > table + n * off_size {
        read_off(table + n * off_size).unwrap_or(n * off_size)
    } else {
        0
    };
    let mut glyphs = Vec::with_capacity(n);
    for i in 0..n {
        let start = table + offsets[i];
        let end = table + offsets.get(i + 1).copied().unwrap_or(code_off);
        let shape = t.get(start..end.max(start)).ok_or_else(bad)?;
        let contours = parse_shape(shape, scale).ok_or_else(bad)?;
        glyphs.push(Glyph {
            code: 0,
            contours,
            advance: 0,
        });
    }
    let mut p = table + code_off;
    for g in &mut glyphs {
        g.code = if wide_codes {
            let b = t.get(p..p + 2).ok_or_else(bad)?;
            p += 2;
            u16::from_le_bytes([b[0], b[1]])
        } else {
            let b = *t.get(p).ok_or_else(bad)?;
            p += 1;
            u16::from(b)
        };
    }
    let s = |v: i32| (f64::from(v) * scale).round() as i32;
    let mut font = Font {
        name,
        bold: flags & 0x01 != 0,
        italic: flags & 0x02 != 0,
        glyphs,
        ..Font::default()
    };
    if has_layout {
        let rd16 = |at: usize| -> Option<[u8; 2]> { t.get(at..at + 2)?.try_into().ok() };
        font.ascent = s(i32::from(u16::from_le_bytes(rd16(p).ok_or_else(bad)?)));
        font.descent = s(i32::from(u16::from_le_bytes(rd16(p + 2).ok_or_else(bad)?)));
        font.leading = s(i32::from(i16::from_le_bytes(rd16(p + 4).ok_or_else(bad)?)));
        p += 6;
        for g in &mut font.glyphs {
            g.advance = s(i32::from(i16::from_le_bytes(rd16(p).ok_or_else(bad)?)));
            p += 2;
        }
        // Bounds: one RECT per glyph, each byte aligned.
        let mut r = Bits::new(t.get(p..).unwrap_or(&[]));
        for _ in 0..n {
            let nb = r.ub(5).map_err(|_| bad())? as u32;
            r.skip_bits(nb * 4).map_err(|_| bad())?;
            r.align();
        }
        p += r.pos;
        // Kerning is optional in practice: a file cut short after the bounds still draws.
        if let Some(b) = rd16(p) {
            let count = usize::from(u16::from_le_bytes(b));
            p += 2;
            let code = |at: usize| -> Option<(u16, usize)> {
                if wide_codes {
                    Some((u16::from_le_bytes(rd16(at)?), 2))
                } else {
                    Some((u16::from(*t.get(at)?), 1))
                }
            };
            for _ in 0..count {
                let Some((a, la)) = code(p) else { break };
                let Some((b, lb)) = code(p + la) else { break };
                let Some(adj) = rd16(p + la + lb) else { break };
                p += la + lb + 2;
                font.kerning
                    .push((a, b, s(i32::from(i16::from_le_bytes(adj)))));
            }
        }
    } else {
        // No layout: advance = right edge of the outline plus a small gap.
        let (mut top, mut bottom) = (0, 0);
        for g in &mut font.glyphs {
            let xmax = g.contours.iter().flatten().map(|q| q.x).max().unwrap_or(0);
            g.advance = xmax + i32::from(UNITS_PER_EM) / 16;
            for q in g.contours.iter().flatten() {
                top = top.max(q.y);
                bottom = bottom.min(q.y);
            }
        }
        font.ascent = top.max(i32::from(UNITS_PER_EM) * 4 / 5);
        font.descent = (-bottom).max(i32::from(UNITS_PER_EM) / 5);
    }
    if font.ascent <= 0 {
        font.ascent = i32::from(UNITS_PER_EM) * 4 / 5;
    }
    if font.descent <= 0 {
        font.descent = i32::from(UNITS_PER_EM) / 5;
    }
    Ok(font)
}

/// The contours of one glyph SHAPE, scaled to font units with y up and turned to TrueType's
/// direction. `None` if the shape is damaged.
fn parse_shape(shape: &[u8], scale: f64) -> Option<Vec<Vec<Point>>> {
    let mut r = Bits::new(shape);
    let mut fill_bits = r.ub(4).ok()? as u32;
    let mut line_bits = r.ub(4).ok()? as u32;
    let mut contours: Vec<Vec<Point>> = Vec::new();
    let mut cur: Vec<Point> = Vec::new();
    let (mut x, mut y) = (0i64, 0i64);
    let pt = |x: i64, y: i64, on: bool| Point {
        x: (x as f64 * scale).round() as i32,
        y: (-(y as f64) * scale).round() as i32,
        on,
    };
    let mut steps = 0usize;
    loop {
        steps += 1;
        if steps > 1_000_000 {
            return None;
        }
        let Ok(edge) = r.ub(1) else { break };
        if edge == 0 {
            let flags = r.ub(5).ok()?;
            if flags == 0 {
                break;
            }
            if flags & 0x01 != 0 {
                let nb = r.ub(5).ok()? as u32;
                x = r.sb(nb).ok()?;
                y = r.sb(nb).ok()?;
                if cur.len() > 1 {
                    contours.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                cur.push(pt(x, y, true));
            }
            if flags & 0x02 != 0 {
                r.ub(fill_bits).ok()?;
            }
            if flags & 0x04 != 0 {
                r.ub(fill_bits).ok()?;
            }
            if flags & 0x08 != 0 {
                r.ub(line_bits).ok()?;
            }
            if flags & 0x10 != 0 {
                // New styles do not belong in a font glyph; read past their counts if empty.
                r.align();
                let fills = r.u8().ok()?;
                let lines = r.u8().ok()?;
                if fills != 0 || lines != 0 {
                    return None;
                }
                fill_bits = r.ub(4).ok()? as u32;
                line_bits = r.ub(4).ok()? as u32;
            }
            continue;
        }
        if cur.is_empty() {
            cur.push(pt(x, y, true));
        }
        let straight = r.ub(1).ok()?;
        let nb = r.ub(4).ok()? as u32 + 2;
        if straight == 1 {
            let general = r.ub(1).ok()?;
            let (dx, dy) = if general == 1 {
                (r.sb(nb).ok()?, r.sb(nb).ok()?)
            } else if r.ub(1).ok()? == 1 {
                (0, r.sb(nb).ok()?)
            } else {
                (r.sb(nb).ok()?, 0)
            };
            x += dx;
            y += dy;
            cur.push(pt(x, y, true));
        } else {
            let cx = x + r.sb(nb).ok()?;
            let cy = y + r.sb(nb).ok()?;
            x = cx + r.sb(nb).ok()?;
            y = cy + r.sb(nb).ok()?;
            cur.push(pt(cx, cy, false));
            cur.push(pt(x, y, true));
        }
    }
    if cur.len() > 1 {
        contours.push(cur);
    }
    for c in &mut contours {
        // Closing point repeats the start.
        if c.len() > 1 && c.first() == c.last() {
            c.pop();
        }
        // Points the rounding made equal to their neighbour add nothing.
        c.dedup_by(|b, a| a.x == b.x && a.y == b.y && a.on == b.on);
    }
    contours.retain(|c| c.len() >= 2);
    orient(&mut contours);
    Some(contours)
}

/// Turns each contour so non-zero filling draws what even-odd filling drew: contours nested
/// an even number of times run clockwise, the others counter-clockwise.
fn orient(contours: &mut [Vec<Point>]) {
    let areas: Vec<i64> = contours.iter().map(|c| signed_area2(c)).collect();
    for i in 0..contours.len() {
        let probe = contours[i][0];
        let depth = (0..contours.len())
            .filter(|&j| j != i && inside(&contours[j], probe))
            .count();
        // Positive area = counter-clockwise with y up.
        let want_ccw = depth % 2 == 1;
        if areas[i] != 0 && (areas[i] > 0) != want_ccw {
            contours[i].reverse();
        }
    }
}

fn signed_area2(c: &[Point]) -> i64 {
    let n = c.len();
    (0..n)
        .map(|i| {
            let (a, b) = (c[i], c[(i + 1) % n]);
            i64::from(a.x) * i64::from(b.y) - i64::from(b.x) * i64::from(a.y)
        })
        .sum()
}

/// Even-odd point-in-polygon on the contour's points (control points included: close enough
/// to decide nesting of glyph outlines, which never cross).
fn inside(c: &[Point], p: Point) -> bool {
    let n = c.len();
    let mut odd = false;
    let (px, py) = (f64::from(p.x), f64::from(p.y));
    for i in 0..n {
        let (a, b) = (c[i], c[(i + n - 1) % n]);
        let (ax, ay, bx, by) = (
            f64::from(a.x),
            f64::from(a.y),
            f64::from(b.x),
            f64::from(b.y),
        );
        if (ay > py) != (by > py) && px < (bx - ax) * (py - ay) / (by - ay) + ax {
            odd = !odd;
        }
    }
    odd
}

// ---------------------------------------------------------------------------------------------
// TrueType writer
// ---------------------------------------------------------------------------------------------

fn build_ttf(font: &Font) -> Result<Vec<u8>, String> {
    // Glyph 0 is .notdef (empty); then every glyph with a character, sorted by character.
    let mut by_code: BTreeMap<u16, &Glyph> = BTreeMap::new();
    for g in &font.glyphs {
        if g.code != 0 {
            by_code.entry(g.code).or_insert(g);
        }
    }
    if by_code.is_empty() {
        return Err("the font in this .gfx file has no characters".to_owned());
    }
    let mut order: Vec<&Glyph> = vec![];
    let notdef = Glyph {
        advance: i32::from(UNITS_PER_EM) / 2,
        ..Glyph::default()
    };
    order.push(&notdef);
    order.extend(by_code.values().copied());
    let num = order.len();
    if num > 0xFFFF {
        return Err("too many glyphs".to_owned());
    }
    let clamp16 = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;

    let mut glyf = Vec::new();
    let mut loca: Vec<u32> = Vec::with_capacity(num + 1);
    let (mut gx0, mut gy0, mut gx1, mut gy1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    let mut max_points = 0usize;
    let mut max_contours = 0usize;
    let mut bounds = Vec::with_capacity(num);
    for g in &order {
        loca.push(glyf.len() as u32);
        let pts: Vec<&Point> = g.contours.iter().flatten().collect();
        if pts.is_empty() {
            bounds.push((0, 0));
            continue;
        }
        let x0 = pts.iter().map(|p| p.x).min().unwrap_or(0);
        let x1 = pts.iter().map(|p| p.x).max().unwrap_or(0);
        let y0 = pts.iter().map(|p| p.y).min().unwrap_or(0);
        let y1 = pts.iter().map(|p| p.y).max().unwrap_or(0);
        bounds.push((x0, x1));
        gx0 = gx0.min(x0);
        gy0 = gy0.min(y0);
        gx1 = gx1.max(x1);
        gy1 = gy1.max(y1);
        max_points = max_points.max(pts.len());
        max_contours = max_contours.max(g.contours.len());
        if g.contours.len() > i16::MAX as usize || pts.len() > 0xFFFF {
            return Err("a glyph is too complex".to_owned());
        }
        put_i16(&mut glyf, g.contours.len() as i16);
        for v in [x0, y0, x1, y1] {
            put_i16(&mut glyf, clamp16(v));
        }
        let mut end = 0usize;
        for c in &g.contours {
            end += c.len();
            put_u16(&mut glyf, (end - 1) as u16);
        }
        put_u16(&mut glyf, 0); // no instructions
        for p in &pts {
            glyf.push(u8::from(p.on));
        }
        let mut last = 0i32;
        for p in &pts {
            put_i16(&mut glyf, clamp16(p.x - last));
            last = p.x;
        }
        let mut last = 0i32;
        for p in &pts {
            put_i16(&mut glyf, clamp16(p.y - last));
            last = p.y;
        }
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
    }
    loca.push(glyf.len() as u32);
    if gx0 > gx1 {
        (gx0, gy0, gx1, gy1) = (0, 0, 0, 0);
    }

    let mut loca_t = Vec::with_capacity(loca.len() * 4);
    for o in &loca {
        put_u32(&mut loca_t, *o);
    }

    let max_adv = order.iter().map(|g| g.advance).max().unwrap_or(0).max(0);
    let mut hmtx = Vec::with_capacity(num * 4);
    let mut min_lsb = i32::MAX;
    let mut min_rsb = i32::MAX;
    let mut max_extent = i32::MIN;
    for (g, (x0, x1)) in order.iter().zip(&bounds) {
        let adv = g.advance.clamp(0, 0xFFFF) as u16;
        put_u16(&mut hmtx, adv);
        put_i16(&mut hmtx, clamp16(*x0));
        min_lsb = min_lsb.min(*x0);
        min_rsb = min_rsb.min(i32::from(adv) - x1);
        max_extent = max_extent.max(*x1);
    }

    let ascent = clamp16(font.ascent);
    let descent = clamp16(-font.descent);
    let line_gap = clamp16(font.leading.max(0));

    let mut head = Vec::new();
    put_u32(&mut head, 0x0001_0000);
    put_u32(&mut head, 0x0001_0000); // fontRevision
    put_u32(&mut head, 0); // checkSumAdjustment, set below
    put_u32(&mut head, 0x5F0F_3CF5);
    put_u16(&mut head, 0b0000_0000_0000_1011); // baseline y=0, lsb x=0, integer ppem
    put_u16(&mut head, UNITS_PER_EM);
    // created, modified: 2026-01-01 in seconds since 1904.
    for _ in 0..2 {
        head.extend_from_slice(&3_849_984_000u64.to_be_bytes());
    }
    for v in [gx0, gy0, gx1, gy1] {
        put_i16(&mut head, clamp16(v));
    }
    put_u16(
        &mut head,
        u16::from(font.bold) | (u16::from(font.italic) << 1),
    );
    put_u16(&mut head, 8); // lowestRecPPEM
    put_i16(&mut head, 2); // fontDirectionHint
    put_i16(&mut head, 1); // long loca
    put_i16(&mut head, 0);

    let mut hhea = Vec::new();
    put_u32(&mut hhea, 0x0001_0000);
    put_i16(&mut hhea, ascent);
    put_i16(&mut hhea, descent);
    put_i16(&mut hhea, line_gap);
    put_u16(&mut hhea, max_adv.clamp(0, 0xFFFF) as u16);
    put_i16(
        &mut hhea,
        clamp16(if min_lsb == i32::MAX { 0 } else { min_lsb }),
    );
    put_i16(
        &mut hhea,
        clamp16(if min_rsb == i32::MAX { 0 } else { min_rsb }),
    );
    put_i16(
        &mut hhea,
        clamp16(if max_extent == i32::MIN {
            0
        } else {
            max_extent
        }),
    );
    put_i16(&mut hhea, 1); // caretSlopeRise
    put_i16(&mut hhea, 0);
    put_i16(&mut hhea, 0);
    hhea.extend_from_slice(&[0; 8]);
    put_i16(&mut hhea, 0);
    put_u16(&mut hhea, num as u16);

    let mut maxp = Vec::new();
    put_u32(&mut maxp, 0x0001_0000);
    put_u16(&mut maxp, num as u16);
    put_u16(&mut maxp, max_points.min(0xFFFF) as u16);
    put_u16(&mut maxp, max_contours.min(0xFFFF) as u16);
    put_u16(&mut maxp, 0); // composite points
    put_u16(&mut maxp, 0); // composite contours
    put_u16(&mut maxp, 1); // maxZones
    // twilight points, storage, function defs, instruction defs, stack, instruction size
    for _ in 0..6 {
        put_u16(&mut maxp, 0);
    }
    put_u16(&mut maxp, 0); // maxComponentElements
    put_u16(&mut maxp, 0); // maxComponentDepth

    // cmap: format 4, one segment per run of consecutive characters with consecutive glyphs.
    let codes: Vec<u16> = by_code.keys().copied().collect();
    // (first character, last character, glyph of the first character)
    let mut fixed: Vec<(u16, u16, u16)> = Vec::new();
    for (i, &c) in codes.iter().enumerate() {
        let gid = (i + 1) as u16;
        match fixed.last_mut() {
            Some((start, end, g0)) if *end + 1 == c && *g0 + (c - *start) == gid => *end = c,
            _ => fixed.push((c, c, gid)),
        }
    }
    let mut segs = fixed;
    if segs.last().is_none_or(|s| s.1 != 0xFFFF) {
        segs.push((0xFFFF, 0xFFFF, 0));
    }
    let seg_x2 = (segs.len() * 2) as u16;
    let mut search = 2u16;
    let mut sel = 0u16;
    while search * 2 <= seg_x2 {
        search *= 2;
        sel += 1;
    }
    let mut sub = Vec::new();
    put_u16(&mut sub, 4);
    put_u16(&mut sub, 0); // length, set below
    put_u16(&mut sub, 0);
    put_u16(&mut sub, seg_x2);
    put_u16(&mut sub, search);
    put_u16(&mut sub, sel);
    put_u16(&mut sub, seg_x2 - search);
    for s in &segs {
        put_u16(&mut sub, s.1);
    }
    put_u16(&mut sub, 0);
    for s in &segs {
        put_u16(&mut sub, s.0);
    }
    for s in &segs {
        // idDelta: glyph = character + delta (mod 65536); the closing 0xFFFF segment maps to 0.
        let delta = if s.0 == 0xFFFF && s.2 == 0 {
            1u16
        } else {
            s.2.wrapping_sub(s.0)
        };
        put_u16(&mut sub, delta);
    }
    for _ in &segs {
        put_u16(&mut sub, 0);
    }
    let sub_len = sub.len() as u16;
    sub[2..4].copy_from_slice(&sub_len.to_be_bytes());
    let mut cmap = Vec::new();
    put_u16(&mut cmap, 0);
    put_u16(&mut cmap, 2);
    put_u16(&mut cmap, 0); // Unicode
    put_u16(&mut cmap, 3);
    put_u32(&mut cmap, 20);
    put_u16(&mut cmap, 3); // Windows
    put_u16(&mut cmap, 1); // Unicode BMP
    put_u32(&mut cmap, 20);
    cmap.extend_from_slice(&sub);

    let family = if font.name.is_empty() {
        "GfxFont".to_owned()
    } else {
        font.name.clone()
    };
    let style = match (font.bold, font.italic) {
        (true, true) => "Bold Italic",
        (true, false) => "Bold",
        (false, true) => "Italic",
        _ => "Regular",
    };
    let full = format!("{family} {style}");
    let ps: String = family
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(60)
        .collect();
    let names: [(u16, &str); 5] = [
        (1, &family),
        (2, style),
        (3, &full),
        (4, &full),
        (6, if ps.is_empty() { "GfxFont" } else { &ps }),
    ];
    let mut strings = Vec::new();
    let mut records = Vec::new();
    for (id, text) in names {
        let enc: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        put_u16(&mut records, 3);
        put_u16(&mut records, 1);
        put_u16(&mut records, 0x0409);
        put_u16(&mut records, id);
        put_u16(&mut records, enc.len().min(0xFFFF) as u16);
        put_u16(&mut records, strings.len().min(0xFFFF) as u16);
        strings.extend_from_slice(&enc);
    }
    let mut name = Vec::new();
    put_u16(&mut name, 0);
    put_u16(&mut name, names.len() as u16);
    put_u16(&mut name, (6 + records.len()) as u16);
    name.extend_from_slice(&records);
    name.extend_from_slice(&strings);

    let mut post = Vec::new();
    put_u32(&mut post, 0x0003_0000);
    put_u32(&mut post, 0);
    put_i16(&mut post, descent / 2);
    put_i16(&mut post, (UNITS_PER_EM / 20) as i16);
    post.extend_from_slice(&[0; 20]);

    let avg = if num > 1 {
        order[1..].iter().map(|g| i64::from(g.advance)).sum::<i64>() / (num as i64 - 1)
    } else {
        0
    };
    let mut os2 = Vec::new();
    put_u16(&mut os2, 4);
    put_i16(&mut os2, clamp16(avg as i32));
    put_u16(&mut os2, if font.bold { 700 } else { 400 });
    put_u16(&mut os2, 5); // medium width
    put_u16(&mut os2, 0); // fsType: installable
    for v in [650, 600, 0, 75, 650, 600, 0, 350, 50, 260] {
        put_i16(&mut os2, (i32::from(UNITS_PER_EM) * v / 1000) as i16);
    }
    put_i16(&mut os2, 0); // sFamilyClass
    os2.extend_from_slice(&[0; 10]); // panose
    os2.extend_from_slice(&[0; 16]); // unicode ranges
    os2.extend_from_slice(b"AMGF");
    let fs_sel = if font.bold || font.italic {
        u16::from(font.italic) | (u16::from(font.bold) << 5)
    } else {
        0x40
    };
    put_u16(&mut os2, fs_sel);
    put_u16(&mut os2, codes.first().copied().unwrap_or(0));
    put_u16(&mut os2, codes.last().copied().unwrap_or(0));
    put_i16(&mut os2, ascent);
    put_i16(&mut os2, descent);
    put_i16(&mut os2, line_gap);
    put_u16(&mut os2, ascent.max(0) as u16);
    put_u16(&mut os2, (-descent).max(0) as u16);
    os2.extend_from_slice(&[0; 8]); // code page ranges
    put_i16(&mut os2, (i32::from(UNITS_PER_EM) / 2) as i16); // xHeight
    put_i16(&mut os2, (i32::from(UNITS_PER_EM) * 7 / 10) as i16); // capHeight
    put_u16(&mut os2, 0);
    put_u16(&mut os2, 32);
    put_u16(&mut os2, 1);

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca_t),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
    ];
    // Legacy kern table (format 0) from the font's pairs, by glyph id.
    let gid: BTreeMap<u16, u16> = codes
        .iter()
        .enumerate()
        .map(|(i, &c)| (c, (i + 1) as u16))
        .collect();
    let mut pairs: Vec<(u16, u16, i16)> = font
        .kerning
        .iter()
        .filter_map(|&(a, b, v)| Some((*gid.get(&a)?, *gid.get(&b)?, clamp16(v))))
        .filter(|p| p.2 != 0)
        .collect();
    pairs.sort_by_key(|p| (p.0, p.1));
    pairs.dedup_by_key(|p| (p.0, p.1));
    pairs.truncate(10_000);
    if !pairs.is_empty() {
        let n = pairs.len() as u16;
        let mut search = 1u16;
        let mut sel = 0u16;
        while search * 2 <= n {
            search *= 2;
            sel += 1;
        }
        let mut kern = Vec::new();
        put_u16(&mut kern, 0);
        put_u16(&mut kern, 1);
        put_u16(&mut kern, 0);
        put_u16(&mut kern, (14 + pairs.len() * 6) as u16);
        put_u16(&mut kern, 0x0001); // horizontal, format 0
        put_u16(&mut kern, n);
        put_u16(&mut kern, search * 6);
        put_u16(&mut kern, sel);
        put_u16(&mut kern, (n - search) * 6);
        for (a, b, v) in pairs {
            put_u16(&mut kern, a);
            put_u16(&mut kern, b);
            put_i16(&mut kern, v);
        }
        tables.push((*b"kern", kern));
        tables.sort_by_key(|t| t.0);
    }
    Ok(assemble(tables))
}

fn assemble(tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    let n = tables.len() as u16;
    let mut search = 1u16;
    let mut sel = 0u16;
    while search * 2 <= n {
        search *= 2;
        sel += 1;
    }
    let mut out = Vec::new();
    put_u32(&mut out, 0x0001_0000);
    put_u16(&mut out, n);
    put_u16(&mut out, search * 16);
    put_u16(&mut out, sel);
    put_u16(&mut out, n * 16 - search * 16);
    let mut offset = 12 + 16 * tables.len();
    let mut head_at = None;
    let mut dir = Vec::new();
    let mut body = Vec::new();
    for (tag, data) in &tables {
        dir.extend_from_slice(tag);
        put_u32(&mut dir, checksum(data));
        put_u32(&mut dir, offset as u32);
        put_u32(&mut dir, data.len() as u32);
        if tag == b"head" {
            head_at = Some(offset);
        }
        body.extend_from_slice(data);
        offset += data.len();
        while body.len() % 4 != 0 {
            body.push(0);
            offset += 1;
        }
    }
    out.extend_from_slice(&dir);
    out.extend_from_slice(&body);
    if let Some(at) = head_at {
        let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[at + 8..at + 12].copy_from_slice(&adj.to_be_bytes());
    }
    out
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, c| {
        let mut b = [0u8; 4];
        b[..c.len()].copy_from_slice(c);
        sum.wrapping_add(u32::from_be_bytes(b))
    })
}

fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn put_i16(v: &mut Vec<u8>, x: i16) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}

/// Little-endian bytes and big-endian bit fields, as SWF stores them.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit: 0,
        }
    }
    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.pos += 1;
        }
    }
    fn ub(&mut self, n: u32) -> Result<u64, String> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.data.get(self.pos).ok_or("end of data")?;
            v = (v << 1) | u64::from((byte >> (7 - self.bit)) & 1);
            self.bit += 1;
            if self.bit == 8 {
                self.bit = 0;
                self.pos += 1;
            }
        }
        Ok(v)
    }
    fn sb(&mut self, n: u32) -> Result<i64, String> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.ub(n)? as i64;
        Ok(if v & (1 << (n - 1)) != 0 {
            v - (1 << n)
        } else {
            v
        })
    }
    fn skip_bits(&mut self, n: u32) -> Result<(), String> {
        self.ub(n).map(|_| ())
    }
    fn skip_bytes(&mut self, n: usize) -> Result<(), String> {
        self.bytes(n).map(|_| ())
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.align();
        let b = self
            .data
            .get(self.pos..self.pos.checked_add(n).ok_or("end of data")?)
            .ok_or("end of data")?;
        self.pos += n;
        Ok(b)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let b = self.bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

// ---------------------------------------------------------------------------------------------
// Registry: fonts this client registered, by name and by id.
// ---------------------------------------------------------------------------------------------

struct Registered {
    name: String,
    ttf: Option<&'static [u8]>,
}

fn registry() -> &'static Mutex<Vec<Registered>> {
    static R: OnceLock<Mutex<Vec<Registered>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}

fn slot(r: &mut Vec<Registered>, name: &str) -> Option<usize> {
    if let Some(i) = r.iter().position(|f| f.name.eq_ignore_ascii_case(name)) {
        return Some(i);
    }
    if r.len() >= MAX_FONTS {
        return None;
    }
    r.push(Registered {
        name: name.to_owned(),
        ttf: None,
    });
    Some(r.len() - 1)
}

/// `RegisterFontId(name)`: the id of font `name`, the same for every call and resource. The
/// font may be loaded later by [`register_font`]; until then text in it uses the default font.
/// `None` when [`MAX_FONTS`] names are taken.
pub fn font_id(name: &str) -> Option<i32> {
    let mut r = registry().lock().unwrap_or_else(|e| e.into_inner());
    slot(&mut r, name).map(|i| FIRST_CUSTOM_FONT_ID + i as i32)
}

/// Gives font `ttf` the names in `names` (its own name, the file it came from): every id
/// [`font_id`] hands out for one of them draws with it. A name that already has a font keeps
/// it. Returns how many names got this font.
pub fn register_font(names: &[&str], ttf: Vec<u8>) -> usize {
    let mut r = registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut bytes: Option<&'static [u8]> = None;
    let mut given = 0;
    for name in names.iter().filter(|n| !n.is_empty()) {
        let Some(i) = slot(&mut r, name) else { break };
        if r[i].ttf.is_none() {
            let b = *bytes.get_or_insert_with(|| Box::leak(ttf.clone().into_boxed_slice()));
            r[i].ttf = Some(b);
            given += 1;
        }
    }
    given
}

/// TrueType bytes of font `id`, or `None` (a built-in font id, or a font not loaded).
pub fn font_bytes(id: i32) -> Option<&'static [u8]> {
    let i = usize::try_from(id.checked_sub(FIRST_CUSTOM_FONT_ID)?).ok()?;
    let r = registry().lock().unwrap_or_else(|e| e.into_inner());
    r.get(i).and_then(|f| f.ttf)
}

/// A small `.gfx` font made in code (glyphs `A`, `O` and space), for tests here and in the
/// client.
#[doc(hidden)]
pub mod test_support {

    /// Writes bit fields MSB first, as SWF does.
    #[derive(Default)]
    struct BitWriter {
        out: Vec<u8>,
        bit: u32,
    }
    impl BitWriter {
        fn ub(&mut self, n: u32, v: u64) {
            for i in (0..n).rev() {
                if self.bit == 0 {
                    self.out.push(0);
                }
                let b = ((v >> i) & 1) as u8;
                *self.out.last_mut().unwrap() |= b << (7 - self.bit);
                self.bit = (self.bit + 1) % 8;
            }
        }
        fn sb(&mut self, n: u32, v: i64) {
            self.ub(n, (v as u64) & ((1u64 << n) - 1));
        }
        fn align(&mut self) {
            self.bit = 0;
        }
    }

    /// A square with a square hole, both drawn counter-clockwise (y down), as SWF allows.
    fn square_glyph() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ub(4, 1); // fill bits
        w.ub(4, 0); // line bits
        let contour = |w: &mut BitWriter, x: i64, y: i64, s: i64| {
            w.ub(1, 0);
            w.ub(5, 0b00101); // FillStyle1 + MoveTo
            w.ub(5, 16);
            w.sb(16, x);
            w.sb(16, y);
            w.ub(1, 1); // fill style 1 = 1
            for (dx, dy) in [(s, 0), (0, s), (-s, 0), (0, -s)] {
                w.ub(1, 1); // edge
                w.ub(1, 1); // straight
                w.ub(4, 14); // 16 bits
                w.ub(1, 1); // general
                w.sb(16, dx);
                w.sb(16, dy);
            }
        };
        contour(&mut w, 0, -10_000, 10_000);
        contour(&mut w, 2_500, -7_500, 5_000);
        w.ub(1, 0);
        w.ub(5, 0);
        w.align();
        w.out
    }

    /// A round-ish glyph from four quadratic curves.
    fn curve_glyph() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ub(4, 1);
        w.ub(4, 0);
        w.ub(1, 0);
        w.ub(5, 0b00101);
        w.ub(5, 16);
        w.sb(16, 5_000);
        w.sb(16, -10_000);
        w.ub(1, 1);
        for (cx, cy, ax, ay) in [
            (5_000, 0, 0, 5_000),
            (0, 5_000, -5_000, 0),
            (-5_000, 0, 0, -5_000),
            (0, -5_000, 5_000, 0),
        ] {
            w.ub(1, 1);
            w.ub(1, 0); // curved
            w.ub(4, 14);
            for v in [cx, cy, ax, ay] {
                w.sb(16, v);
            }
        }
        w.ub(1, 0);
        w.ub(5, 0);
        w.align();
        w.out
    }

    fn define_font3(glyphs: &[(u16, Vec<u8>, i16)], kerning: &[(u16, u16, i16)]) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(&1u16.to_le_bytes()); // font id
        t.push(0x80 | 0x08 | 0x04); // layout, wide offsets, wide codes
        t.push(1);
        let name = b"Test Sans";
        t.push(name.len() as u8);
        t.extend_from_slice(name);
        t.extend_from_slice(&(glyphs.len() as u16).to_le_bytes());
        let table_len = 4 * (glyphs.len() + 1);
        let mut off = table_len;
        let mut shapes = Vec::new();
        for (_, s, _) in glyphs {
            t.extend_from_slice(&(off as u32).to_le_bytes());
            off += s.len();
            shapes.extend_from_slice(s);
        }
        t.extend_from_slice(&(off as u32).to_le_bytes());
        t.extend_from_slice(&shapes);
        for (c, _, _) in glyphs {
            t.extend_from_slice(&c.to_le_bytes());
        }
        t.extend_from_slice(&16_000u16.to_le_bytes());
        t.extend_from_slice(&4_000u16.to_le_bytes());
        t.extend_from_slice(&0i16.to_le_bytes());
        for (_, _, adv) in glyphs {
            t.extend_from_slice(&adv.to_le_bytes());
        }
        // One empty RECT (nbits 0) per glyph.
        t.extend(std::iter::repeat_n(0, glyphs.len()));
        t.extend_from_slice(&(kerning.len() as u16).to_le_bytes());
        for (a, b, v) in kerning {
            t.extend_from_slice(&a.to_le_bytes());
            t.extend_from_slice(&b.to_le_bytes());
            t.extend_from_slice(&v.to_le_bytes());
        }
        t
    }

    pub fn movie(tags: &[(u16, Vec<u8>)], compressed: bool) -> Vec<u8> {
        let mut body = vec![0x00]; // empty RECT (nbits 0)
        body.extend_from_slice(&[0, 30, 1, 0]);
        for (code, data) in tags {
            body.extend_from_slice(&((code << 6) | 0x3f).to_le_bytes());
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(data);
        }
        body.extend_from_slice(&0u16.to_le_bytes());
        let mut out = Vec::new();
        out.extend_from_slice(if compressed { b"CFX" } else { b"GFX" });
        out.push(8);
        out.extend_from_slice(&((body.len() + 8) as u32).to_le_bytes());
        if compressed {
            use std::io::Write;
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            z.write_all(&body).unwrap();
            out.extend_from_slice(&z.finish().unwrap());
        } else {
            out.extend_from_slice(&body);
        }
        out
    }

    pub fn sample(compressed: bool) -> Vec<u8> {
        let font = define_font3(
            &[
                (u16::from(b'A'), square_glyph(), 12_000),
                (u16::from(b'O'), curve_glyph(), 11_000),
                (u16::from(b' '), vec![0x10, 0x00], 5_000),
            ],
            &[(u16::from(b'A'), u16::from(b'O'), -800)],
        );
        movie(&[(75, font)], compressed)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn reads_define_font3_from_gfx_and_cfx() {
        for compressed in [false, true] {
            let f = gfx_to_ttf(&sample(compressed)).expect("font");
            assert_eq!(f.name, "Test Sans");
            assert_eq!(f.glyphs, 3);
            assert_eq!(&f.ttf[..4], &[0, 1, 0, 0]);
        }
    }

    /// Reads a glyph back from the TrueType bytes: (contours as point lists, advance).
    fn ttf_tables(ttf: &[u8]) -> BTreeMap<String, &[u8]> {
        let n = usize::from(u16::from_be_bytes([ttf[4], ttf[5]]));
        (0..n)
            .map(|i| {
                let d = &ttf[12 + i * 16..28 + i * 16];
                let tag = String::from_utf8_lossy(&d[..4]).into_owned();
                let off = u32::from_be_bytes(d[8..12].try_into().unwrap()) as usize;
                let len = u32::from_be_bytes(d[12..16].try_into().unwrap()) as usize;
                (tag, &ttf[off..off + len])
            })
            .collect()
    }

    #[test]
    fn writes_a_well_formed_truetype_font() {
        let f = gfx_to_ttf(&sample(false)).unwrap();
        let t = ttf_tables(&f.ttf);
        for tag in [
            "OS/2", "cmap", "glyf", "head", "hhea", "hmtx", "kern", "loca", "maxp", "name", "post",
        ] {
            assert!(t.contains_key(tag), "missing {tag}");
        }
        // Whole-file checksum is the magic number.
        assert_eq!(checksum(&f.ttf), 0xB1B0_AFBA);
        // 4 glyphs: .notdef, space, A, O (sorted by character).
        let maxp = t["maxp"];
        assert_eq!(u16::from_be_bytes([maxp[4], maxp[5]]), 4);
        // Advances scaled 20480 -> 2048 per em: A = 1200, O = 1100, space = 500.
        let hmtx = t["hmtx"];
        let adv = |g: usize| u16::from_be_bytes([hmtx[g * 4], hmtx[g * 4 + 1]]);
        assert_eq!((adv(1), adv(2), adv(3)), (500, 1200, 1100));
        // Glyph A: 2 contours; the outer one clockwise, the hole counter-clockwise (y up).
        let loca = t["loca"];
        let at = |g: usize| u32::from_be_bytes(loca[g * 4..g * 4 + 4].try_into().unwrap()) as usize;
        let glyf = t["glyf"];
        let a = &glyf[at(2)..at(3)];
        assert_eq!(i16::from_be_bytes([a[0], a[1]]), 2);
        let ends = [
            u16::from_be_bytes([a[10], a[11]]) as usize,
            u16::from_be_bytes([a[12], a[13]]) as usize,
        ];
        assert_eq!(ends, [3, 7]);
        let npts = 8;
        let flags = &a[16..16 + npts];
        assert!(flags.iter().all(|f| f & 1 == 1));
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        let mut p = 16 + npts;
        let mut acc = 0i32;
        for _ in 0..npts {
            acc += i32::from(i16::from_be_bytes([a[p], a[p + 1]]));
            xs.push(acc);
            p += 2;
        }
        acc = 0;
        for _ in 0..npts {
            acc += i32::from(i16::from_be_bytes([a[p], a[p + 1]]));
            ys.push(acc);
            p += 2;
        }
        let pts: Vec<Point> = xs
            .iter()
            .zip(&ys)
            .map(|(&x, &y)| Point { x, y, on: true })
            .collect();
        assert!(
            signed_area2(&pts[..4]) < 0,
            "outer contour must be clockwise"
        );
        assert!(
            signed_area2(&pts[4..]) > 0,
            "hole must be counter-clockwise"
        );
        // Outer square spans 0..1000 x 0..1000 (y flipped up).
        assert_eq!(xs[..4].iter().min(), Some(&0));
        assert_eq!(xs[..4].iter().max(), Some(&1000));
        assert_eq!(ys[..4].iter().max(), Some(&1000));
        // Glyph O keeps its off-curve control points.
        let o = &glyf[at(3)..at(4)];
        let o_pts = usize::from(u16::from_be_bytes([o[10], o[11]])) + 1;
        let o_flags = &o[14..14 + o_pts];
        assert_eq!(o_flags.iter().filter(|f| *f & 1 == 0).count(), 4);
    }

    #[test]
    fn cmap_maps_characters_to_glyphs() {
        let f = gfx_to_ttf(&sample(false)).unwrap();
        let t = ttf_tables(&f.ttf);
        let cmap = t["cmap"];
        let sub = &cmap[20..];
        let seg_x2 = usize::from(u16::from_be_bytes([sub[6], sub[7]]));
        let segs = seg_x2 / 2;
        let rd = |o: usize| u16::from_be_bytes([sub[o], sub[o + 1]]);
        let ends: Vec<u16> = (0..segs).map(|i| rd(14 + i * 2)).collect();
        let starts: Vec<u16> = (0..segs).map(|i| rd(16 + seg_x2 + i * 2)).collect();
        let deltas: Vec<u16> = (0..segs).map(|i| rd(16 + 2 * seg_x2 + i * 2)).collect();
        let lookup = |c: u16| -> u16 {
            for i in 0..segs {
                if c >= starts[i] && c <= ends[i] {
                    return c.wrapping_add(deltas[i]);
                }
            }
            0
        };
        assert_eq!(lookup(u16::from(b' ')), 1);
        assert_eq!(lookup(u16::from(b'A')), 2);
        assert_eq!(lookup(u16::from(b'O')), 3);
        assert_eq!(lookup(u16::from(b'B')), 0);
        assert_eq!(*ends.last().unwrap(), 0xFFFF);
    }

    #[test]
    fn damaged_or_foreign_files_are_refused_without_panicking() {
        assert!(gfx_to_ttf(b"").is_err());
        assert!(gfx_to_ttf(b"PNG\x08\0\0\0\0rest").is_err());
        let good = sample(false);
        for cut in (8..good.len()).step_by(7) {
            let _ = gfx_to_ttf(&good[..cut]);
        }
        let mut flipped = good.clone();
        for i in (20..flipped.len()).step_by(13) {
            flipped[i] ^= 0x5A;
            let _ = gfx_to_ttf(&flipped);
        }
        let empty = movie(&[], false);
        assert!(gfx_to_ttf(&empty).unwrap_err().contains("no font"));
        let compact = movie(&[(1005, vec![1, 2, 3])], false);
        assert!(gfx_to_ttf(&compact).unwrap_err().contains("compacted"));
    }

    #[test]
    fn registry_hands_out_stable_ids() {
        // The id comes first (RegisterFontId before the file loaded), the font later.
        let id = font_id("Gfx Test Font").unwrap();
        assert!(id >= FIRST_CUSTOM_FONT_ID);
        assert_eq!(font_bytes(id), None);
        assert_eq!(
            register_font(&["gfx test font", "gfxtestfile"], vec![1, 2, 3]),
            2
        );
        assert_eq!(font_id("GFX TEST FONT"), Some(id));
        assert_eq!(font_bytes(id), Some(&[1u8, 2, 3][..]));
        let by_file = font_id("gfxtestfile").unwrap();
        assert_ne!(by_file, id);
        assert_eq!(font_bytes(by_file), Some(&[1u8, 2, 3][..]));
        // A second file under a taken name keeps the first font.
        assert_eq!(register_font(&["Gfx Test Font"], vec![9]), 0);
        assert_eq!(font_bytes(id), Some(&[1u8, 2, 3][..]));
        assert_eq!(font_bytes(4), None);
    }

    /// The real FiveM sample in `GFX_SAMPLE` (a `.gfx` font file) when set.
    #[test]
    fn real_gfx_sample_when_given() {
        let Ok(path) = std::env::var("GFX_SAMPLE") else {
            return;
        };
        let f = gfx_to_ttf(&std::fs::read(path).unwrap()).expect("sample converts");
        assert!(f.glyphs > 50, "{} glyphs", f.glyphs);
        if let Ok(out) = std::env::var("GFX_SAMPLE_OUT") {
            std::fs::write(out, &f.ttf).unwrap();
        }
    }
}

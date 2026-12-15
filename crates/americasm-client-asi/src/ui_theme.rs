//! Per-server UI theme. Server owners set replicated ConVars (`setr ui_brand "#C0392B"` in
//! `server.cfg` or the server console) and every player's native overlay and web UIs follow
//! live. Anything missing or malformed keeps the AmericasM default.
//!
//! - `ui_brand`  accent colour `#RRGGBB` (buttons, highlights, talking dot)
//! - `ui_radius` corner radius in px at 1080p, `0..=24` (default 14)
//! - `ui_font`   web UI font family, letters/digits/spaces/`-` only (the overlay keeps Red Hat Display)
//! - `ui_hide`   comma-separated HUD widgets hidden for everyone, e.g. `core:netgraph,core:voice`

#[cfg(not(test))]
use std::sync::RwLock;

use americasm_proto::state_bag::{BagTarget, BagValue, StateBagStore};

/// Corner radius the default look is drawn with.
pub const DEFAULT_RADIUS_PX: u8 = 14;
/// The default accent (`--brand` in the web UIs).
pub const DEFAULT_BRAND: [u8; 3] = [0x5B, 0x8E, 0x1C];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiTheme {
    pub brand: Option<[u8; 3]>,
    pub radius_px: Option<u8>,
    pub font: Option<String>,
    pub hidden: Vec<String>,
}

#[cfg(not(test))]
static CURRENT: RwLock<UiTheme> = RwLock::new(UiTheme {
    brand: None,
    radius_px: None,
    font: None,
    hidden: Vec::new(),
});

// Tests get one theme per thread, so a test that sets a theme never recolours another's frame.
#[cfg(test)]
thread_local! {
    static CURRENT: std::cell::RefCell<UiTheme> = std::cell::RefCell::new(UiTheme::default());
}

#[cfg(not(test))]
fn with_theme<R>(f: impl FnOnce(&UiTheme) -> R) -> R {
    match CURRENT.read() {
        Ok(t) => f(&t),
        Err(_) => f(&UiTheme::default()),
    }
}

#[cfg(test)]
fn with_theme<R>(f: impl FnOnce(&UiTheme) -> R) -> R {
    CURRENT.with(|t| f(&t.borrow()))
}

impl UiTheme {
    /// Reads the `ui_*` ConVars a server replicated into GlobalState.
    pub fn from_state_bags(bags: &StateBagStore) -> Self {
        let get = |name: &str| match bags.get(BagTarget::Global, &format!("__convar:{name}")) {
            Some(BagValue::Str(s)) => Some(s.as_str()),
            _ => None,
        };
        Self::parse(get("ui_brand"), get("ui_radius"), get("ui_font"), get("ui_hide"))
    }

    pub fn parse(
        brand: Option<&str>,
        radius: Option<&str>,
        font: Option<&str>,
        hide: Option<&str>,
    ) -> Self {
        let brand = brand.and_then(parse_hex_rgb);
        let radius_px = radius
            .and_then(|r| r.trim().parse::<u8>().ok())
            .filter(|r| *r <= 24);
        let font = font
            .map(str::trim)
            .filter(|f| {
                !f.is_empty()
                    && f.len() <= 48
                    && f.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-')
            })
            .map(str::to_owned);
        let hidden = hide
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|w| {
                !w.is_empty()
                    && w.len() <= 64
                    && w.chars().all(|c| c.is_ascii_alphanumeric() || ":_-.".contains(c))
            })
            .take(64)
            .map(str::to_owned)
            .collect();
        Self { brand, radius_px, font, hidden }
    }

    /// The `ui:theme` message every web UI frame receives. Values are validated above, so they
    /// are safe to embed as-is.
    pub fn to_nui_json(&self) -> String {
        let brand = self.brand.unwrap_or(DEFAULT_BRAND);
        let hidden = self
            .hidden
            .iter()
            .map(|w| format!("\"{w}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            r##"{{"type":"ui:theme","brand":"#{:02X}{:02X}{:02X}","radius":{},"font":"{}","hide":[{}]}}"##,
            brand[0],
            brand[1],
            brand[2],
            self.radius_px.unwrap_or(DEFAULT_RADIUS_PX),
            self.font.as_deref().unwrap_or(""),
            hidden
        )
    }
}

/// Makes `theme` the one the overlay draws with.
pub fn set_current(theme: UiTheme) {
    #[cfg(not(test))]
    if let Ok(mut cur) = CURRENT.write() {
        *cur = theme;
    }
    #[cfg(test)]
    CURRENT.with(|t| *t.borrow_mut() = theme);
}

pub fn current() -> UiTheme {
    with_theme(UiTheme::clone)
}

/// `true` when the server hid HUD widget `id` for everyone.
pub fn is_hidden(id: &str) -> bool {
    with_theme(|t| t.hidden.iter().any(|w| w == id))
}

/// A corner radius from the default look, scaled to the server's `ui_radius`.
pub fn radius(r: i32) -> i32 {
    match with_theme(|t| t.radius_px) {
        Some(px) => (r * i32::from(px) + i32::from(DEFAULT_RADIUS_PX) / 2) / i32::from(DEFAULT_RADIUS_PX),
        None => r,
    }
}

/// The overlay's brand greens, recoloured to the server's accent. Each green keeps its own
/// lightness relative to the default accent, so hover, pressed and tinted shades stay apart.
/// Any other colour passes through untouched.
// Matches the palette's exact green values; a new green shade must be added here.
pub fn recolor(c: [u8; 4]) -> [u8; 4] {
    const GREENS: [[u8; 3]; 10] = [
        [0x6F, 0xA6, 0x2A],
        [0x7F, 0xB8, 0x36],
        [0x43, 0x6C, 0x12],
        [0x38, 0x5A, 0x0F],
        [0x5B, 0x8E, 0x1C],
        [0x68, 0xA8, 0x29],
        [0xA9, 0xD1, 0x6B],
        [0x1E, 0x2A, 0x16],
        [0x25, 0x34, 0x19],
        [0x4C, 0x7A, 0x17],
    ];
    let rgb = [c[0], c[1], c[2]];
    if !GREENS.contains(&rgb) {
        return c;
    }
    let Some(brand) = with_theme(|t| t.brand) else {
        return c;
    };
    let (_, s0, l0) = to_hsl(rgb);
    let (_, bs0, bl0) = to_hsl(DEFAULT_BRAND);
    let (bh, bs, bl) = to_hsl(brand);
    let s = (s0 * bs / bs0.max(0.01)).clamp(0.0, 1.0);
    let l = (l0 * bl / bl0.max(0.01)).clamp(0.0, 1.0);
    let [r, g, b] = from_hsl(bh, s, l);
    [r, g, b, c[3]]
}

fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().strip_prefix('#')?;
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

fn to_hsl(c: [u8; 3]) -> (f32, f32, f32) {
    let [r, g, b] = c.map(|v| f32::from(v) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d < f32::EPSILON {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if (max - r).abs() < f32::EPSILON {
        ((g - b) / d).rem_euclid(6.0)
    } else if (max - g).abs() < f32::EPSILON {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

fn from_hsl(h: f32, s: f32, l: f32) -> [u8; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [r, g, b].map(|v| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_values_and_drops_bad_ones() {
        let t = UiTheme::parse(
            Some("#c0392b"),
            Some("8"),
            Some("Segoe UI"),
            Some("core:netgraph, core:voice ,bad\"id"),
        );
        assert_eq!(t.brand, Some([0xC0, 0x39, 0x2B]));
        assert_eq!(t.radius_px, Some(8));
        assert_eq!(t.font.as_deref(), Some("Segoe UI"));
        assert_eq!(t.hidden, ["core:netgraph", "core:voice"]);

        let bad = UiTheme::parse(Some("red"), Some("99"), Some("x;}body{"), None);
        assert_eq!(bad, UiTheme::default());
        assert_eq!(
            bad.to_nui_json(),
            r##"{"type":"ui:theme","brand":"#5B8E1C","radius":14,"font":"","hide":[]}"##
        );
    }

    #[test]
    fn recolor_and_radius_follow_the_current_theme() {
        set_current(UiTheme::default());
        assert_eq!(recolor([0x6F, 0xA6, 0x2A, 0xFF]), [0x6F, 0xA6, 0x2A, 0xFF]);
        assert_eq!(radius(10), 10);

        set_current(UiTheme::parse(Some("#C0392B"), Some("7"), None, Some("core:voice")));
        let red = recolor([0x5B, 0x8E, 0x1C, 0x80]);
        assert!(red[0] > red[1] && red[0] > red[2], "accent turns red: {red:?}");
        assert_eq!(red[3], 0x80, "alpha is kept");
        assert_eq!(recolor([0x12, 0x16, 0x1C, 0xFF]), [0x12, 0x16, 0x1C, 0xFF]);
        assert_eq!(radius(14), 7);
        assert!(is_hidden("core:voice") && !is_hidden("core:chat"));
        set_current(UiTheme::default());
    }
}

//! FiveM custom fonts on the client: `RegisterFontFile(file)` reads `<file>.gfx` from the
//! resource (usually `stream/`) and `RegisterFontId(name)` gives the id `SetTextFont` takes.
//! The `.gfx` becomes a TrueType font ([`americasm_scripting::gfx_font`]) the overlay draws
//! text with; a font that can't be read leaves the text in the default font, with one warning.

use std::sync::Arc;

use americasm_resources::ResourceBundle;
use americasm_scripting::gfx_font;
use mlua::Lua;

/// Path of `<file>.gfx` among the resource's files (any folder, `stream/` first), matched
/// without regard to case.
fn find_gfx(res: &ResourceBundle, file: &str) -> Option<String> {
    let want = format!("{}.gfx", file.trim().to_ascii_lowercase());
    let mut hits: Vec<&String> = res
        .files
        .keys()
        .filter(|p| {
            p.rsplit('/')
                .next()
                .is_some_and(|base| base.eq_ignore_ascii_case(&want))
        })
        .collect();
    hits.sort_by_key(|p| (!p.to_ascii_lowercase().starts_with("stream/"), p.len()));
    hits.first().map(|p| (*p).clone())
}

/// Loads `<file>.gfx` of `res` and registers its font under its own name and the file name.
/// Returns the font's own name.
pub(crate) fn load_font_file(res: &ResourceBundle, file: &str) -> Result<String, String> {
    let path = find_gfx(res, file).ok_or_else(|| {
        format!("no file '{file}.gfx' in this resource (put it in stream/)")
    })?;
    if res
        .files
        .get(&path)
        .is_some_and(|f| f.size_bytes > gfx_font::MAX_GFX_BYTES as u64)
    {
        return Err(format!("'{path}' is larger than 16 MiB"));
    }
    let bytes = res.read_verified_file(&path).map_err(|e| e.to_string())?;
    let font = gfx_font::gfx_to_ttf(&bytes).map_err(|e| format!("'{path}': {e}"))?;
    gfx_font::register_font(&[&font.name, file.trim()], font.ttf);
    Ok(font.name)
}

pub(crate) fn install(lua: &Lua, res: &ResourceBundle) -> mlua::Result<()> {
    let globals = lua.globals();
    let bundle = Arc::new(res.clone());
    let name = res.name().to_owned();
    globals.set(
        "RegisterFontFile",
        lua.create_function(move |lua, file: Option<String>| {
            let Some(file) = file.filter(|f| !f.trim().is_empty()) else {
                return Ok(());
            };
            if let Err(e) = load_font_file(&bundle, &file) {
                // Text in this font still shows, in the default font.
                if let Ok(print) = lua.globals().get::<mlua::Function>("print") {
                    let _ = print.call::<()>(format!(
                        "^3[{name}] RegisterFontFile('{file}'): {e}; text uses the default font^7"
                    ));
                }
            }
            Ok(())
        })?,
    )?;
    globals.set(
        "RegisterFontId",
        lua.create_function(|_, name: Option<String>| {
            // Out of font slots: font 0 keeps the text visible.
            Ok(name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .and_then(gfx_font::font_id)
                .unwrap_or(0))
        })?,
    )?;
    Ok(())
}

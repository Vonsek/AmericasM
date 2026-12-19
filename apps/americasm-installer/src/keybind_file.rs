//! The launcher's Controls page: edits the client's `<data-mp>\keybinds.json` before the game
//! starts (the same file the in-game settings write, in the same one-line-per-bind layout the
//! client reads).
//!
//! The client merges the file over its built-in actions: an action missing from the file keeps its
//! default key, and a saved key that collides with an unsaved default is dropped. So only binds
//! that differ from their default are written, a new key is refused when another action already
//! uses it, and binds a resource registered (anything not `core`) are kept as they are.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// File name inside `<data-mp>\`.
pub const FILE_NAME: &str = "keybinds.json";
const MAX_BYTES: u64 = 256 * 1024;

/// The built-in client actions, in the order the Controls page lists them:
/// `(action id, description, default key)`. Mirrors the client's `KeybindRegistry::new`.
pub const BUILT_IN: [(&str, &str, &str); 13] = [
    ("console", "Developer console", "F8"),
    ("voice_ptt", "Push to talk (proximity voice)", "N"),
    ("scoreboard", "Player scoreboard (hold)", "Z"),
    ("chat", "Open chat", "T"),
    ("photo_mode", "Photo mode", "F6"),
    ("drop", "Drop held weapon", "G"),
    ("indicator_left", "Left turn indicator", "NUM4"),
    ("indicator_right", "Right turn indicator", "NUM6"),
    ("hazard_lights", "Hazard lights", "NUM5"),
    ("command_palette", "Command palette", "F3"),
    ("notification_inbox", "Notification inbox", "F1"),
    ("hud_editor", "HUD layout editor", "F12"),
    ("streamer_mode", "Streamer mode", "PGDN"),
];

/// Keys the host keeps for itself.
const RESERVED: [&str; 10] = [
    "ESC",
    "ESCAPE",
    "ALT+F4",
    "ALT+ENTER",
    "SHIFT+ESC",
    "RETURN",
    "ENTER",
    "BACKSPACE",
    "LWIN",
    "RWIN",
];

/// The named (not letter or digit) keys a bind can use.
pub const NAMED_KEYS: [&str; 40] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "TAB", "SPACE",
    "CAPSLOCK", "TILDE", "INSERT", "DELETE", "HOME", "END", "PGUP", "PGDN", "LALT", "RALT",
    "LCTRL", "RCTRL", "LSHIFT", "RSHIFT", "NUM0", "NUM1", "NUM2", "NUM3", "NUM4", "NUM5", "NUM6",
    "NUM7", "NUM8", "NUM9", "MOUSE4", "MOUSE5",
];

/// Why a key could not be set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BindError {
    Reserved(String),
    Unsupported(String),
    /// Another action uses the key: its description.
    InUse(String),
    UnknownAction,
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reserved(k) => write!(f, "{k} is kept by the game."),
            Self::Unsupported(k) => write!(f, "{k} can't be used for a key bind."),
            Self::InUse(d) => write!(f, "Already used by \"{d}\"."),
            Self::UnknownAction => write!(f, "That action is not in the list."),
        }
    }
}

/// One row of the Controls page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bind {
    pub action: String,
    pub description: String,
    pub key: String,
    pub default_key: String,
    /// `core` for the game's own actions, else the resource that registered it.
    pub resource: String,
}

impl Bind {
    pub fn is_default(&self) -> bool {
        self.key == self.default_key
    }
}

/// The canonical name of a key, or why it can't be bound.
pub fn canonical_key(raw: &str) -> Result<String, BindError> {
    let key = raw.trim().to_ascii_uppercase();
    if RESERVED.contains(&key.as_str()) {
        return Err(BindError::Reserved(key));
    }
    let b = key.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit()) {
        return Ok(key);
    }
    let alias = match key.as_str() {
        "GRAVE" | "`" => "TILDE",
        "CAPS" => "CAPSLOCK",
        "INS" => "INSERT",
        "DEL" => "DELETE",
        "PAGEUP" => "PGUP",
        "PAGEDOWN" => "PGDN",
        "XBUTTON1" => "MOUSE4",
        "XBUTTON2" => "MOUSE5",
        other => other,
    };
    if NAMED_KEYS.contains(&alias) {
        Ok(alias.to_owned())
    } else {
        Err(BindError::Unsupported(key))
    }
}

/// The name of a Win32 virtual key a bind can use (the launcher turns a key press into this).
pub fn key_for_vk(vk: u32) -> Option<String> {
    if let Ok(b) = u8::try_from(vk)
        && (b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Some(char::from(b).to_string());
    }
    let name = match vk {
        0x70..=0x7B => return Some(format!("F{}", vk - 0x6F)),
        0x60..=0x69 => return Some(format!("NUM{}", vk - 0x60)),
        0x09 => "TAB",
        0x20 => "SPACE",
        0x14 => "CAPSLOCK",
        0xC0 => "TILDE",
        0x2D => "INSERT",
        0x2E => "DELETE",
        0x24 => "HOME",
        0x23 => "END",
        0x21 => "PGUP",
        0x22 => "PGDN",
        0xA4 => "LALT",
        0xA5 => "RALT",
        0xA2 => "LCTRL",
        0xA3 => "RCTRL",
        0xA0 => "LSHIFT",
        0xA1 => "RSHIFT",
        0x05 => "MOUSE4",
        0x06 => "MOUSE5",
        _ => return None,
    };
    Some(name.to_owned())
}

/// The keybinds file, ready to edit.
#[derive(Clone, Debug)]
pub struct Keybinds {
    path: PathBuf,
    binds: Vec<Bind>,
}

impl Keybinds {
    /// The built-in defaults with no backing file path (never touches disk).
    pub fn defaults() -> Self {
        Self {
            binds: parse(""),
            path: PathBuf::new(),
        }
    }

    /// The built-in actions with whatever `<data_mp>\keybinds.json` changed, plus the binds
    /// resources registered. A missing or damaged file is the defaults.
    pub fn load(data_mp: &Path) -> Self {
        let path = data_mp.join(FILE_NAME);
        let text = fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file() && m.len() <= MAX_BYTES)
            .and_then(|_| fs::read_to_string(&path).ok())
            .unwrap_or_default();
        Self {
            binds: parse(&text),
            path,
        }
    }

    pub fn binds(&self) -> &[Bind] {
        &self.binds
    }

    /// Whether any bind differs from its default.
    pub fn any_changed(&self) -> bool {
        self.binds.iter().any(|b| !b.is_default())
    }

    /// Binds `key` to `action`, unless another action already uses it.
    pub fn set(&mut self, action: &str, key: &str) -> Result<(), BindError> {
        let key = canonical_key(key)?;
        if let Some(other) = self
            .binds
            .iter()
            .find(|b| b.action != action && b.key == key)
        {
            return Err(BindError::InUse(other.description.clone()));
        }
        let b = self
            .binds
            .iter_mut()
            .find(|b| b.action == action)
            .ok_or(BindError::UnknownAction)?;
        b.key = key;
        Ok(())
    }

    /// Puts `action` back on its default key. Another action may sit on that key now (the player
    /// swapped them); then both go back, so no two actions share a key.
    pub fn reset(&mut self, action: &str) {
        let Some(default) = self
            .binds
            .iter()
            .find(|b| b.action == action)
            .map(|b| b.default_key.clone())
        else {
            return;
        };
        for b in &mut self.binds {
            if b.action != action && b.key == default {
                b.key = b.default_key.clone();
            }
        }
        if let Some(b) = self.binds.iter_mut().find(|b| b.action == action) {
            b.key = default;
        }
    }

    pub fn reset_all(&mut self) {
        for b in &mut self.binds {
            b.key = b.default_key.clone();
        }
    }

    /// The file's text: only binds off their default, plus every resource bind, one per line.
    pub fn to_text(&self) -> String {
        let kept: Vec<&Bind> = self
            .binds
            .iter()
            .filter(|b| b.resource != "core" || !b.is_default())
            .collect();
        let mut out = String::from("{\n  \"version\": 1,\n  \"binds\": {\n");
        for (i, b) in kept.iter().enumerate() {
            let comma = if i + 1 < kept.len() { "," } else { "" };
            out.push_str(&format!(
                "    {}: {{\"key\": {}, \"default\": {}, \"resource\": {}, \"description\": {}}}{comma}\n",
                json(&b.action),
                json(&b.key),
                json(&b.default_key),
                json(&b.resource),
                json(&b.description),
            ));
        }
        out.push_str("  }\n}\n");
        out
    }

    /// Writes the file in one step. Does nothing when there is nothing to keep and no file.
    pub fn save(&self) -> io::Result<()> {
        if self.path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "keybinds path is unset",
            ));
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, self.to_text())?;
        if self.path.exists() {
            let _ = fs::remove_file(&self.path);
        }
        fs::rename(&tmp, &self.path)
    }
}

fn json(s: &str) -> String {
    Value::String(s.to_owned()).to_string()
}

const MAX_KEYBIND_ENTRIES: usize = 256;

fn normalize_action(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    (!norm.is_empty()
        && norm.len() <= 48
        && norm
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b':')))
    .then_some(norm)
}

fn sanitize_label(raw: &str, max_len: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn parse(text: &str) -> Vec<Bind> {
    let mut binds: Vec<Bind> = BUILT_IN
        .iter()
        .map(|(a, d, k)| Bind {
            action: (*a).to_owned(),
            description: (*d).to_owned(),
            key: (*k).to_owned(),
            default_key: (*k).to_owned(),
            resource: "core".to_owned(),
        })
        .collect();
    let saved: BTreeMap<String, Value> = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("binds").and_then(Value::as_object).cloned())
        .map(|m| m.into_iter().collect())
        .unwrap_or_default();
    let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut parsed: BTreeMap<String, Bind> = BTreeMap::new();
    for (raw_action, v) in saved {
        let Some(action) = normalize_action(&raw_action) else {
            continue;
        };
        let Some(key) = field(&v, "key").and_then(|k| canonical_key(&k).ok()) else {
            continue;
        };
        if parsed.values().any(|b| b.action != action && b.key == key) {
            continue;
        }
        let description = field(&v, "description")
            .map(|d| sanitize_label(&d, 96))
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| action.clone());
        let default_key = field(&v, "default")
            .and_then(|d| canonical_key(&d).ok())
            .unwrap_or_else(|| key.clone());
        let resource = field(&v, "resource")
            .map(|r| sanitize_label(&r, 48))
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "user".to_owned());
        parsed.insert(
            action.clone(),
            Bind {
                action,
                description,
                key,
                default_key,
                resource,
            },
        );
    }
    // Preserve atomic key swaps (e.g. chat <-> scoreboard) while cascading collisions against
    // unsaved built-in defaults, matching the client's KeybindRegistry::apply_persisted_json.
    loop {
        let fixed_keys: Vec<String> = binds
            .iter()
            .filter(|b| !parsed.contains_key(&b.action))
            .map(|b| b.key.clone())
            .collect();
        let before = parsed.len();
        parsed.retain(|_, incoming| !fixed_keys.contains(&incoming.key));
        if parsed.len() == before {
            break;
        }
    }
    for (action, incoming) in parsed {
        if let Some(b) = binds.iter_mut().find(|b| b.action == action) {
            b.key = incoming.key;
        } else if binds.len() < MAX_KEYBIND_ENTRIES {
            binds.push(incoming);
        }
    }
    binds
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "americasm_keybind_file_{name}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_missing_file_is_the_defaults_and_writes_nothing_to_keep() {
        let kb = Keybinds::load(&temp("missing"));
        assert_eq!(kb.binds().len(), BUILT_IN.len());
        assert!(!kb.any_changed());
        assert!(!kb.to_text().contains("\"key\""));
    }

    #[test]
    fn set_refuses_taken_reserved_and_unknown_keys() {
        let mut kb = Keybinds::load(&temp("set"));
        assert_eq!(
            kb.set("chat", "z"),
            Err(BindError::InUse("Player scoreboard (hold)".into()))
        );
        assert_eq!(
            kb.set("chat", "esc"),
            Err(BindError::Reserved("ESC".into()))
        );
        assert_eq!(
            kb.set("chat", "pause"),
            Err(BindError::Unsupported("PAUSE".into()))
        );
        assert_eq!(kb.set("nope", "Y"), Err(BindError::UnknownAction));
        assert_eq!(kb.set("chat", "y"), Ok(()));
        assert!(kb.any_changed());
        // Its old key is free now.
        assert_eq!(kb.set("voice_ptt", "t"), Ok(()));
    }

    #[test]
    fn only_changed_core_binds_are_saved_and_the_client_layout_is_kept() {
        let dir = temp("save");
        let mut kb = Keybinds::load(&dir);
        kb.set("chat", "Y").unwrap();
        kb.save().unwrap();
        let text = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        // One bind per line, the way the client reads them.
        let lines: Vec<_> = text.lines().filter(|l| l.contains("\"key\"")).collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"chat\"") && lines[0].contains("\"key\": \"Y\""));
        let again = Keybinds::load(&dir);
        assert_eq!(
            again
                .binds()
                .iter()
                .find(|b| b.action == "chat")
                .unwrap()
                .key,
            "Y"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resource_binds_survive_a_round_trip() {
        let dir = temp("resource");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(FILE_NAME),
            "{\n  \"version\": 1,\n  \"binds\": {\n    \"hands_up\": {\"key\": \"X\", \"default\": \"X\", \"resource\": \"rp\", \"description\": \"Hands up\"}\n  }\n}\n",
        )
        .unwrap();
        let mut kb = Keybinds::load(&dir);
        assert_eq!(kb.binds().len(), BUILT_IN.len() + 1);
        kb.set("chat", "Y").unwrap();
        kb.save().unwrap();
        let again = Keybinds::load(&dir);
        let hands = again
            .binds()
            .iter()
            .find(|b| b.action == "hands_up")
            .unwrap();
        assert_eq!((hands.key.as_str(), hands.resource.as_str()), ("X", "rp"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_swaps_back_without_leaving_two_actions_on_one_key() {
        let mut kb = Keybinds::load(&temp("reset"));
        kb.set("chat", "Y").unwrap();
        kb.set("scoreboard", "T").unwrap(); // chat's old key
        kb.reset("chat"); // chat wants T back; scoreboard sits there
        let key = |kb: &Keybinds, a: &str| {
            kb.binds()
                .iter()
                .find(|b| b.action == a)
                .unwrap()
                .key
                .clone()
        };
        assert_eq!(key(&kb, "chat"), "T");
        assert_eq!(key(&kb, "scoreboard"), "Z");
        kb.set("chat", "Y").unwrap();
        kb.reset_all();
        assert!(!kb.any_changed());
    }

    #[test]
    fn a_saved_key_that_collides_is_dropped_like_the_client_does() {
        let dir = temp("collide");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(FILE_NAME),
            "{\n  \"binds\": {\n    \"chat\": {\"key\": \"Z\"}\n  }\n}\n",
        )
        .unwrap();
        let kb = Keybinds::load(&dir);
        assert_eq!(
            kb.binds().iter().find(|b| b.action == "chat").unwrap().key,
            "T"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtual_keys_get_bindable_names() {
        assert_eq!(key_for_vk(0x41).as_deref(), Some("A"));
        assert_eq!(key_for_vk(0x35).as_deref(), Some("5"));
        assert_eq!(key_for_vk(0x77).as_deref(), Some("F8"));
        assert_eq!(key_for_vk(0x64).as_deref(), Some("NUM4"));
        assert_eq!(key_for_vk(0x22).as_deref(), Some("PGDN"));
        assert_eq!(key_for_vk(0x1B), None);
        for vk in 0..0x100 {
            if let Some(name) = key_for_vk(vk) {
                assert_eq!(
                    canonical_key(&name).as_deref(),
                    Ok(name.as_str()),
                    "vk {vk:#x}"
                );
            }
        }
    }

    #[test]
    fn swapped_keybinds_survive_save_and_reload() {
        let dir = temp("swap");
        let mut kb = Keybinds::load(&dir);
        kb.set("chat", "Y").unwrap();
        kb.set("scoreboard", "T").unwrap();
        kb.set("chat", "Z").unwrap();
        kb.save().unwrap();

        let reloaded = Keybinds::load(&dir);
        let key = |action: &str| {
            reloaded
                .binds()
                .iter()
                .find(|b| b.action == action)
                .unwrap()
                .key
                .clone()
        };
        assert_eq!(key("chat"), "Z");
        assert_eq!(key("scoreboard"), "T");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_json_and_invalid_actions_recover_cleanly() {
        let dir = temp("corrupt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE_NAME), "{not valid json").unwrap();
        let kb = Keybinds::load(&dir);
        assert_eq!(kb.binds().len(), BUILT_IN.len());
        assert!(!kb.any_changed());

        fs::write(
            dir.join(FILE_NAME),
            "{\n  \"binds\": {\n    \"bad action!\": {\"key\": \"Y\"},\n    \"chat\": {\"key\": \"ESC\"}\n  }\n}\n",
        )
        .unwrap();
        let kb2 = Keybinds::load(&dir);
        assert_eq!(kb2.binds().len(), BUILT_IN.len());
        assert_eq!(
            kb2.binds().iter().find(|b| b.action == "chat").unwrap().key,
            "T"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn defaults_does_not_read_disk_and_refuses_save() {
        let kb = Keybinds::defaults();
        assert_eq!(kb.binds().len(), BUILT_IN.len());
        assert!(!kb.any_changed());
        assert!(kb.save().is_err(), "Keybinds::defaults() must refuse save()");
    }
}

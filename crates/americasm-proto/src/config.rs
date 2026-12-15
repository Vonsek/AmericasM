//! `multiplayer.ini` configuration load/save matching LARP's INI conventions.

use std::fs;
use std::io;
use std::path::Path;

use crate::types::SpDisableSwitches;

/// Default public AmericasM masterlist / server directory base URL for the startup browser.
pub const DEFAULT_PUBLIC_MASTERLIST_URL: &str = "https://americasm.tech";

/// Client multiplayer settings persisted to `multiplayer.ini`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MpConfig {
    /// Target `host:port` UDP server address (default `"127.0.0.1:30120"`).
    pub server: String,
    /// Display name sent in `Hello` handshake (default `"Player"`).
    pub nickname: String,
    /// Preferred NPC ped `u64` model hash (`0` = keep current ped).
    pub ped_model: u64,
    /// Legacy master story-disable toggle kept in sync with `switches.disable_story_missions`.
    pub disable_story: bool,
    /// Automatically connect to `server` on game boot.
    pub auto_connect: bool,
    /// Granular singleplayer-system disable switches (ambient NPCs, traffic & police ON by default).
    pub switches: SpDisableSwitches,
}

impl Default for MpConfig {
    fn default() -> Self {
        Self {
            server: "127.0.0.1:30120".to_owned(),
            nickname: "Player".to_owned(),
            ped_model: 0,
            disable_story: true,
            auto_connect: false,
            switches: SpDisableSwitches::default(),
        }
    }
}

impl SpDisableSwitches {
    /// Parses `SpDisableSwitches` from `multiplayer.ini` text, preserving backward
    /// compatibility with legacy `disable_story = true|false` files.
    pub fn parse_ini(text: &str) -> Self {
        MpConfig::parse(text).switches
    }

    /// Formats all 27 switches under an `[sp_switches]` INI section.
    pub fn to_ini_section(&self) -> String {
        format!(
            "[sp_switches]\n\
             disable_story_missions = {}\n\
             disable_cutscenes = {}\n\
             disable_intro_prologue = {}\n\
             disable_sp_autosave = {}\n\
             disable_character_switch = {}\n\
             disable_story_phone_sms = {}\n\
             disable_mission_markers_blips = {}\n\
             disable_sp_random_events = {}\n\
             disable_sp_criminal_profile = {}\n\
             disable_sp_story_hud = {}\n\
             disable_pause_on_menu_or_focus = {}\n\
             disable_slowmo_special_ability = {}\n\
             disable_wanted = {}\n\
             disable_sp_economy = {}\n\
             disable_sp_shops_garages = {}\n\
             disable_sp_stats = {}\n\
             server_controls_respawn = {}\n\
             disable_achievements = {}\n\
             block_platform_online = {}\n\
             server_controls_time_weather = {}\n\
             server_controls_population = {}\n\
             disable_highlight_mode = {}\n\
             disable_alarm_highlight = {}\n\
             disable_focus_mode = {}\n\
             disable_native_weapon_wheel = {}\n\
             disable_native_radio_panel = {}\n\
             disable_native_phone = {}\n\
             disable_open_interiors = {}\n",
            self.disable_story_missions,
            self.disable_cutscenes,
            self.disable_intro_prologue,
            self.disable_sp_autosave,
            self.disable_character_switch,
            self.disable_story_phone_sms,
            self.disable_mission_markers_blips,
            self.disable_sp_random_events,
            self.disable_sp_criminal_profile,
            self.disable_sp_story_hud,
            self.disable_pause_on_menu_or_focus,
            self.disable_slowmo_special_ability,
            self.disable_wanted,
            self.disable_sp_economy,
            self.disable_sp_shops_garages,
            self.disable_sp_stats,
            self.server_controls_respawn,
            self.disable_achievements,
            self.block_platform_online,
            self.server_controls_time_weather,
            self.server_controls_population,
            self.disable_highlight_mode,
            self.disable_alarm_highlight,
            self.disable_focus_mode,
            self.disable_native_weapon_wheel,
            self.disable_native_radio_panel,
            self.disable_native_phone,
            self.disable_open_interiors,
        )
    }
}

impl MpConfig {
    /// Parses `multiplayer.ini` text, falling back to defaults for missing or invalid keys.
    ///
    /// Backward-compatible with legacy 5-key `multiplayer.ini` files: a legacy
    /// `disable_story = false` clears the story sub-switches unless those individual keys
    /// are explicitly specified in the file.
    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut legacy_disable_story: Option<bool> = None;

        // Track explicit story sub-switch overrides so legacy `disable_story` never clobbers them.
        let mut exp_missions = false;
        let mut exp_cutscenes = false;
        let mut exp_intro = false;
        let mut exp_char_switch = false;
        let mut exp_phone_sms = false;
        let mut exp_markers_blips = false;
        let mut exp_random_events = false;
        let mut exp_criminal_profile = false;
        let mut exp_story_hud = false;

        for raw_line in text.trim_start_matches('\u{FEFF}').lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with([';', '#', '[']) {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let val = strip_inline_comment(val).trim();
            let val = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(val);

            match key.as_str() {
                "server" if !val.is_empty() => cfg.server = val.to_owned(),
                "nickname" | "name" if !val.is_empty() => cfg.nickname = val.to_owned(),
                "ped_model" => {
                    if let Some(parsed) = parse_u64_hex_or_dec(val) {
                        cfg.ped_model = parsed;
                    }
                }
                "disable_story" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.disable_story = b;
                        legacy_disable_story = Some(b);
                    }
                }
                "auto_connect" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.auto_connect = b;
                    }
                }
                "disable_story_missions" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_story_missions = b;
                        exp_missions = true;
                    }
                }
                "disable_cutscenes" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_cutscenes = b;
                        exp_cutscenes = true;
                    }
                }
                "disable_intro_prologue" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_intro_prologue = b;
                        exp_intro = true;
                    }
                }
                "disable_sp_autosave" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_autosave = b;
                    }
                }
                "disable_character_switch" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_character_switch = b;
                        exp_char_switch = true;
                    }
                }
                "disable_story_phone_sms" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_story_phone_sms = b;
                        exp_phone_sms = true;
                    }
                }
                "disable_mission_markers_blips" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_mission_markers_blips = b;
                        exp_markers_blips = true;
                    }
                }
                "disable_sp_random_events" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_random_events = b;
                        exp_random_events = true;
                    }
                }
                "disable_sp_criminal_profile" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_criminal_profile = b;
                        exp_criminal_profile = true;
                    }
                }
                "disable_sp_story_hud" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_story_hud = b;
                        exp_story_hud = true;
                    }
                }
                "disable_pause_on_menu_or_focus" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_pause_on_menu_or_focus = b;
                    }
                }
                "disable_highlight_mode"
                | "disable_alarm_highlight"
                | "disable_focus_mode"
                | "disable_native_weapon_wheel"
                | "disable_native_radio_panel"
                | "disable_native_phone"
                | "disable_open_interiors" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.set(&key, b);
                    }
                }
                "disable_slowmo_special_ability" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_slowmo_special_ability = b;
                    }
                }
                "disable_wanted" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_wanted = b;
                    }
                }
                "disable_sp_economy" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_economy = b;
                    }
                }
                "disable_sp_shops_garages" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_shops_garages = b;
                    }
                }
                "disable_sp_stats" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_sp_stats = b;
                    }
                }
                "server_controls_respawn" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.server_controls_respawn = b;
                    }
                }
                "disable_achievements" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.disable_achievements = b;
                    }
                }
                "block_platform_online" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.block_platform_online = b;
                    }
                }
                "server_controls_time_weather" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.server_controls_time_weather = b;
                    }
                }
                "server_controls_population" => {
                    if let Some(b) = parse_bool(val) {
                        cfg.switches.server_controls_population = b;
                    }
                }
                _ => {}
            }
        }

        if let Some(b) = legacy_disable_story {
            if !exp_missions {
                cfg.switches.disable_story_missions = b;
            }
            if !exp_cutscenes {
                cfg.switches.disable_cutscenes = b;
            }
            if !exp_intro {
                cfg.switches.disable_intro_prologue = b;
            }
            if !exp_char_switch {
                cfg.switches.disable_character_switch = b;
            }
            if !exp_phone_sms {
                cfg.switches.disable_story_phone_sms = b;
            }
            if !exp_markers_blips {
                cfg.switches.disable_mission_markers_blips = b;
            }
            if !exp_random_events {
                cfg.switches.disable_sp_random_events = b;
            }
            if !exp_criminal_profile {
                cfg.switches.disable_sp_criminal_profile = b;
            }
            if !exp_story_hud {
                cfg.switches.disable_sp_story_hud = b;
            }
        } else if exp_missions {
            cfg.disable_story = cfg.switches.disable_story_missions;
        }

        cfg
    }

    /// Serializes this configuration (including all `[sp_switches]`) to a clean `multiplayer.ini` string.
    pub fn to_ini_string(&self) -> String {
        let ped_model = if self.ped_model == 0 {
            "0".to_owned()
        } else {
            format!("0x{:016x}", self.ped_model)
        };
        format!(
            "# LARP Multiplayer Configuration\n\
             [multiplayer]\n\
             server = {}\n\
             nickname = {}\n\
             ped_model = {}\n\
             disable_story = {}\n\
             auto_connect = {}\n\
             \n\
             {}",
            self.server,
            self.nickname,
            ped_model,
            self.disable_story,
            self.auto_connect,
            self.switches.to_ini_section(),
        )
    }

    /// Loads `multiplayer.ini` from `path`.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Ok(Self::parse(&text))
    }

    /// Loads `multiplayer.ini` from `path`, returning defaults if the file is absent or unreadable.
    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    /// Saves `multiplayer.ini` to `path`, creating parent directories if needed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, self.to_ini_string())
    }
}

fn strip_inline_comment(s: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in s.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => return &s[..idx],
            _ => {}
        }
    }
    s
}

/// Parses a `u64` from either `0x...` hex or decimal string.
pub fn parse_u64_hex_or_dec(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex.trim(), 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

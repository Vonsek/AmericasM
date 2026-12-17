//! Server recipes: one choice in the web panel that turns `server.cfg` or `server.toml` into a
//! ready roleplay, freeroam or race server on the next start.
//!
//! A recipe rewrites only the keys it owns (startup resources, world rules, tags) and keeps
//! every other line. The previous file is saved next to it as `<name>.before-recipe` first.

use std::fs;
use std::path::Path;

use crate::config::{
    ALL_BUNDLED_RESOURCES, ServerConfig, WorldPreset, parse_config_text, patch_config_text,
    write_config_atomically,
};

/// Roleplay template shipped in `templates/asx-rp-starter`.
const ASX_RP_TEMPLATE: &str = include_str!("../../../templates/asx-rp-starter/server.toml");

/// Race gamemode written into `resources/example-race` when the folder is missing.
const RACE_FILES: &[(&str, &str)] = &[
    (
        "resource.toml",
        include_str!("../../../examples/example-race/resource.toml"),
    ),
    (
        "README.md",
        include_str!("../../../examples/example-race/README.md"),
    ),
    (
        "shared/track.lua",
        include_str!("../../../examples/example-race/shared/track.lua"),
    ),
    (
        "server/main.lua",
        include_str!("../../../examples/example-race/server/main.lua"),
    ),
    (
        "client/main.lua",
        include_str!("../../../examples/example-race/client/main.lua"),
    ),
];

const RACE_RESOURCE: &str = "example-race";

/// Base resources for the race recipe, in startup order.
const RACE_BASE: &[&str] = &[
    "americasm-lib",
    "americasm-permissions",
    "americasm-core-ui",
    "americasm-loadingscreen",
    "americasm-spawnmanager",
    "americasm-chat",
    "americasm-admin",
    "americasm-admin-menu",
    "americasm-vehicles",
    "americasm-voice-ui",
    "americasm-resmon",
    "americasm-queue",
    "americasm-death-respawn",
    "americasm-weaponwheel",
    "americasm-gamemodes",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recipe {
    Roleplay,
    Freeroam,
    Race,
}

impl std::str::FromStr for Recipe {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rp" | "roleplay" => Ok(Self::Roleplay),
            "freeroam" => Ok(Self::Freeroam),
            "race" => Ok(Self::Race),
            _ => Err(()),
        }
    }
}

impl Recipe {
    pub fn id(self) -> &'static str {
        match self {
            Self::Roleplay => "rp",
            Self::Freeroam => "freeroam",
            Self::Race => "race",
        }
    }

    /// Startup resources in load order.
    pub fn resources(self) -> Vec<String> {
        match self {
            Self::Roleplay => ServerConfig::parse_toml(ASX_RP_TEMPLATE).enabled_resources,
            Self::Freeroam => WorldPreset::Freeroam
                .starter_resources()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            Self::Race => RACE_BASE
                .iter()
                .copied()
                .chain([RACE_RESOURCE])
                .map(str::to_owned)
                .collect(),
        }
    }

    /// `(section, keys, value)` updates besides the resource list.
    fn settings(self) -> Vec<(&'static str, &'static [&'static str], String)> {
        let (economy, police, tags) = match self {
            Self::Roleplay => (false, false, r#"["rp", "roleplay", "asx"]"#),
            Self::Freeroam => (false, true, r#"["freeroam", "cross-play"]"#),
            Self::Race => (false, false, r#"["race", "cross-play"]"#),
        };
        vec![
            ("world", &["preset", "world_preset"], "\"freeroam\"".into()),
            ("world", &["enable_economy"], economy.to_string()),
            ("world", &["enable_police"], police.to_string()),
            ("world", &["enable_wanted_police"], police.to_string()),
            ("server", &["tags", "sv_tags"], tags.into()),
            ("resources", &["disabled_resources"], "[]".into()),
        ]
    }
}

fn json_err(status: u16, msg: &str) -> (u16, String) {
    (
        status,
        format!(
            r#"{{"ok":false,"error":"{}"}}"#,
            msg.replace('\\', "\\\\").replace('"', "\\\"")
        ),
    )
}

fn toml_list(items: &[String]) -> String {
    if items.is_empty() {
        return "[]".into();
    }
    let mut out = String::from("[\n");
    for item in items {
        out.push_str(&format!("    \"{item}\",\n"));
    }
    out.push(']');
    out
}

/// Writes the race gamemode into `resources_dir` unless a folder of that name exists.
fn write_race_resource(resources_dir: &Path) -> Result<bool, String> {
    let dir = resources_dir.join(RACE_RESOURCE);
    if fs::symlink_metadata(&dir).is_ok() {
        return Ok(false);
    }
    let staging = resources_dir.join(format!(".{RACE_RESOURCE}.recipe"));
    let _ = fs::remove_dir_all(&staging);
    for (rel, text) in RACE_FILES {
        let dest = staging.join(rel);
        let res = dest
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|_| fs::write(&dest, text));
        if let Err(e) = res {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!("could not write {RACE_RESOURCE}/{rel}: {e}"));
        }
    }
    fs::rename(&staging, &dir).map_err(|e| {
        let _ = fs::remove_dir_all(&staging);
        format!("could not add {RACE_RESOURCE}: {e}")
    })?;
    Ok(true)
}

/// Applies `recipe` to the `server.cfg` or `server.toml` at `path`. Running resources are
/// untouched; the new setup starts with the next server start.
pub fn apply_recipe(path: Option<&Path>, resources_dir: &Path, recipe: Recipe) -> (u16, String) {
    let is_cfg = path.is_some_and(crate::server_cfg::is_cfg_path);
    let Some(path) = path.filter(|p| {
        is_cfg
            || p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    }) else {
        return json_err(
            409,
            "Recipes need a server.cfg or server.toml. This server reads another config file.",
        );
    };
    let Ok(existing) = fs::read_to_string(path) else {
        return json_err(409, "Cannot read the existing config file");
    };
    if is_cfg && crate::server_cfg::cfg_resource_list_is_custom(&existing) {
        return json_err(
            409,
            "This server.cfg uses exec, stop or ensure [folder]. Edit it directly.",
        );
    }
    let resources = recipe.resources();
    if resources.is_empty() {
        return json_err(500, "This recipe has no resources");
    }
    if !resources_dir.is_dir() {
        return json_err(
            409,
            &format!(
                "The resources folder '{}' does not exist",
                resources_dir.display()
            ),
        );
    }
    let missing: Vec<&str> = resources
        .iter()
        .map(String::as_str)
        .filter(|name| *name != RACE_RESOURCE && !resources_dir.join(name).is_dir())
        .collect();
    if !missing.is_empty() {
        return json_err(
            409,
            &format!(
                "These resources are missing from the resources folder: {}",
                missing.join(", ")
            ),
        );
    }
    let before = parse_config_text(path, &existing);
    let mut updates = recipe.settings();
    updates.push(("resources", &["enabled_resources"], toml_list(&resources)));
    if recipe == Recipe::Roleplay {
        // EMS on duty needs asx-jobs to grant /revive. Keep whatever was already allowed.
        let mut mutate = before.allow_ace_mutate_resources.clone();
        for name in ["americasm-permissions", "asx-jobs"] {
            if !mutate.iter().any(|m| m == name) {
                mutate.push(name.to_owned());
            }
        }
        updates.push((
            "capabilities",
            &["allow_ace_mutate_resources"],
            toml_list(&mutate),
        ));
    }
    let next = patch_config_text(path, &existing, &updates);
    let check = parse_config_text(path, &next);
    let listed = if is_cfg {
        &check.ensured_resources
    } else {
        &check.enabled_resources
    };
    if *listed != resources || !check.disabled_resources.is_empty() {
        return json_err(
            409,
            "Could not verify the new config file. Nothing was changed.",
        );
    }
    let race_added = if recipe == Recipe::Race {
        match write_race_resource(resources_dir) {
            Ok(added) => added,
            Err(e) => return json_err(500, &e),
        }
    } else {
        false
    };
    let mut backup_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    backup_name.push(".before-recipe");
    let backup = path.with_file_name(backup_name);
    if crate::config::write_private_file(&backup, existing.as_bytes()).is_err() {
        return json_err(
            500,
            "Could not save a backup of the config file. Nothing was changed.",
        );
    }
    if write_config_atomically(path, &next).is_err() {
        return json_err(500, "Could not save the config file");
    }
    let unknown = resources
        .iter()
        .filter(|r| !ALL_BUNDLED_RESOURCES.contains(&r.as_str()))
        .count();
    (
        200,
        format!(
            r#"{{"ok":true,"restart_required":true,"recipe":"{}","resource_count":{},"extra_resources":{unknown},"race_added":{race_added},"backup":"{}"}}"#,
            recipe.id(),
            resources.len(),
            backup
                .file_name()
                .map(|n| n
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\""))
                .unwrap_or_default()
        ),
    )
}

/// Most bytes the panel's config editor saves.
pub const MAX_RAW_CONFIG_BYTES: usize = 256 * 1024;

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `GET /v1/config/raw`: the config file as it is on disk (the Advanced setup's editor).
pub fn raw_config_get(path: Option<&Path>) -> (u16, String) {
    let Some(path) = path else {
        return json_err(409, "This server was started without a config file.");
    };
    match fs::read_to_string(path) {
        Ok(text) => (
            200,
            format!(
                r#"{{"ok":true,"file":{},"text":{}}}"#,
                json_str(
                    &path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                json_str(&text)
            ),
        ),
        Err(e) => json_err(409, &format!("Cannot read the config file: {e}")),
    }
}

/// `POST /v1/config/raw` (body = the whole file): checks the text the way the server reads it
/// at start, then saves it. The old file is kept as `<name>.before-edit`. A mistake is refused
/// with its line and column and nothing is written.
pub fn raw_config_set(path: Option<&Path>, text: &str) -> (u16, String) {
    let Some(path) = path else {
        return json_err(409, "This server was started without a config file.");
    };
    if text.len() > MAX_RAW_CONFIG_BYTES {
        return json_err(413, "That config is too big to save from the panel.");
    }
    if text.trim().is_empty() {
        return json_err(400, "The config is empty. Nothing was saved.");
    }
    // Check a copy with the same extension, so it is read as server.cfg or server.toml.
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let check = path.with_file_name(format!(".panel-check-{}.{ext}", std::process::id()));
    if crate::config::write_private_file(&check, text.as_bytes()).is_err() {
        return json_err(
            500,
            "Could not check the config (the server folder isn't writable).",
        );
    }
    let checked = ServerConfig::load_checked(&check);
    // server.cfg skips a bad line with a warning instead of failing. From the panel a new
    // warning is refused too, so a typo is not saved and then quietly ignored at start.
    let new_warning = if crate::server_cfg::is_cfg_path(path) {
        cfg_warnings(&check).and_then(|fresh| {
            let old = cfg_warnings(path).unwrap_or_default();
            fresh
                .into_iter()
                .find(|w| !old.iter().any(|o| o.message == w.message))
        })
    } else {
        None
    };
    let _ = fs::remove_file(&check);
    let label = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(w) = new_warning {
        let what = w.message.trim_end_matches("; line ignored");
        let msg = format!("Not saved. {label} line {}: {what}. Fix: {}", w.line, w.fix);
        return (
            400,
            format!(
                r#"{{"ok":false,"code":"AM-104","line":{},"column":0,"error":{}}}"#,
                w.line,
                json_str(&msg)
            ),
        );
    }
    if let Err(err) = checked {
        let msg = err
            .to_string()
            .replace(&check.display().to_string(), &label);
        return (
            400,
            format!(
                r#"{{"ok":false,"code":"AM-104","line":{},"column":{},"error":{}}}"#,
                err.line,
                err.column,
                json_str(&msg)
            ),
        );
    }
    if let Ok(old) = fs::read(path) {
        let mut backup = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        backup.push(".before-edit");
        if crate::config::write_private_file(&path.with_file_name(backup), &old).is_err() {
            return json_err(
                500,
                "Could not save a backup of the config file. Nothing was changed.",
            );
        }
    }
    if write_config_atomically(path, text).is_err() {
        return json_err(500, "Could not save the config file");
    }
    (200, r#"{"ok":true,"restart_required":true}"#.to_owned())
}

fn cfg_warnings(path: &Path) -> Option<Vec<crate::server_cfg::CfgWarning>> {
    crate::server_cfg::load_cfg_file(path)
        .ok()
        .map(|load| load.warnings)
}

/// The start list as the config file says now (not as it was when the server started).
pub fn startup_list(path: Option<&Path>) -> Option<Vec<String>> {
    let path = path?;
    let text = fs::read_to_string(path).ok()?;
    let cfg = parse_config_text(path, &text);
    Some(if crate::server_cfg::is_cfg_path(path) {
        cfg.ensured_resources
    } else {
        cfg.enabled_resources
    })
}

/// The group a resource is shown in on the resources page.
pub fn resource_group(name: &str, from_fivem: bool) -> &'static str {
    const CORE: &[&str] = &[
        "americasm-lib",
        "americasm-permissions",
        "americasm-core-ui",
        "americasm-loadingscreen",
        "americasm-spawnmanager",
        "americasm-chat",
        "americasm-admin",
        "americasm-admin-menu",
        "americasm-queue",
        "americasm-resmon",
        "americasm-voice-ui",
        "americasm-mysql",
        "americasm-welcome",
    ];
    if from_fivem {
        "FiveM imports"
    } else if CORE.contains(&name) {
        "Core"
    } else if name.starts_with("asx-") {
        "Roleplay"
    } else if name.starts_with("example") || name.contains("-example") {
        "Examples"
    } else {
        "Gameplay"
    }
}

/// Switches one resource on or off in the startup list of the `server.cfg` or `server.toml` at
/// `path` (the resources page in the panel). Only that list changes; running resources are not
/// touched here. `deps_of` maps each known resource to the resources it needs, so switching off
/// one that others in the list need is refused unless `force` is set.
pub fn set_startup_enabled(
    path: Option<&Path>,
    name: &str,
    enabled: bool,
    force: bool,
    deps_of: &std::collections::BTreeMap<String, Vec<String>>,
) -> (u16, String) {
    let is_cfg = path.is_some_and(crate::server_cfg::is_cfg_path);
    let Some(path) = path.filter(|p| {
        is_cfg
            || p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    }) else {
        return json_err(
            409,
            "This server reads another config file. Edit its start list there.",
        );
    };
    if name.is_empty() {
        return json_err(400, "Name a resource");
    }
    let Ok(existing) = fs::read_to_string(path) else {
        return json_err(409, "Cannot read the existing config file");
    };
    if is_cfg && crate::server_cfg::cfg_resource_list_is_custom(&existing) {
        return json_err(
            409,
            "This server.cfg uses exec, stop or ensure [folder]. Edit its start list directly.",
        );
    }
    let before = parse_config_text(path, &existing);
    let mut list: Vec<String> = if is_cfg {
        before.ensured_resources.clone()
    } else {
        before.enabled_resources.clone()
    };
    let present = list.iter().any(|r| r == name);
    if enabled == present {
        return (
            200,
            format!(
                r#"{{"ok":true,"changed":false,"enabled":{enabled},"restart_required":false}}"#
            ),
        );
    }
    if enabled {
        list.push(name.to_owned());
    } else {
        let needed_by: Vec<&str> = list
            .iter()
            .filter(|r| r.as_str() != name)
            .filter(|r| deps_of.get(*r).is_some_and(|d| d.iter().any(|x| x == name)))
            .map(String::as_str)
            .collect();
        if !needed_by.is_empty() && !force {
            return (
                409,
                format!(
                    r#"{{"ok":false,"error":"{} needs it. Switch those off first.","needed_by":[{}]}}"#,
                    needed_by.join(", "),
                    needed_by
                        .iter()
                        .map(|n| format!("\"{n}\""))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            );
        }
        list.retain(|r| r != name);
    }
    let updates = vec![("resources", &["enabled_resources"][..], toml_list(&list))];
    let next = patch_config_text(path, &existing, &updates);
    let check = parse_config_text(path, &next);
    let listed = if is_cfg {
        &check.ensured_resources
    } else {
        &check.enabled_resources
    };
    if *listed != list {
        return json_err(
            409,
            "Could not verify the new config file. Nothing was changed.",
        );
    }
    if write_config_atomically(path, &next).is_err() {
        return json_err(500, "Could not save the config file");
    }
    (
        200,
        format!(r#"{{"ok":true,"changed":true,"enabled":{enabled},"restart_required":false}}"#),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("amsm-recipe-{tag}-{nanos}"));
        fs::create_dir_all(dir.join("resources")).unwrap();
        dir
    }

    fn add_resources(dir: &Path, recipe: Recipe) {
        for name in recipe.resources() {
            if name != RACE_RESOURCE {
                fs::create_dir_all(dir.join("resources").join(name)).unwrap();
            }
        }
    }

    const BASE: &str = "[server]\nname = \"My Server\"\nbind = \"0.0.0.0:30120\"\n\n[world]\npreset = \"freeroam\"\nenable_police = true\n\n[resources]\nresources_dir = \"resources\"\nenabled_resources = [\"americasm-lib\"]\n";

    #[test]
    fn every_recipe_writes_a_config_that_loads_back() {
        for recipe in [Recipe::Roleplay, Recipe::Freeroam, Recipe::Race] {
            let dir = temp_dir(recipe.id());
            add_resources(&dir, recipe);
            let cfg = dir.join("server.toml");
            fs::write(&cfg, BASE).unwrap();
            let (status, body) = apply_recipe(Some(&cfg), &dir.join("resources"), recipe);
            assert_eq!(status, 200, "{body}");
            let text = fs::read_to_string(&cfg).unwrap();
            let parsed = ServerConfig::parse_toml(&text);
            assert_eq!(parsed.enabled_resources, recipe.resources());
            assert_eq!(parsed.name, "My Server", "other settings are kept");
            assert_eq!(parsed.bind, "0.0.0.0:30120");
            assert_eq!(
                fs::read_to_string(dir.join("server.toml.before-recipe")).unwrap(),
                BASE
            );
            if recipe == Recipe::Race {
                assert!(!parsed.enable_police);
                let manifest =
                    fs::read_to_string(dir.join("resources/example-race/resource.toml")).unwrap();
                assert!(manifest.contains("example-race"));
            }
            if recipe == Recipe::Roleplay {
                assert!(parsed.enabled_resources.iter().any(|r| r == "asx-core"));
                assert!(
                    parsed
                        .allow_ace_mutate_resources
                        .iter()
                        .any(|r| r == "asx-jobs")
                );
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn missing_resources_change_nothing() {
        let dir = temp_dir("missing");
        let cfg = dir.join("server.toml");
        fs::write(&cfg, BASE).unwrap();
        let (status, body) = apply_recipe(Some(&cfg), &dir.join("resources"), Recipe::Roleplay);
        assert_eq!(status, 409);
        assert!(body.contains("asx-core"), "{body}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), BASE);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_race_folder_is_left_alone() {
        let dir = temp_dir("race-kept");
        add_resources(&dir, Recipe::Race);
        let race = dir.join("resources/example-race");
        fs::create_dir_all(&race).unwrap();
        fs::write(race.join("resource.toml"), "mine").unwrap();
        let cfg = dir.join("server.toml");
        fs::write(&cfg, BASE).unwrap();
        let (status, body) = apply_recipe(Some(&cfg), &dir.join("resources"), Recipe::Race);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""race_added":false"#));
        assert_eq!(
            fs::read_to_string(race.join("resource.toml")).unwrap(),
            "mine"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recipe_rewrites_server_cfg_in_place() {
        let base = "# my server\r\nsv_hostname \"My Server\" # name\r\nensure americasm-lib\r\nonesync on\r\nensure old-mode\r\n";
        for recipe in [Recipe::Roleplay, Recipe::Freeroam, Recipe::Race] {
            let dir = temp_dir(&format!("cfg-{}", recipe.id()));
            add_resources(&dir, recipe);
            let cfg = dir.join("server.cfg");
            fs::write(&cfg, base).unwrap();
            let (status, body) = apply_recipe(Some(&cfg), &dir.join("resources"), recipe);
            assert_eq!(status, 200, "{body}");
            let text = fs::read_to_string(&cfg).unwrap();
            assert!(
                text.starts_with("# my server\r\nsv_hostname \"My Server\" # name\r\nensure "),
                "{text}"
            );
            assert!(
                text.contains("\r\nonesync on\r\n"),
                "other lines stay: {text}"
            );
            let parsed = ServerConfig::parse_cfg(&text);
            assert_eq!(parsed.ensured_resources, recipe.resources());
            assert_eq!(parsed.name, "My Server");
            assert_eq!(
                fs::read_to_string(dir.join("server.cfg.before-recipe")).unwrap(),
                base
            );
            let _ = fs::remove_dir_all(&dir);
        }
        let dir = temp_dir("cfg-exec");
        add_resources(&dir, Recipe::Freeroam);
        let cfg = dir.join("server.cfg");
        fs::write(&cfg, "exec resources.cfg\n").unwrap();
        let (status, _) = apply_recipe(Some(&cfg), &dir.join("resources"), Recipe::Freeroam);
        assert_eq!(status, 409, "an exec'd resource list is not rewritten");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "exec resources.cfg\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_starter_rewrites_server_cfg_in_place() {
        let dir = temp_dir("starter-cfg");
        let path = dir.join("server.cfg");
        let text = crate::server_cfg::render_server_cfg(&crate::config::SetupWizardConfig {
            preset: WorldPreset::Freeroam,
            ..Default::default()
        });
        let text = format!("# owner\n{text}whitelist_enabled true\n");
        fs::write(&path, &text).unwrap();
        let (status, body) = crate::config::stage_starter(Some(&path), WorldPreset::RpStarter);
        assert_eq!(status, 200, "{body}");
        let next = fs::read_to_string(&path).unwrap();
        assert!(next.starts_with("# owner\n"));
        let cfg = ServerConfig::parse_cfg(&next);
        assert_eq!(cfg.preset, WorldPreset::RpStarter);
        assert_eq!(
            cfg.ensured_resources,
            WorldPreset::RpStarter.starter_resources()
        );
        assert!(cfg.whitelist_only, "owner lines stay");
        fs::write(&path, format!("{text}ensure my-own-mode\n")).unwrap();
        assert_eq!(
            crate::config::stage_starter(Some(&path), WorldPreset::RpStarter).0,
            409
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_switch_adds_removes_and_protects_dependents() {
        use std::collections::BTreeMap;
        let dir = temp_dir("startup");
        let cfg = dir.join("server.toml");
        fs::write(&cfg, BASE).unwrap();
        let mut deps = BTreeMap::new();
        deps.insert("asx-shops".to_owned(), vec!["americasm-lib".to_owned()]);
        deps.insert("americasm-lib".to_owned(), vec![]);
        let (st, body) = set_startup_enabled(Some(&cfg), "asx-shops", true, false, &deps);
        assert_eq!(st, 200, "{body}");
        let parsed = ServerConfig::parse_toml(&fs::read_to_string(&cfg).unwrap());
        assert_eq!(parsed.enabled_resources, ["americasm-lib", "asx-shops"]);
        assert_eq!(parsed.name, "My Server", "other settings kept");
        let (st, body) = set_startup_enabled(Some(&cfg), "americasm-lib", false, false, &deps);
        assert_eq!(st, 409, "{body}");
        assert!(body.contains("asx-shops"));
        let (st, _) = set_startup_enabled(Some(&cfg), "asx-shops", false, false, &deps);
        assert_eq!(st, 200);
        let (st, body) = set_startup_enabled(Some(&cfg), "asx-shops", false, false, &deps);
        assert!(st == 200 && body.contains(r#""changed":false"#));
        let parsed = ServerConfig::parse_toml(&fs::read_to_string(&cfg).unwrap());
        assert_eq!(parsed.enabled_resources, ["americasm-lib"]);
    }

    #[test]
    fn startup_switch_works_on_server_cfg() {
        use std::collections::BTreeMap;
        let dir = temp_dir("startup-cfg");
        let cfg = dir.join("server.cfg");
        fs::write(
            &cfg,
            "sv_hostname \"Cfg Town\"\nensure americasm-lib\nensure americasm-chat\n",
        )
        .unwrap();
        let (st, body) =
            set_startup_enabled(Some(&cfg), "americasm-chat", false, false, &BTreeMap::new());
        assert_eq!(st, 200, "{body}");
        let text = fs::read_to_string(&cfg).unwrap();
        let parsed = ServerConfig::parse_cfg(&text);
        assert_eq!(parsed.ensured_resources, ["americasm-lib"]);
        assert_eq!(parsed.name, "Cfg Town");
    }

    #[test]
    fn raw_config_refuses_new_cfg_warnings() {
        let dir = temp_dir("raw-cfg");
        let cfg = dir.join("server.cfg");
        let base = "sv_hostname \"Cfg Town\"\nsv_maxclients 32\nensure americasm-lib\n";
        fs::write(&cfg, base).unwrap();
        let (st, body) = raw_config_set(Some(&cfg), &base.replace("32", "lots"));
        assert_eq!(st, 400, "{body}");
        assert!(
            body.contains("AM-104") && body.contains(r#""line":2"#),
            "{body}"
        );
        assert!(body.contains("server.cfg line 2"), "{body}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), base, "nothing written");
        let (st, body) = raw_config_set(Some(&cfg), &base.replace("32", "48"));
        assert_eq!(st, 200, "{body}");
    }

    #[test]
    fn raw_config_checks_before_saving() {
        let dir = temp_dir("raw");
        let cfg = dir.join("server.toml");
        fs::write(&cfg, BASE).unwrap();
        let (st, body) = raw_config_get(Some(&cfg));
        assert_eq!(st, 200);
        assert!(body.contains(r#"\"My Server\""#), "{body}");
        let broken = "[server]\nname = \"x\nmax_players = 5\n";
        let (st, body) = raw_config_set(Some(&cfg), broken);
        assert_eq!(st, 400, "{body}");
        assert!(
            body.contains("AM-104") && body.contains("server.toml"),
            "{body}"
        );
        assert!(!body.contains(".panel-check"), "temp name hidden: {body}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), BASE, "nothing written");
        let good = BASE.replace("My Server", "Edited");
        let (st, body) = raw_config_set(Some(&cfg), &good);
        assert_eq!(st, 200, "{body}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), good);
        assert_eq!(
            fs::read_to_string(dir.join("server.toml.before-edit")).unwrap(),
            BASE
        );
        assert!(fs::read_dir(&dir).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".panel-check")
        }));
    }
}

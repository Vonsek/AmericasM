//! Resource scaffolding (`americasm-cli new <name> --template basic|nui|rp-job|ts`).
//!
//! Generates strict `api_version = 2` resources with Design #2 Flat Industrial strict-CSP NUI
//! assets (zero gradients, zero neon glow, zero inline `<script>` / `on*=`) and a starter
//! headless test suite under `tests/smoke.test.lua`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::validate_resource_name;
use clap::ValueEnum;

/// Template kind supported by `americasm-cli new`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum TemplateKind {
    Basic,
    Nui,
    RpJob,
    Ts,
}

impl TemplateKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Nui => "nui",
            Self::RpJob => "rp-job",
            Self::Ts => "ts",
        }
    }
}

/// Summary of a newly scaffolded resource directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaffoldReport {
    pub name: String,
    pub template: TemplateKind,
    pub root_dir: PathBuf,
    pub created_files: Vec<PathBuf>,
}

/// Server starter template kind supported by `americasm-cli init --template <freeroam|roleplay>`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum ServerTemplateKind {
    Freeroam,
    Roleplay,
}

impl ServerTemplateKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Freeroam => "freeroam",
            Self::Roleplay => "roleplay",
        }
    }
}

/// Summary of a newly initialized server directory from `americasm-cli init`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitServerReport {
    pub template: ServerTemplateKind,
    pub target_dir: PathBuf,
    pub created_files: Vec<PathBuf>,
}

const EMBEDDED_ASX_RP_STARTER_TOML: &str =
    include_str!("../../../templates/asx-rp-starter/server.toml");
const EMBEDDED_ASX_RP_STARTER_README: &str =
    include_str!("../../../templates/asx-rp-starter/README.md");

const FREEROAM_SERVER_TOML: &str = r#"# ==============================================================================
# AmericasM Dedicated Server Configuration (server.toml) -- Freeroam Template
# ==============================================================================
# Edit this file to customize your server name, visibility, world rules, and
# enabled resources. Restart americasm-server after editing to apply changes.

[server]
# Display name shown in the server browser and welcome banner.
name = "AmericasM 3.0 Official Server"

# UDP socket address to bind on (0.0.0.0:30120 listens on all interfaces).
bind = "0.0.0.0:30120"

# TCP Resource Asset HTTP bind address (serves client Lua/NUI manifests; set "" or "off" to disable).
asset_http_bind = "0.0.0.0:30122"

# Hardware tier profile: "high" (64 default slots) or "standard" (32 default slots).
profile = "high"

# Maximum concurrent players allowed (1..=1024).
max_players = 64

# Authoritative snapshot broadcast tick rate in Hz (5..=120; 25-30 recommended).
tick_rate_hz = 25

# Discovery tags shown in the server browser.
tags = ["freeroam", "cross-play"]

[visibility]
# "private" (Direct Connect / LAN), "public", or "public-whitelisted".
visibility = "private"
whitelist_enabled = false
whitelist_ids = []

[world]
preset = "freeroam"
enable_police = true
enable_wanted_police = true
police_chatter = false
enable_npc_encounters = true
traffic_density = 1.0
ped_density = 1.0
onesync_population_mode = "vehicles"
enable_pvp = true
purge_story_hud = true
weather = "CLEAR"
time_hour = 12
time_minute = 0
freeze_clock = false
enable_economy = false
disable_sp_economy = true
enable_voice = true

[resources]
resources_dir = "resources"
enabled_resources = [
    "americasm-lib",
    "americasm-permissions",
    "americasm-core-ui",
    "americasm-loadingscreen",
    "americasm-freeroam-template",
    "americasm-spawnmanager",
    "americasm-chat",
    "americasm-admin",
    "americasm-admin-menu",
    "americasm-vehicles",
    "americasm-voice-ui",
    "americasm-resmon",
    "americasm-queue",
    "americasm-emotes",
    "americasm-weaponwheel",
    "americasm-welcome",
    "americasm-map-markers",
]
disabled_resources = []

[admin]
enable_anticheat = true
ac_movement_speed = "snapback"
ac_teleport = "snapback"
allow_loopback_admin = false
admin_identities = []
admin_api_bind = "127.0.0.1:30123"
rcon_bind = "127.0.0.1:30121"
web_panel_bind = "127.0.0.1:40120"

[ace]
principals = []
rules = []

[capabilities]
allow_http_resources = []
allow_ace_mutate_resources = ["americasm-permissions"]
allow_csharp_resources = []
allow_node_resources = []

[characters]
game_characters = true
locked_groups = []

[shop_zones]
harbor_clothing_1 = "clothing | Harbor Outfitters | -5284.2, 3466.2, 65.9 | 8"
harbor_barber_1 = "barber | Back Alley Barber | -5364.0, 3456.1, 66.8 | 8"
"#;

fn locate_asx_rp_starter_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("templates").join("asx-rp-starter"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("templates").join("asx-rp-starter"));
        if let Some(parent) = exe_dir.parent() {
            candidates.push(parent.join("templates").join("asx-rp-starter"));
            if let Some(grand) = parent.parent() {
                candidates.push(grand.join("templates").join("asx-rp-starter"));
            }
        }
    }
    candidates.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("templates")
            .join("asx-rp-starter"),
    );
    candidates
        .into_iter()
        .find(|p| p.is_dir() && p.join("server.toml").is_file())
}

fn copy_dir_as_is(src: &Path, dst: &Path, created: &mut Vec<PathBuf>) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("failed to create directory '{}': {e}", dst.display()))?;
    let mut entries: Vec<_> = fs::read_dir(src)
        .map_err(|e| format!("failed to read template directory '{}': {e}", src.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("failed to inspect '{}': {e}", src_path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_as_is(&src_path, &dst_path, created)?;
        } else if meta.is_file() {
            let bytes = fs::read(&src_path)
                .map_err(|e| format!("failed to read template file '{}': {e}", src_path.display()))?;
            fs::write(&dst_path, bytes)
                .map_err(|e| format!("failed to write '{}': {e}", dst_path.display()))?;
            created.push(dst_path);
        }
    }
    Ok(())
}

/// Initializes a server directory from a starter template (`freeroam` or `roleplay`).
///
/// `roleplay` copies `templates/asx-rp-starter/` as-is without modifying its contents.
pub fn init_server_dir(
    target_dir: &Path,
    template: ServerTemplateKind,
    force: bool,
) -> Result<InitServerReport, String> {
    let server_toml_dst = target_dir.join("server.toml");
    if server_toml_dst.exists() && !force {
        return Err(format!(
            "'{}' already exists (pass --force to overwrite or choose another directory)",
            server_toml_dst.display()
        ));
    }
    fs::create_dir_all(target_dir)
        .map_err(|e| format!("failed to create '{}': {e}", target_dir.display()))?;

    let mut created_files = Vec::new();
    match template {
        ServerTemplateKind::Freeroam => {
            fs::write(&server_toml_dst, FREEROAM_SERVER_TOML)
                .map_err(|e| format!("failed to write '{}': {e}", server_toml_dst.display()))?;
            created_files.push(server_toml_dst);
        }
        ServerTemplateKind::Roleplay => {
            if let Some(starter_dir) = locate_asx_rp_starter_dir() {
                copy_dir_as_is(&starter_dir, target_dir, &mut created_files)?;
            } else {
                let readme_dst = target_dir.join("README.md");
                fs::write(&server_toml_dst, EMBEDDED_ASX_RP_STARTER_TOML)
                    .map_err(|e| format!("failed to write '{}': {e}", server_toml_dst.display()))?;
                fs::write(&readme_dst, EMBEDDED_ASX_RP_STARTER_README)
                    .map_err(|e| format!("failed to write '{}': {e}", readme_dst.display()))?;
                created_files.push(server_toml_dst);
                created_files.push(readme_dst);
            }
        }
    }

    Ok(InitServerReport {
        template,
        target_dir: target_dir.to_path_buf(),
        created_files,
    })
}

/// Scaffolds a new `api_version = 2` resource under `out_dir/<name>`.
pub fn scaffold_resource(
    name: &str,
    template: TemplateKind,
    out_dir: &Path,
) -> Result<ScaffoldReport, String> {
    validate_resource_name(name).map_err(|err| format!("invalid resource name '{name}': {err}"))?;
    let root_dir = out_dir.join(name);
    if root_dir.exists() {
        return Err(format!(
            "target resource directory already exists: {}",
            root_dir.display()
        ));
    }

    let mut files: Vec<(&str, String)> = Vec::new();
    match template {
        TemplateKind::Basic => {
            files.push(("resource.toml", basic_manifest(name)));
            files.push(("shared/config.lua", basic_config(name)));
            files.push(("server/main.lua", basic_server(name)));
            files.push(("client/main.lua", basic_client(name)));
            files.push(("tests/smoke.test.lua", basic_test(name)));
        }
        TemplateKind::Nui => {
            files.push(("resource.toml", nui_manifest(name)));
            files.push(("shared/config.lua", basic_config(name)));
            files.push(("server/main.lua", nui_server(name)));
            files.push(("client/main.lua", nui_client(name)));
            files.push(("ui/index.html", flat_industrial_html(name, "Control Panel")));
            files.push(("ui/style.css", flat_industrial_css()));
            files.push(("ui/app.js", flat_industrial_js(name)));
            files.push(("tests/smoke.test.lua", nui_test(name)));
        }
        TemplateKind::RpJob => {
            files.push(("resource.toml", rp_job_manifest(name)));
            files.push(("shared/config.lua", rp_job_config(name)));
            files.push(("server/main.lua", rp_job_server(name)));
            files.push(("client/main.lua", rp_job_client(name)));
            files.push(("ui/index.html", flat_industrial_html(name, "Duty Terminal")));
            files.push(("ui/style.css", flat_industrial_css()));
            files.push(("ui/app.js", flat_industrial_js(name)));
            files.push(("tests/smoke.test.lua", rp_job_test(name)));
        }
        TemplateKind::Ts => {
            files.push(("resource.toml", ts_manifest(name)));
            files.push(("tsconfig.json", ts_config_json()));
            files.push(("package.json", ts_package_json(name)));
            files.push(("src/shared/config.ts", ts_shared_config(name)));
            files.push(("src/server/main.ts", ts_server_main(name)));
            files.push(("src/client/main.ts", ts_client_main(name)));
            files.push(("shared/config.lua", basic_config(name)));
            files.push(("server/main.lua", basic_server(name)));
            files.push(("client/main.lua", basic_client(name)));
            files.push(("tests/smoke.test.lua", basic_test(name)));
        }
    }

    let mut created_files = Vec::with_capacity(files.len());
    for (rel, content) in files {
        let full = root_dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        fs::write(&full, content)
            .map_err(|e| format!("failed to write {}: {e}", full.display()))?;
        created_files.push(full);
    }

    Ok(ScaffoldReport {
        name: name.to_owned(),
        template,
        root_dir,
        created_files,
    })
}

fn basic_manifest(name: &str) -> String {
    format!(
        r#"[resource]
api_version = 2
name = "{name}"
version = "0.1.0"
author = "AmericasM Developer"
description = "V2.0 resource scaffolded by americasm-cli"
dependencies = ["americasm-lib >=2.0.0"]

[capabilities]
db = false
http = false
nui = false
stream = false
entity_spawn = false
routing_buckets = false
ace_mutate = false

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[exports]
server = [
  {{ name = "ping", params = ["value: string"], returns = "string", description = "Echoes a greeting from this resource." }}
]
"#
    )
}

fn nui_manifest(name: &str) -> String {
    format!(
        r#"[resource]
api_version = 2
name = "{name}"
version = "0.1.0"
author = "AmericasM Developer"
description = "V2.0 NUI resource scaffolded by americasm-cli"
dependencies = ["americasm-lib >=2.0.0"]

[capabilities]
db = false
http = false
nui = true
stream = false
entity_spawn = false
routing_buckets = false
ace_mutate = false

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
cursor_allowed = true
files = ["ui/index.html", "ui/style.css", "ui/app.js"]

[exports]
server = [
  {{ name = "getPanelTitle", params = [], returns = "string", description = "Returns the configured panel title." }}
]
"#
    )
}

fn rp_job_manifest(name: &str) -> String {
    format!(
        r#"[resource]
api_version = 2
name = "{name}"
version = "0.1.0"
author = "AmericasM Developer"
description = "V2.0 RP job resource with ACE, RPC callbacks, zones, and Flat Industrial NUI"
dependencies = ["americasm-lib >=2.0.0"]

[capabilities]
db = false
http = false
nui = true
stream = false
entity_spawn = false
routing_buckets = false
ace_mutate = false

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
cursor_allowed = true
files = ["ui/index.html", "ui/style.css", "ui/app.js"]

[exports]
server = [
  {{ name = "isOnDuty", params = ["playerId: integer"], returns = "boolean", description = "Returns true when the player is currently on duty." }}
]
"#
    )
}

fn basic_config(name: &str) -> String {
    format!(
        r#"Config = {{
  resourceName = "{name}",
  greeting = "ready",
}}
"#
    )
}

fn basic_server(name: &str) -> String {
    format!(
        r#"lib.callback.register("{name}:ping", function(src, payload)
  return {{
    ok = true,
    resource = GetCurrentResourceName(),
    player = src,
    echo = payload or Config.greeting,
  }}
end)

exports("ping", function(value)
  return tostring(value or Config.greeting)
end)
"#
    )
}

fn basic_client(name: &str) -> String {
    format!(
        r#"local lastEcho = nil

RegisterNetEvent("{name}:sync", function(msg)
  lastEcho = msg
end)

exports("getLastEcho", function()
  return lastEcho
end)
"#
    )
}

fn basic_test(name: &str) -> String {
    format!(
        r#"Test.connectPlayer(1, "Alice")
local ok, res = Test.awaitCallback(1, "{name}:ping", "hello-v2")
Test.assert(ok == true, "callback should succeed")
Test.assertEq(res.resource, "{name}", "callback should report owning resource name")
Test.assertEq(res.echo, "hello-v2", "callback should echo argument")

local echoed = Test.callServerExport("{name}", "ping", "export-ok")
Test.assertEq(echoed, "export-ok", "server export should return expected value")
Test.advanceTicks(5, 50)
"#
    )
}

fn nui_server(name: &str) -> String {
    format!(
        r#"lib.callback.register("{name}:status", function(src)
  return {{
    title = Config.resourceName,
    player = src,
    active = true,
  }}
end)

exports("getPanelTitle", function()
  return Config.resourceName
end)
"#
    )
}

fn nui_client(name: &str) -> String {
    format!(
        r#"local panelOpen = false

local function setPanelOpen(open)
  panelOpen = open == true
  if panelOpen then
    lib.showTextUI(Config.resourceName .. " open [ESC]")
  else
    lib.hideTextUI()
  end
  if type(SetNuiFocus) == "function" then
    pcall(SetNuiFocus, panelOpen, panelOpen)
  end
  if type(SendNUIMessage) == "function" then
    pcall(SendNUIMessage, {{ type = "toggle", open = panelOpen }})
  end
  TriggerEvent("{name}:ui:state", panelOpen)
end

RegisterKeyMapping("{name}:toggle", "Toggle " .. Config.resourceName, "keyboard", "F6")
RegisterCommand("{name}:toggle", function()
  setPanelOpen(not panelOpen)
end, false)

RegisterNetEvent("{name}:ui:close", function()
  setPanelOpen(false)
end)

if type(RegisterNUICallback) == "function" then
  RegisterNUICallback("close", function(_data, cb)
    setPanelOpen(false)
    if type(SetNuiFocus) == "function" then
      pcall(SetNuiFocus, false, false)
    end
    if type(cb) == "function" then
      cb({{ ok = true }})
    end
  end)
end

AddEventHandler("onResourceStop", function(resName)
  if resName == GetCurrentResourceName() and panelOpen then
    panelOpen = false
    lib.hideTextUI()
    if type(SetNuiFocus) == "function" then
      pcall(SetNuiFocus, false, false)
    end
  end
end)

exports("isPanelOpen", function()
  return panelOpen
end)
"#
    )
}

fn nui_test(name: &str) -> String {
    format!(
        r#"Test.connectPlayer(1, "NuiTester")
local ok, status = Test.awaitCallback(1, "{name}:status")
Test.assert(ok == true, "status callback must succeed")
Test.assertEq(status.title, "{name}", "panel title must match resource name")
Test.assertEq(Test.callServerExport("{name}", "getPanelTitle"), "{name}")
Test.advanceTicks(5, 50)
"#
    )
}

fn rp_job_config(name: &str) -> String {
    format!(
        r#"Config = {{
  resourceName = "{name}",
  jobId = "{name}",
  aceObject = "job.{name}.duty",
  locker = {{ x = 100.0, y = 200.0, z = 30.0, radius = 4.0 }},
}}
"#
    )
}

fn rp_job_server(name: &str) -> String {
    format!(
        r#"local dutyState = {{}}

lib.callback.register("{name}:toggleDuty", function(src)
  if not IsPlayerAceAllowed(src, Config.aceObject) then
    return {{ ok = false, reason = "ace_denied" }}
  end
  local nextState = not (dutyState[src] == true)
  dutyState[src] = nextState
  Player(src).state:set("duty:{name}", nextState, true)
  return {{ ok = true, onDuty = nextState }}
end)

exports("isOnDuty", function(playerId)
  return dutyState[playerId] == true
end)
"#
    )
}

fn rp_job_client(_name: &str) -> String {
    r#"local inLockerZone = false

local lockerZone = lib.zones.sphere({
  coords = Config.locker,
  radius = Config.locker.radius,
  onEnter = function()
    inLockerZone = true
    lib.showTextUI("[E] Toggle Duty")
  end,
  onExit = function()
    inLockerZone = false
    lib.hideTextUI()
  end,
})

CreateThread(function()
  while true do
    local x, y, z = GetPlayerCoords()
    if x ~= nil then
      lib.zones.tick(x, y, z)
    end
    Wait(100)
  end
end)

exports("isInLockerZone", function()
  return inLockerZone
end)

exports("getLockerZoneId", function()
  return lockerZone.id
end)
"#
    .to_owned()
}

fn rp_job_test(name: &str) -> String {
    format!(
        r#"Test.connectPlayer(1, "Officer", "cta:0102030405060708")
local okDenied, resDenied = Test.awaitCallback(1, "{name}:toggleDuty")
Test.assert(okDenied == true, "callback should return structured denial")
Test.assertEq(resDenied.ok, false, "unprivileged player must be denied duty")
Test.assertEq(resDenied.reason, "ace_denied", "denial reason must be ace_denied")

Test.grantAce("identifier.cta:0102030405060708", "job.{name}.duty", true)
local okDuty, resDuty = Test.awaitCallback(1, "{name}:toggleDuty")
Test.assert(okDuty == true, "callback should succeed after ACE grant")
Test.assertEq(resDuty.ok, true, "authorized player can go on duty")
Test.assertEq(resDuty.onDuty, true, "player should now be on duty")
Test.assertEq(Test.callServerExport("{name}", "isOnDuty", 1), true)

Test.setLocalPlayerPos(100.0, 200.0, 30.0)
Test.advanceTicks(4, 50)
Test.assertEq(Test.callClientExport("{name}", "isInLockerZone"), true, "zone should trigger onEnter")

Test.setLocalPlayerPos(500.0, 500.0, 30.0)
Test.advanceTicks(4, 50)
Test.assertEq(Test.callClientExport("{name}", "isInLockerZone"), false, "zone should trigger onExit")
"#
    )
}

fn flat_industrial_html(name: &str, subtitle: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{name}</title>
  <link rel="stylesheet" href="style.css" />
</head>
<body>
  <main id="panel" class="panel" hidden>
    <header class="panel-header">
      <div class="panel-title-wrap">
        <span class="panel-kicker">AMERICASM // V2</span>
        <h1 class="panel-title">{name}</h1>
      </div>
      <span class="panel-badge">{subtitle}</span>
    </header>
    <section class="panel-body">
      <p id="status-line" class="status-line">STATUS: STANDBY</p>
    </section>
    <footer class="panel-footer">
      <button id="close-btn" class="btn-primary" type="button">CLOSE [ESC]</button>
    </footer>
  </main>
  <script src="app.js"></script>
</body>
</html>
"#
    )
}

fn flat_industrial_css() -> String {
    r#"/* AmericasM Design #2 — Flat Industrial (Zero Gradients, Zero Neon Glow) */
:root {
  --bg-surface: #171A21;
  --bg-elevated: #1B222C;
  --bg-active: #232C39;
  --border-hairline: #2E3A4B;
  --text-primary: #F2F5F8;
  --text-muted: #93A2B7;
  --accent-primary: #2F7CF6;
  --accent-success: #22C55E;
}

* {
  box-sizing: border-box;
  margin: 0;
  padding: 0;
}

body {
  background: transparent;
  color: var(--text-primary);
  font-family: "Inter", "Segoe UI", system-ui, sans-serif;
  user-select: none;
}

.panel {
  width: 360px;
  margin: 64px auto 0;
  background-color: var(--bg-surface);
  border: 1px solid var(--border-hairline);
}

.panel-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 12px 16px;
  background-color: var(--bg-elevated);
  border-bottom: 1px solid var(--border-hairline);
}

.panel-kicker {
  display: block;
  font-family: "JetBrains Mono", "Consolas", monospace;
  font-size: 10px;
  letter-spacing: 0.08em;
  text-transform: uppercase;
  color: var(--text-muted);
}

.panel-title {
  font-size: 14px;
  font-weight: 600;
  letter-spacing: 0.04em;
  text-transform: uppercase;
  color: var(--text-primary);
}

.panel-badge {
  padding: 3px 8px;
  background-color: var(--bg-active);
  border: 1px solid var(--border-hairline);
  font-family: "JetBrains Mono", "Consolas", monospace;
  font-size: 11px;
  text-transform: uppercase;
  color: var(--text-muted);
}

.panel-body {
  padding: 16px;
}

.status-line {
  font-family: "JetBrains Mono", "Consolas", monospace;
  font-size: 12px;
  color: var(--accent-success);
}

.panel-footer {
  display: flex;
  justify-content: flex-end;
  padding: 12px 16px;
  background-color: var(--bg-elevated);
  border-top: 1px solid var(--border-hairline);
}

.btn-primary {
  padding: 8px 14px;
  background-color: var(--accent-primary);
  border: 1px solid var(--accent-primary);
  color: var(--text-primary);
  font-family: "JetBrains Mono", "Consolas", monospace;
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.06em;
  text-transform: uppercase;
  cursor: pointer;
}

.btn-primary:hover {
  background-color: var(--bg-active);
  border-color: var(--accent-primary);
}
"#
    .to_owned()
}

fn flat_industrial_js(_name: &str) -> String {
    r#"(function () {
  "use strict";
  const NUI_ORIGIN = "https://americasm-nui.local";
  const CALLBACK_TIMEOUT_MS = 5000;
  const panel = document.getElementById("panel");
  const statusLine = document.getElementById("status-line");
  const closeBtn = document.getElementById("close-btn");
  const pending = new Map();
  let nextReqId = 1;
  let previouslyFocused = null;

  function setStatus(text, isError) {
    if (!statusLine) return;
    statusLine.textContent = String(text || "");
    statusLine.dataset.state = isError ? "error" : "ok";
  }

  function restoreFocus() {
    if (document.activeElement && typeof document.activeElement.blur === "function") {
      document.activeElement.blur();
    }
    if (
      previouslyFocused &&
      previouslyFocused !== document.body &&
      typeof previouslyFocused.focus === "function"
    ) {
      try {
        previouslyFocused.focus();
      } catch (_err) {
        // Ignore if the previously focused node was detached.
      }
    }
    previouslyFocused = null;
  }

  function setVisible(open) {
    if (!panel) return;
    if (open) {
      if (panel.hidden) {
        previouslyFocused = document.activeElement || null;
      }
      panel.hidden = false;
      setStatus("STATUS: ONLINE", false);
      if (closeBtn && typeof closeBtn.focus === "function") {
        closeBtn.focus();
      }
    } else {
      panel.hidden = true;
      setStatus("STATUS: STANDBY", false);
      restoreFocus();
    }
  }

  function postNui(callbackName, payload) {
    const reqId = nextReqId++;
    const envelope = {
      callback: String(callbackName || ""),
      reqId: reqId,
      payload: payload && typeof payload === "object" ? payload : {},
    };
    return new Promise(function (resolve, reject) {
      const hasParentHost = Boolean(
        window.parent &&
          window.parent !== window &&
          typeof window.parent.postMessage === "function"
      );
      const hasWebViewHost = Boolean(
        window.chrome &&
          window.chrome.webview &&
          typeof window.chrome.webview.postMessage === "function"
      );
      if (!hasParentHost && !hasWebViewHost) {
        reject(new Error("NUI host unavailable for callback '" + envelope.callback + "'"));
        return;
      }

      const timer = window.setTimeout(function () {
        pending.delete(reqId);
        reject(new Error("NUI callback '" + envelope.callback + "' timed out"));
      }, CALLBACK_TIMEOUT_MS);
      pending.set(reqId, { resolve: resolve, reject: reject, timer: timer });

      try {
        if (hasParentHost) {
          window.parent.postMessage(envelope, NUI_ORIGIN);
        } else {
          window.chrome.webview.postMessage(JSON.stringify(envelope));
        }
      } catch (err) {
        window.clearTimeout(timer);
        pending.delete(reqId);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  function closePanel() {
    postNui("close", {}).then(
      function () {
        setVisible(false);
      },
      function (err) {
        const detail = err && err.message ? err.message : String(err || "unknown error");
        setStatus("ERROR: " + detail + " (restoring focus)", true);
        restoreFocus();
      }
    );
  }

  window.addEventListener("message", function (event) {
    if (event.source !== window.parent && event.source !== null) return;
    if (event.origin && event.origin !== "null" && event.origin !== NUI_ORIGIN) return;
    const data = event && event.data;
    if (!data || typeof data !== "object") return;
    if (data.__nuiReply === true) {
      const entry = pending.get(Number(data.reqId));
      if (!entry) return;
      pending.delete(Number(data.reqId));
      window.clearTimeout(entry.timer);
      if (data.ok === false) {
        entry.reject(new Error(String(data.error || "callback rejected by host")));
      } else {
        entry.resolve(data.data);
      }
      return;
    }
    if (data.type === "toggle") {
      setVisible(Boolean(data.open));
    }
  });

  if (closeBtn) {
    closeBtn.addEventListener("click", function () {
      closePanel();
    });
  }

  window.addEventListener("keydown", function (event) {
    if (event.key === "Escape" && panel && !panel.hidden) {
      closePanel();
    }
  });
})();
"#
    .to_owned()
}

fn ts_manifest(name: &str) -> String {
    format!(
        r#"[resource]
api_version = 2
name = "{name}"
version = "0.1.0"
author = "AmericasM Developer"
description = "V3 TypeScript resource scaffolded by americasm-cli"
dependencies = ["americasm-lib >=2.0.0"]

[capabilities]
db = false
http = false
nui = false
stream = false
entity_spawn = false
routing_buckets = false
ace_mutate = false

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[exports]
server = [
  {{ name = "ping", params = ["value: string"], returns = "string", description = "Echoes a greeting from this TypeScript resource." }}
]
"#
    )
}

fn ts_config_json() -> String {
    r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "strict": true,
    "noEmit": true,
    "skipLibCheck": true,
    "rootDir": "src",
    "outDir": ".",
    "types": []
  },
  "include": [
    "src/**/*.ts",
    "../../sdk/americasm.d.ts"
  ]
}
"#
    .to_owned()
}

fn ts_package_json(name: &str) -> String {
    format!(
        r#"{{
  "name": "{name}",
  "version": "0.1.0",
  "private": true,
  "description": "AmericasM V3 TypeScript resource",
  "scripts": {{
    "typecheck": "tsc --noEmit",
    "build": "tstl -p tsconfig.json"
  }}
}}
"#
    )
}

fn ts_shared_config(name: &str) -> String {
    format!(
        r#"/// <reference path="../../../sdk/americasm.d.ts" />

const Config = {{
  resourceName: "{name}",
  greeting: "ready",
}};
"#
    )
}

fn ts_server_main(name: &str) -> String {
    format!(
        r#"/// <reference path="../../../sdk/americasm.d.ts" />

lib.callback.register("{name}:ping", (src: number, payload?: string) => {{
  return {{
    ok: true,
    resource: GetCurrentResourceName(),
    player: src,
    echo: payload ?? "ready",
  }};
}});

exports("ping", (value?: string): string => {{
  return String(value ?? "ready");
}});
"#
    )
}

fn ts_client_main(name: &str) -> String {
    format!(
        r#"/// <reference path="../../../sdk/americasm.d.ts" />

let lastEcho: string | null = null;

RegisterNetEvent("{name}:sync", (msg: string) => {{
  lastEcho = msg;
}});

exports("getLastEcho", (): string | null => {{
  return lastEcho;
}});
"#
    )
}

#[cfg(test)]
mod r06_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn r06_scaffold_nui_uses_canonical_postmessage_bridge_with_error_handling_and_focus_restore() {
        let root = std::env::temp_dir().join(format!(
            "americasm_r06_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        for (name, tpl) in [
            ("r06-nui", TemplateKind::Nui),
            ("r06-job", TemplateKind::RpJob),
        ] {
            let out = scaffold_resource(name, tpl, &root).unwrap();
            let app_js = fs::read_to_string(out.root_dir.join("ui/app.js")).unwrap();
            assert!(
                !app_js.contains("fetch(\"https://americasm-nui.local/"),
                "scaffolded ui/app.js for {} must not use broken virtual-host fetch()",
                tpl.as_str()
            );
            assert!(
                !app_js.contains(".catch(function () {})"),
                "scaffolded ui/app.js for {} must not swallow callback failures",
                tpl.as_str()
            );
            assert!(
                app_js.contains("window.parent.postMessage(")
                    && app_js.contains("window.chrome.webview.postMessage(")
                    && app_js.contains("__nuiReply"),
                "scaffolded ui/app.js for {} must use canonical postMessage + __nuiReply bridge",
                tpl.as_str()
            );
            assert!(
                app_js.contains("NUI host unavailable") || app_js.contains("ERROR:"),
                "scaffolded ui/app.js for {} must surface an actionable failure when host is unavailable",
                tpl.as_str()
            );
        }

        let nui_client = fs::read_to_string(root.join("r06-nui/client/main.lua")).unwrap();
        assert!(
            nui_client.contains("RegisterNUICallback(\"close\"")
                && nui_client.contains("SetNuiFocus, false, false")
                && nui_client.contains("onResourceStop"),
            "scaffolded nui client/main.lua must register close callback and restore focus"
        );

        let _ = fs::remove_dir_all(&root);
    }
}

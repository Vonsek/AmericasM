//! Comprehensive integration and CLI end-to-end tests for F15 Resource Conflict Detector.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_cli::{
    ConflictExitCode, ConflictKind, ConflictSeverity, ConflictsCliOptions,
    evaluate_conflicts_exit_code, run_conflicts_check, run_resource_tests, validate_path,
};

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("americasm_f15_{tag}_{nanos}"));
    fs::create_dir_all(&dir).expect("mkdir tmp");
    dir
}

fn workspace_resources_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tools/")
        .parent()
        .expect("workspace root")
        .join("resources")
}

fn write_resource(root: &Path, rel_dir: &str, toml: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = root.join(rel_dir);
    fs::create_dir_all(&dir).expect("mkdir resource");
    fs::write(dir.join("resource.toml"), toml).expect("write manifest");
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(path, content).expect("write file");
    }
    dir
}

#[test]
fn duplicate_commands_across_lua_js_and_side_scoping() {
    let root = unique_tmp_dir("dup_commands");

    // Server command collision across Lua + JS resources (case-insensitive).
    write_resource(
        &root,
        "res-lua",
        r#"
[resource]
api_version = 2
name = "res-lua"
version = "1.0.0"

[scripts]
server = ["server/main.lua"]
client = ["client/main.lua"]
"#,
        &[
            (
                "server/main.lua",
                "-- RegisterCommand('ignored_comment', function() end)\n\
                 --[[ RegisterCommand('ignored_block', function() end) ]]\n\
                 local txt = \"RegisterCommand('ignored_string', function() end)\"\n\
                 RegisterCommand('heal', function() end, false)\n\
                 RegisterCommand('only_server_client_split', function() end, false)\n",
            ),
            (
                "client/main.lua",
                "RegisterCommand('only_server_client_split', function() end, false)\n",
            ),
        ],
    );

    write_resource(
        &root,
        "res-js",
        r#"
[resource]
api_version = 2
name = "res-js"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["server/index.js"]
"#,
        &[(
            "server/index.js",
            "// RegisterCommand('ignored_js_comment', () => {});\n\
             /* RegisterCommand('ignored_js_block', () => {}); */\n\
             RegisterCommand('HEAL', () => {}, false);\n",
        )],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    assert_eq!(
        report.error_count(),
        1,
        "expected exactly 1 duplicate command error, got: {:?}",
        report.diagnostics
    );
    let diag = &report.diagnostics[0];
    assert_eq!(diag.kind, ConflictKind::DuplicateCommand);
    assert_eq!(diag.code, "AM-CONF-004");
    assert_eq!(diag.identifier, "heal");
    assert_eq!(diag.owners.len(), 2);
    assert_eq!(diag.owners[0].resource, "res-js");
    assert_eq!(diag.owners[0].file, "server/index.js");
    assert_eq!(diag.owners[0].line, 3);
    assert_eq!(diag.owners[1].resource, "res-lua");
    assert_eq!(diag.owners[1].file, "server/main.lua");
    assert_eq!(diag.owners[1].line, 4);

    // Same command in server vs client must NOT trigger a false positive.
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|d| d.identifier == "only_server_client_split")
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn conflicting_keybinds_and_unbound_default_keys() {
    let root = unique_tmp_dir("keybinds");

    write_resource(
        &root,
        "kb-a",
        r#"
[resource]
api_version = 2
name = "kb-a"
version = "1.0.0"

[scripts]
client = ["client.lua"]
"#,
        &[(
            "client.lua",
            "RegisterKeyMapping('+open_phone', 'Open Phone', 'keyboard', 'F1')\n\
             RegisterKeyMapping('+unbound_a', 'Unbound A', 'keyboard', '')\n",
        )],
    );

    write_resource(
        &root,
        "kb-b",
        r#"
[resource]
api_version = 2
name = "kb-b"
version = "1.0.0"

[scripts]
client = ["client.lua"]
"#,
        &[(
            "client.lua",
            "RegisterKeyMapping('+open_tablet', 'Open Tablet', 'KEYBOARD', 'f1')\n\
             RegisterKeyMapping('+unbound_b', 'Unbound B', 'keyboard', '')\n",
        )],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    assert_eq!(report.error_count(), 1);
    assert_eq!(report.diagnostics[0].kind, ConflictKind::ConflictingKeybind);
    assert_eq!(report.diagnostics[0].identifier, "keyboard:f1");
    assert_eq!(report.diagnostics[0].owners[0].line, 1);
    assert_eq!(report.diagnostics[0].owners[1].line, 1);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn exclusive_callback_collisions_across_compat_apis() {
    let root = unique_tmp_dir("callbacks");

    write_resource(
        &root,
        "cb-a",
        r#"
[resource]
api_version = 2
name = "cb-a"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "RegisterServerCallback('billing:pay', function() return true end)\n\
             QBCore.Functions.CreateCallback('garage:list', function(_, cb) cb({}) end)\n",
        )],
    );

    write_resource(
        &root,
        "cb-b",
        r#"
[resource]
api_version = 2
name = "cb-b"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "ESX.RegisterServerCallback('billing:pay', function(_, cb) cb(false) end)\n\
             lib.callback.register('garage:list', function() return {} end)\n",
        )],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    assert_eq!(report.error_count(), 2);
    assert!(
        report
            .diagnostics
            .iter()
            .all(|d| d.kind == ConflictKind::ExclusiveCallbackCollision)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn dependency_version_conflicts_and_circular_dependencies() {
    let root = unique_tmp_dir("deps_cycles");

    write_resource(
        &root,
        "core-lib",
        r#"
[resource]
api_version = 2
name = "core-lib"
version = "1.4.0"
"#,
        &[],
    );

    write_resource(
        &root,
        "mod-a",
        r#"
[resource]
api_version = 2
name = "mod-a"
version = "1.0.0"
dependencies = ["mod-b", "core-lib >= 2.0.0"]
"#,
        &[],
    );

    write_resource(
        &root,
        "mod-b",
        r#"
[resource]
api_version = 2
name = "mod-b"
version = "1.0.0"
dependencies = ["mod-a", "core-lib < 2.0.0"]
"#,
        &[],
    );

    // Second independent cycle to confirm multi-cycle discovery.
    write_resource(
        &root,
        "ring-1",
        r#"
[resource]
api_version = 2
name = "ring-1"
version = "1.0.0"
dependencies = ["ring-2"]
"#,
        &[],
    );

    write_resource(
        &root,
        "ring-2",
        r#"
[resource]
api_version = 2
name = "ring-2"
version = "1.0.0"
dependencies = ["ring-1"]
"#,
        &[],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    let cycles: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| d.kind == ConflictKind::CircularDependency)
        .collect();
    assert_eq!(cycles.len(), 2, "expected both disjoint cycles reported");

    let dep_conflicts: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| d.kind == ConflictKind::DependencyVersionConflict)
        .collect();
    assert!(
        dep_conflicts
            .iter()
            .any(|d| d.identifier == "semver-conflict:core-lib"),
        "expected cross-resource semver range conflict, got {:?}",
        dep_conflicts
    );
    assert!(
        dep_conflicts
            .iter()
            .any(|d| d.identifier.contains("mod-a -> core-lib")),
        "expected installed version mismatch for mod-a, got {:?}",
        dep_conflicts
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_exports_respects_side_and_dynamic_providers() {
    let root = unique_tmp_dir("exports");

    write_resource(
        &root,
        "bank",
        r#"
[resource]
api_version = 2
name = "bank"
version = "1.0.0"

[scripts]
server = ["server.lua"]
client = ["client.lua"]

[exports]
server = [{ name = "GetBalance", params = ["src: integer"], returns = "integer" }]
client = [{ name = "OpenUi", params = [], returns = "boolean" }]
"#,
        &[
            (
                "server.lua",
                "exports('Transfer', function() return true end)\n",
            ),
            ("client.lua", "exports('OpenUi', function() return true end)\n"),
        ],
    );

    write_resource(
        &root,
        "dyn-provider",
        r#"
[resource]
api_version = 2
name = "dyn-provider"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "local fnName = 'RuntimeExport'\nexports(fnName, function() end)\n",
        )],
    );

    write_resource(
        &root,
        "consumer",
        r#"
[resource]
api_version = 2
name = "consumer"
version = "1.0.0"
dependencies = ["bank", "dyn-provider"]

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "exports['bank']:GetBalance(1)\n\
             exports['bank']:Transfer(1, 2)\n\
             exports['bank']:OpenUi()\n\
             exports['bank']:DoesNotExist()\n\
             exports['ghost-res']:Ping()\n\
             exports['dyn-provider']:RuntimeExport()\n",
        )],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    let missing: BTreeSet<&str> = report
        .diagnostics
        .iter()
        .filter(|d| d.kind == ConflictKind::MissingExport)
        .map(|d| d.identifier.as_str())
        .collect();
    assert!(missing.contains("bank:OpenUi"), "client-only export called from server");
    assert!(missing.contains("bank:DoesNotExist"));
    assert!(missing.contains("ghost-res:Ping"));
    assert!(!missing.contains("bank:GetBalance"));
    assert!(!missing.contains("bank:Transfer"));
    assert!(
        !missing.contains("dyn-provider:RuntimeExport"),
        "dynamic export provider should emit UNKNOWN, not false-positive ERROR"
    );
    assert!(
        report.diagnostics.iter().any(|d| {
            d.severity == ConflictSeverity::Unknown
                && d.identifier == "dyn-provider:RuntimeExport"
        })
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn conflicting_resource_names_across_category_folders_and_nui_conflicts() {
    let root = unique_tmp_dir("names_nui");

    write_resource(
        &root,
        "[core]/my-ui",
        r#"
[resource]
api_version = 2
name = "shared-ui"
version = "1.0.0"

[scripts]
client = ["client.lua"]

[nui]
page = "ui/index.html"
loadscreen = "ui/index.html"
layer = "loading"
"#,
        &[
            (
                "client.lua",
                "RegisterNUICallback('submit', function(_, cb) cb({}) end)\n\
                 RegisterNUICallback('submit', function(_, cb) cb({}) end)\n",
            ),
            ("ui/index.html", "<!doctype html><html><body>1</body></html>"),
        ],
    );

    write_resource(
        &root,
        "[extra]/my-ui-copy",
        r#"
[resource]
api_version = 2
name = "SHARED-UI"
version = "1.0.0"

[scripts]
client = ["client.lua"]

[nui]
page = "ui/index.html"
loadscreen = "ui/index.html"
layer = "loading"
"#,
        &[
            (
                "client.lua",
                "RegisterNUICallback('other_only', function(_, cb) cb({}) end)\n",
            ),
            ("ui/index.html", "<!doctype html><html><body>2</body></html>"),
        ],
    );

    // Separate resource using same NUI callback name `other_only` must NOT collide across resources.
    write_resource(
        &root,
        "third-ui",
        r#"
[resource]
api_version = 2
name = "third-ui"
version = "1.0.0"

[scripts]
client = ["client.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
"#,
        &[
            (
                "client.lua",
                "RegisterNUICallback('other_only', function(_, cb) cb({}) end)\n",
            ),
            ("ui/index.html", "<!doctype html><html><body>3</body></html>"),
        ],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == ConflictKind::ConflictingResourceName)
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == ConflictKind::NuiRegistrationConflict && d.identifier == "nui:loadscreen")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == ConflictKind::NuiRegistrationConflict && d.identifier == "nui:layer:loading")
    );
    assert!(
        report.diagnostics.iter().any(|d| {
            d.kind == ConflictKind::NuiRegistrationConflict
                && d.identifier == "shared-ui:nui:submit"
        })
    );
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|d| d.identifier.contains("other_only")),
        "different resources may each register their own resource-scoped NUI callback"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shared_event_listeners_are_never_conflicts_and_dynamic_registrations_are_unknown() {
    let root = unique_tmp_dir("events_and_unknown");

    write_resource(
        &root,
        "evt-a",
        r#"
[resource]
api_version = 2
name = "evt-a"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "AddEventHandler('playerJoining', function() end)\n\
             RegisterNetEvent('cta:chat:proximity', function() end)\n\
             local prefix = 'admin'\n\
             RegisterCommand(prefix .. '_kick', function() end, true)\n",
        )],
    );

    write_resource(
        &root,
        "evt-b",
        r#"
[resource]
api_version = 2
name = "evt-b"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["server.js"]
"#,
        &[(
            "server.js",
            "AddEventHandler('playerJoining', () => {});\n\
             RegisterNetEvent('cta:chat:proximity', () => {});\n\
             const ns = 'shop';\n\
             RegisterServerCallback(`${ns}:buy`, () => true);\n",
        )],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    assert_eq!(report.error_count(), 0);
    assert_eq!(report.unknown_count(), 2);
    assert_eq!(report.shared_events.len(), 2);

    let relaxed = ConflictsCliOptions::default();
    assert_eq!(
        evaluate_conflicts_exit_code(&report, &relaxed),
        ConflictExitCode::Clean
    );
    let strict = ConflictsCliOptions {
        strict_unknown: true,
        ..Default::default()
    };
    assert_eq!(
        evaluate_conflicts_exit_code(&report, &strict),
        ConflictExitCode::StrictPolicyFailed
    );

    let human = report.format_human(true);
    assert!(human.contains("Legitimate shared event listeners"));
    assert!(human.contains("playerJoining"));
    assert!(human.contains("[UNKNOWN]"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn harness_only_registers_commands_from_resources_it_starts() {
    let root = unique_tmp_dir("inactive_provider");
    for name in ["active-core", "other-core"] {
        write_resource(
            &root,
            name,
            &format!(
                r#"
[resource]
api_version = 2
name = "{name}"
version = "1.0.0"
[scripts]
server = ["server.lua"]
"#
            ),
            &[("server.lua", "RegisterCommand('job', function() end, false)\n")],
        );
    }

    let target = root.join("active-core");
    let report = run_resource_tests(&target, Some(&root)).expect("other-core is not started");
    assert!(!report.conflict_report.has_conflicts());
    let full = run_conflicts_check(&target, Some(&root)).expect("explicit collection scan");
    assert!(full.has_conflicts(), "both providers still conflict when scanned together");
    fs::remove_dir_all(&root).expect("cleanup");
}

#[test]
fn harness_checks_optional_exports_without_starting_the_provider() {
    let root = unique_tmp_dir("optional_provider");
    let provider = write_resource(
        &root,
        "extras",
        "[resource]\napi_version=2\nname='extras'\nversion='1.0.0'\n[scripts]\nserver=['server.lua']\n",
        &[("server.lua", "exports('lookup', function() return 42 end)\nerror('not a dependency')\n")],
    );
    let target = write_resource(
        &root,
        "consumer",
        "[resource]\napi_version=2\nname='consumer'\nversion='1.0.0'\n[scripts]\nserver=['server.lua']\n",
        &[("server.lua", "function optionalLookup() return exports.extras:lookup() end\n")],
    );
    run_resource_tests(&target, Some(&root)).expect("optional provider remains discoverable");
    fs::write(provider.join("server.lua"), "return 42\n").unwrap();
    let err = run_resource_tests(&target, Some(&root)).expect_err("missing export");
    assert!(err.contains("AM-CONF-007"), "{err}");
    fs::remove_dir_all(&root).expect("cleanup");
}

#[test]
fn validate_and_harness_fail_on_confirmed_conflicts() {
    let root = unique_tmp_dir("validate_harness_integration");

    let dep_dir = write_resource(
        &root,
        "base-dep",
        r#"
[resource]
api_version = 2
name = "base-dep"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[("server.lua", "RegisterCommand('clash', function() end, false)\n")],
    );
    let _ = dep_dir;

    let child_dir = write_resource(
        &root,
        "child-res",
        r#"
[resource]
api_version = 2
name = "child-res"
version = "1.0.0"
dependencies = ["base-dep"]

[scripts]
server = ["server.lua"]
"#,
        &[("server.lua", "RegisterCommand('clash', function() end, false)\n")],
    );

    // 1. validate_path must report the conflict error.
    let val = validate_path(&root, None).expect("validate_path");
    assert!(!val.is_ok(), "validate_path must fail on duplicate command");
    assert!(
        val.errors.iter().any(|e| e.contains("AM-CONF-004")),
        "expected AM-CONF-004 in validate errors, got: {:?}",
        val.errors
    );
    assert_eq!(val.conflict_report.error_count(), 1);

    // 2. run_resource_tests must fail conflict preflight before booting VMs.
    let err = run_resource_tests(&child_dir, Some(&root))
        .expect_err("harness must reject conflicting resource closure");
    assert!(
        err.contains("resource conflict preflight failed") && err.contains("AM-CONF-004"),
        "unexpected harness error: {err}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_binary_conflicts_subcommand_json_and_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_americasm-cli");
    let root = unique_tmp_dir("cli_bin");

    // Clean directory -> exit 0.
    let clean = root.join("clean");
    write_resource(
        &clean,
        "solo",
        r#"
[resource]
api_version = 2
name = "solo"
version = "1.0.0"

[scripts]
server = ["s.lua"]
"#,
        &[("s.lua", "RegisterCommand('unique_solo', function() end, false)\n")],
    );
    let out_clean = Command::new(bin)
        .args(["conflicts", clean.to_str().unwrap(), "--json"])
        .output()
        .expect("run americasm-cli conflicts clean");
    assert_eq!(out_clean.status.code(), Some(0));
    let json_clean = String::from_utf8(out_clean.stdout).expect("utf8");
    assert!(json_clean.contains("\"schema_version\":1"));
    assert!(json_clean.contains("\"errors\":0"));

    // Conflict directory -> exit 2.
    let bad = root.join("bad");
    write_resource(
        &bad,
        "c1",
        "[resource]\napi_version = 2\nname = \"c1\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
        &[("s.lua", "RegisterCommand('dup', function() end, false)\n")],
    );
    write_resource(
        &bad,
        "c2",
        "[resource]\napi_version = 2\nname = \"c2\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
        &[("s.lua", "RegisterCommand('dup', function() end, false)\n")],
    );
    let out_bad = Command::new(bin)
        .args(["conflicts", bad.to_str().unwrap(), "--json"])
        .output()
        .expect("run americasm-cli conflicts bad");
    assert_eq!(out_bad.status.code(), Some(2));
    let json_bad = String::from_utf8(out_bad.stdout).expect("utf8");
    assert!(json_bad.contains("\"AM-CONF-004\""));
    assert!(json_bad.contains("\"errors\":1"));

    // Dynamic unknown directory -> exit 0 normally, exit 3 with --strict-unknown.
    let dyn_dir = root.join("dyn");
    write_resource(
        &dyn_dir,
        "dyn1",
        "[resource]\napi_version = 2\nname = \"dyn1\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
        &[("s.lua", "local x = 'k'\nRegisterCommand(x, function() end, false)\n")],
    );
    let out_dyn_ok = Command::new(bin)
        .args(["conflicts", dyn_dir.to_str().unwrap()])
        .output()
        .expect("run americasm-cli conflicts dyn");
    assert_eq!(out_dyn_ok.status.code(), Some(0));
    let out_dyn_strict = Command::new(bin)
        .args(["conflicts", dyn_dir.to_str().unwrap(), "--strict-unknown"])
        .output()
        .expect("run americasm-cli conflicts dyn strict");
    assert_eq!(out_dyn_strict.status.code(), Some(3));

    // Missing path -> exit 1 (operational error).
    let missing = root.join("does-not-exist");
    let out_missing = Command::new(bin)
        .args(["conflicts", missing.to_str().unwrap()])
        .output()
        .expect("run americasm-cli conflicts missing");
    assert_eq!(out_missing.status.code(), Some(1));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_conflicts_rejects_missing_or_unreadable_inputs() {
    let root = unique_tmp_dir("io_errors");
    let dir = write_resource(
        &root,
        "solo",
        "[resource]\napi_version = 2\nname = \"solo\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"main.lua\"]\n",
        &[("main.lua", "print('ok')")],
    );
    let check = |file: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
            .arg("conflicts")
            .arg(&dir)
            .arg("--json")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{file}: {out:?}");
        assert!(err.contains(file), "{err}");
    };
    fs::remove_file(dir.join("main.lua")).unwrap();
    check("main.lua");
    fs::write(dir.join("main.lua"), [0xff]).unwrap();
    check("main.lua");
    fs::write(dir.join("resource.toml"), [0xff]).unwrap();
    check("resource.toml");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cli_conflicts_accepts_bare_relative_resource_and_checks_explicit_pool() {
    let root = unique_tmp_dir("relative");
    let dir = write_resource(
        &root,
        "solo",
        "[resource]\napi_version = 2\nname = \"solo\"\nversion = \"1.0.0\"\n",
        &[],
    );
    let out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .current_dir(&root)
        .args(["conflicts", "solo"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .arg("conflicts")
        .arg(&dir)
        .arg("--resources-dir")
        .arg(root.join("absent-pool"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("absent-pool"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundled_workspace_resources_have_zero_conflicts_and_detect_shared_events() {
    let bundled = workspace_resources_dir();
    let report = run_conflicts_check(&bundled, None).expect("scan bundled resources");
    assert_eq!(
        report.error_count(),
        0,
        "bundled resources should have 0 conflict errors, got:\n{}",
        report.format_human(false)
    );
    assert!(
        report.resources_scanned >= 19,
        "expected >= 19 bundled resources scanned, got {}",
        report.resources_scanned
    );
    assert!(
        !report.shared_events.is_empty(),
        "expected legitimate shared events (e.g. playerJoining) across bundled resources"
    );
}

#[test]
fn single_resource_scan_detects_nui_loadscreen_and_layer_conflicts_against_pool() {
    let root = unique_tmp_dir("single_nui_pool");
    let pool = root.join("pool");

    write_resource(
        &pool,
        "pool-loading",
        r#"
[resource]
api_version = 2
name = "pool-loading"
version = "1.0.0"

[nui]
page = "ui/load.html"
loadscreen = "ui/load.html"
layer = "loading"
"#,
        &[("ui/load.html", "<!doctype html><html><body>Pool</body></html>")],
    );

    write_resource(
        &pool,
        "pool-chat",
        r#"
[resource]
api_version = 2
name = "pool-chat"
version = "1.0.0"

[nui]
page = "ui/chat.html"
layer = "chat"
"#,
        &[("ui/chat.html", "<!doctype html><html><body>Chat</body></html>")],
    );

    let target_loading = write_resource(
        &root,
        "my-loading",
        r#"
[resource]
api_version = 2
name = "my-loading"
version = "1.0.0"

[nui]
page = "ui/index.html"
loadscreen = "ui/index.html"
layer = "loading"
"#,
        &[("ui/index.html", "<!doctype html><html><body>Mine</body></html>")],
    );

    let target_chat = write_resource(
        &root,
        "my-chat",
        r#"
[resource]
api_version = 2
name = "my-chat"
version = "1.0.0"

[nui]
page = "ui/chat.html"
layer = "chat"
"#,
        &[("ui/chat.html", "<!doctype html><html><body>MyChat</body></html>")],
    );

    // Standalone single-resource `conflicts` against `--resources-dir pool` must catch both loadscreen & loading layer.
    let rep_load = run_conflicts_check(&target_loading, Some(&pool)).expect("conflicts check");
    assert!(
        rep_load
            .diagnostics
            .iter()
            .any(|d| d.kind == ConflictKind::NuiRegistrationConflict && d.identifier == "nui:loadscreen"),
        "expected nui:loadscreen conflict against pool, got {:?}",
        rep_load.diagnostics
    );
    assert!(
        rep_load
            .diagnostics
            .iter()
            .any(|d| d.kind == ConflictKind::NuiRegistrationConflict && d.identifier == "nui:layer:loading"),
        "expected nui:layer:loading conflict against pool, got {:?}",
        rep_load.diagnostics
    );

    // `validate_path` on a single resource must also catch the pool conflict.
    let val_load = validate_path(&target_loading, Some(&pool)).expect("validate_path");
    assert!(!val_load.is_ok(), "validate_path must fail on pool loadscreen collision");

    // Chat exclusive layer collision against pool must also be caught.
    let rep_chat = run_conflicts_check(&target_chat, Some(&pool)).expect("conflicts chat");
    assert!(
        rep_chat
            .diagnostics
            .iter()
            .any(|d| d.kind == ConflictKind::NuiRegistrationConflict && d.identifier == "nui:layer:chat"),
        "expected nui:layer:chat conflict against pool, got {:?}",
        rep_chat.diagnostics
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn member_access_exports_and_method_calls_do_not_false_positive() {
    let root = unique_tmp_dir("member_access_guard");

    write_resource(
        &root,
        "js-module",
        r#"
[resource]
api_version = 2
name = "js-module"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["server.js"]
"#,
        &[(
            "server.js",
            "const module = { exports: { helper: { run() {} } } };\n\
             module.exports['helper'].run();\n\
             const obj = { exports() {} };\n\
             obj.exports('not_a_global', () => {});\n\
             function getObj() { return { exports: { a: { b() {} } }, RegisterCommand() {} }; }\n\
             getObj().exports.a.b();\n\
             getObj().RegisterCommand('shared_cmd', () => {});\n\
             const arr = [{ RegisterCommand() {} }];\n\
             arr[0].RegisterCommand('shared_cmd', () => {});\n\
             /* unterminated block comment at EOF should not leak last char x",
        )],
    );

    write_resource(
        &root,
        "lua-real",
        r#"
[resource]
api_version = 2
name = "lua-real"
version = "1.0.0"

[scripts]
server = ["server.lua"]
client = ["client.lua"]
"#,
        &[
            (
                "server.lua",
                "RegisterCommand('shared_cmd', function() end, false)\n\
                 local helper = { RegisterCommand = function() end }\n\
                 helper:RegisterCommand('shared_cmd', function() end)\n",
            ),
            (
                "client.lua",
                "RegisterNUICallback({'list_cb'}, function(_, cb) cb({}) end)\n",
            ),
        ],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    assert_eq!(
        report.error_count(),
        0,
        "member accesses must not trigger false-positive errors: {:?}",
        report.diagnostics
    );
    assert_eq!(
        report.unknown_count(),
        1,
        "expected exactly 1 UNKNOWN for RegisterNUICallback literal list, got: {:?}",
        report.diagnostics
    );
    assert!(
        report.diagnostics[0].identifier.starts_with("RegisterNUICallback@lua-real/client.lua:1")
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_client_export_points_to_client_exports_manifest_line() {
    let root = unique_tmp_dir("client_export_line");

    write_resource(
        &root,
        "provider",
        r#"[resource]
api_version = 2
name = "provider"
version = "1.0.0"

[exports]
server = [{ name = "SrvFn", params = [], returns = "boolean" }]
client = [{ name = "CliFn", params = [], returns = "boolean" }]
"#,
        &[],
    );

    write_resource(
        &root,
        "caller",
        r#"[resource]
api_version = 2
name = "caller"
version = "1.0.0"
dependencies = ["provider"]

[scripts]
client = ["client.lua"]
"#,
        &[("client.lua", "exports['provider']:MissingClientFn()\n")],
    );

    let report = run_conflicts_check(&root, None).expect("conflicts check");
    let diag = report
        .diagnostics
        .iter()
        .find(|d| d.kind == ConflictKind::MissingExport)
        .expect("missing client export diagnostic");
    let provider_owner = diag
        .owners
        .iter()
        .find(|o| o.resource == "provider")
        .expect("provider owner");
    assert_eq!(
        provider_owner.line, 8,
        "client-side missing export should point to [exports].client line (8)"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn harness_resolves_transitive_provider_aliases_from_the_discovered_pool() {
    let root = unique_tmp_dir("provider_aliases");
    let resource = |name: &str, declarations: &str| {
        let manifest = format!("[resource]\nname = '{name}'\nversion = '1.0.0'\n{declarations}\n");
        write_resource(&root, name, &manifest, &[])
    };
    let target = resource("probe-app", "dependencies = ['probe-middle']");
    resource("probe-middle", "dependencies = ['probe-require']");
    let missing = run_resource_tests(&target, Some(&root)).unwrap_err();
    assert!(missing.contains("missing") && missing.contains("'probe-require'"), "{missing}");

    resource("probe-cfxlua", "provides = ['probe-require']");
    let report = run_resource_tests(&target, Some(&root)).expect("unique provider");
    assert_eq!(report.loaded_resources, ["probe-cfxlua", "probe-middle", "probe-app"]);

    resource("probe-other", "provides = ['probe-require']");
    let ambiguous = run_resource_tests(&target, Some(&root)).unwrap_err();
    assert!(ambiguous.contains("multiple providers for 'probe-require'"), "{ambiguous}");

    resource("probe-require", "");
    let report = run_resource_tests(&target, Some(&root)).expect("real resource wins");
    assert_eq!(report.loaded_resources, ["probe-require", "probe-middle", "probe-app"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn guarded_optional_exports_emit_warning_only_when_not_in_dependencies() {
    let root = unique_tmp_dir("guarded_optional");

    write_resource(
        &root,
        "hard-dep",
        r#"
[resource]
api_version = 2
name = "hard-dep"
version = "1.0.0"

[exports]
server = [{ name = "Present", params = [], returns = "boolean" }]
"#,
        &[],
    );

    write_resource(
        &root,
        "opt-present",
        r#"
[resource]
api_version = 2
name = "opt-present"
version = "1.0.0"

[exports]
client = [{ name = "Defined", params = [], returns = "boolean" }]
"#,
        &[],
    );

    // Consumer 1: all missing/unexported calls are explicitly guarded and not in dependencies.
    write_resource(
        &root,
        "clean-consumer",
        r#"
[resource]
api_version = 2
name = "clean-consumer"
version = "1.0.0"
dependencies = ["hard-dep"]

[scripts]
server = ["s_pcall.lua", "s_cfg.lua"]
client = ["c_cfg.lua", "c_state.lua"]
"#,
        &[
            (
                "s_pcall.lua",
                "local ok, inv = pcall(function() return exports.opt_missing:Inventory() end)\n\
                 if GetResourceState('opt_prison') == 'started' then\n\
                     exports.opt_prison:JailPlayer(1, 5)\n\
                 end\n\
                 local x = exports['hard-dep']:Present()\n",
            ),
            (
                "s_cfg.lua",
                "if Config.CustomInventory ~= 'ox' then return end\n\
                 exports.opt_missing:SetPlayerInventory(1)\n",
            ),
            (
                "c_cfg.lua",
                "if not Config.UseTarget then return end\n\
                 function AddZone() exports['opt-present']:AddBoxZone({}) end\n",
            ),
            (
                "c_state.lua",
                "function RunProgress()\n\
                     if GetResourceState('progressbar') ~= 'started' then error('missing') end\n\
                     exports['progressbar']:Progress({})\n\
                 end\n\
                 if config.useTarget then\n\
                     CreateThread(function()\n\
                         exports['opt-present']:AddLocalEntity(1, {})\n\
                     end)\n\
                 end\n",
            ),
        ],
    );

    let clean_report = run_conflicts_check(&root.join("clean-consumer"), Some(&root))
        .expect("clean-consumer conflict check");
    assert_eq!(
        clean_report.error_count(),
        0,
        "guarded optional exports outside dependencies must not emit ERRORs: {:?}",
        clean_report.diagnostics
    );
    assert!(
        clean_report.warning_count() >= 6,
        "guarded optional missing exports should still surface as WARNINGs: {:?}",
        clean_report.diagnostics
    );
    assert!(
        clean_report
            .diagnostics
            .iter()
            .all(|d| d.kind != ConflictKind::MissingExport || d.severity == ConflictSeverity::Warning),
        "all MissingExport diagnostics for clean-consumer should be Warning: {:?}",
        clean_report.diagnostics
    );

    // Consumer 2: hard-dep + unguarded + inverted/mismatched guards MUST remain ERRORs.
    write_resource(
        &root,
        "strict-consumer",
        r#"
[resource]
api_version = 2
name = "strict-consumer"
version = "1.0.0"
dependencies = ["hard-dep"]

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "local ok = pcall(function() return exports['hard-dep']:MissingHard() end)\n\
             if type == 'house' and not exports['qb-houses']:hasKey(1, Config.Houses) then end\n\
             if GetResourceState('inv-res') == 'started' then return end\n\
             exports['inv-res']:AfterPositiveReturn()\n\
             if GetResourceState('other-res') == 'started' then\n\
                 exports['wrong-res']:Mismatch()\n\
             end\n",
        )],
    );

    let strict_report = run_conflicts_check(&root.join("strict-consumer"), Some(&root))
        .expect("strict-consumer conflict check");
    let strict_errors: BTreeSet<&str> = strict_report
        .diagnostics
        .iter()
        .filter(|d| d.severity == ConflictSeverity::Error && d.kind == ConflictKind::MissingExport)
        .map(|d| d.identifier.as_str())
        .collect();
    assert!(strict_errors.contains("hard-dep:MissingHard"), "{strict_errors:?}");
    assert!(strict_errors.contains("qb-houses:hasKey"), "{strict_errors:?}");
    assert!(strict_errors.contains("inv-res:AfterPositiveReturn"), "{strict_errors:?}");
    assert!(strict_errors.contains("wrong-res:Mismatch"), "{strict_errors:?}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn optional_export_guards_handle_neq_and_repeat_blocks_without_leaking() {
    let root = unique_tmp_dir("optional_export_neq_repeat");

    write_resource(
        &root,
        "neq-clean",
        r#"
[resource]
api_version = 2
name = "neq-clean"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "if GetResourceState('opt-neq') ~= 'missing' then\n\
                 exports['opt-neq']:Add()\n\
             end\n\
             if Config.UseTarget ~= false then\n\
                 exports['opt-cfg']:Add()\n\
             end\n\
             if Config.UseTarget ~= nil then\n\
                 exports['opt-cfg-nil']:Add()\n\
             end\n\
             function early_neq_guard()\n\
                 if GetResourceState('opt-early') == 'missing' then return end\n\
                 exports['opt-early']:Run()\n\
             end\n",
        )],
    );

    let clean_report = run_conflicts_check(&root.join("neq-clean"), Some(&root))
        .expect("neq-clean conflict check");
    assert_eq!(
        clean_report.error_count(),
        0,
        "positive ~= guards must not emit ERRORs: {:?}",
        clean_report.diagnostics
    );

    write_resource(
        &root,
        "neq-strict",
        r#"
[resource]
api_version = 2
name = "neq-strict"
version = "1.0.0"

[scripts]
server = ["server.lua"]
"#,
        &[(
            "server.lua",
            "function early_inv()\n\
                 if GetResourceState('inv-neq') ~= 'missing' then return end\n\
                 exports['inv-neq']:AfterPresentReturn()\n\
             end\n\
             function repeat_leak()\n\
                 repeat\n\
                     if not Config.X then return end\n\
                 until true\n\
             end\n\
             exports['after-repeat']:Unguarded()\n",
        )],
    );

    let strict_report = run_conflicts_check(&root.join("neq-strict"), Some(&root))
        .expect("neq-strict conflict check");
    let strict_errors: BTreeSet<&str> = strict_report
        .diagnostics
        .iter()
        .filter(|d| d.severity == ConflictSeverity::Error && d.kind == ConflictKind::MissingExport)
        .map(|d| d.identifier.as_str())
        .collect();
    assert!(
        strict_errors.contains("inv-neq:AfterPresentReturn"),
        "expected inverted ~= 'missing' early return to stay ERROR: {strict_errors:?}"
    );
    assert!(
        strict_errors.contains("after-repeat:Unguarded"),
        "expected repeat-block guard not to leak to file scope: {strict_errors:?}"
    );

    let _ = fs::remove_dir_all(&root);
}

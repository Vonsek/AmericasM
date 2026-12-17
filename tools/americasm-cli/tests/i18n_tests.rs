//! Comprehensive integration tests for F17: Resource Translation Toolkit.
//!
//! Covers:
//! - CLI binary subcommands: `americasm-cli i18n check|extract|template`
//! - Missing translations, placeholder validation (`{name}`, `%{name}`, `{0}`, `%s`, `%1$s`),
//!   malformed placeholders, fallback chains, static unused-key detection + dynamic-site honesty
//! - Translator template generation with exact `file:line` references + flat catalog export
//! - Resource-specific namespaces, per-player language preferences, UTF-8/Unicode correctness
//! - Live Lua 5.4 sandbox execution of `resources/americasm-lib/shared/locale.lua`
//! - Strict CSP / zero-XSS audit on `resources/americasm-lib/shared/locale.js` and 100% English core UI guardrail

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use americasm_cli::{run_i18n_check, run_i18n_extract, run_i18n_template};
use americasm_resources::locale::I18nDiagnosticKind;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let n = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_i18n_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn write_sample_resource(root: &Path, name: &str) -> PathBuf {
    let res_dir = root.join(name);
    fs::create_dir_all(res_dir.join("locales")).unwrap();
    fs::create_dir_all(res_dir.join("server")).unwrap();
    fs::create_dir_all(res_dir.join("client")).unwrap();

    fs::write(
        res_dir.join("resource.toml"),
        format!(
            "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"server/shop.lua\"]\nclient = [\"client/ui.js\"]\n"
        ),
    )
    .unwrap();

    fs::write(
        res_dir.join("locales/en.json"),
        r#"{
  "shop": {
    "welcome": "Welcome to {shop_name}, {player}!",
    "receipt": "Paid %s for %d item(s) at slot {0}.",
    "farewell": "See you soon!"
  },
  "unused": {
    "legacy_banner": "Old unused string"
  }
}
"#,
    )
    .unwrap();

    fs::write(
        res_dir.join("locales/pt-BR.json"),
        r#"{
  "shop": {
    "welcome": "Bem-vindo à {shop_name}, {player}! 🎉",
    "receipt": "Pago %s por %d item(ns) no espaço {0}.",
    "farewell": "Até logo, José — 日本語!"
  },
  "unused": {
    "legacy_banner": "Texto antigo não usado"
  }
}
"#,
    )
    .unwrap();

    fs::write(
        res_dir.join("server/shop.lua"),
        r#"-- Commented out call should never be extracted:
-- lib.locale.t("shop.commented")
local function greet(src, playerName)
    local msg = lib.locale.tFor(src, "shop.welcome", { shop_name = "Harbor Market", player = playerName })
    local rec = lib.locale.t("shop.receipt", { "$25", 2 })
    return msg .. " " .. rec
end
"#,
    )
    .unwrap();

    fs::write(
        res_dir.join("client/ui.js"),
        r#"// Commented: locale.t("shop.fake")
function showBye() {
  return locale.t("shop.farewell");
}
"#,
    )
    .unwrap();

    res_dir
}

#[test]
fn cli_i18n_check_extract_and_template_end_to_end() {
    let tmp = temp_dir("e2e");
    let res_dir = write_sample_resource(&tmp, "harbor-shop");

    // 1. Library check: 0 errors, 1 unused-key warning (`unused.legacy_banner`).
    let summary = run_i18n_check(&res_dir, Some("en")).expect("run_i18n_check");
    assert_eq!(summary.total_errors(), 0);
    assert_eq!(summary.total_warnings(), 1);
    assert!(summary.passed(false));
    assert!(!summary.passed(true));
    assert_eq!(
        summary.reports[0].diagnostics[0].kind,
        I18nDiagnosticKind::UnusedKey
    );
    assert_eq!(
        summary.reports[0].diagnostics[0].key.as_deref(),
        Some("unused.legacy_banner")
    );

    // 2. CLI binary `i18n check` passes non-strict and fails `--strict` due to unused key.
    let bin = env!("CARGO_BIN_EXE_americasm-cli");
    let out_ok = Command::new(bin)
        .args(["i18n", "check", res_dir.to_str().unwrap(), "--json"])
        .output()
        .expect("run americasm-cli i18n check");
    assert!(
        out_ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let json_stdout = String::from_utf8_lossy(&out_ok.stdout);
    assert!(json_stdout.contains(r#""total_errors":0"#));
    assert!(json_stdout.contains(r#""unused_key""#));

    let out_strict = Command::new(bin)
        .args(["i18n", "check", res_dir.to_str().unwrap(), "--strict"])
        .output()
        .expect("run americasm-cli i18n check --strict");
    assert!(!out_strict.status.success());

    // 3. CLI binary `i18n extract` captures exact file:line across Lua & JS and ignores comments.
    let (res_name, extracted) = run_i18n_extract(&res_dir).expect("extract");
    assert_eq!(res_name, "harbor-shop");
    assert_eq!(extracted.files_scanned, 2);
    assert!(!extracted.keys.contains_key("shop.commented"));
    assert!(!extracted.keys.contains_key("shop.fake"));
    assert_eq!(extracted.keys["shop.welcome"][0].file, "server/shop.lua");
    assert_eq!(extracted.keys["shop.welcome"][0].line, 4);
    assert_eq!(extracted.keys["shop.receipt"][0].line, 5);
    assert_eq!(extracted.keys["shop.farewell"][0].file, "client/ui.js");
    assert_eq!(extracted.keys["shop.farewell"][0].line, 3);

    let extract_out = tmp.join("extracted.json");
    let cli_extract = Command::new(bin)
        .args([
            "i18n",
            "extract",
            res_dir.to_str().unwrap(),
            "--out",
            extract_out.to_str().unwrap(),
        ])
        .output()
        .expect("run americasm-cli i18n extract");
    assert!(cli_extract.status.success());
    let extract_text = fs::read_to_string(&extract_out).unwrap();
    assert!(extract_text.contains("server/shop.lua:4"));
    assert!(extract_text.contains("client/ui.js:3"));

    // 4. CLI binary `i18n template` emits source_text, placeholders, file:line refs, and merges existing pt-BR.
    let tpl_out = tmp.join("pt-BR.template.json");
    let cli_tpl = Command::new(bin)
        .args([
            "i18n",
            "template",
            res_dir.to_str().unwrap(),
            "--lang",
            "pt-BR",
            "--out",
            tpl_out.to_str().unwrap(),
        ])
        .output()
        .expect("run americasm-cli i18n template");
    assert!(cli_tpl.status.success());
    let tpl_text = fs::read_to_string(&tpl_out).unwrap();
    assert!(tpl_text.contains(r#""target_locale": "pt-BR""#));
    assert!(tpl_text.contains(r#""server/shop.lua:4""#));
    assert!(tpl_text.contains(r#""{shop_name}""#));
    assert!(tpl_text.contains("Bem-vindo à {shop_name}, {player}! 🎉"));

    // Also verify `--flat` runtime catalog generation for a brand-new locale (`es-MX`).
    let (es_tpl, es_flat) = run_i18n_template(&res_dir, "es_mx", Some("en"), true, None).unwrap();
    assert_eq!(es_tpl.target_locale, "es-MX");
    assert!(es_flat.contains(r#""shop.welcome": """#));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn detects_missing_translations_placeholder_mismatches_dynamic_sites_and_invalid_utf8() {
    let tmp = temp_dir("errors");
    let res_dir = write_sample_resource(&tmp, "broken-shop");

    // Break fr.json: missing `shop.farewell`, wrong named placeholder `{user}`, wrong printf `%s` vs `%d`.
    fs::write(
        res_dir.join("locales/fr.json"),
        r#"{
  "shop": {
    "welcome": "Bienvenue à {shop_name}, {user}!",
    "receipt": "Payé %s pour %s article(s) au slot {0}."
  },
  "unused": {
    "legacy_banner": ""
  }
}
"#,
    )
    .unwrap();

    // Add a missing-in-base key + a dynamic key call site in Lua.
    fs::write(
        res_dir.join("server/shop.lua"),
        r#"local a = lib.locale.t("shop.welcome", { shop_name = "A", player = "B" })
local b = lib.locale.t("shop.receipt", { "$1", 1 })
local c = lib.locale.t("shop.missing_in_en")
local d = lib.locale.t("shop." .. kind)
"#,
    )
    .unwrap();

    let summary = run_i18n_check(&res_dir, Some("en")).expect("check broken-shop");
    assert!(!summary.passed(false));
    let diags = &summary.reports[0].diagnostics;

    assert!(
        diags
            .iter()
            .any(|d| d.kind == I18nDiagnosticKind::MissingInBase
                && d.key.as_deref() == Some("shop.missing_in_en"))
    );
    assert!(
        diags
            .iter()
            .any(|d| d.kind == I18nDiagnosticKind::MissingTranslation
                && d.locale.as_deref() == Some("fr")
                && d.key.as_deref() == Some("shop.farewell"))
    );
    assert!(
        diags
            .iter()
            .any(|d| d.kind == I18nDiagnosticKind::PlaceholderMismatch
                && d.locale.as_deref() == Some("fr")
                && d.key.as_deref() == Some("shop.welcome"))
    );
    assert!(
        diags
            .iter()
            .any(|d| d.kind == I18nDiagnosticKind::PlaceholderMismatch
                && d.locale.as_deref() == Some("fr")
                && d.key.as_deref() == Some("shop.receipt"))
    );
    assert!(diags.iter().any(
        |d| d.kind == I18nDiagnosticKind::EmptyTranslation && d.locale.as_deref() == Some("fr")
    ));
    assert!(
        diags
            .iter()
            .any(|d| d.kind == I18nDiagnosticKind::DynamicKeyUsage)
    );

    // Invalid UTF-8 bytes in a locale file must be rejected cleanly with LocaleError::InvalidUtf8.
    fs::write(res_dir.join("locales/de.json"), [0xff, 0xfe, 0x00]).unwrap();
    let err = run_i18n_check(&res_dir, Some("en")).unwrap_err();
    assert!(err.contains("UTF-8"), "expected UTF-8 error, got: {err}");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn lua_locale_api_runs_inside_real_americasm_lua_sandbox() {
    use americasm_script_lua::sandbox::{LuaSandboxConfig, create_sandboxed_vm};

    let root = repo_root();
    let init_src = fs::read_to_string(root.join("resources/americasm-lib/init.lua")).unwrap();
    let locale_src =
        fs::read_to_string(root.join("resources/americasm-lib/shared/locale.lua")).unwrap();

    let (lua, _watchdog) = create_sandboxed_vm(LuaSandboxConfig::default()).expect("sandboxed lua");
    lua.globals()
        .set(
            "GetCurrentResourceName",
            lua.create_function(|_, ()| Ok("my-shop".to_owned()))
                .unwrap(),
        )
        .unwrap();

    // Load init.lua FIRST, then shared/locale.lua (matching resource.toml order!)
    lua.load(&init_src)
        .set_name("init.lua")
        .exec()
        .expect("exec init.lua");
    lua.load(&locale_src)
        .set_name("shared/locale.lua")
        .exec()
        .expect("exec shared/locale.lua");

    let verify_script = r#"
        assert(type(lib) == "table" and lib.__americasm_v2 == true, "lib missing")
        assert(type(lib.locale) == "table", "lib.locale missing")

        -- Register isolated namespaces
        assert(lib.locale.register("my-shop", "en", {
            shop = {
                welcome = "Welcome {name}! Paid %s for {0} ({{ok}}, 100%%)",
                only_en = "English fallback text",
            }
        }))
        assert(lib.locale.loadJson("my-shop", "pt", '{"shop":{"welcome":"Bem-vindo {name}! Pago %s por {0} \\uD83C\\uDF89"}}'))
        assert(lib.locale.register("my-jobs", "pt-BR", {
            shop = { welcome = "Jobs namespace {name}" }
        }))

        -- Per-player language preference + BCP-47 fallback chain (pt-BR -> pt -> en)
        local ok, norm = lib.locale.setPlayerLanguage(42, "pt_br")
        assert(ok == true and norm == "pt-BR")
        assert(lib.locale.getPlayerLanguage(42) == "pt-BR")

        local ptOut = lib.locale.tFor(42, "shop.welcome", { "$10", name = "José 日本語" })
        assert(ptOut == "Bem-vindo José 日本語! Pago $10 por $10 🎉", "unexpected ptOut: " .. ptOut)

        -- Falls back all the way to en when missing in pt-BR and pt
        assert(lib.locale.tFor(42, "shop.only_en") == "English fallback text")

        -- Namespace isolation + cross-namespace lookup (`my-jobs:shop.welcome`)
        assert(lib.locale.tFor(42, "my-jobs:shop.welcome", { name = "Kai" }) == "Jobs namespace Kai")

        -- Explicit positional printf (`%2$s` / `%1$s`) + QBCore compat `%{name}`
        assert(lib.locale.format("%2$s bought %1$s for %{buyer}", { "Water", "Alice", buyer = "Bob" }) == "Alice bought Water for Bob")

        -- Missing key detection
        local missing = lib.locale.missingKeys("my-shop", "pt", "en")
        assert(#missing == 1 and missing[1] == "shop.only_en")

        -- Clear player language -> reverts to default "en"
        lib.locale.clearPlayerLanguage(42)
        assert(lib.locale.getPlayerLanguage(42) == "en")
        local enOut = lib.locale.tFor(42, "shop.welcome", { "$10", name = "Kai" })
        assert(enOut == "Welcome Kai! Paid $10 for $10 ({ok}, 100%)", "unexpected enOut: " .. enOut)

        -- Strict tag parity with Rust/JS: reject empty/leading/trailing/double separators
        assert(lib.locale.normalizeTag("en--US") == nil)
        assert(lib.locale.normalizeTag("-en") == nil)
        assert(lib.locale.normalizeTag("en-") == nil)
        assert(lib.locale.normalizeTag("pt__BR") == nil)

        -- Strict JSON decoder parity: reject trailing garbage, unpaired surrogates, bad hex, control chars
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a":"b"} GARBAGE')) == false)
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a":"\\uD800"}')) == false)
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a":"\\uDC00"}')) == false)
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a":"\\u +01"}')) == false)
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a":"bad\nnewline"}')) == false)

        -- Strict duplicate key rejection in Lua loadJson & register
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a":"1","a":"2"}')) == false)
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"shop":{"a":"1"},"shop":{"b":"2"}}')) == false)
        assert(select(1, lib.locale.loadJson("my-shop", "de", '{"a.b":"1","a":{"b":"2"}}')) == false)
        return true
    "#;

    let result: bool = lua
        .load(verify_script)
        .set_name("verify_locale.lua")
        .eval()
        .expect("Lua sandbox locale verification must pass");
    assert!(result);
}

#[test]
fn js_locale_api_is_strict_csp_safe_and_parity_tested() {
    let root = repo_root();
    let js_path = root.join("resources/americasm-lib/shared/locale.js");
    let js_src = fs::read_to_string(&js_path).expect("read locale.js");

    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "eval(",
        "new Function",
        "document.write",
    ] {
        assert!(
            !js_src.contains(forbidden),
            "locale.js must not contain forbidden sink '{forbidden}'"
        );
    }

    // If Node.js is installed on this host, execute live parity assertions against locale.js!
    if let Ok(check) = Command::new("node").arg("--version").output()
        && check.status.success()
    {
        let script = format!(
            r#"
            const L = require({:?});
            const assert = require("node:assert/strict");
            assert.equal(L.normalizeTag("pt_br"), "pt-BR");
            assert.deepEqual(L.fallbackChain("pt-BR", ["es-MX"], "en"), ["pt-BR", "pt", "es-MX", "es", "en"]);
            assert.equal(L.register("my-shop", "en", {{ shop: {{ welcome: "Hello {{name}}! %s ({{ok}}, 100%%)", only_en: "EN only" }} }}), true);
            assert.equal(L.loadJson("my-shop", "pt", '{{"shop":{{"welcome":"Olá {{name}}! %s 🎉"}}}}'), true);
            assert.equal(L.register("my-jobs", "pt-BR", {{ shop: {{ welcome: "Emprego {{name}}" }} }}), true);
            assert.equal(L.setPlayerLanguage(7, "pt_br"), true);
            assert.equal(L.tFor(7, "shop.welcome", Object.assign(["$5"], {{ name: "José 日本語" }}), {{ namespace: "my-shop" }}), "Olá José 日本語! $5 🎉");
            assert.equal(L.tFor(7, "shop.only_en", null, {{ namespace: "my-shop" }}), "EN only");
            assert.equal(L.tFor(7, "my-jobs:shop.welcome", {{ name: "Kai" }}, {{ namespace: "my-shop" }}), "Emprego Kai");
            assert.equal(L.format("%2$s -> %1$s (%{{who}})", Object.assign(["A", "B"], {{ who: "Ana" }})), "B -> A (Ana)");
            assert.deepEqual(L.missingKeys("my-shop", "pt", "en"), ["shop.only_en"]);
            // Duplicate JSON keys and flattened key collisions must be rejected.
            assert.equal(L.loadJson("my-shop", "de", '{{"a":"1","a":"2"}}'), false);
            assert.equal(L.loadJson("my-shop", "de", '{{"shop":{{"a":"1"}},"shop":{{"b":"2"}}}}'), false);
            assert.equal(L.loadJson("my-shop", "de", '{{"a.b":"1","a":{{"b":"2"}}}}'), false);
            L.clearPlayerLanguage(7);
            assert.equal(L.getPlayerLanguage(7), "en");
            // Player reuse cleanup clears stale slot language.
            assert.equal(L.setPlayerLanguage(9, "pt-BR"), true);
            L.onPlayerReuse(9, 8);
            assert.equal(L.getPlayerLanguage(9), "en");
            "#,
            js_path.to_string_lossy()
        );
        let run = Command::new("node")
            .args(["-e", &script])
            .output()
            .expect("execute node locale.js parity test");
        assert!(
            run.status.success(),
            "node locale.js parity failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
fn core_americasm_product_ui_remains_strictly_english() {
    let root = repo_root();
    let webpanel_html = fs::read_to_string(root.join("apps/americasm-webpanel/web/index.html"))
        .expect("read webpanel index.html");
    let loading_html =
        fs::read_to_string(root.join("resources/americasm-loadingscreen/ui/loading.html"))
            .expect("read loading.html");
    assert!(webpanel_html.contains(r#"<html lang="en">"#));
    assert!(loading_html.contains(r#"<html lang="en">"#));
    assert!(
        !root.join("apps/americasm-webpanel/web/locales").exists(),
        "core webpanel UI must stay 100% English (no core localization catalogs)"
    );
    assert!(
        !root.join("apps/americasm-installer/locales").exists(),
        "core installer UI must stay 100% English (no core localization catalogs)"
    );
}

#[test]
fn complete_scans_cover_nested_categories_jsx_tsx_colon_calls_and_reject_oversized_scripts() {
    use americasm_resources::locale::MAX_LOCALE_FILE_BYTES;

    let tmp = temp_dir("complete_scans");
    let nested_dir = tmp.join("[jobs]").join("harbor-police");
    fs::create_dir_all(nested_dir.join("locales")).unwrap();
    fs::create_dir_all(nested_dir.join("server")).unwrap();
    fs::create_dir_all(nested_dir.join("ui")).unwrap();

    fs::write(
        nested_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"harbor-police\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        nested_dir.join("locales/en.json"),
        r#"{
  "dispatch": {
    "alert": "Unit {unit} responding",
    "panel_title": "Dispatch Board",
    "status_ok": "All clear"
  }
}
"#,
    )
    .unwrap();
    fs::write(
        nested_dir.join("server/main.lua"),
        r#"local msg = lib.locale:t("dispatch.alert", { unit = "10-4" })
"#,
    )
    .unwrap();
    fs::write(
        nested_dir.join("ui/Board.tsx"),
        r#"export function Board() { return AmericasMLocale.t("dispatch.panel_title"); }
"#,
    )
    .unwrap();
    fs::write(
        nested_dir.join("ui/Status.jsx"),
        r#"export const Status = () => locale.t("dispatch.status_ok");
"#,
    )
    .unwrap();

    // Scanning the parent collection directory must discover `[jobs]/harbor-police` recursively.
    let summary = run_i18n_check(&tmp, Some("en")).expect("recursive collection check");
    assert_eq!(summary.reports.len(), 1);
    assert_eq!(summary.reports[0].resource, "harbor-police");
    assert_eq!(summary.total_errors(), 0);
    assert_eq!(summary.total_warnings(), 0);
    assert!(summary.passed(true));

    // Oversized script files must NOT be silently skipped (must surface FileTooLarge error).
    let oversized = vec![b' '; (MAX_LOCALE_FILE_BYTES as usize) + 16];
    fs::write(nested_dir.join("server/huge.lua"), oversized).unwrap();
    let err = run_i18n_extract(&nested_dir).expect_err("oversized script must fail scan");
    assert!(
        err.contains("exceeds maximum size"),
        "expected size error, got: {err}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn duplicate_key_checks_reject_nested_object_flattened_and_duplicate_locale_files() {
    use americasm_resources::locale::{LocaleCatalog, LocaleError, ResourceLocaleSet};

    // 1. Duplicate nested object key with distinct children must be rejected (never silently merged).
    let dup_nested = r#"{"shop":{"a":"1"},"shop":{"b":"2"}}"#;
    assert!(matches!(
        LocaleCatalog::from_json_str("en", dup_nested, "en.json"),
        Err(LocaleError::DuplicateKey { ref key, .. }) if key == "shop"
    ));

    // 2. Flat dotted key colliding with nested object key must be rejected.
    let dup_flat = r#"{"shop.title":"A","shop":{"title":"B"}}"#;
    assert!(matches!(
        LocaleCatalog::from_json_str("en", dup_flat, "en.json"),
        Err(LocaleError::DuplicateKey { ref key, .. }) if key == "shop.title"
    ));

    // 3. Leaf key colliding with later nested object prefix must be rejected.
    let dup_prefix = r#"{"shop":"Root","shop":{"title":"Nested"}}"#;
    assert!(matches!(
        LocaleCatalog::from_json_str("en", dup_prefix, "en.json"),
        Err(LocaleError::DuplicateKey { ref key, .. }) if key == "shop"
    ));

    // 4. Two locale files normalizing to the same BCP-47 tag (`pt_br.json` & `pt-BR.json`) must error.
    let tmp = temp_dir("dup_locale_files");
    let res = tmp.join("dup-res");
    fs::create_dir_all(res.join("locales")).unwrap();
    fs::write(res.join("locales/en.json"), r#"{"hi":"Hello"}"#).unwrap();
    fs::write(res.join("locales/pt_br.json"), r#"{"hi":"Oi 1"}"#).unwrap();
    fs::write(res.join("locales/pt-BR.json"), r#"{"hi":"Oi 2"}"#).unwrap();
    let err = ResourceLocaleSet::load_from_resource_dir("dup-res", &res)
        .expect_err("duplicate normalized locale files must fail");
    assert!(
        matches!(err, LocaleError::DuplicateLocaleCatalog { ref locale, .. } if locale == "pt-BR"),
        "expected DuplicateLocaleCatalog for pt-BR, got: {err:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn lua_and_rust_player_slot_reuse_cleans_up_prior_player_locale_and_state_bag() {
    use americasm_resources::locale::{LocaleCatalog, LocaleRegistry, ResourceLocaleSet};
    use americasm_script_lua::sandbox::{LuaSandboxConfig, create_sandboxed_vm};

    // 1. Rust LocaleRegistry cleanup on disconnect & slot reuse.
    let mut reg = LocaleRegistry::new();
    let mut set = ResourceLocaleSet::new("shop").unwrap();
    set.insert_catalog(LocaleCatalog::from_json_str("en", r#"{"hi":"Hello"}"#, "en.json").unwrap());
    set.insert_catalog(
        LocaleCatalog::from_json_str("pt-BR", r#"{"hi":"Olá"}"#, "pt-BR.json").unwrap(),
    );
    reg.register_resource(set);
    reg.set_player_locale("42", "pt-BR").unwrap();
    assert_eq!(reg.get_player_locale("42"), "pt-BR");
    assert!(reg.on_player_disconnect("42"));
    assert_eq!(reg.get_player_locale("42"), "en");
    reg.set_player_locale("42", "pt-BR").unwrap();
    assert!(reg.on_player_reuse("42", Some("17")));
    assert_eq!(reg.get_player_locale("42"), "en");

    // 2. Live Lua 5.4 sandbox: `playerDropped` and `playerJoining` clear BOTH table cache AND Player().state!
    let root = repo_root();
    let locale_lua_path = root.join("resources/americasm-lib/shared/locale.lua");
    let locale_lua_src = fs::read_to_string(&locale_lua_path).expect("read locale.lua");

    let (lua, _watchdog) =
        create_sandboxed_vm(LuaSandboxConfig::default()).expect("create Lua 5.4 sandbox");
    let harness = r#"
        _G.__handlers = {}
        _G.__bags = {}
        function AddEventHandler(name, fn)
            _G.__handlers[name] = fn
        end
        function IsDuplicityVersion()
            return true
        end
        function Player(id)
            local key = tostring(id)
            if not _G.__bags[key] then
                local st = {}
                st.set = function(self, k, v, _rep)
                    self[k] = v
                end
                _G.__bags[key] = { state = st }
            end
            return _G.__bags[key]
        end
    "#;
    lua.load(harness)
        .set_name("reuse_harness.lua")
        .exec()
        .unwrap();
    lua.load(&locale_lua_src)
        .set_name("locale.lua")
        .exec()
        .unwrap();

    let verify = r#"
        assert(type(_G.__handlers["playerDropped"]) == "function", "playerDropped handler must register")
        assert(type(_G.__handlers["playerJoining"]) == "function", "playerJoining handler must register")

        -- Player A joins on slot 42 and chooses pt-BR (persisted to cache + state bag).
        assert(lib.locale.setPlayerLanguage(42, "pt_br") == true)
        assert(lib.locale.getPlayerLanguage(42) == "pt-BR")
        assert(Player(42).state["americasm:locale"] == "pt-BR")

        -- Player A drops -> both cache and state bag must be cleared!
        source = 42
        _G.__handlers["playerDropped"]("disconnected")
        assert(Player(42).state["americasm:locale"] == nil, "state bag must clear on playerDropped")
        assert(lib.locale.getPlayerLanguage(42) == "en", "reused slot must revert to en after drop")

        -- Simulate stale cache + state bag without drop (e.g. crash/slot reuse) -> playerJoining clears both.
        assert(lib.locale.setPlayerLanguage(42, "pt-BR") == true)
        assert(lib.locale.setPlayerLanguage(99, "es-MX") == true)
        source = 42
        _G.__handlers["playerJoining"](99)
        assert(Player(42).state["americasm:locale"] == nil, "state bag must clear on playerJoining")
        assert(lib.locale.getPlayerLanguage(42) == "en", "slot 42 must be clean for new player")
        assert(lib.locale.getPlayerLanguage(99) == "en", "previous temporary id 99 must be cleared")
        return true
    "#;
    let ok: bool = lua
        .load(verify)
        .set_name("verify_player_reuse.lua")
        .eval()
        .expect("Lua player slot reuse verification must pass");
    assert!(ok);
}

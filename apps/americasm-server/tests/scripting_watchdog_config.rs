//! Regression tests for `[scripting] watchdog_hard_us` in `server.toml` (T-006 Phase 2):
//! - default hard watchdog budget is `2000` us
//! - valid values (`2000`, `5000`, `20000`) wire cleanly into `ServerConfig::lua_sandbox`
//! - out-of-range (`1999`, `20001`) and malformed values return plain-English errors without crashing

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_server::ServerConfig;
use americasm_server::config::validate_server_toml;

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "am_t006b_{tag}_{}_{}",
        std::process::id(),
        nanos
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_americasm-server")
}

#[test]
fn default_watchdog_hard_us_is_5_seconds() {
    assert_eq!(ServerConfig::default().lua_sandbox.hard_budget_us, 5_000_000);

    let parsed = ServerConfig::parse_toml("[server]\nname = \"Watchdog Default\"\n");
    assert_eq!(parsed.lua_sandbox.hard_budget_us, 5_000_000);

    let validated = validate_server_toml("server.toml", "[server]\nname = \"Watchdog Default\"\n")
        .expect("config without [scripting] must validate");
    assert_eq!(validated.lua_sandbox.hard_budget_us, 5_000_000);
}

#[test]
fn valid_watchdog_hard_us_values_wire_into_lua_sandbox() {
    let dir = unique_tmp_dir("valid");
    for budget in [2_000u64, 5_000, 20_000, 60_000_000] {
        let toml = format!("[server]\nname = \"Budget {budget}\"\n\n[scripting]\nwatchdog_hard_us = {budget}\n");

        let validated = validate_server_toml("server.toml", &toml)
            .unwrap_or_else(|e| panic!("watchdog_hard_us = {budget} must validate: {e}"));
        assert_eq!(
            validated.lua_sandbox.hard_budget_us, budget,
            "validate_server_toml must wire watchdog_hard_us={budget} into lua_sandbox"
        );

        let parsed = ServerConfig::parse_toml(&toml);
        assert_eq!(
            parsed.lua_sandbox.hard_budget_us, budget,
            "parse_toml must wire watchdog_hard_us={budget} into lua_sandbox"
        );

        let path = dir.join(format!("server_{budget}.toml"));
        fs::write(&path, &toml).unwrap();
        let loaded = ServerConfig::load_checked(&path)
            .unwrap_or_else(|e| panic!("load_checked({budget}) must succeed: {e}"));
        assert_eq!(loaded.lua_sandbox.hard_budget_us, budget);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn out_of_range_and_malformed_watchdog_hard_us_produce_plain_english_errors() {
    for bad in [0u64, 1_999, 60_000_001, 100_000_000] {
        let toml = format!("[scripting]\nwatchdog_hard_us = {bad}\n");
        let err = validate_server_toml("server.toml", &toml)
            .expect_err(&format!("watchdog_hard_us = {bad} must be rejected"));
        assert_eq!(err.line, 2);
        assert_eq!(err.key.as_deref(), Some("watchdog_hard_us"));
        let rendered = err.to_string();
        assert!(
            rendered.contains("watchdog_hard_us"),
            "error must name key: {rendered}"
        );
        assert!(
            rendered.contains("2000") && rendered.contains("60000000"),
            "error must state valid range 2000..=60000000: {rendered}"
        );
        assert!(
            rendered.contains("Fix:"),
            "error must include actionable Fix line: {rendered}"
        );
    }

    for malformed in ["-1", "fast", "5000.5"] {
        let toml = format!("[scripting]\nwatchdog_hard_us = {malformed}\n");
        let err = validate_server_toml("server.toml", &toml)
            .expect_err(&format!("watchdog_hard_us = {malformed} must be rejected"));
        assert_eq!(err.line, 2);
        assert_eq!(err.key.as_deref(), Some("watchdog_hard_us"));
        let rendered = err.to_string();
        assert!(
            rendered.contains("2000") && rendered.contains("60000000") && rendered.contains("Fix:"),
            "malformed value error must be plain English with valid range and fix: {rendered}"
        );
    }

    // Infallible parse_toml clamps numeric values to 2000..=60000000 and keeps the 5 s default on garbage.
    assert_eq!(
        ServerConfig::parse_toml("[scripting]\nwatchdog_hard_us = 1999\n")
            .lua_sandbox
            .hard_budget_us,
        2_000
    );
    assert_eq!(
        ServerConfig::parse_toml("[scripting]\nwatchdog_hard_us = 60000001\n")
            .lua_sandbox
            .hard_budget_us,
        60_000_000
    );
    assert_eq!(
        ServerConfig::parse_toml("[scripting]\nwatchdog_hard_us = nope\n")
            .lua_sandbox
            .hard_budget_us,
        5_000_000
    );

    // Unknown key typo under [scripting] suggests watchdog_hard_us.
    let typo = validate_server_toml("server.toml", "[scripting]\nwatchdog_hard_ms = 5000\n")
        .expect_err("typo under [scripting] must fail");
    assert_eq!(typo.line, 2);
    assert!(
        typo.fix.contains("watchdog_hard_us"),
        "expected watchdog_hard_us suggestion: {}",
        typo.fix
    );
}

#[test]
fn server_binary_rejects_out_of_range_watchdog_hard_us_without_crashing() {
    let dir = unique_tmp_dir("bin_reject");
    for bad in [1_999u64, 60_000_001] {
        let cfg_path = dir.join(format!("bad_{bad}.toml"));
        fs::write(
            &cfg_path,
            format!("[server]\nname = \"Bad Watchdog\"\n\n[scripting]\nwatchdog_hard_us = {bad}\n"),
        )
        .unwrap();

        let mut cmd = Command::new(server_bin());
        cmd.current_dir(&dir)
            .args(["--config", &cfg_path.display().to_string()])
            .env_remove("RUST_BACKTRACE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("spawn americasm-server");
        let deadline = Instant::now() + Duration::from_secs(10);
        let output = loop {
            if child.try_wait().unwrap().is_some() {
                break Some(child.wait_with_output().unwrap());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        .expect("server must exit quickly on out-of-range watchdog_hard_us");

        assert!(
            !output.status.success(),
            "server must exit non-zero for watchdog_hard_us = {bad}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked at")
                && !stderr.contains("stack backtrace:")
                && !stderr.contains("Caused by:"),
            "startup error must be plain English without panic/backtrace:\n{stderr}"
        );
        assert!(
            stderr.contains("watchdog_hard_us")
                && stderr.contains("2000")
                && stderr.contains("60000000")
                && stderr.contains("Fix:"),
            "stderr must explain valid range and fix:\n{stderr}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

//! Parent side of --supervise. Only the worker opens the game sockets or SQLite.
use super::{Ordering, SHUTDOWN};
use americasm_scripting::ScriptValue as Value;
use americasm_server::{
    BanList,
    server::maintenance::{RESTART_EXIT, Recovery},
};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// Worker exits faster than this threshold count as immediate startup failures.
const IMMEDIATE_CRASH_THRESHOLD: Duration = Duration::from_secs(2);

/// Consecutive immediate failures with unchanged config/sidecars halt restart loops.
const MAX_CONSECUTIVE_IMMEDIATE_FAILURES: u32 = 2;

/// CLI/configuration usage exit code (clap / invalid invocation).
const CONFIG_USAGE_EXIT: i32 = 2;

fn stopped() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

fn sidecar_path(config: &Path, suffix: &str) -> PathBuf {
    let mut name = config.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn parse_positive_int(value: &Value, max: u64) -> Option<u64> {
    let Value::Int(n) = value else { return None };
    u64::try_from(*n).ok().filter(|v| (1..=max).contains(v))
}

fn validate_schedule_sidecar(config: &Path) -> Result<()> {
    let path = sidecar_path(config, ".schedule.json");
    let raw = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            bail!(
                "permanent config error: cannot read schedule policy {}: {err}",
                path.display()
            );
        }
    };
    let Ok(Value::Map(map)) = Value::from_json(&raw) else {
        bail!(
            "permanent config error: invalid schedule policy JSON in {}",
            path.display()
        );
    };
    if map.get("cancel") == Some(&Value::Bool(true))
        || map.get("enabled") == Some(&Value::Bool(false))
    {
        return Ok(());
    }
    if map.get("enabled") != Some(&Value::Bool(true)) {
        bail!(
            "permanent config error: schedule policy in {} must set boolean enabled",
            path.display()
        );
    }
    let daily_ok = matches!(map.get("daily_utc_mins"), Some(Value::Int(n)) if (0..1440).contains(n))
        && !map.contains_key("interval_mins");
    if map.contains_key("in_secs")
        || (!daily_ok
            && map
                .get("interval_mins")
                .and_then(|v| parse_positive_int(v, 10080))
                .is_none())
    {
        bail!(
            "permanent config error: persisted schedule policy in {} must specify repeating interval_mins (1..=10080) or daily_utc_mins (0..=1439)",
            path.display()
        );
    }
    if let Some(reason) = map.get("reason") {
        let Value::Str(reason) = reason else {
            bail!(
                "permanent config error: invalid schedule reason in {}",
                path.display()
            );
        };
        if reason.trim().is_empty() || reason.len() > 200 || reason.chars().any(char::is_control) {
            bail!(
                "permanent config error: invalid schedule reason in {}",
                path.display()
            );
        }
    }
    if let Some(list) = map.get("countdown_secs") {
        let Value::Array(values) = list else {
            bail!(
                "permanent config error: invalid schedule countdown_secs in {}",
                path.display()
            );
        };
        if values.len() > 16
            || values
                .iter()
                .any(|v| parse_positive_int(v, 604800).is_none())
        {
            bail!(
                "permanent config error: invalid schedule countdown_secs entry in {}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Validates both `.recovery.json` and `.schedule.json` policy sidecars before spawning a worker.
fn validate_policy_sidecars(config: &Path) -> Result<Recovery> {
    validate_schedule_sidecar(config)?;
    let recovery_path = sidecar_path(config, ".recovery.json");
    Recovery::read(config).map_err(|err| {
        anyhow::anyhow!(
            "permanent config error: invalid recovery policy in {}: {err}",
            recovery_path.display()
        )
    })
}

type ConfigFingerprint = [(bool, u64, Option<SystemTime>); 3];

fn file_stamp(path: &Path) -> (bool, u64, Option<SystemTime>) {
    match fs::metadata(path) {
        Ok(meta) => (true, meta.len(), meta.modified().ok()),
        Err(_) => (false, 0, None),
    }
}

fn config_fingerprint(config: &Path) -> ConfigFingerprint {
    [
        file_stamp(config),
        file_stamp(&sidecar_path(config, ".recovery.json")),
        file_stamp(&sidecar_path(config, ".schedule.json")),
    ]
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    CleanExit,
    ScheduledRestart,
    TransientCrash,
    PermanentConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExitDecision {
    StopClean {
        cause: String,
        next_action: &'static str,
    },
    RestartImmediately {
        cause: String,
        next_action: &'static str,
    },
    RestartAfterBackoff {
        backoff: Duration,
        cause: String,
        next_action: &'static str,
    },
    StopPermanent {
        cause: String,
        next_action: &'static str,
    },
    StopBudgetOrDisabled {
        cause: String,
        next_action: &'static str,
    },
}

impl ExitDecision {
    #[cfg(test)]
    fn kind(&self) -> FailureKind {
        match self {
            Self::StopClean { .. } => FailureKind::CleanExit,
            Self::RestartImmediately { .. } => FailureKind::ScheduledRestart,
            Self::RestartAfterBackoff { .. } | Self::StopBudgetOrDisabled { .. } => {
                FailureKind::TransientCrash
            }
            Self::StopPermanent { .. } => FailureKind::PermanentConfig,
        }
    }
}

#[derive(Default)]
struct CrashWindow(VecDeque<Instant>);
impl CrashWindow {
    fn allow(&mut self, now: Instant, limit: usize) -> bool {
        while self
            .0
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(3600))
        {
            self.0.pop_front();
        }
        if self.0.len() >= limit {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

fn classify_worker_exit(
    exit_code: Option<i32>,
    is_stopped: bool,
    runtime: Duration,
    config: &Path,
    consecutive_immediate_failures: u32,
    budget: &mut CrashWindow,
    now: Instant,
) -> ExitDecision {
    if exit_code == Some(0) || is_stopped {
        return ExitDecision::StopClean {
            cause: if is_stopped {
                "supervisor shutdown requested".to_owned()
            } else {
                "worker exited cleanly (code 0)".to_owned()
            },
            next_action: "stop supervisor",
        };
    }

    if exit_code == Some(CONFIG_USAGE_EXIT) {
        return ExitDecision::StopPermanent {
            cause: format!(
                "worker exited with permanent CLI/config error (code {CONFIG_USAGE_EXIT})"
            ),
            next_action: "fix command-line arguments or server configuration before restarting",
        };
    }

    let policy = match validate_policy_sidecars(config) {
        Ok(policy) => policy,
        Err(err) => {
            return ExitDecision::StopPermanent {
                cause: err.to_string(),
                next_action: "fix or remove the malformed policy sidecar before restarting",
            };
        }
    };

    if exit_code == Some(RESTART_EXIT) {
        return ExitDecision::RestartImmediately {
            cause: "scheduled maintenance restart (exit 75)".to_owned(),
            next_action: "spawn fresh worker immediately",
        };
    }

    if runtime < IMMEDIATE_CRASH_THRESHOLD
        && consecutive_immediate_failures >= MAX_CONSECUTIVE_IMMEDIATE_FAILURES
    {
        return ExitDecision::StopPermanent {
            cause: format!(
                "worker exited immediately {consecutive_immediate_failures} times in a row (last code {:?}) with unchanged configuration",
                exit_code
            ),
            next_action: "inspect server logs, config, and writable state directory before restarting",
        };
    }

    if !policy.enabled || !budget.allow(now, policy.max_per_hour) {
        return ExitDecision::StopBudgetOrDisabled {
            cause: format!(
                "worker exited abnormally (code {:?}); crash recovery disabled or hourly limit reached",
                exit_code
            ),
            next_action: "inspect error logs before restarting supervisor",
        };
    }

    ExitDecision::RestartAfterBackoff {
        backoff: policy.backoff,
        cause: format!("transient worker crash (code {:?})", exit_code),
        next_action: "wait backoff and restart worker",
    }
}

pub(super) fn run(config: &Path) -> Result<()> {
    // O06: Validate both policy sidecars BEFORE spawning the first worker.
    let _initial_policy = validate_policy_sidecars(config)
        .context("supervised startup preflight failed; fix policy sidecars before starting")?;

    let exe = std::env::current_exe()?;
    // The child's stdin is also its lifetime signal. EOF means its supervisor exited.
    let (tx, rx) = mpsc::sync_channel::<String>(64);
    thread::Builder::new()
        .name("supervisor-console".to_owned())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                match line {
                    Ok(cmd) => {
                        if tx.send(cmd).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error,"supervisor console closed");
                        break;
                    }
                }
            }
        })?;
    let mut budget = CrashWindow::default();
    let mut crashes = 0u32;
    let mut last_crash = 0u64;
    let mut consecutive_immediate_failures = 0u32;
    let mut last_fingerprint: Option<ConfigFingerprint> = None;
    let poll = Duration::from_millis(100);
    while !stopped() {
        let started_at = Instant::now();
        let current_fp = config_fingerprint(config);
        let mut child = Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .arg(format!("--worker-crash-count={crashes}"))
            .arg(format!("--worker-last-crash={last_crash}"))
            .stdin(Stdio::piped())
            .spawn()
            .context("start supervised server")?;
        let mut pipe = child.stdin.take().context("server console pipe")?;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if stopped() {
                drop(pipe);
                break child.wait()?;
            }
            if let Ok(line) = rx.try_recv()
                && writeln!(pipe, "{line}").is_err()
            {
                drop(pipe);
                break child.wait()?;
            }
            thread::sleep(poll);
        };
        let runtime = started_at.elapsed();
        let post_fp = config_fingerprint(config);
        if !status.success()
            && status.code() != Some(RESTART_EXIT)
            && runtime < IMMEDIATE_CRASH_THRESHOLD
        {
            if last_fingerprint == Some(current_fp) && post_fp == current_fp {
                consecutive_immediate_failures = consecutive_immediate_failures.saturating_add(1);
            } else {
                consecutive_immediate_failures = 1;
            }
            last_fingerprint = Some(post_fp);
        } else {
            consecutive_immediate_failures = 0;
            last_fingerprint = None;
        }

        let now = Instant::now();
        match classify_worker_exit(
            status.code(),
            stopped(),
            runtime,
            config,
            consecutive_immediate_failures,
            &mut budget,
            now,
        ) {
            ExitDecision::StopClean { cause, next_action } => {
                tracing::info!(%cause, next_action, "supervisor stopping cleanly");
                return Ok(());
            }
            ExitDecision::RestartImmediately { cause, next_action } => {
                tracing::info!(%cause, next_action, "restarting after scheduled shutdown");
                continue;
            }
            ExitDecision::StopPermanent { cause, next_action } => {
                tracing::error!(%cause, next_action, "halting supervisor on permanent error");
                bail!("{cause}; next action: {next_action}");
            }
            ExitDecision::StopBudgetOrDisabled { cause, next_action } => {
                tracing::error!(%cause, next_action, "halting supervisor");
                bail!("{cause}; next action: {next_action}");
            }
            ExitDecision::RestartAfterBackoff {
                backoff,
                cause,
                next_action,
            } => {
                crashes = crashes.saturating_add(1);
                last_crash = BanList::now_unix_secs();
                tracing::warn!(%status, crashes, ?backoff, %cause, next_action, "worker failed, waiting before restart");
                while !stopped() && now.elapsed() < backoff {
                    thread::sleep(poll);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_tmp_config(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm_o06_{tag}_{}_{}",
            std::process::id(),
            BanList::now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("server.toml")
    }

    #[test]
    fn hourly_limit_expires_the_oldest_crash_individually() {
        let mut budget = CrashWindow::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        assert!(budget.allow(start, 2));
        assert!(budget.allow(at(90), 2));
        assert!(!budget.allow(at(3599), 2));
        assert!(budget.allow(at(3600), 2));
        assert!(!budget.allow(at(3601), 2));
    }

    #[test]
    fn o06_preflight_validates_both_policy_sidecars_before_first_worker() {
        let cfg = unique_tmp_config("preflight");
        fs::write(&cfg, "[server]\nname = \"Test\"\n").unwrap();

        // Missing sidecars -> valid defaults.
        let rec = validate_policy_sidecars(&cfg).expect("missing sidecars should use defaults");
        assert!(!rec.enabled);

        // Malformed .schedule.json must fail BEFORE any worker spawns.
        let sched_path = sidecar_path(&cfg, ".schedule.json");
        fs::write(&sched_path, r#"{"enabled":true,"in_secs":60}"#).unwrap();
        let err = validate_policy_sidecars(&cfg)
            .expect_err("non-repeating one-shot schedule sidecar must fail preflight");
        assert!(err.to_string().contains("schedule"), "{err}");

        // Valid repeating schedule + malformed recovery sidecar -> must fail preflight.
        fs::write(&sched_path, r#"{"enabled":true,"interval_mins":120}"#).unwrap();
        let rec_path = sidecar_path(&cfg, ".recovery.json");
        fs::write(&rec_path, r#"{"auto_restart_on_crash":"yes"}"#).unwrap();
        let err = validate_policy_sidecars(&cfg)
            .expect_err("malformed recovery sidecar must fail preflight");
        assert!(err.to_string().contains("recovery"), "{err}");

        // Both valid -> preflight passes.
        fs::write(
            &rec_path,
            r#"{"auto_restart_on_crash":true,"max_restarts_per_hour":5,"backoff_secs":5}"#,
        )
        .unwrap();
        let ok = validate_policy_sidecars(&cfg).expect("valid sidecars must pass");
        assert!(ok.enabled);
        assert_eq!(ok.max_per_hour, 5);
        let _ = fs::remove_dir_all(cfg.parent().unwrap());
    }

    #[test]
    fn o06_classifies_permanent_config_error_separately_from_transient_crash() {
        let cfg = unique_tmp_config("classify");
        fs::write(&cfg, "[server]\nname = \"Test\"\n").unwrap();
        let rec_path = sidecar_path(&cfg, ".recovery.json");
        fs::write(
            &rec_path,
            r#"{"auto_restart_on_crash":true,"max_restarts_per_hour":10,"backoff_secs":5}"#,
        )
        .unwrap();

        let mut budget = CrashWindow::default();
        let now = Instant::now();

        // 1. Clean exit -> StopClean
        let clean = classify_worker_exit(
            Some(0),
            false,
            Duration::from_secs(10),
            &cfg,
            0,
            &mut budget,
            now,
        );
        assert_eq!(clean.kind(), FailureKind::CleanExit);

        // 2. Scheduled restart (exit 75) with valid sidecars -> RestartImmediately
        let sched = classify_worker_exit(
            Some(RESTART_EXIT),
            false,
            Duration::from_secs(60),
            &cfg,
            0,
            &mut budget,
            now,
        );
        assert_eq!(sched.kind(), FailureKind::ScheduledRestart);

        // 3. Transient crash after healthy uptime -> RestartAfterBackoff
        let transient = classify_worker_exit(
            Some(1),
            false,
            Duration::from_secs(30),
            &cfg,
            0,
            &mut budget,
            now,
        );
        assert_eq!(transient.kind(), FailureKind::TransientCrash);

        // 4. CLI / usage error (exit 2) -> PermanentConfig (no retry loop!)
        let cli_err = classify_worker_exit(
            Some(2),
            false,
            Duration::from_millis(50),
            &cfg,
            0,
            &mut budget,
            now,
        );
        assert_eq!(cli_err.kind(), FailureKind::PermanentConfig);

        // 5. Repeated immediate crash with unchanged config -> PermanentConfig (stops loop!)
        let immediate_loop = classify_worker_exit(
            Some(1),
            false,
            Duration::from_millis(100),
            &cfg,
            MAX_CONSECUTIVE_IMMEDIATE_FAILURES,
            &mut budget,
            now,
        );
        assert_eq!(immediate_loop.kind(), FailureKind::PermanentConfig);

        // 6. Malformed schedule sidecar introduced before restart -> PermanentConfig!
        fs::write(sidecar_path(&cfg, ".schedule.json"), "{broken json").unwrap();
        let bad_sidecar = classify_worker_exit(
            Some(1),
            false,
            Duration::from_secs(30),
            &cfg,
            0,
            &mut budget,
            now,
        );
        assert_eq!(bad_sidecar.kind(), FailureKind::PermanentConfig);

        let _ = fs::remove_dir_all(cfg.parent().unwrap());
    }
}

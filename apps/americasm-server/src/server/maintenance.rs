//! Opt-in policies shared by the server worker and its supervising process.
use super::{BanList, Server, escape_json_str};
use crate::config::write_config_atomically;
use americasm_scripting::ScriptValue as Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io};

pub const RESTART_EXIT: i32 = 75;
type Fields = BTreeMap<String, Value>;

fn fields(raw: &str) -> Option<Fields> {
    match Value::from_json(raw).ok()? {
        Value::Map(map) => Some(map),
        _ => None,
    }
}

fn seconds(value: &Value, max: u64) -> Option<u64> {
    let Value::Int(n) = value else { return None };
    u64::try_from(*n).ok().filter(|v| (1..=max).contains(v))
}

fn sidecar(config: &Path, suffix: &str) -> PathBuf {
    let mut name = config.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn load<T: Default>(path: &Path, parse: impl FnOnce(&str) -> Option<T>) -> io::Result<T> {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid restart policy in {}", path.display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug)]
pub struct Recovery {
    pub enabled: bool,
    pub max_per_hour: usize,
    pub backoff: Duration,
}
impl Default for Recovery {
    fn default() -> Self {
        Self {
            enabled: false,
            max_per_hour: 5,
            backoff: Duration::from_secs(10),
        }
    }
}
impl Recovery {
    pub fn read(config: &Path) -> io::Result<Self> {
        load(&sidecar(config, ".recovery.json"), Self::parse)
    }

    fn parse(raw: &str) -> Option<Self> {
        let map = fields(raw)?;
        let Value::Bool(enabled) = map.get("auto_restart_on_crash")? else {
            return None;
        };
        Some(Self {
            enabled: *enabled,
            max_per_hour: usize::try_from(seconds(map.get("max_restarts_per_hour")?, 120)?).ok()?,
            backoff: Duration::from_secs(seconds(map.get("backoff_secs")?, 300)?),
        })
    }

    fn json(&self) -> String {
        format!(
            r#""auto_restart_on_crash":{},"max_restarts_per_hour":{},"backoff_secs":{}"#,
            self.enabled,
            self.max_per_hour,
            self.backoff.as_secs()
        )
    }
}

#[derive(Clone)]
struct Schedule {
    delay: Option<u64>,
    repeating: bool,
    /// Every day at this minute of the day (UTC, 0..1440). The panel turns the owner's local
    /// time into UTC, so a clock change moves the restart by an hour until it is saved again.
    daily_utc_mins: Option<u64>,
    warnings: Vec<u64>,
    reason: String,
}
impl Default for Schedule {
    fn default() -> Self {
        Self {
            delay: None,
            repeating: false,
            daily_utc_mins: None,
            warnings: vec![900, 300, 60, 30],
            reason: "Scheduled maintenance".to_owned(),
        }
    }
}
impl Schedule {
    fn parse(raw: &str) -> Option<Self> {
        let map = fields(raw)?;
        if map.get("cancel") == Some(&Value::Bool(true))
            || map.get("enabled") == Some(&Value::Bool(false))
        {
            return Some(Self::default());
        }
        if map.get("enabled") != Some(&Value::Bool(true)) {
            return None;
        }
        let daily = match map.get("daily_utc_mins") {
            Some(Value::Int(n)) if (0..1440).contains(n) => Some(*n as u64),
            Some(_) => return None,
            None => None,
        };
        let (delay, repeating) = match (map.get("in_secs"), map.get("interval_mins"), daily) {
            (Some(d), None, None) => (seconds(d, 604800).filter(|n| *n >= 3)?, false),
            (None, Some(m), None) => (seconds(m, 10080)? * 60, true),
            // The real delay is worked out when the timer is armed; a day bounds the warnings.
            (None, None, Some(_)) => (86400, true),
            _ => return None,
        };
        let mut schedule = Self {
            delay: Some(delay),
            repeating,
            daily_utc_mins: daily,
            ..Self::default()
        };
        if let Some(reason) = map.get("reason") {
            let Value::Str(reason) = reason else {
                return None;
            };
            if reason.trim().is_empty()
                || reason.len() > 200
                || reason.chars().any(char::is_control)
            {
                return None;
            }
            schedule.reason = reason.trim().to_owned();
        }
        if let Some(list) = map.get("countdown_secs") {
            let Value::Array(values) = list else {
                return None;
            };
            if values.len() > 16 {
                return None;
            }
            schedule.warnings = values
                .iter()
                .map(|n| seconds(n, 604800))
                .collect::<Option<_>>()?;
        }
        schedule.warnings.retain(|n| *n <= delay);
        if schedule.warnings.is_empty() {
            schedule.warnings.push(delay.min(30));
        }
        schedule.warnings.sort_unstable_by(|a, b| b.cmp(a));
        schedule.warnings.dedup();
        Some(schedule)
    }

    fn json(&self) -> String {
        let timer = match self.delay {
            Some(_) if self.daily_utc_mins.is_some() => {
                format!(r#""daily_utc_mins":{}"#, self.daily_utc_mins.unwrap_or(0))
            }
            Some(secs) if self.repeating => format!(r#""interval_mins":{}"#, secs / 60),
            Some(secs) => format!(r#""in_secs":{secs}"#),
            None => r#""interval_mins":360"#.to_owned(),
        };
        format!(
            r#""enabled":{},{timer},"countdown_secs":{:?},"reason":"{}""#,
            self.delay.is_some(),
            self.warnings,
            escape_json_str(&self.reason)
        )
    }
}

/// Seconds from `now_unix` to the next `mins` past midnight UTC. A time less than two minutes
/// away counts as tomorrow, so a server that just restarted for it doesn't restart again.
fn secs_until_daily(now_unix: u64, mins: u64) -> u64 {
    let today = now_unix % 86400;
    let target = mins * 60;
    let mut left = (target + 86400 - today) % 86400;
    if left < 120 {
        left += 86400;
    }
    left
}

pub(super) struct Maintenance {
    config: PathBuf,
    policy: Recovery,
    crashes: u32,
    last_crash: u64,
    schedule: Schedule,
    deadline: Option<Instant>,
    sent: usize,
}

enum Action {
    Warn(String),
    Restart,
}

impl Maintenance {
    fn arm(&mut self, schedule: Schedule, now: Instant) {
        let delay = match schedule.daily_utc_mins {
            Some(mins) => Some(secs_until_daily(BanList::now_unix_secs(), mins)),
            None => schedule.delay,
        };
        self.deadline = delay.map(|s| now + Duration::from_secs(s));
        self.schedule = schedule;
        self.sent = 0;
    }

    fn poll(&mut self, now: Instant) -> Option<Action> {
        let deadline = self.deadline?;
        if now >= deadline {
            self.deadline = None;
            return Some(Action::Restart);
        }
        let next = *self.schedule.warnings.get(self.sent)?;
        let left = deadline.duration_since(now);
        if left > Duration::from_secs(next) {
            return None;
        }
        let seconds = left.as_secs() + u64::from(left.subsec_nanos() != 0);
        // A delayed tick may cross several thresholds. Send only the current time.
        while self
            .schedule
            .warnings
            .get(self.sent)
            .is_some_and(|&n| n >= seconds)
        {
            self.sent += 1;
        }
        Some(Action::Warn(format!(
            "Restart in {seconds}s. {}",
            self.schedule.reason
        )))
    }

    fn response(&self, supervisor: bool) -> String {
        if supervisor {
            let last = if self.last_crash == 0 {
                "null".to_owned()
            } else {
                self.last_crash.to_string()
            };
            return format!(
                r#"{{{},"status":"healthy","pid":{},"crash_count":{},"last_crash_unix_secs":{last}}}"#,
                self.policy.json(),
                std::process::id(),
                self.crashes
            );
        }
        let timing = match self.deadline {
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                let seconds = left.as_secs() + u64::from(left.subsec_nanos() != 0);
                format!(
                    r#""remaining_secs":{seconds},"next_restart_unix_secs":{}"#,
                    BanList::now_unix_secs().saturating_add(seconds)
                )
            }
            None => r#""remaining_secs":null,"next_restart_unix_secs":null"#.to_owned(),
        };
        format!("{{{},{timing}}}", self.schedule.json())
    }

    fn apply(&mut self, supervisor: bool, raw: &str) -> Result<(), u16> {
        if supervisor {
            let policy = Recovery::parse(raw).ok_or(400u16)?;
            write_config_atomically(
                &sidecar(&self.config, ".recovery.json"),
                &format!("{{{}}}", policy.json()),
            )
            .map_err(|_| 500u16)?;
            self.policy = policy;
        } else {
            let schedule = Schedule::parse(raw).ok_or(400u16)?;
            // A one-shot applies to this process only. The normal interval resumes on boot.
            if schedule.repeating || schedule.delay.is_none() {
                write_config_atomically(
                    &sidecar(&self.config, ".schedule.json"),
                    &format!("{{{}}}", schedule.json()),
                )
                .map_err(|_| 500u16)?;
            }
            self.arm(schedule, Instant::now());
        }
        Ok(())
    }
}

impl Server {
    pub fn supervise(&mut self, config: &Path, crashes: u32, last_crash: u64) -> io::Result<()> {
        let schedule = load(&sidecar(config, ".schedule.json"), |raw| {
            Schedule::parse(raw).filter(|s| s.repeating || s.delay.is_none())
        })?;
        let mut state = Maintenance {
            config: config.to_owned(),
            policy: Recovery::read(config)?,
            crashes,
            last_crash,
            schedule: Schedule::default(),
            deadline: None,
            sent: 0,
        };
        state.arm(schedule, Instant::now());
        self.maintenance = Some(state);
        Ok(())
    }

    // A runtime-only admission edit must not open the server when this worker exits.
    // The operator may change it during a countdown, so check both when arming and at zero.
    fn restart_preserves_admission(&self) -> bool {
        !self.is_whitelist_only()
            || self.config.config_path.as_deref().is_some_and(|path| {
                crate::ServerConfig::load(path).is_ok_and(|config| config.whitelist_only)
            })
    }

    pub(super) fn maintenance_request(
        &mut self,
        supervisor: bool,
        body: Option<String>,
    ) -> (u16, String) {
        if self.maintenance.is_some()
            && !supervisor
            && body
                .as_deref()
                .and_then(Schedule::parse)
                .is_some_and(|s| s.delay.is_some())
            && !self.restart_preserves_admission()
        {
            self.audit_log.record(
                "admin_http",
                "schedule_restart",
                "server",
                "unsaved whitelist",
            );
            return (409,r#"{"error":"Save whitelist enforcement in the server config before scheduling a restart."}"#.to_owned());
        }
        let Some(state) = self.maintenance.as_mut() else {
            return (
                503,
                r#"{"error":"start with --supervise to enable restart controls"}"#.to_owned(),
            );
        };
        if let Some(raw) = body {
            let action = if supervisor {
                "supervisor_config"
            } else {
                "schedule_restart"
            };
            if let Err(status) = state.apply(supervisor, &raw) {
                self.audit_log.record(
                    "admin_http",
                    action,
                    "server",
                    format!("rejected HTTP {status}"),
                );
                let msg = if status == 400 {
                    "invalid restart policy"
                } else {
                    "cannot save restart policy"
                };
                return (status, format!(r#"{{"error":"{msg}"}}"#));
            }
            self.audit_log
                .record("admin_http", action, "server", "updated");
        }
        (200, state.response(supervisor))
    }

    pub fn restart_due(&mut self, now: Instant) -> bool {
        match self.maintenance.as_mut().and_then(|m| m.poll(now)) {
            Some(Action::Warn(message)) => self.broadcast_server_chat(&message),
            Some(Action::Restart) => {
                if !self.restart_preserves_admission() {
                    self.audit_log.record(
                        "server",
                        "scheduled_restart",
                        "server",
                        "unsaved whitelist",
                    );
                    if let Some(state) = self.maintenance.as_mut() {
                        state.arm(Schedule::default(), now);
                    }
                    self.broadcast_server_chat(
                        "Restart cancelled. Server access settings changed.",
                    );
                    return false;
                }
                if let Err(err) = self.flush_db() {
                    tracing::error!(%err,"cancelled scheduled restart after failed database flush");
                    self.audit_log
                        .record("server", "scheduled_restart", "server", "flush failed");
                    if let Some(state) = self.maintenance.as_mut() {
                        state.arm(Schedule::default(), now);
                    }
                    self.broadcast_server_chat("Restart cancelled. Database flush failed.");
                    return false;
                }
                self.audit_log
                    .record("server", "scheduled_restart", "server", "stopping");
                return true;
            }
            None => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_restart_time_is_kept_and_armed_for_the_next_day() {
        let s =
            Schedule::parse(r#"{"enabled":true,"daily_utc_mins":300,"countdown_secs":[300,60]}"#)
                .unwrap();
        assert!(s.repeating);
        assert_eq!(s.daily_utc_mins, Some(300));
        assert!(s.json().contains(r#""daily_utc_mins":300"#), "{}", s.json());
        let again = Schedule::parse(&format!("{{{}}}", s.json())).unwrap();
        assert_eq!(again.daily_utc_mins, Some(300));
        assert!(Schedule::parse(r#"{"enabled":true,"daily_utc_mins":1440}"#).is_none());
        assert!(Schedule::parse(r#"{"enabled":true,"daily_utc_mins":5,"in_secs":60}"#).is_none());
        // 04:00 UTC now, restart at 05:00: one hour.
        assert_eq!(secs_until_daily(86400 * 10 + 4 * 3600, 300), 3600);
        // 05:00:30 now (just restarted for it): tomorrow.
        assert_eq!(
            secs_until_daily(86400 * 10 + 5 * 3600 + 30, 300),
            86400 - 30
        );
        // 06:00 now, restart at 05:00: 23 hours.
        assert_eq!(secs_until_daily(86400 * 10 + 6 * 3600, 300), 23 * 3600);
    }
    fn state(config: PathBuf) -> Maintenance {
        Maintenance {
            config,
            policy: Recovery::default(),
            crashes: 0,
            last_crash: 0,
            schedule: Schedule::default(),
            deadline: None,
            sent: 0,
        }
    }

    #[test]
    fn countdown_deduplicates_and_skips_stale_warnings_after_a_stall() {
        let mut m = state(PathBuf::new());
        let start = Instant::now();
        m.arm(Schedule::parse(r#"{"enabled":true,"in_secs":60,"countdown_secs":[10,30,30,999,15,2],"reason":"Maintenance"}"#).unwrap(),start);
        let at = |s| start + Duration::from_secs(s);
        assert!(m.poll(at(29)).is_none());
        assert!(
            matches!(m.poll(at(30)), Some(Action::Warn(msg)) if msg=="Restart in 30s. Maintenance")
        );
        assert!(m.poll(at(30)).is_none());
        assert!(
            matches!(m.poll(at(51)), Some(Action::Warn(msg)) if msg=="Restart in 9s. Maintenance")
        );
        assert!(m.poll(at(52)).is_none());
        assert!(matches!(m.poll(at(60)), Some(Action::Restart)));
        assert!(m.poll(at(61)).is_none());
    }

    #[test]
    fn invalid_or_unwritable_policy_does_not_arm_or_enable_recovery() {
        let file = std::env::temp_dir()
            .join(format!("missing-g7-dir-{}", std::process::id()))
            .join("config");
        let mut m = state(file);
        assert!(!m.policy.enabled);
        assert_eq!(
            m.apply(
                true,
                r#"{"auto_restart_on_crash":true,"max_restarts_per_hour":0,"backoff_secs":2}"#
            ),
            Err(400)
        );
        assert_eq!(
            m.apply(
                true,
                r#"{"auto_restart_on_crash":true,"max_restarts_per_hour":3,"backoff_secs":2}"#
            ),
            Err(500)
        );
        assert!(!m.policy.enabled);
        assert_eq!(
            m.apply(false, r#"{"enabled":true,"interval_mins":10}"#),
            Err(500)
        );
        assert_eq!(
            m.apply(false, r#"{"enabled":true,"interval_mins":10,"in_secs":30}"#),
            Err(400)
        );
        assert!(m.deadline.is_none());
    }
}

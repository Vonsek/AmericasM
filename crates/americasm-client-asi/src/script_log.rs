//! What client scripts say: their `print` lines, their errors, and a notice when the watchdog
//! stopped one. Shown in the `F8` console and written to the client log.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use americasm_scripting::ScriptError;

/// The same error of the same resource is shown again only after this long: a handler that fails
/// fails every tick.
pub const REPEAT_AFTER: Duration = Duration::from_secs(10);
/// Different errors remembered for [`REPEAT_AFTER`].
const MAX_REMEMBERED: usize = 128;
/// Script lines written to the log file per second; the console shows all of them.
pub const FILE_LINES_PER_SECOND: u32 = 20;

/// Turns script errors into log lines, each error at most once per [`REPEAT_AFTER`].
#[derive(Default)]
pub struct ScriptErrorLog {
    shown: HashMap<String, (Instant, u32)>,
    stopped: BTreeSet<String>,
}

impl ScriptErrorLog {
    /// Log lines `(resource, text)` for an error and for the resources the watchdog has stopped
    /// so far (`quarantined`), each stop told once.
    pub fn lines(
        &mut self,
        err: &ScriptError,
        quarantined: &[String],
        now: Instant,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for name in quarantined {
            if self.stopped.insert(name.clone()) {
                let why = match err {
                    ScriptError::WatchdogTimeout {
                        resource,
                        elapsed_us,
                        budget_us,
                    } if resource == name => {
                        format!(" ({elapsed_us} us in one tick, the limit is {budget_us} us)")
                    }
                    _ => String::new(),
                };
                out.push((
                    name.clone(),
                    format!(
                        "STOPPED: it ran too long{why}. Nothing in it runs until it is restarted; \
                         add Wait() to long loops."
                    ),
                ));
            }
        }
        let (resource, text, key) = match err {
            ScriptError::WatchdogTimeout {
                resource,
                elapsed_us,
                budget_us,
            } => {
                // Already told above as a quarantine stop; never print both.
                if quarantined.iter().any(|name| name == resource) {
                    return out;
                }
                let text = format!(
                    "WARNING: a handler ran too long ({elapsed_us} us, the limit is {budget_us} us) \
                     and was stopped part-way; anything it did before that still happened. \
                     Split long loops with Wait(0)."
                );
                // Key without elapsed_us so repeated trips on the same resource share the repeat gate.
                let key = format!("{resource}\nWARNING: watchdog");
                (resource.clone(), text, key)
            }
            ScriptError::Runtime { resource, message } => {
                let text = format!(
                    "ERROR: {}",
                    americasm_scripting::error_hint::explain(message)
                );
                let key = format!("{resource}\n{text}");
                (resource.clone(), text, key)
            }
            other => {
                let resource = "script".to_owned();
                let text = format!("ERROR: {other}");
                let key = format!("{resource}\n{text}");
                (resource, text, key)
            }
        };
        let skipped = match self.shown.get_mut(&key) {
            Some((at, skipped)) if now.saturating_duration_since(*at) < REPEAT_AFTER => {
                *skipped += 1;
                return out;
            }
            Some((at, skipped)) => {
                *at = now;
                std::mem::take(skipped)
            }
            None => {
                if self.shown.len() >= MAX_REMEMBERED {
                    self.shown
                        .retain(|_, (at, _)| now.saturating_duration_since(*at) < REPEAT_AFTER);
                }
                if self.shown.len() >= MAX_REMEMBERED {
                    return out;
                }
                self.shown.insert(key, (now, 0));
                0
            }
        };
        let text = if skipped > 0 {
            format!("{text} (and {skipped} more times)")
        } else {
            text
        };
        out.push((resource, text));
        out
    }

    /// A resource was loaded again: its next stop is news.
    pub fn restarted(&mut self, resource: &str) {
        self.stopped.remove(resource);
    }
}

/// Counts the script lines written to the file this second.
#[derive(Default)]
pub struct FileLineGate {
    second: Option<Instant>,
    lines: u32,
}

impl FileLineGate {
    /// Whether one more line may be written now.
    pub fn admit(&mut self, now: Instant) -> bool {
        if self
            .second
            .is_none_or(|s| now.saturating_duration_since(s) >= Duration::from_secs(1))
        {
            self.second = Some(now);
            self.lines = 0;
        }
        self.lines += 1;
        self.lines <= FILE_LINES_PER_SECOND
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_error(message: &str) -> ScriptError {
        ScriptError::Runtime {
            resource: "jobs".to_owned(),
            message: message.to_owned(),
        }
    }

    #[test]
    fn a_misspelled_native_gets_its_hint_in_f8() {
        let mut log = ScriptErrorLog::default();
        let err =
            runtime_error("client.lua:4: attempt to call a nil value (global 'GetEntityCoord')");
        let lines = log.lines(&err, &[], Instant::now());
        assert!(
            lines[0].1.contains("did you mean GetEntityCoords?"),
            "{}",
            lines[0].1
        );
    }

    #[test]
    fn an_error_every_tick_is_told_once_per_interval() {
        let mut log = ScriptErrorLog::default();
        let t0 = Instant::now();
        let err = runtime_error("main.lua:3: boom");
        assert_eq!(
            log.lines(&err, &[], t0),
            [("jobs".to_owned(), "ERROR: main.lua:3: boom".to_owned())]
        );
        for ms in [16, 32, 48] {
            assert!(
                log.lines(&err, &[], t0 + Duration::from_millis(ms))
                    .is_empty()
            );
        }
        assert_eq!(log.lines(&runtime_error("other"), &[], t0).len(), 1);
        let again = log.lines(&err, &[], t0 + REPEAT_AFTER);
        assert_eq!(again[0].1, "ERROR: main.lua:3: boom (and 3 more times)");
    }

    #[test]
    fn a_stop_is_told_once_until_the_resource_restarts() {
        let mut log = ScriptErrorLog::default();
        let now = Instant::now();
        let err = ScriptError::WatchdogTimeout {
            resource: "jobs".to_owned(),
            elapsed_us: 900,
            budget_us: 480,
        };
        let stopped = ["jobs".to_owned(), "shop".to_owned()];
        let lines = log.lines(&err, &stopped, now);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0]
                .1
                .contains("900 us in one tick, the limit is 480 us")
        );
        assert!(lines[1].1.starts_with("STOPPED: it ran too long. "));
        assert!(log.lines(&err, &stopped, now).is_empty());
        log.restarted("jobs");
        assert_eq!(log.lines(&err, &stopped, now).len(), 1);
    }

    #[test]
    fn a_watchdog_trip_without_quarantine_warns_and_uses_the_repeat_gate() {
        let mut log = ScriptErrorLog::default();
        let t0 = Instant::now();
        let trip = |resource: &str, elapsed_us| ScriptError::WatchdogTimeout {
            resource: resource.to_owned(),
            elapsed_us,
            budget_us: 2000,
        };

        let first = log.lines(&trip("am-uptest", 3100), &[], t0);
        assert_eq!(
            first,
            [(
                "am-uptest".to_owned(),
                "WARNING: a handler ran too long (3100 us, the limit is 2000 us) \
                 and was stopped part-way; anything it did before that still happened. \
                 Split long loops with Wait(0)."
                    .to_owned()
            )]
        );

        for (ms, elapsed_us) in [(16, 3100), (32, 2950), (48, 3400)] {
            assert!(
                log.lines(
                    &trip("am-uptest", elapsed_us),
                    &[],
                    t0 + Duration::from_millis(ms),
                )
                .is_empty()
            );
        }

        let other = log.lines(&trip("jobs", 2500), &[], t0);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].0, "jobs");
        assert!(other[0].1.starts_with("WARNING: a handler ran too long "));

        let again = log.lines(&trip("am-uptest", 2800), &[], t0 + REPEAT_AFTER);
        assert_eq!(again.len(), 1);
        assert_eq!(
            again[0].1,
            "WARNING: a handler ran too long (2800 us, the limit is 2000 us) \
             and was stopped part-way; anything it did before that still happened. \
             Split long loops with Wait(0). (and 3 more times)"
        );
    }

    #[test]
    fn a_watchdog_trip_warns_only_for_unquarantined_resources() {
        let mut log = ScriptErrorLog::default();
        let now = Instant::now();
        let err = ScriptError::WatchdogTimeout {
            resource: "jobs".to_owned(),
            elapsed_us: 3100,
            budget_us: 2000,
        };

        // Another resource quarantined does not hide the warning for `jobs`.
        let lines = log.lines(&err, &["shop".to_owned()], now);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].0, "shop");
        assert!(lines[0].1.starts_with("STOPPED: "));
        assert_eq!(lines[1].0, "jobs");
        assert!(lines[1].1.starts_with("WARNING: "));

        // When `jobs` itself is quarantined, only STOPPED is emitted (never both).
        let mut log2 = ScriptErrorLog::default();
        let stopped = ["jobs".to_owned()];
        let lines = log2.lines(&err, &stopped, now);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].1.starts_with("STOPPED: "));
        assert!(log2.lines(&err, &stopped, now + REPEAT_AFTER).is_empty());
    }

    #[test]
    fn the_file_takes_a_bounded_number_of_lines_per_second() {
        let mut gate = FileLineGate::default();
        let t0 = Instant::now();
        let admitted = (0..100).filter(|_| gate.admit(t0)).count();
        assert_eq!(admitted, FILE_LINES_PER_SECOND as usize);
        assert!(gate.admit(t0 + Duration::from_secs(1)));
    }
}

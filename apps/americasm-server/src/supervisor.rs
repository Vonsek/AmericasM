//! Parent side of --supervise. Only the worker opens the game sockets or SQLite.
use super::{Ordering, SHUTDOWN};
use americasm_server::{
    BanList,
    server::maintenance::{RESTART_EXIT, Recovery},
};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn stopped() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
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

pub(super) fn run(config: &Path) -> Result<()> {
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
    let poll = Duration::from_millis(100);
    while !stopped() {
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
        if status.success() || stopped() {
            return Ok(());
        }
        if status.code() == Some(RESTART_EXIT) {
            tracing::info!("restarting after scheduled shutdown");
            continue;
        }
        let policy = Recovery::read(config)?;
        let now = Instant::now();
        if !policy.enabled || !budget.allow(now, policy.max_per_hour) {
            bail!("server exited with {status}, crash recovery disabled or at hourly limit");
        }
        crashes = crashes.saturating_add(1);
        last_crash = BanList::now_unix_secs();
        tracing::warn!(%status,crashes,?policy.backoff,"worker failed, waiting before restart");
        while !stopped() && now.elapsed() < policy.backoff {
            thread::sleep(poll);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
}

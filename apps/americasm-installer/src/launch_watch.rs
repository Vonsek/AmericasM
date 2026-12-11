//! Follows a game start from the Play launcher, so the player sees what the game is doing until
//! its first frame instead of a window that vanishes after a second.
//!
//! The mod writes how far each start got to `<data-mp>\boot-state.txt` (`stage=...` lines, see
//! the client's crash-loop guard). The launcher reads that file while the game process runs and
//! turns it into a step with words; a game that exits before its first frame becomes an error
//! with the last lines of the game's log.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Filename inside the multiplayer data folder that the mod updates during a start.
pub const BOOT_STATE_FILENAME: &str = "boot-state.txt";

/// With no word from the mod for this long, the launcher stops waiting and closes (an older mod
/// that does not write the file, or a data folder the launcher does not know).
pub const NO_REPORT_GIVE_UP: Duration = Duration::from_secs(90);

/// The launcher closes after this long even while the game still reports a start step.
pub const WATCH_LIMIT: Duration = Duration::from_secs(10 * 60);

/// After this long in one step, the launcher shows why a start can be slow.
pub const SLOW_STEP: Duration = Duration::from_secs(15);

/// How far a start got, as the launcher shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BootStep {
    /// The game process runs; the mod has not reported yet.
    Starting,
    /// The mod is loading into the game.
    LoadingMod,
    /// The mod is in; the game builds its shaders and opens its window.
    OpeningWindow,
    /// The first frame is on screen (or the start went further). The launcher can close.
    Open,
}

impl BootStep {
    /// Progress bar position for this step.
    pub const fn percent(self) -> u8 {
        match self {
            BootStep::Starting => 92,
            BootStep::LoadingMod => 95,
            BootStep::OpeningWindow => 97,
            BootStep::Open => 100,
        }
    }

    /// What the game was doing in this step, for "closed while ..." messages.
    pub const fn doing(self) -> &'static str {
        match self {
            BootStep::Starting => "starting",
            BootStep::LoadingMod => "loading AmericasM",
            BootStep::OpeningWindow => "opening its window",
            BootStep::Open => "running",
        }
    }
}

/// Reads the step from the text of `boot-state.txt`. `None` when the file has no known stage.
pub fn parse_boot_step(text: &str) -> Option<BootStep> {
    let mut stage = None;
    let mut overlay_active = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "stage" => stage = Some(value.trim().to_owned()),
            "overlay_active" => overlay_active = value.trim() == "1",
            _ => {}
        }
    }
    let step = match stage?.as_str() {
        "attached" => BootStep::LoadingMod,
        // Without the in-game drawing layer (switched off after failed starts) there is no first
        // frame to wait for: the game is as open as it gets.
        "hooks_installed" if !overlay_active => BootStep::Open,
        "hooks_installed" => BootStep::OpeningWindow,
        "overlay_first_present" | "connected" | "resources_done" | "in_world" | "clean_exit" => {
            BootStep::Open
        }
        _ => return None,
    };
    Some(step)
}

/// The step of the start that began at `started`, from `<data_dir>\boot-state.txt`. A file
/// older than the start belongs to an earlier one and gives `None`.
pub fn read_boot_step(data_dir: &Path, started: SystemTime) -> Option<BootStep> {
    let path = data_dir.join(BOOT_STATE_FILENAME);
    let modified = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
    // File times can trail the clock a little on some file systems.
    if modified + Duration::from_secs(2) < started {
        return None;
    }
    let mut text = String::new();
    fs::File::open(&path)
        .ok()?
        .take(4096)
        .read_to_string(&mut text)
        .ok()?;
    parse_boot_step(&text)
}

/// The launcher's status line, and an optional note under the bar, for `step` after `in_step`
/// in it.
pub fn describe(step: BootStep, in_step: Duration) -> (String, Option<&'static str>) {
    let slow = in_step >= SLOW_STEP;
    match step {
        BootStep::Starting => (
            "Starting the game...".to_owned(),
            slow.then_some("This is taking longer than usual. The window opens when it's ready."),
        ),
        BootStep::LoadingMod => ("Loading AmericasM into the game...".to_owned(), None),
        BootStep::OpeningWindow => (
            "Opening the game window...".to_owned(),
            slow.then_some(
                "Building shaders. The first start after a game or graphics driver update can take a few minutes.",
            ),
        ),
        BootStep::Open => ("The game is open.".to_owned(), None),
    }
}

/// The error text for a game that exited during `step`: what happened, the exit code and the
/// last lines of its log (for Copy details).
pub fn exit_report(step: BootStep, exit_code: Option<i32>, log_tail: &str) -> String {
    let code = match exit_code {
        Some(c) if !(0..=0xFFFF).contains(&c) => format!("exit code 0x{:08X}", c as u32),
        Some(c) => format!("exit code {c}"),
        None => "no exit code".to_owned(),
    };
    let mut text = format!("{GAME_CLOSED_MARKER} while {} ({code}).", step.doing());
    if !log_tail.is_empty() {
        text.push_str("\n\nLast lines of the game log:\n");
        text.push_str(log_tail);
    }
    text
}

/// Start of every [`exit_report`], so the launcher can tell this error from the others.
pub const GAME_CLOSED_MARKER: &str = "The game closed";

/// The last `max_lines` non-empty lines of the log at `path` (its last 16 KB at most), without
/// terminal colour codes.
pub fn log_tail(path: &Path, max_lines: usize) -> String {
    const MAX_BYTES: u64 = 16 * 1024;
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > MAX_BYTES && file.seek(SeekFrom::Start(len - MAX_BYTES)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = strip_ansi(&String::from_utf8_lossy(&bytes));
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    // A cut at the start of the window may leave half a line: drop it.
    let skip_first = usize::from(len > MAX_BYTES && lines.len() > max_lines);
    let start = lines.len().saturating_sub(max_lines).max(skip_first);
    lines[start..].join("\n")
}

/// Removes `ESC [ ... letter` sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for d in chars.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_map_to_launcher_steps() {
        let with = |stage: &str, overlay: u8| {
            parse_boot_step(&format!(
                "stage={stage}\noverlay_active={overlay}\nauto_join=0\n"
            ))
        };
        assert_eq!(with("attached", 0), Some(BootStep::LoadingMod));
        assert_eq!(with("hooks_installed", 1), Some(BootStep::OpeningWindow));
        assert_eq!(with("hooks_installed", 0), Some(BootStep::Open));
        assert_eq!(with("overlay_first_present", 1), Some(BootStep::Open));
        assert_eq!(with("in_world", 1), Some(BootStep::Open));
        assert_eq!(with("something_new", 1), None);
        assert_eq!(parse_boot_step("overlay_active=1\n"), None);
    }

    #[test]
    fn a_report_from_an_earlier_start_is_ignored() {
        let dir = std::env::temp_dir().join(format!("americasm_watch_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(BOOT_STATE_FILENAME),
            "stage=overlay_first_present\noverlay_active=1\n",
        )
        .unwrap();
        let now = SystemTime::now();
        assert_eq!(read_boot_step(&dir, now), Some(BootStep::Open));
        assert_eq!(read_boot_step(&dir, now + Duration::from_secs(60)), None);
        assert_eq!(read_boot_step(&dir.join("missing"), now), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_steps_explain_themselves() {
        assert_eq!(
            describe(BootStep::OpeningWindow, Duration::from_secs(3)).1,
            None
        );
        assert!(
            describe(BootStep::OpeningWindow, SLOW_STEP)
                .1
                .is_some_and(|n| n.contains("shaders"))
        );
        assert!(describe(BootStep::Starting, SLOW_STEP).1.is_some());
        assert_eq!(describe(BootStep::Open, SLOW_STEP).1, None);
    }

    #[test]
    fn an_early_exit_names_the_step_code_and_log() {
        let report = exit_report(BootStep::OpeningWindow, Some(-1073741819), "line a\nline b");
        assert!(report.starts_with(GAME_CLOSED_MARKER));
        assert!(report.contains("while opening its window"));
        assert!(report.contains("0xC0000005"));
        assert!(report.ends_with("line a\nline b"));
        assert_eq!(
            exit_report(BootStep::Starting, Some(1), ""),
            "The game closed while starting (exit code 1)."
        );
    }

    #[test]
    fn the_log_tail_has_no_colour_codes_or_blank_lines() {
        let dir = std::env::temp_dir().join(format!("americasm_tail_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("play.log");
        fs::write(
            &log,
            "one\n\n\u{1b}[2m2026\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m two\nthree\n",
        )
        .unwrap();
        assert_eq!(log_tail(&log, 2), "2026  INFO two\nthree");
        assert_eq!(log_tail(&log, 10), "one\n2026  INFO two\nthree");
        assert_eq!(log_tail(&dir.join("missing.log"), 5), "");
        let _ = fs::remove_dir_all(&dir);
    }
}

//! Server-owner switches for the singleplayer police: the police scanner and dispatch chatter
//! (`police_chatter`, off unless the owner turns it on) and the wanted level (`enable_wanted_police`).
//!
//! The scanner mute is an engine counter, so it is set once and taken back once. The wanted cap is
//! reset to 6 by the engine on each start, so it is set again every few seconds.

use std::time::{Duration, Instant};

/// Audio flag index of `PoliceScannerDisabled`.
const POLICE_SCANNER_DISABLED: i32 = 7;
/// How often the wanted cap and the wanted level are set again while wanted is off.
const WANTED_REFRESH: Duration = Duration::from_secs(2);

/// What [`PoliceQuiet::step`] asks for this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoliceCalls {
    /// `Some(true)` mutes the scanner, `Some(false)` takes the mute back.
    pub scanner_mute: Option<bool>,
    /// Cap the wanted level at 0 and clear the local player's.
    pub clear_wanted: bool,
}

#[derive(Debug, Default)]
pub struct PoliceQuiet {
    scanner_muted: bool,
    last_wanted_clear: Option<Instant>,
}

impl PoliceQuiet {
    /// `chatter_on`: the server's `police_chatter` switch. `wanted_on`: its `enable_wanted_police`.
    pub fn step(&mut self, chatter_on: bool, wanted_on: bool, now: Instant) -> PoliceCalls {
        let mut calls = PoliceCalls::default();
        if self.scanner_muted == chatter_on {
            self.scanner_muted = !chatter_on;
            calls.scanner_mute = Some(self.scanner_muted);
        }
        if wanted_on {
            self.last_wanted_clear = None;
        } else if self
            .last_wanted_clear
            .is_none_or(|t| now.saturating_duration_since(t) >= WANTED_REFRESH)
        {
            self.last_wanted_clear = Some(now);
            calls.clear_wanted = true;
        }
        calls
    }
}

/// Whether a replicated convar value turns a switch on.
pub fn convar_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "on" | "yes"
        )
    })
}

/// Runs the calls on the game.
///
/// # Safety
/// `base` is the running title image, the RVAs come from its verified signatures, `local_ped` is
/// the live local player ped, and this runs on the game's script thread.
pub unsafe fn apply(
    base: usize,
    cv: &crate::discovery::ResolvedCombatVehicleSync,
    local_ped: usize,
    calls: PoliceCalls,
) {
    if let (Some(on), Some(rva)) = (calls.scanner_mute, cv.audio_set_flag) {
        type SetFlag = unsafe extern "C" fn(i32, u8);
        let f: SetFlag = unsafe { std::mem::transmute(base + rva) };
        unsafe { f(POLICE_SCANNER_DISABLED, u8::from(on)) };
        crate::diag_log::log("police_quiet", &format!("scanner_muted={on}"));
    }
    if calls.clear_wanted {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            crate::diag_log::log(
                "police_quiet",
                &format!(
                    "wanted_off max_fn={} level_fn={} ped={}",
                    cv.set_max_wanted_level.is_some(),
                    cv.ped_set_wanted_level.is_some(),
                    local_ped != 0
                ),
            );
        });
        if let Some(rva) = cv.set_max_wanted_level {
            type SetMax = unsafe extern "C" fn(i32);
            let f: SetMax = unsafe { std::mem::transmute(base + rva) };
            unsafe { f(0) };
        }
        if local_ped != 0
            && let Some(rva) = cv.ped_set_wanted_level
        {
            type SetLevel = unsafe extern "C" fn(usize, i32, u8, u8, u8);
            let f: SetLevel = unsafe { std::mem::transmute(base + rva) };
            unsafe { f(local_ped, 0, 1, 1, 1) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_is_muted_once_and_given_back_once() {
        let mut q = PoliceQuiet::default();
        let t = Instant::now();
        assert_eq!(q.step(false, true, t).scanner_mute, Some(true));
        assert_eq!(q.step(false, true, t).scanner_mute, None);
        assert_eq!(q.step(true, true, t).scanner_mute, Some(false));
        assert_eq!(q.step(true, true, t).scanner_mute, None);
    }

    #[test]
    fn wanted_is_cleared_every_two_seconds_only_while_off() {
        let mut q = PoliceQuiet::default();
        let t = Instant::now();
        assert!(q.step(false, false, t).clear_wanted);
        assert!(
            !q.step(false, false, t + Duration::from_millis(500))
                .clear_wanted
        );
        assert!(
            q.step(false, false, t + Duration::from_secs(2))
                .clear_wanted
        );
        assert!(!q.step(false, true, t + Duration::from_secs(9)).clear_wanted);
    }

    #[test]
    fn chatter_switch_reads_common_true_values() {
        assert!(convar_on(Some("true")));
        assert!(convar_on(Some(" 1 ")));
        assert!(!convar_on(Some("false")));
        assert!(!convar_on(None));
    }
}

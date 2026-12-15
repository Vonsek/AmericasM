//! Home screen greeting: one is picked at random each time the game starts.

use std::sync::OnceLock;

/// Greetings shown as the home screen headline.
pub(super) const SPLASH_LINES: &[&str] = &[
    "Welcome.",
    "Hi.",
    "Hey there.",
    "Welcome back.",
    "Good to see you.",
    "Hello.",
];

/// Greeting for the time of day, added to the pool: morning 05-12, afternoon 12-18, evening
/// otherwise.
pub(super) const fn time_greeting(hour: u8) -> &'static str {
    match hour {
        5..=11 => "Good morning.",
        12..=17 => "Good afternoon.",
        _ => "Good evening.",
    }
}

/// Local hour (0-23); UTC off Windows.
fn local_hour() -> u8 {
    #[cfg(windows)]
    {
        let mut st = windows_sys::Win32::Foundation::SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        // SAFETY: GetLocalTime only writes the SYSTEMTIME it is given.
        unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&raw mut st) };
        st.wHour as u8
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        ((secs / 3600) % 24) as u8
    }
}

/// Greeting shown on this run: chosen once per game start, then fixed until the game closes.
pub(super) fn splash_line() -> &'static str {
    static PICK: OnceLock<&'static str> = OnceLock::new();
    PICK.get_or_init(|| {
        if cfg!(test) {
            return SPLASH_LINES[0];
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        // Mix the clock so neighbouring starts don't land on neighbouring greetings.
        let mut x = nanos ^ u64::from(std::process::id()).rotate_left(32);
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        let index = (x % (SPLASH_LINES.len() as u64 + 1)) as usize;
        SPLASH_LINES
            .get(index)
            .copied()
            .unwrap_or_else(|| time_greeting(local_hour()))
    })
}

#[cfg(test)]
mod tests {
    use super::super::{OverlayCanvas, OverlayFont};
    use super::SPLASH_LINES;

    #[test]
    fn every_greeting_fits_the_headline() {
        // (title px, narrowest left column at that size) from the hero layout.
        for (px, max_w) in [(36, 860 - 24 * 2 - 324 - 28), (44, 1200 - 36 * 2 - 376 - 28)] {
            let timed = [0, 12, 18].map(super::time_greeting);
            for line in SPLASH_LINES.iter().chain(&timed) {
                let (w, _) = OverlayCanvas::measure_text(line, OverlayFont::Outfit, px, 700);
                assert!(w <= max_w, "{line:?} is {w} px wide at {px} px, more than {max_w}");
            }
        }
    }
}

//! "Report a bug" in the game: `bug <what happened>` in the `F8` console (or its "Report bug"
//! button) sends the developers the player's line, a screenshot of what they saw, the server's
//! name and the recent game logs.
//!
//! The game itself sends nothing. It leaves a request in `<data-mp>\bug-reports\outbox\` (the
//! format of `americasm_installer::bug_report::PlayerRequest`: `<id>.txt` with `key=value`
//! lines, `<id>.jpg` beside it) and starts `AmericasM.exe --send-bug-reports` in the background.
//! The launcher's code anonymises the logs and posts the report to the same intake as crash
//! reports, which files it as its own GitHub issue. When that can't run (offline, no launcher
//! found), the request waits and the launcher sends it on its next start.
//!
//! The screenshot is taken by the overlay's present hook one frame after the console closed
//! ([`want_shot`] / [`store_shot`]), scaled down to at most [`SHOT_MAX_W`] wide and saved as
//! JPEG under [`MAX_SHOT_BYTES`].

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Folder inside `data-mp` the launcher reads requests from.
pub const OUTBOX: &str = "bug-reports/outbox";
/// First line of a request file (the launcher checks it).
pub const SCHEMA: &str = "americasm.playerreport/1";
/// Largest JPEG the launcher sends along.
pub const MAX_SHOT_BYTES: usize = 290 * 1024;
/// Widest screenshot kept (pixels).
pub const SHOT_MAX_W: u32 = 1280;
/// Longest line a player can write.
pub const MAX_NOTE_CHARS: usize = 300;
/// How long the console waits for the screenshot before sending without one.
const SHOT_WAIT: Duration = Duration::from_millis(2500);
/// The console needs a frame or two to leave the screen before the picture is taken.
const SHOT_DELAY: Duration = Duration::from_millis(250);
/// How long the background sender may take before the player is told it will go later.
#[cfg_attr(not(windows), allow(dead_code))]
const SEND_WAIT: Duration = Duration::from_secs(45);

static SHOT_WANTED: AtomicBool = AtomicBool::new(false);
static SHOT: Mutex<Option<Shot>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// A scaled-down RGB picture of the screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shot {
    pub width: u32,
    pub height: u32,
    /// `width * height * 3` bytes, top row first.
    pub rgb: Vec<u8>,
}

/// Layout of the swapchain's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
    Rgba8,
    Bgra8,
    Rgb10A2,
}

/// The present hook asks this every frame: true once, when a bug report wants a screenshot.
pub fn want_shot() -> bool {
    SHOT_WANTED.swap(false, Ordering::AcqRel)
}

/// The present hook hands the captured frame here.
pub fn store_shot(shot: Shot) {
    if let Ok(mut s) = SHOT.lock() {
        *s = Some(shot);
    }
}

/// Scales a mapped swapchain copy (`pitch` bytes a row, 4 bytes a pixel) down to at most
/// `max_w` wide by keeping every n-th pixel, as RGB.
pub fn scale_frame(
    src: &[u8],
    width: u32,
    height: u32,
    pitch: usize,
    layout: PixelLayout,
    max_w: u32,
) -> Option<Shot> {
    if width == 0 || height == 0 || pitch < width as usize * 4 {
        return None;
    }
    if src.len() < pitch * (height as usize - 1) + width as usize * 4 {
        return None;
    }
    let step = width.div_ceil(max_w.max(1)).max(1);
    let (w, h) = (width / step, height / step);
    if w == 0 || h == 0 {
        return None;
    }
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        let row = (y * step) as usize * pitch;
        for x in 0..w {
            let p = row + (x * step) as usize * 4;
            let px = &src[p..p + 4];
            let (r, g, b) = match layout {
                PixelLayout::Rgba8 => (px[0], px[1], px[2]),
                PixelLayout::Bgra8 => (px[2], px[1], px[0]),
                PixelLayout::Rgb10A2 => {
                    let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                    let c = |s: u32| (((v >> s) & 0x3FF) * 255 / 1023) as u8;
                    (c(0), c(10), c(20))
                }
            };
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    Some(Shot {
        width: w,
        height: h,
        rgb,
    })
}

/// Halves a picture (for a JPEG that came out too big).
fn halve(s: &Shot) -> Option<Shot> {
    let (w, h) = (s.width / 2, s.height / 2);
    if w < 160 || h < 90 {
        return None;
    }
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = ((y * 2) * s.width as usize + x * 2) * 3;
            rgb.extend_from_slice(&s.rgb[p..p + 3]);
        }
    }
    Some(Shot {
        width: w,
        height: h,
        rgb,
    })
}

/// JPEG under [`MAX_SHOT_BYTES`]: lower quality first, then half the size.
pub fn encode_jpeg(shot: &Shot) -> Option<Vec<u8>> {
    let mut cur = shot.clone();
    loop {
        for q in [80u8, 65, 50] {
            let (Ok(w), Ok(h)) = (u16::try_from(cur.width), u16::try_from(cur.height)) else {
                return None;
            };
            let mut out = Vec::new();
            let enc = jpeg_encoder::Encoder::new(&mut out, q);
            if enc
                .encode(&cur.rgb, w, h, jpeg_encoder::ColorType::Rgb)
                .is_ok()
                && out.len() <= MAX_SHOT_BYTES
            {
                return Some(out);
            }
        }
        cur = halve(&cur)?;
    }
}

/// The player's line, on one line and short.
pub fn clean_note(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NOTE_CHARS)
        .collect()
}

fn one_line(s: &str, max: usize) -> String {
    clean_note(s).chars().take(max).collect()
}

fn new_id() -> String {
    let mut h = blake3::Hasher::new();
    h.update(
        &SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            .to_le_bytes(),
    );
    h.update(&std::process::id().to_le_bytes());
    h.update(b"player-report");
    h.finalize().to_hex()[..16].to_owned()
}

/// Writes the request (and its screenshot) into `<data_mp>\bug-reports\outbox\`.
pub fn write_request(
    data_mp: &Path,
    note: &str,
    server: &str,
    jpeg: Option<&[u8]>,
) -> std::io::Result<PathBuf> {
    let dir = data_mp.join(OUTBOX);
    std::fs::create_dir_all(&dir)?;
    let id = new_id();
    if let Some(j) = jpeg.filter(|j| j.len() <= MAX_SHOT_BYTES) {
        std::fs::write(dir.join(format!("{id}.jpg")), j)?;
    }
    // Where this game writes its log, so the launcher reads this log (a sandbox or portable
    // install keeps it outside AppData).
    let log_dirs: Vec<String> = log_dirs()
        .iter()
        .filter(|p| p.is_absolute())
        .take(4)
        .map(|p| p.display().to_string())
        .filter(|s| !s.contains('|') && !s.contains('\n'))
        .collect();
    let text = format!(
        "schema={SCHEMA}\ncreated_utc={}\nclient_version={}\nserver={}\nnote={}\nlog_dirs={}\n",
        crate::diag_log::format_utc_timestamp(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        ),
        crate::diag_log::CLIENT_VERSION,
        one_line(server, 80),
        clean_note(note),
        log_dirs.join("|"),
    );
    // The text goes last: the launcher only picks up requests whose `.txt` exists.
    let tmp = dir.join(format!("{id}.txt.tmp"));
    let path = dir.join(format!("{id}.txt"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

#[cfg(not(test))]
fn log_dirs() -> Vec<PathBuf> {
    crate::diag_log::log_dirs()
}

#[cfg(test)]
fn log_dirs() -> Vec<PathBuf> {
    vec![std::env::temp_dir()]
}

/// `AmericasM.exe` (the launcher) for `data_mp`: beside it in the AppData layout, else the
/// default AppData folder.
pub fn launcher_exe(data_mp: &Path) -> Option<PathBuf> {
    let mut c: Vec<PathBuf> = Vec::new();
    if let Some(root) = data_mp.parent() {
        c.push(root.join("AmericasM.app").join("AmericasM.exe"));
    }
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        c.push(
            PathBuf::from(la)
                .join("AmericasM")
                .join("AmericasM.app")
                .join("AmericasM.exe"),
        );
    }
    c.into_iter().find(|p| p.is_file())
}

#[cfg(windows)]
fn run_sender(exe: &Path) -> Option<bool> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = std::process::Command::new(exe)
        .arg("--send-bug-reports")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let until = Instant::now() + SEND_WAIT;
    while Instant::now() < until {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st.success());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // Still sending: it finishes on its own.
    None
}

#[cfg(not(windows))]
fn run_sender(_exe: &Path) -> Option<bool> {
    None
}

/// Takes the screenshot, saves the request and starts the sender. Runs on its own thread;
/// tells the player how it went with a toast and a console line.
pub fn submit(note: String, server: String, data_mp: PathBuf) {
    let note = clean_note(&note);
    if note.chars().count() < 4 {
        crate::overlay_d3d12::push_console_log(
            "USAGE: bug <what happened>   e.g. bug my car fell through the road at the airport"
                .to_owned(),
        );
        return;
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        crate::overlay_d3d12::push_console_log(
            "A bug report is already being sent. Try again in a moment.".to_owned(),
        );
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("americasm-bug-report".to_owned())
        .spawn(move || {
            let say = |s: &str| {
                crate::overlay_d3d12::push_console_log(s.to_owned());
                crate::overlay_d3d12::push_toast(s.to_owned());
            };
            if let Ok(mut s) = SHOT.lock() {
                *s = None;
            }
            std::thread::sleep(SHOT_DELAY);
            SHOT_WANTED.store(true, Ordering::Release);
            let until = Instant::now() + SHOT_WAIT;
            let mut shot = None;
            while Instant::now() < until {
                if let Some(s) = SHOT.lock().ok().and_then(|mut g| g.take()) {
                    shot = Some(s);
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            SHOT_WANTED.store(false, Ordering::Release);
            let jpeg = shot.as_ref().and_then(encode_jpeg);
            crate::diag_log::log(
                "player_report",
                &format!(
                    "note_chars={} screenshot={}",
                    note.chars().count(),
                    jpeg.as_ref().map_or(0, Vec::len)
                ),
            );
            crate::diag_log::flush(Duration::from_secs(1));
            match write_request(&data_mp, &note, &server, jpeg.as_deref()) {
                Err(e) => say(&format!("Couldn't save the bug report: {e}")),
                Ok(_) => match launcher_exe(&data_mp).and_then(|exe| run_sender(&exe)) {
                    Some(true) => say("Bug report sent to the developers. Thanks for helping!"),
                    _ => say(
                        "Bug report saved. It is sent in the background, or the next time the launcher opens.",
                    ),
                },
            }
            BUSY.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        BUSY.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_every_layout_to_rgb() {
        // 4x2 frame, pitch 20 (padding), each pixel (10, 20, 30).
        let mut src = vec![0u8; 20 * 2];
        for y in 0..2 {
            for x in 0..4 {
                let p = y * 20 + x * 4;
                src[p..p + 4].copy_from_slice(&[10, 20, 30, 255]);
            }
        }
        let s = scale_frame(&src, 4, 2, 20, PixelLayout::Rgba8, 2).unwrap();
        assert_eq!((s.width, s.height), (2, 1));
        assert_eq!(s.rgb, vec![10, 20, 30, 10, 20, 30]);
        let s = scale_frame(&src, 4, 2, 20, PixelLayout::Bgra8, 8).unwrap();
        assert_eq!((s.width, s.height), (4, 2));
        assert_eq!(&s.rgb[..3], &[30, 20, 10]);
        let v: u32 = 1023 | (512 << 20);
        let src: Vec<u8> = v.to_le_bytes().to_vec();
        let s = scale_frame(&src, 1, 1, 4, PixelLayout::Rgb10A2, 8).unwrap();
        assert_eq!(s.rgb, vec![255, 0, 127]);
        assert!(scale_frame(&src, 2, 1, 4, PixelLayout::Rgba8, 8).is_none());
    }

    #[test]
    fn jpeg_fits_and_requests_match_the_launcher_format() {
        // Noise compresses badly: the encoder has to shrink it.
        let (w, h) = (1280u32, 720u32);
        let mut x: u32 = 1;
        let rgb: Vec<u8> = (0..w * h * 3)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x >> 16) as u8
            })
            .collect();
        let j = encode_jpeg(&Shot {
            width: w,
            height: h,
            rgb,
        })
        .unwrap();
        assert!(j.len() <= MAX_SHOT_BYTES);
        assert_eq!(&j[..3], &[0xFF, 0xD8, 0xFF]);

        let d = std::env::temp_dir().join(format!("am-player-report-{}", new_id()));
        let p = write_request(&d, "car\nfell   through", "SixLife RP", Some(&j)).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("schema=americasm.playerreport/1\n"));
        assert!(text.contains("\nnote=car fell through\n"));
        assert!(text.contains("\nserver=SixLife RP\n"));
        assert!(text.contains("\nlog_dirs="));
        let id = p.file_stem().unwrap().to_str().unwrap();
        assert_eq!(id.len(), 16);
        assert!(d.join(OUTBOX).join(format!("{id}.jpg")).is_file());
        let _ = std::fs::remove_dir_all(d);
    }
}

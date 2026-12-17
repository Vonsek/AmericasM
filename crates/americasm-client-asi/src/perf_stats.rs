//! What the client itself costs the game, per frame: written to the diag log every 30 s as one
//! `perf_30s` line next to `health_30s`.
//!
//! - `frame`: time between two `Present` calls (the game's real frame time, as the player sees it).
//! - `present_hook`: time our `Present` hook adds to the render thread (overlay raster, copy, GPU
//!   commands).
//! - `present_parts`: where that time goes, as `p50/p95/max(n)` in ms over the frames that reached
//!   each part: `setup` (swapchain, device, queue and compositor checks), `ui` (overlay state
//!   lock held: dirty check and raster), `copy` (changed pixels into the upload buffer), `gpu`
//!   (recording, submitting and signalling the overlay commands). `busy_skips` counts frames that
//!   drew no overlay because the GPU still used the resources the frame needed, `upload_defers`
//!   frames that blended the previous overlay pixels because the next upload buffer was still in
//!   use (the change shows a frame later), `lock_misses` frames that drew no overlay because
//!   another thread held the overlay state.
//! - `overlay`: how often the overlay was re-rasterized and uploaded, how many bytes went to the
//!   GPU, how many pixels were blended, and how many frames needed no GPU work at all.
//! - `tick`: time our hook after the game's script update adds to the main thread, with its two
//!   biggest parts, the client Lua resources (`lua`) and remote player/vehicle sync (`wsync`).
//!
//! Recording never blocks the game: each thread records into its own lock, taken with `try_lock`,
//! and a sample is dropped if the reporter holds it at that moment.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::net_feel::{FramePercentiles, FrameTimeStats};

#[derive(Default)]
struct RenderThreadStats {
    frame: FrameTimeStats,
    present_hook: FrameTimeStats,
    raster: FrameTimeStats,
    part_setup: FrameTimeStats,
    part_ui: FrameTimeStats,
    part_copy: FrameTimeStats,
    part_gpu: FrameTimeStats,
    busy_skips: u32,
    upload_defers: u32,
    lock_misses: u32,
    last_present: Option<Instant>,
    long_frames: u32,
    renders: u32,
    uploads: u32,
    upload_bytes: u64,
    blends: u32,
    blend_pixels: u64,
    idle_frames: u32,
}

#[derive(Default)]
struct MainThreadStats {
    tick: FrameTimeStats,
    lua: FrameTimeStats,
    wsync: FrameTimeStats,
}

/// A frame at least this long gets a `long_frame` line.
const LONG_FRAME: Duration = Duration::from_millis(400);
/// How many `long_frame` lines one session writes.
const LONG_FRAME_LINES: u32 = 40;

fn render_stats() -> &'static Mutex<RenderThreadStats> {
    static S: OnceLock<Mutex<RenderThreadStats>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(RenderThreadStats::default()))
}

fn main_stats() -> &'static Mutex<MainThreadStats> {
    static S: OnceLock<Mutex<MainThreadStats>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(MainThreadStats::default()))
}

fn ms(d: Duration) -> f32 {
    d.as_secs_f32() * 1000.0
}

fn with_render(f: impl FnOnce(&mut RenderThreadStats)) {
    if let Ok(mut s) = render_stats().try_lock() {
        f(&mut s);
    }
}

fn with_main(f: impl FnOnce(&mut MainThreadStats)) {
    if let Ok(mut s) = main_stats().try_lock() {
        f(&mut s);
    }
}

/// One `Present` hook ran for `spent`, entered at `entered`.
pub fn record_present_hook(entered: Instant, spent: Duration) {
    crate::diag_probes::note_present(entered);
    with_render(|s| {
        if let Some(prev) = s.last_present.replace(entered) {
            let dt = entered.saturating_duration_since(prev);
            // Gaps over 2 s are loading, alt-tab or a breakpoint, not frames.
            if dt <= Duration::from_secs(2) {
                s.frame.record_ms(ms(dt));
                // A frame this long is a stall the player sees: its own line, so the log
                // shows what ran around it. Not many: a session has a handful.
                if dt >= LONG_FRAME && s.long_frames < LONG_FRAME_LINES {
                    s.long_frames += 1;
                    crate::diag_log::log(
                        "long_frame",
                        &format!("ms={:.0} n={}", ms(dt), s.long_frames),
                    );
                }
            }
        }
        s.present_hook.record_ms(ms(spent));
    });
}

/// One part of a `Present` hook (see the module docs, `present_parts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentPart {
    Setup,
    Ui,
    Copy,
    Gpu,
}

/// `part` of the current `Present` hook took `spent`.
pub fn record_present_part(part: PresentPart, spent: Duration) {
    with_render(|s| {
        let stats = match part {
            PresentPart::Setup => &mut s.part_setup,
            PresentPart::Ui => &mut s.part_ui,
            PresentPart::Copy => &mut s.part_copy,
            PresentPart::Gpu => &mut s.part_gpu,
        };
        stats.record_ms(ms(spent));
    });
}

/// The GPU still used the resources this frame needed, so the frame drew no overlay.
pub fn record_busy_skip() {
    with_render(|s| s.busy_skips = s.busy_skips.saturating_add(1));
}

/// The next upload buffer was still in use: this frame blended the previous overlay pixels.
pub fn record_upload_deferred() {
    with_render(|s| s.upload_defers = s.upload_defers.saturating_add(1));
}

/// Another thread held the overlay state, so this frame drew no overlay.
pub fn record_state_lock_miss() {
    with_render(|s| s.lock_misses = s.lock_misses.saturating_add(1));
}

/// The overlay canvas was re-rasterized in `spent`.
pub fn record_overlay_raster(spent: Duration) {
    with_render(|s| {
        s.renders = s.renders.saturating_add(1);
        s.raster.record_ms(ms(spent));
    });
}

/// `bytes` of canvas were copied for upload to the GPU.
pub fn record_overlay_upload(bytes: u64) {
    with_render(|s| {
        s.uploads = s.uploads.saturating_add(1);
        s.upload_bytes = s.upload_bytes.saturating_add(bytes);
    });
}

/// The overlay was blended over `pixels` of the frame (0 for an upload-only frame).
pub fn record_overlay_blend(pixels: u64) {
    with_render(|s| {
        if pixels > 0 {
            s.blends = s.blends.saturating_add(1);
            s.blend_pixels = s.blend_pixels.saturating_add(pixels);
        }
    });
}

/// The overlay was empty and unchanged: no GPU work this frame.
pub fn record_overlay_idle_frame() {
    with_render(|s| s.idle_frames = s.idle_frames.saturating_add(1));
}

/// One main-thread tick hook took `spent`.
pub fn record_tick(spent: Duration) {
    with_main(|s| s.tick.record_ms(ms(spent)));
}

/// Client Lua resources took `spent` this tick.
pub fn record_lua(spent: Duration) {
    with_main(|s| s.lua.record_ms(ms(spent)));
}

/// Remote player and vehicle sync took `spent` this tick.
pub fn record_world_sync(spent: Duration) {
    with_main(|s| s.wsync.record_ms(ms(spent)));
}

fn fmt_pct(name: &str, p: &FramePercentiles) -> String {
    format!(
        "{name}_ms p50={:.2} p95={:.2} p99={:.2} max={:.2} n={}",
        p.p50_ms, p.p95_ms, p.p99_ms, p.max_ms, p.frames
    )
}

/// `name=p50/p95/max(n)` in ms.
fn fmt_short(name: &str, p: &FramePercentiles) -> String {
    format!(
        "{name}={:.2}/{:.2}/{:.2}({})",
        p.p50_ms, p.p95_ms, p.max_ms, p.frames
    )
}

/// Everything recorded since the last report as one log line, and starts a new period.
pub fn take_report_line() -> String {
    let (frame, present, raster, renders, uploads, upload_bytes, blends, blend_px, idle, parts) = {
        let mut s = render_stats()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let parts = format!(
            "present_parts {} {} {} {} busy_skips={} upload_defers={} lock_misses={}",
            fmt_short("setup", &s.part_setup.take_percentiles()),
            fmt_short("ui", &s.part_ui.take_percentiles()),
            fmt_short("copy", &s.part_copy.take_percentiles()),
            fmt_short("gpu", &s.part_gpu.take_percentiles()),
            s.busy_skips,
            s.upload_defers,
            s.lock_misses,
        );
        s.busy_skips = 0;
        s.upload_defers = 0;
        s.lock_misses = 0;
        let out = (
            s.frame.take_percentiles(),
            s.present_hook.take_percentiles(),
            s.raster.take_percentiles(),
            s.renders,
            s.uploads,
            s.upload_bytes,
            s.blends,
            s.blend_pixels,
            s.idle_frames,
            parts,
        );
        s.renders = 0;
        s.uploads = 0;
        s.upload_bytes = 0;
        s.blends = 0;
        s.blend_pixels = 0;
        s.idle_frames = 0;
        out
    };
    let (tick, lua, wsync) = {
        let mut s = main_stats()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            s.tick.take_percentiles(),
            s.lua.take_percentiles(),
            s.wsync.take_percentiles(),
        )
    };
    // Safe-read page-cache misses since the last line, all threads (each is answered from the
    // working set or by a `VirtualQuery` call).
    static LAST_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let misses_total = crate::discovery::page_cache_misses();
    let page_misses = misses_total
        .saturating_sub(LAST_MISSES.swap(misses_total, std::sync::atomic::Ordering::Relaxed));
    let avg_blend_mpx = if blends > 0 {
        blend_px as f64 / f64::from(blends) / 1_000_000.0
    } else {
        0.0
    };
    format!(
        "{} hitches={} | {} | {parts} | overlay renders={renders} {} uploads={uploads} upload_mb={:.1} blends={blends} blend_mpx_avg={avg_blend_mpx:.2} idle_frames={idle} | {} | {} | {} | page_misses={page_misses}",
        fmt_pct("frame", &frame),
        frame.hitches,
        fmt_pct("present_hook", &present),
        fmt_pct("raster", &raster),
        upload_bytes as f64 / (1024.0 * 1024.0),
        fmt_pct("tick", &tick),
        fmt_pct("lua", &lua),
        fmt_pct("wsync", &wsync),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_line_carries_every_metric_and_resets() {
        let t0 = Instant::now();
        record_present_hook(t0, Duration::from_micros(300));
        record_present_hook(t0 + Duration::from_millis(16), Duration::from_micros(500));
        record_overlay_raster(Duration::from_micros(800));
        record_overlay_upload(4 * 1024 * 1024);
        record_overlay_blend(250_000);
        record_overlay_idle_frame();
        record_present_part(PresentPart::Setup, Duration::from_micros(100));
        record_present_part(PresentPart::Ui, Duration::from_micros(700));
        record_present_part(PresentPart::Copy, Duration::from_micros(200));
        record_present_part(PresentPart::Gpu, Duration::from_micros(50));
        record_busy_skip();
        record_upload_deferred();
        record_state_lock_miss();
        record_tick(Duration::from_micros(900));
        record_lua(Duration::from_micros(200));
        record_world_sync(Duration::from_micros(100));
        let line = take_report_line();
        for key in [
            "frame_ms p50=16.00",
            "present_hook_ms",
            "overlay renders=1",
            "uploads=1 upload_mb=4.0",
            "blends=1 blend_mpx_avg=0.25",
            "idle_frames=1",
            "present_parts setup=0.10/0.10/0.10(1) ui=0.70/0.70/0.70(1)",
            "copy=0.20/0.20/0.20(1) gpu=0.05/0.05/0.05(1) busy_skips=1 upload_defers=1 lock_misses=1",
            "tick_ms p50=0.90",
            "lua_ms p50=0.20",
            "wsync_ms p50=0.10",
        ] {
            assert!(line.contains(key), "missing {key} in {line}");
        }
        let next = take_report_line();
        assert!(next.contains("overlay renders=0"), "{next}");
        assert!(next.contains("idle_frames=0"), "{next}");
        assert!(next.contains("ui=0.00/0.00/0.00(0)"), "{next}");
        assert!(
            next.contains("busy_skips=0 upload_defers=0 lock_misses=0"),
            "{next}"
        );
    }
}

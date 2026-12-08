//! Windows WASAPI shared-mode microphone capture & stereo speaker playback backend.
//!
//! All `unsafe` COM FFI calls are isolated strictly inside this module with explicit
//! `// SAFETY:` invariants. Audio threads communicate with the multiplayer network loop
//! exclusively via lock-free [`SpscPcmRing`] buffers and gracefully fall back to headless
//! operation if no audio device is present or COM initialization fails.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use crate::opus::OPUS_SAMPLE_RATE_HZ;
use crate::ring::SpscPcmRing;

/// Selects whether [`WasapiBackend`] opens live Windows WASAPI endpoints or runs headless.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum AudioBackendMode {
    /// Attempt live WASAPI microphone & speaker streams; fall back gracefully if unavailable.
    #[default]
    AutoWasapi,
    /// Never open OS audio hardware (deterministic mode for headless servers & unit tests).
    Headless,
}

/// Manages optional background WASAPI capture and render threads bridged via lock-free rings.
pub struct WasapiBackend {
    mode: AudioBackendMode,
    stop: Arc<AtomicBool>,
    capture_active: Arc<AtomicBool>,
    playback_active: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    playback_thread: Option<JoinHandle<()>>,
}

impl WasapiBackend {
    /// Starts the audio backend according to `mode`.
    ///
    /// In [`AudioBackendMode::AutoWasapi`] on Windows, spawns dedicated capture and playback
    /// threads that open the default communications/console endpoints (falling back cleanly
    /// without panicking if no hardware is attached).
    pub fn start(
        mode: AudioBackendMode,
        capture_ring: Arc<SpscPcmRing>,
        playback_ring: Arc<SpscPcmRing>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let capture_active = Arc::new(AtomicBool::new(false));
        let playback_active = Arc::new(AtomicBool::new(false));

        if mode == AudioBackendMode::Headless {
            return Self {
                mode,
                stop,
                capture_active,
                playback_active,
                capture_thread: None,
                playback_thread: None,
            };
        }

        #[cfg(windows)]
        {
            let stop_cap = Arc::clone(&stop);
            let act_cap = Arc::clone(&capture_active);
            let capture_thread = thread::Builder::new()
                .name("americasm-voice-capture".to_owned())
                .spawn(move || {
                    win_wasapi::run_capture_loop(capture_ring, stop_cap, act_cap);
                })
                .ok();

            let stop_play = Arc::clone(&stop);
            let act_play = Arc::clone(&playback_active);
            let playback_thread = thread::Builder::new()
                .name("americasm-voice-playback".to_owned())
                .spawn(move || {
                    win_wasapi::run_playback_loop(playback_ring, stop_play, act_play);
                })
                .ok();

            Self {
                mode,
                stop,
                capture_active,
                playback_active,
                capture_thread,
                playback_thread,
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (capture_ring, playback_ring);
            Self {
                mode: AudioBackendMode::Headless,
                stop,
                capture_active,
                playback_active,
                capture_thread: None,
                playback_thread: None,
            }
        }
    }

    pub fn mode(&self) -> AudioBackendMode {
        self.mode
    }

    /// Returns `true` when the live WASAPI microphone capture stream is actively running.
    pub fn is_capture_live(&self) -> bool {
        self.capture_active.load(Ordering::Acquire)
    }

    /// Returns `true` when the live WASAPI speaker playback stream is actively running.
    pub fn is_playback_live(&self) -> bool {
        self.playback_active.load(Ordering::Acquire)
    }

    /// Returns `true` if no live OS audio streams are active (explicit headless or no device).
    pub fn is_headless(&self) -> bool {
        !self.is_capture_live() && !self.is_playback_live()
    }

    /// Signals background WASAPI threads to exit and joins them cleanly.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.playback_thread.take() {
            let _ = h.join();
        }
        self.capture_active.store(false, Ordering::Release);
        self.playback_active.store(false, Ordering::Release);
    }
}

impl Drop for WasapiBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Linearly resamples mono PCM16 from `src_rate` to `dst_rate` into `out` (reusing allocation).
pub(crate) fn resample_mono_i16(src: &[i16], src_rate: u32, dst_rate: u32, out: &mut Vec<i16>) {
    out.clear();
    if src.is_empty() || src_rate == 0 || dst_rate == 0 {
        return;
    }
    if src_rate == dst_rate {
        out.extend_from_slice(src);
        return;
    }
    let dst_len = ((src.len() as u64) * u64::from(dst_rate))
        .div_ceil(u64::from(src_rate))
        .max(1) as usize;
    out.reserve(dst_len);
    let step = (src_rate as f64) / (dst_rate as f64);
    let last_idx = src.len() - 1;
    for i in 0..dst_len {
        let pos = (i as f64) * step;
        let idx = (pos as usize).min(last_idx);
        let next = (idx + 1).min(last_idx);
        let frac = pos - (idx as f64);
        let s0 = f64::from(src[idx]);
        let s1 = f64::from(src[next]);
        let val = (s0 + (s1 - s0) * frac)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        out.push(val);
    }
}

/// Linearly resamples interleaved stereo PCM16 from `src_rate` to `dst_rate` (`dst_frames` frames).
pub(crate) fn resample_stereo_i16(
    src_interleaved: &[i16],
    src_rate: u32,
    dst_rate: u32,
    dst_frames: usize,
    out: &mut Vec<i16>,
) {
    out.clear();
    if dst_frames == 0 {
        return;
    }
    let src_frames = src_interleaved.len() / 2;
    if src_frames == 0 || src_rate == 0 || dst_rate == 0 {
        out.resize(dst_frames * 2, 0);
        return;
    }
    if src_rate == dst_rate && src_frames >= dst_frames {
        out.extend_from_slice(&src_interleaved[..dst_frames * 2]);
        return;
    }
    out.reserve(dst_frames * 2);
    let step = (src_rate as f64) / (dst_rate as f64);
    let last_frame = src_frames - 1;
    for i in 0..dst_frames {
        let pos = (i as f64) * step;
        let f0 = (pos as usize).min(last_frame);
        let f1 = (f0 + 1).min(last_frame);
        let frac = pos - (f0 as f64);
        let l0 = f64::from(src_interleaved[f0 * 2]);
        let r0 = f64::from(src_interleaved[f0 * 2 + 1]);
        let l1 = f64::from(src_interleaved[f1 * 2]);
        let r1 = f64::from(src_interleaved[f1 * 2 + 1]);
        let l = (l0 + (l1 - l0) * frac)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        let r = (r0 + (r1 - r0) * frac)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        out.push(l);
        out.push(r);
    }
}

#[cfg(windows)]
mod win_wasapi {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioCaptureClient, IAudioClient,
        IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
        eCapture, eCommunications, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows::core::GUID;

    use super::{OPUS_SAMPLE_RATE_HZ, resample_mono_i16, resample_stereo_i16};
    use crate::ring::SpscPcmRing;

    /// Requested WASAPI shared-mode buffer duration: 60 ms (600,000 × 100 ns).
    const WASAPI_BUFFER_HNS: i64 = 600_000;
    const FLOAT_TAG: u16 = 3;
    const PCM_TAG: u16 = 1;
    const EXTENSIBLE_TAG: u16 = 0xfffe;
    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

    #[derive(Copy, Clone, Debug)]
    enum SampleFormat {
        Float32,
        Pcm16,
    }

    #[derive(Copy, Clone, Debug)]
    struct MixFormatInfo {
        format: SampleFormat,
        channels: usize,
        sample_rate: u32,
    }

    struct ComGuard;
    impl ComGuard {
        fn init() -> Option<Self> {
            // SAFETY: Initializes MTA COM on this dedicated audio worker thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() { Some(Self) } else { None }
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: Balances the successful `CoInitializeEx` call on the same thread.
            unsafe { CoUninitialize() };
        }
    }

    unsafe fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Option<MixFormatInfo> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a valid non-null `WAVEFORMATEX` returned by `IAudioClient::GetMixFormat`.
        let wf = unsafe { *ptr };
        let channels = usize::from(wf.nChannels);
        let sample_rate = wf.nSamplesPerSec;
        if channels == 0 || sample_rate == 0 {
            return None;
        }
        let format = if wf.wFormatTag == FLOAT_TAG && wf.wBitsPerSample == 32 {
            SampleFormat::Float32
        } else if wf.wFormatTag == PCM_TAG && wf.wBitsPerSample == 16 {
            SampleFormat::Pcm16
        } else if wf.wFormatTag == EXTENSIBLE_TAG && wf.cbSize >= 22 {
            // SAFETY: `WAVEFORMATEXTENSIBLE` stores its 16-byte `SubFormat` GUID at byte offset 24.
            let sub = unsafe { (ptr as *const u8).add(24).cast::<GUID>().read_unaligned() };
            if sub == SUBTYPE_IEEE_FLOAT && wf.wBitsPerSample == 32 {
                SampleFormat::Float32
            } else if sub == SUBTYPE_PCM && wf.wBitsPerSample == 16 {
                SampleFormat::Pcm16
            } else {
                return None;
            }
        } else {
            return None;
        };
        Some(MixFormatInfo {
            format,
            channels,
            sample_rate,
        })
    }

    unsafe fn default_endpoint(capture: bool) -> windows::core::Result<IMMDevice> {
        // SAFETY: COM is initialized on this thread by `ComGuard`.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = if capture { eCapture } else { eRender };
            enumerator
                .GetDefaultAudioEndpoint(flow, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eConsole))
        }
    }

    struct TimePeriodGuard(u32);

    impl TimePeriodGuard {
        fn new(period_ms: u32) -> Self {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(u_period: u32) -> u32;
            }
            // SAFETY: standard Win32 multimedia timer resolution request paired in `Drop`.
            unsafe {
                let _ = timeBeginPeriod(period_ms);
            }
            Self(period_ms)
        }
    }

    impl Drop for TimePeriodGuard {
        fn drop(&mut self) {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(u_period: u32) -> u32;
            }
            // SAFETY: releases the exact `timeBeginPeriod` acquired in `TimePeriodGuard::new`.
            unsafe {
                let _ = timeEndPeriod(self.0);
            }
        }
    }

    pub fn run_capture_loop(
        ring: Arc<SpscPcmRing>,
        stop: Arc<AtomicBool>,
        active: Arc<AtomicBool>,
    ) {
        let Some(_com) = ComGuard::init() else {
            tracing::warn!(
                "americasm-voice: COM init failed on capture thread; falling back headless"
            );
            return;
        };
        let _timer = TimePeriodGuard::new(1);

        // SAFETY: COM initialized above; all WASAPI pointers are released before exit.
        let res = unsafe { capture_session(&ring, &stop, &active) };
        active.store(false, Ordering::Release);
        if let Err(err) = res
            && !stop.load(Ordering::Acquire)
        {
            tracing::info!(error = %err, "americasm-voice: WASAPI mic unavailable; running headless");
        }
    }

    unsafe fn capture_session(
        ring: &SpscPcmRing,
        stop: &AtomicBool,
        active: &AtomicBool,
    ) -> windows::core::Result<()> {
        // SAFETY: COM is active on this thread; buffers are only read between `GetBuffer` and `ReleaseBuffer`.
        unsafe {
            let device = default_endpoint(true)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix_ptr = client.GetMixFormat()?;
            let info = parse_mix_format(mix_ptr);
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                WASAPI_BUFFER_HNS,
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr.cast()));
            init_res?;

            let Some(info) = info else {
                return Ok(());
            };
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            active.store(true, Ordering::Release);

            let mut mono_native = Vec::with_capacity(2048);
            let mut mono_48k = Vec::with_capacity(2048);

            while !stop.load(Ordering::Acquire) {
                let mut pkt_frames = capture.GetNextPacketSize()?;
                while pkt_frames > 0 && !stop.load(Ordering::Acquire) {
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)?;

                    let frames = num_frames as usize;
                    mono_native.clear();
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        mono_native.resize(frames, 0);
                    } else {
                        match info.format {
                            SampleFormat::Float32 => {
                                let total = frames * info.channels;
                                let slice =
                                    std::slice::from_raw_parts(data_ptr.cast::<f32>(), total);
                                let inv_ch = 1.0f32 / (info.channels as f32);
                                for frame in slice.chunks_exact(info.channels) {
                                    let sum: f32 = frame.iter().copied().sum();
                                    let clamped = (sum * inv_ch).clamp(-1.0, 1.0);
                                    mono_native.push((clamped * f32::from(i16::MAX)) as i16);
                                }
                            }
                            SampleFormat::Pcm16 => {
                                let total = frames * info.channels;
                                let slice =
                                    std::slice::from_raw_parts(data_ptr.cast::<i16>(), total);
                                for frame in slice.chunks_exact(info.channels) {
                                    let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                                    mono_native.push((sum / (info.channels as i32)) as i16);
                                }
                            }
                        }
                    }

                    capture.ReleaseBuffer(num_frames)?;

                    resample_mono_i16(
                        &mono_native,
                        info.sample_rate,
                        u32::from(OPUS_SAMPLE_RATE_HZ),
                        &mut mono_48k,
                    );
                    ring.push_slice(&mono_48k);
                    pkt_frames = capture.GetNextPacketSize()?;
                }
                thread::sleep(Duration::from_millis(5));
            }

            let _ = client.Stop();
            Ok(())
        }
    }

    pub fn run_playback_loop(
        ring: Arc<SpscPcmRing>,
        stop: Arc<AtomicBool>,
        active: Arc<AtomicBool>,
    ) {
        let Some(_com) = ComGuard::init() else {
            tracing::warn!(
                "americasm-voice: COM init failed on playback thread; falling back headless"
            );
            return;
        };
        let _timer = TimePeriodGuard::new(1);

        // SAFETY: COM initialized above; all WASAPI pointers are released before exit.
        let res = unsafe { playback_session(&ring, &stop, &active) };
        active.store(false, Ordering::Release);
        if let Err(err) = res
            && !stop.load(Ordering::Acquire)
        {
            tracing::info!(error = %err, "americasm-voice: WASAPI speaker unavailable; running headless");
        }
    }

    unsafe fn playback_session(
        ring: &SpscPcmRing,
        stop: &AtomicBool,
        active: &AtomicBool,
    ) -> windows::core::Result<()> {
        // SAFETY: COM is active on this thread; render buffer is only written between `GetBuffer` and `ReleaseBuffer`.
        unsafe {
            let device = default_endpoint(false)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix_ptr = client.GetMixFormat()?;
            let info = parse_mix_format(mix_ptr);
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                WASAPI_BUFFER_HNS,
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr.cast()));
            init_res?;

            let Some(info) = info else {
                return Ok(());
            };
            let buf_frames = client.GetBufferSize()? as usize;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            active.store(true, Ordering::Release);

            let mut stereo_48k = Vec::with_capacity(4096);
            let mut stereo_dev = Vec::with_capacity(4096);

            while !stop.load(Ordering::Acquire) {
                let padding = client.GetCurrentPadding()? as usize;
                let avail_dev_frames = buf_frames.saturating_sub(padding);
                if avail_dev_frames > 0 {
                    let needed_48k_frames = ((avail_dev_frames as u64)
                        * u64::from(OPUS_SAMPLE_RATE_HZ))
                    .div_ceil(u64::from(info.sample_rate))
                    .max(1) as usize;
                    stereo_48k.resize(needed_48k_frames * 2, 0);
                    ring.pop_or_silence(&mut stereo_48k);

                    resample_stereo_i16(
                        &stereo_48k,
                        u32::from(OPUS_SAMPLE_RATE_HZ),
                        info.sample_rate,
                        avail_dev_frames,
                        &mut stereo_dev,
                    );

                    let out_ptr = render.GetBuffer(avail_dev_frames as u32)?;
                    if !out_ptr.is_null() {
                        match info.format {
                            SampleFormat::Float32 => {
                                let dst = std::slice::from_raw_parts_mut(
                                    out_ptr.cast::<f32>(),
                                    avail_dev_frames * info.channels,
                                );
                                let scale = 1.0f32 / f32::from(i16::MAX);
                                for (f, dst_frame) in
                                    dst.chunks_exact_mut(info.channels).enumerate()
                                {
                                    let l = f32::from(stereo_dev[f * 2]) * scale;
                                    let r = f32::from(stereo_dev[f * 2 + 1]) * scale;
                                    if info.channels == 1 {
                                        dst_frame[0] = (l + r) * 0.5;
                                    } else {
                                        dst_frame[0] = l;
                                        dst_frame[1] = r;
                                        for extra in &mut dst_frame[2..] {
                                            *extra = 0.0;
                                        }
                                    }
                                }
                            }
                            SampleFormat::Pcm16 => {
                                let dst = std::slice::from_raw_parts_mut(
                                    out_ptr.cast::<i16>(),
                                    avail_dev_frames * info.channels,
                                );
                                for (f, dst_frame) in
                                    dst.chunks_exact_mut(info.channels).enumerate()
                                {
                                    let l = stereo_dev[f * 2];
                                    let r = stereo_dev[f * 2 + 1];
                                    if info.channels == 1 {
                                        dst_frame[0] = ((i32::from(l) + i32::from(r)) / 2) as i16;
                                    } else {
                                        dst_frame[0] = l;
                                        dst_frame[1] = r;
                                        for extra in &mut dst_frame[2..] {
                                            *extra = 0;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    render.ReleaseBuffer(avail_dev_frames as u32, 0)?;
                }
                thread::sleep(Duration::from_millis(5));
            }

            let _ = client.Stop();
            Ok(())
        }
    }
}

//! Voice v2 DSP: 3D spatial/HRTF mixer (`SpatialVoiceMixer`), smooth acoustic occlusion filter
//! (`AcousticOcclusionFilter`), radio bandpass + squelch + static + priority ducking
//! (`RadioDspProcessor`), energy/ZCR VAD (`EnergyZcrVad`), and smooth `NoiseGate`.
//!
//! 100% clean-room pure Rust DSP with zero external dependencies, NaN/Inf sanitization, and
//! bounded output guarantees.

use std::collections::HashMap;
use std::f32::consts::{FRAC_1_SQRT_2, PI};

use americasm_proto::{PlayerId, VoiceRange};

use crate::spatial::{ListenerPose, inverse_distance_gain};

/// Default DSP sample rate (48 kHz, matching Opus & WASAPI).
pub const DSP_DEFAULT_SAMPLE_RATE_HZ: f32 = 48_000.0;

/// Open-air acoustic occlusion cutoff frequency (18 kHz).
pub const OCCLUSION_OPEN_AIR_HZ: f32 = 18_000.0;

/// Fully occluded (closed vehicle windows / separate interior room) cutoff frequency (900 Hz).
pub const OCCLUSION_CLOSED_HZ: f32 = 900.0;

/// Radio bandpass lower cutoff (300 Hz).
pub const RADIO_HPF_HZ: f32 = 300.0;

/// Radio bandpass upper cutoff (3400 Hz).
pub const RADIO_LPF_HZ: f32 = 3_400.0;

/// Maximum ITD delay buffer length in samples (~1.3 ms at 48 kHz, plenty for 0.65 ms human head ITD).
const MAX_ITD_DELAY_SAMPLES: usize = 64;

/// Maximum per-player volume override gain (`2.0` = +6 dB).
pub const MAX_PLAYER_VOLUME_GAIN: f32 = 2.0;

/// Sanitizes non-finite floats and flushes subnormals to zero to keep IIR filters 100% stable.
#[inline(always)]
fn sanitize_f32(x: f32) -> f32 {
    if !x.is_finite() || x.abs() < 1e-24 {
        0.0
    } else {
        x
    }
}

/// Normalizes a 3D vector, returning `fallback` if zero-length or non-finite.
#[inline]
fn normalize3(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len_sq = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if !len_sq.is_finite() || len_sq <= 1e-12 {
        return fallback;
    }
    let inv = 1.0 / len_sq.sqrt();
    [v[0] * inv, v[1] * inv, v[2] * inv]
}

/// 3D cross product `a x b`.
#[inline]
pub(crate) fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

// -----------------------------------------------------------------------------
// Full 3D Camera Listener Pose (`pos`, `forward`, `right`, `up`)
// -----------------------------------------------------------------------------

/// Full 3D listener camera pose with orthonormal basis (`pos`, `forward`, `right`, `up`).
///
/// Interoperates seamlessly with [`ListenerPose`] via `From` conversions while preserving
/// backwards compatibility with existing callers constructing `ListenerPose { pos, forward, right }`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct CameraListenerPose {
    pub pos: [f32; 3],
    pub forward: [f32; 3],
    pub right: [f32; 3],
    pub up: [f32; 3],
}

impl CameraListenerPose {
    /// Constructs a normalized [`CameraListenerPose`] from live camera basis vectors.
    pub fn new(pos: [f32; 3], forward: [f32; 3], right: [f32; 3], up: [f32; 3]) -> Self {
        Self {
            pos,
            forward: normalize3(forward, [0.0, 1.0, 0.0]),
            right: normalize3(right, [1.0, 0.0, 0.0]),
            up: normalize3(up, [0.0, 0.0, 1.0]),
        }
    }

    /// Builds a horizontal camera pose from world position and yaw heading (0 = +Y north).
    pub fn from_pos_heading(pos: [f32; 3], heading_rad: f32) -> Self {
        let (s, c) = heading_rad.sin_cos();
        Self {
            pos,
            forward: [-s, c, 0.0],
            right: [c, s, 0.0],
            up: [0.0, 0.0, 1.0],
        }
    }
}

impl From<ListenerPose> for CameraListenerPose {
    fn from(p: ListenerPose) -> Self {
        Self::new(p.pos, p.forward, p.right, p.up())
    }
}

impl From<CameraListenerPose> for ListenerPose {
    fn from(p: CameraListenerPose) -> Self {
        Self {
            pos: p.pos,
            forward: p.forward,
            right: p.right,
        }
    }
}

// -----------------------------------------------------------------------------
// Direct Form II Transposed Biquad Filter (Unconditionally Stable)
// -----------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Default for Biquad {
    fn default() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }
}

impl Biquad {
    /// Configures a 2nd-order Butterworth low-pass filter (`Q = 1/sqrt(2)`).
    fn set_lowpass(&mut self, sample_rate_hz: f32, cutoff_hz: f32) {
        let sr = sample_rate_hz.max(8_000.0);
        let fc = cutoff_hz.clamp(40.0, sr * 0.45);
        let w0 = 2.0 * PI * fc / sr;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * FRAC_1_SQRT_2);
        let a0_inv = 1.0 / (1.0 + alpha);

        let one_minus_cos = 1.0 - cos_w0;
        self.b0 = (one_minus_cos * 0.5) * a0_inv;
        self.b1 = one_minus_cos * a0_inv;
        self.b2 = (one_minus_cos * 0.5) * a0_inv;
        self.a1 = (-2.0 * cos_w0) * a0_inv;
        self.a2 = (1.0 - alpha) * a0_inv;
    }

    /// Configures a 2nd-order Butterworth high-pass filter (`Q = 1/sqrt(2)`).
    fn set_highpass(&mut self, sample_rate_hz: f32, cutoff_hz: f32) {
        let sr = sample_rate_hz.max(8_000.0);
        let fc = cutoff_hz.clamp(20.0, sr * 0.45);
        let w0 = 2.0 * PI * fc / sr;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * FRAC_1_SQRT_2);
        let a0_inv = 1.0 / (1.0 + alpha);

        let one_plus_cos = 1.0 + cos_w0;
        self.b0 = (one_plus_cos * 0.5) * a0_inv;
        self.b1 = -one_plus_cos * a0_inv;
        self.b2 = (one_plus_cos * 0.5) * a0_inv;
        self.a1 = (-2.0 * cos_w0) * a0_inv;
        self.a2 = (1.0 - alpha) * a0_inv;
    }

    #[inline(always)]
    fn process(&mut self, input: f32) -> f32 {
        let x = sanitize_f32(input);
        let y = sanitize_f32(self.b0 * x + self.z1);
        self.z1 = sanitize_f32(self.b1 * x - self.a1 * y + self.z2);
        self.z2 = sanitize_f32(self.b2 * x - self.a2 * y);
        y
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

// -----------------------------------------------------------------------------
// Acoustic Occlusion Filter (18 kHz open air -> 900 Hz occluded, smooth ramp)
// -----------------------------------------------------------------------------

/// Stable 2nd-order Butterworth low-pass acoustic occlusion filter that smoothly ramps its
/// cutoff frequency between open air (`18 kHz`) and fully occluded (`900 Hz`, e.g., closed
/// vehicle windows or separate interior room) with zero NaN/instability.
#[derive(Clone, Debug)]
pub struct AcousticOcclusionFilter {
    sample_rate_hz: f32,
    open_cutoff_hz: f32,
    occluded_cutoff_hz: f32,
    current_cutoff_hz: f32,
    target_cutoff_hz: f32,
    ramp_coeff: f32,
    biquad: Biquad,
}

impl Default for AcousticOcclusionFilter {
    fn default() -> Self {
        Self::new(DSP_DEFAULT_SAMPLE_RATE_HZ)
    }
}

impl AcousticOcclusionFilter {
    /// Creates an open-air occlusion filter at `sample_rate_hz` with a ~25 ms cutoff ramp.
    pub fn new(sample_rate_hz: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() {
            sample_rate_hz.clamp(8_000.0, 192_000.0)
        } else {
            DSP_DEFAULT_SAMPLE_RATE_HZ
        };
        let open_hz = OCCLUSION_OPEN_AIR_HZ.min(sr * 0.45);
        let closed_hz = OCCLUSION_CLOSED_HZ.min(open_hz);
        // ~25 ms exponential smoothing time constant
        let tau_samples = (sr * 0.025).max(1.0);
        let ramp_coeff = 1.0 - (-1.0 / tau_samples).exp();

        let mut biquad = Biquad::default();
        biquad.set_lowpass(sr, open_hz);
        Self {
            sample_rate_hz: sr,
            open_cutoff_hz: open_hz,
            occluded_cutoff_hz: closed_hz,
            current_cutoff_hz: open_hz,
            target_cutoff_hz: open_hz,
            ramp_coeff,
            biquad,
        }
    }

    /// Sets normalized occlusion factor in `[0.0, 1.0]` (`0.0` = open air 18 kHz, `1.0` = closed 900 Hz).
    ///
    /// Cutoff ramps smoothly over subsequent samples to prevent zipper artifacts.
    pub fn set_occlusion(&mut self, occlusion: f32) {
        let occ = if occlusion.is_finite() {
            occlusion.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ratio = self.occluded_cutoff_hz / self.open_cutoff_hz;
        self.target_cutoff_hz = self.open_cutoff_hz * ratio.powf(occ);
    }

    /// Sets occlusion immediately without ramping (useful when initializing a new speaker).
    pub fn set_occlusion_immediate(&mut self, occlusion: f32) {
        self.set_occlusion(occlusion);
        self.current_cutoff_hz = self.target_cutoff_hz;
        self.biquad
            .set_lowpass(self.sample_rate_hz, self.current_cutoff_hz);
    }

    /// Returns the current smoothed cutoff frequency in Hz.
    pub fn current_cutoff_hz(&self) -> f32 {
        self.current_cutoff_hz
    }

    /// Returns the target cutoff frequency in Hz.
    pub fn target_cutoff_hz(&self) -> f32 {
        self.target_cutoff_hz
    }

    /// Processes a single normalized `f32` sample (`-1.0..=1.0`), ramping cutoff smoothly.
    #[inline]
    pub fn process_sample(&mut self, input: f32) -> f32 {
        let diff = self.target_cutoff_hz - self.current_cutoff_hz;
        if diff.abs() > 0.5 {
            self.current_cutoff_hz += diff * self.ramp_coeff;
            self.biquad
                .set_lowpass(self.sample_rate_hz, self.current_cutoff_hz);
        } else if diff != 0.0 {
            self.current_cutoff_hz = self.target_cutoff_hz;
            self.biquad
                .set_lowpass(self.sample_rate_hz, self.current_cutoff_hz);
        }
        self.biquad.process(input).clamp(-1.0, 1.0)
    }

    /// Processes a block of `f32` samples in-place.
    pub fn process_block(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.process_sample(*s);
        }
    }

    /// Processes a block of PCM16 samples in-place.
    pub fn process_i16(&mut self, samples: &mut [i16]) {
        const SCALE: f32 = 1.0 / 32_768.0;
        for s in samples.iter_mut() {
            let y = self.process_sample(f32::from(*s) * SCALE);
            *s = (y * 32_767.0)
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        }
    }

    /// Resets internal filter delay state.
    pub fn reset(&mut self) {
        self.biquad.reset();
    }
}

// -----------------------------------------------------------------------------
// Spatial Voice Mixer (Inverse-Distance Rolloff, HRTF ITD/ILD, Per-Player Overrides)
// -----------------------------------------------------------------------------

/// Computed 3D spatialization + HRTF parameters for a single voice source.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct SpatialHrtfParams {
    pub distance_m: f32,
    pub distance_gain: f32,
    pub left_gain: f32,
    pub right_gain: f32,
    /// Interaural Time Difference delay for the left ear (samples, `>= 0`).
    pub left_delay_samples: usize,
    /// Interaural Time Difference delay for the right ear (samples, `>= 0`).
    pub right_delay_samples: usize,
    /// Normalized azimuth pan in `[-1.0 (left), +1.0 (right)]`.
    pub azimuth_pan: f32,
    /// Normalized elevation in `[-1.0 (below), +1.0 (above)]`.
    pub elevation: f32,
}

/// Per-speaker short delay ring for subtle ITD (Interaural Time Difference) rendering.
#[derive(Clone, Debug)]
struct ItdDelayLine {
    buf: [f32; MAX_ITD_DELAY_SAMPLES],
    write_idx: usize,
}

impl Default for ItdDelayLine {
    fn default() -> Self {
        Self {
            buf: [0.0; MAX_ITD_DELAY_SAMPLES],
            write_idx: 0,
        }
    }
}

impl ItdDelayLine {
    #[inline]
    fn push_and_read(&mut self, sample: f32, left_delay: usize, right_delay: usize) -> (f32, f32) {
        let s = sanitize_f32(sample);
        self.buf[self.write_idx] = s;
        let ld = left_delay.min(MAX_ITD_DELAY_SAMPLES - 1);
        let rd = right_delay.min(MAX_ITD_DELAY_SAMPLES - 1);
        let l_idx = (self.write_idx + MAX_ITD_DELAY_SAMPLES - ld) % MAX_ITD_DELAY_SAMPLES;
        let r_idx = (self.write_idx + MAX_ITD_DELAY_SAMPLES - rd) % MAX_ITD_DELAY_SAMPLES;
        self.write_idx = (self.write_idx + 1) % MAX_ITD_DELAY_SAMPLES;
        (self.buf[l_idx], self.buf[r_idx])
    }
}

/// Per-player voice override (mute flag + volume multiplier in `0.0..=2.0`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PlayerVoiceOverride {
    pub muted: bool,
    pub volume: f32,
}

impl Default for PlayerVoiceOverride {
    fn default() -> Self {
        Self {
            muted: false,
            volume: 1.0,
        }
    }
}

/// Voice v2 3D spatializer & stereo HRTF mixer with inverse-distance rolloff, subtle ITD/ILD
/// cues from live 3D camera pose (`pos`, `forward`, `right`, `up`), and per-player mute/volume
/// overrides (`0.0..=2.0`).
#[derive(Clone, Debug)]
pub struct SpatialVoiceMixer {
    sample_rate_hz: f32,
    overrides: HashMap<PlayerId, PlayerVoiceOverride>,
    itd_lines: HashMap<PlayerId, ItdDelayLine>,
    occlusion_filters: HashMap<PlayerId, AcousticOcclusionFilter>,
}

impl Default for SpatialVoiceMixer {
    fn default() -> Self {
        Self::new(DSP_DEFAULT_SAMPLE_RATE_HZ)
    }
}

impl SpatialVoiceMixer {
    /// Creates a new [`SpatialVoiceMixer`] configured for `sample_rate_hz`.
    pub fn new(sample_rate_hz: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() {
            sample_rate_hz.clamp(8_000.0, 192_000.0)
        } else {
            DSP_DEFAULT_SAMPLE_RATE_HZ
        };
        Self {
            sample_rate_hz: sr,
            overrides: HashMap::new(),
            itd_lines: HashMap::new(),
            occlusion_filters: HashMap::new(),
        }
    }

    /// Sets per-player volume gain override, clamped to `0.0..=2.0`.
    pub fn set_player_volume(&mut self, player_id: PlayerId, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, MAX_PLAYER_VOLUME_GAIN)
        } else {
            1.0
        };
        self.overrides.entry(player_id).or_default().volume = clamped;
    }

    /// Sets per-player mute override.
    pub fn set_player_muted(&mut self, player_id: PlayerId, muted: bool) {
        self.overrides.entry(player_id).or_default().muted = muted;
    }

    /// Returns the effective multiplier for `player_id` (`0.0` if muted, else `0.0..=2.0`).
    pub fn player_effective_gain(&self, player_id: PlayerId) -> f32 {
        match self.overrides.get(&player_id) {
            Some(ov) if ov.muted => 0.0,
            Some(ov) => ov.volume.clamp(0.0, MAX_PLAYER_VOLUME_GAIN),
            None => 1.0,
        }
    }

    /// Number of speakers with live ITD/occlusion filter state.
    #[cfg(test)]
    pub(crate) fn tracked_speakers(&self) -> usize {
        self.itd_lines.len().max(self.occlusion_filters.len())
    }

    /// Clears all per-player state for a disconnected speaker.
    pub fn remove_player(&mut self, player_id: PlayerId) {
        self.itd_lines.remove(&player_id);
        self.occlusion_filters.remove(&player_id);
    }

    /// Computes 3D inverse-distance rolloff and directional stereo/HRTF panning (left/right ILD
    /// gains + subtle ITD ear delays) from a live camera pose (`pos`, `forward`, `right`, `up`).
    pub fn compute_hrtf_params(
        &self,
        listener: impl Into<CameraListenerPose>,
        speaker_pos: [f32; 3],
        range: VoiceRange,
    ) -> SpatialHrtfParams {
        let pose: CameraListenerPose = listener.into();
        let dx = speaker_pos[0] - pose.pos[0];
        let dy = speaker_pos[1] - pose.pos[1];
        let dz = speaker_pos[2] - pose.pos[2];
        let dist_sq = dx * dx + dy * dy + dz * dz;
        let max_dist = range.max_distance_m();

        if !dist_sq.is_finite()
            || !max_dist.is_finite()
            || max_dist <= 0.0
            || dist_sq >= max_dist * max_dist
        {
            return SpatialHrtfParams {
                distance_m: if dist_sq.is_finite() {
                    dist_sq.sqrt()
                } else {
                    f32::INFINITY
                },
                ..SpatialHrtfParams::default()
            };
        }

        let dist = dist_sq.sqrt();
        let ref_dist = (max_dist * 0.15).max(0.75);
        let dist_gain = inverse_distance_gain(dist, ref_dist, max_dist);
        if dist_gain <= 0.0 {
            return SpatialHrtfParams {
                distance_m: dist,
                ..SpatialHrtfParams::default()
            };
        }

        let (pan, front_dot, elev) = if dist > 1e-3 {
            let inv = 1.0 / dist;
            let dir = [dx * inv, dy * inv, dz * inv];
            (
                dot3(dir, pose.right).clamp(-1.0, 1.0),
                dot3(dir, pose.forward).clamp(-1.0, 1.0),
                dot3(dir, pose.up).clamp(-1.0, 1.0),
            )
        } else {
            (0.0, 1.0, 0.0)
        };

        // Constant-power panning + subtle head-shadow ILD + gentle rear/elevation attenuation.
        let angle = (pan + 1.0) * 0.25 * PI;
        let (sin_a, cos_a) = angle.sin_cos();

        // Subtle rear pinna shadow (up to ~15% attenuation directly behind listener)
        let rear_factor = if front_dot < 0.0 {
            1.0 + 0.15 * front_dot // 0.85 directly behind, 1.0 at sides/front
        } else {
            1.0
        };
        // Subtle vertical elevation cue (slightly softer directly overhead/underfoot)
        let elev_factor = 1.0 - 0.08 * elev.abs();
        let base_gain = dist_gain * rear_factor * elev_factor;

        // Subtle head-shadow ILD enhancement on the contralateral ear (up to ~20% extra drop)
        let ild_l = if pan > 0.0 { 1.0 - 0.20 * pan } else { 1.0 };
        let ild_r = if pan < 0.0 { 1.0 + 0.20 * pan } else { 1.0 };

        // Subtle ITD approximation: human interaural radius ~0.0875 m, speed of sound 343 m/s
        // max ITD ~0.65 ms (~31 samples at 48 kHz).
        let max_itd_samples =
            (0.00065 * self.sample_rate_hz).min((MAX_ITD_DELAY_SAMPLES - 1) as f32);
        let itd_samples = (pan.abs() * max_itd_samples).round() as usize;
        let (left_delay_samples, right_delay_samples) = if pan > 0.0 {
            // Source on right -> left ear receives delayed wavefront.
            (itd_samples, 0)
        } else if pan < 0.0 {
            // Source on left -> right ear receives delayed wavefront.
            (0, itd_samples)
        } else {
            (0, 0)
        };

        SpatialHrtfParams {
            distance_m: dist,
            distance_gain: dist_gain,
            left_gain: base_gain * cos_a * ild_l,
            right_gain: base_gain * sin_a * ild_r,
            left_delay_samples,
            right_delay_samples,
            azimuth_pan: pan,
            elevation: elev,
        }
    }

    /// Mixes a mono normalized `f32` speaker buffer into an interleaved stereo `f32` bus
    /// (`[L0, R0, L1, R1, ...]`), applying acoustic occlusion (`0.0..=1.0`), per-player
    /// mute/volume override (`0.0..=2.0`), 3D inverse-distance rolloff, and ITD/ILD panning.
    #[allow(clippy::too_many_arguments)]
    pub fn mix_speaker_f32(
        &mut self,
        player_id: PlayerId,
        listener: impl Into<CameraListenerPose>,
        speaker_pos: [f32; 3],
        range: VoiceRange,
        occlusion: f32,
        mono_in: &[f32],
        stereo_accum: &mut [f32],
    ) -> SpatialHrtfParams {
        let player_gain = self.player_effective_gain(player_id);
        let params = self.compute_hrtf_params(listener, speaker_pos, range);
        if player_gain <= 0.0 || (params.left_gain <= 0.0 && params.right_gain <= 0.0) {
            return params;
        }

        let sr = self.sample_rate_hz;
        let occ_filter = self
            .occlusion_filters
            .entry(player_id)
            .or_insert_with(|| AcousticOcclusionFilter::new(sr));
        occ_filter.set_occlusion(occlusion);

        let delay = self.itd_lines.entry(player_id).or_default();
        let lg = params.left_gain * player_gain;
        let rg = params.right_gain * player_gain;
        let ld = params.left_delay_samples;
        let rd = params.right_delay_samples;

        for (&sample, dst) in mono_in.iter().zip(stereo_accum.chunks_exact_mut(2)) {
            let filtered = occ_filter.process_sample(sample);
            let (l_sig, r_sig) = delay.push_and_read(filtered, ld, rd);
            dst[0] = sanitize_f32(dst[0] + l_sig * lg);
            dst[1] = sanitize_f32(dst[1] + r_sig * rg);
        }

        params
    }

    /// Clamps a summed stereo `f32` bus cleanly into `[-1.0, 1.0]` with zero NaN/clipping overflow.
    pub fn finalize_stereo_bus_f32(stereo_bus: &mut [f32]) {
        for s in stereo_bus.iter_mut() {
            *s = sanitize_f32(*s).clamp(-1.0, 1.0);
        }
    }
}

// -----------------------------------------------------------------------------
// Radio DSP Processor (300–3400 Hz Bandpass, Squelch Clicks, Static, Priority Ducking)
// -----------------------------------------------------------------------------

/// Input channel descriptor for multi-channel radio priority ducking.
pub struct RadioChannelInput<'a> {
    pub channel_id: u32,
    /// Priority level (higher value ducks lower-priority channels when active).
    pub priority: u8,
    pub samples: &'a [f32],
}

/// Configuration for [`RadioDspProcessor`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct RadioDspConfig {
    pub sample_rate_hz: f32,
    /// Static white-noise floor amplitude (`0.0..=0.05`, default `0.004`).
    pub static_noise_floor: f32,
    /// Gain applied to lower-priority channels when a higher-priority channel is active (`0.0..=1.0`).
    pub duck_gain: f32,
    /// RMS threshold above which a radio channel is considered actively transmitting.
    pub active_rms_threshold: f32,
}

impl Default for RadioDspConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: DSP_DEFAULT_SAMPLE_RATE_HZ,
            static_noise_floor: 0.004,
            duck_gain: 0.22,
            active_rms_threshold: 0.015,
        }
    }
}

/// Walkie-talkie / tactical radio DSP processor:
/// - 300–3400 Hz cascaded 2nd-order Butterworth band-pass filter
/// - Subtle squelch start/end click burst generator
/// - Configurable static noise floor (deterministic PRNG)
/// - Multi-channel priority ducking with smooth envelope
/// - Soft saturation + strict `[-1.0, 1.0]` clamping (0 NaN / 0 clipping)
#[derive(Clone, Debug)]
pub struct RadioDspProcessor {
    sample_rate_hz: f32,
    hpf: Biquad,
    lpf: Biquad,
    static_noise_floor: f32,
    duck_gain: f32,
    active_rms_threshold: f32,
    prng_state: u32,
    squelch_remaining: usize,
    squelch_total: usize,
    squelch_is_open: bool,
    squelch_phase: f32,
    duck_envelope: f32,
}

impl Default for RadioDspProcessor {
    fn default() -> Self {
        Self::new(RadioDspConfig::default())
    }
}

impl RadioDspProcessor {
    /// Creates a new [`RadioDspProcessor`] with 300–3400 Hz band-pass filtering.
    pub fn new(config: RadioDspConfig) -> Self {
        let sr = if config.sample_rate_hz.is_finite() {
            config.sample_rate_hz.clamp(8_000.0, 192_000.0)
        } else {
            DSP_DEFAULT_SAMPLE_RATE_HZ
        };
        let mut hpf = Biquad::default();
        hpf.set_highpass(sr, RADIO_HPF_HZ);
        let mut lpf = Biquad::default();
        lpf.set_lowpass(sr, RADIO_LPF_HZ);

        Self {
            sample_rate_hz: sr,
            hpf,
            lpf,
            static_noise_floor: if config.static_noise_floor.is_finite() {
                config.static_noise_floor.clamp(0.0, 0.1)
            } else {
                0.004
            },
            duck_gain: if config.duck_gain.is_finite() {
                config.duck_gain.clamp(0.0, 1.0)
            } else {
                0.22
            },
            active_rms_threshold: if config.active_rms_threshold.is_finite() {
                config.active_rms_threshold.clamp(0.001, 0.5)
            } else {
                0.015
            },
            prng_state: 0xA5A5_1337,
            squelch_remaining: 0,
            squelch_total: 0,
            squelch_is_open: true,
            squelch_phase: 0.0,
            duck_envelope: 1.0,
        }
    }

    /// Sets the configurable static noise floor amplitude (`0.0..=0.1`).
    pub fn set_static_noise_floor(&mut self, level: f32) {
        self.static_noise_floor = if level.is_finite() {
            level.clamp(0.0, 0.1)
        } else {
            0.0
        };
    }

    /// Triggers a subtle squelch key-up click (~12 ms).
    pub fn trigger_squelch_open(&mut self) {
        let n = ((self.sample_rate_hz * 0.012).round() as usize).max(16);
        self.squelch_remaining = n;
        self.squelch_total = n;
        self.squelch_is_open = true;
        self.squelch_phase = 0.0;
    }

    /// Triggers a subtle squelch key-down tail click (~20 ms).
    pub fn trigger_squelch_close(&mut self) {
        let n = ((self.sample_rate_hz * 0.020).round() as usize).max(16);
        self.squelch_remaining = n;
        self.squelch_total = n;
        self.squelch_is_open = false;
        self.squelch_phase = 0.0;
    }

    #[inline]
    fn next_noise(&mut self) -> f32 {
        // Deterministic xorshift32 -> [-1.0, 1.0]
        let mut x = self.prng_state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.prng_state = x;
        ((x as i32) as f32) * (1.0 / 2_147_483_648.0)
    }

    #[inline]
    fn next_squelch_sample(&mut self) -> f32 {
        if self.squelch_remaining == 0 || self.squelch_total == 0 {
            return 0.0;
        }
        let elapsed = self.squelch_total - self.squelch_remaining;
        let progress = elapsed as f32 / self.squelch_total as f32;
        self.squelch_remaining -= 1;

        // Smooth Hann-like burst envelope
        let env = (PI * progress).sin();
        let freq_hz = if self.squelch_is_open {
            1_850.0
        } else {
            1_350.0
        };
        self.squelch_phase += 2.0 * PI * freq_hz / self.sample_rate_hz;
        if self.squelch_phase > 2.0 * PI {
            self.squelch_phase -= 2.0 * PI;
        }
        let tone = self.squelch_phase.sin() * 0.06;
        let burst = self.next_noise() * 0.05;
        (tone + burst) * env
    }

    /// Processes a single mono radio sample through 300–3400 Hz bandpass + static + squelch + soft clip.
    #[inline]
    pub fn process_sample(&mut self, input: f32) -> f32 {
        let x = sanitize_f32(input);
        let noise = if self.static_noise_floor > 0.0 {
            self.next_noise() * self.static_noise_floor
        } else {
            0.0
        };
        let bp = self.lpf.process(self.hpf.process(x + noise));
        let squelch = self.next_squelch_sample();
        // Gentle radio soft-saturation guaranteeing output strictly inside (-1.0, 1.0)
        let combined = sanitize_f32(bp + squelch);
        combined.tanh().clamp(-1.0, 1.0)
    }

    /// Processes a mono radio block in-place.
    pub fn process_block(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.process_sample(*s);
        }
    }

    /// Mixes multiple simultaneous radio channels with priority ducking:
    /// whenever any higher-priority channel has RMS above `active_rms_threshold`, all
    /// lower-priority channels are smoothly ducked toward `duck_gain`, then the combined
    /// radio bus is processed through the 300–3400 Hz radio DSP chain.
    pub fn mix_priority_channels(&mut self, channels: &[RadioChannelInput<'_>], out: &mut [f32]) {
        out.fill(0.0);
        if channels.is_empty() || out.is_empty() {
            return;
        }

        // Determine highest active channel priority.
        let mut highest_active_prio: Option<u8> = None;
        for ch in channels {
            let rms = compute_rms_f32(ch.samples);
            if rms >= self.active_rms_threshold {
                highest_active_prio = Some(match highest_active_prio {
                    Some(prev) => prev.max(ch.priority),
                    None => ch.priority,
                });
            }
        }

        // Smooth ducking envelope (fast attack ~5 ms, smooth release ~40 ms).
        let target_duck = if highest_active_prio.is_some() {
            self.duck_gain
        } else {
            1.0
        };
        let attack = 1.0 - (-1.0 / (self.sample_rate_hz * 0.005).max(1.0)).exp();
        let release = 1.0 - (-1.0 / (self.sample_rate_hz * 0.040).max(1.0)).exp();

        for (i, dst) in out.iter_mut().enumerate() {
            let coeff = if target_duck < self.duck_envelope {
                attack
            } else {
                release
            };
            self.duck_envelope += (target_duck - self.duck_envelope) * coeff;

            let mut sum = 0.0f32;
            for ch in channels {
                if let Some(&s) = ch.samples.get(i) {
                    let gain = match highest_active_prio {
                        Some(top) if ch.priority < top => self.duck_envelope,
                        _ => 1.0,
                    };
                    sum += sanitize_f32(s) * gain;
                }
            }
            *dst = self.process_sample(sum);
        }
    }

    /// Resets filter and squelch state.
    pub fn reset(&mut self) {
        self.hpf.reset();
        self.lpf.reset();
        self.squelch_remaining = 0;
        self.squelch_total = 0;
        self.duck_envelope = 1.0;
    }
}

// -----------------------------------------------------------------------------
// Energy + Zero-Crossing Rate (ZCR) VAD & Smooth Noise Gate
// -----------------------------------------------------------------------------

/// Computes normalized RMS energy of an `f32` audio frame.
#[inline]
pub fn compute_rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for &s in samples {
        let v = f64::from(sanitize_f32(s));
        sum_sq += v * v;
    }
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Computes Zero-Crossing Rate (ZCR) in `[0.0, 1.0]` for an `f32` audio frame.
#[inline]
pub fn compute_zcr_f32(samples: &[f32]) -> f32 {
    if samples.len() < 2 {
        return 0.0;
    }
    let mut crossings = 0usize;
    let mut prev = sanitize_f32(samples[0]) >= 0.0;
    for &s in &samples[1..] {
        let cur = sanitize_f32(s) >= 0.0;
        if cur != prev {
            crossings += 1;
            prev = cur;
        }
    }
    crossings as f32 / (samples.len() - 1) as f32
}

/// Lightweight Energy + Zero-Crossing Rate (ZCR) Voice Activity Detector.
///
/// Classifies speech as frames whose RMS exceeds `energy_threshold` AND whose ZCR falls within
/// the voiced/unvoiced speech band `[min_zcr, max_zcr]` (rejecting DC hum and high-frequency hiss),
/// with configurable hangover frames to prevent clipping word endings.
#[derive(Clone, Debug)]
pub struct EnergyZcrVad {
    energy_threshold: f32,
    min_zcr: f32,
    max_zcr: f32,
    hangover_frames: u32,
    hangover_left: u32,
}

impl Default for EnergyZcrVad {
    fn default() -> Self {
        Self::new(0.012, 0.004, 0.35, 8)
    }
}

impl EnergyZcrVad {
    pub fn new(energy_threshold: f32, min_zcr: f32, max_zcr: f32, hangover_frames: u32) -> Self {
        Self {
            energy_threshold: energy_threshold.clamp(0.0001, 0.9),
            min_zcr: min_zcr.clamp(0.0, 1.0),
            max_zcr: max_zcr.clamp(0.0, 1.0),
            hangover_frames,
            hangover_left: 0,
        }
    }

    /// Returns `true` when speech activity is detected (or during hangover).
    pub fn is_voice_active(&mut self, frame: &[f32]) -> bool {
        let rms = compute_rms_f32(frame);
        let zcr = compute_zcr_f32(frame);
        if rms >= self.energy_threshold && zcr >= self.min_zcr && zcr <= self.max_zcr {
            self.hangover_left = self.hangover_frames;
            true
        } else if self.hangover_left > 0 {
            self.hangover_left -= 1;
            true
        } else {
            false
        }
    }

    pub fn reset(&mut self) {
        self.hangover_left = 0;
    }
}

/// Smooth attack/release noise gate that attenuates signals below `threshold` cleanly without clicks.
#[derive(Clone, Debug)]
pub struct NoiseGate {
    threshold: f32,
    floor_gain: f32,
    envelope: f32,
    gain: f32,
    env_coeff: f32,
    attack_coeff: f32,
    release_coeff: f32,
}

impl Default for NoiseGate {
    fn default() -> Self {
        Self::new(DSP_DEFAULT_SAMPLE_RATE_HZ, 0.01, 0.0)
    }
}

impl NoiseGate {
    pub fn new(sample_rate_hz: f32, threshold: f32, floor_gain: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() {
            sample_rate_hz.clamp(8_000.0, 192_000.0)
        } else {
            DSP_DEFAULT_SAMPLE_RATE_HZ
        };
        Self {
            threshold: threshold.clamp(0.0, 1.0),
            floor_gain: floor_gain.clamp(0.0, 1.0),
            envelope: 0.0,
            gain: floor_gain.clamp(0.0, 1.0),
            env_coeff: 1.0 - (-1.0 / (sr * 0.008).max(1.0)).exp(),
            attack_coeff: 1.0 - (-1.0 / (sr * 0.003).max(1.0)).exp(),
            release_coeff: 1.0 - (-1.0 / (sr * 0.060).max(1.0)).exp(),
        }
    }

    #[inline]
    pub fn process_sample(&mut self, input: f32) -> f32 {
        let x = sanitize_f32(input);
        let level = x.abs();
        self.envelope += (level - self.envelope) * self.env_coeff;
        let target_gain = if self.envelope >= self.threshold {
            1.0
        } else {
            self.floor_gain
        };
        let coeff = if target_gain > self.gain {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.gain += (target_gain - self.gain) * coeff;
        (x * self.gain).clamp(-1.0, 1.0)
    }

    pub fn process_block(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.process_sample(*s);
        }
    }

    pub fn reset(&mut self) {
        self.envelope = 0.0;
        self.gain = self.floor_gain;
    }
}

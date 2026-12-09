//! 3D positional voice attenuation, constant-power stereo panning, and radio channel mixing.

use americasm_proto::VoiceRange;

/// Default crisp gain applied to matching radio channel audio.
pub const RADIO_GAIN: f32 = 0.85;

/// Listener world position and orthonormal horizontal basis vectors (`forward`, `right`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ListenerPose {
    pub pos: [f32; 3],
    pub forward: [f32; 3],
    pub right: [f32; 3],
}

impl ListenerPose {
    /// Builds a [`ListenerPose`] from world position and yaw heading (radians, 0 = +Y north,
    /// matching standard right-handed heading convention where `right = (cos h, -sin h, 0)`).
    pub fn from_pos_heading(pos: [f32; 3], heading_rad: f32) -> Self {
        let (s, c) = heading_rad.sin_cos();
        Self {
            pos,
            forward: [-s, c, 0.0],
            right: [c, s, 0.0],
        }
    }

    /// Computes the orthonormal upward camera vector (`right × forward`, falling back to `+Z`).
    pub fn up(&self) -> [f32; 3] {
        let c = crate::dsp::cross3(self.right, self.forward);
        let len_sq = c[0] * c[0] + c[1] * c[1] + c[2] * c[2];
        if !len_sq.is_finite() || len_sq <= 1e-12 {
            [0.0, 0.0, 1.0]
        } else {
            let inv = 1.0 / len_sq.sqrt();
            [c[0] * inv, c[1] * inv, c[2] * inv]
        }
    }
}

/// Stereo gain and routing metadata for rendering one speaker frame.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct SpatialMix {
    pub gain: f32,
    pub left_gain: f32,
    pub right_gain: f32,
    pub distance_m: f32,
    pub is_radio: bool,
}

/// Computes smooth inverse-distance rolloff gain in `[0.0, 1.0]`:
/// - `1.0` when `dist_m <= ref_dist`
/// - `0.0` when `dist_m >= max_dist` (or non-finite)
/// - Smooth clamped inverse-distance curve tapering cleanly to `0.0` at `max_dist`.
pub fn inverse_distance_gain(dist_m: f32, ref_dist: f32, max_dist: f32) -> f32 {
    if !dist_m.is_finite() || !ref_dist.is_finite() || !max_dist.is_finite() || max_dist <= 0.0 {
        return 0.0;
    }
    if dist_m <= ref_dist.max(0.1) {
        return 1.0;
    }
    if dist_m >= max_dist {
        return 0.0;
    }
    let r = ref_dist.max(0.1);
    let raw = r / dist_m;
    let floor = r / max_dist;
    ((raw - floor) / (1.0 - floor)).clamp(0.0, 1.0)
}

/// Computes 3D proximity stereo mix or radio channel mix for a received voice frame.
pub fn compute_spatial_mix(
    listener: ListenerPose,
    speaker_pos: [f32; 3],
    range: VoiceRange,
    speaker_radio_freq: u32,
    listener_radio_freq: u32,
) -> SpatialMix {
    // Matching active radio frequency takes precedence (distance-independent centered mix).
    if speaker_radio_freq > 0 && speaker_radio_freq == listener_radio_freq {
        let half = RADIO_GAIN * std::f32::consts::FRAC_1_SQRT_2;
        return SpatialMix {
            gain: RADIO_GAIN,
            left_gain: half,
            right_gain: half,
            distance_m: 0.0,
            is_radio: true,
        };
    }

    // If speaker transmitted strictly on a different radio freq, do not bleed into proximity.
    if speaker_radio_freq > 0 {
        return SpatialMix::default();
    }

    let dx = speaker_pos[0] - listener.pos[0];
    let dy = speaker_pos[1] - listener.pos[1];
    let dz = speaker_pos[2] - listener.pos[2];
    let dist_sq = dx * dx + dy * dy + dz * dz;
    let max_dist = range.max_distance_m();
    if !dist_sq.is_finite()
        || !max_dist.is_finite()
        || max_dist <= 0.0
        || dist_sq >= max_dist * max_dist
    {
        return SpatialMix {
            gain: 0.0,
            left_gain: 0.0,
            right_gain: 0.0,
            distance_m: if dist_sq.is_finite() {
                dist_sq.sqrt()
            } else {
                f32::INFINITY
            },
            is_radio: false,
        };
    }

    let dist = dist_sq.sqrt();
    let ref_dist = (max_dist * 0.15).max(0.75);
    let gain = inverse_distance_gain(dist, ref_dist, max_dist);
    if gain <= 0.0 {
        return SpatialMix {
            gain: 0.0,
            left_gain: 0.0,
            right_gain: 0.0,
            distance_m: dist,
            is_radio: false,
        };
    }

    // Constant-power stereo pan in [-1.0 (full left), +1.0 (full right)].
    let pan = if dist > 1e-3 {
        let inv_dist = 1.0 / dist;
        ((dx * listener.right[0] + dy * listener.right[1] + dz * listener.right[2]) * inv_dist)
            .clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI; // [0, pi/2]
    let (sin_a, cos_a) = angle.sin_cos();
    SpatialMix {
        gain,
        left_gain: gain * cos_a,
        right_gain: gain * sin_a,
        distance_m: dist,
        is_radio: false,
    }
}

/// Mixes mono PCM16 samples into interleaved stereo `[L, R, L, R, ...]` using `mix`.
pub fn apply_stereo_mix(mono_pcm: &[i16], mix: SpatialMix, out_stereo: &mut Vec<i16>) {
    out_stereo.clear();
    let total = mono_pcm.len() * 2;
    if mix.gain <= 0.0 {
        out_stereo.resize(total, 0);
        return;
    }
    out_stereo.reserve(total);
    let lg = mix.left_gain;
    let rg = mix.right_gain;
    let lo = f32::from(i16::MIN);
    let hi = f32::from(i16::MAX);
    for &sample in mono_pcm {
        let f = f32::from(sample);
        let l = (f * lg).round().clamp(lo, hi) as i16;
        let r = (f * rg).round().clamp(lo, hi) as i16;
        out_stereo.push(l);
        out_stereo.push(r);
    }
}

/// Zero-allocation multi-speaker stereo bus accumulator (`accum_stereo` is interleaved `[L, R, ...]`).
///
/// Directly accumulates one speaker's mono PCM16 into a shared `f32` stereo bus without intermediate
/// per-speaker stereo buffers or per-speaker `round()`/`clamp()` work.
pub fn accumulate_stereo_mix_f32(mono_pcm: &[i16], mix: SpatialMix, accum_stereo: &mut [f32]) {
    if mix.gain <= 0.0 {
        return;
    }
    let lg = mix.left_gain;
    let rg = mix.right_gain;
    for (&sample, dst) in mono_pcm.iter().zip(accum_stereo.chunks_exact_mut(2)) {
        let f = f32::from(sample);
        dst[0] += f * lg;
        dst[1] += f * rg;
    }
}

/// Finalizes a summed `f32` stereo bus into clamped interleaved PCM16 samples (reusing `out_stereo`).
pub fn finalize_stereo_mix_i16(accum_stereo: &[f32], out_stereo: &mut Vec<i16>) {
    out_stereo.clear();
    out_stereo.reserve(accum_stereo.len());
    let lo = f32::from(i16::MIN);
    let hi = f32::from(i16::MAX);
    out_stereo.extend(accum_stereo.iter().map(|&s| s.round().clamp(lo, hi) as i16));
}

//! Track V3.5 Voice v2 DSP verification suite:
//! - Directional left vs right panning energy & ITD/ILD cues from live 3D camera pose
//! - Acoustic occlusion high-frequency attenuation (>10 dB drop at 6 kHz)
//! - Radio 300–3400 Hz bandpass attenuation, squelch clicks, static noise floor, priority ducking
//! - Energy/ZCR VAD, smooth noise gate, per-player mute/volume overrides (0.0..=2.0)
//! - Zero NaN/Inf/clipping across 10,000+ samples under stress

use std::f32::consts::PI;

use americasm_proto::{PlayerId, VoiceRange};
use americasm_voice::{
    AcousticOcclusionFilter, CameraListenerPose, DSP_DEFAULT_SAMPLE_RATE_HZ, EnergyZcrVad,
    ListenerPose, NoiseGate, OCCLUSION_CLOSED_HZ, OCCLUSION_OPEN_AIR_HZ, RadioChannelInput,
    RadioDspConfig, RadioDspProcessor, SpatialVoiceMixer, compute_rms_f32,
};

fn gen_sine(freq_hz: f32, sample_rate_hz: f32, len: usize, amp: f32) -> Vec<f32> {
    (0..len)
        .map(|i| amp * (2.0 * PI * freq_hz * (i as f32) / sample_rate_hz).sin())
        .collect()
}

fn channel_rms_stereo(interleaved: &[f32]) -> (f32, f32) {
    let mut sum_l = 0.0f64;
    let mut sum_r = 0.0f64;
    let frames = interleaved.len() / 2;
    for ch in interleaved.chunks_exact(2) {
        sum_l += f64::from(ch[0]) * f64::from(ch[0]);
        sum_r += f64::from(ch[1]) * f64::from(ch[1]);
    }
    let n = frames.max(1) as f64;
    ((sum_l / n).sqrt() as f32, (sum_r / n).sqrt() as f32)
}

#[test]
fn directional_left_vs_right_panning_energy_and_itd() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let pose = CameraListenerPose::new(
        [0.0, 0.0, 1.7],
        [0.0, 1.0, 0.0], // forward = +Y
        [1.0, 0.0, 0.0], // right = +X
        [0.0, 0.0, 1.0], // up = +Z
    );
    let signal = gen_sine(1_000.0, sr, 2_048, 0.5);

    // Speaker to the left (-X)
    let mut mixer_l = SpatialVoiceMixer::new(sr);
    let mut bus_l = vec![0.0f32; signal.len() * 2];
    let params_l = mixer_l.mix_speaker_f32(
        PlayerId(1),
        pose,
        [-4.0, 0.5, 1.7],
        VoiceRange::Normal,
        0.0,
        &signal,
        &mut bus_l,
    );
    let (left_e, right_e) = channel_rms_stereo(&bus_l);
    assert!(
        left_e > right_e * 3.0,
        "speaker on left should dominate left ear: L={left_e:.4} R={right_e:.4}"
    );
    assert!(
        params_l.right_delay_samples > params_l.left_delay_samples,
        "left source should delay right ear (ITD): {params_l:?}"
    );

    // Speaker to the right (+X)
    let mut mixer_r = SpatialVoiceMixer::new(sr);
    let mut bus_r = vec![0.0f32; signal.len() * 2];
    let params_r = mixer_r.mix_speaker_f32(
        PlayerId(2),
        pose,
        [4.0, 0.5, 1.7],
        VoiceRange::Normal,
        0.0,
        &signal,
        &mut bus_r,
    );
    let (left_e2, right_e2) = channel_rms_stereo(&bus_r);
    assert!(
        right_e2 > left_e2 * 3.0,
        "speaker on right should dominate right ear: L={left_e2:.4} R={right_e2:.4}"
    );
    assert!(
        params_r.left_delay_samples > params_r.right_delay_samples,
        "right source should delay left ear (ITD): {params_r:?}"
    );

    // Speaker centered in front (+Y) -> symmetric energy
    let mut mixer_c = SpatialVoiceMixer::new(sr);
    let mut bus_c = vec![0.0f32; signal.len() * 2];
    let lp = ListenerPose::from_pos_heading([0.0, 0.0, 1.7], 0.0);
    assert_eq!(lp.up(), [0.0, 0.0, 1.0]);
    let _ = mixer_c.mix_speaker_f32(
        PlayerId(3),
        lp,
        [0.0, 4.0, 1.7],
        VoiceRange::Normal,
        0.0,
        &signal,
        &mut bus_c,
    );
    let (cl, cr) = channel_rms_stereo(&bus_c);
    assert!(
        (cl - cr).abs() < 1e-4 && cl > 0.05,
        "centered speaker should have balanced stereo energy: L={cl:.4} R={cr:.4}"
    );
}

#[test]
fn acoustic_occlusion_attenuates_6khz_by_more_than_10db() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let tone_6khz = gen_sine(6_000.0, sr, 4_800, 0.7);

    let mut open_filter = AcousticOcclusionFilter::new(sr);
    open_filter.set_occlusion_immediate(0.0);
    assert!((open_filter.current_cutoff_hz() - OCCLUSION_OPEN_AIR_HZ).abs() < 1.0);
    let mut open_out = tone_6khz.clone();
    open_filter.process_block(&mut open_out);

    let mut closed_filter = AcousticOcclusionFilter::new(sr);
    closed_filter.set_occlusion_immediate(1.0);
    assert!((closed_filter.current_cutoff_hz() - OCCLUSION_CLOSED_HZ).abs() < 1.0);
    let mut closed_out = tone_6khz.clone();
    closed_filter.process_block(&mut closed_out);

    // Measure steady-state RMS after initial transient
    let rms_open = compute_rms_f32(&open_out[1000..]);
    let rms_closed = compute_rms_f32(&closed_out[1000..]);
    let drop_db = 20.0 * (rms_open / rms_closed.max(1e-9)).log10();
    assert!(
        drop_db > 10.0,
        "expected >10 dB drop at 6 kHz when occluded, got {drop_db:.2} dB (open={rms_open:.4}, closed={rms_closed:.4})"
    );
}

#[test]
fn radio_bandpass_attenuates_outside_300_to_3400_hz() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let cfg = RadioDspConfig {
        sample_rate_hz: sr,
        static_noise_floor: 0.0, // disable static to measure pure bandpass response
        ..RadioDspConfig::default()
    };

    let measure = |freq_hz: f32| -> f32 {
        let mut radio = RadioDspProcessor::new(cfg);
        let mut buf = gen_sine(freq_hz, sr, 4_800, 0.5);
        radio.process_block(&mut buf);
        compute_rms_f32(&buf[1_200..])
    };

    let rms_pass = measure(1_000.0);
    let rms_low = measure(80.0);
    let rms_high = measure(10_000.0);

    let low_drop_db = 20.0 * (rms_pass / rms_low.max(1e-9)).log10();
    let high_drop_db = 20.0 * (rms_pass / rms_high.max(1e-9)).log10();

    assert!(
        low_drop_db > 12.0,
        "expected >12 dB attenuation at 80 Hz below 300 Hz HPF, got {low_drop_db:.2} dB"
    );
    assert!(
        high_drop_db > 12.0,
        "expected >12 dB attenuation at 10 kHz above 3400 Hz LPF, got {high_drop_db:.2} dB"
    );
}

#[test]
fn radio_priority_ducking_attenuates_lower_priority_channel() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let cfg = RadioDspConfig {
        sample_rate_hz: sr,
        static_noise_floor: 0.0,
        duck_gain: 0.2,
        active_rms_threshold: 0.02,
    };

    let low_prio_tone = gen_sine(1_200.0, sr, 4_800, 0.4);
    let high_prio_active = gen_sine(600.0, sr, 4_800, 0.4);
    let silent = vec![0.0f32; 4_800];

    // Case 1: Only low-priority channel active (high-priority silent) -> no ducking
    let mut radio_noduck = RadioDspProcessor::new(cfg);
    let mut out_noduck = vec![0.0f32; 4_800];
    radio_noduck.mix_priority_channels(
        &[
            RadioChannelInput {
                channel_id: 1,
                priority: 1,
                samples: &low_prio_tone,
            },
            RadioChannelInput {
                channel_id: 2,
                priority: 10,
                samples: &silent,
            },
        ],
        &mut out_noduck,
    );

    // Case 2: Both active; compare contribution of low-priority channel by isolating high-priority alone
    let mut radio_both = RadioDspProcessor::new(cfg);
    let mut out_both = vec![0.0f32; 4_800];
    radio_both.mix_priority_channels(
        &[
            RadioChannelInput {
                channel_id: 1,
                priority: 1,
                samples: &low_prio_tone,
            },
            RadioChannelInput {
                channel_id: 2,
                priority: 10,
                samples: &high_prio_active,
            },
        ],
        &mut out_both,
    );

    // Measure 1200 Hz component energy via matched inner product on the steady-state tail
    let corr_1200 = |sig: &[f32]| -> f32 {
        let mut s_cos = 0.0f64;
        let mut s_sin = 0.0f64;
        let n = (sig.len() - 1_500) as f64;
        for (idx, &v) in sig.iter().enumerate().skip(1_500) {
            let ph = 2.0 * std::f64::consts::PI * 1_200.0 * (idx as f64) / f64::from(sr);
            s_cos += f64::from(v) * ph.cos();
            s_sin += f64::from(v) * ph.sin();
        }
        ((s_cos * s_cos + s_sin * s_sin).sqrt() / n) as f32
    };

    let unducked_1200 = corr_1200(&out_noduck);
    let ducked_1200 = corr_1200(&out_both);
    assert!(
        ducked_1200 < unducked_1200 * 0.45,
        "lower-priority channel should be ducked when higher-priority channel is active: unducked={unducked_1200:.4}, ducked={ducked_1200:.4}"
    );
}

#[test]
fn vad_noise_gate_and_per_player_volume_mute_overrides() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let mut vad = EnergyZcrVad::default();

    // Silence -> inactive
    let silence = vec![0.0f32; 960];
    assert!(!vad.is_voice_active(&silence));

    // Speech-band 440 Hz tone -> active
    let speech_like = gen_sine(440.0, sr, 960, 0.25);
    assert!(vad.is_voice_active(&speech_like));

    // Noise gate suppresses sub-threshold hum and passes louder speech
    let mut gate = NoiseGate::new(sr, 0.05, 0.0);
    let mut quiet = gen_sine(300.0, sr, 2_400, 0.005);
    gate.process_block(&mut quiet);
    assert!(compute_rms_f32(&quiet[500..]) < 0.001);

    let mut loud = gen_sine(300.0, sr, 2_400, 0.4);
    gate.process_block(&mut loud);
    assert!(compute_rms_f32(&loud[1_000..]) > 0.20);

    // Per-player mute & volume overrides (0.0..=2.0)
    let mut mixer = SpatialVoiceMixer::new(sr);
    let pid = PlayerId(7);
    assert!((mixer.player_effective_gain(pid) - 1.0).abs() < 1e-6);
    mixer.set_player_volume(pid, 5.0); // clamped to 2.0
    assert!((mixer.player_effective_gain(pid) - 2.0).abs() < 1e-6);
    mixer.set_player_volume(pid, -3.0); // clamped to 0.0
    assert!((mixer.player_effective_gain(pid) - 0.0).abs() < 1e-6);
    mixer.set_player_volume(pid, 1.5);
    mixer.set_player_muted(pid, true);
    assert_eq!(mixer.player_effective_gain(pid), 0.0);
    mixer.set_player_muted(pid, false);
    assert!((mixer.player_effective_gain(pid) - 1.5).abs() < 1e-6);
}

#[test]
fn zero_nan_zero_clipping_across_10000_samples_under_stress() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let total = 10_000usize;
    let mut occ = AcousticOcclusionFilter::new(sr);
    let mut radio = RadioDspProcessor::new(RadioDspConfig {
        sample_rate_hz: sr,
        static_noise_floor: 0.01,
        ..RadioDspConfig::default()
    });
    let mut mixer = SpatialVoiceMixer::new(sr);
    mixer.set_player_volume(PlayerId(1), 2.0);
    let pose = CameraListenerPose::from_pos_heading([0.0, 0.0, 0.0], 0.5);

    radio.trigger_squelch_open();
    let mut mono = Vec::with_capacity(total);
    for i in 0..total {
        // Rapidly modulate occlusion and inject occasional NaN/Inf/extreme spikes
        let occ_val = if i % 500 < 250 { 0.0 } else { 1.0 };
        occ.set_occlusion(occ_val);
        if i == 8_000 {
            radio.trigger_squelch_close();
        }
        let raw = match i {
            100 => f32::NAN,
            200 => f32::INFINITY,
            300 => f32::NEG_INFINITY,
            400 => 100.0,
            _ => 0.9 * (2.0 * PI * 750.0 * (i as f32) / sr).sin(),
        };
        let y_occ = occ.process_sample(raw);
        let y_rad = radio.process_sample(y_occ);
        assert!(y_occ.is_finite() && (-1.0..=1.0).contains(&y_occ));
        assert!(y_rad.is_finite() && (-1.0..=1.0).contains(&y_rad));
        mono.push(y_rad);
    }

    let mut stereo = vec![0.0f32; total * 2];
    mixer.mix_speaker_f32(
        PlayerId(1),
        pose,
        [1.0, 1.0, 0.2],
        VoiceRange::Shout,
        0.75,
        &mono,
        &mut stereo,
    );
    SpatialVoiceMixer::finalize_stereo_bus_f32(&mut stereo);
    for (idx, &s) in stereo.iter().enumerate() {
        assert!(
            s.is_finite() && (-1.0..=1.0).contains(&s),
            "sample {idx} out of bounds or non-finite: {s}"
        );
    }
}

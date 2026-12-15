//! AmericasM V3.0 L2a — 3D ITD/ILD + Head-Shadow Spatializer, Tactical Radio DSP,
//! Scriptable Voice Zone / Megaphone Modifiers, F06 Blocklist Enforcement, and < 50 us Microbench.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::f32::consts::PI;
use std::hint::black_box;
use std::time::{Instant, Duration};

use americasm_proto::{PlayerId, VoiceFrame, VoiceRange};
use americasm_voice::{
    CODEC_PCM16, CameraListenerPose, DSP_DEFAULT_SAMPLE_RATE_HZ, HEAD_SHADOW_OPEN_HZ,
    HEAD_SHADOW_SHADOWED_HZ, HeadShadowFilter, LiveAudioEngine, MAX_ITD_SECONDS,
    OPUS_FRAME_SAMPLES, RadioDspConfig, RadioDspProcessor, SpatialVoiceMixer,
    SpeakerSpatializer3D, VOICE_SAMPLE_RATE_HZ, VoiceAcousticMode, VoiceZoneModifier,
    compute_rms_f32, generate_ptt_squelch_chirp,
};

fn gen_sine(freq_hz: f32, sr: f32, len: usize, amp: f32) -> Vec<f32> {
    (0..len)
        .map(|i| amp * (2.0 * PI * freq_hz * (i as f32) / sr).sin())
        .collect()
}

fn stereo_channel_rms(interleaved: &[f32]) -> (f32, f32) {
    let mut sum_l = 0.0f64;
    let mut sum_r = 0.0f64;
    let n = (interleaved.len() / 2).max(1) as f64;
    for pair in interleaved.chunks_exact(2) {
        sum_l += f64::from(pair[0]) * f64::from(pair[0]);
        sum_r += f64::from(pair[1]) * f64::from(pair[1]);
    }
    ((sum_l / n).sqrt() as f32, (sum_r / n).sqrt() as f32)
}

#[test]
fn spatializer_3d_itd_exact_sample_offset_and_stereo_panning() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let listener = CameraListenerPose::new(
        [0.0, 0.0, 1.7],
        [0.0, 1.0, 0.0], // forward = +Y
        [1.0, 0.0, 0.0], // right = +X
        [0.0, 0.0, 1.0], // up = +Z
    );

    // Impulse at sample index 10 to measure exact ITD arrival delay between ears.
    let mut impulse = vec![0.0f32; 128];
    impulse[10] = 1.0;

    // 1. Source directly to the right (+X) -> right ear leads, left ear delayed by ~31 samples (~0.65 ms).
    let mut spat_r = SpeakerSpatializer3D::new(sr);
    let mut bus_r = vec![0.0f32; impulse.len() * 2];
    let params_r = spat_r.process_frame_stereo(
        listener,
        [5.0, 0.0, 1.7],
        VoiceRange::Normal,
        1.0,
        &impulse,
        &mut bus_r,
    );
    let expected_itd = (MAX_ITD_SECONDS * sr).round() as usize;
    assert_eq!(params_r.left_delay_samples, expected_itd);
    assert_eq!(params_r.right_delay_samples, 0);

    let peak_idx = |bus: &[f32], ch: usize| -> usize {
        bus.chunks_exact(2)
            .enumerate()
            .max_by(|(_, a), (_, b)| a[ch].abs().total_cmp(&b[ch].abs()))
            .map(|(idx, _)| idx)
            .unwrap()
    };
    let l_peak_r = peak_idx(&bus_r, 0);
    let r_peak_r = peak_idx(&bus_r, 1);
    assert_eq!(r_peak_r, 10, "ipsilateral right ear should arrive at sample 10");
    assert_eq!(
        l_peak_r.saturating_sub(r_peak_r),
        expected_itd,
        "contralateral left ear should lag by exactly {expected_itd} samples (0.65 ms @ 48 kHz)"
    );

    // 2. Source directly to the left (-X) -> left ear leads, right ear delayed by ~31 samples.
    let mut spat_l = SpeakerSpatializer3D::new(sr);
    let mut bus_l = vec![0.0f32; impulse.len() * 2];
    let params_l = spat_l.process_frame_stereo(
        listener,
        [-5.0, 0.0, 1.7],
        VoiceRange::Normal,
        1.0,
        &impulse,
        &mut bus_l,
    );
    assert_eq!(params_l.left_delay_samples, 0);
    assert_eq!(params_l.right_delay_samples, expected_itd);
    let l_peak_l = peak_idx(&bus_l, 0);
    let r_peak_l = peak_idx(&bus_l, 1);
    assert_eq!(l_peak_l, 10);
    assert_eq!(r_peak_l.saturating_sub(l_peak_l), expected_itd);

    // 3. Stereo panning energy check with a 1 kHz tone.
    let tone = gen_sine(1_000.0, sr, OPUS_FRAME_SAMPLES, 0.5);
    let mut bus_tone_r = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
    spat_r.reset();
    spat_r.process_frame_stereo(
        listener,
        [4.0, 1.0, 1.7],
        VoiceRange::Normal,
        1.0,
        &tone,
        &mut bus_tone_r,
    );
    let (le_r, re_r) = stereo_channel_rms(&bus_tone_r);
    assert!(
        re_r > le_r * 3.0,
        "right speaker must dominate right ear energy: L={le_r:.4}, R={re_r:.4}"
    );

    let mut bus_tone_l = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
    spat_l.reset();
    spat_l.process_frame_stereo(
        listener,
        [-4.0, 1.0, 1.7],
        VoiceRange::Normal,
        1.0,
        &tone,
        &mut bus_tone_l,
    );
    let (le_l, re_l) = stereo_channel_rms(&bus_tone_l);
    assert!(
        le_l > re_l * 3.0,
        "left speaker must dominate left ear energy: L={le_l:.4}, R={re_l:.4}"
    );
}

#[test]
fn head_shadow_lowpass_attenuates_high_frequencies_on_contralateral_ear() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let mut hs = HeadShadowFilter::default();
    hs.update_from_direction(sr, 1.0, 0.0); // full right -> left ear shadowed
    let (l_cut, r_cut) = hs.cutoffs_hz();
    assert!(
        (l_cut - HEAD_SHADOW_SHADOWED_HZ).abs() < 10.0,
        "contralateral left ear cutoff should drop near {HEAD_SHADOW_SHADOWED_HZ} Hz, got {l_cut}"
    );
    assert!(
        (r_cut - HEAD_SHADOW_OPEN_HZ).abs() < 10.0,
        "ipsilateral right ear cutoff should stay near {HEAD_SHADOW_OPEN_HZ} Hz, got {r_cut}"
    );

    // Compare 400 Hz vs 8 kHz ratio between shadowed left ear and open right ear.
    let measure_ratio = |freq_hz: f32| -> f32 {
        let mut f = HeadShadowFilter::default();
        f.update_from_direction(sr, 1.0, 0.0);
        let sig = gen_sine(freq_hz, sr, 2_400, 0.5);
        let mut l_out = Vec::with_capacity(sig.len());
        let mut r_out = Vec::with_capacity(sig.len());
        for &s in &sig {
            let (l, r) = f.process_stereo(s, s);
            l_out.push(l);
            r_out.push(r);
        }
        compute_rms_f32(&l_out[400..]) / compute_rms_f32(&r_out[400..]).max(1e-9)
    };

    let low_ratio = measure_ratio(400.0);
    let high_ratio = measure_ratio(8_000.0);
    assert!(
        low_ratio > 0.85,
        "low frequencies should diffract around head with minimal drop: ratio={low_ratio:.3}"
    );
    assert!(
        high_ratio < low_ratio * 0.55,
        "high frequencies (8 kHz) should be strongly head-shadowed on far ear: low={low_ratio:.3}, high={high_ratio:.3}"
    );
}

#[test]
fn tactical_radio_dsp_compression_squelch_chirps_and_bounded_non_nan() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;

    // 1. Start and end PTT squelch chirps are distinct, non-zero, finite, and bounded.
    let mut start_chirp = vec![0.0f32; 1_200];
    let mut end_chirp = vec![0.0f32; 1_200];
    generate_ptt_squelch_chirp(sr, true, &mut start_chirp);
    generate_ptt_squelch_chirp(sr, false, &mut end_chirp);

    let start_rms = compute_rms_f32(&start_chirp[..650]);
    let end_rms = compute_rms_f32(&end_chirp[..1_050]);
    assert!(start_rms > 0.01, "start PTT chirp must have audible energy: {start_rms}");
    assert!(end_rms > 0.01, "end PTT chirp must have audible energy: {end_rms}");
    assert_ne!(start_chirp, end_chirp, "start and end PTT chirps should be distinct");
    assert!(
        start_chirp.iter().chain(end_chirp.iter()).all(|s| s.is_finite() && (-1.0..=1.0).contains(s)),
        "PTT chirps must be strictly finite and bounded in [-1, 1]"
    );

    // 2. Soft-clipping compression + bandpass + NaN/Inf resilience.
    let mut radio = RadioDspProcessor::new(RadioDspConfig {
        sample_rate_hz: sr,
        static_noise_floor: 0.003,
        ..RadioDspConfig::default()
    });
    radio.set_compression_drive(1.8);
    radio.trigger_ptt_start_chirp();
    assert!(radio.is_squelch_active());

    let mut frame = gen_sine(1_000.0, sr, 4_800, 1.5); // overdriven shout
    frame[50] = f32::NAN;
    frame[100] = f32::INFINITY;
    frame[150] = f32::NEG_INFINITY;
    frame[200] = 999.0;
    radio.process_block(&mut frame);

    assert!(!radio.is_squelch_active(), "chirp should complete within 4800 samples");
    for (idx, &s) in frame.iter().enumerate() {
        assert!(
            s.is_finite() && (-1.0..=1.0).contains(&s),
            "radio output sample {idx} must be finite and bounded in [-1, 1], got {s}"
        );
    }
    let rms_out = compute_rms_f32(&frame[1_500..]);
    assert!(
        rms_out > 0.25 && rms_out < 0.95,
        "compressed tactical radio output should be well-leveled: rms={rms_out:.4}"
    );
}

#[test]
fn f06_blocklist_suppresses_blocked_speaker_across_all_voice_modes_and_engine() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let listener = CameraListenerPose::from_pos_heading([0.0, 0.0, 1.7], 0.0);
    let tone = gen_sine(880.0, sr, OPUS_FRAME_SAMPLES, 0.5);
    let blocked_pid = PlayerId(42);
    let allowed_pid = PlayerId(7);

    let modes = [
        (VoiceAcousticMode::Proximity3D, VoiceZoneModifier::proximity()),
        (VoiceAcousticMode::Radio, VoiceZoneModifier::radio()),
        (VoiceAcousticMode::Megaphone, VoiceZoneModifier::megaphone(4.0)),
        (VoiceAcousticMode::Intercom, VoiceZoneModifier::intercom(9)),
    ];

    let mut mixer = SpatialVoiceMixer::new(sr);
    let mut radio = RadioDspProcessor::default();
    // Crank volume override to max and explicitly unmute — F06 blocklist MUST still win!
    mixer.set_player_volume(blocked_pid, 2.0);
    mixer.set_player_muted(blocked_pid, false);
    mixer.set_player_blocked(blocked_pid, true);
    assert!(mixer.is_player_blocked(blocked_pid));
    assert_eq!(mixer.player_effective_gain(blocked_pid), 0.0);

    for (expected_mode, modifier) in modes {
        assert_eq!(modifier.mode, expected_mode);
        let mut bus = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        let params = mixer.mix_speaker_with_mode_f32(
            blocked_pid,
            listener,
            [2.0, 1.0, 1.7],
            VoiceRange::Shout,
            0.0,
            modifier,
            &mut radio,
            &tone,
            &mut bus,
        );
        assert_eq!(params.left_gain, 0.0, "mode {:?} leaked gain", modifier.mode);
        assert_eq!(params.right_gain, 0.0, "mode {:?} leaked gain", modifier.mode);
        assert!(
            bus.iter().all(|&s| s == 0.0),
            "F06 blocklist MUST emit zero samples in mode {:?}",
            modifier.mode
        );

        // Verify an unblocked speaker IS audible in the exact same mode!
        let mut allowed_bus = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        let _ = mixer.mix_speaker_with_mode_f32(
            allowed_pid,
            listener,
            [2.0, 1.0, 1.7],
            VoiceRange::Shout,
            0.0,
            modifier,
            &mut radio,
            &tone,
            &mut allowed_bus,
        );
        let (l_rms, r_rms) = stereo_channel_rms(&allowed_bus);
        assert!(
            l_rms > 0.01 || r_rms > 0.01,
            "allowed speaker should be audible in mode {:?}: L={l_rms:.4}, R={r_rms:.4}",
            modifier.mode
        );
    }

    // Verify megaphone extends 3D range past Normal (12 m) to 30 m while Proximity3D is silent at 30 m.
    let mut prox_far = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
    let _ = mixer.mix_speaker_with_mode_f32(
        allowed_pid,
        listener,
        [30.0, 0.0, 1.7],
        VoiceRange::Normal,
        0.0,
        VoiceZoneModifier::proximity(),
        &mut radio,
        &tone,
        &mut prox_far,
    );
    assert!(prox_far.iter().all(|&s| s == 0.0), "Normal proximity must be silent at 30 m");

    let mut mega_far = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
    let _ = mixer.mix_speaker_with_mode_f32(
        allowed_pid,
        listener,
        [30.0, 0.0, 1.7],
        VoiceRange::Normal,
        0.0,
        VoiceZoneModifier::megaphone(4.0),
        &mut radio,
        &tone,
        &mut mega_far,
    );
    let (ml, mr) = stereo_channel_rms(&mega_far);
    assert!(
        mr > ml * 2.5 && mr > 0.01,
        "Megaphone must be audible & right-panned at 30 m: L={ml:.4}, R={mr:.4}"
    );

    // End-to-end LiveAudioEngine F06 blocklist check on Radio + Megaphone frames.
    let mut engine = LiveAudioEngine::headless();
    engine.set_radio_freq(100);
    engine.set_player_blocked(blocked_pid, true);
    engine.set_speaker_modifier(blocked_pid, VoiceZoneModifier::megaphone(5.0));

    let now = Instant::now();
    let mut pcm_bytes = Vec::with_capacity(640);
    for i in 0..320 {
        let s = ((2.0 * PI * 600.0 * (i as f32) / 16_000.0).sin() * 12_000.0) as i16;
        pcm_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let frames: Vec<VoiceFrame> = (1..=4u32)
        .map(|seq| VoiceFrame {
            speaker_id: blocked_pid,
            seq,
            codec_id: CODEC_PCM16,
            sample_rate: VOICE_SAMPLE_RATE_HZ,
            channels: 1,
            range: VoiceRange::Shout,
            radio_freq: 100,
            data: pcm_bytes.clone(),
        })
        .collect();
    engine.ingest_rx_frames(frames, now);
    let mut positions = HashMap::new();
    positions.insert(blocked_pid, [1.0, 1.0, 1.7]);
    let mixed = engine.step_rx_mix_v2(listener, &positions, 0.0, now + Duration::from_millis(20));
    assert!(!mixed, "blocked speaker must never mix audio in LiveAudioEngine");
}

#[test]
fn microbench_3d_spatializer_under_50us_per_20ms_frame() {
    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let listener = CameraListenerPose::new(
        [0.0, 0.0, 1.7],
        [0.0, 1.0, 0.0],
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
    );
    let speaker_pos = [3.5, 2.0, 1.7];
    let mono = gen_sine(650.0, sr, OPUS_FRAME_SAMPLES, 0.45);
    let mut stereo = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
    let mut spatializer = SpeakerSpatializer3D::new(sr);

    // Warmup
    for _ in 0..32 {
        stereo.fill(0.0);
        let _ = spatializer.process_frame_stereo(
            listener,
            speaker_pos,
            VoiceRange::Normal,
            1.0,
            &mono,
            &mut stereo,
        );
    }

    const ITERS: usize = 2_000;
    let mut checksum = 0.0f32;
    let t0 = Instant::now();
    for _ in 0..ITERS {
        stereo.fill(0.0);
        let _ = spatializer.process_frame_stereo(
            black_box(listener),
            black_box(speaker_pos),
            VoiceRange::Normal,
            1.0,
            black_box(&mono),
            black_box(&mut stereo),
        );
        checksum += stereo[100];
    }
    let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    let us_per_frame = elapsed_us / ITERS as f64;
    let _ = black_box(checksum);

    // Release builds must be well under 50 us/frame (typically ~2-6 us/frame).
    // Debug builds run unoptimized, so allow a generous debug ceiling while still verifying speed.
    let budget_us = if cfg!(debug_assertions) { 400.0 } else { 50.0 };
    assert!(
        us_per_frame < budget_us,
        "3D spatializer exceeded {budget_us:.1} us/frame budget: got {us_per_frame:.2} us/frame"
    );
}

#[test]
fn l2b_cabin_and_interior_occlusion_muffles_closed_car_and_walls_keeps_same_car_and_open_window_bright() {
    use americasm_voice::{CabinAcousticState, SpatialVoiceProcessor};

    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let listener = CameraListenerPose::new(
        [0.0, 0.0, 1.7],
        [0.0, 1.0, 0.0],
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
    );
    let speaker_pos = [0.0, 2.0, 1.7];
    // High-frequency 4 kHz tone clearly differentiates open air / open window vs muffled cabin/wall.
    let tone = gen_sine(4_000.0, sr, OPUS_FRAME_SAMPLES, 0.5);

    let run_cabin = |state: CabinAcousticState, blocked: bool| -> (f32, f32) {
        let mut proc = SpatialVoiceProcessor::new(sr);
        let pid = PlayerId(55);
        proc.set_player_blocked(pid, blocked);
        let mut radio = RadioDspProcessor::default();
        let mut stereo = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        let mut last_resp = americasm_voice::CabinAcousticResponse::clear();
        // Run 4 frames (80 ms) so the 25 ms occlusion ramp settles cleanly.
        for _ in 0..4 {
            stereo.fill(0.0);
            let (_, resp) = proc.mix_speaker_with_cabin_f32(
                pid,
                listener,
                speaker_pos,
                VoiceRange::Normal,
                0.0,
                state,
                VoiceZoneModifier::proximity(),
                &mut radio,
                &tone,
                &mut stereo,
            );
            last_resp = resp;
        }
        (compute_rms_f32(&stereo), last_resp.cutoff_hz)
    };

    // 1. Same vehicle -> crystal clear (0 dB, 18 kHz).
    let same_car = CabinAcousticState {
        listener_vehicle_id: Some(77),
        speaker_vehicle_id: Some(77),
        ..CabinAcousticState::default()
    };
    let (rms_same, cut_same) = run_cabin(same_car, false);
    assert!((cut_same - 18_000.0).abs() < 1.0);
    assert!(rms_same > 0.15, "same-car voice should be bright & clear: {rms_same}");

    // 2. Closed vehicle cabin (speaker inside closed car, listener outside) -> heavily muffled.
    let closed_car = CabinAcousticState {
        listener_vehicle_id: None,
        speaker_vehicle_id: Some(77),
        speaker_door_open_mask: 0,
        speaker_window_broken_mask: 0,
        ..CabinAcousticState::default()
    };
    let (rms_closed, cut_closed) = run_cabin(closed_car, false);
    assert!(cut_closed < 2_000.0, "closed cabin cutoff should be < 2 kHz, got {cut_closed}");
    assert!(
        rms_closed < rms_same * 0.20,
        "closed car must heavily muffle 4 kHz speech (closed={rms_closed}, same={rms_same})"
    );

    // 3. Smashed/open window on speaker's car -> bright & dramatically louder than closed cabin.
    let open_window = CabinAcousticState {
        speaker_window_broken_mask: 1 << 0,
        ..closed_car
    };
    let (rms_open_win, cut_open_win) = run_cabin(open_window, false);
    assert!(cut_open_win > 7_000.0, "open window cutoff should be bright (> 7 kHz), got {cut_open_win}");
    assert!(
        rms_open_win > rms_closed * 4.0,
        "open window must be dramatically brighter than sealed cabin (open={rms_open_win}, closed={rms_closed})"
    );

    // 4. Cross-interior wall mismatch (listener outdoors id=0, speaker indoors id=42) -> muffled.
    let cross_interior = CabinAcousticState {
        listener_interior_id: 0,
        speaker_interior_id: 42,
        ..CabinAcousticState::default()
    };
    let (rms_wall, cut_wall) = run_cabin(cross_interior, false);
    assert!(cut_wall < 1_500.0, "interior wall cutoff should be < 1.5 kHz, got {cut_wall}");
    assert!(
        rms_wall < rms_same * 0.15,
        "cross-interior wall must strongly muffle speech (wall={rms_wall}, same={rms_same})"
    );

    // 5. F06 blocklist remains 100% absolute across same-car, open-window, radio, and megaphone!
    for state in [same_car, closed_car, open_window, cross_interior] {
        let (rms_blocked, _) = run_cabin(state, true);
        assert_eq!(rms_blocked, 0.0, "F06 blocked speaker must emit ZERO audio in state {state:?}");
    }
}

#[test]
fn l2b_microbench_cabin_processor_under_50us_per_frame() {
    use americasm_voice::{CabinAcousticState, SpatialVoiceProcessor};

    let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
    let listener = CameraListenerPose::new(
        [0.0, 0.0, 1.7],
        [0.0, 1.0, 0.0],
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
    );
    let speaker_pos = [3.0, 2.0, 1.7];
    let mono = gen_sine(800.0, sr, OPUS_FRAME_SAMPLES, 0.4);
    let mut stereo = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
    let mut proc = SpatialVoiceProcessor::new(sr);
    let mut radio = RadioDspProcessor::default();
    let pid = PlayerId(9);
    let cabin = CabinAcousticState {
        speaker_vehicle_id: Some(42),
        speaker_window_broken_mask: 0,
        ..CabinAcousticState::default()
    };

    for _ in 0..32 {
        stereo.fill(0.0);
        let _ = proc.mix_speaker_with_cabin_f32(
            pid,
            listener,
            speaker_pos,
            VoiceRange::Normal,
            0.0,
            cabin,
            VoiceZoneModifier::proximity(),
            &mut radio,
            &mono,
            &mut stereo,
        );
    }

    const ITERS: usize = 1_500;
    let mut checksum = 0.0f32;
    let t0 = Instant::now();
    for _ in 0..ITERS {
        stereo.fill(0.0);
        let _ = proc.mix_speaker_with_cabin_f32(
            pid,
            black_box(listener),
            black_box(speaker_pos),
            VoiceRange::Normal,
            0.0,
            black_box(cabin),
            VoiceZoneModifier::proximity(),
            &mut radio,
            black_box(&mono),
            black_box(&mut stereo),
        );
        checksum += stereo[64];
    }
    let us_per_frame = (t0.elapsed().as_secs_f64() * 1_000_000.0) / ITERS as f64;
    let _ = black_box(checksum);

    let budget_us = if cfg!(debug_assertions) { 450.0 } else { 50.0 };
    assert!(
        us_per_frame < budget_us,
        "L2b cabin processor exceeded {budget_us:.1} us/frame budget: got {us_per_frame:.2} us/frame"
    );
}

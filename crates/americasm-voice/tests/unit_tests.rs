use americasm_proto::{PlayerId, VoiceFrame, VoiceRange};
use americasm_voice::{
    DEFAULT_JITTER_TARGET_FRAMES, ImaAdpcmCodec, JitterBuffer, JitterPlayout, ListenerPose,
    MAX_JITTER_FRAMES, Pcm16Codec, RADIO_GAIN, VOICE_FRAME_SAMPLES, VadGate, VoiceCodec,
    accumulate_stereo_mix_f32, apply_stereo_mix, compute_spatial_mix, finalize_stereo_mix_i16,
    inverse_distance_gain,
};

#[test]
fn spatial_attenuation_stereo_pan_and_radio_channels() {
    let listener = ListenerPose::from_pos_heading([0.0, 0.0, 0.0], 0.0); // facing +Y, right = +X

    // Whisper = 3 m max, Normal = 12 m max, Shout = 30 m max!
    assert_eq!(inverse_distance_gain(0.5, 1.0, 12.0), 1.0);
    assert_eq!(inverse_distance_gain(12.0, 1.0, 12.0), 0.0);
    assert!(inverse_distance_gain(6.0, 1.0, 12.0) > 0.0);

    // Speaker to the right (+X = 2.0 m) pans right!
    let mix_right = compute_spatial_mix(listener, [2.0, 0.0, 0.0], VoiceRange::Normal, 0, 0);
    assert!(mix_right.right_gain > mix_right.left_gain);
    assert!(!mix_right.is_radio);

    // Speaker to the left (-X = -2.0 m) pans left!
    let mix_left = compute_spatial_mix(listener, [-2.0, 0.0, 0.0], VoiceRange::Normal, 0, 0);
    assert!(mix_left.left_gain > mix_left.right_gain);

    // Speaker beyond Whisper (3 m) is silent!
    let mix_far_whisper = compute_spatial_mix(listener, [5.0, 0.0, 0.0], VoiceRange::Whisper, 0, 0);
    assert_eq!(mix_far_whisper.gain, 0.0);

    // Radio channel matches across 5000 m with crisp centered gain!
    let mix_radio = compute_spatial_mix(
        listener,
        [5000.0, 0.0, 0.0],
        VoiceRange::Normal,
        145_500,
        145_500,
    );
    assert!(mix_radio.is_radio);
    assert_eq!(mix_radio.gain, RADIO_GAIN);
    assert!((mix_radio.left_gain - mix_radio.right_gain).abs() < 1e-4);

    // Different radio channel does not bleed!
    let mix_other_radio = compute_spatial_mix(
        listener,
        [1.0, 0.0, 0.0],
        VoiceRange::Shout,
        145_500,
        146_000,
    );
    assert_eq!(mix_other_radio.gain, 0.0);

    let mut stereo = Vec::new();
    apply_stereo_mix(&[10_000, -10_000], mix_right, &mut stereo);
    assert_eq!(stereo.len(), 4);
    assert!(stereo[1].abs() > stereo[0].abs());
}

#[test]
fn ima_adpcm_codec_vad_and_60ms_jitter_buffer_with_plc() {
    // Generate a 440 Hz sine wave 20 ms frame (320 samples @ 16 kHz).
    let pcm: Vec<i16> = (0..VOICE_FRAME_SAMPLES)
        .map(|i| {
            let t = (i as f32) / 16_000.0;
            ((t * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16
        })
        .collect();

    let mut codec = ImaAdpcmCodec::default();
    let encoded = codec.encode(&pcm).expect("encode adpcm");
    assert_eq!(encoded.len(), 164); // 4:1 compression (640 B PCM -> 164 B ADPCM!)
    let decoded = codec.decode(&encoded).expect("decode adpcm");
    assert_eq!(decoded.len(), VOICE_FRAME_SAMPLES);
    // Verify signal fidelity (mean abs error small relative to 16000 amplitude).
    let mae: f32 = pcm
        .iter()
        .zip(&decoded)
        .map(|(&a, &b)| (f32::from(a) - f32::from(b)).abs())
        .sum::<f32>()
        / (VOICE_FRAME_SAMPLES as f32);
    assert!(mae < 800.0, "ADPCM MAE too high: {mae}");

    // PLC smoothly attenuates previous frame to silence.
    let plc1 = codec.decode_plc();
    let plc2 = codec.decode_plc();
    let plc4 = {
        let _ = codec.decode_plc();
        codec.decode_plc()
    };
    assert_eq!(plc1.len(), VOICE_FRAME_SAMPLES);
    assert!(plc1.iter().any(|&s| s != 0));
    assert!(plc2.iter().map(|s| s.abs()).max() < plc1.iter().map(|s| s.abs()).max());
    assert!(plc4.iter().all(|&s| s == 0));

    // PCM16 roundtrip exact.
    let mut pcm_codec = Pcm16Codec::default();
    let raw = pcm_codec.encode(&pcm).unwrap();
    assert_eq!(pcm_codec.decode(&raw).unwrap(), pcm);

    // VAD gate suppresses silence, passes voice & PTT.
    let mut vad = VadGate::default();
    assert!(!vad.should_transmit(&vec![0i16; VOICE_FRAME_SAMPLES]));
    assert!(vad.should_transmit(&pcm));
    vad.set_push_to_talk(true);
    assert!(vad.should_transmit(&vec![0i16; VOICE_FRAME_SAMPLES]));

    // 60 ms JitterBuffer reorders out-of-order frames & triggers PLC on missing seq!
    let mut jb = JitterBuffer::new(DEFAULT_JITTER_TARGET_FRAMES);
    let mk = |seq: u32| VoiceFrame {
        speaker_id: PlayerId(2),
        seq,
        codec_id: codec.codec_id(),
        sample_rate: 16_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: encoded.clone(),
    };

    // Push seq 3, 1, 4 (missing seq 2!) -> primes at 3 frames (60 ms).
    jb.push(mk(3));
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Buffering);
    jb.push(mk(1));
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Buffering);
    jb.push(mk(4));

    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(mk(1)));
    assert_eq!(
        jb.pop_next_frame(),
        JitterPlayout::PacketLossConcealment { missing_seq: 2 }
    );
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(mk(3)));
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(mk(4)));
}

#[test]
fn zero_alloc_codec_and_fixed_ring_jitter_overflow_and_f32_bus_match_legacy() {
    let pcm: Vec<i16> = (0..VOICE_FRAME_SAMPLES)
        .map(|i| {
            let t = (i as f32) / 16_000.0;
            ((t * 330.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16
        })
        .collect();

    let mut c_legacy = ImaAdpcmCodec::default();
    let mut c_zero = ImaAdpcmCodec::default();
    let enc_legacy = c_legacy.encode(&pcm).unwrap();
    let mut enc_buf = Vec::new();
    c_zero.encode_into(&pcm, &mut enc_buf).unwrap();
    assert_eq!(enc_legacy, enc_buf);

    let dec_legacy = c_legacy.decode(&enc_legacy).unwrap();
    let mut dec_buf = Vec::new();
    c_zero.decode_into(&enc_buf, &mut dec_buf).unwrap();
    assert_eq!(dec_legacy, dec_buf);

    let plc_legacy = c_legacy.decode_plc();
    let mut plc_buf = Vec::new();
    c_zero.decode_plc_into(&mut plc_buf);
    assert_eq!(plc_legacy, plc_buf);

    // f32 stereo bus accumulation matches single-speaker apply_stereo_mix within 1 LSB.
    let listener = ListenerPose::from_pos_heading([0.0, 0.0, 0.0], 0.0);
    let mix = compute_spatial_mix(listener, [3.0, 1.0, 0.0], VoiceRange::Normal, 0, 0);
    let mut legacy_stereo = Vec::new();
    apply_stereo_mix(&dec_buf, mix, &mut legacy_stereo);
    let mut bus = vec![0.0f32; VOICE_FRAME_SAMPLES * 2];
    accumulate_stereo_mix_f32(&dec_buf, mix, &mut bus);
    let mut finalized = Vec::new();
    finalize_stereo_mix_i16(&bus, &mut finalized);
    assert_eq!(legacy_stereo, finalized);

    // Fixed-ring JitterBuffer handles overflow (> MAX_JITTER_FRAMES), duplicates, out-of-order,
    // and 5-frame PLC re-buffering identically to BTreeMap!
    let mut jb = JitterBuffer::new(2);
    let mk = |seq: u32| VoiceFrame {
        speaker_id: PlayerId(7),
        seq,
        codec_id: 1,
        sample_rate: 16_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![seq as u8],
    };
    for seq in 1..=(MAX_JITTER_FRAMES as u32 + 5) {
        jb.push(mk(seq));
    }
    assert_eq!(jb.buffered_frames(), MAX_JITTER_FRAMES);
    // Oldest 5 frames (1..=5) evicted; next playout starts at seq 6!
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(mk(6)));
    // Late frame (< 7) dropped!
    jb.push(mk(3));
    assert_eq!(jb.buffered_frames(), MAX_JITTER_FRAMES - 1);
    // Drain all remaining frames (7..=21).
    for expected in 7..=(MAX_JITTER_FRAMES as u32 + 5) {
        assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(mk(expected)));
    }
    assert_eq!(jb.buffered_frames(), 0);
    // 5 consecutive PLC frames, then 6th triggers Buffering!
    for i in 0..5 {
        assert_eq!(
            jb.pop_next_frame(),
            JitterPlayout::PacketLossConcealment {
                missing_seq: MAX_JITTER_FRAMES as u32 + 6 + i
            }
        );
    }
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Buffering);
}

fn jb_frame(seq: u32) -> VoiceFrame {
    VoiceFrame {
        speaker_id: PlayerId(9),
        seq,
        codec_id: americasm_voice::CODEC_OPUS,
        sample_rate: 48_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![1, 2, 3],
    }
}

#[test]
fn jitter_late_frame_does_not_reset_active_playout() {
    let mut jb = JitterBuffer::new(3);
    for s in 100..=102 {
        jb.push(jb_frame(s));
    }
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(jb_frame(100)));
    assert!(!jb.push(jb_frame(60)), "badly late frame must be dropped");
    assert_eq!(jb.buffered_frames(), 2);
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(jb_frame(101)));
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(jb_frame(102)));
}

#[test]
fn jitter_stray_far_forward_frame_does_not_reset_and_restart_needs_confirmation() {
    let mut jb = JitterBuffer::new(3);
    for s in 100..=102 {
        jb.push(jb_frame(s));
    }
    assert!(!jb.push(jb_frame(900)));
    assert_eq!(jb.buffered_frames(), 3);
    jb.push(jb_frame(103)); // in-window frame clears the stray candidate
    assert!(!jb.push(jb_frame(901)));
    assert!(!jb.push(jb_frame(902)));
    assert_eq!(jb.buffered_frames(), 4);
}

#[test]
fn jitter_orders_across_u32_wrap() {
    let mut jb = JitterBuffer::new(3);
    jb.push(jb_frame(u32::MAX));
    jb.push(jb_frame(1));
    jb.push(jb_frame(0));
    assert_eq!(
        jb.pop_next_frame(),
        JitterPlayout::Frame(jb_frame(u32::MAX))
    );
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(jb_frame(0)));
    assert_eq!(jb.pop_next_frame(), JitterPlayout::Frame(jb_frame(1)));
    // A frame just behind the wrap point is late, not a restart.
    assert!(!jb.push(jb_frame(u32::MAX - 3)));
}

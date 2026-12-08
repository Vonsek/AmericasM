#![forbid(unsafe_code)]

use std::time::Instant;

use americasm_proto::{PlayerId, VoiceFrame, VoiceRange};
use americasm_voice::{
    ImaAdpcmCodec, JitterBuffer, JitterPlayout, ListenerPose, VOICE_FRAME_SAMPLES,
    VOICE_SAMPLE_RATE_HZ, VoiceCodec, accumulate_stereo_mix_f32, apply_stereo_mix,
    compute_spatial_mix, finalize_stereo_mix_i16,
};

#[test]
#[ignore = "run in --release: cargo test --release -p americasm-voice --test perf_bench -- --ignored --nocapture"]
fn perf_bench_voice_16_speakers_release() {
    const SPEAKERS: usize = 16;
    const FRAMES: usize = 2_000;

    let mut enc_codecs: Vec<ImaAdpcmCodec> =
        (0..SPEAKERS).map(|_| ImaAdpcmCodec::default()).collect();
    let mut dec_codecs: Vec<ImaAdpcmCodec> =
        (0..SPEAKERS).map(|_| ImaAdpcmCodec::default()).collect();
    let mut jitters: Vec<JitterBuffer> = (0..SPEAKERS).map(|_| JitterBuffer::default()).collect();

    // Synthesize realistic 440+ Hz speech-like PCM16 frames for each speaker.
    let pcm_inputs: Vec<Vec<i16>> = (0..SPEAKERS)
        .map(|s| {
            let freq = 220.0 + (s as f32) * 35.0;
            (0..VOICE_FRAME_SAMPLES)
                .map(|i| {
                    let t = (i as f32) / f32::from(VOICE_SAMPLE_RATE_HZ);
                    ((t * freq * std::f32::consts::TAU).sin() * 14_000.0) as i16
                })
                .collect()
        })
        .collect();

    let listener = ListenerPose::from_pos_heading([0.0, 0.0, 10.0], 0.35);
    let speaker_positions: Vec<[f32; 3]> = (0..SPEAKERS)
        .map(|s| {
            let ang = (s as f32) * (std::f32::consts::TAU / SPEAKERS as f32);
            let dist = 2.0 + (s as f32) * 0.6; // within Normal 12 m
            [dist * ang.cos(), dist * ang.sin(), 10.0]
        })
        .collect();

    // Prime jitter buffers with 3 frames each.
    for seq in 1..=3u32 {
        for s in 0..SPEAKERS {
            let data = enc_codecs[s].encode(&pcm_inputs[s]).expect("encode");
            jitters[s].push(VoiceFrame {
                speaker_id: PlayerId((s + 1) as u16),
                seq,
                codec_id: 1,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data,
            });
        }
    }

    let mut stereo_scratch = Vec::with_capacity(VOICE_FRAME_SAMPLES * 2);
    let mut mixed_out = vec![0i32; VOICE_FRAME_SAMPLES * 2];
    let mut checksum = 0i64;

    let t0 = Instant::now();
    for f in 0..FRAMES {
        let seq = (f + 4) as u32;
        mixed_out.fill(0);
        for s in 0..SPEAKERS {
            let encoded = enc_codecs[s].encode(&pcm_inputs[s]).expect("encode");
            jitters[s].push(VoiceFrame {
                speaker_id: PlayerId((s + 1) as u16),
                seq,
                codec_id: 1,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: encoded,
            });
            let pcm = match jitters[s].pop_next_frame() {
                JitterPlayout::Frame(vf) => dec_codecs[s].decode(&vf.data).expect("decode"),
                JitterPlayout::PacketLossConcealment { .. } => dec_codecs[s].decode_plc(),
                JitterPlayout::Buffering => continue,
            };
            let mix = compute_spatial_mix(listener, speaker_positions[s], VoiceRange::Normal, 0, 0);
            apply_stereo_mix(&pcm, mix, &mut stereo_scratch);
            for (dst, &src) in mixed_out.iter_mut().zip(stereo_scratch.iter()) {
                *dst += i32::from(src);
            }
        }
        checksum = checksum.wrapping_add(i64::from(mixed_out[16]));
    }
    let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    let us_per_frame = elapsed_us / FRAMES as f64;

    println!("\n=== americasm-voice 16-Speaker 20 ms Full Pipeline Benchmark ===");
    println!(
        "Legacy allocating API (encode + jitter + decode + 3D mix): {us_per_frame:.2} us / 20ms-frame ({:.2} us/speaker) [checksum={checksum}]",
        us_per_frame / SPEAKERS as f64
    );

    // Zero-allocation hot-path API: `encode_into` + fixed-ring `JitterBuffer` + `decode_into` + `accumulate_stereo_mix_f32`.
    let mut enc_bufs: Vec<Vec<u8>> = (0..SPEAKERS).map(|_| Vec::with_capacity(164)).collect();
    let mut dec_scratch = Vec::with_capacity(VOICE_FRAME_SAMPLES);
    let mut accum_bus = vec![0.0f32; VOICE_FRAME_SAMPLES * 2];
    let mut out_stereo = Vec::with_capacity(VOICE_FRAME_SAMPLES * 2);
    let mut checksum_za = 0i64;

    // Recycle payload buffers across popped frames to simulate pooled UDP packet slab.
    let t1 = Instant::now();
    for f in 0..FRAMES {
        let seq = (f + FRAMES + 10) as u32;
        accum_bus.fill(0.0);
        for s in 0..SPEAKERS {
            enc_codecs[s]
                .encode_into(&pcm_inputs[s], &mut enc_bufs[s])
                .expect("encode_into");
            let payload = std::mem::take(&mut enc_bufs[s]);
            jitters[s].push(VoiceFrame {
                speaker_id: PlayerId((s + 1) as u16),
                seq,
                codec_id: 1,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: payload,
            });
            match jitters[s].pop_next_frame() {
                JitterPlayout::Frame(vf) => {
                    dec_codecs[s]
                        .decode_into(&vf.data, &mut dec_scratch)
                        .expect("decode_into");
                    // Recycle Vec capacity back into encoder slot!
                    enc_bufs[s] = vf.data;
                }
                JitterPlayout::PacketLossConcealment { .. } => {
                    dec_codecs[s].decode_plc_into(&mut dec_scratch);
                }
                JitterPlayout::Buffering => continue,
            }
            let mix = compute_spatial_mix(listener, speaker_positions[s], VoiceRange::Normal, 0, 0);
            accumulate_stereo_mix_f32(&dec_scratch, mix, &mut accum_bus);
        }
        finalize_stereo_mix_i16(&accum_bus, &mut out_stereo);
        checksum_za = checksum_za.wrapping_add(i64::from(out_stereo[16]));
    }
    let elapsed_za_us = t1.elapsed().as_secs_f64() * 1_000_000.0;
    let us_per_frame_za = elapsed_za_us / FRAMES as f64;
    println!(
        "Zero-alloc pipeline (encode_into + jitter + decode_into + f32 bus): {us_per_frame_za:.2} us / 20ms-frame ({:.2} us/speaker) [checksum={checksum_za}]",
        us_per_frame_za / SPEAKERS as f64
    );
}

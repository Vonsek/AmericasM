//! Live 48 kHz Opus + WASAPI 3D positional voice engine (`LiveAudioEngine`).
//!
//! Bridges lock-free capture/playback [`SpscPcmRing`] buffers, Push-to-Talk & VAD gating,
//! real `48 kHz` mono 20 ms [`OpusVoiceCodec`] (with in-band FEC + PLC), per-speaker 60 ms
//! [`JitterBuffer`]s, and 3D stereo spatial mixing (`Whisper`/`Normal`/`Shout` + radio).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use americasm_proto::{MAX_VOICE_PAYLOAD_BYTES, PlayerId, VoiceFrame, VoiceRange};

use crate::codec::{
    CODEC_IMA_ADPCM, CODEC_OPUS, CODEC_PCM16, ImaAdpcmCodec, Pcm16Codec, VOICE_SAMPLE_RATE_HZ,
    VadGate, VoiceCodec,
};
use crate::dsp::{
    CameraListenerPose, DSP_DEFAULT_SAMPLE_RATE_HZ, EnergyZcrVad, RadioDspConfig,
    RadioDspProcessor, SpatialVoiceMixer,
};
use crate::jitter::{DEFAULT_JITTER_TARGET_FRAMES, JitterBuffer, JitterPlayout};
use crate::opus::{
    OPUS_DEFAULT_BITRATE_BPS, OPUS_DEFAULT_COMPLEXITY, OPUS_DEFAULT_EXPECTED_LOSS_PERC,
    OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE_HZ, OpusVoiceCodec,
};
use crate::ring::SpscPcmRing;
use crate::spatial::ListenerPose;
use crate::wasapi::{AudioBackendMode, WasapiBackend, resample_mono_i16};

/// Default capture ring buffer size (`8192` mono samples ~ 170 ms at 48 kHz).
pub const DEFAULT_CAPTURE_RING_SAMPLES: usize = 8192;

/// Default playback ring buffer size (`16384` stereo interleaved samples ~ 170 ms at 48 kHz).
pub const DEFAULT_PLAYBACK_RING_SAMPLES: usize = 16_384;

/// Idle remote speaker eviction timeout (10 s).
const SPEAKER_EVICT_AFTER: Duration = Duration::from_secs(10);

/// Maximum simultaneous remote speaker Opus decoders kept in memory (DoS cap).
pub const MAX_CONCURRENT_SPEAKERS: usize = 32;

/// Configuration for [`LiveAudioEngine`].
#[derive(Clone, Debug)]
pub struct LiveAudioConfig {
    pub backend_mode: AudioBackendMode,
    pub bitrate_bps: i32,
    pub use_inband_fec: bool,
    pub expected_loss_perc: i32,
    pub vad_threshold_db: f32,
    pub vad_hangover_frames: u32,
    pub jitter_target_frames: usize,
    pub capture_ring_samples: usize,
    pub playback_ring_samples: usize,
}

impl Default for LiveAudioConfig {
    fn default() -> Self {
        Self {
            backend_mode: AudioBackendMode::AutoWasapi,
            bitrate_bps: OPUS_DEFAULT_BITRATE_BPS,
            use_inband_fec: true,
            expected_loss_perc: OPUS_DEFAULT_EXPECTED_LOSS_PERC,
            vad_threshold_db: -42.0,
            vad_hangover_frames: 8,
            jitter_target_frames: DEFAULT_JITTER_TARGET_FRAMES,
            capture_ring_samples: DEFAULT_CAPTURE_RING_SAMPLES,
            playback_ring_samples: DEFAULT_PLAYBACK_RING_SAMPLES,
        }
    }
}

/// Live audio health & telemetry snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveAudioStatus {
    pub capture_live: bool,
    pub playback_live: bool,
    pub headless: bool,
    pub ptt_active: bool,
    pub range: VoiceRange,
    pub radio_freq: u32,
    pub active_speakers: usize,
    pub capture_overruns: u64,
    pub playback_underruns: u64,
    pub tx_frames: u64,
    pub rx_frames: u64,
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
}

struct RemoteSpeakerDecoder {
    jitter: JitterBuffer,
    opus: OpusVoiceCodec,
    adpcm: ImaAdpcmCodec,
    pcm16: Pcm16Codec,
    last_codec_id: u8,
    last_heard: Instant,
    last_range: VoiceRange,
    last_radio_freq: u32,
}

impl RemoteSpeakerDecoder {
    fn new(now: Instant, jitter_target: usize) -> Self {
        Self {
            jitter: JitterBuffer::new(jitter_target),
            opus: OpusVoiceCodec::new_voip(),
            adpcm: ImaAdpcmCodec::default(),
            pcm16: Pcm16Codec::default(),
            last_codec_id: CODEC_OPUS,
            last_heard: now,
            last_range: VoiceRange::Normal,
            last_radio_freq: 0,
        }
    }
}

/// End-to-end live voice engine: WASAPI capture/playback + 48 kHz Opus (FEC/PLC) + 3D spatial mix.
pub struct LiveAudioEngine {
    capture_ring: Arc<SpscPcmRing>,
    playback_ring: Arc<SpscPcmRing>,
    backend: WasapiBackend,
    tx_codec: OpusVoiceCodec,
    vad: VadGate,
    energy_vad: EnergyZcrVad,
    vad_enabled: bool,
    ptt_active: bool,
    range: VoiceRange,
    radio_freq: u32,
    tx_seq: u32,
    jitter_target_frames: usize,
    tx_pcm_scratch: [i16; OPUS_FRAME_SAMPLES],
    tx_f32_scratch: Vec<f32>,
    tx_encoded_scratch: Vec<u8>,
    speakers: HashMap<PlayerId, RemoteSpeakerDecoder>,
    spatial_mixer: SpatialVoiceMixer,
    radio_dsp: RadioDspProcessor,
    muted_speakers: HashMap<PlayerId, bool>,
    rx_decode_scratch: Vec<i16>,
    rx_resampled_scratch: Vec<i16>,
    rx_mono_f32_scratch: Vec<f32>,
    mix_accum_f32: Vec<f32>,
    mix_out_i16: Vec<i16>,
    tx_frames: u64,
    rx_frames: u64,
    fec_recovered_frames: u64,
    plc_concealed_frames: u64,
}

impl LiveAudioEngine {
    /// Creates a new [`LiveAudioEngine`], starting WASAPI capture/playback when configured
    /// (`AudioBackendMode::AutoWasapi`) and falling back gracefully to headless when no
    /// audio device is available.
    pub fn new(config: LiveAudioConfig) -> Self {
        let capture_ring = Arc::new(SpscPcmRing::new(config.capture_ring_samples));
        let playback_ring = Arc::new(SpscPcmRing::new(config.playback_ring_samples));
        let backend = WasapiBackend::start(
            config.backend_mode,
            Arc::clone(&capture_ring),
            Arc::clone(&playback_ring),
        );
        let tx_codec = OpusVoiceCodec::with_config(
            config.bitrate_bps,
            config.use_inband_fec,
            config.expected_loss_perc,
            OPUS_DEFAULT_COMPLEXITY,
        );
        let vad = VadGate::new(config.vad_threshold_db, config.vad_hangover_frames);

        Self {
            capture_ring,
            playback_ring,
            backend,
            tx_codec,
            vad,
            energy_vad: EnergyZcrVad::default(),
            vad_enabled: false,
            ptt_active: false,
            range: VoiceRange::Normal,
            radio_freq: 0,
            tx_seq: 1,
            jitter_target_frames: config.jitter_target_frames,
            tx_pcm_scratch: [0i16; OPUS_FRAME_SAMPLES],
            tx_f32_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            tx_encoded_scratch: Vec::with_capacity(MAX_VOICE_PAYLOAD_BYTES),
            speakers: HashMap::new(),
            spatial_mixer: SpatialVoiceMixer::new(DSP_DEFAULT_SAMPLE_RATE_HZ),
            radio_dsp: RadioDspProcessor::new(RadioDspConfig::default()),
            muted_speakers: HashMap::new(),
            rx_decode_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            rx_resampled_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            rx_mono_f32_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            mix_accum_f32: vec![0.0f32; OPUS_FRAME_SAMPLES * 2],
            mix_out_i16: Vec::with_capacity(OPUS_FRAME_SAMPLES * 2),
            tx_frames: 0,
            rx_frames: 0,
            fec_recovered_frames: 0,
            plc_concealed_frames: 0,
        }
    }

    /// Creates a deterministic headless engine (never touches OS audio hardware).
    pub fn headless() -> Self {
        Self::new(LiveAudioConfig {
            backend_mode: AudioBackendMode::Headless,
            ..LiveAudioConfig::default()
        })
    }

    pub fn set_push_to_talk(&mut self, active: bool) {
        self.ptt_active = active;
        self.vad.set_push_to_talk(active);
    }

    pub fn set_range(&mut self, range: VoiceRange) {
        self.range = range;
    }

    pub fn set_radio_freq(&mut self, radio_freq: u32) {
        if self.radio_freq == 0 && radio_freq != 0 {
            self.radio_dsp.trigger_squelch_open();
        } else if self.radio_freq != 0 && radio_freq == 0 {
            self.radio_dsp.trigger_squelch_close();
        }
        self.radio_freq = radio_freq;
    }

    /// Enables or disables Energy+ZCR Voice Activity Detection (hands-free TX alongside PTT).
    pub fn set_vad_enabled(&mut self, enabled: bool) {
        self.vad_enabled = enabled;
        if !enabled {
            self.energy_vad.reset();
        }
    }

    /// Returns whether Energy+ZCR VAD is currently enabled.
    pub fn vad_enabled(&self) -> bool {
        self.vad_enabled
    }

    /// Sets per-player volume multiplier (`0.0..=2.0`) on the Voice v2 [`SpatialVoiceMixer`].
    pub fn set_player_volume(&mut self, player_id: PlayerId, gain: f32) {
        self.spatial_mixer.set_player_volume(player_id, gain);
    }

    /// Sets per-player mute flag on the Voice v2 [`SpatialVoiceMixer`].
    pub fn set_player_muted(&mut self, player_id: PlayerId, muted: bool) {
        self.muted_speakers.insert(player_id, muted);
        self.spatial_mixer.set_player_muted(player_id, muted);
    }

    /// Toggles per-player mute state and returns the new muted flag (`true` = muted).
    pub fn toggle_player_mute(&mut self, player_id: PlayerId) -> bool {
        let next = !self
            .muted_speakers
            .get(&player_id)
            .copied()
            .unwrap_or(false);
        self.set_player_muted(player_id, next);
        next
    }

    /// Returns the effective Voice v2 gain multiplier for `player_id` (`0.0` when muted).
    pub fn player_effective_gain(&self, player_id: PlayerId) -> f32 {
        self.spatial_mixer.player_effective_gain(player_id)
    }

    /// Injects a short, clean 440 Hz stereo test burst (60 ms) into the playback ring for `F8 voice_test`.
    pub fn trigger_voice_test_tone(&mut self) {
        let total_frames = OPUS_FRAME_SAMPLES * 3;
        let mut stereo = Vec::with_capacity(total_frames * 2);
        let freq = 440.0f32;
        let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
        for i in 0..total_frames {
            let env = if i < 240 {
                i as f32 / 240.0
            } else if i + 240 > total_frames {
                (total_frames - i) as f32 / 240.0
            } else {
                1.0
            };
            let s = ((2.0 * std::f32::consts::PI * freq * (i as f32) / sr).sin()
                * 0.25
                * env
                * 32767.0)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            stereo.push(s);
            stereo.push(s);
        }
        let _ = self.playback_ring.push_slice(&stereo);
    }

    /// Returns a shared handle to the lock-free 48 kHz mono capture ring buffer.
    pub fn capture_ring(&self) -> &Arc<SpscPcmRing> {
        &self.capture_ring
    }

    /// Returns a shared handle to the lock-free 48 kHz stereo interleaved playback ring buffer.
    pub fn playback_ring(&self) -> &Arc<SpscPcmRing> {
        &self.playback_ring
    }

    /// Injects 48 kHz mono PCM16 directly into the capture ring (for tests or external mic feeds).
    pub fn push_capture_pcm(&self, mono_48k: &[i16]) -> usize {
        self.capture_ring.push_slice(mono_48k)
    }

    /// Pops mixed 48 kHz interleaved stereo PCM16 from the playback ring (zero-pads on underrun).
    pub fn pop_playback_pcm(&self, dst_stereo_48k: &mut [i16]) -> usize {
        self.playback_ring.pop_or_silence(dst_stereo_48k)
    }

    /// Consumes one 20 ms (`960`-sample) mono 48 kHz frame from the capture ring, applies PTT/VAD
    /// gating, and encodes it with Opus (`CODEC_OPUS`, 48 kHz mono) into a [`VoiceFrame`].
    pub fn poll_tx_frame(&mut self, local_id: PlayerId) -> Option<VoiceFrame> {
        if !self.capture_ring.pop_exact(&mut self.tx_pcm_scratch) {
            return None;
        }
        let should_tx = if self.vad_enabled {
            self.tx_f32_scratch.clear();
            self.tx_f32_scratch.extend(
                self.tx_pcm_scratch
                    .iter()
                    .map(|&s| f32::from(s) * (1.0 / 32768.0)),
            );
            self.ptt_active || self.energy_vad.is_voice_active(&self.tx_f32_scratch)
        } else {
            self.vad.should_transmit(&self.tx_pcm_scratch)
        };
        if !should_tx {
            return None;
        }
        self.tx_codec
            .encode_into(&self.tx_pcm_scratch, &mut self.tx_encoded_scratch)
            .ok()?;
        if self.tx_encoded_scratch.is_empty()
            || self.tx_encoded_scratch.len() > MAX_VOICE_PAYLOAD_BYTES
        {
            return None;
        }
        let seq = self.tx_seq;
        self.tx_seq = self.tx_seq.wrapping_add(1).max(1);
        self.tx_frames = self.tx_frames.saturating_add(1);
        Some(VoiceFrame {
            speaker_id: local_id,
            seq,
            codec_id: CODEC_OPUS,
            sample_rate: OPUS_SAMPLE_RATE_HZ,
            channels: 1,
            range: self.range,
            radio_freq: self.radio_freq,
            data: self.tx_encoded_scratch.clone(),
        })
    }

    /// Pushes decrypted incoming [`VoiceFrame`]s into per-speaker 60 ms jitter buffers.
    ///
    /// Bounds active speaker decoders to [`MAX_CONCURRENT_SPEAKERS`] (`32`), evicting idle or
    /// least-recently-active speakers first to prevent Opus decoder memory exhaustion.
    pub fn ingest_rx_frames(&mut self, frames: impl IntoIterator<Item = VoiceFrame>, now: Instant) {
        for frame in frames {
            if frame.data.is_empty() || frame.data.len() > MAX_VOICE_PAYLOAD_BYTES {
                continue;
            }
            self.rx_frames = self.rx_frames.saturating_add(1);
            if !self.speakers.contains_key(&frame.speaker_id)
                && self.speakers.len() >= MAX_CONCURRENT_SPEAKERS
            {
                let mixer = &mut self.spatial_mixer;
                self.speakers.retain(|&pid, st| {
                    let keep = now.duration_since(st.last_heard) < SPEAKER_EVICT_AFTER;
                    if !keep {
                        mixer.remove_player(pid);
                    }
                    keep
                });
                if self.speakers.len() >= MAX_CONCURRENT_SPEAKERS
                    && let Some((&oldest_pid, _)) =
                        self.speakers.iter().min_by_key(|(_, st)| st.last_heard)
                {
                    self.speakers.remove(&oldest_pid);
                    self.spatial_mixer.remove_player(oldest_pid);
                }
            }
            let target = self.jitter_target_frames;
            let entry = self
                .speakers
                .entry(frame.speaker_id)
                .or_insert_with(|| RemoteSpeakerDecoder::new(now, target));
            let (codec_id, range, radio_freq) = (frame.codec_id, frame.range, frame.radio_freq);
            if entry.jitter.push(frame) {
                entry.last_heard = now;
                entry.last_codec_id = codec_id;
                entry.last_range = range;
                entry.last_radio_freq = radio_freq;
            }
        }
    }

    /// Decodes one 20 ms playout frame across all active speakers using the Voice v2 DSP
    /// pipeline (`SpatialVoiceMixer` + `AcousticOcclusionFilter` + `RadioDspProcessor`) with
    /// zero acoustic occlusion (`0.0`).
    pub fn step_rx_mix(
        &mut self,
        listener: ListenerPose,
        speaker_positions: &HashMap<PlayerId, [f32; 3]>,
        now: Instant,
    ) -> bool {
        self.step_rx_mix_v2(listener, speaker_positions, 0.0, now)
    }

    /// Decodes one 20 ms playout frame across all active speakers using full Voice v2 DSP:
    /// - 3D HRTF ITD/ILD spatialization via [`SpatialVoiceMixer`] using live camera `listener` pose
    /// - Smooth acoustic occlusion low-pass filtering (`0.0` open air .. `1.0` closed windows/interior)
    /// - Walkie-talkie 300–3400 Hz bandpass + static + squelch via [`RadioDspProcessor`] when
    ///   speaker and listener share a non-zero `radio_freq`
    /// - Per-player volume (`0.0..=2.0`) and mute overrides
    ///
    /// Returns `true` if at least one speaker contributed audio to the playback ring.
    pub fn step_rx_mix_v2(
        &mut self,
        listener: impl Into<CameraListenerPose>,
        speaker_positions: &HashMap<PlayerId, [f32; 3]>,
        local_occlusion: f32,
        now: Instant,
    ) -> bool {
        let listener_pose: CameraListenerPose = listener.into();
        self.speakers.retain(|&pid, st| {
            let keep = now.duration_since(st.last_heard) < SPEAKER_EVICT_AFTER;
            if !keep {
                self.spatial_mixer.remove_player(pid);
            }
            keep
        });
        if self.speakers.is_empty() {
            return false;
        }

        self.mix_accum_f32.fill(0.0);
        let mut mixed_any = false;
        let listener_radio = self.radio_freq;
        let occlusion = if local_occlusion.is_finite() {
            local_occlusion.clamp(0.0, 1.0)
        } else {
            0.0
        };

        for (&pid, st) in &mut self.speakers {
            let playout = st.jitter.pop_next_frame();
            let (range, radio_freq, mono_48k): (VoiceRange, u32, &[i16]) = match playout {
                JitterPlayout::Buffering => continue,
                JitterPlayout::Frame(ref frame) => {
                    let decoded_ok = match frame.codec_id {
                        CODEC_OPUS => st
                            .opus
                            .decode_into(&frame.data, &mut self.rx_decode_scratch)
                            .is_ok(),
                        CODEC_IMA_ADPCM => st
                            .adpcm
                            .decode_into(&frame.data, &mut self.rx_decode_scratch)
                            .is_ok(),
                        CODEC_PCM16 => st
                            .pcm16
                            .decode_into(&frame.data, &mut self.rx_decode_scratch)
                            .is_ok(),
                        _ => false,
                    };
                    if !decoded_ok {
                        continue;
                    }
                    let slice = if frame.codec_id == CODEC_OPUS
                        || self.rx_decode_scratch.len() == OPUS_FRAME_SAMPLES
                    {
                        self.rx_decode_scratch.as_slice()
                    } else {
                        resample_mono_i16(
                            &self.rx_decode_scratch,
                            // Both codecs are fixed 16 kHz; the wire `sample_rate` is untrusted.
                            u32::from(VOICE_SAMPLE_RATE_HZ),
                            u32::from(OPUS_SAMPLE_RATE_HZ),
                            &mut self.rx_resampled_scratch,
                        );
                        self.rx_resampled_scratch.resize(OPUS_FRAME_SAMPLES, 0);
                        self.rx_resampled_scratch.as_slice()
                    };
                    (frame.range, frame.radio_freq, slice)
                }
                JitterPlayout::PacketLossConcealment { missing_seq } => {
                    if st.last_codec_id == CODEC_OPUS {
                        let used_fec = if let Some(next_frame) = st.jitter.peek_front()
                            && next_frame.codec_id == CODEC_OPUS
                            && next_frame.seq == missing_seq.saturating_add(1)
                        {
                            st.opus
                                .decode_fec_into(&next_frame.data, &mut self.rx_decode_scratch)
                                .is_ok()
                        } else {
                            false
                        };
                        if used_fec {
                            self.fec_recovered_frames = self.fec_recovered_frames.saturating_add(1);
                        } else {
                            st.opus.decode_plc_into(&mut self.rx_decode_scratch);
                            self.plc_concealed_frames = self.plc_concealed_frames.saturating_add(1);
                        }
                        (
                            st.last_range,
                            st.last_radio_freq,
                            self.rx_decode_scratch.as_slice(),
                        )
                    } else {
                        st.adpcm.decode_plc_into(&mut self.rx_decode_scratch);
                        self.plc_concealed_frames = self.plc_concealed_frames.saturating_add(1);
                        resample_mono_i16(
                            &self.rx_decode_scratch,
                            u32::from(VOICE_SAMPLE_RATE_HZ),
                            u32::from(OPUS_SAMPLE_RATE_HZ),
                            &mut self.rx_resampled_scratch,
                        );
                        self.rx_resampled_scratch.resize(OPUS_FRAME_SAMPLES, 0);
                        (
                            st.last_range,
                            st.last_radio_freq,
                            self.rx_resampled_scratch.as_slice(),
                        )
                    }
                }
            };

            let player_gain = self.spatial_mixer.player_effective_gain(pid);
            if player_gain <= 0.0 {
                continue;
            }

            self.rx_mono_f32_scratch.clear();
            self.rx_mono_f32_scratch
                .extend(mono_48k.iter().map(|&s| f32::from(s) * (1.0 / 32768.0)));

            // Shared active radio channel -> process through RadioDspProcessor (300-3400 Hz bandpass + static/squelch).
            if listener_radio != 0 && radio_freq == listener_radio {
                self.radio_dsp.process_block(&mut self.rx_mono_f32_scratch);
                let radio_gain = 0.85 * player_gain;
                for (&s, dst) in self
                    .rx_mono_f32_scratch
                    .iter()
                    .zip(self.mix_accum_f32.chunks_exact_mut(2))
                {
                    dst[0] += s * radio_gain;
                    dst[1] += s * radio_gain;
                }
                mixed_any = true;
            } else {
                let spk_pos = speaker_positions
                    .get(&pid)
                    .copied()
                    .unwrap_or(listener_pose.pos);
                let params = self.spatial_mixer.mix_speaker_f32(
                    pid,
                    listener_pose,
                    spk_pos,
                    range,
                    occlusion,
                    &self.rx_mono_f32_scratch,
                    &mut self.mix_accum_f32,
                );
                if params.left_gain > 0.0 || params.right_gain > 0.0 {
                    mixed_any = true;
                }
            }
        }

        if !mixed_any {
            return false;
        }
        SpatialVoiceMixer::finalize_stereo_bus_f32(&mut self.mix_accum_f32);
        self.mix_out_i16.clear();
        self.mix_out_i16.extend(
            self.mix_accum_f32
                .iter()
                .map(|&s| (s * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16),
        );
        self.playback_ring.push_slice(&self.mix_out_i16);
        true
    }

    /// Returns live engine status and ring/codec telemetry counters.
    pub fn status(&self) -> LiveAudioStatus {
        LiveAudioStatus {
            capture_live: self.backend.is_capture_live(),
            playback_live: self.backend.is_playback_live(),
            headless: self.backend.is_headless(),
            ptt_active: self.ptt_active,
            range: self.range,
            radio_freq: self.radio_freq,
            active_speakers: self.speakers.len(),
            capture_overruns: self.capture_ring.overruns(),
            playback_underruns: self.playback_ring.underruns(),
            tx_frames: self.tx_frames,
            rx_frames: self.rx_frames,
            fec_recovered_frames: self.fec_recovered_frames,
            plc_concealed_frames: self.plc_concealed_frames,
        }
    }

    /// Resets transient speaker buffers and clears rings cleanly on disconnect.
    pub fn reset(&mut self) {
        for &pid in self.speakers.keys() {
            self.spatial_mixer.remove_player(pid);
        }
        self.speakers.clear();
        // Main thread is the consumer of `capture_ring` and producer of `playback_ring`:
        // signal `playback_ring.request_clear()` so the WASAPI render consumer drains safely.
        self.capture_ring.clear();
        self.playback_ring.request_clear();
        self.tx_codec.reset();
        self.radio_dsp.reset();
        self.energy_vad.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_map_bounded_to_max_concurrent_speakers() {
        let mut engine = LiveAudioEngine::headless();
        let base = Instant::now();
        for i in 1u16..=120u16 {
            let frame = VoiceFrame {
                speaker_id: PlayerId(i),
                seq: 1,
                codec_id: CODEC_OPUS,
                sample_rate: OPUS_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: vec![0xFC, 0x00, 0x01],
            };
            engine.ingest_rx_frames(
                std::iter::once(frame),
                base + Duration::from_millis(u64::from(i)),
            );
        }
        assert_eq!(engine.status().active_speakers, MAX_CONCURRENT_SPEAKERS);
    }

    #[test]
    fn evicted_speakers_release_mixer_state() {
        let mut engine = LiveAudioEngine::headless();
        let base = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.0; 3], 0.0);
        let positions = HashMap::new();
        for i in 1u16..=120u16 {
            let now = base + Duration::from_millis(u64::from(i));
            let frames = (1u32..=3).map(|seq| VoiceFrame {
                speaker_id: PlayerId(i),
                seq,
                codec_id: CODEC_PCM16,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: vec![1; 640],
            });
            engine.ingest_rx_frames(frames, now);
            engine.step_rx_mix(listener, &positions, now);
        }
        assert!(engine.spatial_mixer.tracked_speakers() > 0);
        assert!(engine.spatial_mixer.tracked_speakers() <= MAX_CONCURRENT_SPEAKERS);
        engine.reset();
        assert_eq!(engine.spatial_mixer.tracked_speakers(), 0);
    }

    #[test]
    fn narrowband_codecs_ignore_claimed_sample_rate() {
        let run = |claimed: u16| {
            let mut engine = LiveAudioEngine::headless();
            let now = Instant::now();
            let data: Vec<u8> = (0..320i16).flat_map(|i| (i * 50).to_le_bytes()).collect();
            let frames = (1u32..=3).map(|seq| VoiceFrame {
                speaker_id: PlayerId(1),
                seq,
                codec_id: CODEC_PCM16,
                sample_rate: claimed,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: data.clone(),
            });
            engine.ingest_rx_frames(frames, now);
            let pose = ListenerPose::from_pos_heading([0.0; 3], 0.0);
            assert!(engine.step_rx_mix(pose, &HashMap::new(), now));
            let mut out = vec![0i16; OPUS_FRAME_SAMPLES * 2];
            engine.pop_playback_pcm(&mut out);
            assert!(out.iter().any(|&s| s != 0));
            out
        };
        assert_eq!(run(VOICE_SAMPLE_RATE_HZ), run(48_000));
        assert_eq!(run(VOICE_SAMPLE_RATE_HZ), run(u16::MAX));
    }
}

//! [`VoiceCodec`] trait, pure-Rust 4:1 [`ImaAdpcmCodec`], [`Pcm16Codec`], and [`VadGate`].

use crate::VoiceError;

/// Canonical voice capture sample rate (16 kHz wideband voice).
pub const VOICE_SAMPLE_RATE_HZ: u16 = 16_000;

/// Frame duration in milliseconds (20 ms, matching Opus & VoIP standard).
pub const VOICE_FRAME_MS: u32 = 20;

/// Samples per mono 20 ms frame at 16 kHz (`320` samples).
pub const VOICE_FRAME_SAMPLES: usize = 320;

/// Wire codec identifiers stored in `VoiceFrame::codec_id`.
pub const CODEC_OPUS: u8 = 0;
pub const CODEC_IMA_ADPCM: u8 = 1;
pub const CODEC_PCM16: u8 = 2;

/// Pluggable voice frame codec interface (supports IMA-ADPCM, PCM16, and future libopus).
pub trait VoiceCodec: Send {
    fn codec_id(&self) -> u8;
    fn sample_rate(&self) -> u16;
    fn frame_samples(&self) -> usize;
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, VoiceError>;
    fn decode(&mut self, data: &[u8]) -> Result<Vec<i16>, VoiceError>;
    fn decode_plc(&mut self) -> Vec<i16>;

    /// Zero-allocation encode into caller-owned reusable buffer `out`.
    fn encode_into(&mut self, pcm: &[i16], out: &mut Vec<u8>) -> Result<(), VoiceError> {
        let encoded = self.encode(pcm)?;
        out.clear();
        out.extend_from_slice(&encoded);
        Ok(())
    }

    /// Zero-allocation decode into caller-owned reusable buffer `out`.
    fn decode_into(&mut self, data: &[u8], out: &mut Vec<i16>) -> Result<(), VoiceError> {
        let decoded = self.decode(data)?;
        out.clear();
        out.extend_from_slice(&decoded);
        Ok(())
    }

    /// Zero-allocation PLC decode into caller-owned reusable buffer `out`.
    fn decode_plc_into(&mut self, out: &mut Vec<i16>) {
        let plc = self.decode_plc();
        out.clear();
        out.extend_from_slice(&plc);
    }
}

const IMA_INDEX_TABLE: [i32; 16] = [
    -1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8,
];

const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

#[inline(always)]
fn encode_ima_nibble(sample: i16, predictor: &mut i32, index: &mut i32) -> u8 {
    let step = IMA_STEP_TABLE[*index as usize];
    let mut diff = i32::from(sample) - *predictor;
    let mut nibble: u8 = 0;
    if diff < 0 {
        nibble = 8;
        diff = -diff;
    }
    let mut vpdiff = step >> 3;
    if diff >= step {
        nibble |= 4;
        diff -= step;
        vpdiff += step;
    }
    if diff >= (step >> 1) {
        nibble |= 2;
        diff -= step >> 1;
        vpdiff += step >> 1;
    }
    if diff >= (step >> 2) {
        nibble |= 1;
        vpdiff += step >> 2;
    }
    if (nibble & 8) != 0 {
        *predictor = (*predictor - vpdiff).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
    } else {
        *predictor = (*predictor + vpdiff).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
    }
    *index = (*index + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);
    nibble & 0x0f
}

#[inline(always)]
fn decode_ima_nibble(nibble: u8, predictor: &mut i32, index: &mut i32) -> i16 {
    let step = IMA_STEP_TABLE[*index as usize];
    let mut vpdiff = step >> 3;
    if (nibble & 4) != 0 {
        vpdiff += step;
    }
    if (nibble & 2) != 0 {
        vpdiff += step >> 1;
    }
    if (nibble & 1) != 0 {
        vpdiff += step >> 2;
    }
    if (nibble & 8) != 0 {
        *predictor = (*predictor - vpdiff).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
    } else {
        *predictor = (*predictor + vpdiff).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
    }
    *index = (*index + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);
    *predictor as i16
}

/// Self-contained per-frame pure-Rust 4:1 IMA-ADPCM voice codec (each 20 ms / 320-sample
/// frame encodes independently into 164 bytes with embedded predictor state so UDP packet loss
/// NEVER desynchronizes subsequent frames!).
#[derive(Clone, Debug)]
pub struct ImaAdpcmCodec {
    sample_rate: u16,
    frame_samples: usize,
    last_decoded: Vec<i16>,
    plc_streak: u32,
}

impl Default for ImaAdpcmCodec {
    fn default() -> Self {
        Self::new(VOICE_SAMPLE_RATE_HZ, VOICE_FRAME_SAMPLES)
    }
}

impl ImaAdpcmCodec {
    pub fn new(sample_rate: u16, frame_samples: usize) -> Self {
        Self {
            sample_rate,
            frame_samples,
            last_decoded: vec![0; frame_samples],
            plc_streak: 0,
        }
    }
}

impl VoiceCodec for ImaAdpcmCodec {
    fn codec_id(&self) -> u8 {
        CODEC_IMA_ADPCM
    }

    fn sample_rate(&self) -> u16 {
        self.sample_rate
    }

    fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, VoiceError> {
        let cap = if pcm.is_empty() {
            0
        } else {
            4 + (pcm.len() - 1).div_ceil(2)
        };
        let mut out = Vec::with_capacity(cap);
        self.encode_into(pcm, &mut out)?;
        Ok(out)
    }

    fn encode_into(&mut self, pcm: &[i16], out: &mut Vec<u8>) -> Result<(), VoiceError> {
        if pcm.len() != self.frame_samples {
            return Err(VoiceError::InvalidFrameLength {
                expected: self.frame_samples,
                got: pcm.len(),
            });
        }
        out.clear();
        if pcm.is_empty() {
            return Ok(());
        }

        // Frame header: initial sample (i16 LE) + initial step index (u8) + reserved (u8) = 4 B.
        let mut predictor = i32::from(pcm[0]);
        let mut index: i32 = 0;
        let rem = pcm.len() - 1;
        out.reserve(4 + rem.div_ceil(2));
        let [s0, s1] = pcm[0].to_le_bytes();
        out.extend_from_slice(&[s0, s1, 0, 0]);

        let rest = &pcm[1..];
        let mut chunks = rest.chunks_exact(2);
        for pair in &mut chunks {
            let lo = encode_ima_nibble(pair[0], &mut predictor, &mut index);
            let hi = encode_ima_nibble(pair[1], &mut predictor, &mut index);
            out.push(lo | (hi << 4));
        }
        if let Some(&last) = chunks.remainder().first() {
            let lo = encode_ima_nibble(last, &mut predictor, &mut index);
            out.push(lo);
        }
        Ok(())
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<i16>, VoiceError> {
        let mut out = Vec::with_capacity(self.frame_samples);
        self.decode_into(data, &mut out)?;
        Ok(out)
    }

    fn decode_into(&mut self, data: &[u8], out: &mut Vec<i16>) -> Result<(), VoiceError> {
        let expected_bytes = 4 + self.frame_samples.saturating_sub(1).div_ceil(2);
        if data.len() != expected_bytes {
            return Err(VoiceError::InvalidPacket(format!(
                "expected {expected_bytes} ADPCM bytes, got {}",
                data.len()
            )));
        }
        out.clear();
        if self.frame_samples == 0 {
            self.last_decoded.clear();
            self.plc_streak = 0;
            return Ok(());
        }

        let mut predictor = i32::from(i16::from_le_bytes([data[0], data[1]]));
        let mut index = i32::from(data[2]).clamp(0, 88);

        out.reserve(self.frame_samples);
        out.push(predictor as i16);

        let rem = self.frame_samples - 1;
        let full_pairs = rem / 2;
        for &byte in &data[4..4 + full_pairs] {
            let s0 = decode_ima_nibble(byte & 0x0f, &mut predictor, &mut index);
            let s1 = decode_ima_nibble(byte >> 4, &mut predictor, &mut index);
            out.push(s0);
            out.push(s1);
        }
        if (rem & 1) != 0 {
            let byte = data[4 + full_pairs];
            let s0 = decode_ima_nibble(byte & 0x0f, &mut predictor, &mut index);
            out.push(s0);
        }

        // Reuse `last_decoded` backing buffer in place (0 heap allocs per frame).
        self.last_decoded.clear();
        self.last_decoded.extend_from_slice(out);
        self.plc_streak = 0;
        Ok(())
    }

    fn decode_plc(&mut self) -> Vec<i16> {
        let mut out = Vec::with_capacity(self.frame_samples);
        self.decode_plc_into(&mut out);
        out
    }

    fn decode_plc_into(&mut self, out: &mut Vec<i16>) {
        self.plc_streak = self.plc_streak.saturating_add(1);
        out.clear();
        // Smoothly attenuate previous frame over 3 consecutive lost packets -> zero click/pop!
        let atten = match self.plc_streak {
            1 => 0.65f32,
            2 => 0.30f32,
            3 => 0.10f32,
            _ => 0.0f32,
        };
        if atten <= 0.0 {
            out.resize(self.frame_samples, 0);
            return;
        }
        out.reserve(self.last_decoded.len());
        out.extend(
            self.last_decoded
                .iter()
                .map(|&s| (f32::from(s) * atten).round() as i16),
        );
    }
}

/// Uncompressed 16-bit PCM fallback codec (ideal for diagnostics & zero-loss tests).
#[derive(Clone, Debug)]
pub struct Pcm16Codec {
    sample_rate: u16,
    frame_samples: usize,
}

impl Default for Pcm16Codec {
    fn default() -> Self {
        Self {
            sample_rate: VOICE_SAMPLE_RATE_HZ,
            frame_samples: VOICE_FRAME_SAMPLES,
        }
    }
}

impl VoiceCodec for Pcm16Codec {
    fn codec_id(&self) -> u8 {
        CODEC_PCM16
    }

    fn sample_rate(&self) -> u16 {
        self.sample_rate
    }

    fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, VoiceError> {
        let mut out = Vec::with_capacity(pcm.len() * 2);
        self.encode_into(pcm, &mut out)?;
        Ok(out)
    }

    fn encode_into(&mut self, pcm: &[i16], out: &mut Vec<u8>) -> Result<(), VoiceError> {
        if pcm.len() != self.frame_samples {
            return Err(VoiceError::InvalidFrameLength {
                expected: self.frame_samples,
                got: pcm.len(),
            });
        }
        out.clear();
        out.reserve(pcm.len() * 2);
        for &s in pcm {
            out.extend_from_slice(&s.to_le_bytes());
        }
        Ok(())
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<i16>, VoiceError> {
        let mut out = Vec::with_capacity(self.frame_samples);
        self.decode_into(data, &mut out)?;
        Ok(out)
    }

    fn decode_into(&mut self, data: &[u8], out: &mut Vec<i16>) -> Result<(), VoiceError> {
        let expected = self.frame_samples * 2;
        if data.len() != expected {
            return Err(VoiceError::InvalidPacket(format!(
                "expected {expected} PCM16 bytes, got {}",
                data.len()
            )));
        }
        out.clear();
        out.reserve(self.frame_samples);
        out.extend(
            data.chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]])),
        );
        Ok(())
    }

    fn decode_plc(&mut self) -> Vec<i16> {
        vec![0; self.frame_samples]
    }

    fn decode_plc_into(&mut self, out: &mut Vec<i16>) {
        out.clear();
        out.resize(self.frame_samples, 0);
    }
}

/// Computes frame RMS loudness in dBFS (`-96.0` for silence, `0.0` for full scale).
pub fn compute_rms_db(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return -96.0;
    }
    let sum_sq: f64 = pcm
        .iter()
        .map(|&s| {
            let n = f64::from(s);
            n * n
        })
        .sum();
    let rms = (sum_sq / (pcm.len() as f64)).sqrt() / f64::from(i16::MAX);
    if rms <= 1e-5 {
        -96.0
    } else {
        (20.0 * rms.log10()).clamp(-96.0, 0.0) as f32
    }
}

/// Simple Voice Activity Detection (VAD) gate with hangover frames & Push-to-Talk override.
#[derive(Clone, Debug)]
pub struct VadGate {
    threshold_db: f32,
    hangover_frames: u32,
    remaining_hangover: u32,
    push_to_talk: bool,
}

impl Default for VadGate {
    fn default() -> Self {
        Self::new(-42.0, 8)
    }
}

impl VadGate {
    pub fn new(threshold_db: f32, hangover_frames: u32) -> Self {
        Self {
            threshold_db,
            hangover_frames,
            remaining_hangover: 0,
            push_to_talk: false,
        }
    }

    pub fn set_push_to_talk(&mut self, active: bool) {
        self.push_to_talk = active;
    }

    /// Returns `true` if `pcm` should be transmitted (PTT active OR loudness >= threshold / hangover).
    pub fn should_transmit(&mut self, pcm: &[i16]) -> bool {
        if self.push_to_talk {
            return true;
        }
        if compute_rms_db(pcm) >= self.threshold_db {
            self.remaining_hangover = self.hangover_frames;
            true
        } else if self.remaining_hangover > 0 {
            self.remaining_hangover -= 1;
            true
        } else {
            false
        }
    }
}

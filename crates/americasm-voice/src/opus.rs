//! Real RFC 6716 Opus voice codec (`48 kHz` mono, `20 ms` = 960-sample frames) with
//! built-in in-band Forward Error Correction (FEC) and Packet Loss Concealment (PLC).
//!
//! Powered by pure-Rust `opus-pure` (SILK + CELT) so it builds cleanly on
//! `x86_64-pc-windows-msvc` with zero native C/CMake dependencies and zero unsafe code.

use opus_pure::{Application, OpusDecoder, OpusEncoder};

use crate::VoiceError;
use crate::codec::{
    CODEC_IMA_ADPCM, CODEC_OPUS, CODEC_PCM16, ImaAdpcmCodec, Pcm16Codec, VoiceCodec,
};

/// Canonical Opus voice sample rate (48 kHz fullband VoIP standard).
pub const OPUS_SAMPLE_RATE_HZ: u16 = 48_000;

/// Opus frame duration in milliseconds (20 ms).
pub const OPUS_FRAME_MS: u32 = 20;

/// Mono PCM16 samples per 20 ms Opus frame at 48 kHz (`960` samples).
pub const OPUS_FRAME_SAMPLES: usize = 960;

/// Default VoIP target bitrate (32 kbps -> ~80 bytes per 20 ms frame).
pub const OPUS_DEFAULT_BITRATE_BPS: i32 = 32_000;

/// Default expected packet loss percentage enabling SILK in-band FEC redundancy.
pub const OPUS_DEFAULT_EXPECTED_LOSS_PERC: i32 = 10;

/// Default encoder complexity (`0..=10`; 6 gives low CPU cost with crisp speech quality).
pub const OPUS_DEFAULT_COMPLEXITY: i32 = 6;

/// RFC 6716 maximum single Opus frame packet size in bytes.
pub const OPUS_MAX_PACKET_BYTES: usize = 1276;

/// Pure-Rust 48 kHz mono 20 ms Opus VoIP codec with in-band FEC and PLC.
pub struct OpusVoiceCodec {
    encoder: OpusEncoder,
    decoder: OpusDecoder,
    packet_scratch: [u8; OPUS_MAX_PACKET_BYTES],
}

impl std::fmt::Debug for OpusVoiceCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusVoiceCodec")
            .field("sample_rate", &OPUS_SAMPLE_RATE_HZ)
            .field("frame_samples", &OPUS_FRAME_SAMPLES)
            .field("bitrate_bps", &self.encoder.bitrate_bps)
            .field("use_inband_fec", &self.encoder.use_inband_fec)
            .field("packet_loss_perc", &self.encoder.packet_loss_perc)
            .finish()
    }
}

impl Default for OpusVoiceCodec {
    fn default() -> Self {
        Self::new_voip()
    }
}

impl OpusVoiceCodec {
    /// Creates a new `48 kHz` mono VoIP Opus codec configured with in-band FEC and PLC support.
    pub fn new_voip() -> Self {
        Self::with_config(
            OPUS_DEFAULT_BITRATE_BPS,
            true,
            OPUS_DEFAULT_EXPECTED_LOSS_PERC,
            OPUS_DEFAULT_COMPLEXITY,
        )
    }

    /// Creates a `48 kHz` mono VoIP Opus codec with explicit bitrate, FEC, loss estimate, and complexity.
    pub fn with_config(
        bitrate_bps: i32,
        use_inband_fec: bool,
        packet_loss_perc: i32,
        complexity: i32,
    ) -> Self {
        let mut encoder = OpusEncoder::new(i32::from(OPUS_SAMPLE_RATE_HZ), 1, Application::Voip)
            .expect("48 kHz mono VoIP OpusEncoder parameters are always valid");
        encoder.bitrate_bps = bitrate_bps.clamp(6_000, 128_000);
        encoder.use_inband_fec = use_inband_fec;
        encoder.packet_loss_perc = packet_loss_perc.clamp(0, 100);
        encoder.complexity = complexity.clamp(0, 10);
        encoder.lsb_depth = 16;

        let decoder = OpusDecoder::new(i32::from(OPUS_SAMPLE_RATE_HZ), 1)
            .expect("48 kHz mono OpusDecoder parameters are always valid");

        Self {
            encoder,
            decoder,
            packet_scratch: [0u8; OPUS_MAX_PACKET_BYTES],
        }
    }

    /// Adjusts the target VoIP bitrate in bits per second (`6_000..=128_000`).
    pub fn set_bitrate(&mut self, bitrate_bps: i32) {
        self.encoder.bitrate_bps = bitrate_bps.clamp(6_000, 128_000);
    }

    /// Configures in-band FEC and expected packet loss percentage (`0..=100`).
    pub fn set_inband_fec(&mut self, enabled: bool, expected_loss_perc: i32) {
        self.encoder.use_inband_fec = enabled;
        self.encoder.packet_loss_perc = expected_loss_perc.clamp(0, 100);
    }

    /// Resets encoder and decoder internal state cleanly (e.g. on speaker reconnect).
    pub fn reset(&mut self) {
        let _ = self.encoder.reset_state();
        let _ = self.decoder.reset_state();
    }

    /// Recovers a lost frame from the following packet's in-band FEC payload (falls back to Opus PLC
    /// automatically when `next_packet` carries no redundant FEC copy).
    pub fn decode_fec(&mut self, next_packet: &[u8]) -> Result<Vec<i16>, VoiceError> {
        let mut out = Vec::with_capacity(OPUS_FRAME_SAMPLES);
        self.decode_fec_into(next_packet, &mut out)?;
        Ok(out)
    }

    /// Zero-allocation in-band FEC decode into caller-owned buffer `out`.
    pub fn decode_fec_into(
        &mut self,
        next_packet: &[u8],
        out: &mut Vec<i16>,
    ) -> Result<(), VoiceError> {
        if next_packet.is_empty() || next_packet.len() > OPUS_MAX_PACKET_BYTES {
            self.decode_plc_into(out);
            return Ok(());
        }
        out.resize(OPUS_FRAME_SAMPLES, 0);
        let decoded = self
            .decoder
            .decode_fec_s16(next_packet, OPUS_FRAME_SAMPLES, out)
            .map_err(|e| VoiceError::InvalidPacket(format!("opus fec decode failed: {e}")))?;
        out.truncate(decoded);
        if out.len() < OPUS_FRAME_SAMPLES {
            out.resize(OPUS_FRAME_SAMPLES, 0);
        }
        Ok(())
    }
}

impl VoiceCodec for OpusVoiceCodec {
    fn codec_id(&self) -> u8 {
        CODEC_OPUS
    }

    fn sample_rate(&self) -> u16 {
        OPUS_SAMPLE_RATE_HZ
    }

    fn frame_samples(&self) -> usize {
        OPUS_FRAME_SAMPLES
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, VoiceError> {
        let mut out = Vec::with_capacity(128);
        self.encode_into(pcm, &mut out)?;
        Ok(out)
    }

    fn encode_into(&mut self, pcm: &[i16], out: &mut Vec<u8>) -> Result<(), VoiceError> {
        if pcm.len() != OPUS_FRAME_SAMPLES {
            return Err(VoiceError::InvalidFrameLength {
                expected: OPUS_FRAME_SAMPLES,
                got: pcm.len(),
            });
        }
        let n = self
            .encoder
            .encode_s16(pcm, OPUS_FRAME_SAMPLES, &mut self.packet_scratch)
            .map_err(|e| VoiceError::InvalidPacket(format!("opus encode failed: {e}")))?;
        out.clear();
        out.extend_from_slice(&self.packet_scratch[..n]);
        Ok(())
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<i16>, VoiceError> {
        let mut out = Vec::with_capacity(OPUS_FRAME_SAMPLES);
        self.decode_into(data, &mut out)?;
        Ok(out)
    }

    fn decode_into(&mut self, data: &[u8], out: &mut Vec<i16>) -> Result<(), VoiceError> {
        if data.is_empty() || data.len() > OPUS_MAX_PACKET_BYTES {
            return Err(VoiceError::InvalidPacket(format!(
                "invalid opus packet size {}",
                data.len()
            )));
        }
        out.resize(OPUS_FRAME_SAMPLES, 0);
        let decoded = self
            .decoder
            .decode_s16(data, OPUS_FRAME_SAMPLES, out)
            .map_err(|e| VoiceError::InvalidPacket(format!("opus decode failed: {e}")))?;
        out.truncate(decoded);
        if out.len() < OPUS_FRAME_SAMPLES {
            out.resize(OPUS_FRAME_SAMPLES, 0);
        }
        Ok(())
    }

    fn decode_plc(&mut self) -> Vec<i16> {
        let mut out = Vec::with_capacity(OPUS_FRAME_SAMPLES);
        self.decode_plc_into(&mut out);
        out
    }

    fn decode_plc_into(&mut self, out: &mut Vec<i16>) {
        out.resize(OPUS_FRAME_SAMPLES, 0);
        match self.decoder.decode_s16(&[], OPUS_FRAME_SAMPLES, out) {
            Ok(n) => {
                out.truncate(n);
                if out.len() < OPUS_FRAME_SAMPLES {
                    out.resize(OPUS_FRAME_SAMPLES, 0);
                }
            }
            Err(_) => {
                out.fill(0);
            }
        }
    }
}

/// Default production voice codec (`48 kHz` mono 20 ms Opus VoIP with FEC/PLC).
pub type DefaultVoiceCodec = OpusVoiceCodec;

/// Instantiates the matching [`VoiceCodec`] for a wire `VoiceFrame::codec_id`.
pub fn create_codec_for_id(codec_id: u8) -> Result<Box<dyn VoiceCodec>, VoiceError> {
    match codec_id {
        CODEC_OPUS => Ok(Box::new(OpusVoiceCodec::new_voip())),
        CODEC_IMA_ADPCM => Ok(Box::new(ImaAdpcmCodec::default())),
        CODEC_PCM16 => Ok(Box::new(Pcm16Codec::default())),
        other => Err(VoiceError::UnsupportedCodec(other)),
    }
}

//! Encrypted LMP2 proximity & radio voice relay router with per-player byte-rate limiting
//! and server-authoritative mute enforcement.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use americasm_proto::{MAX_VOICE_PAYLOAD_BYTES, PlayerId, VoiceFrame};

use crate::security::TokenBucket;

/// Default sustained voice bandwidth cap per speaker (16 KB/s ≈ 128 kbps — generous for
/// 24–64 kbps Opus/ADPCM, blocks voice amplification/bandwidth floods cold).
pub const DEFAULT_MAX_VOICE_BYTES_PER_SEC: f64 = 16_000.0;

/// Default burst allowance in bytes (~1.5 s burst headroom).
pub const DEFAULT_VOICE_BURST_BYTES: f64 = 24_000.0;

/// Reason an incoming voice frame was dropped by [`VoiceRouter`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VoiceDropReason {
    Muted,
    PayloadTooLarge,
    RateLimited,
    PositionUnknown,
}

/// Routes encrypted [`VoiceFrame`]s strictly to listeners within 3D proximity (`Whisper` 3 m /
/// `Normal` 12 m / `Shout` 30 m) or tuned to the matching `radio_freq`, enforcing per-player
/// mute and byte-rate limits.
pub struct VoiceRouter {
    muted: HashSet<PlayerId>,
    radio_freqs: HashMap<PlayerId, u32>,
    rate_buckets: HashMap<PlayerId, TokenBucket>,
    max_bytes_per_sec: f64,
    burst_bytes: f64,
}

impl Default for VoiceRouter {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_VOICE_BYTES_PER_SEC, DEFAULT_VOICE_BURST_BYTES)
    }
}

impl VoiceRouter {
    pub fn new(max_bytes_per_sec: f64, burst_bytes: f64) -> Self {
        Self {
            muted: HashSet::new(),
            radio_freqs: HashMap::new(),
            rate_buckets: HashMap::new(),
            max_bytes_per_sec,
            burst_bytes,
        }
    }

    pub fn clear(&mut self) {
        self.muted.clear();
        self.radio_freqs.clear();
        self.rate_buckets.clear();
    }

    pub fn remove_player(&mut self, id: PlayerId) {
        self.muted.remove(&id);
        self.radio_freqs.remove(&id);
        self.rate_buckets.remove(&id);
    }

    pub fn set_muted(&mut self, id: PlayerId, muted: bool) {
        if muted {
            self.muted.insert(id);
        } else {
            self.muted.remove(&id);
        }
    }

    pub fn is_muted(&self, id: PlayerId) -> bool {
        self.muted.contains(&id)
    }

    /// Tunes a player to a radio frequency (`0` = radio off).
    pub fn set_radio_freq(&mut self, id: PlayerId, freq: u32) {
        if freq == 0 {
            self.radio_freqs.remove(&id);
        } else {
            self.radio_freqs.insert(id, freq);
        }
    }

    pub fn radio_freq(&self, id: PlayerId) -> u32 {
        self.radio_freqs.get(&id).copied().unwrap_or(0)
    }

    /// Bucket-aware voice recipient routing: proximity voice (`radio_freq == 0`) strictly delivers
    /// only to listeners in `speaker_bucket`, while tuned radio channels (`radio_freq > 0`) deliver
    /// to peers tuned to the same frequency across buckets.
    #[allow(clippy::too_many_arguments)]
    pub fn route_recipients_in_bucket_into(
        &mut self,
        speaker_id: PlayerId,
        speaker_pos: Option<[f32; 3]>,
        speaker_bucket: u32,
        frame: &VoiceFrame,
        listeners: &[(PlayerId, Option<[f32; 3]>, u32)],
        now: Instant,
        out: &mut Vec<PlayerId>,
    ) -> Result<(), VoiceDropReason> {
        out.clear();
        if self.muted.contains(&speaker_id) {
            return Err(VoiceDropReason::Muted);
        }
        if frame.data.len() > MAX_VOICE_PAYLOAD_BYTES {
            return Err(VoiceDropReason::PayloadTooLarge);
        }
        let cost = (frame.data.len() as f64).max(32.0);
        let bucket = self
            .rate_buckets
            .entry(speaker_id)
            .or_insert_with(|| TokenBucket::new(self.burst_bytes, self.max_bytes_per_sec, now));
        if !bucket.allow(cost, now) {
            return Err(VoiceDropReason::RateLimited);
        }

        // Radio channel routing (`radio_freq > 0`): requires speaker to be tuned to that freq
        // and delivers ONLY to peers tuned to the same radio_freq (cross-bucket radio works!).
        if frame.radio_freq > 0 {
            let speaker_freq = self.radio_freq(speaker_id);
            if speaker_freq != frame.radio_freq {
                return Ok(());
            }
            for &(lid, _, _) in listeners {
                if lid != speaker_id && self.radio_freq(lid) == frame.radio_freq {
                    out.push(lid);
                }
            }
            return Ok(());
        }

        // 3D proximity routing (`radio_freq == 0`): requires same routing bucket & known positions!
        let Some(spos) = speaker_pos else {
            return Err(VoiceDropReason::PositionUnknown);
        };
        let max_dist = frame.range.max_distance_m();
        let max_dist_sq = max_dist * max_dist;
        for &(lid, lpos_opt, l_bucket) in listeners {
            if lid == speaker_id || l_bucket != speaker_bucket {
                continue;
            }
            let Some(lpos) = lpos_opt else {
                continue;
            };
            let dx = lpos[0] - spos[0];
            let dy = lpos[1] - spos[1];
            let dz = lpos[2] - spos[2];
            let dist_sq = dx * dx + dy * dy + dz * dz;
            if dist_sq <= max_dist_sq {
                out.push(lid);
            }
        }
        Ok(())
    }

    /// Computes authorized recipient `PlayerId`s for `frame` into `out` (clearing `out` first)
    /// assuming all players are in default routing bucket `0`.
    pub fn route_recipients_into(
        &mut self,
        speaker_id: PlayerId,
        speaker_pos: Option<[f32; 3]>,
        frame: &VoiceFrame,
        listeners: &[(PlayerId, Option<[f32; 3]>)],
        now: Instant,
        out: &mut Vec<PlayerId>,
    ) -> Result<(), VoiceDropReason> {
        let with_buckets: Vec<(PlayerId, Option<[f32; 3]>, u32)> = listeners
            .iter()
            .map(|&(id, pos)| (id, pos, 0))
            .collect();
        self.route_recipients_in_bucket_into(
            speaker_id,
            speaker_pos,
            0,
            frame,
            &with_buckets,
            now,
            out,
        )
    }

    /// Computes authorized recipient `PlayerId`s for `frame` after enforcing mute, payload size,
    /// and per-player byte-rate limits.
    pub fn route_recipients(
        &mut self,
        speaker_id: PlayerId,
        speaker_pos: Option<[f32; 3]>,
        frame: &VoiceFrame,
        listeners: &[(PlayerId, Option<[f32; 3]>)],
        now: Instant,
    ) -> Result<Vec<PlayerId>, VoiceDropReason> {
        let mut out = Vec::new();
        self.route_recipients_into(speaker_id, speaker_pos, frame, listeners, now, &mut out)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::VoiceRange;

    #[test]
    fn enforces_proximity_radio_mute_and_byte_rate_limit() {
        let mut router = VoiceRouter::new(1000.0, 500.0);
        let now = Instant::now();
        let listeners = [
            (PlayerId(1), Some([0.0, 0.0, 0.0])),
            (PlayerId(2), Some([2.5, 0.0, 0.0])),  // within Whisper (3m)
            (PlayerId(3), Some([10.0, 0.0, 0.0])), // within Normal (12m), outside Whisper
            (PlayerId(4), Some([50.0, 0.0, 0.0])), // outside Shout (30m)
        ];

        // Whisper reaches only Player 2.
        let whisper = VoiceFrame {
            speaker_id: PlayerId(1),
            seq: 1,
            codec_id: 1,
            sample_rate: 16_000,
            channels: 1,
            range: VoiceRange::Whisper,
            radio_freq: 0,
            data: vec![1; 100],
        };
        assert_eq!(
            router.route_recipients(PlayerId(1), Some([0.0; 3]), &whisper, &listeners, now),
            Ok(vec![PlayerId(2)])
        );

        // Normal reaches Players 2 & 3.
        let normal = VoiceFrame {
            range: VoiceRange::Normal,
            ..whisper.clone()
        };
        assert_eq!(
            router.route_recipients(PlayerId(1), Some([0.0; 3]), &normal, &listeners, now),
            Ok(vec![PlayerId(2), PlayerId(3)])
        );

        // Radio channel reaches far Player 4 when tuned to same freq!
        router.set_radio_freq(PlayerId(1), 911);
        router.set_radio_freq(PlayerId(4), 911);
        let radio = VoiceFrame {
            radio_freq: 911,
            ..whisper.clone()
        };
        assert_eq!(
            router.route_recipients(PlayerId(1), Some([0.0; 3]), &radio, &listeners, now),
            Ok(vec![PlayerId(4)])
        );

        // Mute blocks speaker immediately!
        router.set_muted(PlayerId(1), true);
        assert_eq!(
            router.route_recipients(PlayerId(1), Some([0.0; 3]), &radio, &listeners, now),
            Err(VoiceDropReason::Muted)
        );
        router.set_muted(PlayerId(1), false);

        // Exceeding 500 B burst triggers RateLimited!
        let big = VoiceFrame {
            data: vec![1; 400],
            ..whisper
        };
        assert_eq!(
            router.route_recipients(PlayerId(1), Some([0.0; 3]), &big, &listeners, now),
            Err(VoiceDropReason::RateLimited)
        );
    }
}

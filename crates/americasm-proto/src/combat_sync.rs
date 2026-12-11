//! Combat sync events between client and server, carried as `NetEvent`s so peers without
//! [`crate::Lmp3Capabilities::COMBAT_SYNC`] are never sent one.
//!
//! - [`EVENT_REMOTE_SHOT`] (server -> client): another player fired. The receiving client plays
//!   the shot on that player's character (aim, muzzle flash, sound); damage stays with the
//!   server's `DamageAck`.
//! - [`EVENT_VITALS`] (client -> server): the client's own health and armor, so damage the
//!   server never sees (falls, crashes, NPCs) reaches it. The server only lowers its value from
//!   a report, or raises it slowly (natural regeneration).

use crate::PlayerId;

/// Server -> client: one shot of another player ([`RemoteShot`]).
pub const EVENT_REMOTE_SHOT: &str = "__americasm:shot";

/// Client -> server: the sender's own health and armor ([`Vitals`]).
pub const EVENT_VITALS: &str = "__americasm:vitals";

/// Players farther than this from a shot are not sent it (gunshots carry about this far).
pub const REMOTE_SHOT_RELAY_RANGE_M: f32 = 300.0;

/// One shot fired by `shooter_id`, as relayed to the players around it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemoteShot {
    pub shooter_id: PlayerId,
    pub weapon_hash: u32,
    /// Where the shot leaves the shooter (chest height).
    pub origin: [f32; 3],
    /// Where it is aimed: the claimed hit point, or a point far along the aim direction.
    pub target: [f32; 3],
}

const REMOTE_SHOT_VERSION: u8 = 1;
const REMOTE_SHOT_LEN: usize = 1 + 2 + 4 + 12 + 12;

impl RemoteShot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(REMOTE_SHOT_LEN);
        out.push(REMOTE_SHOT_VERSION);
        out.extend_from_slice(&self.shooter_id.raw().to_le_bytes());
        out.extend_from_slice(&self.weapon_hash.to_le_bytes());
        for v in self.origin.iter().chain(self.target.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// `None` for a payload of another version or length, or with non-finite positions.
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() != REMOTE_SHOT_LEN || payload[0] != REMOTE_SHOT_VERSION {
            return None;
        }
        let f = |at: usize| {
            f32::from_le_bytes([
                payload[at],
                payload[at + 1],
                payload[at + 2],
                payload[at + 3],
            ])
        };
        let shot = Self {
            shooter_id: PlayerId(u16::from_le_bytes([payload[1], payload[2]])),
            weapon_hash: u32::from_le_bytes([payload[3], payload[4], payload[5], payload[6]]),
            origin: [f(7), f(11), f(15)],
            target: [f(19), f(23), f(27)],
        };
        (shot
            .origin
            .iter()
            .chain(shot.target.iter())
            .all(|v| v.is_finite()))
        .then_some(shot)
    }
}

/// The sender's own health (`0..=200`, the server's scale) and armor (`0..=100`, `None` when the
/// client cannot read it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vitals {
    pub health: f32,
    pub armor: Option<f32>,
}

const VITALS_VERSION: u8 = 1;
const VITALS_LEN: usize = 1 + 4 + 4;

impl Vitals {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VITALS_LEN);
        out.push(VITALS_VERSION);
        out.extend_from_slice(&self.health.to_le_bytes());
        out.extend_from_slice(&self.armor.unwrap_or(-1.0).to_le_bytes());
        out
    }

    /// `None` for a payload of another version or length, or a health outside `0..=200`.
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() != VITALS_LEN || payload[0] != VITALS_VERSION {
            return None;
        }
        let health = f32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
        let armor = f32::from_le_bytes([payload[5], payload[6], payload[7], payload[8]]);
        if !health.is_finite() || !(0.0..=200.0).contains(&health) {
            return None;
        }
        Some(Self {
            health,
            armor: (armor.is_finite() && armor >= 0.0).then(|| armor.min(100.0)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_shot_round_trips_and_rejects_bad_payloads() {
        let shot = RemoteShot {
            shooter_id: PlayerId(17),
            weapon_hash: 0x1b06_d571,
            origin: [-5347.5, 3502.0, 67.4],
            target: [-5349.9, 3502.6, 67.2],
        };
        let bytes = shot.encode();
        assert_eq!(RemoteShot::decode(&bytes), Some(shot));
        assert_eq!(RemoteShot::decode(&bytes[..bytes.len() - 1]), None);
        let mut other_version = bytes.clone();
        other_version[0] = 2;
        assert_eq!(RemoteShot::decode(&other_version), None);
        let mut nan = bytes;
        nan[7..11].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(RemoteShot::decode(&nan), None);
    }

    #[test]
    fn vitals_round_trip_and_clamp() {
        let v = Vitals {
            health: 73.5,
            armor: Some(40.0),
        };
        assert_eq!(Vitals::decode(&v.encode()), Some(v));
        let no_armor = Vitals {
            health: 100.0,
            armor: None,
        };
        assert_eq!(Vitals::decode(&no_armor.encode()), Some(no_armor));
        let over = Vitals {
            health: 250.0,
            armor: None,
        };
        assert_eq!(Vitals::decode(&over.encode()), None);
        let big_armor = Vitals {
            health: 50.0,
            armor: Some(300.0),
        };
        assert_eq!(
            Vitals::decode(&big_armor.encode()).and_then(|v| v.armor),
            Some(100.0)
        );
    }
}

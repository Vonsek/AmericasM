//! Finds a game door by model and position, for FiveM's door system (`AddDoorToSystem` names a
//! door by model and coordinates; the game keys doors by a hash of their map placement).
//!
//! The game's `GetClosestObjectOfType` does not return door objects (P10 live test,
//! 2026-12-17), so the client keeps its own list of the doors that are streamed in: it walks the
//! door map (see [`crate::open_interiors`]) and asks the game for each door's object, a slice of
//! keys per frame. Scripts call the AmericasM native [`FIND_DOOR_KEY`] with
//! `(model, x, y, z, radius)` and get back the key of the nearest streamed-in door of that model
//! within `radius`, or 0.
//!
//! The list is only kept while scripts use it: a lookup in the last [`KEEP_FOR`] starts it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use americasm_script_lua::{NativeArg, NativeResult};

/// AmericasM's own native: `(model, x, y, z, radius) -> door key or 0`.
pub const FIND_DOOR_KEY: u64 = 0x414D_444F_4F52_4B59;
/// Game native: door key -> door object handle.
pub const DOOR_KEY_TO_OBJECT: u64 = 0xCE5A_199A_CE0F_5739;
/// Game native: entity -> model.
pub const GET_ENTITY_MODEL: u64 = crate::native_hashes::GET_ENTITY_MODEL;
/// Game native: entity, alive flag -> position.
pub const GET_ENTITY_COORDS: u64 = 0x6C66_0BB2_5792_A0F9;
/// Doors asked for their object per frame.
pub const KEYS_PER_FRAME: usize = 256;
/// How often the door map is read again.
pub const WALK_EVERY: Duration = Duration::from_secs(5);
/// How long after the last lookup the list is kept up to date.
pub const KEEP_FOR: Duration = Duration::from_secs(30);
/// Doors kept from one map walk.
pub const MAX_KEYS: usize = 1 << 16;
/// Largest search radius in metres.
pub const MAX_RADIUS: f32 = 50.0;

#[derive(Default)]
struct Index {
    keys: Vec<u64>,
    cursor: usize,
    /// Streamed-in doors: key and object handle.
    loaded: Vec<(u64, [u64; 2])>,
    last_walk: Option<Instant>,
    last_lookup: Option<Instant>,
    logged_miss: bool,
}

static INDEX: Mutex<Option<Index>> = Mutex::new(None);

/// Whether `hash` is handled here instead of by the game.
pub fn manages(hash: u64) -> bool {
    hash == FIND_DOOR_KEY
}

/// One door the lookup can pick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub key: u64,
    pub model: u64,
    pub pos: [f32; 3],
}

/// Whether a door's model `seen` is the script's `wanted` model. Scripts pass 32-bit FiveM
/// hashes or the game's 64-bit keys; 0 means any model.
pub fn model_matches(wanted: u64, seen: u64) -> bool {
    wanted == 0 || wanted == seen || (wanted >> 32 == 0 && wanted == seen & 0xFFFF_FFFF)
}

/// The key of the nearest candidate of `model` within `radius` of `pos`.
pub fn best_match(cands: &[Candidate], model: u64, pos: [f32; 3], radius: f32) -> Option<u64> {
    let r2 = radius * radius;
    cands
        .iter()
        .filter(|c| model_matches(model, c.model))
        .map(|c| {
            let d = [c.pos[0] - pos[0], c.pos[1] - pos[1], c.pos[2] - pos[2]];
            (c.key, d[0] * d[0] + d[1] * d[1] + d[2] * d[2])
        })
        .filter(|&(_, d2)| d2.is_finite() && d2 <= r2)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(k, _)| k)
}

fn num(arg: Option<&NativeArg>) -> Option<f64> {
    match arg? {
        NativeArg::Int(i) => Some(*i as f64),
        NativeArg::Float(f) => Some(f64::from(*f)),
        _ => None,
    }
}

/// Parses `(model, x, y, z, radius)`.
pub fn parse_args(args: &[NativeArg]) -> Result<(u64, [f32; 3], f32), String> {
    let model = match args.first() {
        Some(NativeArg::Int(i)) => *i as u64,
        _ => return Err("door lookup: model must be an integer".to_owned()),
    };
    let mut v = [0.0f32; 4];
    for (i, slot) in v.iter_mut().enumerate() {
        let n = num(args.get(i + 1))
            .filter(|n| n.is_finite())
            .ok_or("door lookup: x, y, z and radius must be numbers")?;
        *slot = n as f32;
    }
    Ok((model, [v[0], v[1], v[2]], v[3].clamp(0.0, MAX_RADIUS)))
}

fn handle_of(r: &NativeResult) -> Option<[u64; 2]> {
    (r.ret[0] != 0 || r.ret[1] != 0).then_some([r.ret[0], r.ret[1]])
}

/// Keeps the list of streamed-in doors. Runs in the client tick on the script thread.
///
/// # Safety
/// `map` is the door map from the verified `door_system_map` signature.
pub unsafe fn tick(map: usize, now: Instant) {
    let Ok(mut guard) = INDEX.try_lock() else {
        return;
    };
    let ix = guard.get_or_insert_with(Index::default);
    if ix
        .last_lookup
        .is_none_or(|t| now.saturating_duration_since(t) > KEEP_FOR)
    {
        return;
    }
    if ix
        .last_walk
        .is_none_or(|t| now.saturating_duration_since(t) >= WALK_EVERY)
    {
        ix.keys =
            crate::open_interiors::door_keys(&crate::open_interiors::GameMemRead, map, MAX_KEYS);
        ix.cursor = 0;
        ix.last_walk = Some(now);
        ix.loaded.retain(|(k, _)| ix.keys.contains(k));
    }
    let end = (ix.cursor + KEYS_PER_FRAME).min(ix.keys.len());
    for i in ix.cursor..end {
        let key = ix.keys[i];
        let obj = crate::native_table::invoke_internal(
            DOOR_KEY_TO_OBJECT,
            &[NativeArg::Int(key as i64)],
            2,
        )
        .ok()
        .and_then(|r| handle_of(&r));
        let at = ix.loaded.iter().position(|(k, _)| *k == key);
        match (obj, at) {
            (Some(h), Some(j)) => ix.loaded[j].1 = h,
            (Some(h), None) => ix.loaded.push((key, h)),
            (None, Some(j)) => {
                ix.loaded.swap_remove(j);
            }
            (None, None) => {}
        }
    }
    ix.cursor = if end >= ix.keys.len() { 0 } else { end };
}

/// `FIND_DOOR_KEY(model, x, y, z, radius)`: the key in `ret[0]`, 0 when no streamed-in door fits.
pub(crate) fn invoke(args: &[NativeArg]) -> Result<NativeResult, String> {
    let (model, pos, radius) = parse_args(args)?;
    let loaded = {
        let mut guard = INDEX
            .try_lock()
            .map_err(|_| "door lookup unavailable".to_owned())?;
        let ix = guard.get_or_insert_with(Index::default);
        ix.last_lookup = Some(Instant::now());
        ix.loaded.clone()
    };
    let mut cands = Vec::with_capacity(loaded.len());
    for (key, h) in loaded {
        let Ok(c) = crate::native_table::invoke_internal(
            GET_ENTITY_COORDS,
            &[NativeArg::Handle(h), NativeArg::Int(0)],
            2,
        ) else {
            continue;
        };
        let p = americasm_script_lua::slots_vector(c.ret[0], c.ret[1]);
        let d = [p[0] - pos[0], p[1] - pos[1], p[2] - pos[2]];
        if d[0] * d[0] + d[1] * d[1] + d[2] * d[2] > radius * radius {
            continue;
        }
        let Ok(m) =
            crate::native_table::invoke_internal(GET_ENTITY_MODEL, &[NativeArg::Handle(h)], 1)
        else {
            continue;
        };
        cands.push(Candidate {
            key,
            model: m.ret[0],
            pos: p,
        });
    }
    let found = best_match(&cands, model, pos, radius);
    if found.is_none() && !cands.is_empty() {
        // Tells a live test which model numbers the game reports for doors at that spot.
        let mut guard = INDEX.try_lock().ok();
        let first = guard
            .as_mut()
            .and_then(|g| g.as_mut())
            .is_some_and(|ix| !std::mem::replace(&mut ix.logged_miss, true));
        if first {
            let seen: Vec<String> = cands
                .iter()
                .map(|c| format!("0x{:016x}", c.model))
                .collect();
            crate::diag_log::log(
                "door_lookup_miss",
                &format!("wanted=0x{model:016x} near=[{}]", seen.join(",")),
            );
        }
    }
    Ok(NativeResult {
        ret: [found.unwrap_or(0), 0, 0, 0],
        outs: Vec::new(),
        string: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(key: u64, model: u64, x: f32) -> Candidate {
        Candidate {
            key,
            model,
            pos: [x, 0.0, 0.0],
        }
    }

    #[test]
    fn models_match_whole_or_by_their_low_32_bits() {
        assert!(model_matches(0, 0x1B2A_1B5C_95DB_7CEF));
        assert!(model_matches(0x1B2A_1B5C_95DB_7CEF, 0x1B2A_1B5C_95DB_7CEF));
        assert!(model_matches(0x95DB_7CEF, 0x1B2A_1B5C_95DB_7CEF));
        assert!(!model_matches(0x1B2A_1B5C, 0x1B2A_1B5C_95DB_7CEF));
        assert!(!model_matches(0x1111_1B5C_95DB_7CEF, 0x1B2A_1B5C_95DB_7CEF));
    }

    #[test]
    fn the_nearest_door_of_the_model_within_the_radius_wins() {
        let cands = [c(1, 7, 3.0), c(2, 7, 1.0), c(3, 8, 0.1), c(4, 7, 9.0)];
        assert_eq!(best_match(&cands, 7, [0.0; 3], 5.0), Some(2));
        assert_eq!(best_match(&cands, 0, [0.0; 3], 5.0), Some(3));
        assert_eq!(best_match(&cands, 7, [9.0, 0.0, 0.0], 0.5), Some(4));
        assert_eq!(best_match(&cands, 9, [0.0; 3], 5.0), None);
        assert_eq!(best_match(&cands, 7, [100.0, 0.0, 0.0], 5.0), None);
    }

    #[test]
    fn arguments_take_ints_or_floats_and_clamp_the_radius() {
        let args = [
            NativeArg::Int(0x95DB_7CEF),
            NativeArg::Float(1.5),
            NativeArg::Int(-2),
            NativeArg::Float(30.0),
            NativeArg::Int(500),
        ];
        assert_eq!(
            parse_args(&args),
            Ok((0x95DB_7CEF, [1.5, -2.0, 30.0], MAX_RADIUS))
        );
        assert!(parse_args(&[NativeArg::Float(1.0)]).is_err());
        assert!(parse_args(&args[..3]).is_err());
        assert!(
            parse_args(&[
                NativeArg::Int(1),
                NativeArg::Float(f32::NAN),
                NativeArg::Int(0),
                NativeArg::Int(0),
                NativeArg::Int(1)
            ])
            .is_err()
        );
    }
}

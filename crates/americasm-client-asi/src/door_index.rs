//! Finds a game door by model and position, for FiveM's door system (`AddDoorToSystem` names a
//! door by model and coordinates; the game keys doors by a hash of their map placement).
//!
//! The game's `GetClosestObjectOfType` does not return door objects (P10 live test,
//! 2026-12-17), and the game's door-key-to-object native returns no handle for map doors either
//! (P10 live test of b805651), so the client keeps its own list of the doors that are streamed in.
//! It walks the door map (see [`crate::open_interiors`]) and reads each door's object straight
//! from memory, a slice of doors per frame, reads only:
//!
//! - door record `+44 u32`: the door's object as pool slot (low 17 bits) and handle generation
//!   (above), `0x1FFFF` in the slot bits while the door is not streamed in;
//! - the object pool (`object_pool` signature): the object at `items + slot * stride`, alive when
//!   its handle (`+0x9C`, generation at bit 22) and the pool's flag word for the slot match;
//! - the object's model info at `+0x20`, its 64-bit model key at `+0x60`, and the object's
//!   position (`+0x70` local, `+0x7C` sector).
//!
//! Scripts call the AmericasM native [`FIND_DOOR_KEY`] with `(model, x, y, z, radius)` and get
//! back the key of the nearest streamed-in door of that model within `radius`, or 0.
//!
//! The list is only kept while scripts use it: a lookup in the last [`KEEP_FOR`] starts it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use americasm_script_lua::{NativeArg, NativeResult};

/// AmericasM's own native: `(model, x, y, z, radius) -> door key or 0`.
pub const FIND_DOOR_KEY: u64 = 0x414D_444F_4F52_4B59;
/// Door records read per frame.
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
    /// The door map from the last walk: key and record address.
    recs: Vec<(u64, usize)>,
    cursor: usize,
    /// Streamed-in doors with their model and position.
    loaded: Vec<Candidate>,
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

/// Door record: the door's object as pool slot and handle generation.
pub const REC_OBJECT: usize = 44;
/// Slot bits of a handle; all set means no object.
pub const SLOT_MASK: u32 = 0x1_FFFF;
/// Object: its handle (slot, 5 entity-type bits, generation from bit 22).
pub const OBJ_HANDLE: usize = 0x9C;
/// Object: its model info.
pub const OBJ_MODEL_INFO: usize = 0x20;
/// Model info: the 64-bit model key (`GET_ENTITY_MODEL` reports the same value).
pub const MODEL_KEY: usize = 0x60;
/// Object pool: flag word array, then the `used` mask.
pub const POOL_FLAGS: usize = 0x28;
pub const POOL_USED: usize = 0x30;

/// Memory the door index reads.
pub trait DoorObjectMem: crate::open_interiors::DoorMem {
    /// An entity's world position.
    fn read_pos(&self, entity: usize) -> Option<[f32; 3]>;
}

/// The object pool, read once per map walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectPool {
    pub items: usize,
    pub stride: usize,
    pub slots: usize,
    pub flags: usize,
    pub used: u32,
}

impl ObjectPool {
    /// Reads the pool the `object_pool` global at `global` points to.
    pub fn read(mem: &impl DoorObjectMem, global: usize) -> Option<Self> {
        let pool = crate::runtime::untag_ptr(mem.read_u64(global)?);
        if pool == 0 {
            return None;
        }
        let p = Self {
            items: crate::runtime::untag_ptr(mem.read_u64(pool)?),
            stride: mem.read_u32(pool + 8)? as usize,
            slots: mem.read_u32(pool + 12)? as usize,
            flags: crate::runtime::untag_ptr(mem.read_u64(pool + POOL_FLAGS)?),
            used: mem.read_u32(pool + POOL_USED)?,
        };
        (p.items != 0
            && p.flags != 0
            && (0xB4..=0x4000).contains(&p.stride)
            && (1..=0x2_0000).contains(&p.slots)
            && p.used != 0)
            .then_some(p)
    }
}

/// The streamed-in object of the door record at `rec`, as a lookup candidate.
pub fn door_candidate(
    mem: &impl DoorObjectMem,
    pool: &ObjectPool,
    key: u64,
    rec: usize,
) -> Option<Candidate> {
    let obj_ref = mem.read_u32(rec + REC_OBJECT)?;
    let slot = obj_ref & SLOT_MASK;
    if slot == SLOT_MASK || slot as usize >= pool.slots {
        return None;
    }
    // Same 10 generation bits as the handle (`handle_good`).
    let generation = (obj_ref >> 17) & 0x3FF;
    let obj = pool.items + slot as usize * pool.stride;
    let handle = mem.read_u32(obj + OBJ_HANDLE)?;
    let word = mem.read_u32(pool.flags + slot as usize * 4)?;
    if handle & SLOT_MASK != slot
        || handle >> 22 != generation
        || !crate::world_props::handle_good(handle, word, pool.used)
    {
        return None;
    }
    let info = crate::runtime::untag_ptr(mem.read_u64(obj + OBJ_MODEL_INFO)?);
    if info == 0 {
        return None;
    }
    let model = mem.read_u64(info + MODEL_KEY)?;
    let pos = mem.read_pos(obj)?;
    (model != 0 && pos.iter().all(|v| v.is_finite())).then_some(Candidate { key, model, pos })
}

impl DoorObjectMem for crate::open_interiors::GameMemRead {
    fn read_pos(&self, entity: usize) -> Option<[f32; 3]> {
        crate::world_sync::read_entity_pos(entity)
    }
}

/// Keeps the list of streamed-in doors. Runs in the client tick on the script thread.
///
/// # Safety
/// `map` is the door map from the verified `door_system_map` signature and `object_pool` the
/// global from the verified `object_pool` signature. Only reads, through the checked readers.
pub unsafe fn tick(map: usize, object_pool: usize, now: Instant) {
    step(&crate::open_interiors::GameMemRead, map, object_pool, now);
}

fn step(mem: &impl DoorObjectMem, map: usize, object_pool: usize, now: Instant) {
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
        ix.recs = crate::open_interiors::door_records(mem, map, MAX_KEYS);
        ix.cursor = 0;
        ix.last_walk = Some(now);
        let keys: std::collections::HashSet<u64> = ix.recs.iter().map(|(k, _)| *k).collect();
        ix.loaded.retain(|c| keys.contains(&c.key));
    }
    let Some(pool) = ObjectPool::read(mem, object_pool) else {
        return;
    };
    let end = (ix.cursor + KEYS_PER_FRAME).min(ix.recs.len());
    for i in ix.cursor..end {
        let (key, rec) = ix.recs[i];
        let cand = door_candidate(mem, &pool, key, rec);
        let at = ix.loaded.iter().position(|c| c.key == key);
        match (cand, at) {
            (Some(c), Some(j)) => ix.loaded[j] = c,
            (Some(c), None) => ix.loaded.push(c),
            (None, Some(j)) => {
                ix.loaded.swap_remove(j);
            }
            (None, None) => {}
        }
    }
    ix.cursor = if end >= ix.recs.len() { 0 } else { end };
}

/// `FIND_DOOR_KEY(model, x, y, z, radius)`: the key in `ret[0]`, 0 when no streamed-in door fits.
pub(crate) fn invoke(args: &[NativeArg]) -> Result<NativeResult, String> {
    let (model, pos, radius) = parse_args(args)?;
    let mut guard = INDEX
        .try_lock()
        .map_err(|_| "door lookup unavailable".to_owned())?;
    let ix = guard.get_or_insert_with(Index::default);
    ix.last_lookup = Some(Instant::now());
    let r2 = radius * radius;
    let near: Vec<Candidate> = ix
        .loaded
        .iter()
        .filter(|c| {
            let d = [c.pos[0] - pos[0], c.pos[1] - pos[1], c.pos[2] - pos[2]];
            d[0] * d[0] + d[1] * d[1] + d[2] * d[2] <= r2
        })
        .copied()
        .collect();
    let found = best_match(&near, model, pos, radius);
    if found.is_none() && !near.is_empty() && !std::mem::replace(&mut ix.logged_miss, true) {
        // Tells a live test which model numbers the game reports for doors at that spot.
        let seen: Vec<String> = near.iter().map(|c| format!("0x{:016x}", c.model)).collect();
        crate::diag_log::log(
            "door_lookup_miss",
            &format!("wanted=0x{model:016x} near=[{}]", seen.join(",")),
        );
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
    use crate::open_interiors::DoorMem;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeMem {
        bytes: HashMap<usize, u8>,
        pos: HashMap<usize, [f32; 3]>,
    }

    impl FakeMem {
        fn put(&mut self, addr: usize, b: &[u8]) {
            for (i, v) in b.iter().enumerate() {
                self.bytes.insert(addr + i, *v);
            }
        }
        fn get<const N: usize>(&self, addr: usize) -> Option<[u8; N]> {
            let mut out = [0u8; N];
            for (i, b) in out.iter_mut().enumerate() {
                *b = *self.bytes.get(&(addr + i))?;
            }
            Some(out)
        }
    }

    impl DoorMem for FakeMem {
        fn read_u32(&self, addr: usize) -> Option<u32> {
            self.get::<4>(addr).map(u32::from_le_bytes)
        }
        fn read_u64(&self, addr: usize) -> Option<u64> {
            self.get::<8>(addr).map(u64::from_le_bytes)
        }
        fn write_u32(&mut self, _addr: usize, _val: u32) -> bool {
            panic!("the door index never writes");
        }
    }

    impl DoorObjectMem for FakeMem {
        fn read_pos(&self, entity: usize) -> Option<[f32; 3]> {
            self.pos.get(&entity).copied()
        }
    }

    const GLOBAL: usize = 0x100;
    const POOL: usize = 0x200;
    const ITEMS: usize = 0x10_0000;
    const FLAGS: usize = 0x20_0000;
    const STRIDE: usize = 272;
    const USED: u32 = 0x1_FFFF;
    const INFO: usize = 0x30_0000;
    const REC: usize = 0x40_0000;
    const AIRPORT_LEFT: u64 = 0x1B2A_1B5C_95DB_7CEF;

    /// A pool with one live airport door object in `slot`, generation 2, as seen live on
    /// 2026-12-17 (record `0x00041188`, handle `0x00881188`, flag word `0x0005FFFF`).
    fn pool_with_door(slot: u32) -> FakeMem {
        let mut m = FakeMem::default();
        m.put(GLOBAL, &(POOL as u64).to_le_bytes());
        m.put(POOL, &(ITEMS as u64).to_le_bytes());
        m.put(POOL + 8, &(STRIDE as u32).to_le_bytes());
        m.put(POOL + 12, &27_500u32.to_le_bytes());
        m.put(POOL + POOL_FLAGS, &(FLAGS as u64).to_le_bytes());
        m.put(POOL + POOL_USED, &USED.to_le_bytes());
        let obj = ITEMS + slot as usize * STRIDE;
        m.put(REC + REC_OBJECT, &(slot | 2 << 17).to_le_bytes());
        m.put(obj + OBJ_HANDLE, &(slot | 4 << 17 | 2 << 22).to_le_bytes());
        m.put(FLAGS + slot as usize * 4, &(USED | 2 << 17).to_le_bytes());
        m.put(obj + OBJ_MODEL_INFO, &(INFO as u64).to_le_bytes());
        m.put(INFO + MODEL_KEY, &AIRPORT_LEFT.to_le_bytes());
        m.pos.insert(obj, [-2316.07, -709.66, 9.21]);
        m
    }

    #[test]
    fn a_streamed_in_door_is_read_from_its_record_and_the_object_pool() {
        let m = pool_with_door(0x1188);
        let pool = ObjectPool::read(&m, GLOBAL).expect("pool");
        assert_eq!(pool.stride, STRIDE);
        let c = door_candidate(&m, &pool, 7, REC).expect("candidate");
        assert_eq!(c.key, 7);
        assert_eq!(c.model, AIRPORT_LEFT);
        assert_eq!(c.pos, [-2316.07, -709.66, 9.21]);
        // Both the full key and its low 32 bits find it.
        assert_eq!(
            best_match(&[c], AIRPORT_LEFT, [-2316.0, -709.7, 9.2], 2.0),
            Some(7)
        );
        assert_eq!(
            best_match(&[c], 0x95DB_7CEF, [-2316.0, -709.7, 9.2], 2.0),
            Some(7)
        );
    }

    #[test]
    fn a_door_without_a_live_object_is_no_candidate() {
        let slot = 0x1188u32;
        let obj = ITEMS + slot as usize * STRIDE;
        // Not streamed in.
        let mut m = pool_with_door(slot);
        m.put(REC + REC_OBJECT, &SLOT_MASK.to_le_bytes());
        let pool = ObjectPool::read(&m, GLOBAL).unwrap();
        assert_eq!(door_candidate(&m, &pool, 7, REC), None);
        // The slot was reused by another object (generation moved on).
        let mut m = pool_with_door(slot);
        m.put(obj + OBJ_HANDLE, &(slot | 4 << 17 | 3 << 22).to_le_bytes());
        assert_eq!(door_candidate(&m, &pool, 7, REC), None);
        // The slot is free in the pool.
        let mut m = pool_with_door(slot);
        m.put(FLAGS + slot as usize * 4, &0u32.to_le_bytes());
        assert_eq!(door_candidate(&m, &pool, 7, REC), None);
        // Slot past the pool's end.
        let mut m = pool_with_door(slot);
        m.put(REC + REC_OBJECT, &(30_000u32 | 2 << 17).to_le_bytes());
        assert_eq!(door_candidate(&m, &pool, 7, REC), None);
        // No model info.
        let mut m = pool_with_door(slot);
        m.put(obj + OBJ_MODEL_INFO, &0u64.to_le_bytes());
        assert_eq!(door_candidate(&m, &pool, 7, REC), None);
    }

    #[test]
    fn a_misread_pool_header_is_refused() {
        let mut m = pool_with_door(1);
        m.put(POOL + 8, &4u32.to_le_bytes());
        assert_eq!(ObjectPool::read(&m, GLOBAL), None);
        let mut m = pool_with_door(1);
        m.put(GLOBAL, &0u64.to_le_bytes());
        assert_eq!(ObjectPool::read(&m, GLOBAL), None);
    }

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

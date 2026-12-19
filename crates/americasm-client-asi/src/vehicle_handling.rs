//! A vehicle's handling values for FiveM's `GetVehicleHandlingFloat/Int/Vector` and
//! `SetVehicleHandlingFloat/Int/Vector` (the compat layer calls `GetVehicleHandlingGameValue` /
//! `SetVehicleHandlingGameValue`, answered here).
//!
//! The game has no CHandlingData. On build 1.0.2.1 (handling RE round 4,
//! `handover/HANDLING_RE.md`) every vehicle has ECS component 23, which embeds a handling record
//! (`+0x10`): `+0x20` the number of blocks, `+0x28` the array of block pointers. Each block is one
//! typed piece of the handling (`ChassisHandlingData`, `WheelsHandlingData`, ...): a vtable at
//! `+0`, whose second function is `mov rax, [rip+g]; ret`, `g` holding the class's parser schema,
//! and the schema names the class by its hash. The GTA V field names mostly survive inside the
//! blocks at fixed offsets ([`FIELDS`]).
//!
//! Blocks are shared between models (a handling inherits its parent's blocks), so a write reaches
//! every car whose handling uses that block. Only fields marked `live_checked` (confirmed in a
//! running game: the offset holds the value, and a write changes the car as the name says) are
//! read or written; the rest stay with the compat layer, which keeps them per model for scripts.
//! Every pointer is checked before it is read; a write keeps the old value so
//! [`restore_all`] can put the game back.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::cfx_vehicle::{self as cv, CompTables, Mem};

/// ECS slot of a vehicle's handling component.
pub const SLOT_HANDLING: usize = 23;
/// In the component: the block count of the embedded handling record.
pub const COMP_BLOCK_COUNT: usize = 0x20;
/// In the component: the array of block pointers.
pub const COMP_BLOCKS: usize = 0x28;
/// More blocks than this is no handling record.
pub const MAX_BLOCKS: u32 = 64;
/// Where a schema may keep its class hash (header, and the copy the game's lookup reads).
pub const SCHEMA_HASH_OFFSETS: [usize; 2] = [0x10, 0x68];

/// Handling block classes (case-sensitive joaat of the parser class name).
pub const CHASSIS: u32 = 0xB4E0_F8B0;
pub const ENGINE: u32 = 0x88D3_A1A3;
pub const DRIVETRAIN: u32 = 0x6FDD_2F18;
pub const WHEELS: u32 = 0xEDF4_8412;
pub const SUSPENSION: u32 = 0xC746_F5ED;
pub const VEHICLE_DAMAGE: u32 = 0x7475_B8EA;
pub const FUEL: u32 = 0x7031_7F27;

/// How a field is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    F32,
    /// A `u16` count.
    U16,
    /// Three `f32`.
    Vec3,
}

/// One handling field.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// The FiveM name or exact native schema name.
    pub name: &'static str,
    pub class: u32,
    array: Option<Array>,
    pub offset: usize,
    pub kind: Kind,
    /// Range a written value must be in (each part of a vector).
    pub min: f32,
    pub max: f32,
    /// Confirmed in a running game; only these are read or written.
    pub live_checked: bool,
    /// Writes allowed (some blocks are shared by nearly every car, others are copied into the car
    /// at spawn and a write would do nothing until the next one).
    pub writable: bool,
}

const fn f(
    name: &'static str,
    class: u32,
    offset: usize,
    min: f32,
    max: f32,
    writable: bool,
) -> Field {
    Field {
        name,
        class,
        array: None,
        offset,
        kind: Kind::F32,
        min,
        max,
        live_checked: false,
        writable,
    }
}

/// Build 1.0.2.1 parser arrays. Offsets in their fields are relative to one entry.
#[derive(Clone, Copy, Debug)]
enum Array {
    Suspension,
    Tyre,
}

const fn entry(name: &'static str, array: Array, offset: usize) -> Field {
    let class = match array {
        Array::Suspension => SUSPENSION,
        Array::Tyre => WHEELS,
    };
    Field {
        array: Some(array),
        ..f(name, class, offset, f32::MIN, f32::MAX, false)
    }
}

/// Axles enum (`9534DE4A`) bits 0..=3 (Front, Middle, Rear, All).
const AXLE_MASK_KNOWN: u32 = 0x0F;

/// The scalar script interface supplies no axle. Never substitute entry zero.
/// For an explicit axle index, require exactly one matching entry. The tyre
/// lookup tests a u32 at +4. Suspension shares the mask descriptor at +D8.
/// Axles (9534DE4A) lists Front, Middle, Rear and All. All is its own bit.
/// No implicit fallback or precedence between entries is assumed.
fn resolve_field(
    m: &dyn Mem,
    image: (usize, usize),
    comp: usize,
    fd: &Field,
    axle: Option<u32>,
) -> Option<usize> {
    let block = find_block(m, image, comp, fd.class)?;
    let Some(array) = fd.array else {
        if axle.is_some() {
            return None;
        }
        let addr = block.checked_add(fd.offset)?;
        return match fd.kind {
            Kind::F32 => m.u32(addr).map(|_| addr),
            Kind::U16 => m.u16(addr).map(|_| addr),
            Kind::Vec3 => (m.u32(addr).is_some()
                && m.u32(addr.checked_add(4)?).is_some()
                && m.u32(addr.checked_add(8)?).is_some())
            .then_some(addr),
        };
    };
    let bit = 1u32 << axle.filter(|&index| index < 4)?;
    let (header, stride, mask) = match array {
        Array::Suspension => (0x08, 0xF0, 0xD8),
        Array::Tyre => (0x1F8, 0x34, 0x04),
    };
    let entries = m.ptr(block.checked_add(header)?)?;
    let count = usize::from(m.u16(block.checked_add(header + 8)?)?);
    // Conservative scan budget independent of axle assignment.
    if !(1..=32).contains(&count)
        || entries & 3 != 0
        || fd.offset & 3 != 0
        || entries.checked_add(count * stride)? > 1usize << 47
        || fd.offset.checked_add(4)? > stride
    {
        return None;
    }
    let mut matched = None;
    for i in 0..count {
        let start = entries + i * stride;
        let entry_mask = m.u32(start + mask)?;
        if entry_mask & !AXLE_MASK_KNOWN != 0 {
            return None;
        }
        if entry_mask & bit != 0 {
            if matched.is_some() {
                return None;
            }
            matched = Some(start + fd.offset);
        }
    }
    let addr = matched?;
    m.u32(addr)?;
    Some(addr)
}

/// The fields with a known place (RE round 4, all static so far: `live_checked` waits for the
/// live pass).
pub const FIELDS: &[Field] = &[
    f("fMass", CHASSIS, 0x08, 1.0, 100_000.0, true),
    f("fInitialDragCoeff", CHASSIS, 0x0C, 0.0, 1000.0, true),
    Field {
        array: None,
        name: "vecInertiaMultiplier",
        class: CHASSIS,
        offset: 0x30,
        kind: Kind::Vec3,
        min: 0.01,
        max: 100.0,
        live_checked: false,
        writable: true,
    },
    f("fInitialDriveForce", ENGINE, 0x20, 0.0, 100.0, true),
    f(
        "fInitialDriveMaxFlatVel",
        DRIVETRAIN,
        0x9C,
        0.0,
        1000.0,
        true,
    ),
    f("fDriveBiasFront", DRIVETRAIN, 0xAC, 0.0, 1.0, false),
    Field {
        array: None,
        name: "nInitialDriveGears",
        class: DRIVETRAIN,
        offset: 0xC0,
        kind: Kind::U16,
        min: 1.0,
        max: 16.0,
        live_checked: false,
        // The car copies its gears at spawn, and the ratios are a separate array.
        writable: false,
    },
    f(
        "fSteeringLock",
        WHEELS,
        0x08,
        0.0,
        std::f32::consts::PI,
        true,
    ),
    f("fBrakeForce", WHEELS, 0xB4, 0.0, 100.0, true),
    f("fBrakeBiasFront", WHEELS, 0xB8, 0.0, 1.0, true),
    f("fHandBrakeForce", WHEELS, 0xCC, 0.0, 100.0, true),
    f("fTractionBiasFront", WHEELS, 0x100, 0.0, 1.0, true),
    f(
        "fLowSpeedTractionLossMult",
        WHEELS,
        0x108,
        f32::MIN,
        f32::MAX,
        false,
    ),
    // Native schema names only. No verified FiveM aliases or write ranges.
    entry("TyrePressure", Array::Tyre, 0x08),
    entry("fTractionPeak", Array::Tyre, 0x1C),
    entry("fTractionSliding", Array::Tyre, 0x20),
    entry("fSuspensionForceDistribution", Array::Suspension, 0),
    entry("fSuspensionForceMaxScale", Array::Suspension, 4),
    entry("fSuspensionCompDamp", Array::Suspension, 8),
    entry("fSuspensionReboundDamp", Array::Suspension, 0x0C),
    entry("fSuspensionUpperLimit", Array::Suspension, 0x8C),
    entry("fSuspensionLowerLimit", Array::Suspension, 0x90),
    entry("fSuspensionRaise", Array::Suspension, 0x9C),
    entry("fAntiRollBarForce", Array::Suspension, 0xAC),
    entry("fRollCentreHeight", Array::Suspension, 0xB0),
    // One damage block is shared by most cars: read only.
    f(
        "fCollisionDamageMult",
        VEHICLE_DAMAGE,
        0x08,
        0.0,
        100.0,
        false,
    ),
    f("fWeaponDamageMult", VEHICLE_DAMAGE, 0x0C, 0.0, 100.0, false),
    f(
        "fDeformationDamageMult",
        VEHICLE_DAMAGE,
        0x10,
        0.0,
        100.0,
        false,
    ),
    f("fEngineDamageMult", VEHICLE_DAMAGE, 0x14, 0.0, 100.0, false),
    f("fPetrolTankVolume", FUEL, 0x08, 0.0, 10_000.0, false),
];

/// The field named `name` (FiveM spelling), if the game has it and it is confirmed.
pub fn field(name: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.name == name && f.live_checked)
}

/// Whether the block at `block` is of class `class`: its vtable's second function is
/// `mov rax, [rip+g]; ret` inside the game image, and the schema behind `g` names `class`.
pub fn block_is(m: &dyn Mem, image: (usize, usize), block: usize, class: u32) -> bool {
    let end = image.0.saturating_add(image.1).saturating_sub(16);
    let in_image = |p: usize| p >= image.0 && p < end;
    (|| {
        let vt = m.ptr(block)?;
        if !in_image(vt) {
            return None;
        }
        let fun = m.ptr(vt.checked_add(8)?)?;
        if !in_image(fun) {
            return None;
        }
        let head = m.u32(fun)?;
        if head & 0x00FF_FFFF != 0x05_8B48 || m.u8(fun.checked_add(7)?)? != 0xC3 {
            return None;
        }
        let rel = m.u32(fun.checked_add(3)?)? as i32 as isize;
        let global = (fun as isize).checked_add(7)?.checked_add(rel)? as usize;
        if !in_image(global) {
            return None;
        }
        let schema = m.ptr(global)?;
        SCHEMA_HASH_OFFSETS
            .iter()
            .any(|&o| schema.checked_add(o).and_then(|a| m.u32(a)) == Some(class))
            .then_some(())
    })()
    .is_some()
}

/// The block of class `class` in handling component `comp`.
pub fn find_block(m: &dyn Mem, image: (usize, usize), comp: usize, class: u32) -> Option<usize> {
    let count = m.u32(comp.checked_add(COMP_BLOCK_COUNT)?)?;
    if count == 0 || count > MAX_BLOCKS {
        return None;
    }
    let blocks = m.ptr(comp.checked_add(COMP_BLOCKS)?)?;
    (0..count as usize)
        .filter_map(|i| {
            let off = 8usize.checked_mul(i)?;
            m.ptr(blocks.checked_add(off)?)
        })
        .find(|&b| block_is(m, image, b, class))
}

/// A field's value: one number, or three for a vector. `None` when it is not a finite number.
pub fn read_field(m: &dyn Mem, at: usize, kind: Kind) -> Option<Vec<f64>> {
    let finite = |v: Option<f32>| v.filter(|f| f.is_finite()).map(f64::from);
    match kind {
        Kind::F32 => Some(vec![finite(m.f32(at))?]),
        Kind::U16 => Some(vec![f64::from(m.u16(at)?)]),
        Kind::Vec3 => Some(vec![
            finite(m.f32(at))?,
            finite(m.f32(at.checked_add(4)?))?,
            finite(m.f32(at.checked_add(8)?))?,
        ]),
    }
}

/// The 32-bit words to write for `value` (one per part), or `None` when it does not fit `fd`.
pub fn encode(fd: &Field, value: &[f64]) -> Option<Vec<u32>> {
    let parts = match fd.kind {
        Kind::F32 => 1,
        Kind::Vec3 => 3,
        Kind::U16 => return None,
    };
    if value.len() != parts {
        return None;
    }
    value
        .iter()
        .map(|&v| {
            let x = v as f32;
            (x.is_finite() && x >= fd.min && x <= fd.max).then_some(x.to_bits())
        })
        .collect()
}

/// Writes 32-bit words, for [`write_field`].
pub trait MemWrite {
    fn write_u32(&self, at: usize, v: u32) -> bool;
}

/// Values the game had before scripts changed them: address -> old word.
static ORIGINALS: Mutex<Option<HashMap<usize, u32>>> = Mutex::new(None);

/// Writes `words` at `at` (word by word), keeping each old word the first time.
/// Rolls back any words already written if a later word write fails.
pub fn write_field(m: &dyn Mem, w: &dyn MemWrite, at: usize, words: &[u32]) -> bool {
    let Some(olds) = words
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let a = at.checked_add(4usize.checked_mul(i)?)?;
            Some((a, m.u32(a)?))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let mut written: Vec<(usize, u32)> = Vec::with_capacity(olds.len());
    for (i, &(a, old)) in olds.iter().enumerate() {
        if !w.write_u32(a, words[i]) {
            for &(prev_a, prev_old) in written.iter().rev() {
                if !w.write_u32(prev_a, prev_old) {
                    let mut orig = ORIGINALS.lock().unwrap_or_else(|e| e.into_inner());
                    orig.get_or_insert_with(HashMap::new)
                        .entry(prev_a)
                        .or_insert(prev_old);
                }
            }
            return false;
        }
        written.push((a, old));
    }
    let mut orig = ORIGINALS.lock().unwrap_or_else(|e| e.into_inner());
    let orig = orig.get_or_insert_with(HashMap::new);
    for (a, old) in written {
        orig.entry(a).or_insert(old);
    }
    true
}

/// Puts every value scripts changed back (when the client leaves the server). Returns how many.
pub fn restore_with(w: &dyn MemWrite) -> usize {
    let taken = ORIGINALS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    taken
        .into_iter()
        .filter(|&(a, v)| w.write_u32(a, v))
        .count()
}

/// The running game's memory, for writes.
pub struct GameWrite;

impl MemWrite for GameWrite {
    fn write_u32(&self, at: usize, v: u32) -> bool {
        if !crate::discovery::is_writable_range(at, 4) {
            return false;
        }
        // SAFETY: 4 writable bytes at `at`.
        unsafe { (at as *mut u32).write_unaligned(v) };
        true
    }
}

/// [`restore_with`] on the running game.
pub fn restore_all() -> usize {
    let n = restore_with(&GameWrite);
    if n > 0 {
        crate::diag_log::log("handling_restore", &format!("words={n}"));
    }
    n
}

/// The game image (base, size) the vtables must be in.
fn image(base: usize) -> (usize, usize) {
    // The 1.0.2.1 image is about 0x9000000 bytes; vtables and schema globals sit well inside.
    (base, 0x1000_0000)
}

/// The field's address in the vehicle behind `vehicle`, then `f` on it.
fn with_field<R>(
    vehicle: [u64; 2],
    fd: &Field,
    f: impl FnOnce(&cv::GameMem, usize) -> Option<R>,
) -> Option<R> {
    cv::with_vehicle(vehicle, |m, t: CompTables, a, veh| {
        let comp = cv::comp_in_slot(m, t, veh, SLOT_HANDLING)?;
        let at = resolve_field(m, image(a.base), comp, fd, None)?;
        f(m, at)
    })
}

/// `GetVehicleHandlingGameValue(vehicle, class, field)`: the game's value, `None` when the game
/// has no such (confirmed) field or the vehicle has no handling.
pub fn game_read(vehicle: [u64; 2], field_name: &str) -> Option<Vec<f64>> {
    let fd = field(field_name)?;
    with_field(vehicle, fd, |m, at| read_field(m, at, fd.kind))
}

/// `SetVehicleHandlingGameValue(vehicle, class, field, value)`: whether the game took it.
pub fn game_write(vehicle: [u64; 2], field_name: &str, value: &[f64]) -> bool {
    let Some(fd) = field(field_name).filter(|f| f.writable) else {
        return false;
    };
    let Some(words) = encode(fd, value) else {
        return false;
    };
    let ok = with_field(vehicle, fd, |m, at| {
        write_field(m, &GameWrite, at, &words).then_some(())
    })
    .is_some();
    if ok {
        crate::diag_log::log(
            "handling_write",
            &format!("field={} value={value:?}", fd.name),
        );
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Fake(RefCell<HashMap<usize, u8>>);

    impl Fake {
        fn put(&self, at: usize, bytes: &[u8]) {
            let mut m = self.0.borrow_mut();
            for (i, b) in bytes.iter().enumerate() {
                m.insert(at + i, *b);
            }
        }
        fn get<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
            let m = self.0.borrow();
            let mut out = [0u8; N];
            for (i, o) in out.iter_mut().enumerate() {
                *o = *m.get(&(at + i))?;
            }
            Some(out)
        }
    }

    impl Mem for Fake {
        fn u8(&self, at: usize) -> Option<u8> {
            self.get::<1>(at).map(|b| b[0])
        }
        fn u16(&self, at: usize) -> Option<u16> {
            self.get(at).map(u16::from_le_bytes)
        }
        fn u32(&self, at: usize) -> Option<u32> {
            self.get(at).map(u32::from_le_bytes)
        }
        fn u64(&self, at: usize) -> Option<u64> {
            self.get(at).map(u64::from_le_bytes)
        }
    }

    impl MemWrite for Fake {
        fn write_u32(&self, at: usize, v: u32) -> bool {
            if self.u32(at).is_none() {
                return false;
            }
            self.put(at, &v.to_le_bytes());
            true
        }
    }

    const BASE: usize = 0x1_4000_0000;
    const IMG: (usize, usize) = (BASE, 0x1000_0000);
    const COMP: usize = 0x2_0000_0000;
    const BLOCKS: usize = 0x2_0000_1000;

    /// A class in the image: vtable, its `mov rax,[rip+g]; ret`, the global and its schema.
    fn class(m: &Fake, n: usize, hash: u32, hash_at: usize) -> usize {
        let vt = BASE + 0x10_0000 + n * 0x100;
        let fun = BASE + 0x20_0000 + n * 0x100;
        let global = BASE + 0x30_0000 + n * 0x100;
        let schema = 0x3_0000_0000 + n * 0x1000;
        m.put(vt + 8, &(fun as u64).to_le_bytes());
        let rel = (global as i64 - (fun as i64 + 7)) as i32;
        m.put(fun, &[0x48, 0x8B, 0x05]);
        m.put(fun + 3, &rel.to_le_bytes());
        m.put(fun + 7, &[0xC3]);
        m.put(global, &(schema as u64).to_le_bytes());
        m.put(schema, &[0; 0x80]);
        m.put(schema + hash_at, &hash.to_le_bytes());
        vt
    }

    fn block(m: &Fake, at: usize, vt: usize) {
        m.put(at, &(vt as u64).to_le_bytes());
        m.put(at + 8, &[0; 0x200]);
    }

    /// A handling component with a wheels block (hash at +0x10) and a chassis block (+0x68).
    fn car() -> (Fake, usize, usize) {
        let m = Fake::default();
        let wheels_vt = class(&m, 1, WHEELS, 0x10);
        let chassis_vt = class(&m, 2, CHASSIS, 0x68);
        let wheels = 0x2_0001_0000;
        let chassis = 0x2_0002_0000;
        block(&m, wheels, wheels_vt);
        block(&m, chassis, chassis_vt);
        m.put(wheels + 0xB4, &1.25f32.to_le_bytes());
        m.put(chassis + 0x08, &1800f32.to_le_bytes());
        m.put(
            chassis + 0x30,
            &[1f32.to_le_bytes(), 2f32.to_le_bytes(), 3f32.to_le_bytes()].concat(),
        );
        m.put(COMP + COMP_BLOCK_COUNT, &2u32.to_le_bytes());
        m.put(COMP + COMP_BLOCKS, &(BLOCKS as u64).to_le_bytes());
        m.put(BLOCKS, &(wheels as u64).to_le_bytes());
        m.put(BLOCKS + 8, &(chassis as u64).to_le_bytes());
        (m, wheels, chassis)
    }

    #[test]
    fn new_handling_fields_are_static_only() {
        for (name, class, offset) in [
            ("fSuspensionForceDistribution", SUSPENSION, 0),
            ("fSuspensionForceMaxScale", SUSPENSION, 4),
            ("fSuspensionCompDamp", SUSPENSION, 8),
            ("fSuspensionReboundDamp", SUSPENSION, 0x0C),
            ("fSuspensionUpperLimit", SUSPENSION, 0x8C),
            ("fSuspensionLowerLimit", SUSPENSION, 0x90),
            ("fSuspensionRaise", SUSPENSION, 0x9C),
            ("fRollCentreHeight", SUSPENSION, 0xB0),
            ("TyrePressure", WHEELS, 8),
            ("fTractionPeak", WHEELS, 0x1C),
            ("fTractionSliding", WHEELS, 0x20),
            ("fAntiRollBarForce", SUSPENSION, 0xAC),
            ("fLowSpeedTractionLossMult", WHEELS, 0x108),
        ] {
            let fd = FIELDS.iter().find(|f| f.name == name).expect(name);
            assert_eq!((fd.class, fd.offset, fd.kind), (class, offset, Kind::F32));
            assert!(!fd.live_checked && !fd.writable);
            assert!(field(name).is_none());
        }
    }

    #[test]
    fn masked_entries_require_one_match_and_readable_memory() {
        for (name, hash, header, stride, mask, offset) in [
            ("fSuspensionRaise", SUSPENSION, 8, 0xF0, 0xD8, 0x9C),
            ("fTractionPeak", WHEELS, 0x1F8, 0x34, 4, 0x1C),
        ] {
            let (m, base, _) = car();
            block(&m, base, class(&m, 3, hash, 0x68));
            let fd = FIELDS.iter().find(|f| f.name == name).expect(name);
            let entries = 0x4_0000_0000usize;
            let resolve = |axle| resolve_field(&m, IMG, COMP, fd, axle);
            m.put(base + header, &entries.to_le_bytes());
            m.put(base + header + 8, &2u16.to_le_bytes());
            m.put(entries + mask, &12u32.to_le_bytes());
            m.put(entries + offset, &3.0f32.to_le_bytes());
            assert_eq!(resolve(Some(2)), None, "second mask unreadable");
            m.put(entries + stride + mask, &3u32.to_le_bytes());
            assert_eq!(resolve(None), None);
            assert_eq!(resolve(Some(32)), None);
            assert_eq!(resolve(Some(4)), None);
            assert_eq!(resolve(Some(2)), Some(entries + offset));
            let second = entries + stride + offset;
            m.put(second, &7.0f32.to_le_bytes());
            assert_eq!(resolve(Some(0)), Some(second));
            assert_eq!(resolve(Some(1)), Some(second));
            m.put(entries + mask, &8u32.to_le_bytes());
            assert_eq!(resolve(Some(3)), Some(entries + offset));
            assert_eq!(resolve(Some(2)), None, "no implicit AllAxles fallback");
            m.put(entries + mask, &16u32.to_le_bytes());
            assert_eq!(resolve(Some(4)), None, "unknown axle index");
            m.put(entries + mask, &13u32.to_le_bytes());
            assert_eq!(resolve(Some(0)), None, "ambiguous masks");
            for i in 2..33 {
                m.put(entries + i * stride + mask, &0u32.to_le_bytes());
            }
            m.put(base + header + 8, &32u16.to_le_bytes());
            assert_eq!(resolve(Some(2)), Some(entries + offset));
            for count in [0u16, 33, u16::MAX] {
                m.put(base + header + 8, &count.to_le_bytes());
                assert_eq!(resolve(Some(2)), None);
            }
            m.put(base + header + 8, &1u16.to_le_bytes());
            for ptr in [0usize, usize::MAX, entries + 1, (1 << 47) - 4] {
                m.put(base + header, &ptr.to_le_bytes());
                assert_eq!(resolve(Some(2)), None);
            }
        }
        let (m, wheels, _) = car();
        let fd = FIELDS
            .iter()
            .find(|f| f.name == "fLowSpeedTractionLossMult")
            .unwrap();
        assert_eq!(resolve_field(&m, IMG, COMP, fd, None), Some(wheels + 0x108));
        assert_eq!(resolve_field(&m, IMG, COMP, fd, Some(0)), None);
    }

    #[test]
    fn blocks_are_found_by_their_class() {
        let (m, wheels, chassis) = car();
        assert_eq!(find_block(&m, IMG, COMP, WHEELS), Some(wheels));
        assert_eq!(find_block(&m, IMG, COMP, CHASSIS), Some(chassis));
        assert_eq!(find_block(&m, IMG, COMP, ENGINE), None);
        assert_eq!(read_field(&m, wheels + 0xB4, Kind::F32), Some(vec![1.25]));
        assert_eq!(
            read_field(&m, chassis + 0x30, Kind::Vec3),
            Some(vec![1.0, 2.0, 3.0])
        );
    }

    #[test]
    fn memory_that_is_not_a_handling_reads_nothing() {
        let (m, wheels, _) = car();
        for count in [0u32, 65, u32::MAX] {
            m.put(COMP + COMP_BLOCK_COUNT, &count.to_le_bytes());
            assert_eq!(find_block(&m, IMG, COMP, WHEELS), None, "{count} blocks");
        }
        let (m, _, _) = car();
        // A vtable outside the image.
        m.put(wheels, &0x5_0000_0000u64.to_le_bytes());
        assert_eq!(find_block(&m, IMG, COMP, WHEELS), None);
        // A second vtable function that is not `mov rax,[rip+g]; ret`.
        let (m, _, _) = car();
        m.put(BASE + 0x20_0000 + 0x100 + 7, &[0x90]);
        assert_eq!(find_block(&m, IMG, COMP, WHEELS), None);
        // A null block pointer is skipped, the others still found.
        let (m, _, chassis) = car();
        m.put(BLOCKS, &0u64.to_le_bytes());
        assert_eq!(find_block(&m, IMG, COMP, WHEELS), None);
        assert_eq!(find_block(&m, IMG, COMP, CHASSIS), Some(chassis));
        // A field that is no number.
        let (m, wheels, _) = car();
        m.put(wheels + 0xB4, &f32::NAN.to_le_bytes());
        assert_eq!(read_field(&m, wheels + 0xB4, Kind::F32), None);
    }

    #[test]
    fn writes_are_checked_and_can_be_put_back() {
        let _guard = TEST_ORIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = restore_with(&Fake::default());
        let (m, wheels, _) = car();
        let brake = FIELDS.iter().find(|f| f.name == "fBrakeForce").unwrap();
        assert_eq!(encode(brake, &[f64::NAN]), None);
        assert_eq!(encode(brake, &[f64::INFINITY]), None);
        assert_eq!(encode(brake, &[f64::NEG_INFINITY]), None);
        assert_eq!(encode(brake, &[1e300]), None);
        assert_eq!(encode(brake, &[-1.0]), None);
        assert_eq!(encode(brake, &[101.0]), None);
        assert_eq!(encode(brake, &[1.0, 2.0]), None);
        let inertia = FIELDS
            .iter()
            .find(|f| f.name == "vecInertiaMultiplier")
            .unwrap();
        assert_eq!(encode(inertia, &[1.0, f64::NAN, 1.0]), None);
        assert_eq!(encode(inertia, &[1.0, 0.0, 1.0]), None);
        assert_eq!(encode(inertia, &[1.0, 101.0, 1.0]), None);
        let words = encode(brake, &[2.5]).unwrap();
        assert!(write_field(&m, &m, wheels + 0xB4, &words));
        assert!(write_field(
            &m,
            &m,
            wheels + 0xB4,
            &encode(brake, &[3.0]).unwrap()
        ));
        assert_eq!(read_field(&m, wheels + 0xB4, Kind::F32), Some(vec![3.0]));
        assert!(restore_with(&m) >= 1);
        assert_eq!(
            read_field(&m, wheels + 0xB4, Kind::F32),
            Some(vec![1.25]),
            "the first old value comes back"
        );
        assert_eq!(restore_with(&m), 0, "originals cleared after restore");
        let gears = FIELDS
            .iter()
            .find(|f| f.name == "nInitialDriveGears")
            .unwrap();
        assert_eq!(encode(gears, &[4.0]), None, "counts are never written");
    }

    static TEST_ORIG_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn unknown_entry_mask_bits_and_unreadable_entries_are_rejected() {
        for (name, hash, header, stride, mask, offset) in [
            ("fSuspensionRaise", SUSPENSION, 8, 0xF0, 0xD8, 0x9C),
            ("fTractionPeak", WHEELS, 0x1F8, 0x34, 4, 0x1C),
        ] {
            let (m, base, _) = car();
            block(&m, base, class(&m, 3, hash, 0x68));
            let fd = FIELDS.iter().find(|f| f.name == name).expect(name);
            let entries = 0x4_0000_0000usize;
            m.put(base + header, &entries.to_le_bytes());
            m.put(base + header + 8, &3u16.to_le_bytes());

            // Exact stride check at index 2 (2 * 0xF0 or 2 * 0x34).
            m.put(entries + mask, &0u32.to_le_bytes());
            m.put(entries + stride + mask, &0u32.to_le_bytes());
            m.put(entries + 2 * stride + mask, &4u32.to_le_bytes());
            m.put(entries + 2 * stride + offset, &9.5f32.to_le_bytes());
            assert_eq!(
                resolve_field(&m, IMG, COMP, fd, Some(2)),
                Some(entries + 2 * stride + offset)
            );

            // Unknown mask bits (outside 0..=3) must never select an entry.
            m.put(entries + mask, &0x11u32.to_le_bytes());
            assert_eq!(
                resolve_field(&m, IMG, COMP, fd, Some(0)),
                None,
                "unknown bit 4 + bit 0 must be rejected"
            );
            m.put(entries + mask, &0x10u32.to_le_bytes());
            assert_eq!(
                resolve_field(&m, IMG, COMP, fd, Some(2)),
                None,
                "unknown bit 4 anywhere in array must be rejected"
            );
            m.put(entries + mask, &0u32.to_le_bytes());

            // Resolved target field must itself be readable (4 bytes).
            m.0.borrow_mut().remove(&(entries + 2 * stride + offset));
            assert_eq!(
                resolve_field(&m, IMG, COMP, fd, Some(2)),
                None,
                "unreadable resolved entry field must be rejected"
            );

            // Unaligned field offset or offset past stride must be rejected.
            let unaligned = Field {
                offset: offset + 1,
                ..*fd
            };
            m.put(entries + 2 * stride + offset + 1, &1.0f32.to_le_bytes());
            assert_eq!(resolve_field(&m, IMG, COMP, &unaligned, Some(2)), None);
            let past_stride = Field {
                offset: stride - 2,
                ..*fd
            };
            assert_eq!(resolve_field(&m, IMG, COMP, &past_stride, Some(2)), None);
        }
    }

    #[test]
    fn vec3_write_preflights_all_words_before_mutating() {
        let _guard = TEST_ORIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = restore_with(&Fake::default());
        let (m, _, chassis) = car();
        let inertia = FIELDS
            .iter()
            .find(|f| f.name == "vecInertiaMultiplier")
            .unwrap();
        let words = encode(inertia, &[4.0, 5.0, 6.0]).unwrap();
        // Make word 1 unreadable while word 0 and word 2 are present.
        m.0.borrow_mut().remove(&(chassis + 0x34));
        assert!(!write_field(&m, &m, chassis + 0x30, &words));
        assert_eq!(
            m.f32(chassis + 0x30),
            Some(1.0),
            "word 0 must stay untouched when word 1 is unreadable"
        );
        assert_eq!(restore_with(&m), 0, "failed write must not record originals");
    }

    #[test]
    fn address_helpers_handle_usize_max_and_rollback_partial_vec3_writes() {
        let m = Fake::default();
        assert!(!block_is(&m, IMG, usize::MAX - 4, CHASSIS));
        assert_eq!(find_block(&m, IMG, usize::MAX - 4, CHASSIS), None);
        assert_eq!(read_field(&m, usize::MAX - 2, Kind::Vec3), None);

        struct FailOnSecond {
            mem: Fake,
            calls: RefCell<usize>,
        }
        impl MemWrite for FailOnSecond {
            fn write_u32(&self, at: usize, v: u32) -> bool {
                let mut c = self.calls.borrow_mut();
                *c += 1;
                if *c == 2 {
                    return false;
                }
                self.mem.write_u32(at, v)
            }
        }

        let _guard = TEST_ORIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = restore_with(&Fake::default());
        let (car_mem, _, chassis) = car();
        let inertia = FIELDS
            .iter()
            .find(|f| f.name == "vecInertiaMultiplier")
            .unwrap();
        let words = encode(inertia, &[4.0, 5.0, 6.0]).unwrap();
        let writer = FailOnSecond {
            mem: car_mem,
            calls: RefCell::new(0),
        };
        assert!(!write_field(&writer.mem, &writer, chassis + 0x30, &words));
        assert_eq!(
            writer.mem.f32(chassis + 0x30),
            Some(1.0),
            "partial Vec3 write must roll back word 0 when word 1 write fails"
        );
        assert_eq!(
            restore_with(&writer.mem),
            0,
            "rolled-back Vec3 write must not leave recorded originals"
        );
    }

    #[test]
    fn gated_fields_refuse_game_read_and_write() {
        for name in [
            "fLowSpeedTractionLossMult",
            "TyrePressure",
            "fTractionPeak",
            "fTractionSliding",
            "fSuspensionForceDistribution",
            "fSuspensionForceMaxScale",
            "fSuspensionCompDamp",
            "fSuspensionReboundDamp",
            "fSuspensionUpperLimit",
            "fSuspensionLowerLimit",
            "fSuspensionRaise",
            "fAntiRollBarForce",
            "fRollCentreHeight",
        ] {
            assert_eq!(game_read([1, 1], name), None, "{name} read must be gated");
            assert!(!game_write([1, 1], name, &[1.0]), "{name} write must be gated");
        }
    }

    #[test]
    fn only_confirmed_fields_reach_the_game() {
        for fd in FIELDS {
            assert_eq!(field(fd.name).is_some(), fd.live_checked, "{}", fd.name);
            assert!(fd.min < fd.max, "{}", fd.name);
        }
        assert!(
            field("fTractionCurveMax").is_none(),
            "not found in the game"
        );
        // The shared damage block and gear count are never written.
        for name in [
            "fWeaponDamageMult",
            "fCollisionDamageMult",
            "nInitialDriveGears",
        ] {
            assert!(
                !FIELDS.iter().find(|f| f.name == name).unwrap().writable,
                "{name}"
            );
        }
    }
}

//! Car condition sync: doors, tyres, windows, body/engine/petrol health, dirt and repairs.
//!
//! The driver's game reads its car a few times a second and sends what changed as a
//! [`VehicleExtendedDelta`] (`V3_VEHICLE_EXTENDED`). The server keeps the newest state and hands it
//! to every player who starts to see the car, so a late joiner sees the same dents. Every other
//! game compares its copy of the car with that state and puts on what differs.
//!
//! The decisions live here, as plain functions ([`observe`], [`plan`]) tested without the game.
//! The game client's `vehicle_condition` module reads and sets the car with natives.
//!
//! What can't be read: there is no known native that reads a car's dirt in this build, so dirt
//! travels only when a script sets it on the server, and a copy gets it with
//! `SET_VEHICLE_DIRT_LEVEL`.

use crate::vehicle_ext::{VehicleExtendedDelta, VehicleExtendedState, veh_status};

/// Doors, wheels and windows read and set, by index (bit `i` of each mask is index `i`).
pub const PART_SLOTS: i32 = 6;

/// How often the driver's game reads its own car.
pub const READ_INTERVAL_MS: u64 = 250;

/// The car the local player drove is still read this long after leaving the wheel, so a car
/// that blows up as its driver dies or bails out is told.
pub const AFTER_EXIT_READ_MS: u64 = 5_000;

/// How often a copy is compared with the wanted state when nothing new came in. Covers a copy
/// that was recreated, streamed back in, or changed by the local game on its own.
pub const RECHECK_INTERVAL_MS: u64 = 1_000;

/// Door changes are not put on a copy for this long after someone got in or out of it: the
/// enter and exit animations open and shut doors themselves.
pub const DOOR_HOLD_MS: u64 = 3_000;

/// Health moves by a hair from tick to tick (heat, small knocks). A change smaller than this
/// is not sent, and a copy this close is left alone.
pub const HEALTH_DEAD_BAND: f32 = 0.03;

/// A health at or above this counts as whole (for repairs).
pub const HEALTH_WHOLE: f32 = 0.99;

/// `SET_VEHICLE_DIRT_LEVEL` scale: the wire carries `0..=1`, the native takes `0..=15`.
/// Needs an in-game check on this build.
pub const DIRT_NATIVE_MAX: f32 = 15.0;

/// What one read of a car gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConditionSample {
    pub door_open_mask: u8,
    pub door_missing_mask: u8,
    pub tyre_burst_mask: u8,
    pub window_smash_mask: u8,
    pub body_health: f32,
    pub engine_health: f32,
    /// `None` when the native is not indexed in this build.
    pub petrol_health: Option<f32>,
    /// `None` when it can't be read.
    pub burnout: Option<bool>,
    /// Blown up (the game counts the car as dead).
    pub wrecked: bool,
}

impl Default for ConditionSample {
    fn default() -> Self {
        Self {
            door_open_mask: 0,
            door_missing_mask: 0,
            tyre_burst_mask: 0,
            window_smash_mask: 0,
            body_health: 1.0,
            engine_health: 1.0,
            petrol_health: Some(1.0),
            burnout: Some(false),
            wrecked: false,
        }
    }
}

/// Keeps `prev` unless `next` moved past the dead band, was repaired to whole, or hit zero.
fn banded(prev: f32, next: f32) -> f32 {
    let repaired = prev < HEALTH_WHOLE && next >= HEALTH_WHOLE;
    let crossed_zero = (prev <= 0.0) != (next <= 0.0);
    if repaired || crossed_zero || (next - prev).abs() >= HEALTH_DEAD_BAND {
        next
    } else {
        prev
    }
}

/// The driver's side: what to send for `sample`, given the state the server already has for the
/// car (`known`). Fields we don't read (dirt, plate, paint, siren, indicators) keep the server's
/// value, so a driver never undoes what a script set. `None`: nothing worth sending.
pub fn observe(
    known: &VehicleExtendedState,
    sample: &ConditionSample,
) -> Option<VehicleExtendedDelta> {
    let mut next = known.clone();
    next.door_open_mask = sample.door_open_mask & !sample.door_missing_mask;
    next.door_missing_mask = sample.door_missing_mask;
    next.tyre_burst_mask = sample.tyre_burst_mask;
    next.window_smash_mask = sample.window_smash_mask;
    next.body_health = banded(known.body_health, sample.body_health);
    next.engine_health = banded(known.engine_health, sample.engine_health);
    if let Some(petrol) = sample.petrol_health {
        next.petrol_health = banded(known.petrol_health, petrol);
    }
    if let Some(burnout) = sample.burnout {
        next.status = set_bit(next.status, veh_status::BURNOUT, burnout);
    }
    next.status = set_bit(next.status, veh_status::WRECKED, sample.wrecked);
    known.diff(&next)
}

fn set_bit(v: u8, bit: u8, on: bool) -> u8 {
    if on { v | bit } else { v & !bit }
}

/// One native call to put on a copy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConditionOp {
    /// The game's own repair: everything whole, shut and clean of damage.
    Fix,
    BodyHealth(f32),
    EngineHealth(f32),
    PetrolHealth(f32),
    BreakDoor(i32),
    OpenDoor(i32),
    ShutDoor(i32),
    BurstTyre(i32),
    RemoveWindow(i32),
    /// Wire scale `0..=1`.
    Dirt(f32),
    Burnout(bool),
    /// Blow the copy up, as its driver's car did. Loud when seen happen, quiet for a copy that
    /// was first seen as a wreck (the glue decides which).
    Explode,
}

/// True when the copy has damage the wanted state doesn't: only the game's repair takes damage
/// off, so the copy is fixed first and the wanted damage is put back on after.
pub fn needs_repair(have: &ConditionSample, want: &VehicleExtendedState) -> bool {
    let extra = (have.door_missing_mask & !want.door_missing_mask)
        | (have.tyre_burst_mask & !want.tyre_burst_mask)
        | (have.window_smash_mask & !want.window_smash_mask);
    if extra & slot_mask() != 0 {
        return true;
    }
    let want_whole = want.body_health >= HEALTH_WHOLE && want.engine_health >= HEALTH_WHOLE;
    let have_hurt = have.body_health < HEALTH_WHOLE - HEALTH_DEAD_BAND
        || have.engine_health < HEALTH_WHOLE - HEALTH_DEAD_BAND;
    want_whole && have_hurt
}

const fn slot_mask() -> u8 {
    ((1u16 << PART_SLOTS) - 1) as u8
}

/// The receiver's side: the calls that take a copy from `have` to `want`.
///
/// `doors_held`: someone got in or out lately, so open/shut is left to the animations.
/// `dirt_applied`: the dirt last put on this copy (`None`: never), since dirt can't be read back.
pub fn plan(
    have: &ConditionSample,
    want: &VehicleExtendedState,
    doors_held: bool,
    dirt_applied: Option<f32>,
) -> Vec<ConditionOp> {
    let mut ops = Vec::new();
    // A wreck is final: blow the copy up once and leave it.
    if have.wrecked {
        return ops;
    }
    if want.status & veh_status::WRECKED != 0 {
        ops.push(ConditionOp::Explode);
        return ops;
    }
    let mut have = *have;
    if needs_repair(&have, want) {
        ops.push(ConditionOp::Fix);
        have = ConditionSample::default();
    }
    if (want.body_health - have.body_health).abs() >= HEALTH_DEAD_BAND {
        ops.push(ConditionOp::BodyHealth(want.body_health));
    }
    if (want.engine_health - have.engine_health).abs() >= HEALTH_DEAD_BAND {
        ops.push(ConditionOp::EngineHealth(want.engine_health));
    }
    if let Some(petrol) = have.petrol_health
        && (want.petrol_health - petrol).abs() >= HEALTH_DEAD_BAND
    {
        ops.push(ConditionOp::PetrolHealth(want.petrol_health));
    }
    for i in 0..PART_SLOTS {
        let bit = 1u8 << i;
        let want_missing = want.door_missing_mask & bit != 0;
        let have_missing = have.door_missing_mask & bit != 0;
        if want_missing && !have_missing {
            ops.push(ConditionOp::BreakDoor(i));
        } else if !want_missing && !have_missing && !doors_held {
            let want_open = want.door_open_mask & bit != 0;
            let have_open = have.door_open_mask & bit != 0;
            if want_open && !have_open {
                ops.push(ConditionOp::OpenDoor(i));
            } else if !want_open && have_open {
                ops.push(ConditionOp::ShutDoor(i));
            }
        }
        if want.tyre_burst_mask & bit != 0 && have.tyre_burst_mask & bit == 0 {
            ops.push(ConditionOp::BurstTyre(i));
        }
        if want.window_smash_mask & bit != 0 && have.window_smash_mask & bit == 0 {
            ops.push(ConditionOp::RemoveWindow(i));
        }
    }
    let dirt_differs = dirt_applied.map_or(want.dirt_level > 0.0, |d| {
        (d - want.dirt_level).abs() >= 1.0 / 255.0
    });
    if dirt_differs || ops.first() == Some(&ConditionOp::Fix) && want.dirt_level > 0.0 {
        ops.push(ConditionOp::Dirt(want.dirt_level));
    }
    let want_burnout = want.status & veh_status::BURNOUT != 0;
    if have.burnout.is_some_and(|b| b != want_burnout) {
        ops.push(ConditionOp::Burnout(want_burnout));
    }
    ops
}

/// Per-car timing on the driver's side.
#[derive(Clone, Debug, Default)]
pub struct SenderClock {
    next_read_ms: u64,
}

impl SenderClock {
    /// True when the car is due for a read at `now_ms`; arms the next one.
    pub fn due(&mut self, now_ms: u64) -> bool {
        if now_ms < self.next_read_ms {
            return false;
        }
        self.next_read_ms = now_ms + READ_INTERVAL_MS;
        true
    }
}

/// Per-copy state on the receiving side.
#[derive(Clone, Debug, Default)]
pub struct CopyCondition {
    /// Which game object the copy is; a new one (recreated, streamed back in) starts over.
    pub copy_id: u64,
    /// The wanted state last put on the copy.
    pub applied: Option<VehicleExtendedState>,
    pub dirt_applied: Option<f32>,
    pub next_check_ms: u64,
    /// Occupants seen last time, to notice someone getting in or out.
    pub occupants_sig: u64,
    pub doors_held_until_ms: u64,
}

impl CopyCondition {
    /// Notes which game object the copy is. A different one forgets what was put on the old one.
    pub fn note_copy(&mut self, copy_id: u64) {
        if copy_id != self.copy_id {
            *self = Self {
                copy_id,
                occupants_sig: self.occupants_sig,
                doors_held_until_ms: self.doors_held_until_ms,
                ..Self::default()
            };
        }
    }

    /// Notes the copy's occupants; a change holds the doors for [`DOOR_HOLD_MS`].
    pub fn note_occupants(&mut self, sig: u64, now_ms: u64) {
        if sig != self.occupants_sig {
            self.occupants_sig = sig;
            self.doors_held_until_ms = now_ms + DOOR_HOLD_MS;
        }
    }

    pub fn doors_held(&self, now_ms: u64) -> bool {
        now_ms < self.doors_held_until_ms
    }

    /// True when the copy should be read and compared now: something new came in, or the
    /// periodic recheck is due.
    pub fn due(&mut self, want: &VehicleExtendedState, now_ms: u64) -> bool {
        let changed = self.applied.as_ref() != Some(want);
        if !changed && now_ms < self.next_check_ms {
            return false;
        }
        self.next_check_ms = now_ms + RECHECK_INTERVAL_MS;
        true
    }

    /// Records a finished pass.
    pub fn applied(&mut self, want: &VehicleExtendedState, ops: &[ConditionOp]) {
        self.applied = Some(want.clone());
        for op in ops {
            if let ConditionOp::Dirt(d) = op {
                self.dirt_applied = Some(*d);
            }
        }
    }
}

/// A stable signature of a car's occupants, for [`CopyCondition::note_occupants`].
pub fn occupants_signature(occupants: &[(i8, crate::PlayerId)]) -> u64 {
    let mut sig = 0xcbf2_9ce4_8422_2325u64;
    for &(seat, pid) in occupants {
        for b in [seat as u8 as u64, u64::from(pid.raw())] {
            sig ^= b;
            sig = sig.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    sig
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetEntityId;
    use crate::vehicle_ext::veh_ext_dirty;

    fn net() -> NetEntityId {
        NetEntityId(42)
    }

    fn whole() -> VehicleExtendedState {
        VehicleExtendedState::new(net())
    }

    #[test]
    fn an_untouched_car_sends_nothing() {
        assert!(observe(&whole(), &ConditionSample::default()).is_none());
    }

    #[test]
    fn health_wobble_inside_the_dead_band_is_not_sent() {
        let s = ConditionSample {
            body_health: 0.985,
            engine_health: 0.98,
            ..ConditionSample::default()
        };
        assert!(observe(&whole(), &s).is_none());
    }

    #[test]
    fn a_crash_sends_health_and_parts() {
        let s = ConditionSample {
            door_open_mask: 0b0000_0001,
            door_missing_mask: 0b0000_0010,
            tyre_burst_mask: 0b0000_0100,
            window_smash_mask: 0b0000_1000,
            body_health: 0.6,
            engine_health: 0.9,
            petrol_health: Some(1.0),
            burnout: Some(false),
            wrecked: false,
        };
        let d = observe(&whole(), &s).expect("damage is sent");
        assert_eq!(d.net_id, net());
        for bit in [
            veh_ext_dirty::BODY_HEALTH,
            veh_ext_dirty::ENGINE_HEALTH,
            veh_ext_dirty::DOOR_OPEN_MASK,
            veh_ext_dirty::DOOR_MISSING_MASK,
            veh_ext_dirty::TYRE_BURST_MASK,
            veh_ext_dirty::WINDOW_SMASH_MASK,
        ] {
            assert_ne!(d.dirty_mask & bit, 0, "bit {bit:#x}");
        }
        assert_eq!(d.dirty_mask & veh_ext_dirty::PETROL_HEALTH, 0);
        assert_eq!(d.dirty_mask & veh_ext_dirty::DIRT_LEVEL, 0);
    }

    #[test]
    fn the_driver_never_undoes_script_dirt_or_plate() {
        let mut known = whole();
        known.dirt_level = 0.8;
        known.plate = "ABC 123".to_owned();
        let s = ConditionSample {
            tyre_burst_mask: 1,
            ..ConditionSample::default()
        };
        let d = observe(&known, &s).expect("tyre is sent");
        assert_eq!(d.dirty_mask, veh_ext_dirty::TYRE_BURST_MASK);
    }

    #[test]
    fn small_damage_that_adds_up_is_sent_once_past_the_band() {
        let mut known = whole();
        let mut sent = 0;
        let mut h = 1.0f32;
        for _ in 0..20 {
            h -= 0.01;
            let s = ConditionSample {
                body_health: h,
                ..ConditionSample::default()
            };
            if let Some(d) = observe(&known, &s) {
                known.apply_delta(&d);
                sent += 1;
            }
        }
        assert!((known.body_health - h).abs() < HEALTH_DEAD_BAND);
        assert!((5..=8).contains(&sent), "sent {sent} times");
    }

    #[test]
    fn a_repair_is_sent_even_from_just_under_whole() {
        let mut known = whole();
        known.body_health = 0.97;
        let s = ConditionSample::default();
        let d = observe(&known, &s).expect("repair is sent");
        assert_ne!(d.dirty_mask & veh_ext_dirty::BODY_HEALTH, 0);
    }

    #[test]
    fn an_open_door_that_is_gone_counts_as_gone_only() {
        let s = ConditionSample {
            door_open_mask: 0b11,
            door_missing_mask: 0b10,
            ..ConditionSample::default()
        };
        let d = observe(&whole(), &s).unwrap();
        assert_eq!(d.door_open_mask, 0b01);
        assert_eq!(d.door_missing_mask, 0b10);
    }

    #[test]
    fn a_copy_gets_the_wanted_damage() {
        let mut want = whole();
        want.body_health = 0.5;
        want.door_missing_mask = 0b1;
        want.door_open_mask = 0b100;
        want.tyre_burst_mask = 0b10;
        want.window_smash_mask = 0b1000;
        let ops = plan(&ConditionSample::default(), &want, false, Some(0.0));
        assert_eq!(
            ops,
            vec![
                ConditionOp::BodyHealth(0.5),
                ConditionOp::BreakDoor(0),
                ConditionOp::BurstTyre(1),
                ConditionOp::OpenDoor(2),
                ConditionOp::RemoveWindow(3),
            ]
        );
    }

    #[test]
    fn a_repaired_car_is_fixed_on_every_copy() {
        let have = ConditionSample {
            door_missing_mask: 1,
            tyre_burst_mask: 2,
            body_health: 0.3,
            engine_health: 0.4,
            ..ConditionSample::default()
        };
        let ops = plan(&have, &whole(), false, Some(0.0));
        assert_eq!(ops, vec![ConditionOp::Fix]);
    }

    #[test]
    fn a_partial_repair_fixes_then_puts_the_rest_back() {
        let have = ConditionSample {
            tyre_burst_mask: 0b11,
            body_health: 0.4,
            ..ConditionSample::default()
        };
        let mut want = whole();
        want.tyre_burst_mask = 0b01;
        want.body_health = 0.4;
        let ops = plan(&have, &want, false, Some(0.0));
        assert_eq!(
            ops,
            vec![
                ConditionOp::Fix,
                ConditionOp::BodyHealth(0.4),
                ConditionOp::BurstTyre(0)
            ]
        );
    }

    #[test]
    fn a_copy_already_matching_needs_nothing() {
        let mut want = whole();
        want.body_health = 0.5;
        want.tyre_burst_mask = 1;
        let have = ConditionSample {
            body_health: 0.51,
            tyre_burst_mask: 1,
            ..ConditionSample::default()
        };
        assert!(plan(&have, &want, false, Some(0.0)).is_empty());
    }

    #[test]
    fn doors_are_left_to_the_animation_while_someone_gets_in() {
        let mut want = whole();
        want.door_open_mask = 0b1;
        let have = ConditionSample {
            door_open_mask: 0b10,
            ..ConditionSample::default()
        };
        assert!(plan(&have, &want, true, Some(0.0)).is_empty());
        assert_eq!(
            plan(&have, &want, false, Some(0.0)),
            vec![ConditionOp::OpenDoor(0), ConditionOp::ShutDoor(1)]
        );
    }

    #[test]
    fn a_door_torn_off_is_still_torn_off_while_held() {
        let mut want = whole();
        want.door_missing_mask = 0b1;
        assert_eq!(
            plan(&ConditionSample::default(), &want, true, Some(0.0)),
            vec![ConditionOp::BreakDoor(0)]
        );
    }

    #[test]
    fn dirt_is_put_on_once_and_again_after_a_fix() {
        let mut want = whole();
        want.dirt_level = 0.5;
        let ops = plan(&ConditionSample::default(), &want, false, None);
        assert_eq!(ops, vec![ConditionOp::Dirt(0.5)]);
        assert!(plan(&ConditionSample::default(), &want, false, Some(0.5)).is_empty());
        let hurt = ConditionSample {
            tyre_burst_mask: 1,
            ..ConditionSample::default()
        };
        assert_eq!(
            plan(&hurt, &want, false, Some(0.5)),
            vec![ConditionOp::Fix, ConditionOp::Dirt(0.5)]
        );
    }

    #[test]
    fn a_clean_car_never_gets_a_dirt_call() {
        assert!(plan(&ConditionSample::default(), &whole(), false, None).is_empty());
    }

    #[test]
    fn petrol_is_left_alone_when_it_cannot_be_read() {
        let mut want = whole();
        want.petrol_health = 0.2;
        let have = ConditionSample {
            petrol_health: None,
            ..ConditionSample::default()
        };
        assert!(plan(&have, &want, false, Some(0.0)).is_empty());
    }

    #[test]
    fn sender_reads_four_times_a_second() {
        let mut c = SenderClock::default();
        let reads = (0..1000).step_by(10).filter(|&t| c.due(t)).count();
        assert_eq!(reads, 4);
    }

    #[test]
    fn a_copy_is_checked_on_news_and_once_a_second_otherwise() {
        let mut c = CopyCondition::default();
        let want = whole();
        assert!(c.due(&want, 0));
        c.applied(&want, &[]);
        assert!(!c.due(&want, 500));
        assert!(c.due(&want, 1000));
        let mut hurt = whole();
        hurt.tyre_burst_mask = 1;
        assert!(c.due(&hurt, 1100));
    }

    #[test]
    fn a_recreated_copy_gets_everything_again() {
        let mut c = CopyCondition::default();
        c.note_copy(7);
        let mut want = whole();
        want.dirt_level = 0.4;
        assert!(c.due(&want, 0));
        c.applied(&want, &[ConditionOp::Dirt(0.4)]);
        assert!(!c.due(&want, 10));
        c.note_copy(8);
        assert!(c.due(&want, 20));
        assert_eq!(c.dirt_applied, None);
    }

    #[test]
    fn a_wreck_and_a_burnout_are_sent() {
        let s = ConditionSample {
            burnout: Some(true),
            ..ConditionSample::default()
        };
        let d = observe(&whole(), &s).unwrap();
        assert_eq!(d.dirty_mask, veh_ext_dirty::STATUS);
        assert_eq!(d.status, veh_status::BURNOUT);
        let s = ConditionSample {
            wrecked: true,
            burnout: None,
            ..ConditionSample::default()
        };
        let mut known = whole();
        known.status = veh_status::BURNOUT;
        let d = observe(&known, &s).unwrap();
        assert_eq!(d.status, veh_status::BURNOUT | veh_status::WRECKED);
    }

    #[test]
    fn a_wrecked_car_blows_up_its_copies_once() {
        let mut want = whole();
        want.status = veh_status::WRECKED;
        want.tyre_burst_mask = 0b1111;
        assert_eq!(
            plan(&ConditionSample::default(), &want, false, Some(0.0)),
            vec![ConditionOp::Explode]
        );
        let gone = ConditionSample {
            wrecked: true,
            body_health: 0.0,
            ..ConditionSample::default()
        };
        assert!(plan(&gone, &want, false, Some(0.0)).is_empty());
        assert!(plan(&gone, &whole(), false, Some(0.0)).is_empty());
    }

    #[test]
    fn a_copy_does_the_burnout_its_driver_does() {
        let mut want = whole();
        want.status = veh_status::BURNOUT;
        assert_eq!(
            plan(&ConditionSample::default(), &want, false, Some(0.0)),
            vec![ConditionOp::Burnout(true)]
        );
        let spinning = ConditionSample {
            burnout: Some(true),
            ..ConditionSample::default()
        };
        assert_eq!(
            plan(&spinning, &whole(), false, Some(0.0)),
            vec![ConditionOp::Burnout(false)]
        );
        let unknown = ConditionSample {
            burnout: None,
            ..ConditionSample::default()
        };
        assert!(plan(&unknown, &want, false, Some(0.0)).is_empty());
    }

    #[test]
    fn someone_getting_in_holds_the_doors_for_three_seconds() {
        let mut c = CopyCondition::default();
        let alone = occupants_signature(&[(0, crate::PlayerId(1))]);
        let two = occupants_signature(&[(0, crate::PlayerId(1)), (1, crate::PlayerId(2))]);
        c.note_occupants(alone, 0);
        c.note_occupants(alone, 5_000);
        assert!(!c.doors_held(5_000));
        c.note_occupants(two, 6_000);
        assert!(c.doors_held(8_999));
        assert!(!c.doors_held(9_000));
    }
}

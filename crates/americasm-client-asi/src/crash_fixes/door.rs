//! Checks at the door: script-driven native calls the engine would crash on are refused with a
//! script error before the native runs (`native_table::invoke_checked` calls [`check`]).
//!
//! Only natives with a known crash are checked, and a call whose arguments don't have the shape
//! the check expects is passed through unchanged, so nothing that works today is refused.

use std::sync::atomic::{AtomicU64, Ordering};

use americasm_script_lua::NativeArg;

use crate::native_hashes::{GET_VEHICLE_MAX_PASSENGERS, SET_PED_INTO_VEHICLE};

static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Calls refused at the door since the client started.
pub fn refused_count() -> u64 {
    REFUSED.load(Ordering::Relaxed)
}

/// `true` when [`check`] looks at calls to `hash`.
pub fn checks(hash: u64) -> bool {
    hash == SET_PED_INTO_VEHICLE
}

/// Decides a script's call to `hash` with `args`. `ask` calls another native (hash, args) and
/// returns its first return slot; it is only used for natives [`checks`] covers.
pub fn check(
    hash: u64,
    args: &[NativeArg],
    ask: &mut dyn FnMut(u64, &[NativeArg]) -> Option<u64>,
) -> Result<(), String> {
    if !checks(hash) {
        return Ok(());
    }
    let verdict = match args {
        [
            NativeArg::Handle(_),
            NativeArg::Handle(veh),
            NativeArg::Int(seat),
        ] => {
            let max = ask(GET_VEHICLE_MAX_PASSENGERS, &[NativeArg::Handle(*veh)])
                .map(|v| i64::from(v as u32 as i32));
            // The handler reads the seat as a 32-bit int: judge the number it will see.
            super::seat_index::seat_verdict(i64::from(*seat as u32 as i32), max)
        }
        _ => Ok(()),
    };
    if verdict.is_err() {
        REFUSED.fetch_add(1, Ordering::Relaxed);
    }
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    const PED: NativeArg = NativeArg::Handle([1, 2]);
    const CAR: NativeArg = NativeArg::Handle([3, 4]);

    #[test]
    fn seat_calls_are_checked_against_the_car() {
        let mut asked = Vec::new();
        let mut ask = |h: u64, a: &[NativeArg]| {
            asked.push((h, a.to_vec()));
            Some(3u64)
        };
        assert!(
            check(
                SET_PED_INTO_VEHICLE,
                &[PED, CAR, NativeArg::Int(2)],
                &mut ask
            )
            .is_ok()
        );
        let e = check(
            SET_PED_INTO_VEHICLE,
            &[PED, CAR, NativeArg::Int(3)],
            &mut ask,
        )
        .unwrap_err();
        assert!(e.contains("seat 3"), "{e}");
        assert_eq!(asked[0], (GET_VEHICLE_MAX_PASSENGERS, vec![CAR]));
        assert!(refused_count() >= 1);
    }

    #[test]
    fn other_calls_and_other_shapes_pass_untouched() {
        let mut ask = |_: u64, _: &[NativeArg]| -> Option<u64> { panic!("must not ask") };
        assert!(check(0x1234, &[NativeArg::Int(99)], &mut ask).is_ok());
        // Handles passed as plain integers: not the shape the check knows, so not refused.
        assert!(
            check(
                SET_PED_INTO_VEHICLE,
                &[NativeArg::Int(1), NativeArg::Int(2), NativeArg::Int(99)],
                &mut ask
            )
            .is_ok()
        );
    }

    #[test]
    fn a_car_that_cant_be_asked_gets_the_largest_cars_seats() {
        let mut ask = |_: u64, _: &[NativeArg]| None;
        assert!(
            check(
                SET_PED_INTO_VEHICLE,
                &[PED, CAR, NativeArg::Int(14)],
                &mut ask
            )
            .is_ok()
        );
        assert!(
            check(
                SET_PED_INTO_VEHICLE,
                &[PED, CAR, NativeArg::Int(15)],
                &mut ask
            )
            .is_err()
        );
        // -1 passed as an unsigned 32-bit number is still the driver's seat to the game.
        assert!(
            check(
                SET_PED_INTO_VEHICLE,
                &[PED, CAR, NativeArg::Int(0xFFFF_FFFF)],
                &mut ask
            )
            .is_ok()
        );
    }
}

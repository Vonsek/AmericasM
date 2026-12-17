//! A script seating a ped in a seat the car doesn't have.
//!
//! `SET_PED_INTO_VEHICLE` indexes the car's seat array with the script's number without a
//! bounds check, so a seat past the car's last one (or a negative number other than the two
//! the game knows) reads outside the array. The client's own seat code already checks this
//! (`world_sync::engine_warp_ped_into_vehicle_seat_validated`); this applies the same check to
//! script calls at the door, before the native runs.
//!
//! Seats as the native counts them: `-2` = any free seat, `-1` = driver, `0..` = passengers.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "seat-index",
    issue: "-",
    signature: "title-<build>+<SET_PED_INTO_VEHICLE handler> (ACCESS_VIOLATION reading past the seat array)",
    summary: "A script seats a ped in a seat number the car doesn't have.",
    reproduce: "From a client script: SetPedIntoVehicle(PlayerPedId(), car, 40).",
    engine_site: "native handler SET_PED_INTO_VEHICLE 0x61E3F9C208A4F29D",
    fix: "crash_fixes::seat_index::seat_verdict (called from crash_fixes::door::check)",
    test: "crash_fixes::seat_index::tests::seat_numbers_outside_the_car_are_refused",
};

/// Seats a car can have at most, driver included (`world_sync::vehicle_seats::VEH_SEAT_COUNT`).
pub const MAX_SEATS: i64 = 16;
/// "Any free seat".
pub const ANY_FREE_SEAT: i64 = -2;
/// The driver's seat.
pub const DRIVER_SEAT: i64 = -1;

/// Decides a seat number for a car with `max_passengers` passenger seats (`None` when the car
/// couldn't be asked; then only the largest car's seats are allowed).
pub fn seat_verdict(seat: i64, max_passengers: Option<i64>) -> Result<(), String> {
    if seat == ANY_FREE_SEAT || seat == DRIVER_SEAT {
        return Ok(());
    }
    let limit = max_passengers
        .filter(|n| (0..MAX_SEATS).contains(n))
        .unwrap_or(MAX_SEATS - 1);
    if (0..limit).contains(&seat) {
        return Ok(());
    }
    Err(format!(
        "SetPedIntoVehicle: seat {seat} doesn't exist on this vehicle (use -1 for the driver, \
         0 to {} for passengers, -2 for any free seat)",
        limit - 1
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_numbers_outside_the_car_are_refused() {
        // The two special seats always pass.
        assert!(seat_verdict(-2, Some(0)).is_ok());
        assert!(seat_verdict(-1, Some(0)).is_ok());
        // A 4-seat car: three passenger seats 0..=2.
        for s in 0..3 {
            assert!(seat_verdict(s, Some(3)).is_ok(), "seat {s}");
        }
        let e = seat_verdict(3, Some(3)).unwrap_err();
        assert!(e.contains("seat 3") && e.contains("0 to 2"), "{e}");
        assert!(seat_verdict(40, Some(3)).is_err());
        assert!(seat_verdict(-3, Some(3)).is_err());
        assert!(seat_verdict(i64::MIN, None).is_err());
        assert!(seat_verdict(i64::from(u32::MAX), None).is_err());
        // Unknown car: the largest car's seats.
        assert!(seat_verdict(14, None).is_ok());
        assert!(seat_verdict(15, None).is_err());
        // A nonsense passenger count from the game is ignored, not trusted.
        assert!(seat_verdict(14, Some(-1)).is_ok());
        assert!(seat_verdict(15, Some(99)).is_err());
    }
}

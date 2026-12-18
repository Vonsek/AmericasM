//! #214: the gear-count native on a car nobody has driven yet.
//!
//! `GET_NUM_AVAILABLE_VEHICLE_GEARS` and `SET_VEHICLE_MAXIMUM_AND_MINIMUM_GEAR` read the car's
//! gearbox without checking that it has one. A car that was just made has no active gearbox, so
//! a script asking for its gears crashed the game. The door check (`vehicle_gearbox`) answers
//! 0 for such a car and refuses the call when the gearbox can't be looked up on this build.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "gearbox-natives",
    issue: "#214",
    signature: "title-<build>+<gear native handler> (ACCESS_VIOLATION reading the gearbox of a new car)",
    summary: "A script asks a new car (no active gearbox yet) for its gear count.",
    reproduce: "Spawn a car with a client script and call GetVehicleNumberOfGears (0x5480F51BCA4DD119) before anyone drives it.",
    engine_site: "native handlers 0x5480F51BCA4DD119 and 0xAD1695F626AD9EE8; gearbox lookup vehicle_gearbox::with_gearbox",
    fix: "vehicle_gearbox::check_gear_native (called from native_table::invoke_checked)",
    test: "vehicle_gearbox::tests::gearbox_natives_wait_for_a_gearbox",
};

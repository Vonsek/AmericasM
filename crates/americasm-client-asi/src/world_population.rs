//! Ambient traffic and pedestrians, as the server owner and the server's scripts set them.
//!
//! Three inputs decide how full the streets are on this client:
//! - `traffic_density` and `ped_density` in the server's `[world]` (replicated as the global
//!   convars `world_traffic_density` / `world_ped_density`, 0.0..=1.0, default 1.0);
//! - the routing bucket's population override (`SetInstancePopulation`, FiveM's
//!   `SetRoutingBucketPopulationEnabled`), which arrives in the bucket's [`WorldEnvState`]:
//!   when `server_controls_population` is set, `population_density` scales both values.
//!
//! The game's "this frame" density natives forget their value after one frame, so the values are
//! set again on every script tick. At full density nothing is called, so a client script's own
//! `Set*DensityMultiplierThisFrame` calls are left alone.

use americasm_proto::WorldEnvState;

/// `SET_PED_DENSITY_MULTIPLIER_THIS_FRAME`
pub const SET_PED_DENSITY: u64 = 0x20E1_0293_D13A_DD21;
/// `SET_AMBIENT_PED_DENSITY_MULTIPLIER_THIS_FRAME`
pub const SET_AMBIENT_PED_DENSITY: u64 = 0x1DF5_91DA_54F2_AAC0;
/// `SET_SCENARIO_PED_DENSITY_MULTIPLIER_THIS_FRAME`
pub const SET_SCENARIO_PED_DENSITY: u64 = 0x5E3F_C767_85AA_9EBC;
/// `SET_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME`
pub const SET_VEHICLE_DENSITY: u64 = 0x03D8_4ECC_9F9C_8B14;
/// `SET_RANDOM_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME`
pub const SET_RANDOM_VEHICLE_DENSITY: u64 = 0x6F1E_15F3_E06E_2BBB;
/// `SET_PARKED_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME`
pub const SET_PARKED_VEHICLE_DENSITY: u64 = 0xC729_E2B5_0120_5689;

/// Natives that take the pedestrian value.
pub const PED_NATIVES: [u64; 3] = [
    SET_PED_DENSITY,
    SET_AMBIENT_PED_DENSITY,
    SET_SCENARIO_PED_DENSITY,
];
/// Natives that take the traffic value.
pub const VEHICLE_NATIVES: [u64; 3] = [
    SET_VEHICLE_DENSITY,
    SET_RANDOM_VEHICLE_DENSITY,
    SET_PARKED_VEHICLE_DENSITY,
];

/// Global convar carrying `[world] traffic_density`.
pub const CONVAR_TRAFFIC: &str = "__convar:world_traffic_density";
/// Global convar carrying `[world] ped_density`.
pub const CONVAR_PEDS: &str = "__convar:world_ped_density";

/// The densities to hold this frame; `None` leaves that group to the game (and to scripts).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Densities {
    pub peds: Option<f32>,
    pub traffic: Option<f32>,
}

impl Densities {
    pub fn is_empty(&self) -> bool {
        self.peds.is_none() && self.traffic.is_none()
    }
}

/// Reads a density convar: a number in 0.0..=1.0, anything else counts as full (1.0).
pub fn parse_density(value: Option<&str>) -> f32 {
    value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map_or(1.0, |v| v.clamp(0.0, 1.0))
}

/// What to hold this frame, from the server's two convars and the bucket's environment.
pub fn densities(traffic_convar: f32, peds_convar: f32, env: &WorldEnvState) -> Densities {
    let bucket = if env.server_controls_population && env.population_density.is_finite() {
        env.population_density.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let hold = |v: f32| {
        let v = (v * bucket).clamp(0.0, 1.0);
        // Full density is the game's own default: no call, so scripts keep the say.
        (v < 0.999).then_some(v)
    };
    Densities {
        peds: hold(peds_convar),
        traffic: hold(traffic_convar),
    }
}

/// The native calls for `d`, as `(hash, value)`.
pub fn calls(d: Densities) -> impl Iterator<Item = (u64, f32)> {
    let peds = d.peds.into_iter().flat_map(|v| PED_NATIVES.map(|h| (h, v)));
    let cars = d
        .traffic
        .into_iter()
        .flat_map(|v| VEHICLE_NATIVES.map(|h| (h, v)));
    peds.chain(cars)
}

/// Remembers what was last logged, so a game run shows each change once.
#[derive(Debug, Default)]
pub struct PopulationLog {
    last: Option<Densities>,
    failed_once: bool,
}

impl PopulationLog {
    /// Returns a log line when `d` differs from the last one seen.
    pub fn change(&mut self, d: Densities) -> Option<String> {
        if self.last == Some(d) {
            return None;
        }
        self.last = Some(d);
        let show = |v: Option<f32>| v.map_or_else(|| "game".to_owned(), |v| format!("{v:.2}"));
        Some(format!("peds={} traffic={}", show(d.peds), show(d.traffic)))
    }

    /// Returns `true` the first time a call fails (so the failure is logged once, not per frame).
    pub fn first_failure(&mut self) -> bool {
        !std::mem::replace(&mut self.failed_once, true)
    }
}

/// Sets this frame's densities. Must run inside the active script tick (natives refuse otherwise).
pub fn apply(d: Densities, log: &mut PopulationLog) {
    if let Some(line) = log.change(d) {
        crate::diag_log::log("world_population", &line);
    }
    for (hash, value) in calls(d) {
        // The value twice: the scenario native may take separate interior/exterior values, and a
        // one-value native ignores the second slot.
        let args = [
            americasm_script_lua::NativeArg::Float(value),
            americasm_script_lua::NativeArg::Float(value),
        ];
        if let Err(e) = crate::native_table::invoke(hash, &args, false, 0)
            && log.first_failure()
        {
            crate::diag_log::log(
                "world_population_failed",
                &format!("native=0x{hash:016x} err={e}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(controls: bool, density: f32) -> WorldEnvState {
        WorldEnvState {
            server_controls_population: controls,
            population_density: density,
            ..WorldEnvState::default()
        }
    }

    #[test]
    fn full_density_calls_nothing() {
        let d = densities(1.0, 1.0, &WorldEnvState::default());
        assert!(d.is_empty());
        assert_eq!(calls(d).count(), 0);
    }

    #[test]
    fn server_world_values_hold_each_group() {
        let d = densities(0.25, 1.0, &WorldEnvState::default());
        assert_eq!(d.traffic, Some(0.25));
        assert_eq!(d.peds, None);
        let c: Vec<_> = calls(d).collect();
        assert_eq!(c.len(), 3);
        assert!(
            c.iter()
                .all(|(h, v)| VEHICLE_NATIVES.contains(h) && *v == 0.25)
        );
    }

    #[test]
    fn bucket_off_empties_both_groups() {
        let d = densities(1.0, 1.0, &env(true, 0.0));
        assert_eq!(
            d,
            Densities {
                peds: Some(0.0),
                traffic: Some(0.0)
            }
        );
        assert_eq!(calls(d).count(), 6);
    }

    #[test]
    fn bucket_density_scales_the_server_values() {
        let d = densities(0.5, 0.8, &env(true, 0.5));
        assert_eq!(d.traffic, Some(0.25));
        assert!((d.peds.unwrap() - 0.4).abs() < 1e-6);
    }

    #[test]
    fn bucket_flag_off_ignores_its_density() {
        assert!(densities(1.0, 1.0, &env(false, 0.0)).is_empty());
    }

    #[test]
    fn bad_values_are_clamped_or_full() {
        assert_eq!(parse_density(None), 1.0);
        assert_eq!(parse_density(Some("abc")), 1.0);
        assert_eq!(parse_density(Some("NaN")), 1.0);
        assert_eq!(parse_density(Some(" 0.30 ")), 0.3);
        assert_eq!(parse_density(Some("7")), 1.0);
        assert_eq!(parse_density(Some("-1")), 0.0);
        let d = densities(1.0, 1.0, &env(true, f32::NAN));
        assert!(d.is_empty());
        let d = densities(1.0, 1.0, &env(true, 2.0));
        assert!(d.is_empty());
    }

    #[test]
    fn log_shows_each_change_once() {
        let mut log = PopulationLog::default();
        let d = densities(0.0, 1.0, &WorldEnvState::default());
        assert_eq!(log.change(d).as_deref(), Some("peds=game traffic=0.00"));
        assert_eq!(log.change(d), None);
        assert!(log.change(Densities::default()).is_some());
        assert!(log.first_failure());
        assert!(!log.first_failure());
    }
}

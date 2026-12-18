//! Test probe for the game's own ability modes: highlight mode (both sticks: loot and doors
//! glow) and focus mode. Off unless one of its two variables is set.
//!
//! The game keeps two abilities per player ped, numbered 0 and 1, and a handful of natives read
//! and change them (enabled, active, amount, disable, activate, charge). This probe logs those
//! readings and runs a list of steps, so one game run shows what a press does and which call
//! makes a mode work.
//!
//! `AMERICASM_ABILITY_PROBE` (multiplayer): `1` runs [`DEFAULT_STEPS`], anything else is a step
//! list of its own. Steps are separated by `;`:
//!
//! - `wait:MS` waits.
//! - `waitveh:MS` waits until the player sits in a vehicle, that long at most.
//! - `state` logs one reading.
//! - `watch:MS` logs a reading each time it changes, for that long.
//! - `watchon:MS` does the same without starting a new span for `expect` and `never`, so one
//!   verdict can cover several presses.
//! - `pad:BUTTONS:MS` holds pad buttons down inside the game for that long without waiting for
//!   it, so a `watch` after it sees the press. Buttons are joined by `+`: `ls`, `rs`, `a`, `b`,
//!   `x`, `y`, `lb`, `rb`, `lt`, `rt`, `up`, `down`, `left`, `right`, `view`, `menu`, or a hex
//!   mask.
//! - `key:KEY:MS` reports a keyboard key down to the host's key polls for that long, also
//!   without waiting: a letter, a digit or a `0x` virtual key code. What the host turns it into
//!   shows as `pad=` in the readings.
//! - `n:NATIVE:ARGS>RET` calls a native: a name from [`NATIVE_NAMES`] or a hex hash, arguments
//!   separated by `,` (`p` the player's ped, `v` the vehicle the player sits in, `i5` an int,
//!   `f1.5` a float, `b1` a bool, `hABCD` a hash), and what it returns (`i`, `f`, `b`; nothing
//!   when left out).
//! - `hud:PARTS` changes which of the game's HUD parts the client keeps hidden, as the F8
//!   `hudhide` command does: `off` for none, `wheel` for the usual ones, or part ids.
//! - `mark:TEXT` logs the text, to line a screenshot up with the log.
//! - `expect:FIELD=0|1` logs `PASS` or `FAIL`: whether `enabled0`, `enabled1`, `active0`,
//!   `active1` or `focusing` had that value at any reading of the last `watch` (or at the last
//!   `state`). This is what a scripted check of a server switch ends with.
//! - `never:FIELD=0|1` is the opposite: `PASS` when no reading in that span had the value.
//! - `pace:PERCENT` logs `PASS` or `FAIL`: whether the game's own clock ran at that share of
//!   real time or more through the last `watch` or `watchon`. Each of those ends with a line
//!   `pace game_ms=.. wall_ms=.. percent=.. ticks=.. frames=.. stopped=.. threads=.. refused=..
//!   scale_min=..`: client ticks and game frames in the watch, game script runs the script
//!   filter stopped, script threads the game asked for and how many were refused, and the
//!   lowest time scale seen. A `stopped_by` line after it names the scripts stopped so far.
//!   Slow motion, a drop in frame rate and scripts started over and over all show there.
//!
//! `AMERICASM_ABILITY_PROBE=highlight-on` runs [`HIGHLIGHT_ON_STEPS`], the scripted check that
//! highlight mode answers both sticks; `highlight-off` runs [`HIGHLIGHT_OFF_STEPS`], the check
//! that a server with `disable_highlight_mode = true` keeps it off.
//!
//! `AMERICASM_ABILITY_PROBE=car` runs [`CAR_STEPS`]: the headlight and radio wheel buttons, by
//! pad and by key, then the lights set by a call. A reading in a vehicle ends with `lights=`,
//! the raw flags of the car's lights. `all` runs [`DEFAULT_STEPS`] and then [`CAR_STEPS`].
//!
//! `AMERICASM_ABILITY_TRACE=1` (multiplayer, with the probe on): logs each different call the
//! game's own scripts make to the natives in [`TRACED`], as the singleplayer probe does. In
//! place of `1`, and in `AMERICASM_SP_TRACE`, a comma separated list adds natives: `car` for
//! [`CAR_TRACED`], or hex hashes (see [`trace_list`]).
//!
//! `AMERICASM_SP_PROBE=<file>` (singleplayer, where the rest of the client stays off): writes to
//! that file each game script the first time it runs, a reading each time it changes, and each
//! different call the game's own scripts make to the natives in [`TRACED`] (more with
//! `AMERICASM_SP_TRACE=<hash>,<hash>`), so the same presses can be compared with a game in which
//! the modes work.
//!
//! The word `all` in `AMERICASM_SP_TRACE` also hooks every other native the game has, and logs
//! each native a game script calls for the first time once the first
//! `AMERICASM_SP_TRACE_QUIET` seconds (default 90) are over. Stand somewhere quiet for that
//! long, then do the one thing to find out about (buying food, say): the lines after it are the
//! calls that thing made and nothing before it did.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::native_invoker::{NativeCallArgs, NativeCallContext, NativeGuid};

pub const IS_SPECIAL_ABILITY_ENABLED: u64 = 0xA062_B76B_2193_7A68;
pub const IS_SPECIAL_ABILITY_ACTIVE: u64 = 0x8256_9A0F_4E9D_DC34;
pub const GET_SPECIAL_ABILITY_AMOUNT: u64 = 0xCB46_5154_10D6_6217;
pub const SPECIAL_ABILITY_SET_DISABLED: u64 = 0x10FE_878A_519C_8447;
pub const SPECIAL_ABILITY_SET_ACTIVATE: u64 = 0xD4EA_5753_445E_BFF9;
pub const CHARGE_SPECIAL_ABILITY: u64 = 0x8C63_A232_9E25_363C;
pub const RESET_SPECIAL_ABILITY: u64 = 0x5C6F_8422_C801_AE63;
pub const FILL_SPECIAL_ABILITY_PART: u64 = 0xFBAE_C255_4BC0_3245;
pub const SET_SPECIAL_ABILITY_TYPE: u64 = 0x5FA5_23DC_FF45_CCC2;
pub const IS_PLAYER_FREE_FOCUSING: u64 = 0xF8F7_1B7D_E5AE_4019;
pub const MODIFY_INFINITE_TRAIL_VISION: u64 = 0x4FA3_C27C_D75E_C409;
/// The game's clock in milliseconds. It runs slower in slow motion.
pub const GET_GAME_TIMER: u64 = 0x582C_0998_B098_1713;
/// The number of frames the game has drawn.
pub const GET_FRAME_COUNT: u64 = 0x030E_FF3E_8820_56A7;

/// Short names a step list can use in place of a hash.
pub const NATIVE_NAMES: &[(&str, u64)] = &[
    ("enabled", IS_SPECIAL_ABILITY_ENABLED),
    ("active", IS_SPECIAL_ABILITY_ACTIVE),
    ("amount", GET_SPECIAL_ABILITY_AMOUNT),
    ("disabled", SPECIAL_ABILITY_SET_DISABLED),
    ("activate", SPECIAL_ABILITY_SET_ACTIVATE),
    ("charge", CHARGE_SPECIAL_ABILITY),
    ("reset", RESET_SPECIAL_ABILITY),
    ("fill", FILL_SPECIAL_ABILITY_PART),
    ("type", SET_SPECIAL_ABILITY_TYPE),
    ("focusing", IS_PLAYER_FREE_FOCUSING),
    ("trail", MODIFY_INFINITE_TRAIL_VISION),
    ("lights", SET_VEHICLE_LIGHTS),
    ("fullbeam", SET_VEHICLE_FULLBEAM),
];

/// The steps `AMERICASM_ABILITY_PROBE=1` runs: both sticks as the game stands, again with both
/// abilities enabled and charged, and again later, once the game's own scripts have had time
/// to start; then ability 1 started by a call, called again and disabled, ability 0 started by
/// a call, and 15 seconds in which keys pressed from outside show up as pad buttons.
pub const DEFAULT_STEPS: &str = "wait:8000;state;\
mark:sticks as is;pad:ls+rs:1500;watch:4000;\
n:disabled:p,i0,b0;n:disabled:p,i1,b0;state;\
n:charge:p,i0,f20,b1,b0;n:charge:p,i1,f20,b1,b0;state;\
mark:sticks after enable and charge;pad:ls+rs:1500;watch:4000;\
wait:15000;\
mark:sticks late;pad:ls+rs:1500;watch:4000;\
mark:sticks tap;pad:ls+rs:250;watch:4000;\
mark:activate 1;n:activate:p,i1;watch:5000;\
mark:activate 1 again;n:activate:p,i1;watch:5000;\
mark:disable 1;n:disabled:p,i1,b1;watch:4000;n:disabled:p,i1,b0;\
mark:activate 0;n:activate:p,i0;watch:5000;\
mark:keys by hand now;watch:15000;\
mark:done;state";

pub const SET_VEHICLE_LIGHTS: u64 = 0x6AD3_5182_9D60_F5F1;
pub const SET_VEHICLE_FULLBEAM: u64 = 0x9408_EC23_8C9C_66B2;

/// A wait that gives the game's story script time to hand the abilities out and start reading
/// the buttons, a five second measure of the game's clock with nothing going on, then three
/// short presses of both sticks, each watched for four seconds, as one span.
macro_rules! highlight_presses {
    () => {
        "wait:30000;mark:clock at rest;watch:5000;pace:90;\
mark:sticks tap 1;pad:ls+rs:250;watch:4000;\
mark:sticks tap 2;pad:ls+rs:250;watchon:4000;\
mark:sticks tap 3;pad:ls+rs:120;watchon:4000;"
    };
}

/// The scripted check of highlight mode with the server's defaults: a press of both sticks
/// turns ability 1 on, and with the ability held on for six seconds the game's clock keeps
/// running at full speed (no slow motion in multiplayer). It ends with the ability off.
pub const HIGHLIGHT_ON_STEPS: &str = concat!(
    highlight_presses!(),
    "expect:active1=1;\
mark:held on;n:activate:p,i1;watch:6000;expect:active1=1;pace:90;\
n:disabled:p,i1,b1;wait:500;n:disabled:p,i1,b0;mark:done"
);

/// The scripted check of `disable_highlight_mode = true`: no press of both sticks turns
/// ability 1 on.
pub const HIGHLIGHT_OFF_STEPS: &str = concat!(highlight_presses!(), "never:active1=1;mark:done");

/// The steps `AMERICASM_ABILITY_PROBE=car` runs once the player sits in a vehicle (two minutes
/// to get in): the headlight button as a tap and as a hold, the radio wheel button held, the
/// `H` and `Q` keys the same way, then the lights set by a call, then the radio wheel again
/// with none of the game's HUD parts kept hidden (the client hides a few by default, see
/// [`crate::hud_parts`]).
pub const CAR_STEPS: &str = "waitveh:120000;wait:3000;state;\
mark:pad right tap;pad:right:250;watch:3000;\
mark:pad right tap again;pad:right:250;watch:3000;\
mark:pad right hold;pad:right:1500;watch:4000;\
mark:pad left hold;pad:left:3000;watch:4500;\
mark:key H tap;key:H:250;watch:3000;\
mark:key H hold;key:H:1500;watch:4000;\
mark:key Q hold;key:Q:3000;watch:4500;\
mark:lights on by call;n:lights:v,i2;watch:2500;\
mark:full beam by call;n:fullbeam:v,b1;watch:2500;\
mark:lights back by call;n:fullbeam:v,b0;n:lights:v,i0;watch:2500;\
hud:off;wait:2500;\
mark:pad left hold with hud parts shown;pad:left:3000;watch:4500;\
mark:key Q hold with hud parts shown;key:Q:3000;watch:4500;\
mark:keys by hand now;watch:20000;\
hud:wheel;mark:done;state";

/// The two abilities a ped has.
pub const ABILITY_COUNT: usize = 2;

/// One argument of a native call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Arg {
    /// The player's ped: two cells.
    Ped,
    /// The vehicle the player sits in: two cells.
    Veh,
    Int(i32),
    Float(f32),
    Bool(bool),
    Hash(u32),
}

/// What a native call returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    Nothing,
    Int,
    Float,
    Bool,
}

/// Pad buttons and triggers held by a `pad` step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PadHold {
    pub buttons: u32,
    pub lt: bool,
    pub rt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Wait(u64),
    /// Waits until the player sits in a vehicle, this long at most.
    WaitVeh(u64),
    State,
    Watch(u64),
    Pad(PadHold, u64),
    /// A virtual key reported down to the host.
    Key(i32, u64),
    /// The HUD parts the client keeps hidden: one bit per part id.
    Hud(u64),
    Native {
        hash: u64,
        args: Vec<Arg>,
        ret: Ret,
    },
    Mark(String),
    Expect {
        field: usize,
        value: bool,
    },
    /// Like `Watch`, but the span `Expect` and `Never` look at goes on.
    WatchOn(u64),
    /// Passes when no reading of the span had `value` in `field`.
    Never {
        field: usize,
        value: bool,
    },
    /// Passes when the game's clock ran at this percent of real time or more in the last watch.
    Pace(u32),
}

/// The flags an `expect` step can name, in the order of [`Reading::flags`].
pub const FIELDS: [&str; 5] = ["enabled0", "enabled1", "active0", "active1", "focusing"];

/// Reads `FIELD=0|1` as (place in [`FIELDS`], value).
fn parse_field_value(raw: &str) -> Option<(usize, bool)> {
    let (field, value) = raw.split_once('=')?;
    let field = field.trim();
    Some((
        FIELDS.iter().position(|f| f.eq_ignore_ascii_case(field))?,
        match value.trim() {
            "0" => false,
            "1" => true,
            _ => return None,
        },
    ))
}

fn parse_expect(raw: &str) -> Option<Step> {
    parse_field_value(raw).map(|(field, value)| Step::Expect { field, value })
}

fn parse_never(raw: &str) -> Option<Step> {
    parse_field_value(raw).map(|(field, value)| Step::Never { field, value })
}

fn parse_hex_u64(raw: &str) -> Option<u64> {
    let t = raw.trim();
    let t = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u64::from_str_radix(t, 16).ok()
}

fn parse_pad(raw: &str) -> Option<PadHold> {
    let mut hold = PadHold::default();
    for part in raw.split('+') {
        let part = part.trim();
        match part.to_ascii_lowercase().as_str() {
            "menu" => hold.buttons |= 0x0001,
            "view" => hold.buttons |= 0x0002,
            "a" => hold.buttons |= 0x0004,
            "b" => hold.buttons |= 0x0008,
            "x" => hold.buttons |= 0x0010,
            "y" => hold.buttons |= 0x0020,
            "up" => hold.buttons |= 0x0040,
            "down" => hold.buttons |= 0x0080,
            "left" => hold.buttons |= 0x0100,
            "right" => hold.buttons |= 0x0200,
            "lb" => hold.buttons |= 0x0400,
            "rb" => hold.buttons |= 0x0800,
            "ls" => hold.buttons |= 0x1000,
            "rs" => hold.buttons |= 0x2000,
            "lt" => hold.lt = true,
            "rt" => hold.rt = true,
            _ => hold.buttons |= u32::try_from(parse_hex_u64(part)?).ok()?,
        }
    }
    Some(hold)
}

/// A key for a `key` step: a letter or a digit (its virtual key code), or `0x` and a code.
fn parse_key(raw: &str) -> Option<i32> {
    let raw = raw.trim();
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        return i32::from_str_radix(hex, 16)
            .ok()
            .filter(|vk| (1..256).contains(vk));
    }
    match raw.as_bytes() {
        [c] if c.is_ascii_alphanumeric() => Some(i32::from(c.to_ascii_uppercase())),
        _ => None,
    }
}

fn parse_arg(raw: &str) -> Option<Arg> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("p") {
        return Some(Arg::Ped);
    }
    if raw.eq_ignore_ascii_case("v") {
        return Some(Arg::Veh);
    }
    let (kind, value) = raw.split_at_checked(1)?;
    match kind {
        "i" => value.parse().ok().map(Arg::Int),
        "f" => value
            .parse::<f32>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Arg::Float),
        "b" => match value {
            "0" => Some(Arg::Bool(false)),
            "1" => Some(Arg::Bool(true)),
            _ => None,
        },
        "h" => parse_hex_u64(value)
            .and_then(|h| u32::try_from(h).ok())
            .map(Arg::Hash),
        _ => None,
    }
}

fn parse_native(raw: &str) -> Option<Step> {
    let (call, ret) = match raw.rsplit_once('>') {
        Some((call, ret)) => (
            call,
            match ret.trim() {
                "i" => Ret::Int,
                "f" => Ret::Float,
                "b" => Ret::Bool,
                _ => return None,
            },
        ),
        None => (raw, Ret::Nothing),
    };
    let (name, args) = call.split_once(':').unwrap_or((call, ""));
    let name = name.trim();
    let hash = NATIVE_NAMES
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, h)| *h)
        .or_else(|| parse_hex_u64(name))
        .filter(|h| *h != 0)?;
    let args = args
        .split(',')
        .filter(|a| !a.trim().is_empty())
        .map(parse_arg)
        .collect::<Option<Vec<_>>>()?;
    // A ped or a vehicle takes two cells; the invoker takes 24 cells at most.
    let cells: usize = args
        .iter()
        .map(|a| {
            if matches!(a, Arg::Ped | Arg::Veh) {
                2
            } else {
                1
            }
        })
        .sum();
    (cells <= crate::native_invoker::MAX_SYNC_NATIVE_ARGS).then_some(Step::Native {
        hash,
        args,
        ret,
    })
}

/// Reads a step list. A step that cannot be read is an error naming it, so a typing mistake
/// never runs half a test.
pub fn parse_steps(raw: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (kind, rest) = part.split_once(':').unwrap_or((part, ""));
        let step = match kind.trim().to_ascii_lowercase().as_str() {
            "wait" => rest.trim().parse().ok().map(Step::Wait),
            "waitveh" => rest.trim().parse().ok().map(Step::WaitVeh),
            "key" => rest
                .split_once(':')
                .and_then(|(key, ms)| Some(Step::Key(parse_key(key)?, ms.trim().parse().ok()?))),
            "state" if rest.is_empty() => Some(Step::State),
            "watch" => rest.trim().parse().ok().map(Step::Watch),
            "pad" => rest.split_once(':').and_then(|(buttons, ms)| {
                Some(Step::Pad(parse_pad(buttons)?, ms.trim().parse().ok()?))
            }),
            "n" => parse_native(rest),
            "hud" => crate::hud_parts::parse_mask(rest).map(Step::Hud),
            "mark" if !rest.trim().is_empty() => Some(Step::Mark(rest.trim().to_owned())),
            "expect" => parse_expect(rest),
            "never" => parse_never(rest),
            "watchon" => rest.trim().parse().ok().map(Step::WatchOn),
            "pace" => rest
                .trim()
                .parse()
                .ok()
                .filter(|p| (1..=100).contains(p))
                .map(Step::Pace),
            _ => None,
        };
        steps.push(step.ok_or_else(|| format!("bad step `{part}`"))?);
    }
    if steps.is_empty() {
        return Err("no steps".to_owned());
    }
    Ok(steps)
}

/// The steps for a value of `AMERICASM_ABILITY_PROBE`: none when unset, empty or `0`.
pub fn steps_for(value: Option<&str>) -> Option<Result<Vec<Step>, String>> {
    let v = value?.trim();
    match v {
        "" | "0" => None,
        "1" => Some(parse_steps(DEFAULT_STEPS)),
        _ if v.eq_ignore_ascii_case("car") => Some(parse_steps(CAR_STEPS)),
        _ if v.eq_ignore_ascii_case("highlight-on") => Some(parse_steps(HIGHLIGHT_ON_STEPS)),
        _ if v.eq_ignore_ascii_case("highlight-off") => Some(parse_steps(HIGHLIGHT_OFF_STEPS)),
        _ if v.eq_ignore_ascii_case("all") => {
            Some(parse_steps(DEFAULT_STEPS).and_then(|mut steps| {
                steps.push(Step::Mark("get in a vehicle now".to_owned()));
                steps.extend(parse_steps(CAR_STEPS)?);
                Ok(steps)
            }))
        }
        _ => Some(parse_steps(v)),
    }
}

/// One reading of both abilities. `None` is a native that did not answer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    pub enabled: [Option<bool>; ABILITY_COUNT],
    pub active: [Option<bool>; ABILITY_COUNT],
    pub amount: [Option<f32>; ABILITY_COUNT],
    pub focusing: Option<bool>,
    /// The pad buttons the game was given last.
    pub pad: u32,
    /// Whether the player sits in a vehicle.
    pub in_vehicle: bool,
    /// The raw flags of that vehicle's lights, when they can be read.
    pub lights: Option<u32>,
}

impl Reading {
    /// The flags in the order of [`FIELDS`].
    pub fn flags(&self) -> [Option<bool>; 5] {
        [
            self.enabled[0],
            self.enabled[1],
            self.active[0],
            self.active[1],
            self.focusing,
        ]
    }

    /// Whether `other` differs enough to log: any flag, the pad, the vehicle or its lights, or
    /// an amount by a tenth.
    pub fn differs(&self, other: &Self) -> bool {
        self.enabled != other.enabled
            || self.active != other.active
            || self.focusing != other.focusing
            || self.pad != other.pad
            || self.in_vehicle != other.in_vehicle
            || self.lights != other.lights
            || self
                .amount
                .iter()
                .zip(&other.amount)
                .any(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => (a - b).abs() >= 0.1,
                    (None, None) => false,
                    _ => true,
                })
    }
}

fn flag(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "1",
        Some(false) => "0",
        None => "?",
    }
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let amount = |v: Option<f32>| v.map_or_else(|| "?".to_owned(), |a| format!("{a:.1}"));
        write!(
            f,
            "enabled={}/{} active={}/{} amount={}/{} focusing={} pad={:#06x}",
            flag(self.enabled[0]),
            flag(self.enabled[1]),
            flag(self.active[0]),
            flag(self.active[1]),
            amount(self.amount[0]),
            amount(self.amount[1]),
            flag(self.focusing),
            self.pad
        )?;
        match (self.in_vehicle, self.lights) {
            (false, _) => Ok(()),
            (true, Some(lights)) => write!(f, " lights={lights:#010x}"),
            (true, None) => write!(f, " lights=?"),
        }
    }
}

/// What the steps act on: the running game, or a stand-in under test.
pub trait Game {
    /// Calls a native; `None` when it is not there or the player's ped is not known.
    fn call(&mut self, hash: u64, args: &[Arg], ret: Ret) -> Option<u64>;
    fn hold_pad(&mut self, hold: PadHold, ms: u64);
    /// Reports a virtual key down to the host for `ms`.
    fn hold_key(&mut self, vk: i32, ms: u64);
    /// Sets which HUD parts the client keeps hidden.
    fn hud_mask(&mut self, mask: u64);
    /// The pad buttons the game was given last.
    fn pad(&mut self) -> u32;
    /// Whether the player sits in a vehicle, and the raw flags of its lights when readable.
    fn vehicle(&mut self) -> (bool, Option<u32>);
    fn log(&mut self, line: &str);
    /// What the client counted so far, for the `pace` line.
    fn counters(&mut self) -> Counters {
        Counters::default()
    }
    /// The scripts the script filter stopped so far with how often, most stopped first, as
    /// `0xHASH=N` joined by spaces. Empty when there are none.
    fn stopped_by(&mut self) -> String {
        String::new()
    }
}

/// Running totals the client keeps, and the lowest time scale right now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counters {
    /// Game script runs the script filter stopped.
    pub stopped: u64,
    /// Game script threads asked for, and how many of those were refused.
    pub threads: u64,
    pub refused: u64,
    pub scale: Option<f32>,
}

/// Everything a `pace` line compares between the start and the end of a watch.
#[derive(Clone, Copy, Debug)]
struct PaceMark {
    wall_ms: u64,
    game_ms: u32,
    ticks: u32,
    frames: Option<u32>,
    counters: Counters,
}

/// Reads both abilities through `game`.
pub fn read(game: &mut dyn Game) -> Reading {
    let mut r = Reading::default();
    for k in 0..ABILITY_COUNT {
        let args = [Arg::Ped, Arg::Int(k as i32)];
        r.enabled[k] = game
            .call(IS_SPECIAL_ABILITY_ENABLED, &args, Ret::Bool)
            .map(|v| v & 0xFF != 0);
        r.active[k] = game
            .call(IS_SPECIAL_ABILITY_ACTIVE, &args, Ret::Bool)
            .map(|v| v & 0xFF != 0);
        r.amount[k] = game
            .call(GET_SPECIAL_ABILITY_AMOUNT, &args, Ret::Float)
            .map(|v| f32::from_bits(v as u32));
    }
    r.focusing = game
        .call(IS_PLAYER_FREE_FOCUSING, &[Arg::Int(0)], Ret::Bool)
        .map(|v| v & 0xFF != 0);
    r.pad = game.pad();
    (r.in_vehicle, r.lights) = game.vehicle();
    r
}

/// Most readings one `watch` step logs, so a value that flickers cannot fill the log.
const WATCH_MAX_LINES: u32 = 120;

/// Runs a step list, a little each tick.
#[derive(Debug)]
pub struct Runner {
    steps: Vec<Step>,
    next: usize,
    /// When the running `wait` or `watch` ends.
    until: Option<u64>,
    watching: bool,
    /// The running wait ends early once the player sits in a vehicle.
    waiting_vehicle: bool,
    watch_lines: u32,
    last: Option<Reading>,
    /// Which flags read true, and which false, since the last `watch` or `state` began: one
    /// bit per entry of [`FIELDS`].
    seen_true: u8,
    seen_false: u8,
    /// Script frames so far: one per [`Runner::step`].
    ticks: u32,
    /// Where the running watch began.
    pace_from: Option<PaceMark>,
    /// The lowest time scale seen in the running watch.
    scale_min: Option<f32>,
    /// The `stopped_by` line logged last, so it is not repeated unchanged.
    stopped_line: String,
    /// The last finished watch: the game's milliseconds and the real ones.
    pace: Option<(u64, u64)>,
}

/// The share of real time the game's clock covered, in percent.
pub fn pace_percent(game_ms: u64, wall_ms: u64) -> u64 {
    game_ms * 100 / wall_ms.max(1)
}

/// The game's clock, through `game`.
fn game_clock(game: &mut dyn Game) -> Option<u32> {
    game.call(GET_GAME_TIMER, &[], Ret::Int).map(|v| v as u32)
}

impl Runner {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps,
            next: 0,
            until: None,
            watching: false,
            waiting_vehicle: false,
            watch_lines: 0,
            last: None,
            seen_true: 0,
            seen_false: 0,
            ticks: 0,
            pace_from: None,
            scale_min: None,
            stopped_line: String::new(),
            pace: None,
        }
    }

    /// Starts measuring the game's clock against real time for a watch.
    fn pace_start(&mut self, now_ms: u64, game: &mut dyn Game) {
        self.pace = None;
        let counters = game.counters();
        self.scale_min = counters.scale;
        self.pace_from = game_clock(game).map(|game_ms| PaceMark {
            wall_ms: now_ms,
            game_ms,
            ticks: self.ticks,
            frames: game.call(GET_FRAME_COUNT, &[], Ret::Int).map(|v| v as u32),
            counters,
        });
    }

    /// Ends the measure a watch began, and logs it.
    fn pace_end(&mut self, now_ms: u64, game: &mut dyn Game) {
        let Some(from) = self.pace_from.take() else {
            return;
        };
        let Some(game_now) = game_clock(game) else {
            return;
        };
        let game_ms = u64::from(game_now.wrapping_sub(from.game_ms));
        let wall_ms = now_ms.saturating_sub(from.wall_ms);
        let frames = game
            .call(GET_FRAME_COUNT, &[], Ret::Int)
            .zip(from.frames)
            .map_or_else(
                || "?".to_owned(),
                |(now, then)| (now as u32).wrapping_sub(then).to_string(),
            );
        let c = game.counters();
        let scale = self
            .scale_min
            .map_or_else(|| "?".to_owned(), |s| format!("{s:.2}"));
        game.log(&format!(
            "pace game_ms={game_ms} wall_ms={wall_ms} percent={} ticks={} frames={frames} \
             stopped={} threads={} refused={} scale_min={scale}",
            pace_percent(game_ms, wall_ms),
            self.ticks.wrapping_sub(from.ticks),
            c.stopped.wrapping_sub(from.counters.stopped),
            c.threads.wrapping_sub(from.counters.threads),
            c.refused.wrapping_sub(from.counters.refused),
        ));
        let stopped = game.stopped_by();
        if !stopped.is_empty() && stopped != self.stopped_line {
            game.log(&format!("stopped_by {stopped}"));
            self.stopped_line = stopped;
        }
        self.pace = Some((game_ms, wall_ms));
    }

    fn note(&mut self, r: &Reading) {
        for (k, f) in r.flags().iter().enumerate() {
            match f {
                Some(true) => self.seen_true |= 1 << k,
                Some(false) => self.seen_false |= 1 << k,
                None => {}
            }
        }
    }

    pub fn done(&self) -> bool {
        self.next >= self.steps.len() && self.until.is_none()
    }

    /// Logs a reading and starts a new span for `expect`.
    fn log_reading(&mut self, game: &mut dyn Game, why: &str) {
        let r = read(game);
        game.log(&format!("{why} {r}"));
        (self.seen_true, self.seen_false) = (0, 0);
        self.note(&r);
        self.last = Some(r);
    }

    /// One tick at `now_ms`: finishes a wait, logs a watched change, then runs steps until the
    /// next one that takes time.
    pub fn step(&mut self, now_ms: u64, game: &mut dyn Game) {
        self.ticks = self.ticks.wrapping_add(1);
        if let Some(until) = self.until {
            if self.watching {
                if let Some(now) = game.counters().scale {
                    self.scale_min = Some(self.scale_min.map_or(now, |low| low.min(now)));
                }
                let r = read(game);
                self.note(&r);
                if self.watch_lines < WATCH_MAX_LINES && self.last.is_none_or(|l| l.differs(&r)) {
                    self.watch_lines += 1;
                    game.log(&format!("change {r}"));
                    self.last = Some(r);
                }
            }
            if self.waiting_vehicle {
                let seated = game.vehicle().0;
                if !seated && now_ms < until {
                    return;
                }
                game.log(if seated {
                    "in a vehicle"
                } else {
                    "no vehicle in time, the steps run on foot"
                });
            } else if now_ms < until {
                return;
            }
            if self.watching {
                self.pace_end(now_ms, game);
            }
            self.until = None;
            self.watching = false;
            self.waiting_vehicle = false;
        }
        while let Some(step) = self.steps.get(self.next).cloned() {
            self.next += 1;
            match step {
                Step::Wait(ms) => {
                    self.until = Some(now_ms + ms);
                    return;
                }
                Step::WaitVeh(ms) => {
                    self.until = Some(now_ms + ms);
                    self.waiting_vehicle = true;
                    return;
                }
                Step::Key(vk, ms) => {
                    game.hold_key(vk, ms);
                    game.log(&format!("key hold vk={vk:#04x} ms={ms}"));
                }
                Step::Hud(mask) => {
                    game.hud_mask(mask);
                    game.log(&format!("hud parts hidden mask={mask:#018x}"));
                }
                Step::Watch(ms) => {
                    self.log_reading(game, "watch");
                    self.pace_start(now_ms, game);
                    self.until = Some(now_ms + ms);
                    self.watching = true;
                    self.watch_lines = 0;
                    return;
                }
                Step::WatchOn(ms) => {
                    let r = read(game);
                    game.log(&format!("watch {r}"));
                    self.note(&r);
                    self.last = Some(r);
                    self.pace_start(now_ms, game);
                    self.until = Some(now_ms + ms);
                    self.watching = true;
                    self.watch_lines = 0;
                    return;
                }
                Step::Pace(min) => {
                    let line = match self.pace {
                        Some((game_ms, wall_ms)) => {
                            let got = pace_percent(game_ms, wall_ms);
                            let verdict = if got >= u64::from(min) {
                                "PASS"
                            } else {
                                "FAIL"
                            };
                            format!("{verdict} pace>={min} got={got}")
                        }
                        None => format!("FAIL pace>={min} got=?"),
                    };
                    game.log(&line);
                }
                Step::State => self.log_reading(game, "state"),
                Step::Pad(hold, ms) => {
                    game.hold_pad(hold, ms);
                    game.log(&format!(
                        "pad hold buttons={:#06x} lt={} rt={} ms={ms}",
                        hold.buttons,
                        u8::from(hold.lt),
                        u8::from(hold.rt)
                    ));
                }
                Step::Native { hash, args, ret } => {
                    let out = game.call(hash, &args, ret);
                    let shown = match (out, ret) {
                        (None, _) => "not called".to_owned(),
                        (Some(_), Ret::Nothing) => "called".to_owned(),
                        (Some(v), Ret::Int) => format!("{}", v as i32),
                        (Some(v), Ret::Float) => format!("{:.3}", f32::from_bits(v as u32)),
                        (Some(v), Ret::Bool) => format!("{}", u8::from(v & 0xFF != 0)),
                    };
                    game.log(&format!("native {hash:#018x} {args:?} -> {shown}"));
                }
                Step::Mark(text) => game.log(&format!("mark {text}")),
                Step::Expect { field, value } => {
                    let seen = if value {
                        self.seen_true
                    } else {
                        self.seen_false
                    };
                    let ok = seen & (1 << field) != 0;
                    game.log(&format!(
                        "{} expect {}={}",
                        if ok { "PASS" } else { "FAIL" },
                        FIELDS[field],
                        u8::from(value)
                    ));
                }
                Step::Never { field, value } => {
                    let seen = if value {
                        self.seen_true
                    } else {
                        self.seen_false
                    };
                    let ok = seen & (1 << field) == 0;
                    game.log(&format!(
                        "{} never {}={}",
                        if ok { "PASS" } else { "FAIL" },
                        FIELDS[field],
                        u8::from(value)
                    ));
                }
            }
        }
        if self.next >= self.steps.len() && self.until.is_none() {
            // Logged once: `next` moves past the end so later ticks do nothing.
            if self.next == self.steps.len() {
                self.next += 1;
                game.log("steps done");
            }
        }
    }
}

/// Lays `args` out as the game's script runtime does, with `ped` for [`Arg::Ped`] and `veh` for
/// [`Arg::Veh`].
pub fn build_args(
    args: &[Arg],
    ret: Ret,
    ped: Option<NativeGuid>,
    veh: Option<NativeGuid>,
) -> Option<NativeCallArgs> {
    let mut out = NativeCallArgs::with_returns(u32::from(ret != Ret::Nothing));
    for a in args {
        match *a {
            Arg::Ped => {
                out.push_guid(ped?);
            }
            Arg::Veh => {
                out.push_guid(veh?);
            }
            Arg::Int(v) => {
                out.push_i32(v);
            }
            Arg::Float(v) => {
                out.push_f32(v);
            }
            Arg::Bool(v) => {
                out.push_bool(v);
            }
            Arg::Hash(v) => {
                out.push_u32(v);
            }
        }
    }
    (!out.is_overflowed()).then_some(out)
}

// ---- Multiplayer: the step list ----

/// What the runtime hands the probe each tick: the player's ped, and the vehicle the player
/// sits in with the raw flags of its lights.
#[derive(Clone, Copy, Debug, Default)]
pub struct TickInput {
    pub ped: Option<NativeGuid>,
    pub veh: Option<NativeGuid>,
    pub in_vehicle: bool,
    pub lights: Option<u32>,
}

struct MpProbe {
    runner: Runner,
    started: Option<Instant>,
    /// Natives to trace, hooked on the first tick.
    trace: Option<String>,
}

static MP: Mutex<Option<MpProbe>> = Mutex::new(None);
static MP_INIT: std::sync::Once = std::sync::Once::new();
static MP_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Set once the multiplayer trace is hooked: the script run hook then names the running script.
static MP_TRACE_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The extra natives for a value of `AMERICASM_ABILITY_TRACE`: `None` when the trace is off.
pub fn trace_request(value: Option<&str>) -> Option<String> {
    let v = value?.trim();
    match v {
        "" | "0" => None,
        "1" => Some(String::new()),
        _ => Some(v.to_owned()),
    }
}

/// Whether the multiplayer probe has steps left to run. The first call reads
/// `AMERICASM_ABILITY_PROBE`; without it this stays `false` and the runtime does nothing more.
pub fn active() -> bool {
    MP_INIT.call_once(|| {
        let raw = std::env::var("AMERICASM_ABILITY_PROBE").ok();
        match steps_for(raw.as_deref()) {
            Some(Ok(steps)) => {
                crate::diag_log::log(
                    "ability_probe",
                    &format!(
                        "start steps={} pad_readings={}",
                        steps.len(),
                        crate::pad_input::readings()
                    ),
                );
                if let Ok(mut g) = MP.lock() {
                    *g = Some(MpProbe {
                        runner: Runner::new(steps),
                        started: None,
                        trace: trace_request(
                            std::env::var("AMERICASM_ABILITY_TRACE").ok().as_deref(),
                        ),
                    });
                    MP_ON.store(true, Ordering::Release);
                }
            }
            Some(Err(e)) => crate::diag_log::log("ability_probe", &format!("not started: {e}")),
            None => {}
        }
    });
    MP_ON.load(Ordering::Acquire)
}

/// Whether the script run hook should name the running script for the multiplayer trace.
pub fn mp_trace_on() -> bool {
    MP_TRACE_ON.load(Ordering::Relaxed)
}

/// The script run hook, on a game script thread: the script about to run there.
pub fn note_running_script(prog_hash: u32) {
    CURRENT_PROG.with(|c| c.set(prog_hash));
}

/// Offset of the `u32` entity id in a vehicle, and of the flags in its lights component (the
/// ones `world_sync::apply_vehicle_lights_comp` writes).
const VEH_ENTITY_ID_OFF: usize = 0x9c;
const LIGHTS_FLAGS_OFF: usize = 0x10;

/// The raw flags of a vehicle's lights component, for the readings.
///
/// # Safety
/// Main script thread, with a live `veh_ptr`.
pub unsafe fn read_vehicle_lights(
    base: usize,
    cv: &crate::discovery::ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> Option<u32> {
    let rva = cv.veh_comp_lights_get?;
    if base == 0
        || veh_ptr < 0x1_0000
        || veh_ptr & 0x07 != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ENTITY_ID_OFF, 4)
    {
        return None;
    }
    // SAFETY: four readable bytes checked above.
    let id = unsafe { ((veh_ptr + VEH_ENTITY_ID_OFF) as *const u32).read_unaligned() };
    if id == 0 {
        return None;
    }
    type GetLightsFn = unsafe extern "C" fn(u32) -> *mut u8;
    // SAFETY: the function was resolved from a unique signature in this image.
    let get: GetLightsFn = unsafe { std::mem::transmute(base + rva) };
    // SAFETY: on the main script thread, with the id of a live vehicle.
    let comp = crate::runtime::untag_ptr(unsafe { get(id) } as u64);
    if comp < 0x1_0000 || !crate::discovery::is_readable_range(comp + LIGHTS_FLAGS_OFF, 4) {
        return None;
    }
    // SAFETY: four readable bytes checked above.
    Some(unsafe { ((comp + LIGHTS_FLAGS_OFF) as *const u32).read_unaligned() })
}

/// Ticks in a row that came on another thread than the game's script thread.
static OFF_THREAD_TICKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// After this many in a row the probe runs anyway, so a game that never ticks us on the script
/// thread still gets its marks and pad steps.
const OFF_THREAD_LIMIT: u32 = 240;

/// Whether this tick may run steps. The client's tick comes on more than one thread and natives
/// only answer on the game's script thread: a step run elsewhere would log a native as not
/// called and a reading as unknown, so those ticks are skipped.
pub fn thread_ok(on_script_thread: bool) -> bool {
    if on_script_thread {
        OFF_THREAD_TICKS.store(0, Ordering::Relaxed);
        return true;
    }
    OFF_THREAD_TICKS.fetch_add(1, Ordering::Relaxed) >= OFF_THREAD_LIMIT
}

struct MpGame {
    input: TickInput,
}

impl Game for MpGame {
    fn call(&mut self, hash: u64, args: &[Arg], ret: Ret) -> Option<u64> {
        let mut a = build_args(args, ret, self.input.ped, self.input.veh)?;
        // The probe's own calls are not the game's: keep them out of the trace.
        IN_PROBE.with(|f| f.set(true));
        let _reset = ProbeCalls;
        // SAFETY: called from `tick`, on the main script thread.
        unsafe { crate::native_invoker::invoke_sync_optional(hash, &mut a) }.map(|r| r.as_u64())
    }

    fn hold_pad(&mut self, hold: PadHold, ms: u64) {
        crate::pad_input::hold_for_test(hold.buttons, hold.lt, hold.rt, ms);
    }

    fn hold_key(&mut self, vk: i32, ms: u64) {
        crate::input_gate::hold_key_for_test(vk, ms);
    }

    fn hud_mask(&mut self, mask: u64) {
        crate::hud_parts::set_mask(mask);
    }

    fn pad(&mut self) -> u32 {
        crate::pad_input::last_buttons()
    }

    fn vehicle(&mut self) -> (bool, Option<u32>) {
        (self.input.in_vehicle, self.input.lights)
    }

    fn log(&mut self, line: &str) {
        crate::diag_log::log("ability_probe", line);
    }

    fn counters(&mut self) -> Counters {
        let (threads, refused) = crate::runtime::script_thread_counts();
        Counters {
            stopped: crate::boot_spawn::suppressed_script_count(),
            threads,
            refused,
            scale: crate::stability_hooks::lowest_time_scale(),
        }
    }

    fn stopped_by(&mut self) -> String {
        format_stopped(&crate::boot_spawn::stopped_script_counts())
    }
}

/// The twelve most stopped scripts as `0xHASH=N`, joined by spaces.
pub fn format_stopped(counts: &[(u32, u64)]) -> String {
    counts
        .iter()
        .take(12)
        .map(|(hash, n)| format!("0x{hash:08x}={n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Once per script tick in the world, while [`active`].
///
/// # Safety
/// Main thread only, inside the script tick. The handles in `input` are the local player's.
pub unsafe fn tick(input: TickInput, now: Instant) {
    if !active() || !thread_ok(crate::native_invoker::is_on_script_main_thread()) {
        return;
    }
    let Ok(mut g) = MP.lock() else { return };
    let Some(p) = g.as_mut() else { return };
    if p.runner.done() {
        *g = None;
        MP_ON.store(false, Ordering::Release);
        return;
    }
    if let Some(extra) = p.trace.take() {
        TRACE_TO_DIAG.store(true, Ordering::Release);
        // SAFETY: in the script tick, after the client indexed this game's natives.
        let traces = unsafe { install_traces(&extra) };
        MP_TRACE_ON.store(traces > 0, Ordering::Release);
        crate::diag_log::log("ability_probe", &format!("trace ready traces={traces}"));
    }
    let started = *p.started.get_or_insert(now);
    let now_ms = now.saturating_duration_since(started).as_millis() as u64;
    p.runner.step(now_ms, &mut MpGame { input });
}

// ---- Singleplayer: watch only ----

/// The file `AMERICASM_SP_PROBE` names, when set.
pub fn sp_log_path() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os("AMERICASM_SP_PROBE")
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from)
    })
    .as_deref()
}

/// Time of day in UTC, to line the file up with the times keys were pressed.
fn utc_clock() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let s = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Most lines the singleplayer file gets in one session.
const SP_MAX_LINES: u64 = 20_000;
static SP_LINES: AtomicU64 = AtomicU64::new(0);

/// Appends one line to the singleplayer file.
pub fn sp_log(line: &str) {
    use std::io::Write;
    static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let Some(path) = sp_log_path() else { return };
    if SP_LINES.fetch_add(1, Ordering::Relaxed) >= SP_MAX_LINES {
        return;
    }
    let Ok(mut g) = FILE.lock() else { return };
    if g.is_none() {
        *g = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok();
    }
    if let Some(f) = g.as_mut() {
        let _ = writeln!(f, "{} {line}", utc_clock());
    }
}

/// Starts the singleplayer probe when `AMERICASM_SP_PROBE` is set: waits on its own thread for
/// the game image, finds the natives and hooks the script run call. Returns whether the thread
/// started. The rest of the client stays off.
pub fn sp_start() -> bool {
    static STARTED: std::sync::Once = std::sync::Once::new();
    if sp_log_path().is_none() {
        return false;
    }
    let mut spawned = false;
    STARTED.call_once(|| {
        spawned = std::thread::Builder::new()
            .name("americasm-sp-probe".to_owned())
            .spawn(|| {
                // The hook points into this module for the rest of the session.
                crate::runtime::pin_self_module();
                sp_log("probe thread started");
                let mut tries = 0u32;
                while !crate::runtime::is_detaching() {
                    let Some(title) = crate::discovery::discover_title_in_process() else {
                        // Say why once in a while: without the signatures file next to the
                        // mod the game is never found.
                        if tries % 120 == 20 {
                            let dir = crate::runtime::loaded_dll_dir();
                            let sigs =
                                crate::discovery::load_external_signatures_toml(dir.as_deref());
                            sp_log(&format!(
                                "game not found yet tries={tries} signatures_file={}",
                                sigs.is_some()
                            ));
                        }
                        tries = tries.wrapping_add(1);
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        continue;
                    };
                    let natives =
                        crate::native_invoker::index_title_natives(title.base, title.size);
                    // SAFETY: `title` was just found and checked in this process.
                    let hook = unsafe {
                        crate::boot_spawn::install_script_watch(title.base, &title.save_free_boot)
                    };
                    // SAFETY: the natives were indexed from this image just above.
                    let traces = unsafe {
                        install_traces(&std::env::var("AMERICASM_SP_TRACE").unwrap_or_default())
                    };
                    sp_log(&format!(
                        "probe ready natives={natives} script_watch={} traces={traces}",
                        hook.is_some()
                    ));
                    // Kept for the whole session: never unhooked.
                    std::mem::forget(hook);
                    break;
                }
            })
            .is_ok();
    });
    spawned
}

/// The natives whose calls by the game's own scripts the singleplayer probe logs: name, hash,
/// and whether the first two cells are an entity (left out when telling calls apart, since the
/// same entity can come with a new handle each time).
pub const TRACED: &[(&str, u64, bool)] = &[
    ("enabled", IS_SPECIAL_ABILITY_ENABLED, true),
    ("active", IS_SPECIAL_ABILITY_ACTIVE, true),
    ("amount", GET_SPECIAL_ABILITY_AMOUNT, true),
    ("disabled", SPECIAL_ABILITY_SET_DISABLED, true),
    ("activate", SPECIAL_ABILITY_SET_ACTIVATE, true),
    ("charge", CHARGE_SPECIAL_ABILITY, true),
    ("reset", RESET_SPECIAL_ABILITY, true),
    ("fill", FILL_SPECIAL_ABILITY_PART, true),
    ("type", SET_SPECIAL_ABILITY_TYPE, true),
    ("trail", MODIFY_INFINITE_TRAIL_VISION, true),
    ("aura", 0xD7A5_B498_8971_7E51, true),
    ("mask_add", 0xEACA_FCDC_3907_E032, true),
    ("mask_add_intensity", 0xCAC3_F6CA_6A72_1426, true),
    ("mask_remove", 0x800A_CB87_A958_7917, true),
    ("focus_preset_off", 0xBDA0_EE0E_3985_B6EF, false),
    ("free_focusing", IS_PLAYER_FREE_FOCUSING, false),
    ("time_scale", 0xAF7A_B7A9_697D_509F, false),
    ("game_paused", 0xD74E_21B5_0513_F772, false),
];

/// Most cells of a traced call that are logged.
const TRACE_MAX_CELLS: usize = 8;
/// Most lines one traced native gets.
const TRACE_MAX_LINES: u32 = 300;

thread_local! {
    /// The game script this thread is running, from the script run hook.
    static CURRENT_PROG: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Set while the probe itself calls natives, so its own calls are not logged.
    static IN_PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One traced native: its name, whether it starts with an entity, and its line count.
struct Traced {
    name: String,
    lead_entity: bool,
    lines: std::sync::atomic::AtomicU32,
    /// Hooked by `all`: logged only the first time each script calls it, after the quiet time.
    broad: bool,
}

/// Most lines the `all` trace writes.
const BROAD_MAX_LINES: u64 = 8_000;
static BROAD_LINES: AtomicU64 = AtomicU64::new(0);
/// (native, script) pairs the `all` trace has seen.
static BROAD_SEEN: Mutex<Option<std::collections::HashSet<u64>>> = Mutex::new(None);
/// When the `all` trace starts logging.
static BROAD_LIVE_AT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

static TRACE_TABLE: std::sync::OnceLock<Vec<Traced>> = std::sync::OnceLock::new();
/// Where trace lines go: the client log in multiplayer, the singleplayer file otherwise.
static TRACE_TO_DIAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn trace_out(line: &str) {
    if TRACE_TO_DIAG.load(Ordering::Relaxed) {
        crate::diag_log::log("ability_probe", line);
    } else {
        sp_log(line);
    }
}
static TRACE_SEEN: Mutex<Option<std::collections::HashSet<u64>>> = Mutex::new(None);

/// Whether a call is the first of its kind (`key`) and still inside its native's line budget.
/// Counts the line when it is.
///
/// The budget is checked first: once a native has used its `max` lines nothing more is ever
/// logged for it, so its calls neither hash a key nor grow `seen` (calls whose arguments change
/// every frame would otherwise add one entry per frame for the whole session).
pub(crate) fn claim_trace_line(
    seen: &Mutex<Option<std::collections::HashSet<u64>>>,
    lines: &std::sync::atomic::AtomicU32,
    max: u32,
    key: impl FnOnce() -> u64,
) -> bool {
    if lines.load(Ordering::Relaxed) >= max {
        return false;
    }
    let key = key();
    {
        let Ok(mut seen) = seen.lock() else {
            return false;
        };
        if !seen.get_or_insert_with(Default::default).insert(key) {
            return false;
        }
    }
    lines.fetch_add(1, Ordering::Relaxed) < max
}

/// A key for "this script made this call": the native, the script, and the cells after a
/// leading entity.
pub fn trace_key(native: usize, prog: u32, cells: &[u64], lead_entity: bool) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(native as u64);
    mix(u64::from(prog));
    for c in cells.iter().skip(if lead_entity { 2 } else { 0 }) {
        mix(*c);
    }
    h
}

/// More natives to trace for the car checks, asked for with the word `car`: what sets a car's
/// lights, and how the game's scripts read and switch off controls (the cells of those calls
/// are the control's name hash).
pub const CAR_TRACED: &[(&str, u64, bool)] = &[
    ("lights", SET_VEHICLE_LIGHTS, true),
    ("fullbeam", SET_VEHICLE_FULLBEAM, true),
    ("indicator", 0x1561_A233_A564_614A, true),
    ("control_pressed", 0x6A8D_A5B5_0C5D_E432, false),
    ("control_just_pressed", 0xE224_B6D0_A7FB_E8EF, false),
    ("control_just_released", 0x62C7_BE19_AF06_BFDA, false),
    ("control_disable", 0xF863_0943_0166_4992, false),
    ("control_enable", 0xA29B_3EAA_CAED_DFDA, false),
    ("input_dd84", 0xDD84_67BE_F785_51EA, false),
    ("input_a160", 0xA160_7A44_6D5B_2865, false),
    ("ui_89ed", 0x89ED_4E3C_EB6A_DDBD, false),
];

/// The natives to trace: [`TRACED`] plus what `extra` names, separated by commas: `car` for
/// [`CAR_TRACED`], or a hex hash, with a `+` in front when its first two cells are an entity.
pub fn trace_list(extra: &str) -> Vec<(String, u64, bool)> {
    let mut out: Vec<(String, u64, bool)> = TRACED
        .iter()
        .map(|(n, h, e)| ((*n).to_owned(), *h, *e))
        .collect();
    for part in extra.split(',').map(str::trim) {
        if part.eq_ignore_ascii_case("car") {
            for (n, h, e) in CAR_TRACED {
                if !out.iter().any(|(_, x, _)| x == h) {
                    out.push(((*n).to_owned(), *h, *e));
                }
            }
            continue;
        }
        let (lead_entity, hex) = match part.strip_prefix('+') {
            Some(hex) => (true, hex),
            None => (false, part),
        };
        if let Some(h) = parse_hex_u64(hex)
            && h != 0
            && !out.iter().any(|(_, x, _)| *x == h)
        {
            out.push((format!("{h:#018x}"), h, lead_entity));
        }
    }
    out
}

/// Entry of a traced native, called by one of the game's scripts: logs the call the first time
/// this script makes it with these values.
fn on_traced_native(regs: &mut americasm_hook::HookRegs, index: usize) {
    if IN_PROBE.with(std::cell::Cell::get) {
        return;
    }
    let Some(t) = TRACE_TABLE.get().and_then(|t| t.get(index)) else {
        return;
    };
    if t.broad {
        on_broad_native(regs, index, t);
        return;
    }
    let ctx = regs.rcx as usize;
    if !crate::discovery::is_readable_range(ctx, 0x18) {
        return;
    }
    // SAFETY: 0x18 readable bytes checked above: the argument pointer and the two counts.
    let (args, argc) = unsafe {
        (
            (ctx as *const usize).read_unaligned(),
            ((ctx + 0x10) as *const u32).read_unaligned() as usize,
        )
    };
    let n = argc.min(TRACE_MAX_CELLS);
    let mut cells = [0u64; TRACE_MAX_CELLS];
    if n > 0 {
        if !crate::discovery::is_readable_range(args, n * 8) {
            return;
        }
        for (k, c) in cells.iter_mut().enumerate().take(n) {
            // SAFETY: `n` cells readable, checked above.
            *c = unsafe { ((args + k * 8) as *const u64).read_unaligned() };
        }
    }
    let prog = CURRENT_PROG.with(std::cell::Cell::get);
    if !claim_trace_line(&TRACE_SEEN, &t.lines, TRACE_MAX_LINES, || {
        trace_key(index, prog, &cells[..n], t.lead_entity)
    }) {
        return;
    }
    let shown: Vec<String> = cells[..n].iter().map(|c| format!("{c:#x}")).collect();
    trace_out(&format!(
        "call {} by prog_hash=0x{prog:08x} argc={argc} cells=[{}]",
        t.name,
        shown.join(",")
    ));
}

/// The argument count and up to [`TRACE_MAX_CELLS`] argument cells of a native call, from the
/// call context in `rcx`. `None` when they cannot be read.
fn call_cells(regs: &americasm_hook::HookRegs) -> Option<(usize, [u64; TRACE_MAX_CELLS])> {
    let ctx = regs.rcx as usize;
    if !crate::discovery::is_readable_range(ctx, 0x18) {
        return None;
    }
    // SAFETY: 0x18 readable bytes checked above: the argument pointer and the two counts.
    let (args, argc) = unsafe {
        (
            (ctx as *const usize).read_unaligned(),
            ((ctx + 0x10) as *const u32).read_unaligned() as usize,
        )
    };
    let n = argc.min(TRACE_MAX_CELLS);
    let mut cells = [0u64; TRACE_MAX_CELLS];
    if n > 0 {
        if !crate::discovery::is_readable_range(args, n * 8) {
            return None;
        }
        for (k, c) in cells.iter_mut().enumerate().take(n) {
            // SAFETY: `n` cells readable, checked above.
            *c = unsafe { ((args + k * 8) as *const u64).read_unaligned() };
        }
    }
    Some((argc, cells))
}

/// A native hooked by `all`: logs the first call each script makes to it, once the quiet time
/// is over. Calls in the quiet time are only remembered.
fn on_broad_native(regs: &americasm_hook::HookRegs, index: usize, t: &Traced) {
    let prog = CURRENT_PROG.with(std::cell::Cell::get);
    let key = ((index as u64) << 32) | u64::from(prog);
    {
        let Ok(mut seen) = BROAD_SEEN.lock() else {
            return;
        };
        if !seen.get_or_insert_with(Default::default).insert(key) {
            return;
        }
    }
    if BROAD_LIVE_AT.get().is_none_or(|at| Instant::now() < *at) {
        return;
    }
    if BROAD_LINES.fetch_add(1, Ordering::Relaxed) >= BROAD_MAX_LINES {
        return;
    }
    let Some((argc, cells)) = call_cells(regs) else {
        return;
    };
    let n = argc.min(TRACE_MAX_CELLS);
    let shown: Vec<String> = cells[..n].iter().map(|c| format!("{c:#x}")).collect();
    trace_out(&format!(
        "new {} by prog_hash=0x{prog:08x} argc={argc} cells=[{}]",
        t.name,
        shown.join(",")
    ));
}

/// The quiet time of the `all` trace, from `AMERICASM_SP_TRACE_QUIET` (seconds, default 90).
pub fn broad_quiet_secs(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(90)
}

/// Whether a trace request asks for every native (`all` among its comma separated parts).
pub fn wants_all(extra: &str) -> bool {
    extra
        .split(',')
        .any(|p| p.trim().eq_ignore_ascii_case("all"))
}

/// Hooks the entry of each native to trace: [`TRACED`] and the hashes in `extra`. Returns how
/// many were hooked.
///
/// # Safety
/// The native index must be the running game's.
unsafe fn install_traces(extra: &str) -> usize {
    let mut list = trace_list(extra);
    let named = list.len();
    if wants_all(extra) {
        for h in crate::native_invoker::indexed_native_hashes() {
            if !list.iter().any(|(_, x, _)| *x == h) {
                list.push((format!("{h:#018x}"), h, false));
            }
        }
        let quiet = broad_quiet_secs(std::env::var("AMERICASM_SP_TRACE_QUIET").ok().as_deref());
        let _ = BROAD_LIVE_AT.set(Instant::now() + std::time::Duration::from_secs(quiet));
        trace_out(&format!(
            "trace all: {} natives, logging starts in {quiet} s",
            list.len() - named
        ));
    }
    let table = TRACE_TABLE.get_or_init(|| {
        list.iter()
            .enumerate()
            .map(|(k, (name, _, lead_entity))| Traced {
                name: name.clone(),
                lead_entity: *lead_entity,
                lines: std::sync::atomic::AtomicU32::new(0),
                broad: k >= named,
            })
            .collect()
    });
    let mut hooked = 0;
    let mut broad_failed = 0usize;
    for (index, (name, hash, _)) in list.iter().enumerate().take(table.len()) {
        let broad = index >= named;
        let Some(handler) = crate::native_invoker::resolve_native_handler(*hash) else {
            if !broad {
                trace_out(&format!("trace {name}: native not found"));
            }
            continue;
        };
        // SAFETY: the handler is a function entry from the scan of the game's native stubs.
        match unsafe {
            americasm_hook::EntryDetour::install_safe(
                handler,
                "asi::ability_trace",
                on_traced_native,
                index,
            )
        } {
            Ok(detour) => {
                hooked += 1;
                // Kept for the whole session: never unhooked.
                std::mem::forget(detour);
            }
            Err(_) if broad => broad_failed += 1,
            Err(e) => trace_out(&format!("trace {name}: not hooked: {e}")),
        }
    }
    if broad_failed > 0 {
        trace_out(&format!("trace all: {broad_failed} natives not hooked"));
    }
    hooked
}

/// How often the singleplayer probe reads the abilities.
const SP_POLL_MS: u64 = 200;
/// How long a ped handle is kept before it is asked for again (a character switch changes it).
const SP_PED_KEEP_MS: u64 = 15_000;

struct SpGame {
    ped: Option<NativeGuid>,
}

/// Calls a native's handler directly, as the game's own scripts reach it.
///
/// # Safety
/// On a game script thread, with arguments in the native's own layout.
unsafe fn call_direct(hash: u64, args: &mut NativeCallArgs) -> Option<[u64; 3]> {
    let handler = crate::native_invoker::resolve_native_handler(hash)?;
    let mut ret = crate::native_invoker::AlignedRetBuf::default();
    let mut ctx = NativeCallContext {
        args: args.as_slice().as_ptr(),
        return_value: ret.0.as_mut_ptr(),
        arg_count: args.len() as u32,
        return_count: args.expected_returns(),
        scratch_ptrs: [0; 4],
        scratch_vecs: [[0.0; 4]; 4],
    };
    type Handler = unsafe extern "C" fn(*mut NativeCallContext);
    // SAFETY: the handler came from the scan of the game's own native stubs.
    let f: Handler = unsafe { std::mem::transmute(handler) };
    let _own = crate::native_invoker::OwnCall::enter();
    unsafe { f(&raw mut ctx) };
    Some([ret.0[0], ret.0[1], ret.0[2]])
}

impl Game for SpGame {
    fn call(&mut self, hash: u64, args: &[Arg], ret: Ret) -> Option<u64> {
        let mut a = build_args(args, ret, self.ped, None)?;
        // SAFETY: called from `sp_on_script_run`, on a game script thread.
        unsafe { call_direct(hash, &mut a) }.map(|r| r[0])
    }

    fn hold_pad(&mut self, _hold: PadHold, _ms: u64) {}

    fn hold_key(&mut self, _vk: i32, _ms: u64) {}

    fn hud_mask(&mut self, _mask: u64) {}

    fn pad(&mut self) -> u32 {
        0
    }

    fn vehicle(&mut self) -> (bool, Option<u32>) {
        (false, None)
    }

    fn log(&mut self, line: &str) {
        sp_log(line);
    }
}

/// Clears [`IN_PROBE`] when the probe's own calls are over.
struct ProbeCalls;

impl Drop for ProbeCalls {
    fn drop(&mut self) {
        IN_PROBE.with(|f| f.set(false));
    }
}

/// Singleplayer, before each run of a game script: notes a script seen for the first time and,
/// a few times a second, the abilities when they changed.
///
/// # Safety
/// On a game script thread, from the hook on the script run call.
pub unsafe fn sp_on_script_run(prog_hash: u32) {
    static POLLED_AT: AtomicU64 = AtomicU64::new(0);
    static STATE: Mutex<(Option<(NativeGuid, u64)>, Option<Reading>)> = Mutex::new((None, None));
    CURRENT_PROG.with(|c| c.set(prog_hash));
    if crate::boot_spawn::note_script_seen(prog_hash) {
        sp_log(&format!("seen prog_hash=0x{prog_hash:08x}"));
    }
    let now = unix_ms();
    let last = POLLED_AT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < SP_POLL_MS
        || POLLED_AT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    // Scripts run on several threads: one reading at a time, the others skip theirs.
    let Ok(mut g) = STATE.try_lock() else { return };
    // The probe's own calls are not the game's: keep them out of the trace.
    IN_PROBE.with(|f| f.set(true));
    let _reset = ProbeCalls;
    let (ped, last_reading) = &mut *g;
    if ped.is_none_or(|(_, at)| now.saturating_sub(at) >= SP_PED_KEEP_MS) {
        let mut a = NativeCallArgs::with_returns(2);
        // SAFETY: same contract as this function; the native takes no arguments.
        let guid = unsafe { call_direct(crate::native_hashes::PLAYER_PED_ID, &mut a) }
            .map(|r| NativeGuid([r[0], r[1]]))
            .filter(|g| g.0[0] != 0);
        *ped = guid.map(|g| (g, now));
    }
    let Some((guid, _)) = *ped else { return };
    let r = read(&mut SpGame { ped: Some(guid) });
    if last_reading.is_none_or(|l| l.differs(&r)) {
        sp_log(&format!("change {r}"));
        *last_reading = Some(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_native_past_its_line_budget_stops_growing_the_seen_set() {
        use std::sync::atomic::AtomicU32;
        let seen = Mutex::new(None);
        let lines = AtomicU32::new(0);
        let calls = std::cell::Cell::new(0u32);
        // Arguments that change on every call (a per-frame position, say).
        let claimed = (0..10_000u64)
            .filter(|&i| {
                claim_trace_line(&seen, &lines, 40, || {
                    calls.set(calls.get() + 1);
                    i
                })
            })
            .count();
        assert_eq!(claimed, 40, "exactly the budget is logged");
        assert_eq!(calls.get(), 40, "no key is hashed once the budget is used");
        let len = seen.lock().unwrap().as_ref().map_or(0, |s| s.len());
        assert_eq!(len, 40, "the seen set is bounded by the line budget");
        // The same call twice within budget still logs once.
        let seen = Mutex::new(None);
        let lines = AtomicU32::new(0);
        assert!(claim_trace_line(&seen, &lines, 40, || 7));
        assert!(!claim_trace_line(&seen, &lines, 40, || 7));
        assert_eq!(lines.load(Ordering::Relaxed), 1);
    }

    #[derive(Default)]
    struct Fake {
        enabled: [bool; 2],
        active: [bool; 2],
        amount: [f32; 2],
        pad: u32,
        seated: bool,
        lights: Option<u32>,
        holds: Vec<(PadHold, u64)>,
        keys: Vec<(i32, u64)>,
        hud: Vec<u64>,
        calls: Vec<(u64, Vec<Arg>)>,
        lines: Vec<String>,
        /// The game's clock; `None` stands for a game that does not answer.
        game_ms: Option<u32>,
    }

    impl Game for Fake {
        fn call(&mut self, hash: u64, args: &[Arg], _ret: Ret) -> Option<u64> {
            let k = match args.get(1) {
                Some(Arg::Int(k)) => *k as usize,
                _ => 0,
            };
            match hash {
                IS_SPECIAL_ABILITY_ENABLED => Some(u64::from(self.enabled[k])),
                IS_SPECIAL_ABILITY_ACTIVE => Some(u64::from(self.active[k])),
                GET_SPECIAL_ABILITY_AMOUNT => Some(u64::from(self.amount[k].to_bits())),
                IS_PLAYER_FREE_FOCUSING => Some(0),
                GET_GAME_TIMER => self.game_ms.map(u64::from),
                SPECIAL_ABILITY_SET_ACTIVATE => {
                    self.active[k] = true;
                    self.calls.push((hash, args.to_vec()));
                    Some(0)
                }
                0xDEAD => None,
                _ => {
                    self.calls.push((hash, args.to_vec()));
                    Some(7)
                }
            }
        }

        fn hold_pad(&mut self, hold: PadHold, ms: u64) {
            self.holds.push((hold, ms));
        }

        fn hold_key(&mut self, vk: i32, ms: u64) {
            self.keys.push((vk, ms));
        }

        fn hud_mask(&mut self, mask: u64) {
            self.hud.push(mask);
        }

        fn pad(&mut self) -> u32 {
            self.pad
        }

        fn vehicle(&mut self) -> (bool, Option<u32>) {
            (self.seated, self.lights)
        }

        fn log(&mut self, line: &str) {
            self.lines.push(line.to_owned());
        }
    }

    #[test]
    fn car_steps_wait_for_a_vehicle_then_press_buttons_keys_and_call_the_lights() {
        let steps = parse_steps(CAR_STEPS).expect("car steps");
        assert_eq!(steps[0], Step::WaitVeh(120_000));
        let pad = |buttons, ms| {
            Step::Pad(
                PadHold {
                    buttons,
                    lt: false,
                    rt: false,
                },
                ms,
            )
        };
        assert_eq!(steps.iter().filter(|s| **s == pad(0x0200, 250)).count(), 2);
        assert!(steps.contains(&pad(0x0200, 1500)));
        assert!(steps.contains(&pad(0x0100, 3000)));
        assert!(steps.contains(&Step::Key(0x48, 250)));
        assert!(steps.contains(&Step::Key(0x51, 3000)));
        assert!(steps.contains(&Step::Native {
            hash: SET_VEHICLE_LIGHTS,
            args: vec![Arg::Veh, Arg::Int(2)],
            ret: Ret::Nothing,
        }));
        assert!(steps.contains(&Step::Native {
            hash: SET_VEHICLE_FULLBEAM,
            args: vec![Arg::Veh, Arg::Bool(true)],
            ret: Ret::Nothing,
        }));
        // The radio wheel is tried again with no HUD part hidden, and the usual ones come back.
        let shown = steps.iter().position(|s| *s == Step::Hud(0)).unwrap();
        let back = steps
            .iter()
            .position(|s| *s == Step::Hud(crate::hud_parts::WHEEL_REVEAL_PARTS))
            .unwrap();
        assert!(shown < back);
        assert_eq!(
            steps[shown..back]
                .iter()
                .filter(|s| **s == pad(0x0100, 3000))
                .count(),
            1
        );
        let mut game = Fake::default();
        Runner::new(parse_steps("hud:off;hud:1,2;hud:wheel").unwrap()).step(0, &mut game);
        assert_eq!(
            game.hud,
            vec![0, 0b110, crate::hud_parts::WHEEL_REVEAL_PARTS]
        );
        assert!(parse_steps("hud:x").is_err());
        assert_eq!(steps_for(Some(" CAR ")), Some(Ok(steps.clone())));
        let all = steps_for(Some("all")).unwrap().unwrap();
        let foot = parse_steps(DEFAULT_STEPS).unwrap();
        assert_eq!(all.len(), foot.len() + 1 + steps.len());
        assert_eq!(all[..foot.len()], foot[..]);
        assert_eq!(
            all[foot.len()],
            Step::Mark("get in a vehicle now".to_owned())
        );
        assert_eq!(all[foot.len() + 1..], steps[..]);
    }

    #[test]
    fn steps_wait_for_the_script_thread_but_not_for_ever() {
        assert!(thread_ok(true));
        for _ in 0..OFF_THREAD_LIMIT {
            assert!(!thread_ok(false));
        }
        assert!(thread_ok(false));
        assert!(thread_ok(true));
        assert!(!thread_ok(false));
        // Leave the count as a fresh start for any other test.
        assert!(thread_ok(true));
    }

    #[test]
    fn keys_are_letters_digits_or_codes() {
        assert_eq!(parse_key("h"), Some(0x48));
        assert_eq!(parse_key(" Q "), Some(0x51));
        assert_eq!(parse_key("7"), Some(0x37));
        assert_eq!(parse_key("0x14"), Some(0x14));
        assert_eq!(parse_key("0x0"), None);
        assert_eq!(parse_key("0x100"), None);
        assert_eq!(parse_key("caps"), None);
        assert_eq!(parse_key("-"), None);
        assert!(parse_steps("key:H").is_err());
        assert!(parse_steps("key:HH:100").is_err());
        assert_eq!(parse_steps("key:h:100"), Ok(vec![Step::Key(0x48, 100)]));
    }

    #[test]
    fn a_vehicle_wait_ends_when_seated_or_in_time() {
        let mut game = Fake::default();
        let mut runner = Runner::new(parse_steps("waitveh:5000;key:h:200;state").unwrap());
        runner.step(0, &mut game);
        runner.step(1000, &mut game);
        assert!(game.lines.is_empty() && game.keys.is_empty());
        game.seated = true;
        game.lights = Some(0x100);
        runner.step(1200, &mut game);
        assert_eq!(game.lines[0], "in a vehicle");
        assert_eq!(game.keys, vec![(0x48, 200)]);
        assert!(game.lines.last().unwrap().ends_with("steps done"));
        assert!(game.lines.iter().any(|l| l.ends_with(" lights=0x00000100")));

        let mut game = Fake::default();
        let mut runner = Runner::new(parse_steps("waitveh:5000;state").unwrap());
        runner.step(0, &mut game);
        runner.step(4999, &mut game);
        assert!(game.lines.is_empty());
        runner.step(5000, &mut game);
        assert_eq!(game.lines[0], "no vehicle in time, the steps run on foot");
        assert!(!game.lines[1].contains("lights="));
    }

    #[test]
    fn a_watch_logs_the_lights_when_they_change() {
        let mut game = Fake {
            seated: true,
            lights: Some(0),
            ..Fake::default()
        };
        let mut runner = Runner::new(parse_steps("watch:1000").unwrap());
        runner.step(0, &mut game);
        runner.step(100, &mut game);
        assert_eq!(game.lines.len(), 1);
        game.lights = Some(0x900);
        runner.step(200, &mut game);
        assert!(
            game.lines[1].starts_with("change ") && game.lines[1].ends_with("lights=0x00000900")
        );
        game.lights = None;
        runner.step(300, &mut game);
        assert!(game.lines[2].ends_with("lights=?"));
    }

    #[test]
    fn the_trace_variable_turns_it_on_and_adds_natives() {
        assert_eq!(trace_request(None), None);
        assert_eq!(trace_request(Some(" ")), None);
        assert_eq!(trace_request(Some("0")), None);
        assert_eq!(trace_request(Some("1")), Some(String::new()));
        assert_eq!(
            trace_request(Some(" 0x6AD351829D60F5F1,9408EC238C9C66B2 ")),
            Some("0x6AD351829D60F5F1,9408EC238C9C66B2".to_owned())
        );
    }

    #[test]
    fn default_steps_parse_and_press_both_sticks() {
        let steps = parse_steps(DEFAULT_STEPS).expect("default steps");
        let sticks = PadHold {
            buttons: 0x3000,
            lt: false,
            rt: false,
        };
        assert_eq!(steps[0], Step::Wait(8000));
        assert_eq!(
            steps
                .iter()
                .filter(|s| **s == Step::Pad(sticks, 1500))
                .count(),
            3
        );
        assert!(steps.contains(&Step::Pad(sticks, 250)));
        assert!(steps.contains(&Step::Native {
            hash: SPECIAL_ABILITY_SET_DISABLED,
            args: vec![Arg::Ped, Arg::Int(1), Arg::Bool(true)],
            ret: Ret::Nothing,
        }));
        assert!(steps.contains(&Step::Native {
            hash: SPECIAL_ABILITY_SET_DISABLED,
            args: vec![Arg::Ped, Arg::Int(1), Arg::Bool(false)],
            ret: Ret::Nothing,
        }));
        assert!(steps.contains(&Step::Native {
            hash: CHARGE_SPECIAL_ABILITY,
            args: vec![
                Arg::Ped,
                Arg::Int(0),
                Arg::Float(20.0),
                Arg::Bool(true),
                Arg::Bool(false)
            ],
            ret: Ret::Nothing,
        }));
    }

    #[test]
    fn steps_read_names_hashes_arguments_and_returns() {
        let steps = parse_steps(
            " n:0xA062B76B21937A68:p,i1>b ; n:amount:p,i0>f; n:1234:hABCD,f-1.5 ;pad:lt+rs+0x4:250; mark: hello there ",
        )
        .expect("steps");
        assert_eq!(
            steps,
            vec![
                Step::Native {
                    hash: IS_SPECIAL_ABILITY_ENABLED,
                    args: vec![Arg::Ped, Arg::Int(1)],
                    ret: Ret::Bool,
                },
                Step::Native {
                    hash: GET_SPECIAL_ABILITY_AMOUNT,
                    args: vec![Arg::Ped, Arg::Int(0)],
                    ret: Ret::Float,
                },
                Step::Native {
                    hash: 0x1234,
                    args: vec![Arg::Hash(0xABCD), Arg::Float(-1.5)],
                    ret: Ret::Nothing,
                },
                Step::Pad(
                    PadHold {
                        buttons: 0x2004,
                        lt: true,
                        rt: false
                    },
                    250
                ),
                Step::Mark("hello there".to_owned()),
            ]
        );
    }

    #[test]
    fn a_bad_step_stops_the_whole_list() {
        for bad in [
            "wait:soon",
            "state;jump",
            "n:enabled:p,q1",
            "n:enabled:p>z",
            "n:0:p",
            "pad:ls",
            "pad:nope:100",
            "mark:",
            "",
            " ; ",
        ] {
            assert!(parse_steps(bad).is_err(), "{bad}");
        }
        assert!(steps_for(None).is_none());
        assert!(steps_for(Some("0")).is_none());
        assert!(steps_for(Some(" ")).is_none());
        assert!(steps_for(Some("1")).is_some_and(|s| s.is_ok()));
        assert!(steps_for(Some("state")).is_some_and(|s| s == Ok(vec![Step::State])));
        assert!(steps_for(Some("stat")).is_some_and(|s| s.is_err()));
    }

    #[test]
    fn a_reading_prints_each_ability_and_unknowns() {
        let r = Reading {
            enabled: [Some(true), Some(false)],
            active: [Some(false), None],
            amount: [Some(10.0), None],
            focusing: Some(false),
            pad: 0x3000,
            ..Reading::default()
        };
        assert_eq!(
            r.to_string(),
            "enabled=1/0 active=0/? amount=10.0/? focusing=0 pad=0x3000"
        );
        let mut close = r;
        close.amount[0] = Some(10.04);
        assert!(!r.differs(&close));
        close.amount[0] = Some(10.2);
        assert!(r.differs(&close));
        let mut known = r;
        known.active[1] = Some(false);
        assert!(r.differs(&known));
    }

    #[test]
    fn the_runner_waits_presses_watches_and_calls_in_order() {
        let steps = parse_steps(
            "wait:100;state;pad:ls+rs:1500;watch:300;n:activate:p,i1;n:0xDEAD:p>i;n:77:i3>i;state",
        )
        .unwrap();
        let mut run = Runner::new(steps);
        let mut game = Fake {
            amount: [10.0, 0.0],
            ..Fake::default()
        };
        run.step(0, &mut game);
        assert!(game.lines.is_empty(), "still waiting");
        run.step(50, &mut game);
        assert!(game.lines.is_empty());
        run.step(100, &mut game);
        assert_eq!(game.holds.len(), 1);
        assert_eq!(game.holds[0].1, 1500);
        assert_eq!(game.lines.len(), 3, "{:?}", game.lines);
        assert!(game.lines[0].starts_with("state enabled=0/0 active=0/0 amount=10.0/0.0"));
        assert!(game.lines[1].starts_with("pad hold buttons=0x3000"));
        assert!(game.lines[2].starts_with("watch "));
        // Nothing changed: a watch tick logs nothing.
        run.step(200, &mut game);
        assert_eq!(game.lines.len(), 3);
        // The press arrives and an ability starts: one line for the change.
        game.pad = 0x3000;
        game.active[1] = true;
        run.step(250, &mut game);
        assert_eq!(game.lines.len(), 4);
        assert!(game.lines[3].starts_with("change enabled=0/0 active=0/1"));
        assert!(game.lines[3].ends_with("pad=0x3000"));
        run.step(300, &mut game);
        assert_eq!(game.lines.len(), 4);
        assert!(!run.done());
        // The watch ends; the calls and the last reading follow in one tick.
        game.active[1] = false;
        run.step(400, &mut game);
        assert_eq!(
            game.calls,
            vec![
                (SPECIAL_ABILITY_SET_ACTIVATE, vec![Arg::Ped, Arg::Int(1)]),
                (0x77, vec![Arg::Int(3)])
            ]
        );
        let tail: Vec<&str> = game.lines[4..].iter().map(String::as_str).collect();
        assert!(tail[0].starts_with("change "), "{tail:?}");
        assert!(tail[1].ends_with("-> called"), "{tail:?}");
        assert!(tail[2].ends_with("-> not called"), "{tail:?}");
        assert!(tail[3].ends_with("-> 7"), "{tail:?}");
        assert!(
            tail[4].starts_with("state enabled=0/0 active=0/1"),
            "{tail:?}"
        );
        assert_eq!(tail[5], "steps done");
        assert!(run.done());
        run.step(500, &mut game);
        assert_eq!(game.lines.len(), 10, "nothing after the end");
    }

    #[test]
    fn expect_passes_on_a_value_seen_at_any_time_in_the_last_watch() {
        let steps = parse_steps(
            "watch:300;expect:active1=1;expect:active1=0;expect:active0=1;expect:enabled0=0;\
             state;expect:active1=1;expect:Focusing=0",
        )
        .unwrap();
        assert_eq!(
            steps[1],
            Step::Expect {
                field: 3,
                value: true
            }
        );
        let mut run = Runner::new(steps);
        let mut game = Fake::default();
        run.step(0, &mut game);
        // The ability is on for a moment in the middle of the watch, and off again at its end.
        game.active[1] = true;
        run.step(100, &mut game);
        game.active[1] = false;
        run.step(200, &mut game);
        run.step(300, &mut game);
        let verdicts: Vec<&str> = game
            .lines
            .iter()
            .filter(|l| l.contains(" expect "))
            .map(String::as_str)
            .collect();
        assert_eq!(
            verdicts,
            vec![
                "PASS expect active1=1",
                "PASS expect active1=0",
                "FAIL expect active0=1",
                "PASS expect enabled0=0",
                // A `state` starts a new span: the earlier moment no longer counts.
                "FAIL expect active1=1",
                "PASS expect focusing=0",
            ]
        );
        for bad in ["expect:active2=1", "expect:active1", "expect:active1=yes"] {
            assert!(parse_steps(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn never_passes_only_when_no_reading_of_the_span_had_the_value() {
        let steps = parse_steps(
            "watch:200;never:active1=1;watch:200;watchon:200;never:active1=1;never:active0=1;\
             expect:active1=1",
        )
        .unwrap();
        assert_eq!(steps[2], Step::Watch(200));
        assert_eq!(steps[3], Step::WatchOn(200));
        let mut run = Runner::new(steps);
        let mut game = Fake::default();
        // First span: the ability stays off.
        run.step(0, &mut game);
        run.step(100, &mut game);
        run.step(200, &mut game);
        // Second span: on for a moment in its first watch, off through the `watchon`.
        game.active[1] = true;
        run.step(300, &mut game);
        game.active[1] = false;
        run.step(400, &mut game);
        run.step(500, &mut game);
        run.step(600, &mut game);
        let verdicts: Vec<&str> = game
            .lines
            .iter()
            .filter(|l| l.starts_with("PASS") || l.starts_with("FAIL"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            verdicts,
            vec![
                "PASS never active1=1",
                // `watchon` kept the span, so the earlier moment still counts.
                "FAIL never active1=1",
                "PASS never active0=1",
                "PASS expect active1=1",
            ]
        );
        for bad in ["never:active2=1", "never:active1", "watchon:x"] {
            assert!(parse_steps(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pace_compares_the_games_clock_with_real_time_over_the_last_watch() {
        let steps = parse_steps("pace:90;watch:1000;pace:90;watch:1000;pace:90;pace:40").unwrap();
        assert_eq!(steps[0], Step::Pace(90));
        let mut run = Runner::new(steps);
        let mut game = Fake {
            game_ms: Some(u32::MAX - 100),
            ..Fake::default()
        };
        // First watch: the game's clock keeps up, and wraps on the way.
        run.step(0, &mut game);
        game.game_ms = Some(399);
        run.step(500, &mut game);
        game.game_ms = Some(889);
        run.step(1000, &mut game);
        // Second watch: slow motion, half speed.
        game.game_ms = Some(889 + 500);
        run.step(2000, &mut game);
        let lines: Vec<&str> = game
            .lines
            .iter()
            .filter(|l| l.contains("pace"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            lines,
            vec![
                "FAIL pace>=90 got=?",
                "pace game_ms=990 wall_ms=1000 percent=99 ticks=2 frames=0 stopped=0 threads=0 \
                 refused=0 scale_min=?",
                "PASS pace>=90 got=99",
                "pace game_ms=500 wall_ms=1000 percent=50 ticks=1 frames=0 stopped=0 threads=0 \
                 refused=0 scale_min=?",
                "FAIL pace>=90 got=50",
                "PASS pace>=40 got=50",
            ]
        );
        for bad in ["pace:0", "pace:101", "pace:x"] {
            assert!(parse_steps(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_game_without_a_clock_gets_no_pace_line_and_a_failed_verdict() {
        let mut run = Runner::new(parse_steps("watch:100;pace:90").unwrap());
        let mut game = Fake::default();
        run.step(0, &mut game);
        run.step(100, &mut game);
        assert!(!game.lines.iter().any(|l| l.starts_with("pace ")));
        assert!(game.lines.contains(&"FAIL pace>=90 got=?".to_owned()));
    }

    #[test]
    fn the_highlight_checks_press_three_times_and_end_in_one_verdict() {
        let on = steps_for(Some("highlight-on")).unwrap().unwrap();
        let off = steps_for(Some("Highlight-Off")).unwrap().unwrap();
        let presses = |steps: &[Step]| steps.iter().filter(|s| matches!(s, Step::Pad(..))).count();
        assert_eq!(presses(&on), 3);
        assert_eq!(presses(&off), 3);
        // The presses are one span: a `watch`, then only `watchon`.
        assert_eq!(
            off.iter().filter(|s| matches!(s, Step::WatchOn(_))).count(),
            2
        );
        assert_eq!(
            on.iter().filter(|s| matches!(s, Step::WatchOn(_))).count(),
            2
        );
        // Both measure the clock at rest; the "on" check measures it again with the ability on.
        assert_eq!(
            off.iter().filter(|s| matches!(s, Step::Pace(90))).count(),
            1
        );
        assert_eq!(on.iter().filter(|s| matches!(s, Step::Pace(90))).count(), 2);
        assert!(on.contains(&Step::Expect {
            field: 3,
            value: true
        }));
        assert!(off.contains(&Step::Never {
            field: 3,
            value: true
        }));
        assert!(!off.iter().any(|s| matches!(s, Step::Expect { .. })));
    }

    #[test]
    fn traced_calls_are_told_apart_by_script_and_values_not_by_entity_handle() {
        let a = trace_key(3, 0x1111, &[0xAAAA, 0xBBBB, 1, 0], true);
        // The same ped under a new handle is the same call.
        assert_eq!(a, trace_key(3, 0x1111, &[0xCCCC, 0xDDDD, 1, 0], true));
        assert_ne!(a, trace_key(3, 0x1111, &[0xAAAA, 0xBBBB, 0, 0], true));
        assert_ne!(a, trace_key(3, 0x2222, &[0xAAAA, 0xBBBB, 1, 0], true));
        assert_ne!(a, trace_key(4, 0x1111, &[0xAAAA, 0xBBBB, 1, 0], true));
        // Without a leading entity every cell counts.
        assert_ne!(
            trace_key(3, 0x1111, &[0xAAAA, 0xBBBB, 1, 0], false),
            trace_key(3, 0x1111, &[0xCCCC, 0xDDDD, 1, 0], false)
        );
    }

    #[test]
    fn the_trace_list_takes_extra_hashes_once() {
        let base = trace_list("");
        assert_eq!(base.len(), TRACED.len());
        let more = trace_list("0x924B1FEF0B26A913, nope, 0, 924b1fef0b26a913,A062B76B21937A68");
        assert_eq!(more.len(), TRACED.len() + 1);
        let last = more.last().unwrap();
        assert_eq!(last.1, 0x924B_1FEF_0B26_A913);
        assert!(!last.2);
        assert_eq!(last.0, "0x924b1fef0b26a913");
        // A `+` marks a leading entity, and `car` adds the car list once.
        let car = trace_list(" car, +0x1234, CAR, 6AD351829D60F5F1");
        assert_eq!(car.len(), TRACED.len() + CAR_TRACED.len() + 1);
        assert_eq!(
            car.last().unwrap(),
            &("0x0000000000001234".to_owned(), 0x1234, true)
        );
        assert!(car.contains(&("lights".to_owned(), SET_VEHICLE_LIGHTS, true)));
        assert!(car.contains(&("control_pressed".to_owned(), 0x6A8D_A5B5_0C5D_E432, false)));
    }

    #[test]
    fn all_asks_for_every_native_after_a_quiet_time() {
        assert!(wants_all("all"));
        assert!(wants_all(" car, ALL ,0x1234"));
        assert!(!wants_all("car,0x1234"));
        assert!(!wants_all("tall"));
        // "all" is not a hash, so the named list stays as it was.
        assert_eq!(trace_list("all").len(), trace_list("").len());
        assert_eq!(broad_quiet_secs(None), 90);
        assert_eq!(broad_quiet_secs(Some(" 30 ")), 30);
        assert_eq!(broad_quiet_secs(Some("soon")), 90);
    }

    #[test]
    fn a_ped_argument_takes_two_cells_and_needs_a_ped() {
        let args = [Arg::Ped, Arg::Int(1), Arg::Bool(true), Arg::Float(1.0)];
        assert!(build_args(&args, Ret::Nothing, None, None).is_none());
        let built = build_args(&args, Ret::Bool, Some(NativeGuid([0x11, 0x22])), None).unwrap();
        assert_eq!(
            built.as_slice(),
            &[0x11, 0x22, 1, 1, u64::from(1.0f32.to_bits())]
        );
        assert_eq!(built.expected_returns(), 1);
        assert_eq!(
            build_args(&[Arg::Int(0)], Ret::Nothing, None, None)
                .unwrap()
                .expected_returns(),
            0
        );
    }
}

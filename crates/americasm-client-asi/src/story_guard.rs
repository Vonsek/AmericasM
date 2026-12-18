//! Keeps the game's main story script from changing the multiplayer world.
//!
//! The script runs in multiplayer for the controls that hang off it (the radio wheel, and the
//! highlight and focus abilities; see `boot_spawn::STORY_MAIN_SCRIPT`). Left alone it also does
//! what it does at the start of a story: it swaps the player's character for the story's own,
//! moves the player, and sets the game's clock, speed and weather. Seen live, that put the
//! player under the ground on arrival and had the server pull the player back over and over.
//!
//! So the entry of each native in [`GUARDED`] is hooked, and a call that comes from the story
//! script is dropped before it runs ([`Rule::Skip`]) or only logged ([`Rule::Watch`]). Calls
//! from the client itself and from server scripts go through untouched. The first calls of
//! each kind are logged as `story_guard`, so a game run shows what the script tried.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::boot_spawn::STORY_MAIN_SCRIPT;

/// What happens to a guarded native when the story script calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Dropped: the native does not run. Only for natives that return nothing.
    Skip,
    /// Runs, and is logged: something to look at if the script still misbehaves.
    Watch,
    /// "Give this character an ability": dropped when the server hides that ability, logged
    /// otherwise (the line shows the script got as far as handing its abilities out).
    AbilityKind,
}

/// One guarded native: a name for the log, its hash, what to do, and whether the story script
/// may run at all when this one could not be hooked.
#[derive(Clone, Copy, Debug)]
pub struct Guarded {
    pub name: &'static str,
    pub hash: u64,
    pub rule: Rule,
    pub must: bool,
}

const fn skip(name: &'static str, hash: u64, must: bool) -> Guarded {
    Guarded {
        name,
        hash,
        rule: Rule::Skip,
        must,
    }
}

const fn watch(name: &'static str, hash: u64) -> Guarded {
    Guarded {
        name,
        hash,
        rule: Rule::Watch,
        must: false,
    }
}

/// The natives the story script is kept from, or watched at.
pub const GUARDED: &[Guarded] = &[
    // The game's speed and pause: multiplayer runs at one speed for everyone.
    skip("set_time_scale", 0xAF7A_B7A9_697D_509F, true),
    skip("set_game_paused", 0xD74E_21B5_0513_F772, false),
    // The player's character: the server's, never the story's.
    skip("set_player_model", 0x895C_EAF9_12BF_C7FF, true),
    // Where the player is: the server's spawn and the player's own feet decide.
    skip("set_entity_coords", 0xF9F5_FD94_F97B_C258, true),
    skip("set_entity_coords_no_offset", 0x53E2_5C7A_DC65_CCAE, true),
    skip(
        "set_entity_coords_and_heading",
        0x41ED_1695_DFC4_1002,
        false,
    ),
    skip(
        "set_entity_coords_and_heading_no_offset",
        0xA3DF_0FC3_F6E7_1CA9,
        false,
    ),
    skip(
        "set_entity_coords_no_offset_deferred",
        0x8A3B_B2FC_B350_7760,
        false,
    ),
    skip("start_player_teleport", 0xA122_59A4_2077_DD3A, true),
    // Not named in any table, but shaped like the calls above (a character, a place, flags):
    // the story's start still took a seated player out of their car by a call that ended in
    // the engine's set-position.
    skip(
        "set_entity_coords_and_heading_b",
        0x15BC_F836_1608_42C5,
        false,
    ),
    skip("set_ped_coords_b", 0x2DD6_45A5_98C5_7886, false),
    skip("set_player_coords_b", 0x255C_369E_3095_3857, false),
    skip(
        "network_resurrect_local_player",
        0x557C_5304_15DC_3B61,
        false,
    ),
    // The call the story script's timed start makes: it takes the player out of the car, puts
    // them at the story's first place and has the game clear the cars around them a frame later.
    skip(
        "network_resurrect_local_player_b",
        0x38A1_A230_BEAB_4827,
        false,
    ),
    // What is streamed in follows the player, not a story scene somewhere else.
    skip("set_focus_pos_and_vel", 0x99BA_BF1D_DA09_1077, false),
    // Time of day and weather come from the server.
    skip("set_clock_time", 0x04D2_1127_C5AD_3A60, false),
    skip("advance_clock_time_to", 0x1772_F4E2_FE7B_8AF5, false),
    skip("pause_clock", 0x6D40_C881_B2E5_A6F3, false),
    skip("set_weather_type", 0x01F6_A4A5_A6E8_B0E5, false),
    skip("set_weather_type_frozen", 0x247E_EB50_28B5_3208, false),
    // What the script does to the player when its story starts, about 45 s in: out of the car,
    // tasks cleared, its own camera on. None of it in multiplayer.
    skip("clear_ped_tasks_immediately", 0x834C_DF67_555C_B075, false),
    skip("resurrect_ped", 0x7463_9FCA_8E43_717C, false),
    skip("warp_ped_out_of_vehicle", 0x44C8_8ED0_1F49_E127, false),
    skip("render_script_cams", 0x1B6B_D1B0_CCD7_EE98, false),
    skip("freeze_entity_position", 0x294E_68AB_8261_0485, false),
    skip("set_entity_visible", 0x37B2_7ED0_E86B_4B03, false),
    skip("set_everyone_ignore_player", 0x76DA_47AD_CB9C_F589, false),
    // The cars and people around the player: the server's, and other players'. Seen live, the
    // story's start deleted every car near the player at once.
    skip("clear_area", 0x1588_2A4E_C477_D569, false),
    skip(
        "disable_ambient_road_population",
        0x577D_A37A_3923_3D5C,
        false,
    ),
    skip(
        "set_all_vehicle_generators_active_in_area",
        0x62AF_3F33_444E_CB04,
        false,
    ),
    skip(
        "set_all_vehicle_generators_disabled_for_volume",
        0x0F2D_2B4A_BDB0_0346,
        false,
    ),
    skip("delete_all_trains", 0x7A0E_8008_5CED_F5EC, false),
    skip(
        "set_vehicle_density_this_frame",
        0x03D8_4ECC_9F9C_8B14,
        false,
    ),
    skip(
        "set_random_vehicle_density_this_frame",
        0x6F1E_15F3_E06E_2BBB,
        false,
    ),
    skip(
        "set_parked_vehicle_density_this_frame",
        0xC729_E2B5_0120_5689,
        false,
    ),
    skip("set_ped_density_this_frame", 0x20E1_0293_D13A_DD21, false),
    skip(
        "set_ambient_ped_density_this_frame",
        0x1DF5_91DA_54F2_AAC0,
        false,
    ),
    skip(
        "set_scenario_ped_density_this_frame",
        0x5E3F_C767_85AA_9EBC,
        false,
    ),
    Guarded {
        name: "set_ability_kind",
        hash: crate::story_abilities::SET_ABILITY_KIND,
        rule: Rule::AbilityKind,
        must: false,
    },
    watch("set_entity_invincible", 0x3BD9_0347_5A3C_78C9),
    watch("set_entity_heading", 0xBA3B_9AE4_30D4_63F9),
    watch("set_entity_velocity", 0x9169_2E90_E366_4484),
    watch("task_warp_ped_into_vehicle", 0xEE3A_097B_6582_F6EB),
    watch("set_ped_into_vehicle", 0x61E3_F9C2_08A4_F29D),
    watch("new_load_scene_start_sphere", 0x40D0_E830_AEC0_755A),
    // How the story's own character comes and goes, and what else may carry the player along.
    watch("change_player_to_ped", 0x0AB7_68C9_0340_657C),
    watch("force_spawn_perschar", 0x8866_8B8D_F352_3C56),
    watch("force_despawn_perschar", 0x093C_2D78_84DF_B077),
    watch("delete_perschar", 0xB2A0_083F_0388_3A4B),
    watch("delete_ped", 0x066C_9A3A_33F1_0EBF),
    watch("task_enter_anim_scene", 0xF9BD_99BB_3DCD_64FD),
    watch("play_entity_scripted_anim", 0xB818_030E_885E_113A),
    watch("attach_entity_to_entity", 0x54F8_6920_9464_42C7),
    watch("place_entity_on_ground_properly", 0x6188_D2D6_6A78_6EC4),
    watch("update_player_teleport", 0x8D34_043E_3C62_31B9),
    watch("task_go_straight_to_coord", 0xB0E1_9074_2894_A84B),
    watch("set_perschar_schedule", 0x513A_2986_E782_9A0C),
    watch("reset_perschar_schedule", 0x6D32_BF93_74BB_D8C5),
    watch("revive_perschar", 0x687E_ADEA_B657_3D32),
    // The story's own screen fades: in multiplayer its timed start fades the screen out and
    // never back in (black screen on reconnect, SixLife report 2026-12-17). Fades a resource
    // asks for are the client's own calls and are not guarded. Before the world is ready the
    // fade is only watched (see `fade_waits_for_world`).
    skip("initiate_screen_fade_out", 0xF9D8_9F59_6FC8_A650, false),
    watch("revoke_screen_fade_out", 0x4CEE_DCC2_4AA1_0604),
    watch("enable_ambient_road_population", 0x1ADD_715E_436F_420B),
    watch("instantly_fill_vehicle_population", 0xCFD9_4ED0_E00F_F24B),
    watch("instantly_fill_ped_population", 0xF06B_837E_B8A6_338C),
    watch("set_all_vehicle_generators_active", 0x775F_D3DB_C2A6_9191),
    watch("delete_vehicle", 0x73B5_8F07_1DF5_6F62),
    watch("ped_place_c", 0x82DF_A1E1_71C3_1EAE),
    watch("ped_place_d", 0x15D5_3BB6_A638_5290),
    watch("entity_place_e", 0x7B39_70EC_BECF_5106),
];

/// What a call of the client's own to a guarded native does to where the player is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OwnMove {
    /// Nothing.
    None,
    /// Moves an entity to the place in the call.
    To([f32; 3]),
    /// Moves a character, the call does not say where to.
    Somewhere,
}

/// What a call to the guarded native `name` with the arguments `cells` does to where the
/// player is, when the client or a server script makes it (`story_moves` then lets the jump be).
pub fn own_move(name: &str, cells: &[u64]) -> OwnMove {
    if name.starts_with("set_entity_coords") || name == "set_ped_coords_b" {
        // (entity, entity, x|y, z, ...): the entity takes two cells, the place two.
        return match (cells.get(2), cells.get(3)) {
            (Some(xy), Some(z)) => {
                let to = [
                    f32::from_bits(*xy as u32),
                    f32::from_bits((*xy >> 32) as u32),
                    f32::from_bits(*z as u32),
                ];
                if to.iter().all(|c| c.is_finite()) {
                    OwnMove::To(to)
                } else {
                    OwnMove::Somewhere
                }
            }
            _ => OwnMove::Somewhere,
        };
    }
    match name {
        "start_player_teleport"
        | "update_player_teleport"
        | "network_resurrect_local_player"
        | "network_resurrect_local_player_b"
        | "resurrect_ped"
        | "set_player_coords_b"
        | "change_player_to_ped" => OwnMove::Somewhere,
        _ => OwnMove::None,
    }
}

/// What the guard does with one call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not the story script's call, or one it may make: runs as it is.
    Run,
    /// Dropped.
    Skip,
    /// Runs, and is logged.
    Watch,
}

/// The verdict for a call to a native under `rule`.
///
/// `running` is the game script this thread is running, `own_call` whether the client itself is
/// making the call (its calls happen on the same thread, after a script has run), `hidden` the
/// ability slots the server hides, one bit each, and `cells` the call's arguments.
pub fn verdict(rule: Rule, running: u32, own_call: bool, hidden: u8, cells: &[u64]) -> Verdict {
    if own_call || running != STORY_MAIN_SCRIPT {
        return Verdict::Run;
    }
    match rule {
        Rule::Skip => Verdict::Skip,
        Rule::Watch => Verdict::Watch,
        // (ped, ped, kind, slot): the character takes two cells.
        Rule::AbilityKind => match cells.get(3) {
            Some(slot) if *slot < 8 && hidden & (1 << *slot) != 0 => Verdict::Skip,
            _ => Verdict::Watch,
        },
    }
}

thread_local! {
    /// The game script this thread is running, from the script run hook.
    static RUNNING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The script run hook, on a game script thread: the script about to run there.
pub fn note_running_script(prog_hash: u32) {
    RUNNING.with(|c| c.set(prog_hash));
}

/// True while the story script is the one making a call on this thread: it is the script
/// running here, and the call is not one the client or a server script makes.
pub fn story_is_calling() -> bool {
    RUNNING.with(std::cell::Cell::get) == STORY_MAIN_SCRIPT && !crate::native_invoker::in_own_call()
}

/// Test only (`AMERICASM_STORY_SCENES=on`): the story script's scenes start after all.
static SCENES_ALLOWED: AtomicBool = AtomicBool::new(false);
static SCENES_DROPPED: AtomicU32 = AtomicU32::new(0);
/// How many dropped scenes get a log line.
const SCENE_LINES: u32 = 20;

/// Whether the test setting `AMERICASM_STORY_SCENES` lets the story script's scenes start.
pub fn scenes_allowed(env: Option<&str>) -> bool {
    env.is_some_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("on") || v == "1"
    })
}

/// The scene start hook, on a game script thread: true when the scene about to start is the
/// story script's and must not start. Counts and logs the scenes dropped.
pub fn drops_scene() -> bool {
    if !story_is_calling() || SCENES_ALLOWED.load(Ordering::Relaxed) {
        return false;
    }
    let n = SCENES_DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= SCENE_LINES {
        crate::diag_log::log("story_guard", &format!("scene dropped n={n}"));
    }
    true
}

/// Set once every hook the story script may not run without is in place.
static READY: AtomicBool = AtomicBool::new(false);
/// The ability slots the server hides, one bit each.
static HIDDEN_SLOTS: AtomicU8 = AtomicU8::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
static WATCHED: AtomicU64 = AtomicU64::new(0);

/// True once the story script may run: its guard is in place.
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// Tells the guard which ability slots the server hides.
pub fn set_hidden_slots(off: [bool; crate::story_abilities::SLOTS]) {
    let mut bits = 0u8;
    for (slot, off) in off.iter().enumerate() {
        if *off {
            bits |= 1 << slot;
        }
    }
    HIDDEN_SLOTS.store(bits, Ordering::Relaxed);
}

/// Test only: guarded natives the story script may call after all, as a bit per table index.
static LET_THROUGH: AtomicU64 = AtomicU64::new(0);

/// Test only: the table indexes named in `list` (names from [`GUARDED`], separated by commas),
/// as bits. `AMERICASM_STORY_GUARD_ALLOW` takes such a list, to find out in a game run which
/// dropped call the story script cannot do without: a native on it is watched, not dropped.
pub fn let_through_bits(list: &str) -> u64 {
    let mut bits = 0u64;
    for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        // Only the first 64 entries can be named: the dropped calls that matter are there.
        if let Some(index) = GUARDED
            .iter()
            .position(|g| g.name.eq_ignore_ascii_case(name))
            && index < 64
        {
            bits |= 1 << index;
        }
    }
    bits
}

/// Calls of the story script dropped and watched so far.
pub fn counts() -> (u64, u64) {
    (
        SKIPPED.load(Ordering::Relaxed),
        WATCHED.load(Ordering::Relaxed),
    )
}

/// Most argument cells of a call that are read and logged.
const MAX_CELLS: usize = 10;
/// Most log lines one guarded native gets.
const MAX_LINES: u32 = 40;

static LINES: [AtomicU32; 128] = [const { AtomicU32::new(0) }; 128];
static SEEN: Mutex<Option<std::collections::HashSet<u64>>> = Mutex::new(None);

const _: () = assert!(GUARDED.len() <= 128);

/// Entry of a guarded native.
fn on_guarded_native(regs: &mut americasm_hook::HookRegs, index: usize) {
    let Some(g) = GUARDED.get(index) else {
        return;
    };
    let running = RUNNING.with(std::cell::Cell::get);
    let own = crate::native_invoker::in_own_call();
    // The usual case, as cheap as it gets: not the story script's call, and no move of ours.
    if (running != STORY_MAIN_SCRIPT && !own) || (own && own_move(g.name, &[]) == OwnMove::None) {
        return;
    }
    let mut cells = [0u64; MAX_CELLS];
    let mut n = 0;
    let ctx = regs.rcx as usize;
    if crate::discovery::is_readable_range(ctx, 0x18) {
        // SAFETY: 0x18 readable bytes checked above: the argument pointer and the two counts.
        let (args, argc) = unsafe {
            (
                (ctx as *const usize).read_unaligned(),
                ((ctx + 0x10) as *const u32).read_unaligned() as usize,
            )
        };
        let want = argc.min(MAX_CELLS);
        if want > 0 && crate::discovery::is_readable_range(args, want * 8) {
            for (k, c) in cells.iter_mut().enumerate().take(want) {
                // SAFETY: `want` cells readable, checked above.
                *c = unsafe { ((args + k * 8) as *const u64).read_unaligned() };
            }
            n = want;
        }
    }
    if own {
        // The client's or a server script's own move: the place it sends the player to is theirs.
        match own_move(g.name, &cells[..n]) {
            OwnMove::None => {}
            OwnMove::To(to) => crate::story_moves::note_own_move(Some(to)),
            OwnMove::Somewhere => crate::story_moves::note_own_move(None),
        }
        return;
    }
    let hidden = HIDDEN_SLOTS.load(Ordering::Relaxed);
    let mut v = verdict(g.rule, running, false, hidden, &cells[..n]);
    if v == Verdict::Skip && index < 64 && LET_THROUGH.load(Ordering::Relaxed) & (1 << index) != 0 {
        v = Verdict::Watch;
    }
    if v == Verdict::Skip && fade_waits_for_world(g.name, WORLD_READY.load(Ordering::Relaxed)) {
        v = Verdict::Watch;
    }
    if v == Verdict::Skip
        && acts_on_one_entity(g.name)
        && !others_held()
        && !names_old_player(&cells[..n])
        && let Ok(local_ref) = LOCAL_REF.lock().map(|r| *r)
        && story_call_spares_player(
            g.name,
            &cells[..n],
            LOCAL_PED.load(Ordering::Relaxed),
            live_local_ped(),
            local_ref,
            LOCAL_SEATED.load(Ordering::Relaxed),
        )
    {
        v = Verdict::Watch;
    }
    let now = guard_ms();
    if g.name == "resurrect_ped"
        && resurrects_someone_else(&cells[..n], LOCAL_REF.lock().map_or([0; 2], |r| r.1))
    {
        // The story brings back a character that is not the player's current one (its remade
        // protagonist, or the player's old character), whether the call itself ran or was
        // dropped: its death sequence, which ends only after its fade-out.
        LAST_OTHER_RESURRECT_MS.store(now.max(1), Ordering::Relaxed);
    }
    if v == Verdict::Skip
        && death_fade_runs(
            g.name,
            now,
            LAST_OTHER_RESURRECT_MS.load(Ordering::Relaxed),
            LAST_DEATH_FADE_MS.load(Ordering::Relaxed),
        )
    {
        v = Verdict::Watch;
        LAST_DEATH_FADE_MS.store(now.max(1), Ordering::Relaxed);
        DEATH_FADE_BACK.store(false, Ordering::Relaxed);
        crate::diag_log::log(
            "story_guard",
            "death fade let through: the story brought its own character back, its death sequence may finish",
        );
    }
    if g.name == "revoke_screen_fade_out"
        && LAST_DEATH_FADE_MS.load(Ordering::Relaxed) != 0
        && !DEATH_FADE_BACK.swap(true, Ordering::Relaxed)
    {
        crate::diag_log::log(
            "story_guard",
            &format!(
                "death fade: the story faded back in after {} ms",
                now.saturating_sub(LAST_DEATH_FADE_MS.load(Ordering::Relaxed))
            ),
        );
    }
    match v {
        Verdict::Run => return,
        Verdict::Skip => {
            regs.skip_call = 1;
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            if is_respawn_native(g.name) || g.name == "resurrect_ped" {
                LAST_RESPAWN_TRY_MS.store(guard_ms(), Ordering::Relaxed);
            }
        }
        Verdict::Watch => {
            WATCHED.fetch_add(1, Ordering::Relaxed);
        }
    }
    if is_story_death_step(g.name) {
        note_story_death_step();
    }
    // One line per different call, and not many per native: some come every frame.
    let key = crate::ability_probe::trace_key(index, running, &cells[..n], false);
    {
        let Ok(mut seen) = SEEN.lock() else {
            return;
        };
        if !seen.get_or_insert_with(Default::default).insert(key) {
            return;
        }
    }
    if LINES[index].fetch_add(1, Ordering::Relaxed) >= MAX_LINES {
        return;
    }
    let shown: Vec<String> = cells[..n].iter().map(|c| format!("{c:#x}")).collect();
    crate::diag_log::log(
        "story_guard",
        &format!(
            "{} {} cells=[{}]",
            if v == Verdict::Skip { "skip" } else { "watch" },
            g.name,
            shown.join(",")
        ),
    );
}

/// The local player's character, for the engine hooks. Set by the client's tick.
/// The world is ready for this session (set by the client's tick).
static WORLD_READY: AtomicBool = AtomicBool::new(false);

/// Sets whether the world is ready; the story's fade-out is only dropped once it is.
pub fn set_world_ready(ready: bool) {
    WORLD_READY.store(ready, Ordering::Relaxed);
}

/// The story's screen fade-out is dropped only after the world is ready. During the first load
/// it runs as in 3.6.0: dropping it there was followed by a GPU device hang on LarpCity AMD
/// (RX 7900 XTX), 1.6 s after the second dropped fade, in every run (SixLife report 2026-12-18).
/// The black screen it caused on reconnect comes long after the world is ready.
fn fade_waits_for_world(name: &str, world_ready: bool) -> bool {
    name == "initiate_screen_fade_out" && !world_ready
}

static LOCAL_PED: AtomicUsize = AtomicUsize::new(0);
static ENGINE_MOVES_SKIPPED: AtomicU64 = AtomicU64::new(0);
static ENGINE_LINES: [AtomicU32; ENGINE_HOOKS.len()] =
    [const { AtomicU32::new(0) }; ENGINE_HOOKS.len()];
/// Engine hooks named in `AMERICASM_STORY_GUARD_ALLOW`: logged, never skipped. One bit each.
static ENGINE_LET_THROUGH: AtomicU32 = AtomicU32::new(0);

/// Tells the guard which character is the local player's (0: none).
pub fn set_local_ped(ped: usize) {
    LOCAL_PED.store(ped, Ordering::Relaxed);
}

/// The script reference (two cells) of the local player's character, and which character it
/// was read from: a model swap makes a new character with a new reference.
static LOCAL_REF: Mutex<(usize, [u64; 2])> = Mutex::new((0, [0; 2]));
/// The local player sits in a vehicle: then no story move of any entity is let through, since
/// the one moved can be the player's car.
static LOCAL_SEATED: AtomicBool = AtomicBool::new(true);

/// True when the reference of the character `ped` is not known yet.
pub fn local_ref_needed(ped: usize) -> bool {
    ped != 0 && LOCAL_REF.lock().is_ok_and(|r| r.0 != ped)
}

/// Tells the guard the script reference of the local player's character `ped`.
/// A living character keeps its reference, so a different one read for the player means the
/// character changed: the earlier one is kept as an old character, also when the change was not
/// a swap the guard was told of.
pub fn set_local_ref(ped: usize, cells: [u64; 2]) {
    if let Ok(mut r) = LOCAL_REF.lock() {
        if r.1 != [0, 0] && r.1 != cells {
            remember_old_ref(r.1);
        }
        if r.1 != cells && cells != [0, 0] {
            // The player's reference, in the form the story's calls show it, to match their cells.
            crate::diag_log::log(
                "story_guard",
                &format!("player ref cells=[{:#x},{:#x}]", cells[0], cells[1]),
            );
        }
        *r = (ped, cells);
    }
}

/// Tells the guard the script reference of the player's character that a model swap is about to
/// destroy. Read at the swap itself: when the swap came before the client tick had learned that
/// reference (a swap before `world_ready`), the story script's death on the old character was
/// taken for a call on someone else and ran (SixLife report on 3.6.2: `watch resurrect_ped`).
pub fn note_old_player_ref(cells: [u64; 2]) {
    if cells != [0, 0] {
        remember_old_ref(cells);
    }
}

/// Tells the guard whether the local player sits in a vehicle.
pub fn set_local_seated(seated: bool) {
    LOCAL_SEATED.store(seated, Ordering::Relaxed);
}

/// Where the game keeps its pointer to the local player's character (0: unknown). Read at the
/// call itself: a model swap makes a new character between two client ticks, and the story
/// script places it at once, before the tick has learned its reference (3.1.0: a player in the
/// Creator was moved out of it on every swap).
static LOCAL_PLAYER_SLOT: AtomicUsize = AtomicUsize::new(0);
/// When the local player's character last changed ([`guard_ms`]; 0: never).
static LAST_LOCAL_SWAP_MS: AtomicU64 = AtomicU64::new(0);
/// No story call on another entity runs this soon after the player's character changed.
const AFTER_SWAP_HOLD_MS: u64 = 5_000;

/// Tells the guard where the game keeps its pointer to the local player's character.
pub fn set_local_player_slot(addr: usize) {
    LOCAL_PLAYER_SLOT.store(addr, Ordering::Relaxed);
}

/// Tells the guard the local player's character was just swapped for a new one. The new one
/// often takes the old one's address but has a new reference, so the reference is read again:
/// with the old one kept, story calls on the new character were taken for calls on someone else
/// and ran.
pub fn note_local_swap() {
    LAST_LOCAL_SWAP_MS.store(guard_ms().max(1), Ordering::Relaxed);
    if let Ok(mut r) = LOCAL_REF.lock() {
        if r.1 != [0, 0] {
            remember_old_ref(r.1);
        }
        *r = (0, [0; 2]);
    }
}

/// References of the player's earlier characters, destroyed by model swaps. The story script
/// still holds the first one as its protagonist and, half a minute after the swap, plays its
/// death on it (`resurrect_ped` on the old reference, red death look, fade): SixLife report
/// 2026-12-18. Calls on these are calls on the player.
static OLD_REFS: Mutex<Vec<[u64; 2]>> = Mutex::new(Vec::new());
const MAX_OLD_REFS: usize = 16;

fn remember_old_ref(cells: [u64; 2]) {
    if let Ok(mut v) = OLD_REFS.lock()
        && !v.contains(&cells)
    {
        if v.len() >= MAX_OLD_REFS {
            v.remove(0);
        }
        v.push(cells);
    }
}

/// True when the first two cells name one of the player's earlier characters.
fn names_old_player(cells: &[u64]) -> bool {
    match (cells.first(), cells.get(1)) {
        (Some(&a), Some(&b)) => OLD_REFS.lock().is_ok_and(|v| v.contains(&[a, b])),
        _ => false,
    }
}

/// Forgets the earlier characters' references (new session).
pub fn forget_old_refs() {
    if let Ok(mut v) = OLD_REFS.lock() {
        v.clear();
    }
}

/// How long ago the story script last tried to bring the player back to life (a dropped
/// `resurrect_ped` on the player or a respawn native); `None`: never. Its death look follows.
pub fn ms_since_story_respawn_try() -> Option<u64> {
    let last = LAST_RESPAWN_TRY_MS.load(Ordering::Relaxed);
    (last != 0).then(|| guard_ms().saturating_sub(last))
}

/// True when the player's character changed in the last few seconds.
pub fn recently_swapped() -> bool {
    let swapped = LAST_LOCAL_SWAP_MS.load(Ordering::Relaxed);
    swapped != 0 && guard_ms().saturating_sub(swapped) < AFTER_SWAP_HOLD_MS
}

/// The local player's character as the game has it right now (0: unknown).
pub fn live_local_ped() -> usize {
    let slot = LOCAL_PLAYER_SLOT.load(Ordering::Relaxed);
    if slot == 0 {
        return 0;
    }
    crate::world_sync::read_u64_safe(slot).map_or(0, crate::runtime::untag_ptr)
}

/// True while no story call on another entity may run: the Creator is open, or the player's
/// character changed lately.
fn others_held() -> bool {
    if crate::overlay_d3d12::is_creator_open() {
        return true;
    }
    let ref_ped = LOCAL_REF.lock().map_or(0, |r| r.0);
    swap_holds_others(
        LAST_LOCAL_SWAP_MS.load(Ordering::Relaxed),
        guard_ms(),
        ref_ped,
        live_local_ped(),
    )
}

/// After a swap, story calls on other entities wait only until the new character's reference is
/// read (at most [`AFTER_SWAP_HOLD_MS`]): until then a call on the new character could be taken
/// for a call on someone else. Holding them the whole time dropped the story's placing of the
/// protagonist it remakes at the swap; left where it was made, that character died ~25 s later
/// and the story's death banner and camera stayed on a living player (SixLife, 3.6.3).
fn swap_holds_others(swapped: u64, now: u64, ref_ped: usize, live_ped: usize) -> bool {
    swapped != 0
        && now.saturating_sub(swapped) < AFTER_SWAP_HOLD_MS
        && (ref_ped == 0 || ref_ped != live_ped)
}

/// When the story last brought one of its own characters (not the player) back to life
/// ([`guard_ms`]; 0: never).
static LAST_OTHER_RESURRECT_MS: AtomicU64 = AtomicU64::new(0);
/// When the story's fade-out of its death sequence was last let through (0: never).
static LAST_DEATH_FADE_MS: AtomicU64 = AtomicU64::new(0);
/// The story faded back in after its death fade (or no death fade yet).
static DEATH_FADE_BACK: AtomicBool = AtomicBool::new(true);
/// How soon after the story brings its character back its fade-out counts as the death's.
const DEATH_FADE_WINDOW_MS: u64 = 3_000;
/// How long the client waits for the story to fade back in after its death fade.
pub const DEATH_FADE_BACK_MS: u64 = 10_000;

/// True when a `resurrect_ped` names a character, and not the player's current one (`local`:
/// its reference, `[0, 0]` when not known yet).
fn resurrects_someone_else(cells: &[u64], local: [u64; 2]) -> bool {
    match (cells.first(), cells.get(1)) {
        (Some(&a), Some(&b)) => [a, b] != [0, 0] && (local == [0, 0] || [a, b] != local),
        _ => false,
    }
}

/// True when the story's fade-out belongs to its death sequence on one of its own characters
/// and runs once: the story waits for the screen to be faded out before it ends the sequence,
/// so dropping the fade left its death banner and pulled-back camera on screen (SixLife, 3.6.3:
/// `skip initiate_screen_fade_out` 0.45 s after `watch resurrect_ped`, both runs).
fn death_fade_runs(name: &str, now: u64, resurrect_ms: u64, fade_ms: u64) -> bool {
    name == "initiate_screen_fade_out"
        && resurrect_ms != 0
        && now.saturating_sub(resurrect_ms) < DEATH_FADE_WINDOW_MS
        && fade_ms < resurrect_ms
}

/// Once, when the story let its death fade run and did not fade back in within
/// [`DEATH_FADE_BACK_MS`]: true, and the client fades the screen back in itself.
pub fn death_fade_overdue() -> bool {
    let fade = LAST_DEATH_FADE_MS.load(Ordering::Relaxed);
    if fade == 0 || guard_ms().saturating_sub(fade) < DEATH_FADE_BACK_MS {
        return false;
    }
    !DEATH_FADE_BACK.swap(true, Ordering::Relaxed)
}

/// Natives whose first two cells name the one entity they act on.
fn acts_on_one_entity(name: &str) -> bool {
    name.starts_with("set_entity_coords")
        || matches!(
            name,
            "set_ped_coords_b" | "resurrect_ped" | "clear_ped_tasks_immediately"
        )
}

/// True when a story call to `name` acts on some entity other than the player (issue #136).
/// The story script moves its own characters away from the spawn, and brings them back when
/// they die; dropping that left one standing on the spawn, where players landed on it and
/// killed it, and the story's failure screen followed. Never while the player is seated, never
/// before the player's reference is known, and never for the player.
/// `local_ped` is the character the client tick knows, `live_ped` the one the game has right
/// now: they differ just after a model swap, and then nothing runs.
pub fn story_call_spares_player(
    name: &str,
    cells: &[u64],
    local_ped: usize,
    live_ped: usize,
    local_ref: (usize, [u64; 2]),
    seated: bool,
) -> bool {
    if seated
        || local_ped == 0
        || live_ped != local_ped
        || local_ref.0 != local_ped
        || local_ref.1 == [0, 0]
    {
        return false;
    }
    if !acts_on_one_entity(name) {
        return false;
    }
    match (cells.first(), cells.get(1)) {
        (Some(&a), Some(&b)) => [a, b] != [0, 0] && [a, b] != local_ref.1,
        _ => false,
    }
}

/// Moves of the player's character by the story script dropped inside the engine so far.
pub fn engine_moves_skipped() -> u64 {
    ENGINE_MOVES_SKIPPED.load(Ordering::Relaxed)
}

/// How long ago the story script last tried, inside the engine, to move the player's character
/// or take it out of its vehicle; `None`: never. The client's tick puts a player back in the
/// seat when the seat is lost right after.
pub fn ms_since_place_act() -> Option<u64> {
    match LAST_PLACE_ACT_MS.load(Ordering::Relaxed) {
        0 => None,
        last => Some(guard_ms().saturating_sub(last)),
    }
}

/// When the story script last took a step of its death sequence ([`guard_ms`]; 0: never).
static LAST_STORY_DEATH_MS: AtomicU64 = AtomicU64::new(0);

/// The story script's steps when it plays its protagonist's death: bring a character back, clear
/// its tasks, fade the screen out, bring the player back at a place. Seen ~30 s after a model
/// swap, also when the swap came long after `world_ready` (SixLife V0, 2026-12-18), whether or
/// not the guard knew the character's reference.
fn is_story_death_step(name: &str) -> bool {
    is_respawn_native(name)
        || matches!(
            name,
            "resurrect_ped" | "clear_ped_tasks_immediately" | "initiate_screen_fade_out"
        )
}

fn note_story_death_step() {
    LAST_STORY_DEATH_MS.store(guard_ms().max(1), Ordering::Relaxed);
}

/// True when the story script played (part of) its death sequence after the player's character
/// was last swapped: the story lost its protagonist, so a death look now is the story's, not the
/// player's. Ref-independent, so it holds when a reference was never read or the story's own
/// handle differs from the one the client reads.
pub fn story_death_since_swap() -> bool {
    story_death_after_swap(
        LAST_STORY_DEATH_MS.load(Ordering::Relaxed),
        LAST_LOCAL_SWAP_MS.load(Ordering::Relaxed),
    )
}

fn story_death_after_swap(death_ms: u64, swap_ms: u64) -> bool {
    swap_ms != 0 && death_ms != 0 && death_ms >= swap_ms
}

/// True for the natives that bring the player back to life at a place: the story script's
/// timed start is one of them, and the game clears the cars around the player a frame later.
fn is_respawn_native(name: &str) -> bool {
    matches!(
        name,
        "network_resurrect_local_player" | "network_resurrect_local_player_b"
    )
}

/// When the story script last tried to bring the player back to life ([`guard_ms`]; 0: never).
static LAST_RESPAWN_TRY_MS: AtomicU64 = AtomicU64::new(0);

/// How long ago the story script last tried to place the player, by a respawn call dropped by
/// name or by a move dropped inside the engine; `None`: never.
fn ms_since_story_placing() -> Option<u64> {
    let last = LAST_RESPAWN_TRY_MS
        .load(Ordering::Relaxed)
        .max(LAST_PLACE_ACT_MS.load(Ordering::Relaxed));
    (last != 0).then(|| guard_ms().saturating_sub(last))
}

/// The engine functions [`install_engine`] hooks, in the order of its `targets`: the two a move
/// of a character ends in, the one that takes a character out of a vehicle, and the one that
/// deletes a vehicle, whichever native asked for it.
pub const ENGINE_HOOKS: [&str; 4] = [
    "engine_teleport",
    "engine_set_position",
    "engine_out_of_vehicle",
    "engine_veh_destroy",
];
const ENGINE_OUT_OF_VEHICLE: usize = 2;
const ENGINE_VEH_DESTROY: usize = 3;

/// The vehicles this client keeps for the session (the ones it shares with the server and the
/// one the player sits in): the story script may not delete them. Set by the client's tick.
static KEPT_VEHICLES: [AtomicUsize; 256] = [const { AtomicUsize::new(0) }; 256];
static KEPT_VEHICLES_N: AtomicUsize = AtomicUsize::new(0);

/// Replaces the list of vehicles the story script may not delete.
pub fn set_kept_vehicles(vehicles: impl Iterator<Item = usize>) {
    let mut n = 0;
    for veh in vehicles.filter(|v| *v != 0).take(KEPT_VEHICLES.len()) {
        KEPT_VEHICLES[n].store(veh, Ordering::Relaxed);
        n += 1;
    }
    KEPT_VEHICLES_N.store(n, Ordering::Relaxed);
}

fn is_kept_vehicle(veh: usize) -> bool {
    let n = KEPT_VEHICLES_N
        .load(Ordering::Relaxed)
        .min(KEPT_VEHICLES.len());
    veh != 0
        && KEPT_VEHICLES[..n]
            .iter()
            .any(|k| k.load(Ordering::Relaxed) == veh)
}

/// True when the engine is about to move `ped`, or take it out of its vehicle, for the story
/// script: the character is the local player's, and the story script is the one calling.
fn drops_engine_move(ped: usize, local_ped: usize, story_calling: bool) -> bool {
    local_ped != 0 && ped == local_ped && story_calling
}

/// True when the engine is about to delete a vehicle that is not the story script's to delete:
/// one the client keeps, deleted while the script is calling, or by the game itself within
/// [`DESTROY_WATCH_MS`] of the script's try to place the player (`since_act_ms`; the game
/// clears the cars around a placed player a frame later). The game deletes no kept vehicle of
/// its own accord at any other time.
fn drops_veh_destroy(kept: bool, story_calling: bool, since_act_ms: Option<u64>) -> bool {
    kept && (story_calling || since_act_ms.is_some_and(|ms| ms < DESTROY_WATCH_MS))
}

/// The character a vehicle-seat part (`rcx` of the take-out function) belongs to: the function
/// itself starts by reading it from `+8` and masking the low four bits off.
fn seat_part_owner(part: usize) -> usize {
    if !crate::discovery::is_readable_range(part + 8, 8) {
        return 0;
    }
    // SAFETY: 8 readable bytes checked above.
    unsafe { ((part + 8) as *const usize).read_unaligned() & !0xF }
}

/// Milliseconds since the guard was first asked (never 0), for [`LAST_PLACE_ACT_MS`].
fn guard_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

/// When the story script last tried to place the player ([`guard_ms`]; 0: never).
static LAST_PLACE_ACT_MS: AtomicU64 = AtomicU64::new(0);
/// A kept vehicle the game deletes this soon after is kept (see [`drops_veh_destroy`]).
const DESTROY_WATCH_MS: u64 = 3_000;

fn note_place_act() {
    LAST_PLACE_ACT_MS.store(guard_ms(), Ordering::Relaxed);
}

/// Entry of one of [`ENGINE_HOOKS`]. Moves: `rcx` is the character, `rdx` points at the place.
/// Take-out: `rcx` is the character's seat part, `rdx` the flags. Delete: `rcx` is the vehicle.
fn on_engine_call(regs: &mut americasm_hook::HookRegs, which: usize) {
    let local = LOCAL_PED.load(Ordering::Relaxed);
    let subject = regs.rcx as usize;
    // A delete by the game itself, right after the story script tried to place the player.
    let mut late = false;
    let mut skip = match which {
        ENGINE_VEH_DESTROY => {
            if crate::native_invoker::in_own_call() || !is_kept_vehicle(subject) {
                return;
            }
            late = !story_is_calling();
            drops_veh_destroy(true, !late, ms_since_story_placing())
        }
        ENGINE_OUT_OF_VEHICLE => {
            // Rare, and almost never the story script's: checked first, it costs one compare.
            if local == 0 || !story_is_calling() {
                return;
            }
            drops_engine_move(seat_part_owner(subject), local, true)
        }
        _ => {
            // Almost every call is for some other entity: one compare and out.
            if local == 0 || subject != local {
                return;
            }
            drops_engine_move(subject, local, story_is_calling())
        }
    };
    if !skip {
        return;
    }
    if ENGINE_LET_THROUGH.load(Ordering::Relaxed) & (1 << which) != 0 {
        skip = false;
    }
    let what = match which {
        ENGINE_VEH_DESTROY => format!("veh={subject:#x} late={}", u8::from(late)),
        ENGINE_OUT_OF_VEHICLE => format!("flags={:#x}", regs.rdx),
        _ => {
            let at = regs.rdx as usize;
            if crate::discovery::is_readable_range(at, 12) {
                // SAFETY: 12 readable bytes checked above: three floats.
                let v = unsafe { (at as *const [f32; 3]).read_unaligned() };
                format!("to=[{:.1},{:.1},{:.1}]", v[0], v[1], v[2])
            } else {
                "to=?".to_owned()
            }
        }
    };
    if skip {
        regs.skip_call = 1;
        if which != ENGINE_VEH_DESTROY {
            if which != ENGINE_OUT_OF_VEHICLE {
                ENGINE_MOVES_SKIPPED.fetch_add(1, Ordering::Relaxed);
            }
            note_place_act();
        }
    }
    log_engine_call(regs, which, skip, what);
}

/// One line for an engine call the guard dropped or saw, with who called: not many per hook.
fn log_engine_call(regs: &mut americasm_hook::HookRegs, which: usize, skip: bool, what: String) {
    let Some(lines) = ENGINE_LINES.get(which) else {
        return;
    };
    let n = lines.fetch_add(1, Ordering::Relaxed);
    if n >= MAX_LINES {
        return;
    }
    // Reading the stack takes about a millisecond: only the first lines of a hook carry it.
    let callers = if n < CALLER_LINES {
        // The stub's frame: the function's return address sits this far above the registers.
        callers_on_stack((regs as *mut americasm_hook::HookRegs as usize) + 0xA8)
    } else {
        String::new()
    };
    crate::diag_log::log(
        "story_guard",
        &format!(
            "{} {} {what} {callers}",
            if skip { "skip" } else { "seen" },
            ENGINE_HOOKS.get(which).copied().unwrap_or("engine_call"),
        ),
    );
}

/// How many lines of one engine hook name their callers.
const CALLER_LINES: u32 = 4;
/// How far up the stack [`callers_on_stack`] looks, in 8-byte cells.
const STACK_CELLS: usize = 1024;
/// A return address this close above a native handler's entry is taken to be inside it.
const HANDLER_SPAN: usize = 0x300;
/// A return address this close above a native's command function is taken to be inside it.
const COMMAND_SPAN: usize = 0x1000;
/// How many names or addresses of each kind one line carries.
const CALLERS_SHOWN: usize = 6;

/// Who called, from the code addresses on the stack above `rsp`, nearest first, as
/// `via=[..] cmd=[..] ret=[..]`: natives whose handler an address lies in (or equals: the
/// script engine keeps the handler in a register that callees save), natives whose command
/// function an address lies in, and the first addresses themselves as offsets in the game's
/// image. For the log only: which native the story script called to get here.
fn callers_on_stack(rsp: usize) -> String {
    let (mut via, mut cmd, mut ret): (Vec<String>, Vec<String>, Vec<String>) = Default::default();
    let push = |list: &mut Vec<String>, hash: u64, off: usize| {
        let name = format!("{hash:#018x}+{off:#x}");
        if list.len() < CALLERS_SHOWN && !list.iter().any(|o| o.starts_with(&name[..18])) {
            list.push(name);
        }
    };
    'scan: for chunk in 0..STACK_CELLS / 64 {
        let from = rsp + chunk * 64 * 8;
        if !crate::discovery::is_readable_range(from, 64 * 8) {
            break;
        }
        for k in 0..64 {
            // SAFETY: the whole 64-cell chunk is readable, checked above.
            let addr = unsafe { ((from + k * 8) as *const usize).read_unaligned() };
            let Some(rva) = crate::native_invoker::in_title_image(addr) else {
                continue;
            };
            if ret.len() < CALLERS_SHOWN + 4 {
                ret.push(format!("{rva:#x}"));
            }
            if let Some((hash, off)) = crate::native_invoker::native_below(addr)
                && off < HANDLER_SPAN
            {
                push(&mut via, hash, off);
            }
            if let Some((hash, off)) = crate::native_invoker::command_below(addr)
                && off < COMMAND_SPAN
            {
                push(&mut cmd, hash, off);
            }
            if via.len() >= CALLERS_SHOWN && cmd.len() >= CALLERS_SHOWN {
                break 'scan;
            }
        }
    }
    format!(
        "via=[{}] cmd=[{}] ret=[{}]",
        via.join(","),
        cmd.join(","),
        ret.join(",")
    )
}

static INSTALL_ENGINE: std::sync::Once = std::sync::Once::new();

/// Hooks the engine's own functions in [`ENGINE_HOOKS`] (once), so that what the story script
/// asks for by a native the table does not know is dropped too: a move of the player's
/// character, taking it out of its vehicle, and deleting a vehicle the client keeps. `targets`
/// are the functions' addresses, in the order of [`ENGINE_HOOKS`]; 0: not found. A hook named
/// in `AMERICASM_STORY_GUARD_ALLOW` only logs.
///
/// # Safety
/// Each non-zero address is the entry of that engine function in the running game, and none
/// returns anything its callers read.
pub unsafe fn install_engine(targets: [usize; ENGINE_HOOKS.len()]) {
    INSTALL_ENGINE.call_once(|| {
        let allow = std::env::var("AMERICASM_STORY_GUARD_ALLOW").unwrap_or_default();
        ENGINE_LET_THROUGH.store(engine_let_through_bits(&allow), Ordering::Relaxed);
        let mut done = Vec::new();
        for (which, target) in targets.into_iter().enumerate() {
            if target == 0 {
                done.push(format!("{}=missing", ENGINE_HOOKS[which]));
                continue;
            }
            // SAFETY: the caller's contract: a function entry, and nothing read from its return.
            let res = unsafe {
                americasm_hook::EntryDetour::install_skippable_safe(
                    target,
                    "asi::story_guard_engine",
                    on_engine_call,
                    which,
                )
            };
            match res {
                Ok(detour) => {
                    // Kept for the whole session: never unhooked.
                    std::mem::forget(detour);
                    done.push(format!("{}=hooked", ENGINE_HOOKS[which]));
                }
                Err(e) => done.push(format!("{}=failed({e:?})", ENGINE_HOOKS[which])),
            }
        }
        crate::diag_log::log("story_guard", &format!("engine {}", done.join(" ")));
    });
}

/// One bit per engine hook named in the comma-separated `allow` list.
fn engine_let_through_bits(allow: &str) -> u32 {
    allow
        .split(',')
        .map(str::trim)
        .filter_map(|name| ENGINE_HOOKS.iter().position(|h| *h == name))
        .fold(0, |bits, which| bits | (1 << which))
}

/// What [`install`] found: natives hooked, natives the game does not have, and the names of
/// those that could not be hooked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub hooked: usize,
    pub missing: Vec<&'static str>,
    pub failed: Vec<&'static str>,
}

impl Installed {
    /// True when the story script may run: every native it must be kept from is hooked.
    pub fn safe(&self) -> bool {
        let lost = |name: &&'static str| GUARDED.iter().any(|g| g.must && g.name == *name);
        !self.missing.iter().any(lost) && !self.failed.iter().any(lost)
    }
}

static INSTALL: std::sync::Once = std::sync::Once::new();

/// Hooks the natives in [`GUARDED`], once. Call when the native index is built and before the
/// story script first runs; until this has succeeded [`ready`] is false and the script run hook
/// keeps the story script out.
///
/// # Safety
/// The native index must be the running game's.
pub unsafe fn install() {
    INSTALL.call_once(|| {
        let mut out = Installed::default();
        let allow = std::env::var("AMERICASM_STORY_GUARD_ALLOW").unwrap_or_default();
        let bits = let_through_bits(&allow);
        if bits != 0 {
            LET_THROUGH.store(bits, Ordering::Relaxed);
            crate::diag_log::log("story_guard", &format!("let_through={allow}"));
        }
        if scenes_allowed(std::env::var("AMERICASM_STORY_SCENES").ok().as_deref()) {
            SCENES_ALLOWED.store(true, Ordering::Relaxed);
            crate::diag_log::log("story_guard", "scenes allowed");
        }
        if crate::native_invoker::native_index_len() == 0 {
            crate::diag_log::log("story_guard", "no native index: story script stays off");
            return;
        }
        for (index, g) in GUARDED.iter().enumerate() {
            let Some(handler) = crate::native_invoker::resolve_native_handler(g.hash) else {
                out.missing.push(g.name);
                continue;
            };
            // SAFETY: the handler is a function entry from the scan of the game's native
            // stubs. Skipping is sound: a native's caller reads nothing but the return slot,
            // and only natives that return nothing are ever skipped.
            match unsafe {
                americasm_hook::EntryDetour::install_skippable_safe(
                    handler,
                    "asi::story_guard",
                    on_guarded_native,
                    index,
                )
            } {
                Ok(detour) => {
                    out.hooked += 1;
                    // Kept for the whole session: never unhooked.
                    std::mem::forget(detour);
                }
                Err(_) => out.failed.push(g.name),
            }
        }
        let safe = out.safe();
        READY.store(safe, Ordering::Release);
        crate::diag_log::log(
            "story_guard",
            &format!(
                "hooked={} of {} ready={safe} missing=[{}] failed=[{}]",
                out.hooked,
                GUARDED.len(),
                out.missing.join(","),
                out.failed.join(",")
            ),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_players_old_characters_stay_the_player_after_a_swap() {
        let old = [0x1111_2222_3333_4444, 0x2_0000_0000_0001];
        set_local_ref(0x10, old);
        note_local_swap();
        assert!(names_old_player(&[old[0], old[1], 5]));
        assert!(!names_old_player(&[old[0], old[1] + 1]));
        assert!(!names_old_player(&[old[0]]));
        forget_old_refs();
        assert!(!names_old_player(&[old[0], old[1]]));

        // A swap before the tick read the first character's reference (before `world_ready`):
        // the reference read at the swap itself is kept.
        let first = [0x5555_6666_7777_8888, 0x2_0000_0000_0002];
        note_local_swap();
        note_old_player_ref(first);
        note_old_player_ref([0, 0]);
        assert!(names_old_player(&[first[0], first[1]]));
        assert!(!names_old_player(&[0, 0]));

        // A new reference read for the player without a swap the guard was told of: the earlier
        // one is an old character too.
        let a = [0x9999_aaaa_bbbb_cccc, 0x2_0000_0000_0003];
        let b = [0xdddd_eeee_ffff_0000, 0x2_0000_0000_0004];
        set_local_ref(0x20, a);
        set_local_ref(0x30, b);
        assert!(names_old_player(&[a[0], a[1]]));
        forget_old_refs();
    }

    #[test]
    fn other_entities_wait_after_a_swap_only_until_the_new_reference_is_read() {
        // Unknown reference, or one read for the old character: held.
        assert!(swap_holds_others(10_000, 11_000, 0, 0x40));
        assert!(swap_holds_others(10_000, 11_000, 0x30, 0x40));
        // The new character's reference is read: the story may place its own characters
        // (SixLife 3.6.3: its remade protagonist's move 1.5 s after the swap was dropped).
        assert!(!swap_holds_others(10_000, 11_500, 0x40, 0x40));
        // Never longer than the hold, and never without a swap.
        assert!(!swap_holds_others(10_000, 15_000, 0, 0x40));
        assert!(!swap_holds_others(0, 11_000, 0, 0x40));
    }

    #[test]
    fn a_resurrect_of_anyone_but_the_current_player_starts_the_death_fade() {
        let me = [0xc7a5_340a_5736_5c75, 0x2_0079_6b25_7148];
        let other = [me[0], 0x2_007a_6b25_7148];
        assert!(resurrects_someone_else(&other, me));
        assert!(resurrects_someone_else(&other, [0, 0]));
        assert!(!resurrects_someone_else(&me, me));
        assert!(!resurrects_someone_else(&[0, 0], me));
        assert!(!resurrects_someone_else(&[me[0]], me));
    }

    #[test]
    fn the_story_death_fade_runs_once_right_after_it_brings_its_character_back() {
        let name = "initiate_screen_fade_out";
        // SixLife QA2: resurrect at +78.513 s, fade at +78.972 s.
        assert!(death_fade_runs(name, 78_972, 78_513, 0));
        // Once per death sequence, and only close to it.
        assert!(!death_fade_runs(name, 79_500, 78_513, 78_972));
        assert!(!death_fade_runs(name, 90_000, 78_513, 0));
        assert!(!death_fade_runs(name, 78_972, 0, 0));
        assert!(!death_fade_runs("set_time_scale", 78_972, 78_513, 0));
        // A new death sequence later gets its own fade.
        assert!(death_fade_runs(name, 200_400, 200_000, 78_972));
    }

    #[test]
    fn the_story_fade_out_runs_until_the_world_is_ready() {
        assert!(fade_waits_for_world("initiate_screen_fade_out", false));
        assert!(!fade_waits_for_world("initiate_screen_fade_out", true));
        assert!(!fade_waits_for_world("resurrect_ped", false));
    }

    #[test]
    fn the_story_never_fades_the_screen_out() {
        let g = GUARDED
            .iter()
            .find(|g| g.name == "initiate_screen_fade_out")
            .expect("guarded");
        assert_eq!(g.rule, Rule::Skip);
    }

    #[test]
    fn story_moves_of_its_own_characters_run_but_never_the_players() {
        let me = [0x1e6f_1a2f_9f27_54a3, 0x2_00bc_6b21_859d];
        let other = [0x1e6f_1a2f_9f27_54a3, 0x2_008d_6b21_859c];
        let at = [other[0], other[1], 0xc5ac_e398_c512_dfa3, 0x40df_eb6c];
        let name = "set_entity_coords_no_offset";
        assert!(story_call_spares_player(name, &at, 7, 7, (7, me), false));
        assert!(story_call_spares_player("resurrect_ped", &other, 7, 7, (7, me), false));
        // The player, a seated player, an unknown or stale reference, other natives.
        let mine = [me[0], me[1], at[2], at[3]];
        assert!(!story_call_spares_player(name, &mine, 7, 7, (7, me), false));
        assert!(!story_call_spares_player(name, &at, 7, 7, (7, me), true));
        assert!(!story_call_spares_player(name, &at, 7, 7, (0, [0; 2]), false));
        assert!(!story_call_spares_player(name, &at, 8, 8, (7, me), false));
        assert!(!story_call_spares_player(name, &at, 0, 0, (0, me), false));
        assert!(!story_call_spares_player(name, &[0, 0, 1, 2], 7, 7, (7, me), false));
        assert!(!story_call_spares_player("set_time_scale", &at, 7, 7, (7, me), false));
        assert!(!story_call_spares_player("network_resurrect_local_player_b", &at, 7, 7, (7, me), false));
        assert!(!story_call_spares_player(name, &[other[0]], 7, 7, (7, me), false));
        // Just after a model swap: the game already has a new character the tick hasn't seen.
        assert!(!story_call_spares_player(name, &at, 7, 9, (7, me), false));
        assert!(!story_call_spares_player(name, &at, 7, 0, (7, me), false));
    }

    #[test]
    fn the_story_death_counts_only_after_a_swap() {
        assert!(!story_death_after_swap(0, 0));
        assert!(!story_death_after_swap(5_000, 0));
        assert!(!story_death_after_swap(0, 5_000));
        assert!(!story_death_after_swap(4_000, 5_000));
        assert!(story_death_after_swap(35_900, 5_000));
        assert!(is_story_death_step("resurrect_ped"));
        assert!(is_story_death_step("initiate_screen_fade_out"));
        assert!(is_story_death_step("network_resurrect_local_player_b"));
        assert!(!is_story_death_step("set_clock_time"));
    }

    #[test]
    fn a_model_swap_forgets_the_players_reference_even_at_the_same_address() {
        let me = [0x484f_5492_247d_b6ee, 0x2_002b_6b22_b157];
        set_local_ref(0x2_6268_86c0, me);
        assert!(!local_ref_needed(0x2_6268_86c0));
        note_local_swap();
        assert!(local_ref_needed(0x2_6268_86c0));
    }

    #[test]
    fn only_the_story_scripts_own_calls_are_dropped() {
        let story = STORY_MAIN_SCRIPT;
        // The story script moves the player: dropped.
        assert_eq!(verdict(Rule::Skip, story, false, 0, &[]), Verdict::Skip);
        // The same native called by the client itself (a server teleport, a script's
        // SetEntityCoords) right after the story script ran on that thread: runs.
        assert_eq!(verdict(Rule::Skip, story, true, 0, &[]), Verdict::Run);
        // Another game script, or none: runs.
        assert_eq!(
            verdict(Rule::Skip, 0xb407_af85, false, 0, &[]),
            Verdict::Run
        );
        assert_eq!(verdict(Rule::Skip, 0, false, 0, &[]), Verdict::Run);
        // A watched native runs either way; only the story script's call is logged.
        assert_eq!(verdict(Rule::Watch, story, false, 0, &[]), Verdict::Watch);
        assert_eq!(verdict(Rule::Watch, story, true, 0, &[]), Verdict::Run);
    }

    #[test]
    fn the_story_script_cannot_hand_out_an_ability_the_server_hides() {
        let story = STORY_MAIN_SCRIPT;
        // (ped, ped, kind, slot), as the script calls it for highlight mode.
        let highlight = [0xea0b, 0x2000, 9, 1];
        let focus = [0xea0b, 0x2000, 2, 0];
        assert_eq!(
            verdict(Rule::AbilityKind, story, false, 0, &highlight),
            Verdict::Watch
        );
        assert_eq!(
            verdict(Rule::AbilityKind, story, false, 0b10, &highlight),
            Verdict::Skip
        );
        assert_eq!(
            verdict(Rule::AbilityKind, story, false, 0b10, &focus),
            Verdict::Watch
        );
        assert_eq!(
            verdict(Rule::AbilityKind, story, false, 0b01, &focus),
            Verdict::Skip
        );
        // The client's own hand-out is never dropped here: it decides for itself.
        assert_eq!(
            verdict(Rule::AbilityKind, story, true, 0b11, &highlight),
            Verdict::Run
        );
        // Too few cells to tell the slot: left alone.
        assert_eq!(
            verdict(Rule::AbilityKind, story, false, 0b11, &[1, 2]),
            Verdict::Watch
        );
    }

    #[test]
    fn the_table_is_sound() {
        // No hash twice (two hooks on one entry), no name twice (the log tells them apart).
        for (i, a) in GUARDED.iter().enumerate() {
            for b in &GUARDED[i + 1..] {
                assert_ne!(a.hash, b.hash, "{} and {}", a.name, b.name);
                assert_ne!(a.name, b.name);
            }
            // Only a native that is dropped can be one the script may not run without.
            assert!(!a.must || a.rule == Rule::Skip, "{}", a.name);
        }
        // The calls seen live to break a session are all dropped.
        for name in ["set_time_scale", "set_player_model", "set_entity_coords"] {
            let g = GUARDED.iter().find(|g| g.name == name).expect(name);
            assert_eq!(g.rule, Rule::Skip);
            assert!(g.must);
        }
    }

    #[test]
    fn the_story_script_stays_off_unless_every_needed_hook_is_in() {
        let mut got = Installed {
            hooked: GUARDED.len(),
            ..Installed::default()
        };
        assert!(got.safe());
        // A watched native or a lesser one missing: still safe.
        got.missing.push("set_entity_visible");
        got.failed.push("set_weather_type");
        assert!(got.safe());
        // One the script may not run without: not safe, whether missing or not hookable.
        got.failed.push("set_entity_coords");
        assert!(!got.safe());
        got.failed.pop();
        got.missing.push("set_player_model");
        assert!(!got.safe());
    }

    #[test]
    fn the_test_setting_names_natives_to_let_through() {
        assert_eq!(let_through_bits(""), 0);
        assert_eq!(let_through_bits("no_such_native"), 0);
        let model = GUARDED
            .iter()
            .position(|g| g.name == "set_player_model")
            .unwrap();
        let coords = GUARDED
            .iter()
            .position(|g| g.name == "set_entity_coords")
            .unwrap();
        assert_eq!(let_through_bits("set_player_model"), 1 << model);
        assert_eq!(
            let_through_bits(" SET_PLAYER_MODEL , set_entity_coords,"),
            (1 << model) | (1 << coords)
        );
    }

    #[test]
    fn a_move_of_our_own_is_told_from_the_call() {
        // (entity, entity, x|y, z, ...) as the story script's own call showed it in a game run.
        let cells = [
            0xd7c2_18da_9f38_34fa,
            0x0002_00a0_6b21_1f7f,
            0x4531_7513_c599_b49a,
            0xc599_b49a_4206_bcc1,
            0,
            0,
            1,
            0xbf80_0000,
        ];
        match own_move("set_entity_coords_no_offset", &cells) {
            OwnMove::To([x, y, z]) => {
                assert!((x + 4918.6).abs() < 0.1, "x={x}");
                assert!((y - 2839.3).abs() < 0.1, "y={y}");
                assert!((z - 33.7).abs() < 0.1, "z={z}");
            }
            other => panic!("{other:?}"),
        }
        // Every native that sets an entity's place is one, with or without its arguments read.
        for g in GUARDED
            .iter()
            .filter(|g| g.name.starts_with("set_entity_coords"))
        {
            assert_eq!(own_move(g.name, &[]), OwnMove::Somewhere, "{}", g.name);
        }
        assert_eq!(own_move("start_player_teleport", &[]), OwnMove::Somewhere);
        assert_eq!(own_move("resurrect_ped", &cells), OwnMove::Somewhere);
        // Seating is not: a seated player is left alone anyway, and other players are seated
        // all the time.
        assert_eq!(own_move("set_ped_into_vehicle", &cells), OwnMove::None);
        assert_eq!(own_move("set_time_scale", &cells), OwnMove::None);
        assert_eq!(own_move("freeze_entity_position", &cells), OwnMove::None);
    }

    #[test]
    fn the_story_scripts_scenes_start_only_under_the_test_setting() {
        assert!(!scenes_allowed(None));
        assert!(!scenes_allowed(Some("")));
        assert!(!scenes_allowed(Some("off")));
        assert!(scenes_allowed(Some("on")));
        assert!(scenes_allowed(Some(" ON ")));
        assert!(scenes_allowed(Some("1")));
    }

    #[test]
    fn the_engine_moves_only_the_players_character_for_the_story_script_are_dropped() {
        let (player, other) = (0x1_4000_1000usize, 0x1_4000_2000usize);
        assert!(drops_engine_move(player, player, true));
        // The client's own teleport, a server script's, the game's own physics.
        assert!(!drops_engine_move(player, player, false));
        // Any other entity, whoever moves it.
        assert!(!drops_engine_move(other, player, true));
        // No player in the world yet.
        assert!(!drops_engine_move(0, 0, true));
    }

    #[test]
    fn only_the_vehicles_the_client_keeps_are_kept_from_the_story_script() {
        // Not the script's to delete: a kept vehicle, and the story script calling.
        assert!(drops_veh_destroy(true, true, None));
        // The script's own vehicle.
        assert!(!drops_veh_destroy(false, true, Some(0)));
        // A kept vehicle the game deletes a frame after the script tried to place the player.
        assert!(drops_veh_destroy(true, false, Some(45)));
        // A delete by the game at any other time is the game's business.
        assert!(!drops_veh_destroy(true, false, None));
        assert!(!drops_veh_destroy(true, false, Some(DESTROY_WATCH_MS)));
        assert!(!drops_veh_destroy(false, false, Some(45)));

        set_kept_vehicles([0x1_4000_3000usize, 0, 0x1_4000_4000].into_iter());
        assert!(is_kept_vehicle(0x1_4000_3000));
        assert!(is_kept_vehicle(0x1_4000_4000));
        assert!(!is_kept_vehicle(0x1_4000_5000));
        assert!(!is_kept_vehicle(0));
        // The next tick's list replaces this one.
        set_kept_vehicles([0x1_4000_5000usize].into_iter());
        assert!(is_kept_vehicle(0x1_4000_5000));
        assert!(!is_kept_vehicle(0x1_4000_3000));
        set_kept_vehicles(std::iter::empty());
        assert!(!is_kept_vehicle(0x1_4000_5000));
    }

    #[test]
    fn an_engine_hook_named_in_the_test_setting_only_logs() {
        assert_eq!(engine_let_through_bits(""), 0);
        assert_eq!(engine_let_through_bits("set_player_model"), 0);
        assert_eq!(
            engine_let_through_bits("set_clock_time, engine_veh_destroy"),
            1 << ENGINE_VEH_DESTROY
        );
        assert_eq!(
            engine_let_through_bits("engine_out_of_vehicle,engine_teleport"),
            (1 << ENGINE_OUT_OF_VEHICLE) | 1
        );
        assert_eq!(ENGINE_HOOKS[ENGINE_OUT_OF_VEHICLE], "engine_out_of_vehicle");
        assert_eq!(ENGINE_HOOKS[ENGINE_VEH_DESTROY], "engine_veh_destroy");
    }

    #[test]
    fn hidden_slots_are_kept_as_bits() {
        set_hidden_slots([false, true]);
        assert_eq!(HIDDEN_SLOTS.load(Ordering::Relaxed), 0b10);
        set_hidden_slots([true, false]);
        assert_eq!(HIDDEN_SLOTS.load(Ordering::Relaxed), 0b01);
        set_hidden_slots([false, false]);
        assert_eq!(HIDDEN_SLOTS.load(Ordering::Relaxed), 0);
    }
}

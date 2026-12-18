//! The game's full-screen effects: the red death look and other story filters.
//!
//! On build b99f876b:
//! - The running effects are a linked list: the first entry in a global
//!   (`screen_effect_list_head`), the next at `+0x108`, and the end is the address of a second
//!   global (`screen_effect_list_end`) itself. The game's own "find an effect by name" walks it
//!   and compares the u32 name hash two pointers deep from the entry's first field.
//! - In an entry: a time at `+0x1c`, set once it is told to stop, the strength at `+0x20`, and
//!   the group that plays it at `+0xec` (each part of the game uses numbers of its own).
//! - The game stops an effect by hash and group (`screen_effect_stop`, hash in ecx, group in
//!   edx). The stop is queued and done at the next effect update.
//!
//! Seen in game, from the first frame of a death to the revive and never while alive:
//! `Player_HealthLow` (0x27728287) and `Player_HealthLowCritical` (0x27b86be7) in group 0, and
//! a start and loop pair (0xfaaf0283, then 0x36087935) in group 0xc. While the local player is
//! dead or downed they are stopped every tick (the game asks for them again while the player
//! stays dead), and for a moment after the respawn, unless a resource called
//! `SetGameDeathScreenEnabled(true)`.
//!
//! `AMERICASM_SCREEN_FX_LOG=1` logs what begins, stops and is gone, and the whole list every
//! 2 s while the player is dead.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// In an entry: the stop time (non-zero once told to stop).
pub const EFFECT_STOP_OFF: usize = 0x1c;
/// In an entry: the strength (f32, fades in to 1).
pub const EFFECT_STRENGTH_OFF: usize = 0x20;
/// In an entry: the group that plays it (u32).
pub const EFFECT_GROUP_OFF: usize = 0xec;
/// In an entry: the next entry (or the end address).
pub const EFFECT_NEXT_OFF: usize = 0x108;
/// More entries than this is no list (it changed under us).
pub const MAX_EFFECTS: usize = 64;

/// The death look's low-health effects (group 0).
pub const HEALTH_LOW_EFFECTS: [u32; 2] = [0x2772_8287, 0x27b8_6be7];
/// The group of the death look's start and loop effects.
pub const DEATH_LOOK_GROUP: u32 = 0xc;
/// After a respawn or revive, what is left of the death look is stopped this long.
pub const AFTER_DEATH_CLEAR: Duration = Duration::from_secs(3);
/// After the story script tried to bring the player back to life, its death look is stopped
/// this long, dead or not.
const STORY_DEATH_CLEAR: Duration = Duration::from_secs(20);
/// While dead, the whole list is logged this often (with `AMERICASM_SCREEN_FX_LOG`).
const LOG_REPEAT: Duration = Duration::from_secs(2);

/// One running effect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenEffect {
    pub hash: u32,
    pub group: u32,
    pub stopping: bool,
    pub strength: f32,
}

impl ScreenEffect {
    /// The same effect in two looks: its name and group.
    pub fn same(&self, other: &ScreenEffect) -> bool {
        self.hash == other.hash && self.group == other.group
    }

    /// Part of the game's look at death.
    pub fn death_look(&self) -> bool {
        self.group == DEATH_LOOK_GROUP
            || (self.group == 0 && HEALTH_LOW_EFFECTS.contains(&self.hash))
    }
}

impl std::fmt::Display for ScreenEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "0x{:08x} group 0x{:x} strength {:.2}",
            self.hash, self.group, self.strength
        )?;
        if self.stopping {
            write!(f, " stopping")?;
        }
        Ok(())
    }
}

/// A pointer that can be one: in user space, not near zero.
fn plausible(p: u64) -> Option<usize> {
    (p >= 0x1_0000 && p >> 47 == 0).then_some(p as usize)
}

/// Walks the list from the entry in `head_slot` to `end`. `read_u64` / `read_u32` return `None`
/// for memory that cannot be read. `None` when the memory does not look like the list, so an
/// empty list is a real answer.
pub fn walk_list(
    head_slot: usize,
    end: usize,
    read_u64: &dyn Fn(usize) -> Option<u64>,
    read_u32: &dyn Fn(usize) -> Option<u32>,
) -> Option<Vec<ScreenEffect>> {
    let ptr = |at: usize| read_u64(at).and_then(plausible);
    let mut at = ptr(head_slot)?;
    let mut list = Vec::new();
    while at != end {
        if list.len() == MAX_EFFECTS {
            return None;
        }
        let definition = ptr(ptr(at)?)?;
        list.push(ScreenEffect {
            hash: read_u32(definition)?,
            group: read_u32(at + EFFECT_GROUP_OFF)?,
            stopping: read_u32(at + EFFECT_STOP_OFF)? != 0,
            strength: f32::from_bits(read_u32(at + EFFECT_STRENGTH_OFF)?),
        });
        at = ptr(at + EFFECT_NEXT_OFF)?;
    }
    Some(list)
}

/// The death look's effects to stop now (each once): while `clear` (dead, downed or just
/// respawned) and no resource wants the game's death look.
pub fn death_look_to_stop(list: &[ScreenEffect], clear: bool, wanted: bool) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    if clear && !wanted {
        for e in list.iter().filter(|e| e.death_look()) {
            if !out.contains(&(e.hash, e.group)) {
                out.push((e.hash, e.group));
            }
        }
    }
    out
}

/// The running effects with `hash` (and `group` when given), each once, to stop.
pub fn matching(list: &[ScreenEffect], hash: u32, group: Option<u32>) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for e in list
        .iter()
        .filter(|e| e.hash == hash && group.is_none_or(|g| e.group == g))
    {
        if !out.contains(&(e.hash, e.group)) {
            out.push((e.hash, e.group));
        }
    }
    out
}

/// When the death look is cleared: while dead or downed, and for [`AFTER_DEATH_CLEAR`] after.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeathLookWindow {
    was_dead: bool,
    alive_since: Option<Instant>,
    teardown_clear_armed: bool,
}

impl DeathLookWindow {
    /// Resets session death-look timing and arms a bounded clear on the next game tick so any
    /// lingering red death filter from the ended session is stopped before admitting the next world.
    pub fn reset_for_session(&mut self) {
        self.was_dead = false;
        self.alive_since = None;
        self.teardown_clear_armed = true;
    }

    /// Whether to clear the death look this tick.
    pub fn step(&mut self, dead: bool, now: Instant) -> bool {
        if dead {
            self.alive_since = None;
            self.teardown_clear_armed = false;
        } else if self.was_dead || self.teardown_clear_armed {
            self.alive_since = Some(now);
            self.teardown_clear_armed = false;
        }
        self.was_dead = dead;
        dead || self
            .alive_since
            .is_some_and(|t| now.saturating_duration_since(t) < AFTER_DEATH_CLEAR)
    }
}

/// What changed between two looks: effects that began, were told to stop, or are gone.
pub fn changes(before: &[ScreenEffect], now: &[ScreenEffect]) -> Vec<String> {
    let mut out = Vec::new();
    for b in before {
        if !now.iter().any(|n| n.same(b)) {
            out.push(format!("gone: {b}"));
        }
    }
    for n in now {
        match before.iter().find(|b| b.same(n)) {
            None => out.push(format!("began: {n}")),
            Some(b) if b.stopping != n.stopping => out.push(format!("stop changed: {n}")),
            Some(_) => {}
        }
    }
    out
}

fn describe(list: &Option<Vec<ScreenEffect>>) -> String {
    match list {
        None => "the list can't be read".to_owned(),
        Some(l) if l.is_empty() => "none".to_owned(),
        Some(l) => l
            .iter()
            .map(ScreenEffect::to_string)
            .collect::<Vec<_>>()
            .join("; "),
    }
}

/// The log's memory of the last look.
#[derive(Default)]
pub struct EffectLog {
    list: Option<Vec<ScreenEffect>>,
    dead: bool,
    repeated: Option<Instant>,
}

impl EffectLog {
    /// The lines for this look.
    pub fn look(
        &mut self,
        list: Option<Vec<ScreenEffect>>,
        dead: bool,
        now: Instant,
    ) -> Vec<String> {
        let state = if dead { "dead" } else { "alive" };
        let mut out = Vec::new();
        match (&self.list, &list) {
            (Some(before), Some(after)) => out.extend(
                changes(before, after)
                    .into_iter()
                    .map(|c| format!("({state}) {c}")),
            ),
            (None, None) => {}
            _ => out.push(format!("({state}) running: {}", describe(&list))),
        }
        let due = self
            .repeated
            .is_none_or(|t| now.saturating_duration_since(t) >= LOG_REPEAT);
        if dead != self.dead || (dead && due) {
            out.push(format!("({state}) running now: {}", describe(&list)));
            self.repeated = Some(now);
        }
        self.dead = dead;
        self.list = list;
        out
    }
}

/// A resource wants the game's own death look (`SetGameDeathScreenEnabled(true)`).
static DEATH_LOOK_WANTED: AtomicBool = AtomicBool::new(false);
/// Ticks the death look was stopped since the last death, for the log.
static STOPPED: AtomicU32 = AtomicU32::new(0);

struct State {
    window: DeathLookWindow,
    log: EffectLog,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// `SetGameDeathScreenEnabled`: whether the game's own death look (red filter) may play.
pub fn set_death_look_wanted(wanted: bool) {
    if DEATH_LOOK_WANTED.swap(wanted, Ordering::AcqRel) != wanted {
        crate::diag_log::log("screen_effects", &format!("death look wanted={wanted}"));
    }
}

pub fn death_look_wanted() -> bool {
    DEATH_LOOK_WANTED.load(Ordering::Acquire)
}

/// Resets process-wide screen-effect policy and death-look teardown state when a session ends.
/// Safe to call from any thread (performs zero engine calls; native stop runs on the next tick).
pub fn reset_session() {
    if DEATH_LOOK_WANTED.swap(false, Ordering::AcqRel) {
        crate::diag_log::log("screen_effects", "session teardown reset death look wanted=false");
    }
    STOPPED.store(0, Ordering::Relaxed);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut window = DeathLookWindow::default();
    window.reset_for_session();
    *guard = Some(State {
        window,
        log: EffectLog::default(),
    });
}

fn log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("AMERICASM_SCREEN_FX_LOG").is_ok_and(|v| v.trim() == "1"))
}

/// The resolved addresses (absolute) this module needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenEffectAddrs {
    pub head_slot: usize,
    pub end: usize,
    pub stop: usize,
}

impl ScreenEffectAddrs {
    /// From the game base and the resolved patterns; `None` when one is missing.
    pub fn new(base: usize, sync: &crate::discovery::ResolvedWorld3dSync) -> Option<Self> {
        Some(Self {
            head_slot: base + sync.screen_effect_list_head?,
            end: base + sync.screen_effect_list_end?,
            stop: base + sync.screen_effect_stop?,
        })
    }
}

fn read_u64(at: usize) -> Option<u64> {
    crate::discovery::is_readable_range(at, 8)
        // SAFETY: 8 readable bytes at `at`.
        .then(|| unsafe { (at as *const u64).read_unaligned() })
}

fn read_u32(at: usize) -> Option<u32> {
    crate::discovery::is_readable_range(at, 4)
        // SAFETY: 4 readable bytes at `at`.
        .then(|| unsafe { (at as *const u32).read_unaligned() })
}

/// The effects running now; `None` when the list cannot be read.
///
/// # Safety
/// Main script tick thread (the list is the main thread's).
pub unsafe fn running(addrs: ScreenEffectAddrs) -> Option<Vec<ScreenEffect>> {
    walk_list(addrs.head_slot, addrs.end, &read_u64, &read_u32)
}

/// Stops each `(hash, group)` with the game's own stop.
///
/// # Safety
/// Main script tick thread; `addrs` resolved from the running game.
pub unsafe fn stop(addrs: ScreenEffectAddrs, effects: &[(u32, u32)]) {
    type StopFn = unsafe extern "C" fn(u32, u32);
    // SAFETY: the resolved `screen_effect_stop`.
    let f: StopFn = unsafe { std::mem::transmute(addrs.stop) };
    for &(hash, group) in effects {
        // SAFETY: the game's stop takes any hash and group; it only queues the stop.
        unsafe { f(hash, group) };
    }
}

/// The game's screen effects for client Lua (`GetScreenEffects`, `StopScreenEffect`,
/// `SetGameDeathScreenEnabled`). The VM runs only on the main script tick thread.
pub struct GameScreenEffects(pub ScreenEffectAddrs);

impl americasm_script_lua::ScreenEffectHost for GameScreenEffects {
    fn running(&self) -> Option<Vec<americasm_script_lua::ScreenEffectInfo>> {
        // SAFETY: called by the VM on the main script tick thread.
        let list = unsafe { running(self.0) }?;
        Some(
            list.iter()
                .map(|e| americasm_script_lua::ScreenEffectInfo {
                    hash: e.hash,
                    group: e.group,
                    strength: e.strength,
                    stopping: e.stopping,
                })
                .collect(),
        )
    }

    fn stop(&self, hash: u32, group: Option<u32>) -> usize {
        // SAFETY: called by the VM on the main script tick thread.
        let Some(list) = (unsafe { running(self.0) }) else {
            return 0;
        };
        let found = matching(&list, hash, group);
        // SAFETY: as above; effects that run now.
        unsafe { stop(self.0, &found) };
        crate::diag_log::log(
            "screen_effects",
            &format!(
                "script stop 0x{hash:08x} group={group:?}: stopped {}",
                found.len()
            ),
        );
        found.len()
    }

    fn set_death_look_wanted(&self, wanted: bool) {
        set_death_look_wanted(wanted);
    }
}

/// Every tick in play: stops the death look while the local player is dead or downed (and
/// shortly after), unless a resource wants it; logs with `AMERICASM_SCREEN_FX_LOG`.
///
/// # Safety
/// Main script tick thread; `addrs` resolved from the running game.
pub unsafe fn tick(addrs: ScreenEffectAddrs, dead: bool, now: Instant) {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(|| State {
        window: DeathLookWindow::default(),
        log: EffectLog::default(),
    });
    // The story script's own death sequence on a living player (it lost its protagonist to a
    // model swap): its red look is stopped for a while after its respawn try was dropped, and
    // for as long as the player lives once the story played its death after the last swap (the
    // story keeps asking for the look; seen stuck on a player at 100 HP).
    let story_death = crate::story_guard::ms_since_story_respawn_try()
        .is_some_and(|ms| ms < STORY_DEATH_CLEAR.as_millis() as u64)
        || (!dead && crate::story_guard::story_death_since_swap());
    let clear = st.window.step(dead, now) || story_death;
    let logging = log_enabled();
    if !clear && !logging {
        STOPPED.store(0, Ordering::Relaxed);
        return;
    }
    // SAFETY: the caller's promise.
    let list = unsafe { running(addrs) };
    let to_stop = death_look_to_stop(
        list.as_deref().unwrap_or_default(),
        clear,
        death_look_wanted(),
    );
    if !to_stop.is_empty() {
        // SAFETY: the caller's promise; effects that run now.
        unsafe { stop(addrs, &to_stop) };
        if STOPPED.fetch_add(1, Ordering::Relaxed) == 0 {
            crate::diag_log::log(
                "screen_effects",
                &format!(
                    "stopping the game's death look (dead={dead}): {}",
                    to_stop
                        .iter()
                        .map(|(h, g)| format!("0x{h:08x} group 0x{g:x}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
    }
    if !clear {
        STOPPED.store(0, Ordering::Relaxed);
    }
    if logging {
        for line in st.log.look(list, dead, now) {
            crate::diag_log::log("screen_effects", &line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Sparse memory: unwritten bytes are unreadable.
    #[derive(Default)]
    struct Fake(HashMap<usize, u8>);

    impl Fake {
        fn put(&mut self, at: usize, bytes: &[u8]) {
            for (i, b) in bytes.iter().enumerate() {
                self.0.insert(at + i, *b);
            }
        }
        fn ptr(&mut self, at: usize, to: usize) {
            self.put(at, &(to as u64).to_le_bytes());
        }
        fn effect(&mut self, at: usize, hash: u32, group: u32, next: usize) {
            self.ptr(at, at + 0x1000);
            self.ptr(at + 0x1000, at + 0x2000);
            self.put(at + 0x2000, &hash.to_le_bytes());
            self.put(at + EFFECT_STOP_OFF, &0u32.to_le_bytes());
            self.put(at + EFFECT_STRENGTH_OFF, &1.0f32.to_le_bytes());
            self.put(at + EFFECT_GROUP_OFF, &group.to_le_bytes());
            self.ptr(at + EFFECT_NEXT_OFF, next);
        }
        fn bytes<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
            let mut out = [0u8; N];
            for (i, b) in out.iter_mut().enumerate() {
                *b = *self.0.get(&(at + i))?;
            }
            Some(out)
        }
        fn walk(&self, head: usize, end: usize) -> Option<Vec<ScreenEffect>> {
            walk_list(
                head,
                end,
                &|a| self.bytes::<8>(a).map(u64::from_le_bytes),
                &|a| self.bytes::<4>(a).map(u32::from_le_bytes),
            )
        }
    }

    const HEAD: usize = 0x7ff6_0ab7_6268;
    const END: usize = 0x7ff6_0ab7_6270;
    const A: usize = 0x2_0000_0000;
    const B: usize = 0x2_1000_0000;

    fn effect(hash: u32, group: u32) -> ScreenEffect {
        ScreenEffect {
            hash,
            group,
            stopping: false,
            strength: 1.0,
        }
    }

    #[test]
    fn the_list_is_walked_to_its_end() {
        let mut m = Fake::default();
        assert_eq!(m.walk(HEAD, END), None, "unreadable is not empty");
        m.ptr(HEAD, END);
        assert_eq!(m.walk(HEAD, END), Some(vec![]));
        m.ptr(HEAD, A);
        m.effect(A, 0x1111, 0x16, B);
        m.effect(B, 0x2222, 3, END);
        let l = m.walk(HEAD, END).unwrap();
        assert_eq!(
            l.iter().map(|e| (e.hash, e.group)).collect::<Vec<_>>(),
            [(0x1111, 0x16), (0x2222, 3)]
        );
        // A broken link, and a ring that never ends.
        m.ptr(B + EFFECT_NEXT_OFF, 0);
        assert_eq!(m.walk(HEAD, END), None);
        m.ptr(B + EFFECT_NEXT_OFF, A);
        assert_eq!(m.walk(HEAD, END), None);
    }

    #[test]
    fn the_death_look_is_stopped_while_cleared_and_not_wanted() {
        // As seen at a death in game, with effects of something else.
        let list = [
            effect(0x2772_8287, 0),
            effect(0x27b8_6be7, 0),
            effect(0xfaaf_0283, 0xc),
            effect(0x3608_7935, 0xc),
            effect(0x2772_8287, 0),
            effect(0x1111, 0),
            effect(0x2772_8287, 3),
        ];
        assert_eq!(
            death_look_to_stop(&list, true, false),
            [
                (0x2772_8287, 0),
                (0x27b8_6be7, 0),
                (0xfaaf_0283, 0xc),
                (0x3608_7935, 0xc)
            ]
        );
        assert!(death_look_to_stop(&list, false, false).is_empty());
        assert!(death_look_to_stop(&list, true, true).is_empty());
        assert!(death_look_to_stop(&[], true, false).is_empty());
    }

    #[test]
    fn effects_are_matched_by_hash_and_maybe_group() {
        let list = [
            effect(0x1111, 0),
            effect(0x1111, 3),
            effect(0x1111, 3),
            effect(0x2222, 0),
        ];
        assert_eq!(matching(&list, 0x1111, None), [(0x1111, 0), (0x1111, 3)]);
        assert_eq!(matching(&list, 0x1111, Some(3)), [(0x1111, 3)]);
        assert!(matching(&list, 0x3333, None).is_empty());
    }

    #[test]
    fn the_death_look_is_cleared_while_dead_and_shortly_after() {
        let t = Instant::now();
        let s = |ms: u64| t + Duration::from_millis(ms);
        let mut w = DeathLookWindow::default();
        assert!(!w.step(false, s(0)));
        assert!(w.step(true, s(100)));
        assert!(w.step(true, s(5000)));
        // Respawned: still cleared for a moment, then not.
        assert!(w.step(false, s(5100)));
        assert!(w.step(false, s(7000)));
        assert!(!w.step(false, s(8200)));
        assert!(!w.step(false, s(20_000)));
    }

    #[test]
    fn effects_are_the_same_by_name_and_group() {
        let (a, b) = (effect(0x1111, 0x16), effect(0x2222, 0x16));
        assert!(changes(&[a], &[a]).is_empty());
        let mut weaker = a;
        weaker.strength = 0.5;
        assert!(changes(&[a], &[weaker]).is_empty());
        assert!(changes(&[a], &[a, b])[0].starts_with("began: 0x00002222 group 0x16"));
        let mut stopping = a;
        stopping.stopping = true;
        assert!(changes(&[a], &[stopping])[0].ends_with("stopping"));
        assert!(changes(&[a, b], &[b])[0].starts_with("gone: 0x00001111"));
        assert_eq!(changes(&[a], &[effect(0x1111, 3)]).len(), 2);
    }

    #[test]
    fn the_whole_list_is_repeated_while_dead() {
        let t = Instant::now();
        let s = |n| t + Duration::from_secs(n);
        let mut l = EffectLog::default();
        let a = effect(0x1111, 0);
        assert_eq!(l.look(Some(vec![]), false, s(0)), ["(alive) running: none"]);
        assert!(l.look(Some(vec![]), false, s(60)).is_empty());
        let first = l.look(Some(vec![a]), true, s(61));
        assert!(first[0].starts_with("(dead) began: 0x00001111"));
        assert!(first[1].starts_with("(dead) running now: 0x00001111"));
        assert!(l.look(Some(vec![a]), true, s(62)).is_empty());
        assert_eq!(l.look(Some(vec![a]), true, s(63)).len(), 1);
        let back = l.look(Some(vec![]), false, s(64));
        assert!(back[0].starts_with("(alive) gone: 0x00001111"));
        assert_eq!(back[1], "(alive) running now: none");
        assert_eq!(l.look(None, false, s(91)).len(), 1);
        assert!(l.look(None, false, s(92)).is_empty());
    }

    static GLOBAL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn b12_session_teardown_resets_policy_and_arms_lingering_death_look_cleanup() {
        let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();

        // Session A: resource enables game death screen and player disconnects while downed.
        set_death_look_wanted(true);
        assert!(death_look_wanted());
        STOPPED.store(7, Ordering::Relaxed);
        let mut window = DeathLookWindow::default();
        assert!(window.step(true, t0));

        // Session teardown runs (safe off main thread): must restore default policy and arm cleanup.
        reset_session();
        window.reset_for_session();

        assert!(
            !death_look_wanted(),
            "B12: process-wide DEATH_LOOK_WANTED policy must reset to false on session teardown"
        );
        assert_eq!(
            STOPPED.load(Ordering::Relaxed),
            0,
            "B12: STOPPED counter must reset on session teardown"
        );

        // Session B tick 1 (player alive): lingering red death filter from Session A must be cleared!
        let t_next = t0 + Duration::from_secs(10);
        let clear = window.step(false, t_next);
        assert!(
            clear,
            "B12: first alive tick after session teardown must clear any lingering death look"
        );
        let lingering = [effect(0x2772_8287, 0), effect(0x3608_7935, 0xc)];
        assert_eq!(
            death_look_to_stop(&lingering, clear, death_look_wanted()),
            [(0x2772_8287, 0), (0x3608_7935, 0xc)]
        );

        // Bounded window: once AFTER_DEATH_CLEAR elapses on Session B, normal alive ticks stop clearing.
        let t_settled = t_next + AFTER_DEATH_CLEAR + Duration::from_millis(100);
        assert!(
            !window.step(false, t_settled),
            "B12: post-teardown clear window must remain bounded by AFTER_DEATH_CLEAR"
        );

        // Verify global STATE itself was reset and armed by `reset_session()`.
        let global_clear = {
            let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
            let st = guard
                .as_mut()
                .expect("reset_session must initialize armed teardown state");
            st.window.step(false, t_next)
        };
        assert!(
            global_clear,
            "B12: global STATE window must be armed to clear lingering effects on next tick"
        );

        // If Server B later opts into the game death look, its new policy is respected.
        set_death_look_wanted(true);
        assert!(death_look_to_stop(&lingering, true, death_look_wanted()).is_empty());
        // Clean up global state for subsequent tests.
        reset_session();
    }
}

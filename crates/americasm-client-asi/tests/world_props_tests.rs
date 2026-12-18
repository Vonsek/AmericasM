//! Engine objects for replicated world props: the pure parts (matrix rows, handle checks, model
//! request pacing).

use std::time::{Duration, Instant};

use americasm::world_props::{
    ASK_EVERY, Ask, Asks, MAX_ASKS, RETRY_AFTER, dist, handle_good, heading_rows,
};

#[test]
fn heading_rows_turn_about_z() {
    let r = heading_rows(0.0);
    assert_eq!(r[0][..3], [1.0, 0.0, 0.0]);
    assert_eq!(r[1][..3], [-0.0, 1.0, 0.0]);
    assert_eq!(r[2][..3], [0.0, 0.0, 1.0]);

    let r = heading_rows(std::f32::consts::FRAC_PI_2);
    assert!((r[0][0]).abs() < 1e-6 && (r[0][1] - 1.0).abs() < 1e-6);
    assert!((r[1][0] + 1.0).abs() < 1e-6 && (r[1][1]).abs() < 1e-6);
    // The heading the client reads back from a matrix: atan2(row0.y, row1.y).
    let back = r[0][1].atan2(r[1][1]);
    assert!((back - std::f32::consts::FRAC_PI_2).abs() < 1e-6);

    // A bad heading gives the unturned matrix.
    assert_eq!(heading_rows(f32::NAN), heading_rows(0.0));
}

#[test]
fn handles_are_good_only_for_their_generation_and_used_slots() {
    // Slot 5, type 4, generation 3.
    let handle = (3 << 22) | (4 << 17) | 5;
    let used = 0x80;
    assert!(handle_good(handle, (3 << 17) | used, used));
    // Another generation in the slot: reused.
    assert!(!handle_good(handle, (4 << 17) | used, used));
    // Not marked used: freed.
    assert!(!handle_good(handle, 3 << 17, used));
}

#[test]
fn models_are_asked_for_every_two_seconds_until_loaded_given_up_then_retried() {
    let t0 = Instant::now();
    let mut asks = Asks::default();
    assert_eq!(asks.due(7, t0), Ask::First);
    assert_eq!(asks.due(7, t0 + Duration::from_millis(500)), Ask::Wait);
    let mut t = t0;
    for _ in 1..MAX_ASKS {
        t += ASK_EVERY;
        assert_eq!(asks.due(7, t), Ask::Again);
    }
    t += ASK_EVERY;
    assert_eq!(asks.due(7, t), Ask::GiveUp);
    t += ASK_EVERY;
    assert_eq!(asks.due(7, t), Ask::Wait);
    assert!(asks.timed_out(7, t));
    // Left alone for a while, then asked for again from the start.
    let gave_up = t - ASK_EVERY;
    assert_eq!(
        asks.due(7, gave_up + RETRY_AFTER - Duration::from_millis(1)),
        Ask::Wait
    );
    t = gave_up + RETRY_AFTER;
    assert!(!asks.timed_out(7, t));
    assert_eq!(asks.due(7, t), Ask::First);
    // Loaded: a later need starts over.
    asks.loaded(7);
    assert_eq!(asks.due(7, t), Ask::First);
}

#[test]
fn dist_is_euclidean() {
    assert!((dist([0.0, 0.0, 0.0], [3.0, 4.0, 0.0]) - 5.0).abs() < 1e-6);
}

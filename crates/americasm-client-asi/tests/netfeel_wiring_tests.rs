//! Client-side pieces of the net-feel work that the end-to-end simulator does not exercise
//! directly: the vehicle matrix <-> quaternion convention, the measured velocities we send for
//! the driven car, and the server-timeline vehicle path's correction handling.

use std::time::{Duration, Instant};

use americasm::runtime::LocalVehicleMotion;
use americasm::world_sync::{
    VEH_ERROR_DECAY_SECS, VehicleInterpBuffer, build_sector_mat34v_from_quat,
    quat_angle_between_rad,
};
use americasm_proto::quat_from_rotation_columns;

fn axis_angle(axis: [f32; 3], angle: f32) -> [f32; 4] {
    let n = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    let (s, c) = (angle * 0.5).sin_cos();
    [axis[0] / n * s, axis[1] / n * s, axis[2] / n * s, c]
}

fn yaw(angle: f32) -> [f32; 4] {
    axis_angle([0.0, 0.0, 1.0], angle)
}

/// What we read from a car (`+0x40/+0x50/+0x60` columns) must decode to the same rotation the
/// remote-vehicle writer encodes, including pitch and roll.
#[test]
fn vehicle_matrix_columns_round_trip_through_quaternion() {
    let cases = [
        yaw(0.0),
        yaw(1.2),
        yaw(-3.1),
        axis_angle([1.0, 0.0, 0.0], 0.3),
        axis_angle([0.0, 1.0, 0.0], -0.25),
        axis_angle([0.3, -0.4, 0.85], 2.4),
        axis_angle([-0.7, 0.2, 0.1], 3.0),
    ];
    for q in cases {
        let m = build_sector_mat34v_from_quat([10.0, -20.0, 5.0], q, [0.0; 3]);
        let col = |c: [f32; 4]| [c[0], c[1], c[2]];
        let back = quat_from_rotation_columns(col(m.col0), col(m.col1), col(m.col2))
            .expect("valid rotation decodes");
        let err = quat_angle_between_rad(q, back);
        assert!(
            err < 1e-3,
            "round trip of {q:?} came back as {back:?} ({err} rad off)"
        );
    }
}

#[test]
fn local_vehicle_motion_measures_velocity_and_spin() {
    let t0 = Instant::now();
    let prev = LocalVehicleMotion {
        ptr: 0x1000,
        at: t0,
        pos: [0.0, 0.0, 0.0],
        rot_quat: yaw(0.0),
        vel: [0.0; 3],
        ang_vel: [0.0; 3],
    };
    // 1 m east and 0.05 rad of yaw in 50 ms: 20 m/s and 1 rad/s raw, blended 60 % from rest.
    let t1 = t0 + Duration::from_millis(50);
    let (vel, ang) = prev.velocities_to(0x1000, t1, [1.0, 0.0, 0.0], yaw(0.05), [9.0; 3]);
    assert!((vel[0] - 12.0).abs() < 0.05, "vel {vel:?}");
    assert!(vel[1].abs() < 1e-3 && vel[2].abs() < 1e-3, "vel {vel:?}");
    assert!((ang[2] - 0.6).abs() < 0.01, "ang {ang:?}");
    assert!(ang[0].abs() < 1e-3 && ang[1].abs() < 1e-3, "ang {ang:?}");

    // Another car, a long gap or a teleport fall back to the engine velocity and no spin.
    let fallback = [3.0, 4.0, 0.0];
    for (ptr, at, pos) in [
        (0x2000, t1, [1.0, 0.0, 0.0]),
        (0x1000, t0 + Duration::from_millis(400), [1.0, 0.0, 0.0]),
        (0x1000, t1, [80.0, 0.0, 0.0]),
    ] {
        assert_eq!(
            prev.velocities_to(ptr, at, pos, yaw(0.05), fallback),
            (fallback, [0.0; 3])
        );
    }
}

/// A server-timeline vehicle that was dead-reckoned past its newest snapshot must absorb the
/// next contradicting snapshot as a fading offset (no visible jump) and converge onto it.
#[test]
fn server_timeline_vehicle_absorbs_correction_without_a_jump() {
    let t0 = Instant::now();
    let interval = Duration::from_millis(40);
    let speed = 10.0_f32;
    let mut buf = VehicleInterpBuffer::new(yaw(0.0));
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    for k in 0..=5u64 {
        let x = speed * (k as f32) * 0.04;
        buf.push_server_sample(
            at(k * 40),
            [x, 0.0, 0.0],
            yaw(0.0),
            [speed, 0.0, 0.0],
            [0.0; 3],
            0.0,
            interval,
        );
    }

    // Render 60 ms past the newest snapshot (200 ms): dead reckoning along +x.
    let mut render_ms = 180u64;
    let mut last = buf.sample_at(at(render_ms), 0.0).unwrap().pos;
    let step = |buf: &mut VehicleInterpBuffer, render_ms: u64, last: &mut [f32; 3]| {
        let p = buf.sample_at(at(render_ms), 0.0).unwrap().pos;
        let d = [p[0] - last[0], p[1] - last[1], p[2] - last[2]];
        *last = p;
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    };
    while render_ms < 260 {
        render_ms += 16;
        step(&mut buf, render_ms, &mut last);
    }
    assert!(buf.sample_at(at(render_ms), 0.0).unwrap().dead_reckoned);

    // The car actually swerved 0.8 m to the side: the next snapshot says so.
    let push = |buf: &mut VehicleInterpBuffer, ms: u64, y: f32| {
        let x = speed * ms as f32 / 1000.0;
        buf.push_server_sample(
            at(ms),
            [x, y, 0.0],
            yaw(0.0),
            [speed, 0.0, 0.0],
            [0.0; 3],
            0.0,
            interval,
        );
    };
    push(&mut buf, 240, 0.8);
    push(&mut buf, 280, 0.8);

    // Frame-to-frame motion stays close to the 16 ms * 10 m/s = 0.16 m the car really moves.
    let mut max_step = 0.0_f32;
    for _ in 0..8 {
        render_ms += 16;
        max_step = max_step.max(step(&mut buf, render_ms, &mut last));
    }
    assert!(
        max_step < 0.16 + 0.12,
        "visible jump: {max_step} m in one frame"
    );
    assert!(
        buf.take_max_correction() > 0.5,
        "the swerve was absorbed as a correction"
    );

    // After a few decay constants the pose sits on the authoritative path.
    let settle_ms = (VEH_ERROR_DECAY_SECS * 1000.0 * 5.0) as u64;
    push(&mut buf, render_ms + settle_ms, 0.8);
    let mut p = last;
    while render_ms < 280 + settle_ms {
        render_ms += 16;
        p = buf.sample_at(at(render_ms), 0.0).unwrap().pos;
    }
    assert!(
        (p[1] - 0.8).abs() < 0.02,
        "lateral position did not converge: {p:?}"
    );
}

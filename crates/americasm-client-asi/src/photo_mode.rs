//! Photo mode: a free camera around the frozen local ped with our HUD hidden.
//!
//! Toggle with `F6` (rebindable action `photo_mode`), F8 `photo` or chat `/photo`. While it is on:
//! `W`/`S` move forward and back, `A`/`D` sideways, `E`/`Q` up and down, the arrow keys look
//! around, `Shift` moves faster and `Ctrl` slower. `Backspace` or the toggle key leaves.
//!
//! This module holds the camera maths and the key layout; the runtime owns freezing the ped,
//! gating game input, polling keys and writing the camera override.

/// The camera stays within this distance of the ped, so photo mode is not a free scouting tool.
pub const MAX_CAMERA_DISTANCE_M: f32 = 30.0;
/// The camera may go at most this far below the ped's feet.
pub const MAX_DEPTH_BELOW_PED_M: f32 = 1.5;
/// Base movement speed (metres per second).
pub const MOVE_SPEED_MPS: f32 = 3.5;
/// `Shift` multiplier.
pub const FAST_MULTIPLIER: f32 = 4.0;
/// `Ctrl` multiplier.
pub const SLOW_MULTIPLIER: f32 = 0.25;
/// Arrow-key look speed (radians per second).
pub const LOOK_SPEED_RAD_PER_S: f32 = 1.4;
/// Pitch limit (about 83 degrees up or down).
pub const MAX_PITCH_RAD: f32 = 1.45;
/// Longest frame step applied at once, so a hitch never throws the camera far.
pub const MAX_STEP_S: f32 = 0.1;

/// Win32 virtual keys polled while photo mode is on.
pub mod keys {
    pub const W: i32 = 0x57;
    pub const A: i32 = 0x41;
    pub const S: i32 = 0x53;
    pub const D: i32 = 0x44;
    pub const Q: i32 = 0x51;
    pub const E: i32 = 0x45;
    pub const LEFT: i32 = 0x25;
    pub const UP: i32 = 0x26;
    pub const RIGHT: i32 = 0x27;
    pub const DOWN: i32 = 0x28;
    pub const SHIFT: i32 = 0x10;
    pub const CONTROL: i32 = 0x11;
    pub const BACKSPACE: i32 = 0x08;
}

/// One frame of photo-mode input, each axis in `-1.0..=1.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PhotoInput {
    pub forward: f32,
    pub right: f32,
    pub up: f32,
    /// Positive turns left (counter-clockwise seen from above).
    pub yaw: f32,
    /// Positive looks up.
    pub pitch: f32,
    pub fast: bool,
    pub slow: bool,
}

impl PhotoInput {
    /// Builds the input from a key-state reader (`true` = held).
    pub fn from_keys(down: impl Fn(i32) -> bool) -> Self {
        let axis = |pos: i32, neg: i32| f32::from(i8::from(down(pos)) - i8::from(down(neg)));
        Self {
            forward: axis(keys::W, keys::S),
            right: axis(keys::D, keys::A),
            up: axis(keys::E, keys::Q),
            yaw: axis(keys::LEFT, keys::RIGHT),
            pitch: axis(keys::UP, keys::DOWN),
            fast: down(keys::SHIFT),
            slow: down(keys::CONTROL),
        }
    }
}

/// Free camera state. Yaw follows the RAGE9 ped convention: heading `h` faces `[-sin h, cos h]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhotoCamera {
    anchor: [f32; 3],
    pos: [f32; 3],
    yaw: f32,
    pitch: f32,
}

fn finite3(v: [f32; 3]) -> bool {
    v.iter().all(|c| c.is_finite())
}

fn length(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Yaw and pitch of a view direction, or `None` for a zero or non-finite vector.
pub fn yaw_pitch_from_forward(fwd: [f32; 3]) -> Option<(f32, f32)> {
    let len = length(fwd);
    if !finite3(fwd) || len < 1e-4 {
        return None;
    }
    let f = [fwd[0] / len, fwd[1] / len, fwd[2] / len];
    let yaw = (-f[0]).atan2(f[1]);
    let pitch = f[2]
        .clamp(-1.0, 1.0)
        .asin()
        .clamp(-MAX_PITCH_RAD, MAX_PITCH_RAD);
    Some((yaw, pitch))
}

impl PhotoCamera {
    /// Starts at the live gameplay camera when it is known and near the ped; otherwise 3 m
    /// behind and 1 m above the ped, looking the way the ped faces.
    pub fn start(anchor: [f32; 3], ped_heading: f32, live: Option<([f32; 3], [f32; 3])>) -> Self {
        let heading = if ped_heading.is_finite() {
            ped_heading
        } else {
            0.0
        };
        if let Some((pos, fwd)) = live
            && finite3(pos)
            && let Some((yaw, pitch)) = yaw_pitch_from_forward(fwd)
        {
            let mut cam = Self {
                anchor,
                pos,
                yaw,
                pitch,
            };
            let d = [pos[0] - anchor[0], pos[1] - anchor[1], pos[2] - anchor[2]];
            if length(d) <= MAX_CAMERA_DISTANCE_M {
                cam.clamp_to_anchor();
                return cam;
            }
        }
        let (s, c) = heading.sin_cos();
        let facing = [-s, c];
        let pos = [
            anchor[0] - facing[0] * 3.0,
            anchor[1] - facing[1] * 3.0,
            anchor[2] + 1.0,
        ];
        Self {
            anchor,
            pos,
            yaw: heading,
            pitch: -0.15,
        }
    }

    pub fn pos(&self) -> [f32; 3] {
        self.pos
    }

    /// Puts the camera at `anchor + offset` looking along `yaw` / `pitch` (radians), within the
    /// usual distance limits (test framing, `AMERICASM_PHOTO_CAM_FILE`).
    pub fn place(&mut self, offset: [f32; 3], yaw: f32, pitch: f32) {
        if !finite3(offset) || !yaw.is_finite() || !pitch.is_finite() {
            return;
        }
        self.pos = [
            self.anchor[0] + offset[0],
            self.anchor[1] + offset[1],
            self.anchor[2] + offset[2],
        ];
        self.yaw = yaw.rem_euclid(std::f32::consts::TAU);
        self.pitch = pitch.clamp(-MAX_PITCH_RAD, MAX_PITCH_RAD);
        self.clamp_to_anchor();
    }

    pub fn yaw(&self) -> f32 {
        self.yaw
    }

    pub fn pitch(&self) -> f32 {
        self.pitch
    }

    /// Unit view direction.
    pub fn forward(&self) -> [f32; 3] {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        [-sy * cp, cy * cp, sp]
    }

    /// Applies one frame of input over `dt_s` seconds.
    pub fn step(&mut self, input: PhotoInput, dt_s: f32) {
        let dt = if dt_s.is_finite() {
            dt_s.clamp(0.0, MAX_STEP_S)
        } else {
            0.0
        };
        self.yaw += input.yaw.clamp(-1.0, 1.0) * LOOK_SPEED_RAD_PER_S * dt;
        self.yaw = self.yaw.rem_euclid(std::f32::consts::TAU);
        self.pitch = (self.pitch + input.pitch.clamp(-1.0, 1.0) * LOOK_SPEED_RAD_PER_S * dt)
            .clamp(-MAX_PITCH_RAD, MAX_PITCH_RAD);

        let mut speed = MOVE_SPEED_MPS;
        if input.fast {
            speed *= FAST_MULTIPLIER;
        }
        if input.slow {
            speed *= SLOW_MULTIPLIER;
        }
        let fwd = self.forward();
        let (sy, cy) = self.yaw.sin_cos();
        // Horizontal right of the view (`cross(forward, up)` flattened).
        let right = [cy, sy, 0.0f32];
        let f = input.forward.clamp(-1.0, 1.0);
        let r = input.right.clamp(-1.0, 1.0);
        let u = input.up.clamp(-1.0, 1.0);
        for i in 0..3 {
            self.pos[i] += (fwd[i] * f + right[i] * r) * speed * dt;
        }
        self.pos[2] += u * speed * dt;
        self.clamp_to_anchor();
    }

    fn clamp_to_anchor(&mut self) {
        if !finite3(self.pos) {
            self.pos = [self.anchor[0], self.anchor[1], self.anchor[2] + 1.0];
        }
        let min_z = self.anchor[2] - MAX_DEPTH_BELOW_PED_M;
        if self.pos[2] < min_z {
            self.pos[2] = min_z;
        }
        let d = [
            self.pos[0] - self.anchor[0],
            self.pos[1] - self.anchor[1],
            self.pos[2] - self.anchor[2],
        ];
        let len = length(d);
        if len > MAX_CAMERA_DISTANCE_M {
            let k = MAX_CAMERA_DISTANCE_M / len;
            self.pos = [
                self.anchor[0] + d[0] * k,
                self.anchor[1] + d[1] * k,
                self.anchor[2] + d[2] * k,
            ];
        }
    }

    /// RAGE9 `camFrame` (`[Right, Forward, Up, Pos(w = 0)]`), same layout as the Creator camera.
    pub fn frame(&self) -> [[f32; 4]; 4] {
        let fwd = self.forward();
        let mut right = [fwd[1], -fwd[0], 0.0f32];
        let rlen = (right[0] * right[0] + right[1] * right[1]).sqrt();
        if rlen > 1e-4 && rlen.is_finite() {
            right[0] /= rlen;
            right[1] /= rlen;
        } else {
            let (sy, cy) = self.yaw.sin_cos();
            right = [cy, sy, 0.0];
        }
        let up = [
            right[1] * fwd[2] - right[2] * fwd[1],
            right[2] * fwd[0] - right[0] * fwd[2],
            right[0] * fwd[1] - right[1] * fwd[0],
        ];
        [
            [right[0], right[1], right[2], 0.0],
            [fwd[0], fwd[1], fwd[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [self.pos[0], self.pos[1], self.pos[2], 0.0],
        ]
    }
}

/// Edge detector for a toggle key: `true` once per press.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyEdge {
    was_down: bool,
}

impl KeyEdge {
    pub fn pressed(&mut self, down: bool) -> bool {
        let edge = down && !self.was_down;
        self.was_down = down;
        edge
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn a_placed_camera_sits_at_the_offset_and_stays_in_range() {
        let mut cam = PhotoCamera::start([10.0, 20.0, 5.0], 0.0, None);
        cam.place([2.0, -3.0, 1.0], 1.0, 0.1);
        assert_eq!(cam.pos(), [12.0, 17.0, 6.0]);
        assert!((cam.yaw() - 1.0).abs() < 1e-6);
        cam.place([500.0, 0.0, 0.0], 0.0, 0.0);
        let d = cam.pos()[0] - 10.0;
        assert!(d <= MAX_CAMERA_DISTANCE_M + 1e-3);
    }

    #[test]
    fn starts_behind_the_ped_without_a_live_camera() {
        let cam = PhotoCamera::start([10.0, 20.0, 30.0], 0.0, None);
        // Heading 0 faces +Y, so the camera sits 3 m towards -Y and looks +Y.
        assert!(
            close(cam.pos()[0], 10.0) && close(cam.pos()[1], 17.0) && close(cam.pos()[2], 31.0)
        );
        assert!(cam.forward()[1] > 0.9);
    }

    #[test]
    fn starts_at_the_live_camera_when_it_is_near() {
        let cam = PhotoCamera::start(
            [0.0, 0.0, 0.0],
            0.0,
            Some(([2.0, -4.0, 1.5], [0.0, 1.0, 0.0])),
        );
        assert_eq!(cam.pos(), [2.0, -4.0, 1.5]);
        assert!(close(cam.yaw(), 0.0) && close(cam.pitch(), 0.0));
        // A live camera 500 m away (a cutscene, a bad read) is ignored.
        let far = PhotoCamera::start(
            [0.0, 0.0, 0.0],
            0.0,
            Some(([500.0, 0.0, 0.0], [1.0, 0.0, 0.0])),
        );
        assert!(length(far.pos()) < 4.0);
    }

    #[test]
    fn forward_and_yaw_round_trip() {
        for yaw in [0.0f32, 0.7, 1.9, 3.0, 4.4, 6.0] {
            let cam = PhotoCamera {
                anchor: [0.0; 3],
                pos: [0.0; 3],
                yaw,
                pitch: 0.3,
            };
            let (y, p) = yaw_pitch_from_forward(cam.forward()).unwrap();
            assert!(
                close(y.rem_euclid(std::f32::consts::TAU), yaw),
                "{yaw} -> {y}"
            );
            assert!(close(p, 0.3));
        }
        assert!(yaw_pitch_from_forward([0.0, 0.0, 0.0]).is_none());
        assert!(yaw_pitch_from_forward([f32::NAN, 1.0, 0.0]).is_none());
    }

    #[test]
    fn moves_and_stays_inside_the_leash() {
        let mut cam = PhotoCamera::start([0.0, 0.0, 0.0], 0.0, None);
        let start = cam.pos();
        let fwd = PhotoInput {
            forward: 1.0,
            ..PhotoInput::default()
        };
        cam.step(fwd, 0.1);
        assert!(cam.pos()[1] > start[1], "W moves along the view");
        let side = PhotoInput {
            right: 1.0,
            ..PhotoInput::default()
        };
        let before = cam.pos();
        cam.step(side, 0.1);
        assert!(
            cam.pos()[0] > before[0],
            "D moves to the right (+X when facing +Y)"
        );
        let fast = PhotoInput {
            forward: 1.0,
            fast: true,
            ..PhotoInput::default()
        };
        for _ in 0..500 {
            cam.step(fast, 0.1);
        }
        let d = length(cam.pos());
        assert!(d <= MAX_CAMERA_DISTANCE_M + 1e-3, "leash holds: {d}");
        let down = PhotoInput {
            up: -1.0,
            fast: true,
            ..PhotoInput::default()
        };
        for _ in 0..500 {
            cam.step(down, 0.1);
        }
        assert!(cam.pos()[2] >= -MAX_DEPTH_BELOW_PED_M - 1e-3);
    }

    #[test]
    fn look_keys_turn_and_pitch_is_limited() {
        let mut cam = PhotoCamera::start([0.0, 0.0, 0.0], 0.0, None);
        let yaw0 = cam.yaw();
        cam.step(
            PhotoInput {
                yaw: 1.0,
                ..PhotoInput::default()
            },
            0.1,
        );
        assert!(cam.yaw() > yaw0, "Left arrow turns left");
        for _ in 0..200 {
            cam.step(
                PhotoInput {
                    pitch: 1.0,
                    ..PhotoInput::default()
                },
                0.1,
            );
        }
        assert!(close(cam.pitch(), MAX_PITCH_RAD));
        // A huge or broken frame time is capped.
        let before = cam.pos();
        cam.step(
            PhotoInput {
                forward: 1.0,
                ..PhotoInput::default()
            },
            f32::INFINITY,
        );
        assert_eq!(cam.pos(), before);
        cam.step(
            PhotoInput {
                forward: 1.0,
                ..PhotoInput::default()
            },
            50.0,
        );
        assert!(
            length([
                cam.pos()[0] - before[0],
                cam.pos()[1] - before[1],
                cam.pos()[2] - before[2]
            ]) <= MOVE_SPEED_MPS * MAX_STEP_S + 1e-3
        );
    }

    #[test]
    fn frame_is_orthonormal_with_position_last() {
        let mut cam = PhotoCamera::start([5.0, 5.0, 5.0], 1.0, None);
        cam.step(
            PhotoInput {
                pitch: -1.0,
                yaw: 0.5,
                ..PhotoInput::default()
            },
            0.1,
        );
        let f = cam.frame();
        let dot = |a: [f32; 4], b: [f32; 4]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        for row in &f[..3] {
            assert!(close(dot(*row, *row), 1.0));
            assert_eq!(row[3], 0.0);
        }
        assert!(
            close(dot(f[0], f[1]), 0.0)
                && close(dot(f[1], f[2]), 0.0)
                && close(dot(f[0], f[2]), 0.0)
        );
        assert_eq!([f[3][0], f[3][1], f[3][2]], cam.pos());
        assert!(f[2][2] > 0.0, "up points up");
    }

    #[test]
    fn keys_map_to_axes_and_edges_fire_once() {
        let held = [keys::W, keys::D, keys::Q, keys::LEFT, keys::SHIFT];
        let input = PhotoInput::from_keys(|vk| held.contains(&vk));
        assert_eq!(input.forward, 1.0);
        assert_eq!(input.right, 1.0);
        assert_eq!(input.up, -1.0);
        assert_eq!(input.yaw, 1.0);
        assert_eq!(input.pitch, 0.0);
        assert!(input.fast && !input.slow);
        let mut edge = KeyEdge::default();
        assert!(edge.pressed(true));
        assert!(!edge.pressed(true));
        assert!(!edge.pressed(false));
        assert!(edge.pressed(true));
    }
}

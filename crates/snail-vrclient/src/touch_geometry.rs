//! Oculus Touch / Touch Plus controller geometry in the OpenVR `/pose/raw` frame.
//!
//! OpenXR and OpenVR share the world convention (right-handed, `+Y` up, `-Z` forward,
//! metres), so converting a controller pose needs no axis flips. What differs is the
//! controller's local origin: OpenXR `grip/pose` sits in the handle, while OpenVR
//! `/pose/raw` is the render model origin that VRChat (and every SteamVR app) builds its own
//! hand and pointer offsets on.
//!
//! Valve publishes where each OpenXR pose sits inside the raw frame in the SteamVR render
//! models `oculus_quest2_controller_{left,right}.json` and
//! `oculus_quest_plus_controller_{left,right}.json` (identical values), under
//! `components.<name>.component_local`. Each component is `T(origin) · R(rotate_xyz)`.
//!
//! On a Quest 3S with Touch Plus, Meta's runtime reports `grip⁻¹ · aim` as exactly
//! `G⁻¹ · A` built from these tables (`Rx(-60°)`, `[0, -67.3, -73.5] mm`, zero spread; see
//! `docs/plans/VRCHAT_CONTROLLER_POSE_EXACT_PLAN.md`), which confirms both the numbers and the
//! `rotate_xyz` convention used here.

use crate::abi::HmdMatrix34_t;
use crate::actions_json::HandSide;
use crate::math::{mul_mat34, rigid_inverse};

/// One render model component: `origin` (metres) and `rotate_xyz` (degrees), both in the
/// controller's `/pose/raw` frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ComponentLocal {
    pub origin: [f32; 3],
    pub rotate_xyz_deg: [f32; 3],
}

impl ComponentLocal {
    /// Component pose in the raw frame: `T(origin) · Rx · Ry · Rz`.
    pub fn in_raw(&self) -> HmdMatrix34_t {
        let [x, y, z] = self.rotate_xyz_deg.map(f32::to_radians);
        let (sx, cx) = x.sin_cos();
        let (sy, cy) = y.sin_cos();
        let (sz, cz) = z.sin_cos();
        let rx = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
        let ry = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
        let rz = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
        let r = mul3(&mul3(&rx, &ry), &rz);
        let [ox, oy, oz] = self.origin;
        HmdMatrix34_t {
            m: [
                [r[0][0], r[0][1], r[0][2], ox],
                [r[1][0], r[1][1], r[1][2], oy],
                [r[2][0], r[2][1], r[2][2], oz],
            ],
        }
    }
}

/// The components SnailXR uses for one hand.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandGeometry {
    /// Where OpenXR `grip/pose` sits in the raw frame.
    pub openxr_grip: ComponentLocal,
    /// Where OpenXR `aim/pose` sits in the raw frame (used to validate the table).
    pub openxr_aim: ComponentLocal,
}

/// `oculus_quest_plus_controller_left.json` (same as `oculus_quest2_controller_left.json`).
pub const LEFT: HandGeometry = HandGeometry {
    openxr_grip: ComponentLocal {
        origin: [0.007, -0.001_829_41, 0.101_948_2],
        rotate_xyz_deg: [20.6, 0.0, 0.0],
    },
    openxr_aim: ComponentLocal {
        origin: [0.007, -0.038_947_66, 0.009_496_94],
        rotate_xyz_deg: [-39.4, 0.0, 0.0],
    },
};

/// `oculus_quest_plus_controller_right.json` (same as `oculus_quest2_controller_right.json`).
pub const RIGHT: HandGeometry = HandGeometry {
    openxr_grip: ComponentLocal {
        origin: [-0.007, -0.001_829_41, 0.101_948_2],
        rotate_xyz_deg: [20.6, 0.0, 0.0],
    },
    openxr_aim: ComponentLocal {
        origin: [-0.007, -0.038_947_66, 0.009_496_94],
        rotate_xyz_deg: [-39.4, 0.0, 0.0],
    },
};

pub const fn hand(side: HandSide) -> &'static HandGeometry {
    match side {
        HandSide::Left => &LEFT,
        HandSide::Right => &RIGHT,
    }
}

/// Local transform taking an OpenXR `grip/pose` to OpenVR `/pose/raw`:
/// `raw = grip · grip_to_raw(side)`, i.e. the inverse of the `openxr_grip` component.
pub fn grip_to_raw(side: HandSide) -> HmdMatrix34_t {
    rigid_inverse(&hand(side).openxr_grip.in_raw())
}

/// `aim` expressed in the `grip` frame according to the table (`G⁻¹ · A`).
pub fn aim_in_grip(side: HandSide) -> HmdMatrix34_t {
    mul_mat34(&grip_to_raw(side), &hand(side).openxr_aim.in_raw())
}

fn mul3(a: &[[f32; 3]; 3], b: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for (r, row) in out.iter_mut().enumerate() {
        for (c, cell) in row.iter_mut().enumerate() {
            *cell = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(a: &HmdMatrix34_t, b: &HmdMatrix34_t, eps: f32) {
        for r in 0..3 {
            for c in 0..4 {
                assert!(
                    (a.m[r][c] - b.m[r][c]).abs() < eps,
                    "m[{r}][{c}] {} vs {}",
                    a.m[r][c],
                    b.m[r][c]
                );
            }
        }
    }

    #[test]
    fn grip_round_trips_through_raw() {
        for side in [HandSide::Left, HandSide::Right] {
            let g = hand(side).openxr_grip.in_raw();
            let identity = mul_mat34(&g, &grip_to_raw(side));
            assert_close(&identity, &crate::math::identity_matrix34(), 1e-6);
        }
    }

    #[test]
    fn raw_origin_in_grip_frame_matches_steamvr() {
        // G⁻¹ = Rx(-20.6°) with translation -Rx(-20.6°)·origin.
        let l = grip_to_raw(HandSide::Left);
        let r = grip_to_raw(HandSide::Right);
        let expected = [-0.007, -0.034_157, -0.096_076];
        for (i, &e) in expected.iter().enumerate() {
            assert!((l.m[i][3] - e).abs() < 2e-5, "left t[{i}]={}", l.m[i][3]);
        }
        // Right hand mirrors X only.
        assert!((r.m[0][3] + l.m[0][3]).abs() < 1e-7);
        assert!((r.m[1][3] - l.m[1][3]).abs() < 1e-7);
        assert!((r.m[2][3] - l.m[2][3]).abs() < 1e-7);
        // Pure pitch about X: raw -Z lands 20.6° below grip -Z.
        let pitch = l.m[2][1].atan2(l.m[1][1]).to_degrees();
        assert!((pitch + 20.6).abs() < 1e-4, "pitch {pitch}");
        assert!(l.m[0][1].abs() < 1e-7 && l.m[0][2].abs() < 1e-7);
    }

    /// The relation measured on the Quest 3S (plan step 0): `grip⁻¹ · aim`
    /// is `Rx(-60°)` with translation `[0, -67.3, -73.5] mm` for both hands.
    #[test]
    fn aim_relative_to_grip_matches_quest_measurement() {
        for side in [HandSide::Left, HandSide::Right] {
            let x = aim_in_grip(side);
            let pitch = x.m[2][1].atan2(x.m[1][1]).to_degrees();
            assert!((pitch + 60.0).abs() < 0.01, "{side:?} pitch {pitch}");
            assert!(x.m[0][1].abs() < 1e-6 && x.m[0][2].abs() < 1e-6);
            let t_mm = [x.m[0][3] * 1e3, x.m[1][3] * 1e3, x.m[2][3] * 1e3];
            let expected = [0.0, -67.3, -73.5];
            for i in 0..3 {
                assert!(
                    (t_mm[i] - expected[i]).abs() < 0.1,
                    "{side:?} t_mm[{i}]={}",
                    t_mm[i]
                );
            }
        }
    }
}

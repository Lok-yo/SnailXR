//! Touch Plus (Quest 3 / 3S) controller render models served through `IVRRenderModels`.
//!
//! The data comes from `assets/rendermodels/touch_plus/touch_plus_<side>.snailrm`, baked by
//! `tools/rendermodels/touch_plus_model.py` from the WebXR Input Profiles GLB (MIT; origin and
//! license next to the assets). Meshes are in the OpenVR device frame (`/pose/raw`) at rest.
//! Moving components carry the WebXR animation responses, evaluated here from live input: a
//! response moves its component by `pivot · L(v) · L(rest)⁻¹ · pivot⁻¹`, where `L(v)` lerps the
//! translation and slerps the rotation between `min` and `max`, and responses compose from the
//! outermost glTF node inwards. The `.snailrm` layout is documented in the bake script.

use std::sync::OnceLock;

use snail_local_ipc::{touch_plus_buttons, TouchPlusControllerState};

use crate::abi::{
    k_EButton_A, k_EButton_ApplicationMenu, k_EButton_Axis0, k_EButton_Axis1, k_EButton_Grip,
    HmdMatrix34_t, HmdVector3_t, RenderModel_Vertex_t, TextureID_t, VRComponentProperty_IsPressed,
    VRComponentProperty_IsStatic, VRComponentProperty_IsTouched, VRComponentProperty_IsVisible,
    VRControllerState001_t,
};
use crate::actions_json::HandSide;
use crate::math::{identity_matrix34, mul_mat34, rigid_inverse};

static LEFT_BLOB: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/rendermodels/touch_plus/touch_plus_left.snailrm"
));
static RIGHT_BLOB: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/rendermodels/touch_plus/touch_plus_right.snailrm"
));

const MAGIC: &[u8; 4] = b"SNRM";
const VERSION: u32 = 1;
const NAME_LEN: usize = 32;
const MAX_COMPONENTS: u32 = 16;
const MAX_RESPONSES: u32 = 4;

// The blob stores vertices with the exact `RenderModel_Vertex_t` layout (8 × f32).
const _: () = assert!(std::mem::size_of::<RenderModel_Vertex_t>() == 32);

/// Diffuse texture id of the left controller (`LoadTexture_Async`).
pub const LEFT_TEXTURE_ID: TextureID_t = 1;
/// Diffuse texture id of the right controller (`LoadTexture_Async`).
pub const RIGHT_TEXTURE_ID: TextureID_t = 2;

/// Render model names accepted for the controllers. The first is the one SnailXR reports in
/// `Prop_RenderModelName_String`; the second is SteamVR's name for the Touch Plus.
const MODEL_PREFIXES: [&str; 2] = ["oculus_quest2_controller_", "oculus_quest_plus_controller_"];

/// Input that drives a response (wire values of the bake script).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseSource {
    Trigger,
    Squeeze,
    ThumbstickClick,
    /// WebXR x axis: value `(x + 1) / 2`, `+x` = right.
    ThumbstickX,
    /// WebXR y axis: value `(1 - y_openvr) / 2`, WebXR `+y` = down.
    ThumbstickY,
    ButtonX,
    ButtonY,
    ButtonA,
    ButtonB,
}

impl ResponseSource {
    fn from_wire(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::Trigger,
            2 => Self::Squeeze,
            3 => Self::ThumbstickClick,
            4 => Self::ThumbstickX,
            5 => Self::ThumbstickY,
            6 => Self::ButtonX,
            7 => Self::ButtonY,
            8 => Self::ButtonA,
            9 => Self::ButtonB,
            _ => return None,
        })
    }
}

/// Translation + unit rotation quaternion `(x, y, z, w)`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Trs {
    t: [f32; 3],
    q: [f32; 4],
}

impl Trs {
    fn from_wire(v: [f32; 7]) -> Result<Self, String> {
        let q = [v[3], v[4], v[5], v[6]];
        let norm = dot4(q, q).sqrt();
        if (norm - 1.0).abs() > 1e-3 {
            return Err(format!("quaternion norm {norm} is not 1"));
        }
        Ok(Self {
            t: [v[0], v[1], v[2]],
            q: q.map(|c| c / norm),
        })
    }

    /// Lerp of the translation and shortest-path slerp of the rotation.
    fn interpolate(a: &Self, b: &Self, s: f32) -> Self {
        let t = std::array::from_fn(|i| a.t[i] + (b.t[i] - a.t[i]) * s);
        let mut bq = b.q;
        let mut d = dot4(a.q, bq);
        if d < 0.0 {
            bq = bq.map(|c| -c);
            d = -d;
        }
        let q = if d > 0.9995 {
            let q: [f32; 4] = std::array::from_fn(|i| a.q[i] + (bq[i] - a.q[i]) * s);
            let n = dot4(q, q).sqrt();
            q.map(|c| c / n)
        } else {
            let theta = d.acos();
            let sin = theta.sin();
            let wa = ((1.0 - s) * theta).sin() / sin;
            let wb = (s * theta).sin() / sin;
            std::array::from_fn(|i| a.q[i] * wa + bq[i] * wb)
        };
        Self { t, q }
    }

    fn matrix(&self) -> HmdMatrix34_t {
        let [x, y, z, w] = self.q;
        let [tx, ty, tz] = self.t;
        HmdMatrix34_t {
            m: [
                [
                    1.0 - 2.0 * (y * y + z * z),
                    2.0 * (x * y - z * w),
                    2.0 * (x * z + y * w),
                    tx,
                ],
                [
                    2.0 * (x * y + z * w),
                    1.0 - 2.0 * (x * x + z * z),
                    2.0 * (y * z - x * w),
                    ty,
                ],
                [
                    2.0 * (x * z - y * w),
                    2.0 * (y * z + x * w),
                    1.0 - 2.0 * (x * x + y * y),
                    tz,
                ],
            ],
        }
    }
}

fn dot4(a: [f32; 4], b: [f32; 4]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

/// One WebXR visual response: an animated glTF node above the component's mesh.
#[derive(Clone, Copy, Debug)]
pub struct Response {
    pub source: ResponseSource,
    /// `raw <- frame of the animated node's parent`, at rest.
    pivot: HmdMatrix34_t,
    pivot_inv: HmdMatrix34_t,
    min: Trs,
    max: Trs,
    rest_inv: HmdMatrix34_t,
}

impl Response {
    /// Rigid motion of the component in the raw frame for `value` in `0..=1`.
    pub fn delta(&self, value: f32) -> HmdMatrix34_t {
        let s = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let local = Trs::interpolate(&self.min, &self.max, s).matrix();
        let moved = mul_mat34(&mul_mat34(&self.pivot, &local), &self.rest_inv);
        mul_mat34(&moved, &self.pivot_inv)
    }
}

/// A component with its own mesh (named like SteamVR's `oculus_quest_plus_controller_*`).
#[derive(Debug)]
pub struct Component {
    pub name: String,
    pub vertices: Vec<RenderModel_Vertex_t>,
    pub indices: Vec<u16>,
    pub responses: Vec<Response>,
}

impl Component {
    pub fn is_static(&self) -> bool {
        self.responses.is_empty()
    }

    /// `mTrackingToComponentRenderModel` for the given input: identity at rest.
    pub fn transform(&self, input: &ControllerInput) -> HmdMatrix34_t {
        self.responses.iter().fold(identity_matrix34(), |acc, r| {
            mul_mat34(&acc, &r.delta(input.value(r.source)))
        })
    }
}

/// A parsed `.snailrm`.
#[derive(Debug)]
pub struct TouchPlusModel<'a> {
    pub components: Vec<Component>,
    /// Every component at rest in one mesh, for apps that load the model without components.
    pub combined_vertices: Vec<RenderModel_Vertex_t>,
    pub combined_indices: Vec<u16>,
    pub tex_width: u16,
    pub tex_height: u16,
    /// RGBA8, `tex_width * tex_height * 4` bytes.
    pub texels: &'a [u8],
}

impl TouchPlusModel<'_> {
    pub fn component(&self, name: &str) -> Option<&Component> {
        self.components.iter().find(|c| c.name == name)
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.data.len())
            .ok_or_else(|| format!("truncated at byte {} (need {n} more)", self.pos))?;
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut out = [0_u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn f32s<const N: usize>(&mut self) -> Result<[f32; N], String> {
        let mut out = [0.0_f32; N];
        for v in &mut out {
            *v = f32::from_le_bytes(self.array()?);
            if !v.is_finite() {
                return Err(format!("non-finite float before byte {}", self.pos));
            }
        }
        Ok(out)
    }
}

fn rigid_from_wire(v: [f32; 12]) -> Result<HmdMatrix34_t, String> {
    let m = HmdMatrix34_t {
        m: [
            [v[0], v[1], v[2], v[3]],
            [v[4], v[5], v[6], v[7]],
            [v[8], v[9], v[10], v[11]],
        ],
    };
    for i in 0..3 {
        for j in 0..3 {
            let d: f32 = (0..3).map(|k| m.m[i][k] * m.m[j][k]).sum();
            let want = if i == j { 1.0 } else { 0.0 };
            if (d - want).abs() > 1e-4 {
                return Err("pivot is not a rigid transform".into());
            }
        }
    }
    let det = m.m[0][0] * (m.m[1][1] * m.m[2][2] - m.m[1][2] * m.m[2][1])
        - m.m[0][1] * (m.m[1][0] * m.m[2][2] - m.m[1][2] * m.m[2][0])
        + m.m[0][2] * (m.m[1][0] * m.m[2][1] - m.m[1][1] * m.m[2][0]);
    if (det - 1.0).abs() > 1e-4 {
        return Err("pivot is not a proper rigid transform".into());
    }
    Ok(m)
}

fn parse_component(r: &mut Reader<'_>) -> Result<Component, String> {
    let raw_name = r.take(NAME_LEN)?;
    let len = raw_name
        .iter()
        .position(|&b| b == 0)
        .ok_or("component name is not NUL terminated")?;
    let name = std::str::from_utf8(&raw_name[..len]).map_err(|_| "component name is not UTF-8")?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!("bad component name {name:?}"));
    }
    let vertex_count = r.u32()?;
    let index_count = r.u32()?;
    let response_count = r.u32()?;
    if vertex_count == 0 || vertex_count > u32::from(u16::MAX) + 1 {
        return Err(format!("{name}: bad vertex count {vertex_count}"));
    }
    if index_count == 0 || index_count % 3 != 0 {
        return Err(format!("{name}: bad index count {index_count}"));
    }
    if response_count > MAX_RESPONSES {
        return Err(format!("{name}: too many responses ({response_count})"));
    }
    let response_bytes = (response_count as usize).checked_mul(4 + (12 + 7 * 3) * 4);
    let vertex_bytes = (vertex_count as usize).checked_mul(32);
    let index_bytes = (index_count as usize)
        .checked_mul(2)
        .and_then(|n| n.checked_add(if index_count % 2 == 1 { 2 } else { 0 }));
    let needed = response_bytes
        .and_then(|a| vertex_bytes.and_then(|b| a.checked_add(b)))
        .and_then(|ab| index_bytes.and_then(|c| ab.checked_add(c)))
        .ok_or_else(|| format!("{name}: component byte size overflow"))?;
    if needed > r.remaining() {
        return Err(format!(
            "{name}: truncated component body (need {needed} bytes, have {})",
            r.remaining()
        ));
    }

    let mut responses = Vec::with_capacity(response_count as usize);
    for _ in 0..response_count {
        let wire = r.u32()?;
        let source = ResponseSource::from_wire(wire)
            .ok_or_else(|| format!("{name}: unknown response source {wire}"))?;
        let pivot = rigid_from_wire(r.f32s::<12>()?).map_err(|e| format!("{name}: {e}"))?;
        let min = Trs::from_wire(r.f32s::<7>()?).map_err(|e| format!("{name}: {e}"))?;
        let max = Trs::from_wire(r.f32s::<7>()?).map_err(|e| format!("{name}: {e}"))?;
        let rest = Trs::from_wire(r.f32s::<7>()?).map_err(|e| format!("{name}: {e}"))?;
        responses.push(Response {
            source,
            pivot,
            pivot_inv: rigid_inverse(&pivot),
            min,
            max,
            rest_inv: rigid_inverse(&rest.matrix()),
        });
    }

    let mut vertices = Vec::with_capacity(vertex_count as usize);
    for _ in 0..vertex_count {
        let v = r.f32s::<8>()?;
        vertices.push(RenderModel_Vertex_t {
            vPosition: HmdVector3_t {
                v: [v[0], v[1], v[2]],
            },
            vNormal: HmdVector3_t {
                v: [v[3], v[4], v[5]],
            },
            rfTextureCoord: [v[6], v[7]],
        });
    }

    let mut indices = Vec::with_capacity(index_count as usize);
    for _ in 0..index_count {
        let i = r.u16()?;
        if u32::from(i) >= vertex_count {
            return Err(format!("{name}: index {i} out of range"));
        }
        indices.push(i);
    }
    if index_count % 2 == 1 {
        r.take(2)?;
    }

    Ok(Component {
        name: name.to_owned(),
        vertices,
        indices,
        responses,
    })
}

/// Parses and validates a `.snailrm` blob.
pub fn parse(blob: &[u8]) -> Result<TouchPlusModel<'_>, String> {
    let mut r = Reader { data: blob, pos: 0 };
    if r.take(4)? != MAGIC {
        return Err("bad magic".into());
    }
    let version = r.u32()?;
    if version != VERSION {
        return Err(format!("unsupported version {version}"));
    }
    let tex_width = r.u16()?;
    let tex_height = r.u16()?;
    if tex_width == 0 || tex_height == 0 {
        return Err("empty texture".into());
    }
    let count = r.u32()?;
    if count == 0 || count > MAX_COMPONENTS {
        return Err(format!("bad component count {count}"));
    }

    let mut components: Vec<Component> = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let comp = parse_component(&mut r)?;
        if components.iter().any(|c| c.name == comp.name) {
            return Err(format!("duplicate component {}", comp.name));
        }
        components.push(comp);
    }

    let texels = r.take(usize::from(tex_width) * usize::from(tex_height) * 4)?;
    if r.pos != blob.len() {
        return Err(format!("{} trailing bytes", blob.len() - r.pos));
    }

    let mut combined_vertices = Vec::new();
    let mut combined_indices = Vec::new();
    for comp in &components {
        let base = u16::try_from(combined_vertices.len())
            .map_err(|_| "combined mesh exceeds u16 indices".to_owned())?;
        combined_vertices.extend_from_slice(&comp.vertices);
        if combined_vertices.len() > usize::from(u16::MAX) + 1 {
            return Err("combined mesh exceeds u16 indices".into());
        }
        combined_indices.extend(comp.indices.iter().map(|&i| base + i));
    }

    Ok(TouchPlusModel {
        components,
        combined_vertices,
        combined_indices,
        tex_width,
        tex_height,
        texels,
    })
}

/// The embedded model for `side`, parsed once. `None` only if the embedded blob is invalid
/// (covered by tests).
pub fn touch_plus(side: HandSide) -> Option<&'static TouchPlusModel<'static>> {
    static LEFT: OnceLock<Option<TouchPlusModel<'static>>> = OnceLock::new();
    static RIGHT: OnceLock<Option<TouchPlusModel<'static>>> = OnceLock::new();
    let (cell, blob, label) = match side {
        HandSide::Left => (&LEFT, LEFT_BLOB, "left"),
        HandSide::Right => (&RIGHT, RIGHT_BLOB, "right"),
    };
    cell.get_or_init(|| match parse(blob) {
        Ok(model) => Some(model),
        Err(e) => {
            eprintln!("[snail-vrclient] embedded Touch Plus {label} render model is invalid: {e}");
            None
        }
    })
    .as_ref()
}

pub fn texture_id(side: HandSide) -> TextureID_t {
    match side {
        HandSide::Left => LEFT_TEXTURE_ID,
        HandSide::Right => RIGHT_TEXTURE_ID,
    }
}

pub fn side_for_texture_id(id: TextureID_t) -> Option<HandSide> {
    match id {
        LEFT_TEXTURE_ID => Some(HandSide::Left),
        RIGHT_TEXTURE_ID => Some(HandSide::Right),
        _ => None,
    }
}

/// A controller render model name resolved against the embedded models.
#[derive(Clone, Copy, Debug)]
pub struct ControllerModelRef {
    pub side: HandSide,
    pub model: &'static TouchPlusModel<'static>,
    /// `Some` for a per-component render model (`<model>_<component>`), `None` for the full
    /// controller.
    pub component: Option<&'static Component>,
}

/// Resolves `oculus_quest2_controller_<side>` (or the `oculus_quest_plus_controller_` alias),
/// optionally followed by `_<component>`.
pub fn resolve_controller_model(name: &str) -> Option<ControllerModelRef> {
    let rest = MODEL_PREFIXES.iter().find_map(|p| name.strip_prefix(p))?;
    let (side, rest) = match rest.strip_prefix("left") {
        Some(rest) => (HandSide::Left, rest),
        None => (HandSide::Right, rest.strip_prefix("right")?),
    };
    let model = touch_plus(side)?;
    let component = if rest.is_empty() {
        None
    } else {
        Some(model.component(rest.strip_prefix('_')?)?)
    };
    Some(ControllerModelRef {
        side,
        model,
        component,
    })
}

/// Component `comp` of the full controller model `name` (not of a per-component model).
pub fn controller_component(name: &str, comp: &str) -> Option<(HandSide, &'static Component)> {
    let r = resolve_controller_model(name)?;
    if r.component.is_some() {
        return None;
    }
    Some((r.side, r.model.component(comp)?))
}

/// Controller input that drives the components, from either input path.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ControllerInput {
    pub connected: bool,
    pub trigger: f32,
    pub squeeze: f32,
    /// OpenVR convention: `+x` = right, `+y` = forward/up.
    pub thumbstick: [f32; 2],
    /// `touch_plus_buttons` bits.
    pub pressed: u64,
    /// `touch_plus_buttons` bits.
    pub touched: u64,
}

impl ControllerInput {
    pub fn from_touch_plus(ctrl: &TouchPlusControllerState) -> Self {
        Self {
            connected: ctrl.connected,
            trigger: ctrl.trigger,
            squeeze: ctrl.grip,
            thumbstick: ctrl.thumbstick,
            pressed: ctrl.buttons_pressed,
            touched: ctrl.buttons_touched,
        }
    }

    /// From the legacy `GetControllerState` layout (see `VrClientState::controller_state_legacy`):
    /// axis 0 = thumbstick, axis 1 = trigger, axis 2 = grip; `A` stands for A/X and
    /// `ApplicationMenu` for B/Y.
    pub fn from_legacy(cs: &VRControllerState001_t) -> Self {
        let cs = *cs;
        let axes = cs.rAxis;
        let bits = |mask: u64| -> u64 {
            let mut out = 0;
            if mask & (1 << k_EButton_A) != 0 {
                out |= touch_plus_buttons::A | touch_plus_buttons::X;
            }
            if mask & (1 << k_EButton_ApplicationMenu) != 0 {
                out |= touch_plus_buttons::B | touch_plus_buttons::Y;
            }
            if mask & (1 << k_EButton_Grip) != 0 {
                out |= touch_plus_buttons::GRIP_CLICK;
            }
            if mask & (1 << k_EButton_Axis1) != 0 {
                out |= touch_plus_buttons::TRIGGER_CLICK;
            }
            if mask & (1 << k_EButton_Axis0) != 0 {
                out |= touch_plus_buttons::THUMBSTICK_CLICK;
            }
            out
        };
        Self {
            connected: true,
            trigger: axes[1].x,
            squeeze: axes[2].x,
            thumbstick: [axes[0].x, axes[0].y],
            pressed: bits(cs.ulButtonPressed),
            touched: bits(cs.ulButtonTouched),
        }
    }

    /// Response value in `0..=1`; the rest pose when disconnected. Non-finite input counts
    /// as rest.
    pub fn value(&self, source: ResponseSource) -> f32 {
        fn finite(v: f32) -> f32 {
            if v.is_finite() {
                v
            } else {
                0.0
            }
        }
        let connected = self.connected;
        let pressed = |bit: u64| f32::from(u8::from(connected && self.pressed & bit != 0));
        let analog = |v: f32| if connected { finite(v) } else { 0.0 };
        let v = match source {
            ResponseSource::Trigger => analog(self.trigger),
            ResponseSource::Squeeze => analog(self.squeeze),
            ResponseSource::ThumbstickClick => pressed(touch_plus_buttons::THUMBSTICK_CLICK),
            ResponseSource::ThumbstickX => (analog(self.thumbstick[0]) + 1.0) * 0.5,
            ResponseSource::ThumbstickY => (1.0 - analog(self.thumbstick[1])) * 0.5,
            ResponseSource::ButtonX => pressed(touch_plus_buttons::X),
            ResponseSource::ButtonY => pressed(touch_plus_buttons::Y),
            ResponseSource::ButtonA => pressed(touch_plus_buttons::A),
            ResponseSource::ButtonB => pressed(touch_plus_buttons::B),
        };
        v.clamp(0.0, 1.0)
    }
}

/// `uProperties` of a controller component.
pub fn component_properties(comp: &Component, input: &ControllerInput) -> u32 {
    let mut props = VRComponentProperty_IsVisible;
    if comp.is_static() {
        props |= VRComponentProperty_IsStatic;
    }
    if !input.connected {
        return props;
    }
    let bit = |mask: u64, bit: u64| mask & bit != 0;
    let button = |b: u64| (bit(input.touched, b), bit(input.pressed, b));
    let (touched, pressed) = match comp.name.as_str() {
        "trigger" => (
            input.trigger >= 0.05 || bit(input.touched, touch_plus_buttons::TRIGGER_CLICK),
            input.trigger >= 0.75 || bit(input.pressed, touch_plus_buttons::TRIGGER_CLICK),
        ),
        "button_grip" => (
            input.squeeze >= 0.05 || bit(input.touched, touch_plus_buttons::GRIP_CLICK),
            input.squeeze >= 0.75 || bit(input.pressed, touch_plus_buttons::GRIP_CLICK),
        ),
        "thumbstick" => button(touch_plus_buttons::THUMBSTICK_CLICK),
        "button_x" => button(touch_plus_buttons::X),
        "button_y" => button(touch_plus_buttons::Y),
        "button_a" => button(touch_plus_buttons::A),
        "button_b" => button(touch_plus_buttons::B),
        _ => (false, false),
    };
    if touched || pressed {
        props |= VRComponentProperty_IsTouched;
    }
    if pressed {
        props |= VRComponentProperty_IsPressed;
    }
    props
}

/// Legacy `ulButtonPressed` bits that drive a component (see `VrClientState::controller_state_legacy`).
pub fn component_button_mask(comp: &str) -> u64 {
    match comp {
        "trigger" => 1 << k_EButton_Axis1,
        "button_grip" => 1 << k_EButton_Grip,
        "thumbstick" => 1 << k_EButton_Axis0,
        "button_x" | "button_a" => 1 << k_EButton_A,
        "button_y" | "button_b" => 1 << k_EButton_ApplicationMenu,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIDES: [HandSide; 2] = [HandSide::Left, HandSide::Right];
    const LEFT_COMPONENTS: [&str; 6] = [
        "body",
        "trigger",
        "button_grip",
        "thumbstick",
        "button_x",
        "button_y",
    ];
    const RIGHT_COMPONENTS: [&str; 6] = [
        "body",
        "trigger",
        "button_grip",
        "thumbstick",
        "button_a",
        "button_b",
    ];

    fn model(side: HandSide) -> &'static TouchPlusModel<'static> {
        touch_plus(side).expect("embedded model parses")
    }

    fn bounds(vertices: &[RenderModel_Vertex_t]) -> ([f32; 3], [f32; 3]) {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for v in vertices {
            let p = v.vPosition.v;
            for i in 0..3 {
                lo[i] = lo[i].min(p[i]);
                hi[i] = hi[i].max(p[i]);
            }
        }
        (lo, hi)
    }

    fn apply(m: &HmdMatrix34_t, p: [f32; 3]) -> [f32; 3] {
        let m = m.m;
        [0, 1, 2].map(|r| m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3])
    }

    fn rotation_angle_deg(m: &HmdMatrix34_t) -> f32 {
        let m = m.m;
        let trace = m[0][0] + m[1][1] + m[2][2];
        ((trace - 1.0) * 0.5).clamp(-1.0, 1.0).acos().to_degrees()
    }

    fn assert_identity(m: &HmdMatrix34_t, what: &str) {
        let id = identity_matrix34();
        for r in 0..3 {
            for c in 0..4 {
                assert!(
                    (m.m[r][c] - id.m[r][c]).abs() < 1e-5,
                    "{what}: not identity at rest: {m:?}"
                );
            }
        }
    }

    fn input() -> ControllerInput {
        ControllerInput {
            connected: true,
            ..Default::default()
        }
    }

    #[test]
    fn embedded_blobs_parse_with_expected_layout() {
        for (side, names) in [
            (HandSide::Left, LEFT_COMPONENTS),
            (HandSide::Right, RIGHT_COMPONENTS),
        ] {
            let m = model(side);
            let got: Vec<&str> = m.components.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(got, names);
            assert_eq!((m.tex_width, m.tex_height), (512, 512));
            assert_eq!(m.texels.len(), 512 * 512 * 4);
            assert!(m.texels.iter().skip(3).step_by(4).all(|&a| a == 255));
            let vcount: usize = m.components.iter().map(|c| c.vertices.len()).sum();
            let icount: usize = m.components.iter().map(|c| c.indices.len()).sum();
            assert_eq!(m.combined_vertices.len(), vcount);
            assert_eq!(m.combined_indices.len(), icount);
            assert_eq!(icount / 3, 4470, "{side:?} triangle count");
            assert!(m.component("body").unwrap().is_static());
            assert!(m.components.iter().skip(1).all(|c| !c.is_static()));
        }
    }

    #[test]
    fn rejects_truncated_or_corrupt_blobs() {
        assert!(parse(&LEFT_BLOB[..LEFT_BLOB.len() - 1]).is_err());
        assert!(parse(&LEFT_BLOB[..16]).is_err());
        assert!(parse(&[]).is_err());
        let mut bad_magic = LEFT_BLOB.to_vec();
        bad_magic[0] = b'X';
        assert!(parse(&bad_magic).is_err());
        let mut trailing = LEFT_BLOB.to_vec();
        trailing.push(0);
        assert!(parse(&trailing).is_err());
        // Huge index_count must fail cleanly without attempting a gigabyte allocation.
        let mut huge_idx = LEFT_BLOB[..64].to_vec();
        huge_idx[16 + 32 + 4..16 + 32 + 8].copy_from_slice(&0xFFFF_FFFD_u32.to_le_bytes());
        assert!(parse(&huge_idx).is_err());
        // Reflection matrix (det = -1) is orthogonal but not a proper rigid transform.
        let reflection = [-1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        assert!(rigid_from_wire(reflection).is_err());
    }

    #[test]
    fn response_delta_clamps_out_of_range_and_non_finite() {
        let trig = &model(HandSide::Left).component("trigger").unwrap().responses[0];
        assert_eq!(trig.delta(f32::NAN).m, trig.delta(0.0).m);
        assert_eq!(trig.delta(-2.0).m, trig.delta(0.0).m);
        assert_eq!(trig.delta(5.0).m, trig.delta(1.0).m);
    }

    #[test]
    fn meshes_are_well_formed() {
        for side in SIDES {
            let m = model(side);
            let meshes = m
                .components
                .iter()
                .map(|c| (c.name.as_str(), &c.vertices[..], &c.indices[..]))
                .chain([(
                    "combined",
                    &m.combined_vertices[..],
                    &m.combined_indices[..],
                )]);
            for (name, verts, idx) in meshes {
                assert!(!idx.is_empty() && idx.len() % 3 == 0, "{side:?} {name}");
                assert!(
                    idx.iter().all(|&i| usize::from(i) < verts.len()),
                    "{side:?} {name}: index out of range"
                );
                for v in verts {
                    let n = v.vNormal.v;
                    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                    assert!((len - 1.0).abs() < 1e-3, "{side:?} {name}: normal {n:?}");
                    assert!(v.vPosition.v.iter().all(|p| p.is_finite()));
                    let uv = v.rfTextureCoord;
                    assert!(uv.iter().all(|t| (-1e-3..=1.0 + 1e-3).contains(t)));
                }
            }
        }
    }

    #[test]
    fn hands_are_mirrored_in_x_and_sized_like_a_touch_plus() {
        let (llo, lhi) = bounds(&model(HandSide::Left).combined_vertices);
        let (rlo, rhi) = bounds(&model(HandSide::Right).combined_vertices);
        // Mirror: left x range == -(right x range); y and z equal (±1 mm).
        assert!((llo[0] + rhi[0]).abs() < 1e-3, "{llo:?} {rhi:?}");
        assert!((lhi[0] + rlo[0]).abs() < 1e-3, "{lhi:?} {rlo:?}");
        for i in 1..3 {
            assert!((llo[i] - rlo[i]).abs() < 1e-3);
            assert!((lhi[i] - rhi[i]).abs() < 1e-3);
        }
        // Baked size in raw (±1 mm): catches a wrong scale or a broken re-bake.
        let size = [0, 1, 2].map(|i| lhi[i] - llo[i]);
        let expected = [0.0675, 0.0591, 0.1242];
        assert!(
            (0..3).all(|i| (size[i] - expected[i]).abs() < 1e-3),
            "{size:?}"
        );
    }

    #[test]
    fn openxr_grip_origin_lies_inside_the_handle() {
        for side in SIDES {
            let grip = crate::touch_geometry::hand(side).openxr_grip.origin;
            let (lo, hi) = bounds(&model(side).component("body").unwrap().vertices);
            for i in 0..3 {
                assert!(
                    lo[i] + 0.01 < grip[i] && grip[i] < hi[i] - 0.01,
                    "{side:?}: grip {grip:?} not inside body {lo:?}..{hi:?}"
                );
            }
        }
    }

    #[test]
    fn components_rest_at_identity() {
        let rest = input();
        let disconnected = ControllerInput {
            trigger: 1.0,
            squeeze: 1.0,
            thumbstick: [1.0, 1.0],
            pressed: u64::MAX,
            ..Default::default()
        };
        let nan = ControllerInput {
            connected: true,
            trigger: f32::NAN,
            squeeze: f32::INFINITY,
            thumbstick: [f32::NAN, f32::NAN],
            ..Default::default()
        };
        for side in SIDES {
            for c in &model(side).components {
                for i in [&rest, &disconnected, &nan] {
                    assert_identity(&c.transform(i), &format!("{side:?} {}", c.name));
                }
            }
        }
    }

    #[test]
    fn trigger_and_grip_rotate_buttons_press_in() {
        for side in SIDES {
            let m = model(side);
            let full = ControllerInput {
                trigger: 1.0,
                squeeze: 1.0,
                pressed: u64::MAX,
                ..input()
            };
            let trigger = m.component("trigger").unwrap().transform(&full);
            let a = rotation_angle_deg(&trigger);
            assert!((a - 18.1).abs() < 0.5, "{side:?} trigger {a}°");
            // Rotation axis ≈ -X: the (z,y) entry is negative for a rotation about -X.
            assert!(
                trigger.m[2][1] < 0.0 && trigger.m[1][2] > 0.0,
                "{trigger:?}"
            );
            let grip = rotation_angle_deg(&m.component("button_grip").unwrap().transform(&full));
            assert!((grip - 8.0).abs() < 0.5, "{side:?} grip {grip}°");
            let buttons: &[&str] = match side {
                HandSide::Left => &["button_x", "button_y"],
                HandSide::Right => &["button_a", "button_b"],
            };
            for b in buttons {
                let t = m.component(b).unwrap().transform(&full);
                assert!(rotation_angle_deg(&t) < 0.1);
                let travel = (t.m[0][3].powi(2) + t.m[1][3].powi(2) + t.m[2][3].powi(2)).sqrt();
                assert!((0.0005..0.003).contains(&travel), "{side:?} {b} {travel} m");
            }
        }
    }

    #[test]
    fn thumbstick_tilts_toward_the_input() {
        for side in SIDES {
            let stick = model(side).component("thumbstick").unwrap();
            // Topmost point of the cap at rest.
            let top = stick
                .vertices
                .iter()
                .map(|v| v.vPosition.v)
                .max_by(|a, b| a[1].total_cmp(&b[1]))
                .unwrap();
            let moved = |x: f32, y: f32| {
                let t = stick.transform(&ControllerInput {
                    thumbstick: [x, y],
                    ..input()
                });
                let p = apply(&t, top);
                [p[0] - top[0], p[1] - top[1], p[2] - top[2]]
            };
            let right = moved(1.0, 0.0);
            assert!(right[0] > 0.002, "{side:?} +x moved {right:?}");
            let forward = moved(0.0, 1.0);
            assert!(forward[2] < -0.002, "{side:?} +y moved {forward:?}");
            let a = rotation_angle_deg(&stick.transform(&ControllerInput {
                thumbstick: [1.0, 0.0],
                ..input()
            }));
            assert!((a - 20.0).abs() < 1.0, "{side:?} stick tilt {a}°");
        }
    }

    #[test]
    fn resolves_model_names() {
        let full = resolve_controller_model("oculus_quest2_controller_left").unwrap();
        assert_eq!(full.side, HandSide::Left);
        assert!(full.component.is_none());
        let alias = resolve_controller_model("oculus_quest_plus_controller_right_trigger").unwrap();
        assert_eq!(alias.side, HandSide::Right);
        assert_eq!(alias.component.unwrap().name, "trigger");
        assert!(resolve_controller_model("oculus_quest2_controller_left_button_a").is_none());
        assert!(resolve_controller_model("oculus_quest2_controller_up").is_none());
        assert!(resolve_controller_model("oculus_quest2_controller_left_").is_none());
        assert!(resolve_controller_model("generic_hmd").is_none());
        assert!(controller_component("oculus_quest2_controller_right", "button_b").is_some());
        assert!(controller_component("oculus_quest2_controller_right_body", "body").is_none());
        for side in SIDES {
            assert_eq!(side_for_texture_id(texture_id(side)), Some(side));
        }
        assert_eq!(side_for_texture_id(0), None);
    }
}

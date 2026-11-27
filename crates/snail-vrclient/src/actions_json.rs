//! Pure-Rust bounded Valve SteamVR `actions.json` + `oculus_touch` binding loader and evaluator.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use snail_local_ipc::{touch_plus_buttons, TouchPlusControllerState};

use crate::abi::{
    BoneIndex_t, TrackedDeviceIndex_t, VRSkeletalSummaryData_t, K_TRACKED_DEVICE_INDEX_HMD,
    K_TRACKED_DEVICE_INDEX_INVALID,
};

const MAX_MANIFEST_BYTES: usize = 512 * 1024;
const MAX_JSON_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionKind {
    Boolean,
    Vector1,
    Vector2,
    Vector3,
    Pose,
    Vibration,
    Skeleton,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TouchPlusSource {
    TriggerPull(HandSide),
    TriggerTouch(HandSide),
    /// Click activation with threshold in mille (`750` = 0.75).
    TriggerClick(HandSide, u16),
    GripPull(HandSide),
    GripTouch(HandSide),
    /// Click activation with threshold in mille (`750` = 0.75).
    GripClick(HandSide, u16),
    ThumbstickXY(HandSide),
    ThumbstickClick(HandSide),
    ThumbstickTouch(HandSide),
    ButtonClick(HandSide, u64),
    ButtonTouch(HandSide, u64),
    PoseRaw(HandSide),
    Haptic(HandSide),
    Skeleton(HandSide),
    HeadProximity,
}

const DEFAULT_CLICK_THRESHOLD_MILLE: u16 = 750;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionBindingMeta {
    pub device_path: String,
    pub input_path: String,
    pub mode_name: String,
    pub slot_name: String,
    pub input_source_type: String,
}

#[derive(Clone, Debug)]
pub struct ActionDef {
    pub handle: u64,
    pub set_handle: u64,
    pub name: String,
    pub kind: ActionKind,
    pub bindings: Vec<(u64, TouchPlusSource)>, // (origin_handle, source)
    pub binding_infos: Vec<ActionBindingMeta>,
    pub has_explicit_bindings: bool,
}

#[derive(Clone, Debug)]
pub struct ActionRuntimeState {
    pub prev_digital: [bool; 3], // [all, left, right]
    pub curr_digital: [bool; 3],
    pub prev_analog: [[f32; 3]; 3],
    pub curr_analog: [[f32; 3]; 3],
    pub active_origin: [u64; 3],
    pub active: bool,
}

impl Default for ActionRuntimeState {
    fn default() -> Self {
        Self {
            prev_digital: [false; 3],
            curr_digital: [false; 3],
            prev_analog: [[0.0; 3]; 3],
            curr_analog: [[0.0; 3]; 3],
            active_origin: [0; 3],
            active: false,
        }
    }
}

/// Self-contained action manifest registry evaluated during `UpdateActionState` and `Get*ActionData`.
pub struct InputActionRegistry {
    sets_by_name: HashMap<String, u64>,
    actions_by_name: HashMap<String, u64>,
    sources_by_path: HashMap<String, u64>,
    source_paths: Vec<String>,
    pub actions: Vec<ActionDef>,
    pub states: Vec<ActionRuntimeState>,
    manifest_loaded: bool,
}

impl Default for InputActionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl InputActionRegistry {
    pub fn new() -> Self {
        let mut reg = Self {
            sets_by_name: HashMap::new(),
            actions_by_name: HashMap::new(),
            sources_by_path: HashMap::new(),
            source_paths: Vec::new(),
            actions: Vec::new(),
            states: Vec::new(),
            manifest_loaded: false,
        };
        // Pre-seed well-known input source handles (index + 1 = handle).
        for path in [
            "/user/hand/left",
            "/user/hand/right",
            "/user/head",
            "/user/head/input/proximity",
            "/user/gamepad",
            "/user/hand/left/input/trigger",
            "/user/hand/right/input/trigger",
            "/user/hand/left/input/grip",
            "/user/hand/right/input/grip",
            "/user/hand/left/input/thumbstick",
            "/user/hand/right/input/thumbstick",
            "/user/hand/left/input/x",
            "/user/hand/left/input/y",
            "/user/hand/right/input/a",
            "/user/hand/right/input/b",
            "/user/hand/left/pose/raw",
            "/user/hand/right/pose/raw",
            "/user/hand/left/input/skeleton/left",
            "/user/hand/right/input/skeleton/right",
            "/user/hand/left/output/haptic",
            "/user/hand/right/output/haptic",
        ] {
            reg.intern_source(path);
        }
        reg
    }

    pub fn is_manifest_loaded(&self) -> bool {
        self.manifest_loaded
    }

    pub fn set_count(&self) -> usize {
        self.sets_by_name.len()
    }

    pub fn action_count(&self) -> usize {
        self.actions.len()
    }

    pub fn explicit_bound_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| a.has_explicit_bindings)
            .count()
    }

    pub fn intern_source(&mut self, path: &str) -> u64 {
        let key = normalize_path(path);
        if let Some(&h) = self.sources_by_path.get(&key) {
            return h;
        }
        let h = (self.source_paths.len() + 1) as u64;
        self.source_paths.push(key.clone());
        self.sources_by_path.insert(key, h);
        h
    }

    pub fn source_path(&self, handle: u64) -> Option<&str> {
        handle
            .checked_sub(1)
            .and_then(|idx| self.source_paths.get(idx as usize))
            .map(String::as_str)
    }

    pub fn side_for_device_handle(&self, handle: u64) -> Option<HandSide> {
        let path = self.source_path(handle)?;
        if path.starts_with("/user/hand/left") {
            Some(HandSide::Left)
        } else if path.starts_with("/user/hand/right") {
            Some(HandSide::Right)
        } else {
            None
        }
    }

    pub fn get_set_handle(&self, name: &str) -> Option<u64> {
        self.sets_by_name.get(&normalize_path(name)).copied()
    }

    pub fn get_action_handle(&self, name: &str) -> Option<u64> {
        self.actions_by_name.get(&normalize_path(name)).copied()
    }

    pub fn get_input_source_handle(&mut self, path: &str) -> u64 {
        self.intern_source(path)
    }

    pub fn load_manifest_file(&mut self, path: &Path) -> Result<(), String> {
        let meta = fs::metadata(path).map_err(|e| format!("stat action manifest: {e}"))?;
        if meta.len() as usize > MAX_MANIFEST_BYTES {
            return Err("action manifest exceeds 512 KiB limit".into());
        }
        let text = fs::read_to_string(path).map_err(|e| format!("read action manifest: {e}"))?;
        self.load_manifest_str(&text, path.parent())
    }

    pub fn load_manifest_str(
        &mut self,
        json_text: &str,
        base_dir: Option<&Path>,
    ) -> Result<(), String> {
        if json_text.len() > MAX_MANIFEST_BYTES {
            return Err("action manifest exceeds 512 KiB limit".into());
        }
        let root = parse_json(json_text)?;
        let obj = root
            .as_object()
            .ok_or("action manifest must be JSON object")?;

        self.sets_by_name.clear();
        self.actions_by_name.clear();
        self.actions.clear();
        self.states.clear();

        if let Some(sets) = obj.get("action_sets").and_then(JsonValue::as_array) {
            for (idx, item) in sets.iter().enumerate() {
                if let Some(name) = item
                    .as_object()
                    .and_then(|o| o.get("name"))
                    .and_then(JsonValue::as_str)
                {
                    let norm = normalize_path(name);
                    self.sets_by_name.insert(norm, (idx + 1) as u64);
                }
            }
        }

        if let Some(actions) = obj.get("actions").and_then(JsonValue::as_array) {
            for item in actions {
                let Some(aobj) = item.as_object() else {
                    continue;
                };
                let Some(name) = aobj.get("name").and_then(JsonValue::as_str) else {
                    continue;
                };
                let norm = normalize_path(name);
                let kind = match aobj
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("boolean")
                {
                    "boolean" => ActionKind::Boolean,
                    "vector1" => ActionKind::Vector1,
                    "vector2" => ActionKind::Vector2,
                    "vector3" => ActionKind::Vector3,
                    "pose" => ActionKind::Pose,
                    "vibration" => ActionKind::Vibration,
                    "skeleton" => ActionKind::Skeleton,
                    _ => ActionKind::Boolean,
                };
                let set_handle = self.infer_action_set(&norm);
                let handle = (self.actions.len() + 1) as u64;
                self.actions_by_name.insert(norm.clone(), handle);
                self.actions.push(ActionDef {
                    handle,
                    set_handle,
                    name: norm,
                    kind,
                    bindings: Vec::new(),
                    binding_infos: Vec::new(),
                    has_explicit_bindings: false,
                });
                self.states.push(ActionRuntimeState::default());
            }
        }

        // Load preferred default bindings (oculus_touch first).
        let mut loaded_binding = false;
        let mut loaded_hmd = false;
        if let Some(dir) = base_dir {
            if let Some(bindings) = obj.get("default_bindings").and_then(JsonValue::as_array) {
                let preferred = [
                    "oculus_touch",
                    "touch",
                    "knuckles",
                    "vive_controller",
                    "generic",
                ];
                'outer: for target in preferred {
                    for b in bindings {
                        let Some(bobj) = b.as_object() else { continue };
                        let ctype = bobj
                            .get("controller_type")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("");
                        let Some(url) = bobj.get("binding_url").and_then(JsonValue::as_str) else {
                            continue;
                        };
                        if ctype == target {
                            let url_rel = url.replace('\\', "/");
                            let trimmed = url_rel.trim_start_matches("./");
                            let bpath = resolve_rel_case_insensitive(dir, trimmed)
                                .unwrap_or_else(|| dir.join(trimmed));
                            if let Ok(btxt) = fs::read_to_string(&bpath) {
                                if btxt.len() <= MAX_MANIFEST_BYTES
                                    && self.apply_binding_json(&btxt).is_ok()
                                {
                                    loaded_binding = true;
                                    break 'outer;
                                }
                            }
                        }
                    }
                }

                // Also load HMD-specific default bindings (e.g. `generic_hmd` carrying
                // `/user/head/proximity` -> `/actions/Global/in/HeadsetOnHead` in VRChat).
                for target in ["generic_hmd", "oculus_hmd", "hmd"] {
                    for b in bindings {
                        let Some(bobj) = b.as_object() else { continue };
                        let ctype = bobj
                            .get("controller_type")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("");
                        let Some(url) = bobj.get("binding_url").and_then(JsonValue::as_str) else {
                            continue;
                        };
                        if ctype == target {
                            let url_rel = url.replace('\\', "/");
                            let trimmed = url_rel.trim_start_matches("./");
                            let bpath = resolve_rel_case_insensitive(dir, trimmed)
                                .unwrap_or_else(|| dir.join(trimmed));
                            if let Ok(btxt) = fs::read_to_string(&bpath) {
                                if btxt.len() <= MAX_MANIFEST_BYTES
                                    && self.apply_binding_json(&btxt).is_ok()
                                {
                                    loaded_hmd = true;
                                    break;
                                }
                            }
                        }
                    }
                    if loaded_hmd {
                        break;
                    }
                }
            }
        }

        // Only synthesize Touch Plus heuristic bindings when no explicit controller
        // binding JSON was loaded. Games like VRChat intentionally leave controller-
        // specific actions unbound in `bindings_oculus_touch.json` (e.g. Vive Wand
        // `Start_Move`/`Start_Rotate` gates or optional `Safe_Mode`/`Drop`), and
        // binding those to triggers breaks locomotion and fires unrelated actions.
        if !loaded_binding {
            self.apply_heuristic_fallbacks();
        } else if !loaded_hmd {
            self.apply_head_proximity_fallback();
        }
        self.manifest_loaded = true;
        Ok(())
    }

    fn infer_action_set(&self, action_name: &str) -> u64 {
        for (set_name, &set_h) in &self.sets_by_name {
            if action_name.starts_with(set_name) {
                return set_h;
            }
        }
        // Fallback: `/actions/<set>/in/...`
        let parts: Vec<&str> = action_name.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            let candidate = format!("/{}/{}", parts[0], parts[1]);
            if let Some(&h) = self.sets_by_name.get(&candidate) {
                return h;
            }
        }
        1
    }

    pub fn apply_binding_json(&mut self, json_text: &str) -> Result<(), String> {
        let root = parse_json(json_text)?;
        let Some(bindings_obj) = root
            .as_object()
            .and_then(|o| o.get("bindings"))
            .and_then(JsonValue::as_object)
        else {
            return Ok(());
        };
        for set_val in bindings_obj.values() {
            let Some(set_obj) = set_val.as_object() else {
                continue;
            };
            if let Some(sources) = set_obj.get("sources").and_then(JsonValue::as_array) {
                for src in sources {
                    let Some(sobj) = src.as_object() else {
                        continue;
                    };
                    let Some(path) = sobj.get("path").and_then(JsonValue::as_str) else {
                        continue;
                    };
                    let origin = self.intern_source(path);
                    let click_threshold_mille = sobj
                        .get("parameters")
                        .and_then(JsonValue::as_object)
                        .and_then(|p| p.get("click_activate_threshold"))
                        .and_then(JsonValue::as_str)
                        .and_then(|s| s.parse::<f32>().ok())
                        .filter(|v| v.is_finite() && (0.05..=0.99).contains(v))
                        .map_or(DEFAULT_CLICK_THRESHOLD_MILLE, |v| {
                            (v * 1000.0).round() as u16
                        });
                    let mode_name = sobj
                        .get("mode")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("button");
                    let Some(inputs) = sobj.get("inputs").and_then(JsonValue::as_object) else {
                        continue;
                    };
                    for (slot_name, slot_val) in inputs {
                        let Some(out_action) = slot_val
                            .as_object()
                            .and_then(|o| o.get("output"))
                            .and_then(JsonValue::as_str)
                        else {
                            continue;
                        };
                        if let Some(mapped) =
                            map_touch_source_path(path, slot_name, click_threshold_mille)
                        {
                            let meta = build_binding_meta(path, mode_name, slot_name);
                            self.attach_binding(out_action, origin, mapped, Some(meta));
                        }
                    }
                }
            }
            for arr_key in ["poses", "haptics", "skeleton"] {
                if let Some(arr) = set_obj.get(arr_key).and_then(JsonValue::as_array) {
                    for entry in arr {
                        let Some(eobj) = entry.as_object() else {
                            continue;
                        };
                        let Some(path) = eobj.get("path").and_then(JsonValue::as_str) else {
                            continue;
                        };
                        let Some(out_action) = eobj.get("output").and_then(JsonValue::as_str)
                        else {
                            continue;
                        };
                        let origin = self.intern_source(path);
                        let slot = match arr_key {
                            "haptics" => "haptic",
                            "skeleton" => "skeleton",
                            _ => "pose",
                        };
                        if let Some(mapped) =
                            map_touch_source_path(path, slot, DEFAULT_CLICK_THRESHOLD_MILLE)
                        {
                            let meta = build_binding_meta(path, slot, slot);
                            self.attach_binding(out_action, origin, mapped, Some(meta));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn attach_binding(
        &mut self,
        action_name: &str,
        origin: u64,
        source: TouchPlusSource,
        meta: Option<ActionBindingMeta>,
    ) {
        if let Some(&h) = self.actions_by_name.get(&normalize_path(action_name)) {
            if let Some(def) = self.actions.get_mut((h - 1) as usize) {
                if !def.has_explicit_bindings {
                    def.bindings.clear();
                    def.binding_infos.clear();
                    def.has_explicit_bindings = true;
                }
                def.bindings.push((origin, source));
                if let Some(m) = meta {
                    if !def.binding_infos.contains(&m) {
                        def.binding_infos.push(m);
                    }
                }
            }
        }
    }

    fn apply_head_proximity_fallback(&mut self) {
        let head_prox = self.intern_source("/user/head/input/proximity");
        for action in &mut self.actions {
            if !action.bindings.is_empty() || action.kind != ActionKind::Boolean {
                continue;
            }
            let lower = action.name.to_ascii_lowercase();
            if lower.contains("headsetonhead")
                || lower.contains("proximity")
                || lower.contains("head_presence")
                || lower.contains("hmd_presence")
            {
                action
                    .bindings
                    .push((head_prox, TouchPlusSource::HeadProximity));
            }
        }
    }

    fn apply_heuristic_fallbacks(&mut self) {
        let left_trig = self.intern_source("/user/hand/left/input/trigger");
        let right_trig = self.intern_source("/user/hand/right/input/trigger");
        let left_grip = self.intern_source("/user/hand/left/input/grip");
        let right_grip = self.intern_source("/user/hand/right/input/grip");
        let left_stick = self.intern_source("/user/hand/left/input/thumbstick");
        let right_stick = self.intern_source("/user/hand/right/input/thumbstick");
        let left_pose = self.intern_source("/user/hand/left/pose/raw");
        let right_pose = self.intern_source("/user/hand/right/pose/raw");
        let left_skel = self.intern_source("/user/hand/left/input/skeleton/left");
        let right_skel = self.intern_source("/user/hand/right/input/skeleton/right");
        let left_hap = self.intern_source("/user/hand/left/output/haptic");
        let right_hap = self.intern_source("/user/hand/right/output/haptic");
        let head_prox = self.intern_source("/user/head/input/proximity");

        for action in &mut self.actions {
            if !action.bindings.is_empty() {
                continue;
            }
            let lower = action.name.to_ascii_lowercase();
            match action.kind {
                ActionKind::Pose => {
                    if lower.contains("right") {
                        action
                            .bindings
                            .push((right_pose, TouchPlusSource::PoseRaw(HandSide::Right)));
                    } else if lower.contains("left") {
                        action
                            .bindings
                            .push((left_pose, TouchPlusSource::PoseRaw(HandSide::Left)));
                    } else {
                        action
                            .bindings
                            .push((left_pose, TouchPlusSource::PoseRaw(HandSide::Left)));
                        action
                            .bindings
                            .push((right_pose, TouchPlusSource::PoseRaw(HandSide::Right)));
                    }
                }
                ActionKind::Skeleton => {
                    if lower.contains("right") {
                        action
                            .bindings
                            .push((right_skel, TouchPlusSource::Skeleton(HandSide::Right)));
                    } else if lower.contains("left") {
                        action
                            .bindings
                            .push((left_skel, TouchPlusSource::Skeleton(HandSide::Left)));
                    } else {
                        action
                            .bindings
                            .push((left_skel, TouchPlusSource::Skeleton(HandSide::Left)));
                        action
                            .bindings
                            .push((right_skel, TouchPlusSource::Skeleton(HandSide::Right)));
                    }
                }
                ActionKind::Vibration => {
                    action
                        .bindings
                        .push((left_hap, TouchPlusSource::Haptic(HandSide::Left)));
                    action
                        .bindings
                        .push((right_hap, TouchPlusSource::Haptic(HandSide::Right)));
                }
                ActionKind::Vector2 => {
                    action
                        .bindings
                        .push((left_stick, TouchPlusSource::ThumbstickXY(HandSide::Left)));
                    action
                        .bindings
                        .push((right_stick, TouchPlusSource::ThumbstickXY(HandSide::Right)));
                }
                ActionKind::Vector1 => {
                    if lower.contains("grip") || lower.contains("squeeze") {
                        action
                            .bindings
                            .push((left_grip, TouchPlusSource::GripPull(HandSide::Left)));
                        action
                            .bindings
                            .push((right_grip, TouchPlusSource::GripPull(HandSide::Right)));
                    } else {
                        action
                            .bindings
                            .push((left_trig, TouchPlusSource::TriggerPull(HandSide::Left)));
                        action
                            .bindings
                            .push((right_trig, TouchPlusSource::TriggerPull(HandSide::Right)));
                    }
                }
                ActionKind::Boolean => {
                    if lower.contains("headsetonhead")
                        || lower.contains("proximity")
                        || lower.contains("head_presence")
                        || lower.contains("hmd_presence")
                    {
                        action
                            .bindings
                            .push((head_prox, TouchPlusSource::HeadProximity));
                    } else if lower.contains("grip") || lower.contains("grab") {
                        action.bindings.push((
                            left_grip,
                            TouchPlusSource::GripClick(
                                HandSide::Left,
                                DEFAULT_CLICK_THRESHOLD_MILLE,
                            ),
                        ));
                        action.bindings.push((
                            right_grip,
                            TouchPlusSource::GripClick(
                                HandSide::Right,
                                DEFAULT_CLICK_THRESHOLD_MILLE,
                            ),
                        ));
                    } else if lower.contains("menu") {
                        action.bindings.push((
                            left_pose,
                            TouchPlusSource::ButtonClick(HandSide::Left, touch_plus_buttons::MENU),
                        ));
                    } else {
                        action.bindings.push((
                            left_trig,
                            TouchPlusSource::TriggerClick(
                                HandSide::Left,
                                DEFAULT_CLICK_THRESHOLD_MILLE,
                            ),
                        ));
                        action.bindings.push((
                            right_trig,
                            TouchPlusSource::TriggerClick(
                                HandSide::Right,
                                DEFAULT_CLICK_THRESHOLD_MILLE,
                            ),
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    pub fn update_states(
        &mut self,
        active_set_handles: &[u64],
        left: &TouchPlusControllerState,
        right: &TouchPlusControllerState,
    ) {
        self.update_states_with_hmd(active_set_handles, left, right, true);
    }

    pub fn update_states_with_hmd(
        &mut self,
        active_set_handles: &[u64],
        left: &TouchPlusControllerState,
        right: &TouchPlusControllerState,
        hmd_present: bool,
    ) {
        let unrestricted: Vec<(u64, Option<HandSide>)> =
            active_set_handles.iter().map(|&h| (h, None)).collect();
        self.update_states_with_restricted_sets(&unrestricted, left, right, hmd_present);
    }

    pub fn update_states_with_restricted_sets(
        &mut self,
        active_sets: &[(u64, Option<HandSide>)],
        left: &TouchPlusControllerState,
        right: &TouchPlusControllerState,
        hmd_present: bool,
    ) {
        for (idx, def) in self.actions.iter().enumerate() {
            let st = &mut self.states[idx];
            let bucket_active = if active_sets.is_empty() {
                [true, true, true]
            } else {
                let mut left_ok = false;
                let mut right_ok = false;
                let mut any_unrestricted = false;
                for &(set_h, restrict) in active_sets {
                    if set_h == def.set_handle {
                        match restrict {
                            None => {
                                any_unrestricted = true;
                                left_ok = true;
                                right_ok = true;
                            }
                            Some(HandSide::Left) => left_ok = true,
                            Some(HandSide::Right) => right_ok = true,
                        }
                    }
                }
                [any_unrestricted || left_ok || right_ok, left_ok, right_ok]
            };
            st.active = bucket_active[0] && !def.bindings.is_empty();
            st.prev_digital = st.curr_digital;
            st.prev_analog = st.curr_analog;
            if !st.active {
                st.curr_digital = [false; 3];
                st.curr_analog = [[0.0; 3]; 3];
                st.active_origin = [0; 3];
                continue;
            }
            for bucket in 0..3 {
                if !bucket_active[bucket] {
                    st.curr_digital[bucket] = false;
                    st.curr_analog[bucket] = [0.0; 3];
                    st.active_origin[bucket] = 0;
                    continue;
                }
                let filter_side = match bucket {
                    1 => Some(HandSide::Left),
                    2 => Some(HandSide::Right),
                    _ => None,
                };
                let (mut dig, mut ana, mut orig) = (false, [0.0_f32; 3], 0_u64);
                for &(origin, src) in &def.bindings {
                    if matches!(src, TouchPlusSource::HeadProximity) {
                        if filter_side.is_some() {
                            continue;
                        }
                        if orig == 0 {
                            orig = origin;
                        }
                        if hmd_present {
                            dig = true;
                            orig = origin;
                        }
                        continue;
                    }
                    let ctrl = match src_side(src) {
                        Some(HandSide::Left)
                            if filter_side != Some(HandSide::Right) && bucket_active[1] =>
                        {
                            left
                        }
                        Some(HandSide::Right)
                            if filter_side != Some(HandSide::Left) && bucket_active[2] =>
                        {
                            right
                        }
                        _ => continue,
                    };
                    if !ctrl.connected {
                        continue;
                    }
                    if orig == 0 {
                        orig = origin;
                    }
                    match eval_source(src, ctrl) {
                        EvalResult::Digital(v) => {
                            if v {
                                dig = true;
                                orig = origin;
                            }
                        }
                        EvalResult::Analog(v) => {
                            if v[0].abs() + v[1].abs() + v[2].abs()
                                >= ana[0].abs() + ana[1].abs() + ana[2].abs()
                            {
                                ana = v;
                                orig = origin;
                            }
                        }
                        EvalResult::Pose => {}
                    }
                }
                st.curr_digital[bucket] = dig;
                st.curr_analog[bucket] = ana;
                st.active_origin[bucket] = orig;
            }
        }
    }

    /// Returns OpenVR `GetActionBindingInfo` metadata entries for `action_handle`.
    pub fn action_binding_infos(&self, action_handle: u64) -> Option<Vec<ActionBindingMeta>> {
        let def = action_handle
            .checked_sub(1)
            .and_then(|i| self.actions.get(i as usize))?;
        if !def.binding_infos.is_empty() {
            return Some(def.binding_infos.clone());
        }
        // Synthesize metadata for heuristic/fallback bindings so GetActionBindingInfo is always consistent.
        let mut out = Vec::new();
        for &(origin, src) in &def.bindings {
            let Some(path) = self.source_path(origin) else {
                continue;
            };
            let (mode, slot) = match src {
                TouchPlusSource::TriggerPull(_) | TouchPlusSource::GripPull(_) => {
                    ("trigger", "pull")
                }
                TouchPlusSource::TriggerTouch(_) | TouchPlusSource::GripTouch(_) => {
                    ("trigger", "touch")
                }
                TouchPlusSource::TriggerClick(_, _) | TouchPlusSource::GripClick(_, _) => {
                    ("button", "click")
                }
                TouchPlusSource::ThumbstickXY(_) => ("joystick", "position"),
                TouchPlusSource::ThumbstickClick(_) => ("joystick", "click"),
                TouchPlusSource::ThumbstickTouch(_) => ("joystick", "touch"),
                TouchPlusSource::ButtonClick(_, _) | TouchPlusSource::HeadProximity => {
                    ("button", "click")
                }
                TouchPlusSource::ButtonTouch(_, _) => ("button", "touch"),
                TouchPlusSource::PoseRaw(_) => ("pose", "pose"),
                TouchPlusSource::Haptic(_) => ("haptic", "haptic"),
                TouchPlusSource::Skeleton(_) => ("skeleton", "skeleton"),
            };
            let meta = build_binding_meta(path, mode, slot);
            if !out.contains(&meta) {
                out.push(meta);
            }
        }
        Some(out)
    }

    pub fn action_name(&self, action_handle: u64) -> Option<&str> {
        action_handle
            .checked_sub(1)
            .and_then(|i| self.actions.get(i as usize))
            .map(|d| d.name.as_str())
    }

    pub fn haptic_targets(&self, action_handle: u64, restrict_origin: u64) -> Vec<HandSide> {
        let Some(def) = action_handle
            .checked_sub(1)
            .and_then(|i| self.actions.get(i as usize))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let restrict_side = self.side_for_device_handle(restrict_origin);
        for &(_, src) in &def.bindings {
            if let TouchPlusSource::Haptic(side) = src {
                if (restrict_side.is_none() || restrict_side == Some(side)) && !out.contains(&side)
                {
                    out.push(side);
                }
            }
        }
        if out.is_empty() && def.kind == ActionKind::Vibration {
            match restrict_side {
                Some(s) => out.push(s),
                None => {
                    out.push(HandSide::Left);
                    out.push(HandSide::Right);
                }
            }
        }
        out
    }

    /// Returns deduplicated non-zero input source handles bound to `action_handle`.
    pub fn action_origins(&self, action_handle: u64) -> Option<Vec<u64>> {
        let def = action_handle
            .checked_sub(1)
            .and_then(|i| self.actions.get(i as usize))?;
        let mut origins = Vec::new();
        for &(origin, _) in &def.bindings {
            if origin != 0 && !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        Some(origins)
    }

    /// Resolves skeletal hand side, active origin handle, and active state for `action_handle`.
    pub fn skeletal_binding_info(&self, action_handle: u64) -> Result<(HandSide, u64, bool), i32> {
        let idx = action_handle
            .checked_sub(1)
            .ok_or(crate::abi::VRInputError_InvalidHandle)? as usize;
        let def = self
            .actions
            .get(idx)
            .ok_or(crate::abi::VRInputError_InvalidHandle)?;
        if def.kind != ActionKind::Skeleton {
            return Err(crate::abi::VRInputError_WrongType);
        }
        let st = &self.states[idx];
        for &(origin, src) in &def.bindings {
            if let TouchPlusSource::Skeleton(side) | TouchPlusSource::PoseRaw(side) = src {
                return Ok((side, origin, st.active));
            }
        }
        let lower = def.name.to_ascii_lowercase();
        let side = if lower.contains("right") {
            HandSide::Right
        } else {
            HandSide::Left
        };
        let fallback_path = match side {
            HandSide::Left => "/user/hand/left/input/skeleton/left",
            HandSide::Right => "/user/hand/right/input/skeleton/right",
        };
        let origin = self
            .sources_by_path
            .get(fallback_path)
            .copied()
            .unwrap_or(0);
        Ok((side, origin, st.active))
    }

    /// Maps a bound/queried origin handle to its root device path handle, OpenVR index, and component name.
    pub fn tracked_device_info_for_origin(
        &self,
        origin: u64,
    ) -> Option<(u64, TrackedDeviceIndex_t, &'static str)> {
        let path = self.source_path(origin)?;
        if path.starts_with("/user/hand/left") {
            let root = self
                .sources_by_path
                .get("/user/hand/left")
                .copied()
                .unwrap_or(origin);
            Some((root, 1, component_name_for_path(path)))
        } else if path.starts_with("/user/hand/right") {
            let root = self
                .sources_by_path
                .get("/user/hand/right")
                .copied()
                .unwrap_or(origin);
            Some((root, 2, component_name_for_path(path)))
        } else if path.starts_with("/user/head") {
            let root = self
                .sources_by_path
                .get("/user/head")
                .copied()
                .unwrap_or(origin);
            Some((
                root,
                K_TRACKED_DEVICE_INDEX_HMD,
                component_name_for_path(path),
            ))
        } else {
            Some((origin, K_TRACKED_DEVICE_INDEX_INVALID, "body"))
        }
    }
}

fn build_binding_meta(full_path: &str, mode_name: &str, slot_name: &str) -> ActionBindingMeta {
    let norm = normalize_path(full_path);
    let (device_path, input_path) = if let Some(rest) = norm.strip_prefix("/user/hand/left") {
        ("/user/hand/left", rest)
    } else if let Some(rest) = norm.strip_prefix("/user/hand/right") {
        ("/user/hand/right", rest)
    } else if let Some(rest) = norm.strip_prefix("/user/head") {
        ("/user/head", rest)
    } else if let Some(rest) = norm.strip_prefix("/user/gamepad") {
        ("/user/gamepad", rest)
    } else {
        (norm.as_str(), "")
    };
    let mode_lower = mode_name.trim().to_ascii_lowercase();
    let slot_lower = slot_name.trim().to_ascii_lowercase();
    let source_type = if input_path.contains("/input/skeleton") || slot_lower == "skeleton" {
        "skeleton"
    } else if input_path.contains("/pose/") || slot_lower == "pose" {
        "pose"
    } else if input_path.contains("/output/haptic") || slot_lower == "haptic" {
        "haptic"
    } else if input_path.contains("/input/trigger")
        || input_path.contains("/input/grip")
        || input_path.contains("/input/squeeze")
    {
        "trigger"
    } else if input_path.contains("/input/joystick") || input_path.contains("/input/thumbstick") {
        "joystick"
    } else {
        "button"
    };
    ActionBindingMeta {
        device_path: device_path.to_owned(),
        input_path: input_path.to_owned(),
        mode_name: mode_lower,
        slot_name: slot_lower,
        input_source_type: source_type.to_owned(),
    }
}

fn component_name_for_path(path: &str) -> &'static str {
    if path.contains("/input/trigger") {
        "trigger"
    } else if path.contains("/input/grip") || path.contains("/input/squeeze") {
        "button_grip"
    } else if path.contains("/input/thumbstick") || path.contains("/input/joystick") {
        "thumbstick"
    } else if path.ends_with("/input/a") {
        "button_a"
    } else if path.ends_with("/input/b") {
        "button_b"
    } else if path.ends_with("/input/x") {
        "button_x"
    } else if path.ends_with("/input/y") {
        "button_y"
    } else if path.ends_with("/input/menu") || path.ends_with("/input/application_menu") {
        "button_enter"
    } else if path.ends_with("/input/system") {
        "system"
    } else if path.contains("proximity") {
        "proximity"
    } else {
        "body"
    }
}

enum EvalResult {
    Digital(bool),
    Analog([f32; 3]),
    Pose,
}

fn src_side(src: TouchPlusSource) -> Option<HandSide> {
    match src {
        TouchPlusSource::TriggerPull(s)
        | TouchPlusSource::TriggerTouch(s)
        | TouchPlusSource::TriggerClick(s, _)
        | TouchPlusSource::GripPull(s)
        | TouchPlusSource::GripTouch(s)
        | TouchPlusSource::GripClick(s, _)
        | TouchPlusSource::ThumbstickXY(s)
        | TouchPlusSource::ThumbstickClick(s)
        | TouchPlusSource::ThumbstickTouch(s)
        | TouchPlusSource::ButtonClick(s, _)
        | TouchPlusSource::ButtonTouch(s, _)
        | TouchPlusSource::PoseRaw(s)
        | TouchPlusSource::Haptic(s)
        | TouchPlusSource::Skeleton(s) => Some(s),
        TouchPlusSource::HeadProximity => None,
    }
}

fn eval_source(src: TouchPlusSource, ctrl: &TouchPlusControllerState) -> EvalResult {
    match src {
        TouchPlusSource::TriggerPull(_) => EvalResult::Analog([ctrl.trigger, 0.0, 0.0]),
        TouchPlusSource::TriggerTouch(_) => EvalResult::Digital(
            (ctrl.buttons_touched & touch_plus_buttons::TRIGGER_CLICK) != 0 || ctrl.trigger >= 0.05,
        ),
        TouchPlusSource::TriggerClick(_, thr_mille) => {
            let thr = f32::from(thr_mille) * 0.001;
            EvalResult::Digital(
                ctrl.trigger >= thr
                    || (ctrl.buttons_pressed & touch_plus_buttons::TRIGGER_CLICK) != 0,
            )
        }
        TouchPlusSource::GripPull(_) => EvalResult::Analog([ctrl.grip, 0.0, 0.0]),
        TouchPlusSource::GripTouch(_) => EvalResult::Digital(
            (ctrl.buttons_touched & touch_plus_buttons::GRIP_CLICK) != 0 || ctrl.grip >= 0.05,
        ),
        TouchPlusSource::GripClick(_, thr_mille) => {
            let thr = f32::from(thr_mille) * 0.001;
            EvalResult::Digital(
                ctrl.grip >= thr || (ctrl.buttons_pressed & touch_plus_buttons::GRIP_CLICK) != 0,
            )
        }
        TouchPlusSource::ThumbstickXY(_) => {
            EvalResult::Analog([ctrl.thumbstick[0], ctrl.thumbstick[1], 0.0])
        }
        TouchPlusSource::ThumbstickClick(_) => {
            EvalResult::Digital((ctrl.buttons_pressed & touch_plus_buttons::THUMBSTICK_CLICK) != 0)
        }
        TouchPlusSource::ThumbstickTouch(_) => EvalResult::Digital(
            (ctrl.buttons_touched
                & (touch_plus_buttons::THUMBSTICK_CLICK | touch_plus_buttons::THUMBREST))
                != 0,
        ),
        TouchPlusSource::ButtonClick(_, mask) => {
            EvalResult::Digital((ctrl.buttons_pressed & mask) != 0)
        }
        TouchPlusSource::ButtonTouch(_, mask) => {
            EvalResult::Digital((ctrl.buttons_touched & mask) != 0)
        }
        TouchPlusSource::PoseRaw(_)
        | TouchPlusSource::Haptic(_)
        | TouchPlusSource::Skeleton(_)
        | TouchPlusSource::HeadProximity => EvalResult::Pose,
    }
}

fn map_touch_source_path(
    path: &str,
    slot: &str,
    click_threshold_mille: u16,
) -> Option<TouchPlusSource> {
    let lower = path.to_ascii_lowercase();
    if lower.contains("/user/head") && lower.contains("proximity") {
        return Some(TouchPlusSource::HeadProximity);
    }
    let side = if lower.contains("/user/hand/left") {
        HandSide::Left
    } else if lower.contains("/user/hand/right") {
        HandSide::Right
    } else {
        return None;
    };
    let slot = slot.to_ascii_lowercase();
    if lower.contains("/input/skeleton") || slot == "skeleton" {
        return Some(TouchPlusSource::Skeleton(side));
    }
    if lower.contains("/input/trigger") {
        return Some(match slot.as_str() {
            "click" => TouchPlusSource::TriggerClick(side, click_threshold_mille),
            "touch" => TouchPlusSource::TriggerTouch(side),
            _ => TouchPlusSource::TriggerPull(side),
        });
    }
    if lower.contains("/input/grip") || lower.contains("/input/squeeze") {
        return Some(match slot.as_str() {
            "click" => TouchPlusSource::GripClick(side, click_threshold_mille),
            "touch" => TouchPlusSource::GripTouch(side),
            _ => TouchPlusSource::GripPull(side),
        });
    }
    if lower.contains("/input/thumbstick") || lower.contains("/input/joystick") {
        return Some(match slot.as_str() {
            "click" => TouchPlusSource::ThumbstickClick(side),
            "touch" => TouchPlusSource::ThumbstickTouch(side),
            _ => TouchPlusSource::ThumbstickXY(side),
        });
    }
    for (needle, mask) in [
        ("/input/a", touch_plus_buttons::A),
        ("/input/b", touch_plus_buttons::B),
        ("/input/x", touch_plus_buttons::X),
        ("/input/y", touch_plus_buttons::Y),
        ("/input/menu", touch_plus_buttons::MENU),
        ("/input/application_menu", touch_plus_buttons::MENU),
        ("/input/system", touch_plus_buttons::SYSTEM),
        ("/input/thumbrest", touch_plus_buttons::THUMBREST),
    ] {
        if lower.ends_with(needle) {
            return Some(if slot == "touch" {
                TouchPlusSource::ButtonTouch(side, mask)
            } else {
                TouchPlusSource::ButtonClick(side, mask)
            });
        }
    }
    if lower.contains("/pose/") || slot == "pose" {
        return Some(TouchPlusSource::PoseRaw(side));
    }
    if lower.contains("/output/haptic") || slot == "haptic" {
        return Some(TouchPlusSource::Haptic(side));
    }
    None
}

/// Standard OpenVR hand skeleton bone count (`eBone_Count = 31`).
pub const SKELETON_BONE_COUNT: usize = 31;

/// OpenVR parent index table (`-1` for `Root`, `< i` for every child bone).
pub const SKELETON_BONE_PARENTS: [BoneIndex_t; SKELETON_BONE_COUNT] = [
    -1, // 0: Root
    0,  // 1: Wrist
    1, 2, 3, 4, // 2..5: Thumb 0..3
    1, 6, 7, 8, 9, // 6..10: Index 0..4
    1, 11, 12, 13, 14, // 11..15: Middle 0..4
    1, 16, 17, 18, 19, // 16..20: Ring 0..4
    1, 21, 22, 23, 24, // 21..25: Pinky 0..4
    0, 0, 0, 0, 0, // 26..30: Aux_Thumb..Aux_PinkyFinger
];

pub fn skeleton_bone_name(bone_idx: BoneIndex_t, side: HandSide) -> Option<&'static str> {
    const NAMES_LEFT: [&str; SKELETON_BONE_COUNT] = [
        "Root",
        "wrist_l",
        "finger_thumb_0_l",
        "finger_thumb_1_l",
        "finger_thumb_2_l",
        "finger_thumb_l_end",
        "finger_index_meta_l",
        "finger_index_0_l",
        "finger_index_1_l",
        "finger_index_2_l",
        "finger_index_l_end",
        "finger_middle_meta_l",
        "finger_middle_0_l",
        "finger_middle_1_l",
        "finger_middle_2_l",
        "finger_middle_l_end",
        "finger_ring_meta_l",
        "finger_ring_0_l",
        "finger_ring_1_l",
        "finger_ring_2_l",
        "finger_ring_l_end",
        "finger_pinky_meta_l",
        "finger_pinky_0_l",
        "finger_pinky_1_l",
        "finger_pinky_2_l",
        "finger_pinky_l_end",
        "finger_thumb_aux_l",
        "finger_index_aux_l",
        "finger_middle_aux_l",
        "finger_ring_aux_l",
        "finger_pinky_aux_l",
    ];
    const NAMES_RIGHT: [&str; SKELETON_BONE_COUNT] = [
        "Root",
        "wrist_r",
        "finger_thumb_0_r",
        "finger_thumb_1_r",
        "finger_thumb_2_r",
        "finger_thumb_r_end",
        "finger_index_meta_r",
        "finger_index_0_r",
        "finger_index_1_r",
        "finger_index_2_r",
        "finger_index_r_end",
        "finger_middle_meta_r",
        "finger_middle_0_r",
        "finger_middle_1_r",
        "finger_middle_2_r",
        "finger_middle_r_end",
        "finger_ring_meta_r",
        "finger_ring_0_r",
        "finger_ring_1_r",
        "finger_ring_2_r",
        "finger_ring_r_end",
        "finger_pinky_meta_r",
        "finger_pinky_0_r",
        "finger_pinky_1_r",
        "finger_pinky_2_r",
        "finger_pinky_r_end",
        "finger_thumb_aux_r",
        "finger_index_aux_r",
        "finger_middle_aux_r",
        "finger_ring_aux_r",
        "finger_pinky_aux_r",
    ];
    let idx = usize::try_from(bone_idx).ok()?;
    match side {
        HandSide::Left => NAMES_LEFT.get(idx).copied(),
        HandSide::Right => NAMES_RIGHT.get(idx).copied(),
    }
}

/// Computes OpenVR `[thumb, index, middle, ring, pinky]` curls and splays from Touch Plus inputs.
pub fn compute_skeletal_summary(ctrl: &TouchPlusControllerState) -> VRSkeletalSummaryData_t {
    if !ctrl.connected {
        return VRSkeletalSummaryData_t::default();
    }
    let thumb_press_mask = touch_plus_buttons::A
        | touch_plus_buttons::B
        | touch_plus_buttons::X
        | touch_plus_buttons::Y
        | touch_plus_buttons::THUMBSTICK_CLICK;
    let thumb_touch_mask = thumb_press_mask | touch_plus_buttons::THUMBREST;
    let thumb = if (ctrl.buttons_pressed & thumb_press_mask) != 0 {
        0.90
    } else if (ctrl.buttons_touched & thumb_touch_mask) != 0 {
        0.45
    } else {
        0.0
    };
    let index = if ctrl.trigger > 0.05 {
        (0.35 + 0.65 * ctrl.trigger).clamp(0.0, 1.0)
    } else if (ctrl.buttons_touched & touch_plus_buttons::TRIGGER_CLICK) != 0 {
        0.35
    } else {
        0.0
    };
    let grip = if ctrl.grip > 0.05 {
        ctrl.grip.clamp(0.0, 1.0)
    } else if (ctrl.buttons_touched & touch_plus_buttons::GRIP_CLICK) != 0 {
        0.35
    } else {
        0.0
    };
    VRSkeletalSummaryData_t {
        flFingerCurl: [thumb, index, grip, grip, grip],
        flFingerSplay: [0.15, 0.10, 0.10, 0.15],
    }
}

fn normalize_path(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Resolves an action manifest path passed from native Linux, Wine, or Proton (`X:\...`).
pub fn resolve_manifest_path(raw: &Path) -> PathBuf {
    let mut prefixes = Vec::new();
    if let Some(wp) = std::env::var_os("WINEPREFIX") {
        prefixes.push(PathBuf::from(wp));
    }
    if let Some(compat) = std::env::var_os("STEAM_COMPAT_DATA_PATH") {
        let p = PathBuf::from(compat).join("pfx");
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    }
    resolve_manifest_path_with_prefixes(raw, &prefixes)
}

/// Resolves `raw` using explicit Wine/Proton prefix directories (`<prefix>/dosdevices/<drive>:`).
pub fn resolve_manifest_path_with_prefixes(raw: &Path, prefixes: &[PathBuf]) -> PathBuf {
    let raw_str = raw.to_string_lossy();
    let trimmed = raw_str.trim().trim_matches('"');
    let cleaned = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let direct = Path::new(cleaned);
    if direct.exists() {
        return direct.to_path_buf();
    }

    let slash_norm = cleaned.replace('\\', "/");
    let slash_path = Path::new(&slash_norm);
    if slash_path.exists() {
        return slash_path.to_path_buf();
    }

    let bytes = slash_norm.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rel = slash_norm[3..].trim_start_matches('/');
        for prefix in prefixes {
            let dos_root = prefix.join("dosdevices").join(format!("{drive}:"));
            if let Some(found) = resolve_rel_case_insensitive(&dos_root, rel) {
                return found;
            }
        }
        if drive == 'z' {
            if let Some(found) = resolve_rel_case_insensitive(Path::new("/"), rel) {
                return found;
            }
        }
    } else if slash_norm.starts_with('/') {
        if let Some(found) =
            resolve_rel_case_insensitive(Path::new("/"), slash_norm.trim_start_matches('/'))
        {
            return found;
        }
    } else if let Ok(cwd) = std::env::current_dir() {
        if let Some(found) = resolve_rel_case_insensitive(&cwd, &slash_norm) {
            return found;
        }
    }

    raw.to_path_buf()
}

fn resolve_rel_case_insensitive(base: &Path, rel: &str) -> Option<PathBuf> {
    let exact = base.join(rel);
    if exact.exists() {
        return Some(exact);
    }
    let mut cur = base.to_path_buf();
    let mut depth = 0_usize;
    for seg in rel.split('/').filter(|s| !s.is_empty() && *s != ".") {
        depth += 1;
        if depth > 24 {
            return None;
        }
        if seg == ".." {
            cur.pop();
            continue;
        }
        let next = cur.join(seg);
        if next.exists() {
            cur = next;
            continue;
        }
        let seg_lower = seg.to_ascii_lowercase();
        let mut matched = None;
        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten().take(256) {
                if entry.file_name().to_string_lossy().to_ascii_lowercase() == seg_lower {
                    matched = Some(entry.path());
                    break;
                }
            }
        }
        cur = matched?;
    }
    cur.exists().then_some(cur)
}

/// Discovers a SteamVR `actions.json` manifest from env, executable directory, cwd, or `/proc/self/cmdline`.
pub fn discover_action_manifest_path() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("SNAILXR_ACTION_MANIFEST") {
        let resolved = resolve_manifest_path(Path::new(&env_path));
        if resolved.is_file() {
            return Some(resolved);
        }
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_root = |p: PathBuf| {
        if !roots.contains(&p) {
            roots.push(p);
        }
    };

    if let Ok(cwd) = std::env::current_dir() {
        push_root(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            push_root(parent.to_path_buf());
        }
    }
    if let Some(compat_install) = std::env::var_os("STEAM_COMPAT_INSTALL_PATH") {
        push_root(PathBuf::from(compat_install));
    }
    if let Ok(cmdline) = fs::read("/proc/self/cmdline") {
        for raw_arg in cmdline.split(|b| *b == 0) {
            let Ok(arg) = std::str::from_utf8(raw_arg) else {
                continue;
            };
            let trimmed = arg.trim().trim_matches('"');
            if trimmed.to_ascii_lowercase().contains(".exe") {
                if let Some((dir, _)) = trimmed.rsplit_once(['\\', '/']) {
                    let resolved_dir = resolve_manifest_path(Path::new(dir));
                    if resolved_dir.is_dir() {
                        push_root(resolved_dir);
                    }
                }
            }
        }
    }

    for root in &roots {
        if let Some(found) = find_manifest_in_game_root(root) {
            return Some(found);
        }
        if let Some(parent) = root.parent() {
            if let Some(found) = find_manifest_in_game_root(parent) {
                return Some(found);
            }
        }
    }
    None
}

fn find_manifest_in_game_root(root: &Path) -> Option<PathBuf> {
    for rel in [
        "StreamingAssets/SteamVR/actions.json",
        "StreamingAssets/actions.json",
        "actions.json",
    ] {
        if let Some(found) = resolve_rel_case_insensitive(root, rel) {
            if found.is_file() {
                return Some(found);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten().take(64) {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with("_data") && entry.path().is_dir() {
                for rel in [
                    "StreamingAssets/SteamVR/actions.json",
                    "StreamingAssets/actions.json",
                ] {
                    if let Some(found) = resolve_rel_case_insensitive(&entry.path(), rel) {
                        if found.is_file() {
                            return Some(found);
                        }
                    }
                }
            }
        }
    }
    None
}

// --- Zero-dependency bounded JSON parser ---

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool,
    Number,
    Str(String),
    Array(Vec<JsonValue>),
    Object(HashMap<String, JsonValue>),
}

impl JsonValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }
    fn as_object(&self) -> Option<&HashMap<String, JsonValue>> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }
}

fn parse_json(text: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing characters in JSON".into());
    }
    Ok(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".into());
        }
        match self.peek().ok_or("unexpected EOF in JSON")? {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => self.consume_literal(b"true", JsonValue::Bool),
            b'f' => self.consume_literal(b"false", JsonValue::Bool),
            b'n' => self.consume_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(format!("unexpected JSON token byte 0x{other:02x}")),
        }
    }

    fn consume_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err("invalid JSON literal".into())
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9' => self.pos += 1,
                _ => break,
            }
        }
        Ok(JsonValue::Number)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("expected JSON string".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self.bytes.get(self.pos).ok_or("unterminated JSON escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'u' => {
                        let hex = std::str::from_utf8(
                            self.bytes
                                .get(self.pos..self.pos + 4)
                                .ok_or("bad \\u escape")?,
                        )
                        .map_err(|_| "bad utf8 in \\u")?;
                        let code = u32::from_str_radix(hex, 16).map_err(|_| "bad \\u hex")?;
                        self.pos += 4;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                    _ => return Err("unknown JSON escape".into()),
                }
            } else {
                // Decode UTF-8 sequence starting at pos - 1.
                self.pos -= 1;
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in JSON string")?;
                let ch = rest.chars().next().ok_or("EOF in UTF-8 char")?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut out = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(out));
        }
        loop {
            out.push(self.parse_value(depth)?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(out));
                }
                _ => return Err("expected ',' or ']' in JSON array".into()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut out = HashMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(out));
        }
        loop {
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err("expected ':' in JSON object".into());
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            out.insert(key, val);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(out));
                }
                _ => return Err("expected ',' or '}' in JSON object".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{Pose, PoseComponentState, PoseSample, PoseValidity};

    #[test]
    fn loads_actions_json_and_evaluates_touch_plus_digital_analog_haptics() {
        let manifest = r#"{
            "action_sets": [{"name": "/actions/main", "usage": "leftright"}],
            "actions": [
                {"name": "/actions/main/in/Fire", "type": "boolean"},
                {"name": "/actions/main/in/Pull", "type": "vector1"},
                {"name": "/actions/main/in/Move", "type": "vector2"},
                {"name": "/actions/main/in/HandPose", "type": "pose"},
                {"name": "/actions/main/out/Haptic", "type": "vibration"}
            ]
        }"#;
        let binding = r#"{
            "bindings": {
                "/actions/main": {
                    "sources": [
                        {
                            "path": "/user/hand/right/input/trigger",
                            "mode": "trigger",
                            "inputs": {
                                "click": {"output": "/actions/main/in/Fire"},
                                "pull": {"output": "/actions/main/in/Pull"}
                            }
                        },
                        {
                            "path": "/user/hand/left/input/thumbstick",
                            "mode": "joystick",
                            "inputs": {"position": {"output": "/actions/main/in/Move"}}
                        }
                    ],
                    "haptics": [
                        {"output": "/actions/main/out/Haptic", "path": "/user/hand/right/output/haptic"}
                    ]
                }
            }
        }"#;
        let mut reg = InputActionRegistry::new();
        reg.load_manifest_str(manifest, None).unwrap();
        reg.apply_binding_json(binding).unwrap();

        let fire_h = reg.get_action_handle("/actions/main/in/Fire").unwrap();
        let pull_h = reg.get_action_handle("/actions/main/in/Pull").unwrap();
        let move_h = reg.get_action_handle("/actions/main/in/Move").unwrap();
        let hap_h = reg.get_action_handle("/actions/main/out/Haptic").unwrap();

        let left = TouchPlusControllerState {
            connected: true,
            thumbstick: [-0.5, 0.75],
            sample: PoseSample {
                pose: Pose::IDENTITY,
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
            ..TouchPlusControllerState::DISCONNECTED
        };
        let right = TouchPlusControllerState {
            connected: true,
            trigger: 0.9,
            buttons_pressed: touch_plus_buttons::TRIGGER_CLICK,
            ..left
        };

        reg.update_states(&[], &left, &right);
        assert!(reg.states[(fire_h - 1) as usize].curr_digital[0]);
        assert!((reg.states[(pull_h - 1) as usize].curr_analog[0][0] - 0.9).abs() < 1e-6);
        assert_eq!(
            reg.states[(move_h - 1) as usize].curr_analog[0],
            [-0.5, 0.75, 0.0]
        );
        assert_eq!(reg.haptic_targets(hap_h, 0), vec![HandSide::Right]);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_windows_dos_drive_manifest_and_backslash_binding_url() {
        use std::os::unix::fs::symlink;
        use std::time::{SystemTime, UNIX_EPOCH};

        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("snail_manifest_{}_{}", std::process::id(), uniq));
        let pfx = root.join("pfx");
        let steam_dir = root.join("SteamApps/common/VRChat/VRChat_Data/StreamingAssets/SteamVR");
        let sub_dir = steam_dir.join("sub");
        fs::create_dir_all(pfx.join("dosdevices")).unwrap();
        fs::create_dir_all(&sub_dir).unwrap();
        symlink(root.join("SteamApps"), pfx.join("dosdevices/s:")).unwrap();

        let manifest = r#"{
            "action_sets": [{"name": "/actions/Global", "usage": "leftright"}],
            "actions": [
                {"name": "/actions/Global/in/Safe_Mode", "type": "boolean"},
                {"name": "/actions/Global/in/Interact", "type": "boolean"}
            ],
            "default_bindings": [
                {"controller_type": "oculus_touch", "binding_url": "sub\\bindings_oculus_touch.json"}
            ]
        }"#;
        let binding = r#"{
            "bindings": {
                "/actions/Global": {
                    "sources": [
                        {
                            "path": "/user/hand/right/input/trigger",
                            "mode": "trigger",
                            "inputs": {"click": {"output": "/actions/Global/in/Interact"}}
                        }
                    ]
                }
            }
        }"#;
        fs::write(steam_dir.join("actions.json"), manifest).unwrap();
        fs::write(sub_dir.join("bindings_oculus_touch.json"), binding).unwrap();

        let win_path =
            Path::new(r#"S:\common\vrchat\vrchat_data\streamingassets\steamvr\actions.json"#);
        let resolved = resolve_manifest_path_with_prefixes(win_path, &[pfx]);
        let mut reg = InputActionRegistry::new();
        reg.load_manifest_file(&resolved).unwrap();

        assert_eq!(reg.set_count(), 1);
        assert_eq!(reg.action_count(), 2);
        assert_eq!(reg.explicit_bound_count(), 1);
        assert!(reg.get_set_handle("/actions/Global").is_some());
        assert!(reg.get_set_handle("/actions/global").is_some());
        assert!(reg
            .get_action_handle("/actions/global/in/safe_mode")
            .is_some());
        assert!(reg
            .get_action_handle("/actions/Global/in/Interact")
            .is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_vrchat_skeleton_and_capacitive_touch_slots_with_finger_bones() {
        let manifest = r#"{
            "action_sets": [{"name": "/actions/global", "usage": "leftright"}],
            "actions": [
                {"name": "/actions/global/in/gesture_activator_index", "type": "boolean"},
                {"name": "/actions/global/in/gesture_activator_grip", "type": "boolean"},
                {"name": "/actions/global/in/skeletonlefthand", "type": "skeleton"},
                {"name": "/actions/global/in/skeletonrighthand", "type": "skeleton"}
            ]
        }"#;
        let binding = r#"{
            "bindings": {
                "/actions/global": {
                    "sources": [
                        {
                            "path": "/user/hand/left/input/trigger",
                            "mode": "trigger",
                            "inputs": {
                                "touch": {"output": "/actions/global/in/gesture_activator_index"}
                            }
                        },
                        {
                            "path": "/user/hand/left/input/grip",
                            "mode": "grab",
                            "inputs": {
                                "touch": {"output": "/actions/global/in/gesture_activator_grip"}
                            }
                        }
                    ],
                    "skeleton": [
                        {"output": "/actions/global/in/skeletonlefthand", "path": "/user/hand/left/input/skeleton/left"},
                        {"output": "/actions/global/in/skeletonrighthand", "path": "/user/hand/right/input/skeleton/right"}
                    ]
                }
            }
        }"#;

        let mut reg = InputActionRegistry::new();
        reg.load_manifest_str(manifest, None).unwrap();
        reg.apply_binding_json(binding).unwrap();

        let idx_touch_h = reg
            .get_action_handle("/actions/global/in/gesture_activator_index")
            .unwrap();
        let grip_touch_h = reg
            .get_action_handle("/actions/global/in/gesture_activator_grip")
            .unwrap();
        let skel_l_h = reg
            .get_action_handle("/actions/global/in/skeletonlefthand")
            .unwrap();
        let skel_r_h = reg
            .get_action_handle("/actions/global/in/skeletonrighthand")
            .unwrap();

        let origins_idx = reg.action_origins(idx_touch_h).unwrap();
        assert_eq!(origins_idx.len(), 1);
        let (root_dev, dev_idx, comp) = reg.tracked_device_info_for_origin(origins_idx[0]).unwrap();
        assert_eq!(dev_idx, 1);
        assert_eq!(comp, "trigger");
        assert_eq!(reg.source_path(root_dev), Some("/user/hand/left"));
        assert!(reg.tracked_device_info_for_origin(0).is_none());
        assert!(reg.tracked_device_info_for_origin(999_999).is_none());

        let left = TouchPlusControllerState {
            connected: true,
            trigger: 0.0,
            grip: 0.8,
            buttons_touched: touch_plus_buttons::TRIGGER_CLICK | touch_plus_buttons::THUMBREST,
            sample: PoseSample {
                pose: Pose::IDENTITY,
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
            ..TouchPlusControllerState::DISCONNECTED
        };
        let right = TouchPlusControllerState::DISCONNECTED;

        reg.update_states(&[], &left, &right);
        assert!(reg.states[(idx_touch_h - 1) as usize].curr_digital[0]);
        assert!(reg.states[(grip_touch_h - 1) as usize].curr_digital[0]);

        let (side_l, origin_l, active_l) = reg.skeletal_binding_info(skel_l_h).unwrap();
        assert_eq!(side_l, HandSide::Left);
        assert!(origin_l != 0);
        assert!(active_l);
        let (side_r, _, _) = reg.skeletal_binding_info(skel_r_h).unwrap();
        assert_eq!(side_r, HandSide::Right);

        let sum = compute_skeletal_summary(&left);
        assert!((sum.flFingerCurl[0] - 0.45).abs() < 1e-5);
        assert!((sum.flFingerCurl[1] - 0.35).abs() < 1e-5);
        assert!((sum.flFingerCurl[2] - 0.8).abs() < 1e-5);
    }

    #[test]
    fn discovers_unity_streaming_assets_actions_manifest() {
        let dir =
            std::env::temp_dir().join(format!("snailxr_manifest_test_{}", std::process::id()));
        let steamvr_dir = dir.join("VRChat_Data/StreamingAssets/SteamVR");
        fs::create_dir_all(&steamvr_dir).unwrap();
        let expected = steamvr_dir.join("actions.json");
        fs::write(&expected, r#"{"actions":[],"action_sets":[]}"#).unwrap();

        let found = find_manifest_in_game_root(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(found, Some(expected));
    }

    #[test]
    fn headset_proximity_action_binds_explicitly_and_heuristically() {
        let manifest = r#"{
            "action_sets": [{"name": "/actions/Global", "usage": "single"}],
            "actions": [
                {"name": "/actions/Global/in/HeadsetOnHead", "type": "boolean"},
                {"name": "/actions/Global/in/CustomPresence", "type": "boolean"}
            ]
        }"#;
        let binding = r#"{
            "bindings": {
                "/actions/Global": {
                    "sources": [
                        {
                            "path": "/user/head/input/proximity",
                            "mode": "button",
                            "inputs": {
                                "click": {"output": "/actions/Global/in/CustomPresence"}
                            }
                        }
                    ]
                }
            }
        }"#;
        let mut reg = InputActionRegistry::new();
        reg.load_manifest_str(manifest, None).unwrap();
        reg.apply_binding_json(binding).unwrap();

        let on_head = reg
            .get_action_handle("/actions/Global/in/HeadsetOnHead")
            .unwrap();
        let custom = reg
            .get_action_handle("/actions/Global/in/CustomPresence")
            .unwrap();
        let disconnected = TouchPlusControllerState::DISCONNECTED;

        reg.update_states_with_hmd(&[], &disconnected, &disconnected, true);
        assert!(reg.states[(on_head - 1) as usize].curr_digital[0]);
        assert!(reg.states[(custom - 1) as usize].curr_digital[0]);
        let origin = reg.states[(on_head - 1) as usize].active_origin[0];
        let (_, dev_idx, comp) = reg.tracked_device_info_for_origin(origin).unwrap();
        assert_eq!(dev_idx, K_TRACKED_DEVICE_INDEX_HMD);
        assert_eq!(comp, "proximity");

        reg.update_states_with_hmd(&[], &disconnected, &disconnected, false);
        assert!(!reg.states[(on_head - 1) as usize].curr_digital[0]);
        assert!(!reg.states[(custom - 1) as usize].curr_digital[0]);
    }

    #[test]
    fn explicit_oculus_touch_binding_leaves_unbound_actions_inactive_and_honors_thresholds() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "snail_vrchat_bindings_{}_{}",
            std::process::id(),
            uniq
        ));
        fs::create_dir_all(&dir).unwrap();

        let manifest = r#"{
            "action_sets": [
                {"name": "/actions/Global", "usage": "leftright"},
                {"name": "/actions/Action_Menu", "usage": "leftright"}
            ],
            "actions": [
                {"name": "/actions/Global/in/Move", "type": "vector2"},
                {"name": "/actions/Global/in/Rotate", "type": "vector2"},
                {"name": "/actions/Global/in/Start_Move", "type": "boolean"},
                {"name": "/actions/Global/in/Safe_Mode", "type": "boolean"},
                {"name": "/actions/Global/in/HeadsetOnHead", "type": "boolean"},
                {"name": "/actions/Global/in/Interact", "type": "boolean"},
                {"name": "/actions/Action_Menu/in/Select", "type": "boolean"}
            ],
            "default_bindings": [
                {"controller_type": "oculus_touch", "binding_url": "bindings_oculus_touch.json"},
                {"controller_type": "generic_hmd", "binding_url": "binding_generic_hmd.json"}
            ]
        }"#;
        let touch = r#"{
            "bindings": {
                "/actions/global": {
                    "sources": [
                        {
                            "path": "/user/hand/left/input/joystick",
                            "mode": "joystick",
                            "inputs": {"position": {"output": "/actions/global/in/move"}}
                        },
                        {
                            "path": "/user/hand/right/input/joystick",
                            "mode": "joystick",
                            "inputs": {"position": {"output": "/actions/global/in/rotate"}}
                        },
                        {
                            "path": "/user/hand/right/input/trigger",
                            "mode": "button",
                            "parameters": {"click_activate_threshold": "0.7"},
                            "inputs": {"click": {"output": "/actions/global/in/interact"}}
                        }
                    ]
                },
                "/actions/action_menu": {
                    "sources": [
                        {
                            "path": "/user/hand/right/input/trigger",
                            "mode": "button",
                            "parameters": {"click_activate_threshold": "0.25"},
                            "inputs": {"click": {"output": "/actions/action_menu/in/select"}}
                        }
                    ]
                }
            }
        }"#;
        let hmd = r#"{
            "bindings": {
                "/actions/Global": {
                    "sources": [
                        {
                            "path": "/user/head/proximity",
                            "mode": "button",
                            "inputs": {"click": {"output": "/actions/Global/in/HeadsetOnHead"}}
                        }
                    ]
                }
            }
        }"#;
        fs::write(dir.join("actions.json"), manifest).unwrap();
        fs::write(dir.join("bindings_oculus_touch.json"), touch).unwrap();
        fs::write(dir.join("binding_generic_hmd.json"), hmd).unwrap();

        let mut reg = InputActionRegistry::new();
        reg.load_manifest_file(&dir.join("actions.json")).unwrap();
        let _ = fs::remove_dir_all(&dir);

        let move_h = reg.get_action_handle("/actions/Global/in/Move").unwrap();
        let rot_h = reg.get_action_handle("/actions/Global/in/Rotate").unwrap();
        let start_move_h = reg
            .get_action_handle("/actions/Global/in/Start_Move")
            .unwrap();
        let safe_mode_h = reg
            .get_action_handle("/actions/Global/in/Safe_Mode")
            .unwrap();
        let head_h = reg
            .get_action_handle("/actions/Global/in/HeadsetOnHead")
            .unwrap();
        let interact_h = reg
            .get_action_handle("/actions/Global/in/Interact")
            .unwrap();
        let select_h = reg
            .get_action_handle("/actions/Action_Menu/in/Select")
            .unwrap();

        let left = TouchPlusControllerState {
            connected: true,
            thumbstick: [0.0, 0.8],
            ..TouchPlusControllerState::DISCONNECTED
        };
        let right = TouchPlusControllerState {
            connected: true,
            thumbstick: [-0.6, 0.0],
            trigger: 0.4,
            ..TouchPlusControllerState::DISCONNECTED
        };

        reg.update_states_with_hmd(&[], &left, &right, true);

        // Unbound Vive-Wand/chord actions MUST stay inactive and false even with trigger pulled.
        assert!(!reg.states[(start_move_h - 1) as usize].active);
        assert!(!reg.states[(start_move_h - 1) as usize].curr_digital[0]);
        assert!(!reg.states[(safe_mode_h - 1) as usize].active);
        assert!(!reg.states[(safe_mode_h - 1) as usize].curr_digital[0]);

        // Move is bound only to Left; Rotate only to Right.
        assert!(reg.states[(move_h - 1) as usize].active);
        assert_eq!(
            reg.states[(move_h - 1) as usize].curr_analog[1],
            [0.0, 0.8, 0.0]
        );
        assert_eq!(reg.states[(move_h - 1) as usize].active_origin[2], 0);
        assert!(reg.states[(rot_h - 1) as usize].active);
        assert_eq!(
            reg.states[(rot_h - 1) as usize].curr_analog[2],
            [-0.6, 0.0, 0.0]
        );
        assert_eq!(reg.states[(rot_h - 1) as usize].active_origin[1], 0);

        // HMD proximity stays active & true.
        assert!(reg.states[(head_h - 1) as usize].active);
        assert!(reg.states[(head_h - 1) as usize].curr_digital[0]);

        // At trigger = 0.4: Action_Menu/Select (0.25) is true, Global/Interact (0.70) is false.
        assert!(reg.states[(select_h - 1) as usize].curr_digital[0]);
        assert!(!reg.states[(interact_h - 1) as usize].curr_digital[0]);

        // Restricting Action_Menu to Left hand must deactivate Right-hand Action_Menu/Select.
        let global_set = reg.get_set_handle("/actions/Global").unwrap();
        let action_menu_set = reg.get_set_handle("/actions/Action_Menu").unwrap();
        reg.update_states_with_restricted_sets(
            &[(global_set, None), (action_menu_set, Some(HandSide::Left))],
            &left,
            &right,
            true,
        );
        assert_eq!(reg.states[(select_h - 1) as usize].active_origin[2], 0);
        assert!(!reg.states[(select_h - 1) as usize].curr_digital[2]);
        assert!(!reg.states[(select_h - 1) as usize].curr_digital[0]);

        // Binding metadata preserves device/input/mode/slot/source_type for GetActionBindingInfo.
        let infos = reg.action_binding_infos(interact_h).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].device_path, "/user/hand/right");
        assert_eq!(infos[0].input_path, "/input/trigger");
        assert_eq!(infos[0].mode_name, "button");
        assert_eq!(infos[0].slot_name, "click");
        assert_eq!(infos[0].input_source_type, "trigger");
    }
}

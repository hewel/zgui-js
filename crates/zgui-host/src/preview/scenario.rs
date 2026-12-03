//! Closed scenario preflight. No application code is evaluated by input loading.
use std::{collections::BTreeSet, path::Path};

use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};

use crate::shell::Monitor;
use crate::bounded_fs;
use super::{Error, output::digest};

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub struct LoadedScenario {
    pub scenario: Scenario,
    /// Exact input bytes, including whitespace, for the saved run inputs.
    pub original: Vec<u8>,
    pub digest: String,
}

#[derive(Debug)]
pub struct Scenario {
    pub id: String,
    pub steps: Vec<Step>,
    /// Sorted union of explicit and inferred requirements, not just the declaration.
    pub required_capabilities: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReloadExpect {
    #[default]
    Accepted,
    Rejected,
}

#[derive(Debug, Clone)]
pub enum Step {
    Settle { id: String, timeout_ms: Option<u64> },
    Capture { id: String, capture_id: String, surface: String, required_frame_time_us: Option<u64>, allowed_pending_assets: Vec<String> },
    PointerMove { id: String, location: PointerLocation, pointer: PointerDevice },
    PointerClick { id: String, location: PointerLocation, button: PointerButton, pointer: PointerDevice },
    PointerDown { id: String, location: PointerLocation, button: PointerButton, pointer: PointerDevice },
    PointerUp { id: String, location: PointerLocation, button: PointerButton, pointer: PointerDevice },
    PointerCancel { id: String, location: PointerLocation, pointer: PointerDevice },
    Wheel { id: String, location: PointerLocation, delta: WheelDelta, phase: WheelPhase },
    DragEnter { id: String, location: PointerLocation, paths: Vec<String> },
    DragMove { id: String, location: PointerLocation },
    DragLeave { id: String, surface: String },
    DragDrop { id: String, location: PointerLocation, paths: Vec<String>, action: DragDropAction },
    KeyPress { id: String, surface: String, key: Key, modifiers: Vec<Modifier> },
    TextCommit { id: String, surface: String, text: String },
    Assert { id: String, target: Target, check: Check },
    ClockAdvance { id: String, by_ms: u64 },
    ServiceEmit { id: String, channel: String, value: serde_json::Value },
    AssertService { id: String, check: ServiceCallCheck },
    SurfaceResize { id: String, surface: String, width: u32, height: u32 },
    SurfaceScale { id: String, surface: String, scale: f64 },
    SurfaceColorScheme { id: String, surface: String, color_scheme: String },
    SurfaceRecreate { id: String, surface: String },
    SurfaceCloseRequest { id: String, surface: String },
    MonitorsSet { id: String, monitors: Vec<Monitor> },
    PopupDone { id: String, surface: String },
    SetBackgroundBlurSupported { id: String, supported: bool },
    SetBlurShapesSupported { id: String, supported: bool },
    LifecycleReload { id: String, bundle: Option<String>, expect: ReloadExpect },
}

impl Step {
    pub fn id(&self) -> &str {
        match self {
            Self::Settle { id, .. } | Self::Capture { id, .. }
            | Self::PointerMove { id, .. } | Self::PointerClick { id, .. }
            | Self::PointerDown { id, .. } | Self::PointerUp { id, .. } | Self::PointerCancel { id, .. }
            | Self::Wheel { id, .. }
            | Self::DragEnter { id, .. } | Self::DragMove { id, .. } | Self::DragLeave { id, .. } | Self::DragDrop { id, .. }
            | Self::KeyPress { id, .. } | Self::TextCommit { id, .. }
            | Self::Assert { id, .. } | Self::AssertService { id, .. }
            | Self::ClockAdvance { id, .. } | Self::ServiceEmit { id, .. }
            | Self::SurfaceResize { id, .. } | Self::SurfaceScale { id, .. } | Self::SurfaceColorScheme { id, .. }
            | Self::SurfaceRecreate { id, .. } | Self::SurfaceCloseRequest { id, .. } | Self::MonitorsSet { id, .. } | Self::PopupDone { id, .. }
            | Self::SetBackgroundBlurSupported { id, .. } | Self::SetBlurShapesSupported { id, .. }
            | Self::LifecycleReload { id, .. } => id,
        }
    }

    pub fn op(&self) -> &'static str {
        match self {
            Self::Settle { .. } => "settle",
            Self::Capture { .. } => "capture",
            Self::PointerMove { .. } => "pointer.move",
            Self::PointerClick { .. } => "pointer.click",
            Self::PointerDown { .. } => "pointer.down",
            Self::PointerUp { .. } => "pointer.up",
            Self::PointerCancel { .. } => "pointer.cancel",
            Self::Wheel { .. } => "wheel",
            Self::DragEnter { .. } => "drag.enter",
            Self::DragMove { .. } => "drag.move",
            Self::DragLeave { .. } => "drag.leave",
            Self::DragDrop { .. } => "drag.drop",
            Self::KeyPress { .. } => "key.press",
            Self::TextCommit { .. } => "text.commit",
            Self::Assert { .. } | Self::AssertService { .. } => "assert",
            Self::ClockAdvance { .. } => "clock.advance",
            Self::ServiceEmit { .. } => "service.emit",
            Self::SurfaceResize { .. } => "surface.resize",
            Self::SurfaceScale { .. } => "surface.scale",
            Self::SurfaceColorScheme { .. } => "surface.colorScheme",
            Self::SurfaceRecreate { .. } => "surface.recreate",
            Self::SurfaceCloseRequest { .. } => "surface.closeRequest",
            Self::MonitorsSet { .. } => "monitors.set",
            Self::PopupDone { .. } => "popupDone",
            Self::SetBackgroundBlurSupported { .. } => "setBackgroundBlurSupported",
            Self::SetBlurShapesSupported { .. } => "setBlurShapesSupported",
            Self::LifecycleReload { .. } => "lifecycle.reload",
        }
    }
}

#[derive(Debug, Clone)]
pub enum PointerLocation {
    Target(Target),
    Position { surface: String, x: f64, y: f64 },
}

impl PointerLocation {
    pub fn surface(&self) -> &str {
        match self { Self::Target(target) => &target.surface, Self::Position { surface, .. } => surface }
    }
}

impl Serialize for PointerLocation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Target(target) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("target", target)?;
                map.end()
            }
            Self::Position { surface, x, y } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("surface", surface)?;
                map.serialize_entry("position", &PositionInput { x: *x, y: *y })?;
                map.end()
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub surface: String,
    #[serde(flatten)]
    pub selector: Selector,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    TestId(String),
    Semantic { role: String, name: String },
}

impl Serialize for Selector {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::TestId(test_id) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("testId", test_id)?;
                map.end()
            }
            Self::Semantic { role, name } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("role", role)?;
                map.serialize_entry("name", name)?;
                map.end()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PointerButton { Primary, Secondary, Middle }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PointerKind { Mouse, Touch, Pen, Unknown }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PointerDevice {
    #[serde(serialize_with = "serialize_pointer_id")]
    pub id: u64,
    pub kind: PointerKind,
    pub primary: bool,
}

impl Default for PointerDevice {
    fn default() -> Self { Self { id: 0, kind: PointerKind::Mouse, primary: true } }
}

fn serialize_pointer_id<S: Serializer>(id: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&id.to_string())
}

#[derive(Debug, Clone, Copy)]
pub enum PointerOperation { Move, Down(PointerButton), Up(PointerButton), Cancel, Click(PointerButton) }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WheelUnit { Pixels, Lines }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WheelPhase { #[default] Discrete, Started, Moved, Ended, Momentum }

crate::schema::object_struct! {
    #[serde(deny_unknown_fields)]
    pub struct WheelDelta { pub x: f64, pub y: f64, pub unit: WheelUnit }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum Key {
    Tab, Enter, Escape, Space, ArrowUp, ArrowDown, ArrowLeft, ArrowRight,
    Home, End, PageUp, PageDown, Backspace, Delete,
    #[serde(rename = "character")]
    Character(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Modifier { Shift, Control, Alt, Meta }

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "property", content = "equals", rename_all = "camelCase", deny_unknown_fields)]
pub enum Check {
    Exists(bool),
    Text(String),
    Role(String),
    Name(String),
    Enabled(bool),
    Focused(bool),
    Visible(bool),
    Value(String),
}

crate::schema::object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct ServiceCallCheck {
        pub service:String,
        pub method:String,
        pub count:u64,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        pub error_code:Option<String>,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScenarioInput {
    schema_version: u32,
    id: String,
    required_capabilities: Vec<String>,
    steps: Vec<StepInput>,
}

#[derive(Deserialize)]
#[serde(tag = "op")]
enum StepInput {
    #[serde(rename = "settle")]
    Settle(SettleInput),
    #[serde(rename = "capture")]
    Capture(CaptureInput),
    #[serde(rename = "pointer.move")]
    PointerMove(PointerMoveInput),
    #[serde(rename = "pointer.click")]
    PointerClick(PointerButtonInput),
    #[serde(rename = "pointer.down")]
    PointerDown(PointerButtonInput),
    #[serde(rename = "pointer.up")]
    PointerUp(PointerButtonInput),
    #[serde(rename = "pointer.cancel")]
    PointerCancel(PointerMoveInput),
    #[serde(rename = "key.press")]
    KeyPress(KeyPressInput),
    #[serde(rename = "text.commit")]
    TextCommit(TextCommitInput),
    #[serde(rename = "assert")]
    Assert(AssertInput),
    #[serde(rename = "clock.advance")]
    ClockAdvance(AdvanceInput),
    #[serde(rename = "service.emit")]
    ServiceEmit(EmitInput),
    #[serde(rename = "surface.resize")]
    SurfaceResize(ResizeInput),
    #[serde(rename = "surface.scale")]
    SurfaceScale(ScaleInput),
    #[serde(rename = "surface.colorScheme")]
    SurfaceColorScheme(ColorSchemeInput),
    #[serde(rename = "surface.recreate")]
    SurfaceRecreate(NamedSurfaceInput),
    #[serde(rename = "surface.closeRequest")]
    SurfaceCloseRequest(NamedSurfaceInput),
    #[serde(rename = "monitors.set")]
    MonitorsSet(MonitorsInput),
    #[serde(rename = "popupDone")]
    PopupDone(NamedSurfaceInput),
    #[serde(rename = "setBackgroundBlurSupported")]
    SetBackgroundBlurSupported(BlurSupportedInput),
    #[serde(rename = "setBlurShapesSupported")]
    SetBlurShapesSupported(BlurSupportedInput),
    #[serde(rename = "wheel")]
    Wheel(WheelInput),
    #[serde(rename = "drag.enter")]
    DragEnter(DragPathsInput),
    #[serde(rename = "drag.move")]
    DragMove(DragMoveInput),
    #[serde(rename = "drag.leave")]
    DragLeave(NamedSurfaceInput),
    #[serde(rename = "drag.drop")]
    DragDrop(DragDropInput),
    #[serde(rename = "lifecycle.reload")]
    LifecycleReload(LifecycleReloadInput),
    // Later operations remain explicit capability failures, never silently ignored.
    #[serde(rename = "pointer.drag")]
    PointerDrag,
    #[serde(rename = "ime.preedit")]
    ImePreedit,
    #[serde(rename = "ime.commit")]
    ImeCommit,
    #[serde(rename = "ime.cancel")]
    ImeCancel,
    #[serde(rename = "wait.until")]
    WaitUntil,
    #[serde(rename = "capture.sequence")]
    CaptureSequence,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LifecycleReloadInput {
    id: String,
    #[serde(default, deserialize_with = "present")]
    bundle: Option<String>,
    #[serde(default)]
    expect: ReloadExpect,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SettleInput {
    id: String,
    #[serde(default, deserialize_with = "present_u64")]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CaptureInput {
    id: String,
    capture_id: String,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present_u64")]
    required_frame_time_us: Option<u64>,
    #[serde(default)]
    allowed_pending_assets:Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MonitorsInput {
    id: String,
    monitors: Vec<Monitor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PointerMoveInput {
    id: String,
    #[serde(default, deserialize_with = "present")]
    target: Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present")]
    position: Option<PositionInput>,
    #[serde(default, deserialize_with = "present")]
    pointer: Option<PointerDeviceInput>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PointerButtonInput {
    id: String,
    #[serde(default, deserialize_with = "present")]
    target: Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present")]
    position: Option<PositionInput>,
    button: PointerButton,
    #[serde(default, deserialize_with = "present")]
    pointer: Option<PointerDeviceInput>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PointerDeviceInput {
    id: String,
    kind: PointerKind,
    #[serde(default = "primary_pointer")]
    primary: bool,
}

fn primary_pointer() -> bool { true }

fn pointer_device(input: Option<PointerDeviceInput>) -> Result<PointerDevice, Error> {
    let Some(input) = input else { return Ok(PointerDevice::default()); };
    let id = input.id.parse::<u64>().map_err(|_| invalid("pointer id must be a canonical decimal u64 string"))?;
    if id.to_string() != input.id { return Err(invalid("pointer id must be a canonical decimal u64 string")); }
    Ok(PointerDevice { id, kind: input.kind, primary: input.primary })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PositionInput { x: f64, y: f64 }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TargetInput {
    surface: String,
    #[serde(default, deserialize_with = "present")]
    test_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    role: Option<String>,
    #[serde(default, deserialize_with = "present")]
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyPressInput {
    id: String,
    surface: String,
    key: Key,
    #[serde(default)]
    modifiers: Vec<Modifier>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextCommitInput { id: String, surface: String, text: String }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AssertInput {
    id:String,
    #[serde(default, deserialize_with = "present")]
    target:Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    check:Option<Check>,
    #[serde(default, deserialize_with = "present")]
    service_call:Option<ServiceCallCheck>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdvanceInput { id:String,by_ms:u64 }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BlurSupportedInput { id: String, supported: bool }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitInput { id:String, #[serde(alias = "service")] channel:String, value:serde_json::Value }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResizeInput { id:String,surface:String,width:u32,height:u32 }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScaleInput { id:String,surface:String,scale:f64 }
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ColorSchemeInput { id:String,surface:String,color_scheme:String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedSurfaceInput { id:String,surface:String }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WheelInput {
    id: String,
    #[serde(default, deserialize_with = "present_object")]
    target: Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present_object")]
    position: Option<PositionInput>,
    delta: WheelDelta,
    #[serde(default)]
    phase: WheelPhase,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragPathsInput {
    id: String,
    #[serde(default, deserialize_with = "present_object")]
    target: Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present_object")]
    position: Option<PositionInput>,
    paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DragDropAction {
    #[default]
    Copy,
    Move,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragDropInput {
    id: String,
    #[serde(default, deserialize_with = "present_object")]
    target: Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present_object")]
    position: Option<PositionInput>,
    paths: Vec<String>,
    #[serde(default)]
    action: DragDropAction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragMoveInput {
    id: String,
    #[serde(default, deserialize_with = "present_object")]
    target: Option<TargetInput>,
    #[serde(default, deserialize_with = "present")]
    surface: Option<String>,
    #[serde(default, deserialize_with = "present_object")]
    position: Option<PositionInput>,
}

fn present_object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(input: D) -> Result<Option<T>, D::Error> {
    crate::schema::deserialize_object(input).map(Some)
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(input: D) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

// Optional means absent, not null; a present budget/timestamp must be an integer.
fn present_u64<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some)
}

pub fn load(path: &Path, available: &[&str], virtual_profile: bool) -> Result<LoadedScenario, Error> {
    let original = read_input(path)?;
    let scenario = parse(&original, available, virtual_profile)?;
    let digest = digest(&original);
    Ok(LoadedScenario { scenario, original, digest })
}

fn read_input(path: &Path) -> Result<Vec<u8>, Error> {
    bounded_fs::read_input(path, MAX_INPUT_BYTES)
        .map_err(|error| super::schema_read_error("scenario", path, error))
}

fn parse(bytes: &[u8], available: &[&str], virtual_profile: bool) -> Result<Scenario, Error> {
    let input: ScenarioInput = serde_json::from_slice(bytes)
        .map_err(|error| invalid(format!("invalid scenario: {error}")))?;
    if input.schema_version != 1 {
        return Err(invalid("unsupported scenario schemaVersion; expected 1"));
    }
    if input.id.trim().is_empty() || input.id.chars().count() > 128 {
        return Err(invalid("scenario id must contain 1..=128 characters of nonblank text"));
    }
    let mut requirements = BTreeSet::new();
    for capability in input.required_capabilities {
        if !safe_id(&capability) {
            return Err(invalid("requiredCapabilities entries must match [a-z0-9][a-z0-9._-]*"));
        }
        requirements.insert(capability);
    }
    let mut needs_virtual_time = virtual_profile;
    let mut needs_pixels = false;
    let mut steps = Vec::with_capacity(input.steps.len());
    for input_step in input.steps {
        let step = match input_step {
            StepInput::Settle(input) => {
                if input.timeout_ms == Some(0) {
                    return Err(invalid("settle timeoutMs must be a positive integer"));
                }
                Step::Settle { id: input.id, timeout_ms: input.timeout_ms }
            }
            StepInput::Capture(input) => {
                if !safe_id(&input.capture_id) {
                    return Err(invalid("captureId must match [a-z0-9][a-z0-9._-]*"));
                }
                let surface = input.surface.unwrap_or_else(|| "main".into());
                validate_surface(&surface, &mut requirements)?;
                needs_pixels = true;
                if input.required_frame_time_us.is_some() {
                    needs_virtual_time = true;
                }
                if input.allowed_pending_assets.len()>4096 || input.allowed_pending_assets.iter().any(|id|!safe_id(id))
                    || input.allowed_pending_assets.iter().collect::<BTreeSet<_>>().len()!=input.allowed_pending_assets.len() {
                    return Err(invalid("allowedPendingAssets must contain unique bounded resource IDs"));
                }
                if !input.allowed_pending_assets.is_empty() { require(&mut requirements,"assets.native-readiness"); }
                Step::Capture {
                    id: input.id, capture_id: input.capture_id, surface,
                    required_frame_time_us: input.required_frame_time_us, allowed_pending_assets:input.allowed_pending_assets,
                }
            }
            StepInput::PointerMove(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                require(&mut requirements, "input.pointer");
                Step::PointerMove { id: input.id, location, pointer: pointer_device(input.pointer)? }
            }
            StepInput::PointerClick(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                require(&mut requirements, "input.pointer");
                Step::PointerClick { id: input.id, location, button: input.button, pointer: pointer_device(input.pointer)? }
            }
            StepInput::PointerDown(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                require(&mut requirements, "input.pointer");
                Step::PointerDown { id: input.id, location, button: input.button, pointer: pointer_device(input.pointer)? }
            }
            StepInput::PointerUp(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                require(&mut requirements, "input.pointer");
                Step::PointerUp { id: input.id, location, button: input.button, pointer: pointer_device(input.pointer)? }
            }
            StepInput::PointerCancel(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                require(&mut requirements, "input.pointer");
                Step::PointerCancel { id: input.id, location, pointer: pointer_device(input.pointer)? }
            }
            StepInput::KeyPress(input) => {
                validate_surface(&input.surface, &mut requirements)?;
                if matches!(&input.key, Key::Character(text) if text.is_empty()) {
                    return Err(invalid("character key must contain nonempty text"));
                }
                require(&mut requirements, "input.keyboard");
                Step::KeyPress { id: input.id, surface: input.surface, key: input.key, modifiers: input.modifiers }
            }
            StepInput::TextCommit(input) => {
                validate_surface(&input.surface, &mut requirements)?;
                require(&mut requirements, "input.text");
                Step::TextCommit { id: input.id, surface: input.surface, text: input.text }
            }
            StepInput::Assert(input) => {
                match(input.target,input.check,input.service_call) {
                    (Some(selected),Some(check),None)=>{
                        let target=target(selected,&mut requirements)?;
                        require(&mut requirements,"tree.inspect");
                        if matches!(&check,Check::Role(_)|Check::Name(_)) { require(&mut requirements,"selectors.semantic"); }
                        Step::Assert{id:input.id,target,check}
                    }
                    (None,None,Some(check))=>{
                        if !safe_id(&check.service) || check.method.is_empty() || check.method.len()>128
                            || check.error_code.as_ref().is_some_and(|code|code.is_empty() || code.len()>512) {
                            return Err(invalid("serviceCall names and optional errorCode must be bounded nonempty strings"));
                        }
                        require(&mut requirements,"services.fixtures");
                        Step::AssertService{id:input.id,check}
                    }
                    _=>return Err(invalid("assert requires exactly target/check or serviceCall")),
                }
            }
            StepInput::ClockAdvance(input)=>{
                needs_virtual_time=true;
                Step::ClockAdvance{id:input.id,by_ms:input.by_ms}
            }
            StepInput::ServiceEmit(input)=>{
                if !safe_id(&input.channel) || !input.value.is_object() { return Err(invalid("service.emit requires a bounded channel and typed object value")); }
                require(&mut requirements,"services.fixtures");
                Step::ServiceEmit{id:input.id,channel:input.channel,value:input.value}
            }
            StepInput::SurfaceResize(input)=>{
                validate_surface(&input.surface, &mut requirements)?;
                if !(1..=16384).contains(&input.width) || !(1..=16384).contains(&input.height) { return Err(invalid("resize dimensions must be 1..16384 logical pixels")); }
                require(&mut requirements,"surface.resize");
                Step::SurfaceResize{id:input.id,surface:input.surface,width:input.width,height:input.height}
            }
            StepInput::SurfaceScale(input)=>{
                validate_surface(&input.surface, &mut requirements)?;
                if !input.scale.is_finite() || input.scale<=0.0 || input.scale>8.0 { return Err(invalid("surface scale must be finite and in (0,8]")); }
                require(&mut requirements,"surface.scale");
                Step::SurfaceScale{id:input.id,surface:input.surface,scale:input.scale}
            }
            StepInput::SurfaceColorScheme(input)=>{
                validate_surface(&input.surface, &mut requirements)?;
                if !matches!(input.color_scheme.as_str(), "light" | "dark") { return Err(invalid("colorScheme must be light or dark")); }
                require(&mut requirements,"surface.color-scheme");
                Step::SurfaceColorScheme{id:input.id,surface:input.surface,color_scheme:input.color_scheme}
            }
            StepInput::SurfaceRecreate(input)=>{
                validate_surface(&input.surface, &mut requirements)?;
                require(&mut requirements,"surface.recreate");
                Step::SurfaceRecreate{id:input.id,surface:input.surface}
            }
            StepInput::SurfaceCloseRequest(input) => {
                validate_surface(&input.surface, &mut requirements)?;
                Step::SurfaceCloseRequest { id: input.id, surface: input.surface }
            }
            StepInput::MonitorsSet(input) => {
                validate_monitors(&input.monitors)?;
                require(&mut requirements, "surface.multiple");
                Step::MonitorsSet { id: input.id, monitors: input.monitors }
            }
            StepInput::PopupDone(input) => {
                validate_surface(&input.surface, &mut requirements)?;
                require(&mut requirements, "surface.multiple");
                Step::PopupDone { id: input.id, surface: input.surface }
            }
            StepInput::SetBackgroundBlurSupported(input) => {
                Step::SetBackgroundBlurSupported { id: input.id, supported: input.supported }
            }
            StepInput::SetBlurShapesSupported(input) => {
                Step::SetBlurShapesSupported { id: input.id, supported: input.supported }
            }
            StepInput::Wheel(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                if [input.delta.x, input.delta.y].into_iter().any(|v| !v.is_finite() || !(v as f32).is_finite()) {
                    return Err(invalid("wheel delta exceeds native finite coordinate range"));
                }
                if let PointerLocation::Position { x, y, .. } = &location
                    && (!(*x as f32).is_finite() || !(*y as f32).is_finite())
                {
                    return Err(invalid("wheel position exceeds native finite coordinate range"));
                }
                require(&mut requirements, "input.wheel");
                Step::Wheel { id:input.id, location, delta:input.delta, phase:input.phase }
            }
            StepInput::DragEnter(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                Step::DragEnter { id: input.id, location, paths: input.paths }
            }
            StepInput::DragMove(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                Step::DragMove { id: input.id, location }
            }
            StepInput::DragLeave(input) => {
                validate_surface(&input.surface, &mut requirements)?;
                Step::DragLeave { id: input.id, surface: input.surface }
            }
            StepInput::DragDrop(input) => {
                let location = pointer_location(input.target, input.surface, input.position, &mut requirements)?;
                Step::DragDrop { id: input.id, location, paths: input.paths, action: input.action }
            }
            StepInput::LifecycleReload(input) => {
                if let Some(bundle) = &input.bundle && bundle.is_empty() {
                    return Err(invalid("lifecycle.reload bundle must be a non-empty path"));
                }
                require(&mut requirements, "lifecycle.reload");
                Step::LifecycleReload { id: input.id, bundle: input.bundle, expect: input.expect }
            }
            unsupported => {
                let operation = match unsupported {
                    StepInput::PointerDrag => "pointer.drag",
                    StepInput::ImePreedit => "ime.preedit",
                    StepInput::ImeCommit => "ime.commit",
                    StepInput::ImeCancel => "ime.cancel",
                    StepInput::WaitUntil => "wait.until",
                    StepInput::CaptureSequence => "capture.sequence",
                    StepInput::Settle(_) | StepInput::Capture(_)
                    | StepInput::PointerMove(_) | StepInput::PointerClick(_)
                    | StepInput::PointerDown(_) | StepInput::PointerUp(_) | StepInput::PointerCancel(_)
                    | StepInput::Wheel(_) | StepInput::DragEnter(_) | StepInput::DragMove(_) | StepInput::DragLeave(_) | StepInput::DragDrop(_)
                    | StepInput::LifecycleReload(_)
                    | StepInput::MonitorsSet(_) | StepInput::PopupDone(_) | StepInput::SetBackgroundBlurSupported(_)
                    | StepInput::SetBlurShapesSupported(_)
                    | StepInput::KeyPress(_) | StepInput::TextCommit(_)
                    | StepInput::Assert(_) | StepInput::ClockAdvance(_) | StepInput::ServiceEmit(_)
                    | StepInput::SurfaceResize(_) | StepInput::SurfaceScale(_) | StepInput::SurfaceRecreate(_) | StepInput::SurfaceCloseRequest(_) | StepInput::SurfaceColorScheme(_) => unreachable!(),
                };
                return Err(unsupported_capability(format!("operation {operation} is unavailable")));
            }
        };
        steps.push(step);
    }
    let mut step_ids = BTreeSet::new();
    let mut capture_ids = BTreeSet::new();
    for step in &steps {
        if !safe_id(step.id()) || !step_ids.insert(step.id()) {
            return Err(invalid("step id must be unique and match [a-z0-9][a-z0-9._-]*"));
        }
        if let Step::Capture { capture_id, surface, .. } = step
            && !capture_ids.insert((surface.as_str(), capture_id.as_str())) {
            return Err(invalid("captureId must be unique on each surface"));
        }
    }
    if needs_pixels && !requirements.contains("pixels") {
        requirements.insert("pixels".to_owned());
    }
    if needs_virtual_time && !requirements.contains("virtual-time") {
        requirements.insert("virtual-time".to_owned());
    }
    if !virtual_profile && requirements.contains("virtual-time") {
        return Err(unsupported_capability("virtual-time is unavailable in a wall-clock profile"));
    }
    for capability in &requirements {
        if !available.contains(&capability.as_str()) {
            return Err(unsupported_capability(format!("required capability {capability} is unavailable")));
        }
    }
    Ok(Scenario { id: input.id, steps, required_capabilities: requirements.into_iter().collect() })
}

fn require(requirements: &mut BTreeSet<String>, capability: &str) {
    if !requirements.contains(capability) {
        requirements.insert(capability.to_owned());
    }
}

fn validate_surface(surface: &str, requirements: &mut BTreeSet<String>) -> Result<(), Error> {
    if !safe_surface_name(surface) {
        return Err(invalid("surface must match [a-zA-Z0-9][a-zA-Z0-9._-]* and contain at most 128 bytes"));
    }
    if surface != "main" { require(requirements, "surface.multiple"); }
    Ok(())
}

fn validate_monitors(monitors: &[Monitor]) -> Result<(), Error> {
    if monitors.len() > 32 { return Err(invalid("monitors.set accepts at most 32 outputs")); }
    let mut ids = BTreeSet::new();
    for monitor in monitors {
        let (width, height) = (monitor.width, monitor.height);
        if monitor.id.is_empty() || monitor.id.len() > 128 || !ids.insert(&monitor.id)
            || monitor.name.trim().is_empty() || monitor.name.len() > 128
            || ![monitor.x, monitor.y].into_iter().all(|value| value.abs() <= f64::from(i32::MAX))
            || !(1.0..=16384.0).contains(&width) || !(1.0..=16384.0).contains(&height)
            || monitor.logical_width.is_some_and(|value| !(1.0..=16384.0).contains(&value))
            || monitor.logical_height.is_some_and(|value| !(1.0..=16384.0).contains(&value))
            || !(monitor.scale > 0.0 && monitor.scale <= 8.0)
            || (width * height) > super::profile::MAX_PHYSICAL_PIXELS as f64
            || monitor.refresh_rate_milli_hz.is_some_and(|rate| !(1..=1_000_000).contains(&rate))
        {
            return Err(invalid("monitors.set requires unique bounded output IDs and valid name, geometry, scale and refresh rate"));
        }
    }
    Ok(())
}

fn target(input: TargetInput, requirements: &mut BTreeSet<String>) -> Result<Target, Error> {
    let selector = match (input.test_id, input.role, input.name) {
        (Some(test_id), None, None) => {
            require(requirements, "selectors.test-id");
            Selector::TestId(test_id)
        }
        (None, Some(role), Some(name)) => {
            require(requirements, "selectors.semantic");
            Selector::Semantic { role, name }
        }
        _ => return Err(invalid("target requires exactly testId or both role and name")),
    };
    validate_surface(&input.surface, requirements)?;
    Ok(Target { surface: input.surface, selector })
}

fn pointer_location(
    target_input: Option<TargetInput>,
    surface: Option<String>,
    position: Option<PositionInput>,
    requirements: &mut BTreeSet<String>,
) -> Result<PointerLocation, Error> {
    match (target_input, surface, position) {
        (Some(input), None, None) => Ok(PointerLocation::Target(target(input, requirements)?)),
        (None, Some(surface), Some(position)) => {
            if !position.x.is_finite() || !position.y.is_finite() {
                return Err(invalid("pointer position coordinates must be finite numbers"));
            }
            validate_surface(&surface, requirements)?;
            Ok(PointerLocation::Position { surface, x: position.x, y: position.y })
        }
        _ => Err(invalid("pointer action requires exactly target or surface plus position")),
    }
}

pub(super) fn safe_id(value: &str) -> bool {
    if value.len() > 128 { return false; }
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(super) fn safe_surface_name(value: &str) -> bool {
    crate::shell::valid_name(value)
}

fn invalid(message: impl Into<String>) -> Error { Error::new("E_SCHEMA", 2, message) }
fn unsupported_capability(message: impl Into<String>) -> Error {
    Error::new("E_UNSUPPORTED_CAPABILITY", 2, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn declaration(steps: Value) -> Value {
        json!({"schemaVersion":1,"id":"test","requiredCapabilities":[],"steps":steps})
    }
    fn check(input: &Value, available: &[&str], virtual_profile: bool) -> Result<Scenario, Error> {
        parse(&serde_json::to_vec(input).unwrap(), available, virtual_profile)
    }
    fn schema_error(input: &Value) {
        let error = check(input, &["pixels"], false).unwrap_err();
        assert_eq!((error.code, error.exit_code), ("E_SCHEMA", 2), "{error}");
    }

    #[test]
    fn capability_inference_virtual_time_named_surfaces_and_future_ops() {
        // Capture infers pixels; transparent capture works with RUN_CAPABILITIES.
        let mut cap = declaration(json!([{"id":"shot","op":"capture","captureId":"shot"}]));
        assert_eq!(check(&cap, &[], false).unwrap_err().code, "E_UNSUPPORTED_CAPABILITY");
        cap["requiredCapabilities"] = json!(["pixels", "capture.transparent"]);
        assert_eq!(check(&cap, super::super::RUN_CAPABILITIES, false).unwrap().required_capabilities, ["capture.transparent", "pixels"]);

        // Virtual-time cannot be omitted for timestamps, clock.advance, or virtual profiles.
        let timed = declaration(json!([{"id":"shot","op":"capture","captureId":"shot","requiredFrameTimeUs":0}]));
        assert_eq!(check(&timed, &["pixels", "virtual-time"], false).unwrap_err().code, "E_UNSUPPORTED_CAPABILITY");
        assert_eq!(check(&timed, &["pixels", "virtual-time"], true).unwrap().required_capabilities, ["pixels", "virtual-time"]);
        let advance = declaration(json!([{"id":"adv","op":"clock.advance","byMs":0}]));
        assert_eq!(check(&advance, &["virtual-time"], false).unwrap_err().code, "E_UNSUPPORTED_CAPABILITY");
        assert!(check(&advance, &["virtual-time"], true).is_ok());

        // Each interaction infers its exact required capabilities and rejects omission.
        for (step, required) in [
            (json!({"id":"a","op":"pointer.click","target":{"surface":"main","testId":"b"},"button":"primary"}), vec!["input.pointer", "selectors.test-id"]),
            (json!({"id":"a","op":"pointer.cancel","target":{"surface":"main","role":"button","name":"Go"}}), vec!["input.pointer", "selectors.semantic"]),
            (json!({"id":"a","op":"wheel","target":{"surface":"main","testId":"l"},"delta":{"x":0,"y":1,"unit":"pixels"}}), vec!["input.wheel", "selectors.test-id"]),
            (json!({"id":"a","op":"key.press","surface":"main","key":"Enter"}), vec!["input.keyboard"]),
            (json!({"id":"a","op":"text.commit","surface":"main","text":"hi"}), vec!["input.text"]),
            (json!({"id":"a","op":"assert","target":{"surface":"main","testId":"b"},"check":{"property":"role","equals":"button"}}), vec!["selectors.semantic", "selectors.test-id", "tree.inspect"]),
            (json!({"id":"a","op":"assert","serviceCall":{"service":"assets","method":"readTextAsset","count":1}}), vec!["services.fixtures"]),
            (json!({"id":"a","op":"surface.recreate","surface":"main"}), vec!["surface.recreate"]),
            (json!({"id":"a","op":"popupDone","surface":"popup"}), vec!["surface.multiple"]),
        ] {
            let input = declaration(json!([step]));
            assert_eq!(check(&input, &required, false).unwrap().required_capabilities, required, "{input}");
            for omitted in &required {
                let avail: Vec<_> = required.iter().copied().filter(|c| c != omitted).collect();
                assert_eq!(check(&input, &avail, false).unwrap_err().code, "E_UNSUPPORTED_CAPABILITY", "{input}");
            }
        }

        // Future operations fail preflight even when undeclared.
        for op in ["pointer.drag", "ime.preedit", "ime.commit", "ime.cancel", "wait.until", "capture.sequence"] {
            let err = check(&declaration(json!([{"id":"f","op":op,"target":{"surface":"main","testId":"x"}}])), &["pixels", "virtual-time", "input.pointer"], true).unwrap_err();
            assert_eq!((err.code, err.exit_code), ("E_UNSUPPORTED_CAPABILITY", 2), "{op}");
        }
    }

    #[test]
    fn interaction_payloads_and_schema_rejections() {
        let scenario = check(&declaration(json!([
            {"id":"down","op":"pointer.down","target":{"surface":"main","testId":"s"},"button":"primary","pointer":{"id":"18446744073709551615","kind":"pen","primary":false}},
            {"id":"wheel","op":"wheel","surface":"main","position":{"x":0,"y":60},"delta":{"x":-1.5,"y":0,"unit":"lines"}},
            {"id":"char","op":"key.press","surface":"main","key":{"character":"é"},"modifiers":["Shift","Control"]},
            {"id":"named","op":"key.press","surface":"main","key":"PageDown"},
            {"id":"val","op":"assert","target":{"surface":"main","testId":"ed"},"check":{"property":"value","equals":"v"}}
        ])), &["input.pointer", "input.wheel", "input.keyboard", "selectors.test-id", "tree.inspect"], false).unwrap();
        let Step::PointerDown { pointer, .. } = &scenario.steps[0] else { panic!("expected down") };
        assert_eq!((pointer.id, pointer.kind, pointer.primary), (u64::MAX, PointerKind::Pen, false));
        let Step::Wheel { delta, phase, .. } = &scenario.steps[1] else { panic!("expected wheel") };
        assert_eq!((delta.x, delta.unit, *phase), (-1.5, WheelUnit::Lines, WheelPhase::Discrete));
        assert!(matches!(&scenario.steps[2], Step::KeyPress { key: Key::Character(c), .. } if c == "é"));
        assert!(matches!(&scenario.steps[4], Step::Assert { check: Check::Value(v), .. } if v == "v"));

        // Schema rejections: bad types, mutual exclusivity, f32 overflow, empty char key, bad pointer id, duplicate JSON keys.
        for bad in [
            json!({"id":"r","op":"settle","timeoutMs":0}),
            json!({"id":"r","op":"settle","timeoutMs":null}),
            json!({"id":"w","op":"wheel","target":{"surface":"main","testId":"a"},"position":{"x":0,"y":0},"delta":{"x":0,"y":1,"unit":"pixels"}}),
            json!({"id":"w","op":"wheel","surface":"main","position":{"x":1e100,"y":0},"delta":{"x":0,"y":1,"unit":"pixels"}}),
            json!({"id":"p","op":"pointer.down","surface":"main","position":{"x":0,"y":0},"button":"primary","pointer":{"id":"18446744073709551616","kind":"mouse"}}),
            json!({"id":"k","op":"key.press","surface":"main","key":{"character":""}}),
            json!({"id":"a","op":"assert","serviceCall":{"service":"assets","method":"m","count":1},"target":{"surface":"main","testId":"a"}}),
            json!({"id":"a","op":"assert","target":{"surface":"main","testId":"a"},"check":{"property":"exists","equals":"true"}}),
            json!({"id":"c","op":"capture","captureId":"x","allowedPendingAssets":["a","a"]}),
            json!({"id":"s","op":"surface.scale","surface":"main","scale":9}),
        ] { schema_error(&declaration(json!([bad]))); }
        let dup = br#"{"schemaVersion":1,"id":"t","requiredCapabilities":[],"steps":[{"id":"a","id":"b","op":"settle"}]}"#;
        assert_eq!(parse(dup, &[], false).unwrap_err().code, "E_SCHEMA");
    }

    #[test]
    fn path_ids_duplicates_and_inclusive_byte_limit() {
        for id in ["", ".", "..", "../escape", "/abs", "a\\b", "Upper", "a\0b"] {
            schema_error(&declaration(json!([{"id":id,"op":"settle"}])));
            schema_error(&declaration(json!([{"id":"shot","op":"capture","captureId":id}])));
        }
        schema_error(&declaration(json!([{"id":"same","op":"settle"}, {"id":"same","op":"capture","captureId":"shot"}])));
        schema_error(&declaration(json!([{"id":"a","op":"capture","captureId":"same"}, {"id":"b","op":"capture","captureId":"same"}])));

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mk = |bytes: &[u8]| {
            let p = std::env::temp_dir().join(format!("zgui-scenario-{}-{}.json", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::write(&p, bytes).unwrap();
            p
        };
        let mut bytes = br#"{"schemaVersion":1,"id":"exact","requiredCapabilities":[],"steps":[]}"#.to_vec();
        bytes.resize(MAX_INPUT_BYTES as usize, b' ');
        let ok_path = mk(&bytes);
        let loaded = load(&ok_path, &[], false).unwrap();
        let _ = std::fs::remove_file(&ok_path);
        assert_eq!((loaded.original.len(), loaded.digest), (MAX_INPUT_BYTES as usize, digest(&bytes)));

        bytes.push(b' ');
        let big_path = mk(&bytes);
        let err = load(&big_path, &[], false).unwrap_err();
        let _ = std::fs::remove_file(&big_path);
        assert_eq!((err.code, err.exit_code), ("E_SCHEMA", 2));
    }
}

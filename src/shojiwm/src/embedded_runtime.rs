use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::CStr,
    os::unix::fs::FileTypeExt,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

thread_local! {
    static RUNTIME_CURRENT_DIR: RefCell<PathBuf> = RefCell::new(
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    );
}

#[cfg(test)]
thread_local! {
    static TEST_RUNTIME_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

#[cfg(test)]
struct TestRuntimeDir(PathBuf);

#[cfg(test)]
impl TestRuntimeDir {
    fn new(bridge_id: u32) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path =
            std::env::temp_dir().join(format!("shoji-test-{}-{bridge_id}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        TEST_RUNTIME_DIR.with(|dir| *dir.borrow_mut() = Some(path.clone()));
        Ok(Self(path))
    }
}

#[cfg(test)]
impl Drop for TestRuntimeDir {
    fn drop(&mut self) {
        TEST_RUNTIME_DIR.with(|dir| *dir.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

use rustyscript::{
    Module, Runtime, RuntimeOptions,
    deno_core::{
        GarbageCollected, ModuleSource, ModuleSourceCode, ModuleSpecifier, OpState,
        error::ModuleLoaderError, extension, op2, v8,
    },
    json_args,
    module_loader::ImportProvider,
};
use serde::{Deserialize, Serialize};

use crate::process_run::{ShojiProcessRun, op_shoji_process_run};
use shojiwm_lib::runtime_input::RuntimeInputDeviceSnapshot;
use shojiwm_lib::ssd::{
    BackgroundEffectConfig, CompiledEffect, DecorationNode, EffectInput, EffectStage,
    OpaqueRegionPolicy, ShaderStage, SurfacePolicy, WindowEffectConfig,
    bridge::{WireCompiledEffect, WireDecorationNode, WireWindowEffectConfig},
    window_model::{
        GestureSwipeEventSnapshot, ManagedWindowRectSnapshot, ManagedWindowState,
        PointerMoveEventSnapshot, TransformOrigin, WaylandLayerSnapshot, WaylandOutputSnapshot,
        WaylandPopupSnapshot, WaylandWindowSnapshot, WindowMoveEventSnapshot,
        WindowResizeEventSnapshot, WindowTransform,
    },
};

/// Composition requests cross the CppGC bridge as V8 values instead of JSON
/// frames. Ownership moves into the request envelope, so large snapshots are
/// converted exactly once on the runtime thread.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NativeCompositionRequest {
    Evaluate {
        #[serde(rename = "requestId")]
        request_id: u64,
        snapshot: WaylandWindowSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState")]
        display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
        #[serde(rename = "inputState")]
        input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    },
    EvaluatePreview {
        #[serde(rename = "requestId")]
        request_id: u64,
        snapshot: WaylandWindowSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState")]
        display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
        #[serde(rename = "inputState")]
        input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    },
    EvaluateCached {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "windowId")]
        window_id: String,
        /// Absent, not `null`, without one (a closing window): the runtime tells the two apart.
        #[serde(skip_serializing_if = "Option::is_none")]
        snapshot: Option<WaylandWindowSnapshot>,
        #[serde(rename = "forceFullReevaluation")]
        force_full_reevaluation: bool,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState")]
        display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
        #[serde(rename = "inputState")]
        input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    },
}

/// Effect requests use the same CppGC request envelope as composition
/// requests. The snapshots cross V8 once through serde_v8; no JSON frame is
/// created or parsed on either side.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NativeEffectRequest {
    GetEffectConfig {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "displayState")]
        display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
        #[serde(rename = "inputState")]
        input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    },
    EvaluateLayerEffects {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "outputName")]
        output_name: String,
        layers: Vec<WaylandLayerSnapshot>,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState")]
        display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
        #[serde(rename = "inputState")]
        input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    },
    EvaluatePopupEffects {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "outputName")]
        output_name: String,
        popups: Vec<WaylandPopupSnapshot>,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState")]
        display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
        #[serde(rename = "inputState")]
        input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    },
}

/// High-frequency pointer, gesture, move and resize events cross the CppGC
/// bridge as V8 values. This avoids allocating and parsing JSON frames while
/// retaining the existing TypeScript event shapes.
///
/// `display_state` and `input_state` are omitted when they have not changed
/// since the runtime last received them; the runtime keeps the previous copy.
/// Absence is the reuse signal, matching the cached and scheduler fast paths.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NativeInteractionRequest {
    PointerMove {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: PointerMoveEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    PointerMoveAsync {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: PointerMoveEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    GestureSwipe {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: GestureSwipeEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    GestureSwipeAsync {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: GestureSwipeEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    GesturePinch {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: shojiwm_lib::ssd::GesturePinchEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    PointerRegion {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: shojiwm_lib::runtime_pointer_region::PointerRegionEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    InputGrab {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "grabId")]
        grab_id: u64,
        event: shojiwm_lib::runtime_input_grab::InputGrabEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    Dnd {
        #[serde(rename = "requestId")]
        request_id: u64,
        event: shojiwm_lib::dnd::DndEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    WindowMove {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "windowId")]
        window_id: String,
        event: WindowMoveEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
    WindowResize {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "windowId")]
        window_id: String,
        event: WindowResizeEventSnapshot,
        #[serde(rename = "nowMs")]
        now_ms: u64,
        #[serde(rename = "displayState", skip_serializing_if = "Option::is_none")]
        display_state: Option<std::collections::BTreeMap<String, WaylandOutputSnapshot>>,
        #[serde(rename = "inputState", skip_serializing_if = "Option::is_none")]
        input_state: Option<std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>>,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSchedulerRequest {
    pub request_id: u64,
    pub kind: &'static str,
    /// Fractional: frame-driven ticks carry a presentation time between whole
    /// milliseconds, and truncating it would step 8, 8, 9 ms at 120 Hz.
    pub now_ms: f64,
    /// The output whose frame this tick is for; absent for a wall-clock
    /// timer tick (see `SchedulerTickRequest`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub frame_outputs: Vec<String>,
    pub display_state: std::collections::BTreeMap<String, WaylandOutputSnapshot>,
    pub input_state: std::collections::BTreeMap<String, RuntimeInputDeviceSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyboard_layout: Option<shojiwm_lib::keyboard_layout::KeyboardLayoutSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lid_switch: Option<shojiwm_lib::lid_switch::LidSwitchSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_state: Option<shojiwm_lib::power::PowerStateSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpus: Option<Vec<shojiwm_lib::gpu::GpuSnapshot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<shojiwm_lib::power::ResumeSnapshot>,
    /// Picks for `COMPOSITOR.portal.onSourcePick`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source_picks: Vec<shojiwm_lib::source_pick::SourcePickRequestSnapshot>,
    /// Ids of picks the app stopped waiting for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source_pick_cancellations: Vec<u64>,
    pub keyboard_focus: Option<shojiwm_lib::keyboard_focus::KeyboardFocusSnapshot>,
}

enum BridgeRequest {
    Json(String),
    Composition(NativeCompositionRequest),
    Effect(NativeEffectRequest),
    Interaction(NativeInteractionRequest),
    Scheduler(NativeSchedulerRequest),
    CachedFast {
        request_id: u64,
        window_id: String,
        force_full_reevaluation: bool,
        now_ms: u64,
    },
    SchedulerFast {
        request_id: u64,
        now_ms: f64,
        output: Option<String>,
        frame_outputs: Vec<String>,
    },
}

pub use shojiwm_lib::runtime_api::CompositionPatch as NativeCompositionPatch;

// boxing left as a follow-up (see CompositionPatch)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum NativeCompositionUpdate {
    Full {
        window_id: String,
        node: DecorationNode,
    },
    Patches {
        window_id: String,
        patches: Vec<NativeCompositionPatch>,
    },
}

#[derive(Debug, Clone)]
pub struct NativeLayerEffectAssignment {
    pub layer_id: String,
    pub effects: Option<WindowEffectConfig>,
}

#[derive(Debug, Clone)]
pub struct NativePopupEffectAssignment {
    pub popup_id: String,
    pub effects: Option<WindowEffectConfig>,
    pub surface_policy: Option<SurfacePolicy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeEffectUpdateKind {
    Background,
    Window,
    Layers,
    Popups,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeEffectTargetKind {
    Background,
    Window,
    Layer,
    Popup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeEffectSlotKind {
    Background,
    Behind,
    BehindRootSurface,
    InFront,
    Replace,
    ReplaceSubsurfaces,
    BehindSubsurfaces,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum NativeEffectShaderPathSegment {
    Input,
    Pipeline { index: usize },
    Texture { name: String },
}

#[derive(Debug, Clone)]
struct NativeEffectUniformPatch {
    target_kind: NativeEffectTargetKind,
    target_id: String,
    effect_slot: NativeEffectSlotKind,
    shader_path: Vec<NativeEffectShaderPathSegment>,
    name: String,
    value: shojiwm_lib::ssd::ShaderUniformValue,
}

#[derive(Debug, Clone)]
pub(super) struct NativeEffectUniformPatchBatch {
    kind: NativeEffectUpdateKind,
    target_ids: Vec<String>,
    patches: Vec<NativeEffectUniformPatch>,
}

// boxing left as a follow-up (see CompositionPatch)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum NativeEffectUpdate {
    Background(Option<BackgroundEffectConfig>),
    Window {
        window_id: String,
        effects: Option<WindowEffectConfig>,
    },
    Layers(Vec<NativeLayerEffectAssignment>),
    Popups(Vec<NativePopupEffectAssignment>),
    UniformPatches(NativeEffectUniformPatchBatch),
}

#[derive(Debug, Clone)]
pub struct ResolvedNativeEffectUpdate {
    pub update: NativeEffectUpdate,
    pub uniform_only: bool,
}

#[derive(Debug)]
pub struct NativeSchedulerResponse {
    pub request_id: u64,
    pub dirty: bool,
    pub runtime_dirty: bool,
    pub dirty_window_ids: Vec<String>,
    pub dirty_managed_window_ids: Vec<String>,
    pub dirty_window_node_ids: HashMap<String, Vec<String>>,
    pub dirty_layer_ids: Vec<String>,
    pub dirty_layer_node_ids: HashMap<String, Vec<String>>,
    pub next_poll_in_ms: Option<u64>,
}

#[derive(Debug)]
pub struct NativeCachedResponse {
    pub request_id: u64,
    pub transform: WindowTransform,
    pub managed_window: ManagedWindowState,
    pub dirty_node_ids: Vec<String>,
    pub managed_window_only: bool,
    pub next_poll_in_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeInteractionKind {
    PointerMove,
    PointerMoveAsync,
    GestureSwipe,
    GestureSwipeAsync,
    GesturePinch,
    PointerRegion,
    InputGrab,
    Dnd,
    WindowMove,
    WindowResize,
}

impl NativeInteractionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PointerMove => "pointerMove",
            Self::PointerMoveAsync => "pointerMoveAsync",
            Self::GestureSwipe => "gestureSwipe",
            Self::GestureSwipeAsync => "gestureSwipeAsync",
            Self::GesturePinch => "gesturePinch",
            Self::PointerRegion => "pointerRegion",
            Self::InputGrab => "inputGrab",
            Self::Dnd => "dnd",
            Self::WindowMove => "windowMove",
            Self::WindowResize => "windowResize",
        }
    }
}

#[derive(Debug)]
pub struct NativeInteractionResponse {
    pub request_id: u64,
    pub kind: NativeInteractionKind,
    pub invoked: bool,
    pub consumed: bool,
    pub dirty: bool,
    pub dirty_window_ids: Vec<String>,
    pub dirty_managed_window_ids: Vec<String>,
    pub dirty_window_node_ids: HashMap<String, Vec<String>>,
    pub dirty_layer_node_ids: HashMap<String, Vec<String>>,
    pub actions: Vec<shojiwm_lib::ssd::RuntimeWindowAction>,
    pub next_poll_in_ms: Option<u64>,
}

#[derive(Debug)]
pub enum EmbeddedRuntimeResponse {
    Json(Vec<u8>),
    Scheduler(NativeSchedulerResponse),
    Cached(NativeCachedResponse),
    Interaction(NativeInteractionResponse),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireNativeInteractionResponse {
    request_id: u64,
    kind: String,
    invoked: bool,
    #[serde(default)]
    consumed: bool,
    dirty: bool,
    dirty_window_ids: Vec<String>,
    #[serde(default)]
    dirty_managed_window_ids: Vec<String>,
    #[serde(default)]
    dirty_window_node_ids: HashMap<String, Vec<String>>,
    #[serde(default)]
    dirty_layer_node_ids: HashMap<String, Vec<String>>,
    actions: Vec<shojiwm_lib::ssd::RuntimeWindowAction>,
    next_poll_in_ms: Option<u64>,
}

impl NativeCompositionUpdate {
    pub fn window_id(&self) -> &str {
        match self {
            Self::Full { window_id, .. } | Self::Patches { window_id, .. } => window_id,
        }
    }
}

// wire counterpart of NativeCompositionUpdate; same rationale
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum WireNativeCompositionUpdate {
    Full {
        #[serde(rename = "windowId")]
        window_id: String,
        tree: WireDecorationNode,
    },
    Patches {
        #[serde(rename = "windowId")]
        window_id: String,
        patches: Vec<WireNativeCompositionPatch>,
    },
}

// wire counterpart of NativeEffectUpdate; same rationale
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum WireNativeEffectUpdate {
    Background {
        effect: Option<WireCompiledEffect>,
    },
    Window {
        #[serde(rename = "windowId")]
        window_id: String,
        effects: Option<WireWindowEffectConfig>,
    },
    Layers {
        assignments: Vec<WireNativeLayerEffectAssignment>,
    },
    Popups {
        assignments: Vec<WireNativePopupEffectAssignment>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireNativeLayerEffectAssignment {
    layer_id: String,
    effects: Option<WireWindowEffectConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireNativePopupEffectAssignment {
    popup_id: String,
    effects: Option<WireWindowEffectConfig>,
    surface_policy: Option<WireNativeSurfacePolicy>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireNativeSurfacePolicy {
    opaque_region: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireNativeCompositionPatch {
    node_id: String,
    node: WireDecorationNode,
    /// `node` is sent without children; the compositor's node keeps its own.
    #[serde(default)]
    keep_children: bool,
}

#[op2]
#[serde]
fn op_shoji_environment() -> HashMap<String, String> {
    let environment = std::env::vars().collect();
    #[cfg(test)]
    let environment = {
        let mut environment: HashMap<String, String> = environment;
        TEST_RUNTIME_DIR.with(|dir| {
            let dir = dir.borrow();
            let dir = dir
                .as_ref()
                .expect("test runtime must isolate its IPC environment");
            environment.insert("XDG_RUNTIME_DIR".into(), dir.to_string_lossy().into_owned());
            environment.insert("WAYLAND_DISPLAY".into(), "test".into());
            environment.remove("SHOJI_RUNTIME_WAKE_PID");
        });
        environment
    };
    environment
}

#[op2]
#[string]
fn op_shoji_current_dir() -> String {
    RUNTIME_CURRENT_DIR.with(|path| path.borrow().to_string_lossy().into_owned())
}

#[op2(fast)]
fn op_shoji_path_exists(#[string] path: &str) -> bool {
    std::path::Path::new(path).exists()
}

#[op2(fast)]
fn op_shoji_remove_unix_socket(#[string] path: &str) -> Result<bool, std::io::Error> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to remove a non-socket IPC path",
        ));
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

#[op2(fast)]
fn op_shoji_process_id() -> u32 {
    std::process::id()
}

/// Bind the IPC socket.
///
/// The TS side used `Deno.listen`, which needed RustyScript's `web` feature and
/// so dragged in deno_net -> deno_tls -> rustls/ring/reqwest/quinn, and handed
/// configs outbound network access they have no use for. Line framing lives
/// here too, so the TS side needs no TextDecoder/TextEncoder either.
#[op2]
#[cppgc]
fn op_shoji_ipc_listen(#[string] path: &str) -> Result<ShojiIpcListener, std::io::Error> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    let inner = Arc::new(IpcListenerInner {
        listener: tokio::sync::Mutex::new(Some(tokio::net::UnixListener::from_std(listener)?)),
        cancel: tokio::sync::Notify::new(),
        closed: AtomicBool::new(false),
    });
    Ok(ShojiIpcListener { inner })
}

/// Host the TS side wakes when it changed state on its own (IPC requests).
/// Process-wide because the op has no other way to reach it; every isolate of
/// a session talks to the same compositor.
static WAKE_HOST: Mutex<Option<shojiwm_lib::runtime_api::RuntimeHost>> = Mutex::new(None);

pub fn set_wake_host(host: shojiwm_lib::runtime_api::RuntimeHost) {
    if let Ok(mut slot) = WAKE_HOST.lock() {
        *slot = Some(host);
    }
}

fn decode_overlay_effect(effect: WireCompiledEffect) -> std::io::Result<CompiledEffect> {
    shojiwm_lib::ssd::bridge::decode_overlay_effect(effect)
        .map_err(|error| std::io::Error::other(error.to_string()))
}

#[op2(fast)]
fn op_shoji_wake_compositor() {
    if let Ok(slot) = WAKE_HOST.lock()
        && let Some(host) = slot.as_ref()
    {
        host.wake();
    }
}

/// `COMPOSITOR.output.setPower`: sent to the compositor like any other host side effect, so
/// it works from key bindings, IPC handlers and timers alike. `output` is empty for "every
/// output".
#[op2(fast)]
fn op_shoji_output_power(
    #[string] mode: &str,
    #[string] output: &str,
    wake_on_input: bool,
) -> Result<(), std::io::Error> {
    use shojiwm_lib::output_power::{OutputPowerMode, RuntimeOutputPowerRequest};
    let mode = OutputPowerMode::parse(mode).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unknown output power mode `{mode}`; expected on, off or toggle"),
        )
    })?;
    if let Ok(slot) = WAKE_HOST.lock()
        && let Some(host) = slot.as_ref()
    {
        host.send(shojiwm_lib::runtime_api::HostMessage::OutputPower(
            RuntimeOutputPowerRequest {
                mode,
                output: (!output.is_empty()).then(|| output.to_string()),
                wake_on_input,
            },
        ));
    }
    Ok(())
}

/// `COMPOSITOR.output.create` / `resize` / `remove`. The SDK picks the name
/// and checks the size; a `scale` of 0 is none.
#[op2(fast)]
fn op_shoji_headless_output(
    #[string] action: &str,
    #[string] name: &str,
    width: i32,
    height: i32,
    scale: f64,
) -> Result<(), std::io::Error> {
    use shojiwm_lib::headless_output::RuntimeHeadlessOutputRequest;
    let name = name.to_string();
    let request = match action {
        "create" => RuntimeHeadlessOutputRequest::Create {
            name,
            width,
            height,
            scale: (scale > 0.0).then_some(scale),
        },
        "resize" => RuntimeHeadlessOutputRequest::Resize {
            name,
            width,
            height,
        },
        "remove" => RuntimeHeadlessOutputRequest::Remove { name },
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("unknown headless output action `{action}`"),
            ));
        }
    };
    if let Ok(slot) = WAKE_HOST.lock()
        && let Some(host) = slot.as_ref()
    {
        host.send(shojiwm_lib::runtime_api::HostMessage::HeadlessOutput(
            request,
        ));
    }
    Ok(())
}

/// `COMPOSITOR.output.setClearColor`, premultiplied RGBA in 0..1.
#[op2(fast)]
fn op_shoji_clear_color(state: &mut OpState, r: f64, g: f64, b: f64, a: f64) {
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::ClearColor([
            r as f32, g as f32, b as f32, a as f32,
        ]));
    }
}

/// `COMPOSITOR.input.grab`: start (`active`) or end the config's input grab. Sent like
/// any other host side effect, so a key binding that opens a grab has it in place before
/// the next input event.
#[op2(fast)]
fn op_shoji_input_grab(id: u32, active: bool) {
    if let Ok(slot) = WAKE_HOST.lock()
        && let Some(host) = slot.as_ref()
    {
        host.send(shojiwm_lib::runtime_api::HostMessage::InputGrab(
            shojiwm_lib::runtime_input_grab::RuntimeInputGrabUpdate {
                id: u64::from(id),
                active,
            },
        ));
    }
}

/// The runtime's schedule (`RuntimeSchedule`), published whenever it changes.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireRuntimeSchedule {
    output_due_ms: HashMap<String, f64>,
    timer_due_ms: Option<f64>,
}

type PublishedSchedule = Arc<Mutex<PublishedHostState>>;

/// What the runtime published for the compositor during a request (see
/// `EmbeddedRuntime::take_published_state`).
#[derive(Default)]
struct PublishedHostState {
    schedule: Option<shojiwm_lib::runtime_api::RuntimeSchedule>,
    frame_pacing: Option<shojiwm_lib::frame_pacing::FramePacingConfig>,
    output_compositions:
        Option<HashMap<String, shojiwm_lib::backend::composition::OutputComposition>>,
    background_effect: Option<Option<BackgroundEffectConfig>>,
}

struct BridgeRegistration {
    overlay_owner: Arc<AtomicBool>,
    requests: tokio::sync::mpsc::UnboundedReceiver<BridgeRequest>,
    responses: Sender<EmbeddedRuntimeResponse>,
    composition_updates: Arc<Mutex<HashMap<u64, NativeCompositionUpdate>>>,
    effect_updates: Arc<Mutex<HashMap<u64, NativeEffectUpdate>>>,
    effect_uniform_patch_count: Arc<AtomicU32>,
    schedule: PublishedSchedule,
}

static NEXT_BRIDGE_ID: AtomicU32 = AtomicU32::new(1);
static BRIDGE_REGISTRATIONS: OnceLock<Mutex<HashMap<u32, BridgeRegistration>>> = OnceLock::new();

fn bridge_registrations() -> &'static Mutex<HashMap<u32, BridgeRegistration>> {
    BRIDGE_REGISTRATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct IpcListenerInner {
    // Option so close can drop the fd instead of waiting for a cppgc
    // finalizer, which is not guaranteed to run before isolate teardown.
    listener: tokio::sync::Mutex<Option<tokio::net::UnixListener>>,
    cancel: tokio::sync::Notify,
    closed: AtomicBool,
}

struct IpcConnectionInner {
    reader: tokio::sync::Mutex<Option<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>>,
    writer: tokio::sync::Mutex<Option<tokio::net::unix::OwnedWriteHalf>>,
    cancel: tokio::sync::Notify,
    closed: AtomicBool,
}

fn close_ipc_listener(inner: &IpcListenerInner) {
    if !inner.closed.swap(true, Ordering::AcqRel) {
        inner.cancel.notify_waiters();
    }
    // Fails while an accept holds the lock; that accept drops it on wake.
    if let Ok(mut listener) = inner.listener.try_lock() {
        listener.take();
    }
}

fn close_ipc_connection(inner: &IpcConnectionInner) {
    if !inner.closed.swap(true, Ordering::AcqRel) {
        inner.cancel.notify_waiters();
    }
    if let Ok(mut reader) = inner.reader.try_lock() {
        reader.take();
    }
    if let Ok(mut writer) = inner.writer.try_lock() {
        writer.take();
    }
}

#[repr(C)]
struct ShojiIpcListener {
    inner: Arc<IpcListenerInner>,
}

#[repr(C)]
struct ShojiIpcConnection {
    inner: Arc<IpcConnectionInner>,
}

#[repr(C)]
struct ShojiRuntimeBridge {
    overlay_owner: Arc<AtomicBool>,
    requests: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<BridgeRequest>>,
    responses: Sender<EmbeddedRuntimeResponse>,
    composition_updates: Arc<Mutex<HashMap<u64, NativeCompositionUpdate>>>,
    effect_updates: Arc<Mutex<HashMap<u64, NativeEffectUpdate>>>,
    composition_uniform_slots: Mutex<HashMap<u32, NativeShaderUniformSlot>>,
    effect_uniform_slots: Mutex<HashMap<u32, NativeEffectUniformSlot>>,
    effect_uniform_patch_count: Arc<AtomicU32>,
    pending_native_response: Mutex<Option<EmbeddedRuntimeResponse>>,
    schedule: PublishedSchedule,
}

#[derive(Debug, Clone)]
struct NativeShaderUniformSlot {
    window_id: String,
    node_id: String,
    stage_index: usize,
    name: String,
}

#[derive(Debug, Clone)]
struct NativeEffectUniformSlot {
    target_kind: NativeEffectTargetKind,
    target_id: String,
    effect_slot: NativeEffectSlotKind,
    shader_path: Vec<NativeEffectShaderPathSegment>,
    name: String,
}

#[repr(C)]
struct RuntimeRequestEnvelope {
    request: Mutex<Option<BridgeRequest>>,
}

unsafe impl GarbageCollected for ShojiRuntimeBridge {
    fn trace(&self, _visitor: &mut v8::cppgc::Visitor) {}

    fn get_name(&self) -> &'static CStr {
        c"ShojiRuntimeBridge"
    }
}

unsafe impl GarbageCollected for RuntimeRequestEnvelope {
    fn trace(&self, _visitor: &mut v8::cppgc::Visitor) {}

    fn get_name(&self) -> &'static CStr {
        c"RuntimeRequestEnvelope"
    }
}

unsafe impl GarbageCollected for ShojiIpcListener {
    fn trace(&self, _visitor: &mut v8::cppgc::Visitor) {}

    fn get_name(&self) -> &'static CStr {
        c"ShojiIpcListener"
    }
}

unsafe impl GarbageCollected for ShojiIpcConnection {
    fn trace(&self, _visitor: &mut v8::cppgc::Visitor) {}

    fn get_name(&self) -> &'static CStr {
        c"ShojiIpcConnection"
    }
}

#[op2]
impl ShojiIpcListener {
    // Resolves to null once the listener is closed.
    #[async_method]
    #[cppgc]
    async fn accept(&self) -> Result<Option<ShojiIpcConnection>, std::io::Error> {
        let inner = Arc::clone(&self.inner);
        let cancelled = inner.cancel.notified();
        tokio::pin!(cancelled);
        // enable() registers the waiter before the flag is read, so a close
        // landing between the check and the await still wakes this future.
        cancelled.as_mut().enable();
        if inner.closed.load(Ordering::Acquire) {
            inner.listener.lock().await.take();
            return Ok(None);
        }

        let mut guard = inner.listener.lock().await;
        let Some(listener) = guard.as_ref() else {
            return Ok(None);
        };
        let accepted = tokio::select! {
            biased;
            () = &mut cancelled => None,
            accepted = listener.accept() => Some(accepted),
        };
        match accepted {
            None => {
                guard.take();
                Ok(None)
            }
            Some(accepted) => {
                let (stream, _) = accepted?;
                let (reader, writer) = stream.into_split();
                let inner = Arc::new(IpcConnectionInner {
                    reader: tokio::sync::Mutex::new(Some(tokio::io::BufReader::new(reader))),
                    writer: tokio::sync::Mutex::new(Some(writer)),
                    cancel: tokio::sync::Notify::new(),
                    closed: AtomicBool::new(false),
                });
                Ok(Some(ShojiIpcConnection { inner }))
            }
        }
    }

    #[fast]
    fn close(&self) {
        close_ipc_listener(&self.inner);
    }
}

#[op2]
impl ShojiIpcConnection {
    // One NDJSON line including its trailing newline. Empty string means EOF,
    // which is unambiguous because a real line always carries the delimiter.
    #[async_method]
    #[string]
    async fn read_line(&self) -> Result<String, std::io::Error> {
        let inner = Arc::clone(&self.inner);
        let cancelled = inner.cancel.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        if inner.closed.load(Ordering::Acquire) {
            return Ok(String::new());
        }

        let mut guard = inner.reader.lock().await;
        let Some(reader) = guard.as_mut() else {
            return Ok(String::new());
        };
        let mut line = Vec::new();
        let read = tokio::select! {
            biased;
            () = &mut cancelled => None,
            read = reader.read_until(b'\n', &mut line) => Some(read),
        };
        match read {
            None => {
                guard.take();
                Ok(String::new())
            }
            Some(read) => {
                read?;
                Ok(String::from_utf8_lossy(&line).into_owned())
            }
        }
    }

    #[async_method]
    async fn write(&self, #[string] data: String) -> Result<(), std::io::Error> {
        let inner = Arc::clone(&self.inner);
        if inner.closed.load(Ordering::Acquire) {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        }
        let mut guard = inner.writer.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        };
        writer.write_all(data.as_bytes()).await
    }

    #[fast]
    fn close(&self) {
        close_ipc_connection(&self.inner);
    }
}

#[op2]
impl RuntimeRequestEnvelope {
    #[string]
    fn json(&self) -> Option<String> {
        let mut request = self.request.lock().ok()?;
        if !matches!(request.as_ref(), Some(BridgeRequest::Json(_))) {
            return None;
        }
        match request.take() {
            Some(BridgeRequest::Json(request)) => Some(request),
            _ => None,
        }
    }

    #[serde]
    fn composition(&self) -> Option<NativeCompositionRequest> {
        let mut request = self.request.lock().ok()?;
        if !matches!(request.as_ref(), Some(BridgeRequest::Composition(_))) {
            return None;
        }
        match request.take() {
            Some(BridgeRequest::Composition(request)) => Some(request),
            _ => None,
        }
    }

    #[serde]
    fn effect(&self) -> Option<NativeEffectRequest> {
        let mut request = self.request.lock().ok()?;
        if !matches!(request.as_ref(), Some(BridgeRequest::Effect(_))) {
            return None;
        }
        match request.take() {
            Some(BridgeRequest::Effect(request)) => Some(request),
            _ => None,
        }
    }

    #[serde]
    fn interaction(&self) -> Option<NativeInteractionRequest> {
        let mut request = self.request.lock().ok()?;
        if !matches!(request.as_ref(), Some(BridgeRequest::Interaction(_))) {
            return None;
        }
        match request.take() {
            Some(BridgeRequest::Interaction(request)) => Some(request),
            _ => None,
        }
    }

    #[serde]
    fn scheduler(&self) -> Option<NativeSchedulerRequest> {
        let mut request = self.request.lock().ok()?;
        if !matches!(request.as_ref(), Some(BridgeRequest::Scheduler(_))) {
            return None;
        }
        match request.take() {
            Some(BridgeRequest::Scheduler(request)) => Some(request),
            _ => None,
        }
    }

    #[fast]
    fn fast_kind(&self) -> u32 {
        let Ok(request) = self.request.lock() else {
            return 0;
        };
        match request.as_ref() {
            Some(BridgeRequest::CachedFast { .. }) => 1,
            Some(BridgeRequest::SchedulerFast { .. }) => 2,
            _ => 0,
        }
    }

    #[fast]
    fn fast_request_id(&self) -> f64 {
        let Ok(request) = self.request.lock() else {
            return -1.0;
        };
        match request.as_ref() {
            Some(BridgeRequest::CachedFast { request_id, .. })
            | Some(BridgeRequest::SchedulerFast { request_id, .. }) => *request_id as f64,
            _ => -1.0,
        }
    }

    // The output a fast scheduler tick is for; empty for a timer tick.
    #[string]
    fn fast_scheduler_output(&self) -> String {
        let Ok(request) = self.request.lock() else {
            return String::new();
        };
        match request.as_ref() {
            Some(BridgeRequest::SchedulerFast { output, .. }) => output.clone().unwrap_or_default(),
            _ => String::new(),
        }
    }

    // The frame-rendering outputs of a fast scheduler tick, one per line.
    #[string]
    fn fast_scheduler_frame_outputs(&self) -> String {
        let Ok(request) = self.request.lock() else {
            return String::new();
        };
        match request.as_ref() {
            Some(BridgeRequest::SchedulerFast { frame_outputs, .. }) => frame_outputs.join("\n"),
            _ => String::new(),
        }
    }

    #[string]
    fn fast_window_id(&self) -> String {
        let Ok(request) = self.request.lock() else {
            return String::new();
        };
        match request.as_ref() {
            Some(BridgeRequest::CachedFast { window_id, .. }) => window_id.clone(),
            _ => String::new(),
        }
    }

    #[fast]
    fn fast_force_full_reevaluation(&self) -> bool {
        let Ok(request) = self.request.lock() else {
            return false;
        };
        match request.as_ref() {
            Some(BridgeRequest::CachedFast {
                force_full_reevaluation,
                ..
            }) => *force_full_reevaluation,
            _ => false,
        }
    }

    #[fast]
    fn fast_now_ms(&self) -> f64 {
        let Ok(request) = self.request.lock() else {
            return -1.0;
        };
        match request.as_ref() {
            Some(BridgeRequest::CachedFast { now_ms, .. }) => *now_ms as f64,
            Some(BridgeRequest::SchedulerFast { now_ms, .. }) => *now_ms,
            _ => -1.0,
        }
    }

    #[fast]
    fn finish_fast(&self) -> Result<(), std::io::Error> {
        let mut request = self
            .request
            .lock()
            .map_err(|_| std::io::Error::other("runtime request envelope is poisoned"))?;
        match request.take() {
            Some(BridgeRequest::CachedFast { .. }) | Some(BridgeRequest::SchedulerFast { .. }) => {
                Ok(())
            }
            other => {
                *request = other;
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "runtime request envelope does not contain a fast request",
                ))
            }
        }
    }
}

#[op2]
impl ShojiRuntimeBridge {
    #[constructor]
    #[cppgc]
    fn constructor(bridge_id: u32) -> Result<ShojiRuntimeBridge, std::io::Error> {
        let registration = bridge_registrations()
            .lock()
            .map_err(|_| std::io::Error::other("runtime bridge registry is poisoned"))?
            .remove(&bridge_id)
            .ok_or_else(|| std::io::Error::other("runtime bridge registration is missing"))?;
        Ok(ShojiRuntimeBridge {
            overlay_owner: registration.overlay_owner,
            requests: tokio::sync::Mutex::new(registration.requests),
            responses: registration.responses,
            composition_updates: registration.composition_updates,
            effect_updates: registration.effect_updates,
            composition_uniform_slots: Mutex::new(HashMap::new()),
            effect_uniform_slots: Mutex::new(HashMap::new()),
            effect_uniform_patch_count: registration.effect_uniform_patch_count,
            pending_native_response: Mutex::new(None),
            schedule: registration.schedule,
        })
    }

    // The runtime's schedule changed; the compositor picks it up after the
    // request that changed it (see `EmbeddedRuntime::take_published_schedule`).
    fn publish_schedule(&self, #[serde] schedule: WireRuntimeSchedule) {
        if let Ok(mut slot) = self.schedule.lock() {
            slot.schedule = Some(shojiwm_lib::runtime_api::RuntimeSchedule {
                output_due_ms: schedule
                    .output_due_ms
                    .into_iter()
                    .filter(|(_, due)| due.is_finite())
                    .collect(),
                timer_due_ms: schedule.timer_due_ms.filter(|due| due.is_finite()),
            });
        }
    }

    // `COMPOSITOR.rendering.framePacing` resolved per output; published like the schedule.
    fn publish_frame_pacing(
        &self,
        #[serde] pacing: HashMap<String, shojiwm_lib::frame_pacing::FramePacing>,
    ) {
        if let Ok(mut slot) = self.schedule.lock() {
            slot.frame_pacing =
                Some(shojiwm_lib::frame_pacing::FramePacingConfig { outputs: pacing });
        }
    }

    // `COMPOSITOR.rendering.composition` for every output; published like the schedule.
    fn publish_output_compositions(
        &self,
        #[serde] compositions: HashMap<
            String,
            shojiwm_lib::backend::composition::OutputComposition,
        >,
    ) {
        if let Ok(mut slot) = self.schedule.lock() {
            slot.output_compositions = Some(compositions);
        }
    }

    // `COMPOSITOR.effect.background_effect` re-resolved after one of its signals changed;
    // published like the schedule.
    fn publish_background_effect(
        &self,
        #[serde] effect: Option<WireCompiledEffect>,
    ) -> Result<(), std::io::Error> {
        let effect = effect.map(TryInto::try_into).transpose().map_err(
            |error: shojiwm_lib::ssd::DecorationBridgeError| {
                std::io::Error::other(error.to_string())
            },
        )?;
        if let Ok(mut slot) = self.schedule.lock() {
            slot.background_effect = Some(effect);
        }
        Ok(())
    }

    fn configure_lock_background(
        &self,
        #[serde] background: shojiwm_lib::backend::lock_scene::BackgroundSelection,
    ) -> Result<bool, std::io::Error> {
        if shojiwm_lib::backend::lock_scene::configure(&self.overlay_owner, background)? {
            op_shoji_wake_compositor();
        }
        Ok(shojiwm_lib::backend::lock_scene::is_locked())
    }

    #[fast]
    fn is_session_locked(&self) -> bool {
        shojiwm_lib::backend::lock_scene::is_locked()
    }

    #[fast]
    fn is_key_repeat(&self) -> bool {
        shojiwm_lib::runtime_key_binding::is_repeat()
    }

    fn create_overlay(
        &self,
        #[string] output: String,
        #[string] placement: String,
        max_duration: f64,
        #[serde] effect: WireCompiledEffect,
        persistent: bool,
    ) -> Result<u32, std::io::Error> {
        let effect = decode_overlay_effect(effect)?;
        let host = WAKE_HOST
            .lock()
            .ok()
            .and_then(|host| host.clone())
            .unwrap_or_default();
        shojiwm_lib::backend::overlay::create(
            &self.overlay_owner,
            output,
            placement,
            max_duration,
            effect,
            persistent,
            host,
        )
    }

    #[async_method]
    async fn wait_overlay(&self, id: u32) -> Result<(), std::io::Error> {
        shojiwm_lib::backend::overlay::get(&self.overlay_owner, id)?
            .wait(false)
            .await
    }

    #[async_method]
    async fn wait_overlay_closed(&self, id: u32) -> Result<(), std::io::Error> {
        if let Ok(control) = shojiwm_lib::backend::overlay::get(&self.overlay_owner, id) {
            control.wait(true).await?;
        }
        Ok(())
    }

    fn update_overlay(
        &self,
        id: u32,
        #[serde] effect: WireCompiledEffect,
    ) -> Result<(), std::io::Error> {
        if let Ok(control) = shojiwm_lib::backend::overlay::get(&self.overlay_owner, id) {
            control.update(decode_overlay_effect(effect)?)?;
        }
        Ok(())
    }

    #[fast]
    fn dispose_overlay(&self, id: u32) {
        if let Ok(control) = shojiwm_lib::backend::overlay::get(&self.overlay_owner, id) {
            control.dispose();
        }
    }

    #[async_method]
    #[cppgc]
    async fn read_request(&self) -> Option<RuntimeRequestEnvelope> {
        self.requests
            .lock()
            .await
            .recv()
            .await
            .map(|request| RuntimeRequestEnvelope {
                request: Mutex::new(Some(request)),
            })
    }

    #[fast]
    fn write_response(&self, #[string] response: String) -> Result<(), std::io::Error> {
        self.responses
            .send(EmbeddedRuntimeResponse::Json(response.into_bytes()))
            .map_err(|_| std::io::Error::other("runtime response receiver was dropped"))
    }

    fn write_interaction_response(
        &self,
        #[serde] response: WireNativeInteractionResponse,
    ) -> Result<(), std::io::Error> {
        let kind = native_interaction_kind(&response.kind)?;
        self.responses
            .send(EmbeddedRuntimeResponse::Interaction(
                NativeInteractionResponse {
                    request_id: response.request_id,
                    kind,
                    invoked: response.invoked,
                    consumed: response.consumed,
                    dirty: response.dirty,
                    dirty_window_ids: response.dirty_window_ids,
                    dirty_managed_window_ids: response.dirty_managed_window_ids,
                    dirty_window_node_ids: response.dirty_window_node_ids,
                    dirty_layer_node_ids: response.dirty_layer_node_ids,
                    actions: response.actions,
                    next_poll_in_ms: response.next_poll_in_ms,
                },
            ))
            .map_err(|_| std::io::Error::other("runtime response receiver was dropped"))
    }

    #[fast]
    fn begin_scheduler_response(
        &self,
        request_id: f64,
        dirty: bool,
        runtime_dirty: bool,
        next_poll_in_ms: f64,
    ) -> Result<(), std::io::Error> {
        let response = EmbeddedRuntimeResponse::Scheduler(NativeSchedulerResponse {
            request_id: checked_request_id(request_id)?,
            dirty,
            runtime_dirty,
            dirty_window_ids: Vec::new(),
            dirty_managed_window_ids: Vec::new(),
            dirty_window_node_ids: HashMap::new(),
            dirty_layer_ids: Vec::new(),
            dirty_layer_node_ids: HashMap::new(),
            next_poll_in_ms: checked_optional_millis(next_poll_in_ms)?,
        });
        set_pending_native_response(&self.pending_native_response, response)
    }

    #[fast]
    fn add_scheduler_dirty_window(
        &self,
        #[string] window_id: &str,
        managed_only: bool,
    ) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Scheduler(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "scheduler response builder was not started",
            ));
        };
        response.dirty_window_ids.push(window_id.to_owned());
        if managed_only {
            response.dirty_managed_window_ids.push(window_id.to_owned());
        }
        Ok(())
    }

    #[fast]
    fn add_scheduler_dirty_window_node(
        &self,
        #[string] window_id: &str,
        #[string] node_id: &str,
    ) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Scheduler(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "scheduler response builder was not started",
            ));
        };
        response
            .dirty_window_node_ids
            .entry(window_id.to_owned())
            .or_default()
            .push(node_id.to_owned());
        Ok(())
    }

    #[fast]
    fn add_scheduler_dirty_layer(&self, #[string] layer_id: &str) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Scheduler(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "scheduler response builder was not started",
            ));
        };
        response.dirty_layer_ids.push(layer_id.to_owned());
        Ok(())
    }

    #[fast]
    fn add_scheduler_dirty_layer_node(
        &self,
        #[string] layer_id: &str,
        #[string] node_id: &str,
    ) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Scheduler(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "scheduler response builder was not started",
            ));
        };
        response
            .dirty_layer_node_ids
            .entry(layer_id.to_owned())
            .or_default()
            .push(node_id.to_owned());
        Ok(())
    }

    #[fast]
    fn begin_cached_response(&self, #[buffer] payload: &[u8]) -> Result<(), std::io::Error> {
        const FIELD_COUNT: usize = 15;
        if payload.len() != FIELD_COUNT * std::mem::size_of::<f64>() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cached response payload has the wrong size",
            ));
        }
        let mut fields = [0.0; FIELD_COUNT];
        for (index, field) in fields.iter_mut().enumerate() {
            let offset = index * 8;
            *field = f64::from_le_bytes(payload[offset..offset + 8].try_into().unwrap());
        }
        let flags = checked_flags(fields[2])?;
        let rect = (flags & (1 << 7) != 0).then_some(ManagedWindowRectSnapshot {
            x: fields[10],
            y: fields[11],
            width: fields[12],
            height: fields[13],
        });
        let allow_tearing = match (flags >> 8) & 0b11 {
            0 => None,
            1 => Some(false),
            2 => Some(true),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cached response has invalid allowTearing flags",
                ));
            }
        };
        let response = EmbeddedRuntimeResponse::Cached(NativeCachedResponse {
            request_id: checked_request_id(fields[0])?,
            transform: WindowTransform {
                origin: TransformOrigin {
                    x: fields[3],
                    y: fields[4],
                },
                translate_x: fields[5],
                translate_y: fields[6],
                scale_x: fields[7],
                scale_y: fields[8],
                opacity: fields[9] as f32,
            },
            managed_window: ManagedWindowState {
                managed: flags & (1 << 1) != 0,
                rect,
                workspace: None,
                visible_outputs: (flags & (1 << 10) != 0).then(Vec::new),
                visible: flags & (1 << 2) != 0,
                idle: flags & (1 << 3) != 0,
                interactive: flags & (1 << 4) != 0,
                force_rect_size: flags & (1 << 5) != 0,
                tiled: flags & (1 << 6) != 0,
                allow_tearing,
                confine_pointer: flags & (1 << 13) != 0,
                z_index: (flags & (1 << 11) != 0).then_some(fields[14] as i32),
                surface_policy: (flags & (1 << 12) != 0).then_some(
                    shojiwm_lib::ssd::SurfacePolicy {
                        opaque_region: shojiwm_lib::ssd::OpaqueRegionPolicy::Ignore,
                    },
                ),
                transform: WindowTransform {
                    origin: TransformOrigin {
                        x: fields[3],
                        y: fields[4],
                    },
                    translate_x: fields[5],
                    translate_y: fields[6],
                    scale_x: fields[7],
                    scale_y: fields[8],
                    opacity: fields[9] as f32,
                },
            },
            dirty_node_ids: Vec::new(),
            managed_window_only: flags & 1 != 0,
            next_poll_in_ms: checked_optional_millis(fields[1])?,
        });
        set_pending_native_response(&self.pending_native_response, response)
    }

    #[fast]
    fn add_cached_dirty_node(&self, #[string] node_id: &str) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Cached(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "cached response builder was not started",
            ));
        };
        response.dirty_node_ids.push(node_id.to_owned());
        Ok(())
    }

    #[fast]
    fn add_cached_visible_output(&self, #[string] output_name: &str) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Cached(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "cached response builder was not started",
            ));
        };
        let Some(outputs) = response.managed_window.visible_outputs.as_mut() else {
            return Err(std::io::Error::other(
                "cached response has no visibleOutputs field",
            ));
        };
        outputs.push(output_name.to_owned());
        Ok(())
    }

    #[fast]
    fn set_cached_workspace_string(&self, #[string] workspace: &str) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Cached(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "cached response builder was not started",
            ));
        };
        response.managed_window.workspace = Some(serde_json::Value::String(workspace.to_owned()));
        Ok(())
    }

    #[fast]
    fn set_cached_workspace_number(&self, workspace: f64) -> Result<(), std::io::Error> {
        let mut pending = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
        let Some(EmbeddedRuntimeResponse::Cached(response)) = pending.as_mut() else {
            return Err(std::io::Error::other(
                "cached response builder was not started",
            ));
        };
        response.managed_window.workspace =
            serde_json::Number::from_f64(workspace).map(serde_json::Value::Number);
        Ok(())
    }

    #[fast]
    fn finish_native_response(&self) -> Result<(), std::io::Error> {
        let response = self
            .pending_native_response
            .lock()
            .map_err(|_| std::io::Error::other("native response builder is poisoned"))?
            .take()
            .ok_or_else(|| std::io::Error::other("native response builder was not started"))?;
        self.responses
            .send(response)
            .map_err(|_| std::io::Error::other("runtime response receiver was dropped"))
    }

    fn write_composition_update(
        &self,
        request_id: f64,
        #[serde] update: WireNativeCompositionUpdate,
    ) -> Result<(), std::io::Error> {
        timescope::scope!("runtime native composition decode");
        if !request_id.is_finite()
            || request_id < 0.0
            || request_id.fract() != 0.0
            || request_id > u64::MAX as f64
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "composition request id must be a non-negative integer",
            ));
        }
        let update = match update {
            WireNativeCompositionUpdate::Full { window_id, tree } => {
                NativeCompositionUpdate::Full {
                    window_id,
                    node: tree
                        .try_into()
                        // `Other` maps to a plain JS `Error` that carries the message;
                        // `InvalidData` has no registered class and throws a bare
                        // `undefined` (see the native effect decode below).
                        .map_err(|error: shojiwm_lib::ssd::DecorationBridgeError| {
                            std::io::Error::other(error.to_string())
                        })?,
                }
            }
            WireNativeCompositionUpdate::Patches { window_id, patches } => {
                let patches = patches
                    .into_iter()
                    .map(|patch| {
                        let node: DecorationNode = patch.node.try_into().map_err(
                            |error: shojiwm_lib::ssd::DecorationBridgeError| {
                                std::io::Error::other(error.to_string())
                            },
                        )?;
                        if node.stable_id.as_deref() != Some(patch.node_id.as_str()) {
                            return Err(std::io::Error::other(format!(
                                "composition patch id mismatch: envelope={}, node={:?}",
                                patch.node_id, node.stable_id
                            )));
                        }
                        Ok(if patch.keep_children {
                            NativeCompositionPatch::ReplaceProps {
                                node_id: patch.node_id,
                                node,
                            }
                        } else {
                            NativeCompositionPatch::ReplaceNode {
                                node_id: patch.node_id,
                                node,
                            }
                        })
                    })
                    .collect::<Result<Vec<_>, std::io::Error>>()?;
                NativeCompositionUpdate::Patches { window_id, patches }
            }
        };
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        match updates.entry(request_id as u64) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(update);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "composition update was already written for this request",
                ));
            }
        }
        Ok(())
    }

    fn write_effect_update(
        &self,
        request_id: f64,
        #[serde] update: WireNativeEffectUpdate,
    ) -> Result<(), std::io::Error> {
        timescope::scope!("runtime native effect decode");
        let request_id = checked_request_id(request_id)?;
        let bridge_error = |error: shojiwm_lib::ssd::DecorationBridgeError| {
            // `ErrorKind::Other`, not `InvalidData`: deno maps the kind to a JS error class,
            // and this embedded runtime has no `InvalidData` class registered, so the throw
            // surfaced as a bare `undefined` and the message below never reached the config
            // error overlay. `Other` maps to a plain `Error`, which carries it.
            std::io::Error::other(error.to_string())
        };
        let update = match update {
            WireNativeEffectUpdate::Background { effect } => NativeEffectUpdate::Background(
                effect
                    .map(TryInto::try_into)
                    .transpose()
                    .map_err(bridge_error)?,
            ),
            WireNativeEffectUpdate::Window { window_id, effects } => NativeEffectUpdate::Window {
                window_id,
                effects: effects
                    .map(TryInto::try_into)
                    .transpose()
                    .map_err(bridge_error)?,
            },
            WireNativeEffectUpdate::Layers { assignments } => NativeEffectUpdate::Layers(
                assignments
                    .into_iter()
                    .map(|assignment| {
                        Ok(NativeLayerEffectAssignment {
                            layer_id: assignment.layer_id,
                            effects: assignment
                                .effects
                                .map(TryInto::try_into)
                                .transpose()
                                .map_err(bridge_error)?,
                        })
                    })
                    .collect::<Result<Vec<_>, std::io::Error>>()?,
            ),
            WireNativeEffectUpdate::Popups { assignments } => NativeEffectUpdate::Popups(
                assignments
                    .into_iter()
                    .map(|assignment| {
                        Ok(NativePopupEffectAssignment {
                            popup_id: assignment.popup_id,
                            effects: assignment
                                .effects
                                .map(TryInto::try_into)
                                .transpose()
                                .map_err(bridge_error)?,
                            surface_policy: assignment.surface_policy.map(|policy| SurfacePolicy {
                                opaque_region: match policy.opaque_region.as_deref() {
                                    Some("ignore") => OpaqueRegionPolicy::Ignore,
                                    _ => OpaqueRegionPolicy::Trust,
                                },
                            }),
                        })
                    })
                    .collect::<Result<Vec<_>, std::io::Error>>()?,
            ),
        };
        let mut updates = self
            .effect_updates
            .lock()
            .map_err(|_| std::io::Error::other("effect update store is poisoned"))?;
        match updates.entry(request_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(update);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "effect update was already written for this request",
                ));
            }
        }
        Ok(())
    }

    #[fast]
    fn begin_effect_shader_uniform_slot_patches(
        &self,
        request_id: f64,
        update_kind: u32,
    ) -> Result<(), std::io::Error> {
        let request_id = checked_request_id(request_id)?;
        let kind = native_effect_update_kind(update_kind)?;
        let mut updates = self
            .effect_updates
            .lock()
            .map_err(|_| std::io::Error::other("effect update store is poisoned"))?;
        match updates.entry(request_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(NativeEffectUpdate::UniformPatches(
                    NativeEffectUniformPatchBatch {
                        kind,
                        target_ids: Vec::new(),
                        patches: Vec::new(),
                    },
                ));
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(_) => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "effect update was already written for this request",
            )),
        }
    }

    #[fast]
    fn add_effect_shader_uniform_patch_target(
        &self,
        request_id: f64,
        #[string] target_id: &str,
    ) -> Result<(), std::io::Error> {
        let request_id = checked_request_id(request_id)?;
        let mut updates = self
            .effect_updates
            .lock()
            .map_err(|_| std::io::Error::other("effect update store is poisoned"))?;
        let Some(NativeEffectUpdate::UniformPatches(batch)) = updates.get_mut(&request_id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "effect uniform patch batch was not started",
            ));
        };
        batch.target_ids.push(target_id.to_owned());
        Ok(())
    }

    #[fast]
    fn register_effect_shader_uniform_slot(
        &self,
        slot_id: u32,
        target_kind: u32,
        #[string] target_id: &str,
        effect_slot: u32,
        #[string] shader_path_json: &str,
        #[string] name: &str,
    ) -> Result<(), std::io::Error> {
        let shader_path = serde_json::from_str(shader_path_json).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid effect shader path: {error}"),
            )
        })?;
        self.effect_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("effect uniform slot store is poisoned"))?
            .insert(
                slot_id,
                NativeEffectUniformSlot {
                    target_kind: native_effect_target_kind(target_kind)?,
                    target_id: target_id.to_owned(),
                    effect_slot: native_effect_slot_kind(effect_slot)?,
                    shader_path,
                    name: name.to_owned(),
                },
            );
        Ok(())
    }

    #[fast]
    fn clear_effect_shader_uniform_slots(
        &self,
        target_kind: u32,
        #[string] target_id: &str,
    ) -> Result<(), std::io::Error> {
        let target_kind = native_effect_target_kind(target_kind)?;
        self.effect_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("effect uniform slot store is poisoned"))?
            .retain(|_, slot| {
                slot.target_kind != target_kind || slot.target_id.as_str() != target_id
            });
        Ok(())
    }

    #[fast]
    fn write_effect_shader_uniform_slot_patch(
        &self,
        request_id: f64,
        slot_id: u32,
        value_len: u32,
        x: f64,
        y: f64,
        z: f64,
        w: f64,
    ) -> Result<(), std::io::Error> {
        timescope::scope!("runtime native effect uniform slot patch");
        let request_id = checked_request_id(request_id)?;
        let value = native_shader_uniform_value(value_len, x, y, z, w)?;
        let slot = self
            .effect_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("effect uniform slot store is poisoned"))?
            .get(&slot_id)
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "effect shader uniform slot is not registered",
                )
            })?;
        let mut updates = self
            .effect_updates
            .lock()
            .map_err(|_| std::io::Error::other("effect update store is poisoned"))?;
        let Some(NativeEffectUpdate::UniformPatches(batch)) = updates.get_mut(&request_id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "effect uniform patch batch was not started",
            ));
        };
        if !native_effect_update_accepts_target(batch.kind, slot.target_kind) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "effect uniform slot target does not match the update kind",
            ));
        }
        batch.patches.push(NativeEffectUniformPatch {
            target_kind: slot.target_kind,
            target_id: slot.target_id,
            effect_slot: slot.effect_slot,
            shader_path: slot.shader_path,
            name: slot.name,
            value,
        });
        self.effect_uniform_patch_count
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    #[fast]
    fn write_effect_shader_uniform_array_slot_patch(
        &self,
        request_id: f64,
        slot_id: u32,
        element_width: u32,
        #[buffer] values: &[f32],
    ) -> Result<(), std::io::Error> {
        timescope::scope!("runtime native effect uniform array slot patch");
        let request_id = checked_request_id(request_id)?;
        let value = native_shader_uniform_array_value(element_width, values)?;
        let slot = self
            .effect_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("effect uniform slot store is poisoned"))?
            .get(&slot_id)
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "effect shader uniform slot is not registered",
                )
            })?;
        let mut updates = self
            .effect_updates
            .lock()
            .map_err(|_| std::io::Error::other("effect update store is poisoned"))?;
        let Some(NativeEffectUpdate::UniformPatches(batch)) = updates.get_mut(&request_id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "effect uniform patch batch was not started",
            ));
        };
        if !native_effect_update_accepts_target(batch.kind, slot.target_kind) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "effect uniform slot target does not match the update kind",
            ));
        }
        batch.patches.push(NativeEffectUniformPatch {
            target_kind: slot.target_kind,
            target_id: slot.target_id,
            effect_slot: slot.effect_slot,
            shader_path: slot.shader_path,
            name: slot.name,
            value,
        });
        self.effect_uniform_patch_count
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    #[fast]
    fn begin_composition_patches(
        &self,
        request_id: f64,
        #[string] window_id: &str,
    ) -> Result<(), std::io::Error> {
        let request_id = checked_request_id(request_id)?;
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        match updates.entry(request_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(NativeCompositionUpdate::Patches {
                    window_id: window_id.to_owned(),
                    patches: Vec::new(),
                });
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(_) => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "composition update was already written for this request",
            )),
        }
    }

    #[fast]
    fn begin_composition_shader_uniform_slot_patches(
        &self,
        request_id: f64,
        slot_id: u32,
    ) -> Result<(), std::io::Error> {
        let request_id = checked_request_id(request_id)?;
        let window_id = self
            .composition_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("composition uniform slot store is poisoned"))?
            .get(&slot_id)
            .map(|slot| slot.window_id.clone())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "composition shader uniform slot is not registered",
                )
            })?;
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        match updates.entry(request_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(NativeCompositionUpdate::Patches {
                    window_id,
                    patches: Vec::new(),
                });
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(_) => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "composition update was already written for this request",
            )),
        }
    }

    #[fast]
    fn write_composition_shader_uniform_patch(
        &self,
        request_id: f64,
        #[string] node_id: &str,
        stage_index: u32,
        #[string] name: &str,
        value_len: u32,
        x: f64,
        y: f64,
        z: f64,
        w: f64,
    ) -> Result<(), std::io::Error> {
        let request_id = checked_request_id(request_id)?;
        let values = [x, y, z, w].map(|value| value as f32);
        if values
            .iter()
            .take(value_len as usize)
            .any(|value| !value.is_finite())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "shader uniform values must be finite",
            ));
        }
        let value = match value_len {
            1 => shojiwm_lib::ssd::ShaderUniformValue::Float(values[0]),
            2 => shojiwm_lib::ssd::ShaderUniformValue::Vec2([values[0], values[1]]),
            3 => shojiwm_lib::ssd::ShaderUniformValue::Vec3([values[0], values[1], values[2]]),
            4 => shojiwm_lib::ssd::ShaderUniformValue::Vec4(values),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "shader uniform length must be between 1 and 4",
                ));
            }
        };
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        let Some(NativeCompositionUpdate::Patches { patches, .. }) = updates.get_mut(&request_id)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "composition patch batch was not started",
            ));
        };
        patches.push(NativeCompositionPatch::ShaderUniform {
            node_id: node_id.to_owned(),
            stage_index: stage_index as usize,
            name: name.to_owned(),
            value,
        });
        Ok(())
    }

    #[fast]
    fn write_composition_shader_uniform_array_patch(
        &self,
        request_id: f64,
        #[string] node_id: &str,
        stage_index: u32,
        #[string] name: &str,
        element_width: u32,
        #[buffer] values: &[f32],
    ) -> Result<(), std::io::Error> {
        let request_id = checked_request_id(request_id)?;
        let value = native_shader_uniform_array_value(element_width, values)?;
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        let Some(NativeCompositionUpdate::Patches { patches, .. }) = updates.get_mut(&request_id)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "composition patch batch was not started",
            ));
        };
        patches.push(NativeCompositionPatch::ShaderUniform {
            node_id: node_id.to_owned(),
            stage_index: stage_index as usize,
            name: name.to_owned(),
            value,
        });
        Ok(())
    }

    #[fast]
    fn register_composition_shader_uniform_slot(
        &self,
        slot_id: u32,
        #[string] window_id: &str,
        #[string] node_id: &str,
        stage_index: u32,
        #[string] name: &str,
    ) -> Result<(), std::io::Error> {
        self.composition_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("composition uniform slot store is poisoned"))?
            .insert(
                slot_id,
                NativeShaderUniformSlot {
                    window_id: window_id.to_owned(),
                    node_id: node_id.to_owned(),
                    stage_index: stage_index as usize,
                    name: name.to_owned(),
                },
            );
        Ok(())
    }

    #[fast]
    fn clear_composition_shader_uniform_slots(
        &self,
        #[string] window_id: &str,
    ) -> Result<(), std::io::Error> {
        self.composition_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("composition uniform slot store is poisoned"))?
            .retain(|_, slot| slot.window_id != window_id);
        Ok(())
    }

    #[fast]
    fn write_composition_shader_uniform_slot_patch(
        &self,
        request_id: f64,
        slot_id: u32,
        value_len: u32,
        x: f64,
        y: f64,
        z: f64,
        w: f64,
    ) -> Result<(), std::io::Error> {
        timescope::scope!("runtime native uniform slot patch");
        let request_id = checked_request_id(request_id)?;
        let values = [x, y, z, w].map(|value| value as f32);
        if values
            .iter()
            .take(value_len as usize)
            .any(|value| !value.is_finite())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "shader uniform values must be finite",
            ));
        }
        let value = match value_len {
            1 => shojiwm_lib::ssd::ShaderUniformValue::Float(values[0]),
            2 => shojiwm_lib::ssd::ShaderUniformValue::Vec2([values[0], values[1]]),
            3 => shojiwm_lib::ssd::ShaderUniformValue::Vec3([values[0], values[1], values[2]]),
            4 => shojiwm_lib::ssd::ShaderUniformValue::Vec4(values),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "shader uniform length must be between 1 and 4",
                ));
            }
        };
        let slot = self
            .composition_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("composition uniform slot store is poisoned"))?
            .get(&slot_id)
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "composition shader uniform slot is not registered",
                )
            })?;
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        let Some(NativeCompositionUpdate::Patches { window_id, patches }) =
            updates.get_mut(&request_id)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "composition patch batch was not started",
            ));
        };
        if *window_id != slot.window_id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "composition shader uniform slot belongs to a different window",
            ));
        }
        patches.push(NativeCompositionPatch::ShaderUniform {
            node_id: slot.node_id,
            stage_index: slot.stage_index,
            name: slot.name,
            value,
        });
        Ok(())
    }

    #[fast]
    fn write_composition_shader_uniform_array_slot_patch(
        &self,
        request_id: f64,
        slot_id: u32,
        element_width: u32,
        #[buffer] values: &[f32],
    ) -> Result<(), std::io::Error> {
        timescope::scope!("runtime native uniform array slot patch");
        let request_id = checked_request_id(request_id)?;
        let value = native_shader_uniform_array_value(element_width, values)?;
        let slot = self
            .composition_uniform_slots
            .lock()
            .map_err(|_| std::io::Error::other("composition uniform slot store is poisoned"))?
            .get(&slot_id)
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "composition shader uniform slot is not registered",
                )
            })?;
        let mut updates = self
            .composition_updates
            .lock()
            .map_err(|_| std::io::Error::other("composition update store is poisoned"))?;
        let Some(NativeCompositionUpdate::Patches { window_id, patches }) =
            updates.get_mut(&request_id)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "composition patch batch was not started",
            ));
        };
        if *window_id != slot.window_id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "composition shader uniform slot belongs to a different window",
            ));
        }
        patches.push(NativeCompositionPatch::ShaderUniform {
            node_id: slot.node_id,
            stage_index: slot.stage_index,
            name: slot.name,
            value,
        });
        Ok(())
    }

    #[fast]
    fn log(&self, #[string] level: &str, #[string] message: &str) {
        match level {
            "debug" => tracing::debug!(target: "shoji_wm::ssd::runtime", "{message}"),
            "warn" => tracing::warn!(target: "shoji_wm::ssd::runtime", "{message}"),
            "error" => tracing::error!(target: "shoji_wm::ssd::runtime", "{message}"),
            _ => tracing::info!(target: "shoji_wm::ssd::runtime", "{message}"),
        }
    }
}

fn checked_request_id(request_id: f64) -> Result<u64, std::io::Error> {
    if !request_id.is_finite()
        || request_id < 0.0
        || request_id.fract() != 0.0
        || request_id > u64::MAX as f64
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "runtime request id must be a non-negative integer",
        ));
    }
    Ok(request_id as u64)
}

fn checked_optional_millis(value: f64) -> Result<Option<u64>, std::io::Error> {
    if value == -1.0 {
        return Ok(None);
    }
    checked_request_id(value).map(Some)
}

fn checked_flags(value: f64) -> Result<u64, std::io::Error> {
    checked_request_id(value)
}

fn native_effect_update_kind(value: u32) -> Result<NativeEffectUpdateKind, std::io::Error> {
    match value {
        0 => Ok(NativeEffectUpdateKind::Background),
        1 => Ok(NativeEffectUpdateKind::Window),
        2 => Ok(NativeEffectUpdateKind::Layers),
        3 => Ok(NativeEffectUpdateKind::Popups),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unknown native effect update kind",
        )),
    }
}

fn native_effect_target_kind(value: u32) -> Result<NativeEffectTargetKind, std::io::Error> {
    match value {
        0 => Ok(NativeEffectTargetKind::Background),
        1 => Ok(NativeEffectTargetKind::Window),
        2 => Ok(NativeEffectTargetKind::Layer),
        3 => Ok(NativeEffectTargetKind::Popup),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unknown native effect target kind",
        )),
    }
}

fn native_interaction_kind(value: &str) -> Result<NativeInteractionKind, std::io::Error> {
    match value {
        "pointerMove" => Ok(NativeInteractionKind::PointerMove),
        "pointerMoveAsync" => Ok(NativeInteractionKind::PointerMoveAsync),
        "gestureSwipe" => Ok(NativeInteractionKind::GestureSwipe),
        "gestureSwipeAsync" => Ok(NativeInteractionKind::GestureSwipeAsync),
        "gesturePinch" => Ok(NativeInteractionKind::GesturePinch),
        "pointerRegion" => Ok(NativeInteractionKind::PointerRegion),
        "inputGrab" => Ok(NativeInteractionKind::InputGrab),
        "dnd" => Ok(NativeInteractionKind::Dnd),
        "windowMove" => Ok(NativeInteractionKind::WindowMove),
        "windowResize" => Ok(NativeInteractionKind::WindowResize),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unknown native interaction response kind: {value}"),
        )),
    }
}

fn native_effect_slot_kind(value: u32) -> Result<NativeEffectSlotKind, std::io::Error> {
    match value {
        0 => Ok(NativeEffectSlotKind::Background),
        1 => Ok(NativeEffectSlotKind::Behind),
        2 => Ok(NativeEffectSlotKind::BehindRootSurface),
        3 => Ok(NativeEffectSlotKind::InFront),
        4 => Ok(NativeEffectSlotKind::Replace),
        5 => Ok(NativeEffectSlotKind::ReplaceSubsurfaces),
        6 => Ok(NativeEffectSlotKind::BehindSubsurfaces),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unknown native effect slot kind",
        )),
    }
}

fn native_effect_update_accepts_target(
    update: NativeEffectUpdateKind,
    target: NativeEffectTargetKind,
) -> bool {
    matches!(
        (update, target),
        (
            NativeEffectUpdateKind::Background,
            NativeEffectTargetKind::Background
        ) | (
            NativeEffectUpdateKind::Window,
            NativeEffectTargetKind::Window
        ) | (
            NativeEffectUpdateKind::Layers,
            NativeEffectTargetKind::Layer
        ) | (
            NativeEffectUpdateKind::Popups,
            NativeEffectTargetKind::Popup
        )
    )
}

fn native_shader_uniform_value(
    value_len: u32,
    x: f64,
    y: f64,
    z: f64,
    w: f64,
) -> Result<shojiwm_lib::ssd::ShaderUniformValue, std::io::Error> {
    let values = [x, y, z, w].map(|value| value as f32);
    if values
        .iter()
        .take(value_len as usize)
        .any(|value| !value.is_finite())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "shader uniform values must be finite",
        ));
    }
    match value_len {
        1 => Ok(shojiwm_lib::ssd::ShaderUniformValue::Float(values[0])),
        2 => Ok(shojiwm_lib::ssd::ShaderUniformValue::Vec2([
            values[0], values[1],
        ])),
        3 => Ok(shojiwm_lib::ssd::ShaderUniformValue::Vec3([
            values[0], values[1], values[2],
        ])),
        4 => Ok(shojiwm_lib::ssd::ShaderUniformValue::Vec4(values)),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "shader uniform length must be between 1 and 4",
        )),
    }
}

fn native_shader_uniform_array_value(
    element_width: u32,
    values: &[f32],
) -> Result<shojiwm_lib::ssd::ShaderUniformValue, std::io::Error> {
    let width = element_width as usize;
    if !(1..=4).contains(&width) || values.is_empty() || !values.len().is_multiple_of(width) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "shader uniform array must be non-empty and divisible by its 1-4 component width",
        ));
    }
    if values.iter().any(|value| !value.is_finite()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "shader uniform array values must be finite",
        ));
    }
    Ok(match width {
        1 => shojiwm_lib::ssd::ShaderUniformValue::FloatArray(values.to_vec()),
        2 => shojiwm_lib::ssd::ShaderUniformValue::Vec2Array(
            values.chunks_exact(2).map(|v| [v[0], v[1]]).collect(),
        ),
        3 => shojiwm_lib::ssd::ShaderUniformValue::Vec3Array(
            values.chunks_exact(3).map(|v| [v[0], v[1], v[2]]).collect(),
        ),
        4 => shojiwm_lib::ssd::ShaderUniformValue::Vec4Array(
            values
                .chunks_exact(4)
                .map(|v| [v[0], v[1], v[2], v[3]])
                .collect(),
        ),
        _ => unreachable!(),
    })
}

fn set_pending_native_response(
    slot: &Mutex<Option<EmbeddedRuntimeResponse>>,
    response: EmbeddedRuntimeResponse,
) -> Result<(), std::io::Error> {
    let mut slot = slot
        .lock()
        .map_err(|_| std::io::Error::other("native response builder is poisoned"))?;
    if slot.is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "a native response is already being built",
        ));
    }
    *slot = Some(response);
    Ok(())
}

/// The host of the compositor this isolate serves. Kept in the isolate's op
/// state rather than `WAKE_HOST`, which belongs to whichever runtime started last.
fn isolate_host(state: &OpState) -> Option<shojiwm_lib::runtime_api::RuntimeHost> {
    state
        .try_borrow::<shojiwm_lib::runtime_api::RuntimeHost>()
        .cloned()
}

/// `COMPOSITOR.cursor.setPosition`: sent like any other host side effect, so it works
/// from key bindings, IPC handlers and timers alike.
#[op2]
fn op_shoji_cursor_set_position(
    state: &mut OpState,
    #[serde] target: shojiwm_lib::cursor::RuntimeCursorPositionTarget,
) {
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::CursorPosition(
            target,
        ));
    }
}

/// `COMPOSITOR.power`: `takeOver` (`action` is `"take-over"`, with `lid`), or a
/// logind action such as `"suspend"`. Sent like any other host side effect.
#[op2(fast)]
fn op_shoji_power(
    state: &mut OpState,
    #[string] action: &str,
    lid: bool,
) -> Result<(), std::io::Error> {
    use shojiwm_lib::power::{PowerAction, RuntimePowerRequest};
    let request = if action == "take-over" {
        RuntimePowerRequest::TakeOver { lid }
    } else {
        RuntimePowerRequest::Perform(PowerAction::parse(action).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("unknown power action `{action}`"),
            )
        })?)
    };
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::Power(request));
    }
    Ok(())
}

/// `COMPOSITOR.quit`.
#[op2(fast)]
fn op_shoji_quit(state: &mut OpState) {
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::Quit);
    }
}

/// `COMPOSITOR.reload`.
#[op2(fast)]
fn op_shoji_reload(state: &mut OpState) {
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::Reload);
    }
}

/// `COMPOSITOR.portal.onSourcePick`'s answer to pick `id`: `kind` is
/// `"source"` (with `source`, an output name or window id), `"cancelled"` or
/// `"unhandled"`.
#[op2(fast)]
fn op_shoji_source_pick_result(
    state: &mut OpState,
    id: f64,
    #[string] kind: &str,
    #[string] source: &str,
) -> Result<(), std::io::Error> {
    use shojiwm_lib::source_pick::SourcePickAnswer;
    let answer = match kind {
        "source" => SourcePickAnswer::Source(source.to_owned()),
        "cancelled" => SourcePickAnswer::Cancelled,
        "unhandled" => SourcePickAnswer::Unhandled,
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("unknown source pick answer `{other}`"),
            ));
        }
    };
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::SourcePickResult {
            id: id as u64,
            answer,
        });
    }
    Ok(())
}

/// `COMPOSITOR.cursor.getPosition`: the compositor publishes the cursor after every
/// pointer motion, so this reads it without a round trip.
#[op2]
#[serde]
fn op_shoji_cursor_position(
    state: &mut OpState,
) -> Option<shojiwm_lib::cursor::CursorPositionSnapshot> {
    isolate_host(state)?.cursor_position()
}

/// `COMPOSITOR.cursor.overrideKind`: a CSS cursor name, `none` to hide the
/// cursor, or `null` to give the cursor back to the clients.
#[op2]
fn op_shoji_cursor_override(
    state: &mut OpState,
    #[string] kind: Option<String>,
) -> Result<(), std::io::Error> {
    let kind = kind
        .as_deref()
        .map(shojiwm_lib::cursor::CursorOverride::parse)
        .transpose()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::CursorOverride(kind));
    }
    Ok(())
}

/// `COMPOSITOR.cursor.setTransform`: rotation in degrees, the two scales and
/// the angle of their axes; the identity stops transforming the cursor.
#[op2(fast)]
fn op_shoji_cursor_transform(
    state: &mut OpState,
    rotate: f64,
    scale_x: f64,
    scale_y: f64,
    scale_axis: f64,
) -> Result<(), std::io::Error> {
    let transform = shojiwm_lib::cursor::CursorTransform {
        rotate,
        scale_x,
        scale_y,
        scale_axis,
    }
    .validated()
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::CursorTransform(
            transform,
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum WireDragViewCommand {
    #[serde(rename_all = "camelCase")]
    Show {
        view_id: u64,
        drag_id: u64,
        max_linger_ms: Option<f64>,
    },
    #[serde(rename_all = "camelCase")]
    Props {
        view_id: u64,
        props: shojiwm_lib::dnd::DragViewProps,
    },
    #[serde(rename_all = "camelCase")]
    Content {
        view_id: u64,
        tree: Option<WireDecorationNode>,
    },
    #[serde(rename_all = "camelCase")]
    Dispose { view_id: u64 },
}

/// `drag.show()` and its view's updates.
#[op2]
fn op_shoji_dnd_view(
    state: &mut OpState,
    #[serde] command: WireDragViewCommand,
) -> Result<(), std::io::Error> {
    use shojiwm_lib::dnd::DragViewCommand;
    let command = match command {
        WireDragViewCommand::Show {
            view_id,
            drag_id,
            max_linger_ms,
        } => DragViewCommand::Show {
            view_id,
            drag_id,
            max_linger_ms: max_linger_ms
                .filter(|ms| ms.is_finite())
                .map(|ms| ms.max(0.0) as u64),
        },
        WireDragViewCommand::Props { view_id, props } => DragViewCommand::Props { view_id, props },
        WireDragViewCommand::Content { view_id, tree } => DragViewCommand::Content {
            view_id,
            content: tree
                .map(shojiwm_lib::ssd::DecorationNode::try_from)
                .transpose()
                .map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
                })?,
        },
        WireDragViewCommand::Dispose { view_id } => DragViewCommand::Dispose { view_id },
    };
    if let Some(host) = isolate_host(state) {
        host.send(shojiwm_lib::runtime_api::HostMessage::DragView(command));
    }
    Ok(())
}

extension!(
    shoji_runtime_bridge,
    ops = [
        op_shoji_environment,
        op_shoji_current_dir,
        op_shoji_path_exists,
        op_shoji_remove_unix_socket,
        op_shoji_ipc_listen,
        op_shoji_process_id,
        op_shoji_wake_compositor,
        op_shoji_output_power,
        op_shoji_power,
        op_shoji_quit,
        op_shoji_reload,
        op_shoji_headless_output,
        op_shoji_clear_color,
        op_shoji_input_grab,
        op_shoji_cursor_set_position,
        op_shoji_cursor_position,
        op_shoji_cursor_override,
        op_shoji_cursor_transform,
        op_shoji_dnd_view,
        op_shoji_source_pick_result,
        op_shoji_process_run,
    ],
    objects = [
        ShojiRuntimeBridge,
        RuntimeRequestEnvelope,
        ShojiIpcListener,
        ShojiIpcConnection,
        ShojiProcessRun,
    ],
    esm_entry_point = "ext:shoji_runtime_bridge/native.js",
    esm = [
        dir "src",
        "ext:shoji_runtime_bridge/native.js" = "embedded_runtime.js",
    ],
);

struct ShojiImportProvider {
    package_modules: Vec<(&'static str, String)>,
}

impl ShojiImportProvider {
    fn new(runtime_root: &std::path::Path) -> Result<Self, String> {
        let source_root = runtime_root.join("packages/shoji_wm/src");
        let module_url = |path: &str| {
            ModuleSpecifier::from_file_path(source_root.join(path))
                .map(|specifier| specifier.to_string())
                .map_err(|_| format!("failed to create module URL for {path}"))
        };
        Ok(Self {
            // Match longer public subpaths before the package root.
            package_modules: vec![
                (
                    "shoji_wm/default-composition",
                    module_url("default-composition.tsx")?,
                ),
                (
                    "shoji_wm/jsx-dev-runtime",
                    module_url("jsx-dev-runtime.ts")?,
                ),
                ("shoji_wm/jsx-runtime", module_url("jsx-runtime.ts")?),
                ("shoji_wm/types", module_url("types.ts")?),
                ("shoji_wm/ipc", module_url("ipc.ts")?),
                ("shoji_wm", module_url("index.ts")?),
            ],
        })
    }

    fn rewrite_package_specifiers(&self, mut source: String) -> String {
        for (specifier, replacement) in &self.package_modules {
            source = source.replace(&format!("\"{specifier}\""), &format!("\"{replacement}\""));
            source = source.replace(&format!("'{specifier}'"), &format!("'{replacement}'"));
        }
        source
    }
}

impl ImportProvider for ShojiImportProvider {
    fn resolve(
        &mut self,
        specifier: &ModuleSpecifier,
        _referrer: &str,
        _kind: deno_core::ResolutionKind,
    ) -> Option<Result<ModuleSpecifier, ModuleLoaderError>> {
        if specifier.scheme() != "file" {
            return None;
        }
        let path = specifier.to_file_path().ok()?;
        if path.exists() {
            return None;
        }
        let candidates = [
            path.with_extension("ts"),
            path.with_extension("tsx"),
            path.join("index.ts"),
            path.join("index.tsx"),
        ];
        let resolved = candidates
            .into_iter()
            .find(|candidate| candidate.is_file())?;
        Some(ModuleSpecifier::from_file_path(&resolved).map_err(|_| {
            ModuleLoaderError::generic(format!(
                "failed to resolve TypeScript module {}",
                resolved.display()
            ))
        }))
    }

    fn import(
        &mut self,
        specifier: &ModuleSpecifier,
        _referrer: Option<&ModuleSpecifier>,
        _is_dynamic_import: bool,
    ) -> Option<Result<String, ModuleLoaderError>> {
        if specifier.scheme() != "file" {
            return None;
        }
        let path = match specifier.to_file_path() {
            Ok(path) => path,
            Err(()) => return Some(Err(ModuleLoaderError::not_supported())),
        };
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                return Some(Err(ModuleLoaderError::generic(format!(
                    "failed to load {}: {error}",
                    path.display()
                ))));
            }
        };
        let is_jsx = matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("tsx" | "jsx")
        );
        if is_jsx && !source.contains("@jsxImportSource") {
            Some(Ok(format!("/** @jsxImportSource shoji_wm */\n{source}")))
        } else {
            Some(Ok(source))
        }
    }

    fn post_process(
        &mut self,
        _specifier: &ModuleSpecifier,
        mut source: ModuleSource,
    ) -> Result<ModuleSource, ModuleLoaderError> {
        if let ModuleSourceCode::String(code) = source.code {
            source.code =
                ModuleSourceCode::String(self.rewrite_package_specifiers(code.to_string()).into());
        }
        Ok(source)
    }
}

pub struct EmbeddedRuntime {
    overlay_owner: Arc<AtomicBool>,
    requests: Option<tokio::sync::mpsc::UnboundedSender<BridgeRequest>>,
    responses: Receiver<EmbeddedRuntimeResponse>,
    composition_updates: Arc<Mutex<HashMap<u64, NativeCompositionUpdate>>>,
    effect_updates: Arc<Mutex<HashMap<u64, NativeEffectUpdate>>>,
    effect_state_cache: Mutex<NativeEffectStateCache>,
    // read only via the #[cfg(test)] accessor below
    #[cfg_attr(not(test), allow(dead_code))]
    effect_uniform_patch_count: Arc<AtomicU32>,
    schedule: PublishedSchedule,
    worker: Option<JoinHandle<()>>,
    worker_error: Arc<Mutex<Option<String>>>,
}

#[derive(Debug, Clone)]
struct CachedPopupEffect {
    effects: Option<WindowEffectConfig>,
    surface_policy: Option<SurfacePolicy>,
}

#[derive(Debug, Default)]
struct NativeEffectStateCache {
    background: Option<BackgroundEffectConfig>,
    windows: HashMap<String, Option<WindowEffectConfig>>,
    layers: HashMap<String, Option<WindowEffectConfig>>,
    popups: HashMap<String, CachedPopupEffect>,
}

fn resolve_native_effect_update(
    cache: &mut NativeEffectStateCache,
    update: NativeEffectUpdate,
) -> Result<ResolvedNativeEffectUpdate, String> {
    match update {
        NativeEffectUpdate::Background(effect) => {
            cache.background = effect.clone();
            Ok(ResolvedNativeEffectUpdate {
                update: NativeEffectUpdate::Background(effect),
                uniform_only: false,
            })
        }
        NativeEffectUpdate::Window { window_id, effects } => {
            cache.windows.insert(window_id.clone(), effects.clone());
            Ok(ResolvedNativeEffectUpdate {
                update: NativeEffectUpdate::Window { window_id, effects },
                uniform_only: false,
            })
        }
        NativeEffectUpdate::Layers(assignments) => {
            for assignment in &assignments {
                cache
                    .layers
                    .insert(assignment.layer_id.clone(), assignment.effects.clone());
            }
            Ok(ResolvedNativeEffectUpdate {
                update: NativeEffectUpdate::Layers(assignments),
                uniform_only: false,
            })
        }
        NativeEffectUpdate::Popups(assignments) => {
            for assignment in &assignments {
                cache.popups.insert(
                    assignment.popup_id.clone(),
                    CachedPopupEffect {
                        effects: assignment.effects.clone(),
                        surface_policy: assignment.surface_policy,
                    },
                );
            }
            Ok(ResolvedNativeEffectUpdate {
                update: NativeEffectUpdate::Popups(assignments),
                uniform_only: false,
            })
        }
        NativeEffectUpdate::UniformPatches(batch) => {
            for patch in &batch.patches {
                apply_native_effect_uniform_patch(cache, patch)?;
            }
            Ok(ResolvedNativeEffectUpdate {
                update: materialize_native_effect_patch_batch(cache, batch)?,
                uniform_only: true,
            })
        }
    }
}

fn materialize_native_effect_patch_batch(
    cache: &NativeEffectStateCache,
    batch: NativeEffectUniformPatchBatch,
) -> Result<NativeEffectUpdate, String> {
    match batch.kind {
        NativeEffectUpdateKind::Background => {
            Ok(NativeEffectUpdate::Background(cache.background.clone()))
        }
        NativeEffectUpdateKind::Window => {
            let window_id = batch
                .target_ids
                .first()
                .ok_or_else(|| "window effect patch batch has no target".to_owned())?
                .clone();
            let effects = cache
                .windows
                .get(&window_id)
                .cloned()
                .ok_or_else(|| format!("window effect cache is missing: {window_id}"))?;
            Ok(NativeEffectUpdate::Window { window_id, effects })
        }
        NativeEffectUpdateKind::Layers => batch
            .target_ids
            .into_iter()
            .map(|layer_id| {
                let effects = cache
                    .layers
                    .get(&layer_id)
                    .cloned()
                    .ok_or_else(|| format!("layer effect cache is missing: {layer_id}"))?;
                Ok(NativeLayerEffectAssignment { layer_id, effects })
            })
            .collect::<Result<Vec<_>, String>>()
            .map(NativeEffectUpdate::Layers),
        NativeEffectUpdateKind::Popups => batch
            .target_ids
            .into_iter()
            .map(|popup_id| {
                let cached = cache
                    .popups
                    .get(&popup_id)
                    .cloned()
                    .ok_or_else(|| format!("popup effect cache is missing: {popup_id}"))?;
                Ok(NativePopupEffectAssignment {
                    popup_id,
                    effects: cached.effects,
                    surface_policy: cached.surface_policy,
                })
            })
            .collect::<Result<Vec<_>, String>>()
            .map(NativeEffectUpdate::Popups),
    }
}

fn apply_native_effect_uniform_patch(
    cache: &mut NativeEffectStateCache,
    patch: &NativeEffectUniformPatch,
) -> Result<(), String> {
    let effect = match patch.target_kind {
        NativeEffectTargetKind::Background => {
            if patch.effect_slot != NativeEffectSlotKind::Background {
                return Err("background effect patch has a window effect slot".to_owned());
            }
            &mut cache
                .background
                .as_mut()
                .ok_or_else(|| "background effect cache is missing".to_owned())?
                .effect
        }
        NativeEffectTargetKind::Window => {
            let effects = cache
                .windows
                .get_mut(&patch.target_id)
                .and_then(Option::as_mut)
                .ok_or_else(|| format!("window effect cache is missing: {}", patch.target_id))?;
            effect_for_window_slot_mut(effects, patch.effect_slot)?
        }
        NativeEffectTargetKind::Layer => {
            let effects = cache
                .layers
                .get_mut(&patch.target_id)
                .and_then(Option::as_mut)
                .ok_or_else(|| format!("layer effect cache is missing: {}", patch.target_id))?;
            effect_for_window_slot_mut(effects, patch.effect_slot)?
        }
        NativeEffectTargetKind::Popup => {
            let effects = cache
                .popups
                .get_mut(&patch.target_id)
                .and_then(|cached| cached.effects.as_mut())
                .ok_or_else(|| format!("popup effect cache is missing: {}", patch.target_id))?;
            effect_for_window_slot_mut(effects, patch.effect_slot)?
        }
    };
    let shader = effect_shader_stage_mut(effect, &patch.shader_path)
        .ok_or_else(|| "effect shader uniform path no longer exists".to_owned())?;
    let current = shader
        .uniforms
        .get_mut(&patch.name)
        .ok_or_else(|| format!("effect shader uniform is missing: {}", patch.name))?;
    if !current.shape_matches(&patch.value) {
        return Err(format!(
            "effect shader uniform shape changed without a structural update: {}",
            patch.name
        ));
    }
    *current = patch.value.clone();
    Ok(())
}

fn effect_for_window_slot_mut(
    effects: &mut WindowEffectConfig,
    slot: NativeEffectSlotKind,
) -> Result<&mut CompiledEffect, String> {
    let slot = match slot {
        NativeEffectSlotKind::Behind => effects.behind.as_mut(),
        NativeEffectSlotKind::BehindRootSurface => effects.behind_root_surface.as_mut(),
        NativeEffectSlotKind::InFront => effects.in_front.as_mut(),
        NativeEffectSlotKind::Replace => effects.replace.as_mut(),
        NativeEffectSlotKind::ReplaceSubsurfaces => effects.replace_subsurfaces.as_mut(),
        NativeEffectSlotKind::BehindSubsurfaces => effects.behind_subsurfaces.as_mut(),
        NativeEffectSlotKind::Background => {
            return Err("window effect patch has a background effect slot".to_owned());
        }
    }
    .ok_or_else(|| "effect assignment slot no longer exists".to_owned())?;
    Ok(&mut slot.effect)
}

fn effect_shader_stage_mut<'a>(
    effect: &'a mut CompiledEffect,
    path: &[NativeEffectShaderPathSegment],
) -> Option<&'a mut ShaderStage> {
    let (head, tail) = path.split_first()?;
    match head {
        NativeEffectShaderPathSegment::Input => {
            effect_input_shader_stage_mut(&mut effect.input, tail)
        }
        NativeEffectShaderPathSegment::Pipeline { index } => {
            effect_stage_shader_stage_mut(effect.pipeline.get_mut(*index)?, tail)
        }
        NativeEffectShaderPathSegment::Texture { .. } => None,
    }
}

fn effect_stage_shader_stage_mut<'a>(
    stage: &'a mut EffectStage,
    path: &[NativeEffectShaderPathSegment],
) -> Option<&'a mut ShaderStage> {
    match stage {
        EffectStage::Shader(shader) => shader_stage_shader_stage_mut(shader, path),
        EffectStage::Blend { input, .. } => effect_input_shader_stage_mut(input, path),
        EffectStage::Unit(effect) => effect_shader_stage_mut(effect, path),
        EffectStage::RenderTo { effect, .. } => effect_shader_stage_mut(effect, path),
        _ => None,
    }
}

fn effect_input_shader_stage_mut<'a>(
    input: &'a mut EffectInput,
    path: &[NativeEffectShaderPathSegment],
) -> Option<&'a mut ShaderStage> {
    match input {
        EffectInput::Shader(shader) => shader_stage_shader_stage_mut(shader, path),
        _ => None,
    }
}

fn shader_stage_shader_stage_mut<'a>(
    shader: &'a mut ShaderStage,
    path: &[NativeEffectShaderPathSegment],
) -> Option<&'a mut ShaderStage> {
    let Some((head, tail)) = path.split_first() else {
        return Some(shader);
    };
    let NativeEffectShaderPathSegment::Texture { name } = head else {
        return None;
    };
    effect_input_shader_stage_mut(shader.textures.get_mut(name)?, tail)
}

pub struct EmbeddedRuntimeExitStatus {
    code: i32,
}

impl EmbeddedRuntimeExitStatus {
    pub fn code(&self) -> Option<i32> {
        Some(self.code)
    }
}

impl EmbeddedRuntime {
    pub fn start(
        script_path: PathBuf,
        config_path: PathBuf,
        working_dir: Option<PathBuf>,
        host: Option<shojiwm_lib::runtime_api::RuntimeHost>,
    ) -> Result<Self, String> {
        let bridge_id = NEXT_BRIDGE_ID.fetch_add(1, Ordering::Relaxed);
        let (request_tx, request_rx) = tokio::sync::mpsc::unbounded_channel();
        let (response_tx, response_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker_error = Arc::new(Mutex::new(None));
        let worker_error_for_thread = Arc::clone(&worker_error);
        let composition_updates = Arc::new(Mutex::new(HashMap::new()));
        let effect_updates = Arc::new(Mutex::new(HashMap::new()));
        let effect_uniform_patch_count = Arc::new(AtomicU32::new(0));
        let schedule = PublishedSchedule::default();
        let overlay_owner = Arc::new(AtomicBool::new(true));
        let overlay_owner_for_thread = overlay_owner.clone();

        bridge_registrations()
            .lock()
            .map_err(|_| "runtime bridge registry is poisoned".to_owned())?
            .insert(
                bridge_id,
                BridgeRegistration {
                    overlay_owner: overlay_owner.clone(),
                    requests: request_rx,
                    responses: response_tx,
                    composition_updates: Arc::clone(&composition_updates),
                    effect_updates: Arc::clone(&effect_updates),
                    effect_uniform_patch_count: Arc::clone(&effect_uniform_patch_count),
                    schedule: Arc::clone(&schedule),
                },
            );

        let worker = match thread::Builder::new()
            .name("shoji-deno-runtime".to_owned())
            .spawn(move || {
                // Frames wait for the config's answers.
                shojiwm_lib::cpu_priority::raise_current_thread("config runtime");
                let result = run_runtime(
                    bridge_id,
                    &script_path,
                    &config_path,
                    working_dir.as_deref(),
                    host,
                    &ready_tx,
                );
                shojiwm_lib::backend::overlay::close_owner(&overlay_owner_for_thread);
                if let Err(error) = result {
                    if let Ok(mut registrations) = bridge_registrations().lock() {
                        registrations.remove(&bridge_id);
                    }
                    if let Ok(mut slot) = worker_error_for_thread.lock() {
                        *slot = Some(error.clone());
                    }
                    let _ = ready_tx.send(Err(error));
                }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                if let Ok(mut registrations) = bridge_registrations().lock() {
                    registrations.remove(&bridge_id);
                }
                return Err(format!("failed to spawn embedded runtime thread: {error}"));
            }
        };

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                overlay_owner,
                requests: Some(request_tx),
                responses: response_rx,
                composition_updates,
                effect_updates,
                effect_state_cache: Mutex::new(NativeEffectStateCache::default()),
                effect_uniform_patch_count,
                schedule,
                worker: Some(worker),
                worker_error,
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                Err("embedded runtime exited before initialization".to_owned())
            }
        }
    }

    pub fn write_request(&self, request: &str) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::Json(request.to_owned()))
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    pub fn write_composition_request(
        &self,
        request: NativeCompositionRequest,
    ) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::Composition(request))
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    pub fn write_effect_request(&self, request: NativeEffectRequest) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::Effect(request))
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    pub fn write_interaction_request(
        &self,
        request: NativeInteractionRequest,
    ) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::Interaction(request))
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    /// What the runtime published since the last call, as host messages.
    pub fn take_published_state(&self) -> Vec<shojiwm_lib::runtime_api::HostMessage> {
        use shojiwm_lib::runtime_api::HostMessage;
        let Ok(mut slot) = self.schedule.lock() else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        if let Some(schedule) = slot.schedule.take() {
            messages.push(HostMessage::Schedule(schedule));
        }
        if let Some(pacing) = slot.frame_pacing.take() {
            messages.push(HostMessage::FramePacing(pacing));
        }
        if let Some(compositions) = slot.output_compositions.take() {
            messages.push(HostMessage::OutputCompositions(compositions));
        }
        if let Some(effect) = slot.background_effect.take() {
            messages.push(HostMessage::BackgroundEffect(effect));
        }
        messages
    }

    pub fn write_scheduler_request(&self, request: NativeSchedulerRequest) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::Scheduler(request))
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    pub fn write_cached_fast_request(
        &self,
        request_id: u64,
        window_id: String,
        force_full_reevaluation: bool,
        now_ms: u64,
    ) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::CachedFast {
                request_id,
                window_id,
                force_full_reevaluation,
                now_ms,
            })
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    pub fn write_scheduler_fast_request(
        &self,
        request_id: u64,
        now_ms: f64,
        output: Option<String>,
        frame_outputs: Vec<String>,
    ) -> Result<(), String> {
        self.requests
            .as_ref()
            .ok_or_else(|| "embedded runtime is closed".to_owned())?
            .send(BridgeRequest::SchedulerFast {
                request_id,
                now_ms,
                output,
                frame_outputs,
            })
            .map_err(|_| self.failure_message("embedded runtime request channel closed"))
    }

    pub fn take_composition_update(
        &self,
        request_id: u64,
    ) -> Result<Option<NativeCompositionUpdate>, String> {
        self.composition_updates
            .lock()
            .map_err(|_| "composition update store is poisoned".to_owned())
            .map(|mut updates| updates.remove(&request_id))
    }

    pub fn take_effect_update(
        &self,
        request_id: u64,
    ) -> Result<Option<ResolvedNativeEffectUpdate>, String> {
        let update = self
            .effect_updates
            .lock()
            .map_err(|_| "effect update store is poisoned".to_owned())
            .map(|mut updates| updates.remove(&request_id))?;
        let Some(update) = update else {
            return Ok(None);
        };
        let mut cache = self
            .effect_state_cache
            .lock()
            .map_err(|_| "effect state cache is poisoned".to_owned())?;
        resolve_native_effect_update(&mut cache, update).map(Some)
    }

    #[cfg(test)]
    pub fn effect_uniform_patch_count(&self) -> u32 {
        self.effect_uniform_patch_count.load(Ordering::Relaxed)
    }

    pub fn read_response(&self) -> Result<Option<EmbeddedRuntimeResponse>, String> {
        match self.responses.recv() {
            Ok(response) => Ok(Some(response)),
            Err(_) => {
                // The V8 runtime drops its response sender immediately before
                // the worker records the terminal error. Give that hand-off a
                // short bounded window so callers receive the real JS/op error
                // instead of a misleading clean EOF.
                for _ in 0..20 {
                    if let Some(error) = self
                        .worker_error
                        .lock()
                        .ok()
                        .and_then(|error| error.clone())
                    {
                        return Err(error);
                    }
                    thread::sleep(std::time::Duration::from_millis(1));
                }
                Ok(None)
            }
        }
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<EmbeddedRuntimeExitStatus>> {
        let Some(worker) = self.worker.as_ref() else {
            return Ok(Some(EmbeddedRuntimeExitStatus { code: 0 }));
        };
        if !worker.is_finished() {
            return Ok(None);
        }
        let worker = self.worker.take().expect("worker checked above");
        let code = if worker.join().is_ok() { 0 } else { -1 };
        Ok(Some(EmbeddedRuntimeExitStatus { code }))
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        shojiwm_lib::backend::overlay::close_owner(&self.overlay_owner);
        self.requests.take();
        Ok(())
    }

    pub fn wait(&mut self) -> std::io::Result<EmbeddedRuntimeExitStatus> {
        shojiwm_lib::backend::overlay::close_owner(&self.overlay_owner);
        self.requests.take();
        let code = self
            .worker
            .take()
            .map(|worker| if worker.join().is_ok() { 0 } else { -1 })
            .unwrap_or_default();
        Ok(EmbeddedRuntimeExitStatus { code })
    }

    fn failure_message(&self, fallback: &str) -> String {
        self.worker_error
            .lock()
            .ok()
            .and_then(|error| error.clone())
            .unwrap_or_else(|| fallback.to_owned())
    }
}

impl Drop for EmbeddedRuntime {
    fn drop(&mut self) {
        shojiwm_lib::backend::overlay::close_owner(&self.overlay_owner);
        self.requests.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_runtime(
    bridge_id: u32,
    script_path: &PathBuf,
    config_path: &std::path::Path,
    working_dir: Option<&std::path::Path>,
    host: Option<shojiwm_lib::runtime_api::RuntimeHost>,
    ready: &mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    #[cfg(test)]
    let _test_dir = TestRuntimeDir::new(bridge_id)
        .map_err(|error| format!("failed to isolate test runtime: {error}"))?;
    let runtime_working_dir = working_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
    RUNTIME_CURRENT_DIR.with(|path| {
        *path.borrow_mut() = runtime_working_dir.clone();
    });

    let runtime_root = script_path
        .parent()
        .and_then(std::path::Path::parent)
        .ok_or_else(|| {
            format!(
                "failed to derive TypeScript runtime root from {}",
                script_path.display()
            )
        })?;
    // Two runtimes created at once race inside deno_core, and the loser's first
    // dynamic `import()` rejects with no value, which reaches the caller as
    // `loadRuntimeConfig` failing with the bare string "undefined". Only isolate
    // creation and the entry module load are serialised; the guard is released
    // before the runtime serves requests.
    static RUNTIME_INIT_LOCK: Mutex<()> = Mutex::new(());
    let init_guard = RUNTIME_INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let module = Module::load(script_path)
        .map_err(|error| format!("failed to read {}: {error}", script_path.display()))?;
    let mut runtime = Runtime::new(RuntimeOptions {
        extensions: vec![shoji_runtime_bridge::init()],
        import_provider: Some(Box::new(ShojiImportProvider::new(runtime_root)?)),
        ..Default::default()
    })
    .map_err(|error| format!("failed to create RustyScript runtime: {error}"))?;
    if let Some(host) = host {
        runtime.deno_runtime().op_state().borrow_mut().put(host);
    }

    runtime
        .set_current_dir(&runtime_working_dir)
        .map_err(|error| format!("failed to set runtime working directory: {error}"))?;

    let handle = runtime
        .load_module(&module)
        .map_err(|error| format!("failed to load TypeScript runtime: {error:?}"))?;
    drop(init_guard);

    ready
        .send(Ok(()))
        .map_err(|_| "runtime owner disappeared during initialization".to_owned())?;

    let result = runtime
        .call_function::<()>(
            Some(&handle),
            "runEmbeddedRuntime",
            json_args!(config_path.to_string_lossy(), bridge_id),
        )
        .map_err(|error| format!("embedded TypeScript runtime failed: {error}"));

    // Hot-reload spins up a brand-new isolate per reload rather than
    // resetting this one in place, and a plain Drop leaves freed heap pages
    // in V8's own arena instead of returning them to the OS. Hint V8 to
    // shrink its heap before `runtime` drops here, so this isolate's peak
    // doesn't linger past its own teardown.
    runtime
        .deno_runtime()
        .v8_isolate()
        .low_memory_notification();

    result
}

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    os::unix::net::UnixStream,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::memory::MemoryRenderBuffer,
    backend::{drm::DrmNode, session::libseat::LibSeatSession},
    desktop::{
        LayerSurface, PopupKind, PopupManager, Space, Window, WindowSurfaceType,
        find_popup_root_surface, layer_map_for_output, utils::under_from_surface_tree,
    },
    input::{
        Seat, SeatState,
        keyboard::ModifiersState,
        pointer::{CursorIcon, CursorImageStatus},
    },
    output::{Mode as OutputMode, Output, Scale as OutputScale},
    reexports::{
        calloop::channel::{Event as ChannelEvent, channel},
        calloop::{
            EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        rustix::net::{
            RecvFlags, recv,
            sockopt::{socket_error, socket_peercred},
        },
        wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::{
            Mode as KdeDecorationMode, OrgKdeKwinServerDecorationManager,
        },
        wayland_server::{
            Display, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason, GlobalId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{
        Clock, IsAlive, Logical, Monotonic, Physical, Point, Rectangle, SERIAL_COUNTER, Scale,
        Transform,
    },
    wayland::{
        background_effect::BackgroundEffectState,
        commit_timing::CommitTimingManagerState,
        compositor::{
            CompositorClientState, CompositorState, Damage, SurfaceAttributes, get_parent,
            with_states,
        },
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufGlobal, DmabufState},
        fifo::FifoManagerState,
        fixes::FixesState,
        fractional_scale::FractionalScaleManagerState,
        idle_inhibit::IdleInhibitManagerState,
        idle_notify::IdleNotifierState,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        pointer_gestures::PointerGesturesState,
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        selection::{
            data_device::DataDeviceState, ext_data_control::DataControlState as ExtDataControlState,
            primary_selection::PrimarySelectionState, wlr_data_control::DataControlState,
        },
        session_lock::{LockSurface, SessionLockManagerState},
        shell::kde::decoration::KdeDecorationState,
        shell::wlr_layer::Layer as WlrLayer,
        shell::wlr_layer::WlrLayerShellState,
        shell::xdg::{XdgShellState, decoration::XdgDecorationState},
        shm::ShmState,
        single_pixel_buffer::SinglePixelBufferState,
        socket::ListeningSocketSource,
        text_input::TextInputManagerState,
        viewporter::ViewporterState,
        xdg_activation::XdgActivationState,
        xwayland_shell::XWaylandShellState,
    },
    xwayland::{X11Wm, XWayland, XWaylandEvent},
};
use xcursor::parser::Image;

use crate::activation_environment::{
    publish_activation_environment, withdraw_activation_environment_keys,
};
use crate::backend::tty::{
    apply_tty_output_mode, tty_connected_outputs, tty_output_available_modes,
};
use crate::backend::visual::{inverse_transform_point, transformed_rect, transformed_root_rect};
use crate::runtime_api::{
    HostMessage, ReloadPreparation, RuntimeBoot, RuntimeError, RuntimeHandle, RuntimeHost,
};
use crate::runtime_input::{
    RuntimeInputConfig, RuntimeInputConfigUpdate, RuntimeInputDeviceSnapshot,
    apply_config_to_libinput_devices, apply_keyboard_config, libinput_device_key,
    snapshot_for_libinput_device,
};
use crate::runtime_key_binding::{
    BuiltinShortcuts, CompiledRuntimeKeyBinding, RuntimeKeyBindingConfigUpdate,
    RuntimeKeyBindingEntry, compile_runtime_key_bindings,
};
use crate::runtime_pointer::{
    RuntimePointerConfigUpdate, RuntimePointerModifier, parse_runtime_pointer_modifier,
};
use crate::runtime_process::{
    ManagedRuntimeService, RuntimeProcessAction, RuntimeProcessConfigUpdate, RuntimeProcessEntry,
    RuntimeProcessReloadPolicy, RuntimeProcessRestartPolicy, RuntimeProcessRunPolicy,
    kill_runtime_service, should_restart_service, spawn_runtime_process,
};
use crate::runtime_workspace::RuntimeWorkspaceConfigUpdate;
use crate::ssd::{
    BackgroundEffectConfig, DecorationInteractionSnapshot, DecorationInteractionTarget,
    DecorationPointerMoveAsyncInvocation, LogicalPoint, LogicalRect,
    ManagedWindowAnimationSnapshot, OutputModeSnapshot, OutputPositionSnapshot,
    RuntimeEventConfigUpdate, WaylandOutputSnapshot, WaylandWindowSnapshot, WindowDecorationState,
    WindowPositionSnapshot,
};
use crate::xwayland_satellite::{
    EmbeddedSatellite, SatelliteEvent, SatelliteInstance, SatelliteMode,
    reserve_embedded_satellite, satellite_mode, spawn_external_satellite,
};
use crate::{
    backend::{
        async_assets::{AsyncAssetResult, spawn_async_asset_worker},
        icon::IconRasterizer,
        snapshot::{ClosingWindowSnapshot, LiveWindowSnapshot},
        text::TextRasterizer,
        tty::BackendData,
    },
    config::{
        DisplayConfig, RuntimeDisplayConfigUpdate, RuntimeDisplayModePreference,
        RuntimeOutputConfig, RuntimeOutputMode, RuntimeOutputPositionPreference,
    },
    cursor::Cursor,
    drawing::PointerElement,
};
use tracing::{debug, error, info, warn};

const WAYLAND_CLIENT_MAX_BUFFER_SIZE: usize = 1024 * 1024;
/// How long the "hot reload is not available" notice stays on screen.
const HOT_RELOAD_UNAVAILABLE_NOTICE_DURATION: Duration = Duration::from_secs(3);

fn runtime_dirty_debug_enabled() -> bool {
    use std::sync::OnceLock;

    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("SHOJI_RUNTIME_DIRTY_DEBUG")
            .or_else(|| std::env::var_os("SHOJI_SSD_SUPPRESSION_DEBUG"))
            .is_some_and(|value| value != "0" && !value.is_empty())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedDamageRect {
    pub owner: String,
    pub rect: LogicalRect,
}

#[derive(Debug, Clone)]
pub struct RuntimeGestureSwipeState {
    pub fingers: u32,
    pub total_x: f64,
    pub total_y: f64,
    pub last_timestamp: u64,
    pub velocity_x: f64,
    pub velocity_y: f64,
    /// Began while an input grab was held: the whole gesture goes to the grab.
    pub grabbed: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct RuntimeGesturePinchState {
    pub fingers: u32,
    /// The last scale reported.
    pub scale: f64,
    /// Began while an input grab was held: the whole gesture goes to the grab.
    pub grabbed: bool,
    /// The config consumed it: clients get nothing more of this gesture.
    pub consumed: bool,
}

/// Per-surface marker tracking whether we have already reinterpreted the cursor
/// hotspot for an oversized cursor buffer (Xwayland HiDPI workaround). Reset in
/// `SeatHandler::cursor_image` whenever a new cursor surface is set, applied at
/// most once per set_cursor cycle in the commit handler.
#[derive(Debug, Default)]
pub struct CursorOverrideApplied {
    pub applied: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct PopupLatencyDebugState {
    pub surface_id: u32,
    pub created_at: Duration,
    pub committed_at: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
pub struct RightClickDebugState {
    pub pressed_at: Option<Duration>,
    pub released_at: Option<Duration>,
    pub location: Option<Point<f64, Logical>>,
}

#[derive(Clone, Default)]
pub struct PointerContents {
    pub surface: Option<(WlSurface, Point<f64, Logical>)>,
    pub layer: Option<LayerSurface>,
}

#[derive(Clone)]
pub struct TrackedDecorationInteractionTarget {
    pub window: Window,
    pub window_id: String,
    pub target: DecorationInteractionTarget,
}

impl TrackedDecorationInteractionTarget {
    pub fn same_node(&self, other: &Self) -> bool {
        self.window_id == other.window_id && self.target.node_id == other.target.node_id
    }
}

#[derive(Clone)]
pub struct PopupLifecycleDebugEntry {
    pub surface: WlSurface,
    pub root_surface_id: Option<u32>,
    pub kind: &'static str,
    pub tracked_at: Duration,
}

#[derive(Debug, Clone)]
pub struct ActiveManagedWindowAnimation {
    pub sequence: u64,
    /// Monotonic clock, fractional milliseconds (see `animation_frame_time_ms`).
    pub started_at_ms: f64,
    pub animation: ManagedWindowAnimationSnapshot,
}

#[derive(Clone)]
pub struct PendingLayerSurface {
    pub output: Output,
    pub layer: LayerSurface,
}

fn popup_lifecycle_debug_enabled() -> bool {
    std::env::var_os("SHOJI_POPUP_LIFECYCLE_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

/// Latency diagnostic (`SHOJI_LATENCY_TRACE=1`), used to break down the
/// pointer input-to-photon time into its waits.
///
/// A pointer input that has been handled but has not yet reached the screen.
/// Only the oldest such input is kept: a render carries every input that
/// arrived before it, so the oldest one measures the full input-to-photon path.
///
/// All three clocks involved are `CLOCK_MONOTONIC` and directly comparable:
/// libinput event timestamps, smithay's `Clock<Monotonic>`, and the DRM page
/// flip's `DrmEventTime::Monotonic`.
#[derive(Debug, Clone, Copy)]
pub struct PendingPointerInput {
    /// Kernel timestamp of the device event, from libinput.
    pub event_time: Duration,
    /// When the compositor finished handling it.
    pub handled_at: Duration,
}

/// The clear colour when the config sets none.
pub const DEFAULT_CLEAR_COLOR: [f32; 4] = [0.08, 0.10, 0.13, 1.0];

pub struct ShojiWM {
    pub start_time: std::time::Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,

    pub space: Space<Window>,
    /// Every xdg toplevel's window, from `new_toplevel` to `toplevel_destroyed`. The close path
    /// finds its window here, not in `space`: a window is dead once its `wl_surface` is, and a
    /// client may destroy that before the `xdg_toplevel` (or never destroy the latter, and
    /// exit). A `space.refresh()` between the two has already dropped the dead window from the
    /// space. The window's taskbar handles, decoration state and runtime entry must still go.
    pub xdg_toplevel_windows: Vec<Window>,
    pub loop_signal: LoopSignal,
    pub loop_handle: LoopHandle<'static, ShojiWM>,

    // Smithay State
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub xdg_activation_state: XdgActivationState,
    pub xdg_decoration_state: XdgDecorationState,
    pub kde_decoration_state: KdeDecorationState,
    pub shm_state: ShmState,
    pub cursor_shape_manager_state: CursorShapeManagerState,
    pub output_manager_state: OutputManagerState,
    pub presentation_state: PresentationState,
    pub fifo_manager_state: FifoManagerState,
    pub commit_timing_manager_state: CommitTimingManagerState,
    pub viewporter_state: ViewporterState,
    pub fractional_scale_manager_state: FractionalScaleManagerState,
    pub screencopy_state: crate::protocols::screencopy::ScreencopyManagerState,
    pub tearing_control_state: crate::protocols::tearing_control::TearingControlManagerState,
    pub output_power_manager_state: crate::protocols::output_power::OutputPowerManagerState,
    pub gamma_control_manager_state: crate::protocols::gamma_control::GammaControlManagerState,
    pub toplevel_drag_manager_state: crate::protocols::toplevel_drag::ToplevelDragManagerState,
    /// Gamma ramps a wlr-gamma-control client set, by output name.
    pub gamma_ramps: HashMap<String, Vec<u16>>,
    /// Outputs whose panel is switched off (DPMS), by name; see [`crate::output_power`].
    pub powered_off_outputs: HashMap<String, crate::output_power::PoweredOffOutput>,
    /// Outputs with no connector, in the order made (see [`crate::headless_output`]).
    pub headless_outputs: Vec<Output>,
    pub color_management_state: crate::protocols::color_management::ColorManagementState,
    pub foreign_toplevel_list_state:
        smithay::wayland::foreign_toplevel_list::ForeignToplevelListState,
    pub wlr_foreign_toplevel_manager_state:
        crate::wlr_foreign_toplevel::WlrForeignToplevelManagerState,
    /// KDE's taskbar protocol, for plasmashell.
    pub plasma_window_management_state:
        crate::plasma_window_management::PlasmaWindowManagementState,
    /// KDE's virtual desktops, for plasmashell's Pager.
    pub plasma_virtual_desktop_state: crate::plasma_virtual_desktop::PlasmaVirtualDesktopState,
    pub plasma_shell_state: crate::protocols::plasma_shell::PlasmaShellState,
    pub ext_workspace_manager_state: crate::workspace_manager::ExtWorkspaceManagerState,
    pub image_capture_source_state: smithay::wayland::image_capture_source::ImageCaptureSourceState,
    pub output_capture_source_state:
        smithay::wayland::image_capture_source::OutputCaptureSourceState,
    pub toplevel_capture_source_state:
        smithay::wayland::image_capture_source::ToplevelCaptureSourceState,
    pub image_copy_capture_state: smithay::wayland::image_copy_capture::ImageCopyCaptureState,
    pub idle_notifier_state: IdleNotifierState<ShojiWM>,
    pub idle_inhibit_manager_state: IdleInhibitManagerState,
    pub idle_inhibited_surfaces: Vec<WlSurface>,
    pub active_idle_inhibit_labels: Vec<String>,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub session_lock_state: SessionLockManagerState,
    pub session_lock_active: bool,
    /// What every output is cleared to under the scene.
    pub clear_color: [f32; 4],
    /// The lock object holding the current lock. While it is alive no other
    /// client may lock (ext-session-lock-v1), which is what keeps a second
    /// client from locking and then unlocking someone else's lock. `None` while
    /// unlocked, and while started locked until the first locker takes over.
    /// The config's first enable ran; `start_session_locked` no longer applies.
    pub initial_config_enabled: bool,
    pub session_locker: Option<smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1>,
    pub session_lock_surfaces: HashMap<String, LockSurface>,
    /// Live capture sessions, kept alive so dropping doesn't auto-send
    /// `stopped` to clients. Keyed by source id.
    pub image_copy_capture_sessions:
        std::collections::HashMap<usize, Vec<smithay::wayland::image_copy_capture::Session>>,
    /// Live cursor capture sessions. Each is told where the pointer is on its
    /// source, see `update_cursor_capture_sessions`.
    pub image_copy_cursor_sessions: Vec<smithay::wayland::image_copy_capture::CursorSessionRef>,
    /// Capture frames the client has requested, waiting to be rendered into
    /// during the next backend frame. Drained per-output / per-toplevel by
    /// the render path.
    pub image_copy_capture_pending: Vec<crate::backend::image_copy_capture_render::PendingCapture>,
    pub hyprland_toplevel_export_state:
        crate::protocols::hyprland_toplevel_export::HyprlandToplevelExportState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub alpha_modifier_state: smithay::wayland::alpha_modifier::AlphaModifierState,
    pub fixes_state: FixesState,
    pub seat_state: SeatState<ShojiWM>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub data_control_state: DataControlState,
    /// `ext-data-control-v1`, the standard form of `wlr-data-control`:
    /// clipboard managers such as Vicinae's history bind only this one.
    pub ext_data_control_state: ExtDataControlState,
    pub popups: PopupManager,

    pub seat: Seat<Self>,

    pub tty_backends: HashMap<DrmNode, BackendData>,
    pub tty_session: Option<LibSeatSession>,
    /// GPUs the TTY backend drives. All of them are opened at startup and stay open; one that
    /// failed to open is retried on its next udev change event, see `tty::open_tty_device`.
    pub tty_device_paths: HashMap<DrmNode, std::path::PathBuf>,
    /// The GPU clients render with (the one the linux-dmabuf global advertises). Never closed.
    pub tty_render_node: Option<DrmNode>,
    /// Every GPU of the seat (TTY backend), opened or not, for `COMPOSITOR.gpu`.
    pub tty_gpu_paths: HashMap<DrmNode, std::path::PathBuf>,
    /// What `COMPOSITOR.gpu` reports; see `crate::gpu`.
    pub gpus: Vec<crate::gpu::GpuSnapshot>,
    pub window_decorations: HashMap<Window, WindowDecorationState>,
    pub window_decoration_negotiations: crate::window_decoration::WindowDecorationNegotiationMap,
    pub window_primary_output_names: HashMap<Window, String>,
    pub windows_ready_for_decoration: HashSet<String>,
    pub pending_xdg_state_configure_window_ids: HashSet<String>,
    /// Windows whose xdg `Maximized` state is being withheld because they are
    /// fullscreen. The config keeps its own maximized flag across fullscreen;
    /// the protocol state gets it back when fullscreen ends. See
    /// `set_xdg_maximized_hint`.
    pub fullscreen_suppressed_maximized_window_ids: HashSet<String>,
    pub live_window_snapshots: HashMap<String, LiveWindowSnapshot>,
    pub live_window_snapshot_trackers:
        HashMap<String, smithay::backend::renderer::damage::OutputDamageTracker>,
    pub complete_window_snapshots: HashMap<String, LiveWindowSnapshot>,
    pub complete_window_snapshot_trackers:
        HashMap<String, smithay::backend::renderer::damage::OutputDamageTracker>,
    pub closing_window_snapshots: HashMap<String, ClosingWindowSnapshot>,
    pub snapshot_dirty_window_ids: HashSet<String>,
    pub transform_snapshot_window_ids: HashSet<String>,
    pub window_commit_times: HashMap<Window, std::time::Duration>,
    pub scene_generation: u64,
    pub window_scene_generation: u64,
    pub lower_layer_scene_generation: u64,
    pub upper_layer_scene_generation: u64,
    pub window_source_damage: Vec<OwnedDamageRect>,
    pub lower_layer_source_damage: Vec<OwnedDamageRect>,
    pub upper_layer_source_damage: Vec<OwnedDamageRect>,
    /// Global rect of each mapped layer surface at its last commit, keyed by
    /// `layer_runtime_id`. A commit that moves or resizes the surface damages both
    /// rects instead of just what the client damaged.
    pub layer_source_rects: HashMap<String, LogicalRect>,
    pub pending_decoration_damage: crate::backend::damage::PendingDamage,
    pub config_runtime: RuntimeHandle,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    /// The nested (winit) session's check for `dmabuf_imported`: imports the buffer with the
    /// winit renderer. There are no tty backends to try it on there.
    pub winit_dmabuf_import:
        Option<Box<dyn FnMut(&smithay::backend::allocator::dmabuf::Dmabuf) -> bool>>,
    /// The nested (winit) session's renderer, for close snapshots taken between redraws
    /// (`backend::capture_live_snapshot_for_close`).
    pub winit_backend: Option<
        std::rc::Rc<
            std::cell::RefCell<
                smithay::backend::winit::WinitGraphicsBackend<
                    smithay::backend::renderer::gles::GlesRenderer,
                >,
            >,
        >,
    >,
    /// `linux-drm-syncobj-v1` (explicit sync). `None` when the primary GPU cannot wait on
    /// syncobj timelines. Without this, drivers that provide no implicit dma-buf fences (the
    /// NVIDIA proprietary driver) let the compositor sample a client buffer before the client
    /// finished rendering into it: a freshly allocated, still-zeroed buffer then shows up as a
    /// fully transparent window for one frame.
    pub drm_syncobj_state: Option<smithay::wayland::drm_syncobj::DrmSyncobjState>,
    /// Whether every GPU in the system takes part in implicit dma-buf sync, so that an
    /// implicit-sync client buffer is protected from being re-rendered while we still read it
    /// without holding it past the render. Conservatively `false` until the TTY backend has
    /// checked the GPUs' drivers; see `collect_client_buffers_for_hold`.
    pub implicit_sync_trusted: bool,
    pub background_effect_state: BackgroundEffectState,
    /// Whether frames record their damage for the blink overlay: on while either
    /// `damage_blink_forced` or `COMPOSITOR.debug.damageBlink` is. Change it through
    /// `set_damage_blink_runtime`, which clears what is still on screen when it turns off.
    pub damage_blink_enabled: bool,
    /// Set by `--damage-blink` or `SHOJI_DAMAGE_BLINK`; the config cannot turn it off.
    pub damage_blink_forced: bool,
    pub damage_blink_visible: HashMap<String, Vec<LogicalRect>>,
    pub damage_blink_pending: HashMap<String, Vec<LogicalRect>>,
    /// Outputs whose blink tracker has not seen a frame since blinking turned on; their
    /// first frame only catches it up.
    pub damage_blink_catching_up: std::collections::HashSet<String>,
    pub runtime_poll_dirty: bool,
    pub runtime_dirty_window_ids: std::collections::HashSet<String>,
    /// Windows marked dirty while a decoration refresh pass runs (by a host
    /// message it drains, say): the pass must not clear them with the
    /// windows it processed earlier, or their changes are never refreshed.
    pub runtime_dirty_marked_during_refresh: Option<std::collections::HashSet<String>>,
    pub runtime_managed_only_window_ids: std::collections::HashSet<String>,
    pub runtime_node_only_window_ids: std::collections::HashSet<String>,
    pub runtime_scheduler_enabled: bool,
    pub runtime_scheduler_kick_generation: u64,
    pub runtime_scheduler_kick_active: bool,
    pub runtime_scheduler_kick_interval_ms: Option<u64>,
    /// When the runtime's next poll falls due (scheduler clock, ms); `None` when unknown.
    /// Lets a rendered frame skip the runtime round trip while nothing is due.
    pub runtime_scheduler_next_due_ms: Option<f64>,
    /// While the TTY backend refreshes an output for a frame it is about to render: that
    /// frame's predicted presentation time (monotonic, fractional ms). Rust-side window
    /// animations sample at it, so each frame shows exactly the progress of the moment it
    /// reaches the screen instead of the moment the render happened to start.
    pub animation_frame_time_ms: Option<f64>,
    /// Per output, the presentation time a frame-driven scheduler tick already ran for,
    /// ahead of the render that will show it (see the TTY backend's queue path).
    pub runtime_scheduler_pretick: HashMap<String, f64>,
    /// When a rendered frame last ticked the runtime scheduler. While frames keep doing
    /// that, the scheduler timers stand down (see `frame_driven_runtime_scheduler_active`).
    pub runtime_scheduler_last_frame_tick_at: Option<Instant>,
    /// The runtime's per-output schedule (`HostMessage::Schedule`); `None` for a runtime
    /// that keeps a single clock, which is ticked on every frame something is due.
    pub runtime_schedule: Option<crate::runtime_api::RuntimeSchedule>,
    /// Outputs the schedule timer already asked to render for their due work; cleared
    /// when the output renders or a new schedule arrives (see `arm_runtime_schedule_timer`).
    pub runtime_schedule_redraws_requested: std::collections::HashSet<String>,
    pub runtime_schedule_timer_generation: u64,
    /// When the schedule timer last ran a wall-clock tick (monotonic ms); see
    /// `next_runtime_schedule_wake_ms`.
    pub runtime_schedule_last_timer_tick_ms: Option<f64>,
    /// Outputs to render on the next pass when no redraw of every output is pending
    /// (`schedule_output_redraw`).
    pub pending_output_redraws: std::collections::HashSet<String>,
    /// A redraw of every output is pending (`schedule_redraw`).
    pub redraw_all_outputs: bool,
    /// Per-output frame pacing from the config (`COMPOSITOR.rendering.framePacing`).
    pub frame_pacing: crate::frame_pacing::FramePacingConfig,
    pub runtime_animation_outputs: std::collections::HashSet<String>,
    pub runtime_output_globals: HashMap<String, GlobalId>,
    /// Per-output color mode/signal state, keyed by output name (tty only).
    pub output_color: HashMap<String, crate::color::OutputColorState>,
    /// Per-output fp16 composite + PQ encode state for HDR10 outputs.
    pub hdr_pipelines: HashMap<String, crate::backend::hdr_pipeline::HdrPipeline>,
    /// Per-output PQ-encoded cursor images for the hardware cursor on HDR10
    /// outputs.
    pub hdr_cursor_caches: HashMap<String, crate::backend::hdr_cursor::HdrCursorCache>,
    /// Monitor ICC profiles from the display config (`icc`), by output name.
    /// Applied by the encode stage while the output runs SDR.
    pub output_icc: HashMap<String, std::sync::Arc<crate::color::icc::IccLut>>,
    /// What the log last said about each configured profile (by `IccLut::id`).
    pub output_icc_status: HashMap<String, (u64, crate::backend::tty::IccProfileStatus)>,
    pub managed_window_animations: HashMap<String, BTreeMap<String, ActiveManagedWindowAnimation>>,
    pub managed_window_animation_sequence: u64,
    pub runtime_output_configs: std::collections::BTreeMap<String, RuntimeOutputConfig>,
    /// The output kept on although the display config extends none of the connected
    /// ones, so there is always a screen to work on. Treated as extended everywhere.
    pub runtime_kept_output: Option<String>,
    pub runtime_process_config_generation: u64,
    pub runtime_process_supervision_enabled: bool,
    pub runtime_process_entries: BTreeMap<String, RuntimeProcessEntry>,
    pub runtime_process_once_runs: HashMap<String, u64>,
    pub runtime_process_suppressed_services: HashMap<String, u64>,
    pub runtime_process_spawn_backoff: HashMap<String, crate::runtime_process::ServiceSpawnBackoff>,
    pub runtime_process_last_refresh_at: Option<Instant>,
    pub runtime_managed_services: BTreeMap<String, ManagedRuntimeService>,
    // Fire-and-forget children (Once/spawn) that aren't tracked anywhere
    // else. We don't need their exit status, just to reap them so they
    // don't sit around as zombies — polled alongside the managed services
    // in refresh_runtime_processes.
    pub runtime_pending_reap: Vec<Child>,
    pub runtime_key_binding_entries: BTreeMap<String, RuntimeKeyBindingEntry>,
    pub runtime_key_bindings: Vec<CompiledRuntimeKeyBinding>,
    pub runtime_builtin_shortcuts: BuiltinShortcuts,
    /// The held `repeat` binding, if any (see `start_key_binding_repeat`).
    pub key_binding_repeat: Option<crate::input::KeyBindingRepeat>,
    /// The seat keyboard's (rate, delay), which smithay does not read back.
    pub keyboard_repeat_info: (i32, i32),
    pub runtime_window_move_modifier: Option<RuntimePointerModifier>,
    pub pointer_regions: crate::runtime_pointer_region::PointerRegionTracker,
    /// `COMPOSITOR.cursor.setAppLockIgnored`.
    pub app_lock_ignored_setting: bool,
    /// `COMPOSITOR.cursor.bindAppLockIgnoreModifier`.
    pub app_lock_ignore_modifier: Option<RuntimePointerModifier>,
    /// Effective: the setting, or the modifier held. Client pointer locks and
    /// confinements stay inactive while set.
    pub app_lock_ignored: bool,
    /// The surface whose lock was released when ignoring began; its cursor is
    /// overridden with the default one meanwhile.
    pub app_lock_released_surface: Option<WlSurface>,
    pub runtime_window_resize_modifier: Option<RuntimePointerModifier>,
    pub runtime_input_config: RuntimeInputConfig,
    pub runtime_applied_xkb_config: Option<crate::runtime_input::RuntimeKeyboardInputConfig>,
    pub virtual_keyboards: HashMap<
        smithay::reexports::wayland_server::backend::ObjectId,
        crate::virtual_keyboard::VirtualKeyboard,
    >,
    /// Set while the seat runs a virtual keyboard's keymap.
    pub active_virtual_keymap: Option<crate::virtual_keyboard::ActiveVirtualKeymap>,
    pub next_virtual_keymap_serial: u64,
    /// Clients that asked for a `zwp_input_method_v2`.
    pub input_method_clients:
        std::collections::HashSet<smithay::reexports::wayland_server::backend::ClientId>,
    pub runtime_active_keyboard_device: Option<RuntimeInputDeviceSnapshot>,
    pub runtime_input_devices: BTreeMap<String, RuntimeInputDeviceSnapshot>,
    pub runtime_libinput_devices: HashMap<String, input::Device>,
    pub runtime_pointer_move_enabled: bool,
    pub runtime_pointer_move_async_enabled: bool,
    pub pointer_dispatch: crate::pointer_dispatch::PointerDispatchQueue,
    pub runtime_gesture_swipe_enabled: bool,
    pub runtime_gesture_swipe_async_enabled: bool,
    /// The config listens to touchpad pinches.
    pub runtime_gesture_pinch_enabled: bool,
    pub runtime_gesture_pinch_async_enabled: bool,
    /// The pinch in progress.
    pub runtime_gesture_pinch: Option<RuntimeGesturePinchState>,
    /// The config listens to drag and drop (`COMPOSITOR.dnd.event.onStart`).
    pub runtime_dnd_enabled: bool,
    /// The config answers screen-sharing source picks (`COMPOSITOR.portal.onSourcePick`).
    pub runtime_source_pick_enabled: bool,
    /// `COMPOSITOR.portal.screencast`'s `maxFps`; the portal asks for it when a
    /// screencast starts.
    pub runtime_screencast_max_fps: crate::source_pick::ScreencastMaxFps,
    /// Source picks the config has not answered yet, by id.
    pub pending_source_picks: HashMap<u64, crate::source_pick::PendingSourcePick>,
    /// The drag in progress and the drag views the config shows.
    pub dnd: crate::dnd::DndState,
    /// The drag in progress carries a window (xdg-toplevel-drag-v1).
    pub(crate) toplevel_drag: Option<crate::toplevel_drag::ActiveToplevelDrag>,
    pub runtime_gesture_swipe: Option<RuntimeGestureSwipeState>,
    /// The config's input grab (`COMPOSITOR.input.grab`), if one is held.
    pub runtime_input_grab: Option<crate::runtime_input_grab::RuntimeInputGrabState>,
    /// A key the grab took inside the keyboard filter, dispatched right after.
    pub pending_input_grab_key_event: Option<crate::runtime_input_grab::InputGrabEventSnapshot>,
    pub current_keyboard_modifiers: ModifiersState,
    /// `keyboard.numLock`: the startup state and its state file.
    pub num_lock: crate::num_lock::NumLockState,
    pub consumed_pointer_buttons: HashSet<(String, u32)>,
    /// The strokes being drawn, by the tablet tool that draws them.
    pub(crate) tablet_strokes: HashMap<
        smithay::backend::input::TabletToolDescriptor,
        crate::input::TabletStroke,
    >,
    /// The pen that moved the pointer last, while it is in range and the mouse
    /// has not moved the pointer since. See `pointer_focus_for`.
    pub(crate) tablet_pointer_tool: Option<smithay::backend::input::TabletToolDescriptor>,
    pub modifier_tap: crate::modifier_tap::ModifierTapTracker,
    pub pending_tap_binding_ids: Vec<String>,
    /// A binding whose key the keyboard filter left to the client, run right
    /// after.
    pub non_consuming_key_binding_id: Option<String>,
    /// A pointer focus refresh waits in an idle callback.
    pub pointer_focus_refresh_queued: bool,
    /// A pointer constraint sync waits in an idle callback.
    pub pointer_constraint_sync_queued: bool,
    /// The lid switch's last state; `None` until one reports.
    pub lid_closed: Option<bool>,
    /// Whether `lid_closed` is the state the switch came up in rather than a
    /// movement (see [`crate::lid_switch::LidSwitchSnapshot::initial`]).
    pub lid_initial: bool,
    /// Until when a lid toggle is a newly added switch reporting its state.
    pub lid_switch_initial_until: Option<Instant>,
    /// logind and the power supplies (see [`crate::power`]).
    pub power: crate::power::PowerState,
    pub suggested_window_offset: Option<(i32, i32)>,
    pub async_asset_dirty: bool,
    pub configured_background_effect: Option<BackgroundEffectConfig>,
    pub configured_layer_effects: HashMap<String, crate::ssd::WindowEffectConfig>,
    pub configured_popup_effects: HashMap<String, crate::ssd::WindowEffectConfig>,
    /// Per-popup surface policies from `COMPOSITOR.rendering.surfacePolicy`,
    /// keyed by popup runtime id. Maintained alongside popup effects.
    pub configured_popup_surface_policies: HashMap<String, crate::ssd::SurfacePolicy>,
    pub layer_effect_evaluation_cache: HashMap<String, crate::ssd::EffectEvaluationCacheEntry>,
    pub popup_effect_evaluation_cache: HashMap<String, crate::ssd::EffectEvaluationCacheEntry>,
    pub config_error_report: Option<crate::config_error::ConfigErrorReport>,
    pub failed_frame_evaluations: crate::config_error::FailedFrameEvaluations,
    pub layer_backdrop_cache: HashMap<String, crate::backend::shader_effect::CachedBackdropTexture>,
    pub layer_framebuffer_effect_states:
        HashMap<String, crate::backend::shader_effect::ShaderEffectElementState>,
    pub layer_effect_cache:
        HashMap<String, crate::backend::shader_effect::WindowEffectElementState>,
    pub popup_effect_cache:
        HashMap<String, crate::backend::shader_effect::WindowEffectElementState>,
    pub popup_framebuffer_effect_states:
        HashMap<String, crate::backend::shader_effect::ShaderEffectElementState>,
    pub output_capture_mirrors: HashMap<String, crate::backend::tty::OutputCaptureMirror>,
    pub(crate) output_overlays: crate::backend::overlay::OutputOverlays,
    output_overlay_timer_active: bool,
    /// Custom compositions by output (`COMPOSITOR.rendering.composition`);
    /// outputs missing here use the default stacking.
    pub output_compositions:
        HashMap<String, std::sync::Arc<crate::backend::composition::OutputComposition>>,
    /// GPU state of each output's composition (render textures, 3D scenes).
    pub(crate) composition_targets:
        HashMap<String, crate::backend::composition::CompositionTargets>,
    /// Effect caches of render textures not being built right now.
    pub(crate) composition_scope_caches: crate::backend::composition_caches::ScopeCaches,
    /// Windows each output's composition drew by id last frame (possibly
    /// hidden ones); they keep getting frame callbacks and redraws.
    pub(crate) composition_windows: HashMap<String, HashSet<String>>,
    pub pointer_contents: PointerContents,
    /// Hovered decoration nodes: one, or a chain while the pointer is inside an
    /// interactive `<Popup>` (see `ssd::popup`).
    pub decoration_hover_targets: Vec<TrackedDecorationInteractionTarget>,
    pub(crate) popup_input: crate::ssd::PopupInputState,
    pub decoration_active_target: Option<TrackedDecorationInteractionTarget>,
    pub layer_shell_on_demand_focus: Option<LayerSurface>,
    pub pending_layer_surfaces: Vec<PendingLayerSurface>,
    pub pending_initial_focus_window_ids: HashSet<String>,
    pub window_keyboard_focus_owner: Option<WlSurface>,
    /// Where the seat's keyboard was last seen, for the config.
    pub(crate) keyboard_focus: crate::keyboard_focus::KeyboardFocus,
    /// The window that held the focus-owner slot immediately before the
    /// current one. Consulted by `elect_focus_successor` when the current
    /// owner disappears: short-lived helper toplevels (fcitx5-configtool maps
    /// and destroys two during startup) steal the owner slot via the
    /// later-created-wins rule, and when they die the focus should return to
    /// the window they stole it from — not to the previously *used* window
    /// from the focus chain, which would raise an older window above the
    /// application the user just launched (issue #79).
    pub previous_window_keyboard_focus_owner: Option<WlSurface>,
    /// The window that held the keyboard when the session was locked.
    ///
    /// `SessionLockHandler::lock` clears the focus owner so nothing behind the
    /// lock screen can keep or take the keyboard; `unlock` hands it back here.
    /// Electing a successor at unlock instead is wrong: the focus owner did
    /// not *die*, so `elect_focus_successor`'s "the window the dying owner
    /// stole the slot from" rule picked the window used *before* the locked
    /// one, and the config raised it on focus — after every unlock the two
    /// most recent windows swapped places (issue #92).
    pub session_lock_focus_owner: Option<WlSurface>,
    /// The config took the keyboard from the window that had it
    /// (`window.unfocus()`), and no window has been focused since. `unlock`
    /// then leaves the keyboard with no window instead of electing one.
    pub window_keyboard_focus_released: bool,
    pub window_keyboard_focus: Option<WlSurface>,
    /// Root surfaces of the windows the user has actually *used*, most recent
    /// first.
    ///
    /// Only real key presses, pointer presses and explicit taskbar picks
    /// promote into this chain, which is what makes it different from focus
    /// history: the config focuses every window at `onOpen`, so "was focused"
    /// cannot separate a window the user chose from one that was handed focus
    /// automatically. Typing is evidence only the compositor has — a key press
    /// produces no event the config layer can observe.
    pub focus_chain: Vec<WlSurface>,
    /// True for the whole of `process_input_event`, and around a taskbar
    /// activation. Any focus decision made under it — including a
    /// `window.focus()` the config issues from a key binding, which is
    /// dispatched from inside that call — is traceable to the user.
    pub user_input_in_flight: bool,
    /// The input event being processed switched outputs back on (`wake_on_input`). A toggle
    /// requested by that same event (its key binding) must not switch them straight off again.
    pub input_woke_outputs: bool,
    pub mapped_on_demand_layer_surfaces: HashSet<u32>,
    /// Debug flag (`--force-full-damage`): redraw every output fully on every frame.
    pub force_full_damage: bool,
    /// Outputs that still owe one full redraw (see [`ShojiWM::request_full_damage`]).
    pub full_damage_pending_outputs: HashSet<String>,
    pub debug_previous_scene_signatures: HashMap<String, Vec<String>>,
    pub tty_maintenance_pending: bool,
    pub tty_maintenance_reasons: BTreeSet<&'static str>,
    pub redraw_reason_counts: HashMap<String, u64>,
    pub last_redraw_stats_log_at: Instant,
    pub event_source_wake_counts: BTreeMap<&'static str, u64>,
    pub wayland_display_dispatched_request_count: u64,
    pub popup_latency_debug: Option<PopupLatencyDebugState>,
    pub popup_lifecycle_debug_entries: BTreeMap<u32, PopupLifecycleDebugEntry>,
    pub right_click_debug: RightClickDebugState,
    pub tty_session_active: bool,
    /// DRM nodes whose udev change events arrived while the tty session was
    /// paused (VT switch / suspend). Scanning connectors on a paused device
    /// consumes the scanner's connect/disconnect events but cannot touch the
    /// CRTCs (`DeviceInactive`), leaving stale output state that the first
    /// post-resume atomic commit then trips over. The udev handler queues the
    /// node here instead and `resume_tty_session` re-runs the scan once the
    /// device accepts commits again.
    pub pending_tty_device_changes: Vec<DrmNode>,

    /// Connectors whose first `connector_connected` was rejected by the kernel
    /// and which own no DRM surface yet.
    ///
    /// A rescan cannot recover these. `scan_connectors` commits a connector to
    /// the scanner's map as `Connected` before handing out the event, so once a
    /// connect attempt has failed, every later scan compares
    /// `(Connected, Connected)` with an unchanged mode list and emits nothing --
    /// including the rescan-everything pass in `resume_tty_session`. Without
    /// this queue the output is dark for the rest of the session while clients
    /// still see its `wl_output`.
    pub pending_connector_retries: Vec<crate::backend::tty::PendingConnectorRetry>,

    pub is_running: bool,
    pub needs_redraw: bool,
    /// Pointer motion happened this dispatch cycle and nothing else damaged
    /// the frame: instead of a full render, try to move only the DRM cursor
    /// plane (see `backend::tty::try_fast_cursor_move`). `needs_redraw`
    /// supersedes this — a full render carries the cursor position anyway.
    pub cursor_fast_move_pending: bool,
    /// When the pointer last moved. Gates deferred frame submission: holding
    /// a rendered frame until the commit deadline only buys cursor freshness,
    /// so with an idle pointer the hold is skipped and frames commit
    /// immediately as before.
    pub last_pointer_motion_at: Option<Instant>,
    /// Latency diagnostic (`SHOJI_LATENCY_TRACE`): oldest pointer input not yet carried
    /// onto the screen. See [`PendingPointerInput`].
    pub pending_pointer_input: Option<PendingPointerInput>,
    pub cursor_status: CursorImageStatus,
    pub cursor_override: Option<CursorIcon>,
    /// `COMPOSITOR.cursor.overrideKind`: wins over the compositor's own
    /// overrides and the clients' cursors.
    pub config_cursor_override: Option<crate::cursor::CursorOverride>,
    /// `COMPOSITOR.cursor.setTransform`; `None` is the identity.
    pub config_cursor_transform: Option<crate::cursor::CursorTransform>,
    pub cursor_transform_caches:
        HashMap<String, crate::backend::cursor_transform::CursorTransformCache>,
    pub cursor_theme: Cursor,
    pub pointer_images: Vec<(Image, MemoryRenderBuffer)>,
    pub current_pointer_image: Option<Image>,
    pub pointer_element: PointerElement,
    pub text_rasterizer: TextRasterizer,
    pub icon_rasterizer: IconRasterizer,
    pub display_config: DisplayConfig,
    pub clock: Clock<Monotonic>,
    /// Releases the presentation barriers of windows drawn on no output (see
    /// `schedule_hidden_window_barriers`), with the clock time it fires at.
    pub hidden_barrier_timer: Option<(smithay::reexports::calloop::RegistrationToken, Duration)>,
    /// When those barriers were last released; the next release waits for the interval.
    pub hidden_barrier_released_at: Option<Duration>,
    pub fps_counter: crate::backend::fps_counter::FpsCounter,

    pub xwayland_shell_state: XWaylandShellState,
    pub xwayland: Option<XWayland>,
    pub xwm: Option<X11Wm>,
    pub xdisplay: Option<u32>,
    pub xwayland_satellite: Option<SatelliteInstance>,
    /// Refresh rate advertised to Xwayland-like clients through `wl_output.mode`.
    ///
    /// This is intentionally compositor-local state rather than true output state. Native
    /// Wayland clients see each output's real mode, while Xwayland/Xwayland-satellite clients
    /// get a single selected refresh value that follows the output where the X11 window is
    /// expected to run.
    pub xwayland_refresh_override_mhz: Arc<AtomicI32>,
}

pub(crate) fn logical_rect_intersects_output(
    rect: LogicalRect,
    output_geo: Rectangle<i32, Logical>,
) -> bool {
    let left = rect.x.max(output_geo.loc.x);
    let top = rect.y.max(output_geo.loc.y);
    let right = (rect.x + rect.width).min(output_geo.loc.x + output_geo.size.w);
    let bottom = (rect.y + rect.height).min(output_geo.loc.y + output_geo.size.h);
    right > left && bottom > top
}

/// The subpixel layout an output was created with, i.e. what the kernel
/// reported for its connector.
///
/// `Output::set_subpixel` overwrites the only other copy, so the value is
/// recorded in `create_output_global`, which every backend calls right after
/// `Output::new`. The first read records it too, as a fallback for an output
/// that somehow reaches `apply_runtime_output_subpixels` without a global.
#[derive(Debug, Clone, Copy)]
struct DetectedSubpixel(smithay::output::Subpixel);

fn detected_subpixel(output: &Output) -> smithay::output::Subpixel {
    let user_data = output.user_data();
    user_data
        .insert_if_missing_threadsafe(|| DetectedSubpixel(output.physical_properties().subpixel));
    user_data.get::<DetectedSubpixel>().map_or_else(
        || output.physical_properties().subpixel,
        |detected| detected.0,
    )
}

/// A frame ticks the runtime for work due within this much past its presentation time;
/// the TypeScript runtime uses the same tolerance.
const FRAME_DUE_TOLERANCE_MS: f64 = 0.5;

impl ShojiWM {
    /// Built-in panels first, then other connectors by name, then headless
    /// outputs in the order made.
    fn output_auto_sort_key(&self, output_name: &str) -> (i32, usize, String) {
        if let Some(index) = self.headless_output_index(output_name) {
            return (2, index, String::new());
        }
        let rank = if output_name.starts_with("eDP")
            || output_name.starts_with("LVDS")
            || output_name.starts_with("DSI")
        {
            0
        } else {
            1
        };
        (rank, 0, output_name.to_string())
    }

    pub(crate) fn runtime_frame_sync_interval_ms(&self) -> u64 {
        self.space
            .outputs()
            .filter_map(|output| {
                output.current_mode().map(|mode| {
                    let secs = 1_000f64 / mode.refresh as f64;
                    (secs * 1000.0).round() as u64
                })
            })
            .filter(|ms| *ms > 0)
            .min()
            .unwrap_or(8)
            .clamp(1, 250)
    }

    pub fn pointer_contents_at(&self, pos: Point<f64, Logical>) -> PointerContents {
        // Behind the lock there is nothing to hit, also on an output the locker
        // has no surface for.
        let surface = if self.session_lock_active {
            self.session_lock_surface_under(pos)
        } else {
            self.surface_under(pos)
        };
        let layer = surface
            .as_ref()
            .and_then(|(surface, _)| self.layer_surface_for_hit_surface(surface));
        PointerContents { surface, layer }
    }

    /// Places the pointer at the center of `output`'s final logical geometry.
    ///
    /// Call this only after the initial runtime output configuration has applied its mode, scale,
    /// transform, and position. Centering against the temporary scale-1 geometry and then applying
    /// fractional scaling leaves the pointer visibly offset toward the bottom-right.
    pub fn warp_cursor_to_output_center(&mut self, output: &Output) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(geometry) = self.space.output_geometry(output) else {
            return;
        };
        let location = Point::from((
            f64::from(geometry.loc.x) + f64::from(geometry.size.w) / 2.0,
            f64::from(geometry.loc.y) + f64::from(geometry.size.h) / 2.0,
        ));
        self.pointer_contents = self.pointer_contents_at(location);
        let under = self.pointer_contents.surface.clone();
        pointer.motion(
            self,
            under,
            &smithay::input::pointer::MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: Duration::from(self.clock.now()).as_millis() as u32,
            },
        );
        pointer.frame(self);
        self.update_cursor_capture_sessions();
    }

    pub fn warp_cursor_to_initial_output_center(&mut self) {
        let output = self.space.outputs().next().cloned();
        if let Some(output) = output {
            self.warp_cursor_to_output_center(&output);
        }
    }

    /// The only writer of `session_lock_active` after construction: it also
    /// updates the copy `lock_scene` keeps for the runtime threads (unlock
    /// overlay creation), which must never disagree with it.
    pub(crate) fn set_session_lock_active(&mut self, active: bool) {
        if active {
            self.take_tablet_tools_from_clients();
        }
        self.session_lock_active = active;
        crate::backend::lock_scene::set_locked(active);
        // The releases of the keys down now go to the locker.
        if active {
            self.modifier_tap.reset();
        }
    }

    /// A mirror is locked with its source, whose lock surface it shows.
    pub fn session_lock_surface_for_output(&self, output: &Output) -> Option<LockSurface> {
        self.session_lock_surfaces
            .get(crate::output_mirror::content_output(output).name().as_str())
            .cloned()
    }

    pub fn session_lock_surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if !self.session_lock_active {
            return None;
        }

        let output = self.space.outputs().find(|output| {
            self.space
                .output_geometry(output)
                .is_some_and(|geometry| geometry.contains(pos.to_i32_floor()))
        })?;
        let output_geo = self.space.output_geometry(output)?;
        let lock_surface = self.session_lock_surface_for_output(output)?;
        if !lock_surface.alive() {
            return None;
        }

        under_from_surface_tree(
            lock_surface.wl_surface(),
            pos - output_geo.loc.to_f64(),
            (0, 0),
            WindowSurfaceType::ALL,
        )
        .map(|(surface, loc)| (surface, (loc + output_geo.loc).to_f64()))
    }

    pub fn is_session_lock_surface(&self, surface: &WlSurface) -> bool {
        self.session_lock_surfaces
            .values()
            .any(|lock_surface| lock_surface.wl_surface() == surface)
    }

    pub fn is_session_lock_surface_tree_surface(&self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        self.is_session_lock_surface(&root)
    }

    pub fn refresh_idle_inhibit_state(&mut self) {
        let mut live_surfaces = Vec::with_capacity(self.idle_inhibited_surfaces.len());
        let mut active_labels = BTreeSet::new();
        for surface in self.idle_inhibited_surfaces.iter() {
            if !surface.alive() {
                continue;
            }
            if let Some(label) = self.idle_inhibit_surface_visible_label(surface) {
                active_labels.insert(label);
            }
            live_surfaces.push(surface.clone());
        }
        let active_labels = active_labels.into_iter().collect::<Vec<_>>();
        let was_inhibited = !self.active_idle_inhibit_labels.is_empty();
        let inhibited = !active_labels.is_empty();
        if inhibited && !was_inhibited {
            info!(
                apps = ?active_labels,
                "idle inhibition started"
            );
        } else if !inhibited && was_inhibited {
            info!(
                apps = ?self.active_idle_inhibit_labels,
                "idle inhibition stopped"
            );
        }
        self.idle_inhibited_surfaces = live_surfaces;
        self.active_idle_inhibit_labels = active_labels;
        self.idle_notifier_state.set_is_inhibited(inhibited);
    }

    fn idle_inhibit_surface_root(&self, surface: &WlSurface) -> WlSurface {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        root
    }

    fn idle_inhibit_surface_visible_label(&self, surface: &WlSurface) -> Option<String> {
        let root = self.idle_inhibit_surface_root(surface);
        if let Some(label) = self.space.elements().find_map(|window| {
            let owns_root = window
                .toplevel()
                .is_some_and(|toplevel| toplevel.wl_surface() == &root)
                || window
                    .x11_surface()
                    .and_then(|x11| x11.wl_surface())
                    .as_ref()
                    == Some(&root);
            if !(owns_root && self.window_allows_render(window)) {
                return None;
            }
            let snapshot = self.snapshot_window(window);
            snapshot
                .app_id
                .filter(|app_id| !app_id.is_empty())
                .or_else(|| (!snapshot.title.is_empty()).then_some(snapshot.title))
        }) {
            return Some(label);
        }

        if let Some(label) = self.space.outputs().find_map(|output| {
            let layers = layer_map_for_output(output);
            let layer = layers.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)?;
            if !layer.alive()
                || !crate::backend::window::layer_surface_is_mapped(layer)
                || layers.layer_geometry(layer).is_none()
            {
                return None;
            }
            let namespace = layer.namespace();
            Some(if namespace.is_empty() {
                "layer-shell".to_string()
            } else {
                namespace.to_string()
            })
        }) {
            return Some(label);
        }

        None
    }

    pub fn output_for_lock_resource(
        &self,
        surface: &LockSurface,
        wl_output: &smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) -> Option<Output> {
        let client = surface.wl_surface().client()?;
        self.space.outputs().find_map(|output| {
            output
                .client_outputs(&client)
                .any(|client_output| &client_output == wl_output)
                .then(|| output.clone())
        })
    }

    pub fn configure_session_lock_surface_for_output(&self, output: &Output) {
        let Some(surface) = self.session_lock_surface_for_output(output) else {
            return;
        };
        let Some(output_geo) = self.space.output_geometry(output) else {
            return;
        };
        surface.with_pending_state(|state| {
            state.size = Some((output_geo.size.w as u32, output_geo.size.h as u32).into());
        });
        surface.send_configure();
    }

    pub fn configure_session_lock_surfaces(&self) {
        let outputs = self.space.outputs();
        for output in outputs.filter(|output| crate::output_mirror::source(output).is_none()) {
            self.configure_session_lock_surface_for_output(output);
        }
    }

    pub fn focus_session_lock_surface(&mut self, serial: smithay::utils::Serial) {
        if !self.session_lock_active {
            return;
        }

        let focus = self
            .seat
            .get_pointer()
            .and_then(|pointer| {
                self.session_lock_surface_under(pointer.current_location())
                    .map(|(surface, _)| surface)
            })
            .or_else(|| {
                self.space
                    .outputs()
                    .find_map(|output| self.session_lock_surface_for_output(output))
                    .map(|surface| surface.wl_surface().clone())
            });

        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.current_focus().as_ref() != focus.as_ref()
        {
            keyboard.set_focus(self, focus, serial);
        }
    }

    pub(crate) fn window_root_surface(window: &Window) -> Option<WlSurface> {
        if let Some(toplevel) = window.toplevel() {
            return Some(toplevel.wl_surface().clone());
        }
        window.x11_surface().and_then(|x11| x11.wl_surface())
    }

    pub(crate) fn keyboard_focus_surface_root(surface: &WlSurface) -> WlSurface {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }
        root
    }

    pub(crate) fn window_matches_root_surface(window: &Window, root: &WlSurface) -> bool {
        window
            .toplevel()
            .is_some_and(|toplevel| toplevel.wl_surface() == root)
            || window
                .x11_surface()
                .and_then(|x11| x11.wl_surface())
                .as_ref()
                == Some(root)
    }

    pub fn surface_belongs_to_window(&self, window: &Window, surface: &WlSurface) -> bool {
        let mut root = Self::keyboard_focus_surface_root(surface);
        if let Some(popup_root) = self
            .popups
            .find_popup(surface)
            .or_else(|| self.popups.find_popup(&root))
            .and_then(|popup| find_popup_root_surface(&popup).ok())
        {
            root = popup_root;
        }
        Self::window_matches_root_surface(window, &root)
    }

    pub fn set_window_keyboard_focus_target(&mut self, window: Option<&Window>) {
        if let Some(window) = window {
            self.set_window_keyboard_focus_target_surface(window, None);
        } else {
            self.window_keyboard_focus_owner = None;
            self.window_keyboard_focus = None;
        }
    }

    pub fn set_window_keyboard_focus_target_surface(
        &mut self,
        window: &Window,
        _surface: Option<&WlSurface>,
    ) {
        let root = Self::window_root_surface(window);
        self.window_keyboard_focus_released = false;

        if self.window_keyboard_focus_owner != root
            && let Some(previous) = self.window_keyboard_focus_owner.take()
        {
            self.previous_window_keyboard_focus_owner = Some(previous);
        }
        self.window_keyboard_focus_owner = root;
        // Popup keyboard grabs temporarily focus popup surfaces themselves.
        // The compositor's persistent window focus target should remain the
        // root surface so short-lived child surfaces do not steal text input.
        self.window_keyboard_focus = self.window_keyboard_focus_owner.clone();
    }

    pub fn sync_window_keyboard_focus_from_surface(&mut self, surface: Option<&WlSurface>) {
        let Some(surface) = surface else {
            self.window_keyboard_focus_owner = None;
            self.window_keyboard_focus = None;
            return;
        };

        let owner_root = self
            .space
            .elements()
            .find(|window| self.surface_belongs_to_window(window, surface))
            .and_then(Self::window_root_surface);
        if let Some(owner_root) = owner_root {
            self.window_keyboard_focus_released = false;
            if self.window_keyboard_focus_owner.as_ref() != Some(&owner_root)
                && let Some(previous) = self.window_keyboard_focus_owner.take()
            {
                self.previous_window_keyboard_focus_owner = Some(previous);
            }
            self.window_keyboard_focus_owner = Some(owner_root.clone());
            self.window_keyboard_focus = Some(owner_root);
        }
    }

    pub fn focus_layer_surface_if_on_demand(&mut self, layer: Option<LayerSurface>) {
        if let Some(layer) = layer
            && matches!(
                layer.cached_state().keyboard_interactivity,
                smithay::wayland::shell::wlr_layer::KeyboardInteractivity::OnDemand
            )
        {
            self.layer_shell_on_demand_focus = Some(layer);
            return;
        }

        self.layer_shell_on_demand_focus = None;
    }

    fn exclusive_layer_focus_surface(&self) -> Option<WlSurface> {
        let target_layers = [
            WlrLayer::Overlay,
            WlrLayer::Top,
            WlrLayer::Bottom,
            WlrLayer::Background,
        ];

        self.space.outputs().find_map(|output| {
            let layers = layer_map_for_output(output);
            target_layers.iter().find_map(|target_layer| {
                layers.layers_on(*target_layer).find_map(|layer| {
                    let mapped = layers.layer_geometry(layer).is_some();
                    (mapped
                        && matches!(
                            layer.cached_state().keyboard_interactivity,
                            smithay::wayland::shell::wlr_layer::KeyboardInteractivity::Exclusive
                        ))
                    .then(|| layer.wl_surface().clone())
                })
            })
        })
    }

    /// Windows remembered in [`Self::focus_chain`]. Only ever walked when a
    /// focused window disappears, so this is a memory bound, not a policy.
    const FOCUS_CHAIN_LIMIT: usize = 32;

    pub(crate) fn window_for_root_surface(&self, root: &WlSurface) -> Option<&Window> {
        self.space
            .elements()
            .find(|window| Self::window_matches_root_surface(window, root))
    }

    pub fn window_allows_input(&self, window: &Window) -> bool {
        self.window_decorations
            .get(window)
            .is_none_or(|decoration| decoration.managed_window_allows_input())
    }

    fn window_was_used_by_user(&self, window: &Window) -> bool {
        Self::window_root_surface(window).is_some_and(|root| self.focus_chain.contains(&root))
    }

    /// Record that the user acted on `window`: a pointer press on it, a key
    /// press delivered into it, or an explicit pick from a taskbar.
    pub(crate) fn note_window_user_input(&mut self, window: &Window) {
        let Some(root) = Self::window_root_surface(window) else {
            return;
        };
        // Continuous typing in one window is the common case; keep it to a
        // single comparison.
        if self.focus_chain.first() == Some(&root) {
            return;
        }
        self.focus_chain
            .retain(|surface| surface.alive() && *surface != root);
        self.focus_chain.insert(0, root);
        self.focus_chain.truncate(Self::FOCUS_CHAIN_LIMIT);
    }

    /// Credit a key press to the window the keyboard is actually in.
    ///
    /// Deliberately reads the seat's current focus rather than
    /// `window_keyboard_focus_owner`: while a layer-shell panel holds on-demand
    /// keyboard focus the owner still names the window underneath (see
    /// `activated_window_surface`), so typing into a panel's search field would
    /// otherwise be credited to an unrelated window. It is also correct during a
    /// deferral, when the target and the seat disagree.
    pub(crate) fn note_keyboard_user_input(&mut self) {
        let Some(surface) = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
        else {
            return;
        };
        let Some(window) = self
            .space
            .elements()
            .find(|window| self.surface_belongs_to_window(window, &surface))
            .cloned()
        else {
            return;
        };
        self.note_window_user_input(&window);
    }

    /// Whether an *automatic* focus grant for `window` — one the user did not
    /// ask for: a window's own open-time `focus()`, an xdg-activation, an
    /// `_NET_ACTIVE_WINDOW` request — must give way to whoever currently holds
    /// the focus target.
    ///
    /// The failure this exists for: an application maps two toplevels a frame
    /// apart over two separate `wl_display` connections, then focuses or
    /// activates both. Because they are separate clients
    /// `xdg_toplevel.set_parent` is protocol-impossible, so neither is transient
    /// and no parentage rule can order them. Whichever request the application
    /// happened to emit last then took the keyboard — and for a password manager
    /// that maps a blank host toplevel beside its real prompt, that was
    /// routinely the blank one.
    ///
    /// Creation order is the one thing about such a burst that is *not* a race:
    /// request order, first-commit order and paint order all vary run to run. So
    /// while the user has touched neither window, the later-created one keeps
    /// the keyboard.
    ///
    /// Narrow on purpose — every clause below is a way out:
    ///  * `user_input_in_flight` exempts anything a key press, a pointer press
    ///    or a taskbar pick set in motion, so alt-tab, workspace switches and
    ///    dock clicks are never refused;
    ///  * a window the user has actually used is never refused and never blocks
    ///    anything, so a single click on a refused window ends the refusal;
    ///  * a target that cannot take input — minimized, or on a hidden workspace
    ///    — never blocks anything, so an unreachable window cannot latch this on.
    pub(crate) fn automatic_focus_is_superseded(&self, window: &Window) -> bool {
        if self.user_input_in_flight {
            return false;
        }
        let Some(target_root) = self.window_keyboard_focus.as_ref() else {
            return false;
        };
        let Some(target) = self.window_for_root_surface(target_root) else {
            return false;
        };
        // `Window::id` is a process-global counter assigned in
        // `Window::new_wayland_window` / `new_x11_window`, i.e. at role creation,
        // before the client has committed anything.
        if target == window || target.id() <= window.id() {
            return false;
        }
        if !self.window_allows_input(target) {
            return false;
        }
        !self.window_was_used_by_user(target) && !self.window_was_used_by_user(window)
    }

    /// The window that should take the keyboard now that the one holding it has
    /// gone away — closed, unmapped, or cleared by a session lock.
    ///
    /// Prefers the window the user most recently *used*. That is the one thing
    /// the config layer structurally cannot know: it focuses every window at
    /// `onOpen`, so "was focused" cannot separate a terminal the user typed a
    /// command into from a window an application opened beside it moments later,
    /// and a key press produces no event the config can observe.
    pub(crate) fn elect_focus_successor(&self) -> Option<Window> {
        // A window still waiting for its open-time focus delivery (granted at
        // `onOpen`, parked until first paint) is the freshest statement of
        // intent and outranks the focus chain. Some clients map short-lived
        // helper toplevels during startup — fcitx5-configtool creates and
        // immediately destroys two — and each helper briefly takes the focus
        // target via the later-created-wins rule in
        // `automatic_focus_is_superseded`. When the helper dies, electing from
        // the chain here handed the session back to the previously used
        // window, raising it above the application the user just launched
        // (issue #79). Prefer the most recently created pending window,
        // mirroring the same creation-order rule.
        // No `window_allows_input` filter here: that flag requires the window
        // to already render, and a pending window by definition has not
        // painted yet — filtering on it would drop every candidate this
        // branch exists for.
        if let Some(window) = self
            .space
            .elements()
            .filter(|window| {
                self.pending_initial_focus_window_ids
                    .contains(&self.snapshot_window(window).id)
            })
            .max_by_key(|window| window.id())
            .cloned()
        {
            return Some(window);
        }

        // The window the dying owner stole the slot from. Covers the same
        // helper-toplevel startup burst once the real window has already
        // painted (and therefore left the pending set above): focus returns
        // to it instead of falling through to an older, previously used
        // window.
        if let Some(window) = self
            .previous_window_keyboard_focus_owner
            .as_ref()
            .filter(|root| root.alive())
            .and_then(|root| self.window_for_root_surface(root))
            .filter(|window| self.window_allows_input(window))
            .cloned()
        {
            return Some(window);
        }

        for root in &self.focus_chain {
            if let Some(window) = self
                .window_for_root_surface(root)
                .filter(|window| self.window_allows_input(window))
            {
                return Some(window.clone());
            }
        }
        // Nothing the user has used is left — a fresh session, or every used
        // window is gone. Fall back to what they are looking at rather than
        // leaving the keyboard on nothing.
        self.windows_top_to_bottom()
            .into_iter()
            .find(|window| self.window_allows_input(window))
            .cloned()
    }

    fn prune_keyboard_focus_targets(&mut self) {
        if let Some(surface) = self.layer_shell_on_demand_focus.as_ref() {
            let alive = surface.alive();
            let mapped = self.space.outputs().any(|output| {
                let layers = layer_map_for_output(output);
                layers.layer_geometry(surface).is_some()
            });
            let still_on_demand = matches!(
                surface.cached_state().keyboard_interactivity,
                smithay::wayland::shell::wlr_layer::KeyboardInteractivity::OnDemand
            );

            if !(alive && mapped && still_on_demand) {
                self.layer_shell_on_demand_focus = None;
            }
        }

        if let Some(surface) = self.window_keyboard_focus.as_ref() {
            let owner_root = self.window_keyboard_focus_owner.clone().or_else(|| {
                self.space
                    .elements()
                    .find(|window| self.surface_belongs_to_window(window, surface))
                    .and_then(Self::window_root_surface)
            });
            let owner_still_mapped = owner_root.as_ref().is_some_and(|owner| {
                self.space
                    .elements()
                    .any(|window| Self::window_matches_root_surface(window, owner))
            });
            let focus_still_valid = surface.alive()
                && self
                    .space
                    .elements()
                    .any(|window| self.surface_belongs_to_window(window, surface));

            if owner_still_mapped {
                if !focus_still_valid {
                    self.window_keyboard_focus = owner_root.clone();
                }
                self.window_keyboard_focus_owner = owner_root;
            } else {
                // The focused window is gone. Nothing else in the compositor
                // elects a replacement — neither `toplevel_destroyed` nor
                // `unmapped_window` touches keyboard focus — so without this the
                // keyboard is left on nothing until the user clicks something:
                // dismissing a dialog does not hand focus back to the window it
                // was opened over.
                //
                // Only the focus *target* is set. `update_keyboard_focus` still
                // ranks an exclusive or on-demand layer surface above it, so
                // electing here cannot pull the keyboard out of an open panel —
                // the elected window becomes the active window, which is exactly
                // what `window_keyboard_focus_owner` is for.
                match self.elect_focus_successor() {
                    Some(window) => self.set_window_keyboard_focus_target_surface(&window, None),
                    None => {
                        self.window_keyboard_focus_owner = None;
                        self.window_keyboard_focus = None;
                    }
                }
            }
        }
    }

    /// Root surface of the window that currently counts as *active*: the one
    /// that carries the xdg `Activated` state, reports `isFocused` in
    /// snapshots, and is advertised as `activated` over
    /// wlr-foreign-toplevel-management.
    ///
    /// This deliberately is *not* "whoever holds raw keyboard focus".
    /// `on_demand` layer surfaces — bars, docks, OSDs — are handed keyboard
    /// focus as soon as they map (see `handlers::layer_shell`) and keep it
    /// until the user clicks a window, and pressing such a panel takes focus
    /// again. Deriving activation from keyboard focus therefore left *every*
    /// toplevel permanently deactivated for the whole session while any such
    /// panel was running. Taskbars read wlr `activated` as "this is the
    /// current window", so sfwbar's `windowinfo("focused")` was always false
    /// and its `if windowinfo("focused") minimize() else focus()` toggle could
    /// never take the minimize branch (issue #71). A panel borrowing the
    /// keyboard is not the user switching windows; the active window is
    /// `window_keyboard_focus_owner`, which layer focus intentionally leaves
    /// untouched.
    ///
    /// `exclusive` keyboard interactivity is a genuinely modal grab
    /// (lock-screen style), so it still clears activation, as does an active
    /// session lock.
    pub(crate) fn activated_window_surface(&self) -> Option<WlSurface> {
        if self.session_lock_active || self.exclusive_layer_focus_surface().is_some() {
            return None;
        }
        self.window_keyboard_focus_owner
            .clone()
            .or_else(|| self.window_keyboard_focus.clone())
    }

    /// Recompute every toplevel's xdg `Activated` state and send a configure
    /// on transitions.
    ///
    /// Beyond mirroring keyboard focus, this deactivates windows that are
    /// minimized (managed `idle`). That matters for more than aesthetics:
    /// xdg-shell has no "unminimize" event, so a client that requested
    /// `set_minimized` itself (e.g. Chromium's CSD minimize button) can only
    /// learn it was restored from a configure whose state set changed —
    /// Chromium keeps its window in the minimized state (frame rendering
    /// suspended, caption buttons inert) until a configure carrying
    /// `Activated` (or a maximize/fullscreen change) arrives. Without the
    /// idle-driven deactivate here, a focused window that minimized itself
    /// kept `Activated` throughout, the restore changed nothing, no configure
    /// was ever sent, and the window stayed visually frozen after restore.
    ///
    /// Called from `update_keyboard_focus` and once per decoration refresh so
    /// the activation follows `managed_window.idle` transitions, which are
    /// produced by TS evaluations rather than focus changes.
    pub(crate) fn sync_window_activated_states(&mut self) {
        if self.session_lock_active {
            return;
        }

        let focused_window_surface = self.activated_window_surface();
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for candidate in windows {
            let mut should_activate = if let Some(toplevel) = candidate.toplevel() {
                focused_window_surface
                    .as_ref()
                    .is_some_and(|surface| toplevel.wl_surface() == surface)
            } else if let Some(x11) = candidate.x11_surface() {
                match (focused_window_surface.as_ref(), x11.wl_surface()) {
                    (Some(focused), Some(wl)) => focused == &wl,
                    _ => false,
                }
            } else {
                false
            };
            // Deactivate only once the minimize animation has finished. Clients
            // react to the deactivate configure while still on screen otherwise:
            // Chromium acks it by dropping its CSD shadow margins
            // (`set_window_geometry(0, 0, …)`) mid-fade, which yanks the
            // surface-origin math out from under the ghost — the fading window
            // jumps right/down by the old margin and leaves a stale opaque
            // slab behind. Waiting until the fade completes makes the client's
            // minimized-state reshuffle happen while the window is invisible.
            if should_activate
                && self
                    .window_decorations
                    .get(&candidate)
                    .is_some_and(|decoration| {
                        decoration.managed_window.managed
                            && decoration.managed_window.idle
                            && !decoration.managed_window_animation_active
                    })
            {
                should_activate = false;
            }
            if candidate.set_activated(should_activate) {
                if let Some(toplevel) = candidate.toplevel() {
                    let _ = toplevel.send_pending_configure();
                }
                debug!(
                    window_id = %self.snapshot_window(&candidate).id,
                    activated = should_activate,
                    "window xdg activated state changed"
                );
            }
        }
    }

    pub fn update_keyboard_focus(&mut self, serial: smithay::utils::Serial) {
        if self.session_lock_active {
            self.focus_session_lock_surface(serial);
            return;
        }

        self.prune_keyboard_focus_targets();

        let exclusive_layer_focus = self.exclusive_layer_focus_surface();
        let on_demand_layer_focus = exclusive_layer_focus
            .is_none()
            .then(|| {
                self.layer_shell_on_demand_focus
                    .as_ref()
                    .map(|layer| layer.wl_surface().clone())
            })
            .flatten();
        let desired_focus = exclusive_layer_focus
            .or(on_demand_layer_focus)
            .or_else(|| self.window_keyboard_focus.clone());
        let current_focus = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus());

        // While libwayland tears a client down its objects die one by one, but the client has
        // already lost its client data: wayland-backend then panics inside the destructor on any
        // event naming one of its still-alive objects, such as the `wl_keyboard.leave` for the
        // client's other window. Destroy handlers (a closing animation activating the next
        // window, say) reach here mid-teardown, so the focus moves once the client is gone.
        if [current_focus.as_ref(), desired_focus.as_ref()]
            .into_iter()
            .flatten()
            .any(|surface| surface.alive() && surface.client().is_none())
        {
            self.loop_handle.insert_idle(|state| {
                state.update_keyboard_focus(SERIAL_COUNTER.next_serial());
            });
            return;
        }

        self.sync_window_activated_states();

        let focus_changed = current_focus.as_ref().map(|surface| surface.id())
            != desired_focus.as_ref().map(|surface| surface.id());

        if focus_changed {
            if self.should_defer_initial_keyboard_focus(desired_focus.as_ref()) {
                self.schedule_redraw();
            } else {
                self.seat
                    .get_keyboard()
                    .unwrap()
                    .set_focus(self, desired_focus, serial);
                self.schedule_redraw();
            }
        }
        self.sync_keyboard_focus();
    }

    /// [`Self::update_keyboard_focus`] for when the role object of `surface` has just been
    /// destroyed. When a whole client goes away, libwayland destroys its objects in id order, so
    /// the surface can already be dead while the client's `wl_keyboard` is still alive; taking the
    /// focus from it then sends `wl_keyboard.leave` naming a dead object, which wayland-backend
    /// panics on inside the destructor, aborting the compositor. Once the client is gone its
    /// keyboards are gone too, so in that case the focus moves after this dispatch.
    pub fn update_keyboard_focus_after_destroy(&mut self, surface: &WlSurface) {
        if surface.alive() {
            self.update_keyboard_focus(SERIAL_COUNTER.next_serial());
        } else {
            self.loop_handle.insert_idle(|state| {
                state.update_keyboard_focus(SERIAL_COUNTER.next_serial());
            });
        }
    }

    fn should_defer_initial_keyboard_focus(&self, focus: Option<&WlSurface>) -> bool {
        if self.pending_initial_focus_window_ids.is_empty() {
            return false;
        }
        let Some(focus) = focus else {
            return false;
        };

        self.space.elements().any(|window| {
            if !self.surface_belongs_to_window(window, focus) {
                return false;
            }
            let window_id = self.snapshot_window(window).id;
            self.pending_initial_focus_window_ids.contains(&window_id)
                && !self.windows_ready_for_decoration.contains(&window_id)
        })
    }

    pub fn refresh_keyboard_focus_for_keymap_change(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let Some(focus) = keyboard.current_focus() else {
            return;
        };

        keyboard.set_focus(
            self,
            Option::<WlSurface>::None,
            SERIAL_COUNTER.next_serial(),
        );
        keyboard.set_focus(self, Some(focus), SERIAL_COUNTER.next_serial());
    }

    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
        runtime: &RuntimeBoot,
    ) -> Self {
        let start_time = std::time::Instant::now();

        let dh = display.handle();
        // libwayland defaults to a 4 KiB per-client outgoing buffer. A briefly stalled UI client
        // can fill that with high-rate pointer events and get disconnected while it is still
        // alive. Keep the limit bounded, but large enough to absorb a short scheduling stall.
        dh.set_default_max_buffer_size(WAYLAND_CLIENT_MAX_BUFFER_SIZE);
        info!(
            max_buffer_size = WAYLAND_CLIENT_MAX_BUFFER_SIZE,
            "configured default wayland client buffer size"
        );

        // Here we initialize implementations of some wayland protocols
        // Some of them require us to implement traits on the Smallvil state,
        // you can find those implementations in the `crate::handlers` module

        // Initialize protocols needed for displaying windows
        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        // The legacy KDE protocol announces a default mode when a client
        // binds the manager, before it has any window. Smithay's global sends
        // one default to everyone, so it stays hidden; ShojiWM's own global
        // (`KdeDecorationManagerGlobal`) asks the config per client instead
        // and falls back to the CSD baseline. Smithay still handles requests
        // on the bound manager and its decoration objects.
        let kde_decoration_state =
            KdeDecorationState::new_with_filter::<Self, _>(&dh, KdeDecorationMode::Client, |_| {
                false
            });
        dh.create_global::<Self, OrgKdeKwinServerDecorationManager, _>(
            1,
            crate::window_decoration::KdeDecorationManagerGlobal,
        );
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let popups = PopupManager::default();
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(&dh);
        let clock = Clock::<Monotonic>::new();
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let background_effect_state = BackgroundEffectState::new::<Self>(&dh);

        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let fifo_manager_state = FifoManagerState::new::<Self>(&dh);
        let commit_timing_manager_state = CommitTimingManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(&dh);
        let screencopy_state =
            crate::protocols::screencopy::ScreencopyManagerState::new::<Self, _>(&dh, |_| true);
        let tearing_control_state =
            crate::protocols::tearing_control::TearingControlManagerState::new::<Self>(&dh);
        let output_power_manager_state =
            crate::protocols::output_power::OutputPowerManagerState::new::<Self>(&dh);
        crate::protocols::virtual_pointer::VirtualPointerManagerState::new::<Self>(&dh);
        let gamma_control_manager_state =
            crate::protocols::gamma_control::GammaControlManagerState::new::<Self>(&dh);
        let toplevel_drag_manager_state =
            crate::protocols::toplevel_drag::ToplevelDragManagerState::new::<Self>(&dh);
        let color_management_state =
            crate::protocols::color_management::ColorManagementState::new::<Self>(&dh);
        let foreign_toplevel_list_state =
            smithay::wayland::foreign_toplevel_list::ForeignToplevelListState::new::<Self>(&dh);
        let wlr_foreign_toplevel_manager_state =
            crate::wlr_foreign_toplevel::WlrForeignToplevelManagerState::new::<Self>(&dh);
        let plasma_window_management_state =
            crate::plasma_window_management::PlasmaWindowManagementState::new(&dh);
        let plasma_virtual_desktop_state =
            crate::plasma_virtual_desktop::PlasmaVirtualDesktopState::new(&dh);
        crate::xdg_toplevel_tag::init_xdg_toplevel_tag(&dh);
        smithay::wayland::content_type::ContentTypeState::new::<Self>(&dh);
        let plasma_shell_state = crate::protocols::plasma_shell::PlasmaShellState::new(&dh);
        let ext_workspace_manager_state =
            crate::workspace_manager::ExtWorkspaceManagerState::new::<Self>(&dh);
        let image_capture_source_state =
            smithay::wayland::image_capture_source::ImageCaptureSourceState::new();
        let output_capture_source_state =
            smithay::wayland::image_capture_source::OutputCaptureSourceState::new::<Self>(&dh);
        let toplevel_capture_source_state =
            smithay::wayland::image_capture_source::ToplevelCaptureSourceState::new::<Self>(&dh);
        let image_copy_capture_state =
            smithay::wayland::image_copy_capture::ImageCopyCaptureState::new::<Self>(&dh);
        let hyprland_toplevel_export_state =
            crate::protocols::hyprland_toplevel_export::HyprlandToplevelExportState::new::<Self>(
                &dh,
            );
        let idle_notifier_state = IdleNotifierState::new(&dh, event_loop.handle());
        let idle_inhibit_manager_state = IdleInhibitManagerState::new::<Self>(&dh);
        let keyboard_shortcuts_inhibit_state = KeyboardShortcutsInhibitState::new::<Self>(&dh);
        let session_lock_state = SessionLockManagerState::new::<Self, _>(&dh, |_| true);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);
        // Smithay's WaylandSurfaceRenderElement multiplies its alpha by the
        // surface's committed multiplier, so every path that draws a surface
        // (windows, layers, popups, config snapshots and effects) honours it.
        let alpha_modifier_state =
            smithay::wayland::alpha_modifier::AlphaModifierState::new::<Self>(&dh);
        let fixes_state = FixesState::new::<Self>(&dh);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&dh);
        TextInputManagerState::new::<Self>(&dh);
        crate::protocols::input_method::InputMethodManagerGlobal::create(&dh);
        crate::protocols::virtual_keyboard::VirtualKeyboardManagerState::new::<Self>(&dh);
        RelativePointerManagerState::new::<Self>(&dh);
        PointerGesturesState::new::<Self>(&dh);
        PointerConstraintsState::new::<Self>(&dh);
        // Graphics tablets (Wacom and the like) reach clients through zwp_tablet_v2.
        smithay::wayland::tablet_manager::TabletManagerState::new::<Self>(&dh);

        // Data device is responsible for clipboard and drag-and-drop
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let data_control_state =
            DataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);
        let ext_data_control_state =
            ExtDataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);

        // A seat is a group of keyboards, pointer and touch devices.
        // A seat typically has a pointer and maintains a keyboard focus and a pointer focus.
        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "winit");

        // Notify clients that we have a keyboard, for the sake of the example we assume that keyboard is always present.
        // You may want to track keyboard hot-plug in real compositor.
        // Delay 200 ms, rate 25 Hz, as `keyboard_repeat_info` starts out.
        seat.add_keyboard_with_context_flags(
            Default::default(),
            200,
            25,
            crate::gpu_priority::xkb_context_flags(),
        )
        .unwrap();

        // Notify clients that we have a pointer (mouse)
        // Here we assume that there is always pointer plugged in
        seat.add_pointer();

        // A space represents a two-dimensional plane. Windows and Outputs can be mapped onto it.
        //
        // Windows get a position and stacking order through mapping.
        // Outputs become views of a part of the Space and can be rendered via Space::render_output.
        let space = Space::default();

        // Setup a wayland socket that will be used to accept clients
        let socket_name = Self::init_wayland_listener(display, event_loop);
        Self::init_runtime_scheduler(event_loop);

        // Get the loop signal, used to stop the event loop
        let loop_signal = event_loop.get_signal();
        let loop_handle = event_loop.handle();
        let mut config_runtime = Self::launch_config_runtime(event_loop, runtime, &socket_name);
        let config_error_report = match config_runtime.preload() {
            Ok(()) => None,
            Err(error) => {
                warn!(
                    ?error,
                    runtime = config_runtime.name(),
                    "failed to preload config"
                );
                Some(crate::config_error::ConfigErrorReport::initial_load(error))
            }
        };

        let damage_blink_enabled = std::env::args().any(|arg| arg == "--damage-blink")
            || std::env::var_os("SHOJI_DAMAGE_BLINK")
                .is_some_and(|value| value != "0" && !value.is_empty());
        let force_full_damage = std::env::args().any(|arg| arg == "--force-full-damage")
            || std::env::var_os("SHOJI_FORCE_FULL_DAMAGE")
                .is_some_and(|value| value != "0" && !value.is_empty());

        let (async_asset_tx, async_asset_rx) = channel();
        let async_asset_job_sender = spawn_async_asset_worker(async_asset_tx);
        event_loop
            .handle()
            .insert_source(async_asset_rx, |event, _, state| match event {
                ChannelEvent::Msg(result) => {
                    let mut should_redraw = false;
                    match result {
                        AsyncAssetResult::TextReady {
                            spec_hash,
                            width,
                            height,
                            pixels,
                        } => {
                            state
                                .text_rasterizer
                                .handle_async_ready(spec_hash, width, height, pixels);
                            should_redraw = true;
                        }
                        AsyncAssetResult::TextMissing { spec_hash } => {
                            state.text_rasterizer.handle_async_miss(spec_hash)
                        }
                        AsyncAssetResult::IconReady {
                            spec_hash,
                            width,
                            height,
                            pixels,
                        } => {
                            state
                                .icon_rasterizer
                                .handle_async_ready(spec_hash, width, height, pixels);
                            should_redraw = true;
                        }
                        AsyncAssetResult::IconMissing { spec_hash } => {
                            state.icon_rasterizer.handle_async_miss(spec_hash)
                        }
                    }
                    if should_redraw {
                        state.async_asset_dirty = true;
                        state.dnd.assets_dirty = true;
                        state.schedule_redraw();
                    }
                }
                ChannelEvent::Closed => {}
            })
            .expect("Failed to init async asset worker.");

        // Mirrors `session_lock_active` below; see `set_session_lock_active`.
        crate::backend::lock_scene::set_locked(runtime.start_locked());
        Self {
            start_time,
            display_handle: dh,

            space,
            xdg_toplevel_windows: Vec::new(),
            loop_signal,
            loop_handle,
            socket_name,

            compositor_state,
            xdg_shell_state,
            layer_shell_state,
            xdg_activation_state,
            xdg_decoration_state,
            kde_decoration_state,
            shm_state,
            cursor_shape_manager_state,
            output_manager_state,
            presentation_state,
            fifo_manager_state,
            commit_timing_manager_state,
            viewporter_state,
            fractional_scale_manager_state,
            screencopy_state,
            tearing_control_state,
            output_power_manager_state,
            gamma_control_manager_state,
            toplevel_drag_manager_state,
            gamma_ramps: HashMap::new(),
            powered_off_outputs: HashMap::new(),
            headless_outputs: Vec::new(),
            color_management_state,
            foreign_toplevel_list_state,
            wlr_foreign_toplevel_manager_state,
            plasma_window_management_state,
            plasma_virtual_desktop_state,
            plasma_shell_state,
            ext_workspace_manager_state,
            image_capture_source_state,
            output_capture_source_state,
            toplevel_capture_source_state,
            image_copy_capture_state,
            idle_notifier_state,
            idle_inhibit_manager_state,
            idle_inhibited_surfaces: Vec::new(),
            active_idle_inhibit_labels: Vec::new(),
            keyboard_shortcuts_inhibit_state,
            session_lock_state,
            // Started locked (a login screen made of the lock screen): only
            // lock surfaces are drawn until a locker locks and unlocks.
            session_lock_active: runtime.start_locked(),
            clear_color: DEFAULT_CLEAR_COLOR,
            session_locker: None,
            initial_config_enabled: false,
            session_lock_surfaces: HashMap::new(),
            image_copy_capture_sessions: std::collections::HashMap::new(),
            image_copy_cursor_sessions: Vec::new(),
            image_copy_capture_pending: Vec::new(),
            hyprland_toplevel_export_state,
            single_pixel_buffer_state,
            alpha_modifier_state,
            fixes_state,
            seat_state,
            data_device_state,
            primary_selection_state,
            data_control_state,
            ext_data_control_state,
            popups,
            seat,

            tty_backends: HashMap::new(),
            tty_session: None,
            tty_device_paths: HashMap::new(),
            tty_render_node: None,
            tty_gpu_paths: HashMap::new(),
            gpus: Vec::new(),
            window_decorations: HashMap::new(),
            window_decoration_negotiations: HashMap::new(),
            window_primary_output_names: HashMap::new(),
            windows_ready_for_decoration: HashSet::new(),
            pending_xdg_state_configure_window_ids: HashSet::new(),
            fullscreen_suppressed_maximized_window_ids: HashSet::new(),
            live_window_snapshots: HashMap::new(),
            live_window_snapshot_trackers: HashMap::new(),
            complete_window_snapshots: HashMap::new(),
            complete_window_snapshot_trackers: HashMap::new(),
            closing_window_snapshots: HashMap::new(),
            snapshot_dirty_window_ids: HashSet::new(),
            transform_snapshot_window_ids: HashSet::new(),
            window_commit_times: HashMap::new(),
            scene_generation: 0,
            window_scene_generation: 0,
            lower_layer_scene_generation: 0,
            upper_layer_scene_generation: 0,
            window_source_damage: Vec::new(),
            lower_layer_source_damage: Vec::new(),
            upper_layer_source_damage: Vec::new(),
            layer_source_rects: HashMap::new(),
            pending_decoration_damage: Default::default(),
            config_runtime,
            dmabuf_state: DmabufState::new(),
            dmabuf_global: None,
            winit_dmabuf_import: None,
            winit_backend: None,
            drm_syncobj_state: None,
            implicit_sync_trusted: false,
            background_effect_state,
            damage_blink_enabled,
            damage_blink_forced: damage_blink_enabled,
            damage_blink_visible: HashMap::new(),
            damage_blink_pending: HashMap::new(),
            damage_blink_catching_up: Default::default(),
            runtime_poll_dirty: false,
            runtime_dirty_window_ids: Default::default(),
            runtime_dirty_marked_during_refresh: None,
            runtime_managed_only_window_ids: Default::default(),
            runtime_node_only_window_ids: Default::default(),
            runtime_scheduler_enabled: false,
            runtime_scheduler_next_due_ms: None,
            animation_frame_time_ms: None,
            runtime_scheduler_pretick: HashMap::new(),
            runtime_scheduler_last_frame_tick_at: None,
            runtime_schedule: None,
            runtime_schedule_redraws_requested: Default::default(),
            runtime_schedule_timer_generation: 0,
            runtime_schedule_last_timer_tick_ms: None,
            pending_output_redraws: Default::default(),
            redraw_all_outputs: false,
            frame_pacing: Default::default(),
            runtime_scheduler_kick_generation: 0,
            runtime_scheduler_kick_active: false,
            runtime_scheduler_kick_interval_ms: None,
            runtime_animation_outputs: Default::default(),
            runtime_output_globals: Default::default(),
            output_color: Default::default(),
            hdr_pipelines: Default::default(),
            hdr_cursor_caches: Default::default(),
            output_icc: Default::default(),
            output_icc_status: Default::default(),
            managed_window_animations: Default::default(),
            managed_window_animation_sequence: 0,
            runtime_output_configs: Default::default(),
            runtime_kept_output: None,
            runtime_process_config_generation: 0,
            runtime_process_supervision_enabled: false,
            runtime_process_entries: Default::default(),
            runtime_process_once_runs: Default::default(),
            runtime_process_suppressed_services: Default::default(),
            runtime_process_spawn_backoff: Default::default(),
            runtime_process_last_refresh_at: None,
            runtime_managed_services: Default::default(),
            runtime_pending_reap: Default::default(),
            runtime_key_binding_entries: Default::default(),
            runtime_key_bindings: Vec::new(),
            runtime_builtin_shortcuts: BuiltinShortcuts::default(),
            key_binding_repeat: None,
            keyboard_repeat_info: (25, 200),
            runtime_window_move_modifier: None,
            pointer_regions: Default::default(),
            app_lock_ignored_setting: false,
            app_lock_ignore_modifier: None,
            app_lock_ignored: false,
            app_lock_released_surface: None,
            runtime_window_resize_modifier: None,
            runtime_input_config: Default::default(),
            runtime_applied_xkb_config: None,
            virtual_keyboards: HashMap::new(),
            active_virtual_keymap: None,
            next_virtual_keymap_serial: 0,
            input_method_clients: Default::default(),
            runtime_active_keyboard_device: None,
            runtime_input_devices: Default::default(),
            runtime_libinput_devices: Default::default(),
            runtime_pointer_move_enabled: false,
            runtime_pointer_move_async_enabled: false,
            pointer_dispatch: Default::default(),
            runtime_gesture_swipe_enabled: false,
            runtime_gesture_swipe_async_enabled: false,
            runtime_gesture_pinch_enabled: false,
            runtime_gesture_pinch_async_enabled: false,
            runtime_gesture_pinch: None,
            runtime_dnd_enabled: false,
            runtime_source_pick_enabled: false,
            runtime_screencast_max_fps: Default::default(),
            pending_source_picks: HashMap::new(),
            dnd: Default::default(),
            toplevel_drag: None,
            runtime_gesture_swipe: None,
            runtime_input_grab: None,
            pending_input_grab_key_event: None,
            current_keyboard_modifiers: ModifiersState::default(),
            num_lock: Default::default(),
            consumed_pointer_buttons: HashSet::new(),
            tablet_strokes: HashMap::new(),
            tablet_pointer_tool: None,
            modifier_tap: Default::default(),
            pending_tap_binding_ids: Vec::new(),
            non_consuming_key_binding_id: None,
            pointer_focus_refresh_queued: false,
            pointer_constraint_sync_queued: false,
            lid_closed: None,
            lid_initial: false,
            lid_switch_initial_until: None,
            power: Default::default(),
            suggested_window_offset: None,
            async_asset_dirty: false,
            configured_background_effect: None,
            configured_layer_effects: HashMap::new(),
            configured_popup_effects: HashMap::new(),
            configured_popup_surface_policies: HashMap::new(),
            layer_effect_evaluation_cache: HashMap::new(),
            popup_effect_evaluation_cache: HashMap::new(),
            config_error_report,
            failed_frame_evaluations: Default::default(),
            layer_backdrop_cache: HashMap::new(),
            layer_framebuffer_effect_states: HashMap::new(),
            layer_effect_cache: HashMap::new(),
            popup_effect_cache: HashMap::new(),
            popup_framebuffer_effect_states: HashMap::new(),
            output_capture_mirrors: HashMap::new(),
            output_overlays: crate::backend::overlay::OutputOverlays::default(),
            output_overlay_timer_active: false,
            output_compositions: HashMap::new(),
            composition_targets: HashMap::new(),
            composition_scope_caches: Default::default(),
            composition_windows: HashMap::new(),
            pointer_contents: PointerContents::default(),
            decoration_hover_targets: Vec::new(),
            popup_input: Default::default(),
            decoration_active_target: None,
            layer_shell_on_demand_focus: None,
            pending_layer_surfaces: Vec::new(),
            pending_initial_focus_window_ids: HashSet::new(),
            window_keyboard_focus_owner: None,
            keyboard_focus: Default::default(),
            previous_window_keyboard_focus_owner: None,
            session_lock_focus_owner: None,
            window_keyboard_focus_released: false,
            window_keyboard_focus: None,
            focus_chain: Vec::new(),
            user_input_in_flight: false,
            input_woke_outputs: false,
            mapped_on_demand_layer_surfaces: Default::default(),
            force_full_damage,
            full_damage_pending_outputs: HashSet::new(),
            debug_previous_scene_signatures: HashMap::new(),
            tty_maintenance_pending: true,
            tty_maintenance_reasons: BTreeSet::new(),
            redraw_reason_counts: HashMap::new(),
            last_redraw_stats_log_at: start_time,
            event_source_wake_counts: BTreeMap::new(),
            wayland_display_dispatched_request_count: 0,
            popup_latency_debug: None,
            popup_lifecycle_debug_entries: BTreeMap::new(),
            right_click_debug: RightClickDebugState {
                pressed_at: None,
                released_at: None,
                location: None,
            },
            tty_session_active: true,
            pending_tty_device_changes: Vec::new(),
            pending_connector_retries: Vec::new(),

            is_running: true,
            needs_redraw: true,
            cursor_fast_move_pending: false,
            last_pointer_motion_at: None,
            pending_pointer_input: None,
            cursor_status: CursorImageStatus::default_named(),
            cursor_override: None,
            config_cursor_override: None,
            config_cursor_transform: None,
            cursor_transform_caches: Default::default(),
            cursor_theme: Cursor::load(),
            pointer_images: Vec::new(),
            current_pointer_image: None,
            pointer_element: PointerElement::default(),
            text_rasterizer: TextRasterizer::new(Some(async_asset_job_sender.clone())),
            icon_rasterizer: IconRasterizer::new(Some(async_asset_job_sender)),
            // SSD rendering is available, so prefer compositor-side decorations by default.
            display_config: DisplayConfig::from_env(),
            clock,
            hidden_barrier_timer: None,
            hidden_barrier_released_at: None,
            fps_counter: crate::backend::fps_counter::FpsCounter::new(),

            xwayland_shell_state,
            xwayland: None,
            xwm: None,
            xdisplay: None,
            xwayland_satellite: None,
            xwayland_refresh_override_mhz: Arc::new(AtomicI32::new(0)),
        }
    }

    pub fn create_output_global(&mut self, output: &Output) -> GlobalId {
        // Before any client can bind, and before any display config can call
        // set_subpixel: the value the output was created with is the kernel's.
        detected_subpixel(output);
        let output_name = output.name();
        if let Some(global) = self.runtime_output_globals.get(&output_name) {
            return global.clone();
        }

        // Xwayland currently treats `wl_output.mode.refresh` more like process-global timing
        // input than per-surface/per-output state. On mixed-Hz setups this can make GLX/EGL X11
        // clients pace themselves to the wrong monitor even when the Wayland surface has entered
        // the high-Hz output.
        //
        // The Smithay fork exposes a narrow compatibility hook for this: when a client is known
        // to be Xwayland or an Xwayland bridge, advertise the refresh rate of the output selected
        // by ShojiWM's window placement/focus logic. Do not apply this to ordinary Wayland
        // clients; they must continue to see the real mode of every output.
        let refresh_override_mhz = self.xwayland_refresh_override_mhz.clone();
        let global = output.create_global_with_mode_refresh_override::<ShojiWM, _>(
            &self.display_handle,
            move |client| {
                let is_builtin_xwayland = client
                    .get_data::<smithay::xwayland::XWaylandClientData>()
                    .is_some();
                let is_xwayland_bridge = client
                    .get_data::<ClientState>()
                    .is_some_and(|data| data.xwayland_refresh_override);
                if !(is_builtin_xwayland || is_xwayland_bridge) {
                    return None;
                }

                let refresh = refresh_override_mhz.load(Ordering::Acquire);
                (refresh > 0).then_some(refresh)
            },
        );
        self.runtime_output_globals
            .insert(output_name, global.clone());
        global
    }

    pub(crate) fn remove_output_global(&mut self, output: &Output) {
        self.forget_output_power(output);
        let output_name = output.name();
        self.composition_targets.remove(&output_name);
        let Some(global) = self.runtime_output_globals.remove(&output_name) else {
            return;
        };

        // Layer-shell clients bind their windows to a specific output. Close and unmap those
        // surfaces before withdrawing wl_output so clients can tear down their windows while the
        // output resource is still valid. Hyprland and niri use the same ordering on hot-unplug.
        self.close_layer_surfaces_for_output(output);

        // `wl_surface.leave` must precede removal of the `wl_output` global. Clients such as
        // GTK/GDK use that ordering to detach their remaining surfaces from the disappearing
        // monitor before invalidating the monitor object itself.
        output.leave_all();

        // Announce global removal immediately, but retain existing wl_output resources briefly.
        // This gives toolkit event loops time to process layer-surface.closed and surface.leave
        // before their monitor object becomes inert.
        self.display_handle.disable_global::<Self>(global.clone());
        let deferred_global = global.clone();
        if let Err(error) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_secs(10)),
            move |_, _, state| {
                state
                    .display_handle
                    .remove_global::<Self>(deferred_global.clone());
                TimeoutAction::Drop
            },
        ) {
            warn!(?error, output = %output_name, "failed to defer output global removal");
            self.display_handle.remove_global::<Self>(global);
        }
    }

    pub fn seed_xwayland_refresh_override_from_output(
        &self,
        output: &Output,
        reason: &'static str,
    ) {
        // Provide a deterministic non-zero fallback before any X11 window exists. This value is
        // replaced as soon as Xwayland starts near the pointer or an X11/Xwayland-bridge window is
        // mapped/focused/moved.
        let Some(mode) = output.current_mode() else {
            return;
        };
        if self
            .xwayland_refresh_override_mhz
            .compare_exchange(0, mode.refresh, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            info!(
                output = %output.name(),
                refresh_mhz = mode.refresh,
                reason,
                "seeded xwayland refresh override"
            );
        }
    }

    pub fn update_xwayland_refresh_override_for_window(
        &mut self,
        window: &Window,
        reason: &'static str,
    ) {
        // Keep the override scoped to windows that actually go through Xwayland. For satellite,
        // the visible toplevel is an xdg_toplevel from a bridge process, so client data rather
        // than `window.x11_surface()` is the reliable marker.
        if !self.window_uses_xwayland_refresh_override(window) {
            return;
        }
        let Some(output) = self.output_for_window(window) else {
            return;
        };
        self.update_xwayland_refresh_override_for_output(&output, reason);
    }

    pub fn update_xwayland_refresh_override_from_pointer_or_first(&mut self, reason: &'static str) {
        // Before the first X11 window is mapped, the pointer output is the best available signal
        // for where a launcher-triggered Xwayland client will appear. Falling back to the first
        // output keeps the value defined for headless tests / unusual startup ordering.
        let output = self
            .seat
            .get_pointer()
            .and_then(|pointer| self.output_at_point(pointer.current_location()))
            .or_else(|| self.space.outputs().next().cloned());
        if let Some(output) = output {
            self.update_xwayland_refresh_override_for_output(&output, reason);
        }
    }

    fn update_xwayland_refresh_override_for_output(
        &mut self,
        output: &Output,
        reason: &'static str,
    ) {
        let Some(mode) = output.current_mode() else {
            return;
        };
        let previous = self
            .xwayland_refresh_override_mhz
            .swap(mode.refresh, Ordering::AcqRel);
        if previous == mode.refresh {
            return;
        }

        // Re-send mode events for every output so already-connected Xwayland clients receive the
        // new compatibility refresh immediately. The callback installed in `create_output_global`
        // rewrites only Xwayland-like clients; native Wayland clients still get the real mode.
        info!(
            output = %output.name(),
            previous_refresh_mhz = previous,
            refresh_mhz = mode.refresh,
            reason,
            "updated xwayland refresh override"
        );

        for output in self.space.outputs() {
            if let Some(mode) = output.current_mode() {
                output.change_current_state(Some(mode), None, None, None);
            }
        }
        let _ = self.display_handle.flush_clients();
    }

    fn window_uses_xwayland_refresh_override(&self, window: &Window) -> bool {
        if window.x11_surface().is_some() {
            return true;
        }
        window
            .toplevel()
            .and_then(|toplevel| toplevel.wl_surface().client())
            .is_some_and(|client| {
                client
                    .get_data::<ClientState>()
                    .is_some_and(|data| data.xwayland_refresh_override)
            })
    }

    pub(crate) fn output_at_point(&self, pos: Point<f64, Logical>) -> Option<Output> {
        self.space
            .outputs()
            .find(|output| {
                self.space
                    .output_geometry(output)
                    .is_some_and(|geometry| geometry.contains(pos.to_i32_floor()))
            })
            .cloned()
    }

    fn output_for_window(&self, window: &Window) -> Option<Output> {
        // Prefer largest overlap, because it matches how users perceive "the monitor this window
        // is on" during cross-output moves. The center/first-output fallbacks only cover degenerate
        // geometries and early lifecycle states.
        let rect = self.space.element_bbox(window)?;
        self.space
            .outputs()
            .filter_map(|output| {
                let geometry = self.space.output_geometry(output)?;
                let area = geometry
                    .intersection(rect)
                    .map(|overlap| i64::from(overlap.size.w) * i64::from(overlap.size.h))
                    .unwrap_or(0);
                Some((area, output.clone()))
            })
            .max_by_key(|(area, _)| *area)
            .and_then(|(area, output)| (area > 0).then_some(output))
            .or_else(|| {
                let center = Point::from((
                    f64::from(rect.loc.x) + f64::from(rect.size.w) / 2.0,
                    f64::from(rect.loc.y) + f64::from(rect.size.h) / 2.0,
                ));
                self.output_at_point(center)
            })
            .or_else(|| self.space.outputs().next().cloned())
    }

    fn export_satellite_display(&mut self, instance: &SatelliteInstance) {
        self.xdisplay = Some(instance.display_number);
        // Before the embedded satellite thread starts, so its C `getenv` calls
        // never overlap this write (see `process_env`).
        crate::process_env::set_var("DISPLAY", &instance.display_name);
        publish_activation_environment("xwayland-satellite-display");
    }

    /// Reserve the X11 display, export it, and start xwayland-satellite
    /// in-process. Its thread reports back through a channel on the event
    /// loop, which restarts it when Xwayland or satellite goes away.
    fn start_embedded_satellite(
        &mut self,
        event_loop: &EventLoop<'static, ShojiWM>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (sender, receiver) = smithay::reexports::calloop::channel::channel();
        let instance = reserve_embedded_satellite(sender)?;
        event_loop
            .handle()
            .insert_source(receiver, |event, _, state| {
                if let smithay::reexports::calloop::channel::Event::Msg(event) = event {
                    state.handle_satellite_event(event);
                }
            })
            .map_err(|error| error.error)?;
        self.export_satellite_display(&instance);
        self.xwayland_satellite = Some(instance);
        self.run_embedded_satellite();
        Ok(())
    }

    /// Start (or restart) the embedded satellite's thread and connect it.
    fn run_embedded_satellite(&mut self) {
        let Some(embedded) = self
            .xwayland_satellite
            .as_mut()
            .and_then(|instance| instance.embedded.as_mut())
        else {
            return;
        };
        match embedded.start() {
            Ok(stream) => self.insert_embedded_satellite_client(stream),
            Err(error) => {
                warn!(?error, "failed to start embedded xwayland-satellite thread");
                self.schedule_satellite_restart();
            }
        }
    }

    /// Insert the compositor's end of the embedded satellite's connection as a
    /// client. Peer credentials would name ShojiWM itself here, so the client
    /// is marked as the Xwayland bridge directly.
    fn insert_embedded_satellite_client(&mut self, stream: UnixStream) {
        self.update_xwayland_refresh_override_from_pointer_or_first("xwayland-bridge-connect");
        let identity = WaylandClientIdentity::embedded_satellite(&stream);
        if let Err(error) = self.display_handle.insert_client(
            stream,
            Arc::new(ClientState {
                compositor_state: CompositorClientState::default(),
                xwayland_refresh_override: true,
                identity,
            }),
        ) {
            warn!(
                ?error,
                "failed to insert embedded xwayland-satellite client"
            );
        }
    }

    fn handle_satellite_event(&mut self, event: SatelliteEvent) {
        let current = self
            .xwayland_satellite
            .as_ref()
            .and_then(|instance| instance.embedded.as_ref())
            .map(EmbeddedSatellite::generation);
        match event {
            SatelliteEvent::Ready {
                generation,
                display: display_name,
                xwayland_pid,
            } if Some(generation) == current => {
                info!(
                    display = %display_name,
                    xwayland_pid,
                    generation,
                    "embedded xwayland-satellite ready"
                );
                if let Some(embedded) = self
                    .xwayland_satellite
                    .as_mut()
                    .and_then(|instance| instance.embedded.as_mut())
                {
                    embedded.mark_ready();
                }
            }
            SatelliteEvent::Exited {
                generation,
                panicked,
            } if Some(generation) == current => {
                if panicked {
                    error!(generation, "embedded xwayland-satellite panicked");
                } else {
                    warn!(
                        generation,
                        "embedded xwayland-satellite exited (Xwayland stopped)"
                    );
                }
                let retry = self
                    .xwayland_satellite
                    .as_mut()
                    .and_then(|instance| instance.embedded.as_mut())
                    .is_some_and(EmbeddedSatellite::run_ended);
                if retry {
                    self.schedule_satellite_restart();
                } else {
                    self.give_up_embedded_satellite();
                }
            }
            event => debug!(
                ?event,
                "ignoring event from a previous xwayland-satellite run"
            ),
        }
    }

    /// Stop serving the X11 display after Xwayland repeatedly failed to come
    /// up. Closing the listening sockets fails pending X11 connections instead
    /// of leaving them waiting, and withdrawing `DISPLAY` keeps later clients
    /// on Wayland.
    fn give_up_embedded_satellite(&mut self) {
        error!(
            "Xwayland never became ready in xwayland-satellite; X11 support is disabled for this session"
        );
        self.xwayland_satellite = None;
        self.xdisplay = None;
        crate::process_env::remove_var("DISPLAY");
        withdraw_activation_environment_keys("xwayland-satellite-gave-up", &["DISPLAY"]);
    }

    fn schedule_satellite_restart(&mut self) {
        let Some(embedded) = self
            .xwayland_satellite
            .as_mut()
            .and_then(|instance| instance.embedded.as_mut())
        else {
            return;
        };
        let delay = embedded.next_restart_delay();
        info!(?delay, "restarting embedded xwayland-satellite");
        if let Err(error) = self.loop_handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(delay),
            |_, _, state| {
                state.run_embedded_satellite();
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            },
        ) {
            warn!(?error, "failed to schedule xwayland-satellite restart");
        }
    }

    pub fn start_xwayland(&mut self, event_loop: &EventLoop<'static, ShojiWM>) {
        // Seed from the pointer before spawning Xwayland. Otherwise Xwayland may bind outputs
        // immediately and cache a low-Hz fallback before the first X11 window exists.
        self.update_xwayland_refresh_override_from_pointer_or_first("xwayland-start");

        match satellite_mode() {
            Some(SatelliteMode::Embedded) => match self.start_embedded_satellite(event_loop) {
                Ok(()) => return,
                Err(error) => warn!(
                    ?error,
                    "failed to start embedded xwayland-satellite, falling back to built-in XWayland"
                ),
            },
            Some(SatelliteMode::External(path)) => match spawn_external_satellite(&path) {
                Ok(instance) => {
                    self.export_satellite_display(&instance);
                    info!(
                        display = %instance.display_name,
                        path = %path.display(),
                        "external xwayland-satellite started, DISPLAY exported"
                    );
                    self.xwayland_satellite = Some(instance);
                    return;
                }
                Err(error) => {
                    warn!(
                        ?error,
                        "failed to start xwayland-satellite, falling back to built-in XWayland"
                    );
                }
            },
            None => {}
        }

        use std::process::Stdio;

        let (xwayland, client) = match XWayland::spawn(
            &self.display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            std::iter::empty::<String>(),
            true,
            Stdio::null(),
            Stdio::null(),
            |_| (),
        ) {
            Ok(v) => v,
            Err(err) => {
                warn!(?err, "failed to spawn XWayland");
                return;
            }
        };

        // Publish DISPLAY as soon as the X11 socket is reserved, so any child
        // process spawned before XWayland finishes handshake still inherits it.
        // libX11 will retry connecting briefly until Xwayland accepts.
        let display_number = xwayland.display_number();
        self.xdisplay = Some(display_number);
        crate::process_env::set_var("DISPLAY", format!(":{}", display_number));
        publish_activation_environment("xwayland-display");
        info!(
            display = display_number,
            "XWayland spawned, DISPLAY exported"
        );

        let display_handle = self.display_handle.clone();
        let loop_handle = event_loop.handle();
        let source_handle = loop_handle.clone();
        let insert_result =
            loop_handle.insert_source(xwayland, move |event, _, state| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => {
                    match X11Wm::start_wm(
                        source_handle.clone(),
                        &display_handle,
                        x11_socket,
                        client.clone(),
                    ) {
                        Ok(wm) => {
                            info!(display = display_number, "XWayland ready, X11Wm started");
                            state.xwm = Some(wm);
                        }
                        Err(err) => {
                            warn!(?err, "failed to start X11 window manager");
                        }
                    }
                }
                XWaylandEvent::Error => {
                    warn!("XWayland exited unexpectedly during startup");
                }
            });

        if let Err(err) = insert_result {
            warn!(?err, "failed to insert XWayland event source");
        }
    }

    fn init_wayland_listener(
        display: Display<ShojiWM>,
        event_loop: &mut EventLoop<'static, Self>,
    ) -> OsString {
        // Creates a new listening socket, automatically choosing the next available `wayland` socket name.
        let listening_socket = ListeningSocketSource::new_auto().unwrap();

        // Get the name of the listening socket.
        // Clients will connect to this socket.
        let socket_name = listening_socket.socket_name().to_os_string();

        let loop_handle = event_loop.handle();

        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                state.record_event_source_wake("wayland-listener");
                let client_identity = WaylandClientIdentity::from_socket(&client_stream);
                let client_is_xwayland_bridge = is_xwayland_bridge_client(&client_identity);
                if client_is_xwayland_bridge {
                    // xwayland-satellite connects as an ordinary Wayland client, so Smithay's
                    // built-in XWaylandClientData is not available. Mark it at accept time based
                    // on peer credentials and seed the override before it binds wl_output globals.
                    state.update_xwayland_refresh_override_from_pointer_or_first(
                        "xwayland-bridge-connect",
                    );
                }
                info!(
                    client_is_xwayland_bridge,
                    client_pid = ?client_identity.pid,
                    client_command = client_identity.command.as_deref().unwrap_or("<unknown>"),
                    "accepted new wayland client connection"
                );
                // Inside the callback, you should insert the client into the display.
                //
                // You may also associate some data with the client when inserting the client.
                if let Err(error) = state.display_handle.insert_client(
                    client_stream,
                    Arc::new(ClientState {
                        compositor_state: CompositorClientState::default(),
                        xwayland_refresh_override: client_is_xwayland_bridge,
                        identity: client_identity,
                    }),
                ) {
                    warn!(
                        ?error,
                        client_is_xwayland_bridge, "failed to insert wayland client"
                    );
                    return;
                }
                state.request_tty_maintenance("wayland-listener");
            })
            .expect("Failed to init the wayland event source.");

        // You also need to add the display itself to the event loop, so that client events will be processed by wayland-server.
        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    state.record_event_source_wake("wayland-display");
                    // Important: a readable display fd is not, by itself, proof that the TTY
                    // backend should run full maintenance. Firefox in particular can keep this
                    // source waking frequently under level-triggered semantics, and blindly
                    // coupling that wake to `space.refresh()/popups.cleanup()/flush_clients()`
                    // caused a self-amplifying CPU-heavy loop.
                    //
                    // We only request maintenance when `dispatch_clients()` actually consumes one
                    // or more requests. The TTY main loop then decides when to perform the
                    // pre-render refresh/cleanup work.
                    // Safety: we don't drop the display
                    let dispatched = match unsafe { display.get_mut().dispatch_clients(state) } {
                        Ok(dispatched) => dispatched,
                        Err(error) => {
                            error!(
                                error = ?error,
                                raw_os_error = ?error.raw_os_error(),
                                "failed to dispatch wayland client requests"
                            );
                            return Err(error);
                        }
                    };
                    if dispatched > 0 {
                        state.record_wayland_display_dispatched_requests(dispatched);
                        state.request_tty_maintenance("wayland-display-requests");
                    }
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();

        socket_name
    }

    fn runtime_scheduler_interval_ms(&self, next_poll_in_ms: Option<u64>) -> u64 {
        match next_poll_in_ms {
            Some(0) => self.runtime_frame_sync_interval_ms(),
            Some(ms) => ms.clamp(1, 250),
            None => 250,
        }
    }

    fn tick_runtime_scheduler(&mut self) -> u64 {
        self.tick_runtime_scheduler_with(false)
    }

    /// `force=true` skips the idle-fast-path early returns so the runtime is
    /// actually queried even when no animations / polls are pending. Used by
    /// the runtime wake source: an IPC handler in TS just mutated state and we
    /// need to pull the resulting dirty actions through before the next idle
    /// poll would naturally fire (~250 ms later).
    /// DEBUG (kinetic judder): whether `$XDG_RUNTIME_DIR/shoji-motion-trace` exists, which
    /// turns on the per-frame "motion trace" log lines. Checked at most every 250 ms.
    pub(crate) fn motion_trace_enabled() -> bool {
        thread_local! {
            static CACHE: std::cell::Cell<(Option<Instant>, bool)> =
                const { std::cell::Cell::new((None, false)) };
        }
        CACHE.with(|cache| {
            let (checked_at, enabled) = cache.get();
            if checked_at.is_some_and(|at| at.elapsed() < Duration::from_millis(250)) {
                return enabled;
            }
            let enabled = std::env::var_os("XDG_RUNTIME_DIR")
                .map(|dir| {
                    std::path::Path::new(&dir)
                        .join("shoji-motion-trace")
                        .exists()
                })
                .unwrap_or(false);
            cache.set((Some(Instant::now()), enabled));
            enabled
        })
    }

    /// Ticks the runtime scheduler for a frame about to be rendered, at that frame's
    /// predicted presentation time, if a poll is due by then.
    ///
    /// Frame-by-frame work in the runtime (kinetic scrolling, `createPoll`-driven
    /// animations) used to run only from the scheduler timers. Those fire on their own
    /// whole-millisecond cadence, not the output's, so a step landed at a varying point
    /// between two vblanks: some frames showed a step computed a few microseconds
    /// earlier, others one computed almost a frame earlier, and a frame now and then got
    /// two steps or none. At a steady 120 fps that reads as judder. Ticking here, once per
    /// rendered frame and stamped with the time the frame will be shown, gives each frame
    /// exactly the motion that belongs to it. The step's dirty windows are then picked up
    /// by the decoration refresh that follows in the same render.
    pub(crate) fn tick_runtime_scheduler_for_frame(
        &mut self,
        output_name: &str,
        frame_time_ms: f64,
    ) -> bool {
        let due = match &self.runtime_schedule {
            // A runtime with a clock per output: tick when work bound to this output
            // comes due by this frame. Frames of other outputs leave its clock alone.
            Some(schedule) => schedule
                .output_due_ms
                .get(output_name)
                .is_some_and(|due_ms| *due_ms <= frame_time_ms + FRAME_DUE_TOLERANCE_MS),
            // Only for a poll the scheduler reported as due by this frame. Evaluations also
            // switch `runtime_scheduler_enabled` on (a window with a running animation
            // reports "next poll: now") without registering any poll; ticking for those put
            // a runtime turn in every animated frame, and each turn handed back every window
            // whose position signals the animation had moved — as full re-evaluations.
            // Window animations already re-evaluate what they need in the decoration
            // refresh.
            None => {
                self.runtime_scheduler_enabled
                    && self
                        .runtime_scheduler_next_due_ms
                        .is_some_and(|due_ms| due_ms <= frame_time_ms + FRAME_DUE_TOLERANCE_MS)
            }
        };
        // This frame answers any redraw the schedule timer asked of the output. Ask for
        // the next one once this frame's tick is done: work that stays due (an animation)
        // or comes due later still needs frames even when nothing it touched is visible.
        self.runtime_schedule_redraws_requested.remove(output_name);
        if due {
            self.runtime_scheduler_last_frame_tick_at = Some(Instant::now());
            let _ = self.tick_runtime_scheduler_at(
                self.runtime_schedule.is_some(),
                Some((output_name, frame_time_ms)),
            );
        }
        if self.runtime_schedule.is_some() {
            self.arm_runtime_schedule_timer();
        }
        due
    }

    /// Outputs that render frames and therefore tick their own runtime clock.
    pub(crate) fn runtime_frame_outputs(&self) -> Vec<String> {
        crate::backend::tty::frame_tick_outputs(self)
    }

    pub(crate) fn apply_runtime_schedule(&mut self, schedule: crate::runtime_api::RuntimeSchedule) {
        self.runtime_schedule = Some(schedule);
        self.runtime_schedule_redraws_requested.clear();
        self.arm_runtime_schedule_timer();
    }

    /// Arm the timer that turns the runtime's schedule into work: a redraw of an output
    /// one refresh period before work bound to it comes due (its frame then ticks the
    /// runtime at the frame's presentation time), and a wall-clock tick for work bound
    /// to no rendering output.
    pub(crate) fn arm_runtime_schedule_timer(&mut self) {
        let Some(wake_at_ms) = self.next_runtime_schedule_wake_ms() else {
            return;
        };
        self.runtime_schedule_timer_generation =
            self.runtime_schedule_timer_generation.wrapping_add(1);
        let generation = self.runtime_schedule_timer_generation;
        let now_ms = Duration::from(self.clock.now()).as_secs_f64() * 1000.0;
        let delay = Duration::from_secs_f64((wake_at_ms - now_ms).max(0.0) / 1000.0);
        let result =
            self.loop_handle
                .insert_source(Timer::from_duration(delay), move |_, _, state| {
                    state.record_event_source_wake("runtime-schedule");
                    if state.runtime_schedule_timer_generation == generation {
                        state.run_runtime_schedule();
                    }
                    TimeoutAction::Drop
                });
        if let Err(error) = result {
            debug!(?error, "failed to arm the runtime schedule timer");
        }
    }

    fn next_runtime_schedule_wake_ms(&self) -> Option<f64> {
        let schedule = self.runtime_schedule.as_ref()?;
        let frame_outputs = self.runtime_frame_outputs();
        let output_wakes = schedule
            .output_due_ms
            .iter()
            .filter(|(name, _)| {
                frame_outputs.contains(name)
                    && !self.runtime_schedule_redraws_requested.contains(*name)
            })
            .map(|(name, due_ms)| due_ms - self.output_frame_period_ms(name));
        // Work with no frames to pace it (an animation of an output that renders none)
        // stays due on every tick; one tick per refresh period is as often as anything
        // could show it, and more would only spin the loop.
        let timer_wake = schedule.timer_due_ms.map(|due_ms| {
            self.runtime_schedule_last_timer_tick_ms
                .map_or(due_ms, |last_ms| {
                    due_ms.max(last_ms + self.runtime_frame_sync_interval_ms() as f64)
                })
        });
        output_wakes.chain(timer_wake).min_by(f64::total_cmp)
    }

    fn output_frame_period_ms(&self, output_name: &str) -> f64 {
        self.space
            .outputs()
            .find(|output| output.name() == output_name)
            .and_then(|output| output.current_mode())
            .filter(|mode| mode.refresh > 0)
            .map_or(16.0, |mode| 1_000_000.0 / mode.refresh as f64)
    }

    fn run_runtime_schedule(&mut self) {
        let Some(schedule) = self.runtime_schedule.clone() else {
            return;
        };
        let now_ms = Duration::from(self.clock.now()).as_secs_f64() * 1000.0;
        for name in self.runtime_frame_outputs() {
            if self.runtime_schedule_redraws_requested.contains(&name) {
                continue;
            }
            if let Some(due_ms) = schedule.output_due_ms.get(&name)
                && *due_ms - self.output_frame_period_ms(&name) <= now_ms + FRAME_DUE_TOLERANCE_MS
            {
                self.runtime_schedule_redraws_requested.insert(name.clone());
                self.schedule_output_redraw(&name);
            }
        }
        let timer_paced = self
            .runtime_schedule_last_timer_tick_ms
            .is_none_or(|last_ms| {
                now_ms + FRAME_DUE_TOLERANCE_MS
                    >= last_ms + self.runtime_frame_sync_interval_ms() as f64
            });
        if timer_paced
            && schedule
                .timer_due_ms
                .is_some_and(|due_ms| due_ms <= now_ms + FRAME_DUE_TOLERANCE_MS)
        {
            self.runtime_schedule_last_timer_tick_ms = Some(now_ms);
            // May publish a fresh schedule, which re-arms the timer. The runtime
            // applies the same tolerance to timer ticks; work that stays due is
            // paced to one tick per refresh period (`next_runtime_schedule_wake_ms`).
            let _ = self.tick_runtime_scheduler_with(true);
        }
        self.arm_runtime_schedule_timer();
    }

    /// Render `output_name` on the next pass, without redrawing the others.
    pub fn schedule_output_redraw(&mut self, output_name: &str) {
        self.pending_output_redraws.insert(output_name.to_owned());
        self.needs_redraw = true;
    }

    /// Whether rendered frames are currently ticking the runtime scheduler, in which case
    /// the timers leave it to them: a timer tick in between would put a step at a time no
    /// frame shows. Two frames without a frame tick hand the scheduler back to the timers,
    /// so polls still run when nothing is being rendered.
    fn frame_driven_runtime_scheduler_active(&self) -> bool {
        let window = Duration::from_millis(self.runtime_frame_sync_interval_ms() * 2 + 2);
        self.runtime_scheduler_last_frame_tick_at
            .is_some_and(|at| at.elapsed() < window)
    }

    fn tick_runtime_scheduler_with(&mut self, force: bool) -> u64 {
        self.tick_runtime_scheduler_at(force, None)
    }

    /// `frame`: the output and presentation time of the frame this tick is for;
    /// `None` for a wall-clock timer tick.
    fn tick_runtime_scheduler_at(&mut self, force: bool, frame: Option<(&str, f64)>) -> u64 {
        let frame_time_ms = frame.map(|(_, time)| time);
        self.sync_keyboard_state();
        self.sync_lid_switch();
        self.sync_gpu_state();
        self.sync_keyboard_focus();
        self.refresh_runtime_processes();
        let managed_window_animation_active = !self.managed_window_animations.is_empty();
        if !force
            && !self.runtime_scheduler_enabled
            && !self.runtime_process_supervision_enabled
            && !managed_window_animation_active
        {
            return 250;
        }

        if !force
            && managed_window_animation_active
            && !self.runtime_scheduler_enabled
            && !self.runtime_process_supervision_enabled
        {
            self.request_tty_maintenance("managed-window-animation-tick");
            self.schedule_redraw();
            return self.runtime_frame_sync_interval_ms();
        }

        let now_ms = frame_time_ms
            .unwrap_or_else(|| Duration::from(self.clock.now()).as_secs_f64() * 1000.0);
        self.sync_runtime_display_state();
        let frame_outputs = self.runtime_frame_outputs();
        let tick = match self.config_runtime.scheduler_tick_with(
            now_ms,
            crate::runtime_api::SchedulerTickRequest {
                output: frame.map(|(output, _)| output),
                frame_outputs: &frame_outputs,
            },
        ) {
            Ok(tick) => tick,
            Err(error) => {
                debug!(?error, "failed to tick decoration runtime scheduler");
                self.config_error_report =
                    Some(crate::config_error::ConfigErrorReport::runtime(error));
                self.schedule_redraw();
                self.runtime_scheduler_enabled = false;
                return 250;
            }
        };
        // What made the tick dirty (motion trace only).
        let dirty_summary = Self::motion_trace_enabled().then(|| {
            (
                tick.runtime_dirty,
                tick.dirty_window_ids.len(),
                tick.dirty_managed_window_ids.len(),
                tick.dirty_window_node_ids.len(),
                tick.dirty_layer_ids.len(),
                tick.actions.len(),
            )
        });
        if tick.dirty {
            if runtime_dirty_debug_enabled() {
                info!(
                    dirty_window_ids = ?tick.dirty_window_ids,
                    runtime_dirty = tick.runtime_dirty,
                    dirty_managed_window_ids = ?tick.dirty_managed_window_ids,
                    dirty_window_node_ids = ?tick.dirty_window_node_ids,
                    dirty_layer_ids = ?tick.dirty_layer_ids,
                    next_poll_in_ms = ?tick.next_poll_in_ms,
                    "runtime dirty debug: scheduler tick dirty"
                );
            }
            if tick.runtime_dirty || !tick.dirty_window_ids.is_empty() {
                self.runtime_poll_dirty = true;
            }
            if tick.runtime_dirty {
                self.layer_effect_evaluation_cache.clear();
                self.popup_effect_evaluation_cache.clear();
            } else if !tick.dirty_layer_ids.is_empty() {
                // Layer signatures are indexed per output rather than per
                // layer. Invalidate that domain only; window animation must
                // not force layer/popup effect evaluation every frame.
                self.layer_effect_evaluation_cache.clear();
            }
            self.mark_runtime_dirty_windows(
                tick.dirty_window_ids,
                tick.dirty_managed_window_ids,
                &tick.dirty_window_node_ids,
            );
            self.request_tty_maintenance("runtime-scheduler-dirty");
            self.schedule_redraw();
        }

        self.drain_runtime_host_messages();

        if !tick.actions.is_empty() {
            self.request_tty_maintenance("runtime-scheduler-actions");
            self.apply_runtime_window_actions(tick.actions);
            self.schedule_redraw();
        }

        if Self::motion_trace_enabled() {
            info!(
                source = if frame_time_ms.is_some() { "frame" } else { "timer" },
                tick_ms = now_ms,
                wall_ms = Duration::from(self.clock.now()).as_secs_f64() * 1000.0,
                dirty = tick.dirty,
                next_poll_in_ms = ?tick.next_poll_in_ms,
                output = ?frame.map(|(output, _)| output),
                // (runtime_dirty, windows, managed-only, node-only, layers, actions)
                dirty_summary = ?dirty_summary,
                "motion trace: scheduler tick"
            );
        }
        self.runtime_scheduler_enabled = tick.next_poll_in_ms.is_some();
        // Measured from this tick's timestamp; the runtime's clock may already be a little
        // ahead of it, which only makes the estimate early (a frame then asks, and the
        // runtime finds nothing due).
        self.runtime_scheduler_next_due_ms =
            tick.next_poll_in_ms.map(|delay| now_ms + delay as f64);
        self.runtime_scheduler_interval_ms(tick.next_poll_in_ms)
    }

    fn schedule_runtime_scheduler_kick(
        &mut self,
        loop_handle: &LoopHandle<'_, Self>,
        next_poll_in_ms: Option<u64>,
    ) {
        if next_poll_in_ms.is_none() {
            return;
        }

        let now_ms = Duration::from(self.clock.now()).as_secs_f64() * 1000.0;
        let due_ms = now_ms + next_poll_in_ms.unwrap_or_default() as f64;
        self.runtime_scheduler_next_due_ms = Some(
            self.runtime_scheduler_next_due_ms
                .map_or(due_ms, |current| current.min(due_ms)),
        );
        self.runtime_scheduler_kick_generation =
            self.runtime_scheduler_kick_generation.wrapping_add(1);
        let generation = self.runtime_scheduler_kick_generation;
        let initial_interval_ms = self.runtime_scheduler_interval_ms(next_poll_in_ms);
        let insert_result = loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(initial_interval_ms)),
            move |_, _, state| {
                state.record_event_source_wake("runtime-scheduler-kick");
                if state.runtime_scheduler_kick_generation != generation {
                    return TimeoutAction::Drop;
                }

                // An event-specific runtime response may temporarily report no next poll even
                // while another composition signal remains animated. Do not trust that cached
                // Rust-side bit to terminate this timer: the persistent scheduler timer parks
                // itself for 250 ms while a kick is active, so dropping both creates a visible
                // hand-off gap when pointer motion stops. One forced runtime tick establishes
                // the authoritative global animation state before deciding whether to stop.
                if state.frame_driven_runtime_scheduler_active() {
                    let interval_ms = state.runtime_frame_sync_interval_ms();
                    state.runtime_scheduler_kick_interval_ms = Some(interval_ms);
                    return TimeoutAction::ToDuration(Duration::from_millis(interval_ms));
                }
                let next_interval_ms = state.tick_runtime_scheduler_with(true);
                if state.runtime_scheduler_kick_generation != generation
                    || !state.runtime_scheduler_enabled
                {
                    if state.runtime_scheduler_kick_generation == generation {
                        state.runtime_scheduler_kick_active = false;
                        state.runtime_scheduler_kick_interval_ms = None;
                    }
                    TimeoutAction::Drop
                } else {
                    state.runtime_scheduler_kick_interval_ms = Some(next_interval_ms);
                    TimeoutAction::ToDuration(Duration::from_millis(next_interval_ms))
                }
            },
        );

        match insert_result {
            Ok(_) => {
                self.runtime_scheduler_kick_active = true;
                self.runtime_scheduler_kick_interval_ms = Some(initial_interval_ms);
            }
            Err(error) => {
                self.runtime_scheduler_kick_active = false;
                self.runtime_scheduler_kick_interval_ms = None;
                debug!(?error, "failed to schedule runtime scheduler kick");
            }
        }
    }

    pub(crate) fn schedule_runtime_scheduler_kick_from_state(
        &mut self,
        next_poll_in_ms: Option<u64>,
    ) {
        let loop_handle = self.loop_handle.clone();
        self.schedule_runtime_scheduler_kick(&loop_handle, next_poll_in_ms);
    }

    /// Start the config runtime and wire its host to the event loop: the
    /// runtime may send messages or ask for a tick from its own thread.
    fn launch_config_runtime(
        event_loop: &mut EventLoop<'static, Self>,
        runtime: &RuntimeBoot,
        socket_name: &OsStr,
    ) -> RuntimeHandle {
        let host = RuntimeHost::detached();
        let (ping, ping_source) =
            calloop::ping::make_ping().expect("Failed to create runtime host ping.");
        host.attach_ping(ping);
        event_loop
            .handle()
            .insert_source(ping_source, |_, _, state| {
                state.record_event_source_wake("runtime-host");
                state.drain_runtime_host_messages();
                if crate::backend::lock_scene::take_changed() {
                    state.schedule_redraw();
                }
                state.tick_output_overlays();
                state.schedule_output_overlay_tick();
                if state.config_runtime.host().take_wake_request() {
                    let _ = state.tick_runtime_scheduler_with(true);
                }
            })
            .expect("Failed to init runtime host source.");
        runtime.launch_with_display(host, Some(socket_name))
    }

    /// Apply everything the config runtime sent through its host, oldest
    /// first. Called right after each runtime request, so a reply's side
    /// effects land before the caller acts on the reply itself, and from the
    /// host ping for messages sent from the runtime's own thread.
    pub fn drain_runtime_host_messages(&mut self) {
        let mut reload_ready = None;
        while let Some(message) = self.config_runtime.host().pop() {
            match message {
                HostMessage::Env(updates) => {
                    crate::activation_environment::apply_runtime_env_updates(
                        updates,
                        "config-runtime",
                    );
                }
                HostMessage::Display(update) => self.apply_runtime_display_config_update(update),
                HostMessage::Workspace(update) => {
                    self.consume_runtime_workspace_config(Some(update));
                }
                HostMessage::KeyBindings(update) => {
                    self.apply_runtime_key_binding_config_update(update);
                }
                HostMessage::Pointer(update) => self.apply_runtime_pointer_config_update(update),
                HostMessage::Input(update) => self.apply_runtime_input_config_update(update),
                HostMessage::EventFilter(update) => self.apply_runtime_event_config_update(update),
                HostMessage::Process(update) => self.apply_runtime_process_config_update(update),
                HostMessage::ProcessActions(actions) => {
                    if !actions.is_empty() {
                        self.apply_runtime_process_actions(actions);
                    }
                }
                HostMessage::Debug(update) => self.consume_runtime_debug_config(Some(update)),
                HostMessage::Cursor(update) => self.apply_runtime_cursor_config_update(update),
                HostMessage::OutputPower(request) => {
                    self.apply_runtime_output_power_request(request);
                }
                HostMessage::Power(request) => self.apply_runtime_power_request(request),
                HostMessage::HeadlessOutput(request) => {
                    self.apply_runtime_headless_output_request(request);
                }
                HostMessage::PointerHookResult(invocation) => {
                    let loop_handle = self.loop_handle.clone();
                    self.handle_runtime_pointer_move_async_invocation(invocation, &loop_handle);
                }
                HostMessage::ReloadReady(result) => reload_ready = Some(result),
                HostMessage::Schedule(schedule) => self.apply_runtime_schedule(schedule),
                HostMessage::FramePacing(config) => {
                    if config != self.frame_pacing {
                        info!(outputs = ?config.outputs, "frame pacing changed");
                    }
                    self.frame_pacing = config;
                }
                HostMessage::OutputCompositions(compositions) => {
                    self.apply_output_compositions(compositions);
                }
                HostMessage::InputGrab(update) => self.apply_runtime_input_grab_update(update),
                HostMessage::CursorPosition(target) => self.set_cursor_position(target),
                HostMessage::CursorOverride(kind) => {
                    if self.config_cursor_override != kind {
                        self.config_cursor_override = kind;
                        self.schedule_redraw();
                    }
                }
                HostMessage::CursorTransform(transform) => {
                    self.set_config_cursor_transform(transform)
                }
                HostMessage::DragView(command) => self.apply_drag_view_command(command),
                HostMessage::SourcePickResult { id, answer } => {
                    self.finish_source_pick(id, answer);
                }
                HostMessage::StartLocked => self.start_session_locked(),
                // Both at a quiet point too, and `Quit` only once the loop runs: before that,
                // it would miss the stop.
                HostMessage::Quit => {
                    self.loop_handle.insert_idle(|state| state.shutdown());
                }
                HostMessage::Reload => {
                    self.loop_handle
                        .insert_idle(|state| state.reload_decoration_runtime());
                }
                HostMessage::ClearColor(color) => self.set_clear_color(color),
                HostMessage::BackgroundEffect(config) => {
                    if self.configured_background_effect != config {
                        self.configured_background_effect = config;
                        self.schedule_redraw();
                    }
                }
            }
        }
        // Swap at a quiet point of the loop rather than wherever the queue
        // happened to be drained (mid input dispatch, mid evaluation, ...).
        if let Some(result) = reload_ready {
            self.loop_handle
                .insert_idle(move |state| state.finish_prepared_reload(result));
        }
    }

    fn tick_output_overlays(&mut self) -> u64 {
        if self.output_overlays.is_idle() {
            return crate::backend::overlay::deadline_interval_ms();
        }
        let outputs: Vec<_> = self
            .space
            .outputs()
            .filter(|output| {
                self.runtime_output_render_enabled(&output.name())
                    && !self.powered_off_outputs.contains_key(&output.name())
            })
            .cloned()
            .collect();
        let unavailable =
            self.session_lock_active || (!self.tty_backends.is_empty() && !self.tty_session_active);
        if !self.tty_backends.is_empty() && !self.tty_session_active {
            crate::backend::overlay::close_all("Session paused");
        }
        if self.output_overlays.tick(&outputs, unavailable) {
            self.schedule_redraw();
            self.runtime_frame_sync_interval_ms()
                .min(crate::backend::overlay::deadline_interval_ms())
        } else {
            crate::backend::overlay::deadline_interval_ms()
        }
    }

    fn schedule_output_overlay_tick(&mut self) {
        if self.output_overlay_timer_active || !crate::backend::overlay::any() {
            return;
        }
        let interval = self.runtime_frame_sync_interval_ms();
        let result = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(interval)),
            |_, _, state| {
                let interval = state.tick_output_overlays();
                if crate::backend::overlay::any() {
                    TimeoutAction::ToDuration(Duration::from_millis(interval))
                } else {
                    state.output_overlay_timer_active = false;
                    TimeoutAction::Drop
                }
            },
        );
        match result {
            Ok(_) => self.output_overlay_timer_active = true,
            Err(error) => {
                crate::backend::overlay::close_all("Cannot schedule output effects");
                warn!(?error, "failed to schedule output overlay timer");
            }
        }
    }

    fn init_runtime_scheduler(event_loop: &mut EventLoop<'static, Self>) {
        let loop_handle = event_loop.handle();
        loop_handle
            .insert_source(Timer::immediate(), |_, _, state| {
                state.record_event_source_wake("runtime-scheduler-timer");
                if state.runtime_scheduler_kick_active && state.runtime_scheduler_enabled {
                    state.refresh_runtime_processes();
                    return TimeoutAction::ToDuration(Duration::from_millis(250));
                }
                if state.frame_driven_runtime_scheduler_active() {
                    state.refresh_runtime_processes();
                    return TimeoutAction::ToDuration(Duration::from_millis(
                        state.runtime_frame_sync_interval_ms(),
                    ));
                }
                let next_interval_ms = state.tick_runtime_scheduler();
                TimeoutAction::ToDuration(Duration::from_millis(next_interval_ms))
            })
            .expect("Failed to init runtime scheduler.");
    }

    pub fn warmup_decoration_runtime(&mut self) {
        let snapshot = WaylandWindowSnapshot {
            pid: None,
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            foreign_toplevel_id: None,
            tag: None,
            content_type: None,
            id: "__warmup__".into(),
            title: "warmup".into(),
            app_id: Some("shoji_wm.warmup".into()),
            position: WindowPositionSnapshot::default(),
            rect: WindowPositionSnapshot::default(),
            is_focused: false,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            parent_id: None,
            icon: None,
            interaction: DecorationInteractionSnapshot::default(),
        };

        let now_ms = Duration::from(self.clock.now()).as_millis() as u64;
        self.sync_runtime_display_state();
        let result = self.config_runtime.evaluate_window(&snapshot, now_ms);
        self.drain_runtime_host_messages();
        match result {
            Ok(_) => {}
            Err(error) => {
                warn!(?error, "failed to warm up decoration runtime");
                return;
            }
        }

        let _ = self.config_runtime.window_closed(&snapshot.id);
        debug!(window_id = snapshot.id, "warmed up decoration runtime");
    }

    /// `Super+Shift+R`: ask the runtime to prepare a hot reload. A runtime that
    /// builds its config in the background answers `Pending` and finishes
    /// later through `HostMessage::ReloadReady`.
    pub fn reload_decoration_runtime(&mut self) {
        let preparation = self.config_runtime.prepare_reload();
        self.drain_runtime_host_messages();
        match preparation {
            Ok(ReloadPreparation::Ready) => self.swap_reloaded_decoration_runtime(),
            Ok(ReloadPreparation::Pending) => {
                info!(
                    runtime = self.config_runtime.name(),
                    "preparing config hot reload in the background"
                );
            }
            Err(error) => self.report_hot_reload_failure(error),
        }
    }

    fn finish_prepared_reload(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.swap_reloaded_decoration_runtime(),
            Err(error) => self.report_hot_reload_error(error),
        }
    }

    fn report_hot_reload_error(&mut self, error: impl std::fmt::Debug + ToString) {
        warn!(
            ?error,
            runtime = self.config_runtime.name(),
            "failed to hot reload config"
        );
        self.config_error_report = Some(crate::config_error::ConfigErrorReport::hot_reload(error));
        self.schedule_redraw();
    }

    /// A runtime without hot reload is not an error the user has to fix, so
    /// it gets a notice that goes away on its own instead of a sticky error.
    fn report_hot_reload_failure(&mut self, error: RuntimeError) {
        if !matches!(error, RuntimeError::Unsupported(_)) {
            self.report_hot_reload_error(error);
            return;
        }
        info!(runtime = self.config_runtime.name(), %error, "config hot reload is not available");
        // Never cover a real error with a notice that is about to vanish.
        if self
            .config_error_report
            .as_ref()
            .is_some_and(|report| report.expires_at.is_none())
        {
            return;
        }
        self.config_error_report = Some(
            crate::config_error::ConfigErrorReport::hot_reload_unavailable(
                error,
                HOT_RELOAD_UNAVAILABLE_NOTICE_DURATION,
            ),
        );
        self.schedule_redraw();
        if let Err(error) = self.loop_handle.insert_source(
            Timer::from_duration(HOT_RELOAD_UNAVAILABLE_NOTICE_DURATION),
            |_, _, state| {
                // A later notice carries a later deadline and its own timer.
                if state
                    .config_error_report
                    .as_ref()
                    .is_some_and(|report| report.is_expired(Instant::now()))
                {
                    state.config_error_report = None;
                    // Effect failures hidden behind the notice must show up again.
                    crate::backend::shader_effect::reset_effect_error_reports();
                    state.request_full_damage();
                    state.schedule_redraw();
                }
                TimeoutAction::Drop
            },
        ) {
            warn!(?error, "failed to schedule hot reload notice removal");
        }
    }

    fn swap_reloaded_decoration_runtime(&mut self) {
        crate::backend::overlay::close_all("Config reloaded");
        // The reloaded config was never asked; the portal asks its own pickers.
        self.abandon_source_picks();
        self.output_overlays.clear();
        // Windows that are mid-close hold GPU snapshots whose release depends
        // on the current config's close handshake (`closePoll` →
        // `finalizeClose`). The reloaded config knows nothing about them, so
        // finalize deterministically at the reload boundary instead of
        // leaving the textures to the watchdog deadline.
        self.finalize_all_closing_snapshots("config-hot-reload");

        // The reloaded config knows nothing about a grab the old one held,
        // nor about its drag views and cursor override or transform.
        self.end_runtime_input_grab(None);
        self.dnd.reset_views(Instant::now());
        self.config_cursor_override = None;
        self.set_config_cursor_transform(None);
        self.set_clear_color(DEFAULT_CLEAR_COLOR);
        // The new config reports the hooks it listens to only when it has
        // any: start from none, so the old config's do not stay on.
        self.apply_runtime_event_config_update(RuntimeEventConfigUpdate::default());
        self.sync_runtime_display_state();
        self.power_reload_starting();
        let reload_result = self.config_runtime.reload();
        self.drain_runtime_host_messages();
        self.power_reload_finished(reload_result.is_ok());
        if let Err(error) = reload_result {
            self.report_hot_reload_failure(error);
            return;
        }

        match self.config_runtime.background_effect_config() {
            Ok(config) => {
                self.configured_background_effect = config;
            }
            Err(error) => {
                warn!(
                    ?error,
                    "failed to load hot-reloaded background effect config"
                );
                self.config_error_report =
                    Some(crate::config_error::ConfigErrorReport::hot_reload(error));
                self.schedule_redraw();
                return;
            }
        }

        self.runtime_scheduler_enabled = true;
        self.mark_all_window_decoration_policies_reloaded();
        self.config_error_report = None;
        self.failed_frame_evaluations.clear();
        // The overlay was just cleared: effect failures that are still there must show up again.
        crate::backend::shader_effect::reset_effect_error_reports();
        self.runtime_poll_dirty = true;
        let live_window_ids = self
            .space
            .elements()
            .map(|window| self.snapshot_window(window).id)
            .collect::<Vec<_>>();
        self.runtime_node_only_window_ids.clear();
        self.runtime_dirty_window_ids.extend(live_window_ids);
        self.configured_layer_effects.clear();
        self.configured_popup_effects.clear();
        self.configured_popup_surface_policies.clear();
        self.layer_effect_evaluation_cache.clear();
        self.popup_effect_evaluation_cache.clear();
        // A reload after editing only a shader file leaves every effect spec equal, so no
        // element reports damage; redraw everything once so the rebuilt programs show.
        self.request_full_damage();
        self.request_tty_maintenance("config-hot-reload");
        self.schedule_redraw();
        info!(runtime = self.config_runtime.name(), "hot reloaded config");
    }

    fn set_config_cursor_transform(&mut self, transform: Option<crate::cursor::CursorTransform>) {
        if self.config_cursor_transform == transform {
            return;
        }
        self.config_cursor_transform = transform;
        if transform.is_none() {
            // Nothing draws from the untransformed cursor textures until a
            // transform is set again, which redraws them anyway.
            self.cursor_transform_caches.clear();
        }
        self.schedule_redraw();
    }

    fn set_clear_color(&mut self, color: [f32; 4]) {
        if self.clear_color != color {
            self.clear_color = color;
            // The damage trackers only repaint what changed; the clear shows
            // wherever nothing is drawn.
            self.request_full_damage();
            self.schedule_redraw();
        }
    }

    /// `COMPOSITOR.session.startLocked`: lock before the first client runs.
    /// Only the first config load gets here early enough (no client request
    /// is dispatched before it); a hot reload must not lock a running session
    /// with no locker in sight.
    fn start_session_locked(&mut self) {
        if self.initial_config_enabled {
            info!("startLocked only applies when the compositor starts; ignored on reload");
            return;
        }
        if !self.session_lock_active {
            info!("session starts locked (config)");
            self.set_session_lock_active(true);
        }
    }

    pub fn enable_initial_decoration_runtime(&mut self) {
        self.sync_runtime_display_state();
        let lifecycle_result = self.config_runtime.enable();
        self.drain_runtime_host_messages();
        self.initial_config_enabled = true;
        if let Err(error) = lifecycle_result {
            warn!(?error, "failed to run initial config lifecycle");
            self.config_error_report =
                Some(crate::config_error::ConfigErrorReport::initial_load(error));
            self.schedule_redraw();
            return;
        }

        let background_effect_result = self.config_runtime.background_effect_config();
        match background_effect_result {
            Ok(config) => {
                self.configured_background_effect = config;
            }
            Err(error) => {
                warn!(?error, "failed to load configured background effect");
                self.config_error_report =
                    Some(crate::config_error::ConfigErrorReport::initial_load(error));
                self.schedule_redraw();
                return;
            }
        }

        self.config_error_report = None;
        self.failed_frame_evaluations.clear();
        // The overlay was just cleared: effect failures that are still there must show up again.
        crate::backend::shader_effect::reset_effect_error_reports();
        self.runtime_poll_dirty = true;
        self.request_tty_maintenance("config-initial-load");
        self.schedule_redraw();
    }

    pub fn snapshot_outputs(&self) -> std::collections::BTreeMap<String, WaylandOutputSnapshot> {
        self.runtime_connected_outputs()
            .into_iter()
            .map(|output| {
                let name = output.name();
                let physical = output.physical_properties();
                // Prefer the DRM-backed list, which still carries each mode's
                // pixel clock; fall back to the wl_output modes (no clock) for
                // backends with no DRM behind them.
                let available_modes =
                    match crate::backend::tty::tty_output_available_mode_clocks(self, &name) {
                        Some(modes) => modes
                            .into_iter()
                            .map(|(mode, clock_khz)| OutputModeSnapshot {
                                width: mode.size.w,
                                height: mode.size.h,
                                refresh_rate: mode.refresh as f64 / 1000.0,
                                clock_khz: Some(clock_khz),
                            })
                            .collect::<Vec<_>>(),
                        None => tty_output_available_modes(self, &name)
                            .unwrap_or_else(|| output.modes())
                            .into_iter()
                            .map(|mode| OutputModeSnapshot {
                                width: mode.size.w,
                                height: mode.size.h,
                                refresh_rate: mode.refresh as f64 / 1000.0,
                                clock_khz: None,
                            })
                            .collect::<Vec<_>>(),
                    };
                // Report the mode size in the output's transformed orientation
                // so config-side logical-size math (`resolution / scale`) stays
                // correct on rotated outputs. `availableModes` stay physical.
                let transform = output.current_transform();
                let resolution = output.current_mode().map(|mode| {
                    let size = transform.transform_size(mode.size);
                    OutputModeSnapshot {
                        width: size.w,
                        height: size.h,
                        refresh_rate: mode.refresh as f64 / 1000.0,
                        clock_khz: None,
                    }
                });
                let location = output.current_location();
                (
                    name.clone(),
                    WaylandOutputSnapshot {
                        name: name.clone(),
                        description: Some(output.description()),
                        make: Some(physical.make),
                        model: Some(physical.model),
                        serial: Some(physical.serial_number),
                        connector: Some(name.clone()),
                        enabled: self.runtime_output_workspace_enabled(&name),
                        resolution,
                        position: OutputPositionSnapshot {
                            x: location.x,
                            y: location.y,
                        },
                        scale: output.current_scale().fractional_scale(),
                        transform: transform.into(),
                        available_modes,
                        subpixel: physical.subpixel.into(),
                        detected_subpixel: detected_subpixel(&output).into(),
                        hdr_supported: self
                            .output_color
                            .get(&name)
                            .is_some_and(|color| color.edid_hdr.is_some()),
                        hdr_capabilities: self
                            .output_color
                            .get(&name)
                            .and_then(|color| color.edid_hdr)
                            .map(|edid| crate::ssd::HdrCapabilitiesSnapshot {
                                pq: edid.supports_pq,
                                hlg: edid.supports_hlg,
                                max_luminance: edid.max_luminance,
                                max_frame_average_luminance: edid.max_frame_avg_luminance,
                                min_luminance: edid.min_luminance,
                                max_sdr_luminance: edid.max_sdr_luminance,
                            }),
                        hdr: self
                            .output_color
                            .get(&name)
                            .and_then(|color| match color.mode {
                                crate::color::OutputColorMode::Hdr10 {
                                    max_display_luminance,
                                    min_display_luminance,
                                    sdr_white_luminance,
                                    ..
                                } => Some(crate::ssd::HdrStateSnapshot {
                                    max_luminance: max_display_luminance,
                                    min_luminance: min_display_luminance,
                                    sdr_luminance: sdr_white_luminance,
                                }),
                                crate::color::OutputColorMode::Sdr => None,
                            }),
                        vrr_supported: crate::backend::tty::tty_output_vrr_capable(self, &name),
                        hdmi: self
                            .output_color
                            .get(&name)
                            .and_then(|color| color.hdmi_link)
                            .map(|link| crate::ssd::HdmiLinkSnapshot {
                                standard: link.standard(),
                                max_tmds_khz: link.max_tmds_khz,
                                max_bandwidth_gbps: link.max_bandwidth_gbps(),
                            }),
                    },
                )
            })
            .collect()
    }

    pub(crate) fn runtime_connected_outputs(&self) -> Vec<Output> {
        let mut outputs = std::collections::BTreeMap::new();
        for output in self.space.outputs().chain(&self.headless_outputs) {
            outputs.insert(output.name(), output.clone());
        }
        for output in tty_connected_outputs(self) {
            outputs.insert(output.name(), output);
        }
        outputs.into_values().collect()
    }

    /// Advertise each output's subpixel layout: the display config's when it
    /// names one, the detected one otherwise. Runs on every display config
    /// apply and hotplug, so deleting the setting restores the detected value.
    fn apply_runtime_output_subpixels(&self, outputs: &[Output]) {
        for output in outputs {
            let detected = detected_subpixel(output);
            let configured = self
                .runtime_output_configs
                .get(&output.name())
                .and_then(|config| config.subpixel);
            output.set_subpixel(crate::config::resolve_output_subpixel(configured, detected));
        }
    }

    fn runtime_output_mode_setting(&self, output_name: &str) -> RuntimeOutputMode {
        if self.runtime_kept_output.as_deref() == Some(output_name) {
            return RuntimeOutputMode::Extend;
        }
        self.runtime_output_configs
            .get(output_name)
            .map(RuntimeOutputConfig::mode)
            .unwrap_or(RuntimeOutputMode::Extend)
    }

    fn runtime_output_workspace_enabled(&self, output_name: &str) -> bool {
        self.runtime_output_mode_setting(output_name) == RuntimeOutputMode::Extend
    }

    pub fn runtime_output_render_enabled(&self, output_name: &str) -> bool {
        self.runtime_output_mode_setting(output_name) != RuntimeOutputMode::Disabled
    }

    fn resolve_runtime_output_mode(
        &self,
        output: &Output,
        preference: &RuntimeDisplayModePreference,
    ) -> Option<OutputMode> {
        let modes =
            tty_output_available_modes(self, &output.name()).unwrap_or_else(|| output.modes());
        if modes.is_empty() {
            return output.current_mode();
        }
        match preference {
            RuntimeDisplayModePreference::Best(value) if value == "best" => {
                // Rank the preferred *resolution* (seeded from the
                // connector's PREFERRED/native timing at connect) above raw
                // pixel area, mirroring select_output_mode in the tty
                // backend: kernel `video=` parameters inject synthetic modes
                // into every connector, and on panels like the UX482
                // ScreenPad (native 1920x515) a synthetic 1920x1080 would
                // otherwise win and drive the panel at a timing it cannot
                // display. Compare sizes only, not the full mode: the
                // PREFERRED timing is typically the native resolution at
                // 60Hz, and a full-mode match would pin such panels to 60Hz
                // even when higher-refresh modes at the same resolution
                // exist. The trailing refresh key picks the fastest one.
                let preferred_size = output.preferred_mode().map(|mode| mode.size);
                modes.into_iter().max_by_key(|mode| {
                    (
                        Some(mode.size) == preferred_size,
                        i64::from(mode.size.w) * i64::from(mode.size.h),
                        mode.refresh,
                    )
                })
            }
            RuntimeDisplayModePreference::Exact {
                width,
                height,
                refresh_rate,
            } => {
                let exact = modes
                    .into_iter()
                    .filter(|mode| {
                        mode.size.w == i32::from(*width) && mode.size.h == i32::from(*height)
                    })
                    .collect::<Vec<_>>();
                if exact.is_empty() {
                    return None;
                }
                match refresh_rate {
                    Some(refresh_rate) => exact.into_iter().min_by_key(|mode| {
                        ((mode.refresh as f64 / 1000.0 - refresh_rate).abs() * 1000.0) as i64
                    }),
                    None => exact.into_iter().max_by_key(|mode| mode.refresh),
                }
            }
            _ => None,
        }
    }

    fn runtime_output_target_scale_value(&self, output: &Output) -> f64 {
        self.runtime_output_configs
            .get(&output.name())
            .and_then(|config| config.scale)
            .unwrap_or_else(|| output.current_scale().fractional_scale())
            .max(0.1)
    }

    fn runtime_output_logical_width_for_mode(
        transform: Transform,
        mode: OutputMode,
        scale: f64,
    ) -> i32 {
        let physical_size = transform.transform_size(mode.size);
        ((physical_size.w as f64) / scale.max(0.1)).round().max(1.0) as i32
    }

    fn resolve_runtime_output_mirror_mode(
        &self,
        output: &Output,
        source_mode: OutputMode,
    ) -> Option<OutputMode> {
        let modes =
            tty_output_available_modes(self, &output.name()).unwrap_or_else(|| output.modes());
        let matching_size = modes
            .into_iter()
            .filter(|mode| mode.size == source_mode.size)
            .collect::<Vec<_>>();
        if matching_size.is_empty() {
            return output.current_mode();
        }
        matching_size
            .into_iter()
            .min_by_key(|mode| (i64::from(mode.refresh) - i64::from(source_mode.refresh)).abs())
    }

    pub fn apply_runtime_display_config_update(&mut self, update: RuntimeDisplayConfigUpdate) {
        for (output_name, config) in update.outputs {
            match config {
                Some(config) => {
                    self.runtime_output_configs.insert(output_name, config);
                }
                None => {
                    self.runtime_output_configs.remove(&output_name);
                }
            }
        }
        // The HDR opt-in lives in this config: widen/narrow the protocol
        // advertisement and re-resolve connected outputs, which connect
        // before the TypeScript config evaluates.
        crate::color::set_session_hdr_configured(
            self.runtime_output_configs
                .values()
                .any(|config| config.hdr.as_ref().is_some_and(|hdr| hdr.enabled())),
        );
        crate::backend::tty::refresh_tty_output_color_modes(self);
        self.apply_runtime_display_configuration();
        self.notify_runtime_outputs_changed();
    }

    pub fn apply_runtime_display_configuration(&mut self) {
        // Decided anew below, from what the config itself says.
        self.runtime_kept_output = None;
        let outputs = self.runtime_connected_outputs();
        if outputs.is_empty() {
            return;
        }

        self.apply_runtime_output_subpixels(&outputs);
        crate::backend::tty::sync_output_vrr(self);

        let mut extend_output_names = outputs
            .iter()
            .filter(|&output| {
                self.runtime_output_mode_setting(&output.name()) == RuntimeOutputMode::Extend
            })
            .map(|output| output.name())
            .collect::<std::collections::BTreeSet<_>>();
        // Nobody sees a headless output, so one with a connector goes first.
        if extend_output_names.is_empty()
            && let Some(output) = outputs
                .iter()
                .find(|output| self.headless_output_index(&output.name()).is_none())
                .or(outputs.first())
        {
            warn!(
                output = %output.name(),
                "runtime display config disabled every output; keeping one output extended"
            );
            extend_output_names.insert(output.name());
            self.runtime_kept_output = Some(output.name());
        }

        let mut target_modes = std::collections::BTreeMap::new();
        let mut target_scales = std::collections::BTreeMap::new();
        let mut target_transforms = std::collections::BTreeMap::new();
        for output in &outputs {
            let target_mode = self
                .runtime_output_configs
                .get(&output.name())
                .and_then(|config| config.resolution.as_ref())
                .and_then(|preference| self.resolve_runtime_output_mode(output, preference));
            target_modes.insert(output.name(), target_mode.or_else(|| output.current_mode()));
            target_scales.insert(
                output.name(),
                self.runtime_output_target_scale_value(output),
            );
            // The config draft is declarative: an omitted transform means
            // "normal", not "keep whatever was set before".
            target_transforms.insert(
                output.name(),
                self.runtime_output_configs
                    .get(&output.name())
                    .and_then(|config| config.transform)
                    .unwrap_or_default()
                    .to_smithay(),
            );
        }

        let mut manual_positions = std::collections::BTreeMap::new();
        let mut auto_outputs = Vec::new();
        for output in &outputs {
            if !extend_output_names.contains(&output.name()) {
                continue;
            }
            match self
                .runtime_output_configs
                .get(&output.name())
                .and_then(|config| config.position.as_ref())
            {
                Some(RuntimeOutputPositionPreference::Exact { x, y }) => {
                    manual_positions.insert(output.name(), (*x, *y));
                }
                Some(RuntimeOutputPositionPreference::Auto(value)) if value == "auto" => {
                    auto_outputs.push(output.name());
                }
                None => auto_outputs.push(output.name()),
                _ => auto_outputs.push(output.name()),
            }
        }

        auto_outputs.sort_by_key(|name| self.output_auto_sort_key(name));
        let mut auto_cursor_x = manual_positions
            .iter()
            .filter_map(|(name, (x, _))| {
                let mode = target_modes.get(name).and_then(|mode| *mode)?;
                let scale = target_scales.get(name).copied().unwrap_or(1.0);
                let transform = target_transforms
                    .get(name)
                    .copied()
                    .unwrap_or(Transform::Normal);
                Some(x + Self::runtime_output_logical_width_for_mode(transform, mode, scale))
            })
            .max()
            .unwrap_or(0);

        let mut target_positions = std::collections::BTreeMap::new();
        for (name, (x, y)) in manual_positions {
            target_positions.insert(name, Point::from((x, y)));
        }
        for output_name in auto_outputs {
            target_positions.insert(output_name.clone(), Point::from((auto_cursor_x, 0)));
            if let Some(mode) = target_modes.get(&output_name).and_then(|mode| *mode) {
                let scale = target_scales.get(&output_name).copied().unwrap_or(1.0);
                let transform = target_transforms
                    .get(&output_name)
                    .copied()
                    .unwrap_or(Transform::Normal);
                auto_cursor_x +=
                    Self::runtime_output_logical_width_for_mode(transform, mode, scale);
            }
        }

        let mut mirror_outputs = Vec::new();
        let mut disabled_outputs = Vec::new();
        for output in &outputs {
            let name = output.name();
            if extend_output_names.contains(&name) {
                continue;
            }
            match self.runtime_output_mode_setting(&name) {
                RuntimeOutputMode::Mirror => mirror_outputs.push(output.clone()),
                RuntimeOutputMode::Disabled | RuntimeOutputMode::Extend => {
                    disabled_outputs.push(output.clone())
                }
            }
        }

        for output in &outputs {
            crate::output_mirror::set_source(output, None);
        }
        for output in disabled_outputs {
            let name = output.name();
            self.space.unmap_output(&output);
            self.remove_output_global(&output);
            self.screencopy_state.remove_output(&output);
            crate::backend::image_copy_capture_render::fail_pending_output_capture(
                &mut self.image_copy_capture_pending,
                &output,
                smithay::wayland::image_copy_capture::CaptureFailureReason::Unknown,
            );
            self.output_capture_mirrors.remove(&name);
            self.hdr_pipelines.remove(&name);
            self.hdr_cursor_caches.remove(&name);
            self.cursor_transform_caches.remove(&name);
            self.runtime_animation_outputs.remove(&name);
            self.layer_effect_evaluation_cache.remove(&name);
            self.popup_effect_evaluation_cache.remove(&name);
            self.session_lock_surfaces.remove(&name);
            self.damage_blink_visible.remove(&name);
            self.damage_blink_pending.remove(&name);
            self.damage_blink_catching_up.remove(&name);
        }

        for output in outputs {
            let name = output.name();
            if !extend_output_names.contains(&name) {
                continue;
            }
            let target_mode = target_modes.get(&name).and_then(|mode| *mode);
            let target_position = target_positions
                .get(&name)
                .copied()
                .unwrap_or_else(|| output.current_location());
            let target_scale = self
                .runtime_output_configs
                .get(&name)
                .and_then(|config| config.scale)
                .map(|_| OutputScale::Fractional(target_scales.get(&name).copied().unwrap_or(1.0)));

            let target_transform = target_transforms
                .get(&name)
                .copied()
                .unwrap_or(Transform::Normal);

            if let Some(mode) = target_mode {
                let current_mode = output.current_mode();
                if current_mode != Some(mode) {
                    let _ = apply_tty_output_mode(self, &name, mode);
                }
            }

            output.change_current_state(
                target_mode,
                Some(target_transform),
                target_scale,
                Some(target_position),
            );
            self.create_output_global(&output);
            self.space.map_output(&output, target_position);
        }

        for output in mirror_outputs {
            let name = output.name();
            let Some(source_name) = self
                .runtime_output_configs
                .get(&name)
                .and_then(|config| config.source.as_ref())
                .filter(|source| extend_output_names.contains(*source))
                .cloned()
            else {
                self.space.unmap_output(&output);
                continue;
            };
            let Some(source_position) = target_positions.get(&source_name).copied() else {
                self.space.unmap_output(&output);
                continue;
            };
            let source_output = self
                .space
                .outputs()
                .find(|candidate| candidate.name() == source_name)
                .cloned();
            crate::output_mirror::set_source(&output, source_output.as_ref());
            let source_mode = target_modes.get(&source_name).and_then(|mode| *mode);
            let target_mode = source_mode
                .and_then(|mode| self.resolve_runtime_output_mirror_mode(&output, mode))
                .or_else(|| output.current_mode());
            let target_scale_value = target_scales
                .get(&source_name)
                .copied()
                .unwrap_or_else(|| output.current_scale().fractional_scale())
                .max(0.1);
            let target_scale = Some(OutputScale::Fractional(target_scale_value));

            if let Some(mode) = target_mode
                && output.current_mode() != Some(mode)
            {
                let _ = apply_tty_output_mode(self, &name, mode);
            }
            // Mirror outputs always render untransformed; reset any transform
            // left over from a previous extend configuration.
            output.change_current_state(
                target_mode,
                Some(Transform::Normal),
                target_scale,
                Some(source_position),
            );
            // What is on it is the source's: clients have nothing to put there.
            if self.runtime_output_globals.contains_key(&name) {
                self.remove_output_global(&output);
            }
            // After the outputs of the desktop, so that whoever looks for the
            // output at a point or of a window finds the source first.
            self.space.unmap_output(&output);
            self.space.map_output(&output, source_position);
        }

        for output in self.space.outputs() {
            if let Some(geometry) = self.space.output_geometry(output) {
                self.pending_decoration_damage.add(LogicalRect::new(
                    geometry.loc.x,
                    geometry.loc.y,
                    geometry.size.w,
                    geometry.size.h,
                ));
            }
        }
        self.configure_session_lock_surfaces();
        // An output that moved or changed scale moves the pointer on it.
        self.update_cursor_capture_sessions();
        // Outputs this configuration disabled go dark (and enabled ones come back).
        crate::backend::tty::sync_output_power(self);
        self.schedule_redraw();
    }

    pub fn sync_runtime_display_state(&mut self) {
        let outputs = self.snapshot_outputs();
        self.config_runtime.sync_display_state(outputs);
        let input_state = self.runtime_input_device_state().clone();
        self.config_runtime.sync_input_state(input_state);
    }

    /// A panel backlight changed. HDR10 outputs whose SDR white follows the
    /// backlight re-resolve it (see `crate::backlight`), and the config sees
    /// the new SDR white in the output state.
    pub fn backlight_changed(&mut self) {
        let any_hdr = self
            .output_color
            .values()
            .any(|color| matches!(color.mode, crate::color::OutputColorMode::Hdr10 { .. }));
        if any_hdr && crate::backend::tty::refresh_tty_output_color_modes(self) {
            self.sync_runtime_display_state();
        }
    }

    pub fn notify_runtime_outputs_changed(&mut self) {
        self.sync_runtime_display_state();
        self.runtime_scheduler_enabled = true;
        self.runtime_poll_dirty = true;
        self.request_tty_maintenance("runtime-output-change");
        self.schedule_redraw();
    }

    pub fn consume_runtime_display_config(&mut self, update: Option<RuntimeDisplayConfigUpdate>) {
        if let Some(update) = update {
            self.apply_runtime_display_config_update(update);
        }
    }

    pub fn apply_runtime_key_binding_config_update(
        &mut self,
        update: RuntimeKeyBindingConfigUpdate,
    ) {
        self.runtime_builtin_shortcuts = update.builtin;
        self.runtime_key_binding_entries = update
            .entries
            .into_iter()
            .map(|entry| (entry.id.clone(), entry))
            .collect();
        self.runtime_key_bindings = compile_runtime_key_bindings(&self.runtime_key_binding_entries);
    }

    pub fn consume_runtime_key_binding_config(
        &mut self,
        update: Option<RuntimeKeyBindingConfigUpdate>,
    ) {
        if let Some(update) = update {
            self.apply_runtime_key_binding_config_update(update);
        }
    }

    pub fn apply_runtime_pointer_config_update(&mut self, update: RuntimePointerConfigUpdate) {
        self.pointer_regions.set_regions(update.regions);
        self.app_lock_ignored_setting = update.app_lock_ignored;
        self.app_lock_ignore_modifier = update.app_lock_ignore_modifier.and_then(|shortcut| {
            parse_runtime_pointer_modifier(&shortcut)
                .inspect_err(|error| {
                    tracing::warn!(
                        app_lock_ignore_modifier = shortcut,
                        ?error,
                        "ignoring invalid runtime pointer modifier"
                    );
                })
                .ok()
        });
        self.refresh_app_lock_ignored();
        self.runtime_window_move_modifier = update.window_move_modifier.and_then(|shortcut| {
            match parse_runtime_pointer_modifier(&shortcut) {
                Ok(modifier) => Some(modifier),
                Err(error) => {
                    tracing::warn!(
                        window_move_modifier = shortcut,
                        ?error,
                        "ignoring invalid runtime pointer modifier"
                    );
                    None
                }
            }
        });

        self.runtime_window_resize_modifier =
            update.window_resize_modifier.and_then(
                |shortcut| match parse_runtime_pointer_modifier(&shortcut) {
                    Ok(modifier) => Some(modifier),
                    Err(error) => {
                        tracing::warn!(
                            window_resize_modifier = shortcut,
                            ?error,
                            "ignoring invalid runtime pointer modifier"
                        );
                        None
                    }
                },
            );
    }

    pub fn consume_runtime_pointer_config(&mut self, update: Option<RuntimePointerConfigUpdate>) {
        if let Some(update) = update {
            self.apply_runtime_pointer_config_update(update);
        }
    }

    pub fn register_libinput_device(&mut self, mut device: input::Device) {
        let key = libinput_device_key(&mut device);
        let snapshot = snapshot_for_libinput_device(&mut device);
        if snapshot.kind.keyboard
            && let Some(keyboard) = self.seat.get_keyboard()
        {
            device.led_update(keyboard.led_state().into());
        }
        self.runtime_input_devices.insert(key.clone(), snapshot);
        self.runtime_libinput_devices.insert(key, device);
        let input_state = self.runtime_input_device_state().clone();
        self.config_runtime.sync_input_state(input_state);
        self.apply_runtime_input_config_to_devices();
    }

    pub fn unregister_libinput_device(&mut self, mut device: input::Device) {
        let key = libinput_device_key(&mut device);
        if let Some(snapshot) = self.runtime_input_devices.get(&key)
            && self.runtime_active_keyboard_device.as_ref() == Some(snapshot)
        {
            self.runtime_active_keyboard_device = None;
        }
        self.runtime_input_devices.remove(&key);
        self.runtime_libinput_devices.remove(&key);
        let input_state = self.runtime_input_device_state().clone();
        self.config_runtime.sync_input_state(input_state);
        self.apply_runtime_input_config_to_devices();
    }

    pub fn runtime_input_device_state(&self) -> &BTreeMap<String, RuntimeInputDeviceSnapshot> {
        &self.runtime_input_devices
    }

    fn apply_runtime_input_config_to_devices(&mut self) {
        apply_keyboard_config(self);
        apply_config_to_libinput_devices(
            &self.runtime_input_config,
            &self.runtime_input_devices,
            &mut self.runtime_libinput_devices,
        );
    }

    pub fn apply_runtime_input_config_update(&mut self, update: RuntimeInputConfigUpdate) {
        self.runtime_input_config = update.config;
        self.runtime_applied_xkb_config = None;
        self.apply_runtime_input_config_to_devices();
    }

    pub fn consume_runtime_input_config(&mut self, update: Option<RuntimeInputConfigUpdate>) {
        if let Some(update) = update {
            self.apply_runtime_input_config_update(update);
        }
    }

    pub fn apply_runtime_event_config_update(&mut self, update: RuntimeEventConfigUpdate) {
        self.runtime_dnd_enabled = update.dnd;
        self.runtime_source_pick_enabled = update.source_pick;
        self.runtime_screencast_max_fps = update.screencast_max_fps;
        if !update.source_pick {
            self.abandon_source_picks();
        }
        self.runtime_pointer_move_enabled = update.pointer_move;
        self.runtime_pointer_move_async_enabled = update.pointer_move_async;
        self.runtime_gesture_swipe_enabled = update.gesture_swipe;
        self.runtime_gesture_swipe_async_enabled = update.gesture_swipe_async;
        self.runtime_gesture_pinch_enabled = update.gesture_pinch;
        self.runtime_gesture_pinch_async_enabled = update.gesture_pinch_async;
    }

    pub fn consume_runtime_event_config(&mut self, update: Option<RuntimeEventConfigUpdate>) {
        if let Some(update) = update {
            self.apply_runtime_event_config_update(update);
        }
    }

    pub fn consume_runtime_workspace_config(
        &mut self,
        update: Option<RuntimeWorkspaceConfigUpdate>,
    ) {
        if let Some(mut update) = update {
            let virtual_desktops = update.virtual_desktops.take();
            let outputs = self.space.outputs().cloned().collect::<Vec<_>>();
            self.ext_workspace_manager_state
                .sync::<Self>(update, &self.display_handle, &outputs);
            // Every update carries the whole model: no desktops means none.
            self.consume_runtime_virtual_desktop_config(virtual_desktops);
        }
    }

    pub fn consume_runtime_debug_config(
        &mut self,
        update: Option<crate::runtime_debug::RuntimeDebugConfigUpdate>,
    ) {
        if let Some(update) = update {
            self.fps_counter.set_enabled(update.fps_counter);
            crate::profiler::set_enabled(update.profile);
            self.set_damage_blink_runtime(update.damage_blink);
        }
    }

    /// Applies `COMPOSITOR.debug.damageBlink`.
    pub fn set_damage_blink_runtime(&mut self, enabled: bool) {
        let enabled = enabled || self.damage_blink_forced;
        if enabled == self.damage_blink_enabled {
            return;
        }
        self.damage_blink_enabled = enabled;
        if enabled {
            // The blink trackers last saw a frame from whenever blinking was last on, so
            // their first frame reports everything that changed since then. Let that frame
            // only catch them up.
            self.damage_blink_catching_up = self.space.outputs().map(Output::name).collect();
        } else {
            // The overlay's elements are gone from the next frame, which repaints under
            // them.
            self.damage_blink_visible.clear();
            self.damage_blink_pending.clear();
            self.damage_blink_catching_up.clear();
        }
        self.schedule_redraw();
    }

    pub fn apply_runtime_cursor_config_update(
        &mut self,
        update: crate::cursor::RuntimeCursorConfigUpdate,
    ) {
        if !self.cursor_theme.apply_runtime_config(update) {
            return;
        }
        self.pointer_images.clear();
        self.current_pointer_image = None;
        self.pointer_element.clear_buffer();
        self.request_tty_maintenance("runtime-cursor-config");
        self.schedule_redraw();
    }

    /// Mark the windows a runtime turn left dirty. `dirty_window_node_ids` lists the ones
    /// whose change stayed inside nodes (node props, shader uniforms): those keep the cached
    /// patch / uniform paths instead of a full re-evaluation. Every turn reports it — a key
    /// binding, a gesture or a pointer hook as much as a scheduler tick — and dropping it
    /// re-evaluated every window a turn touched in full: a tiled workspace scrolled by a
    /// key or a swipe re-evaluated all its tiles on each step.
    pub fn mark_runtime_dirty_windows(
        &mut self,
        dirty_window_ids: impl IntoIterator<Item = String>,
        dirty_managed_window_ids: impl IntoIterator<Item = String>,
        dirty_window_node_ids: &HashMap<String, Vec<String>>,
    ) {
        let managed_only = dirty_managed_window_ids
            .into_iter()
            .collect::<std::collections::HashSet<_>>();
        for window_id in dirty_window_ids {
            let node_only = dirty_window_node_ids.contains_key(&window_id);
            if runtime_dirty_debug_enabled() {
                info!(
                    window_id = %window_id,
                    managed_only = managed_only.contains(&window_id),
                    node_only,
                    "runtime dirty debug: mark window dirty"
                );
            }
            let already_dirty = self.runtime_dirty_window_ids.contains(&window_id);
            // Turns that only move a window stay managed-only together: a swipe
            // sends more of them than there are frames.
            if managed_only.contains(&window_id)
                && (!already_dirty || self.runtime_managed_only_window_ids.contains(&window_id))
            {
                self.runtime_managed_only_window_ids
                    .insert(window_id.clone());
            } else {
                self.runtime_managed_only_window_ids.remove(&window_id);
            }
            // A window already waiting for a full re-evaluation stays that way.
            if node_only
                && (!already_dirty || self.runtime_node_only_window_ids.contains(&window_id))
            {
                self.runtime_node_only_window_ids.insert(window_id.clone());
            } else {
                self.runtime_node_only_window_ids.remove(&window_id);
            }
            if let Some(marked) = &mut self.runtime_dirty_marked_during_refresh {
                marked.insert(window_id.clone());
            }
            self.runtime_dirty_window_ids.insert(window_id);
        }
    }

    pub fn handle_runtime_pointer_move_async_invocation(
        &mut self,
        invocation: DecorationPointerMoveAsyncInvocation,
        loop_handle: &LoopHandle<'_, Self>,
    ) {
        self.handle_runtime_pointer_invocation(invocation, loop_handle, "async");
    }

    pub fn handle_runtime_pointer_move_invocation(
        &mut self,
        invocation: DecorationPointerMoveAsyncInvocation,
    ) {
        let loop_handle = self.loop_handle.clone();
        self.handle_runtime_pointer_invocation(invocation, &loop_handle, "sync");
    }

    fn handle_runtime_pointer_invocation(
        &mut self,
        invocation: DecorationPointerMoveAsyncInvocation,
        loop_handle: &LoopHandle<'_, Self>,
        dispatch_mode: &'static str,
    ) {
        if invocation.dirty {
            self.runtime_poll_dirty = true;
            self.mark_runtime_dirty_windows(
                invocation.dirty_window_ids,
                invocation.dirty_managed_window_ids,
                &invocation.dirty_window_node_ids,
            );
            self.request_tty_maintenance(match dispatch_mode {
                "sync" => "runtime-pointer-move-dirty",
                _ => "runtime-pointer-move-async-dirty",
            });
            self.schedule_redraw();
        }

        self.drain_runtime_host_messages();

        if !invocation.actions.is_empty() {
            self.request_tty_maintenance(match dispatch_mode {
                "sync" => "runtime-pointer-move-actions",
                _ => "runtime-pointer-move-async-actions",
            });
            self.apply_runtime_window_actions(invocation.actions);
            self.schedule_redraw();
        }

        if invocation.next_poll_in_ms.is_some() {
            self.runtime_scheduler_enabled = true;
            // Pointer motion already coalesces to the latest event. Do not also restart the
            // animation timer for every completed sync or async motion request: repeatedly
            // replacing its generation makes animation progress depend on pointer traffic and
            // leaves a short gap when the final response hands control back to the timer.
            let requested_interval = self.runtime_scheduler_interval_ms(invocation.next_poll_in_ms);
            let existing_is_fast_enough = self.runtime_scheduler_kick_active
                && self
                    .runtime_scheduler_kick_interval_ms
                    .is_some_and(|interval| interval <= requested_interval);
            if !existing_is_fast_enough {
                self.schedule_runtime_scheduler_kick(loop_handle, invocation.next_poll_in_ms);
            }
        }
    }

    pub fn apply_runtime_process_config_update(&mut self, update: RuntimeProcessConfigUpdate) {
        self.runtime_process_config_generation =
            self.runtime_process_config_generation.saturating_add(1);
        let previous_entries = std::mem::replace(
            &mut self.runtime_process_entries,
            update
                .entries
                .into_iter()
                .map(|entry| (entry.id().to_string(), entry))
                .collect(),
        );
        // A service the config changed gets a fresh attempt.
        let entries = &self.runtime_process_entries;
        self.runtime_process_spawn_backoff
            .retain(|id, _| previous_entries.get(id) == entries.get(id));
        self.reconcile_runtime_processes();
    }

    pub fn consume_runtime_process_config(&mut self, update: Option<RuntimeProcessConfigUpdate>) {
        if let Some(update) = update {
            self.apply_runtime_process_config_update(update);
        }
    }

    pub fn apply_runtime_process_actions(&mut self, actions: Vec<RuntimeProcessAction>) {
        for action in actions {
            if !action.launch.is_valid() {
                warn!(?action, "ignoring invalid runtime process action");
                continue;
            }
            match spawn_runtime_process(&action.launch, action.cwd.as_deref(), &action.env) {
                Ok(child) => self.runtime_pending_reap.push(child),
                Err(error) => {
                    warn!(?error, ?action, "failed to spawn runtime process action");
                }
            }
        }
    }

    pub fn refresh_runtime_processes(&mut self) {
        // The scheduler ticks once per frame while anything animates, but children do not
        // need looking after that often: a service that keeps failing would be respawned
        // on the main thread at the refresh rate.
        const REFRESH_INTERVAL: Duration = Duration::from_millis(200);
        if self
            .runtime_process_last_refresh_at
            .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
        {
            return;
        }
        self.runtime_process_last_refresh_at = Some(Instant::now());

        let service_ids = self
            .runtime_managed_services
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for service_id in service_ids {
            let status = {
                let Some(service) = self.runtime_managed_services.get_mut(&service_id) else {
                    continue;
                };
                match service.child.try_wait() {
                    Ok(status) => status,
                    Err(error) => {
                        warn!(?error, service_id, "failed to query runtime service status");
                        None
                    }
                }
            };
            let Some(status) = status else {
                continue;
            };
            let Some(service) = self.runtime_managed_services.remove(&service_id) else {
                continue;
            };
            let restart_policy = match &service.spec {
                RuntimeProcessEntry::Service { restart, .. } => *restart,
                RuntimeProcessEntry::Once { .. } => RuntimeProcessRestartPolicy::Never,
            };
            if should_restart_service(restart_policy, status) {
                self.runtime_process_suppressed_services.remove(&service_id);
                info!(
                    service_id,
                    exit_status = status.code(),
                    "runtime service exited and will be restarted"
                );
            } else {
                self.runtime_process_suppressed_services
                    .insert(service_id.clone(), self.runtime_process_config_generation);
                info!(
                    service_id,
                    exit_status = status.code(),
                    "runtime service exited and will stay stopped"
                );
            }
        }

        // Reap fire-and-forget Once/spawn children as they exit. We don't
        // care about their exit status, just that they don't sit around as
        // zombies — same try_wait() polling as the Service loop above.
        self.runtime_pending_reap
            .retain_mut(|child| match child.try_wait() {
                Ok(Some(_status)) => false,
                Ok(None) => true,
                Err(error) => {
                    warn!(?error, "failed to poll fire-and-forget runtime process");
                    false
                }
            });

        self.reconcile_runtime_processes();
    }

    fn reconcile_runtime_processes(&mut self) {
        let generation = self.runtime_process_config_generation;
        let desired_service_ids = self
            .runtime_process_entries
            .values()
            .filter_map(|entry| match entry {
                RuntimeProcessEntry::Service { id, .. } => Some(id.clone()),
                RuntimeProcessEntry::Once { .. } => None,
            })
            .collect::<BTreeSet<_>>();

        let active_service_ids = self
            .runtime_managed_services
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for service_id in active_service_ids {
            let desired = self.runtime_process_entries.get(&service_id);
            let mut should_remove = false;
            let mut should_restart = false;

            match desired {
                Some(RuntimeProcessEntry::Service { reload, .. }) => {
                    if let Some(active) = self.runtime_managed_services.get(&service_id)
                        && (active.spec != *desired.expect("matched Some above")
                            || (*reload == RuntimeProcessReloadPolicy::AlwaysRestart
                                && active.last_started_generation != generation))
                    {
                        should_restart = true;
                    }
                }
                _ => should_remove = true,
            }

            if should_remove || should_restart {
                if let Some(mut service) = self.runtime_managed_services.remove(&service_id)
                    && let Err(error) = kill_runtime_service(&mut service)
                {
                    warn!(?error, service_id, "failed to stop runtime service");
                }
                self.runtime_process_suppressed_services.remove(&service_id);
            }
        }

        let desired_entries = self
            .runtime_process_entries
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for entry in desired_entries {
            match entry {
                RuntimeProcessEntry::Once {
                    id,
                    launch,
                    cwd,
                    env,
                    run_policy,
                } => {
                    if !launch.is_valid() {
                        warn!(process_id = %id, "ignoring invalid runtime once process");
                        continue;
                    }

                    let should_run = match (run_policy, self.runtime_process_once_runs.get(&id)) {
                        (RuntimeProcessRunPolicy::OncePerSession, Some(_)) => false,
                        (RuntimeProcessRunPolicy::OncePerSession, None) => true,
                        (
                            RuntimeProcessRunPolicy::OncePerConfigVersion,
                            Some(last_run_generation),
                        ) => *last_run_generation != generation,
                        (RuntimeProcessRunPolicy::OncePerConfigVersion, None) => true,
                    };

                    if !should_run {
                        continue;
                    }

                    match spawn_runtime_process(&launch, cwd.as_deref(), &env) {
                        Ok(child) => {
                            self.runtime_process_once_runs
                                .insert(id.clone(), generation);
                            self.runtime_pending_reap.push(child);
                            info!(process_id = %id, run_policy = ?run_policy, "started runtime once process");
                        }
                        Err(error) => {
                            warn!(?error, process_id = %id, "failed to start runtime once process");
                        }
                    }
                }
                RuntimeProcessEntry::Service { ref id, .. } => {
                    let service_id = id.clone();
                    let RuntimeProcessEntry::Service {
                        launch, cwd, env, ..
                    } = &entry
                    else {
                        unreachable!("matched service entry above");
                    };
                    if !launch.is_valid() {
                        warn!(process_id = %service_id, "ignoring invalid runtime service");
                        continue;
                    }
                    if self
                        .runtime_process_suppressed_services
                        .get(&service_id)
                        .is_some_and(|last_generation| *last_generation == generation)
                    {
                        continue;
                    }
                    if self
                        .runtime_managed_services
                        .contains_key(service_id.as_str())
                    {
                        continue;
                    }
                    let now = Instant::now();
                    if self
                        .runtime_process_spawn_backoff
                        .get(&service_id)
                        .is_some_and(|backoff| !backoff.is_due(now))
                    {
                        continue;
                    }

                    match spawn_runtime_process(launch, cwd.as_deref(), env) {
                        Ok(child) => {
                            self.runtime_process_spawn_backoff.remove(&service_id);
                            self.runtime_process_suppressed_services.remove(&service_id);
                            self.runtime_managed_services.insert(
                                service_id.clone(),
                                ManagedRuntimeService {
                                    spec: entry,
                                    child,
                                    last_started_generation: generation,
                                },
                            );
                            info!(process_id = %service_id, "started runtime managed service");
                        }
                        Err(error) => {
                            let backoff = self
                                .runtime_process_spawn_backoff
                                .get(&service_id)
                                .map_or_else(
                                    || {
                                        crate::runtime_process::ServiceSpawnBackoff::first_failure(
                                            now,
                                        )
                                    },
                                    |backoff| backoff.next_failure(now),
                                );
                            self.runtime_process_spawn_backoff
                                .insert(service_id.clone(), backoff);
                            warn!(
                                ?error,
                                process_id = %service_id,
                                retry_in_secs = backoff.delay().as_secs(),
                                "failed to start runtime managed service"
                            );
                        }
                    }
                }
            }
        }

        self.runtime_process_supervision_enabled = !desired_service_ids.is_empty();
    }

    pub fn output_layout_bounds(&self) -> Option<Rectangle<i32, Logical>> {
        let mut outputs = self
            .space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output));
        let first = outputs.next()?;
        Some(outputs.fold(first, |bounds, geometry| {
            let left = bounds.loc.x.min(geometry.loc.x);
            let top = bounds.loc.y.min(geometry.loc.y);
            let right = (bounds.loc.x + bounds.size.w).max(geometry.loc.x + geometry.size.w);
            let bottom = (bounds.loc.y + bounds.size.h).max(geometry.loc.y + geometry.size.h);
            Rectangle::new((left, top).into(), (right - left, bottom - top).into())
        }))
    }

    /// True when the topmost window on `output` is in the committed xdg
    /// Fullscreen state. The renderer uses the same predicate, so hit-testing
    /// follows the drawn stacking: a fullscreen window sits above the Top
    /// layer (only Overlay stays in front of it). The committed (client-acked)
    /// state means this flips on only once the client has actually committed
    /// its fullscreen buffer, matching what is on screen.
    pub(crate) fn output_has_topmost_fullscreen_window(&self, output: &Output) -> bool {
        self.fullscreen_window_above_top(output).is_some()
    }

    /// The fullscreen window that stacks above the Top layers of `output`,
    /// for rendering and hit testing alike
    /// (`backend::tty::fullscreen_window_above_top`).
    pub fn fullscreen_window_above_top(&self, output: &Output) -> Option<Window> {
        let output_geo = self.space.output_geometry(output)?;
        crate::backend::tty::fullscreen_window_above_top(
            &self.space,
            &self.window_decorations,
            self.windows_for_output_top_to_bottom(output),
            output.name().as_str(),
            output_geo,
        )
        .cloned()
    }

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let output = self.space.outputs().find(|output| {
            self.space
                .output_geometry(output)
                .is_some_and(|geometry| geometry.contains(pos.to_i32_floor()))
        })?;
        let output_geo = self.space.output_geometry(output).unwrap();
        let layers = layer_map_for_output(output);

        // When a fullscreen window owns the output, the Top layer drops behind
        // it (Hyprland-style stacking): only Overlay is hit-tested before the
        // windows, and Top falls to the lower set. A window that covers the
        // whole output then takes every hit; one that does not (it animates,
        // or the config keeps it in its tile) leaves Top the part it does not
        // cover. The renderers draw the layers in the same order.
        let fullscreen_active = self.output_has_topmost_fullscreen_window(output);
        let (upper_layers, lower_layers): (&[WlrLayer], &[WlrLayer]) = if fullscreen_active {
            (
                &[WlrLayer::Overlay],
                &[WlrLayer::Top, WlrLayer::Bottom, WlrLayer::Background],
            )
        } else {
            (
                &[WlrLayer::Overlay, WlrLayer::Top],
                &[WlrLayer::Bottom, WlrLayer::Background],
            )
        };

        if let Some(focus) = self
            .layer_surface_under_with_policy(&layers, &output_geo, pos, upper_layers, true)
            .or_else(|| {
                self.layer_surface_under_with_policy(&layers, &output_geo, pos, upper_layers, false)
            })
        {
            return Some(focus);
        }

        // An interactive SSD `<Popup>` covers the windows and their client
        // popups below it; the decoration takes the pointer there.
        if self.ssd_popup_window_under(pos).is_some() {
            return None;
        }

        if let Some(focus) = self.window_popup_surface_under(pos) {
            return Some(focus);
        }

        let logical_pos = LogicalPoint::new(pos.x.floor() as i32, pos.y.floor() as i32);
        if let Some(focus) = self.window_non_popup_child_surface_under(pos) {
            return Some(focus);
        }

        if let Some((window, decoration)) = self.window_under_transformed(logical_pos) {
            // The resize band outside the frame belongs to the decoration; it
            // must not give the pointer to the client or a window below.
            if !transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform)
                .contains(logical_pos)
            {
                return None;
            }
            let transformed_client = transformed_rect(
                decoration.client_rect,
                decoration.layout.root.rect,
                decoration.visual_transform,
            );
            if decoration
                .content_clip
                .is_some_and(|clip| clip.clips_surface)
                && !transformed_client.contains(logical_pos)
            {
                return None;
            }

            let location = self.space.element_location(window)?;
            let local_pos = inverse_transform_point(
                pos,
                decoration.layout.root.rect,
                decoration.visual_transform,
            );

            return window
                .surface_under(local_pos - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, loc)| {
                    let desired_local = (local_pos - location.to_f64()) - loc.to_f64();
                    let surface_origin = pos - desired_local;
                    (surface, surface_origin)
                });
        }

        if let Some((window, _)) = self.raw_window_under(logical_pos) {
            let location = self.space.element_location(window)?;

            return window
                .surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, loc)| (surface, loc.to_f64() + location.to_f64()));
        }

        self.layer_surface_under_with_policy(&layers, &output_geo, pos, lower_layers, false)
    }

    fn surface_has_popup_ancestor_for_hit_test(&self, surface: &WlSurface) -> bool {
        let mut current = Some(surface.clone());
        while let Some(candidate) = current {
            if self.popups.find_popup(&candidate).is_some() {
                return true;
            }
            current = smithay::wayland::compositor::get_parent(&candidate);
        }
        false
    }

    fn is_window_root_surface(window: &Window, surface: &WlSurface) -> bool {
        window
            .toplevel()
            .is_some_and(|toplevel| toplevel.wl_surface() == surface)
    }

    fn window_non_popup_child_surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        for window in self.hit_test_windows_top_to_bottom() {
            let Some(location) = self.space.element_location(window) else {
                continue;
            };

            if let Some(decoration) = self.window_decorations.get(window) {
                if !self.decoration_allows_input_at(decoration, pos) {
                    continue;
                }
                let local_pos = inverse_transform_point(
                    pos,
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                );
                let window_local_pos = local_pos - location.to_f64();
                if let Some((surface, loc)) =
                    window.surface_under(window_local_pos, WindowSurfaceType::ALL)
                {
                    let transformed_root = transformed_root_rect(
                        decoration.layout.root.rect,
                        decoration.visual_transform,
                    );
                    if Self::is_window_root_surface(window, &surface) {
                        // Root-surface hits inside the SSD root are handled by the
                        // decoration path below. A client-owned CSD resize/input region may
                        // extend outside that root, though; keep that hit attached to the
                        // frontmost window instead of letting a lower window claim it.
                        if transformed_root.contains(LogicalPoint::new(
                            pos.x.floor() as i32,
                            pos.y.floor() as i32,
                        )) {
                            return None;
                        }
                        let desired_local = window_local_pos - loc.to_f64();
                        let surface_origin = pos - desired_local;
                        return Some((surface, surface_origin));
                    }
                    if self.surface_has_popup_ancestor_for_hit_test(&surface) {
                        return None;
                    }
                    let desired_local = window_local_pos - loc.to_f64();
                    let surface_origin = pos - desired_local;
                    return Some((surface, surface_origin));
                }

                let transformed_root =
                    transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform);
                if transformed_root.contains(LogicalPoint::new(
                    pos.x.floor() as i32,
                    pos.y.floor() as i32,
                )) && self.client_input_region_accepts(window, Some(decoration), pos)
                {
                    return None;
                }

                continue;
            }

            let window_local_pos = pos - location.to_f64();
            if let Some((surface, loc)) =
                window.surface_under(window_local_pos, WindowSurfaceType::ALL)
            {
                if Self::is_window_root_surface(window, &surface)
                    || self.surface_has_popup_ancestor_for_hit_test(&surface)
                {
                    return None;
                }
                return Some((surface, loc.to_f64() + location.to_f64()));
            }

            let Some(rect) = self.window_bbox_rect(window) else {
                continue;
            };
            if rect.contains(LogicalPoint::new(
                pos.x.floor() as i32,
                pos.y.floor() as i32,
            )) && self.client_input_region_accepts(window, None, pos)
            {
                return None;
            }
        }

        None
    }

    fn window_popup_surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        for window in self.hit_test_windows_top_to_bottom() {
            let Some(location) = self.space.element_location(window) else {
                continue;
            };

            if let Some(decoration) = self.window_decorations.get(window) {
                if !self.decoration_allows_input_at(decoration, pos) {
                    continue;
                }
                let local_pos = inverse_transform_point(
                    pos,
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                );
                let window_local_pos = local_pos - location.to_f64();

                if let Some((surface, loc)) =
                    window.surface_under(window_local_pos, WindowSurfaceType::POPUP)
                {
                    let desired_local = window_local_pos - loc.to_f64();
                    let surface_origin = pos - desired_local;
                    return Some((surface, surface_origin));
                }

                let transformed_root =
                    transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform);
                if transformed_root.contains(LogicalPoint::new(
                    pos.x.floor() as i32,
                    pos.y.floor() as i32,
                )) && self.client_input_region_accepts(window, Some(decoration), pos)
                {
                    return None;
                }

                continue;
            }

            if let Some((surface, loc)) =
                window.surface_under(pos - location.to_f64(), WindowSurfaceType::POPUP)
            {
                return Some((surface, loc.to_f64() + location.to_f64()));
            }

            let Some(rect) = self.window_bbox_rect(window) else {
                continue;
            };
            if rect.contains(LogicalPoint::new(
                pos.x.floor() as i32,
                pos.y.floor() as i32,
            )) && self.client_input_region_accepts(window, None, pos)
            {
                return None;
            }
        }

        None
    }

    fn layer_surface_under_with_policy(
        &self,
        layers: &smithay::desktop::LayerMap,
        output_geo: &Rectangle<i32, Logical>,
        pos: Point<f64, Logical>,
        target_layers: &[WlrLayer],
        skip_noninteractive_fullscreen: bool,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        target_layers
            .iter()
            .copied()
            .flat_map(|target_layer| layers.layers_on(target_layer).rev())
            .find_map(|layer| {
                let layer_geo = layers.layer_geometry(layer).unwrap();
                let keyboard_interactivity = layer.cached_state().keyboard_interactivity;
                let is_full_output_cover =
                    layer_geo.loc == (0, 0).into() && layer_geo.size == output_geo.size;

                if skip_noninteractive_fullscreen
                    && matches!(
                        keyboard_interactivity,
                        smithay::wayland::shell::wlr_layer::KeyboardInteractivity::None
                    )
                    && is_full_output_cover
                {
                    debug!(
                        pos = ?pos,
                        output = %output_geo.loc.x,
                        layer_surface_id = layer.wl_surface().id().protocol_id(),
                        layer = ?layer.layer(),
                        layer_geo = ?layer_geo,
                        keyboard_interactivity = ?keyboard_interactivity,
                        "skipping fullscreen non-interactive layer during preferred hit-test"
                    );
                    return None;
                }

                let result = layer
                    .surface_under(
                        pos - output_geo.loc.to_f64() - layer_geo.loc.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .map(|(surface, loc)| {
                        (surface, (loc + layer_geo.loc + output_geo.loc).to_f64())
                    });
                debug!(
                    pos = ?pos,
                    output = %output_geo.loc.x,
                    layer_surface_id = layer.wl_surface().id().protocol_id(),
                    layer = ?layer.layer(),
                    layer_geo = ?layer_geo,
                    layer_surface_geo = ?layer.geometry(),
                    layer_origin = ?layer_geo.loc,
                    keyboard_interactivity = ?keyboard_interactivity,
                    hit_surface_id = result.as_ref().map(|(surface, _)| surface.id().protocol_id()),
                    hit = result.is_some(),
                    "layer-shell hit-test"
                );
                result
            })
    }

    pub fn window_under_transformed(
        &self,
        logical_pos: LogicalPoint,
    ) -> Option<(&Window, &WindowDecorationState)> {
        let pos = Point::<f64, Logical>::from((f64::from(logical_pos.x), f64::from(logical_pos.y)));
        let windows = self.hit_test_windows_top_to_bottom();
        windows.into_iter().find_map(|window| {
            let decoration = self.window_decorations.get(window)?;
            if !self.decoration_allows_input_at(decoration, pos) {
                return None;
            }
            let transformed_root =
                transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform);
            let inside = transformed_root.contains(logical_pos)
                && self.client_input_region_accepts(window, Some(decoration), pos);
            if !inside && !decoration.resize_band_contains(pos) {
                return None;
            }
            Some((window, decoration))
        })
    }

    /// Let explicit client input-region holes fall through to lower windows.
    /// SSD chrome and clients without an explicit region retain their rectangle
    /// hit tests. Use the surface tree so interactive children remain reachable.
    pub(crate) fn client_input_region_accepts(
        &self,
        window: &Window,
        decoration: Option<&WindowDecorationState>,
        pos: Point<f64, Logical>,
    ) -> bool {
        let root_surface = window
            .toplevel()
            .map(|surface| surface.wl_surface().clone())
            .or_else(|| {
                window
                    .x11_surface()
                    .and_then(|surface| surface.wl_surface())
            });
        let Some(root_surface) = root_surface else {
            return true;
        };
        let has_input_region = with_states(&root_surface, |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .input_region
                .is_some()
        });
        if !has_input_region {
            return true;
        }
        let Some(location) = self.space.element_location(window) else {
            return true;
        };
        let local_pos = match decoration {
            Some(decoration) => {
                let logical_pos = LogicalPoint::new(pos.x.floor() as i32, pos.y.floor() as i32);
                let transformed_client = transformed_rect(
                    decoration.client_rect,
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                );
                if !transformed_client.contains(logical_pos) {
                    return true;
                }
                let local_pos = inverse_transform_point(
                    pos,
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                );
                // SSD content placed in the client area (an absolutely
                // positioned button, seen through a transparent hole) keeps
                // the pointer there.
                if decoration
                    .layout
                    .takes_input_over_client_at(local_pos.x, local_pos.y)
                {
                    return true;
                }
                local_pos
            }
            None => pos,
        };
        window
            .surface_under(local_pos - location.to_f64(), WindowSurfaceType::ALL)
            .is_some()
    }

    pub fn raw_window_under(&self, logical_pos: LogicalPoint) -> Option<(&Window, LogicalRect)> {
        let pos = Point::<f64, Logical>::from((f64::from(logical_pos.x), f64::from(logical_pos.y)));
        let windows = self.hit_test_windows_top_to_bottom();
        windows.into_iter().find_map(|window| {
            if let Some(decoration) = self.window_decorations.get(window)
                && !self.decoration_allows_input_at(decoration, pos)
            {
                return None;
            }
            if let Some(decoration) = self.window_decorations.get(window)
                && decoration.managed_window.force_rect_size
                && decoration
                    .content_clip
                    .is_some_and(|clip| clip.clips_surface)
            {
                let transformed_root =
                    transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform);
                if !transformed_root.contains(logical_pos) {
                    return None;
                }
            }
            let rect = self.window_bbox_rect(window)?;
            if !rect.contains(logical_pos) || !self.client_input_region_accepts(window, None, pos) {
                return None;
            }
            Some((window, rect))
        })
    }

    pub(crate) fn window_bbox_rect(&self, window: &Window) -> Option<LogicalRect> {
        let location = self.space.element_location(window)?;
        let bbox = window.bbox();
        Some(LogicalRect::new(
            location.x + bbox.loc.x,
            location.y + bbox.loc.y,
            bbox.size.w,
            bbox.size.h,
        ))
    }

    pub fn windows_top_to_bottom(&self) -> Vec<&Window> {
        self.sorted_windows_top_to_bottom(self.space.elements())
    }

    /// The windows the pointer can land on, top first: all but the one a
    /// toplevel drag carries, which must not become its own drop target.
    pub fn hit_test_windows_top_to_bottom(&self) -> Vec<&Window> {
        let mut windows = self.windows_top_to_bottom();
        if let Some(dragged) = self.dragged_toplevel_surface() {
            windows.retain(|window| !Self::is_window_root_surface(window, &dragged));
        }
        windows
    }

    pub fn windows_for_output_top_to_bottom<'a>(&'a self, output: &'a Output) -> Vec<&'a Window> {
        self.sorted_windows_top_to_bottom(
            self.space
                .elements()
                .filter(|window| self.window_intersects_output(window, output)),
        )
    }

    /// Install the custom compositions the config published (all outputs at once).
    pub fn apply_output_compositions(
        &mut self,
        compositions: HashMap<String, crate::backend::composition::OutputComposition>,
    ) {
        let mut next = HashMap::new();
        for (output, plan) in compositions {
            if let Err(error) = plan.validate() {
                warn!(output = %output, %error, "ignoring invalid output composition");
                continue;
            }
            let plan = match self.output_compositions.get(&output) {
                Some(current) if **current == plan => current.clone(),
                _ => std::sync::Arc::new(plan),
            };
            next.insert(output, plan);
        }
        let mut changed: Vec<String> = self
            .output_compositions
            .keys()
            .filter(|output| !next.contains_key(*output))
            .cloned()
            .collect();
        changed.extend(next.iter().filter_map(|(output, plan)| {
            let same = self
                .output_compositions
                .get(output)
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, plan));
            (!same).then(|| output.clone())
        }));
        if changed.is_empty() {
            return;
        }
        debug!(outputs = ?changed, "output compositions changed");
        self.output_compositions = next;
        for output in changed {
            self.schedule_output_redraw(&output);
        }
    }

    /// Every mapped window, top to bottom, with the area it draws (as
    /// `window_intersects_output` measures it), for compositions that pick
    /// windows by id.
    pub fn windows_top_to_bottom_all(&self) -> Vec<(Window, Option<LogicalRect>)> {
        self.sorted_windows_top_to_bottom(self.space.elements())
            .into_iter()
            .map(|window| {
                let bounds = match self
                    .window_decorations
                    .get(window)
                    .filter(|decoration| decoration.managed_window.managed)
                {
                    Some(decoration) => Some(self.window_visual_bounds(window, decoration)),
                    None => self.window_bbox_rect(window),
                };
                (window.clone(), bounds)
            })
            .collect()
    }

    /// The composition plan `output_name` renders with.
    pub fn output_composition_plan(
        &self,
        output_name: &str,
    ) -> std::sync::Arc<crate::backend::composition::OutputComposition> {
        self.output_compositions
            .get(output_name)
            .cloned()
            .unwrap_or_else(crate::backend::composition::OutputComposition::default_plan)
    }

    /// Whether some output's composition drew `window` by id last frame.
    pub fn window_drawn_by_composition(&self, window: &Window) -> bool {
        !self.composition_windows.is_empty()
            && self
                .window_decorations
                .get(window)
                .is_some_and(|decoration| {
                    self.composition_windows
                        .values()
                        .any(|ids| ids.contains(&decoration.snapshot.id))
                })
    }

    fn sorted_windows_top_to_bottom<'a, I>(&self, windows: I) -> Vec<&'a Window>
    where
        I: IntoIterator<Item = &'a Window>,
    {
        let mut indexed = windows.into_iter().enumerate().collect::<Vec<_>>();
        indexed.sort_by(|(left_index, left), (right_index, right)| {
            let left_z = self.managed_window_z_index(left);
            let right_z = self.managed_window_z_index(right);
            right_z
                .cmp(&left_z)
                .then_with(|| right_index.cmp(left_index))
        });
        indexed.into_iter().map(|(_, window)| window).collect()
    }

    fn window_intersects_output(&self, window: &Window, output: &Output) -> bool {
        let Some(output_geo) = self.space.output_geometry(output) else {
            return false;
        };
        let output_name = output.name();

        if let Some(decoration) = self
            .window_decorations
            .get(window)
            .filter(|decoration| decoration.managed_window.managed)
        {
            if !decoration.managed_window_allows_render_on_output(output_name.as_str()) {
                return false;
            }
            let rect = self.window_visual_bounds(window, decoration);
            return logical_rect_intersects_output(rect, output_geo);
        }

        let Some(rect) = self.window_bbox_rect(window) else {
            return false;
        };
        let rect = Rectangle::<i32, Logical>::new(
            Point::from((rect.x, rect.y)),
            (rect.width, rect.height).into(),
        );
        rect.intersection(output_geo).is_some()
    }

    pub fn managed_window_z_index(&self, window: &Window) -> i32 {
        self.window_decorations
            .get(window)
            .filter(|decoration| decoration.managed_window.managed)
            .and_then(|decoration| decoration.managed_window.z_index)
            .unwrap_or(0)
    }

    pub fn layer_surface_under(&self, pos: Point<f64, Logical>) -> Option<LayerSurface> {
        let output = self.space.outputs().find(|output| {
            self.space
                .output_geometry(output)
                .is_some_and(|geometry| geometry.contains(pos.to_i32_floor()))
        })?;
        let output_geo = self.space.output_geometry(output)?;
        let layers = layer_map_for_output(output);
        let output_local = pos - output_geo.loc.to_f64();

        [
            WlrLayer::Overlay,
            WlrLayer::Top,
            WlrLayer::Bottom,
            WlrLayer::Background,
        ]
        .into_iter()
        .find_map(|target_layer| {
            let layer = layers.layer_under(target_layer, output_local)?;
            let layer_geo = layers.layer_geometry(layer)?;
            let local = output_local - layer_geo.loc.to_f64();
            layer
                .surface_under(local, WindowSurfaceType::ALL)
                .map(|_| layer.clone())
        })
    }

    pub fn layer_surface_for_hit_surface(&self, surface: &WlSurface) -> Option<LayerSurface> {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }

        let popup_root = self
            .popups
            .find_popup(surface)
            .or_else(|| self.popups.find_popup(&root))
            .and_then(|popup| smithay::desktop::find_popup_root_surface(&popup).ok());
        let target_root = popup_root.as_ref().unwrap_or(&root);

        self.space.outputs().find_map(|output| {
            let layers = layer_map_for_output(output);
            layers
                .layer_for_surface(target_root, WindowSurfaceType::TOPLEVEL)
                .cloned()
        })
    }

    pub fn shutdown(&mut self) {
        info!("shutdown requested");
        self.is_running = false;
        self.loop_signal.stop();
    }

    pub fn request_tty_maintenance(&mut self, reason: &'static str) {
        // The TTY backend no longer infers maintenance directly from event-loop wakeups.
        // Instead, subsystems request it explicitly when they know that a later
        // `space.refresh()/popups.cleanup()/flush_clients()` pass is semantically needed.
        self.tty_maintenance_pending = true;
        self.tty_maintenance_reasons.insert(reason);
    }

    pub fn take_tty_maintenance_pending(&mut self) -> bool {
        std::mem::take(&mut self.tty_maintenance_pending)
    }

    pub fn take_tty_maintenance_reasons(&mut self) -> Vec<String> {
        std::mem::take(&mut self.tty_maintenance_reasons)
            .into_iter()
            .map(ToOwned::to_owned)
            .collect()
    }

    pub fn record_event_source_wake(&mut self, source: &'static str) {
        *self.event_source_wake_counts.entry(source).or_default() += 1;
    }

    pub fn take_event_source_wake_counts(&mut self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.event_source_wake_counts)
            .into_iter()
            .map(|(source, count)| (source.to_string(), count))
            .collect()
    }

    pub fn record_wayland_display_dispatched_requests(&mut self, count: usize) {
        self.wayland_display_dispatched_request_count = self
            .wayland_display_dispatched_request_count
            .saturating_add(count as u64);
    }

    pub fn take_wayland_display_dispatched_request_count(&mut self) -> u64 {
        std::mem::take(&mut self.wayland_display_dispatched_request_count)
    }

    #[track_caller]
    /// Redraw every current output fully once, e.g. after a session resume or a config reload.
    /// Per output, since a render pass may skip outputs and the shared damage list is cleared
    /// after each pass.
    pub fn request_full_damage(&mut self) {
        let names = self
            .space
            .outputs()
            .map(|output| output.name())
            .collect::<Vec<_>>();
        self.full_damage_pending_outputs.extend(names);
        self.schedule_redraw();
    }

    /// Whether `output_name` must be redrawn fully this frame; consumes a one-shot request.
    pub fn take_full_damage(&mut self, output_name: &str) -> bool {
        self.full_damage_pending_outputs.remove(output_name) || self.force_full_damage
    }

    pub fn schedule_redraw(&mut self) {
        let caller = std::panic::Location::caller();
        if std::env::var_os("SHOJI_REDRAW_STATS")
            .is_some_and(|value| value != "0" && !value.is_empty())
        {
            let key = format!("{}:{}", caller.file(), caller.line());
            *self.redraw_reason_counts.entry(key).or_default() += 1;

            if self.last_redraw_stats_log_at.elapsed() >= Duration::from_secs(1) {
                let mut counts = std::mem::take(&mut self.redraw_reason_counts)
                    .into_iter()
                    .collect::<Vec<_>>();
                counts.sort_by(|(_, left), (_, right)| right.cmp(left));
                counts.truncate(12);

                info!(
                    top_callers = ?counts,
                    tty_maintenance_pending = self.tty_maintenance_pending,
                    pending_decoration_damage_count = self.pending_decoration_damage.len(),
                    window_source_damage_count = self.window_source_damage.len(),
                    lower_layer_source_damage_count = self.lower_layer_source_damage.len(),
                    upper_layer_source_damage_count = self.upper_layer_source_damage.len(),
                    runtime_poll_dirty = self.runtime_poll_dirty,
                    runtime_dirty_window_ids_count = self.runtime_dirty_window_ids.len(),
                    transform_snapshot_window_ids_count = self.transform_snapshot_window_ids.len(),
                    closing_window_snapshots_count = self.closing_window_snapshots.len(),
                    "redraw stats"
                );
                self.last_redraw_stats_log_at = Instant::now();
            }
        }

        if !self.needs_redraw
            && std::env::var_os("SHOJI_REDRAW_REASON_DEBUG")
                .is_some_and(|value| value != "0" && !value.is_empty())
        {
            info!(
                caller_file = caller.file(),
                caller_line = caller.line(),
                caller_column = caller.column(),
                tty_maintenance_pending = self.tty_maintenance_pending,
                pending_decoration_damage_count = self.pending_decoration_damage.len(),
                window_source_damage_count = self.window_source_damage.len(),
                lower_layer_source_damage_count = self.lower_layer_source_damage.len(),
                upper_layer_source_damage_count = self.upper_layer_source_damage.len(),
                runtime_poll_dirty = self.runtime_poll_dirty,
                runtime_dirty_window_ids_count = self.runtime_dirty_window_ids.len(),
                transform_snapshot_window_ids_count = self.transform_snapshot_window_ids.len(),
                closing_window_snapshots_count = self.closing_window_snapshots.len(),
                "schedule_redraw requested"
            );
        }
        self.needs_redraw = true;
        self.redraw_all_outputs = true;
        // Intentionally no `loop_signal.wakeup()` — this mirrors niri's `queue_redraw`
        // (a pure state transition). All callers run inside event-loop dispatch
        // callbacks (Wayland commits, input, DRM VBlank/timer, XWayland), so dispatch
        // is already about to return and run the post-dispatch maintenance + render.
        // Self-waking while `ssd::integration::refresh_window_decorations_for_output`
        // calls `schedule_redraw()` mid-render spins the loop at ~10k iter/sec and —
        // together with an unconditional `flush_clients()` — caused the Firefox CPU
        // regression.
    }

    pub fn note_xdg_popup_created(&mut self, surface_id: u32) {
        self.popup_latency_debug = Some(PopupLatencyDebugState {
            surface_id,
            created_at: Duration::from(self.clock.now()),
            committed_at: None,
        });
        if crate::env_flag!("SHOJI_RIGHT_CLICK_TRACE") {
            let now = Duration::from(self.clock.now());
            info!(
                surface_id,
                since_right_press_ms = self
                    .right_click_debug
                    .pressed_at
                    .and_then(|pressed| now.checked_sub(pressed))
                    .map(|delta| delta.as_secs_f64() * 1000.0),
                since_right_release_ms = self
                    .right_click_debug
                    .released_at
                    .and_then(|released| now.checked_sub(released))
                    .map(|delta| delta.as_secs_f64() * 1000.0),
                right_click_location = ?self.right_click_debug.location,
                "right click trace: xdg popup created"
            );
        }
        if crate::env_flag!("SHOJI_XDG_POPUP_LATENCY_DEBUG") {
            tracing::info!(surface_id, "xdg popup latency: created");
        }
    }

    pub fn note_right_click_button(
        &mut self,
        pressed: bool,
        location: Point<f64, Logical>,
        source: &'static str,
    ) {
        let now = Duration::from(self.clock.now());
        if pressed {
            self.right_click_debug.pressed_at = Some(now);
        } else {
            self.right_click_debug.released_at = Some(now);
        }
        self.right_click_debug.location = Some(location);

        if crate::env_flag!("SHOJI_RIGHT_CLICK_TRACE") {
            info!(
                source,
                pressed,
                location = ?location,
                "right click trace: button observed"
            );
        }
    }

    pub fn note_xdg_popup_committed(&mut self, surface_id: u32) {
        if let Some(popup_debug) = self.popup_latency_debug.as_mut()
            && popup_debug.surface_id == surface_id
        {
            popup_debug.committed_at = Some(Duration::from(self.clock.now()));
            if crate::env_flag!("SHOJI_XDG_POPUP_LATENCY_DEBUG") {
                tracing::info!(
                    surface_id,
                    created_to_commit_ms = popup_debug
                        .committed_at
                        .and_then(|commit| commit.checked_sub(popup_debug.created_at))
                        .map(|delta| delta.as_secs_f64() * 1000.0),
                    "xdg popup latency: committed"
                );
            }
        }
    }

    fn popup_kind_name(popup: &PopupKind) -> &'static str {
        match popup {
            PopupKind::Xdg(_) => "xdg",
            PopupKind::InputMethod(_) => "input-method",
        }
    }

    fn popup_surface_id(popup: &PopupKind) -> u32 {
        match popup {
            PopupKind::Xdg(surface) => surface.wl_surface().id().protocol_id(),
            PopupKind::InputMethod(surface) => surface.wl_surface().id().protocol_id(),
        }
    }

    fn popup_root_surface_id(popup: &PopupKind) -> Option<u32> {
        find_popup_root_surface(popup)
            .ok()
            .map(|surface| surface.id().protocol_id())
    }

    pub fn note_popup_tracked(&mut self, popup: &PopupKind, source: &'static str) {
        let surface_id = Self::popup_surface_id(popup);
        let root_surface_id = Self::popup_root_surface_id(popup);
        let kind = Self::popup_kind_name(popup);
        self.popup_lifecycle_debug_entries.insert(
            surface_id,
            PopupLifecycleDebugEntry {
                surface: match popup {
                    PopupKind::Xdg(surface) => surface.wl_surface().clone(),
                    PopupKind::InputMethod(surface) => surface.wl_surface().clone(),
                },
                root_surface_id,
                kind,
                tracked_at: Duration::from(self.clock.now()),
            },
        );
        if popup_lifecycle_debug_enabled() {
            info!(
                source,
                surface_id,
                root_surface_id,
                kind,
                tracked_count = self.popup_lifecycle_debug_entries.len(),
                "popup lifecycle: tracked popup"
            );
        }
    }

    pub fn find_popup_with_debug(
        &mut self,
        surface: &WlSurface,
        source: &'static str,
    ) -> Option<PopupKind> {
        let surface_id = surface.id().protocol_id();
        let found = self.popups.find_popup(surface);
        if popup_lifecycle_debug_enabled() {
            let known = self.popup_lifecycle_debug_entries.get(&surface_id);
            info!(
                source,
                surface_id,
                found = found.is_some(),
                found_kind = found.as_ref().map(Self::popup_kind_name),
                found_root_surface_id = found.as_ref().and_then(Self::popup_root_surface_id),
                known = known.is_some(),
                known_kind = known.map(|entry| entry.kind),
                known_root_surface_id = known.and_then(|entry| entry.root_surface_id),
                tracked_count = self.popup_lifecycle_debug_entries.len(),
                "popup lifecycle: find_popup"
            );
        }
        found
    }

    pub fn note_popup_dismiss_requested(
        &mut self,
        surface: &WlSurface,
        parent_surface_id: Option<u32>,
        source: &'static str,
    ) {
        if !popup_lifecycle_debug_enabled() {
            return;
        }
        let surface_id = surface.id().protocol_id();
        let known = self.popup_lifecycle_debug_entries.get(&surface_id);
        info!(
            source,
            surface_id,
            parent_surface_id,
            known = known.is_some(),
            known_kind = known.map(|entry| entry.kind),
            known_root_surface_id = known.and_then(|entry| entry.root_surface_id),
            tracked_count = self.popup_lifecycle_debug_entries.len(),
            "popup lifecycle: dismiss requested"
        );
    }

    pub fn cleanup_popups_with_debug(&mut self, source: &'static str) {
        if popup_lifecycle_debug_enabled() {
            info!(
                source,
                tracked_count = self.popup_lifecycle_debug_entries.len(),
                "popup lifecycle: cleanup start"
            );
        }
        self.popups.cleanup();

        let mut removed_entries = Vec::new();
        for (surface_id, entry) in &self.popup_lifecycle_debug_entries {
            if self.popups.find_popup(&entry.surface).is_none() {
                removed_entries.push((
                    *surface_id,
                    entry.root_surface_id,
                    entry.kind,
                    Duration::from(self.clock.now())
                        .checked_sub(entry.tracked_at)
                        .map(|delta| delta.as_secs_f64() * 1000.0),
                ));
            }
        }

        for (surface_id, _, _, _) in &removed_entries {
            self.popup_lifecycle_debug_entries.remove(surface_id);
        }

        if popup_lifecycle_debug_enabled() {
            info!(
                source,
                removed = ?removed_entries,
                remaining_tracked_count = self.popup_lifecycle_debug_entries.len(),
                "popup lifecycle: cleanup finish"
            );
        }
    }

    pub fn logical_damage_rect_for_window(&self, window: &Window) -> Option<LogicalRect> {
        if !self.window_allows_render(window) {
            return None;
        }

        if let Some(decoration) = self.window_decorations.get(window) {
            return Some(self.window_visual_bounds(window, decoration));
        }

        self.window_bbox_rect(window)
    }

    fn window_visual_bounds(
        &self,
        window: &Window,
        decoration: &WindowDecorationState,
    ) -> LogicalRect {
        let root = transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform);
        if decoration
            .content_clip
            .is_some_and(|clip| clip.clips_surface)
        {
            return root;
        }

        let Some(surface) = self.window_bbox_rect(window).map(|rect| {
            transformed_rect(
                rect,
                decoration.layout.root.rect,
                decoration.visual_transform,
            )
        }) else {
            return root;
        };
        let left = root.x.min(surface.x);
        let top = root.y.min(surface.y);
        let right = (root.x + root.width).max(surface.x + surface.width);
        let bottom = (root.y + root.height).max(surface.y + surface.height);
        LogicalRect::new(left, top, right - left, bottom - top)
    }

    pub fn window_allows_render(&self, window: &Window) -> bool {
        self.window_decorations
            .get(window)
            .is_none_or(|decoration| decoration.managed_window_allows_render())
    }

    pub(crate) fn output_name_at_point(&self, pos: Point<f64, Logical>) -> Option<String> {
        self.space.outputs().find_map(|output| {
            self.space
                .output_geometry(output)
                .is_some_and(|geometry| geometry.contains(pos.to_i32_floor()))
                .then(|| output.name())
        })
    }

    pub(crate) fn decoration_allows_input_at(
        &self,
        decoration: &WindowDecorationState,
        pos: Point<f64, Logical>,
    ) -> bool {
        let Some(output_name) = self.output_name_at_point(pos) else {
            return decoration.managed_window_allows_input();
        };
        decoration.managed_window_allows_input_on_output(output_name.as_str())
    }

    pub fn logical_source_damage_rects_for_surface(
        &self,
        window: &Window,
        surface: &WlSurface,
    ) -> Vec<LogicalRect> {
        let Some(decoration) = self.window_decorations.get(window) else {
            return self
                .logical_damage_rect_for_window(window)
                .into_iter()
                .collect();
        };
        let Some(root_surface) = window
            .toplevel()
            .map(|surface| surface.wl_surface().clone())
            .or_else(|| {
                window
                    .x11_surface()
                    .and_then(|surface| surface.wl_surface())
            })
        else {
            return self
                .logical_damage_rect_for_window(window)
                .into_iter()
                .collect();
        };
        if surface != &root_surface {
            return self
                .logical_damage_rect_for_window(window)
                .into_iter()
                .collect();
        }

        let damage_rects = with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceAttributes>();
            let attrs = cached.current();
            let buffer_scale = attrs.buffer_scale.max(1);
            attrs
                .damage
                .iter()
                .map(|damage| match damage {
                    Damage::Surface(rect) => {
                        LogicalRect::new(rect.loc.x, rect.loc.y, rect.size.w, rect.size.h)
                    }
                    Damage::Buffer(rect) => LogicalRect::new(
                        rect.loc.x.div_euclid(buffer_scale),
                        rect.loc.y.div_euclid(buffer_scale),
                        rect.size
                            .w
                            .saturating_add(buffer_scale.saturating_sub(1))
                            .div_euclid(buffer_scale),
                        rect.size
                            .h
                            .saturating_add(buffer_scale.saturating_sub(1))
                            .div_euclid(buffer_scale),
                    ),
                })
                .collect::<Vec<_>>()
        });

        if damage_rects.is_empty() {
            return self
                .logical_damage_rect_for_window(window)
                .into_iter()
                .collect();
        }

        let mapped = damage_rects
            .iter()
            .map(|rect| {
                transformed_rect(
                    LogicalRect::new(
                        decoration.client_rect.x + rect.x,
                        decoration.client_rect.y + rect.y,
                        rect.width,
                        rect.height,
                    ),
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                )
            })
            .collect::<Vec<_>>();

        if crate::env_flag!("SHOJI_SOURCE_DAMAGE_DEBUG") {
            let element_location = self.space.element_location(window);
            let geometry = window.geometry();
            tracing::info!(
                window_id = %decoration.snapshot.id,
                title = %decoration.snapshot.title,
                app_id = ?decoration.snapshot.app_id,
                is_xwayland = decoration.snapshot.is_xwayland,
                element_location = ?element_location,
                window_geometry = ?geometry,
                client_rect = ?decoration.client_rect,
                layout_root_rect = ?decoration.layout.root.rect,
                visual_transform = ?decoration.visual_transform,
                raw_damage_rects = ?damage_rects,
                mapped_damage_rects = ?mapped,
                "source damage debug: window damage extracted (inputs + mapping)"
            );
        }

        mapped
    }

    pub fn clear_source_damage(&mut self) {
        self.window_source_damage.clear();
        self.lower_layer_source_damage.clear();
        self.upper_layer_source_damage.clear();
    }

    pub fn damage_blink_rects_for_output(&self, output: &Output) -> &[LogicalRect] {
        self.damage_blink_visible
            .get(&output.name())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn record_damage_blink(&mut self, output: &Output, damage: &[Rectangle<i32, Physical>]) {
        if !self.damage_blink_enabled {
            return;
        }

        let output_name = output.name().to_string();
        if self.damage_blink_catching_up.remove(&output_name) {
            return;
        }

        let Some(output_geo) = self.space.output_geometry(output) else {
            return;
        };
        let scale = Scale::from(output.current_scale().fractional_scale());
        let rects = damage
            .iter()
            .filter(|rect| rect.size.w > 0 && rect.size.h > 0)
            .map(|rect| {
                let logical = rect.to_f64().to_logical(scale).to_i32_round();
                LogicalRect::new(
                    output_geo.loc.x + logical.loc.x,
                    output_geo.loc.y + logical.loc.y,
                    logical.size.w,
                    logical.size.h,
                )
            })
            .collect::<Vec<_>>();

        self.damage_blink_pending
            .entry(output_name)
            .or_default()
            .extend(rects);
    }

    /// Shows the damage the frame just rendered recorded, in place of the last. The
    /// overlay is drawn above everything the damage is measured on, so drawing and
    /// erasing it never shows up as damage itself; the next frame does both.
    pub fn finish_damage_blink_frame(&mut self) {
        if !self.damage_blink_enabled {
            return;
        }
        let had_visible = self
            .damage_blink_visible
            .values()
            .any(|rects| !rects.is_empty());
        self.damage_blink_visible = std::mem::take(&mut self.damage_blink_pending);
        let has_visible = self
            .damage_blink_visible
            .values()
            .any(|rects| !rects.is_empty());
        if had_visible || has_visible {
            self.schedule_redraw();
        }
    }

    /// `finish_damage_blink_frame` for the outputs a frame rendered, leaving the others'
    /// overlay up until they render.
    pub fn finish_damage_blink_for_outputs<'a>(
        &mut self,
        outputs: impl IntoIterator<Item = &'a str>,
    ) {
        if !self.damage_blink_enabled {
            return;
        }
        let mut scheduled = false;
        for output_name in outputs {
            let had_visible = self
                .damage_blink_visible
                .remove(output_name)
                .is_some_and(|rects| !rects.is_empty());
            let next_visible = self
                .damage_blink_pending
                .remove(output_name)
                .unwrap_or_default();
            let has_visible = !next_visible.is_empty();
            if has_visible {
                self.damage_blink_visible
                    .insert(output_name.to_string(), next_visible);
            }
            scheduled |= had_visible || has_visible;
        }
        if scheduled {
            self.schedule_redraw();
        }
    }
}

/// One instance of this type per client.
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    pub xwayland_refresh_override: bool,
    identity: WaylandClientIdentity,
}

/// The pid of the process behind a Wayland client, from its socket
/// credentials. `None` for an Xwayland bridge such as xwayland-satellite: the
/// windows it carries belong to the X11 clients behind it.
pub(crate) fn client_pid(client: &smithay::reexports::wayland_server::Client) -> Option<i32> {
    let data = client.get_data::<ClientState>()?;
    if data.xwayland_refresh_override {
        return None;
    }
    data.identity.pid
}

impl ClientData for ClientState {
    fn initialized(&self, client_id: ClientId) {
        debug!(
            client_id = ?client_id,
            client_pid = ?self.identity.pid,
            client_command = self.identity.command.as_deref().unwrap_or("<unknown>"),
            client_is_xwayland_bridge = self.xwayland_refresh_override,
            "wayland client initialized"
        );
    }

    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        let connected_for_ms = self.identity.connected_at.elapsed().as_millis();
        let (socket_peer_state, pending_socket_error) =
            self.identity.socket_disconnect_diagnostic();
        match reason {
            DisconnectReason::ConnectionClosed => {
                info!(
                    client_id = ?client_id,
                    client_pid = ?self.identity.pid,
                    client_command = self.identity.command.as_deref().unwrap_or("<unknown>"),
                    client_is_xwayland_bridge = self.xwayland_refresh_override,
                    connected_for_ms,
                    socket_peer_state,
                    pending_socket_error = ?pending_socket_error,
                    reason = "connection-closed",
                    "wayland client disconnected without a server protocol error"
                );
            }
            DisconnectReason::ProtocolError(protocol_error) => {
                error!(
                    client_id = ?client_id,
                    client_pid = ?self.identity.pid,
                    client_command = self.identity.command.as_deref().unwrap_or("<unknown>"),
                    client_is_xwayland_bridge = self.xwayland_refresh_override,
                    connected_for_ms,
                    socket_peer_state,
                    pending_socket_error = ?pending_socket_error,
                    protocol_interface = %protocol_error.object_interface,
                    protocol_object_id = protocol_error.object_id,
                    protocol_error_code = protocol_error.code,
                    protocol_error_message = %protocol_error.message,
                    "wayland client disconnected after server protocol error"
                );
            }
        }
    }
}

struct WaylandClientIdentity {
    pid: Option<i32>,
    command: Option<String>,
    connected_at: Instant,
    socket_probe: Option<UnixStream>,
}

impl WaylandClientIdentity {
    /// The embedded xwayland-satellite, which shares ShojiWM's process.
    fn embedded_satellite(fd: &UnixStream) -> Self {
        Self {
            pid: Some(std::process::id() as i32),
            command: Some("xwayland-satellite (embedded)".to_owned()),
            connected_at: Instant::now(),
            socket_probe: fd.try_clone().ok(),
        }
    }

    fn from_socket(fd: &UnixStream) -> Self {
        let pid = socket_peercred(fd)
            .ok()
            .map(|credentials| credentials.pid.as_raw_pid());
        let command = pid.and_then(process_command_for_pid);
        Self {
            pid,
            command,
            connected_at: Instant::now(),
            socket_probe: fd.try_clone().ok(),
        }
    }

    fn socket_disconnect_diagnostic(&self) -> (String, Option<String>) {
        let Some(socket) = self.socket_probe.as_ref() else {
            return ("probe-unavailable".to_owned(), None);
        };

        let pending_error = match socket_error(socket) {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("{error:?}")),
            Err(error) => Some(format!("SO_ERROR query failed: {error:?}")),
        };

        let mut byte = [0_u8; 1];
        let peer_state = match recv(socket, &mut byte, RecvFlags::PEEK | RecvFlags::DONTWAIT) {
            Ok((_, 0)) => "peer-closed".to_owned(),
            Ok((_, count)) => format!("peer-open-pending-data:{count}"),
            Err(error) if error == smithay::reexports::rustix::io::Errno::AGAIN => {
                "peer-open-no-pending-data".to_owned()
            }
            Err(error) => format!("probe-error:{error:?}"),
        };

        (peer_state, pending_error)
    }
}

fn is_xwayland_bridge_client(identity: &WaylandClientIdentity) -> bool {
    // There is no protocol-level "this client is an Xwayland bridge" bit. For the refresh
    // workaround we need the decision before global binding, so peer credentials are the least
    // invasive option available here. Keep the match intentionally narrow: this path changes
    // advertised output refresh and must not catch arbitrary Wayland clients.
    let Some(pid) = identity.pid else {
        return false;
    };
    let Some(command) = identity.command.as_deref() else {
        return false;
    };

    let is_bridge = command.contains("xwayland-satellite")
        || command.contains("Xwayland")
        || command.contains("Xorg");
    if is_bridge {
        info!(pid, command, "detected xwayland refresh-override client");
    }
    is_bridge
}

fn process_command_for_pid(pid: i32) -> Option<String> {
    if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
        let command = String::from_utf8_lossy(&cmdline)
            .split('\0')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !command.is_empty() {
            return Some(command);
        }
    }

    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|value| value.trim().to_owned())
}

#[cfg(test)]
mod wayland_client_identity_tests {
    use super::WaylandClientIdentity;
    use std::{io::Write, os::unix::net::UnixStream};

    #[test]
    fn socket_diagnostic_identifies_peer_close() {
        let (server, client) = UnixStream::pair().expect("create socket pair");
        let identity = WaylandClientIdentity::from_socket(&server);
        drop(client);

        let (peer_state, pending_error) = identity.socket_disconnect_diagnostic();
        assert_eq!(peer_state, "peer-closed");
        assert_eq!(pending_error, None);
    }

    #[test]
    fn socket_diagnostic_identifies_live_peer_with_pending_data() {
        let (server, mut client) = UnixStream::pair().expect("create socket pair");
        let identity = WaylandClientIdentity::from_socket(&server);
        client.write_all(&[1]).expect("write peer byte");

        let (peer_state, pending_error) = identity.socket_disconnect_diagnostic();
        assert_eq!(peer_state, "peer-open-pending-data:1");
        assert_eq!(pending_error, None);
    }
}

#[cfg(test)]
mod subpixel_latch_tests {
    use super::detected_subpixel;
    use crate::config::{RuntimeOutputSubpixel, resolve_output_subpixel};
    use smithay::output::{Output, PhysicalProperties, Subpixel};

    fn output_with_detected(subpixel: Subpixel) -> Output {
        Output::new(
            "TEST-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel,
                make: "test".to_owned(),
                model: "test".to_owned(),
                serial_number: "test".to_owned(),
            },
        )
    }

    /// `set_subpixel` overwrites the only copy of the connector's own layout, so
    /// the detected value has to be latched before anything overrides it —
    /// otherwise clearing the setting could not restore it.
    #[test]
    fn detected_layout_survives_an_override() {
        let output = output_with_detected(Subpixel::HorizontalRgb);
        assert_eq!(detected_subpixel(&output), Subpixel::HorizontalRgb);

        output.set_subpixel(Subpixel::VerticalBgr);

        assert_eq!(output.physical_properties().subpixel, Subpixel::VerticalBgr);
        assert_eq!(detected_subpixel(&output), Subpixel::HorizontalRgb);
    }

    /// What `apply_runtime_output_subpixels` does per output: configure a layout,
    /// then delete the setting and get the connector's own layout back.
    #[test]
    fn clearing_the_setting_restores_the_detected_layout() {
        let output = output_with_detected(Subpixel::HorizontalRgb);

        let configured = Some(RuntimeOutputSubpixel::VerticalRgb);
        output.set_subpixel(resolve_output_subpixel(
            configured,
            detected_subpixel(&output),
        ));
        assert_eq!(output.physical_properties().subpixel, Subpixel::VerticalRgb);

        output.set_subpixel(resolve_output_subpixel(None, detected_subpixel(&output)));
        assert_eq!(
            output.physical_properties().subpixel,
            Subpixel::HorizontalRgb
        );
    }

    /// The common case: the kernel reports nothing useful, so the setting is the
    /// only source of a layout, and removing it goes back to `unknown`.
    #[test]
    fn an_unknown_connector_takes_the_configured_layout() {
        let output = output_with_detected(Subpixel::Unknown);

        output.set_subpixel(resolve_output_subpixel(
            Some(RuntimeOutputSubpixel::HorizontalBgr),
            detected_subpixel(&output),
        ));
        assert_eq!(
            output.physical_properties().subpixel,
            Subpixel::HorizontalBgr
        );

        output.set_subpixel(resolve_output_subpixel(None, detected_subpixel(&output)));
        assert_eq!(output.physical_properties().subpixel, Subpixel::Unknown);
    }
}

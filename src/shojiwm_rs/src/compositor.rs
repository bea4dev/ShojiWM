//! `COMPOSITOR`: the Rust counterpart of the TypeScript `COMPOSITOR` global.
//!
//! ```no_run
//! use shojiwm_rs::prelude::*;
//!
//! COMPOSITOR.key.bind("terminal", "Super+T", || {
//!     COMPOSITOR.process.spawn(Command::exec(["kitty"]));
//! });
//! COMPOSITOR.event.on_focus(|window, focused| {
//!     tracing::info!(?window, focused, "focus changed");
//! });
//! ```
//!
//! Every controller is a zero-sized handle onto the running config's state,
//! so the API can be used from anywhere on the compositor thread, including
//! inside callbacks.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex},
};

use shojiwm_lib::{
    activation_environment::RuntimeEnvOperation,
    config::RuntimeOutputConfig,
    cursor::RuntimeCursorConfigUpdate,
    headless_output::RuntimeHeadlessOutputRequest,
    keyboard_focus::KeyboardFocusSnapshot,
    keyboard_layout::{KeyboardLayoutSnapshot, KeyboardLocksSnapshot},
    lid_switch::LidSwitchSnapshot,
    output_power::RuntimeOutputPowerRequest,
    runtime_api::HostMessage,
    runtime_input::{RuntimeInputConfig, RuntimeInputDeviceSnapshot},
    runtime_key_binding::{BuiltinShortcuts, RuntimeKeyBindingEntry, RuntimeKeyBindingPhase},
    runtime_process::{
        RuntimeProcessAction, RuntimeProcessEntry, RuntimeProcessLaunch,
        RuntimeProcessReloadPolicy, RuntimeProcessRestartPolicy, RuntimeProcessRunPolicy,
    },
    runtime_workspace::{
        RuntimeWorkspaceActivateRequestSnapshot, RuntimeWorkspaceConfigUpdate,
        RuntimeWorkspaceCreateEvent, RuntimeWorkspaceMoveWindowEvent,
    },
    ssd::{
        GesturePinchEventSnapshot, GestureSwipeEventSnapshot, PointerMoveEventSnapshot,
        PopupParentKindSnapshot, SurfacePolicy, WaylandLayerSnapshot, WaylandOutputSnapshot,
        WaylandPopupSnapshot, WaylandWindowSnapshot, WindowActivateRequestEventSnapshot,
        WindowDecorationClientSnapshot, WindowDecorationModeSnapshot,
        WindowDecorationPolicyContextSnapshot, WindowFullscreenRequestEventSnapshot,
        WindowMaximizeRequestEventSnapshot, WindowMinimizeRequestEventSnapshot,
        WindowMoveEventSnapshot, WindowResizeEventSnapshot,
        window_model::{LayerEdgeSnapshot, LayerExclusiveZoneSnapshot, LayerKindSnapshot},
    },
};

pub use shojiwm_lib::cursor::{
    CursorPositionSnapshot, CursorTransform, RuntimeCursorPositionTarget as CursorPosition,
};
pub use shojiwm_lib::frame_pacing::FramePacing;
use shojiwm_lib::runtime_pointer_region::PointerRegionSpec;
pub use shojiwm_lib::runtime_pointer_region::{
    PointerRegionAnchor, PointerRegionEventSnapshot, PointerRegionOffset, PointerRegionPhase,
    PointerRegionSize,
};

use crate::{
    effect::{Effect, SurfaceEffects},
    input_grab::{InputGrab, InputGrabOptions},
    output_composition::{CompositionColor, OutputStack},
    overlay::{Overlay, OverlayHandle},
    reactive::{ReadSignal, untrack},
    runtime::{self, Listeners, with_registry},
    view::{Composition, Rect},
    window::Window,
};

/// The running compositor, as seen by the config.
pub struct Compositor {
    pub env: EnvController,
    pub cursor: CursorController,
    pub process: ProcessController,
    pub key: KeyController,
    pub pointer: PointerController,
    pub input: InputController,
    pub output: OutputController,
    pub workspace: WorkspaceController,
    pub layer: LayerController,
    pub window: WindowController,
    pub effect: EffectController,
    pub rendering: RenderingController,
    pub event: EventController,
    pub debug: DebugController,
    pub dnd: crate::dnd::DndController,
    pub session: SessionController,
    pub power: crate::power::PowerController,
    pub gpu: crate::gpu::GpuController,
    pub portal: crate::portal::PortalController,
}

/// The one compositor. Use it like the TypeScript global.
pub const COMPOSITOR: Compositor = Compositor {
    env: EnvController,
    cursor: CursorController,
    process: ProcessController,
    key: KeyController,
    pointer: PointerController,
    input: InputController,
    output: OutputController,
    workspace: WorkspaceController,
    layer: LayerController,
    window: WindowController,
    effect: EffectController,
    rendering: RenderingController,
    event: EventController,
    debug: DebugController,
    dnd: crate::dnd::DndController,
    session: SessionController,
    power: crate::power::PowerController,
    gpu: crate::gpu::GpuController,
    portal: crate::portal::PortalController,
};

/// Passed to [`Compositor::on_enable`] listeners.
#[derive(Debug, Clone)]
pub struct EnableEvent {
    /// `"initial"` for the first start.
    pub reason: String,
}

/// Passed to [`Compositor::on_disable`] listeners.
#[derive(Debug, Clone)]
pub struct DisableEvent {
    /// `"shutdown"` when the compositor exits.
    pub reason: String,
}

/// Passed to [`EventController::on_gesture_pinch`] listeners. Reads like the
/// snapshot it wraps: `event.phase`, `event.scale`, ...
#[derive(Debug)]
pub struct GesturePinchEvent {
    snapshot: GesturePinchEventSnapshot,
    consumed: Cell<bool>,
}

impl GesturePinchEvent {
    pub(crate) fn new(snapshot: GesturePinchEventSnapshot) -> Self {
        Self {
            snapshot,
            consumed: Cell::new(false),
        }
    }

    /// Keep this pinch from the client, to its end; one call is enough. On
    /// `Begin` the client sees nothing of the pinch; later, it is told the
    /// pinch was cancelled.
    pub fn consume(&self) {
        self.consumed.set(true);
    }

    pub(crate) fn is_consumed(&self) -> bool {
        self.consumed.get()
    }
}

impl std::ops::Deref for GesturePinchEvent {
    type Target = GesturePinchEventSnapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

impl Compositor {
    /// Quit ShojiWM and everything running in it, like `shoji_wm --quit`. For the built-in
    /// `Super+Shift+Q`, see [`KeyController::set_builtin`].
    pub fn quit(&self) {
        runtime::send(HostMessage::Quit);
    }

    /// Reload, like `shoji_wm --reload`: runs what [`Self::on_reload`] registered. For the
    /// built-in `Super+Shift+R`, see [`KeyController::set_builtin`].
    pub fn reload(&self) {
        runtime::send(HostMessage::Reload);
    }

    /// Run once outputs and input devices are known.
    pub fn on_enable(&self, listener: impl Fn(&EnableEvent) + 'static) {
        with_registry(|registry| registry.listeners.enable.push(Rc::new(listener)));
    }

    pub fn on_disable(&self, listener: impl Fn(&DisableEvent) + 'static) {
        with_registry(|registry| registry.listeners.disable.push(Rc::new(listener)));
    }

    /// Runs when the user asks for a reload (`--reload`, `Super+Shift+R`).
    ///
    /// A compiled config cannot be swapped for a fresh one, so this is where
    /// it reads again whatever it keeps as data, a settings file say, and
    /// registers what changed (binds, input, outputs). An `Err` is shown as
    /// the reload's error and stops the reload there: the listeners after it
    /// do not run, but what the ones before it (and the failing one itself)
    /// changed stays in force, so a listener should check everything before
    /// it changes anything. Without a listener a reload stays unsupported.
    ///
    /// The compositor ends the config's input grab, closes its overlays,
    /// forgets its drag views and gives the cursor back to the windows
    /// ([`override_kind`](CursorController::override_kind)) on
    /// a reload, as it does for a config it swaps; what it took over with
    /// [`take_over`](crate::power::PowerController::take_over) stays taken.
    pub fn on_reload(&self, listener: impl Fn() -> Result<(), String> + 'static) {
        with_registry(|registry| registry.listeners.reload.push(Rc::new(listener)));
    }

    /// A [`Sender`] usable from any thread; every value is handed to
    /// `handler` on the compositor thread, which is woken for it. Use it to
    /// feed IPC servers or worker threads into the config.
    pub fn channel<T: Send + 'static>(&self, handler: impl Fn(T) + 'static) -> Sender<T> {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let sender = Sender {
            queue: queue.clone(),
            host: runtime::host(),
        };
        with_registry(|registry| {
            registry.channels.push(Rc::new(move || {
                let items: Vec<T> = match queue.lock() {
                    Ok(mut queue) => queue.drain(..).collect(),
                    Err(_) => Vec::new(),
                };
                let any = !items.is_empty();
                for item in items {
                    handler(item);
                }
                any
            }));
        });
        sender
    }
}

/// The sending half of [`Compositor::channel`].
pub struct Sender<T> {
    queue: Arc<Mutex<VecDeque<T>>>,
    host: Option<shojiwm_lib::runtime_api::RuntimeHost>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            host: self.host.clone(),
        }
    }
}

impl<T> Sender<T> {
    pub fn send(&self, value: T) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back(value);
        }
        if let Some(host) = &self.host {
            host.wake();
        }
    }
}

/// `COMPOSITOR.env`: environment of processes the compositor starts.
pub struct EnvController;

impl EnvController {
    pub fn set(&self, key: &str, value: impl Into<String>) {
        let value = value.into();
        with_registry(|registry| {
            registry.env.insert(key.to_owned(), value.clone());
            registry.pending.env_operations.push(RuntimeEnvOperation {
                key: key.to_owned(),
                value: Some(value),
            });
        });
    }

    pub fn unset(&self, key: &str) {
        with_registry(|registry| {
            registry.env.remove(key);
            registry.pending.env_operations.push(RuntimeEnvOperation {
                key: key.to_owned(),
                value: None,
            });
        });
    }

    pub fn get(&self, key: &str) -> Option<String> {
        with_registry(|registry| registry.env.get(key).cloned()).or_else(|| std::env::var(key).ok())
    }

    pub fn apply<K: AsRef<str>, V: Into<String>>(&self, values: impl IntoIterator<Item = (K, V)>) {
        for (key, value) in values {
            self.set(key.as_ref(), value);
        }
    }

    /// Export the variables set so far to the session (D-Bus / systemd
    /// activation environment).
    pub fn publish(&self) {
        with_registry(|registry| {
            let keys: Vec<String> = registry.env.keys().cloned().collect();
            registry.pending.env_publish.extend(keys);
        });
    }

    pub fn publish_keys(&self, keys: &[&str]) {
        with_registry(|registry| {
            registry
                .pending
                .env_publish
                .extend(keys.iter().map(|key| (*key).to_owned()));
        });
    }
}

/// `COMPOSITOR.cursor`.
pub struct CursorController;

impl CursorController {
    pub fn configure(&self, theme: &str, size: u32) {
        with_registry(|registry| {
            registry.pending.cursor = Some(RuntimeCursorConfigUpdate {
                theme: theme.to_owned(),
                size,
                reload: false,
            });
        });
    }

    /// Move the cursor. Ignored while a client holds the pointer locked or
    /// confined, while a button is held, and while the session is locked.
    ///
    /// ```no_run
    /// use shojiwm_rs::prelude::*;
    ///
    /// COMPOSITOR.cursor.set_position(CursorPosition::Global { x: 800.0, y: 500.0 });
    /// COMPOSITOR.cursor.set_position(CursorPosition::Output {
    ///     output: "DP-1".into(),
    ///     anchor: PointerRegionAnchor::Center,
    ///     offset: Default::default(),
    /// });
    /// ```
    pub fn set_position(&self, position: CursorPosition) {
        runtime::send(HostMessage::CursorPosition(position));
    }

    /// Where the cursor is, as of the last pointer motion.
    pub fn get_position(&self) -> Option<CursorPositionSnapshot> {
        runtime::host().and_then(|host| host.cursor_position())
    }

    /// Ignore client pointer locks and confinements (a game holding the
    /// cursor) while `ignored`.
    pub fn set_app_lock_ignored(&self, ignored: bool) {
        with_registry(|registry| {
            registry.app_lock_ignored = ignored;
            registry.pending.pointer = true;
        });
    }

    /// Show the cursor named `kind` (a CSS `cursor` value such as
    /// `"no-drop"` or `"grabbing"`) everywhere, whatever the window under
    /// the pointer asks for, until called again; `"none"` hides the cursor
    /// and `None` gives it back to the windows. Wins over the resize cursors
    /// of window borders too. Not shown in a nested (windowed) session,
    /// where the host draws the cursor.
    ///
    /// ```no_run
    /// use shojiwm_rs::prelude::*;
    ///
    /// COMPOSITOR.dnd.on_start(|drag| {
    ///     effect(move || {
    ///         let refused = drag.action().get() == DragAction::None && drag.target().get().is_some();
    ///         let _ = COMPOSITOR.cursor.override_kind(refused.then_some("no-drop"));
    ///     });
    /// });
    /// ```
    pub fn override_kind(&self, kind: Option<&str>) -> Result<(), String> {
        let kind = kind
            .map(shojiwm_lib::cursor::CursorOverride::parse)
            .transpose()?;
        runtime::send(HostMessage::CursorOverride(kind));
        Ok(())
    }

    /// Draw the cursor image scaled along its own axes, then rotated, both
    /// around its hotspot, until called again; `None` (or the identity) draws
    /// it as is. `rotate` is in degrees, clockwise; a negative scale mirrors
    /// the image. `scale_axis` turns the two scale axes by that many degrees
    /// without turning the image, for a stretch along a direction of travel.
    /// Scales must be non-zero and within ±8. While a transform is
    /// set the cursor is drawn into the frame instead of on the cursor plane.
    /// Not shown in a nested (windowed) session, where the host draws the
    /// cursor.
    ///
    /// ```no_run
    /// use shojiwm_rs::prelude::*;
    ///
    /// let _ = COMPOSITOR.cursor.set_transform(Some(CursorTransform {
    ///     rotate: -12.0,
    ///     scale_x: 1.3,
    ///     scale_y: 0.85,
    ///     scale_axis: 0.0,
    /// }));
    /// ```
    pub fn set_transform(&self, transform: Option<CursorTransform>) -> Result<(), String> {
        let transform = match transform {
            Some(transform) => transform.validated()?,
            None => None,
        };
        runtime::send(HostMessage::CursorTransform(transform));
        Ok(())
    }

    /// Ignore client pointer locks while `modifier` (e.g. `"Super"`) is held.
    pub fn bind_app_lock_ignore_modifier(&self, modifier: &str) {
        with_registry(|registry| {
            registry.app_lock_ignore_modifier = Some(modifier.to_owned());
            registry.pending.pointer = true;
        });
    }
}

/// How to start a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    launch: RuntimeProcessLaunch,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
}

impl Command {
    /// A command line run by `/bin/sh -lc` (pipes, `~`, `$VAR` work).
    pub fn shell(command: impl Into<String>) -> Self {
        Self {
            launch: RuntimeProcessLaunch::Shell {
                command: command.into(),
            },
            cwd: None,
            env: BTreeMap::new(),
        }
    }

    /// A program and its arguments, run without a shell.
    pub fn exec<S: Into<String>>(argv: impl IntoIterator<Item = S>) -> Self {
        Self {
            launch: RuntimeProcessLaunch::Command {
                command: argv.into_iter().map(Into::into).collect(),
            },
            cwd: None,
            env: BTreeMap::new(),
        }
    }

    pub fn cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }
}

/// `COMPOSITOR.process`.
pub struct ProcessController;

impl ProcessController {
    fn register(&self, entry: RuntimeProcessEntry) {
        with_registry(|registry| {
            registry
                .processes
                .retain(|existing| existing.id() != entry.id());
            registry.processes.push(entry);
            registry.pending.processes = true;
        });
    }

    /// Run once per session (`process.once`).
    pub fn once(&self, id: &str, command: Command) {
        self.once_with(id, command, RuntimeProcessRunPolicy::OncePerSession);
    }

    pub fn once_with(&self, id: &str, command: Command, run_policy: RuntimeProcessRunPolicy) {
        self.register(RuntimeProcessEntry::Once {
            id: id.to_owned(),
            launch: command.launch,
            cwd: command.cwd,
            env: command.env,
            run_policy,
        });
    }

    /// Keep running, restarted per `restart` (`process.service`).
    pub fn service(&self, id: &str, command: Command, restart: RuntimeProcessRestartPolicy) {
        self.register(RuntimeProcessEntry::Service {
            id: id.to_owned(),
            launch: command.launch,
            cwd: command.cwd,
            env: command.env,
            restart,
            reload: RuntimeProcessReloadPolicy::KeepIfUnchanged,
        });
    }

    /// Start a process now (`process.spawn`).
    pub fn spawn(&self, command: Command) {
        with_registry(|registry| {
            registry.pending.process_actions.push(RuntimeProcessAction {
                launch: command.launch,
                cwd: command.cwd,
                env: command.env,
            });
        });
    }
}

/// `COMPOSITOR.key`.
pub struct KeyController;

/// How a key binding fires ([`KeyController::bind_with`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyBindOptions {
    pub on: RuntimeKeyBindingPhase,
    /// Also fire while the session is locked. Keys only.
    pub locked: bool,
    /// Fire again at the keyboard's repeat delay and rate while held. Keys
    /// on press only.
    pub repeat: bool,
    /// A bare modifier on release: fire whenever it goes up, also after a
    /// chord such as Alt+Tab or an Alt+drag, not only after a tap.
    pub transparent: bool,
    /// A key or a mouse button: the handler runs and the event still reaches
    /// the client.
    pub non_consuming: bool,
    /// A key or a modifier tap: also fire while the focused client inhibits
    /// the compositor's shortcuts (a remote desktop or a VM capturing the
    /// keyboard). Mouse bindings are never inhibited.
    pub inhibited: bool,
}

impl KeyBindOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_release(mut self) -> Self {
        self.on = RuntimeKeyBindingPhase::Release;
        self
    }

    pub fn locked(mut self) -> Self {
        self.locked = true;
        self
    }

    pub fn repeat(mut self) -> Self {
        self.repeat = true;
        self
    }

    pub fn transparent(mut self) -> Self {
        self.transparent = true;
        self
    }

    pub fn non_consuming(mut self) -> Self {
        self.non_consuming = true;
        self
    }

    pub fn inhibited(mut self) -> Self {
        self.inhibited = true;
        self
    }
}

impl KeyController {
    /// Turn the shortcuts built into the compositor on or off. One that is off is a key like
    /// any other: it reaches your bindings and the focused window.
    pub fn set_builtin(&self, shortcuts: BuiltinShortcuts) {
        with_registry(|registry| {
            registry.builtin_shortcuts = shortcuts;
            registry.pending.key_bindings = true;
        });
    }

    /// Whether the binding handler running now runs again because its key is
    /// held ([`KeyBindOptions::repeat`]). False for the press and outside a
    /// handler.
    pub fn is_repeat(&self) -> bool {
        shojiwm_lib::runtime_key_binding::is_repeat()
    }

    /// Bind `shortcut` (e.g. `"Super+Shift+Left"`, `"XF86AudioPlay"`) to
    /// `handler`, firing on press.
    pub fn bind(&self, id: &str, shortcut: &str, handler: impl Fn() + 'static) {
        self.bind_on(id, shortcut, RuntimeKeyBindingPhase::Press, handler);
    }

    /// Fire on release; required for modifier-only "tap" bindings such as
    /// `"Super"`.
    pub fn bind_release(&self, id: &str, shortcut: &str, handler: impl Fn() + 'static) {
        self.bind_on(id, shortcut, RuntimeKeyBindingPhase::Release, handler);
    }

    pub fn bind_on(
        &self,
        id: &str,
        shortcut: &str,
        phase: RuntimeKeyBindingPhase,
        handler: impl Fn() + 'static,
    ) {
        self.bind_entry(
            RuntimeKeyBindingEntry {
                id: id.to_owned(),
                shortcut: shortcut.to_owned(),
                on: phase,
                within: None,
                locked: false,
                repeat: false,
                transparent: false,
                non_consuming: false,
                inhibited: false,
            },
            handler,
        );
    }

    /// Bind with [`KeyBindOptions`]: the phase, and whether the binding also
    /// fires while the session is locked and repeats while held.
    ///
    /// ```no_run
    /// # use shojiwm_rs::prelude::*;
    /// COMPOSITOR.key.bind_with(
    ///     "volume-up",
    ///     "XF86AudioRaiseVolume",
    ///     KeyBindOptions::new().locked().repeat(),
    ///     || COMPOSITOR.process.spawn(Command::exec(["wpctl", "set-volume", "@DEFAULT_SINK@", "5%+"])),
    /// );
    /// ```
    pub fn bind_with(
        &self,
        id: &str,
        shortcut: &str,
        options: KeyBindOptions,
        handler: impl Fn() + 'static,
    ) {
        self.bind_entry(
            RuntimeKeyBindingEntry {
                id: id.to_owned(),
                shortcut: shortcut.to_owned(),
                on: options.on,
                within: None,
                locked: options.locked,
                repeat: options.repeat,
                transparent: options.transparent,
                non_consuming: options.non_consuming,
                inhibited: options.inhibited,
            },
            handler,
        );
    }

    /// A modifier tap (e.g. `"Super"`) that fires only when released within
    /// `within_ms` of being pressed, so holding the modifier for a while (a
    /// drag, a combination never completed) does not trigger it.
    pub fn bind_tap(&self, id: &str, modifier: &str, within_ms: u32, handler: impl Fn() + 'static) {
        self.bind_entry(
            RuntimeKeyBindingEntry {
                id: id.to_owned(),
                shortcut: modifier.to_owned(),
                on: RuntimeKeyBindingPhase::Release,
                within: Some(within_ms),
                locked: false,
                repeat: false,
                transparent: false,
                non_consuming: false,
                inhibited: false,
            },
            handler,
        );
    }

    fn bind_entry(&self, entry: RuntimeKeyBindingEntry, handler: impl Fn() + 'static) {
        let id = entry.id.clone();
        if let Err(error) = entry.compile() {
            tracing::warn!(id, shortcut = entry.shortcut, %error, "ignoring invalid key binding");
            return;
        }
        with_registry(|registry| {
            registry.key_bindings.retain(|existing| existing.id != id);
            registry.key_bindings.push(entry);
            registry.key_handlers.insert(id, Rc::new(handler));
            registry.pending.key_bindings = true;
        });
    }

    pub fn unbind(&self, id: &str) {
        with_registry(|registry| {
            registry.key_bindings.retain(|existing| existing.id != id);
            registry.key_handlers.remove(id);
            registry.pending.key_bindings = true;
        });
    }
}

/// `COMPOSITOR.pointer`.
pub struct PointerController;

impl PointerController {
    /// Hold `modifier` (e.g. `"Super"`) and drag to move a window.
    pub fn bind_window_move_modifier(&self, modifier: &str) {
        with_registry(|registry| {
            registry.window_move_modifier = Some(modifier.to_owned());
            registry.pending.pointer = true;
        });
    }

    /// Hold `modifier` and right-drag to resize a window.
    pub fn bind_window_resize_modifier(&self, modifier: &str) {
        with_registry(|registry| {
            registry.window_resize_modifier = Some(modifier.to_owned());
            registry.pending.pointer = true;
        });
    }

    /// Define (or replace) the pointer region `id`. The compositor hit-tests
    /// it on every pointer motion and reports only transitions, through
    /// [`EventController::on_pointer_region`].
    ///
    /// ```no_run
    /// use shojiwm_rs::prelude::*;
    ///
    /// COMPOSITOR.pointer.define_region("top-strip", PointerRegion {
    ///     anchor: PointerRegionAnchor::Top,
    ///     size: PointerRegionSize { width: 400.0, height: 2.0 },
    ///     ..Default::default()
    /// });
    /// COMPOSITOR.event.on_pointer_region(|event| {
    ///     if event.id == "top-strip" && event.phase == PointerRegionPhase::Enter {
    ///         tracing::info!(output = event.output_name, "top strip entered");
    ///     }
    /// });
    /// ```
    pub fn define_region(&self, id: &str, region: PointerRegion) {
        let spec = region.into_spec(id);
        with_registry(|registry| {
            registry
                .pointer_regions
                .retain(|existing| existing.id != id);
            registry.pointer_regions.push(spec);
            registry.pending.pointer = true;
        });
    }

    pub fn remove_region(&self, id: &str) {
        with_registry(|registry| {
            registry
                .pointer_regions
                .retain(|existing| existing.id != id);
            registry.region_handlers.remove(id);
            registry.pending.pointer = true;
        });
    }

    /// A hot corner: `handler` runs when the pointer reaches `corner` (after
    /// `delay_ms` there, or once pushed `pressure` px into it). Built on
    /// [`Self::define_region`] with the region id `hot-corner:{id}`.
    ///
    /// ```no_run
    /// use shojiwm_rs::prelude::*;
    ///
    /// COMPOSITOR.pointer.bind_hot_corner(
    ///     "overview",
    ///     HotCorner::TopLeft,
    ///     |_event| tracing::info!("open the overview"),
    ///     HotCornerOptions::default(),
    /// );
    /// ```
    pub fn bind_hot_corner(
        &self,
        id: &str,
        corner: HotCorner,
        handler: impl Fn(&PointerRegionEventSnapshot) + 'static,
        options: HotCornerOptions,
    ) {
        let region_id = format!("hot-corner:{id}");
        self.define_region(
            &region_id,
            PointerRegion {
                output: options.output,
                anchor: corner.anchor(),
                size: PointerRegionSize {
                    width: options.size,
                    height: options.size,
                },
                outer_edges_only: true,
                leave_margin: options.leave_margin,
                pressure: options.pressure,
                ignore_when_fullscreen: options.ignore_when_fullscreen,
                ignore_while_button_held: options.ignore_while_button_held,
                ..Default::default()
            },
        );
        let trigger = if options.pressure.is_some() {
            PointerRegionPhase::Pressure
        } else {
            PointerRegionPhase::Enter
        };
        let delay_ms = options.delay_ms;
        let pending: Rc<std::cell::Cell<Option<crate::animation::TimerHandle>>> = Rc::default();
        let handler = Rc::new(handler);
        let region_handler = move |event: &PointerRegionEventSnapshot| {
            if event.phase == PointerRegionPhase::Leave {
                if let Some(timer) = pending.take() {
                    timer.cancel();
                }
                return;
            }
            if event.phase != trigger {
                return;
            }
            if trigger == PointerRegionPhase::Pressure || delay_ms <= 0.0 {
                handler(event);
                return;
            }
            let handler = handler.clone();
            let event = event.clone();
            let fired = pending.clone();
            if let Some(timer) = pending.take() {
                timer.cancel();
            }
            pending.set(Some(crate::animation::set_timeout(delay_ms, move || {
                fired.set(None);
                handler(&event);
            })));
        };
        with_registry(|registry| {
            registry
                .region_handlers
                .insert(region_id, Rc::new(region_handler));
        });
    }
}

/// Passed to [`PointerController::define_region`]. The region is placed on
/// each output (or only `output`) by `anchor`, then moved by `offset`.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerRegion {
    pub output: Option<String>,
    pub anchor: PointerRegionAnchor,
    pub offset: PointerRegionOffset,
    pub size: PointerRegionSize,
    /// Skip outputs where the region touches an edge another output continues.
    pub outer_edges_only: bool,
    /// Once inside, the region grows by this much before the pointer leaves.
    pub leave_margin: f64,
    /// Report [`PointerRegionPhase::Pressure`] after this much push (logical
    /// px) against the edge of the output layout.
    pub pressure: Option<f64>,
    pub ignore_when_fullscreen: bool,
    pub ignore_while_button_held: bool,
}

impl Default for PointerRegion {
    fn default() -> Self {
        Self {
            output: None,
            anchor: PointerRegionAnchor::TopLeft,
            offset: PointerRegionOffset::default(),
            size: PointerRegionSize {
                width: 1.0,
                height: 1.0,
            },
            outer_edges_only: false,
            leave_margin: 0.0,
            pressure: None,
            ignore_when_fullscreen: false,
            ignore_while_button_held: false,
        }
    }
}

impl PointerRegion {
    fn into_spec(self, id: &str) -> PointerRegionSpec {
        PointerRegionSpec {
            id: id.to_owned(),
            output: self.output,
            anchor: self.anchor,
            offset: self.offset,
            size: self.size,
            outer_edges_only: self.outer_edges_only,
            leave_margin: self.leave_margin,
            pressure: self.pressure,
            ignore_when_fullscreen: self.ignore_when_fullscreen,
            ignore_while_button_held: self.ignore_while_button_held,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl HotCorner {
    fn anchor(self) -> PointerRegionAnchor {
        match self {
            Self::TopLeft => PointerRegionAnchor::TopLeft,
            Self::TopRight => PointerRegionAnchor::TopRight,
            Self::BottomLeft => PointerRegionAnchor::BottomLeft,
            Self::BottomRight => PointerRegionAnchor::BottomRight,
        }
    }
}

/// Passed to [`PointerController::bind_hot_corner`].
#[derive(Debug, Clone, PartialEq)]
pub struct HotCornerOptions {
    pub output: Option<String>,
    /// Side of the square corner region, logical px.
    pub size: f64,
    /// Stay this long in the corner before the handler runs.
    pub delay_ms: f64,
    /// Run on this much push into the corner instead of on entering it.
    pub pressure: Option<f64>,
    pub leave_margin: f64,
    pub ignore_when_fullscreen: bool,
    pub ignore_while_button_held: bool,
}

impl Default for HotCornerOptions {
    fn default() -> Self {
        Self {
            output: None,
            size: 1.0,
            delay_ms: 0.0,
            pressure: None,
            leave_margin: 8.0,
            ignore_when_fullscreen: true,
            ignore_while_button_held: true,
        }
    }
}

/// Passed to [`EventController::on_input_device_change`].
#[derive(Debug, Clone)]
pub struct InputChangeEvent {
    pub devices: BTreeMap<String, RuntimeInputDeviceSnapshot>,
    pub added: Vec<RuntimeInputDeviceSnapshot>,
    pub removed: Vec<RuntimeInputDeviceSnapshot>,
}

/// `COMPOSITOR.input`.
pub struct InputController;

impl InputController {
    /// `configure(|input, devices| ...)`: fill in libinput / keyboard
    /// settings. Re-run whenever devices change.
    pub fn configure(
        &self,
        factory: impl Fn(&mut RuntimeInputConfig, &BTreeMap<String, RuntimeInputDeviceSnapshot>)
        + 'static,
    ) {
        with_registry(|registry| registry.input_configure = Some(Rc::new(factory)));
        reconfigure_input(true);
    }

    /// Re-run the configure factory (its settings changed).
    pub fn reconfigure(&self) {
        reconfigure_input(false);
    }

    /// Connected input devices, by key.
    pub fn devices(&self) -> ReadSignal<BTreeMap<String, RuntimeInputDeviceSnapshot>> {
        runtime::global().inputs.read_only()
    }

    pub fn keyboard_layout(&self) -> ReadSignal<Option<KeyboardLayoutSnapshot>> {
        runtime::global().keyboard_layout.read_only()
    }

    /// Caps Lock and Num Lock (`None` until the compositor reports them).
    pub fn keyboard_locks(&self) -> ReadSignal<Option<KeyboardLocksSnapshot>> {
        runtime::global().keyboard_locks.read_only()
    }

    /// The laptop lid (`None` until a lid switch reports).
    pub fn lid_switch(&self) -> ReadSignal<Option<LidSwitchSnapshot>> {
        runtime::global().lid_switch.read_only()
    }

    /// The window that has the keyboard (`None` until the compositor
    /// reports it). A window stays `is_focused` while a panel borrows the
    /// keyboard; this says who the keys go to.
    pub fn keyboard_focus(&self) -> ReadSignal<Option<KeyboardFocusSnapshot>> {
        runtime::global().keyboard_focus.read_only()
    }

    /// Take all keyboard, pointer button, scroll, swipe and pinch input until
    /// [`InputGrab::release`]; see [`crate::input_grab`]. A new grab
    /// replaces (and cancels) the current one.
    pub fn grab(&self, options: InputGrabOptions) -> InputGrab {
        crate::input_grab::grab(options)
    }
}

pub(crate) fn reconfigure_input(force: bool) {
    let Some(factory) = with_registry(|registry| registry.input_configure.clone()) else {
        return;
    };
    let devices = untrack(|| runtime::global().inputs.get());
    let mut config = RuntimeInputConfig::default();
    untrack(|| factory(&mut config, &devices));
    with_registry(|registry| {
        if force || registry.desired_input.as_ref() != Some(&config) {
            registry.desired_input = Some(config.clone());
            registry.pending.input = Some(config);
        }
    });
}

/// What an output configure factory sees.
#[derive(Debug, Clone)]
pub struct OutputContext {
    /// Every output the compositor knows, enabled or not.
    pub connected: Vec<WaylandOutputSnapshot>,
    pub current: BTreeMap<String, WaylandOutputSnapshot>,
}

/// Passed to [`EventController::on_output_change`].
#[derive(Debug, Clone)]
pub struct OutputChangeEvent {
    pub current: BTreeMap<String, WaylandOutputSnapshot>,
    pub added: Vec<WaylandOutputSnapshot>,
    pub removed: Vec<WaylandOutputSnapshot>,
    pub changed: Vec<WaylandOutputSnapshot>,
}

/// One output's entry in a display configuration.
pub use shojiwm_lib::config::{
    RuntimeDisplayModePreference as OutputResolution, RuntimeHdrConfig as OutputHdr,
    RuntimeHdrOptions as OutputHdrOptions, RuntimeOutputMode as OutputMode,
    RuntimeOutputPositionPreference as OutputPosition, RuntimeOutputTransform as OutputTransform,
    RuntimeSdrGamut as SdrGamut, RuntimeSdrLuminance as SdrLuminance,
};

/// Builder helpers for [`RuntimeOutputConfig`].
pub struct OutputConfig;

impl OutputConfig {
    /// `{ mode: "extend", resolution: "best", position: "auto", scale }`.
    pub fn extend(scale: f64) -> RuntimeOutputConfig {
        RuntimeOutputConfig {
            mode: Some(OutputMode::Extend),
            source: None,
            resolution: Some(OutputResolution::Best("best".into())),
            position: Some(OutputPosition::Auto("auto".into())),
            scale: Some(scale),
            transform: None,
            subpixel: None,
            hdr: None,
            icc: None,
            vrr: None,
            direct_scanout: None,
        }
    }

    /// `{ mode: "disabled" }`.
    pub fn disabled() -> RuntimeOutputConfig {
        RuntimeOutputConfig {
            mode: Some(OutputMode::Disabled),
            source: None,
            resolution: None,
            position: None,
            scale: None,
            transform: None,
            subpixel: None,
            hdr: None,
            icc: None,
            vrr: None,
            direct_scanout: None,
        }
    }
}

/// `COMPOSITOR.output`.
pub struct OutputController;

impl OutputController {
    /// `configure(|context| outputs)`: the display configuration, re-run
    /// whenever outputs change.
    pub fn configure(
        &self,
        factory: impl Fn(&OutputContext) -> BTreeMap<String, Option<RuntimeOutputConfig>> + 'static,
    ) {
        with_registry(|registry| registry.output_configure = Some(Rc::new(factory)));
        reconfigure_outputs(true);
    }

    pub fn reconfigure(&self) {
        reconfigure_outputs(true);
    }

    /// All outputs, by name (tracked).
    pub fn state(&self) -> ReadSignal<BTreeMap<String, WaylandOutputSnapshot>> {
        runtime::global().outputs.read_only()
    }

    pub fn get(&self, name: &str) -> Option<WaylandOutputSnapshot> {
        untrack(|| {
            runtime::global()
                .outputs
                .with(|outputs| outputs.get(name).cloned())
        })
    }

    /// Names of enabled outputs.
    pub fn list(&self) -> Vec<String> {
        untrack(|| {
            runtime::global().outputs.with(|outputs| {
                outputs
                    .values()
                    .filter(|output| output.enabled)
                    .map(|output| output.name.clone())
                    .collect()
            })
        })
    }

    /// The output's area in global logical coordinates.
    pub fn logical_rect(&self, name: &str) -> Option<Rect> {
        let output = self.get(name)?;
        output_logical_rect(&output)
    }

    /// `setPower(power, options)`: switch panels on or off (DPMS) without
    /// changing the layout. Only the TTY backend has panels to switch.
    pub fn set_power(&self, power: OutputPower, options: OutputPowerOptions) {
        runtime::send(HostMessage::OutputPower(RuntimeOutputPowerRequest {
            mode: power,
            output: options.output,
            wake_on_input: options.wake_on_input,
        }));
    }

    /// `create({ name?, width, height, scale? })`: add an output with no
    /// connector and return its name. It is an ordinary output from then on:
    /// clients see it, the display configuration places it (right of the
    /// connected outputs unless told otherwise), the pointer crosses onto it
    /// and screen capture records it. Without a name it is `HEADLESS-<n>`,
    /// the lowest `n` free. Only the TTY backend has headless outputs.
    pub fn create(&self, options: HeadlessOutputOptions) -> String {
        let name = options.name.unwrap_or_else(|| {
            let outputs = untrack(|| runtime::global().outputs.get());
            CREATED_HEADLESS.with_borrow(|created| {
                (1..)
                    .map(|n| format!("HEADLESS-{n}"))
                    .find(|name| !outputs.contains_key(name) && !created.contains(name))
                    .unwrap()
            })
        });
        CREATED_HEADLESS.with_borrow_mut(|created| created.insert(name.clone()));
        runtime::send(HostMessage::HeadlessOutput(
            RuntimeHeadlessOutputRequest::Create {
                name: name.clone(),
                width: options.width,
                height: options.height,
                scale: options.scale,
            },
        ));
        name
    }

    /// `resize(name, width, height)`: give an output [`create`](Self::create)
    /// made another size in pixels. It keeps its wl_output, so clients and
    /// the layer surfaces and windows on it stay.
    pub fn resize(&self, name: &str, width: i32, height: i32) {
        runtime::send(HostMessage::HeadlessOutput(
            RuntimeHeadlessOutputRequest::Resize {
                name: name.to_string(),
                width,
                height,
            },
        ));
    }

    /// `remove(name)`: remove an output [`create`](Self::create) made.
    pub fn remove(&self, name: &str) {
        CREATED_HEADLESS.with_borrow_mut(|created| created.remove(name));
        runtime::send(HostMessage::HeadlessOutput(
            RuntimeHeadlessOutputRequest::Remove {
                name: name.to_string(),
            },
        ));
    }

    /// `setClearColor(color)`: the colour every output shows where nothing is
    /// drawn. Set while the config loads, it is in force from the first frame,
    /// before the config has drawn anything and while a session that starts
    /// locked waits for its lock surface. It stays across a reload.
    pub fn set_clear_color(&self, color: impl Into<CompositionColor>) {
        let color = color.into().premultiplied();
        with_registry(|registry| registry.clear_color = Some(color));
        runtime::send(HostMessage::ClearColor(color));
    }
}

thread_local! {
    /// Names this config gave headless outputs, which the output snapshots
    /// may not show yet.
    static CREATED_HEADLESS: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
}

/// Options of [`OutputController::create`].
#[derive(Debug, Clone, Default)]
pub struct HeadlessOutputOptions {
    pub name: Option<String>,
    /// Size in pixels.
    pub width: i32,
    pub height: i32,
    /// The scale it starts with; the display configuration can change it.
    pub scale: Option<f64>,
}

pub use shojiwm_lib::output_power::OutputPowerMode as OutputPower;

/// Options of [`OutputController::set_power`].
#[derive(Debug, Clone, Default)]
pub struct OutputPowerOptions {
    /// Output name; every output when `None`.
    pub output: Option<String>,
    /// Only when switching off: switch back on at the next key press, click,
    /// pointer motion, scroll or touch.
    pub wake_on_input: bool,
}

pub(crate) fn output_logical_rect(output: &WaylandOutputSnapshot) -> Option<Rect> {
    let resolution = output.resolution?;
    let scale = if output.scale > 0.0 {
        output.scale
    } else {
        1.0
    };
    let (width, height) = match output.transform {
        shojiwm_lib::ssd::OutputTransformSnapshot::Rotate90
        | shojiwm_lib::ssd::OutputTransformSnapshot::Rotate270
        | shojiwm_lib::ssd::OutputTransformSnapshot::Flipped90
        | shojiwm_lib::ssd::OutputTransformSnapshot::Flipped270 => {
            (resolution.height, resolution.width)
        }
        _ => (resolution.width, resolution.height),
    };
    Some(Rect::new(
        output.position.x as f64,
        output.position.y as f64,
        width as f64 / scale,
        height as f64 / scale,
    ))
}

pub(crate) fn reconfigure_outputs(force: bool) {
    let Some(factory) = with_registry(|registry| registry.output_configure.clone()) else {
        return;
    };
    let current = untrack(|| runtime::global().outputs.get());
    if current.is_empty() {
        return;
    }
    let context = OutputContext {
        connected: current.values().cloned().collect(),
        current,
    };
    let desired = untrack(|| factory(&context));
    with_registry(|registry| {
        if force || registry.desired_outputs.as_ref() != Some(&desired) {
            registry.desired_outputs = Some(desired.clone());
            registry.pending.display = Some(desired);
        }
    });
}

/// `COMPOSITOR.workspace`: the `ext-workspace` model shown to bars.
pub struct WorkspaceController;

impl WorkspaceController {
    pub fn configure(&self, factory: impl Fn() -> RuntimeWorkspaceConfigUpdate + 'static) {
        with_registry(|registry| registry.workspace_configure = Some(Rc::new(factory)));
        self.reconfigure();
    }

    /// Re-run the factory and send the model if it changed.
    pub fn reconfigure(&self) {
        let Some(factory) = with_registry(|registry| registry.workspace_configure.clone()) else {
            return;
        };
        let mut model = untrack(|| factory());
        with_registry(|registry| {
            model.can_create = !registry.listeners.workspace_create.is_empty();
            if registry.desired_workspaces.as_ref() != Some(&model) {
                registry.desired_workspaces = Some(model.clone());
                registry.pending.workspace = Some(model);
            }
        });
    }

    /// A bar asked to activate a workspace.
    pub fn on_activate(
        &self,
        listener: impl Fn(&RuntimeWorkspaceActivateRequestSnapshot) + 'static,
    ) {
        with_registry(|registry| {
            registry
                .listeners
                .workspace_activate
                .push(Rc::new(listener))
        });
    }

    /// A client (KDE's Pager or taskbar) asked to move a window to a
    /// workspace. The workspace ids are the `virtual_desktops` ids.
    pub fn on_move_window(&self, listener: impl Fn(&RuntimeWorkspaceMoveWindowEvent) + 'static) {
        with_registry(|registry| {
            registry
                .listeners
                .workspace_move_window
                .push(Rc::new(listener))
        });
    }

    /// A bar asked to create a workspace (ext-workspace `create_workspace`).
    /// Bars are offered the request once a listener is registered; publish
    /// the new workspace from [`Self::configure`] so the bar sees it.
    pub fn on_create(&self, listener: impl Fn(&RuntimeWorkspaceCreateEvent) + 'static) {
        with_registry(|registry| registry.listeners.workspace_create.push(Rc::new(listener)));
        self.reconfigure();
    }
}

/// `COMPOSITOR.layer`: layer-shell surfaces (bars, wallpapers, ...).
pub struct LayerController;

impl LayerController {
    /// All layers, by id (tracked).
    pub fn state(&self) -> ReadSignal<BTreeMap<String, WaylandLayerSnapshot>> {
        runtime::global().layers.read_only()
    }

    pub fn list(&self) -> Vec<WaylandLayerSnapshot> {
        untrack(|| {
            runtime::global()
                .layers
                .with(|layers| layers.values().cloned().collect())
        })
    }

    /// All layers from the bottom of the stack to its top: background,
    /// bottom, top, overlay, and within one of those in the order the core
    /// stacks them (tracked, so a view drawn from it follows a restack that
    /// leaves every layer's snapshot as it was).
    pub fn stacked(&self) -> Vec<WaylandLayerSnapshot> {
        let rank = |layer: &WaylandLayerSnapshot| match layer.layer {
            LayerKindSnapshot::Background => 0,
            LayerKindSnapshot::Bottom => 1,
            LayerKindSnapshot::Top => 2,
            LayerKindSnapshot::Overlay => 3,
        };
        let global = runtime::global();
        let mut stacked: Vec<WaylandLayerSnapshot> = global.layers.with(|layers| {
            global.layer_order.with(|order| {
                order
                    .iter()
                    .filter_map(|id| layers.get(id).cloned())
                    .collect()
            })
        });
        stacked.sort_by_key(rank);
        stacked
    }

    /// The part of `output` not reserved by exclusive zones (tracked).
    pub fn usable_area(&self, output: &str) -> Option<Rect> {
        let snapshot = runtime::global()
            .outputs
            .with(|outputs| outputs.get(output).cloned())?;
        let area = output_logical_rect(&snapshot)?;
        let (mut top, mut right, mut bottom, mut left) = (0.0, 0.0, 0.0, 0.0);
        runtime::global().layers.with(|layers| {
            for layer in layers.values() {
                if layer.output_name != output {
                    continue;
                }
                let LayerExclusiveZoneSnapshot::Exclusive { size } = layer.exclusive_zone else {
                    continue;
                };
                let size = size as f64;
                match layer.exclusive_edge.or_else(|| edge_from_anchor(layer)) {
                    Some(LayerEdgeSnapshot::Top) => top += size,
                    Some(LayerEdgeSnapshot::Bottom) => bottom += size,
                    Some(LayerEdgeSnapshot::Left) => left += size,
                    Some(LayerEdgeSnapshot::Right) => right += size,
                    None => {}
                }
            }
        });
        Some(Rect::new(
            area.x + left,
            area.y + top,
            (area.width - left - right).max(0.0),
            (area.height - top - bottom).max(0.0),
        ))
    }
}

fn edge_from_anchor(layer: &WaylandLayerSnapshot) -> Option<LayerEdgeSnapshot> {
    let anchor = layer.anchor;
    let count = [anchor.top, anchor.bottom, anchor.left, anchor.right]
        .iter()
        .filter(|edge| **edge)
        .count();
    match count {
        1 if anchor.top => Some(LayerEdgeSnapshot::Top),
        1 if anchor.bottom => Some(LayerEdgeSnapshot::Bottom),
        1 if anchor.left => Some(LayerEdgeSnapshot::Left),
        1 => Some(LayerEdgeSnapshot::Right),
        3 if !anchor.bottom => Some(LayerEdgeSnapshot::Top),
        3 if !anchor.top => Some(LayerEdgeSnapshot::Bottom),
        3 if !anchor.right => Some(LayerEdgeSnapshot::Left),
        3 => Some(LayerEdgeSnapshot::Right),
        _ => None,
    }
}

/// `COMPOSITOR.window`.
pub struct WindowController;

impl WindowController {
    /// `window.composition = (window) => ...`: build a window's decoration.
    /// Runs once per window; see [`crate::view`].
    pub fn composition<C: Into<Composition>>(&self, f: impl Fn(Window) -> C + 'static) {
        with_registry(|registry| {
            registry.composition = Some(Rc::new(move |window| f(window).into()));
        });
    }

    /// `window.decoration.configure`: server- or client-side decorations.
    pub fn decoration(
        &self,
        f: impl Fn(
            &WaylandWindowSnapshot,
            &WindowDecorationPolicyContextSnapshot,
        ) -> WindowDecorationModeSnapshot
        + 'static,
    ) {
        with_registry(|registry| registry.decoration_policy = Some(Rc::new(f)));
    }

    /// `window.decoration.kdeDefaultMode`: the default mode the legacy KDE
    /// decoration protocol announces to each client, chosen from its process
    /// (it has no window yet). GTK 3 applications decide on their own title
    /// bar from this alone, once at startup; return `Server` to have them
    /// leave it to the compositor. Without this the default is `Client`.
    /// Applications that draw their own title bar anyway (Firefox) still ask
    /// for CSD, which [`Self::decoration`] should keep honoring.
    pub fn kde_default_decoration(
        &self,
        f: impl Fn(&WindowDecorationClientSnapshot) -> WindowDecorationModeSnapshot + 'static,
    ) {
        with_registry(|registry| registry.kde_default_decoration = Some(Rc::new(f)));
    }

    /// Known windows, oldest first.
    pub fn list(&self) -> Vec<Window> {
        runtime::all_windows()
            .iter()
            .map(|entry| entry.handle)
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Window> {
        runtime::window_entry(id).map(|entry| entry.handle)
    }

    pub fn focused(&self) -> Option<Window> {
        runtime::all_windows()
            .into_iter()
            .find(|entry| entry.signals.is_focused.get_untracked())
            .map(|entry| entry.handle)
    }
}

/// `COMPOSITOR.effect`.
pub struct EffectController;

impl EffectController {
    /// `effect.background_effect`: drawn behind the regions clients ask for
    /// through `ext-background-effect-v1` (not a full-screen backdrop).
    /// Uniforms may be signals; the compositor follows them.
    pub fn background(&self, effect: Effect) {
        self.background_with(move || Some(effect.clone()));
    }

    /// `effect.background_effect = computed(() => ...)`: re-run when a
    /// signal it reads changes; `None` turns the effect off.
    pub fn background_with(&self, f: impl Fn() -> Option<Effect> + 'static) {
        with_registry(|registry| registry.background_effect = Some(Rc::new(f)));
    }

    /// `effect.overlay(output, { effect, ... })`: draw an effect over a whole
    /// output; see [`crate::overlay`].
    pub fn overlay(&self, output: &str, overlay: Overlay) -> Result<OverlayHandle, String> {
        crate::overlay::create(output, overlay)
    }

    /// `effect.layer = (layer) => ...`.
    pub fn layer(&self, f: impl Fn(&WaylandLayerSnapshot) -> SurfaceEffects + 'static) {
        with_registry(|registry| registry.layer_effect = Some(Rc::new(f)));
        runtime::mark_layer_effects_dirty();
    }

    /// `effect.popup = (popup) => ...`.
    pub fn popup(&self, f: impl Fn(&WaylandPopupSnapshot) -> SurfaceEffects + 'static) {
        with_registry(|registry| registry.popup_effect = Some(Rc::new(f)));
        runtime::mark_layer_effects_dirty();
    }

    /// `effect.window = (window) => ...`: effects around client surfaces.
    pub fn window(&self, f: impl Fn(Window) -> SurfaceEffects + 'static) {
        with_registry(|registry| registry.window_effect = Some(Rc::new(f)));
    }
}

/// The surface a rendering policy is asked about.
#[derive(Clone, Copy)]
pub enum SurfaceRef<'a> {
    Toplevel(Window),
    Popup {
        popup: &'a WaylandPopupSnapshot,
        parent_kind: PopupParentKindSnapshot,
    },
}

/// `COMPOSITOR.rendering`.
pub struct RenderingController;

impl RenderingController {
    /// `rendering.surfacePolicy`: e.g. ignore a lying opaque region.
    pub fn surface_policy(&self, f: impl Fn(SurfaceRef<'_>) -> Option<SurfacePolicy> + 'static) {
        with_registry(|registry| registry.surface_policy = Some(Rc::new(f)));
    }

    /// `rendering.framePacing = "throughput"`: the frame pacing of every
    /// output.
    pub fn frame_pacing(&self, pacing: FramePacing) {
        self.frame_pacing_with(move |_| pacing);
    }

    /// `rendering.framePacing = (output) => ...`: per output, re-read at the
    /// end of every turn.
    pub fn frame_pacing_with(&self, f: impl Fn(&WaylandOutputSnapshot) -> FramePacing + 'static) {
        with_registry(|registry| registry.frame_pacing = Some(Rc::new(f)));
    }

    /// `rendering.composition = (output) => ...`: how each output is put
    /// together; see [`crate::output_composition`]. Re-run only when signals
    /// it reads (or the output) change.
    pub fn composition(&self, f: impl Fn(&WaylandOutputSnapshot) -> OutputStack + 'static) {
        with_registry(|registry| registry.output_composition = Some(Rc::new(f)));
    }
}

/// Exact window/layer runtime ids drawn behind a transparent lock surface.
pub use shojiwm_lib::backend::lock_scene::BackgroundSelection as LockBackground;

/// `COMPOSITOR.session`. Starting locked is [`crate::ConfigBuilder::start_locked`].
pub struct SessionController;

impl SessionController {
    /// `session.configureLockBackground({ windowIds, layerIds })`: draw these
    /// roots ([`Window::id`], [`WaylandLayerSnapshot::id`]) behind a
    /// transparent lock surface; an empty selection (the default) clears it.
    /// Only their client surface trees are drawn, and input still reaches only
    /// the locker. Ends with the config. Returns whether the session is
    /// locked; never locks or unlocks it.
    pub fn configure_lock_background(&self, background: LockBackground) -> Result<bool, String> {
        crate::overlay::configure_lock_background(background)
    }

    /// Whether the session is locked now. A key binding registered `locked`
    /// reads it to tell which of the two states fired it.
    pub fn is_locked(&self) -> bool {
        shojiwm_lib::backend::lock_scene::is_locked()
    }
}

/// `COMPOSITOR.debug`.
pub struct DebugController;

impl DebugController {
    pub fn set_fps_counter(&self, enabled: bool) {
        with_registry(|registry| {
            registry.debug.fps_counter = enabled;
            registry.pending.debug = true;
        });
    }

    pub fn enable_profile(&self, enabled: bool) {
        with_registry(|registry| {
            registry.debug.profile = enabled;
            registry.pending.debug = true;
        });
    }

    /// Tint the regions each output repaints, for spotting needless damage. Off,
    /// it costs nothing.
    pub fn set_damage_blink(&self, enabled: bool) {
        with_registry(|registry| {
            registry.debug.damage_blink = enabled;
            registry.pending.debug = true;
        });
    }
}

/// `COMPOSITOR.event`.
pub struct EventController;

macro_rules! listeners {
    ($($(#[$doc:meta])* $method:ident => $field:ident: $($arg:ty),*;)*) => {
        impl EventController {
            $(
                $(#[$doc])*
                pub fn $method(&self, listener: impl Fn($($arg),*) + 'static) {
                    with_registry(|registry| registry.listeners.$field.push(Rc::new(listener)));
                }
            )*
        }
    };
}

listeners! {
    /// A window appeared (before its first evaluation).
    on_open => open: Window;
    /// Before the first configure, so the config can pick the initial size.
    on_initial_configure => initial_configure: Window;
    /// The client committed its first buffer.
    on_first_commit => first_commit: Window;
    /// The window is gone.
    on_close => close: Window;
    /// The window started closing; set a close animation here.
    on_start_close => start_close: Window;
    on_focus => focus: Window, bool;
    on_window_resize => window_resize: Window, &WindowResizeEventSnapshot;
    on_window_move => window_move: Window, &WindowMoveEventSnapshot;
    /// Registering one replaces the compositor's default handling.
    on_window_maximize_request => maximize_request: Window, &WindowMaximizeRequestEventSnapshot;
    on_window_minimize_request => minimize_request: Window, &WindowMinimizeRequestEventSnapshot;
    on_window_fullscreen_request => fullscreen_request: Window, &WindowFullscreenRequestEventSnapshot;
    on_window_activate_request => activate_request: Window, &WindowActivateRequestEventSnapshot;
    on_output_change => output_change: &OutputChangeEvent;
    on_input_device_change => input_change: &InputChangeEvent;
    on_keyboard_layout_change => keyboard_layout: &KeyboardLayoutSnapshot;
    /// Caps Lock or Num Lock was switched on or off.
    on_keyboard_locks_change => keyboard_locks: &KeyboardLocksSnapshot;
    /// The laptop lid was closed or opened.
    on_lid_switch => lid_switch: &LidSwitchSnapshot;
    /// The keyboard moved to another window, or to none of them (to a
    /// layer surface, the lock screen or nothing), or the window it is meant
    /// for is another.
    on_keyboard_focus_change => keyboard_focus: &KeyboardFocusSnapshot;
    on_create_layer => create_layer: &WaylandLayerSnapshot;
    on_update_layer => update_layer: &WaylandLayerSnapshot;
    on_destroy_layer => destroy_layer: &WaylandLayerSnapshot;
    /// The pointer entered, left or pushed against a region from
    /// [`PointerController::define_region`].
    on_pointer_region => pointer_region: &PointerRegionEventSnapshot;
}

impl EventController {
    /// Pointer motion, answered before the compositor moves on. Fires at most about once
    /// per display refresh: faster motion arrives as one event with the latest position
    /// and the combined delta.
    pub fn on_pointer_move(&self, listener: impl Fn(&PointerMoveEventSnapshot) + 'static) {
        add_filtered(|listeners| listeners.pointer_move.push(Rc::new(listener)));
    }

    /// Pointer motion delivered without blocking the compositor.
    pub fn on_pointer_move_async(&self, listener: impl Fn(&PointerMoveEventSnapshot) + 'static) {
        add_filtered(|listeners| listeners.pointer_move_async.push(Rc::new(listener)));
    }

    pub fn on_gesture_swipe(&self, listener: impl Fn(&GestureSwipeEventSnapshot) + 'static) {
        add_filtered(|listeners| listeners.gesture_swipe.push(Rc::new(listener)));
    }

    pub fn on_gesture_swipe_async(&self, listener: impl Fn(&GestureSwipeEventSnapshot) + 'static) {
        add_filtered(|listeners| listeners.gesture_swipe_async.push(Rc::new(listener)));
    }

    /// Touchpad pinches (begin, update, end or cancel), answered before the
    /// compositor moves on. The client under the pointer gets them too, unless
    /// a listener calls [`GesturePinchEvent::consume`]. One that begins under
    /// an input grab goes to the grab instead.
    pub fn on_gesture_pinch(&self, listener: impl Fn(&GesturePinchEvent) + 'static) {
        add_filtered(|listeners| listeners.gesture_pinch.push(Rc::new(listener)));
    }

    /// Touchpad pinches (begin, update, end or cancel), after the fact: too
    /// late to keep them from the client.
    pub fn on_gesture_pinch_async(&self, listener: impl Fn(&GesturePinchEventSnapshot) + 'static) {
        add_filtered(|listeners| listeners.gesture_pinch_async.push(Rc::new(listener)));
    }
}

/// Register a listener the compositor has to be told to deliver.
fn add_filtered(register: impl FnOnce(&mut Listeners)) {
    with_registry(|registry| {
        register(&mut registry.listeners);
        registry.pending.event_filter = true;
    });
}

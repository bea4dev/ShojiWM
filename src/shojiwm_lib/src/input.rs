use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, DeviceCapability, Event,
            GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent, GestureSwipeUpdateEvent,
            InputBackend, InputEvent, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent,
            PointerButtonEvent, PointerMotionEvent, ProximityState, Switch, SwitchState,
            SwitchToggleEvent, TabletToolButtonEvent, TabletToolCapabilities, TabletToolDescriptor,
            TabletToolEvent, TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState,
        },
        session::Session,
    },
    desktop::{PopupManager, Window, WindowSurfaceType, find_popup_root_surface},
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{
            AxisFrame, ButtonEvent, ClickGrab, CursorIcon, GrabStartData as PointerGrabStartData,
            MotionEvent, RelativeMotionEvent,
        },
        tablet::{
            TabletDescriptor, TabletSeatTrait,
            tool::{
                AxisFrame as TabletAxisFrame, ButtonEvent as TabletButtonEvent,
                DownEvent as TabletDownEvent, MotionEvent as TabletMotionEvent,
                ProximityInEvent as TabletProximityInEvent,
                ProximityOutEvent as TabletProximityOutEvent, TabletToolHandle,
                UpEvent as TabletUpEvent,
            },
        },
    },
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial},
    wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint},
};
use std::time::Instant;
use tracing::{debug, info, warn};

use crate::{
    backend::visual::{inverse_transform_point, transformed_rect, transformed_root_rect},
    grabs::{
        move_grab::MoveSurfaceGrab,
        resize_grab::{ResizeEdge, ResizeSurfaceGrab},
    },
    runtime_input_grab::{
        InputGrabEventSnapshot, InputGrabStateSnapshot, RuntimeInputGrabState,
        RuntimeInputGrabUpdate,
    },
    runtime_key_binding::BuiltinShortcut,
    ssd::{
        DecorationHitTestResult, DecorationInteractionKind, GestureSwipeEventSnapshot,
        GestureSwipePhaseSnapshot, LogicalPoint, PointerModifierStateSnapshot,
        PointerMoveEventSnapshot, PointerMovePointSnapshot, ResizeEdges, RuntimeWindowAction,
        WindowAction, WindowMoveSourceSnapshot, WindowResizeSourceSnapshot,
    },
    state::{ShojiWM, TrackedDecorationInteractionTarget},
};

/// What a pen's stroke began on. It keeps both until the tip lifts, as a
/// held mouse button keeps the pointer on its window.
pub(crate) struct TabletStroke {
    output: Option<Output>,
    /// `None` over no client, and once the client lost the stroke.
    surface: Option<(WlSurface, Point<f64, Logical>)>,
    /// Who was told that the left button is down, and waits for its release.
    press: Option<TipPress>,
}

/// What the tip's landing pressed, and waits for its lifting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TipPress {
    /// Only the tool's own down, to a client that takes tablet input.
    Tablet,
    /// The pointer's left button, through the mouse's button path.
    Pointer,
    /// A drag the client started with the tip, on the pointer's grab.
    Drag,
    /// The config, by its input grab of this id.
    Config(u64),
}

const BTN_LEFT: u32 = 0x110;
/// The device the left button a pen's tip stands in for is pressed on, for the
/// presses a binding consumes.
const TABLET_TIP_DEVICE_ID: &str = "tablet-tool-tip";

/// A `repeat` key binding whose key is held down.
pub struct KeyBindingRepeat {
    keycode: Keycode,
    timer: smithay::reexports::calloop::RegistrationToken,
}

enum KeyboardAction {
    Forward,
    Quit,
    ReloadConfig,
    RuntimeKeyBinding(String),
    LogMarker(u8),
    ChangeVt(i32),
    /// Escape closes the most recent `Auto` SSD popup.
    DismissPopup,
}

/// The VT `Ctrl+Alt+F<n>` switches to, if this key is one of them.
fn vt_switch_target(
    modifiers: &smithay::input::keyboard::ModifiersState,
    handle: &smithay::input::keyboard::KeysymHandle<'_>,
) -> Option<i32> {
    if !modifiers.ctrl || !modifiers.alt || modifiers.shift || modifiers.logo {
        return None;
    }
    match handle.raw_latin_sym_or_raw_current_sym()?.raw() {
        keysyms::KEY_F1 => Some(1),
        keysyms::KEY_F2 => Some(2),
        keysyms::KEY_F3 => Some(3),
        keysyms::KEY_F4 => Some(4),
        keysyms::KEY_F5 => Some(5),
        keysyms::KEY_F6 => Some(6),
        keysyms::KEY_F7 => Some(7),
        keysyms::KEY_F8 => Some(8),
        keysyms::KEY_F9 => Some(9),
        keysyms::KEY_F10 => Some(10),
        keysyms::KEY_F11 => Some(11),
        keysyms::KEY_F12 => Some(12),
        _ => None,
    }
}

fn compositor_pointer_grab_start_data(
    focus: Option<(WlSurface, Point<f64, Logical>)>,
    button: u32,
    location: Point<f64, Logical>,
) -> PointerGrabStartData<ShojiWM> {
    PointerGrabStartData {
        focus,
        button,
        location,
    }
}

fn layer_focus_debug_enabled() -> bool {
    crate::env_flag!("SHOJI_LAYER_FOCUS_DEBUG")
}

fn pointer_button_debug_enabled() -> bool {
    crate::env_flag!("SHOJI_POINTER_BUTTON_DEBUG")
}

const POINTER_TRAILING_EDGE_INSET: f64 = 0.5;

/// Keep a motion that starts inside `area` from leaving it. A motion that
/// starts outside (the window just appeared under the pointer) is left alone.
fn confine_motion_to_area(
    previous: Point<f64, Logical>,
    pos: Point<f64, Logical>,
    area: crate::ssd::LogicalRect,
) -> Point<f64, Logical> {
    let (left, top) = (f64::from(area.x), f64::from(area.y));
    let right = left + f64::from(area.width) - POINTER_TRAILING_EDGE_INSET;
    let bottom = top + f64::from(area.height) - POINTER_TRAILING_EDGE_INSET;
    let inside = |point: Point<f64, Logical>| {
        (left..=right).contains(&point.x) && (top..=bottom).contains(&point.y)
    };
    if right < left || bottom < top || !inside(previous) {
        return pos;
    }
    Point::from((pos.x.clamp(left, right), pos.y.clamp(top, bottom)))
}

/// Projects a logical pointer position onto the union of all output rectangles.
///
/// The half-pixel inset keeps the projected point strictly inside a trailing
/// edge while still flooring to its final logical pixel. Pointer hit tests use
/// `to_i32_floor()` for the corresponding containment rule.
/// Gate for the pointer input-to-photon latency diagnostic.
pub fn latency_trace_enabled() -> bool {
    crate::env_flag!("SHOJI_LATENCY_TRACE")
}

fn constrain_pointer_location_to_outputs(
    location: Point<f64, Logical>,
    output_geometries: impl IntoIterator<Item = Rectangle<i32, Logical>>,
) -> Option<Point<f64, Logical>> {
    let mut nearest = None;

    for geometry in output_geometries {
        if geometry.contains(location.to_i32_floor()) {
            return Some(location);
        }

        let min_x = geometry.loc.x as f64;
        let min_y = geometry.loc.y as f64;
        let max_x = (geometry.loc.x + geometry.size.w) as f64 - POINTER_TRAILING_EDGE_INSET;
        let max_y = (geometry.loc.y + geometry.size.h) as f64 - POINTER_TRAILING_EDGE_INSET;
        let candidate = Point::from((
            location.x.clamp(min_x, max_x),
            location.y.clamp(min_y, max_y),
        ));
        let delta = location - candidate;
        let distance_squared = delta.x * delta.x + delta.y * delta.y;

        if nearest
            .as_ref()
            .is_none_or(|(_, nearest_distance)| distance_squared < *nearest_distance)
        {
            nearest = Some((candidate, distance_squared));
        }
    }

    nearest.map(|(location, _)| location)
}

/// Classify a raw keysym as a modifier key (for modifier-tap detection),
/// independent of the left/right physical key.
fn modifier_class_of_keysym(keysym: u32) -> Option<crate::runtime_key_binding::ModifierClass> {
    use crate::runtime_key_binding::ModifierClass;
    match keysym {
        keysyms::KEY_Super_L | keysyms::KEY_Super_R | keysyms::KEY_Meta_L => {
            Some(ModifierClass::Logo)
        }
        keysyms::KEY_Control_L | keysyms::KEY_Control_R => Some(ModifierClass::Ctrl),
        keysyms::KEY_Alt_L | keysyms::KEY_Alt_R => Some(ModifierClass::Alt),
        keysyms::KEY_Shift_L | keysyms::KEY_Shift_R => Some(ModifierClass::Shift),
        _ => None,
    }
}

impl ShojiWM {
    /// Record the keyboard's modifier state and queue the `transparent`
    /// release bindings of every modifier it lets go of, whatever changed it:
    /// a key release, a virtual keyboard's `modifiers` request, or a keymap
    /// switch. Not while the session is locked or an input grab takes the
    /// keyboard, nor while the focused client inhibits shortcuts unless the
    /// binding is `inhibited`, like every other binding.
    pub(crate) fn set_keyboard_modifiers(
        &mut self,
        modifiers: smithay::input::keyboard::ModifiersState,
    ) {
        use crate::runtime_key_binding::ModifierClass;
        let previous = std::mem::replace(&mut self.current_keyboard_modifiers, modifiers);
        if self.session_lock_active || self.runtime_input_grab.is_some() {
            return;
        }
        let shortcuts_inhibited = self.keyboard_shortcuts_inhibited();
        for (class, was_down, is_down) in [
            (ModifierClass::Ctrl, previous.ctrl, modifiers.ctrl),
            (ModifierClass::Alt, previous.alt, modifiers.alt),
            (ModifierClass::Shift, previous.shift, modifiers.shift),
            (ModifierClass::Logo, previous.logo, modifiers.logo),
        ] {
            if !was_down || is_down {
                continue;
            }
            for binding in &self.runtime_key_bindings {
                if binding.transparent
                    && (binding.inhibited || !shortcuts_inhibited)
                    && binding.shortcut.modifier_class() == Some(class)
                {
                    self.pending_tap_binding_ids.push(binding.id.clone());
                }
            }
        }
    }

    /// Whether the surface with keyboard focus holds an active
    /// `zwp_keyboard_shortcuts_inhibitor_v1`: its keys then reach it instead
    /// of firing the compositor's key bindings.
    pub(crate) fn keyboard_shortcuts_inhibited(&self) -> bool {
        use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
        self.seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|surface| self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface))
            .is_some_and(|inhibitor| inhibitor.is_active())
    }

    /// Run the modifier bindings queued by key input or a modifier change.
    pub(crate) fn run_pending_modifier_bindings(&mut self) {
        for id in std::mem::take(&mut self.pending_tap_binding_ids) {
            self.run_runtime_key_binding(&id, false);
        }
    }

    /// What the keyboard filter answers for a binding its key matched: the
    /// key is taken for it, or left to the client with the binding kept for
    /// [`Self::take_non_consuming_key_binding`].
    fn key_binding_filter_result(
        &mut self,
        binding: &crate::runtime_key_binding::CompiledRuntimeKeyBinding,
    ) -> FilterResult<KeyboardAction> {
        if binding.non_consuming {
            self.non_consuming_key_binding_id = Some(binding.id.clone());
            FilterResult::Forward
        } else {
            FilterResult::Intercept(KeyboardAction::RuntimeKeyBinding(binding.id.clone()))
        }
    }

    /// The binding to run for a key the filter forwarded.
    fn take_non_consuming_key_binding(&mut self) -> Option<KeyboardAction> {
        self.non_consuming_key_binding_id
            .take()
            .map(KeyboardAction::RuntimeKeyBinding)
    }
}

fn unfocused_popup_focus_debug_enabled() -> bool {
    std::env::var_os("SHOJI_UNFOCUSED_POPUP_FOCUS_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn stack_hit_debug_enabled() -> bool {
    std::env::var_os("SHOJI_STACK_HIT_DEBUG").is_some_and(|value| value != "0" && !value.is_empty())
}

impl ShojiWM {
    /// Maps a libinput relative delta into the coordinate space configured for
    /// the device.
    ///
    /// libinput's unit is scale-independent; interpreting one unit as one
    /// logical pixel is our convention, and under fractional scaling it makes
    /// the smallest expressible movement land between physical pixels (one
    /// unit at scale 1.5 covers 1.5 of them). Because the cursor is drawn on
    /// whole physical pixels, rounding then splits a steady movement into an
    /// uneven 2,1,2,1 pattern. Dividing by the scale of the output under the
    /// pointer makes one unit exactly one physical pixel, so every step is the
    /// same size.
    ///
    /// The scale is taken from the output the pointer currently sits on, which
    /// keeps one unit equal to one physical pixel on every output even when
    /// they differ — at the cost of the pointer covering less of the screen
    /// per hand movement on the more densely scaled one. That is inherent to
    /// working in physical pixels and is what Windows does too.
    /// Latency diagnostic (`SHOJI_LATENCY_TRACE=1`): mark that a pointer input is now
    /// waiting to be shown, so the render/flip path can report how long it took
    /// to reach the screen.
    ///
    /// Keeps only the oldest pending input. A frame carries every input that
    /// arrived before it, so the oldest is the one that measures the whole
    /// path; overwriting it with newer ones would report only the last-moment
    /// input and hide the wait.
    fn note_pointer_input_for_latency(&mut self, event_time_usec: u64) {
        if !latency_trace_enabled() {
            return;
        }
        if self.pending_pointer_input.is_some() {
            return;
        }
        self.pending_pointer_input = Some(crate::state::PendingPointerInput {
            event_time: std::time::Duration::from_micros(event_time_usec),
            handled_at: std::time::Duration::from(self.clock.now()),
        });
    }

    /// Redraw request for pointer motion: prefer the cursor-plane fast path
    /// over a full render. The flag is resolved after dispatch in the tty
    /// backend loop; anything else that damaged the frame during this
    /// dispatch sets `needs_redraw`, which supersedes the fast path there.
    fn request_redraw_for_pointer_motion(&mut self) {
        self.last_pointer_motion_at = Some(std::time::Instant::now());
        self.sync_drag_state();
        self.update_cursor_capture_sessions();
        // A drag view following the pointer is drawn with the scene, not on
        // the cursor plane: moving it takes a full frame.
        if self.dnd.has_pointer_anchored_views() {
            self.schedule_redraw();
        }
        if crate::backend::tty::cursor_fast_path_enabled()
            && self.tty_session_active
            && !self.tty_backends.is_empty()
        {
            self.cursor_fast_move_pending = true;
        } else {
            self.schedule_redraw();
        }
    }

    fn pointer_motion_delta<D: smithay::backend::input::Device>(
        &self,
        device: &D,
        delta: Point<f64, Logical>,
        position: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        use crate::runtime_input::RuntimeInputMotionSpace;

        let motion_space = crate::runtime_input::motion_space_for_backend_device(
            &self.runtime_input_config,
            &self.runtime_input_devices,
            device,
        );
        if matches!(motion_space, RuntimeInputMotionSpace::Logical) {
            return delta;
        }

        // Fall back to leaving the delta alone when the pointer is not over any
        // output: there is no meaningful scale to divide by, and guessing one
        // would silently change the pointer speed.
        let Some(scale) = self
            .space
            .outputs()
            .find(|output| {
                self.space
                    .output_geometry(output)
                    .is_some_and(|geometry| geometry.to_f64().contains(position))
            })
            .map(|output| output.current_scale().fractional_scale())
            .filter(|scale| scale.is_finite() && *scale > 0.0)
        else {
            return delta;
        };

        Point::from((delta.x / scale, delta.y / scale))
    }

    fn input_event_counts_as_idle_activity<I: InputBackend>(event: &InputEvent<I>) -> bool {
        !matches!(
            event,
            InputEvent::DeviceAdded { .. }
                | InputEvent::DeviceRemoved { .. }
                | InputEvent::Special(_)
        )
    }

    /// Input that switches back on the outputs powered off with `wake_on_input`. Releases are
    /// left out: the key binding that switched the outputs off would otherwise switch them
    /// straight back on when its keys are let go.
    fn input_event_wakes_outputs<I: InputBackend>(event: &InputEvent<I>) -> bool {
        match event {
            InputEvent::Keyboard { event } => event.state() == KeyState::Pressed,
            InputEvent::PointerButton { event } => event.state() == ButtonState::Pressed,
            InputEvent::PointerMotion { .. }
            | InputEvent::PointerMotionAbsolute { .. }
            | InputEvent::PointerAxis { .. }
            | InputEvent::TouchDown { .. }
            | InputEvent::GestureSwipeBegin { .. }
            | InputEvent::GesturePinchBegin { .. }
            | InputEvent::GestureHoldBegin { .. }
            | InputEvent::TabletToolProximity { .. }
            | InputEvent::TabletToolTip { .. }
            | InputEvent::TabletToolButton { .. } => true,
            _ => false,
        }
    }

    fn notify_idle_activity(&mut self) {
        self.refresh_idle_inhibit_state();
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);
    }

    fn forward_locked_keyboard_event<I: InputBackend>(
        &mut self,
        event: &I::KeyboardKeyEvent,
        serial: Serial,
    ) {
        let pressed = event.state() == KeyState::Pressed;
        let phase = if pressed {
            crate::runtime_key_binding::RuntimeKeyBindingPhase::Press
        } else {
            crate::runtime_key_binding::RuntimeKeyBindingPhase::Release
        };
        let locked_bindings = self
            .runtime_key_bindings
            .iter()
            .filter(|binding| binding.locked)
            .cloned()
            .collect::<Vec<_>>();
        let action = self.seat.get_keyboard().unwrap().input(
            self,
            event.key_code(),
            event.state(),
            serial,
            Event::time_msec(event),
            |data, modifiers, handle| {
                data.current_keyboard_modifiers = *modifiers;
                // VT switching stays available: it shows another VT, not the
                // session, and it is the way out when the locker never shows
                // up (e.g. a session started locked whose locker failed).
                if let Some(vt) = vt_switch_target(modifiers, &handle).filter(|_| pressed) {
                    return FilterResult::Intercept(KeyboardAction::ChangeVt(vt));
                }
                let keycode = data.bind_keycode(&handle);
                match locked_bindings
                    .iter()
                    .find(|binding| binding.matches(phase, modifiers, &handle, keycode))
                {
                    Some(binding) => data.key_binding_filter_result(binding),
                    None => FilterResult::Forward,
                }
            },
        );
        let action = self.take_non_consuming_key_binding().or(action);
        match action {
            Some(KeyboardAction::ChangeVt(vt)) => self.change_vt(vt),
            Some(KeyboardAction::RuntimeKeyBinding(binding_id)) => {
                self.run_runtime_key_binding(&binding_id, false);
                if pressed {
                    self.start_key_binding_repeat(event.key_code(), &binding_id);
                }
            }
            _ => {}
        }
        let _ = self.display_handle.flush_clients();
    }

    /// Stop repeating a held binding: another key went down, its own key
    /// came up, or the session went away.
    pub fn stop_key_binding_repeat(&mut self) {
        if let Some(repeat) = self.key_binding_repeat.take() {
            self.loop_handle.remove(repeat.timer);
        }
    }

    fn stop_key_binding_repeat_for_key(&mut self, keycode: Keycode, state: KeyState) {
        let ends_repeat = match state {
            KeyState::Pressed => true,
            KeyState::Released => self
                .key_binding_repeat
                .as_ref()
                .is_some_and(|repeat| repeat.keycode == keycode),
        };
        if ends_repeat {
            self.stop_key_binding_repeat();
        }
    }

    /// After `binding_id` fired on the press of `keycode`, fire it again at
    /// the keyboard's repeat delay and rate while the key stays down, if the
    /// binding asked for that.
    fn start_key_binding_repeat(&mut self, keycode: Keycode, binding_id: &str) {
        self.stop_key_binding_repeat();
        if !self
            .runtime_key_bindings
            .iter()
            .any(|binding| binding.id == binding_id && binding.repeat)
        {
            return;
        }
        let (rate, delay) = self.keyboard_repeat_info;
        if rate <= 0 {
            return;
        }
        let interval = std::time::Duration::from_secs_f64(1.0 / f64::from(rate));
        let timer = smithay::reexports::calloop::timer::Timer::from_duration(
            std::time::Duration::from_millis(u64::from(delay.max(0).unsigned_abs())),
        );
        let id = binding_id.to_string();
        let inserted = self.loop_handle.insert_source(timer, move |_, _, state| {
            let held = state
                .seat
                .get_keyboard()
                .is_some_and(|keyboard| keyboard.pressed_keys().contains(&keycode));
            let inhibited = state.keyboard_shortcuts_inhibited();
            let allowed = state.runtime_key_bindings.iter().any(|binding| {
                binding.id == id
                    && binding.repeat
                    && (binding.locked || !state.session_lock_active)
                    && (binding.inhibited || !inhibited)
            });
            if !held || !allowed {
                state.key_binding_repeat = None;
                return smithay::reexports::calloop::timer::TimeoutAction::Drop;
            }
            state.run_runtime_key_binding(&id, true);
            smithay::reexports::calloop::timer::TimeoutAction::ToDuration(interval)
        });
        match inserted {
            Ok(timer) => self.key_binding_repeat = Some(KeyBindingRepeat { keycode, timer }),
            Err(error) => warn!(?error, binding_id, "failed to start key binding repeat"),
        }
    }

    fn change_vt(&mut self, vt: i32) {
        if let Some(ref mut session) = self.tty_session {
            if let Err(err) = session.change_vt(vt) {
                warn!(?err, vt, "failed to change VT");
            }
        } else {
            debug!(vt, "ignoring VT change req (no tty  session)")
        }
    }

    fn forward_locked_pointer_motion(
        &mut self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
        serial: Serial,
        time: u32,
    ) {
        let pointer = self.seat.get_pointer().unwrap();
        self.pointer_contents = self.pointer_contents_at(pos);
        let focus = self.pointer_focus_for(self.pointer_contents.surface.clone());
        pointer.motion(
            self,
            focus,
            &MotionEvent {
                location: pos,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.record_cursor_position(pos);
        self.update_cursor_capture_sessions();
        self.schedule_redraw();
    }

    fn forward_locked_pointer_button(
        &mut self,
        button: u32,
        state: ButtonState,
        serial: Serial,
        time: u32,
    ) {
        let pointer = self.seat.get_pointer().unwrap();
        self.pointer_contents = self.pointer_contents_at(pointer.current_location());
        pointer.motion(
            self,
            self.pointer_contents.surface.clone(),
            &MotionEvent {
                location: pointer.current_location(),
                serial,
                time,
            },
        );
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.focus_session_lock_surface(serial);
        let _ = self.display_handle.flush_clients();
        self.schedule_redraw();
    }

    /// Invoke a runtime key binding handler by id and apply the resulting
    /// runtime config/state changes. Shared by the normal (intercepted) key
    /// path and the modifier-tap (forwarded) path. `repeat` when it runs
    /// again because the binding's key is held.
    fn run_runtime_key_binding(&mut self, binding_id: &str, repeat: bool) {
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        self.sync_runtime_display_state();
        crate::runtime_key_binding::set_repeat(repeat);
        let invocation = self.config_runtime.invoke_key_binding(binding_id, now_ms);
        crate::runtime_key_binding::set_repeat(false);
        match invocation {
            Ok(invocation) => {
                self.drain_runtime_host_messages();
                if invocation.dirty {
                    self.runtime_poll_dirty = true;
                    self.mark_runtime_dirty_windows(
                        invocation.dirty_window_ids,
                        invocation.dirty_managed_window_ids,
                        &invocation.dirty_window_node_ids,
                    );
                    self.request_tty_maintenance("runtime-key-binding-dirty");
                    self.schedule_redraw();
                }
                if !invocation.actions.is_empty() {
                    self.request_tty_maintenance("runtime-key-binding-actions");
                    self.apply_runtime_window_actions(invocation.actions);
                    self.schedule_redraw();
                }
                self.runtime_scheduler_enabled = invocation.next_poll_in_ms.is_some();
                if invocation.next_poll_in_ms == Some(0) {
                    self.request_tty_maintenance("runtime-key-binding-animation");
                    self.schedule_redraw();
                }
            }
            Err(error) => {
                tracing::warn!(?error, binding_id, "failed to invoke runtime key binding");
                self.config_error_report =
                    Some(crate::config_error::ConfigErrorReport::runtime(error));
                self.schedule_redraw();
            }
        }
    }

    pub(crate) fn dispatch_pointer_move_events(
        &mut self,
        previous_pos: smithay::utils::Point<f64, smithay::utils::Logical>,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
        time_msec: u32,
    ) {
        if !self.runtime_pointer_move_enabled && !self.runtime_pointer_move_async_enabled {
            return;
        }

        let output_name = self.output_at_point(pos).map(|output| output.name());
        let delta = pos - previous_pos;
        let event = PointerMoveEventSnapshot {
            position: PointerMovePointSnapshot { x: pos.x, y: pos.y },
            delta: PointerMovePointSnapshot {
                x: delta.x,
                y: delta.y,
            },
            target: self.pointer_hit_target_snapshot(pos),
            output_name,
            modifiers: PointerModifierStateSnapshot {
                logo: self.current_keyboard_modifiers.logo,
                alt: self.current_keyboard_modifiers.alt,
                ctrl: self.current_keyboard_modifiers.ctrl,
                shift: self.current_keyboard_modifiers.shift,
            },
            timestamp: u64::from(time_msec),
        };
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        if self.runtime_pointer_move_enabled {
            match self.config_runtime.pointer_move(&event, now_ms) {
                Ok(invocation) => self.handle_runtime_pointer_move_invocation(invocation),
                Err(error) => {
                    tracing::warn!(?error, "runtime pointer move event failed");
                }
            }
        }
        if self.runtime_pointer_move_async_enabled {
            self.config_runtime.pointer_move_async(event, now_ms);
        }
    }

    /// Keep `COMPOSITOR.cursor.getPosition` at where the cursor is. For every
    /// motion, also the ones the config hears nothing else about.
    fn record_cursor_position(&self, pos: Point<f64, Logical>) {
        self.config_runtime
            .host()
            .set_cursor_position(crate::cursor::CursorPositionSnapshot {
                x: pos.x,
                y: pos.y,
                output_name: self.output_at_point(pos).map(|output| output.name()),
            });
    }

    /// Report `defineRegion` transitions caused by this motion. `push` is the
    /// part of the motion the output layout clamp discarded.
    fn update_pointer_regions(
        &mut self,
        pos: Point<f64, Logical>,
        push: Point<f64, Logical>,
        time_msec: u32,
    ) {
        use crate::runtime_pointer_region::{
            PointerRegionEventSnapshot, PointerRegionMotion, PointerRegionOutput,
        };

        self.record_cursor_position(pos);
        if self.pointer_regions.is_empty() {
            return;
        }
        let outputs: Vec<PointerRegionOutput> = self
            .space
            .outputs()
            .filter_map(|output| {
                Some(PointerRegionOutput {
                    name: output.name(),
                    geometry: self.space.output_geometry(output)?,
                    fullscreen: self.output_has_topmost_fullscreen_window(output),
                })
            })
            .collect();
        let button_held = self
            .seat
            .get_pointer()
            .is_some_and(|pointer| pointer.is_grabbed());
        let transitions = self.pointer_regions.update(
            &outputs,
            PointerRegionMotion {
                position: pos,
                push,
                button_held,
            },
        );
        if transitions.is_empty() {
            return;
        }
        // The config hears about the motion before the region it led into.
        self.flush_pointer_dispatch();
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        for transition in transitions {
            let event = PointerRegionEventSnapshot {
                id: transition.id,
                phase: transition.phase,
                output_name: transition.output_name,
                position: PointerMovePointSnapshot { x: pos.x, y: pos.y },
                modifiers: self.input_grab_modifiers(),
                timestamp: u64::from(time_msec),
            };
            match self.config_runtime.pointer_region(&event, now_ms) {
                Ok(invocation) => self.handle_runtime_pointer_move_invocation(invocation),
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        region = event.id,
                        "runtime pointer region event failed"
                    );
                }
            }
        }
    }

    /// Re-evaluate whether client pointer locks and confinements are ignored,
    /// after the setting or the held modifiers changed. Turning it on releases
    /// the active constraint (a oneshot one is gone for good, as when the
    /// pointer leaves the surface); turning it off lets the surface under the
    /// pointer take its persistent constraint back.
    pub(crate) fn refresh_app_lock_ignored(&mut self) {
        let ignored = self.app_lock_ignored_setting
            || self
                .app_lock_ignore_modifier
                .is_some_and(|modifier| modifier.held(&self.current_keyboard_modifiers));
        if ignored == self.app_lock_ignored {
            return;
        }
        self.app_lock_ignored = ignored;
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if ignored {
            if let Some((surface, _)) = self.pointer_contents.surface.clone() {
                let released = with_pointer_constraint(&surface, &pointer, |constraint| {
                    let Some(constraint) = constraint else {
                        return false;
                    };
                    if constraint.is_active() {
                        constraint.deactivate();
                    }
                    true
                });
                // A oneshot constraint is gone after `deactivate`; remember the
                // surface so its cursor stays overridden while the modifier is held.
                if released {
                    self.app_lock_released_surface = Some(surface);
                }
            }
        } else {
            self.app_lock_released_surface = None;
            self.activate_pointer_constraint_at(pointer.current_location());
        }
        self.update_decoration_cursor_icon(pointer.current_location());
    }

    /// The on-screen client area of the window under the pointer, when its
    /// config sets `confinePointer` and it has keyboard focus. Ignoring app
    /// locks releases it like a client's own confinement.
    ///
    /// A pointer grab other than a held button releases it too: a modifier
    /// resize could not drag the edge past where it is now, and a menu of the
    /// window could not be reached where it hangs outside the window.
    fn confine_pointer_window_area(&self) -> Option<crate::ssd::LogicalRect> {
        if self.app_lock_ignored {
            return None;
        }
        let grabbed = self
            .seat
            .get_pointer()
            .and_then(|pointer| pointer.with_grab(|_, grab| !grab.is::<ClickGrab<ShojiWM>>()));
        if grabbed == Some(true) {
            return None;
        }
        let (surface, _) = self.pointer_contents.surface.as_ref()?;
        let window = self.window_for_pointer_surface(surface)?;
        let decoration = self.window_decorations.get(&window)?;
        if !decoration.managed_window.confine_pointer {
            return None;
        }
        let focus = self.seat.get_keyboard()?.current_focus()?;
        if !ShojiWM::window_matches_root_surface(&window, &focus) {
            return None;
        }
        Some(transformed_rect(
            decoration.client_rect,
            decoration.layout.root.rect,
            decoration.visual_transform,
        ))
    }

    /// Whether the pointer is over a surface whose lock or confinement is
    /// being ignored right now.
    fn app_lock_released_under_pointer(&self, contents: &crate::state::PointerContents) -> bool {
        if !self.app_lock_ignored {
            return false;
        }
        let Some((surface, _)) = contents.surface.as_ref() else {
            return false;
        };
        if self.app_lock_released_surface.as_ref() == Some(surface) {
            return true;
        }
        self.seat.get_pointer().is_some_and(|pointer| {
            with_pointer_constraint(surface, &pointer, |constraint| constraint.is_some())
        })
    }

    /// `COMPOSITOR.cursor.setPosition`. Moves the cursor like an absolute
    /// motion would (focus, hover, pointer regions) without reporting it to
    /// `onPointerMove`. Ignored while a client holds the pointer locked or
    /// confined, while a button is held, and while the session is locked.
    pub(crate) fn set_cursor_position(
        &mut self,
        target: crate::cursor::RuntimeCursorPositionTarget,
    ) {
        use crate::cursor::RuntimeCursorPositionTarget;

        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let requested = match &target {
            RuntimeCursorPositionTarget::Global { x, y } => Point::from((*x, *y)),
            RuntimeCursorPositionTarget::Output {
                output,
                anchor,
                offset,
            } => {
                let Some(geometry) = self
                    .space
                    .outputs()
                    .find(|candidate| &candidate.name() == output)
                    .and_then(|output| self.space.output_geometry(output))
                else {
                    warn!(output, "cursor setPosition: unknown output");
                    return;
                };
                let geometry = geometry.to_f64();
                let (fx, fy) = anchor.fraction();
                let point: Point<f64, Logical> = Point::from((
                    geometry.loc.x + fx * geometry.size.w + offset.x,
                    geometry.loc.y + fy * geometry.size.h + offset.y,
                ));
                // Stay on the named output even past its edge.
                let max_x = geometry.loc.x + geometry.size.w - POINTER_TRAILING_EDGE_INSET;
                let max_y = geometry.loc.y + geometry.size.h - POINTER_TRAILING_EDGE_INSET;
                Point::from((
                    point.x.clamp(geometry.loc.x, max_x),
                    point.y.clamp(geometry.loc.y, max_y),
                ))
            }
        };
        if !requested.x.is_finite() || !requested.y.is_finite() {
            return;
        }
        let Some(pos) = constrain_pointer_location_to_outputs(
            requested,
            self.space
                .outputs()
                .filter_map(|output| self.space.output_geometry(output)),
        ) else {
            return;
        };
        if self.session_lock_active || pointer.is_grabbed() {
            return;
        }
        if let Some((surface, _)) = self.pointer_contents.surface.as_ref()
            && pointer.current_focus().as_ref() == Some(surface)
            && with_pointer_constraint(surface, &pointer, |constraint| {
                constraint.is_some_and(|constraint| constraint.is_active())
            })
        {
            return;
        }

        let time = std::time::Duration::from(self.clock.now()).as_millis() as u32;
        let serial = SERIAL_COUNTER.next_serial();
        if self.runtime_input_grab.is_some() {
            // The grab owns the pointer: move the cursor, focus nothing.
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: pos,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
            self.record_cursor_position(pos);
            self.request_redraw_for_pointer_motion();
            return;
        }

        self.pointer_contents = self.pointer_contents_at(pos);
        let under = self.pointer_contents.surface.clone();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.activate_pointer_constraint_at(pos);
        self.update_pointer_regions(pos, Point::default(), time);
        self.update_decoration_hover_target(pos);
        if !pointer.is_grabbed() {
            self.update_decoration_cursor_icon(pos);
        }
        self.request_redraw_for_pointer_motion();
    }

    fn pointer_hit_target_snapshot(
        &self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> crate::ssd::PointerHitTargetSnapshot {
        if let Some(layer) = self.pointer_contents.layer.as_ref() {
            return crate::ssd::PointerHitTargetSnapshot::Layer {
                layer_id: crate::ssd::layer_runtime_id(layer),
            };
        }

        let surface_window = self
            .pointer_contents
            .surface
            .as_ref()
            .and_then(|(surface, _)| self.window_for_pointer_surface(surface));
        let logical_pos = LogicalPoint::new(pos.x.floor() as i32, pos.y.floor() as i32);
        let window = surface_window
            .or_else(|| {
                self.window_under_transformed(logical_pos)
                    .map(|(window, _)| window.clone())
            })
            .or_else(|| {
                self.raw_window_under(logical_pos)
                    .map(|(window, _)| window.clone())
            });

        window.map_or(crate::ssd::PointerHitTargetSnapshot::None, |window| {
            crate::ssd::PointerHitTargetSnapshot::Window {
                window_id: self.snapshot_window(&window).id,
            }
        })
    }

    fn input_grab_modifiers(&self) -> PointerModifierStateSnapshot {
        PointerModifierStateSnapshot {
            logo: self.current_keyboard_modifiers.logo,
            alt: self.current_keyboard_modifiers.alt,
            ctrl: self.current_keyboard_modifiers.ctrl,
            shift: self.current_keyboard_modifiers.shift,
        }
    }

    fn input_grab_now_ms(&self) -> u64 {
        std::time::Duration::from(self.clock.now()).as_millis() as u64
    }

    /// Start, replace or end the config's input grab.
    pub(crate) fn apply_runtime_input_grab_update(&mut self, update: RuntimeInputGrabUpdate) {
        if !update.active {
            if self
                .runtime_input_grab
                .as_ref()
                .is_some_and(|grab| grab.id == update.id)
            {
                self.end_runtime_input_grab(None);
            }
            return;
        }
        if self.session_lock_active {
            // The lock owns input; tell the config its grab never started.
            self.runtime_input_grab = Some(RuntimeInputGrabState {
                id: update.id,
                held_keys: Default::default(),
            });
            self.end_runtime_input_grab(Some("sessionLock"));
            return;
        }
        if let Some(grab) = self.runtime_input_grab.as_mut() {
            grab.id = update.id;
            return;
        }
        let held_keys = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.pressed_keys())
            .unwrap_or_default();
        self.runtime_input_grab = Some(RuntimeInputGrabState {
            id: update.id,
            held_keys,
        });
        info!(grab_id = update.id, "input grab started");
        self.take_tablet_tools_from_clients();

        // Clients lose the pointer for the duration: hover states clear and
        // the cursor goes back to the default arrow.
        let pointer = self.seat.get_pointer().unwrap();
        let location = pointer.current_location();
        self.pointer_contents = Default::default();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: self.input_grab_now_ms() as u32,
            },
        );
        pointer.frame(self);
        // A point off every output: decoration hover handlers see a leave.
        self.update_decoration_hover_target(Point::from((-1.0e9, -1.0e9)));
        self.cursor_override = None;
        self.cursor_status = smithay::input::pointer::CursorImageStatus::default_named();
        self.schedule_redraw();
    }

    /// Drop the input grab, if any. With a `cancel_reason` the config is told
    /// the compositor ended it.
    pub(crate) fn end_runtime_input_grab(&mut self, cancel_reason: Option<&str>) {
        let Some(grab) = self.runtime_input_grab.take() else {
            return;
        };
        info!(
            grab_id = grab.id,
            reason = cancel_reason,
            "input grab ended"
        );
        if let Some(reason) = cancel_reason {
            let event = InputGrabEventSnapshot::Cancel {
                reason: reason.to_owned(),
            };
            let now_ms = self.input_grab_now_ms();
            match self
                .config_runtime
                .input_grab_event(grab.id, &event, now_ms)
            {
                Ok(invocation) => self.handle_runtime_pointer_move_invocation(invocation),
                Err(error) => warn!(?error, "runtime input grab cancel failed"),
            }
        }
        self.refresh_pointer_focus(self.input_grab_now_ms() as u32);
        self.schedule_redraw();
    }

    /// Deliver `event` to the input grab. A runtime error ends the grab so a
    /// broken handler cannot keep input away from the desktop.
    fn dispatch_input_grab_event(&mut self, event: InputGrabEventSnapshot) {
        let Some(grab_id) = self.runtime_input_grab.as_ref().map(|grab| grab.id) else {
            return;
        };
        let now_ms = self.input_grab_now_ms();
        match self
            .config_runtime
            .input_grab_event(grab_id, &event, now_ms)
        {
            Ok(invocation) => self.handle_runtime_pointer_move_invocation(invocation),
            Err(error) => {
                warn!(
                    ?error,
                    "runtime input grab event failed; releasing the grab"
                );
                self.end_runtime_input_grab(Some("error"));
            }
        }
    }

    fn input_grab_pointer_point(&self) -> (PointerMovePointSnapshot, Option<String>) {
        let position = self
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location())
            .unwrap_or_default();
        let output_name = self.output_at_point(position).map(|output| output.name());
        (
            PointerMovePointSnapshot {
                x: position.x,
                y: position.y,
            },
            output_name,
        )
    }

    /// Pointer motion under a grab: move the cursor, focus nothing.
    fn input_grab_pointer_motion(
        &mut self,
        previous: Point<f64, Logical>,
        pos: Point<f64, Logical>,
        time_msec: u32,
    ) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time: time_msec,
            },
        );
        pointer.frame(self);
        // Before the config hears of it: its handler may ask.
        self.record_cursor_position(pos);
        let (position, output_name) = self.input_grab_pointer_point();
        self.dispatch_input_grab_event(InputGrabEventSnapshot::PointerMotion {
            position,
            delta: PointerMovePointSnapshot {
                x: pos.x - previous.x,
                y: pos.y - previous.y,
            },
            output_name,
            modifiers: self.input_grab_modifiers(),
            timestamp: u64::from(time_msec),
        });
        self.request_redraw_for_pointer_motion();
    }

    fn input_grab_pointer_button(&mut self, button: u32, state: ButtonState, time_msec: u32) {
        let (position, output_name) = self.input_grab_pointer_point();
        self.dispatch_input_grab_event(InputGrabEventSnapshot::PointerButton {
            button,
            button_name: crate::runtime_input_grab::button_name(button).map(str::to_owned),
            state: match state {
                ButtonState::Pressed => InputGrabStateSnapshot::Pressed,
                ButtonState::Released => InputGrabStateSnapshot::Released,
            },
            position,
            output_name,
            modifiers: self.input_grab_modifiers(),
            timestamp: u64::from(time_msec),
        });
    }

    /// `grabbed`: the swipe began under an input grab. It then belongs to the
    /// grab to its end; if the grab ends first, the rest is dropped.
    fn dispatch_gesture_swipe_events(&mut self, event: GestureSwipeEventSnapshot, grabbed: bool) {
        if grabbed {
            self.dispatch_input_grab_event(InputGrabEventSnapshot::Swipe { event });
            return;
        }
        if !self.runtime_gesture_swipe_enabled && !self.runtime_gesture_swipe_async_enabled {
            return;
        }
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        if crate::state::ShojiWM::motion_trace_enabled() {
            info!(
                phase = ?event.phase,
                delta_x = event.delta_x,
                velocity_x = event.velocity_x,
                wall_ms = std::time::Duration::from(self.clock.now()).as_secs_f64() * 1000.0,
                "motion trace: swipe"
            );
        }
        if self.runtime_gesture_swipe_enabled {
            match self.config_runtime.gesture_swipe(&event, now_ms) {
                Ok(invocation) => self.handle_runtime_pointer_move_invocation(invocation),
                Err(error) => {
                    tracing::warn!(?error, "runtime gesture swipe event failed");
                }
            }
        }
        if self.runtime_gesture_swipe_async_enabled {
            self.config_runtime.gesture_swipe_async(event, now_ms);
        }
    }

    /// Pinches go to the config, then to the client under the pointer unless
    /// the config consumes them. Like a swipe, one that began under an input
    /// grab belongs to the grab to its end.
    fn dispatch_gesture_pinch(
        &mut self,
        phase: GestureSwipePhaseSnapshot,
        timestamp: u64,
        rotation: f64,
        delta_x: f64,
        delta_y: f64,
    ) {
        let Some(pinch) = self.runtime_gesture_pinch else {
            return;
        };
        if !pinch.grabbed
            && !self.runtime_gesture_pinch_enabled
            && !self.runtime_gesture_pinch_async_enabled
        {
            return;
        }
        let pointer_position = self
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location());
        let output_name = pointer_position
            .and_then(|position| self.output_at_point(position))
            .map(|output| output.name());
        let event = crate::ssd::GesturePinchEventSnapshot {
            phase,
            fingers: pinch.fingers,
            scale: pinch.scale,
            rotation,
            delta_x,
            delta_y,
            position: pointer_position.map(|position| PointerMovePointSnapshot {
                x: position.x,
                y: position.y,
            }),
            output_name,
            timestamp,
        };
        if pinch.grabbed {
            self.dispatch_input_grab_event(InputGrabEventSnapshot::Pinch { event });
            return;
        }
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        if self.runtime_gesture_pinch_enabled {
            match self.config_runtime.gesture_pinch(&event, now_ms) {
                Ok(invocation) => {
                    if invocation.consumed {
                        self.consume_client_pinch(timestamp as u32);
                    }
                    self.handle_runtime_pointer_move_invocation(invocation);
                }
                Err(error) => {
                    tracing::warn!(?error, "runtime gesture pinch event failed");
                }
            }
        }
        if self.runtime_gesture_pinch_async_enabled {
            self.config_runtime.gesture_pinch_async(event, now_ms);
        }
    }

    /// The pointer, while a pinch is in progress that clients take part in: no
    /// input grab holds it and the config has not consumed it.
    fn client_pinch_pointer(&self) -> Option<smithay::input::pointer::PointerHandle<Self>> {
        let pinch = self.runtime_gesture_pinch.as_ref()?;
        (!pinch.grabbed && !pinch.consumed).then(|| self.seat.get_pointer())?
    }

    /// Keep the rest of the pinch from clients. One that already saw it begin
    /// is told it was cancelled.
    fn consume_client_pinch(&mut self, time: u32) {
        let Some(pointer) = self.client_pinch_pointer() else {
            return;
        };
        if let Some(pinch) = self.runtime_gesture_pinch.as_mut() {
            pinch.consumed = true;
        }
        pointer.gesture_pinch_end(
            self,
            &smithay::input::pointer::GesturePinchEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                cancelled: true,
            },
        );
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        // Any focus decision made under here traces back to a key press, a
        // pointer press or a gesture — including the config's own
        // `window.focus()` from a key binding, which is dispatched synchronously
        // from inside this call. Focus-ordering policy uses this to tell "the
        // user asked for this window" from "an application asked for itself".
        // Saved and restored rather than cleared so the flag survives nesting.
        let previous = std::mem::replace(&mut self.user_input_in_flight, true);
        let keyboard = matches!(event, InputEvent::Keyboard { .. });
        let pointer_motion = matches!(
            event,
            InputEvent::PointerMotion { .. } | InputEvent::PointerMotionAbsolute { .. }
        );
        let tablet_motion = matches!(event, InputEvent::TabletToolAxis { .. });
        let tablet = tablet_motion
            || matches!(
                event,
                InputEvent::TabletToolProximity { .. } | InputEvent::TabletToolTip { .. }
            );
        // The config must not see this event before the motion that led up to it.
        if !pointer_motion && !tablet_motion {
            self.flush_pointer_dispatch();
        }
        // The mouse takes the pointer back from the pen, and with it the
        // window the pen kept it from.
        let mouse = pointer_motion
            || matches!(
                event,
                InputEvent::PointerButton { .. } | InputEvent::PointerAxis { .. }
            );
        if mouse && self.tablet_pointer_tool.take().is_some() {
            let time = self.input_grab_now_ms() as u32;
            self.refresh_pointer_focus(time);
        }
        self.process_input_event_inner(event);
        if pointer_motion || tablet {
            self.pump_pointer_dispatch();
        }
        self.user_input_in_flight = previous;
        // Caps Lock and Num Lock reach the config at once, not at the next
        // scheduler tick.
        if keyboard {
            self.sync_keyboard_state();
        }
        if !previous {
            self.input_woke_outputs = false;
        }
    }

    fn process_input_event_inner<I: InputBackend>(&mut self, event: InputEvent<I>) {
        if Self::input_event_counts_as_idle_activity(&event) {
            self.notify_idle_activity();
        }
        if Self::input_event_wakes_outputs(&event) {
            self.wake_outputs_on_input();
        }

        match event {
            InputEvent::DeviceRemoved { device } => {
                let device_id = device.id();
                self.consumed_pointer_buttons
                    .retain(|(id, _)| id != &device_id);
                if device.has_capability(DeviceCapability::TabletTool) {
                    let tablet_seat = self.seat.tablet_seat();
                    tablet_seat.remove_tablet(&TabletDescriptor::from(&device));
                    if tablet_seat.count_tablets() == 0 {
                        tablet_seat.clear_tools();
                        let tools: Vec<_> = self.tablet_strokes.keys().cloned().collect();
                        let time = self.input_grab_now_ms() as u32;
                        for tool in tools {
                            self.end_tablet_stroke(&tool, time);
                        }
                        if self.tablet_pointer_tool.take().is_some() {
                            self.refresh_pointer_focus(time);
                        }
                    }
                }
            }
            InputEvent::Keyboard { event, .. } => {
                let device = event.device();
                crate::runtime_input::apply_keyboard_config_for_backend_device(self, &device);
                let serial = SERIAL_COUNTER.next_serial();
                self.stop_key_binding_repeat_for_key(event.key_code(), event.state());
                if self.session_lock_active {
                    self.forward_locked_keyboard_event::<I>(&event, serial);
                    return;
                }
                // Typing into a window is the strongest evidence that it is the
                // user's window, and it is evidence only the compositor has: a
                // key press produces no event the config layer can see, and the
                // config focuses every window at `onOpen`, so "was focused"
                // cannot separate a window the user chose from one that was
                // handed focus automatically. This is what lets a close election
                // pick the terminal an `ssh` was typed into over a window that
                // opened beside it moments later.
                if event.state() == KeyState::Pressed {
                    self.note_keyboard_user_input();
                }
                let time = Event::time_msec(&event);
                let key_phase = match event.state() {
                    KeyState::Pressed => crate::runtime_key_binding::RuntimeKeyBindingPhase::Press,
                    KeyState::Released => {
                        crate::runtime_key_binding::RuntimeKeyBindingPhase::Release
                    }
                };
                let shortcuts_inhibited = self.keyboard_shortcuts_inhibited();
                let runtime_key_bindings = self
                    .runtime_key_bindings
                    .iter()
                    .filter(|binding| binding.inhibited || !shortcuts_inhibited)
                    .cloned()
                    .collect::<Vec<_>>();

                let action = self
                    .seat
                    .get_keyboard()
                    .unwrap()
                    .input(
                        self,
                        event.key_code(),
                        event.state(),
                        serial,
                        time,
                        |data, modifiers, handle| {
                            data.set_keyboard_modifiers(*modifiers);

                            // --- modifier-only tap detection ---
                            // If no other key/button is pressed between press and
                            // release, fire modifier-only bindings as a "tap" on
                            // release. The modifier key itself is still forwarded
                            // normally (not consumed here).
                            let tap_class = handle
                                .raw_latin_sym_or_raw_current_sym()
                                .and_then(|sym| modifier_class_of_keysym(sym.raw()));
                            let key = handle.raw_code().raw();
                            match key_phase {
                                crate::runtime_key_binding::RuntimeKeyBindingPhase::Press => {
                                    data.modifier_tap.press(key, tap_class, time);
                                }
                                crate::runtime_key_binding::RuntimeKeyBindingPhase::Release => {
                                    if let Some(tap) =
                                        data.modifier_tap.release(key, tap_class, time)
                                    {
                                        for binding in runtime_key_bindings.iter() {
                                            if binding.phase
                                                == crate::runtime_key_binding::RuntimeKeyBindingPhase::Release
                                                && !binding.transparent
                                                && binding.shortcut.modifier_class()
                                                    == Some(tap.class)
                                                && binding
                                                    .within_ms
                                                    .is_none_or(|within| tap.held_ms <= within)
                                            {
                                                data.pending_tap_binding_ids
                                                    .push(binding.id.clone());
                                            }
                                        }
                                    }
                                }
                            }

                            // An input grab takes every key, except the
                            // compositor's own escape hatches (quit, reload,
                            // VT switch). Releases of keys held when the grab
                            // started also reach the client that saw the press.
                            if let Some(grab) = data.runtime_input_grab.as_mut() {
                                data.modifier_tap.interrupt();
                                let raw = handle.raw_latin_sym_or_raw_current_sym();
                                let builtin = matches!(
                                    key_phase,
                                    crate::runtime_key_binding::RuntimeKeyBindingPhase::Press,
                                ) && (data
                                    .runtime_builtin_shortcuts
                                    .find(modifiers, raw)
                                    .is_some()
                                    || (modifiers.ctrl
                                        && modifiers.alt
                                        && raw.is_some_and(|raw| {
                                            (keysyms::KEY_F1..=keysyms::KEY_F12)
                                                .contains(&raw.raw())
                                        })));
                                if !builtin {
                                    let released = matches!(
                                        key_phase,
                                        crate::runtime_key_binding::RuntimeKeyBindingPhase::Release,
                                    );
                                    let held_release =
                                        released && grab.held_keys.remove(&handle.raw_code());
                                    data.pending_input_grab_key_event =
                                        Some(InputGrabEventSnapshot::Key {
                                            key: raw
                                                .map(smithay::input::keyboard::xkb::keysym_get_name)
                                                .unwrap_or_default(),
                                            keycode: handle.raw_code().raw(),
                                            state: if released {
                                                InputGrabStateSnapshot::Released
                                            } else {
                                                InputGrabStateSnapshot::Pressed
                                            },
                                            modifiers: PointerModifierStateSnapshot {
                                                logo: modifiers.logo,
                                                alt: modifiers.alt,
                                                ctrl: modifiers.ctrl,
                                                shift: modifiers.shift,
                                            },
                                            timestamp: u64::from(time),
                                        });
                                    return if held_release {
                                        FilterResult::Forward
                                    } else {
                                        FilterResult::Intercept(KeyboardAction::Forward)
                                    };
                                }
                            }

                            // An open `Auto` popup takes Escape before the
                            // focused client (light dismiss).
                            if matches!(
                                key_phase,
                                crate::runtime_key_binding::RuntimeKeyBindingPhase::Press,
                            ) && !modifiers.ctrl
                                && !modifiers.alt
                                && !modifiers.logo
                                && handle
                                    .raw_latin_sym_or_raw_current_sym()
                                    .is_some_and(|raw| raw.raw() == keysyms::KEY_Escape)
                                && data.popup_takes_escape()
                            {
                                return FilterResult::Intercept(KeyboardAction::DismissPopup);
                            }

                            let keycode = data.bind_keycode(&handle);
                            if let Some(binding) = runtime_key_bindings
                                .iter()
                                .find(|binding| binding.matches(key_phase, modifiers, &handle, keycode))
                            {
                                return data.key_binding_filter_result(binding);
                            }

                            // An inhibiting client gets every key but the
                            // bindings marked `inhibited` and VT switching,
                            // the way out of a client that never lets go.
                            if shortcuts_inhibited && vt_switch_target(modifiers, &handle).is_none()
                            {
                                return FilterResult::Forward;
                            }

                            if matches!(
                                key_phase,
                                crate::runtime_key_binding::RuntimeKeyBindingPhase::Press,
                            ) && let Some(shortcut) = data
                                .runtime_builtin_shortcuts
                                .find(modifiers, handle.raw_latin_sym_or_raw_current_sym())
                            {
                                FilterResult::Intercept(match shortcut {
                                    BuiltinShortcut::Quit => KeyboardAction::Quit,
                                    BuiltinShortcut::Reload => KeyboardAction::ReloadConfig,
                                })
                            } else if matches!(
                                key_phase,
                                crate::runtime_key_binding::RuntimeKeyBindingPhase::Press,
                            ) && modifiers.logo
                                && modifiers.shift
                                && !modifiers.ctrl
                                && !modifiers.alt
                                && let Some(raw) = handle.raw_latin_sym_or_raw_current_sym()
                                && let Some(digit) = match raw.raw() {
                                    keysyms::KEY_0 => Some(0u8),
                                    keysyms::KEY_1 => Some(1),
                                    keysyms::KEY_2 => Some(2),
                                    keysyms::KEY_3 => Some(3),
                                    keysyms::KEY_4 => Some(4),
                                    keysyms::KEY_5 => Some(5),
                                    keysyms::KEY_6 => Some(6),
                                    keysyms::KEY_7 => Some(7),
                                    keysyms::KEY_8 => Some(8),
                                    keysyms::KEY_9 => Some(9),
                                    _ => None,
                                }
                            {
                                FilterResult::Intercept(KeyboardAction::LogMarker(digit))
                            } else if matches!(
                                key_phase,
                                crate::runtime_key_binding::RuntimeKeyBindingPhase::Press,
                            ) && let Some(vt) = vt_switch_target(modifiers, &handle)
                            {
                                FilterResult::Intercept(KeyboardAction::ChangeVt(vt))
                            } else {
                                FilterResult::Forward
                            }
                        },
                    )
                    .unwrap_or(KeyboardAction::Forward);
                let action = self.take_non_consuming_key_binding().unwrap_or(action);
                self.refresh_app_lock_ignored();

                match action {
                    KeyboardAction::Quit => self.shutdown(),
                    KeyboardAction::DismissPopup => self.dismiss_popup_on_escape(),
                    KeyboardAction::ReloadConfig => self.reload_decoration_runtime(),
                    KeyboardAction::RuntimeKeyBinding(binding_id) => {
                        self.run_runtime_key_binding(&binding_id, false);
                        if event.state() == KeyState::Pressed {
                            self.start_key_binding_repeat(event.key_code(), &binding_id);
                        }
                    }
                    KeyboardAction::LogMarker(digit) => {
                        tracing::info!(marker = digit, "log marker");
                    }
                    KeyboardAction::ChangeVt(vt) => self.change_vt(vt),
                    KeyboardAction::Forward => {}
                }

                if let Some(event) = self.pending_input_grab_key_event.take() {
                    self.dispatch_input_grab_event(event);
                }

                // Modifier bindings queued above; the release was already forwarded.
                self.run_pending_modifier_bindings();
            }
            InputEvent::PointerMotion { event, .. } => {
                let pointer = self.seat.get_pointer().unwrap();
                let previous_pos = pointer.current_location();
                // Keep using the last focus while a constraint is active. Re-running hit testing
                // here can briefly return a different surface while a client updates its surface
                // tree, which would make a locked pointer move for one event.
                let under = self.pointer_contents.surface.clone();
                let mut pointer_locked = false;
                let mut pointer_confined = false;
                let mut confine_region = None;

                if let Some((surface, surface_origin)) = under.as_ref()
                    && pointer.current_focus().as_ref() == Some(surface)
                {
                    with_pointer_constraint(surface, &pointer, |constraint| {
                        let Some(constraint) =
                            constraint.filter(|constraint| constraint.is_active())
                        else {
                            return;
                        };
                        if !constraint.region().is_none_or(|region| {
                            // Floor, not round: the pointer clamp above can
                            // sit half a logical pixel inside the trailing
                            // edge, and rounding would carry that back out
                            // of the region it is actually within.
                            region.contains((previous_pos - *surface_origin).to_i32_floor())
                        }) {
                            return;
                        }
                        match &*constraint {
                            PointerConstraint::Locked(_) => pointer_locked = true,
                            PointerConstraint::Confined(confined) => {
                                pointer_confined = true;
                                confine_region = confined.region().cloned();
                            }
                        }
                    });
                }

                if pointer_locked {
                    pointer.relative_motion(
                        self,
                        under,
                        &RelativeMotionEvent {
                            delta: event.delta(),
                            delta_unaccel: event.delta_unaccel(),
                            utime: event.time(),
                        },
                    );
                    pointer.frame(self);
                    // A locked pointer (e.g. an FPS-style game grabbing the cursor) does not move
                    // the compositor cursor, so it intentionally does not schedule a redraw. Flush
                    // the relative event to the client immediately instead of waiting for an
                    // unrelated render/event-loop boundary; otherwise the client observes several
                    // high-rate mouse samples coalesced into one low-rate batch, which reads as
                    // choppy view movement.
                    let _ = self.display_handle.flush_clients();
                    return;
                }

                // Only the accumulated cursor position is remapped. The
                // relative-motion event forwarded to clients below keeps the
                // raw delta: a pointer-locked client (an FPS-style game) wants
                // the device's own motion, not one scaled to our pixel grid.
                let motion_delta =
                    self.pointer_motion_delta(&event.device(), event.delta(), previous_pos);

                let Some(pos) = constrain_pointer_location_to_outputs(
                    previous_pos + motion_delta,
                    self.space
                        .outputs()
                        .filter_map(|output| self.space.output_geometry(output)),
                ) else {
                    return;
                };

                if self.session_lock_active {
                    self.forward_locked_pointer_motion(
                        pos,
                        SERIAL_COUNTER.next_serial(),
                        event.time_msec(),
                    );
                    return;
                }
                if self.runtime_input_grab.is_some() {
                    self.input_grab_pointer_motion(previous_pos, pos, event.time_msec());
                    return;
                }

                let pos = match self.confine_pointer_window_area() {
                    Some(area) => confine_motion_to_area(previous_pos, pos, area),
                    None => pos,
                };

                let next_contents = self.pointer_contents_at(pos);
                if pointer_confined {
                    let remains_on_surface = match (&under, &next_contents.surface) {
                        (Some((surface, _)), Some((next_surface, _))) => surface == next_surface,
                        _ => false,
                    };
                    let remains_in_region = confine_region.as_ref().is_none_or(|region| {
                        under.as_ref().is_some_and(|(_, surface_origin)| {
                            region.contains((pos - *surface_origin).to_i32_floor())
                        })
                    });
                    if !remains_on_surface || !remains_in_region {
                        pointer.relative_motion(
                            self,
                            under,
                            &RelativeMotionEvent {
                                delta: event.delta(),
                                delta_unaccel: event.delta_unaccel(),
                                utime: event.time(),
                            },
                        );
                        pointer.frame(self);
                        // Like a locked pointer, a rejected confined movement has no
                        // compositor-side visual change and therefore no redraw to promptly flush
                        // this event.
                        let _ = self.display_handle.flush_clients();
                        return;
                    }
                }

                let serial = SERIAL_COUNTER.next_serial();
                self.pointer_contents = next_contents;
                let under = self.pointer_contents.surface.clone();

                pointer.motion(
                    self,
                    under.clone(),
                    &MotionEvent {
                        location: pos,
                        serial,
                        time: event.time_msec(),
                    },
                );
                // While app locks are ignored the user is moving the cursor,
                // not aiming: a game under it must not turn its camera too.
                if !self.app_lock_ignored {
                    pointer.relative_motion(
                        self,
                        under,
                        &RelativeMotionEvent {
                            delta: event.delta(),
                            delta_unaccel: event.delta_unaccel(),
                            utime: event.time(),
                        },
                    );
                }
                pointer.frame(self);
                self.activate_pointer_constraint_at(pos);

                self.queue_pointer_move_dispatch(previous_pos, pos, event.time_msec());
                self.update_pointer_regions(
                    pos,
                    previous_pos + motion_delta - pos,
                    event.time_msec(),
                );
                self.update_decoration_hover_target(pos);
                if !pointer.is_grabbed() {
                    self.update_decoration_cursor_icon(pos);
                }
                self.note_pointer_input_for_latency(event.time());
                self.request_redraw_for_pointer_motion();
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                let Some(output_bounds) = self.output_layout_bounds() else {
                    return;
                };

                let unconstrained_pos =
                    event.position_transformed(output_bounds.size) + output_bounds.loc.to_f64();
                let Some(pos) = constrain_pointer_location_to_outputs(
                    unconstrained_pos,
                    self.space
                        .outputs()
                        .filter_map(|output| self.space.output_geometry(output)),
                ) else {
                    return;
                };

                let serial = SERIAL_COUNTER.next_serial();

                let pointer = self.seat.get_pointer().unwrap();
                let previous_pos = pointer.current_location();
                if self.active_pointer_lock_focus(&pointer).is_some() {
                    return;
                }

                if self.session_lock_active {
                    self.forward_locked_pointer_motion(pos, serial, event.time_msec());
                    return;
                }
                if self.runtime_input_grab.is_some() {
                    self.input_grab_pointer_motion(previous_pos, pos, event.time_msec());
                    return;
                }

                self.pointer_contents = self.pointer_contents_at(pos);
                let under = self.pointer_contents.surface.clone();

                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pos,
                        serial,
                        time: event.time_msec(),
                    },
                );
                pointer.frame(self);
                self.activate_pointer_constraint_at(pos);
                self.queue_pointer_move_dispatch(previous_pos, pos, event.time_msec());
                // An absolute device cannot push past the layout edge.
                self.update_pointer_regions(pos, Point::default(), event.time_msec());
                self.update_decoration_hover_target(pos);
                if !pointer.is_grabbed() {
                    self.update_decoration_cursor_icon(pos);
                }
                self.note_pointer_input_for_latency(event.time());
                self.request_redraw_for_pointer_motion();
            }
            InputEvent::PointerButton { event, .. } => {
                self.pointer_button_input(
                    event.device().id(),
                    event.button_code(),
                    event.state(),
                    event.time_msec(),
                );
            }
            InputEvent::PointerAxis { event, .. } => {
                let source = event.source();
                let device = event.device();
                let scroll_factor = crate::runtime_input::scroll_factor_for_backend_device(
                    &self.runtime_input_config,
                    &self.runtime_input_devices,
                    &device,
                );

                let horizontal_amount = event.amount(Axis::Horizontal).unwrap_or_else(|| {
                    event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.
                }) * scroll_factor;
                let vertical_amount = event.amount(Axis::Vertical).unwrap_or_else(|| {
                    event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.
                }) * scroll_factor;
                let horizontal_amount_discrete = event
                    .amount_v120(Axis::Horizontal)
                    .map(|value| value * scroll_factor);
                let vertical_amount_discrete = event
                    .amount_v120(Axis::Vertical)
                    .map(|value| value * scroll_factor);

                let mut frame = AxisFrame::new(event.time_msec()).source(source);
                if horizontal_amount != 0.0 {
                    frame = frame.value(Axis::Horizontal, horizontal_amount);
                    if let Some(discrete) = horizontal_amount_discrete {
                        frame = frame.v120(Axis::Horizontal, discrete.round() as i32);
                    }
                }
                if vertical_amount != 0.0 {
                    frame = frame.value(Axis::Vertical, vertical_amount);
                    if let Some(discrete) = vertical_amount_discrete {
                        frame = frame.v120(Axis::Vertical, discrete.round() as i32);
                    }
                }

                if source == AxisSource::Finger {
                    if event.amount(Axis::Horizontal) == Some(0.0) {
                        frame = frame.stop(Axis::Horizontal);
                    }
                    if event.amount(Axis::Vertical) == Some(0.0) {
                        frame = frame.stop(Axis::Vertical);
                    }
                }

                let pointer = self.seat.get_pointer().unwrap();
                if self.session_lock_active {
                    pointer.axis(self, frame);
                    pointer.frame(self);
                    let _ = self.display_handle.flush_clients();
                    return;
                }
                if self.runtime_input_grab.is_some() {
                    let (position, output_name) = self.input_grab_pointer_point();
                    self.dispatch_input_grab_event(InputGrabEventSnapshot::Scroll {
                        delta_x: horizontal_amount,
                        delta_y: vertical_amount,
                        discrete_x: horizontal_amount_discrete,
                        discrete_y: vertical_amount_discrete,
                        source: match source {
                            AxisSource::Wheel => "wheel",
                            AxisSource::Finger => "finger",
                            AxisSource::Continuous => "continuous",
                            AxisSource::WheelTilt => "wheelTilt",
                        }
                        .to_owned(),
                        position,
                        output_name,
                        modifiers: self.input_grab_modifiers(),
                        timestamp: u64::from(event.time_msec()),
                    });
                    return;
                }

                // Mouse-wheel shortcuts use the same configurable runtime
                // binding path as keyboard shortcuts. Touchpad/finger scrolling
                // remains continuous and is always forwarded to the client.
                if source == AxisSource::Wheel
                    && (horizontal_amount != 0.0 || vertical_amount != 0.0)
                {
                    self.modifier_tap.interrupt();
                    use crate::runtime_key_binding::RuntimeWheelDirection;
                    let vertical_direction = if vertical_amount < 0.0 {
                        Some(RuntimeWheelDirection::Up)
                    } else if vertical_amount > 0.0 {
                        Some(RuntimeWheelDirection::Down)
                    } else {
                        None
                    };
                    let horizontal_direction = if horizontal_amount < 0.0 {
                        Some(RuntimeWheelDirection::Left)
                    } else if horizontal_amount > 0.0 {
                        Some(RuntimeWheelDirection::Right)
                    } else {
                        None
                    };
                    let binding_id = [vertical_direction, horizontal_direction]
                        .into_iter()
                        .flatten()
                        .find_map(|direction| {
                            self.runtime_key_bindings
                                .iter()
                                .find(|binding| {
                                    binding
                                        .matches_wheel(direction, &self.current_keyboard_modifiers)
                                })
                                .map(|binding| binding.id.clone())
                        });
                    if let Some(binding_id) = binding_id {
                        self.run_runtime_key_binding(&binding_id, false);
                        return;
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            InputEvent::GestureSwipeBegin { event, .. } => {
                let grabbed = self.runtime_input_grab.is_some();
                if !grabbed
                    && !self.runtime_gesture_swipe_enabled
                    && !self.runtime_gesture_swipe_async_enabled
                {
                    return;
                }
                let timestamp = u64::from(event.time_msec());
                let device = event.device();
                let pointer_position = self
                    .seat
                    .get_pointer()
                    .map(|pointer| pointer.current_location());
                let output_name = pointer_position
                    .and_then(|position| self.output_at_point(position))
                    .map(|output| output.name());
                let position = pointer_position.map(|position| PointerMovePointSnapshot {
                    x: position.x,
                    y: position.y,
                });
                let device = crate::runtime_input::snapshot_for_backend_input_device(
                    &self.runtime_input_devices,
                    &device,
                );
                let fingers = event.fingers();
                self.runtime_gesture_swipe = Some(crate::state::RuntimeGestureSwipeState {
                    fingers,
                    total_x: 0.0,
                    total_y: 0.0,
                    last_timestamp: timestamp,
                    velocity_x: 0.0,
                    velocity_y: 0.0,
                    grabbed,
                });
                self.dispatch_gesture_swipe_events(
                    GestureSwipeEventSnapshot {
                        phase: GestureSwipePhaseSnapshot::Begin,
                        fingers,
                        position,
                        delta_x: 0.0,
                        delta_y: 0.0,
                        total_x: 0.0,
                        total_y: 0.0,
                        velocity_x: 0.0,
                        velocity_y: 0.0,
                        output_name,
                        device,
                        timestamp,
                    },
                    grabbed,
                );
            }
            InputEvent::GestureSwipeUpdate { event, .. } => {
                let grabbed = self
                    .runtime_gesture_swipe
                    .as_ref()
                    .is_some_and(|gesture| gesture.grabbed);
                if !grabbed
                    && !self.runtime_gesture_swipe_enabled
                    && !self.runtime_gesture_swipe_async_enabled
                {
                    return;
                }
                let timestamp = u64::from(event.time_msec());
                let delta_x = event.delta_x();
                let delta_y = event.delta_y();
                let device = event.device();
                let pointer_position = self
                    .seat
                    .get_pointer()
                    .map(|pointer| pointer.current_location());
                let output_name = pointer_position
                    .and_then(|position| self.output_at_point(position))
                    .map(|output| output.name());
                let position = pointer_position.map(|position| PointerMovePointSnapshot {
                    x: position.x,
                    y: position.y,
                });
                let device = crate::runtime_input::snapshot_for_backend_input_device(
                    &self.runtime_input_devices,
                    &device,
                );
                let Some(gesture) = self.runtime_gesture_swipe.as_mut() else {
                    return;
                };
                let dt_seconds =
                    timestamp.saturating_sub(gesture.last_timestamp).max(1) as f64 / 1000.0;
                gesture.total_x += delta_x;
                gesture.total_y += delta_y;
                gesture.velocity_x = delta_x / dt_seconds;
                gesture.velocity_y = delta_y / dt_seconds;
                gesture.last_timestamp = timestamp;
                let fingers = gesture.fingers;
                let total_x = gesture.total_x;
                let total_y = gesture.total_y;
                let velocity_x = gesture.velocity_x;
                let velocity_y = gesture.velocity_y;
                self.dispatch_gesture_swipe_events(
                    GestureSwipeEventSnapshot {
                        phase: GestureSwipePhaseSnapshot::Update,
                        fingers,
                        position,
                        delta_x,
                        delta_y,
                        total_x,
                        total_y,
                        velocity_x,
                        velocity_y,
                        output_name,
                        device,
                        timestamp,
                    },
                    grabbed,
                );
            }
            InputEvent::GestureSwipeEnd { event, .. } => {
                let grabbed = self
                    .runtime_gesture_swipe
                    .as_ref()
                    .is_some_and(|gesture| gesture.grabbed);
                if !grabbed
                    && !self.runtime_gesture_swipe_enabled
                    && !self.runtime_gesture_swipe_async_enabled
                {
                    self.runtime_gesture_swipe = None;
                    return;
                }
                let timestamp = u64::from(event.time_msec());
                let device = event.device();
                let pointer_position = self
                    .seat
                    .get_pointer()
                    .map(|pointer| pointer.current_location());
                let output_name = pointer_position
                    .and_then(|position| self.output_at_point(position))
                    .map(|output| output.name());
                let position = pointer_position.map(|position| PointerMovePointSnapshot {
                    x: position.x,
                    y: position.y,
                });
                let device = crate::runtime_input::snapshot_for_backend_input_device(
                    &self.runtime_input_devices,
                    &device,
                );
                let Some(gesture) = self.runtime_gesture_swipe.take() else {
                    return;
                };
                self.dispatch_gesture_swipe_events(
                    GestureSwipeEventSnapshot {
                        phase: if event.cancelled() {
                            GestureSwipePhaseSnapshot::Cancel
                        } else {
                            GestureSwipePhaseSnapshot::End
                        },
                        fingers: gesture.fingers,
                        position,
                        delta_x: 0.0,
                        delta_y: 0.0,
                        total_x: gesture.total_x,
                        total_y: gesture.total_y,
                        velocity_x: gesture.velocity_x,
                        velocity_y: gesture.velocity_y,
                        output_name,
                        device,
                        timestamp,
                    },
                    grabbed,
                );
            }
            InputEvent::GesturePinchBegin { event, .. } => {
                self.runtime_gesture_pinch = Some(crate::state::RuntimeGesturePinchState {
                    fingers: event.fingers(),
                    scale: 1.0,
                    grabbed: self.runtime_input_grab.is_some(),
                    consumed: false,
                });
                self.dispatch_gesture_pinch(
                    GestureSwipePhaseSnapshot::Begin,
                    u64::from(event.time_msec()),
                    0.0,
                    0.0,
                    0.0,
                );
                if let Some(pointer) = self.client_pinch_pointer() {
                    pointer.gesture_pinch_begin(
                        self,
                        &smithay::input::pointer::GesturePinchBeginEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time_msec(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchUpdate { event, .. } => {
                if let Some(pinch) = self.runtime_gesture_pinch.as_mut() {
                    pinch.scale = event.scale();
                }
                self.dispatch_gesture_pinch(
                    GestureSwipePhaseSnapshot::Update,
                    u64::from(event.time_msec()),
                    event.rotation(),
                    event.delta_x(),
                    event.delta_y(),
                );
                if let Some(pointer) = self.client_pinch_pointer() {
                    pointer.gesture_pinch_update(
                        self,
                        &smithay::input::pointer::GesturePinchUpdateEvent {
                            time: event.time_msec(),
                            delta: event.delta(),
                            scale: event.scale(),
                            rotation: event.rotation(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchEnd { event, .. } => {
                let phase = if event.cancelled() {
                    GestureSwipePhaseSnapshot::Cancel
                } else {
                    GestureSwipePhaseSnapshot::End
                };
                self.dispatch_gesture_pinch(phase, u64::from(event.time_msec()), 0.0, 0.0, 0.0);
                if let Some(pointer) = self.client_pinch_pointer() {
                    pointer.gesture_pinch_end(
                        self,
                        &smithay::input::pointer::GesturePinchEndEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time_msec(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
                self.runtime_gesture_pinch = None;
            }
            InputEvent::TabletToolProximity { event, .. } => {
                self.on_tablet_tool_proximity::<I>(&event);
            }
            InputEvent::TabletToolAxis { event, .. } => {
                self.on_tablet_tool_axis::<I>(&event);
            }
            InputEvent::TabletToolTip { event, .. } => {
                self.on_tablet_tool_tip::<I>(&event);
            }
            InputEvent::TabletToolButton { event, .. } => {
                self.on_tablet_tool_button::<I>(&event);
            }
            InputEvent::DeviceAdded { device } => {
                if device.has_capability(DeviceCapability::TabletTool) {
                    let dh = self.display_handle.clone();
                    self.seat
                        .tablet_seat()
                        .add_wp_tablet(&dh, &TabletDescriptor::from(&device));
                }
                if device.has_capability(DeviceCapability::Switch) {
                    self.switch_device_added();
                }
            }
            InputEvent::SwitchToggle { event } => {
                if event.switch() == Some(Switch::Lid) {
                    self.lid_switch_toggled(event.state() == SwitchState::On);
                }
            }
            _ => {}
        }
    }

    /// A press or release of a pointer button: the mouse's, or the left button a pen's tip
    /// stands in for. `device_id` keys the presses a binding consumed.
    fn pointer_button_input(
        &mut self,
        device_id: String,
        button: u32,
        button_state: ButtonState,
        time_msec: u32,
    ) {
        let pointer = self.seat.get_pointer().unwrap();

        let serial = SERIAL_COUNTER.next_serial();

        let button_key = (device_id, button);
        // The client never saw the intercepted press; do not send its release,
        // even if Super was released or the session was locked in between.
        if button_state == ButtonState::Released
            && self.consumed_pointer_buttons.remove(&button_key)
        {
            return;
        }
        if self.consumed_pointer_buttons.contains(&button_key) {
            return;
        }

        // A pointer button press cancels a pending modifier tap (e.g. Super+drag).
        if matches!(button_state, ButtonState::Pressed) {
            self.modifier_tap.interrupt();
        }

        if pointer_button_debug_enabled() {
            debug!(
                button,
                state = ?button_state,
                pointer_location = ?pointer.current_location(),
                "pointer button event received"
            );
        }
        if button == 273 {
            self.note_right_click_button(
                matches!(button_state, ButtonState::Pressed),
                pointer.current_location(),
                "process-input-event",
            );
        }
        if button == 272 && button_state == ButtonState::Released {
            self.release_decoration_active_target();
        }

        if self.session_lock_active {
            self.forward_locked_pointer_button(button, button_state, serial, time_msec);
            return;
        }
        if self.runtime_input_grab.is_some() {
            self.input_grab_pointer_button(button, button_state, time_msec);
            // A grab can start while a button is held: a decoration's press handler
            // starts it. That press opened the pointer's implicit grab, and only the
            // release ends it; kept from the pointer, the release left it open, and the
            // next press was taken for a press of a button already down and lost. The
            // grab took the pointer's focus, so the release reaches no client.
            if button_state == ButtonState::Released && pointer.is_grabbed() {
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: button_state,
                        serial,
                        time: time_msec,
                    },
                );
                pointer.frame(self);
            }
            return;
        }

        if button_state == ButtonState::Pressed {
            let binding = self
                .runtime_key_bindings
                .iter()
                .find(|binding| {
                    binding.matches_mouse_button(button, &self.current_keyboard_modifiers)
                })
                .map(|binding| (binding.id.clone(), binding.non_consuming));
            if let Some((binding_id, non_consuming)) = binding {
                if non_consuming {
                    self.run_runtime_key_binding(&binding_id, false);
                } else {
                    self.consumed_pointer_buttons.insert(button_key);
                    self.run_runtime_key_binding(&binding_id, false);
                    return;
                }
            }
        }

        // SSD `<Popup>`s hear about every press: anchors pressed
        // (`trigger="click"`) and light dismiss of `Auto` popups.
        if button_state == ButtonState::Pressed {
            self.handle_popup_press(pointer.current_location());
        }

        // A locked-pointer client already owns pointer focus. Re-running compositor hit
        // testing before a button event can briefly change that focus while the client
        // updates its surface tree, deactivating the lock and leaking one absolute move.
        if self.active_pointer_lock_focus(&pointer).is_some() {
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state: button_state,
                    serial,
                    time: time_msec,
                },
            );
            pointer.frame(self);
            // The locked client will commit its visual response itself. Avoid submitting
            // an unchanged fullscreen frame before that commit.
            let _ = self.display_handle.flush_clients();
            return;
        }

        if ButtonState::Pressed == button_state && !pointer.is_grabbed() {
            if unfocused_popup_focus_debug_enabled() && button == 273 {
                let pos = pointer.current_location();
                let keyboard_focus = self
                    .seat
                    .get_keyboard()
                    .and_then(|keyboard| keyboard.current_focus())
                    .map(|surface| surface.id().protocol_id());
                let transformed_window_under = self
                    .window_under_transformed(LogicalPoint::new(
                        pos.x.floor() as i32,
                        pos.y.floor() as i32,
                    ))
                    .map(|(window, _)| {
                        window
                            .toplevel()
                            .map(|toplevel| toplevel.wl_surface().id().protocol_id())
                            .unwrap_or_default()
                    });
                let raw_window_under = self
                    .raw_window_under(LogicalPoint::new(
                        pos.x.floor() as i32,
                        pos.y.floor() as i32,
                    ))
                    .map(|(window, _)| {
                        window
                            .toplevel()
                            .map(|toplevel| toplevel.wl_surface().id().protocol_id())
                            .unwrap_or_default()
                    });
                let layer_under = self.layer_surface_under(pos).map(|layer| {
                    (
                        layer.wl_surface().id().protocol_id(),
                        layer.layer(),
                        layer.cached_state().keyboard_interactivity,
                    )
                });
                let pointer_target_before = self
                    .surface_under(pos)
                    .map(|(surface, origin)| (surface.id().protocol_id(), origin));
                debug!(
                    button,
                    pointer_location = ?pos,
                    keyboard_focus_surface = ?keyboard_focus,
                    transformed_window_under = ?transformed_window_under,
                    raw_window_under = ?raw_window_under,
                    layer_under = ?layer_under,
                    pointer_target_before = ?pointer_target_before,
                    "unfocused popup focus debug: pointer press pre-focus"
                );
            }
            self.pointer_contents = self.pointer_contents_at(pointer.current_location());
            let under = self.pointer_contents.surface.clone();
            self.log_stack_hit_debug("button-press-before-motion", pointer.current_location());
            if layer_focus_debug_enabled() {
                debug!(
                    pointer_location = ?pointer.current_location(),
                    pointer_target_surface =
                        under.as_ref().map(|(surface, _)| surface.id().protocol_id()),
                    pointer_target_origin = ?under.as_ref().map(|(_, origin)| *origin),
                    "pointer target before button dispatch"
                );
            }
            pointer.motion(
                self,
                under,
                &MotionEvent {
                    location: pointer.current_location(),
                    serial,
                    time: time_msec,
                },
            );
            pointer.frame(self);

            if layer_focus_debug_enabled() {
                let keyboard_focus = self
                    .seat
                    .get_keyboard()
                    .and_then(|keyboard| keyboard.current_focus())
                    .map(|surface| surface.id().protocol_id());
                debug!(
                    pointer_location = ?pointer.current_location(),
                    button,
                    keyboard_focus_surface = ?keyboard_focus,
                    layer_under = ?self.pointer_contents.layer.as_ref().and_then(|layer| {
                        layer.can_receive_keyboard_focus().then(|| {
                            (
                                layer.wl_surface().id().protocol_id(),
                                layer.layer(),
                                layer.cached_state().keyboard_interactivity,
                            )
                        })
                    }),
                    any_layer_under = ?self.pointer_contents.layer.as_ref().map(|layer| {
                        (
                            layer.wl_surface().id().protocol_id(),
                            layer.layer(),
                            layer.cached_state().keyboard_interactivity,
                        )
                    }),
                    "layer focus decision on pointer press"
                );
            }
            let layer_under_pointer = self.pointer_contents.layer.clone();
            let _ = self.refresh_window_decorations();
            // Runtime decoration refresh can change ManagedWindow zIndex
            // (for example createWindowStack().raise() on open/focus).
            // Recompute the pointer target before SSD hit-test gating;
            // otherwise pointer_allows_window_interaction can compare
            // the newly topmost decoration against a stale client
            // surface from the previously topmost window.
            self.pointer_contents = self.pointer_contents_at(pointer.current_location());
            self.log_stack_hit_debug("button-press-after-refresh", pointer.current_location());
            self.update_decoration_hover_target(pointer.current_location());
            if button == 272 {
                self.press_decoration_active_target(pointer.current_location());
            }

            if button == 272
                && layer_under_pointer.is_none()
                && self
                    .runtime_window_move_modifier
                    .is_some_and(|modifier| modifier.matches(&self.current_keyboard_modifiers))
                && let Some(window) = self
                    .window_under_transformed(LogicalPoint::new(
                        pointer.current_location().x.floor() as i32,
                        pointer.current_location().y.floor() as i32,
                    ))
                    .map(|(window, _)| window.clone())
                && self.pointer_allows_window_interaction(
                    self.pointer_contents
                        .surface
                        .as_ref()
                        .map(|(surface, _)| surface),
                    &window,
                )
            {
                let focus_surface = self
                    .pointer_contents
                    .surface
                    .as_ref()
                    .map(|(surface, _)| surface.clone());
                let start_data = compositor_pointer_grab_start_data(
                    self.pointer_contents.surface.clone(),
                    button,
                    pointer.current_location(),
                );
                self.focus_window_at_surface(&window, focus_surface.as_ref(), serial);

                if let Some(initial_window_location) = self.space.element_location(&window) {
                    let initial_window_rect = smithay::utils::Rectangle::new(
                        initial_window_location,
                        window.geometry().size,
                    );
                    let initial_event_rect =
                        self.managed_resize_initial_rect(&window, initial_window_rect);
                    let mut grab = MoveSurfaceGrab::start(
                        start_data,
                        window,
                        initial_window_location,
                        initial_event_rect,
                        WindowMoveSourceSnapshot::Modifier,
                    );
                    grab.notify_start(self);
                    pointer.set_grab(self, grab, serial, smithay::input::pointer::Focus::Clear);
                }

                pointer.frame(self);
                let _ = self.display_handle.flush_clients();
                self.schedule_redraw();
                return;
            }

            if button == 273
                && layer_under_pointer.is_none()
                && self
                    .runtime_window_resize_modifier
                    .is_some_and(|modifier| modifier.matches(&self.current_keyboard_modifiers))
                && let Some(window) = self
                    .window_under_transformed(LogicalPoint::new(
                        pointer.current_location().x.floor() as i32,
                        pointer.current_location().y.floor() as i32,
                    ))
                    .map(|(window, _)| window.clone())
                && self.pointer_allows_window_interaction(
                    self.pointer_contents
                        .surface
                        .as_ref()
                        .map(|(surface, _)| surface),
                    &window,
                )
            {
                let focus_surface = self
                    .pointer_contents
                    .surface
                    .as_ref()
                    .map(|(surface, _)| surface.clone());
                let start_data = compositor_pointer_grab_start_data(
                    self.pointer_contents.surface.clone(),
                    button,
                    pointer.current_location(),
                );
                self.focus_window_at_surface(&window, focus_surface.as_ref(), serial);

                if let Some(initial_window_location) = self.space.element_location(&window) {
                    let initial_window_size = window.geometry().size;
                    let initial_window_rect = smithay::utils::Rectangle::new(
                        initial_window_location,
                        initial_window_size,
                    );
                    let initial_event_rect =
                        self.managed_resize_initial_rect(&window, initial_window_rect);

                    let pointer_loc = pointer.current_location();
                    let window_rect = initial_window_rect;
                    let center_x = window_rect.loc.x + window_rect.size.w / 2;
                    let center_y = window_rect.loc.y + window_rect.size.h / 2;

                    let mut edges = ResizeEdge::empty();
                    if pointer_loc.x < center_x as f64 {
                        edges |= ResizeEdge::LEFT;
                    } else {
                        edges |= ResizeEdge::RIGHT;
                    }
                    if pointer_loc.y < center_y as f64 {
                        edges |= ResizeEdge::TOP;
                    } else {
                        edges |= ResizeEdge::BOTTOM;
                    }

                    if let Some(mut grab) = ResizeSurfaceGrab::start(
                        start_data,
                        window,
                        edges,
                        initial_window_rect,
                        initial_event_rect,
                        WindowResizeSourceSnapshot::Modifier,
                    ) {
                        grab.notify_start(self);
                        pointer.set_grab(self, grab, serial, smithay::input::pointer::Focus::Clear);
                    }

                    pointer.frame(self);
                    let _ = self.display_handle.flush_clients();
                    self.schedule_redraw();
                    return;
                }
            }

            if layer_under_pointer.is_none()
                && let Some((window, hit)) = self.decoration_under(pointer.current_location())
                && self.pointer_allows_window_interaction(
                    self.pointer_contents
                        .surface
                        .as_ref()
                        .map(|(surface, _)| surface),
                    &window,
                )
            {
                let focus_surface = self
                    .pointer_contents
                    .surface
                    .as_ref()
                    .map(|(surface, _)| surface.clone());
                // `onMiddleClick` takes the press the way a button's `onClick`
                // would: no click, move or resize below it runs as well.
                let hit = (button == 274)
                    .then(|| self.middle_click_handler_at(&window, pointer.current_location()))
                    .flatten()
                    .map(|handler| {
                        DecorationHitTestResult::Action(WindowAction::RuntimeHandler(handler))
                    })
                    .unwrap_or(hit);
                self.focus_window_at_surface(&window, focus_surface.as_ref(), serial);

                match hit {
                    DecorationHitTestResult::Action(WindowAction::Close) => {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: button_state,
                                serial,
                                time: time_msec,
                            },
                        );
                        if let Err(error) =
                            crate::backend::capture_live_snapshot_for_close(self, &window)
                        {
                            warn!(
                                ?error,
                                "failed to capture decorated window before close request"
                            );
                        }
                        if let Some(toplevel) = window.toplevel() {
                            toplevel.send_close();
                        }
                    }
                    DecorationHitTestResult::Action(WindowAction::Maximize) => {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: button_state,
                                serial,
                                time: time_msec,
                            },
                        );
                        self.request_window_maximize(
                            &window,
                            true,
                            crate::ssd::WindowStateRequestSourceSnapshot::Api,
                        );
                    }
                    DecorationHitTestResult::Action(WindowAction::Unmaximize) => {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: button_state,
                                serial,
                                time: time_msec,
                            },
                        );
                        self.request_window_maximize(
                            &window,
                            false,
                            crate::ssd::WindowStateRequestSourceSnapshot::Api,
                        );
                    }
                    DecorationHitTestResult::Action(WindowAction::Minimize) => {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: button_state,
                                serial,
                                time: time_msec,
                            },
                        );
                        self.request_window_minimize(
                            &window,
                            true,
                            crate::ssd::WindowStateRequestSourceSnapshot::Api,
                        );
                    }
                    DecorationHitTestResult::Action(WindowAction::RuntimeHandler(handler_id)) => {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: button_state,
                                serial,
                                time: time_msec,
                            },
                        );

                        let window_id = self.snapshot_window(&window).id;
                        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
                        self.sync_runtime_display_state();
                        if let Ok(invocation) =
                            self.config_runtime
                                .invoke_handler(&window_id, &handler_id, now_ms)
                        {
                            self.drain_runtime_host_messages();
                            self.apply_runtime_handler_invocation(&window, &invocation);
                            // Applied whether or not the handler ran: see
                            // apply_runtime_handler_mutation.
                            self.apply_runtime_handler_mutation(invocation);
                        }
                    }
                    DecorationHitTestResult::Move => {
                        let start_data = compositor_pointer_grab_start_data(
                            self.pointer_contents.surface.clone(),
                            button,
                            pointer.current_location(),
                        );
                        if let Some(initial_window_location) = self.space.element_location(&window)
                        {
                            let initial_window_rect = smithay::utils::Rectangle::new(
                                initial_window_location,
                                window.geometry().size,
                            );
                            let initial_event_rect =
                                self.managed_resize_initial_rect(&window, initial_window_rect);
                            let mut grab = MoveSurfaceGrab::start(
                                start_data,
                                window,
                                initial_window_location,
                                initial_event_rect,
                                WindowMoveSourceSnapshot::Ssd,
                            );
                            grab.notify_start(self);
                            pointer.set_grab(
                                self,
                                grab,
                                serial,
                                smithay::input::pointer::Focus::Clear,
                            );
                        }
                    }
                    DecorationHitTestResult::Resize(edges) => {
                        let start_data = compositor_pointer_grab_start_data(
                            self.pointer_contents.surface.clone(),
                            button,
                            pointer.current_location(),
                        );
                        if let Some(initial_window_location) = self.space.element_location(&window)
                        {
                            let initial_window_size = window.geometry().size;
                            if let Some(toplevel) = window.toplevel() {
                                toplevel.with_pending_state(|state| {
                                    state.states.set(
                                        smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Resizing,
                                    );
                                });
                                toplevel.send_pending_configure();
                            }

                            let initial_window_rect = smithay::utils::Rectangle::new(
                                initial_window_location,
                                initial_window_size,
                            );
                            let initial_event_rect =
                                self.managed_resize_initial_rect(&window, initial_window_rect);

                            if let Some(mut grab) = ResizeSurfaceGrab::start(
                                start_data,
                                window,
                                resize_edges_to_grab(edges),
                                initial_window_rect,
                                initial_event_rect,
                                WindowResizeSourceSnapshot::Ssd,
                            ) {
                                grab.notify_start(self);
                                pointer.set_grab(
                                    self,
                                    grab,
                                    serial,
                                    smithay::input::pointer::Focus::Clear,
                                );
                            }
                        }
                    }
                    DecorationHitTestResult::ClientArea => {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: button_state,
                                serial,
                                time: time_msec,
                            },
                        );
                    }
                    DecorationHitTestResult::Outside => {}
                    DecorationHitTestResult::Popup => {}
                }

                pointer.frame(self);
                let _ = self.display_handle.flush_clients();
                self.schedule_redraw();
                return;
            } else if layer_under_pointer.is_none()
                && let Some((window, _loc)) = self
                    .window_under_transformed(LogicalPoint::new(
                        pointer.current_location().x.floor() as i32,
                        pointer.current_location().y.floor() as i32,
                    ))
                    .map(|(w, _)| (w.clone(), ()))
                && self.pointer_allows_window_interaction(
                    self.pointer_contents
                        .surface
                        .as_ref()
                        .map(|(surface, _)| surface),
                    &window,
                )
            {
                let focus_surface = self
                    .pointer_contents
                    .surface
                    .as_ref()
                    .map(|(surface, _)| surface.clone());
                self.focus_window_at_surface(&window, focus_surface.as_ref(), serial);
            } else if let Some(layer) = layer_under_pointer {
                if layer.can_receive_keyboard_focus() {
                    self.focus_layer_surface_if_on_demand(Some(layer));
                    self.update_keyboard_focus(serial);
                } else if layer_focus_debug_enabled() {
                    debug!(
                        layer_surface_id = layer.wl_surface().id().protocol_id(),
                        layer = ?layer.layer(),
                        keyboard_interactivity =
                            ?layer.cached_state().keyboard_interactivity,
                        "leaving keyboard focus unchanged for non-interactive layer press"
                    );
                }
            } else {
                self.focus_layer_surface_if_on_demand(None);
                self.update_keyboard_focus(serial);
            }

            if unfocused_popup_focus_debug_enabled() && button == 273 {
                let pos = pointer.current_location();
                let keyboard_focus = self
                    .seat
                    .get_keyboard()
                    .and_then(|keyboard| keyboard.current_focus())
                    .map(|surface| surface.id().protocol_id());
                let pointer_target_after = self
                    .surface_under(pos)
                    .map(|(surface, origin)| (surface.id().protocol_id(), origin));
                debug!(
                    button,
                    pointer_location = ?pos,
                    keyboard_focus_surface = ?keyboard_focus,
                    pointer_target_after = ?pointer_target_after,
                    "unfocused popup focus debug: pointer press post-focus"
                );
            }
        };

        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: button_state,
                serial,
                time: time_msec,
            },
        );
        pointer.frame(self);
        let _ = self.display_handle.flush_clients();
        // Ensure the next redraw runs so frame callbacks flow to the clients that just
        // received the button event. Without this, a button press on an idle surface
        // (e.g. clicking a noctalia bar widget) does not trigger a render, so Quickshell
        // can stall waiting for a wl_surface.frame callback before it even begins
        // rendering the popup. Cursor motion has the same effect via the PointerMotion
        // handler; doing it here keeps button and motion symmetric.
        self.schedule_redraw();
        if pointer_button_debug_enabled() {
            debug!(
                button,
                state = ?button_state,
                "pointer button forwarded and flushed"
            );
        }
        if crate::env_flag!("SHOJI_RIGHT_CLICK_TRACE") && button == 273 {
            debug!(
                state = ?button_state,
                pointer_location = ?pointer.current_location(),
                "right click trace: button forwarded and flushed"
            );
        }
    }

    /// Maps the tablet's surface onto the output the pointer is on, so the pen
    /// never moves the pointer (and the focus following it) to another output.
    /// A stroke stays on the output it began on, wherever the mouse goes.
    fn tablet_tool_location<I: InputBackend, E: TabletToolEvent<I>>(
        &self,
        event: &E,
    ) -> Option<Point<f64, Logical>> {
        let outputs = || {
            self.space
                .outputs()
                .filter_map(|output| self.space.output_geometry(output))
        };
        let stroke_output = self
            .tablet_strokes
            .get(&event.tool())
            .and_then(|stroke| self.space.output_geometry(stroke.output.as_ref()?));
        let output = match stroke_output {
            Some(output) => output,
            None => {
                // A pointer in a gap of the layout counts as on the nearest output.
                let pointer = constrain_pointer_location_to_outputs(
                    self.seat.get_pointer()?.current_location(),
                    outputs(),
                )?;
                outputs().find(|geometry| geometry.contains(pointer.to_i32_floor()))?
            }
        };
        // The tablet's far edges map onto the first pixel past the output, which
        // may belong to its neighbour.
        constrain_pointer_location_to_outputs(
            event.position_transformed(output.size) + output.loc.to_f64(),
            [output],
        )
    }

    /// Moves the pointer (and therefore the compositor's cursor) to the tablet
    /// tool position.
    fn tablet_pointer_motion(
        &mut self,
        tool: &TabletToolDescriptor,
        pos: Point<f64, Logical>,
        time_msec: u32,
        time_usec: u64,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if self.active_pointer_lock_focus(&pointer).is_some() {
            return;
        }
        self.tablet_pointer_tool = Some(tool.clone());
        let previous_pos = pointer.current_location();
        if self.runtime_input_grab.is_some() {
            self.input_grab_pointer_motion(previous_pos, pos, time_msec);
            return;
        }
        // The tip's click can start a drag or a move, whose grab wants what is
        // under the pointer, as with a mouse.
        let clicking = pointer
            .with_grab(|_, grab| grab.is::<ClickGrab<ShojiWM>>())
            .unwrap_or(true);
        let stroke = self.tablet_strokes.get(tool).filter(|_| clicking);
        let drawing = stroke.is_some();
        let stroke_surface = stroke.and_then(|stroke| stroke.surface.clone());
        let serial = SERIAL_COUNTER.next_serial();
        if self.session_lock_active && !drawing {
            self.forward_locked_pointer_motion(pos, serial, time_msec);
            return;
        }
        let mut contents = self.pointer_contents_at(pos);
        if drawing {
            contents.surface = stroke_surface
                .filter(|(surface, _)| surface.is_alive())
                .map(|stroke| match contents.surface {
                    Some(under) if under.0 == stroke.0 => under,
                    _ => stroke,
                });
            contents.layer = contents
                .surface
                .as_ref()
                .and_then(|(surface, _)| self.layer_surface_for_hit_surface(surface));
        }
        self.pointer_contents = contents;
        // A grab (a drag, a move, a popup's) takes what is under the pen as it
        // would under the mouse.
        let focus = if pointer.is_grabbed() {
            self.pointer_contents.surface.clone()
        } else {
            self.pointer_focus_for(self.pointer_contents.surface.clone())
        };
        pointer.motion(
            self,
            focus,
            &MotionEvent {
                location: pos,
                serial,
                time: time_msec,
            },
        );
        pointer.frame(self);
        // A stroke that runs over another window must not hover it, and the
        // config must not focus it.
        if !drawing {
            self.queue_pointer_move_dispatch(previous_pos, pos, time_msec);
            self.update_pointer_regions(pos, Point::default(), time_msec);
            self.update_decoration_hover_target(pos);
            if !pointer.is_grabbed() {
                self.update_decoration_cursor_icon(pos);
            }
        }
        self.note_pointer_input_for_latency(time_usec);
        self.request_redraw_for_pointer_motion();
    }

    /// Every axis the tool has, not only those that changed: a surface the pen
    /// comes to in the middle of its way knows none of them.
    fn tablet_axis_frame<I: InputBackend, E: TabletToolEvent<I>>(event: &E) -> TabletAxisFrame {
        let capabilities = event.tool().capabilities;
        let has = |capability| capabilities.contains(capability);
        TabletAxisFrame {
            pressure: has(TabletToolCapabilities::PRESSURE).then(|| event.pressure()),
            distance: has(TabletToolCapabilities::DISTANCE).then(|| event.distance()),
            tilt: has(TabletToolCapabilities::TILT).then(|| event.tilt()),
            rotation: has(TabletToolCapabilities::ROTATION).then(|| event.rotation()),
            slider: has(TabletToolCapabilities::SLIDER).then(|| event.slider_position()),
            // A movement, not a position.
            wheel: event
                .wheel_has_changed()
                .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
        }
    }

    /// The tool and the position and axes any of its events carries, up to the
    /// `frame` the caller sends. `None` while there is no output to be on.
    fn tablet_tool_moved<I: InputBackend, E: TabletToolEvent<I>>(
        &mut self,
        event: &E,
    ) -> Option<TabletToolHandle<Self>> {
        let location = self.tablet_tool_location::<I, _>(event)?;
        let time = event.time_msec();
        let descriptor = event.tool();
        let tablet_seat = self.seat.tablet_seat();
        let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&event.device()))?;
        let dh = self.display_handle.clone();
        let tool = tablet_seat
            .get_tool(&descriptor)
            .unwrap_or_else(|| tablet_seat.add_wp_tool(self, &dh, &descriptor));

        self.tablet_pointer_motion(&descriptor, location, time, event.time());

        // The rest of a stroke whose client lost it is nobody's.
        let orphaned = self.tablet_strokes.get(&descriptor).is_some_and(|stroke| {
            !tool.is_grabbed()
                || stroke
                    .surface
                    .as_ref()
                    .is_some_and(|(surface, _)| !surface.is_alive())
        });
        let under = if orphaned || self.runtime_input_grab.is_some() {
            None
        } else {
            self.pointer_contents_at(location).surface
        };
        let serial = SERIAL_COUNTER.next_serial();
        let axes = Self::tablet_axis_frame::<I, _>(event);
        if tool.current_tablet().is_some() {
            tool.motion(
                self,
                under,
                &TabletMotionEvent {
                    location,
                    serial,
                    time,
                },
            );
            tool.axis(self, axes);
        } else {
            // Coming into range, or back when there was no output for it then.
            tool.proximity_in(
                self,
                under,
                tablet,
                &TabletProximityInEvent {
                    location,
                    axis: Some(axes),
                    serial,
                    time,
                },
            );
        }
        Some(tool)
    }

    /// The tablet tool of `descriptor`, if it is in range.
    fn tablet_tool_in_range(
        &self,
        descriptor: &TabletToolDescriptor,
    ) -> Option<TabletToolHandle<Self>> {
        self.seat
            .tablet_seat()
            .get_tool(descriptor)
            .filter(|tool| tool.current_tablet().is_some())
    }

    fn on_tablet_tool_proximity<I: InputBackend>(&mut self, event: &I::TabletToolProximityEvent) {
        let time = event.time_msec();
        match event.state() {
            ProximityState::In => {
                if let Some(tool) = self.tablet_tool_moved::<I, _>(event) {
                    tool.frame(self, time);
                }
            }
            ProximityState::Out => {
                let descriptor = event.tool();
                if let Some(tool) = self.tablet_tool_in_range(&descriptor) {
                    let serial = SERIAL_COUNTER.next_serial();
                    tool.proximity_out(self, &TabletProximityOutEvent { serial, time });
                    tool.frame(self, time);
                }
                self.end_tablet_stroke(&descriptor, time);
                // The pen no longer drives the pointer: its window gets the pointer back.
                if self.tablet_pointer_tool.as_ref() == Some(&descriptor) {
                    self.tablet_pointer_tool = None;
                    self.refresh_pointer_focus(time);
                }
            }
        }
    }

    fn on_tablet_tool_axis<I: InputBackend>(&mut self, event: &I::TabletToolAxisEvent) {
        if let Some(tool) = self.tablet_tool_moved::<I, _>(event) {
            tool.frame(self, event.time_msec());
        }
    }

    fn on_tablet_tool_tip<I: InputBackend>(&mut self, event: &I::TabletToolTipEvent) {
        let time = event.time_msec();
        let descriptor = event.tool();
        // libinput sends no axis event for what else changed as the tip landed
        // or lifted.
        self.tablet_tool_moved::<I, _>(event);
        let tool = self.tablet_tool_in_range(&descriptor);
        let serial = SERIAL_COUNTER.next_serial();
        match event.tip_state() {
            TabletToolTipState::Down => {
                let location = tool.as_ref().and_then(|tool| tool.current_location());
                let surface = location.filter(|_| self.runtime_input_grab.is_none());
                let surface =
                    surface.and_then(|location| self.pointer_contents_at(location).surface);
                let output = location.and_then(|location| self.output_at_point(location));
                if let Some(tool) = &tool {
                    tool.down(self, &TabletDownEvent { serial, time });
                    tool.frame(self, time);
                }
                let stroke = TabletStroke {
                    output,
                    surface,
                    press: None,
                };
                self.tablet_strokes.insert(descriptor.clone(), stroke);
                if tool.is_some() {
                    let press = self.press_tablet_tip(&descriptor, time);
                    if let Some(stroke) = self.tablet_strokes.get_mut(&descriptor) {
                        stroke.press = Some(press);
                    }
                }
            }
            TabletToolTipState::Up => {
                if let Some(tool) = &tool {
                    tool.up(self, &TabletUpEvent { serial, time });
                    // The up can hand the pen to the surface now under it.
                    tool.axis(self, Self::tablet_axis_frame::<I, _>(event));
                    tool.frame(self, time);
                }
                self.end_tablet_stroke(&descriptor, time);
            }
        }
    }

    fn on_tablet_tool_button<I: InputBackend>(&mut self, event: &I::TabletToolButtonEvent) {
        let time = event.time_msec();
        let serial = SERIAL_COUNTER.next_serial();
        let Some(tool) = self.tablet_tool_in_range(&event.tool()) else {
            return;
        };
        tool.button(
            self,
            &TabletButtonEvent {
                serial,
                button: event.button(),
                state: event.button_state(),
                time,
            },
        );
        tool.frame(self, time);
    }

    /// What the tip's landing presses. A client that takes tablet input hears the
    /// tool's own down, and only it: the left button too would make every tap a
    /// second click and every stroke a second device's. Elsewhere the tip is the
    /// left button, through the mouse's own path: a window's decoration, a
    /// binding, a client without tablet input, and a grab of the pointer (a
    /// popup's, which takes the press inside it and dismisses itself outside).
    fn press_tablet_tip(&mut self, tool: &TabletToolDescriptor, time_msec: u32) -> TipPress {
        if let Some(grab_id) = self.runtime_input_grab.as_ref().map(|grab| grab.id) {
            self.modifier_tap.interrupt();
            self.input_grab_pointer_button(BTN_LEFT, ButtonState::Pressed, time_msec);
            return TipPress::Config(grab_id);
        }
        let pointer = self.seat.get_pointer().unwrap();
        let location = pointer.current_location();
        let takes_tablet = self
            .pointer_contents_at(location)
            .surface
            .is_some_and(|(surface, _)| self.tablet_client_accepts(tool, &surface));
        if pointer.is_grabbed() || !takes_tablet {
            self.pointer_button_input(
                TABLET_TIP_DEVICE_ID.to_owned(),
                BTN_LEFT,
                ButtonState::Pressed,
                time_msec,
            );
            return TipPress::Pointer;
        }
        // Focused as a click focuses.
        self.modifier_tap.interrupt();
        let serial = SERIAL_COUNTER.next_serial();
        if self.session_lock_active {
            self.focus_session_lock_surface(serial);
        } else {
            self.focus_under_tablet_tip(location, serial);
        }
        TipPress::Tablet
    }

    fn release_tablet_tip(&mut self, press: TipPress, time_msec: u32) {
        match press {
            TipPress::Tablet => {}
            TipPress::Pointer => {
                let key = (TABLET_TIP_DEVICE_ID.to_owned(), BTN_LEFT);
                if self.runtime_input_grab.is_some() {
                    // The grab began during the stroke and never saw its press:
                    // only the pointer's implicit grab hears the release.
                    if !self.consumed_pointer_buttons.remove(&key) {
                        let serial = SERIAL_COUNTER.next_serial();
                        self.tablet_tip_button(ButtonState::Released, serial, time_msec);
                    }
                } else {
                    self.pointer_button_input(key.0, BTN_LEFT, ButtonState::Released, time_msec);
                }
            }
            // The release drops what the drag carries.
            TipPress::Drag => {
                let serial = SERIAL_COUNTER.next_serial();
                self.tablet_tip_button(ButtonState::Released, serial, time_msec);
            }
            // A grab that has ended gets no release, nor does the one after it.
            TipPress::Config(grab_id) => {
                if self
                    .runtime_input_grab
                    .as_ref()
                    .is_some_and(|grab| grab.id == grab_id)
                {
                    self.input_grab_pointer_button(BTN_LEFT, ButtonState::Released, time_msec);
                }
            }
        }
    }

    /// Whether the client of `surface` takes the input of tablet `tool` itself.
    fn tablet_client_accepts(&self, tool: &TabletToolDescriptor, surface: &WlSurface) -> bool {
        let Some(client) = surface.client() else {
            return false;
        };
        self.seat
            .tablet_seat()
            .get_tool(tool)
            .is_some_and(|tool| tool.client_tools(&client).next().is_some())
    }

    /// The pointer's focus for what is under it. While a pen drives the pointer,
    /// a client that takes the pen's own events does not get the pointer too: it
    /// would see each of them twice, from two devices.
    pub(crate) fn pointer_focus_for(
        &self,
        under: Option<(WlSurface, Point<f64, Logical>)>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let Some(tool) = self.tablet_pointer_tool.as_ref() else {
            return under;
        };
        under.filter(|(surface, _)| !self.tablet_client_accepts(tool, surface))
    }

    /// A client started a drag with the tip of the tool whose grab has
    /// `serial`. The drag runs on the pointer, which the pen moves; the rest of
    /// the stroke reaches no client, and the tip's release drops.
    pub(crate) fn tablet_drag_start_data(
        &mut self,
        serial: Serial,
    ) -> Option<PointerGrabStartData<ShojiWM>> {
        let tool = self
            .seat
            .tablet_seat()
            .with_tools(|tools| tools.values().find(|tool| tool.has_grab(serial)).cloned())?;
        let start = tool.grab_start_data()?;
        let stroke = self.tablet_strokes.get_mut(tool.descriptor())?;
        stroke.surface = None;
        stroke.press = Some(TipPress::Drag);
        let time = self.input_grab_now_ms() as u32;
        self.take_tablet_tool_from_client(&tool, time);
        Some(PointerGrabStartData {
            focus: start.focus,
            button: BTN_LEFT,
            location: start.location,
        })
    }

    fn tablet_tip_button(&mut self, state: ButtonState, serial: Serial, time: u32) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.button(
            self,
            &ButtonEvent {
                button: BTN_LEFT,
                state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.schedule_redraw();
    }

    fn focus_under_tablet_tip(&mut self, location: Point<f64, Logical>, serial: Serial) {
        let contents = self.pointer_contents_at(location);
        if let Some(layer) = contents.layer {
            if layer.can_receive_keyboard_focus() {
                self.focus_layer_surface_if_on_demand(Some(layer));
                self.update_keyboard_focus(serial);
            }
            return;
        }
        let surface = contents.surface.map(|(surface, _)| surface);
        let position = location.to_i32_floor();
        let window = self
            .window_under_transformed(LogicalPoint::new(position.x, position.y))
            .map(|(window, _)| window.clone());
        if let Some(window) = window
            && self.pointer_allows_window_interaction(surface.as_ref(), &window)
        {
            self.focus_window_at_surface(&window, surface.as_ref(), serial);
        }
    }

    /// The tip is off the tablet: the pointer goes to what is under it now.
    fn end_tablet_stroke(&mut self, tool: &TabletToolDescriptor, time_msec: u32) {
        if let Some(stroke) = self.tablet_strokes.remove(tool) {
            if let Some(press) = stroke.press {
                self.release_tablet_tip(press, time_msec);
            }
            self.refresh_pointer_focus(time_msec);
        }
    }

    /// Takes every pen from its client, ending the stroke it draws. The rest of
    /// the stroke reaches no client.
    pub(crate) fn take_tablet_tools_from_clients(&mut self) {
        let time = self.input_grab_now_ms() as u32;
        let tools: Vec<_> = self
            .seat
            .tablet_seat()
            .with_tools(|tools| tools.values().cloned().collect());
        for tool in tools {
            self.take_tablet_tool_from_client(&tool, time);
        }
        let presses: Vec<_> = self
            .tablet_strokes
            .values_mut()
            .filter_map(|stroke| {
                stroke.surface = None;
                stroke.press.take()
            })
            .collect();
        for press in presses {
            self.release_tablet_tip(press, time);
        }
    }

    /// Takes `tool` from the client it is over and ends its implicit grab.
    fn take_tablet_tool_from_client(&mut self, tool: &TabletToolHandle<Self>, time: u32) {
        let Some(location) = tool.current_location() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        // Before the grab ends: its end goes back to what the last motion
        // was over.
        tool.motion(
            self,
            None,
            &TabletMotionEvent {
                location,
                serial,
                time,
            },
        );
        tool.unset_grab(self, serial, time);
        tool.frame(self, time);
    }

    pub(crate) fn apply_runtime_window_actions(&mut self, actions: Vec<RuntimeWindowAction>) {
        for runtime_action in actions {
            if matches!(
                runtime_action.action,
                crate::ssd::WaylandWindowAction::FinalizeClose
            ) {
                self.prune_window_shader_pipeline_caches(&runtime_action.window_id);
                self.closing_window_snapshots
                    .remove(&runtime_action.window_id);
                self.live_window_snapshots.remove(&runtime_action.window_id);
                self.live_window_snapshot_trackers
                    .remove(&runtime_action.window_id);
                self.complete_window_snapshots
                    .remove(&runtime_action.window_id);
                self.complete_window_snapshot_trackers
                    .remove(&runtime_action.window_id);
                self.windows_ready_for_decoration
                    .remove(&runtime_action.window_id);
                self.pending_initial_focus_window_ids
                    .remove(&runtime_action.window_id);
                self.pending_xdg_state_configure_window_ids
                    .remove(&runtime_action.window_id);
                self.snapshot_dirty_window_ids
                    .remove(&runtime_action.window_id);
                let _ = self.config_runtime.window_closed(&runtime_action.window_id);
                self.runtime_dirty_window_ids
                    .remove(&runtime_action.window_id);
                self.runtime_managed_only_window_ids
                    .remove(&runtime_action.window_id);
                self.runtime_node_only_window_ids
                    .remove(&runtime_action.window_id);
                self.schedule_redraw();
                continue;
            }

            match runtime_action.action {
                crate::ssd::WaylandWindowAction::ScheduleAnimation => {
                    if let Some(animation) = runtime_action.animation {
                        self.schedule_managed_window_animation(runtime_action.window_id, animation);
                    }
                    continue;
                }
                crate::ssd::WaylandWindowAction::CancelAnimation => {
                    self.cancel_managed_window_animation(
                        &runtime_action.window_id,
                        runtime_action.channel.as_deref(),
                    );
                    continue;
                }
                _ => {}
            }

            let target_window = self
                .space
                .elements()
                .find(|window| self.snapshot_window(window).id == runtime_action.window_id)
                .cloned();

            let Some(window) = target_window else {
                continue;
            };

            match runtime_action.action {
                crate::ssd::WaylandWindowAction::Close => {
                    if let Err(error) =
                        crate::backend::capture_live_snapshot_for_close(self, &window)
                    {
                        warn!(
                            window_id = runtime_action.window_id,
                            ?error,
                            "failed to capture runtime window before close request"
                        );
                    }
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.send_close();
                    }
                }
                crate::ssd::WaylandWindowAction::Maximize => {
                    self.request_window_maximize(
                        &window,
                        true,
                        crate::ssd::WindowStateRequestSourceSnapshot::Api,
                    );
                }
                crate::ssd::WaylandWindowAction::Unmaximize => {
                    self.request_window_maximize(
                        &window,
                        false,
                        crate::ssd::WindowStateRequestSourceSnapshot::Api,
                    );
                }
                crate::ssd::WaylandWindowAction::Focus => {
                    let serial = SERIAL_COUNTER.next_serial();
                    self.focus_window(&window, serial);
                }
                crate::ssd::WaylandWindowAction::Unfocus => self.unfocus_window(&window),
                crate::ssd::WaylandWindowAction::FocusOnRequest => {
                    // The config answers for the pick, as a taskbar's client
                    // does for its own: the window counts as used, and the
                    // ordering of windows nobody has used yet does not
                    // refuse it.
                    self.note_window_user_input(&window);
                    let previous = std::mem::replace(&mut self.user_input_in_flight, true);
                    self.focus_window(&window, SERIAL_COUNTER.next_serial());
                    self.user_input_in_flight = previous;
                }
                crate::ssd::WaylandWindowAction::FinalizeClose => {}
                crate::ssd::WaylandWindowAction::ScheduleAnimation
                | crate::ssd::WaylandWindowAction::CancelAnimation => {}
                crate::ssd::WaylandWindowAction::Minimize => {
                    self.request_window_minimize(
                        &window,
                        true,
                        crate::ssd::WindowStateRequestSourceSnapshot::Api,
                    );
                }
                crate::ssd::WaylandWindowAction::Fullscreen => {
                    self.request_window_fullscreen(
                        &window,
                        true,
                        None,
                        crate::ssd::WindowStateRequestSourceSnapshot::Api,
                    );
                }
                crate::ssd::WaylandWindowAction::Unfullscreen => {
                    self.request_window_fullscreen(
                        &window,
                        false,
                        None,
                        crate::ssd::WindowStateRequestSourceSnapshot::Api,
                    );
                }
            }
        }
    }
}

/// `(protocol id, local point, serial, is_popup, owning-window info)`.
type SurfaceHitDebugInfo = (
    u32,
    smithay::utils::Point<f64, smithay::utils::Logical>,
    u32,
    bool,
    Option<(usize, String, String, Option<String>, i32)>,
);

impl ShojiWM {
    pub(crate) fn request_window_maximize(
        &mut self,
        window: &smithay::desktop::Window,
        maximized: bool,
        source: crate::ssd::WindowStateRequestSourceSnapshot,
    ) -> bool {
        let snapshot = self.snapshot_window(window);
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        let event = crate::ssd::WindowMaximizeRequestEventSnapshot {
            maximized,
            source,
            timestamp: now_ms,
        };
        tracing::info!(
            window_id = %snapshot.id,
            title = %snapshot.title,
            app_id = ?snapshot.app_id,
            maximized,
            source = ?source,
            "runtime window maximize request dispatch"
        );
        let invoked = self.invoke_window_maximize_request_event(&snapshot, &event, now_ms);
        if invoked {
            self.set_xdg_maximized_hint(window, &snapshot.id, maximized);
        }
        tracing::info!(
            window_id = %snapshot.id,
            invoked,
            "runtime window maximize request result"
        );
        invoked
    }

    fn set_xdg_maximized_hint(
        &mut self,
        window: &smithay::desktop::Window,
        window_id: &str,
        maximized: bool,
    ) {
        let Some(toplevel) = window.toplevel() else {
            return;
        };

        // Never advertise Maximized alongside Fullscreen. xwayland-satellite
        // mirrors every configured state into `_NET_WM_STATE`, and SDL2 turns a
        // MAXIMIZED atom appearing on a fullscreen window into a
        // SDL_WINDOWEVENT_MAXIMIZED (then RESTORED when the game strips it
        // again) — Unity reacts to those by re-deriving its own screen mode,
        // and once its idea of "fullscreen" diverges from SDL's flag its
        // toggle becomes a no-op inside SDL_SetWindowFullscreen. The config's
        // maximized flag survives fullscreen on its own; the protocol state is
        // restored by `prepare_xdg_fullscreen_hint` when fullscreen ends.
        let fullscreen = toplevel
            .with_pending_state(|state| state.states.contains(xdg_toplevel::State::Fullscreen));
        if fullscreen {
            if maximized {
                self.fullscreen_suppressed_maximized_window_ids
                    .insert(window_id.to_string());
                return;
            }
            self.fullscreen_suppressed_maximized_window_ids
                .remove(window_id);
        }

        let changed = toplevel.with_pending_state(|state| {
            let was_maximized = state.states.contains(xdg_toplevel::State::Maximized);
            if maximized {
                state.states.set(xdg_toplevel::State::Maximized);
            } else {
                state.states.unset(xdg_toplevel::State::Maximized);
            }
            was_maximized != maximized
        });

        if changed {
            self.pending_xdg_state_configure_window_ids
                .insert(window_id.to_string());
            // Only update the xdg state here. ManagedWindow remains the geometry source of truth;
            // when the TS listener changes <ManagedWindow rect>, apply_managed_window_rects sends
            // the configure containing both the TS-selected size and this Maximized state. Sending
            // an immediate state-only configure would let clients observe "maximized at old size",
            // which can make Chromium/Electron stretch an old buffer for one configure cycle.
            if !self.runtime_poll_dirty {
                self.pending_xdg_state_configure_window_ids
                    .remove(window_id);
                toplevel.send_pending_configure();
            }
            self.schedule_redraw();
        }
    }

    pub(crate) fn request_window_fullscreen(
        &mut self,
        window: &smithay::desktop::Window,
        fullscreen: bool,
        output_name: Option<String>,
        source: crate::ssd::WindowStateRequestSourceSnapshot,
    ) -> bool {
        let snapshot = self.snapshot_window(window);
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        let event = crate::ssd::WindowFullscreenRequestEventSnapshot {
            fullscreen,
            output_name,
            source,
            timestamp: now_ms,
        };
        tracing::info!(
            window_id = %snapshot.id,
            title = %snapshot.title,
            app_id = ?snapshot.app_id,
            fullscreen,
            source = ?source,
            "runtime window fullscreen request dispatch"
        );
        // The runtime listener may synchronously focus the window or apply an animation. Those
        // actions can refresh ManagedWindow immediately, so stage the protocol state first. This
        // keeps that refresh from sending a configure with the new rect and the old Fullscreen
        // state. If no listener accepts the request, restore the pending state below.
        let xdg_state_changed = self.prepare_xdg_fullscreen_hint(window, &snapshot.id, fullscreen);
        let invoked = self.invoke_window_fullscreen_request_event(&snapshot, &event, now_ms);
        self.finish_xdg_fullscreen_hint(
            window,
            &snapshot.id,
            fullscreen,
            xdg_state_changed,
            invoked,
        );
        // A client's own request gets its configure before the client's next `wl_display.sync`
        // is answered, rather than at the next frame's refresh. SDL3 treats the fullscreen
        // change as settled at that sync: Moonlight checks the fullscreen flag right after and
        // only inhibits the compositor's shortcuts if it is set.
        if source == crate::ssd::WindowStateRequestSourceSnapshot::ClientCsd
            && self
                .pending_xdg_state_configure_window_ids
                .contains(&snapshot.id)
        {
            let _ = self.refresh_window_decorations();
        }
        tracing::info!(
            window_id = %snapshot.id,
            invoked,
            "runtime window fullscreen request result"
        );
        invoked
    }

    fn prepare_xdg_fullscreen_hint(
        &mut self,
        window: &smithay::desktop::Window,
        window_id: &str,
        fullscreen: bool,
    ) -> bool {
        let Some(toplevel) = window.toplevel() else {
            return false;
        };

        let restore_maximized = !fullscreen
            && self
                .fullscreen_suppressed_maximized_window_ids
                .remove(window_id);
        let mut suppressed_maximized = false;
        let changed = toplevel.with_pending_state(|state| {
            let was_fullscreen = state.states.contains(xdg_toplevel::State::Fullscreen);
            if fullscreen {
                state.states.set(xdg_toplevel::State::Fullscreen);
                // See `set_xdg_maximized_hint`: Maximized is withheld while
                // fullscreen and handed back on the way out.
                if state.states.contains(xdg_toplevel::State::Maximized) {
                    state.states.unset(xdg_toplevel::State::Maximized);
                    suppressed_maximized = true;
                }
            } else {
                state.states.unset(xdg_toplevel::State::Fullscreen);
                if restore_maximized {
                    state.states.set(xdg_toplevel::State::Maximized);
                }
            }
            was_fullscreen != fullscreen
        });
        if suppressed_maximized {
            self.fullscreen_suppressed_maximized_window_ids
                .insert(window_id.to_string());
        }

        if changed {
            self.pending_xdg_state_configure_window_ids
                .insert(window_id.to_string());
        }

        changed
    }

    fn finish_xdg_fullscreen_hint(
        &mut self,
        window: &smithay::desktop::Window,
        window_id: &str,
        fullscreen: bool,
        changed: bool,
        invoked: bool,
    ) {
        if !changed {
            return;
        }
        let Some(toplevel) = window.toplevel() else {
            self.pending_xdg_state_configure_window_ids
                .remove(window_id);
            return;
        };

        if !invoked {
            let restore_maximized = fullscreen
                && self
                    .fullscreen_suppressed_maximized_window_ids
                    .remove(window_id);
            toplevel.with_pending_state(|state| {
                if fullscreen {
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                    if restore_maximized {
                        state.states.set(xdg_toplevel::State::Maximized);
                    }
                } else {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                }
            });
            self.pending_xdg_state_configure_window_ids
                .remove(window_id);
            return;
        }

        // ManagedWindow remains the geometry source of truth. Usually its synchronous refresh
        // consumes this marker and sends one configure containing both state and size. If the
        // listener changed no geometry, finish with a state-only configure instead.
        if !self.runtime_poll_dirty
            && self
                .pending_xdg_state_configure_window_ids
                .remove(window_id)
        {
            toplevel.send_pending_configure();
        }
        self.schedule_redraw();
    }

    pub(crate) fn request_window_minimize(
        &mut self,
        window: &smithay::desktop::Window,
        minimized: bool,
        source: crate::ssd::WindowStateRequestSourceSnapshot,
    ) -> bool {
        let snapshot = self.snapshot_window(window);
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        let event = crate::ssd::WindowMinimizeRequestEventSnapshot {
            minimized,
            source,
            timestamp: now_ms,
        };
        tracing::info!(
            window_id = %snapshot.id,
            title = %snapshot.title,
            app_id = ?snapshot.app_id,
            minimized,
            source = ?source,
            "runtime window minimize request dispatch"
        );
        let invoked = self.invoke_window_minimize_request_event(&snapshot, &event, now_ms);
        tracing::info!(
            window_id = %snapshot.id,
            invoked,
            "runtime window minimize request result"
        );
        invoked
    }

    pub(crate) fn request_window_activate(
        &mut self,
        window: &smithay::desktop::Window,
        source: crate::ssd::WindowActivateRequestSourceSnapshot,
    ) -> bool {
        // Do NOT pre-dispatch an unminimize here: the TS activate handler owns
        // the restore (its own `wasMinimized` branch) and must observe the
        // pre-activate minimized state. Restoring first made a dock click on a
        // minimized window look like "activate an unminimized, still-focused
        // window", which the minimize-raise toggle then immediately
        // re-minimized (visible as a one-frame flash of the window).
        let snapshot = self.snapshot_window(window);
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        let event = crate::ssd::WindowActivateRequestEventSnapshot {
            source,
            timestamp: now_ms,
        };
        tracing::info!(
            window_id = %snapshot.id,
            title = %snapshot.title,
            app_id = ?snapshot.app_id,
            source = ?source,
            "runtime window activate request dispatch"
        );
        let invoked = self.invoke_window_activate_request_event(&snapshot, &event, now_ms);
        tracing::info!(
            window_id = %snapshot.id,
            invoked,
            "runtime window activate request result"
        );
        invoked
    }

    fn surface_has_popup_ancestor(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> bool {
        let mut current = Some(surface.clone());
        while let Some(candidate) = current {
            if self.popups.find_popup(&candidate).is_some() {
                return true;
            }
            current = smithay::wayland::compositor::get_parent(&candidate);
        }
        false
    }

    fn surface_is_over_window_non_popup_tree(
        &self,
        top_surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        window: &smithay::desktop::Window,
    ) -> bool {
        if self.surface_has_popup_ancestor(top_surface) {
            return false;
        }

        let mut root = top_surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }

        window
            .toplevel()
            .is_some_and(|toplevel| toplevel.wl_surface() == &root)
    }

    fn non_popup_window_for_surface(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> Option<smithay::desktop::Window> {
        if self.surface_has_popup_ancestor(surface) {
            return None;
        }

        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }

        self.space
            .elements()
            .find(|window| {
                window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == &root)
                    || window
                        .x11_surface()
                        .and_then(|x11| x11.wl_surface())
                        .as_ref()
                        == Some(&root)
            })
            .cloned()
    }

    pub(crate) fn window_for_pointer_surface(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> Option<smithay::desktop::Window> {
        let mut root = Self::surface_root(surface);
        if let Some(popup_root) = self
            .popups
            .find_popup(surface)
            .or_else(|| self.popups.find_popup(&root))
            .and_then(|popup| smithay::desktop::find_popup_root_surface(&popup).ok())
        {
            root = popup_root;
        }

        self.space
            .elements()
            .find(|window| {
                window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == &root)
                    || window
                        .x11_surface()
                        .and_then(|x11| x11.wl_surface())
                        .as_ref()
                        == Some(&root)
            })
            .cloned()
    }

    fn surface_root(
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> smithay::reexports::wayland_server::protocol::wl_surface::WlSurface {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }
        root
    }

    fn surface_owner_debug(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> Option<(usize, String, String, Option<String>, i32)> {
        let root = Self::surface_root(surface);
        self.windows_top_to_bottom()
            .into_iter()
            .enumerate()
            .find_map(|(stack_index, window)| {
                let owns_root = window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == &root)
                    || window
                        .x11_surface()
                        .and_then(|x11| x11.wl_surface())
                        .as_ref()
                        == Some(&root);
                owns_root.then(|| {
                    let snapshot = self.snapshot_window(window);
                    (
                        stack_index,
                        snapshot.id,
                        snapshot.title,
                        snapshot.app_id,
                        self.managed_window_z_index(window),
                    )
                })
            })
    }

    fn surface_is_window_root_for_debug(
        window: &smithay::desktop::Window,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> bool {
        window
            .toplevel()
            .is_some_and(|toplevel| toplevel.wl_surface() == surface)
            || window
                .x11_surface()
                .and_then(|x11| x11.wl_surface())
                .as_ref()
                == Some(surface)
    }

    fn surface_hit_debug(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        origin: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> SurfaceHitDebugInfo {
        (
            surface.id().protocol_id(),
            origin,
            Self::surface_root(surface).id().protocol_id(),
            self.surface_has_popup_ancestor(surface),
            self.surface_owner_debug(surface),
        )
    }

    fn window_is_at_or_below(
        &self,
        candidate: &smithay::desktop::Window,
        target: &smithay::desktop::Window,
    ) -> bool {
        for window in self.windows_top_to_bottom() {
            if window == target {
                return true;
            }
            if window == candidate {
                return false;
            }
        }
        false
    }

    pub(crate) fn pointer_allows_window_interaction(
        &self,
        pointer_surface: Option<
            &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        >,
        window: &smithay::desktop::Window,
    ) -> bool {
        if self.pointer_contents.layer.is_some() {
            return false;
        }

        match pointer_surface {
            Some(surface) => {
                if self.surface_has_popup_ancestor(surface) {
                    return false;
                }
                self.surface_is_over_window_non_popup_tree(surface, window)
                    || self
                        .non_popup_window_for_surface(surface)
                        .is_some_and(|surface_window| {
                            self.window_is_at_or_below(&surface_window, window)
                        })
            }
            None => true,
        }
    }

    fn log_stack_hit_debug(
        &self,
        label: &'static str,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        if !stack_hit_debug_enabled() {
            return;
        }

        let logical_pos = LogicalPoint::new(pos.x.floor() as i32, pos.y.floor() as i32);
        let pointer_surface = self
            .pointer_contents
            .surface
            .as_ref()
            .map(|(surface, origin)| (surface.id().protocol_id(), *origin));
        let pointer_surface_detail = self
            .pointer_contents
            .surface
            .as_ref()
            .map(|(surface, origin)| self.surface_hit_debug(surface, *origin));
        let fresh_surface = self
            .surface_under(pos)
            .map(|(surface, origin)| (surface.id().protocol_id(), origin));
        let fresh_surface_detail = self
            .surface_under(pos)
            .map(|(surface, origin)| self.surface_hit_debug(&surface, origin));
        let decoration_under = self.decoration_under(pos).map(|(window, hit)| {
            let snapshot = self.snapshot_window(&window);
            let allowed = self.pointer_allows_window_interaction(
                self.pointer_contents
                    .surface
                    .as_ref()
                    .map(|(surface, _)| surface),
                &window,
            );
            (
                snapshot.id,
                snapshot.title,
                snapshot.app_id,
                self.managed_window_z_index(&window),
                hit,
                allowed,
            )
        });
        let surface_hits_by_window = self
            .windows_top_to_bottom()
            .into_iter()
            .enumerate()
            .filter_map(|(stack_index, window)| {
                let snapshot = self.snapshot_window(window);
                let location = self.space.element_location(window)?;
                let local_pos = if let Some(decoration) = self.window_decorations.get(window) {
                    if !self.decoration_allows_input_at(decoration, pos) {
                        return None;
                    }
                    inverse_transform_point(
                        pos,
                        decoration.layout.root.rect,
                        decoration.visual_transform,
                    ) - location.to_f64()
                } else {
                    pos - location.to_f64()
                };
                let (surface, loc) = window.surface_under(local_pos, WindowSurfaceType::ALL)?;
                Some((
                    stack_index,
                    snapshot.id,
                    snapshot.title,
                    snapshot.app_id,
                    self.managed_window_z_index(window),
                    local_pos,
                    surface.id().protocol_id(),
                    loc,
                    Self::surface_root(&surface).id().protocol_id(),
                    self.surface_has_popup_ancestor(&surface),
                    Self::surface_is_window_root_for_debug(window, &surface),
                ))
            })
            .collect::<Vec<_>>();
        let transformed_window_under =
            self.window_under_transformed(logical_pos)
                .map(|(window, _)| {
                    let snapshot = self.snapshot_window(window);
                    (
                        snapshot.id,
                        snapshot.title,
                        snapshot.app_id,
                        self.managed_window_z_index(window),
                    )
                });
        let raw_window_under = self.raw_window_under(logical_pos).map(|(window, rect)| {
            let snapshot = self.snapshot_window(window);
            (
                snapshot.id,
                snapshot.title,
                snapshot.app_id,
                self.managed_window_z_index(window),
                rect,
            )
        });
        let space_order = self
            .space
            .elements()
            .enumerate()
            .map(|(index, window)| {
                let snapshot = self.snapshot_window(window);
                (
                    index,
                    snapshot.id,
                    snapshot.title,
                    snapshot.app_id,
                    snapshot.is_focused,
                    self.managed_window_z_index(window),
                    self.window_decorations.get(window).map(|decoration| {
                        (
                            decoration.managed_window.managed,
                            decoration.managed_window.z_index,
                            decoration.layout.root.rect,
                            transformed_root_rect(
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            )
                            .contains(logical_pos),
                        )
                    }),
                )
            })
            .collect::<Vec<_>>();
        let sorted_order = self
            .windows_top_to_bottom()
            .into_iter()
            .enumerate()
            .map(|(index, window)| {
                let snapshot = self.snapshot_window(window);
                (
                    index,
                    snapshot.id,
                    snapshot.title,
                    snapshot.app_id,
                    snapshot.is_focused,
                    self.managed_window_z_index(window),
                    self.window_decorations.get(window).map(|decoration| {
                        (
                            decoration.managed_window.managed,
                            decoration.managed_window.z_index,
                            decoration.layout.root.rect,
                            transformed_root_rect(
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            )
                            .contains(logical_pos),
                        )
                    }),
                )
            })
            .collect::<Vec<_>>();

        info!(
            label,
            pointer_location = ?pos,
            logical_pos = ?logical_pos,
            pointer_contents_surface = ?pointer_surface,
            pointer_contents_surface_detail = ?pointer_surface_detail,
            fresh_surface_under = ?fresh_surface,
            fresh_surface_under_detail = ?fresh_surface_detail,
            pointer_layer = ?self.pointer_contents.layer.as_ref().map(|layer| {
                (
                    layer.wl_surface().id().protocol_id(),
                    layer.layer(),
                    layer.cached_state().keyboard_interactivity,
                )
            }),
            decoration_under = ?decoration_under,
            transformed_window_under = ?transformed_window_under,
            raw_window_under = ?raw_window_under,
            surface_hits_by_window = ?surface_hits_by_window,
            space_order = ?space_order,
            sorted_order = ?sorted_order,
            "stack hit debug"
        );
    }

    fn tracked_decoration_interaction_target_under(
        &self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
        kind: DecorationInteractionKind,
    ) -> Option<TrackedDecorationInteractionTarget> {
        let pointer_contents = self.pointer_contents_at(pos);
        if pointer_contents.layer.is_some() {
            return None;
        }

        let (window, target) = self.decoration_interaction_target_under(pos, kind)?;
        self.pointer_allows_window_interaction(
            pointer_contents
                .surface
                .as_ref()
                .map(|(surface, _)| surface),
            &window,
        )
        .then(|| TrackedDecorationInteractionTarget {
            window_id: self.snapshot_window(&window).id,
            window,
            target,
        })
    }

    /// The hovered decoration nodes at `pos`: the innermost node with
    /// `onHoverChange`, or the whole chain inside an interactive `<Popup>`.
    fn tracked_decoration_hover_targets_under(
        &self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Vec<TrackedDecorationInteractionTarget> {
        let pointer_contents = self.pointer_contents_at(pos);
        if pointer_contents.layer.is_some() {
            return Vec::new();
        }
        let Some((window, targets)) =
            self.decoration_interaction_targets_under(pos, DecorationInteractionKind::Hover)
        else {
            return Vec::new();
        };
        if !self.pointer_allows_window_interaction(
            pointer_contents
                .surface
                .as_ref()
                .map(|(surface, _)| surface),
            &window,
        ) {
            return Vec::new();
        }
        let window_id = self.snapshot_window(&window).id;
        targets
            .into_iter()
            .map(|target| TrackedDecorationInteractionTarget {
                window: window.clone(),
                window_id: window_id.clone(),
                target,
            })
            .collect()
    }

    fn update_decoration_hover_target(
        &mut self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        let next = self.tracked_decoration_hover_targets_under(pos);
        let previous = std::mem::take(&mut self.decoration_hover_targets);
        // Leaves first, then enters, like DOM mouseleave / mouseenter.
        for left in previous
            .iter()
            .filter(|old| !next.iter().any(|new| new.same_node(old)))
        {
            if let Some(handler) = left.target.handlers.hover_change.as_ref() {
                self.invoke_decoration_runtime_handler(
                    &left.window,
                    &left.window_id,
                    handler.handler_for(false),
                );
            }
        }
        for entered in next
            .iter()
            .filter(|new| !previous.iter().any(|old| old.same_node(new)))
        {
            if let Some(handler) = entered.target.handlers.hover_change.as_ref() {
                self.invoke_decoration_runtime_handler(
                    &entered.window,
                    &entered.window_id,
                    handler.handler_for(true),
                );
            }
        }
        self.decoration_hover_targets = next;
        self.update_popup_interest(pos);
    }

    fn press_decoration_active_target(
        &mut self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        let next = self
            .tracked_decoration_interaction_target_under(pos, DecorationInteractionKind::Active);
        if self
            .decoration_active_target
            .as_ref()
            .zip(next.as_ref())
            .is_some_and(|(current, next)| current.same_node(next))
        {
            return;
        }

        self.release_decoration_active_target();

        if let Some(next_target) = next {
            if let Some(handler) = next_target.target.handlers.active_change.as_ref() {
                self.invoke_decoration_runtime_handler(
                    &next_target.window,
                    &next_target.window_id,
                    handler.handler_for(true),
                );
            }
            self.decoration_active_target = Some(next_target);
        }
    }

    /// The `onMiddleClick` handler of `window`'s decoration at `pos`.
    fn middle_click_handler_at(
        &self,
        window: &Window,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Option<String> {
        let (target_window, target) =
            self.decoration_interaction_target_under(pos, DecorationInteractionKind::MiddleClick)?;
        (target_window == *window)
            .then_some(target.handlers.middle_click)
            .flatten()
    }

    fn release_decoration_active_target(&mut self) {
        if let Some(previous) = self.decoration_active_target.take()
            && let Some(handler) = previous.target.handlers.active_change.as_ref()
        {
            self.invoke_decoration_runtime_handler(
                &previous.window,
                &previous.window_id,
                handler.handler_for(false),
            );
        }
    }

    pub(crate) fn invoke_decoration_runtime_handler(
        &mut self,
        window: &Window,
        window_id: &str,
        handler_id: &str,
    ) -> bool {
        let now_ms = std::time::Duration::from(self.clock.now()).as_millis() as u64;
        self.sync_runtime_display_state();
        let Ok(invocation) = self
            .config_runtime
            .invoke_handler(window_id, handler_id, now_ms)
        else {
            return false;
        };

        self.drain_runtime_host_messages();
        self.apply_runtime_handler_invocation(window, &invocation);

        let invoked = invocation.invoked;
        self.apply_runtime_handler_mutation(invocation);
        invoked
    }

    /// The windows changed and the actions queued that a handler invocation
    /// carries, applied whether or not the handler ran. The runtime hands
    /// over every window changed since its last reply with each invocation
    /// and takes them off its own dirty list: dropping them because this
    /// handler no longer exists (a hover or press for a node just rebuilt)
    /// leaves those changes unrefreshed, and the runtime only announces a
    /// window again once its dirty set is empty, so it never does.
    pub(crate) fn apply_runtime_handler_mutation(
        &mut self,
        invocation: crate::ssd::DecorationHandlerInvocation,
    ) {
        self.mark_runtime_dirty_windows(
            invocation.dirty_window_ids,
            invocation.dirty_managed_window_ids,
            &invocation.dirty_window_node_ids,
        );
        self.runtime_scheduler_enabled = invocation.next_poll_in_ms.is_some();
        self.apply_runtime_window_actions(invocation.actions);
        self.schedule_redraw();
    }

    pub(crate) fn update_decoration_cursor_icon(
        &mut self,
        pos: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        let pointer_contents = self.pointer_contents_at(pos);
        let next_override = if self.app_lock_released_under_pointer(&pointer_contents) {
            // The app usually hid its cursor for the lock; show that it is free.
            Some(CursorIcon::Default)
        } else if pointer_contents.layer.is_some() {
            None
        } else {
            self.decoration_under(pos).and_then(|(window, hit)| {
                self.pointer_allows_window_interaction(
                    pointer_contents
                        .surface
                        .as_ref()
                        .map(|(surface, _)| surface),
                    &window,
                )
                .then_some(hit)
                .and_then(|hit| match hit {
                    DecorationHitTestResult::Resize(edges) => {
                        Some(resize_edges_to_cursor_icon(edges))
                    }
                    DecorationHitTestResult::Move
                    | DecorationHitTestResult::Action(_)
                    | DecorationHitTestResult::Popup
                    | DecorationHitTestResult::Outside => Some(CursorIcon::Default),
                    DecorationHitTestResult::ClientArea => None,
                })
            })
        };

        if self.cursor_override != next_override {
            self.cursor_override = next_override;
            self.schedule_redraw();
        }
    }

    /// Focus `window` on the compositor's or the config's initiative.
    pub(crate) fn focus_window(&mut self, window: &smithay::desktop::Window, serial: Serial) {
        self.grant_window_keyboard_focus(window, None, serial);
    }

    /// Take the keyboard from `window` if it has it, and give it to no other
    /// window until one is focused.
    pub(crate) fn unfocus_window(&mut self, window: &smithay::desktop::Window) {
        let holds = |owner: &Option<WlSurface>| {
            owner
                .as_ref()
                .is_some_and(|root| Self::window_matches_root_surface(window, root))
        };
        // Behind the lock screen the owner is parked for `unlock` to hand back.
        if self.session_lock_active {
            if holds(&self.session_lock_focus_owner) {
                self.session_lock_focus_owner = None;
                self.window_keyboard_focus_released = true;
            }
            return;
        }
        if !holds(&self.window_keyboard_focus_owner) {
            return;
        }
        if let Some(root) = Self::window_root_surface(window) {
            // A menu of the window keeps the keyboard while its grab lasts, and
            // the grab hands the keyboard back to the window when it ends.
            // Drop the grab and close the menus.
            if let Some(keyboard) = self.seat.get_keyboard() {
                let menu_holds_keyboard = keyboard.current_focus().is_some_and(|focus| {
                    self.popups
                        .find_popup(&focus)
                        .and_then(|popup| find_popup_root_surface(&popup).ok())
                        .is_some_and(|popup_root| popup_root == root)
                });
                if menu_holds_keyboard && keyboard.is_grabbed() {
                    keyboard.unset_grab(self);
                }
            }
            for (popup, _) in PopupManager::popups_for_surface(&root) {
                let _ = PopupManager::dismiss_popup(&root, &popup);
            }
        }
        self.set_window_keyboard_focus_target(None);
        self.window_keyboard_focus_released = true;
        self.update_keyboard_focus(SERIAL_COUNTER.next_serial());
    }

    /// Deliver the keyboard focus that was parked while a window had not
    /// painted yet.
    ///
    /// This deliberately does **not** re-focus the window. The target was
    /// already chosen when the config called `window.focus()` at open; the only
    /// reason it was not handed to the keyboard is
    /// `should_defer_initial_keyboard_focus`, which parks *delivery* until the
    /// window can render. Re-running `focus_window` here made first paint a
    /// second, later decision point — and one ordered by client paint latency:
    /// this queue is filled inside the render walk in descending-z order
    /// (`sorted_windows_top_to_bottom`) and applied last-wins, and the two
    /// backends drain it at different points in the frame. An application that
    /// maps two toplevels a frame apart therefore handed the keyboard to
    /// whichever of them painted last, rather than to the one anything had
    /// actually asked for.
    pub(crate) fn apply_pending_initial_focus_for_window(&mut self, window_id: &str) {
        if !self.pending_initial_focus_window_ids.remove(window_id) {
            return;
        }
        self.update_keyboard_focus(SERIAL_COUNTER.next_serial());
    }

    /// Focus `window` because the user pressed the pointer on it.
    ///
    /// The four pointer-press sites in `process_input_event` are this
    /// function's only external callers. Besides the grant it records the window
    /// in the focus chain, which a close or unlock successor election reads —
    /// and which also makes the grant itself unconditional, since the ordering
    /// rule never refuses a window the user has used. A press on the
    /// already-focused window counts: none of the four sites checks for that,
    /// and it is still the user saying "this one".
    pub(crate) fn focus_window_at_surface(
        &mut self,
        window: &smithay::desktop::Window,
        surface: Option<&smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
        serial: Serial,
    ) {
        self.note_window_user_input(window);
        self.grant_window_keyboard_focus(window, surface, serial);
    }

    fn grant_window_keyboard_focus(
        &mut self,
        window: &smithay::desktop::Window,
        surface: Option<&smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
        serial: Serial,
    ) {
        // Asking for a window ends a release even behind the lock screen, so
        // `unlock` elects one again.
        self.window_keyboard_focus_released = false;
        // A window mapping or activating behind the lock screen must not
        // restack the session or pre-select who gets the keyboard at unlock.
        // `update_keyboard_focus` refuses to *deliver* focus while locked, but
        // by the time it is reached the caller has already raised the element
        // and rewritten `window_keyboard_focus`.
        if self.session_lock_active {
            return;
        }
        if self.automatic_focus_is_superseded(window) {
            debug!(
                window_id = window
                    .toplevel()
                    .map(|toplevel| toplevel.wl_surface().id().protocol_id())
                    .unwrap_or_default(),
                "refusing unrequested focus for a window opened before the current target"
            );
            return;
        }
        let started_at = Instant::now();
        let window_id = window
            .toplevel()
            .map(|toplevel| toplevel.wl_surface().id().protocol_id())
            .unwrap_or_default();
        if !self
            .window_decorations
            .get(window)
            .is_some_and(|decoration| {
                decoration.managed_window.managed && decoration.managed_window.z_index.is_some()
            })
        {
            self.space.raise_element(window, true);
        }
        self.update_xwayland_refresh_override_for_window(window, "window-focus");
        self.set_window_keyboard_focus_target_surface(window, surface);
        self.focus_layer_surface_if_on_demand(None);
        self.update_keyboard_focus(serial);
        self.sync_taskbar_window_states();
        debug!(
            window_id,
            focus_surface_id = surface.map(|surface| surface.id().protocol_id()),
            elapsed_ms = started_at.elapsed().as_secs_f64() * 1000.0,
            "focus_window finished"
        );
    }

    /// Recompute what is under the pointer once the current dispatch is
    /// done. Window layout runs from inside pointer grab handlers too, and the
    /// pointer cannot be driven from within its own grab.
    pub(crate) fn queue_pointer_focus_refresh(&mut self) {
        if self.pointer_focus_refresh_queued {
            return;
        }
        self.pointer_focus_refresh_queued = true;
        self.loop_handle.insert_idle(|state| {
            state.pointer_focus_refresh_queued = false;
            let now_msec = std::time::Duration::from(state.clock.now()).as_millis() as u32;
            state.refresh_pointer_focus(now_msec);
        });
    }

    pub(crate) fn refresh_pointer_focus(&mut self, time_msec: u32) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        // A data drag's grab takes the motion below and moves the drop target
        // with it. Other grabs keep their focus, and so does a pen's stroke.
        let dragging = self
            .dnd
            .active
            .as_ref()
            .is_some_and(|drag| drag.device == crate::dnd::DragDevice::Pointer);
        if (pointer.is_grabbed() && !dragging)
            || self.runtime_input_grab.is_some()
            || (!self.tablet_strokes.is_empty() && !dragging)
        {
            return;
        }
        if self.active_pointer_lock_focus(&pointer).is_some() {
            return;
        }

        let location = pointer.current_location();
        let next_contents = self.pointer_contents_at(location);
        // Layer/popup surfaces re-render on their own cadence (e.g. a clock bar
        // commits every second); refreshing the pointer then would emit a
        // zero-delta `wl_pointer.motion` the focused client reads as activity.
        // When the hit-test target is unchanged there is nothing to retarget,
        // so only emit when it actually moved (origin included). Smithay's
        // internal focus can still lag `pointer_contents` behind paths that
        // rewrite it without a motion (the post-restack recompute on button
        // press, session unlock), so also emit whenever the two disagree —
        // without that resync the divergence would persist until the next
        // physical pointer motion.
        let changed = next_contents.surface != self.pointer_contents.surface;
        self.pointer_contents = next_contents;
        // A drag's grab takes the window under the pen as its target.
        let under = if dragging {
            self.pointer_contents.surface.clone()
        } else {
            self.pointer_focus_for(self.pointer_contents.surface.clone())
        };
        let desired_focus = under.as_ref().map(|(surface, _)| surface);
        // A drag's grab keeps the pointer itself unfocused.
        let stale = !dragging && pointer.current_focus().as_ref() != desired_focus;
        if changed || stale {
            pointer.motion(
                self,
                under,
                &MotionEvent {
                    location,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: time_msec,
                },
            );
            pointer.frame(self);
        }
        self.update_decoration_hover_target(location);
        self.update_decoration_cursor_icon(location);
    }

    fn active_pointer_lock_focus(
        &self,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) -> Option<(
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        smithay::utils::Point<f64, smithay::utils::Logical>,
    )> {
        let focus = self.pointer_contents.surface.clone()?;
        if pointer.current_focus().as_ref() != Some(&focus.0) {
            return None;
        }
        let location = pointer.current_location();
        let locked = with_pointer_constraint(&focus.0, pointer, |constraint| {
            constraint.is_some_and(|constraint| {
                constraint.is_active()
                    && matches!(&*constraint, PointerConstraint::Locked(_))
                    && constraint
                        .region()
                        .is_none_or(|region| region.contains((location - focus.1).to_i32_floor()))
            })
        });
        locked.then_some(focus)
    }

    fn activate_pointer_constraint_at(
        &mut self,
        location: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        if self.app_lock_ignored {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some((surface, surface_origin)) = self.surface_under(location) else {
            return;
        };
        let keyboard_focus = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus());
        if pointer.current_focus().as_ref() != Some(&surface)
            || !surface_has_keyboard_focus(&surface, keyboard_focus.as_ref())
        {
            return;
        }

        with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint.filter(|constraint| !constraint.is_active()) else {
                return;
            };
            let local = (location - surface_origin).to_i32_floor();
            if constraint
                .region()
                .is_none_or(|region| region.contains(local))
            {
                constraint.activate();
            }
        });
    }

    /// [`Self::sync_pointer_constraint_with_keyboard_focus`] once the current
    /// dispatch is done. Smithay reports a focus change with the keyboard
    /// locked, and when a popup grab ends on a motion or a click it does so
    /// from inside the pointer's grab, with the pointer locked too: asking
    /// either of them anything from `focus_changed` hangs the compositor.
    pub(crate) fn queue_pointer_constraint_sync(&mut self) {
        if self.pointer_constraint_sync_queued {
            return;
        }
        self.pointer_constraint_sync_queued = true;
        self.loop_handle.insert_idle(|state| {
            state.pointer_constraint_sync_queued = false;
            state.sync_pointer_constraint_with_keyboard_focus();
        });
    }

    /// A client's lock or confinement holds only while its surface has the
    /// keyboard, as in sway and Hyprland: the keyboard moving away releases
    /// the one under the pointer, and coming back takes a persistent one back.
    /// Not from `focus_changed`: see [`Self::queue_pointer_constraint_sync`].
    fn sync_pointer_constraint_with_keyboard_focus(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some((surface, _)) = self.pointer_contents.surface.clone() else {
            return;
        };
        let keyboard_focus = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus());
        if surface_has_keyboard_focus(&surface, keyboard_focus.as_ref()) {
            self.activate_pointer_constraint_at(pointer.current_location());
            return;
        }
        with_pointer_constraint(&surface, &pointer, |constraint| {
            if let Some(constraint) = constraint.filter(|constraint| constraint.is_active()) {
                constraint.deactivate();
            }
        });
    }
}

/// Whether the keyboard focus is `surface` or the surface it is a
/// subsurface of.
pub(crate) fn surface_has_keyboard_focus(
    surface: &WlSurface,
    keyboard_focus: Option<&WlSurface>,
) -> bool {
    let mut root = surface.clone();
    while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
        root = parent;
    }
    keyboard_focus == Some(&root)
}

fn resize_edges_to_cursor_icon(edges: ResizeEdges) -> CursorIcon {
    match edges {
        edges if edges == (ResizeEdges::TOP | ResizeEdges::LEFT) => CursorIcon::NwResize,
        edges if edges == (ResizeEdges::TOP | ResizeEdges::RIGHT) => CursorIcon::NeResize,
        edges if edges == (ResizeEdges::BOTTOM | ResizeEdges::LEFT) => CursorIcon::SwResize,
        edges if edges == (ResizeEdges::BOTTOM | ResizeEdges::RIGHT) => CursorIcon::SeResize,
        edges if edges == ResizeEdges::LEFT => CursorIcon::WResize,
        edges if edges == ResizeEdges::RIGHT => CursorIcon::EResize,
        edges if edges == ResizeEdges::TOP => CursorIcon::NResize,
        edges if edges == ResizeEdges::BOTTOM => CursorIcon::SResize,
        edges if edges.intersects(ResizeEdges::LEFT | ResizeEdges::RIGHT) => CursorIcon::EwResize,
        edges if edges.intersects(ResizeEdges::TOP | ResizeEdges::BOTTOM) => CursorIcon::NsResize,
        _ => CursorIcon::AllResize,
    }
}

fn resize_edges_to_grab(edges: ResizeEdges) -> ResizeEdge {
    let mut converted = ResizeEdge::empty();
    if edges.contains(ResizeEdges::TOP) {
        converted |= ResizeEdge::TOP;
    }
    if edges.contains(ResizeEdges::BOTTOM) {
        converted |= ResizeEdge::BOTTOM;
    }
    if edges.contains(ResizeEdges::LEFT) {
        converted |= ResizeEdge::LEFT;
    }
    if edges.contains(ResizeEdges::RIGHT) {
        converted |= ResizeEdge::RIGHT;
    }
    converted
}

#[cfg(test)]
mod confine_pointer_tests {
    use super::confine_motion_to_area;
    use crate::ssd::LogicalRect;
    use smithay::utils::{Logical, Point};

    fn point(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    #[test]
    fn a_motion_from_inside_stops_at_the_window_edge() {
        let area = LogicalRect::new(100, 50, 200, 100);
        assert_eq!(
            confine_motion_to_area(point(150.0, 100.0), point(500.0, -20.0), area),
            point(299.5, 50.0)
        );
        assert_eq!(
            confine_motion_to_area(point(150.0, 100.0), point(160.0, 110.0), area),
            point(160.0, 110.0)
        );
    }

    #[test]
    fn a_motion_from_outside_is_left_alone() {
        let area = LogicalRect::new(100, 50, 200, 100);
        assert_eq!(
            confine_motion_to_area(point(20.0, 20.0), point(150.0, 100.0), area),
            point(150.0, 100.0)
        );
    }
}

#[cfg(test)]
mod pointer_output_constraint_tests {
    use super::constrain_pointer_location_to_outputs;
    use smithay::utils::{Logical, Point, Rectangle};

    fn outputs_with_vertical_notch() -> [Rectangle<i32, Logical>; 2] {
        [
            Rectangle::new((0, 0).into(), (100, 100).into()),
            Rectangle::new((100, 25).into(), (100, 50).into()),
        ]
    }

    #[test]
    fn preserves_locations_inside_either_output() {
        let outputs = outputs_with_vertical_notch();

        assert_eq!(
            constrain_pointer_location_to_outputs(Point::from((20.25, 80.75)), outputs),
            Some(Point::from((20.25, 80.75)))
        );
        assert_eq!(
            constrain_pointer_location_to_outputs(Point::from((150.25, 30.75)), outputs),
            Some(Point::from((150.25, 30.75)))
        );
    }

    #[test]
    fn blocks_motion_into_an_uncovered_notch() {
        let constrained = constrain_pointer_location_to_outputs(
            Point::from((100.5, 10.0)),
            outputs_with_vertical_notch(),
        );

        assert_eq!(constrained, Some(Point::from((99.5, 10.0))));
    }

    #[test]
    fn allows_motion_across_a_shared_output_edge() {
        let constrained = constrain_pointer_location_to_outputs(
            Point::from((100.5, 30.0)),
            outputs_with_vertical_notch(),
        );

        assert_eq!(constrained, Some(Point::from((100.5, 30.0))));
    }

    #[test]
    fn projects_to_the_nearest_output_edge_outside_the_union() {
        let constrained = constrain_pointer_location_to_outputs(
            Point::from((150.0, 90.0)),
            outputs_with_vertical_notch(),
        );

        assert_eq!(constrained, Some(Point::from((150.0, 74.5))));
    }
}

#[cfg(test)]
mod pointer_motion_space_tests {
    /// Physical position the cursor is drawn at, mirroring the render path in
    /// `backend::tty` (`(pointer_pos - hotspot).to_physical(scale).to_i32_round()`).
    fn drawn_physical(logical: f64, scale: f64) -> i32 {
        (logical * scale).round() as i32
    }

    fn step_sizes(quantum: f64, scale: f64, steps: usize) -> Vec<i32> {
        let mut previous = drawn_physical(0.0, scale);
        (1..=steps)
            .map(|index| {
                let current = drawn_physical(quantum * index as f64, scale);
                let delta = current - previous;
                previous = current;
                delta
            })
            .collect()
    }

    #[test]
    fn logical_space_makes_a_steady_movement_step_unevenly() {
        // A mouse emits whole device counts, so with no acceleration the
        // smallest movement is exactly one logical pixel. At scale 1.5 that is
        // 1.5 physical pixels, which rounding splits into alternating 2 and 1
        // pixel steps — the judder this setting exists to remove.
        let steps = step_sizes(1.0, 1.5, 8);
        assert_eq!(steps, vec![2, 1, 2, 1, 2, 1, 2, 1]);
        assert!(steps.iter().any(|step| *step == 2));
    }

    #[test]
    fn physical_space_gives_one_pixel_per_count_on_every_scale() {
        // Dividing the delta by the output scale makes one count exactly one
        // physical pixel, so the steps are uniform whatever the scale is.
        for scale in [1.0, 1.25, 1.5, 1.75, 1.8, 2.0] {
            let steps = step_sizes(1.0 / scale, scale, 16);
            assert!(
                steps.iter().all(|step| *step == 1),
                "scale {scale} produced uneven steps: {steps:?}"
            );
        }
    }

    #[test]
    fn a_sub_pixel_quantum_never_exceeds_one_physical_pixel() {
        // The touchpad reaches the same result by a different route: libinput
        // applies an acceleration factor well below 1, so its effective
        // quantum is already finer than a physical pixel and no step can span
        // two of them even in logical space.
        let quantum = 0.377;
        for scale in [1.5, 1.8] {
            let steps = step_sizes(quantum, scale, 64);
            assert!(
                steps.iter().all(|step| (0..=1).contains(step)),
                "scale {scale} produced a multi-pixel step: {steps:?}"
            );
        }
    }
}

mod compositor;
mod fractional_scale;
mod layer_shell;
pub(crate) mod xdg_shell;
mod xwayland;

//
// Wl Seat
//

use smithay::input::dnd::{DndGrabHandler, DndTarget, GrabType, Source};
use smithay::input::keyboard::LedState;
use smithay::input::pointer::PointerHandle;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::Output;
use smithay::desktop::{PopupKind, WindowSurfaceType, find_popup_root_surface, layer_map_for_output};
use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::{
    Mode as KdeDecorationMode, OrgKdeKwinServerDecoration,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Rectangle};
use smithay::utils::{Serial, SERIAL_COUNTER};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::pointer_constraints::{
    PointerConstraintsHandler, with_pointer_constraint,
};
use smithay::wayland::background_effect::{Capability, ExtBackgroundEffectHandler};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufHandler, ImportNotifier};
use smithay::wayland::fractional_scale::{with_fractional_scale, FractionalScaleHandler};
use smithay::wayland::idle_inhibit::IdleInhibitHandler;
use smithay::wayland::idle_notify::{IdleNotifierHandler, IdleNotifierState};
use smithay::wayland::input_method::{InputMethodHandler, PopupSurface};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};
use smithay::wayland::shell::kde::decoration::KdeDecorationHandler;
use smithay::wayland::selection::data_device::{
    set_data_device_focus, DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
};
use smithay::wayland::selection::wlr_data_control::{DataControlHandler, DataControlState};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::session_lock::{
    LockSurface, LockSurfaceConfigure, SessionLockHandler, SessionLockManagerState,
    SessionLocker,
};
use smithay::input::tablet::{TabletSeatHandler, TabletSeatTrait};
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};
use smithay::wayland::foreign_toplevel_list::{
    ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
};
use smithay::wayland::image_capture_source::{
    ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
    OutputCaptureSourceState, ToplevelCaptureSourceHandler, ToplevelCaptureSourceState,
};
use smithay::wayland::image_copy_capture::{
    BufferConstraints, CaptureFailureReason, CursorSession, CursorSessionRef, Frame, FrameRef,
    ImageCopyCaptureHandler, ImageCopyCaptureState, Session, SessionRef,
};
use smithay::output::WeakOutput;
use smithay::{backend::{allocator::dmabuf::Dmabuf, renderer::ImportDma}};

use crate::state::ShojiWM;

impl SeatHandler for ShojiWM {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<ShojiWM> {
        &mut self.seat_state
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: LedState) {
        for device in self.runtime_libinput_devices.values_mut() {
            if device.has_capability(input::DeviceCapability::Keyboard) {
                device.led_update(led_state.into());
            }
        }
    }

    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        // A new cursor surface (or hotspot update on the same surface) was set; clear
        // any previous override marker so the commit handler re-applies the hotspot
        // reinterpretation exactly once for the next commit (Xwayland HiDPI workaround).
        if let smithay::input::pointer::CursorImageStatus::Surface(surface) = &image {
            smithay::wayland::compositor::with_states(surface, |states| {
                if let Some(applied) = states
                    .data_map
                    .get::<std::sync::Mutex<crate::state::CursorOverrideApplied>>()
                {
                    applied.lock().unwrap().applied = false;
                }
            });
        }
        self.cursor_status = image;
        self.schedule_redraw();
    }

    /// Smithay can call this from inside the pointer's grab, with the pointer
    /// locked: nothing here may ask the pointer or the keyboard anything
    /// (`queue_pointer_constraint_sync`).
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let previous_owner = self.window_keyboard_focus_owner.clone();
        self.sync_window_keyboard_focus_from_surface(focused);
        self.queue_pointer_constraint_sync();
        self.keyboard_focus_moved(focused);

        // The TS runtime only observes focus through `isFocused` snapshot
        // diffs taken when a window is re-evaluated. A window that is skipped
        // from evaluation while it loses focus — a minimized window is hidden
        // from every output, so the per-output refresh never touches it —
        // keeps a stale `isFocused: true` snapshot. Its next activation then
        // produces no focus diff, `onFocus` never fires, and the config never
        // raises it in the window stack (taskbar-activated windows staying
        // behind, transient z-order glitches). Mark both ends of a focus
        // hand-off runtime-dirty so their snapshots are re-evaluated promptly
        // regardless of visibility.
        let next_owner = self.window_keyboard_focus_owner.clone();
        if previous_owner.as_ref().map(|surface| surface.id())
            != next_owner.as_ref().map(|surface| surface.id())
        {
            for owner in previous_owner.iter().chain(next_owner.iter()) {
                let window_id = self
                    .space
                    .elements()
                    .find(|window| Self::window_matches_root_surface(window, owner))
                    .map(|window| self.snapshot_window(window).id);
                if let Some(window_id) = window_id {
                    self.runtime_dirty_window_ids.insert(window_id);
                }
            }
            self.request_tty_maintenance("keyboard-focus-owner-changed");
            self.schedule_redraw();
        }

        let dh = &self.display_handle;
        let client = focused.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
        if crate::env_flag!("SHOJI_LAYER_FOCUS_DEBUG") {
            tracing::debug!(
                focused_surface = focused.map(|surface| surface.id().protocol_id()),
                "keyboard focus changed"
            );
        }
    }
}

smithay::delegate_dispatch2!(ShojiWM);

impl PointerConstraintsHandler for ShojiWM {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if self.app_lock_ignored {
            return;
        }
        if pointer.current_focus().as_ref() != Some(surface) {
            return;
        }
        let keyboard_focus = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus());
        if !crate::input::surface_has_keyboard_focus(surface, keyboard_focus.as_ref()) {
            return;
        }
        let Some((focused_surface, surface_origin)) = self.pointer_contents.surface.as_ref() else {
            return;
        };
        if focused_surface != surface {
            return;
        }
        let location = pointer.current_location();
        with_pointer_constraint(surface, pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            let local = (location - *surface_origin).to_i32_floor();
            if constraint
                .region()
                .is_none_or(|region| region.contains(local))
            {
                constraint.activate();
            }
        });
    }

    fn remove_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {}

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        if !with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|constraint| constraint.is_active())
        }) {
            return;
        }

        let Some((focused_surface, surface_origin)) = self.pointer_contents.surface.as_ref() else {
            return;
        };
        if focused_surface == surface {
            pointer.set_location(*surface_origin + location);
            self.update_cursor_capture_sessions();
        }
    }
}

impl ForeignToplevelListHandler for ShojiWM {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list_state
    }
}

impl IdleNotifierHandler for ShojiWM {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle_notifier_state
    }
}

impl IdleInhibitHandler for ShojiWM {
    fn inhibit(&mut self, surface: WlSurface) {
        self.idle_inhibited_surfaces.push(surface);
        self.refresh_idle_inhibit_state();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        if let Some(index) = self
            .idle_inhibited_surfaces
            .iter()
            .position(|inhibited| inhibited == &surface)
        {
            self.idle_inhibited_surfaces.remove(index);
        }
        self.refresh_idle_inhibit_state();
    }
}

impl KeyboardShortcutsInhibitHandler for ShojiWM {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    // Granted at once, as sway and niri do: a client asks only when the user
    // turned on an option such as Moonlight's "capture keyboard". The
    // inhibitor only counts while its surface holds keyboard focus, and the
    // bindings marked `inhibited` and VT switching still fire under it.
    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        inhibitor.activate();
    }
}

impl SessionLockHandler for ShojiWM {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        // Only one client holds the lock: a second locker would be able to
        // unlock it again (ext-session-lock-v1 says to refuse it). Dropping
        // `confirmation` answers `finished`. A locker that died leaves the
        // session locked, and a new one may take over.
        if self
            .session_locker
            .as_ref()
            .is_some_and(|locker| locker.is_alive())
        {
            tracing::warn!("refused a session lock: another client holds the lock");
            return;
        }
        // Already locked when a locker died, or when the session started
        // locked: the session is hidden and focus parked already, and parking
        // again would lose the owner `unlock` restores.
        if !self.session_lock_active {
            self.end_runtime_input_grab(Some("sessionLock"));
            crate::backend::overlay::close_all("Session locked");
            self.output_overlays.clear();
            self.set_session_lock_active(true);
            for targets in self.composition_targets.values_mut() {
                targets.clear_presentation();
            }
            self.layer_shell_on_demand_focus = None;
            // Park the focus owner rather than dropping it: `unlock` restores it.
            // Taken directly instead of through
            // `set_window_keyboard_focus_target_surface` so the lock is not
            // recorded as a focus change in `previous_window_keyboard_focus_owner`.
            self.session_lock_focus_owner = self.window_keyboard_focus_owner.take();
            self.window_keyboard_focus = None;
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(
                    self,
                    Option::<WlSurface>::None,
                    SERIAL_COUNTER.next_serial(),
                );
            }
            self.sync_keyboard_focus();
        }
        self.session_lock_surfaces
            .retain(|_, surface| surface.alive());
        self.session_locker = Some(confirmation.ext_session_lock().clone());
        confirmation.lock();
        self.schedule_redraw();
    }

    fn unlock(&mut self) {
        self.set_session_lock_active(false);
        self.session_locker = None;
        self.session_lock_surfaces.clear();
        self.pointer_contents = crate::state::PointerContents::default();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(
                self,
                Option::<WlSurface>::None,
                SERIAL_COUNTER.next_serial(),
            );
        }
        self.update_keyboard_focus(SERIAL_COUNTER.next_serial());
        // `lock()` parked the focus target and nothing elected a replacement,
        // so the session came back with the keyboard on a panel or on nothing at
        // all — `update_keyboard_focus`'s fallback chain is exclusive layer,
        // on-demand layer, then the target `lock()` erased. Put the user back in
        // the window they were working in: the one that held the keyboard when
        // the lock began, if it is still there and can take input. Only if it is
        // gone (closed or minimized behind the lock screen) is a successor
        // elected — the election's rules are written for an owner that *died*
        // and would otherwise pick the window used before the locked one
        // (issue #92).
        let parked_owner = self.session_lock_focus_owner.take();
        if self.window_keyboard_focus.is_none() && !self.window_keyboard_focus_released {
            let restored = parked_owner
                .filter(|root| smithay::utils::IsAlive::alive(root))
                .and_then(|root| self.window_for_root_surface(&root).cloned())
                .filter(|window| self.window_allows_input(window));
            if let Some(window) = restored.or_else(|| self.elect_focus_successor()) {
                self.set_window_keyboard_focus_target_surface(&window, None);
                self.update_keyboard_focus(SERIAL_COUNTER.next_serial());
            }
        }
        self.schedule_redraw();
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        // A client whose lock was refused can still create lock surfaces;
        // they must not replace the lock screen of the client holding it.
        let holder = self
            .session_locker
            .as_ref()
            .and_then(|locker| locker.client());
        if holder.is_none() || holder != surface.wl_surface().client() {
            tracing::warn!(
                "ignored a lock surface from a client that does not hold the session lock"
            );
            return;
        }
        let Some(output) = self.output_for_lock_resource(&surface, &output) else {
            tracing::warn!("session lock surface could not be matched to an output");
            return;
        };
        self.session_lock_surfaces
            .insert(output.name(), surface.clone());
        self.configure_session_lock_surface_for_output(&output);
        self.focus_session_lock_surface(SERIAL_COUNTER.next_serial());
        self.schedule_redraw();
    }

    fn ack_configure(&mut self, _surface: WlSurface, _configure: LockSurfaceConfigure) {
        self.schedule_redraw();
    }
}

// ext-image-capture-source-v1 + ext-image-copy-capture-v1
//
// Output and toplevel (ext-foreign-toplevel-image-capture-source-v1) sources.
// `frame()` only queues the request; the backend renders it on its next pass
// (see `backend::image_copy_capture_render`).

impl ImageCaptureSourceHandler for ShojiWM {
    fn source_destroyed(&mut self, _source: ImageCaptureSource) {}
}

impl OutputCaptureSourceHandler for ShojiWM {
    fn output_capture_source_state(&mut self) -> &mut OutputCaptureSourceState {
        &mut self.output_capture_source_state
    }

    fn output_source_created(
        &mut self,
        source: ImageCaptureSource,
        output: &smithay::output::Output,
    ) {
        // Stash the WeakOutput so capture_constraints / frame can resolve back.
        source.user_data().insert_if_missing(|| output.downgrade());
    }
}

impl ToplevelCaptureSourceHandler for ShojiWM {
    fn toplevel_capture_source_state(&mut self) -> &mut ToplevelCaptureSourceState {
        &mut self.toplevel_capture_source_state
    }

    fn toplevel_source_created(
        &mut self,
        source: ImageCaptureSource,
        toplevel: ForeignToplevelHandle,
    ) {
        source
            .user_data()
            .insert_if_missing(|| toplevel.downgrade());
    }
}

impl ImageCopyCaptureHandler for ShojiWM {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.image_copy_capture_state
    }

    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        // Resolve the source back to either an Output or a ForeignToplevelHandle
        // and report its size. SHM Xrgb8888 only for the first cut — dmabuf
        // negotiation comes later.
        let size = resolve_source_size(self, source)?;
        Some(BufferConstraints {
            size,
            shm: vec![smithay::reexports::wayland_server::protocol::wl_shm::Format::Xrgb8888],
            dma: None,
        })
    }

    fn new_session(&mut self, session: Session) {
        let source_id = session.source().id();
        self.image_copy_capture_sessions
            .entry(source_id)
            .or_default()
            .push(session);
    }

    fn frame(&mut self, session: &SessionRef, frame: Frame) {
        // Route the frame to the next render pass for whichever output /
        // toplevel owns its source. The render code drains the queue.
        use crate::backend::image_copy_capture_render::{CaptureTarget, PendingCapture};

        // The first frame of a session must not wait for the source to change,
        // so make sure a render pass comes even when nothing is damaged. Later
        // frames wait for the next pass, which is what the protocol asks for.
        let first_frame = session
            .user_data()
            .get_or_insert(|| std::cell::Cell::new(true))
            .replace(false);
        if first_frame {
            self.schedule_redraw();
        }

        let draw_cursor = session.draw_cursor();
        let source = session.source();
        if let Some(weak) = source.user_data().get::<WeakOutput>() {
            let Some(output) = weak.upgrade() else {
                frame.fail(CaptureFailureReason::Unknown);
                return;
            };
            if !self.output_capturable(&output.name()) {
                frame.fail(CaptureFailureReason::Unknown);
                return;
            }
            self.image_copy_capture_pending.push(PendingCapture {
                frame,
                target: CaptureTarget::Output(weak.clone()),
                draw_cursor,
                session: session.clone(),
            });
            return;
        }
        if let Some(weak) = source
            .user_data()
            .get::<smithay::wayland::foreign_toplevel_list::ForeignToplevelWeakHandle>(
        ) {
            self.image_copy_capture_pending.push(PendingCapture {
                frame,
                target: CaptureTarget::Toplevel(weak.clone()),
                draw_cursor,
                session: session.clone(),
            });
            return;
        }
        // Unknown source type — fail it so the client doesn't hang.
        frame.fail(CaptureFailureReason::Unknown);
    }

    fn frame_aborted(&mut self, _frame: FrameRef) {}

    fn session_destroyed(&mut self, session: SessionRef) {
        let source_id = session.source().id();
        if let Some(vec) = self.image_copy_capture_sessions.get_mut(&source_id) {
            vec.retain(|s| s.as_ref() != session);
            if vec.is_empty() {
                self.image_copy_capture_sessions.remove(&source_id);
            }
        }
        self.image_copy_capture_state.cleanup();
    }

    fn cursor_capture_constraints(
        &mut self,
        source: &ImageCaptureSource,
        _pointer: &smithay::reexports::wayland_server::protocol::wl_pointer::WlPointer,
    ) -> Option<BufferConstraints> {
        // Smithay keeps a cursor session only when it has constraints. No
        // client sees these: the session for the cursor's image is stopped
        // from the start (see `new_cursor_session`), so any size does.
        resolve_source_size(self, source)?;
        Some(BufferConstraints {
            size: (1, 1).into(),
            shm: vec![smithay::reexports::wayland_server::protocol::wl_shm::Format::Argb8888],
            dma: None,
        })
    }

    fn new_cursor_session(&mut self, session: CursorSession) {
        self.image_copy_cursor_sessions.push(session.as_ref());
        // The cursor's image is not rendered yet. Stopping the session tells
        // a client that asks for it so, where a failed frame would tell it to
        // retry. Enter, position and leave are sent all the same.
        session.stop();
        self.image_copy_capture_state.cleanup();
        // A client asks where the pointer is now, not at its next motion.
        self.update_cursor_capture_sessions();
    }

    fn cursor_session_destroyed(&mut self, session: CursorSessionRef) {
        self.image_copy_cursor_sessions.retain(|s| *s != session);
    }
}

impl ShojiWM {
    /// Tell every cursor capture session where the pointer is on its source,
    /// or that it left it. Runs after the pointer moves and, for what moves
    /// under a still pointer, with every decoration refresh; smithay sends
    /// events only for changes.
    pub fn update_cursor_capture_sessions(&mut self) {
        if self.image_copy_cursor_sessions.is_empty() {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let location = pointer.current_location();
        let window = self.shown_window_under(location);
        for session in &self.image_copy_cursor_sessions {
            let position =
                cursor_position_on_source(self, &session.source(), location, window.as_ref());
            session.set_cursor_pos(position);
        }
    }

    /// The window whose content the user sees at `location`: not one that is
    /// hidden, or covered there by another window, a layer surface or the
    /// lock screen.
    fn shown_window_under(
        &self,
        location: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Option<smithay::desktop::Window> {
        if self.session_lock_active {
            return None;
        }
        let (surface, _) = self.surface_under(location)?;
        self.window_for_pointer_surface(&surface)
    }
}

/// The pointer's place in the buffer a capture of `source` produces, or
/// `None` when the pointer is not on it. `window_under` is the window shown
/// under the pointer. Captures are rendered upright (see
/// `image_copy_capture_render`), so the place is the logical offset scaled to
/// the buffer's size, with no transform.
fn cursor_position_on_source(
    state: &ShojiWM,
    source: &ImageCaptureSource,
    location: smithay::utils::Point<f64, smithay::utils::Logical>,
    window_under: Option<&smithay::desktop::Window>,
) -> Option<smithay::utils::Point<i32, smithay::utils::Buffer>> {
    let size = resolve_source_size(state, source)?;
    let (offset, area) = if let Some(output) = source
        .user_data()
        .get::<WeakOutput>()
        .and_then(|weak| weak.upgrade())
    {
        let geometry = state.space.output_geometry(&output)?;
        (location - geometry.loc.to_f64(), geometry.size)
    } else {
        let handle = source
            .user_data()
            .get::<smithay::wayland::foreign_toplevel_list::ForeignToplevelWeakHandle>()?
            .upgrade()?;
        let window = window_under.filter(|window| {
            window
                .user_data()
                .get::<ForeignToplevelHandle>()
                .is_some_and(|h| h.matches(&handle))
        })?;
        // A capture shows the window's own content, whatever scale or offset
        // the config draws it at.
        let location = match state.window_decorations.get(window) {
            Some(decoration) => crate::backend::visual::inverse_transform_point(
                location,
                decoration.layout.root.rect,
                decoration.visual_transform,
            ),
            None => location,
        };
        // The space places the window's surface; the capture starts at the
        // window geometry, inside the shadows a client draws itself.
        let geometry = window.geometry();
        let origin = state.space.element_location(window)? + geometry.loc;
        (location - origin.to_f64(), geometry.size)
    };
    if area.w <= 0 || area.h <= 0 {
        return None;
    }
    let x = (offset.x * f64::from(size.w) / f64::from(area.w)).floor() as i32;
    let y = (offset.y * f64::from(size.h) / f64::from(area.h)).floor() as i32;
    if x < 0 || y < 0 || x >= size.w || y >= size.h {
        return None;
    }
    Some((x, y).into())
}

/// Resolve an `ImageCaptureSource` to its natural buffer size. Returns `None`
/// if the source's underlying object is gone (output disconnected, window
/// closed).
fn resolve_source_size(
    state: &ShojiWM,
    source: &ImageCaptureSource,
) -> Option<smithay::utils::Size<i32, smithay::utils::Buffer>> {
    use smithay::utils::Transform;
    if let Some(weak) = source.user_data().get::<WeakOutput>()
        && let Some(output) = weak.upgrade()
    {
        if !state.runtime_output_render_enabled(&output.name()) {
            return None;
        }
        let mode = output.current_mode()?;
        // Apply the output's transform so the captured buffer matches what
        // physically renders.
        let physical = output.current_transform().transform_size(mode.size);
        return Some(physical.to_logical(1).to_buffer(1, Transform::Normal));
    }
    if let Some(weak) = source
        .user_data()
        .get::<smithay::wayland::foreign_toplevel_list::ForeignToplevelWeakHandle>()
        && let Some(handle) = weak.upgrade()
    {
        // Find the window that owns this handle and use its geometry.
        let window = state.space.elements().find(|w| {
            w.user_data()
                .get::<ForeignToplevelHandle>()
                .is_some_and(|h| h.matches(&handle))
        })?;
        let geom = window.geometry();
        if geom.size.w > 0 && geom.size.h > 0 {
            // Buffer dims must match the scale the render path uses (cursor
            // elements come in at output-physical scale; rendering at
            // anything else creates a cursor / window scale mismatch). Pick
            // the scale of the output the window is primarily on.
            let scale = state
                .space
                .outputs_for_element(window)
                .into_iter()
                .next()
                .map(|o| o.current_scale().fractional_scale())
                .unwrap_or(1.0);
            let w = (geom.size.w as f64 * scale).round().max(1.0) as i32;
            let h = (geom.size.h as f64 * scale).round().max(1.0) as i32;
            return Some(
                smithay::utils::Size::<i32, smithay::utils::Logical>::from((w, h))
                    .to_buffer(1, Transform::Normal),
            );
        }
    }
    None
}

impl crate::protocols::hyprland_toplevel_export::HyprlandToplevelExportHandler for ShojiWM {
    fn hyprland_toplevel_export_state(
        &mut self,
    ) -> &mut crate::protocols::hyprland_toplevel_export::HyprlandToplevelExportState {
        &mut self.hyprland_toplevel_export_state
    }

    fn hyprland_toplevel_export_size(
        &self,
        handle: &crate::wlr_foreign_toplevel::WlrForeignToplevelHandle,
    ) -> Option<smithay::utils::Size<i32, smithay::utils::Buffer>> {
        use crate::wlr_foreign_toplevel::WlrForeignToplevelManagerHandler;
        let window = self.wlr_foreign_toplevel_window(handle)?;
        crate::backend::image_copy_capture_render::compute_desired_buffer_size(&self.space, &window)
    }

    fn hyprland_toplevel_export_handle_for_window_id(
        &self,
        window_id: &str,
    ) -> Option<crate::wlr_foreign_toplevel::WlrForeignToplevelHandle> {
        self.wlr_foreign_toplevel_manager_state
            .handle_for_window_id(window_id)
    }

    fn hyprland_toplevel_export_queued(&mut self) {
        self.schedule_redraw();
    }
}

impl XdgActivationHandler for ShojiWM {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        let Some((serial, seat)) = data.serial else {
            return false;
        };

        let Some(seat) = Seat::from_resource(&seat) else {
            return false;
        };
        if seat != self.seat {
            return false;
        }

        let keyboard_valid = seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.last_enter())
            .is_some_and(|last_enter| serial.is_no_older_than(&last_enter));
        if keyboard_valid {
            return true;
        }

        let pointer_valid = seat
            .get_pointer()
            .and_then(|pointer| pointer.last_enter())
            .is_some_and(|last_enter| serial.is_no_older_than(&last_enter));
        if pointer_valid {
            return true;
        }

        // Discord and Telegram commonly create activation tokens with a stale
        // serial when restoring from their tray menu. Treat tokens from our
        // own seat as user-driven so minimized windows can be shown again.
        tracing::debug!(
            ?serial,
            "accepting xdg activation token with stale serial from known seat"
        );
        true
    }

    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed().as_secs() >= 10 {
            return;
        }

        let window = self
            .space
            .elements()
            .find(|candidate| self.surface_belongs_to_window(candidate, &surface))
            .cloned();

        if let Some(window) = window {
            // Dispatch to the runtime and respect the outcome. This used to
            // hand the window the keyboard immediately afterwards regardless,
            // discarding `request_window_activate`'s return value — so no rule
            // the config layer expressed could survive an xdg-activation, and a
            // handler that deliberately declined to focus was overridden anyway.
            // `wlr_foreign_toplevel_activate` already follows this contract;
            // this makes the activation paths match it.
            //
            // Routing the fallback through `focus_window` also collapses a
            // second, divergent raise rule and drops `Serial::from(0)` — the
            // only fabricated serial in the crate, which reached smithay's
            // `enter_internal` and became the seat's `last_enter`: the exact
            // baseline `token_created` validates the next token against.
            if !self.request_window_activate(
                &window,
                crate::ssd::WindowActivateRequestSourceSnapshot::XdgActivation,
            ) {
                self.focus_window(&window, SERIAL_COUNTER.next_serial());
            }
            self.schedule_redraw();
        }
    }
}

impl FractionalScaleHandler for ShojiWM {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }

        let popup_root = self
            .popups
            .find_popup(&surface)
            .or_else(|| self.popups.find_popup(&root))
            .and_then(|popup| find_popup_root_surface(&popup).ok());

        let focused_output = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .or_else(|| self.window_keyboard_focus.clone())
            .or_else(|| {
                self.layer_shell_on_demand_focus
                    .as_ref()
                    .map(|layer| layer.wl_surface().clone())
            })
            .and_then(|focused_surface| {
                let mut focused_root = focused_surface;
                while let Some(parent) = smithay::wayland::compositor::get_parent(&focused_root) {
                    focused_root = parent;
                }
                self.output_of_root_surface(&focused_root)
            });

        let output = fractional_scale::preferred_output(
            &surface,
            &root,
            popup_root.as_ref(),
            |root| self.output_of_root_surface(root),
            || focused_output.or_else(|| self.space.outputs().next().cloned()),
        );
        if let Some(output) = output {
            smithay::wayland::compositor::with_states(&surface, |states| {
                with_fractional_scale(states, |fractional_scale| {
                    fractional_scale.set_preferred_scale(output.current_scale().fractional_scale());
                });
            });
        }
    }
}

impl ShojiWM {
    /// The output a window or layer surface with this root surface is on.
    fn output_of_root_surface(&self, root: &WlSurface) -> Option<Output> {
        self.space
            .elements()
            .find(|window| {
                window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == root)
                    || window
                        .x11_surface()
                        .and_then(|x11| x11.wl_surface())
                        .as_ref()
                        == Some(root)
            })
            .and_then(|window| self.space.outputs_for_element(window).first().cloned())
            .or_else(|| {
                self.space.outputs().find_map(|output| {
                    let map = layer_map_for_output(output);
                    let found = map
                        .layer_for_surface(root, WindowSurfaceType::TOPLEVEL)
                        .is_some();
                    drop(map);
                    found.then(|| output.clone())
                })
            })
    }
}

impl TabletSeatHandler for ShojiWM {
    type ToolFocus = WlSurface;

    fn tablet_tool_image(
        &mut self,
        _tool: &smithay::backend::input::TabletToolDescriptor,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        self.cursor_status = image;
        self.schedule_redraw();
    }
}

impl ShojiWM {
    /// Place an input-method popup (fcitx candidate window, …) relative to the
    /// text cursor. Smithay resets the popup location to the top-left of the
    /// `text_input_rectangle` every time the client reports a new cursor
    /// rectangle, which would draw the candidate list *over* the line being
    /// typed. Mirror niri's policy instead: put the popup just below the
    /// cursor rectangle, clamp it horizontally to the output, and flip it
    /// above the cursor when it would cross the output's bottom edge.
    fn position_input_method_popup(&self, surface: &PopupSurface) {
        let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) else {
            return;
        };
        let rect = surface.text_input_rectangle();

        // Global position of the parent surface's top-left corner plus the
        // output rect used to constrain the popup.
        let placement = self
            .space
            .elements()
            .find(|window| {
                window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == &parent)
            })
            .and_then(|window| {
                let geometry = self.space.element_geometry(window)?;
                let surface_origin = geometry.loc - window.geometry().loc;
                let output_geo = self
                    .space
                    .outputs()
                    .filter_map(|output| self.space.output_geometry(output))
                    .find(|output_geo| output_geo.overlaps(geometry))
                    .or_else(|| {
                        self.space
                            .outputs()
                            .filter_map(|output| self.space.output_geometry(output))
                            .next()
                    })?;
                Some((surface_origin, output_geo))
            })
            .or_else(|| {
                // Layer-shell parents (bars, launchers).
                self.space.outputs().find_map(|output| {
                    let map = layer_map_for_output(output);
                    let layer = map.layer_for_surface(&parent, WindowSurfaceType::TOPLEVEL)?;
                    let layer_geo = map.layer_geometry(layer)?;
                    let output_geo = self.space.output_geometry(output)?;
                    Some((output_geo.loc + layer_geo.loc, output_geo))
                })
            });
        let Some((surface_origin, output_geo)) = placement else {
            return;
        };

        // Work in the parent surface's local coordinate space — the same
        // space as `text_input_rectangle` and the popup's location.
        let target = Rectangle::new(output_geo.loc - surface_origin, output_geo.size);
        let mut bbox =
            smithay::desktop::utils::bbox_from_surface_tree(surface.wl_surface(), rect.loc);
        let overflow_x = (bbox.loc.x + bbox.size.w) - (target.loc.x + target.size.w);
        if overflow_x > 0 {
            bbox.loc.x -= overflow_x;
        }
        bbox.loc.x = bbox.loc.x.max(target.loc.x);
        let mut location = bbox.loc;
        location.y += rect.size.h;
        if location.y + bbox.size.h > target.loc.y + target.size.h {
            location.y = bbox.loc.y - bbox.size.h;
        }
        tracing::debug!(
            popup_surface = ?surface.wl_surface().id(),
            cursor_rect = ?rect,
            popup_size = ?bbox.size,
            ?location,
            "positioned input method popup"
        );
        surface.set_location(location);
    }
}

impl InputMethodHandler for ShojiWM {
    fn new_popup(&mut self, surface: PopupSurface) {
        self.position_input_method_popup(&surface);
        let popup_kind = PopupKind::from(surface);
        if let Err(err) = self.popups.track_popup(popup_kind.clone()) {
            tracing::warn!(?err, "failed to track input method popup");
        } else {
            self.note_popup_tracked(&popup_kind, "input-method-new-popup");
        }
    }

    fn popup_repositioned(&mut self, surface: PopupSurface) {
        self.position_input_method_popup(&surface);
        self.schedule_redraw();
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        self.note_popup_dismiss_requested(
            surface.wl_surface(),
            surface
                .get_parent()
                .map(|parent| parent.surface.id().protocol_id()),
            "input-method-dismiss-popup",
        );
        if let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) {
            let _ =
                smithay::desktop::PopupManager::dismiss_popup(&parent, &PopupKind::from(surface));
        }
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.space
            .elements()
            .find_map(|window| {
                (window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == parent))
                .then(|| window.geometry())
            })
            .unwrap_or_default()
    }
}

impl KdeDecorationHandler for ShojiWM {
    fn kde_decoration_state(
        &self,
    ) -> &smithay::wayland::shell::kde::decoration::KdeDecorationState {
        &self.kde_decoration_state
    }

    fn new_decoration(&mut self, surface: &WlSurface, decoration: &OrgKdeKwinServerDecoration) {
        self.note_kde_decoration_created(surface, decoration);
    }

    fn request_mode(
        &mut self,
        surface: &WlSurface,
        decoration: &OrgKdeKwinServerDecoration,
        mode: smithay::reexports::wayland_server::WEnum<KdeDecorationMode>,
    ) {
        if let Ok(mode) = mode.into_result() {
            self.note_kde_decoration_request(
                surface,
                decoration,
                match mode {
                    KdeDecorationMode::Client => crate::ssd::WindowDecorationModeSnapshot::Client,
                    KdeDecorationMode::Server => crate::ssd::WindowDecorationModeSnapshot::Server,
                    _ => return,
                },
            );
        }
    }

    fn release(&mut self, _decoration: &OrgKdeKwinServerDecoration, surface: &WlSurface) {
        self.remove_window_decoration_negotiation(surface);
    }
}

impl smithay::wayland::drm_syncobj::DrmSyncobjHandler for ShojiWM {
    fn drm_syncobj_state(&mut self) -> Option<&mut smithay::wayland::drm_syncobj::DrmSyncobjState> {
        self.drm_syncobj_state.as_mut()
    }
}

impl DmabufHandler for ShojiWM {
    fn dmabuf_state(&mut self) -> &mut smithay::wayland::dmabuf::DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if let Some(import) = self.winit_dmabuf_import.as_mut() {
            if import(&dmabuf) {
                let _ = notifier.successful::<ShojiWM>();
            } else {
                notifier.failed();
            }
            return;
        }
        // Every output is rendered on the GPU clients render with (`tty_render_node`), so that
        // is the one that has to take the buffer; another GPU importing it is no use.
        let render_node = self
            .tty_render_node
            .filter(|node| self.tty_backends.contains_key(node));
        let imported = self
            .tty_backends
            .iter_mut()
            .filter(|(node, _)| render_node.is_none_or(|render_node| **node == render_node))
            .any(|(_, backend)| backend.renderer.import_dmabuf(&dmabuf, None).is_ok());

        if imported || self.tty_backends.is_empty() {
            let _ = notifier.successful::<ShojiWM>();
        } else {
            notifier.failed();
        }
    }
}

impl ExtBackgroundEffectHandler for ShojiWM {
    fn capabilities(&self) -> Capability {
        Capability::Blur
    }

    fn set_blur_region(
        &mut self,
        _wl_surface: WlSurface,
        _region: smithay::wayland::compositor::RegionAttributes,
    ) {
        self.schedule_redraw();
    }

    fn unset_blur_region(&mut self, _wl_surface: WlSurface) {
        self.schedule_redraw();
    }
}

//
// Wl Data Device
//

impl SelectionHandler for ShojiWM {
    type SelectionUserData = ();
}

impl DataDeviceHandler for ShojiWM {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl DndGrabHandler for ShojiWM {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        validated: bool,
        _seat: Seat<Self>,
        location: smithay::utils::Point<f64, Logical>,
    ) {
        self.queue_end_drag(crate::dnd::DragEndKind::Dropped, validated, location);
    }

    fn cancelled(&mut self, _seat: Seat<Self>, location: smithay::utils::Point<f64, Logical>) {
        self.queue_end_drag(crate::dnd::DragEndKind::Cancelled, false, location);
    }
}

impl WaylandDndGrabHandler for ShojiWM {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        self.start_drag(source, icon, seat, serial, type_);
    }

    /// A client that takes tablet input starts a drag with the serial of the
    /// tool's down.
    fn tablet_tool_has_grab(&mut self, seat: &Seat<Self>, serial: Serial) -> bool {
        seat.tablet_seat()
            .with_tools(|tools| tools.values().any(|tool| tool.has_grab(serial)))
    }
}

impl PrimarySelectionHandler for ShojiWM {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

impl DataControlHandler for ShojiWM {
    fn data_control_state(&mut self) -> &mut DataControlState {
        &mut self.data_control_state
    }
}

impl smithay::wayland::selection::ext_data_control::DataControlHandler for ShojiWM {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::ext_data_control::DataControlState {
        &mut self.ext_data_control_state
    }
}

//
// Wl Output & Xdg Output
//

impl OutputHandler for ShojiWM {
    fn output_bound(&mut self, output: Output, wl_output: WlOutput) {
        // ext-workspace may be bound before wl_output. Refresh group/output
        // associations whenever a client creates a wl_output resource so that
        // the matching group receives output_enter regardless of bind order.
        let dh = self.display_handle.clone();
        let outputs = self.space.outputs().cloned().collect::<Vec<_>>();
        self.ext_workspace_manager_state
            .refresh_outputs(&dh, &outputs);
        // The same holds for wlr-foreign-toplevel's output_enter.
        self.wlr_foreign_toplevel_output_bound(&output, &wl_output);
    }
}

//
// wlr-screencopy
//

impl crate::protocols::screencopy::ScreencopyHandler for ShojiWM {
    fn frame(
        &mut self,
        manager: &smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        screencopy: crate::protocols::screencopy::Screencopy,
    ) {
        // Queue both with/without-damage requests for processing on the next
        // redraw of the captured output. Without-damage requests are always
        // rendered, while with-damage requests wait until damage exists.
        self.screencopy_state.push(manager, screencopy);
        self.schedule_redraw();
    }

    fn screencopy_output_enabled(&self, output: &Output) -> bool {
        self.output_capturable(&output.name())
    }

    fn screencopy_state(&mut self) -> &mut crate::protocols::screencopy::ScreencopyManagerState {
        &mut self.screencopy_state
    }
}

impl crate::protocols::color_management::ColorManagementHandler for ShojiWM {
    fn color_management_state(
        &mut self,
    ) -> &mut crate::protocols::color_management::ColorManagementState {
        &mut self.color_management_state
    }

    fn output_image_description(
        &mut self,
        wl_output: &smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) -> crate::color::ImageDescription {
        Output::from_resource(wl_output)
            .and_then(|output| {
                self.output_color
                    .get(output.name().as_str())
                    .map(|state| state.description)
            })
            .unwrap_or(crate::color::ImageDescription::SRGB)
    }

    fn surface_preferred_description(
        &mut self,
        surface: &WlSurface,
    ) -> crate::color::ImageDescription {
        // What the surface is mostly shown on: the HDR10 signal of an HDR
        // output, whose target volume tells the client how far past SDR white
        // it may go, and sRGB everywhere else. A surface not shown yet has no
        // primary output and gets sRGB; `refresh_preferred_descriptions` tells
        // the client once that changes.
        let output = smithay::wayland::compositor::with_states(surface, |states| {
            smithay::desktop::utils::surface_primary_scanout_output(surface, states)
        });
        output
            .and_then(|output| self.output_color.get(output.name().as_str()))
            .filter(|color| matches!(color.mode, crate::color::OutputColorMode::Hdr10 { .. }))
            .map_or(crate::color::ImageDescription::SRGB, |color| {
                color.description
            })
    }

    fn defer_image_description_info(
        &mut self,
        info: smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::WpImageDescriptionInfoV1,
        description: crate::color::ImageDescription,
    ) {
        // Idle callbacks run after the current wayland dispatch completes,
        // so the `done` destructor event cannot destroy the info object
        // inside the dispatch that created it (wayland-backend would then
        // write the object's data through a freed pointer; issue #1). If
        // the client is gone by the time this runs, the sends are no-ops.
        self.loop_handle.insert_idle(move |_state| {
            crate::protocols::color_management::send_information(&info, &description);
        });
    }
}

crate::delegate_screencopy!(ShojiWM);
crate::delegate_hyprland_toplevel_export!(ShojiWM);
crate::delegate_tearing_control!(ShojiWM);
crate::delegate_output_power!(ShojiWM);
crate::delegate_gamma_control!(ShojiWM);
crate::delegate_toplevel_drag!(ShojiWM);
crate::delegate_virtual_pointer!(ShojiWM);
crate::delegate_virtual_keyboard!(ShojiWM);

impl crate::protocols::virtual_pointer::VirtualPointerHandler for ShojiWM {
    fn virtual_pointer_input(
        &mut self,
        event: smithay::backend::input::InputEvent<crate::virtual_input::VirtualInput>,
    ) {
        self.process_input_event(event);
    }

    fn virtual_pointer_layout(&self) -> Option<Rectangle<i32, Logical>> {
        self.output_layout_bounds()
    }

    fn virtual_pointer_output_geometry(
        &self,
        output: &smithay::output::Output,
    ) -> Option<Rectangle<i32, Logical>> {
        self.space.output_geometry(output)
    }
}
crate::delegate_color_management!(ShojiWM);
crate::delegate_wlr_foreign_toplevel!(ShojiWM);
crate::workspace_manager::delegate_ext_workspace_manager!(ShojiWM);

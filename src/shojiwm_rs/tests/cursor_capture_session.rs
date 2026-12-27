//! A cursor capture session (ext-image-copy-capture-v1) tells its client
//! where the pointer is on the captured output or window: `enter` and
//! `position` when the pointer comes onto it, `leave` when it goes off. A
//! window has the pointer only where the user sees it under the cursor.

mod common;

use std::{cell::RefCell, rc::Rc};

use common::mouse::{Motion, Mouse};
use shojiwm_rs::{prelude::*, view::ManagedTransform};
use smithay::{backend::input::InputEvent, input::pointer::MotionEvent, utils::SERIAL_COUNTER};
use wayland_client::{
    Connection, Dispatch, QueueHandle, event_created_child,
    protocol::{wl_output, wl_pointer, wl_seat},
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1, ext_foreign_toplevel_list_v1,
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1, ext_image_capture_source_v1,
        ext_output_image_capture_source_manager_v1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_cursor_session_v1, ext_image_copy_capture_manager_v1,
        ext_image_copy_capture_session_v1,
    },
};

thread_local! {
    static EVENTS: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) };
    /// Events of the session for the cursor's image.
    static IMAGE_EVENTS: RefCell<Vec<ext_image_copy_capture_session_v1::Event>> =
        const { RefCell::new(Vec::new()) };
    static TOPLEVELS: RefCell<Vec<(ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, String)>> =
        const { RefCell::new(Vec::new()) };
    static TOP: RefCell<Option<Signal<Top>>> = const { RefCell::new(None) };
}

/// How the config shows the window `top`, which lies over `bottom`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Top {
    Covering,
    MovedAway,
    Hidden,
    HalfSize,
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Enter,
    Leave,
    Position(i32, i32),
}

fn seen() -> Vec<Seen> {
    EVENTS.with(|events| events.borrow().clone())
}

fn clear() {
    EVENTS.with(|events| events.borrow_mut().clear());
}

fn setup() {}

/// Both windows at the origin, `top` as `TOP` says.
fn setup_windows() {
    let top = signal(Top::Covering);
    TOP.with(|slot| *slot.borrow_mut() = Some(top));
    COMPOSITOR.window.composition(move |window| {
        let app_id = window.app_id();
        let shown_as = memo(move || {
            if app_id.get().as_deref() == Some("top") {
                top.get()
            } else {
                Top::Covering
            }
        });
        ManagedWindow::new()
            .rect(Prop::Derived(Rc::new(move || {
                let x = if shown_as.get() == Top::MovedAway {
                    500.0
                } else {
                    0.0
                };
                Rect::new(x, 0.0, 300.0, 300.0)
            })))
            .visible(Prop::Derived(Rc::new(move || {
                shown_as.get() != Top::Hidden
            })))
            .transform(Prop::Derived(Rc::new(move || {
                let scale = if shown_as.get() == Top::HalfSize {
                    0.5
                } else {
                    1.0
                };
                ManagedTransform {
                    origin_x: 0.0,
                    origin_y: 0.0,
                    scale_x: scale,
                    scale_y: scale,
                    ..Default::default()
                }
            })))
            .child(ClientWindow::new())
    });
}

/// Change how `top` is shown, then do what a frame does first: re-read the
/// windows. The pointer does not move.
fn show_top(session: &mut common::Session, top: Top) {
    TOP.with(|slot| slot.borrow().as_ref().unwrap().set(top));
    session.state.runtime_poll_dirty = true;
    refresh(session);
}

fn refresh(session: &mut common::Session) {
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();
}

/// Move the pointer to `x`, `y` with a mouse, through the input path.
fn move_mouse(session: &mut common::Session, x: f64, y: f64) {
    let from = session.state.seat.get_pointer().unwrap().current_location();
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotion {
            event: Motion {
                time: 1000,
                dx: x - from.x,
                dy: y - from.y,
            },
        });
    session.roundtrip();
}

/// `bottom` and `top` mapped, the pointer at 100, 120 over both.
fn session_with_windows() -> common::Session {
    let mut session = common::Session::new(setup_windows);
    let _: ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1 =
        session.bind("ext_foreign_toplevel_list_v1", 1);
    session.map_toplevel_with_buffer("bottom", 300, 300);
    session.map_toplevel_with_buffer("top", 300, 300);
    refresh(&mut session);
    move_mouse(&mut session, 100.0, 120.0);
    session
}

/// Follow the pointer on the window of `app_id`.
fn watch_window(session: &mut common::Session, app_id: &str) {
    let qh = session.queue.handle();
    let toplevel = TOPLEVELS.with(|toplevels| {
        let toplevels = toplevels.borrow();
        let found = toplevels.iter().find(|(_, candidate)| candidate == app_id);
        found.expect("the window is announced").0.clone()
    });
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let pointer = seat.get_pointer(&qh, ());
    let sources: ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 =
        session.bind("ext_foreign_toplevel_image_capture_source_manager_v1", 1);
    let captures: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 =
        session.bind("ext_image_copy_capture_manager_v1", 1);
    let source = sources.create_source(&toplevel, &qh, ());
    captures.create_pointer_cursor_session(&source, &pointer, &qh, ());
    session.roundtrip();
}

/// What the input path does on motion: move the pointer, then tell the
/// cursor sessions.
fn move_pointer(session: &mut common::Session, x: f64, y: f64) {
    let state = &mut session.state;
    let pointer = state.seat.get_pointer().unwrap();
    let location = (x, y).into();
    state.pointer_contents = state.pointer_contents_at(location);
    let under = state.pointer_contents.surface.clone();
    pointer.motion(
        state,
        under,
        &MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: 0,
        },
    );
    pointer.frame(state);
    state.update_cursor_capture_sessions();
    session.roundtrip();
}

#[test]
fn cursor_session_follows_the_pointer_on_its_output() {
    let mut session = common::Session::new(setup);
    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let pointer = seat.get_pointer(&qh, ());
    let output: wl_output::WlOutput = session.bind("wl_output", 1);
    let sources: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 =
        session.bind("ext_output_image_capture_source_manager_v1", 1);
    let captures: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 =
        session.bind("ext_image_copy_capture_manager_v1", 1);
    let source = sources.create_source(&output, &qh, ());
    move_pointer(&mut session, 2000.0, 100.0);
    captures.create_pointer_cursor_session(&source, &pointer, &qh, ());
    session.roundtrip();
    // The pointer is off the only output: the session says nothing yet.
    assert_eq!(seen(), vec![]);

    // The test output is 1024x768 at scale 1: buffer pixels are logical ones.
    move_pointer(&mut session, 100.5, 200.25);
    assert_eq!(seen(), vec![Seen::Enter, Seen::Position(100, 200)]);

    clear();
    move_pointer(&mut session, 300.0, 400.0);
    assert_eq!(seen(), vec![Seen::Position(300, 400)]);

    clear();
    move_pointer(&mut session, 2000.0, 100.0);
    assert_eq!(seen(), vec![Seen::Leave]);
}

#[test]
fn cursor_session_follows_the_pointer_on_a_window() {
    let mut session = session_with_windows();
    watch_window(&mut session, "top");
    assert_eq!(seen(), vec![Seen::Enter, Seen::Position(100, 120)]);

    clear();
    move_mouse(&mut session, 110.0, 130.0);
    assert_eq!(seen(), vec![Seen::Position(110, 130)]);

    clear();
    move_mouse(&mut session, 400.0, 130.0);
    assert_eq!(seen(), vec![Seen::Leave]);
}

#[test]
fn a_covered_window_does_not_have_the_pointer() {
    for uncovered in [Top::MovedAway, Top::Hidden] {
        clear();
        let mut session = session_with_windows();
        watch_window(&mut session, "bottom");
        assert_eq!(seen(), vec![]);

        // Without any motion.
        show_top(&mut session, uncovered);
        assert_eq!(
            seen(),
            vec![Seen::Enter, Seen::Position(100, 120)],
            "{uncovered:?}"
        );
        TOPLEVELS.with(|toplevels| toplevels.borrow_mut().clear());
    }
}

#[test]
fn a_window_that_goes_from_under_a_still_pointer_loses_it() {
    for gone in [Top::MovedAway, Top::Hidden] {
        let mut session = session_with_windows();
        watch_window(&mut session, "top");
        clear();
        show_top(&mut session, gone);
        assert_eq!(seen(), vec![Seen::Leave], "{gone:?}");
        TOPLEVELS.with(|toplevels| toplevels.borrow_mut().clear());
    }
}

#[test]
fn a_window_under_a_layer_or_the_lock_screen_does_not_have_the_pointer() {
    let mut session = session_with_windows();
    watch_window(&mut session, "top");
    move_mouse(&mut session, 100.0, 20.0);
    clear();
    let layer = session.map_layer("panel");
    session.attach_buffer(&layer, 1024, 40);
    refresh(&mut session);
    assert_eq!(seen(), vec![Seen::Leave]);

    clear();
    move_mouse(&mut session, 100.0, 120.0);
    assert_eq!(seen(), vec![Seen::Enter, Seen::Position(100, 120)]);

    clear();
    let lock = session.lock_session();
    refresh(&mut session);
    assert_eq!(seen(), vec![Seen::Leave]);
    clear();
    move_mouse(&mut session, 110.0, 120.0);
    assert_eq!(seen(), vec![]);

    lock.unlock_and_destroy();
    session.roundtrip();
    refresh(&mut session);
    assert_eq!(seen(), vec![Seen::Enter, Seen::Position(110, 120)]);
}

/// A capture has the window's content at its own size, however the config
/// draws it.
#[test]
fn the_position_on_a_scaled_window_is_the_one_in_its_content() {
    let mut session = session_with_windows();
    watch_window(&mut session, "top");
    clear();
    show_top(&mut session, Top::HalfSize);
    assert_eq!(seen(), vec![Seen::Position(200, 240)]);

    clear();
    move_mouse(&mut session, 160.0, 120.0);
    assert_eq!(seen(), vec![Seen::Leave]);
}

/// A capture leaves out the shadows a client draws around its window.
#[test]
fn the_position_does_not_count_client_side_shadows() {
    let mut session = session_with_windows();
    let (surface, xdg) = session.map_toplevel_with_xdg_surface("shadows", 360, 360);
    xdg.set_window_geometry(30, 30, 300, 300);
    surface.commit();
    session.roundtrip();
    refresh(&mut session);
    watch_window(&mut session, "shadows");
    assert_eq!(seen(), vec![Seen::Enter, Seen::Position(100, 120)]);
}

/// The cursor's image cannot be captured, and a client that asks for it is
/// told so at once. It is told where the pointer is all the same.
#[test]
fn the_session_for_the_cursor_image_is_stopped() {
    let mut session = common::Session::new(setup);
    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let pointer = seat.get_pointer(&qh, ());
    let output: wl_output::WlOutput = session.bind("wl_output", 1);
    let sources: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 =
        session.bind("ext_output_image_capture_source_manager_v1", 1);
    let captures: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 =
        session.bind("ext_image_copy_capture_manager_v1", 1);
    let source = sources.create_source(&output, &qh, ());
    let cursor = captures.create_pointer_cursor_session(&source, &pointer, &qh, ());
    cursor.get_capture_session(&qh, ());
    session.roundtrip();
    IMAGE_EVENTS.with(|events| {
        let events = events.borrow();
        assert!(
            matches!(
                events[..],
                [ext_image_copy_capture_session_v1::Event::Stopped]
            ),
            "{events:?}"
        );
    });

    clear();
    move_mouse(&mut session, 100.0, 200.0);
    assert_eq!(seen(), vec![Seen::Position(100, 200)]);

    cursor.destroy();
    session.roundtrip();
    let state = &session.state;
    assert!(state.image_copy_cursor_sessions.is_empty());
    assert!(state.image_copy_capture_state.cursor_sessions().is_empty());
}

impl Dispatch<ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1, ()>
    for common::Client
{
    fn event(
        _: &mut Self,
        _: &ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let seen = match event {
            ext_image_copy_capture_cursor_session_v1::Event::Enter => Seen::Enter,
            ext_image_copy_capture_cursor_session_v1::Event::Leave => Seen::Leave,
            ext_image_copy_capture_cursor_session_v1::Event::Position { x, y } => {
                Seen::Position(x, y)
            }
            _ => return,
        };
        EVENTS.with(|events| events.borrow_mut().push(seen));
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()>
    for common::Client
{
    fn event(
        _: &mut Self,
        _: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        IMAGE_EVENTS.with(|events| events.borrow_mut().push(event));
    }
}

impl Dispatch<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        _: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(common::Client, ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE =>
            (ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        toplevel: &ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_handle_v1::Event::AppId { app_id } = event {
            TOPLEVELS.with(|toplevels| toplevels.borrow_mut().push((toplevel.clone(), app_id)));
        }
    }
}

macro_rules! ignore_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for common::Client {
            fn event(_: &mut Self, _: &$proxy, _: <$proxy as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(
    wl_pointer::WlPointer,
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1
);

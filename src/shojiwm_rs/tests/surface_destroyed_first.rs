//! A client that destroys a window's `wl_surface` before its `xdg_toplevel`:
//! the window leaves the space at the next refresh, and the toplevel is only
//! cleaned up later, when the client exits.

mod common;

use std::{
    cell::Cell,
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use shojiwm_lib::{backend::snapshot::LiveWindowSnapshot, ssd::LogicalRect};
use shojiwm_rs::prelude::*;
use smithay::{
    backend::{
        allocator::{Fourcc, gbm::GbmDevice},
        egl::{EGLContext, EGLDisplay},
        renderer::{
            Offscreen,
            element::Id,
            gles::{GlesRenderer, GlesTexture},
        },
    },
    wayland::foreign_toplevel_list::ForeignToplevelHandle,
};

const SIZE: i32 = 200;
const CLOSE_ANIMATION_MS: u64 = 300;

thread_local! {
    static STARTED: Cell<usize> = const { Cell::new(0) };
    static CLOSED: Cell<usize> = const { Cell::new(0) };
}

fn setup() {
    COMPOSITOR.window.composition(|_| {
        ManagedWindow::new()
            .rect(Rect::new(0.0, 0.0, SIZE as f64, SIZE as f64))
            .child(ClientWindow::new())
    });
    COMPOSITOR
        .event
        .on_open(|window| window.set_close_animation_duration(CLOSE_ANIMATION_MS));
    COMPOSITOR
        .event
        .on_start_close(|_| STARTED.set(STARTED.get() + 1));
    COMPOSITOR.event.on_close(|_| CLOSED.set(CLOSED.get() + 1));
}

fn renderer() -> Option<GlesRenderer> {
    let device = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/dri/renderD128")
        .ok()?;
    let gbm = GbmDevice::new(device).ok()?;
    // SAFETY: the display and context are used on this thread only.
    unsafe {
        let context = EGLContext::new(&EGLDisplay::new(gbm).ok()?).ok()?;
        GlesRenderer::new(context).ok()
    }
}

/// What a frame leaves behind for the window's close animation.
fn close_snapshot(renderer: &mut GlesRenderer) -> LiveWindowSnapshot {
    let texture: GlesTexture = renderer
        .create_buffer(Fourcc::Abgr8888, (SIZE, SIZE).into())
        .unwrap();
    LiveWindowSnapshot {
        id: Id::new(),
        texture,
        rect: LogicalRect::new(0, 0, SIZE, SIZE),
        z_index: 0,
        has_client_content: true,
        scene_signature: 0,
        render_states: Default::default(),
        damage: Default::default(),
    }
}

/// One pass of the compositor's loop, without the drawing.
fn frame(session: &mut common::Session) {
    session
        .event_loop
        .dispatch(Some(Duration::from_millis(5)), &mut session.state)
        .unwrap();
    session.state.space.refresh();
    session.state.refresh_window_decorations().unwrap();
}

/// A window whose surface the client destroyed; its toplevel is still there.
/// Returns the window's taskbar handle.
fn destroy_surface(
    session: &mut common::Session,
    snapshot: Option<LiveWindowSnapshot>,
) -> ForeignToplevelHandle {
    let surface = session.map_toplevel_with_buffer("a", SIZE, SIZE);
    session.state.refresh_window_decorations().unwrap();
    let window = session.state.space.elements().next().unwrap().clone();
    if let Some(snapshot) = snapshot {
        let id = session.state.snapshot_window(&window).id;
        session.state.live_window_snapshots.insert(id, snapshot);
    }

    surface.destroy();
    session.connection.flush().unwrap();
    frame(session);
    assert_eq!(session.state.space.elements().count(), 0);
    let handle = window.user_data().get::<ForeignToplevelHandle>();
    handle.expect("the window was never announced").clone()
}

fn exit_client(session: &common::Session) {
    let socket = session.connection.backend().poll_fd().try_clone_to_owned();
    UnixStream::from(socket.unwrap())
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
}

#[test]
fn its_taskbar_handle_closes_when_the_client_exits() {
    let mut session = common::Session::new(setup);
    let handle = destroy_surface(&mut session, None);

    exit_client(&session);
    frame(&mut session);
    assert!(handle.is_closed(), "a ghost stays on the taskbar");
    assert!(session.state.xdg_toplevel_windows.is_empty());
    assert_eq!(CLOSED.get(), 1);
}

#[test]
fn its_close_animation_outlives_the_client() {
    let Some(mut renderer) = renderer() else {
        eprintln!("skipping: no GPU render node available");
        return;
    };
    let mut session = common::Session::new(setup);
    let handle = destroy_surface(&mut session, Some(close_snapshot(&mut renderer)));
    assert_eq!(STARTED.get(), 1, "no close animation started");

    exit_client(&session);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !session.state.closing_window_snapshots.is_empty() {
        assert_eq!(CLOSED.get(), 0, "reported closed while still animating");
        assert!(Instant::now() < deadline, "the close never finished");
        frame(&mut session);
    }
    assert!(handle.is_closed());
    assert_eq!((STARTED.get(), CLOSED.get()), (1, 1));
}

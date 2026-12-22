//! A window the config hides is drawn on no output, so no repaint clears its
//! presentation barriers (wp_fifo_v1, wp_commit_timing_v1). They are released
//! apart from repaints instead, at most once a second: a client drawing while
//! hidden neither freezes nor runs at the refresh rate.

mod common;

use std::time::{Duration, Instant};

use shojiwm_rs::prelude::*;
use smithay::{
    desktop::Window as SpaceWindow,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface as ServerSurface},
    wayland::compositor::{SurfaceAttributes, with_states},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_compositor, wl_region, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    commit_timing::v1::client::{wp_commit_timer_v1, wp_commit_timing_manager_v1},
    fifo::v1::client::{wp_fifo_manager_v1, wp_fifo_v1},
};

const SIZE: i32 = 200;

/// Every window is kept mapped but hidden, as a minimized one.
fn setup() {
    COMPOSITOR.window.composition(|_| {
        ManagedWindow::new()
            .rect(Rect::new(0.0, 0.0, SIZE as f64, SIZE as f64))
            .visible(false)
            .child(ClientWindow::new())
    });
}

fn server_window(session: &common::Session, protocol_id: u32) -> SpaceWindow {
    session
        .state
        .space
        .elements()
        .find(|window| {
            window
                .toplevel()
                .is_some_and(|toplevel| toplevel.wl_surface().id().protocol_id() == protocol_id)
        })
        .cloned()
        .expect("the toplevel is not in the space")
}

/// Maps a toplevel the config hides, and its server side surface.
fn hidden_toplevel(session: &mut common::Session) -> (WlSurface, ServerSurface) {
    let surface = session.map_toplevel_with_buffer("hidden", SIZE, SIZE);
    // A frame re-reads the windows first; the config's `visible(false)` lands then.
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();

    let window = server_window(session, surface.id().protocol_id());
    assert!(
        !session.state.window_drawn_on_any_output(&window),
        "the config must hide the window, else a repaint clears its barriers"
    );
    let server_surface = window.toplevel().unwrap().wl_surface().clone();
    (surface, server_surface)
}

/// The width of the opaque region stands for the content of a commit: unlike
/// the buffer, which the commit handler takes, it stays in the current state.
fn opaque_width(surface: &ServerSurface) -> Option<i32> {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .opaque_region
            .as_ref()
            .and_then(|region| region.rects.first())
            .map(|(_, rect)| rect.size.w)
    })
}

fn set_opaque_width(session: &common::Session, surface: &WlSurface, width: i32) {
    let qh = session.queue.handle();
    let compositor: wl_compositor::WlCompositor = session.bind("wl_compositor", 1);
    let region = compositor.create_region(&qh, ());
    region.add(0, 0, width, SIZE);
    surface.set_opaque_region(Some(&region));
}

/// Round trips until the surface shows `width`, or `timeout` passes.
fn wait_for_width(
    session: &mut common::Session,
    surface: &ServerSurface,
    width: i32,
    timeout: Duration,
) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        session.roundtrip();
        if opaque_width(surface) == Some(width) {
            return Some(start.elapsed());
        }
    }
    None
}

#[test]
fn fifo_frame_of_a_hidden_window_is_released_without_a_repaint() {
    let mut session = common::Session::new(setup);
    let (surface, server_surface) = hidden_toplevel(&mut session);
    let qh = session.queue.handle();
    let fifo_manager: wp_fifo_manager_v1::WpFifoManagerV1 = session.bind("wp_fifo_manager_v1", 1);
    let fifo = fifo_manager.get_fifo(&surface, &qh, ());

    // First content update: sets the barrier, waits for nothing, so it applies.
    fifo.set_barrier();
    surface.commit();
    session.roundtrip();
    assert_eq!(opaque_width(&server_surface), None);

    // Second content update: waits for the barrier of the first one. Nothing
    // repaints here, the way an idle desktop would not.
    set_opaque_width(&session, &surface, 10);
    fifo.wait_barrier();
    surface.commit();
    assert!(
        wait_for_width(
            &mut session,
            &server_surface,
            10,
            Duration::from_millis(300)
        )
        .is_some(),
        "the hidden window's FIFO barrier was never released: its commit stays blocked"
    );
}

#[test]
fn fifo_frames_of_a_hidden_window_are_throttled() {
    let mut session = common::Session::new(setup);
    let (surface, server_surface) = hidden_toplevel(&mut session);
    let qh = session.queue.handle();
    let fifo_manager: wp_fifo_manager_v1::WpFifoManagerV1 = session.bind("wp_fifo_manager_v1", 1);
    let fifo = fifo_manager.get_fifo(&surface, &qh, ());

    // A client in a FIFO present mode: every frame waits for the barrier of
    // the one before and sets its own.
    let frame = |session: &mut common::Session, width: i32| {
        set_opaque_width(session, &surface, width);
        fifo.wait_barrier();
        fifo.set_barrier();
        surface.commit();
        session.roundtrip();
    };
    // The barrier of the first frame is released at once: nothing was released
    // for a while, so a single redraw goes through.
    frame(&mut session, 10);
    frame(&mut session, 20);
    assert_eq!(opaque_width(&server_surface), Some(20));

    // The next one waits for the throttle, repaints or not.
    frame(&mut session, 30);
    assert_eq!(
        opaque_width(&server_surface),
        Some(20),
        "a hidden window's frames must not follow each other at once"
    );
    let output = session.state.space.outputs().next().cloned().unwrap();
    session.state.signal_post_repaint_barriers(&output);
    session.roundtrip();
    assert_eq!(
        opaque_width(&server_surface),
        Some(20),
        "a repaint must not release the barriers of a window it does not draw"
    );

    let waited = wait_for_width(&mut session, &server_surface, 30, Duration::from_secs(3))
        .expect("the throttled frame was never released");
    assert!(
        waited >= Duration::from_millis(700),
        "released after {waited:?}, before the throttle interval"
    );
}

#[test]
fn commit_timing_frame_of_a_hidden_window_is_released() {
    let mut session = common::Session::new(setup);
    let (surface, server_surface) = hidden_toplevel(&mut session);
    let qh = session.queue.handle();
    let manager: wp_commit_timing_manager_v1::WpCommitTimingManagerV1 =
        session.bind("wp_commit_timing_manager_v1", 1);
    let timer = manager.get_timer(&surface, &qh, ());

    // A target time long past: the commit is due at once, yet blocked until
    // something releases it, which repaints only did for windows they draw.
    set_opaque_width(&session, &surface, 10);
    timer.set_timestamp(0, 1, 0);
    surface.commit();
    assert!(
        wait_for_width(
            &mut session,
            &server_surface,
            10,
            Duration::from_millis(300)
        )
        .is_some(),
        "the hidden window's commit-timing barrier was never released"
    );
}

macro_rules! ignore_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for common::Client {
            fn event(_: &mut Self, _: &$proxy, _: <$proxy as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(
    wp_fifo_manager_v1::WpFifoManagerV1,
    wp_fifo_v1::WpFifoV1,
    wp_commit_timing_manager_v1::WpCommitTimingManagerV1,
    wp_commit_timer_v1::WpCommitTimerV1,
    wl_region::WlRegion
);

//! A window in the Fullscreen state stacks above the Top layers (a taskbar):
//! input and both renderers ask `ShojiWM::fullscreen_window_above_top`. It
//! holds also when the window cannot take the direct scanout path, and the bar
//! keeps the part of the output that the window leaves uncovered. A window
//! that covers the output without the state is not guessed to be fullscreen.

mod common;

use std::rc::Rc;

use shojiwm_rs::prelude::*;
use smithay::reexports::wayland_server::Resource;
use wayland_client::{Proxy, protocol::wl_surface};

const OUTPUT_W: i32 = 1024;
const OUTPUT_H: i32 = 768;

const BAR_H: i32 = 40;

/// `full` windows get the whole output; `short` ones leave a 68 px strip at
/// the bottom, and `tile` ones start below the bar, as in a config that keeps
/// a fullscreen window in its place.
fn setup() {
    // A listener accepts the request: the compositor keeps the Fullscreen
    // state it staged, and the rect stays the config's.
    COMPOSITOR.event.on_window_fullscreen_request(|_, _| {});
    COMPOSITOR.window.composition(|window| {
        let app_id = window.app_id();
        ManagedWindow::new()
            .rect(Prop::Derived(Rc::new(move || {
                let (y, height) = match app_id.get().as_deref() {
                    Some("full") => (0, OUTPUT_H),
                    Some("tile") => (BAR_H, OUTPUT_H - BAR_H),
                    _ => (0, OUTPUT_H - 68),
                };
                Rect::new(0.0, y as f64, OUTPUT_W as f64, height as f64)
            })))
            .child(ClientWindow::new())
    });
}

fn output(session: &common::Session) -> smithay::output::Output {
    session.state.space.outputs().next().unwrap().clone()
}

fn above_top(session: &common::Session) -> Option<u32> {
    session
        .state
        .fullscreen_window_above_top(&output(session))
        .and_then(|window| window.toplevel().map(|t| t.wl_surface().id().protocol_id()))
}

/// What the pointer lands on at the bar's place (the top edge).
fn under_bar(session: &common::Session) -> Option<u32> {
    session
        .state
        .surface_under((500.0, 5.0).into())
        .map(|(surface, _)| surface.id().protocol_id())
}

/// A taskbar on the Top layer across the top of the output.
fn map_bar(session: &mut common::Session) -> wl_surface::WlSurface {
    let bar = session.map_layer("bar");
    session.attach_buffer(&bar, OUTPUT_W, BAR_H);
    bar
}

fn settle(session: &mut common::Session) {
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();
}

#[test]
fn a_fullscreen_window_stacks_above_top_even_when_it_does_not_cover_the_output() {
    let mut session = common::Session::new(setup);
    let bar = map_bar(&mut session);
    let (surface, toplevel) = session.map_toplevel_with_toplevel("short", OUTPUT_W, OUTPUT_H - 68);
    settle(&mut session);
    let bar_id = Proxy::id(&bar).protocol_id();
    let window_id = Proxy::id(&surface).protocol_id();
    assert_eq!(above_top(&session), None);
    assert_eq!(under_bar(&session), Some(bar_id));

    toplevel.set_fullscreen(None);
    session.roundtrip();
    settle(&mut session);
    // The client acks the configure and commits.
    session.attach_buffer(&surface, OUTPUT_W, OUTPUT_H - 68);
    settle(&mut session);
    assert_eq!(above_top(&session), Some(window_id));
    assert_eq!(under_bar(&session), Some(window_id));
}

#[test]
fn a_wayland_window_that_covers_the_output_is_not_guessed_fullscreen() {
    let mut session = common::Session::new(setup);
    let bar = map_bar(&mut session);
    session.map_toplevel_with_buffer("full", OUTPUT_W, OUTPUT_H);
    settle(&mut session);
    assert_eq!(above_top(&session), None);
    assert_eq!(under_bar(&session), Some(Proxy::id(&bar).protocol_id()));
}

#[test]
fn a_fullscreen_window_below_the_bar_leaves_the_bar_its_clicks() {
    let mut session = common::Session::new(setup);
    let bar = map_bar(&mut session);
    let height = OUTPUT_H - BAR_H;
    let (surface, toplevel) = session.map_toplevel_with_toplevel("tile", OUTPUT_W, height);
    settle(&mut session);
    toplevel.set_fullscreen(None);
    session.roundtrip();
    settle(&mut session);
    session.attach_buffer(&surface, OUTPUT_W, height);
    settle(&mut session);
    assert_eq!(
        above_top(&session),
        Some(Proxy::id(&surface).protocol_id()),
        "the bar stacks behind the window"
    );
    assert_eq!(
        under_bar(&session),
        Some(Proxy::id(&bar).protocol_id()),
        "but the window is not there"
    );
}

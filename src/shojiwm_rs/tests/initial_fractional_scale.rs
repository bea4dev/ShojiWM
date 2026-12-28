//! A window gets the fractional scale of the screen it opens on with its first
//! configure, before its first buffer: a client that draws its first frame at
//! another scale shrinks or grows on the next one.

mod common;

use std::cell::RefCell;

use shojiwm_rs::prelude::*;
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use wayland_client::{Connection, Dispatch, QueueHandle, protocol::wl_compositor};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::xdg::shell::client::xdg_wm_base;

thread_local! {
    /// Every preferred scale the client was told, in 120ths.
    static SCALES: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// Windows open on the second screen, at its left edge.
fn setup() {
    COMPOSITOR.window.composition(|_| {
        ManagedWindow::new()
            .rect(Rect::new(1100.0, 100.0, 300.0, 200.0))
            .child(ClientWindow::new())
    });
}

/// Windows of the second screen's workspace open where it is scrolled to, off every screen.
fn setup_scrolled_off() {
    COMPOSITOR.window.composition(|_| {
        ManagedWindow::new()
            .rect(Rect::new(-3000.0, 100.0, 300.0, 200.0))
            .visible_outputs(Some(vec!["TEST-2".to_owned()]))
            .child(ClientWindow::new())
    });
}

/// A 4K screen at 1.875 right of the session's TEST-1, at scale 1.
fn add_fractional_output(session: &mut common::Session) {
    let output = Output::new(
        "TEST-2".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "test".into(),
            model: "test".into(),
            serial_number: String::new(),
        },
    );
    let mode = Mode {
        size: (3840, 2160).into(),
        refresh: 60_000,
    };
    output.change_current_state(
        Some(mode),
        None,
        Some(Scale::Fractional(1.875)),
        Some((1024, 0).into()),
    );
    output.set_preferred(mode);
    session.state.create_output_global(&output);
    session.state.space.map_output(&output, (1024, 0));
    session.roundtrip();
}

/// Opens a window the way a toolkit does (the scale object first, then the role, then the
/// initial commit with no buffer) and returns every scale it was told, in 120ths.
fn scales_told_before_the_first_buffer(setup: fn()) -> Vec<u32> {
    let mut session = common::Session::new(setup);
    add_fractional_output(&mut session);
    let qh = session.queue.handle();
    let compositor: wl_compositor::WlCompositor = session.bind("wl_compositor", 1);
    let shell: xdg_wm_base::XdgWmBase = session.bind("xdg_wm_base", 1);
    let scales: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1 =
        session.bind("wp_fractional_scale_manager_v1", 1);

    let surface = compositor.create_surface(&qh, ());
    scales.get_fractional_scale(&surface, &qh, ());
    let xdg = shell.get_xdg_surface(&surface, &qh, ());
    xdg.get_toplevel(&qh, ());
    surface.commit();
    session.roundtrip();

    SCALES.with(|scales| scales.borrow().clone())
}

#[test]
fn a_window_gets_the_scale_of_the_screen_it_opens_on_before_its_first_buffer() {
    let told = scales_told_before_the_first_buffer(setup);
    assert_eq!(
        told.last(),
        Some(&225),
        "the last scale before the first buffer is the 1.875 of TEST-2: {told:?}"
    );
}

/// A window off every screen is still shown on its `visibleOutputs` once its workspace scrolls
/// in, and every frame tells it that screen's scale: so does its first configure.
#[test]
fn a_window_opening_off_screen_gets_the_scale_of_its_visible_output() {
    let told = scales_told_before_the_first_buffer(setup_scrolled_off);
    assert_eq!(
        told.last(),
        Some(&225),
        "the last scale before the first buffer is the 1.875 of TEST-2: {told:?}"
    );
}

impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            SCALES.with(|scales| scales.borrow_mut().push(scale));
        }
    }
}

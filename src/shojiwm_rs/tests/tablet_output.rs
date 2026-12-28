//! A pen covers the output the pointer is on, not the whole layout: it never
//! takes the pointer to another output.

mod common;

use common::{
    mouse::{Absolute, Mouse},
    tablet::{Pen, Tablet, TabletDevice},
};
use shojiwm_rs::prelude::*;
use smithay::backend::input::InputEvent;

/// TEST-1 is 1024x768 at (0, 0); this one goes right of it, at (1024, 0).
fn setup() {
    COMPOSITOR.output.create(HeadlessOutputOptions {
        width: 800,
        height: 600,
        ..Default::default()
    });
}

fn session() -> common::Session {
    let mut session = common::Session::new(setup);
    session.roundtrip();
    assert_eq!(session.state.space.outputs().count(), 2);
    session
        .state
        .process_input_event(InputEvent::<Tablet>::DeviceAdded {
            device: TabletDevice,
        });
    session
}

fn pointer(session: &common::Session) -> (f64, f64) {
    let location = session.state.seat.get_pointer().unwrap().current_location();
    (location.x, location.y)
}

fn mouse_to(session: &mut common::Session, x: f64, y: f64) {
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute {
                time: 0,
                x: x / 1824.0,
                y: y / 768.0,
            },
        });
}

/// Brings the pen into range at a fraction of the tablet's surface.
fn pen_in(session: &mut common::Session, x: f64, y: f64) -> (f64, f64) {
    session
        .state
        .process_input_event(InputEvent::<Tablet>::TabletToolProximity {
            event: Pen {
                time: 1,
                x,
                y,
                ..Default::default()
            },
        });
    pointer(session)
}

fn pen_to(session: &mut common::Session, x: f64, y: f64) -> (f64, f64) {
    session
        .state
        .process_input_event(InputEvent::<Tablet>::TabletToolAxis {
            event: Pen {
                time: 2,
                x,
                y,
                ..Default::default()
            },
        });
    pointer(session)
}

#[test]
fn the_pen_stays_on_the_output_the_pointer_is_on() {
    let mut session = session();

    mouse_to(&mut session, 100.0, 100.0);
    assert_eq!(pen_in(&mut session, 0.75, 0.5), (768.0, 384.0));
    assert_eq!(pen_to(&mut session, 0.25, 0.25), (256.0, 192.0));

    mouse_to(&mut session, 1500.0, 100.0);
    assert_eq!(pen_in(&mut session, 0.25, 0.5), (1224.0, 300.0));
    assert_eq!(pen_to(&mut session, 0.0, 0.0), (1024.0, 0.0));
}

#[test]
fn the_edge_of_the_tablet_is_the_edge_of_the_output() {
    let mut session = session();

    mouse_to(&mut session, 100.0, 100.0);
    // One past the last pixel of TEST-1 is the first pixel of its neighbour.
    assert_eq!(pen_in(&mut session, 1.0, 0.5), (1023.5, 384.0));
    assert_eq!(pen_to(&mut session, 0.5, 0.5), (512.0, 384.0));

    mouse_to(&mut session, 1500.0, 100.0);
    // Below the second output there is a gap in the layout.
    assert_eq!(pen_in(&mut session, 0.5, 1.0), (1424.0, 599.5));
}

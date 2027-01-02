//! `COMPOSITOR.cursor.get_position()` is where the cursor is, also while an
//! input grab holds the pointer: the config's overview and window switcher
//! hide the motion from everything else, and ask for it when they close.

mod common;

use common::mouse::{Absolute, Mouse};
use shojiwm_rs::prelude::*;
use smithay::backend::input::InputEvent;

fn move_to(session: &mut common::Session, x: f64, y: f64) {
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute { time: 1, x, y },
        });
    session.roundtrip();
}

/// What the config is told, next to where the compositor has the cursor.
fn told_and_actual(session: &common::Session) -> [(f64, f64); 2] {
    let told = COMPOSITOR
        .cursor
        .get_position()
        .expect("the cursor has moved");
    let actual = session.state.seat.get_pointer().unwrap().current_location();
    [(told.x, told.y), (actual.x, actual.y)]
}

#[test]
fn the_position_keeps_up_during_an_input_grab() {
    let mut session = common::Session::new(|| {});
    move_to(&mut session, 0.25, 0.25);
    let [told, before] = told_and_actual(&session);
    assert_eq!(told, before);

    let grab = COMPOSITOR.input.grab(InputGrabOptions::new());
    session.roundtrip();
    assert!(session.state.runtime_input_grab.is_some());
    move_to(&mut session, 0.75, 0.5);
    let [told, moved] = told_and_actual(&session);
    assert_ne!(moved, before);
    assert_eq!(told, moved, "moved by the mouse");

    COMPOSITOR
        .cursor
        .set_position(CursorPosition::Global { x: 100.0, y: 200.0 });
    session.roundtrip();
    assert_eq!(
        told_and_actual(&session),
        [(100.0, 200.0); 2],
        "moved by the config"
    );

    grab.release();
    session.roundtrip();
    assert!(session.state.runtime_input_grab.is_none());
    assert_eq!(told_and_actual(&session), [(100.0, 200.0); 2]);
}

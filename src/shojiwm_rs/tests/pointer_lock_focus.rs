//! A client's pointer lock holds only while its window has the keyboard: a
//! window that takes the focus unlocks it, and a persistent lock comes back
//! with the focus.

mod common;

use std::cell::RefCell;

use common::mouse::{Absolute, Button, Mouse};
use shojiwm_rs::prelude::*;
use smithay::{
    backend::input::{InputEvent, KeyState, Keycode},
    input::keyboard::FilterResult,
    utils::SERIAL_COUNTER,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_pointer, wl_seat},
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};

thread_local! {
    static EVENTS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

fn setup() {
    COMPOSITOR.window.composition(|_| ClientWindow::new());
    // What the test asks of a window from outside a callback is collected
    // on the scheduler's next turn, and a timer keeps it turning.
    set_interval(1.0, || {});
}

fn tap_key(session: &mut common::Session) {
    let keyboard = session.state.seat.get_keyboard().unwrap();
    for state in [KeyState::Pressed, KeyState::Released] {
        keyboard.input::<(), _>(
            &mut session.state,
            Keycode::new(30 + 8),
            state,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, _| FilterResult::Forward,
        );
    }
    session.roundtrip();
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let name = match event {
            zwp_locked_pointer_v1::Event::Locked => "locked",
            zwp_locked_pointer_v1::Event::Unlocked => "unlocked",
            _ => return,
        };
        EVENTS.with_borrow_mut(|events| events.push(name));
    }
}

impl Dispatch<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
        _: zwp_pointer_constraints_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wl_pointer::WlPointer,
        _: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn events() -> Vec<&'static str> {
    EVENTS.with_borrow(Clone::clone)
}

#[test]
fn a_lock_follows_its_window_keyboard_focus() {
    let mut session = common::Session::new(setup);
    let game = session.map_toplevel_with_buffer("game", 300, 200);
    session.state.refresh_window_decorations().unwrap();
    let game_window = COMPOSITOR.window.list()[0];
    game_window.focus();
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();

    let window = session.state.space.elements().next().cloned().unwrap();
    let geometry = session.state.space.element_geometry(&window).unwrap();
    let centre = geometry.loc.to_f64() + geometry.size.to_f64().downscale(2.0).to_point();
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute {
                time: 0,
                x: centre.x / 1024.0,
                y: centre.y / 768.0,
            },
        });

    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let pointer = seat.get_pointer(&qh, ());
    let constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 =
        session.bind("zwp_pointer_constraints_v1", 1);
    constraints.lock_pointer(
        &game,
        &pointer,
        None,
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    session.roundtrip();
    assert_eq!(events(), ["locked"]);

    session.map_toplevel_with_buffer("other", 200, 200);
    session.state.refresh_window_decorations().unwrap();
    let other = COMPOSITOR
        .window
        .list()
        .into_iter()
        .find(|window| *window != game_window)
        .unwrap();
    other.focus();
    session.roundtrip();
    assert_eq!(
        events(),
        ["locked", "unlocked"],
        "the lock outlived its window losing the keyboard",
    );

    // Give the keyboard back the way a user does, with a click on the part
    // of the game the other window leaves uncovered.
    let other_geometry = session
        .state
        .space
        .elements()
        .find(|candidate| **candidate != window)
        .and_then(|other| session.state.space.element_geometry(other))
        .unwrap();
    let uncovered = (geometry.loc.x..geometry.loc.x + geometry.size.w)
        .flat_map(|x| (geometry.loc.y..geometry.loc.y + geometry.size.h).map(move |y| (x, y)))
        .find(|&(x, y)| !other_geometry.contains((x, y)))
        .expect("the other window covers the whole game");
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute {
                time: 2,
                x: (f64::from(uncovered.0) + 0.5) / 1024.0,
                y: (f64::from(uncovered.1) + 0.5) / 768.0,
            },
        });
    for (time, pressed) in [(3, true), (4, false)] {
        session
            .state
            .process_input_event(InputEvent::<Mouse>::PointerButton {
                event: Button {
                    time,
                    code: 0x110,
                    pressed,
                },
            });
    }
    session.roundtrip();
    assert_eq!(events(), ["locked", "unlocked", "locked"]);
}

/// Runs `test` on a thread of its own and ends the run when it has not
/// finished within `limit`, so a compositor that hangs fails instead of
/// stalling. The whole process goes: the hung thread keeps what it holds, and
/// the next test to start a compositor would wait on it.
fn within(limit: std::time::Duration, test: fn()) {
    let (done, finished) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        test();
        let _ = done.send(());
    });
    match finished.recv_timeout(limit) {
        Ok(()) => thread.join().unwrap(),
        // The test panicked: report its panic.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().unwrap_err())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // Straight to stderr: the harness holds back `eprintln!` until
            // the test ends, which this one never does.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "the compositor hung for {limit:?}");
            std::process::exit(101);
        }
    }
}

#[test]
fn ending_a_popup_pointer_grab_over_parent_does_not_deadlock() {
    within(
        std::time::Duration::from_secs(30),
        ending_a_popup_pointer_grab_over_parent,
    );
}

fn ending_a_popup_pointer_grab_over_parent() {
    let mut session = common::Session::new(setup);
    let (_surface, parent) = session.map_toplevel_with_xdg_surface("app", 300, 200);
    session.state.refresh_window_decorations().unwrap();
    let app_window = COMPOSITOR.window.list()[0];
    app_window.focus();
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();

    let window = session.state.space.elements().next().cloned().unwrap();
    let geometry = session.state.space.element_geometry(&window).unwrap();
    let centre = geometry.loc.to_f64() + geometry.size.to_f64().downscale(2.0).to_point();
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute {
                time: 0,
                x: centre.x / 1024.0,
                y: centre.y / 768.0,
            },
        });

    let (menu, popup) = session.open_grabbing_window_popup(&parent);
    // PopupKeyboardGrab moves focus to the popup only on the first key event.
    tap_key(&mut session);

    // Client closes its popup while the pointer stays over the parent window.
    // The next pointer motion unsets `PopupPointerGrab` while `PointerHandle`
    // is locked; smithay restores keyboard focus to the parent inside
    // `PopupPointerGrab::unset`, triggering `SeatHandler::focus_changed`.
    popup.destroy();
    menu.destroy();
    session.roundtrip();
    session.state.cleanup_popups_with_debug("test");

    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute {
                time: 1,
                x: (centre.x + 2.0) / 1024.0,
                y: (centre.y + 2.0) / 768.0,
            },
        });
    session.roundtrip();
}

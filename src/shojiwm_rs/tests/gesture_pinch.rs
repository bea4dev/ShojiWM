//! Touchpad pinches reach the client under the pointer, unless the config
//! consumes them or an input grab holds them.

mod common;

use std::cell::RefCell;

use common::mouse::{Absolute, Mouse, PinchBegin, PinchEnd, PinchUpdate};
use shojiwm_rs::{prelude::*, ssd::GestureSwipePhaseSnapshot as Phase};
use smithay::backend::input::InputEvent;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_pointer, wl_seat},
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
};

thread_local! {
    static CLIENT: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) };
    static CONFIG: RefCell<Vec<Phase>> = const { RefCell::new(Vec::new()) };
    static GRAB: RefCell<Option<InputGrab>> = const { RefCell::new(None) };
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Begin(u32),
    Update {
        dx: f64,
        dy: f64,
        scale: f64,
        rotation: f64,
    },
    End {
        cancelled: bool,
    },
}

const UPDATE: Seen = Seen::Update {
    dx: 2.0,
    dy: -3.0,
    scale: 1.5,
    rotation: 5.0,
};

/// What the config does with a pinch depends on its finger count, so that one
/// setup serves every test.
const CONSUME_ON_BEGIN: u32 = 4;
const CONSUME_ON_UPDATE: u32 = 5;
const CONSUME_ON_END: u32 = 6;
const GRAB_ON_UPDATE: u32 = 7;

fn setup() {
    COMPOSITOR.event.on_gesture_pinch(|event| {
        CONFIG.with(|phases| phases.borrow_mut().push(event.phase));
        match (event.fingers, event.phase) {
            (CONSUME_ON_BEGIN, Phase::Begin)
            | (CONSUME_ON_UPDATE, Phase::Update)
            | (CONSUME_ON_END, Phase::End) => event.consume(),
            (GRAB_ON_UPDATE, Phase::Update) => start_grab(),
            _ => {}
        }
    });
}

fn start_grab() {
    let grab = COMPOSITOR.input.grab(InputGrabOptions::new());
    GRAB.with(|slot| *slot.borrow_mut() = Some(grab));
}

/// A window under the pointer whose client listens for pinches.
fn session() -> common::Session {
    let mut session = common::Session::new(setup);
    session.map_toplevel_with_buffer("a", 1024, 768);
    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let pointer = seat.get_pointer(&qh, ());
    let gestures: ZwpPointerGesturesV1 = session.bind("zwp_pointer_gestures_v1", 1);
    gestures.get_pinch_gesture(&pointer, &qh, ());
    session.roundtrip();
    input(
        &mut session,
        InputEvent::PointerMotionAbsolute {
            event: Absolute {
                time: 1,
                x: 0.5,
                y: 0.5,
            },
        },
    );
    let pointer = session.state.seat.get_pointer().unwrap();
    assert!(pointer.current_focus().is_some());
    session
}

fn input(session: &mut common::Session, event: InputEvent<Mouse>) {
    session.state.process_input_event(event);
    session.roundtrip();
}

fn begin(session: &mut common::Session, fingers: u32) {
    let event = PinchBegin { time: 2, fingers };
    input(session, InputEvent::GesturePinchBegin { event });
}

fn update(session: &mut common::Session) {
    let event = PinchUpdate {
        time: 3,
        dx: 2.0,
        dy: -3.0,
        scale: 1.5,
        rotation: 5.0,
    };
    input(session, InputEvent::GesturePinchUpdate { event });
}

fn end(session: &mut common::Session, cancelled: bool) {
    let event = PinchEnd { time: 4, cancelled };
    input(session, InputEvent::GesturePinchEnd { event });
}

/// Begin, two updates and an end; what the client saw of it.
fn pinch(session: &mut common::Session, fingers: u32) -> Vec<Seen> {
    begin(session, fingers);
    update(session);
    update(session);
    end(session, false);
    // The config follows every pinch to its end, consumed or not.
    assert_eq!(
        CONFIG.with(RefCell::take),
        [Phase::Begin, Phase::Update, Phase::Update, Phase::End]
    );
    CLIENT.with(RefCell::take)
}

fn whole_pinch(fingers: u32) -> Vec<Seen> {
    vec![
        Seen::Begin(fingers),
        UPDATE,
        UPDATE,
        Seen::End { cancelled: false },
    ]
}

#[test]
fn a_pinch_reaches_the_client_under_the_pointer() {
    let mut session = session();
    assert_eq!(pinch(&mut session, 2), whole_pinch(2));

    begin(&mut session, 2);
    end(&mut session, true);
    assert_eq!(
        CLIENT.with(RefCell::take),
        [Seen::Begin(2), Seen::End { cancelled: true }]
    );
}

#[test]
fn a_pinch_consumed_on_begin_never_reaches_the_client() {
    let mut session = session();
    assert_eq!(pinch(&mut session, CONSUME_ON_BEGIN), []);
    // The next pinch starts afresh.
    assert_eq!(pinch(&mut session, 2), whole_pinch(2));
}

#[test]
fn a_pinch_consumed_later_is_cancelled_for_the_client() {
    let mut session = session();
    assert_eq!(
        pinch(&mut session, CONSUME_ON_UPDATE),
        [
            Seen::Begin(CONSUME_ON_UPDATE),
            Seen::End { cancelled: true }
        ]
    );
    assert_eq!(
        pinch(&mut session, CONSUME_ON_END),
        [
            Seen::Begin(CONSUME_ON_END),
            UPDATE,
            UPDATE,
            Seen::End { cancelled: true }
        ]
    );
}

#[test]
fn an_input_grab_keeps_pinches_from_the_client() {
    let mut session = session();
    // Started mid-pinch, the grab takes the pointer from the client.
    assert_eq!(
        pinch(&mut session, GRAB_ON_UPDATE),
        [Seen::Begin(GRAB_ON_UPDATE), Seen::End { cancelled: true }]
    );

    // Begun under the grab, a pinch stays away from the client even once the
    // grab is gone.
    begin(&mut session, 2);
    GRAB.with(|slot| slot.borrow_mut().take().unwrap().release());
    session.roundtrip();
    update(&mut session);
    end(&mut session, false);
    assert_eq!(CLIENT.with(RefCell::take), []);
    assert_eq!(CONFIG.with(RefCell::take), []);

    assert_eq!(pinch(&mut session, 2), whole_pinch(2));
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &ZwpPointerGesturePinchV1,
        event: zwp_pointer_gesture_pinch_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_pointer_gesture_pinch_v1::Event;
        let seen = match event {
            Event::Begin { fingers, .. } => Seen::Begin(fingers),
            Event::Update {
                dx,
                dy,
                scale,
                rotation,
                ..
            } => Seen::Update {
                dx,
                dy,
                scale,
                rotation,
            },
            Event::End { cancelled, .. } => Seen::End {
                cancelled: cancelled != 0,
            },
            _ => return,
        };
        CLIENT.with(|events| events.borrow_mut().push(seen));
    }
}

macro_rules! ignore_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for common::Client {
            fn event(_: &mut Self, _: &$proxy, _: <$proxy as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(wl_pointer::WlPointer, ZwpPointerGesturesV1);

//! What a pen's client and the pointer get of a stroke when something comes
//! between: a lock, an input grab, another window, another output.
//!
//! Each test is one property of `specs/quint/tablet_input.qnt`.

mod common;

use std::cell::RefCell;

use common::{
    mouse::{Absolute, Mouse, PinchBegin},
    tablet::{Pen, Tablet, TabletDevice},
};
use shojiwm_rs::prelude::*;
use smithay::{backend::input::InputEvent, output::Output, reexports::wayland_server::Resource};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
    protocol::{wl_pointer, wl_seat, wl_surface},
};
use wayland_protocols::wp::{
    pointer_constraints::zv1::client::{zwp_locked_pointer_v1, zwp_pointer_constraints_v1},
    tablet::zv2::client::{
        zwp_tablet_manager_v2, zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2,
        zwp_tablet_v2,
    },
};

thread_local! {
    static EVENTS: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) };
    static GRABBED_MOTION: RefCell<usize> = const { RefCell::new(0) };
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// The surface's protocol id.
    Enter(u32),
    Leave,
    Motion(f64, f64),
    /// In percent.
    Pressure(u32),
    Tilt(f64),
    Down,
    Up,
}

/// Window `a` covers the left half of TEST-1 and `b` the right half. The
/// second output, 1024x768 at (1024, 0), is empty.
fn setup() {
    COMPOSITOR.output.create(HeadlessOutputOptions {
        width: 1024,
        height: 768,
        ..Default::default()
    });
    COMPOSITOR.window.composition(|window| {
        let app_id = window.app_id();
        ManagedWindow::new()
            .rect(derive(move || {
                let left = app_id.get().as_deref() == Some("a");
                Rect::new(if left { 0.0 } else { 512.0 }, 0.0, 512.0, 768.0)
            }))
            .child(ClientWindow::new())
    });
    // What a test asks of a window is collected on the scheduler's next turn,
    // and a timer keeps it turning.
    set_interval(1.0, || {});
    // The tests start an input grab with a pinch of the touchpad.
    COMPOSITOR.event.on_gesture_pinch(|_| {
        COMPOSITOR
            .input
            .grab(InputGrabOptions::new().on_pointer_motion(|_| {
                GRABBED_MOTION.with_borrow_mut(|motions| *motions += 1);
            }));
    });
}

struct Desk {
    session: common::Session,
    a: wl_surface::WlSurface,
    b: wl_surface::WlSurface,
    /// The pen's last report.
    pen: Pen,
}

impl Desk {
    fn new() -> Self {
        let mut session = common::Session::new(setup);
        let a = session.map_toplevel_with_buffer("a", 512, 768);
        let b = session.map_toplevel_with_buffer("b", 512, 768);
        session.state.refresh_window_decorations().unwrap();
        let qh = session.queue.handle();
        let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
        let tablets: zwp_tablet_manager_v2::ZwpTabletManagerV2 =
            session.bind("zwp_tablet_manager_v2", 1);
        tablets.get_tablet_seat(&seat, &qh, ());
        session
            .state
            .process_input_event(InputEvent::<Tablet>::DeviceAdded {
                device: TabletDevice,
            });
        session.roundtrip();
        let mut desk = Self {
            session,
            a,
            b,
            pen: Pen::default(),
        };
        desk.mouse_to(100.0, 100.0);
        desk
    }

    fn input(&mut self, event: InputEvent<Tablet>) -> Vec<Seen> {
        self.session.state.process_input_event(event);
        self.seen()
    }

    /// What the client got from the pen since the last call.
    fn seen(&mut self) -> Vec<Seen> {
        self.session.roundtrip();
        EVENTS.take()
    }

    /// The next report: the pen at a point of TEST-1's size.
    fn report(&mut self, x: f64, y: f64, pressure: f64, tilt: f64) -> Pen {
        self.pen = Pen {
            time: self.pen.time + 1000,
            x: x / 1024.0,
            y: y / 768.0,
            pressure,
            tilt,
            pressure_changed: pressure != self.pen.pressure,
            tilt_changed: tilt != self.pen.tilt,
            leaving: false,
            touching: false,
        };
        self.pen
    }

    fn pen_in(&mut self, x: f64, y: f64, tilt: f64) -> Vec<Seen> {
        // libinput names every axis when the pen comes into range.
        let event = Pen {
            pressure_changed: true,
            tilt_changed: true,
            ..self.report(x, y, 0.0, tilt)
        };
        self.input(InputEvent::TabletToolProximity { event })
    }

    fn pen_out(&mut self) -> Vec<Seen> {
        let event = Pen {
            leaving: true,
            ..self.report(self.pen.x * 1024.0, self.pen.y * 768.0, 0.0, self.pen.tilt)
        };
        self.input(InputEvent::TabletToolProximity { event })
    }

    fn pen_to(&mut self, x: f64, y: f64) -> Vec<Seen> {
        let event = self.report(x, y, self.pen.pressure, self.pen.tilt);
        self.input(InputEvent::TabletToolAxis { event })
    }

    fn pen_down(&mut self, x: f64, y: f64) -> Vec<Seen> {
        let event = Pen {
            touching: true,
            ..self.report(x, y, 0.5, self.pen.tilt)
        };
        self.input(InputEvent::TabletToolTip { event })
    }

    fn pen_up(&mut self, x: f64, y: f64) -> Vec<Seen> {
        let event = self.report(x, y, 0.0, self.pen.tilt);
        self.input(InputEvent::TabletToolTip { event })
    }

    fn mouse_to(&mut self, x: f64, y: f64) {
        self.session
            .state
            .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
                event: Absolute {
                    time: self.pen.time,
                    x: x / 2048.0,
                    y: y / 768.0,
                },
            });
        self.session.roundtrip();
    }

    fn start_input_grab(&mut self) {
        self.session
            .state
            .process_input_event(InputEvent::<Mouse>::GesturePinchBegin {
                event: PinchBegin {
                    time: self.pen.time,
                    fingers: 2,
                },
            });
        self.session.roundtrip();
        assert!(self.session.state.runtime_input_grab.is_some());
    }

    fn pointer(&self) -> (f64, f64) {
        let pointer = self.session.state.seat.get_pointer().unwrap();
        let location = pointer.current_location();
        (location.x, location.y)
    }

    /// The protocol id of the surface the pointer is on.
    fn pointer_focus(&self) -> Option<u32> {
        let pointer = self.session.state.seat.get_pointer().unwrap();
        pointer.current_focus().map(|focus| focus.id().protocol_id())
    }

    fn unplug_outputs(&mut self) -> Vec<Output> {
        let outputs: Vec<Output> = self.session.state.space.outputs().cloned().collect();
        for output in &outputs {
            self.session.state.space.unmap_output(output);
        }
        outputs
    }

    fn plug_outputs(&mut self, outputs: &[Output]) {
        for (index, output) in outputs.iter().enumerate() {
            let x = 1024 * i32::try_from(index).unwrap();
            self.session.state.space.map_output(output, (x, 0));
        }
    }
}

fn id(surface: &wl_surface::WlSurface) -> u32 {
    surface.id().protocol_id()
}

#[test]
fn a_tip_event_brings_its_position_and_axes() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 10.0);

    let seen = desk.pen_down(120.0, 130.0);
    assert!(seen.contains(&Seen::Motion(120.0, 130.0)), "{seen:?}");
    assert!(seen.contains(&Seen::Pressure(50)), "{seen:?}");
    assert_eq!(seen.last(), Some(&Seen::Down));
    assert_eq!(desk.pointer(), (120.0, 130.0));

    let seen = desk.pen_up(140.0, 150.0);
    assert!(seen.contains(&Seen::Motion(140.0, 150.0)), "{seen:?}");
    assert!(seen.contains(&Seen::Pressure(0)), "{seen:?}");
    assert!(seen.contains(&Seen::Up), "{seen:?}");
}

#[test]
fn a_window_the_pen_comes_to_is_told_every_axis() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 10.0);

    let seen = desk.pen_to(600.0, 100.0);
    let entered = seen
        .iter()
        .position(|event| *event == Seen::Enter(id(&desk.b)))
        .unwrap_or_else(|| panic!("the pen did not come to b: {seen:?}"));
    assert!(seen[entered..].contains(&Seen::Tilt(10.0)), "{seen:?}");
    assert!(seen[entered..].contains(&Seen::Pressure(0)), "{seen:?}");
}

#[test]
fn a_stroke_keeps_the_pointer_on_its_window() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 0.0);
    desk.pen_down(100.0, 100.0);

    // The pointer follows the pen, but b does not get it.
    let seen = desk.pen_to(600.0, 100.0);
    assert!(seen.contains(&Seen::Motion(600.0, 100.0)), "{seen:?}");
    assert_eq!(desk.pointer(), (600.0, 100.0));
    assert_eq!(desk.pointer_focus(), Some(id(&desk.a)));
    // Nor when the windows are looked at again, as every frame does.
    desk.session.state.refresh_window_decorations().unwrap();
    assert_eq!(desk.pointer_focus(), Some(id(&desk.a)));

    let seen = desk.pen_up(600.0, 100.0);
    assert!(seen.contains(&Seen::Enter(id(&desk.b))), "{seen:?}");
    assert_eq!(desk.pointer_focus(), Some(id(&desk.b)));
}

#[test]
fn a_stroke_stays_on_its_output_when_the_mouse_moves_away() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 0.0);
    desk.pen_down(100.0, 100.0);
    desk.mouse_to(1500.0, 100.0);

    let seen = desk.pen_to(110.0, 100.0);
    assert!(seen.contains(&Seen::Motion(110.0, 100.0)), "{seen:?}");
    assert_eq!(desk.pointer(), (110.0, 100.0));
}

#[test]
fn a_window_that_closes_does_not_hand_its_stroke_on() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 0.0);
    desk.pen_down(100.0, 100.0);
    desk.a.destroy();
    desk.seen();

    assert_eq!(desk.pen_to(600.0, 100.0), []);
    let seen = desk.pen_up(600.0, 100.0);
    assert!(!seen.contains(&Seen::Down), "{seen:?}");
    let seen = [seen, desk.pen_to(610.0, 100.0)].concat();
    assert!(seen.contains(&Seen::Enter(id(&desk.b))), "{seen:?}");
}

#[test]
fn a_lock_ends_the_stroke_and_hides_the_windows() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 0.0);
    desk.pen_down(100.0, 100.0);

    // The locker shows no surface, as one that has just started or died.
    let _lock = desk.session.lock_session();
    let seen = desk.seen();
    assert!(seen.ends_with(&[Seen::Up, Seen::Leave]), "{seen:?}");

    assert_eq!(desk.pen_to(110.0, 100.0), []);
    assert_eq!(desk.pointer_focus(), None);
    assert_eq!(desk.pen_up(110.0, 100.0), []);
    assert_eq!(desk.pen_down(110.0, 100.0), []);
    assert_eq!(desk.pen_up(110.0, 100.0), []);
    assert_eq!(desk.pen_out(), []);
    assert_eq!(desk.pen_in(110.0, 100.0, 0.0), []);
    desk.mouse_to(120.0, 100.0);
    assert_eq!(desk.pointer_focus(), None);
}

#[test]
fn an_input_grab_takes_the_pen_from_the_windows() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 0.0);
    desk.pen_down(100.0, 100.0);

    desk.start_input_grab();
    let seen = desk.seen();
    assert!(seen.ends_with(&[Seen::Up, Seen::Leave]), "{seen:?}");

    let motions = GRABBED_MOTION.take();
    assert_eq!(desk.pen_to(600.0, 100.0), []);
    assert_eq!(desk.pointer(), (600.0, 100.0));
    assert_eq!(desk.pointer_focus(), None);
    assert!(GRABBED_MOTION.take() > motions, "the config missed the pen");
    assert_eq!(desk.pen_up(600.0, 100.0), []);
    assert_eq!(desk.pen_down(600.0, 100.0), []);
}

#[test]
fn a_pen_leaves_and_comes_without_an_output() {
    let mut desk = Desk::new();
    desk.pen_in(100.0, 100.0, 0.0);

    let outputs = desk.unplug_outputs();
    assert_eq!(desk.pen_out(), [Seen::Leave]);
    assert_eq!(desk.pen_in(100.0, 100.0, 10.0), []);

    desk.plug_outputs(&outputs);
    let seen = desk.pen_to(110.0, 100.0);
    assert_eq!(seen.first(), Some(&Seen::Enter(id(&desk.a))), "{seen:?}");
    assert!(seen.contains(&Seen::Tilt(10.0)), "{seen:?}");
}

#[test]
fn the_pen_leaves_a_locked_pointer_where_it_is() {
    let mut desk = Desk::new();
    COMPOSITOR
        .window
        .list()
        .into_iter()
        .find(|window| window.app_id().get().as_deref() == Some("a"))
        .unwrap()
        .focus();
    desk.session.roundtrip();
    desk.session.state.refresh_window_decorations().unwrap();
    let qh = desk.session.queue.handle();
    let seat: wl_seat::WlSeat = desk.session.bind("wl_seat", 1);
    let pointer = seat.get_pointer(&qh, ());
    let constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 =
        desk.session.bind("zwp_pointer_constraints_v1", 1);
    constraints.lock_pointer(
        &desk.a,
        &pointer,
        None,
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    desk.session.roundtrip();
    // The lock holds: the mouse cannot move the pointer.
    desk.mouse_to(300.0, 300.0);
    assert_eq!(desk.pointer(), (100.0, 100.0));

    desk.pen_in(200.0, 200.0, 0.0);
    let seen = desk.pen_to(210.0, 200.0);
    assert!(seen.contains(&Seen::Motion(210.0, 200.0)), "{seen:?}");
    assert_eq!(desk.pointer(), (100.0, 100.0));
}

impl Dispatch<zwp_tablet_tool_v2::ZwpTabletToolV2, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &zwp_tablet_tool_v2::ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::Event;
        let seen = match event {
            Event::ProximityIn { surface, .. } => Seen::Enter(id(&surface)),
            Event::ProximityOut => Seen::Leave,
            Event::Motion { x, y } => Seen::Motion(x, y),
            Event::Pressure { pressure } => Seen::Pressure((pressure * 100).div_ceil(65535)),
            Event::Tilt { tilt_x, .. } => Seen::Tilt(tilt_x),
            Event::Down { .. } => Seen::Down,
            Event::Up => Seen::Up,
            _ => return,
        };
        EVENTS.with_borrow_mut(|events| events.push(seen));
    }
}

impl Dispatch<zwp_tablet_seat_v2::ZwpTabletSeatV2, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &zwp_tablet_seat_v2::ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(common::Client, zwp_tablet_seat_v2::ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (zwp_tablet_v2::ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (zwp_tablet_tool_v2::ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (zwp_tablet_pad_v2::ZwpTabletPadV2, ()),
    ]);
}

macro_rules! ignore_events {
    ($($proxy:ty),*) => {$(
        impl Dispatch<$proxy, ()> for common::Client {
            fn event(_: &mut Self, _: &$proxy, _: <$proxy as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(
    wl_pointer::WlPointer,
    zwp_locked_pointer_v1::ZwpLockedPointerV1,
    zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_v2::ZwpTabletPadV2,
    zwp_tablet_v2::ZwpTabletV2
);

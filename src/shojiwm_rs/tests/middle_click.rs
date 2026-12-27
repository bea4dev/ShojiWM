//! `on_middle_click` on decoration nodes: it takes the press for itself, finds
//! its node whatever other handlers are around, and leaves the client alone.

mod common;

use std::cell::RefCell;

use common::mouse::{Absolute, Button as Press, Mouse};
use shojiwm_rs::prelude::*;
use smithay::backend::input::InputEvent;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    protocol::{wl_pointer, wl_seat},
};

const LEFT: u32 = 0x110;
const MIDDLE: u32 = 0x112;
const BAR: f64 = 40.0;

thread_local! {
    static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn log(entry: impl Into<String>) {
    LOG.with(|log| log.borrow_mut().push(entry.into()));
}

fn take() -> Vec<String> {
    LOG.with(RefCell::take)
}

/// A cell of the title bar.
fn cell() -> Element {
    Flex::row().style(Style::new().width(100.0).height(BAR))
}

/// A child covering the left half of its cell.
fn half() -> Element {
    Flex::row().style(Style::new().width(50.0).height(BAR))
}

/// Title bar cells of 100 px each, above the client, in a node that has a
/// middle click handler of its own.
fn setup() {
    COMPOSITOR.window.composition(|_| {
        let bar = Flex::row()
            .style(Style::new().height(BAR))
            // 0: a tab
            .child(cell().on_middle_click(|| log("tab")))
            // 100: a tab that is a button
            .child(
                Button::new()
                    .style(Style::new().width(100.0).height(BAR))
                    .on_click(|| log("button click"))
                    .on_middle_click(|| log("button middle")),
            )
            // 200: a tab with something in it that follows hover and presses
            .child(
                cell().on_middle_click(|| log("outer middle")).child(
                    half()
                        .on_hover_change(|on| log(format!("inner hover {on}")))
                        .on_active_change(|on| log(format!("inner active {on}"))),
                ),
            )
            // 300: the other way round
            .child(
                cell()
                    .on_hover_change(|on| log(format!("outer hover {on}")))
                    .on_active_change(|on| log(format!("outer active {on}")))
                    .child(half().on_middle_click(|| log("inner middle"))),
            )
            // 400: a tab with an open menu below it
            .child(
                cell().on_middle_click(|| log("anchor middle")).child(
                    Popup::new()
                        .open(true)
                        .mode(PopupMode::Manual)
                        .placement(PopupPlacement::Bottom)
                        .child(Flex::row().style(Style::new().width(80.0).height(60.0)))
                        .child(
                            Flex::row()
                                .style(Style::new().width(80.0).height(60.0))
                                .on_middle_click(|| log("item middle")),
                        ),
                ),
            );
        ManagedWindow::new()
            .rect(Rect::new(0.0, 0.0, 600.0, 400.0 + BAR))
            .child(
                Flex::column()
                    .on_middle_click(|| log("frame middle"))
                    .child(bar)
                    .child(ClientWindow::new()),
            )
    });
    COMPOSITOR
        .event
        .on_window_move(|_, event| log(format!("move {:?}", event.phase)));
}

/// Two windows at the same place; only the lower one's title bar has handlers.
fn setup_stacked() {
    COMPOSITOR.window.composition(|window| {
        let lower = window.app_id().get().as_deref() == Some("lower");
        let bar = if lower {
            cell()
                .on_middle_click(|| log("covered middle"))
                .on_hover_change(|on| log(format!("covered hover {on}")))
        } else {
            cell()
        };
        ManagedWindow::new()
            .rect(Rect::new(0.0, 0.0, 600.0, 400.0 + BAR))
            .z_index(if lower { 1 } else { 2 })
            .child(Flex::column().child(bar).child(ClientWindow::new()))
    });
}

fn session(setup: fn(), app_ids: &[&str]) -> common::Session {
    let mut session = common::Session::new(setup);
    for app_id in app_ids {
        session.map_toplevel_with_buffer(app_id, 600, 400);
    }
    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    seat.get_pointer(&qh, ());
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();
    session
}

fn input(session: &mut common::Session, event: InputEvent<Mouse>) {
    session.state.process_input_event(event);
    session.roundtrip();
}

fn move_to(session: &mut common::Session, x: f64, y: f64) -> Vec<String> {
    let event = Absolute {
        time: 1,
        x: x / 1024.0,
        y: y / 768.0,
    };
    input(session, InputEvent::PointerMotionAbsolute { event });
    take()
}

/// Presses and releases `code` at a point; what that did, the way there aside.
fn click(session: &mut common::Session, code: u32, x: f64, y: f64) -> Vec<String> {
    move_to(session, x, y);
    for pressed in [true, false] {
        let event = Press {
            time: 2,
            code,
            pressed,
        };
        input(session, InputEvent::PointerButton { event });
    }
    take()
}

#[test]
fn a_middle_click_takes_the_press() {
    let mut session = session(setup, &["a"]);
    // The window does not start to move, and the button is not clicked.
    assert_eq!(click(&mut session, MIDDLE, 50.0, 20.0), ["tab"]);
    assert_eq!(click(&mut session, MIDDLE, 150.0, 20.0), ["button middle"]);
    // The other buttons are as before.
    assert_eq!(
        click(&mut session, LEFT, 50.0, 20.0),
        ["move Start", "move End"]
    );
    assert_eq!(click(&mut session, LEFT, 150.0, 20.0), ["button click"]);
}

#[test]
fn a_middle_click_focuses_the_window() {
    let mut session = session(setup, &["a"]);
    let keyboard = session.state.seat.get_keyboard().unwrap();
    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
    keyboard.set_focus(&mut session.state, None, serial);
    click(&mut session, MIDDLE, 50.0, 20.0);
    assert!(keyboard.current_focus().is_some());
}

#[test]
fn other_handlers_do_not_hide_a_middle_click() {
    let mut session = session(setup, &["a"]);
    assert_eq!(click(&mut session, MIDDLE, 225.0, 20.0), ["outer middle"]);
}

#[test]
fn a_middle_click_handler_does_not_hide_others() {
    let mut session = session(setup, &["a"]);
    assert_eq!(move_to(&mut session, 375.0, 20.0), ["outer hover true"]);
    // Onto the inner node: still inside the outer one.
    assert_eq!(move_to(&mut session, 325.0, 20.0), [""; 0]);
    assert_eq!(click(&mut session, MIDDLE, 325.0, 20.0), ["inner middle"]);
    let left = click(&mut session, LEFT, 325.0, 20.0);
    assert!(left.contains(&"outer active true".into()), "{left:?}");
    assert!(left.contains(&"outer active false".into()), "{left:?}");
}

#[test]
fn a_middle_click_in_a_popup_is_not_one_on_its_anchor() {
    let mut session = session(setup, &["a"]);
    assert_eq!(click(&mut session, MIDDLE, 450.0, 20.0), ["anchor middle"]);
    assert_eq!(click(&mut session, MIDDLE, 450.0, 70.0), [""; 0]);
    assert_eq!(click(&mut session, MIDDLE, 450.0, 130.0), ["item middle"]);
}

#[test]
fn a_middle_click_on_the_client_is_the_clients() {
    let mut session = session(setup, &["a"]);
    // Beside the cells the frame is hit; on the client, only the client.
    assert_eq!(click(&mut session, MIDDLE, 550.0, 20.0), ["frame middle"]);
    assert_eq!(
        click(&mut session, MIDDLE, 200.0, 300.0),
        ["client Pressed", "client Released"]
    );
}

#[test]
fn a_covered_window_gets_neither_hover_nor_middle_clicks() {
    let mut session = session(setup_stacked, &["lower", "upper"]);
    assert_eq!(move_to(&mut session, 50.0, 20.0), [""; 0]);
    assert_eq!(click(&mut session, MIDDLE, 50.0, 20.0), [""; 0]);
}

impl Dispatch<wl_pointer::WlPointer, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            state: WEnum::Value(state),
            ..
        } = event
        {
            log(format!("client {state:?}"));
        }
    }
}

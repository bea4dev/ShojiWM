//! A client holding a `zwp_keyboard_shortcuts_inhibitor_v1` gets the keys of
//! the compositor's bindings while it has keyboard focus, except the bindings
//! marked `inhibited`. A client's fullscreen request is configured before its
//! next `wl_display.sync` is answered, the point where SDL3 (Moonlight) checks
//! that the window is fullscreen before it asks for the inhibitor.

mod common;

use std::{cell::RefCell, rc::Rc, time::Duration};

use common::keyboard::{Key, Keyboard};
use shojiwm_rs::prelude::*;
use smithay::{
    backend::input::{InputEvent, KeyState},
    reexports::{wayland_protocols::xdg::shell::server::xdg_toplevel::State, wayland_server},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{wl_keyboard, wl_seat},
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::{self, ZwpKeyboardShortcutsInhibitManagerV1},
    zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
};

/// evdev codes.
const ESCAPE: u32 = 1;
const TAB: u32 = 15;
const LEFTMETA: u32 = 125;

thread_local! {
    static FIRED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static KEYS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static FULLSCREEN: Signal<bool> = signal(false);
}

fn fired(name: &'static str) -> impl Fn() + 'static {
    move || FIRED.with(|fired| fired.borrow_mut().push(name))
}

fn take<T>(seen: &'static std::thread::LocalKey<RefCell<Vec<T>>>) -> Vec<T> {
    seen.with(|seen| std::mem::take(&mut *seen.borrow_mut()))
}

fn setup() {
    COMPOSITOR.window.composition(|_| {
        ManagedWindow::new()
            .rect(Rect::new(0.0, 0.0, 300.0, 300.0))
            .child(ClientWindow::new())
    });
    COMPOSITOR.key.bind("tab", "Tab", fired("tab"));
    COMPOSITOR.key.bind_release("tap", "Super", fired("tap"));
    COMPOSITOR.key.bind_with(
        "escape",
        "Super+Escape",
        KeyBindOptions::new().inhibited(),
        fired("escape"),
    );
    // What the test asks of a window from outside a callback is collected
    // on the scheduler's next turn, and a timer keeps it turning.
    set_interval(1.0, || {});
}

/// The config grows the window to the output when it goes fullscreen, as
/// configs do, so the configure waits for the refresh that applies the rect.
fn fullscreen_setup() {
    let fullscreen = FULLSCREEN.with(|signal| *signal);
    COMPOSITOR
        .event
        .on_window_fullscreen_request(move |_, event| fullscreen.set(event.fullscreen));
    COMPOSITOR.window.composition(move |_| {
        ManagedWindow::new()
            .rect(Prop::Derived(Rc::new(move || {
                if fullscreen.get() {
                    Rect::new(0.0, 0.0, 1024.0, 768.0)
                } else {
                    Rect::new(0.0, 0.0, 300.0, 300.0)
                }
            })))
            .child(ClientWindow::new())
    });
}

fn send(session: &mut common::Session, key: u32, state: KeyState) {
    let event = Key {
        time: 0,
        keycode: key + 8,
        state,
    };
    session
        .state
        .process_input_event(InputEvent::<Keyboard>::Keyboard { event });
    session.roundtrip();
}

fn key(session: &mut common::Session, key: u32) {
    send(session, key, KeyState::Pressed);
    send(session, key, KeyState::Released);
}

/// Super+Escape, then a bare tap of Super.
fn chord_and_tap(session: &mut common::Session) {
    send(session, LEFTMETA, KeyState::Pressed);
    key(session, ESCAPE);
    send(session, LEFTMETA, KeyState::Released);
    key(session, LEFTMETA);
}

fn focus(session: &mut common::Session, index: usize) {
    COMPOSITOR.window.list()[index].focus();
    session.roundtrip();
}

#[test]
fn an_inhibiting_client_gets_the_keys_of_bindings_while_it_is_focused() {
    let mut session = common::Session::new(setup);
    let surface = session.map_toplevel_with_buffer("inhibiting", 300, 300);
    session.map_toplevel_with_buffer("other", 300, 300);
    session.state.refresh_window_decorations().unwrap();
    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    seat.get_keyboard(&qh, ());
    let inhibiting = COMPOSITOR
        .window
        .list()
        .iter()
        .position(|window| window.app_id().get().as_deref() == Some("inhibiting"))
        .unwrap();
    focus(&mut session, inhibiting);

    key(&mut session, TAB);
    chord_and_tap(&mut session);
    assert_eq!(
        (take(&FIRED), take(&KEYS)),
        (vec!["tab", "escape", "tap"], vec![LEFTMETA, LEFTMETA])
    );

    let manager: ZwpKeyboardShortcutsInhibitManagerV1 =
        session.bind("zwp_keyboard_shortcuts_inhibit_manager_v1", 1);
    let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &qh, ());
    session.roundtrip();

    // Only the `inhibited` binding still fires; every other key, the Super
    // taps included, is the client's.
    key(&mut session, TAB);
    chord_and_tap(&mut session);
    assert_eq!(
        (take(&FIRED), take(&KEYS)),
        (vec!["escape"], vec![TAB, LEFTMETA, LEFTMETA])
    );

    // The inhibitor only counts while its surface has keyboard focus.
    focus(&mut session, 1 - inhibiting);
    key(&mut session, TAB);
    assert_eq!(take(&FIRED), ["tab"]);
    focus(&mut session, inhibiting);
    key(&mut session, TAB);
    assert_eq!(take(&FIRED), Vec::<&str>::new());

    inhibitor.destroy();
    session.roundtrip();
    take(&KEYS);
    key(&mut session, TAB);
    assert_eq!((take(&FIRED), take(&KEYS)), (vec!["tab"], vec![]));
}

#[test]
fn a_fullscreen_request_is_configured_before_the_clients_next_sync() {
    let mut session = common::Session::new(fullscreen_setup);
    let (surface, toplevel) = session.map_toplevel_with_toplevel("game", 300, 300);
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();

    toplevel.set_fullscreen(None);
    // A single dispatch and no refresh: the requests read up to a
    // `wl_display.sync` sent right after, which is answered in this pass.
    session.connection.flush().unwrap();
    session
        .event_loop
        .dispatch(Some(Duration::from_millis(5)), &mut session.state)
        .unwrap();

    let id = Proxy::id(&surface).protocol_id();
    let window = session
        .state
        .space
        .elements()
        .find(|window| {
            window.toplevel().is_some_and(|toplevel| {
                wayland_server::Resource::id(toplevel.wl_surface()).protocol_id() == id
            })
        })
        .unwrap()
        .clone();
    let toplevel = window.toplevel().unwrap();
    let (fullscreen, size) =
        toplevel.with_pending_state(|state| (state.states.contains(State::Fullscreen), state.size));
    assert!(fullscreen);
    assert_eq!(size, Some((1024, 768).into()));
    assert!(
        !toplevel.has_pending_changes(),
        "the configure is sent, not left for the next frame"
    );
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
        {
            KEYS.with(|keys| keys.borrow_mut().push(key));
        }
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitManagerV1,
        _: zwp_keyboard_shortcuts_inhibit_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitorV1,
        _: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

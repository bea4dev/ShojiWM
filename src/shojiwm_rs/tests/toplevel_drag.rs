//! xdg-toplevel-drag-v1: a window attached to a data drag follows the
//! pointer with the client's offset, stays where the drop leaves it, and is
//! never the drop target itself.

mod common;

use std::cell::{Cell, RefCell};

use common::mouse::{Absolute, Button, Motion, Mouse};
use smithay::{
    backend::input::{ButtonState, InputEvent},
    input::pointer::{ButtonEvent, MotionEvent},
    reexports::wayland_server::Resource,
    utils::{Logical, Point, SERIAL_COUNTER},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
    protocol::{
        wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source,
        wl_pointer, wl_seat, wl_surface,
    },
};
use wayland_protocols::xdg::{
    shell::client::{xdg_toplevel, xdg_wm_base},
    toplevel_drag::v1::client::{xdg_toplevel_drag_manager_v1, xdg_toplevel_drag_v1},
};

const BTN_LEFT: u32 = 0x110;

thread_local! {
    static EVENTS: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) };
    /// When set, the client answers each enter as a drop target: the
    /// surface with this id takes the drop, every other refuses it.
    static TAKER: Cell<Option<u32>> = const { Cell::new(None) };
    static OFFER: RefCell<Option<wl_data_offer::WlDataOffer>> = const { RefCell::new(None) };
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Button(u32),
    DragEnter(u32),
    Drop,
}

fn seen() -> Vec<Seen> {
    EVENTS.with(|events| events.borrow().clone())
}

thread_local! {
    /// The config wraps each window in a managed window with decorations,
    /// as a desktop config does.
    static COMPOSED: Cell<bool> = const { Cell::new(false) };
    /// What the source of the drag is told: `dnd_drop_performed` and
    /// `cancelled`.
    static SOURCE_EVENTS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

fn source_events() -> Vec<&'static str> {
    SOURCE_EVENTS.with(|events| events.borrow().clone())
}

fn setup() {
    if COMPOSED.with(Cell::get) {
        use shojiwm_rs::prelude::*;
        COMPOSITOR
            .window
            .composition(|_| ManagedWindow::new().child(ClientWindow::new()));
    }
}

const FRAME: i32 = 10;

/// A config that places windows itself: each opens at (300, 300) in a frame
/// around its 100x100 client, and follows its moves.
fn setup_framed() {
    use shojiwm_rs::prelude::*;
    let size = f64::from(100 + 2 * FRAME);
    let rect = signal(Rect::new(300.0, 300.0, size, size));
    COMPOSITOR.window.composition(move |_| {
        ManagedWindow::new().rect(derive(move || rect.get())).child(
            WindowBorder::new()
                .style(Style::new().border(f64::from(FRAME), hex("#ffffff")))
                .child(ClientWindow::new()),
        )
    });
    COMPOSITOR.event.on_window_move(move |_, event| {
        let to = &event.current_rect;
        rect.set(Rect::new(to.x, to.y, to.width, to.height));
    });
}

/// The client's side of a drag: the seat's pointer and data device.
struct Drag {
    devices: wl_data_device_manager::WlDataDeviceManager,
    device: wl_data_device::WlDataDevice,
    manager: xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1,
}

impl Drag {
    fn new(session: &mut common::Session) -> Self {
        Self::with_version(session, 1)
    }

    /// With `version` of the data device: `dnd_drop_performed` came with 3.
    fn with_version(session: &mut common::Session, version: u32) -> Self {
        let qh = session.queue.handle();
        let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
        seat.get_pointer(&qh, ());
        let devices: wl_data_device_manager::WlDataDeviceManager =
            session.bind("wl_data_device_manager", version);
        let device = devices.get_data_device(&seat, &qh, ());
        let manager = session.bind("xdg_toplevel_drag_manager_v1", 1);
        Self {
            devices,
            device,
            manager,
        }
    }

    /// Press on `origin` and start a drag of a new source; returns the
    /// source's toplevel drag object.
    fn start(
        &self,
        session: &mut common::Session,
        origin: &wl_surface::WlSurface,
        attach_first: Option<(&xdg_toplevel::XdgToplevel, i32, i32)>,
    ) -> xdg_toplevel_drag_v1::XdgToplevelDragV1 {
        self.start_with_source(session, origin, attach_first).1
    }

    fn start_with_source(
        &self,
        session: &mut common::Session,
        origin: &wl_surface::WlSurface,
        attach_first: Option<(&xdg_toplevel::XdgToplevel, i32, i32)>,
    ) -> (
        wl_data_source::WlDataSource,
        xdg_toplevel_drag_v1::XdgToplevelDragV1,
    ) {
        button(session, ButtonState::Pressed);
        let Some(Seen::Button(serial)) = seen().last().cloned() else {
            panic!("no button press reached the client: {:?}", seen());
        };
        let qh = session.queue.handle();
        let source = self.devices.create_data_source(&qh, ());
        source.offer("text/plain".into());
        let drag = self.manager.get_xdg_toplevel_drag(&source, &qh, ());
        if let Some((toplevel, x, y)) = attach_first {
            drag.attach(toplevel, x, y);
        }
        self.device.start_drag(Some(&source), origin, None, serial);
        session.roundtrip();
        (source, drag)
    }
}

/// A toplevel with `app_id`; with a `width`x`height` buffer, or none yet.
fn toplevel(
    session: &mut common::Session,
    app_id: &str,
    buffer: Option<(i32, i32)>,
) -> (wl_surface::WlSurface, xdg_toplevel::XdgToplevel) {
    toplevel_with_shadow(session, app_id, buffer, 0)
}

/// A toplevel whose client draws a `shadow` wide shadow around the window
/// geometry, inside its buffer.
fn toplevel_with_shadow(
    session: &mut common::Session,
    app_id: &str,
    buffer: Option<(i32, i32)>,
    shadow: i32,
) -> (wl_surface::WlSurface, xdg_toplevel::XdgToplevel) {
    let qh = session.queue.handle();
    let compositor: wl_compositor::WlCompositor = session.bind("wl_compositor", 1);
    let shell: xdg_wm_base::XdgWmBase = session.bind("xdg_wm_base", 1);
    let surface = compositor.create_surface(&qh, ());
    let xdg = shell.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.into());
    surface.commit();
    session.roundtrip();
    if shadow > 0 {
        // Takes effect with the first buffer.
        xdg.set_window_geometry(shadow, shadow, 100, 100);
    }
    if let Some((width, height)) = buffer {
        session.attach_buffer(&surface, width, height);
    }
    (surface, toplevel)
}

fn window_of(
    session: &common::Session,
    surface: &wl_surface::WlSurface,
) -> smithay::desktop::Window {
    let id = Proxy::id(surface).protocol_id();
    session
        .state
        .space
        .elements()
        .find(|window| {
            window
                .toplevel()
                .is_some_and(|toplevel| toplevel.wl_surface().id().protocol_id() == id)
        })
        .cloned()
        .expect("the toplevel is in the space")
}

fn location(session: &common::Session, surface: &wl_surface::WlSurface) -> Point<i32, Logical> {
    let window = window_of(session, surface);
    session.state.space.element_location(&window).unwrap()
}

fn place(session: &mut common::Session, surface: &wl_surface::WlSurface, x: i32, y: i32) {
    let window = window_of(session, surface);
    session.state.space.map_element(window, (x, y), false);
}

fn move_pointer(session: &mut common::Session, x: f64, y: f64) {
    let state = &mut session.state;
    let pointer = state.seat.get_pointer().unwrap();
    let location = (x, y).into();
    state.pointer_contents = state.pointer_contents_at(location);
    let under = state.pointer_contents.surface.clone();
    pointer.motion(
        state,
        under,
        &MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: 0,
        },
    );
    pointer.frame(state);
    session.roundtrip();
}

fn button(session: &mut common::Session, state: ButtonState) {
    let pointer = session.state.seat.get_pointer().unwrap();
    pointer.button(
        &mut session.state,
        &ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: 0,
            button: BTN_LEFT,
            state,
        },
    );
    pointer.frame(&mut session.state);
    session.roundtrip();
}

#[test]
fn an_attached_window_follows_the_pointer_and_is_not_the_drop_target() {
    let mut session = common::Session::new(setup);
    let (below, _) = toplevel(&mut session, "below", Some((300, 300)));
    let (dragged, dragged_toplevel) = toplevel(&mut session, "dragged", Some((200, 150)));
    place(&mut session, &below, 500, 300);
    place(&mut session, &dragged, 50, 50);
    let drag = Drag::new(&mut session);

    move_pointer(&mut session, 100.0, 100.0);
    let object = drag.start(&mut session, &dragged, Some((&dragged_toplevel, 30, 20)));
    assert_eq!(
        location(&session, &dragged),
        Point::from((70, 80)),
        "the window jumps to keep the offset under the pointer"
    );

    move_pointer(&mut session, 600.0, 400.0);
    assert_eq!(location(&session, &dragged), Point::from((570, 380)));
    // The dragged window covers the pointer, yet the window below is the
    // target.
    let below_id = Proxy::id(&below).protocol_id();
    assert_eq!(seen().last(), Some(&Seen::DragEnter(below_id)));

    button(&mut session, ButtonState::Released);
    assert_eq!(seen().last(), Some(&Seen::Drop));
    move_pointer(&mut session, 10.0, 10.0);
    assert_eq!(
        location(&session, &dragged),
        Point::from((570, 380)),
        "the window stays where the drop left it"
    );
    // Destroying the object after the drop is allowed: no protocol error
    // (a roundtrip would fail on one).
    object.destroy();
    session.roundtrip();
}

fn mouse_to(session: &mut common::Session, x: f64, y: f64) {
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotionAbsolute {
            event: Absolute {
                time: 0,
                x: x / 1024.0,
                y: y / 768.0,
            },
        });
    session.roundtrip();
}

fn mouse_by(session: &mut common::Session, dx: f64, dy: f64) {
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerMotion {
            event: Motion { time: 1, dx, dy },
        });
    session.roundtrip();
}

fn mouse_button(session: &mut common::Session, pressed: bool) {
    session
        .state
        .process_input_event(InputEvent::<Mouse>::PointerButton {
            event: Button {
                time: 2,
                code: BTN_LEFT,
                pressed,
            },
        });
    session.roundtrip();
}

/// A client drags its only tab: the window that carries it is the window
/// the drag starts from. Through the input path, as a mouse moves it, that
/// window must get no enter and no drop, even while it is the only window
/// under the pointer; the client's other window gets the drop. The client
/// answers as a toolkit does: it refuses a drop on the window it carries,
/// and finishes every drop it gets.
#[test]
fn a_window_carried_by_its_own_drag_gets_no_enter_nor_drop() {
    carry_own_window(false);
}

#[test]
fn a_decorated_window_carried_by_its_own_drag_gets_no_enter_nor_drop() {
    carry_own_window(true);
}

fn carry_own_window(composed: bool) {
    COMPOSED.with(|flag| flag.set(composed));
    let mut session = common::Session::new(setup);
    let (original, _) = toplevel(&mut session, "original", Some((300, 300)));
    let (carried, carried_toplevel) = toplevel(&mut session, "carried", Some((200, 150)));
    place(&mut session, &original, 500, 300);
    place(&mut session, &carried, 50, 50);
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();
    let original_id = Proxy::id(&original).protocol_id();
    let carried_id = Proxy::id(&carried).protocol_id();
    TAKER.with(|taker| taker.set(Some(original_id)));
    let qh = session.queue.handle();
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    seat.get_pointer(&qh, ());
    let devices: wl_data_device_manager::WlDataDeviceManager =
        session.bind("wl_data_device_manager", 3);
    let device = devices.get_data_device(&seat, &qh, ());
    let manager: xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1 =
        session.bind("xdg_toplevel_drag_manager_v1", 1);

    mouse_to(&mut session, 100.0, 100.0);
    mouse_button(&mut session, true);
    let Some(Seen::Button(serial)) = seen().last().cloned() else {
        panic!("no button press reached the client: {:?}", seen());
    };
    let source = devices.create_data_source(&qh, ());
    source.offer("text/plain".into());
    source.set_actions(wl_data_device_manager::DndAction::Move);
    let drag = manager.get_xdg_toplevel_drag(&source, &qh, ());
    drag.attach(&carried_toplevel, 50, 50);
    device.start_drag(Some(&source), &carried, None, serial);
    session.roundtrip();

    // The carried window stays under the pointer as it moves.
    mouse_by(&mut session, 5.0, 5.0);
    mouse_by(&mut session, 5.0, 5.0);
    assert_eq!(location(&session, &carried), Point::from((60, 60)));
    // Then over the other window, still covered by the carried one.
    mouse_by(&mut session, 500.0, 300.0);
    assert_eq!(location(&session, &carried), Point::from((560, 360)));
    mouse_button(&mut session, false);

    let events = seen();
    assert!(
        !events.contains(&Seen::DragEnter(carried_id)),
        "the carried window got an enter: {events:?}"
    );
    assert!(
        events.ends_with(&[Seen::DragEnter(original_id), Seen::Drop]),
        "the other window gets the drop: {events:?}"
    );
    drag.destroy();
    session.roundtrip();
    if let Some(error) = session.connection.protocol_error() {
        panic!("the client was disconnected: {error:?}");
    }
    TAKER.with(|taker| taker.set(None));
}

#[test]
fn a_torn_off_window_is_placed_before_its_first_buffer() {
    let mut session = common::Session::new(setup);
    let (below, _) = toplevel(&mut session, "below", Some((300, 300)));
    place(&mut session, &below, 500, 300);
    let drag = Drag::new(&mut session);

    move_pointer(&mut session, 600.0, 400.0);
    let object = drag.start(&mut session, &below, None);

    // The tab leaves the window: a new toplevel, attached before it maps.
    let (torn, torn_toplevel) = toplevel(&mut session, "torn", None);
    object.attach(&torn_toplevel, 10, 10);
    session.roundtrip();
    assert_eq!(location(&session, &torn), Point::from((590, 390)));

    move_pointer(&mut session, 200.0, 200.0);
    assert_eq!(location(&session, &torn), Point::from((190, 190)));
    session.attach_buffer(&torn, 100, 100);
    assert_eq!(location(&session, &torn), Point::from((190, 190)));

    move_pointer(&mut session, 550.0, 350.0);
    assert_eq!(location(&session, &torn), Point::from((540, 340)));
    let below_id = Proxy::id(&below).protocol_id();
    assert_eq!(seen().last(), Some(&Seen::DragEnter(below_id)));

    button(&mut session, ButtonState::Released);
    assert_eq!(seen().last(), Some(&Seen::Drop));
    object.destroy();
    session.roundtrip();
}

/// Drops a carried window where nothing takes it. The client must hear of the
/// drop before the cancel: a cancel alone means the drag was given up, and a
/// browser then puts the tab back where it was.
#[test]
fn a_drop_that_nothing_takes_is_still_a_drop() {
    let mut session = common::Session::new(setup);
    let (window, window_toplevel) = toplevel(&mut session, "window", Some((200, 150)));
    place(&mut session, &window, 50, 50);
    let drag = Drag::with_version(&mut session, 3);
    move_pointer(&mut session, 100.0, 100.0);
    let object = drag.start(&mut session, &window, Some((&window_toplevel, 50, 50)));
    move_pointer(&mut session, 800.0, 600.0);
    assert!(source_events().is_empty());

    button(&mut session, ButtonState::Released);
    assert_eq!(source_events(), ["dnd_drop_performed", "cancelled"]);
    assert_eq!(location(&session, &window), Point::from((750, 550)));
    object.destroy();
    session.roundtrip();
}

/// Without a window to carry, a drop that nothing takes stays a cancel alone.
#[test]
fn a_drag_without_a_window_is_only_cancelled() {
    let mut session = common::Session::new(setup);
    let (window, _) = toplevel(&mut session, "window", Some((200, 150)));
    place(&mut session, &window, 50, 50);
    let drag = Drag::with_version(&mut session, 3);
    move_pointer(&mut session, 100.0, 100.0);
    button(&mut session, ButtonState::Pressed);
    let Some(Seen::Button(serial)) = seen().last().cloned() else {
        panic!("no button press reached the client: {:?}", seen());
    };
    let source = drag.devices.create_data_source(&session.queue.handle(), ());
    source.offer("text/plain".into());
    drag.device.start_drag(Some(&source), &window, None, serial);
    session.roundtrip();
    move_pointer(&mut session, 800.0, 600.0);
    button(&mut session, ButtonState::Released);
    assert_eq!(source_events(), ["cancelled"]);
}

/// Destroying the source ends the drag, so the drag object may go next. A
/// protocol error here would take the whole client down.
#[test]
fn the_drag_object_can_go_after_its_source() {
    let mut session = common::Session::new(setup);
    let (window, window_toplevel) = toplevel(&mut session, "window", Some((200, 150)));
    place(&mut session, &window, 50, 50);
    let drag = Drag::new(&mut session);
    move_pointer(&mut session, 100.0, 100.0);
    let (source, object) =
        drag.start_with_source(&mut session, &window, Some((&window_toplevel, 50, 50)));
    move_pointer(&mut session, 300.0, 300.0);
    assert_eq!(location(&session, &window), Point::from((250, 250)));

    source.destroy();
    object.destroy();
    session.roundtrip();
    if let Some(error) = session.connection.protocol_error() {
        panic!("the client was disconnected: {error:?}");
    }
    move_pointer(&mut session, 400.0, 400.0);
    assert_eq!(
        location(&session, &window),
        Point::from((250, 250)),
        "the window no longer follows"
    );
}

/// The offset counts from the window geometry, not from the shadow the client
/// draws around it, before the window has its frame and after.
#[test]
fn the_offset_does_not_count_the_shadow_of_the_client() {
    COMPOSED.with(|flag| flag.set(true));
    let mut session = common::Session::new(setup);
    let (below, _) = toplevel(&mut session, "below", Some((300, 300)));
    place(&mut session, &below, 500, 300);
    let drag = Drag::new(&mut session);
    move_pointer(&mut session, 600.0, 400.0);
    let object = drag.start(&mut session, &below, None);
    let (torn, torn_toplevel) = toplevel_with_shadow(&mut session, "torn", Some((140, 140)), 20);
    object.attach(&torn_toplevel, 30, 10);
    session.roundtrip();
    // The surface starts 20 above and left of the geometry.
    assert_eq!(location(&session, &torn), Point::from((550, 370)));

    session.state.refresh_window_decorations().unwrap();
    assert_eq!(location(&session, &torn), Point::from((550, 370)));
    move_pointer(&mut session, 400.0, 300.0);
    assert_eq!(location(&session, &torn), Point::from((350, 270)));
    button(&mut session, ButtonState::Released);
    object.destroy();
    session.roundtrip();
}

/// A torn-off window that the config frames keeps the frame's size, and is at
/// the pointer on the very refresh that lays the frame out: the first frame
/// must not show it where the config opens windows.
#[test]
fn a_torn_off_window_keeps_the_size_of_its_frame() {
    let mut session = common::Session::new(setup_framed);
    let (origin, _) = toplevel(&mut session, "origin", Some((100, 100)));
    session.state.refresh_window_decorations().unwrap();
    let drag = Drag::new(&mut session);
    move_pointer(&mut session, 350.0, 350.0);
    let object = drag.start(&mut session, &origin, None);
    let (torn, torn_toplevel) = toplevel(&mut session, "torn", None);
    object.attach(&torn_toplevel, 30, 20);
    session.roundtrip();
    session.attach_buffer(&torn, 100, 100);

    let frame = |session: &common::Session| {
        let window = window_of(session, &torn);
        let rect = session.state.window_decorations[&window].layout.root.rect;
        (rect.x, rect.y, rect.width, rect.height)
    };
    session.state.refresh_window_decorations().unwrap();
    let size = 100 + 2 * FRAME;
    assert_eq!(
        frame(&session),
        (350 - 30 - FRAME, 350 - 20 - FRAME, size, size)
    );
    assert_eq!(location(&session, &torn), Point::from((320, 330)));

    move_pointer(&mut session, 600.0, 500.0);
    session.state.refresh_window_decorations().unwrap();
    assert_eq!(
        frame(&session),
        (600 - 30 - FRAME, 500 - 20 - FRAME, size, size)
    );
    button(&mut session, ButtonState::Released);
    object.destroy();
    session.roundtrip();
}

impl Dispatch<wl_data_source::WlDataSource, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let name = match event {
            wl_data_source::Event::DndDropPerformed => "dnd_drop_performed",
            wl_data_source::Event::Cancelled => "cancelled",
            _ => return,
        };
        SOURCE_EVENTS.with(|events| events.borrow_mut().push(name));
    }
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
            serial,
            state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        } = event
        {
            EVENTS.with(|events| events.borrow_mut().push(Seen::Button(serial)));
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let seen = match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                id,
                ..
            } => {
                let surface = surface.id().protocol_id();
                if let (Some(taker), Some(offer)) = (TAKER.with(Cell::get), id) {
                    let move_ = wl_data_device_manager::DndAction::Move;
                    if surface == taker {
                        offer.set_actions(move_, move_);
                        offer.accept(serial, Some("text/plain".into()));
                    } else {
                        offer.set_actions(move_, wl_data_device_manager::DndAction::None);
                        offer.accept(serial, None);
                    }
                    OFFER.with(|current| *current.borrow_mut() = Some(offer));
                }
                Seen::DragEnter(surface)
            }
            wl_data_device::Event::Leave => {
                if let Some(offer) = OFFER.with(|current| current.borrow_mut().take()) {
                    offer.destroy();
                }
                return;
            }
            wl_data_device::Event::Drop => {
                if let Some(offer) = OFFER.with(|current| current.borrow_mut().take()) {
                    offer.finish();
                    offer.destroy();
                }
                Seen::Drop
            }
            _ => return,
        };
        EVENTS.with(|events| events.borrow_mut().push(seen));
    }

    event_created_child!(common::Client, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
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
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_offer::WlDataOffer,
    xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1,
    xdg_toplevel_drag_v1::XdgToplevelDragV1
);

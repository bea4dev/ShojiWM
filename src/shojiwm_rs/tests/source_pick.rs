//! The portal's source picks, answered by a Rust config: the compositor hands
//! them over with ShojiWM's window ids and maps the answer back to the
//! portal's foreign-toplevel identifiers.

mod common;

use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use shojiwm_lib::source_pick::{
    PortalPickOutput, PortalPickRequest, PortalPickWindow, SourcePickAnswer, SourcePickKind,
};
use shojiwm_rs::prelude::*;
use smithay::{
    reexports::wayland_server::Resource, wayland::foreign_toplevel_list::ForeignToplevelHandle,
};
use wayland_client::Proxy;

thread_local! {
    /// A pick the config keeps to answer later.
    static KEPT: RefCell<Option<SourcePick>> = const { RefCell::new(None) };
}
static WITHDRAWN: AtomicBool = AtomicBool::new(false);

fn setup() {
    COMPOSITOR.window.composition(|_| {
        ManagedWindow::new()
            .rect(Rect::new(0.0, 0.0, 200.0, 200.0))
            .child(ClientWindow::new())
    });
    COMPOSITOR
        .portal
        .on_source_pick(|pick| match pick.request().app_id.as_str() {
            "window" => {
                let id = pick.request().windows[0].id.clone();
                pick.choose(id);
            }
            "output" => {
                let name = pick.request().outputs[0].name.clone();
                pick.choose(name);
            }
            "bogus" => pick.choose("not-offered"),
            "later" => {
                pick.on_withdrawn(|| WITHDRAWN.store(true, Ordering::SeqCst));
                KEPT.with(|kept| *kept.borrow_mut() = Some(pick));
            }
            // Dropped unanswered: left to the portal.
            _ => {}
        });
}

fn every_refresh() {
    no_handler();
    COMPOSITOR.portal.set_screencast(ScreencastOptions {
        max_fps: ScreencastMaxFps::Max,
    });
}

fn no_handler() {
    COMPOSITOR
        .window
        .composition(|_| ManagedWindow::new().child(ClientWindow::new()));
}

fn request(app_id: &str, identifier: &str) -> PortalPickRequest {
    PortalPickRequest {
        kind: SourcePickKind::Screencast,
        app_id: app_id.into(),
        prefer_windows: false,
        outputs: vec![PortalPickOutput {
            name: "TEST-1".into(),
            description: String::new(),
            x: 0,
            y: 0,
            width: 1024,
            height: 768,
            refresh_mhz: 60000,
        }],
        windows: vec![PortalPickWindow {
            identifier: identifier.into(),
            title: "hello".into(),
            app_id: "picked".into(),
        }],
    }
}

/// Maps a window and returns its foreign-toplevel identifier.
fn mapped_window_identifier(session: &mut common::Session) -> String {
    let surface = session.map_toplevel_with_buffer("picked", 200, 200);
    session.state.refresh_window_decorations().unwrap();
    session.roundtrip();
    let window = session
        .state
        .space
        .elements()
        .find(|window| {
            window.toplevel().is_some_and(|toplevel| {
                toplevel.wl_surface().id().protocol_id() == surface.id().protocol_id()
            })
        })
        .cloned()
        .expect("the toplevel is not in the space");
    window
        .user_data()
        .get::<ForeignToplevelHandle>()
        .expect("a mapped window has a foreign toplevel")
        .identifier()
}

fn ask(
    session: &mut common::Session,
    id: u64,
    request: PortalPickRequest,
) -> mpsc::Receiver<SourcePickAnswer> {
    let (reply, answers) = mpsc::channel();
    session.state.begin_source_pick(id, request, reply);
    session.roundtrip();
    answers
}

#[test]
fn the_config_answers_with_window_ids_mapped_back_to_the_portal() {
    let mut session = common::Session::new(setup);
    let identifier = mapped_window_identifier(&mut session);
    assert!(session.state.runtime_source_pick_enabled);

    let answers = ask(&mut session, 1, request("window", &identifier));
    assert_eq!(
        answers.try_recv(),
        Ok(SourcePickAnswer::Source(identifier.clone()))
    );

    let answers = ask(&mut session, 2, request("output", &identifier));
    assert_eq!(
        answers.try_recv(),
        Ok(SourcePickAnswer::Source("TEST-1".into()))
    );

    let answers = ask(&mut session, 3, request("bogus", &identifier));
    assert_eq!(answers.try_recv(), Ok(SourcePickAnswer::Cancelled));

    let answers = ask(&mut session, 4, request("ignored", &identifier));
    assert_eq!(answers.try_recv(), Ok(SourcePickAnswer::Unhandled));
}

#[test]
fn a_withdrawn_pick_reaches_the_config_and_its_answer_is_dropped() {
    let mut session = common::Session::new(setup);
    let identifier = mapped_window_identifier(&mut session);

    let answers = ask(&mut session, 7, request("later", &identifier));
    assert!(answers.try_recv().is_err(), "the config is still choosing");

    session.state.cancel_source_pick(7);
    session.roundtrip();
    assert!(WITHDRAWN.load(Ordering::SeqCst), "on_withdrawn did not run");

    let kept = KEPT
        .with(|kept| kept.borrow_mut().take())
        .expect("the pick was kept");
    assert!(kept.is_withdrawn());
    kept.choose(identifier);
    session.roundtrip();
    assert!(
        answers.try_recv().is_err(),
        "an answer to a withdrawn pick reached the portal"
    );
}

#[test]
fn without_a_handler_the_portal_picks_on_its_own() {
    let mut session = common::Session::new(no_handler);
    assert!(!session.state.runtime_source_pick_enabled);
    let answers = ask(&mut session, 1, request("window", "whatever"));
    assert_eq!(answers.try_recv(), Ok(SourcePickAnswer::Unhandled));
}

#[test]
fn the_config_sets_how_often_screencasts_capture() {
    let session = common::Session::new(no_handler);
    assert_eq!(
        session.state.runtime_screencast_max_fps,
        ScreencastMaxFps::Auto
    );
    drop(session);
    let session = common::Session::new(every_refresh);
    assert_eq!(
        session.state.runtime_screencast_max_fps,
        ScreencastMaxFps::Max
    );
}

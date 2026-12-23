//! A display configuration that disables every connected output leaves one of
//! them on, and that one is an enabled output to the config and the renderer.

mod common;

use std::{collections::BTreeMap, sync::Mutex};

use shojiwm_rs::prelude::*;

static SEEN: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());

fn setup() {
    COMPOSITOR.event.on_output_change(|_| {
        let mut outputs = COMPOSITOR.output.list();
        outputs.sort();
        SEEN.lock().unwrap().push(outputs);
    });
    // As a docked laptop: TEST-1 (and HEADLESS-1) off, DOCK on when it is there.
    COMPOSITOR.output.configure(|_| {
        BTreeMap::from([
            ("TEST-1".to_owned(), Some(OutputConfig::disabled())),
            ("HEADLESS-1".to_owned(), Some(OutputConfig::disabled())),
        ])
    });
}

fn laid_out(session: &common::Session) -> Vec<String> {
    let mut names: Vec<_> = session
        .state
        .space
        .outputs()
        .map(|output| output.name())
        .collect();
    names.sort();
    names
}

#[test]
fn one_output_stays_on_when_the_config_disables_all() {
    let mut session = common::Session::new(setup);
    // The configuration arrives with a scheduler tick.
    for _ in 0..40 {
        session.roundtrip();
    }
    assert_eq!(laid_out(&session), ["TEST-1"]);
    assert!(session.state.runtime_output_render_enabled("TEST-1"));
    assert_eq!(SEEN.lock().unwrap().last().unwrap(), &["TEST-1"]);

    // A headless output sorts first, but nobody would see it.
    session
        .state
        .create_headless_output("HEADLESS-1", 800, 600, None)
        .unwrap();
    for _ in 0..40 {
        session.roundtrip();
    }
    assert_eq!(laid_out(&session), ["TEST-1"]);
    assert!(session.state.runtime_output_render_enabled("TEST-1"));
    assert!(!session.state.runtime_output_render_enabled("HEADLESS-1"));

    // With another output on, the configuration is followed again.
    session
        .state
        .create_headless_output("DOCK", 800, 600, None)
        .unwrap();
    for _ in 0..40 {
        session.roundtrip();
    }
    assert_eq!(laid_out(&session), ["DOCK"]);
    assert!(!session.state.runtime_output_render_enabled("TEST-1"));
    assert_eq!(SEEN.lock().unwrap().last().unwrap(), &["DOCK"]);
}

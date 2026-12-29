//! `COMPOSITOR.quit()`, `COMPOSITOR.reload()` and the switches of the compositor's own
//! `Super+Shift+Q` and `Super+Shift+R`.

mod common;

use std::cell::Cell;

use shojiwm_rs::prelude::*;

thread_local! {
    static RELOADS: Cell<u32> = const { Cell::new(0) };
    static OWN: Cell<u32> = const { Cell::new(0) };
}

fn count_reloads() {
    COMPOSITOR.on_reload(|| {
        RELOADS.set(RELOADS.get() + 1);
        Ok(())
    });
}

fn press(session: &mut common::Session, chord: &str) {
    session.state.inject_key_chord(chord, 0).unwrap();
    session.roundtrip();
}

#[test]
fn both_work_when_the_config_does_not_mention_them() {
    let mut session = common::Session::new(count_reloads);
    press(&mut session, "Super+Shift+R");
    assert_eq!(RELOADS.get(), 1);
    assert!(session.state.is_running);
    press(&mut session, "Super+Shift+Q");
    assert!(!session.state.is_running);
}

#[test]
fn turned_off_they_are_keys_like_any_other() {
    let mut session = common::Session::new(|| {
        count_reloads();
        COMPOSITOR.key.set_builtin(BuiltinShortcuts {
            quit: false,
            reload: false,
        });
        COMPOSITOR
            .key
            .bind("own", "Super+Shift+Q", || OWN.set(OWN.get() + 1));
    });
    press(&mut session, "Super+Shift+R");
    press(&mut session, "Super+Shift+Q");
    assert!(session.state.is_running);
    assert_eq!((RELOADS.get(), OWN.get()), (0, 1));
}

#[test]
fn an_input_grab_leaves_only_those_that_are_on() {
    let mut session = common::Session::new(|| {
        count_reloads();
        COMPOSITOR.key.set_builtin(BuiltinShortcuts {
            quit: false,
            ..Default::default()
        });
        COMPOSITOR.key.bind("grab", "Super+G", || {
            COMPOSITOR.input.grab(InputGrabOptions::new());
        });
    });
    press(&mut session, "Super+G");
    press(&mut session, "Super+Shift+Q");
    assert!(session.state.is_running);
    press(&mut session, "Super+Shift+R");
    assert_eq!(RELOADS.get(), 1);
}

#[test]
fn a_binding_can_quit_and_reload() {
    let mut session = common::Session::new(|| {
        count_reloads();
        COMPOSITOR.key.bind("reload", "F7", || COMPOSITOR.reload());
        COMPOSITOR.key.bind("quit", "F8", || COMPOSITOR.quit());
    });
    press(&mut session, "F7");
    assert_eq!(RELOADS.get(), 1);
    assert!(session.state.is_running);
    press(&mut session, "F8");
    assert!(!session.state.is_running);
}

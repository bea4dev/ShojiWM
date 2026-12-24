//! Caps Lock and Num Lock stay as they are when the seat's keymap changes: a
//! config with another layout, and the session keymap coming back after a
//! virtual keyboard (`wtype`) typed with its own. smithay builds a new xkb
//! state for every keymap, with no lock set, so ShojiWM puts them back.

mod common;

use std::{
    io::Write,
    os::fd::AsFd,
    time::{Duration, Instant},
};

use common::keyboard::{Key, Keyboard};
use shojiwm_rs::runtime_input::{
    RuntimeInputDeviceConfig, RuntimeKeyboardInputConfig, RuntimeNumLock, apply_keyboard_config,
};
use smithay::backend::input::{InputEvent, KeyState};
use wayland_client::protocol::{wl_keyboard::KeymapFormat, wl_seat};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

fn setup() {}

/// Caps Lock and Num Lock in the session's keymap: evdev 58 and 69, plus 8.
const CAPS_LOCK: u32 = 66;
const NUM_LOCK: u32 = 77;

fn tap(session: &mut common::Session, keycode: u32) {
    for state in [KeyState::Pressed, KeyState::Released] {
        session
            .state
            .process_input_event(InputEvent::<Keyboard>::Keyboard {
                event: Key {
                    time: 0,
                    keycode,
                    state,
                },
            });
    }
    session.roundtrip();
}

/// `(caps_lock, num_lock)` of the seat keyboard.
fn locks(session: &common::Session) -> (bool, bool) {
    let modifiers = session.state.seat.get_keyboard().unwrap().modifier_state();
    (modifiers.caps_lock, modifiers.num_lock)
}

fn configure_keyboard(session: &mut common::Session, keyboard: RuntimeKeyboardInputConfig) {
    session.state.runtime_input_config.global = Some(RuntimeInputDeviceConfig {
        keyboard: Some(keyboard),
        ..Default::default()
    });
    apply_keyboard_config(&mut session.state);
    session.roundtrip();
}

fn layout(name: &str) -> RuntimeKeyboardInputConfig {
    RuntimeKeyboardInputConfig {
        layout: Some(name.into()),
        ..Default::default()
    }
}

/// Like wtype's: one keysym on a keycode of its own.
const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" { minimum = 8; maximum = 9; <K1> = 9; };
xkb_types "(unnamed)" { include "complete" };
xkb_compat "(unnamed)" { include "complete" };
xkb_symbols "(unnamed)" { key <K1> {[a]}; };
};
"#;

/// A virtual keyboard that has typed a key, so the seat runs its keymap.
fn typing_virtual_keyboard(session: &mut common::Session) -> ZwpVirtualKeyboardV1 {
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let manager: ZwpVirtualKeyboardManagerV1 = session.bind("zwp_virtual_keyboard_manager_v1", 1);
    let keyboard = manager.create_virtual_keyboard(&seat, &session.queue.handle(), ());
    let mut file = common::tempfile("keymap");
    file.write_all(KEYMAP.as_bytes()).unwrap();
    file.write_all(&[0]).unwrap();
    keyboard.keymap(
        KeymapFormat::XkbV1 as u32,
        file.as_fd(),
        KEYMAP.len() as u32 + 1,
    );
    keyboard.key(0, 1, 1);
    keyboard.key(0, 1, 0);
    session.roundtrip();
    assert!(session.state.virtual_keymap_active());
    keyboard
}

#[test]
fn locks_stay_on_through_a_new_layout() {
    let mut session = common::Session::new(setup);
    tap(&mut session, CAPS_LOCK);
    tap(&mut session, NUM_LOCK);
    assert_eq!(locks(&session), (true, true));

    configure_keyboard(&mut session, layout("de"));
    assert_eq!(
        locks(&session),
        (true, true),
        "the German keymap reset them"
    );
    let leds = session.state.seat.get_keyboard().unwrap().led_state();
    assert_eq!((leds.caps, leds.num), (Some(true), Some(true)));

    // And off stays off.
    tap(&mut session, CAPS_LOCK);
    configure_keyboard(&mut session, layout("fr"));
    assert_eq!(locks(&session), (false, true));
}

#[test]
fn locks_come_back_with_the_session_keymap_after_a_virtual_keyboard() {
    let mut session = common::Session::new(setup);
    tap(&mut session, CAPS_LOCK);
    let keyboard = typing_virtual_keyboard(&mut session);

    keyboard.destroy();
    session.roundtrip();
    assert!(!session.state.virtual_keymap_active());
    assert_eq!(locks(&session), (true, false));
}

/// `numLock: "restore"` reads the saved state on a thread. When it comes back
/// while a virtual keyboard types, the session keymap comes back with it.
#[test]
fn a_saved_num_lock_read_while_a_virtual_keyboard_types_comes_with_the_session_keymap() {
    let state_home = std::env::temp_dir().join(format!("shoji-locks-state-{}", std::process::id()));
    std::fs::create_dir_all(state_home.join("shoji_wm")).unwrap();
    std::fs::write(state_home.join("shoji_wm").join("num-lock"), "on\n").unwrap();
    // SAFETY: the only test of this binary that reads the state file.
    unsafe { std::env::set_var("XDG_STATE_HOME", &state_home) };

    let mut session = common::Session::new(setup);
    let keyboard = typing_virtual_keyboard(&mut session);
    session.state.runtime_input_config.global = Some(RuntimeInputDeviceConfig {
        keyboard: Some(RuntimeKeyboardInputConfig {
            num_lock: Some(RuntimeNumLock::Restore),
            ..Default::default()
        }),
        ..Default::default()
    });
    session.state.apply_num_lock_startup();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !session.state.session_locks().unwrap().num_lock && Instant::now() < deadline {
        session.roundtrip();
    }
    assert!(session.state.virtual_keymap_active());

    keyboard.destroy();
    session.roundtrip();
    assert!(!session.state.virtual_keymap_active());
    assert_eq!(locks(&session), (false, true));
    std::fs::remove_dir_all(&state_home).unwrap();
}

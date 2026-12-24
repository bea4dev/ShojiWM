//! Active seat layout for config runtime shell integration; never records keys.
//! Also the lock keys (Caps Lock, Num Lock), which a keymap change would
//! otherwise turn off.
use smithay::input::SeatHandler;

use crate::state::ShojiWM;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct KeyboardLayoutSnapshot {
    pub index: u32,
    pub name: String,
}

/// The lock keys' state, for an indicator. Kept apart from the layout so that
/// toggling a lock key is not reported as a layout change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardLocksSnapshot {
    pub caps_lock: bool,
    pub num_lock: bool,
}

impl ShojiWM {
    /// Send the keyboard's layout and lock keys to the config, each only when
    /// it changed.
    pub fn sync_keyboard_state(&mut self) {
        // A virtual keyboard's keymap is not a layout the user chose.
        if self.virtual_keymap_active() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let modifiers = keyboard.modifier_state();
        let locks = KeyboardLocksSnapshot {
            caps_lock: modifiers.caps_lock,
            num_lock: modifiers.num_lock,
        };
        self.num_lock_observed(locks.num_lock);
        let layout = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            let layout = xkb.active_layout();
            KeyboardLayoutSnapshot {
                index: layout.0,
                name: xkb.layout_name(layout).to_owned(),
            }
        });
        let layout_changed = self.config_runtime.sync_keyboard_layout(layout);
        let locks_changed = self.config_runtime.sync_keyboard_locks(locks);
        if layout_changed || locks_changed {
            // Wake even an idle runtime so panels receive the new state.
            self.runtime_scheduler_enabled = true;
        }
    }

    /// The lock keys of the session keymap. While a virtual keyboard's
    /// keymap runs, the ones the session had when it took over.
    pub fn session_locks(&self) -> Option<KeyboardLocksSnapshot> {
        if let Some(active) = &self.active_virtual_keymap {
            return Some(active.session_locks);
        }
        let modifiers = self.seat.get_keyboard()?.modifier_state();
        Some(KeyboardLocksSnapshot {
            caps_lock: modifiers.caps_lock,
            num_lock: modifiers.num_lock,
        })
    }

    /// A new keymap starts with no lock set: smithay builds a new xkb state
    /// for it. Put back the locks from before the change, as wlroots does,
    /// so that a config reload, a keyboard with a layout of its own or the
    /// end of a virtual keyboard does not turn Caps Lock or Num Lock off.
    pub fn keep_locks_after_keymap_change(&mut self, before: Option<KeyboardLocksSnapshot>) {
        if let Some(locks) = before {
            self.set_session_locks(locks);
        }
    }

    /// Set the lock keys of the session keymap, and tell the focused client,
    /// the keyboards' LEDs and the config. While a virtual keyboard's keymap
    /// runs, they are what the session keymap comes back with.
    pub(crate) fn set_session_locks(&mut self, locks: KeyboardLocksSnapshot) {
        // Set by the compositor, not toggled by the user: not a Num Lock
        // change to save for `numLock: "restore"`.
        self.num_lock.last = Some(locks.num_lock);
        if let Some(active) = &mut self.active_virtual_keymap {
            active.session_locks = locks;
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let mut modifiers = keyboard.modifier_state();
        if modifiers.caps_lock != locks.caps_lock || modifiers.num_lock != locks.num_lock {
            modifiers.caps_lock = locks.caps_lock;
            modifiers.num_lock = locks.num_lock;
            let leds = keyboard.led_state();
            let layout = keyboard.with_xkb_state(self, |context| {
                let xkb = context.xkb().lock().unwrap();
                xkb.active_layout()
            });
            if keyboard.set_modifier_state(modifiers) != 0 {
                // set_modifier_state drops the locked layout (it masks the
                // layout index with a state flag): put the active layout back.
                keyboard.with_xkb_state(self, |mut context| context.set_layout(layout));
                // set_modifier_state tells neither the focused client nor
                // the keyboards' LEDs.
                keyboard.advertise_modifier_state(self);
                let new_leds = keyboard.led_state();
                if new_leds != leds {
                    let seat = self.seat.clone();
                    self.led_state_changed(&seat, new_leds);
                }
                self.current_keyboard_modifiers = keyboard.modifier_state();
            }
        }
        self.sync_keyboard_state();
    }
}

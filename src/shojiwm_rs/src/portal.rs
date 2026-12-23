//! `COMPOSITOR.portal`: answer the screen-sharing portal's "which output or
//! window?" from the config.
//!
//! With a handler set, the portal asks it before its own pickers
//! (`SHOJIWM_PORTAL_PICKER`, then its window). The handler gets a
//! [`SourcePick`] and answers it whenever it likes, from any thread: right
//! away, or once a chooser it showed has an answer.

use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use shojiwm_lib::runtime_api::{HostMessage, RuntimeHost};
pub use shojiwm_lib::source_pick::{
    ScreencastMaxFps, SourcePickAnswer, SourcePickKind, SourcePickOutputSnapshot,
    SourcePickRequestSnapshot, SourcePickWindowSnapshot,
};

use crate::runtime::{self, with_registry};

/// `COMPOSITOR.portal`.
pub struct PortalController;

impl PortalController {
    /// Answer source picks with `handler`, which replaces any earlier one.
    pub fn on_source_pick(&self, handler: impl Fn(SourcePick) + 'static) {
        with_registry(|registry| {
            registry.source_pick_handler = Some(Rc::new(handler));
            registry.pending.event_filter = true;
        });
    }

    /// Leave source picks to the portal again.
    pub fn clear_source_pick(&self) {
        with_registry(|registry| {
            registry.source_pick_handler = None;
            registry.pending.event_filter = true;
        });
    }

    /// How screencasts capture, from the next one on.
    pub fn set_screencast(&self, options: ScreencastOptions) {
        with_registry(|registry| {
            registry.screencast = options;
            registry.pending.event_filter = true;
        });
    }
}

/// `COMPOSITOR.portal.set_screencast`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreencastOptions {
    /// How often a screencast captures. A running screencast keeps the value
    /// it started with.
    pub max_fps: ScreencastMaxFps,
}

/// One pick. Answer it with [`choose`](Self::choose),
/// [`cancel`](Self::cancel) or [`leave_to_portal`](Self::leave_to_portal);
/// dropped unanswered, it is left to the portal.
pub struct SourcePick {
    request: SourcePickRequestSnapshot,
    host: Option<RuntimeHost>,
    answered: bool,
    withdrawn: Arc<AtomicBool>,
}

impl SourcePick {
    pub(crate) fn new(request: SourcePickRequestSnapshot) -> Self {
        let withdrawn = Arc::new(AtomicBool::new(false));
        let id = request.id;
        let flag = Arc::clone(&withdrawn);
        with_registry(|registry| {
            registry
                .source_pick_withdrawals
                .insert(id, (flag, Vec::new()));
        });
        Self {
            request,
            host: runtime::host(),
            answered: false,
            withdrawn,
        }
    }

    /// What the portal offers: its outputs, and its windows by ShojiWM
    /// window id.
    pub fn request(&self) -> &SourcePickRequestSnapshot {
        &self.request
    }

    /// The request as a `SHOJIWM_PORTAL_PICKER` program reads it on stdin.
    pub fn picker_json(&self) -> String {
        self.request.picker_json()
    }

    /// Share this output (its name) or window (its id).
    pub fn choose(mut self, id: impl Into<String>) {
        self.answer(SourcePickAnswer::Source(id.into()));
    }

    /// Share nothing: the app's request is turned down.
    pub fn cancel(mut self) {
        self.answer(SourcePickAnswer::Cancelled);
    }

    /// Let the portal ask with its own pickers.
    pub fn leave_to_portal(mut self) {
        self.answer(SourcePickAnswer::Unhandled);
    }

    /// The app stopped waiting (it closed its session): any answer is ignored.
    pub fn is_withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire)
    }

    /// Run `listener` when the app stops waiting, to close a chooser. Call it
    /// on the config's thread.
    pub fn on_withdrawn(&self, listener: impl Fn() + 'static) {
        if self.is_withdrawn() {
            listener();
            return;
        }
        let id = self.request.id;
        with_registry(|registry| {
            if let Some((_, listeners)) = registry.source_pick_withdrawals.get_mut(&id) {
                listeners.push(Rc::new(listener));
            }
        });
    }

    fn answer(&mut self, answer: SourcePickAnswer) {
        if std::mem::replace(&mut self.answered, true) {
            return;
        }
        // On another thread this finds that thread's empty registry: the
        // entry then goes when the pick is withdrawn or the config reloads.
        let id = self.request.id;
        with_registry(|registry| registry.source_pick_withdrawals.remove(&id));
        if let Some(host) = &self.host {
            host.send(HostMessage::SourcePickResult {
                id: self.request.id,
                answer,
            });
        }
    }
}

impl Drop for SourcePick {
    fn drop(&mut self) {
        self.answer(SourcePickAnswer::Unhandled);
    }
}

/// The portal stopped waiting for pick `id`.
pub(crate) fn withdraw(id: u64) {
    let entry = with_registry(|registry| registry.source_pick_withdrawals.remove(&id));
    if let Some((flag, listeners)) = entry {
        flag.store(true, Ordering::Release);
        for listener in listeners {
            listener();
        }
    }
}

/// A pick arrived; with no handler it goes straight back to the portal.
pub(crate) fn deliver(request: SourcePickRequestSnapshot) {
    let handler = with_registry(|registry| registry.source_pick_handler.clone());
    let pick = SourcePick::new(request);
    match handler {
        Some(handler) => handler(pick),
        None => pick.leave_to_portal(),
    }
}

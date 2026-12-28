//! Where a dragged window will land: a rounded, translucent box over the snap
//! zone (half, quarter, maximized) of a floating drag, or over the slot a
//! tiled window is dragged into.
//!
//! The window manager says where (`SnapPreview`, the same message it sends
//! shells over the IPC socket as `snap.preview`); this draws it in the
//! composition of that output, above the windows and below the bars, so it is
//! there whichever shell runs. It fades in growing out of its middle, glides
//! from zone to zone as the pointer moves, and fades out where it was once the
//! drag ends or leaves the zones.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use shojiwm_rs::{prelude::*, ssd::WaylandOutputSnapshot};

use crate::window_manager::SnapPreview;

// Look. Lengths are logical pixels.
const RADIUS: f64 = 16.0;
const BORDER: f64 = 2.0;
/// The focused frame's color (#d7ba7d).
const ACCENT: [f64; 3] = [0.843, 0.729, 0.490];
const FILL_ALPHA: f64 = 0.18;
const BORDER_ALPHA: f64 = 0.9;
/// How large a new box starts, of its zone, before it grows into it.
const START_SCALE: f64 = 0.85;
/// Time constants of the glide and the fade, in ms: each frame closes
/// `1 - e^(-dt/tau)` of the distance left.
const RECT_TAU_MS: f64 = 55.0;
const OPACITY_TAU_MS: f64 = 45.0;

struct PreviewBox {
    /// x, y, width, height.
    rect: [f64; 4],
    target: [f64; 4],
    opacity: f64,
    target_opacity: f64,
    poll: Option<PollHandle>,
    last_tick_ms: Option<f64>,
}

impl PreviewBox {
    /// Advances by `dt_ms`; true while it still moves.
    fn step(&mut self, dt_ms: f64) -> bool {
        let approach = |value: &mut f64, target: f64, tau: f64, precision: f64| {
            *value += (target - *value) * (1.0 - (-dt_ms / tau).exp());
            if (target - *value).abs() < precision {
                *value = target;
            }
            *value != target
        };
        let mut moving = false;
        for (value, target) in self.rect.iter_mut().zip(self.target) {
            moving |= approach(value, target, RECT_TAU_MS, 0.05);
        }
        moving |= approach(
            &mut self.opacity,
            self.target_opacity,
            OPACITY_TAU_MS,
            0.002,
        );
        moving
    }
}

struct Inner {
    boxes: RefCell<HashMap<String, PreviewBox>>,
    /// Bumped whenever a box moves, so the compositions reading it run again.
    revision: Signal<u64>,
}

/// The snap preview of every output. Cheap to clone.
#[derive(Clone)]
pub struct SnapPreviewOverlay(Rc<Inner>);

impl SnapPreviewOverlay {
    pub fn new() -> Self {
        Self(Rc::new(Inner {
            boxes: RefCell::new(HashMap::new()),
            revision: signal(0),
        }))
    }

    fn touch(&self) {
        self.0.revision.update(|revision| *revision += 1);
    }

    /// A preview to show (or, with `rect: None`, to hide) on its monitor.
    pub fn update(&self, preview: &SnapPreview) {
        {
            let mut boxes = self.0.boxes.borrow_mut();
            match preview.rect {
                None => {
                    let Some(preview_box) = boxes.get_mut(&preview.monitor) else {
                        return;
                    };
                    preview_box.target_opacity = 0.0;
                }
                Some(rect) => {
                    let target = [rect.x, rect.y, rect.width, rect.height];
                    let preview_box =
                        boxes
                            .entry(preview.monitor.clone())
                            .or_insert_with(|| PreviewBox {
                                rect: target,
                                target,
                                opacity: 0.0,
                                target_opacity: 0.0,
                                poll: None,
                                last_tick_ms: None,
                            });
                    if preview_box.opacity == 0.0 && preview_box.target_opacity == 0.0 {
                        // From nothing: start a little smaller, around the zone's middle.
                        let width = rect.width * START_SCALE;
                        let height = rect.height * START_SCALE;
                        preview_box.rect = [
                            rect.x + (rect.width - width) / 2.0,
                            rect.y + (rect.height - height) / 2.0,
                            width,
                            height,
                        ];
                    }
                    preview_box.target = target;
                    preview_box.target_opacity = 1.0;
                }
            }
        }
        self.ensure_ticking(&preview.monitor);
        self.touch();
    }

    fn ensure_ticking(&self, monitor: &str) {
        let idle = self
            .0
            .boxes
            .borrow()
            .get(monitor)
            .is_some_and(|preview_box| preview_box.poll.is_none());
        if !idle {
            return;
        }
        let this = self.clone();
        let ticking = monitor.to_owned();
        // Made with no box borrowed, in case it runs at once.
        let poll = create_poll(1.0, monitor.to_owned(), move |handle| {
            this.tick(&ticking, handle.now_ms())
        });
        if let Some(preview_box) = self.0.boxes.borrow_mut().get_mut(monitor) {
            preview_box.last_tick_ms = None;
            preview_box.poll = Some(poll);
        }
    }

    fn tick(&self, monitor: &str, now_ms: f64) {
        {
            let mut boxes = self.0.boxes.borrow_mut();
            let Some(preview_box) = boxes.get_mut(monitor) else {
                return;
            };
            let dt = preview_box.last_tick_ms.map_or(0.0, |last| now_ms - last);
            preview_box.last_tick_ms = Some(now_ms);
            if !preview_box.step(dt) {
                if let Some(poll) = preview_box.poll.take() {
                    poll.cancel();
                }
                if preview_box.opacity == 0.0 {
                    boxes.remove(monitor);
                }
            }
        }
        self.touch();
    }

    /// The output's composition while a box shows on it, else `None`.
    pub fn compose(&self, output: &WaylandOutputSnapshot) -> Option<OutputStack> {
        self.0.revision.get();
        let boxes = self.0.boxes.borrow();
        let preview_box = boxes.get(&output.name)?;
        let opacity = preview_box.opacity.clamp(0.0, 1.0);
        let [x, y, width, height] = preview_box.rect;
        let [r, g, b] = ACCENT;
        let mut stack = OutputStack::new()
            .child(Layers::new([LayerName::Background, LayerName::Bottom]))
            .child(Windows::all());
        if opacity > 0.0 {
            stack = stack.child(
                Solid::new([r, g, b, FILL_ALPHA * opacity])
                    .rect(CompositionRect::new(x, y, width.max(1.0), height.max(1.0)))
                    .border_radius(RADIUS)
                    .border(BORDER, [r, g, b, BORDER_ALPHA * opacity]),
            );
        }
        Some(
            stack
                .child(Layers::new([LayerName::Top, LayerName::Overlay]))
                .child(LayerPopups),
        )
    }
}

/**
 * Where a dragged window will land: a rounded, translucent box over the snap
 * zone (half, quarter, maximized) of a floating drag, or over the slot a tiled
 * window is dragged into.
 *
 * The window manager says where (`SnapPreviewPayload`, the same message it
 * sends shells over the IPC socket as `snap.preview`); this draws it in the
 * composition of that output, above the windows and below the bars, so it is
 * there whichever shell runs. It fades in growing out of its middle, glides
 * from zone to zone as the pointer moves, and fades out where it was once the
 * drag ends or leaves the zones.
 */
import {
  createPoll,
  LayerPopups,
  Layers,
  signal,
  Solid,
  Windows,
  type CompositionRenderable,
  type OutputInfo,
  type PollHandle,
} from "shoji_wm";
import { EFFECTS_DEFAULT, SPATIAL_DEFAULT, SpringValue } from "./md3e/motion";
import { rgbaNow } from "./md3e/theme";
import type { SnapPreviewPayload, SnapPreviewRect } from "./window-manager";

// ---- Look. Lengths are logical pixels.
const RADIUS = 16;
const BORDER = 2;
const FILL_ALPHA = 0.18;
const BORDER_ALPHA = 0.9;
/** How large a new box starts, of its zone, before it grows into it. */
const START_SCALE = 0.85;

export interface SnapPreviewOverlay {
  /** A preview to show (or, with `rect: null`, to hide) on its monitor. */
  update(preview: SnapPreviewPayload): void;
  /** The output's composition while a box shows on it, else null. */
  compose(output: OutputInfo): CompositionRenderable | null;
}

interface Box {
  output: string;
  x: SpringValue;
  y: SpringValue;
  width: SpringValue;
  height: SpringValue;
  opacity: SpringValue;
  poll: PollHandle | null;
  lastTickMs: number | null;
}

export function createSnapPreview(): SnapPreviewOverlay {
  const boxes = new Map<string, Box>();
  // Bumped whenever a box moves, so the compositions reading it run again.
  const [revision, setRevision] = signal(0);
  const touch = () => setRevision(revision.peek() + 1);

  function show(box: Box, rect: SnapPreviewRect) {
    const appearing = box.opacity.target === 0;
    if (appearing && box.opacity.value === 0) {
      // From nothing: start a little smaller, around the zone's middle.
      const width = rect.width * START_SCALE;
      const height = rect.height * START_SCALE;
      box.x.set(rect.x + (rect.width - width) / 2);
      box.y.set(rect.y + (rect.height - height) / 2);
      box.width.set(width);
      box.height.set(height);
    }
    box.x.to(rect.x);
    box.y.to(rect.y);
    box.width.to(rect.width);
    box.height.to(rect.height);
    box.opacity.to(1);
  }

  function ensureTicking(box: Box) {
    if (box.poll) {
      return;
    }
    box.lastTickMs = null;
    box.poll = createPoll(1, (handle) => tick(box, handle.nowMs), {
      output: box.output,
      dirty: "none",
    });
  }

  function tick(box: Box, nowMs: number) {
    if (boxes.get(box.output) !== box) {
      box.poll?.cancel();
      box.poll = null;
      return;
    }
    const dt = box.lastTickMs === null ? 0 : nowMs - box.lastTickMs;
    box.lastTickMs = nowMs;
    let moving = false;
    for (const value of [box.x, box.y, box.width, box.height, box.opacity]) {
      moving = value.step(dt) || moving;
    }
    if (!moving) {
      box.poll?.cancel();
      box.poll = null;
      if (box.opacity.value === 0) {
        boxes.delete(box.output);
      }
    }
    touch();
  }

  function update(preview: SnapPreviewPayload) {
    let box = boxes.get(preview.monitor);
    if (!preview.rect) {
      if (box) {
        box.opacity.to(0);
        ensureTicking(box);
      }
      return;
    }
    if (!box) {
      box = {
        output: preview.monitor,
        x: new SpringValue(0, SPATIAL_DEFAULT, 0.05),
        y: new SpringValue(0, SPATIAL_DEFAULT, 0.05),
        width: new SpringValue(0, SPATIAL_DEFAULT, 0.05),
        height: new SpringValue(0, SPATIAL_DEFAULT, 0.05),
        opacity: new SpringValue(0, EFFECTS_DEFAULT),
        poll: null,
        lastTickMs: null,
      };
      boxes.set(preview.monitor, box);
    }
    show(box, preview.rect);
    ensureTicking(box);
    touch();
  }

  function compose(output: OutputInfo): CompositionRenderable | null {
    revision();
    const box = boxes.get(output.name);
    if (!box) {
      return null;
    }
    const opacity = Math.min(1, Math.max(0, box.opacity.value));
    return (
      <>
        <Layers layers={["background", "bottom"]} />
        <Windows />
        {opacity > 0 ? (
          <Solid
            x={box.x.value}
            y={box.y.value}
            width={Math.max(1, box.width.value)}
            height={Math.max(1, box.height.value)}
            color={rgbaNow("primary", FILL_ALPHA * opacity)}
            borderRadius={RADIUS}
            border={{ px: BORDER, color: rgbaNow("primary", BORDER_ALPHA * opacity) }}
          />
        ) : null}
        <Layers layers={["top", "overlay"]} />
        <LayerPopups />
      </>
    );
  }

  return { update, compose };
}

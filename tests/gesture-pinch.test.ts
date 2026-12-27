import assert from "node:assert/strict";
import { test } from "node:test";
import {
  createCompositorEventController,
  type ConsumableGesturePinchEvent,
  type GesturePinchEvent,
} from "../packages/shoji_wm/src/events";

const pinch = (fingers: number): GesturePinchEvent => ({
  phase: "begin",
  fingers,
  scale: 1,
  rotation: 0,
  deltaX: 0,
  deltaY: 0,
  timestamp: 1,
});

test("a pinch is consumed only when a listener says so", () => {
  const events = createCompositorEventController();
  assert.deepEqual(events.emitGesturePinch(pinch(4)), { invoked: false, consumed: false });

  const seen: number[] = [];
  events.onGesturePinch((event) => {
    if (event.fingers === 4) event.consume();
  });
  // A listener that does not consume takes nothing back, and still runs.
  events.onGesturePinch((event) => {
    seen.push(event.fingers);
  });
  assert.deepEqual(events.emitGesturePinch(pinch(4)), { invoked: true, consumed: true });
  assert.deepEqual(events.emitGesturePinch(pinch(2)), { invoked: true, consumed: false });
  assert.deepEqual(seen, [4, 2]);
});

test("consuming after the listener returned does nothing", () => {
  const events = createCompositorEventController();
  let kept: ConsumableGesturePinchEvent | undefined;
  events.onGesturePinch((event) => {
    kept ??= event;
  });
  assert.equal(events.emitGesturePinch(pinch(4)).consumed, false);
  kept!.consume();
  assert.equal(events.emitGesturePinch(pinch(4)).consumed, false);
});

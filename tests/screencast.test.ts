import assert from "node:assert/strict";
import { test } from "node:test";
import { COMPOSITOR } from "../packages/shoji_wm/src/index";
import { createCompositorEventController } from "../packages/shoji_wm/src/events";

const events = createCompositorEventController();

test("a config that says nothing still replaces what the last one set", () => {
  assert.equal(COMPOSITOR.portal.screencast.maxFps, "auto");
  assert.equal(events.takePendingEventConfig()?.screencastMaxFps, "auto");
  assert.equal(events.takePendingEventConfig(), undefined);
});

test("maxFps reaches the compositor when it is assigned", () => {
  COMPOSITOR.portal.screencast = { maxFps: "max" };
  assert.equal(COMPOSITOR.portal.screencast.maxFps, "max");
  const config = events.takePendingEventConfig();
  assert.equal(config?.screencastMaxFps, "max");
  assert.equal(config?.sourcePick, false);

  COMPOSITOR.portal.screencast = {};
  assert.equal(events.takePendingEventConfig()?.screencastMaxFps, "auto");
});

test("an unknown maxFps throws and keeps the last value", () => {
  COMPOSITOR.portal.screencast = { maxFps: "max" };
  events.takePendingEventConfig();
  assert.throws(() => {
    COMPOSITOR.portal.screencast = { maxFps: 60 as never };
  }, TypeError);
  assert.equal(COMPOSITOR.portal.screencast.maxFps, "max");
  assert.equal(events.takePendingEventConfig(), undefined);
});

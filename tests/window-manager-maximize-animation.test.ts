import assert from "node:assert/strict";
import { test } from "node:test";
import { COMPOSITOR, type WaylandWindow } from "../packages/shoji_wm/src/index";
import { updateOutputState } from "../packages/shoji_wm/src/output";
import { createReactiveWindow } from "../packages/shoji_wm/src/reactive-window";
import type {
  OutputStateSnapshot,
  WaylandWindowActions,
  WaylandWindowSnapshot,
} from "../packages/shoji_wm/src/types";
import {
  HybridWindowManager,
  WINDOW_STATE_RECT,
} from "../packages/config/src/window-manager";

// A layer surface opening or closing (a bar's popup, an OSD, a tooltip)
// re-applies the usable-area layout. A floating window on its way to its
// maximized rect must keep animating there when the usable area is the same.

const TITLEBAR = 30;

const OUTPUT: OutputStateSnapshot = {
  name: "DP-1",
  enabled: true,
  resolution: { width: 1600, height: 1000, refreshRate: 60 },
  position: { x: 0, y: 0 },
  scale: 1,
  availableModes: [],
  hdrSupported: false,
  vrrSupported: false,
};

let wm: HybridWindowManager;
COMPOSITOR.event.onOutputChange((event) => wm.onOutputChange(event));

/** Rect animation calls on the window, in order. */
let calls: string[] = [];

function start() {
  wm = new HybridWindowManager((window) => ({
    x: 0,
    y: 0,
    width: window.position.width,
    height: window.position.height + TITLEBAR,
  }));
  updateOutputState({});
  updateOutputState({ "DP-1": OUTPUT });
}

function openFloatingWindow(): WaylandWindow {
  const area = { x: 300, y: 200, width: 700, height: 500 };
  const actions = new Proxy(
    {
      scheduleAnimation: (animation: { channel: string }) =>
        void calls.push(`schedule ${animation.channel}`),
      cancelAnimation: (channel: string) => void calls.push(`cancel ${channel}`),
    } as unknown as Partial<WaylandWindowActions>,
    { get: (target, key) => Reflect.get(target, key) ?? (() => {}) },
  ) as WaylandWindowActions;
  const snapshot = {
    id: "window-1",
    title: "",
    position: area,
    rect: area,
    isFocused: true,
    isFloating: true,
    isMaximized: false,
    isFullscreen: false,
    isXwayland: false,
    decoration: {},
    sizeConstraints: { min: { width: 100, height: 100 } },
    isResizable: true,
    isTransient: false,
    interaction: {},
  } as unknown as WaylandWindowSnapshot;
  const { window } = createReactiveWindow(snapshot, actions);
  wm.onOpen(window);
  wm.onInitialConfigure(window);
  wm.onFirstCommit(window);
  return window;
}

function maximize(window: WaylandWindow, maximized: boolean) {
  wm.onWindowMaximizeRequest({ window, maximized } as Parameters<
    HybridWindowManager["onWindowMaximizeRequest"]
  >[0]);
}

test("a layer opening while a floating window maximizes keeps the animation", () => {
  start();
  const window = openFloatingWindow();
  calls = [];
  maximize(window, true);
  const target = { ...window.state[WINDOW_STATE_RECT]() };
  assert.deepEqual(calls, ["schedule rect:rect"]);

  wm.refreshUsableAreaLayouts();

  assert.deepEqual(calls, ["schedule rect:rect"], "the maximize animation was cut short");
  assert.deepEqual({ ...window.state[WINDOW_STATE_RECT]() }, target);
});

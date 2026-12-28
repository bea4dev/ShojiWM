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
  WINDOW_STATE_MAXIMIZED,
  WINDOW_STATE_RECT,
  WINDOW_STATE_WORKSPACE_VISIBLE,
} from "../packages/config/src/window-manager";

// The default config's window manager, given output changes the way the
// compositor gives them: windows of an output that goes away move to one that
// stays, and what is computed from the output's size has to follow.

const TITLEBAR = 30;

function output(
  name: string,
  width: number,
  height: number,
  scale: number,
  x: number,
  enabled = true,
): OutputStateSnapshot {
  return {
    name,
    enabled,
    resolution: { width, height, refreshRate: 60 },
    position: { x, y: 0 },
    scale,
    availableModes: [],
    hdrSupported: false,
    vrrSupported: false,
  };
}

/** 1536x960 logical. */
const internal = (enabled = true) => output("eDP-1", 1920, 1200, 1.25, 0, enabled);
/** 2560x1440 logical, right of the internal panel. */
const external = (enabled = true) => output("HDMI-A-1", 3840, 2160, 1.5, 1536, enabled);

let wm: HybridWindowManager;
COMPOSITOR.event.onOutputChange((event) => wm.onOutputChange(event));

function setOutputs(...outputs: OutputStateSnapshot[]) {
  updateOutputState(Object.fromEntries(outputs.map((entry) => [entry.name, entry])));
}

/** A fresh window manager with the pointer on the external monitor. */
function start(options: { tiled: boolean }) {
  wm = new HybridWindowManager((window) => ({
    x: 0,
    y: 0,
    width: window.position.width,
    height: window.position.height + TITLEBAR,
  }));
  setOutputs();
  setOutputs(internal(), external());
  wm.onPointerMove({
    position: { x: 2000, y: 500 },
    outputName: "HDMI-A-1",
    target: { kind: "none" },
  } as Parameters<HybridWindowManager["onPointerMove"]>[0]);
  if (options.tiled) {
    wm.toggleCurrentWorkspaceTiling();
  }
}

let nextId = 0;

function openWindow(): WaylandWindow {
  nextId += 1;
  const area = { x: 0, y: 0, width: 1200, height: 800 };
  const request = (key: "maximized" | "fullscreen", value: boolean) => () => {
    const event = { window, [key]: value, source: "api", timestamp: 0 };
    if (key === "maximized") {
      wm.onWindowMaximizeRequest(event as never);
    } else {
      wm.onWindowFullscreenRequest(event as never);
    }
  };
  const actions = new Proxy(
    {
      maximize: request("maximized", true),
      unmaximize: request("maximized", false),
      fullscreen: request("fullscreen", true),
      unfullscreen: request("fullscreen", false),
    } as Partial<WaylandWindowActions>,
    { get: (target, key) => Reflect.get(target, key) ?? (() => {}) },
  ) as WaylandWindowActions;
  const window: WaylandWindow = createReactiveWindow(
    {
      id: `window-${nextId}`,
      title: "",
      position: area,
      rect: area,
      isFocused: false,
      isFloating: true,
      isMaximized: false,
      isFullscreen: false,
      isXwayland: false,
      decoration: {},
      sizeConstraints: { min: { width: 100, height: 100 } },
      isResizable: true,
      isTransient: false,
      interaction: {},
    } as unknown as WaylandWindowSnapshot,
    actions,
  ).window;
  wm.onOpen(window);
  wm.onInitialConfigure(window);
  wm.onFirstCommit(window);
  return window;
}

const rectOf = (window: WaylandWindow) => ({ ...window.state[WINDOW_STATE_RECT]() });

function assertOnInternal(window: WaylandWindow) {
  const { x, y } = rectOf(window);
  assert.ok(
    x >= 0 && x < 1536 && y >= 0 && y < 960,
    `the window is off the internal panel, at ${x},${y}`,
  );
}

const MAXIMIZED_ON_INTERNAL = { x: 8, y: 8, width: 1520, height: 944 };

// Unplugged, the output is gone from the state; switched off by the display
// config, it stays there with its last mode and `enabled: false`.
const REMOVALS = {
  unplugged: () => setOutputs(internal()),
  disabled: () => setOutputs(internal(), external(false)),
};

for (const [how, remove] of Object.entries(REMOVALS)) {
  for (const tiled of [false, true]) {
    const label = `${tiled ? "tiled" : "floating"}, monitor ${how}`;

    test(`a maximized window fits the monitor it moves to (${label})`, () => {
      start({ tiled });
      const window = openWindow();
      window.maximize();
      assert.equal(rectOf(window).width, 2544);
      remove();
      assert.deepEqual(rectOf(window), MAXIMIZED_ON_INTERNAL);
      // A bar mapping on the internal panel lays maximized windows out again.
      wm.refreshUsableAreaLayouts();
      assert.deepEqual(rectOf(window), MAXIMIZED_ON_INTERNAL);
    });

    test(`a moved window maximizes to the monitor it moved to (${label})`, () => {
      start({ tiled });
      const window = openWindow();
      remove();
      window.maximize();
      wm.refreshUsableAreaLayouts();
      assert.deepEqual(rectOf(window), MAXIMIZED_ON_INTERNAL);
    });
  }

  test(`a maximized window that moved is restored on screen (monitor ${how})`, () => {
    start({ tiled: false });
    const window = openWindow();
    window.maximize();
    remove();
    window.unmaximize();
    assert.equal(window.state[WINDOW_STATE_MAXIMIZED](), false);
    assert.equal(rectOf(window).width, 1200);
    assertOnInternal(window);
  });

  test(`a fullscreen window that moved is restored on screen (monitor ${how})`, () => {
    start({ tiled: false });
    const window = openWindow();
    window.fullscreen();
    remove();
    assert.deepEqual(rectOf(window), { x: 0, y: 0, width: 1536, height: 960 });
    window.unfullscreen();
    assert.equal(rectOf(window).width, 1200);
    assertOnInternal(window);
  });

  test(`tiles that moved float on screen (monitor ${how})`, () => {
    start({ tiled: true });
    const window = openWindow();
    remove();
    wm.toggleCurrentWorkspaceTiling();
    assertOnInternal(window);
  });
}

test("a maximized window that moved stays put when the monitor comes back", () => {
  start({ tiled: false });
  const window = openWindow();
  window.maximize();
  setOutputs(internal());
  setOutputs(internal(), external());
  wm.refreshUsableAreaLayouts();
  assert.deepEqual(rectOf(window), MAXIMIZED_ON_INTERNAL);
});

test("a maximized window survives a moment without any enabled output", () => {
  start({ tiled: false });
  const window = openWindow();
  window.maximize();
  // Docked with the panel off, then undocked: the panel is enabled again only
  // once the display config has been evaluated for the new outputs.
  setOutputs(internal(false), external());
  setOutputs(internal(false));
  wm.refreshUsableAreaLayouts();
  setOutputs(internal());
  assert.deepEqual(rectOf(window), MAXIMIZED_ON_INTERNAL);

  setOutputs();
  wm.refreshUsableAreaLayouts();
  setOutputs(internal());
  assert.deepEqual(rectOf(window), MAXIMIZED_ON_INTERNAL);
});

// While no output is on, a window still opens but has nothing to be placed on.
for (const [which, back, area] of [
  ["the same", external, { x: 1536, width: 2560, height: 1440 }],
  ["another", internal, { x: 0, width: 1536, height: 960 }],
] as const) {
  const startWithout = (options: { tiled: boolean }) => {
    start(options);
    const before = openWindow();
    setOutputs(external());
    setOutputs();
    wm.refreshUsableAreaLayouts();
    return before;
  };
  const centered = {
    x: area.x + (area.width - 1200) / 2,
    y: (area.height - 830) / 2,
    width: 1200,
    height: 830,
  };

  test(`a window opened without outputs is centered when ${which} monitor comes`, () => {
    startWithout({ tiled: false }).minimize();
    const window = openWindow();
    setOutputs(back());
    const { x, y, width, height } = rectOf(window);
    assert.deepEqual({ width, height }, { width: 1200, height: 830 });
    assert.ok(x >= centered.x && x < centered.x + 100, `x is ${x}`);
    assert.ok(y >= centered.y && y < centered.y + 100, `y is ${y}`);
    // It is placed once, not on every later layout.
    const moved = { x: area.x + 20, y: 20, width: 1200, height: 830 };
    window.state[WINDOW_STATE_RECT].set(moved);
    wm.refreshUsableAreaLayouts();
    assert.deepEqual(rectOf(window), moved);
  });

  test(`a window opened without outputs gets its tile when ${which} monitor comes`, () => {
    const before = startWithout({ tiled: true });
    const window = openWindow();
    const last = openWindow();
    setOutputs(back());
    const rects = [before, window, last].map(rectOf);
    for (const rect of rects) {
      assert.deepEqual([rect.y, rect.width, rect.height], [12, 1200, area.height - 24]);
    }
    assert.ok(rects[0].x + 1200 <= rects[1].x && rects[1].x + 1200 <= rects[2].x);
    assert.ok(rects[2].x >= area.x && rects[2].x + 1200 <= area.x + area.width);
  });

  test(`a window maximized without outputs fills ${which} monitor when it comes`, () => {
    startWithout({ tiled: false });
    const window = openWindow();
    window.maximize();
    setOutputs(back());
    assert.deepEqual(rectOf(window), {
      x: area.x + 8,
      y: 8,
      width: area.width - 16,
      height: area.height - 16,
    });
    window.unmaximize();
    const { x, y, width } = rectOf(window);
    assert.equal(width, 1200);
    assert.ok(x >= centered.x && y >= centered.y, `restored to ${x},${y}`);
  });
}

test("a window opened without outputs joins the workspace in use", () => {
  start({ tiled: false });
  openWindow();
  wm.switchWorkspaceTo("HDMI-A-1", 2);
  setOutputs(external());
  setOutputs();
  const window = openWindow();
  setOutputs(external());
  assert.equal(window.state[WINDOW_STATE_WORKSPACE_VISIBLE](), true);
});

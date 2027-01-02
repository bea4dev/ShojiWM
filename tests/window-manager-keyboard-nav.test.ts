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
  type TilePan,
  WINDOW_STATE_RECT,
} from "../packages/config/src/window-manager";

// The default config's tiling keys: Super+arrows stay on the monitor, Ctrl
// breaks through the end of the row to the monitor beside it (as the outputs
// are placed), Shift carries the window; keyboard focus takes the cursor along.

const TITLEBAR = 30;

function output(
  name: string,
  width: number,
  height: number,
  x: number,
  y = 0,
): OutputStateSnapshot {
  return {
    name,
    enabled: true,
    resolution: { width, height, refreshRate: 60 },
    position: { x, y },
    scale: 1,
    availableModes: [],
    hdrSupported: false,
    vrrSupported: false,
  };
}

let wm: HybridWindowManager;
COMPOSITOR.event.onOutputChange((event) => wm.onOutputChange(event));

const warps: { x: number; y: number }[] = [];
(globalThis as Record<string, unknown>).__SHOJI_CURSOR_SET_POSITION__ = (
  target: { x: number; y: number },
) => void warps.push(target);

interface Handle {
  snapshot: WaylandWindowSnapshot;
  update(snapshot: WaylandWindowSnapshot): void;
  window: WaylandWindow;
}
let handles = new Map<string, Handle>();

/** Focus as the compositor reports it: the old window loses it, then the new one gets it. */
function setFocus(id: string) {
  for (const focused of [false, true]) {
    for (const [windowId, handle] of handles) {
      if ((windowId === id) !== focused || handle.snapshot.isFocused === focused) {
        continue;
      }
      handle.snapshot = { ...handle.snapshot, isFocused: focused };
      handle.update(handle.snapshot);
      wm.onFocus(handle.window, focused);
    }
  }
}

/** The focused window lets the keyboard go, to no other window. */
function unfocus(id: string) {
  const handle = handles.get(id);
  if (!handle?.snapshot.isFocused) {
    return;
  }
  handle.snapshot = { ...handle.snapshot, isFocused: false };
  handle.update(handle.snapshot);
  wm.onFocus(handle.window, false);
}

function focused(): string | undefined {
  return [...handles.values()].find((handle) => handle.snapshot.isFocused)?.window.id;
}

function pointerTo(x: number, y: number, outputName: string, windowId?: string) {
  wm.onPointerMove({
    position: { x, y },
    outputName,
    target: windowId ? { kind: "window", windowId } : { kind: "none" },
  } as Parameters<HybridWindowManager["onPointerMove"]>[0]);
}

function start(...outputs: OutputStateSnapshot[]) {
  wm = new HybridWindowManager((window) => ({
    x: 0,
    y: 0,
    width: window.position.width,
    height: window.position.height + TITLEBAR,
  }));
  handles = new Map();
  warps.length = 0;
  updateOutputState({});
  updateOutputState(Object.fromEntries(outputs.map((entry) => [entry.name, entry])));
}

let nextId = 0;

function openWindow(
  width = 900,
  isResizable = true,
  sizeConstraints: object = { min: { width: 100, height: 100 } },
): WaylandWindow {
  nextId += 1;
  const id = `window-${nextId}`;
  const area = { x: 0, y: 0, width, height: 600 };
  const actions = new Proxy(
    {
      focus: () => setFocus(id),
      unfocus: () => unfocus(id),
    } as Partial<WaylandWindowActions>,
    { get: (target, key) => Reflect.get(target, key) ?? (() => {}) },
  ) as WaylandWindowActions;
  const snapshot = {
    id,
    title: "",
    position: area,
    rect: area,
    isFocused: false,
    isFloating: true,
    isMaximized: false,
    isFullscreen: false,
    isXwayland: false,
    decoration: {},
    sizeConstraints,
    isResizable,
    isTransient: false,
    interaction: {},
  } as unknown as WaylandWindowSnapshot;
  const handle = createReactiveWindow(snapshot, actions);
  handles.set(id, { snapshot, update: handle.update, window: handle.window });
  wm.onOpen(handle.window);
  wm.onInitialConfigure(handle.window);
  wm.onFirstCommit(handle.window);
  setFocus(id);
  return handle.window;
}

const rectOf = (window: WaylandWindow) => ({ ...window.state[WINDOW_STATE_RECT]() });

function centerOf(window: WaylandWindow) {
  const rect = rectOf(window);
  return { x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 };
}

const LEFT = () => output("DP-1", 1600, 1000, 0);
const RIGHT = () => output("DP-2", 1600, 1000, 1600);

/** Two tiles on each of two monitors side by side; focus on the left one's last tile. */
function twoMonitors() {
  start(LEFT(), RIGHT());
  pointerTo(2400, 500, "DP-2");
  wm.toggleCurrentWorkspaceTiling();
  const c = openWindow();
  const d = openWindow();
  pointerTo(800, 500, "DP-1");
  wm.toggleCurrentWorkspaceTiling();
  const a = openWindow();
  const b = openWindow();
  warps.length = 0;
  return { a, b, c, d };
}

test("Super+Right stops at the end of the row", () => {
  const { b } = twoMonitors();
  wm.focusTile(1);
  assert.equal(focused(), b.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-1");
});

test("Super+Ctrl+Right breaks through to the monitor on the right, its first tile", () => {
  const { b, c } = twoMonitors();
  wm.focusTileOrMonitor(1);
  assert.equal(focused(), c.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-2");
  assert.deepEqual(warps.at(-1), centerOf(c));
  // And back: the right monitor's first tile is the end of its row.
  wm.focusTileOrMonitor(-1);
  assert.equal(focused(), b.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-1");
});

test("Super+Ctrl+Left inside the row moves along it like Super+Left", () => {
  const { a } = twoMonitors();
  wm.focusTileOrMonitor(-1);
  assert.equal(focused(), a.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-1");
});

test("Super+Ctrl+Shift+Right carries the last tile to the first slot on the right", () => {
  const { b, c } = twoMonitors();
  wm.moveFocusedTileOrMonitor(1);
  assert.equal(focused(), b.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-2");
  const moved = rectOf(b);
  assert.ok(moved.x >= 1600 && moved.x < rectOf(c).x, `${moved.x} vs ${rectOf(c).x}`);
});

test("Super+Shift+Right at the end of the row stays", () => {
  const { b } = twoMonitors();
  const before = rectOf(b);
  wm.moveFocusedTile(1);
  assert.deepEqual(rectOf(b), before);
  assert.equal(wm.getCurrentMonitorName(), "DP-1");
});

test("a monitor above is not the one on the right", () => {
  start(output("DP-1", 1600, 1000, 0, 0), output("DP-2", 1600, 1000, 200, -1000));
  pointerTo(800, 500, "DP-1");
  wm.toggleCurrentWorkspaceTiling();
  const a = openWindow();
  wm.focusTileOrMonitor(1);
  assert.equal(focused(), a.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-1");
});

test("of two monitors on the right, the one level with the cursor", () => {
  start(
    output("DP-1", 1600, 2000, 0, 0),
    output("DP-2", 1600, 1000, 1600, 0),
    output("DP-3", 1600, 1000, 1600, 1000),
  );
  pointerTo(800, 1500, "DP-1");
  wm.focusTileOrMonitor(1);
  assert.equal(wm.getCurrentMonitorName(), "DP-3");
});

test("an empty monitor takes the cursor alone", () => {
  start(LEFT(), RIGHT());
  pointerTo(800, 500, "DP-1");
  wm.toggleCurrentWorkspaceTiling();
  const a = openWindow();
  warps.length = 0;
  wm.focusTileOrMonitor(1);
  assert.equal(focused(), a.id);
  assert.equal(wm.getCurrentMonitorName(), "DP-2");
  assert.deepEqual(warps.at(-1), { x: 2400, y: 500 });
});

test("the cursor goes to the window focus lands on, and stays when already over it", () => {
  const { a, b } = twoMonitors();
  pointerTo(centerOf(b).x, centerOf(b).y, "DP-1", b.id);
  wm.focusTile(-1);
  assert.equal(focused(), a.id);
  // `a` may stick out of the screen: the middle of its part on screen.
  const rect = rectOf(a);
  const left = Math.max(rect.x, 0);
  const right = Math.min(rect.x + rect.width, 1600);
  assert.deepEqual(warps.at(-1), { x: (left + right) / 2, y: rect.y + rect.height / 2 });
  const count = warps.length;
  pointerTo(warps.at(-1)!.x, warps.at(-1)!.y, "DP-1", a.id);
  wm.focusTile(-1);
  assert.equal(warps.length, count);
});

test("while the tiles slide, the pointer does not take focus", () => {
  const { a, b } = twoMonitors();
  wm.focusTile(-1);
  assert.equal(focused(), a.id);
  pointerTo(centerOf(b).x, centerOf(b).y, "DP-1", b.id);
  assert.equal(focused(), a.id);
});

test("with the warp off the cursor stays", () => {
  const { a } = twoMonitors();
  wm.warpCursorOnKeyboardFocus = false;
  wm.focusTile(-1);
  assert.equal(focused(), a.id);
  assert.equal(warps.length, 0);
});

// Switching workspaces: the keyboard goes to a window shown on the new one, or
// to none — a hidden window would keep the user's keys and its pointer lock.

const ONE = () => output("DP-1", 1600, 1000, 0);

for (const tiled of [true, false]) {
  test(`${tiled ? "tiled" : "floating"}: an empty workspace takes the keyboard from the window left behind`, () => {
    start(ONE());
    pointerTo(800, 500, "DP-1");
    if (tiled) {
      wm.toggleCurrentWorkspaceTiling();
    }
    const a = openWindow();
    wm.switchWorkspaceTo("DP-1", 2);
    assert.equal(focused(), undefined);
    wm.switchWorkspaceTo("DP-1", 1);
    assert.equal(focused(), a.id);
  });
}

test("a tiled workspace holding only a floating window focuses it", () => {
  start(ONE());
  pointerTo(800, 500, "DP-1");
  wm.switchWorkspaceTo("DP-1", 2);
  wm.toggleCurrentWorkspaceTiling();
  const dialog = openWindow(400, false);
  wm.switchWorkspaceTo("DP-1", 1);
  openWindow();
  wm.switchWorkspaceTo("DP-1", 2);
  assert.equal(focused(), dialog.id);
});

test("a minimized active window does not get the keyboard back", () => {
  start(ONE());
  pointerTo(800, 500, "DP-1");
  wm.switchWorkspaceTo("DP-1", 2);
  const minimized = openWindow();
  wm.onWindowMinimizeRequest({
    window: minimized,
    minimized: true,
    source: "api",
  } as Parameters<HybridWindowManager["onWindowMinimizeRequest"]>[0]);
  wm.switchWorkspaceTo("DP-1", 1);
  const a = openWindow();
  wm.switchWorkspaceTo("DP-1", 2);
  assert.equal(focused(), undefined);
  wm.switchWorkspaceTo("DP-1", 1);
  assert.equal(focused(), a.id);
});

// Where going to a tile puts it, and the key that halves the screen. The
// screen is 1600 wide: tiles go from 12 to 1588, two halves are 782 each.

const HALF = 782;
const [AT_LEFT, AT_RIGHT] = [12, 12 + HALF + 12];

function row(count: number, ...constraints: object[]) {
  start(ONE());
  pointerTo(800, 500, "DP-1");
  wm.toggleCurrentWorkspaceTiling();
  const windows = Array.from({ length: count }, (_, index) =>
    openWindow(900, true, constraints[index]),
  );
  for (const window of windows) {
    resize(window, HALF);
  }
  return windows;
}

const place = (window: WaylandWindow) => [rectOf(window).x, rectOf(window).width];
const goTo = (window: WaylandWindow, pan: TilePan) =>
  wm.activateWindowById(window.id, { instant: true, pan });

/** As the edge of a window dragged to this width leaves it. */
function resize(window: WaylandWindow, width: number) {
  for (const phase of ["start", "end"]) {
    wm.onWindowResize({
      window,
      phase,
      currentRect: { ...rectOf(window), width },
    } as unknown as Parameters<HybridWindowManager["onWindowResize"]>[0]);
  }
}

test("a click puts a tile where the clicked spot is closest to the middle", () => {
  const [a, b, c, d] = row(4);
  // Either side of the gap between b and c shows both.
  goTo(b, { clickedAt: 0.9 });
  assert.deepEqual([place(b)[0], place(c)[0]], [AT_LEFT, AT_RIGHT]);
  goTo(a, { clickedAt: 0.1 });
  goTo(c, { clickedAt: 0.1 });
  assert.deepEqual([place(b)[0], place(c)[0]], [AT_LEFT, AT_RIGHT]);
  // Also when it is whole in view already.
  goTo(c, { clickedAt: 0.9 });
  assert.deepEqual([place(c)[0], place(d)[0]], [AT_LEFT, AT_RIGHT]);
  // The ends of the row stay at the ends of the screen.
  goTo(d, { clickedAt: 0.9 });
  assert.equal(place(d)[0], AT_RIGHT);
  goTo(a, { clickedAt: 0.1 });
  assert.equal(place(a)[0], AT_LEFT);
});

test("without a click a tile goes beside a neighbor it fits with, the shorter way", () => {
  const [a, b, c, d] = row(4);
  goTo(a, "beside");
  goTo(c, "beside");
  assert.deepEqual([place(b)[0], place(c)[0]], [AT_LEFT, AT_RIGHT]);
  goTo(d, "beside");
  goTo(b, "beside");
  assert.deepEqual([place(b)[0], place(c)[0]], [AT_LEFT, AT_RIGHT]);
  // Next to c it no longer fits; from the right that is the shorter way.
  resize(c, 1200);
  goTo(d, "beside");
  goTo(b, "beside");
  assert.deepEqual([place(a)[0], place(b)[0]], [AT_LEFT, AT_RIGHT]);
});

test("the cursor goes along to a tile that ends up elsewhere", () => {
  const [, b, c] = row(4);
  // Between two halves.
  pointerTo(800, 500, "DP-1");
  warps.length = 0;
  goTo(c, "beside");
  assert.deepEqual(warps.at(-1), centerOf(c));
  warps.length = 0;
  goTo(b, { clickedAt: 0.1 });
  assert.deepEqual(warps.at(-1), centerOf(b));
  // The dock's jumps leave it alone.
  warps.length = 0;
  goTo(c, "center");
  assert.equal(warps.length, 0);
});

test("a tile picked with the pointer leaves the cursor where it is, and keeps the keyboard", () => {
  const later: (() => void)[] = [];
  const { setTimeout } = globalThis;
  globalThis.setTimeout = ((run: () => void) => later.push(run)) as never;
  const [a, b, c] = row(4);
  const pick = (window: WaylandWindow, pan: TilePan) => {
    warps.length = 0;
    wm.activateWindowById(window.id, { instant: true, pan, leaveCursor: true });
    // Nor is it put down again later, as after a warp: nobody moved it.
    later.splice(0).forEach((run) => run());
    assert.deepEqual(warps, []);
  };
  // b comes in at the left, and the cursor is over c, at the right.
  pointerTo(1200, 500, "DP-1", c.id);
  pick(b, { clickedAt: 0.9 });
  assert.deepEqual([place(b)[0], place(c)[0]], [AT_LEFT, AT_RIGHT]);
  pointerTo(1210, 500, "DP-1", c.id);
  pointerTo(1300, 500, "DP-1", c.id);
  assert.equal(focused(), b.id);
  // Once it has left c, focus follows it as ever.
  pointerTo(800, 500, "DP-1");
  pointerTo(1200, 500, "DP-1", c.id);
  assert.equal(focused(), c.id);
  // Over the picked one: from there on, too.
  pick(b, "beside");
  pointerTo(400, 500, "DP-1", b.id);
  pointerTo(1200, 500, "DP-1", c.id);
  assert.equal(focused(), c.id);
  // And when the keyboard went elsewhere by itself.
  pick(b, { clickedAt: 0.9 });
  pointerTo(1200, 500, "DP-1", c.id);
  setFocus(a.id);
  pointerTo(1210, 500, "DP-1", c.id);
  assert.equal(focused(), c.id);
  globalThis.setTimeout = setTimeout;
});

test("Super+H halves the screen between the two tiles nearest its middle", () => {
  const [a, b, c, d] = row(4);
  for (const window of [a, b, c, d]) {
    resize(window, 385);
  }
  goTo(a, "beside");
  wm.halveMiddleTiles();
  assert.deepEqual([place(b), place(c)], [[AT_LEFT, HALF], [AT_RIGHT, HALF]]);
  // a went out of the screen: the keyboard goes to the one beside it.
  assert.equal(focused(), b.id);
});

test("Super+H: of two as far from the middle, the focused one", () => {
  const [a, b, c] = row(3);
  for (const window of [a, b, c]) {
    resize(window, 517);
  }
  goTo(c, "beside");
  wm.halveMiddleTiles();
  assert.deepEqual([place(b), place(c)], [[AT_LEFT, HALF], [AT_RIGHT, HALF]]);
  assert.equal(focused(), c.id);
});

test("Super+H keeps to what the clients allow", () => {
  const tall = { height: 100 };
  const [a, b] = row(2, { min: { width: 1000, ...tall } });
  wm.halveMiddleTiles();
  assert.deepEqual([place(a), place(b)], [[AT_LEFT, 1000], [1024, 564]]);
  const [c, d] = row(2, {}, { max: { width: 400, height: 2000 } });
  wm.halveMiddleTiles();
  assert.deepEqual([place(c), place(d)], [[AT_LEFT, 1164], [1188, 400]]);
  // Too wide together: the focused one is whole in view.
  const [, f] = row(2, { min: { width: 1000, ...tall } }, { min: { width: 900, ...tall } });
  wm.halveMiddleTiles();
  assert.deepEqual(place(f), [688, 900]);
});

test("Super+H gives a tile alone on screen half of it", () => {
  const maximize = (window: WaylandWindow) =>
    wm.onWindowMaximizeRequest({
      window,
      maximized: true,
    } as Parameters<HybridWindowManager["onWindowMaximizeRequest"]>[0]);
  const [only] = row(1);
  maximize(only);
  assert.ok(rectOf(only).width > 1500);
  wm.halveMiddleTiles();
  assert.deepEqual(place(only), [AT_LEFT, HALF]);
  // Beside the neighbor that fits, out of sight until then.
  const [a, b, c] = row(3);
  resize(c, 1200);
  maximize(b);
  wm.halveMiddleTiles();
  assert.deepEqual([place(a), place(b)], [[AT_LEFT, HALF], [AT_RIGHT, HALF]]);
  assert.equal(focused(), b.id);
});

test("Super+H leaves a floating workspace alone", () => {
  const [a, b] = row(2);
  wm.toggleCurrentWorkspaceTiling();
  const before = [place(a), place(b)];
  wm.halveMiddleTiles();
  assert.deepEqual([place(a), place(b)], before);
});

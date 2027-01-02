import assert from "node:assert/strict";
import { test } from "node:test";
import {
  COMPOSITOR,
  serializeOutputComposition,
  type WaylandWindow,
} from "../packages/shoji_wm/src/index";
import { dispatchInputGrabEvent } from "../packages/shoji_wm/src/input-grab";
import { updateOutputState } from "../packages/shoji_wm/src/output";
import { createReactiveWindow } from "../packages/shoji_wm/src/reactive-window";
import { installSchedulerBridge, type PollHandle } from "../packages/shoji_wm/src/scheduler";
import type {
  WaylandWindowActions,
  WaylandWindowSnapshot,
} from "../packages/shoji_wm/src/types";
import { spring, SpringValue } from "../packages/config/src/md3e/motion";
import { createOverview } from "../packages/config/src/overview";
import {
  HybridWindowManager,
  WINDOW_STATE_MINIMIZED,
  WINDOW_STATE_RECT,
  WINDOW_STATE_WORKSPACE_OFFSET_Y,
} from "../packages/config/src/window-manager";

// ---- A compositor that only has a clock, an input grab and windows.

const OUTPUT = "eDP-1";
const [WIDTH, HEIGHT] = [1920, 1080];
/** How far the overview zooms out. */
const ZOOM = 0.2;

type Poll = { run: (handle: PollHandle) => void; cancelled: boolean };
let polls: Poll[] = [];
let now = 1000;
const register = (_ms: number, callback: (handle: PollHandle) => void) => {
  const poll: Poll = { run: callback, cancelled: false };
  polls.push(poll);
  return handleOf(poll);
};
const handleOf = (poll: Poll) =>
  ({
    cancel: () => {
      poll.cancelled = true;
    },
    get cancelled() {
      return poll.cancelled;
    },
    get nowMs() {
      return now;
    },
  }) as PollHandle;
installSchedulerBridge({
  registerPoll: register,
  registerOutputPollGroup: () => handleOf({ run: () => {}, cancelled: false }),
} as Parameters<typeof installSchedulerBridge>[0]);

let grab = 0;
(globalThis as { __SHOJI_INPUT_GRAB__?: unknown }).__SHOJI_INPUT_GRAB__ = (
  id: number,
  active: boolean,
) => {
  grab = active ? id : 0;
};

function frames(ms: number) {
  for (const end = now + ms; now < end; ) {
    now += 1000 / 120;
    for (const poll of polls.filter((poll) => !poll.cancelled)) {
      poll.run(handleOf(poll));
    }
    polls = polls.filter((poll) => !poll.cancelled);
  }
}

const modifiers = { super: false, alt: false, ctrl: false, shift: false };
const send = (event: object) =>
  dispatchInputGrabEvent(grab, { modifiers, timestamp: now, ...event } as never);
function press(key: string, held = {}) {
  send({ kind: "key", key, keycode: 0, state: "pressed", modifiers: { ...modifiers, ...held } });
  send({ kind: "key", key, keycode: 0, state: "released" });
}
const swipe = (phase: string, fingers: number, totalY = 0, velocityY = 0) => ({
  phase,
  fingers,
  deltaX: 0,
  deltaY: 0,
  totalX: 0,
  totalY,
  velocityX: 0,
  velocityY,
  outputName: OUTPUT,
  timestamp: now,
});

// ---- The desktop: two windows on workspace 1, two on 2, one on 3.

let nextId = 0;
const focused = new Set<string>();

const DESKTOP: [workspace: number, x: number][] = [[1, 100], [1, 1000], [2, 100], [2, 1000], [3, 900]];

function setup(placed = DESKTOP) {
  polls = [];
  updateOutputState({});
  updateOutputState({
    [OUTPUT]: {
      name: OUTPUT,
      enabled: true,
      resolution: { width: WIDTH, height: HEIGHT, refreshRate: 120 },
      position: { x: 0, y: 0 },
      scale: 1,
      availableModes: [],
      hdrSupported: false,
      vrrSupported: false,
    },
  });
  const wm = new HybridWindowManager((window) => window.position);
  focused.clear();
  const open = (index: number, x: number): WaylandWindow => {
    wm.switchWorkspaceTo(OUTPUT, index, { instant: true });
    const id = `window-${++nextId}`;
    const area = { x: 0, y: 0, width: 600, height: 500 };
    const window = createReactiveWindow(
      {
        id,
        title: "",
        position: area,
        rect: area,
        isFocused: false,
        decoration: {},
        sizeConstraints: { min: { width: 100, height: 100 } },
        isResizable: true,
        interaction: {},
      } as unknown as WaylandWindowSnapshot,
      new Proxy(
        { focus: () => void focused.add(id) },
        { get: (target, key) => Reflect.get(target, key) ?? (() => {}) },
      ) as unknown as WaylandWindowActions,
    ).window;
    wm.onOpen(window);
    wm.onInitialConfigure(window);
    wm.onFirstCommit(window);
    window.state[WINDOW_STATE_RECT].set({ x, y: 200, width: 600, height: 500 });
    return window;
  };
  const windows = placed.map(([index, x]) => open(index, x));
  wm.switchWorkspaceTo(OUTPUT, 1, { instant: true });
  frames(1000);
  focused.clear();
  const overview = createOverview({ windowManager: wm, stackOrder: () => 0 });
  const active = () => wm.workspacesOn(OUTPUT).find((workspace) => workspace.isActive())?.index;
  return { wm, overview, windows, active };
}

interface Node {
  kind: string;
  rect?: { x: number; y: number; width: number; height: number };
  texture?: number;
  opacity?: number;
  style?: { border?: unknown };
}

function draw(overview: ReturnType<typeof setup>["overview"]) {
  const output = COMPOSITOR.output.get(OUTPUT);
  assert.ok(output);
  const composition = overview.compose(output);
  if (!composition) {
    return null;
  }
  const plan = serializeOutputComposition(composition) as unknown as {
    nodes: Node[];
    textures: { key: string; scale?: number }[];
  };
  const views = (key: string) =>
    plan.nodes.filter(
      (node) => node.kind === "texture-view" &&
        // Whichever halving of it is drawn.
        plan.textures[node.texture as number].key.replace(/\/\d+$/, "") === key,
    );
  const middle = ({ rect }: Node) => {
    assert.ok(rect);
    return { x: rect.x + rect.width / 2, y: rect.y + rect.height / 2, width: rect.width };
  };
  return {
    plan,
    wallpapers: views("overview-wallpaper"),
    window: (window: WaylandWindow) => {
      const [node] = views(`overview-${window.id}`);
      return node ? middle(node) : undefined;
    },
    /** Which of `windows`, all as wide, is drawn larger. */
    picked: (windows: WaylandWindow[]) => {
      const widths = windows.map((window) => views(`overview-${window.id}`)[0]?.rect?.width ?? 0);
      const widest = Math.max(...widths);
      return widths.filter((width) => width > widest - 1).length === 1
        ? windows[widths.indexOf(widest)]
        : undefined;
    },
    frames: plan.nodes.filter((node) => node.style?.border).map(middle),
    /** The frame: what will be on the screen. */
    goal: () => {
      const node = plan.nodes.find((node) => node.style?.border);
      return node ? middle(node) : undefined;
    },
    textures: plan.textures.map((texture) => texture.key),
  };
}

const drawn = (overview: Parameters<typeof draw>[0]) => {
  const result = draw(overview);
  assert.ok(result, "the overview is open");
  return result;
};

const near = (a: number | undefined, b: number, by = 1) =>
  assert.ok(a !== undefined && Math.abs(a - b) <= by, `${a} is not within ${by} of ${b}`);

const pinch = (position: { x: number; y: number }, phase: string, scale: number) =>
  send({
    kind: "pinch",
    event: { phase, scale, fingers: 2, rotation: 0, deltaX: 0, deltaY: 0, position, timestamp: now },
  });

function openOverview() {
  const desktop = setup();
  desktop.overview.toggle(OUTPUT);
  frames(1500);
  return desktop;
}

test("a spring turns round without losing its speed, whatever the step", () => {
  const run = (step: number) => {
    const value = new SpringValue(0, spring(0.8, 380));
    value.to(100);
    for (let t = 0; t < 96; t += step) value.step(step);
    const { velocity } = value;
    assert.ok(velocity > 0);
    value.to(0);
    assert.equal(value.velocity, velocity);
    for (let t = 0; t < 48; t += step) value.step(step);
    return value;
  };
  near(run(1).value, run(16).value, 1e-6);
  const value = run(16);
  for (let t = 0; t < 3000; t += 16) value.step(16);
  assert.equal(value.value, 0);
  assert.equal(value.moving, false);
});

test("a critically damped spring stays on its side", () => {
  const value = new SpringValue(0.5, spring(1, 380), 0.00005);
  value.to(1);
  while (value.step(4)) assert.ok(value.value <= 1);
  assert.equal(value.value, 1);
});

test("the first frame is the desktop as it is", () => {
  const { overview, windows } = setup();
  assert.equal(draw(overview), null);
  overview.toggle(OUTPUT);
  const { wallpapers, window, textures } = drawn(overview);
  assert.deepEqual(
    wallpapers.map(({ rect }) => rect),
    [{ x: 0, y: 0, width: WIDTH, height: HEIGHT }],
  );
  assert.deepEqual(window(windows[0]), { x: 400, y: 450, width: 696 });
  assert.equal(window(windows[2]), undefined);
  assert.equal(textures.length, 3, "no textures for what is out of sight");
  assert.equal(overview.blurSuspended(), true);
});

test("neighbours get their textures one frame at a time, then everything rests", () => {
  const { overview, windows } = setup();
  overview.toggle(OUTPUT);
  let count = drawn(overview).textures.length;
  for (let frame = 0; frame < 180; frame += 1) {
    frames(8);
    const next = drawn(overview).textures.length;
    assert.ok(next - count <= 1);
    count = next;
  }
  const { window, plan } = drawn(overview);
  for (const shown of windows) {
    assert.ok(window(shown));
  }
  near(window(windows[0])?.x, 960 + (400 - 960) * ZOOM);
  const scales = plan.textures.map((texture) => texture.scale ?? 1);
  // What is on screen first keeps its resolution, by way of 1/2 and 1/4; the rest starts at 1/2.
  assert.ok([1, 0.5, 0.25].every((scale) => scales.includes(scale)));
  assert.ok(!scales.includes(0.125));
  assert.equal(polls.length, 0, "no polls while nothing moves");
});

test("what was out of sight comes in from the middle outwards", () => {
  // Beside the screen on both sides, then ever further down.
  const { overview, windows } = setup([[1, 400], [1, 3000], [2, 660], [2, 3200], [3, 660]]);
  overview.toggle(OUTPUT);
  const since = new Map<string, number>();
  const start = now;
  while (now < start + 1500) {
    frames(8);
    const { window, wallpapers } = drawn(overview);
    windows.forEach((shown, index) => {
      if (window(shown) && !since.has(`${index}`)) since.set(`${index}`, now - start);
    });
    const count = `rows ${wallpapers.length}`;
    if (!since.has(count)) since.set(count, now - start);
  }
  const at = (key: string) => since.get(key) ?? Number.NaN;
  assert.ok(at("0") < 10, "what was in sight stays");
  const order = ["rows 2", "2", "rows 3", "4"].map(at);
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
  assert.equal(new Set(order).size, 4, `one after another: ${order}`);
  assert.ok(at("2") < at("1") && at("1") < at("3"), "the nearer ones first");
  assert.ok(at("3") < 700);
  assert.equal(polls.length, 0, "no polls once all are there");
});

test("a workspace entered before it came in is there on arrival", () => {
  const { overview, windows, active } = setup();
  overview.toggle(OUTPUT);
  frames(20);
  assert.equal(drawn(overview).wallpapers.length, 1);
  press("Down");
  press("Down");
  press("Return");
  let last = drawn(overview);
  for (let next = draw(overview); next; next = draw(overview)) {
    last = next;
    frames(8);
  }
  assert.equal(active(), 3);
  assert.ok(last.window(windows[4]));
  near(last.window(windows[4])?.width, 696, 2);
  near(last.wallpapers.at(-1)?.rect?.width, WIDTH, 2);
});

test("minimized windows are not shown", () => {
  const { overview, windows } = setup();
  windows[1].state[WINDOW_STATE_MINIMIZED].set(true);
  overview.toggle(OUTPUT);
  frames(1500);
  assert.equal(drawn(overview).window(windows[1]), undefined);
});

test("arrows pick within a workspace and across; the view follows", () => {
  const { overview, windows, active } = openOverview();
  // Close enough that not everything is in view.
  for (const [phase, scale] of [["begin", 1], ["update", 0.5 / ZOOM], ["end", 0.5 / ZOOM]] as const) {
    pinch({ x: 960, y: 540 }, phase, scale);
  }
  frames(500);
  const start = drawn(overview);
  const first = start.picked(windows);
  assert.ok(first && windows.indexOf(first) < 2, "one of the active workspace is picked");
  press("Left");
  press("Left");
  frames(1500);
  assert.equal(drawn(overview).picked(windows), windows[0]);
  press("Right");
  press("Down");
  // The frame is on its way, not there yet.
  frames(40);
  const between = drawn(overview).goal()?.y as number;
  assert.ok(between > 500);
  frames(1500);
  const after = drawn(overview);
  assert.equal(after.picked(windows), windows[3]);
  near(after.goal()?.y, 540, 1.5);
  press("Return");
  assert.equal(grab, 0, "input goes back to the clients at once");
  assert.equal(active(), 2);
  assert.ok(focused.has(windows[3].id));
  frames(1500);
  assert.equal(draw(overview), null);
  assert.equal(overview.blurSuspended(), false);
  assert.equal(overview.backdropStrength(), 1);
});

test("Escape and Super+O go back to where it was opened", () => {
  for (const [key, held] of [["Escape", {}], ["o", { super: true }]] as const) {
    const { overview, active } = openOverview();
    press("Down");
    press("Down");
    frames(700);
    press(key, held);
    frames(1500);
    assert.equal(draw(overview), null);
    assert.equal(active(), 1);
    assert.equal(focused.size, 0);
  }
});

test("leaving never zooms past the desktop and ends exactly on it", () => {
  const { overview, windows } = openOverview();
  press("Down");
  frames(900);
  press("Return");
  let last = 0;
  for (let next = draw(overview); next; next = draw(overview)) {
    last = next.wallpapers.reduce((most, { rect }) => Math.max(most, rect?.width ?? 0), 0);
    assert.ok(last <= WIDTH);
    const target = next.window(windows[2]) ?? next.window(windows[3]);
    assert.ok(target);
    frames(8);
  }
  near(last, WIDTH, 2);
});

test("a held arrow repeats until it is released", () => {
  const { overview, windows } = openOverview();
  send({ kind: "key", key: "Down", keycode: 0, state: "pressed" });
  frames(900);
  send({ kind: "key", key: "Down", keycode: 0, state: "released" });
  frames(1200);
  const { picked } = drawn(overview);
  assert.equal(picked(windows), windows[4]);
});

test("the pointer picks without moving the view, and a click goes there", () => {
  const { overview, windows, active } = openOverview();
  const before = drawn(overview);
  const at = before.window(windows[3]);
  assert.ok(at);
  const position = { x: at.x, y: Math.min(at.y, HEIGHT - 2) };
  send({ kind: "pointerMotion", position, delta: { x: 1, y: 0 } });
  frames(1500);
  const after = drawn(overview);
  assert.deepEqual(after.wallpapers, before.wallpapers);
  assert.equal(after.picked(windows), windows[3]);
  for (const state of ["pressed", "released"]) {
    send({ kind: "pointerButton", button: 272, buttonName: "left", state, position });
  }
  assert.equal(active(), 2);
  frames(1500);
  assert.equal(draw(overview), null);
});

test("two fingers move the view, which glides on and comes back from the end", () => {
  const { overview } = openOverview();
  const row = () => drawn(overview).wallpapers.map(({ rect }) => rect?.y as number);
  const position = { x: 960, y: 540 };
  const scroll = (deltaY: number) => {
    send({ kind: "scroll", source: "finger", deltaX: 0, deltaY, position });
    frames(8);
  };
  const [start] = row();
  for (let i = 0; i < 12; i += 1) scroll(3);
  const [held] = row();
  assert.ok(held < start - 80);
  scroll(0);
  frames(1500);
  assert.ok(row()[0] < held - 5, "it glides on");
  // Far past the top.
  for (let i = 0; i < 80; i += 1) scroll(-20);
  assert.ok(row()[0] > start);
  scroll(0);
  frames(2500);
  near(row()[0], start, 1.5);
});

test("while the view only moves, everything goes by the same whole pixels", () => {
  const { overview, windows } = openOverview();
  const places = () => {
    const { wallpapers, window, goal } = drawn(overview);
    const all = [...wallpapers.map(({ rect }) => rect), ...windows.map(window), goal()];
    return all.map((at) => {
      assert.ok(at);
      return at;
    });
  };
  const before = places();
  let moved = 0;
  for (let i = 0; i < 40; i += 1) {
    send({ kind: "scroll", source: "finger", deltaX: 0, deltaY: i < 20 ? 0.37 : 0, position: { x: 960, y: 540 } });
    frames(8);
    const steps = places().map((at, index) => at.y - before[index].y);
    near(steps[0], Math.round(steps[0]), 1e-6);
    for (const step of steps) {
      near(step, steps[0], 1e-6);
    }
    moved = Math.min(moved, steps[0]);
  }
  assert.ok(moved < -20);
});

test("the wallpaper is behind it, darkened and over the whole screen", () => {
  const { plan } = drawn(openOverview().overview);
  const [back] = plan.nodes;
  assert.equal(plan.textures[back.texture as number].key, "overview-backdrop");
  assert.equal(back.rect, undefined);
});

/** Eight tiles of 600 px in a row; `clickAt` clicks a spot on one (0..1), or beside it. */
function tiledOverview() {
  const desktop = setup([1, 2, 3, 4, 5, 6, 7, 8].map((at) => [1, at * 100]));
  const { wm, overview } = desktop;
  wm.workspacesOn(OUTPUT)[0].setTiled(true);
  frames(1000);
  const open = () => {
    overview.toggle(OUTPUT);
    frames(1500);
  };
  const closed = () => {
    frames(1500);
    assert.equal(draw(overview), null);
  };
  const clickAt = (window: WaylandWindow, share: number) => {
    open();
    const at = drawn(overview).window(window);
    assert.ok(at);
    const position = { x: at.x + (share - 0.5) * 600 * ZOOM, y: at.y };
    for (const state of ["pressed", "released"]) {
      send({ kind: "pointerButton", button: 272, buttonName: "left", state, position });
    }
    closed();
  };
  const left = (window: WaylandWindow) => Number(window.state[WINDOW_STATE_RECT]().x);
  return { ...desktop, open, closed, clickAt, left };
}
const [TILE_LEFT, TILE_RIGHT] = [12, WIDTH - 12 - 600];

test("a click on a tile brings the clicked spot towards the middle", () => {
  const { windows, clickAt, left } = tiledOverview();
  const [, , c, d] = windows;
  clickAt(c, 0.9);
  near(left(c), TILE_LEFT);
  assert.ok(focused.has(c.id));
  clickAt(d, 0.1);
  near(left(d), TILE_RIGHT);
  // Also when it is whole in view already.
  clickAt(d, 0.9);
  near(left(d), TILE_LEFT);
});

test("the frame shows what a click or Return brings on the screen", () => {
  const { overview, windows, open, closed, left } = tiledOverview();
  const [, , , d, e] = windows;
  open();
  const at = drawn(overview).window(d);
  assert.ok(at);
  const hover = (share: number) => {
    const position = { x: at.x + (share - 0.5) * 600 * ZOOM, y: at.y };
    send({ kind: "pointerMotion", position, delta: { x: 1, y: 0 } });
    frames(1000);
    const goal = drawn(overview).goal();
    assert.ok(goal);
    return goal;
  };
  // The tile is at that end of it, 12 px (and the frame's distance) from its edge.
  const tile = (goal: { x: number }) => (at.x - goal.x) / ZOOM + WIDTH / 2 - 300;
  near(tile(hover(0.1)), TILE_RIGHT, 2);
  const goal = hover(0.9);
  near(tile(goal), TILE_LEFT, 2);
  near(goal.width, WIDTH * ZOOM + 14);
  near(goal.y, HEIGHT / 2);
  // With the keys as well, and then it opens up into the screen.
  press("Right");
  frames(1000);
  const next = drawn(overview);
  near(((next.window(e)?.x ?? 0) - (next.goal()?.x ?? 0)) / ZOOM + WIDTH / 2 - 300, TILE_RIGHT, 2);
  hover(0.1);
  press("Return");
  frames(1500 / 8);
  const leaving = draw(overview)?.goal();
  assert.ok(leaving && leaving.width > WIDTH * 0.6);
  closed();
  // Where the frame was, not where the keys alone would go.
  near(left(d), TILE_RIGHT);
});

test("a second frame is on the window picked with the keys, until the pointer moves", () => {
  const { overview, windows } = openOverview();
  assert.equal(drawn(overview).frames.length, 1);
  press("Down");
  frames(1000);
  const after = drawn(overview);
  const picked = after.picked(windows);
  assert.ok(picked);
  assert.equal(after.frames.length, 2);
  near(after.frames[1].x, after.window(picked)?.x as number);
  const at = after.window(windows[3]);
  assert.ok(at);
  send({ kind: "pointerMotion", position: { x: at.x, y: at.y }, delta: { x: 1, y: 0 } });
  frames(1000);
  assert.equal(drawn(overview).frames.length, 1);
});

test("beside the windows the frame is the workspace itself", () => {
  const { overview } = openOverview();
  const second = drawn(overview).wallpapers[1].rect;
  assert.ok(second);
  const position = { x: second.x + 3, y: second.y + 3 };
  send({ kind: "pointerMotion", position, delta: { x: 1, y: 0 } });
  frames(1000);
  near(drawn(overview).goal()?.y, second.y + second.height / 2);
  near(drawn(overview).goal()?.x, second.x + second.width / 2);
});

test("a click in the gap between two tiles goes to the nearer one", () => {
  const { windows, clickAt, left } = tiledOverview();
  const [, , c, d] = windows;
  clickAt(c, 1 + 3 / 600);
  assert.ok(focused.has(c.id));
  near(left(c), TILE_LEFT);
  focused.clear();
  clickAt(c, 1 + 9 / 600);
  assert.ok(focused.has(d.id));
  near(left(d), TILE_RIGHT);
});

test("a tile picked with the keys comes in at the side it is on", () => {
  const { windows, open, closed, clickAt, left } = tiledOverview();
  const [a, , , , e] = windows;
  clickAt(a, 0.1);
  open();
  for (let i = 0; i < 4; i++) {
    press("Right");
  }
  press("Return");
  closed();
  assert.ok(focused.has(e.id));
  near(left(e), TILE_RIGHT);
});

test("the cursor goes along only to what the keys picked", () => {
  const { overview, windows, open, closed, clickAt, left } = tiledOverview();
  const [a, , c, d, e] = windows;
  let cursor = { x: 0, y: 0 };
  let warps = 0;
  const bridge = globalThis as Record<string, unknown>;
  bridge.__SHOJI_CURSOR_POSITION__ = () => cursor;
  bridge.__SHOJI_CURSOR_SET_POSITION__ = (to: typeof cursor) => {
    warps += Math.hypot(to.x - cursor.x, to.y - cursor.y) > 0 ? 1 : 0;
    cursor = to;
  };
  const fourFingersDown = () => {
    for (const [phase, y, speed] of [["begin", 0, 0], ["update", 200, 900], ["end", 200, 900]] as const) {
      send({ kind: "swipe", event: swipe(phase, 4, y, speed) });
    }
  };
  try {
    // Each at the other side of the screen than the cursor.
    cursor = { x: 1800, y: 100 };
    clickAt(c, 0.9);
    near(left(c), TILE_LEFT);
    assert.equal(warps, 0, "a click");

    open();
    const at = drawn(overview).window(d);
    assert.ok(at);
    send({ kind: "pointerMotion", position: { x: at.x + 50, y: at.y }, delta: { x: 1, y: 0 } });
    fourFingersDown();
    closed();
    near(left(d), TILE_LEFT);
    assert.equal(warps, 0, "hovered, then four fingers");

    open();
    fourFingersDown();
    closed();
    assert.ok(focused.has(d.id));
    assert.equal(warps, 0, "nothing picked");

    clickAt(a, 0.1);
    open();
    cursor = { x: 100, y: 500 };
    for (let i = 0; i < 4; i++) {
      press("Right");
    }
    press("Return");
    closed();
    near(left(e), TILE_RIGHT);
    assert.equal(warps, 1, "the keys");
    near(cursor.x, TILE_RIGHT + 300);
  } finally {
    delete bridge.__SHOJI_CURSOR_POSITION__;
    delete bridge.__SHOJI_CURSOR_SET_POSITION__;
  }
});

test("a pinch zooms about the cursor and all the way in enters", () => {
  const { overview, active } = openOverview();
  // On the second workspace.
  const at = { x: 960, y: 540 + 1166 * ZOOM };
  const under = () => {
    const { rect } = drawn(overview).wallpapers[1];
    assert.ok(rect);
    return { share: (at.y - rect.y) / rect.height, width: rect.width };
  };
  const before = under();
  pinch(at, "begin", 1);
  pinch(at, "update", 0.8);
  const out = under();
  near(out.share, before.share, 0.002);
  near(out.width, before.width * 0.8);
  pinch(at, "end", 0.8);
  frames(1200);
  assert.ok(draw(overview), "out is not leaving");
  pinch(at, "begin", 1);
  pinch(at, "update", 4.5);
  pinch(at, "end", 4.5);
  frames(1500);
  assert.equal(draw(overview), null);
  assert.equal(active(), 2);
});

test("four fingers carry it open and closed; too short a way goes back", () => {
  const { overview } = setup();
  assert.equal(overview.onGestureSwipe(swipe("begin", 4) as never), false);
  assert.equal(overview.onGestureSwipe(swipe("update", 4, -20) as never), true);
  assert.equal(overview.onGestureSwipe(swipe("update", 4, -130) as never), true);
  near(drawn(overview).wallpapers[0].rect?.width, WIDTH * (1 + ZOOM) / 2);
  assert.equal(overview.onGestureSwipe(swipe("end", 4, -60) as never), true);
  frames(1500);
  assert.ok(draw(overview), "half way is far enough");
  send({ kind: "swipe", event: swipe("begin", 4) });
  send({ kind: "swipe", event: swipe("update", 4, 60) });
  send({ kind: "swipe", event: swipe("end", 4, 60) });
  frames(1500);
  near(drawn(overview).wallpapers[0].rect?.width, WIDTH * ZOOM);
  send({ kind: "swipe", event: swipe("begin", 4) });
  send({ kind: "swipe", event: swipe("update", 4, 60, 900) });
  send({ kind: "swipe", event: swipe("end", 4, 60, 900) });
  frames(1500);
  assert.equal(draw(overview), null);
  // Three fingers and down are the window manager's.
  overview.onGestureSwipe(swipe("begin", 3) as never);
  assert.equal(overview.onGestureSwipe(swipe("update", 3, -200) as never), false);
  overview.onGestureSwipe(swipe("begin", 4) as never);
  assert.equal(overview.onGestureSwipe(swipe("update", 4, 200) as never), false);
});

test("the rest of a workspace swipe does not move what is behind it", () => {
  const { wm, overview, windows, active } = setup();
  const feed = (event: ReturnType<typeof swipe>) => {
    if (!overview.onGestureSwipe(event as never)) {
      wm.onGestureSwipe(event as never);
    }
  };
  const offsets = () => windows.map((window) => window.state[WINDOW_STATE_WORKSPACE_OFFSET_Y]());
  feed(swipe("begin", 3));
  feed(swipe("update", 3, -200));
  feed(swipe("update", 3, -300));
  assert.ok(offsets().some((offset) => offset !== 0));
  overview.toggle(OUTPUT);
  assert.ok(offsets().every((offset) => offset === 0));
  feed(swipe("update", 3, -400));
  feed(swipe("end", 3, -400, -2000));
  assert.ok(offsets().every((offset) => offset === 0));
  assert.equal(active(), 1);
});

test("it can be opened again on its way out", () => {
  const { overview } = openOverview();
  press("Escape");
  frames(80);
  overview.toggle(OUTPUT);
  frames(1500);
  near(drawn(overview).wallpapers[0].rect?.width, WIDTH * ZOOM);
  assert.notEqual(grab, 0);
});

test("a lost grab or output drops it at once", () => {
  const lost = openOverview();
  send({ kind: "cancel", reason: "sessionLock" });
  assert.equal(draw(lost.overview), null);
  const gone = openOverview();
  gone.overview.toggle(OUTPUT);
  updateOutputState({});
  frames(20);
  assert.equal(gone.overview.blurSuspended(), false);
});

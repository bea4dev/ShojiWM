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
    frame: () => {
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
  const picked = windows.slice(0, 2).findIndex((w) => {
    return Math.abs((start.window(w)?.x ?? 0) - (start.frame()?.x ?? 0)) < 1;
  });
  assert.ok(picked >= 0, "the frame is round a window of the active workspace");
  press("Left");
  press("Left");
  frames(1500);
  near(drawn(overview).frame()?.x, drawn(overview).window(windows[0])?.x as number);
  press("Right");
  press("Down");
  // The frame is on its way, not there yet.
  frames(40);
  const between = drawn(overview).frame()?.y as number;
  assert.ok(between > 500);
  frames(1500);
  const after = drawn(overview);
  near(after.frame()?.x, after.window(windows[3])?.x as number);
  near(after.frame()?.y, 540 - 90 / 2, 1.5);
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
  const { frame, window } = drawn(overview);
  near(frame()?.x, window(windows[4])?.x as number);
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
  near(after.frame()?.x, at.x);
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
    const { wallpapers, window, frame } = drawn(overview);
    const all = [...wallpapers.map(({ rect }) => rect), ...windows.map(window), frame()];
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

test("going to a tiled window scrolls only when it is not whole in view", () => {
  // Four tiles of 600 px: three fit.
  const { wm, overview, windows } = setup([[1, 100], [1, 300], [1, 500], [1, 700]]);
  const [workspace] = wm.workspacesOn(OUTPUT);
  workspace.setTiled(true);
  frames(1000);
  const left = (window: WaylandWindow) => Number(window.state[WINDOW_STATE_RECT]().x);
  const goTo = (window: WaylandWindow) => {
    overview.toggle(OUTPUT);
    frames(1500);
    const at = drawn(overview).window(window);
    assert.ok(at);
    for (const state of ["pressed", "released"]) {
      send({ kind: "pointerButton", button: 272, buttonName: "left", state, position: at });
    }
    frames(1500);
    assert.equal(draw(overview), null);
    assert.ok(focused.has(window.id));
  };
  const whole = (window: WaylandWindow) => left(window) >= 0 && left(window) + 600 <= WIDTH;
  const before = windows.map(left);
  const shown = windows.filter(whole);
  assert.equal(shown.length, 3);
  for (const window of shown) {
    goTo(window);
    assert.deepEqual(windows.map(left), before);
  }
  const hidden = windows.find((window) => !whole(window)) as WaylandWindow;
  goTo(hidden);
  assert.ok(whole(hidden));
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

/**
 * The overview (`Super+O`, or four fingers up): every workspace of the monitor
 * under the cursor, stacked top to bottom and seen from further away.
 *
 * - The pointer or the arrow keys pick a window (`←` `→` within a workspace,
 *   `↑` `↓` the nearest one in the next workspace); it is drawn larger,
 *   and the view follows a pick made with the keys. A frame glides to what
 *   will be on the screen after going there; with the keys a fainter one shows
 *   the picked window.
 * - `Return` / `Space` or a click goes there (a tile ends up at the left or the
 *   right of the screen, with the clicked spot closest to its middle); `Escape`, `Super+O` or a click
 *   beside the workspaces goes back to where it was opened. The cursor goes along
 *   only to what the keys picked.
 * - Two or three fingers move the view, a pinch zooms about the cursor (all
 *   the way in enters that workspace), four fingers down goes to the picked
 *   window. The wheel picks like the arrow keys.
 *
 * Nothing is moved to show it: the windows stay where they are in their
 * workspaces, the workspaces are laid out in a plane (the "world", logical
 * pixels, a row each) and a camera looks at it. At zoom 1 over a row it sees
 * exactly the desktop, which is where it starts and where it ends; from there
 * on the ordinary composition takes over again.
 *
 * Every window is a render texture, made as it comes into view, at most one
 * per frame: that is also what makes the neighbours pop in one after another.
 * Backdrop blur cannot work inside such a texture, so as in the switcher
 * (./window-switcher.tsx) it is off meanwhile (`blurSuspended`) and fades back
 * in afterwards (`backdropStrength`).
 */
import {
  COMPOSITOR,
  createPoll,
  easeOutCubic,
  LayerPopups,
  Layers,
  outputLogicalSize,
  read,
  renderTexture,
  signal,
  Solid,
  TextureView,
  Windows,
  type CompositionRenderable,
  type GesturePinchEvent,
  type GestureSwipeEvent,
  type InputGrab,
  type InputGrabKeyEvent,
  type InputGrabPointerButtonEvent,
  type InputGrabPointerMotionEvent,
  type InputGrabScrollEvent,
  type OutputInfo,
  type PollHandle,
  type ReadonlySignal,
  type WaylandWindow,
} from "shoji_wm";
import {
  WINDOW_STATE_MINIMIZED,
  WINDOW_STATE_RECT,
  WINDOW_STATE_WORKSPACE_OFFSET_Y,
  type HybridWindowManager,
  type TilePan,
  type Workspace,
} from "./window-manager";
import {
  EFFECTS_DEFAULT,
  SPATIAL_DEFAULT,
  SPATIAL_FAST,
  SPATIAL_SLOW,
  spring,
  SpringValue,
  type Spring,
} from "./md3e/motion";
import { rgbaNow } from "./md3e/theme";

// ---- Look. Lengths are logical pixels.

/** How far the view zooms out. */
const OVERVIEW_ZOOM = 0.2;
/** The furthest a pinch zooms out. */
const MIN_ZOOM = 0.08;
/** Letting go of a pinch closer than this enters the workspace. */
const ENTER_ZOOM = 0.65;
/** Behind the workspaces: the wallpaper, darkened by this much (0 to 1). */
const BACKDROP_DIM = 0.6;
/** Between two workspaces, as a share of the screen's height. */
const ROW_GAP = 0.08;
/** Room around each window's texture for its shadow. */
const MARGIN = 48;
/**
 * The frame around what will be on the screen after a click where the pointer
 * is (or after `Return`): its width, its distance from there, its glow.
 */
const GOAL = { width: 2, distance: 5, radius: 10, glow: 28 };
/**
 * The fainter frame on the picked window itself, only while picking with the
 * keys: the pointer shows by itself which one it is on.
 */
const FRAME = { width: 2, distance: -4, alpha: 0.75, windowRadius: 16 };
/** How much larger the selected window is drawn. */
const LIFT = 0.03;
/**
 * What comes into view starts this small, and closer to the middle of the
 * screen by this share of its distance.
 */
const APPEAR = { scale: 0.6, pull: 0.14 };
/** Kept between the selected window and the edge of the screen. */
const FOLLOW_MARGIN = 56;

// ---- Motion.

/** How fast everything moves: 1 is the pace of ./md3e/motion.ts. */
const SPEED = 1.12;
/** The same motion, `SPEED` times as fast. */
const paced = ({ dampingRatio, stiffness }: Spring) => spring(dampingRatio, stiffness * SPEED ** 2);
/** Opening. */
const ENTER = paced(SPATIAL_SLOW);
/** The view going somewhere, and what comes into view. */
const MOVE = paced(SPATIAL_DEFAULT);
const LIFTING = paced(SPATIAL_FAST);
const FADE = paced(EFFECTS_DEFAULT);
/** The frame's leading edges run ahead, the trailing ones catch up (the bar's workspace pill). */
const FRAME_LEAD = paced(spring(0.7, 900));
const FRAME_TRAIL = paced(spring(0.85, 260));
/** Going back to the desktop never overshoots: past zoom 1 the edges would show. */
const LEAVE = paced(spring(1, 380));
/** The view after a flick: how long it coasts (ms, time constant). */
const COAST_MS = 325;
/** The first frame draws the first textures; counting all of it would skip motion. */
const FIRST_STEP_MAX_MS = 1000 / 60;
const STEP_MAX_MS = 50;
/** What comes into view bounces into place, like the apps of the bar's launcher. */
const POP = paced(spring(0.62, 480));
/**
 * Opening, what was out of sight comes in from the middle outwards: when the
 * first may, how much later per height of the screen (on the desktop) it is
 * away, up to how many of them, and a window after its workspace (ms).
 */
const RIPPLE = { start: 60 / SPEED, step: 90 / SPEED, reach: 5, window: 50 / SPEED };
/** The blur fading back in after closing (ms). */
const BLUR_FADE_MS = 350 / SPEED;
/** Frames keep coming this long after a window opened, closed or was resized (ms). */
const SETTLE_MS = 700;

// ---- Input.

/** Scroll deltas arrive scaled by the touchpad's `scrollFactor`; swipes do not. */
const SCROLL_GAIN = 4;
const SWIPE_GAIN = 1.6;
/** Four fingers travel this far from the desktop to the overview. */
const FOLLOW_PX = 260;
const FOLLOW_START_PX = 12;
/** Fingers faster than this (px/s) decide by direction alone. */
const FLICK_VELOCITY = 500;
const DRAG_START_PX = 8;
const KEY_REPEAT = { delay: 380, interval: 110 };

/** A window this far outside the view (in screens) gives its texture back. */
const KEEP = 0.5;
/** Most windows with textures at a time (up to three each; a composition may use 256). */
const MAX_WINDOWS = 60;

interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

interface Point {
  x: number;
  y: number;
}

/** What the camera looks at: the world point in the middle of the screen, and how close. */
interface View extends Point {
  zoom: number;
}

interface Size {
  width: number;
  height: number;
}

/** A window, or a whole workspace (an empty one). */
interface Target {
  row: Row;
  window: WaylandWindow | null;
  /** Where along the window it was clicked (0..1). */
  clickedAt?: number;
}

interface Edges {
  left: SpringValue;
  top: SpringValue;
  right: SpringValue;
  bottom: SpringValue;
}

/** A workspace, a row of the world. */
interface Row {
  workspace: Workspace;
  /** World y of its top edge. */
  y: number;
  /** 0 to 1 as it comes up. */
  appear: SpringValue;
}

/** A window that has a texture. */
interface Card {
  appear: SpringValue;
  lift: SpringValue;
  /** The window jumped in its workspace on closing: where it still is drawn. */
  shiftX: SpringValue;
  shiftY: SpringValue;
  /** Its texture has the output's full resolution. */
  full: boolean;
  /** How many times that is halved to be drawn small. */
  halvings: number;
}

type Gesture =
  | { kind: "pan"; source: "scroll" | "swipe" | "drag"; axis: AxisLock; speed: Speed }
  | { kind: "pinch"; zoom: number; anchor: Point; at: Point }
  /** Four fingers carry the view between two places. */
  | { kind: "follow"; from: View; to: View; progress: number; opening: boolean };

interface Session {
  output: string;
  rows: Row[];
  home: Workspace;
  /** Where it was opened: what is not in sight there comes in around it. */
  origin: Row;
  openedAtMs: number;
  cards: Map<string, Card>;
  /** Like a card's. */
  wallpaperHalvings: number;
  /** The darkened wallpaper has its texture. */
  backdrop: boolean;
  camera: { x: SpringValue; y: SpringValue; zoom: SpringValue };
  /** Which axes glide on after a flick. */
  coasting: { x: boolean; y: boolean };
  gesture: Gesture | null;
  selected: Target;
  /** Picked with the keys: drawn above its neighbours. */
  raised: string | null;
  frame: Edges;
  /** 1 while picking with the keys. */
  byKeys: SpringValue;
  /** Where a click goes (what is under the pointer), or the window picked with the keys. */
  aim: Target;
  /** What the screen shows after going there. */
  goal: Edges;
  frameAlpha: SpringValue;
  /** 0 on the desktop, 1 in the overview: the workspaces' shadows. */
  depth: SpringValue;
  leaving: boolean;
  /** The row the view ends on when leaving. */
  leaveTo: Row;
  grab: InputGrab | null;
  poll: PollHandle | null;
  keyRepeat: PollHandle | null;
  lastTickMs: number | null;
  ticks: number;
  settleUntilMs: number;
  settleRequested: boolean;
  press: { at: Point; last: Point; target: Target | null; dragging: boolean } | null;
  unlisten: () => void;
}

export interface OverviewOptions {
  windowManager: HybridWindowManager;
  /** A window's place in the real stack, higher on top. */
  stackOrder: (window: WaylandWindow) => number;
}

export interface Overview {
  /** Open on `output`; closes it again, back to where it was, while open. */
  toggle(output: string): void;
  /** The overview for `output` while open, else `null`. */
  compose(output: OutputInfo): CompositionRenderable | null;
  /** Swipes outside the overview; true when this one opens it. */
  onGestureSwipe(event: GestureSwipeEvent): boolean;
  /** True while window backdrop effects should be off. */
  readonly blurSuspended: ReadonlySignal<boolean>;
  /** Scale for window backdrop effects (0..1); fades them back in after closing. */
  readonly backdropStrength: ReadonlySignal<number>;
}

export function createOverview(options: OverviewOptions): Overview {
  const wm = options.windowManager;
  const [current, setCurrent] = signal<Session | null>(null);
  // Bumped once per frame while something moves.
  const [revision, setRevision] = signal(0);
  const [blurSuspended, setBlurSuspended] = signal(false);
  const [backdropStrength, setBackdropStrength] = signal(1);
  let blurFade: PollHandle | null = null;
  /** Four fingers down on the desktop: `null` until they went one way. */
  let opening: { decided: boolean; ours: boolean } | null = null;

  const touch = () => setRevision(revision.peek() + 1);

  function sizeOf(output: string): Size | null {
    const info = COMPOSITOR.output.get(output);
    return info ? outputLogicalSize(info) : null;
  }

  // ---- The world.

  /** Where a window is on its workspace, as its decoration places it (global). */
  function rectOf(window: WaylandWindow): Rect {
    const rect = window.state[WINDOW_STATE_RECT]();
    return {
      x: read(rect.x),
      y: read(rect.y) + window.state[WINDOW_STATE_WORKSPACE_OFFSET_Y](),
      width: read(rect.width),
      height: read(rect.height),
    };
  }

  function worldRect(session: Session, target: Target, size: Size): Rect {
    if (!target.window) {
      return { x: 0, y: target.row.y, ...size };
    }
    const origin = COMPOSITOR.output.get(session.output)?.position ?? { x: 0, y: 0 };
    const rect = rectOf(target.window);
    const card = session.cards.get(target.window.id);
    return {
      x: rect.x - origin.x + (card?.shiftX.value ?? 0),
      y: rect.y - origin.y + target.row.y + (card?.shiftY.value ?? 0),
      width: rect.width,
      height: rect.height,
    };
  }

  function shownWindows(row: Row): WaylandWindow[] {
    return row.workspace.listWindows().filter((window) => !window.state[WINDOW_STATE_MINIMIZED]());
  }

  /** A row's windows, bottom first. */
  function stacked(session: Session, row: Row): WaylandWindow[] {
    const order = (window: WaylandWindow) =>
      window.id === session.raised ? Number.POSITIVE_INFINITY : options.stackOrder(window);
    return shownWindows(row)
      .map((window) => ({ window, order: order(window) }))
      .sort((a, b) => (a.order === b.order ? 0 : a.order - b.order))
      .map(({ window }) => window);
  }

  /**
   * The rows, bottom first: a window may reach past its workspace, and the
   * picked one's is never under a neighbour's.
   */
  function rowOrder(session: Session): Row[] {
    const { row } = session.selected;
    return [...session.rows.filter((other) => other !== row), row];
  }

  function rowView(row: Row, size: Size): View {
    return { x: size.width / 2, y: row.y + size.height / 2, zoom: 1 };
  }

  function viewNow({ camera }: Session): View {
    return { x: camera.x.value, y: camera.y.value, zoom: camera.zoom.value };
  }

  /** Where the camera is headed. */
  function viewAhead({ camera, coasting }: Session): View {
    return {
      x: coasting.x ? camera.x.value : camera.x.target,
      y: coasting.y ? camera.y.value : camera.y.target,
      zoom: camera.zoom.target,
    };
  }

  function toScreen(view: View, size: Size, rect: Rect): Rect {
    return {
      x: (rect.x - view.x) * view.zoom + size.width / 2,
      y: (rect.y - view.y) * view.zoom + size.height / 2,
      width: rect.width * view.zoom,
      height: rect.height * view.zoom,
    };
  }

  /** The world point under a global one. */
  function toWorld(session: Session, size: Size, global: Point): Point {
    const origin = COMPOSITOR.output.get(session.output)?.position ?? { x: 0, y: 0 };
    const view = viewNow(session);
    return {
      x: (global.x - origin.x - size.width / 2) / view.zoom + view.x,
      y: (global.y - origin.y - size.height / 2) / view.zoom + view.y,
    };
  }

  /** How far the middle of the view may go: every workspace and the ends of tiled rows. */
  function bounds(session: Session, size: Size, zoom: number) {
    let left = 0;
    let right = size.width;
    for (const row of session.rows) {
      for (const window of shownWindows(row)) {
        const rect = worldRect(session, { row, window }, size);
        left = Math.min(left, rect.x - FOLLOW_MARGIN / zoom);
        right = Math.max(right, rect.x + rect.width + FOLLOW_MARGIN / zoom);
      }
    }
    const middle = size.width / 2;
    const reach = size.width / 2 / zoom;
    const last = session.rows[session.rows.length - 1];
    return {
      left: Math.min(middle, left + reach),
      right: Math.max(middle, right - reach),
      top: size.height / 2,
      bottom: last.y + size.height / 2,
    };
  }

  function targetAt(session: Session, size: Size, global: Point): Target | null {
    const point = toWorld(session, size, global);
    const inside = (rect: Rect) =>
      point.x >= rect.x &&
      point.x < rect.x + rect.width &&
      point.y >= rect.y &&
      point.y < rect.y + rect.height;
    // A tiled row reaches past its workspace: its windows count everywhere.
    for (const row of rowOrder(session).reverse()) {
      const window = stacked(session, row)
        .reverse()
        .find((window) => inside(worldRect(session, { row, window }, size)));
      if (window) {
        return { row, window };
      }
    }
    const row = session.rows.find((row) => inside(worldRect(session, { row, window: null }, size)));
    return row ? { row, window: null } : null;
  }

  /**
   * What a click goes to, and where on the window it is. The gap between two
   * tiles belongs to the nearer one.
   */
  function clicked(session: Session, size: Size, global: Point): Target | null {
    const { x, y } = toWorld(session, size, global);
    const target = targetAt(session, size, global);
    const picked = target?.window ? target : (tileByGap(session, size, { x, y }) ?? target);
    if (!picked?.window) {
      return picked;
    }
    const rect = worldRect(session, picked, size);
    return { ...picked, clickedAt: (x - rect.x) / rect.width };
  }

  function tileByGap(session: Session, size: Size, { x, y }: Point): Target | null {
    for (const row of session.rows) {
      if (!row.workspace.isTiled) {
        continue;
      }
      const tiles = shownWindows(row)
        .filter((window) => row.workspace.shouldTile(window))
        .map((window) => ({ window, rect: worldRect(session, { row, window }, size) }));
      const next = tiles.findIndex(({ rect }) => rect.x > x);
      const [before, after] = [tiles[next - 1], tiles[next]];
      const beyond = before ? x - (before.rect.x + before.rect.width) : -1;
      if (!after || beyond < 0) {
        continue;
      }
      const { window, rect } = beyond < after.rect.x - x ? before : after;
      if (y >= rect.y && y < rect.y + rect.height) {
        return { row, window };
      }
    }
    return null;
  }

  // ---- The camera.

  function moveView(session: Session, view: View, by = MOVE) {
    session.coasting = { x: false, y: false };
    session.camera.x.to(view.x, by);
    session.camera.y.to(view.y, by);
    session.camera.zoom.to(view.zoom, by);
    ensureTicking(session);
  }

  function setView(session: Session, view: View) {
    session.coasting = { x: false, y: false };
    session.camera.x.set(view.x);
    session.camera.y.set(view.y);
    session.camera.zoom.set(view.zoom);
    ensureTicking(session);
  }

  /** Moves the view just enough to show the picked window whole. */
  function follow(session: Session, size: Size) {
    const ahead = viewAhead(session);
    const row = toScreen(ahead, size, worldRect(session, { row: session.selected.row, window: null }, size));
    const next = { ...ahead };
    // A workspace that is cut off moves to the middle, not just to the edge.
    if (row.y < 0 || row.y + row.height > size.height) {
      next.y = session.selected.row.y + size.height / 2;
    }
    if (session.selected.window) {
      const rect = toScreen(ahead, size, worldRect(session, session.selected, size));
      const before = FOLLOW_MARGIN - rect.x;
      const after = rect.x + rect.width - (size.width - FOLLOW_MARGIN);
      if (before > 0 && after > 0) {
        next.x += (after - before) / 2 / ahead.zoom;
      } else if (before > 0) {
        next.x -= before / ahead.zoom;
      } else if (after > 0) {
        next.x += after / ahead.zoom;
      }
    } else {
      next.x = size.width / 2;
    }
    if (next.x !== ahead.x || next.y !== ahead.y || session.coasting.x || session.coasting.y) {
      moveView(session, next);
    }
  }

  /** Lets go of the view: it glides on, or springs back from beyond the ends. */
  function release(session: Session, velocity: Point) {
    session.camera.x.velocity = velocity.x;
    session.camera.y.velocity = velocity.y;
    session.coasting = { x: true, y: true };
    ensureTicking(session);
  }

  function stepCamera(session: Session, size: Size, dt: number): boolean {
    const { camera, coasting } = session;
    let moving = camera.zoom.step(dt);
    if (session.gesture) {
      return moving;
    }
    const limits = coasting.x || coasting.y ? bounds(session, size, camera.zoom.value) : null;
    const axis = (name: "x" | "y", low: number, high: number) => {
      const spring = camera[name];
      if (!coasting[name]) {
        return spring.step(dt);
      }
      const decay = Math.exp(-dt / COAST_MS);
      spring.value += (spring.velocity * (1 - decay) * COAST_MS) / 1000;
      spring.velocity *= decay;
      spring.target = spring.value;
      if (spring.value < low || spring.value > high) {
        coasting[name] = false;
        spring.to(Math.min(high, Math.max(low, spring.value)), MOVE);
      } else if (Math.abs(spring.velocity) * camera.zoom.value < 8) {
        coasting[name] = false;
        spring.set(spring.value);
        return false;
      }
      return true;
    };
    moving = axis("x", limits?.left ?? 0, limits?.right ?? 0) || moving;
    moving = axis("y", limits?.top ?? 0, limits?.bottom ?? 0) || moving;
    return moving;
  }

  // ---- The selection.

  function sameTarget(a: Target, b: Target): boolean {
    return a.row === b.row && a.window === b.window;
  }

  function select(session: Session, target: Target, by: "pointer" | "keys") {
    if (session.leaving) {
      return;
    }
    if (by === "keys") {
      session.raised = target.window?.id ?? null;
      session.aim = target;
      session.byKeys.to(1);
    }
    if (!sameTarget(session.selected, target)) {
      session.selected = target;
      if (session.raised !== target.window?.id) {
        session.raised = null;
      }
    }
    ensureTicking(session);
  }

  /** The frame's edges head for the picked window; the ones in front lead. */
  function aimFrame(session: Session, size: Size, jump = false) {
    const rect = worldRect(session, session.selected, size);
    const growX = session.selected.window ? (rect.width * LIFT) / 2 : 0;
    const growY = session.selected.window ? (rect.height * LIFT) / 2 : 0;
    const lifted = {
      x: rect.x - growX,
      y: rect.y - growY,
      width: rect.width + growX * 2,
      height: rect.height + growY * 2,
    };
    moveEdges(session.frame, lifted, jump);
    // Leaving, the view closes in on it: it opens up into the screen, along
    // with the windows sliding to their places.
    moveEdges(session.goal, goalOf(session, size), jump, session.leaving ? LEAVE : undefined);
  }

  function moveEdges({ left, top, right, bottom }: Edges, rect: Rect, jump: boolean, motion?: Spring) {
    const aim = (low: SpringValue, high: SpringValue, from: number, to: number) => {
      if (jump) {
        low.set(from);
        high.set(to);
      } else if (low.target !== from || high.target !== to) {
        const forward = from + to >= low.value + high.value;
        low.to(from, motion ?? (forward ? FRAME_TRAIL : FRAME_LEAD));
        high.to(to, motion ?? (forward ? FRAME_LEAD : FRAME_TRAIL));
      }
    };
    aim(left, right, rect.x, rect.x + rect.width);
    aim(top, bottom, rect.y, rect.y + rect.height);
  }

  /** The part of the world that is the screen after going to `session.aim`. */
  function goalOf(session: Session, size: Size): Rect {
    const { row, window } = session.aim;
    if (session.leaving || !window) {
      return { x: 0, y: (session.leaving ? session.leaveTo : row).y, ...size };
    }
    return { x: row.workspace.scrollDistanceTo(window, panOf(session.aim)), y: row.y, ...size };
  }

  function panOf({ clickedAt }: Target): TilePan {
    return clickedAt === undefined ? "beside" : { clickedAt };
  }

  /** The picked window, as the frames show it: where the pointer is on it, if it is. */
  function picked({ selected, aim }: Session): Target {
    return sameTarget(selected, aim) ? aim : selected;
  }

  /** The window of `row` closest to `x` (world), or the row itself when empty. */
  function nearest(session: Session, size: Size, row: Row, x: number): Target {
    let best: Target = { row, window: null };
    let distance = Number.POSITIVE_INFINITY;
    for (const window of shownWindows(row)) {
      const rect = worldRect(session, { row, window }, size);
      const away = Math.abs(rect.x + rect.width / 2 - x);
      if (away < distance) {
        best = { row, window };
        distance = away;
      }
    }
    return best;
  }

  /** An arrow key or a click of the wheel. */
  function step(session: Session, size: Size, dx: number, dy: number) {
    const { row, window } = session.selected;
    const rect = worldRect(session, session.selected, size);
    const visible = toScreen(viewAhead(session), size, rect);
    if (
      visible.x + visible.width <= 0 ||
      visible.x >= size.width ||
      visible.y + visible.height <= 0 ||
      visible.y >= size.height
    ) {
      // The view was moved away from it: go on from what is in the middle.
      const view = viewAhead(session);
      select(session, nearest(session, size, nearestRow(session, size, view.y), view.x), "keys");
    } else if (dy !== 0) {
      const next = session.rows[session.rows.indexOf(row) + dy];
      if (next) {
        select(session, nearest(session, size, next, rect.x + rect.width / 2), "keys");
      }
    } else {
      const middle = (window: WaylandWindow) => {
        const { x, y, width, height } = worldRect(session, { row, window }, size);
        return { x: x + width / 2, y: y + height / 2 };
      };
      const ordered = shownWindows(row)
        .map((window) => ({ window, at: middle(window) }))
        .sort((a, b) => a.at.x - b.at.x || a.at.y - b.at.y)
        .map(({ window }) => window);
      const index = window ? ordered.indexOf(window) : -1;
      const next = window ? ordered[index + dx] : ordered[dx > 0 ? 0 : ordered.length - 1];
      if (next) {
        select(session, { row, window: next }, "keys");
      }
    }
    follow(session, size);
  }

  function nearestRow(session: Session, size: Size, y: number): Row {
    return session.rows.reduce((best, row) =>
      Math.abs(row.y + size.height / 2 - y) < Math.abs(best.y + size.height / 2 - y) ? row : best,
    );
  }

  // ---- Frames.

  function ensureTicking(session: Session) {
    if (session.poll) {
      return;
    }
    session.lastTickMs = null;
    session.poll = createPoll(1, (handle) => tick(session, handle.nowMs), {
      output: session.output,
      dirty: "none",
    });
  }

  function tick(session: Session, nowMs: number) {
    const size = sizeOf(session.output);
    if (current.peek() !== session || !size) {
      finish(session);
      return;
    }
    const first = session.ticks === 0;
    session.ticks += 1;
    const sinceLast = session.lastTickMs === null ? 0 : nowMs - session.lastTickMs;
    const dt = Math.min(sinceLast, session.ticks <= 2 ? FIRST_STEP_MAX_MS : STEP_MAX_MS);
    session.lastTickMs = nowMs;
    if (session.settleRequested) {
      session.settleRequested = false;
      session.settleUntilMs = nowMs + SETTLE_MS;
    }
    if (first) {
      session.openedAtMs = nowMs;
    }

    dropClosed(session, size);
    let moving = stepCamera(session, size, dt);
    for (const row of session.rows) {
      const due = isDue(session, size, { row, window: null }, nowMs);
      if (due && outside(viewNow(session), size, worldRect(session, { row, window: null }, size)) < 0) {
        row.appear.to(1);
      }
      moving = row.appear.step(dt) || !due || moving;
    }
    moving = stepCards(session, size, dt, nowMs) || moving;
    aimFrame(session, size);
    for (const edge of [...Object.values(session.frame), ...Object.values(session.goal)]) {
      moving = edge.step(dt) || moving;
    }
    moving = session.frameAlpha.step(dt) || moving;
    moving = session.byKeys.step(dt) || moving;
    moving = session.depth.step(dt) || moving;
    touch();

    if (session.leaving && arrived(session, size)) {
      finish(session);
      return;
    }
    if (!moving && nowMs >= session.settleUntilMs && !session.leaving) {
      session.poll?.cancel();
      session.poll = null;
    }
  }

  /** How far outside the view `rect` is, in screens; negative while in view. */
  function outside(at: View, size: Size, rect: Rect): number {
    const screen = toScreen(at, size, rect);
    const x = Math.max(-(screen.x + screen.width), screen.x - size.width) / size.width;
    const y = Math.max(-(screen.y + screen.height), screen.y - size.height) / size.height;
    return Math.max(x, y);
  }

  /** Whether the ripple of the opening has got to `target`. */
  function isDue(session: Session, size: Size, target: Target, nowMs: number): boolean {
    if (session.leaving) {
      // Where the view goes everything has to be there; the rest is over.
      return target.row === session.leaveTo;
    }
    const away = (rect: Rect) => {
      const x = rect.x + rect.width / 2 - size.width / 2;
      const y = rect.y + rect.height / 2 - (session.origin.y + size.height / 2);
      return Math.min(RIPPLE.reach, Math.hypot(x, y) / size.height);
    };
    let delay = away(worldRect(session, { row: target.row, window: null }, size)) * RIPPLE.step;
    if (target.window) {
      delay = Math.max(delay, away(worldRect(session, target, size)) * RIPPLE.step) + RIPPLE.window;
    }
    return nowMs >= session.openedAtMs + RIPPLE.start + delay;
  }

  /** The camera shows exactly the desktop (to less than a pixel). */
  function arrived(session: Session, size: Size): boolean {
    const view = viewNow(session);
    const end = rowView(session.leaveTo, size);
    const reach = Math.max(size.width, size.height) / 2;
    const settled = [...session.cards.values()].every(
      ({ shiftX, shiftY }) => Math.abs(shiftX.value) < 0.75 && Math.abs(shiftY.value) < 0.75,
    );
    return (
      settled &&
      Math.abs(view.zoom - 1) * reach < 0.5 &&
      Math.abs(view.x - end.x) < 0.5 &&
      Math.abs(view.y - end.y) < 0.5
    );
  }

  /** Forgets windows that are gone, and picks another one in place of the picked. */
  function dropClosed(session: Session, size: Size) {
    const alive = new Set<string>();
    for (const row of session.rows) {
      for (const window of shownWindows(row)) {
        alive.add(window.id);
      }
    }
    for (const id of session.cards.keys()) {
      if (!alive.has(id)) {
        session.cards.delete(id);
      }
    }
    const { row, window } = session.selected;
    if (window && !alive.has(window.id)) {
      session.selected = nearest(session, size, row, (session.frame.left.target + session.frame.right.target) / 2);
    }
    if (session.aim.window && !alive.has(session.aim.window.id)) {
      session.aim = session.selected;
    }
  }

  function newEdges(): Edges {
    const edge = () => new SpringValue(0, FRAME_LEAD, 0.05);
    return { left: edge(), top: edge(), right: edge(), bottom: edge() };
  }

  function newCard(appear: number): Card {
    return {
      appear: new SpringValue(appear, POP),
      lift: new SpringValue(0, LIFTING),
      shiftX: new SpringValue(0, LEAVE, 0.05),
      shiftY: new SpringValue(0, LEAVE, 0.05),
      full: false,
      halvings: 0,
    };
  }

  /**
   * Gives windows textures as they come into view and steps them. Whatever
   * needs a new texture waits for its turn, one per frame: the darkened
   * wallpaper, the windows (the nearest first), then what is only about how
   * sharp or how smooth something looks.
   */
  function stepCards(session: Session, size: Size, dt: number, nowMs: number): boolean {
    const view = viewNow(session);
    const ahead = viewAhead(session);
    let moving = false;
    let waiting: { window: WaylandWindow; away: number } | null = null;
    let coarse: { card: Card; away: number } | null = null;
    let large: Card | null = null;
    for (const row of session.rows) {
      for (const window of shownWindows(row)) {
        const rect = worldRect(session, { row, window }, size);
        const away = Math.hypot(rect.x + rect.width / 2 - view.x, rect.y + rect.height / 2 - view.y);
        const card = session.cards.get(window.id);
        if (!card) {
          const due = isDue(session, size, { row, window }, nowMs);
          moving ||= !due && !session.leaving;
          if (due && row.appear.value > 0 && outside(view, size, rect) < 0 && away < (waiting?.away ?? Infinity)) {
            waiting = { window, away };
          }
          continue;
        }
        if (outside(view, size, rect) > KEEP && outside(ahead, size, rect) > KEEP) {
          session.cards.delete(window.id);
          continue;
        }
        const picked = !session.leaving && session.selected.window === window;
        card.lift.to(picked ? 1 : 0);
        moving = card.appear.step(dt) || moving;
        moving = card.lift.step(dt) || moving;
        moving = card.shiftX.step(dt) || moving;
        moving = card.shiftY.step(dt) || moving;
        if (!card.full && ahead.zoom > 0.6 && outside(ahead, size, rect) < 0 && away < (coarse?.away ?? Infinity)) {
          coarse = { card, away };
        }
        const halvings = halvingsAt(view.zoom, card.full ? 1 : 0.5);
        if (card.halvings < halvings) {
          large ??= card;
        } else {
          card.halvings = halvings;
        }
      }
    }
    const wallpaperHalvings = halvingsAt(view.zoom, 1);
    if (!session.backdrop) {
      session.backdrop = true;
      moving = true;
    } else if (waiting && session.cards.size < MAX_WINDOWS) {
      const card = newCard(0);
      card.appear.to(1);
      // Drawn from this frame on: in the next one it is another's turn.
      card.appear.step(dt);
      session.cards.set(waiting.window.id, card);
      moving = true;
    } else if (coarse) {
      // The view goes in close: the half resolution would show.
      coarse.card.full = true;
      moving = true;
    } else if (session.wallpaperHalvings < wallpaperHalvings) {
      session.wallpaperHalvings += 1;
      moving = true;
    } else if (large) {
      large.halvings += 1;
      moving = true;
    }
    session.wallpaperHalvings = Math.min(session.wallpaperHalvings, wallpaperHalvings);
    return moving;
  }

  // ---- Opening and closing.

  function open(outputName: string, followFingers = false) {
    const size = sizeOf(outputName);
    if (!size) {
      return;
    }
    const existing = current.peek();
    if (existing) {
      if (existing.leaving && existing.output === outputName) {
        reopen(existing, size);
      }
      return;
    }
    const workspaces = wm.workspacesOn(outputName);
    const home = workspaces.find((workspace) => workspace.isActive());
    if (!home) {
      return;
    }
    // Windows on their way between workspaces would be drawn on their way.
    wm.settleWorkspaces(outputName);
    const rows = workspaces.map((workspace, index): Row => ({
      workspace,
      y: Math.round(index * size.height * (1 + ROW_GAP)),
      appear: new SpringValue(workspace === home ? 1 : 0, POP),
    }));
    const homeRow = rows.find((row) => row.workspace === home) as Row;
    const start = rowView(homeRow, size);
    const session: Session = {
      output: outputName,
      rows,
      home,
      origin: homeRow,
      openedAtMs: Number.POSITIVE_INFINITY,
      cards: new Map(),
      wallpaperHalvings: 0,
      backdrop: false,
      camera: {
        x: new SpringValue(start.x, MOVE, 0.05),
        y: new SpringValue(start.y, MOVE, 0.05),
        zoom: new SpringValue(1, ENTER, 0.00005),
      },
      coasting: { x: false, y: false },
      gesture: null,
      selected: { row: homeRow, window: null },
      raised: null,
      frame: newEdges(),
      byKeys: new SpringValue(0, FADE),
      aim: { row: homeRow, window: null },
      goal: newEdges(),
      frameAlpha: new SpringValue(0, FADE),
      depth: new SpringValue(0, FADE),
      leaving: false,
      leaveTo: homeRow,
      grab: null,
      poll: null,
      keyRepeat: null,
      lastTickMs: null,
      ticks: 0,
      settleUntilMs: 0,
      settleRequested: false,
      press: null,
      unlisten: () => undefined,
    };
    const windows = shownWindows(homeRow);
    const focused =
      windows.find((window) => window.isFocused()) ??
      wm.listWindowsByRecentUse().find((window) => windows.includes(window));
    session.selected = { row: homeRow, window: focused ?? null };
    session.aim = session.selected;
    aimFrame(session, size, true);
    // What is on screen now is drawn from the first frame on, as it is.
    for (const window of windows) {
      const screen = toScreen(start, size, worldRect(session, { row: homeRow, window }, size));
      if (
        screen.x < size.width &&
        screen.y < size.height &&
        screen.x + screen.width > 0 &&
        screen.y + screen.height > 0
      ) {
        session.cards.set(window.id, { ...newCard(1), full: true });
      }
    }
    const settle = () => {
      session.settleRequested = true;
      ensureTicking(session);
    };
    const stops = [
      COMPOSITOR.event.onOpen(settle),
      COMPOSITOR.event.onFirstCommit(settle),
      COMPOSITOR.event.onStartClose(settle),
      COMPOSITOR.event.onClose(settle),
      COMPOSITOR.event.onOutputChange(settle),
    ];
    session.unlisten = () => stops.forEach((stop) => stop());
    blurFade?.cancel();
    blurFade = null;
    setBackdropStrength(0);
    setBlurSuspended(true);
    grabInput(session);
    setCurrent(session);
    enter(session, size, followFingers);
  }

  /** Opened again on its way out. */
  function reopen(session: Session, size: Size) {
    session.leaving = false;
    session.home = session.leaveTo.workspace;
    grabInput(session);
    enter(session, size, false);
  }

  function enter(session: Session, size: Size, followFingers: boolean) {
    const row = session.rows.find((row) => row.workspace === session.home) ?? session.selected.row;
    const target = { ...rowView(row, size), zoom: OVERVIEW_ZOOM };
    session.frameAlpha.to(1);
    session.depth.to(1);
    if (followFingers) {
      session.gesture = { kind: "follow", from: viewNow(session), to: target, progress: 0, opening: true };
      ensureTicking(session);
    } else {
      moveView(session, target, ENTER);
    }
  }

  /** Goes to `target` (`null`: back to where it was opened). */
  function leave(session: Session, target: Target | null) {
    const size = sizeOf(session.output);
    if (current.peek() !== session || session.leaving) {
      return;
    }
    stopInput(session);
    if (!size) {
      finish(session);
      return;
    }
    const { row, window } = target ?? {
      row: session.rows.find((row) => row.workspace.isActive()) ?? session.selected.row,
      window: null,
    };
    if (target) {
      session.selected = { row, window };
      session.aim = session.selected;
      const before = new Map(shownWindows(row).map((window) => [window.id, rectOf(window)]));
      if (window) {
        // The cursor goes along only to what the keys picked: under the hand it
        // would jump.
        const byKeys = target.clickedAt === undefined && session.byKeys.target === 1;
        wm.activateWindowById(window.id, { instant: true, pan: panOf(target), leaveCursor: !byKeys });
      } else {
        wm.switchWorkspaceTo(session.output, row.workspace.index, { instant: true });
      }
      // A tiled workspace scrolls to the window: slide there instead of jumping.
      for (const other of shownWindows(row)) {
        const from = before.get(other.id);
        const card = session.cards.get(other.id);
        if (from && card) {
          const to = rectOf(other);
          card.shiftX.value += from.x - to.x;
          card.shiftY.value += from.y - to.y;
        }
      }
    }
    session.raised = window?.id ?? null;
    session.leaving = true;
    session.leaveTo = row;
    session.frameAlpha.to(0);
    session.depth.to(0);
    moveView(session, rowView(row, size), LEAVE);
  }

  /** Back to the real desktop, and fade window blur in. */
  function finish(session: Session) {
    session.poll?.cancel();
    session.poll = null;
    stopInput(session);
    session.unlisten();
    if (current.peek() !== session) {
      return;
    }
    setBackdropStrength(0);
    setBlurSuspended(false);
    setCurrent(null);
    let startMs: number | null = null;
    blurFade = createPoll(
      1,
      (handle) => {
        startMs ??= handle.nowMs;
        const linear = Math.min(1, (handle.nowMs - startMs) / BLUR_FADE_MS);
        setBackdropStrength(easeOutCubic(linear));
        if (linear >= 1) {
          handle.cancel();
          blurFade = null;
        }
      },
      { output: () => COMPOSITOR.output.list.find((name) => name === session.output) ?? COMPOSITOR.output.list[0], dirty: "none" },
    );
  }

  // ---- Input.

  function stopInput(session: Session) {
    session.keyRepeat?.cancel();
    session.keyRepeat = null;
    session.gesture = null;
    session.press = null;
    const grab = session.grab;
    session.grab = null;
    grab?.release();
  }

  function grabInput(session: Session) {
    /** Runs `handle` with the screen's size, unless the overview is closing. */
    const live =
      <Event,>(handle: (event: Event, size: Size) => void) =>
      (event: Event) => {
        const size = sizeOf(session.output);
        if (size && !session.leaving && current.peek() === session) {
          handle(event, size);
        }
      };
    session.grab = COMPOSITOR.input.grab({
      onKey: live((event, size) => onKey(session, size, event)),
      onPointerMotion: live((event, size) => onPointerMotion(session, size, event)),
      onPointerButton: live((event, size) => onPointerButton(session, size, event)),
      onScroll: live((event, size) => onScroll(session, size, event)),
      onSwipe: live((event, size) => onSwipe(session, size, event)),
      onPinch: live((event, size) => onPinch(session, size, event)),
      onCancel: () => {
        // The screen locked or a handler failed: drop it at once.
        session.grab = null;
        finish(session);
      },
    });
  }

  const ARROWS: Record<string, [number, number]> = {
    Left: [-1, 0],
    Right: [1, 0],
    Up: [0, -1],
    Down: [0, 1],
  };

  function onKey(session: Session, size: Size, event: InputGrabKeyEvent) {
    const arrow = ARROWS[event.key];
    if (event.state === "released") {
      if (arrow) {
        session.keyRepeat?.cancel();
        session.keyRepeat = null;
      }
      return;
    }
    session.keyRepeat?.cancel();
    session.keyRepeat = null;
    if (arrow) {
      session.gesture = null;
      step(session, size, ...arrow);
      // A grab reports a key once however long it is held.
      let next: number | null = null;
      session.keyRepeat = createPoll(
        16,
        (handle) => {
          next ??= handle.nowMs + KEY_REPEAT.delay;
          if (session.leaving || current.peek() !== session) {
            handle.cancel();
          } else if (handle.nowMs >= next) {
            next = handle.nowMs + KEY_REPEAT.interval;
            step(session, size, ...arrow);
          }
        },
        { output: session.output, dirty: "none" },
      );
      return;
    }
    switch (event.key) {
      case "Return":
      case "KP_Enter":
      case "space":
        leave(session, picked(session));
        break;
      case "Escape":
        leave(session, null);
        break;
      case "o":
        if (event.modifiers.super) {
          leave(session, null);
        }
        break;
    }
  }

  function onPointerMotion(session: Session, size: Size, event: InputGrabPointerMotionEvent) {
    const { press } = session;
    if (press) {
      // Dragging beside the windows moves the view.
      const travelled = Math.hypot(event.position.x - press.at.x, event.position.y - press.at.y);
      if (!press.dragging && !press.target?.window && travelled > DRAG_START_PX) {
        press.dragging = true;
        session.gesture = { kind: "pan", source: "drag", axis: new AxisLock(), speed: new Speed() };
      }
      if (press.dragging && session.gesture?.kind === "pan") {
        pan(session, size, press.last.x - event.position.x, press.last.y - event.position.y, event.timestamp, false);
      }
      press.last = event.position;
      return;
    }
    if (session.gesture) {
      return;
    }
    const target = clicked(session, size, event.position);
    if (target) {
      session.aim = target;
      session.byKeys.to(0);
      if (target.window) {
        select(session, { row: target.row, window: target.window }, "pointer");
      } else {
        ensureTicking(session);
      }
    }
  }

  function onPointerButton(session: Session, size: Size, event: InputGrabPointerButtonEvent) {
    if (event.buttonName !== "left") {
      return;
    }
    if (event.state === "pressed") {
      session.press = {
        at: event.position,
        last: event.position,
        target: clicked(session, size, event.position),
        dragging: false,
      };
      return;
    }
    const press = session.press;
    session.press = null;
    if (press?.dragging) {
      endPan(session);
    } else if (press) {
      leave(session, press.target);
    }
  }

  function onScroll(session: Session, size: Size, event: InputGrabScrollEvent) {
    if (event.source === "wheel" || event.source === "wheelTilt") {
      const sideways = event.deltaX !== 0 || event.modifiers.shift;
      const direction = Math.sign(event.deltaX || event.deltaY);
      if (direction !== 0) {
        step(session, size, sideways ? direction : 0, sideways ? 0 : direction);
      }
      return;
    }
    const lifted = event.deltaX === 0 && event.deltaY === 0;
    if (session.gesture && !(session.gesture.kind === "pan" && session.gesture.source === "scroll")) {
      return;
    }
    if (lifted) {
      endPan(session);
      return;
    }
    session.gesture ??= { kind: "pan", source: "scroll", axis: new AxisLock(), speed: new Speed() };
    pan(session, size, event.deltaX * SCROLL_GAIN, event.deltaY * SCROLL_GAIN, event.timestamp);
  }

  /** Moves the view by screen pixels, with less and less effect beyond the ends. */
  function pan(session: Session, size: Size, dx: number, dy: number, timeMs: number, lock = true) {
    const { gesture, camera } = session;
    if (gesture?.kind !== "pan") {
      return;
    }
    const [x, y] = lock ? gesture.axis.filter(dx, dy) : [dx, dy];
    const zoom = camera.zoom.value;
    const limits = bounds(session, size, zoom);
    const move = (at: number, by: number, low: number, high: number, extent: number) => {
      const beyond = Math.max(0, by < 0 ? low - at : at - high) * zoom;
      return at + by / zoom / (1 + beyond / (extent * 0.08)) ** 2;
    };
    const next = {
      x: move(camera.x.value, x, limits.left, limits.right, size.width),
      y: move(camera.y.value, y, limits.top, limits.bottom, size.height),
      zoom,
    };
    gesture.speed.add(next.x - camera.x.value, next.y - camera.y.value, timeMs);
    setView(session, next);
  }

  function endPan(session: Session) {
    if (session.gesture?.kind !== "pan") {
      return;
    }
    const velocity = session.gesture.speed.get();
    session.gesture = null;
    release(session, velocity);
  }

  function onSwipe(session: Session, size: Size, event: GestureSwipeEvent) {
    if (event.phase === "begin") {
      session.gesture =
        event.fingers >= 4
          ? {
              kind: "follow",
              from: viewNow(session),
              to: rowView(session.selected.row, size),
              progress: 0,
              opening: false,
            }
          : { kind: "pan", source: "swipe", axis: new AxisLock(), speed: new Speed() };
      return;
    }
    if (session.gesture?.kind === "follow") {
      followFingers(session, event);
    } else if (session.gesture?.kind === "pan" && session.gesture.source === "swipe") {
      if (event.phase === "update") {
        // What is under the fingers goes with them.
        pan(session, size, -event.deltaX * SWIPE_GAIN, -event.deltaY * SWIPE_GAIN, event.timestamp);
      } else {
        endPan(session);
      }
    }
  }

  /** Four fingers: up into the overview, down out of it. */
  function followFingers(session: Session, event: GestureSwipeEvent) {
    const { gesture } = session;
    if (gesture?.kind !== "follow") {
      return;
    }
    const { from, to } = gesture;
    const sign = gesture.opening ? -1 : 1;
    if (event.phase === "update") {
      gesture.progress = Math.min(1, Math.max(0, (sign * event.totalY) / FOLLOW_PX));
      const t = gesture.progress;
      setView(session, {
        x: from.x + (to.x - from.x) * t,
        y: from.y + (to.y - from.y) * t,
        zoom: from.zoom + (to.zoom - from.zoom) * t,
      });
      return;
    }
    const speed = event.phase === "cancel" ? 0 : sign * event.velocityY;
    const through =
      event.phase !== "cancel" &&
      (Math.abs(speed) > FLICK_VELOCITY ? speed > 0 : gesture.progress > 0.4);
    session.gesture = null;
    // The springs go on with the speed of the fingers.
    const rate = gesture.progress > 0 && gesture.progress < 1 ? speed / FOLLOW_PX : 0;
    session.camera.x.velocity = (to.x - from.x) * rate;
    session.camera.y.velocity = (to.y - from.y) * rate;
    if (gesture.opening) {
      session.camera.zoom.velocity = (to.zoom - from.zoom) * rate;
      if (through) {
        moveView(session, to, MOVE);
      } else {
        // Going in too fast would overshoot the desktop.
        session.camera.zoom.velocity = 0;
        leave(session, null);
      }
    } else if (through) {
      leave(session, picked(session));
    } else {
      moveView(session, from);
    }
  }

  function onPinch(session: Session, size: Size, event: GesturePinchEvent) {
    const { camera } = session;
    if (event.phase === "begin") {
      const at = event.position ?? COMPOSITOR.cursor.getPosition();
      const origin = COMPOSITOR.output.get(session.output)?.position ?? { x: 0, y: 0 };
      if (at) {
        session.gesture = {
          kind: "pinch",
          zoom: camera.zoom.value,
          anchor: toWorld(session, size, at),
          at: { x: at.x - origin.x - size.width / 2, y: at.y - origin.y - size.height / 2 },
        };
        setView(session, viewNow(session));
      }
      return;
    }
    if (session.gesture?.kind !== "pinch") {
      return;
    }
    const { zoom: start, anchor, at } = session.gesture;
    if (event.phase === "update") {
      const wanted = start * event.scale;
      const zoom = Math.min(1, wanted < MIN_ZOOM ? MIN_ZOOM * (wanted / MIN_ZOOM) ** 0.3 : wanted);
      setView(session, { x: anchor.x - at.x / zoom, y: anchor.y - at.y / zoom, zoom });
      return;
    }
    session.gesture = null;
    const view = viewNow(session);
    if (event.phase === "end" && view.zoom > ENTER_ZOOM && view.zoom > start) {
      const cursor = event.position ?? COMPOSITOR.cursor.getPosition();
      const under = cursor ? clicked(session, size, cursor) : null;
      leave(session, under ?? { row: nearestRow(session, size, view.y), window: null });
      return;
    }
    const zoom = Math.max(MIN_ZOOM, view.zoom);
    const limits = bounds(session, size, zoom);
    moveView(session, {
      x: Math.min(limits.right, Math.max(limits.left, view.x)),
      y: Math.min(limits.bottom, Math.max(limits.top, view.y)),
      zoom,
    });
  }

  function onGestureSwipe(event: GestureSwipeEvent): boolean {
    if (event.phase === "begin") {
      opening = event.fingers === 4 && !current.peek() ? { decided: false, ours: false } : null;
      return false;
    }
    if (!opening) {
      // The rest of a swipe that began on the desktop: nothing moves behind the overview.
      return current.peek() !== null;
    }
    if (!opening.decided && Math.hypot(event.totalX, event.totalY) >= FOLLOW_START_PX) {
      opening.decided = true;
      if (-event.totalY > Math.abs(event.totalX)) {
        // Began before the overview's grab, so the rest arrives here too.
        opening.ours = true;
        open(event.outputName ?? wm.getCurrentMonitorName(), true);
      }
    }
    const { ours } = opening;
    if (event.phase === "end" || event.phase === "cancel") {
      opening = null;
    }
    const session = current.peek();
    if (ours && session?.gesture?.kind === "follow" && session.gesture.opening) {
      followFingers(session, event);
    }
    return ours;
  }

  // ---- Drawing.

  /**
   * The view as drawn. While it only moves, everything goes by the same whole
   * number of pixels, so nothing shimmers or shakes against its neighbours.
   */
  function steadyView(session: Session, size: Size, scale: number): View {
    const view = viewNow(session);
    const { zoom } = session.camera;
    const zooming = zoom.value !== zoom.target || (session.gesture && session.gesture.kind !== "pan");
    if (zooming) {
      return view;
    }
    const snap = (at: number, extent: number) => {
      const start = extent / 2 - at * view.zoom;
      return (extent / 2 - Math.round(start * scale) / scale) / view.zoom;
    };
    return { x: snap(view.x, size.width), y: snap(view.y, size.height), zoom: view.zoom };
  }

  function compose(output: OutputInfo): CompositionRenderable | null {
    const session = current();
    if (!session || session.output !== output.name) {
      return null;
    }
    revision();
    const size = outputLogicalSize(output);
    const view = steadyView(session, size, output.scale);
    const wallpaper = halved(session.wallpaperHalvings, {
      key: "overview-wallpaper",
      ...size,
      scale: output.scale,
      content: <Layers layers={["background", "bottom"]} />,
    });
    const backdrop = renderTexture({
      key: "overview-backdrop",
      // Dark and behind everything: half the resolution looks the same.
      scale: output.scale / 2,
      content: (
        <>
          <Layers layers={["background"]} />
          <Solid color={[0, 0, 0, BACKDROP_DIM]} />
        </>
      ),
    });
    const onScreen = (rect: Rect) =>
      rect.x < size.width && rect.y < size.height && rect.x + rect.width > 0 && rect.y + rect.height > 0;
    const shadows: CompositionRenderable[] = [];
    const nodes: CompositionRenderable[] = [];
    const depth = Math.max(0, session.depth.value);
    for (const row of session.rows) {
      const appear = Math.max(0, row.appear.value);
      if (appear === 0) {
        continue;
      }
      const opacity = Math.min(1, appear);
      const screen = appearing(toScreen(view, size, { x: 0, y: row.y, ...size }), size, appear);
      if (onScreen(outset(screen, 64))) {
        shadows.push(
          <Solid
            {...screen}
            color={[0, 0, 0, 0]}
            boxShadow={{ y: 10, blur: 40, color: [0, 0, 0, 0.45 * depth * opacity] }}
          />,
        );
      }
      if (onScreen(screen)) {
        nodes.push(<TextureView texture={wallpaper} {...screen} opacity={opacity} />);
      }
    }
    // On the desktop a window that reaches into the next workspace does not
    // show there: it fades as the view closes in on one.
    const inView = nearestRow(session, size, view.y);
    const neighbour = Math.min(1, Math.max(0, (1 - view.zoom) * 6));
    // After every wallpaper: a tiled row's windows may reach past their own.
    for (const row of rowOrder(session)) {
      const presence = row === inView ? 1 : neighbour;
      for (const window of stacked(session, row)) {
        const card = session.cards.get(window.id);
        if (!card) {
          continue;
        }
        const rect = rectOf(window);
        const appear = Math.max(0, card.appear.value);
        if (appear === 0) {
          continue;
        }
        const place = toScreen(view, size, outset(worldRect(session, { row, window }, size), MARGIN));
        const screen = appearing(scaled(place, 1 + LIFT * card.lift.value), size, appear);
        const texture = halved(card.halvings, {
          key: `overview-${window.id}`,
          width: rect.width + MARGIN * 2,
          height: rect.height + MARGIN * 2,
          // Seen from afar, half the resolution looks the same.
          scale: card.full ? output.scale : output.scale / 2,
          content: (
            <Windows
              windows={[window]}
              offsetX={output.position.x - rect.x + MARGIN}
              offsetY={output.position.y - rect.y + MARGIN}
            />
          ),
        });
        nodes.push(<TextureView texture={texture} {...screen} opacity={Math.min(1, appear) * presence} />);
      }
    }
    const frameAlpha = Math.min(1, Math.max(0, session.frameAlpha.value));
    const pickAlpha = FRAME.alpha * frameAlpha * Math.min(1, Math.max(0, session.byKeys.value));
    const around = ({ left, top, right, bottom }: Edges, by: number) =>
      outset(
        toScreen(view, size, {
          x: left.value,
          y: top.value,
          width: Math.max(1, right.value - left.value),
          height: Math.max(1, bottom.value - top.value),
        }),
        by,
      );
    return (
      <>
        {session.backdrop ? <TextureView texture={backdrop} /> : null}
        {shadows}
        {nodes}
        {frameAlpha > 0 ? (
          <Solid
            {...around(session.goal, GOAL.distance + GOAL.width)}
            color={[0, 0, 0, 0]}
            borderRadius={GOAL.radius}
            border={{ px: GOAL.width, color: rgbaNow("primary", frameAlpha) }}
            boxShadow={{ blur: GOAL.glow, spread: 1, color: rgbaNow("primary", 0.4 * frameAlpha) }}
          />
        ) : null}
        {pickAlpha > 0 ? (
          <Solid
            {...around(session.frame, FRAME.distance + FRAME.width)}
            color={[0, 0, 0, 0]}
            borderRadius={
              (session.selected.window ? FRAME.windowRadius * view.zoom : 0) + FRAME.distance + FRAME.width
            }
            border={{ px: FRAME.width, color: rgbaNow("primary", pickAlpha) }}
          />
        ) : null}
        <Layers layers={["top", "overlay"]} />
        <LayerPopups />
      </>
    );
  }

  return {
    toggle: (output) => {
      const session = current.peek();
      if (session && !session.leaving) {
        leave(session, null);
      } else {
        open(output);
      }
    },
    compose,
    onGestureSwipe,
    blurSuspended,
    backdropStrength,
  };
}

/**
 * How many times a texture is halved before it is drawn: one of `share` the
 * output's resolution, on a view at `zoom`. Shrinking to less than half in one
 * go skips pixels, and thin lines flicker as the view moves.
 */
function halvingsAt(zoom: number, share: number): number {
  return Math.max(0, Math.floor(Math.log2(share / zoom) + 1e-6));
}

/** A texture at `1 / 2 ** times` of its resolution, by way of the ones between. */
function halved(
  times: number,
  options: Parameters<typeof renderTexture>[0] & { scale: number },
): ReturnType<typeof renderTexture> {
  let texture = renderTexture(options);
  for (let level = 1; level <= times; level += 1) {
    texture = renderTexture({
      ...options,
      key: `${options.key}/${level}`,
      scale: options.scale / 2 ** level,
      content: <TextureView texture={texture} />,
    });
  }
  return texture;
}

function outset(rect: Rect, by: number): Rect {
  return { x: rect.x - by, y: rect.y - by, width: rect.width + by * 2, height: rect.height + by * 2 };
}

/** Something that belongs at `rect` on the screen, `appear` (0 to 1) of the way there. */
function appearing(rect: Rect, size: Size, appear: number): Rect {
  const missing = 1 - appear;
  const from = scaled(rect, 1 - (1 - APPEAR.scale) * missing);
  return {
    ...from,
    x: from.x - (rect.x + rect.width / 2 - size.width / 2) * APPEAR.pull * missing,
    y: from.y - (rect.y + rect.height / 2 - size.height / 2) * APPEAR.pull * missing,
  };
}

/** `rect` scaled about its middle. */
function scaled(rect: Rect, by: number): Rect {
  const width = rect.width * by;
  const height = rect.height * by;
  return {
    x: rect.x + (rect.width - width) / 2,
    y: rect.y + (rect.height - height) / 2,
    width,
    height,
  };
}

/** Keeps a movement that is clearly up and down (or sideways) from drifting. */
class AxisLock {
  private x = 0;
  private y = 0;

  public filter(dx: number, dy: number): [number, number] {
    // What happened a while ago counts less: a gesture may turn.
    this.x = this.x * 0.9 + Math.abs(dx);
    this.y = this.y * 0.9 + Math.abs(dy);
    return [this.x < this.y * 0.4 ? 0 : dx, this.y < this.x * 0.4 ? 0 : dy];
  }
}

/** The speed of the last moments of a movement, per second. */
class Speed {
  private samples: { x: number; y: number; at: number }[] = [];

  public add(x: number, y: number, at: number) {
    this.samples.push({ x, y, at });
    this.samples = this.samples.filter((sample) => at - sample.at < 90);
  }

  public get(): Point {
    const first = this.samples[0];
    const last = this.samples[this.samples.length - 1];
    const seconds = first ? (last.at - first.at) / 1000 : 0;
    if (seconds <= 0) {
      return { x: 0, y: 0 };
    }
    // The first sample's movement came before its time.
    const moved = this.samples.slice(1);
    return {
      x: moved.reduce((sum, sample) => sum + sample.x, 0) / seconds,
      y: moved.reduce((sum, sample) => sum + sample.y, 0) / seconds,
    };
  }
}

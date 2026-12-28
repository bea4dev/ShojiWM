import assert from "node:assert/strict";
import { beforeEach, mock, test } from "node:test";
import {
  installDisplaySettings,
  monitorIds,
  parseDisplaySettings,
  withDisplaySettings,
  type DisplaySettings,
  type DisplaysView,
} from "../packages/config/src/displays";
import type { IpcClient, IpcHandler } from "../packages/shoji_wm/src/ipc";
import type { DisplayConfigDraft, OutputInfo } from "../packages/shoji_wm/src/index";

function output(name: string, more: Partial<OutputInfo> = {}): OutputInfo {
  return {
    name,
    make: "Dell",
    model: "U2720Q",
    serial: `S-${name}`,
    enabled: true,
    resolution: { width: 3840, height: 2160, refreshRate: 60 },
    position: { x: 0, y: 0 },
    scale: 1.5,
    transform: "normal",
    subpixel: "unknown",
    detectedSubpixel: "unknown",
    availableModes: [
      { width: 3840, height: 2160, refreshRate: 60, clockKhz: 594_000 },
      { width: 1920, height: 1080, refreshRate: 60, clockKhz: 148_500 },
    ],
    hdrSupported: false,
    vrrSupported: false,
    ...more,
  };
}

const panel = output("eDP-1", { make: "BOE", model: "NE160", serial: "Unknown" });
const desk = output("DP-1");
const PANEL = "BOE NE160@eDP-1";
const DESK = "Dell U2720Q S-DP-1";
const DEFAULTS: DisplayConfigDraft = {
  "eDP-1": { mode: "extend", resolution: "best", position: "auto", scale: 1.8, vrr: true },
  "DP-1": { mode: "extend", resolution: "best", position: "auto", scale: 1.5 },
};

test("a monitor is known by what it is, and by its connector when that is not enough", () => {
  assert.deepEqual([...monitorIds([panel, desk]).values()], [PANEL, DESK]);
  // Two that say the same of themselves.
  const twins = [output("DP-1", { serial: "0" }), output("DP-2", { serial: "0" })];
  assert.deepEqual(
    [...monitorIds(twins).values()],
    ["Dell U2720Q 0@DP-1", "Dell U2720Q 0@DP-2"],
  );
  const unknown = output("DP-3", { make: "Unknown", model: "Unknown", serial: "Unknown" });
  assert.equal(monitorIds([unknown]).get("DP-3"), "@DP-3");
});

test("settings replace only the fields they name", () => {
  const settings = parseDisplaySettings({
    monitors: { [PANEL]: { scale: 2 }, [DESK]: { transform: "rotate-90" } },
  });
  const draft = withDisplaySettings(DEFAULTS, [panel, desk], settings);
  assert.deepEqual(draft["eDP-1"], { ...DEFAULTS["eDP-1"], scale: 2 });
  assert.deepEqual(draft["DP-1"], { ...DEFAULTS["DP-1"], transform: "rotate-90" });
  const none = parseDisplaySettings(undefined);
  assert.deepEqual(withDisplaySettings(DEFAULTS, [panel, desk], none), DEFAULTS);
});

test("an arrangement holds for its set of monitors only", () => {
  const settings = parseDisplaySettings({
    layouts: [
      {
        monitors: [DESK, PANEL],
        outputs: { [PANEL]: { enabled: false }, [DESK]: { position: { x: 0, y: 0 } } },
      },
    ],
  });
  const both = withDisplaySettings(DEFAULTS, [panel, desk], settings);
  assert.deepEqual(both["eDP-1"], { mode: "disabled" });
  assert.deepEqual((both["DP-1"] as { position: unknown }).position, { x: 0, y: 0 });
  // Unplugged: the panel comes back.
  assert.deepEqual(withDisplaySettings(DEFAULTS, [panel], settings), DEFAULTS);
});

test("an output the config has off can be turned on, and stays off otherwise", () => {
  const off: DisplayConfigDraft = { ...DEFAULTS, "eDP-1": { mode: "disabled" } };
  const scaled = { monitors: { [PANEL]: { scale: 2 } } };
  assert.deepEqual(
    withDisplaySettings(off, [panel, desk], parseDisplaySettings(scaled))["eDP-1"],
    { mode: "disabled" },
  );
  const on = parseDisplaySettings({
    ...scaled,
    layouts: [{ monitors: [PANEL, DESK], outputs: { [PANEL]: { enabled: true } } }],
  });
  assert.deepEqual(withDisplaySettings(off, [panel, desk], on)["eDP-1"], {
    mode: "extend",
    resolution: "best",
    position: "auto",
    scale: 2,
  });
});

test("a monitor mirrors another one that is part of the desktop", () => {
  const mirrored = (source: string, more: object = {}) =>
    parseDisplaySettings({
      monitors: { [PANEL]: { scale: 2 } },
      layouts: [{ monitors: [PANEL, DESK], outputs: { [DESK]: { mirror: source }, ...more } }],
    });
  const picture = { mode: { width: 1920, height: 1080 }, scale: 1.2, transform: "normal" };
  const draft = withDisplaySettings(DEFAULTS, [panel, desk], mirrored(PANEL, { [PANEL]: picture }));
  assert.deepEqual(draft["DP-1"], { mode: "mirror", source: "eDP-1" });
  // What both can show goes over what was chosen for the panel alone.
  assert.deepEqual(draft["eDP-1"], {
    ...DEFAULTS["eDP-1"],
    resolution: { width: 1920, height: 1080 },
    scale: 1.2,
    transform: "normal",
  });
  // Unplugged: the panel is as it was chosen again.
  const alone = withDisplaySettings(DEFAULTS, [panel], mirrored(PANEL, { [PANEL]: picture }));
  assert.deepEqual(alone["eDP-1"], { ...DEFAULTS["eDP-1"], scale: 2 });
  // Nothing to mirror: itself, one that is not there, one that is off, one that is a mirror too.
  for (const settings of [
    mirrored(DESK),
    mirrored("other"),
    mirrored(PANEL, { [PANEL]: { enabled: false } }),
    mirrored(PANEL, { [PANEL]: { mirror: DESK } }),
  ]) {
    assert.deepEqual(
      withDisplaySettings(DEFAULTS, [panel, desk], settings)["DP-1"],
      DEFAULTS["DP-1"],
    );
  }
});

test("hdr and vrr go over what the config says of them", () => {
  const hdrOf = (hdr: boolean | object | undefined, chosen: object) => {
    const draft = { "DP-1": { mode: "extend", hdr } } as DisplayConfigDraft;
    const settings = parseDisplaySettings({ monitors: { [DESK]: chosen } });
    return (withDisplaySettings(draft, [desk], settings)["DP-1"] as { hdr?: unknown }).hdr;
  };
  assert.equal(hdrOf(undefined, { hdr: true }), true);
  assert.equal(hdrOf(true, { hdr: false }), false);
  assert.equal(hdrOf(true, { vrr: true }), true);
  assert.deepEqual(hdrOf({ maxLuminance: 600 }, { hdr: false }), {
    maxLuminance: 600,
    enabled: false,
  });
  assert.deepEqual(hdrOf(undefined, { hdr: true, sdrLuminance: 250 }), {
    sdrLuminance: 250,
    enabled: true,
  });
  assert.deepEqual(hdrOf({ enabled: false }, { sdrLuminance: 250 }), {
    sdrLuminance: 250,
    enabled: false,
  });
  const vrr = parseDisplaySettings({ monitors: { [PANEL]: { vrr: false } } });
  assert.equal((withDisplaySettings(DEFAULTS, [panel], vrr)["eDP-1"] as { vrr: boolean }).vrr, false);
});

test("an output the config does not name is given back when its settings go", () => {
  const other = output("DP-9");
  const none = parseDisplaySettings({});
  assert.equal(withDisplaySettings(DEFAULTS, [other], none)["DP-9"], null);
});

test("nonsense is left out of settings", () => {
  assert.deepEqual(
    parseDisplaySettings({
      monitors: {
        a: { scale: 40, transform: "sideways", mode: { width: 0, height: 5 } },
        b: { scale: "2", transform: "rotate-180", mode: { width: 800, height: 600, refreshRate: -1 } },
        c: 3,
        d: { hdr: "yes", vrr: 1, sdrLuminance: 5 },
      },
      layouts: [4, { monitors: ["a"], outputs: { a: { position: { x: 1.5, y: 0 }, enabled: "no" } } }],
    }),
    {
      monitors: { b: { transform: "rotate-180", mode: { width: 800, height: 600 } } },
      layouts: [{ monitors: ["a"], outputs: {} }],
    } satisfies DisplaySettings,
  );
  assert.deepEqual(parseDisplaySettings("x"), { monitors: {}, layouts: [] });
});

// ---------------------------------------------------------------------------
// Over IPC
// ---------------------------------------------------------------------------

let handlers: Map<string, IpcHandler>;
let disconnect: (client: IpcClient) => void;
let sent: DisplaysView[];
let reconfigured: number;
let woken: number;

const client = (id: number): IpcClient => ({ id, send: () => {} });

function install() {
  handlers = new Map();
  sent = [];
  reconfigured = 0;
  woken = 0;
  const connected = [panel, desk];
  const controller = installDisplaySettings(
    {
      handle: (method, handler) => void handlers.set(method, handler),
      broadcast: (event, payload) => {
        assert.equal(event, "displays.changed");
        sent.push(payload as DisplaysView);
      },
      onDisconnect: (listener) => {
        disconnect = listener;
        return () => {};
      },
    },
    {
      connected: () => connected,
      reconfigure: () => {
        reconfigured += 1;
        controller.overlay(DEFAULTS, connected);
      },
      wake: () => void (woken += 1),
    },
  );
  controller.overlay(DEFAULTS, connected);
  const call = (method: string, params?: unknown, from = 1) =>
    handlers.get(method)!(params, client(from)) as DisplaysView;
  const scaleNow = () =>
    (controller.overlay(DEFAULTS, connected)["eDP-1"] as { scale?: number }).scale;
  return { controller, call, scaleNow };
}

const scaled = (scale: number) => ({ monitors: { [PANEL]: { scale } } });

beforeEach(() => mock.timers.reset());

test("the view names the defaults and the mode as the panel has it", () => {
  const { call } = install();
  const view = call("displays.get");
  assert.equal(view.trial, null);
  assert.deepEqual(
    view.outputs.map((o) => [o.name, o.id, o.defaults.scale, o.defaults.mode]),
    [
      ["eDP-1", PANEL, 1.8, null],
      ["DP-1", DESK, 1.5, null],
    ],
  );
  const upright = output("DP-1", {
    transform: "rotate-90",
    resolution: { width: 2160, height: 3840, refreshRate: 60 },
  });
  const turned = installDisplaySettings(
    {
      handle: (method, handler) => void handlers.set(method, handler),
      broadcast: () => {},
      onDisconnect: () => () => {},
    },
    { connected: () => [upright], reconfigure: () => {}, wake: () => {} },
  );
  turned.overlay({}, [upright]);
  assert.deepEqual(call("displays.get").outputs[0]!.mode, {
    width: 3840,
    height: 2160,
    refreshRate: 60,
  });
});

test("the view tells what a monitor can do", () => {
  const { call } = install();
  assert.deepEqual(
    call("displays.get").outputs.map((o) => [o.hdr, o.vrr]),
    [[null, null], [null, null]],
  );
  const able = output("DP-1", {
    hdrSupported: true,
    hdrCapabilities: { pq: true, hlg: false, maxLuminance: 616 },
    vrrSupported: true,
  });
  const views = new Map<string, IpcHandler>();
  const controller = installDisplaySettings(
    {
      handle: (method, handler) => void views.set(method, handler),
      broadcast: () => {},
      onDisconnect: () => () => {},
    },
    { connected: () => [able], reconfigure: () => {}, wake: () => {} },
  );
  controller.overlay({ "DP-1": { hdr: { sdrLuminance: 250 } } }, [able]);
  const view = views.get("displays.get")!(undefined, client(1)) as DisplaysView;
  assert.deepEqual(view.outputs[0]!.hdr, { enabled: true, sdrLuminance: 250, maxLuminance: 616 });
  assert.deepEqual(view.outputs[0]!.vrr, { enabled: false });
  assert.equal(view.outputs[0]!.defaults.hdr, true);
});

test("settings are used at once, and the same ones again change nothing", () => {
  const { controller, call, scaleNow } = install();
  call("displays.apply", { settings: scaled(2) });
  assert.equal(scaleNow(), 2);
  assert.equal(reconfigured, 1);
  call("displays.apply", { settings: scaled(2) });
  assert.equal(reconfigured, 1);
  assert.deepEqual(controller.snapshot().monitors, { [PANEL]: { scale: 2 } });
});

test("settings that are tried go back in time unless they are kept", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const { controller, call, scaleNow } = install();
  assert.equal(
    call("displays.apply", { settings: scaled(2), confirmMs: 1000 }).trial?.remainingMs,
    1000,
  );
  assert.equal(scaleNow(), 2);
  assert.deepEqual(controller.snapshot().monitors, {}, "a reload does not keep them");
  mock.timers.tick(999);
  assert.equal(scaleNow(), 2);
  mock.timers.tick(1);
  assert.equal(scaleNow(), 1.8);
  assert.equal(woken, 1);
  assert.equal(sent.at(-1)!.trial, null);

  call("displays.apply", { settings: scaled(2), confirmMs: 1000 });
  assert.equal(call("displays.keep").trial, null);
  mock.timers.tick(5000);
  assert.equal(scaleNow(), 2);

  // Trying twice goes back to before both.
  call("displays.apply", { settings: scaled(2.5), confirmMs: 1000 });
  call("displays.apply", { settings: scaled(3), confirmMs: 1000 });
  call("displays.revert");
  assert.equal(scaleNow(), 2);
});

test("settings go back when the client trying them is gone", () => {
  mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const { call, scaleNow } = install();
  call("displays.apply", { settings: scaled(2), confirmMs: 1000 }, 7);
  disconnect(client(8));
  assert.equal(scaleNow(), 2, "another client");
  disconnect(client(7));
  assert.equal(scaleNow(), 1.8);
});

test("clients are told once of each change", () => {
  const { controller, call } = install();
  controller.outputsChanged();
  controller.outputsChanged();
  assert.equal(sent.length, 1);
  call("displays.apply", { settings: scaled(2) });
  assert.equal(sent.length, 1, "until the outputs have changed, there is nothing new");
});

test("a reload keeps the settings", () => {
  const { controller, scaleNow } = install();
  controller.restore(undefined);
  assert.equal(scaleNow(), 1.8);
  controller.restore(parseDisplaySettings(scaled(2)));
  assert.equal(scaleNow(), 2);
});

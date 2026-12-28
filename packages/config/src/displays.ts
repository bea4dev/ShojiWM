// Display settings a shell can change while the session runs, laid over what
// `COMPOSITOR.output.configure` says (./index.tsx). That stays the default:
// only what was chosen in the shell is replaced, field by field, and taking a
// choice back brings the default back.
//
// Any client of the config's IPC socket can use it; shoji-bar-4's display
// settings do. Without such a client nothing here changes anything.
//
//   displays.get      -> DisplaysView                              (request)
//   displays.apply    { settings, confirmMs? } -> DisplaysView     (request)
//   displays.keep     -> DisplaysView                              (request)
//   displays.revert   -> DisplaysView                              (request)
//   displays.changed  DisplaysView                                 (broadcast)
//
// The client keeps the settings (a config has no files of its own) and sends
// all of them when it connects. They name monitors by what they are rather than
// by connector, and hold an arrangement for each set of monitors, so what is
// plugged in later gets its settings without asking the client.
//
// With `confirmMs` the settings are only tried: unless `displays.keep` comes in
// time, the ones before come back. That is done here rather than in the client,
// so that it happens also when nothing can be seen or the client is gone.
import {
  COMPOSITOR,
  type DisplayConfigDraft,
  type OutputConfigEntry,
  type OutputInfo,
  type OutputMode,
} from "shoji_wm";
import { wakeRust, type IpcClient, type IpcServer } from "shoji_wm/ipc";

type OutputTransform = OutputInfo["transform"];
type OutputExtendConfigEntry = Exclude<
  OutputConfigEntry,
  { mode: "disabled" } | { mode: "mirror" }
>;

const TRANSFORMS: readonly OutputTransform[] = [
  "normal",
  "rotate-90",
  "rotate-180",
  "rotate-270",
  "flipped",
  "flipped-90",
  "flipped-180",
  "flipped-270",
];

/** Scales outside of this make a desktop nobody can use to set it back. */
const MIN_SCALE = 0.5;
const MAX_SCALE = 4;
/** The SDR white `hdr.sdrLuminance` takes, in cd/m². */
const MIN_SDR_LUMINANCE = 10;
const MAX_SDR_LUMINANCE = 1000;
/** The longest a client may try settings for. */
const MAX_CONFIRM_MS = 120_000;

/** How a picture is put on a monitor. */
export interface PictureSettings {
  /** The physical mode, before `transform`. */
  mode?: { width: number; height: number; refreshRate?: number };
  scale?: number;
  transform?: OutputTransform;
}

/** What was chosen for a monitor, wherever it is plugged in. */
export interface MonitorSettings extends PictureSettings {
  hdr?: boolean;
  /** What SDR white is shown at in HDR, in cd/m². */
  sdrLuminance?: number;
  vrr?: boolean;
}

/**
 * What was chosen for a monitor among a set of them. The picture goes over the
 * one of `MonitorSettings`: a monitor that others mirror needs a mode that they
 * have too, which it shall not keep once they are gone.
 */
export interface LayoutEntry extends PictureSettings {
  enabled?: boolean;
  /** The id of the monitor it shows the same as, instead of being part of the desktop. */
  mirror?: string;
  /** The top left corner in the desktop, in logical pixels. */
  position?: { x: number; y: number };
}

export interface DisplayLayout {
  /** The ids of all the monitors that are connected, in any order. */
  monitors: string[];
  /** By monitor id. */
  outputs: Record<string, LayoutEntry>;
}

export interface DisplaySettings {
  /** By monitor id. */
  monitors: Record<string, MonitorSettings>;
  layouts: DisplayLayout[];
}

/** An output as clients are shown it. */
export interface DisplayView {
  /** The connector, like `DP-1`. */
  name: string;
  /** What the settings call the monitor. */
  id: string;
  make: string;
  model: string;
  enabled: boolean;
  /** The name of the output it mirrors. */
  mirrors: string | null;
  /** The physical mode it is in, whatever way it is turned. */
  mode: { width: number; height: number; refreshRate: number } | null;
  modes: { width: number; height: number; refreshRate: number }[];
  position: { x: number; y: number };
  scale: number;
  transform: OutputTransform;
  /** `null` where the monitor has none, as far as the compositor can tell. */
  hdr: {
    enabled: boolean;
    /** The SDR white that is set, in cd/m²; `null` for the compositor's choice. */
    sdrLuminance: number | null;
    /** The peak the monitor says it has. */
    maxLuminance: number | null;
  } | null;
  /** `null` where the monitor doesn't take a variable refresh rate. */
  vrr: { enabled: boolean } | null;
  /** What the config says without the settings; `null` where it says nothing. */
  defaults: {
    enabled: boolean;
    /** `null` for the best there is. */
    mode: { width: number; height: number; refreshRate?: number } | null;
    scale: number | null;
    transform: OutputTransform;
    /** `null` for wherever the compositor puts it. */
    position: { x: number; y: number } | null;
    /** The name of the output it mirrors. */
    mirrors: string | null;
    hdr: boolean;
    sdrLuminance: number | null;
    vrr: boolean;
  };
}

export interface DisplaysView {
  outputs: DisplayView[];
  /** While settings are being tried: how long until they are taken back. */
  trial: { remainingMs: number } | null;
}

function record(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function positiveInteger(value: unknown): number | undefined {
  return Number.isInteger(value) && (value as number) > 0 ? (value as number) : undefined;
}

function pictureSettings(from: Record<string, unknown>): PictureSettings {
  const picture: PictureSettings = {};
  const mode = record(from.mode);
  const width = positiveInteger(mode?.width);
  const height = positiveInteger(mode?.height);
  if (width && height) {
    const refreshRate = Number(mode?.refreshRate);
    picture.mode =
      Number.isFinite(refreshRate) && refreshRate > 0
        ? { width, height, refreshRate }
        : { width, height };
  }
  if (
    typeof from.scale === "number" &&
    from.scale >= MIN_SCALE &&
    from.scale <= MAX_SCALE
  ) {
    picture.scale = from.scale;
  }
  if (TRANSFORMS.includes(from.transform as OutputTransform)) {
    picture.transform = from.transform as OutputTransform;
  }
  return picture;
}

/**
 * Settings from outside. What makes no sense is left out rather than refused:
 * the rest of the settings is still good, and the default takes its place.
 */
export function parseDisplaySettings(value: unknown): DisplaySettings {
  const settings: DisplaySettings = { monitors: {}, layouts: [] };
  const given = record(value);
  for (const [id, raw] of Object.entries(record(given?.monitors) ?? {})) {
    const from = record(raw);
    if (!from) {
      continue;
    }
    const monitor: MonitorSettings = pictureSettings(from);
    if (typeof from.hdr === "boolean") {
      monitor.hdr = from.hdr;
    }
    if (
      typeof from.sdrLuminance === "number" &&
      from.sdrLuminance >= MIN_SDR_LUMINANCE &&
      from.sdrLuminance <= MAX_SDR_LUMINANCE
    ) {
      monitor.sdrLuminance = from.sdrLuminance;
    }
    if (typeof from.vrr === "boolean") {
      monitor.vrr = from.vrr;
    }
    if (Object.keys(monitor).length > 0) {
      settings.monitors[id] = monitor;
    }
  }
  for (const raw of Array.isArray(given?.layouts) ? given.layouts : []) {
    const from = record(raw);
    if (!Array.isArray(from?.monitors)) {
      continue;
    }
    const outputs: Record<string, LayoutEntry> = {};
    for (const [id, rawEntry] of Object.entries(record(from.outputs) ?? {})) {
      const given = record(rawEntry);
      const entry: LayoutEntry = given ? pictureSettings(given) : {};
      if (typeof given?.enabled === "boolean") {
        entry.enabled = given.enabled;
      }
      if (typeof given?.mirror === "string") {
        entry.mirror = given.mirror;
      }
      const position = record(given?.position);
      if (Number.isInteger(position?.x) && Number.isInteger(position?.y)) {
        entry.position = { x: position!.x as number, y: position!.y as number };
      }
      if (Object.keys(entry).length > 0) {
        outputs[id] = entry;
      }
    }
    settings.layouts.push({ monitors: from.monitors.map(String), outputs });
  }
  return settings;
}

/** A part of an EDID, "" when it says nothing. */
function known(part: string | undefined): string {
  const trimmed = part?.trim() ?? "";
  return trimmed === "Unknown" ? "" : trimmed;
}

/**
 * What the settings call each output, by its name: make, model and serial
 * number, which stay the same whatever it is plugged into. A monitor that
 * can't be told from another by them gets its connector as well.
 */
export function monitorIds(connected: readonly OutputInfo[]): Map<string, string> {
  const identity = new Map<string, string>();
  const count = new Map<string, number>();
  for (const output of connected) {
    const id = [output.make, output.model, output.serial].map(known).filter(Boolean).join(" ");
    identity.set(output.name, id);
    count.set(id, (count.get(id) ?? 0) + 1);
  }
  const ids = new Map<string, string>();
  for (const output of connected) {
    const id = identity.get(output.name)!;
    const alone = id !== "" && known(output.serial) !== "" && count.get(id) === 1;
    ids.set(output.name, alone ? id : `${id}@${output.name}`);
  }
  return ids;
}

/** The arrangement for exactly these monitors. */
function layoutFor(
  settings: DisplaySettings,
  ids: Iterable<string>,
): DisplayLayout | undefined {
  const key = (list: Iterable<string>) => JSON.stringify([...list].sort());
  const wanted = key(ids);
  return settings.layouts.find((layout) => key(layout.monitors) === wanted);
}

/** `draft` with the settings over it, for what is connected. */
export function withDisplaySettings(
  draft: DisplayConfigDraft,
  connected: readonly OutputInfo[],
  settings: DisplaySettings,
): DisplayConfigDraft {
  const ids = monitorIds(connected);
  const layout = layoutFor(settings, ids.values());
  const placeOf = (output: OutputInfo) => layout?.outputs[ids.get(output.name)!];
  // Whether it is part of the desktop, for others to mirror it.
  const inDesktop = (output: OutputInfo) => {
    const place = placeOf(output);
    return (
      place?.mirror === undefined &&
      (place?.enabled ?? extendEntry(draft[output.name]) !== undefined)
    );
  };
  const result: DisplayConfigDraft = { ...draft };
  for (const output of connected) {
    const id = ids.get(output.name)!;
    const place = placeOf(output);
    const monitor = settings.monitors[id];
    const base = draft[output.name];
    const extended = extendEntry(base);
    if (place?.enabled === false) {
      result[output.name] = { mode: "disabled" };
      continue;
    }
    const source =
      place?.mirror === undefined
        ? undefined
        : connected.find((other) => ids.get(other.name) === place.mirror);
    if (source && inDesktop(source)) {
      result[output.name] = { mode: "mirror", source: source.name };
      if (extended?.subpixel) {
        result[output.name] = { mode: "mirror", source: source.name, subpixel: extended.subpixel };
      }
      continue;
    }
    // With nothing to mirror it is better on by itself than dark.
    if (!extended && place?.enabled !== true && place?.mirror === undefined) {
      // Off, or a mirror, as the config says.
      continue;
    }
    const chosen: OutputExtendConfigEntry = {};
    const mode = place?.mode ?? monitor?.mode;
    if (mode) {
      chosen.resolution = { ...mode };
    }
    const scale = place?.scale ?? monitor?.scale;
    if (scale !== undefined) {
      chosen.scale = scale;
    }
    const transform = place?.transform ?? monitor?.transform;
    if (transform !== undefined) {
      chosen.transform = transform;
    }
    if (monitor?.hdr !== undefined || monitor?.sdrLuminance !== undefined) {
      chosen.hdr = hdrEntry(extended?.hdr, monitor);
    }
    if (monitor?.vrr !== undefined) {
      chosen.vrr = monitor.vrr;
    }
    if (place?.position) {
      chosen.position = { ...place.position };
    }
    if (extended && Object.keys(chosen).length === 0) {
      // The compositor keeps the entry of an output that a later draft leaves
      // out, so say that there is none.
      result[output.name] = base ?? null;
      continue;
    }
    result[output.name] = {
      mode: "extend",
      resolution: "best",
      position: "auto",
      ...extended,
      ...chosen,
    };
  }
  return result;
}

type HdrEntry = OutputExtendConfigEntry["hdr"];

function hdrEnabled(hdr: HdrEntry): boolean {
  return typeof hdr === "object" ? hdr.enabled !== false : hdr === true;
}

/** The SDR white an entry sets; `null` when that is left to the compositor. */
function sdrLuminanceOf(hdr: HdrEntry): number | null {
  return typeof hdr === "object" && typeof hdr.sdrLuminance === "number"
    ? hdr.sdrLuminance
    : null;
}

/** What the config says of HDR (a peak its monitor doesn't tell, say) with the choices over it. */
function hdrEntry(base: HdrEntry, monitor: MonitorSettings): HdrEntry {
  const enabled = monitor.hdr ?? hdrEnabled(base);
  const options = typeof base === "object" ? { ...base } : {};
  if (monitor.sdrLuminance !== undefined) {
    options.sdrLuminance = monitor.sdrLuminance;
  }
  return Object.keys(options).length > 0 ? { ...options, enabled } : enabled;
}

/** The entry of an output that is part of the desktop; `undefined` when it is off or a mirror. */
function extendEntry(
  entry: OutputConfigEntry | null | undefined,
): OutputExtendConfigEntry | undefined {
  if (!entry) {
    return {};
  }
  return entry.mode === "disabled" || entry.mode === "mirror" ? undefined : entry;
}

function sideways(transform: OutputTransform): boolean {
  return transform.endsWith("90") || transform.endsWith("270");
}

function modeView({ width, height, refreshRate }: OutputMode) {
  return { width, height, refreshRate };
}

function defaultsOf(base: OutputConfigEntry | null | undefined): DisplayView["defaults"] {
  const extended = extendEntry(base);
  const entry = extended ?? {};
  return {
    enabled: extended !== undefined,
    mode: typeof entry.resolution === "object" ? { ...entry.resolution } : null,
    scale: entry.scale ?? null,
    transform: entry.transform ?? "normal",
    position: typeof entry.position === "object" ? { ...entry.position } : null,
    mirrors: base?.mode === "mirror" ? base.source : null,
    hdr: hdrEnabled(entry.hdr),
    sdrLuminance: sdrLuminanceOf(entry.hdr),
    vrr: entry.vrr ?? false,
  };
}

function viewOf(
  output: OutputInfo,
  id: string,
  base: OutputConfigEntry | null | undefined,
  entry: OutputConfigEntry | null | undefined,
): DisplayView {
  const turned = sideways(output.transform);
  const mode = output.resolution;
  const now = extendEntry(entry);
  return {
    name: output.name,
    id,
    make: known(output.make),
    model: known(output.model),
    enabled: output.enabled && entry?.mode !== "mirror",
    mirrors: entry?.mode === "mirror" ? entry.source : null,
    mode: mode
      ? {
          width: turned ? mode.height : mode.width,
          height: turned ? mode.width : mode.height,
          refreshRate: mode.refreshRate,
        }
      : null,
    modes: output.availableModes.map(modeView),
    position: { ...output.position },
    scale: output.scale,
    transform: output.transform,
    // The signal that is driven is PQ, which not every HDR monitor takes.
    hdr: output.hdrCapabilities?.pq
      ? {
          enabled: hdrEnabled(now?.hdr),
          sdrLuminance: sdrLuminanceOf(now?.hdr),
          maxLuminance: output.hdrCapabilities.maxLuminance ?? null,
        }
      : null,
    // A compositor older than this says nothing of it.
    vrr: output.vrrSupported === true ? { enabled: now?.vrr ?? false } : null,
    defaults: defaultsOf(base),
  };
}

/** What the settings need from COMPOSITOR; tests pass their own. */
export interface DisplaysEnvironment {
  /** Every connected output, those that are off too. */
  connected(): OutputInfo[];
  reconfigure(): void;
  /** Has the compositor fetch what a timer changed. */
  wake(): void;
}

const compositorEnvironment: DisplaysEnvironment = {
  connected: () => Object.values(COMPOSITOR.output.current),
  reconfigure: () => COMPOSITOR.output.reconfigure(),
  wake: wakeRust,
};

export interface DisplaySettingsController {
  /** To return from `COMPOSITOR.output.configure`: `draft` with the settings over it. */
  overlay(draft: DisplayConfigDraft, connected: readonly OutputInfo[]): DisplayConfigDraft;
  /** Tell the clients; for `COMPOSITOR.event.onOutputChange`. */
  outputsChanged(): void;
  /** The settings to carry over a reload: not ones that are only being tried. */
  snapshot(): DisplaySettings;
  restore(settings: DisplaySettings | undefined): void;
  dispose(): void;
}

export function installDisplaySettings(
  ipc: Pick<IpcServer, "handle" | "broadcast" | "onDisconnect">,
  env: DisplaysEnvironment = compositorEnvironment,
): DisplaySettingsController {
  const none = (): DisplaySettings => ({ monitors: {}, layouts: [] });
  let settings = none();
  let trial:
    | {
        /** What comes back unless the client keeps the new ones. */
        before: DisplaySettings;
        client: number;
        until: number;
        timer: ReturnType<typeof setTimeout>;
      }
    | undefined;
  // The config's own draft and what became of it, as of the last evaluation.
  let base: DisplayConfigDraft = {};
  let applied: DisplayConfigDraft = {};
  let lastSent = "";

  const view = (): DisplaysView => {
    const connected = env.connected();
    const ids = monitorIds(connected);
    return {
      outputs: connected.map((output) =>
        viewOf(output, ids.get(output.name)!, base[output.name], applied[output.name]),
      ),
      trial: trial ? { remainingMs: Math.max(0, trial.until - Date.now()) } : null,
    };
  };

  const broadcast = () => {
    const now = view();
    // The time left is different every time, which is no news.
    const json = JSON.stringify({ ...now, trial: now.trial !== null });
    if (json !== lastSent) {
      lastSent = json;
      ipc.broadcast("displays.changed", now);
    }
  };

  const use = (next: DisplaySettings) => {
    // A client sends its settings each time it connects: the screens don't
    // have to be set anew for the ones they already have.
    const changed = JSON.stringify(next) !== JSON.stringify(settings);
    settings = next;
    if (changed) {
      env.reconfigure();
    }
  };

  const endTrial = (keep: boolean) => {
    if (!trial) {
      return;
    }
    const { before, timer } = trial;
    clearTimeout(timer);
    trial = undefined;
    if (!keep) {
      use(before);
    }
  };

  ipc.handle("displays.get", view);
  ipc.handle("displays.apply", (params, client: IpcClient) => {
    const request = record(params);
    const next = parseDisplaySettings(request?.settings);
    const confirmMs = Math.min(Number(request?.confirmMs) || 0, MAX_CONFIRM_MS);
    // Trying again while trying goes back to what there was before both.
    const before = trial?.before ?? settings;
    if (trial) {
      clearTimeout(trial.timer);
      trial = undefined;
    }
    if (confirmMs > 0) {
      trial = {
        before,
        client: client.id,
        until: Date.now() + confirmMs,
        timer: setTimeout(() => {
          endTrial(false);
          broadcast();
          env.wake();
        }, confirmMs),
      };
    }
    use(next);
    broadcast();
    return view();
  });
  ipc.handle("displays.keep", () => {
    endTrial(true);
    broadcast();
    return view();
  });
  ipc.handle("displays.revert", () => {
    endTrial(false);
    broadcast();
    return view();
  });
  // Whoever could have kept them is gone.
  const unsubscribe = ipc.onDisconnect((client) => {
    if (trial?.client === client.id) {
      endTrial(false);
      broadcast();
    }
  });

  return {
    overlay(draft, connected) {
      base = draft;
      applied = withDisplaySettings(draft, connected, settings);
      return applied;
    },
    outputsChanged: broadcast,
    snapshot: () => trial?.before ?? settings,
    restore(saved) {
      if (saved) {
        use(parseDisplaySettings(saved));
      }
    },
    dispose() {
      if (trial) {
        clearTimeout(trial.timer);
        trial = undefined;
      }
      unsubscribe();
    },
  };
}

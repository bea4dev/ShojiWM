import { PROCESS_CONTROLLER } from "./process";
import type {
  CancelSignal,
  PortalController,
  ScreencastMaxFps,
  ScreencastOptions,
  SourcePickAnswer,
  SourcePickContext,
  SourcePickHandler,
  SourcePickOutput,
  SourcePickRequest,
  SourcePickWindow,
} from "./types";

/** @internal A pick as the compositor sends it. */
export interface RawSourcePickRequest {
  id: number;
  kind: "screencast" | "screenshot";
  appId: string;
  preferWindows: boolean;
  outputs: SourcePickOutput[];
  windows: SourcePickWindow[];
}

type NativeSourcePickResult = (
  id: number,
  kind: "source" | "cancelled" | "unhandled",
  source: string,
) => void;

function nativeSourcePickResult(): NativeSourcePickResult | undefined {
  return (
    globalThis as { __SHOJI_SOURCE_PICK_RESULT__?: NativeSourcePickResult }
  ).__SHOJI_SOURCE_PICK_RESULT__;
}

interface CancelController {
  signal: CancelSignal;
  abort(): void;
}

/** A signal of our own: the runtime has no AbortController. */
export function createCancelController(): CancelController {
  let aborted = false;
  const listeners = new Set<() => void>();
  const signal: CancelSignal = {
    get aborted() {
      return aborted;
    },
    onAbort(listener) {
      if (aborted) {
        listener();
        return () => {};
      }
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  return {
    signal,
    abort() {
      if (aborted) return;
      aborted = true;
      for (const listener of [...listeners]) {
        try {
          listener();
        } catch (error) {
          console.error("[shoji_wm] cancel listener failed:", error);
        }
      }
      listeners.clear();
    },
  };
}

let handler: SourcePickHandler | undefined;
/** Starts true: a reloaded config has to replace what the last one set. */
let configChanged = true;
let screencast: Readonly<ScreencastOptions> = Object.freeze({ maxFps: "auto" });
/** Picks the handler has not answered, by id. */
const activePicks = new Map<number, CancelController>();

/** @internal Whether the compositor should send picks. */
export function hasSourcePickHandler(): boolean {
  return handler !== undefined;
}

/** @internal How often the portal captures for a screencast. */
export function screencastMaxFps(): ScreencastMaxFps {
  return screencast.maxFps ?? "auto";
}

/** @internal Whether either changed since the last event config. */
export function takePortalConfigChanged(): boolean {
  const changed = configChanged;
  configChanged = false;
  return changed;
}

function pickerJson(raw: RawSourcePickRequest): string {
  const sources = [
    ...raw.outputs.map((output) => ({
      id: output.name,
      kind: "output",
      name: output.name,
      description: output.description,
      x: output.x,
      y: output.y,
      width: output.width,
      height: output.height,
      refresh_mhz: output.refreshMhz,
    })),
    ...raw.windows.map((window) => ({
      id: window.id,
      kind: "window",
      title: window.title,
      app_id: window.appId,
      toplevel_identifier: window.toplevelIdentifier,
    })),
  ];
  return `${JSON.stringify({
    app_id: raw.appId,
    prefer: raw.preferWindows ? "window" : "screen",
    sources,
  })}\n`;
}

function toRequest(raw: RawSourcePickRequest): SourcePickRequest {
  const outputs = raw.outputs.map((output) => Object.freeze({ ...output }));
  const windows = raw.windows.map((window) => Object.freeze({ ...window }));
  return Object.freeze({
    id: raw.id,
    kind: raw.kind,
    appId: raw.appId,
    prefer: raw.preferWindows ? "window" : "screen",
    outputs: Object.freeze(outputs),
    windows: Object.freeze(windows),
    toPickerJson: () => pickerJson(raw),
  } satisfies SourcePickRequest);
}

function isOffered(request: SourcePickRequest, id: string): boolean {
  return (
    request.outputs.some((output) => output.name === id) ||
    request.windows.some((window) => window.id === id)
  );
}

/** @internal The portal asks which source to share. */
export function emitSourcePick(raw: RawSourcePickRequest): void {
  const controller = createCancelController();
  activePicks.set(raw.id, controller);
  const answer = (kind: "source" | "cancelled" | "unhandled", source = "") => {
    if (!activePicks.delete(raw.id)) return;
    nativeSourcePickResult()?.(raw.id, kind, source);
  };
  const current = handler;
  if (!current) {
    answer("unhandled");
    return;
  }
  const context: SourcePickContext = Object.freeze({ signal: controller.signal });
  let result: SourcePickAnswer | Promise<SourcePickAnswer>;
  try {
    result = current(toRequest(raw), context);
  } catch (error) {
    console.error("[shoji_wm] onSourcePick handler failed:", error);
    answer("unhandled");
    return;
  }
  Promise.resolve(result).then(
    (value) => {
      if (value === undefined) answer("unhandled");
      else if (value === null) answer("cancelled");
      else answer("source", String(value));
    },
    (error) => {
      console.error("[shoji_wm] onSourcePick handler failed:", error);
      answer("unhandled");
    },
  );
}

/** @internal The app stopped waiting for pick `id`. */
export function emitSourcePickCancelled(id: number): void {
  const controller = activePicks.get(id);
  if (!controller) return;
  activePicks.delete(id);
  controller.abort();
}

async function runPicker(
  command: string | string[],
  request: SourcePickRequest,
  context?: SourcePickContext,
): Promise<SourcePickAnswer> {
  let result;
  try {
    result = await PROCESS_CONTROLLER.run({
      command,
      stdin: request.toPickerJson(),
      signal: context?.signal,
    });
  } catch (error) {
    console.error("[shoji_wm] source picker could not be started:", error);
    return undefined;
  }
  if (context?.signal.aborted) {
    return null;
  }
  // A shell's "not found" and "not executable": the picker is not there.
  if (result.status === 127 || result.status === 126) {
    console.error(`[shoji_wm] source picker could not be started: ${result.stderr.trim()}`);
    return undefined;
  }
  if (!result.success) {
    return null;
  }
  const chosen = (result.stdout.split("\n", 1)[0] ?? "").trim();
  if (!chosen) {
    return null;
  }
  if (!isOffered(request, chosen)) {
    console.warn(`[shoji_wm] source picker chose ${JSON.stringify(chosen)}, which was not offered`);
    return null;
  }
  return chosen;
}

export const PORTAL_CONTROLLER: PortalController = {
  onSourcePick(next) {
    handler = next;
    configChanged = true;
    return () => {
      if (handler === next) {
        handler = undefined;
        configChanged = true;
      }
    };
  },
  runPicker,
  get screencast() {
    return screencast;
  },
  set screencast(options) {
    const maxFps = options?.maxFps ?? "auto";
    if (maxFps !== "auto" && maxFps !== "max") {
      throw new TypeError(
        `COMPOSITOR.portal.screencast: maxFps must be "auto" or "max", not ${JSON.stringify(maxFps)}`,
      );
    }
    screencast = Object.freeze({ maxFps });
    configChanged = true;
  },
};

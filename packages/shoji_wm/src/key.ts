import type {
  BuiltinShortcuts,
  KeyBindingController,
  KeyBindingEventPhase,
  KeyBindingOptions,
} from "./types";

interface RuntimeKeyBindingConfigEntry {
  id: string;
  shortcut: string;
  on: KeyBindingEventPhase;
  within?: number;
  locked?: boolean;
  repeat?: boolean;
  transparent?: boolean;
  non_consuming?: boolean;
  inhibited?: boolean;
}

type KeyBindingHandler = () => void;

interface KeyBridge {
  isKeyRepeat(): boolean;
}

let bridge: KeyBridge | undefined;

export function installKeyBridge(value: KeyBridge): void { bridge = value; }

let desiredKeyBindingEntries = new Map<string, RuntimeKeyBindingConfigEntry>();
let desiredKeyBindingHandlers = new Map<string, KeyBindingHandler>();
let stagedKeyBindingEntries: Map<string, RuntimeKeyBindingConfigEntry> | null = null;
let stagedKeyBindingHandlers: Map<string, KeyBindingHandler> | null = null;
let desiredBuiltin: BuiltinShortcuts = { quit: true, reload: true };
let stagedBuiltin: BuiltinShortcuts | null = null;
let pendingKeyBindingConfig = false;

/** Whether the config module is being evaluated right now. */
export function isConfigLoading(): boolean {
  return stagedKeyBindingEntries !== null;
}

function setBuiltin(name: keyof BuiltinShortcuts, enabled: boolean): void {
  if (typeof enabled !== "boolean") {
    throw new TypeError(`COMPOSITOR.key.builtin.${name} must be true or false`);
  }
  (stagedBuiltin ?? desiredBuiltin)[name] = enabled;
  if (!stagedBuiltin) {
    pendingKeyBindingConfig = true;
  }
}

const builtinShortcuts: BuiltinShortcuts = {
  get quit() {
    return (stagedBuiltin ?? desiredBuiltin).quit;
  },
  set quit(enabled) {
    setBuiltin("quit", enabled);
  },
  get reload() {
    return (stagedBuiltin ?? desiredBuiltin).reload;
  },
  set reload(enabled) {
    setBuiltin("reload", enabled);
  },
};

function registrationEntriesTarget(): Map<string, RuntimeKeyBindingConfigEntry> {
  return stagedKeyBindingEntries ?? desiredKeyBindingEntries;
}

function registrationHandlersTarget(): Map<string, KeyBindingHandler> {
  return stagedKeyBindingHandlers ?? desiredKeyBindingHandlers;
}

function normalizeShortcut(shortcut: string): string {
  const parts = shortcut
    .split("+")
    .map((part) => part.trim())
    .filter((part) => part.length > 0);

  if (parts.length === 0) {
    throw new Error("key binding shortcut must not be empty");
  }

  return parts.join("+");
}

function normalizePhase(options: KeyBindingOptions | undefined): KeyBindingEventPhase {
  return options?.on ?? "press";
}

function normalizeWithin(within: number): number {
  if (!Number.isFinite(within) || within < 0) {
    throw new Error("key binding `within` must be a non-negative number of milliseconds");
  }
  return Math.round(within);
}

function cloneConfigEntry(
  entry: RuntimeKeyBindingConfigEntry,
): RuntimeKeyBindingConfigEntry {
  return { ...entry };
}

export const KEY_BINDING_CONTROLLER: KeyBindingController = {
  bind(id, shortcut, handler, options) {
    if (!id.trim()) {
      throw new Error("key binding id must not be empty");
    }

    const entry: RuntimeKeyBindingConfigEntry = {
      id,
      shortcut: normalizeShortcut(shortcut),
      on: normalizePhase(options),
      ...(options?.within === undefined ? {} : { within: normalizeWithin(options.within) }),
      ...(options?.locked ? { locked: true } : {}),
      ...(options?.repeat ? { repeat: true } : {}),
      ...(options?.transparent ? { transparent: true } : {}),
      ...(options?.nonConsuming ? { non_consuming: true } : {}),
      ...(options?.inhibited ? { inhibited: true } : {}),
    };

    registrationEntriesTarget().set(id, entry);
    registrationHandlersTarget().set(id, handler);

    if (!stagedKeyBindingEntries) {
      pendingKeyBindingConfig = true;
    }
  },
  get builtin(): BuiltinShortcuts {
    return builtinShortcuts;
  },
  set builtin(value: Partial<BuiltinShortcuts>) {
    const { quit = true, reload = true } = value;
    setBuiltin("quit", quit);
    setBuiltin("reload", reload);
  },
  isRepeat() {
    if (!bridge) throw new Error("Read key repeat after embedded runtime initialization");
    return bridge.isKeyRepeat();
  },
};

export function beginKeyBindingRegistration(): void {
  stagedKeyBindingEntries = new Map();
  stagedKeyBindingHandlers = new Map();
  stagedBuiltin = { quit: true, reload: true };
}

/** The config failed to load: the built-in shortcuts stay on, whatever it had set so far. */
export function discardBuiltinShortcuts(): void {
  stagedBuiltin = { quit: true, reload: true };
}

export function commitKeyBindingRegistration(): void {
  if (!stagedKeyBindingEntries || !stagedKeyBindingHandlers) {
    return;
  }

  desiredKeyBindingEntries = stagedKeyBindingEntries;
  desiredKeyBindingHandlers = stagedKeyBindingHandlers;
  desiredBuiltin = stagedBuiltin ?? desiredBuiltin;
  stagedKeyBindingEntries = null;
  stagedKeyBindingHandlers = null;
  stagedBuiltin = null;
  pendingKeyBindingConfig = true;
}

export function takePendingKeyBindingConfig():
  | { entries: RuntimeKeyBindingConfigEntry[]; builtin: BuiltinShortcuts }
  | undefined {
  if (!pendingKeyBindingConfig) {
    return undefined;
  }

  pendingKeyBindingConfig = false;
  return {
    entries: Array.from(desiredKeyBindingEntries.values())
      .sort((left, right) => left.id.localeCompare(right.id))
      .map(cloneConfigEntry),
    builtin: { ...desiredBuiltin },
  };
}

export function invokeKeyBinding(bindingId: string): boolean {
  const handler = desiredKeyBindingHandlers.get(bindingId);
  if (!handler) {
    return false;
  }

  handler();
  return true;
}

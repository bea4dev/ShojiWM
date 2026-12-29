import { isConfigLoading } from "./key";

type Native = { __SHOJI_QUIT__?: () => void; __SHOJI_RELOAD__?: () => void };

function assertLoaded(name: string): void {
  // Reloading from there would never end, and a config still being tried must
  // not end the session.
  if (isConfigLoading()) {
    throw new Error(
      `COMPOSITOR.${name}() cannot be called while the config loads; call it from a handler`,
    );
  }
}

export function quitCompositor(): void {
  assertLoaded("quit");
  (globalThis as Native).__SHOJI_QUIT__?.();
}

export function reloadConfig(): void {
  assertLoaded("reload");
  (globalThis as Native).__SHOJI_RELOAD__?.();
}

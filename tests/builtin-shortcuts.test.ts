import assert from "node:assert/strict";
import { test } from "node:test";
import { quitCompositor, reloadConfig } from "../packages/shoji_wm/src/control";
import {
  KEY_BINDING_CONTROLLER as key,
  beginKeyBindingRegistration,
  commitKeyBindingRegistration,
  discardBuiltinShortcuts,
  takePendingKeyBindingConfig,
} from "../packages/shoji_wm/src/key";

function load(config: () => void) {
  beginKeyBindingRegistration();
  config();
  commitKeyBindingRegistration();
  return takePendingKeyBindingConfig()?.builtin;
}

test("the built-in shortcuts are on unless the config turns them off", () => {
  assert.deepEqual(load(() => {}), { quit: true, reload: true });
  assert.deepEqual(load(() => { key.builtin = { quit: false }; }), { quit: false, reload: true });
  assert.deepEqual(load(() => { key.builtin.reload = false; }), { quit: true, reload: false });
  // Nothing is left from the load before.
  assert.deepEqual(load(() => {}), { quit: true, reload: true });
  // An assignment replaces the one before it.
  assert.deepEqual(
    load(() => { key.builtin = { quit: false }; key.builtin = { reload: false }; }),
    { quit: true, reload: false },
  );
});

test("a change after the load is sent on its own", () => {
  load(() => {});
  assert.equal(takePendingKeyBindingConfig(), undefined);
  key.builtin.quit = false;
  assert.equal(key.builtin.quit, false);
  assert.deepEqual(takePendingKeyBindingConfig()?.builtin, { quit: false, reload: true });
});

test("only true and false are accepted", () => {
  assert.throws(() => { key.builtin.quit = "off" as unknown as boolean; }, TypeError);
});

test("a config that fails to load leaves them on", () => {
  assert.deepEqual(
    load(() => { key.builtin = { quit: false, reload: false }; discardBuiltinShortcuts(); }),
    { quit: true, reload: true },
  );
});

test("quit and reload are for handlers, not for the load itself", () => {
  const calls: string[] = [];
  Object.assign(globalThis, {
    __SHOJI_QUIT__: () => calls.push("quit"),
    __SHOJI_RELOAD__: () => calls.push("reload"),
  });
  load(() => {
    assert.throws(quitCompositor, /while the config loads/);
    assert.throws(reloadConfig, /while the config loads/);
  });
  assert.deepEqual(calls, []);
  reloadConfig();
  quitCompositor();
  assert.deepEqual(calls, ["reload", "quit"]);
});

import assert from "node:assert/strict";
import { test } from "node:test";
import { Scene3D, serializeOutputComposition, signal } from "../packages/shoji_wm/src/index";
import type { Scene3DOptimizeOptions } from "../packages/shoji_wm/src/index";
import { jsx } from "../packages/shoji_wm/src/jsx-runtime";

const IDENTITY = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1] as const;
const camera = { projection: [...IDENTITY], view: [...IDENTITY] } as never;

function optimizeOf(props: { optimize?: unknown }) {
  const plan = serializeOutputComposition(jsx(Scene3D as never, { camera, ...props } as never) as never);
  const [node] = plan.nodes;
  assert.equal(node.kind, "scene3d");
  return (node as { optimize?: Scene3DOptimizeOptions }).optimize;
}

test("a scene that says nothing leaves the choice to the compositor", () => {
  assert.equal(optimizeOf({}), undefined);
  assert.equal(optimizeOf({ optimize: {} }), undefined);
});

test("frontToBack reaches the plan, also from a signal", () => {
  for (const frontToBack of ["auto", true, false] as const) {
    assert.deepEqual(optimizeOf({ optimize: { frontToBack } }), { frontToBack });
  }
  const [optimize] = signal<Scene3DOptimizeOptions>({ frontToBack: false });
  assert.deepEqual(optimizeOf({ optimize }), { frontToBack: false });
});

test("an unknown frontToBack throws", () => {
  assert.throws(() => optimizeOf({ optimize: { frontToBack: "always" } }), TypeError);
});

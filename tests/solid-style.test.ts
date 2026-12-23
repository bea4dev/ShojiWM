import assert from "node:assert/strict";
import { test } from "node:test";
import { serializeOutputComposition, signal, Solid } from "../packages/shoji_wm/src/index";
import type { SolidBorder, SolidProps } from "../packages/shoji_wm/src/index";
import { jsx } from "../packages/shoji_wm/src/jsx-runtime";

function solid(props: Partial<SolidProps>) {
  const plan = serializeOutputComposition(
    jsx(Solid as never, { color: "#000000", ...props } as never) as never,
  );
  return plan.nodes[0] as unknown as { kind: string; color: number[]; style?: unknown };
}

test("a plain solid carries no style", () => {
  assert.deepEqual(solid({}), { kind: "solid", color: [0, 0, 0, 1] });
  assert.equal(solid({ borderRadius: 0, boxShadow: [] }).style, undefined);
});

test("corners, border and shadows reach the plan with premultiplied colors", () => {
  assert.deepEqual(
    solid({
      borderRadius: 12,
      border: { px: 2, color: [1, 0.5, 0, 0.5] },
      boxShadow: { y: 4, blur: 10, color: [1, 1, 1, 0.25] },
    }).style,
    {
      borderRadius: 12,
      border: { px: 2, color: [0.5, 0.25, 0, 0.5] },
      boxShadow: [{ x: 0, y: 4, blur: 10, spread: 0, color: [0.25, 0.25, 0.25, 0.25] }],
    },
  );
});

test("signals are read, and several shadows keep their order", () => {
  const [border] = signal<SolidBorder | undefined>({ px: 1, color: "#ffffff" });
  const [borderRadius] = signal(3);
  const style = solid({
    border,
    borderRadius,
    boxShadow: [
      { spread: 1, color: "#ff0000" },
      { spread: 2, color: "#00ff00" },
    ],
  }).style as { borderRadius: number; border: unknown; boxShadow: { spread: number }[] };
  assert.equal(style.borderRadius, 3);
  assert.deepEqual(style.border, { px: 1, color: [1, 1, 1, 1] });
  assert.deepEqual(style.boxShadow.map((shadow) => shadow.spread), [1, 2]);
});

test("lengths below zero are taken as zero, ones that are no number throw", () => {
  const style = solid({ borderRadius: -4, border: { px: -1, color: "#ffffff" } }).style;
  assert.deepEqual(style, { borderRadius: 0, border: { px: 0, color: [1, 1, 1, 1] }, boxShadow: [] });
  assert.throws(() => solid({ borderRadius: Number.NaN }));
  assert.throws(() => solid({ boxShadow: { blur: Number.POSITIVE_INFINITY, color: "#ffffff" } }));
});

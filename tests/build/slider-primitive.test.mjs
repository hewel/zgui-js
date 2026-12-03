import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";

const fixture = `
import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { SliderPrimitive } from "@hewel/zgui/primitives";
const [pointerStep, setPointerStep] = createSignal<number | undefined>(1);
const [controlled, setControlled] = createSignal(25);
const [echo, setEcho] = createSignal(false);
let valFn: (() => number) | undefined;
export const log: number[] = [];
export const api = { setPointerStep, setEcho, value: () => valFn?.() };
export function mountUncontrolled(root: NativeNode) {
  log.length = 0; setPointerStep(1);
  return renderApp(() => (
    <SliderPrimitive testId="slider" min={0} max={100} step={5} pointerStep={pointerStep()} defaultValue={20} onValueChange={v => log.push(v)}>
      {({ value, trackRef }) => ((valFn = value), <box testId="track" ref={trackRef} />)}
    </SliderPrimitive>
  ), root);
}
export function mountControlled(root: NativeNode) {
  log.length = 0; setControlled(25); setEcho(false);
  return renderApp(() => (
    <SliderPrimitive testId="slider" min={0} max={100} step={5} value={controlled()} onValueChange={v => { log.push(v); if (echo()) setControlled(v); }} />
  ), root);
}
export const mountInvalid = (root: NativeNode, props: object) => renderApp(() => SliderPrimitive(props as never), root);
`;

const ptr = (h, kind, el, x) =>
  h.dispatch(el, kind, { position: { x, y: 0 }, capturePointer() {}, releasePointer() {} });
const key = (h, el, k, extra = {}) =>
  h.dispatch(el, "KeyDown", { key: k, keyWithoutModifiers: k, ...extra });

test("SliderPrimitive quantizes pointerStep vs keyboard step, clamps bounds, and normalizes AT Change", async t => {
  const mod = await moduleFor(t, fixture);
  const h = createHost();
  globalThis.__zgui = h.host;
  let dispose = mod.mountUncontrolled(h.makeNode("root"));
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const [root, track] = [h.byTestId("slider"), h.byTestId("track")];
  assert.equal(h.stylesheets.size, 0, "SliderPrimitive installs zero stylesheets");
  h.rects.set(track, { x: 100, y: 0, width: 200, height: 12 });

  // pointerStep=1 quantizes pointer independently of step=5.
  for (const [ev, x, want] of [
    ["PointerDown", 174, 37],
    ["PointerMove", 175.6, 38],
    ["PointerMove", 400, 100],
    ["PointerMove", -50, 0],
    ["PointerUp", 176, 38],
  ]) {
    ptr(h, ev, root, x);
    assert.equal(mod.api.value(), want);
  }
  assert.equal(root.props.get("ariaValueStep"), 5);

  for (const [k, want] of [
    ["ArrowRight", 45],
    ["ArrowLeft", 40],
    ["PageUp", 90],
    ["PageDown", 40],
    ["End", 100],
    ["Home", 0],
  ]) {
    key(h, root, k);
    assert.equal(mod.api.value(), want);
  }

  mod.api.setPointerStep(0);
  h.flush();
  ptr(h, "PointerDown", root, 174.5);
  assert.ok(Math.abs(mod.api.value() - 37.25) < 1e-9);
  ptr(h, "PointerUp", root, 174.5);
  key(h, root, "ArrowRight", { isComposing: true });
  assert.ok(Math.abs(mod.api.value() - 37.25) < 1e-9);

  h.dispatch(root, "Change", { value: "250", valueChange: "committed" });
  assert.equal(mod.api.value(), 100);
  h.dispatch(root, "Change", { value: "NaN", valueChange: "committed" });
  assert.equal(mod.api.value(), 100);

  dispose();
  dispose = mod.mountControlled(h.makeNode("root"));
  const cRoot = h.byTestId("slider");
  h.dispatch(cRoot, "Change", { value: "43", valueChange: "committed" });
  assert.deepEqual(mod.log, [45]);
  assert.equal(cRoot.props.get("ariaValueNow"), 25);
  mod.api.setEcho(true);
  h.flush();
  h.dispatch(cRoot, "Change", { value: "68", valueChange: "committed" });
  assert.equal(cRoot.props.get("ariaValueNow"), 70);
});

test("SliderPrimitive rejects non-finite, negative, and unrepresentable step/pointerStep bounds", async t => {
  const mod = await moduleFor(t, fixture);
  const h = createHost();
  globalThis.__zgui = h.host;
  t.after(() => delete globalThis.__zgui);
  const root = h.makeNode("root");
  for (const [props, pattern] of [
    [{ step: Number.NaN }, /finite/],
    [{ step: -1 }, /non-negative/],
    [{ pointerStep: Number.NaN }, /finite/],
    [{ pointerStep: Number.POSITIVE_INFINITY }, /finite/],
    [{ pointerStep: -0.5 }, /non-negative/],
    [{ min: 0, max: 1e308, pointerStep: Number.MIN_VALUE }, /representable step/],
    [{ min: 10, max: 5 }, /ordered finite bounds/],
  ]) {
    assert.throws(() => mod.mountInvalid(root, props), pattern, JSON.stringify(props));
    h.host.clearRoot(root);
  }
});

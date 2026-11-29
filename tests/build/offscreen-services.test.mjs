import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";

const fixture = `
import { renderApp, type NativeNode } from "@hewel/zgui";
import { captureNodePng, listFontFamilies } from "@hewel/zgui-services";

let target: NativeNode;
export const runCapture = (options?: { scale?: number; opaque?: boolean }) =>
  captureNodePng(target, options);
export const runListFonts = () => listFontFamilies();

export function mount(root: NativeNode) {
  return renderApp(() => <box ref={node => { target = node; }} />, root);
}
`;

test("captureNodePng and listFontFamilies resolve globalThis.__zguiServices lazily and forward HostRequests", async t => {
  const harness = createHost();
  const calls = [];
  const fakePng = new Uint8Array([137, 80, 78, 71]);
  const fakeFonts = [{ family: "Inter", faces: [{ weight: 400, style: "normal", stretch: 1 }] }];

  assert.equal(globalThis.__zguiServices, undefined);
  const mod = await moduleFor(t, fixture);
  assert.equal(calls.length, 0);

  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
      delete globalThis.__zguiServices;
    }
  });

  globalThis.__zgui = harness.host;
  globalThis.__zguiServices = {
    captureNodePng(node, options) {
      calls.push({ op: "capture", node, options });
      return { promise: Promise.resolve(fakePng), cancel() {} };
    },
    listFontFamilies() {
      calls.push({ op: "fonts" });
      return { promise: Promise.resolve(fakeFonts), cancel() {} };
    },
  };

  const root = harness.makeNode("root");
  dispose = mod.mount(root);
  const box = root.children[0];

  const capReq = mod.runCapture({ scale: 2, opaque: false });
  assert.equal(await capReq.promise, fakePng);

  const fontReq = mod.runListFonts();
  assert.equal(await fontReq.promise, fakeFonts);

  assert.deepEqual(calls, [
    { op: "capture", node: box, options: { scale: 2, opaque: false } },
    { op: "fonts" },
  ]);
});

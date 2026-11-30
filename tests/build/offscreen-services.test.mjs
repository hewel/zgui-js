import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";
import { createConformanceHost } from "./services-conformance-host.mjs";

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
  const uiHarness = createHost();
  const fakePng = new Uint8Array([137, 80, 78, 71]);
  const fakeFonts = [{ family: "Inter", faces: [{ weight: 400, style: "normal", stretch: 1 }] }];

  const servicesHarness = createConformanceHost();
  const handle = servicesHarness.install(t, "preflight-trap");
  const mod = await moduleFor(t, fixture);
  handle.mount();

  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  globalThis.__zgui = uiHarness.host;
  const capSlot = servicesHarness.scriptRequest("captureNodePng");
  const fontSlot = servicesHarness.scriptRequest("listFontFamilies");

  const root = uiHarness.makeNode("root");
  dispose = mod.mount(root);
  const box = root.children[0];

  const capReq = mod.runCapture({ scale: 2, opaque: false });
  capSlot.control.resolve(fakePng);
  assert.equal(await capReq.promise, fakePng);

  const fontReq = mod.runListFonts();
  fontSlot.control.resolve(fakeFonts);
  assert.equal(await fontReq.promise, fakeFonts);

  assert.deepEqual(capSlot.args, [box, { scale: 2, opaque: false }]);
  assert.deepEqual(fontSlot.args, []);
});

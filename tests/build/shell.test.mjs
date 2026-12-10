import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";
import { requestActivationToken } from "../../packages/ui/dist/index.js";

const desk = {
  id: "DP-1",
  name: "Desk",
  x: 0,
  y: 0,
  width: 1920,
  height: 1080,
  scale: 2,
  refreshRateMilliHz: 60000,
};

function withGlobals(t, { host, shell } = {}) {
  const saved = [
    ["__zgui", globalThis.__zgui],
    ["__zguiShell", globalThis.__zguiShell],
  ];
  const set = (k, v) => (v === undefined ? delete globalThis[k] : (globalThis[k] = v));
  set("__zgui", host);
  set("__zguiShell", shell);
  t.after(() => saved.forEach(([k, v]) => set(k, v)));
}

test("requestActivationToken validates options/appId synchronously and normalizes empty appId", async t => {
  const seen = [];
  withGlobals(t, {
    shell: { requestActivationToken: (...a) => (seen.push(a), Promise.resolve(null)) },
  });
  const badAppIds = [
    null,
    42,
    "bad\u0000null",
    "bad\nnewline",
    "bad\u007fdel",
    "bad\u0085nel",
    "lone\ud800surrogate",
    "lone\udc00trail",
    "a".repeat(257),
    "中".repeat(86),
  ];
  const badOpts = [null, false, 123, "org.gnome.Terminal", [], () => {}, new Date(), new Map()];
  for (const bad of [...badOpts, ...badAppIds.map(appId => ({ appId }))])
    assert.throws(() => requestActivationToken(bad), TypeError);
  assert.equal(seen.length, 0);

  const protoNull = Object.assign(Object.create(null), { appId: `${"中".repeat(85)}a` });
  for (const args of [[protoNull], [{ appId: "" }], [{ appId: undefined }], []])
    assert.equal(await requestActivationToken(...args), null);
  assert.deepEqual(seen, [[{ appId: protoNull.appId }], [], [], []]);
});

test("blurRegion normalizes targets and atomically rejects invalid payloads", async t => {
  const source = `
    import { LayerSurface, WindowSurface, createSignal, renderApp } from "@hewel/zgui";
    import type { BlurRegion, NativeNode } from "@hewel/zgui";
    export const [winBlur, setWinBlur] = createSignal<BlurRegion | undefined>("full");
    export const [layerBlur, setLayerBlur] = createSignal<BlurRegion | undefined>(undefined);
    export let winNode: NativeNode | undefined;
    export let layerNode: NativeNode | undefined;
    export const mount = (root: NativeNode) => renderApp(() => <>
      <WindowSurface name="glass-win" title="Glass" width={300} height={200} transparent blurRegion={winBlur()}>
        <box ref={el => { winNode = el; }}><text>Win</text></box>
      </WindowSurface>
      <LayerSurface name="glass-bar" output="DP-1" blurRegion={layerBlur()}>
        <box ref={el => { layerNode = el; }}><text>Bar</text></box>
      </LayerSurface>
    </>, root);
  `;
  const mountFresh = async () => {
    const mod = await moduleFor(t, source);
    const h = createHost({ monitors: [desk] });
    globalThis.__zgui = h.host;
    globalThis.__zguiShell = h.shell;
    const dispose = h.runTurn(() => mod.mount(h.makeNode("root")));
    h.flush();
    return {
      mod,
      h,
      cleanup: () => {
        try {
          dispose();
          h.flush();
        } catch {
          /* errored Solid queue */
        }
      },
    };
  };

  withGlobals(t);
  const main = await mountFresh();
  t.after(main.cleanup);
  const { mod, h } = main;
  const win = h.surfaces.get("glass-win");
  assert.deepEqual([win.blurRegion, h.surfaces.get("glass-bar").blurRegion], ["full", "none"]);

  const rect = { x: 12, y: 18, width: 140, height: 60 };
  for (const [input, expected] of [
    [[mod.winNode], { nodes: [mod.winNode], minOpacity: 0.5 }],
    [
      { nodes: [mod.winNode], minOpacity: 0.25 },
      { nodes: [mod.winNode], minOpacity: 0.25 },
    ],
    [{ nodes: [], minOpacity: 0 }, "none"],
    [[], "none"],
    [[rect], [rect]],
    ["none", "none"],
  ]) {
    h.runTurn(() => mod.setWinBlur(input));
    assert.deepEqual(win.blurRegion, expected);
  }

  for (const [label, makeInvalid, pattern] of [
    [
      "foreign node",
      m => [m.layerNode, m.winNode],
      /ReferenceError|must belong to the owning surface/,
    ],
    ["mixed [node, rect]", m => [m.layerNode, rect], /TypeError/],
    ["mixed [rect, node]", m => [rect, m.layerNode], /TypeError/],
    ["forged node", () => ({ nodes: [{}] }), /TypeError/],
    ["NaN minOpacity", () => ({ nodes: [], minOpacity: Number.NaN }), /TypeError/],
    ["string minOpacity", () => ({ nodes: [], minOpacity: "0.5" }), /TypeError/],
    ["negative minOpacity", () => ({ nodes: [], minOpacity: -0.01 }), /RangeError/],
    ["over-1 minOpacity", () => ({ nodes: [], minOpacity: 1.01 }), /RangeError/],
  ]) {
    const f = await mountFresh();
    try {
      const fl = f.h.surfaces.get("glass-bar");
      f.h.runTurn(() => f.mod.setLayerBlur({ nodes: [f.mod.layerNode], minOpacity: 0.4 }));
      assert.throws(
        () => f.h.runTurn(() => f.mod.setLayerBlur(makeInvalid(f.mod))),
        pattern,
        label,
      );
      assert.deepEqual(fl.blurRegion, { nodes: [f.mod.layerNode], minOpacity: 0.4 }, label);
    } finally {
      f.cleanup();
    }
  }
});

test("PopupSurface normalizes geometryInsets and managed surfaces inherit and clean up ThemeProvider CSS", async t => {
  const mod = await moduleFor(
    t,
    `import { LayerSurface, PopupSurface, WindowSurface, Show, createSignal, renderApp } from "@hewel/zgui";
    import { ThemeProvider } from "@hewel/zgui/components";
    import type { NativeNode, SurfaceInsets } from "@hewel/zgui";
    export const [insets, setInsets] = createSignal<SurfaceInsets | undefined>(undefined);
    export const [scheme, setScheme] = createSignal<"light" | "dark">("light");
    export const [visible, setVisible] = createSignal(true);
    export const mount = (root: NativeNode) => renderApp(() => (
      <ThemeProvider scheme={scheme()}>
        <Show when={visible()}>
          <LayerSurface name="layer" output="DP-1"><text>bar</text></LayerSurface>
          <PopupSurface name="popup" parent="layer" anchorRect={{ x: 10, y: 10, width: 40, height: 24 }} width={200} geometryInsets={insets()}><text>popup</text></PopupSurface>
          <WindowSurface name="window" title="Theme" width={100} height={100}><text>win</text></WindowSurface>
        </Show>
      </ThemeProvider>
    ), root);`,
  );
  const h = createHost({ monitors: [desk] });
  withGlobals(t, { host: h.host, shell: h.shell });
  const dispose = h.runTurn(() => mod.mount(h.makeNode("root")));
  t.after(() => (h.runTurn(dispose), h.flush()));
  h.flush();

  const popup = h.surfaces.get("popup");
  const zero = { top: 0, right: 0, bottom: 0, left: 0 };
  for (const [input, expected] of [
    [undefined, zero],
    [28, { top: 28, right: 28, bottom: 28, left: 28 }],
    [
      { top: 12, bottom: 36 },
      { top: 12, right: 0, bottom: 36, left: 0 },
    ],
    [undefined, zero],
  ]) {
    h.runTurn(() => mod.setInsets(input));
    assert.deepEqual(popup.placement.geometryInsets, expected);
  }

  const names = ["layer", "popup", "window"];
  const key = "zui-theme-inherited";
  const regions = names.map(name => h.surfaces.get(name).region);
  const light = regions[0].stylesheets.get(key);
  assert.match(light, /color-scheme: light/);
  assert.deepEqual(
    regions.map(r => r.stylesheets.get(key)),
    [light, light, light],
  );

  h.runTurn(() => mod.setScheme("dark"));
  const dark = regions[0].stylesheets.get(key);
  assert.match(dark, /color-scheme: dark/);
  assert.deepEqual(
    regions.map(r => r.stylesheets.get(key)),
    [dark, dark, dark],
  );

  const removed = [];
  for (const [i, region] of regions.entries()) {
    region.stylesheets.delete = function (k) {
      if (k === key) removed.push(names[i]);
      return Map.prototype.delete.call(this, k);
    };
  }
  h.runTurn(() => mod.setVisible(false));
  h.flush();
  assert.deepEqual([h.surfaces.size, removed.sort()], [0, [...names].sort()]);
});

test("overlay portals inside managed surfaces reuse inherited :root theme without sheet churn", async t => {
  const mod = await moduleFor(
    t,
    `import { LayerSurface, createSignal, renderApp } from "@hewel/zgui";
    import {
      DropdownMenu,
      DropdownMenuContent,
      DropdownMenuTrigger,
      MenuItem,
      ThemeProvider,
    } from "@hewel/zgui/components";
    import type { NativeNode } from "@hewel/zgui";
    export const [open, setOpen] = createSignal(false);
    export const mount = (root: NativeNode) => renderApp(() => (
      <ThemeProvider scheme="dark">
        <LayerSurface name="bar" output="DP-1">
          <DropdownMenu open={open()} onOpenChange={setOpen}>
            <DropdownMenuTrigger testId="bar-trigger">Menu</DropdownMenuTrigger>
            <DropdownMenuContent>
              <MenuItem testId="bar-item">Action</MenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </LayerSurface>
      </ThemeProvider>
    ), root);`,
  );
  const h = createHost({ monitors: [desk] });
  withGlobals(t, { host: h.host, shell: h.shell });
  const dispose = h.runTurn(() => mod.mount(h.makeNode("root")));
  t.after(() => (h.runTurn(dispose), h.flush()));
  h.flush();

  const bar = h.surfaces.get("bar");
  assert.match(bar.region.stylesheets.get("zui-theme-inherited"), /color-scheme: dark/);

  const frameQueue = [];
  let nextFrameId = 1;
  bar.region.bridge.requestAnimationFrame = cb => {
    const id = nextFrameId++;
    frameQueue.push({ id, cb });
    return id;
  };
  bar.region.bridge.cancelAnimationFrame = id => {
    const idx = frameQueue.findIndex(entry => entry.id === id);
    if (idx >= 0) frameQueue.splice(idx, 1);
  };

  const themeOps = [];
  const origSet = bar.region.stylesheets.set.bind(bar.region.stylesheets);
  const origDelete = bar.region.stylesheets.delete.bind(bar.region.stylesheets);
  bar.region.stylesheets.set = (k, v) => {
    if (k.startsWith("zgui-ui-theme-")) themeOps.push({ op: "install", k });
    return origSet(k, v);
  };
  bar.region.stylesheets.delete = k => {
    themeOps.push({ op: "remove", k });
    return origDelete(k);
  };

  h.runTurn(() => mod.setOpen(true));
  h.flush();
  h.runTurn(() => mod.setOpen(false));
  h.flush();
  while (frameQueue.length > 0) {
    const batch = frameQueue.splice(0);
    for (const { cb } of batch) h.runTurn(() => cb(16));
  }
  await new Promise(resolve => setTimeout(resolve, 0));
  h.flush();
  assert.deepEqual(
    themeOps,
    [],
    "managed-surface menu open/close must not install or remove theme sheets",
  );
});

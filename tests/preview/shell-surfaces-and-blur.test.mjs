import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { cp, mkdir, readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  defaultProfile,
  emptyResources,
  getNode,
  nativeHostBinary,
  pixelAt,
  readFrame,
  readPng,
  readTree,
  runScenario,
  workspaceRoot,
  writeJson,
} from "./harness.mjs";

let temp;
let baseProfile;
let shellProfile;
let transparentProfile;
let transparentShellProfile;
let transparentInsetsProfile;
let blurProfile;
let blurShapesProfile;
let lockRefusalFixture;
let multiSurfaceBundle;
let popupBundle;
let windowAutoBundle;
let sessionLockBundle;
let unifiedBlurBundle;

const monLeft = {
  id: "left",
  name: "Left",
  x: 0,
  y: 0,
  width: 240,
  height: 200,
  scale: 1,
  refreshRateMilliHz: 60000,
};
const monRight = { ...monLeft, id: "right", name: "Right", x: 240, width: 300, scale: 2 };
const monDp1 = { ...monLeft, id: "DP-1", name: "DP-1", width: 640, height: 400 };

const setMonitors = (id, ...monitors) => ({ id, op: "monitors.set", monitors });
const capture = (id, surface = "main", captureId = id) => ({
  id,
  op: "capture",
  surface,
  captureId,
});
const click = (surface, testId, id = `${surface}-${testId}`) => ({
  id,
  op: "pointer.click",
  target: { surface, testId },
  button: "primary",
});
const advance = (id, byMs = 40) => ({ id, op: "clock.advance", byMs });
const assertText = (id, surface, testId, equals) => ({
  id,
  op: "assert",
  target: { surface, testId },
  check: { property: "text", equals },
});
const build = (name, source, opts = {}) =>
  buildFixtureApp(path.join(temp.dir, name), opts.appName ?? name, source, {
    rawSource: true,
    ...opts,
  });
const run = (name, bundle, steps, opts = {}) =>
  runScenario({ projectDir: temp.dir, name, bundle, steps, requiredCapabilities: [], ...opts });

async function writeProfile(name, { surface, ...overrides } = {}) {
  const file = path.join(temp.dir, "profiles", `${name}.json`);
  const manifest = path.resolve(path.dirname(defaultProfile), baseProfile.fonts.manifest);
  await writeJson(file, {
    ...baseProfile,
    ...overrides,
    fonts: { ...baseProfile.fonts, manifest: path.relative(path.dirname(file), manifest) },
    ...(surface ? { surface: { ...baseProfile.surface, ...surface } } : {}),
  });
  return file;
}

async function stepResult(out, id) {
  const rows = (await readFile(path.join(out, "steps.jsonl"), "utf8"))
    .trim()
    .split("\n")
    .map(JSON.parse);
  return rows.find(step => step.id === id).result;
}

function runNativePreview(...args) {
  const child = spawnSync(nativeHostBinary, ["preview", ...args], {
    cwd: workspaceRoot,
    encoding: "utf8",
    timeout: 15000,
  });
  assert.ifError(child.error);
  assert.equal(child.status, 0, `${child.stdout}\n${child.stderr}`);
  return JSON.parse(child.stdout);
}

function assertTransparentRenderer(renderer) {
  assert.equal(renderer.alphaMode, "PreMultiplied");
  assert.equal(renderer.compositorTransparencyValidated, false);
}

function assertRgba(actual, expected, tolerance = 0) {
  assert.ok(
    actual.every((ch, i) => Math.abs(ch - expected[i]) <= tolerance),
    `expected ${expected} ±${tolerance}, got ${actual}`,
  );
}

function verifyLock(
  snapshot,
  state,
  unlockCount,
  coveredOutputs = [],
  fallbackOutputs = coveredOutputs,
) {
  assert.deepEqual(snapshot, { state, unlockCount, coveredOutputs, fallbackOutputs });
}

async function lockTrace(out) {
  const { records } = JSON.parse(await readFile(path.join(out, "services.json"), "utf8"));
  return records.findLast(record => record.kind === "sessionLock").detail;
}

const multiSurfaceSource = `
import { createSignal, For, LayerSurface, renderShell, useMonitors, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount() {
  return renderShell(() => {
    const monitors = useMonitors();
    const [count, setCount] = createSignal(0);
    return <For each={monitors()} keyed={m => m.id}>{monitor => {
      const [hit, setHit] = createSignal<NativeNode>();
      return <LayerSurface name={monitor().id} output={monitor().id} anchor={["top", "left", "right"]} height={48} inputRegion={hit() ? [hit()!] : "empty"}>
        <column style="position: fixed; left: 0; top: 0; width: 100%; height: 100%; background: #123456">
          <box ref={node => { setHit(node); }} style={{ position: "fixed", left: "0px", top: "0px", width: "80px", height: "24px", pointerEvents: "none", display: count() === 0 ? "block" : "none" }} />
          <control testId="counter" style="width: 96px; height: 24px" onClick={() => setCount(v => v + 1)}>{monitor().name}:{count()}</control>
        </column>
      </LayerSurface>;
    }}</For>;
  });
}`;

const popupSurfaceSource = `
import { createSignal, LayerSurface, PopupSurface, renderApp, Show, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [barOpen, setBarOpen] = createSignal(true);
    const [declared, setDeclared] = createSignal(true);
    const [menuDismissals, setMenuDismissals] = createSignal(0);
    const [submenuDismissals, setSubmenuDismissals] = createSignal(0);
    const [offset, setOffset] = createSignal(0);
    return <column>
      <text testId="dismissals">{\`\${menuDismissals()}:\${submenuDismissals()}\`}</text>
      <control testId="move-anchor" onClick={() => setOffset(v => v + 10)}>Move</control>
      <control testId="remove-menus" onClick={() => setDeclared(false)}>Hide</control>
      <control testId="declare-menus" onClick={() => setDeclared(true)}>Show</control>
      <control testId="remove-bar" onClick={() => setBarOpen(false)}>NoBar</control>
      <control testId="restore-bar" onClick={() => setBarOpen(true)}>Bar</control>
      <Show when={declared()}>
        <PopupSurface name="submenu" parent="menu" anchorRect={{ x: 40, y: 8, width: 60, height: 28 }}
          placement={{ anchor: "right", gravity: "right" }} width={88} height={72} onDismiss={() => setSubmenuDismissals(v => v + 1)}>
          <text testId="content">Nested menu</text>
        </PopupSurface>
        <PopupSurface name="menu" parent="bar" anchorRect={{ x: 8, y: 0, width: 64, height: 28 }}
          width={120 + offset()} height={96} offset={{ x: offset(), y: 0 }} onDismiss={() => setMenuDismissals(v => v + 1)}>
          <text testId="content">Bar menu</text>
        </PopupSurface>
      </Show>
      <Show when={barOpen()}>
        <LayerSurface name="bar" output="right" anchor={["top", "left", "right"]} height={28}><text testId="content">Bar</text></LayerSurface>
      </Show>
    </column>;
  }, root);
}`;

const windowAutoPopupSource = `
import { createSignal, mountShellStylesheet, mountStylesheet, PopupSurface, renderApp, Show, WindowSurface, type NativeNode, type SurfaceInsets } from "@hewel/zgui";
export const hostApiVersion = 1;
function ShadowCardContent(props: { setCard: (node: NativeNode) => void; hits: () => number; onHit: () => void }) {
  mountStylesheet("shadow-root", ":root { background-color: transparent; }");
  return <column testId="shadow-bleed" style={{ display: "flex", flexDirection: "column", padding: "28px", boxSizing: "border-box", backgroundColor: "transparent" }}>
    <control ref={props.setCard} testId="shadow-panel" style={{ width: "360px", height: "200px", borderRadius: "16px", backgroundColor: "#2563eb" }} onClick={() => props.onHit()}>
      <text testId="shadow-hits">{\`shadow=\${props.hits()}\`}</text>
    </control>
  </column>;
}
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountShellStylesheet("reset", ":root { padding: 0; }");
    const [bodyHeight, setBodyHeight] = createSignal(120);
    const [popupHeight, setPopupHeight] = createSignal<number | "auto">("auto");
    const [windowWidth, setWindowWidth] = createSignal(480);
    const [windowTitle, setWindowTitle] = createSignal("Settings");
    const [showShaped, setShowShaped] = createSignal(false);
    const [shapedHits, setShapedHits] = createSignal(0);
    const [showShadow, setShowShadow] = createSignal(false);
    const [shadowCard, setShadowCard] = createSignal<NativeNode>();
    const [shadowHits, setShadowHits] = createSignal(0);
    const [shadowInsets, setShadowInsets] = createSignal<SurfaceInsets>(28);
    const actions: [string, () => void][] = [
      ["set-260", () => setBodyHeight(260)], ["set-700", () => setBodyHeight(700)], ["set-80", () => setBodyHeight(80)],
      ["fix-popup", () => setPopupHeight(180)], ["auto-popup", () => setPopupHeight("auto")],
      ["open-shaped", () => setShowShaped(true)], ["open-shadow", () => setShowShadow(true)],
      ["swap-shadow-insets", () => setShadowInsets({ top: 28, right: 44, bottom: 28, left: 12 })],
      ["resize-win", () => { setWindowWidth(560); setWindowTitle("Settings — Resized"); }],
    ];
    return <column>
      {actions.map(([id, fn]) => <control testId={id} onClick={fn}>{id}</control>)}
      <WindowSurface name="settings" title={windowTitle()} appId="z-shell-settings" width={windowWidth()} height={320} minWidth={320} minHeight={240} decorations="full" transparent={false}>
        <column testId="settings-root" style={{ width: "100%", height: "100%", backgroundColor: "#1b202b", padding: "16px" }}>
          <text testId="settings-title">{windowTitle()}</text>
        </column>
      </WindowSurface>
      <PopupSurface name="auto-menu" parent="settings" anchorRect={{ x: 16, y: 16, width: 80, height: 28 }} width={240} height={popupHeight()} minHeight={48} maxHeight={400}>
        <scroll testId="auto-scroll" style={{ height: popupHeight() === "auto" ? undefined : "100%", maxHeight: "100vh", backgroundColor: "#243044" }}>
          <box testId="auto-body" style={{ width: "100%", height: \`\${bodyHeight()}px\`, backgroundColor: "#3b82f6" }}>
            <text testId="auto-label">{\`h=\${bodyHeight()}\`}</text>
          </box>
        </scroll>
      </PopupSurface>
      <Show when={showShaped()}>
        <PopupSurface name="shaped-menu" parent="settings" anchorRect={{ x: 120, y: 16, width: 80, height: 28 }} width={200} height={160} inputRegion={[{ x: 0, y: 0, width: 120, height: 60 }]}>
          <column style={{ width: "200px", height: "160px" }}>
            <control testId="inside-hit" style={{ width: "100px", height: "40px", backgroundColor: "#22c55e" }} onClick={() => setShapedHits(n => n + 1)}>
              <text testId="shaped-hits">{\`hits=\${shapedHits()}\`}</text>
            </control>
            <control testId="outside-hit" style={{ width: "100px", height: "40px", marginTop: "40px", backgroundColor: "#ef4444" }} onClick={() => setShapedHits(n => n + 10)}>
              <text>outside</text>
            </control>
          </column>
        </PopupSurface>
      </Show>
      <Show when={showShadow()}>
        <PopupSurface name="shadow-card" parent="settings" anchorRect={{ x: 16, y: 60, width: 80, height: 28 }} width={360} height="auto" minHeight={80} maxHeight={320}
          geometryInsets={shadowInsets()} inputRegion={shadowCard() ? [shadowCard()!] : []} blurRegion={shadowCard() ? [shadowCard()!] : []}>
          <ShadowCardContent setCard={setShadowCard} hits={shadowHits} onHit={() => setShadowHits(n => n + 1)} />
        </PopupSurface>
      </Show>
    </column>;
  }, root);
}`;

const sessionLockSource = `
import { Button, For, SessionLockSurface, Show, createSignal, onCleanup, renderApp, requestSessionLock, useMonitors, type NativeNode, type SessionLockRequest } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [lock, setLock] = createSignal<SessionLockRequest>();
    const monitors = useMonitors();
    let unlockDuringCleanup = false;
    onCleanup(() => { if (unlockDuringCleanup) lock()?.unlock(); });
    return <column>
      <Button testId="start" onClick={() => setLock(requestSessionLock())}>Lock</Button>
      <text testId="state">{lock()?.state() ?? "unlocked"}</text>
      <Show when={lock()}>{req => <For each={monitors().filter(m => m.id !== "spare")} keyed={m => m.id}>{mon =>
        <SessionLockSurface name={"lock-" + mon().id} output={mon().id}>
          <column style={{ backgroundColor: "#244062", width: "100%", height: "100%" }}>
            <text testId="state">{req().state()}:{mon().id}</text>
            <Button testId="unlock" onClick={() => req().unlock()}>Unlock</Button>
            <Button testId="throw" onClick={() => { req().unlock(); throw new Error("lock UI fault"); }}>Throw</Button>
            <Button testId="budget" onClick={() => { for (;;) {} }}>Budget</Button>
            <Button testId="arm" onClick={() => { unlockDuringCleanup = true; }}>Arm</Button>
          </column>
        </SessionLockSurface>
      }</For>}</Show>
    </column>;
  }, root);
}`;

// Unified blur fixture covering multi-surface blurRegion lifecycle, pass-through, native rounded/clip/0.5x, and exact blurShapes SDF.
const unifiedBlurSource = `
import { Button, LayerSurface, PopupSurface, SessionLockSurface, Show, WindowSurface, createSignal, getBackgroundBlurSupported, mountShellStylesheet, renderApp, requestSessionLock, useMonitors, type BlurRegion, type NativeNode, type SessionLockRequest } from "@hewel/zgui";
export const hostApiVersion = 1;
type BasicMode = "default" | "rects" | "node" | "full" | "clear";
type NativeMode = "squircle" | "straightClip" | "min08" | "min00" | "zeroOp" | "roundedClip" | "clipPath" | "slidOff" | "slidBack" | "idleB" | "fixed" | "full" | "none";
const btnStyle = { width: "36px", height: "20px", overflow: "hidden" };
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountShellStylesheet("reset", ":root { padding: 0; background-color: transparent; }");
    const monitors = useMonitors();
    const [winMode, setWinMode] = createSignal<BasicMode>("default");
    const [winMoved, setWinMoved] = createSignal(false);
    const [winVis, setWinVis] = createSignal(true);
    const [winMounted, setWinMounted] = createSignal(true);
    const [winNode, setWinNode] = createSignal<NativeNode | null>(null);
    const [layerMode, setLayerMode] = createSignal<BasicMode>("default");
    const [layerMoved, setLayerMoved] = createSignal(false);
    const [layerNode, setLayerNode] = createSignal<NativeNode | null>(null);
    const [layerHit, setLayerHit] = createSignal<NativeNode | null>(null);
    const [layerClicks, setLayerClicks] = createSignal(0);
    const [popupOpen, setPopupOpen] = createSignal(true);
    const [popupDismissed, setPopupDismissed] = createSignal(0);
    const [popupMode, setPopupMode] = createSignal<BasicMode>("default");
    const [popupNode, setPopupNode] = createSignal<NativeNode | null>(null);
    const [popupHit, setPopupHit] = createSignal<NativeNode | null>(null);
    const [popupClicks, setPopupClicks] = createSignal(0);
    const [lockReq, setLockReq] = createSignal<SessionLockRequest>();
    const [mode, setMode] = createSignal<NativeMode>("squircle");
    const [cardOpacity, setCardOpacity] = createSignal(0.6);
    const [slidOff, setSlidOff] = createSignal(false);
    const [halfWidth, setHalfWidth] = createSignal(101);
    const [sqNode, setSqNode] = createSignal<NativeNode | null>(null);
    const [cardB, setCardB] = createSignal<NativeNode | null>(null);
    const [rClipNode, setRClipNode] = createSignal<NativeNode | null>(null);
    const [cPathNode, setCPathNode] = createSignal<NativeNode | null>(null);
    const [sliderNode, setSliderNode] = createSignal<NativeNode | null>(null);
    const [halfNode, setHalfNode] = createSignal<NativeNode | null>(null);

    const resolveBasic = (m: BasicMode, rects: { x: number; y: number; width: number; height: number }[], n: NativeNode | null): BlurRegion | undefined =>
      m === "rects" ? rects : m === "node" ? (n ? [n] : []) : m === "full" ? "full" : undefined;
    const resolveNative = (): BlurRegion | undefined => {
      const sq = sqNode();
      const wrap = (n: NativeNode | null) => (n ? [n] : []);
      switch (mode()) {
        case "squircle": case "straightClip": return wrap(sq);
        case "min08": return sq ? { nodes: [sq], minOpacity: 0.8 } : [];
        case "min00": case "zeroOp": return sq ? { nodes: [sq], minOpacity: 0 } : [];
        case "roundedClip": return wrap(rClipNode());
        case "clipPath": return wrap(cPathNode());
        case "slidOff": case "slidBack": return wrap(sliderNode());
        case "idleB": return wrap(cardB());
        case "fixed": return [{ x: 10, y: 12, width: 70, height: 30 }];
        case "full": return "full";
        case "none": return "none";
      }
    };
    const controls: [string, () => void][] = [
      ["win-rects", () => setWinMode("rects")], ["win-node", () => setWinMode("node")], ["win-move", () => setWinMoved(true)],
      ["win-hide", () => setWinVis(false)], ["win-show", () => setWinVis(true)], ["win-detach", () => setWinMounted(false)],
      ["win-full", () => setWinMode("full")], ["win-clear", () => setWinMode("clear")],
      ["layer-rects", () => setLayerMode("rects")], ["layer-node", () => setLayerMode("node")], ["layer-move", () => setLayerMoved(true)],
      ["layer-full", () => setLayerMode("full")], ["layer-clear", () => setLayerMode("clear")],
      ["pop-rects", () => setPopupMode("rects")], ["pop-node", () => setPopupMode("node")], ["pop-full", () => setPopupMode("full")],
      ["pop-clear", () => setPopupMode("clear")], ["pop-reopen", () => setPopupOpen(true)], ["lock-start", () => setLockReq(requestSessionLock())],
      ["m-min08", () => setMode("min08")], ["m-min00", () => setMode("min00")], ["m-zero-op", () => { setCardOpacity(0); setMode("zeroOp"); }],
      ["m-rclip", () => setMode("roundedClip")], ["m-cpath", () => setMode("clipPath")],
      ["m-slide-off", () => { setSlidOff(true); setMode("slidOff"); }], ["m-slide-back", () => { setSlidOff(false); setMode("slidBack"); }],
      ["m-idle-b", () => setMode("idleB")], ["m-fixed", () => setMode("fixed")], ["m-full", () => setMode("full")],
      ["m-none", () => setMode("none")], ["m-w102", () => setHalfWidth(102)], ["m-dim", () => setCardOpacity(0.25)], ["m-slice", () => setMode("straightClip")],
    ];
    return <column style={{ width: "480px", height: "280px", backgroundColor: "transparent" }}>
      <row style={{ flexWrap: "wrap", gap: "2px", width: "480px" }}>
        {controls.map(([id, fn], i) => <control testId={id} style={btnStyle} onClick={fn}>{String(i)}</control>)}
      </row>
      <text testId="status">{\`layerClicks=\${layerClicks()} popupClicks=\${popupClicks()} dismissed=\${popupDismissed()} lock=\${lockReq()?.state() ?? "unlocked"}\`}</text>
      <text testId="blur-support">{getBackgroundBlurSupported() ? "available" : "unavailable"}</text>

      <WindowSurface name="glass-win" title="Glass" width={260} height={160} transparent
        blurRegion={resolveBasic(winMode(), [{ x: 10, y: 12, width: 80, height: 30 }, { x: 120, y: 16, width: 60, height: 24 }], winNode())}>
        <box style={{ width: "260px", height: "160px", backgroundColor: "transparent" }}>
          <Show when={winMounted()}>
            <box ref={setWinNode} testId="win-card" style={{ display: winVis() ? "flex" : "none", position: "fixed", left: winMoved() ? "64px" : "16px", top: winMoved() ? "42px" : "20px", width: "96px", height: "44px", backgroundColor: "rgba(30, 60, 120, 0.45)" }}><text>Card</text></box>
          </Show>
        </box>
      </WindowSurface>

      <LayerSurface name="glass-bar" output="DP-1" layer="top" anchor={["top", "left", "right"]} height={60}
        inputRegion={layerHit() ? [layerHit()!] : "full"}
        blurRegion={resolveBasic(layerMode(), [{ x: 4, y: 6, width: 90, height: 28 }, { x: 140, y: 8, width: 70, height: 20 }], layerNode())}>
        <box style={{ width: "640px", height: "60px", backgroundColor: "transparent" }}>
          <box ref={setLayerNode} testId="layer-pill" style={{ position: "fixed", left: layerMoved() ? "180px" : "24px", top: "10px", width: "120px", height: "36px", backgroundColor: "rgba(20, 40, 80, 0.5)" }}>
            <Button ref={setLayerHit} testId="layer-hit" onClick={() => setLayerClicks(n => n + 1)} style={{ width: "80px", height: "28px" }}>Hit</Button>
          </box>
          <Button testId="layer-gap" onClick={() => setLayerClicks(n => n + 100)} style={{ position: "fixed", left: "400px", top: "10px", width: "80px", height: "28px" }}>Gap</Button>
        </box>
      </LayerSurface>

      <Show when={popupOpen()}>
        <PopupSurface name="glass-pop" parent="glass-bar" anchorRect={{ x: 24, y: 10, width: 80, height: 28 }} width={200} height={100}
          inputRegion={popupHit() ? [popupHit()!] : "full"}
          blurRegion={resolveBasic(popupMode(), [{ x: 8, y: 8, width: 100, height: 40 }], popupNode())}
          onDismiss={() => { setPopupDismissed(n => n + 1); setPopupOpen(false); }}>
          <box style={{ width: "200px", height: "100px", backgroundColor: "transparent" }}>
            <box ref={setPopupNode} testId="popup-card" style={{ position: "fixed", left: "12px", top: "14px", width: "110px", height: "48px", backgroundColor: "rgba(50, 80, 140, 0.5)" }}>
              <Button ref={setPopupHit} testId="popup-hit" onClick={() => setPopupClicks(n => n + 1)} style={{ width: "64px", height: "28px" }}>Pop</Button>
            </box>
          </box>
        </PopupSurface>
      </Show>

      <Show when={lockReq()}>
        <SessionLockSurface name="lock-dp1" output="DP-1">
          <column style={{ width: "100%", height: "100%", backgroundColor: "#142030" }}><text testId="lock-label">Locked</text></column>
        </SessionLockSurface>
      </Show>

      <WindowSurface name="native-blur-win" title="Native Blur" width={260} height={180} transparent blurRegion={resolveNative()}>
        <box style={{ width: "260px", height: "180px", backgroundColor: "transparent" }}>
          <box ref={setSqNode} testId="squircle-card" style={{ position: "fixed", left: mode() === "straightClip" ? "-20px" : "20px", top: "16px", width: "120px", height: "80px", borderRadius: "20px", "--zgui-corner-shape": "superellipse(2.83)", opacity: cardOpacity(), backgroundColor: "rgba(30, 60, 120, 0.2)" }} />
          <box ref={setCardB} testId="idle-card-b" style={{ position: "fixed", left: "150px", top: "100px", width: "80px", height: "50px", backgroundColor: "rgba(40, 100, 80, 0.4)" }} />
          <box style={{ position: "fixed", left: "10px", top: "10px", width: "100px", height: "60px", overflow: "hidden", borderRadius: "24px" }}>
            <box ref={setRClipNode} style={{ width: "100px", height: "60px", opacity: cardOpacity() === 0.25 ? 0.25 : 1, backgroundColor: "rgba(60, 40, 120, 0.4)" }} />
          </box>
          <box style={{ position: "fixed", left: "10px", top: "100px", width: "80px", height: "40px", clipPath: "inset(4px)" }}>
            <box ref={setCPathNode} style={{ width: "80px", height: "40px", backgroundColor: "rgba(90, 90, 90, 0.5)" }} />
          </box>
          <box ref={setSliderNode} style={{ position: "fixed", left: "24px", top: "24px", width: "60px", height: "36px", transform: slidOff() ? "translateX(400px)" : "translateX(0px)", backgroundColor: "rgba(100, 120, 200, 0.5)" }} />
        </box>
      </WindowSurface>

      <Show when={monitors().some(m => m.id === "HALF-1")}>
        <LayerSurface name="half-scale-bar" output="HALF-1" layer="top" anchor={["top", "left"]} width={halfWidth()} height={40} blurRegion={halfNode() ? [halfNode()!] : []}>
          <box ref={setHalfNode} style={{ width: "100%", height: "40px", backgroundColor: "rgba(20, 40, 80, 0.5)" }} />
        </LayerSurface>
      </Show>
    </column>;
  }, root);
}`;

before(async () => {
  temp = await createTempWorkspace("preview-shell-surfaces-and-blur-");
  baseProfile = JSON.parse(await readFile(defaultProfile, "utf8"));
  await mkdir(path.join(temp.dir, "profiles"), { recursive: true });
  const clearSurface = (width, height) => ({
    width,
    height,
    scale: 1,
    opaque: false,
    background: "#00000000",
  });
  [
    shellProfile,
    transparentProfile,
    transparentShellProfile,
    transparentInsetsProfile,
    blurProfile,
    blurShapesProfile,
  ] = await Promise.all([
    writeProfile("shell", { pureShell: true }),
    writeProfile("transparent", { pureShell: false, surface: clearSurface(120, 80) }),
    writeProfile("transparent-shell", { pureShell: true, surface: clearSurface(120, 80) }),
    writeProfile("transparent-insets", { pureShell: false, surface: clearSurface(400, 240) }),
    writeProfile("blur", { pureShell: false, surface: clearSurface(480, 280) }),
    writeProfile("blur-shapes", {
      pureShell: false,
      blurShapes: true,
      surface: clearSurface(480, 280),
    }),
  ]);
  lockRefusalFixture = path.join(temp.dir, "lock-refusal.json");
  await writeJson(lockRefusalFixture, {
    schemaVersion: 1,
    id: "lock-refusal",
    services: { sessionLock: { outcome: "finished" } },
    events: [],
  });
  [multiSurfaceBundle, popupBundle, windowAutoBundle, sessionLockBundle, unifiedBlurBundle] =
    await Promise.all([
      build("multi-surface", multiSurfaceSource, { capabilities: { shellSurfaces: true } }),
      build("popup-surface", popupSurfaceSource, { capabilities: { shellSurfaces: true } }),
      build("window-and-auto-popup", windowAutoPopupSource, {
        capabilities: { shellSurfaces: true },
      }),
      build("authorized-lock", sessionLockSource, { capabilities: { sessionLock: true } }),
      build("blur-region", unifiedBlurSource, {
        capabilities: { shellSurfaces: true, sessionLock: true },
      }),
    ]);
});

after(async () => {
  await temp?.cleanup();
});

test(
  "pure-shell multi-surface hotplug, inspect/compare, retargeting, and fault teardown",
  { timeout: 60000 },
  async () => {
    const requiredCapabilities = [
      "pixels",
      "virtual-time",
      "surface.multiple",
      "selectors.test-id",
      "input.pointer",
      "tree.inspect",
    ];
    const { out, result } = await run(
      "shell-hotplug",
      multiSurfaceBundle,
      [
        { id: "zero-windows", op: "settle" },
        setMonitors("plug", monLeft, monRight),
        capture("left-initial", "left", "initial"),
        capture("right-initial", "right", "initial"),
        click("left", "counter", "click-left"),
        advance("dispatch-click", 20),
        capture("left-changed", "left"),
        capture("right-changed", "right"),
        {
          id: "hidden-hit-area",
          op: "pointer.click",
          surface: "left",
          position: { x: 48, y: 12 },
          button: "primary",
        },
        assertText("right-shared-state", "right", "counter", "Right:1"),
        setMonitors("unplug-left", monRight),
        capture("right-alone", "right"),
        { id: "recreate-right", op: "surface.recreate", surface: "right" },
        capture("right-recreated", "right"),
        setMonitors("unplug-all"),
        { id: "settle-empty", op: "settle" },
        setMonitors("replug-left", { ...monLeft, width: 260 }),
        capture("left-replugged", "left"),
      ],
      { profile: shellProfile, requiredCapabilities },
    );
    assert.equal(result.captureCount, 7);
    const expected = [
      ["left/initial", "left", "Left:0", 240, 1],
      ["right/initial", "right", "Right:0", 300, 2],
      ["left/left-changed", "left", "Left:1", 240, 1],
      ["right/right-changed", "right", "Right:1", 300, 2],
      ["right/right-alone", "right", "Right:1", 300, 2],
      ["right/right-recreated", "right", "Right:1", 300, 2],
      ["left/left-replugged", "left", "Left:1", 260, 1],
    ];
    const docs = new Map();
    for (const [file, surface, text, width, scale] of expected) {
      const [tree, frame, image] = await Promise.all([
        readTree(out, `surfaces/${file}`),
        readFrame(out, `surfaces/${file}`),
        readPng(path.join(out, `captures/surfaces/${file}.png`)),
      ]);
      assert.equal(frame.surface, surface);
      assert.equal(tree.surface, surface);
      assert.equal(frame.generation, 1);
      assert.equal(frame.scale, scale);
      assert.equal(frame.layer?.namespace, "dev.example.multi-surface");
      docs.set(file, frame.documentIdentity);
      const node = getNode(tree, "counter");
      assert.equal(node.text, text);
      assert.equal(node.boundsLogical.width, 96);
      assert.equal(node.boundsDevice.width, 96 * scale);
      assert.deepEqual([image.width, image.height], [width, 48 * scale]);
      assert.deepEqual(pixelAt(image, width - 2, 48 * scale - 2), [18, 52, 86, 255]);
    }
    assert.equal(docs.get("right/initial"), docs.get("right/right-alone"));
    assert.notEqual(docs.get("right/right-alone"), docs.get("right/right-recreated"));
    assert.notEqual(docs.get("left/initial"), docs.get("left/left-replugged"));
    const settled = await stepResult(out, "zero-windows");
    assert.equal(settled.appReady, true);
    assert.equal(settled.frameCurrent, false);
    assert.equal((await stepResult(out, "hidden-hit-area")).inputRegionAccepted, false);
    assert.deepEqual((await stepResult(out, "unplug-all")).surfaces, []);

    const inspected = runNativePreview(
      "inspect",
      "--run",
      out,
      "--capture",
      "initial",
      "--surface",
      "right",
      "--test-id",
      "counter",
      "--fields",
      "surface,text",
    );
    assert.deepEqual(inspected.nodes[0], {
      surface: "right",
      text: "Right:0",
      truncatedFields: [],
    });
    const reviewed = path.join(temp.dir, "reviewed");
    const policy = path.join(reviewed, "policy.json");
    const copied = path.join(reviewed, "run");
    await mkdir(reviewed);
    await cp(out, copied, { recursive: true });
    await cp(path.join(workspaceRoot, "preview/comparison/strict.json"), policy);
    const digest = async f =>
      `sha256:${createHash("sha256")
        .update(await readFile(f))
        .digest("hex")}`;
    await writeJson(path.join(reviewed, "baseline.json"), {
      schemaVersion: 1,
      run: "run",
      artifactsDigest: await digest(path.join(copied, "artifacts.json")),
      policyDigest: await digest(policy),
      review: {
        by: "multi-surface-test",
        at: "2026-11-18",
        summary: "Check both named output capture identities.",
        buildId: result.build.buildId,
        captures: expected.map(([file, surface]) => ({ captureId: path.basename(file), surface })),
      },
    });
    const compared = runNativePreview(
      "compare",
      "--baseline",
      reviewed,
      "--actual",
      out,
      "--policy",
      policy,
      "--out",
      path.join(temp.dir, "comparison"),
    );
    assert.equal(compared.captures.compared, result.captureCount);

    // LayerSurface retargeting + reducedMotion propagation.
    const reducedProfile = await writeProfile("shell-reduced-motion", {
      pureShell: true,
      reducedMotion: true,
    });
    const overlayBundle = await build(
      "retarget",
      `import { getReducedMotion, LayerSurface, renderShell, untrack, useMonitors } from "@hewel/zgui";
     export const hostApiVersion = 1;
     export function mount() {
       return renderShell(() => {
         const reducedMotion = untrack(getReducedMotion);
         const monitors = useMonitors();
         return <LayerSurface name="overlay" output={monitors()[0]?.id} layer="overlay" anchor={["top", "left", "right"]} height={24}>
           <box style="position: fixed; left: 0; top: 0; width: 100%; height: 100%; background: #123456" />
           <text testId="motion-preference">{reducedMotion ? "reduced" : "full"}</text>
         </LayerSurface>;
       });
     }`,
      { capabilities: { shellSurfaces: true } },
    );
    const { out: retOut, result: retRes } = await run(
      "shell-retarget",
      overlayBundle,
      [
        setMonitors("plug-both", monLeft, monRight),
        capture("before", "overlay"),
        setMonitors("remove-left", monRight),
        capture("after", "overlay"),
        assertText("shell-motion-preference", "overlay", "motion-preference", "reduced"),
      ],
      { profile: reducedProfile, requiredCapabilities },
    );
    assert.equal(retRes.firstError, null);
    const bf = await readFrame(retOut, "surfaces/overlay/before");
    const af = await readFrame(retOut, "surfaces/overlay/after");
    assert.equal(bf.scale, 1);
    assert.equal(af.scale, 2);
    assert.notEqual(af.documentIdentity, bf.documentIdentity);
    for (const [id, w, h] of [
      ["before", 240, 24],
      ["after", 300, 48],
    ]) {
      const img = await readPng(path.join(retOut, `captures/surfaces/overlay/${id}.png`));
      assert.deepEqual([img.width, img.height], [w, h]);
      assert.deepEqual(pixelAt(img, w - 2, h - 2), [18, 52, 86, 255]);
    }

    // Native extent fault with two live shell regions tears down cleanly.
    const { result: faultRes } = await run(
      "shell-fault",
      multiSurfaceBundle,
      [
        setMonitors("plug-both", monLeft, monRight),
        capture("left-before-fault", "left"),
        capture("right-before-fault", "right"),
        setMonitors("oversize-right", monLeft, { ...monRight, width: 16384, scale: 5 }),
      ],
      { profile: shellProfile, requiredCapabilities, allowFailure: true },
    );
    assert.equal(faultRes.captureCount, 2);
    assert.equal(faultRes.firstError?.step, "oversize-right");
    assert.match(faultRes.firstError?.message, /shell surface exceeds its physical extent budget/);
    assert.equal(faultRes.teardown.clean, true);
    assert.deepEqual(faultRes.teardown.resources, emptyResources);
  },
);

test(
  "unauthorized LayerSurface, PopupSurface, and SessionLock openings retire with E_CAPABILITY",
  { timeout: 60000 },
  async () => {
    const cases = [
      [
        "denied-layer",
        /shellSurfaces/,
        `import { LayerSurface, renderApp, renderShell, type NativeNode } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount(root: NativeNode) { return renderApp(() => { try { renderShell(() => <LayerSurface name="denied" width={40} height={40} />); } catch {} return <text>caught</text>; }, root); }`,
      ],
      [
        "denied-popup",
        /shellSurfaces/,
        `import { PopupSurface, renderApp, type NativeNode } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount(root: NativeNode) { return renderApp(() => <PopupSurface name="denied" parent="missing" anchorRect={{ x: 0, y: 0, width: 20, height: 10 }} width={80} height={40} />, root); }`,
      ],
      [
        "denied-lock",
        /sessionLock/,
        `import { renderApp, requestSessionLock, type NativeNode } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount(root: NativeNode) { return renderApp(() => { try { requestSessionLock(); } catch (e) { if (!(e instanceof Error && "code" in e && e.code === "E_CAPABILITY")) throw e; } return <text>caught</text>; }, root); }`,
      ],
    ];
    for (const [name, pattern, source] of cases) {
      const { result } = await run(name, await build(name, source), [capture("denied", "main")], {
        allowFailure: true,
      });
      assert.equal(result.firstError?.code, "E_CAPABILITY", name);
      assert.match(result.firstError?.message, pattern, name);
      assert.equal(result.captureCount, 0, name);
      assert.equal(result.teardown.clean, true, name);
      assert.deepEqual(result.teardown.resources, emptyResources, name);
    }
  },
);

test(
  "shell CSS custom properties, ownerless themes, targeted hotplug release, and LayerSurface namespaces",
  { timeout: 60000 },
  async () => {
    const controlFixture = path.join(temp.dir, "control-fixture.json");
    await writeJson(controlFixture, {
      schemaVersion: 1,
      id: "shell-control",
      services: { control: {} },
      events: [],
    });
    const send = (id, ...args) => ({
      id,
      op: "service.emit",
      channel: "control.message",
      value: { args, reply: { text: "" } },
    });
    const themeHeader = `import { onControlMessage } from "@hewel/zgui-services"; export const hostApiVersion = 1; const fill = "position: fixed; left: 0; top: 0; width: 100%; height: 100%; background-color: var(--color-primary);"; const theme = (c: string) => ":root { --color-primary: " + c + "; }";`;
    const runCtrl = async (name, source, steps, opts = {}) =>
      run(
        name,
        await build(name, source, {
          appName: opts.appName,
          capabilities: { shellSurfaces: true, controlChannel: true },
        }),
        steps,
        {
          profile: shellProfile,
          fixture: controlFixture,
          requiredCapabilities: ["pixels", "surface.multiple", "services.fixtures", "tree.inspect"],
          ...opts,
        },
      );
    const checkSwatch = async (out, surface, id, color) => {
      const artifact = `surfaces/${surface}/${id}`;
      assert.deepEqual(
        pixelAt(await readPng(path.join(out, `captures/${artifact}.png`)), 12, 12),
        color,
        artifact,
      );
      return readFrame(out, artifact);
    };

    // 1. Pure CSS custom property replacement presents on first settle.
    const { out: regOut } = await runCtrl(
      "region-theme",
      `${themeHeader}
     import { getOwner, LayerSurface, mountStylesheet, renderShell, runWithOwner } from "@hewel/zgui";
     function Content() {
       mountStylesheet("theme", theme("#ff0000"));
       const owner = getOwner();
       onControlMessage(() => { runWithOwner(owner, () => mountStylesheet("theme", theme("#7dd3fc"))); });
       return <box style={fill} />;
     }
     export function mount() { return renderShell(() => <LayerSurface name="left" output="left" anchor={["top", "left", "right"]} height={32}><Content /></LayerSurface>); }`,
      [
        setMonitors("plug-left", monLeft),
        { id: "settle-red", op: "settle" },
        capture("red", "left"),
        send("replace-theme", "replace-theme"),
        { id: "settle-blue", op: "settle" },
        capture("blue", "left"),
      ],
    );
    const redFrame = await checkSwatch(regOut, "left", "red", [255, 0, 0, 255]);
    const blueFrame = await checkSwatch(regOut, "left", "blue", [125, 211, 252, 255]);
    const settleBlue = await stepResult(regOut, "settle-blue");
    assert.equal(settleBlue.frameCurrent, true);
    assert.equal(blueFrame.readiness.timeUs, redFrame.readiness.timeUs);
    assert.equal(
      blueFrame.pixelPresentation.documentRevision,
      redFrame.pixelPresentation.documentRevision,
    );
    assert.ok(blueFrame.pixelPresentation.styleRevision > redFrame.pixelPresentation.styleRevision);
    assert.equal(blueFrame.pixelPresentation.styleRevision, settleBlue.requiredStyleRevision);

    // 2. Ownerless shell theme effect updates live layers and propagates to later popups.
    const { out: shOut } = await runCtrl(
      "shell-theme",
      `${themeHeader}
     import { createEffect, createSignal, getOwner, LayerSurface, mountShellStylesheet, onCleanup, PopupSurface, renderShell, Show } from "@hewel/zgui";
     export function mount() {
       return renderShell(() => {
         const [color, setColor] = createSignal("#ff0000");
         const [open, setOpen] = createSignal(false);
         let dispose: (() => void) | undefined;
         createEffect(color, v => { if (getOwner() !== null) throw new Error("expected ownerless"); dispose = mountShellStylesheet("theme", theme(v)); });
         onCleanup(() => dispose?.());
         onControlMessage(([cmd]) => { if (cmd === "replace-theme") setColor("#7dd3fc"); if (cmd === "open-popup") setOpen(true); });
         return <>
           <LayerSurface name="left" output="left" anchor={["top", "left", "right"]} height={32}><box style={fill} /></LayerSurface>
           <LayerSurface name="right" output="right" anchor={["top", "left", "right"]} height={32}><box style={fill} /></LayerSurface>
           <Show when={open()}><PopupSurface name="menu" parent="left" width={64} height={48} anchorRect={{ x: 8, y: 0, width: 32, height: 32 }}><box style={fill} /></PopupSurface></Show>
         </>;
       });
     }`,
      [
        setMonitors("plug-both", monLeft, monRight),
        capture("left-red", "left"),
        capture("right-red", "right"),
        send("replace-theme", "replace-theme"),
        { id: "settle-theme", op: "settle" },
        capture("left-blue", "left"),
        capture("right-blue", "right"),
        send("open-popup", "open-popup"),
        capture("menu-blue", "menu"),
      ],
    );
    for (const s of ["left", "right"]) {
      const r = await checkSwatch(shOut, s, `${s}-red`, [255, 0, 0, 255]);
      const b = await checkSwatch(shOut, s, `${s}-blue`, [125, 211, 252, 255]);
      assert.ok(b.pixelPresentation.styleRevision > r.pixelPresentation.styleRevision);
    }
    await checkSwatch(shOut, "menu", "menu-blue", [125, 211, 252, 255]);

    // 3. Targeted stylesheet releases after output hotplug retirement.
    const { out: hpOut } = await runCtrl(
      "targeted-hotplug",
      `${themeHeader}
     import { createEffect, createSignal, LayerSurface, mountStylesheet, renderShell, type NativeNode } from "@hewel/zgui";
     export function mount() {
       return renderShell(() => {
         const [target, setTarget] = createSignal<NativeNode>();
         const [enabled, setEnabled] = createSignal(true);
         createEffect(() => (enabled() ? target() : undefined), n => (n ? mountStylesheet("theme", theme("#ff0000"), n) : undefined));
         onControlMessage(([cmd]) => { setEnabled(cmd === "enable"); });
         return <>
           <LayerSurface name="left" output="left" anchor={["top", "left", "right"]} height={32}>
             <box ref={node => { setTarget(node); }} style={fill + "background-color: var(--color-primary, #0000ff);"} />
           </LayerSurface>
           <LayerSurface name="right" output="right"><box /></LayerSurface>
         </>;
       });
     }`,
      [
        setMonitors("plug", monLeft, monRight),
        capture("installed", "left"),
        setMonitors("unplug-left", monRight),
        send("disable", "disable"),
        setMonitors("replug-left", monLeft, monRight),
        capture("retired", "left"),
      ],
    );
    await checkSwatch(hpOut, "left", "installed", [255, 0, 0, 255]);
    await checkSwatch(hpOut, "left", "retired", [0, 0, 255, 255]);

    // 4. LayerSurface explicit/fallback namespaces, reactive recreation, and invalid rejection.
    const nsBundle = await build(
      "ns-shell",
      `import { createSignal, LayerSurface, onCleanup, renderShell } from "@hewel/zgui";
     import { onControlMessage } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     let mounts = 0; let cleanups = 0;
     function BarProbe() { const i = ++mounts; onCleanup(() => { cleanups += 1; }); return <text testId="bar-probe">{\`mount=\${i} cleanups=\${cleanups}\`}</text>; }
     export function mount() {
       return renderShell(() => {
         const [barNs, setBarNs] = createSignal<string | undefined>("z-shell-bar");
         const [barLayer, setBarLayer] = createSignal<"top" | "overlay">("top");
         onControlMessage(([cmd, arg]) => { if (cmd === "promote-layer") setBarLayer("overlay"); if (cmd === "set-ns") setBarNs(arg); if (cmd === "clear-ns") setBarNs(undefined); });
         return <>
           <LayerSurface name="wallpaper" output="left" namespace="z-shell-wallpaper" layer="background" anchor={["top", "right", "bottom", "left"]} exclusiveZone={-1}>
             <box style="position: fixed; left: 0; top: 0; width: 100%; height: 100%; background: #102030;" />
           </LayerSurface>
           <LayerSurface name="bar" output="left" namespace={barNs()} layer={barLayer()} anchor={["top", "left", "right"]} height={32} exclusiveZone={32}>
             <box style="position: fixed; left: 0; top: 0; width: 100%; height: 100%; background: #204060;" /><BarProbe />
           </LayerSurface>
           <LayerSurface name="fallback" output="left" layer="overlay" anchor={["bottom", "left", "right"]} height={24}>
             <box style="position: fixed; left: 0; top: 0; width: 100%; height: 100%; background: #305070;" />
           </LayerSurface>
         </>;
       });
     }`,
      { appName: "zshell-ns", capabilities: { shellSurfaces: true, controlChannel: true } },
    );
    const { out: nsOut, result: nsRes } = await run(
      "layer-namespaces",
      nsBundle,
      [
        setMonitors("plug-left", monLeft),
        capture("wall-init", "wallpaper"),
        capture("bar-init", "bar"),
        capture("fallback-init", "fallback"),
        send("promote-bar", "promote-layer"),
        { id: "settle-promote", op: "settle" },
        capture("bar-promoted", "bar"),
        send("retarget-ns", "set-ns", "z-shell-dock"),
        { id: "settle-dock", op: "settle" },
        capture("bar-dock", "bar"),
        send("reset-ns", "clear-ns"),
        { id: "settle-fallback", op: "settle" },
        capture("bar-fallback", "bar"),
      ],
      {
        profile: shellProfile,
        fixture: controlFixture,
        requiredCapabilities: ["pixels", "surface.multiple", "services.fixtures", "tree.inspect"],
      },
    );
    assert.equal(nsRes.firstError, null);
    assert.deepEqual((await readFrame(nsOut, "surfaces/wallpaper/wall-init")).layer, {
      namespace: "z-shell-wallpaper",
      output: "left",
      layer: "background",
      anchor: ["top", "right", "bottom", "left"],
      margin: { top: 0, right: 0, bottom: 0, left: 0 },
      exclusiveZone: -1,
      keyboard: "none",
    });
    const [barInit, barPromoted, barDock, barFallback] = await Promise.all(
      ["bar-init", "bar-promoted", "bar-dock", "bar-fallback"].map(id =>
        readFrame(nsOut, `surfaces/bar/${id}`),
      ),
    );
    assert.equal(barInit.layer.namespace, "z-shell-bar");
    assert.equal(barInit.layer.layer, "top");
    assert.equal(
      (await readFrame(nsOut, "surfaces/fallback/fallback-init")).layer.namespace,
      "dev.example.zshell-ns",
    );
    assert.equal(barPromoted.documentIdentity, barInit.documentIdentity);
    assert.equal(barPromoted.layer.layer, "overlay");
    assert.notEqual(barDock.documentIdentity, barPromoted.documentIdentity);
    assert.equal(barDock.layer.namespace, "z-shell-dock");
    assert.notEqual(barFallback.documentIdentity, barDock.documentIdentity);
    assert.equal(barFallback.layer.namespace, "dev.example.zshell-ns");
    for (const [cap, expectedText] of [
      ["bar-init", "mount=1 cleanups=0"],
      ["bar-promoted", "mount=1 cleanups=0"],
      ["bar-dock", "mount=2 cleanups=1"],
      ["bar-fallback", "mount=3 cleanups=2"],
    ]) {
      assert.equal(
        getNode(await readTree(nsOut, `surfaces/bar/${cap}`), "bar-probe").text,
        expectedText,
        cap,
      );
    }
    const { result: badReactive } = await run(
      "layer-invalid-namespace",
      nsBundle,
      [
        setMonitors("plug-left", monLeft),
        send("bad-ns", "set-ns", ""),
        { id: "settle-bad", op: "settle" },
      ],
      {
        profile: shellProfile,
        fixture: controlFixture,
        requiredCapabilities: ["pixels", "surface.multiple", "services.fixtures"],
        allowFailure: true,
      },
    );
    const badMountBundle = await build(
      "bad-mount-ns",
      `import { LayerSurface, renderShell } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount() { return renderShell(() => <LayerSurface name="bad" output="left" namespace={"z-shell\\u0000bar"} />); }`,
      { capabilities: { shellSurfaces: true } },
    );
    const { result: badMount } = await run(
      "layer-bad-mount-namespace",
      badMountBundle,
      [{ id: "s0", op: "settle" }],
      { profile: shellProfile, allowFailure: true },
    );
    for (const bad of [badReactive, badMount]) {
      assert.equal(bad.exitCode, 3);
      assert.equal(bad.firstError?.code, "E_JS_EXCEPTION");
      assert.match(bad.firstError?.message ?? "", /invalid layer namespace/);
      assert.deepEqual(bad.teardown.resources, emptyResources);
    }
    assert.equal(badMount.teardown.clean, true);
  },
);

test(
  "PopupSurface nesting/dismissal, WindowSurface auto-height/insets, and renderApp window controls",
  { timeout: 60000 },
  async () => {
    const pLeft = { ...monLeft, width: 320, height: 240, scale: 1 };
    const pRight = {
      ...pLeft,
      id: "right",
      name: "Right",
      x: 320,
      width: 640,
      height: 480,
      scale: 2,
    };
    const winOpts = { width: 400, height: 240, scale: 1 };
    const { out: popOut, result: popRes } = await run(
      "popup-lifecycle",
      popupBundle,
      [
        setMonitors("outputs", pLeft, pRight),
        capture("bar-initial", "bar"),
        capture("menu-initial", "menu"),
        capture("submenu-initial", "submenu"),
        assertText("before-dismiss", "main", "dismissals", "0:0"),
        click("main", "move-anchor"),
        advance("dispatch-resize"),
        capture("menu-updated", "menu"),
        { id: "dismiss-menu", op: "popupDone", surface: "menu" },
        advance("present-dismissal"),
        assertText("after-dismiss", "main", "dismissals", "1:0"),
        click("main", "move-anchor", "move-dismissed-anchor"),
        advance("dispatch-move"),
        setMonitors("after-anchor-move", pLeft, pRight),
        assertText("no-repeat-dismissal", "main", "dismissals", "1:0"),
        click("main", "remove-menus"),
        advance("dispatch-remove-menus"),
        click("main", "declare-menus"),
        advance("dispatch-declare-menus"),
        capture("menu-redeclared", "menu"),
        capture("submenu-redeclared", "submenu"),
        click("main", "remove-bar"),
        advance("dispatch-remove-bar"),
        setMonitors("after-bar-removal", pLeft, pRight),
        assertText("cascade-is-not-dismissal", "main", "dismissals", "1:0"),
        click("main", "restore-bar"),
        advance("dispatch-restore"),
        { id: "replace-session", op: "surface.recreate", surface: "main" },
        capture("submenu-reloaded", "submenu"),
      ],
      winOpts,
    );
    const initialDocs = new Set();
    for (const [surface, text, w, h] of [
      ["bar", "Bar", 640, 56],
      ["menu", "Bar menu", 240, 192],
      ["submenu", "Nested menu", 176, 144],
    ]) {
      const art = `surfaces/${surface}/${surface}-initial`;
      const [tree, frame, img] = await Promise.all([
        readTree(popOut, art),
        readFrame(popOut, art),
        readPng(path.join(popOut, `captures/${art}.png`)),
      ]);
      assert.equal(tree.surface, surface);
      assert.equal(getNode(tree, "content").text, text);
      assert.equal(frame.generation, 1);
      assert.equal(frame.scale, 2);
      assert.deepEqual([img.width, img.height], [w, h]);
      initialDocs.add(frame.documentIdentity);
    }
    assert.equal(initialDocs.size, 3);
    assert.equal(
      (await readFrame(popOut, "surfaces/menu/menu-updated")).documentIdentity,
      (await readFrame(popOut, "surfaces/menu/menu-initial")).documentIdentity,
    );
    const rPng = await readPng(path.join(popOut, "captures/surfaces/menu/menu-updated.png"));
    assert.deepEqual([rPng.width, rPng.height], [260, 192]);
    for (const s of ["menu", "submenu"]) {
      const f = await readFrame(popOut, `surfaces/${s}/${s}-redeclared`);
      assert.equal(f.generation, 1);
      assert.ok(!initialDocs.has(f.documentIdentity));
    }
    assert.deepEqual((await stepResult(popOut, "after-anchor-move")).surfaces.toSorted(), [
      "bar",
      "main",
    ]);
    assert.deepEqual((await stepResult(popOut, "after-bar-removal")).surfaces.toSorted(), ["main"]);
    assert.equal((await readFrame(popOut, "surfaces/submenu/submenu-reloaded")).generation, 2);
    assert.equal(popRes.captureCount, 7);

    // WindowSurface + auto-height PopupSurface sizing, inputRegion pass-through, and 1.25x geometryInsets.
    const wMon = { ...monDp1, width: 1280, height: 800 };
    const { out: autoOut, result: autoRes } = await run(
      "window-and-auto-popup",
      windowAutoBundle,
      [
        setMonitors("outputs", wMon),
        capture("settings-initial", "settings"),
        capture("auto-120", "auto-menu"),
        click("main", "fix-popup"),
        advance("s1"),
        capture("fixed-180", "auto-menu"),
        click("main", "auto-popup"),
        advance("s2"),
        capture("auto-restored", "auto-menu"),
        click("main", "set-260"),
        advance("s3"),
        capture("auto-260", "auto-menu"),
        click("main", "set-700"),
        advance("s4"),
        capture("auto-700", "auto-menu"),
        click("main", "set-80"),
        advance("s5"),
        capture("auto-80", "auto-menu"),
        click("main", "resize-win"),
        advance("s6"),
        capture("settings-resized", "settings"),
      ],
      winOpts,
    );
    const sInitPng = await readPng(
      path.join(autoOut, "captures/surfaces/settings/settings-initial.png"),
    );
    const sResizedPng = await readPng(
      path.join(autoOut, "captures/surfaces/settings/settings-resized.png"),
    );
    assert.deepEqual([sInitPng.width, sInitPng.height], [480, 320]);
    assert.deepEqual([sResizedPng.width, sResizedPng.height], [560, 320]);
    const sInitTree = await readTree(autoOut, "surfaces/settings/settings-initial");
    assert.equal(getNode(sInitTree, "settings-title").text, "Settings");
    assert.equal(getNode(sInitTree, "settings-root").boundsLogical.height, 320);
    assert.equal(
      (await readFrame(autoOut, "surfaces/settings/settings-resized")).documentIdentity,
      (await readFrame(autoOut, "surfaces/settings/settings-initial")).documentIdentity,
    );
    for (const [cap, h, ov] of [
      ["auto-120", 120, false],
      ["fixed-180", 180, undefined],
      ["auto-restored", 120, undefined],
      ["auto-260", 260, false],
      ["auto-700", 400, true],
      ["auto-80", 80, false],
    ]) {
      const png = await readPng(path.join(autoOut, `captures/surfaces/auto-menu/${cap}.png`));
      assert.deepEqual([png.width, png.height], [240, h], cap);
      const tree = await readTree(autoOut, `surfaces/auto-menu/${cap}`);
      if (ov !== undefined)
        assert.equal(getNode(tree, "auto-scroll").scrollMetrics?.overflowY, ov, cap);
      if (cap === "fixed-180") assert.equal(getNode(tree, "auto-scroll").boundsLogical.height, 180);
    }
    assert.equal(
      (await readFrame(autoOut, "surfaces/auto-menu/auto-restored")).documentIdentity,
      (await readFrame(autoOut, "surfaces/auto-menu/fixed-180")).documentIdentity,
    );
    assert.equal(autoRes.captureCount, 8);

    const { out: hitOut } = await run(
      "popup-input-region-hit",
      windowAutoBundle,
      [
        setMonitors("outputs", wMon),
        click("main", "open-shaped"),
        advance("s1"),
        click("shaped-menu", "inside-hit"),
        advance("s2"),
        capture("after-inside", "shaped-menu"),
      ],
      winOpts,
    );
    assert.equal(
      getNode(await readTree(hitOut, "surfaces/shaped-menu/after-inside"), "shaped-hits").text,
      "hits=1",
    );
    const { result: blocked } = await run(
      "popup-input-region-passthrough",
      windowAutoBundle,
      [
        setMonitors("outputs", wMon),
        click("main", "open-shaped"),
        advance("s1"),
        click("shaped-menu", "outside-hit"),
      ],
      { ...winOpts, allowFailure: true },
    );
    assert.notEqual(blocked.exitCode, 0);

    const { out: insetOut, result: insetRes } = await run(
      "popup-geometry-insets-125x",
      windowAutoBundle,
      [
        setMonitors("outputs", { ...wMon, scale: 1.25 }),
        click("main", "open-shadow"),
        advance("s1"),
        click("shadow-card", "shadow-panel"),
        advance("s2"),
        capture("shadow-initial", "shadow-card"),
        click("main", "swap-shadow-insets"),
        advance("s3"),
        capture("shadow-swapped", "shadow-card"),
      ],
      {
        ...winOpts,
        profile: transparentInsetsProfile,
        requiredCapabilities: ["pixels", "capture.transparent", "surface.multiple"],
      },
    );
    assert.equal(insetRes.teardown?.clean, true);
    const shPng = await readPng(
      path.join(insetOut, "captures/surfaces/shadow-card/shadow-initial.png"),
    );
    assert.deepEqual([shPng.width, shPng.height], [520, 320]);
    assert.deepEqual(pixelAt(shPng, 2, 2), [0, 0, 0, 0]);
    const centerPx = pixelAt(shPng, 260, 160);
    assert.equal(centerPx[3], 255);
    assert.ok(centerPx[2] > 200);
    const shFrame = await readFrame(insetOut, "surfaces/shadow-card/shadow-initial");
    assert.deepEqual(shFrame.windowGeometry, { x: 28, y: 28, width: 360, height: 200 });
    assert.ok(Array.isArray(shFrame.blurRegion) && shFrame.blurRegion.length > 1);
    assert.equal(shFrame.blurRegion[0].y, 28);
    assert.equal(shFrame.blurRegion.at(-1).y + shFrame.blurRegion.at(-1).height, 228);
    assert.ok(shFrame.blurRegion[0].x > 28 && shFrame.blurRegion[0].width < 360);
    const midStrip = shFrame.blurRegion[Math.floor(shFrame.blurRegion.length / 2)];
    assert.deepEqual([midStrip.x, midStrip.width], [28, 360]);
    assert.equal(
      getNode(await readTree(insetOut, "surfaces/shadow-card/shadow-initial"), "shadow-hits").text,
      "shadow=1",
    );
    const swPng = await readPng(
      path.join(insetOut, "captures/surfaces/shadow-card/shadow-swapped.png"),
    );
    assert.deepEqual([swPng.width, swPng.height], [520, 320]);
    assert.deepEqual(
      (await readFrame(insetOut, "surfaces/shadow-card/shadow-swapped")).windowGeometry,
      { x: 12, y: 28, width: 360, height: 200 },
    );

    // renderApp primary window controls, close veto, force close, and auxiliary WindowSurface without shellSurfaces.
    const controlsBundle = await build(
      "window-controls",
      `import { Button, Show, WindowSurface, beginWindowMoveDrag, closeWindow, createSignal, onCloseRequest, renderApp, setWindowDecorations, setWindowFullscreen, setWindowMaximized, setWindowMinimized, setWindowTitle, useWindowState, type NativeNode } from "@hewel/zgui";
     import { ThemeProvider } from "@hewel/zgui/components";
     export const hostApiVersion = 1;
     function PrefsWindow(props: { readonly dirty: () => boolean; readonly sharedLabel: () => string }) {
       const [vetoed, setVetoed] = createSignal(0);
       onCloseRequest(e => { if (props.dirty()) { setVetoed(n => n + 1); e.preventDefault(); } });
       return <column style="width: 100%; height: 100%; padding: 12px; gap: 8px; background: var(--zui-color-background)">
         <text testId="prefs-shared">{props.sharedLabel()}</text>
         <text testId="prefs-veto-count">{String(vetoed())}</text>
         <Button testId="prefs-retitle" onClick={() => setWindowTitle("Prefs Updated")}>Retitle</Button>
         <Button testId="prefs-force-close" onClick={() => closeWindow({ force: true })}>Close</Button>
       </column>;
     }
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [dirty, setDirty] = createSignal(true);
         const [confirmOpen, setConfirmOpen] = createSignal(false);
         const [prefsOpen, setPrefsOpen] = createSignal(false);
         const [prefsDirty] = createSignal(true);
         const [prefsClosed, setPrefsClosed] = createSignal(0);
         const [sharedLabel, setSharedLabel] = createSignal("theme:dark");
         const [scheme, setScheme] = createSignal<"dark" | "light">("dark");
         const winState = useWindowState();
         onCloseRequest(e => { if (dirty()) { e.preventDefault(); setConfirmOpen(true); } });
         return <ThemeProvider scheme={scheme()}>
           <column style="width: 100%; height: 100%; padding: 12px; gap: 8px">
             <text testId="state-title">{winState().title}</text>
             <text testId="state-flags">{\`fs=\${winState().fullscreen},max=\${winState().maximized},min=\${winState().minimized},dec=\${winState().decorations}\`}</text>
             <text testId="confirm-status">{confirmOpen() ? "CONFIRM_DIALOG_OPEN" : "IDLE"}</text>
             <text testId="prefs-closed-count">{String(prefsClosed())}</text>
             <row style="gap: 6px; flex-wrap: wrap">
               <Button testId="btn-controls" onClick={() => { setWindowTitle("Markdown Studio — draft.md*"); setWindowFullscreen(true); setWindowMaximized(true); setWindowMinimized(true); setWindowDecorations("no-title-bar"); beginWindowMoveDrag(); }}>Apply</Button>
               <Button testId="btn-open-prefs" onClick={() => setPrefsOpen(true)}>Prefs</Button>
               <Button testId="btn-flip-theme" onClick={() => { setScheme("light"); setSharedLabel("theme:light"); }}>Flip</Button>
               <Button testId="btn-force-close-main" onClick={() => closeWindow({ force: true })}>Close</Button>
               <Button testId="btn-clear-dirty" onClick={() => setDirty(false)}>Save</Button>
             </row>
             <Show when={prefsOpen()}>
               <WindowSurface name="prefs" title="Preferences" width={360} height={220} onClose={() => { setPrefsClosed(n => n + 1); setPrefsOpen(false); }}>
                 <PrefsWindow dirty={prefsDirty} sharedLabel={sharedLabel} />
               </WindowSurface>
             </Show>
           </column>
         </ThemeProvider>;
       }, root);
     }`,
    );
    const { out: ctrlOut, result: ctrlRes } = await run(
      "window-controls",
      controlsBundle,
      [
        advance("s0", 32),
        click("main", "btn-controls", "apply"),
        advance("s1", 32),
        assertText("t-title", "main", "state-title", "Markdown Studio — draft.md*"),
        assertText("t-flags", "main", "state-flags", "fs=true,max=true,min=true,dec=no-title-bar"),
        capture("main-controls", "main"),
        { id: "close-main-veto", op: "surface.closeRequest", surface: "main" },
        assertText("t-confirm", "main", "confirm-status", "CONFIRM_DIALOG_OPEN"),
        click("main", "btn-open-prefs", "open-prefs"),
        advance("s2", 32),
        assertText("t-dark", "prefs", "prefs-shared", "theme:dark"),
        click("main", "btn-flip-theme", "flip-theme"),
        advance("s3", 32),
        assertText("t-light", "prefs", "prefs-shared", "theme:light"),
        click("prefs", "prefs-retitle", "retitle-prefs"),
        advance("s4", 32),
        capture("prefs-window", "prefs"),
        { id: "close-prefs-veto", op: "surface.closeRequest", surface: "prefs" },
        assertText("t-veto", "prefs", "prefs-veto-count", "1"),
        click("prefs", "prefs-force-close", "force-close-prefs"),
        advance("s5", 32),
        assertText("t-closed", "main", "prefs-closed-count", "1"),
        click("main", "btn-force-close-main", "force-close-main"),
      ],
      { width: 640, height: 320, scale: 1 },
    );
    assert.deepEqual((await readFrame(ctrlOut, "main-controls")).window, {
      title: "Markdown Studio — draft.md*",
      fullscreen: true,
      maximized: true,
      minimized: true,
      decorations: "no-title-bar",
      moveDragCount: 1,
    });
    assert.equal(
      (await readFrame(ctrlOut, "surfaces/prefs/prefs-window")).window.title,
      "Prefs Updated",
    );
    assert.equal(
      getNode(await readTree(ctrlOut, "surfaces/prefs/prefs-window"), "prefs-shared").text,
      "theme:light",
    );
    for (const id of ["close-main-veto", "close-prefs-veto"]) {
      const r = await stepResult(ctrlOut, id);
      assert.deepEqual([r.vetoed, r.closed], [true, false], id);
    }
    assert.equal(ctrlRes.teardown?.clean, true);
  },
);

test(
  "SessionLockSurface coverage, unlock, refusal, fault fallback, recreation, and monotonic lock IDs",
  { timeout: 60000 },
  async () => {
    const lockLeft = { ...monLeft, width: 320, height: 240, scale: 1 };
    const lockRight = { ...lockLeft, id: "right", name: "Right", x: 320, width: 400, scale: 2 };
    const lockSpare = { ...lockLeft, id: "spare", name: "Spare", x: 720 };
    const lockOpts = {
      requiredCapabilities: [
        "session-lock",
        "surface.multiple",
        "pixels",
        "input.pointer",
        "selectors.test-id",
        "virtual-time",
      ],
      width: 400,
      height: 240,
      scale: 1,
    };
    const startLock = [
      setMonitors("initial-outputs", lockLeft, lockSpare),
      click("main", "start", "start"),
      advance("dispatch-start"),
    ];

    // 1. Multi-output lock, hotplug, undeclared spare fallback, and explicit unlock.
    const { out: uOut, result: uRes } = await run(
      "lock-unlock",
      sessionLockBundle,
      [
        ...startLock,
        capture("left-locked", "lock-left"),
        setMonitors("hotplug", lockLeft, lockRight, lockSpare),
        advance("p1"),
        capture("right-locked", "lock-right"),
        setMonitors("remove-left", lockRight, lockSpare),
        advance("p2"),
        click("lock-right", "unlock", "unlock"),
        advance("p3"),
        capture("unlocked", "main"),
      ],
      lockOpts,
    );
    for (const [output, width] of [
      ["left", 320],
      ["right", 400],
    ]) {
      const file = `surfaces/lock-${output}/${output}-locked`;
      assert.equal(getNode(await readTree(uOut, file), "state").text, `locked:${output}`);
      assert.equal((await readPng(path.join(uOut, `captures/${file}.png`))).width, width);
    }
    const removed = await stepResult(uOut, "remove-left");
    assert.deepEqual(removed.surfaces.toSorted(), ["lock-right", "main"]);
    verifyLock(removed.readiness.sessionLock, "locked", 0, ["right", "spare"], ["spare"]);
    assert.equal(getNode(await readTree(uOut, "unlocked"), "state").text, "unlocked");
    verifyLock(await lockTrace(uOut), "unlocked", 1);
    assert.deepEqual(uRes.teardown.resources, emptyResources);

    // 2. Compositor refusal never attaches lock surfaces or sends unlock.
    const { out: refOut, result: refRes } = await run(
      "lock-refused",
      sessionLockBundle,
      [...startLock, capture("refused", "main")],
      { ...lockOpts, fixture: lockRefusalFixture },
    );
    assert.equal(getNode(await readTree(refOut, "refused"), "state").text, "refused");
    verifyLock(await lockTrace(refOut), "refused", 0);
    assert.deepEqual(refRes.teardown.resources, emptyResources);

    // 3. Faults keep Rust fallback coverage without unlocking.
    for (const [action, code] of [
      ["throw", "E_JS_EXCEPTION"],
      ["budget", "E_JOB_BUDGET"],
      ["arm", "E_TEARDOWN"],
    ]) {
      const { out: fOut, result: fRes } = await run(
        `lock-fault-${action}`,
        sessionLockBundle,
        [
          ...startLock,
          capture("locked", "lock-left"),
          click("lock-left", action, action),
          advance("dispatch"),
        ],
        { ...lockOpts, allowFailure: true },
      );
      assert.equal(fRes.captureCount, 1, action);
      assert.equal(fRes.firstError?.code, code, action);
      if (code === "E_TEARDOWN") assert.match(fRes.firstError.message, /disposal/);
      verifyLock(await lockTrace(fOut), "locked", 0, ["left", "spare"]);
      assert.deepEqual(fRes.teardown.resources, emptyResources);
    }

    // 4. Surface recreation retires JS without releasing platform lock.
    const { out: retOut, result: retRes } = await run(
      "lock-retire",
      sessionLockBundle,
      [
        ...startLock,
        capture("locked", "lock-left"),
        { id: "retire", op: "surface.recreate", surface: "main" },
      ],
      lockOpts,
    );
    const recreated = await stepResult(retOut, "retire");
    assert.equal(recreated.retired.clean, true);
    verifyLock(recreated.readiness.sessionLock, "locked", 0, ["left", "spare"]);
    verifyLock(await lockTrace(retOut), "locked", 0, ["left", "spare"]);
    assert.equal(retRes.generation, 2);

    // 5. Monotonic lock IDs across compositor outcomes and recreation.
    const idBundle = await build(
      "lock-identity",
      `import { getSessionGeneration, renderApp, requestSessionLock, type NativeNode } from "@hewel/zgui";
     const generation = getSessionGeneration();
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const first = requestSessionLock();
         const second = requestSessionLock();
         const requested = first.id;
         return <text testId="identity">{JSON.stringify([generation, getSessionGeneration(), requested, first.id, second.id, first.state()])}</text>;
       }, root);
     }`,
      { capabilities: { sessionLock: true } },
    );
    const { out: idOut, result: idRes } = await run(
      "lock-identity",
      idBundle,
      [
        advance("first-lock"),
        capture("first", "main"),
        { id: "recreate", op: "surface.recreate", surface: "main" },
        advance("second-lock"),
        capture("second", "main"),
      ],
      { ...lockOpts, fixture: lockRefusalFixture },
    );
    const readId = async (capId, expectedState) => {
      const [gen, mounted, req, first, second, state] = JSON.parse(
        getNode(await readTree(idOut, capId), "identity").text,
      );
      assert.equal(gen, mounted);
      assert.equal(first, req);
      assert.equal(state, expectedState);
      assert.ok([gen, first, second].every(v => Number.isSafeInteger(v) && v > 0));
      assert.ok(first < second);
      return { gen, first, second };
    };
    const before = await readId("first", "refused");
    const after = await readId("second", "locked");
    assert.ok(
      after.gen > before.gen && after.gen === idRes.generation && after.first > before.second,
    );
    assert.equal((await lockTrace(idOut)).unlockCount, 0);
  },
);

test(
  "transparent surfaces preserve straight alpha on main, pure-shell, and themed layers while SessionLockSurface stays opaque",
  { timeout: 60000 },
  async () => {
    const tCaps = ["pixels", "capture.transparent"];
    const tMon = { ...monLeft, width: 320, height: 240, scale: 1 };

    // 1. Main straight alpha.
    const mainBundle = await build(
      "transparent-main",
      `import { renderApp, type NativeNode } from "@hewel/zgui";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => <box>
         <box style="display: block; position: fixed; left: 20px; top: 10px; width: 30px; height: 30px; background: rgba(204, 102, 51, 0.5)" />
         <box style="display: block; position: fixed; left: 60px; top: 10px; width: 30px; height: 30px; background: #123456" />
       </box>, root);
     }`,
    );
    const { out: mOut } = await run("transparent-main", mainBundle, [capture("main", "main")], {
      profile: transparentProfile,
      requiredCapabilities: tCaps,
    });
    assertTransparentRenderer((await readFrame(mOut, "main")).renderer);
    const mImg = await readPng(path.join(mOut, "captures/main.png"));
    assertRgba(pixelAt(mImg, 5, 5), [0, 0, 0, 0]);
    assertRgba(pixelAt(mImg, 30, 20), [204, 102, 51, 128], 2);
    assertRgba(pixelAt(mImg, 70, 20), [18, 52, 86, 255]);

    // 2 & 3. Pure-shell transparent surround + ThemeProvider inherited tokens without painting canvas.
    const shellCases = [
      [
        "transparent-shell",
        transparentShellProfile,
        `import { LayerSurface, PopupSurface, renderShell } from "@hewel/zgui"; export const hostApiVersion = 1; const Card = () => <box style="display: block; position: fixed; left: 12px; top: 12px; width: 28px; height: 24px; background: #123456" />; export function mount() { return renderShell(() => <><LayerSurface name="bar" output="left" width={80} height={48}><Card /></LayerSurface><PopupSurface name="menu" parent="bar" anchorRect={{ x: 12, y: 12, width: 28, height: 24 }} width={64} height={48}><Card /></PopupSurface></>); }`,
      ],
      [
        "transparent-themed-shell",
        transparentProfile,
        `import { LayerSurface, PopupSurface, renderApp, type NativeNode } from "@hewel/zgui"; import { ThemeProvider } from "@hewel/zgui/components"; export const hostApiVersion = 1; const Card = () => <box style="position: fixed; left: 12px; top: 12px; width: 28px; height: 24px; background: var(--zui-color-background)" />; export function mount(root: NativeNode) { return renderApp(() => <ThemeProvider scheme="dark" dark={{ tokens: { "--zui-color-background": "#123456" } }}><LayerSurface name="bar" output="left" width={80} height={48}><Card /></LayerSurface><PopupSurface name="menu" parent="bar" anchorRect={{ x: 12, y: 12, width: 28, height: 24 }} width={64} height={48}><Card /></PopupSurface></ThemeProvider>, root); }`,
      ],
    ];
    for (const [name, prof, src] of shellCases) {
      const { out, result } = await run(
        name,
        await build(name, src, { capabilities: { shellSurfaces: true } }),
        [setMonitors("output", tMon), capture("bar", "bar"), capture("menu", "menu")],
        { profile: prof, requiredCapabilities: tCaps },
      );
      assert.equal(result.captureCount, 2, name);
      assert.equal(result.teardown.clean, true, name);
      for (const s of ["bar", "menu"]) {
        const art = `surfaces/${s}/${s}`;
        assertTransparentRenderer((await readFrame(out, art)).renderer);
        const img = await readPng(path.join(out, `captures/${art}.png`));
        assertRgba(pixelAt(img, 4, 4), [0, 0, 0, 0]);
        assertRgba(pixelAt(img, img.width - 5, img.height - 5), [0, 0, 0, 0]);
        assertRgba(pixelAt(img, 20, 20), [18, 52, 86, 255]);
      }
    }

    // 4. Opaque SessionLockSurface even when :root { background-color: transparent; }.
    const lockAlphaBundle = await build(
      "transparent-lock",
      `import { Button, SessionLockSurface, mountShellStylesheet, renderApp, requestSessionLock, type NativeNode } from "@hewel/zgui";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         mountShellStylesheet("theme", ":root { --swatch: #123456; }");
         return <column>
           <Button testId="lock" onClick={() => requestSessionLock()}>Lock</Button>
           <box style="position: fixed; left: 10px; top: 50px; width: 30px; height: 30px; background: var(--swatch)" />
           <SessionLockSurface name="lock-left" output="left"><box style="position: fixed; left: 10px; top: 10px; width: 30px; height: 30px; background: var(--swatch)" /></SessionLockSurface>
         </column>;
       }, root);
     }`,
      {
        capabilities: { sessionLock: true },
        files: { "src/app.css": ":root { background-color: transparent; }\n" },
      },
    );
    const { out: lOut } = await run(
      "transparent-lock",
      lockAlphaBundle,
      [
        setMonitors("output", { ...monLeft, width: 120, height: 80 }),
        capture("main", "main"),
        click("main", "lock", "request"),
        advance("dispatch"),
        capture("lock-left", "lock-left"),
      ],
      { profile: transparentProfile, requiredCapabilities: [...tCaps, "session-lock"] },
    );
    assertTransparentRenderer((await readFrame(lOut, "main")).renderer);
    assertRgba(
      pixelAt(await readPng(path.join(lOut, "captures/main.png")), 20, 60),
      [18, 52, 86, 255],
    );
    const lockArt = "surfaces/lock-left/lock-left";
    assert.equal((await readFrame(lOut, lockArt)).renderer.alphaMode, "Opaque");
    const lImg = await readPng(path.join(lOut, `captures/${lockArt}.png`));
    assertRgba(pixelAt(lImg, 119, 79), [0, 0, 0, 255]);
    assertRgba(pixelAt(lImg, 20, 20), [18, 52, 86, 255]);
  },
);

test(
  "blurRegion lifecycle across Window/Layer/Popup/SessionLock, pass-through, and live mode transitions",
  { timeout: 60000 },
  async () => {
    const bCaps = ["pixels", "capture.transparent", "surface.multiple"];
    const { out, result } = await run(
      "blur-region-lifecycle",
      unifiedBlurBundle,
      [
        setMonitors("outputs", monDp1),
        capture("win-default", "glass-win"),
        capture("layer-default", "glass-bar"),
        capture("pop-default", "glass-pop"),
        click("main", "win-rects"),
        click("main", "layer-rects"),
        click("main", "pop-rects"),
        advance("a1"),
        capture("win-rects", "glass-win"),
        capture("layer-rects", "glass-bar"),
        capture("pop-rects", "glass-pop"),
        click("main", "win-node"),
        click("main", "layer-node"),
        click("main", "pop-node"),
        advance("a2"),
        capture("win-node", "glass-win"),
        capture("layer-node", "glass-bar"),
        capture("pop-node", "glass-pop"),
        click("main", "win-move"),
        click("main", "layer-move"),
        advance("a3"),
        capture("win-moved", "glass-win"),
        capture("layer-moved", "glass-bar"),
        click("main", "win-hide"),
        advance("a4"),
        capture("win-hidden", "glass-win"),
        click("main", "win-show"),
        advance("a5"),
        capture("win-shown", "glass-win"),
        click("main", "win-detach"),
        advance("a6"),
        capture("win-detached", "glass-win"),
        click("main", "win-full"),
        click("main", "layer-full"),
        click("main", "pop-full"),
        advance("a7"),
        capture("win-full", "glass-win"),
        capture("layer-full", "glass-bar"),
        capture("pop-full", "glass-pop"),
        click("glass-bar", "layer-hit"),
        click("glass-pop", "popup-hit"),
        advance("a8"),
        click("main", "layer-node", "layer-node-before-recreate"),
        advance("a9"),
        { id: "recreate-bar", op: "surface.recreate", surface: "glass-bar" },
        advance("a10"),
        capture("layer-recreated", "glass-bar"),
        click("main", "win-clear"),
        click("main", "layer-clear"),
        advance("a11"),
        capture("win-cleared", "glass-win"),
        capture("layer-cleared", "glass-bar"),
        { id: "dismiss-pop", op: "popupDone", surface: "glass-pop" },
        advance("a12"),
        click("main", "pop-reopen"),
        advance("a13"),
        capture("pop-reopened", "glass-pop"),
        { id: "enable-lock-shapes", op: "setBlurShapesSupported", supported: true },
        click("main", "lock-start"),
        advance("a14"),
        capture("lock-surface", "lock-dp1"),
        capture("main-final", "main"),
      ],
      { profile: blurProfile, requiredCapabilities: [...bCaps, "session-lock"] },
    );
    assert.equal(result.teardown?.clean, true);
    for (const [cap, s] of [
      ["win-default", "glass-win"],
      ["layer-default", "glass-bar"],
      ["pop-default", "glass-pop"],
    ]) {
      const f = await readFrame(out, `surfaces/${s}/${cap}`);
      assert.equal(f.blurRegion, "none");
      assert.ok(!Object.hasOwn(f, "blurShapes"));
      assertTransparentRenderer(f.renderer);
    }
    const blurExpectations = [
      [
        "glass-win/win-rects",
        [
          { x: 10, y: 12, width: 80, height: 30 },
          { x: 120, y: 16, width: 60, height: 24 },
        ],
      ],
      [
        "glass-bar/layer-rects",
        [
          { x: 4, y: 6, width: 90, height: 28 },
          { x: 140, y: 8, width: 70, height: 20 },
        ],
      ],
      ["glass-pop/pop-rects", [{ x: 8, y: 8, width: 100, height: 40 }]],
      ["glass-win/win-node", [{ x: 16, y: 20, width: 96, height: 44 }]],
      ["glass-win/win-moved", [{ x: 64, y: 42, width: 96, height: 44 }]],
      ["glass-win/win-hidden", "none"],
      ["glass-win/win-shown", [{ x: 64, y: 42, width: 96, height: 44 }]],
      ["glass-win/win-detached", "none"],
      ["glass-bar/layer-node", [{ x: 24, y: 10, width: 120, height: 36 }]],
      ["glass-bar/layer-moved", [{ x: 180, y: 10, width: 120, height: 36 }]],
      ["glass-pop/pop-node", [{ x: 12, y: 14, width: 110, height: 48 }]],
      ["glass-win/win-full", "full"],
      ["glass-bar/layer-full", "full"],
      ["glass-pop/pop-full", "full"],
      ["glass-bar/layer-recreated", [{ x: 180, y: 10, width: 120, height: 36 }]],
      ["glass-win/win-cleared", "none"],
      ["glass-bar/layer-cleared", "none"],
      ["glass-pop/pop-reopened", "full"],
    ];
    for (const [art, expected] of blurExpectations) {
      assert.deepEqual((await readFrame(out, `surfaces/${art}`)).blurRegion, expected, art);
    }
    assert.notEqual(
      (await readFrame(out, "surfaces/glass-bar/layer-recreated")).documentIdentity,
      (await readFrame(out, "surfaces/glass-bar/layer-moved")).documentIdentity,
    );
    const lockFrame = await readFrame(out, "surfaces/lock-dp1/lock-surface");
    assert.deepEqual([lockFrame.blurRegion, lockFrame.blurShapes], ["none", "none"]);
    assert.equal(
      pixelAt(
        await readPng(path.join(out, "captures/surfaces/lock-dp1/lock-surface.png")),
        10,
        10,
      )[3],
      255,
    );
    assert.equal(
      getNode(await readTree(out, "main-final"), "status").text,
      "layerClicks=1 popupClicks=1 dismissed=1 lock=locked",
    );

    // Pass-through gap stays non-clickable under blurRegion="full".
    const { result: gapRes } = await run(
      "blur-full-input-passthrough",
      unifiedBlurBundle,
      [
        setMonitors("outputs", monDp1),
        click("main", "layer-full"),
        advance("a1"),
        click("glass-bar", "layer-gap"),
      ],
      { profile: blurProfile, requiredCapabilities: bCaps, allowFailure: true },
    );
    assert.equal(gapRes.status, "failed");
    assert.equal(gapRes.teardown?.clean, true);

    // Pure-shell live region/shape transitions and shape-only startup without duplicate updates.
    const clearShell = {
      width: 320,
      height: 120,
      scale: 1,
      opaque: false,
      background: "#00000000",
    };
    const [pureBlurDefault, pureBlurShapes, capBundle] = await Promise.all([
      writeProfile("pure-shell-blur-default", { pureShell: true, surface: clearShell }),
      writeProfile("pure-shell-blur-shapes", {
        pureShell: true,
        blurShapes: true,
        surface: clearShell,
      }),
      build(
        "blur-capability",
        `import { LayerSurface, createEffect, createSignal, getBackgroundBlurMode, getBackgroundBlurSupported, mountShellStylesheet, renderShell } from "@hewel/zgui";
       export const hostApiVersion = 1;
       export function mount() {
         return renderShell(() => {
           mountShellStylesheet("reset", ":root { padding: 0; background-color: transparent; }");
           const [obs, setObs] = createSignal(0);
           createEffect(getBackgroundBlurSupported, () => { setObs(c => c + 1); });
           return <LayerSurface name="status-bar" output="DP-1" layer="top" anchor={["top", "left"]} width={240} height={60} blurRegion={getBackgroundBlurSupported() ? "full" : "none"}>
             <box testId="panel" style={{ width: "240px", height: "60px", backgroundColor: getBackgroundBlurSupported() ? "#38bdf880" : "#1e293b" }}>
               <text testId="blur-mode">{getBackgroundBlurMode()}</text>
               <text testId="blur-support-observations">{obs()}</text>
             </box>
           </LayerSurface>;
         });
       }`,
        { capabilities: { shellSurfaces: true } },
      ),
    ]);
    const { out: togOut } = await run(
      "blur-capability-toggle",
      capBundle,
      [
        setMonitors("outputs", monDp1),
        capture("initial-solid", "status-bar"),
        { id: "enable-blur", op: "setBackgroundBlurSupported", supported: true },
        capture("live-glass", "status-bar"),
        { id: "enable-shapes", op: "setBlurShapesSupported", supported: true },
        capture("live-shape", "status-bar"),
        { id: "disable-shapes", op: "setBlurShapesSupported", supported: false },
        capture("back-to-region", "status-bar"),
        { id: "disable-blur", op: "setBackgroundBlurSupported", supported: false },
        capture("fallback-solid", "status-bar"),
      ],
      { profile: pureBlurDefault, requiredCapabilities: bCaps },
    );
    for (const [cap, mode, obs] of [
      ["initial-solid", "none", "1"],
      ["live-glass", "region", "2"],
      ["live-shape", "shape", "2"],
      ["back-to-region", "region", "2"],
      ["fallback-solid", "none", "3"],
    ]) {
      const t = await readTree(togOut, `surfaces/status-bar/${cap}`);
      assert.deepEqual(
        [getNode(t, "blur-mode").text, getNode(t, "blur-support-observations").text],
        [mode, obs],
        cap,
      );
    }
    const solidFrame = await readFrame(togOut, "surfaces/status-bar/initial-solid");
    assert.deepEqual(
      [solidFrame.blurRegion, solidFrame.renderer.compositorTransparencyValidated],
      ["none", false],
    );
    assert.equal(
      pixelAt(
        await readPng(path.join(togOut, "captures/surfaces/status-bar/initial-solid.png")),
        200,
        30,
      )[3],
      255,
    );
    assert.equal((await readFrame(togOut, "surfaces/status-bar/live-shape")).blurShapes, "full");
    const glassFrame = await readFrame(togOut, "surfaces/status-bar/live-glass");
    assert.deepEqual(
      [glassFrame.blurRegion, glassFrame.renderer.compositorTransparencyValidated],
      ["full", false],
    );
    const glassAlpha = pixelAt(
      await readPng(path.join(togOut, "captures/surfaces/status-bar/live-glass.png")),
      200,
      30,
    )[3];
    assert.ok(glassAlpha > 60 && glassAlpha < 200);
    const fbFrame = await readFrame(togOut, "surfaces/status-bar/fallback-solid");
    assert.deepEqual(
      [fbFrame.blurRegion, fbFrame.renderer.compositorTransparencyValidated],
      ["none", false],
    );

    const { out: startOut } = await run(
      "blur-capability-profile-enabled",
      capBundle,
      [
        setMonitors("outputs", monDp1),
        capture("initial-glass", "status-bar"),
        { id: "withdraw-blur", op: "setBlurShapesSupported", supported: false },
        capture("withdrawn-solid", "status-bar"),
      ],
      { profile: pureBlurShapes, requiredCapabilities: bCaps },
    );
    assert.equal(
      getNode(await readTree(startOut, "surfaces/status-bar/initial-glass"), "blur-mode").text,
      "shape",
    );
    const shapeInit = await readFrame(startOut, "surfaces/status-bar/initial-glass");
    assert.deepEqual(
      [shapeInit.blurShapes, shapeInit.renderer.compositorTransparencyValidated],
      ["full", false],
    );
    assert.equal(
      getNode(await readTree(startOut, "surfaces/status-bar/withdrawn-solid"), "blur-mode").text,
      "none",
    );
    assert.equal(
      (await readFrame(startOut, "surfaces/status-bar/withdrawn-solid")).blurRegion,
      "none",
    );
  },
);

test(
  "native node blurRegion squircle/minOpacity/clips/0.5x odd width and exact blurShapes SDF transitions",
  { timeout: 60000 },
  async () => {
    const bCaps = ["pixels", "capture.transparent", "surface.multiple"];
    const halfMonitor = {
      ...monLeft,
      id: "HALF-1",
      name: "HALF-1",
      width: 320,
      height: 200,
      scale: 0.5,
    };
    const { out, result } = await run(
      "native-node-blur-full",
      unifiedBlurBundle,
      [
        setMonitors("outputs", monDp1, halfMonitor),
        capture("squircle-first", "native-blur-win"),
        capture("half-101", "half-scale-bar"),
        click("main", "m-min08"),
        capture("min08", "native-blur-win"),
        click("main", "m-min00"),
        capture("min00", "native-blur-win"),
        click("main", "m-zero-op"),
        capture("zero-op", "native-blur-win"),
        click("main", "m-rclip"),
        capture("rounded-clip", "native-blur-win"),
        click("main", "m-cpath"),
        capture("clip-path", "native-blur-win"),
        click("main", "m-slide-off"),
        capture("slid-off", "native-blur-win"),
        click("main", "m-slide-back"),
        capture("slid-back", "native-blur-win"),
        click("main", "m-idle-b"),
        capture("idle-b", "native-blur-win"),
        click("main", "m-fixed"),
        capture("mode-fixed", "native-blur-win"),
        click("main", "m-full"),
        capture("mode-full", "native-blur-win"),
        click("main", "m-none"),
        capture("mode-none", "native-blur-win"),
        click("main", "m-w102"),
        capture("half-102", "half-scale-bar"),
      ],
      { profile: blurProfile, requiredCapabilities: bCaps },
    );
    assert.equal(result.teardown?.clean, true);
    const nf = id => readFrame(out, `surfaces/native-blur-win/${id}`);
    const squircle = (await nf("squircle-first")).blurRegion;
    assert.ok(Array.isArray(squircle) && squircle.length > 1);
    assert.equal(squircle[0].y, 16);
    assert.equal(squircle.at(-1).y + squircle.at(-1).height, 96);
    assert.ok(squircle[0].x > 20 && squircle[0].width < 120);
    const mid = squircle[Math.floor(squircle.length / 2)];
    assert.deepEqual([mid.x, mid.width], [20, 120]);
    const rclip = (await nf("rounded-clip")).blurRegion;
    assert.ok(
      Array.isArray(rclip) &&
        rclip.length > 1 &&
        rclip[0].y === 10 &&
        rclip[0].x > 10 &&
        rclip[0].width < 100,
    );
    for (const [id, expected] of [
      ["min08", "none"],
      ["min00", squircle],
      ["zero-op", "none"],
      ["clip-path", "none"],
      ["slid-off", "none"],
      ["slid-back", [{ x: 24, y: 24, width: 60, height: 36 }]],
      ["idle-b", [{ x: 150, y: 100, width: 80, height: 50 }]],
      ["mode-fixed", [{ x: 10, y: 12, width: 70, height: 30 }]],
      ["mode-full", "full"],
      ["mode-none", "none"],
    ]) {
      assert.deepEqual((await nf(id)).blurRegion, expected, id);
    }
    assert.deepEqual((await readFrame(out, "surfaces/half-scale-bar/half-101")).blurRegion, [
      { x: 0, y: 0, width: 101, height: 40 },
    ]);
    assert.deepEqual((await readFrame(out, "surfaces/half-scale-bar/half-102")).blurRegion, [
      { x: 0, y: 0, width: 102, height: 40 },
    ]);

    // Exact blurShapes SDF, opacity dim, binary fallback clear, straight/rounded clips.
    const setMode = (id, op, supported) => ({ id, op, supported });
    const shapeOp = "setBlurShapesSupported";
    const binaryOp = "setBackgroundBlurSupported";
    const { out: shapesOut } = await run(
      "native-exact-blur-shapes",
      unifiedBlurBundle,
      [
        setMonitors("outputs", monDp1, halfMonitor),
        capture("exact", "native-blur-win"),
        click("main", "m-dim"),
        capture("dim", "native-blur-win"),
        setMode("binary-on-after-shapes", binaryOp, true),
        setMode("shape-off", shapeOp, false),
        capture("binary-fallback", "native-blur-win"),
        capture("binary-support", "main"),
        setMode("binary-off", binaryOp, false),
        capture("neither-support", "main"),
        setMode("binary-first", binaryOp, true),
        setMode("shape-after-binary", shapeOp, true),
        setMode("binary-withdrawn", binaryOp, false),
        capture("shape-support", "main"),
        click("main", "m-slice"),
        capture("straight-cut", "native-blur-win"),
        click("main", "m-rclip"),
        capture("rounded-cut", "native-blur-win"),
        setMode("withdraw-shape", shapeOp, false),
        capture("neither-again", "main"),
      ],
      { profile: blurShapesProfile, requiredCapabilities: bCaps },
    );
    const sf = id => readFrame(shapesOut, `surfaces/native-blur-win/${id}`);
    const exact = {
      x: 20,
      y: 16,
      width: 120,
      height: 80,
      radii: [20, 20, 20, 20],
      cornerExponent: 724 / 256,
      opacity: 154 / 256,
    };
    assert.deepEqual((await sf("exact")).blurShapes, [exact]);
    assert.deepEqual((await sf("dim")).blurShapes, [{ ...exact, opacity: 0.25 }]);
    const fallback = await sf("binary-fallback");
    assert.equal(fallback.blurRegion, "none");
    assert.ok(!Object.hasOwn(fallback, "blurShapes"));
    for (const [id, support] of [
      ["binary-support", "available"],
      ["neither-support", "unavailable"],
      ["shape-support", "available"],
      ["neither-again", "unavailable"],
    ]) {
      assert.equal(getNode(await readTree(shapesOut, id), "blur-support").text, support, id);
    }
    assert.deepEqual((await sf("straight-cut")).blurShapes, [
      { ...exact, x: 0, width: 100, radii: [0, 20, 20, 0], opacity: 0.25 },
    ]);
    const rounded = (await sf("rounded-cut")).blurShapes;
    assert.ok(Array.isArray(rounded) && rounded.length > 1 && rounded[0].x > 10);
    for (const strip of rounded) {
      assert.deepEqual([strip.radii, strip.cornerExponent, strip.opacity], [[0, 0, 0, 0], 2, 0.25]);
    }
  },
);

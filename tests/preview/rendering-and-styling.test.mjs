import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildExampleApp,
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode,
  pixelAt,
  readFrame,
  readPng,
  readTree,
  runScenario,
  workspaceRoot,
} from "./harness.mjs";

const BASE_CAPS = ["pixels", "virtual-time", "selectors.test-id", "input.pointer", "tree.inspect"];

function makeSteps() {
  let n = 0;
  const id = () => `step-${++n}`;
  return {
    capture: (captureId, extra = {}) => ({ id: id(), op: "capture", captureId, ...extra }),
    advance: (byMs, stepId = id()) => ({ id: stepId, op: "clock.advance", byMs }),
    click: testId => ({
      id: id(),
      op: "pointer.click",
      target: { surface: "main", testId },
      button: "primary",
    }),
    clickAt: (x, y) => ({
      id: id(),
      op: "pointer.click",
      surface: "main",
      position: { x, y },
      button: "primary",
    }),
    check: (testId, property, equals) => ({
      id: id(),
      op: "assert",
      target: { surface: "main", testId },
      check: { property, equals },
    }),
    resize: (width, height) => ({ id: id(), op: "surface.resize", surface: "main", width, height }),
    scale: scale => ({ id: id(), op: "surface.scale", surface: "main", scale }),
    recreate: () => ({ id: id(), op: "surface.recreate", surface: "main" }),
    wheel: (loc, delta) => ({ id: id(), op: "wheel", ...loc, delta }),
  };
}

const readTrees = async (out, names) =>
  Object.fromEntries(await Promise.all(names.map(async n => [n, await readTree(out, n)])));

const readPngs = async (out, names) =>
  Object.fromEntries(
    await Promise.all(
      names.map(async n => [n, await readPng(path.join(out, `captures/${n}.png`))]),
    ),
  );

const relPx = (png, bounds, dx, dy) =>
  pixelAt(png, Math.round(bounds.x + dx), Math.round(bounds.y + dy));

let temp;
let transformReplayBundle;

const TRANSFORM_REPLAY_SOURCE = `
import { Show, createEffect, createSignal, mountStylesheet, observeGeometry, renderApp, setTransformOverride } from "@hewel/zgui";
import type { NativeNode, NativeTransformOverride } from "@hewel/zgui";
export const hostApiVersion = 1;
const css = \`
.viewport { position: fixed; left: 0; top: 0; width: 240px; height: 180px; overflow: hidden; background: linear-gradient(90deg, #253950 30%, #e7ad59 30%, #e7ad59 50%, #375f85 50%); }
.stage { position: absolute; left: 0; top: 0; width: 160px; height: 100px; transform-origin: 0 0; }
.card { position: absolute; left: 24px; top: 16px; width: 64px; height: 48px; border: 2px solid #e5f2ff; border-radius: 9px; box-shadow: 0 3px 7px #000a, inset 0 2px 3px #fff4; background: #b4c7e655; backdrop-filter: blur(8px) saturate(1.2); align-items: center; justify-content: center; color: #071824; }
.overlap { position: absolute; left: 70px; top: 38px; width: 61px; height: 39px; border-radius: 7px; background: #9dc6e33f; backdrop-filter: blur(4px); pointer-events: none; }
.glyph { width: 12px; height: 12px; }
.controls { position: fixed; top: 190px; left: 0; height: 34px; gap: 8px; }
.controls control { width: 70px; background: #214363; color: white; }
.report { position: fixed; top: 231px; left: 0; }
.observation { position: fixed; top: 250px; left: 0; }
\`;
const initial = { x: 0, y: 0, scale: 1 };
function Stage(props: { transform: NativeTransformOverride | null; imperative: boolean; onClick: () => void }) {
  const [stage, setStage] = createSignal<NativeNode | null>(null);
  const cssTransform = () => { const { x, y, scale } = (props.imperative ? null : props.transform) ?? initial; return \`translate(\${x}px, \${y}px) scale(\${scale})\`; };
  createEffect(() => [stage(), props.imperative ? props.transform : null] as const, ([node, override]) => { if (node) setTransformOverride(node, override); });
  const [card, setCard] = createSignal<NativeNode | null>(null);
  const [geometry, setGeometry] = createSignal("");
  observeGeometry(card, "borderBox", ({ x, y, width, height }) => setGeometry(\`\${x},\${y},\${width},\${height}\`));
  return (<>
    <box class="viewport"><box class="stage" ref={setStage} style={{ transform: cssTransform() }}>
      <control class="card" ref={setCard} testId="card" ariaLabel="Glass card" onClick={() => props.onClick()}>
        <vector class="glyph" viewBox="0 0 12 12" d="M6 0 8 4 12 6 8 8 6 12 4 8 0 6 4 4 Z" /><text>Glass</text>
      </control>
      <box class="overlap" />
    </box></box>
    <text class="observation" testId="geometry">{geometry()}</text>
  </>);
}
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    mountStylesheet("transform-replay", css);
    const [transform, setTransform] = createSignal<NativeTransformOverride | null>(null);
    const [imperative, setImperative] = createSignal(false);
    const [revision, setRevision] = createSignal(1);
    const [clicks, setClicks] = createSignal(0);
    return (<>
      <Show when={revision()} keyed>{() => <Stage transform={transform()} imperative={imperative()} onClick={() => setClicks(n => n + 1)} />}</Show>
      <row class="controls">
        <control testId="pan" onClick={() => setTransform({ x: 83, y: 18, scale: 1 })}>Pan</control>
        <control testId="zoom" onClick={() => setTransform({ x: 83, y: 18, scale: 1.5 })}>Zoom</control>
        <control testId="remount" onClick={() => setRevision(n => n + 1)}>Remount</control>
        <control testId="imperative" onClick={() => { setImperative(true); setTransform(null); }}>Override</control>
      </row>
      <text class="report" testId="clicks">{clicks()}</text>
    </>);
  }, root);
}
`;

async function buildInline(name, source, opts = {}) {
  return buildFixtureApp(path.join(temp.dir, `${name}-app`), name, source, {
    rawSource: true,
    ...opts,
  });
}

before(async () => {
  temp = await createTempWorkspace("preview-rendering-styling-");
  transformReplayBundle = await buildInline("transform-replay", TRANSFORM_REPLAY_SOURCE);
});

after(async () => {
  await temp?.cleanup();
});

test(
  "apps/examples/css-modules renders scoped nesting, --zui-* theme switches, and @layer override",
  { timeout: 60000 },
  async () => {
    const bundle = await buildExampleApp("css-modules");
    const s = makeSteps();
    const { result, out } = await runScenario({
      projectDir: temp.dir,
      bundle,
      name: "css-modules-showcase",
      width: 640,
      height: 420,
      scale: 1,
      requiredCapabilities: BASE_CAPS,
      steps: [
        s.advance(20),
        s.capture("light-idle", { surface: "main" }),
        s.click("btn-toggle-active"),
        s.advance(20),
        s.check("card-state", "text", "active"),
        s.capture("light-active", { surface: "main" }),
        s.click("btn-toggle-theme"),
        s.advance(20),
        s.check("card-title", "text", "CSS Modules (dark/ocean)"),
        s.capture("dark-ocean", { surface: "main" }),
      ],
    });
    assert.equal(result.teardown?.clean, true, JSON.stringify(result.teardown));

    const caps = ["light-idle", "light-active", "dark-ocean"];
    const [pngs, trees] = await Promise.all([readPngs(out, caps), readTrees(out, caps)]);
    const cIdle = getNode(trees["light-idle"], "scoped-card").boundsLogical;
    const cAct = getNode(trees["light-active"], "scoped-card").boundsLogical;
    assert.notDeepEqual(
      relPx(pngs["light-active"], cAct, cAct.width - 8, cAct.height - 8),
      relPx(pngs["light-idle"], cIdle, cIdle.width - 8, cIdle.height - 8),
      "nested &[data-active='true'] must change card fill",
    );
    const lightBg = pixelAt(pngs["light-idle"], 620, 400);
    const darkBg = pixelAt(pngs["dark-ocean"], 620, 400);
    assert.ok(lightBg[0] > 200 && lightBg[1] > 200 && lightBg[2] > 200, `light bg: ${lightBg}`);
    assert.ok(darkBg[0] < 60 && darkBg[1] < 60 && darkBg[2] < 80, `dark ocean bg: ${darkBg}`);

    const btn = getNode(trees["dark-ocean"], "btn-layer-override").boundsLogical;
    const btnEdge = relPx(pngs["dark-ocean"], btn, 4, 4);
    assert.ok(btnEdge[0] < 40 && btnEdge[1] > 95 && btnEdge[2] > 90, `teal override: ${btnEdge}`);
    assert.equal(relPx(pngs["dark-ocean"], btn, btn.width / 2, btn.height / 2)[3], 255);
  },
);

const SHELL_PRIMITIVES_SOURCE = `
import { createSignal, createSpring, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import styles from "./shell-primitives.module.css";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [target, setTarget] = createSignal(0);
    const width = createSpring(target);
    const [log, setLog] = createSignal("");
    return (
      <column style="position: fixed; inset: 0; background: white; color: black">
        <box style="position: fixed; left: 16px; top: 16px; width: 144px; height: 48px; background: red" />
        <box class={styles.glass} style="position: fixed; left: 88px; top: 16px; width: 72px; height: 48px" />
        <box style={{ position: "fixed", left: "184px", top: "16px", width: "48px", height: "48px", background: "black", boxShadow: "12px 0 #00ff00" }} />
        <text class={styles.lettering} style="position: fixed; left: 280px; top: 16px; font-size: 30px">Hi</text>
        <scroll testId="wheel-scroll" style="position: fixed; left: 16px; top: 100px; width: 120px; height: 100px; overflow: auto"
          onWheelCapture={e => { const { x, y, unit } = e.delta; setLog(\`\${e.phase}:\${e.pointerKind}:\${unit}:\${e.scrollPhase}:\${x},\${y}:\${e.position.x},\${e.position.y}\`); if (x !== 0) { e.preventDefault(); e.stopPropagation(); } }}
          onWheel={e => setLog(p => \`\${p}|\${e.phase}\`)}>
          <column style="height: 400px"><box testId="wheel-marker" style="height: 56px; background: blue" onWheel={e => setLog(p => \`\${p}|\${e.phase}\`)} /></column>
        </scroll>
        <text testId="wheel-log" style="position: fixed; left: 16px; top: 215px">{log()}</text>
        <control testId="start" style="position: fixed; left: 184px; top: 100px; width: 96px; height: 32px" onClick={() => setTarget(100)}>Start spring</control>
        <box testId="spring" style={{ position: "fixed", left: "184px", top: "156px", height: "24px", width: \`\${40 + width()}px\`, background: "blue" }} />
      </column>
    );
  }, root);
}
`;

test(
  "shell primitives cover filters/shadows, wheel cancellation, spring convergence, and preflight rejection",
  { timeout: 60000 },
  async () => {
    const bundle = await buildInline("shell-primitives", SHELL_PRIMITIVES_SOURCE, {
      files: {
        "src/shell-primitives.module.css": `.glass { backdrop-filter: grayscale(1); }\n.lettering { font-variation-settings: "wght" 650; text-shadow: 24px 0 #0000ff; }\n`,
      },
    });
    assert.match(
      await readFile(path.join(bundle, "app.css"), "utf8"),
      /font-variation-settings:\s*["']wght["'] 650/,
    );

    const s = makeSteps();
    const wheelAt = x =>
      s.wheel({ surface: "main", position: { x: 30, y: 125 } }, { x, y: 3, unit: "lines" });
    const { out } = await runScenario({
      projectDir: temp.dir,
      bundle,
      name: "shell-primitives-all",
      requiredCapabilities: [...BASE_CAPS, "input.wheel"],
      width: 420,
      height: 280,
      scale: 1,
      assertEmptyResources: false,
      steps: [
        s.capture("initial"),
        wheelAt(1),
        s.advance(400),
        s.capture("cancelled"),
        wheelAt(0),
        s.advance(400),
        s.capture("scrolled"),
        s.click("start"),
        s.advance(80),
        s.capture("moving"),
        s.advance(1800),
        s.capture("settled"),
        s.advance(250, "idle"),
      ],
    });

    const [image, t] = await Promise.all([
      readPng(path.join(out, "captures/initial.png")),
      readTrees(out, ["initial", "cancelled", "scrolled", "moving", "settled"]),
    ]);
    assert.deepEqual(pixelAt(image, 40, 36), [255, 0, 0, 255]);
    const [r, g, b] = pixelAt(image, 110, 36);
    assert.ok(r > 0 && r < 255 && Math.abs(r - g) <= 1 && Math.abs(g - b) <= 1, "grayscale glass");
    assert.deepEqual(pixelAt(image, 238, 36), [0, 255, 0, 255]);
    let textShadow = false;
    for (let y = 16; y < 64 && !textShadow; y += 1) {
      for (let x = 300; x < 350 && !textShadow; x += 1) {
        const [red, , blue] = pixelAt(image, x, y);
        textShadow = blue - red > 100;
      }
    }
    assert.ok(textShadow, "text-shadow produces blue glyph pixels");

    const yOf = snap => getNode(snap, "wheel-marker").boundsLogical.y;
    assert.equal(yOf(t.cancelled), yOf(t.initial));
    assert.ok(yOf(t.scrolled) < yOf(t.initial));
    assert.equal(getNode(t.cancelled, "wheel-log").text, "capture:mouse:lines:discrete:1,3:30,125");
    assert.equal(
      getNode(t.scrolled, "wheel-log").text,
      "capture:mouse:lines:discrete:0,3:30,125|target|bubble",
    );
    const sm = getNode(t.initial, "wheel-scroll").scrollMetrics;
    assert.deepEqual(
      {
        offsetY: sm?.offsetY,
        viewportHeight: sm?.viewportHeight,
        contentHeight: sm?.contentHeight,
        overflowY: sm?.overflowY,
        overflowX: sm?.overflowX,
        scrollsY: sm?.scrollsY,
      },
      {
        offsetY: 0,
        viewportHeight: 100,
        contentHeight: 400,
        overflowY: true,
        overflowX: false,
        scrollsY: true,
      },
    );
    assert.equal(getNode(t.initial, "wheel-marker").scrollMetrics, undefined);
    assert.ok(getNode(t.scrolled, "wheel-scroll").scrollMetrics.offsetY > 0);

    assert.equal(getNode(t.initial, "spring").boundsLogical.width, 40);
    const movingW = getNode(t.moving, "spring").boundsLogical.width;
    assert.ok(movingW > 40 && movingW < 140, `intermediate spring width: ${movingW}`);
    assert.equal(getNode(t.settled, "spring").boundsLogical.width, 140);
    const idle = (await readFile(path.join(out, "steps.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .map(JSON.parse)
      .find(st => st.id === "idle").result;
    assert.equal(idle.nativeFrames, 0);
    assert.equal(idle.readiness.frameCurrent, true);

    for (const [name, decl] of [
      ["backdrop-filter", "backdrop-filter: blur(red);"],
      ["box-shadow", "box-shadow: 1px;"],
    ]) {
      const id = `invalid-${name}`;
      const rejected = await buildInline(
        id,
        `import { renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui"; import styles from "./bad.module.css"; export const hostApiVersion = 1; export function mount(root: NativeNode) { return renderApp(() => <box class={styles.box} />, root); }`,
        { files: { "src/bad.module.css": `.box { ${decl} }\n` } },
      );
      const { result } = await runScenario({
        projectDir: temp.dir,
        bundle: rejected,
        name: id,
        requiredCapabilities: BASE_CAPS,
        width: 420,
        height: 280,
        scale: 1,
        allowFailure: true,
        steps: [{ id: "rejected", op: "capture", captureId: "rejected" }],
      });
      assert.equal(result.firstError?.code, "E_STYLE_PROFILE");
      assert.equal(result.captureCount, 0);
    }
  },
);

const DIAMOND = 'path("M 20 0 L 40 20 L 20 40 L 0 20 Z")';
const CLIP_STROKE_BORDERS_SOURCE = `
import { Image, createCanvasScene, mountStylesheet, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("reset", ":root { padding: 0; background: #10141c; }");
    const segs = [{ kind: "moveTo" as const, x: 20, y: 20 }, { kind: "lineTo" as const, x: 60, y: 20 }];
    const roundScene = createCanvasScene();
    roundScene.update([{ kind: "path", segments: segs, stroke: { color: "#38bdf8", width: 16, lineCap: "round", lineJoin: "round" } }]);
    const buttScene = createCanvasScene();
    buttScene.update([{ kind: "path", segments: segs, stroke: { color: "#38bdf8", width: 16, lineCap: "butt", lineJoin: "miter" } }]);
    return (
      <column style={{ width: "600px", height: "420px", backgroundColor: "#10141c", padding: "36px 20px", gap: "20px" }}>
        <row style={{ gap: "20px" }}>
          <box testId="wide-circle" style={{ width: "260px", height: "110px", backgroundColor: "#2563eb", clipPath: "circle(45% at 50% 50%)" }} />
          <box testId="sibling-inset" style={{ width: "260px", height: "110px", backgroundColor: "#059669", clipPath: "inset(10% 8% round 22px)" }} />
        </row>
        <row style={{ gap: "12px" }}>
          <box testId="mixed-borders" style={{ width: "240px", height: "60px", backgroundColor: "#10141c", borderTopWidth: "4px", borderRightWidth: "4px", borderBottomWidth: "6px", borderLeftWidth: "4px", borderTopStyle: "dashed", borderRightStyle: "dotted", borderBottomStyle: "double", borderLeftStyle: "solid", borderTopColor: "#3b82f6", borderRightColor: "#10b981", borderBottomColor: "#f59e0b", borderLeftColor: "#ec4899" }} />
          <Image testId="clipped-img" src="assets/red.png" style={{ width: "40px", height: "40px", objectFit: "cover", clipPath: '${DIAMOND}' }} />
          <box testId="clipped-wrapper" style={{ width: "40px", height: "40px", clipPath: '${DIAMOND}' }}><Image src="assets/red.png" style={{ width: "40px", height: "40px", objectFit: "cover" }} /></box>
          <box testId="clipped-box" style={{ width: "40px", height: "40px", backgroundColor: "#00dd88", clipPath: '${DIAMOND}' }} />
          <box testId="dashed-box" style={{ width: "60px", height: "40px", borderWidth: "2px", borderTopStyle: "dashed", borderRightStyle: "dashed", borderBottomStyle: "dashed", borderLeftStyle: "dashed", borderColor: "#ffffff" }} />
        </row>
        <row style={{ gap: "10px" }}>
          <vector testId="canvas-round" canvas={roundScene} style={{ width: "80px", height: "40px" }} />
          <vector testId="canvas-butt" canvas={buttScene} style={{ width: "80px", height: "40px" }} />
          <vector testId="svg-round" d="M 20 20 L 60 20" viewBox="0 0 80 40" style={{ width: "80px", height: "40px", "--zgui-fill": "transparent", "--zgui-stroke": "#ffaa00", "--zgui-stroke-width": "16px", "--zgui-stroke-linecap": "round", "--zgui-stroke-linejoin": "round" }} />
        </row>
      </column>
    );
  }, root);
}
`;

test("clip-path clipping, oversized circle bounds, per-side double borders, and rounded stroke caps render cleanly", async () => {
  const redPng = await readFile(new URL("./fixtures/red.png", import.meta.url));
  const bundle = await buildInline("clip-path-and-stroke", CLIP_STROKE_BORDERS_SOURCE, {
    assets: { "red.png": redPng },
  });
  const s = makeSteps();
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "clip-path-and-stroke",
    requiredCapabilities: [],
    width: 600,
    height: 420,
    scale: 1,
    steps: [s.advance(50), s.capture("snap")],
  });
  const [tree, png] = await Promise.all([
    readTree(out, "snap"),
    readPng(path.join(out, "captures/snap.png")),
  ]);
  const expectBg = (px, lbl) => assert.ok(px[0] < 35 && px[1] < 35 && px[2] < 45, `${lbl}: ${px}`);
  const bOf = id => getNode(tree, id).boundsLogical;

  const imgB = bOf("clipped-img");
  assert.ok(relPx(png, imgB, 20, 20)[0] > 180 && relPx(png, imgB, 20, 20)[1] < 60);
  for (const [dx, dy] of [
    [2, 2],
    [38, 2],
    [2, 38],
    [38, 38],
  ])
    expectBg(relPx(png, imgB, dx, dy), `img(${dx},${dy})`);

  const wrapB = bOf("clipped-wrapper");
  assert.ok(relPx(png, wrapB, 20, 20)[0] > 180 && relPx(png, wrapB, 20, 20)[1] < 60);
  expectBg(relPx(png, wrapB, 2, 2), "wrapper(2,2)");

  const boxB = bOf("clipped-box");
  assert.ok(relPx(png, boxB, 20, 20)[1] > 180 && relPx(png, boxB, 20, 20)[0] < 60);
  expectBg(relPx(png, boxB, 2, 2), "box(2,2)");

  assert.ok(relPx(png, bOf("canvas-round"), 15, 20)[2] > 180);
  expectBg(relPx(png, bOf("canvas-butt"), 15, 20), "butt x=15");
  assert.ok(relPx(png, bOf("canvas-butt"), 40, 20)[2] > 180);
  const svgCap = relPx(png, bOf("svg-round"), 15, 20);
  assert.ok(svgCap[0] > 200 && svgCap[1] > 120);

  const circleB = bOf("wide-circle");
  const siblingB = bOf("sibling-inset");
  const cPx = relPx(png, circleB, circleB.width / 2, circleB.height / 2);
  assert.ok(cPx[2] > 180 && cPx[0] < 80);
  for (let x = Math.round(circleB.x); x < Math.round(siblingB.x + siblingB.width); x += 8) {
    for (const dy of [-4, -12, -20])
      expectBg(pixelAt(png, x, Math.round(circleB.y + dy)), `above(${x},${dy})`);
    expectBg(pixelAt(png, x, Math.round(circleB.y + circleB.height + 6)), `below(${x})`);
  }

  const borderB = bOf("mixed-borders");
  const leftX = Math.round(borderB.x + 1);
  for (let y = Math.round(borderB.y + 8); y < Math.round(borderB.y + borderB.height - 8); y += 3) {
    const px = pixelAt(png, leftX, y);
    assert.ok(px[0] > 180 && px[2] > 100 && px[1] < 110, `pink border (${leftX},${y}): ${px}`);
  }
  const midX = Math.round(borderB.x + borderB.width / 2);
  const bottomY = Math.round(borderB.y + borderB.height);
  for (const dy of [-1, -5]) {
    const px = pixelAt(png, midX, bottomY + dy);
    assert.ok(px[0] > 180 && px[1] > 120 && px[2] < 60, `double amber dy=${dy}: ${px}`);
  }
  expectBg(pixelAt(png, midX, bottomY - 3), "double bottom gap");
});

const CANVAS_AND_VECTOR_SOURCE = `
import { Button, createCanvasScene, renderApp, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 80 80"><rect x="8" y="8" width="20" height="20" fill="#ff0000" stroke="#0000ff" stroke-width="8"/><rect x="44" y="8" width="24" height="20" fill="#00ff00"/></svg>';
const d = "M0 0 H80 V80 H0 Z";
const viewBox = "0 0 80 80";
const vStyle = "width: 80px; height: 80px; color: #ff00ff";
const tile = (fill: string) => ({ kind: "rect" as const, x: 8, y: 8, width: 24, height: 24, fill });
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const scene = createCanvasScene(); scene.update([tile("#00ffff")]);
    const owned = createCanvasScene(); owned.update([tile("#0000ff")]);
    const linearScene = createCanvasScene();
    linearScene.update([{ kind: "rect", x: 0, y: 0, width: 120, height: 40, fill: { kind: "linear", x0: 0, y0: 0, x1: 120, y1: 0, stops: [{ offset: 0, color: "#ff0000" }, { offset: 1, color: "#0000ff" }] } }]);
    const radialScene = createCanvasScene();
    radialScene.update([{ kind: "circle", x: 60, y: 60, radius: 50, fill: { kind: "radial", cx: 60, cy: 60, radius: 50, stops: [{ offset: 0, color: "#00ff00" }, { offset: 1, color: "#ff0000" }] } }]);
    const dashScene = createCanvasScene();
    dashScene.update([
      { kind: "path", segments: [{ kind: "moveTo", x: 0, y: 20 }, { kind: "lineTo", x: 128, y: 20 }], stroke: { color: "#000000", width: 8, lineCap: "butt", lineDash: [16, 16], lineDashOffset: 0 } },
      { kind: "path", segments: [{ kind: "moveTo", x: 0, y: 52 }, { kind: "lineTo", x: 128, y: 52 }], stroke: { color: { kind: "linear", x0: 0, y0: 52, x1: 128, y1: 52, stops: [{ offset: 0, color: "#ff0000" }, { offset: 1, color: "#0000ff" }] }, width: 8, lineCap: "butt", lineDash: [16, 16], lineDashOffset: 16 } },
    ]);
    return (
      <column style={{ width: "100%", height: "100%", padding: "16px", gap: "12px", backgroundColor: "#ffffff" }}>
        <row style={{ gap: "16px" }}>
          <vector testId="svg" style={vStyle} viewBox={viewBox} d={d} svg={svg} />
          <vector testId="canvas-svg" style={vStyle} viewBox={viewBox} d={d} svg={svg} canvas={scene} />
          <vector testId="canvas-path" style={vStyle} viewBox={viewBox} d={d} canvas={scene} />
          <vector testId="owned" style={vStyle} viewBox={viewBox} canvas={owned} />
        </row>
        <row style={{ gap: "8px" }}>
          <Button testId="replace" onClick={() => scene.update([tile("#ffff00")])}>Replace</Button>
          <Button testId="translate" onClick={() => scene.update(null, [1, 0, 0, 1, 32, 0])}>Translate</Button>
          <Button testId="clear" onClick={() => scene.update([])}>Clear</Button>
          <Button testId="dispose" onClick={() => { scene.dispose(); owned.dispose(); }}>Dispose</Button>
          <Button testId="shift-transform" onClick={() => linearScene.update(null, [1, 0, 0, 1, 40, 0])}>Shift</Button>
        </row>
        <row style={{ gap: "12px" }}>
          <vector testId="linear-canvas" canvas={linearScene} style={{ width: "180px", height: "40px", backgroundColor: "#ffffff" }} />
          <vector testId="dash-canvas" canvas={dashScene} style={{ width: "160px", height: "72px", backgroundColor: "#ffffff" }} />
        </row>
        <vector testId="radial-canvas" canvas={radialScene} style={{ width: "120px", height: "120px", backgroundColor: "#ffffff" }} />
      </column>
    );
  }, root);
}
`;

test(
  "CanvasScene gradients, dashes, transforms, and retained SVG fallback/disposal render cleanly",
  { timeout: 60000 },
  async () => {
    const bundle = await buildInline("canvas-and-vector", CANVAS_AND_VECTOR_SOURCE);
    const s = makeSteps();
    const { out, result } = await runScenario({
      projectDir: temp.dir,
      bundle,
      name: "canvas-and-vector",
      width: 520,
      height: 500,
      scale: 1,
      assertEmptyResources: true,
      requiredCapabilities: BASE_CAPS,
      steps: [
        s.advance(40),
        s.capture("initial"),
        s.click("shift-transform"),
        s.click("replace"),
        s.advance(40),
        s.capture("replaced"),
        s.click("translate"),
        s.advance(20),
        s.capture("translated"),
        s.click("clear"),
        s.advance(20),
        s.capture("cleared"),
        s.click("dispose"),
        s.advance(20),
        s.capture("disposed"),
      ],
    });
    const caps = ["initial", "replaced", "translated", "cleared", "disposed"];
    const [pngs, trees] = await Promise.all([readPngs(out, caps), readTrees(out, caps)]);
    const at = (cap, id, x, y) => {
      const b = getNode(trees[cap], id).boundsDevice;
      assert.ok(b && b.width > x && b.height > y, `${cap}: ${id} bounds`);
      return pixelAt(pngs[cap], Math.floor(b.x + x), Math.floor(b.y + y));
    };
    const [white, blue, green, red, magenta, cyan, yellow] = [
      [255, 255, 255, 255],
      [0, 0, 255, 255],
      [0, 255, 0, 255],
      [255, 0, 0, 255],
      [255, 0, 255, 255],
      [0, 255, 255, 255],
      [255, 255, 0, 255],
    ];

    // Linear gradient + view-only shift
    assert.ok(
      at("initial", "linear-canvas", 4, 20)[0] > 210 &&
        at("initial", "linear-canvas", 4, 20)[2] < 45,
    );
    const mid = at("initial", "linear-canvas", 60, 20);
    assert.ok(mid[0] > 70 && mid[0] < 190 && mid[2] > 70 && mid[2] < 190);
    assert.ok(
      at("initial", "linear-canvas", 116, 20)[2] > 210 &&
        at("initial", "linear-canvas", 116, 20)[0] < 45,
    );
    assert.deepEqual(at("initial", "linear-canvas", 140, 20), white);
    assert.deepEqual(at("replaced", "linear-canvas", 10, 20), white);
    assert.ok(
      at("replaced", "linear-canvas", 44, 20)[0] > 210 &&
        at("replaced", "linear-canvas", 44, 20)[2] < 45,
    );
    assert.ok(
      at("replaced", "linear-canvas", 156, 20)[2] > 210 &&
        at("replaced", "linear-canvas", 156, 20)[0] < 45,
    );

    // Radial gradient + dashed strokes
    const radC = at("initial", "radial-canvas", 60, 60);
    const radM = at("initial", "radial-canvas", 85, 60);
    const radE = at("initial", "radial-canvas", 107, 60);
    assert.ok(
      radC[1] > 220 &&
        radC[0] < 35 &&
        radM[0] > 60 &&
        radM[1] > 60 &&
        radE[0] > 200 &&
        radE[1] < 60,
    );
    for (const x of [8, 40]) {
      const p = at("initial", "dash-canvas", x, 20);
      assert.ok(p[0] < 30 && p[1] < 30 && p[2] < 30);
    }
    for (const [x, y] of [
      [24, 20],
      [56, 20],
      [8, 52],
      [40, 52],
    ])
      assert.deepEqual(at("initial", "dash-canvas", x, y), white);
    const dRed = at("initial", "dash-canvas", 24, 52);
    const dBlue = at("initial", "dash-canvas", 88, 52);
    assert.ok(
      dRed[0] > 160 && dRed[0] > dRed[2] + 80 && dBlue[2] > 130 && dBlue[2] > dBlue[0] + 40,
    );

    // SVG + retained canvas replace/translate/clear/dispose fallback
    const assertSvg = (cap, id) => {
      assert.deepEqual(at(cap, id, 16, 16), red);
      assert.deepEqual(at(cap, id, 50, 16), green);
      assert.deepEqual(at(cap, id, 6, 16), blue);
      assert.deepEqual(at(cap, id, 40, 60), white);
    };
    assertSvg("initial", "svg");
    assert.deepEqual(at("initial", "owned", 16, 16), blue);
    assert.deepEqual(at("cleared", "owned", 16, 16), blue);
    for (const [cap, left, right] of [
      ["initial", cyan, white],
      ["replaced", yellow, white],
      ["translated", white, yellow],
      ["cleared", white, white],
    ]) {
      for (const id of ["canvas-svg", "canvas-path"]) {
        assert.deepEqual(at(cap, id, 16, 16), left);
        assert.deepEqual(at(cap, id, 50, 16), right);
        assert.deepEqual(at(cap, id, 6, 16), white);
      }
    }
    assert.deepEqual(at("disposed", "owned", 16, 16), white);
    assertSvg("disposed", "canvas-svg");
    assert.deepEqual(at("disposed", "canvas-path", 40, 60), magenta);
    assert.equal(result.teardown?.clean, true);
  },
);

test("scaled and faded package-font text rasterizes glyphs across resize and recreate", async () => {
  const bundle = await buildInline(
    "vector-text",
    `
    import { renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      return renderApp(() => (
        <column style="position: fixed; inset: 0; background-color: #ffffff; color: #000000; font-size: 24px; font-family: PackageGlyphSans">
          <box testId="plain" style="position: fixed; left: 24px; top: 24px; width: 320px; height: 56px"><text>Readable glyphs</text></box>
          <box testId="scaled" style="position: fixed; left: 24px; top: 120px; width: 320px; height: 56px; transform: scale(0.95); transform-origin: left top"><text>Readable glyphs</text></box>
          <box testId="faded" style="position: fixed; left: 24px; top: 216px; width: 320px; height: 56px; opacity: 0.5"><text>Readable glyphs</text></box>
        </column>
      ), root);
    }
    `,
    {
      assets: {
        "package-font.ttf": await readFile(
          path.join(workspaceRoot, "preview/fonts/NotoSans-Regular.ttf"),
        ),
      },
      fonts: [{ family: "PackageGlyphSans", path: "assets/package-font.ttf" }],
    },
  );
  const s = makeSteps();
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "vector-text",
    assertEmptyResources: false,
    requiredCapabilities: [
      "pixels",
      "virtual-time",
      "selectors.test-id",
      "tree.inspect",
      "surface.resize",
      "surface.recreate",
    ],
    steps: [
      s.check("plain", "text", "Readable glyphs"),
      s.check("scaled", "text", "Readable glyphs"),
      s.check("faded", "text", "Readable glyphs"),
      s.capture("initial", { requiredFrameTimeUs: 0 }),
      s.resize(700, 500),
      s.advance(20),
      s.capture("resized"),
      s.recreate(),
      s.advance(20),
      s.capture("recreated"),
    ],
  });
  for (const name of ["initial", "resized", "recreated"]) {
    const [snap, frame, img] = await Promise.all([
      readTree(out, name),
      readFrame(out, name),
      readPng(path.join(out, `captures/${name}.png`)),
    ]);
    assert.equal(frame.resources.requiredFontsReady, true);
    assert.ok(
      frame.resources.fonts.some(
        f =>
          f.family === "PackageGlyphSans" &&
          f.path === "assets/package-font.ttf" &&
          f.state === "ready",
      ),
    );
    assert.equal(snap.styleRevision, frame.styleRevision);
    assert.equal(typeof frame.pixelPresentation.styleRevision, "number");
    for (const id of ["plain", "scaled", "faded"]) {
      const b = getNode(snap, id).boundsDevice;
      const [l, t, r, bot] = [
        Math.max(0, Math.ceil(b.x)),
        Math.max(0, Math.ceil(b.y)),
        Math.min(img.width, Math.floor(b.x + b.width)),
        Math.min(img.height, Math.floor(b.y + b.height)),
      ];
      assert.ok(r - l > 4 && bot - t > 4);
      const bg = pixelAt(img, r - 3, bot - 3);
      assert.ok(bg[0] > 240 && bg[1] > 240 && bg[2] > 240, `${name}:${id} white bg`);
      let ink = false;
      for (let y = t; y < bot && !ink; y += 1) {
        for (let x = l; x < r && !ink; x += 1) {
          const p = pixelAt(img, x, y);
          ink = p[0] < 200 && p[1] < 200 && p[2] < 200;
        }
      }
      assert.equal(ink, true, `${name}:${id} missing glyph ink`);
    }
  }
});

test("registerImageBytes SVG <text> renders glyphs at 1x and rasterizes crisply at 2x HiDPI", async () => {
  const bundle = await buildInline(
    "svg-image-text",
    `
    import { Image, mountStylesheet, onCleanup, renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
    import { registerImageBytes } from "@hewel/zgui-services";
    export const hostApiVersion = 1;
    const ascii = (s: string): Uint8Array => {
      const b = new Uint8Array(s.length);
      for (let i = 0; i < s.length; i += 1) b[i] = s.charCodeAt(i) & 0x7f;
      return b;
    };
    export function mount(root: NativeNode) {
      return renderApp(() => {
        mountStylesheet("reset", ":root { padding: 0; background: #000000; }");
        const h1 = registerImageBytes(ascii('<svg xmlns="http://www.w3.org/2000/svg" width="220" height="80" viewBox="0 0 220 80"><rect x="0" y="0" width="220" height="80" fill="#0b1220"/><rect x="8" y="8" width="20" height="20" fill="#ff3b30"/><text x="40" y="54" font-family="sans-serif" font-size="32" fill="#00ff88">HELLO</text></svg>'));
        const h2 = registerImageBytes(ascii('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 60 24"><rect x="0" y="0" width="60" height="24" fill="#000000"/><rect x="20" y="2" width="1" height="20" fill="#00ff00"/><text x="26" y="17" font-family="sans-serif" font-size="12" fill="#ffffff">HiDPI</text></svg>'));
        onCleanup(() => { h1.release(); h2.release(); });
        return (<column style={{ width: "240px", height: "200px", padding: "8px", gap: "8px", backgroundColor: "#000000" }}>
          <Image testId="svg-diagram" src={h1.src} style={{ width: "220px", height: "80px" }} />
          <Image testId="svg-hidpi" src={h2.src} style={{ width: "180px", height: "72px" }} />
        </column>);
      }, root);
    }
    `,
  );
  const s1 = makeSteps();
  const r1 = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "svg-image-text-1x",
    requiredCapabilities: [],
    width: 240,
    height: 200,
    scale: 1,
    steps: [s1.advance(50), s1.capture("initial")],
  });
  const [t1, p1] = await Promise.all([
    readTree(r1.out, "initial"),
    readPng(path.join(r1.out, "captures/initial.png")),
  ]);
  const b1 = getNode(t1, "svg-diagram").boundsDevice;
  const rPx = relPx(p1, b1, 18, 18);
  assert.ok(rPx[0] > 200 && rPx[1] < 90 && rPx[2] < 90);
  let greenGlyphs = 0;
  for (let y = 22; y <= 60; y += 1) {
    for (let x = 40; x <= 180; x += 1) {
      const p = relPx(p1, b1, x, y);
      if (p[1] > 170 && p[0] < 60) greenGlyphs += 1;
    }
  }
  assert.ok(greenGlyphs > 60, `greenGlyphs=${greenGlyphs}`);

  const s2 = makeSteps();
  const r2 = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "svg-image-text-2x",
    requiredCapabilities: [],
    width: 240,
    height: 200,
    scale: 2,
    steps: [s2.advance(50), s2.capture("hidpi")],
  });
  const [t2, p2] = await Promise.all([
    readTree(r2.out, "hidpi"),
    readPng(path.join(r2.out, "captures/hidpi.png")),
  ]);
  const img2 = getNode(t2, "svg-hidpi");
  assert.deepEqual(
    [
      img2.boundsLogical.width,
      img2.boundsLogical.height,
      img2.boundsDevice.width,
      img2.boundsDevice.height,
    ],
    [180, 72, 360, 144],
  );
  for (const dx of [120, 121, 122, 123, 124, 125])
    assert.deepEqual(relPx(p2, img2.boundsDevice, dx, 72).slice(0, 3), [0, 255, 0]);
  for (const dx of [118, 119, 126, 127])
    assert.deepEqual(relPx(p2, img2.boundsDevice, dx, 72).slice(0, 3), [0, 0, 0]);
  assert.equal(r2.result.teardown?.clean, true);
});

test("inline and imperative transform replay match fresh paints and move hit targets", async () => {
  for (const mode of ["inline", "imperative"]) {
    const s = makeSteps();
    const { out } = await runScenario({
      projectDir: temp.dir,
      bundle: transformReplayBundle,
      name: `transform-replay-${mode}`,
      profile: functionalProfile,
      width: 359,
      height: 290,
      scale: 1,
      hostExecutable: process.env.ZGUI_TEST_HOST,
      requiredCapabilities: ["pixels", "selectors.test-id", "input.pointer"],
      steps: [
        ...(mode === "imperative" ? [s.click("imperative")] : []),
        s.capture("initial"),
        s.click("pan"),
        s.capture("pan"),
        s.click("remount"),
        s.capture("pan-fresh"),
        s.click("zoom"),
        s.capture("zoom"),
        s.clickAt(40, 32),
        s.check("clicks", "text", "0"),
        s.clickAt(195, 73),
        s.capture("after-clicks"),
        s.click("remount"),
        s.capture("zoom-fresh"),
        ...(mode === "imperative" ? [s.click("imperative"), s.capture("cleared")] : []),
      ],
    });
    const crop = async name => {
      const img = await readPng(path.join(out, `captures/${name}.png`));
      return img.data.subarray(0, img.width * 180 * 4);
    };
    for (const [name, [x, y, width, height]] of [
      ["initial", [24, 16, 64, 48]],
      ["pan", [107, 34, 64, 48]],
      ["zoom", [119, 42, 96, 72]],
    ]) {
      const snap = await readTree(out, name);
      const card = getNode(snap, "card");
      assert.deepEqual(card.boundsLogical, { x, y, width, height });
      assert.equal(card.name, "Glass card");
      assert.equal(getNode(snap, "geometry").text, `${x},${y},${width},${height}`);
    }
    const [initial, pan, zoom, panFresh, zoomFresh] = await Promise.all(
      ["initial", "pan", "zoom", "pan-fresh", "zoom-fresh"].map(crop),
    );
    assert.notEqual(Buffer.compare(initial, pan), 0);
    assert.notEqual(Buffer.compare(pan, zoom), 0);
    assert.equal(Buffer.compare(pan, panFresh), 0);
    assert.equal(Buffer.compare(zoom, zoomFresh), 0);
    assert.equal(getNode(await readTree(out, "after-clicks"), "clicks").text, "1");
    if (mode === "imperative") assert.deepEqual(await crop("cleared"), initial);
  }
});

test("native overlay scrollbar reserves zero gutter, floats on scroll, and fades cleanly", async () => {
  const bundle = await buildInline(
    "overlay-scrollbar",
    `
    import { mountStylesheet, renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      return renderApp(() => {
        mountStylesheet("overlay-scrollbar-test", \`
          :root { --zgui-scrollbar-mode: overlay; padding: 0; background: #0f172a; }
          .stage { display: flex; flex-direction: row; gap: 12px; padding: 12px; width: 480px; height: 160px; background: #0f172a; }
          .panel { width: 140px; height: 120px; overflow-y: auto; background: #0f172a; --zgui-scrollbar-thumb: #ff2020; }
          .classic { --zgui-scrollbar-mode: classic; }
          .row { width: 100%; height: 30px; background: #1e40af; flex-shrink: 0; }
        \`);
        const rows = Array.from({ length: 12 }, (_, i) => i);
        return (<row class="stage">
          <scroll testId="fits-scroll" class="panel"><box testId="fits-row" class="row" /></scroll>
          <scroll testId="overflow-scroll" class="panel">{rows.map(i => <box testId={\`overflow-row-\${i}\`} class="row" />)}</scroll>
          <scroll testId="classic-scroll" class="panel classic">{rows.map(i => <box testId={\`classic-row-\${i}\`} class="row" />)}</scroll>
        </row>);
      }, root);
    }
    `,
  );
  const s = makeSteps();
  const { out, result } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "overlay-scrollbar",
    requiredCapabilities: ["input.wheel"],
    width: 480,
    height: 160,
    scale: 1,
    steps: [
      s.advance(32),
      s.capture("initial"),
      s.wheel(
        { target: { surface: "main", testId: "overflow-scroll" } },
        { x: 0, y: 120, unit: "pixels" },
      ),
      s.advance(32),
      s.capture("revealed"),
      s.advance(850),
      s.advance(350),
      s.capture("faded"),
    ],
  });
  assert.equal(result.teardown?.clean, true);
  const [trees, pngs] = await Promise.all([
    readTrees(out, ["initial", "revealed"]),
    readPngs(out, ["initial", "revealed", "faded"]),
  ]);
  const expectBlue = (p, lbl) =>
    assert.ok(p[0] < 55 && p[1] > 45 && p[1] < 90 && p[2] > 150, `${lbl}: ${p}`);
  const overflowW = getNode(trees.initial, "overflow-row-0").boundsLogical.width;
  assert.equal(overflowW, getNode(trees.initial, "fits-row").boundsLogical.width);
  assert.ok(getNode(trees.initial, "classic-row-0").boundsLogical.width < overflowW - 8);

  const ob = getNode(trees.initial, "overflow-scroll").boundsLogical;
  const [thumbX, clearX] = [Math.round(ob.x + ob.width - 6), Math.round(ob.x + ob.width - 10)];
  for (let dy = 10; dy < 110; dy += 10)
    expectBlue(pixelAt(pngs.initial, thumbX, Math.round(ob.y + dy)), `init ${dy}`);
  assert.ok(getNode(trees.revealed, "overflow-scroll").scrollMetrics?.offsetY > 20);
  let redHits = 0;
  for (let dy = 2; dy < 118; dy += 2) {
    const p = pixelAt(pngs.revealed, thumbX, Math.round(ob.y + dy));
    if (p[0] > 210 && p[1] < 65 && p[2] < 65) redHits += 1;
  }
  assert.ok(redHits >= 10, `redHits=${redHits}`);
  expectBlue(pixelAt(pngs.revealed, clearX, Math.round(ob.y + 40)), "outside capsule");
  for (let dy = 10; dy < 110; dy += 10)
    expectBlue(pixelAt(pngs.faded, thumbX, Math.round(ob.y + dy)), `faded ${dy}`);
});

const ANIMATION_SOURCE = `
import { Button, createSignal, isAnimating, mountStylesheet, renderApp } from "@hewel/zgui";
import type { NativeAnimationEvent, NativeNode, NativeTransitionEvent } from "@hewel/zgui";
export const hostApiVersion = 1;
const btn = { width: "150px", height: "32px", padding: "6px", background: "#374151", color: "#ffffff" };
const css = \`
.anim-sample, .anim-slide, .anim-pseudo { width: 200px; height: 80px; background-color: #bbf7d0; }
.anim-sample[data-run="yes"] { animation: fast-paint 80ms linear both, slow-fade 200ms linear both; }
@keyframes fast-paint { from { background-color: #bbf7d0; } to { background-color: #22c55e; } }
@keyframes slow-fade { from { opacity: 0.2; } to { opacity: 1; } }
.anim-slide { width: 160px; background-color: #bae6fd; transition: width 160ms linear; }
.anim-slide[data-wide="yes"] { width: 240px; }
.anim-slide[data-enabled="no"] { transition: none; }
.anim-pseudo { background-color: #fef3c7; }
.anim-pseudo::before { content: "P"; }
.anim-pseudo[data-run="yes"]::before { animation: pseudo-fade 120ms linear both; }
@keyframes pseudo-fade { from { opacity: 0.2; } to { opacity: 1; } }
\`;
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("animation-fixture", css);
    const [running, setRunning] = createSignal(false);
    const [wide, setWide] = createSignal(false);
    const [enabled, setEnabled] = createSignal(true);
    const [pseudo, setPseudo] = createSignal(false);
    const [ends, setEnds] = createSignal<string[]>([]);
    const [cancels, setCancels] = createSignal<string[]>([]);
    const [transitionEnd, setTransitionEnd] = createSignal("none");
    const [transitionCancel, setTransitionCancel] = createSignal("none");
    const [pseudoEnd, setPseudoEnd] = createSignal("none");
    const [queried, setQueried] = createSignal("unread");
    const [retained, setRetained] = createSignal("unread");
    let holder!: NativeNode; let sample!: NativeNode; let slide!: NativeNode; let generated!: NativeNode;
    let held: NativeAnimationEvent | undefined; let captureCount = 0;
    const ended = (e: NativeAnimationEvent) => { if (e.target !== sample) return; held = e; setEnds(v => [...v, \`\${e.animationName}:\${e.elapsedTime.toFixed(3)}:\${isAnimating(sample)}:\${captureCount}\`]); };
    const transition = (e: NativeTransitionEvent) => \`\${e.propertyName}:\${e.elapsedTime.toFixed(3)}:\${isAnimating(slide)}\`;
    return (
      <column style={{ width: "740px", padding: "12px", gap: "8px", background: "#ffffff", color: "#18181b", "font-size": "14px" }}>
        <row style={{ gap: "8px" }}>
          <Button testId="start" style={btn} onClick={() => setRunning(true)}>Start</Button>
          <Button testId="stop" style={btn} onClick={() => setRunning(false)}>Cancel</Button>
          <Button testId="clear" style={btn} onClick={() => { setEnds([]); setCancels([]); captureCount = 0; }}>Clear</Button>
          <Button testId="read" style={btn} onClick={() => setQueried([holder, sample, slide, generated].map(n => String(isAnimating(n))).join(","))}>Read</Button>
        </row>
        <row style={{ gap: "8px" }}>
          <Button testId="transition-start" style={btn} onClick={() => { setEnabled(true); setWide(true); }}>T-Start</Button>
          <Button testId="transition-stop" style={btn} onClick={() => { setEnabled(false); setWide(false); }}>T-Stop</Button>
          <Button testId="pseudo-start" style={btn} onClick={() => setPseudo(true)}>Pseudo</Button>
          <Button testId="retained" style={btn} onClick={() => { if (!held) return; let expired = false; try { held.preventDefault(); } catch (err) { expired = err instanceof ReferenceError; } setRetained(\`\${held.animationName}:\${held.elapsedTime.toFixed(3)}:\${held.pseudoElement}:\${expired}\`); }}>Saved</Button>
        </row>
        <row ref={n => { holder = n; }} testId="holder" style={{ gap: "8px" }} onAnimationEndCapture={e => { if (e.target === sample) captureCount += 1; }}>
          <box ref={n => { sample = n; }} testId="sample" class="anim-sample" data-run={running() ? "yes" : "no"} onAnimationEnd={ended} onAnimationCancel={e => setCancels(v => [...v, \`\${e.animationName}:\${isAnimating(sample)}\`].sort())} />
          <box ref={n => { slide = n; }} testId="slide" class="anim-slide" data-wide={wide() ? "yes" : "no"} data-enabled={enabled() ? "yes" : "no"} onTransitionEnd={e => setTransitionEnd(transition(e))} onTransitionCancel={e => setTransitionCancel(\`\${e.propertyName}:\${isAnimating(slide)}\`)} />
          <box ref={n => { generated = n; }} testId="pseudo" class="anim-pseudo" data-run={pseudo() ? "yes" : "no"} onAnimationEnd={e => setPseudoEnd(\`\${e.animationName}:\${e.pseudoElement}:\${e.elapsedTime.toFixed(3)}:\${isAnimating(generated)}\`)} />
        </row>
        <text testId="ends">{ends().join("|")}</text><text testId="cancels">{cancels().join("|")}</text>
        <text testId="transition-end">{transitionEnd()}</text><text testId="transition-cancel">{transitionCancel()}</text>
        <text testId="pseudo-end">{pseudoEnd()}</text><text testId="queried">{queried()}</text><text testId="retained-value">{retained()}</text>
      </column>
    );
  }, root);
}
`;

test("native animation and transition lifecycles reach handlers with pseudo and live state", async () => {
  const bundle = await buildInline("animation", ANIMATION_SOURCE);
  const s = makeSteps();
  const readEq = expected => [s.click("read"), s.check("queried", "text", expected)];
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "animation-lifecycle",
    requiredCapabilities: [...BASE_CAPS, "input.keyboard"],
    assertEmptyResources: false,
    steps: [
      s.capture("initial", { requiredFrameTimeUs: 0 }),
      ...readEq("false,false,false,false"),
      s.click("start"),
      ...readEq("false,true,false,false"),
      s.advance(100),
      s.check("ends", "text", "fast-paint:0.080:true:1"),
      s.advance(150),
      s.check("ends", "text", "fast-paint:0.080:true:1|slow-fade:0.200:false:2"),
      ...readEq("false,false,false,false"),
      s.capture("both-ended"),
      s.click("retained"),
      s.check("retained-value", "text", "slow-fade:0.200::true"),
      s.click("stop"),
      s.click("clear"),
      s.click("start"),
      s.advance(40),
      s.click("stop"),
      ...readEq("false,false,false,false"),
      s.check("cancels", "text", "fast-paint:false|slow-fade:false"),
      s.check("ends", "text", ""),
      s.click("transition-start"),
      ...readEq("false,false,true,false"),
      s.advance(200),
      s.check("transition-end", "text", "width:0.160:false"),
      s.capture("transition-ended"),
      s.click("transition-stop"),
      s.click("transition-start"),
      s.advance(40),
      s.click("transition-stop"),
      s.check("transition-cancel", "text", "width:false"),
      s.click("pseudo-start"),
      ...readEq("false,false,false,true"),
      s.advance(180),
      s.check("pseudo-end", "text", "pseudo-fade:::before:0.120:false"),
      ...readEq("false,false,false,false"),
      s.capture("complete"),
    ],
  });
  const t = await readTrees(out, ["both-ended", "transition-ended", "complete"]);
  for (const name of ["sample", "slide", "pseudo"]) {
    const tok = getNode(t["both-ended"], name).token;
    assert.equal(getNode(t["transition-ended"], name).token, tok);
    assert.equal(getNode(t.complete, name).token, tok);
  }
  assert.ok(Math.abs(getNode(t["transition-ended"], "slide").boundsLogical.width - 240) <= 0.05);
  assert.ok(Math.abs(getNode(t.complete, "slide").boundsLogical.width - 160) <= 0.05);
});

const GEOMETRY_SOURCE = `
import { Button, Show, createSignal, observeGeometry, onCleanup, renderApp } from "@hewel/zgui";
import type { NativeNode, NativeSize, NativeViewport } from "@hewel/zgui";
export const hostApiVersion = 1;
const btn = { width: "120px", height: "32px", padding: "6px", background: "#374151", color: "#ffffff" };
const desc = (s: NativeSize | null) => (s ? \`\${s.width}x\${s.height}\` : "pending");
function Measured(props: { width: number }) {
  const [anchor, setAnchor] = createSignal<NativeSize | null>(null);
  const [follower, setFollower] = createSignal<NativeSize | null>(null);
  const [zero, setZero] = createSignal<NativeSize | null>(null);
  const [late, setLate] = createSignal<NativeSize | null>(null);
  const [viewport, setViewport] = createSignal<NativeViewport | null>(null);
  const [followerW, setFollowerW] = createSignal(0);
  const [anchorCalls, setAnchorCalls] = createSignal(0);
  const [pairEl, setPairEl] = createSignal<NativeNode | null>(null);
  const [anchorEl, setAnchorEl] = createSignal<NativeNode | null>(null);
  const [followerEl, setFollowerEl] = createSignal<NativeNode | null>(null);
  const [zeroEl, setZeroEl] = createSignal<NativeNode | null>(null);
  observeGeometry(pairEl, "viewport", setViewport);
  const stopAnchor = observeGeometry(anchorEl, "borderSize", s => { setAnchor(s); setAnchorCalls(n => n + 1); setFollowerW(s.width); });
  observeGeometry(followerEl, "borderSize", setFollower);
  observeGeometry(zeroEl, "borderSize", setZero);
  let stopLate = () => {}; onCleanup(() => stopLate());
  const report = () => "geometry:" + JSON.stringify({ anchor: desc(anchor()), follower: desc(follower()), zero: desc(zero()), late: desc(late()), anchorCalls: anchorCalls() });
  const vp = () => { const v = viewport(); return v ? \`viewport:\${v.width}x\${v.height}@\${v.scale}\` : "viewport:pending"; };
  return (
    <column testId="geometry-pair" style={{ gap: "8px" }} ref={setPairEl}>
      <row style={{ gap: "12px", height: "40px" }}>
        <box testId="anchor" style={{ width: \`\${props.width}px\`, height: "40px", background: "#0f766e" }} ref={setAnchorEl} />
        <box testId="follower" style={{ width: \`\${followerW()}px\`, height: "40px", background: "#2563eb" }} ref={setFollowerEl} />
        <box testId="zero" style={{ width: "0px", height: "0px" }} ref={setZeroEl} />
      </row>
      <text testId="geometry-report">{report()}</text><text testId="viewport-report">{vp()}</text>
      <row style={{ gap: "8px" }}>
        <Button testId="late" style={btn} onClick={() => { const n = anchorEl(); if (!n) return; stopLate(); stopLate = observeGeometry(n, "borderSize", setLate); }}>Subscribe</Button>
        <Button testId="cancel" style={btn} onClick={() => { stopAnchor(); stopAnchor(); }}>Stop anchor</Button>
      </row>
    </column>
  );
}
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [width, setWidth] = createSignal(100); const [shown, setShown] = createSignal(true);
    return (<column style={{ width: "640px", padding: "12px", gap: "12px", color: "#e2e8f0", "font-size": "14px" }}>
      <row style={{ gap: "8px" }}>
        <Button testId="resize" style={btn} onClick={() => setWidth(w => w + 60)}>Resize</Button>
        <Button testId="toggle" style={btn} onClick={() => setShown(v => !v)}>Toggle</Button>
      </row>
      <Show when={shown()}><Measured width={width()} /></Show>
    </column>);
  }, root);
}
`;

test("observeGeometry delivers first-paint measurements, resize/scale updates, and teardown lifecycle", async () => {
  const bundle = await buildInline("geometry", GEOMETRY_SOURCE);
  const report = (a, f, l, c) =>
    "geometry:" +
    JSON.stringify({
      anchor: `${a}x40`,
      follower: `${f}x40`,
      zero: "0x0",
      late: l === null ? "pending" : `${l}x40`,
      anchorCalls: c,
    });
  const s = makeSteps();
  const geo = (a, f, l, c) => s.check("geometry-report", "text", report(a, f, l, c));
  const vp = (w, h, sc) => s.check("viewport-report", "text", `viewport:${w}x${h}@${sc}`);

  const { out, stderr } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "geometry",
    assertEmptyResources: false,
    requiredCapabilities: [...BASE_CAPS, "surface.resize", "surface.scale"],
    steps: [
      s.capture("initial", { requiredFrameTimeUs: 0 }),
      geo(100, 100, null, 1),
      vp(800, 600, 1.75),
      s.click("resize"),
      s.capture("resized"),
      geo(160, 160, null, 2),
      s.click("late"),
      s.capture("late"),
      geo(160, 160, 160, 2),
      s.click("cancel"),
      s.click("resize"),
      s.capture("cancelled"),
      geo(160, 160, 220, 2),
      s.click("toggle"),
      s.capture("removed"),
      s.check("geometry-pair", "exists", false),
      s.click("resize"),
      s.click("toggle"),
      s.capture("remounted"),
      geo(280, 280, null, 1),
      s.resize(760, 560),
      s.advance(20),
      vp(760, 560, 1.75),
      s.scale(1.25),
      s.advance(20),
      vp(760, 560, 1.25),
      s.click("toggle"),
      s.check("geometry-pair", "exists", false),
      s.resize(800, 600),
      s.advance(20),
      s.click("toggle"),
      vp(800, 600, 1.25),
    ],
  });

  const firstFrame = stderr.split("\n").find(line => line.startsWith("first-native-frame:"));
  assert.ok(
    firstFrame?.includes(report(100, 100, null, 1)) && firstFrame.includes("viewport:800x600@1.75"),
  );

  const c = await readTrees(out, [
    "initial",
    "resized",
    "late",
    "cancelled",
    "removed",
    "remounted",
  ]);
  for (const [name, aW, fW] of [
    ["initial", 100, 100],
    ["resized", 160, 160],
    ["late", 160, 160],
    ["cancelled", 220, 160],
    ["remounted", 280, 280],
  ]) {
    for (const [id, exp] of [
      ["anchor", aW],
      ["follower", fW],
    ]) {
      const m = getNode(c[name], id).boundsLogical;
      assert.ok(m && Math.abs(m.width - exp) < 0.05 && Math.abs(m.height - 40) < 0.05);
    }
  }
  for (const id of ["anchor", "follower", "zero"]) {
    const tok = getNode(c.initial, id).token;
    for (const name of ["resized", "late", "cancelled"])
      assert.equal(getNode(c[name], id).token, tok);
    assert.equal(
      c.removed.nodes.find(n => n.testId === id),
      undefined,
    );
    assert.notEqual(getNode(c.remounted, id).token, tok);
  }
});

const OBSERVE_CANVAS_TRANSITION_SOURCE = `
import { Show, createCanvasScene, createEffect, createSignal, mountStylesheet, observeGeometry, onCleanup, renderApp, setTransformOverride } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
const css = \`
.shell { display: flex; flex-direction: column; width: 100%; height: 100%; background: #0f172a; }
.bar { display: flex; height: 40px; padding: 6px; background: #1e293b; }
.toggle { width: 140px; height: 28px; border: 1px solid #334155; background: #0f172a; color: #e2e8f0; transition: border-color 140ms ease; }
.toggle.active { border-color: #38bdf8; }
.body { display: flex; flex: 1; min-height: 0; }
.sidebar { width: 180px; flex-shrink: 0; background: #172554; }
.stage { position: relative; flex: 1; min-width: 0; overflow: hidden; background: #020617; }
.overlay { position: absolute; inset: 0; pointer-events: none; }
.pin { position: absolute; left: 0; top: 0; width: 24px; height: 24px; background: #22c55e; }
\`;
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    mountStylesheet("observe-canvas-transition", css);
    const [sidebarOpen, setSidebarOpen] = createSignal(true);
    const [viewport, setViewport] = createSignal<NativeNode | null>(null);
    const [pin, setPin] = createSignal<NativeNode | null>(null);
    const [width, setWidth] = createSignal(0);
    const overlay = createCanvasScene();
    onCleanup(() => overlay.dispose());

    // Post-layout geometry delivery triggers paint-only canvas and fast-path transform mutations
    // without dirtying layout while the toggle button has an active CSS border-color transition.
    observeGeometry(viewport, "borderBox", box => {
      setWidth(box.width);
      overlay.update([
        { kind: "rect", x: 8, y: 8, width: Math.max(16, box.width - 16), height: 24, fill: "#38bdf8" },
      ]);
      const pinNode = pin();
      if (pinNode) {
        setTransformOverride(pinNode, { x: Math.max(0, box.width - 40), y: 48, scale: 1 });
      }
    });
    createEffect(
      () => [pin(), width()] as const,
      ([pinNode, w]) => {
        if (pinNode) {
          setTransformOverride(pinNode, { x: Math.max(0, w - 40), y: 48, scale: 1 });
        }
      },
    );

    return (
      <column class="shell">
        <row class="bar">
          <control
            testId="toggle-sidebar"
            class={sidebarOpen() ? "toggle active" : "toggle"}
            onClick={() => setSidebarOpen(open => !open)}
          >
            Toggle sidebar
          </control>
        </row>
        <row class="body">
          <Show when={sidebarOpen()}>
            <box class="sidebar" testId="sidebar" />
          </Show>
          <box class="stage" ref={setViewport} testId="stage">
            <vector class="overlay" testId="overlay" canvas={overlay} />
            <box class="pin" ref={setPin} testId="pin" />
          </box>
        </row>
      </column>
    );
  }, root);
}
`;

test("post-layout observeGeometry non-layout writes validate coherently across back-to-back clicks with CSS transitions", async () => {
  const bundle = await buildInline("observe-canvas-transition", OBSERVE_CANVAS_TRANSITION_SOURCE);
  const s = makeSteps();
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "observe-canvas-transition",
    assertEmptyResources: false,
    requiredCapabilities: BASE_CAPS,
    steps: [
      s.capture("initial", { requiredFrameTimeUs: 0 }),
      s.click("toggle-sidebar"),
      s.click("toggle-sidebar"),
      s.click("toggle-sidebar"),
      s.capture("collapsed"),
    ],
  });

  const steps = (await readFile(path.join(out, "steps.jsonl"), "utf8"))
    .trim()
    .split("\n")
    .map(line => JSON.parse(line));
  for (const step of steps) {
    assert.equal(step.status, "passed", `step ${step.id} failed`);
    assert.equal(step.readiness.frameCurrent, true, `step ${step.id} left frameCurrent=false`);
  }

  const [initial, collapsed] = await Promise.all([
    readTree(out, "initial"),
    readTree(out, "collapsed"),
  ]);
  const initialStage = getNode(initial, "stage").boundsLogical;
  const collapsedStage = getNode(collapsed, "stage").boundsLogical;
  assert.ok(initialStage && collapsedStage);
  assert.ok(
    collapsedStage.width - initialStage.width > 170,
    `expected stage to widen after collapsing sidebar: ${initialStage.width} -> ${collapsedStage.width}`,
  );
  const collapsedPin = getNode(collapsed, "pin").boundsLogical;
  assert.ok(
    collapsedPin && Math.abs(collapsedPin.x - (collapsedStage.width - 40)) < 1,
    `expected imperative pin transform to track widened stage: ${JSON.stringify(collapsedPin)}`,
  );
});

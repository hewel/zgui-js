import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  defaultProfile,
  getNode,
  pixelAt,
  readFrame,
  readPng,
  readTree,
  runScenario,
  writeJson,
} from "./harness.mjs";

let temp;
let bundle;
let transparentProfile;
before(async () => {
  temp = await createTempWorkspace("preview-window-auto-popup-");
  const base = JSON.parse(await readFile(defaultProfile, "utf8"));
  const manifest = path.resolve(path.dirname(defaultProfile), base.fonts.manifest);
  transparentProfile = path.join(temp.dir, "transparent-insets.json");
  await writeJson(transparentProfile, {
    ...base,
    pureShell: false,
    fonts: { ...base.fonts, manifest: path.relative(temp.dir, manifest) },
    surface: {
      ...base.surface,
      width: 400,
      height: 240,
      scale: 1,
      opaque: false,
      background: "#00000000",
    },
  });
  bundle = await buildFixtureApp(
    path.join(temp.dir, "app"),
    "window-and-auto-popup",
    new URL("./fixtures/window-and-auto-popup.tsx", import.meta.url),
    { capabilities: { shellSurfaces: true } },
  );
});
after(async () => {
  await temp?.cleanup();
});

const monitor = {
  id: "DP-1",
  name: "DP-1",
  x: 0,
  y: 0,
  width: 1280,
  height: 800,
  scale: 1,
  refreshRateMilliHz: 60000,
};
const capture = (id, surface) => ({ id, op: "capture", captureId: id, surface });
const click = (testId, id = testId) => ({
  id,
  op: "pointer.click",
  target: { surface: "main", testId },
  button: "primary",
});
const advance = id => ({ id, op: "clock.advance", byMs: 40 });

test("WindowSurface renders, resizes, and hosts a zero-flicker auto-height PopupSurface", async () => {
  const { out, result } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "window-and-auto-popup",
    requiredCapabilities: [],
    width: 400,
    height: 240,
    scale: 1,
    assertEmptyResources: true,
    steps: [
      { id: "outputs", op: "monitors.set", monitors: [monitor] },
      capture("settings-initial", "settings"),
      capture("auto-120", "auto-menu"),
      click("fix-popup"),
      advance("settle-fixed"),
      capture("fixed-180", "auto-menu"),
      click("auto-popup"),
      advance("settle-auto"),
      capture("auto-restored", "auto-menu"),
      click("set-260"),
      advance("settle-260"),
      capture("auto-260", "auto-menu"),
      click("set-700"),
      advance("settle-700"),
      capture("auto-700", "auto-menu"),
      click("set-80"),
      advance("settle-80"),
      capture("auto-80", "auto-menu"),
      click("resize-win"),
      advance("settle-win"),
      capture("settings-resized", "settings"),
    ],
  });

  const settingsInitialPng = await readPng(
    path.join(out, "captures/surfaces/settings/settings-initial.png"),
  );
  assert.deepEqual([settingsInitialPng.width, settingsInitialPng.height], [480, 320]);
  const settingsInitialTree = await readTree(out, "surfaces/settings/settings-initial");
  assert.equal(getNode(settingsInitialTree, "settings-title").text, "Settings");
  assert.equal(getNode(settingsInitialTree, "settings-root").boundsLogical.height, 320);

  const settingsResizedPng = await readPng(
    path.join(out, "captures/surfaces/settings/settings-resized.png"),
  );
  assert.deepEqual([settingsResizedPng.width, settingsResizedPng.height], [560, 320]);
  const settingsInitialFrame = await readFrame(out, "surfaces/settings/settings-initial");
  const settingsResizedFrame = await readFrame(out, "surfaces/settings/settings-resized");
  assert.equal(
    settingsResizedFrame.documentIdentity,
    settingsInitialFrame.documentIdentity,
    "WindowSurface updates preserve document identity",
  );

  // Initial auto-height popup settles directly to 120px (not maxHeight=400px) with no vertical overflow.
  const png120 = await readPng(path.join(out, "captures/surfaces/auto-menu/auto-120.png"));
  assert.deepEqual([png120.width, png120.height], [240, 120]);
  const tree120 = await readTree(out, "surfaces/auto-menu/auto-120");
  assert.equal(getNode(tree120, "auto-scroll").scrollMetrics?.overflowY, false);

  // Switching height modes updates the same popup; auto sizing must ignore the prior fixed height.
  const fixed = await readPng(path.join(out, "captures/surfaces/auto-menu/fixed-180.png"));
  const restored = await readPng(path.join(out, "captures/surfaces/auto-menu/auto-restored.png"));
  assert.equal(fixed.height, 180);
  assert.equal(restored.height, 120);
  const fixedTree = await readTree(out, "surfaces/auto-menu/fixed-180");
  assert.equal(getNode(fixedTree, "auto-scroll").boundsLogical.height, 180);
  const fixedFrame = await readFrame(out, "surfaces/auto-menu/fixed-180");
  const restoredFrame = await readFrame(out, "surfaces/auto-menu/auto-restored");
  assert.equal(restoredFrame.documentIdentity, fixedFrame.documentIdentity);

  // Growing content expands popup to 260px with no vertical overflow.
  const png260 = await readPng(path.join(out, "captures/surfaces/auto-menu/auto-260.png"));
  assert.deepEqual([png260.width, png260.height], [240, 260]);
  const tree260 = await readTree(out, "surfaces/auto-menu/auto-260");
  assert.equal(getNode(tree260, "auto-scroll").scrollMetrics?.overflowY, false);

  // Content taller than maxHeight clamps to 400px and activates vertical scrolling.
  const png700 = await readPng(path.join(out, "captures/surfaces/auto-menu/auto-700.png"));
  assert.deepEqual([png700.width, png700.height], [240, 400]);
  const tree700 = await readTree(out, "surfaces/auto-menu/auto-700");
  assert.equal(getNode(tree700, "auto-scroll").scrollMetrics?.overflowY, true);

  // Shrinking content contracts popup back to 80px with no vertical overflow.
  const png80 = await readPng(path.join(out, "captures/surfaces/auto-menu/auto-80.png"));
  assert.deepEqual([png80.width, png80.height], [240, 80]);
  const tree80 = await readTree(out, "surfaces/auto-menu/auto-80");
  assert.equal(getNode(tree80, "auto-scroll").scrollMetrics?.overflowY, false);

  assert.equal(result.captureCount, 8);
});

test("PopupSurface inputRegion allows clicks inside active rect and passes through outside it", async () => {
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "popup-input-region-hit",
    requiredCapabilities: [],
    width: 400,
    height: 240,
    scale: 1,
    assertEmptyResources: true,
    steps: [
      { id: "outputs", op: "monitors.set", monitors: [monitor] },
      click("open-shaped"),
      advance("settle-shaped"),
      {
        id: "click-inside",
        op: "pointer.click",
        target: { surface: "shaped-menu", testId: "inside-hit" },
        button: "primary",
      },
      advance("settle-inside"),
      capture("after-inside", "shaped-menu"),
    ],
  });
  const tree = await readTree(out, "surfaces/shaped-menu/after-inside");
  assert.equal(getNode(tree, "shaped-hits").text, "hits=1");

  const { result: blocked } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "popup-input-region-passthrough",
    requiredCapabilities: [],
    width: 400,
    height: 240,
    scale: 1,
    allowFailure: true,
    assertEmptyResources: true,
    steps: [
      { id: "outputs", op: "monitors.set", monitors: [monitor] },
      click("open-shaped"),
      advance("settle-shaped"),
      {
        id: "click-outside",
        op: "pointer.click",
        target: { surface: "shaped-menu", testId: "outside-hit" },
        button: "primary",
      },
    ],
  });
  assert.notEqual(
    blocked.exitCode,
    0,
    "target outside PopupSurface inputRegion must not receive clicks",
  );
});

test("PopupSurface geometryInsets expands transparent auto-height surface at 1.25x and records windowGeometry", async () => {
  const hidpiMonitor = { ...monitor, scale: 1.25 };
  const { out, result } = await runScenario({
    projectDir: temp.dir,
    bundle,
    profile: transparentProfile,
    name: "popup-geometry-insets-125x",
    requiredCapabilities: ["pixels", "capture.transparent", "surface.multiple"],
    width: 400,
    height: 240,
    scale: 1,
    assertEmptyResources: true,
    steps: [
      { id: "outputs", op: "monitors.set", monitors: [hidpiMonitor] },
      click("open-shadow"),
      advance("settle-shadow"),
      {
        id: "click-card",
        op: "pointer.click",
        target: { surface: "shadow-card", testId: "shadow-panel" },
        button: "primary",
      },
      advance("settle-card-click"),
      capture("shadow-initial", "shadow-card"),
      click("swap-shadow-insets"),
      advance("settle-swap"),
      capture("shadow-swapped", "shadow-card"),
    ],
  });

  assert.equal(result.teardown?.clean, true, "preview teardown must be clean");

  // Visual 360x200 + geometryInsets=28 -> logical 416x256 -> physical 520x320 at 1.25x.
  const initialPng = await readPng(
    path.join(out, "captures/surfaces/shadow-card/shadow-initial.png"),
  );
  assert.deepEqual([initialPng.width, initialPng.height], [520, 320]);
  assert.deepEqual(
    pixelAt(initialPng, 2, 2),
    [0, 0, 0, 0],
    "outer bleed gutter must capture fully transparent pixels",
  );
  const centerPixel = pixelAt(initialPng, 260, 160);
  assert.equal(centerPixel[3], 255, "inner visual card must be opaque");
  assert.ok(centerPixel[2] > 200, "inner visual card must render blue fill");

  const initialFrame = await readFrame(out, "surfaces/shadow-card/shadow-initial");
  assert.deepEqual(initialFrame.windowGeometry, { x: 28, y: 28, width: 360, height: 200 });
  assert.ok(
    Array.isArray(initialFrame.blurRegion) && initialFrame.blurRegion.length > 1,
    `expected rounded blur strips on first inset auto-height popup frame, got ${JSON.stringify(initialFrame.blurRegion)}`,
  );
  const firstStrip = initialFrame.blurRegion[0];
  const lastStrip = initialFrame.blurRegion[initialFrame.blurRegion.length - 1];
  const midStrip = initialFrame.blurRegion[Math.floor(initialFrame.blurRegion.length / 2)];
  assert.equal(firstStrip.y, 28, "top blur strip must start at surface-local y=28");
  assert.equal(lastStrip.y + lastStrip.height, 228, "bottom blur strip must end at y=228");
  assert.ok(
    firstStrip.x > 28 && firstStrip.width < 360,
    "top strip must curve inward for 16px border-radius",
  );
  assert.equal(midStrip.x, 28, "middle strip must span full surface-local card x=28");
  assert.equal(midStrip.width, 360, "middle strip must span full 360px card width");
  const initialTree = await readTree(out, "surfaces/shadow-card/shadow-initial");
  assert.equal(getNode(initialTree, "shadow-hits").text, "shadow=1");

  // Equal-sum L/R inset swap (28/28 -> 12/44) preserves 520x320 PNG and updates windowGeometry.x.
  const swappedPng = await readPng(
    path.join(out, "captures/surfaces/shadow-card/shadow-swapped.png"),
  );
  assert.deepEqual([swappedPng.width, swappedPng.height], [520, 320]);
  const swappedFrame = await readFrame(out, "surfaces/shadow-card/shadow-swapped");
  assert.deepEqual(swappedFrame.windowGeometry, { x: 12, y: 28, width: 360, height: 200 });
});

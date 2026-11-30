import assert from "node:assert/strict";
import path from "node:path";
import { test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode,
  readPng,
  readTree,
  runScenario,
} from "./harness.mjs";

function maxGreenDiff(a, b) {
  assert.equal(a.length, b.length);
  let max = 0;
  for (let i = 1; i < a.length; i += 4) {
    const diff = Math.abs(a[i] - b[i]);
    if (diff > max) max = diff;
  }
  return max;
}

function maxRgbaDiffOutsideRect(imgA, imgB, maxY, excl) {
  assert.equal(imgA.width, imgB.width);
  let max = 0;
  for (let y = 0; y < maxY; y += 1) {
    for (let x = 0; x < imgA.width; x += 1) {
      if (x >= excl.x && x < excl.x + excl.w && y >= excl.y && y < excl.y + excl.h) continue;
      const i = (y * imgA.width + x) * 4;
      for (let c = 0; c < 4; c += 1) {
        const diff = Math.abs(imgA.data[i + c] - imgB.data[i + c]);
        if (diff > max) max = diff;
      }
    }
  }
  return max;
}

test("setTransformOverride + setSurfaceCache preserves hit-testing, subtree invalidation, and GPU pixel parity", async () => {
  const temp = await createTempWorkspace("preview-surface-cache-");
  try {
    const bundle = await buildFixtureApp(
      temp.dir,
      "surface-cache-transform-override",
      new URL("./fixtures/surface-cache-transform-override.tsx", import.meta.url),
    );
    let serial = 0;
    const id = () => `step-${++serial}`;
    const capture = captureId => ({ id: id(), op: "capture", captureId });
    const click = testId => ({
      id: id(),
      op: "pointer.click",
      target: { surface: "main", testId },
      button: "primary",
    });
    const point = (x, y) => ({
      id: id(),
      op: "pointer.click",
      surface: "main",
      position: { x, y },
      button: "primary",
    });
    const { out } = await runScenario({
      projectDir: temp.dir,
      bundle,
      name: "surface-cache-transform-override",
      profile: functionalProfile,
      width: 340,
      height: 300,
      scale: 1,
      hostExecutable: process.env.ZGUI_TEST_HOST,
      requiredCapabilities: ["pixels", "selectors.test-id", "input.pointer"],
      steps: [
        capture("initial"),
        click("pan"),
        capture("pan-cached"),
        click("cache-off"),
        capture("pan-uncached"),
        click("cache-on"),
        click("zoom"),
        { id: id(), op: "clock.advance", byMs: 180 },
        capture("zoom-settled-cached"),
        // Click at zoomed+panned position of .btn:
        // artboard origin (16, 16), btn local (14..126, 70..96) -> stage (30..142, 86..112)
        // at scale 1.5 + pan (74, 22) -> screen x=(74+30*1.5..74+142*1.5)=(119..287), y=(22+86*1.5..22+112*1.5)=(151..190)
        point(180, 170),
        capture("zoom-active-cached"),
        click("cache-off"),
        capture("zoom-active-uncached"),
      ],
    });

    const loadImg = name => readPng(path.join(out, `captures/${name}.png`));
    const sliceVp = img => img.data.subarray(0, img.width * 220 * 4);

    const initialImg = await loadImg("initial");
    const panCachedImg = await loadImg("pan-cached");
    const panUncachedImg = await loadImg("pan-uncached");
    const zoomSettledImg = await loadImg("zoom-settled-cached");
    const zoomActiveCachedImg = await loadImg("zoom-active-cached");
    const zoomActiveUncachedImg = await loadImg("zoom-active-uncached");

    assert.notEqual(
      Buffer.compare(sliceVp(initialImg), sliceVp(panCachedImg)),
      0,
      "pan must move the artboard",
    );
    // Cached surfaces intentionally use grayscale text AA (like CSS opacity/filter groups) so zooming/panning
    // never produces subpixel RGB fringing; non-text pixels match RGBA within <= 2 LSB and text glyphs match
    // centered green-channel coverage within <= 2 LSB.
    assert.ok(
      maxGreenDiff(sliceVp(panCachedImg), sliceVp(panUncachedImg)) <= 2,
      `panned cached surface must match uncached coverage (max G diff=${maxGreenDiff(sliceVp(panCachedImg), sliceVp(panUncachedImg))})`,
    );
    assert.ok(
      maxRgbaDiffOutsideRect(panCachedImg, panUncachedImg, 220, {
        x: 100,
        y: 106,
        w: 120,
        h: 30,
      }) <= 2,
      "panned cached rounded card, gradient, and backdrop-filter must match direct paint RGBA",
    );

    const activeTree = await readTree(out, "zoom-active-cached");
    assert.equal(getNode(activeTree, "clicks").text, "1", "click must hit transformed button");
    assert.notEqual(
      Buffer.compare(sliceVp(zoomSettledImg), sliceVp(zoomActiveCachedImg)),
      0,
      "clicking child inside cached artboard must invalidate surface cache and repaint green button",
    );
    assert.ok(
      maxGreenDiff(sliceVp(zoomActiveCachedImg), sliceVp(zoomActiveUncachedImg)) <= 2,
      `settled zoomed cached surface must match direct paint coverage after edit (max G diff=${maxGreenDiff(sliceVp(zoomActiveCachedImg), sliceVp(zoomActiveUncachedImg))})`,
    );
    assert.ok(
      maxRgbaDiffOutsideRect(zoomActiveCachedImg, zoomActiveUncachedImg, 220, {
        x: 115,
        y: 148,
        w: 175,
        h: 46,
      }) <= 2,
      "settled zoomed cached rounded card, gradient, and backdrop-filter must match direct paint RGBA",
    );
  } finally {
    await temp.cleanup();
  }
});

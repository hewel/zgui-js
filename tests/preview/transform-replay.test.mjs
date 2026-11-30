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

async function checkReplay(mode) {
  const temp = await createTempWorkspace(`preview-transform-${mode}-`);
  try {
    const bundle = await buildFixtureApp(
      temp.dir,
      "transform-replay",
      new URL("./fixtures/transform-replay.tsx", import.meta.url),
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
      name: `transform-replay-${mode}`,
      profile: functionalProfile,
      width: 359,
      height: 290,
      scale: 1,
      hostExecutable: process.env.ZGUI_TEST_HOST,
      requiredCapabilities: ["pixels", "selectors.test-id", "input.pointer"],
      steps: [
        ...(mode === "imperative" ? [click("imperative")] : []),
        capture("initial"),
        click("pan"),
        capture("pan"),
        click("remount"),
        capture("pan-fresh"),
        click("zoom"),
        capture("zoom"),
        point(40, 32),
        {
          id: id(),
          op: "assert",
          target: { surface: "main", testId: "clicks" },
          check: { property: "text", equals: "0" },
        },
        point(195, 73),
        capture("after-clicks"),
        click("remount"),
        capture("zoom-fresh"),
        ...(mode === "imperative" ? [click("imperative"), capture("cleared")] : []),
      ],
    });
    const data = async name => {
      const image = await readPng(path.join(out, `captures/${name}.png`));
      return image.data.subarray(0, image.width * 180 * 4);
    };
    for (const [name, [x, y, width, height]] of [
      ["initial", [24, 16, 64, 48]],
      ["pan", [107, 34, 64, 48]],
      ["zoom", [119, 42, 96, 72]],
    ]) {
      const snapshot = await readTree(out, name);
      const card = getNode(snapshot, "card");
      assert.deepEqual(card.boundsLogical, { x, y, width, height });
      assert.equal(card.name, "Glass card");
      assert.equal(getNode(snapshot, "geometry").text, `${x},${y},${width},${height}`);
    }
    const initial = await data("initial");
    const pan = await data("pan");
    const zoom = await data("zoom");
    assert.notEqual(Buffer.compare(initial, pan), 0, "pan must change the picture");
    assert.notEqual(Buffer.compare(pan, zoom), 0, "zoom must change the picture");
    assert.equal(
      Buffer.compare(pan, await data("pan-fresh")),
      0,
      "pan must not leave stale pixels",
    );
    assert.equal(
      Buffer.compare(zoom, await data("zoom-fresh")),
      0,
      "zoom must repaint identically",
    );
    assert.equal(getNode(await readTree(out, "after-clicks"), "clicks").text, "1");
    if (mode === "imperative") {
      assert.deepEqual(await data("cleared"), initial, "clearing must restore the CSS transform");
    }
  } finally {
    await temp.cleanup();
  }
}

test("inline pan and zoom match a fresh paint and move observations and hit targets", () =>
  checkReplay("inline"));
test("imperative pan and zoom match a fresh paint and move observations and hit targets", () =>
  checkReplay("imperative"));

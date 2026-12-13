import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode,
  getStep,
  pixelAt,
  readFrame,
  readPng,
  readSteps,
  readTree,
  runScenario,
  writeJson,
} from "./harness.mjs";

const bg = [16, 24, 32, 255];
const cardColor = [34, 85, 68];
const rowColor = [232, 180, 55];
const plainColor = [164, 102, 199];
const parentColor = [22, 71, 117];
const childColor = [36, 102, 137];
const buttonColor = [238, 110, 81];
const panelColor = [37, 131, 235];
const popup = "motion-panel";
const monitor = {
  id: "one",
  name: "One",
  x: 0,
  y: 0,
  width: 720,
  height: 400,
  scale: 1,
  refreshRateMilliHz: 60_000,
};

let temp;
before(async () => {
  temp = await createTempWorkspace("layout-projection-");
});
after(async () => {
  await temp?.cleanup();
});

async function build(fixture, options = {}) {
  const tsx = new URL(`./fixtures/${fixture}.tsx`, import.meta.url);
  const css = await readFile(new URL(`./fixtures/${fixture}.css`, import.meta.url));
  return buildFixtureApp(path.join(temp.dir, fixture), fixture, tsx, {
    files: { "src/app.css": css },
    ...options,
  });
}

const capture = (id, surface = "main") => ({ id, op: "capture", surface, captureId: id });
const advance = (id, byMs) => ({ id, op: "clock.advance", byMs });
const click = (id, testId, surface = "main") => ({
  id,
  op: "pointer.click",
  target: { surface, testId },
  button: "primary",
});
const pointerAt = (id, x, y, surface = "main", op = "pointer.click") => ({
  id,
  op,
  surface,
  position: { x, y },
  button: "primary",
});
const check = (id, testId, property, equals) => ({
  id,
  op: "assert",
  target: { surface: "main", testId },
  check: { property, equals },
});
const readShot = (out, id) => readPng(path.join(out, `captures/${id}.png`));

function inkBounds(image, [r, g, b], label, startX = 0) {
  let left = image.width;
  let top = image.height;
  let right = 0;
  let bottom = 0;
  for (let y = 0; y < image.height; y++) {
    for (let x = startX; x < image.width; x++) {
      const i = (y * image.width + x) * 4;
      if (
        image.data[i + 3] !== 255 ||
        Math.abs(image.data[i] - r) > 2 ||
        Math.abs(image.data[i + 1] - g) > 2 ||
        Math.abs(image.data[i + 2] - b) > 2
      ) {
        continue;
      }
      left = Math.min(left, x);
      top = Math.min(top, y);
      right = Math.max(right, x + 1);
      bottom = Math.max(bottom, y + 1);
    }
  }
  assert.ok(right > left && bottom > top, `${label}: missing RGB ${[r, g, b].join(",")}`);
  return { left, top, right, bottom };
}

function between(value, start, end, label) {
  assert.ok(
    Math.min(start, end) < value && value < Math.max(start, end),
    `${label}: ${value} is not between ${start} and ${end}`,
  );
}

function near(value, expected, label) {
  assert.ok(Math.abs(value - expected) <= 1, `${label}: ${value} != ${expected} ± 1px`);
}

function glyphMask(image) {
  const mask = [];
  for (let y = 76; y < 115; y++) {
    for (let x = 32; x < 150; x++) {
      const [r, g, b] = pixelAt(image, x, y);
      mask.push(r > 180 && g > 180 && b > 180);
    }
  }
  return mask;
}

test("intrinsic reflow, nested press transforms, and reduced motion present and hit the right frame", async () => {
  const bundle = await build("projection-geometry");
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "projected-geometry",
    profile: functionalProfile,
    width: 680,
    height: 400,
    scale: 1,
    requiredCapabilities: ["pixels", "virtual-time", "tree.inspect"],
    steps: [
      capture("before"),
      click("expand", "toggle-card"),
      { ...capture("expand-first"), requiredFrameTimeUs: 0 },
      advance("expand-tick", 100),
      capture("expand-mid"),
      advance("expand-rest", 1_800),
      capture("expanded"),
      click("collapse", "toggle-card"),
      capture("collapse-first"),
      advance("collapse-tick", 100),
      capture("collapse-mid"),
      advance("collapse-rest", 1_800),
      capture("collapsed"),
      pointerAt("press-moving", 386, 112, "main", "pointer.down"),
      capture("press-first"),
      advance("press-tick", 100),
      capture("press-mid"),
      // This point is inside the mid-motion button, but not its start or end rectangles.
      pointerAt("release-at-ink", 463, 126, "main", "pointer.up"),
      check("visible-click", "hits", "text", "1"),
      pointerAt("click-unseen-destination", 544, 165),
      check("destination-not-clicked", "hits", "text", "1"),
      advance("move-rest", 1_800),
      capture("moved"),
      click("reduce", "reduce-motion"),
      click("reduced-expand", "toggle-card"),
      capture("reduced-first"),
      advance("reduced-idle", 200),
    ],
  });
  const names = [
    "before",
    "expand-first",
    "expand-mid",
    "expanded",
    "collapse-first",
    "collapse-mid",
    "collapsed",
    "reduced-first",
  ];
  const layout = [];
  for (const name of names) {
    const image = await readShot(out, name);
    const card = inkBounds(image, cardColor, name);
    assert.deepEqual(pixelAt(image, card.left, card.top), bg, `${name}: round corner`);
    layout.push({
      card,
      row: inkBounds(image, rowColor, name).top,
      plain: inkBounds(image, plainColor, name).top,
      glyphs: glyphMask(image),
    });
  }
  const [before, first, mid, expanded, shrink, shrinkMid, collapsed, reduced] = layout;
  assert.deepEqual(first.card, before.card, "expansion must not flash its target size");
  assert.equal(first.row, before.row);
  assert.equal(first.plain, expanded.plain, "opt-out row commits the target layout immediately");
  assert.deepEqual(shrink.card, expanded.card, "collapse starts at the expanded presentation");
  assert.equal(shrink.row, expanded.row);
  for (const [frame, label] of [
    [mid, "expanding"],
    [shrinkMid, "collapsing"],
  ]) {
    between(frame.card.right, before.card.right, expanded.card.right, `${label} width`);
    between(frame.card.bottom, before.card.bottom, expanded.card.bottom, `${label} height`);
    between(frame.row, before.row, expanded.row, `${label} following row`);
  }
  assert.deepEqual(collapsed, before);
  assert.deepEqual(reduced, expanded, "inherited reduced motion lands on the final pixels at once");
  const initialIntro = getNode(await readTree(out, "before"), "intro");
  const expandedIntro = getNode(await readTree(out, "expanded"), "intro");
  assert.ok(initialIntro.boundsLogical.height > expandedIntro.boundsLogical.height);
  assert.ok(expanded.glyphs.some(Boolean), "the compared crop contains real glyph ink");
  assert.deepEqual(first.glyphs, expanded.glyphs, "the first presentation uses target line breaks");
  assert.deepEqual(
    mid.glyphs,
    expanded.glyphs,
    "projection only clips, never scales or rewraps ink",
  );

  const nested = [];
  for (const name of ["before", "press-first", "press-mid", "moved"]) {
    const image = await readShot(out, name);
    nested.push({
      image,
      // Isolate the motion area from subpixel glyph coverage in the card.
      parent: inkBounds(image, parentColor, name, 320),
      child: inkBounds(image, childColor, name, 320),
      button: inkBounds(image, buttonColor, name, 320),
    });
  }
  const [start, pressed, moving, end] = nested;
  assert.deepEqual(pressed.parent, start.parent);
  assert.deepEqual(pressed.child, start.child);
  assert.equal(pressed.button.left - start.button.left, 14);
  assert.equal(pressed.button.top - start.button.top, 6);
  between(moving.parent.left, start.parent.left, end.parent.left, "parent translation");
  between(moving.child.left, start.child.left, end.child.left, "nested translation");
  between(moving.parent.right, start.parent.right, end.parent.right, "parent projected right edge");
  between(moving.child.right, start.child.right, end.child.right, "nested projected right edge");
  near(moving.button.left - moving.child.left, 16 + 14, "pressed child local x");
  near(moving.button.top - moving.child.top, 14 + 6, "pressed child local y");
  assert.deepEqual(pixelAt(moving.image, 463, 126), [...buttonColor, 255]);
  assert.deepEqual(pixelAt(end.image, 544, 165), [...buttonColor, 255]);
  assert.equal(getStep(await readSteps(out), "reduced-idle").result.nativeFrames, 0);
});

test("slide clips incoming hits to its viewport, while fade and instant use distinct timing", async () => {
  const name = "replacement-modes";
  const bundle = await buildFixtureApp(
    path.join(temp.dir, name),
    name,
    `import { LayoutGroup, Transition, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      return renderApp(() => {
        const [next, swap] = createSignal(false);
        const [hits, record] = createSignal("");
        return <>
          <control testId="swap" onClick={() => swap(true)}>Change</control>
          <text testId="log">{hits() || "-"}</text>
          <Transition class="slide" value={next()} mode="slide" direction="left" distance={120} duration={240}>
            {blue => <control class={blue ? "blue" : "red"} onClick={() => record(log => log + (blue ? "b" : "r"))}/>}
          </Transition>
          <LayoutGroup>
            <Transition class="fade" value={next()} mode="fade" duration={240}>
              {blue => <control layoutId={blue ? "new" : "old"} class={blue ? "blue" : "red"} onClick={() => record("invisible")}/>}
            </Transition>
          </LayoutGroup>
          <box class={next() ? "ungrouped after" : "ungrouped"} layoutId="ungrouped" />
          <Transition class="instant" value={next()} mode="instant">
            {blue => <box class={blue ? "blue" : "red"}/>}
          </Transition>
        </>;
      }, root);
    }`,
    {
      rawSource: true,
      files: {
        "src/app.css": `
        :root { background: #101820; }
        .slide, .fade, .instant { position: absolute; left: 10px; width: 120px; height: 32px; }
        .slide { top: 56px; } .fade { top: 96px; } .instant { top: 136px; }
        .ungrouped { position: absolute; left: 154px; top: 96px; width: 10px; height: 32px; background: white; }
        .ungrouped.after { width: 90px; }
        .blue, .red { width: 120px; height: 32px; }
        .blue { background: #0000ff; } .red { background: #ff0000; }`,
      },
    },
  );
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name,
    profile: functionalProfile,
    width: 260,
    height: 180,
    scale: 1,
    requiredCapabilities: ["pixels", "virtual-time", "tree.inspect"],
    steps: [
      capture("old"),
      click("switch", "swap"),
      capture("first"),
      pointerAt("hidden-incoming", 25, 112),
      check("transparent-ignored", "log", "text", "-"),
      advance("half", 120),
      capture("mid"),
      pointerAt("retired", 25, 72),
      pointerAt("outside", 165, 72),
      check("no-invisible-hit", "log", "text", "-"),
      pointerAt("incoming", 110, 72),
      check("live-hit", "log", "text", "b"),
      advance("rest", 180),
      capture("final"),
    ],
  });
  const old = await readShot(out, "old");
  const first = await readShot(out, "first");
  const mid = await readShot(out, "mid");
  const final = await readShot(out, "final");
  for (const y of [72, 112, 152]) {
    assert.deepEqual(pixelAt(old, 25, y), [255, 0, 0, 255]);
    assert.deepEqual(pixelAt(first, 25, y), pixelAt(y === 152 ? final : old, 25, y));
    assert.deepEqual(pixelAt(final, 25, y), [0, 0, 255, 255]);
  }
  assert.deepEqual(pixelAt(old, 205, 112), bg);
  assert.deepEqual(pixelAt(first, 205, 112), [255, 255, 255, 255], "layoutId needs a group");
  const outgoing = pixelAt(mid, 25, 72);
  const incoming = pixelAt(mid, 110, 72);
  const mix = pixelAt(mid, 25, 112);
  assert.ok(outgoing[0] > outgoing[2] && incoming[2] > incoming[0], "travel is to the left");
  assert.deepEqual(pixelAt(mid, 165, 72), bg);
  assert.ok(mix[0] > bg[0] && mix[2] > bg[2], "both pages contribute during a fade");
});

function artworkRuns(image) {
  const runs = [];
  let start = -1;
  for (let x = 0; x <= image.width; x++) {
    const [r, g, b] = x < image.width ? pixelAt(image, x, 101) : bg;
    const red = r > 235 && g < 20 && b < 20;
    if (red && start === -1) start = x;
    if (!red && start !== -1) {
      runs.push([start, x]);
      start = -1;
    }
  }
  return runs;
}

async function assertCurrentActions(out, captureId, page) {
  const { semanticProjection } = await readTree(out, captureId);
  assert.equal(semanticProjection.available, true, captureId);
  const actions = semanticProjection.nodes.filter(node =>
    /^(left|right) action /.test(node.name ?? ""),
  );
  assert.deepEqual(
    actions.map(node => node.name).sort(),
    [`left action ${page}`, `right action ${page}`],
    captureId,
  );
}

test("keyed view interruption retires interactivity while each group moves one shared image", async () => {
  const bundle = await build("projection-replacement", {
    assets: { "red.png": await readFile(new URL("./fixtures/red.png", import.meta.url)) },
  });
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "interrupt-shared-views",
    profile: functionalProfile,
    width: 608,
    height: 244,
    scale: 1,
    requiredCapabilities: ["pixels", "virtual-time", "tree.inspect"],
    steps: [
      capture("a-initial"),
      click("select-b", "open-b"),
      { ...capture("b-first"), requiredFrameTimeUs: 0 },
      pointerAt("click-outgoing-a", 64, 134),
      check("outgoing-ignored", "hits", "text", "Hits: -"),
      advance("b-tick", 80),
      capture("b-mid"),
      click("set-tab-origin", "tab-start"),
      { id: "tab-current", op: "key.press", surface: "main", key: "Tab" },
      check("current-focus", "left-action-b", "focused", true),
      { id: "activate-current", op: "key.press", surface: "main", key: "Enter" },
      check("keyboard-current-only", "hits", "text", "Hits: b"),
      // The keyboard event drew at 80ms, after the cadence tick at 66.666ms.
      capture("before-reversal"),
      click("reverse-to-a", "open-a"),
      capture("a-reversed"),
      advance("reverse-tick", 32),
      capture("a-reversing"),
      click("interrupt-to-c", "open-c"),
      capture("c-first"),
      advance("rest-on-c", 1_800),
      capture("c-settled"),
      pointerAt("click-settled-c", 64, 134),
      check("c-survives-all-exits", "hits", "text", "Hits: bc"),
      advance("settled-idle", 200),
      click("start-disposable-exit", "open-b"),
      advance("exit-tick", 80),
      click("dispose-active-views", "dispose"),
      capture("disposed"),
      advance("disposed-idle", 200),
    ],
  });
  const frames = new Map();
  for (const name of [
    "a-initial",
    "b-first",
    "b-mid",
    "before-reversal",
    "a-reversed",
    "a-reversing",
    "c-first",
    "c-settled",
  ]) {
    const image = await readShot(out, name);
    const runs = artworkRuns(image);
    assert.equal(runs.length, 2, `${name}: each group paints one, and only one, image`);
    for (const [left, right] of runs) {
      assert.ok(right - left >= 18 && right - left <= 20, `${name}: intact 20px image`);
    }
    frames.set(name, { image, left: runs[0][0], right: runs[1][0] });
  }
  const initial = frames.get("a-initial");
  const bMid = frames.get("b-mid");
  assert.equal(initial.left, 44);
  assert.equal(initial.right, 452);
  near(frames.get("b-first").left, initial.left, "left group first shared frame");
  near(frames.get("b-first").right, initial.right, "right group first shared frame");
  between(bMid.left, initial.left, 156, "left group heads right toward its own B");
  between(bMid.right, initial.right, 340, "right group heads left toward its own B");
  assert.deepEqual(
    pixelAt(frames.get("b-first").image, 64, 134),
    [255, 229, 191, 255],
    "A still paints at the point where its outgoing control cannot be clicked",
  );
  for (const [from, to] of [
    ["before-reversal", "a-reversed"],
    ["a-reversing", "c-first"],
  ]) {
    for (const group of ["left", "right"]) {
      near(frames.get(to)[group], frames.get(from)[group], `${to}: ${group} continuity`);
    }
  }
  const settled = frames.get("c-settled");
  assert.equal(settled.left, 108);
  assert.equal(settled.right, 404);
  assert.deepEqual(pixelAt(settled.image, 230, 170), [24, 73, 155, 255]);
  assert.deepEqual(pixelAt(settled.image, 270, 200), bg, "no larger outgoing view remains");
  await assertCurrentActions(out, "b-first", "b");
  await assertCurrentActions(out, "b-mid", "b");
  await assertCurrentActions(out, "a-reversed", "a");
  await assertCurrentActions(out, "c-first", "c");
  await assertCurrentActions(out, "c-settled", "c");
  const disposed = await readShot(out, "disposed");
  assert.deepEqual(artworkRuns(disposed), []);
  assert.deepEqual(pixelAt(disposed, 64, 134), bg, "disposing the owner drops exit paint");
  const steps = await readSteps(out);
  assert.equal(getStep(steps, "settled-idle").result.nativeFrames, 0);
  assert.equal(getStep(steps, "disposed-idle").result.nativeFrames, 0);
});

test("anchored auto-height popup keeps shadow, input, and blur with the painted panel", async () => {
  const bundle = await build("projection-popup", { capabilities: { shellSurfaces: true } });
  const base = JSON.parse(await readFile(functionalProfile, "utf8"));
  const profile = path.join(temp.dir, "popup-profile.json");
  await writeJson(profile, {
    ...base,
    id: "projection-popup",
    surface: { ...base.surface, opaque: false, background: "#00000000" },
    fonts: {
      ...base.fonts,
      manifest: path.relative(
        temp.dir,
        path.resolve(path.dirname(functionalProfile), base.fonts.manifest),
      ),
    },
  });
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle,
    name: "projected-popup",
    profile,
    width: 360,
    height: 140,
    scale: 1,
    requiredCapabilities: ["pixels", "capture.transparent", "virtual-time", "surface.multiple"],
    steps: [
      { id: "output", op: "monitors.set", monitors: [monitor] },
      { id: "enable-blur", op: "setBackgroundBlurSupported", supported: true },
      click("open", "open-panel", "panel-bar"),
      advance("mount-panel", 20),
      capture("short", popup),
      click("grow", "toggle-height"),
      capture("grow-first", popup),
      advance("grow-tick", 100),
      capture("grow-mid", popup),
      pointerAt("outside-growing-panel", 92, 135, popup),
      pointerAt("still-visible", 92, 32, popup),
      pointerAt("shadow-is-not-input", 7, 32, popup),
      check("only-visible-action", "popup-status", "text", "Hits: 1, dismissed: 0"),
      advance("grow-rest", 1_800),
      capture("tall", popup),
      click("shrink", "toggle-height"),
      capture("shrink-first", popup),
      advance("shrink-tick", 100),
      capture("shrink-mid", popup),
      pointerAt("inside-shrinking-panel", 92, 105, popup),
      check("shrinking-action", "popup-status", "text", "Hits: 2, dismissed: 0"),
      advance("shrink-rest", 1_800),
      capture("short-again", popup),
      click("grow-before-dismiss", "toggle-height"),
      advance("dismiss-tick", 100),
      capture("dismissing", popup),
      { id: "compositor-dismiss", op: "popupDone", surface: popup },
      check("dismissed-without-tick", "popup-status", "text", "Hits: 2, dismissed: 1"),
      { id: "remaining-surfaces", op: "monitors.set", monitors: [monitor] },
      advance("dismissed-idle", 200),
    ],
  });
  const heights = new Map();
  let document;
  for (const name of [
    "short",
    "grow-first",
    "grow-mid",
    "tall",
    "shrink-first",
    "shrink-mid",
    "short-again",
    "dismissing",
  ]) {
    const artifact = `surfaces/${popup}/${name}`;
    const [image, frame] = await Promise.all([readShot(out, artifact), readFrame(out, artifact)]);
    document ??= frame.documentIdentity;
    assert.equal(frame.documentIdentity, document, `${name}: resize is not a remount`);
    const panel = inkBounds(image, panelColor, name);
    assert.equal(panel.top, 12, `${name}: panel stays inset from the anchor-side edge`);
    assert.equal(image.width, 184, `${name}: horizontal shadow bleed`);
    assert.ok(image.height >= panel.bottom + 12, `${name}: drawable retains bottom shadow bleed`);
    const shadowAlpha = pixelAt(image, 92, panel.bottom + 3)[3];
    assert.ok(shadowAlpha > 0 && shadowAlpha < 255, `${name}: shadow behind the painted panel`);
    assert.equal(pixelAt(image, 0, 0)[3], 0, `${name}: transparent outer corner`);
    const { x, y, width, height } = frame.windowGeometry;
    assert.deepEqual([x, y, width], [12, 12, 160], name);
    near(height, panel.bottom - panel.top, `${name}: window geometry follows presentation`);
    assert.ok(Array.isArray(frame.blurRegion) && frame.blurRegion.length > 0, `${name}: live blur`);
    const blurBottom = Math.max(...frame.blurRegion.map(strip => strip.y + strip.height));
    near(blurBottom, panel.bottom, `${name}: blur ends at the presented edge`);
    if (["short", "tall", "short-again"].includes(name)) {
      assert.equal(image.height, height + 24, `${name}: settled drawable fits panel and insets`);
      assert.equal(panel.bottom, height + 12, `${name}: settled geometry matches paint`);
    }
    heights.set(name, panel.bottom - panel.top);
  }
  assert.equal(heights.get("short"), 48);
  assert.equal(heights.get("grow-first"), 48);
  assert.equal(heights.get("tall"), 148);
  assert.equal(heights.get("shrink-first"), 148);
  assert.equal(heights.get("short-again"), 48);
  for (const name of ["grow-mid", "shrink-mid", "dismissing"]) {
    between(heights.get(name), 48, 148, `${name} painted height`);
  }
  const steps = await readSteps(out);
  for (const [id, accepted] of [
    ["outside-growing-panel", false],
    ["still-visible", true],
    ["shadow-is-not-input", false],
    ["inside-shrinking-panel", true],
  ]) {
    assert.equal(getStep(steps, id).result.inputRegionAccepted, accepted, id);
  }
  assert.deepEqual(getStep(steps, "remaining-surfaces").result.surfaces.toSorted(), [
    "main",
    "panel-bar",
  ]);
  assert.equal(getStep(steps, "dismissed-idle").result.nativeFrames, 0);
});

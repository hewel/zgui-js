import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { deflateSync } from "node:zlib";
import { test } from "bun:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode,
  getStep,
  pixelAt,
  readFrame,
  readMetrics,
  readPng,
  readSteps,
  readTree,
  runScenario,
  stepWorkCounts,
  workspaceRoot,
  writeJson,
} from "./harness.mjs";

const RED_PNG_PATH = path.join(workspaceRoot, "tests/preview/fixtures/red.png");

function crc32(bytes) {
  let crc = 0xffffffff;
  for (const byte of bytes) {
    crc ^= byte;
    for (let bit = 0; bit < 8; bit++) {
      crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
    }
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const typeBytes = Buffer.from(type, "ascii");
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length, 0);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(Buffer.concat([typeBytes, data])), 0);
  return Buffer.concat([len, typeBytes, data, crc]);
}

function solidRgbaPng(width, height, [r, g, b, a]) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // 8-bit depth
  ihdr[9] = 6; // RGBA
  const stride = 1 + width * 4;
  const raw = Buffer.alloc(stride * height);
  for (let y = 0; y < height; y++) {
    const rowStart = y * stride;
    raw[rowStart] = 0; // filter None
    for (let x = 0; x < width; x++) {
      const px = rowStart + 1 + x * 4;
      raw[px] = r;
      raw[px + 1] = g;
      raw[px + 2] = b;
      raw[px + 3] = a;
    }
  }
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    pngChunk("IHDR", ihdr),
    pngChunk("IDAT", deflateSync(raw)),
    pngChunk("IEND", Buffer.alloc(0)),
  ]);
}

function virtualListSource(itemCount) {
  return `
import { VirtualList, renderApp, scrollBy } from "@hewel/zgui";
import type { NativeNode, VirtualListController } from "@hewel/zgui";

export const hostApiVersion = 1;

const ITEM_COUNT = ${itemCount};
const ITEM_HEIGHT = 32;
const items = Array.from({ length: ITEM_COUNT }, (_, id) => ({ id, label: "Row " + id }));

export function mount(root: NativeNode) {
  return renderApp(() => {
    let scroller: NativeNode | undefined;
    let ctrl: VirtualListController | undefined;
    return (
      <column style={{ width: "640px", height: "420px", gap: "8px" }}>
        <row style={{ height: "32px", gap: "8px" }}>
          <control
            testId="jump-steady"
            style={{ width: "120px", height: "32px" }}
            onClick={() => ctrl?.scrollToIndex(10, { align: "start", behavior: "instant" })}
          >
            <label>Jump Steady</label>
          </control>
          <control
            testId="step-one-row"
            style={{ width: "120px", height: "32px" }}
            onClick={() => {
              if (scroller) scrollBy(scroller, { top: ITEM_HEIGHT, behavior: "instant" });
            }}
          >
            <label>Step Row</label>
          </control>
        </row>
        <VirtualList
          testId="vlist"
          ref={el => {
            scroller = el;
          }}
          each={items}
          itemHeight={ITEM_HEIGHT}
          overscan={3}
          initialHeight={320}
          controller={c => {
            ctrl = c;
          }}
          style={{ width: "360px", height: "320px" }}
        >
          {item => (
            <box testId={"row-" + item.id} style={{ height: "32px" }}>
              <label>{item.label}</label>
            </box>
          )}
        </VirtualList>
      </column>
    );
  }, root);
}
`;
}

const IMAGE_WALL_SOURCE = `
import { Image, Show, createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";

export const hostApiVersion = 1;

const TILES = Array.from({ length: 16 }, (_, i) => i);

export function mount(root: NativeNode) {
  return renderApp(() => {
    const [count, setCount] = createSignal(0);
    const [showDynamic, setShowDynamic] = createSignal(false);
    return (
      <column style={{ width: "480px", height: "320px", gap: "8px" }}>
        <row style={{ width: "160px", flexWrap: "wrap" }}>
          {TILES.map(i => (
            <Image
              testId={"img-" + i}
              src="assets/tile.png"
              style={{ width: "40px", height: "40px", objectFit: "cover" }}
            />
          ))}
        </row>
        <row style={{ height: "28px", gap: "8px", alignItems: "center" }}>
          <control
            testId="bump-label"
            style={{ width: "80px", height: "28px" }}
            onClick={() => setCount(c => c + 1)}
          >
            <label>Bump</label>
          </control>
          <label testId="counter">{count()}</label>
          <control
            testId="add-dynamic-img"
            style={{ width: "120px", height: "28px" }}
            onClick={() => setShowDynamic(true)}
          >
            <label>Add Image</label>
          </control>
        </row>
        <Show when={showDynamic()}>
          <Image
            testId="img-dynamic"
            src="assets/dynamic.png"
            style={{ width: "40px", height: "40px", objectFit: "cover" }}
          />
        </Show>
      </column>
    );
  }, root);
}
`;

const MULTI_SURFACE_SHELL_SOURCE = `
import { For, Image, LayerSurface, createSignal, renderShell, useMonitors } from "@hewel/zgui";
import { onControlMessage } from "@hewel/zgui-services";

export const hostApiVersion = 1;

export function mount() {
  return renderShell(() => {
    const monitors = useMonitors();
    const [bar1Count, setBar1Count] = createSignal(0);
    const [bar2Count] = createSignal(0);
    onControlMessage((args: readonly string[]) => {
      if (args[0] === "bump-bar-1") setBar1Count(c => c + 1);
      return undefined;
    });
    return (
      <For each={monitors()} keyed={m => m.id}>
        {monitor => (
          <LayerSurface
            name={"bar-" + monitor().id}
            output={monitor().id}
            layer="top"
            anchor={["top", "left", "right"]}
            height={36}
          >
            <row style={{ width: "100%", height: "36px", gap: "8px", alignItems: "center" }}>
              <Image
                testId={"icon-" + monitor().id}
                src="assets/tile.png"
                style={{ width: "24px", height: "24px", objectFit: "cover" }}
              />
              {monitor().id === "dp-1" ? (
                <>
                  <control
                    testId="inc-bar-1"
                    style={{ width: "64px", height: "28px" }}
                    onClick={() => setBar1Count(c => c + 1)}
                  >
                    <label>Inc</label>
                  </control>
                  <label testId="label-bar-1">{bar1Count()}</label>
                </>
              ) : (
                <label testId="label-bar-2">{bar2Count()}</label>
              )}
            </row>
          </LayerSurface>
        )}
      </For>
    );
  });
}
`;

test(
  "VirtualList 1k vs 10k scroll-by-1-row scales work with window delta, not total N",
  async () => {
    const temp = await createTempWorkspace("preview-work-vlist-");
    try {
      const runCase = async itemCount => {
        const name = `vlist-${itemCount}`;
        const bundle = await buildFixtureApp(
          path.join(temp.dir, `app-${name}`),
          name,
          virtualListSource(itemCount),
          { rawSource: true },
        );
        const { out } = await runScenario({
          projectDir: temp.dir,
          bundle,
          name,
          profile: functionalProfile,
          width: 640,
          height: 420,
          scale: 1,
          requiredCapabilities: ["pixels", "virtual-time"],
          steps: [
            { id: "settle-init", op: "settle" },
            {
              id: "jump-steady",
              op: "pointer.click",
              target: { surface: "main", testId: "jump-steady" },
              button: "primary",
            },
            { id: "settle-steady", op: "settle" },
            {
              id: "scroll-1-row",
              op: "pointer.click",
              target: { surface: "main", testId: "step-one-row" },
              button: "primary",
            },
            {
              id: "assert-evicted",
              op: "assert",
              target: { surface: "main", testId: "row-7" },
              check: { property: "exists", equals: false },
            },
            {
              id: "assert-first",
              op: "assert",
              target: { surface: "main", testId: "row-8" },
              check: { property: "exists", equals: true },
            },
            {
              id: "assert-in-window",
              op: "assert",
              target: { surface: "main", testId: "row-22" },
              check: { property: "exists", equals: true },
            },
            {
              id: "assert-entered",
              op: "assert",
              target: { surface: "main", testId: "row-23" },
              check: { property: "exists", equals: true },
            },
            { id: "capture-after", op: "capture", captureId: "after-step" },
          ],
        });
        const [steps, metrics, tree] = await Promise.all([
          readSteps(out),
          readMetrics(out),
          readTree(out, "after-step"),
        ]);
        return { steps, metrics, tree, scrollWork: stepWorkCounts(steps, "scroll-1-row") };
      };

      const run1k = await runCase(1000);
      const run10k = await runCase(10000);

      const w1k = run1k.scrollWork;
      const w10k = run10k.scrollWork;
      const m1k = run1k.metrics;
      const m10k = run10k.metrics;

      assert.equal(getNode(run1k.tree, "vlist").scrollMetrics.offsetY, 352);
      assert.equal(getNode(run10k.tree, "vlist").scrollMetrics.offsetY, 352);

      assert.ok(w1k.nodesCreated > 0 && w1k.nodesCreated <= 10, JSON.stringify(w1k));
      assert.equal(w10k.nodesCreated, w1k.nodesCreated, JSON.stringify({ w1k, w10k }));
      assert.equal(w1k.nodesRemoved, w1k.nodesCreated, JSON.stringify(w1k));
      assert.equal(w10k.nodesRemoved, w1k.nodesRemoved, JSON.stringify({ w1k, w10k }));
      assert.equal(w10k.bridgeCalls, w1k.bridgeCalls, JSON.stringify({ w1k, w10k }));
      assert.ok(w1k.bridgeCalls <= 30, JSON.stringify(w1k));
      assert.ok(w1k.docsMutated >= 1, JSON.stringify(w1k));
      assert.equal(w10k.docsMutated, w1k.docsMutated, JSON.stringify({ w1k, w10k }));
      assert.ok(w1k.bridgesEntered >= 1 && w1k.bridgesEntered <= 3, JSON.stringify(w1k));
      assert.equal(w10k.bridgesEntered, w1k.bridgesEntered, JSON.stringify({ w1k, w10k }));

      // Run-level invariance: 10x total N must not scale mount work.
      assert.equal(
        m10k.workCounts.nodesCreated,
        m1k.workCounts.nodesCreated,
        JSON.stringify({ m1k: m1k.workCounts, m10k: m10k.workCounts }),
      );

      assert.equal(m1k.availability.workCounts, true);
      assert.equal(m1k.availability.memoryLedger, true);
      assert.equal(m1k.memoryLedger.schemaVersion, 1);
      assert.equal(m10k.availability.workCounts, true);
      assert.equal(m10k.availability.memoryLedger, true);
      assert.equal(m10k.memoryLedger.schemaVersion, 1);
    } finally {
      await temp.cleanup();
    }
  },
  { timeout: 60000 },
);

test(
  "static 16-image wall skips second-pass scans and decodes on label update, while dynamic images still load",
  async () => {
    const temp = await createTempWorkspace("preview-work-images-");
    try {
      const redPng = await readFile(RED_PNG_PATH);
      const bluePng = solidRgbaPng(2, 2, [0, 0, 255, 255]);
      const bundle = await buildFixtureApp(
        path.join(temp.dir, "app-image-wall"),
        "image-wall",
        IMAGE_WALL_SOURCE,
        { rawSource: true, assets: { "tile.png": redPng, "dynamic.png": bluePng } },
      );

      const { out } = await runScenario({
        projectDir: temp.dir,
        bundle,
        name: "image-wall",
        profile: functionalProfile,
        width: 480,
        height: 320,
        scale: 1,
        requiredCapabilities: ["pixels", "assets.native-readiness", "virtual-time"],
        steps: [
          { id: "capture-init", op: "capture", captureId: "initial-wall" },
          {
            id: "update-label",
            op: "pointer.click",
            target: { surface: "main", testId: "bump-label" },
            button: "primary",
          },
          {
            id: "assert-counter",
            op: "assert",
            target: { surface: "main", testId: "counter" },
            check: { property: "text", equals: "1" },
          },
          { id: "capture-after", op: "capture", captureId: "after-label" },
          {
            id: "add-dynamic-img",
            op: "pointer.click",
            target: { surface: "main", testId: "add-dynamic-img" },
            button: "primary",
          },
          { id: "capture-dynamic", op: "capture", captureId: "after-dynamic" },
        ],
      });

      const [steps, metrics, frameInit, frameDyn, treeAfterLabel, treeDyn, pngAfterLabel, pngDyn] =
        await Promise.all([
          readSteps(out),
          readMetrics(out),
          readFrame(out, "initial-wall"),
          readFrame(out, "after-dynamic"),
          readTree(out, "after-label"),
          readTree(out, "after-dynamic"),
          readPng(path.join(out, "captures/after-label.png")),
          readPng(path.join(out, "captures/after-dynamic.png")),
        ]);

      assert.equal(frameInit.readiness.requiredAssetsReady, true);
      assert.equal(frameDyn.readiness.requiredAssetsReady, true);

      const w = stepWorkCounts(steps, "update-label");
      assert.ok(metrics.workCounts.imageDecodesKicked >= 1, JSON.stringify(metrics.workCounts));
      assert.equal(w.imageDecodesKicked, 0, JSON.stringify(w));
      assert.equal(w.imageProbesKicked, 0, JSON.stringify(w));
      assert.equal(w.imageSecondPassScans, 0, JSON.stringify(w));
      assert.ok(w.imageDemandScans >= 1, JSON.stringify(w));
      assert.equal(w.nodesCreated, 0, JSON.stringify(w));
      assert.equal(w.nodesRemoved, 0, JSON.stringify(w));
      assert.equal(w.docsMutated, 1, JSON.stringify(w));
      assert.ok(w.bridgesEntered >= 1 && w.bridgesEntered <= 2, JSON.stringify(w));

      // Verify dynamically added image still decodes and paints blue without blank-frame regression.
      const wAdd = stepWorkCounts(steps, "add-dynamic-img");
      const wCapDyn = stepWorkCounts(steps, "capture-dynamic");
      assert.ok(
        wAdd.imageDecodesKicked + wCapDyn.imageDecodesKicked >= 1,
        JSON.stringify({ wAdd, wCapDyn }),
      );
      const tileBounds = getNode(treeAfterLabel, "img-0").boundsDevice;
      assert.deepEqual(
        pixelAt(
          pngAfterLabel,
          Math.round(tileBounds.x + tileBounds.width / 2),
          Math.round(tileBounds.y + tileBounds.height / 2),
        ),
        [255, 0, 0, 255],
      );
      const dynBounds = getNode(treeDyn, "img-dynamic").boundsDevice;
      assert.deepEqual(
        pixelAt(
          pngDyn,
          Math.round(dynBounds.x + dynBounds.width / 2),
          Math.round(dynBounds.y + dynBounds.height / 2),
        ),
        [0, 0, 255, 255],
      );

      assert.equal(metrics.availability.memoryLedger, true);
      assert.equal(metrics.memoryLedger.schemaVersion, 1);
      assert.ok(
        metrics.memoryLedger.cpu.encodedUniqueBytes >= redPng.byteLength + bluePng.byteLength,
        JSON.stringify(metrics.memoryLedger.cpu),
      );
    } finally {
      await temp.cleanup();
    }
  },
  { timeout: 60000 },
);

test(
  "multi-surface shell update skips undamaged sibling surface, avoids monitor rebuilds, and deduplicates shared ledger memory",
  async () => {
    const temp = await createTempWorkspace("preview-work-shell-");
    try {
      const redPng = await readFile(RED_PNG_PATH);
      const baseProfile = JSON.parse(await readFile(functionalProfile, "utf8"));
      const shellProfile = path.join(temp.dir, "shell-profile.json");
      const manifest = path.resolve(path.dirname(functionalProfile), baseProfile.fonts.manifest);
      await writeJson(shellProfile, {
        ...baseProfile,
        pureShell: true,
        fonts: {
          ...baseProfile.fonts,
          manifest: path.relative(path.dirname(shellProfile), manifest),
        },
      });

      const controlFixture = path.join(temp.dir, "control-fixture.json");
      await writeJson(controlFixture, {
        schemaVersion: 1,
        id: "shell-control",
        services: { control: {} },
        events: [],
      });

      const bundle = await buildFixtureApp(
        path.join(temp.dir, "app-multi-shell"),
        "multi-shell",
        MULTI_SURFACE_SHELL_SOURCE,
        {
          rawSource: true,
          assets: { "tile.png": redPng },
          capabilities: { shellSurfaces: true, controlChannel: true },
        },
      );

      const { out } = await runScenario({
        projectDir: temp.dir,
        bundle,
        name: "multi-surface-shell",
        profile: shellProfile,
        fixture: controlFixture,
        requiredCapabilities: ["pixels", "surface.multiple", "services.fixtures", "virtual-time"],
        steps: [
          {
            id: "set-monitors",
            op: "monitors.set",
            monitors: [
              {
                id: "dp-1",
                name: "DP-1",
                x: 0,
                y: 0,
                width: 640,
                height: 360,
                scale: 1,
                refreshRateMilliHz: 60000,
              },
              {
                id: "dp-2",
                name: "DP-2",
                x: 640,
                y: 0,
                width: 640,
                height: 360,
                scale: 1,
                refreshRateMilliHz: 60000,
              },
            ],
          },
          { id: "cap-bar-1", op: "capture", captureId: "bar-1-init", surface: "bar-dp-1" },
          { id: "cap-bar-2", op: "capture", captureId: "bar-2-init", surface: "bar-dp-2" },
          {
            id: "click-bar-1",
            op: "pointer.click",
            target: { surface: "bar-dp-1", testId: "inc-bar-1" },
            button: "primary",
          },
          {
            id: "assert-bar-1",
            op: "assert",
            target: { surface: "bar-dp-1", testId: "label-bar-1" },
            check: { property: "text", equals: "1" },
          },
          {
            id: "assert-bar-2",
            op: "assert",
            target: { surface: "bar-dp-2", testId: "label-bar-2" },
            check: { property: "text", equals: "0" },
          },
          {
            id: "control-bar-1",
            op: "service.emit",
            channel: "control.message",
            value: { args: ["bump-bar-1"], reply: { text: "" } },
          },
          {
            id: "assert-bar-1-ctrl",
            op: "assert",
            target: { surface: "bar-dp-1", testId: "label-bar-1" },
            check: { property: "text", equals: "2" },
          },
        ],
      });

      const [steps, metrics, frameBar1, frameBar2, treeBar1, treeBar2, pngBar1, pngBar2] =
        await Promise.all([
          readSteps(out),
          readMetrics(out),
          readFrame(out, "surfaces/bar-dp-1/bar-1-init"),
          readFrame(out, "surfaces/bar-dp-2/bar-2-init"),
          readTree(out, "surfaces/bar-dp-1/bar-1-init"),
          readTree(out, "surfaces/bar-dp-2/bar-2-init"),
          readPng(path.join(out, "captures/surfaces/bar-dp-1/bar-1-init.png")),
          readPng(path.join(out, "captures/surfaces/bar-dp-2/bar-2-init.png")),
        ]);

      assert.equal(frameBar1.readiness.requiredAssetsReady, true);
      assert.equal(frameBar2.readiness.requiredAssetsReady, true);
      for (const [tree, png, testId] of [
        [treeBar1, pngBar1, "icon-dp-1"],
        [treeBar2, pngBar2, "icon-dp-2"],
      ]) {
        const iconBounds = getNode(tree, testId).boundsDevice;
        assert.deepEqual(
          pixelAt(
            png,
            Math.round(iconBounds.x + iconBounds.width / 2),
            Math.round(iconBounds.y + iconBounds.height / 2),
          ),
          [255, 0, 0, 255],
        );
      }

      assert.equal(stepWorkCounts(steps, "set-monitors").monitorTopologyRebuilds, 1);

      const wClick = stepWorkCounts(steps, "click-bar-1");
      assert.ok((wClick.surfacesPresented["bar-dp-1"] ?? 0) >= 1, JSON.stringify(wClick));
      assert.equal(wClick.surfacesPresented["bar-dp-2"] ?? 0, 0, JSON.stringify(wClick));
      assert.equal(
        getStep(steps, "click-bar-1").telemetry.frames.filter(f => f.surface === "bar-dp-2").length,
        0,
      );
      assert.equal(wClick.docsMutated, 1, JSON.stringify(wClick));
      assert.equal(wClick.monitorTopologyRebuilds, 0, JSON.stringify(wClick));
      assert.ok(wClick.bridgesEntered >= 1 && wClick.bridgesEntered <= 2, JSON.stringify(wClick));

      const wCtrl = stepWorkCounts(steps, "control-bar-1");
      assert.ok((wCtrl.surfacesPresented["bar-dp-1"] ?? 0) >= 1, JSON.stringify(wCtrl));
      assert.equal(wCtrl.surfacesPresented["bar-dp-2"] ?? 0, 0, JSON.stringify(wCtrl));
      assert.equal(wCtrl.docsMutated, 1, JSON.stringify(wCtrl));
      assert.equal(wCtrl.monitorTopologyRebuilds, 0, JSON.stringify(wCtrl));
      assert.ok(wCtrl.bridgesEntered >= 1 && wCtrl.bridgesEntered <= 2, JSON.stringify(wCtrl));

      // Cross-surface MemoryLedger checks: both surfaces present, GPU tracked, shared encoded asset deduped.
      const ledger = metrics.memoryLedger;
      assert.equal(metrics.availability.memoryLedger, true);
      assert.equal(ledger.schemaVersion, 1);
      assert.ok(ledger.surfaces.length >= 2, JSON.stringify(ledger.surfaces));
      assert.ok(ledger.gpu.totalDeviceBytes > 0, JSON.stringify(ledger.gpu));
      assert.ok(ledger.gpu.totalDeviceBytes < 6_000_000, JSON.stringify(ledger.gpu));
      assert.ok(
        ledger.gpu.atlasesBytes > 0 && ledger.gpu.atlasesBytes <= 1_048_576,
        JSON.stringify(ledger.gpu),
      );
      for (const s of ledger.surfaces) {
        assert.ok(s.gpu.atlasesBytes > 0 && s.gpu.atlasesBytes <= 524_288, JSON.stringify(s));
      }
      assert.ok(
        ledger.gpu.atlasLogical.textures >= 2 && ledger.gpu.atlasLogical.textures <= 4,
        JSON.stringify(ledger.gpu.atlasLogical),
      );
      assert.equal(
        ledger.gpu.totalDeviceBytes,
        ledger.surfaces.reduce((sum, s) => sum + s.gpu.totalDeviceBytes, 0),
        JSON.stringify(ledger.gpu),
      );
      assert.equal(ledger.cpu.encodedUniqueBytes, redPng.byteLength, JSON.stringify(ledger.cpu));
      assert.equal(
        ledger.cpu.encodedRawSurfaceSumBytes,
        redPng.byteLength * ledger.surfaces.length,
        JSON.stringify(ledger.cpu),
      );
      assert.equal(
        ledger.cpu.sharedDedupSavingsBytes,
        ledger.cpu.encodedRawSurfaceSumBytes - ledger.cpu.encodedUniqueBytes,
        JSON.stringify(ledger.cpu),
      );
      assert.ok(ledger.cpu.sharedDedupSavingsBytes > 0, JSON.stringify(ledger.cpu));
      assert.equal(
        ledger.cpu.totalTrackedBytes,
        ledger.cpu.encodedUniqueBytes +
          ledger.cpu.legacyRegisteredBytes +
          ledger.cpu.decodedImages.residentBytes +
          ledger.cpu.inFlightQueuedDecodedBytes +
          ledger.cpu.paintChunks.residentBytes +
          ledger.cpu.frameStreamsCpuBytes,
        JSON.stringify(ledger.cpu),
      );
    } finally {
      await temp.cleanup();
    }
  },
  { timeout: 60000 },
);

import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";

function countSubtree(node) {
  let count = 1;
  for (const child of node.children) count += countSubtree(child);
  return count;
}

test("VirtualList mounts only the visible slice for 10,000 items and slides cleanly as scrollPosition changes", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualList, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";

    const [items, setItems] = createSignal(Array.from({ length: 10000 }, (_, i) => ({ id: i, label: "Row " + i })));
    export { setItems };

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <VirtualList
          testId="vlist"
          each={items()}
          itemHeight={40}
          gap={0}
          overscan={2}
          initialHeight={200}
          keyed={item => item.id}
          fallback={<text testId="empty">No items</text>}
        >
          {(item, index) => <text testId={"row-" + index()}>{item().label}</text>}
        </VirtualList>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));
  // 200px viewport / 40px row = 5 visible rows + 1 + 2*overscan(2) = 10 rows mounted out of 10,000!
  assert.ok(h.byTestId("row-0"), "row 0 should be mounted");
  assert.ok(h.byTestId("row-5"), "row 5 should be mounted");
  assert.equal(h.byTestId("row-500"), undefined, "far offscreen row 500 must NOT be mounted");
  assert.ok(
    countSubtree(root) < 40,
    `expected <40 attached nodes for 10,000 items, got ${countSubtree(root)}`,
  );

  // Simulate scrolling down to y = 4000 (row 100).
  const scroller = h.byTestId("vlist");
  const observer = h.geometry.find(
    record => record.active && record.node === scroller && record.kind === "scrollPosition",
  );
  assert.ok(observer, "VirtualList must subscribe to scrollPosition geometry");
  h.runTurn(() =>
    observer.callback({
      offset: { x: 0, y: 4000 },
      contentSize: { width: 400, height: 400000 },
      scrollport: { width: 400, height: 200 },
    }),
  );
  assert.equal(h.byTestId("row-0"), undefined, "row 0 unmounts after scrolling to row 100");
  assert.ok(h.byTestId("row-100"), "row 100 mounts after scrolling to y=4000");
  assert.ok(h.byTestId("row-104"), "row 104 mounts in visible window");
  assert.ok(
    countSubtree(root) < 40,
    `attached node count stays bounded after scrolling: ${countSubtree(root)}`,
  );

  // Updating an item with the same key reactively updates its mounted text without losing scroll window.
  h.runTurn(() =>
    mod.setItems(prev =>
      prev.map((it, idx) => (idx === 100 ? { id: 100, label: "Updated 100" } : it)),
    ),
  );
  assert.equal(h.host.getTextContent(h.byTestId("row-100")), "Updated 100");

  // Shrinking the list while scrolled down clamps immediately into the valid slice.
  h.runTurn(() =>
    mod.setItems([
      { id: 1, label: "Only 1" },
      { id: 2, label: "Only 2" },
    ]),
  );
  assert.ok(h.byTestId("row-0"), "row 0 should appear immediately when list shrinks");
  assert.equal(h.host.getTextContent(h.byTestId("row-0")), "Only 1");

  // Emptying items renders fallback cleanly.
  h.runTurn(() => mod.setItems([]));
  assert.ok(h.byTestId("empty"), "empty list renders fallback");
});

test("VirtualGrid mounts only visible rows of columns for 2,000 tiles and reacts to scrollport resize", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualGrid, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";

    const tiles = Array.from({ length: 2000 }, (_, i) => i);

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <VirtualGrid
          testId="vgrid"
          each={tiles}
          itemHeight={50}
          minColumnWidth={100}
          gap={10}
          overscan={1}
          initialWidth={320}
          initialHeight={150}
        >
          {(tile, index) => <box testId={"tile-" + index()}><text>{String(tile)}</text></box>}
        </VirtualGrid>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));
  // 320px width with 100px minWidth + 10px gap => 3 columns; ~6 visible rows => ~18 tiles out of 2,000.
  assert.ok(h.byTestId("tile-0"));
  assert.equal(h.byTestId("tile-1000"), undefined);
  assert.ok(
    countSubtree(root) < 80,
    `expected <80 attached nodes for 2,000 tiles, got ${countSubtree(root)}`,
  );

  // Scroll to row 100 (stride = 60px -> y = 6000 -> tile 300).
  const scroller = h.byTestId("vgrid");
  const observer = h.geometry.find(
    record => record.active && record.node === scroller && record.kind === "scrollPosition",
  );
  assert.ok(observer);
  h.runTurn(() =>
    observer.callback({
      offset: { x: 0, y: 6000 },
      contentSize: { width: 320, height: 40000 },
      scrollport: { width: 320, height: 150 },
    }),
  );
  assert.equal(h.byTestId("tile-0"), undefined);
  assert.ok(h.byTestId("tile-300"), "tile 300 mounts when scrolled to row 100");
  assert.ok(
    countSubtree(root) < 80,
    `attached node count stays bounded after scrolling: ${countSubtree(root)}`,
  );
});

test("scrollTo/scrollBy/scrollIntoView respect reducedMotion and VirtualList/VirtualGrid controller.scrollToIndex jumps cleanly (#55)", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualGrid, VirtualList, createSignal, renderApp, scrollBy, scrollIntoView, scrollTo, setReducedMotion } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";

    const rows = Array.from({ length: 500 }, (_, i) => ({ id: i, label: "Row " + i }));
    const tiles = Array.from({ length: 400 }, (_, i) => i);
    let listCtrl: VirtualListController | null = null;
    let gridCtrl: VirtualListController | null = null;
    const [plainScroll, setPlainScroll] = createSignal<NativeNode | null>(null);
    const [headingNode, setHeadingNode] = createSignal<NativeNode | null>(null);

    export { setReducedMotion };
    export function jumpList(index: number, align: "auto" | "start" | "center" | "end", behavior: "instant" | "smooth") {
      listCtrl?.scrollToIndex(index, { align, behavior });
    }
    export function jumpGrid(index: number, align: "auto" | "start" | "center" | "end") {
      gridCtrl?.scrollToIndex(index, { align, behavior: "instant" });
    }
    export function drivePlain(behavior: "instant" | "smooth") {
      scrollTo(plainScroll, { top: 240, behavior });
      scrollBy(plainScroll, { top: 40, left: 10, behavior });
      scrollIntoView(headingNode, { block: "start", behavior });
    }

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <column>
          <scroll testId="plain-scroll" ref={setPlainScroll}>
            <text testId="heading" ref={setHeadingNode}>Heading</text>
          </scroll>
          <VirtualList
            testId="vlist"
            each={rows}
            itemHeight={40}
            gap={4}
            overscan={1}
            initialHeight={200}
            controller={ctrl => { listCtrl = ctrl; }}
          >
            {(row, idx) => <text testId={"row-" + idx()}>{row.label}</text>}
          </VirtualList>
          <VirtualGrid
            testId="vgrid"
            each={tiles}
            itemHeight={50}
            columns={4}
            gap={10}
            overscan={1}
            initialWidth={400}
            initialHeight={150}
            controller={ctrl => { gridCtrl = ctrl; }}
          >
            {(tile, idx) => <text testId={"tile-" + idx()}>{String(tile)}</text>}
          </VirtualGrid>
        </column>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  dispose = h.runTurn(() => mod.mount(h.makeNode("root")));
  const plain = h.byTestId("plain-scroll");
  const heading = h.byTestId("heading");

  h.runTurn(() => mod.drivePlain("smooth"));
  assert.deepEqual(h.scrollCommands.slice(-3), [
    { kind: "scrollTo", node: plain, left: null, top: 240, behavior: "smooth" },
    { kind: "scrollBy", node: plain, left: 10, top: 40, behavior: "smooth" },
    { kind: "scrollIntoView", node: heading, block: "start", behavior: "smooth" },
  ]);

  // Under reduced motion, smooth downgrades to instant automatically.
  h.runTurn(() => mod.setReducedMotion(true));
  h.runTurn(() => mod.drivePlain("smooth"));
  assert.deepEqual(h.scrollCommands.slice(-3), [
    { kind: "scrollTo", node: plain, left: null, top: 240, behavior: "instant" },
    { kind: "scrollBy", node: plain, left: 10, top: 40, behavior: "instant" },
    { kind: "scrollIntoView", node: heading, block: "start", behavior: "instant" },
  ]);
  h.runTurn(() => mod.setReducedMotion(null));
  h.emitReducedMotion(true);
  h.runTurn(() => mod.drivePlain("smooth"));
  assert.equal(
    h.scrollCommands.at(-1).behavior,
    "instant",
    "host reducedMotion also downgrades smooth",
  );
  h.emitReducedMotion(false);

  // VirtualList.scrollToIndex(100, start): stride = 44 -> top = 4400, mounts row-100 immediately.
  h.runTurn(() => mod.jumpList(100, "start", "instant"));
  assert.equal(h.scrollCommands.at(-1).top, 4400);
  assert.ok(h.byTestId("row-100"), "row-100 mounts immediately on instant scrollToIndex");
  assert.equal(h.byTestId("row-0"), undefined, "row-0 unmounts after jump");

  // VirtualGrid.scrollToIndex(80, start): 4 cols -> row 20, stride = 60 -> top = 1200, mounts tile-80.
  h.runTurn(() => mod.jumpGrid(80, "start"));
  assert.equal(h.scrollCommands.at(-1).top, 1200);
  assert.ok(h.byTestId("tile-80"), "tile-80 mounts immediately on VirtualGrid scrollToIndex");
});

test("measured VirtualList validates its sizing and retains measured offsets across keyed data changes", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualList, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";
    const [items, update] = createSignal(Array.from({ length: 50000 }, (_, id) => ({ id })));
    let controller: VirtualListController;
    export const jump = (index: number) => controller.scrollToIndex(index, { align: "start" });
    export const shorten = () => update([{ id: 2 }, { id: 1 }, { id: 0 }, { id: 3 }]);
    export const invalid = (sizes: object) => Reflect.apply(VirtualList, undefined, [{ ...sizes, each: [], children: () => null }]);
    export function mount(root: NativeNode) {
      return renderApp(() => (
        <VirtualList each={items()} estimatedItemHeight={20} gap={4} initialHeight={24} overscan={1}
          keyed={row => row.id} controller={handle => { controller = handle; }}>
          {row => <text testId={"measured-" + row().id}>{row().id}</text>}
        </VirtualList>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    dispose?.();
    delete globalThis.__zgui;
  });

  for (const sizes of [{}, { itemHeight: 20, estimatedItemHeight: 20 }]) {
    assert.throws(() => mod.invalid(sizes), TypeError);
  }
  for (const estimatedItemHeight of [0, -1, Infinity, NaN]) {
    assert.throws(() => mod.invalid({ estimatedItemHeight }), RangeError);
  }

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));
  const row = h.byTestId("measured-0");
  const geometry = h.geometry.find(
    lease => lease.active && lease.kind === "borderBox" && lease.node.children.includes(row),
  );
  assert.ok(geometry, "mounted row delivers border-box measurements");
  geometry.emit({ x: 0, y: 0, width: 200, height: 60 });

  h.runTurn(() => mod.jump(49_000));
  assert.equal(h.scrollCommands.at(-1).top, 1_176_040);
  assert.ok(h.byTestId("measured-49000"));
  assert.equal(h.byTestId("measured-0"), undefined);
  assert.ok(countSubtree(root) < 30);
  assert.equal(geometry.active, false, "row observation follows the recycled mount");

  h.runTurn(() => mod.shorten());
  h.runTurn(() => mod.jump(3));
  assert.equal(h.scrollCommands.at(-1).top, 108, "row 0 carries its measured height to index 2");
});

function parsePx(value) {
  if (typeof value !== "string") return 0;
  const parsed = Number.parseFloat(value);
  return Number.isFinite(parsed) ? parsed : 0;
}

function paneOffsets(scroller) {
  const pane = scroller.children[0];
  const style = pane?.props.get("style") ?? {};
  const lead = parsePx(style["padding-top"]) + parsePx(style["margin-top"]);
  const trail = parsePx(style["padding-bottom"]) + parsePx(style["margin-bottom"]);
  return { pane, style, lead, trail };
}

test("VirtualList and VirtualGrid compress extents past 4,000,000px with smooth sub-row scrolling", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualGrid, VirtualList, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";

    const rows = Array.from({ length: 200_000 }, (_, i) => i);
    const tiles = Array.from({ length: 200_000 }, (_, i) => i);
    let listCtrl: VirtualListController | null = null;
    let gridCtrl: VirtualListController | null = null;

    export function jumpList(index: number, align: "start" | "end") {
      listCtrl?.scrollToIndex(index, { align, behavior: "instant" });
    }
    export function jumpGrid(index: number, align: "start" | "end") {
      gridCtrl?.scrollToIndex(index, { align, behavior: "instant" });
    }

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <column>
          <VirtualList
            testId="compressed-list"
            each={rows}
            itemHeight={50}
            gap={2}
            overscan={2}
            initialHeight={400}
            controller={ctrl => { listCtrl = ctrl; }}
          >
            {(item, index) => <text testId={"crow-" + index()}>{String(item)}</text>}
          </VirtualList>
          <VirtualGrid
            testId="compressed-grid"
            each={tiles}
            itemHeight={50}
            columns={2}
            gap={0}
            overscan={1}
            initialWidth={400}
            initialHeight={400}
            controller={ctrl => { gridCtrl = ctrl; }}
          >
            {(item, index) => <text testId={"ctile-" + index()}>{String(item)}</text>}
          </VirtualGrid>
        </column>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));

  const list = h.byTestId("compressed-list");
  const listObs = h.geometry.find(
    record => record.active && record.node === list && record.kind === "scrollPosition",
  );
  assert.ok(listObs, "compressed VirtualList must subscribe to scrollPosition");

  // Full logical height = 200_000 * 52 - 2 = 10_399_998 > 4_000_000.
  const initialPane = paneOffsets(list);
  const initialCount = initialPane.pane.children.length;
  const initialExtent = initialPane.lead + (initialCount * 52 - 2) + initialPane.trail;
  assert.ok(
    Math.abs(initialExtent - 4_000_000) < 1,
    `compressed VirtualList extent must stay capped at 4,000,000px, got ${initialExtent}`,
  );

  // Quarter-pixel physical steps advance content smoothly by fractions of a row and use negative
  // margin-top when overscan extends above the top of the compressed extent.
  const firstRowIndex = () => {
    const firstChild = list.children[0].children[0];
    return Number(firstChild.props.get("testId").slice("crow-".length));
  };
  let offset = 0;
  let prevFirst = firstRowIndex();
  let prevAt = paneOffsets(list).lead - offset;
  let smoothSteps = 0;
  let sawNegativeMarginTop = false;
  for (let i = 0; i < 40; i += 1) {
    offset += 0.25;
    h.runTurn(() =>
      listObs.callback({
        offset: { x: 0, y: offset },
        contentSize: { width: 400, height: 4_000_000 },
        scrollport: { width: 400, height: 400 },
      }),
    );
    const { lead, style } = paneOffsets(list);
    if (parsePx(style["margin-top"]) < 0) sawNegativeMarginTop = true;
    const nextFirst = firstRowIndex();
    const nextAt = lead - offset;
    const carried = (nextFirst - prevFirst) * 52;
    const moved = prevAt - (nextAt - carried);
    assert.ok(
      moved > 0 && moved < 52 / 4,
      `expected sub-row movement for 0.25px scroll step, got ${moved}px`,
    );
    smoothSteps += 1;
    prevFirst = nextFirst;
    prevAt = nextAt;
  }
  assert.equal(smoothSteps, 40);

  // Move to physical y = 50px (logical ~130px -> anchor=2, first=0 -> lead = 50 - 130 = -80px).
  h.runTurn(() =>
    listObs.callback({
      offset: { x: 0, y: 50 },
      contentSize: { width: 400, height: 4_000_000 },
      scrollport: { width: 400, height: 400 },
    }),
  );
  if (parsePx(paneOffsets(list).style["margin-top"]) < 0) sawNegativeMarginTop = true;
  assert.ok(
    sawNegativeMarginTop,
    "near-start compressed list must express negative lead via margin-top",
  );

  // Bottom of the compressed extent reaches the exact last row flush at 4,000,000px.
  const maxPhysical = 4_000_000 - 400;
  h.runTurn(() =>
    listObs.callback({
      offset: { x: 0, y: maxPhysical },
      contentSize: { width: 400, height: 4_000_000 },
      scrollport: { width: 400, height: 400 },
    }),
  );
  assert.ok(h.byTestId("crow-199999"), "last row must mount at the bottom of compressed scroll");
  const bottomPane = paneOffsets(list);
  const bottomEdge = bottomPane.lead + (bottomPane.pane.children.length * 52 - 2);
  assert.ok(
    Math.abs(bottomEdge - 4_000_000) < 1,
    `last row bottom edge must land at 4,000,000px, got ${bottomEdge}`,
  );

  // scrollToIndex maps logical row offsets into compressed physical scroll space.
  h.runTurn(() => mod.jumpList(100_000, "start"));
  const expectedMidTop = ((100_000 * 52) / (10_399_998 - 400)) * maxPhysical;
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - expectedMidTop) < 1,
    `expected compressed mid jump ~${expectedMidTop}, got ${h.scrollCommands.at(-1).top}`,
  );
  assert.ok(h.byTestId("crow-100000"), "row 100,000 must mount immediately on compressed jump");

  h.runTurn(() => mod.jumpList(199_999, "end"));
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - maxPhysical) < 1,
    `expected end jump to ${maxPhysical}, got ${h.scrollCommands.at(-1).top}`,
  );
  assert.ok(h.byTestId("crow-199999"));

  // VirtualGrid (100,000 rows * 50px = 5,000,000px > 4,000,000px) uses the same compression.
  const grid = h.byTestId("compressed-grid");
  const gridObs = h.geometry.find(
    record => record.active && record.node === grid && record.kind === "scrollPosition",
  );
  assert.ok(gridObs);
  const gridInit = paneOffsets(grid);
  const gridExtent = gridInit.lead + gridInit.pane.children.length * 50 + gridInit.trail;
  assert.ok(
    Math.abs(gridExtent - 4_000_000) < 1,
    `compressed VirtualGrid extent must stay capped at 4,000,000px, got ${gridExtent}`,
  );
  h.runTurn(() =>
    gridObs.callback({
      offset: { x: 0, y: maxPhysical },
      contentSize: { width: 400, height: 4_000_000 },
      scrollport: { width: 400, height: 400 },
    }),
  );
  assert.ok(h.byTestId("ctile-199999"), "last tile must mount at bottom of compressed VirtualGrid");

  h.runTurn(() => mod.jumpGrid(150_000, "start"));
  const expectedGridTop = ((75_000 * 50) / (5_000_000 - 400)) * maxPhysical;
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - expectedGridTop) < 1,
    `expected compressed grid jump ~${expectedGridTop}, got ${h.scrollCommands.at(-1).top}`,
  );
  assert.ok(h.byTestId("ctile-150000"), "tile 150,000 must mount on compressed VirtualGrid jump");
});

test("measured VirtualList compresses past 4,000,000px with sub-row scroll, bottom reach, and scaled scroll anchoring", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualList, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";

    const items = Array.from({ length: 100_000 }, (_, id) => ({ id }));
    let ctrl: VirtualListController | null = null;
    export const jump = (index: number, align: "start" | "end") =>
      ctrl?.scrollToIndex(index, { align, behavior: "instant" });

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <VirtualList
          testId="measured-compressed"
          each={items}
          estimatedItemHeight={50}
          gap={4}
          initialHeight={400}
          overscan={2}
          keyed={row => row.id}
          controller={handle => { ctrl = handle; }}
        >
          {row => <text testId={"mc-" + row().id}>{String(row().id)}</text>}
        </VirtualList>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));

  // Full logical height = 100_000 * 54 - 4 = 5_399_996 > 4_000_000.
  const scroller = h.byTestId("measured-compressed");
  const obs = h.geometry.find(
    record => record.active && record.node === scroller && record.kind === "scrollPosition",
  );
  assert.ok(obs);
  const maxPhysical = 4_000_000 - 400;

  const initPane = paneOffsets(scroller);
  const initBody = initPane.pane.children.length * 54 - 4;
  assert.ok(
    Math.abs(initPane.lead + initBody + initPane.trail - 4_000_000) < 1,
    `compressed measured VirtualList extent must stay capped at 4,000,000px`,
  );

  // Reach the exact bottom row at maxPhysical.
  h.runTurn(() =>
    obs.callback({
      offset: { x: 0, y: maxPhysical },
      contentSize: { width: 400, height: 4_000_000 },
      scrollport: { width: 400, height: 400 },
    }),
  );
  assert.ok(h.byTestId("mc-99999"), "last measured row must mount at compressed bottom");

  // Jump to index 50,000 (logical 2,700,000).
  h.runTurn(() => mod.jump(50_000, "start"));
  const expectedMidTop = ((50_000 * 54) / (5_399_996 - 400)) * maxPhysical;
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - expectedMidTop) < 1,
    `expected compressed measured jump ~${expectedMidTop}, got ${h.scrollCommands.at(-1).top}`,
  );
  assert.ok(h.byTestId("mc-50000"));
  assert.ok(h.byTestId("mc-49999"), "overscan row 49,999 above anchor must mount");

  // Grow overscan row 49,999 (above anchor 50,000) by +100px: scroll anchoring must adjust
  // physical scrollTop by the compressed ratio (~+37px), not raw +100px.
  const aboveText = h.byTestId("mc-49999");
  const aboveObs = h.geometry.find(
    lease => lease.active && lease.kind === "borderBox" && lease.node.children.includes(aboveText),
  );
  assert.ok(aboveObs, "row 49,999 must observe borderBox");
  aboveObs.emit({ x: 0, y: 0, width: 400, height: 150 });
  const expectedAnchoredTop = ((50_000 * 54 + 100) / (5_399_996 + 100 - 400)) * maxPhysical;
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - expectedAnchoredTop) < 1,
    `expected compressed scroll anchor ~${expectedAnchoredTop}, got ${h.scrollCommands.at(-1).top}`,
  );

  // Sample anchor row 50,000 at its estimated height (clears pending jump), then grow row 50,001
  // (below anchor) by +500px: under compression, physical scrollTop must still remap so the
  // anchor's logical offset (50,000 * 54 + 100) stays pinned instead of drifting with the ratio.
  const anchorText = h.byTestId("mc-50000");
  const anchorObs = h.geometry.find(
    lease => lease.active && lease.kind === "borderBox" && lease.node.children.includes(anchorText),
  );
  assert.ok(anchorObs, "anchor row 50,000 must observe borderBox");
  anchorObs.emit({ x: 0, y: 0, width: 400, height: 50 });

  const belowText = h.byTestId("mc-50001");
  const belowObs = h.geometry.find(
    lease => lease.active && lease.kind === "borderBox" && lease.node.children.includes(belowText),
  );
  assert.ok(belowObs, "below-anchor row 50,001 must observe borderBox");
  belowObs.emit({ x: 0, y: 0, width: 400, height: 550 });
  const expectedBelowAnchoredTop = ((50_000 * 54 + 100) / (5_399_996 + 600 - 400)) * maxPhysical;
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - expectedBelowAnchoredTop) < 1,
    `expected compressed below-anchor remap ~${expectedBelowAnchoredTop}, got ${h.scrollCommands.at(-1).top}`,
  );
});

test("fixed VirtualList preserves keyed row nodes across metrics updates and toggles empty fallback cleanly", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualList, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";

    interface Artboard {
      readonly id: string;
      readonly width: number;
      readonly height: number;
    }

    const initial: Artboard[] = Array.from({ length: 42 }, (_, i) => ({
      id: "ab-" + i,
      width: 390,
      height: 844,
    }));
    const [items, setItems] = createSignal<readonly Artboard[]>(initial);
    let renderCount = 0;

    export { setItems };
    export const getRenderCount = () => renderCount;
    export function resizeOne(index: number, width: number, height: number) {
      setItems(prev => prev.map((item, i) => (i === index ? { ...item, width, height } : item)));
    }

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <VirtualList
          testId="vlist"
          each={items()}
          itemHeight={28}
          gap={0}
          overscan={3}
          initialHeight={784}
          keyed={item => item.id}
          fallback={<text testId="empty">Empty</text>}
        >
          {(item, index) => {
            renderCount += 1;
            return (
              <box testId={"row-" + item().id}>
                <text testId={"label-" + item().id}>
                  {index() + ":" + item().width + "x" + item().height}
                </text>
              </box>
            );
          }}
        </VirtualList>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));

  const scroller = h.byTestId("vlist");
  const pane = scroller.children[0];
  assert.equal(pane.children.length, 32, "expected 32 mounted rows out of 42");
  assert.equal(mod.getRenderCount(), 32);

  const beforeNodes = new Map(pane.children.map(node => [node.props.get("testId"), node]));
  const beforeTargetLabel = h.byTestId("label-ab-5");
  assert.equal(h.host.getTextContent(beforeTargetLabel), "5:390x844");

  // Updating one artboard's size must update its content in place without replacing any mounted row node.
  h.runTurn(() => mod.resizeOne(5, 1440, 900));
  assert.equal(mod.getRenderCount(), 32, "same-key data update must not remount any row");
  assert.equal(pane.children.length, 32);
  for (const [testId, prevNode] of beforeNodes) {
    assert.equal(
      h.byTestId(testId),
      prevNode,
      `row ${testId} native node must remain identical across data update`,
    );
  }
  assert.equal(h.byTestId("label-ab-5"), beforeTargetLabel);
  assert.equal(h.host.getTextContent(beforeTargetLabel), "5:1440x900");
  assert.equal(h.host.getTextContent(h.byTestId("label-ab-0")), "0:390x844");

  // Sub-row and window-shifting scroll must preserve overlapping keyed row nodes.
  const observer = h.geometry.find(
    record => record.active && record.node === scroller && record.kind === "scrollPosition",
  );
  assert.ok(observer);
  h.runTurn(() =>
    observer.callback({
      offset: { x: 0, y: 10 },
      contentSize: { width: 320, height: 42 * 28 },
      scrollport: { width: 320, height: 784 },
    }),
  );
  assert.equal(mod.getRenderCount(), 32, "sub-row scroll must not remount rows");
  for (const [testId, prevNode] of beforeNodes) {
    assert.equal(h.byTestId(testId), prevNode);
  }

  // Scroll to row 5 (anchor=5 -> start=2, end=37): rows 2..31 stay mounted with identical nodes.
  h.runTurn(() =>
    observer.callback({
      offset: { x: 0, y: 5 * 28 },
      contentSize: { width: 320, height: 42 * 28 },
      scrollport: { width: 320, height: 784 },
    }),
  );
  assert.equal(h.byTestId("row-ab-0"), undefined);
  assert.equal(h.byTestId("row-ab-1"), undefined);
  for (let i = 2; i < 32; i += 1) {
    assert.equal(
      h.byTestId(`row-ab-${i}`),
      beforeNodes.get(`row-ab-${i}`),
      `overlapping row ab-${i} must keep its native node across scroll`,
    );
  }
  assert.ok(h.byTestId("row-ab-36"), "newly visible row ab-36 must mount");
  assert.equal(mod.getRenderCount(), 37, "only the 5 newly entering rows should render");

  // Empty -> non-empty -> data update -> empty transitions keep fallback and keyed reuse intact.
  h.runTurn(() => mod.setItems([]));
  assert.ok(h.byTestId("empty"), "emptying list renders fallback");
  assert.equal(h.byTestId("row-ab-5"), undefined);

  h.runTurn(() =>
    mod.setItems([
      { id: "ab-a", width: 100, height: 200 },
      { id: "ab-b", width: 300, height: 400 },
    ]),
  );
  assert.equal(h.byTestId("empty"), undefined);
  const restoredA = h.byTestId("row-ab-a");
  const restoredB = h.byTestId("row-ab-b");
  assert.ok(restoredA && restoredB);
  const rendersAfterRestore = mod.getRenderCount();

  h.runTurn(() => mod.resizeOne(0, 1280, 720));
  assert.equal(mod.getRenderCount(), rendersAfterRestore);
  assert.equal(h.byTestId("row-ab-a"), restoredA);
  assert.equal(h.byTestId("row-ab-b"), restoredB);
  assert.equal(h.host.getTextContent(h.byTestId("label-ab-a")), "0:1280x720");

  h.runTurn(() => mod.setItems([]));
  assert.ok(h.byTestId("empty"), "returning to empty renders fallback again");
  assert.equal(h.byTestId("row-ab-a"), undefined);
});

test("VirtualGrid preserves keyed row and cell nodes across metrics updates and toggles empty fallback", async t => {
  const h = createHost({ strictStyles: true });
  const mod = await moduleFor(
    t,
    `
    import { VirtualGrid, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";

    const [tiles, setTiles] = createSignal<readonly { readonly id: string; readonly size: string }[]>(
      [],
    );
    let cellRenders = 0;

    export { setTiles };
    export const getCellRenders = () => cellRenders;
    export function populate() {
      setTiles(Array.from({ length: 30 }, (_, i) => ({ id: "t-" + i, size: "100x100" })));
    }
    export function updateTile(index: number, size: string) {
      setTiles(prev => prev.map((tile, i) => (i === index ? { ...tile, size } : tile)));
    }

    export function mount(root: NativeNode) {
      return renderApp(() => (
        <VirtualGrid
          testId="vgrid"
          each={tiles()}
          itemHeight={40}
          columns={3}
          gap={4}
          overscan={1}
          initialWidth={300}
          initialHeight={120}
          keyed={tile => tile.id}
          fallback={<text testId="grid-empty">No tiles</text>}
        >
          {(tile, index) => {
            cellRenders += 1;
            return (
              <box testId={"cell-" + tile().id}>
                <text testId={"cell-label-" + tile().id}>{index() + ":" + tile().size}</text>
              </box>
            );
          }}
        </VirtualGrid>
      ), root);
    }
  `,
  );
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });

  const root = h.makeNode("root");
  dispose = h.runTurn(() => mod.mount(root));

  assert.ok(h.byTestId("grid-empty"), "initially empty grid renders fallback");
  assert.equal(mod.getCellRenders(), 0);

  h.runTurn(() => mod.populate());
  assert.equal(h.byTestId("grid-empty"), undefined);

  const scroller = h.byTestId("vgrid");
  const pane = scroller.children[0];
  const rowNodesBefore = [...pane.children];
  assert.ok(rowNodesBefore.length > 0);
  const cellNodesBefore = new Map();
  for (const rowNode of rowNodesBefore) {
    for (const cell of rowNode.children) {
      cellNodesBefore.set(cell.props.get("testId"), cell);
    }
  }
  const initialRenders = mod.getCellRenders();
  assert.equal(initialRenders, cellNodesBefore.size);

  h.runTurn(() => mod.updateTile(2, "640x480"));
  assert.equal(mod.getCellRenders(), initialRenders, "tile update must not remount cells");
  assert.deepEqual(pane.children, rowNodesBefore, "row containers must stay identical");
  for (const [testId, prevCell] of cellNodesBefore) {
    assert.equal(h.byTestId(testId), prevCell, `cell ${testId} native node must not be replaced`);
  }
  assert.equal(h.host.getTextContent(h.byTestId("cell-label-t-2")), "2:640x480");

  h.runTurn(() => mod.setTiles([]));
  assert.ok(h.byTestId("grid-empty"));
  assert.equal(h.byTestId("cell-t-0"), undefined);

  h.runTurn(() => mod.setTiles([{ id: "t-new", size: "320x240" }]));
  assert.equal(h.byTestId("grid-empty"), undefined);
  const newCell = h.byTestId("cell-t-new");
  assert.ok(newCell);
  assert.equal(h.host.getTextContent(h.byTestId("cell-label-t-new")), "0:320x240");
});

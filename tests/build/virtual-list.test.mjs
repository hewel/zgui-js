import assert from "node:assert/strict";
import { test } from "node:test";
import { createClock, createHost, moduleFor } from "./native-fixture.mjs";

const parsePx = v =>
  typeof v === "string" && Number.isFinite(Number.parseFloat(v)) ? Number.parseFloat(v) : 0;
const paneOffsets = scroller => {
  const pane = scroller.children[0];
  const style = pane?.props.get("style") ?? {};
  return {
    pane,
    style,
    lead: parsePx(style["padding-top"]) + parsePx(style["margin-top"]),
    trail: parsePx(style["padding-bottom"]) + parsePx(style["margin-bottom"]),
  };
};
const scrollEvt = (obs, y, contentH, portH, w = 400) =>
  obs.emit({
    offset: { x: 0, y },
    contentSize: { width: w, height: contentH },
    scrollport: { width: w, height: portH },
  });

function mountHost(t, h) {
  globalThis.__zgui = h.host;
  let dispose;
  t.after(() => {
    try {
      dispose?.();
    } finally {
      delete globalThis.__zgui;
    }
  });
  return fn => (dispose = h.runTurn(fn));
}

test("VirtualList and VirtualGrid preserve keyed node identity across updates/scroll and toggle fallback", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { VirtualGrid, VirtualList, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    const [items, setItems] = createSignal(Array.from({ length: 42 }, (_, i) => ({ id: "ab-" + i, w: 390, h: 844 })));
    const [tiles, setTiles] = createSignal<readonly { id: string; size: string }[]>([]);
    let listRenders = 0; let cellRenders = 0;
    export { setItems, setTiles };
    export const counts = () => ({ listRenders, cellRenders });
    export const resizeItem = (idx: number, w: number, h: number) => setItems(p => p.map((it, i) => (i === idx ? { ...it, w, h } : it)));
    export const updateTile = (idx: number, size: string) => setTiles(p => p.map((it, i) => (i === idx ? { ...it, size } : it)));
    export const mount = (root: NativeNode) => renderApp(() => (
      <column>
        <VirtualList testId="vlist" each={items()} itemHeight={28} gap={0} overscan={3} initialHeight={784} keyed={it => it.id} fallback={<text testId="list-empty">Empty</text>}>
          {(item, idx) => ((listRenders += 1), <box testId={"row-" + item().id}><text testId={"label-" + item().id}>{idx() + ":" + item().w + "x" + item().h}</text></box>)}
        </VirtualList>
        <VirtualGrid testId="vgrid" each={tiles()} itemHeight={40} columns={3} gap={4} overscan={1} initialWidth={300} initialHeight={120} keyed={tile => tile.id} fallback={<text testId="grid-empty">No tiles</text>}>
          {(tile, idx) => ((cellRenders += 1), <box testId={"cell-" + tile().id}><text testId={"cell-label-" + tile().id}>{idx() + ":" + tile().size}</text></box>)}
        </VirtualGrid>
      </column>
    ), root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));

  const list = h.byTestId("vlist");
  const pane = list.children[0];
  assert.deepEqual([pane.children.length, mod.counts().listRenders], [32, 32]);
  const beforeRows = new Map(pane.children.map(n => [n.props.get("testId"), n]));
  const label5 = h.byTestId("label-ab-5");

  h.runTurn(() => mod.resizeItem(5, 1440, 900));
  assert.deepEqual(
    [mod.counts().listRenders, h.byTestId("label-ab-5"), h.host.getTextContent(label5)],
    [32, label5, "5:1440x900"],
  );
  for (const [id, node] of beforeRows) assert.equal(h.byTestId(id), node);

  const listObs = h.geometry.find(r => r.active && r.node === list && r.kind === "scrollPosition");
  scrollEvt(listObs, 10, 42 * 28, 784, 320);
  assert.equal(mod.counts().listRenders, 32);
  scrollEvt(listObs, 5 * 28, 42 * 28, 784, 320);
  assert.equal(h.byTestId("row-ab-0"), undefined);
  for (let i = 2; i < 32; i += 1)
    assert.equal(h.byTestId(`row-ab-${i}`), beforeRows.get(`row-ab-${i}`));
  assert.ok(h.byTestId("row-ab-36"));
  assert.equal(mod.counts().listRenders, 37);

  h.runTurn(() => mod.setItems([]));
  assert.ok(h.byTestId("list-empty"));
  h.runTurn(() => mod.setItems([{ id: "ab-a", w: 100, h: 200 }]));
  const restoredA = h.byTestId("row-ab-a");
  const rendersAfterRestore = mod.counts().listRenders;
  h.runTurn(() => mod.resizeItem(0, 1280, 720));
  assert.deepEqual(
    [mod.counts().listRenders, h.byTestId("row-ab-a")],
    [rendersAfterRestore, restoredA],
  );

  assert.ok(h.byTestId("grid-empty"));
  h.runTurn(() =>
    mod.setTiles(Array.from({ length: 30 }, (_, i) => ({ id: `t-${i}`, size: "100x100" }))),
  );
  const gridPane = h.byTestId("vgrid").children[0];
  const gridRowsBefore = [...gridPane.children];
  const cell2Before = h.byTestId("cell-t-2");
  const initialCells = mod.counts().cellRenders;
  h.runTurn(() => mod.updateTile(2, "640x480"));
  assert.deepEqual(
    [
      mod.counts().cellRenders,
      gridPane.children,
      h.byTestId("cell-t-2"),
      h.host.getTextContent(h.byTestId("cell-label-t-2")),
    ],
    [initialCells, gridRowsBefore, cell2Before, "2:640x480"],
  );
});

test("200k-row VirtualList/VirtualGrid and 100k measured list compress past 4,000,000px with sub-row scroll and anchoring", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { VirtualGrid, VirtualList, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";
    const rows200k = Array.from({ length: 200_000 }, (_, i) => i);
    const measured100k = Array.from({ length: 100_000 }, (_, id) => ({ id }));
    let listCtrl: VirtualListController | null = null;
    let gridCtrl: VirtualListController | null = null;
    let measuredCtrl: VirtualListController | null = null;
    export const jumpList = (i: number, align: "start" | "end") => listCtrl?.scrollToIndex(i, { align, behavior: "instant" });
    export const jumpGrid = (i: number, align: "start" | "end") => gridCtrl?.scrollToIndex(i, { align, behavior: "instant" });
    export const jumpMeasured = (i: number, align: "start" | "end") => measuredCtrl?.scrollToIndex(i, { align, behavior: "instant" });
    export const invalid = (sizes: object) => Reflect.apply(VirtualList, undefined, [{ ...sizes, each: [], children: () => null }]);
    export const mount = (root: NativeNode) => renderApp(() => (
      <column>
        <VirtualList testId="clist" each={rows200k} itemHeight={50} gap={2} overscan={2} initialHeight={400} controller={c => { listCtrl = c; }}>{(item, idx) => <text testId={"crow-" + idx()}>{String(item)}</text>}</VirtualList>
        <VirtualGrid testId="cgrid" each={rows200k} itemHeight={50} columns={2} gap={0} overscan={1} initialWidth={400} initialHeight={400} controller={c => { gridCtrl = c; }}>{(item, idx) => <text testId={"ctile-" + idx()}>{String(item)}</text>}</VirtualGrid>
        <VirtualList testId="mcomp" each={measured100k} estimatedItemHeight={50} gap={4} overscan={2} initialHeight={400} keyed={r => r.id} controller={c => { measuredCtrl = c; }}>{row => <text testId={"mc-" + row().id}>{String(row().id)}</text>}</VirtualList>
      </column>
    ), root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));

  for (const sizes of [{}, { itemHeight: 20, estimatedItemHeight: 20 }])
    assert.throws(() => mod.invalid(sizes), TypeError);
  for (const estimatedItemHeight of [0, -1, Infinity, NaN])
    assert.throws(() => mod.invalid({ estimatedItemHeight }), RangeError);

  const maxPhysical = 4_000_000 - 400;
  const list = h.byTestId("clist");
  const listObs = h.geometry.find(r => r.active && r.node === list && r.kind === "scrollPosition");
  const initPane = paneOffsets(list);
  assert.ok(
    Math.abs(
      initPane.lead + (initPane.pane.children.length * 52 - 2) + initPane.trail - 4_000_000,
    ) < 1,
  );

  const firstIdx = () =>
    Number(list.children[0].children[0].props.get("testId").slice("crow-".length));
  let prevFirst = firstIdx();
  let prevAt = initPane.lead;
  for (let i = 1; i <= 16; i += 1) {
    const y = i * 0.25;
    scrollEvt(listObs, y, 4_000_000, 400);
    const nextFirst = firstIdx();
    const nextAt = paneOffsets(list).lead - y;
    const moved = prevAt - (nextAt - (nextFirst - prevFirst) * 52);
    assert.ok(moved > 0 && moved < 52 / 4, `expected sub-row step, got ${moved}`);
    [prevFirst, prevAt] = [nextFirst, nextAt];
  }
  scrollEvt(listObs, 50, 4_000_000, 400);
  assert.ok(parsePx(paneOffsets(list).style["margin-top"]) < 0, "negative lead uses margin-top");

  scrollEvt(listObs, maxPhysical, 4_000_000, 400);
  assert.ok(h.byTestId("crow-199999"));
  const bottom = paneOffsets(list);
  assert.ok(Math.abs(bottom.lead + (bottom.pane.children.length * 52 - 2) - 4_000_000) < 1);

  h.runTurn(() => mod.jumpList(100_000, "start"));
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - ((100_000 * 52) / (10_399_998 - 400)) * maxPhysical) < 1,
  );
  assert.ok(h.byTestId("crow-100000"));

  h.runTurn(() => mod.jumpGrid(150_000, "start"));
  assert.ok(
    Math.abs(h.scrollCommands.at(-1).top - ((75_000 * 50) / (5_000_000 - 400)) * maxPhysical) < 1,
  );
  assert.ok(h.byTestId("ctile-150000"));

  h.runTurn(() => mod.jumpMeasured(50_000, "start"));
  const [above, anchor, below] = [
    h.byTestId("mc-49999"),
    h.byTestId("mc-50000"),
    h.byTestId("mc-50001"),
  ];
  const obsOf = node =>
    h.geometry.find(r => r.active && r.kind === "borderSize" && r.node.children.includes(node));
  obsOf(above).emit({ width: 400, height: 150 });
  const commands = h.scrollCommands.length;
  obsOf(above).emit({ width: 360, height: 150 });
  assert.equal(h.scrollCommands.length, commands, "width-only resize preserves the anchor");
  assert.ok(
    Math.abs(
      h.scrollCommands.at(-1).top - ((50_000 * 54 + 100) / (5_399_996 + 100 - 400)) * maxPhysical,
    ) < 1,
  );
  obsOf(anchor).emit({ width: 400, height: 50 });
  obsOf(below).emit({ width: 400, height: 550 });
  assert.ok(
    Math.abs(
      h.scrollCommands.at(-1).top - ((50_000 * 54 + 100) / (5_399_996 + 600 - 400)) * maxPhysical,
    ) < 1,
  );
  const old = obsOf(above);
  h.runTurn(() => mod.jumpMeasured(0, "start"));
  assert.equal(old.active, false);
  h.runTurn(() => mod.jumpMeasured(50_000, "start"));
  const remounted = obsOf(h.byTestId("mc-49999"));
  remounted.emit({ width: 0, height: 0 });
  assert.ok(
    Math.abs(
      h.scrollCommands.at(-1).top - ((50_000 * 54 - 50) / (5_399_996 + 450 - 400)) * maxPhysical,
    ) < 1,
  );
  remounted.emit({ width: 400, height: 100 });
  assert.ok(
    Math.abs(
      h.scrollCommands.at(-1).top - ((50_000 * 54 + 50) / (5_399_996 + 550 - 400)) * maxPhysical,
    ) < 1,
  );
});

test("scrollTo/scrollBy/scrollIntoView downgrade smooth to instant under reducedMotion", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { createSignal, renderApp, scrollBy, scrollIntoView, scrollTo, setReducedMotion } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    const [scroller, setScroller] = createSignal<NativeNode | null>(null);
    const [heading, setHeading] = createSignal<NativeNode | null>(null);
    export { setReducedMotion };
    export function drive(behavior: "instant" | "smooth") {
      scrollTo(scroller, { top: 240, behavior });
      scrollBy(scroller, { top: 40, left: 10, behavior });
      scrollIntoView(heading, { block: "start", behavior });
    }
    export const mount = (root: NativeNode) => renderApp(() => <scroll testId="plain-scroll" ref={setScroller}><text testId="heading" ref={setHeading}>Heading</text></scroll>, root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));
  const [plain, heading] = [h.byTestId("plain-scroll"), h.byTestId("heading")];

  h.runTurn(() => mod.drive("smooth"));
  assert.deepEqual(h.scrollCommands.slice(-3), [
    { kind: "scrollTo", node: plain, left: null, top: 240, behavior: "smooth" },
    { kind: "scrollBy", node: plain, left: 10, top: 40, behavior: "smooth" },
    { kind: "scrollIntoView", node: heading, block: "start", behavior: "smooth" },
  ]);
  h.runTurn(() => (mod.setReducedMotion(true), mod.drive("smooth")));
  assert.deepEqual(
    h.scrollCommands.slice(-3).map(c => c.behavior),
    ["instant", "instant", "instant"],
  );
  h.runTurn(() => mod.setReducedMotion(null));
  h.emitReducedMotion(true);
  h.runTurn(() => mod.drive("smooth"));
  assert.equal(h.scrollCommands.at(-1).behavior, "instant");
});

test("VirtualList lazy count/itemAt, sortVirtualIndices, 1-arg index-free callback, memoized pane geometry, and keyed='slot'", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import {
      VirtualGrid,
      VirtualList,
      createSignal,
      createVirtualItems,
      renderApp,
      sortVirtualIndices,
    } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";

    export { createVirtualItems, sortVirtualIndices };

    let lazyReads = 0;
    const [sorted, setSorted] = createSignal(false);
    const [slotCount, setSlotCount] = createSignal(1_000_000);
    let lazyCtrl: VirtualListController | null = null;
    let slotCtrl: VirtualListController | null = null;
    let slotMounts = 0;

    const cents = (i: number) => ((i * 7919) % 500_000) + 1_000;
    const orderIndices = () =>
      sorted() ? sortVirtualIndices(1_000, cents, { direction: "desc" }) : null;

    export const toggleSort = () => setSorted(s => !s);
    export const setCount = (n: number) => setSlotCount(n);
    export const stats = () => ({ lazyReads, slotMounts });
    export const resetReads = () => {
      lazyReads = 0;
    };
    export const jumpLazy = (i: number) => lazyCtrl?.scrollToIndex(i, { align: "start" });
    export const jumpSlot = (i: number) => slotCtrl?.scrollToIndex(i, { align: "start" });
    export const batchJumpSlot = (...indices: number[]) => {
      for (const i of indices) slotCtrl?.scrollToIndex(i, { align: "start" });
    };

    export const mount = (root: NativeNode) =>
      renderApp(
        () => (
          <column>
            <VirtualList
              testId="lazy-1m"
              count={1_000_000}
              itemAt={i => {
                lazyReads += 1;
                return "item-" + i;
              }}
              itemHeight={52}
              overscan={2}
              initialHeight={260}
              controller={c => {
                lazyCtrl = c;
              }}
            >
              {label => <text testId={"lazy-" + label}>{label}</text>}
            </VirtualList>
            <VirtualList
              testId="typed-each"
              each={orderIndices() ?? createVirtualItems(1_000, i => i)}
              itemHeight={30}
              overscan={1}
              initialHeight={120}
            >
              {id => <text testId={"ord-" + id}>{String(id)}</text>}
            </VirtualList>
            <VirtualList
              testId="slot-1m"
              count={slotCount()}
              itemAt={i => ({ id: i, title: "R" + i })}
              keyed="slot"
              itemHeight={40}
              overscan={1}
              initialHeight={160}
              fallback={<text testId="slot-empty">Empty</text>}
              controller={c => {
                slotCtrl = c;
              }}
            >
              {row => {
                slotMounts += 1;
                return <control testId={"slot-row-" + row().id}><text>{row().title}</text></control>;
              }}
            </VirtualList>
            <VirtualGrid
              testId="lazy-grid"
              count={500}
              columns={5}
              itemHeight={40}
              overscan={1}
              initialWidth={400}
              initialHeight={120}
            >
              {idx => <text testId={"g-" + idx}>{String(idx)}</text>}
            </VirtualGrid>
          </column>
        ),
        root,
      );
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));

  // 1. Lazy 1,000,000-row source reads only visible + overscan items (~8 rows), never 1M.
  assert.ok(mod.stats().lazyReads > 0 && mod.stats().lazyReads <= 12);
  assert.ok(h.byTestId("lazy-item-0"));

  // 2. Sub-window scrolling performs 0 lazy reads/re-slices and avoids TransformOverride on pane;
  // uncompressed sub-row scrolling also preserves identical pane inline style reference.
  const lazyList = h.byTestId("lazy-1m");
  const lazyPane = lazyList.children[0];
  const lazyObs = h.geometry.find(
    r => r.active && r.node === lazyList && r.kind === "scrollPosition",
  );
  mod.resetReads();
  scrollEvt(lazyObs, 0.1, 4_000_000, 260);
  assert.equal(
    mod.stats().lazyReads,
    0,
    "sub-window scroll step must not re-slice or re-read lazy source",
  );
  assert.equal(
    lazyPane.props.get("transformOverride"),
    undefined,
    "compressed pane preserves RigidMoves without unbounded TransformOverride spatial group",
  );
  scrollEvt(lazyObs, 0, 4_000_000, 260);

  const typedList = h.byTestId("typed-each");
  const typedPane = typedList.children[0];
  const typedObs = h.geometry.find(
    r => r.active && r.node === typedList && r.kind === "scrollPosition",
  );
  scrollEvt(typedObs, 0, 30_000, 120);
  const typedStyleBefore = typedPane.props.get("style");
  scrollEvt(typedObs, 10, 30_000, 120);
  assert.equal(
    typedPane.props.get("style"),
    typedStyleBefore,
    "uncompressed sub-row step allocates zero pane style objects",
  );

  // 3. Typed array + createVirtualItems interoperability on `each`.
  assert.ok(h.byTestId("ord-0"));
  h.runTurn(() => mod.toggleSort());
  const topOrderId = Number(
    h.byTestId("typed-each").children[0].children[0].props.get("testId").slice("ord-".length),
  );
  const expectedTop = Array.from({ length: 1_000 }, (_, i) => i).sort(
    (a, b) => ((b * 7919) % 500_000) + 1_000 - (((a * 7919) % 500_000) + 1_000),
  )[0];
  assert.equal(topOrderId, expectedTop);

  // 4. keyed="slot" recycles fixed-height DOM subtrees with 0 new mounts across mid-list jumps,
  // protects focused rows when scrolled offscreen, and safely shrinks to empty.
  const slotList = h.byTestId("slot-1m");
  const slotPane = slotList.children[0];
  const topSlotMounts = mod.stats().slotMounts;
  h.runTurn(() => mod.jumpSlot(50_000));
  const midSlotMounts = mod.stats().slotMounts;
  assert.equal(
    midSlotMounts,
    topSlotMounts + 1,
    "entering mid-list adds only 1 top-overscan slot while recycling all 6 initial slots",
  );
  const midSlotNodes = [...slotPane.children];
  h.runTurn(() => mod.jumpSlot(75_000));
  assert.equal(
    mod.stats().slotMounts,
    midSlotMounts,
    "unfocused 25,000-row mid-list jump recycles 100% of mounted slot scopes (0 new mounts)",
  );
  assert.deepEqual(
    slotPane.children,
    midSlotNodes,
    "disjoint jump updates slots in-place without reordering DOM children",
  );
  const slotTexts = slotPane.children.map(n => h.host.getTextContent(n));
  const sortedTexts = [...slotTexts].sort((a, b) => Number(a.slice(1)) - Number(b.slice(1)));
  assert.deepEqual(slotTexts, sortedTexts, "logical ascending DOM order preserved");

  // Focus first mounted slot row (via capture-phase listener so child stopPropagation cannot bypass)
  // and jump far away: focused slot must retire rather than be rebound, and subsequent jumps must
  // perform 0 FFI child walks on `slotPane` after retirement clears focus state.
  const focusedRow = slotPane.children[0];
  h.runTurn(() =>
    slotPane.callbacks.onFocusCapture({
      type: "focusin",
      target: focusedRow,
      currentTarget: slotPane,
    }),
  );
  h.runTurn(() => mod.jumpSlot(100_000));
  assert.ok(!slotPane.children.includes(focusedRow), "focused offscreen row retired cleanly");
  assert.equal(mod.stats().slotMounts, midSlotMounts + 1);

  let childWalkCalls = 0;
  const origFirstChild = h.host.getFirstChild;
  const origNextSibling = h.host.getNextSibling;
  h.host.getFirstChild = node => {
    if (node === slotPane) childWalkCalls += 1;
    return origFirstChild(node);
  };
  h.host.getNextSibling = node => {
    if (node?.parent === slotPane) childWalkCalls += 1;
    return origNextSibling(node);
  };
  try {
    h.runTurn(() => mod.jumpSlot(125_000));
  } finally {
    h.host.getFirstChild = origFirstChild;
    h.host.getNextSibling = origNextSibling;
  }
  assert.equal(childWalkCalls, 0, "post-retirement scroll jumps perform 0 FFI child walks");
  assert.equal(mod.stats().slotMounts, midSlotMounts + 1);

  // Rapid multi-window batched scrollToIndex after a partial-overlap reorder still retires the exact focused slot.
  h.runTurn(() => mod.jumpSlot(125_001));
  const batchedFocusTarget = slotPane.children[2];
  h.runTurn(() =>
    slotPane.callbacks.onFocusCapture({
      type: "focusin",
      target: batchedFocusTarget,
      currentTarget: slotPane,
    }),
  );
  h.runTurn(() => mod.batchJumpSlot(125_002, 200_000));
  assert.ok(
    !slotPane.children.includes(batchedFocusTarget),
    "focused slot retired accurately across batched multi-window scrollToIndex",
  );

  // Shrink to 2 items then 0 items (vizia empty guard) without out-of-bounds reads.
  h.runTurn(() => mod.setCount(2));
  assert.equal(slotPane.children.length, 2);
  h.runTurn(() => mod.setCount(0));
  assert.ok(h.byTestId("slot-empty"));
  assert.ok(h.byTestId("g-0") && h.byTestId("g-4"));

  // 5. sortVirtualIndices: 1M stability, negative/float/NaN/-0 total order, and reusable buffer.
  const ties = [5, 2, 5, 1, 2, 5];
  assert.deepEqual(
    [...mod.sortVirtualIndices(ties.length, ties, { direction: "asc" })],
    [3, 1, 4, 0, 2, 5],
  );
  assert.deepEqual(
    [...mod.sortVirtualIndices(ties.length, ties, { direction: "desc" })],
    [0, 2, 5, 1, 4, 3],
  );

  const floats = [NaN, 1.5, -0, -Infinity, +0, -2.25, Infinity, NaN, 1.5];
  assert.deepEqual(
    [...mod.sortVirtualIndices(floats.length, floats, { direction: "asc" })],
    [3, 5, 2, 4, 1, 8, 6, 0, 7],
  );
  assert.deepEqual(
    [...mod.sortVirtualIndices(floats.length, floats, { direction: "desc" })],
    [6, 1, 8, 2, 4, 5, 3, 0, 7],
  );

  const intKeys = new Int32Array([-500, 1000, -500, 0, 42]);
  const reuse = new Uint32Array(8);
  const sub = mod.sortVirtualIndices(intKeys.length, intKeys, { direction: "asc", out: reuse });
  assert.equal(sub.buffer, reuse.buffer);
  assert.deepEqual([...sub], [0, 2, 3, 4, 1]);

  // 1,000,000-row sort completes quickly and matches exact top/bottom elements.
  const t0 = performance.now();
  const sorted1m = mod.sortVirtualIndices(1_000_000, i => ((i * 7919) % 500_000) + 1_000, {
    direction: "desc",
  });
  const elapsedMs = performance.now() - t0;
  assert.equal(sorted1m.length, 1_000_000);
  const keyOf = i => ((i * 7919) % 500_000) + 1_000;
  for (let i = 1; i < 256; i += 1) {
    assert.ok(keyOf(sorted1m[i - 1]) >= keyOf(sorted1m[i]));
  }
  assert.ok(elapsedMs < 200, `expected fast 1M radix sort, took ${elapsedMs.toFixed(1)} ms`);

  assert.throws(() => mod.sortVirtualIndices(-1, []), RangeError);
  assert.throws(() => mod.sortVirtualIndices(3, new Uint32Array(2)), RangeError);
});

test("DataTable extracts keys once and activates rows in displayed order", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { renderApp } from "@hewel/zgui";
    import { DataTable, ThemeProvider } from "@hewel/zgui/components";
    export const calls = {};
    export const activated = [];
    export const mount = root => renderApp(() => <ThemeProvider>
      {["numeric", "mixed", "strings", "nan", "custom"].map(name => {
        const keys = {
          numeric: Array.from({ length: 70 }, (_, i) => i % 5),
          mixed: [2, 10, "11", "0"],
          strings: ["z", "a", "a"],
          nan: [NaN, 2, 1],
          custom: [3, 2, 1],
        }[name];
        calls[name] = 0;
        return <DataTable testId={name} itemHeight={24}
          data={keys.map((value, id) => ({value, id}))}
          columns={[{id:"v", header:"Value", sortable:true,
            sortAccessor: row => { calls[name]++; return row.value; },
            cell: row => <text testId={name + "-" + row.id}>{String(row.value)}</text>}]}
          defaultSort={{columnId:"v",direction:name === "numeric" ? "desc" : "asc"}}
          sortRows={name === "custom" ? (a,b) => b.id-a.id : undefined}
          onRowActivate={(row,index) => activated.push([name,row.id,index])} />;
      })}
    </ThemeProvider>, root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));
  assert.deepEqual(mod.calls, { numeric: 70, mixed: 4, strings: 3, nan: 3, custom: 0 });
  assert.ok(h.byTestId("numeric-4"));
  assert.equal(h.byTestId("numeric-0"), undefined);
  for (const name of Object.keys(mod.calls)) {
    const target = h.byTestId(name);
    const press = key =>
      h.runTurn(() =>
        target.callbacks.onKeyDown({
          key,
          target,
          currentTarget: target,
          modifiers: {},
          preventDefault() {},
        }),
      );
    press("Enter");
    if (name === "numeric") {
      press("ArrowDown");
      press("Space");
    }
  }
  assert.deepEqual(mod.activated, [
    ["numeric", 4, 0],
    ["numeric", 9, 1],
    ["mixed", 3, 0],
    ["strings", 1, 0],
    ["nan", 0, 0],
    ["custom", 2, 0],
  ]);
});

test("VirtualSection shares an outer <scroll>, unmounts offscreen sections to 0 rows, reacts to header resizes, and supports slot pooling + measured rows", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { VirtualSection, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";

    const [scroller, setScroller] = createSignal<NativeNode | null>(null);
    const [itemsA, setItemsA] = createSignal(Array.from({ length: 100 }, (_, i) => ({ id: "a-" + i, label: "A" + i })));
    const [countB, setCountB] = createSignal(100);
    const [itemsM] = createSignal(Array.from({ length: 50 }, (_, i) => ({ id: "m-" + i })));

    let ctrlA: VirtualListController | null = null;
    let ctrlB: VirtualListController | null = null;
    let ctrlM: VirtualListController | null = null;
    let slotBMounts = 0;

    export { setItemsA, setCountB };
    export const stats = () => ({ slotBMounts });
    export const jumpA = (i: number, align: "auto" | "start" | "center" | "end" = "start") =>
      ctrlA?.scrollToIndex(i, { align, behavior: "instant" });
    export const jumpB = (i: number, align: "auto" | "start" | "center" | "end" = "start") =>
      ctrlB?.scrollToIndex(i, { align, behavior: "instant" });
    export const jumpM = (i: number, align: "auto" | "start" | "center" | "end" = "start") =>
      ctrlM?.scrollToIndex(i, { align, behavior: "instant" });
    export const invalidSection = (extra: object) =>
      Reflect.apply(VirtualSection, undefined, [{ ...extra, each: [], children: () => null }]);

    export const mount = (root: NativeNode) =>
      renderApp(
        () => (
          <scroll testId="outer-scroll" ref={setScroller}>
            <column testId="page-wrap">
              <box testId="hero-header" />
              <VirtualSection
                testId="sec-a"
                each={itemsA()}
                itemHeight={40}
                overscan={2}
                initialHeight={400}
                keyed={it => it.id}
                controller={c => {
                  ctrlA = c;
                }}
                fallback={<text testId="sec-a-empty">Empty A</text>}
              >
                {(item, idx) => <text testId={"sa-" + item().id}>{idx() + ":" + item().label}</text>}
              </VirtualSection>
              <VirtualSection
                testId="sec-b"
                scrollElement={scroller}
                count={countB()}
                itemAt={i => "B" + i}
                itemHeight={50}
                overscan={2}
                initialHeight={400}
                keyed="slot"
                controller={c => {
                  ctrlB = c;
                }}
              >
                {(item, idx) => (
                  (slotBMounts += 1),
                  <text testId="sb-slot">{() => idx() + ":" + item()}</text>
                )}
              </VirtualSection>
              <VirtualSection
                testId="sec-m"
                each={itemsM()}
                estimatedItemHeight={40}
                overscan={1}
                initialHeight={400}
                keyed={it => it.id}
                controller={c => {
                  ctrlM = c;
                }}
              >
                {(item, idx) => <text testId={"sm-" + item().id}>{String(idx())}</text>}
              </VirtualSection>
            </column>
          </scroll>
        ),
        root,
      );
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));

  for (const bad of [
    {},
    { itemHeight: 30, estimatedItemHeight: 30 },
    { estimatedItemHeight: 30, keyed: "slot" },
  ]) {
    assert.throws(() => mod.invalidSection(bad), TypeError);
  }
  assert.throws(() => mod.jumpA(Number.NaN), RangeError);

  const outer = h.byTestId("outer-scroll");
  const secA = h.byTestId("sec-a");
  const secB = h.byTestId("sec-b");
  const secM = h.byTestId("sec-m");

  // Auto-discovered `sec-a` and `sec-m` plus explicit `sec-b` all subscribed to `outer-scroll`.
  const scrollObservers = h.geometry.filter(
    r => r.active && r.node === outer && r.kind === "scrollPosition",
  );
  assert.equal(scrollObservers.length, 3);
  const obsA = h.geometry.find(r => r.active && r.node === secA && r.kind === "borderBox");
  const obsB = h.geometry.find(r => r.active && r.node === secB && r.kind === "borderBox");
  const obsM = h.geometry.find(r => r.active && r.node === secM && r.kind === "borderBox");

  const scrollerWindowTop = 30;
  const portH = 400;
  h.rects.set(outer, { x: 0, y: scrollerWindowTop, width: 400, height: portH });

  const emitLayout = (scrollY, headerH, heightM = 2000) => {
    const topA = headerH;
    const topB = topA + 4000;
    const topM = topB + 5000;
    const totalH = topM + heightM;
    h.rects.set(secA, { x: 0, y: scrollerWindowTop + topA - scrollY, width: 400, height: 4000 });
    h.rects.set(secB, { x: 0, y: scrollerWindowTop + topB - scrollY, width: 400, height: 5000 });
    h.rects.set(secM, { x: 0, y: scrollerWindowTop + topM - scrollY, width: 400, height: heightM });
    for (const obs of scrollObservers) scrollEvt(obs, scrollY, totalH, portH);
    obsA.emit(h.rects.get(secA));
    obsB.emit(h.rects.get(secB));
    obsM.emit(h.rects.get(secM));
  };

  // 1. At scrollY = 0 with a 200px header:
  // - secA covers [200..4200] -> visible [0..200] + 2 overscan rows = 7 rows ([0..7)).
  // - secB covers [4200..9200] -> completely below viewport + overscan -> 0 rows mounted, lead = 5000!
  // - secM covers [9200..11200] -> completely below viewport + overscan -> 0 rows mounted, lead = 2000!
  emitLayout(0, 200);
  const paneA0 = paneOffsets(secA);
  const paneB0 = paneOffsets(secB);
  const paneM0 = paneOffsets(secM);
  assert.equal(paneA0.pane.children.length, 7);
  assert.ok(h.byTestId("sa-a-0") && h.byTestId("sa-a-6") && !h.byTestId("sa-a-7"));
  assert.equal(paneA0.lead + paneA0.pane.children.length * 40 + paneA0.trail, 4000);
  assert.deepEqual([paneB0.pane.children.length, paneB0.lead, paneB0.trail], [0, 5000, 0]);
  assert.equal(mod.stats().slotBMounts, 0, "offscreen section performs 0 initial row mounts");
  assert.deepEqual([paneM0.pane.children.length, paneM0.lead, paneM0.trail], [0, 2000, 0]);

  // 2. Dynamic header expansion (200px -> 600px) at constant scrollY = 0 pushes secA completely below
  // viewport (400px) + overscan (80px), unmounting secA to 0 rows while keeping 4000px spacer height.
  h.rects.set(secA, { x: 0, y: scrollerWindowTop + 600, width: 400, height: 4000 });
  obsA.emit(h.rects.get(secA));
  const paneAPushed = paneOffsets(secA);
  assert.deepEqual(
    [paneAPushed.pane.children.length, paneAPushed.lead, paneAPushed.trail],
    [0, 4000, 0],
  );

  // Restore header to 200px.
  emitLayout(0, 200);
  assert.equal(paneOffsets(secA).pane.children.length, 7);

  // 3. Imperative scrollToIndex on secB (offset 4200 + 10 * 50 = 4700):
  // secA unmounts to 0 rows (scrolled completely above), while secB mounts slot-pooled rows around index 10.
  h.runTurn(() => mod.jumpB(10, "start"));
  assert.equal(h.scrollCommands.at(-1).node, outer);
  assert.equal(h.scrollCommands.at(-1).top, 4700);
  emitLayout(4700, 200);
  assert.deepEqual(
    [paneOffsets(secA).pane.children.length, paneOffsets(secA).lead, paneOffsets(secA).trail],
    [0, 4000, 0],
  );
  const paneB1 = paneOffsets(secB);
  // localScrollTop in secB = 4700 - 4200 = 500 (row 10); overscan 2 => [8..20) = 12 slots.
  assert.equal(paneB1.pane.children.length, 12);
  assert.equal(h.host.getTextContent(paneB1.pane.children[0]), "8:B8");
  assert.equal(h.host.getTextContent(paneB1.pane.children[2]), "10:B10");
  const slotMountsBeforeJump = mod.stats().slotBMounts;

  // Disjoint jump within secB (index 10 -> index 60 => targetTop = 4200 + 3000 = 7200) recycles 100% of slots.
  h.runTurn(() => mod.jumpB(60, "start"));
  assert.equal(h.scrollCommands.at(-1).top, 7200);
  emitLayout(7200, 200);
  assert.equal(mod.stats().slotBMounts, slotMountsBeforeJump);
  assert.equal(h.host.getTextContent(paneOffsets(secB).pane.children[2]), "60:B60");

  // 4. Scroll into measured section secM (offset 9200): jumpM(20, "start") => 9200 + 20 * 40 = 10000.
  h.runTurn(() => mod.jumpM(20, "start"));
  assert.equal(h.scrollCommands.at(-1).top, 10000);
  emitLayout(10000, 200);
  assert.equal(paneOffsets(secB).pane.children.length, 0, "secB unmounted once scrolled past");
  assert.ok(h.byTestId("sm-m-20"));
  // Measure row 19 (above localScrollTop = 800) growing from 40px -> 100px (+60px): outer scroll anchors by +60px.
  const row19Node = h.byTestId("sm-m-19");
  const row19SizeObs = h.geometry.find(
    r => r.active && r.kind === "borderSize" && r.node.children.includes(row19Node),
  );
  row19SizeObs.emit({ width: 400, height: 100 });
  assert.equal(h.scrollCommands.at(-1).top, 10060);
});

test("VirtualSection covers padded <scroll> clip regions and stays unmounted under display:none", async t => {
  const h = createHost();
  const metrics = new Map();
  h.host.getLayoutMetrics = node => metrics.get(node) ?? null;

  const mod = await moduleFor(
    t,
    `
    import { VirtualSection, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    export const mount = (root: NativeNode) => renderApp(() => (
      <scroll testId="padded-scroll">
        <VirtualSection testId="vis-sec" count={100} itemHeight={40} overscan={1}>
          {(_, i) => <box testId={"vp-" + i()}><text>{"P" + i()}</text></box>}
        </VirtualSection>
        <box style={{ display: "none" }}>
          <VirtualSection testId="hidden-sec" count={100} itemHeight={40} overscan={1}>
            {(_, i) => <box testId={"vh-" + i()}><text>{"H" + i()}</text></box>}
          </VirtualSection>
        </box>
      </scroll>
    ), root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));
  await Promise.resolve();

  const outer = h.byTestId("padded-scroll");
  const visSec = h.byTestId("vis-sec");
  const hidSec = h.byTestId("hidden-sec");

  // Outer `<scroll>` has height 400px with paddingTop = 120px, paddingBottom = 120px:
  // contentBox is y = 120, height = 160, while CSS clips at paddingBox [0..400].
  const zeroEdges = { top: 0, right: 0, bottom: 0, left: 0 };
  const makeMetrics = (kind, borderBox, contentBox, padding = zeroEdges, visible = true) => ({
    kind,
    testId: null,
    borderBox,
    contentBox,
    padding,
    border: zeroEdges,
    margin: zeroEdges,
    contentSize: { width: contentBox.width, height: contentBox.height },
    scrollOverflowX: false,
    scrollOverflowY: false,
    textTruncated: false,
    visible,
    display: "flex",
    position: "static",
  });

  // At scrollY = 200:
  // - visSec borderBox.y = 120 - 200 = -80 -> unclipped paddingBox [0..400] covers section y in [80..480],
  //   which is rows [2..12), plus 1 overscan row => [1..13) = 12 rows!
  // - hidSec is inside `display: none`: native `getWindowRect` returns `null` while `getLayoutMetrics`
  //   returns a zeroed `visible: false` record at `borderBox.y = 0`.
  h.rects.set(outer, { x: 0, y: 0, width: 400, height: 400 });
  h.rects.set(visSec, { x: 0, y: -80, width: 400, height: 4000 });
  metrics.set(
    outer,
    makeMetrics(
      "element",
      { x: 0, y: 0, width: 400, height: 400 },
      { x: 0, y: 120, width: 400, height: 160 },
      { top: 120, right: 0, bottom: 120, left: 0 },
    ),
  );
  metrics.set(
    visSec,
    makeMetrics(
      "column",
      { x: 0, y: -80, width: 400, height: 4000 },
      { x: 0, y: -80, width: 400, height: 4000 },
    ),
  );
  metrics.set(
    hidSec,
    makeMetrics(
      "column",
      { x: 0, y: 0, width: 0, height: 0 },
      { x: 0, y: 0, width: 0, height: 0 },
      zeroEdges,
      false,
    ),
  );

  const scrollObservers = h.geometry.filter(
    r => r.active && r.node === outer && r.kind === "scrollPosition",
  );
  const visObs = h.geometry.find(r => r.active && r.node === visSec && r.kind === "borderBox");
  for (const obs of scrollObservers) scrollEvt(obs, 200, 4000, 160);
  visObs.emit(h.rects.get(visSec));

  assert.equal(
    paneOffsets(hidSec).pane.children.length,
    0,
    "display:none VirtualSection must keep 0 mounted rows despite synthetic 0x0 LayoutMetrics",
  );
  assert.ok(
    h.byTestId("vp-2") && h.byTestId("vp-11"),
    "rows visible inside <scroll>'s top and bottom padding strips must be mounted",
  );
  assert.equal(paneOffsets(visSec).pane.children.length, 12);

  // Hiding visSec (`display: none` -> `getWindowRect` returns `null`) unmounts its rows on next scroll sample.
  h.rects.delete(visSec);
  metrics.set(
    visSec,
    makeMetrics(
      "column",
      { x: 0, y: 0, width: 0, height: 0 },
      { x: 0, y: 0, width: 0, height: 0 },
      zeroEdges,
      false,
    ),
  );
  for (const obs of scrollObservers) scrollEvt(obs, 200, 0, 160);
  assert.equal(paneOffsets(visSec).pane.children.length, 0);
});

test("VirtualSection only windows against a scroll ancestor on its side of a Portal", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { Portal, VirtualSection, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    const [outer, setOuter] = createSignal<NativeNode | null>(null);
    export const mount = (root: NativeNode) => renderApp(() => (
      <column>
        <VirtualSection testId="orphan" count={20} itemHeight={20} initialHeight={100}>
          {item => <text>{item}</text>}
        </VirtualSection>
        <scroll testId="outer" ref={setOuter}>
          <Portal>
            <VirtualSection testId="blocked" count={20} itemHeight={20}>
              {item => <text>{item}</text>}
            </VirtualSection>
            <VirtualSection testId="explicit-blocked" scrollElement={outer} count={20} estimatedItemHeight={20}>
              {item => <text>{item}</text>}
            </VirtualSection>
            <scroll testId="inner">
              <VirtualSection testId="allowed" count={20} itemHeight={20} overscan={0}>
                {item => <text>{item}</text>}
              </VirtualSection>
            </scroll>
          </Portal>
        </scroll>
      </column>
    ), root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));

  const rect = { x: 0, y: 0, width: 400, height: 400 };
  for (const id of ["orphan", "blocked", "explicit-blocked", "allowed", "outer", "inner"]) {
    h.rects.set(h.byTestId(id), rect);
  }
  for (const obs of h.geometry.filter(r => r.active && r.kind === "borderBox")) obs.emit(rect);

  const subscriptions = h.geometry.filter(r => r.active && r.kind === "scrollPosition");
  assert.deepEqual(
    subscriptions.map(r => r.node),
    [h.byTestId("inner")],
  );
  scrollEvt(subscriptions[0], 0, 400, 100);
  assert.equal(paneOffsets(h.byTestId("allowed")).pane.children.length, 5);
  for (const id of ["orphan", "blocked", "explicit-blocked"]) {
    const { pane, lead, trail } = paneOffsets(h.byTestId(id));
    assert.deepEqual([pane.children.length, lead, trail], [0, 400, 0], id);
  }
});

test("VirtualSection queues pre-layout jumps and waits for fresh geometry after rebinding", async t => {
  const h = createHost();
  let attachment;
  const observe = h.host.observeGeometry;
  h.host.observeGeometry = (node, kind, callback, onAttachment) => {
    if (onAttachment) {
      attachment = onAttachment;
      attachment(false);
    }
    return observe(node, kind, callback);
  };
  const mod = await moduleFor(
    t,
    `
    import { VirtualSection, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";
    const [outer, setOuter] = createSignal<NativeNode | null>(null);
    const [inner, setInner] = createSignal<NativeNode | null>(null);
    const [useOuter, setUseOuter] = createSignal(false);
    let controller: VirtualListController;
    export { setUseOuter };
    export const jump = (index: number) => controller.scrollToIndex(index, { align: "start" });
    export const mount = (root: NativeNode) => renderApp(() => (
      <scroll testId="outer" ref={setOuter}>
        <scroll testId="inner" ref={setInner}>
          <box style={{ height: "200px" }} />
          <VirtualSection testId="section" scrollElement={() => useOuter() ? outer() : inner()}
            count={50} itemHeight={20} controller={c => { controller = c; jump(10); }}>
            {item => <text>{item}</text>}
          </VirtualSection>
        </scroll>
      </scroll>
    ), root);
  `,
  );
  const dispose = mountHost(t, h)(() => mod.mount(h.makeNode("root")));
  const section = h.byTestId("section");
  const [inner, outer] = ["inner", "outer"].map(h.byTestId);
  const border = h.geometry.find(r => r.node === section && r.kind === "borderBox");
  const scrollObs = node =>
    h.geometry.find(r => r.active && r.node === node && r.kind === "scrollPosition");
  assert.equal(scrollObs(inner), undefined);
  h.runTurn(() => attachment(true));

  const rect = { x: 0, y: 0, width: 400, height: 100 };
  const innerObs = scrollObs(inner);
  h.rects.set(inner, rect);
  scrollEvt(innerObs, 0, 1200, 100);
  assert.equal(h.scrollCommands.length, 0, "a scroll sample alone cannot drain the jump");
  assert.equal(paneOffsets(section).pane.children.length, 0);

  h.rects.set(section, { ...rect, y: 200 });
  border.emit(h.rects.get(section));
  assert.deepEqual(
    h.scrollCommands.map(({ node, top }) => [node, top]),
    [[inner, 400]],
  );
  assert.ok(paneOffsets(section).pane.children.length > 0);

  h.runTurn(() => mod.setUseOuter(true));
  assert.equal(innerObs.active, false);
  assert.equal(paneOffsets(section).pane.children.length, 0);
  h.runTurn(() => mod.jump(10));
  h.rects.set(outer, rect);
  h.rects.set(section, { ...rect, y: 280 });
  border.emit(h.rects.get(section));
  assert.equal(h.scrollCommands.length, 1, "placement alone cannot drain a jump on a new target");

  const outerObs = scrollObs(outer);
  scrollEvt(outerObs, 40, 1320, 100);
  assert.deepEqual(
    h.scrollCommands.map(({ node, top }) => [node, top]),
    [
      [inner, 400],
      [outer, 520],
    ],
  );
  scrollEvt(outerObs, 40, 1320, 0);
  assert.equal(paneOffsets(section).pane.children.length, 0, "collapsed viewport ignores overscan");

  h.runTurn(() => attachment(false));
  assert.equal(outerObs.active, false);
  h.runTurn(() => mod.jump(20));
  assert.equal(h.scrollCommands.length, 2);
  h.runTurn(dispose);
  assert.equal(border.active, false);
  h.runTurn(() => mod.jump(NaN));
  assert.equal(h.scrollCommands.length, 2);
});

test("measured VirtualSection realignment yields to shared scroller input, rebind, and disposal", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { VirtualSection, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode, VirtualListController } from "@hewel/zgui";
    const [scroller, setScroller] = createSignal<NativeNode | null>(null);
    const [enabled, setEnabled] = createSignal(true);
    let controller: VirtualListController;
    let handled = 0;
    export { setEnabled };
    export const inputCount = () => handled;
    export const jump = () => controller.scrollToIndex(10, { align: "start", behavior: "smooth" });
    export const mount = (root: NativeNode) => renderApp(() => (
      <scroll testId="scroll" ref={setScroller} onWheelCapture={() => { handled++; }} onPointerDown={() => { handled++; }}>
        <box testId="sibling" />
        <VirtualSection testId="section" scrollElement={() => enabled() ? scroller() : null}
          count={50} estimatedItemHeight={20} controller={c => { controller = c; }}>
          {item => <text testId={"row-" + item}>{item}</text>}
        </VirtualSection>
      </scroll>
    ), root);
  `,
  );
  const { timers } = createClock(t);
  const dispose = mountHost(t, h)(() => mod.mount(h.makeNode("root")));
  const [scroller, section, sibling] = ["scroll", "section", "sibling"].map(h.byTestId);
  const rect = { x: 0, y: 0, width: 400, height: 100 };
  h.rects.set(scroller, rect);
  const sample = (y, height = 100) => {
    h.rects.set(section, { ...rect, y: -y });
    scrollEvt(
      h.geometry.find(r => r.active && r.node === scroller && r.kind === "scrollPosition"),
      y,
      1000,
      height,
    );
  };

  for (const interrupt of [
    () => h.dispatch(sibling, "WheelCapture"),
    () => (h.dispatch(sibling, "PointerDownCapture"), h.dispatch(sibling, "PointerDown")),
    () => h.runTurn(() => mod.setEnabled(false)),
    () => h.runTurn(dispose),
  ]) {
    h.runTurn(() => mod.setEnabled(true));
    sample(0, 0);
    assert.equal(paneOffsets(section).pane.children.length, 0);
    sample(0);
    const before = h.scrollCommands.length;
    h.runTurn(mod.jump);
    assert.deepEqual(
      h.scrollCommands.slice(before).map(c => [c.top, c.behavior]),
      [[200, "smooth"]],
    );
    sample(200);
    const [realign] = timers.values();
    assert.ok(realign, "arrival scheduled a measured realignment");

    interrupt();
    assert.equal(timers.size, 0, "the interruption cancels the scheduled realignment");
    realign.cb();
    assert.equal(h.scrollCommands.length, before + 1);
  }
  assert.equal(mod.inputCount(), 2, "both user handlers on the shared scroller still fire");
  assert.equal(
    h.geometry.some(r => r.active),
    false,
  );
});

test("slot pooling preserves a focused item across a sort only if its identity stays at the same index", async t => {
  const h = createHost();
  const mod = await moduleFor(
    t,
    `
    import { VirtualList, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    const a = { label: "A" }, b = { label: "B" }, c = { label: "C" };
    const [items, setItems] = createSignal([a, b, c]);
    export const sortAroundFocus = () => setItems([c, b, a]);
    export const sortThroughFocus = () => setItems([b, c, a]);
    export const mount = (root: NativeNode) => renderApp(() => (
      <VirtualList testId="list" each={items()} keyed="slot" itemHeight={20} initialHeight={60}>
        {item => <field value={item().label} />}
      </VirtualList>
    ), root);
  `,
  );
  mountHost(t, h)(() => mod.mount(h.makeNode("root")));
  const { pane } = paneOffsets(h.byTestId("list"));
  const input = pane.children[1];
  h.dispatch(input, "FocusCapture");

  h.runTurn(mod.sortAroundFocus);
  assert.equal(pane.children[1], input);
  h.runTurn(mod.sortThroughFocus);
  assert.ok(!pane.children.includes(input));
  assert.equal(pane.children[1].props.get("value"), "C");
  assert.equal(input.props.get("value"), "B", "the retired input was never rebound to C");
});

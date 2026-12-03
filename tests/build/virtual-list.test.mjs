import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";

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
    h.geometry.find(r => r.active && r.kind === "borderBox" && r.node.children.includes(node));
  obsOf(above).emit({ x: 0, y: 0, width: 400, height: 150 });
  assert.ok(
    Math.abs(
      h.scrollCommands.at(-1).top - ((50_000 * 54 + 100) / (5_399_996 + 100 - 400)) * maxPhysical,
    ) < 1,
  );
  obsOf(anchor).emit({ x: 0, y: 0, width: 400, height: 50 });
  obsOf(below).emit({ x: 0, y: 0, width: 400, height: 550 });
  assert.ok(
    Math.abs(
      h.scrollCommands.at(-1).top - ((50_000 * 54 + 100) / (5_399_996 + 600 - 400)) * maxPhysical,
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

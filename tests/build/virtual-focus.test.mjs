import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { bundle } from "../../packages/build/src/build.ts";

const sdk = await (async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-vfocus-"));
  try {
    const entry = path.join(dir, "entry.ts");
    await writeFile(
      entry,
      'export { createSignal, flush } from "@hewel/zgui";\nexport { createVirtualFocus } from "@hewel/zgui/primitives";\nexport { mountOwned } from "@hewel/zgui/renderer";\n',
    );
    const { files } = await bundle(entry, { appDirectory: dir, hostEntry: false });
    for (const [name, bytes] of files) await writeFile(path.join(dir, name), bytes);
    return await import(pathToFileURL(path.join(dir, "app.mjs")).href);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
})();
const { createSignal, createVirtualFocus, flush, mountOwned } = sdk;

function makeKeyEvent(key, opts = {}) {
  let prevented = false;
  let stopped = false;
  return {
    type: "keydown",
    key,
    character: key.length === 1 ? key : null,
    keyWithoutModifiers: key,
    deadKey: null,
    code: null,
    physicalCode: null,
    location: "standard",
    repeat: Boolean(opts.repeat),
    isComposing: Boolean(opts.isComposing),
    modifiers: {
      shift: Boolean(opts.shift),
      control: Boolean(opts.control),
      alt: Boolean(opts.alt),
      meta: Boolean(opts.meta),
    },
    preventDefault: () => {
      prevented = true;
    },
    stopPropagation: () => {
      stopped = true;
    },
    stopImmediatePropagation: () => {
      stopped = true;
    },
    get prevented() {
      return prevented;
    },
    get stopped() {
      return stopped;
    },
  };
}

function mountCase(t, config) {
  let api;
  const dispose = mountOwned(() => {
    const [items, setItems] = createSignal(config.initialItems);
    const [columns, setColumns] = createSignal(config.columns ?? 1);
    const [text, setText] = createSignal(config.initialText ?? "");
    const reveals = [];
    const activations = [];
    const vf = createVirtualFocus({
      items,
      getId: item => item.id,
      isDisabled: item => Boolean(item.disabled),
      columns,
      wrap: config.wrap,
      horizontalKeys: config.horizontalKeys,
      textValue: config.editable ? text : undefined,
      onReveal: (id, itemIndex) => reveals.push({ id, itemIndex, activeIdAtReveal: vf.activeId() }),
      onActivate: config.bindActivate === false ? undefined : item => activations.push(item.id),
    });
    api = { vf, setItems, setColumns, setText, reveals, activations };
  });
  t.after(() => dispose());
  return api;
}

const press = (ctx, key, opts) => {
  const ev = makeKeyEvent(key, opts);
  ctx.vf.onKeyDown(ev);
  flush();
  return ev;
};

test("createVirtualFocus 1D navigation updates activeId before onReveal, resolves virtual mounts reactively, and guards cleanup ownership", t => {
  const ctx = mountCase(t, {
    initialItems: [
      { id: "disabled-first", disabled: true },
      { id: "a" },
      { id: "b", disabled: true },
      { id: "c" },
      { id: "d" },
    ],
  });
  assert.deepEqual([ctx.vf.activeId(), ctx.vf.activeNode()], ["a", null]);

  const down = press(ctx, "ArrowDown");
  assert.deepEqual(
    [down.prevented, down.stopped, ctx.vf.activeId(), ctx.vf.activeNode()],
    [true, true, "c", null],
  );
  assert.deepEqual(ctx.reveals, [{ id: "c", itemIndex: 3, activeIdAtReveal: "c" }]);

  // Virtualizer registers node "c", overlapping remount keeps newer node when stale unregisters.
  const [firstNode, newerNode] = [{ id: "row:c:1" }, { id: "row:c:2" }];
  const unregFirst = ctx.vf.register("c", firstNode);
  flush();
  assert.equal(ctx.vf.activeNode(), firstNode);
  const unregNewer = ctx.vf.register("c", newerNode);
  flush();
  assert.equal(ctx.vf.activeNode(), newerNode);
  unregFirst();
  flush();
  assert.deepEqual([ctx.vf.activeNode(), ctx.vf.activeId()], [newerNode, "c"]);

  const revealsBefore = ctx.reveals.length;
  unregNewer();
  flush();
  assert.deepEqual(
    [ctx.vf.activeNode(), ctx.vf.activeId(), ctx.reveals.length],
    [null, "c", revealsBefore],
  );

  // setActive updates logical activeId without forcing reveal and ignores disabled/missing IDs.
  ctx.vf.setActive("d");
  ctx.vf.setActive("b");
  ctx.vf.setActive("missing");
  flush();
  assert.deepEqual([ctx.vf.activeId(), ctx.reveals.length], ["d", revealsBefore]);

  // Removing/disabling active falls back to first enabled without jumping back on re-enable.
  ctx.setItems([{ id: "a" }, { id: "c" }, { id: "d", disabled: true }]);
  flush();
  assert.equal(ctx.vf.activeId(), "a");
  ctx.setItems([{ id: "a" }, { id: "c" }, { id: "d" }]);
  flush();
  assert.equal(ctx.vf.activeId(), "a");

  for (const next of [[{ id: "x", disabled: true }], []]) {
    ctx.setItems(next);
    flush();
    assert.equal(ctx.vf.activeId(), null);
  }
  for (const key of ["ArrowLeft", "ArrowRight"]) assert.equal(press(ctx, key).prevented, false);

  const noWrap = mountCase(t, { initialItems: [{ id: "a" }, { id: "b" }], wrap: false });
  press(noWrap, "ArrowUp");
  assert.equal(noWrap.vf.activeId(), "a");
  press(noWrap, "ArrowDown");
  press(noWrap, "ArrowDown");
  assert.equal(noWrap.vf.activeId(), "b");
});

test("createVirtualFocus 2D grid handles short final row clamping, desiredColumn retention, disabled cells, and endpoints", t => {
  const items6x8 = Array.from({ length: 8 }, (_, i) => ({
    id: `c${i}`,
    ...(i === 2 ? { disabled: true } : {}),
  }));
  const ctx = mountCase(t, { initialItems: items6x8, columns: 6 });

  ctx.vf.setActive("c1");
  press(ctx, "ArrowRight");
  assert.equal(ctx.vf.activeId(), "c3", "skips disabled cell c2");
  press(ctx, "ArrowLeft");
  assert.equal(ctx.vf.activeId(), "c1");
  ctx.vf.setActive("c0");
  press(ctx, "ArrowLeft");
  assert.equal(ctx.vf.activeId(), "c0", "never wraps left across rows");
  ctx.vf.setActive("c5");
  press(ctx, "ArrowRight");
  assert.equal(ctx.vf.activeId(), "c5", "never wraps right across rows");

  // Col 5 clamps to col 1 (c7) on 2-item row, retaining desiredColumn=5 for ArrowUp.
  press(ctx, "ArrowDown");
  assert.equal(ctx.vf.activeId(), "c7");
  press(ctx, "ArrowUp");
  assert.equal(ctx.vf.activeId(), "c5");

  // Horizontal move resets desiredColumn.
  press(ctx, "ArrowDown");
  press(ctx, "ArrowLeft");
  assert.equal(ctx.vf.activeId(), "c6");
  press(ctx, "ArrowUp");
  assert.equal(ctx.vf.activeId(), "c0");

  // Disabled clamped candidate on final row stays put (no sideways search).
  ctx.setItems(items6x8.map(item => (item.id === "c7" ? { ...item, disabled: true } : item)));
  flush();
  ctx.vf.setActive("c5");
  press(ctx, "ArrowDown");
  assert.equal(ctx.vf.activeId(), "c5");

  // Home/End row endpoints, Ctrl+Home/Ctrl+End grid endpoints, and column count change resets desiredColumn.
  ctx.setItems(items6x8);
  flush();
  ctx.vf.setActive("c4");
  for (const [k, opts, want] of [
    ["Home", undefined, "c0"],
    ["End", undefined, "c5"],
    ["End", { control: true }, "c7"],
    ["Home", { control: true }, "c0"],
  ]) {
    press(ctx, k, opts);
    assert.equal(ctx.vf.activeId(), want);
  }

  ctx.vf.setActive("c5");
  press(ctx, "ArrowDown");
  ctx.setColumns(4);
  flush();
  press(ctx, "ArrowUp");
  assert.equal(ctx.vf.activeId(), "c3", "column change resets desiredColumn");
});

test("createVirtualFocus editable vs non-editable key routing, raw empty check, and IME isComposing guard", t => {
  const editable = mountCase(t, {
    initialItems: [{ id: "a" }, { id: "b" }, { id: "c" }, { id: "d" }],
    columns: 2,
    editable: true,
    initialText: "",
  });

  for (const key of [
    "ArrowDown",
    "ArrowUp",
    "ArrowLeft",
    "ArrowRight",
    "Home",
    "End",
    "Enter",
    "Space",
  ]) {
    const ev = press(editable, key, { isComposing: true });
    assert.deepEqual([ev.prevented, ev.stopped], [false, false], key);
  }
  assert.deepEqual([editable.vf.activeId(), editable.activations], ["a", []]);

  assert.equal(press(editable, "ArrowRight").prevented, true);
  assert.equal(editable.vf.activeId(), "b");
  editable.setText(" ");
  flush();
  for (const key of ["ArrowLeft", "ArrowRight", "Home", "End"])
    assert.equal(press(editable, key).prevented, false, key);

  assert.equal(press(editable, "Space").prevented, false);
  assert.equal(press(editable, "Enter").prevented, true);
  press(editable, "Enter", { repeat: true });
  assert.deepEqual(editable.activations, ["b"]);

  for (const [k, opts] of [
    ["ArrowDown", { shift: true }],
    ["ArrowUp", { control: true }],
    ["Tab"],
    ["Escape"],
  ]) {
    assert.equal(press(editable, k, opts).prevented, false, k);
  }

  const neverH = mountCase(t, {
    initialItems: [{ id: "a" }, { id: "b" }],
    columns: 2,
    editable: true,
    horizontalKeys: "never",
  });
  assert.equal(press(neverH, "ArrowRight").prevented, false);

  const alwaysH = mountCase(t, {
    initialItems: [{ id: "a" }, { id: "b" }],
    columns: 2,
    editable: true,
    horizontalKeys: "always",
    initialText: "hello",
  });
  assert.equal(press(alwaysH, "ArrowRight").prevented, true);
  assert.equal(alwaysH.vf.activeId(), "b");

  const nonEdit = mountCase(t, { initialItems: [{ id: "a" }, { id: "b" }], columns: 2 });
  assert.equal(press(nonEdit, "Space").prevented, true);
  press(nonEdit, "Space", { repeat: true });
  assert.deepEqual(nonEdit.activations, ["a"]);
});

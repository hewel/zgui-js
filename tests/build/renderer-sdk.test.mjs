import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";
import { scoreCommandMatch } from "../../packages/ui/dist/components/index.js";
import { sameDocument } from "../../packages/ui/dist/host.js";
import { createSignal, flush, renderApp } from "../../packages/ui/dist/index.js";
import {
  createElement,
  createElementWithText,
  createTextNode,
  insert,
  insertNode,
  instantiateTemplate,
  render,
  renderRegion,
} from "../../packages/ui/dist/renderer/index.js";

const textOf = n =>
  n.tag === "#text" ? (n.props.get("text") ?? "") : n.children.map(textOf).join("");

function bindHost(t, h, mountFn) {
  globalThis.__zgui = h.host;
  const dispose = mountFn();
  t.after(() => {
    const prev = globalThis.__zgui;
    globalThis.__zgui = h.host;
    try {
      dispose?.();
    } finally {
      if (prev && prev !== h.host) globalThis.__zgui = prev;
      else delete globalThis.__zgui;
    }
  });
  return dispose;
}

test("numeric children reach the host as text without recreating the container", async t => {
  const mod = await moduleFor(
    t,
    `
    import { createSignal, renderApp } from "@hewel/zgui";
    import type { NativeChild, NativeNode } from "@hewel/zgui";
    export const [count, setCount] = createSignal(0);
    const Body = (props: { children?: NativeChild }) => <column testId="mixed-numbers">{props.children}</column>;
    export const mount = (root: NativeNode) =>
      renderApp(() => <Body>Count: {count()}{" / "}{["[", 1, ",", [2.5, null, false, ",", -4], "]"]}</Body>, root);
  `,
  );
  const h = createHost();
  bindHost(t, h, () => mod.mount(h.makeNode("root")));
  const panel = h.byTestId("mixed-numbers");
  assert.equal(textOf(panel), "Count: 0 / [1,2.5,-4]");
  for (const next of [5, -2.5, 0]) {
    mod.setCount(next);
    h.flush();
    assert.deepEqual(
      [h.byTestId("mixed-numbers"), textOf(panel)],
      [panel, `Count: ${next} / [1,2.5,-4]`],
    );
  }
});

test("ThemeProvider, CardHeader, and Item preserve keyed child identity and state across reorder", async t => {
  const mod = await moduleFor(
    t,
    `
    import { For, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    import { ThemeProvider, CardHeader, Item } from "@hewel/zgui/components";
    const [order, setOrder] = createSignal(["a", "b"]);
    export const reset = () => setOrder(["a", "b"]);
    export const reorder = () => setOrder(["b", "a"]);
    const Counter = (props: { id: string }) => {
      const [count, setCount] = createSignal(0);
      return <control testId={props.id} onClick={() => setCount(n => n + 1)}>{count()}</control>;
    };
    export const mount = (root: NativeNode, kind: "theme" | "card" | "item") => {
      const Parent = kind === "theme" ? ThemeProvider : kind === "card" ? CardHeader : Item;
      return renderApp(() => <Parent><For each={order()}>{id => <Counter id={id} />}</For></Parent>, root);
    };
  `,
  );

  for (const kind of ["theme", "card", "item"]) {
    const h = createHost();
    globalThis.__zgui = h.host;
    mod.reset();
    const dispose = mod.mount(h.makeNode("root"), kind);
    try {
      const [a, b] = [h.byTestId("a"), h.byTestId("b")];
      h.dispatch(a, "Click");
      assert.equal(textOf(a), "1", kind);
      mod.reorder();
      h.flush();
      assert.deepEqual([h.byTestId("a"), h.byTestId("b"), textOf(a)], [a, b, "1"], kind);
      assert.deepEqual(
        h.host.getParentNode(a).children.map(n => n.props.get("testId")),
        ["b", "a"],
      );
      h.dispatch(a, "Click");
      assert.equal(textOf(a), "2");
    } finally {
      dispose();
      delete globalThis.__zgui;
    }
  }
});

test("renderer lifecycle: stopping disposal, O(1) roving order queries, and mount/cleanup error semantics", async t => {
  const mod = await moduleFor(
    t,
    `
    import { For, onCleanup, renderApp } from "@hewel/zgui";
    import { render } from "@hewel/zgui/renderer";
    import type { NativeNode } from "@hewel/zgui";
    import { RadioGroup, RadioGroupItem } from "@hewel/zgui/components";
    export let cleanups = 0;
    export function mount(root: NativeNode, mode: "app" | "raw", tail: number) {
      cleanups = 0;
      return (mode === "app" ? renderApp : render)(() => <column>
        <RadioGroup defaultValue="b"><For each={["a", "b", "c"]}>{value => {
          onCleanup(() => { cleanups++; });
          return <RadioGroupItem testId={value} value={value} label={value} />;
        }}</For></RadioGroup>
        <For each={Array.from({ length: tail }, (_, i) => i)}>{v => <text>{v}</text>}</For>
      </column>, root);
    }
    export function mountFailing(root: NativeNode, cleanupError?: string) {
      cleanups = 0;
      return renderApp(() => {
        onCleanup(() => { if (cleanupError) throw new Error(cleanupError); cleanups++; });
        throw new Error("mount failed");
      }, root);
    }
  `,
  );

  for (const mode of ["app", "raw"]) {
    const h = createHost();
    globalThis.__zgui = h.host;
    const root = h.makeNode("root");
    const dispose = mod.mount(root, mode, 0);
    assert.deepEqual(
      [h.byTestId("b").props.get("tabIndex"), h.byTestId("a").props.get("tabIndex")],
      [0, -1],
    );
    h.beginStop();
    assert.doesNotThrow(() => dispose());
    assert.deepEqual([h.registrationsAfterStop, mod.cleanups], [[], 3]);
    assert.doesNotThrow(() => dispose());
    assert.equal(mod.cleanups, 3);
    if (mode === "app") assert.deepEqual(root.children, []);
    else h.host.clearRoot(root);
    delete globalThis.__zgui;

    const runs = [0, 100].map(tail => {
      const h2 = createHost();
      globalThis.__zgui = h2.host;
      const r2 = h2.makeNode("root");
      const d2 = mod.mount(r2, mode, tail);
      const count = h2.queries.precedes.length;
      assert.equal(h2.byTestId("b").props.get("tabIndex"), 0);
      d2();
      h2.host.clearRoot(r2);
      delete globalThis.__zgui;
      return count;
    });
    assert.equal(runs[1], runs[0], `${mode}: trailing nodes must not multiply precedes queries`);
  }

  const h = createHost();
  globalThis.__zgui = h.host;
  assert.throws(() => mod.mountFailing(h.makeNode("root")), /mount failed/);
  assert.deepEqual([mod.cleanups, h.clearCalls.length], [1, 1]);
  assert.throws(
    () => mod.mountFailing(h.makeNode("root"), "cleanup failed"),
    e =>
      e instanceof AggregateError &&
      e.errors.map(x => x.message).join("|") === "mount failed|cleanup failed",
  );
  assert.equal(h.clearCalls.length, 2);
  delete globalThis.__zgui;
});

test("ThemeProvider updates root/nested sheets and rejects CSS injection, unknown tokens, and prototype presets", async t => {
  const mod = await moduleFor(
    t,
    `
    import { createSignal, flush, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    import { Badge, ThemeProvider } from "@hewel/zgui/components";
    import type { ColorScheme, Theme } from "@hewel/zgui/components";
    const [scheme, setScheme] = createSignal<ColorScheme>("light");
    const [nestedTheme, setNestedTheme] = createSignal<Theme>({ preset: "ocean" });
    const [nested, setNested] = createSignal(false);
    const [sibling, setSibling] = createSignal(false);
    export const api = { flush, setScheme, setNestedTheme, setNested, setSibling };
    export const mount = (root: NativeNode) => renderApp(() => <>
      <ThemeProvider scheme={scheme()}>
        <Badge testId="badge">Root</Badge>
        {nested() && <ThemeProvider light={nestedTheme()} dark={nestedTheme()}><Badge testId="nested-badge">Nested</Badge></ThemeProvider>}
      </ThemeProvider>
      {sibling() && <ThemeProvider scheme="dark"><Badge testId="sibling-badge">Sibling</Badge></ThemeProvider>}
    </>, root);
  `,
  );

  const h = createHost();
  bindHost(t, h, () => mod.mount(h.makeNode("root")));
  const rootSheet = () => [...h.stylesheets.entries()].find(([, css]) => css.includes(":root"));
  const [rootKey, lightCss] = rootSheet();
  assert.match(rootKey, /^zgui-ui-theme-/);
  assert.match(lightCss, /color-scheme: light/);
  assert.doesNotMatch(lightCss, /@media/);

  mod.api.setScheme("dark");
  h.flush();
  assert.equal(rootSheet()[0], rootKey);
  assert.match(rootSheet()[1], /color-scheme: dark/);

  mod.api.setScheme("system");
  h.flush();
  const [, systemCss] = rootSheet();
  assert.match(systemCss, /@media \(prefers-color-scheme: dark\)/);

  mod.api.setNested(true);
  h.flush();
  const [[nestedKey, nestedCss]] = [...h.stylesheets.entries()].filter(
    ([k, c]) => k !== rootKey && c.includes(".zui-theme-"),
  );
  assert.doesNotMatch(nestedCss, /:root \{/);

  mod.api.setNestedTheme({ preset: "ocean", tokens: { "--zui-color-primary": "#102030" } });
  h.flush();
  const validCss = h.stylesheets.get(nestedKey);
  assert.match(validCss, /--zui-color-primary: #102030/);
  assert.equal(h.stylesheets.get(rootKey), systemCss);

  for (const invalid of [
    { preset: "ocean", tokens: { "--zui-color-primary": "#fff;behavior" } },
    { tokens: { "--zui-bogus": "red" } },
    { preset: "neptune" },
    { preset: "toString" },
    { preset: "constructor" },
    { preset: "__proto__" },
  ]) {
    assert.throws(() => (mod.api.setNestedTheme(invalid), mod.api.flush(), h.flush()), TypeError);
    assert.equal(h.stylesheets.get(nestedKey), validCss);
  }

  mod.api.setNested(false);
  h.flush();
  assert.deepEqual([h.stylesheets.has(nestedKey), h.stylesheets.get(rootKey)], [false, systemCss]);
  mod.api.setSibling(true);
  h.flush();
  assert.equal([...h.stylesheets.values()].filter(c => c.includes(":root")).length, 2);
  mod.api.setSibling(false);
  h.flush();
  assert.equal([...h.stylesheets.values()].filter(c => c.includes(":root")).length, 1);
});

test("same-document overlay portals reuse ThemeProvider stylesheets without install/remove churn", async t => {
  const mod = await moduleFor(
    t,
    `
    import { createSignal, flush, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    import {
      DropdownMenu,
      DropdownMenuContent,
      DropdownMenuTrigger,
      MenuItem,
      ThemeProvider,
    } from "@hewel/zgui/components";
    const [rootOpen, setRootOpen] = createSignal(false);
    const [nestedOpen, setNestedOpen] = createSignal(false);
    export const api = { flush, setRootOpen, setNestedOpen };
    export const mount = (root: NativeNode) =>
      renderApp(
        () => (
          <ThemeProvider scheme="light">
            <DropdownMenu open={rootOpen()} onOpenChange={setRootOpen}>
              <DropdownMenuTrigger testId="root-trigger">Root</DropdownMenuTrigger>
              <DropdownMenuContent>
                <MenuItem testId="root-item">Export CSV</MenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
            <ThemeProvider light={{ preset: "ocean", tokens: { "--zui-color-primary": "#112233" } }}>
              <DropdownMenu open={nestedOpen()} onOpenChange={setNestedOpen}>
                <DropdownMenuTrigger testId="nested-trigger">Nested</DropdownMenuTrigger>
                <DropdownMenuContent>
                  <MenuItem testId="nested-item">Nested CSV</MenuItem>
                </DropdownMenuContent>
              </DropdownMenu>
            </ThemeProvider>
          </ThemeProvider>
        ),
        root,
      );
  `,
  );

  const h = createHost();
  const rootNode = h.makeNode("root");
  const frameQueue = [];
  let nextFrameId = 1;
  h.host.requestAnimationFrame = cb => {
    const id = nextFrameId++;
    frameQueue.push({ id, cb });
    return id;
  };
  h.host.cancelAnimationFrame = id => {
    const idx = frameQueue.findIndex(entry => entry.id === id);
    if (idx >= 0) frameQueue.splice(idx, 1);
  };
  const sheetOps = [];
  const origInstall = h.host.installStylesheet;
  const origRemove = h.host.removeStylesheet;
  h.host.installStylesheet = (name, css) => {
    sheetOps.push({ op: "install", name });
    return origInstall(name, css);
  };
  h.host.removeStylesheet = name => {
    sheetOps.push({ op: "remove", name });
    return origRemove(name);
  };
  bindHost(t, h, () => mod.mount(rootNode));
  h.flush();

  const findTestId = (node, id) => {
    if (node.props.get("testId") === id) return node;
    for (const child of node.children) {
      const found = findTestId(child, id);
      if (found) return found;
    }
    return null;
  };
  const drainExit = async () => {
    while (frameQueue.length > 0) {
      const batch = frameQueue.splice(0);
      for (const { cb } of batch) h.runTurn(() => cb(16));
    }
    await new Promise(resolve => setTimeout(resolve, 0));
    h.flush();
  };

  const [[nestedSheetKey]] = [...h.stylesheets.entries()].filter(([, css]) =>
    css.includes("--zui-color-primary: #112233"),
  );
  const nestedScopeClass = nestedSheetKey.replace(/^zgui-ui-theme-/, "");
  assert.match(nestedScopeClass, /^zui-theme-/);

  // First open under root ThemeProvider may install static component CSS (MenuStyle) once,
  // but must never install a per-portal theme sheet.
  sheetOps.length = 0;
  mod.api.setRootOpen(true);
  h.flush();
  assert.ok(findTestId(rootNode, "root-item"), "root menu item should mount on open");
  assert.deepEqual(
    sheetOps.filter(e => e.name.startsWith("zgui-ui-theme-")),
    [],
    "opening a root-themed menu must not install a theme sheet",
  );

  // Closing and unmounting must remove zero stylesheets.
  sheetOps.length = 0;
  mod.api.setRootOpen(false);
  h.flush();
  await drainExit();
  assert.equal(findTestId(rootNode, "root-item"), null, "root menu should unmount after exit");
  assert.deepEqual(
    sheetOps,
    [],
    "closing a root-themed menu must neither install nor remove sheets",
  );

  // Repeat open/close cycle must incur zero stylesheet operations altogether.
  mod.api.setRootOpen(true);
  h.flush();
  assert.ok(findTestId(rootNode, "root-item"));
  mod.api.setRootOpen(false);
  h.flush();
  await drainExit();
  assert.equal(findTestId(rootNode, "root-item"), null);
  assert.deepEqual(sheetOps, [], "repeated open/close cycles must issue zero stylesheet ops");

  // Nested ThemeProvider portal must reuse the nested provider's class and sheet with zero churn.
  mod.api.setNestedOpen(true);
  h.flush();
  const nestedItem = findTestId(rootNode, "nested-item");
  assert.ok(nestedItem, "nested menu item should mount on open");
  let cur = nestedItem;
  let scopedWrapper = null;
  while (cur) {
    if (cur.props.get("__zguiClass") === nestedScopeClass) {
      scopedWrapper = cur;
      break;
    }
    cur = h.host.getParentNode(cur);
  }
  assert.ok(
    scopedWrapper,
    "nested portal must inherit the enclosing nested provider's scope class",
  );
  assert.deepEqual(scopedWrapper.channels.get("__zguiInvariantStyle"), { display: "contents" });
  assert.deepEqual(sheetOps, [], "opening a nested-themed menu must not install a new stylesheet");

  mod.api.setNestedOpen(false);
  h.flush();
  await drainExit();
  assert.equal(findTestId(rootNode, "nested-item"), null);
  assert.deepEqual(sheetOps, [], "closing a nested-themed menu must not remove any stylesheet");
});

test("scoreCommandMatch ranks exact > prefix > substring > fuzzy and rejects non-matches", () => {
  const exact = scoreCommandMatch({ id: "1", label: "save" }, "save");
  const prefix = scoreCommandMatch({ id: "2", label: "save all changes" }, "save");
  const sub = scoreCommandMatch({ id: "3", label: "auto save file" }, "save");
  const fuzzy = scoreCommandMatch({ id: "4", label: "show available views everywhere" }, "save");
  const multi = scoreCommandMatch(
    { id: "6", label: "Open Workspace Settings", group: "Navigation" },
    "open nav",
  );
  assert.ok(exact !== null && prefix !== null && sub !== null && fuzzy !== null);
  assert.ok(exact > prefix && prefix > sub && sub > fuzzy);
  assert.equal(scoreCommandMatch({ id: "5", label: "open terminal" }, "save"), null);
  assert.ok(multi !== null && multi > 0);
});

test("compiled template lazy internal nodes register node->bridge ownership on first event and navigation", async t => {
  const mod = await moduleFor(
    t,
    `
    import { mountStylesheet, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    export let targetBound = false;
    export const mount = (root: NativeNode) =>
      renderApp(
        () => (
          <control
            testId="btn"
            onClick={e => {
              // mountStylesheet with explicit target uses bridgeForTarget(e.target), which requires nodeBridges registration.
              const remove = mountStylesheet("lazy-target-check", ".x { color: red; }", e.target);
              remove();
              targetBound = true;
            }}
          >
            <text class="lbl">Delete</text>
          </control>
        ),
        root,
      );
  `,
  );
  const h = createHost();
  const templates = [];
  let eventInvoker = null;
  h.host.setEventInvoker = fn => {
    eventInvoker = fn;
  };
  h.host.compileTemplate = spec => templates.push(spec) - 1;
  h.host.instantiateTemplate = id => {
    const spec = templates[id];
    const tags = [
      "box",
      "row",
      "column",
      "stack",
      "text",
      "label",
      "scroll",
      "control",
      "field",
      "editor",
      "image",
      "vector",
    ];
    const nodes = spec.n.map(item => {
      const node =
        item.t === -1 ? h.host.createTextNode(item.x ?? "") : h.host.createElement(tags[item.t]);
      if (item.a) {
        for (let i = 0; i < item.a.length; i += 2)
          h.host.setProperty(node, item.a[i], item.a[i + 1]);
      }
      return node;
    });
    for (let i = 0; i < spec.n.length; i++) {
      if (spec.n[i].p >= 0) h.host.insertNode(nodes[spec.n[i].p], nodes[i], null);
    }
    return spec.e.length === 1 ? nodes[spec.e[0]] : spec.e.map(i => nodes[i]);
  };
  bindHost(t, h, () => mod.mount(h.makeNode("root")));
  assert.ok(templates.length >= 1, "compiled bundle must use compileTemplate/instantiateTemplate");
  const btn = h.byTestId("btn");
  // Internal <text class="lbl"> child was NEVER passed through rememberBridge on instantiation.
  const internalTextEl = btn.children[0];
  assert.ok(internalTextEl && internalTextEl.tag === "text");
  const handler = btn.callbacks.onClick;
  assert.equal(typeof handler, "function");
  assert.equal(typeof eventInvoker, "function");
  eventInvoker(handler, { type: "click", target: internalTextEl, currentTarget: btn });
  assert.equal(
    mod.targetBound,
    true,
    "event invoker must bind bridge for lazily-exposed internal template targets",
  );
});

function instrumentBridge(bridge) {
  const counts = { getParentNode: 0, insertNode: 0, removeNode: 0, clearRoot: 0 };
  const fail = { insertNode: false, removeNode: false, clearRoot: false };
  const hooks = { afterInsert: null, afterRemove: null, afterClear: null };
  const origGetParent = bridge.getParentNode;
  const origInsert = bridge.insertNode;
  const origRemove = bridge.removeNode;
  const origClear = bridge.clearRoot;
  bridge.getParentNode = node => {
    counts.getParentNode += 1;
    return origGetParent(node);
  };
  bridge.insertNode = (parent, node, anchor) => {
    counts.insertNode += 1;
    if (fail.insertNode === "before" || fail.insertNode === true) throw new Error("insert boom");
    const result = origInsert(parent, node, anchor);
    hooks.afterInsert?.(parent, node, anchor);
    if (fail.insertNode === "after") throw new Error("insert post-commit boom");
    return result;
  };
  bridge.removeNode = (parent, node) => {
    counts.removeNode += 1;
    if (fail.removeNode === "before" || fail.removeNode === true) throw new Error("remove boom");
    const result = origRemove(parent, node);
    hooks.afterRemove?.(parent, node);
    if (fail.removeNode === "after") throw new Error("remove post-commit boom");
    return result;
  };
  bridge.clearRoot = root => {
    counts.clearRoot += 1;
    if (fail.clearRoot === "before" || fail.clearRoot === true) throw new Error("clear boom");
    const result = origClear(root);
    hooks.afterClear?.(root);
    if (fail.clearRoot === "after") throw new Error("clear post-commit boom");
    return result;
  };
  return { counts, fail, hooks };
}

function wireTemplateFastPath(h) {
  const templates = [];
  const tags = [
    "box",
    "row",
    "column",
    "stack",
    "text",
    "label",
    "scroll",
    "control",
    "field",
    "editor",
    "image",
    "vector",
  ];
  h.host.setEventInvoker = () => {};
  h.host.createElementWithText = (tagId, staticProps, text) => {
    const node = h.host.createElement(tags[tagId]);
    if (staticProps) {
      for (const [key, value] of Object.entries(staticProps)) {
        if (key !== "children") h.host.setProperty(node, key, value);
      }
    }
    const textNode = h.host.createTextNode(text);
    h.host.insertNode(node, textNode, null);
    return node;
  };
  h.host.compileTemplate = spec => templates.push(spec) - 1;
  h.host.instantiateTemplate = id => {
    const spec = templates[id];
    const nodes = spec.n.map(item => {
      const node =
        item.t === -1 ? h.host.createTextNode(item.x ?? "") : h.host.createElement(tags[item.t]);
      if (item.a) {
        for (let i = 0; i < item.a.length; i += 2) {
          h.host.setProperty(node, item.a[i], item.a[i + 1]);
        }
      }
      return node;
    });
    for (let i = 0; i < spec.n.length; i++) {
      if (spec.n[i].p >= 0) h.host.insertNode(nodes[spec.n[i].p], nodes[i], null);
    }
    return spec.e.length === 1 ? nodes[spec.e[0]] : spec.e.map(i => nodes[i]);
  };
  return templates;
}

test("knownParent cache eliminates getParentNode calls across For reconciliation, reparenting, createElementWithText, and templates", async t => {
  const mod = await moduleFor(
    t,
    `
    import { For, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    export const mount = (root: NativeNode) => {
      const [items, setItems] = createSignal(["a", "b", "c", "d"]);
      const dispose = renderApp(
        () => (
          <column testId="list">
            <For each={items()}>{id => <row testId={id}><text>{id}</text></row>}</For>
            <text testId="tail">tail</text>
          </column>
        ),
        root,
      );
      return { dispose, setItems };
    };
  `,
  );

  for (const fastPath of [false, true]) {
    const h = createHost();
    if (fastPath) wireTemplateFastPath(h);
    const { counts } = instrumentBridge(h.host);
    globalThis.__zgui = h.host;
    let mounted;
    try {
      mounted = mod.mount(h.makeNode("root"));
      assert.equal(counts.getParentNode, 0, `fastPath=${fastPath}: initial mount`);
      const assertList = expected => {
        const list = h.byTestId("list");
        const visible = list.children.filter(n => n.tag !== "#text");
        assert.deepEqual(
          visible.map(n => n.props.get("testId")),
          [...expected, "tail"],
          `fastPath=${fastPath}: visible ids for [${expected.join(",")}]`,
        );
        assert.deepEqual(
          visible.map(textOf),
          [...expected, "tail"],
          `fastPath=${fastPath}: visible text for [${expected.join(",")}]`,
        );
        assert.equal(
          textOf(list),
          `${expected.join("")}tail`,
          `fastPath=${fastPath}: full list text for [${expected.join(",")}]`,
        );
      };
      assertList(["a", "b", "c", "d"]);

      // Reorder, partial shrink, prepend/append, clear to empty, and repopulate.
      for (const next of [["d", "b", "c", "a"], ["b", "a"], ["e", "b", "f"], [], ["a", "b"]]) {
        mounted.setItems(next);
        h.flush();
        assertList(next);
        assert.equal(
          counts.getParentNode,
          0,
          `fastPath=${fastPath}: <For> reconciliation after [${next.join(",")}]`,
        );
      }
    } finally {
      mounted?.dispose();
      delete globalThis.__zgui;
    }
  }

  // Direct reparenting, removal, createElementWithText, and exposed-root / exposed-child templates.
  for (const fastPath of [false, true]) {
    const h = createHost();
    if (fastPath) wireTemplateFastPath(h);
    const { counts } = instrumentBridge(h.host);
    globalThis.__zgui = h.host;
    try {
      const parentA = createElement("column");
      const parentB = createElement("column");
      const freshEl = createElement("box");
      const freshText = createTextNode("fresh");
      const textHost = createElementWithText("text", { testId: "txt" }, "hello");

      // Newly created nodes are cached as detached (null), so cleanChildren sees isParent === false.
      const removesBefore = counts.removeNode;
      insert(parentA, createElement("box"), undefined, [freshEl, freshText, textHost]);
      assert.equal(counts.getParentNode, 0);
      assert.equal(counts.removeNode, removesBefore);

      // Attach to parentA, verify live, reparent to parentB, then detach via cleanChildren -> removeNode.
      insertNode(parentA, textHost, null);
      const insertsBeforeLiveA = counts.insertNode;
      insert(parentA, [textHost], null, [textHost]);
      assert.equal(counts.insertNode, insertsBeforeLiveA);

      insertNode(parentB, textHost, null);
      const removesBeforeOldParent = counts.removeNode;
      insert(parentA, createElement("box"), undefined, [textHost]);
      assert.equal(
        counts.removeNode,
        removesBeforeOldParent,
        "reparented node no longer reports parentA",
      );
      const insertsBeforeLiveB = counts.insertNode;
      insert(parentB, [textHost], null, [textHost]);
      assert.equal(counts.insertNode, insertsBeforeLiveB);

      const removesBeforeDetach = counts.removeNode;
      insert(parentB, createElement("box"), undefined, [textHost]);
      assert.equal(
        counts.removeNode,
        removesBeforeDetach + 1,
        "cleanChildren detaches via removeNode",
      );
      const removesAfterDetach = counts.removeNode;
      insert(parentB, createElement("box"), undefined, [textHost]);
      assert.equal(counts.removeNode, removesAfterDetach, "removed node reports detached");

      // Single exposed root (p === -1) and multi-exposed parent+child (p >= 0 in spec.e).
      const singleRoot = instantiateTemplate({
        n: [{ t: 0, p: -1 }],
        e: [0],
      });
      const removesBeforeSingleRoot = counts.removeNode;
      insert(parentA, createElement("box"), undefined, [singleRoot]);
      assert.equal(counts.removeNode, removesBeforeSingleRoot);

      const [tplRoot, tplChild] = instantiateTemplate({
        n: [
          { t: 0, p: -1 },
          { t: 4, p: 0 },
        ],
        e: [0, 1],
      });
      const removesBeforeTplRoot = counts.removeNode;
      insert(parentA, createElement("box"), undefined, [tplRoot]);
      assert.equal(counts.removeNode, removesBeforeTplRoot);
      const insertsBeforeTplChild = counts.insertNode;
      insert(tplRoot, [tplChild], null, [tplChild]);
      assert.equal(counts.insertNode, insertsBeforeTplChild);

      assert.equal(
        counts.getParentNode,
        0,
        `fastPath=${fastPath}: zero bridge.getParentNode calls expected`,
      );
    } finally {
      delete globalThis.__zgui;
    }
  }
});

test("knownParent misses once and memoizes for exposed template nodes under unexposed parents", () => {
  const h = createHost();
  wireTemplateFastPath(h);
  const { counts } = instrumentBridge(h.host);
  globalThis.__zgui = h.host;
  try {
    // Multi-exposed template where node 2's parent (node 1) is NOT in spec.e.
    const [rootEl, leafEl] = instantiateTemplate({
      n: [
        { t: 0, p: -1 },
        { t: 1, p: 0 },
        { t: 4, p: 1 },
      ],
      e: [0, 2],
    });
    const unexposedRow = rootEl.children[0];
    assert.ok(unexposedRow && unexposedRow.tag === "row");

    // Exposed root (p === -1) is primed null -> zero bridge queries.
    const removesBeforeRoot = counts.removeNode;
    insert(unexposedRow, createElement("box"), undefined, [rootEl]);
    assert.equal(counts.getParentNode, 0);
    assert.equal(counts.removeNode, removesBeforeRoot);

    // Leaf under unexposed parent misses once, queries bridge, and memoizes.
    const insertsBefore = counts.insertNode;
    insert(unexposedRow, [leafEl], null, [leafEl]);
    assert.equal(counts.getParentNode, 1);
    assert.equal(counts.insertNode, insertsBefore);

    insert(unexposedRow, [leafEl], null, [leafEl]);
    assert.equal(counts.getParentNode, 1, "subsequent lookup hits memoized parent");

    // Single-exposed template where the sole exposed node has an unexposed parent.
    const soloLeaf = instantiateTemplate({
      n: [
        { t: 0, p: -1 },
        { t: 4, p: 0 },
      ],
      e: [1],
    });
    const soloParent = h.host.getParentNode(soloLeaf);
    assert.ok(soloParent && soloParent.tag === "box");
    counts.getParentNode = 0;

    insert(soloParent, [soloLeaf], null, [soloLeaf]);
    assert.equal(counts.getParentNode, 1);
    insert(soloParent, [soloLeaf], null, [soloLeaf]);
    assert.equal(counts.getParentNode, 1, "single-exposed unexposed-parent lookup memoizes");
  } finally {
    delete globalThis.__zgui;
  }
});

test("clearRoot via renderApp and renderRegion invalidates cached parents", () => {
  // 1. renderApp
  {
    const h = createHost();
    const { counts } = instrumentBridge(h.host);
    globalThis.__zgui = h.host;
    try {
      const root = h.makeNode("root");
      let childA;
      let childB;
      let grandchild;
      const dispose = renderApp(() => {
        childA = createElement("box");
        childB = createElement("box");
        grandchild = createElement("text");
        insertNode(childA, grandchild, null);
        return [childA, childB];
      }, root);
      insert(root, [childA, childB], null, [childA, childB]);
      insert(childA, [grandchild], null, [grandchild]);
      assert.equal(counts.getParentNode, 0);

      dispose();
      assert.equal(counts.clearRoot, 1);
      const removesBefore = counts.removeNode;
      insert(root, createElement("box"), undefined, [childA, childB]);
      assert.equal(
        counts.getParentNode,
        2,
        "renderApp clearRoot must invalidate cached parents for all prior children",
      );
      assert.equal(
        counts.removeNode,
        removesBefore,
        "cleared children must not falsely report root",
      );
      insert(childA, [grandchild], null, [grandchild]);
      assert.equal(counts.getParentNode, 3, "renderApp clearRoot must invalidate nested children");
    } finally {
      delete globalThis.__zgui;
    }
  }

  // 2. renderRegion (distinct bridge not bound to globalThis.__zgui)
  {
    const h = createHost();
    const { counts } = instrumentBridge(h.host);
    const root = h.makeNode("root");
    let childA;
    let childB;
    let grandchild;
    const dispose = renderRegion(
      () => {
        childA = createElement("box");
        childB = createElement("box");
        grandchild = createElement("text");
        insertNode(childA, grandchild, null);
        return [childA, childB];
      },
      root,
      h.host,
    );
    insert(root, [childA, childB], null, [childA, childB]);
    insert(childA, [grandchild], null, [grandchild]);
    assert.equal(counts.getParentNode, 0);

    dispose();
    assert.equal(counts.clearRoot, 1);
    const removesBefore = counts.removeNode;
    insert(root, h.makeNode("box"), undefined, [childA, childB]);
    assert.equal(
      counts.getParentNode,
      2,
      "renderRegion clearRoot must invalidate cached parents for all prior children",
    );
    assert.equal(
      counts.removeNode,
      removesBefore,
      "cleared region children must not falsely report root",
    );
    insert(childA, [grandchild], null, [grandchild]);
    assert.equal(counts.getParentNode, 3, "renderRegion clearRoot must invalidate nested children");
  }
});

test("throwing and re-entrant insertNode, removeNode, and clearRoot never retain stale cached parents", () => {
  const h = createHost();
  const { counts, fail, hooks } = instrumentBridge(h.host);
  globalThis.__zgui = h.host;
  try {
    const root = h.makeNode("root");
    let parentA;
    let parentB;
    let parentC;
    let child;
    const dispose = renderApp(() => {
      parentA = createElement("box");
      parentB = createElement("box");
      parentC = createElement("box");
      child = createElement("text");
      insertNode(parentA, child, null);
      return [parentA, parentB, parentC];
    }, root);

    // 1. Pre-commit throw invalidates child so the next lookup verifies native truth (parentA).
    fail.insertNode = "before";
    assert.throws(() => insertNode(parentB, child, null), /insert boom/);
    fail.insertNode = false;
    const getsBeforePre = counts.getParentNode;
    const insertsBeforePre = counts.insertNode;
    insert(parentA, [child], null, [child]);
    assert.equal(counts.getParentNode, getsBeforePre + 1, "pre-commit throw invalidates child");
    assert.equal(counts.insertNode, insertsBeforePre, "child is still under parentA");

    // 2. Post-commit throw (mirroring native sync_geometry_attachment) must NOT keep stale parentA.
    fail.insertNode = "after";
    assert.throws(() => insertNode(parentB, child, null), /insert post-commit boom/);
    fail.insertNode = false;
    const getsBeforePostInsert = counts.getParentNode;
    const insertsBeforePostInsert = counts.insertNode;
    insert(parentB, [child], null, [child]);
    assert.equal(
      counts.getParentNode,
      getsBeforePostInsert + 1,
      "post-commit insert throw queries committed parent",
    );
    assert.equal(counts.insertNode, insertsBeforePostInsert, "child now reports committed parentB");

    // 3. Re-entrant reparenting during insertNode must NOT be clobbered when outer returns.
    let nestedRan = false;
    hooks.afterInsert = (_parent, moved) => {
      if (!nestedRan && moved === child) {
        nestedRan = true;
        insertNode(parentC, child, null);
      }
    };
    insertNode(parentA, child, null);
    hooks.afterInsert = null;
    assert.equal(nestedRan, true);
    const getsBeforeNested = counts.getParentNode;
    const insertsBeforeNested = counts.insertNode;
    insert(parentC, [child], null, [child]);
    assert.equal(counts.getParentNode, getsBeforeNested, "nested insertNode cached parentC");
    assert.equal(
      counts.insertNode,
      insertsBeforeNested,
      "outer insertNode did not clobber parentC",
    );

    // 4. Post-commit throw during removeNode must NOT keep stale parentC.
    fail.removeNode = "after";
    assert.throws(
      () => insert(parentC, createElement("box"), undefined, [child]),
      /remove post-commit boom/,
    );
    fail.removeNode = false;
    const getsBeforePostRemove = counts.getParentNode;
    const removesBeforePostRemove = counts.removeNode;
    insert(parentC, createElement("box"), undefined, [child]);
    assert.equal(
      counts.getParentNode,
      getsBeforePostRemove + 1,
      "post-commit remove throw queries committed detached state",
    );
    assert.equal(
      counts.removeNode,
      removesBeforePostRemove,
      "detached child must not trigger a second removeNode",
    );

    // 5. Re-entrant reattach during removeNode must NOT be overwritten with null when outer returns.
    insertNode(parentA, child, null);
    let rescued = false;
    hooks.afterRemove = (_parent, removed) => {
      if (!rescued && removed === child) {
        rescued = true;
        insertNode(parentB, child, null);
      }
    };
    insert(parentA, createElement("box"), undefined, [child]);
    hooks.afterRemove = null;
    assert.equal(rescued, true);
    const getsBeforeRescue = counts.getParentNode;
    const insertsBeforeRescue = counts.insertNode;
    insert(parentB, [child], null, [child]);
    assert.equal(counts.getParentNode, getsBeforeRescue, "re-entrant rescue cached parentB");
    assert.equal(counts.insertNode, insertsBeforeRescue, "outer removeNode did not clobber rescue");

    // 6. Post-commit throw during clearRoot still invalidates pre-clear parents.
    fail.clearRoot = "after";
    assert.throws(() => dispose(), /clear post-commit boom/);
    fail.clearRoot = false;
    const getsBeforePostClear = counts.getParentNode;
    const removesBeforePostClear = counts.removeNode;
    insert(root, createElement("box"), undefined, [parentA, parentB]);
    assert.equal(
      counts.getParentNode,
      getsBeforePostClear + 2,
      "post-commit clearRoot throw invalidates pre-clear cached parents",
    );
    assert.equal(counts.removeNode, removesBeforePostClear);
  } finally {
    delete globalThis.__zgui;
  }
});

test("knownParent obeys native retirement epoch, reset overflow, topology mismatch, and disposal", () => {
  const h = createHost();
  const epoch = new Uint32Array(4);
  let retiredQueue = [];
  const retiredSet = new WeakSet();
  let disposed = false;
  const origInsert = h.host.insertNode;
  const origRemove = h.host.removeNode;
  const origGetParent = h.host.getParentNode;
  h.host.insertNode = (parent, node, anchor) => {
    const r = origInsert(parent, node, anchor);
    epoch[3] = (epoch[3] + 1) >>> 0;
    return r;
  };
  h.host.removeNode = (parent, node) => {
    const r = origRemove(parent, node);
    epoch[3] = (epoch[3] + 1) >>> 0;
    return r;
  };
  h.host.getParentNode = node => {
    if (disposed) throw new ReferenceError("bridge has been disposed");
    if (retiredSet.has(node)) throw new TypeError("native node handle is stale");
    return origGetParent(node);
  };
  h.host.enableNodeRetirementTracking = () => epoch;
  h.host.takeRetiredNodes = () => {
    const out = retiredQueue;
    retiredQueue = [];
    return out;
  };
  const { counts } = instrumentBridge(h.host);

  globalThis.__zgui = h.host;
  try {
    const parent = createElement("column");
    const live = createElement("box");
    const doomed = createElement("box");
    const doomedChild = createElement("text");
    insertNode(parent, live, null);
    insertNode(parent, doomed, null);
    insertNode(doomed, doomedChild, null);

    // Same-turn detach hits cache and stays live until turn end.
    insert(parent, createElement("box"), undefined, [doomed]);
    assert.equal(counts.getParentNode, 0);
    insert(parent, createElement("box"), undefined, [doomed]);
    assert.equal(counts.getParentNode, 0, "same-turn detached lookup stays cached");

    // End of turn retires doomed + doomedChild; live remains cached.
    retiredSet.add(doomed);
    retiredSet.add(doomedChild);
    retiredQueue = [doomed, doomedChild];
    epoch[0] = (epoch[0] + 1) >>> 0;

    insert(parent, [live], null, [live]);
    assert.equal(
      counts.getParentNode,
      0,
      "unrelated live node stays cached after incremental retire",
    );
    assert.throws(
      () => insert(parent, createElement("box"), undefined, [doomed]),
      /native node handle is stale/,
    );
    assert.throws(
      () => insert(doomed, createElement("box"), undefined, [doomedChild]),
      /native node handle is stale/,
    );

    // Out-of-band raw bridge mutation bumps topology epoch and drops stale cached parent.
    const otherParent = createElement("column");
    origInsert(otherParent, live, null);
    epoch[3] = (epoch[3] + 1) >>> 0;
    const getsBeforeRaw = counts.getParentNode;
    insert(otherParent, [live], null, [live]);
    assert.equal(counts.getParentNode, getsBeforeRaw + 1, "topology mismatch invalidates cache");

    // Disposed slot forces bridge validation even for cached live nodes.
    disposed = true;
    epoch[2] = 1;
    assert.throws(() => insert(otherParent, [live], null, [live]), /bridge has been disposed/);
  } finally {
    delete globalThis.__zgui;
  }
});

test("render() mode knownParent cache hits keep root registered in nodeBridges for sameDocument", () => {
  const h = createHost();
  const { counts } = instrumentBridge(h.host);
  globalThis.__zgui = h.host;
  const root = h.makeNode("root");
  assert.equal(sameDocument(root, root), false, "unmounted root starts unregistered");
  let childA;
  let childB;
  let marker;
  let setItems;
  const dispose = render(() => {
    childA = createElement("text");
    childB = createElement("text");
    marker = createElement("box");
    let items;
    [items, setItems] = createSignal([childA, childB]);
    return [() => items(), marker];
  }, root);
  try {
    assert.equal(sameDocument(root, childA), true);
    assert.equal(sameDocument(root, marker), true);

    // Reconcile and clear through cached getParentNode hits with zero bridge queries.
    setItems([childB, childA]);
    flush();
    setItems([childB]);
    flush();
    setItems([]);
    flush();

    assert.equal(counts.getParentNode, 0);
    assert.equal(sameDocument(root, childA), true);
    assert.equal(sameDocument(root, childB), true);
    assert.equal(sameDocument(root, marker), true);
  } finally {
    dispose();
    delete globalThis.__zgui;
  }
});

function wireTemplateSlotsFastPath(h) {
  const templates = wireTemplateFastPath(h);
  const retained = new Map();
  const stats = { instantiateSlots: 0, staticFastMounts: 0, reactiveMounts: 0, takeSlots: 0 };
  const tags = [
    "box",
    "row",
    "column",
    "stack",
    "text",
    "label",
    "scroll",
    "control",
    "field",
    "editor",
    "image",
    "vector",
  ];
  h.host.instantiateTemplateSlots = (id, values, retainSlots = false) => {
    stats.instantiateSlots += 1;
    if (retainSlots) stats.reactiveMounts += 1;
    else stats.staticFastMounts += 1;
    const spec = templates[id];
    const nodes = spec.n.map(item => {
      const node =
        item.t === -1 ? h.host.createTextNode(item.x ?? "") : h.host.createElement(tags[item.t]);
      if (item.a) {
        for (let i = 0; i < item.a.length; i += 2) {
          h.host.setProperty(node, item.a[i], item.a[i + 1]);
        }
      }
      return node;
    });
    for (let i = 0; i < spec.n.length; i++) {
      if (spec.n[i].p >= 0) h.host.insertNode(nodes[spec.n[i].p], nodes[i], null);
    }
    if (values != null && spec.s) {
      for (let s = 0; s < spec.s.length; s++) {
        const slot = spec.s[s];
        const val = values[s];
        const target = nodes[slot.i];
        if (slot.k !== undefined) {
          h.host.setProperty(target, slot.k, val);
        } else if ((typeof val === "string" && val.length > 0) || typeof val === "number") {
          h.host.insertNode(target, h.host.createTextNode(String(val)), null);
        }
      }
    }
    if (retainSlots && spec.u && spec.u.length > 0) {
      retained.set(
        nodes[0],
        spec.u.map(idx => nodes[idx]),
      );
    }
    return spec.e.length === 1 ? nodes[spec.e[0]] : spec.e.map(i => nodes[i]);
  };
  h.host.takeTemplateSlots = root => {
    stats.takeSlots += 1;
    const list = retained.get(root);
    if (!list) throw new ReferenceError("template slots unavailable");
    retained.delete(root);
    return list;
  };
  return { templates, stats, retained };
}

test("batched template slots take 0-effect static path for plain data and 1-effect reactive path for signals, stores, and dynamic slot types", async t => {
  const mod = await moduleFor(
    t,
    `
    import { createSignal, createStore, renderApp } from "@hewel/zgui";
    import type { NativeChild, NativeNode } from "@hewel/zgui";

    interface Order {
      readonly num: string;
      readonly customer: string;
      readonly pillClass: string;
      readonly progress: number;
    }

    function OrderRow(props: { readonly testId: string; readonly order: Order }) {
      return (
        <row testId={props.testId} class="order">
          <text class="num">{props.order.num}</text>
          <text class="cust">{props.order.customer}</text>
          <box class={props.order.pillClass} style={{ width: \`\${props.order.progress}%\` }} />
        </row>
      );
    }

    function FlexSlot(props: { readonly content: () => NativeChild }) {
      return (
        <row testId="flex-slot">
          <box testId="flex-inner">{props.content()}</box>
        </row>
      );
    }

    function ArraySlot(props: { readonly items: () => NativeChild }) {
      return (
        <row testId="array-slot-host">
          <box testId="array-slot">{props.items()}</box>
        </row>
      );
    }

    export function mount(root: NativeNode) {
      const plainOrder: Order = {
        num: "#100",
        customer: "Static Ada",
        pillClass: "pill ok",
        progress: 40,
      };
      const [sigOrder, setSigOrder] = createSignal<Order>({
        num: "#200",
        customer: "Signal Grace",
        pillClass: "pill warn",
        progress: 60,
      });
      const [store, setStore] = createStore<{ order: Order }>({
        order: {
          num: "#300",
          customer: "Store Linus",
          pillClass: "pill info",
          progress: 75,
        },
      });
      const [innerText, setInnerText] = createSignal("inner-0");
      const [slotVal, setSlotVal] = createSignal<NativeChild>("init-str");
      const [proxyName, setProxyName] = createSignal("Proxy Turing");
      const [showExtra, setShowExtra] = createSignal(false);
      const storeOrder = store.order;
      // Custom non-Solid ES6 Proxy with only a get trap (plain backing target, no $PROXY symbol):
      // must NOT be misclassified as static data.
      const customProxyOrder: Order = new Proxy(
        {
          num: "#400",
          customer: "stale-backing",
          pillClass: "pill proxy",
          progress: 25,
        },
        {
          get(target, prop, receiver) {
            if (prop === "customer") return proxyName();
            return Reflect.get(target, prop, receiver);
          },
        },
      );
      const keptField = <field testId="kept-field" defaultValue="keep-focus" />;
      const extraBadge = <text testId="extra-badge">+1</text>;

      const dispose = renderApp(
        () => (
          <column>
            <OrderRow testId="plain-row" order={plainOrder} />
            <OrderRow testId="signal-row" order={sigOrder()} />
            <OrderRow testId="store-row" order={storeOrder} />
            <OrderRow testId="proxy-row" order={customProxyOrder} />
            <FlexSlot content={slotVal} />
            <ArraySlot items={() => [keptField, showExtra() ? extraBadge : null]} />
          </column>
        ),
        root,
      );

      return {
        dispose,
        setSigOrder,
        setStore,
        setProxyName,
        setShowExtra,
        setSlotVal,
        setInnerText,
        innerAccessor: () => innerText(),
        makeBadge: (txt: string) => <text testId="dyn-badge">{txt}</text>,
      };
    }
  `,
  );

  const h = createHost();
  const { stats } = wireTemplateSlotsFastPath(h);
  let keptFieldRemovals = 0;
  const origRemoveNode = h.host.removeNode;
  h.host.removeNode = (parent, node) => {
    if (node?.props?.get("testId") === "kept-field") keptFieldRemovals += 1;
    return origRemoveNode(parent, node);
  };
  globalThis.__zgui = h.host;
  let api;
  try {
    api = mod.mount(h.makeNode("root"));

    // Plain data row takes 0-effect static path (retainSlots=false); signal, store, custom Proxy, FlexSlot, and array-slot take reactive path.
    assert.equal(stats.staticFastMounts, 1, "only plainOrder must use 0-effect static fast path");
    assert.equal(
      stats.reactiveMounts,
      5,
      "signal getter, store proxy, custom ES6 Proxy, FlexSlot, and array-slot must use reactive path",
    );
    assert.equal(
      stats.takeSlots,
      1,
      "only initial complex array-slot claims slot targets at mount; primitive reactive rows defer until first update",
    );

    assert.equal(textOf(h.byTestId("plain-row")), "#100Static Ada");
    assert.equal(textOf(h.byTestId("signal-row")), "#200Signal Grace");
    assert.equal(textOf(h.byTestId("store-row")), "#300Store Linus");
    assert.equal(textOf(h.byTestId("proxy-row")), "#400Proxy Turing");
    assert.equal(textOf(h.byTestId("flex-inner")), "init-str");

    // 1. Signal getter prop updates text, class, and style slots and claims slot targets once.
    api.setSigOrder({
      num: "#201",
      customer: "Signal Hopper",
      pillClass: "pill done",
      progress: 100,
    });
    h.flush();
    assert.equal(stats.takeSlots, 2);
    const sigRow = h.byTestId("signal-row");
    assert.equal(textOf(sigRow), "#201Signal Hopper");
    assert.equal(sigRow.children[2].props.get("class"), "pill done");
    assert.deepEqual(sigRow.children[2].props.get("style"), { width: "100%" });

    // 2. Solid store proxy passed as plain data prop (`order={storeOrder}`) tracks field mutations.
    api.setStore(draft => {
      draft.order.customer = "Store Torvalds";
      draft.order.progress = 90;
    });
    h.flush();
    assert.equal(stats.takeSlots, 3);
    const storeRow = h.byTestId("store-row");
    assert.equal(textOf(storeRow), "#300Store Torvalds");
    assert.deepEqual(storeRow.children[2].props.get("style"), { width: "90%" });

    // 2b. Custom non-Solid ES6 Proxy updates reactively when signal read in its `get` trap changes.
    api.setProxyName("Proxy Knuth");
    h.flush();
    assert.equal(stats.takeSlots, 4);
    assert.equal(textOf(h.byTestId("proxy-row")), "#400Proxy Knuth");

    // 2c. Reactive array child slot reconciles surviving nodes in place without detaching them.
    assert.equal(h.byTestId("array-slot").children.length, 1);
    api.setShowExtra(true);
    h.flush();
    assert.equal(h.byTestId("array-slot").children.length, 2);
    assert.equal(textOf(h.byTestId("extra-badge")), "+1");
    api.setShowExtra(false);
    h.flush();
    assert.equal(h.byTestId("array-slot").children.length, 1);
    assert.equal(
      keptFieldRemovals,
      0,
      "surviving sibling in array child slot must never be detached during array reconciliation",
    );

    // 3. Dynamic child slot transitions across string -> 0 -> "" -> false -> null -> NativeNode -> Array -> Function -> string.
    const flexInner = h.byTestId("flex-inner");
    for (const [val, expectedText, expectedChildren] of [
      [0, "0", 1],
      ["", "", 0],
      [false, "", 0],
      [null, "", 0],
      ["restored", "restored", 1],
    ]) {
      api.setSlotVal(val);
      h.flush();
      assert.equal(textOf(flexInner), expectedText);
      assert.equal(flexInner.children.length, expectedChildren);
    }

    api.setSlotVal(api.makeBadge("badge-node"));
    h.flush();
    assert.equal(textOf(flexInner), "badge-node");
    assert.equal(h.byTestId("dyn-badge").tag, "text");

    api.setSlotVal(["[", api.makeBadge("arr"), null, false, "]"]);
    h.flush();
    assert.equal(textOf(flexInner), "[arr]");

    // Nested function accessor slot reacts to inner signal and cleans up when replaced.
    api.setSlotVal(() => api.innerAccessor);
    h.flush();
    assert.equal(textOf(flexInner), "inner-0");
    api.setInnerText("inner-1");
    h.flush();
    assert.equal(textOf(flexInner), "inner-1");

    api.setSlotVal("final-plain");
    h.flush();
    api.setInnerText("disposed-inner-ignored");
    h.flush();
    assert.equal(textOf(flexInner), "final-plain");
  } finally {
    api?.dispose();
    delete globalThis.__zgui;
  }
});

test("batched template slots support <Loading> async skeleton settlement and reject mutated local bindings from static fast path", async t => {
  const mod = await moduleFor(
    t,
    `
    import { Loading, createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";

    export function mount(root: NativeNode) {
      let resolveAsync!: (value: { label: string; cls: string }) => void;
      const [asyncItem] = createSignal(
        () =>
          new Promise<{ label: string; cls: string }>(resolve => {
            resolveAsync = resolve;
          }),
      );
      const [tick, setTick] = createSignal(0);
      let mutablePrefix = "v1";

      function MutatedLocalRow() {
        // Touch tick() outside the slot expression while reading reassigned mutablePrefix inside the slot.
        void tick();
        return (
          <row testId="mut-row">
            <text>{mutablePrefix}</text>
          </row>
        );
      }

      const dispose = renderApp(
        () => (
          <column>
            <Loading fallback={<text testId="loading-fb">waiting</text>}>
              <row testId="async-row">
                <text class={asyncItem().cls}>{asyncItem().label}</text>
              </row>
            </Loading>
            <MutatedLocalRow />
          </column>
        ),
        root,
      );

      return {
        dispose,
        resolveAsync: (label: string, cls: string) => resolveAsync({ label, cls }),
        mutatePrefix: (next: string) => {
          mutablePrefix = next;
          setTick(n => n + 1);
        },
      };
    }
  `,
  );

  const h = createHost();
  const { stats } = wireTemplateSlotsFastPath(h);
  globalThis.__zgui = h.host;
  let api;
  try {
    api = mod.mount(h.makeNode("root"));
    assert.equal(stats.staticFastMounts, 0, "mutated local binding must not take static fast path");
    assert.equal(textOf(h.byTestId("loading-fb")), "waiting");
    assert.equal(textOf(h.byTestId("mut-row")), "v1");

    api.resolveAsync("settled-ok", "ready-cls");
    await new Promise(resolve => setTimeout(resolve, 10));
    h.flush();

    const asyncRow = h.byTestId("async-row");
    assert.equal(textOf(asyncRow), "settled-ok");
    assert.equal(asyncRow.children[0].props.get("class"), "ready-cls");
  } finally {
    api?.dispose();
    delete globalThis.__zgui;
  }
});

test("composite array/conditional child slots on static plain props mount all children instead of dropping on 0-effect path", async t => {
  const mod = await moduleFor(
    t,
    `
    import { renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";

    function ArrayChildBadge(props: { readonly order: { readonly customer: string; readonly vip: boolean } }) {
      return (
        <row testId="arr-badge" style={{ opacity: props.order.vip ? 1 : 0.8 }}>
          <text testId="arr-direct">{["Tag: ", props.order.customer]}</text>
          <text testId="arr-cond">{props.order.vip ? ["VIP ", props.order.customer] : "Standard"}</text>
        </row>
      );
    }

    export function mount(root: NativeNode) {
      const plainOrder = { customer: "Ada", vip: true };
      return renderApp(() => <ArrayChildBadge order={plainOrder} />, root);
    }
  `,
  );

  const h = createHost();
  wireTemplateSlotsFastPath(h);
  globalThis.__zgui = h.host;
  let dispose;
  try {
    const rootNode = h.makeNode("root");
    dispose = mod.mount(rootNode);
    assert.equal(textOf(h.byTestId("arr-direct")), "Tag: Ada");
    assert.equal(textOf(h.byTestId("arr-cond")), "VIP Ada");
    assert.deepEqual(h.byTestId("arr-badge").props.get("style"), { opacity: "1" });

    // Direct programmatic call passing composite child values in staticInitialValues also mounts them safely.
    const directSpec = {
      n: [
        { t: 1, p: -1 },
        { t: 4, p: 0 },
      ],
      e: [0],
      s: [{ i: 1 }],
      u: [1],
    };
    const directRoot = h.runTurn(() => instantiateTemplate(directSpec, [["Direct: ", "Grace"]]));
    h.runTurn(() => h.host.insertNode(rootNode, directRoot, null));
    assert.equal(textOf(directRoot), "Direct: Grace");
  } finally {
    dispose?.();
    delete globalThis.__zgui;
  }
});

test("reactive style/class updates on wrappers never dispose or remount props.children, JSX prop slots, or render callbacks", async t => {
  const mod = await moduleFor(
    t,
    `
    import { createEffect, createSignal, onCleanup, renderApp } from "@hewel/zgui";
    import type { NativeChild, NativeNode } from "@hewel/zgui";

    export function mount(root: NativeNode) {
      const [progress, setProgress] = createSignal(0);
      const [active, setActive] = createSignal(false);
      let childrenMounts = 0;
      let childrenCleanups = 0;
      let headerMounts = 0;
      let renderMounts = 0;

      function AnimatedPane(props: { readonly children: NativeChild }) {
        return (
          <column
            testId="anim-pane"
            class="pane"
            style={{
              opacity: progress(),
              transform: \`translateX(\${((1 - progress()) * 24).toFixed(2)}px)\`,
            }}
          >
            {props.children}
          </column>
        );
      }

      function SlotCard(props: {
        readonly header: NativeChild;
        readonly renderBody: () => NativeChild;
      }) {
        return (
          <column testId="slot-card">
            <box testId="header-host" class={active() ? "on" : "off"}>
              {props.header}
            </box>
            <box testId="render-host" class={active() ? "on" : "off"}>
              {props.renderBody()}
            </box>
          </column>
        );
      }

      function StatefulChild() {
        childrenMounts += 1;
        createEffect(
          () => 1,
          () => {
            onCleanup(() => {
              childrenCleanups += 1;
            });
          },
        );
        return <text testId="stateful-child">child</text>;
      }

      function HeaderChild() {
        headerMounts += 1;
        return <text testId="header-child">hdr</text>;
      }

      function RenderChild() {
        renderMounts += 1;
        return <text testId="render-child">body</text>;
      }

      const dispose = renderApp(
        () => (
          <column>
            <AnimatedPane>
              <StatefulChild />
            </AnimatedPane>
            <SlotCard header={<HeaderChild />} renderBody={() => <RenderChild />} />
          </column>
        ),
        root,
      );

      return {
        dispose,
        setProgress,
        setActive,
        counts: () => ({ childrenMounts, childrenCleanups, headerMounts, renderMounts }),
      };
    }
  `,
  );

  const h = createHost();
  wireTemplateSlotsFastPath(h);
  globalThis.__zgui = h.host;
  let api;
  try {
    api = mod.mount(h.makeNode("root"));
    assert.deepEqual(api.counts(), {
      childrenMounts: 1,
      childrenCleanups: 0,
      headerMounts: 1,
      renderMounts: 1,
    });

    for (const step of [0.25, 0.5, 0.75, 1]) {
      api.setProgress(step);
      h.flush();
    }
    api.setActive(true);
    h.flush();
    api.setActive(false);
    h.flush();

    assert.deepEqual(
      api.counts(),
      {
        childrenMounts: 1,
        childrenCleanups: 0,
        headerMounts: 1,
        renderMounts: 1,
      },
      "reactive style/class updates must never dispose or remount child subtrees",
    );
    assert.equal(h.byTestId("anim-pane").props.get("style")?.opacity, "1");
    assert.equal(textOf(h.byTestId("stateful-child")), "child");
  } finally {
    api?.dispose();
    delete globalThis.__zgui;
  }
});

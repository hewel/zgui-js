import assert from "node:assert/strict";
import { test } from "node:test";
import { createHost, moduleFor } from "./native-fixture.mjs";
import { scoreCommandMatch } from "../../packages/ui/dist/components/index.js";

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

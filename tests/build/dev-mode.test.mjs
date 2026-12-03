import assert from "node:assert/strict";
import { realpathSync } from "node:fs";
import fs from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { buildApplication } from "../../packages/build/src/build.ts";
import { createClock, createHost } from "./native-fixture.mjs";

const root = path.resolve(import.meta.dirname, "../..");
const DEV_DIAG_RE =
  /REACTIVE_WRITE_IN_OWNED_SCOPE|STRICT_READ_UNTRACKED|REACTIVITY_HALTED|FLUSH_IN_EFFECT_CALLBACK/;

async function mountDevFixture(t, name, mainSource, { withClock = false } = {}) {
  const dir = await fs.mkdtemp(path.join(import.meta.dirname, `.dev-mode-${name}-`));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  await fs.mkdir(path.join(dir, "src"), { recursive: true });
  await fs.writeFile(
    path.join(dir, "package.json"),
    JSON.stringify({
      name,
      private: true,
      zgui: { id: `dev.zgui.${name}`, entry: "src/main.tsx" },
    }),
  );
  await fs.writeFile(
    path.join(dir, "tsconfig.json"),
    JSON.stringify({ extends: "../../../packages/ui/tsconfig.native.json", include: ["src"] }),
  );
  await fs.writeFile(path.join(dir, "src/main.tsx"), mainSource);
  const built = await buildApplication(name, { root, appDirectory: dir, development: true });
  const mod = await import(
    `${pathToFileURL(realpathSync(path.join(built.dist, built.manifest.entry))).href}?t=${Date.now()}`
  );
  const h = createHost();
  if (withClock) createClock(t);
  const diagnostics = [];
  const [origWarn, origError] = [console.warn, console.error];
  console.warn = (...a) => diagnostics.push(a.map(String).join(" "));
  console.error = (...a) => diagnostics.push(a.map(String).join(" "));
  globalThis.__zgui = h.host;
  let dispose = h.runTurn(() => mod.mount(h.makeNode("root")));
  const unmount = () => {
    const fn = dispose;
    dispose = undefined;
    if (fn) h.runTurn(fn);
  };
  t.after(() => {
    console.warn = origWarn;
    console.error = origError;
    try {
      unmount();
    } finally {
      delete globalThis.__zgui;
    }
  });
  return { mod, h, diagnostics, unmount };
}

test("useWindowState avoids reentrant flush() warnings when setWindowTitle runs inside createEffect in development: true", async t => {
  const { mod, h, diagnostics, unmount } = await mountDevFixture(
    t,
    "win-effect",
    `
    import { createEffect, createSignal, renderApp, setWindowTitle, useWindowState } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export const [docName, setDocName] = createSignal("welcome.md");
    export function mount(root: NativeNode) {
      return renderApp(() => {
        const winState = useWindowState();
        createEffect(docName, title => { setWindowTitle(title + " — Studio"); });
        return <text testId="win-title">{winState().title}</text>;
      }, root);
    }
  `,
  );
  await Promise.resolve();
  h.flush();
  assert.equal(h.host.getTextContent(h.byTestId("win-title")), "welcome.md — Studio");
  h.runTurn(() => mod.setDocName("architecture.md"));
  await Promise.resolve();
  h.flush();
  assert.equal(h.host.getTextContent(h.byTestId("win-title")), "architecture.md — Studio");
  assert.deepEqual(
    diagnostics.filter(w => DEV_DIAG_RE.test(w)),
    [],
    diagnostics.join("\n"),
  );
  unmount();
});

test("observeGeometry, trapFocus, lockScroll, and registerDismissLayer accept ref accessors and clean up in development: true", async t => {
  const { mod, h, unmount } = await mountDevFixture(
    t,
    "ref-accessor",
    `
    import { createSignal, lockScroll, observeGeometry, registerDismissLayer, renderApp, trapFocus } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export const log = { scrollY: -1 };
    let updateDismiss: ((leaving: boolean) => void) | null = null;
    export const markLeaving = (leaving: boolean) => updateDismiss?.(leaving);
    export function mount(root: NativeNode) {
      return renderApp(() => {
        const [scroller, setScroller] = createSignal<NativeNode | null>(null);
        observeGeometry(scroller, "scrollPosition", pos => { log.scrollY = pos.offset.y; });
        trapFocus(scroller, { wrap: true });
        lockScroll(scroller);
        const layer = registerDismissLayer(scroller, () => {}, { layer: "popover" });
        updateDismiss = leaving => layer.update({ layer: "popover", leaving });
        return <scroll testId="ref-scroll" ref={setScroller}><text>Body</text></scroll>;
      }, root);
    }
  `,
  );
  const scroller = h.byTestId("ref-scroll");
  const geo = h.geometry.find(r => r.active && r.node === scroller && r.kind === "scrollPosition");
  assert.ok(geo);
  geo.emit({
    offset: { x: 0, y: 128 },
    contentSize: { width: 300, height: 1000 },
    scrollport: { width: 300, height: 200 },
  });
  assert.equal(mod.log.scrollY, 128);
  assert.equal(h.traps.filter(r => r.active && r.node === scroller).length, 1);
  assert.equal(h.locks.filter(r => r.active && r.node === scroller).length, 1);
  const dismiss = h.layers.find(r => r.active && r.node === scroller);
  assert.ok(dismiss);
  h.runTurn(() => mod.markLeaving(true));
  assert.equal(dismiss.options.leaving, true);

  unmount();
  for (const list of [h.geometry, h.traps, h.locks, h.layers])
    assert.equal(list.filter(r => r.active).length, 0);
});

test("Solid 2.0 dev-mode warning guard: themed components and primitives mount and update with zero dev diagnostics", async t => {
  const { mod, h, diagnostics, unmount } = await mountDevFixture(
    t,
    "components-guard",
    `
    import { createSignal, renderApp } from "@hewel/zgui";
    import type { NativeNode } from "@hewel/zgui";
    import {
      Accordion, AccordionContent, AccordionItem, AccordionTrigger,
      DropdownMenu, DropdownMenuContent, DropdownMenuTrigger, MenuCheckboxItem,
      Slider, SplitPane, SplitPaneHandle, SplitPanePanel, Tabs, TabsContent, TabsList, TabsTrigger,
      ThemeProvider, TreeItem, TreeView,
    } from "@hewel/zgui/components";
    import { SliderPrimitive } from "@hewel/zgui/primitives";
    export const hostApiVersion = 1;
    export const [sliderVal, setSliderVal] = createSignal(25);
    export const [label, setLabel] = createSignal("alpha");
    export const [checked, setChecked] = createSignal(true);
    export function mount(root: NativeNode) {
      const [accVal, setAccVal] = createSignal<readonly string[]>(["item-a"]);
      const [expanded, setExpanded] = createSignal<readonly string[]>(["n1"]);
      return renderApp(() => (
        <ThemeProvider>
          <column>
            <Tabs defaultValue="a"><TabsList><TabsTrigger value="a">A</TabsTrigger></TabsList><TabsContent value="a"><text>Body</text></TabsContent></Tabs>
            <Slider testId="slider" value={sliderVal()} onValueChange={setSliderVal} min={0} max={100} label="Vol" />
            <SliderPrimitive value={sliderVal()} onValueChange={setSliderVal} min={0} max={100}>
              {({ fraction, trackRef }) => <box ref={trackRef} testId="prim-fill" data-frac={fraction().toFixed(2)} />}
            </SliderPrimitive>
            <Accordion value={accVal()} onValueChange={setAccVal} selection={checked() ? "multiple" : "single"}>
              <AccordionItem value="item-a">
                <AccordionContent testId="acc-content"><text>Body</text></AccordionContent>
                <AccordionTrigger testId="acc-trigger" level={checked() ? 3 : 4}>Header</AccordionTrigger>
              </AccordionItem>
            </Accordion>
            <SplitPane defaultSizes={[40, 60]} label="Split">
              <SplitPanePanel minSize={checked() ? 10 : 20}><text>Left</text></SplitPanePanel>
              <SplitPaneHandle label="Resize" />
              <SplitPanePanel minSize={10}><text>Right</text></SplitPanePanel>
            </SplitPane>
            <TreeView expandedIds={expanded()} onExpandedChange={setExpanded} label="Tree"><TreeItem testId="tree-root" itemId="n1" label={label()} /></TreeView>
            <DropdownMenu open={checked()}><DropdownMenuTrigger>Menu</DropdownMenuTrigger><DropdownMenuContent><MenuCheckboxItem checked={checked()} onCheckedChange={setChecked}>Check</MenuCheckboxItem></DropdownMenuContent></DropdownMenu>
          </column>
        </ThemeProvider>
      ), root);
    }
  `,
    { withClock: true },
  );
  await Promise.resolve();
  h.flush();
  assert.equal(h.byTestId("slider").props.get("--zui-slider-fraction"), "25.0000%");
  assert.equal(h.byTestId("prim-fill").props.get("data-frac"), "0.25");
  assert.equal(h.byTestId("acc-content").props.get("ariaLabelledBy"), h.byTestId("acc-trigger"));

  h.runTurn(() => {
    mod.setSliderVal(75);
    mod.setLabel("beta");
    mod.setChecked(false);
  });
  await Promise.resolve();
  h.flush();
  assert.equal(h.byTestId("slider").props.get("--zui-slider-fraction"), "75.0000%");
  assert.equal(h.byTestId("prim-fill").props.get("data-frac"), "0.75");
  assert.deepEqual(
    diagnostics.filter(d => DEV_DIAG_RE.test(d)),
    [],
    `unexpected Solid dev diagnostics:\n${diagnostics.join("\n")}`,
  );
  unmount();
});

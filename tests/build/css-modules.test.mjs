import assert from "node:assert/strict";
import { cp, mkdir, mkdtemp, readFile, rm, stat, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { buildApplication, watchApplication } from "../../packages/build/src/index.ts";
import { workspaceRoot } from "../../packages/build/src/internal.ts";
import {
  syncCssModuleTypes,
  transformStylesheet,
  validateStylesheet,
} from "../../packages/build/src/css.ts";
import { typecheckProject } from "../../packages/build/src/typecheck.ts";

test("Lightning CSS AST validator rejects unsupported Stylo features and v1 CSS Module ICSS/composes", () => {
  validateStylesheet(
    ".html:not([dir]) { color: red; } .other-html[dir] { color: blue; }",
    "app.css",
  );
  for (const [css, pattern] of [
    ['@import "./other.css";', /@import/],
    [".a { background-image: url(foo.png); }", /url\(/],
    ['.a { background-image: image-set("a.png" 1x); }', /image-set/],
    ['@font-face { font-family: X; src: local("Sans"); }', /@font-face/],
    ["@container (min-width: 100px) { .a { color: red; } }", /@container/],
    ["@media (prefers-reduced-motion: reduce) { .a { opacity: 1; } }", /prefers-reduced-motion/],
    ['@property --x { syntax: "*"; inherits: false; }', /@property/],
    ['html[dir="rtl"] .a { color: red; }', /html\[dir\]/],
    ["@media (min-width: 1px) { html[dir='rtl'] .x { color: red } }", /html\[dir\]/],
  ]) {
    assert.throws(() => validateStylesheet(css, "test.css"), pattern, css);
  }
  for (const [css, pattern] of [
    [".a { color: red; } .b { composes: a; }", /composes/],
    [":export { token: value; }", /:export/],
    [':import("./a.css") { a: b; }', /:import/],
    ["@value primary: #fff; .a { color: primary; }", /@value|deprecated/i],
  ]) {
    assert.throws(
      () => transformStylesheet(css, { filename: "app/src/bad.module.css", cssModules: true }),
      pattern,
      css,
    );
  }
});

test("Tabs, Accordion, Collapsible, and TreeView stylesheets hoist statically into @layer zgui.components with adapted selectors intact", async t => {
  const dir = await mkdtemp(path.join(workspaceRoot, "tests/build/.fixture-static-sheets-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await mkdir(path.join(dir, "src"), { recursive: true });
  await writeFile(
    path.join(dir, "tsconfig.json"),
    JSON.stringify({
      extends: path.join(workspaceRoot, "packages/ui/tsconfig.native.json"),
      include: ["src/**/*.ts", "src/**/*.tsx"],
    }),
  );
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { renderApp, type NativeNode } from "@hewel/zgui";
import { Accordion, AccordionContent, AccordionItem, AccordionTrigger, Collapsible, CollapsibleContent, CollapsibleTrigger, Tabs, TabsContent, TabsList, TabsTrigger, TreeView, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export const mount = (root: NativeNode) => renderApp(() => (
  <ThemeProvider><column>
    <Tabs defaultValue="a"><TabsList><TabsTrigger value="a">A</TabsTrigger></TabsList><TabsContent value="a"><label>Tab A</label></TabsContent></Tabs>
    <Accordion defaultValue={["one"]}><AccordionItem value="one"><AccordionTrigger>Item</AccordionTrigger><AccordionContent><label>Body</label></AccordionContent></AccordionItem></Accordion>
    <Collapsible defaultOpen><CollapsibleTrigger>Toggle</CollapsibleTrigger><CollapsibleContent><label>Details</label></CollapsibleContent></Collapsible>
    <TreeView items={[{ id: "root", label: "Root" }]} label="Files" />
  </column></ThemeProvider>
), root);
`,
  );

  const { dist, manifest } = await buildApplication("static-sheets", { appDirectory: dir });
  assert.deepEqual(manifest.styles, ["components.css", "app.css"]);
  const [componentsCss, appJs] = await Promise.all([
    readFile(path.join(dist, "components.css"), "utf8"),
    readFile(path.join(dist, "app.mjs"), "utf8"),
  ]);
  for (const re of [
    /^@layer zgui\.components\s*\{/,
    /\.zui-tabs__trigger\[data-variant=["']default["']\]\[data-state=["']active["']\]/,
    /\.zui-tabs__trigger\[data-orientation=["']vertical["']\]/,
    /\.zui-accordion__chevron\[data-state=["']open["']\]/,
    /\.zui-accordion__measure/,
    /\.zui-collapsible__content\[data-collapsed\]/,
    /\.zui-tree__row/,
  ])
    assert.match(componentsCss, re);
  assert.doesNotMatch(
    componentsCss,
    /\.zui-tabs__list\[data-variant=["']default["']\]\s+\.zui-tabs__trigger/,
  );
  assert.doesNotMatch(appJs, /padding-left:\s*calc\(8px \+ var\(--zui-tree-depth/);
  assert.doesNotMatch(appJs, /\.zui-collapsible__content\[data-collapsed\]/);
});

test("two separate checkout directories produce byte-identical CSS Modules artifacts and identical buildId, and .d.ts sync skips unchanged writes", async t => {
  const base = await mkdtemp(path.join(os.tmpdir(), "zgui-css-mod-repro-"));
  t.after(() => rm(base, { recursive: true, force: true }));
  const [dirA, dirB] = [
    path.join(base, "checkout-alpha/app"),
    path.join(base, "checkout-beta-nested/app"),
  ];
  const srcExample = path.join(workspaceRoot, "apps/examples/css-modules");

  for (const dir of [dirA, dirB]) {
    await mkdir(path.join(dir, "src"), { recursive: true });
    await symlink(path.join(workspaceRoot, "node_modules"), path.join(dir, "node_modules"));
    for (const rel of ["package.json", "src/app.css", "src/card.module.css", "src/main.tsx"])
      await cp(path.join(srcExample, rel), path.join(dir, rel));
    await writeFile(
      path.join(dir, "tsconfig.json"),
      JSON.stringify({
        extends: path.join(workspaceRoot, "packages/ui/tsconfig.native.json"),
        include: ["src/**/*.ts", "src/**/*.tsx"],
      }),
    );
  }

  const [buildA, buildB] = await Promise.all([
    buildApplication("css-modules", { appDirectory: dirA }),
    buildApplication("css-modules", { appDirectory: dirB }),
  ]);
  assert.deepEqual(buildA.manifest, buildB.manifest);
  for (const artifact of ["components.css", "app.css", "app.mjs", "app.mjs.map"]) {
    assert.deepEqual(
      await readFile(path.join(buildA.dist, artifact)),
      await readFile(path.join(buildB.dist, artifact)),
      artifact,
    );
  }

  const dtsPath = path.join(dirA, "src/card.module.css.d.ts");
  const before = (await stat(dtsPath)).mtimeMs;
  await Bun.sleep(25);
  await syncCssModuleTypes({ appDirectory: dirA });
  assert.equal(
    (await stat(dtsPath)).mtimeMs,
    before,
    "unchanged .module.css.d.ts must not be rewritten",
  );
  await rm(path.join(dirA, "src/card.module.css"));
  await syncCssModuleTypes({ appDirectory: dirA });
  await assert.rejects(() => stat(dtsPath), { code: "ENOENT" });
});

test("multi-root tsconfig and cssModuleInclude sync, typecheck, build, and watch external SDK/plugin CSS Modules", async t => {
  const ws = await mkdtemp(path.join(os.tmpdir(), "zgui-multi-root-css-"));
  t.after(() => rm(ws, { recursive: true, force: true }));
  const [appDir, sdkSrcDir, pluginAlphaSrc, pluginBetaSub, externalNoPkgDir] = [
    "apps/shell",
    "packages/sdk/src",
    "plugins/alpha/src",
    "plugins/beta/src/sub",
    "external-plugin/src",
  ].map(p => path.join(ws, p));
  for (const dir of [
    path.join(appDir, "src"),
    sdkSrcDir,
    pluginAlphaSrc,
    pluginBetaSub,
    externalNoPkgDir,
  ])
    await mkdir(dir, { recursive: true });
  await symlink(path.join(workspaceRoot, "node_modules"), path.join(ws, "node_modules"), "dir");

  const pkg = (name, extra = {}) =>
    JSON.stringify({ name, version: "0.1.0", type: "module", ...extra });
  await Promise.all([
    writeFile(path.join(ws, "package.json"), pkg("multi-root-workspace", { private: true })),
    writeFile(path.join(ws, "packages/sdk/package.json"), pkg("@multi/sdk")),
    writeFile(path.join(ws, "plugins/alpha/package.json"), pkg("@multi/alpha")),
    writeFile(path.join(ws, "plugins/beta/package.json"), pkg("@multi/beta")),
    writeFile(path.join(appDir, "package.json"), pkg("shell", { zgui: { id: "dev.test.shell" } })),
    writeFile(
      path.join(appDir, "tsconfig.base.json"),
      JSON.stringify({
        extends: "@hewel/zgui/tsconfig.native.json",
        compilerOptions: {
          strict: true,
          noUncheckedIndexedAccess: true,
          allowImportingTsExtensions: true,
        },
      }),
    ),
    writeFile(
      path.join(appDir, "tsconfig.json"),
      '{\n  // JSONC comments must be accepted\n  "extends": "./tsconfig.base.json",\n  "include": ["src/**/*.ts", "src/**/*.tsx", "../../packages/sdk/src/zgui-*.tsx", "../../plugins/*/src/*.tsx"]\n}\n',
    ),
    writeFile(
      path.join(sdkSrcDir, "zgui-primitives.module.css"),
      ".pill { display: flex; padding: 4px; }\n",
    ),
    writeFile(
      path.join(sdkSrcDir, "zgui-widget.tsx"),
      'import styles from "./zgui-primitives.module.css";\nexport const SdkWidget = () => <box class={styles.pill}><text>SDK</text></box>;\n',
    ),
    writeFile(path.join(pluginAlphaSrc, "alpha.module.css"), ".panel { display: flex; }\n"),
    writeFile(
      path.join(pluginAlphaSrc, "index.tsx"),
      'import styles from "./alpha.module.css";\nexport const AlphaPlugin = () => <box class={styles.panel}><text>Alpha</text></box>;\n',
    ),
    writeFile(path.join(pluginBetaSub, "nested.module.css"), ".badge { color: #fff; }\n"),
    writeFile(path.join(externalNoPkgDir, "extra.module.css"), ".extraBox { gap: 8px; }\n"),
    writeFile(path.join(appDir, "src/shell.module.css"), ".root { display: flex; }\n"),
    writeFile(
      path.join(appDir, "src/main.tsx"),
      `import { renderApp, type NativeNode } from "@hewel/zgui";
import { SdkWidget } from "../../../packages/sdk/src/zgui-widget.tsx";
import { AlphaPlugin } from "../../../plugins/alpha/src/index.tsx";
import betaStyles from "../../../plugins/beta/src/sub/nested.module.css";
import shellStyles from "./shell.module.css";
export const hostApiVersion = 1;
export const mount = (root: NativeNode) => renderApp(() => <box class={shellStyles.root}><SdkWidget /><AlphaPlugin /><text class={betaStyles.badge}>Beta</text></box>, root);
`,
    ),
  ]);

  const syncOpts = {
    project: path.join(appDir, "tsconfig.json"),
    include: ["external-plugin/src"],
    cwd: ws,
  };
  assert.deepEqual(await syncCssModuleTypes(syncOpts), [
    path.join(appDir, "src/shell.module.css"),
    path.join(externalNoPkgDir, "extra.module.css"),
    path.join(sdkSrcDir, "zgui-primitives.module.css"),
    path.join(pluginAlphaSrc, "alpha.module.css"),
    path.join(pluginBetaSub, "nested.module.css"),
  ]);
  typecheckProject(syncOpts.project);

  const [extraDts, sdkDts] = [
    path.join(externalNoPkgDir, "extra.module.css.d.ts"),
    path.join(sdkSrcDir, "zgui-primitives.module.css.d.ts"),
  ];
  const extraBefore = (await stat(extraDts)).mtimeMs;
  await Bun.sleep(25);
  await syncCssModuleTypes(syncOpts);
  assert.equal((await stat(extraDts)).mtimeMs, extraBefore);
  await rm(path.join(externalNoPkgDir, "extra.module.css"));
  await syncCssModuleTypes(syncOpts);
  await assert.rejects(() => stat(extraDts), { code: "ENOENT" });

  await writeFile(
    path.join(sdkSrcDir, "zgui-primitives.module.css"),
    ".pill { display: flex; padding: 4px; }\n.pillActive { opacity: 1; }\n",
  );
  await writeFile(
    path.join(sdkSrcDir, "zgui-widget.tsx"),
    'import { cx } from "@hewel/zgui";\nimport styles from "./zgui-primitives.module.css";\nexport const SdkWidget = () => <box class={cx(styles.pill, styles.pillActive)}><text>SDK</text></box>;\n',
  );
  const built = await buildApplication("shell", {
    appDirectory: appDir,
    cssModuleInclude: [path.relative(process.cwd(), externalNoPkgDir)],
  });
  assert.match(await readFile(sdkDts, "utf8"), /readonly pillActive: string;/);
  assert.match(await readFile(path.join(built.dist, "app.css"), "utf8"), /_pillActive/);

  const ready = Promise.withResolvers();
  const watcher = watchApplication("shell", {
    appDirectory: appDir,
    onSuccess: () => ready.resolve(),
    onError: err => {
      throw err;
    },
  });
  t.after(() => watcher.close());
  await ready.promise;

  const freshCss = path.join(pluginAlphaSrc, "fresh.module.css");
  await writeFile(freshCss, ".freshTag { color: #0f0; }\n");
  let generatedDts = "";
  for (let i = 0; i < 400; i += 1) {
    generatedDts = await readFile(`${freshCss}.d.ts`, "utf8").catch(() => "");
    if (generatedDts.includes("readonly freshTag: string;")) break;
    await Bun.sleep(25);
  }
  assert.match(generatedDts, /readonly freshTag: string;/);
});

test("@hewel/zgui/primitives compiles with zero generated/*Style imports, zero components.css, and exactOptionalPropertyTypes", async t => {
  const dir = await mkdtemp(path.join(workspaceRoot, "tests/build/.fixture-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await mkdir(path.join(dir, "src"), { recursive: true });
  await writeFile(path.join(dir, "package.json"), '{"type":"module"}\n');
  await writeFile(
    path.join(dir, "tsconfig.json"),
    JSON.stringify({
      extends: path.join(workspaceRoot, "packages/ui/tsconfig.native.json"),
      compilerOptions: { exactOptionalPropertyTypes: true },
      include: ["src/**/*.ts", "src/**/*.tsx"],
    }),
  );
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { MenuCheckboxItemPrimitive, MenuItemPrimitive, MenuListPrimitive, MenuRadioGroupPrimitive, MenuRadioItemPrimitive, MenuRootPrimitive, MenuSubPrimitive, SliderPrimitive, createDelayed, createDismissLayer, createMarqueeSelection, createOverlayState, createPresence, createRetainedPresence, createRovingFocus, createSelectionModel } from "@hewel/zgui/primitives";
export const hostApiVersion = 1;
function Demo() {
  const [checked, setChecked] = createSignal(false);
  const [choice, setChoice] = createSignal("a");
  const overlay = createOverlayState({ defaultOpen: true });
  const [container, setContainer] = createSignal<NativeNode | null>(null);
  const selection = createSelectionModel({ items: () => ["a", "b"] });
  const marquee = createMarqueeSelection({ container, selection, resolveIntersectingKeys: r => (r.width > 100 ? ["a", "b"] : ["a"]) });
  void [createPresence(overlay.open), createRetainedPresence(() => (overlay.open() ? choice() : null), { settled: undefined }), createDelayed(), createRovingFocus(() => "vertical"), createDismissLayer];
  return (
    <MenuRootPrimitive open={overlay.open()} onOpenChange={overlay.setOpen}>
      <scroll ref={setContainer} onPointerDown={marquee.onPointerDown} onPointerMove={marquee.onPointerMove} onPointerUp={marquee.onPointerUp} onPointerCancel={marquee.onPointerCancel}><text>{selection.selectedKeys().size}</text></scroll>
      <MenuListPrimitive label="Primitives Menu">
        <MenuItemPrimitive onSelect={() => overlay.setOpen(false)}>Action</MenuItemPrimitive>
        <MenuCheckboxItemPrimitive checked={checked()} onCheckedChange={setChecked}>Check</MenuCheckboxItemPrimitive>
        <MenuRadioGroupPrimitive value={choice()} onValueChange={setChoice}><MenuRadioItemPrimitive value="a">Alpha</MenuRadioItemPrimitive><MenuRadioItemPrimitive value="b">Beta</MenuRadioItemPrimitive></MenuRadioGroupPrimitive>
        <MenuSubPrimitive defaultOpen={false}><MenuItemPrimitive>Sub</MenuItemPrimitive></MenuSubPrimitive>
        <SliderPrimitive min={0} max={100} step={5} pointerStep={1} defaultValue={25}>{({ value, fraction, dragging, trackRef }) => <box ref={trackRef}><text>{\`\${value()}-\${fraction()}-\${dragging()}\`}</text></box>}</SliderPrimitive>
      </MenuListPrimitive>
    </MenuRootPrimitive>
  );
}
export const mount = (root: NativeNode) => renderApp(() => <Demo />, root);
`,
  );

  const { dist, manifest } = await buildApplication("primitives-check", { appDirectory: dir });
  assert.deepEqual(manifest.styles, ["app.css"], "primitives bundle must not emit components.css");
  const info = JSON.parse(await readFile(path.join(dist, "build-info.json"), "utf8"));
  assert.deepEqual(
    info.graph.modules.filter(m => /components\/generated\/.*Style/.test(m)),
    [],
  );
});

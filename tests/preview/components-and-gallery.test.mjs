import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildExampleApp,
  buildFixtureApp,
  createTempWorkspace,
  defaultProfile,
  functionalProfile,
  getNode,
  pixelAt,
  readFrame,
  readMetrics,
  readPng,
  readTree,
  runPreview,
  runScenario,
  workspaceRoot,
  writeJson,
} from "./harness.mjs";

const STACK_LIMIT_BYTES = 256 * 1024;
const GALLERY_CAPS =
  "pixels virtual-time selectors.test-id input.pointer input.wheel input.keyboard tree.inspect surface.resize surface.scale".split(
    " ",
  );
const WORKBENCH_CAPS =
  "pixels virtual-time selectors.test-id input.pointer input.keyboard input.text tree.inspect surface.resize".split(
    " ",
  );

function makeSteps(prefix = "step") {
  let n = 0;
  const id = () => `${prefix}-${++n}`;
  const tgt = (t, surface = "main") => (typeof t === "string" ? { surface, testId: t } : t);
  const s = {
    capture: (captureId, extra = {}) => ({ id: id(), op: "capture", captureId, ...extra }),
    advance: byMs => ({ id: id(), op: "clock.advance", byMs }),
    click: (t, surface = "main") => ({
      id: id(),
      op: "pointer.click",
      target: tgt(t, surface),
      button: "primary",
    }),
    clickAt: (x, y, surface = "main") => ({
      id: id(),
      op: "pointer.click",
      surface,
      position: { x, y },
      button: "primary",
    }),
    move: (t, surface = "main") => ({ id: id(), op: "pointer.move", target: tgt(t, surface) }),
    moveAt: (x, y, surface = "main") => ({
      id: id(),
      op: "pointer.move",
      surface,
      position: { x, y },
    }),
    down: (t, surface = "main") => ({
      id: id(),
      op: "pointer.down",
      target: tgt(t, surface),
      button: "primary",
    }),
    upAt: (x, y, surface = "main") => ({
      id: id(),
      op: "pointer.up",
      surface,
      position: { x, y },
      button: "primary",
    }),
    key: (key, modifiers, surface = "main") => ({
      id: id(),
      op: "key.press",
      surface,
      key,
      ...(modifiers ? { modifiers } : {}),
    }),
    text: (text, surface = "main") => ({ id: id(), op: "text.commit", surface, text }),
    check: (t, property, equals, surface = "main") => ({
      id: id(),
      op: "assert",
      target: tgt(t, surface),
      check: { property, equals },
    }),
    resize: (width, height, surface = "main") => ({
      id: id(),
      op: "surface.resize",
      surface,
      width,
      height,
    }),
    wheelAt: (x, y, dy, extra = {}) => ({
      id: id(),
      op: "wheel",
      surface: "main",
      position: { x, y },
      delta: { x: 0, y: dy, unit: "pixels" },
      ...extra,
    }),
    wheelOn: (t, dy) => ({
      id: id(),
      op: "wheel",
      target: tgt(t),
      delta: { x: 0, y: dy, unit: "pixels" },
    }),
  };
  return s;
}

const readTrees = async (out, names) =>
  Object.fromEntries(await Promise.all(names.map(async n => [n, await readTree(out, n)])));

const WORKBENCH_SOURCE = `
import { createSignal, renderApp, setReducedMotion } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, Combobox, Select, SplitPane, SplitPaneHandle, SplitPanePanel, ThemeProvider, ToastProvider, TreeView, toast, useToast } from "@hewel/zgui/components";
import type { ColorScheme, SelectOption, TreeNodeData } from "@hewel/zgui/components";
export const hostApiVersion = 1;
const LONG_OPTIONS: readonly SelectOption[] = Array.from({ length: 24 }, (_, i) => ({ value: \`opt-\${i + 1}\`, label: \`Option \${String(i + 1).padStart(2, "0")}\`, description: i % 2 === 0 ? "Even entry" : "Odd entry" }));
const TREE_ITEMS: readonly TreeNodeData[] = [
  { id: "workspace", label: "workspace", children: [{ id: "workspace/notes", label: "notes", children: [{ id: "workspace/notes/alpha.md", label: "alpha.md" }, { id: "workspace/notes/beta.md", label: "beta.md" }] }, { id: "workspace/todo.md", label: "todo.md" }] },
  { id: "changelog.md", label: "changelog.md" },
];
const LARGE_TREE: readonly TreeNodeData[] = Array.from({ length: 120 }, (_, i) => ({ id: \`node-\${i}\`, label: \`Node \${String(i).padStart(3, "0")}\` }));
function ToastCountBadge() { const c = useToast(); return <text testId="toast-count">{\`toasts:\${c.items().length}\`}</text>; }
function WorkbenchFixture() {
  const [scheme, setScheme] = createSignal<ColorScheme>("light");
  const [sizes, setSizes] = createSignal<readonly number[]>([40, 60]);
  const [collapsed, setCollapsed] = createSignal(false);
  const [selectVal, setSelectVal] = createSignal("opt-1");
  const [comboVal, setComboVal] = createSignal("opt-1");
  const [treeSelected, setTreeSelected] = createSignal("workspace");
  const [treeActivated, setTreeActivated] = createSignal("none");
  const [treeExpanded, setTreeExpanded] = createSignal<readonly string[]>(["workspace"]);
  const [virtSelected, setVirtSelected] = createSignal("node-0");
  const [toastActionLog, setToastActionLog] = createSignal("none");
  const [reduced, setReduced] = createSignal(false);
  return (
    <ThemeProvider scheme={scheme()}>
      <ToastProvider maxVisible={2} defaultDuration={200} corner="bottom-right" regionTestId="wb-toast-region">
        <column testId="wb-root" style={{ width: "100%", height: "100%", padding: "12px", gap: "10px", backgroundColor: "var(--zui-color-background)", color: "var(--zui-color-foreground)", boxSizing: "border-box" }}>
          <row style={{ gap: "8px", alignItems: "center" }}>
            <Button testId="toggle-scheme" size="xs" onClick={() => setScheme(s => (s === "light" ? "dark" : "light"))}>{\`Scheme:\${scheme()}\`}</Button>
            <Button testId="toggle-reduced" size="xs" variant="outline" onClick={() => { const next = !reduced(); setReduced(next); setReducedMotion(next); }}>{\`Reduced:\${reduced() ? "on" : "off"}\`}</Button>
            <Button testId="btn-toast-success" size="xs" onClick={() => toast.success("Saved file", { id: "save-1", description: "Written atomically.", action: { label: "Undo", onClick: () => setToastActionLog("undo-clicked") } })}>Toast Success</Button>
            <Button testId="btn-toast-stack" size="xs" variant="secondary" onClick={() => { toast.info("First", { id: "t-1", duration: 0 }); toast.warning("Second", { id: "t-2", duration: 0 }); toast.error("Third", { id: "t-3", duration: 0 }); }}>Toast Stack 3</Button>
            <Button testId="btn-toast-promise" size="xs" variant="outline" onClick={() => { void toast.promise(Promise.resolve("ok"), { loading: "Syncing...", success: v => \`Synced:\${v}\`, error: "Failed" }); }}>Toast Promise</Button>
            <Button testId="btn-toast-clear" size="xs" variant="ghost" onClick={() => toast.dismiss()}>Clear Toasts</Button>
            <ToastCountBadge /><text testId="toast-action-log">{toastActionLog()}</text>
          </row>
          <row style={{ gap: "12px", alignItems: "center" }}>
            <Select testId="wb-select" listTestId="wb-select-list" options={LONG_OPTIONS} value={selectVal()} onValueChange={setSelectVal} label="Long select" />
            <text testId="wb-select-val">{\`sel:\${selectVal()}\`}</text>
            <Combobox testId="wb-combo" inputTestId="wb-combo-input" listTestId="wb-combo-list" options={LONG_OPTIONS} value={comboVal()} onValueChange={setComboVal} placeholder="Filter options..." emptyText="Nothing matched" label="Filter options" />
            <text testId="wb-combo-val">{\`combo:\${comboVal()}\`}</text>
          </row>
          <box style={{ width: "100%", height: "150px", border: "1px solid var(--zui-color-border)", borderRadius: "6px", overflow: "hidden" }}>
            <SplitPane testId="wb-split" sizes={sizes()} onSizesChange={setSizes} keyboardStep={5}>
              <SplitPanePanel testId="wb-split-left" minSize={20} maxSize={75} collapsible collapsedSize={0} onCollapseChange={setCollapsed}>
                <column style={{ padding: "8px", gap: "4px" }}><text testId="wb-split-readout">{\`left:\${Math.round(sizes()[0] ?? 0)},collapsed:\${collapsed()}\`}</text></column>
              </SplitPanePanel>
              <SplitPaneHandle testId="wb-split-handle" withHandle label="Resize split" />
              <SplitPanePanel testId="wb-split-right" minSize={20}>
                <column style={{ padding: "8px", gap: "4px" }}><text testId="wb-split-right-readout">{\`right:\${Math.round(sizes()[1] ?? 0)}\`}</text></column>
              </SplitPanePanel>
            </SplitPane>
          </box>
          <row style={{ gap: "12px", flexGrow: 1, minHeight: "0px" }}>
            <column style={{ width: "360px", gap: "6px" }}>
              <text testId="wb-tree-state">{\`sel:\${treeSelected()},act:\${treeActivated()},exp:\${treeExpanded().join("|")}\`}</text>
              <box style={{ border: "1px solid var(--zui-color-border)", borderRadius: "6px", padding: "4px", height: "200px", overflow: "auto" }}>
                <TreeView testId="wb-tree" items={TREE_ITEMS} selectedId={treeSelected()} onSelect={setTreeSelected} onActivate={setTreeActivated} expandedIds={treeExpanded()} onExpandedChange={setTreeExpanded} label="Workspace tree" />
              </box>
            </column>
            <column style={{ width: "360px", gap: "6px" }}>
              <text testId="wb-vtree-state">{\`vsel:\${virtSelected()}\`}</text>
              <box style={{ display: "flex", flexDirection: "column", border: "1px solid var(--zui-color-border)", borderRadius: "6px", padding: "4px", height: "200px", overflow: "hidden" }}>
                <TreeView testId="wb-vtree" items={LARGE_TREE} selectedId={virtSelected()} onSelect={setVirtSelected} virtualize={{ itemHeight: 28, overscan: 3, initialHeight: 192 }} label="Virtualized tree" />
              </box>
            </column>
          </row>
        </column>
      </ToastProvider>
    </ThemeProvider>
  );
}
export function mount(root: NativeNode): () => void { return renderApp(() => <WorkbenchFixture />, root); }
`;

let temp;
let galleryBundle;
let galleryProfile;
let workbenchBundle;

before(async () => {
  temp = await createTempWorkspace("preview-components-gallery-");
  galleryBundle = await buildExampleApp("gallery");
  const baseGallery = JSON.parse(await readFile(defaultProfile, "utf8"));
  galleryProfile = path.join(temp.dir, "gallery-profile.json");
  await writeJson(galleryProfile, {
    ...baseGallery,
    fonts: {
      ...baseGallery.fonts,
      manifest: path.relative(temp.dir, path.join(workspaceRoot, "preview/fonts/fonts.json")),
    },
    limits: { ...baseGallery.limits, maxOutputBytes: 128 * 1024 * 1024 },
  });
  workbenchBundle = await buildFixtureApp(
    path.join(temp.dir, "workbench-app"),
    "workbench-components",
    WORKBENCH_SOURCE,
    { rawSource: true },
  );
});

after(async () => {
  await temp?.cleanup();
});

async function runGallery(
  name,
  steps,
  expectedCaptures,
  { entryBudgetUs = 25_000, ...extra } = {},
) {
  const { out } = await runScenario({
    projectDir: temp.dir,
    bundle: galleryBundle,
    profile: galleryProfile,
    name,
    id: `gallery-${name}`,
    requiredCapabilities: GALLERY_CAPS,
    steps,
    maxJsStackBytes: STACK_LIMIT_BYTES,
    ...extra,
  });
  const metrics = await readMetrics(out);
  assert.equal(metrics.jsStackLimitBytes, STACK_LIMIT_BYTES);
  assert.ok(metrics.jsHeapBytes > 0, `${name}: non-zero jsHeapBytes`);
  assert.ok(
    metrics.maxJsEntryDurationUs > 0 && metrics.maxJsEntryDurationUs < entryBudgetUs,
    `${name}: ${metrics.maxJsEntryDurationUs}us`,
  );
  for (const cap of expectedCaptures)
    assert.ok((await readFile(path.join(out, `captures/${cap}.png`))).length > 0);
  return out;
}

test(
  "gallery renders all tabs, AlertDialog focus return, menus, workbench, and dark ocean theme cleanly",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("gal");
    const openTab = (name, ms = 100) => [
      s.click(`tab-${name}`),
      s.advance(ms),
      s.check(`section-${name}`, "exists", true),
    ];
    await runGallery(
      "tabs-and-workbench",
      [
        s.resize(1280, 860),
        s.advance(100),
        s.check("section-atoms", "exists", true),
        ...openTab("feedback"),
        ...openTab("fields"),
        ...openTab("choices"),
        ...openTab("composites", 250),
        s.check("composites-card", "exists", true),
        s.check("breadcrumb-current", "text", "Invoices"),
        s.click("breadcrumb-workspace"),
        s.check("breadcrumb-current", "text", "Workspace"),
        ...openTab("workbench", 120),
        ..."workbench-split-pane workbench-tree workbench-tree-declarative workbench-command-trigger"
          .split(" ")
          .map(id => s.check(id, "exists", true)),
        s.check("workbench-table", "role", "table"),
        s.check("workbench-data-table", "role", "grid"),
        s.click("workbench-toast-success"),
        s.advance(80),
        s.click("workbench-toast-dismiss"),
        s.advance(40),
        s.capture("tab-workbench"),
      ],
      ["tab-workbench"],
    );
    const s2 = makeSteps("gal2");
    const openTab2 = (name, ms = 100) => [
      s2.click(`tab-${name}`),
      s2.advance(ms),
      s2.check(`section-${name}`, "exists", true),
    ];
    await runGallery(
      "overlays-menus-and-theme",
      [
        s2.resize(1280, 860),
        s2.advance(100),
        ...openTab2("overlays"),
        s2.click("overlay-dialog-trigger"),
        s2.advance(250),
        s2.check("overlay-dialog-content", "exists", true),
        s2.key("Escape"),
        s2.advance(300),
        s2.check("overlay-dialog-content", "exists", false),
        s2.click("overlay-alert-trigger"),
        s2.advance(300),
        s2.check("overlay-alert-content", "role", "alertDialog"),
        s2.click("overlay-alert-cancel"),
        s2.advance(300),
        s2.check("overlay-alert-trigger", "focused", true),
        s2.check("overlay-alert-content", "exists", false),
        ...openTab2("menus"),
        s2.click("menus-dropdown-trigger"),
        s2.advance(250),
        s2.check("menus-dropdown-content", "exists", true),
        s2.key("Escape"),
        s2.advance(300),
        s2.check("menus-dropdown-content", "exists", false),
        s2.click("menus-editor-view"),
        s2.advance(200),
        s2.check("menus-editor-view-content", "exists", true),
        s2.check("menus-editor-spacious", "exists", true),
        s2.click("menus-editor-spacious"),
        s2.advance(250),
        s2.check("menus-editor-view-content", "exists", false),
        s2.click("scheme-switch"),
        s2.click("preset-trigger"),
        s2.advance(250),
        s2.check("preset-ocean", "exists", true),
        s2.click("preset-ocean"),
        s2.advance(600),
        s2.check("scheme-badge", "text", "ocean / dark"),
        s2.capture("dark-theme"),
      ],
      ["dark-theme"],
    );
  },
);

test(
  "gallery scrolls via wheel and touchpad in a compact window and survives seeded fuzzing",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("scroll");
    const runOut = await runGallery(
      "scroll-compact",
      [
        s.resize(560, 180),
        s.advance(100),
        s.check("gallery-page", "exists", true),
        s.capture("scroll-before"),
        s.wheelAt(280, 120, 220),
        s.advance(40),
        s.capture("scroll-wheel"),
        s.wheelAt(280, 120, 0, { phase: "started" }),
        s.advance(16),
        s.wheelAt(280, 120, 180, { phase: "moved" }),
        s.wheelAt(280, 120, 0, { phase: "ended" }),
        s.advance(40),
        s.capture("scroll-after"),
      ],
      ["scroll-before", "scroll-wheel", "scroll-after"],
    );
    const t = await readTrees(runOut, ["scroll-before", "scroll-wheel", "scroll-after"]);
    const [y0, y1, y2] = ["scroll-before", "scroll-wheel", "scroll-after"].map(
      k => getNode(t[k], "gallery-page").boundsLogical.y,
    );
    assert.ok(y1 < y0 - 30 && y2 < y1 - 150, `scroll deltas: ${y0} -> ${y1} -> ${y2}`);

    const baseProfile = JSON.parse(await readFile(defaultProfile, "utf8"));
    const fuzzProfile = path.join(temp.dir, "gallery-fuzz-profile.json");
    await writeJson(fuzzProfile, {
      ...baseProfile,
      limits: { ...baseProfile.limits, maxJsEntryWallMs: 30 },
      fonts: {
        ...baseProfile.fonts,
        manifest: path.relative(temp.dir, path.join(workspaceRoot, "preview/fonts/fonts.json")),
      },
    });
    let state = 0x5eed0001 >>> 0;
    const rng = () => {
      state = (state + 0x6d2b79f5) | 0;
      let v = Math.imul(state ^ (state >>> 15), 1 | state);
      v = (v + Math.imul(v ^ (v >>> 7), 61 | v)) ^ v;
      return ((v ^ (v >>> 14)) >>> 0) / 4294967296;
    };
    const pick = items => items[Math.floor(rng() * items.length)];
    const f = makeSteps("fuzz-5eed0001");
    const tabs = "atoms feedback fields choices composites overlays menus".split(" ");
    const presets = "preset-base preset-ocean preset-ember preset-midnight preset-terminal".split(
      " ",
    );
    const fuzzSteps = [f.resize(1280, 960), f.advance(100)];
    let section = "atoms";
    let openSurface = null;
    let totalMs = 100;
    const wait = ms => {
      totalMs += ms;
      fuzzSteps.push(f.advance(ms));
    };
    for (let turn = 0; turn < 18 && fuzzSteps.length < 24 && totalMs < 1100; turn += 1) {
      if (openSurface !== null) {
        if (openSurface === "preset" && rng() < 0.7) {
          fuzzSteps.push(f.click(pick(presets)));
          wait(180);
        } else if (openSurface === "menubar-view" && rng() < 0.5) {
          fuzzSteps.push(f.click("menus-editor-spacious"));
          wait(150);
        } else {
          fuzzSteps.push(f.key("Escape"));
          wait(220);
        }
        openSurface = null;
        continue;
      }
      const roll = rng();
      if (roll < 0.34) {
        section = pick(tabs);
        fuzzSteps.push(f.click(`tab-${section}`));
        wait(60);
      } else if (roll < 0.48) {
        fuzzSteps.push(f.click("scheme-switch"));
        wait(80);
      } else if (roll < 0.62) {
        fuzzSteps.push(f.click("preset-trigger"));
        wait(160);
        openSurface = "preset";
      } else if (roll < 0.74) {
        const dy = pick([180, -180, 120, -120]);
        fuzzSteps.push(f.wheelAt(640, 520, dy), f.advance(20), f.wheelAt(640, 520, -dy));
        totalMs += 20;
        wait(20);
      } else if (section === "atoms") {
        fuzzSteps.push(f.click("btn-default"));
        wait(20);
      } else if (section === "feedback") {
        fuzzSteps.push(f.click(rng() < 0.5 ? "progress-plus" : "progress-minus"));
        wait(20);
      } else if (section === "fields") {
        fuzzSteps.push(f.click("inputs-name"), f.text("Z"));
        wait(20);
      } else if (section === "choices") {
        fuzzSteps.push(f.click("inputs-terms"));
        wait(20);
      } else if (section === "composites") {
        fuzzSteps.push(f.click("avatar-toggle-src"));
        wait(40);
      } else if (section === "overlays") {
        fuzzSteps.push(f.click("overlay-dialog-trigger"));
        wait(180);
        openSurface = "dialog";
      } else if (section === "menus") {
        if (rng() < 0.5) {
          fuzzSteps.push(f.click("menus-dropdown-trigger"));
          wait(180);
          openSurface = "dropdown";
        } else {
          fuzzSteps.push(f.click("menus-editor-view"));
          wait(150);
          openSurface = "menubar-view";
        }
      }
    }
    fuzzSteps.push(f.key("Escape"), f.advance(250), f.capture("settled"));
    await runGallery("fuzz-seed-5eed0001", fuzzSteps, ["settled"], {
      profile: fuzzProfile,
      requiredCapabilities: [...GALLERY_CAPS, "input.text"],
      entryBudgetUs: 30_000,
    });
  },
);

test(
  "controls and composition scenarios keep passwords masked and avatar ownership stable",
  { timeout: 60000 },
  async () => {
    const ctrlOut = path.join(temp.dir, "run-controls");
    await runPreview({
      bundle: await buildExampleApp("controls"),
      scenario: path.join(workspaceRoot, "preview/scenarios/controls-virtual.json"),
      out: ctrlOut,
      assertEmptyResources: false,
    });
    const titles = [];
    for (const cap of ["initial", "alert-hidden", "final"]) {
      const raw = await readFile(path.join(ctrlOut, `captures/${cap}.tree.json`), "utf8");
      assert.equal(raw.includes("secret"), false, `${cap} leaked plaintext`);
      const tree = JSON.parse(raw);
      for (const id of ["password", "password-reversed"]) {
        const f = getNode(tree, id);
        assert.equal(f.role, "passwordInput");
        assert.equal(f.value, "••••••");
      }
      titles.push(getNode(tree, "alert-title").token);
    }
    assert.equal(titles[1], titles[0]);
    assert.equal(titles[2], titles[0]);

    const compOut = path.join(temp.dir, "run-composition");
    await runPreview({
      bundle: await buildExampleApp("composition"),
      scenario: path.join(workspaceRoot, "preview/scenarios/composition-virtual.json"),
      out: compOut,
      assertEmptyResources: false,
    });
    const childrenOf = (tree, tok, excluded) =>
      tree.nodes.filter(
        n => n.parent === tok && n.ownership === "application" && !excluded.has(n.testId),
      );
    const tokens = { avatar: [], fallback: [], badge: [] };
    const images = [];
    for (const cap of ["initial", "fallback", "final"]) {
      const [frame, tree] = await Promise.all([readFrame(compOut, cap), readTree(compOut, cap)]);
      assert.equal(frame.resources.requiredAssetsReady, true);
      const broken = frame.resources.resources.filter(r => r.source === "assets/broken.png");
      assert.equal(broken.length, 1);
      assert.equal(broken[0].state, "failed");
      assert.equal(broken[0].visible, false);
      const avatar = getNode(tree, "avatar");
      tokens.avatar.push(avatar.token);
      tokens.fallback.push(getNode(tree, "avatar-fallback").token);
      tokens.badge.push(getNode(tree, "avatar-badge").token);
      images.push(childrenOf(tree, avatar.token, new Set(["avatar-fallback", "avatar-badge"])));
    }
    for (const k of ["avatar", "fallback", "badge"])
      assert.ok(tokens[k][1] === tokens[k][0] && tokens[k][2] === tokens[k][0]);
    assert.deepEqual(
      images.map(i => i.length),
      [1, 0, 1],
    );
    assert.notEqual(images[2][0].token, images[0][0].token);
    const initComp = await readTree(compOut, "initial");
    assert.equal(getNode(initComp, "avatar-failed-fallback").state.visible, true);
    const failedImgs = childrenOf(
      initComp,
      getNode(initComp, "avatar-failed").token,
      new Set(["avatar-failed-fallback"]),
    );
    assert.equal(failedImgs.length, 1);
    assert.equal(failedImgs[0].state.visible, false);
  },
);

test(
  "selection and tabs scenarios preserve group, slider, and panel identity across reorder and remount",
  { timeout: 60000 },
  async () => {
    const selScenario = path.join(workspaceRoot, "preview/scenarios/selection-virtual.json");
    const selOut = path.join(temp.dir, "run-selection");
    await runPreview({
      bundle: await buildExampleApp("selection"),
      scenario: selScenario,
      out: selOut,
      assertEmptyResources: false,
      expectedAssertions: JSON.parse(await readFile(selScenario, "utf8")).steps.filter(
        st => st.op === "assert",
      ).length,
    });
    const sel = await readTrees(
      selOut,
      "initial reordered item-removed item-restored slider-hidden hidden-moved slider-restored final".split(
        " ",
      ),
    );
    const fmtOrder = tree =>
      tree.nodes.filter(n => n.parent === getNode(tree, "formatting").token).map(n => n.testId);
    assert.deepEqual(fmtOrder(sel.initial), ["format-bold", "format-italic", "format-underline"]);
    assert.deepEqual(fmtOrder(sel.reordered), ["format-underline", "format-bold", "format-italic"]);
    for (const id of "formatting format-bold format-italic format-underline".split(" ")) {
      assert.equal(getNode(sel.reordered, id).token, getNode(sel.initial, id).token);
    }
    assert.equal(
      sel["item-removed"].nodes.find(n => n.testId === "format-italic"),
      undefined,
    );
    assert.notEqual(
      getNode(sel["item-restored"], "format-italic").token,
      getNode(sel.initial, "format-italic").token,
    );
    for (const id of ["formatting", "format-bold", "format-underline"]) {
      for (const cap of ["item-removed", "item-restored"])
        assert.equal(getNode(sel[cap], id).token, getNode(sel.initial, id).token);
    }
    assert.equal(
      getNode(sel["item-restored"], "formatting-value").text,
      "Formatting: bold, italic",
    );
    for (const cap of ["slider-hidden", "hidden-moved"])
      assert.equal(
        sel[cap].nodes.find(n => n.testId === "volume"),
        undefined,
      );
    assert.equal(
      getNode(sel["slider-hidden"], "pointer-moves").text,
      getNode(sel["hidden-moved"], "pointer-moves").text,
    );
    const restoredVol = getNode(sel["slider-restored"], "volume");
    assert.notEqual(restoredVol.token, getNode(sel.initial, "volume").token);
    for (const id of "formatting format-bold format-italic format-underline quality".split(" ")) {
      assert.equal(
        getNode(sel["slider-restored"], id).token,
        getNode(sel["item-restored"], id).token,
      );
    }
    assert.equal(getNode(sel.final, "volume").token, restoredVol.token);
    assert.equal(getNode(sel.final, "volume-value").text, "Volume: 55");
    for (const id of "selection-theme before-radio quality quality-low quality-balanced quality-high quality-value alignment align-left align-center align-right alignment-value formatting format-bold format-italic format-underline formatting-value italic-toggle volume volume-value pointer-value pointer-moves disable-slider show-slider overflow overflow-first overflow-second overflow-third overflow-fourth overflow-last rotate-format".split(
      " ",
    )) {
      getNode(sel.final, id);
    }

    const tabsScenario = path.join(workspaceRoot, "preview/scenarios/tabs-virtual.json");
    const tabsInput = JSON.parse(await readFile(tabsScenario, "utf8"));
    const tabsOut = path.join(temp.dir, "run-tabs");
    await runPreview({
      bundle: await buildExampleApp("tabs"),
      scenario: tabsScenario,
      out: tabsOut,
      assertEmptyResources: false,
      expectedAssertions: tabsInput.steps.filter(st => st.op === "assert").length,
    });
    const tab = await readTrees(
      tabsOut,
      "initial edited left returned reordered removed restored disabled final".split(" "),
    );
    const disHist = getNode(tab.disabled, "auto-history");
    assert.equal(disHist.state.enabled, false);
    assert.equal(disHist.state.visible, true);
    const pt = tabsInput.steps.find(st => st.id === "click-disabled-history").position;
    const hb = disHist.boundsLogical;
    assert.ok(pt.x > hb.x && pt.x < hb.x + hb.width && pt.y > hb.y && pt.y < hb.y + hb.height);
    for (const name of ["initial", "final"]) {
      const [b1, b2] = [
        getNode(tab[name], "nested-one").boundsLogical,
        getNode(tab[name], "nested-two").boundsLogical,
      ];
      assert.ok(b2.x > b1.x && Math.abs(b2.y - b1.y) < 1);
    }
    for (const id of "auto-panel-profile auto-panel-locked auto-panel-notes auto-panel-history draft-field".split(
      " ",
    )) {
      const tok = getNode(tab.initial, id).token;
      for (const cap of Object.values(tab)) assert.equal(getNode(cap, id).token, tok);
    }
    assert.equal(
      getNode(tab.edited, "profile-field").token,
      getNode(tab.initial, "profile-field").token,
    );
    assert.equal(getNode(tab.edited, "profile-field").value, "Changed");
    assert.equal(getNode(tab.edited, "profile-count").text, "Count: 1");
    for (const id of ["profile-field", "profile-count"])
      assert.equal(
        tab.left.nodes.find(n => n.testId === id),
        undefined,
      );
    const [retField, retCount] = [
      getNode(tab.returned, "profile-field"),
      getNode(tab.returned, "profile-count"),
    ];
    assert.notEqual(retField.token, getNode(tab.edited, "profile-field").token);
    assert.notEqual(retCount.token, getNode(tab.edited, "profile-count").token);
    assert.equal(retField.value, "Preview");
    assert.equal(retCount.text, "Count: 0");
    assert.equal(getNode(tab.left, "draft-field").value, "Saved draft");

    const trigOrder = tree =>
      tree.nodes
        .filter(n => n.parent === getNode(tree, "auto-list").token)
        .map(n => n.testId)
        .filter(id => id?.startsWith("auto-"));
    assert.deepEqual(
      trigOrder(tab.initial),
      "auto-profile auto-locked auto-notes auto-history".split(" "),
    );
    assert.deepEqual(
      trigOrder(tab.reordered),
      "auto-notes auto-locked auto-profile auto-history".split(" "),
    );
    for (const id of "auto-profile auto-locked auto-notes auto-history".split(" "))
      assert.equal(getNode(tab.reordered, id).token, getNode(tab.initial, id).token);
    assert.equal(getNode(tab.reordered, "profile-field").token, retField.token);
    assert.equal(getNode(tab.reordered, "profile-count").token, retCount.token);
    assert.equal(
      tab.removed.nodes.find(n => n.testId === "auto-notes"),
      undefined,
    );
    const restoredNotes = getNode(tab.restored, "auto-notes");
    assert.notEqual(restoredNotes.token, getNode(tab.initial, "auto-notes").token);
    for (const id of ["auto-profile", "auto-locked", "auto-history"])
      assert.equal(getNode(tab.restored, id).token, getNode(tab.reordered, id).token);
    for (const id of ["automatic", "manual", "auto-list", "manual-list"])
      assert.equal(getNode(tab.final, id).token, getNode(tab.restored, id).token);
    assert.equal(getNode(tab.final, "auto-notes").token, restoredNotes.token);
    assert.equal(getNode(tab.final, "draft-field").value, "Saved draft");
    assert.equal(getNode(tab.final, "manual-value").text, "Selected: overview");
    assert.equal(getNode(tab.final, "auto-value").text, "Selected: profile");
  },
);

const DISCLOSURE_SOURCE = `
import { For, Show, createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode, NativeStyle } from "@hewel/zgui";
import { Accordion, AccordionContent, AccordionItem, AccordionTrigger, Button, Collapsible, CollapsibleContent, CollapsibleTrigger, Input, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
function Counter(props: { id: string }) { const [c, setC] = createSignal(0); return <Button testId={props.id} size="sm" onClick={() => setC(n => n + 1)}>Count: {c()}</Button>; }
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [open, setOpen] = createSignal(false);
    const [height, setHeight] = createSignal(96);
    const [style, setStyle] = createSignal<NativeStyle>({ "background-color": "var(--zui-color-muted)" });
    const [shown, setShown] = createSignal(true);
    const [dark, setDark] = createSignal(false);
    const [values, setValues] = createSignal<readonly string[]>(["a"]);
    const [multiple, setMultiple] = createSignal(false);
    const [empty, setEmpty] = createSignal(false);
    const [order, setOrder] = createSignal(["a", "b", "c"]);
    const [disabled, setDisabled] = createSignal(false);
    return (
      <ThemeProvider scheme={dark() ? "dark" : "light"}>
        <column style={{ width: "720px", padding: "12px", gap: "8px", "background-color": "var(--zui-color-background)", color: "var(--zui-color-foreground)" }}>
          <text style={{ "font-size": "20px", "font-weight": "600" }}>Disclosures</text>
          <row style={{ gap: "8px" }}>
            <Button testId="grow" size="sm" onClick={() => setHeight(144)}>Grow</Button>
            <Button testId="restyle" size="sm" onClick={() => setStyle("background-color:var(--zui-color-accent);")}>Restyle</Button>
            <Button testId="show" size="sm" onClick={() => setShown(v => !v)}>Show/hide</Button>
            <Button testId="theme" size="sm" onClick={() => setDark(v => !v)}>Theme</Button>
            <Button testId="multiple" size="sm" onClick={() => setMultiple(v => !v)}>Multi</Button>
            <Button testId="empty" size="sm" onClick={() => setEmpty(v => !v)}>Empty</Button>
            <Button testId="order" size="sm" onClick={() => setOrder(["c", "a", "b"])}>Order</Button>
            <Button testId="disable" size="sm" onClick={() => setDisabled(v => !v)}>Disable</Button>
          </row>
          <row style={{ gap: "16px" }}><text testId="c-state">{open() ? "open" : "closed"}</text><text testId="acc-state">{values().join(",") || "none"}</text><text testId="mode-state">{multiple() ? "multiple" : "single"}</text></row>
          <Show when={shown()}>
            <row testId="scene" style={{ gap: "16px", "align-items": "flex-start" }}>
              <column style={{ width: "340px", "flex-shrink": "0", gap: "8px" }}>
                <Button testId="before" size="sm">Before details</Button>
                <Collapsible open={open()} onOpenChange={setOpen}>
                  <CollapsibleTrigger testId="details-trigger">Persistent details</CollapsibleTrigger>
                  <CollapsibleContent testId="details-content" style={style()}>
                    <column testId="details-body" style={{ height: \`\${height()}px\`, "flex-shrink": "0", padding: "8px", gap: "8px" }}>
                      <Input testId="details-input" defaultValue="seed" label="Saved detail" onKeyDown={e => { if (e.key === "Escape") { setOpen(false); e.preventDefault(); } }} />
                      <Counter id="details-count" />
                    </column>
                  </CollapsibleContent>
                </Collapsible>
                <Button testId="after" size="sm">After details</Button>
              </column>
              <column style={{ width: "340px", "flex-shrink": "0", gap: "8px" }}>
                <Button testId="before-accordion" size="sm">Before accordion</Button>
                <Accordion testId="accordion" value={values()} onValueChange={setValues} selection={multiple() ? "multiple" : "single"} collapsible={empty()} disabled={disabled()}>
                  <For each={order()}>{id => (
                    <AccordionItem value={id} testId={\`acc-item-\${id}\`} disabled={id === "b"}>
                      <AccordionTrigger testId={\`acc-\${id}\`} level={2}><text>Section {id.toUpperCase()}</text></AccordionTrigger>
                      <AccordionContent testId={\`acc-content-\${id}\`}>
                        <Show when={id === "a"} fallback={<box style={{ height: "40px" }}><Counter id={\`acc-count-\${id}\`} /></box>}>
                          <Collapsible defaultOpen>
                            <CollapsibleTrigger testId="nested-trigger">Nested details</CollapsibleTrigger>
                            <CollapsibleContent testId="nested-content"><box style={{ height: "40px", padding: "8px", "background-color": "var(--zui-color-muted)" }}><text>Independent measurement</text></box></CollapsibleContent>
                          </Collapsible>
                        </Show>
                      </AccordionContent>
                    </AccordionItem>
                  )}</For>
                </Accordion>
              </column>
            </row>
          </Show>
        </column>
      </ThemeProvider>
    );
  }, root);
}
`;

test(
  "Collapsible and Accordion exercise height animation, keyboard navigation, reorder, and remount",
  { timeout: 60000 },
  async () => {
    const bundle = await buildFixtureApp(
      path.join(temp.dir, "disclosure-app"),
      "disclosure",
      DISCLOSURE_SOURCE,
      { rawSource: true },
    );
    const runDisc = (name, steps) =>
      runScenario({
        projectDir: temp.dir,
        bundle,
        name,
        id: `disclosure-${name}`,
        requiredCapabilities:
          "pixels virtual-time selectors.test-id input.pointer input.keyboard input.text tree.inspect".split(
            " ",
          ),
        steps,
        assertEmptyResources: false,
        maxJsStackBytes: 350_000,
        timeoutMs: 30_000,
      });

    // Pointer-clicking a disabled target requires coordinates measured from an initial snapshot.
    const baseline = await runDisc("baseline", [
      { id: "base-cap", op: "capture", captureId: "initial", requiredFrameTimeUs: 0 },
    ]);
    const metrics = await readMetrics(baseline.out);
    assert.equal(metrics.jsStackLimitBytes, 350_000);
    assert.ok(metrics.maxJsEntryDurationUs < 25_000, `mount ${metrics.maxJsEntryDurationUs}us`);
    const disB = getNode(await readTree(baseline.out, "initial"), "acc-b").boundsLogical;
    const disPt = { x: disB.x + disB.width / 2, y: disB.y + disB.height / 2 };

    const s = makeSteps("disc");
    const full = await runDisc("full", [
      s.capture("initial", { requiredFrameTimeUs: 0 }),
      s.check("c-state", "text", "closed"),
      s.check("acc-state", "text", "a"),
      s.check("acc-b", "enabled", false),
      s.check("details-trigger", "role", "button"),
      s.check("acc-content-a", "role", "region"),
      s.clickAt(disPt.x, disPt.y),
      s.check("acc-state", "text", "a"),
      s.click("before"),
      s.key("Tab"),
      s.check("details-trigger", "focused", true),
      s.key("Tab"),
      s.check("after", "focused", true),
      s.click("details-trigger"),
      s.advance(300),
      s.capture("opened"),
      s.check("c-state", "text", "open"),
      s.click("details-input"),
      s.key("Home"),
      s.key("End", ["Shift"]),
      s.text("kept"),
      s.check("details-input", "value", "kept"),
      s.click("details-count"),
      s.check("details-count", "text", "Count: 1"),
      s.capture("edited"),
      s.click("grow"),
      s.advance(80),
      s.capture("growing"),
      s.advance(220),
      s.capture("grown"),
      s.click("restyle"),
      s.click("details-input"),
      s.key("Escape"),
      s.check("details-trigger", "focused", true),
      s.check("c-state", "text", "closed"),
      s.advance(80),
      s.capture("closing"),
      s.advance(220),
      s.capture("closed"),
      s.check("details-input", "value", "kept"),
      s.check("details-count", "text", "Count: 1"),
      s.key("Tab"),
      s.check("after", "focused", true),
      s.key("Tab", ["Shift"]),
      s.check("details-trigger", "focused", true),
      s.key("Space"),
      s.advance(300),
      s.capture("reopened"),
      s.check("c-state", "text", "open"),
      s.check("details-input", "value", "kept"),
      s.click("before-accordion"),
      s.key("Tab"),
      s.check("acc-a", "focused", true),
      s.key("ArrowDown"),
      s.check("acc-c", "focused", true),
      s.check("acc-state", "text", "a"),
      s.key("Home"),
      s.check("acc-a", "focused", true),
      s.key("End"),
      s.check("acc-c", "focused", true),
      s.key("Enter"),
      s.advance(300),
      s.check("acc-state", "text", "c"),
      s.capture("single"),
      s.key("Space"),
      s.check("acc-state", "text", "c"),
      s.click("empty"),
      s.click("acc-c"),
      s.advance(300),
      s.check("acc-state", "text", "none"),
      s.click("multiple"),
      s.check("mode-state", "text", "multiple"),
      s.click("acc-a"),
      s.click("acc-c"),
      s.advance(300),
      s.check("acc-state", "text", "a,c"),
      s.click("acc-count-c"),
      s.check("acc-count-c", "text", "Count: 1"),
      s.capture("multiple"),
      s.click("order"),
      s.advance(300),
      s.capture("reordered"),
      s.check("acc-count-c", "text", "Count: 1"),
      s.click("before-accordion"),
      s.key("Tab"),
      s.check("acc-c", "focused", true),
      s.key("End"),
      s.check("acc-a", "focused", true),
      s.key("Home"),
      s.check("acc-c", "focused", true),
      s.check("acc-state", "text", "a,c"),
      s.click("disable"),
      s.capture("disabled"),
      s.check("acc-a", "enabled", false),
      s.check("acc-c", "enabled", false),
      s.click("disable"),
      s.click("theme"),
      s.advance(300),
      s.capture("dark"),
      s.click("show"),
      s.capture("removed"),
      s.check("scene", "exists", false),
      s.click("show"),
      s.advance(300),
      s.capture("remounted"),
      s.check("details-input", "value", "seed"),
      s.check("details-count", "text", "Count: 0"),
      s.check("acc-count-c", "text", "Count: 0"),
      s.check("c-state", "text", "open"),
      s.check("acc-state", "text", "a,c"),
    ]);

    const capNames =
      "initial opened edited growing grown closing closed reopened single multiple reordered disabled dark removed remounted".split(
        " ",
      );
    const t = await readTrees(full.out, capNames);
    const bFull = getNode(t.initial, "acc-b").boundsLogical;
    assert.ok(
      disPt.x > bFull.x &&
        disPt.x < bFull.x + bFull.width &&
        disPt.y > bFull.y &&
        disPt.y < bFull.y + bFull.height,
    );

    const h = (name, id) => getNode(t[name], id).boundsLogical.height;
    const near = (a, e, lbl) => assert.ok(Math.abs(a - e) < 0.05, `${lbl}: ${a} != ${e}`);
    for (const n of ["initial", "closed"]) near(h(n, "details-content"), 0, n);
    for (const n of ["opened", "edited"]) near(h(n, "details-content"), 96, n);
    for (const n of ["grown", "reopened", "dark", "remounted"])
      near(h(n, "details-content"), 144, n);
    assert.ok(h("growing", "details-content") > 96 && h("growing", "details-content") < 144);
    assert.ok(h("closing", "details-content") > 0 && h("closing", "details-content") < 144);
    const grown = getNode(t.grown, "details-content");
    assert.ok(Math.abs(grown.boundsDevice.height - grown.boundsLogical.height * 1.75) < 0.1);
    for (const n of ["initial", "multiple", "reordered", "dark", "remounted"])
      near(h(n, "nested-content"), 40, n);

    for (const id of "details-content details-body details-input details-count acc-item-a acc-item-b acc-item-c acc-a acc-b acc-c acc-content-a acc-content-b acc-content-c acc-count-c nested-content".split(
      " ",
    )) {
      const tok = getNode(t.initial, id).token;
      for (const n of capNames)
        if (n !== "removed" && n !== "remounted") assert.equal(getNode(t[n], id).token, tok);
      assert.equal(
        t.removed.nodes.find(node => node.testId === id),
        undefined,
      );
      assert.notEqual(getNode(t.remounted, id).token, tok);
    }
    for (const n of ["edited", "closed", "reopened", "dark"]) {
      assert.equal(getNode(t[n], "details-input").value, "kept");
      assert.equal(getNode(t[n], "details-count").text, "Count: 1");
    }
    const orderOf = tree =>
      tree.nodes.filter(n => n.parent === getNode(tree, "accordion").token).map(n => n.testId);
    assert.deepEqual(orderOf(t.initial), ["acc-item-a", "acc-item-b", "acc-item-c"]);
    assert.deepEqual(orderOf(t.reordered), ["acc-item-c", "acc-item-a", "acc-item-b"]);
    for (const n of ["initial", "dark", "remounted"]) {
      assert.equal(
        t[n].nodes.find(node => node.token === getNode(t[n], "acc-a").parent)?.role,
        "heading",
      );
    }
    assert.equal(getNode(t.initial, "acc-content-a").role, "region");
    for (const n of ["multiple", "dark"]) {
      for (const id of "before after before-accordion grow restyle show theme multiple empty order disable details-trigger details-input details-count acc-a acc-b acc-c acc-count-c nested-trigger".split(
        " ",
      )) {
        const b = getNode(t[n], id).boundsLogical;
        assert.ok(
          b.x >= -0.05 && b.y >= -0.05 && b.x + b.width <= 800.05 && b.y + b.height <= 600.05,
        );
      }
    }
  },
);

test(
  "workbench SplitPane, Select/Combobox, TreeView, and Toast pass in two consolidated runs",
  { timeout: 60000 },
  async () => {
    const s1 = makeSteps("wb1");
    const r1 = await runScenario({
      projectDir: temp.dir,
      bundle: workbenchBundle,
      name: "workbench-split-select",
      requiredCapabilities: WORKBENCH_CAPS,
      steps: [
        s1.resize(900, 660),
        s1.advance(60),
        s1.check("wb-split-readout", "text", "left:40,collapsed:false"),
        s1.capture("initial"),
        s1.click("wb-split-handle"),
        s1.advance(20),
        s1.key("ArrowRight"),
        s1.advance(30),
        s1.check("wb-split-readout", "text", "left:45,collapsed:false"),
        s1.check("wb-split-right-readout", "text", "right:55"),
        s1.key("Enter"),
        s1.advance(30),
        s1.check("wb-split-readout", "text", "left:0,collapsed:true"),
        s1.key("Enter"),
        s1.advance(30),
        s1.check("wb-split-readout", "text", "left:45,collapsed:false"),
        s1.down("wb-split-handle"),
        s1.moveAt(540, 210),
        s1.upAt(540, 210),
        s1.advance(40),
        s1.capture("dragged"),
        s1.click("wb-select"),
        s1.advance(60),
        s1.check("wb-select-list", "exists", true),
        s1.key("End"),
        s1.advance(40),
        s1.key("Enter"),
        s1.advance(40),
        s1.check("wb-select-val", "text", "sel:opt-24"),
        s1.check("wb-select-list", "exists", false),
        s1.click("wb-combo-input"),
        s1.advance(40),
        s1.check("wb-combo-list", "exists", true),
        s1.key({ character: "a" }, ["Control"]),
        s1.text("zzzz-no-match"),
        s1.advance(40),
        s1.capture("combo-empty"),
        s1.key({ character: "a" }, ["Control"]),
        s1.text("Option 15"),
        s1.advance(40),
        s1.key("Enter"),
        s1.advance(40),
        s1.check("wb-combo-val", "text", "combo:opt-15"),
        s1.check("wb-combo-list", "exists", false),
      ],
    });
    const t1 = await readTrees(r1.out, ["initial", "dragged", "combo-empty"]);
    assert.ok(
      getNode(t1.dragged, "wb-split-left").boundsLogical.width >
        getNode(t1.initial, "wb-split-left").boundsLogical.width + 60,
    );
    assert.ok(t1["combo-empty"].nodes.find(n => n.text === "Nothing matched"));
    assert.equal(r1.result.teardown?.clean, true);

    const s2 = makeSteps("wb2");
    const r2 = await runScenario({
      projectDir: temp.dir,
      bundle: workbenchBundle,
      name: "workbench-tree-toast",
      requiredCapabilities: WORKBENCH_CAPS,
      steps: [
        s2.resize(900, 660),
        s2.advance(60),
        s2.click("tree-item-workspace"),
        s2.advance(30),
        ...["ArrowRight", "ArrowDown", "ArrowRight", "ArrowDown", "Enter"].flatMap(k => [
          s2.key(k),
          s2.advance(30),
        ]),
        s2.check(
          "wb-tree-state",
          "text",
          "sel:workspace/notes/alpha.md,act:workspace/notes/alpha.md,exp:workspace|workspace/notes",
        ),
        s2.key("ArrowLeft"),
        s2.advance(20),
        s2.key("ArrowLeft"),
        s2.advance(30),
        s2.check(
          "wb-tree-state",
          "text",
          "sel:workspace/notes/alpha.md,act:workspace/notes/alpha.md,exp:workspace",
        ),
        s2.click("tree-item-node-0"),
        s2.advance(30),
        s2.capture("vtree-top"),
        s2.key("End"),
        s2.advance(40),
        s2.key("Enter"),
        s2.advance(40),
        s2.check("wb-vtree-state", "text", "vsel:node-119"),
        s2.click("btn-toast-stack"),
        s2.advance(50),
        s2.check("toast-count", "text", "toasts:2"),
        s2.check("wb-toast-region", "exists", true),
        s2.click("btn-toast-clear"),
        s2.advance(40),
        s2.check("toast-count", "text", "toasts:0"),
        s2.click("btn-toast-success"),
        s2.advance(40),
        s2.check("toast-count", "text", "toasts:1"),
        s2.move("wb-toast-region"),
        s2.advance(300),
        s2.check("toast-count", "text", "toasts:1"),
        s2.moveAt(10, 10),
        s2.advance(300),
        s2.check("toast-count", "text", "toasts:0"),
        s2.click("btn-toast-success"),
        s2.advance(50),
        s2.click("toast-action-save-1"),
        s2.advance(40),
        s2.check("toast-action-log", "text", "undo-clicked"),
        s2.check("toast-count", "text", "toasts:0"),
        s2.click("toggle-reduced"),
        s2.click("btn-toast-promise"),
        s2.advance(50),
        s2.check("toast-count", "text", "toasts:1"),
        s2.capture("toast-promise-reduced"),
        s2.click("toggle-scheme"),
        s2.advance(60),
        s2.check("toggle-scheme", "text", "Scheme:dark"),
      ],
    });
    const t2 = await readTrees(r2.out, ["vtree-top", "toast-promise-reduced"]);
    const virt = t2["vtree-top"].nodes.filter(n => n.testId?.startsWith("tree-item-node-"));
    assert.ok(virt.length > 0 && virt.length < 30);
    assert.ok(t2["toast-promise-reduced"].nodes.find(n => n.text === "Synced:ok"));
    assert.equal(r2.result.teardown?.clean, true);
  },
);

async function runWave4a(name, source, steps) {
  const bundle = await buildFixtureApp(path.join(temp.dir, `${name}-app`), name, source, {
    rawSource: true,
  });
  return runScenario({
    projectDir: temp.dir,
    bundle,
    name,
    profile: functionalProfile,
    requiredCapabilities: [],
    forbidJsDiagnostics: true,
    width: 640,
    height: 480,
    scale: 1,
    steps,
  });
}

test("AlertDialog blocks backdrop clicks and restores focus across Escape, Cancel, and Action", async () => {
  const s = makeSteps("alert");
  const { out } = await runWave4a(
    "alert-confirmation",
    `
    import { createSignal, renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
    import { AlertDialog, AlertDialogTrigger, AlertDialogContent, AlertDialogHeader, AlertDialogMedia, AlertDialogTitle, AlertDialogDescription, AlertDialogFooter, AlertDialogCancel, AlertDialogAction, ThemeProvider } from "@hewel/zgui/components";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      const [confirmed, setConfirmed] = createSignal(false);
      return renderApp(() => <ThemeProvider><column style={{ padding: "16px", alignItems: "start" }}>
        <text testId="result">{confirmed() ? "Deleted" : "Kept"}</text>
        <AlertDialog>
          <AlertDialogTrigger testId="launch">Delete item</AlertDialogTrigger>
          <AlertDialogContent testId="confirmation" size="sm">
            <AlertDialogHeader><AlertDialogMedia>!</AlertDialogMedia><AlertDialogTitle>Delete item?</AlertDialogTitle><AlertDialogDescription>This cannot be undone.</AlertDialogDescription></AlertDialogHeader>
            <AlertDialogFooter><AlertDialogCancel testId="cancel">Cancel</AlertDialogCancel><AlertDialogAction testId="confirm" onClick={() => setConfirmed(true)}>Delete</AlertDialogAction></AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      </column></ThemeProvider>, root);
    }
    `,
    [
      s.click("launch"),
      s.advance(400),
      s.clickAt(10, 10),
      s.advance(400),
      s.check("confirmation", "exists", true),
      s.check("cancel", "focused", true),
      s.capture("open"),
      s.key("Escape"),
      s.advance(400),
      s.check("confirmation", "exists", false),
      s.check("launch", "focused", true),
      s.key("Enter"),
      s.advance(400),
      s.click("cancel"),
      s.advance(400),
      s.check("confirmation", "exists", false),
      s.check("launch", "focused", true),
      s.check("result", "text", "Kept"),
      s.key("Enter"),
      s.advance(400),
      s.click("confirm"),
      s.advance(400),
      s.check("confirmation", "exists", false),
      s.check("launch", "focused", true),
      s.check("result", "text", "Deleted"),
    ],
  );
  const dialog = getNode(await readTree(out, "open"), "confirmation");
  assert.equal(dialog.role, "alertDialog");
  assert.equal(dialog.name, "Delete item?");
  assert.ok(dialog.boundsLogical.x > 10 && dialog.boundsLogical.width <= 321);
});

test(
  "Table aligns columns and scopes footers; virtual and measured DataTable sort, resize, and keep focus",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("tbl");
    const { out } = await runWave4a(
      "table-workbench",
      `
    import { createSignal, renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
    import { DataTable, Table, TableBody, TableCell, TableFooter, TableHead, TableHeader, TableRow, ThemeProvider } from "@hewel/zgui/components";
    import type { DataTableColumn } from "@hewel/zgui/components";
    export const hostApiVersion = 1;
    const rows = Array.from({ length: 1000 }, (_, i) => ({ id: 999 - i, rank: ((999 - i) * 7) % 1000 }));
    const columns: readonly DataTableColumn<(typeof rows)[number]>[] = [
      { id: "rank", header: () => <text testId="sort-rank">Rank</text>, sortable: true, resizable: true, width: 112, minWidth: 80, maxWidth: 172, sortAccessor: r => r.rank, cell: (r, i) => <text testId={"rank-" + i()}>{r.rank}</text> },
      { id: "id", header: () => <text testId="id-header">ID</text>, width: 140, cell: r => <text testId={"row-" + r.id}>{r.id}</text> },
    ];
    export function mount(root: NativeNode) {
      const [activated, setActivated] = createSignal("None");
      return renderApp(() => <ThemeProvider><column style={{ gap: "12px" }}>
        <Table testId="static-table" columns="84px 1fr" stickyHeader style="--zui-color-muted: #ff0000">
          <TableHeader><TableRow><TableHead>Unit</TableHead><TableHead testId="static-head">State</TableHead></TableRow></TableHeader>
          <TableBody><TableRow><TableCell>Network</TableCell><TableCell testId="static-cell">Ready</TableCell></TableRow></TableBody>
          <TableFooter><TableRow>
            <TableCell testId="footer-cell">Total</TableCell>
            <TableCell><Table style="width: 160px"><TableBody><TableRow><TableCell testId="nested-cell"><box testId="nested-marker" style="width: 8px; height: 8px; background-color: #0000ff" /></TableCell></TableRow></TableBody></Table></TableCell>
          </TableRow></TableFooter>
        </Table>
        <DataTable testId="table-grid" data={rows} columns={columns} height={168} itemHeight={28} toolbar={<text testId="activated">{activated()}</text>} onRowActivate={(r, i) => setActivated(r.id + " at " + i)} />
      </column></ThemeProvider>, root);
    }
    `,
      [
        s.advance(32),
        s.check("rank-0", "text", "993"),
        s.capture("initial"),
        s.click("sort-rank"),
        s.check("rank-0", "text", "0"),
        s.key("Space"),
        s.check("rank-0", "text", "999"),
        s.key("Enter"),
        s.check("rank-0", "text", "993"),
        s.down({ surface: "main", role: "splitter", name: "Resize rank column" }),
        s.moveAt(330, 430),
        s.upAt(330, 430),
        s.advance(32),
        s.capture("resized"),
        s.key("ArrowLeft"),
        s.advance(32),
        s.capture("nudged"),
        s.wheelOn("row-997", 850),
        s.advance(400),
        s.capture("scrolled"),
        s.key("Tab", ["Shift"]),
        s.key("Tab", ["Shift"]),
        s.check("table-grid", "focused", true),
        s.key("End"),
        s.advance(32),
        s.key("Enter"),
        s.check("activated", "text", "0 at 999"),
        s.capture("last"),
      ],
    );
    const [t, png] = await Promise.all([
      readTrees(out, "initial resized nudged scrolled last".split(" ")),
      readPng(path.join(out, "captures/initial.png")),
    ]);
    const parent = (tree, id) => tree.nodes.find(n => n.token === getNode(tree, id).parent);
    const colW = (tree, id) => parent(tree, id).boundsLogical.width;
    assert.equal(getNode(t.initial, "static-table").role, "table");
    assert.equal(
      getNode(t.initial, "static-head").boundsLogical.x,
      getNode(t.initial, "static-cell").boundsLogical.x,
    );
    const sample = (id, inset = 3) => {
      const { x, y, width, height } = getNode(t.initial, id).boundsDevice;
      return pixelAt(png, Math.floor(x + width - inset), Math.floor(y + height / 2));
    };
    const [footer, body] = [sample("footer-cell"), sample("static-cell")];
    assert.ok(footer[0] - footer[1] > body[0] - body[1] + 40);
    assert.deepEqual(sample("nested-marker"), [0, 0, 255, 255]);
    assert.deepEqual(sample("nested-cell", 30), footer);
    assert.deepEqual(
      [colW(t.initial, "rank-0"), colW(t.resized, "rank-0"), colW(t.nudged, "rank-0")],
      [112, 172, 164],
    );
    for (const tree of [t.initial, t.resized, t.nudged])
      assert.equal(
        parent(tree, "id-header").boundsLogical.x,
        parent(tree, "row-999").boundsLogical.x,
      );
    assert.deepEqual(
      getNode(t.scrolled, "id-header").boundsLogical,
      getNode(t.nudged, "id-header").boundsLogical,
    );
    assert.ok(!t.scrolled.nodes.some(n => n.testId === "rank-0"));
    assert.ok(
      t.last.nodes.filter(n => n.testId?.startsWith("rank-")).length < 20 &&
        getNode(t.last, "row-0").boundsLogical.height > 0,
    );

    const m = makeSteps("mtbl");
    const measured = await runWave4a(
      "measured-table",
      `
    import { renderApp } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
    import { DataTable, ThemeProvider } from "@hewel/zgui/components"; import type { DataTableColumn } from "@hewel/zgui/components";
    export const hostApiVersion = 1;
    const rows = Array.from({ length: 80 }, (_, r) => r);
    const columns: DataTableColumn<number>[] = [{ id: "message", header: "Message", width: 200, cell: r => <box testId={"message-" + r} style={{ height: r % 2 ? "48px" : "24px" }}><text>Log {r}</text></box> }];
    export function mount(root: NativeNode) { return renderApp(() => <ThemeProvider><DataTable testId="measured-grid" data={rows} columns={columns} height={160} estimatedItemHeight={40} /></ThemeProvider>, root); }
    `,
      [
        m.advance(200),
        m.capture("initial"),
        m.key("Tab"),
        m.check("measured-grid", "focused", true),
        m.key("End"),
        m.advance(200),
        m.check("measured-grid", "focused", true),
        m.capture("last"),
      ],
    );
    const mt = await readTrees(measured.out, ["initial", "last"]);
    const [short, tall] = [
      getNode(mt.initial, "message-0").boundsLogical,
      getNode(mt.initial, "message-1").boundsLogical,
    ];
    assert.equal(tall.height - short.height, 24);
    assert.ok(tall.y >= short.y + short.height);
    const [grid, row79] = [
      getNode(mt.last, "measured-grid").boundsLogical,
      getNode(mt.last, "message-79").boundsLogical,
    ];
    assert.ok(
      row79.y >= grid.y + 40 &&
        row79.y + row79.height <= grid.y + grid.height &&
        !mt.last.nodes.some(n => n.testId === "message-0"),
    );
  },
);

const CALENDAR_SOURCE = `
import { createSignal, renderApp, Show } from "@hewel/zgui"; import type { NativeNode } from "@hewel/zgui";
import { Button, Calendar, DatePicker, ThemeProvider } from "@hewel/zgui/components"; import type { DateRangeValue } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  const [view, setView] = createSignal<"single" | "locales" | "range" | "picker">("single");
  const [date, setDate] = createSignal<string | null>(null);
  const [range, setRange] = createSignal<DateRangeValue | null>(null);
  const [month, setMonth] = createSignal("2024-02");
  return renderApp(() => <ThemeProvider><column style="padding: 12px">
    <row><Button testId="locales" onClick={() => setView("locales")}>Locales</Button><Button testId="range" onClick={() => setView("range")}>Range</Button><Button testId="picker" onClick={() => setView("picker")}>Picker</Button></row>
    <Show when={view() === "single"}><Calendar locale="en-US" month={month()} onMonthChange={setMonth} value={date()} onValueChange={setDate} /><text testId="chosen">{date() ?? "none"}</text></Show>
    <Show when={view() === "locales"}><row><Calendar testId="german" locale="de-DE" defaultMonth="2026-02" /><Calendar testId="chinese" locale="zh-CN" defaultMonth="2026-02" /></row></Show>
    <Show when={view() === "range"}><Calendar mode="range" numberOfMonths={2} defaultMonth="2024-02" value={range()} onValueChange={setRange} /><text testId="range-chosen">{range() ? range()!.start + "/" + (range()!.end ?? "pending") : "none"}</text></Show>
    <Show when={view() === "picker"}><DatePicker triggerTestId="launch" contentTestId="surface" calendarTestId="picker-calendar" locale="en-US" defaultValue="2024-02-28" placeholder="Choose date" captionLayout="dropdown" yearRange={[2022, 2022]} clearable /></Show>
  </column></ThemeProvider>, root);
}
`;

test(
  "Calendar and DatePicker localize weeks, paint virtual today/range hover, and preserve keyboard focus",
  { timeout: 60000 },
  async () => {
    const bundle = await buildFixtureApp(
      path.join(temp.dir, "calendar-app"),
      "calendar-datepicker",
      CALENDAR_SOURCE,
      { rawSource: true },
    );
    const profile = path.join(temp.dir, "calendar-profile.json");
    const config = JSON.parse(await readFile(functionalProfile, "utf8"));
    config.surface.scale = 1;
    config.limits.maxOutputBytes = 128 * 1024 * 1024;
    config.clock.epochMs = Date.UTC(2024, 2, 1, 0, 30);
    config.fonts.manifest = path.relative(
      temp.dir,
      path.join(workspaceRoot, "preview/fonts/fonts.json"),
    );
    const fixture = path.join(temp.dir, "calendar-fixture.json");
    await Promise.all([
      writeJson(profile, config),
      writeJson(fixture, {
        schemaVersion: 1,
        id: "calendar",
        services: {},
        events: [],
        timeZone: "America/Los_Angeles",
      }),
    ]);

    const s = makeSteps("cal");
    const day = name => ({ surface: "main", role: "button", name });
    const nav = [
      ["ArrowRight", "2024-03-01"],
      ["ArrowDown", "2024-03-08"],
      ["ArrowUp", "2024-03-01"],
      ["ArrowLeft", "2024-02-29"],
      ["Home", "2024-02-25"],
      ["End", "2024-03-02"],
      ["PageUp", "2024-02-02"],
      ["PageDown", "2024-03-02"],
      ["PageUp", "2023-03-02", ["Shift"]],
      ["PageDown", "2024-03-02", ["Shift"]],
    ];
    const { out } = await runScenario({
      projectDir: temp.dir,
      bundle,
      name: "calendar",
      profile,
      fixture,
      requiredCapabilities: ["pixels"],
      forbidJsDiagnostics: true,
      steps: [
        s.capture("today", { surface: "main" }),
        s.click(day("2024-02-29")),
        s.check("chosen", "text", "2024-02-29"),
        ...nav.flatMap(([k, d, mod]) => [s.key(k, mod), s.check(day(d), "focused", true)]),
        s.key("Space"),
        s.check("chosen", "text", "2024-03-02"),
        s.click("locales"),
        s.capture("locales", { surface: "main" }),
        s.click("range"),
        s.click(day("2024-02-29")),
        s.check("range-chosen", "text", "2024-02-29/pending"),
        s.capture("before-hover", { surface: "main" }),
        s.move(day("2024-03-02")),
        s.advance(250),
        s.capture("hover", { surface: "main" }),
        s.check("range-chosen", "text", "2024-02-29/pending"),
        s.click(day("2024-03-02")),
        s.check("range-chosen", "text", "2024-02-29/2024-03-02"),
        s.move("range"),
        s.advance(250),
        s.capture("committed", { surface: "main" }),
        s.click("picker"),
        s.click("launch"),
        s.advance(250),
        s.check("picker-calendar", "exists", true),
        s.check(day("2024-02-28"), "focused", true),
        s.click(day("2024-02-29")),
        s.advance(250),
        s.check("surface", "exists", false),
        s.check("launch", "focused", true),
        s.check("launch", "text", "Feb 29, 2024"),
        s.click("launch"),
        s.advance(250),
        s.key("Escape"),
        s.advance(250),
        s.check("surface", "exists", false),
        s.check("launch", "focused", true),
        s.check("launch", "text", "Feb 29, 2024"),
        s.click("launch"),
        s.advance(250),
        s.clickAt(750, 550),
        s.advance(250),
        s.check("surface", "exists", false),
        s.check("launch", "focused", true),
        s.click(day("Clear date")),
        s.check("launch", "text", "Choose date"),
        s.click("launch"),
        s.advance(250),
        s.click(day("Next month")),
        s.check({ surface: "main", role: "grid", name: "March 2024" }, "exists", true),
        s.click({ surface: "main", role: "comboBox", name: "Month" }),
        s.key("ArrowDown"),
        s.key("Enter"),
        s.check({ surface: "main", role: "grid", name: "April 2024" }, "exists", true),
        s.click({ surface: "main", role: "comboBox", name: "Year" }),
        s.check({ surface: "main", role: "listBoxOption", name: "2023" }, "exists", false),
        s.key("Enter"),
        s.check({ surface: "main", role: "grid", name: "April 2022" }, "exists", true),
        s.key("Escape"),
        s.advance(250),
        s.check("launch", "focused", true),
      ],
    });

    const t = await readTrees(out, ["today", "locales", "before-hover", "hover", "committed"]);
    const findBtn = (tree, name) => tree.nodes.find(n => n.role === "button" && n.name === name);
    const headers = (tree, scope) => {
      const desc = new Set([scope?.token]);
      return tree.nodes
        .filter(n => {
          if (scope && !desc.has(n.parent)) return false;
          desc.add(n.token);
          return n.role === "columnHeader";
        })
        .sort((a, b) => a.boundsLogical.x - b.boundsLogical.x)
        .map(n => n.text);
    };
    assert.equal(headers(t.today)[0], "Sun");
    assert.match(headers(t.locales, getNode(t.locales, "german"))[0], /^Mo/);
    assert.match(headers(t.locales, getNode(t.locales, "chinese"))[0], /一/);
    assert.ok(t.locales.nodes.some(n => n.text === "Februar 2026"));
    assert.ok(t.locales.nodes.some(n => n.text === "二月 2026" || n.text === "2月 2026"));
    assert.ok(findBtn(t.locales, "2026-02-28") && findBtn(t.locales, "2026-02-29") === undefined);

    const fill = async (cap, name) => {
      const { boundsDevice: r } = findBtn(t[cap], name);
      const png = await readPng(path.join(out, `captures/${cap}.png`));
      return pixelAt(png, Math.floor(r.x + r.width * 0.2), Math.floor(r.y + r.height / 2));
    };
    assert.notDeepEqual(await fill("today", "2024-02-29"), await fill("today", "2024-02-28"));
    const hover = await fill("hover", "2024-03-01");
    assert.notDeepEqual(hover, await fill("before-hover", "2024-03-01"));
    assert.deepEqual(hover, await fill("committed", "2024-03-01"));
  },
);

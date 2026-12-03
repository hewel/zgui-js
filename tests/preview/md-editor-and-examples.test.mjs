import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildExampleApp,
  createTempWorkspace,
  emptyFixture,
  functionalProfile,
  getNode,
  pixelAt,
  readMetrics,
  readPng,
  readTree,
  runScenario,
  workspaceRoot,
  writeJson,
} from "./harness.mjs";

const PNG_1X1_BASE64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

const WORKSPACE_WELCOME_MD = [
  "# Welcome to Studio",
  "",
  "Intro line with 你好🚀世界 UTF-16 test.",
  "",
  "```ts",
  'export const studio = "ready";',
  "```",
  "",
  ...Array.from({ length: 20 }, (_, i) => [
    `Spacer paragraph ${i + 1} for scroll testing.`,
    "",
  ]).flat(),
  "## Deep Target Section",
  "",
  "Reached via programmatic scrollIntoView.",
].join("\n");

const DEEP_HEADING_LINE = WORKSPACE_WELCOME_MD.split("\n").indexOf("## Deep Target Section");

const WORKSPACE_ARCH_MD = [
  "# Architecture Notes",
  "",
  "WaylandPipeline renders native Wayland surfaces with Vello and Stylo.",
  "",
  "- [ ] Verify FTS5 search hit",
].join("\n");

const STUDIO_CAPS =
  "pixels virtual-time selectors.test-id input.pointer input.wheel input.keyboard input.text tree.inspect surface.resize".split(
    " ",
  );
const DEV_BASE_CAPS = "pixels virtual-time selectors.test-id input.pointer tree.inspect".split(" ");

function makeSteps(prefix = "step") {
  let n = 0;
  const id = () => `${prefix}-${++n}`;
  return {
    click: (testId, surface = "main") => ({
      id: id(),
      op: "pointer.click",
      target: { surface, testId },
      button: "primary",
    }),
    clickAt: (pos, surface = "main") => ({
      id: id(),
      op: "pointer.click",
      surface,
      position: pos,
      button: "primary",
    }),
    downAt: (pos, surface = "main") => ({
      id: id(),
      op: "pointer.down",
      surface,
      position: pos,
      button: "primary",
    }),
    moveAt: (pos, surface = "main") => ({ id: id(), op: "pointer.move", surface, position: pos }),
    upAt: (pos, surface = "main") => ({
      id: id(),
      op: "pointer.up",
      surface,
      position: pos,
      button: "primary",
    }),
    wheelOn: (testId, dy) => ({
      id: id(),
      op: "wheel",
      target: { surface: "main", testId },
      delta: { x: 0, y: dy, unit: "pixels" },
    }),
    key: (key, modifiers, surface = "main") => ({
      id: id(),
      op: "key.press",
      surface,
      key,
      ...(modifiers ? { modifiers } : {}),
    }),
    text: (text, surface = "main") => ({ id: id(), op: "text.commit", surface, text }),
    check: (testId, property, equals, surface = "main") => ({
      id: id(),
      op: "assert",
      target: { surface, testId },
      check: { property, equals },
    }),
    capture: (captureId, surface = "main") => ({ id: id(), op: "capture", captureId, surface }),
    advance: byMs => ({ id: id(), op: "clock.advance", byMs }),
    closeRequest: (surface = "main") => ({ id: id(), op: "surface.closeRequest", surface }),
  };
}

const readTrees = async (out, names) =>
  Object.fromEntries(await Promise.all(names.map(async n => [n, await readTree(out, n)])));

let temp;
let mdEditorBundle;
let studioFixturePath;
let studioProfilePath;

before(async () => {
  temp = await createTempWorkspace("preview-md-editor-examples-");
  mdEditorBundle = await buildExampleApp("md-editor");
  studioProfilePath = path.join(temp.dir, "md-editor-profile.json");
  const baseProfile = JSON.parse(await readFile(functionalProfile, "utf8"));
  await writeJson(studioProfilePath, {
    ...baseProfile,
    fonts: {
      ...baseProfile.fonts,
      manifest: path.relative(temp.dir, path.join(workspaceRoot, "preview/fonts/fonts.json")),
    },
    limits: { ...baseProfile.limits, maxOutputBytes: 128 * 1024 * 1024 },
  });
  studioFixturePath = path.join(temp.dir, "md-editor-fixture.json");
  await writeJson(studioFixturePath, {
    schemaVersion: 1,
    id: "md-editor-wave1",
    services: {
      clipboard: { imageBase64: PNG_1X1_BASE64 },
      files: {
        dirs: ["/home/preview/notes"],
        files: {
          "/home/preview/notes/welcome.md": WORKSPACE_WELCOME_MD,
          "/home/preview/notes/architecture.md": WORKSPACE_ARCH_MD,
        },
        dialogs: [
          { action: "openDirectory", path: "/home/preview/notes" },
          { action: "openFile", path: "/home/preview/notes/architecture.md" },
          { action: "saveFile", path: "/home/preview/notes/exported.md" },
        ],
      },
    },
    events: [],
  });
});

after(async () => {
  await temp?.cleanup();
});

function runStudio(name, steps, overrides = {}) {
  return runScenario({
    projectDir: temp.dir,
    bundle: mdEditorBundle,
    profile: studioProfilePath,
    fixture: studioFixturePath,
    name,
    id: `md-editor-${name}`,
    width: 960,
    height: 600,
    scale: 1,
    requiredCapabilities: STUDIO_CAPS,
    steps,
    ...overrides,
  });
}

async function assertStudioMetrics(out, result) {
  const metrics = await readMetrics(out);
  assert.equal(metrics.jsMemoryLimitBytes, 256 * 1024 * 1024);
  assert.equal(metrics.jsStackLimitBytes, 2 * 1024 * 1024);
  assert.equal(result.teardown?.clean, true);
}

test(
  "Markdown Studio exercises TreeView, Textarea wheel, SplitPane modes/resize, scrollIntoView, clipboard+Toast, and UTF-16 editing",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("core");
    const { out, result } = await runStudio("editor-core-and-panes", [
      s.advance(32),
      s.check("md-editor-root", "exists", true),
      s.check("view-editor", "exists", true),
      s.check("md-source-editor", "exists", true),
      s.click("btn-open-folder"),
      s.advance(32),
      s.check("workspace-tree", "exists", true),
      s.check("tree-item-ws:welcome.md", "exists", true),
      s.check("tree-item-ws:architecture.md", "exists", true),
      s.click("tree-item-ws:welcome.md"),
      s.advance(48),
      s.capture("workspace-loaded"),
      s.wheelOn("md-source-editor", 240),
      s.advance(200),
      s.capture("after-wheel"),
      s.click("mode-preview"),
      s.advance(32),
      s.capture("mode-preview"),
      s.click("mode-editor"),
      s.advance(32),
      s.capture("mode-editor"),
      s.click("mode-split"),
      s.advance(32),
      s.capture("mode-split"),
      s.click(`tree-item-heading-${DEEP_HEADING_LINE}`),
      s.advance(120),
      s.capture("after-outline-scroll"),
      s.click("tree-item-heading-0"),
      s.advance(120),
      s.click("btn-paste-image"),
      s.advance(32),
      s.check("pasted-image-card", "exists", true),
      s.check("pasted-image-el", "exists", true),
      s.click("btn-clear-pasted-img"),
      s.advance(24),
      s.check("pasted-image-card", "exists", false),
      s.click("copy-code-2"),
      s.advance(32),
      s.check("studio-toast-region", "exists", true),
      s.click("md-source-editor"),
      s.advance(20),
      s.key({ character: "a" }, ["Control"]),
      s.text("你好🚀世界"),
      s.advance(20),
      s.key({ character: "a" }, ["Control"]),
      s.click("fmt-bold"),
      s.advance(24),
      s.check("save-state-badge", "text", "Unsaved *"),
      s.check("window-title-readout", "text", "welcome.md * — Markdown Studio"),
      s.check("selection-readout", "text", "sel 2:8"),
      s.click("split-handle-sidebar"),
      s.advance(16),
      s.key("ArrowRight"),
      s.key("ArrowRight"),
      s.advance(24),
      s.capture("after-split-resize"),
    ]);

    const t = await readTrees(
      out,
      "workspace-loaded after-wheel mode-split mode-preview mode-editor after-outline-scroll after-split-resize".split(
        " ",
      ),
    );
    const beforeScroll = getNode(t["workspace-loaded"], "md-source-editor").scrollMetrics;
    const afterScroll = getNode(t["after-wheel"], "md-source-editor").scrollMetrics;
    assert.ok(beforeScroll && afterScroll && afterScroll.offsetY > beforeScroll.offsetY);

    const wOf = (cap, id) => getNode(t[cap], id).boundsLogical.width;
    const [splitEdW, splitPrW] = [
      wOf("mode-split", "studio-editor-panel"),
      wOf("mode-split", "studio-preview-panel"),
    ];
    assert.ok(splitEdW > 200 && splitPrW > 200);
    assert.ok(
      wOf("mode-preview", "studio-editor-panel") <= 1 &&
        wOf("mode-preview", "studio-preview-panel") > splitPrW + 150,
    );
    assert.ok(
      wOf("mode-editor", "studio-preview-panel") <= 1 &&
        wOf("mode-editor", "studio-editor-panel") > splitEdW + 150,
    );

    const scrolled = t["after-outline-scroll"];
    const scrollText = getNode(scrolled, "preview-scroll-readout").text ?? "";
    const matchY = scrollText.match(/scrollY=(\d+)/);
    assert.ok(
      matchY && Number(matchY[1]) > 40,
      `outline scrollIntoView: "${scrollText}" (status="${getNode(scrolled, "status-msg").text ?? ""}", heading=${JSON.stringify(getNode(scrolled, `preview-heading-${DEEP_HEADING_LINE}`).boundsLogical)})`,
    );
    assert.ok(
      wOf("after-split-resize", "studio-sidebar-panel") >
        wOf("workspace-loaded", "studio-sidebar-panel") + 20,
    );
    await assertStudioMetrics(out, result);
  },
);

test(
  "Markdown Studio exercises router + useBeforeLeave guard, SQLite FTS5 + Settings, aux WindowSurface, and close veto",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("nav");
    const { out, result } = await runStudio("router-fts-window", [
      s.advance(32),
      s.click("btn-open-folder"),
      s.advance(32),
      s.click("tree-item-ws:welcome.md"),
      s.advance(24),
      s.click("ins-h2"),
      s.advance(24),
      s.check("save-state-badge", "text", "Unsaved *"),
      s.click("nav-search"),
      s.advance(24),
      s.check("route-readout", "text", "/editor"),
      s.check("nav-guard-banner", "exists", true),
      s.click("btn-guard-save-leave"),
      s.advance(32),
      s.check("route-readout", "text", "/search"),
      s.check("view-search", "exists", true),
      s.click("fts-search-input"),
      s.text("WaylandPipeline"),
      s.advance(32),
      s.check("fts-hit-0", "exists", true),
      s.capture("fts-results"),
      s.click("fts-open-0"),
      s.advance(32),
      s.check("route-readout", "text", "/editor"),
      s.check("window-title-readout", "text", "architecture.md — Markdown Studio"),
      s.click("nav-back"),
      s.advance(24),
      s.check("route-readout", "text", "/search"),
      s.click("nav-forward"),
      s.advance(24),
      s.check("route-readout", "text", "/editor"),
      s.click("nav-settings"),
      s.advance(32),
      s.check("view-settings", "exists", true),
      s.check("bookmark-row-0", "exists", true),
      s.click("settings-preset-select"),
      s.advance(24),
      s.key("ArrowDown"),
      s.key("Enter"),
      s.advance(24),
      s.click("btn-about-window"),
      s.advance(32),
      s.check("aux-about-root", "exists", true, "about-prefs"),
      s.check("aux-theme-readout", "text", "Active Theme: ocean / dark", "about-prefs"),
      s.click("aux-dark-switch", "about-prefs"),
      s.advance(24),
      s.check("aux-theme-readout", "text", "Active Theme: ocean / light", "about-prefs"),
      s.click("aux-close-btn", "about-prefs"),
      s.advance(24),
      s.click("nav-editor"),
      s.advance(32),
      s.click("ins-task"),
      s.advance(24),
      s.check("save-state-badge", "text", "Unsaved *"),
      s.closeRequest("main"),
      s.advance(24),
      s.check("unsaved-close-dialog", "exists", true),
      s.click("btn-close-discard"),
    ]);

    const tFts = await readTree(out, "fts-results");
    assert.ok(
      tFts.nodes.some(n => typeof n.text === "string" && n.text.includes("architecture.md")),
    );
    await assertStudioMetrics(out, result);
  },
);

test(
  "Markdown Studio 2x HiDPI SVG pipeline diagram renders at exact 640x150 CSS / 1280x300 device extent",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("diag");
    const { out, result } = await runStudio(
      "diagram-hidpi",
      [
        s.advance(32),
        s.click("mode-preview"),
        s.advance(48),
        s.check("pipeline-diagram-el", "exists", true),
        s.capture("diagram-2x"),
      ],
      { width: 1120, height: 700, scale: 2 },
    );
    const [tree, png] = await Promise.all([
      readTree(out, "diagram-2x"),
      readPng(path.join(out, "captures/diagram-2x.png")),
    ]);
    const diagram = getNode(tree, "pipeline-diagram-el");
    assert.deepEqual(
      [
        diagram.boundsLogical.width,
        diagram.boundsLogical.height,
        diagram.boundsDevice.width,
        diagram.boundsDevice.height,
      ],
      [640, 150, 1280, 300],
    );
    const dot = pixelAt(
      png,
      Math.round(diagram.boundsDevice.x) + 84,
      Math.round(diagram.boundsDevice.y) + 104,
    );
    assert.ok(dot[2] > 200 && dot[0] < 90, `2x SVG dot: ${dot}`);
    await assertStudioMetrics(out, result);
  },
);

test(
  "Markdown Studio Mermaid fences redraw native geometry/labels and support drag/double-click copy",
  { timeout: 60000 },
  async () => {
    const runFlowchart = (name, steps) => {
      const f = makeSteps("init");
      return runStudio(name, [f.advance(32), f.click("doc-flowchart"), f.advance(300), ...steps], {
        width: 1320,
        height: 820,
        scale: 2,
      });
    };
    const sm = makeSteps("mmd");
    const replace = src => [
      sm.click("md-source-editor"),
      sm.key({ character: "a" }, ["Control"]),
      sm.text(src),
      sm.advance(300),
    ];
    const native = await runFlowchart("mermaid-native", [
      sm.check("mermaid-vector-1", "exists", true),
      sm.capture("flowchart"),
      ...replace("```mermaid\nflowchart LR\nA[输入] -->|保存| B[完成]\n```"),
      sm.check("mermaid-vector-0", "exists", true),
      sm.capture("edited"),
      ...replace("```mermaid\nsequenceDiagram\nAlice->>Bob: Hello\n```"),
      sm.check("mermaid-vector-0", "exists", false),
      sm.check("mermaid-fallback-0", "exists", true),
    ]);
    const t = await readTrees(native.out, ["flowchart", "edited"]);
    assert.match(getNode(t.flowchart, "mermaid-diagram-1").text, /收到请求/);
    const afterNode = getNode(t.edited, "mermaid-diagram-0");
    assert.match(afterNode.text, /保存/);
    assert.doesNotMatch(afterNode.text, /收到请求/);
    assert.ok(afterNode.boundsLogical.width > afterNode.boundsLogical.height);

    // Reuse flowchart label geometry from mermaid-native to verify all 4 copy gestures in one host run.
    const sc = makeSteps("copy");
    const copyCases = [
      ["drag-node", "收到请求", 0.5, "请求"],
      ["drag-edge", "需要复查", 0, "需要复查"],
      ["double-node", "收到请求", 0.5, "收到请求"],
      ["double-edge", "需要复查", 0.5, "需要复查"],
    ];
    const copySteps = [];
    for (let i = 0; i < copyCases.length; i += 1) {
      const [name, label, fraction, expected] = copyCases[i];
      const { boundsLogical: b } = t.flowchart.nodes.find(
        n => n.kind === "element" && n.text === label,
      );
      const y = b.y + b.height / 2;
      const from = { x: b.x + b.width * fraction + 1, y };
      const to = { x: b.x + b.width - 1, y };
      const gesture = name.startsWith("double")
        ? [sc.clickAt(from), sc.advance(80), sc.clickAt(from)]
        : [sc.downAt(from), sc.moveAt(to), sc.upAt(to)];
      copySteps.push(
        sc.click("md-source-editor"),
        ...gesture,
        sc.key({ character: "c" }, ["Control"]),
        // Paste into doc-guide so doc-flowchart remains unmodified for subsequent gestures.
        sc.click("doc-guide"),
        sc.advance(32),
        sc.click("md-source-editor"),
        sc.key({ character: "a" }, ["Control"]),
        sc.key({ character: "v" }, ["Control"]),
        sc.advance(32),
        sc.check("md-source-editor", "value", expected),
      );
      if (i + 1 < copyCases.length) copySteps.push(sc.click("doc-flowchart"), sc.advance(300));
    }
    await runFlowchart("mermaid-copy", copySteps);
  },
);

async function runDevGate(
  name,
  { width, height, fixture = emptyFixture, caps = DEV_BASE_CAPS, steps },
) {
  const bundle = await buildExampleApp(name, { development: true });
  const { result } = await runScenario({
    projectDir: temp.dir,
    bundle,
    profile: functionalProfile,
    fixture,
    name: `${name}-dev`,
    id: `examples-dev-${name}`,
    width,
    height,
    scale: 1,
    forbidJsDiagnostics: true,
    requiredCapabilities: caps,
    steps,
  });
  assert.equal(result.teardown?.clean, true);
}

test(
  "md-editor runs in development: true without reactive diagnostics",
  { timeout: 60000 },
  async () => {
    const s = makeSteps("dev-md");
    await runDevGate("md-editor", {
      width: 960,
      height: 600,
      caps: [...DEV_BASE_CAPS, "surface.multiple"],
      steps: [
        s.advance(40),
        s.check("md-editor-root", "exists", true),
        s.check("view-editor", "exists", true),
        s.click("nav-search"),
        s.advance(40),
        s.check("view-search", "exists", true),
        s.click("nav-settings"),
        s.advance(40),
        s.check("view-settings", "exists", true),
        s.check("settings-font-slider", "exists", true),
        s.click("btn-about-window"),
        s.advance(40),
        s.check("aux-about-root", "exists", true, "about-prefs"),
        s.click("aux-close-btn", "about-prefs"),
        s.advance(32),
        s.click("nav-editor"),
        s.advance(40),
        s.check("view-editor", "exists", true),
      ],
    });
  },
);

test(
  "motion-lab and workspace run in development: true without reactive diagnostics",
  { timeout: 60000 },
  async () => {
    const sl = makeSteps("dev-lab");
    await runDevGate("motion-lab", {
      width: 960,
      height: 600,
      steps: [
        sl.advance(40),
        sl.check("motion-lab-root", "exists", true),
        sl.check("motion-arena-stage", "exists", true),
        sl.click("lab-tab-paint"),
        sl.advance(40),
        sl.click("lab-tab-stress"),
        sl.advance(40),
        sl.check("stress-scroll", "exists", true),
        sl.click("lab-tab-arena"),
        sl.advance(40),
        sl.check("motion-arena-stage", "exists", true),
      ],
    });
    const sw = makeSteps("dev-ws");
    await runDevGate("workspace", {
      width: 1040,
      height: 640,
      steps: [
        sw.advance(40),
        sw.check("workspace-root", "exists", true),
        sw.click("ws-tab-kanban"),
        sw.advance(40),
        sw.click("ws-tab-assets"),
        sw.advance(40),
        sw.click("ws-tab-notes"),
        sw.advance(40),
        sw.check("workspace-root", "exists", true),
      ],
    });
  },
);

test(
  "sysmon runs in development: true without reactive diagnostics",
  { timeout: 60000 },
  async () => {
    const buffered = (program, args, stdout) => ({
      program,
      args,
      mode: "buffered",
      events: [{ atMs: 2, kind: "output", status: 0, stdout, stderr: "" }],
    });
    const sysmonFixture = path.join(temp.dir, "sysmon-dev-fixture.json");
    await writeJson(sysmonFixture, {
      schemaVersion: 1,
      id: "sysmon-dev-fixture",
      services: {
        commands: [
          buffered("/usr/bin/uname", ["-srm"], "Linux 6.12.0 x86_64\n"),
          buffered(
            "/usr/bin/free",
            ["-m"],
            "              total        used        free      shared  buff/cache   available\nMem:          32000        8000       16000         200        8000       23000\nSwap:          8000           0        8000\n",
          ),
          buffered(
            "/usr/bin/ps",
            ["-eo", "pid,pcpu,pmem,rss,stat,comm", "--sort=-pcpu"],
            "  PID %CPU %MEM   RSS STAT COMMAND\n    1  1.2  0.1 12000 Ss   systemd\n",
          ),
          buffered(
            "/usr/bin/df",
            ["-h", "--output=target,pcent,used,size", "-x", "tmpfs", "-x", "devtmpfs"],
            "Mounted on Use%  Used  Size\n/           42%  100G  240G\n",
          ),
          {
            program: "/usr/bin/vmstat",
            args: ["1"],
            mode: "streaming",
            events: [
              {
                atMs: 10,
                kind: "stdout",
                text: " 1  0      0 16000000 200000 8000000    0    0     0     0 1200 2400  8  3 88  1  0",
              },
            ],
          },
        ],
        control: {},
      },
      events: [],
    });
    const ss = makeSteps("dev-sys");
    await runDevGate("sysmon", {
      width: 1000,
      height: 640,
      fixture: sysmonFixture,
      caps: [...DEV_BASE_CAPS, "services.fixtures"],
      steps: [
        ss.advance(60),
        ss.check("sysmon-root", "exists", true),
        ss.click("sysmon-tab-processes"),
        ss.advance(40),
        ss.check("sysmon-proc-scroll", "exists", true),
        ss.click("sysmon-tab-storage"),
        ss.advance(40),
        ss.click("sysmon-tab-overview"),
        ss.advance(40),
        ss.check("sysmon-root", "exists", true),
      ],
    });
  },
);

import assert from "node:assert/strict";
import { test } from "node:test";
import {
  flowchartLabels,
  layoutFlowchart,
  parseFlowchart,
} from "../../apps/examples/md-editor/src/flowchart.ts";

const longLabel = "原生文字排版不会裁切长中文流程图标签".repeat(8);

test("parses a labeled decision with two branches, a join, and a cycle", () => {
  const chart = parseFlowchart(`flowchart TD
    %% A comment does not add nodes
    A([Start]) --> Q{Ready?}
    Q -->|"是; 继续 | 确认"| B["${longLabel}"]
    Q -- "稍后 --> 重试" --> C(Wait)
    B & C --> Z((Done)); Z -->|Retry| Q
    C
  `);

  assert.equal(chart.direction, "TB");
  assert.deepEqual(
    chart.nodes.map(({ id, shape, label }) => [id, shape, label]),
    [
      ["A", "stadium", "Start"],
      ["Q", "diamond", "Ready?"],
      ["B", "rectangle", longLabel],
      ["C", "rounded", "Wait"],
      ["Z", "circle", "Done"],
    ],
  );
  assert.deepEqual(
    chart.edges.map(({ from, to, label }) => [chart.nodes[from].id, chart.nodes[to].id, label]),
    [
      ["A", "Q", undefined],
      ["Q", "B", "是; 继续 | 确认"],
      ["Q", "C", "稍后 --> 重试"],
      ["B", "Z", undefined],
      ["C", "Z", undefined],
      ["Z", "Q", "Retry"],
    ],
  );
});

test("supports horizontal graphs, relabeling, parallel arrows, and self loops", () => {
  const chart = parseFlowchart(`graph LR; A-->B[Old]-->B[New]; A -->|again| B; A[Fits]`);
  assert.equal(chart.direction, "LR");
  assert.deepEqual(
    chart.nodes.map(({ label }) => label),
    ["Fits", "New"],
  );
  assert.deepEqual(
    chart.edges.map(({ from, to }) => [from, to]),
    [
      [0, 1],
      [1, 1],
      [0, 1],
    ],
  );
});

test("rejects unsupported Mermaid rather than rendering partial diagrams", () => {
  for (const source of [
    "sequenceDiagram\nA->>B: Ping",
    "flowchart RL\nA --> B",
    "flowchart LR\nA&B --> C",
    "%%{init: {}}%%\nflowchart LR\nA --> B",
    "flowchart LR\nA --> B\nsubgraph Cluster\nC\nend",
    "flowchart LR\nA --> B\nclick A call callback()",
    "flowchart LR\nA --> B\nstyle B fill:red",
    "flowchart LR\nA --> B:::accent",
    "flowchart LR\nA --> B@[shape: card]",
    'flowchart LR\nA["<img src=https://example.com/file>"]',
    'flowchart LR\nA["`**bold**`"]',
    'flowchart LR\nA["fa:fa-github Check"]',
    "flowchart LR\nA[[Subroutine]]",
    "flowchart LR\nA[(Cylinder)]",
    "flowchart LR\nA --> B -.-> C",
    "flowchart LR\nA -- text --- B --> C",
    "flowchart LR\nA -->",
  ]) {
    assert.throws(() => parseFlowchart(source), /Flowchart/, source);
  }
});

test("lays out native labels and routes parallel arrows, loops, and cycles without SVG text", () => {
  const chart = parseFlowchart(`flowchart LR
    A{"${longLabel}"} -->|"是; 继续 | 确认"| B((Done))
    A -->|"x < 2 & y > 0"| B
    B -->|Again| B
    B -->|Back| A
  `);
  const measured = flowchartLabels(chart)
    .map(label => ({
      ...label,
      width: label.text === longLabel ? 220 : 72,
      height: label.text === longLabel ? 100 : 18,
    }))
    .reverse();
  const scene = layoutFlowchart(chart, measured, false);
  const { svg, labels, width, height } = scene;
  assert.match(svg, new RegExp(`viewBox="0 0 ${width} ${height}"`));
  assert.match(svg, /<circle\b/);
  assert.equal([...svg.matchAll(/<path\b[^>]+fill="none"/g)].length, 4);
  assert.doesNotMatch(svg, /<text\b|NaN|Infinity|原生文字|确认|x &lt; 2|x < 2|Again|Back/);
  assert.deepEqual(
    labels.map(({ text, edge }) => [text, edge]),
    [
      [longLabel, undefined],
      ["Done", undefined],
      ["是; 继续 | 确认", 0],
      ["x < 2 & y > 0", 1],
      ["Again", 2],
      ["Back", 3],
    ],
  );
  for (const label of labels) {
    assert.ok(label.left > 0 && label.left + label.width < width, label.key);
    assert.ok(label.top > 0 && label.top + label.height < height, label.key);
  }
  assert.equal(labels[0].width, 220);
  assert.equal(labels[0].height, 100);
  assert.notDeepEqual(
    [labels[2].left, labels[2].top],
    [labels[3].left, labels[3].top],
    "parallel arrows need separate label positions",
  );

  const dark = layoutFlowchart(chart, measured, true);
  assert.notEqual(dark.svg, svg);
  assert.deepEqual(dark.labels, labels);
});

test("spaces nodes around measured label boxes along the requested direction", () => {
  for (const direction of ["LR", "TB"]) {
    const chart = parseFlowchart(`flowchart ${direction}; A[Long label] -->|go| B`);
    const labels = flowchartLabels(chart);
    const narrow = layoutFlowchart(
      chart,
      labels.map(label => ({ ...label, width: 60, height: 20 })),
      false,
    );
    const wide = layoutFlowchart(
      chart,
      labels.map((label, i) => ({ ...label, width: i === 0 ? 220 : 60, height: 20 })),
      false,
    );
    const [start, end, edge] = wide.labels;
    if (direction === "LR") {
      assert.ok(start.left + start.width < edge.left && edge.left + edge.width < end.left);
    } else {
      assert.ok(start.top + start.height < edge.top && edge.top + edge.height < end.top);
    }
    assert.ok(wide.width > narrow.width);
  }
});

test("bounds source, text, nodes, and group expansion before native rendering", () => {
  for (const [source, reason] of [
    [`flowchart LR\nA\n%%${" ".repeat(16_384)}`, /source/],
    [`flowchart LR\nA[${"界".repeat(257)}]`, /label/],
    [`flowchart LR\n${Array.from({ length: 49 }, (_, i) => `N${i}`).join("\n")}`, /nodes/],
    [
      `flowchart LR\n${Array.from({ length: 10 }, (_, i) => `A${i}`).join(" & ")} --> ${Array.from({ length: 10 }, (_, i) => `B${i}`).join(" & ")}`,
      /edges/,
    ],
    [
      `flowchart LR\nA & B & C & D & E & F & G -->|${"界".repeat(200)}| H & I & J & K & L & M & N`,
      /total label text/,
    ],
  ]) {
    assert.throws(() => parseFlowchart(source), reason);
  }
});

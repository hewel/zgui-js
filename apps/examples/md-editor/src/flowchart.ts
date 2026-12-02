import dagre, { type GraphOpts, type Point } from "@pintora/dagre";
import { Graph } from "@pintora/graphlib";
import type { Flowchart, Shape } from "./flowchart-parser.js";

export { parseFlowchart, type Flowchart } from "./flowchart-parser.js";

type Extent = { width: number; height: number };
export type FlowchartLabel = { key: string; text: string; edge?: number };
export type MeasuredFlowchartLabel = FlowchartLabel & Extent;
export type PlacedFlowchartLabel = MeasuredFlowchartLabel & { left: number; top: number };
export type FlowchartLayout = Extent & { svg: string; labels: PlacedFlowchartLabel[] };
type Box = Point & Extent;
type LayoutNode = Extent & Partial<Point>;
type LayoutEdge = Partial<Extent & Point> & { labelpos?: "c"; points?: Point[] };

const nodeKey = (index: number) => `node-${index}`;
const edgeKey = (index: number) => `edge-${index}`;

const MARGIN = 20;
const EDGE_LABEL_PADDING_X = 7;
const EDGE_LABEL_PADDING_Y = 3;
const PALETTES = {
  light: {
    node: "#e7f0fc",
    border: "#5d7ea9",
    decision: "#fff2ce",
    decisionBorder: "#946c27",
    arrow: "#536a89",
    label: "#eff4fb",
  },
  dark: {
    node: "#253751",
    border: "#759ac7",
    decision: "#44371e",
    decisionBorder: "#ddbb73",
    arrow: "#a1b7d7",
    label: "#202e42",
  },
};
type Palette = (typeof PALETTES)["light" | "dark"];

export function flowchartLabels(chart: Flowchart): FlowchartLabel[] {
  const labels = chart.nodes.map<FlowchartLabel>(({ label: text }, i) => ({
    key: nodeKey(i),
    text,
  }));
  chart.edges.forEach(({ label: text }, i) => {
    if (text !== undefined) labels.push({ key: edgeKey(i), text, edge: i });
  });
  return labels;
}

function num(value: number): number {
  return Math.round(value * 100) / 100;
}

function nodeSize(shape: Shape, label: Extent): Extent {
  const width = Math.max(56, label.width + 28);
  const height = Math.max(38, label.height + 18);
  if (shape === "diamond") return { width: width * 2, height: height * 2 };
  if (shape === "stadium") return { width: width + height, height };
  if (shape === "circle") {
    const diameter = Math.hypot(width, height);
    return { width: diameter, height: diameter };
  }
  return { width, height };
}

function radius(shape: Shape, height: number): number {
  if (shape === "rectangle") return 0;
  if (shape === "rounded") return 10;
  return height / 2;
}

// Dagre clips to bounding rectangles. Project along the same segment to the actual shape.
function port(box: Box, shape: Shape, toward: Point): Point {
  const dx = toward.x - box.x;
  const dy = toward.y - box.y;
  if (!dx && !dy) throw new Error("Flowchart route has no approach to a node");
  const x = Math.abs(dx);
  const y = Math.abs(dy);
  const hw = box.width / 2;
  const hh = box.height / 2;
  let t: number;
  if (shape === "diamond") t = 1 / (x / hw + y / hh);
  else if (shape === "circle") t = hw / Math.hypot(dx, dy);
  else {
    t = Math.min(hw / x, hh / y);
    const r = radius(shape, box.height);
    if (r && x * t > hw - r && y * t > hh - r) {
      // This ray crosses the rounded corner rather than a straight side.
      let low = 0;
      for (let i = 0; i < 16; i++) {
        const mid = (low + t) / 2;
        if (Math.hypot(Math.max(0, x * mid - hw + r), Math.max(0, y * mid - hh + r)) > r) t = mid;
        else low = mid;
      }
    }
  }
  return { x: box.x + dx * t, y: box.y + dy * t };
}

function nodeSvg(box: Box, shape: Shape, palette: Palette): string {
  const { width, height, x, y } = box;
  let geometry: string;
  if (shape === "diamond") {
    geometry = `path d="M${num(x)} ${num(y - height / 2)} L${num(x + width / 2)} ${num(y)} L${num(x)} ${num(y + height / 2)} L${num(x - width / 2)} ${num(y)}Z"`;
  } else if (shape === "circle") {
    geometry = `circle cx="${num(x)}" cy="${num(y)}" r="${num(width / 2)}"`;
  } else {
    geometry = `rect x="${num(x - width / 2)}" y="${num(y - height / 2)}" width="${num(width)}" height="${num(height)}" rx="${num(radius(shape, height))}"`;
  }
  const [fill, stroke] =
    shape === "diamond"
      ? [palette.decision, palette.decisionBorder]
      : [palette.node, palette.border];
  return `<${geometry} fill="${fill}" stroke="${stroke}" stroke-width="1.5"/>`;
}

function arrowSvg(points: Point[], color: string): string {
  const tip = points[points.length - 1]!;
  const approach = points[points.length - 2]!;
  const length = Math.hypot(tip.x - approach.x, tip.y - approach.y);
  if (!length) throw new Error("Flowchart route has no arrow direction");
  const dx = (tip.x - approach.x) / length;
  const dy = (tip.y - approach.y) / length;
  const bx = tip.x - dx * 9;
  const by = tip.y - dy * 9;
  const path = points.map(({ x, y }, i) => `${i ? "L" : "M"}${num(x)} ${num(y)}`).join(" ");
  return (
    `<path d="${path}" fill="none" stroke="${color}" stroke-width="1.6"/>` +
    `<path d="M${num(tip.x)} ${num(tip.y)} L${num(bx - dy * 4)} ${num(by + dx * 4)} L${num(bx + dy * 4)} ${num(by - dx * 4)}Z" fill="${color}"/>`
  );
}

export function layoutFlowchart(
  chart: Flowchart,
  measured: readonly MeasuredFlowchartLabel[],
  dark: boolean,
): FlowchartLayout {
  const palette = dark ? PALETTES.dark : PALETTES.light;
  const measurements = new Map<string, MeasuredFlowchartLabel>();
  for (const label of measured) measurements.set(label.key, label);
  function getLabel(key: string): MeasuredFlowchartLabel {
    const label = measurements.get(key);
    if (!label) throw new Error(`Missing flowchart label measurement: ${key}`);
    return label;
  }

  const graph = new Graph<LayoutNode, LayoutEdge, GraphOpts>({ multigraph: true }).setGraph({
    rankdir: chart.direction,
    ranksep: 54,
    nodesep: 30,
    edgesep: 18,
    ranker: "tight-tree",
    acyclicer: "greedy",
  });
  chart.nodes.forEach((node, i) => {
    const key = nodeKey(i);
    graph.setNode(key, nodeSize(node.shape, getLabel(key)));
  });
  chart.edges.forEach(({ from, to, label }, i) => {
    const key = edgeKey(i);
    const size = label === undefined ? undefined : getLabel(key);
    graph.setEdge(
      nodeKey(from),
      nodeKey(to),
      size
        ? {
            width: size.width + EDGE_LABEL_PADDING_X * 2,
            height: size.height + EDGE_LABEL_PADDING_Y * 2,
            labelpos: "c",
          }
        : {},
      key,
    );
  });
  dagre.layout(graph);

  let left = Infinity;
  let top = Infinity;
  let right = -Infinity;
  let bottom = -Infinity;
  function include({ x, y }: Point, w = 0, h = 0) {
    if (!Number.isFinite(x) || !Number.isFinite(y)) throw new Error("Invalid flowchart geometry");
    left = Math.min(left, x - w / 2);
    top = Math.min(top, y - h / 2);
    right = Math.max(right, x + w / 2);
    bottom = Math.max(bottom, y + h / 2);
  }

  const labels: PlacedFlowchartLabel[] = [];
  function placeLabel(label: MeasuredFlowchartLabel, { x, y }: Point) {
    labels.push({ ...label, left: x - label.width / 2, top: y - label.height / 2 });
  }

  const boxes = chart.nodes.map((_, i): Box => {
    const key = nodeKey(i);
    const { x, y, width, height } = graph.node(key)!;
    const box = { x: x ?? NaN, y: y ?? NaN, width, height };
    include(box, width, height);
    placeLabel(getLabel(key), box);
    return box;
  });
  const routes = chart.edges.map(({ from, to, label }, i) => {
    const key = edgeKey(i);
    const { points, x, y } = graph.edge({ v: nodeKey(from), w: nodeKey(to), name: key })!;
    if (!points || points.length < 2) throw new Error("Flowchart route was not laid out");
    const start = port(boxes[from]!, chart.nodes[from]!.shape, points[1]!);
    const end = port(boxes[to]!, chart.nodes[to]!.shape, points[points.length - 2]!);
    points[0] = start;
    points[points.length - 1] = end;
    for (const point of points) include(point);
    if (label !== undefined) {
      const size = getLabel(key);
      const center = { x: x ?? NaN, y: y ?? NaN };
      include(
        center,
        size.width + EDGE_LABEL_PADDING_X * 2,
        size.height + EDGE_LABEL_PADDING_Y * 2,
      );
      placeLabel(size, center);
    }
    return points;
  });

  const width = Math.ceil(right - left + 2 * MARGIN);
  const height = Math.ceil(bottom - top + 2 * MARGIN);
  const translateX = MARGIN - left;
  const translateY = MARGIN - top;
  const parts = [
    `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}">`,
    `<g transform="translate(${num(translateX)} ${num(translateY)})" stroke-linejoin="round" stroke-linecap="round">`,
  ];
  for (const route of routes) parts.push(arrowSvg(route, palette.arrow));
  boxes.forEach((box, i) => parts.push(nodeSvg(box, chart.nodes[i]!.shape, palette)));
  for (const label of labels) {
    if (label.edge !== undefined) {
      const width = label.width + EDGE_LABEL_PADDING_X * 2;
      const height = label.height + EDGE_LABEL_PADDING_Y * 2;
      parts.push(
        `<rect x="${num(label.left - EDGE_LABEL_PADDING_X)}" y="${num(label.top - EDGE_LABEL_PADDING_Y)}" width="${num(width)}" height="${num(height)}" rx="5" fill="${palette.label}"/>`,
      );
    }
    label.left += translateX;
    label.top += translateY;
  }
  parts.push("</g></svg>");
  return {
    width,
    height,
    svg: parts.join(""),
    labels,
  };
}

#!/usr/bin/env bun
import { existsSync } from "node:fs";
import { mkdir, rm, unlink, writeFile } from "node:fs/promises";
import net from "node:net";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(fileURLToPath(new URL("..", import.meta.url)));

type ThemeName = "dark" | "light";

interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

interface LayoutMetrics {
  borderBox: Rect;
  contentBox: Rect;
  visible: boolean;
}

interface StaticNode {
  key: string;
  tag: "box" | "row" | "column" | "stack" | "text" | "vector";
  classes?: string[];
  style?: Array<[string, string]>;
  text?: string;
  svg?: string;
  children?: StaticNode[];
}

interface RpcResponse {
  requestId: string;
  ok: boolean;
  result?: Record<string, unknown>;
  error?: { code: string; message: string };
}

interface PrepareResult {
  layoutId: string;
  logicalWidth: number;
  logicalHeight: number;
  nodes: Record<string, LayoutMetrics>;
}

interface RasterResult {
  pixelWidth: number;
  pixelHeight: number;
  pngBase64?: string;
}

interface ZinePalette {
  paper: string;
  surface: string;
  ink: string;
  inkMuted: string;
  hiYellow: string;
  hiPink: string;
  hiTeal: string;
  hiInk: string;
  noteTeal: string;
  notePink: string;
  tapeBg: string;
  tapeInk: string;
  noteRule: string;
  halftone: string;
  streakTeal: string;
  streakYellow: string;
}

const CANVAS_WIDTH = 1040;

const PALETTES: Record<ThemeName, ZinePalette> = {
  light: {
    paper: "#fff8e8",
    surface: "#fffdf7",
    ink: "#151412",
    inkMuted: "#3d382f",
    hiYellow: "#ffe84d",
    hiPink: "#ff85bd",
    hiTeal: "#55d6c9",
    hiInk: "#151412",
    noteTeal: "#0b6b63",
    notePink: "#9f1f58",
    tapeBg: "#151412",
    tapeInk: "#fff8e8",
    noteRule: "rgba(21, 20, 18, 0.10)",
    halftone: "rgba(21, 20, 18, 0.28)",
    streakTeal: "rgba(85, 214, 201, 0.24)",
    streakYellow: "rgba(255, 232, 77, 0.58)",
  },
  dark: {
    paper: "#191816",
    surface: "#22201d",
    ink: "#f4efe4",
    inkMuted: "#cec7b8",
    hiYellow: "#f5d547",
    hiPink: "#ff8ac0",
    hiTeal: "#55d6c9",
    hiInk: "#161513",
    noteTeal: "#5eead4",
    notePink: "#ff8ec4",
    tapeBg: "#f4efe4",
    tapeInk: "#191816",
    noteRule: "rgba(244, 239, 228, 0.10)",
    halftone: "rgba(244, 239, 228, 0.24)",
    streakTeal: "rgba(85, 214, 201, 0.13)",
    streakYellow: "rgba(245, 213, 71, 0.16)",
  },
};

function hashNoise(seed: number): number {
  const s = Math.sin(seed * 127.1 + 311.7) * 43758.5453123;
  return (s - Math.floor(s)) * 2 - 1;
}

function sketchLine(
  x1: number,
  y1: number,
  x2: number,
  y2: number,
  seed: number,
  amp = 1.4,
): string {
  const dist = Math.hypot(x2 - x1, y2 - y1);
  const steps = Math.max(3, Math.round(dist / 32));
  const dx = x2 - x1;
  const dy = y2 - y1;
  const nx = dist > 0 ? -dy / dist : 0;
  const ny = dist > 0 ? dx / dist : 0;
  const pts: Array<[number, number]> = [];
  for (let i = 0; i <= steps; i++) {
    const t = i / steps;
    const edgeFade = i === 0 || i === steps ? 0.25 : 1;
    const jitter = hashNoise(seed + i * 7.3) * amp * edgeFade;
    pts.push([x1 + dx * t + nx * jitter, y1 + dy * t + ny * jitter]);
  }
  const first = pts[0];
  if (!first) return "";
  let d = `M${first[0].toFixed(1)} ${first[1].toFixed(1)}`;
  for (let i = 1; i < pts.length; i++) {
    const prev = pts[i - 1];
    const curr = pts[i];
    if (!prev || !curr) continue;
    const mx = ((prev[0] + curr[0]) / 2).toFixed(1);
    const my = ((prev[1] + curr[1]) / 2).toFixed(1);
    d += ` Q${prev[0].toFixed(1)} ${prev[1].toFixed(1)} ${mx} ${my}`;
  }
  const last = pts[pts.length - 1];
  if (last) {
    d += ` L${last[0].toFixed(1)} ${last[1].toFixed(1)}`;
  }
  return d;
}

function sketchSegment(
  x1: number,
  y1: number,
  x2: number,
  y2: number,
  seed: number,
  amp: number,
): string {
  const dist = Math.hypot(x2 - x1, y2 - y1);
  const steps = Math.max(2, Math.round(dist / 38));
  const dx = x2 - x1;
  const dy = y2 - y1;
  const nx = dist > 0 ? -dy / dist : 0;
  const ny = dist > 0 ? dx / dist : 0;
  const pts: Array<[number, number]> = [];
  for (let i = 0; i <= steps; i++) {
    const t = i / steps;
    const edgeFade = i === 0 || i === steps ? 0 : 1;
    const jitter = hashNoise(seed + i * 7.3) * amp * edgeFade;
    pts.push([x1 + dx * t + nx * jitter, y1 + dy * t + ny * jitter]);
  }
  let seg = "";
  for (let i = 1; i < pts.length; i++) {
    const prev = pts[i - 1];
    const curr = pts[i];
    if (!prev || !curr) continue;
    const mx = ((prev[0] + curr[0]) / 2).toFixed(1);
    const my = ((prev[1] + curr[1]) / 2).toFixed(1);
    seg += ` Q${prev[0].toFixed(1)} ${prev[1].toFixed(1)} ${mx} ${my}`;
  }
  const last = pts[pts.length - 1];
  if (last) {
    seg += ` L${last[0].toFixed(1)} ${last[1].toFixed(1)}`;
  }
  return seg;
}

function sketchFrame(
  x: number,
  y: number,
  w: number,
  h: number,
  seed: number,
  stroke: string,
  fill: string,
  strokeWidth = 2.3,
  amp = 1.25,
  radius = 10,
): string {
  const d = framePath(x, y, w, h, seed, amp, radius);
  return `<path d="${d}" fill="${fill}" stroke="${stroke}" stroke-width="${strokeWidth}" stroke-linecap="round" stroke-linejoin="round"/>`;
}

function framePath(
  x: number,
  y: number,
  w: number,
  h: number,
  seed: number,
  amp: number,
  radius: number,
): string {
  // Single continuous hand-wobbled rounded path so fill and stroke share exact corner contours
  const r = Math.min(radius, w / 4, h / 4);
  return [
    `M${(x + r).toFixed(1)} ${y.toFixed(1)}`,
    sketchSegment(x + r, y, x + w - r, y, seed + 1, amp),
    `Q${(x + w).toFixed(1)} ${y.toFixed(1)} ${(x + w).toFixed(1)} ${(y + r).toFixed(1)}`,
    sketchSegment(x + w, y + r, x + w, y + h - r, seed + 11, amp),
    `Q${(x + w).toFixed(1)} ${(y + h).toFixed(1)} ${(x + w - r).toFixed(1)} ${(y + h).toFixed(1)}`,
    sketchSegment(x + w - r, y + h, x + r, y + h, seed + 23, amp),
    `Q${x.toFixed(1)} ${(y + h).toFixed(1)} ${x.toFixed(1)} ${(y + h - r).toFixed(1)}`,
    sketchSegment(x, y + h - r, x, y + r, seed + 37, amp),
    `Q${x.toFixed(1)} ${y.toFixed(1)} ${(x + r).toFixed(1)} ${y.toFixed(1)} Z`,
  ].join(" ");
}

function organicHighlighter(
  x: number,
  y: number,
  w: number,
  h: number,
  color: string,
  seed: number,
): string {
  // Multi-stroke felt-tip marker swipe with organic uneven chisel ends
  const bands = [
    { dy: 1.5, dh: h * 0.56, dxL: -4, dxR: 3, op: 0.96, s: seed },
    { dy: h * 0.34, dh: h * 0.62, dxL: 2, dxR: -2, op: 0.92, s: seed + 17 },
    { dy: h * 0.16, dh: h * 0.68, dxL: -1, dxR: 5, op: 0.78, s: seed + 31 },
  ];
  return bands
    .map(b => {
      const lx = x + b.dxL;
      const rx = x + w + b.dxR;
      const ty = y + b.dy;
      const by = ty + b.dh;
      const mx = (lx + rx) / 2;
      const j1 = hashNoise(b.s) * 2.2;
      const j2 = hashNoise(b.s + 7) * 2.2;
      return `<path d="M${(lx + 3).toFixed(1)} ${ty.toFixed(1)} Q${mx.toFixed(1)} ${(ty + j1).toFixed(1)} ${(rx + 1).toFixed(1)} ${(ty - 0.8).toFixed(1)} L${(rx - 3.5).toFixed(1)} ${(by + 0.6).toFixed(1)} Q${mx.toFixed(1)} ${(by + j2).toFixed(1)} ${(lx - 1.5).toFixed(1)} ${(by - 0.5).toFixed(1)} Z" fill="${color}" fill-opacity="${b.op}"/>`;
    })
    .join("");
}

function markerTapeStrip(
  x: number,
  y: number,
  w: number,
  h: number,
  color: string,
  seed: number,
): string {
  // Hand-brushed opaque black/chalk marker-tape strip behind section labels
  const j1 = hashNoise(seed) * 1.5;
  const j2 = hashNoise(seed + 9) * 1.5;
  const mx = x + w / 2;
  return `<path d="M${(x + 2).toFixed(1)} ${(y + 1).toFixed(1)} Q${mx.toFixed(1)} ${(y - 1 + j1).toFixed(1)} ${(x + w + 2).toFixed(1)} ${(y + 0.5).toFixed(1)} L${(x + w - 1.5).toFixed(1)} ${(y + h + 0.5).toFixed(1)} Q${mx.toFixed(1)} ${(y + h + 1 + j2).toFixed(1)} ${(x - 1).toFixed(1)} ${(y + h - 0.5).toFixed(1)} Z" fill="${color}"/>`;
}

function markerStreakFill(
  x: number,
  y: number,
  w: number,
  h: number,
  color: string,
  seed: number,
): string {
  // Inset diagonal marker strokes strictly inside the frame so round caps never bleed over borders
  const pad = 6;
  const ix = x + pad;
  const iy = y + pad;
  const iw = Math.max(0, w - pad * 2);
  const ih = Math.max(0, h - pad * 2);
  const parts: string[] = [];
  const step = 12;
  let i = 0;
  for (let ox = -ih; ox < iw + ih; ox += step) {
    const x1 = Math.max(0, ox);
    const y1 = Math.max(0, -ox);
    const x2 = Math.min(iw, ox + ih);
    const y2 = Math.min(ih, iw - ox);
    if (x2 > x1 + 4 && y2 > y1 + 4) {
      const j = hashNoise(seed + i * 3.1) * 0.8;
      parts.push(
        `<line x1="${(ix + x1 + j).toFixed(1)}" y1="${(iy + ih - y1).toFixed(1)}" x2="${(ix + x2 - j).toFixed(1)}" y2="${(iy + ih - y2).toFixed(1)}" stroke="${color}" stroke-width="3.4" stroke-linecap="round"/>`,
      );
      i++;
    }
  }
  return parts.join("");
}

function halftoneShadow(x: number, y: number, w: number, h: number, color: string): string {
  // ZINE DOT halftone stipple strip hugging bottom and right exterior edges
  const parts: string[] = [];
  const pitch = 7;
  // Right stipple band
  for (let row = 0; row * pitch < h + 6; row++) {
    const py = y + 8 + row * pitch;
    for (const col of [0, 1]) {
      const px = x + w + 4 + col * pitch + (row % 2 === 0 ? 0 : 3.2);
      const r = col === 0 ? 1.55 : 1.05;
      parts.push(`<circle cx="${px.toFixed(1)}" cy="${py.toFixed(1)}" r="${r}" fill="${color}"/>`);
    }
  }
  // Bottom stipple band
  for (let col = 0; col * pitch < w - 4; col++) {
    const px = x + 10 + col * pitch;
    for (const row of [0, 1]) {
      const py = y + h + 4 + row * pitch + (col % 2 === 0 ? 0 : 3.2);
      const r = row === 0 ? 1.55 : 1.05;
      parts.push(`<circle cx="${px.toFixed(1)}" cy="${py.toFixed(1)}" r="${r}" fill="${color}"/>`);
    }
  }
  return parts.join("");
}

function notebookRules(x: number, y: number, w: number, h: number, color: string): string {
  // NOTE PAPER subtle horizontal notebook lines inside the zgui-host panel
  const parts: string[] = [];
  for (let py = y + 26; py < y + h - 10; py += 22) {
    parts.push(
      `<path d="${sketchLine(x + 12, py, x + w - 12, py, py * 0.7, 0.5)}" fill="none" stroke="${color}" stroke-width="1"/>`,
    );
  }
  return parts.join("");
}

function sketchQuadArrow(
  x1: number,
  y1: number,
  cx: number,
  cy: number,
  x2: number,
  y2: number,
  color: string,
  strokeWidth = 2.5,
): string {
  const angle = Math.atan2(y2 - cy, x2 - cx);
  const headLen = 10.5;
  const a1 = angle - 2.58;
  const a2 = angle + 2.58;
  const hx1 = (x2 + Math.cos(a1) * headLen).toFixed(1);
  const hy1 = (y2 + Math.sin(a1) * headLen).toFixed(1);
  const hx2 = (x2 + Math.cos(a2) * headLen).toFixed(1);
  const hy2 = (y2 + Math.sin(a2) * headLen).toFixed(1);
  return [
    `<path d="M${x1.toFixed(1)} ${y1.toFixed(1)} Q${cx.toFixed(1)} ${cy.toFixed(1)} ${x2.toFixed(1)} ${y2.toFixed(1)}" fill="none" stroke="${color}" stroke-width="${strokeWidth}" stroke-linecap="round"/>`,
    `<path d="M${hx1} ${hy1} L${x2.toFixed(1)} ${y2.toFixed(1)} L${hx2} ${hy2}" fill="none" stroke="${color}" stroke-width="${strokeWidth}" stroke-linecap="round" stroke-linejoin="round"/>`,
  ].join("");
}

function sketchCubicArrow(
  x1: number,
  y1: number,
  cx1: number,
  cy1: number,
  cx2: number,
  cy2: number,
  x2: number,
  y2: number,
  color: string,
  strokeWidth = 2.6,
): string {
  // Align the arrowhead to the incoming curve chord near t=0.90 so it always looks symmetric
  const t = 0.88;
  const mt = 1 - t;
  const bx = mt * mt * mt * x1 + 3 * mt * mt * t * cx1 + 3 * mt * t * t * cx2 + t * t * t * x2;
  const by = mt * mt * mt * y1 + 3 * mt * mt * t * cy1 + 3 * mt * t * t * cy2 + t * t * t * y2;
  const angle = Math.atan2(y2 - by, x2 - bx);
  const headLen = 11;
  const a1 = angle - 2.58;
  const a2 = angle + 2.58;
  const hx1 = (x2 + Math.cos(a1) * headLen).toFixed(1);
  const hy1 = (y2 + Math.sin(a1) * headLen).toFixed(1);
  const hx2 = (x2 + Math.cos(a2) * headLen).toFixed(1);
  const hy2 = (y2 + Math.sin(a2) * headLen).toFixed(1);
  return [
    `<path d="M${x1.toFixed(1)} ${y1.toFixed(1)} C${cx1.toFixed(1)} ${cy1.toFixed(1)} ${cx2.toFixed(1)} ${cy2.toFixed(1)} ${x2.toFixed(1)} ${y2.toFixed(1)}" fill="none" stroke="${color}" stroke-width="${strokeWidth}" stroke-linecap="round"/>`,
    `<path d="M${hx1} ${hy1} L${x2.toFixed(1)} ${y2.toFixed(1)} L${hx2} ${hy2}" fill="none" stroke="${color}" stroke-width="${strokeWidth}" stroke-linecap="round" stroke-linejoin="round"/>`,
  ].join("");
}

function stepBadgeSvg(num: "1" | "2" | "3", fill: string, ink: string): string {
  const glyph =
    num === "1"
      ? `<path d="M11.6 9.8 L13.8 8 L13.8 18.6 M11.2 18.6 L16.4 18.6" fill="none" stroke="#151412" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>`
      : num === "2"
        ? `<path d="M10.2 10.6 C10.6 8.2 16.4 8 16.5 11 C16.6 13.7 10.4 16 10.1 18.6 L16.8 18.6" fill="none" stroke="#151412" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>`
        : `<path d="M10.4 9.6 C11.6 8.2 16.3 8.3 16.3 10.9 C16.3 12.5 14.2 13.2 12.8 13.3 C14.8 13.4 16.7 14.5 16.6 16.6 C16.5 18.9 11.8 19.5 10.2 17.7" fill="none" stroke="#151412" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>`;
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="27" height="27" viewBox="0 0 27 27">`,
    `<path d="M13.5 2.4 C19.8 2 24.8 7 24.5 13.6 C24.3 20.1 19.4 24.9 13.1 24.5 C6.8 24.2 2.2 19.4 2.4 13.2 C2.7 6.9 7.3 2.7 13.5 2.4 Z" fill="${fill}" stroke="${ink}" stroke-width="2" stroke-linecap="round"/>`,
    glyph,
    `</svg>`,
  ].join("");
}

function sealedCrateVignetteSvg(c: ZinePalette): string {
  // Hand-drawn isometric sealed package + wax checkmark stamp
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="58" height="48" viewBox="0 0 58 48" fill="none">`,
    `<path d="M26 5 L46 13.5 L45.5 34.5 L26 43 L6.5 34 L7 13.5 Z" fill="${c.hiYellow}" fill-opacity="0.32" stroke="${c.ink}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<path d="M7 13.5 L26 22 L46 13.5 M26 22 L26 43" stroke="${c.ink}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<path d="M16 9.5 L35.5 18" stroke="${c.notePink}" stroke-width="2.2" stroke-linecap="round"/>`,
    `<circle cx="44" cy="34" r="9.5" fill="${c.hiTeal}" stroke="${c.ink}" stroke-width="1.9"/>`,
    `<path d="M39.8 34.2 L42.8 37.2 L48.5 31" stroke="#151412" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>`,
    `</svg>`,
  ].join("");
}

function waylandDesktopVignetteSvg(c: ZinePalette): string {
  // Expressive hand-drawn multi-surface Wayland desktop: top bar + app window + popup menu
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="96" height="68" viewBox="0 0 96 68" fill="none">`,
    // LayerSurface top bar
    `<path d="M4 7 L91 6.5 L91.5 16 L4.5 16.5 Z" fill="${c.hiYellow}" fill-opacity="0.5" stroke="${c.ink}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<circle cx="11" cy="11.5" r="2" fill="${c.ink}"/>`,
    `<line x1="18" y1="11.5" x2="36" y2="11.5" stroke="${c.ink}" stroke-width="1.8" stroke-linecap="round"/>`,
    `<line x1="74" y1="11.5" x2="85" y2="11.5" stroke="${c.notePink}" stroke-width="2" stroke-linecap="round"/>`,
    // Main WindowSurface
    `<path d="M7 22 L66 21.5 L65.5 62 L6.5 62.5 Z" fill="${c.surface}" stroke="${c.ink}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<path d="M7 30 L65.5 29.8" stroke="${c.ink}" stroke-width="1.7" stroke-linecap="round"/>`,
    `<circle cx="13" cy="25.8" r="1.7" fill="${c.hiPink}" stroke="${c.ink}" stroke-width="1.1"/>`,
    `<circle cx="19" cy="25.8" r="1.7" fill="${c.hiYellow}" stroke="${c.ink}" stroke-width="1.1"/>`,
    `<circle cx="25" cy="25.8" r="1.7" fill="${c.hiTeal}" stroke="${c.ink}" stroke-width="1.1"/>`,
    `<path d="M13 38 L44 37.8 M13 45 L53 45.2 M13 52 L35 51.8" stroke="${c.inkMuted}" stroke-width="1.9" stroke-linecap="round"/>`,
    // Overlapping PopupSurface menu
    `<path d="M54 31 L91 30.5 L90.5 58 L53.5 58.5 Z" fill="${c.hiPink}" fill-opacity="0.28" stroke="${c.ink}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<path d="M60 39 L84 38.8 M60 45.5 L80 45.3 M60 52 L83 51.8" stroke="${c.ink}" stroke-width="1.8" stroke-linecap="round"/>`,
    `</svg>`,
  ].join("");
}

function headlessPreviewVignetteSvg(c: ZinePalette): string {
  // Expressive hand-drawn headless GPU frame capture + sealed result.json stamp
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="94" height="68" viewBox="0 0 94 68" fill="none">`,
    // Offscreen PNG frame
    `<path d="M6 10 L68 9.5 L67.5 55 L5.5 55.5 Z" fill="${c.surface}" stroke="${c.ink}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>`,
    // Viewfinder corner crops
    `<path d="M12 22 L12 16 L18 16 M56 16 L62 16 L62 22 M12 43 L12 49 L18 49" stroke="${c.noteTeal}" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"/>`,
    // Rendered GPU UI bars inside capture
    `<path d="M19 25 L54 24.8 L54 34 L19 34.2 Z" fill="${c.hiTeal}" fill-opacity="0.45" stroke="${c.ink}" stroke-width="1.6" stroke-linejoin="round"/>`,
    `<path d="M19 41 L42 41.2" stroke="${c.inkMuted}" stroke-width="2.1" stroke-linecap="round"/>`,
    // Sealed result.json evidence badge overlapping bottom-right
    `<path d="M52 38 L88 37.5 L87.5 62 L51.5 62.5 Z" fill="${c.hiYellow}" fill-opacity="0.6" stroke="${c.ink}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<path d="M58 49.5 L63.5 54.5 L75 43.5" stroke="#151412" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/>`,
    `<line x1="78" y1="46" x2="83" y2="46" stroke="#151412" stroke-width="1.8" stroke-linecap="round"/>`,
    `<line x1="78" y1="52" x2="83" y2="52" stroke="#151412" stroke-width="1.8" stroke-linecap="round"/>`,
    `</svg>`,
  ].join("");
}

function bulletDotSvg(fill: string, ink: string): string {
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="11" height="11" viewBox="0 0 11 11">`,
    `<path d="M5.5 1.6 C7.8 1.5 9.5 3.3 9.4 5.6 C9.3 7.8 7.6 9.5 5.4 9.4 C3.1 9.3 1.5 7.6 1.6 5.4 C1.7 3.2 3.3 1.7 5.5 1.6 Z" fill="${fill}" stroke="${ink}" stroke-width="1.3"/>`,
    `</svg>`,
  ].join("");
}

interface OverlaySpec {
  width: number;
  height: number;
  paperSvg: string | null;
  backgroundSvg: string;
  foregroundSvg: string;
  forkLiveLeft: number;
  forkPrevLeft: number;
}

function buildStylesheet(theme: ThemeName, hermetic: boolean): string {
  const c = PALETTES[theme];
  const display = `'Caveat Brush', 'Noto Sans'`;
  const hand = `'Patrick Hand', 'Noto Sans'`;
  const body = hermetic ? `'Noto Sans'` : `'Open Sans', 'Noto Sans'`;
  const mono = hermetic ? `'Noto Sans'` : `'Ioskeley Mono', 'Noto Sans'`;

  return `
* {
  box-sizing: border-box;
  margin: 0;
  padding: 0;
}

.canvas {
  position: relative;
  width: ${CANVAS_WIDTH}px;
  color: ${c.ink};
  font-family: ${body};
  overflow: hidden;
}

.bg-layer {
  position: absolute;
  top: 0;
  left: 0;
  z-index: 0;
}

.paper-layer {
  --zgui-filter: paper-grain;
  --paper-grain-strength: ${theme === "light" ? -0.065 : 0.035};
}

.fg-layer {
  position: absolute;
  top: 0;
  left: 0;
  z-index: 2;
}

.page {
  position: relative;
  z-index: 1;
  display: flex;
  flex-direction: column;
  padding: 28px 34px 24px 34px;
  gap: 18px;
}

.masthead {
  display: flex;
  flex-direction: row;
  align-items: center;
  justify-content: space-between;
  padding-bottom: 10px;
}

.headline-row {
  display: flex;
  flex-direction: row;
  align-items: baseline;
  gap: 10px;
}

.headline-plain {
  font-family: ${display};
  font-size: 44px;
  font-weight: 400;
  line-height: 46px;
  letter-spacing: 0.4px;
  color: ${c.ink};
}

.headline-hi {
  padding: 0 8px 2px 8px;
  font-family: ${display};
  font-size: 44px;
  font-weight: 400;
  line-height: 46px;
  letter-spacing: 0.4px;
  color: ${c.hiInk};
}

.top-callout {
  margin-right: 16px;
  padding: 4px 12px;
  font-family: ${hand};
  font-size: 16.5px;
  font-weight: 400;
  letter-spacing: 0.5px;
  color: ${c.hiInk};
}

.build-section {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.tape-label {
  align-self: flex-start;
  padding: 3px 13px;
  font-family: ${display};
  font-size: 17px;
  font-weight: 400;
  letter-spacing: 0.9px;
  color: ${c.tapeInk};
}

.build-strip {
  display: flex;
  flex-direction: row;
  align-items: stretch;
  gap: 36px;
}

.build-step {
  flex: 1;
  display: flex;
  flex-direction: column;
  padding: 4px 4px 6px 4px;
  gap: 7px;
}

.build-step-pkg {
  flex: 1.15;
}

.step-head-row {
  display: flex;
  flex-direction: row;
  align-items: center;
  gap: 9px;
}

.step-badge {
  width: 27px;
  height: 27px;
  flex-shrink: 0;
}

.step-title {
  font-family: ${display};
  font-size: 22px;
  font-weight: 400;
  line-height: 24px;
  color: ${c.ink};
}

.pkg-row {
  display: flex;
  flex-direction: row;
  align-items: flex-start;
  gap: 10px;
}

.pkg-text-col {
  flex: 1;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.pkg-vignette {
  width: 58px;
  height: 48px;
  flex-shrink: 0;
  margin-top: 2px;
}

.code-line {
  font-family: ${mono};
  font-size: 12.5px;
  font-weight: 600;
  line-height: 17px;
  color: ${c.ink};
}

.body-copy {
  font-family: ${body};
  font-size: 13.5px;
  font-weight: 400;
  line-height: 19px;
  color: ${c.inkMuted};
}

.cut-banner-row {
  height: 62px;
  display: flex;
  flex-direction: row;
  align-items: center;
  justify-content: flex-start;
  padding-left: 48px;
}

.cut-banner {
  padding: 4px 14px;
  font-family: ${display};
  font-size: 19px;
  font-weight: 400;
  letter-spacing: 0.4px;
  color: ${c.hiInk};
}

.runtime-row {
  display: flex;
  flex-direction: row;
  align-items: stretch;
  gap: 0px;
}

.host-panel {
  flex: 0.86;
  display: flex;
  flex-direction: column;
  padding: 16px 18px 15px 18px;
  gap: 11px;
}

.native-panel {
  flex: 1.18;
  display: flex;
  flex-direction: column;
  padding: 16px 20px 15px 20px;
  gap: 11px;
}

.panel-head-wrap {
  display: flex;
  flex-direction: row;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
}

.panel-title-span {
  font-family: ${display};
  font-size: 24px;
  font-weight: 400;
  line-height: 26px;
  color: ${c.ink};
}

.panel-sub-tag {
  font-family: ${hand};
  font-size: 14px;
  color: ${c.inkMuted};
}

.bullet-stack {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.bullet-item {
  display: flex;
  flex-direction: column;
  gap: 3px;
}

.bullet-head {
  display: flex;
  flex-direction: row;
  align-items: center;
  gap: 8px;
}

.bullet-dot {
  width: 11px;
  height: 11px;
  flex-shrink: 0;
}

.item-title {
  font-family: ${display};
  font-size: 19px;
  font-weight: 400;
  line-height: 22px;
  color: ${c.ink};
}

.item-body {
  padding-left: 19px;
  font-family: ${body};
  font-size: 13.5px;
  line-height: 19px;
  color: ${c.inkMuted};
}

.item-code {
  padding-left: 19px;
  font-family: ${mono};
  font-size: 12px;
  font-weight: 600;
  line-height: 17px;
  color: ${c.ink};
}

.host-callout {
  margin-top: auto;
  padding-top: 4px;
  font-family: ${hand};
  font-size: 15px;
  color: ${c.notePink};
}

.bridge-zone {
  width: 152px;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 28px;
  padding: 0 8px;
}

.bridge-badge {
  padding: 4px 12px;
  font-family: ${mono};
  font-size: 15px;
  font-weight: 700;
  color: ${c.hiInk};
}

.margin-note {
  font-family: ${hand};
  font-size: 15px;
  line-height: 18px;
  text-align: center;
  color: ${c.ink};
}

.margin-note-teal {
  color: ${c.noteTeal};
}

.margin-note-pink {
  color: ${c.notePink};
}

.native-stages {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.native-top-split {
  display: flex;
  flex-direction: row;
  gap: 16px;
  padding-bottom: 10px;
}

.native-sub {
  flex: 1;
  display: flex;
  flex-direction: column;
  gap: 3px;
}

.native-mid-row {
  display: flex;
  flex-direction: row;
  align-items: baseline;
  justify-content: space-between;
  gap: 10px;
  padding: 8px 0;
}

.native-gpu-strip {
  display: flex;
  flex-direction: column;
  padding: 10px 13px;
  gap: 3px;
}

.native-gpu-copy {
  font-family: ${body};
  font-size: 13.5px;
  font-weight: 400;
  line-height: 19px;
  color: ${c.ink};
}

.fork-band {
  height: 56px;
  position: relative;
}

.fork-note {
  position: absolute;
  z-index: 3;
  font-family: ${hand};
  font-size: 15.5px;
  line-height: 18px;
  white-space: nowrap;
}

.targets-row {
  display: flex;
  flex-direction: row;
  align-items: stretch;
  gap: 28px;
}

.target-live {
  flex: 1.06;
  display: flex;
  flex-direction: row;
  align-items: center;
  padding: 15px 16px;
  gap: 15px;
}

.target-preview {
  flex: 0.96;
  display: flex;
  flex-direction: row;
  align-items: center;
  padding: 15px 16px;
  gap: 14px;
}

.target-vignette-live {
  width: 96px;
  height: 68px;
  flex-shrink: 0;
}

.target-vignette-prev {
  width: 94px;
  height: 68px;
  flex-shrink: 0;
}

.target-text {
  flex: 1;
  display: flex;
  flex-direction: column;
  gap: 5px;
}

.target-title {
  font-family: ${display};
  font-size: 22px;
  font-weight: 400;
  line-height: 24px;
  color: ${c.ink};
}

.zine-foot {
  display: flex;
  flex-direction: row;
  justify-content: space-between;
  padding-top: 12px;
  font-family: ${hand};
  font-size: 13.5px;
  color: ${c.inkMuted};
}
`;
}

function buildDocumentTree(theme: ThemeName, overlay?: OverlaySpec): StaticNode {
  const c = PALETTES[theme];
  const children: StaticNode[] = [];

  if (overlay) {
    if (overlay.paperSvg) {
      children.push({
        key: "paper",
        tag: "vector",
        classes: ["bg-layer", "paper-layer"],
        style: [
          ["width", `${overlay.width}px`],
          ["height", `${overlay.height}px`],
        ],
        svg: overlay.paperSvg,
      });
    }
    children.push({
      key: "bg",
      tag: "vector",
      classes: ["bg-layer"],
      style: [
        ["width", `${overlay.width}px`],
        ["height", `${overlay.height}px`],
      ],
      svg: overlay.backgroundSvg,
    });
  }

  children.push({
    key: "page",
    tag: "column",
    classes: ["page"],
    children: [
      {
        key: "masthead",
        tag: "row",
        classes: ["masthead"],
        children: [
          {
            key: "headline-row",
            tag: "row",
            classes: ["headline-row"],
            children: [
              {
                key: "hl-plain",
                tag: "text",
                classes: ["headline-plain"],
                text: "HOW ZGUI-JS",
              },
              {
                key: "hl-hi",
                tag: "box",
                classes: ["headline-hi"],
                children: [{ key: "hl-hi-t", tag: "text", text: "ACTUALLY WORKS!" }],
              },
            ],
          },
          {
            key: "top-callout",
            tag: "box",
            classes: ["top-callout"],
            children: [{ key: "tc-t", tag: "text", text: "NO WEBVIEW · NO BROWSER DOM!" }],
          },
        ],
      },
      {
        key: "build-section",
        tag: "column",
        classes: ["build-section"],
        children: [
          {
            key: "tape-build",
            tag: "box",
            classes: ["tape-label"],
            children: [{ key: "tb-t", tag: "text", text: "BUILD TIME · BUN CLI ONLY" }],
          },
          {
            key: "build-strip",
            tag: "row",
            classes: ["build-strip"],
            children: [
              {
                key: "step-1",
                tag: "column",
                classes: ["build-step"],
                children: [
                  {
                    key: "s1-hr",
                    tag: "row",
                    classes: ["step-head-row"],
                    children: [
                      {
                        key: "s1-b",
                        tag: "vector",
                        classes: ["step-badge"],
                        svg: stepBadgeSvg("1", c.hiTeal, c.ink),
                      },
                      {
                        key: "s1-t",
                        tag: "text",
                        classes: ["step-title"],
                        text: "Write TSX + CSS",
                      },
                    ],
                  },
                  {
                    key: "s1-c",
                    tag: "text",
                    classes: ["code-line"],
                    text: "Solid 2.0 · *.module.css · assets/",
                  },
                  {
                    key: "s1-d",
                    tag: "text",
                    classes: ["body-copy"],
                    text: "Reactive components authored for native handles instead of HTML.",
                  },
                ],
              },
              {
                key: "step-2",
                tag: "column",
                classes: ["build-step"],
                children: [
                  {
                    key: "s2-hr",
                    tag: "row",
                    classes: ["step-head-row"],
                    children: [
                      {
                        key: "s2-b",
                        tag: "vector",
                        classes: ["step-badge"],
                        svg: stepBadgeSvg("2", c.hiTeal, c.ink),
                      },
                      {
                        key: "s2-t",
                        tag: "text",
                        classes: ["step-title"],
                        text: "Bun Compiles It",
                      },
                    ],
                  },
                  {
                    key: "s2-c",
                    tag: "text",
                    classes: ["code-line"],
                    text: "tsrs · Oxc · Lightning CSS · Rolldown",
                  },
                  {
                    key: "s2-d",
                    tag: "text",
                    classes: ["body-copy"],
                    text: "Zero Babel! Type-checks and blocks browser-only CSS before bundling.",
                  },
                ],
              },
              {
                key: "step-3",
                tag: "column",
                classes: ["build-step", "build-step-pkg"],
                children: [
                  {
                    key: "s3-hr",
                    tag: "row",
                    classes: ["step-head-row"],
                    children: [
                      {
                        key: "s3-b",
                        tag: "vector",
                        classes: ["step-badge"],
                        svg: stepBadgeSvg("3", c.hiTeal, c.ink),
                      },
                      {
                        key: "s3-t",
                        tag: "text",
                        classes: ["step-title"],
                        text: "Sealed Package",
                      },
                    ],
                  },
                  {
                    key: "s3-row",
                    tag: "row",
                    classes: ["pkg-row"],
                    children: [
                      {
                        key: "s3-col",
                        tag: "column",
                        classes: ["pkg-text-col"],
                        children: [
                          {
                            key: "s3-c",
                            tag: "text",
                            classes: ["code-line"],
                            text: "JS / .qjsb · SHA-256",
                          },
                          {
                            key: "s3-d",
                            tag: "text",
                            classes: ["body-copy"],
                            text: "Immutable bundle + capability manifest, verified on load.",
                          },
                        ],
                      },
                      {
                        key: "s3-vig",
                        tag: "vector",
                        classes: ["pkg-vignette"],
                        svg: sealedCrateVignetteSvg(c),
                      },
                    ],
                  },
                ],
              },
            ],
          },
        ],
      },
      {
        key: "cut-banner-row",
        tag: "row",
        classes: ["cut-banner-row"],
        children: [
          {
            key: "cut-banner",
            tag: "box",
            classes: ["cut-banner"],
            children: [
              {
                key: "cb-t",
                tag: "text",
                text: "BUN STOPS HERE — SINGLE RUST PROCESS TAKES OVER!",
              },
            ],
          },
        ],
      },
      {
        key: "runtime-row",
        tag: "row",
        classes: ["runtime-row"],
        children: [
          {
            key: "host-panel",
            tag: "column",
            classes: ["host-panel"],
            children: [
              {
                key: "hp-head",
                tag: "row",
                classes: ["panel-head-wrap"],
                children: [
                  {
                    key: "zh-title-span",
                    tag: "text",
                    classes: ["panel-title-span"],
                    text: "zgui-host",
                  },
                  {
                    key: "hp-sub",
                    tag: "text",
                    classes: ["panel-sub-tag"],
                    text: "owner UI thread",
                  },
                ],
              },
              {
                key: "hp-list",
                tag: "column",
                classes: ["bullet-stack"],
                children: [
                  {
                    key: "hp-i1",
                    tag: "column",
                    classes: ["bullet-item"],
                    children: [
                      {
                        key: "hp-i1h",
                        tag: "row",
                        classes: ["bullet-head"],
                        children: [
                          {
                            key: "hp-d1",
                            tag: "vector",
                            classes: ["bullet-dot"],
                            svg: bulletDotSvg(c.hiPink, c.ink),
                          },
                          {
                            key: "hp-t1",
                            tag: "text",
                            classes: ["item-title"],
                            text: "Embedded QuickJS-NG + Solid 2.0",
                          },
                        ],
                      },
                      {
                        key: "hp-c1",
                        tag: "text",
                        classes: ["item-code"],
                        text: "rquickjs · @hewel/zgui",
                      },
                    ],
                  },
                  {
                    key: "hp-i2",
                    tag: "column",
                    classes: ["bullet-item"],
                    children: [
                      {
                        key: "hp-i2h",
                        tag: "row",
                        classes: ["bullet-head"],
                        children: [
                          {
                            key: "hp-d2",
                            tag: "vector",
                            classes: ["bullet-dot"],
                            svg: bulletDotSvg(c.hiPink, c.ink),
                          },
                          {
                            key: "hp-t2",
                            tag: "text",
                            classes: ["item-title"],
                            text: "Bounded host-services",
                          },
                        ],
                      },
                      {
                        key: "hp-b2",
                        tag: "text",
                        classes: ["item-body"],
                        text: "Capability-gated HTTP/WS, SQLite, files, portals, Unix sockets & workers.",
                      },
                    ],
                  },
                ],
              },
              {
                key: "host-callout",
                tag: "text",
                classes: ["host-callout"],
                text: "No window, document, fetch, or process globals!",
              },
            ],
          },
          {
            key: "bridge-zone",
            tag: "column",
            classes: ["bridge-zone"],
            children: [
              {
                key: "br-top",
                tag: "text",
                classes: ["margin-note", "margin-note-teal"],
                text: "native ops & styles",
              },
              {
                key: "br-badge",
                tag: "box",
                classes: ["bridge-badge"],
                children: [{ key: "br-t", tag: "text", text: "ui-bridge" }],
              },
              {
                key: "br-bot",
                tag: "text",
                classes: ["margin-note"],
                text: "events & layout",
              },
            ],
          },
          {
            key: "native-panel",
            tag: "column",
            classes: ["native-panel"],
            children: [
              {
                key: "np-head",
                tag: "row",
                classes: ["panel-head-wrap"],
                children: [
                  {
                    key: "zn-title-span",
                    tag: "text",
                    classes: ["panel-title-span"],
                    text: "Upstream zgui",
                  },
                  {
                    key: "np-sub",
                    tag: "text",
                    classes: ["panel-sub-tag"],
                    text: "Rust native engine",
                  },
                ],
              },
              {
                key: "np-stages",
                tag: "column",
                classes: ["native-stages"],
                children: [
                  {
                    key: "np-split",
                    tag: "row",
                    classes: ["native-top-split"],
                    children: [
                      {
                        key: "ns-tree",
                        tag: "column",
                        classes: ["native-sub"],
                        children: [
                          {
                            key: "nst-t",
                            tag: "text",
                            classes: ["item-title"],
                            text: "Native UI Tree",
                          },
                          {
                            key: "nst-b",
                            tag: "text",
                            classes: ["body-copy"],
                            text: "Retained handles, hit testing & accessibility.",
                          },
                        ],
                      },
                      {
                        key: "ns-stylo",
                        tag: "column",
                        classes: ["native-sub"],
                        children: [
                          {
                            key: "nss-t",
                            tag: "text",
                            classes: ["item-title"],
                            text: "Stylo CSS Engine",
                          },
                          {
                            key: "nss-b",
                            tag: "text",
                            classes: ["body-copy"],
                            text: "Native cascade, tokens & instant CSS hot-swap.",
                          },
                        ],
                      },
                    ],
                  },
                  {
                    key: "np-mid",
                    tag: "row",
                    classes: ["native-mid-row"],
                    children: [
                      {
                        key: "npm-t",
                        tag: "text",
                        classes: ["item-title"],
                        text: "Taffy Layout + Parley Text",
                      },
                      {
                        key: "npm-b",
                        tag: "text",
                        classes: ["body-copy"],
                        text: "Flex/Grid & complex text shaping",
                      },
                    ],
                  },
                  {
                    key: "np-gpu",
                    tag: "column",
                    classes: ["native-gpu-strip"],
                    children: [
                      {
                        key: "npg-t",
                        tag: "text",
                        classes: ["item-title"],
                        text: "wgpu + Vello GPU Pipeline",
                      },
                      {
                        key: "npg-b",
                        tag: "text",
                        classes: ["native-gpu-copy"],
                        text: "One shared hardware GPU path feeding both live windows and headless previews.",
                      },
                    ],
                  },
                ],
              },
            ],
          },
        ],
      },
      {
        key: "fork-band",
        tag: "box",
        classes: ["fork-band"],
        children: [
          {
            key: "fork-live-note",
            tag: "text",
            classes: ["fork-note", "margin-note-pink"],
            style: [
              ["left", `${overlay?.forkLiveLeft ?? 360}px`],
              ["top", "8px"],
            ],
            text: "for live apps & desktop shells",
          },
          {
            key: "fork-prev-note",
            tag: "text",
            classes: ["fork-note", "margin-note-teal"],
            style: [
              ["left", `${overlay?.forkPrevLeft ?? 720}px`],
              ["top", "18px"],
            ],
            text: "exact same GPU path, headless!",
          },
        ],
      },
      {
        key: "targets-row",
        tag: "row",
        classes: ["targets-row"],
        children: [
          {
            key: "target-live",
            tag: "row",
            classes: ["target-live"],
            children: [
              {
                key: "tl-vig",
                tag: "vector",
                classes: ["target-vignette-live"],
                svg: waylandDesktopVignetteSvg(c),
              },
              {
                key: "tl-txt",
                tag: "column",
                classes: ["target-text"],
                children: [
                  {
                    key: "tl-h",
                    tag: "text",
                    classes: ["target-title"],
                    text: "Live Desktop & Wayland Shell",
                  },
                  {
                    key: "tl-c",
                    tag: "text",
                    classes: ["code-line"],
                    text: "Window · Layer · Popup · Lock",
                  },
                  {
                    key: "tl-b",
                    tag: "text",
                    classes: ["body-copy"],
                    text: "Interactive Vulkan surfaces, native IME input, and visual Inspector.",
                  },
                ],
              },
            ],
          },
          {
            key: "target-preview",
            tag: "row",
            classes: ["target-preview"],
            children: [
              {
                key: "tp-vig",
                tag: "vector",
                classes: ["target-vignette-prev"],
                svg: headlessPreviewVignetteSvg(c),
              },
              {
                key: "tp-txt",
                tag: "column",
                classes: ["target-text"],
                children: [
                  {
                    key: "tp-h",
                    tag: "text",
                    classes: ["target-title"],
                    text: "Headless Offscreen Preview",
                  },
                  {
                    key: "tp-c",
                    tag: "text",
                    classes: ["code-line"],
                    text: "zgui-host preview · PNG · result.json",
                  },
                  {
                    key: "tp-b",
                    tag: "text",
                    classes: ["body-copy"],
                    text: "Deterministic GPU captures, tree queries & sealed evidence.",
                  },
                ],
              },
            ],
          },
        ],
      },
      {
        key: "zine-foot",
        tag: "row",
        classes: ["zine-foot"],
        children: [
          { key: "zft-l", tag: "text", text: "zgui-js · Apache-2.0" },
          {
            key: "zft-r",
            tag: "text",
            text: "rendered natively by crates/zgui-static-render (Stylo · Taffy · Parley · Vello/wgpu)",
          },
        ],
      },
    ],
  });

  if (overlay) {
    children.push({
      key: "fg",
      tag: "vector",
      classes: ["fg-layer"],
      style: [
        ["width", `${overlay.width}px`],
        ["height", `${overlay.height}px`],
      ],
      svg: overlay.foregroundSvg,
    });
  }

  return { key: "canvas", tag: "box", classes: ["canvas"], children };
}

function rectOf(nodes: Record<string, LayoutMetrics>, key: string): Rect {
  const entry = nodes[key];
  if (!entry) {
    throw new Error(`Missing laid-out metrics for "${key}"`);
  }
  return entry.borderBox;
}

function buildOverlay(
  theme: ThemeName,
  nodes: Record<string, LayoutMetrics>,
  paperGrain: boolean,
): OverlaySpec {
  const c = PALETTES[theme];
  const canvas = rectOf(nodes, "canvas");
  const w = Math.ceil(canvas.width);
  const h = Math.ceil(canvas.height);

  const hlPlain = rectOf(nodes, "hl-plain");
  const hlHi = rectOf(nodes, "hl-hi");
  const topCall = rectOf(nodes, "top-callout");
  const tapeBuild = rectOf(nodes, "tape-build");
  const s1 = rectOf(nodes, "step-1");
  const s2 = rectOf(nodes, "step-2");
  const s3 = rectOf(nodes, "step-3");
  const cutBanner = rectOf(nodes, "cut-banner");
  const hostPanel = rectOf(nodes, "host-panel");
  const hostTitle = rectOf(nodes, "zh-title-span");
  const brBadge = rectOf(nodes, "br-badge");
  const nativePanel = rectOf(nodes, "native-panel");
  const nativeTitle = rectOf(nodes, "zn-title-span");
  const npSplit = rectOf(nodes, "np-split");
  const npMid = rectOf(nodes, "np-mid");
  const npGpu = rectOf(nodes, "np-gpu");
  const forkBand = rectOf(nodes, "fork-band");
  const tgtLive = rectOf(nodes, "target-live");
  const tgtPrev = rectOf(nodes, "target-preview");

  const bgParts: string[] = [];
  const fgParts: string[] = [];

  const wrapSvg = (paths: string) =>
    `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${paths}</svg>`;
  const frame = framePath(10, 10, w - 20, h - 20, 1, 1.8, 10);
  const paperSvg = paperGrain ? wrapSvg(`<path d="${frame}" fill="${c.paper}"/>`) : null;
  bgParts.push(
    `<path d="${frame}" fill="${paperGrain ? "none" : c.paper}" stroke="${c.ink}" stroke-width="2.9" stroke-linecap="round" stroke-linejoin="round"/>`,
  );

  // Masthead: raw pink multi-stroke highlight behind "ACTUALLY WORKS!", waving teal brush underline, starburst
  bgParts.push(
    organicHighlighter(hlHi.x + 1, hlHi.y + 5, hlHi.width - 2, hlHi.height - 9, c.hiPink, 11),
    organicHighlighter(
      hlPlain.x - 4,
      hlPlain.y + hlPlain.height + 4,
      hlHi.x + hlHi.width - hlPlain.x + 12,
      7,
      c.hiTeal,
      19,
    ),
  );
  const starX = hlHi.x + hlHi.width + 24;
  const starY = hlHi.y + hlHi.height * 0.52;
  bgParts.push(
    `<path d="M${starX - 8} ${starY} L${starX + 8} ${starY} M${starX} ${starY - 8} L${starX} ${starY + 8} M${starX - 6} ${starY - 6} L${starX + 6} ${starY + 6} M${starX - 6} ${starY + 6} L${starX + 6} ${starY - 6}" stroke="${c.notePink}" stroke-width="2.3" stroke-linecap="round"/>`,
  );

  // Top-right raw pink highlighter swipe (no bounding box!) + energetic rays
  bgParts.push(
    organicHighlighter(topCall.x, topCall.y + 1, topCall.width, topCall.height - 2, c.hiPink, 23),
  );
  const trX = topCall.x + topCall.width + 8;
  const trY = topCall.y + topCall.height / 2;
  bgParts.push(
    `<path d="M${trX} ${trY - 8} L${trX + 6} ${trY - 12} M${trX + 2} ${trY} L${trX + 9} ${trY} M${trX} ${trY + 8} L${trX + 6} ${trY + 12}" stroke="${c.ink}" stroke-width="1.9" stroke-linecap="round"/>`,
  );

  // Black marker-tape strip behind BUILD TIME phase label
  bgParts.push(
    markerTapeStrip(tapeBuild.x, tapeBuild.y, tapeBuild.width, tapeBuild.height, c.tapeBg, 29),
  );

  // Subtle hand-drawn vertical sketch dividers separating the 3 open-paper Build steps
  const div1X = (s1.x + s1.width + s2.x) / 2;
  const div2X = (s2.x + s2.width + s3.x) / 2;
  bgParts.push(
    `<path d="${sketchLine(div1X, s1.y + 6, div1X, s1.y + s1.height - 4, 33, 1.1)}" fill="none" stroke="${c.noteRule}" stroke-width="1.6" stroke-dasharray="4 5" stroke-linecap="round"/>`,
    `<path d="${sketchLine(div2X, s2.y + 6, div2X, s2.y + s2.height - 4, 35, 1.1)}" fill="none" stroke="${c.noteRule}" stroke-width="1.6" stroke-dasharray="4 5" stroke-linecap="round"/>`,
  );

  // Full-width left-to-right dashed process-cut seam + raw yellow highlighter swipe (no box!)
  const cutY = cutBanner.y + cutBanner.height / 2;
  bgParts.push(
    `<path d="${sketchLine(34, cutY, cutBanner.x - 16, cutY, 41, 1.1)}" fill="none" stroke="${c.ink}" stroke-width="1.8" stroke-dasharray="7 6" stroke-linecap="round"/>`,
    `<path d="${sketchLine(cutBanner.x + cutBanner.width + 18, cutY, w - 34, cutY, 43, 1.1)}" fill="none" stroke="${c.ink}" stroke-width="1.8" stroke-dasharray="7 6" stroke-linecap="round"/>`,
    organicHighlighter(
      cutBanner.x - 2,
      cutBanner.y + 1,
      cutBanner.width + 4,
      cutBanner.height - 2,
      c.hiYellow,
      47,
    ),
  );
  // Subtle emphasis ticks to the left of BUN STOPS
  const brx = cutBanner.x - 11;
  bgParts.push(
    `<path d="M${brx} ${cutY - 7} L${brx - 5} ${cutY - 11} M${brx} ${cutY + 7} L${brx - 5} ${cutY + 11}" stroke="${c.ink}" stroke-width="1.8" stroke-linecap="round"/>`,
  );

  // Left Runtime panel: NOTE PAPER ruled sheet starting strictly below the heading
  const rulesStartY = Math.round(hostTitle.y + hostTitle.height + 16);
  bgParts.push(
    sketchFrame(
      hostPanel.x,
      hostPanel.y,
      hostPanel.width,
      hostPanel.height,
      53,
      c.ink,
      c.surface,
      2.3,
      1.25,
    ),
    notebookRules(
      hostPanel.x,
      rulesStartY,
      hostPanel.width,
      Math.max(0, hostPanel.y + hostPanel.height - rulesStartY - 8),
      c.noteRule,
    ),
    // Layout-measured pink underline spanning exact zgui-host title width
    `<path d="${sketchLine(hostTitle.x, hostTitle.y + hostTitle.height + 2, hostTitle.x + hostTitle.width, hostTitle.y + hostTitle.height + 2, 57, 0.9)}" fill="none" stroke="${c.hiPink}" stroke-width="3.2" stroke-linecap="round"/>`,
  );

  // Center ui-bridge: raw multi-stroke teal highlighter swipe (no bounding box!)
  bgParts.push(
    organicHighlighter(
      brBadge.x - 2,
      brBadge.y + 1,
      brBadge.width + 4,
      brBadge.height - 2,
      c.hiTeal,
      61,
    ),
  );

  // Right Runtime panel: ZINE DOT halftone stipple shadow + hand-wobbled frame + MARKER STREAK GPU zone
  bgParts.push(
    halftoneShadow(nativePanel.x, nativePanel.y, nativePanel.width, nativePanel.height, c.halftone),
    sketchFrame(
      nativePanel.x,
      nativePanel.y,
      nativePanel.width,
      nativePanel.height,
      67,
      c.ink,
      c.surface,
      2.3,
      1.35,
    ),
    // Layout-measured teal underline spanning exact Upstream zgui title width
    `<path d="${sketchLine(nativeTitle.x, nativeTitle.y + nativeTitle.height + 2, nativeTitle.x + nativeTitle.width, nativeTitle.y + nativeTitle.height + 2, 71, 0.9)}" fill="none" stroke="${c.hiTeal}" stroke-width="3.2" stroke-linecap="round"/>`,
    // Hand-drawn internal rules inside Upstream zgui separating Tree/Stylo -> Taffy/Parley -> wgpu/Vello
    `<path d="${sketchLine(npSplit.x, npSplit.y + npSplit.height, npSplit.x + npSplit.width, npSplit.y + npSplit.height, 73, 0.8)}" fill="none" stroke="${c.noteRule}" stroke-width="1.5"/>`,
    `<path d="${sketchLine(npMid.x, npMid.y + npMid.height, npMid.x + npMid.width, npMid.y + npMid.height, 75, 0.8)}" fill="none" stroke="${c.noteRule}" stroke-width="1.5"/>`,
    // Rough cross-hatched MARKER STREAK behind the shared wgpu + Vello GPU fountainhead
    markerStreakFill(npGpu.x, npGpu.y, npGpu.width, npGpu.height, c.streakTeal, 79),
    sketchFrame(npGpu.x, npGpu.y, npGpu.width, npGpu.height, 81, c.ink, "none", 1.7, 0.9),
  );

  // Bottom targets: balanced continuous hand-inked frames; subtle right-edge halftone clears footer
  bgParts.push(
    halftoneShadow(tgtLive.x, tgtLive.y, tgtLive.width, tgtLive.height - 8, c.halftone),
    sketchFrame(
      tgtLive.x,
      tgtLive.y,
      tgtLive.width,
      tgtLive.height,
      83,
      c.ink,
      c.surface,
      2.2,
      1.2,
    ),
    sketchFrame(
      tgtPrev.x,
      tgtPrev.y,
      tgtPrev.width,
      tgtPrev.height,
      87,
      c.ink,
      c.surface,
      2.2,
      1.2,
    ),
  );

  // Arrows on foreground layer
  // 1. Open-paper Build arrows (Step 1 -> Step 2 -> Step 3)
  const buildArrowY = s1.y + 18;
  fgParts.push(
    sketchQuadArrow(
      s1.x + s1.width + 4,
      buildArrowY,
      div1X,
      buildArrowY - 8,
      s2.x - 6,
      buildArrowY,
      c.ink,
      2.3,
    ),
    sketchQuadArrow(
      s2.x + s2.width + 4,
      buildArrowY,
      div2X,
      buildArrowY + 7,
      s3.x - 6,
      buildArrowY,
      c.ink,
      2.3,
    ),
  );

  // 2. Sealed Package -> zgui-host: smooth downward-entering arc with symmetric arrowhead
  const pkgExitX = s3.x + s3.width * 0.42;
  const pkgExitY = s3.y + s3.height + 2;
  const hostEntryX = hostPanel.x + hostPanel.width * 0.78;
  const hostEntryY = hostPanel.y - 6;
  fgParts.push(
    sketchCubicArrow(
      pkgExitX,
      pkgExitY,
      pkgExitX - 24,
      cutY + 34,
      hostEntryX + 40,
      cutY + 12,
      hostEntryX,
      hostEntryY,
      c.ink,
      2.6,
    ),
  );

  // 3. Bidirectional curved ui-bridge arrows
  const bx1 = hostPanel.x + hostPanel.width + 8;
  const bx2 = nativePanel.x - 8;
  const bMidX = (bx1 + bx2) / 2;
  const topArcY = brBadge.y - 14;
  const botArcY = brBadge.y + brBadge.height + 14;
  fgParts.push(
    sketchQuadArrow(bx1, topArcY + 4, bMidX, topArcY - 6, bx2, topArcY + 4, c.noteTeal, 2.6),
    sketchQuadArrow(bx2, botArcY - 4, bMidX, botArcY + 6, bx1, botArcY - 4, c.ink, 2.4),
  );

  // 4. ONE shared GPU pipeline trunk exiting wgpu + Vello -> splitting cleanly left & right
  const trunkX = npGpu.x + npGpu.width * 0.36;
  const trunkTopY = nativePanel.y + nativePanel.height + 3;
  const junctionY = forkBand.y + 18;
  const liveTargetX = tgtLive.x + tgtLive.width * 0.56;
  const prevTargetX = trunkX + 18;
  fgParts.push(
    // Shared trunk descending from wgpu/Vello to the ink fork junction
    `<path d="${sketchLine(trunkX, trunkTopY, trunkX, junctionY, 93, 0.7)}" fill="none" stroke="${c.ink}" stroke-width="2.6" stroke-linecap="round"/>`,
    `<circle cx="${trunkX.toFixed(1)}" cy="${junctionY.toFixed(1)}" r="4.2" fill="${c.ink}"/>`,
    // Left branch -> Live Desktop & Wayland Shell
    sketchCubicArrow(
      trunkX,
      junctionY,
      trunkX - 90,
      junctionY + 12,
      liveTargetX + 32,
      tgtLive.y - 24,
      liveTargetX,
      tgtLive.y - 6,
      c.notePink,
      2.5,
    ),
    // Right branch -> Headless Offscreen Preview
    sketchCubicArrow(
      trunkX,
      junctionY,
      trunkX + 16,
      junctionY + 16,
      prevTargetX,
      tgtPrev.y - 24,
      prevTargetX,
      tgtPrev.y - 6,
      c.noteTeal,
      2.5,
    ),
  );

  const forkLiveLeft = Math.round((liveTargetX + trunkX) / 2 - forkBand.x - 108);
  const forkPrevLeft = Math.round(prevTargetX - forkBand.x + 18);

  return {
    width: w,
    height: h,
    paperSvg,
    backgroundSvg: wrapSvg(bgParts.join("")),
    foregroundSvg: wrapSvg(fgParts.join("")),
    forkLiveLeft,
    forkPrevLeft,
  };
}

function resolveBinary(explicit?: string): string {
  if (explicit) {
    const resolved = path.resolve(explicit);
    if (!existsSync(resolved)) {
      throw new Error(`zgui-static-render binary not found: ${resolved}`);
    }
    return resolved;
  }
  for (const candidate of [
    path.join(repoRoot, "target/release/zgui-static-render"),
    path.join(repoRoot, "target/debug/zgui-static-render"),
  ]) {
    if (existsSync(candidate)) {
      return candidate;
    }
  }
  throw new Error(
    "zgui-static-render binary not found; build it with `cargo build --release -p zgui-static-render`",
  );
}

class StaticRenderClient {
  private seq = 0;
  private buffer = Buffer.alloc(0);
  private waiters: Array<{
    resolve: (res: RpcResponse) => void;
    reject: (err: Error) => void;
  }> = [];

  private constructor(
    private readonly socket: net.Socket,
    private readonly server: net.Server,
    private readonly proc: Bun.Subprocess,
    private readonly workDir: string,
  ) {
    socket.on("data", (chunk: Buffer) => {
      this.buffer = Buffer.concat([this.buffer, chunk]);
      while (this.buffer.length >= 4) {
        const length = this.buffer.readUInt32BE(0);
        if (this.buffer.length < 4 + length) break;
        const payload = this.buffer.subarray(4, 4 + length).toString("utf8");
        this.buffer = this.buffer.subarray(4 + length);
        const waiter = this.waiters.shift();
        if (waiter) {
          waiter.resolve(JSON.parse(payload) as RpcResponse);
        }
      }
    });
    socket.on("error", err => {
      for (const waiter of this.waiters.splice(0)) {
        waiter.reject(err);
      }
    });
  }

  static async spawn(binaryPath: string, paperGrain: boolean): Promise<StaticRenderClient> {
    const workDir = path.join(repoRoot, "target", `arch-render-${process.pid}-${Date.now()}`);
    await mkdir(workDir, { recursive: true });
    const sockPath = path.join(workDir, "control.sock");
    await unlink(sockPath).catch(() => {});

    let resolveConn!: (socket: net.Socket) => void;
    const connPromise = new Promise<net.Socket>(resolve => {
      resolveConn = resolve;
    });
    const server = net.createServer(socket => {
      resolveConn(socket);
    });
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(sockPath, () => {
        server.off("error", reject);
        resolve();
      });
    });

    try {
      const args = [binaryPath, "--control-socket", sockPath];
      if (paperGrain)
        args.push("--shader-manifest", path.join(repoRoot, "tools/arch-shaders/effects.json"));
      const proc = Bun.spawn(args, { stdout: "inherit", stderr: "inherit" });
      const socket = await Promise.race([
        connPromise,
        proc.exited.then(code => {
          throw new Error(`zgui-static-render exited (${code}) before connecting`);
        }),
      ]);
      return new StaticRenderClient(socket, server, proc, workDir);
    } catch (error) {
      server.close();
      await rm(workDir, { recursive: true, force: true });
      throw error;
    }
  }

  async call<T>(op: Record<string, unknown>): Promise<T> {
    const requestId = String(++this.seq);
    const body = Buffer.from(JSON.stringify({ requestId, ...op }), "utf8");
    const header = Buffer.alloc(4);
    header.writeUInt32BE(body.length, 0);
    const responsePromise = new Promise<RpcResponse>((resolve, reject) => {
      this.waiters.push({ resolve, reject });
    });
    this.socket.write(Buffer.concat([header, body]));
    const response = await responsePromise;
    if (!response.ok || !response.result) {
      const code = response.error?.code ?? "UNKNOWN";
      const message = response.error?.message ?? "unknown RPC error";
      throw new Error(`zgui-static-render RPC ${String(op.op)} failed [${code}]: ${message}`);
    }
    return response.result as T;
  }

  async close(): Promise<void> {
    this.socket.end();
    this.server.close();
    await this.proc.exited;
    await rm(this.workDir, { recursive: true, force: true });
  }
}

function bundledFontFiles(hermetic: boolean): Array<{ path: string; aliases: string[] }> {
  const fontsDir = path.join(repoRoot, "tools/arch-fonts");
  const files: Array<{ path: string; aliases: string[] }> = [
    {
      path: path.join(fontsDir, "CaveatBrush-Regular.ttf"),
      aliases: ["Caveat Brush"],
    },
    {
      path: path.join(fontsDir, "PatrickHand-Regular.ttf"),
      aliases: ["Patrick Hand"],
    },
  ];
  if (hermetic) {
    files.push({
      path: path.join(repoRoot, "preview/fonts/NotoSans-Regular.ttf"),
      aliases: ["Noto Sans"],
    });
  }
  for (const entry of files) {
    if (!existsSync(entry.path)) {
      throw new Error(`Required diagram font missing: ${entry.path}`);
    }
  }
  return files;
}

async function renderTheme(
  client: StaticRenderClient,
  resourceSetId: string,
  theme: ThemeName,
  scale: number,
  hermetic: boolean,
  outDir: string,
  paperGrain: boolean,
): Promise<{ outputPath: string; pixelWidth: number; pixelHeight: number }> {
  const stylesheet = buildStylesheet(theme, hermetic);

  const pass1 = await client.call<PrepareResult>({
    op: "prepare",
    logicalKey: `zine-${theme}-measure`,
    resourceSetId,
    viewport: { width: CANVAS_WIDTH, height: 1600 },
    colorScheme: theme,
    textAa: "grayscale",
    stylesheets: [stylesheet],
    root: buildDocumentTree(theme),
  });
  const overlay = buildOverlay(theme, pass1.nodes, paperGrain);
  await client.call({ op: "release", layoutId: pass1.layoutId });

  const pass2 = await client.call<PrepareResult>({
    op: "prepare",
    logicalKey: `zine-${theme}-final`,
    resourceSetId,
    viewport: { width: overlay.width, height: overlay.height },
    colorScheme: theme,
    textAa: "grayscale",
    stylesheets: [stylesheet],
    root: buildDocumentTree(theme, overlay),
  });

  const raster = await client.call<RasterResult>({
    op: "raster",
    layoutId: pass2.layoutId,
    targetKey: "canvas",
    scale,
    opaque: false,
    delivery: { kind: "pngBytes" },
  });
  await client.call({ op: "release", layoutId: pass2.layoutId });

  if (!raster.pngBase64) {
    throw new Error(`Missing pngBase64 for ${theme}`);
  }
  await mkdir(outDir, { recursive: true });
  const outputPath = path.join(outDir, `architecture-${theme}.png`);
  await writeFile(outputPath, Buffer.from(raster.pngBase64, "base64"));
  return {
    outputPath,
    pixelWidth: raster.pixelWidth,
    pixelHeight: raster.pixelHeight,
  };
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  let outDir = path.join(repoRoot, "docs/assets");
  let scale = 2;
  let binary: string | undefined;
  let themes: ThemeName[] = ["dark", "light"];
  let hermetic = false;
  let paperGrain = true;

  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--out") {
      const value = args[++i];
      if (!value) throw new Error("--out requires a path");
      outDir = path.resolve(value);
    } else if (arg === "--scale") {
      const value = Number(args[++i]);
      if (!Number.isFinite(value) || value <= 0) {
        throw new Error("--scale must be a positive number");
      }
      scale = value;
    } else if (arg === "--binary") {
      const value = args[++i];
      if (!value) throw new Error("--binary requires a path");
      binary = value;
    } else if (arg === "--theme") {
      const value = args[++i];
      if (value === "dark" || value === "light") {
        themes = [value];
      } else if (value === "both") {
        themes = ["dark", "light"];
      } else {
        throw new Error(`--theme must be dark, light, or both (got ${value ?? ""})`);
      }
    } else if (arg === "--hermetic") {
      hermetic = true;
    } else if (arg === "--no-paper-grain") {
      paperGrain = false;
    } else if (arg === "--help" || arg === "-h") {
      console.log(
        "Usage: bun tools/render-arch-diagram.ts [--out DIR] [--scale N] [--theme dark|light|both] [--hermetic] [--no-paper-grain] [--binary PATH]",
      );
      return;
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }

  const binaryPath = resolveBinary(binary);
  const client = await StaticRenderClient.spawn(binaryPath, paperGrain);
  try {
    await client.call({ op: "hello", protocolVersion: 1 });
    const resources = await client.call<{ resourceSetId: string }>({
      op: "configureResources",
      fontMode: hermetic ? "hermetic" : "live",
      fontFiles: bundledFontFiles(hermetic),
    });

    for (const theme of themes) {
      const result = await renderTheme(
        client,
        resources.resourceSetId,
        theme,
        scale,
        hermetic,
        outDir,
        paperGrain,
      );
      console.log(
        `Rendered ${theme}: ${path.relative(repoRoot, result.outputPath)} (${result.pixelWidth}x${result.pixelHeight})`,
      );
    }
  } finally {
    await client.close();
  }
}

await main();

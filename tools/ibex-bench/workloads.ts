import { createMemo, createSignal, flush, sortVirtualIndices } from "@hewel/zgui";
import { scoreCommandMatch } from "@hewel/zgui/components";
import { runSmoke } from "../../tests/fixtures/solid-smoke.ts";

export function solidLifecycle(): number {
  let completed = 0;
  for (let i = 0; i < 32; i++) {
    if (runSmoke() !== "solid-smoke:ok") throw new Error("Solid smoke failed");
    completed++;
  }
  return completed;
}

const [count, setCount] = createSignal(0);
const rows = Array.from({ length: 16 }, (_, i) => createMemo(() => count() * (i + 1)));

export function signalFanout(): number {
  let total = 0;
  for (let step = 1; step <= 64; step++) {
    setCount(step);
    flush();
    for (const row of rows) total += row();
  }
  return total;
}

const commands = Array.from({ length: 128 }, (_, i) => ({
  id: String(i),
  label: `${i % 2 ? "Open" : "Close"} workspace ${i}`,
  group: i % 3 ? "Editor" : "Window",
  keywords: ["switch", `project-${i}`],
}));

export function commandSearch(): number {
  let total = 0;
  for (const command of commands) total += scoreCommandMatch(command, "opn work") ?? 0;
  return total;
}

const keys = new Uint32Array(2048);
for (let i = 0; i < keys.length; i++) keys[i] = Math.imul(i, 2654435761) >>> 0;

export function virtualSort(): number {
  const order = sortVirtualIndices(keys.length, keys);
  let hash = 0;
  for (let i = 0; i < order.length; i++) hash = (Math.imul(hash, 31) + order[i]!) | 0;
  return hash;
}

const text = "项目 / workspace — café\n".repeat(128);
const encoder = new TextEncoder();
const decoder = new TextDecoder();

export function utf8RoundTrip(): number {
  const bytes = encoder.encode(text);
  if (decoder.decode(bytes) !== text) throw new Error("UTF-8 round trip failed");
  return bytes.length;
}

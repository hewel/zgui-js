import type { NativeNode } from "./types.js";

const knownScrollNodes = new WeakSet<NativeNode>();
const knownPortalNodes = new WeakSet<NativeNode>();

export function isKnownScrollNode(node: NativeNode): boolean {
  return knownScrollNodes.has(node);
}

export function rememberScrollNode(node: NativeNode): void {
  knownScrollNodes.add(node);
}

export function isKnownPortalNode(node: NativeNode): boolean {
  return knownPortalNodes.has(node);
}

export function rememberPortalNode(node: NativeNode): void {
  knownPortalNodes.add(node);
}

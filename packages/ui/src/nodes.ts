import { createEffect, getOwner, onCleanup } from "#solid";
import { flush, setProp } from "./renderer/index.js";
import { isKnownPortalNode, isKnownScrollNode } from "./scroll-registry.js";
import {
  bridgeFor,
  bridgeForTarget,
  getBackgroundBlurMode,
  getBackgroundBlurSupported,
  getReducedMotion,
  rememberBridge,
  sameDocument,
  setReducedMotion,
  withCallbackBridge,
} from "./host.js";
import type {
  Accessor,
  CanvasScene,
  DocumentSelection,
  DocumentSelectionPoint,
  NativeDismissLayer,
  NativeDismissLayerOptions,
  NativeDismissReason,
  NativeEvent,
  NativeFocusOptions,
  NativeFocusTrapOptions,
  NativeGeometry,
  NativeGeometryKind,
  NativeLayoutMetrics,
  NativeNode,
  NativeNodeTarget,
  NativeTransformOverride,
  NativeWindowRect,
  ScrollBehavior,
  ScrollIntoViewOptions,
  ScrollToOptions,
  TextSelectionRange,
} from "./types.js";

export { getBackgroundBlurMode, getBackgroundBlurSupported, getReducedMotion, setReducedMotion };
export type { BackgroundBlurMode } from "./host.js";

export function focus(node: NativeNode, options?: NativeFocusOptions): void {
  bridgeFor(node).focus(node, options?.reveal ?? false);
}

export function getWindowRect(node: NativeNode): NativeWindowRect | null {
  return bridgeFor(node).getWindowRect(node);
}

/** Read synchronous box-model, overflow, and text-truncation metrics as of the last completed frame, or `null`. */
export function getLayoutMetrics(target: NativeNodeTarget): NativeLayoutMetrics | null {
  const node = resolveNode(target);
  if (!node) return null;
  return bridgeFor(node).getLayoutMetrics(node);
}

export function getTextContent(node: NativeNode): string {
  return bridgeFor(node).getTextContent(node);
}

export function isAnimating(node: NativeNode): boolean {
  return bridgeFor(node).isAnimating(node);
}

export function precedes(first: NativeNode, second: NativeNode): boolean {
  return bridgeFor(first).precedes(first, second);
}

export function sortByTreeOrder<T extends { readonly node: NativeNode }>(
  items: readonly T[],
  invalid: "throw" | "keep" = "throw",
): T[] {
  if (items.length <= 1) return items.slice();
  const bridge = bridgeFor(items[0]!.node);
  if (bridge.sortNodesInTreeOrder) {
    try {
      const order = bridge.sortNodesInTreeOrder(items.map(item => item.node));
      return Array.from(order, index => items[index]!);
    } catch (error) {
      // Declarative registrations can overlap retiring entries. Compare the live pairs.
      if (invalid === "throw" || !(error instanceof TypeError)) throw error;
    }
  }
  return items.slice().sort((a, b) => {
    if (a.node === b.node) return 0;
    try {
      return precedes(a.node, b.node) ? -1 : precedes(b.node, a.node) ? 1 : 0;
    } catch (error) {
      if (invalid === "throw") throw error;
      return 0;
    }
  });
}

/**
 * Sets or clears an imperative 2D translate + uniform scale override on `node` without
 * triggering CSS restyling or Taffy relayout.
 */
export function setTransformOverride(
  node: NativeNode,
  value: NativeTransformOverride | null,
): void {
  if (value !== null) {
    if (
      typeof value !== "object" ||
      typeof value.x !== "number" ||
      typeof value.y !== "number" ||
      typeof value.scale !== "number"
    ) {
      throw new TypeError("setTransformOverride requires { x, y, scale } or null");
    }
    if (!Number.isFinite(value.x) || !Number.isFinite(value.y)) {
      throw new RangeError("transform override x and y must be finite numbers");
    }
    if (!Number.isFinite(value.scale) || value.scale <= 0) {
      throw new RangeError("transform override scale must be a finite positive number");
    }
  }
  bridgeFor(node).setTransformOverride(node, value);
}

/** Creates a retained drawing, disposed automatically under a Solid owner. */
export function createCanvasScene(): CanvasScene {
  const scene = bridgeFor().createCanvasScene();
  if (getOwner()) onCleanup(() => scene.dispose());
  return scene;
}

function bindNodeLease(
  target: Accessor<NativeNode | null | undefined>,
  attach: (node: NativeNode) => () => void,
): () => void {
  let active: (() => void) | undefined;
  let disposed = false;
  const stop = () => {
    if (disposed) return;
    disposed = true;
    active?.();
    active = undefined;
  };
  createEffect(
    () => (disposed ? null : target()),
    node => {
      active?.();
      active = undefined;
      if (!node || disposed) return;
      const lease = attach(node);
      active = lease;
      return () => {
        lease();
        if (active === lease) active = undefined;
      };
    },
  );
  if (getOwner()) onCleanup(stop);
  return stop;
}

/** Register a lease whose caller manages its lifetime. */
export function attachGeometry<K extends NativeGeometryKind>(
  node: NativeNode,
  kind: K,
  callback: (value: NativeGeometry[K]) => void,
  onAttachment?: (attached: boolean) => void,
): () => void {
  const bridge = bridgeFor(node);
  const deliver = (value: NativeGeometry[K]) =>
    withCallbackBridge(bridge, () => {
      callback(value);
      flush();
    });
  return onAttachment === undefined
    ? bridge.observeGeometry(node, kind, deliver)
    : bridge.observeGeometry(node, kind, deliver, onAttachment);
}

// Native observations arrive individually. Only a changed row offset needs a Solid
// flush, and it must settle before the next sample reads the scroll anchor.
export function observeRowHeight(node: NativeNode, measure: (height: number) => boolean): void {
  const bridge = bridgeFor(node);
  const dispose = bridge.observeGeometry(node, "borderSize", ({ height }) =>
    withCallbackBridge(bridge, () => {
      if (measure(height)) flush();
    }),
  );
  onCleanup(dispose);
}

export function observeGeometry<K extends NativeGeometryKind>(
  node: NativeNodeTarget,
  kind: K,
  callback: (value: NativeGeometry[K]) => void,
): () => void {
  if (typeof node === "function") {
    return bindNodeLease(node, target => attachGeometry(target, kind, callback));
  }
  const dispose = attachGeometry(node, kind, callback);
  if (getOwner()) onCleanup(dispose);
  return dispose;
}

export function trapFocus(node: NativeNodeTarget, options?: NativeFocusTrapOptions): () => void {
  const wrap = options?.wrap ?? true;
  const autoFocus = options?.autoFocus ?? true;
  const restore = options?.restore ?? true;
  const attach = (target: NativeNode): (() => void) =>
    bridgeFor(target).trapFocus(target, wrap, autoFocus, restore);
  if (typeof node === "function") return bindNodeLease(node, attach);
  const dispose = attach(node);
  if (getOwner()) onCleanup(dispose);
  return dispose;
}

function resolveNode(target: NativeNodeTarget): NativeNode | null {
  return typeof target === "function" ? (target() ?? null) : target;
}

function resolveScrollBehavior(behavior?: ScrollBehavior): ScrollBehavior {
  const requested = behavior ?? "instant";
  if (requested !== "instant" && requested !== "smooth") {
    throw new TypeError(`unsupported scroll behavior: ${String(requested)}`);
  }
  return requested === "smooth" && getReducedMotion() ? "instant" : requested;
}

function validateScrollOffset(value: number | undefined, name: string): number | null {
  if (value === undefined) return null;
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new RangeError(`scroll ${name} offset must be a finite number`);
  }
  return value;
}

/** Scroll a scroll container to absolute CSS pixel offsets. Downgrades `smooth` to `instant` under reduced motion. */
export function scrollTo(target: NativeNodeTarget, options: ScrollToOptions = {}): void {
  const node = resolveNode(target);
  if (!node) return;
  const left = validateScrollOffset(options.left, "left");
  const top = validateScrollOffset(options.top, "top");
  const behavior = resolveScrollBehavior(options.behavior);
  bridgeFor(node).scrollTo(node, left, top, behavior);
}

/** Scroll a scroll container by relative CSS pixel deltas. Downgrades `smooth` to `instant` under reduced motion. */
export function scrollBy(target: NativeNodeTarget, options: ScrollToOptions = {}): void {
  const node = resolveNode(target);
  if (!node) return;
  const left = validateScrollOffset(options.left, "left") ?? 0;
  const top = validateScrollOffset(options.top, "top") ?? 0;
  const behavior = resolveScrollBehavior(options.behavior);
  bridgeFor(node).scrollBy(node, left, top, behavior);
}

/** Bring a node into view inside its nearest scroll container. Downgrades `smooth` to `instant` under reduced motion. */
export function scrollIntoView(
  target: NativeNodeTarget,
  options: ScrollIntoViewOptions = {},
): void {
  const node = resolveNode(target);
  if (!node) return;
  const block = options.block ?? "nearest";
  if (block !== "nearest" && block !== "start" && block !== "center" && block !== "end") {
    throw new TypeError(`unsupported scrollIntoView block: ${String(block)}`);
  }
  const behavior = resolveScrollBehavior(options.behavior);
  bridgeFor(node).scrollIntoView(node, block, behavior);
}

/** Read the current selection range in UTF-16 code units from an editable field/editor, or `null` when unset. */
export function getSelection(target: NativeNodeTarget): TextSelectionRange | null {
  const node = resolveNode(target);
  if (!node) return null;
  return bridgeFor(node).getSelection(node);
}

/** Set the caret or selection range in UTF-16 code units on an editable field/editor. Defaults `end` to `start`. */
export function setSelection(target: NativeNodeTarget, start: number, end: number = start): void {
  const node = resolveNode(target);
  if (!node) return;
  if (typeof start !== "number" || !Number.isFinite(start)) {
    throw new RangeError("selection start offset must be a finite number");
  }
  if (typeof end !== "number" || !Number.isFinite(end)) {
    throw new RangeError("selection end offset must be a finite number");
  }
  bridgeFor(node).setSelection(node, start, end);
}

/** Select the entire text value of an editable field/editor. */
export function selectAll(target: NativeNodeTarget): void {
  const node = resolveNode(target);
  if (!node) return;
  bridgeFor(node).selectAll(node);
}

/** Read the active opt-in read-only cross-block document selection (UTF-16 offsets), or `null`. */
export function getDocumentSelection(regionNode?: NativeNodeTarget): DocumentSelection | null {
  let bridge: ReturnType<typeof bridgeFor>;
  if (regionNode !== undefined) {
    const node = resolveNode(regionNode);
    if (!node) return null;
    bridge = bridgeFor(node);
  } else {
    bridge = bridgeFor();
  }
  const selection = bridge.getDocumentSelection();
  if (selection) {
    rememberBridge(selection.container, bridge);
    rememberBridge(selection.anchor.node, bridge);
    rememberBridge(selection.focus.node, bridge);
  }
  return selection;
}

/** Programmatically set read-only cross-block document selection inside an opt-in container (UTF-16 offsets). */
export function setDocumentSelection(
  containerTarget: NativeNodeTarget,
  anchor: DocumentSelectionPoint,
  focus: DocumentSelectionPoint = anchor,
): void {
  const container = resolveNode(containerTarget);
  if (!container) return;
  if (typeof anchor.offset !== "number" || !Number.isFinite(anchor.offset)) {
    throw new RangeError("document selection anchor.offset must be a finite number");
  }
  if (typeof focus.offset !== "number" || !Number.isFinite(focus.offset)) {
    throw new RangeError("document selection focus.offset must be a finite number");
  }
  bridgeFor(container).setDocumentSelection(
    container,
    anchor.node,
    anchor.offset,
    focus.node,
    focus.offset,
  );
}

/** Clear the active read-only cross-block document selection in the current window/region. */
export function clearDocumentSelection(regionNode?: NativeNodeTarget): void {
  if (regionNode !== undefined) {
    const node = resolveNode(regionNode);
    if (!node) return;
    bridgeFor(node).clearDocumentSelection();
    return;
  }
  bridgeFor().clearDocumentSelection();
}

/** Select all selectable read-only text inside an opt-in `documentSelection` container. */
export function selectDocumentAll(containerTarget: NativeNodeTarget): void {
  const container = resolveNode(containerTarget);
  if (!container) return;
  bridgeFor(container).selectDocumentAll(container);
}

export function lockScroll(node: NativeNodeTarget): () => void {
  const attach = (target: NativeNode): (() => void) => bridgeFor(target).lockScroll(target);
  if (typeof node === "function") return bindNodeLease(node, attach);
  const dispose = attach(node);
  if (getOwner()) onCleanup(dispose);
  return dispose;
}

function dismissOptions(
  options: NativeDismissLayerOptions = {},
): Required<NativeDismissLayerOptions> {
  return {
    layer: options.layer ?? "popover",
    dismissOnOutsidePress: options.dismissOnOutsidePress ?? true,
    dismissOnEscape: options.dismissOnEscape ?? true,
    exclude: options.exclude ?? null,
    leaving: options.leaving ?? false,
  };
}

export function registerDismissLayer(
  node: NativeNodeTarget,
  callback: (reason: NativeDismissReason) => void,
  options?: NativeDismissLayerOptions,
): NativeDismissLayer {
  if (typeof node === "function") {
    let currentOptions = dismissOptions(options);
    let active: NativeDismissLayer | undefined;
    let disposed = false;
    const dispose = () => {
      if (disposed) return;
      disposed = true;
      active?.dispose();
      active = undefined;
    };
    createEffect(
      () => (disposed ? null : node()),
      target => {
        active?.dispose();
        active = undefined;
        if (!target || disposed) return;
        const bridge = bridgeFor(target);
        const lease = bridge.registerDismissLayer(
          target,
          reason => withCallbackBridge(bridge, () => callback(reason)),
          currentOptions,
        );
        active = lease;
        return () => {
          lease.dispose();
          if (active === lease) active = undefined;
        };
      },
    );
    if (getOwner()) onCleanup(dispose);
    return {
      dispose,
      update(next) {
        currentOptions = dismissOptions(next);
        if (!disposed) active?.update(currentOptions);
      },
    };
  }
  const bridge = bridgeFor(node);
  const lease = bridge.registerDismissLayer(
    node,
    reason => withCallbackBridge(bridge, () => callback(reason)),
    dismissOptions(options),
  );
  if (getOwner()) onCleanup(lease.dispose);
  return { dispose: lease.dispose, update: options => lease.update(dismissOptions(options)) };
}

/** Mount a stylesheet in the current region, or in the region of a live, attached target. */
export function mountStylesheet(name: string, css: string, target?: NativeNode): () => void {
  const bridge = target === undefined ? bridgeFor() : bridgeForTarget(target);
  bridge.installStylesheet(name, css, target);
  let removed = false;
  const dispose = () => {
    if (removed) return;
    removed = true;
    bridge.removeStylesheet(name);
  };
  if (getOwner()) onCleanup(dispose);
  return dispose;
}

/** Discover a registered `<scroll>` ancestor without leaving the section's Portal. */
export function findNearestScrollAncestor(
  node: NativeNode,
  target?: NativeNode | null,
): NativeNode | null {
  if (target === null || (target !== undefined && !sameDocument(node, target))) return null;
  const bridge = bridgeFor(node);
  // An explicit target may be above the nearest scroller.
  if (target === undefined && bridge.findNearestScrollAncestor) {
    return bridge.findNearestScrollAncestor(node);
  }
  for (let cur = bridge.getParentNode(node); cur != null; cur = bridge.getParentNode(cur)) {
    if (isKnownPortalNode(cur)) break;
    if ((target === undefined || cur === target) && isKnownScrollNode(cur)) return cur;
  }
  return null;
}

export interface SectionPlacement {
  readonly offset: number;
  readonly padTop: number;
  readonly padBottom: number;
}

/** Compute the section's content-box offset in the scroller's unscrolled coordinates. */
export function readSectionPlacement(
  sectionNode: NativeNode,
  scrollerNode: NativeNode,
  sampledScrollTop: number,
  knownSectionBorderY?: number,
): SectionPlacement | null {
  const bridge = bridgeFor(sectionNode);
  if (bridge.getSectionPlacement) {
    const placement = bridge.getSectionPlacement(scrollerNode, sectionNode, knownSectionBorderY);
    if (!placement) return null;
    return {
      offset: sampledScrollTop + placement.offset,
      padTop: placement.padTop,
      padBottom: placement.padBottom,
    };
  }
  const borderY = knownSectionBorderY ?? bridge.getWindowRect(sectionNode)?.y;
  if (borderY === undefined) return null;
  const scroller = bridge.getLayoutMetrics?.(scrollerNode);
  const scrollerTop = scroller?.contentBox.y ?? bridge.getWindowRect(scrollerNode)?.y;
  if (scrollerTop === undefined) return null;
  const section = bridge.getLayoutMetrics?.(sectionNode);
  const insetTop = section ? section.border.top + section.padding.top : 0;
  return {
    offset: sampledScrollTop + (borderY + insetTop - scrollerTop),
    padTop: scroller?.padding.top ?? 0,
    padBottom: scroller?.padding.bottom ?? 0,
  };
}

const scrollInputByRoot = new WeakMap<NativeNode, Map<NativeNode, Set<() => void>>>();

/** Capture at the mount root or Portal, leaving both phases of the scroller's handlers alone. */
export function observeSectionScrollInput(scroller: NativeNode, callback: () => void): () => void {
  const bridge = bridgeFor(scroller);
  let root = scroller;
  while (!isKnownPortalNode(root)) {
    const parent = bridge.getParentNode(root);
    if (parent == null) break;
    root = parent;
  }

  let listeners = scrollInputByRoot.get(root);
  if (listeners === undefined) {
    const byScroller = new Map<NativeNode, Set<() => void>>();
    listeners = byScroller;
    scrollInputByRoot.set(root, byScroller);
    const dispatch = (event: NativeEvent) => {
      let cur: NativeNode | null | undefined = event.target;
      while (cur != null) {
        byScroller.get(cur)?.forEach(cancel => cancel());
        if (cur === root || isKnownPortalNode(cur) || byScroller.size === 0) break;
        cur = bridge.getParentNode(cur);
      }
    };
    rememberBridge(root, bridge);
    setProp(root, "onWheelCapture", dispatch);
    setProp(root, "onPointerDownCapture", dispatch);
  }

  let callbacks = listeners.get(scroller);
  if (callbacks === undefined) listeners.set(scroller, (callbacks = new Set()));
  callbacks.add(callback);
  return () => {
    callbacks.delete(callback);
    if (callbacks.size === 0) listeners.delete(scroller);
    if (listeners.size === 0) {
      scrollInputByRoot.delete(root);
      setProp(root, "onWheelCapture", null);
      setProp(root, "onPointerDownCapture", null);
    }
  };
}

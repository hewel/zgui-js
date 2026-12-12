import { createRenderer } from "@solidjs/universal";
import {
  $PROXY,
  createRoot,
  createSignal,
  flush as solidFlush,
  getOwner,
  resetErrorHalt,
  runWithOwner,
  untrack,
  type Owner,
} from "#solid";
import type {
  Accessor,
  Component,
  ImageProps,
  NativeChild,
  NativeElementProps,
  NativeFieldProps,
  NativeNode,
  NativeTag,
  NativeTextControlProps,
  VectorProps,
} from "../types.js";
import {
  attachSessionPreferences,
  bridgeFor,
  provideRegion,
  rememberBridge,
  tryBridgeFor,
  withCallbackBridge,
} from "../host.js";
import type { UiBridge, UniversalRendererBridge } from "../host.js";
import type { InternalProps } from "../internal-props.js";
import { hasLayoutProps, isLayoutProp, setLayoutProp } from "../layout-projection.js";
import { invalidateTreeOrder } from "../tree-order.js";
import { rememberScrollNode } from "../scroll-registry.js";

/** Native specialization of Solid Universal's DOM-independent runtime helpers. */
export interface NativeRenderer {
  render(code: () => NativeChild, root: NativeNode): () => void;
  effect<T>(
    compute: (previous: T | undefined) => T,
    apply: (value: T, previous: T | undefined) => void | (() => void),
  ): void;
  memo<T>(callback: () => T, equal?: boolean): Accessor<T>;
  createComponent<P>(component: Component<P>, props: P): NativeChild;
  createElement(tag: NativeTag): NativeNode;
  createTextNode(text: string): NativeNode;
  insertNode(parent: NativeNode, node: NativeNode, anchor?: NativeNode | null): void;
  insert(
    parent: NativeNode,
    value: NativeChild,
    marker?: NativeNode | null,
    initial?: NativeChild,
  ): void;
  spread(
    node: NativeNode,
    props:
      | ((
          | NativeElementProps
          | NativeTextControlProps
          | NativeFieldProps
          | ImageProps
          | VectorProps
        ) &
          InternalProps)
      | Accessor<
          (
            | NativeElementProps
            | NativeTextControlProps
            | NativeFieldProps
            | ImageProps
            | VectorProps
          ) &
            InternalProps
        >,
    skipChildren?: boolean,
  ): void;
  setProp<T>(node: NativeNode, name: string, value: T, previous?: T): T;
  mergeProps<T extends readonly object[]>(...sources: T): MergeSources<T>;
  applyRef(
    callback: ((node: NativeNode) => void) | ((node: NativeNode) => void)[],
    node: NativeNode,
  ): void;
  ref(
    fn: () => ((node: NativeNode) => void) | ((node: NativeNode) => void)[],
    node: NativeNode,
  ): void;
}
export type MergeSources<T extends readonly object[]> = T extends readonly [
  infer Head extends object,
  ...infer Tail extends object[],
]
  ? Omit<Head, keyof MergeSources<Tail>> & MergeSources<Tail>
  : {};

// Upstream declarations restrict children to one NodeType and omit null navigation results.
const createNativeRenderer = createRenderer as (
  options: Omit<UniversalRendererBridge, "createElement" | "replaceText"> & {
    createElement(tag: NativeTag, staticProps?: Record<string, unknown>): NativeNode;
    replaceText(node: NativeNode, text: string | number): void;
  },
) => NativeRenderer;

const TAG_NAMES: readonly NativeTag[] = [
  "box",
  "row",
  "column",
  "stack",
  "text",
  "label",
  "scroll",
  "control",
  "field",
  "editor",
  "image",
  "vector",
];

const TAG_IDS: Record<string, number | undefined> = Object.assign(Object.create(null), {
  box: 0,
  row: 1,
  column: 2,
  stack: 3,
  text: 4,
  label: 5,
  scroll: 6,
  control: 7,
  field: 8,
  editor: 9,
  image: 10,
  vector: 11,
});

const PROP_IDS: Record<string, number | undefined> = Object.assign(Object.create(null), {
  class: 0,
  __zguiClass: 1,
  style: 2,
  __zguiStyle: 3,
  __zguiInvariantStyle: 4,
  id: 5,
  testId: 6,
  title: 7,
  tabIndex: 8,
  disabled: 9,
  inert: 10,
  readOnly: 11,
  value: 12,
  defaultValue: 13,
  placeholder: 14,
  secure: 15,
  role: 16,
  ariaLabel: 17,
  ariaDescription: 18,
  ariaHidden: 19,
  ariaModal: 20,
  ariaBusy: 21,
  ariaLive: 22,
  ariaSort: 23,
  ariaCurrent: 24,
  ariaHasPopup: 25,
  ariaLevel: 26,
  ariaKeyShortcuts: 27,
  checked: 28,
  expanded: 29,
  selected: 30,
  open: 31,
  invalid: 32,
  required: 33,
  orientation: 34,
  src: 35,
  d: 36,
  viewBox: 37,
  svg: 38,
  canvas: 39,
  onClick: 40,
  onPointerDown: 41,
  onPointerMove: 42,
  onPointerUp: 43,
  onPointerEnter: 44,
  onPointerLeave: 45,
  onKeyDown: 46,
  onKeyUp: 47,
  onFocus: 48,
  onBlur: 49,
  onInput: 50,
  onChange: 51,
});

interface ParentCacheState {
  parents: WeakMap<NativeNode, NativeNode | null>;
  mutationSeq: number;
  // Shared 4-slot Uint32Array written by native UiBridge:
  // [0]=retireEpoch, [1]=resetEpoch, [2]=disposed, [3]=topologyEpoch.
  epochView: Uint32Array | null | undefined;
  retireEpoch: number;
  resetEpoch: number;
  expectedTopology: number;
}

interface CompiledTemplateEntry {
  readonly id: number;
  /**
   * Precomputed parent slot mapping for `spec.e` (`null` when `spec.e.length <= 1`):
   * `-1` for root (`p === -1`), `>= 0` index in `spec.e` when parent is also exposed, `-2` when unexposed.
   */
  readonly exposedParentSlot: Int32Array | null;
}

const wiredEventInvokers = new WeakSet<UiBridge>();
const compiledTemplates = new WeakMap<UiBridge, WeakMap<object, CompiledTemplateEntry>>();
const knownParents = new WeakMap<UiBridge, ParentCacheState>();
const spreadOwners = new WeakMap<NativeNode, Owner>();
let propEffectOwner: Owner | null = null;

function getOrCreateParentCache(bridge: UiBridge): ParentCacheState {
  let state = knownParents.get(bridge);
  if (state === undefined) {
    state = {
      parents: new WeakMap(),
      mutationSeq: 0,
      epochView: undefined,
      retireEpoch: 0,
      resetEpoch: 0,
      expectedTopology: 0,
    };
    knownParents.set(bridge, state);
  }
  return state;
}

function ensureParentCache(bridge: UiBridge): ParentCacheState | undefined {
  const state = getOrCreateParentCache(bridge);
  if (state.epochView === undefined) {
    if (
      bridge.enableNodeRetirementTracking !== undefined &&
      bridge.takeRetiredNodes !== undefined
    ) {
      try {
        const view = bridge.enableNodeRetirementTracking();
        state.epochView = view;
        state.retireEpoch = view[0]!;
        state.resetEpoch = view[1]!;
        state.expectedTopology = view[3]!;
      } catch {
        // Fail closed: skip caching if native retirement tracking could not arm.
        return undefined;
      }
    } else {
      state.epochView = null;
    }
  }
  return state;
}

function syncParentCache(
  bridge: UiBridge,
  state: ParentCacheState,
  drainRetired: boolean,
): boolean {
  const view = state.epochView;
  if (view === null || view === undefined) return true;
  if (view[2] !== 0) {
    // Disposed bridges must always reach native validation and throw Disposed.
    state.parents = new WeakMap();
    return false;
  }
  const resetEpoch = view[1]!;
  const topologyEpoch = view[3]!;
  if (resetEpoch !== state.resetEpoch || topologyEpoch !== state.expectedTopology) {
    // Bulk retirement overflow or out-of-band native tree mutation: drop all cached parents.
    state.parents = new WeakMap();
    state.resetEpoch = resetEpoch;
    state.retireEpoch = view[0]!;
    state.expectedTopology = topologyEpoch;
    return true;
  }
  if (drainRetired) {
    const retireEpoch = view[0]!;
    if (retireEpoch !== state.retireEpoch) {
      const retired = bridge.takeRetiredNodes!();
      state.retireEpoch = view[0]!;
      if (view[1]! !== state.resetEpoch || view[3]! !== state.expectedTopology) {
        state.parents = new WeakMap();
        state.resetEpoch = view[1]!;
        state.expectedTopology = view[3]!;
      } else {
        for (let i = 0; i < retired.length; i++) {
          state.parents.delete(retired[i]!);
        }
      }
    }
  }
  return true;
}

function rememberParent(bridge: UiBridge, node: NativeNode, parent: NativeNode | null): void {
  const state = ensureParentCache(bridge);
  if (state !== undefined && syncParentCache(bridge, state, false)) {
    state.parents.set(node, parent);
  }
}

function beginParentMutation(
  bridge: UiBridge,
  node: NativeNode,
): { seq: number; nativeTopology: number | undefined } {
  const state = getOrCreateParentCache(bridge);
  const seq = ++state.mutationSeq;
  // Invalidate before calling into the bridge: native commits before sync_geometry_attachment
  // callbacks run, so a caught post-commit throw or re-entrant mutation must never observe stale state.
  state.parents.delete(node);
  const view = state.epochView;
  return {
    seq,
    nativeTopology: view !== null && view !== undefined ? view[3] : undefined,
  };
}

function finishParentMutation(
  bridge: UiBridge,
  token: { seq: number; nativeTopology: number | undefined },
  node: NativeNode,
  parent: NativeNode | null,
): void {
  const state = ensureParentCache(bridge);
  if (state === undefined || state.mutationSeq !== token.seq) {
    return;
  }
  if (token.nativeTopology !== undefined) {
    const view = state.epochView;
    const expected = (token.nativeTopology + 1) >>> 0;
    if (view === null || view === undefined || view[3] !== expected) {
      return;
    }
    // Account for this committed native mutation before syncing other epoch slots.
    if (state.expectedTopology === token.nativeTopology) {
      state.expectedTopology = expected;
    }
  }
  if (syncParentCache(bridge, state, false)) {
    state.parents.set(node, parent);
  }
}

function invalidateAllParents(bridge: UiBridge): void {
  const state = knownParents.get(bridge);
  if (state !== undefined) {
    state.mutationSeq += 1;
    state.parents = new WeakMap();
  }
}

function rememberEventNodes(bridge: UiBridge, event: unknown): void {
  if (event !== null && typeof event === "object") {
    const record = event as { target?: unknown; currentTarget?: unknown };
    if (record.target !== null && typeof record.target === "object") {
      rememberBridge(record.target as NativeNode, bridge);
    }
    if (record.currentTarget !== null && typeof record.currentTarget === "object") {
      rememberBridge(record.currentTarget as NativeNode, bridge);
    }
  }
}

function ensureEventInvoker(bridge: UiBridge): boolean {
  if (bridge.setEventInvoker === undefined) {
    return false;
  }
  if (!wiredEventInvokers.has(bridge)) {
    bridge.setEventInvoker((callback, event) => {
      rememberEventNodes(bridge, event);
      return withCallbackBridge(bridge, () => callback(event));
    });
    wiredEventInvokers.add(bridge);
  }
  return true;
}

function setNativePropertyOn(
  bridge: UiBridge,
  node: NativeNode,
  name: string,
  value: unknown,
  previous?: unknown,
): void {
  if (isLayoutProp(name)) {
    setLayoutProp(
      bridge,
      node,
      name,
      value,
      spreadOwners.get(node) ?? propEffectOwner ?? getOwner(),
    );
    return;
  }
  const propId = PROP_IDS[name];
  if (propId !== undefined) {
    if (propId >= 40 && typeof value === "function" && !ensureEventInvoker(bridge)) {
      const callback = value as (this: unknown, event: unknown) => unknown;
      value = function (this: unknown, event: unknown) {
        rememberEventNodes(bridge, event);
        return withCallbackBridge(bridge, () => callback.call(this, event));
      };
    }
    if (bridge.setPropertyId !== undefined) {
      bridge.setPropertyId(node, propId, value);
      return;
    }
  } else if (name.startsWith("on") && typeof value === "function" && !ensureEventInvoker(bridge)) {
    const callback = value as (this: unknown, event: unknown) => unknown;
    value = function (this: unknown, event: unknown) {
      rememberEventNodes(bridge, event);
      return withCallbackBridge(bridge, () => callback.call(this, event));
    };
  }
  bridge.setProperty(node, name, value, previous);
}

function setNativeProperty(
  node: NativeNode,
  name: string,
  value: unknown,
  previous?: unknown,
): void {
  setNativePropertyOn(bridgeFor(node), node, name, value, previous);
}

const SCROLL_TAG_ID = 6;

// Resolve the bridge at invocation, so module preflight never allocates native nodes.
const renderer = createNativeRenderer({
  createElement: (tag, staticProps) => {
    const bridge = bridgeFor();
    const tagId = TAG_IDS[tag];
    if (
      staticProps !== undefined &&
      tagId !== undefined &&
      bridge.createElementWithProps !== undefined &&
      !hasLayoutProps(staticProps) &&
      ensureEventInvoker(bridge)
    ) {
      const node = rememberBridge(bridge.createElementWithProps(tagId, staticProps), bridge);
      if (tagId === SCROLL_TAG_ID) rememberScrollNode(node);
      rememberParent(bridge, node, null);
      return node;
    }
    const raw =
      tagId !== undefined && bridge.createElementId !== undefined
        ? bridge.createElementId(tagId)
        : bridge.createElement(tag);
    const node = rememberBridge(raw, bridge);
    if (tagId === SCROLL_TAG_ID) rememberScrollNode(node);
    rememberParent(bridge, node, null);
    if (staticProps) {
      for (const key of Object.keys(staticProps)) {
        if (key !== "children") setNativePropertyOn(bridge, node, key, staticProps[key]);
      }
    }
    return node;
  },
  createTextNode: (text: string | number) => {
    const bridge = bridgeFor();
    const node = rememberBridge(
      bridge.createTextNode(typeof text === "number" ? `${text}` : text),
      bridge,
    );
    rememberParent(bridge, node, null);
    return node;
  },
  replaceText: (node, text: string | number) =>
    bridgeFor(node).replaceText(node, typeof text === "number" ? `${text}` : text),
  isTextNode: node => bridgeFor(node).isTextNode(node),
  insertNode: (parent, node, anchor) => {
    const bridge = bridgeFor(parent);
    const token = beginParentMutation(bridge, node);
    bridge.insertNode(parent, node, anchor);
    rememberBridge(parent, bridge);
    finishParentMutation(bridge, token, node, parent);
    invalidateTreeOrder();
  },
  removeNode: (parent, node) => {
    const bridge = bridgeFor(parent);
    const token = beginParentMutation(bridge, node);
    bridge.removeNode(parent, node);
    finishParentMutation(bridge, token, node, null);
    invalidateTreeOrder();
  },
  getParentNode: node => {
    const bridge = bridgeFor(node);
    const existing = knownParents.get(bridge);
    if (existing !== undefined && syncParentCache(bridge, existing, true)) {
      const cached = existing.parents.get(node);
      if (cached !== undefined) {
        return cached ? rememberBridge(cached, bridge) : undefined;
      }
    }
    const seq = existing?.mutationSeq ?? 0;
    const nativeTopology =
      existing !== undefined && existing.epochView !== null && existing.epochView !== undefined
        ? existing.epochView[3]
        : undefined;
    const parent = bridge.getParentNode(node);
    const state = ensureParentCache(bridge);
    if (
      state !== undefined &&
      state.mutationSeq === seq &&
      (nativeTopology === undefined || state.epochView?.[3] === nativeTopology) &&
      syncParentCache(bridge, state, false)
    ) {
      state.parents.set(node, parent ?? null);
    }
    return parent ? rememberBridge(parent, bridge) : parent;
  },
  getFirstChild: node => {
    const bridge = bridgeFor(node);
    const child = bridge.getFirstChild(node);
    return child ? rememberBridge(child, bridge) : child;
  },
  getNextSibling: node => {
    const bridge = bridgeFor(node);
    const sibling = bridge.getNextSibling(node);
    return sibling ? rememberBridge(sibling, bridge) : sibling;
  },
  setProperty: setNativeProperty,
});

export interface StaticTemplateNode {
  readonly t: number;
  readonly p: number;
  readonly x?: string;
  readonly a?: readonly unknown[];
}

export interface StaticTemplateSlot {
  readonly i: number;
  readonly k?: string;
}

export interface StaticTemplateSpec {
  readonly n: readonly StaticTemplateNode[];
  readonly e: readonly number[];
  readonly s?: readonly StaticTemplateSlot[];
  readonly u?: readonly number[];
}

/** Compiler-private helper fusing one intrinsic element and a static raw text child. */
export function createElementWithText(
  tag: NativeTag,
  staticProps: Record<string, unknown> | undefined,
  text: string | number,
): NativeNode {
  const bridge = bridgeFor();
  const str = typeof text === "number" ? `${text}` : text;
  const tagId = TAG_IDS[tag];
  if (
    tagId !== undefined &&
    bridge.createElementWithText !== undefined &&
    (staticProps === undefined || (!hasLayoutProps(staticProps) && ensureEventInvoker(bridge)))
  ) {
    const node = rememberBridge(
      bridge.createElementWithText(tagId, staticProps ?? null, str),
      bridge,
    );
    if (tagId === SCROLL_TAG_ID) rememberScrollNode(node);
    rememberParent(bridge, node, null);
    invalidateTreeOrder();
    return node;
  }
  const raw =
    tagId !== undefined && bridge.createElementId !== undefined
      ? bridge.createElementId(tagId)
      : bridge.createElement(tag);
  const node = rememberBridge(raw, bridge);
  if (tagId === SCROLL_TAG_ID) rememberScrollNode(node);
  rememberParent(bridge, node, null);
  if (staticProps) {
    for (const key of Object.keys(staticProps)) {
      if (key !== "children") setNativePropertyOn(bridge, node, key, staticProps[key]);
    }
  }
  const textNode = rememberBridge(bridge.createTextNode(str), bridge);
  rememberParent(bridge, textNode, null);
  const token = beginParentMutation(bridge, textNode);
  bridge.insertNode(node, textNode, null);
  finishParentMutation(bridge, token, textNode, node);
  invalidateTreeOrder();
  return node;
}

/** Compiler-private guard verifying a value is a plain JS primitive (`string`, `number`, `boolean`, `null`, or `undefined`). */
export function isStaticPrim(value: unknown): boolean {
  if (value === null || value === undefined) return true;
  const t = typeof value;
  return t === "string" || t === "number" || t === "boolean";
}

/**
 * Compiler-private guard verifying `obj` is a plain non-Proxy data object whose `leafKeys` are
 * own non-getter primitive properties (or genuinely absent) and whose `objectKeys` are own
 * non-getter object properties. Never invokes getters or Proxy traps.
 */
export function isStaticObj(
  obj: unknown,
  leafKeys: readonly string[] | null,
  objectKeys?: readonly string[] | null,
): boolean {
  if (obj === null || typeof obj !== "object") return false;
  const isProxy = tryBridgeFor()?.isProxy;
  if (isProxy !== undefined ? isProxy(obj) : $PROXY in obj) return false;
  const proto = Object.getPrototypeOf(obj);
  if (proto !== Object.prototype && proto !== null) return false;
  if (objectKeys !== null && objectKeys !== undefined) {
    for (let i = 0; i < objectKeys.length; i++) {
      const key = objectKeys[i]!;
      const desc = Object.getOwnPropertyDescriptor(obj, key);
      if (desc === undefined || desc.get !== undefined || desc.set !== undefined) return false;
      const val = desc.value;
      if (val === null || typeof val !== "object") return false;
    }
  }
  if (leafKeys !== null) {
    for (let i = 0; i < leafKeys.length; i++) {
      const key = leafKeys[i]!;
      const desc = Object.getOwnPropertyDescriptor(obj, key);
      if (desc === undefined) {
        if (key in obj) return false;
        continue;
      }
      if (desc.get !== undefined || desc.set !== undefined) return false;
      if (!isStaticPrim(desc.value)) return false;
    }
  }
  return true;
}

interface ComplexSlotBox {
  readonly value: NativeChild;
}

interface ComplexSlotHandle {
  readonly kind: "complex";
  readonly set: (value: NativeChild) => void;
}

export interface TemplateSlotBag {
  readonly entries: (NativeNode | ComplexSlotHandle | null | undefined)[];
  readonly owner: Owner | null;
}

const UNSET_SLOT: unique symbol = Symbol("zgui.unset-slot");
const EMPTY_PREV_SLOTS: readonly unknown[] = [];

function isComplexSlotHandle(value: unknown): value is ComplexSlotHandle {
  return (
    value !== null && typeof value === "object" && (value as { kind?: unknown }).kind === "complex"
  );
}

function isRenderedTextSlot(value: unknown): value is string | number {
  return (typeof value === "string" && value.length > 0) || typeof value === "number";
}

function isEmptySlot(value: unknown): boolean {
  return value == null || typeof value === "boolean" || value === "";
}

function slotAccessor(box: Accessor<ComplexSlotBox>): Accessor<NativeChild> {
  return () => box().value;
}
function getFirstChildNode(parent: NativeNode): NativeNode | null {
  const bridge = bridgeFor(parent);
  const child = bridge.getFirstChild(parent);
  return child ? rememberBridge(child, bridge) : null;
}

/** Compiler-private helper updating a single-child template slot across reactive passes. */
export function setTemplateSlot(
  parentNode: NativeNode,
  next: unknown,
  prev: unknown,
  bag: TemplateSlotBag,
  slotIndex: number,
): void {
  const entry = bag.entries[slotIndex];
  if (isComplexSlotHandle(entry)) {
    entry.set(next as NativeChild);
    return;
  }

  if (isRenderedTextSlot(next)) {
    if (isRenderedTextSlot(prev)) {
      let textNode = (entry as NativeNode | null | undefined) ?? null;
      if (textNode === null) {
        textNode = getFirstChildNode(parentNode);
        bag.entries[slotIndex] = textNode;
      }
      if (textNode !== null) {
        bridgeFor(textNode).replaceText(textNode, typeof next === "number" ? `${next}` : next);
        return;
      }
    }
    const bridge = bridgeFor(parentNode);
    const textNode = rememberBridge(
      bridge.createTextNode(typeof next === "number" ? `${next}` : next),
      bridge,
    );
    rememberParent(bridge, textNode, null);
    const token = beginParentMutation(bridge, textNode);
    bridge.insertNode(parentNode, textNode, null);
    finishParentMutation(bridge, token, textNode, parentNode);
    invalidateTreeOrder();
    bag.entries[slotIndex] = textNode;
    return;
  }

  if (isEmptySlot(next)) {
    if (isRenderedTextSlot(prev)) {
      const bridge = bridgeFor(parentNode);
      const textNode =
        (entry as NativeNode | null | undefined) ?? null ?? getFirstChildNode(parentNode);
      if (textNode !== null) {
        const token = beginParentMutation(bridge, textNode);
        bridge.removeNode(parentNode, textNode);
        finishParentMutation(bridge, token, textNode, null);
        invalidateTreeOrder();
      }
    }
    bag.entries[slotIndex] = null;
    return;
  }

  const initial: NativeChild = isRenderedTextSlot(prev)
    ? typeof prev === "number"
      ? `${prev}`
      : prev
    : undefined;
  const [slotSig, setSlotSig] = createSignal<ComplexSlotBox>({ value: next as NativeChild });
  bag.entries[slotIndex] = {
    kind: "complex",
    set: value => {
      setSlotSig({ value });
    },
  };
  runWithOwner(bag.owner, () => {
    renderer.insert(parentNode, slotAccessor(slotSig), undefined, initial);
  });
}

function getOrCompileTemplate(bridge: UiBridge, spec: StaticTemplateSpec): CompiledTemplateEntry {
  let bySpec = compiledTemplates.get(bridge);
  if (bySpec === undefined) {
    bySpec = new WeakMap();
    compiledTemplates.set(bridge, bySpec);
  }
  let entry = bySpec.get(spec);
  if (entry === undefined) {
    const id = bridge.compileTemplate!(spec);
    let exposedParentSlot: Int32Array | null = null;
    if (spec.e.length > 1) {
      exposedParentSlot = new Int32Array(spec.e.length);
      for (let i = 0; i < spec.e.length; i++) {
        const parentIdx = spec.n[spec.e[i]!]!.p;
        if (parentIdx === -1) {
          exposedParentSlot[i] = -1;
        } else {
          let found = -2;
          for (let j = 0; j < spec.e.length; j++) {
            if (spec.e[j] === parentIdx) {
              found = j;
              break;
            }
          }
          exposedParentSlot[i] = found;
        }
      }
    }
    entry = { id, exposedParentSlot };
    bySpec.set(spec, entry);
  }
  return entry;
}

function rememberTemplateScrollAncestors(
  bridge: UiBridge,
  spec: StaticTemplateSpec,
  node: NativeNode,
  nodeIdx: number | undefined,
): void {
  if (nodeIdx === undefined) return;
  if (spec.n[nodeIdx]!.t === SCROLL_TAG_ID) {
    rememberScrollNode(node);
  }
  let ancIdx = spec.n[nodeIdx]!.p;
  let hasInternalScroll = false;
  while (ancIdx >= 0) {
    if (spec.n[ancIdx]!.t === SCROLL_TAG_ID) {
      hasInternalScroll = true;
      break;
    }
    ancIdx = spec.n[ancIdx]!.p;
  }
  if (!hasInternalScroll) return;
  let cur: NativeNode | null | undefined = node;
  ancIdx = spec.n[nodeIdx]!.p;
  while (ancIdx >= 0 && cur != null) {
    cur = bridge.getParentNode(cur);
    if (cur != null) {
      rememberBridge(cur, bridge);
      if (spec.n[ancIdx]!.t === SCROLL_TAG_ID) rememberScrollNode(cur);
    }
    ancIdx = spec.n[ancIdx]!.p;
  }
}

function registerExposedTemplateResult(
  bridge: UiBridge,
  spec: StaticTemplateSpec,
  entry: CompiledTemplateEntry,
  result: NativeNode | NativeNode[],
): NativeNode | NativeNode[] {
  if (Array.isArray(result)) {
    for (let i = 0; i < result.length; i++) {
      const node = rememberBridge(result[i]!, bridge);
      rememberTemplateScrollAncestors(bridge, spec, node, spec.e[i]);
    }
    const parentSlots = entry.exposedParentSlot!;
    for (let i = 0; i < result.length; i++) {
      const ps = parentSlots[i]!;
      if (ps === -1) {
        rememberParent(bridge, result[i]!, null);
      } else if (ps >= 0) {
        rememberParent(bridge, result[i]!, result[ps]!);
      }
    }
  } else {
    rememberBridge(result, bridge);
    const nodeIdx = spec.e[0];
    rememberTemplateScrollAncestors(bridge, spec, result, nodeIdx);
    if (nodeIdx !== undefined && spec.n[nodeIdx]!.p === -1) {
      rememberParent(bridge, result, null);
    }
  }
  invalidateTreeOrder();
  return result;
}

function instantiateTemplateFallbackJs(
  bridge: UiBridge,
  spec: StaticTemplateSpec,
  initialValues: readonly unknown[] | null,
  wantSlotTargets: boolean,
): { exposed: NativeNode | NativeNode[]; slotTargets: NativeNode[] | undefined } {
  const created: NativeNode[] = new Array(spec.n.length);
  for (let i = 0; i < spec.n.length; i++) {
    const item = spec.n[i]!;
    let node: NativeNode;
    if (item.t === -1) {
      node = rememberBridge(bridge.createTextNode(item.x ?? ""), bridge);
    } else {
      const raw =
        bridge.createElementId !== undefined
          ? bridge.createElementId(item.t)
          : bridge.createElement(TAG_NAMES[item.t]!);
      node = rememberBridge(raw, bridge);
      if (item.t === SCROLL_TAG_ID) rememberScrollNode(node);
      if (item.a !== undefined) {
        for (let k = 0; k < item.a.length; k += 2) {
          setNativePropertyOn(bridge, node, item.a[k] as string, item.a[k + 1]);
        }
      }
    }
    rememberParent(bridge, node, null);
    if (item.p >= 0) {
      const parent = created[item.p]!;
      const token = beginParentMutation(bridge, node);
      bridge.insertNode(parent, node, null);
      finishParentMutation(bridge, token, node, parent);
    }
    created[i] = node;
  }
  if (initialValues !== null && spec.s !== undefined) {
    for (let s = 0; s < spec.s.length; s++) {
      const slot = spec.s[s]!;
      const target = created[slot.i]!;
      const val = initialValues[s];
      if (slot.k !== undefined) {
        setNativePropertyOn(bridge, target, slot.k, val);
      } else if (isRenderedTextSlot(val)) {
        const textNode = rememberBridge(
          bridge.createTextNode(typeof val === "number" ? `${val}` : val),
          bridge,
        );
        rememberParent(bridge, textNode, null);
        const token = beginParentMutation(bridge, textNode);
        bridge.insertNode(target, textNode, null);
        finishParentMutation(bridge, token, textNode, target);
      }
    }
  }
  invalidateTreeOrder();
  let exposed: NativeNode | NativeNode[];
  if (spec.e.length === 1) {
    exposed = created[spec.e[0]!]!;
  } else {
    const arr: NativeNode[] = new Array(spec.e.length);
    for (let i = 0; i < spec.e.length; i++) {
      arr[i] = created[spec.e[i]!]!;
    }
    exposed = arr;
  }
  let slotTargets: NativeNode[] | undefined;
  if (wantSlotTargets && spec.u !== undefined) {
    slotTargets = new Array(spec.u.length);
    for (let i = 0; i < spec.u.length; i++) {
      slotTargets[i] = created[spec.u[i]!]!;
    }
  }
  return { exposed, slotTargets };
}

function findSlotTargetIndex(spec: StaticTemplateSpec, nodeIdx: number): number {
  const u = spec.u!;
  for (let i = 0; i < u.length; i++) {
    if (u[i] === nodeIdx) return i;
  }
  return -1;
}

/** Compiler-private helper instantiating an immutable static subtree descriptor on the active bridge. */
export function instantiateTemplate(
  spec: StaticTemplateSpec,
  staticInitialValues?: readonly unknown[] | null,
  compute?: () => readonly unknown[],
  apply?: (
    nodes: readonly NativeNode[],
    values: readonly unknown[],
    prev: readonly unknown[],
    bag: TemplateSlotBag,
  ) => void,
): NativeNode | NativeNode[] {
  const bridge = bridgeFor();

  // 1. Pure static template (no dynamic slots).
  if (spec.s === undefined || (staticInitialValues === undefined && compute === undefined)) {
    if (bridge.compileTemplate !== undefined && bridge.instantiateTemplate !== undefined) {
      const entry = getOrCompileTemplate(bridge, spec);
      const result = bridge.instantiateTemplate(entry.id);
      return registerExposedTemplateResult(bridge, spec, entry, result);
    }
    return instantiateTemplateFallbackJs(bridge, spec, null, false).exposed;
  }

  const canNativeSlots =
    bridge.compileTemplate !== undefined &&
    bridge.instantiateTemplateSlots !== undefined &&
    bridge.takeTemplateSlots !== undefined &&
    ensureEventInvoker(bridge);

  // 2. Static 0-Effect fast path: single cross-bridge batch injection, zero RenderEffects.
  // Only primitive/empty child slots (`string`, `number`, `boolean`, `null`, `undefined`) can be
  // materialized without retaining slot handles; composite child values fall through to Path 3.
  if (staticInitialValues !== null && staticInitialValues !== undefined) {
    let hasComplexChild = false;
    const slots = spec.s;
    for (let s = 0; s < slots.length; s++) {
      if (slots[s]!.k === undefined) {
        const val = staticInitialValues[s];
        if (!isRenderedTextSlot(val) && !isEmptySlot(val)) {
          hasComplexChild = true;
          break;
        }
      }
    }
    if (!hasComplexChild) {
      if (canNativeSlots) {
        const entry = getOrCompileTemplate(bridge, spec);
        const result = bridge.instantiateTemplateSlots!(entry.id, staticInitialValues, false);
        return registerExposedTemplateResult(bridge, spec, entry, result);
      }
      return instantiateTemplateFallbackJs(bridge, spec, staticInitialValues, false).exposed;
    }
    if (compute === undefined) {
      const fixedValues = staticInitialValues;
      compute = () => fixedValues;
    }
  }

  // 3. Merged 1-Effect reactive path: single EffectNode + single-call initial batch mount + lazy slot targets.
  const owner = getOwner();
  const entry = canNativeSlots ? getOrCompileTemplate(bridge, spec) : undefined;
  const needRetainSlots = (spec.u?.length ?? 0) > 0;
  let instance: NativeNode | NativeNode[] | undefined;
  let slotTargets: NativeNode[] | undefined;
  let bag: TemplateSlotBag | undefined;
  let skeletonOnly = false;

  const ensureSlotTargets = (): NativeNode[] => {
    if (slotTargets === undefined) {
      const rootNode = Array.isArray(instance!) ? instance![0]! : instance!;
      const raw = bridge.takeTemplateSlots!(rootNode);
      const targets: NativeNode[] = new Array(raw.length);
      for (let i = 0; i < raw.length; i++) {
        const target = rememberBridge(raw[i]!, bridge);
        rememberTemplateScrollAncestors(bridge, spec, target, spec.u?.[i]);
        targets[i] = target;
      }
      slotTargets = targets;
    }
    return slotTargets;
  };

  const ensureBag = (): TemplateSlotBag => {
    if (bag === undefined) {
      bag = { entries: [], owner };
    }
    return bag;
  };

  renderer.effect(compute!, (values, prev) => {
    if (instance === undefined) {
      if (canNativeSlots) {
        const result = bridge.instantiateTemplateSlots!(entry!.id, values, needRetainSlots);
        instance = registerExposedTemplateResult(bridge, spec, entry!, result);
      } else {
        const fb = instantiateTemplateFallbackJs(bridge, spec, values, needRetainSlots);
        instance = fb.exposed;
        slotTargets = fb.slotTargets;
      }
      // Mount any non-primitive initial child slot values (NativeNode, Array, or dynamic Function).
      const slots = spec.s!;
      let childSlotIdx = 0;
      for (let s = 0; s < slots.length; s++) {
        const slot = slots[s]!;
        if (slot.k === undefined) {
          const val = values[s];
          if (!isRenderedTextSlot(val) && !isEmptySlot(val)) {
            const targets = ensureSlotTargets();
            const targetPos = findSlotTargetIndex(spec, slot.i);
            setTemplateSlot(targets[targetPos]!, val, UNSET_SLOT, ensureBag(), childSlotIdx);
          }
          childSlotIdx += 1;
        }
      }
      return;
    }

    const targets = needRetainSlots ? ensureSlotTargets() : [];
    const effectivePrev = skeletonOnly ? EMPTY_PREV_SLOTS : (prev ?? EMPTY_PREV_SLOTS);
    skeletonOnly = false;
    apply!(targets, values, effectivePrev, ensureBag());
  });

  if (instance === undefined) {
    // Compute was pending (<Loading>) or staged in a held lane: materialize skeleton now.
    skeletonOnly = true;
    if (canNativeSlots) {
      const result = bridge.instantiateTemplateSlots!(entry!.id, null, needRetainSlots);
      instance = registerExposedTemplateResult(bridge, spec, entry!, result);
    } else {
      const fb = instantiateTemplateFallbackJs(bridge, spec, null, needRetainSlots);
      instance = fb.exposed;
      slotTargets = fb.slotTargets;
    }
  }

  return instance;
}

export const {
  memo,
  createComponent,
  createElement,
  createTextNode,
  insertNode,
  insert,
  setProp,
  applyRef,
  ref,
} = renderer;

// Solid applies native properties in an untracked callback, which need not run
// with the owner that created the JSX. Resolve lazy projection bindings in that scope.
export const effect: NativeRenderer["effect"] = (compute, apply) => {
  const owner = getOwner();
  renderer.effect(compute, (value, previous) => {
    const prior = propEffectOwner;
    propEffectOwner = owner;
    try {
      return apply(value, previous);
    } finally {
      propEffectOwner = prior;
    }
  });
};

function spreadTracked(
  node: NativeNode,
  props: Parameters<NativeRenderer["spread"]>[1],
  skipChildren?: boolean,
): void {
  const owner = getOwner() ?? propEffectOwner;
  if (owner !== null) spreadOwners.set(node, owner);
  renderer.spread(node, props, skipChildren);
}

export function spread(
  node: NativeNode,
  props:
    | ((NativeElementProps | NativeTextControlProps | NativeFieldProps | ImageProps | VectorProps) &
        InternalProps)
    | Accessor<
        (
          | NativeElementProps
          | NativeTextControlProps
          | NativeFieldProps
          | ImageProps
          | VectorProps
        ) &
          InternalProps
      >,
  skipChildren?: boolean,
): void {
  if (props != null && typeof props === "object" && !Array.isArray(props)) {
    // QuickJS-NG drops getter descriptors from Proxy getOwnPropertyDescriptor traps.
    if ($PROXY in props) {
      if (!skipChildren) {
        spreadTracked(node, props, true);
        if (untrack(() => "children" in props)) {
          renderer.insert(node, () => (props as { children?: NativeChild }).children);
        }
        return;
      }
      spreadTracked(node, props, true);
      return;
    }
    const record = props as Record<string, unknown>;
    const keys = Object.keys(record);
    let hasGetter = false;
    for (const key of keys) {
      if (key !== "children" && Object.getOwnPropertyDescriptor(record, key)?.get !== undefined) {
        hasGetter = true;
        break;
      }
    }
    if (!hasGetter) {
      let bridge: UiBridge | undefined;
      for (const key of keys) {
        if (key === "children") {
          if (!skipChildren) {
            const desc = Object.getOwnPropertyDescriptor(record, "children");
            if (desc?.get !== undefined)
              renderer.insert(node, () => record.children as NativeChild);
            else if (desc?.value !== undefined) renderer.insert(node, desc.value as NativeChild);
          }
          continue;
        }
        const value = record[key];
        if (key === "ref") {
          if (typeof value === "function" || Array.isArray(value)) {
            renderer.ref(
              () => value as ((node: NativeNode) => void) | ((node: NativeNode) => void)[],
              node,
            );
          }
        } else if (value !== undefined) {
          bridge ??= bridgeFor(node);
          setNativePropertyOn(bridge, node, key, value);
        }
      }
      return;
    }
  }
  spreadTracked(node, props, skipChildren);
}

export function flush(): void;
export function flush<T>(fn: () => T): T;
export function flush<T>(fn?: () => T): T | void {
  try {
    return fn ? solidFlush(fn) : solidFlush();
  } catch (error) {
    resetErrorHalt();
    throw error;
  }
}

// Append a trailing channel source inside MergeView so viewOf() sees merged channels directly.
const mergedSources = new WeakMap<object, readonly object[]>();
export function mergeProps<T extends readonly object[]>(...sources: T): MergeSources<T> {
  let inherited: object[] | null = null;
  let offset = 0;
  for (const source of sources) {
    const prior = mergedSources.get(source);
    if (prior) {
      inherited ??= sources.slice(0, offset);
      inherited.push(...prior);
    } else if (inherited) {
      inherited.push(source);
    }
    offset += 1;
  }
  const list = inherited ?? sources;
  let c0 = 0,
    c1 = 0,
    c2 = 0;
  untrack(() => {
    for (const item of list) {
      if ("__zguiClass" in item) c0 += 1;
      if ("__zguiStyle" in item) c1 += 1;
      if ("__zguiInvariantStyle" in item) c2 += 1;
    }
  });
  if (c0 <= 1 && c1 <= 1 && c2 <= 1)
    return renderer.mergeProps(...list) as unknown as MergeSources<T>;
  const originals = [...list];
  const channelOverrides: Record<string, unknown> = {};
  if (c0 > 1) {
    Object.defineProperty(channelOverrides, "__zguiClass", {
      enumerable: true,
      configurable: true,
      get() {
        let joined = "";
        for (const original of originals) {
          const value = Reflect.get(original, "__zguiClass");
          if (value) joined = joined ? `${joined} ${String(value)}` : String(value);
        }
        return joined;
      },
    });
  }
  for (const [count, key] of [
    [c1, "__zguiStyle"],
    [c2, "__zguiInvariantStyle"],
  ] as const) {
    if (count > 1) {
      Object.defineProperty(channelOverrides, key, {
        enumerable: true,
        configurable: true,
        get() {
          const combined: Record<string, unknown> = {};
          for (const original of originals) {
            const value = Reflect.get(original, key);
            if (value) Object.assign(combined, value);
          }
          return combined;
        },
      });
    }
  }
  const result = renderer.mergeProps(...list, channelOverrides);
  mergedSources.set(result, originals);
  return result as unknown as MergeSources<T>;
}

export function render(code: () => NativeChild, root: NativeNode): () => void {
  return mountOwned(() => {
    attachSessionPreferences(tryBridgeFor(root));
    insert(root, code());
  });
}

export function renderRegion(
  code: () => NativeChild,
  root: NativeNode,
  bridge: UiBridge,
): () => void {
  rememberBridge(root, bridge);
  return mountOwned(
    () =>
      provideRegion(bridge, () => {
        attachSessionPreferences(bridge);
        insert(root, code());
      }),
    () => bridge.clearRoot(root),
    "region",
    bridge,
  );
}

export function mountOwned(
  mount: () => void,
  clear?: () => void,
  scope: "root" | "region" = "root",
  clearedBridge?: UiBridge,
): () => void {
  let disposeRoot: (() => void) | undefined;
  let disposed = false;

  function dispose() {
    if (disposed) return;
    disposed = true;
    const errors: unknown[] = [];
    try {
      disposeRoot?.();
      // Region cleanup runs under the host disposal fence; leave other owners' jobs to the host.
      if (scope === "root") flush();
    } catch (error) {
      errors.push(error);
    } finally {
      resetErrorHalt();
    }
    try {
      if (clear !== undefined) {
        // Invalidate before bridge.clearRoot so re-entrant geometry callbacks observe committed
        // native state and a caught post-commit throw never retains pre-clear parents.
        if (clearedBridge !== undefined) invalidateAllParents(clearedBridge);
        clear();
      }
    } catch (error) {
      errors.push(error);
    }
    if (errors.length === 1) throw errors[0];
    if (errors.length > 1) throw new AggregateError(errors, "Application cleanup failed");
  }

  try {
    // Own the root directly: Universal.render cannot return its disposer if mount throws.
    createRoot(dispose => {
      disposeRoot = dispose;
      mount();
    });
    flush();
  } catch (error) {
    try {
      dispose();
    } catch (cleanupError) {
      throw new AggregateError([error, cleanupError], "Application mount and cleanup failed");
    }
    throw error;
  }
  return dispose;
}

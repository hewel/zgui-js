import { createRenderer } from "@solidjs/universal";
import { $PROXY, createRoot, flush as solidFlush, resetErrorHalt, untrack } from "#solid";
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
import { invalidateTreeOrder } from "../tree-order.js";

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

const wiredEventInvokers = new WeakSet<UiBridge>();
const compiledTemplates = new WeakMap<UiBridge, WeakMap<object, number>>();
const knownParents = new WeakMap<UiBridge, ParentCacheState>();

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

// Resolve the bridge at invocation, so module preflight never allocates native nodes.
const renderer = createNativeRenderer({
  createElement: (tag, staticProps) => {
    const bridge = bridgeFor();
    const tagId = TAG_IDS[tag];
    if (
      staticProps !== undefined &&
      tagId !== undefined &&
      bridge.createElementWithProps !== undefined &&
      ensureEventInvoker(bridge)
    ) {
      const node = rememberBridge(bridge.createElementWithProps(tagId, staticProps), bridge);
      rememberParent(bridge, node, null);
      return node;
    }
    const raw =
      tagId !== undefined && bridge.createElementId !== undefined
        ? bridge.createElementId(tagId)
        : bridge.createElement(tag);
    const node = rememberBridge(raw, bridge);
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

export interface StaticTemplateSpec {
  readonly n: readonly StaticTemplateNode[];
  readonly e: readonly number[];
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
    (staticProps === undefined || ensureEventInvoker(bridge))
  ) {
    const node = rememberBridge(
      bridge.createElementWithText(tagId, staticProps ?? null, str),
      bridge,
    );
    rememberParent(bridge, node, null);
    invalidateTreeOrder();
    return node;
  }
  const raw =
    tagId !== undefined && bridge.createElementId !== undefined
      ? bridge.createElementId(tagId)
      : bridge.createElement(tag);
  const node = rememberBridge(raw, bridge);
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

/** Compiler-private helper instantiating an immutable static subtree descriptor on the active bridge. */
export function instantiateTemplate(spec: StaticTemplateSpec): NativeNode | NativeNode[] {
  const bridge = bridgeFor();
  if (bridge.compileTemplate !== undefined && bridge.instantiateTemplate !== undefined) {
    let bySpec = compiledTemplates.get(bridge);
    if (bySpec === undefined) {
      bySpec = new WeakMap();
      compiledTemplates.set(bridge, bySpec);
    }
    let templateId = bySpec.get(spec);
    if (templateId === undefined) {
      templateId = bridge.compileTemplate(spec);
      bySpec.set(spec, templateId);
    }
    const result = bridge.instantiateTemplate(templateId);
    if (Array.isArray(result)) {
      const exposedByIndex = new Map<number, NativeNode>();
      for (let i = 0; i < result.length; i++) {
        const exposedNode = rememberBridge(result[i]!, bridge);
        exposedByIndex.set(spec.e[i]!, exposedNode);
      }
      for (let i = 0; i < result.length; i++) {
        const nodeIdx = spec.e[i]!;
        const parentIdx = spec.n[nodeIdx]!.p;
        if (parentIdx === -1) {
          rememberParent(bridge, result[i]!, null);
        } else {
          const parentNode = exposedByIndex.get(parentIdx);
          if (parentNode !== undefined) {
            rememberParent(bridge, result[i]!, parentNode);
          }
        }
      }
    } else {
      rememberBridge(result, bridge);
      const nodeIdx = spec.e[0];
      if (nodeIdx !== undefined && spec.n[nodeIdx]!.p === -1) {
        rememberParent(bridge, result, null);
      }
    }
    invalidateTreeOrder();
    return result;
  }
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
  invalidateTreeOrder();
  if (spec.e.length === 1) {
    return created[spec.e[0]!]!;
  }
  const exposed: NativeNode[] = new Array(spec.e.length);
  for (let i = 0; i < spec.e.length; i++) {
    exposed[i] = created[spec.e[i]!]!;
  }
  return exposed;
}

export const {
  effect,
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
        renderer.spread(node, props, true);
        if (untrack(() => "children" in props)) {
          renderer.insert(node, () => (props as { children?: NativeChild }).children);
        }
        return;
      }
      renderer.spread(node, props, true);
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
  renderer.spread(node, props, skipChildren);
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

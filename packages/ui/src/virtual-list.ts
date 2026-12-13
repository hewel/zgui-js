import { For, createEffect, createMemo, createSignal, omit, onCleanup, untrack } from "#solid";
import { createElement, mergeProps, setProp, spread } from "./renderer/index.js";
import { append, exclusiveSlot, slot, withDefaults } from "./components/shared.js";
import { callHandler } from "./components/state.js";
import { bridgeFor, tryBridgeFor } from "./host.js";
import {
  attachGeometry,
  findNearestScrollAncestor,
  getReducedMotion,
  observeGeometry,
  observeRowHeight,
  observeSectionScrollInput,
  readSectionPlacement,
  scrollTo,
  type SectionPlacement,
} from "./nodes.js";
import { createDelay } from "./timers.js";
import { trackTreeOrder } from "./tree-order.js";
import type {
  Accessor,
  NativeChild,
  NativeElementProps,
  NativeFocusEvent,
  NativeNode,
  NativeNodeTarget,
  NativePointerDownEvent,
  NativeScrollPosition,
  NativeStyle,
  NativeWheelEvent,
  ScrollBehavior,
} from "./types.js";

/**
 * Maximum CSS height of a virtualized container before scroll coordinates compress.
 *
 * Matches upstream `zgui_ui::virtualize::MAX_EXTENT`: well below the ~16M CSS px `f32` integer
 * precision cliff and `i32` device-pixel damage bounds at HiDPI scales.
 */
const MAX_EXTENT = 4_000_000;

const RADIX_BITS = 11;
const RADIX_BUCKETS = 1 << RADIX_BITS;
const RADIX_MASK = RADIX_BUCKETS - 1;
const MAX_SORT_COUNT = 0xffff_ffff;
// Larger inputs remain supported by the JS path outside the native scratch budget.
const MAX_NATIVE_SORT_COUNT = 8 * 1024 * 1024;

const LITTLE_ENDIAN = /*#__PURE__*/ (() => {
  const probe = new Uint16Array(1);
  probe[0] = 1;
  return new Uint8Array(probe.buffer)[0] === 1;
})();

export type VirtualScrollAlign = "auto" | "start" | "center" | "end";

export interface VirtualScrollToIndexOptions {
  readonly align?: VirtualScrollAlign | undefined;
  readonly behavior?: ScrollBehavior | undefined;
}

export interface VirtualListController {
  /** Scroll the list/grid so the item at `index` (clamped to valid range) is aligned in view. */
  scrollToIndex(index: number, options?: VirtualScrollToIndexOptions): void;
}

/** Lazy random-access data source avoiding million-element JS array materialization. */
export interface VirtualItemSource<T> {
  readonly length: number;
  readonly itemAt: (index: number) => T;
}

/** Numeric typed arrays directly virtualizable without boxing into a JS `number[]`. */
export type VirtualTypedArray =
  | Int8Array
  | Uint8Array
  | Uint8ClampedArray
  | Int16Array
  | Uint16Array
  | Int32Array
  | Uint32Array
  | Float32Array
  | Float64Array;

/** Supported eager or lazy data collections for `VirtualList` and `VirtualGrid`. */
export type VirtualCollection<T> =
  | readonly T[]
  | VirtualItemSource<T>
  | ([T] extends [number] ? VirtualTypedArray : never);

/** Data-source props: pass `each` (array, typed array, or lazy source) or `count` (+ optional `itemAt`). */
export type VirtualSourceProps<T> =
  | {
      /** Array, typed array, or lazy `{ length, itemAt(index) }` collection to virtualize. */
      readonly each: VirtualCollection<T>;
      readonly count?: never;
      readonly itemAt?: never;
    }
  | {
      /** Total item count for lazy virtualization without materializing an array. */
      readonly count: number;
      /** Lazy item reader for `0 <= index < count`. */
      readonly itemAt: (index: number) => T;
      readonly each?: never;
    }
  | ([T] extends [number]
      ? {
          /** Total item count for lazy index-only virtualization (`0 .. count - 1`). */
          readonly count: number;
          readonly itemAt?: ((index: number) => T) | undefined;
          readonly each?: never;
        }
      : never);

export type VirtualSortDirection = "asc" | "desc";

export interface VirtualSortOptions {
  /** Sort order: `"asc"` (default) or `"desc"`. Tie order is always stable by original index. */
  readonly direction?: VirtualSortDirection | undefined;
  /** Optional reusable output buffer (`length >= count`) to avoid allocation across re-sorts. */
  readonly out?: Uint32Array | undefined;
}

/** Construct a validated lazy `{ length, itemAt }` data source for `VirtualList` or `VirtualGrid`. */
export function createVirtualItems<T>(
  length: number,
  itemAt: (index: number) => T,
): VirtualItemSource<T> {
  validateCount(length, "createVirtualItems length");
  if (typeof itemAt !== "function") {
    throw new TypeError("createVirtualItems itemAt must be a function");
  }
  return { length, itemAt };
}

/**
 * Stably sort row indices `[0, count)` by numeric key without comparator callbacks.
 */
export function sortVirtualIndices(
  count: number,
  keys: ArrayLike<number> | ((index: number) => number),
  options?: VirtualSortOptions,
): Uint32Array {
  if (!Number.isInteger(count) || count < 0 || count > MAX_SORT_COUNT) {
    throw new RangeError("sortVirtualIndices count must be an integer in [0, 4294967295]");
  }
  const direction = options?.direction ?? "asc";
  if (direction !== "asc" && direction !== "desc") {
    throw new TypeError(`unsupported sortVirtualIndices direction: ${String(direction)}`);
  }
  let out: Uint32Array | undefined;
  if (options?.out !== undefined) {
    if (!(options.out instanceof Uint32Array) || options.out.length < count) {
      throw new RangeError("sortVirtualIndices out must be a Uint32Array with length >= count");
    }
    out = options.out.length === count ? options.out : options.out.subarray(0, count);
  }

  const descending = direction === "desc";
  const native =
    count >= 64 &&
    count <= MAX_NATIVE_SORT_COUNT &&
    (!out || isFixedArrayBuffer(out.buffer)) &&
    tryBridgeFor()?.sortNumericIndices;
  if (native) {
    if (keys instanceof Int32Array || keys instanceof Uint32Array || keys instanceof Float64Array) {
      // The JS path snapshots keys before writing, including in-place permutations
      // and views over shared or resizable buffers.
      if (
        isFixedArrayBuffer(keys.buffer) &&
        (!out ||
          keys.buffer !== out.buffer ||
          out.byteOffset >= keys.byteOffset + count * keys.BYTES_PER_ELEMENT ||
          keys.byteOffset >= out.byteOffset + out.byteLength)
      ) {
        return native(count, keys, descending, out);
      }
    } else {
      const packed = new Float64Array(count);
      if (typeof keys === "function") {
        for (let i = 0; i < count; i += 1) packed[i] = keys(i);
      } else {
        checkArrayKeys(keys, count);
        for (let i = 0; i < count; i += 1) packed[i] = keys[i]!;
      }
      return native(count, packed, descending, out);
    }
  }

  out ??= new Uint32Array(count);
  if (count <= 1) {
    if (count === 1) out[0] = 0;
    return out;
  }

  if (keys instanceof Int32Array || keys instanceof Uint32Array) {
    if (keys.length < count) {
      throw new RangeError("sortVirtualIndices keys length must be >= count");
    }
    let min = keys[0]!;
    let max = min;
    for (let i = 1; i < count; i += 1) {
      const v = keys[i]!;
      if (v < min) min = v;
      else if (v > max) max = v;
    }
    if (min === max) {
      fillIdentity(out, count);
      return out;
    }
    const uKeys = new Uint32Array(count);
    if (descending) {
      for (let i = 0; i < count; i += 1) uKeys[i] = (max - keys[i]!) >>> 0;
    } else {
      for (let i = 0; i < count; i += 1) uKeys[i] = (keys[i]! - min) >>> 0;
    }
    radixSortU32(count, uKeys, out);
    return out;
  }

  const rawKeys = new Float64Array(count);
  let allIntegers = true;
  let min = Infinity;
  let max = -Infinity;
  if (typeof keys === "function") {
    for (let i = 0; i < count; i += 1) {
      const v = keys(i);
      rawKeys[i] = v;
      if (allIntegers) {
        if (Number.isInteger(v)) {
          if (v < min) min = v;
          if (v > max) max = v;
        } else {
          allIntegers = false;
        }
      }
    }
  } else {
    checkArrayKeys(keys, count);
    for (let i = 0; i < count; i += 1) {
      const v = keys[i]!;
      rawKeys[i] = v;
      if (allIntegers) {
        if (Number.isInteger(v)) {
          if (v < min) min = v;
          if (v > max) max = v;
        } else {
          allIntegers = false;
        }
      }
    }
  }

  if (allIntegers && max - min <= MAX_SORT_COUNT) {
    if (min === max) {
      fillIdentity(out, count);
      return out;
    }
    const uKeys = new Uint32Array(count);
    if (descending) {
      for (let i = 0; i < count; i += 1) uKeys[i] = (max - rawKeys[i]!) >>> 0;
    } else {
      for (let i = 0; i < count; i += 1) uKeys[i] = (rawKeys[i]! - min) >>> 0;
    }
    radixSortU32(count, uKeys, out);
    return out;
  }

  radixSortF64(count, rawKeys, descending, out);
  return out;
}

function isFixedArrayBuffer(buffer: ArrayBufferLike): boolean {
  return (
    buffer instanceof ArrayBuffer && !(buffer as ArrayBuffer & { resizable?: boolean }).resizable
  );
}

function checkArrayKeys(keys: ArrayLike<number>, count: number): void {
  if (keys === null || typeof keys !== "object" || typeof keys.length !== "number") {
    throw new TypeError("sortVirtualIndices keys must be a function or ArrayLike<number>");
  }
  if (keys.length < count) {
    throw new RangeError("sortVirtualIndices keys length must be >= count");
  }
}

function fillIdentity(out: Uint32Array, count: number): void {
  for (let i = 0; i < count; i += 1) out[i] = i;
}

function radixSortU32(count: number, uKeys: Uint32Array, out: Uint32Array): void {
  const hist0 = new Uint32Array(RADIX_BUCKETS);
  const hist1 = new Uint32Array(RADIX_BUCKETS);
  const hist2 = new Uint32Array(RADIX_BUCKETS);
  for (let i = 0; i < count; i += 1) {
    const k = uKeys[i]!;
    hist0[k & RADIX_MASK]! += 1;
    hist1[(k >>> 11) & RADIX_MASK]! += 1;
    hist2[k >>> 22]! += 1;
  }

  const passes: { readonly shift: number; readonly hist: Uint32Array }[] = [];
  if (!isSingleBucket(hist0, count)) passes.push({ shift: 0, hist: hist0 });
  if (!isSingleBucket(hist1, count)) passes.push({ shift: 11, hist: hist1 });
  if (!isSingleBucket(hist2, count)) passes.push({ shift: 22, hist: hist2 });

  if (passes.length === 0) {
    fillIdentity(out, count);
    return;
  }

  const tmp = passes.length > 1 ? new Uint32Array(count) : null;
  let src: Uint32Array | null = null;
  for (let p = 0; p < passes.length; p += 1) {
    const remainingAfter = passes.length - 1 - p;
    const dst = remainingAfter % 2 === 0 ? out : tmp!;
    const { shift, hist } = passes[p]!;
    prefixOffsets(hist);
    if (src === null) {
      for (let i = 0; i < count; i += 1) {
        const b = (uKeys[i]! >>> shift) & RADIX_MASK;
        const pos = hist[b]!;
        hist[b] = pos + 1;
        dst[pos] = i;
      }
    } else {
      for (let i = 0; i < count; i += 1) {
        const id = src[i]!;
        const b = (uKeys[id]! >>> shift) & RADIX_MASK;
        const pos = hist[b]!;
        hist[b] = pos + 1;
        dst[pos] = id;
      }
    }
    src = dst;
  }
}

function radixSortF64(
  count: number,
  rawKeys: Float64Array,
  descending: boolean,
  out: Uint32Array,
): void {
  const loKeys = new Uint32Array(count);
  const hiKeys = new Uint32Array(count);
  const words = new Uint32Array(rawKeys.buffer, rawKeys.byteOffset, count * 2);
  const loOffset = LITTLE_ENDIAN ? 0 : 1;
  const hiOffset = LITTLE_ENDIAN ? 1 : 0;

  const h0 = new Uint32Array(RADIX_BUCKETS);
  const h1 = new Uint32Array(RADIX_BUCKETS);
  const h2 = new Uint32Array(RADIX_BUCKETS);
  const h3 = new Uint32Array(RADIX_BUCKETS);
  const h4 = new Uint32Array(RADIX_BUCKETS);
  const h5 = new Uint32Array(RADIX_BUCKETS);

  for (let i = 0; i < count; i += 1) {
    const v = rawKeys[i]!;
    let lo: number;
    let hi: number;
    if (Number.isNaN(v)) {
      lo = 0xffff_ffff;
      hi = 0xffff_ffff;
    } else {
      if (v === 0) rawKeys[i] = 0;
      const loWord = words[i * 2 + loOffset]!;
      const hiWord = words[i * 2 + hiOffset]!;
      if ((hiWord & 0x8000_0000) !== 0) {
        lo = ~loWord >>> 0;
        hi = ~hiWord >>> 0;
      } else {
        lo = loWord >>> 0;
        hi = (hiWord ^ 0x8000_0000) >>> 0;
      }
      if (descending) {
        lo = ~lo >>> 0;
        hi = ~hi >>> 0;
      }
    }
    loKeys[i] = lo;
    hiKeys[i] = hi;
    h0[lo & RADIX_MASK]! += 1;
    h1[(lo >>> 11) & RADIX_MASK]! += 1;
    h2[lo >>> 22]! += 1;
    h3[hi & RADIX_MASK]! += 1;
    h4[(hi >>> 11) & RADIX_MASK]! += 1;
    h5[hi >>> 22]! += 1;
  }

  const allPasses: {
    readonly words: Uint32Array;
    readonly shift: number;
    readonly hist: Uint32Array;
  }[] = [
    { words: loKeys, shift: 0, hist: h0 },
    { words: loKeys, shift: 11, hist: h1 },
    { words: loKeys, shift: 22, hist: h2 },
    { words: hiKeys, shift: 0, hist: h3 },
    { words: hiKeys, shift: 11, hist: h4 },
    { words: hiKeys, shift: 22, hist: h5 },
  ];
  const passes = allPasses.filter(p => !isSingleBucket(p.hist, count));
  if (passes.length === 0) {
    fillIdentity(out, count);
    return;
  }

  const tmp = passes.length > 1 ? new Uint32Array(count) : null;
  let src: Uint32Array | null = null;
  for (let p = 0; p < passes.length; p += 1) {
    const remainingAfter = passes.length - 1 - p;
    const dst = remainingAfter % 2 === 0 ? out : tmp!;
    const { words: keyWords, shift, hist } = passes[p]!;
    prefixOffsets(hist);
    if (src === null) {
      for (let i = 0; i < count; i += 1) {
        const b = (keyWords[i]! >>> shift) & RADIX_MASK;
        const pos = hist[b]!;
        hist[b] = pos + 1;
        dst[pos] = i;
      }
    } else {
      for (let i = 0; i < count; i += 1) {
        const id = src[i]!;
        const b = (keyWords[id]! >>> shift) & RADIX_MASK;
        const pos = hist[b]!;
        hist[b] = pos + 1;
        dst[pos] = id;
      }
    }
    src = dst;
  }
}

function isSingleBucket(hist: Uint32Array, count: number): boolean {
  for (let i = 0; i < hist.length; i += 1) {
    const c = hist[i]!;
    if (c !== 0) return c === count;
  }
  return true;
}

function prefixOffsets(hist: Uint32Array): void {
  let sum = 0;
  for (let i = 0; i < hist.length; i += 1) {
    const c = hist[i]!;
    hist[i] = sum;
    sum += c;
  }
}

/** Use a fixed stride, or measure mounted rows starting from an estimated height. */
export type VirtualListRowSizing =
  | { readonly itemHeight: number; readonly estimatedItemHeight?: never }
  | { readonly itemHeight?: never; readonly estimatedItemHeight: number };

export interface VirtualListFixedRowSizing {
  readonly itemHeight: number;
  readonly estimatedItemHeight?: never;
}

export interface VirtualListCommonProps extends Omit<NativeElementProps, "children"> {
  /** Vertical gap between rows in logical pixels (default 0). */
  readonly gap?: number | undefined;
  /** Extra rows mounted above and below the visible scrollport (default 3). */
  readonly overscan?: number | undefined;
  /** Fallback scrollport height before first layout observation (default 480). */
  readonly initialHeight?: number | undefined;
  /** Optional imperative handle callback receiving `{ scrollToIndex }`. */
  readonly controller?: ((handle: VirtualListController) => void) | undefined;
  /** Optional fallback rendered when the data source is empty. */
  readonly fallback?: NativeChild | undefined;
}

export type VirtualListBaseProps<T> = VirtualListCommonProps & VirtualSourceProps<T>;

interface VirtualListIdentity<T> extends VirtualListCommonProps {
  readonly keyed?: true | undefined;
  /** Row renderer receiving the item and its 0-based index. */
  readonly children: (item: T, index: Accessor<number>) => NativeChild;
}

interface VirtualListKeyed<T> extends VirtualListCommonProps {
  /** Stable key extractor; matches Solid `<For keyed={...}>` and passes an item accessor to `children`. */
  readonly keyed: (item: T) => unknown;
  /** Row renderer receiving a reactive item accessor and its 0-based index. */
  readonly children: (item: Accessor<T>, index: Accessor<number>) => NativeChild;
}

interface VirtualListSlot<T> extends VirtualListCommonProps {
  /**
   * Recycle fixed-height row subtrees by modulo window slot across large scroll jumps,
   * preserving logical DOM order, active focus safety, and empty-list shrink safety.
   */
  readonly keyed: "slot";
  /** Row renderer receiving a reactive item accessor and its 0-based index. */
  readonly children: (item: Accessor<T>, index: Accessor<number>) => NativeChild;
}

export type VirtualListIdentityProps<T> = VirtualListIdentity<T> &
  VirtualSourceProps<T> &
  VirtualListRowSizing;
export type VirtualListKeyedProps<T> = VirtualListKeyed<T> &
  VirtualSourceProps<T> &
  VirtualListRowSizing;
export type VirtualListSlotProps<T> = VirtualListSlot<T> &
  VirtualSourceProps<T> &
  VirtualListFixedRowSizing;

export type VirtualListProps<T> =
  | VirtualListIdentityProps<T>
  | VirtualListKeyedProps<T>
  | VirtualListSlotProps<T>;

export interface VirtualSectionCommonProps extends VirtualListCommonProps {
  /** `<scroll>` ancestor in the same Portal (if any); omit to discover the nearest one. */
  readonly scrollElement?: NativeNodeTarget | null | undefined;
}

interface VirtualSectionIdentity<T> extends VirtualSectionCommonProps {
  readonly keyed?: true | undefined;
  /** Row renderer receiving the item and its 0-based index. */
  readonly children: (item: T, index: Accessor<number>) => NativeChild;
}

interface VirtualSectionKeyed<T> extends VirtualSectionCommonProps {
  /** Stable key extractor; matches Solid `<For keyed={...}>` and passes an item accessor to `children`. */
  readonly keyed: (item: T) => unknown;
  /** Row renderer receiving a reactive item accessor and its 0-based index. */
  readonly children: (item: Accessor<T>, index: Accessor<number>) => NativeChild;
}

interface VirtualSectionSlot<T> extends VirtualSectionCommonProps {
  /** Recycle fixed-height row subtrees by window slot across large scroll jumps. */
  readonly keyed: "slot";
  /** Row renderer receiving a reactive item accessor and its 0-based index. */
  readonly children: (item: Accessor<T>, index: Accessor<number>) => NativeChild;
}

export type VirtualSectionIdentityProps<T> = VirtualSectionIdentity<T> &
  VirtualSourceProps<T> &
  VirtualListRowSizing;
export type VirtualSectionKeyedProps<T> = VirtualSectionKeyed<T> &
  VirtualSourceProps<T> &
  VirtualListRowSizing;
export type VirtualSectionSlotProps<T> = VirtualSectionSlot<T> &
  VirtualSourceProps<T> &
  VirtualListFixedRowSizing;

export type VirtualSectionProps<T> =
  | VirtualSectionIdentityProps<T>
  | VirtualSectionKeyedProps<T>
  | VirtualSectionSlotProps<T>;

export interface VirtualGridCommonProps extends Omit<NativeElementProps, "children"> {
  /** Fixed row height in logical pixels (must be finite and positive). */
  readonly itemHeight: number;
  /** Fixed number of columns per row (takes precedence over `minColumnWidth`). */
  readonly columns?: number | undefined;
  /** Minimum column width in logical pixels used to auto-fit columns to scrollport width (default 140). */
  readonly minColumnWidth?: number | undefined;
  /** Horizontal and vertical gap between cells in logical pixels (default 0). */
  readonly gap?: number | undefined;
  /** Extra rows mounted above and below the visible scrollport (default 2). */
  readonly overscan?: number | undefined;
  /** Fallback scrollport width before first layout observation (default 640). */
  readonly initialWidth?: number | undefined;
  /** Fallback scrollport height before first layout observation (default 480). */
  readonly initialHeight?: number | undefined;
  /** Optional imperative handle callback receiving `{ scrollToIndex }`. */
  readonly controller?: ((handle: VirtualListController) => void) | undefined;
  /** Optional fallback rendered when the data source is empty. */
  readonly fallback?: NativeChild | undefined;
}

export type VirtualGridBaseProps<T> = VirtualGridCommonProps & VirtualSourceProps<T>;

export type VirtualGridIdentityProps<T> = VirtualGridCommonProps &
  VirtualSourceProps<T> & {
    readonly keyed?: true | undefined;
    /** Cell renderer receiving the item and its 0-based index. */
    readonly children: (item: T, index: Accessor<number>) => NativeChild;
  };

export type VirtualGridKeyedProps<T> = VirtualGridCommonProps &
  VirtualSourceProps<T> & {
    /** Stable key extractor; matches Solid `<For keyed={...}>` and passes an item accessor to `children`. */
    readonly keyed: (item: T) => unknown;
    /** Cell renderer receiving a reactive item accessor and its 0-based index. */
    readonly children: (item: Accessor<T>, index: Accessor<number>) => NativeChild;
  };

export type VirtualGridProps<T> = VirtualGridIdentityProps<T> | VirtualGridKeyedProps<T>;

interface ResolvedSource<T> {
  readonly length: number;
  at(index: number): T;
  slice(start: number, end: number): readonly T[];
}

function validatePositive(value: number, name: string): number {
  if (!Number.isFinite(value) || value <= 0) {
    throw new RangeError(`${name} must be a finite positive number`);
  }
  return value;
}

function validateNonNegative(value: number, name: string): number {
  if (!Number.isFinite(value) || value < 0) {
    throw new RangeError(`${name} must be a finite non-negative number`);
  }
  return value;
}

function validateCount(value: number, name: string): number {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new RangeError(`${name} must be a non-negative safe integer`);
  }
  return value;
}

function validateOverscan(value: number): number {
  if (!Number.isInteger(value) || value < 0) {
    throw new RangeError("VirtualList overscan must be a non-negative integer");
  }
  return value;
}

function sliceViaAt<T>(
  length: number,
  at: (index: number) => T,
  start: number,
  end: number,
): readonly T[] {
  const from = Math.max(0, Math.min(length, start));
  const to = Math.max(from, Math.min(length, end));
  const size = to - from;
  const out = new Array<T>(size);
  for (let i = 0; i < size; i += 1) {
    out[i] = at(from + i);
  }
  return out;
}

function resolveSource<T>(
  props: {
    readonly each?: VirtualCollection<T> | undefined;
    readonly count?: number | undefined;
    readonly itemAt?: ((index: number) => T) | undefined;
  },
  ownerName: string,
): ResolvedSource<T> {
  const each = props.each;
  const count = props.count;
  const hasEach = each !== undefined;
  const hasCount = count !== undefined;
  if (hasEach === hasCount) {
    throw new TypeError(`${ownerName} requires exactly one of each or count`);
  }
  if (hasCount) {
    const length = validateCount(count, `${ownerName} count`);
    const itemAt = props.itemAt;
    if (itemAt !== undefined && typeof itemAt !== "function") {
      throw new TypeError(`${ownerName} itemAt must be a function`);
    }
    const at = itemAt ?? ((index: number) => index as unknown as T);
    return {
      length,
      at,
      slice: (start, end) => sliceViaAt(length, at, start, end),
    };
  }

  if (Array.isArray(each)) {
    const arr = each as readonly T[];
    return {
      length: arr.length,
      at: index => arr[index]!,
      slice: (start, end) => arr.slice(start, end),
    };
  }
  if (
    each !== null &&
    typeof each === "object" &&
    !ArrayBuffer.isView(each) &&
    "itemAt" in each &&
    typeof (each as VirtualItemSource<T>).itemAt === "function"
  ) {
    const lazy = each as VirtualItemSource<T>;
    const length = validateCount(lazy.length, `${ownerName} each.length`);
    const at = (index: number): T => lazy.itemAt(index);
    return {
      length,
      at,
      slice: (start, end) => sliceViaAt(length, at, start, end),
    };
  }
  if (
    each !== null &&
    typeof each === "object" &&
    typeof (each as ArrayLike<T>).length === "number"
  ) {
    const like = each as ArrayLike<T>;
    const length = validateCount(like.length, `${ownerName} each.length`);
    const at = (index: number): T => like[index]!;
    return {
      length,
      at,
      slice: (start, end) => sliceViaAt(length, at, start, end),
    };
  }
  throw new TypeError(`${ownerName} each must be an array, ArrayLike, or VirtualItemSource`);
}

function compressedSpans(
  fullHeight: number,
  viewportHeight: number,
): { scrolled: number; covered: number } {
  const port = Math.max(0, viewportHeight);
  const scrolled = Math.max(1, MAX_EXTENT - port);
  const covered = Math.max(0, fullHeight - port);
  return { scrolled, covered };
}

function physicalToLogical(offset: number, fullHeight: number, viewportHeight: number): number {
  const clampedOffset = Math.max(0, offset);
  if (fullHeight <= MAX_EXTENT) {
    return Math.min(clampedOffset, Math.max(0, fullHeight - viewportHeight));
  }
  const { scrolled, covered } = compressedSpans(fullHeight, viewportHeight);
  if (covered <= 0) return 0;
  return Math.min(1, Math.max(0, clampedOffset / scrolled)) * covered;
}

function logicalToPhysical(
  logicalOffset: number,
  fullHeight: number,
  viewportHeight: number,
): number {
  const covered = Math.max(0, fullHeight - viewportHeight);
  const clamped = Math.min(Math.max(0, logicalOffset), covered);
  if (fullHeight <= MAX_EXTENT) return clamped;
  if (covered <= 0) return 0;
  const { scrolled } = compressedSpans(fullHeight, viewportHeight);
  return (clamped / covered) * scrolled;
}

function compressedOffsets(
  scrollTop: number,
  fullHeight: number,
  viewportHeight: number,
  before: number,
  within: number,
  bodyHeight: number,
): { lead: number; trail: number } {
  const { scrolled } = compressedSpans(fullHeight, viewportHeight);
  const offset = Math.min(Math.max(0, scrollTop), scrolled);
  const lead = offset - before - within;
  const trail = MAX_EXTENT - bodyHeight - lead;
  return { lead, trail };
}

function alignPhysicalScrollTop(
  rowTop: number,
  rowBottom: number,
  currentScrollTop: number,
  fullHeight: number,
  viewportHeight: number,
  align: VirtualScrollAlign,
): number | null {
  const currentLogical = physicalToLogical(currentScrollTop, fullHeight, viewportHeight);
  const maxLogical = Math.max(0, fullHeight - viewportHeight);
  const logicalTarget = alignScrollTop(
    rowTop,
    rowBottom,
    currentLogical,
    viewportHeight,
    maxLogical,
    align,
  );
  if (logicalTarget === null) return null;
  return logicalToPhysical(logicalTarget, fullHeight, viewportHeight);
}

interface WindowGeometry {
  readonly start: number;
  readonly end: number;
  readonly lead: number;
  readonly trail: number;
  readonly bodyHeight: number;
  readonly compressed: boolean;
}

function computeWindow(
  totalRows: number,
  rowHeight: number,
  gap: number,
  overscan: number,
  scrollTop: number,
  viewportHeight: number,
): WindowGeometry {
  if (totalRows <= 0) {
    return {
      start: 0,
      end: 0,
      lead: 0,
      trail: 0,
      bodyHeight: 0,
      compressed: false,
    };
  }
  const stride = rowHeight + gap;
  const fullHeight = Math.max(0, totalRows * stride - gap);
  const visibleRows = Math.max(1, Math.ceil(viewportHeight / stride)) + 1;

  if (fullHeight > MAX_EXTENT) {
    const position = physicalToLogical(scrollTop, fullHeight, viewportHeight);
    const anchor = Math.min(totalRows - 1, Math.floor(position / stride));
    const start = Math.max(0, anchor - overscan);
    const end = Math.min(totalRows, anchor + visibleRows + overscan);
    const count = end - start;
    const bodyHeight = count > 0 ? count * stride - gap : 0;
    const { lead, trail } = compressedOffsets(
      scrollTop,
      fullHeight,
      viewportHeight,
      (anchor - start) * stride,
      Math.max(0, position - anchor * stride),
      bodyHeight,
    );
    return { start, end, lead, trail, bodyHeight, compressed: true };
  }

  const maxScroll = Math.max(0, fullHeight - viewportHeight);
  const clampedScroll = Math.min(Math.max(0, scrollTop), maxScroll);
  const anchor = Math.min(totalRows - 1, Math.floor(clampedScroll / stride));
  const start = Math.max(0, anchor - overscan);
  const end = Math.min(totalRows, anchor + visibleRows + overscan);
  const count = end - start;
  const bodyHeight = count > 0 ? count * stride - gap : 0;
  const lead = start * stride;
  const trail = (totalRows - end) * stride;
  return { start, end, lead, trail, bodyHeight, compressed: false };
}

function computeTargetScrollTop(
  rowIndex: number,
  totalRows: number,
  rowHeight: number,
  gap: number,
  currentScrollTop: number,
  viewportHeight: number,
  align: VirtualScrollAlign,
): number | null {
  if (totalRows <= 0) return null;
  const stride = rowHeight + gap;
  const fullHeight = Math.max(0, totalRows * stride - gap);
  const rowTop = rowIndex * stride;
  return alignPhysicalScrollTop(
    rowTop,
    rowTop + rowHeight,
    currentScrollTop,
    fullHeight,
    viewportHeight,
    align,
  );
}

function alignScrollTop(
  rowTop: number,
  rowBottom: number,
  currentScrollTop: number,
  viewportHeight: number,
  maxScroll: number,
  align: VirtualScrollAlign,
): number | null {
  let target: number;
  if (align === "start") target = rowTop;
  else if (align === "end") target = rowBottom - viewportHeight;
  else if (align === "center") target = (rowTop + rowBottom - viewportHeight) / 2;
  else if (align === "auto") {
    if (rowTop < currentScrollTop) target = rowTop;
    else if (rowBottom > currentScrollTop + viewportHeight) target = rowBottom - viewportHeight;
    else return null;
  } else {
    throw new TypeError(`unsupported VirtualList scrollToIndex align: ${String(align)}`);
  }
  return Math.max(0, Math.min(maxScroll, target));
}

function paneStyle(lead: number, trail: number, gap: number): NativeStyle {
  const padTop = Math.max(0, lead);
  const padBottom = Math.max(0, trail);
  const marginTop = Math.min(0, lead);
  const marginBottom = Math.min(0, trail);
  return {
    width: "100%",
    ...(gap > 0 ? { gap: `${gap}px` } : {}),
    ...(padTop > 0 ? { paddingTop: `${padTop}px` } : {}),
    ...(padBottom > 0 ? { paddingBottom: `${padBottom}px` } : {}),
    ...(marginTop < 0 ? { marginTop: `${marginTop}px` } : {}),
    ...(marginBottom < 0 ? { marginBottom: `${marginBottom}px` } : {}),
  };
}

/**
 * Memoizes `body`'s CSS box spacer dimensions so sub-row scroll frames with identical `(lead, trail, gap)`
 * allocate zero style objects and cross the native bridge zero times, while preserving `zgui-layout`'s
 * `RigidMoves` fragment translation (avoiding `TransformOverride`'s `Travel::unbounded()` spatial group).
 */
function bindPaneGeometry(
  body: NativeNode,
  geometry: Accessor<WindowGeometry>,
  gap: Accessor<number>,
  extraProps?: NativeElementProps,
): void {
  const boxDims = createMemo(
    () => {
      const g = geometry();
      return { lead: g.lead, trail: g.trail, gap: gap() };
    },
    {
      equals: (prev, next) =>
        prev.lead === next.lead && prev.trail === next.trail && prev.gap === next.gap,
    },
  );

  const styleProp = {
    get style() {
      const d = boxDims();
      return paneStyle(d.lead, d.trail, d.gap);
    },
  };
  spread(body, extraProps ? mergeProps(extraProps, styleProp) : styleProp, true);
}

function renderMappedItems<T>(
  items: Accessor<readonly T[]>,
  startIndex: Accessor<number>,
  keyed: true | ((item: T) => unknown) | undefined,
  renderItem:
    | ((item: T, index: Accessor<number>) => NativeChild)
    | ((item: Accessor<T>, index: Accessor<number>) => NativeChild),
): NativeChild {
  // `@solidjs/signals` `mapArray` checks `fn.length > 1` before allocating per-row index signals
  // and updating every surviving row's index signal on each 1-row window scroll.
  const usesIndex = renderItem.length > 1;
  if (typeof keyed === "function") {
    const renderKeyed = renderItem as (item: Accessor<T>, index: Accessor<number>) => NativeChild;
    const renderKeyedSingle = renderItem as unknown as (item: Accessor<T>) => NativeChild;
    return For<T>({
      get each() {
        return items();
      },
      keyed,
      children: usesIndex
        ? (item, localIndex) => renderKeyed(item, () => startIndex() + localIndex())
        : item => renderKeyedSingle(item),
    });
  }
  const renderIdentity = renderItem as (item: T, index: Accessor<number>) => NativeChild;
  const renderIdentitySingle = renderItem as unknown as (item: T) => NativeChild;
  return For<T>({
    get each() {
      return items();
    },
    children: usesIndex
      ? (item, localIndex) => renderIdentity(item, () => startIndex() + localIndex())
      : item => renderIdentitySingle(item),
  });
}

interface PooledSlot<T> {
  readonly slotId: number;
  rowIndex: number;
  readonly index: Accessor<number>;
  readonly setIndex: (next: number) => void;
  readonly item: Accessor<T>;
  readonly setItem: (next: T) => void;
}

interface SlotFocusTracker {
  currentSlotId: number | null;
  readonly nodeToSlotId: WeakMap<NativeNode, number>;
}

function tagSlotNodes(
  child: NativeChild,
  slotId: number,
  nodeToSlotId: WeakMap<NativeNode, number>,
): NativeChild {
  if (
    child === null ||
    child === undefined ||
    typeof child === "boolean" ||
    typeof child === "string" ||
    typeof child === "number"
  ) {
    return child;
  }
  if (typeof child === "function") {
    return () => tagSlotNodes(child(), slotId, nodeToSlotId);
  }
  if (Array.isArray(child)) {
    const out = new Array<NativeChild>(child.length);
    for (let i = 0; i < child.length; i += 1) {
      out[i] = tagSlotNodes(child[i], slotId, nodeToSlotId);
    }
    return out;
  }
  nodeToSlotId.set(child as NativeNode, slotId);
  return child;
}

function renderSlotPooledItems<T>(
  source: Accessor<ResolvedSource<T>>,
  startIndex: Accessor<number>,
  endIndex: Accessor<number>,
  renderSlot: (item: Accessor<T>, index: Accessor<number>) => NativeChild,
  focusTracker: SlotFocusTracker,
): NativeChild {
  const pool = new Map<number, PooledSlot<T>>();
  let prevSlots: PooledSlot<T>[] = [];
  let nextSlotId = 0;
  const usesIndex = renderSlot.length > 1;
  const renderSingle = renderSlot as unknown as (item: Accessor<T>) => NativeChild;

  onCleanup(() => {
    pool.clear();
    prevSlots = [];
    focusTracker.currentSlotId = null;
  });

  const acquireSlot = (slotId: number, rowIndex: number, value: T): PooledSlot<T> => {
    const existing = pool.get(slotId);
    if (existing !== undefined) {
      existing.rowIndex = rowIndex;
      existing.setItem(value);
      if (usesIndex) existing.setIndex(rowIndex);
      return existing;
    }
    const [itemBox, setItemBox] = createSignal<{ readonly current: T }>({ current: value });
    const [index, setIndex] = createSignal(rowIndex);
    const created: PooledSlot<T> = {
      slotId,
      rowIndex,
      index,
      setIndex,
      item: () => itemBox().current,
      setItem: next => {
        if (!Object.is(untrack(itemBox).current, next)) {
          setItemBox({ current: next });
        }
      },
    };
    pool.set(slotId, created);
    return created;
  };

  const activeSlots = createMemo<readonly PooledSlot<T>[]>(() => {
    const src = source();
    const first = startIndex();
    const last = Math.min(src.length, endIndex());
    const windowLen = Math.max(0, last - first);
    // Shrink-to-empty guard (vizia pattern): clear stale slots without reading out-of-bounds indices.
    if (src.length === 0 || windowLen === 0) {
      pool.clear();
      prevSlots = [];
      focusTracker.currentSlotId = null;
      return [];
    }

    // A focused subtree must not be rebound, even when a sort keeps its index in the window.
    let retiredFocusedSlotId: number | null = null;
    let focusedRow = -1;
    let focusedItem!: T;
    if (focusTracker.currentSlotId !== null) {
      const focusedSlot = pool.get(focusTracker.currentSlotId);
      if (focusedSlot === undefined) {
        focusTracker.currentSlotId = null;
      } else {
        if (focusedSlot.rowIndex >= first && focusedSlot.rowIndex < last) {
          focusedRow = focusedSlot.rowIndex;
          focusedItem = src.at(focusedRow);
        }
        if (focusedRow === -1 || !Object.is(untrack(focusedSlot.item), focusedItem)) {
          retiredFocusedSlotId = focusedSlot.slotId;
          pool.delete(retiredFocusedSlotId);
          focusTracker.currentSlotId = null;
        }
      }
    }

    const keptByRow = new Map<number, PooledSlot<T>>();
    const freeSlots: PooledSlot<T>[] = [];
    for (let i = 0; i < prevSlots.length; i += 1) {
      const prev = prevSlots[i]!;
      if (prev.slotId === retiredFocusedSlotId) continue;
      if (prev.rowIndex >= first && prev.rowIndex < last && !keptByRow.has(prev.rowIndex)) {
        keptByRow.set(prev.rowIndex, prev);
      } else {
        freeSlots.push(prev);
      }
    }

    let freeIndex = 0;
    const claimed = new Set<number>();
    const next = new Array<PooledSlot<T>>(windowLen);
    for (let offset = 0; offset < windowLen; offset += 1) {
      const rowIndex = first + offset;
      const kept = keptByRow.get(rowIndex);
      let slotId: number;
      if (kept !== undefined) {
        slotId = kept.slotId;
      } else if (freeIndex < freeSlots.length) {
        slotId = freeSlots[freeIndex]!.slotId;
        freeIndex += 1;
      } else {
        slotId = nextSlotId;
        nextSlotId += 1;
      }
      claimed.add(slotId);
      next[offset] = acquireSlot(
        slotId,
        rowIndex,
        rowIndex === focusedRow ? focusedItem : src.at(rowIndex),
      );
    }

    // Drop any slot `<For>` is unmounting so disposed slots never retain stale item references.
    if (pool.size !== claimed.size) {
      for (const id of pool.keys()) {
        if (!claimed.has(id)) pool.delete(id);
      }
    }
    prevSlots = next;
    return next;
  });

  return For<PooledSlot<T>>({
    get each() {
      return activeSlots();
    },
    keyed: record => record.slotId,
    children: record => {
      const s = untrack(record);
      const rendered = usesIndex ? renderSlot(s.item, s.index) : renderSingle(s.item);
      return tagSlotNodes(rendered, s.slotId, focusTracker.nodeToSlotId);
    },
  });
}

/** Prefix sums of row strides (including a gap after each row). */
class RowOffsets {
  private readonly sums: Float64Array;
  private readonly firstBit: number;

  constructor(length: number, stride: number, strideAt?: (index: number) => number) {
    this.sums = new Float64Array(length + 1);
    this.firstBit = length > 0 ? 2 ** Math.floor(Math.log2(length)) : 0;
    if (!strideAt) {
      for (let i = 1; i <= length; i++) this.sums[i] = (i & -i) * stride;
      return;
    }
    // Each completed subtotal contributes once to its parent: rebuild in linear time.
    for (let i = 1; i <= length; i++) {
      this.sums[i]! += strideAt(i - 1);
      const parent = i + (i & -i);
      if (parent <= length) this.sums[parent]! += this.sums[i]!;
    }
  }

  add(index: number, delta: number): void {
    for (let i = index + 1; i < this.sums.length; i += i & -i) this.sums[i]! += delta;
  }

  before(count: number): number {
    let sum = 0;
    for (let i = count; i > 0; i -= i & -i) sum += this.sums[i]!;
    return sum;
  }

  at(offset: number): number {
    let count = 0;
    // Find the longest prefix at or below offset by descending the Fenwick tree once.
    for (let bit = this.firstBit; bit > 0; bit >>= 1) {
      const next = count + bit;
      if (next < this.sums.length && this.sums[next]! <= offset) {
        offset -= this.sums[next]!;
        count = next;
      }
    }
    return Math.min(count, this.sums.length - 2);
  }
}

interface MeasuredListModel<T> {
  readonly source: ResolvedSource<T>;
  readonly gap: number;
  readonly estimate: number;
  readonly offsets: RowOffsets;
}

interface MeasuredScrollRequest {
  readonly offsets: RowOffsets;
  readonly index: number;
  readonly align: VirtualScrollAlign;
  readonly smoothTop?: number | undefined;
}

function mountMeasuredList<T>(
  scroller: NativeNode,
  props: VirtualListProps<T>,
  nativeProps: NativeElementProps,
  initialHeight: number,
): NativeNode {
  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewportHeight, setViewportHeight] = createSignal(initialHeight);
  const [version, invalidate] = createSignal(0);
  const realign = createDelay();
  let heights = new Map<unknown, number>();
  const keyedProp = untrack(() => props.keyed);
  if (keyedProp === "slot") {
    throw new TypeError('VirtualList keyed="slot" requires fixed itemHeight');
  }
  const keyed = typeof keyedProp === "function" ? keyedProp : undefined;
  const keyAt = (source: ResolvedSource<T>, index: number) =>
    keyed ? keyed(source.at(index)) : index;
  const model = createMemo<MeasuredListModel<T>>(() => {
    const source = resolveSource(props, "VirtualList");
    const gap = validateNonNegative(props.gap ?? 0, "VirtualList gap");
    const estimate = validatePositive(
      props.estimatedItemHeight!,
      "VirtualList estimatedItemHeight",
    );
    const stride = estimate + gap;
    if (heights.size === 0) {
      return { source, gap, estimate, offsets: new RowOffsets(source.length, stride) };
    }
    const retained = new Map<unknown, number>();
    const offsets = new RowOffsets(source.length, stride, index => {
      const key = keyAt(source, index);
      const height = heights.get(key);
      if (height === undefined) return stride;
      retained.set(key, height);
      return height + gap;
    });
    heights = retained;
    return { source, gap, estimate, offsets };
  });
  let pending: MeasuredScrollRequest | undefined;
  const cancelJump = () => {
    if (!pending) return;
    realign.cancel();
    pending = undefined;
  };
  const fullHeightOf = ({ source, gap, offsets }: MeasuredListModel<T>) =>
    source.length > 0 ? Math.max(0, offsets.before(source.length) - gap) : 0;
  const jump = (top: number, behavior: ScrollBehavior) => {
    if (behavior === "instant" || getReducedMotion()) setScrollTop(top);
    scrollTo(scroller, { top, behavior });
  };
  const target = (
    current: MeasuredListModel<T>,
    index: number,
    align: VirtualScrollAlign,
  ): number | null => {
    const fullHeight = fullHeightOf(current);
    const rowTop = current.offsets.before(index);
    const rowBottom = current.offsets.before(index + 1) - current.gap;
    return alignPhysicalScrollTop(
      rowTop,
      rowBottom,
      scrollTop(),
      fullHeight,
      viewportHeight(),
      align,
    );
  };
  const scheduleRealignment = (request: MeasuredScrollRequest) => {
    // Other rows in this layout can report after the target. Align once after those samples.
    realign.schedule(0, () => {
      if (pending !== request) return;
      pending = undefined;
      const current = model();
      if (current.offsets !== request.offsets) return;
      if (request.smoothTop !== undefined && needsSample(current, request.index)) {
        // The live prefix may have moved the target outside the native glide's final window.
        pending = { offsets: request.offsets, index: request.index, align: request.align };
      }
      const next = target(current, request.index, request.align);
      if (next !== null && next !== scrollTop()) jump(next, "instant");
    });
  };

  spread(
    scroller,
    mergeProps(nativeProps, {
      onWheel(event: NativeWheelEvent) {
        if (callHandler(event, props.onWheel)) cancelJump();
      },
      onPointerDown(event: NativePointerDownEvent) {
        if (callHandler(event, props.onPointerDown)) cancelJump();
      },
    }),
    true,
  );

  observeGeometry(scroller, "scrollPosition", pos => {
    const offset = Math.max(0, pos.offset.y);
    setScrollTop(offset);
    if (pos.scrollport.height > 0) setViewportHeight(pos.scrollport.height);
    const request = pending;
    if (request?.smoothTop !== undefined) {
      // Measurements can change total height before the native animation reaches its destination.
      const limit = Math.max(0, pos.contentSize.height - pos.scrollport.height);
      if (Math.abs(offset - Math.min(request.smoothTop, limit)) <= 1) scheduleRealignment(request);
    }
  });

  const range = createMemo<WindowGeometry>(() => {
    const current = model();
    const { source, gap, offsets } = current;
    if (source.length === 0) {
      return {
        start: 0,
        end: 0,
        lead: 0,
        trail: 0,
        bodyHeight: 0,
        compressed: false,
      };
    }
    version();
    const overscan = validateOverscan(props.overscan ?? 3);
    const port = viewportHeight();
    const fullHeight = fullHeightOf(current);
    if (fullHeight > MAX_EXTENT) {
      const position = physicalToLogical(scrollTop(), fullHeight, port);
      const anchor = offsets.at(position);
      const start = Math.max(0, anchor - overscan);
      const end = Math.min(source.length, offsets.at(position + port) + 1 + overscan);
      const bodyHeight =
        end > start ? Math.max(0, offsets.before(end) - offsets.before(start) - gap) : 0;
      const { lead, trail } = compressedOffsets(
        scrollTop(),
        fullHeight,
        port,
        offsets.before(anchor) - offsets.before(start),
        Math.max(0, position - offsets.before(anchor)),
        bodyHeight,
      );
      return { start, end, lead, trail, bodyHeight, compressed: true };
    }
    const top = Math.min(scrollTop(), Math.max(0, fullHeight - port));
    const start = Math.max(0, offsets.at(top) - overscan);
    const end = Math.min(source.length, offsets.at(top + port) + 1 + overscan);
    const bodyHeight =
      end > start ? Math.max(0, offsets.before(end) - offsets.before(start) - gap) : 0;
    return {
      start,
      end,
      lead: offsets.before(start),
      trail: offsets.before(source.length) - offsets.before(end),
      bodyHeight,
      compressed: false,
    };
  });
  const start = createMemo(() => range().start);
  const end = createMemo(() => range().end);
  const visible = createMemo(() => model().source.slice(start(), end()));
  const hasItems = createMemo(() => model().source.length > 0);
  const isActive = createMemo(() => end() > start());

  const needsSample = (current: MeasuredListModel<T>, row: number) =>
    row < start() || row >= end() || !heights.has(keyAt(current.source, row));
  const onController = untrack(() => props.controller);
  onController?.({
    scrollToIndex(index, options) {
      if (!Number.isFinite(index)) {
        throw new RangeError("VirtualList scrollToIndex index must be a finite number");
      }
      const current = model();
      cancelJump();
      if (current.source.length === 0) return;
      const row = Math.max(0, Math.min(current.source.length - 1, Math.trunc(index)));
      const align = options?.align ?? "auto";
      const top = target(current, row, align);
      const behavior = options?.behavior ?? "instant";
      const smoothTop =
        top !== null && top !== scrollTop() && behavior === "smooth" && !getReducedMotion()
          ? top
          : undefined;
      if (smoothTop !== undefined || needsSample(current, row)) {
        pending = { offsets: current.offsets, index: row, align, smoothTop };
      }
      if (top !== null) jump(top, behavior);
    },
  });

  const measure = (index: Accessor<number>, children: NativeChild) => {
    const row = createElement("column");
    setProp(row, "style", { width: "100%", flexShrink: 0 });
    observeRowHeight(row, height => {
      const current = model();
      const position = index();
      if (position < 0 || position >= current.source.length) return false;
      const key = keyAt(current.source, position);
      const previous = heights.get(key);
      const delta = height - (previous ?? current.estimate);
      if (previous !== height) heights.set(key, height);
      const request = pending?.offsets === current.offsets ? pending : undefined;
      if (delta !== 0) {
        const offset = scrollTop();
        const port = viewportHeight();
        const oldFull = fullHeightOf(current);
        const oldLogical = physicalToLogical(offset, oldFull, port);
        const aboveAnchor =
          request?.smoothTop === undefined && position < current.offsets.at(oldLogical);
        current.offsets.add(position, delta);
        invalidate(value => value + 1);
        if (request?.smoothTop === undefined) {
          const newFull = fullHeightOf(current);
          if (aboveAnchor) {
            jump(logicalToPhysical(oldLogical + delta, newFull, port), "instant");
          } else if (oldFull > MAX_EXTENT || newFull > MAX_EXTENT) {
            // Under compression, changing total height below the anchor shifts the
            // physical-to-logical ratio unless physical scrollTop is remapped to keep
            // the anchor's logical scroll position pinned.
            const targetPhysical = logicalToPhysical(oldLogical, newFull, port);
            if (targetPhysical !== offset) jump(targetPhysical, "instant");
          }
        }
      }
      if (request?.index === position && request.smoothTop === undefined && !realign.pending()) {
        if (delta !== 0) scheduleRealignment(request);
        else cancelJump();
      }
      return delta !== 0;
    });
    slot(row, children);
    return row;
  };
  const body = createElement("column");
  const gap = createMemo(() => model().gap);
  bindPaneGeometry(body, range, gap);
  exclusiveSlot(body, () => {
    if (!hasItems()) return props.fallback ?? null;
    if (!isActive()) return null;
    if (typeof props.keyed === "function") {
      const { keyed: getKey, children } = props;
      return renderMappedItems(
        visible,
        start,
        getKey,
        (item: Accessor<T>, index: Accessor<number>) => measure(index, children(item, index)),
      );
    }
    const children = props.children as (item: T, index: Accessor<number>) => NativeChild;
    return renderMappedItems(
      visible,
      start,
      props.keyed as true | undefined,
      (item: T, index: Accessor<number>) => measure(index, children(item, index)),
    );
  });
  append(scroller, body);
  return scroller;
}

/**
 * Windowed vertical list with fixed-stride or measured rows. Only visible rows plus overscan mount.
 */
export function VirtualList<T = number>(props: VirtualListIdentityProps<T>): NativeNode;
export function VirtualList<T = number>(props: VirtualListKeyedProps<T>): NativeNode;
export function VirtualList<T = number>(props: VirtualListSlotProps<T>): NativeNode;
export function VirtualList<T = number>(props: VirtualListProps<T>): NativeNode;
export function VirtualList<T = number>(props: VirtualListProps<T>): NativeNode {
  const [fixed, estimated, initial] = untrack(
    () => [props.itemHeight, props.estimatedItemHeight, props.initialHeight] as const,
  );
  if ((fixed === undefined) === (estimated === undefined)) {
    throw new TypeError("VirtualList requires exactly one of itemHeight or estimatedItemHeight");
  }
  if (estimated !== undefined) validatePositive(estimated, "VirtualList estimatedItemHeight");
  const initialHeight = validatePositive(initial ?? 480, "VirtualList initialHeight");
  const rest = omit(
    props,
    "each",
    "count",
    "itemAt",
    "itemHeight",
    "estimatedItemHeight",
    "gap",
    "overscan",
    "initialHeight",
    "controller",
    "keyed",
    "fallback",
    "children",
  );
  const scroller = createElement("scroll");
  const nativeProps = mergeProps(rest, withDefaults({ role: "list" as const }, rest));
  if (estimated !== undefined) {
    return mountMeasuredList(scroller, props, nativeProps, initialHeight);
  }
  spread(scroller, nativeProps, true);

  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewportHeight, setViewportHeight] = createSignal(initialHeight);

  observeGeometry(scroller, "scrollPosition", pos => {
    const nextTop = Math.max(0, pos.offset.y);
    if (nextTop !== scrollTop()) setScrollTop(nextTop);
    if (pos.scrollport.height > 0 && pos.scrollport.height !== viewportHeight()) {
      setViewportHeight(pos.scrollport.height);
    }
  });

  const source = createMemo(() => resolveSource(props, "VirtualList"));
  const layoutConfig = createMemo(() => ({
    itemHeight: validatePositive(props.itemHeight!, "VirtualList itemHeight"),
    gap: validateNonNegative(props.gap ?? 0, "VirtualList gap"),
    overscan: validateOverscan(props.overscan ?? 3),
  }));
  const windowGeom = createMemo(() => {
    const { itemHeight, gap, overscan } = layoutConfig();
    return computeWindow(source().length, itemHeight, gap, overscan, scrollTop(), viewportHeight());
  });

  const onController = untrack(() => props.controller);
  onController?.({
    scrollToIndex(index, options) {
      if (!Number.isFinite(index)) {
        throw new RangeError("VirtualList scrollToIndex index must be a finite number");
      }
      const currentSource = source();
      const { itemHeight, gap } = layoutConfig();
      if (currentSource.length === 0) return;
      const clamped = Math.max(0, Math.min(currentSource.length - 1, Math.trunc(index)));
      const targetTop = computeTargetScrollTop(
        clamped,
        currentSource.length,
        itemHeight,
        gap,
        scrollTop(),
        viewportHeight(),
        options?.align ?? "auto",
      );
      if (targetTop === null) return;
      const behavior = options?.behavior ?? "instant";
      if (behavior === "instant" || getReducedMotion()) setScrollTop(targetTop);
      scrollTo(scroller, { top: targetTop, behavior });
    },
  });

  const start = createMemo(() => windowGeom().start);
  const end = createMemo(() => windowGeom().end);
  const gap = createMemo(() => layoutConfig().gap);
  const hasItems = createMemo(() => source().length > 0);

  const body = createElement("column");
  const isSlotPooled = untrack(() => props.keyed === "slot");

  if (isSlotPooled) {
    const focusTracker: SlotFocusTracker = {
      currentSlotId: null,
      nodeToSlotId: new WeakMap(),
    };
    bindPaneGeometry(body, windowGeom, gap, {
      onFocusCapture(event: NativeFocusEvent) {
        const bridge = bridgeFor(body);
        let cur: NativeNode | null = event.target;
        while (cur !== null) {
          const parent: NativeNode | null = bridge.getParentNode(cur) ?? null;
          if (parent === body) {
            focusTracker.currentSlotId = focusTracker.nodeToSlotId.get(cur) ?? null;
            return;
          }
          cur = parent;
        }
        focusTracker.currentSlotId = null;
      },
      onBlurCapture() {
        focusTracker.currentSlotId = null;
      },
    });
    const renderSlot = props.children as (
      item: Accessor<T>,
      index: Accessor<number>,
    ) => NativeChild;
    slot(body, () =>
      hasItems()
        ? renderSlotPooledItems(source, start, end, renderSlot, focusTracker)
        : (props.fallback ?? null),
    );
  } else {
    bindPaneGeometry(body, windowGeom, gap);
    const visibleItems = createMemo<readonly T[]>(() => source().slice(start(), end()));
    slot(body, () =>
      hasItems()
        ? renderMappedItems(
            visibleItems,
            start,
            props.keyed as true | ((item: T) => unknown) | undefined,
            props.children,
          )
        : (props.fallback ?? null),
    );
  }

  append(scroller, body);
  return scroller;
}

interface GridRow<T> {
  readonly rowIndex: number;
  readonly rowStart: number;
  readonly items: readonly T[];
}

/**
 * Windowed 2D grid backed by a native `<scroll>` container and `observeGeometry("scrollPosition")`.
 * Virtualizes by row so grids with hundreds or thousands of tiles stay within JS turn budgets.
 */
export function VirtualGrid<T = number>(props: VirtualGridIdentityProps<T>): NativeNode;
export function VirtualGrid<T = number>(props: VirtualGridKeyedProps<T>): NativeNode;
export function VirtualGrid<T = number>(props: VirtualGridProps<T>): NativeNode {
  const rest = omit(
    props,
    "each",
    "count",
    "itemAt",
    "itemHeight",
    "columns",
    "minColumnWidth",
    "gap",
    "overscan",
    "initialWidth",
    "initialHeight",
    "controller",
    "keyed",
    "fallback",
    "children",
  );
  const scroller = createElement("scroll");
  spread(scroller, mergeProps(rest, withDefaults({ role: "grid" as const }, rest)), true);

  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewportWidth, setViewportWidth] = createSignal(
    validatePositive(props.initialWidth ?? 640, "VirtualGrid initialWidth"),
  );
  const [viewportHeight, setViewportHeight] = createSignal(
    validatePositive(props.initialHeight ?? 480, "VirtualGrid initialHeight"),
  );

  observeGeometry(scroller, "scrollPosition", pos => {
    const nextTop = Math.max(0, pos.offset.y);
    if (nextTop !== scrollTop()) setScrollTop(nextTop);
    if (pos.scrollport.width > 0 && pos.scrollport.width !== viewportWidth()) {
      setViewportWidth(pos.scrollport.width);
    }
    if (pos.scrollport.height > 0 && pos.scrollport.height !== viewportHeight()) {
      setViewportHeight(pos.scrollport.height);
    }
  });

  const source = createMemo(() => resolveSource(props, "VirtualGrid"));
  const gridConfig = createMemo(() => {
    const itemHeight = validatePositive(props.itemHeight, "VirtualGrid itemHeight");
    const gap = validateNonNegative(props.gap ?? 0, "VirtualGrid gap");
    const overscan = validateOverscan(props.overscan ?? 2);
    let cols: number;
    if (props.columns !== undefined) {
      if (!Number.isInteger(props.columns) || props.columns < 1) {
        throw new RangeError("VirtualGrid columns must be a positive integer");
      }
      cols = props.columns;
    } else {
      const minWidth = validatePositive(props.minColumnWidth ?? 140, "VirtualGrid minColumnWidth");
      cols = Math.max(1, Math.floor((viewportWidth() + gap) / (minWidth + gap)));
    }
    return { itemHeight, gap, overscan, cols };
  });
  const totalRows = createMemo(() => Math.ceil(source().length / gridConfig().cols));
  const windowGeom = createMemo(() => {
    const { itemHeight, gap, overscan } = gridConfig();
    return computeWindow(totalRows(), itemHeight, gap, overscan, scrollTop(), viewportHeight());
  });

  const onController = untrack(() => props.controller);
  onController?.({
    scrollToIndex(index, options) {
      if (!Number.isFinite(index)) {
        throw new RangeError("VirtualGrid scrollToIndex index must be a finite number");
      }
      const currentSource = source();
      const { itemHeight, gap, cols } = gridConfig();
      const rows = totalRows();
      if (currentSource.length === 0) return;
      const clamped = Math.max(0, Math.min(currentSource.length - 1, Math.trunc(index)));
      const rowIndex = Math.floor(clamped / cols);
      const targetTop = computeTargetScrollTop(
        rowIndex,
        rows,
        itemHeight,
        gap,
        scrollTop(),
        viewportHeight(),
        options?.align ?? "auto",
      );
      if (targetTop === null) return;
      const behavior = options?.behavior ?? "instant";
      if (behavior === "instant" || getReducedMotion()) setScrollTop(targetTop);
      scrollTo(scroller, { top: targetTop, behavior });
    },
  });

  const cols = createMemo(() => gridConfig().cols);
  const start = createMemo(() => windowGeom().start);
  const end = createMemo(() => windowGeom().end);
  const gap = createMemo(() => gridConfig().gap);
  const itemHeight = createMemo(() => gridConfig().itemHeight);
  const hasItems = createMemo(() => source().length > 0);
  const visibleRows = createMemo<readonly GridRow<T>[]>(() => {
    const src = source();
    const columns = cols();
    const first = start();
    const last = end();
    const rows: GridRow<T>[] = [];
    for (let rowIndex = first; rowIndex < last; rowIndex += 1) {
      const rowStart = rowIndex * columns;
      const rowEnd = Math.min(src.length, rowStart + columns);
      rows.push({ rowIndex, rowStart, items: src.slice(rowStart, rowEnd) });
    }
    return rows;
  });

  const body = createElement("column");
  bindPaneGeometry(body, windowGeom, gap);

  slot(body, () =>
    hasItems()
      ? For<GridRow<T>>({
          get each() {
            return visibleRows();
          },
          keyed: row => row.rowIndex,
          children: row => {
            const rowNode = createElement("row");
            const rowStart = createMemo(() => row().rowStart);
            spread(
              rowNode,
              {
                get style() {
                  const currentGap = gap();
                  return {
                    width: "100%",
                    height: `${itemHeight()}px`,
                    flexShrink: 0,
                    ...(currentGap > 0 ? { gap: `${currentGap}px` } : {}),
                  };
                },
              },
              true,
            );
            slot(rowNode, () =>
              renderMappedItems(() => row().items, rowStart, props.keyed, props.children),
            );
            return rowNode;
          },
        })
      : (props.fallback ?? null),
  );
  append(scroller, body);
  return scroller;
}

function computeSectionWindow(
  totalRows: number,
  rowHeight: number,
  gap: number,
  overscan: number,
  localScrollTop: number,
  viewportHeight: number,
  clipPadTop = 0,
  clipPadBottom = 0,
): WindowGeometry {
  if (totalRows <= 0) {
    return { start: 0, end: 0, lead: 0, trail: 0, bodyHeight: 0, compressed: false };
  }
  const stride = rowHeight + gap;
  const fullHeight = Math.max(0, totalRows * stride - gap);
  const overscanPx = overscan * stride;
  const winTop = localScrollTop - Math.max(0, clipPadTop) - overscanPx;
  const winBottom =
    localScrollTop + Math.max(0, viewportHeight) + Math.max(0, clipPadBottom) + overscanPx;
  if (viewportHeight <= 0 || winBottom <= 0 || winTop >= fullHeight) {
    return { start: 0, end: 0, lead: fullHeight, trail: 0, bodyHeight: 0, compressed: false };
  }
  const start = Math.max(0, Math.min(totalRows - 1, Math.floor(Math.max(0, winTop) / stride)));
  const end = Math.max(
    start + 1,
    Math.min(totalRows, Math.ceil(Math.min(fullHeight, winBottom) / stride)),
  );
  const count = end - start;
  const bodyHeight = count > 0 ? count * stride - gap : 0;
  const lead = start * stride;
  const trail = Math.max(0, fullHeight - lead - bodyHeight);
  return { start, end, lead, trail, bodyHeight, compressed: false };
}

type SectionJump = (
  scroller: NativeNode,
  index: number,
  align: VirtualScrollAlign,
  behavior: ScrollBehavior,
) => void;

interface SectionScrollBinding {
  readonly readyScroller: () => NativeNode | null;
  readonly placement: Accessor<SectionPlacement | null>;
  readonly scrollTop: Accessor<number>;
  readonly viewportHeight: Accessor<number>;
  readonly localScrollTop: Accessor<number>;
  readonly targetTop: (
    rowTop: number,
    rowBottom: number,
    fullHeight: number,
    align: VirtualScrollAlign,
  ) => number | null;
  readonly applyScrollTo: (scroller: NativeNode, top: number, behavior: ScrollBehavior) => void;
  readonly bindController: (jump: SectionJump) => void;
  onBindingEnd?: () => void;
  onScrollSample?: (pos: NativeScrollPosition) => void;
}

interface SectionScrollGeneration {
  readonly scroller: NativeNode;
  sample?: NativeScrollPosition;
  placement: SectionPlacement | null;
  top: number;
}

function bindSectionScroll<T>(
  sectionRoot: NativeNode,
  props: VirtualSectionProps<T>,
): SectionScrollBinding {
  const [attached, setAttached] = createSignal(true);
  const [placement, setPlacement] = createSignal<SectionPlacement | null>(null, {
    equals: (a, b) =>
      a?.offset === b?.offset && a?.padTop === b?.padTop && a?.padBottom === b?.padBottom,
  });
  const [scrollTop, setScrollTop] = createSignal(0);
  const [viewportHeight, setViewportHeight] = createSignal(0);
  let active: SectionScrollGeneration | null = null;
  let pendingJump: ((scroller: NativeNode) => void) | undefined;
  let disposed = false;

  const desiredScroller = createMemo(() => {
    if (!attached()) return null;
    trackTreeOrder();
    const target = props.scrollElement;
    return findNearestScrollAncestor(
      sectionRoot,
      typeof target === "function" ? (target() ?? null) : target,
    );
  });
  const readyScroller = () =>
    active?.placement && active.scroller === untrack(desiredScroller) ? active.scroller : null;

  const drainJump = () => {
    const scroller = readyScroller();
    if (scroller === null || pendingJump === undefined) return;
    const run = pendingJump;
    pendingJump = undefined;
    run(scroller);
  };

  const refreshPlacement = (binding: SectionScrollGeneration, borderY?: number) => {
    const sample = binding.sample;
    if (sample === undefined) return;
    binding.placement = readSectionPlacement(
      sectionRoot,
      binding.scroller,
      sample.offset.y,
      borderY,
    );
    setPlacement(binding.placement);
  };

  const out: SectionScrollBinding = {
    readyScroller,
    placement,
    scrollTop: () => active?.top ?? 0,
    viewportHeight,
    localScrollTop: () => scrollTop() - (placement()?.offset ?? 0),
    targetTop(rowTop, rowBottom, fullHeight, align) {
      const current = active;
      if (!current?.placement || !current.sample) return null;
      const offset = Math.max(0, current.placement.offset);
      const height = current.sample.scrollport.height;
      const total = Math.max(current.sample.contentSize.height, offset + fullHeight);
      return alignScrollTop(
        offset + rowTop,
        offset + rowBottom,
        current.top,
        height,
        Math.max(0, total - height),
        align,
      );
    },
    applyScrollTo(scroller, top, behavior) {
      if (active?.scroller !== scroller) return;
      if (behavior === "instant" || getReducedMotion()) {
        active.top = top;
        setScrollTop(top);
      }
      scrollTo(scroller, { top, behavior });
    },
    bindController(jump) {
      untrack(() => props.controller)?.({
        scrollToIndex(index, options) {
          if (disposed) return;
          if (!Number.isFinite(index)) {
            throw new RangeError("VirtualSection scrollToIndex index must be a finite number");
          }
          const align = options?.align ?? "auto";
          if (align !== "auto" && align !== "start" && align !== "center" && align !== "end") {
            throw new TypeError(`unsupported VirtualSection scrollToIndex align: ${String(align)}`);
          }
          const behavior = options?.behavior ?? "instant";
          pendingJump = scroller => jump(scroller, index, align, behavior);
          drainJump();
        },
      });
    },
  };

  onCleanup(
    attachGeometry(
      sectionRoot,
      "borderBox",
      rect => {
        if (active === null) return;
        refreshPlacement(active, rect.y);
        drainJump();
      },
      setAttached,
    ),
  );
  createEffect(desiredScroller, scroller => {
    if (scroller === null) return;
    const binding: SectionScrollGeneration = { scroller, placement: null, top: 0 };
    active = binding;
    const release = attachGeometry(scroller, "scrollPosition", pos => {
      if (active !== binding || scroller !== untrack(desiredScroller)) return;
      binding.sample = pos;
      binding.top = Math.max(0, pos.offset.y);
      setScrollTop(binding.top);
      setViewportHeight(pos.scrollport.height);
      refreshPlacement(binding);
      out.onScrollSample?.(pos);
      drainJump();
    });
    return () => {
      active = null;
      out.onBindingEnd?.();
      release();
      setPlacement(null);
      setViewportHeight(0);
    };
  });
  onCleanup(() => {
    disposed = true;
    pendingJump = undefined;
  });
  return out;
}

function mountMeasuredSection<T>(
  sectionRoot: NativeNode,
  props: VirtualSectionProps<T>,
  nativeProps: NativeElementProps,
  binding: SectionScrollBinding,
): void {
  const [version, invalidate] = createSignal(0);
  const realign = createDelay();
  let heights = new Map<unknown, number>();
  const keyedProp = untrack(() => props.keyed);
  if (keyedProp === "slot") {
    throw new TypeError('VirtualSection keyed="slot" requires fixed itemHeight');
  }
  const keyed = typeof keyedProp === "function" ? keyedProp : undefined;
  const keyAt = (source: ResolvedSource<T>, index: number) =>
    keyed ? keyed(source.at(index)) : index;

  const model = createMemo<MeasuredListModel<T>>(() => {
    const source = resolveSource(props, "VirtualSection");
    const gap = validateNonNegative(props.gap ?? 0, "VirtualSection gap");
    const estimate = validatePositive(
      props.estimatedItemHeight!,
      "VirtualSection estimatedItemHeight",
    );
    const stride = estimate + gap;
    if (heights.size === 0) {
      return { source, gap, estimate, offsets: new RowOffsets(source.length, stride) };
    }
    const retained = new Map<unknown, number>();
    const offsets = new RowOffsets(source.length, stride, index => {
      const key = keyAt(source, index);
      const height = heights.get(key);
      if (height === undefined) return stride;
      retained.set(key, height);
      return height + gap;
    });
    heights = retained;
    return { source, gap, estimate, offsets };
  });

  let pending: MeasuredScrollRequest | undefined;
  let releaseInput: (() => void) | undefined;
  const cancelJump = () => {
    if (pending === undefined) return;
    realign.cancel();
    pending = undefined;
    releaseInput?.();
    releaseInput = undefined;
  };
  binding.onBindingEnd = cancelJump;

  const fullHeightOf = ({ source, gap, offsets }: MeasuredListModel<T>) =>
    source.length > 0 ? Math.max(0, offsets.before(source.length) - gap) : 0;

  const target = (current: MeasuredListModel<T>, index: number, align: VirtualScrollAlign) =>
    binding.targetTop(
      current.offsets.before(index),
      current.offsets.before(index + 1) - current.gap,
      fullHeightOf(current),
      align,
    );

  spread(sectionRoot, nativeProps, true);

  const range = createMemo<WindowGeometry>(() => {
    const current = model();
    const { source, gap, offsets } = current;
    if (source.length === 0) {
      return { start: 0, end: 0, lead: 0, trail: 0, bodyHeight: 0, compressed: false };
    }
    version();
    const fullHeight = fullHeightOf(current);
    const placement = binding.placement();
    const port = binding.viewportHeight();
    if (placement === null || port <= 0) {
      return { start: 0, end: 0, lead: fullHeight, trail: 0, bodyHeight: 0, compressed: false };
    }
    const overscan = validateOverscan(props.overscan ?? 3);
    const overscanPx = overscan * (current.estimate + gap);
    const localTop = binding.localScrollTop();
    const visTop = localTop - Math.max(0, placement.padTop);
    const visBottom = localTop + port + Math.max(0, placement.padBottom);
    if (fullHeight <= 0 || visBottom + overscanPx <= 0 || visTop - overscanPx >= fullHeight) {
      return { start: 0, end: 0, lead: fullHeight, trail: 0, bodyHeight: 0, compressed: false };
    }
    const clampedTop = Math.max(0, Math.min(fullHeight, visTop));
    const clampedBottom = Math.max(clampedTop, Math.min(fullHeight, visBottom));
    const start = Math.max(0, offsets.at(clampedTop) - overscan);
    const end = Math.min(source.length, offsets.at(clampedBottom) + 1 + overscan);
    const bodyHeight =
      end > start ? Math.max(0, offsets.before(end) - offsets.before(start) - gap) : 0;
    const lead = offsets.before(start);
    const trail = Math.max(0, fullHeight - lead - bodyHeight);
    return { start, end, lead, trail, bodyHeight, compressed: false };
  });

  const start = createMemo(() => range().start);
  const end = createMemo(() => range().end);
  const visible = createMemo(() => model().source.slice(start(), end()));
  const hasItems = createMemo(() => model().source.length > 0);
  const isActive = createMemo(() => end() > start());
  const needsSample = (current: MeasuredListModel<T>, row: number) =>
    row < start() || row >= end() || !heights.has(keyAt(current.source, row));

  const scheduleRealignment = (request: MeasuredScrollRequest) => {
    realign.schedule(0, () => {
      if (pending !== request) return;
      const current = model();
      const scroller = binding.readyScroller();
      if (current.offsets !== request.offsets || scroller === null) {
        cancelJump();
        return;
      }
      if (request.smoothTop !== undefined && needsSample(current, request.index)) {
        pending = { offsets: request.offsets, index: request.index, align: request.align };
      } else {
        cancelJump();
      }
      const next = target(current, request.index, request.align);
      if (next !== null && next !== binding.scrollTop()) {
        binding.applyScrollTo(scroller, next, "instant");
      }
    });
  };

  binding.onScrollSample = pos => {
    const request = pending;
    if (request?.smoothTop !== undefined) {
      const limit = Math.max(0, pos.contentSize.height - pos.scrollport.height);
      if (Math.abs(Math.max(0, pos.offset.y) - Math.min(request.smoothTop, limit)) <= 1) {
        scheduleRealignment(request);
      }
    }
  };

  binding.bindController((scroller, index, align, behavior) => {
    const current = model();
    cancelJump();
    if (current.source.length === 0) return;
    const row = Math.max(0, Math.min(current.source.length - 1, Math.trunc(index)));
    const top = target(current, row, align);
    const smoothTop =
      top !== null && top !== binding.scrollTop() && behavior === "smooth" && !getReducedMotion()
        ? top
        : undefined;
    if (smoothTop !== undefined || needsSample(current, row)) {
      pending = { offsets: current.offsets, index: row, align, smoothTop };
      releaseInput = observeSectionScrollInput(scroller, cancelJump);
    }
    if (top !== null) binding.applyScrollTo(scroller, top, behavior);
  });

  const measure = (index: Accessor<number>, children: NativeChild) => {
    const row = createElement("column");
    setProp(row, "style", { width: "100%", flexShrink: 0 });
    observeRowHeight(row, height => {
      const current = model();
      const position = index();
      if (position < 0 || position >= current.source.length) return false;
      const key = keyAt(current.source, position);
      const previous = heights.get(key);
      const delta = height - (previous ?? current.estimate);
      if (previous !== height) heights.set(key, height);
      const request = pending?.offsets === current.offsets ? pending : undefined;
      if (delta !== 0) {
        const curLocal = untrack(binding.localScrollTop);
        const aboveAnchor =
          request?.smoothTop === undefined &&
          curLocal > 0 &&
          position < current.offsets.at(curLocal);
        current.offsets.add(position, delta);
        invalidate(value => value + 1);
        const scroller = binding.readyScroller();
        if (aboveAnchor && scroller !== null) {
          binding.applyScrollTo(scroller, Math.max(0, binding.scrollTop() + delta), "instant");
        }
      }
      if (request?.index === position && request.smoothTop === undefined && !realign.pending()) {
        if (delta !== 0) scheduleRealignment(request);
        else cancelJump();
      }
      return delta !== 0;
    });
    slot(row, children);
    return row;
  };

  const body = createElement("column");
  const gap = createMemo(() => model().gap);
  bindPaneGeometry(body, range, gap);
  exclusiveSlot(body, () => {
    if (!hasItems()) return props.fallback ?? null;
    if (!isActive()) return null;
    if (typeof props.keyed === "function") {
      const { keyed: getKey, children } = props;
      return renderMappedItems(
        visible,
        start,
        getKey,
        (item: Accessor<T>, index: Accessor<number>) => measure(index, children(item, index)),
      );
    }
    const children = props.children as (item: T, index: Accessor<number>) => NativeChild;
    return renderMappedItems(
      visible,
      start,
      props.keyed as true | undefined,
      (item: T, index: Accessor<number>) => measure(index, children(item, index)),
    );
  });
  append(sectionRoot, body);
}

/**
 * Windowed vertical section mounted inside an external `<scroll>` ancestor.
 * Unmounts 100% of rows while preserving spacer height when scrolled outside the viewport + overscan.
 */
export function VirtualSection<T = number>(props: VirtualSectionIdentityProps<T>): NativeNode;
export function VirtualSection<T = number>(props: VirtualSectionKeyedProps<T>): NativeNode;
export function VirtualSection<T = number>(props: VirtualSectionSlotProps<T>): NativeNode;
export function VirtualSection<T = number>(props: VirtualSectionProps<T>): NativeNode;
export function VirtualSection<T = number>(props: VirtualSectionProps<T>): NativeNode {
  const [fixed, estimated, initial] = untrack(
    () => [props.itemHeight, props.estimatedItemHeight, props.initialHeight] as const,
  );
  if ((fixed === undefined) === (estimated === undefined)) {
    throw new TypeError("VirtualSection requires exactly one of itemHeight or estimatedItemHeight");
  }
  if (estimated !== undefined) validatePositive(estimated, "VirtualSection estimatedItemHeight");
  if (initial !== undefined) validatePositive(initial, "VirtualSection initialHeight");
  const rest = omit(
    props,
    "scrollElement",
    "each",
    "count",
    "itemAt",
    "itemHeight",
    "estimatedItemHeight",
    "gap",
    "overscan",
    "initialHeight",
    "controller",
    "keyed",
    "fallback",
    "children",
  );
  const sectionRoot = createElement("column");
  const nativeProps = mergeProps(rest, withDefaults({ role: "list" as const }, rest));
  const binding = bindSectionScroll(sectionRoot, props);

  if (estimated !== undefined) {
    mountMeasuredSection(sectionRoot, props, nativeProps, binding);
  } else {
    spread(sectionRoot, nativeProps, true);
    const source = createMemo(() => resolveSource(props, "VirtualSection"));
    const layoutConfig = createMemo(() => ({
      itemHeight: validatePositive(props.itemHeight!, "VirtualSection itemHeight"),
      gap: validateNonNegative(props.gap ?? 0, "VirtualSection gap"),
      overscan: validateOverscan(props.overscan ?? 3),
    }));
    const windowGeom = createMemo(() => {
      const { itemHeight, gap, overscan } = layoutConfig();
      const totalRows = source().length;
      const placement = binding.placement();
      if (placement === null) {
        const stride = itemHeight + gap;
        const fullHeight = totalRows > 0 ? Math.max(0, totalRows * stride - gap) : 0;
        return { start: 0, end: 0, lead: fullHeight, trail: 0, bodyHeight: 0, compressed: false };
      }
      return computeSectionWindow(
        totalRows,
        itemHeight,
        gap,
        overscan,
        binding.localScrollTop(),
        binding.viewportHeight(),
        placement.padTop,
        placement.padBottom,
      );
    });

    binding.bindController((scroller, index, align, behavior) => {
      const currentSource = source();
      const { itemHeight, gap } = layoutConfig();
      if (currentSource.length === 0) return;
      const clamped = Math.max(0, Math.min(currentSource.length - 1, Math.trunc(index)));
      const stride = itemHeight + gap;
      const rowTop = clamped * stride;
      const target = binding.targetTop(
        rowTop,
        rowTop + itemHeight,
        Math.max(0, currentSource.length * stride - gap),
        align,
      );
      if (target !== null) binding.applyScrollTo(scroller, target, behavior);
    });

    const start = createMemo(() => windowGeom().start);
    const end = createMemo(() => windowGeom().end);
    const gap = createMemo(() => layoutConfig().gap);
    const hasItems = createMemo(() => source().length > 0);
    const isActive = createMemo(() => end() > start());
    const body = createElement("column");
    const isSlotPooled = untrack(() => props.keyed === "slot");

    if (isSlotPooled) {
      const focusTracker: SlotFocusTracker = {
        currentSlotId: null,
        nodeToSlotId: new WeakMap(),
      };
      bindPaneGeometry(body, windowGeom, gap, {
        onFocusCapture(event: NativeFocusEvent) {
          const bridge = bridgeFor(body);
          let cur: NativeNode | null = event.target;
          while (cur !== null) {
            const parent: NativeNode | null = bridge.getParentNode(cur) ?? null;
            if (parent === body) {
              focusTracker.currentSlotId = focusTracker.nodeToSlotId.get(cur) ?? null;
              return;
            }
            cur = parent;
          }
          focusTracker.currentSlotId = null;
        },
        onBlurCapture() {
          focusTracker.currentSlotId = null;
        },
      });
      const renderSlot = props.children as (
        item: Accessor<T>,
        index: Accessor<number>,
      ) => NativeChild;
      exclusiveSlot(body, () => {
        if (!hasItems()) return props.fallback ?? null;
        if (!isActive()) return null;
        return renderSlotPooledItems(source, start, end, renderSlot, focusTracker);
      });
    } else {
      bindPaneGeometry(body, windowGeom, gap);
      const visibleItems = createMemo<readonly T[]>(() => source().slice(start(), end()));
      exclusiveSlot(body, () => {
        if (!hasItems()) return props.fallback ?? null;
        if (!isActive()) return null;
        return renderMappedItems(
          visibleItems,
          start,
          props.keyed as true | ((item: T) => unknown) | undefined,
          props.children,
        );
      });
    }

    append(sectionRoot, body);
  }

  return sectionRoot;
}

import {
  createContext,
  createMemo,
  createSignal,
  flush as solidFlush,
  getOwner,
  onCleanup,
  resetErrorHalt,
  runWithOwner,
  useContext,
} from "#solid";
import type { Owner } from "#solid";
import type { SectionPlacement } from "./nodes.js";
import type {
  ActivationTokenOptions,
  CanvasScene,
  CloseRequestEvent,
  DocumentSelection,
  LayerAnchor,
  LayerSurfacePlacement,
  Monitor,
  NativeDismissLayerOptions,
  NativeDismissReason,
  NativeGeometry,
  NativeGeometryKind,
  NativeLayoutMetrics,
  NativeNode,
  NativeOverlayLayer,
  NativeTransformOverride,
  NativeWindowRect,
  PopupSurfacePlacement,
  PopupSurfaceProps,
  SessionLockState,
  WindowDecorations,
  WindowState,
} from "./types.js";
import type { NativeProjection } from "./layout-projection.js";

export type LayerPlacement = Required<
  Omit<LayerSurfacePlacement, "output" | "namespace" | "margin">
> &
  Pick<LayerSurfacePlacement, "output" | "namespace"> & {
    readonly margin: Readonly<Record<LayerAnchor, number>>;
  };
export type PopupPlacement = Required<PopupSurfacePlacement> &
  Required<Pick<PopupSurfaceProps, "parent" | "offset" | "grab" | "width">> & {
    readonly height: number | "auto";
    readonly minHeight?: number;
    readonly maxHeight?: number;
    readonly geometryInsets: Readonly<Record<LayerAnchor, number>>;
  } & (
    | { readonly anchorRect: NativeWindowRect; readonly anchorNode?: never }
    | { readonly anchorNode: NativeNode; readonly anchorRect?: never }
  );
export interface WindowOptions {
  readonly title: string;
  readonly appId?: string;
  readonly width: number;
  readonly height: number;
  readonly minWidth?: number;
  readonly minHeight?: number;
  readonly maxWidth?: number;
  readonly maxHeight?: number;
  readonly resizable: boolean;
  readonly decorations: WindowDecorations;
  readonly transparent: boolean;
}
export type NativeInputRegion =
  | "full"
  | "empty"
  | readonly NativeWindowRect[]
  | { readonly nodes: readonly NativeNode[]; readonly rects: readonly NativeWindowRect[] };
export type NativeBlurRegion =
  | "none"
  | "full"
  | readonly NativeWindowRect[]
  | { readonly nodes: readonly NativeNode[]; readonly minOpacity: number };

/** The native operations Solid Universal needs, independent of session and region services. */
export interface UniversalRendererBridge {
  readonly createElement: (tag: string) => NativeNode;
  readonly createElementId?: (tagId: number) => NativeNode;
  readonly createElementWithProps?: (tagId: number, props: Record<string, unknown>) => NativeNode;
  readonly createElementWithText?: (
    tagId: number,
    props: Record<string, unknown> | null | undefined,
    text: string,
  ) => NativeNode;
  readonly compileTemplate?: (spec: unknown) => number;
  readonly instantiateTemplate?: (templateId: number) => NativeNode | NativeNode[];
  readonly instantiateTemplateSlots?: (
    templateId: number,
    values: readonly unknown[] | null | undefined,
    retainSlots?: boolean,
  ) => NativeNode | NativeNode[];
  readonly takeTemplateSlots?: (root: NativeNode) => readonly NativeNode[];
  readonly setEventInvoker?: (
    invoker: ((callback: (event: unknown) => unknown, event: unknown) => unknown) | null,
  ) => void;
  readonly enableNodeRetirementTracking?: () => Uint32Array;
  readonly takeRetiredNodes?: () => readonly NativeNode[];
  readonly createTextNode: (text: string) => NativeNode;
  readonly replaceText: (node: NativeNode, text: string) => void;
  readonly isTextNode: (node: NativeNode) => boolean;
  readonly isProxy?: (value: unknown) => boolean;
  readonly insertNode: (parent: NativeNode, node: NativeNode, anchor?: NativeNode | null) => void;
  readonly removeNode: (parent: NativeNode, node: NativeNode) => void;
  readonly getParentNode: (node: NativeNode) => NativeNode | null | undefined;
  readonly getFirstChild: (node: NativeNode) => NativeNode | null | undefined;
  readonly getNextSibling: (node: NativeNode) => NativeNode | null | undefined;
  readonly setProperty: (
    node: NativeNode,
    name: string,
    value: unknown,
    previous?: unknown,
  ) => void;
  readonly setPropertyId?: (node: NativeNode, propId: number, value: unknown) => void;
}

/** Selected background blur protocol, or unknown when an older host only reports support. */
export type BackgroundBlurMode = "none" | "region" | "shape" | "unknown";

interface SessionPreferenceBridge {
  readonly getReducedMotion?: () => boolean;
  readonly subscribeReducedMotion?: (callback: (value: boolean) => void) => () => void;
  readonly getBackgroundBlurSupported?: () => boolean;
  readonly subscribeBackgroundBlurSupported?: (callback: (value: boolean) => void) => () => void;
  readonly getBackgroundBlurMode?: () => BackgroundBlurMode;
  readonly subscribeBackgroundBlurMode?: (
    callback: (value: BackgroundBlurMode) => void,
  ) => () => void;
}

interface RegionBridge extends SessionPreferenceBridge {
  readonly sortNumericIndices?: (
    count: number,
    keys: Int32Array | Uint32Array | Float64Array,
    descending: boolean,
    out?: Uint32Array,
  ) => Uint32Array;
  createPortal(layer: NativeOverlayLayer): NativeNode;
  createCanvasScene(): CanvasScene;
  registerDismissLayer(
    node: NativeNode,
    callback: (reason: NativeDismissReason) => void,
    options: Required<NativeDismissLayerOptions>,
  ): { update: (options: Required<NativeDismissLayerOptions>) => void; dispose: () => void };
  readonly getReducedMotion: () => boolean;
  installStylesheet(name: string, css: string, target?: NativeNode): void;
  removeStylesheet(name: string): void;
  requestAnimationFrame?(callback: (time: number) => void): number;
  focus(node: NativeNode, reveal?: boolean): void;
  trapFocus(node: NativeNode, wrap: boolean, autoFocus: boolean, restore: boolean): () => void;
  lockScroll(node: NativeNode): () => void;
  scrollTo(
    node: NativeNode,
    left: number | null,
    top: number | null,
    behavior?: "instant" | "smooth",
  ): void;
  scrollBy(
    node: NativeNode,
    left: number | null,
    top: number | null,
    behavior?: "instant" | "smooth",
  ): void;
  scrollIntoView(
    node: NativeNode,
    block?: "nearest" | "start" | "center" | "end",
    behavior?: "instant" | "smooth",
  ): void;
  getSelection(node: NativeNode): { readonly start: number; readonly end: number } | null;
  setSelection(node: NativeNode, start: number, end?: number): void;
  selectAll(node: NativeNode): void;
  getDocumentSelection(): DocumentSelection | null;
  setDocumentSelection(
    container: NativeNode,
    anchorNode: NativeNode,
    anchorOffset: number,
    focusNode?: NativeNode,
    focusOffset?: number,
  ): void;
  clearDocumentSelection(): void;
  selectDocumentAll(container: NativeNode): void;
  setWindowTitle(title: string): void;
  setWindowFullscreen(fullscreen: boolean): void;
  setWindowMaximized(maximized: boolean): void;
  setWindowMinimized(minimized: boolean): void;
  setWindowDecorations(decorations: WindowDecorations): void;
  beginWindowMoveDrag(): void;
  closeWindow(force?: boolean): void;
  getWindowState(): WindowState;
  subscribeWindowState(callback: (state: WindowState) => void): () => void;
  getCapsLock(): boolean;
  subscribeCapsLock(callback: (capsLock: boolean) => void): () => void;
  onCloseRequest(callback: (event: CloseRequestEvent) => void): () => void;
  getWindowRect(node: NativeNode): NativeWindowRect | null;
  getLayoutMetrics(node: NativeNode): NativeLayoutMetrics | null;
  getTextContent(node: NativeNode): string;
  isAnimating(node: NativeNode): boolean;
  /** The optional attachment callback runs on registration and mount-tree changes, before layout. */
  observeGeometry<K extends NativeGeometryKind>(
    node: NativeNode,
    kind: K,
    callback: (value: NativeGeometry[K]) => void,
    onAttachment?: (attached: boolean) => void,
  ): () => void;
  precedes(first: NativeNode, second: NativeNode): boolean;
  sortNodesInTreeOrder?(nodes: NativeNode[]): Uint32Array;
  findNearestScrollAncestor?(node: NativeNode): NativeNode | null;
  getSectionPlacement?(
    scroller: NativeNode,
    section: NativeNode,
    knownSectionBorderY?: number,
  ): SectionPlacement | null;
  setTransformOverride(node: NativeNode, value: NativeTransformOverride | null): void;
  readonly setLayoutProjection: (node: NativeNode, value: NativeProjection | null) => void;
  clearRoot(root: NativeNode): void;
}

export type UiBridge = UniversalRendererBridge & RegionBridge;

/** Installed by the host; resolving either bridge must remain lazy during preflight. */
export interface NativeHost {
  readonly __zgui: UiBridge;
  readonly __zguiShell: SessionPreferenceBridge & {
    getSessionGeneration(): number;
    requestActivationToken(options?: ActivationTokenOptions): Promise<string | null>;
    installStylesheet(name: string, css: string): void;
    removeStylesheet(name: string): void;
    subscribeMonitors(callback: (monitors: readonly Monitor[]) => void): () => void;
    openLayer(
      name: string,
      placement: LayerPlacement,
      attach: (root: NativeNode, bridge: UiBridge) => () => void,
    ): number;
    updateLayer(id: number, placement: LayerPlacement): void;
    closeLayer(id: number): void;
    setInputRegion(id: number, region: NativeInputRegion): void;
    setBlurRegion(id: number, region: NativeBlurRegion): void;
    openPopup(
      name: string,
      placement: PopupPlacement,
      attach: (root: NativeNode, bridge: UiBridge) => () => void,
      dismiss: () => void,
    ): number;
    updatePopup(id: number, placement: PopupPlacement): void;
    closePopup(id: number): void;
    openWindow(
      name: string,
      options: WindowOptions,
      attach: (root: NativeNode, bridge: UiBridge) => () => void,
      onClose: () => void,
    ): number;
    updateWindow(id: number, options: WindowOptions): void;
    closeWindow(id: number): void;
    requestSessionLock(callback: (state: SessionLockState) => void): {
      readonly id: number;
      unlock(this: void): void;
      unsubscribe(this: void): void;
    };
    openLock(
      name: string,
      output: string,
      attach: (root: NativeNode, bridge: UiBridge) => () => void,
    ): number;
    closeLock(id: number): void;
  };
  readonly __zguiShellHost?: {
    listApprovedEntries(): readonly {
      readonly entryId: string;
      readonly extensionId: string;
      readonly version: string;
      readonly kind: string;
      readonly bundle: string;
      readonly canonicalSpecifier: string;
    }[];
    loadApprovedEntry(entryId: string): Promise<Record<string, unknown>>;
    registerSharedRuntimeModules(modules: Readonly<Record<string, Record<string, unknown>>>): void;
    registerSessionHandoff(capture: () => unknown): () => void;
    takeSessionHandoff(): unknown;
    onSessionCommitted(callback: (status: unknown) => void): () => void;
    onBeforeCommit(callback: () => void): () => void;
    getOverlayStatus(): {
      readonly generation: number;
      readonly overlayId: string | null;
      readonly phase: "base" | "staged" | "observing" | "committed" | "safe-base-shell";
      readonly safeBaseShell: boolean;
      readonly activeExtensionIds: readonly string[];
      readonly clientMetadata: unknown;
      readonly lastFailure: {
        readonly overlayId: string | null;
        readonly phase: "preflight" | "mount" | "commit" | "observation" | "rollback";
        readonly reason: string;
        readonly rollbackBlockedByPolicy: boolean;
        readonly clientMetadata: unknown;
      } | null;
    };
  };
}

declare const globalThis: NativeHost;

const Region = createContext<UiBridge | null>(null);
const nodeBridges = new WeakMap<NativeNode, UiBridge>();
let regionProviders = 0;
const regionPresenceListeners = new Set<(hasRegions: boolean) => void>();
let callbackBridge: UiBridge | undefined;
let callbackOwner: Owner | null = null;

function notifyRegionPresence(hasRegions: boolean): void {
  for (const listener of [...regionPresenceListeners]) {
    listener(hasRegions);
  }
}

/** Subscribe to transitions between zero and one-or-more mounted SDK regions. */
export function onRegionPresenceChange(listener: (hasRegions: boolean) => void): () => void {
  regionPresenceListeners.add(listener);
  return () => {
    regionPresenceListeners.delete(listener);
  };
}

/** Whether the current runtime is a rootless shell with zero mounted surface regions. */
export function isRootlessWithoutRegions(): boolean {
  return (
    regionProviders === 0 && globalThis.__zgui === undefined && globalThis.__zguiShell !== undefined
  );
}

/** Returns the owning bridge if `value` is a genuine branded native node handle. */
export function knownBridgeForNode(value: unknown): UiBridge | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  return nodeBridges.get(value as NativeNode);
}

/** Resolves an explicit target without consulting the current owner or ambient bridge. */
export function bridgeForTarget(node: NativeNode): UiBridge {
  const bridge = nodeBridges.get(node);
  if (!bridge) throw new ReferenceError("Unknown native stylesheet target");
  return bridge;
}

export function bridgeFor(node?: NativeNode): UiBridge {
  const bridge = tryBridgeFor(node);
  if (!bridge) throw new ReferenceError("Native UI requires a mount region");
  return bridge;
}

/** Returns the active region bridge when available without throwing in unscoped contexts. */
export function tryBridgeFor(node?: NativeNode): UiBridge | undefined {
  const known = node && nodeBridges.get(node);
  if (known) return known;
  if (regionProviders === 0) return callbackBridge ?? globalThis.__zgui;
  const owner = getOwner();
  const currentCallback = owner === callbackOwner ? callbackBridge : undefined;
  return currentCallback ?? (owner && useContext(Region)) ?? callbackBridge ?? globalThis.__zgui;
}

/** Stable per-session scope key shared across all surfaces in a shell or one window. */
export function sessionScopeKey(bridge?: UiBridge): object | undefined {
  return globalThis.__zguiShell ?? bridge ?? tryBridgeFor();
}

interface Preference<T> {
  readonly available: (source: SessionPreferenceBridge) => boolean;
  readonly read: (source: SessionPreferenceBridge) => T | undefined;
  readonly subscribe: (
    source: SessionPreferenceBridge,
    callback: (value: T) => void,
  ) => (() => void) | undefined;
}

const MOTION: Preference<boolean> = {
  available: source => !!(source.getReducedMotion || source.subscribeReducedMotion),
  read: source => source.getReducedMotion?.(),
  subscribe: (source, callback) => source.subscribeReducedMotion?.(callback),
};

const BACKGROUND_BLUR_MODE: Preference<BackgroundBlurMode> = {
  available: source => !!(source.getBackgroundBlurMode && source.subscribeBackgroundBlurMode),
  read: source => source.getBackgroundBlurMode?.(),
  subscribe: (source, callback) => source.subscribeBackgroundBlurMode?.(callback),
};

const LEGACY_BACKGROUND_BLUR: Preference<BackgroundBlurMode> = {
  available: source =>
    !!(source.getBackgroundBlurSupported || source.subscribeBackgroundBlurSupported),
  read: source => {
    const supported = source.getBackgroundBlurSupported?.();
    return supported === undefined ? undefined : supported ? "unknown" : "none";
  },
  subscribe: (source, callback) =>
    source.subscribeBackgroundBlurSupported?.(supported =>
      callback(supported ? "unknown" : "none"),
    ),
};

function blurPreference(bridge?: UiBridge): Preference<BackgroundBlurMode> {
  return preferenceSource(BACKGROUND_BLUR_MODE, bridge)
    ? BACKGROUND_BLUR_MODE
    : LEGACY_BACKGROUND_BLUR;
}

interface HostPreference<T> {
  current: T;
  readonly value: () => T;
  readonly set: (value: T) => void;
  readonly sources: WeakMap<
    SessionPreferenceBridge,
    {
      mounts: number;
      readonly unsubscribe: (() => void) | undefined;
    }
  >;
}

interface SessionPreferences {
  readonly motion: HostPreference<boolean>;
  readonly backgroundBlur: HostPreference<BackgroundBlurMode>;
  readonly blurSupported: () => boolean;
  readonly override: () => boolean | null;
  readonly setOverride: (value: boolean | null) => void;
  currentOverride: boolean | null;
}

const preferencesBySession = new WeakMap<object, SessionPreferences>();

function newHostPreference<T>(
  current: T,
  [value, set]: [() => T, (value: T) => void],
): HostPreference<T> {
  return { current, value, set, sources: new WeakMap() };
}

function preferencesFor(key: object): SessionPreferences {
  let state = preferencesBySession.get(key);
  if (!state) {
    const [override, setOverride] = createSignal<boolean | null>(null);
    const [blurMode, setBlurMode] = createSignal<BackgroundBlurMode>("none", { ownedWrite: true });
    const [blurSupported, setBlurSupported] = createSignal(false, { ownedWrite: true });
    state = {
      motion: newHostPreference<boolean>(false, createSignal(false, { ownedWrite: true })),
      backgroundBlur: newHostPreference<BackgroundBlurMode>("none", [
        blurMode,
        mode => {
          setBlurMode(mode);
          setBlurSupported(mode !== "none");
        },
      ]),
      blurSupported,
      override,
      setOverride,
      currentOverride: null,
    };
    preferencesBySession.set(key, state);
  }
  return state;
}

function preferenceSource<T>(
  preference: Preference<T>,
  bridge?: UiBridge,
): SessionPreferenceBridge | undefined {
  const shell = globalThis.__zguiShell;
  if (shell && preference.available(shell)) return shell;
  return bridge && preference.available(bridge) ? bridge : undefined;
}

function attachPreference<T>(
  state: HostPreference<T>,
  preference: Preference<T>,
  bridge?: UiBridge,
): void {
  const source = preferenceSource(preference, bridge);
  if (!source) return;
  let lease = state.sources.get(source);
  if (!lease) {
    const get = preference.read(source) ?? (bridge && preference.read(bridge));
    if (get !== undefined && get !== state.current) {
      state.current = get;
      state.set(get);
    }
    let mounting = true;
    const unsubscribe = preference.subscribe(source, next => {
      if (next === state.current) return;
      state.current = next;
      state.set(next);
      if (!mounting) {
        try {
          solidFlush();
        } catch (error) {
          resetErrorHalt();
          throw error;
        }
      }
    });
    mounting = false;
    lease = { mounts: 0, unsubscribe };
    state.sources.set(source, lease);
  }
  const mounted = lease;
  mounted.mounts++;
  onCleanup(() => {
    if (--mounted.mounts !== 0) return;
    state.sources.delete(source);
    mounted.unsubscribe?.();
  });
}

/** Mount owners share shell preferences; older hosts supply them through their region bridges. */
export function attachSessionPreferences(bridge?: UiBridge): void {
  const key = sessionScopeKey(bridge);
  if (!key) return;
  const state = preferencesFor(key);
  attachPreference(state.motion, MOTION, bridge);
  attachPreference(state.backgroundBlur, blurPreference(bridge), bridge);
}

function readHostPreference<T>(
  state: HostPreference<T>,
  preference: Preference<T>,
  bridge?: UiBridge,
): T {
  const source = preferenceSource(preference, bridge);
  if (source && !state.sources.get(source)?.unsubscribe) {
    // Getter-only or pre-mount access is a snapshot, not an ownerless subscription.
    return preference.read(source) ?? state.current;
  }
  return state.current;
}

function sessionPreferences(bridge = tryBridgeFor()): {
  bridge: UiBridge | undefined;
  state: SessionPreferences;
} {
  const key = sessionScopeKey(bridge);
  if (!key) throw new ReferenceError("Native UI requires a mount region or shell session");
  return { bridge, state: preferencesFor(key) };
}

/** Reactive reduced-motion preference (runtime override when set, otherwise host/desktop preference). */
export function getReducedMotion(): boolean {
  return reducedMotionFor(tryBridgeFor());
}

export function reducedMotionFor(target: UiBridge | undefined): boolean {
  const { bridge, state } = sessionPreferences(target);
  state.override();
  if (state.currentOverride !== null) return state.currentOverride;
  state.motion.value();
  return readHostPreference(state.motion, MOTION, bridge);
}

/** Override reduced motion for the whole session, or pass `null` to follow the host. */
export function setReducedMotion(value: boolean | null): void {
  if (value !== null && typeof value !== "boolean") {
    throw new TypeError("setReducedMotion requires a boolean or null");
  }
  const { state } = sessionPreferences();
  state.currentOverride = value;
  state.setOverride(value);
}

/** Reactive selected blur mode. Older hosts report `"unknown"` when blur is supported. */
export function getBackgroundBlurMode(): BackgroundBlurMode {
  const { bridge, state } = sessionPreferences();
  state.backgroundBlur.value();
  return readHostPreference(state.backgroundBlur, blurPreference(bridge), bridge);
}

/**
 * Reactive background blur support for eligible surfaces: `niri_blur_shape_v1` or
 * `ext_background_effect_v1` with `Capability::Blur`. Lock surfaces never request blur.
 */
export function getBackgroundBlurSupported(): boolean {
  const { bridge, state } = sessionPreferences();
  state.blurSupported();
  return readHostPreference(state.backgroundBlur, blurPreference(bridge), bridge) !== "none";
}

export function rememberBridge(node: NativeNode, bridge: UiBridge): NativeNode {
  nodeBridges.set(node, bridge);
  return node;
}

/**
 * Returns true iff both nodes belong to the same native document/bridge.
 * Distinct `PopupSurface` / `LayerSurface` / `WindowSurface` regions own distinct bridges,
 * whereas `Portal` shares its host document's bridge.
 */
export function sameDocument(
  first: NativeNode | null | undefined,
  second: NativeNode | null | undefined,
): boolean {
  if (!first || !second) return false;
  const firstBridge = nodeBridges.get(first);
  if (!firstBridge) return false;
  return firstBridge === nodeBridges.get(second);
}

export function provideRegion(bridge: UiBridge, mount: () => void): void {
  const wasEmpty = regionProviders === 0;
  regionProviders += 1;
  onCleanup(() => {
    regionProviders -= 1;
    if (regionProviders === 0) notifyRegionPresence(false);
  });
  let owner: Owner | null = null;
  const children = Region({
    value: bridge,
    get children() {
      owner = getOwner();
      return null;
    },
  });
  // Evaluate the provider before mounting so native mount errors propagate directly.
  if (typeof children === "function") createMemo(children)();
  runWithOwner(owner, mount);
  if (wasEmpty && regionProviders > 0) notifyRegionPresence(true);
}

export function withCallbackBridge<T>(bridge: UiBridge, fn: () => T): T {
  const previousBridge = callbackBridge;
  const previousOwner = callbackOwner;
  callbackBridge = bridge;
  callbackOwner = getOwner();
  try {
    return fn();
  } finally {
    callbackBridge = previousBridge;
    callbackOwner = previousOwner;
  }
}

export function shellBridge(): NativeHost["__zguiShell"] {
  const bridge = globalThis.__zguiShell;
  if (!bridge) throw new ReferenceError("Native shell operations require a session host");
  return bridge;
}

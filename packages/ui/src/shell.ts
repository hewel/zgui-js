import {
  createEffect,
  createMemo,
  createRoot,
  createSignal,
  getOwner,
  onCleanup,
  runWithOwner,
  useContext,
} from "#solid";
import type { Owner } from "#solid";
import {
  bridgeFor,
  bridgeForTarget,
  knownBridgeForNode,
  shellBridge,
  tryBridgeFor,
} from "./host.js";
import { ThemeCssContext, ThemeScopeContext } from "./theme-sync.js";
import { provide } from "./components/shared.js";
import type {
  LayerPlacement,
  NativeBlurRegion,
  NativeHost,
  NativeInputRegion,
  PopupPlacement,
  UiBridge,
  WindowOptions,
} from "./host.js";
import { flush, renderRegion } from "./renderer/index.js";
import type {
  Accessor,
  ActivationTokenOptions,
  BlurRegion,
  LayerAnchor,
  LayerInputRegion,
  LayerSurfaceProps,
  Monitor,
  NativeChild,
  NativeNode,
  NativeWindowRect,
  PopupSurfaceProps,
  SessionLockRequest,
  SessionLockState,
  SessionLockSurfaceProps,
  SurfaceInsets,
  WindowSurfaceProps,
} from "./types.js";

declare const console: { warn(message: string): void };

type ShellBridge = NativeHost["__zguiShell"];
const popupParentRegions = new WeakMap<UiBridge, { shell: ShellBridge; name: string }>();
const stylesheetRegistrations = new WeakMap<ShellBridge, Map<string, symbol>>();
const monitorSubscriptions = new WeakMap<ShellBridge, MonitorSubscription>();

interface MonitorSubscription {
  subscribers: Set<(snapshot: readonly Monitor[]) => void>;
  current: Accessor<readonly Monitor[]>;
  unsubscribe: () => void;
}

function subscribeMonitors(shell: ShellBridge): MonitorSubscription {
  let snapshot: readonly Monitor[] = [];
  const subscribers = new Set<(snapshot: readonly Monitor[]) => void>();
  const unsubscribe = shell.subscribeMonitors(next => {
    snapshot = next;
    if (subscribers.size === 0) return;
    flush(() => {
      for (const update of subscribers) update(next);
    });
  });
  return { subscribers, current: () => snapshot, unsubscribe };
}

/** Read the current session's generation, including during module preflight. */
export function getSessionGeneration(): number {
  return shellBridge().getSessionGeneration();
}

const MAX_ACTIVATION_APP_ID_BYTES = 256;

function validateActivationAppIdBytes(value: string): number {
  let bytes = 0;
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      throw new TypeError("requestActivationToken appId must not contain control characters");
    }
    if (code < 0x80) {
      bytes += 1;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff) {
      const next = i + 1 < value.length ? value.charCodeAt(i + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        i += 1;
      } else {
        throw new TypeError("requestActivationToken appId must be valid Unicode");
      }
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      throw new TypeError("requestActivationToken appId must be valid Unicode");
    } else {
      bytes += 3;
    }
  }
  return bytes;
}

function normalizeActivationTokenOptions(
  options: ActivationTokenOptions | undefined,
): ActivationTokenOptions | undefined {
  if (options === undefined) return undefined;
  if (typeof options !== "object" || options === null || Array.isArray(options)) {
    throw new TypeError("requestActivationToken options must be a plain object");
  }
  const proto: unknown = Object.getPrototypeOf(options);
  if (proto !== null && proto !== Object.prototype) {
    throw new TypeError("requestActivationToken options must be a plain object");
  }
  const { appId } = options;
  if (appId === undefined) return undefined;
  if (typeof appId !== "string") {
    throw new TypeError("requestActivationToken appId must be a string");
  }
  if (validateActivationAppIdBytes(appId) > MAX_ACTIVATION_APP_ID_BYTES) {
    throw new TypeError("requestActivationToken appId exceeds 256 UTF-8 bytes");
  }
  return appId.length === 0 ? undefined : { appId };
}

/**
 * Mint a gesture-bound single-use external `xdg_activation_v1` token from the active trusted
 * press/key gesture. Synchronously snapshots `(seat, wl_surface, press_serial)` and commits the
 * Wayland token request before returning, resolving to `null` when unavailable, denied, revoked by
 * session lock, or timed out.
 */
export function requestActivationToken(options?: ActivationTokenOptions): Promise<string | null> {
  const normalized = normalizeActivationTokenOptions(options);
  const shell = (globalThis as unknown as Partial<NativeHost>).__zguiShell;
  if (shell) {
    return normalized === undefined
      ? shell.requestActivationToken()
      : shell.requestActivationToken(normalized);
  }
  if (tryBridgeFor()) return Promise.resolve(null);
  return shellBridge().requestActivationToken(normalized);
}

/** Mount a session-wide stylesheet in current and future regions. */
export function mountShellStylesheet(name: string, css: string): () => void {
  const shell = shellBridge();
  shell.installStylesheet(name, css);
  let registrations = stylesheetRegistrations.get(shell);
  if (!registrations) {
    registrations = new Map();
    stylesheetRegistrations.set(shell, registrations);
  }
  const token = Symbol();
  registrations.set(name, token);
  const dispose = () => {
    if (registrations.get(name) !== token) return;
    shell.removeStylesheet(name);
    registrations.delete(name);
  };
  if (getOwner()) onCleanup(dispose);
  return dispose;
}

/** Subscribe to output snapshots for the lifetime of the current Solid owner. */
export function useMonitors(): Accessor<readonly Monitor[]> {
  if (!getOwner()) throw new Error("useMonitors requires a Solid owner");
  const shell = shellBridge();
  let subscription = monitorSubscriptions.get(shell);
  if (!subscription) {
    subscription = subscribeMonitors(shell);
    monitorSubscriptions.set(shell, subscription);
  }
  const [monitors, setMonitors] = createSignal(subscription.current());
  subscription.subscribers.add(setMonitors);
  onCleanup(() => {
    subscription.subscribers.delete(setMonitors);
    if (subscription.subscribers.size === 0) {
      monitorSubscriptions.delete(shell);
      subscription.unsubscribe();
    }
  });
  return monitors;
}

const noAnchors: readonly LayerAnchor[] = [];

function normalizeInsets(insets: SurfaceInsets | undefined): Readonly<Record<LayerAnchor, number>> {
  if (insets === undefined) {
    return { top: 0, right: 0, bottom: 0, left: 0 };
  }
  if (typeof insets === "number") {
    return { top: insets, right: insets, bottom: insets, left: insets };
  }
  return {
    top: insets.top ?? 0,
    right: insets.right ?? 0,
    bottom: insets.bottom ?? 0,
    left: insets.left ?? 0,
  };
}

function placementOf(props: LayerSurfaceProps): LayerPlacement {
  const anchor = props.anchor === undefined ? noAnchors : [...props.anchor];
  const margin = props.margin;
  const namespace = props.namespace;
  return {
    output: props.output,
    ...(namespace !== undefined ? { namespace } : {}),
    layer: props.layer ?? "top",
    anchor,
    width: props.width ?? (anchor.includes("left") && anchor.includes("right") ? 0 : 1),
    height: props.height ?? (anchor.includes("top") && anchor.includes("bottom") ? 0 : 1),
    margin: {
      top: margin?.top ?? 0,
      right: margin?.right ?? 0,
      bottom: margin?.bottom ?? 0,
      left: margin?.left ?? 0,
    },
    exclusiveZone: props.exclusiveZone ?? 0,
    keyboard: props.keyboard ?? "none",
  };
}

function bindSurfaceRegion<TMode extends string>(
  read: () => TMode | readonly NativeWindowRect[] | readonly NativeNode[],
  bridge: UiBridge,
  publish: (region: TMode | readonly NativeWindowRect[]) => void,
): void {
  createEffect(
    () => {
      const region = read();
      if (typeof region === "string") return region;
      return region.map(item =>
        "x" in item ? { x: item.x, y: item.y, width: item.width, height: item.height } : item,
      );
    },
    region => {
      if (typeof region === "string") {
        publish(region);
        return;
      }
      const nodes: NativeNode[] = [];
      const fixed: NativeWindowRect[] = [];
      for (const item of region) {
        if ("x" in item) fixed.push(item);
        else nodes.push(item);
      }
      if (!nodes.length) {
        publish(fixed);
        return;
      }

      const boxes = new Map<NativeNode, NativeWindowRect>();
      const setBox = (node: NativeNode, rect: NativeWindowRect | null) => {
        if (!rect || rect.width <= 0 || rect.height <= 0) return boxes.delete(node);
        boxes.set(node, rect);
        return true;
      };
      const publishBoxes = () => publish([...fixed, ...boxes.values()]);
      let initializing = true;
      let disposed = false;
      const observers: Array<() => void> = [];
      try {
        for (const node of nodes) {
          if (bridgeForTarget(node) !== bridge) {
            throw new ReferenceError("Surface region node must belong to the owning surface");
          }
          observers.push(
            bridge.observeGeometry(
              node,
              "borderBox",
              rect => {
                if (!disposed && setBox(node, rect)) publishBoxes();
              },
              attached => {
                if (
                  !disposed &&
                  setBox(node, attached ? bridge.getWindowRect(node) : null) &&
                  !initializing
                ) {
                  publishBoxes();
                }
              },
            ),
          );
        }
      } catch (error) {
        disposed = true;
        for (const dispose of observers) dispose();
        throw error;
      }
      initializing = false;
      publishBoxes();
      return () => {
        disposed = true;
        for (const dispose of observers) dispose();
      };
    },
  );
}

function bindInputRegion(
  props: { readonly inputRegion?: LayerInputRegion },
  bridge: UiBridge,
  publish: (region: NativeInputRegion) => void,
): void {
  bindSurfaceRegion(() => props.inputRegion ?? "full", bridge, publish);
}

type BlurSnapshot =
  | { readonly kind: "mode"; readonly value: unknown }
  | { readonly kind: "array"; readonly items: readonly unknown[] }
  | { readonly kind: "nodes"; readonly nodes: unknown; readonly minOpacity: unknown };

function snapshotBlurRegion(raw: unknown): BlurSnapshot {
  if (raw === undefined || typeof raw === "string") {
    return { kind: "mode", value: raw };
  }
  if (Array.isArray(raw)) {
    const items: unknown[] = [];
    for (let i = 0; i < raw.length; i += 1) {
      const item: unknown = raw[i];
      if (
        typeof item === "object" &&
        item !== null &&
        knownBridgeForNode(item) === undefined &&
        "x" in item
      ) {
        const rect = item as NativeWindowRect;
        items.push({ x: rect.x, y: rect.y, width: rect.width, height: rect.height });
      } else {
        items.push(item);
      }
    }
    return { kind: "array", items };
  }
  if (typeof raw === "object" && raw !== null && knownBridgeForNode(raw) === undefined) {
    const obj = raw as { readonly nodes?: unknown; readonly minOpacity?: unknown };
    const rawNodes = obj.nodes;
    const minOpacity = obj.minOpacity;
    const nodes = Array.isArray(rawNodes) ? [...rawNodes] : rawNodes;
    return { kind: "nodes", nodes, minOpacity };
  }
  return { kind: "mode", value: raw };
}

function validateBlurMinOpacity(value: unknown): number {
  if (value === undefined) return 0.5;
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new TypeError("blurRegion minOpacity must be a finite number");
  }
  if (value < 0 || value > 1) {
    throw new RangeError("blurRegion minOpacity must be within [0, 1]");
  }
  return value;
}

function normalizeBlurSnapshot(snapshot: BlurSnapshot, bridge: UiBridge): NativeBlurRegion {
  if (snapshot.kind === "mode") {
    if (snapshot.value === undefined || snapshot.value === "none") return "none";
    if (snapshot.value === "full") return "full";
    throw new TypeError('blurRegion must be "none", "full", an array, or { nodes, minOpacity? }');
  }
  if (snapshot.kind === "nodes") {
    const minOpacity = validateBlurMinOpacity(snapshot.minOpacity);
    if (!Array.isArray(snapshot.nodes)) {
      throw new TypeError("blurRegion nodes must be an array");
    }
    const nodes: NativeNode[] = [];
    for (const item of snapshot.nodes) {
      const ownerBridge = knownBridgeForNode(item);
      if (!ownerBridge) {
        throw new TypeError("blurRegion nodes must contain only genuine native nodes");
      }
      if (ownerBridge !== bridge) {
        throw new ReferenceError("Surface region node must belong to the owning surface");
      }
      nodes.push(item as NativeNode);
    }
    if (nodes.length === 0) return "none";
    return { nodes, minOpacity };
  }
  const { items } = snapshot;
  if (items.length === 0) return "none";
  if (knownBridgeForNode(items[0]) !== undefined) {
    const nodes: NativeNode[] = [];
    for (const item of items) {
      const ownerBridge = knownBridgeForNode(item);
      if (!ownerBridge) {
        throw new TypeError(
          "blurRegion array cannot mix native nodes with rectangles or invalid entries",
        );
      }
      if (ownerBridge !== bridge) {
        throw new ReferenceError("Surface region node must belong to the owning surface");
      }
      nodes.push(item as NativeNode);
    }
    return { nodes, minOpacity: 0.5 };
  }
  const rects: NativeWindowRect[] = [];
  for (const item of items) {
    if (knownBridgeForNode(item) !== undefined) {
      throw new TypeError("blurRegion array cannot mix rectangles and native nodes");
    }
    if (typeof item !== "object" || item === null) {
      throw new TypeError("blurRegion entry must be a rectangle object");
    }
    const rect = item as NativeWindowRect;
    rects.push({ x: rect.x, y: rect.y, width: rect.width, height: rect.height });
  }
  return rects;
}

function bindBlurRegion(
  props: { readonly blurRegion?: BlurRegion | undefined },
  bridge: UiBridge,
  publish: (region: NativeBlurRegion) => void,
): void {
  createEffect(
    () => snapshotBlurRegion(props.blurRegion),
    snapshot => {
      publish(normalizeBlurSnapshot(snapshot, bridge));
    },
  );
}

interface ManagedContent {
  readonly inputRegion?: LayerInputRegion;
  readonly blurRegion?: BlurRegion | undefined;
  readonly children?: NativeChild;
}

type ManagedSurface =
  | { readonly kind: "layer"; readonly placement: LayerPlacement }
  | { readonly kind: "popup"; readonly placement: PopupPlacement; readonly onDismiss: () => void }
  | { readonly kind: "window"; readonly options: WindowOptions; readonly onDismiss: () => void }
  | { readonly kind: "lock"; readonly output: string };

interface SurfaceRequest {
  readonly id: number;
  readonly close: () => void;
}

/** Own one native request and any regions the compositor attaches to it. */
function mountManagedSurface(
  owner: Owner,
  shell: ShellBridge,
  name: string,
  props: ManagedContent,
  surface: ManagedSurface,
): SurfaceRequest {
  const inheritedTheme = runWithOwner(owner, () => useContext(ThemeCssContext));
  let id: number | undefined;
  const close = () => {
    const request = id;
    if (request === undefined) return;
    id = undefined;
    switch (surface.kind) {
      case "layer":
        shell.closeLayer(request);
        break;
      case "popup":
        shell.closePopup(request);
        break;
      case "window":
        shell.closeWindow(request);
        break;
      case "lock":
        shell.closeLock(request);
        break;
    }
  };
  const attach = (root: NativeNode, bridge: UiBridge) => {
    const request = id;
    if (request === undefined) return () => {};
    let attached = true;
    const dispose = runWithOwner(owner, () =>
      renderRegion(
        () => {
          if (inheritedTheme) {
            createEffect(inheritedTheme, css => {
              bridge.installStylesheet("zui-theme-inherited", css);
            });
            onCleanup(() => bridge.removeStylesheet("zui-theme-inherited"));
          }
          if (surface.kind !== "lock") {
            // A lock region never serves as a popup parent or publishes input/blur regions.
            popupParentRegions.set(bridge, { shell, name });
            onCleanup(() => {
              popupParentRegions.delete(bridge);
            });
            if (surface.kind !== "window") {
              bindInputRegion(props, bridge, region => {
                if (attached && id === request) shell.setInputRegion(request, region);
              });
            }
            bindBlurRegion(props, bridge, region => {
              if (attached && id === request) shell.setBlurRegion(request, region);
            });
          }
          if (inheritedTheme) {
            return provide(ThemeScopeContext, { bridge, scopeClass: null }, props);
          }
          return () => props.children;
        },
        root,
        bridge,
      ),
    );
    return () => {
      attached = false;
      dispose();
    };
  };
  const dismiss = () => {
    if (id === undefined || !("onDismiss" in surface)) return;
    flush(() => {
      close();
      runWithOwner(owner, surface.onDismiss);
    });
  };
  // The host queues attachment until after open returns the request id.
  switch (surface.kind) {
    case "layer":
      id = shell.openLayer(name, surface.placement, attach);
      break;
    case "popup":
      id = shell.openPopup(name, surface.placement, attach, dismiss);
      break;
    case "window":
      id = shell.openWindow(name, surface.options, attach, dismiss);
      break;
    case "lock":
      id = shell.openLock(name, surface.output, attach);
      break;
  }
  return { id, close };
}

interface LayerRequest extends SurfaceRequest {
  readonly name: string;
  readonly output: string | undefined;
  readonly namespace: string | undefined;
}

/** Own a named compositor surface without inserting a node in the parent region. */
export function LayerSurface(props: LayerSurfaceProps): null {
  const owner = getOwner();
  if (!owner) throw new Error("LayerSurface requires a Solid owner");
  const shell = shellBridge();
  let current: LayerRequest | undefined;
  const close = () => {
    if (!current) return;
    const request = current;
    current = undefined;
    request.close();
  };
  onCleanup(close);

  createEffect(
    () => ({ name: props.name, placement: placementOf(props) }),
    ({ name, placement }) => {
      if (
        current &&
        current.name === name &&
        current.output === placement.output &&
        current.namespace === placement.namespace
      ) {
        shell.updateLayer(current.id, placement);
        return;
      }
      close();
      const request = mountManagedSurface(owner, shell, name, props, { kind: "layer", placement });
      current = {
        ...request,
        name,
        output: placement.output,
        namespace: placement.namespace,
      };
    },
  );
  return null;
}

/** Own a compositor popup attached to a named layer or popup in this session. */
export function PopupSurface(props: PopupSurfaceProps): null {
  const owner = getOwner();
  if (!owner) throw new Error("PopupSurface requires a Solid owner");
  const shell = shellBridge();
  const name = createMemo(() => props.name);
  const parent = createMemo(() => props.parent);

  createEffect(
    () => ({ name: name(), parent: parent() }),
    ({ name, parent }) =>
      runWithOwner(owner, () =>
        createRoot(dispose => {
          const [dismissed, dismiss] = createSignal(false);
          const [nodeAnchor, setNodeAnchor] = createSignal<{
            node: NativeNode;
            rect: NativeWindowRect;
          }>();
          let current: SurfaceRequest | undefined;
          const close = () => {
            const request = current;
            current = undefined;
            request?.close();
          };
          onCleanup(close);

          createEffect(
            () => (dismissed() ? undefined : props.anchorNode),
            node => {
              setNodeAnchor(undefined);
              if (!node) return;
              const bridge = bridgeFor(node);
              const region = popupParentRegions.get(bridge);
              if (region?.shell !== shell || region.name !== parent) {
                console.warn(
                  `PopupSurface "${name}": anchorNode must belong to parent surface "${parent}"`,
                );
                return;
              }
              const publish = (rect: NativeWindowRect | null) => {
                setNodeAnchor(
                  rect && rect.width > 0 && rect.height > 0 ? { node, rect } : undefined,
                );
              };
              return bridge.observeGeometry(node, "borderBox", publish, attached => {
                publish(attached ? bridge.getWindowRect(node) : null);
              });
            },
          );

          createEffect(
            (): PopupPlacement | undefined => {
              if (dismissed()) return;
              const anchor = nodeAnchor();
              const rect =
                props.anchorRect ??
                (anchor && anchor.node === props.anchorNode ? anchor.rect : undefined);
              if (!rect) return;
              const placement = props.placement;
              const offset = props.offset;
              return {
                parent,
                anchorRect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
                anchor: placement?.anchor ?? "bottom-left",
                gravity: placement?.gravity ?? "bottom-right",
                offset: { x: offset?.x ?? 0, y: offset?.y ?? 0 },
                slide: placement?.slide ?? true,
                flip: placement?.flip ?? true,
                resize: placement?.resize ?? false,
                reactive: placement?.reactive ?? false,
                grab: props.grab ?? false,
                width: props.width,
                height: props.height ?? "auto",
                geometryInsets: normalizeInsets(props.geometryInsets),
                ...(props.minHeight !== undefined ? { minHeight: props.minHeight } : {}),
                ...(props.maxHeight !== undefined ? { maxHeight: props.maxHeight } : {}),
              };
            },
            placement => {
              if (!placement) {
                close();
                return;
              }
              if (current) {
                shell.updatePopup(current.id, placement);
                return;
              }
              current = mountManagedSurface(owner, shell, name, props, {
                kind: "popup",
                placement,
                onDismiss: () => {
                  current = undefined;
                  dismiss(true);
                  props.onDismiss?.();
                },
              });
            },
          );
          return dispose;
        }),
      ),
  );
  return null;
}

/** Own a compositor-managed toplevel window (xdg_toplevel) without inserting a node in the parent region. */
export function WindowSurface(props: WindowSurfaceProps): null {
  const owner = getOwner();
  if (!owner) throw new Error("WindowSurface requires a Solid owner");
  const shell = shellBridge();
  const name = createMemo(() => props.name);
  const appId = createMemo(() => props.appId);
  const transparent = createMemo(() => props.transparent ?? false);

  createEffect(
    () => ({ name: name(), appId: appId(), transparent: transparent() }),
    ({ name, appId, transparent }) =>
      runWithOwner(owner, () =>
        createRoot(dispose => {
          const [closed, setClosed] = createSignal(false);
          let current: SurfaceRequest | undefined;
          const close = () => {
            const request = current;
            current = undefined;
            request?.close();
          };
          onCleanup(close);

          createEffect(
            (): WindowOptions | undefined => {
              if (closed()) return;
              return {
                title: props.title,
                ...(appId !== undefined ? { appId } : {}),
                width: props.width,
                height: props.height,
                ...(props.minWidth !== undefined ? { minWidth: props.minWidth } : {}),
                ...(props.minHeight !== undefined ? { minHeight: props.minHeight } : {}),
                ...(props.maxWidth !== undefined ? { maxWidth: props.maxWidth } : {}),
                ...(props.maxHeight !== undefined ? { maxHeight: props.maxHeight } : {}),
                resizable: props.resizable ?? true,
                decorations: props.decorations ?? "full",
                transparent,
              };
            },
            options => {
              if (!options) {
                close();
                return;
              }
              if (current) {
                shell.updateWindow(current.id, options);
                return;
              }
              current = mountManagedSurface(owner, shell, name, props, {
                kind: "window",
                options,
                onDismiss: () => {
                  current = undefined;
                  setClosed(true);
                  props.onClose?.();
                },
              });
            },
          );
          return dispose;
        }),
      ),
  );
  return null;
}

/** Request compositor locking. Unlock only from an explicit authorized application action. */
export function requestSessionLock(): SessionLockRequest {
  const [state, setState] = createSignal<SessionLockState>("unlocked");
  // Registration delivers the initial state synchronously, during the caller's setup.
  let update: (next: SessionLockState) => void = setState;
  const raw = shellBridge().requestSessionLock(next => update(next));
  update = next => {
    flush(() => setState(next));
  };
  const { unlock, unsubscribe: dispose } = raw;
  if (getOwner()) onCleanup(dispose);
  return Object.defineProperty({ state, unlock, dispose }, "id", {
    value: raw.id,
    enumerable: true,
    writable: false,
    configurable: false,
  }) as SessionLockRequest;
}

/** Mount content on an output while locked, without owning the underlying lock role. */
export function SessionLockSurface(props: SessionLockSurfaceProps): null {
  const owner = getOwner();
  if (!owner) throw new Error("SessionLockSurface requires a Solid owner");
  const shell = shellBridge();
  let current: { name: string; output: string; close: () => void } | undefined;
  const close = () => {
    const previous = current;
    current = undefined;
    previous?.close();
  };
  onCleanup(close);
  createEffect(
    () => [props.name, props.output] as const,
    ([name, output]) => {
      if (current?.name === name && current.output === output) return;
      close();
      const request = mountManagedSurface(owner, shell, name, props, { kind: "lock", output });
      current = { name, output, close: request.close };
    },
  );
  return null;
}

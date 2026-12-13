export type CatalogSource =
  | "@hewel/zgui"
  | "@hewel/zgui-services"
  | "@hewel/zgui/primitives"
  | "@hewel/zgui/router"
  | "@hewel/zgui/dnd"
  | "@hewel/zgui/shell-host"
  | "@hewel/zgui/icons"
  | "@hewel/zgui/renderer"
  | "@hewel/zgui/canvas-buffer";

export type KnownImportSource = CatalogSource | "@hewel/zgui/components" | "#solid";

export type CallbackOwnerPolicy = "owned" | "ownerless" | "forbid-cleanup";

export type SymbolRole =
  | "unthemed-primitive"
  | "static-stylesheet"
  | "raw-insert"
  | "context-factory"
  | "signal-factory"
  | "effect";

export interface SymbolContract {
  readonly preflight: "safe" | "forbid";
  readonly ownerCleanup: "none" | "optional" | "required";
  readonly disposable: boolean;
  readonly callbacks?: Readonly<Record<number, CallbackOwnerPolicy>>;
  readonly role?: SymbolRole;
}

export interface SymbolRef {
  readonly source: KnownImportSource;
  readonly name: string;
}

export interface ResolvedSymbol {
  readonly source: KnownImportSource;
  readonly name: string;
  readonly contract: SymbolContract;
}

function makeContract(overrides: Partial<SymbolContract> = {}): SymbolContract {
  return Object.freeze({
    preflight: overrides.preflight ?? "safe",
    ownerCleanup: overrides.ownerCleanup ?? "none",
    disposable: overrides.disposable ?? false,
    ...(overrides.callbacks !== undefined ? { callbacks: Object.freeze(overrides.callbacks) } : {}),
    ...(overrides.role !== undefined ? { role: overrides.role } : {}),
  });
}

const PURE = makeContract();
const OWNER_OPT = makeContract({ ownerCleanup: "optional" });
const OWNER_REQ = makeContract({ ownerCleanup: "required" });
const OWNER_DISPOSABLE = makeContract({ ownerCleanup: "optional", disposable: true });
const HOST_STATELESS = makeContract({ preflight: "forbid" });
const HOST_OPT = makeContract({ preflight: "forbid", ownerCleanup: "optional" });
const HOST_REQ = makeContract({ preflight: "forbid", ownerCleanup: "required" });
const HOST_DISPOSABLE = makeContract({
  preflight: "forbid",
  ownerCleanup: "optional",
  disposable: true,
});
const UNTHEMED = makeContract({ role: "unthemed-primitive" });
const STATIC_SHEET = makeContract({
  ownerCleanup: "optional",
  disposable: true,
  role: "static-stylesheet",
});
const OWNED_ARG0 = makeContract({ callbacks: { 0: "owned" } });
const OWNED_ARG1 = makeContract({ callbacks: { 1: "owned" } });
const FORBID_ARG0 = makeContract({ callbacks: { 0: "forbid-cleanup" } });
const EFFECT = makeContract({
  role: "effect",
  callbacks: { 0: "owned", 1: "ownerless" },
});
const SIGNAL = makeContract({ role: "signal-factory" });
const CONTEXT = makeContract({ role: "context-factory" });
const RAW_INSERT = makeContract({ role: "raw-insert" });

function sealMap<T extends Record<string, SymbolContract>>(entries: T): Readonly<T> {
  return Object.freeze(entries);
}

export const EXPORT_CATALOG: Readonly<
  Record<CatalogSource, Readonly<Record<string, SymbolContract>>>
> = Object.freeze({
  "@hewel/zgui": sealMap({
    Button: UNTHEMED,
    Errored: PURE,
    For: PURE,
    Image: PURE,
    LayerSurface: PURE,
    LayoutGroup: PURE,
    Loading: PURE,
    Match: PURE,
    MotionConfig: PURE,
    PopupSurface: PURE,
    Portal: PURE,
    Repeat: PURE,
    SessionLockSurface: PURE,
    Show: PURE,
    Switch: PURE,
    TextArea: UNTHEMED,
    TextField: UNTHEMED,
    Transition: PURE,
    VirtualGrid: PURE,
    VirtualList: PURE,
    VirtualSection: PURE,
    WindowSurface: PURE,
    action: PURE,
    beginWindowMoveDrag: PURE,
    clearDocumentSelection: PURE,
    closeWindow: PURE,
    createCanvasBuffer: PURE,
    createCanvasScene: OWNER_DISPOSABLE,
    createContext: CONTEXT,
    createDelay: OWNER_OPT,
    createDevState: PURE,
    createEffect: EFFECT,
    createInterval: OWNER_DISPOSABLE,
    createMemo: OWNED_ARG0,
    createProjection: PURE,
    createSignal: SIGNAL,
    createSpring: OWNER_OPT,
    createStore: PURE,
    createTimeout: OWNER_OPT,
    createVirtualItems: PURE,
    cx: PURE,
    flush: PURE,
    focus: PURE,
    getBackgroundBlurMode: PURE,
    getBackgroundBlurSupported: PURE,
    getCapsLock: PURE,
    getDocumentSelection: PURE,
    getLayoutMetrics: PURE,
    getOwner: PURE,
    getReducedMotion: PURE,
    getSelection: PURE,
    getSessionGeneration: PURE,
    getTextContent: PURE,
    getWindowRect: PURE,
    getWindowState: PURE,
    isAnimating: PURE,
    isPending: PURE,
    latest: PURE,
    lockScroll: OWNER_DISPOSABLE,
    merge: PURE,
    mountShellStylesheet: STATIC_SHEET,
    mountStylesheet: STATIC_SHEET,
    observeGeometry: OWNER_DISPOSABLE,
    omit: PURE,
    onCleanup: OWNER_REQ,
    onCloseRequest: OWNER_DISPOSABLE,
    onSettled: FORBID_ARG0,
    precedes: PURE,
    reconcile: PURE,
    refresh: PURE,
    registerDismissLayer: OWNER_DISPOSABLE,
    renderApp: OWNED_ARG0,
    renderShell: OWNED_ARG0,
    requestActivationToken: PURE,
    requestSessionLock: HOST_DISPOSABLE,
    runWithOwner: OWNED_ARG1,
    scrollBy: PURE,
    scrollIntoView: PURE,
    scrollTo: PURE,
    selectAll: PURE,
    selectDocumentAll: PURE,
    setDocumentSelection: PURE,
    setReducedMotion: PURE,
    setSelection: PURE,
    setTransformOverride: PURE,
    setWindowDecorations: PURE,
    setWindowFullscreen: PURE,
    setWindowMaximized: PURE,
    setWindowMinimized: PURE,
    setWindowTitle: PURE,
    snapshot: PURE,
    sortVirtualIndices: PURE,
    startInternalDrag: OWNER_OPT,
    startOutboundDrag: OWNER_OPT,
    trapFocus: OWNER_DISPOSABLE,
    untrack: PURE,
    useCapsLock: OWNER_REQ,
    useContext: PURE,
    useMonitors: OWNER_REQ,
    useWindowState: OWNER_REQ,
  }),

  "@hewel/zgui-services": sealMap({
    addZonedDuration: HOST_STATELESS,
    captureNodePng: HOST_STATELESS,
    clearGrants: HOST_STATELESS,
    clipboardReadImage: HOST_OPT,
    clipboardReadSystemEntries: HOST_OPT,
    clipboardReadText: HOST_OPT,
    collatorSortIndices: HOST_STATELESS,
    compareStrings: HOST_STATELESS,
    connectTypedUnixSocket: HOST_DISPOSABLE,
    connectUnixSocket: HOST_DISPOSABLE,
    connectWebSocket: HOST_DISPOSABLE,
    createHostQuery: HOST_REQ,
    createKvState: HOST_REQ,
    createScopedFetch: PURE,
    createUnixSocketRpc: HOST_DISPOSABLE,
    formatDateTime: HOST_STATELESS,
    fromZonedDateTime: HOST_STATELESS,
    getAuthorizedEndpoint: HOST_STATELESS,
    getAuthorizedImagePrefix: HOST_STATELESS,
    getCalendarLabels: HOST_STATELESS,
    getInitialActivation: HOST_STATELESS,
    getResolvedCapabilities: HOST_STATELESS,
    getSystemLocale: HOST_STATELESS,
    getSystemTimeZone: HOST_STATELESS,
    httpRequest: HOST_OPT,
    isValidTimeZone: HOST_STATELESS,
    listBookmarks: HOST_STATELESS,
    listFontFamilies: HOST_STATELESS,
    listGrants: HOST_STATELESS,
    listTrash: HOST_STATELESS,
    listVolumes: HOST_STATELESS,
    loadCachedThumbnail: HOST_STATELESS,
    loadImageAsset: HOST_DISPOSABLE,
    loadImageBytes: HOST_DISPOSABLE,
    loadImagePixels: HOST_DISPOSABLE,
    loadSystemImage: HOST_OPT,
    loadTextAsset: HOST_OPT,
    onActivation: HOST_DISPOSABLE,
    onControlMessage: HOST_DISPOSABLE,
    openAuthorizedDirectory: HOST_DISPOSABLE,
    openDatabase: HOST_DISPOSABLE,
    openDirectoryDialog: HOST_OPT,
    openDroppedSystemDirectory: HOST_DISPOSABLE,
    openEventStream: HOST_DISPOSABLE,
    openExternal: HOST_STATELESS,
    openFileDialog: HOST_OPT,
    openKvStore: HOST_DISPOSABLE,
    openSystemDirectory: HOST_DISPOSABLE,
    openSystemDirectoryDialog: HOST_OPT,
    persistHandle: HOST_STATELESS,
    persistSystemGrant: HOST_STATELESS,
    readClipboardImage: HOST_STATELESS,
    readClipboardSystemEntries: HOST_STATELESS,
    readClipboardText: HOST_STATELESS,
    readSystemFileBytes: HOST_STATELESS,
    readSystemFileText: HOST_STATELESS,
    readTextAsset: HOST_STATELESS,
    registerImageAsset: HOST_STATELESS,
    registerImageBytes: HOST_STATELESS,
    registerImagePixels: HOST_STATELESS,
    registerSystemImage: HOST_STATELESS,
    restoreBookmark: HOST_OPT,
    restoreSystemGrant: HOST_OPT,
    revokeBookmark: HOST_STATELESS,
    revokeGrant: HOST_STATELESS,
    saveCachedThumbnail: HOST_STATELESS,
    saveFileDialog: HOST_OPT,
    spawnCommand: HOST_OPT,
    spawnWorker: HOST_DISPOSABLE,
    startFileJob: HOST_STATELESS,
    startOutboundSystemDrag: HOST_OPT,
    startRenameJob: HOST_STATELESS,
    toZonedDateTime: HOST_STATELESS,
    watchDirectory: HOST_DISPOSABLE,
    watchSystemDirectory: HOST_DISPOSABLE,
    watchVolumes: HOST_DISPOSABLE,
    writeClipboardImage: HOST_STATELESS,
    writeClipboardSystemEntries: HOST_STATELESS,
    writeClipboardText: HOST_STATELESS,
  }),

  "@hewel/zgui/primitives": sealMap({
    MenuCheckboxItemPrimitive: PURE,
    MenuItemPrimitive: PURE,
    MenuListPrimitive: PURE,
    MenuRadioGroupPrimitive: PURE,
    MenuRadioItemPrimitive: PURE,
    MenuRootPrimitive: PURE,
    MenuSubContentPrimitive: PURE,
    MenuSubPrimitive: PURE,
    MenuSubTriggerPrimitive: PURE,
    RadioGroupPrimitive: PURE,
    RadioItemPrimitive: PURE,
    SliderPrimitive: PURE,
    createDelayed: PURE,
    createDismissLayer: OWNER_DISPOSABLE,
    createMarqueeSelection: OWNER_OPT,
    createOverlayState: OWNER_OPT,
    createPresence: OWNER_REQ,
    createRetainedPresence: OWNER_REQ,
    createRovingFocus: PURE,
    createSelectionModel: PURE,
    createVirtualFocus: OWNER_OPT,
    groupOrientation: PURE,
    headingToward: PURE,
  }),

  "@hewel/zgui/router": sealMap({
    Link: PURE,
    Outlet: PURE,
    RouterProvider: PURE,
    bindControlNavigation: OWNER_DISPOSABLE,
    buildPath: PURE,
    createRouter: OWNER_OPT,
    joinPaths: PURE,
    matchPattern: PURE,
    normalizePath: PURE,
    parseSearch: PURE,
    serializeSearch: PURE,
    useBeforeLeave: OWNER_DISPOSABLE,
    useLocation: PURE,
    useMatch: PURE,
    useNavigate: PURE,
    useParams: PURE,
    useRouter: PURE,
    useSearchParams: PURE,
  }),

  "@hewel/zgui/dnd": sealMap({
    startInternalDrag: OWNER_OPT,
    startOutboundDrag: OWNER_OPT,
  }),

  "@hewel/zgui/shell-host": sealMap({
    SessionLockSurface: PURE,
    getOverlayStatus: HOST_STATELESS,
    listApprovedExtensionEntries: HOST_STATELESS,
    listApprovedPluginEntries: HOST_STATELESS,
    loadApprovedExtensionEntry: HOST_STATELESS,
    loadApprovedPluginEntry: HOST_STATELESS,
    onBeforeSessionCommit: HOST_STATELESS,
    onSessionCommitted: HOST_STATELESS,
    registerSessionHandoff: HOST_STATELESS,
    registerSharedRuntimeModules: HOST_STATELESS,
    requestSessionLock: HOST_DISPOSABLE,
    takeSessionHandoff: HOST_STATELESS,
  }),

  "@hewel/zgui/icons": sealMap({
    ALERT_CIRCLE: PURE,
    ALERT_TRIANGLE: PURE,
    ARROW_DOWN: PURE,
    ARROW_LEFT: PURE,
    ARROW_RIGHT: PURE,
    ARROW_UP: PURE,
    CHECK: PURE,
    CHECK_CIRCLE: PURE,
    CHEVRON_DOWN: PURE,
    CHEVRON_LEFT: PURE,
    CHEVRON_RIGHT: PURE,
    CHEVRON_UP: PURE,
    CROSS: PURE,
    CROSS_CIRCLE: PURE,
    DISC: PURE,
    DOT: PURE,
    ELLIPSIS: PURE,
    INFO: PURE,
    Icon: PURE,
    MINUS: PURE,
    PANEL_LEFT: PURE,
    PLUS: PURE,
    SEARCH: PURE,
    SPINNER: PURE,
  }),

  "@hewel/zgui/renderer": sealMap({
    applyRef: PURE,
    createComponent: PURE,
    createElement: PURE,
    createElementWithText: PURE,
    createTextNode: PURE,
    effect: makeContract({ callbacks: { 0: "owned", 1: "ownerless" } }),
    flush: PURE,
    insert: RAW_INSERT,
    insertNode: PURE,
    instantiateTemplate: makeContract({ callbacks: { 2: "owned", 3: "ownerless" } }),
    isStaticObj: PURE,
    isStaticPrim: PURE,
    memo: OWNED_ARG0,
    mergeProps: PURE,
    mountOwned: OWNED_ARG0,
    ref: PURE,
    render: OWNED_ARG0,
    renderRegion: OWNED_ARG0,
    setProp: PURE,
    setTemplateSlot: PURE,
    spread: PURE,
  }),
  "@hewel/zgui/canvas-buffer": sealMap({
    createCanvasBuffer: PURE,
  }),
});

const SOLID_INTERNAL_CONTRACTS: Readonly<Record<string, SymbolContract>> = sealMap({
  createRoot: OWNED_ARG0,
  createRenderEffect: EFFECT,
  createTrackedEffect: FORBID_ARG0,
});

export const NATIVE_JSX_TAGS: ReadonlySet<string> = new Set([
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
]);

export const ZGUI_COMPONENT_SOURCES: ReadonlySet<string> = new Set([
  "@hewel/zgui",
  "@hewel/zgui/components",
  "@hewel/zgui/primitives",
  "@hewel/zgui/icons",
  "@hewel/zgui/router",
]);

const DIRECT_SOURCES = new Set<string>([
  ...Object.keys(EXPORT_CATALOG),
  "@hewel/zgui/components",
  "#solid",
]);

export function isKnownImportSource(value: string): value is KnownImportSource {
  return DIRECT_SOURCES.has(value);
}

export function contractOf(ref: SymbolRef | null | undefined): SymbolContract | null {
  if (!ref) return null;
  if (ref.source === "#solid") {
    return (
      (Object.hasOwn(SOLID_INTERNAL_CONTRACTS, ref.name)
        ? SOLID_INTERNAL_CONTRACTS[ref.name]
        : undefined) ??
      (Object.hasOwn(EXPORT_CATALOG["@hewel/zgui"], ref.name)
        ? EXPORT_CATALOG["@hewel/zgui"][ref.name]
        : undefined) ??
      null
    );
  }
  if (ref.source === "@hewel/zgui/components") return null;
  const mod = EXPORT_CATALOG[ref.source];
  if (Object.hasOwn(mod, ref.name)) return mod[ref.name] ?? null;
  if (ref.source === "@hewel/zgui" && Object.hasOwn(SOLID_INTERNAL_CONTRACTS, ref.name)) {
    return SOLID_INTERNAL_CONTRACTS[ref.name] ?? null;
  }
  return null;
}

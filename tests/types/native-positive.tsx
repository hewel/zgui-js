import * as Z from "@hewel/zgui";
import type {
  Accessor,
  BackgroundBlurMode,
  BlurRegion,
  CloseRequestEvent,
  Component,
  Context,
  NativeAnimationEvent,
  NativeContextMenuEvent,
  NativeKeyEvent,
  NativeNode,
  NativePointerBoundaryEvent,
  NativeTransitionEvent,
  NativeViewport,
  NativeWheelEvent,
  SessionLockRequest,
  SessionLockState,
  Spring,
  Store,
  StoreReturn,
  StoreSetter,
  SurfaceInsets,
  VirtualListController,
  VirtualListProps,
  VirtualSectionProps,
  WindowState,
} from "@hewel/zgui";
import { createRetainedPresence, createVirtualFocus, headingToward } from "@hewel/zgui/primitives";
import type { PresenceController, RetainedPresenceController } from "@hewel/zgui/primitives";

export function NativeProjection(props: { page: "compact" | "expanded" }) {
  const [moving, setMoving] = Z.createSignal(false);
  return (
    <Z.MotionConfig spring={{ stiffness: 210, velocityPrecision: 0.05 }} reducedMotion={false}>
      <Z.LayoutGroup>
        <Z.Transition
          value={props.page}
          mode="slide"
          direction="left"
          distance={16}
          duration={160}
          layout="size"
        >
          {current => (
            <row
              layout={!moving()}
              layoutId="artwork"
              layoutKey={current}
              onClick={() => setMoving(true)}
            >
              <text layout="position">{current}</text>
            </row>
          )}
        </Z.Transition>
      </Z.LayoutGroup>
    </Z.MotionConfig>
  );
}

type AssertBoundary<T extends true> = T;
export type BoundaryHasNoPointerActions = AssertBoundary<
  Extract<
    "releasePointer" | "capturePointer" | "activateNow",
    keyof NativePointerBoundaryEvent
  > extends never
    ? true
    : false
>;
export type ContextMenuHasNoPointerActions = AssertBoundary<
  Extract<
    "releasePointer" | "capturePointer" | "activateNow",
    keyof NativeContextMenuEvent
  > extends never
    ? true
    : false
>;

// Solid 2.0 store, projection, reconcile, snapshot, refresh, memo/effect prev-value.
const [count, setCount] = Z.createSignal(0);
const [optional, setOptional] = Z.createSignal<string>();
setOptional();
const doubled = Z.createMemo(() => count() * 2);
const previous = Z.createMemo<number>(v => (v ?? 0) + count());
const [state, setState] = Z.createStore({ items: ["a"] });
interface ReadonlyPrefs {
  readonly fontSize: number;
  readonly note?: string;
  readonly nested: { readonly label: string };
}
const prefsReturn: StoreReturn<ReadonlyPrefs> = Z.createStore<ReadonlyPrefs>(
  { fontSize: 14, nested: { label: "v1" } },
  { name: "prefs", shallow: true },
);
const [prefsStore, setPrefsStore]: [Store<ReadonlyPrefs>, StoreSetter<ReadonlyPrefs>] = prefsReturn;
setPrefsStore(draft => {
  draft.fontSize = 16;
  draft.note = (draft.note as string | undefined) ?? "updated";
  draft.nested = { label: "v2" };
});
export const prefsSnap: ReadonlyPrefs = Z.snapshot(prefsStore);
const projected = Z.createProjection(
  draft => {
    draft.total = count();
  },
  { total: 0 },
  { key: "id", seedLoadingValue: true },
);
const seedlessProj = Z.createProjection(() => ({ count: count() }));
const asyncProj = Z.createProjection(async () => ({ count: count() }));
const streamProj = Z.createProjection(async function* () {
  yield { count: count() };
});
const [derivedStore, setDerivedStore] = Z.createStore(
  async draft => {
    draft.total = count();
  },
  { total: 0 },
  { name: "derived" },
);
const [seedlessStore] = Z.createStore(() => ({ active: count() > 0 }));
void [projected, seedlessProj, asyncProj, streamProj, derivedStore, seedlessStore].map(Z.refresh);
setDerivedStore(Z.reconcile({ total: 5 }));
const reconciled: (items: string[]) => void = Z.reconcile(["c"], null);
setState(draft => reconciled(draft.items));
Z.createEffect(
  () => [doubled(), previous()] as const,
  ([d, p]) => void (d + p),
);
Z.createEffect<number>(
  v => (v ?? 0) + count(),
  (next, prev) => void [next, prev],
);
setCount(v => v + 1);
Z.untrack(() => optional());
void state;

// Context + merge/omit prop splitting.
const ThemeCtx: Context<{ accent: string }> = Z.createContext({ accent: "blue" });
export const fallbackCtx: string | undefined = Z.createContext<string>().defaultValue;
const SplitLabel: Component<{ title: string; detail?: string; flag?: boolean }> = props => {
  const theme = Z.useContext(ThemeCtx);
  const rest = Z.omit(props, "flag");
  const merged = Z.merge({ flag: false }, props);
  const title: string = rest.title;
  const flag: boolean | undefined = props.flag ?? merged.flag;
  return <text>{`${title}:${String(flag)}:${theme.accent}:${rest.detail ?? ""}`}</text>;
};

// Spring, retained presence, virtual focus, observeGeometry kind-narrowing.
const sprung: Spring = Z.createSpring(count, { stiffness: () => 220, damping: () => 18, mass: 1 });
export const sprungVal: number = (sprung satisfies Accessor<number>)();
sprung.jump(0);
sprung.impulse(120);
sprung.configure({ stiffness: 300, damping: 24 });
const [retainedInput] = Z.createSignal<{ id: string } | null>(null);
const retained: RetainedPresenceController<{ id: string }> = createRetainedPresence(retainedInput, {
  settled: sprung.settled,
});
export const retainedCheck: readonly [PresenceController, { id: string } | undefined] = [
  retained,
  retained.value(),
];

export function forwardSection<T>(p: VirtualSectionProps<T>) {
  return Z.VirtualSection(p);
}

export function forwardList<T>(p: VirtualListProps<T>) {
  return Z.VirtualList(p);
}

let assigned!: NativeNode;
const [refNode, setRefNode] = Z.createSignal<NativeNode | null>(null);
const [listCtrl, setListCtrl] = Z.createSignal<VirtualListController | null>(null);
Z.observeGeometry(assigned, "borderBox", rect => rect.x.toFixed(2));
Z.observeGeometry(assigned, "borderSize", size => size.width.toFixed(2));
Z.observeGeometry(assigned, "contentSize", size => size.width.toFixed(2));
Z.observeGeometry(assigned, "scrollPosition", pos => pos.offset.x + pos.scrollport.height);
Z.observeGeometry(assigned, "viewport", (vp: NativeViewport) => vp.width + vp.scale);
Z.observeGeometry(refNode, "scrollPosition", pos => void pos.offset.y);

const vf = createVirtualFocus<{ readonly id: string; readonly disabled?: boolean }>({
  items: () => [{ id: "a" }, { id: "b", disabled: true }],
  getId: item => item.id,
  isDisabled: item => !!item.disabled,
  columns: () => 4,
  horizontalKeys: "whenEmpty",
  onActivate: item => void (item.id satisfies string),
});
export const vfProbe: readonly [string | null, NativeNode | null, () => void] = [
  vf.activeId(),
  vf.activeNode(),
  vf.register("a", assigned),
];

// Blur/insets, window state, lock modifiers, headingToward.
export const blurSamples: readonly BlurRegion[] = [
  "none",
  "full",
  [{ x: 4, y: 8, width: 120, height: 40 }],
  [assigned],
];
export const blurMode: "none" | "region" | "shape" | "unknown" =
  Z.getBackgroundBlurMode() satisfies BackgroundBlurMode;
export const blurSupported: boolean = Z.getBackgroundBlurSupported();
export const insetSamples: readonly SurfaceInsets[] = [28, { top: 12, right: 24, bottom: 32 }];
export const lockMods = (ev: NativeKeyEvent): [boolean, boolean] => [
  ev.modifiers.capsLock,
  ev.modifiers.numLock,
];
export const winAccessor: Accessor<WindowState> = Z.useWindowState();
export const headingCheck: boolean = headingToward(
  { x: 0, y: 0 },
  { x: 1, y: 1 },
  { x: 2, y: 0, width: 10, height: 10 },
);
Z.onCloseRequest((e: CloseRequestEvent) => {
  if (!e.defaultPrevented) e.preventDefault();
})();

export function mount(root: NativeNode): () => void {
  return Z.renderApp(
    () => (
      <ThemeCtx value={{ accent: "red" }}>
        <SplitLabel title="ok" flag />
        <scroll
          ref={setRefNode}
          onWheel={(e: NativeWheelEvent) => void (e.delta.unit satisfies "lines" | "pixels")}
        />
        <Z.Button
          onPointerDown={e => e.capturePointer()}
          onContextMenu={(e: NativeContextMenuEvent) => e.preventDefault()}
          onKeyDown={e =>
            void [e.character satisfies string | null, e.isComposing satisfies boolean]
          }
        >
          Go
        </Z.Button>
        <Z.TextField
          onInput={e =>
            void [e.value, e.selection.start, e.valueChange satisfies "input" | "committed"]
          }
        />
        <box
          onAnimationEnd={(e: NativeAnimationEvent) => void e.animationName}
          onTransitionRun={(e: NativeTransitionEvent) => void e.propertyName}
        />
        <Z.For each={[{ id: 1 }]}>{(item, idx) => <text>{`${item.id}:${idx()}`}</text>}</Z.For>
        <Z.For each={["a"]} keyed={false}>
          {(item, idx) => <text>{`${idx}:${item()}`}</text>}
        </Z.For>
        <Z.Show when={count()}>{v => <text>{v()}</text>}</Z.Show>
        <Z.Show when={{ name: "x" }} keyed>
          {v => <text>{v.name}</text>}
        </Z.Show>
        <Z.Loading fallback={<text>...</text>}>
          <Z.Errored fallback={err => <text>{String(err())}</text>}>
            <Z.VirtualList
              each={[{ id: 1, name: "a" }]}
              itemHeight={32}
              keyed={item => item.id}
              controller={setListCtrl}
            >
              {(item, idx) => <text>{`${idx()}:${item().name}`}</text>}
            </Z.VirtualList>
            <Z.VirtualGrid each={[1, 2]} itemHeight={64} minColumnWidth={120}>
              {(item, idx) => <text>{`${idx()}:${item}`}</text>}
            </Z.VirtualGrid>
            <scroll ref={setRefNode}>
              <Z.VirtualSection each={[{ id: 1, name: "s" }]} itemHeight={32} keyed={it => it.id}>
                {(item, idx) => <text>{`${idx()}:${item().name}`}</text>}
              </Z.VirtualSection>
              <Z.VirtualSection
                scrollElement={refNode}
                count={100}
                itemAt={i => `row-${i}`}
                itemHeight={28}
                keyed="slot"
                controller={setListCtrl}
              >
                {(item, idx) => <text>{`${idx()}:${item()}`}</text>}
              </Z.VirtualSection>
              <Z.VirtualSection each={[10, 20]} estimatedItemHeight={40}>
                {(item, idx) => <text>{`${idx()}:${item}`}</text>}
              </Z.VirtualSection>
            </scroll>
          </Z.Errored>
        </Z.Loading>
      </ThemeCtx>
    ),
    root,
  );
}
void listCtrl;

export function mountShell(): () => void {
  return Z.renderShell(() => {
    const monitors = Z.useMonitors();
    const lock: SessionLockRequest = Z.requestSessionLock();
    const gen: number = Z.getSessionGeneration();
    return (
      <Z.For each={monitors()} keyed={m => m.id}>
        {m => (
          <Z.SessionLockSurface name={`lock-${m().id}`} output={m().id}>
            <text>{`${gen}:${lock.id}:${((): SessionLockState => lock.state())()}`}</text>
          </Z.SessionLockSurface>
        )}
      </Z.For>
    );
  });
}

// Ambient ES2023 & Web/WinterCG globals not covered in strict-optional-positive.tsx.
export const es2023 = [
  [3, 1, 2].toSorted((a, b) => a - b),
  [1, 2].toReversed(),
  [1, 2].toSpliced(0, 1, 9),
  [1, 2].with(0, 7),
  [1, 2].findLast(n => n > 0),
  [1, 2].findLastIndex(n => n > 0),
];
const symKey = Symbol("k");
new WeakMap<symbol, number>().set(symKey, 1);
new WeakSet<symbol>().add(symKey);
const domErr = new DOMException("aborted", "AbortError");
export const domAsErr: Error = domErr;
export const domCodes: readonly number[] = [
  domErr.code,
  DOMException.NOT_SUPPORTED_ERR,
  DOMException.TYPE_MISMATCH_ERR,
  DOMException.ABORT_ERR,
  DOMException.QUOTA_EXCEEDED_ERR,
  DOMException.TIMEOUT_ERR,
];
class CustomBus extends EventTarget {
  override dispatchEvent(event: Event): boolean {
    return super.dispatchEvent(event);
  }
}
const bus = new CustomBus();
bus.addEventListener("ping", { handleEvent: ev => void ev.target }, false);
export const busResult: boolean = bus.dispatchEvent(new Event("ping"));
const ac = new AbortController();
ac.signal.onabort = ev => void ev.type;
ac.signal.throwIfAborted();
export const randBig: BigUint64Array = crypto.getRandomValues(new BigUint64Array(2));
export const uuidStr: `${string}-${string}-${string}-${string}-${string}` = crypto.randomUUID();
export const globals = [globalThis.crypto, globalThis.performance, globalThis.console];

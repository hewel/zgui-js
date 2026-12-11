import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { types as utilTypes } from "node:util";
import { bundle } from "../../packages/build/src/build.ts";

const nativeQueueMicrotask = globalThis.queueMicrotask.bind(globalThis);
const hostMicrotasks = new WeakMap();
globalThis.queueMicrotask = fn => {
  const q = hostMicrotasks.get(globalThis.__zguiShell) ?? hostMicrotasks.get(globalThis.__zgui);
  if (q) q.push(fn);
  else nativeQueueMicrotask(fn);
};

const toKebab = k => (k.startsWith("--") ? k : k.replace(/[A-Z]/g, m => `-${m.toLowerCase()}`));
const ZERO_MODS = {
  shift: false,
  control: false,
  alt: false,
  meta: false,
  capsLock: false,
  numLock: false,
};
const PTR_DEFAULTS = {
  position: { x: 0, y: 0 },
  pointerId: "1",
  pointerKind: "mouse",
  primary: true,
  button: "primary",
};

function syncStyleChannels(node) {
  const merged = {};
  for (const key of ["__zguiStyle", "style", "__zguiInvariantStyle"]) {
    const raw = node.channels.get(key);
    const entries =
      typeof raw === "string"
        ? raw.split(";").flatMap(s => {
            const i = s.indexOf(":");
            return i > 0 ? [[s.slice(0, i).trim(), s.slice(i + 1).trim()]] : [];
          })
        : raw && typeof raw === "object"
          ? Object.entries(raw).flatMap(([k, v]) => (v == null ? [] : [[toKebab(k), String(v)]]))
          : [];
    for (const [k, v] of entries) {
      merged[k] = v;
      if (k.startsWith("--")) node.props.set(k, v);
    }
  }
  node.props.set("style", merged);
}

export function createHost({ monitors = [], reducedMotion = false } = {}) {
  let [nextId, nextSurfaceId, turnDepth, stopping] = [0, 0, 0, false];
  let reduced = Boolean(reducedMotion);
  let windowState = {
    title: "",
    width: 800,
    height: 600,
    focused: true,
    maximized: false,
    minimized: false,
    fullscreen: false,
  };
  const [nodes, parents, rects, surfaces, surfaceById] = [
    new Map(),
    new Map(),
    new Map(),
    new Map(),
    new Map(),
  ];
  const [
    microtasks,
    shellTasks,
    geometry,
    traps,
    locks,
    layers,
    scrollCommands,
    clearCalls,
    registrationsAfterStop,
  ] = [[], [], [], [], [], [], [], [], []];
  const queries = { precedes: [] };
  const [reducedMotionSubs, windowStateSubs] = [new Set(), new Set()];

  const runTurn = fn => {
    turnDepth += 1;
    try {
      return fn();
    } finally {
      try {
        if (turnDepth === 1 && !stopping)
          while (microtasks.length) for (const t of microtasks.splice(0)) t();
      } finally {
        turnDepth -= 1;
      }
    }
  };

  const makeNode = (tag, props = {}) => {
    const node = {
      id: ++nextId,
      tag,
      props: new Map(Object.entries(props)),
      channels: new Map(),
      callbacks: {},
      children: [],
    };
    nodes.set(node.id, node);
    return node;
  };

  const treePath = node => {
    const out = [];
    for (let cur = node; cur; cur = parents.get(cur)) {
      const p = parents.get(cur);
      out.push(p ? p.children.indexOf(cur) : 0);
    }
    return out.reverse();
  };

  const recordLease = (list, extra) => {
    const rec = { ...extra, active: true };
    list.push(rec);
    return () => {
      rec.active = false;
    };
  };

  function makeRegionBridge() {
    const stylesheets = new Map();
    const bridge = {
      createElement: tag => makeNode(tag),
      createTextNode: text => makeNode("#text", { text: String(text) }),
      createPortal: kind => makeNode("portal", { kind }),
      isTextNode: n => n?.tag === "#text",
      isProxy: value => utilTypes.isProxy(value),
      replaceText: (n, text) => n.props.set("text", String(text)),
      setProperty(node, name, value) {
        if (name.startsWith("on")) {
          if (stopping && typeof value === "function") registrationsAfterStop.push({ node, name });
          if (value == null) delete node.callbacks[name];
          else node.callbacks[name] = value;
        } else if (name === "style" || name === "__zguiStyle" || name === "__zguiInvariantStyle") {
          if (value == null) node.channels.delete(name);
          else node.channels.set(name, value);
          syncStyleChannels(node);
        } else if (value === undefined) node.props.delete(name);
        else node.props.set(name, value);
      },
      insertNode(parent, node, anchor) {
        const old = parents.get(node);
        const oldIdx = old ? old.children.indexOf(node) : -1;
        if (oldIdx >= 0) old.children.splice(oldIdx, 1);
        const i = anchor ? parent.children.indexOf(anchor) : -1;
        if (i >= 0) parent.children.splice(i, 0, node);
        else parent.children.push(node);
        parents.set(node, parent);
      },
      removeNode(parent, node) {
        const i = parent.children.indexOf(node);
        if (i >= 0) parent.children.splice(i, 1);
        if (parents.get(node) === parent) parents.delete(node);
      },
      getParentNode: n => parents.get(n) ?? null,
      getFirstChild: n => n.children[0] ?? null,
      getNextSibling(n) {
        const p = parents.get(n);
        const i = p ? p.children.indexOf(n) : -1;
        return i >= 0 ? (p.children[i + 1] ?? null) : null;
      },
      clearRoot(root) {
        clearCalls.push(root);
        for (const c of root.children) parents.delete(c);
        root.children.length = 0;
      },
      getTextContent(node) {
        const read = c =>
          c.tag === "#text" ? (c.props.get("text") ?? "") : c.children.map(read).join("");
        return read(node);
      },
      precedes(a, b) {
        queries.precedes.push([a, b]);
        const [pa, pb] = [treePath(a), treePath(b)];
        for (let i = 0; i < Math.min(pa.length, pb.length); i += 1)
          if (pa[i] !== pb[i]) return pa[i] < pb[i];
        return pa.length < pb.length;
      },
      focus() {},
      getWindowRect: n => rects.get(n) ?? null,
      isAnimating: () => false,
      setTransformOverride(node, value) {
        if (value == null) node.props.delete("transformOverride");
        else node.props.set("transformOverride", { ...value });
      },
      installStylesheet: (name, css) => stylesheets.set(name, css),
      removeStylesheet: name => stylesheets.delete(name),
      scrollTo: (node, left, top, behavior = "instant") =>
        scrollCommands.push({
          kind: "scrollTo",
          node,
          left: left ?? null,
          top: top ?? null,
          behavior,
        }),
      scrollBy: (node, left, top, behavior = "instant") =>
        scrollCommands.push({ kind: "scrollBy", node, left: left ?? 0, top: top ?? 0, behavior }),
      scrollIntoView: (node, block = "nearest", behavior = "instant") =>
        scrollCommands.push({ kind: "scrollIntoView", node, block, behavior }),
      getReducedMotion: () => reduced,
      subscribeReducedMotion: cb => (
        reducedMotionSubs.add(cb),
        cb(reduced),
        () => reducedMotionSubs.delete(cb)
      ),
      getBackgroundBlurMode: () => "none",
      subscribeBackgroundBlurMode: cb => (cb("none"), () => {}),
      getWindowState: () => ({ ...windowState }),
      subscribeWindowState: cb => (
        windowStateSubs.add(cb),
        cb({ ...windowState }),
        () => windowStateSubs.delete(cb)
      ),
      setWindowTitle(title) {
        windowState = { ...windowState, title: String(title) };
        for (const cb of windowStateSubs) cb({ ...windowState });
      },
      observeGeometry(node, kind, callback) {
        const rec = {
          node,
          kind,
          callback,
          active: true,
          emit: v => runTurn(() => rec.active && callback(v)),
        };
        geometry.push(rec);
        return () => {
          rec.active = false;
        };
      },
      trapFocus: (node, ...args) => recordLease(traps, { node, args }),
      lockScroll: node => recordLease(locks, { node }),
      registerDismissLayer(node, callback, options = {}) {
        const rec = {
          node,
          callback,
          options: { ...options },
          active: true,
          update: next => {
            rec.options = { ...rec.options, ...next };
          },
          dispose: () => {
            rec.active = false;
          },
        };
        layers.push(rec);
        return rec;
      },
    };
    return { bridge, stylesheets };
  }

  const primary = makeRegionBridge();
  const host = primary.bridge;
  const openSurface = (kind, name, placement, attach) => {
    const id = ++nextSurfaceId;
    const region = makeRegionBridge();
    const rec = { id, kind, name, placement, region, root: makeNode("root"), closed: false };
    surfaceById.set(id, rec);
    shellTasks.push(() => {
      if (rec.closed) return;
      if (kind === "layer" && placement?.output && !monitors.some(m => m.id === placement.output))
        return;
      surfaces.set(name, rec);
      rec.dispose = attach(rec.root, region.bridge);
    });
    return id;
  };
  const updateSurface = (id, placement) => {
    const s = surfaceById.get(id);
    if (s) s.placement = placement;
  };
  const closeSurface = id => {
    const rec = surfaceById.get(id);
    if (!rec || rec.closed) return;
    rec.closed = true;
    surfaceById.delete(id);
    if (surfaces.get(rec.name) === rec) surfaces.delete(rec.name);
    rec.dispose?.();
    rec.dispose = null;
  };
  const shell = {
    setInputRegion: (id, r) => surfaceById.get(id) && (surfaceById.get(id).inputRegion = r),
    setBlurRegion: (id, r) => surfaceById.get(id) && (surfaceById.get(id).blurRegion = r),
    subscribeMonitors: cb => (cb([...monitors]), () => {}),
    getReducedMotion: () => reduced,
    subscribeReducedMotion: host.subscribeReducedMotion,
    getBackgroundBlurMode: () => "none",
    subscribeBackgroundBlurMode: host.subscribeBackgroundBlurMode,
  };
  for (const kind of ["Layer", "Popup", "Window"]) {
    shell[`open${kind}`] = (n, p, a) => openSurface(kind.toLowerCase(), n, p, a);
    shell[`update${kind}`] = updateSurface;
    shell[`close${kind}`] = closeSurface;
  }

  const flush = () => {
    runTurn(() => {});
    while (shellTasks.length) for (const t of shellTasks.splice(0)) runTurn(t);
  };

  const dispatch = (target, name, extras = {}) =>
    runTurn(() => {
      const stem = String(name ?? "").replace(/^on/, "");
      const type = stem.toLowerCase();
      const prop = `on${stem.charAt(0).toUpperCase()}${stem.slice(1)}`;
      let [prevented, stopped] = [false, false];
      const event = {
        type,
        target,
        currentTarget: target,
        modifiers: { ...ZERO_MODS },
        isComposing: false,
        repeat: false,
        ...(type.startsWith("pointer") ? PTR_DEFAULTS : {}),
        ...extras,
        get defaultPrevented() {
          return prevented;
        },
        preventDefault: () => {
          prevented = true;
        },
        stopPropagation: () => {
          stopped = true;
        },
        stopImmediatePropagation: () => {
          stopped = true;
        },
      };
      const pathNodes = [];
      for (let cur = target; cur; cur = parents.get(cur)) pathNodes.push(cur);
      for (const node of type === "pointerenter" || type === "pointerleave"
        ? [target]
        : pathNodes) {
        if (stopped) break;
        event.currentTarget = node;
        node.callbacks[prop]?.(event);
      }
      return event;
    });

  const attached = node => {
    for (let cur = node; cur; cur = parents.get(cur)) if (cur.tag === "root") return true;
    return false;
  };
  hostMicrotasks.set(host, microtasks);
  hostMicrotasks.set(shell, microtasks);

  return {
    host,
    shell,
    nodes,
    parents,
    rects,
    surfaces,
    geometry,
    traps,
    locks,
    layers,
    scrollCommands,
    clearCalls,
    registrationsAfterStop,
    queries,
    stylesheets: primary.stylesheets,
    makeNode,
    runTurn,
    flush,
    dispatch,
    byTestId: id => [...nodes.values()].find(n => n.props.get("testId") === id && attached(n)),
    beginStop: () => {
      stopping = true;
    },
    emitReducedMotion: next => (
      (reduced = Boolean(next)),
      runTurn(() => reducedMotionSubs.forEach(cb => cb(reduced)))
    ),
  };
}

export function createClock(t) {
  let id = 0;
  const [timers, frames] = [new Map(), new Map()];
  t.mock.method(globalThis, "setTimeout", (cb, delay = 0) => (timers.set(++id, { delay, cb }), id));
  t.mock.method(globalThis, "clearTimeout", k => timers.delete(k));
  const saved = ["requestAnimationFrame", "cancelAnimationFrame"].map(k => [
    k,
    Object.getOwnPropertyDescriptor(globalThis, k),
  ]);
  globalThis.requestAnimationFrame = cb => (frames.set(++id, cb), id);
  globalThis.cancelAnimationFrame = k => frames.delete(k);
  t.after(() =>
    saved.forEach(([k, d]) => (d ? Object.defineProperty(globalThis, k, d) : delete globalThis[k])),
  );
  return { timers, frames };
}

export async function moduleFor(t, source, { development = false } = {}) {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-components-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const entry = path.join(dir, "main.tsx");
  await writeFile(entry, source);
  const result = await bundle(entry, { appDirectory: dir, hostEntry: false, development });
  for (const [name, bytes] of result.files) await writeFile(path.join(dir, name), bytes);
  return import(pathToFileURL(path.join(dir, "app.mjs")).href);
}

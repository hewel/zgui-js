import assert from "node:assert/strict";

export const hostError = (code, message) => Object.assign(new Error(message), { code });

const SET_KEYS =
  "imageHandles fileHandles fsWatchers systemFileHandles unixSockets childProcesses controlListeners sqliteDatabases sqliteTransactions httpRequests eventStreams webSockets workers".split(
    " ",
  );
const SCRIPTED_METHODS =
  "readTextAsset readClipboardText readClipboardImage readClipboardSystemEntries registerSystemImage openFileDialog restoreBookmark httpRequest".split(
    " ",
  );

/** Minimal Cargo-free stub for `globalThis.__zguiServices` SDK tests. */
export function createConformanceHost() {
  let mode = "mounted";
  let nextId = 1;
  let lastSqliteTx = null;
  let lastUnixSocket = null;
  const [pendingRequests, queues] = [new Map(), new Map()];
  const sets = Object.fromEntries(SET_KEYS.map(k => [k, new Set()]));

  const requireActive = () => {
    if (mode !== "mounting" && mode !== "mounted") throw new TypeError("host work is unavailable");
  };
  const drop = (set, item) => {
    if (mode !== "disposed") set.delete(item);
  };

  function createControlledRequest(label = "request", { counted = true, onCancel } = {}) {
    requireActive();
    const id = nextId++;
    const { promise, resolve: resolveFn, reject: rejectFn } = Promise.withResolvers();
    let [settled, cancelCalls] = [false, 0];
    const finish = (fn, val) => {
      if (!pendingRequests.delete(id) || mode !== "mounted" || settled) return false;
      settled = true;
      fn(val);
      return true;
    };
    const control = {
      get cancelCalls() {
        return cancelCalls;
      },
      resolve: v => finish(resolveFn, v),
      reject: e => finish(rejectFn, e),
      dropSilently: () => ((settled = true), onCancel?.()),
    };
    if (counted) pendingRequests.set(id, control);
    const request = {
      promise,
      cancel() {
        assert.equal(this, request);
        cancelCalls += 1;
        if (settled || (counted && !pendingRequests.delete(id))) return;
        settled = true;
        onCancel?.();
        if (mode === "mounting" || mode === "mounted")
          rejectFn(hostError("Cancelled", `${label} cancelled`));
      },
    };
    return { request, control };
  }

  function mint(set, extra = {}, closeName = "close") {
    const handle = {
      id: nextId++,
      ...extra,
      [closeName]() {
        assert.equal(this, handle);
        drop(set, handle);
      },
    };
    set.add(handle);
    return handle;
  }

  const mintImageHandle = (prefix = "zgui-blob://img") => (
    requireActive(),
    mint(sets.imageHandles, { src: `${prefix}-${nextId}` }, "release")
  );
  const mintWorkspaceHandle = (kind = "file", name = "item", accessMode = "readwrite") =>
    mint(sets.fileHandles, { kind, name, mode: accessMode });
  const mintSystemDirHandle = (name = "root", accessMode = "read") =>
    mint(sets.systemFileHandles, { name, mode: accessMode });

  const enqueue = (method, handler) => queues.set(method, [...(queues.get(method) ?? []), handler]);
  const scripted = method =>
    function (...args) {
      assert.equal(this, bindings, `${method} must preserve host receiver`);
      const q = queues.get(method);
      if (q?.length) return q.shift().apply(this, args);
      throw new Error(`Unscripted conformance host call: ${method}`);
    };
  const checked = fn =>
    function (...args) {
      assert.equal(this, bindings);
      requireActive();
      return fn(...args);
    };
  const trackSub = set =>
    checked((...args) => {
      const entry = { args };
      set.add(entry);
      return () => drop(set, entry);
    });

  const bindings = {
    ...Object.fromEntries(SCRIPTED_METHODS.map(m => [m, scripted(m)])),
    registerImageAsset: checked(p => mintImageHandle(`zgui-blob://${p}`)),
    registerImageBytes: checked(b => {
      if (!(b instanceof Uint8Array) || b.byteLength === 0) throw new RangeError("empty");
      return mintImageHandle("zgui-blob://bytes");
    }),
    registerImagePixels: checked((b, w, h) => {
      if (b.byteLength !== w * h * 4) throw new RangeError("bad RGBA8 length");
      return mintImageHandle("zgui-blob://rgba");
    }),
    connectUnixSocket: checked((p, options) => {
      const sent = [];
      const handoffs = [];
      let failNextSend = null;
      const sock = mint(sets.unixSockets, {
        path: p,
        options,
        sent,
        handoffs,
        setFailNextSend(err) {
          failNextSend = err;
        },
        emitMessage(text) {
          options?.onMessage?.(text);
        },
        emitBinaryImage(handle) {
          options?.onBinaryImage?.(handle);
        },
        emitRawImage(delivery) {
          options?.onRawImage?.(delivery);
        },
        emitClose(error = null) {
          drop(sets.unixSockets, sock);
          options?.onClose?.(error);
        },
        send(text) {
          if (failNextSend) {
            const err = failNextSend;
            failNextSend = null;
            throw err;
          }
          sent.push(text);
        },
        sendDescriptorHandoff(headerJson, descriptors) {
          handoffs.push({ headerJson, descriptors });
        },
      });
      lastUnixSocket = sock;
      return sock;
    }),
    openEventStream: checked((options, callbacks) =>
      mint(sets.eventStreams, { options, callbacks }),
    ),
    connectWebSocket: checked((options, callbacks) =>
      mint(sets.webSockets, { options, callbacks }),
    ),
    onControlMessage: trackSub(sets.controlListeners),
    watchDirectory: trackSub(sets.fsWatchers),
    openAuthorizedDirectory: checked(p => mintWorkspaceHandle("dir", p.split("/").pop() || "dir")),
    spawnCommand: checked((program, args, options) => {
      if (options?.stream === true) {
        const s = mint(sets.childProcesses, { program, args, options }, "kill");
        s.cancel = () => s.kill();
        return s;
      }
      const tok = { program, args };
      sets.childProcesses.add(tok);
      return createControlledRequest("command", { onCancel: () => sets.childProcesses.delete(tok) })
        .request;
    }),
    spawnWorker: checked((name, options) => {
      let terminated = false;
      const w = {
        name,
        options,
        postMessage() {},
        onMessage: () => () => {},
        onError: () => () => {},
        terminate: () => ((terminated = true), drop(sets.workers, w)),
        isTerminated: () => terminated,
      };
      sets.workers.add(w);
      return w;
    }),
    openDatabase: checked(name => {
      const rows = new Map();
      const ok = value => ({ promise: Promise.resolve(value), cancel() {} });
      const handle = {
        name,
        query(sql, params) {
          requireActive();
          if (!sql.includes("FROM _zgui_kv")) return ok([]);
          const val = rows.get(`${params[0]}:${params[1]}`);
          return ok(val === undefined ? [] : [{ value_json: val }]);
        },
        execute(sql, params) {
          requireActive();
          if (sql.includes("INSERT INTO _zgui_kv"))
            return (
              rows.set(`${params[0]}:${params[1]}`, params[2]),
              ok({ rowsAffected: 1, lastInsertRowid: 1 })
            );
          if (sql.includes("DELETE FROM _zgui_kv"))
            return ok({
              rowsAffected: rows.delete(`${params[0]}:${params[1]}`) ? 1 : 0,
              lastInsertRowid: null,
            });
          return ok({ rowsAffected: 0, lastInsertRowid: null });
        },
        batch: () => ok([]),
        __beginTransaction() {
          requireActive();
          const timeout = Promise.withResolvers();
          const tx = {
            commits: 0,
            rollbacks: 0,
            triggerTimeout: err => (sets.sqliteTransactions.delete(tx), timeout.reject(err)),
          };
          sets.sqliteTransactions.add(tx);
          lastSqliteTx = tx;
          return {
            beginPromise: Promise.resolve(),
            timeoutPromise: timeout.promise,
            query: () => ok([]),
            execute: () => ok({ rowsAffected: 1, lastInsertRowid: 1 }),
            commit: () => ((tx.commits += 1), sets.sqliteTransactions.delete(tx), ok()),
            rollback: () => ((tx.rollbacks += 1), sets.sqliteTransactions.delete(tx), ok()),
            abort: () => drop(sets.sqliteTransactions, tx),
          };
        },
        close: () => drop(sets.sqliteDatabases, handle),
      };
      sets.sqliteDatabases.add(handle);
      return handle;
    }),
  };

  const counts = () => ({
    requests: pendingRequests.size,
    ...Object.fromEntries(SET_KEYS.map(k => [k, sets[k].size])),
  });

  return {
    enqueue,
    counts,
    mintImageHandle,
    mintWorkspaceHandle,
    mintSystemDirHandle,
    scriptRequest(method, label = method) {
      const slot = { args: null, control: null, request: null };
      enqueue(method, (...args) => {
        slot.args = args;
        const c = createControlledRequest(label);
        return ((slot.control = c.control), (slot.request = c.request));
      });
      return slot;
    },
    scriptHttp() {
      const slot = { control: null };
      enqueue("httpRequest", options => {
        requireActive();
        const tok = { options };
        sets.httpRequests.add(tok);
        const { request, control } = createControlledRequest("HTTP request", {
          counted: false,
          onCancel: () => sets.httpRequests.delete(tok),
        });
        slot.control = control;
        return {
          headPromise: request.promise,
          readChunk: () => Promise.resolve(null),
          drainBody: () => Promise.resolve(new Uint8Array()),
          cancel: () => (sets.httpRequests.delete(tok), request.cancel()),
        };
      });
      return slot;
    },
    triggerLastSqliteTimeout: err => lastSqliteTx.triggerTimeout(err),
    lastSqliteTx: () => lastSqliteTx,
    lastUnixSocket: () => lastUnixSocket,
    async retire(disposeSolidRoot) {
      const unhandled = [];
      const onUnhandled = r => unhandled.push(r);
      process.on("unhandledRejection", onUnhandled);
      try {
        mode = "stopping";
        for (const p of pendingRequests.values()) p.dropSilently();
        pendingRequests.clear();
        disposeSolidRoot?.();
        await Bun.sleep(0);
        const leaked = counts();
        for (const s of Object.values(sets)) s.clear();
        mode = "disposed";
        return { leaked, unhandled };
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    },
    install(t, initialPhase = "mounted") {
      const prev = Object.getOwnPropertyDescriptor(globalThis, "__zguiServices");
      const restore = () =>
        prev
          ? Object.defineProperty(globalThis, "__zguiServices", prev)
          : delete globalThis.__zguiServices;
      t?.after?.(restore);
      const attach = () =>
        Object.defineProperty(globalThis, "__zguiServices", {
          configurable: true,
          enumerable: true,
          writable: true,
          value: bindings,
        });
      if (initialPhase === "preflight-trap") {
        Object.defineProperty(globalThis, "__zguiServices", {
          configurable: true,
          get() {
            throw new Error("Host must not be accessed during module evaluation");
          },
        });
      } else {
        mode = initialPhase;
        attach();
      }
      return { mount: () => ((mode = "mounted"), attach()), restore };
    },
  };
}

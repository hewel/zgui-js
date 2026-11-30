import assert from "node:assert/strict";

export function hostError(code, message) {
  return Object.assign(new Error(message), { code });
}

/**
 * Shared Cargo-free conformance adapter for `globalThis.__zguiServices` and `__zguiDnd`.
 * Mirrors QuickJS `Work`'s receiver checks, `Package preflight` guard, `"Cancelled"` error
 * contract, post-retirement idempotence, and two-phase `beginStop -> onCleanup -> finishStop`
 * leak accounting.
 */
export function createConformanceHost(overrides = {}) {
  let mode = "mounted";
  let nextId = 1;

  const pendingRequests = new Map();
  const imageHandles = new Set();
  const fileHandles = new Set();
  const fsWatchers = new Set();
  const systemFileHandles = new Set();
  const volumeWatchers = new Set();
  const unixSockets = new Set();
  const childProcesses = new Set();
  const controlListeners = new Set();
  const sqliteDatabases = new Set();
  const sqliteTransactions = new Set();
  const httpRequests = new Set();
  const eventStreams = new Set();
  const webSockets = new Set();
  const workers = new Set();
  const drags = new Set();
  let lastSqliteTx = null;

  function requireActive() {
    if (mode !== "mounting" && mode !== "mounted") {
      throw new TypeError("host work is unavailable during preflight or disposal");
    }
  }

  function createControlledRequest(label = "request", options = {}) {
    requireActive();
    const id = nextId++;
    let resolveFn;
    let rejectFn;
    let settled = false;
    let cancelCalls = 0;
    const promise = new Promise((resolve, reject) => {
      resolveFn = resolve;
      rejectFn = reject;
    });
    const entry = {
      id,
      label,
      get cancelled() {
        return cancelCalls > 0;
      },
      get cancelCalls() {
        return cancelCalls;
      },
      resolve(value) {
        if (!pendingRequests.delete(id) || mode !== "mounted" || settled) return false;
        settled = true;
        resolveFn(value);
        return true;
      },
      reject(error) {
        if (!pendingRequests.delete(id) || mode !== "mounted" || settled) return false;
        settled = true;
        rejectFn(error);
        return true;
      },
      dropSilently() {
        settled = true;
        options.onCancel?.();
      },
    };
    if (options.counted !== false) {
      pendingRequests.set(id, entry);
    }
    const request = {
      promise,
      cancel() {
        if (options.assertReceiver) {
          assert.equal(this, request);
        }
        cancelCalls++;
        if (settled) return;
        const tracked = options.counted === false ? true : pendingRequests.delete(id);
        if (!tracked) return;
        settled = true;
        options.onCancel?.();
        if (mode === "mounting" || mode === "mounted") {
          rejectFn(hostError("Cancelled", `${label} cancelled`));
        }
      },
    };
    return { id, request, control: entry };
  }

  function mintImageHandle(srcPrefix = "zgui-blob://img") {
    requireActive();
    const id = nextId++;
    const handle = {
      src: `${srcPrefix}-${id}`,
      release() {
        assert.equal(this, handle);
        if (mode === "disposed") return;
        imageHandles.delete(handle);
      },
    };
    imageHandles.add(handle);
    return handle;
  }

  function mintWorkspaceHandle(kind = "file", name = "item", accessMode = "readwrite") {
    const id = nextId++;
    const handle = {
      id,
      kind,
      name,
      mode: accessMode,
      close() {
        if (mode === "disposed") return;
        fileHandles.delete(handle);
      },
    };
    fileHandles.add(handle);
    return handle;
  }

  function mintSystemDirHandle(name = "root", accessMode = "read") {
    const id = nextId++;
    const handle = {
      id,
      name,
      mode: accessMode,
      close() {
        if (mode === "disposed") return;
        systemFileHandles.delete(handle);
      },
    };
    systemFileHandles.add(handle);
    return handle;
  }

  const scriptedQueues = new Map();
  function enqueue(method, handler) {
    let queue = scriptedQueues.get(method);
    if (!queue) {
      queue = [];
      scriptedQueues.set(method, queue);
    }
    queue.push(handler);
  }

  function takeScripted(method, receiver, args) {
    assert.equal(receiver, bindings, `${method} must preserve the host receiver`);
    if (overrides[method]) {
      return overrides[method].apply(receiver, args);
    }
    const queue = scriptedQueues.get(method);
    if (queue && queue.length > 0) {
      const next = queue.shift();
      return next.apply(receiver, args);
    }
    throw new Error(`Unscripted conformance host call: ${String(method)}`);
  }

  const bindings = {
    readTextAsset(...args) {
      return takeScripted("readTextAsset", this, args);
    },
    registerImageAsset(path) {
      if (overrides.registerImageAsset || scriptedQueues.get("registerImageAsset")?.length) {
        return takeScripted("registerImageAsset", this, [path]);
      }
      assert.equal(this, bindings);
      return mintImageHandle(`zgui-blob://${path}`);
    },
    registerImageBytes(bytes) {
      if (overrides.registerImageBytes || scriptedQueues.get("registerImageBytes")?.length) {
        return takeScripted("registerImageBytes", this, [bytes]);
      }
      assert.equal(this, bindings);
      requireActive();
      if (!(bytes instanceof Uint8Array) || bytes.byteLength === 0) {
        throw new RangeError("image bytes must contain between 1 byte and 8 MiB");
      }
      return mintImageHandle("zgui-blob://bytes");
    },
    registerImagePixels(bytes, width, height, options) {
      if (overrides.registerImagePixels || scriptedQueues.get("registerImagePixels")?.length) {
        return takeScripted("registerImagePixels", this, [bytes, width, height, options]);
      }
      assert.equal(this, bindings);
      requireActive();
      if (bytes.byteLength !== width * height * 4) {
        throw new RangeError("RGBA8 image bytes must contain exactly four bytes per pixel");
      }
      return mintImageHandle("zgui-blob://rgba");
    },
    getResolvedCapabilities(...args) {
      return takeScripted("getResolvedCapabilities", this, args);
    },
    getAuthorizedImagePrefix(...args) {
      return takeScripted("getAuthorizedImagePrefix", this, args);
    },
    getAuthorizedEndpoint(...args) {
      return takeScripted("getAuthorizedEndpoint", this, args);
    },
    connectUnixSocket(path, options) {
      if (overrides.connectUnixSocket || scriptedQueues.get("connectUnixSocket")?.length) {
        return takeScripted("connectUnixSocket", this, [path, options]);
      }
      assert.equal(this, bindings);
      requireActive();
      const sent = [];
      const socket = {
        path,
        options,
        sent,
        send(text) {
          assert.equal(this, socket);
          sent.push(text);
        },
        sendDescriptorHandoff(headerJson, descriptors) {
          assert.equal(this, socket);
          sent.push({ headerJson, descriptors });
        },
        close() {
          assert.equal(this, socket);
          if (mode === "disposed") return;
          unixSockets.delete(socket);
        },
      };
      unixSockets.add(socket);
      return socket;
    },
    spawnCommand(program, args, options) {
      if (overrides.spawnCommand || scriptedQueues.get("spawnCommand")?.length) {
        return takeScripted("spawnCommand", this, [program, args, options]);
      }
      assert.equal(this, bindings);
      requireActive();
      if (options?.stream === true) {
        let kills = 0;
        const stream = {
          program,
          args,
          options,
          get kills() {
            return kills;
          },
          cancel() {
            assert.equal(this, stream);
            if (mode === "disposed") return;
            childProcesses.delete(stream);
          },
          kill() {
            assert.equal(this, stream);
            kills++;
            if (mode === "disposed") return;
            childProcesses.delete(stream);
          },
        };
        childProcesses.add(stream);
        return stream;
      }
      const procToken = { program, args, options };
      childProcesses.add(procToken);
      const { request, control } = createControlledRequest("command", {
        assertReceiver: true,
        onCancel: () => childProcesses.delete(procToken),
      });
      request.__control = {
        resolve(val) {
          childProcesses.delete(procToken);
          return control.resolve(val);
        },
        reject(err) {
          childProcesses.delete(procToken);
          return control.reject(err);
        },
      };
      return request;
    },
    onControlMessage(handler) {
      if (overrides.onControlMessage || scriptedQueues.get("onControlMessage")?.length) {
        return takeScripted("onControlMessage", this, [handler]);
      }
      assert.equal(this, bindings);
      requireActive();
      const entry = { handler };
      controlListeners.add(entry);
      return () => {
        if (mode === "disposed") return;
        controlListeners.delete(entry);
      };
    },
    readClipboardText(...args) {
      return takeScripted("readClipboardText", this, args);
    },
    writeClipboardText(...args) {
      return takeScripted("writeClipboardText", this, args);
    },
    readClipboardImage(...args) {
      return takeScripted("readClipboardImage", this, args);
    },
    writeClipboardImage(...args) {
      return takeScripted("writeClipboardImage", this, args);
    },
    readClipboardSystemEntries(...args) {
      return takeScripted("readClipboardSystemEntries", this, args);
    },
    writeClipboardSystemEntries(...args) {
      return takeScripted("writeClipboardSystemEntries", this, args);
    },
    captureNodePng(...args) {
      return takeScripted("captureNodePng", this, args);
    },
    listFontFamilies(...args) {
      return takeScripted("listFontFamilies", this, args);
    },
    openDatabase(name) {
      if (overrides.openDatabase || scriptedQueues.get("openDatabase")?.length) {
        return takeScripted("openDatabase", this, [name]);
      }
      assert.equal(this, bindings);
      requireActive();
      const rows = new Map();
      const handle = {
        name,
        query(sql, params) {
          requireActive();
          if (sql.includes("FROM _zgui_kv WHERE namespace = ?1 AND key = ?2")) {
            const val = rows.get(`${params[0]}:${params[1]}`);
            return {
              promise: Promise.resolve(val === undefined ? [] : [{ value_json: val }]),
              cancel() {},
            };
          }
          return { promise: Promise.resolve([]), cancel() {} };
        },
        execute(sql, params) {
          requireActive();
          if (sql.includes("INSERT INTO _zgui_kv")) {
            rows.set(`${params[0]}:${params[1]}`, params[2]);
            return {
              promise: Promise.resolve({ rowsAffected: 1, lastInsertRowid: 1 }),
              cancel() {},
            };
          }
          if (sql.includes("DELETE FROM _zgui_kv WHERE namespace = ?1 AND key = ?2")) {
            const existed = rows.delete(`${params[0]}:${params[1]}`);
            return {
              promise: Promise.resolve({ rowsAffected: existed ? 1 : 0, lastInsertRowid: null }),
              cancel() {},
            };
          }
          return {
            promise: Promise.resolve({ rowsAffected: 0, lastInsertRowid: null }),
            cancel() {},
          };
        },
        batch() {
          requireActive();
          return { promise: Promise.resolve([]), cancel() {} };
        },
        __beginTransaction() {
          requireActive();
          let rejectTimeout;
          const txToken = {
            commits: 0,
            rollbacks: 0,
            aborts: 0,
            triggerTimeout(err) {
              sqliteTransactions.delete(txToken);
              rejectTimeout(err);
            },
          };
          sqliteTransactions.add(txToken);
          lastSqliteTx = txToken;
          return {
            beginPromise: Promise.resolve(),
            timeoutPromise: new Promise((_, reject) => {
              rejectTimeout = reject;
            }),
            query() {
              return { promise: Promise.resolve([]), cancel() {} };
            },
            execute() {
              return {
                promise: Promise.resolve({ rowsAffected: 1, lastInsertRowid: 1 }),
                cancel() {},
              };
            },
            commit() {
              txToken.commits++;
              sqliteTransactions.delete(txToken);
              return { promise: Promise.resolve(), cancel() {} };
            },
            rollback() {
              txToken.rollbacks++;
              sqliteTransactions.delete(txToken);
              return { promise: Promise.resolve(), cancel() {} };
            },
            abort() {
              txToken.aborts++;
              if (mode === "disposed") return;
              sqliteTransactions.delete(txToken);
            },
          };
        },
        close() {
          if (mode === "disposed") return;
          sqliteDatabases.delete(handle);
        },
      };
      sqliteDatabases.add(handle);
      return handle;
    },
    openFileDialog(...args) {
      return takeScripted("openFileDialog", this, args);
    },
    saveFileDialog(...args) {
      return takeScripted("saveFileDialog", this, args);
    },
    openDirectoryDialog(...args) {
      return takeScripted("openDirectoryDialog", this, args);
    },
    openAuthorizedDirectory(path) {
      if (
        overrides.openAuthorizedDirectory ||
        scriptedQueues.get("openAuthorizedDirectory")?.length
      ) {
        return takeScripted("openAuthorizedDirectory", this, [path]);
      }
      assert.equal(this, bindings);
      requireActive();
      return mintWorkspaceHandle("dir", path.split("/").pop() || "dir", "readwrite");
    },
    persistHandle(...args) {
      return takeScripted("persistHandle", this, args);
    },
    restoreBookmark(...args) {
      return takeScripted("restoreBookmark", this, args);
    },
    listBookmarks(...args) {
      return takeScripted("listBookmarks", this, args);
    },
    revokeBookmark(...args) {
      return takeScripted("revokeBookmark", this, args);
    },
    watchDirectory(dir, options, callback) {
      if (overrides.watchDirectory || scriptedQueues.get("watchDirectory")?.length) {
        return takeScripted("watchDirectory", this, [dir, options, callback]);
      }
      assert.equal(this, bindings);
      requireActive();
      const entry = { dir, options, callback };
      fsWatchers.add(entry);
      return () => {
        if (mode === "disposed") return;
        fsWatchers.delete(entry);
      };
    },
    listGrants(...args) {
      return takeScripted("listGrants", this, args);
    },
    revokeGrant(...args) {
      return takeScripted("revokeGrant", this, args);
    },
    clearGrants(...args) {
      return takeScripted("clearGrants", this, args);
    },
    openSystemDirectory(path) {
      if (overrides.openSystemDirectory || scriptedQueues.get("openSystemDirectory")?.length) {
        return takeScripted("openSystemDirectory", this, [path]);
      }
      assert.equal(this, bindings);
      requireActive();
      return mintSystemDirHandle(path, "readwrite");
    },
    openSystemDirectoryDialog(...args) {
      return takeScripted("openSystemDirectoryDialog", this, args);
    },
    openDroppedSystemDirectory(dir) {
      assert.equal(this, bindings);
      requireActive();
      return mintSystemDirHandle(dir.name, "read");
    },
    persistSystemGrant(...args) {
      return takeScripted("persistSystemGrant", this, args);
    },
    restoreSystemGrant(...args) {
      return takeScripted("restoreSystemGrant", this, args);
    },
    startFileJob(...args) {
      return takeScripted("startFileJob", this, args);
    },
    listVolumes(...args) {
      return takeScripted("listVolumes", this, args);
    },
    watchVolumes(callback) {
      assert.equal(this, bindings);
      requireActive();
      const entry = { callback };
      volumeWatchers.add(entry);
      return () => {
        if (mode === "disposed") return;
        volumeWatchers.delete(entry);
      };
    },
    loadCachedThumbnail(...args) {
      return takeScripted("loadCachedThumbnail", this, args);
    },
    saveCachedThumbnail(...args) {
      return takeScripted("saveCachedThumbnail", this, args);
    },
    readSystemFileText(...args) {
      return takeScripted("readSystemFileText", this, args);
    },
    readSystemFileBytes(...args) {
      return takeScripted("readSystemFileBytes", this, args);
    },
    registerSystemImage(...args) {
      return takeScripted("registerSystemImage", this, args);
    },
    watchSystemDirectory(dir, options, callback) {
      assert.equal(this, bindings);
      requireActive();
      const entry = { dir, options, callback };
      volumeWatchers.add(entry);
      return () => {
        if (mode === "disposed") return;
        volumeWatchers.delete(entry);
      };
    },
    openExternal(...args) {
      return takeScripted("openExternal", this, args);
    },
    httpRequest(options) {
      if (overrides.httpRequest || scriptedQueues.get("httpRequest")?.length) {
        return takeScripted("httpRequest", this, [options]);
      }
      assert.equal(this, bindings);
      requireActive();
      const token = { options };
      httpRequests.add(token);
      const { request: headReq, control: headControl } = createControlledRequest("HTTP request", {
        counted: false,
        onCancel: () => httpRequests.delete(token),
      });
      const native = {
        headPromise: headReq.promise,
        readChunk() {
          return Promise.resolve(null);
        },
        drainBody() {
          return Promise.resolve(new Uint8Array());
        },
        cancel() {
          httpRequests.delete(token);
          headReq.cancel();
        },
        __control: headControl,
      };
      return native;
    },
    openEventStream(options, callbacks) {
      assert.equal(this, bindings);
      requireActive();
      const stream = {
        options,
        callbacks,
        close() {
          if (mode === "disposed") return;
          eventStreams.delete(stream);
        },
      };
      eventStreams.add(stream);
      return stream;
    },
    connectWebSocket(options, callbacks) {
      assert.equal(this, bindings);
      requireActive();
      const sent = [];
      const ws = {
        options,
        callbacks,
        sent,
        sendText(text) {
          sent.push(text);
        },
        sendBinary(data) {
          sent.push(data);
        },
        close() {
          if (mode === "disposed") return;
          webSockets.delete(ws);
        },
      };
      webSockets.add(ws);
      return ws;
    },
    spawnWorker(name, options) {
      assert.equal(this, bindings);
      requireActive();
      let terminated = false;
      const worker = {
        name,
        options,
        postMessage() {},
        onMessage() {
          return () => {};
        },
        onError() {
          return () => {};
        },
        terminate() {
          terminated = true;
          if (mode === "disposed") return;
          workers.delete(worker);
        },
        isTerminated() {
          return terminated;
        },
      };
      workers.add(worker);
      return worker;
    },
    getInitialActivation(...args) {
      return takeScripted("getInitialActivation", this, args);
    },
    onActivation(handler) {
      assert.equal(this, bindings);
      requireActive();
      const entry = { handler };
      controlListeners.add(entry);
      return () => {
        if (mode === "disposed") return;
        controlListeners.delete(entry);
      };
    },
    compareStrings(...args) {
      return takeScripted("compareStrings", this, args);
    },
    collatorSortIndices(...args) {
      return takeScripted("collatorSortIndices", this, args);
    },
    getSystemTimeZone(...args) {
      return takeScripted("getSystemTimeZone", this, args);
    },
    getSystemLocale(...args) {
      return takeScripted("getSystemLocale", this, args);
    },
    isValidTimeZone(...args) {
      return takeScripted("isValidTimeZone", this, args);
    },
    toZonedDateTime(...args) {
      return takeScripted("toZonedDateTime", this, args);
    },
    fromZonedDateTime(...args) {
      return takeScripted("fromZonedDateTime", this, args);
    },
    addZonedDuration(...args) {
      return takeScripted("addZonedDuration", this, args);
    },
    formatDateTime(...args) {
      return takeScripted("formatDateTime", this, args);
    },
    getCalendarLabels(...args) {
      return takeScripted("getCalendarLabels", this, args);
    },
  };

  const dndBindings = {
    startOutboundSystemDrag(sourceNode, options) {
      assert.equal(this, dndBindings);
      requireActive();
      const drag = {
        sourceNode,
        options,
        cancel() {
          if (mode === "disposed") return;
          drags.delete(drag);
        },
      };
      drags.add(drag);
      return drag;
    },
  };

  function counts() {
    return {
      requests: pendingRequests.size,
      imageHandles: imageHandles.size,
      fileHandles: fileHandles.size,
      fsWatchers: fsWatchers.size,
      systemFileHandles: systemFileHandles.size,
      volumeWatchers: volumeWatchers.size,
      unixSockets: unixSockets.size,
      childProcesses: childProcesses.size,
      controlListeners: controlListeners.size,
      sqliteDatabases: sqliteDatabases.size,
      sqliteTransactions: sqliteTransactions.size,
      httpRequests: httpRequests.size,
      eventStreams: eventStreams.size,
      webSockets: webSockets.size,
      workers: workers.size,
      activeDrags: drags.size,
    };
  }

  return {
    bindings,
    dndBindings,
    get mode() {
      return mode;
    },
    setMode(next) {
      mode = next;
    },
    enqueue,
    scriptRequest(method, label = String(method)) {
      const slot = { args: null, control: null, request: null };
      enqueue(method, (...args) => {
        slot.args = args;
        const created = createControlledRequest(label, { assertReceiver: true });
        slot.control = created.control;
        slot.request = created.request;
        return created.request;
      });
      return slot;
    },
    scriptHttp() {
      const slot = { options: null, control: null, native: null };
      enqueue("httpRequest", options => {
        requireActive();
        slot.options = options;
        const token = { options };
        httpRequests.add(token);
        const { request: headReq, control: headControl } = createControlledRequest("HTTP request", {
          counted: false,
          onCancel: () => httpRequests.delete(token),
        });
        const native = {
          headPromise: headReq.promise,
          readChunk() {
            return Promise.resolve(null);
          },
          drainBody() {
            return Promise.resolve(new Uint8Array());
          },
          cancel() {
            httpRequests.delete(token);
            headReq.cancel();
          },
        };
        slot.control = headControl;
        slot.native = native;
        return native;
      });
      return slot;
    },
    mintImageHandle,
    mintWorkspaceHandle,
    mintSystemDirHandle,
    triggerLastSqliteTimeout(err) {
      assert.ok(lastSqliteTx, "expected an active SQLite transaction");
      lastSqliteTx.triggerTimeout(err);
    },
    counts,
    beginStop() {
      if (mode === "stopping" || mode === "disposed") return;
      mode = "stopping";
      for (const pending of pendingRequests.values()) {
        pending.dropSilently();
      }
      pendingRequests.clear();
    },
    finishStop() {
      if (mode === "disposed") return counts();
      this.beginStop();
      const leaked = counts();
      imageHandles.clear();
      fileHandles.clear();
      fsWatchers.clear();
      systemFileHandles.clear();
      volumeWatchers.clear();
      unixSockets.clear();
      childProcesses.clear();
      controlListeners.clear();
      sqliteDatabases.clear();
      sqliteTransactions.clear();
      httpRequests.clear();
      eventStreams.clear();
      webSockets.clear();
      workers.clear();
      drags.clear();
      mode = "disposed";
      return leaked;
    },
    async retire(disposeSolidRoot) {
      const unhandled = [];
      const onUnhandled = reason => {
        unhandled.push(reason);
      };
      process.on("unhandledRejection", onUnhandled);
      try {
        this.beginStop();
        disposeSolidRoot?.();
        await Bun.sleep(0);
        const leaked = this.finishStop();
        return { leaked, unhandled };
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    },
    install(t, initialPhase = "mounted") {
      const prevServices = Object.getOwnPropertyDescriptor(globalThis, "__zguiServices");
      const prevDnd = Object.getOwnPropertyDescriptor(globalThis, "__zguiDnd");
      const restore = () => {
        if (prevServices) Object.defineProperty(globalThis, "__zguiServices", prevServices);
        else delete globalThis.__zguiServices;
        if (prevDnd) Object.defineProperty(globalThis, "__zguiDnd", prevDnd);
        else delete globalThis.__zguiDnd;
      };
      if (t?.after) {
        t.after(restore);
      }
      if (initialPhase === "preflight-trap") {
        Object.defineProperty(globalThis, "__zguiServices", {
          configurable: true,
          get() {
            throw new Error("Host must not be accessed during module evaluation");
          },
        });
        Object.defineProperty(globalThis, "__zguiDnd", {
          configurable: true,
          get() {
            throw new Error("DnD host must not be accessed during module evaluation");
          },
        });
      } else {
        mode = initialPhase;
        Object.defineProperty(globalThis, "__zguiServices", {
          configurable: true,
          enumerable: true,
          writable: true,
          value: bindings,
        });
        Object.defineProperty(globalThis, "__zguiDnd", {
          configurable: true,
          enumerable: true,
          writable: true,
          value: dndBindings,
        });
      }
      return {
        mount() {
          mode = "mounted";
          Object.defineProperty(globalThis, "__zguiServices", {
            configurable: true,
            enumerable: true,
            writable: true,
            value: bindings,
          });
          Object.defineProperty(globalThis, "__zguiDnd", {
            configurable: true,
            enumerable: true,
            writable: true,
            value: dndBindings,
          });
        },
        restore,
      };
    },
  };
}

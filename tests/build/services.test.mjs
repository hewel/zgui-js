import assert from "node:assert/strict";
import { test } from "node:test";
import { createConformanceHost, hostError } from "./services-conformance-host.mjs";

test("services defer host lookup during Package preflight and preserve request identity, receiver, and sync errors", async t => {
  const missingFailure = new Error("undeclared asset");
  const harness = createConformanceHost();
  const handle = harness.install(t, "preflight-trap");

  const { loadTextAsset, readTextAsset } = await import("@hewel/zgui-services");
  handle.mount();

  const okSlot = harness.scriptRequest("readTextAsset", "asset request");
  const cancelSlot = harness.scriptRequest("readTextAsset", "asset request");
  harness.enqueue("readTextAsset", asset => {
    assert.equal(asset, "assets/missing.txt");
    throw missingFailure;
  });

  const result = readTextAsset("assets/message.txt");
  assert.deepEqual(okSlot.args, ["assets/message.txt"]);
  assert.equal(result, okSlot.request);
  assert.equal(result.promise, okSlot.request.promise);
  okSlot.control.resolve("text");
  assert.equal(await result.promise, "text");

  const { createRoot, flush } = await import("solid-js");
  let dispose;
  const loaded = createRoot(d => {
    dispose = d;
    return loadTextAsset("assets/cancelled.txt");
  });
  flush();
  dispose();
  flush();
  assert.equal(cancelSlot.control.cancelCalls, 1);
  assert.equal(await loaded, "");

  assert.throws(
    () => readTextAsset("assets/missing.txt"),
    error => error === missingFailure,
  );
});

test("image asset, byte, and RGBA8 pixel handles preserve receiver with explicit or owner-scoped release", async t => {
  const {
    loadImageAsset,
    loadImageBytes,
    loadImagePixels,
    registerImageAsset,
    registerImageBytes,
    registerImagePixels,
  } = await import("@hewel/zgui-services");
  const { createRoot, flush } = await import("solid-js");

  const missingAsset = new Error("undeclared image asset");
  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const rawView = new Uint8Array([9, 1, 2, 3, 4]).subarray(1);
  let seenView = null;
  harness.enqueue("registerImageBytes", input => {
    seenView = input;
    return harness.mintImageHandle("zgui-blob://bytes");
  });
  const unscopedBytes = loadImageBytes(rawView);
  assert.equal(seenView, rawView, "forward the Uint8Array view without copying in JS");

  let dispose;
  const [explicitAsset, scopedAsset, explicitBytes, scopedBytes, scopedPixels] = createRoot(d => {
    dispose = d;
    return [
      registerImageAsset("assets/explicit.png"),
      loadImageAsset("assets/scoped.png"),
      registerImageBytes(rawView),
      loadImageBytes(rawView),
      loadImagePixels(new Uint8Array(4), 1, 1, { premultiplied: true }),
    ];
  });
  flush();
  assert.equal(harness.counts().imageHandles, 6);

  dispose();
  flush();
  assert.equal(harness.counts().imageHandles, 3, "owner cleanup releases only scoped handles");

  explicitAsset.release();
  explicitBytes.release();
  unscopedBytes.release();
  scopedAsset.release();
  scopedBytes.release();
  scopedPixels.release();
  assert.equal(harness.counts().imageHandles, 0);

  harness.enqueue("registerImageAsset", () => {
    throw missingAsset;
  });
  assert.throws(
    () => loadImageAsset("assets/missing.png"),
    error => error === missingAsset,
  );
  assert.throws(() => loadImageBytes(new Uint8Array()), RangeError);
  assert.throws(() => registerImagePixels(new Uint8Array(3), 1, 1), RangeError);
});

test("named path, grant, and locale queries defer host access and preserve synchronous outcomes", async t => {
  const denied = hostError("E_CAPABILITY", "undeclared capability name");
  const ambiguous = new RangeError("ambiguous wall time");
  const harness = createConformanceHost({
    getResolvedCapabilities() {
      return {
        imagePrefixes: [],
        namedImagePrefixes: { artwork: "/media", optional: null },
        unixSockets: [],
        namedSockets: { niri: null },
      };
    },
    getAuthorizedEndpoint(name) {
      if (name === "niri") return null;
      throw denied;
    },
    getAuthorizedImagePrefix(name) {
      if (name === "artwork") return "/media";
      if (name === "optional") return null;
      throw denied;
    },
    getSystemTimeZone: () => "Asia/Shanghai",
    getSystemLocale: () => "zh-CN",
    fromZonedDateTime() {
      throw ambiguous;
    },
    collatorSortIndices: () => Uint32Array.of(1, 0),
  });
  const handle = harness.install(t, "preflight-trap");

  const {
    clearGrants,
    collatorSortIndices,
    fromZonedDateTime,
    getAuthorizedEndpoint,
    getAuthorizedImagePrefix,
    getResolvedCapabilities,
    getSystemLocale,
    getSystemTimeZone,
    listGrants,
    revokeGrant,
  } = await import("@hewel/zgui-services");

  harness.setMode("preflight");
  Object.defineProperty(globalThis, "__zguiServices", {
    configurable: true,
    value: {
      getSystemTimeZone() {
        throw new TypeError("host work is unavailable during preflight");
      },
    },
  });
  assert.throws(getSystemTimeZone, TypeError);

  handle.mount();
  assert.deepEqual(getResolvedCapabilities(), {
    imagePrefixes: [],
    namedImagePrefixes: { artwork: "/media", optional: null },
    unixSockets: [],
    namedSockets: { niri: null },
  });
  assert.equal(getAuthorizedEndpoint("niri"), null);
  assert.equal(getAuthorizedImagePrefix("artwork"), "/media");
  assert.equal(getAuthorizedImagePrefix("optional"), null);
  assert.throws(
    () => getAuthorizedImagePrefix("other"),
    err => err === denied,
  );
  assert.throws(
    () => getAuthorizedEndpoint("other"),
    err => err === denied,
  );
  assert.deepEqual([getSystemTimeZone(), getSystemLocale()], ["Asia/Shanghai", "zh-CN"]);
  assert.throws(
    () =>
      fromZonedDateTime({ year: 2026, month: 11, day: 1, hour: 1 }, "America/New_York", {
        disambiguation: "reject",
      }),
    err => err === ambiguous,
  );
  const values = ["boot-10", "boot-2"];
  const indices = collatorSortIndices(values);
  assert.deepEqual(
    Array.from(indices, i => values[i]),
    ["boot-2", "boot-10"],
  );

  const listSlot = harness.scriptRequest("listGrants");
  const revokeSlot = harness.scriptRequest("revokeGrant");
  const clearSlot = harness.scriptRequest("clearGrants");
  const listReq = listGrants();
  const revokeReq = revokeGrant("tok-1");
  const clearReq = clearGrants();
  listSlot.control.resolve([]);
  revokeSlot.control.resolve(true);
  clearSlot.control.resolve(2);
  assert.deepEqual(await listReq.promise, []);
  assert.equal(await revokeReq.promise, true);
  assert.equal(await clearReq.promise, 2);
});

test("Unix sockets, control handlers, activations, streams, and workers follow their Solid owner", async t => {
  const {
    connectUnixSocket,
    connectWebSocket,
    onActivation,
    onControlMessage,
    openEventStream,
    spawnWorker,
  } = await import("@hewel/zgui-services");
  const { createRoot, flush } = await import("solid-js");

  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const messages = [];
  const image = { src: "zgui-blob://sample", release() {} };
  const socketOptions = {
    framing: "length",
    onMessage(text) {
      messages.push(text);
    },
    onBinaryImage(handle) {
      messages.push(handle);
    },
    onClose(error) {
      messages.push(error);
    },
  };
  let capturedControl;
  harness.enqueue("onControlMessage", handler => {
    capturedControl = handler;
    return () => {
      capturedControl = undefined;
    };
  });

  let dispose;
  const { socket, worker } = createRoot(d => {
    dispose = d;
    onControlMessage(args => (args.length ? { args } : undefined));
    onActivation(() => {});
    openEventStream({ url: "https://api.example.com/events" }, { onMessage() {} });
    connectWebSocket({ url: "wss://api.example.com/ws" }, { onMessage() {} });
    return {
      socket: connectUnixSocket("/run/example.sock", socketOptions),
      worker: spawnWorker("indexer"),
    };
  });
  flush();

  socket.send("ping");
  socketOptions.onMessage("pong");
  socketOptions.onBinaryImage(image);
  socketOptions.onClose(null);
  assert.deepEqual(messages, ["pong", image, null]);
  assert.deepEqual(capturedControl(["space separated", ""]), { args: ["space separated", ""] });
  assert.equal(capturedControl([]), undefined);
  assert.equal(worker.terminated, false);
  assert.equal(harness.counts().unixSockets, 1);
  assert.equal(harness.counts().eventStreams, 1);
  assert.equal(harness.counts().webSockets, 1);
  assert.equal(harness.counts().workers, 1);

  dispose();
  flush();
  assert.equal(capturedControl, undefined);
  assert.equal(worker.terminated, true);
  assert.equal(harness.counts().unixSockets, 0);
  assert.equal(harness.counts().controlListeners, 0);
  assert.equal(harness.counts().eventStreams, 0);
  assert.equal(harness.counts().webSockets, 0);
  assert.equal(harness.counts().workers, 0);

  const explicitSocket = connectUnixSocket("/run/example.sock", socketOptions);
  assert.equal(harness.counts().unixSockets, 1);
  explicitSocket.close();
  assert.equal(harness.counts().unixSockets, 0);
});

test("commands cancel owner-scoped buffered and streaming work without masking ordinary failures", async t => {
  const { spawnCommand } = await import("@hewel/zgui-services");
  const { createRoot, flush } = await import("solid-js");

  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const args = ["argument with spaces", ";literal"];
  const streamed = [];
  const streamOptions = {
    stream: true,
    onStdout: line => streamed.push(line),
    onStderr: line => streamed.push(line),
    onExit: status => streamed.push(status),
    onError: error => streamed.push(error),
  };

  let dispose;
  const [buffered, streaming] = createRoot(d => {
    dispose = d;
    return [
      spawnCommand("/usr/bin/example", args),
      spawnCommand("/usr/bin/example", args, streamOptions),
    ];
  });
  flush();

  const failure = hostError("Io", "unable to start command");
  streamOptions.onStdout("output");
  streamOptions.onStderr("warning");
  streamOptions.onExit(9);
  streamOptions.onError(failure);
  assert.deepEqual(streamed, ["output", "warning", 9, failure]);
  assert.equal(harness.counts().childProcesses, 2);

  dispose();
  flush();
  assert.equal(harness.counts().childProcesses, 0);
  streaming.kill();
  await assert.rejects(
    buffered.promise,
    error => error instanceof Error && error.code === "Cancelled",
  );

  const explicit = spawnCommand("/usr/bin/example", args, streamOptions);
  assert.equal(harness.counts().childProcesses, 1);
  explicit.kill();
  assert.equal(harness.counts().childProcesses, 0);

  harness.enqueue("spawnCommand", (_program, _values, options) => {
    assert.equal(options?.stream, false);
    return { promise: Promise.reject(failure), cancel() {} };
  });
  let disposeFailure;
  const failed = createRoot(d => {
    disposeFailure = d;
    return spawnCommand("missing", args, { stream: false });
  });
  await assert.rejects(failed.promise, error => error === failure);
  disposeFailure();
  flush();
});

test("clipboard and system image loaders coerce owner-cleanup Cancelled and close late handles", async t => {
  const {
    clipboardReadImage,
    clipboardReadSystemEntries,
    clipboardReadText,
    loadSystemImage,
    readClipboardImage,
    readClipboardText,
    writeClipboardImage,
    writeClipboardText,
  } = await import("@hewel/zgui-services");
  const { createRoot, flush } = await import("solid-js");

  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const writeTextSlot = harness.scriptRequest("writeClipboardText");
  const writeImgSlot = harness.scriptRequest("writeClipboardImage");
  const writeTextReq = writeClipboardText("secret-value", { secret: true });
  writeTextSlot.control.resolve(undefined);
  await writeTextReq.promise;
  assert.deepEqual(writeTextSlot.args, ["secret-value", { secret: true }]);

  const pngBytes = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);
  const writeImgReq = writeClipboardImage(pngBytes, { secret: false });
  writeImgSlot.control.resolve(undefined);
  await writeImgReq.promise;
  assert.deepEqual(writeImgSlot.args, [pngBytes, { secret: false }]);

  const rawTextSlot = harness.scriptRequest("readClipboardText");
  const rawText = readClipboardText();
  rawText.cancel();
  await assert.rejects(rawText.promise, err => err instanceof Error && err.code === "Cancelled");
  assert.equal(rawTextSlot.control.cancelCalls, 1);

  const scopedTextSlot = harness.scriptRequest("readClipboardText");
  let disposeText;
  const scopedText = createRoot(d => {
    disposeText = d;
    return clipboardReadText();
  });
  flush();
  disposeText();
  flush();
  assert.equal(await scopedText, null);
  assert.equal(scopedTextSlot.control.cancelCalls, 1);

  // Late native delivery winning the race against owner disposal must release handles immediately.
  let resolveLateImage;
  harness.enqueue("readClipboardImage", () => ({
    promise: new Promise(resolve => {
      resolveLateImage = resolve;
    }),
    cancel() {},
  }));
  let disposeImg;
  const scopedImg = createRoot(d => {
    disposeImg = d;
    return clipboardReadImage();
  });
  flush();
  disposeImg();
  flush();
  const lateClipImg = harness.mintImageHandle("zgui-blob://clip");
  assert.equal(harness.counts().imageHandles, 1);
  resolveLateImage(lateClipImg);
  assert.equal(await scopedImg, null);
  assert.equal(harness.counts().imageHandles, 0);

  let resolveLateEntries;
  harness.enqueue("readClipboardSystemEntries", () => ({
    promise: new Promise(resolve => {
      resolveLateEntries = resolve;
    }),
    cancel() {},
  }));
  let disposeEntries;
  const scopedEntries = createRoot(d => {
    disposeEntries = d;
    return clipboardReadSystemEntries();
  });
  const dirA = harness.mintSystemDirHandle("a", "read");
  const dirB = harness.mintSystemDirHandle("b", "read");
  resolveLateEntries({
    action: "cut",
    entries: [
      { dir: dirA, relativePath: "a" },
      { dir: dirB, relativePath: "b" },
    ],
  });
  disposeEntries();
  flush();
  assert.equal(await scopedEntries, null);
  assert.equal(harness.counts().systemFileHandles, 0);

  let resolveLateSysImg;
  harness.enqueue("registerSystemImage", () => ({
    promise: new Promise(resolve => {
      resolveLateSysImg = resolve;
    }),
    cancel() {},
  }));
  let disposeSysImg;
  const sysRoot = harness.mintSystemDirHandle("/photos", "read");
  const scopedSysImg = createRoot(d => {
    disposeSysImg = d;
    return loadSystemImage({ dir: sysRoot, relativePath: "hero.png" });
  });
  disposeSysImg();
  flush();
  resolveLateSysImg(harness.mintImageHandle("zgui-blob://sys"));
  assert.equal(await scopedSysImg, null);
  assert.equal(harness.counts().imageHandles, 0);
  sysRoot.close();

  // Manual readClipboardImage leaves the handle alive for explicit caller release.
  const manualSlot = harness.scriptRequest("readClipboardImage");
  const manualReq = readClipboardImage();
  const manualImg = harness.mintImageHandle("zgui-blob://manual");
  manualSlot.control.resolve(manualImg);
  assert.equal(await manualReq.promise, manualImg);
  assert.equal(harness.counts().imageHandles, 1);
  manualImg.release();
  assert.equal(harness.counts().imageHandles, 0);
});

test("workspace and system handle requests preserve HostRequest<T>, close on race, and uphold Strict rejections", async t => {
  const {
    createScopedFetch,
    httpRequest,
    openAuthorizedDirectory,
    openDirectoryDialog,
    openFileDialog,
    openSystemDirectoryDialog,
    restoreBookmark,
    restoreSystemGrant,
    saveFileDialog,
    watchDirectory,
  } = await import("@hewel/zgui-services");
  const { createRoot, flush } = await import("solid-js");

  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const unhandled = [];
  const onUnhandled = reason => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);
  t.after(() => process.off("unhandledRejection", onUnhandled));

  // 1. Pending handle requests cancelled by Solid owner cleanup do not produce unhandled rejections,
  //    while callers awaiting .promise still observe code === "Cancelled".
  const fileDialogSlot = harness.scriptRequest("openFileDialog");
  const saveDialogSlot = harness.scriptRequest("saveFileDialog");
  const sysDialogSlot = harness.scriptRequest("openSystemDirectoryDialog");
  const httpSlot = harness.scriptHttp();

  let disposePending;
  let awaitedFilePromise;
  createRoot(d => {
    disposePending = d;
    const fileReq = openFileDialog({ title: "Open" });
    awaitedFilePromise = fileReq.promise;
    saveFileDialog({ suggestedName: "a.md" });
    openSystemDirectoryDialog({ title: "System" });
    httpRequest({ url: "https://api.example.com/items" });
  });
  flush();
  assert.equal(harness.counts().requests, 3);
  assert.equal(harness.counts().httpRequests, 1);

  disposePending();
  flush();
  await assert.rejects(awaitedFilePromise, err => err instanceof Error && err.code === "Cancelled");
  await Bun.sleep(10);
  assert.equal(fileDialogSlot.control.cancelCalls, 1);
  assert.equal(saveDialogSlot.control.cancelCalls, 1);
  assert.equal(sysDialogSlot.control.cancelCalls, 1);
  assert.equal(httpSlot.control.cancelCalls, 1);
  assert.equal(harness.counts().requests, 0);
  assert.equal(harness.counts().httpRequests, 0);
  assert.deepEqual(unhandled, []);

  // 2. Resolved handles AND late native settlements racing with owner cleanup both close cleanly.
  const dirDialogSlot = harness.scriptRequest("openDirectoryDialog");
  let resolveLateBookmark;
  harness.enqueue("restoreBookmark", () => ({
    promise: new Promise(resolve => {
      resolveLateBookmark = resolve;
    }),
    cancel() {},
  }));
  const sysGrantSlot = harness.scriptRequest("restoreSystemGrant");

  let disposeResolved;
  let dirReq;
  let bookmarkReq;
  let sysGrantReq;
  const watchEvents = [];
  createRoot(d => {
    disposeResolved = d;
    const authDir = openAuthorizedDirectory("$XDG_DOCUMENTS_DIR/notes");
    watchDirectory(authDir, { recursive: true, debounceMs: 80 }, events => {
      watchEvents.push(...events);
    });
    dirReq = openDirectoryDialog({ title: "Workspace" });
    bookmarkReq = restoreBookmark("tok-ws");
    sysGrantReq = restoreSystemGrant("tok-sys");
  });
  flush();

  const pickedDir = harness.mintWorkspaceHandle("dir", "picked", "readwrite");
  const grantedSys = harness.mintSystemDirHandle("sys", "readwrite");
  dirDialogSlot.control.resolve(pickedDir);
  sysGrantSlot.control.resolve(grantedSys);
  assert.equal(await dirReq.promise, pickedDir);
  assert.equal(await sysGrantReq.promise, grantedSys);
  assert.equal(harness.counts().fileHandles, 2);
  assert.equal(harness.counts().fsWatchers, 1);
  assert.equal(harness.counts().systemFileHandles, 1);

  // Dispose owner BEFORE late bookmark settlement arrives on microtask queue.
  disposeResolved();
  flush();
  const lateFile = harness.mintWorkspaceHandle("file", "late.md", "readwrite");
  resolveLateBookmark(lateFile);
  assert.equal(await bookmarkReq.promise, lateFile);
  assert.equal(harness.counts().fileHandles, 0);
  assert.equal(harness.counts().fsWatchers, 0);
  assert.equal(harness.counts().systemFileHandles, 0);

  // 3. createScopedFetch pre-aborted and mid-flight AbortSignal both reject with code: "Cancelled".
  const scopedFetch = createScopedFetch({ baseUrl: "https://api.example.com" });
  await assert.rejects(
    scopedFetch("/aborted", { signal: { aborted: true } }),
    err => err instanceof Error && err.code === "Cancelled",
  );
  const controller = new AbortController();
  const liveFetchSlot = harness.scriptHttp();
  const liveFetchPromise = scopedFetch("/live", { signal: controller.signal });
  assert.ok(liveFetchSlot.control);
  controller.abort();
  await assert.rejects(liveFetchPromise, err => err instanceof Error && err.code === "Cancelled");

  // 4. Non-cleanup rejections remain observable on the returned HostRequest while owner stays alive.
  const badSlot = harness.scriptRequest("restoreBookmark");
  let disposeAlive;
  let badReq;
  createRoot(d => {
    disposeAlive = d;
    badReq = restoreBookmark("missing-token");
  });
  flush();
  const notFound = hostError("NotFound", "bookmark missing");
  badSlot.control.reject(notFound);
  await assert.rejects(badReq.promise, err => err === notFound);
  disposeAlive();
  flush();
});

test("SQLite openDatabase, openKvStore, and two-phase session retirement leave zero leaks or rejections", async t => {
  const { openDatabase, openFileDialog, openKvStore, readTextAsset, registerImageBytes } =
    await import("@hewel/zgui-services");
  const { createRoot, flush } = await import("solid-js");

  const harness = createConformanceHost();
  harness.install(t, "mounted");

  let dispose;
  let dbHandle;
  let kvStore;
  let explicitImg;
  let pendingAsset;
  let pendingDialog;
  harness.scriptRequest("readTextAsset");
  harness.scriptRequest("openFileDialog");

  createRoot(d => {
    dispose = d;
    dbHandle = openDatabase("main");
    kvStore = openKvStore("main", "ns");
    explicitImg = registerImageBytes(new Uint8Array([1, 2, 3]));
    pendingAsset = readTextAsset("assets/slow.txt");
    pendingDialog = openFileDialog();
  });
  flush();

  const res = await dbHandle.transaction(async tx => {
    await tx.execute("INSERT INTO t VALUES (1)");
    return 42;
  });
  assert.equal(res, 42);

  await assert.rejects(
    dbHandle.transaction(async () => {
      throw new Error("boom");
    }),
    /boom/,
  );

  const timeoutErr = hostError("E_TX_TIMEOUT", "timed out");
  const pendingTx = dbHandle.transaction(async () => new Promise(() => {}));
  await Bun.sleep(0);
  assert.equal(harness.counts().sqliteTransactions, 1);
  harness.triggerLastSqliteTimeout(timeoutErr);
  await assert.rejects(pendingTx, err => err === timeoutErr);

  await kvStore.set("k1", { ok: true });
  assert.deepEqual(await kvStore.get("k1"), { ok: true });
  assert.equal(await kvStore.delete("k1"), true);
  assert.equal(await kvStore.get("k1"), null);

  // Two-phase retirement: beginStop silences pending one-shot requests before Solid dispose,
  // Solid onCleanup closes owned databases, while unowned explicitImg is reported in leaked counts.
  const { leaked, unhandled } = await harness.retire(() => {
    dispose();
    flush();
  });
  assert.deepEqual(unhandled, []);
  assert.equal(leaked.requests, 0);
  assert.equal(leaked.sqliteDatabases, 0);
  assert.equal(leaked.imageHandles, 1, "unowned registerImageBytes handle is reported as leaked");

  // Post-retirement cancel/close/release calls are idempotent no-ops (never throw ReferenceError).
  pendingAsset.cancel();
  pendingDialog.cancel();
  explicitImg.release();
  dbHandle.close();
});

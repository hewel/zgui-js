import assert from "node:assert/strict";
import { test } from "node:test";
import { mountOwned } from "../../packages/ui/dist/renderer/index.js";
import { createConformanceHost, hostError } from "./services-conformance-host.mjs";

const cancelled = err => err instanceof Error && err.code === "Cancelled";

test("services defer host lookup during preflight and coerce owner-cancelled loadTextAsset", async t => {
  const missingFailure = new Error("undeclared asset");
  const harness = createConformanceHost();
  const handle = harness.install(t, "preflight-trap");
  const S = await import("@hewel/zgui-services");
  handle.mount();

  const okSlot = harness.scriptRequest("readTextAsset");
  const cancelSlot = harness.scriptRequest("readTextAsset");
  harness.enqueue("readTextAsset", () => {
    throw missingFailure;
  });

  const req = S.readTextAsset("assets/message.txt");
  assert.equal(req, okSlot.request);
  okSlot.control.resolve("text");
  assert.equal(await req.promise, "text");

  let loaded = Promise.resolve("");
  const dispose = mountOwned(() => {
    loaded = S.loadTextAsset("assets/cancelled.txt");
  });
  dispose();
  assert.equal(cancelSlot.control.cancelCalls, 1);
  assert.equal(await loaded, "");
  assert.throws(
    () => S.readTextAsset("assets/missing.txt"),
    err => err === missingFailure,
  );
});

test("Solid owner disposal releases scoped handles, sockets, streams, commands, and workers without leaking", async t => {
  const S = await import("@hewel/zgui-services");
  const harness = createConformanceHost();
  harness.install(t, "mounted");
  const unhandled = [];
  const onUnhandled = reason => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);
  t.after(() => process.off("unhandledRejection", onUnhandled));

  const fileDialogSlot = harness.scriptRequest("openFileDialog");
  const httpSlot = harness.scriptHttp();

  let explicitImg;
  let bufferedCmd;
  let worker;
  let filePromise = Promise.resolve(null);
  const dispose = mountOwned(() => {
    explicitImg = S.registerImageAsset("assets/explicit.png");
    S.loadImageAsset("assets/scoped.png");
    S.loadImageBytes(new Uint8Array([1, 2, 3]));
    S.loadImagePixels(new Uint8Array(4), 1, 1);
    S.connectUnixSocket("/run/example.sock", {});
    S.onControlMessage(() => undefined);
    S.openEventStream({ url: "https://api.example.com/events" }, { onMessage() {} });
    S.connectWebSocket({ url: "wss://api.example.com/ws" }, { onMessage() {} });
    worker = S.spawnWorker("indexer");
    bufferedCmd = S.spawnCommand("/usr/bin/example", ["a"]);
    S.spawnCommand("/usr/bin/example", ["a"], { stream: true });
    S.watchDirectory(
      S.openAuthorizedDirectory("$XDG_DOCUMENTS_DIR/notes"),
      { recursive: true },
      () => {},
    );
    filePromise = S.openFileDialog({ title: "Open" }).promise;
    S.httpRequest({ url: "https://api.example.com/items" });
  });

  assert.equal(harness.counts().imageHandles, 4);
  assert.equal(harness.counts().childProcesses, 2);
  assert.equal(harness.counts().requests, 2);
  assert.equal(harness.counts().httpRequests, 1);

  dispose();
  await assert.rejects(filePromise, cancelled);
  await assert.rejects(bufferedCmd.promise, cancelled);
  await Bun.sleep(10);

  assert.equal(fileDialogSlot.control.cancelCalls, 1);
  assert.equal(httpSlot.control.cancelCalls, 1);
  assert.equal(worker.terminated, true);
  assert.deepEqual(unhandled, []);
  assert.equal(harness.counts().imageHandles, 1, "only unowned registerImageAsset remains");
  for (const k of [
    "unixSockets",
    "controlListeners",
    "eventStreams",
    "webSockets",
    "workers",
    "childProcesses",
    "fileHandles",
    "fsWatchers",
    "requests",
    "httpRequests",
  ]) {
    assert.equal(harness.counts()[k], 0, `${k} leaked after owner disposal`);
  }
  explicitImg.release();
  assert.equal(harness.counts().imageHandles, 0);
});

test("late native settlements racing with owner disposal immediately release/close returned handles", async t => {
  const S = await import("@hewel/zgui-services");
  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const textSlot = harness.scriptRequest("readClipboardText");
  let scopedText = Promise.resolve(null);
  mountOwned(() => {
    scopedText = S.clipboardReadText();
  })();
  assert.equal(textSlot.control.cancelCalls, 1);
  assert.equal(await scopedText, null);

  const scriptDeferred = method => {
    let resolve;
    harness.enqueue(method, () => ({
      promise: new Promise(r => {
        resolve = r;
      }),
      cancel() {},
    }));
    return v => resolve(v);
  };
  const resolveImg = scriptDeferred("readClipboardImage");
  const resolveEntries = scriptDeferred("readClipboardSystemEntries");
  const resolveSysImg = scriptDeferred("registerSystemImage");
  const resolveBookmark = scriptDeferred("restoreBookmark");

  const sysRoot = harness.mintSystemDirHandle("/photos", "read");
  let scopedImg = Promise.resolve(null);
  let scopedEntries = Promise.resolve(null);
  let scopedSysImg = Promise.resolve(null);
  let bookmarkReq;
  mountOwned(() => {
    scopedImg = S.clipboardReadImage();
    scopedEntries = S.clipboardReadSystemEntries();
    scopedSysImg = S.loadSystemImage({ dir: sysRoot, relativePath: "hero.png" });
    bookmarkReq = S.restoreBookmark("tok-ws");
  })();

  resolveImg(harness.mintImageHandle("zgui-blob://clip"));
  resolveEntries({
    action: "cut",
    entries: [
      { dir: harness.mintSystemDirHandle("a", "read"), relativePath: "a" },
      { dir: harness.mintSystemDirHandle("b", "read"), relativePath: "b" },
    ],
  });
  resolveSysImg(harness.mintImageHandle("zgui-blob://sys"));
  const lateFile = harness.mintWorkspaceHandle("file", "late.md", "readwrite");
  resolveBookmark(lateFile);

  assert.equal(await scopedImg, null);
  assert.equal(await scopedEntries, null);
  assert.equal(await scopedSysImg, null);
  assert.equal(await bookmarkReq.promise, lateFile);
  sysRoot.close();
  assert.deepEqual(
    [
      harness.counts().imageHandles,
      harness.counts().systemFileHandles,
      harness.counts().fileHandles,
    ],
    [0, 0, 0],
  );
});

test("createScopedFetch honors pre-aborted and mid-flight AbortSignal", async t => {
  const { createScopedFetch } = await import("@hewel/zgui-services");
  const harness = createConformanceHost();
  harness.install(t, "mounted");
  const scopedFetch = createScopedFetch({ baseUrl: "https://api.example.com" });

  await assert.rejects(scopedFetch("/aborted", { signal: { aborted: true } }), cancelled);
  const controller = new AbortController();
  const slot = harness.scriptHttp();
  const pending = scopedFetch("/live", { signal: controller.signal });
  assert.ok(slot.control);
  controller.abort();
  await assert.rejects(pending, cancelled);
});

test("db.transaction commits/rolls back/times out, openKvStore round-trips, and two-phase retirement is leak-free", async t => {
  const S = await import("@hewel/zgui-services");
  const harness = createConformanceHost();
  harness.install(t, "mounted");
  harness.scriptRequest("readTextAsset");

  let db;
  let kv;
  let explicitImg;
  let pendingAsset;
  const dispose = mountOwned(() => {
    db = S.openDatabase("main");
    kv = S.openKvStore("main", "ns");
    explicitImg = S.registerImageBytes(new Uint8Array([1, 2, 3]));
    pendingAsset = S.readTextAsset("assets/slow.txt");
  });

  assert.equal(
    await db.transaction(async tx => {
      await tx.execute("INSERT INTO t VALUES (1)");
      return 42;
    }),
    42,
  );
  assert.equal(harness.lastSqliteTx().commits, 1);

  await assert.rejects(
    db.transaction(async () => {
      throw new Error("boom");
    }),
    /boom/,
  );
  assert.equal(harness.lastSqliteTx().rollbacks, 1);

  const timeoutErr = hostError("E_TX_TIMEOUT", "timed out");
  const pendingTx = db.transaction(async () => new Promise(() => {}));
  await Bun.sleep(0);
  assert.equal(harness.counts().sqliteTransactions, 1);
  harness.triggerLastSqliteTimeout(timeoutErr);
  await assert.rejects(pendingTx, err => err === timeoutErr);

  await kv.set("k1", { ok: true });
  assert.deepEqual(await kv.get("k1"), { ok: true });
  assert.equal(await kv.delete("k1"), true);
  assert.equal(await kv.get("k1"), null);

  const { leaked, unhandled } = await harness.retire(() => dispose());
  assert.deepEqual(unhandled, []);
  assert.deepEqual([leaked.requests, leaked.sqliteDatabases, leaked.imageHandles], [0, 0, 1]);
  pendingAsset.cancel();
  explicitImg.release();
  db.close();
});

test("connectTypedUnixSocket validates kind 0x00 payloads, routes protocol errors, and preserves binary side channels", async t => {
  const S = await import("@hewel/zgui-services");
  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const received = [];
  const protocolErrors = [];
  const rawImages = [];
  const binaryImages = [];
  const closes = [];

  let client;
  const dispose = mountOwned(() => {
    client = S.connectTypedUnixSocket("/run/demo.sock", {
      acceptRawImages: true,
      decode(raw) {
        if (typeof raw !== "object" || raw === null || raw.v !== 1 || typeof raw.msg !== "string") {
          throw new Error("unsupported protocol version or shape");
        }
        return { v: 1, msg: raw.msg };
      },
      onMessage(msg) {
        received.push(msg);
      },
      onProtocolError(error, raw) {
        protocolErrors.push({ message: error.message, raw });
      },
      onBinaryImage(img) {
        binaryImages.push(img);
      },
      onRawImage(delivery) {
        rawImages.push(delivery);
      },
      onClose(err) {
        closes.push(err);
      },
    });
  });

  const sock = harness.lastUnixSocket();
  assert.equal(sock.options.framing, "length");
  assert.equal(sock.options.acceptRawImages, true);

  client.send({ op: "ping", n: 7 });
  assert.deepEqual(sock.sent, ['{"op":"ping","n":7}']);

  client.sendDescriptorHandoff({ kind: "handoff", v: 1 }, []);
  assert.deepEqual(sock.handoffs, [{ headerJson: '{"kind":"handoff","v":1}', descriptors: [] }]);

  // Valid message, invalid JSON, and version mismatch.
  sock.emitMessage('{"v":1,"msg":"hello"}');
  sock.emitMessage("{not-json");
  sock.emitMessage('{"v":2,"msg":"future"}');
  assert.deepEqual(received, [{ v: 1, msg: "hello" }]);
  assert.equal(protocolErrors.length, 2);
  assert.equal(protocolErrors[0].raw, "{not-json");
  assert.match(protocolErrors[1].message, /unsupported protocol version/);

  // Binary side channels pass straight through.
  const img = harness.mintImageHandle("zgui-blob://bin");
  sock.emitBinaryImage(img);
  const strip = harness.mintImageHandle("zgui-blob://strip");
  sock.emitRawImage({ ticket: "1", rasterKey: "0", width: 10, height: 10, handle: strip });
  assert.equal(binaryImages.length, 1);
  assert.equal(rawImages.length, 1);
  img.release();
  strip.release();

  // Owner disposal closes the socket without leaking.
  dispose();
  assert.equal(harness.counts().unixSockets, 0);
  assert.equal(closes.length, 0, "explicit close must not invoke onClose");
});

test("createUnixSocketRpc multiplexes replies, enforces timeouts/bounds, and cleans up on send error, EOF, close, and owner disposal", async t => {
  const S = await import("@hewel/zgui-services");
  const harness = createConformanceHost();
  harness.install(t, "mounted");

  const notifications = [];
  const protocolErrors = [];

  const makeRpc = (extra = {}) =>
    S.createUnixSocketRpc("/run/rpc.sock", {
      maxPending: 2,
      defaultTimeoutMs: 60,
      encodeRequest: (id, req) => JSON.stringify({ id, ...req }),
      decodeInbound(raw) {
        if (typeof raw !== "object" || raw === null) throw new Error("not an object");
        if (raw.kind === "notify") return { kind: "notification", value: raw.data };
        if (typeof raw.id !== "number") throw new Error("missing id");
        if (typeof raw.error === "string") {
          return { kind: "error", id: raw.id, message: raw.error, code: raw.code };
        }
        return { kind: "reply", id: raw.id, result: raw.result };
      },
      onNotification: value => notifications.push(value),
      onProtocolError: (err, raw) => protocolErrors.push({ err, raw }),
      ...extra,
    });

  // 1. Out-of-order replies, notifications, protocol error, bounded maxPending, send failure, cancel, timeout.
  const rpc1 = makeRpc();
  const sock1 = harness.lastUnixSocket();
  const r1 = rpc1.request({ method: "first" });
  const r2 = rpc1.request({ method: "second" });
  assert.equal(rpc1.pendingCount(), 2);

  // Exceeding maxPending rejects immediately with E_RPC_LIMIT.
  const over = rpc1.request({ method: "third" });
  await assert.rejects(over.promise, err => err.code === "E_RPC_LIMIT");

  // Out-of-order reply delivery + notification + malformed frame.
  sock1.emitMessage('{"kind":"notify","data":"ping"}');
  sock1.emitMessage("bad-json");
  sock1.emitMessage('{"id":2,"result":"two"}');
  sock1.emitMessage('{"id":1,"error":"boom","code":"E_CUSTOM"}');
  assert.equal(await r2.promise, "two");
  await assert.rejects(r1.promise, err => err.code === "E_CUSTOM" && err.message === "boom");
  assert.deepEqual(notifications, ["ping"]);
  assert.equal(protocolErrors.length, 1);
  assert.equal(rpc1.pendingCount(), 0);

  // Send failure cleans up pending map cleanly.
  sock1.setFailNextSend(hostError("E_IO", "broken pipe"));
  const sendFail = rpc1.request({ method: "fail" });
  await assert.rejects(sendFail.promise, err => err.code === "E_IO");
  assert.equal(rpc1.pendingCount(), 0);

  // Explicit cancel rejects with Cancelled and cleans up pending map.
  const cancelledReq = rpc1.request({ method: "cancel-me" });
  cancelledReq.cancel();
  await assert.rejects(cancelledReq.promise, cancelled);
  assert.equal(rpc1.pendingCount(), 0);

  // Timeout rejects with E_TIMEOUT and cleans up pending map.
  const timedOut = rpc1.request({ method: "slow" }, { timeoutMs: 15 });
  await assert.rejects(timedOut.promise, err => err.code === "E_TIMEOUT");
  assert.equal(rpc1.pendingCount(), 0);

  // Explicit close() rejects pending requests even though raw onClose is not fired.
  const onCloseCalled = [];
  const pendingAtClose = rpc1.request({ method: "open-at-close" }, { timeoutMs: 5000 });
  rpc1.close();
  await assert.rejects(pendingAtClose.promise, err => err.code === "E_CLOSED");
  assert.equal(rpc1.pendingCount(), 0);
  assert.equal(onCloseCalled.length, 0);

  // 2. Peer EOF rejects all pending requests and forwards onClose.
  const eofErr = hostError("E_EOF", "peer disconnected");
  const closes = [];
  const rpc2 = makeRpc({ onClose: err => closes.push(err) });
  const sock2 = harness.lastUnixSocket();
  const pendingAtEof = rpc2.request({ method: "eof" }, { timeoutMs: 5000 });
  sock2.emitClose(eofErr);
  await assert.rejects(pendingAtEof.promise, err => err === eofErr);
  assert.deepEqual(closes, [eofErr]);
  assert.equal(rpc2.pendingCount(), 0);

  // 3. Solid owner disposal rejects pending requests, clears timers, and releases socket cleanly.
  let ownedRpc;
  let ownedPending;
  const dispose = mountOwned(() => {
    ownedRpc = makeRpc();
    ownedPending = ownedRpc.request({ method: "owned" }, { timeoutMs: 5000 });
  });
  assert.equal(ownedRpc.pendingCount(), 1);
  dispose();
  await assert.rejects(ownedPending.promise, err => err.code === "E_CLOSED");
  assert.equal(ownedRpc.pendingCount(), 0);
  assert.equal(harness.counts().unixSockets, 0);
});

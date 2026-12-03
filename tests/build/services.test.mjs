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

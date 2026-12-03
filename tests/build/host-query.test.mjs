import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { bundle } from "../../packages/build/src/build.ts";

const sdk = await (async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-host-query-"));
  try {
    const entry = path.join(dir, "entry.ts");
    await writeFile(
      entry,
      'export { createSignal, flush } from "@hewel/zgui";\nexport { mountOwned } from "@hewel/zgui/renderer";\nexport { createHostQuery } from "@hewel/zgui-services";\n',
    );
    const { files } = await bundle(entry, { appDirectory: dir, hostEntry: false });
    for (const [name, bytes] of files) await writeFile(path.join(dir, name), bytes);
    return await import(pathToFileURL(path.join(dir, "app.mjs")).href);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
})();
const { createHostQuery, createSignal, flush, mountOwned } = sdk;

function makeRequest(label = "req", { rejectOnCancel = true } = {}) {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => ((resolve = res), (reject = rej)));
  let cancelCount = 0;
  const request = {
    label,
    promise,
    get cancelCount() {
      return cancelCount;
    },
    cancel() {
      assert.equal(this, request, "cancel() must receive HostRequest as receiver");
      cancelCount += 1;
      if (rejectOnCancel)
        reject(Object.assign(new Error(`Cancelled ${label}`), { code: "Cancelled" }));
    },
  };
  return { request, resolve, reject };
}

async function flushMicrotasks(rounds = 8) {
  for (let i = 0; i < rounds; i += 1) await Promise.resolve();
}

function trackUnhandled(t) {
  const unhandled = [];
  const handler = r => unhandled.push(r);
  process.on("unhandledRejection", handler);
  t.after(() => {
    process.off("unhandledRejection", handler);
    assert.deepEqual(unhandled, [], `unexpected unhandled rejections: ${unhandled.join(", ")}`);
  });
}

function mountQuery(t, setup) {
  let result;
  let dispose = mountOwned(() => {
    result = setup();
  });
  const stop = () => {
    const fn = dispose;
    dispose = undefined;
    fn?.();
  };
  t.after(stop);
  return { ...result, dispose: stop };
}

test("createHostQuery requires owner, tracks only source/refetch, treats 0/empty-string as enabled and null/undefined/false as disabled", async t => {
  trackUnhandled(t);
  assert.throws(
    () =>
      createHostQuery(
        () => "a",
        () => ({ promise: Promise.resolve("x"), cancel() {} }),
      ),
    /active Solid owner/,
  );

  const [requests, fetches, errors] = [[], [], []];
  const { query, setSource, setIncidental } = mountQuery(t, () => {
    const [source, setSource] = createSignal(false);
    const [incidental, setIncidental] = createSignal(0);
    const query = createHostQuery(
      source,
      input => {
        incidental();
        fetches.push(input);
        const r = makeRequest(String(input));
        requests.push(r);
        return r.request;
      },
      {
        initialValue: "init",
        keepPreviousData: true,
        onError: err => (incidental(), errors.push(err)),
      },
    );
    return { query, setSource, setIncidental };
  });

  assert.deepEqual(
    [query.data(), query.loading(), query.error(), fetches.length],
    ["init", false, undefined, 0],
  );
  setSource(0);
  flush();
  assert.deepEqual([fetches, query.loading()], [[0], true]);
  requests[0].resolve("zero-result");
  await flushMicrotasks();
  assert.deepEqual([query.data(), query.loading()], ["zero-result", false]);

  setSource("");
  flush();
  assert.deepEqual([fetches, query.loading(), query.data()], [[0, ""], true, "zero-result"]);

  let callableRuns = 0;
  const payloadFn = () => ((callableRuns += 1), "should-not-run");
  requests[1].resolve(payloadFn);
  await flushMicrotasks();
  assert.deepEqual([query.data(), callableRuns], [payloadFn, 0]);

  setIncidental(1);
  flush();
  assert.equal(fetches.length, 2);

  setSource("coalesced");
  query.refetch();
  flush();
  assert.deepEqual([fetches, requests.length], [[0, "", "coalesced"], 3]);

  setSource(null);
  flush();
  assert.deepEqual(
    [requests[2].request.cancelCount, query.data(), query.loading(), query.error()],
    [1, "init", false, undefined],
  );
  await flushMicrotasks();
  assert.equal(errors.length, 0, "own cancellation must not surface error");
});

test("createHostQuery handles out-of-order settlement, keepPreviousData: false, external Cancelled errors, sync throws, bare Promises, and disposal", async t => {
  trackUnhandled(t);
  const [issued, errors] = [[], []];
  let activeFetcher = input => {
    const r = makeRequest(input, { rejectOnCancel: false });
    issued.push(r);
    return r.request;
  };
  const { query, setSource, dispose } = mountQuery(t, () => {
    const [source, setSource] = createSignal("first");
    const query = createHostQuery(source, input => activeFetcher(input), {
      initialValue: "empty",
      keepPreviousData: false,
      onError: err => errors.push(err),
    });
    return { query, setSource };
  });

  assert.deepEqual([issued.length, query.loading()], [1, true]);
  setSource("second");
  flush();
  assert.deepEqual([issued[0].request.cancelCount, issued.length], [1, 2]);
  issued[0].resolve("stale-first");
  await flushMicrotasks();
  assert.deepEqual([query.data(), query.loading()], ["empty", true]);

  issued[1].resolve("fresh-second");
  await flushMicrotasks();
  assert.deepEqual([query.data(), query.loading()], ["fresh-second", false]);

  setSource("third");
  flush();
  assert.equal(query.data(), "empty");
  const externalCancelled = Object.assign(new Error("Upstream cancelled"), { code: "Cancelled" });
  issued[2].reject(externalCancelled);
  await flushMicrotasks();
  assert.deepEqual(
    [query.loading(), query.error(), errors],
    [false, externalCancelled, [externalCancelled]],
  );

  activeFetcher = () => Promise.resolve("bare-promise");
  setSource("bare");
  flush();
  assert.equal(query.loading(), false);
  assert.ok(query.error() instanceof TypeError);
  assert.equal(errors.length, 2);

  activeFetcher = () => {
    throw "sync-string-boom";
  };
  setSource("sync-boom");
  flush();
  assert.deepEqual([query.error()?.message, errors.length], ["sync-string-boom", 3]);

  activeFetcher = input => {
    const r = makeRequest(input, { rejectOnCancel: false });
    issued.push(r);
    return r.request;
  };
  setSource("pending-before-dispose");
  flush();
  const last = issued.at(-1);
  assert.equal(query.loading(), true);
  dispose();
  assert.deepEqual([last.request.cancelCount, query.loading()], [1, false]);

  last.reject(new Error("late after dispose"));
  query.refetch();
  await flushMicrotasks();
  assert.deepEqual([issued.length, errors.length], [4, 3]);
});

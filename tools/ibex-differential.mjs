import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setImmediate } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { runInNewContext } from "node:vm";

async function runModules(modules) {
  const dir = mkdtempSync(join(tmpdir(), "ibex-conformance-"));
  try {
    for (const [name, source] of Object.entries(modules)) {
      assert.match(name, /^[\w-]+\.mjs$/);
      writeFileSync(join(dir, name), source);
    }
    await import(pathToFileURL(join(dir, "main.mjs")).href);
    return await globalThis.result;
  } finally {
    delete globalThis.result;
    rmSync(dir, { recursive: true, force: true });
  }
}

async function checkV8() {
  const corpus = JSON.parse(
    readFileSync(new URL("../tests/fixtures/ibex-conformance.json", import.meta.url), "utf8"),
  );
  assert.equal(corpus.schemaVersion, 1);
  const failures = [];
  let checked = 0;
  for (const test of corpus.cases) {
    if (test.status === "unsupported") continue;
    const unhandled = [];
    const record = reason => unhandled.push(reason.message);
    process.on("unhandledRejection", record);
    try {
      const result = test.modules
        ? await runModules(test.modules)
        : await runInNewContext(`(function() { ${test.script}\n })()`, {}, { filename: test.id });
      // Node reports unhandled promises only after the microtask queue drains.
      await setImmediate();
      assert.deepEqual(unhandled, test.unhandled ?? []);
      const actual = JSON.parse(JSON.stringify(result));
      if (test.status === "knownDiff") {
        assert.notDeepEqual(test.ibexExpected, test.v8Expected, `Promote ${test.id} to supported`);
        assert.deepEqual(actual, test.v8Expected);
      } else {
        assert.equal(test.status, "supported");
        assert.deepEqual(actual, test.expected);
      }
      checked++;
    } catch (error) {
      failures.push(`${test.id}: ${error.message}`);
    } finally {
      process.off("unhandledRejection", record);
    }
  }
  assert.equal(failures.length, 0, failures.join("\n"));
  console.log(`Node ${process.version}: ${checked} conformance results matched`);
}

if (process.versions.bun) {
  execFileSync("node", [import.meta.filename], {
    env: { ...process.env, TZ: "UTC", LANG: "en_US.UTF-8", LC_ALL: "en_US.UTF-8" },
    stdio: "inherit",
  });
} else {
  await checkV8();
  execFileSync(
    "cargo",
    ["test", "-q", "-p", "js-runtime", "--offline", "--test", "integration", "--", "conformance"],
    {
      cwd: new URL("../", import.meta.url),
      stdio: "inherit",
    },
  );
}

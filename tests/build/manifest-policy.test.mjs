import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { bundle, publishApplication, workspaceRoot } from "../../packages/build/src/build.ts";
import schema from "../../schemas/package.schema.json" with { type: "json" };
import cases from "../fixtures/capability-conformance.json" with { type: "json" };
import { validateAgainstSchema } from "./schema-fixture.mjs";

const props = schema.properties;
const caps = props.capabilities.properties;
const worker = name => ({
  name,
  path: `workers/${name}.mjs`,
  sourceMap: `workers/${name}.mjs.map`,
});

function checkSchema(value, definition, valid = true) {
  const validate = () => validateAgainstSchema(value, definition, schema);
  if (valid) validate();
  else assert.throws(validate, { name: "AssertionError" }, JSON.stringify(value));
}

async function publisher(t) {
  const appDirectory = await mkdtemp(path.join(tmpdir(), "zgui-manifest-policy-"));
  t.after(() => rm(appDirectory, { recursive: true, force: true }));
  const src = path.join(appDirectory, "src");
  const [packageFile, overlayFile] = [
    path.join(appDirectory, "package.json"),
    path.join(appDirectory, "overlay.json"),
  ];
  await mkdir(src);
  const entry = path.join(src, "main.tsx");
  await writeFile(
    entry,
    'import { renderApp, type NativeNode } from "@hewel/zgui";\nexport const hostApiVersion = 1;\nexport const mount = (root: NativeNode) => renderApp(() => <text>Policy</text>, root);\n',
  );
  await writeFile(path.join(src, "worker.ts"), "export const run = (v: unknown) => v;\n");
  const compiled = await bundle(entry, { appDirectory });
  return async (zgui, { extraCapabilities, overlay } = {}) => {
    await writeFile(packageFile, JSON.stringify({ zgui }));
    if (overlay) await writeFile(overlayFile, JSON.stringify(overlay));
    const { manifest } = await publishApplication("policy-fixture", compiled, {
      root: workspaceRoot,
      appDirectory,
      extraCapabilities,
      capabilitiesFile: overlay ? overlayFile : undefined,
    });
    return manifest;
  };
}

test("manifest text, worker declarations, and bytecode formats agree with package schema boundaries", async t => {
  const publish = await publisher(t);
  for (const { value, valid } of cases.bytecodeFormats)
    checkSchema(value, props.bytecodeFormat, valid);
  const sourceManifest = await publish({});
  checkSchema(sourceManifest, schema);
  const bytecodeManifest = { ...sourceManifest, entry: "app.ibc" };
  const bytecodeFormat = "ibex-ibc-v1";
  const engineAbi = "ibex-ibc-v1:fixture";
  checkSchema({ ...bytecodeManifest, bytecodeFormat, engineAbi }, schema);
  checkSchema({ ...bytecodeManifest, bytecodeFormat }, schema, false);
  checkSchema({ ...bytecodeManifest, engineAbi }, schema, false);
  checkSchema({ ...bytecodeManifest, bytecodeFormat, engineAbi: "" }, schema, false);
  checkSchema({ ...bytecodeManifest, entry: "app.v8bc", bytecodeFormat, engineAbi }, schema, false);
  checkSchema({ ...sourceManifest, bytecodeFormat, engineAbi }, schema, false);
  checkSchema(
    { ...bytecodeManifest, bytecodeFormat, engineAbi, workers: [worker("Compute")] },
    schema,
    false,
  );
  checkSchema(
    { ...sourceManifest, chunks: [{ path: "chunks/lazy.ibc", sourceMap: "chunks/lazy.mjs.map" }] },
    schema,
    false,
  );
  checkSchema(
    { ...bytecodeManifest, bytecodeFormat, engineAbi, quickjsAbi: engineAbi },
    schema,
    false,
  );
  for (const { value, valid } of cases.manifestText) {
    checkSchema(value, props.id, valid);
    checkSchema(value, props.window.properties.title, valid);
    if (valid) {
      const m = await publish({ id: value, window: { title: value } });
      assert.deepEqual([m.id, m.window.title], [value, value]);
    } else {
      await assert.rejects(publish({ id: value }), /zgui.id.*trimmed/, JSON.stringify(value));
      await assert.rejects(
        publish({ window: { title: value } }),
        /zgui.window.title.*trimmed/,
        JSON.stringify(value),
      );
    }
  }
  for (const { value, valid } of cases.workerNames) {
    checkSchema(worker(value), props.workers.items, valid);
    const pub = publish({ workers: { [value]: "src/worker.ts" } });
    if (valid) assert.deepEqual((await pub).workers, [worker(value)]);
    else await assert.rejects(pub, /Invalid compute worker name/, JSON.stringify(value));
  }
  for (const { value, valid } of cases.workerCounts) {
    const names = Array.from({ length: value }, (_, i) => `Worker${String(i).padStart(2, "0")}`);
    checkSchema(names.map(worker), props.workers, valid);
    const pub = publish({ workers: Object.fromEntries(names.map(n => [n, "src/worker.ts"])) });
    if (valid) assert.deepEqual((await pub).workers, names.map(worker));
    else await assert.rejects(pub, /maximum of 32 workers/);
  }
});

test("host paths, filesystem ceilings, system file grants, and descriptor handoff enforce base-only policy", async t => {
  const publish = await publisher(t);
  for (const field of ["imagePrefixes", "unixSockets"]) {
    for (const { value, valid } of cases.hostPaths) {
      checkSchema([value], caps[field], valid);
      const input = { [field]: [value] };
      if (valid) assert.deepEqual((await publish({ capabilities: input })).capabilities, input);
      else await assert.rejects(publish({ capabilities: input }), /contains invalid entries/);
    }
  }
  for (const { value, valid } of cases.directories) {
    const input = { files: { directories: [value] } };
    checkSchema(input, props.capabilities, valid);
    if (valid) assert.deepEqual((await publish({ capabilities: input })).capabilities, input);
    else
      await assert.rejects(
        publish({ capabilities: input }),
        /directories contains invalid entries/,
      );
  }

  // Filesystem ceilings cannot be widened by overlays.
  const baseCeiling = { files: { readOnlyGrants: true, allowBookmarks: false } };
  const wideOverlay = { files: { readOnlyGrants: false, allowBookmarks: true } };
  const sealedCeiling = (await publish({ capabilities: baseCeiling }, { overlay: wideOverlay }))
    .capabilities;
  assert.deepEqual(sealedCeiling, baseCeiling);
  checkSchema(sealedCeiling, props.capabilities);
  assert.equal((await publish({ capabilities: wideOverlay })).capabilities, undefined);
  checkSchema({ files: { readOnlyGrants: "false" } }, props.capabilities, false);
  await assert.rejects(
    publish({ capabilities: { files: { readOnlyGrants: "false" } } }),
    /readOnlyGrants must be a boolean/,
  );

  // System files seal separately from workspace files and reject duplicates/invalid keys.
  const sysBase = {
    files: { directories: [{ path: "$HOME", mode: "read" }] },
    systemFiles: { read: true, directories: [{ path: "$HOME", mode: "read" }] },
  };
  const sysSealed = (
    await publish(
      { capabilities: sysBase },
      {
        extraCapabilities: { systemFiles: { write: true, trash: false } },
        overlay: { systemFiles: { directories: [{ path: "$HOME", mode: "readwrite" }] } },
      },
    )
  ).capabilities;
  checkSchema(sysSealed, props.capabilities);
  assert.deepEqual(sysSealed, {
    files: sysBase.files,
    systemFiles: { read: true, write: true, directories: [{ path: "$HOME", mode: "readwrite" }] },
  });
  for (const systemFiles of [
    { follow: true },
    { trash: "yes" },
    { directories: [{ path: "../", mode: "read" }] },
  ]) {
    checkSchema({ systemFiles }, props.capabilities, false);
    await assert.rejects(publish({ capabilities: { systemFiles } }), /systemFiles/);
  }
  await assert.rejects(
    publish(
      { capabilities: sysBase },
      {
        overlay: {
          systemFiles: {
            directories: [
              { path: "$HOME", mode: "read" },
              { path: "$HOME", mode: "readwrite" },
            ],
          },
        },
      },
    ),
    /duplicate path/,
  );

  // Descriptor handoff is a base-only subset of normal endpoint declarations.
  const handoffBase = {
    unixSockets: ["$XDG_RUNTIME_DIR/peer.sock", "/tmp/plain.sock"],
    namedSockets: ["media", "plain"],
    commands: ["/usr/bin/cat", "echo"],
    descriptorHandoff: {
      unixSockets: ["$XDG_RUNTIME_DIR/peer.sock"],
      namedSockets: ["media"],
      commands: ["/usr/bin/cat"],
    },
  };
  const handoffSealed = (
    await publish({ capabilities: handoffBase }, { extraCapabilities: handoffBase })
  ).capabilities;
  checkSchema(handoffSealed, props.capabilities);
  assert.deepEqual(handoffSealed.descriptorHandoff, handoffBase.descriptorHandoff);
  for (const descriptorHandoff of [
    { unixSockets: ["/tmp//bad"] },
    { commands: ["./relative"] },
    { namedSockets: ["media", "media"] },
    { namedSockets: ["bad name"] },
  ]) {
    checkSchema(descriptorHandoff, caps.descriptorHandoff, false);
    await assert.rejects(
      publish({ capabilities: { ...handoffBase, descriptorHandoff } }),
      /descriptorHandoff/,
    );
  }
  await assert.rejects(
    publish({ capabilities: { ...handoffBase, namedSockets: [] } }),
    /must also be declared/,
  );
  await assert.rejects(
    publish(
      { capabilities: handoffBase },
      { overlay: { namedSockets: ["plain"], descriptorHandoff: { namedSockets: ["plain"] } } },
    ),
    /overlays cannot grant/,
  );
});

test("network policy canonicalizes origins and requires independent opt-ins per origin", async t => {
  const publish = await publisher(t);
  for (const { value, expected, error, schemaRejects } of cases.network) {
    if (error) {
      checkSchema(value, caps.network, !schemaRejects);
      await assert.rejects(
        publish({ capabilities: { network: value } }),
        new RegExp(error),
        JSON.stringify(value),
      );
    } else {
      const { capabilities } = await publish({ capabilities: { network: value } });
      assert.deepEqual(capabilities.network, expected);
      checkSchema(capabilities.network, caps.network);
    }
  }

  const wss = await publish({
    capabilities: {
      network: { origins: ["HTTPS://API.Example.COM:443", "wss://Stream.Example.com:8443"] },
    },
  });
  assert.deepEqual(wss.capabilities.network, {
    origins: ["https://api.example.com", "wss://stream.example.com:8443"],
  });

  const optIn = {
    origins: ["http://127.0.0.1:8080", "ws://127.0.0.1:8080"],
    allowInsecureHttp: true,
    allowPrivateNetworks: true,
  };
  assert.deepEqual(
    (await publish({ capabilities: { network: optIn } })).capabilities.network,
    optIn,
  );

  for (const [label, network, pattern] of [
    ["trailing-slash", { origins: ["https://api.example.com/"] }, /path/i],
    ["insecure-ws", { origins: ["ws://api.example.com"] }, /allowInsecureHttp/i],
    [
      "rule-insecure",
      { originRules: [{ origin: "http://public.example.com" }] },
      /allowInsecureHttp/i,
    ],
    [
      "rule-private",
      { originRules: [{ origin: "https://127.0.0.1:8443" }] },
      /allowPrivateNetworks/i,
    ],
  ]) {
    await assert.rejects(publish({ capabilities: { network } }), pattern, label);
  }
});

test("overlays, singleInstance, namedImagePrefixes, resourceProfile, and full manifest schema agree", async t => {
  assert.ok("resourceProfile" in props && !("resourceProfile" in caps));
  for (const key of ["clipboard", "sqlite", "files", "systemFiles", "network", "singleInstance"])
    assert.ok(key in caps, key);
  assert.ok("originRules" in caps.network.properties);

  const publish = await publisher(t);
  for (const { base, extra, file, expected, error } of cases.overlays) {
    const pub = publish({ capabilities: base }, { extraCapabilities: extra, overlay: file });
    if (error) await assert.rejects(pub, err => err.message.includes(error));
    else {
      const { capabilities } = await pub;
      assert.deepEqual(capabilities, expected);
      checkSchema(capabilities, props.capabilities);
    }
  }

  assert.equal(
    (await publish({ capabilities: { singleInstance: false } })).capabilities,
    undefined,
  );
  assert.deepEqual(
    (
      await publish(
        { capabilities: { singleInstance: true } },
        { overlay: { controlChannel: true } },
      )
    ).capabilities,
    { singleInstance: true, controlChannel: true },
  );
  await assert.rejects(
    publish({ capabilities: { singleInstance: "true" } }),
    /singleInstance must be a boolean/,
  );
  for (const overlay of [
    { extraCapabilities: { singleInstance: true } },
    { overlay: { singleInstance: true } },
  ])
    await assert.rejects(publish({}, overlay), /singleInstance: true may only be declared in base/);

  const baseZgui = {
    id: "dev.test.schema-parity",
    window: {
      title: "Parity",
      width: 640,
      height: 480,
      minWidth: 320,
      minHeight: 240,
      resizable: false,
    },
    capabilities: {
      shellSurfaces: true,
      controlChannel: true,
      singleInstance: true,
      namedImagePrefixes: ["Wallpapers", "thumb-cache_2"],
      clipboard: { read: true },
      sqlite: { databases: ["app_state"] },
      files: { directories: [{ path: "$XDG_DOCUMENTS_DIR/notes", mode: "readwrite" }] },
      systemFiles: { read: true, directories: [{ path: "/", mode: "read" }] },
      network: {
        originRules: [
          { origin: "https://api.example.com" },
          { origin: "http://127.0.0.1:8080", allowInsecureHttp: true, allowPrivateNetworks: true },
        ],
      },
    },
  };
  const manifest = await publish(baseZgui);
  validateAgainstSchema(manifest, schema, schema);
  assert.deepEqual(
    [
      manifest.capabilities?.singleInstance,
      manifest.capabilities?.namedImagePrefixes,
      manifest.resourceProfile,
    ],
    [true, ["Wallpapers", "thumb-cache_2"], undefined],
  );

  const overlay = await publish(baseZgui, {
    extraCapabilities: { namedImagePrefixes: ["icons", "Wallpapers"] },
  });
  assert.deepEqual(overlay.capabilities?.namedImagePrefixes, [
    "Wallpapers",
    "icons",
    "thumb-cache_2",
  ]);
  assert.notEqual(overlay.buildId, manifest.buildId);
  await assert.rejects(
    publish(baseZgui, { extraCapabilities: { namedImagePrefixes: ["overlay", "overlay"] } }),
    /extraCapabilities\.namedImagePrefixes contains duplicates/,
  );
  const emptyPrefixes = await publish({
    ...baseZgui,
    capabilities: { ...baseZgui.capabilities, namedImagePrefixes: [] },
  });
  assert.equal(Object.hasOwn(emptyPrefixes.capabilities, "namedImagePrefixes"), false);

  for (const entries of [["a", "a"], ["2invalid"], ["invalid\n"], ["a".repeat(65)]]) {
    await assert.rejects(
      publish({
        ...baseZgui,
        capabilities: { ...baseZgui.capabilities, namedImagePrefixes: entries },
      }),
      /namedImagePrefixes/,
    );
    assert.throws(
      () => validateAgainstSchema(entries, caps.namedImagePrefixes, schema),
      /expected uniqueItems|failed pattern/,
    );
  }
  assert.throws(
    () =>
      validateAgainstSchema({ namedImagePrefixes: ["Wallpapers"] }, caps.descriptorHandoff, schema),
    /unexpected property namedImagePrefixes/,
  );

  const explicitStandard = await publish({ ...baseZgui, resourceProfile: "standard" });
  assert.deepEqual(
    [explicitStandard.resourceProfile, explicitStandard.buildId],
    [undefined, manifest.buildId],
  );
  const extended = await publish({ ...baseZgui, resourceProfile: "extended" });
  validateAgainstSchema(extended, schema, schema);
  assert.equal(extended.resourceProfile, "extended");
  assert.notEqual(extended.buildId, manifest.buildId);
  await assert.rejects(
    publish({ ...baseZgui, resourceProfile: "turbo" }),
    /zgui\.resourceProfile must be "standard" or "extended"/,
  );

  assert.throws(
    () =>
      validateAgainstSchema(
        {
          ...manifest,
          capabilities: {
            files: { directories: [{ path: "$WAYLAND_DISPLAY/escape", mode: "read" }] },
          },
        },
        schema,
        schema,
      ),
    /failed pattern|did not match anyOf/,
  );
  assert.throws(
    () =>
      validateAgainstSchema(
        {
          ...manifest,
          capabilities: {
            network: { originRules: [{ origin: "https://api.example.com", extraFlag: true }] },
          },
        },
        schema,
        schema,
      ),
    /unexpected property extraFlag/,
  );
});

import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import { pathToFileURL } from "node:url";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode,
  pixelAt,
  readFrame,
  readPng,
  readTree,
  runScenario,
  writeJson,
} from "./harness.mjs";

let temp;
let redPngBuf;
let redPngB64;

const PNG_1X1_B64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const RED_24_PNG = Array.from(
  Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAABgAAAAYCAIAAABvFaqvAAAAIElEQVR4nGP4z8BAFUQdU0YNGjVo1KBRg0YNGjWIIgQABMo93z5bbNQAAAAASUVORK5CYII=",
    "base64",
  ),
);
const svgRect = c =>
  `<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><rect width="24" height="24" fill="${c}"/></svg>`;

const click = (id, testId) => ({
  id,
  op: "pointer.click",
  button: "primary",
  target: { surface: "main", testId },
});
const advance = (id, byMs = 32) => ({ id, op: "clock.advance", byMs });
const cap = (id, captureId = id) => ({ id, op: "capture", captureId, surface: "main" });
const assertText = (id, testId, equals) => ({
  id,
  op: "assert",
  target: { surface: "main", testId },
  check: { property: "text", equals },
});
const assertCall = (service, method, count, errorCode) => ({
  id: `${service}-${method}`.toLowerCase(),
  op: "assert",
  serviceCall: { service, method, count, errorCode },
});
const build = (name, source, opts = {}) =>
  buildFixtureApp(path.join(temp.dir, name), opts.appName ?? name, source, {
    rawSource: true,
    ...opts,
  });

async function runFx({
  name,
  bundle,
  services = {},
  events = [],
  activation,
  runtimeEnvironment,
  steps,
  requiredCapabilities = [],
  allowFailure = false,
  profile,
}) {
  const fixture = path.join(temp.dir, `${name}-fixture.json`);
  await writeJson(fixture, {
    schemaVersion: 1,
    id: name,
    services,
    events,
    ...(activation !== undefined ? { activation } : {}),
    ...(runtimeEnvironment !== undefined ? { runtimeEnvironment } : {}),
  });
  return runScenario({
    projectDir: temp.dir,
    name,
    bundle,
    fixture,
    steps,
    requiredCapabilities,
    allowFailure,
    ...(profile ? { profile } : {}),
  });
}

function assertNodes(tree, expected) {
  for (const [testId, value] of Object.entries(expected)) {
    const text = getNode(tree, testId)?.text ?? "";
    if (value instanceof RegExp) assert.match(text, value, testId);
    else assert.equal(text, value, testId);
  }
}

async function readRecords(out) {
  return JSON.parse(await readFile(path.join(out, "services.json"), "utf8")).records;
}

async function sampleCenter(out, captureId, testId) {
  const { x, y, width, height } = getNode(await readTree(out, captureId), testId).boundsDevice;
  const png = await readPng(path.join(out, `captures/${captureId}.png`));
  return pixelAt(png, Math.floor(x + width / 2), Math.floor(y + height / 2));
}

before(async () => {
  temp = await createTempWorkspace("preview-host-services-");
  redPngBuf = await readFile(new URL("./fixtures/red.png", import.meta.url));
  redPngB64 = redPngBuf.toString("base64");
});

after(async () => {
  await temp?.cleanup();
});

test(
  "external services drive sockets, commands, control replies, resolved templates, and sticky denials",
  { timeout: 60000 },
  async () => {
    const socketPath = "/zgui-preview-only/services.sock";
    const program = "/zgui-preview-only/command";
    const caps = { unixSockets: [socketPath], commands: [program], controlChannel: true };
    const reqCaps = ["services.fixtures", "pixels", "tree.inspect", "assets.native-readiness"];
    const wrap = (body, extra = "") => `
    import { Image, Show, createSignal, onCleanup, renderApp, type NativeNode } from "@hewel/zgui";
    import { connectUnixSocket, spawnCommand, onControlMessage, type ImageHandle } from "@hewel/zgui-services";
    ${extra}
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) { return renderApp(() => { ${body} }, root); }`;

    // 1. Reactive shell: length socket + binary image + buffered/streaming/error commands + control replies.
    const reactiveBundle = await build(
      "ext-reactive",
      wrap(`
      const [state, setState] = createSignal("initial");
      const [src, setSrc] = createSignal<string>();
      const [output, setOutput] = createSignal("waiting");
      const [stream, setStream] = createSignal("");
      const [fault, setFault] = createSignal("waiting");
      let handle: ImageHandle | undefined;
      const socket = connectUnixSocket(${JSON.stringify(socketPath)}, {
        framing: "length",
        onMessage(m) { setState(m); socket.send("ack:" + m); },
        onBinaryImage(next) { handle = next; setSrc(next.src); },
        onClose() { setState(p => p + ":closed"); },
      });
      spawnCommand(${JSON.stringify(program)}, ["a b", "$literal"]).promise.then(r => setOutput([r.status, r.stdout, r.stderr].join("|")));
      spawnCommand(${JSON.stringify(program)}, ["stream"], {
        stream: true,
        onStdout(l) { setStream(p => p + "out:" + l + ";"); },
        onStderr(l) { setStream(p => p + "err:" + l + ";"); },
        onExit(s) { setStream(p => p + "exit:" + s); },
      });
      spawnCommand(${JSON.stringify(program)}, ["fail"]).promise.catch(e => setFault(e.code));
      onControlMessage(args => {
        if (args[0] === "get") return { state: state(), output: output() };
        setState(args.join(":"));
        return "plain reply";
      });
      onCleanup(() => handle?.release());
      return <column>
        <text testId="state">{state()}</text><text testId="output">{output()}</text>
        <text testId="stream">{stream()}</text><text testId="fault">{fault()}</text>
        <Show when={src()} keyed>{url => <Image testId="socket-image" src={url} style={{ width: "24px", height: "24px" }} />}</Show>
      </column>;`),
      {
        appName: "external-reactive-shell",
        assets: { "socket.png": redPngBuf },
        capabilities: caps,
      },
    );
    const { out, result } = await runFx({
      name: "external-services",
      bundle: reactiveBundle,
      requiredCapabilities: reqCaps,
      services: {
        sockets: [
          {
            path: socketPath,
            framing: "length",
            send: ["ack:ready"],
            events: [
              { atMs: 1, kind: "message", text: "ready" },
              { atMs: 2, kind: "image", asset: "assets/socket.png" },
              { atMs: 6, kind: "close" },
            ],
          },
        ],
        commands: [
          {
            program,
            args: ["a b", "$literal"],
            mode: "buffered",
            events: [
              {
                atMs: 3,
                kind: "output",
                status: 7,
                stdout: "direct stdout",
                stderr: "direct stderr",
              },
            ],
          },
          {
            program,
            args: ["stream"],
            mode: "streaming",
            events: [
              { atMs: 2, kind: "stdout", text: "first" },
              { atMs: 2, kind: "stderr", text: "second" },
              { atMs: 3, kind: "exit", status: null },
            ],
          },
          {
            program,
            args: ["fail"],
            mode: "buffered",
            events: [{ atMs: 2, kind: "error", error: { code: "Io", message: "scripted error" } }],
          },
        ],
        control: {},
      },
      events: [
        {
          atMs: 10,
          channel: "control.message",
          value: {
            args: ["get"],
            reply: { text: '{"state":"ready:closed","output":"7|direct stdout|direct stderr"}' },
          },
        },
      ],
      steps: [
        advance("advance", 30),
        assertText("t-state", "state", "ready:closed"),
        assertText("t-output", "output", "7|direct stdout|direct stderr"),
        assertText("t-stream", "stream", "out:first;err:second;exit:null"),
        assertText("t-fault", "fault", "Io"),
        {
          id: "emit",
          op: "service.emit",
          channel: "control.message",
          value: { args: ["visible", "state"], reply: { text: "plain reply" } },
        },
        assertCall("sockets", "connectUnixSocket", 1),
        assertCall("sockets", "send", 1),
        assertCall("commands", "spawnCommand", 3, "Io"),
        assertCall("control", "onControlMessage", 1),
        assertCall("control", "reply", 2),
        advance("render-control-state", 20),
        cap("shell"),
      ],
    });
    assert.equal(result.teardown.clean, true);
    assert.equal(getNode(await readTree(out, "shell"), "state").text, "visible:state");
    assert.deepEqual(await sampleCenter(out, "shell", "socket-image"), [255, 0, 0, 255]);
    const records = await readRecords(out);
    assert.ok(
      records.some(({ kind, detail }) => kind === "arguments" && detail.message === "ack:ready"),
    );
    assert.ok(
      records.some(({ kind, detail }) => kind === "response" && detail.text === "plain reply"),
    );

    // 2. Caught capability denial and send mismatch remain sticky E_FIXTURE_CONTRACT failures.
    const mismatchSrc = wrap(
      `try { connectUnixSocket(${JSON.stringify(socketPath)}, { framing: "line", onMessage() {} }).send("different"); } catch {} return <text>caught</text>;`,
    );
    const scripts = {
      sockets: [{ path: socketPath, framing: "line", send: ["expected"], events: [] }],
    };
    for (const [name, grants] of [
      ["ext-manifest-denial", {}],
      ["ext-send-mismatch", caps],
    ]) {
      const { result: failRes } = await runFx({
        name,
        bundle: await build(name, mismatchSrc, { capabilities: grants }),
        services: scripts,
        requiredCapabilities: reqCaps,
        allowFailure: true,
        steps: [cap("shell")],
      });
      assert.equal(failRes.firstError?.code, "E_FIXTURE_CONTRACT", name);
      assert.equal(failRes.captureCount, 0, name);
    }

    // 3. Resolved templates, namedSockets snapshot immutability, and undeclared endpoint denial.
    const hostSock = "/zgui-preview-only/runtime/z-shell/host-wayland-2.sock";
    const niriSock = "/zgui-preview-only/compositor.sock";
    const runtimeEnvironment = {
      xdgRuntimeDir: "/zgui-preview-only/runtime",
      waylandDisplay: "wayland-2",
      homeDir: "/zgui-preview-only/home",
      namedSockets: { niri: niriSock, ambient: "/not-authorized.sock" },
    };
    const portableGrants = {
      unixSockets: ["$XDG_RUNTIME_DIR/z-shell/host-${WAYLAND_DISPLAY}.sock"],
      imagePrefixes: ["$XDG_DATA_HOME/icons"],
      namedSockets: ["niri", "optional", "constructor"],
    };
    const capImports = `import { getAuthorizedEndpoint, getResolvedCapabilities } from "@hewel/zgui-services"; const snapshot = getResolvedCapabilities();`;
    const portableBundle = await build(
      "portable-sockets",
      wrap(
        `
      const named = getAuthorizedEndpoint("niri");
      const literal = snapshot.unixSockets[0];
      if (!named || !literal || getAuthorizedEndpoint("optional") !== null || getAuthorizedEndpoint("constructor") !== null
        || Object.keys(snapshot.namedSockets).join(",") !== "constructor,niri,optional"
        || snapshot.imagePrefixes[0] !== "/zgui-preview-only/home/.local/share/icons") throw new Error("unexpected resolved capabilities");
      Object.assign(snapshot.namedSockets, { niri: "/tampered.sock" });
      Object.assign(snapshot.unixSockets, { 0: "/tampered.sock" });
      const fresh = getResolvedCapabilities();
      if (fresh.namedSockets.niri !== named || fresh.unixSockets[0] !== literal) throw new Error("snapshot mutation");
      const [status, setStatus] = createSignal("");
      for (const p of [literal, named]) connectUnixSocket(p, { framing: "line", onMessage(m) { setStatus(s => s + m); } });
      return <text testId="status">{status()}</text>;`,
        capImports,
      ),
      { capabilities: portableGrants },
    );
    await runFx({
      name: "resolved-sockets",
      bundle: portableBundle,
      runtimeEnvironment,
      requiredCapabilities: reqCaps,
      services: {
        sockets: [
          [hostSock, "host"],
          [niriSock, "niri"],
        ].map(([p, text]) => ({
          path: p,
          framing: "line",
          send: [],
          events: [{ atMs: 0, kind: "message", text }],
        })),
      },
      steps: [
        assertText("t-status", "status", "hostniri"),
        assertCall("sockets", "connectUnixSocket", 2),
        cap("shell"),
      ],
    });
    const undeclaredBundle = await build(
      "undeclared-endpoint",
      wrap(
        `try { getAuthorizedEndpoint("ambient"); throw new Error("exposed"); } catch (e) { if (!(e instanceof Error) || !("code" in e) || e.code !== "E_CAPABILITY") throw e; } return <text>caught</text>;`,
        capImports,
      ),
      { capabilities: portableGrants },
    );
    const { result: unRes } = await runFx({
      name: "undeclared-endpoint",
      bundle: undeclaredBundle,
      runtimeEnvironment,
      requiredCapabilities: reqCaps,
      allowFailure: true,
      steps: [cap("shell")],
    });
    assert.equal(unRes.firstError?.code, "E_CAPABILITY");
    assert.equal(unRes.captureCount, 0);
  },
);

test(
  "capability images, caller-supplied bytes, and negative E_ASSET_FAILED checks",
  { timeout: 60000 },
  async () => {
    const imgCaps = ["pixels", "assets.native-readiness"];
    const blobAsset = "assets/input.svg";
    const prefix = path.join(temp.dir, "external-imgs");
    const diskPath = path.join(prefix, "disk image.svg");
    await mkdir(prefix);
    await writeFile(diskPath, svgRect("#ff0000"));
    const diskUrl = pathToFileURL(diskPath).href;
    const assets = {
      "input.svg": svgRect("#ff0000"),
      "fixture-file.svg": svgRect("#00ff00"),
      "fixture-blob.svg": svgRect("#0000ff"),
    };
    const imgSrc = ({ file, blob = false }) => `
    import { Image, renderApp, type NativeNode } from "@hewel/zgui";
    import { loadImageAsset } from "@hewel/zgui-services";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      return renderApp(() => {
        const style = { width: "24px", height: "24px" };
        ${blob ? `const src = loadImageAsset(${JSON.stringify(blobAsset)}).src;` : ""}
        return <column>${file ? `<Image testId="file" src={${JSON.stringify(file)}} style={style} />` : ""}${blob ? `<Image testId="blob" src={src} style={style} />` : ""}</column>;
      }, root);
    }`;
    const runImg = (name, bundle, images, allowFailure = false, runtimeEnvironment) =>
      runFx({
        name,
        bundle,
        services: images !== undefined ? { images } : {},
        runtimeEnvironment,
        requiredCapabilities: imgCaps,
        allowFailure,
        steps: [cap("image")],
      });

    // 1. Deterministic file & blob bytes, missing fixtures, and denied authority.
    const dynBundle = await build("dynamic-images", imgSrc({ file: diskUrl, blob: true }), {
      assets,
      capabilities: { imagePrefixes: [prefix] },
    });
    const images = {
      files: { [diskUrl]: "assets/fixture-file.svg" },
      blobs: { [blobAsset]: "assets/fixture-blob.svg" },
    };
    const { out: dynOut } = await runImg("fixture-images", dynBundle, images);
    assert.deepEqual(await sampleCenter(dynOut, "image", "file"), [0, 255, 0, 255]);
    assert.deepEqual(await sampleCenter(dynOut, "image", "blob"), [0, 0, 255, 255]);
    assert.equal(
      (await runImg("missing-file-fixture", dynBundle, { blobs: images.blobs }, true)).result
        .firstError?.code,
      "E_ASSET_FAILED",
    );
    assert.equal(
      (await runImg("missing-blob-fixture", dynBundle, { files: images.files }, true)).result
        .firstError?.code,
      "E_FIXTURE_CONTRACT",
    );
    const noAuth = await build("no-image-authority", imgSrc({ file: diskUrl }), { assets });
    assert.equal(
      (await runImg("denied-file", noAuth, { files: images.files }, true)).result.firstError?.code,
      "E_ASSET_FAILED",
    );

    // 2. Resolved runtime template prefix & missing XDG_RUNTIME_DIR.
    const rtUrl = "file:///zgui-preview-only/runtime/z-shell/media/sample.svg";
    const rtBundle = await build("portable-images", imgSrc({ file: rtUrl }), {
      assets,
      capabilities: { imagePrefixes: ["$XDG_RUNTIME_DIR/z-shell/media"] },
    });
    const rtImgs = { files: { [rtUrl]: "assets/fixture-file.svg" } };
    const { out: rtOut } = await runImg("resolved-image", rtBundle, rtImgs, false, {
      xdgRuntimeDir: "/zgui-preview-only/runtime",
    });
    assert.deepEqual(await sampleCenter(rtOut, "image", "file"), [0, 255, 0, 255]);
    const { result: missingRt } = await runImg("missing-runtime-root", rtBundle, rtImgs, true);
    assert.equal(missingRt.firstError?.code, "E_CAPABILITY");
    assert.match(missingRt.firstError?.message, /XDG_RUNTIME_DIR/);

    // 3. Bound vs unbound named image prefix.
    const artDir = "/zgui-preview-only/named/artwork";
    const artFile = `file://${artDir}/sample.svg`;
    const namedBundle = await build(
      "named-images",
      `import { renderApp, type NativeNode } from "@hewel/zgui"; import { getAuthorizedImagePrefix } from "@hewel/zgui-services"; export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       const bound = getAuthorizedImagePrefix("artwork");
       const src = bound === null ? ${JSON.stringify(artFile)} : \`file://\${bound}/sample.svg\`;
       return renderApp(() => <image testId="file" src={src} style={{ width: "24px", height: "24px" }} />, root);
     }`,
      { assets, capabilities: { namedImagePrefixes: ["artwork"] } },
    );
    const artImgs = { files: { [artFile]: "assets/fixture-file.svg" } };
    const { out: artOut } = await runImg("named-image", namedBundle, artImgs, false, {
      namedImagePrefixes: { artwork: artDir },
    });
    assert.deepEqual(await sampleCenter(artOut, "image", "file"), [0, 255, 0, 255]);
    assert.equal(
      (
        await runImg("unbound-image", namedBundle, artImgs, true, {
          namedImagePrefixes: { undeclared: artDir },
        })
      ).result.firstError?.code,
      "E_ASSET_FAILED",
    );

    // 4. Caller-supplied PNG + SVG bytes with validation and buffer mutation isolation.
    const bytesBundle = await build(
      "scoped-bytes",
      `import { Image, renderApp, type NativeNode } from "@hewel/zgui"; import { loadImageBytes, registerImageBytes } from "@hewel/zgui-services"; export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         for (const [b, E] of [[[1], TypeError], [new Uint8Array(), RangeError], [new Uint8Array(8 * 1024 * 1024 + 1), RangeError]] as const) {
           try { registerImageBytes(b as Uint8Array); throw new Error("unexpected"); } catch (e) { if (!(e instanceof E)) throw e; }
         }
         const payload = new Uint8Array(${RED_24_PNG.length + 2});
         payload.set(${JSON.stringify(RED_24_PNG)}, 1);
         const png = loadImageBytes(payload.subarray(1, -1));
         payload.fill(0);
         const svg = loadImageBytes(Uint8Array.from(Array.from(${JSON.stringify(svgRect("#0000ff"))}, c => c.charCodeAt(0))));
         if (!png.src.startsWith("zgui-blob://") || !svg.src.startsWith("zgui-blob://") || png.src === svg.src) throw new Error("bad handles");
         const style = { width: "24px", height: "24px" };
         return <column><Image testId="png" src={png.src} style={style} /><Image testId="svg" src={svg.src} style={style} /></column>;
       }, root);
     }`,
    );
    const { out: bOut, result: bRes } = await runImg("scoped-bytes", bytesBundle, undefined);
    assert.equal(bRes.captureCount, 1);
    assert.deepEqual(await sampleCenter(bOut, "image", "png"), [255, 0, 0, 255]);
    assert.deepEqual(await sampleCenter(bOut, "image", "svg"), [0, 0, 255, 255]);

    // 5. Negative E_ASSET_FAILED: visible invalid bytes and hidden undeclared asset.
    for (const [name, jsx, extraAssets, msgPattern] of [
      [
        "bad-raster",
        `<Image src="assets/bad.png" style={{ width: "64px", height: "16px" }} />`,
        { "bad.png": "not a raster image" },
        null,
      ],
      [
        "hidden-missing",
        `<Image src="assets/missing.png" style={{ display: "none", width: "64px", height: "16px" }} />`,
        {},
        /declared package asset/,
      ],
    ]) {
      const b = await build(
        name,
        `import { Image, renderApp, type NativeNode } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount(root: NativeNode) { return renderApp(() => ${jsx}, root); }`,
        { assets: extraAssets },
      );
      const { result } = await runScenario({
        projectDir: temp.dir,
        name,
        bundle: b,
        requiredCapabilities: imgCaps,
        allowFailure: true,
        steps: [cap("image")],
      });
      assert.equal(result.exitCode, 6, name);
      assert.equal(result.firstError?.code, "E_ASSET_FAILED", name);
      if (msgPattern) assert.match(result.firstError?.message ?? "", msgPattern, name);
      assert.equal(result.captureCount, 0, name);
    }
  },
);

test("frame streams fit and clip real pixels, survive resize, and retire on surface recreation", async () => {
  const endpoint = "/zgui-preview-only/frames.sock";
  const frameEv = (atMs, frameId, pixelFormat, width, height, pattern) => ({
    kind: "frame",
    atMs,
    streamId: 1,
    frameId,
    width,
    height,
    pixelFormat,
    pattern,
  });
  const bundle = await build(
    "frame-stream",
    `import { Image, createSignal, renderApp, type NativeNode, type FrameStreamHandle } from "@hewel/zgui";
     import { connectUnixSocket } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [stream, setStream] = createSignal<FrameStreamHandle>();
         connectUnixSocket(${JSON.stringify(endpoint)}, {
           framing: "length", acceptFrameStreams: true,
           onMessage(m) { if (m === "release") stream()?.release(); },
           onFrameStream(n) { if (n.kind !== "frame-stream" || n.streamId !== 1 || n.width <= 0 || n.height <= 0) throw new Error("bad stream"); setStream(n); },
         });
         return <column style={{ backgroundColor: "black" }}>
           <Image src={stream()?.src} testId="video" style={{ width: "80px", height: "80px", objectFit: "contain", borderRadius: "24px" }} />
           <image src={stream()?.src} testId="intrinsic" style={{ width: "80px", alignSelf: "start" }} />
           <box style={{ width: "40px", height: "80px", overflow: "hidden" }}>
             <Image src={stream()?.src} testId="cover" style={{ width: "80px", height: "80px", objectFit: "cover", objectPosition: "left center", clipPath: "polygon(0% 0%, 100% 0%, 0% 100%)" }} />
           </box>
         </column>;
       }, root);
     }`,
    { capabilities: { unixSockets: [endpoint] } },
  );
  const sock = { path: endpoint, framing: "length", send: [] };
  const { out, result } = await runFx({
    name: "frame-stream",
    bundle,
    requiredCapabilities: ["pixels", "services.fixtures", "surface.recreate"],
    services: {
      sockets: [
        {
          ...sock,
          events: [
            frameEv(1, 1, "rgba8", 16, 8, {
              quadrants: ["#ff0000", "#ffff00", "#ff0000", "#ffff00"],
            }),
            frameEv(201, 3, "rgba8", 8, 8, { solid: "#00ff00" }),
            { atMs: 301, kind: "message", text: "release" },
            frameEv(401, 4, "rgba8", 8, 8, { solid: "#00ff00" }),
          ],
        },
        { ...sock, events: [] },
      ],
    },
    steps: [
      advance("red-time", 50),
      cap("red"),
      {
        id: "blue-submit",
        op: "service.emit",
        channel: "frame-stream",
        value: {
          streamId: 1,
          frameId: 2,
          width: 16,
          height: 8,
          pixelFormat: "nv12",
          pattern: { solid: "#0000ff" },
        },
      },
      advance("blue-time", 100),
      cap("blue"),
      advance("green-time", 100),
      cap("green"),
      advance("release-time", 100),
      cap("released"),
      advance("last-time", 100),
      cap("last"),
      { id: "recreate", op: "surface.recreate", surface: "main" },
      cap("recreated"),
    ],
  });
  for (const [id, rgba, letterbox] of [
    ["red", [255, 0, 0, 255], true],
    ["blue", [0, 0, 255, 255], true],
    ["green", [0, 255, 0, 255], false],
    ["last", [0, 255, 0, 255], false],
    ["released", [0, 0, 0, 255], true],
    ["recreated", [0, 0, 0, 255], true],
  ]) {
    const [tree, png] = await Promise.all([
      readTree(out, id),
      readPng(path.join(out, "captures", `${id}.png`)),
    ]);
    const { x, y, width, height } = getNode(tree, "video").boundsDevice;
    const sample = (u, v) => pixelAt(png, Math.floor(x + width * u), Math.floor(y + height * v));
    assert.deepEqual(sample(0.25, 0.5), rgba, id);
    assert.deepEqual(sample(0.02, 0.02), [0, 0, 0, 255], id);
    assert.deepEqual(sample(0.5, 0.1), letterbox ? [0, 0, 0, 255] : rgba, id);
    if (["red", "blue", "green"].includes(id)) {
      const i = getNode(tree, "intrinsic").boundsDevice;
      assert.equal(i.width / i.height, id === "green" ? 1 : 2, id);
    }
    if (id === "red") {
      const c = getNode(tree, "cover").boundsDevice;
      const at = (u, v) =>
        pixelAt(png, Math.floor(c.x + c.width * u), Math.floor(c.y + c.height * v));
      assert.deepEqual(
        [at(0.1, 0.1), at(0.4, 0.8), at(0.8, 0.5)],
        [
          [255, 0, 0, 255],
          [0, 0, 0, 255],
          [0, 0, 0, 255],
        ],
      );
    }
  }
  const [first, unchanged, resized] = await Promise.all(
    ["red", "blue", "green"].map(id => readFrame(out, id)),
  );
  assert.equal(unchanged.stylePasses, first.stylePasses);
  assert.equal(unchanged.relayouts, first.relayouts);
  assert.ok(resized.relayouts > unchanged.relayouts);
  assert.deepEqual(
    [
      result.teardown.clean,
      result.teardown.resources.frameStreams,
      result.teardown.resources.importedFrameFds,
    ],
    [true, 0, 0],
  );
});

test(
  "clipboard enforces gesture gating, secret writes, and ImageHandle/PNG byte roundtrips",
  { timeout: 60000 },
  async () => {
    const gestureBundle = await build(
      "clip-gesture",
      `import { Button, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
     import { clipboardReadText, readClipboardImage, readClipboardText, writeClipboardText } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     const ec = (e: unknown) => (e instanceof Error && "code" in e ? String(e.code) : "UNKNOWN");
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [bgText, setBgText] = createSignal("PENDING");
         const [bgImg, setBgImg] = createSignal("PENDING");
         const [gestureText, setGestureText] = createSignal("NONE");
         const [writeStatus, setWriteStatus] = createSignal("IDLE");
         try { readClipboardText().cancel(); setBgText("ALLOW"); } catch (e) { setBgText(\`DENIED:\${ec(e)}\`); }
         try { readClipboardImage().cancel(); setBgImg("ALLOW"); } catch (e) { setBgImg(\`DENIED:\${ec(e)}\`); }
         return <column style="width: 100%; height: 100%; padding: 12px; gap: 8px">
           <text testId="bg-text">{bgText()}</text><text testId="bg-img">{bgImg()}</text>
           <text testId="gesture-text">{gestureText()}</text><text testId="write-status">{writeStatus()}</text>
           <row style="gap: 8px">
             <Button testId="btn-read" onClick={() => { void clipboardReadText().then(v => setGestureText(v ?? "NULL")); }}>Read</Button>
             <Button testId="btn-write-secret" onClick={() => { void writeClipboardText("top-secret-token", { secret: true }).promise.then(() => setWriteStatus("WROTE_SECRET")); }}>Write</Button>
           </row>
         </column>;
       }, root);
     }`,
    );
    const { out: gOut, result: gRes } = await runFx({
      name: "clipboard-gesture",
      bundle: gestureBundle,
      services: { clipboard: { text: "seeded-hello" } },
      steps: [
        advance("s0"),
        cap("initial"),
        click("c1", "btn-read"),
        advance("s1"),
        cap("after-gesture-read"),
        click("c2", "btn-write-secret"),
        advance("s2"),
        click("c3", "btn-read"),
        advance("s3"),
        cap("after-secret-write"),
      ],
    });
    assertNodes(await readTree(gOut, "initial"), {
      "bg-text": "DENIED:E_CAPABILITY",
      "bg-img": "DENIED:E_CAPABILITY",
    });
    assertNodes(await readTree(gOut, "after-gesture-read"), { "gesture-text": "seeded-hello" });
    assertNodes(await readTree(gOut, "after-secret-write"), {
      "write-status": "WROTE_SECRET",
      "gesture-text": "top-secret-token",
    });
    const gClip = (await readRecords(gOut)).find(r => r.kind === "clipboard");
    assert.deepEqual(
      [
        gClip?.detail.format,
        gClip?.detail.text,
        gClip?.detail.excludeFromHistory,
        gRes.teardown.clean,
      ],
      ["text", "top-secret-token", true, true],
    );

    const pngBytes = Array.from(Buffer.from(PNG_1X1_B64, "base64"));
    const imgBundle = await build(
      "clip-image",
      `import { Button, Show, createSignal, onCleanup, renderApp, type NativeNode } from "@hewel/zgui";
     import { clipboardReadImage, readClipboardImage, writeClipboardImage, type ImageHandle } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     const PNG_BYTES = new Uint8Array(${JSON.stringify(pngBytes)});
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [imgSrc, setImgSrc] = createSignal<string | null>(null);
         const [status, setStatus] = createSignal("LOADING");
         let secondHandle: ImageHandle | null = null;
         onCleanup(() => { secondHandle?.release(); secondHandle = null; });
         void clipboardReadImage().then(async h => { if (!h) { setStatus("EMPTY"); return; } setImgSrc(h.src); await writeClipboardImage(h, { secret: true }).promise; setStatus("REWRITTEN_HANDLE"); });
         return <column style="width: 100%; height: 100%; padding: 12px; gap: 8px">
           <text testId="img-status">{status()}</text><text testId="img-src">{imgSrc() ?? "NONE"}</text>
           <Show when={imgSrc()}>{src => <image testId="clip-preview" src={src()} style="width: 32px; height: 32px" />}</Show>
           <Button testId="btn-roundtrip-bytes" onClick={() => { void writeClipboardImage(PNG_BYTES, { secret: false }).promise.then(async () => { const next = await readClipboardImage().promise; secondHandle?.release(); secondHandle = next; setStatus(next?.src.startsWith("zgui-blob://") ? "ROUNDTRIP_OK" : "BAD"); }); }}>Roundtrip</Button>
         </column>;
       }, root);
     }`,
      { capabilities: { clipboard: { read: true } } },
    );
    const { out: iOut, result: iRes } = await runFx({
      name: "clipboard-image",
      bundle: imgBundle,
      services: { clipboard: { imageBase64: PNG_1X1_B64 } },
      steps: [
        advance("s0"),
        cap("initial"),
        click("rt", "btn-roundtrip-bytes"),
        advance("s1"),
        cap("after-roundtrip"),
      ],
    });
    assertNodes(await readTree(iOut, "initial"), {
      "img-status": "REWRITTEN_HANDLE",
      "img-src": /^zgui-blob:\/\//,
    });
    assertNodes(await readTree(iOut, "after-roundtrip"), { "img-status": "ROUNDTRIP_OK" });
    const iClip = (await readRecords(iOut)).find(r => r.kind === "clipboard");
    assert.deepEqual(
      [
        iClip?.detail.format,
        iClip?.detail.mediaType,
        iClip?.detail.byteLength,
        iClip?.detail.excludeFromHistory,
        iRes.teardown.clean,
      ],
      ["image", "image/png", pngBytes.length, false, true],
    );
  },
);

test(
  "local files allowlist, symlink/traversal rejection, dialogs, watchers, bookmarks, and grants ceiling",
  { timeout: 60000 },
  async () => {
    const filesBundle = await build(
      "files-preview",
      `import { Button, createSignal, onCleanup, renderApp, type NativeNode } from "@hewel/zgui";
     import { listBookmarks, openAuthorizedDirectory, openDirectoryDialog, openFileDialog, persistHandle, restoreBookmark, revokeBookmark, saveFileDialog, watchDirectory, type DirHandle, type FileHandle } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     const ec = (e: unknown) => (e instanceof Error && "code" in e ? String(e.code) : "ERR");
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [dialogBg, setDialogBg] = createSignal("PENDING");
         const [unauthDir, setUnauthDir] = createSignal("PENDING");
         const [escapeStatus, setEscapeStatus] = createSignal("PENDING");
         const [dialogStatus, setDialogStatus] = createSignal("PENDING");
         const [bookmarkStatus, setBookmarkStatus] = createSignal("PENDING");
         const [watchLog, setWatchLog] = createSignal("NONE");
         const handles: (FileHandle | DirHandle)[] = [];
         onCleanup(() => { for (const h of handles) h.close(); });
         try { openFileDialog().cancel(); setDialogBg("ALLOW"); } catch (e) { setDialogBg(\`DENIED:\${ec(e)}\`); }
         try { openAuthorizedDirectory("/etc").close(); setUnauthDir("ALLOW"); } catch (e) { setUnauthDir(\`DENIED:\${ec(e)}\`); }
         const notesDir = openAuthorizedDirectory("$XDG_DOCUMENTS_DIR/notes");
         watchDirectory(notesDir, { recursive: true, debounceMs: 50 }, evs => { const s = evs.map(e => \`\${e.kind}:\${e.path}\`).join(","); setWatchLog(p => (p === "NONE" ? s : \`\${p}|\${s}\`)); });
         void (async () => {
           const initial = await notesDir.readText("welcome.md").promise;
           await notesDir.mkdir("sub", { recursive: true }).promise;
           await notesDir.writeText("sub/draft.md", "hello-draft").promise;
           await notesDir.rename("sub/draft.md", "sub/final.md").promise;
           const finalText = await notesDir.readText("sub/final.md").promise;
           const entries = await notesDir.readDir().promise;
           let sym = "NONE"; try { await notesDir.readText("escape-link").promise; } catch (e) { sym = ec(e); }
           let trav = "NONE"; try { await notesDir.readText("../secret.txt").promise; } catch (e) { trav = ec(e); }
           setEscapeStatus(\`init=\${initial},final=\${finalText},entries=\${entries.map(e => e.name).join(",")},sym=\${sym},trav=\${trav}\`);
         })();
         return <column style="width: 100%; height: 100%; padding: 12px; gap: 6px">
           <text testId="dialog-bg">{dialogBg()}</text><text testId="unauth-dir">{unauthDir()}</text>
           <text testId="escape-status">{escapeStatus()}</text><text testId="dialog-status">{dialogStatus()}</text>
           <text testId="bookmark-status">{bookmarkStatus()}</text><text testId="watch-log">{watchLog()}</text>
           <Button testId="btn-dialogs" onClick={() => {
             const [o, s, d] = [openFileDialog({ title: "Open Note" }), saveFileDialog({ suggestedName: "saved.md" }), openDirectoryDialog({ title: "Open Workspace" })];
             void (async () => {
               const [file, saved, dir] = await Promise.all([o.promise, s.promise, d.promise]);
               for (const h of [file, saved, dir]) if (h) handles.push(h);
               const openedText = file ? await file.readText().promise : "NULL";
               if (saved) await saved.writeText("saved-payload").promise;
               const savedBack = saved ? await saved.readText().promise : "NULL";
               const dirEntries = dir ? await dir.readDir().promise : [];
               setDialogStatus(\`open=\${openedText},save=\${savedBack},dir=\${dirEntries.map(e => e.name).join(",")}\`);
               if (dir) {
                 const token = await persistHandle(dir).promise;
                 const beforeList = await listBookmarks().promise;
                 const restored = await restoreBookmark(token).promise;
                 handles.push(restored);
                 const restoredEntries = restored.kind === "dir" ? await restored.readDir().promise : [];
                 const revoked = await revokeBookmark(token).promise;
                 const afterList = await listBookmarks().promise;
                 setBookmarkStatus(\`tok=\${token.length > 0},before=\${beforeList.length},restored=\${restoredEntries.length},rev=\${revoked},after=\${afterList.length}\`);
               }
             })();
           }}>Run</Button>
         </column>;
       }, root);
     }`,
      {
        capabilities: {
          files: { directories: [{ path: "$XDG_DOCUMENTS_DIR/notes", mode: "readwrite" }] },
        },
      },
    );
    const { out, result } = await runFx({
      name: "files-preview",
      bundle: filesBundle,
      runtimeEnvironment: { homeDir: "/home/preview", xdgDocumentsDir: "/home/preview/Documents" },
      services: {
        files: {
          dirs: ["/home/preview/Documents/notes", "/home/preview/workspace"],
          files: {
            "/home/preview/Documents/notes/welcome.md": "hello-welcome",
            "/home/preview/Documents/secret.txt": "outside-secret",
            "/home/preview/workspace/readme.md": "workspace-readme",
            "/home/preview/workspace/picked.md": "picked-content",
          },
          symlinks: {
            "/home/preview/Documents/notes/escape-link": "/home/preview/Documents/secret.txt",
          },
          dialogs: [
            { action: "openFile", path: "/home/preview/workspace/picked.md" },
            { action: "saveFile", path: "/home/preview/workspace/saved.md" },
            { action: "openDirectory", path: "/home/preview/workspace" },
          ],
        },
      },
      steps: [advance("s0"), click("dialogs", "btn-dialogs"), advance("s1"), cap("done")],
    });
    assertNodes(await readTree(out, "done"), {
      "dialog-bg": "DENIED:E_CAPABILITY",
      "unauth-dir": "DENIED:E_CAPABILITY",
      "escape-status":
        "init=hello-welcome,final=hello-draft,entries=sub,welcome.md,sym=E_PATH_ESCAPE,trav=InvalidPath",
      "dialog-status": "open=picked-content,save=saved-payload,dir=picked.md,readme.md,saved.md",
      "bookmark-status": "tok=true,before=1,restored=3,rev=true,after=0",
      "watch-log": /create:sub.*rename:sub\/final\.md|rename:sub\/final\.md.*create:sub/,
    });
    assert.equal(result.teardown.clean, true);

    // Grants & legacy bookmarks ceiling under readOnlyGrants.
    const grantsBundle = await build(
      "wave4b-grants",
      `import { renderApp, type NativeNode } from "@hewel/zgui"; import { Button } from "@hewel/zgui/components"; import { createSignal } from "solid-js";
     import { clearGrants, listGrants, listBookmarks, openAuthorizedDirectory, persistHandle, restoreBookmark, revokeGrant, revokeBookmark } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       const [status, setStatus] = createSignal("Ready");
       async function run() {
         const dir = openAuthorizedDirectory("/work");
         const token = await persistHandle(dir).promise.finally(() => dir.close());
         const grants = await listGrants().promise;
         const legacy = await listBookmarks().promise;
         const restore = async (t: string) => { try { const h = await restoreBookmark(t).promise; const k = h.kind; h.close(); return k; } catch (e) { return (e as { code: string }).code; } };
         const workspace = await restore(token);
         const write = await restore("old-write");
         const system = await restore("system");
         const legacySystem = await revokeBookmark("system").promise;
         const removed = await revokeGrant(token).promise;
         const revoked = await restore(token);
         const remaining = await listGrants().promise;
         const cleared = await clearGrants().promise;
         const empty = await listGrants().promise;
         setStatus([grants.map(g => g.kind).join(","), legacy.map(g => g.kind).join(","), workspace, write, system, legacySystem, removed, revoked, remaining.map(g => g.token).join(","), cleared, empty.length].join("|"));
       }
       return renderApp(() => <column><Button testId="run" onClick={() => void run().catch(e => setStatus(String(e)))}>Run</Button><text testId="status">{status()}</text></column>, root);
     }`,
      {
        capabilities: {
          files: { directories: [{ path: "/work", mode: "read" }], readOnlyGrants: true },
        },
      },
    );
    const { out: gOut } = await runFx({
      name: "wave4b-grants",
      bundle: grantsBundle,
      profile: functionalProfile,
      services: {
        files: {
          dirs: ["/work", "/old", "/system"],
          bookmarks: [{ token: "old-write", kind: "dir", path: "/old", mode: "readwrite" }],
          grants: [
            {
              token: "system",
              kind: "system-dir",
              path: "/system",
              mode: "read",
              label: "System",
              createdMs: 42,
            },
          ],
        },
      },
      steps: [
        click("go", "run"),
        advance("settled"),
        assertCall("files", "listGrants", 3),
        assertCall("files", "clearGrants", 1),
        assertCall("files", "revokeGrant", 1),
        assertCall("files", "restoreBookmark", 4, "E_CAPABILITY"),
        cap("done"),
      ],
    });
    assertNodes(await readTree(gOut, "done"), {
      status:
        "workspace-dir,system-dir,workspace-dir|dir,dir|dir|E_CAPABILITY|E_CAPABILITY|false|true|NotFound|old-write,system|2|0",
    });
  },
);

test(
  "system files confinement, jobs/conflicts, DnD, sub-capability ceilings, and unavailable Trash",
  { timeout: 60000 },
  async () => {
    const work = "/home/preview/work";
    const sysPng =
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
    const sysBundle = await build(
      "system-files",
      `import { Button, Image, Show, createSignal, onCleanup, renderApp, type NativeNode, type DragHandle, type NativeDropEvent } from "@hewel/zgui";
     import { openAuthorizedDirectory, openSystemDirectory, startFileJob, listTrash, listVolumes, loadCachedThumbnail, openExternal, persistSystemGrant, restoreSystemGrant, listGrants, openDroppedSystemDirectory, openSystemDirectoryDialog, startOutboundSystemDrag, watchVolumes, type ImageHandle, type FileConflictResolution } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     const code = (e: unknown) => (e as { code?: string })?.code ?? String(e);
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [status, setStatus] = createSignal("idle");
         const [thumbnail, setThumbnail] = createSignal<ImageHandle | null>(null);
         const [watch, setWatch] = createSignal("waiting");
         const [drop, setDrop] = createSignal("idle");
         const [drag, setDrag] = createSignal("idle");
         let image: ImageHandle | null = null; let dragNode: NativeNode | undefined; let activeDrag: DragHandle | undefined;
         const dir = openSystemDirectory("$HOME/work"); const disk = openSystemDirectory("/media/disk"); const workspace = openAuthorizedDirectory("$HOME/work");
         onCleanup(() => image?.release());
         const ref = (relativePath: string) => ({ dir, relativePath });
         watchVolumes(v => setWatch(v[0]?.mountPoint ?? "none"));
         const denied = (op: () => unknown) => { try { op(); } catch (e) { return code(e) === "E_CAPABILITY"; } return false; };
         const rej = async (op: () => { promise: Promise<unknown> }) => { try { await op().promise; } catch (e) { return code(e); } return "ok"; };
         const chk = (c: unknown, l: string) => { if (!c) throw Error(l); };
         async function run(ext: ReturnType<typeof openExternal>, d1: ReturnType<typeof openSystemDirectoryDialog>, d2: ReturnType<typeof openSystemDirectoryDialog>) {
           try {
             await ext.promise;
             chk(denied(() => openSystemDirectory("/not-granted")), "ungranted");
             chk(denied(() => openExternal({ url: "https://example.com/", activationToken: "forged" })), "forged");
             chk(denied(() => openDroppedSystemDirectory(workspace)), "workspace drop");
             const picked = await d1.promise; chk(picked?.mode === "read" && picked.name === "disk", "d1");
             const p2 = await d2.promise; chk(p2?.name === "work", "d2"); p2?.close();
             chk(denied(() => persistSystemGrant(disk)), "static grant");
             const token = await persistSystemGrant(picked!).promise; picked?.close();
             chk(await rej(() => workspace.stat("external/photo.png")) === "E_PATH_ESCAPE", "workspace esc");
             const [broken, link] = await Promise.all([dir.lstat("broken").promise, dir.lstat("external").promise]);
             chk(broken.kind === "symlink" && broken.symlinkBroken && broken.symlinkTarget === "missing" && !link.symlinkBroken && link.symlinkTargetKind === "dir", "links");
             chk((await dir.readDir("external").promise).entries[0]?.name === "photo.png", "cross-root");
             const f1 = await dir.readDir("many", { pageSize: 5000 }).promise;
             const f2 = await dir.readDir("many", { pageSize: 5000, cursor: f1.nextCursor! }).promise;
             const f3 = await dir.readDir("many", { pageSize: 5000, cursor: f2.nextCursor! }).promise;
             chk(f1.totalEntries === 10005 && f1.entries[1]?.name === "img2.png" && f2.entries[0]?.name === "img5001.png" && f3.entries.length === 5 && f3.nextCursor === null, "pages");
             const [b, , cr, , a] = await Promise.all([rej(() => dir.lstat("ordered")), startFileJob({ operation: "mkdir", entry: ref("ordered") }).promise, dir.lstat("ordered").promise, startFileJob({ operation: "removePermanent", entries: [ref("ordered")] }).promise, rej(() => dir.lstat("ordered"))]);
             chk(b === "NotFound" && cr.kind === "dir" && a === "NotFound", "ordering");
             const prog: string[] = [];
             await startFileJob({ operation: "copy", sources: [ref("a.txt"), ref("stale.png"), ref("broken")], destination: ref("dst") }, {
               onConflict: async () => { chk((await dir.lstat("dst/a.txt").promise).size === 4, "conflict size"); return { action: "autoRename" }; },
               onProgress: p => { prog.push([p.itemsCompleted, p.itemsTotal, p.currentPath, p.bytesCompleted].join("/")); },
             }).promise;
             chk(prog.join(",") === "1/3/a.txt/3,2/3/stale.png/10,3/3/broken/10" && (await dir.lstat("dst/a (1).txt").promise).size === 3, "copy");
             await startFileJob({ operation: "move", sources: [ref("a.txt")], destination: ref("dst") }, { onConflict: () => ({ action: "overwrite" }) }).promise;
             chk(await rej(() => dir.lstat("a.txt")) === "NotFound", "move");
             await startFileJob({ operation: "trash", entries: [ref("dst/a.txt")] }).promise;
             const items = await listTrash().promise; chk(items.length === 1 && items[0]?.name === "a.txt", "trash");
             await startFileJob({ operation: "copy", sources: [ref("dst/a (1).txt")], destination: ref("") }).promise;
             await startFileJob({ operation: "createSymlink", entry: ref("dst/a.txt"), target: "a (1).txt" }).promise;
             await startFileJob({ operation: "restoreFromTrash", ids: [items[0]!.id] }, { onConflict: () => ({ action: "skip" }) }).promise;
             chk((await listTrash().promise).length === 1, "skip");
             await startFileJob({ operation: "restoreFromTrash", ids: [items[0]!.id] }, { onConflict: () => ({ action: "overwrite" }) }).promise;
             chk((await dir.lstat("dst/a.txt").promise).kind === "file" && (await listTrash().promise).length === 0, "restore");
             await startFileJob({ operation: "setPermissions", entry: ref("dst/a.txt"), mode: 0o100640 }).promise;
             chk((await dir.lstat("dst/a.txt").promise).mode === 0o640, "chmod");
             chk((await listGrants().promise).some(g => g.token === token && g.kind === "system-dir"), "grant");
             const restored = await restoreSystemGrant(token).promise; chk((await restored.lstat("photo.png").promise).kind === "file", "restored"); restored.close();
             chk((await listVolumes().promise)[0]?.mountPoint === "/media/disk", "volumes");
             const hit = await loadCachedThumbnail({ dir: disk, relativePath: "photo.png" }).promise;
             const stale = await loadCachedThumbnail({ ...ref("stale.png"), size: "large" }).promise;
             chk(hit?.src.startsWith("zgui-blob:") && stale === null, "thumb");
             image = hit; setThumbnail(hit); setStatus("ready");
           } catch (error) { setStatus(code(error)); }
         }
         let cancelPaused: (() => void) | undefined;
         function pause() {
           const job = startFileJob({ operation: "copy", sources: [ref("a (1).txt")], destination: ref("dst") }, { onConflict: () => { setStatus("paused"); return new Promise<FileConflictResolution>(() => {}); } });
           cancelPaused = () => job.cancel();
           void startFileJob({ operation: "mkdir", entry: ref("queued-after-conflict") }).promise.catch(e => setStatus(code(e)));
           void job.promise.catch(e => setStatus(code(e)));
         }
         async function receiveDrop(event: NativeDropEvent) {
           try {
             const directory = event.directories[0];
             const [folder, file, covered, link] = event.systemEntries;
             chk(directory && folder && file && covered && link && event.systemEntries.length === 4, "entries");
             const legacyRoot = openDroppedSystemDirectory(directory!);
             try { chk((await legacyRoot.readDir().promise).entries[0]?.name === "dropped.md", "legacy"); } finally { legacyRoot.close(); }
             chk(folder!.dir.mode === "read" && folder!.relativePath === "" && (await folder!.dir.readDir().promise).entries[0]?.name === "dropped.md", "folder");
             await persistSystemGrant(folder!.dir).promise;
             chk(file!.dir.mode === "read" && file!.relativePath === "dropped.png" && (await file!.dir.lstat(file!.relativePath).promise).kind === "file", "file");
             chk(await rej(() => file!.dir.lstat("sibling.png")) === "E_CAPABILITY" && await rej(() => file!.dir.readDir()) === "E_CAPABILITY" && await rej(() => file!.dir.readDir(file!.relativePath)) === "E_CAPABILITY" && denied(() => persistSystemGrant(file!.dir)), "file confine");
             const cached = await loadCachedThumbnail(file!).promise; chk(cached?.src.startsWith("zgui-blob:"), "fthumb"); cached?.release();
             chk(await rej(() => loadCachedThumbnail({ dir: file!.dir, relativePath: "sibling.png" })) === "E_CAPABILITY", "sthumb");
             chk((await link!.dir.lstat(link!.relativePath).promise).kind === "symlink" && await rej(() => loadCachedThumbnail(link!)) === "E_CAPABILITY", "dlink");
             await startFileJob({ operation: "copy", sources: [file!, link!], destination: ref("dst") }).promise;
             chk((await dir.lstat("dst/dropped.png").promise).size === 7 && (await dir.lstat("dst/link").promise).kind === "symlink" && await rej(() => startFileJob({ operation: "copy", sources: [{ dir: file!.dir, relativePath: "sibling.png" }], destination: ref("dst") })) === "E_CAPABILITY", "dcopy");
             chk(covered!.dir.mode === "readwrite" && covered!.relativePath === "to-move.txt", "covered");
             await startFileJob({ operation: "move", sources: [covered!], destination: ref("dst") }).promise;
             setDrop((await dir.lstat("dst/to-move.txt").promise).kind === "file" ? "drop passed" : "move failed");
           } catch (e) { setDrop(code(e)); }
           finally { for (const e of event.systemEntries) e.dir.close(); for (const h of [...event.files, ...event.directories]) h.close(); }
         }
         return <column>
           <Button testId="run" onClick={() => { void run(openExternal(ref("external/photo.png")), openSystemDirectoryDialog({ readOnly: true }), openSystemDirectoryDialog()); }}>Run</Button>
           <Button testId="pause" onClick={pause}>Pause</Button>
           <Button testId="cancel-paused" onClick={() => cancelPaused?.()}>Cancel</Button>
           <text testId="status">{status()}</text>
           <box testId="drop-zone" style="width: 100px; height: 24px" onDragOver={e => e.accept("copy")} onDrop={e => void receiveDrop(e)}>Drop</box>
           <box testId="drag-source" ref={n => { dragNode = n; }} style="width: 100px; height: 24px"
             onPointerDown={() => { if (!dragNode) return; const entries = [{ dir: disk, relativePath: "photo.png" }]; if (denied(() => startOutboundSystemDrag(dragNode!, { entries, allowedEffects: ["move"] }))) activeDrag = startOutboundSystemDrag(dragNode!, { entries, onEnd: o => setDrag(o.reason) }); }}
             onPointerUp={() => activeDrag?.cancel()}>Drag</box>
           <text testId="watch">{watch()}</text><text testId="drop-log">{drop()}</text><text testId="drag-log">{drag()}</text>
           <Show when={thumbnail()} keyed>{h => <Image testId="cached-image" src={h.src} style="width: 24px; height: 24px" />}</Show>
         </column>;
       }, root);
     }`,
      {
        appName: "system-files-preview",
        capabilities: {
          files: { directories: [{ path: "$HOME/work", mode: "read" }] },
          systemFiles: {
            read: true,
            write: true,
            trash: true,
            volumes: true,
            thumbnails: true,
            openExternal: true,
            directories: [
              { path: "$HOME/work", mode: "readwrite" },
              { path: "/media/disk", mode: "read" },
            ],
          },
        },
      },
    );
    const { out, result } = await runFx({
      name: "system-files",
      bundle: sysBundle,
      services: {
        files: {
          dirs: [work, "/media/disk", "/Incoming"],
          files: {
            "/media/disk/photo.png": "original",
            "/Elsewhere/dropped.png": "dropped",
            [`${work}/to-move.txt`]: "move",
          },
          symlinks: { [`${work}/external`]: "/media/disk" },
        },
        systemFiles: {
          dirs: [`${work}/dst`, `${work}/many`, "/media/disk"],
          files: {
            [`${work}/a.txt`]: "new",
            [`${work}/dst/a.txt`]: "old!",
            [`${work}/stale.png`]: "changed",
            "/media/disk/photo.png": "original",
            "/Incoming/dropped.md": "dropped",
            "/Elsewhere/dropped.png": "dropped",
            "/Elsewhere/sibling.png": "hidden",
            [`${work}/to-move.txt`]: "move",
          },
          symlinks: {
            [`${work}/broken`]: "missing",
            [`${work}/external`]: "/media/disk",
            "/Elsewhere/link": "sibling.png",
          },
          generated: [{ directory: `${work}/many`, prefix: "img", suffix: ".png", count: 10005 }],
          volumes: [
            {
              mountPoint: "/media/disk",
              source: "/dev/sdz1",
              fileSystem: "ext4",
              readOnly: false,
              removable: true,
            },
          ],
          dialogs: ["/media/disk", work],
          thumbnails: [
            { path: "/media/disk/photo.png", mtime: 0, png: sysPng },
            { path: "/Elsewhere/dropped.png", mtime: 0, png: sysPng },
            { path: `${work}/stale.png`, size: "large", mtime: 1, png: sysPng },
          ],
        },
      },
      steps: [
        click("run", "run"),
        assertCall("system-files", "openExternal", 1),
        {
          id: "drop",
          op: "drag.drop",
          target: { surface: "main", testId: "drop-zone" },
          paths: ["/Incoming", "/Elsewhere/dropped.png", `${work}/to-move.txt`, "/Elsewhere/link"],
        },
        {
          id: "drag-down",
          op: "pointer.down",
          button: "primary",
          target: { surface: "main", testId: "drag-source" },
        },
        {
          id: "drag-up",
          op: "pointer.up",
          button: "primary",
          target: { surface: "main", testId: "drag-source" },
        },
        cap("ready"),
        click("pause", "pause"),
        cap("paused"),
        click("cancel-paused", "cancel-paused"),
        cap("cancelled"),
        click("pause-again", "pause"),
        { id: "retire-paused-job", op: "surface.recreate", surface: "main" },
      ],
    });
    const ready = await readTree(out, "ready");
    assertNodes(ready, {
      status: "ready",
      watch: "/media/disk",
      "drop-log": "drop passed",
      "drag-log": "cancel",
    });
    assert.ok(getNode(ready, "cached-image"));
    assertNodes(await readTree(out, "paused"), { status: "paused" });
    assertNodes(await readTree(out, "cancelled"), { status: "Cancelled" });
    const stepsLog = (await readFile(path.join(out, "steps.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .map(JSON.parse);
    const retired = stepsLog.find(s => s.id === "retire-paused-job")?.result.retired;
    assert.deepEqual(
      [retired?.before.fileJobs, retired?.before.fileConflicts, retired?.clean],
      [2, 1, true],
    );
    assert.deepEqual(
      (await readRecords(out)).filter(r => r.kind === "externalOpen").map(r => r.detail.target),
      ["file:///media/disk/photo.png"],
    );
    assert.equal(result.teardown.clean, true);

    // Sub-capability denial + read-only grant ceiling.
    const roBundle = await build(
      "system-files-read-only",
      `import { renderApp, createSignal, type NativeNode } from "@hewel/zgui";
     import { openSystemDirectory, restoreSystemGrant, watchVolumes, listVolumes, listTrash, openExternal, loadCachedThumbnail, startFileJob } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [state, setState] = createSignal("restoring");
         const dir = openSystemDirectory("/chosen");
         const entry = { dir, relativePath: "file" };
         let count = 0;
         for (const fn of [() => openSystemDirectory("/write-root"), () => startFileJob({ operation: "mkdir", entry }), () => listVolumes(), () => watchVolumes(() => {}), () => listTrash(), () => loadCachedThumbnail(entry), () => openExternal({ url: "https://example.com/" })]) {
           try { fn(); } catch (e) { if (e instanceof Error && "code" in e && e.code === "E_CAPABILITY") count++; }
         }
         void restoreSystemGrant("writable").promise.then(h => { h.close(); setState("unexpected"); }, e => setState(count + ":" + String(e.code)));
         return <text testId="result">{state()}</text>;
       }, root);
     }`,
      {
        capabilities: {
          systemFiles: {
            read: true,
            directories: [
              { path: "/chosen", mode: "read" },
              { path: "/write-root", mode: "readwrite" },
            ],
          },
        },
      },
    );
    const { out: roOut } = await runFx({
      name: "system-files-read-only",
      bundle: roBundle,
      services: {
        files: {
          grants: [
            {
              token: "writable",
              path: "/chosen",
              kind: "system-dir",
              mode: "readwrite",
              label: "Chosen",
              createdMs: 0,
            },
          ],
        },
        systemFiles: { files: { "/chosen/file": "keep", "/write-root/file": "keep" } },
      },
      steps: [cap("result")],
    });
    assertNodes(await readTree(roOut, "result"), { result: "7:E_CAPABILITY" });

    // Unavailable Trash preserves original entry.
    const ntBundle = await build(
      "no-trash",
      `import { renderApp, createSignal, type NativeNode } from "@hewel/zgui"; import { openSystemDirectory, startFileJob } from "@hewel/zgui-services"; export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [state, setState] = createSignal("starting");
         const dir = openSystemDirectory("/chosen");
         void startFileJob({ operation: "trash", entries: [{ dir, relativePath: "report" }] }).promise.then(() => setState("unexpected"), async e => setState(String(e.code) + ":" + String((await dir.lstat("report").promise).size)));
         return <text testId="result">{state()}</text>;
       }, root);
     }`,
      {
        capabilities: {
          systemFiles: {
            read: true,
            write: true,
            trash: true,
            directories: [{ path: "/chosen", mode: "readwrite" }],
          },
        },
      },
    );
    const { out: ntOut } = await runFx({
      name: "no-trash",
      bundle: ntBundle,
      services: { systemFiles: { files: { "/chosen/report": "keep" }, trashUnavailable: true } },
      steps: [cap("result")],
    });
    assertNodes(await readTree(ntOut, "result"), { result: "E_TRASH_UNAVAILABLE:4" });
  },
);

test(
  "Wave 4.1 redeems systemEntries, watches dirs, swaps names, handoffs fds, and honors ignoreReducedMotion spring",
  { timeout: 60000 },
  async () => {
    const directory = "/wave41";
    const socketPath = "/zgui-preview-only/wave41.sock";
    const program = "/zgui-preview-only/read-inputs";
    const headerJson = '{"request":"extract"}';
    const descriptors = [
      { role: "regular-input", logicalPath: `${directory}/a.txt` },
      { role: "archive-destination", logicalPath: `${directory}/output` },
    ];
    const fds = [`${directory}/b.txt`, `${directory}/a.txt`];

    const bundle = await build(
      "wave41",
      `import { Image, Show, createSignal, createSpring, onCleanup, renderApp, type NativeNode } from "@hewel/zgui";
     import { connectUnixSocket, getInitialActivation, loadCachedThumbnail, loadSystemImage, onActivation, openSystemDirectory, readClipboardSystemEntries, readSystemFileBytes, readSystemFileText, saveCachedThumbnail, spawnCommand, startRenameJob, watchSystemDirectory, writeClipboardSystemEntries, type ActivationInfo, type ImageHandle } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     async function describe(entries: ActivationInfo["systemEntries"]) {
       try { return (await Promise.all(entries.map(async e => [e.dir.mode, e.relativePath, await readSystemFileText(e).promise].join(":")))).join(" | "); }
       finally { for (const e of entries) e.dir.close(); }
     }
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const dir = openSystemDirectory(${JSON.stringify(directory)});
         const ref = (relativePath: string) => ({ dir, relativePath });
         const photo = ref("photo.png");
         const [cold, setCold] = createSignal("waiting"); const [live, setLive] = createSignal("waiting");
         const [clipboard, setClipboard] = createSignal("waiting"); const [watched, setWatched] = createSignal("waiting");
         const [files, setFiles] = createSignal("waiting"); const [rename, setRename] = createSignal("waiting");
         const [command, setCommand] = createSignal("waiting"); const [photoSrc, setPhotoSrc] = createSignal<string>(); const [thumbSrc, setThumbSrc] = createSignal<string>();
         let thumb: ImageHandle | null = null;
         onCleanup(() => thumb?.release());
         void describe(getInitialActivation().systemEntries).then(setCold, e => setCold(String(e)));
         onActivation(info => { void describe(info.systemEntries).then(setLive, e => setLive(String(e))); });
         watchSystemDirectory(dir, undefined, b => setWatched([b.events.map(e => e.kind + ":" + e.path).join(","), b.rescan, b.invalidated].join("|")));
         const socket = connectUnixSocket(${JSON.stringify(socketPath)}, { framing: "length", onMessage() {} });
         socket.send("begin");
         socket.sendDescriptorHandoff(${JSON.stringify(headerJson)}, [{ role: "regular-input", source: ref("a.txt") }, { role: "archive-destination", source: ref("output") }]);
         socket.send("end");
         void spawnCommand(${JSON.stringify(program)}, ["inspect"], { fds: [ref("b.txt"), ref("a.txt")] }).promise.then(o => setCommand([o.status, o.stdout].join(":")), e => setCommand(String(e)));
         void (async () => {
           const sel = await readClipboardSystemEntries().promise; if (!sel) throw Error("missing sel");
           const desc = await describe(sel.entries);
           await writeClipboardSystemEntries([ref("a.txt"), ref("b.txt")], { action: "cut" }).promise;
           setClipboard(sel.action + "|" + desc);
         })().catch(e => setClipboard(String(e)));
         void (async () => {
           const img = await loadSystemImage(photo); if (!img) throw Error("missing img"); setPhotoSrc(img.src);
           const text = await readSystemFileText(ref("a.txt")).promise;
           const bytes = await readSystemFileBytes(photo, { offset: 1, maxBytes: 3 }).promise;
           const before = await loadCachedThumbnail(photo).promise; if (before) { before.release(); throw Error("cached"); }
           await saveCachedThumbnail({ ...photo, png: img }).promise;
           thumb = await loadCachedThumbnail(photo).promise; if (!thumb) throw Error("missing thumb"); setThumbSrc(thumb.src);
           setFiles([text, Array.from(bytes).join(",")].join("|"));
           const report = await startRenameJob({ dir }, [{ sourceName: "a.txt", destinationName: "b.txt" }, { sourceName: "b.txt", destinationName: "a.txt" }]).promise;
           const contents = await Promise.all(["a.txt", "b.txt"].map(n => readSystemFileText(ref(n)).promise));
           setRename([...report.items.map(i => [i.sourceName, i.destinationName, i.outcome.status].join(":")), ...contents].join("|"));
         })().catch(e => setRename(String(e)));
         const [target, setTarget] = createSignal(24);
         const normal = createSpring(target);
         const animated = createSpring(target, { ignoreReducedMotion: true });
         return <column style="padding: 12px; gap: 4px; color: white">
           <text testId="cold">{cold()}</text><text testId="live">{live()}</text><text testId="clipboard">{clipboard()}</text>
           <text testId="watch">{watched()}</text><text testId="files">{files()}</text><text testId="rename">{rename()}</text><text testId="command">{command()}</text>
           <row style="gap: 8px">
             <Show when={photoSrc()} keyed>{src => <Image testId="photo" src={src} style="width: 24px; height: 24px" />}</Show>
             <Show when={thumbSrc()} keyed>{src => <Image testId="thumbnail" src={src} style="width: 24px; height: 24px" />}</Show>
           </row>
           <control testId="retarget" onClick={() => setTarget(120)} style="width: 120px; height: 24px">Retarget</control>
           <text testId="normal">{normal() + ":" + normal.settled()}</text>
           <text testId="animated">{animated.settled() ? animated() + ":settled" : "moving"}</text>
           <box testId="spring-bar" style={{ width: animated() + "px", height: "8px", backgroundColor: "white" }} />
         </column>;
       }, root);
     }`,
      {
        capabilities: {
          singleInstance: true,
          clipboard: { read: true },
          systemFiles: {
            read: true,
            write: true,
            thumbnails: true,
            directories: [{ path: directory, mode: "readwrite" }],
          },
          unixSockets: [socketPath],
          commands: [program],
          descriptorHandoff: { unixSockets: [socketPath], commands: [program] },
        },
      },
    );
    const profile = path.join(temp.dir, "wave41-profile.json");
    const base = JSON.parse(await readFile(functionalProfile, "utf8"));
    await writeJson(profile, {
      ...base,
      id: "wave41-reduced-motion",
      reducedMotion: true,
      surface: { ...base.surface, width: 640, height: 520, scale: 1 },
      fonts: {
        ...base.fonts,
        manifest: path.relative(
          temp.dir,
          path.resolve(path.dirname(functionalProfile), base.fonts.manifest),
        ),
      },
    });
    const { out, result } = await runFx({
      name: "wave41",
      bundle,
      profile,
      requiredCapabilities: [
        "pixels",
        "assets.native-readiness",
        "services.fixtures",
        "virtual-time",
      ],
      activation: { args: ["cold.txt"], cwd: "/incoming", paths: ["/incoming/cold.txt"] },
      events: [
        {
          atMs: 40,
          channel: "activation",
          value: { args: ["live.txt"], cwd: "/incoming", paths: ["/incoming/live.txt"] },
        },
      ],
      services: {
        systemFiles: {
          dirs: [`${directory}/output`],
          files: {
            [`${directory}/a.txt`]: "héllo",
            [`${directory}/b.txt`]: "second",
            "/incoming/cold.txt": "cold payload",
            "/incoming/live.txt": "live payload",
            "/incoming/selection.txt": "clipboard payload",
          },
          filesBase64: { [`${directory}/photo.png`]: redPngB64 },
        },
        clipboard: { fileSelection: { paths: ["/incoming/selection.txt"], cut: true } },
        sockets: [
          {
            path: socketPath,
            framing: "length",
            send: ["begin", { headerJson, descriptors }, "end"],
            events: [],
          },
        ],
        commands: [
          {
            program,
            args: ["inspect"],
            fds,
            mode: "buffered",
            events: [{ kind: "output", atMs: 5, status: 0, stdout: "inputs accepted", stderr: "" }],
          },
        ],
      },
      steps: [
        assertText("cold", "cold", "read:cold.txt:cold payload"),
        assertText("before-act", "live", "waiting"),
        assertText("before-watch", "watch", "waiting"),
        assertText("normal-init", "normal", "24:true"),
        assertText("anim-init", "animated", "24:settled"),
        {
          id: "dir-chg",
          op: "service.emit",
          channel: "system-files.watch",
          value: { directory, batch: { events: [{ path: "photo.png", kind: "modify" }] } },
        },
        click("retarget", "retarget"),
        assertText("normal-imm", "normal", "120:true"),
        advance("adv", 64),
        assertText("live", "live", "read:live.txt:live payload"),
        assertText("watch", "watch", "modify:photo.png|false|false"),
        assertText("files", "files", "héllo|80,78,71"),
        assertText("swap", "rename", "a.txt:b.txt:completed|b.txt:a.txt:completed|second|héllo"),
        assertText("clip", "clipboard", "cut|read:selection.txt:clipboard payload"),
        assertText("cmd", "command", "0:inputs accepted"),
        assertText("anim-mov", "animated", "moving"),
        cap("capture", "moving"),
        advance("finish-spring", 1800),
        assertText("anim-done", "animated", "120:settled"),
      ],
    });
    assert.deepEqual([result.status, result.teardown.clean], ["passed", true]);
    assert.deepEqual(await sampleCenter(out, "moving", "photo"), [255, 0, 0, 255]);
    assert.deepEqual(await sampleCenter(out, "moving", "thumbnail"), [255, 0, 0, 255]);
    const { width } = getNode(await readTree(out, "moving"), "spring-bar").boundsLogical;
    assert.ok(width > 24 && width < 120);
    const recs = await readRecords(out);
    assert.deepEqual(
      recs
        .filter(({ kind, detail }) => kind === "arguments" && detail.socketId !== undefined)
        .map(
          ({ detail }) =>
            detail.message ?? { headerJson: detail.headerJson, descriptors: detail.descriptors },
        ),
      ["begin", { headerJson, descriptors }, "end"],
    );
    assert.deepEqual(
      recs.find(({ kind, detail }) => kind === "arguments" && detail.program === program)?.detail
        .fds,
      fds,
    );
    assert.deepEqual(recs.find(({ kind }) => kind === "clipboard")?.detail, {
      format: "fileSelection",
      paths: [`${directory}/a.txt`, `${directory}/b.txt`],
      action: "cut",
      excludeFromHistory: false,
    });
  },
);

test(
  "network allowlists, chunked HTTP, scopedFetch, SSE flood fairness, WS backpressure, and unmatched errors",
  { timeout: 60000 },
  async () => {
    const netBundle = await build(
      "net-preview",
      `import { Button, createSignal, createTimeout, renderApp, type NativeNode } from "@hewel/zgui";
     import { connectWebSocket, createScopedFetch, httpRequest, openEventStream } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     const ec = (e: unknown) => (e instanceof Error && "code" in e ? String(e.code) : "ERR");
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [originDenied, setOriginDenied] = createSignal("PENDING"); const [gestureDenied, setGestureDenied] = createSignal("PENDING");
         const [httpStatus, setHttpStatus] = createSignal("PENDING"); const [fetchStatus, setFetchStatus] = createSignal("PENDING");
         const [sseStatus, setSseStatus] = createSignal("PENDING"); const [timerTicks, setTimerTicks] = createSignal(0); const [wsStatus, setWsStatus] = createSignal("PENDING");
         try { httpRequest({ url: "https://evil.example.com/secret" }); setOriginDenied("ALLOW"); } catch (e) { setOriginDenied(\`DENIED:\${ec(e)}\`); }
         const req = httpRequest({ url: "https://api.example.com/chunks" });
         void (async () => {
           const resp = await req.promise; const chunks: string[] = [];
           for (;;) { const n = await resp.readChunk(); if (n === null) break; let t = ""; for (let i = 0; i < n.length; i++) t += String.fromCharCode(n[i]!); chunks.push(t); }
           setHttpStatus(\`status=\${resp.status},chunks=\${chunks.join("|")}\`);
         })();
         const scopedFetch = createScopedFetch({ baseUrl: "https://api.example.com" });
         void (async () => { const hasGlobal = "fetch" in globalThis; const r = await scopedFetch("/profile"); const d = await r.json<{ user: string }>(); setFetchStatus(\`global=\${hasGlobal},clone=\${"clone" in r},user=\${d.user}\`); })();
         let sseCount = 0; let lastId = "";
         openEventStream({ url: "https://api.example.com/events" }, {
           onMessage(ev) { sseCount++; if (ev.id) lastId = ev.id; setSseStatus(\`count=\${sseCount},last=\${lastId},data=\${ev.data}\`); },
           onClose() { setSseStatus(\`closed:count=\${sseCount},last=\${lastId}\`); },
         });
         createTimeout(() => setTimerTicks(t => t + 1), 5);
         createTimeout(() => setTimerTicks(t => t + 1), 15);
         const wsEcho = connectWebSocket({ url: "wss://stream.example.com/echo" }, {
           onOpen(info) { wsEcho.send("ping-1"); setWsStatus(\`open:\${info.protocol ?? "none"}\`); },
           onMessage(m) { if (m.kind === "text") setWsStatus(p => \`\${p}|msg:\${m.data}\`); },
         });
         const wsStalled = connectWebSocket({ url: "wss://stream.example.com/stalled" }, {
           onOpen() { let bp = "NONE"; try { wsStalled.send("a"); wsStalled.send("b"); wsStalled.send("c"); } catch (e) { bp = ec(e); } setWsStatus(p => \`\${p}|bp:\${bp}\`); wsStalled.close(1000, "done"); },
           onMessage() {},
         });
         return <column style="width: 100%; height: 100%; padding: 12px; gap: 6px">
           <text testId="origin-denied">{originDenied()}</text><text testId="gesture-denied">{gestureDenied()}</text>
           <text testId="http-status">{httpStatus()}</text><text testId="fetch-status">{fetchStatus()}</text>
           <text testId="sse-status">{sseStatus()}</text><text testId="timer-ticks">{String(timerTicks())}</text><text testId="ws-status">{wsStatus()}</text>
           <Button testId="btn-gesture-deny" onClick={() => { try { httpRequest({ url: "https://unauthorized.example.com/data" }); setGestureDenied("ALLOW"); } catch (e) { setGestureDenied(\`DENIED:\${ec(e)}\`); } }}>Check</Button>
         </column>;
       }, root);
     }`,
      {
        capabilities: {
          network: { origins: ["https://api.example.com", "wss://stream.example.com"] },
        },
      },
    );
    const floodEvents = [
      ...Array.from({ length: 64 }, (_, i) => ({
        kind: "message",
        atMs: Math.floor((i + 1) / 4),
        event: "tick",
        data: `ev-${i + 1}`,
        id: String(i + 1),
      })),
      { kind: "close", atMs: 25 },
    ];
    const { out, result } = await runFx({
      name: "network-main",
      bundle: netBundle,
      services: {
        network: {
          http: [
            {
              method: "GET",
              url: "https://api.example.com/chunks",
              status: 200,
              headers: { "content-type": "text/plain" },
              chunks: [
                { atMs: 2, text: "hello-" },
                { atMs: 2, text: "world" },
              ],
            },
            {
              method: "GET",
              url: "https://api.example.com/profile",
              status: 200,
              headers: { "content-type": "application/json" },
              responseBody: JSON.stringify({ user: "ada" }),
            },
          ],
          sse: [
            { url: "https://api.example.com/events", atMs: 1, status: 200, events: floodEvents },
          ],
          websockets: [
            {
              url: "wss://stream.example.com/echo",
              atMs: 1,
              protocol: "zgui-v1",
              echoSends: true,
              expectedSends: ["ping-1"],
              events: [{ kind: "text", atMs: 5, data: "server-hi" }],
            },
            {
              url: "wss://stream.example.com/stalled",
              atMs: 2,
              outboundQueueLimit: 2,
              stallSends: true,
              events: [],
            },
          ],
        },
      },
      steps: [
        advance("flood", 40),
        click("gesture", "btn-gesture-deny"),
        advance("after", 16),
        cap("done"),
      ],
    });
    assert.equal(result.teardown.clean, true);
    const tree = await readTree(out, "done");
    assertNodes(tree, {
      "origin-denied": "DENIED:E_CAPABILITY",
      "gesture-denied": "DENIED:E_CAPABILITY",
      "http-status": "status=200,chunks=hello-|world",
      "fetch-status": "global=false,clone=false,user=ada",
      "sse-status": "closed:count=64,last=64",
      "timer-ticks": "2",
    });
    const ws = getNode(tree, "ws-status")?.text ?? "";
    for (const pat of [/open:zgui-v1/, /msg:ping-1/, /msg:server-hi/, /bp:E_BACKPRESSURE/])
      assert.match(ws, pat);

    const unBundle = await build(
      "net-unmatched",
      `import { renderApp, type NativeNode } from "@hewel/zgui"; import { httpRequest } from "@hewel/zgui-services"; export const hostApiVersion = 1;
     export function mount(root: NativeNode) { return renderApp(() => { void httpRequest({ url: "https://api.example.com/unscripted" }).promise.catch(() => {}); return <text testId="status">started</text>; }, root); }`,
      { capabilities: { network: { origins: ["https://api.example.com"] } } },
    );
    const { result: unRes } = await runFx({
      name: "network-unmatched",
      bundle: unBundle,
      services: { network: { http: [] } },
      allowFailure: true,
      steps: [advance("boot", 16)],
    });
    assert.notEqual(unRes.exitCode, 0);
    assert.equal(unRes.firstError?.code, "E_FIXTURE_UNMATCHED");
  },
);

test("SQLite :memory: seeds, atomic batch/transaction rollbacks, FTS5, and typed KV store", async () => {
  const bundle = await build(
    "sqlite-preview",
    `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui"; import { openDatabase, openKvStore } from "@hewel/zgui-services"; export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       return renderApp(() => {
         const [capDenied, setCapDenied] = createSignal("PENDING"); const [seededCount, setSeededCount] = createSignal("PENDING");
         const [ftsHit, setFtsHit] = createSignal("PENDING"); const [txSummary, setTxSummary] = createSignal("PENDING"); const [kvSummary, setKvSummary] = createSignal("PENDING");
         try { openDatabase("secret").close(); setCapDenied("ALLOW"); } catch (e) { setCapDenied(\`DENIED:\${e instanceof Error && "code" in e ? String(e.code) : "ERR"}\`); }
         const db = openDatabase("main"); const kv = openKvStore<{ readonly count: number }>("main", "prefs");
         void (async () => {
           const seeded = await db.query<{ readonly id: number; readonly title: string }>("SELECT id, title FROM docs ORDER BY id ASC").promise;
           setSeededCount(\`\${seeded.length}:\${seeded.map(r => r.title).join(",")}\`);
           let batchFailed = false;
           try { await db.batch([{ sql: "INSERT INTO docs (id, title) VALUES (?1, ?2)", params: [10, "temp"] }, { sql: "INSERT INTO docs (id, title) VALUES (?1, ?2)", params: [1, "dup"] }]).promise; } catch { batchFailed = true; }
           const afterBatch = await db.query<{ readonly cnt: number }>("SELECT COUNT(*) AS cnt FROM docs WHERE id = 10").promise;
           await db.transaction(async tx => { await tx.execute("INSERT INTO docs (id, title) VALUES (:id, :title)", { id: 20, title: "committed-tx" }); });
           let txRb = false;
           try { await db.transaction(async tx => { await tx.execute("INSERT INTO docs (id, title) VALUES (?1, ?2)", [30, "aborted-tx"]); throw new Error("abort"); }); } catch { txRb = true; }
           const txRows = await db.query<{ readonly title: string }>("SELECT title FROM docs WHERE id IN (20, 30) ORDER BY id").promise;
           setTxSummary(\`batchRb=\${batchFailed && afterBatch[0]?.cnt === 0},txRb=\${txRb},rows=\${txRows.map(r => r.title).join(",")}\`);
           await db.execute("INSERT INTO docs_fts (title, body) VALUES (?1, ?2)", ["Markdown Studio", "Local-first desktop workspace with WAL SQLite and FTS5"]).promise;
           setFtsHit((await db.query<{ readonly title: string }>("SELECT title FROM docs_fts WHERE docs_fts MATCH ?1", ["FTS5"]).promise).map(r => r.title).join(","));
           await kv.set("editor.font", { count: 14 }); await kv.set("editor.tab", { count: 2 }); await kv.set("window.width", { count: 1280 });
           const font = await kv.get("editor.font");
           const editorKeys = await kv.list("editor.");
           const deleted = await kv.delete("editor.tab");
           const remaining = await kv.list();
           setKvSummary(\`font=\${font?.count},prefix=\${editorKeys.length},del=\${deleted},rem=\${remaining.map(e => e.key).join(",")}\`);
         })();
         return <column style="width: 100%; height: 100%; padding: 12px; gap: 6px">
           <text testId="cap-denied">{capDenied()}</text><text testId="seeded">{seededCount()}</text>
           <text testId="tx-summary">{txSummary()}</text><text testId="fts-hit">{ftsHit()}</text><text testId="kv-summary">{kvSummary()}</text>
         </column>;
       }, root);
     }`,
    { capabilities: { sqlite: { databases: ["main"] } } },
  );
  const { out, result } = await runFx({
    name: "sqlite-preview",
    bundle,
    services: {
      sqlite: {
        main: {
          statements: [
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT NOT NULL)",
            "INSERT INTO docs (id, title) VALUES (1, 'Alpha'), (2, 'Beta')",
            "CREATE VIRTUAL TABLE docs_fts USING fts5(title, body)",
          ],
        },
      },
    },
    steps: [advance("s0"), cap("done")],
  });
  assertNodes(await readTree(out, "done"), {
    "cap-denied": "DENIED:E_CAPABILITY",
    seeded: "2:Alpha,Beta",
    "tx-summary": "batchRb=true,txRb=true,rows=committed-tx",
    "fts-hit": "Markdown Studio",
    "kv-summary": "font=14,prefix=2,del=true,rem=editor.font,window.width",
  });
  assert.equal(result.teardown.clean, true);
});

test("single-instance activation routes only to subscribed owners of the accepted generation", async () => {
  const actSrc = v => `
    import { Show, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
    import { getInitialActivation, onActivation } from "@hewel/zgui-services";
    export const hostApiVersion = 1;
    try { getInitialActivation(); throw new Error("module eval read activation"); } catch (e) { if (!(e instanceof TypeError)) throw e; }
    export function mount(root: NativeNode) {
      const desc = (i: ReturnType<typeof getInitialActivation>) => i.args.join("|") + " @ " + i.cwd;
      return renderApp(() => {
        const [events, setEvents] = createSignal("${v}"); const [visible, setVisible] = createSignal(true);
        onActivation(i => setEvents(p => p + ";" + desc(i)));
        const stop = onActivation(() => { throw new Error("unsubscribed"); }); stop(); stop();
        const Child = () => { onActivation(() => { throw new Error("disposed"); }); return <text>Listening</text>; };
        ${v === "reject" ? 'throw new Error("candidate rejected");' : ""}
        return <column><text testId="cold">{desc(getInitialActivation())}</text><text testId="events">{events()}</text><control testId="hide" onClick={() => setVisible(false)}>Hide</control><Show when={visible()}><Child /></Show></column>;
      }, root);
    }`;
  const [first, rejected, second] = await Promise.all(
    ["first", "reject", "second"].map(v =>
      build(`act-${v}`, actSrc(v), {
        appName: "activation",
        development: true,
        capabilities: { singleInstance: true },
      }),
    ),
  );
  let seq = 0;
  const s = a => ({ id: `act-${++seq}`, ...a });
  const emit = (args, cwd) =>
    s({ op: "service.emit", service: "activation", value: { args, cwd } });
  const { result, out } = await runFx({
    name: "activation",
    bundle: first,
    profile: functionalProfile,
    activation: { args: ["--boot", "-1", "two words"], cwd: "/cold" },
    requiredCapabilities: [
      "selectors.test-id",
      "input.pointer",
      "services.fixtures",
      "lifecycle.reload",
    ],
    steps: [
      assertText("s1", "cold", "--boot|-1|two words @ /cold"),
      click("h1", "hide"),
      emit(["log α"], "/live"),
      assertText("s2", "events", "first;log α @ /live"),
      s({ op: "lifecycle.reload", bundle: rejected, expect: "rejected" }),
      emit(["after rejection"], null),
      assertText("s3", "events", "first;log α @ /live;after rejection @ null"),
      s({ op: "lifecycle.reload", bundle: second, expect: "accepted" }),
      assertText("s4", "cold", "--boot|-1|two words @ /cold"),
      click("h2", "hide"),
      emit(["after acceptance"], "/next"),
      assertText("s5", "events", "second;after acceptance @ /next"),
    ],
  });
  assert.equal(result.teardown.clean, true);
  assert.deepEqual(
    (await readRecords(out))
      .filter(r => r.kind === "delivery" && r.detail.service === "activation")
      .map(r => r.detail.generation),
    [1, 1, 3],
  );
});

test("consolidated teardown reports every residual host-service, image, and canvas handle with E_TEARDOWN", async () => {
  const socketPath = "/zgui-preview-only/leak.sock";
  const program = "/zgui-preview-only/leak-cmd";
  const leakBundle = await build(
    "consolidated-leaks",
    `import { Image, createCanvasScene, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
     import { connectUnixSocket, onControlMessage, openAuthorizedDirectory, openDatabase, readClipboardImage, registerImageAsset, registerImageBytes, spawnCommand, watchDirectory } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       connectUnixSocket(${JSON.stringify(socketPath)}, { framing: "line", onMessage() {} });
       spawnCommand(${JSON.stringify(program)}, [], { stream: true });
       onControlMessage(() => "unused");
       const dir = openAuthorizedDirectory("$XDG_DOCUMENTS_DIR/notes");
       watchDirectory(dir, () => {});
       (globalThis as unknown as { __zguiServices: { openEventStream(o: { url: string }, c: { onMessage(): void }): { close(): void } } }).__zguiServices
         .openEventStream({ url: "https://api.example.com/stay-open" }, { onMessage() {} });
       void openDatabase("main");
       const scene = createCanvasScene();
       scene.update([{ kind: "rect", x: 0, y: 0, width: 16, height: 16, fill: "#ff0000" }]);
       return renderApp(() => {
         const [clipStatus, setClipStatus] = createSignal("WAITING");
         const assetImg = registerImageAsset("assets/input.svg");
         const bytesImg = registerImageBytes(new Uint8Array(${JSON.stringify(RED_24_PNG)}));
         void readClipboardImage().promise.then(h => setClipStatus(h ? "LEAKED" : "EMPTY"));
         return <column>
           <text testId="clip-status">{clipStatus()}</text>
           <Image src={assetImg.src} style={{ width: "16px", height: "16px" }} />
           <Image src={bytesImg.src} style={{ width: "16px", height: "16px" }} />
           <vector canvas={scene} style="width: 16px; height: 16px" />
         </column>;
       }, root);
     }`,
    {
      assets: { "input.svg": svgRect("#ff0000"), "fixture-blob.svg": svgRect("#0000ff") },
      capabilities: {
        unixSockets: [socketPath],
        commands: [program],
        controlChannel: true,
        clipboard: { read: true },
        files: { directories: [{ path: "$XDG_DOCUMENTS_DIR/notes", mode: "read" }] },
        network: { origins: ["https://api.example.com"] },
        sqlite: { databases: ["main"] },
      },
    },
  );
  const { out, result } = await runFx({
    name: "consolidated-leaks",
    bundle: leakBundle,
    runtimeEnvironment: { homeDir: "/home/preview", xdgDocumentsDir: "/home/preview/Documents" },
    services: {
      sockets: [
        { path: socketPath, framing: "line", send: [], events: [{ atMs: 10000, kind: "close" }] },
      ],
      commands: [
        {
          program,
          args: [],
          mode: "streaming",
          events: [{ atMs: 10000, kind: "exit", status: 0 }],
        },
      ],
      control: {},
      images: { blobs: { "assets/input.svg": "assets/fixture-blob.svg" } },
      clipboard: { imageBase64: PNG_1X1_B64 },
      files: { dirs: ["/home/preview/Documents/notes"] },
      network: { sse: [{ url: "https://api.example.com/stay-open", atMs: 0, events: [] }] },
    },
    requiredCapabilities: ["pixels", "assets.native-readiness"],
    allowFailure: true,
    steps: [advance("s0"), cap("leaked")],
  });
  assertNodes(await readTree(out, "leaked"), { "clip-status": "LEAKED" });
  assert.deepEqual(
    [result.captureCount, result.exitCode, result.firstError?.code, result.teardown.clean],
    [1, 9, "E_TEARDOWN", false],
  );
  for (const [res, expected] of [
    ["imageHandles", 3],
    ["unixSockets", 1],
    ["childProcesses", 1],
    ["controlListeners", 1],
    ["fileHandles", 1],
    ["fsWatchers", 1],
    ["eventStreams", 1],
    ["sqliteDatabases", 1],
    ["canvasScenes", 1],
  ]) {
    assert.equal(result.teardown.resources[res], expected, res);
  }
});

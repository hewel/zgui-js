import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode,
  pixelAt,
  readPng,
  readTree,
  runScenario,
  writeJson,
} from "./harness.mjs";

const directory = "/wave41";
const socketPath = "/zgui-preview-only/wave41.sock";
const program = "/zgui-preview-only/read-inputs";

const source = `
import { Image, Show, createSignal, createSpring, onCleanup, renderApp, type NativeNode } from "@hewel/zgui";
import {
  connectUnixSocket, getInitialActivation, loadCachedThumbnail, loadSystemImage, onActivation,
  openSystemDirectory, readClipboardSystemEntries, readSystemFileBytes, readSystemFileText,
  saveCachedThumbnail, spawnCommand, startRenameJob, watchSystemDirectory, writeClipboardSystemEntries,
  type ActivationInfo, type ImageHandle,
} from "@hewel/zgui-services";

export const hostApiVersion = 1;

async function describeEntries(entries: ActivationInfo["systemEntries"]) {
  try {
    return (await Promise.all(entries.map(async entry => [
      entry.dir.mode,
      entry.relativePath,
      await readSystemFileText(entry).promise,
    ].join(":")))).join(" | ");
  } finally {
    for (const entry of entries) entry.dir.close();
  }
}

export function mount(root: NativeNode) {
  return renderApp(() => {
    const dir = openSystemDirectory(${JSON.stringify(directory)});
    const ref = (relativePath: string) => ({ dir, relativePath });
    const photo = ref("photo.png");
    const [cold, setCold] = createSignal("waiting");
    const [live, setLive] = createSignal("waiting");
    const [clipboard, setClipboard] = createSignal("waiting");
    const [watched, setWatched] = createSignal("waiting");
    const [files, setFiles] = createSignal("waiting");
    const [rename, setRename] = createSignal("waiting");
    const [command, setCommand] = createSignal("waiting");
    const [photoSrc, setPhotoSrc] = createSignal<string>();
    const [thumbnailSrc, setThumbnailSrc] = createSignal<string>();
    let thumbnail: ImageHandle | null = null;
    onCleanup(() => thumbnail?.release());

    void describeEntries(getInitialActivation().systemEntries).then(setCold, error => setCold(String(error)));
    onActivation(info => {
      void describeEntries(info.systemEntries).then(setLive, error => setLive(String(error)));
    });
    watchSystemDirectory(dir, undefined, batch => {
      const changes = batch.events.map(event => event.kind + ":" + event.path).join(",");
      setWatched([changes, batch.rescan, batch.invalidated].join("|"));
    });

    const socket = connectUnixSocket(${JSON.stringify(socketPath)}, { framing: "length", onMessage() {} });
    socket.send("begin");
    socket.sendDescriptorHandoff('{"request":"extract"}', [
      { role: "regular-input", source: ref("a.txt") },
      { role: "archive-destination", source: ref("output") },
    ]);
    socket.send("end");
    void spawnCommand(${JSON.stringify(program)}, ["inspect"], { fds: [ref("b.txt"), ref("a.txt")] }).promise.then(
      output => setCommand([output.status, output.stdout].join(":")),
      error => setCommand(String(error)),
    );

    async function exerciseClipboard() {
      const selection = await readClipboardSystemEntries().promise;
      if (!selection) throw Error("clipboard file selection missing");
      const description = await describeEntries(selection.entries);
      await writeClipboardSystemEntries([ref("a.txt"), ref("b.txt")], { action: "cut" }).promise;
      setClipboard(selection.action + "|" + description);
    }
    void exerciseClipboard().catch(error => setClipboard(String(error)));

    async function exerciseFiles() {
      const image = await loadSystemImage(photo);
      if (!image) throw Error("system image missing");
      setPhotoSrc(image.src);
      const text = await readSystemFileText(ref("a.txt")).promise;
      const bytes = await readSystemFileBytes(photo, { offset: 1, maxBytes: 3 }).promise;
      const before = await loadCachedThumbnail(photo).promise;
      if (before) {
        before.release();
        throw Error("thumbnail was already cached");
      }
      await saveCachedThumbnail({ ...photo, png: image }).promise;
      thumbnail = await loadCachedThumbnail(photo).promise;
      if (!thumbnail) throw Error("saved thumbnail missing");
      setThumbnailSrc(thumbnail.src);
      setFiles([text, Array.from(bytes).join(",")].join("|"));

      const report = await startRenameJob({ dir }, [
        { sourceName: "a.txt", destinationName: "b.txt" },
        { sourceName: "b.txt", destinationName: "a.txt" },
      ]).promise;
      const items = report.items.map(item => [item.sourceName, item.destinationName, item.outcome.status].join(":"));
      const contents = await Promise.all(["a.txt", "b.txt"].map(name => readSystemFileText(ref(name)).promise));
      setRename([...items, ...contents].join("|"));
    }
    void exerciseFiles().catch(error => setRename(String(error)));

    const [target, setTarget] = createSignal(24);
    const normal = createSpring(target);
    const animated = createSpring(target, { ignoreReducedMotion: true });

    return <column style="padding: 12px; gap: 4px; color: white">
      <text testId="cold">{cold()}</text>
      <text testId="live">{live()}</text>
      <text testId="clipboard">{clipboard()}</text>
      <text testId="watch">{watched()}</text>
      <text testId="files">{files()}</text>
      <text testId="rename">{rename()}</text>
      <text testId="command">{command()}</text>
      <row style="gap: 8px">
        <Show when={photoSrc()} keyed>{src => <Image testId="photo" src={src} style="width: 24px; height: 24px" />}</Show>
        <Show when={thumbnailSrc()} keyed>{src => <Image testId="thumbnail" src={src} style="width: 24px; height: 24px" />}</Show>
      </row>
      <control testId="retarget" onClick={() => setTarget(120)} style="width: 120px; height: 24px">Retarget</control>
      <text testId="normal">{normal() + ":" + normal.settled()}</text>
      <text testId="animated">{animated.settled() ? animated() + ":settled" : "moving"}</text>
      <box testId="spring-bar" style={{ width: animated() + "px", height: "8px", backgroundColor: "white" }} />
    </column>;
  }, root);
}
`;

test(
  "Wave 4.1 preview redeems file entries, matches descriptor handoffs, and honors per-spring motion",
  { timeout: 45_000 },
  async t => {
    const temp = await createTempWorkspace("preview-wave41-");
    t.after(temp.cleanup);
    const bundle = await buildFixtureApp(path.join(temp.dir, "app"), "wave41", source, {
      rawSource: true,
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
    });
    const fixture = path.join(temp.dir, "fixture.json");
    const headerJson = '{"request":"extract"}';
    const descriptors = [
      { role: "regular-input", logicalPath: `${directory}/a.txt` },
      { role: "archive-destination", logicalPath: `${directory}/output` },
    ];
    const fds = [`${directory}/b.txt`, `${directory}/a.txt`];
    const redPng = await readFile(new URL("./fixtures/red.png", import.meta.url));
    await writeJson(fixture, {
      schemaVersion: 1,
      id: "wave41",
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
          filesBase64: { [`${directory}/photo.png`]: redPng.toString("base64") },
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
    });
    const profile = path.join(temp.dir, "profile.json");
    const base = JSON.parse(await readFile(functionalProfile, "utf8"));
    const fontManifest = path.resolve(path.dirname(functionalProfile), base.fonts.manifest);
    await writeJson(profile, {
      ...base,
      id: "wave41-reduced-motion",
      surface: { ...base.surface, width: 640, height: 520, scale: 1 },
      fonts: { ...base.fonts, manifest: path.relative(temp.dir, fontManifest) },
      reducedMotion: true,
    });

    const text = (id, testId, equals) => ({
      id,
      op: "assert",
      target: { surface: "main", testId },
      check: { property: "text", equals },
    });
    const { out, result } = await runScenario({
      projectDir: temp.dir,
      name: "wave41",
      bundle,
      fixture,
      profile,
      requiredCapabilities: [
        "pixels",
        "assets.native-readiness",
        "services.fixtures",
        "virtual-time",
      ],
      steps: [
        text("cold", "cold", "read:cold.txt:cold payload"),
        text("before-activation", "live", "waiting"),
        text("before-watch", "watch", "waiting"),
        text("normal-initial", "normal", "24:true"),
        text("animated-initial", "animated", "24:settled"),
        {
          id: "directory-change",
          op: "service.emit",
          channel: "system-files.watch",
          value: { directory, batch: { events: [{ path: "photo.png", kind: "modify" }] } },
        },
        {
          id: "retarget",
          op: "pointer.click",
          button: "primary",
          target: { surface: "main", testId: "retarget" },
        },
        text("normal-immediate", "normal", "120:true"),
        { id: "advance", op: "clock.advance", byMs: 64 },
        text("live", "live", "read:live.txt:live payload"),
        text("watch", "watch", "modify:photo.png|false|false"),
        text("files", "files", "héllo|80,78,71"),
        text("swap", "rename", "a.txt:b.txt:completed|b.txt:a.txt:completed|second|héllo"),
        text("clipboard", "clipboard", "cut|read:selection.txt:clipboard payload"),
        text("command", "command", "0:inputs accepted"),
        text("animated-moving", "animated", "moving"),
        { id: "capture", op: "capture", captureId: "moving", surface: "main" },
        { id: "finish-spring", op: "clock.advance", byMs: 1800 },
        text("animated-settled", "animated", "120:settled"),
      ],
    });
    assert.equal(result.status, "passed");
    assert.equal(result.teardown.clean, true);

    const tree = await readTree(out, "moving");
    const png = await readPng(path.join(out, "captures/moving.png"));
    for (const image of ["photo", "thumbnail"]) {
      const { x, y, width, height } = getNode(tree, image).boundsDevice;
      assert.deepEqual(
        pixelAt(png, Math.floor(x + width / 2), Math.floor(y + height / 2)),
        [255, 0, 0, 255],
        `${image} renders the seeded PNG`,
      );
    }
    const { width } = getNode(tree, "spring-bar").boundsLogical;
    assert.ok(width > 24 && width < 120, `spring did not render an intermediate width: ${width}`);

    const { records } = JSON.parse(await readFile(path.join(out, "services.json"), "utf8"));
    assert.deepEqual(
      records
        .filter(({ kind, detail }) => kind === "arguments" && detail.socketId !== undefined)
        .map(
          ({ detail }) =>
            detail.message ?? { headerJson: detail.headerJson, descriptors: detail.descriptors },
        ),
      ["begin", { headerJson, descriptors }, "end"],
    );
    assert.deepEqual(
      records.find(({ kind, detail }) => kind === "arguments" && detail.program === program)?.detail
        .fds,
      fds,
    );
    assert.deepEqual(records.find(({ kind }) => kind === "clipboard")?.detail, {
      format: "fileSelection",
      paths: [`${directory}/a.txt`, `${directory}/b.txt`],
      action: "cut",
      excludeFromHistory: false,
    });
  },
);

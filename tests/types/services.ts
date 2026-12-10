import * as S from "@hewel/zgui-services";
import type {
  BookmarkInfo,
  BookmarkToken,
  CommandResult,
  DirHandle,
  FileHandle,
  HostQuery,
  HostRequest,
  HostServiceError,
  ImageHandle,
  JsonValue,
  KvState,
  KvStateStorage,
  KvStore,
  ResolvedCapabilities,
  SqlExecuteResult,
  SqliteDatabase,
  WatchEvent,
  WorkerHandle,
} from "@hewel/zgui-services";

const request: HostRequest<string> = S.readTextAsset("assets/message.txt");
const serviceError: HostServiceError = Object.assign(new Error("resource failure"), { code: "Io" });
// @ts-expect-error Native service failure codes cannot be replaced by callers.
serviceError.code = "replacement";
// @ts-expect-error The promise cannot be replaced by a caller.
request.promise = Promise.resolve("replacement");
// @ts-expect-error A request is not itself a Promise; callers await request.promise.
export const implicitPromise: Promise<string> = request;
// @ts-expect-error Cancellation is synchronous and does not return a Promise.
export const asyncCancellation: Promise<void> = request.cancel();
// @ts-expect-error The operation returns text, not a Node Buffer or byte array.
export const bytes: Promise<Uint8Array> = request.promise;
// @ts-expect-error Only a string package path is supported.
S.readTextAsset({ path: "assets/message.txt" });
// @ts-expect-error Browser globals are not added by the services SDK.
window.fetch("https://example.test");
// @ts-expect-error Browser types are not added by the services SDK.
export let element: HTMLElement;
// @ts-expect-error Node globals are not added by the services SDK.
process.cwd();
// @ts-expect-error The private host binding is not a public ambient global.
globalThis.__zguiServices.readTextAsset("assets/message.txt");
export const textChecks = [
  S.loadTextAsset("assets/message.txt") satisfies Promise<string>,
  serviceError.code satisfies string,
  serviceError satisfies Error,
];

const directImage: ImageHandle = S.registerImageBytes(new Uint8Array([1, 2]));
S.loadImageBytes(new Uint8Array([3, 4])).release();
directImage.release();
// @ts-expect-error Use a Uint8Array view, not its backing buffer.
S.registerImageBytes(new ArrayBuffer(2));
// @ts-expect-error Byte arrays must be typed arrays.
S.loadImageBytes([1, 2]);

const resolved: ResolvedCapabilities = S.getResolvedCapabilities();
const optionalEndpoint: string | null = S.getAuthorizedEndpoint("niri");
if (optionalEndpoint !== null)
  S.connectUnixSocket(optionalEndpoint, { framing: "line", onMessage() {} });
// @ts-expect-error The namespace is keyed by a string name.
S.getAuthorizedEndpoint(12);
// @ts-expect-error A named endpoint can be unbound.
export const requiredEndpoint: string = S.getAuthorizedEndpoint("niri");
// @ts-expect-error Image prefixes are readonly.
resolved.imagePrefixes.push("/tmp");
// @ts-expect-error Socket paths are readonly.
resolved.unixSockets[0] = "/tmp/socket";
// @ts-expect-error Named sockets are readonly.
resolved.namedSockets.niri = null;
export const missingEntries: typeof resolved.namedSockets = { missing: undefined };

const socket = S.connectUnixSocket("/run/example.sock", {
  framing: "length",
  onMessage: (m: string) => void m,
  onBinaryImage: (h: ImageHandle) => h.release(),
  onClose: (err: HostServiceError | null) => void err,
});
socket.send("refresh");
socket.close();
// @ts-expect-error The socket sends text, not binary payloads.
socket.send(new Uint8Array());
// @ts-expect-error The wire framing must be explicitly supported.
S.connectUnixSocket("/run/example.sock", { framing: "json", onMessage() {} });

const args = ["argument with spaces"] as const;
export const commandChecks = [
  S.spawnCommand("/usr/bin/echo", args) satisfies HostRequest<CommandResult>,
  S.spawnCommand("/usr/bin/echo", args, { stream: false }).promise satisfies Promise<CommandResult>,
];
const running = S.spawnCommand("/usr/bin/echo", args, {
  stream: true,
  onStdout: (line: string) => void line,
  onStderr: (line: string) => void line,
  onExit: (status: number | null) => void status,
  onError: (error: HostServiceError) => void error,
});
running.cancel();
running.kill();
// @ts-expect-error Streaming commands do not expose a promise.
void running.promise;
// @ts-expect-error Streaming callbacks require stream: true.
S.spawnCommand("/usr/bin/echo", args, { onStdout() {} });

S.onControlMessage(cmdArgs => {
  // @ts-expect-error Control message arguments are readonly.
  cmdArgs.push("extra");
  if (cmdArgs.length === 0) return undefined;
  if (cmdArgs[0] === "text") return "unchanged";
  if (cmdArgs[0] === "caps") return { ok: true, caps: S.getResolvedCapabilities() };
  return { cmdArgs, status: ["ok", null, 0, true] };
})();
// @ts-expect-error Control replies are synchronous.
S.onControlMessage(async () => "reply");
// @ts-expect-error Objects containing functions are not JSON values.
S.onControlMessage(() => ({ callback() {} }));

export const clipChecks = [
  S.readClipboardText() satisfies HostRequest<string | null>,
  S.clipboardReadText() satisfies Promise<string | null>,
  S.readClipboardImage() satisfies HostRequest<ImageHandle | null>,
  S.clipboardReadImage() satisfies Promise<ImageHandle | null>,
  S.writeClipboardText("hello", { secret: true }) satisfies HostRequest<void>,
  S.writeClipboardImage(new Uint8Array([1, 2]), { secret: false }) satisfies HostRequest<void>,
  S.writeClipboardImage(directImage, { secret: true }) satisfies HostRequest<void>,
];
// @ts-expect-error Clipboard write text requires a string.
S.writeClipboardText(123);
// @ts-expect-error Clipboard write image accepts Uint8Array or ImageHandle, not raw paths.
S.writeClipboardImage("/etc/passwd");
// @ts-expect-error secret option must be a boolean.
S.writeClipboardText("x", { secret: "yes" });

const sqlDb: SqliteDatabase = S.openDatabase("main");
export const sqlChecks = [
  sqlDb.query<{ readonly id: number }>("SELECT id FROM notes WHERE id = ?1", [1], {
    maxRows: 50,
  }) satisfies HostRequest<readonly { readonly id: number }[]>,
  sqlDb.execute("INSERT INTO notes (title) VALUES (:title)", {
    title: "hello",
  }) satisfies HostRequest<SqlExecuteResult>,
  sqlDb.batch([
    { sql: "INSERT INTO notes (title) VALUES (?1)", params: ["a"] },
  ]) satisfies HostRequest<readonly SqlExecuteResult[]>,
  sqlDb.transaction(
    async tx => (await tx.execute("INSERT INTO notes (title) VALUES (?1)", ["tx"])).rowsAffected,
    { timeoutMs: 2500 },
  ) satisfies Promise<number>,
];
sqlDb.close();
// @ts-expect-error SQLite params cannot contain booleans or functions directly.
sqlDb.query("SELECT ?1", [true]);

const rawKv: KvStore<JsonValue> = S.openKvStore("main", "settings");
const borrowedKv: KvStateStorage = rawKv;
type DemoPrefs = { readonly theme: string; readonly fontSize: number };
const kvState: KvState<DemoPrefs> = S.createKvState(
  borrowedKv,
  "settings",
  { theme: "dark", fontSize: 14 },
  { validate: raw => raw as DemoPrefs, version: 2, debounceMs: 120 },
);
kvState.set(prev => ({ ...prev, fontSize: prev.fontSize + 1 }));
kvState.reset();
export const kvTuple: readonly [DemoPrefs, boolean, boolean, Error | undefined, Promise<void>] = [
  kvState.value(),
  kvState.hydrated(),
  kvState.saving(),
  kvState.error(),
  kvState.flush(),
];
// @ts-expect-error createKvState requires a synchronous validate function.
S.createKvState(borrowedKv, "settings", { theme: "dark" }, {});
// @ts-expect-error createKvState rejects non-JSON initial values.
S.createKvState(borrowedKv, "settings", { bad: () => {} }, { validate: raw => raw as never });

export const query: HostQuery<string> = S.createHostQuery(
  (): string | null | undefined | false => "assets/a.txt",
  path => S.readTextAsset(path satisfies string),
  { initialValue: "", keepPreviousData: true, onError: err => void err.message },
);
query.refetch();
S.createHostQuery(
  () => "a",
  // @ts-expect-error createHostQuery requires a synchronous HostRequest fetcher, not a bare Promise.
  async input => input,
);

const authDir: DirHandle = S.openAuthorizedDirectory("$XDG_DOCUMENTS_DIR/notes");
export const fsChecks = [
  S.openFileDialog({
    filters: [{ name: "Markdown", extensions: ["md"] }],
  }) satisfies HostRequest<FileHandle | null>,
  S.saveFileDialog({ suggestedName: "note.md" }) satisfies HostRequest<FileHandle | null>,
  S.openDirectoryDialog({ title: "Open Folder" }) satisfies HostRequest<DirHandle | null>,
  S.persistHandle(authDir) satisfies HostRequest<BookmarkToken>,
  S.restoreBookmark("tok") satisfies HostRequest<FileHandle | DirHandle>,
  S.listBookmarks() satisfies HostRequest<readonly BookmarkInfo[]>,
  S.revokeBookmark("tok") satisfies HostRequest<boolean>,
];
S.watchDirectory(authDir, (events: readonly WatchEvent[]) => void events)();
S.watchDirectory(authDir, { recursive: true, debounceMs: 100 }, events => void events)();
authDir.close();
// @ts-expect-error writeText requires a string payload.
authDir.writeText("note.md", 123);

const worker: WorkerHandle = S.spawnWorker("compute", {
  maxHeapBytes: 4 * 1024 * 1024,
  turnTimeoutMs: 5_000,
  onMessage: (payload: unknown) => void payload,
  onError: err => void [err.code, err.message],
});
worker.postMessage({ values: [1, 2, 3] });
worker.onMessage(p => void p)();
worker.onError(err => void err.code)();
export const workerClosed: boolean = worker.terminated;
worker.terminate();
// @ts-expect-error spawnWorker name must be a string.
S.spawnWorker(123);
// @ts-expect-error turnTimeoutMs must be a number.
S.spawnWorker("compute", { turnTimeoutMs: "5000" });

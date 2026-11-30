import type { DroppedFileHandle, DroppedSystemEntry, NativeNode } from "@hewel/zgui/dnd";
import type { FileHandle } from "./files.js";
import type { SystemEntryRef } from "./system-files.js";
import { ownedRead } from "./owned-read.js";
import type { FrameStreamHandle } from "@hewel/zgui/frame-stream";
export type { FrameStreamHandle } from "@hewel/zgui/frame-stream";

import { getOwner, onCleanup } from "#solid";

// The native host installs this before evaluation; functions resolve it lazily.
declare const globalThis: {
  readonly __zguiServices: {
    readTextAsset(path: string): HostRequest<string>;
    registerImageAsset(path: string): ImageHandle;
    registerImageBytes(bytes: Uint8Array): ImageHandle;
    registerImagePixels(
      bytes: Uint8Array,
      width: number,
      height: number,
      options?: ImagePixelsOptions,
    ): ImageHandle;
    getResolvedCapabilities(): ResolvedCapabilities;
    getAuthorizedImagePrefix(name: string): string | null;
    getAuthorizedEndpoint(name: string): string | null;
    connectUnixSocket(path: string, options: UnixSocketOptions): UnixSocket;
    spawnCommand(
      program: string,
      args: readonly string[],
      options?: BufferedCommandOptions | StreamingCommandOptions,
    ): HostRequest<CommandResult> | CommandStream;
    onControlMessage(handler: ControlMessageHandler): () => void;
    readClipboardText(): HostRequest<string | null>;
    writeClipboardText(text: string, options?: ClipboardWriteOptions): HostRequest<void>;
    readClipboardImage(): HostRequest<ImageHandle | null>;
    readClipboardSystemEntries(): HostRequest<ClipboardSystemEntries | null>;
    writeClipboardSystemEntries(
      entries: readonly SystemEntryRef[],
      options?: WriteClipboardSystemEntriesOptions,
    ): HostRequest<void>;
    writeClipboardImage(
      source: Uint8Array | ImageHandle,
      options?: ClipboardWriteOptions,
    ): HostRequest<void>;
    captureNodePng(node: NativeNode, options?: CaptureNodePngOptions): HostRequest<Uint8Array>;
    listFontFamilies(): HostRequest<readonly FontFamilyInfo[]>;
  };
};

/** A native service failure; codes are host-defined, not a closed enumeration. */
export interface HostServiceError extends Error {
  readonly code: string;
}

/** Path authority resolved once for the active session from its sealed manifest. */
export type ResolvedCapabilities = {
  readonly imagePrefixes: readonly string[];
  readonly namedImagePrefixes: Readonly<Record<string, string | null | undefined>>;
  readonly unixSockets: readonly string[];
  readonly namedSockets: Readonly<Record<string, string | null | undefined>>;
};

/** Return fresh copies of the session's resolved path declarations. */
export function getResolvedCapabilities(): ResolvedCapabilities {
  return globalThis.__zguiServices.getResolvedCapabilities();
}

/** Return a declared image directory, or null if unbound. Undeclared names throw E_CAPABILITY. */
export function getAuthorizedImagePrefix(name: string): string | null {
  return globalThis.__zguiServices.getAuthorizedImagePrefix(name);
}

/** Return a declared endpoint, or null if unbound. Undeclared names throw E_CAPABILITY. */
export function getAuthorizedEndpoint(name: string): string | null {
  return globalThis.__zguiServices.getAuthorizedEndpoint(name);
}

/** A host-owned asynchronous operation; cancellation does not return a Promise. */
export interface HostRequest<T> {
  readonly promise: Promise<T>;
  /**
   * Reject a pending promise with an Error whose code is "Cancelled".
   * Idempotent after cancellation or settlement. Worker cancellation is best effort;
   * cancelled results are never delivered as success to this request.
   */
  cancel(): void;
}

/** A session-scoped reference to image bytes owned by the native host. */
export interface ImageHandle {
  /** Pass this opaque source to the native Image component. */
  readonly src: string;
  /** Release the handle when it is no longer in use. Safe to call more than once. */
  release(): void;
}

/** Alpha representation of tightly packed, gamma-encoded sRGB RGBA8 pixels. */
export interface ImagePixelsOptions {
  /** True if alpha has already been multiplied into the encoded RGB bytes. Defaults to false. */
  readonly premultiplied?: boolean;
}

/**
 * Read a manifest-declared UTF-8 asset relative to the active application package.
 * Invalid arguments, non-canonical paths and undeclared assets throw synchronously.
 * I/O, UTF-8 and size failures reject promise with an Error carrying a string code.
 * Call during mount, a lifecycle callback or an event, never module evaluation.
 */
export function readTextAsset(path: string): HostRequest<string> {
  return globalThis.__zguiServices.readTextAsset(path);
}

/**
 * Read a declared UTF-8 asset inside a Solid owner scope, cancelling the host
 * request automatically on owner cleanup without triggering strict rejection faults.
 */
export function loadTextAsset(path: string): Promise<string> {
  const request = readTextAsset(path);
  let cancelled = false;
  if (getOwner()) {
    onCleanup(() => {
      cancelled = true;
      request.cancel();
    });
  }
  return request.promise.catch((reason: unknown) => {
    if (cancelled && reason instanceof Error && "code" in reason && reason.code === "Cancelled") {
      return "";
    }
    throw reason;
  });
}

/**
 * Register the verified bytes of a manifest-declared asset as an image handle.
 * Call during mount, a lifecycle callback or an event. Release the handle explicitly.
 */
export function registerImageAsset(path: string): ImageHandle {
  return globalThis.__zguiServices.registerImageAsset(path);
}

function releaseWithOwner(handle: ImageHandle): ImageHandle {
  if (getOwner()) onCleanup(() => handle.release());
  return handle;
}

/** Register an image asset, releasing it automatically if called inside a Solid owner. */
export function loadImageAsset(path: string): ImageHandle {
  return releaseWithOwner(registerImageAsset(path));
}

/** Copy encoded image bytes into the session. Release the returned handle explicitly. */
export function registerImageBytes(bytes: Uint8Array): ImageHandle {
  return globalThis.__zguiServices.registerImageBytes(bytes);
}

/** Register image bytes, releasing the handle automatically inside a Solid owner. */
export function loadImageBytes(bytes: Uint8Array): ImageHandle {
  return releaseWithOwner(registerImageBytes(bytes));
}

/**
 * Copy tightly packed top-row-first RGBA8 pixels (width/height in 1..=8192, length = width × height × 4).
 * Shares registerImageBytes limits (8 MiB/view, 64 handles and 64 MiB/session); release explicitly.
 * Use the returned handle as an image source, not as encoded image data.
 */
export function registerImagePixels(
  bytes: Uint8Array,
  width: number,
  height: number,
  options?: ImagePixelsOptions,
): ImageHandle {
  return globalThis.__zguiServices.registerImagePixels(bytes, width, height, options);
}

/** Register RGBA8 pixels, releasing the handle automatically inside a Solid owner. */
export function loadImagePixels(
  bytes: Uint8Array,
  width: number,
  height: number,
  options?: ImagePixelsOptions,
): ImageHandle {
  return releaseWithOwner(registerImagePixels(bytes, width, height, options));
}

/** An immutable raster delivered without bringing its pixels into JavaScript. */
export interface RawImageDelivery {
  readonly ticket: string;
  readonly rasterKey: string;
  readonly width: number;
  readonly height: number;
  readonly handle: ImageHandle;
}

/** Callbacks and wire framing for an allowed Unix domain socket. */
export interface UnixSocketOptions {
  /** LF-delimited UTF-8, or a big-endian u32 count including the kind byte and data. */
  framing: "line" | "length";
  onMessage(message: string): void;
  /** In length mode, receives kind 0x01 image data, even if the data is valid UTF-8. */
  onBinaryImage?(image: ImageHandle): void;
  /** Admit kind 0x02 frame submissions on this length-framed connection. */
  readonly acceptFrameStreams?: boolean | undefined;
  /** Called once per stream; dimensions are read from the current frame. */
  readonly onFrameStream?: ((stream: FrameStreamHandle) => void) | undefined;
  /** Admit kind 0x04 sealed raw images on this length-framed connection. */
  readonly acceptRawImages?: boolean | undefined;
  /** Release the delivered image handle explicitly when it is no longer needed. */
  readonly onRawImage?: ((delivery: RawImageDelivery) => void) | undefined;
  /** Called on peer EOF or failure, but not on explicit close. */
  onClose?(error: HostServiceError | null): void;
}

/** Native handles that can supply a read-only regular-file descriptor. */
export type ReadableFileSource = SystemEntryRef | FileHandle | DroppedFileHandle;

export type HandoffDescriptorSpec =
  | { readonly role: "regular-input"; readonly source: ReadableFileSource }
  | { readonly role: "archive-destination"; readonly source: SystemEntryRef };

/** An open or connecting Unix domain socket. */
export interface UnixSocket {
  /** Queues UTF-8 text; length mode sends it with kind 0x00. */
  send(text: string): void;
  /** Queues a length-framed 0x03 transfer. Requires a descriptor handoff recipient grant. */
  sendDescriptorHandoff(headerJson: string, descriptors: readonly HandoffDescriptorSpec[]): void;
  /** Stops callback delivery without waiting for the connection to close. */
  close(): void;
}

/** Connect to a manifest-allowed Unix socket; a Solid owner closes it on cleanup. */
export function connectUnixSocket(path: string, options: UnixSocketOptions): UnixSocket {
  const socket = globalThis.__zguiServices.connectUnixSocket(path, options);
  if (getOwner()) {
    onCleanup(() => socket.close());
  }
  return socket;
}

/** Captured output and exit code; status is null if the process did not exit normally. */
export interface CommandResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

/** Capture stdout and stderr until the command completes (the default). */
export interface BufferedCommandOptions {
  stream?: false;
  /** Read-only regular files installed at child descriptors 3, 4, … in order. */
  readonly fds?: readonly ReadableFileSource[];
}

/** Receive stdout and stderr one line at a time instead of buffering them. */
export interface StreamingCommandOptions {
  stream: true;
  /** Read-only regular files installed at child descriptors 3, 4, … in order. */
  readonly fds?: readonly ReadableFileSource[];
  onStdout?(line: string): void;
  onStderr?(line: string): void;
  /** Reports the process exit code, or null if it did not exit normally. */
  onExit?(status: number | null): void;
  onError?(error: HostServiceError): void;
}

/** A streaming command that can be cancelled or killed without awaiting completion. */
export interface CommandStream {
  /** Stops callback delivery and requests termination without waiting for the worker. */
  cancel(): void;
  /** Alias for cancel(). */
  kill(): void;
}

/** Start a manifest-allowed executable directly, without a shell. */
export function spawnCommand(
  program: string,
  args: readonly string[],
  options: StreamingCommandOptions,
): CommandStream;
/** Start a manifest-allowed executable and capture its output. */
export function spawnCommand(
  program: string,
  args: readonly string[],
  options?: BufferedCommandOptions,
): HostRequest<CommandResult>;
export function spawnCommand(
  program: string,
  args: readonly string[],
  options?: BufferedCommandOptions | StreamingCommandOptions,
): HostRequest<CommandResult> | CommandStream {
  const command = globalThis.__zguiServices.spawnCommand(program, args, options);
  if (getOwner()) {
    onCleanup(() => {
      // Observe owner cancellation without replacing the caller's promise or handling it early.
      if ("promise" in command) void command.promise.catch(() => {});
      command.cancel();
    });
  }
  return command;
}

/** Data that can be encoded as JSON in a control reply. */
export type JsonValue =
  | null
  | boolean
  | number
  | string
  | readonly JsonValue[]
  | { readonly [key: string]: JsonValue | undefined };

/** Return plain text, a JSON value, or undefined for a successful empty reply. */
export type ControlMessageHandler = (args: readonly string[]) => JsonValue | undefined;

/** Subscribe to control messages; returns an unsubscribe function and registers owner cleanup. */
export function onControlMessage(handler: ControlMessageHandler): () => void {
  const unsubscribe = globalThis.__zguiServices.onControlMessage(handler);
  if (getOwner()) {
    onCleanup(unsubscribe);
  }
  return unsubscribe;
}

/** Options controlling how a clipboard write is advertised to desktop clipboard managers. */
export interface ClipboardWriteOptions {
  /** Hint clipboard managers to exclude this entry from persistent history. */
  readonly secret?: boolean;
}

/**
 * Read plain UTF-8 text from the system clipboard.
 * Requires either `capabilities.clipboard.read` in the sealed manifest or an active
 * user interaction gesture turn; otherwise throws `HostServiceError` (`E_CAPABILITY`).
 * Resolves to `null` when the clipboard is empty or holds no text representation.
 */
export function readClipboardText(): HostRequest<string | null> {
  return globalThis.__zguiServices.readClipboardText();
}

/**
 * Read clipboard text inside a Solid owner scope, cancelling the pending host request
 * automatically on owner cleanup without triggering strict unhandled-rejection faults.
 */
export function clipboardReadText(): Promise<string | null> {
  const request = readClipboardText();
  let cancelled = false;
  if (getOwner()) {
    onCleanup(() => {
      cancelled = true;
      request.cancel();
    });
  }
  return request.promise.catch((reason: unknown) => {
    if (cancelled && reason instanceof Error && "code" in reason && reason.code === "Cancelled") {
      return null;
    }
    throw reason;
  });
}

/** Write plain UTF-8 text to the system clipboard. Allowed without extra read capability. */
export function writeClipboardText(
  text: string,
  options?: ClipboardWriteOptions,
): HostRequest<void> {
  return globalThis.__zguiServices.writeClipboardText(text, options);
}

/**
 * Read a PNG image from the system clipboard as a host-owned `ImageHandle`.
 * Requires either `capabilities.clipboard.read` or an active user interaction gesture.
 * Release the returned handle explicitly when finished.
 */
export function readClipboardImage(): HostRequest<ImageHandle | null> {
  return globalThis.__zguiServices.readClipboardImage();
}

/**
 * Read a clipboard PNG image inside a Solid owner scope, automatically cancelling pending
 * reads and releasing any resolved `ImageHandle` on owner cleanup.
 */
export function clipboardReadImage(): Promise<ImageHandle | null> {
  return ownedRead(readClipboardImage(), handle => handle.release());
}

/** Write PNG image bytes or a live `ImageHandle` to the system clipboard. */
export function writeClipboardImage(
  source: Uint8Array | ImageHandle,
  options?: ClipboardWriteOptions,
): HostRequest<void> {
  return globalThis.__zguiServices.writeClipboardImage(source, options);
}

export type ClipboardFileAction = "copy" | "cut";

export interface ClipboardSystemEntries {
  readonly action: ClipboardFileAction;
  readonly entries: readonly DroppedSystemEntry[];
}

export interface WriteClipboardSystemEntriesOptions extends ClipboardWriteOptions {
  readonly action?: ClipboardFileAction;
}

/** Read scoped clipboard entries; release them with `entry.dir.close()`. Cut grants no write access. */
export function readClipboardSystemEntries(): HostRequest<ClipboardSystemEntries | null> {
  return globalThis.__zguiServices.readClipboardSystemEntries();
}

/** Read clipboard entries, cancelling and closing them when the caller's Solid owner is disposed. */
export function clipboardReadSystemEntries(): Promise<ClipboardSystemEntries | null> {
  return ownedRead(readClipboardSystemEntries(), selection => {
    for (const entry of selection.entries) entry.dir.close();
  });
}

/** Offer granted paths without following final symlinks. Cut requires writable entry authority. */
export function writeClipboardSystemEntries(
  entries: readonly SystemEntryRef[],
  options?: WriteClipboardSystemEntriesOptions,
): HostRequest<void> {
  return globalThis.__zguiServices.writeClipboardSystemEntries(entries, options);
}

/** Options controlling runtime offscreen node PNG capture (`captureNodePng`). */
export interface CaptureNodePngOptions {
  readonly scale?: number | undefined;
  readonly opaque?: boolean | undefined;
}

/**
 * Capture a laid-out `NativeNode` from an offscreen surface (`--headless` or `preview`) as an
 * 8-bit RGBA PNG. Requires `capabilities.offscreenCapture: true` in the sealed manifest and
 * refuses `SessionLockSurface` or secure password subtrees with `E_CAPABILITY`.
 */
export function captureNodePng(
  node: NativeNode,
  options?: CaptureNodePngOptions,
): HostRequest<Uint8Array> {
  return globalThis.__zguiServices.captureNodePng(node, options);
}

/** Metadata for one face within an enumerated font family. */
export interface FontFaceInfo {
  readonly weight: number;
  readonly style: "normal" | "italic" | "oblique";
  readonly stretch: number;
}

/** Metadata for one enumerated font family and its available faces. */
export interface FontFamilyInfo {
  readonly family: string;
  readonly faces: readonly FontFaceInfo[];
}

/**
 * Asynchronously enumerate registered and (outside hermetic `preview`) system font families,
 * sorted lexicographically by `family`.
 */
export function listFontFamilies(): HostRequest<readonly FontFamilyInfo[]> {
  return globalThis.__zguiServices.listFontFamilies();
}

export { openDatabase, openKvStore } from "./sqlite.js";
export type {
  KvEntry,
  KvStore,
  SqlBatchStatement,
  SqlExecuteResult,
  SqlParams,
  SqlQueryOptions,
  SqlRow,
  SqlTransactionOptions,
  SqlValue,
  SqliteDatabase,
  SqliteTransaction,
} from "./sqlite.js";

export {
  listBookmarks,
  openAuthorizedDirectory,
  openDirectoryDialog,
  openFileDialog,
  persistHandle,
  restoreBookmark,
  revokeBookmark,
  saveFileDialog,
  watchDirectory,
} from "./files.js";
export type {
  BookmarkInfo,
  BookmarkToken,
  DirEntry,
  DirHandle,
  FileAccessMode,
  FileDialogFilter,
  FileHandle,
  FileReadOptions,
  FileStat,
  MkdirOptions,
  OpenDirectoryDialogOptions,
  OpenFileDialogOptions,
  RemoveOptions,
  SaveFileDialogOptions,
  WatchDirectoryOptions,
  WatchEvent,
  WatchEventKind,
} from "./files.js";

export { clearGrants, listGrants, revokeGrant } from "./grants.js";
export type { GrantToken, GrantKind, GrantAccessMode, GrantInfo } from "./grants.js";

export {
  listTrash,
  listVolumes,
  loadCachedThumbnail,
  loadSystemImage,
  openDroppedSystemDirectory,
  openExternal,
  openSystemDirectory,
  openSystemDirectoryDialog,
  persistSystemGrant,
  readSystemFileBytes,
  readSystemFileText,
  registerSystemImage,
  restoreSystemGrant,
  saveCachedThumbnail,
  startFileJob,
  startOutboundSystemDrag,
  startRenameJob,
  watchSystemDirectory,
  watchVolumes,
} from "./system-files.js";
export type {
  FileConflictInfo,
  FileConflictResolution,
  FileJobOptions,
  FileJobProgress,
  FileJobSpec,
  OpenExternalTarget,
  OutboundSystemDragOptions,
  ReadSystemDirOptions,
  ReadSystemFileBytesOptions,
  ReadSystemFileTextOptions,
  RenameItem,
  RenameItemResult,
  RenameOutcome,
  RenameReport,
  SaveThumbnailOptions,
  SystemDirHandle,
  SystemDirPage,
  SystemEntryInfo,
  SystemEntryKind,
  SystemEntryRef,
  SystemVolume,
  SystemWatchBatch,
  ThumbnailOptions,
  ThumbnailSize,
  TrashEntry,
  WatchSystemDirectoryOptions,
} from "./system-files.js";

export { connectWebSocket, createScopedFetch, httpRequest, openEventStream } from "./network.js";
export type {
  EventStream,
  EventStreamCallbacks,
  EventStreamOpenInfo,
  EventStreamOptions,
  HttpHeadersInit,
  HttpRequestOptions,
  HttpResponse,
  ScopedAbortSignal,
  ScopedFetch,
  ScopedFetchDefaults,
  ScopedFetchInit,
  ServerSentEvent,
  WebSocketCallbacks,
  WebSocketCloseInfo,
  WebSocketConnection,
  WebSocketMessage,
  WebSocketOpenInfo,
  WebSocketOptions,
} from "./network.js";

export { spawnWorker } from "./worker.js";
export type { WorkerErrorEvent, WorkerHandle, WorkerOptions } from "./worker.js";

export { getInitialActivation, onActivation } from "./activation.js";
export type { ActivationInfo } from "./activation.js";

export {
  addZonedDuration,
  collatorSortIndices,
  compareStrings,
  formatDateTime,
  fromZonedDateTime,
  getCalendarLabels,
  getSystemLocale,
  getSystemTimeZone,
  isValidTimeZone,
  toZonedDateTime,
} from "./locale.js";
export type {
  AddZonedDurationOptions,
  CalendarLabels,
  CalendarLabelsOptions,
  CivilDateTimeInput,
  CollatorOptions,
  FormatDateTimeOptions,
  ZonedDateTimeParts,
  ZonedDisambiguation,
  ZonedDisambiguationOptions,
  ZonedDurationInput,
} from "./locale.js";

export { createKvState } from "./kv-state.js";
export type { KvState, KvStateOptions, KvStateStorage } from "./kv-state.js";

export { createHostQuery } from "./host-query.js";
export type { HostQuery, HostQueryOptions } from "./host-query.js";

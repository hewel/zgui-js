import { getOwner, onCleanup } from "#solid";
import type { DragHandle, NativeNode } from "@hewel/zgui/dnd";
import type { ActivationInfo } from "./activation.js";
import type {
  BookmarkInfo,
  BookmarkToken,
  DirHandle,
  FileHandle,
  OpenDirectoryDialogOptions,
  OpenFileDialogOptions,
  SaveFileDialogOptions,
  WatchDirectoryOptions,
  WatchEvent,
} from "./files.js";
import type { GrantInfo, GrantToken } from "./grants.js";
import type {
  BufferedCommandOptions,
  CaptureNodePngOptions,
  ClipboardSystemEntries,
  ClipboardWriteOptions,
  CommandResult,
  CommandStream,
  ControlMessageHandler,
  FontFamilyInfo,
  HostRequest,
  ImageHandle,
  ImagePixelsOptions,
  ResolvedCapabilities,
  StreamingCommandOptions,
  UnixSocket,
  UnixSocketOptions,
  WriteClipboardSystemEntriesOptions,
} from "./index.js";
import type {
  AddZonedDurationOptions,
  CalendarLabels,
  CalendarLabelsOptions,
  CivilDateTimeInput,
  CollatorOptions,
  FormatDateTimeOptions,
  ZonedDateTimeParts,
  ZonedDisambiguationOptions,
  ZonedDurationInput,
} from "./locale.js";
import type {
  EventStream,
  EventStreamCallbacks,
  EventStreamOptions,
  HttpRequestOptions,
  WebSocketCallbacks,
  WebSocketOptions,
} from "./network.js";
import type { RawSqliteDatabase } from "./sqlite.js";
import type {
  FileJobOptions,
  FileJobSpec,
  OpenExternalTarget,
  OutboundSystemDragOptions,
  ReadSystemFileBytesOptions,
  ReadSystemFileTextOptions,
  RenameReport,
  SaveThumbnailOptions,
  SystemDirHandle,
  SystemEntryRef,
  SystemVolume,
  SystemWatchBatch,
  ThumbnailOptions,
  TrashEntry,
  WatchSystemDirectoryOptions,
} from "./system-files.js";
import type { WorkerErrorEvent, WorkerOptions } from "./worker.js";

export type TrashListSpec = { readonly operation: "listTrash" };

export interface NativeHttpHead {
  readonly status: number;
  readonly statusText: string;
  readonly url: string;
  readonly redirected: boolean;
  readonly headers: Readonly<Record<string, string>>;
}

export interface NativeHttpHandle {
  readonly headPromise: Promise<NativeHttpHead>;
  readonly readChunk: () => Promise<Uint8Array | null>;
  readonly drainBody: (kind: "bytes" | "text" | "json") => Promise<unknown>;
  readonly cancel: () => void;
}

export interface NativeWebSocketHandle {
  readonly sendText: (text: string) => void;
  readonly sendBinary: (data: Uint8Array) => void;
  readonly close: (code?: number, reason?: string) => void;
}

export interface NativeWorkerHandle {
  readonly postMessage: (payload: unknown) => void;
  readonly onMessage: (handler: (payload: unknown) => void) => () => void;
  readonly onError: (handler: (error: WorkerErrorEvent) => void) => () => void;
  readonly terminate: () => void;
  readonly isTerminated: () => boolean;
}

export interface ZguiServicesBinding {
  readonly readTextAsset: (path: string) => HostRequest<string>;
  readonly registerImageAsset: (path: string) => ImageHandle;
  readonly registerImageBytes: (bytes: Uint8Array) => ImageHandle;
  readonly registerImagePixels: (
    bytes: Uint8Array,
    width: number,
    height: number,
    options?: ImagePixelsOptions,
  ) => ImageHandle;
  readonly getResolvedCapabilities: () => ResolvedCapabilities;
  readonly getAuthorizedImagePrefix: (name: string) => string | null;
  readonly getAuthorizedEndpoint: (name: string) => string | null;
  readonly connectUnixSocket: (path: string, options: UnixSocketOptions) => UnixSocket;
  readonly spawnCommand: {
    (program: string, args: readonly string[], options: StreamingCommandOptions): CommandStream;
    (
      program: string,
      args: readonly string[],
      options?: BufferedCommandOptions,
    ): HostRequest<CommandResult>;
    (
      program: string,
      args: readonly string[],
      options?: BufferedCommandOptions | StreamingCommandOptions,
    ): HostRequest<CommandResult> | CommandStream;
  };
  readonly onControlMessage: (handler: ControlMessageHandler) => () => void;
  readonly readClipboardText: () => HostRequest<string | null>;
  readonly writeClipboardText: (text: string, options?: ClipboardWriteOptions) => HostRequest<void>;
  readonly readClipboardImage: () => HostRequest<ImageHandle | null>;
  readonly writeClipboardImage: (
    source: Uint8Array | ImageHandle,
    options?: ClipboardWriteOptions,
  ) => HostRequest<void>;
  readonly readClipboardSystemEntries: () => HostRequest<ClipboardSystemEntries | null>;
  readonly writeClipboardSystemEntries: (
    entries: readonly SystemEntryRef[],
    options?: WriteClipboardSystemEntriesOptions,
  ) => HostRequest<void>;
  readonly captureNodePng: (
    node: NativeNode,
    options?: CaptureNodePngOptions,
  ) => HostRequest<Uint8Array>;
  readonly listFontFamilies: () => HostRequest<readonly FontFamilyInfo[]>;
  readonly openDatabase: (name: string) => RawSqliteDatabase;
  readonly openFileDialog: (options?: OpenFileDialogOptions) => HostRequest<FileHandle | null>;
  readonly saveFileDialog: (options?: SaveFileDialogOptions) => HostRequest<FileHandle | null>;
  readonly openDirectoryDialog: (
    options?: OpenDirectoryDialogOptions,
  ) => HostRequest<DirHandle | null>;
  readonly openAuthorizedDirectory: (path: string) => DirHandle;
  readonly persistHandle: (handle: FileHandle | DirHandle) => HostRequest<BookmarkToken>;
  readonly restoreBookmark: (token: BookmarkToken) => HostRequest<FileHandle | DirHandle>;
  readonly listBookmarks: () => HostRequest<readonly BookmarkInfo[]>;
  readonly revokeBookmark: (token: BookmarkToken) => HostRequest<boolean>;
  readonly watchDirectory: (
    dir: DirHandle,
    options: WatchDirectoryOptions | undefined,
    callback: (events: readonly WatchEvent[]) => void,
  ) => () => void;
  readonly listGrants: () => HostRequest<readonly GrantInfo[]>;
  readonly revokeGrant: (token: GrantToken) => HostRequest<boolean>;
  readonly clearGrants: () => HostRequest<number>;
  readonly openSystemDirectory: (path: string) => SystemDirHandle;
  readonly openSystemDirectoryDialog: (
    options?: OpenDirectoryDialogOptions,
  ) => HostRequest<SystemDirHandle | null>;
  readonly openDroppedSystemDirectory: (
    directory: Pick<DirHandle, "kind" | "name" | "mode" | "close">,
  ) => SystemDirHandle;
  readonly persistSystemGrant: (handle: SystemDirHandle) => HostRequest<GrantToken>;
  readonly restoreSystemGrant: (token: GrantToken) => HostRequest<SystemDirHandle>;
  readonly startFileJob: (
    spec: FileJobSpec | TrashListSpec,
    options?: FileJobOptions,
  ) => HostRequest<void | readonly TrashEntry[] | RenameReport>;
  readonly listVolumes: () => HostRequest<readonly SystemVolume[]>;
  readonly watchVolumes: (callback: (volumes: readonly SystemVolume[]) => void) => () => void;
  readonly loadCachedThumbnail: (options: ThumbnailOptions) => HostRequest<ImageHandle | null>;
  readonly saveCachedThumbnail: (options: SaveThumbnailOptions) => HostRequest<void>;
  readonly readSystemFileText: (
    entry: SystemEntryRef,
    options?: ReadSystemFileTextOptions,
  ) => HostRequest<string>;
  readonly readSystemFileBytes: (
    entry: SystemEntryRef,
    options?: ReadSystemFileBytesOptions,
  ) => HostRequest<Uint8Array>;
  readonly registerSystemImage: (entry: SystemEntryRef) => HostRequest<ImageHandle>;
  readonly watchSystemDirectory: (
    dir: SystemDirHandle,
    options: WatchSystemDirectoryOptions | undefined,
    callback: (batch: SystemWatchBatch) => void,
  ) => () => void;
  readonly openExternal: (target: OpenExternalTarget) => HostRequest<void>;
  readonly httpRequest: (options: HttpRequestOptions) => NativeHttpHandle;
  readonly openEventStream: (
    options: EventStreamOptions,
    callbacks: EventStreamCallbacks,
  ) => EventStream;
  readonly connectWebSocket: (
    options: WebSocketOptions,
    callbacks: WebSocketCallbacks,
  ) => NativeWebSocketHandle;
  readonly spawnWorker: (name: string, options?: WorkerOptions) => NativeWorkerHandle;
  readonly getInitialActivation: () => ActivationInfo;
  readonly onActivation: (handler: (info: ActivationInfo) => void) => () => void;
  readonly compareStrings: (a: string, b: string, options?: CollatorOptions) => number;
  readonly collatorSortIndices: (
    values: readonly string[],
    options?: CollatorOptions,
  ) => Uint32Array<ArrayBuffer>;
  readonly getSystemTimeZone: () => string;
  readonly getSystemLocale: () => string;
  readonly isValidTimeZone: (timeZone: string) => boolean;
  readonly toZonedDateTime: (epochMs: number, timeZone?: string) => ZonedDateTimeParts;
  readonly fromZonedDateTime: (
    parts: CivilDateTimeInput,
    timeZone?: string,
    options?: ZonedDisambiguationOptions,
  ) => number;
  readonly addZonedDuration: (
    epochMs: number,
    duration: ZonedDurationInput,
    options?: AddZonedDurationOptions,
  ) => number;
  readonly formatDateTime: (epochMs: number, options?: FormatDateTimeOptions) => string;
  readonly getCalendarLabels: (options?: CalendarLabelsOptions) => CalendarLabels;
}

export interface ZguiDndBinding {
  readonly startOutboundSystemDrag: (
    sourceNode: NativeNode,
    options: OutboundSystemDragOptions,
  ) => DragHandle;
}

/** Resolve `__zguiServices` lazily at call time so top-level Package preflight never touches it. */
export function host(): ZguiServicesBinding {
  return (globalThis as unknown as { readonly __zguiServices: ZguiServicesBinding }).__zguiServices;
}

/** Resolve `__zguiDnd` lazily at call time. */
export function dndHost(): ZguiDndBinding {
  return (globalThis as unknown as { readonly __zguiDnd: ZguiDndBinding }).__zguiDnd;
}

/** Bind a synchronous handle or unsubscribe callback to the active Solid owner. */
export function owned(unsubscribe: () => void): () => void;
export function owned<T>(resource: T, release: (value: T) => void): T;
export function owned<T>(resource: T, release?: (value: T) => void): T {
  if (getOwner()) {
    if (release !== undefined) {
      onCleanup(() => release(resource));
    } else {
      onCleanup(resource as unknown as () => void);
    }
  }
  return resource;
}

/**
 * Bind a `HostRequest<T>` to the active Solid owner while preserving `HostRequest<T>`.
 * Avoids attaching an eager `.catch` before `onCleanup` so unawaited non-cleanup rejections
 * still surface under `RejectionPolicy::Strict`, and closes any late-settling handle on race.
 */
export function ownedRequest<T>(
  request: HostRequest<T>,
  releaseResolved?: (value: NonNullable<T>) => void,
): HostRequest<T> {
  if (!getOwner()) return request;
  if (releaseResolved === undefined) {
    onCleanup(() => {
      void request.promise.catch(() => {});
      request.cancel();
    });
    return request;
  }

  let disposed = false;
  let resolved: { readonly value: T } | undefined;
  const promise = request.promise.then(value => {
    if (disposed) {
      if (value !== null && value !== undefined) {
        releaseResolved(value as NonNullable<T>);
      }
    } else {
      resolved = { value };
    }
    return value;
  });

  onCleanup(() => {
    disposed = true;
    if (resolved !== undefined) {
      const value = resolved.value;
      resolved = undefined;
      if (value !== null && value !== undefined) {
        releaseResolved(value as NonNullable<T>);
      }
    } else {
      void promise.catch(() => {});
      request.cancel();
    }
  });

  return {
    promise,
    cancel() {
      request.cancel();
    },
  };
}

/**
 * Bind an owner-scoped convenience loader (`loadTextAsset`, `loadSystemImage`, `clipboardRead*`),
 * coercing `"Cancelled"` to `fallback` strictly when cancellation was triggered by owner cleanup.
 */
export function ownedCoercedRead<T, F>(
  request: HostRequest<T>,
  fallback: F,
  releaseResolved?: (value: NonNullable<T>) => void,
): Promise<T | F> {
  if (!getOwner()) return request.promise;
  let disposed = false;
  let acquired: { readonly value: NonNullable<T> } | undefined;
  onCleanup(() => {
    disposed = true;
    request.cancel();
    if (acquired !== undefined && releaseResolved !== undefined) {
      releaseResolved(acquired.value);
      acquired = undefined;
    }
  });
  return request.promise.then(
    result => {
      if (disposed) {
        if (result !== null && result !== undefined && releaseResolved !== undefined) {
          releaseResolved(result as NonNullable<T>);
        }
        return fallback;
      }
      if (result !== null && result !== undefined && releaseResolved !== undefined) {
        acquired = { value: result as NonNullable<T> };
      }
      return result;
    },
    (reason: unknown) => {
      if (disposed && reason instanceof Error && "code" in reason && reason.code === "Cancelled") {
        return fallback;
      }
      throw reason;
    },
  );
}

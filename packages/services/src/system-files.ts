import { getOwner, onCleanup } from "#solid";
import type {
  DragHandle,
  NativeNode,
  OutboundDragEndResult,
  SystemDirHandle,
} from "@hewel/zgui/dnd";
import type { DirHandle, OpenDirectoryDialogOptions, WatchEvent } from "./files.js";
import type { GrantToken } from "./grants.js";
import type { HostRequest, ImageHandle } from "./index.js";
import { ownedRead } from "./owned-read.js";

export type {
  ReadSystemDirOptions,
  SystemDirHandle,
  SystemDirPage,
  SystemEntryInfo,
  SystemEntryKind,
} from "@hewel/zgui/dnd";

/** A path beneath a live handle. An omitted path names the directory itself. */
export interface SystemEntryRef {
  readonly dir: SystemDirHandle;
  readonly relativePath?: string;
}

export interface FileJobProgress {
  readonly bytesCompleted: number;
  readonly bytesTotal: number;
  readonly itemsCompleted: number;
  readonly itemsTotal: number;
  readonly currentPath: string;
}

export interface FileConflictInfo {
  readonly sourcePath: string;
  readonly destinationPath: string;
}

export type FileConflictResolution =
  | { readonly action: "overwrite" | "skip" | "autoRename"; readonly applyToAll?: boolean }
  | { readonly action: "cancel" };

export interface FileJobOptions {
  readonly onConflict?: (
    conflict: FileConflictInfo,
  ) => FileConflictResolution | Promise<FileConflictResolution>;
  readonly onProgress?: (progress: FileJobProgress) => void;
}

export interface RenameItem {
  readonly sourceName: string;
  readonly destinationName: string;
}

export type RenameOutcome =
  | { readonly status: "completed" | "skipped" | "rolledBack" }
  | { readonly status: "failed"; readonly code: string; readonly message: string };

export interface RenameItemResult extends RenameItem {
  readonly outcome: RenameOutcome;
}

/** Per-item results in request order, including recovery after partial failure or cancellation. */
export interface RenameReport {
  readonly items: readonly RenameItemResult[];
}

interface RenameSpec {
  readonly operation: "rename";
  readonly directory: SystemEntryRef;
  readonly items: readonly RenameItem[];
}

/** Copy and Move name a destination directory and preserve each source basename. */
export type FileJobSpec =
  | {
      readonly operation: "copy" | "move";
      readonly sources: readonly SystemEntryRef[];
      readonly destination: SystemEntryRef;
    }
  | { readonly operation: "trash"; readonly entries: readonly SystemEntryRef[] }
  | { readonly operation: "restoreFromTrash"; readonly ids: readonly string[] }
  | {
      readonly operation: "removePermanent";
      readonly entries: readonly SystemEntryRef[];
      readonly recursive?: boolean;
    }
  | RenameSpec
  | { readonly operation: "mkdir"; readonly entry: SystemEntryRef }
  | { readonly operation: "createSymlink"; readonly entry: SystemEntryRef; readonly target: string }
  | { readonly operation: "setPermissions"; readonly entry: SystemEntryRef; readonly mode: number };

export interface TrashEntry {
  readonly id: string;
  readonly name: string;
  readonly originalPath: string;
  readonly deletionDate: string;
}

export interface SystemVolume {
  readonly mountPoint: string;
  readonly source: string;
  readonly fileSystem: string;
  readonly readOnly: boolean;
  readonly removable: boolean;
}

export type ThumbnailSize = "normal" | "large" | "x-large" | "xx-large";
export type ThumbnailOptions = SystemEntryRef & {
  readonly relativePath: string;
  readonly size?: ThumbnailSize;
};

export interface SaveThumbnailOptions extends ThumbnailOptions {
  readonly png: Uint8Array | ImageHandle;
}

export interface ReadSystemFileTextOptions {
  /** Reject, rather than truncate, if the file exceeds this byte limit (default and maximum: 16 MiB). */
  readonly maxBytes?: number;
}

export interface ReadSystemFileBytesOptions {
  /** Start at this non-negative safe integer byte offset (default: 0). */
  readonly offset?: number;
  /** Read up to this many bytes (default: 4 MiB, maximum: 16 MiB). */
  readonly maxBytes?: number;
}

export interface WatchSystemDirectoryOptions {
  readonly debounceMs?: number;
}

export interface SystemWatchBatch {
  /** Changes to immediate children only. Paths are encoded basenames. */
  readonly events: readonly WatchEvent[];
  /** Some events were lost; refresh the listing. */
  readonly rescan: boolean;
  /** This is the final batch; the watched directory has moved or disappeared. */
  readonly invalidated: boolean;
}

export type OpenExternalTarget = ({ readonly url: string } | SystemEntryRef) & {
  readonly activationToken?: string;
};

type TrashListSpec = { readonly operation: "listTrash" };
interface SystemFilesBinding {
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
}
export interface OutboundSystemDragOptions {
  readonly entries: readonly SystemEntryRef[];
  readonly allowedEffects?: readonly ("copy" | "move")[];
  readonly onEnd?: (result: OutboundDragEndResult) => void;
}
const runtime = globalThis as typeof globalThis & { readonly __zguiServices: SystemFilesBinding };
const dragRuntime = globalThis as typeof globalThis & {
  readonly __zguiDnd: {
    readonly startOutboundSystemDrag: (
      sourceNode: NativeNode,
      options: OutboundSystemDragOptions,
    ) => DragHandle;
  };
};

function ownedDirectory<T extends SystemDirHandle>(directory: T): T {
  if (getOwner()) onCleanup(() => directory.close());
  return directory;
}

function ownedDirectoryRequest<T extends SystemDirHandle | null>(
  request: HostRequest<T>,
): HostRequest<T> {
  if (getOwner()) {
    let disposed = false;
    let directory: T | undefined;
    void request.promise.then(
      handle => {
        directory = handle;
        if (disposed) handle?.close();
      },
      () => {},
    );
    onCleanup(() => {
      disposed = true;
      if (directory === undefined) request.cancel();
      else directory?.close();
    });
  }
  return request;
}

/** Open an exact manifest-declared root. A Solid owner closes it on cleanup. */
export function openSystemDirectory(path: string): SystemDirHandle {
  return ownedDirectory(runtime.__zguiServices.openSystemDirectory(path));
}

/** Ask the user to select a root during a live gesture. */
export function openSystemDirectoryDialog(
  options?: OpenDirectoryDialogOptions,
): HostRequest<SystemDirHandle | null> {
  return ownedDirectoryRequest(runtime.__zguiServices.openSystemDirectoryDialog(options));
}

/** Redeem a read-only directory from an accepted external drop, not a workspace handle. */
export function openDroppedSystemDirectory(
  directory: Pick<DirHandle, "kind" | "name" | "mode" | "close">,
): SystemDirHandle {
  return ownedDirectory(runtime.__zguiServices.openDroppedSystemDirectory(directory));
}

/** Persist a user-authorized directory, not a manifest root or a single dropped file. */
export function persistSystemGrant(handle: SystemDirHandle): HostRequest<GrantToken> {
  return runtime.__zguiServices.persistSystemGrant(handle);
}

/** Restore system-dir authority without promoting workspace grants. */
export function restoreSystemGrant(token: GrantToken): HostRequest<SystemDirHandle> {
  return ownedDirectoryRequest(runtime.__zguiServices.restoreSystemGrant(token));
}

/** Start background work. With no conflict handler, a collision cancels the job. */
export function startFileJob(spec: RenameSpec, options?: FileJobOptions): HostRequest<RenameReport>;
export function startFileJob(
  spec: Exclude<FileJobSpec, RenameSpec>,
  options?: FileJobOptions,
): HostRequest<void>;
export function startFileJob(
  spec: FileJobSpec,
  options?: FileJobOptions,
): HostRequest<void | RenameReport>;
export function startFileJob(spec: TrashListSpec): HostRequest<readonly TrashEntry[]>;
export function startFileJob(
  spec: FileJobSpec | TrashListSpec,
  options?: FileJobOptions,
): HostRequest<void | readonly TrashEntry[] | RenameReport> {
  return runtime.__zguiServices.startFileJob(spec, options);
}

/** Rename entries within one writable parent, supporting swaps and cycles. */
export function startRenameJob(
  directory: SystemEntryRef,
  items: readonly RenameItem[],
  options?: FileJobOptions,
): HostRequest<RenameReport> {
  return startFileJob({ operation: "rename", directory, items }, options);
}

/** List Trash entries whose original locations lie within active system roots. */
export function listTrash(): HostRequest<readonly TrashEntry[]> {
  return startFileJob({ operation: "listTrash" });
}

/** Inventory mounted local, removable and user-space volumes. */
export function listVolumes(): HostRequest<readonly SystemVolume[]> {
  return runtime.__zguiServices.listVolumes();
}

/** Deliver the initial volume inventory and later changes. A Solid owner stops watching on cleanup. */
export function watchVolumes(callback: (volumes: readonly SystemVolume[]) => void): () => void {
  const stop = runtime.__zguiServices.watchVolumes(callback);
  if (getOwner()) onCleanup(stop);
  return stop;
}

/** Load an existing fresh thumbnail, or return null on a cache miss. Release a hit when no longer needed. */
export function loadCachedThumbnail(options: ThumbnailOptions): HostRequest<ImageHandle | null> {
  return runtime.__zguiServices.loadCachedThumbnail(options);
}

/** Atomically publish a Freedesktop thumbnail for a readable regular file. */
export function saveCachedThumbnail(options: SaveThumbnailOptions): HostRequest<void> {
  return runtime.__zguiServices.saveCachedThumbnail(options);
}

/** Read a regular file as strict UTF-8. Rejects invalid UTF-8 and oversized input. */
export function readSystemFileText(
  entry: SystemEntryRef,
  options?: ReadSystemFileTextOptions,
): HostRequest<string> {
  return runtime.__zguiServices.readSystemFileText(entry, options);
}

/** Read a bounded byte range; EOF may shorten the result. */
export function readSystemFileBytes(
  entry: SystemEntryRef,
  options?: ReadSystemFileBytesOptions,
): HostRequest<Uint8Array> {
  return runtime.__zguiServices.readSystemFileBytes(entry, options);
}

/** Read and register an encoded image up to 8 MiB. Release the handle when finished. */
export function registerSystemImage(entry: SystemEntryRef): HostRequest<ImageHandle> {
  return runtime.__zguiServices.registerSystemImage(entry);
}

/** Cancel or release on Solid owner cleanup; resolves to null if disposed before delivery. */
export function loadSystemImage(entry: SystemEntryRef): Promise<ImageHandle | null> {
  return ownedRead(registerSystemImage(entry), handle => handle.release());
}

/** Watch a listable directory non-recursively. Closing the handle or owner stops delivery. */
export function watchSystemDirectory(
  dir: SystemDirHandle,
  options: WatchSystemDirectoryOptions | undefined,
  callback: (batch: SystemWatchBatch) => void,
): () => void {
  const stop = runtime.__zguiServices.watchSystemDirectory(dir, options, callback);
  if (getOwner()) onCleanup(stop);
  return stop;
}

/** Ask the system handler to open a granted entry or HTTP(S)/mailto URL. Requires a gesture or token. */
export function openExternal(target: OpenExternalTarget): HostRequest<void> {
  return runtime.__zguiServices.openExternal(target);
}

/** Offer authorized paths during a live pointer/touch press without reading file contents. */
export function startOutboundSystemDrag(
  sourceNode: NativeNode,
  options: OutboundSystemDragOptions,
): DragHandle {
  const handle = dragRuntime.__zguiDnd.startOutboundSystemDrag(sourceNode, options);
  if (getOwner()) onCleanup(() => handle.cancel());
  return handle;
}

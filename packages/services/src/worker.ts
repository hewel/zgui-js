import type { ImageHandle } from "./index.js";
import { host, owned } from "./lifecycle.js";

/** Error payload reported by an isolated compute worker. */
export interface WorkerErrorEvent {
  readonly code: string;
  readonly message: string;
}

/**
 * Native raw RGBA8 `ImageHandle` produced by a compute worker via `postImagePixels`.
 * Strictly bound to the producing worker's lifetime: calling `release()` frees it early,
 * and terminating or crashing the worker automatically revokes all remaining handles it produced.
 */
export interface WorkerImageHandle extends ImageHandle {
  readonly kind: "imageHandle";
  readonly width: number;
  readonly height: number;
}

/** Options for spawning a manifest-declared compute worker. */
export interface WorkerOptions {
  /**
   * Per-worker QuickJS heap cap in bytes
   * (256 KiB..=64 MiB in standard profile, up to 128 MiB in extended profile; default 32 MiB).
   */
  readonly maxHeapBytes?: number | undefined;
  /** Optional message listener registered before the worker starts executing. */
  readonly onMessage?: ((payload: unknown) => void) | undefined;
  /** Optional error listener registered before the worker starts executing. */
  readonly onError?: ((error: WorkerErrorEvent) => void) | undefined;
}

/** Handle to an isolated background JavaScript compute worker. */
export interface WorkerHandle {
  /**
   * Post a bounded plain JSON value (<= 64 KiB, depth <= 32) or binary `Uint8Array`
   * (<= 4 MiB in standard profile, <= 16 MiB in extended profile) to the worker.
   */
  postMessage(payload: unknown): void;
  /**
   * Subscribe to messages posted by the worker: plain JSON values, binary `Uint8Array`
   * payloads, or worker-lifetime-bound `WorkerImageHandle`s emitted via `postImagePixels`.
   */
  onMessage(handler: (payload: unknown) => void): () => void;
  /** Subscribe to worker execution, timeout, OOM, or mailbox errors. */
  onError(handler: (error: WorkerErrorEvent) => void): () => void;
  /**
   * Immediately close admission, interrupt execution, discard late replies, and revoke
   * any native `WorkerImageHandle`s still owned by this worker.
   */
  terminate(): void;
  /** Whether this worker handle has been terminated. */
  readonly terminated: boolean;
}

/**
 * Spawn an isolated background JavaScript compute worker declared in `package.json` `zgui.workers`.
 * Automatically terminates on Solid owner cleanup when called inside an owner scope.
 */
export function spawnWorker(name: string, options?: WorkerOptions): WorkerHandle {
  const native = host().spawnWorker(name, options);
  let closed = false;
  const terminate = (): void => {
    if (closed) return;
    closed = true;
    native.terminate();
  };
  return owned(
    {
      postMessage(payload: unknown): void {
        native.postMessage(payload);
      },
      onMessage(handler: (payload: unknown) => void): () => void {
        return native.onMessage(handler);
      },
      onError(handler: (error: WorkerErrorEvent) => void): () => void {
        return native.onError(handler);
      },
      terminate,
      get terminated(): boolean {
        return closed || native.isTerminated();
      },
    },
    handle => handle.terminate(),
  );
}

import { getOwner, onCleanup } from "#solid";
import type { HostRequest } from "./index.js";

/** Dispose a resource even if its request resolves just before the owner is cleaned up. */
export function ownedRead<T>(request: HostRequest<T | null>, dispose: (value: T) => void) {
  if (!getOwner()) return request.promise;
  let disposed = false;
  let value: T | null = null;
  onCleanup(() => {
    disposed = true;
    request.cancel();
    if (value !== null) {
      dispose(value);
      value = null;
    }
  });
  return request.promise.then(
    result => {
      if (disposed) {
        if (result !== null) dispose(result);
        return null;
      }
      value = result;
      return result;
    },
    (reason: unknown) => {
      if (disposed && reason instanceof Error && "code" in reason && reason.code === "Cancelled") {
        return null;
      }
      throw reason;
    },
  );
}

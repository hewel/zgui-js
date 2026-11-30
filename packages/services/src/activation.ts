import type { DroppedSystemEntry } from "@hewel/zgui/dnd";
import { host, owned } from "./lifecycle.js";

export interface ActivationInfo {
  readonly args: readonly string[];
  readonly cwd: string | null;
  /** Existing path operands, scoped like external drops. Close each entry's directory when done. */
  readonly systemEntries: readonly DroppedSystemEntry[];
}

/** Read the cold launch arguments and working directory from an active session. */
export function getInitialActivation(): ActivationInfo {
  return host().getInitialActivation();
}

/** Subscribe to later invocations. Cleanup is automatic when called under a Solid owner. */
export function onActivation(handler: (info: ActivationInfo) => void): () => void {
  return owned(host().onActivation(handler));
}

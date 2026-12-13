import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const checkoutRoot = fileURLToPath(new URL("../../../", import.meta.url));
export const ibexRevisionPath = "vendor/ibex/REVISION";
export const packagedSdkRoot = fileURLToPath(new URL("../sdk", import.meta.url));
export const workspaceRoot =
  import.meta.dir === path.join(checkoutRoot, "packages/build/src") &&
  existsSync(path.join(checkoutRoot, "Cargo.toml"))
    ? checkoutRoot
    : packagedSdkRoot;

export function readIbexRevision(root = workspaceRoot): string {
  const revision = readFileSync(path.join(root, ibexRevisionPath), "utf8").trim();
  if (!/^[a-f0-9]{40}$/.test(revision)) {
    throw new Error(`${ibexRevisionPath} must contain a full Ibex Git revision`);
  }
  return revision;
}

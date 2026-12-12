// Keep the sibling checkout out of the normal workspace, even during Cargo resolution.
// Build the same host sources, patches, profiles and locked baseline into a second binary.
import { $ } from "bun";
import path from "node:path";

const root = path.resolve(import.meta.dir, "../..");
const out = path.join(root, "target/ibex-host");
const manifest = path.join(out, "Cargo.toml");
const workspace = await Bun.file(path.join(root, "Cargo.toml")).text();
const host = await Bun.file(path.join(root, "crates/zgui-host/Cargo.toml")).text();
const shared = workspace.slice(workspace.indexOf("[workspace.package]"));
const pkg = host.split("[dev-dependencies]")[0];
const toml = `${pkg
  .replace(
    'name = "zgui-host"',
    'name = "zgui-host-ibex"\nbuild = "../../crates/zgui-host/build.rs"',
  )
  .replace('path = "../zgui-static-core"', 'path = "../../crates/zgui-static-core"')
  .replace(
    "[dependencies]",
    `[dependencies]
ibex-compile = { path = "../../../js-runtime/ibex/crates/ibex-compile" }
ibex-value = { path = "../../../js-runtime/ibex/crates/ibex-value" }
ibex-vm = { path = "../../../js-runtime/ibex/crates/ibex-vm" }
ibex-web-core = { path = "../../../js-runtime/ibex/crates/ibex-web-core" }`,
  )}
[[bin]]
name = "zgui-host-ibex"
path = "../../crates/zgui-host/src/main.rs"

[features]
default = ["ibex"]
ibex = ["ui-bridge/ibex"]

[workspace]
resolver = "3"
${shared.replaceAll('path = "', 'path = "../../')}`;
await Bun.write(manifest, toml);
await Bun.write(path.join(out, "Cargo.lock"), Bun.file(path.join(root, "Cargo.lock")));
const target = path.join(root, "target");
await $`cargo build -j 6 --release --locked --offline -p zgui-host`.cwd(root);
const ibex = Bun.TOML.parse(
  await Bun.file(path.join(root, "../js-runtime/ibex/Cargo.toml")).text(),
);
await $`cargo build -j 6 --release --offline --manifest-path ${manifest} --target-dir ${target}`
  .cwd(root)
  .env({ ...process.env, IBEX_VM_VERSION: ibex.workspace.package.version });

# Release and consumer verification guide

This guide describes how to publish the six lockstep `zgui-js` npm packages and how to test unpublished changes from an external consumer repository.

## Published package matrix

All six public packages publish in lockstep at the exact SemVer version in root `package.json` and `Cargo.toml` (`[workspace.package].version`).

1. `@hewel/zgui` (`packages/ui`)
2. `@hewel/zgui-services` (`packages/services`)
3. `@hewel/zgui-build` (`packages/build`)
4. `@hewel/zgui-host-linux-x64` (`packages/host-linux-x64`, built on `ubuntu-24.04` `x86_64` with `"libc": ["glibc"]`, glibc `>= 2.39`)
5. `@hewel/zgui-cli` (`packages/cli`, bundling read-only `inspector-bundle/` and referencing `@hewel/zgui-host-linux-x64` in `optionalDependencies`)
6. `create-zgui-js` (`packages/create-zgui-js`)

`@hewel/zgui-host-linux-arm64` remains `"private": true` until Linux arm64 release binaries are built and verified.

Every published tarball includes `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`. `zgui-js package` copies all three files into `<out>/licenses/` and records them in `package-manifest.json`.

## Cut a release

Before tagging a release, run an optional cloud dry run on `main` to test the full `ubuntu-24.04` build, `ldd` audit, isolated install verification, and dry-run publish with zero publish credentials:

```sh
gh workflow run release.yml --ref main -f mode=dry-run
```

To cut and publish a release:

1. Bump root `package.json`, all workspace packages, `Cargo.toml`, and `Cargo.lock` in lockstep:

```sh
bun run release:version -- --set 0.2.0
```

2. Refresh `bun.lock` and rebuild SDK `dist/` outputs:

```sh
bun install
bun run build:packages
```

3. Run the release preflight check and the full repository check gate (inside `shell.nix` on Nix hosts):

```sh
bun run release:check -- --tag v0.2.0
bun run check
```

4. Update `CHANGELOG.md`, commit, tag, and push:

```sh
git commit -am "chore(release): v0.2.0"
git tag v0.2.0
git push origin main v0.2.0
```

Pushing a `v*` tag triggers `.github/workflows/release.yml`:

1. `verify-rust-and-vendor` runs workspace Rust tests, Clippy, and all vendored crate suites on `ubuntu-24.04`.
2. `build-and-verify-linux-x64` checks version lockstep, runs JS formatting, lint, typecheck, and build tests, builds release `zgui-host` and `zgui-static-render`, audits both binaries with `ldd`, packs and verifies all six tarballs, and uploads `release-artifacts`.
3. `verify-installed-release` runs `tools/verify-release-artifacts.ts` on a clean Rust-free `ubuntu-24.04` runner over an in-process HTTP registry, installs via `bun install --linker isolated`, and verifies `create-zgui-js`, `doctor`, the default source `build`, the default IBC `package` and its headless launcher, headless Lavapipe Vulkan `preview`, `smoke`, `inspect --ui`, `oxlint`, `tsrs`, and `tsc`.
4. `publish-oidc` publishes the exact verified tarballs from `release-artifacts` using OIDC `--provenance` with zero static npm tokens.

Prerelease tags such as `v0.2.0-rc.1` publish under their prerelease dist-tag (`rc`, `beta`, `alpha`, or `next`) and cannot publish to `latest`.

## Publish a canary prerelease from `main`

To give downstream consumers (such as `z-shell` and its CI) fresh prebuilt packages and `zgui-host` binaries without editing `CHANGELOG.md`, committing a version bump, or cutting a formal `vX.Y.Z` tag:

```sh
gh workflow run release.yml --ref main -f mode=canary
```

What `mode=canary` does:

1. Runs strictly on `refs/heads/main`, skips the redundant `verify-rust-and-vendor` job (already covered by `ci.yml`), and keeps the full `build-and-verify-linux-x64` and `verify-installed-release` verification gates.
2. Temporarily stamps all workspace packages, `Cargo.toml`, and `Cargo.lock` inside the runner with `bun tools/release.ts version --canary --sha "$GITHUB_SHA"` (producing `<nextPatch>-canary.<UTC_YYYYMMDDHHMMSS>.g<shortsha>`, valid in both Cargo and npm SemVer) and refreshes `bun.lock` offline.
3. Publishes the verified tarballs via OIDC `--provenance` with `--expect-channel canary --tag canary`, leaving `latest` untouched.

> **One-time GitHub Environment setup:** The `npm-release` environment must allow branch `main` alongside tag pattern `v*` under **Settings > Environments > `npm-release` > Deployment branches and tags** so `publish-oidc` is permitted to run on `main`. `publish-oidc` still rejects stable releases on `main` (`--expect-channel canary`) and `tools/release.ts publish` always refuses prereleases on `latest`.

## Resume a partial publish failure

If `publish-oidc` stops partway through publishing:

1. Do not rebuild fresh tarballs for the same version. Reuse the exact `release-artifacts` bundle and `release-manifest.json` from the failed workflow run.
2. Re-run only the failed job:

```sh
gh run rerun <run-id> --failed
```

3. `tools/release.ts publish` checks each package's remote `dist.integrity` (`sha512-...`). Matching tarballs log `SKIP`. Any integrity mismatch aborts immediately so published bytes are never overwritten. Bump to a new patch version if the package contents must change.

## Onboard a new public package (OIDC bootstrap)

Initial bootstrap for the six current packages is complete. Use this procedure only when onboarding a brand-new public package such as `@hewel/zgui-host-linux-arm64`:

1. Create a short-lived npm Granular Access Token with **All packages**, **Read and write (publish and stage)**, and **Bypass two-factor authentication (2FA)** checked. Store it as `NPM_TOKEN` inside the `npm-bootstrap` GitHub Environment only.
2. Push tag `vX.Y.Z`, cancel the automatic `push` workflow run so it releases the concurrency lock, and dispatch bootstrap mode:

```sh
gh workflow run release.yml --ref vX.Y.Z -f mode=bootstrap
```

3. On npmjs.org, open **Settings > Publishing access > Trusted Publisher** for the new package and bind organization `hewel`, repository `zgui-js`, workflow `release.yml`, and environment `npm-release`.
4. Require two-factor authentication and disallow tokens on the package, revoke the temporary token on npmjs.org, and delete `NPM_TOKEN` from `npm-bootstrap`:

```sh
gh secret delete NPM_TOKEN --env npm-bootstrap
```

## Test unpublished changes from an external consumer repo

### Local two-repo edit loop

1. In your `zgui-js` checkout, run `bun install --frozen-lockfile`.
2. In the consumer repository, point `@hewel/zgui` and `@hewel/zgui-services` (plus `@hewel/zgui-build` if called programmatically) to `link:../zgui-js/packages/<pkg>` in every workspace `package.json` that declares them, then run `bun install`. Leave `@hewel/zgui-cli` installed from npm or invoke `bun ../zgui-js/packages/cli/src/cli.ts` directly. Keep local `link:` and lockfile edits uncommitted.
3. Pass `--host-root ../zgui-js` or `--host-executable` to select your local Rust host. Run `zgui-js doctor --json` to verify the active executable.
4. Import Solid APIs only through `@hewel/zgui`. If a dependency bare-imports a second `solid-js` copy, the compiler rejects the duplicate graph. Use `.tgz` snapshots instead of weakening singleton validation.

### Pre-release `.tgz` snapshot testing

- To pack SDK packages only, run `bun pm pack --filename /tmp/zgui-local/zgui.tgz` inside `packages/ui` (and `packages/services` as needed).
- To pack the full six-package matrix, build both binaries and run `release:pack`:

```sh
cargo build -p zgui-host -p zgui-static-render
bun run release:pack -- --out /tmp/zgui-local --host-binary ./target/debug/zgui-host
```

Point consumer dependencies or overrides to the generated `.tgz` files. Use distinct filenames or `bun install --force` when repacking the same SemVer version.

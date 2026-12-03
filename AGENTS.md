# zgui-js agent guide

## Environment rules

- **Nix Linux shell.** On Nix-only hosts, enter [`shell.nix`](shell.nix) once per session before running Rust builds, `test:vendor`, or headless preview tests so `pkg-config`, native libraries, and `VK_DRIVER_FILES` match. Run pure JS checks (`fmt:check`, `lint`, `typecheck`, `test:build`) directly with `bun`.
- **Full repository check.** Run `bun run check` to execute `fmt:check`, `lint`, `typecheck`, `test:build`, `test:rust`, and `test:vendor`. Scope vendor tests with `bun run test:vendor <crate>` or typechecks with `bun run typecheck --app <name>`.
- **Serial preview runs.** Never overlap multiple `tests/preview/*.test.mjs` processes on software `llvmpipe`. CPU contention triggers `E_WATCHDOG` failures. Use `preview/profiles/functional.json` for heavy debug-binary functional checks and keep `preview/profiles/default.json` for timing gates.
- **New workspace packages or apps.** When you add a package under `packages/` or an app under `apps/`, update `package.json` `workspaces`, `.gitignore`, `.oxlintrc.json`, and [`docs/specs/architecture.md`](docs/specs/architecture.md). `packages/build/src/typecheck.ts` discovers tsconfigs automatically.

## Where to read first

- **SDK and CLI quick reference:** read [`llms.txt`](llms.txt) when writing app code, CLI commands, or public exports.
- **Architecture and crate layout:** read [`docs/specs/architecture.md`](docs/specs/architecture.md) and [`vendor/README.md`](vendor/README.md) before searching for Rust or JS code.
- **End-state specifications:** read [`docs/specs/runtime-and-build.md`](docs/specs/runtime-and-build.md), [`docs/specs/ui-and-styling.md`](docs/specs/ui-and-styling.md), [`docs/specs/shell-and-services.md`](docs/specs/shell-and-services.md), [`docs/specs/preview.md`](docs/specs/preview.md), and [`docs/specs/release.md`](docs/specs/release.md).
- **Coding standards and vocabulary:** read [`CODING_STANDARDS.md`](CODING_STANDARDS.md) and [`GLOSSARY.md`](GLOSSARY.md).
- **Issue tracker conventions:** read [`docs/agents/issue-tracker.md`](docs/agents/issue-tracker.md), [`docs/agents/triage-labels.md`](docs/agents/triage-labels.md), and [`docs/agents/domain.md`](docs/agents/domain.md).

# Tiered Resource Profiles, Native Payload Decoding, and QuickJS High-Water Memory Contracts

**Status:** accepted

`crates/js-runtime` initially fixed `RuntimeLimits::default()` at a single global `64 MiB` QuickJS allocator ceiling (`memory_limit_bytes`) and `1 MiB` stack (`stack_limit_bytes`), which `ADR-0009` also cited as a guardrail keeping codecs and timezone tables out of JavaScript. Auditing the locked QuickJS-NG (`64`-bit non-NaN-boxed) allocator against Waves `1`–`4` (`@hewel/zgui-services`, `compute_worker`, `VerifiedOverlay` shell extensions, and `.qjsb` packaging) exposed four concrete contradictions:

1. **Premature cycle-GC OOM cliff:** QuickJS-NG resets `malloc_gc_threshold` to `1.5 × malloc_size` after each automatic cycle collection and fails closed inside `js_malloc_rt` at `malloc_limit` without running `JS_RunGC`. Once live objects and Solid reactive owner cycles cross ~`43 MiB`, ~`20 MiB` of collectable cyclic garbage can trigger an uncatchable `InternalError: out of memory` that retires the entire `Session`.
2. **Service-seam amplification vs. documented caps:** Pure-JS chunk concatenation and UTF-8 decoding in `packages/services/src/network.ts` and `crates/js-runtime/src/web_text.js` amplify payloads `3x`–`8x` in UTF-16 `JSString` and object allocations, making HTTP's documented `16 MiB` default (`64 MiB` ceiling) fail with OOM or hit the `100 ms` turn deadline, while `crates/zgui-host/src/work/network.rs` (`8 MiB`) diverges from `crates/host-services/src/network/http.rs` (`16 MiB`) on request bodies.
3. **Role collision and worker inversion:** Tiny utilities (`counter` uses ~`600 KiB` JS heap), `100,000`-node local workbenches (`md-editor`, `z-files` + `@z-apps/previewer`), and multi-extension Wayland shells (`VerifiedOverlay` sharing one `JsRuntime`) all share one unconfigurable `64 MiB` ceiling, while background compute workers (`crates/host-services/src/compute_worker.rs`) are clamped to `16 MiB` per worker (`32 MiB` session aggregate, `512 KiB` JS stack) on `2 MiB` default OS thread stacks.
4. **Bytecode source duplication and compile limits:** `.qjsb` emission retains raw JS source in heap (`strip_source: false`) even though stack remapping uses sidecar source maps, and `compile_module_bytecode_in_dir` vs. `compile_verified_module_bytecode` apply inconsistent compile-time limits.

We will replace the flat ceiling with a base-package **Resource profile**, native boundary decoding, and engine high-water GC hygiene while preserving `ADR-0009`'s rule that heavy codecs, media buffers (`Image handle`, `Frame stream`), and stateful daemons stay outside the JavaScript heap:

1. **Two-tier `resourceProfile` outside `capabilities` (`packages/build` + `crates/zgui-host`):**
   - Add an optional top-level `resourceProfile` (`"standard"` default | `"extended"`) to `package.json` `zgui` and sealed `Manifest` (sibling to `window`, `workers`, and `capabilities`, never inside `Capabilities`).
   - Only the base package owns `resourceProfile`; `VerifiedOverlay` extension manifests cannot escalate it. Changing `resourceProfile` invalidates `Package::is_css_only_successor` so dev reload recreates the `Session`.
   - Expose symmetric host overrides (`--max-js-heap-bytes` on `zgui-host` and `maxJsHeapBytes` in `preview` profiles, matching `--max-js-stack-bytes` / `maxJsStackBytes`) and surface `jsMemoryLimitBytes` in both `--dev-inspect` (and Inspector UI) and `preview` `metrics.json` (resealing `preview/baselines/counter`).
   - Dogfood `"extended"` in-repo on `apps/examples/md-editor` and `apps/examples/workspace`, keeping `counter`, `gallery`, `sysmon`, `inspector`, and other examples on `"standard"`.
2. **Concrete memory and stack budgets (`crates/js-runtime` + `crates/host-services` + `crates/zgui-host`):**
   - `standard` (default): UI `JsRuntime` heap `64 MiB`, UI JS stack `1 MiB`; compute worker default heap `32 MiB`, per-worker ceiling `64 MiB`, session-wide worker heap budget `64 MiB`.
   - `extended`: UI `JsRuntime` heap `256 MiB`, UI JS stack `2 MiB`; compute worker default heap `32 MiB`, per-worker ceiling `128 MiB`, session-wide worker heap budget `256 MiB`.
   - Keep `stack_limit_bytes` independent of `cfg!(debug_assertions)` so `preview` `metrics.json` stays deterministic across debug and release builds. Raise `WORKER_STACK_BYTES` from `512 KiB` to `1 MiB` and explicitly configure `.stack_size(4 * 1024 * 1024)` on live worker OS threads so unoptimized debug Rust frames plus QuickJS C frames cannot hit OS guard pages.
3. **Native UTF-8 / HTTP body assembly and streaming vs. whole-body limits (`crates/js-runtime` + `crates/zgui-host` + `@hewel/zgui-services`):**
   - Back `TextDecoder` and `HttpResponse.{bytes,text,json}` with Rust native accumulation and UTF-8 decoding (feeding `Ctx::json_parse` directly from Rust UTF-8 bytes without an intermediate `JSString`).
   - Retain `MAX_RESPONSE_BYTES = 64 MiB` strictly for incremental `readChunk()` streaming, cap whole-body `.bytes()` / `.text()` / `.json()` materialization at `16 MiB` (`DEFAULT_MAX_RESPONSE_BYTES`, failing fast with `E_LIMIT` and directing callers to `readChunk()`), and unify `MAX_REQUEST_BODY_BYTES` at `16 MiB` across `host-services` and `zgui-host`.
4. **High-water cycle-GC clamping and lean `.qjsb` compilation (`crates/js-runtime`):**
   - At turn and job-pump exit, inspect QuickJS's auto-updated GC threshold in `O(1)` and clamp it below `memory_limit_bytes` (e.g. `85%` high-water mark) so `1.5x` threshold growth never suppresses cycle collection before `malloc_limit`, and retry once after `run_gc()` when a host-to-JS bulk `TypedArray` or `String` allocation fails.
   - Switch `.qjsb` emission to `strip_source: true` while retaining `strip_debug: false` for accurate line/column stack traces, and bound both `compile_module_bytecode_in_dir` and `compile_verified_module_bytecode` to the `extended` ceiling (`256 MiB` heap / `2 MiB` stack) so AST construction up to `16 MiB` modules does not OOM during compilation.

## Considered Options

- **Raise `RuntimeLimits::default()` to a single global `256–512 MiB` fuse without profiles:** Rejected because keeping `standard` at `64 MiB` preserves tight memory discipline for small tools and widgets (`ADR-0009`) while `"extended"` explicitly documents and budgets workbench and multi-extension shell scale.
- **Allow arbitrary numeric byte declarations in `zgui.capabilities`:** Rejected because execution sizing is not external host authority (`Capability`), should not let `VerifiedOverlay` escalate host memory, and discrete tiers prevent cargo-culted byte constants while scaling UI heap, stack, and worker pools coherently.
- **Scale `RuntimeLimits::default().stack_limit_bytes` under `cfg!(debug_assertions)`:** Rejected because `preview` seals `jsStackLimitBytes` into baseline `metrics.json`; build-mode-dependent defaults would make debug and release `zgui-host` binaries produce divergent preview artifacts.
- **Lower HTTP `MAX_RESPONSE_BYTES` globally from `64 MiB` to `16 MiB`:** Rejected because pull-driven `readChunk()` streams `<= 256 KiB` chunks safely within `64 MiB`; capping only whole-body `.bytes()` / `.text()` / `.json()` at `16 MiB` eliminates OOMs without breaking streaming consumers.

## Consequences

- `GLOSSARY.md` defines **Resource profile** separately from **Capability** and **Grant**, and this ADR refines `ADR-0009`'s fixed-`64 MiB` wording into the `standard` (`64 MiB`) / `extended` (`256 MiB`) model.
- `Manifest` schema, `@hewel/zgui-build`, `@hewel/zgui-services`, `crates/js-runtime`, `crates/host-services`, `crates/zgui-host`, `llms.txt`, and `preview/baselines/counter` (`jsMemoryLimitBytes`) will update together when implemented.

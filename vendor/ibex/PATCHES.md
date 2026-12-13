# Local Ibex patches

Upstream: [expo/ibex](https://github.com/expo/ibex/tree/268e3c896c5f43aaaef7de769fb6caf51cadbe67), [MIT](LICENSE). [REVISION](REVISION) pins `268e3c896c5f43aaaef7de769fb6caf51cadbe67`; `5bfe12b` is the local import. Paths below are relative to `crates/`. Run commands from the repository root with `CC=clang`.

None of these patches changes the IBC wire format. Changing engine sources still changes the patch fingerprint in `engineAbi`: rebuild sealed bytecode and do not reuse old cache entries.

## `88513b0` — Verify once and streamline calls

- Files: `ibex-bc/src/verify.rs`, `ibex-compile/src/{host_module,lib}.rs`, `ibex-vm/src/{fuel,inspect_hooks,modules_rt,vm,vm_exec}.rs`.
- Whole-module verification rejects invalid cold closures before execution without rechecking nested functions at first call. Closure arguments move directly into traced frames; native and proxy calls retain handle scopes. Per-module feedback supports profiling.
- ABI: Rust compiler and loader APIs carry `CheckedModule`, `VerifiedModule` and `ModuleInput` instead of treating arbitrary bytes as verified. Remove when upstream provides equivalent verification reuse, GC-safe calls and module feedback, and host callers have migrated.
- Gate: `cargo test -p js-runtime --offline --lib --test integration -- reentrant_closure package_verification code_cache`.

## `3eb5f3c` — Local Date rules

- Files: `ibex-vm/src/{date,host}.rs`.
- A single fixed offset cannot handle historical changes or daylight-saving gaps and folds. Date uses separate host callbacks for instants and local civil times; preview and preflight retain UTC.
- ABI: adds `HostTimeZone` and `HostEnv.time_zone`. Remove when upstream can resolve both directions with equivalent gap/fold behavior and deterministic overrides.
- Gate: `cargo test -p zgui-host --offline --test cli_flags -- live_date preflight_date`.

## `bc9611b` — Native Intl defaults and time zones

- Files: `ibex-intl/src/lib.rs`, `ibex-vm/src/{host,intl_bridge}.rs`.
- Resolve named-zone offsets at the formatted instant, preserve the zone across formatter cache eviction and share the host clock with Date. UI and workers can use desktop defaults or deterministic preview settings.
- ABI: adds `NamedTimeZone`, `TimeZoneResolver` and `HostEnv.intl_time_zone`; formatter reconstruction takes a resolver. Remove when upstream supports these defaults, clock and zone rules across cache rebuilds.
- Gate: `cargo test -p zgui-host --offline --test cli_flags -- intl_uses_desktop`.

## `a5322b2` — Root Intl reads and preserve exceptions (P0-1)

- File: `ibex-vm/src/intl_bridge.rs`.
- Root receivers, options, locales and temporary strings across moving GC and unwind roots on allocation failure. Stop at the first throwing getter, proxy trap or coercion. Check deadlines and bound locale lists to 1,024 entries.
- ABI: internal bridge change; JS observes original exceptions and bounded traversal. Remove when upstream passes moving-GC, abrupt-completion, deadline and OOM cleanup tests with equivalent bounds.
- Gates: `bun run test:vendor ibex` and `IBEX_GC_STRESS=1 IBEX_C_ASSERTS=1 cargo test -q -p js-runtime --offline --test integration -- intl`.

## `8910beb` — Active-frame collection and cancellation (P0-2)

- Files: `ibex-vm/src/{fuel,interrupt,vm}.rs`.
- Reclaim dead buffers during code admission with synchronized active frames, reject paused dispatch and clear stale paused pointers on unwind. Share cancellation with compilation and verification so interruption takes precedence over syntax and bytecode errors.
- ABI: exposes `InterruptHandle::cancel_flag`; synchronized collection stays internal and public major collection remains idle-only. Remove when upstream provides safe active-frame reclamation and cancellation through the full load path.
- Gate: `IBEX_GC_STRESS=1 IBEX_C_ASSERTS=1 cargo test -q -p js-runtime --offline --test integration -- active_code_loads interruption_preempts`.

## Module memory accounting (P1-2)

- Files: `ibex-vm/src/{aux_budget,fuel,modules_rt,vm}.rs`.
- Charge bytecode and module tables at admission, then literal backing storage and inline caches on first use. Expose the three module sub-attributions without adding them again to heap usage.
- Gate: `bun run test:vendor ibex` and `cargo test -q -p js-runtime --offline --lib --test integration`.

## WeakRef job retention (P1-3)

- Files: `ibex-vm/src/{aux_budget,realm_template_reset,vm,vm_config,weakref}.rs`.
- JavaScript WeakRef creation and successful dereference keep targets live through moving collections until the host ends the job. Charge the root storage to the VM budget. Native weak handles remain weak throughout.
- Gate: `bun run test:vendor ibex` and `IBEX_GC_STRESS=1 IBEX_C_ASSERTS=1 cargo test -q -p js-runtime --offline --test integration -- weak finalization intl`.

## Weak collection compaction

- Files: `ibex-heap/src/gc_snapshot.rs`, `ibex-vm/src/{collections,collection_hash}.rs`.
- Discard the WeakMap and WeakSet hash index when GC compacts entries. Buckets refer to physical slots, which can shift even when all surviving keys stay at the same address. Growth copies the live length after any collection triggered by allocation.
- Gates: `bun run test:vendor ibex` and `IBEX_GC_STRESS=1 IBEX_C_ASSERTS=1 cargo test -q -p js-runtime --offline --lib --test integration -- weak finalization`.

## Configurable call frames (P1-4)

- File: `ibex-vm/src/vm.rs`.
- Keep the 4,096-frame default but allow explicit budgets up to 16,384 frames. The Extended profile needs 8,192. Dispatch bounds calls by the allocated frame and register end pointers; the register stack stays at 65,536 slots.
- Gates: `bun run test:vendor ibex` and `cargo test -p js-runtime --offline --test integration lightweight_recursion`.

## Guest dynamic code (P1-5)

- File: `ibex-vm/src/builtins_extra_ops.rs`.
- `eval` previously ignored `allow_eval` outside lockdown. Direct and indirect `eval` and all `Function` constructors now throw `TypeError` unless both permission and a compiler hook are present. Async and generator constructors share `FunctionCtor`.
- Gates: `bun run test:vendor ibex` and `cargo test -p js-runtime --offline --test integration guest_dynamic_code`.

## Checked embedder accessors (P1-7a)

- Files: `ibex-vm/src/{embed,lib}.rs`.
- `ibex_vm::embed` checks tags and cell kinds for intrinsic value, string, promise and buffer access. Local byte borrows stay scoped to the VM; shared views support bounded atomic copies only. Remove when upstream offers equivalent checked access and the host has migrated.
- Gates: `bun run test:vendor ibex` and `cargo test -q -p js-runtime -p host-services -p ui-bridge --offline`.

## Indexed property lookup and `Array.from` atom-leak fix

- Files: `ibex-vm/src/{array_generic,es2024_wave2}.rs`.
- `elem_get` previously interned `idx.to_string()` into `vm.roots.atoms` on every miss against array-like objects such as `{ length: 100_000 }`, permanently leaking atoms and blowing mount budgets. `elem_get` now looks up indices without interning, walking the prototype chain only for exotic indexed cells (`Array`, `TypedArray`, boxed `String`, `Proxy`) like `elem_has`. `builtin_array_from_es2024` reuses `resolve_fast_closure`/`call_iter_cb`, `try_fast_array_write`, a `65,536`-slot initial preallocation cap, and a per-iteration root sub-scope on iterables.
- Gates: `bun run test:vendor ibex` and `cargo test -q -p js-runtime --offline --test integration array_from`.

## Upstream sync checklist

`bun run test:vendor ibex` runs default library tests for every crate except `ibex-compile`, self-contained compiler groups, and host-feature VM and heap tests. Restore the unfiltered compiler suite when upstream's benchmark fixtures are available and its Node and Rust oracles support the emitted bytecode.

1. Compare the pinned upstream tree with the candidate commit. Refresh the vendored crates and license, retaining the standalone workspace and root path dependencies. Record the full upstream SHA in `REVISION` and update the pin here and in the architecture specification.
2. Replay patches in order. For each upstream replacement, migrate callers and run its gate without the local change before dropping it. Record remaining changes here.
3. Review dependency changes and update the root `Cargo.lock` if needed. Run `cargo fetch --locked` and `bun tools/test-vendor.mjs --fetch`. The standalone lockfile is generated locally, not shipped.
4. Run `bun tools/check-vendor-drift.mjs`, `bun test tests/build/vendor-suites.test.mjs`, `bun run test:vendor ibex` and the patch gates above.
5. Verify the new `engineAbi` and rejection of incompatible packages with `cargo test -p js-runtime -p host-services -p ui-bridge -p zgui-host --offline`. Rebuild the host and run `bun test --isolate tests/preview/dev-reload-and-packaging.test.mjs` for bytecode, worker and lazy-import coverage.

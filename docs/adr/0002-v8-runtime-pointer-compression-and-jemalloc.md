---
status: deprecated
---

# V8 158 runtime with pointer compression and static Linux glibc jemalloc

This records the previous engine. See the [Ibex execution model](../specs/runtime-and-build.md#ibex-execution-model) for the current runtime.

`zgui-js` embeds `v8` `158.0.0` with `v8_enable_pointer_compression` instead of QuickJS-NG (`rquickjs`), governs V8 managed heap and `ArrayBuffer` backing stores under one unified per-tier budget (`128 MiB` standard / `256 MiB` extended), and replaces glibc `malloc`/`free` in `crates/zgui-host` on Linux glibc builds with statically linked `tikv-jemallocator` (`unprefixed_malloc_on_supported_platforms`, `malloc_conf = "narenas:4,dirty_decay_ms:1000,muzzy_decay_ms:0"`). Enabling pointer compression in `rusty_v8 158` bundles Chromium's PartitionAlloc libc allocator shim without initializing `ThreadCache`, which caused multi-threaded native allocations across layout, HarfBuzz, Skia, and Vulkan drivers to contend on a global spinlock and incur 3–4x page faults; static unprefixed `jemalloc` evicts `allocator_shim.o` completely while retaining 4-byte compressed V8 pointers and returning dirty pages via `MADV_DONTNEED` without spawning background threads.

## Considered Options

- **Retain QuickJS-NG (`rquickjs`) or adopt an experimental QuickJS JIT.** Avoids V8's virtual-address reservation and binary size, but leaves JS reconciliation, template instantiation, and worker compute on an interpreter or small-ecosystem JIT with weaker ES2022 tooling and profiling.
- **V8 158 without pointer compression.** Avoids the PartitionAlloc libc shim, but increases JS object footprint and cache pressure across long-lived desktop shells.
- **V8 158 with pointer compression and default `rusty_v8` PartitionAlloc shim.** Rejected after profiling showed global spinlock contention and 3–4x page faults on native Rust/C++ threads.
- **Static split between managed JS heap and external `ArrayBuffer` limits.** Rejected because workloads that alternate between JS object graphs and binary buffers hit artificial ceilings while leaving half their budget unused.

## Consequences

- **Code-cache ABI:** Compiled modules use source-inclusive `ZGV8` (`.v8bc`, `v8-codecache-v1`) containers sealed to `engineAbi` (including `:ptrcomp`) and private `.zv8r` host caches (128 MiB LRU, 48 MiB per entry); packages compiled for another engine ABI must be rebuilt.
- **Process ceilings:** System supervisors must enforce resident memory via systemd/cgroup `MemoryMax=` rather than `LimitAS=`, because V8 reserves multi-gigabyte virtual address space for its pointer-compression cage and code ranges without committing those pages.
- **Allocator portability:** Static `jemalloc` applies only under `cfg(all(target_os = "linux", not(target_env = "musl")))` in `crates/zgui-host`; `crates/zgui-static-render` stays completely independent of `v8` (enforced by its dependency boundary test).

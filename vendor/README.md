# Vendored `zgui` patches

All twenty-two vendored `zgui*` crates under `vendor/` come from `zortax/zgui` revision `e5ee44fb3c2bdeaf78364330ff24e8ed62677a18`, keeping their original Apache-2.0 `LICENSE` and `NOTICE` files (plus file-scoped MPL-2.0 in `vendor/zgui-style/src/driver/recalc.rs` and GPL-3.0-or-later in `vendor/zgui-platform-wayland/src/driver/niri-blur-shape-v1.xml`). Two additional standalone crates under `vendor/` (`vendor/cephal` `0.2.0` and `vendor/parley` `0.11.1`, both dual-licensed `Apache-2.0 OR MIT`) carry twin-gated layout and text-shaping fast paths selected via `[patch.crates-io]`. Each crate keeps a standalone manifest excluded from the root Cargo workspace and selected via `[patch."https://github.com/zortax/zgui"]` or `[patch.crates-io]` in `Cargo.toml`.

See [`docs/specs/architecture.md`](../docs/specs/architecture.md) for the crate ownership table. Run all registered vendored suites with `bun run test:vendor` or scope to one crate with `bun run test:vendor <crate>`, and enforce multi-root `[patch]` parity and `src/ext/` upstream drift ceilings with `bun tools/check-vendor-drift.mjs`. Remove a local patch only when an upgraded upstream revision implements its contract and passes its regression gate.

## Ibex JavaScript engine

Ibex is a standalone Cargo workspace, not a `[patch]` fork. The host depends on its crates by path. See [local patches and upgrade checklist](ibex/PATCHES.md). Run `bun tools/test-vendor.mjs --fetch ibex` once to populate the standalone cache, then `bun run test:vendor ibex` for default and host-feature library tests.

`vendor/ibex` contains the runtime, compiler and support crates from [Expo Ibex](https://github.com/expo/ibex) at the commit in [`REVISION`](ibex/REVISION), under its [MIT license](ibex/LICENSE). Cargo builds these local sources; no sibling checkout or downloaded engine binary is required. The host integrates scoped native values, module loading, resource limits and job scheduling. When upgrading, verify the host bytecode ABI, run `cargo test -p js-runtime -p host-services -p ui-bridge -p zgui-host --offline` and run the bytecode, worker and lazy-import scenarios in `tests/preview/dev-reload-and-packaging.test.mjs`.

The host compiler and package loader verify every function, children first where possible, and pass the immutable verified bytes to the VM. Repeating the same checks at first invocation previously traversed nested closures again. Runtime closure calls transfer their inputs directly to the traced frame; native and proxy calls retain their handle scopes. Exercise cold-function rejection and reentrant calls across collection with `cargo test -p js-runtime --offline --lib --test integration`.

## Passive bridge turn batching and strict shared inline blocks

- `zgui-dom`, `zgui-view`, `zgui-view-dom`, and `ui-bridge` add `Document::batch_writes` (`BatchGuard::open_passive`) so `UiBridge::execute_turn` and `BridgeGroup::execute_turn` coalesce mass mutations into one `close_batch()` without scheduling redraws for read-only turns or untouched surfaces.
- `zgui-dom` extends `SharedBlocks` with `strict_by_entries` sharing the same COW address set as `by_text`, so validated `replace_inline_style` blocks up to 8 entries and 512 bytes reuse one `StyleBlock` and skip redundant recascades without letting unvalidated entries bypass strict parsing.
- `crates/zgui-static-render/src/document.rs` calls `layout.recycle()` at the end of `Frame::build` so upstream's thread-local `SYNTHESISED` cache never retains `ComputedStyle` arcs across `prepare` calls.

Regression gates:

```sh
bun run test:vendor zgui-dom zgui-style zgui-view
cargo test -j 4 -p ui-bridge -p zgui-static-render --offline
```

## Static layout, custom shaders, and pan-zoom painting

- Lower crates share native box metrics, replaced-node intrinsics, and fragment resolution so `zgui-static-render` runs without linking `zgui-runtime` or `zgui-input`. Both interactive and static pipelines share `zgui-static-core` confined image reading and SVG decoding.
- `zgui-paint` appends custom WGSL filters once with live parameters across crops, keeps local-space box decorations across positive axis-aligned zooms, and clips `clip-path` background vectors in both vector-local and scene clip space so oversized shapes never bleed past `border_box`. `BorderPaint` preserves per-side line styles including `double`.
- `zgui-render-wgpu` clamps filter sampling to the populated input rather than output scissor, samples the composed scene in backdrop-blur downsample passes, anchors half-resolution targets on even device-pixel origins, and keeps nested group markers paired when groups cull.

Regression gates:

```sh
bun run test:vendor zgui-paint zgui-render-wgpu zgui-runtime
cargo test -j 4 -p zgui-static-render --offline
bun test --isolate tests/preview/rendering-and-styling.test.mjs
```

## Input, editing, IME, and timers

- **Disabled activation.** `zgui-runtime` rechecks the live node's disabled state right before `FrameworkDefault::Activate` runs so disabled controls never activate from cached focus or same-event disabling.
- **Occluded frame callbacks.** `Window::run_frame_callbacks` returns early while `Window::is_occluded()` is true. Native timers and host service completions keep running, and queued frame callbacks drain before layout once visible.
- **Cancelled timer retention.** `vendor/zgui-runtime/src/timer.rs` removes cancelled entries in place with `BinaryHeap::retain`, releasing closures immediately instead of holding tombstones until original deadlines.
- **Repeated IME preedit and caret blink.** `zgui-runtime` skips duplicate `input` events when incoming preedit bytes match active composition text, and keeps logical insertion geometry in the caret plan so IME candidate positions stay stable while the caret blinks off.
- **Per-event `is_composing`.** `zgui-view` adds `EventCx::is_composing` sampled from `self.ime.is_composing()` before key dispatch so JS listeners and capture-phase Escape dismiss can ignore composing keys.
- **UTF-16 editable text query.** `zgui-view` adds `ViewHost::editable_text` implemented on `RuntimeHost` and `StubHost` so `ui-bridge` converts UTF-8 byte offsets to JavaScript UTF-16 code-unit offsets accurately across multiline and secure fields.
- **New text-node dirty propagation.** `vendor/zgui-dom/src/mutate/edit/build.rs` marks `Dirty::RELAYOUT | Dirty::REPAINT` on the parent when inserting a new `NodeKind::Text` child so adopted editor text nodes receive layout fragments and carets.
- **Wheel coalescing, Wayland pinch, and transform overrides.** `zgui-vocab`, `zgui-platform*`, `zgui-view*`, `zgui-layout`, `zgui-paint`, and `zgui-runtime` add `PinchEvent` (`zwp_pointer_gestures_v1`), coalesce same-phase wheel events, and expose restyle-free `Dom::set_transform_override` with `Pass::device_before_in` damage reprojection.
- **Continuation wake coalescing.** `vendor/zgui-platform-wayland/src/waker.rs` coalesces duplicate queued `WakeReason::AppWork` and identical `WakeReason::ReactiveWork` entries inside `PingWaker::wake` without reordering distinct reasons, preventing repeated soft-checkpoint wakes from accumulating redundant loop wakeups.

Regression gates:

```sh
bun run test:vendor zgui-vocab zgui-dom zgui-layout zgui-paint zgui-runtime zgui-view zgui-view-dom zgui-platform zgui-platform-wayland
cargo test -j 4 -p ui-bridge --offline
```

## Wayland shell surfaces, popups, session lock, and activation

- **Layer shell and monitor inventory.** `zgui-platform-wayland` resolves `LayerPlacement::effective_namespace`, preserves explicit zero stretch extents, runs one initial output roundtrip before `surfaces_available`, excludes departing proxies during `output_destroyed`, and adds `InputRegion::{Full, Empty, Rects}` plus in-place layer reconfiguration. `zgui-runtime` supports starting without a primary window (`ExitPolicy::Explicit`) and exposes `Runtime::primary_surface_attributes_mut` before primary open.
- **Layer-anchored and nested popups.** `zgui-platform` and `zgui-platform-wayland` support `zwlr_layer_surface_v1.get_popup`, XDG v3 reactive positioners, `geometry_insets` via `xdg_surface.set_window_geometry`, nested popup grabs, and newest-first retirement.
- **Transient topology unavailability.** `zgui-platform` adds `PlatformError::TargetUnavailable(String)` emitted by Wayland and headless backends when an output or popup parent vanishes transiently, separating topology drift from permanent `PlatformError::SurfaceCreation` contract errors.
- **Session lock.** `zgui-platform-wayland` uses `ext-session-lock-v1` and `wl_subcompositor` so an opaque platform lock cover remains active on every output while application lock UI runs in a disposable subsurface. Only explicit `try_unlock_session()` on an acquired lock sends `unlock_and_destroy`.
- **Gesture-bound activation tokens, inbound activation, and Caps Lock.** `zgui-platform*`, `zgui-view`, and `zgui-runtime` track single-use `InputGrant` press serials for synchronous `xdg_activation_v1` token minting, queue-time `lock_keys` with `SessionLock` focus replay, and distinct inbound `Surface::activate_with_token`.
- **Window state and close veto.** `zgui-platform-headless` tracks decorations, maximize, minimize, fullscreen, and move-drag counts. `zgui-runtime` adds `Runtime::surface_event_with_close_veto` and `Runtime::close_window_surface`.
- **Desktop portal reduced motion.** `zgui-platform-wayland` reads and watches `reduced-motion` on `org.freedesktop.portal.Settings` (`org.freedesktop.appearance`) and exposes `PlatformCx::reduced_motion()`.

Regression gates:

```sh
bun run test:vendor zgui-platform zgui-platform-headless zgui-platform-wayland zgui-runtime
bun test --isolate tests/preview/shell-surfaces-and-blur.test.mjs
```

## Declarative background blur

- `zgui-layout` isolates declarative rounded/superellipse blur mask rasterization in `src/ext/blur.rs` behind thin `crate::ext::blur` re-exports in `src/lib.rs`, leaving `src/fragment/mod.rs` byte-identical to upstream while resolving rounded and superellipse blur masks in logical pixels and signed 24.8 wire ticks within the 256-shape cap.
- `zgui-platform` adds `BlurRegion::{None, Full, Rects, Shapes}` and `BackgroundBlurMode`. `zgui-platform-wayland` prefers `niri_blur_shape_v1` over `ext_background_effect_v1`, tracks `blur_ever_claimed` across protocol and manager changes so post-claim empty masks send `clear` or an empty `wl_region` rather than `unset` or `NULL`, and rolls back staged blur on failed presents. `SessionLockSurface` excludes blur.
- `vendor/zgui-platform-wayland/src/driver/niri-blur-shape-v1.xml` stays verbatim under GPL-3.0-or-later and is pinned by an offline SHA-256 test. See [`docs/specs/shell-and-services.md`](../docs/specs/shell-and-services.md).

Regression gates:

```sh
bun run test:vendor zgui-layout zgui-platform zgui-platform-headless zgui-platform-wayland zgui-runtime
bun test --isolate tests/preview/shell-surfaces-and-blur.test.mjs
```

## Images, frame streams, and fonts

- **Package and capability image authority.** `crates/zgui-static-core` owns canonical package asset allowlisting, `openat2` confined regular-file reads up to 64 MiB (`FileAccess::Live`), deterministic `FileAccess::Fixture` admission, and the `ImageSourceResolver` (`ConfinedImageSources`) trait seam; `zgui-runtime` exposes `ImagePolicy::{package_assets, package_only, with_file_prefixes, with_fixture_files, with_resolver}`, scalable `resvg` SVG decoding bound to `Fonts::svg_font_snapshot`, session-scoped `ImageBlobs` (`zgui-blob://`), and synchronous `RawRgba` attachment with `ATLAS_SOFT_BYTES` at 256 MiB.
- **Blank-frame-free async image swaps.** `ImageLoader::settle` preserves a node's previous shared tile as a placeholder across async `src` swaps until the replacement attaches or fails, tracks multi-node `attached_handles`, and sweeps replay-held `retired_tiles` (including `clipped_tiles` in `zgui-paint`) post-paint.
- **No undersized pre-probe `cover`/`none` decodes.** `zgui_layout::metrics::image_demand` returns `0` while `native` is `None` for `object-fit: cover` and `object-fit: none` (whose true post-probe demand can exceed `width.max(height)`), so `ImageLoader` waits for the lightweight header probe and decodes the final resolution class once instead of decoding and painting a smaller speculative variant (`128 -> 256`) on cold load.
- **Visibility-aware image demand and off-screen CPU eviction.** `ImageLoader::observe_demand` previously decoded every mounted `<image>` regardless of viewport visibility, stranding culled off-screen `VariantState::Ready` buffers in CPU RAM because `painter.emit` never uploaded them and `ImageLoader::evict` pinned every mounted node's active variant. `ImageVisibility::classify` now partitions nodes into `Visible`, in-viewport `Transparent` (`opacity <= 0`), and `Offscreen` (including clipped, `display: none`, and `visibility: hidden`) unconditionally across restricted and unrestricted windows (plus synchronous `settle_popup_auto_height` resizes): off-screen sources keep header probes for layout sizing while deferring pixel decode until visible, in-viewport `opacity: 0` sources keep pre-decoding for blink-free fade-in unless budget-evicted while hidden (with no re-decode thrash), and `ImageLoader::evict` + 2 s `Window::maintain` (`trim_idle_offscreen`) reclaim unuploaded non-visible CPU texels (detaching `ContentCache` attachments, preserving resident GPU tiles and visible swap placeholders, and reporting evictable-attached buffers accurately in `Window::memory_snapshot`).
- **Scoped image header probe.** `zgui-runtime` exposes a raster and SVG header probe without full decode so `zgui-host` rejects invalid system images before publication.
- **DMA-BUF frame streams.** `vendor/zgui-render-wgpu` isolates Linux DMA-BUF import, Vulkan queue-ownership transfers, and reusable per-stream NV12 GPU RGB targets under `src/ext/` (`dmabuf.rs`, `frame_texture.rs`, and `frame_texture/nv12.rs`) behind thin `crate::ext::*` hooks in `src/lib.rs` and `src/gpu/device.rs`, returning producer credits after GPU read completion while `zgui-paint` composites external frames without entering the image atlas.
- **Session-scoped fonts, synthetic bold, and family listing.** `zgui-text-parley` adds `FontLease` (`Fonts::register_scoped`), `Fonts::contains_family`, `FontSystem::list_families`, per-contour signed-area winding for CJK synthetic bold, and CSS Fonts 4 `>= 600` weight thresholding.

Regression gates:

```sh
bun run test:vendor zgui-render-wgpu zgui-paint zgui-runtime zgui-text-parley zgui
bun test --isolate tests/preview/host-services-and-capabilities.test.mjs
```

## Stylesheets, layout, paint, overlays, and selection

- **Native layout and content transitions.** Post-layout observations cannot install a presentation before the new layout paints. Scaling a subtree stretches glyphs, and keeping a departing view mounted leaves it interactive. `zgui-vocab`, `zgui-view*`, `zgui-runtime` and `zgui-layout` project opted-in bounds and rounded clips into the same fragments for paint and hit testing. `zgui-paint` and `zgui-scene` retain only departing ink; `zgui-platform*` keeps popup extents, input and blur in sync with the presentation.
- **Stylesheet preflight and atomic inline styles.** `zgui-style` exposes parser-backed native stylesheet preflight with a calling-thread cache (up to 16 sheets and 1 MiB) and advances `styleRevision` only on applied stylesheet mutations. `Dom::replace_inline_style` validates the full application inline block before mutating declarations.
- **Geometry observation, text replay, and raw text damage.** `zgui-view-dom` delivers geometry observations outside `RefCell` borrows, deduplicates unchanged samples, and invalidates cached samples on scale changes. `zgui-paint` keys `Line` and `TextRun` replay signatures on shaped paragraph keys. `zgui-layout` propagates inherited color damage to raw text items in Flex and Grid, and `zgui-dom` marks old parents dirty on cross-parent node moves.
- **Focus restoration, animations, and frozen elastic scroll.** `zgui-runtime` rechecks focus after native defaults when restoring a trap removed during capture, `zgui-style` counts `::before` and `::after` animations in `Animations::running_on` and exposes `Animations::has_pending_cancellations` so `Window::run_frame` requests one follow-up frame to collect `animationcancel`/`transitioncancel` edges without relying on spurious click wakes, and `zgui-scroll` freezes elastic overscroll while the window root is scroll-locked.
- **Native `inert` isolation.** `zgui-dom`, `zgui-input`, `zgui-a11y`, `zgui-view*`, and `zgui-runtime` propagate effective `UiState::INERT` across hit testing, focus, capture cancellation, and AccessKit projection without mutating author `disabled` or `ariaHidden`.
- **Overlay scrollbars (`--zgui-scrollbar-mode: overlay`).** `zgui-layout`, `zgui-style`, `zgui-paint`, `zgui-input`, and `zgui-runtime` render zero-gutter floating scrollbars with 800 ms hold, 200 ms fade, hidden click pass-through, and reduced-motion snapping.
- **Clipboard and drag-and-drop.** `zgui-platform*` and `zgui-runtime` add `image/png` clipboard MIME negotiation, `x-kde-passwordManagerHint` (`secret`), `FileSelection` (`copy` and `cut` over URI list, GNOME, and KDE formats), offer-generation-scoped Wayland DnD reads, `Window::chain_at` hit-tested drops, directory drops, and Copy or Move negotiation.
- **Read-only document selection, layout metrics, frame subphase telemetry, and fast style/inline audits.** `zgui-runtime` adds `window::doc_select` over `TextMap` for cross-block `<text>` selection, `RuntimeHost::layout_metrics`, probe-gated `CompletedFrame::phases` (`FramePhaseTimings` subphase timings, layout pass counts, repaint-only hit/fallback counters, damage/upload/draw stats), and incremental inline-style auditing (`zgui-dom` tracks `inline_style_generation` and bounded `take_dirty_inline_styles()` so `ImageLoader::audit_inline` skips frames without inline-style writes in O(1) and audits only mutated nodes in O(K) with `StyleBlock` pointer deduplication, falling back to a full tree scan on policy replacement or dirty-queue overflow). `zgui-layout` exposes `LayoutStore::live_styles()` for fast live-box font validation and `RigidMoves::repaint_only_served`.

Regression gates:

```sh
bun run test:vendor zgui-dom zgui-style zgui-layout zgui-paint zgui-scroll zgui-input zgui-a11y zgui-view zgui-view-dom zgui-runtime zgui-platform zgui-platform-headless zgui-platform-wayland
bun test --isolate tests/preview/layout-projection.test.mjs
bun test --isolate tests/preview/overlays-and-focus.test.mjs
bun test --isolate tests/preview/editing-selection-and-virtualization.test.mjs
```

## Work counters, image demand gating, and live memory snapshots

- **Trait-level DOM mutation revision (`Dom::revision`).** `zgui-view` adds defaulted `Dom::revision(&self) -> u64` implemented by `DocumentDom` (`zgui-view-dom`, including `ObservationHandle` drop deregistration) and `StubDom` so bridge turns can count mutated documents across passive `batch_writes` without touching `BatchGuard` poisoning state.
- **Monotonic monitor generation (`PlatformCx::monitors_generation`).** `zgui-platform` adds defaulted `PlatformCx::monitors_generation(&self) -> Option<u64>`, implemented by `WaylandCx` (`zgui-platform-wayland`, bumped in `WaylandState::outputs_changed` before the announcement gate) and `Headless` (`zgui-platform-headless`, Release/Acquire around the `desktop` mutex) so hosts can skip redundant monitor topology rebuilds.
- **Sound second-pass `observe_image_demand` gate, O(1) idle counter, and image phase counters.** `zgui-runtime` skips `observe_image_demand` when `ImageLoader::is_demand_idle()` holds (zero live `<image>` nodes and zero orphaned entries with stale `demanded`, tracked in O(1) via `ImageLoader::demanded_entries` across `observe_demand`, `recount`, `retain`, `evict`, `forget`, and `replace_policy` instead of linearly scanning `entries.values()`), includes `Dirty::REFRAGMENT` in `owes_further_work()`, publishes placements after relayout-free imperative transform overrides, and gates the post-scroll/observation second pass on late arrivals, `ImageLoader::revision`, `layout_passes`, layout root presence, or `scene.spatial.writes()` so steady frames do not double-scan while mid-frame virtual-list mounts, visibility/opacity edits, and imperative transform overrides (both fast and slow paths) settle with accurate visibility in the same frame. `FramePhaseTimings` adds `image_demand_scans`, `image_second_pass_scans`, `image_demand_nodes_scanned`, `image_decodes_kicked`, and `image_probes_kicked`.
- **Render-target scratch parity, level-0 vector-layer atlas accounting, and live `Window::memory_snapshot`.** `zgui-render-wgpu` includes `shift_scratch.bytes()` in `WgpuRenderer::memory().scratch` (restoring `memory.total() >= target_pool().resident`) and adds `FrameTexture::{callback_owned_bytes, producer_owned_bytes}` (distinguishing software frames, direct RGBA8/BGRA8 DMA-BUFs, and two-plane NV12 DMA-BUFs with renderer-owned `zgui.nv12.rgb` conversion targets). `zgui-paint` exposes `ContentCache::{layer_level0_bytes, layer_level0_pinned_bytes, layer_level0_held_bytes}` matching `Atlas`'s level-0 accounting so standalone mipmapped vector layers never under-report glyph/image residency. `zgui-runtime` adds read-only `Window::memory_snapshot(&self) -> WindowMemorySnapshot` exposing live CPU cache partitions, `BufferIdentity`-tagged policy-held image sources, in-flight queued/estimated decode bytes, logical atlas sub-attribution, and physical GPU allocations without double-counting atlases or pooled targets.

Regression gates:

```sh
bun run test:vendor zgui-view zgui-view-dom zgui-platform zgui-platform-headless zgui-platform-wayland zgui-paint zgui-render-wgpu zgui-runtime
```

## Small-layer adaptive atlas sizing, imperative passive batching, and headless wake coalescing

- **Adaptive small/strip `SurfaceRole::Layer` atlas sizing (`256px -> 512px -> 1024px`).** Sparse shell strips and compact toasts/OSDs previously committed `1024×1024` RGBA8 (`4 MiB`) atlas pages on their first glyph or icon upload, while fixing `AtlasLimits.texture_size = 256` permanently shrank the hard-capped single-frame working set (`ATLAS_MAX_TEXTURES_PER_POOL = 512`) and left layers resized larger stuck at 256px pages. `zgui-atlas` adds `Atlas::{initial_texture_size, set_initial_texture_size}` so an empty pool starts at `256px` (`262,144 B` RGBA8) and doubles concurrent shelf pages (`256 -> 512 -> 1024`) up to `limits.texture_size`, resetting cleanly when emptied; `zgui-paint` forwards `ContentCache::set_initial_texture_size`; `zgui-runtime` selects `Some(256)` in `Runtime::open_live_window_into` for `SurfaceRole::Layer` surfaces with a known axis `<= 128px` or area `<= 256×256` and re-evaluates on `Window::resize` / `reconfigure_surface`, while keeping `Toplevel`/`Popup`/`Lock` surfaces at `1024px` and preserving `ATLAS_SOFT_BYTES` and standalone `> 512px` mipmaps.
- **Imperative zero-allocation passive DOM write batching.** Closure-based `Dom::batch_writes` forced multi-surface groups to eagerly nest closures across untouched surfaces. `zgui-dom` adds thread-affine (`!Send`, `!Sync`) RAII guards `PassiveBatch<'doc>` (`Document::begin_passive_batch`) and `RcPassiveBatch` (`Document::begin_rc_passive_batch`, retaining a shared `RefCell` borrow across open-to-close) sharing `BatchGuard`'s coalescing, redraw, and poison-on-unwind semantics and releasing `EditState::owner` strictly when `batch.depth == 0`; `zgui-view` adds defaulted token-paired object-safe `Dom::{begin_write_batch, end_write_batch}` and RAII `WriteBatchGuard` (`DomHandle::open_write_batch`); `zgui-view-dom` implements them on `DocumentDom` over `RcPassiveBatch` so dropping a guard never performs a fallible `RefCell::borrow()`.
- **Headless `RecordingWaker` `WakeReason::AppWork` coalescing.** Repeated continuation `WakeReason::AppWork` wakes previously piled up in headless runs unlike Wayland's `PingWaker`. `vendor/zgui-platform-headless/src/waker.rs` skips pushing duplicate queued `WakeReason::AppWork` entries in `RecordingWaker::wake` without dropping or reordering any other `WakeReason` variant.

Regression gates:

```sh
bun run test:vendor zgui-atlas zgui-dom zgui-paint zgui-view zgui-view-dom zgui-platform-headless zgui-runtime
cargo test -q --manifest-path vendor/zgui-runtime/Cargo.toml --test evict_budget --test evict_replay --offline
cargo check --workspace --tests --offline
```

## Zero-copy premultiplied `RawRgbaBlob` ownership and decoded buffer identities

- **Zero-copy premultiplied `RawRgbaBlob` (`Arc<Vec<u8>>`).** Premultiplied `RawRgbaBlob` images previously stored `Arc<[u8]>` and had to copy pixels into a fresh `Vec<u8>` inside `decode_raw_rgba` because `zgui_image::Decoded.texels` and the paint cache require `Arc<Vec<u8>>`. `zgui-runtime` changes `RawRgbaBlob.pixels` and `ImageBlobs::register_raw_rgba` to take `Arc<Vec<u8>>` (keeping `BlobEntry::Encoded(Arc<[u8]>)`, `ImageBlobs::register`, and `ImageBlobs::lookup` unchanged), moving tightly-sized `blob.pixels` (`capacity == len`) directly into `Decoded.texels` when `premultiplied == true` with zero allocation and zero copy while normalizing oversized-capacity `Vec` allocations at admission so retained handles cannot hold uncounted spare heap capacity. `ImageBlobs::memory_sources` exposes read-only backing-buffer snapshots so session-owned handles remain accounted even with zero open windows.
- **Physical decoded, placeholder, and legacy buffer identities on `ImageMemorySnapshot`.** `zgui-paint` exposes `ContentCache::for_each_image_texel_slice` and `zgui-image` exposes `for_each_registered_slice`. `zgui-runtime` adds `DecodedBufferSnapshot { identity, pinned }` and exposes `ImageMemorySnapshot::{decoded_buffers, in_flight_queued_buffers, legacy_registered_buffers}` keyed by `BufferIdentity::of_slice(...)` across `VariantState::Ready` variants (including mipchains), retained `ContentCache` attachments (including swap placeholders whose `ImageLoader` variant retired or evicted), `Tasks::ready`, strict-mode `Batch::arrived`, and unrestricted `zgui-bytes:` registrations, so downstream memory ledgers deduplicate physical RAM across all CPU owners without double-counting or dropping live placeholders.

Regression gates:

```sh
bun run test:vendor zgui-image zgui-paint zgui-runtime zgui zgui-platform-wayland
cargo test -q --manifest-path vendor/zgui-runtime/Cargo.toml --test image_policy --test images_end_to_end --test scroll_arrival --offline
```

## Wide-tree layout and cold surface memory

- **`zgui-layout`: wide sibling lists, cold/shrink hit-index rebuilds, and linear subtree teardown.** A forward-only sibling cursor avoids repeatedly scanning unindexed siblings. Cold mounts and large removals latch the bulk build before doing incremental index work. Same-parent permutations relabel retained fragments in CSS paint order without rebuilding the spatial index, preserving correct hits when a child is later inserted or translated into overlap. Explicit restacks and permutations without valid order space still rebuild. `boxtree::patch::subtree::confine` skips $O(K \times N)$ parent vector scans for already-confirmed child departures, `children::splice` consumes `confine`'s deduplicated subtree lists directly while skipping `get_mut` on surviving siblings with unchanged `(parent, parent_fc)`, and `structure::remove_subtree` / `reshape::children_of` skip duplicate `paint_children` scans when equal to `children`. STR R-tree nodes hold bounded entries inline in `SmallVec`, avoiding a heap allocation per node.
- **`zgui-text-parley`, `zgui-runtime`, and `zgui-layout`: 8-worker shared shaped paragraphs, cross-box `Arc<[LineBox]>` sharing, and zero-state nested `TextRun`s.** `Frozen` and `Reach` in `zgui-text-parley` wrap their immutable buffers in `Arc` for `O(1)` cloning so `executor::distribute` (passing `&cold` directly to avoid $O(M^2)$ per-chunk `is_cached` rescans) and `Paragraphs::fork_worker_shared` clone cross-chunk `ShapedParagraph`s to all workers instead of starving workers `1..7`. `inline::measure` uses zero-allocation `matches_pieces` tree cursors, `memo_lines.take()`, `SmallVec<[ParagraphId; 3]>` / in-place `Box<InlineResolution>` reuse, and a 16-shard `RwLock` `PureLinesCache` sharing pure-text `Arc<[LineBox]>` across probes and sibling boxes by exact float bits plus `BreakingKey` (evicted on `reclaim_paragraphs`, `reshape::scope`, and `mark_all_dirty`) with copy-on-write strictly before `ellipsis::annotate` (never writing annotated slices back). `LayoutStore` maps `BoxKey`s through compact 4 B `layout_slots` into dense `layout_states`, skipping `BoxLayout` (`432 B`), `EngineStyleId`, `0×0` `FragmentKind::Box` (`192 B`), and `HitIndex` (`72 B` + R-tree leaf) allocations on unformatted nested `BoxKind::TextRun`s (`!block_level && parent_fc == FormattingContext::Inline`) while wrapping and promoting inline children when `blockify_item` promotes an inline element into a flex/grid block container.
- **Pure-text publication and font resets.** Layout workers that compute the same line break concurrently keep the first published line slice and its measured size and baselines. A full shaping reset invalidates probe-only lines and replaces forkable shapers with fresh font measurements; ordinary budget eviction leaves current layout intact.
- **Raw text geometry.** Geometry queries for unformatted text runs agree on a zero-size anchor at the enclosing inline formatting context's placed content origin, without giving the run a fragment or hit entry.
- **`zgui-render` and `zgui-render-wgpu`: narrow and releasable composed targets.** Rounding both axes to 256px stranded most of the allocation on narrow shell strips. Composed targets use 64px and 128px tiers on narrow axes without changing other allocations or resize hysteresis. Hidden surfaces can release the current target and any pending carry; `WgpuRenderer::memory().targets` and `release_composed_target()` both report `SceneTexture::total_bytes()` (active + carried), and the next draw reallocates and redraws in full. Idle trim also frees effect uniforms and banded readback buffers.
- **`zgui-scene`, `zgui-paint`, and `zgui-runtime`: cold trim after five seconds of occlusion or presentation starvation.** Ordinary idle maintenance retained composed pixels and replay-owned atlas tiles indefinitely. Cold trim drops paint records, compacts invalidated `ChunkNote::Inserted` payloads out of `Scene.chunk_notes` while keeping pending retirements, flushes empty glyph and vector pages to the renderer, and preserves image attachments, clipped and shared image tiles, and image residency. `Window::queue` defaults occlusion timestamps to the window clock, no-frame maintenance/trim deadlines schedule independently of stalled render delivery, and skipped pre-draw frames preserve full-repaint obligations and chunk notes until a real draw submits.
- **`zgui-runtime` & `zgui-platform-headless`: dedicated `raf_cadence` gating and `ImageBlobs::revocations`.** `Window` now tracks a separate `raf_cadence: AnimationCadence` alongside `animation` so out-of-band early redraws (input, timers, captures, or owner continuations) render normally without prematurely draining the next refresh's `FrameCallbacks` batch (preserving 1/4-interval jitter tolerance on `PresentPacing::Platform` / Wayland vsyncs while keeping exact refresh pacing on `PresentPacing::Display` / headless and preview, parking cleanly when callbacks stop/cancel or when occluded). `ImageBlobs::revocations()` is exposed publicly so host checkpoints can detect released blob handles for visual invalidation, and `Harness::assert_park_invariant` allows the two bounded one-shot idle maintenance wakes (2 s idle trim + 5 s occluded trim) so `frame_callback` runs in `tools/test-vendor.mjs`.
- **`zgui-runtime`: probed validation-frame scheduling, stylesheet-revision check in `owes_further_work`, and popup auto-height observation forwarding.** When a probed window completes a `Presented` or `Undamaged` frame after a root layout pass with `layout_document_coherent == false` (for example, when post-layout `deliver_observations()` performs a non-layout-dirtying write such as a canvas update, fast-path transform override, or redundant style declaration and `restyle_and_relayout_after_delivery()` clears `another_frame` without relayout), `Window::run_frame` now requests one follow-up validation frame so preview, `--dev-inspect`, and headless capture converge to a coherent revision without spinning empty-root or occluded windows. `owes_further_work()` also treats pending stylesheet revision drift (`consumed_style_revision != style_revision`) as serviced work, and `settle_popup_auto_height()` forwards its `deliver_observations()` obligation into `needs_another_frame`.
- **`zgui-runtime`: progressive popup atlases.** Compact, strip-shaped, and unmeasured popups start empty atlas pools at 256px instead of committing a 1024px page on their first upload. Additional pages still double toward 1024px, so denser popup content can grow without a smaller hard limit.

Regression gates:

```sh
bun run test:vendor zgui-layout zgui-scene zgui-render zgui-render-wgpu zgui-paint zgui-runtime
ZGUI_INVARIANTS=1 cargo test -q -j 4 --manifest-path vendor/zgui-layout/Cargo.toml --lib --test wide_tree_hit_index --test inline_cache --test recycle --offline
```

## Twin-gated layout and text shaping forks (`cephal` and `parley`)

- **`vendor/cephal` (`0.2.0`, `[patch.crates-io]`).** Adds `LayoutOutput::same_contribution(prev, next)` in `src/schedule/mod.rs` so incremental layout stops walking ancestors when a recomputed node's border-box size, baselines, collapsed margins, and parent-boundary-crossing ink overflow remain unchanged, while still propagating whenever ink overflow crosses or stops crossing the node's own `[0..width, 0..height]` box. Guarded by `tests/incremental.rs` (`incremental_matches_cold_layout`, `overflow_edits_match_cold_layout`, `same_contribution_prunes_contained_overflow_and_propagates_boundary_crossing`, and the `--features mutant-overflow-cut` negative control).
- **`vendor/parley` (`0.11.1`, `[patch.crates-io]`).** Grafts `bough` text-shaping and line-breaking fast paths (`Grafts 1/2/3/3b/5/6`: ASCII/Latin-1 16-state UAX #14/#29 break table, `SimpleScript` pairwise GSUB/GPOS table shaper, single-style resolve bypass, `retext` fast path, direct `SlotRun` greedy breaker, `MetricsCache`, and the `\n` + combining-mark line-break fix, falling back transparently to `harfrust` and `icu_segmenter` for complex scripts, bidi, variations, ligatures >= 3 glyphs, or fonts without simple tables). Replaces filesystem/environment disk caching with a bounded 64-entry process-wide in-memory `Arc<Shaper>` cache so sealed `zgui-host preview` runs touch zero external paths or environment variables, and accepts an optional single leading `U+200E` (`LEFT-TO-RIGHT MARK`) across fast analysis, break tables, and `SlotRun` emission so `zgui-text-parley`'s default `Controls::Mark` paragraphs take the fast path with zero edits to `vendor/zgui-text-parley`. Guarded against unmodified `parley_upstream = "=0.11.1"` and `icu_segmenter` in `tests/parley_twin.rs`, `tests/breaks.rs`, and `tests/newline_mark.rs`.

Regression gates:

```sh
bun run test:vendor cephal parley
bun tools/check-vendor-drift.mjs
```

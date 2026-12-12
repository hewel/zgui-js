# Preview specification

Headless preview executes the same sealed application package, Ibex runtime, `ui-bridge`, Stylo cascade, Taffy layout, Parley text shaping, and `wgpu` GPU renderer as live desktop runs. It replaces only the display backend (`zgui-platform-headless`) and external service I/O (`Fixture runtime`).

## CLI commands

Run preview through `@hewel/zgui-cli` (`zgui-js preview`) or `zgui-host preview`:

- `zgui-host preview doctor --profile FILE [--out DIR] [--transparent-check]` verifies offscreen Vulkan rendering, readback, font manifest hashes, and optional straight-alpha transparency calibration.
- `zgui-host preview run --bundle DIR --profile FILE --fixture FILE --scenario FILE --out DIR [--max-js-heap-used-bytes N] [--max-js-heap-post-dispose-bytes N]` executes one sealed preview scenario and writes sealed artifacts to a fresh `--out` directory (existing directories and symlinks are rejected).
- `zgui-host preview inspect --dir DIR [--capture ID] [--surface NAME]` validates artifact digests and queries saved tree, frame, and metrics evidence without opening a GPU.
- `zgui-host preview compare --baseline DIR --candidate DIR --policy FILE [--out DIR]` validates both artifact inventories, checks environment and lockfile compatibility, and compares capture PNGs without opening a GPU.
- `zgui-host preview watch --bundle DIR --profile FILE --fixture FILE --scenario FILE --out DIR [--max-runs N]` supervises reruns on atomic bundle changes, reaping superseded runs and recording `index.json`.

## Exit codes and error codes

Preview records the earliest failure in `result.json` (`originalError`) even if teardown also fails.

| Exit code | Meaning                                                                   | Error codes                                                                                                                                                                                                                    |
| --------: | ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
|       `0` | Passed and teardown clean                                                 | None                                                                                                                                                                                                                           |
|       `2` | Invalid CLI usage, schema, font, profile, or incompatible baseline        | `E_SCHEMA`, `E_PROFILE`, `E_PROFILE_LOCALE`, `E_FONT`, `E_FONT_HASH`, `E_UNSUPPORTED_CAPABILITY`, `E_BASELINE_INCOMPATIBLE`                                                                                                    |
|       `3` | Bundle integrity or JavaScript exception                                  | `E_BUNDLE`, `E_JS_EXCEPTION`                                                                                                                                                                                                   |
|       `4` | Scenario assertion, missing surface, stale target, or visual diff         | `E_ASSERTION`, `E_SURFACE_NOT_FOUND`, `E_TARGET_STALE`, `E_VISUAL_DIFF`                                                                                                                                                        |
|       `5` | Timeout, budget exhaustion, or cancellation                               | `E_WATCHDOG`, `E_READINESS_TIMEOUT`, `E_ASSET_TIMEOUT`, `E_CAPTURE_NOT_READY`, `E_JOB_BUDGET`, `E_MEMORY_BUDGET`, `E_VIRTUAL_TIME_BUDGET`, `E_ASSERTION_UNAVAILABLE`, `E_TARGET_INCOMPLETE`, `E_WATCH_LIMIT`, `E_RUN_CANCELED` |
|       `6` | Capability denial or asset failure                                        | `E_CAPABILITY`, `E_ASSET_FAILED`, `E_FONT_FAMILY`                                                                                                                                                                              |
|       `7` | Offscreen graphics, upload, calibration, or readback failure              | `E_GRAPHICS_UNAVAILABLE`, `E_GRAPHICS_UPLOAD`, `E_DEVICE_LOST`, `E_CAPTURE`, `E_CALIBRATION`, `E_READBACK`                                                                                                                     |
|       `8` | Output I/O, output size limit, or post-dispose JS heap budget exceeded    | `E_OUTPUT_IO`, `E_OUTPUT_LIMIT`, `E_TEARDOWN`                                                                                                                                                                                  |
|       `9` | Host invariant fault, worker crash, or retained resource teardown failure | `E_HOST_INVARIANT`, `E_SEMANTIC_BASELINE_LOST`, `E_WORKER_CRASH`, `E_TEARDOWN`                                                                                                                                                 |
|     `130` | Interrupted by signal                                                     | None                                                                                                                                                                                                                           |

## Profiles, fonts, and clocks

Profile, fixture, and scenario JSON inputs each cap at 1 MiB (larger files fail with `E_SCHEMA`). Profiles validate against `schemas/preview/profile.schema.json`.

- **Shipped profiles.** `preview/profiles/default.json` enforces strict timing gates in virtual time. `preview/profiles/functional.json` raises step and run deadlines for heavy debug-binary functional checks. `preview/profiles/wall-static.json` runs wall-clock time (`timingDeterministic: false`).
- **Surface bounds.** Logical dimensions must be 1 to 16,384, scale must be in `(0, 8]`, and rounded physical dimensions must fit 1 to 16,384 per axis and at most 16,777,216 pixels (64 MiB RGBA8).
- **Shipped fonts.** `preview/fonts/fonts.json` registers unmodified `NotoSans-Regular.ttf` and `NotoSansCJKsc-Regular.otf` under `Preview Latin`, `Preview CJK`, and SDK fallback family aliases without enumerating system fonts. Alias entries referencing the same font file share one deduplicated `Arc` buffer in memory without changing `fontEvidence` or profile digests. See [`preview/fonts/PROVENANCE.md`](../../preview/fonts/PROVENANCE.md) for hashes and bounds.
- **Dual clock model.** Virtual-time mode drives timers, `requestAnimationFrame`, animations, scroll physics, compute workers (lockstep quantum stepping), and seeded `splitmix64-v1` `crypto` deterministically without wall-clock jitter. Wall-clock mode uses OS time and OS CSPRNG.
- **Heap and runtime budgets.** Profile `limits.maxJsHeapBytes` accepts 16 MiB to 1 GiB and `limits.maxJsStackBytes` accepts 32 KiB to 16 MiB. `limits.maxPumpWallMs` bounds the job pump; `limits.maxJobsPerPump` is optional legacy metadata. Optional `limits.maxJsHeapUsedBytes` and `limits.maxJsHeapPostDisposeBytes` (262,144 to 1,073,741,824 bytes) fail runs when the corresponding metric exceeds the limit. `jsHeapBytes` reports the sampled peak before retirement collection, including rejected bootstraps. `jsHeapLiveBytes` and `jsHeapPostDisposeBytes` report memory after garbage collection before and after disposal, respectively, while the JS context is still alive. References cleared by cleanup do not count toward the post-dispose budget; globals still reachable after cleanup do.

## Fixtures

Fixtures validate against `schemas/preview/fixture.schema.json` and replace all external host I/O with scripted deterministic responses. Fixtures never grant capabilities that `manifest.json` omits. Querying an unauthorized service records a sticky `E_CAPABILITY` failure even if JS catches the exception.

- **`timeZone` and `locale`.** Override the default `UTC` and `en-US` values for `jiff` and `icu4x` APIs.
- **`runtimeEnvironment`.** Supplies synthetic `xdgRuntimeDir`, `homeDir`, `xdgDataHome`, `waylandDisplay`, `namedSockets`, and `namedImagePrefixes` without touching the live host environment.
- **`activation`.** Seeds cold launch `args`, `cwd`, and `paths` (redeeming fixture system files only).
- **`services`.** Scripts text assets, `images` (`files` and `blobs`), `sockets` (text, binary images, synthetic `rgba8`, `bgra8`, and `nv12` frame streams, and `0x03` descriptor handoff expectations), `commands` (buffered, streaming, and ordered child `fds`), `control`, `clipboard` (text, image, and `fileSelection`), `sqlite`, `files`, `systemFiles` (`filesBase64`, dialogs, volumes, Trash, thumbnails), `network` (unmatched requests fail with `E_FIXTURE_UNMATCHED`), and `sessionLock` (`"locked"` or `"finished"`).

## Scenarios

Scenarios validate against `schemas/preview/scenario.schema.json` and execute ordered steps against the running session.

- **Input steps.** Pointer (`move`, `down`, `up`, `cancel`, `click`, `dblclick`, drag), `wheel`, `key`, `character`, and `text.commit`.
- **Lifecycle and shell steps.** `advance` (virtual milliseconds), `settle`, `resize`, `scale`, `colorScheme`, `reducedMotion`, `monitors.set`, `popupDone`, `surface.recreate`, `setBackgroundBlurSupported`, `setBlurShapesSupported`, and `service.emit` (delivering scripted activation, socket, frame-stream, control, or `system-files.watch` events).
- **Checks and captures.** `assert` validates native tree nodes, text, attributes, bounds, or existence. `capture` waits for required visible assets, settles the frame, writes straight-alpha RGBA8 PNG pixels, a `*.frame.json` record (including `blurRegion`, `blurShapes`, `windowGeometry`, `layer`, `styleRevision`, and frame identity), and a `*.tree.json` snapshot.

Captures refuse any target or sampled backdrop that intersects a `secure` control (`E_CAPABILITY` or `E_CAPTURE`). `capture.transparent: true` preserves straight alpha on transparent surfaces. Opaque `SessionLockSurface` covers always render opaque.

## Sealed artifacts and visual comparison

Every preview output directory writes `result.json`, `metrics.json` (including `ussBytes`, `availability` flags, cumulative `workCounts`, and the cross-surface `memoryLedger` covering `process`, `js`, `BufferIdentity`-deduplicated `cpu`, `gpu`, and lock-redacted `surfaces`), `steps.jsonl` (recording bounded per-step native frame subphases, preview overhead, per-generation checkpoint deltas, and `workCounts` deltas across bridge calls, node churn, entered bridges, mutated docs, image demand/decode scans, monitor rebuilds, and presented surfaces), `services.json`, `environment.json`, `diagnostics.jsonl`, capture artifacts, and `artifacts.json` (the SHA-256 digest manifest of all owned files). Internal recovery checkpoints (`evidence/*.{tree,frame}.json`) and progress markers serialize as compact single-line JSON with concise canonical frame outcome labels (`presented`, `skipped:*`, `recovered`) to stay within `maxOutputBytes`.

`preview compare` verifies both inventories before inspecting pixels. It rejects mismatches in JS engine provenance (`jsEngine`, `jsEngineVersion`, `jsEngineAbi`), profile, font, root stylesheet, renderer adapter/alpha mode, or lockfile (`Cargo.lock`, `bun.lock`) provenance with `E_BASELINE_INCOMPATIBLE` and lists the incompatible fields. Comparison policies (`schemas/preview/comparison-policy.schema.json`) govern channel tolerances, changed-pixel ratios, optional masks, and subset matching. Rescaling mismatched image dimensions is forbidden.

Run the repository's counter baseline gate with `bun run preview:check`. Record a fresh baseline on the matching runner after changing the JS engine; earlier captures are not compatible. On Nix Linux hosts, enter `shell.nix` before running preview commands, and never overlap concurrent `tests/preview/*.test.mjs` processes on software `llvmpipe`.

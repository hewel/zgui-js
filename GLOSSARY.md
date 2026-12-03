# Glossary

Canonical domain vocabulary for `zgui-js`. Use these exact terms in code, issues, and documentation.

**Mount region.** The portion of a native document owned by one application session at a time.

**Session.** One running application generation owning zero or more mount regions. A retired session cannot update any of its regions.

**Owner thread.** The single execution thread that owns a session's application state, mount regions, and frame lifecycle.
_Avoid:_ UI thread, frame thread.

**Bridge turn.** One bounded application entry allowed to mutate its session's mount regions. Detached nodes become invalid when the turn finishes. An uncaught turn fault retires the session's ownership of its regions.

**Checkpoint.** One time-bounded scheduling slice on the owner thread that interleaves ready completions, scheduled callbacks, deferred notifications, and queued jobs, yielding remaining work to a later wake without faulting the session.
_Avoid:_ Event loop tick, microtask flush.

**Compute worker.** An isolated background execution unit owned by a session with no mount-region access and no inherited host capabilities, communicating through bounded messages. Any host-held resource produced by a compute worker is bound to that worker's lifetime.
_Avoid:_ Background thread, web worker.

**Session host.** The owner of session replacement, retirement, and recovery for its mount regions.

**Generation.** A monotonically increasing identity for a session incarnation, including incarnations that fail to mount.

**Host request.** A generation-scoped, idempotently cancellable asynchronous host operation whose outcome settles only during an active bridge turn before session retirement.
_Avoid:_ Background promise, ambient async call.

**Last successful build.** The latest package that finished mounting and remains eligible for retry after a failure.

**Asset provider.** The authority that accepts an application's text-asset requests and supplies their outcomes. Live access and deterministic fixtures obey the same request and cancellation contract.

**Fixture runtime.** The run-wide owner of deterministic service behavior, scheduled fixture events, and observed calls in preview. Its history survives session replacement.

**Run ledger.** The ordered record of a preview run's actions, captures, assertions, and failures. The earliest cause stays identifiable even when later publication or teardown fails.

**Capture evidence.** The native tree and frame observations paired with a pixel presentation, including its build, session generation, and surface identity.

**Historical evidence.** The last complete capture evidence retained after a failure. It does not claim to satisfy the failing action's current state.

**Artifact inventory.** The sealed manifest of files, roles, sizes, and SHA-256 digests owned by one preview output directory. Preview verifies it before accepting a run or comparison.

**Package publication.** An immutable candidate package and its build status exposed by the builder before a host evaluates it.
_Avoid:_ Generation, native acceptance.

**Package preflight.** Windowless verification of a sealed package's stylesheets, fonts, module graph, top-level evaluation, and worker initialization within its resource profile before any surface mounts.
_Avoid:_ Smoke run, native acceptance.

**Native acceptance.** The outcome of preflighting and mounting one published package for a mount region. Publication alone does not make a candidate accepted or replace the active session.

**Stylesheet revision.** The identity of the stylesheet set consumed by a native document. Class and inline-style edits keep this identity. Installing, replacing, or removing a stylesheet changes it.

**Style profile.** The versioned agreement between compiled application stylesheets and the native CSS rules a host accepts.
_Avoid:_ StyleX profile.

**Shell surface.** A desktop-managed layer, session-lock surface, or anchored popup backing its own mount region in the owning session. A session-lock surface presents unlock UI over a platform lock cover and can be disposed without releasing the lock.
_Avoid:_ Panel window, popup window, lock claim surface.

**Input region.** The subset of a surface's area that receives pointer events while letting events elsewhere pass through to surfaces beneath.

**Session lock.** An exclusive compositor lock held by the platform across all outputs until explicitly unlocked. A lock cover hides every output even when no session is alive.

**Lock cover.** The platform-owned opaque surface covering an output during a session lock whenever no session-lock surface covers that output.
_Avoid:_ Fallback buffer, black surface, blanking window.

**Secure ink.** Pixels rendered by a secure control, its descendants, or any filter or backdrop read intersecting them. Offscreen captures reject secure ink.
_Avoid:_ Masked text, password redaction.

**Prepared layout.** A snapshot of a static document laid out for a specific viewport and resource set. Text positions and selection highlights apply only to that snapshot.

**Static text selection.** A read-only range of selectable text inside one container of a prepared layout. Drag direction changes the active end, not the reading order of copied text.

**Capability.** A package-declared ceiling on the categories of host authority a session can exercise or request.
_Avoid:_ Runtime permission, user grant.

**Grant.** A user-authorized, application-scoped authority persisted by the host for a specific external resource within the package's capabilities.
_Avoid:_ Capability, ambient permission.

**Resource profile.** A base-package scale tier governing the execution memory and stack budgets for a session and its background workers, independent of host authority.
_Avoid:_ Memory capability, heap grant.

**Descriptor handoff.** A host-authorized transfer of an open file or directory description from a session's live handle to an explicitly permitted local peer or child process at transfer time, without exposing raw paths to JavaScript or revoking transferred descriptors on handle close.
_Avoid:_ Path token, raw path forwarding.

**Activation.** An external invocation delivered to a single-instance session at cold start or while running, carrying launch arguments, working directory, and focus handoff.

**Image handle.** A session-scoped opaque reference to host-held image bytes outside the JavaScript heap.

**Frame stream.** A session-scoped sequence of host-held visual frames updating one presentation target outside the JavaScript heap.
_Avoid:_ Image handle.

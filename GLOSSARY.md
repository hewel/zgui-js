# zgui-js

Native applications and repeatable previews of their behavior.

## Language

**Mount region**: The portion of a native document owned by one application session at a time.

**Session**: One running application generation owning zero or more mount regions. A retired session can no longer update any of its regions.

**Bridge turn**: One bounded application entry permitted to mutate its session's mount regions. Detached nodes become invalid when the turn completes, and an uncaught turn fault retires the session's ownership of its regions.

**Session host**: The owner of session replacement, retirement, and recovery for its mount regions.

**Generation**: A monotonically increasing identity for a session incarnation, including incarnations that fail to mount.

**Host request**: A generation-scoped, idempotently cancellable asynchronous host operation whose outcome settles only during an active bridge turn before session retirement.
_Avoid_: Background promise, ambient async call

**Last successful build**: The latest package that completed mounting and remains eligible for an explicit retry after a failure.

**Integration harness**: The native baseline and exercise workflow used to verify JavaScript updates, scheduling, and external wakes.

**Asset provider**: The authority that accepts an application's text-asset requests and supplies their outcomes. Live access and deterministic fixtures obey the same request and cancellation contract.

**Fixture runtime**: The run-wide owner of deterministic asset behavior, scheduled fixture events, and observed calls. Its history survives session replacement.

**Run ledger**: The ordered record of a preview run's attempted actions, captures, assertions, and failures. The earliest cause remains identifiable when later evidence publication or teardown also fails.

**Capture evidence**: The native tree and frame observations associated with a pixel presentation, including their build, session generation, and surface identity.

**Historical evidence**: The last complete capture evidence retained after a failure. It does not claim to satisfy the failing action's current state.

**Artifact inventory**: The sealed manifest of files, roles, sizes, and content digests owned by one preview output directory, verified before a run or comparison result is accepted as complete.

**Package publication**: An immutable candidate package and its build-attempt status exposed by the builder before a host evaluates it.
_Avoid_: Generation (reserved for session incarnations), native acceptance

**Package preflight**: A windowless verification of a sealed package's stylesheets, font declarations, module graph, top-level evaluation, and worker initialization within its declared resource profile before any surface is mounted.
_Avoid_: Smoke run, native acceptance

**Native acceptance**: The outcome of preflighting and mounting one published package for a mount region. Publication alone does not make a candidate accepted or replace the last successful application.

**Stylesheet revision**: The identity of the stylesheet-set state consumed by a native document. Class and inline-declaration changes retain this identity; applied stylesheet installation, replacement, and removal change it.

**Style profile**: The versioned agreement between compiled application stylesheets and the native CSS behaviors a host accepts.
_Avoid_: StyleX profile

**Shell surface**: A desktop-managed layer, session-lock surface, or anchored popup backing its own mount region within the owning session. A session-lock surface presents unlock UI over a platform lock cover and is disposable without releasing the lock.
_Avoid_: Panel window, popup window, lock claim surface

**Input region**: The subset of a surface's area that receives pointer events while letting events elsewhere pass through to surfaces beneath.

**Session lock**: An exclusive compositor lock held by the platform across outputs—covered fail-closed by a lock cover even when no session is alive—until explicitly unlocked.

**Lock cover**: The platform-owned opaque surface covering an output for the duration of a session lock, remaining presented whenever no session-lock surface covers that output.
_Avoid_: Fallback buffer, black surface, blanking window

**Secure ink**: Pixels rendered by a secure control, its descendants, or any filter or backdrop read intersecting them, which must be rejected from offscreen captures.
_Avoid_: Masked text, password redaction

**Prepared layout**: A snapshot of a static document laid out for a particular viewport and set of resources. Text positions and selection highlights refer to this snapshot, not to later layouts of the same content.

**Static text selection**: A read-only range of selectable text within one container of a prepared layout. Drag direction changes the active end, not the reading order of the copied text.

**Capability**: A package-declared ceiling on the categories of host authority a session may exercise or request.
_Avoid_: Runtime permission, user grant

**Grant**: A user-authorized, application-scoped authority persisted by the host for a specific external resource within the bounds of the package's capabilities.
_Avoid_: Capability, ambient permission

**Resource profile**: A base-package-declared scale tier governing the execution memory and stack budgets allocated to a session and its background workers, independent of external host authority.
_Avoid_: Memory capability, heap grant

**Descriptor handoff**: A host-authorized transfer of a scoped open file or directory description from a session's live handle to an explicitly permitted local peer or child process at transfer time, without returning ambient filesystem paths to JavaScript or revoking already-delivered descriptors on handle close.
_Avoid_: Path token, raw path forwarding

**Activation**: An external invocation delivered to an application's single-instance session—at cold start or while already running—carrying launch arguments, working context, and focus handoff.

**Image handle**: A session-scoped opaque reference to host-held image bytes outside the JavaScript heap.

**Frame stream**: A session-scoped sequence of host-held visual frames updating a single presentation target outside the JavaScript heap.
_Avoid_: Image handle

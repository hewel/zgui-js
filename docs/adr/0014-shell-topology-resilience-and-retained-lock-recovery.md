# Shell Surface Topology Resilience and Retained-Lock Recovery

**Status:** accepted

Transient compositor topology drift—such as an output disconnecting during suspend preparation or a popup parent disappearing before queued wakes deliver `WakeReason::MonitorsChanged`—is not a JavaScript **Session** fault and must not retire an active generation or blank healthy monitors. Simultaneously, a genuine **Session** fault under an active **Session lock** must remain fail-closed without stranding the desktop indefinitely behind an unrecoverable **Lock cover**.

We establish three cross-layer contracts across `zgui-platform`, `zgui-host`, and supervised desktop shells (updating the fail-closed consequence in [ADR-0002](0002-wayland-shell-framework-boundaries.md)):

1. **Live monitor truth at every host boundary**: `zgui-host` treats `cx.monitors()` as the single live source of monitor inventory across every outer event, wake, deadline, and reload entry point, using `WakeReason::MonitorsChanged` solely as a wake edge rather than the only snapshot refresh gate. Surface close classification carries the platform `CloseReason` (`OutputGone` vs. compositor dismissal) so rapid same-name monitor replugs never permanently dismiss a layer declaration.
2. **Typed transient topology unavailability**: `zgui-platform::PlatformError::TargetUnavailable(String)` separates transient output or parent disappearance from permanent contract errors (`PlatformError::SurfaceCreation`), emitted symmetrically by `zgui-platform-wayland` and `zgui-platform-headless`. `ShellWindows` preserves that typed error through surface opening for `SessionLockSurface`, `LayerSurface`, and `PopupSurface`, deferring only the unavailable realization without retiring the **Session** or spinning the same-turn `settle()` loop, and automatically re-reconciling when monitors or parent surfaces recover.
3. **Phase-aware bounded in-process lock recovery and `--lock-fault-policy <park|exit>`**: Under `SessionLockState::is_retained()`, `zgui-host` distinguishes the four native lock phases instead of treating retention as a single boolean:
   - **`Locked` / `Pending`**: On a genuine owner fault with clean retirement (no resource leak or child/predecessor teardown fault), `SessionHost` keeps the existing `ExtSessionLockV1` connection and native **Lock cover** alive and schedules up to **3** asynchronous in-process rebuilds per burst (`250ms -> 1s -> 2s` via `IdlePolicy`, resetting on unlock or after 30 seconds of healthy committed uptime). If a **Display overlay** was active, attempt 1 drops immediately to **Safe base shell** (holding pending overlays until confirmed unlock).
   - **`Finished`**: The compositor terminated the lock object as inert on this connection; skip futile in-process retries and apply the terminal policy immediately.
   - **`Unlocking`**: An explicit unlock is already in flight; cancel recovery state and allow the unlock sync to complete.
   - **Teardown faults & terminal policy**: Any `E_TEARDOWN` resource residue or child/predecessor teardown fault immediately latches a teardown fault, forbids further automatic in-process retries (never bypassing lock-authority fencing), and enters the configured `--lock-fault-policy`:
     - `park` (default): absorbing fail-closed state—hide lock UI, stop control routing, and keep the Wayland connection alive on native **Lock cover** so compositors without dead-lock replacement never lose lock ownership.
     - `exit` (opt-in deployment liveness policy for supervised units such as `z-shell-ui.service`): hide lock UI, stop control routing, and exit cleanly through normal loop shutdown with status `1` (avoiding `75`) without ever calling `unlock_and_destroy`, letting `systemd` (`Restart=on-failure`) spawn a clean process.

## Considered Options

- **Fix stale monitor snapshots only and keep all `SurfaceCreation` errors fatal**: Rejected because mid-turn output or parent disappearance still remains possible across async protocol boundaries, and retiring the whole shell session on one flaky display blanks every healthy monitor.
- **Unconditional fail-closed process exit on any retained-lock fault**: Rejected as a default because `ext-session-lock-v1` guarantees fail-closed blanking on client disconnect, not that every compositor accepts replacing a dead lock (and pre-ACK `Pending` disconnects are not guaranteed replaceable even on compositors like `niri`). In-process recovery works across all `ext-session-lock-v1` compositors while keeping `exit` available as an explicit supervised terminal policy.
- **Keep permanent in-process parking with no recovery**: Rejected because any genuine runtime exception or plugin bug while locked permanently bricks interactive unlocking until manual TTY intervention.

## Consequences

- `GLOSSARY.md` distinguishes platform-owned **Lock cover** from disposable session-owned **Session-lock surface** regions.
- `SessionHost` routes all live owner faults (pure shell, primary window, window commands, surface events) through one typed disposition that retires the faulted generation once and separates diagnostic teardown latching from process exit so default `park` never exits silently.
- External lock coordinators (such as `z-shelld`, [z-shell ADR-0004](../../../z-shell/docs/adr/0004-cross-process-lock-and-idle-coordination.md)) must separate unlock-approval consumption from native unlock completion and bind host ownership to the active connection so recovered generations always have a valid fresh authentication path.

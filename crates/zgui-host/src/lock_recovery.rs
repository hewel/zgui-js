//! Phase-aware bounded in-process recovery and terminal policy for retained compositor locks.
use std::time::{Duration, Instant};

use zgui::{
    platform::{IdlePolicy, SessionLockState},
    view::DocumentId,
};

pub(crate) const MAX_ATTEMPTS: u8 = 3;
pub(crate) const BACKOFFS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
pub(crate) const HEALTHY_RESET: Duration = Duration::from_secs(30);

/// Terminal action when retained-lock recovery cannot continue safely in-process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LockFaultPolicy {
    /// Keep the Wayland connection alive fail-closed on the native Lock cover.
    #[default]
    Park,
    /// Exit non-zero (status 1) through normal shutdown without calling `unlock_and_destroy`.
    Exit,
}

impl LockFaultPolicy {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "park" => Ok(Self::Park),
            "exit" => Ok(Self::Exit),
            other => Err(format!(
                "invalid --lock-fault-policy value {other:?} (expected \"park\" or \"exit\")"
            )),
        }
    }
}

/// The committed owner target to rebuild on a due recovery edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryTarget {
    PureShell,
    Primary(DocumentId),
}

/// Immediate action requested after an owner fault or teardown failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FaultAction {
    /// Lock is not retained; apply ordinary unlocked host failure handling.
    NormalFail(String),
    /// Explicit unlock is already in flight; cancel recovery and let unlock sync complete.
    IgnoreUnlocking,
    /// Schedule one bounded in-process rebuild attempt at `due_at`.
    ScheduleRetry { attempt: u8, due_at: Instant },
    /// Enter absorbing fail-closed parking on the native Lock cover.
    TerminalPark(String),
    /// Exit non-zero cleanly without calling `unlock_and_destroy`.
    TerminalExit(String),
}

/// Result of checking whether a scheduled recovery attempt is due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DueAction {
    None,
    Rebuild { target: RecoveryTarget, attempt: u8 },
    TerminalPark(String),
    TerminalExit(String),
}

#[derive(Debug, Default)]
pub(crate) struct LockRecovery {
    policy: LockFaultPolicy,
    attempts_in_burst: u8,
    healthy_since: Option<Instant>,
    pending_retry_at: Option<Instant>,
    pending_target: Option<RecoveryTarget>,
    last_reason: Option<String>,
    parked: bool,
}

impl LockRecovery {
    #[must_use]
    pub(crate) fn new(policy: LockFaultPolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    #[must_use]
    pub(crate) fn is_parked(&self) -> bool {
        self.parked
    }

    #[must_use]
    pub(crate) fn is_waiting(&self) -> bool {
        self.pending_retry_at.is_some()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn attempts_in_burst(&self) -> u8 {
        self.attempts_in_burst
    }

    #[must_use]
    pub(crate) fn last_reason(&self) -> Option<&str> {
        self.last_reason.as_deref()
    }

    /// Observe native lock phase transitions and healthy uptime windows.
    pub(crate) fn observe_lock_state(&mut self, state: SessionLockState, now: Instant) {
        if self.parked {
            return;
        }
        match state {
            SessionLockState::Unlocked | SessionLockState::Refused => {
                self.attempts_in_burst = 0;
                self.healthy_since = None;
                self.pending_retry_at = None;
                self.pending_target = None;
                self.last_reason = None;
            }
            SessionLockState::Unlocking => {
                self.pending_retry_at = None;
                self.pending_target = None;
            }
            SessionLockState::Locked | SessionLockState::Pending => {
                self.maybe_reset_healthy(now);
            }
            SessionLockState::Finished => {}
            _ => {}
        }
    }

    /// Start tracking healthy uptime after a recovered generation commits cleanly.
    pub(crate) fn note_recovered_commit(&mut self, now: Instant) {
        if !self.parked {
            self.healthy_since = Some(now);
        }
    }

    /// Record a committed owner fault (or rejected recovery mount) and return its disposition.
    pub(crate) fn on_fault(
        &mut self,
        state: SessionLockState,
        now: Instant,
        clean_teardown: bool,
        target: RecoveryTarget,
        reason: String,
    ) -> FaultAction {
        if self.parked {
            return FaultAction::TerminalPark(
                self.last_reason.clone().unwrap_or(reason),
            );
        }
        if !state.is_retained() {
            return FaultAction::NormalFail(reason);
        }
        match state {
            SessionLockState::Unlocking => {
                self.pending_retry_at = None;
                self.pending_target = None;
                FaultAction::IgnoreUnlocking
            }
            SessionLockState::Finished => {
                self.enter_terminal(format!("compositor finished session lock: {reason}"))
            }
            SessionLockState::Locked | SessionLockState::Pending => {
                if !clean_teardown {
                    return self.enter_terminal(reason);
                }
                self.maybe_reset_healthy(now);
                self.healthy_since = None;
                if self.attempts_in_burst >= MAX_ATTEMPTS {
                    return self.enter_terminal(format!(
                        "retained-lock recovery budget exhausted ({MAX_ATTEMPTS} attempts): {reason}"
                    ));
                }
                let backoff = BACKOFFS[usize::from(self.attempts_in_burst)];
                self.attempts_in_burst += 1;
                let due_at = now + backoff;
                self.pending_retry_at = Some(due_at);
                self.pending_target = Some(target);
                self.last_reason = Some(reason);
                FaultAction::ScheduleRetry {
                    attempt: self.attempts_in_burst,
                    due_at,
                }
            }
            _ => self.enter_terminal(reason),
        }
    }

    /// Immediately terminate in-process recovery on a teardown leak/fault while locked.
    pub(crate) fn on_teardown_fault(
        &mut self,
        state: SessionLockState,
        reason: String,
    ) -> FaultAction {
        if self.parked {
            return FaultAction::TerminalPark(self.last_reason.clone().unwrap_or(reason));
        }
        if !state.is_retained() {
            return FaultAction::NormalFail(reason);
        }
        if state == SessionLockState::Unlocking {
            self.pending_retry_at = None;
            self.pending_target = None;
            return FaultAction::IgnoreUnlocking;
        }
        self.enter_terminal(reason)
    }

    /// Merge the pending retry deadline with existing idle policies.
    #[must_use]
    pub(crate) fn merge_idle(&self, base: IdlePolicy, now: Instant) -> IdlePolicy {
        if self.parked {
            return base;
        }
        let Some(deadline) = self.pending_retry_at else {
            return base;
        };
        if now >= deadline {
            return IdlePolicy::Spin;
        }
        match base {
            IdlePolicy::Spin => IdlePolicy::Spin,
            IdlePolicy::Block => IdlePolicy::BlockUntil(deadline),
            IdlePolicy::BlockUntil(other) => IdlePolicy::BlockUntil(other.min(deadline)),
            _ => base,
        }
    }

    /// Consume at most one due retry edge. Returns `DueAction::None` until `now >= due_at`.
    pub(crate) fn take_due(
        &mut self,
        state: SessionLockState,
        now: Instant,
        has_teardown_fault: bool,
    ) -> DueAction {
        if self.parked {
            return DueAction::None;
        }
        self.observe_lock_state(state, now);
        let Some(due_at) = self.pending_retry_at else {
            return DueAction::None;
        };
        if state == SessionLockState::Finished {
            let reason = self
                .last_reason
                .clone()
                .unwrap_or_else(|| "compositor finished session lock".to_owned());
            return match self.enter_terminal(format!("compositor finished session lock: {reason}"))
            {
                FaultAction::TerminalPark(msg) => DueAction::TerminalPark(msg),
                FaultAction::TerminalExit(msg) => DueAction::TerminalExit(msg),
                _ => DueAction::None,
            };
        }
        if has_teardown_fault {
            let reason = self
                .last_reason
                .clone()
                .unwrap_or_else(|| "E_TEARDOWN during retained lock".to_owned());
            return match self.enter_terminal(reason) {
                FaultAction::TerminalPark(msg) => DueAction::TerminalPark(msg),
                FaultAction::TerminalExit(msg) => DueAction::TerminalExit(msg),
                _ => DueAction::None,
            };
        }
        if !matches!(state, SessionLockState::Locked | SessionLockState::Pending) {
            self.pending_retry_at = None;
            self.pending_target = None;
            return DueAction::None;
        }
        if now < due_at {
            return DueAction::None;
        }
        // Consume the due edge before mounting so a nested fault or rejection never double-fires it.
        self.pending_retry_at = None;
        let Some(target) = self.pending_target.take() else {
            return DueAction::None;
        };
        DueAction::Rebuild {
            target,
            attempt: self.attempts_in_burst,
        }
    }

    fn maybe_reset_healthy(&mut self, now: Instant) {
        if self.pending_retry_at.is_none()
            && self
                .healthy_since
                .is_some_and(|since| now.saturating_duration_since(since) >= HEALTHY_RESET)
        {
            self.attempts_in_burst = 0;
            self.healthy_since = None;
        }
    }

    fn enter_terminal(&mut self, reason: String) -> FaultAction {
        self.pending_retry_at = None;
        self.pending_target = None;
        self.healthy_since = None;
        self.last_reason = Some(reason.clone());
        match self.policy {
            LockFaultPolicy::Park => {
                self.parked = true;
                FaultAction::TerminalPark(reason)
            }
            LockFaultPolicy::Exit => FaultAction::TerminalExit(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_backoffs_exhaust_into_configured_terminal_policy() {
        let base = Instant::now();
        for (policy, expect_park) in [
            (LockFaultPolicy::Park, true),
            (LockFaultPolicy::Exit, false),
        ] {
            let mut rec = LockRecovery::new(policy);
            let expected = [
                Duration::from_millis(250),
                Duration::from_secs(1),
                Duration::from_secs(2),
            ];
            let mut now = base;
            for (idx, delay) in expected.iter().enumerate() {
                let action = rec.on_fault(
                    SessionLockState::Locked,
                    now,
                    true,
                    RecoveryTarget::PureShell,
                    format!("fault {idx}"),
                );
                assert_eq!(
                    action,
                    FaultAction::ScheduleRetry {
                        attempt: (idx + 1) as u8,
                        due_at: now + *delay,
                    }
                );
                assert_eq!(
                    rec.merge_idle(IdlePolicy::Block, now),
                    IdlePolicy::BlockUntil(now + *delay)
                );
                assert_eq!(
                    rec.take_due(
                        SessionLockState::Locked,
                        now + *delay - Duration::from_millis(1),
                        false
                    ),
                    DueAction::None
                );
                now += *delay;
                assert_eq!(rec.merge_idle(IdlePolicy::Block, now), IdlePolicy::Spin);
                assert_eq!(
                    rec.take_due(SessionLockState::Locked, now, false),
                    DueAction::Rebuild {
                        target: RecoveryTarget::PureShell,
                        attempt: (idx + 1) as u8,
                    }
                );
                // Due edge is consumed once.
                assert_eq!(rec.take_due(SessionLockState::Locked, now, false), DueAction::None);
            }
            let terminal = rec.on_fault(
                SessionLockState::Locked,
                now,
                true,
                RecoveryTarget::PureShell,
                "fault 4".into(),
            );
            if expect_park {
                assert!(matches!(terminal, FaultAction::TerminalPark(_)));
                assert!(rec.is_parked());
                // Park is absorbing even on later calls.
                assert!(matches!(
                    rec.on_fault(
                        SessionLockState::Locked,
                        now + Duration::from_secs(120),
                        true,
                        RecoveryTarget::PureShell,
                        "later".into()
                    ),
                    FaultAction::TerminalPark(_)
                ));
            } else {
                assert!(matches!(terminal, FaultAction::TerminalExit(_)));
                assert!(!rec.is_parked());
            }
        }
    }

    #[test]
    fn healthy_uptime_and_unlock_reset_attempt_budget() {
        let base = Instant::now();
        let mut rec = LockRecovery::new(LockFaultPolicy::Park);
        let _ = rec.on_fault(
            SessionLockState::Locked,
            base,
            true,
            RecoveryTarget::PureShell,
            "f1".into(),
        );
        let t1 = base + Duration::from_millis(250);
        assert!(matches!(
            rec.take_due(SessionLockState::Locked, t1, false),
            DueAction::Rebuild { attempt: 1, .. }
        ));
        rec.note_recovered_commit(t1);

        // Before 30s, budget continues from attempt 2.
        let t2 = t1 + Duration::from_secs(29);
        assert_eq!(
            rec.on_fault(
                SessionLockState::Locked,
                t2,
                true,
                RecoveryTarget::PureShell,
                "f2".into()
            ),
            FaultAction::ScheduleRetry {
                attempt: 2,
                due_at: t2 + Duration::from_secs(1),
            }
        );
        let t3 = t2 + Duration::from_secs(1);
        assert!(matches!(
            rec.take_due(SessionLockState::Locked, t3, false),
            DueAction::Rebuild { attempt: 2, .. }
        ));
        rec.note_recovered_commit(t3);

        // After 30s of healthy committed uptime, budget resets to attempt 1.
        let t4 = t3 + HEALTHY_RESET;
        assert_eq!(
            rec.on_fault(
                SessionLockState::Locked,
                t4,
                true,
                RecoveryTarget::PureShell,
                "f3".into()
            ),
            FaultAction::ScheduleRetry {
                attempt: 1,
                due_at: t4 + Duration::from_millis(250),
            }
        );

        // Unlock cancels pending backoff and resets budget.
        rec.observe_lock_state(SessionLockState::Unlocked, t4 + Duration::from_millis(50));
        assert!(!rec.is_waiting());
        assert_eq!(rec.attempts_in_burst(), 0);
    }

    #[test]
    fn phase_specific_rules_and_teardown_fault_abort_immediately() {
        let now = Instant::now();
        let mut rec = LockRecovery::new(LockFaultPolicy::Exit);

        // Finished skips retries completely.
        assert!(matches!(
            rec.on_fault(
                SessionLockState::Finished,
                now,
                true,
                RecoveryTarget::PureShell,
                "inert".into()
            ),
            FaultAction::TerminalExit(_)
        ));

        // Unlocking cancels pending retry and does not exit.
        let mut unlocking = LockRecovery::new(LockFaultPolicy::Exit);
        let _ = unlocking.on_fault(
            SessionLockState::Pending,
            now,
            true,
            RecoveryTarget::PureShell,
            "during pending".into(),
        );
        assert!(unlocking.is_waiting());
        assert_eq!(
            unlocking.on_fault(
                SessionLockState::Unlocking,
                now + Duration::from_millis(10),
                true,
                RecoveryTarget::PureShell,
                "late fault".into()
            ),
            FaultAction::IgnoreUnlocking
        );
        assert!(!unlocking.is_waiting());

        // Dirty teardown aborts immediately without consuming retries.
        let mut dirty = LockRecovery::new(LockFaultPolicy::Park);
        assert!(matches!(
            dirty.on_fault(
                SessionLockState::Locked,
                now,
                false,
                RecoveryTarget::PureShell,
                "E_TEARDOWN".into()
            ),
            FaultAction::TerminalPark(_)
        ));
        assert!(dirty.is_parked());
        assert_eq!(dirty.attempts_in_burst(), 0);
    }

    #[test]
    fn merge_idle_respects_earlier_overlay_deadline_and_spin() {
        let now = Instant::now();
        let mut rec = LockRecovery::new(LockFaultPolicy::Park);
        let _ = rec.on_fault(
            SessionLockState::Locked,
            now,
            true,
            RecoveryTarget::PureShell,
            "fault".into(),
        );
        let retry_at = now + Duration::from_millis(250);
        let earlier = now + Duration::from_millis(100);
        let later = now + Duration::from_secs(1);

        assert_eq!(
            rec.merge_idle(IdlePolicy::BlockUntil(earlier), now),
            IdlePolicy::BlockUntil(earlier)
        );
        assert_eq!(
            rec.merge_idle(IdlePolicy::BlockUntil(later), now),
            IdlePolicy::BlockUntil(retry_at)
        );
        assert_eq!(rec.merge_idle(IdlePolicy::Spin, now), IdlePolicy::Spin);
    }
}

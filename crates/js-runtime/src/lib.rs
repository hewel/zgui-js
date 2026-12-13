#![deny(unsafe_code)]
//! Owner-thread Ibex runtime with bounded entries, explicit microtask checkpoints,
//! and verified module loading. Not a browser or a hostile-code sandbox.

mod brands;
mod callbacks;
mod code_cache;
pub mod helpers;
mod isolate_owner;
pub mod js;
mod memory;
mod modules;
mod panic_boundary;
mod rejections;
mod runtime;
mod state;
mod time_zone;
mod watchdog;
mod web_globals;

use state::State;
use std::{fmt, time::Duration};

/// Revision of the Ibex compiler and VM embedded in the host.
#[must_use]
pub fn engine_version() -> &'static str {
    include_str!("../../../vendor/ibex/REVISION").trim()
}

pub use brands::{
    Brand, new_branded, read_brand, read_brand_with, release_brand, try_read_brand,
    try_read_brand_with,
};
pub use callbacks::{
    CallbackMetrics, NativeCallback, new_closure, register_teardown_hook, set_tracked_slot,
};
pub use code_cache::{
    BYTECODE_FORMAT, MAX_CODE_CACHE_CONTAINER_BYTES, bytecode_origin, compile_module_bytecode,
    compile_module_bytecode_in_dir, compile_verified_module_bytecode, engine_abi_tag,
};
pub use helpers::{JsResult, PendingException};
pub use memory::{JsMemoryBreakdown, MAX_MEMORY_LIMIT_BYTES, MIN_MEMORY_LIMIT_BYTES};
pub use modules::{VerifiedModulePayload, VerifiedModuleProvider};
pub use runtime::{JsRuntime, JsTurn, StackMetrics};
pub use time_zone::{set_preview_time, system_locale};
pub use web_globals::{
    CRYPTO_STREAM_TAG, fill_splitmix64_bytes, set_abort_timeout_scheduler,
    set_deterministic_crypto, splitmix64_next,
};

/// Standard shared budget for the managed heap and ArrayBuffers (128 MiB).
pub const STANDARD_MEMORY_LIMIT_BYTES: usize = 128 * 1024 * 1024;
/// Extended shared budget for the managed heap and ArrayBuffers (256 MiB).
pub const EXTENDED_MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;
/// Standard entry-relative JavaScript stack window (1 MiB).
pub const STANDARD_STACK_LIMIT_BYTES: usize = 1024 * 1024;
/// Extended entry-relative JavaScript stack window (2 MiB).
pub const EXTENDED_STACK_LIMIT_BYTES: usize = 2 * 1024 * 1024;
/// Smallest configurable JavaScript stack window (32 KiB).
pub const MIN_STACK_LIMIT_BYTES: usize = 32 * 1024;
/// Largest configurable JavaScript stack window (16 MiB).
pub const MAX_STACK_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Standard desktop UI hard turn watchdog timeout (2 s).
pub const STANDARD_TURN_TIMEOUT: Duration = Duration::from_secs(2);
/// Extended desktop UI hard turn watchdog timeout (5 s).
pub const EXTENDED_TURN_TIMEOUT: Duration = Duration::from_secs(5);
/// Strict turn watchdog cap for pure Wayland shells, session locks, and extension overlays (1 s).
pub const SHELL_TURN_TIMEOUT: Duration = Duration::from_secs(1);
/// Standard cold mount and module evaluation timeout (2 s).
pub const STANDARD_MOUNT_TIMEOUT: Duration = Duration::from_secs(2);
/// Extended cold mount and module evaluation timeout (5 s).
pub const EXTENDED_MOUNT_TIMEOUT: Duration = Duration::from_secs(5);
/// Unified teardown and disposer cleanup deadline (500 ms).
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);
/// Smallest CLI-configurable live UI turn watchdog timeout (50 ms).
pub const MIN_TURN_TIMEOUT_MS: u64 = 50;
/// Largest CLI-configurable live UI turn watchdog timeout (60 s).
pub const MAX_TURN_TIMEOUT_MS: u64 = 60_000;

/// Resource policy for one JavaScript runtime. Durations bound JS, not native callbacks.
#[derive(Clone, Debug)]
pub struct RuntimeLimits {
    /// Permit guest `eval` and dynamic function constructors. Host scripts are independent.
    pub allow_eval: bool,
    /// Synchronous script and callback budget.
    pub entry_timeout: Duration,
    /// Independent budget for initial module evaluation and `mount()` tree construction.
    pub mount_timeout: Duration,
    /// Whole bootstrap budget, including module linking and top-level await.
    pub bootstrap_timeout: Duration,
    /// Independent deadline for explicit application cleanup.
    pub cleanup_timeout: Duration,
    /// Whole explicit microtask checkpoint budget used by `JsRuntime::pump_jobs`.
    pub job_timeout: Duration,
    /// Shared budget for the managed heap and ArrayBuffer backing stores, excluding host resources.
    pub memory_limit_bytes: usize,
    /// Entry-relative stack window, clamped to the owner thread's available native stack.
    pub stack_limit_bytes: usize,
    /// Maximum time spent invoking getters while formatting diagnostics.
    pub diagnostic_timeout: Duration,
    /// Maximum UTF-8 bytes retained per message and stack.
    pub max_diagnostic_bytes: usize,
    /// Maximum rejection identities retained across drains and checkpoint errors retained per run.
    pub max_tracked_rejections: usize,
}

impl RuntimeLimits {
    /// Standard desktop profile: 128 MiB reservation, 1 MiB stack, 2 s turn/mount, 500 ms cleanup.
    #[must_use]
    pub fn standard() -> Self {
        Self {
            allow_eval: false,
            entry_timeout: STANDARD_TURN_TIMEOUT,
            mount_timeout: STANDARD_MOUNT_TIMEOUT,
            bootstrap_timeout: STANDARD_MOUNT_TIMEOUT,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            job_timeout: STANDARD_TURN_TIMEOUT,
            memory_limit_bytes: STANDARD_MEMORY_LIMIT_BYTES,
            stack_limit_bytes: STANDARD_STACK_LIMIT_BYTES,
            diagnostic_timeout: Duration::from_millis(25),
            max_diagnostic_bytes: 16 * 1024,
            max_tracked_rejections: 256,
        }
    }

    /// Extended desktop profile: 256 MiB reservation, 2 MiB stack, 5 s turn/mount, 500 ms cleanup.
    #[must_use]
    pub fn extended() -> Self {
        Self {
            entry_timeout: EXTENDED_TURN_TIMEOUT,
            mount_timeout: EXTENDED_MOUNT_TIMEOUT,
            bootstrap_timeout: EXTENDED_MOUNT_TIMEOUT,
            job_timeout: EXTENDED_TURN_TIMEOUT,
            memory_limit_bytes: EXTENDED_MEMORY_LIMIT_BYTES,
            stack_limit_bytes: EXTENDED_STACK_LIMIT_BYTES,
            ..Self::standard()
        }
    }
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self::standard()
    }
}

/// Classifies a fault without retaining JS handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticKind {
    Engine,
    Exception,
    Interrupted,
    BudgetExceeded,
    PendingModule,
    InvalidLimits,
    Io,
}

/// Resource that caused a JavaScript allocation to fail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryFailure {
    ManagedHeapExhausted,
    BufferQuotaExceeded,
    CodeBudgetExceeded,
}

/// Reason execution was interrupted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptReason {
    Cancelled,
    Timeout,
    Terminated,
}

/// An owned diagnostic independent of the originating runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub memory_failure: Option<MemoryFailure>,
    pub interrupt_reason: Option<InterruptReason>,
    pub phase: &'static str,
    pub message: String,
    pub stack: Option<String>,
    /// Original generated stack, retained by a host when source mapping changes `stack`.
    pub generated_stack: Option<String>,
}

impl Diagnostic {
    pub fn new(kind: DiagnosticKind, phase: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            memory_failure: None,
            interrupt_reason: None,
            phase,
            message: message.into(),
            stack: None,
            generated_stack: None,
        }
    }

    #[must_use]
    pub fn with_memory_failure(mut self, failure: MemoryFailure) -> Self {
        self.memory_failure = Some(failure);
        self
    }

    #[must_use]
    pub fn with_interrupt_reason(mut self, reason: InterruptReason) -> Self {
        self.interrupt_reason = Some(reason);
        self
    }

    pub fn is_oom(&self) -> bool {
        self.memory_failure.is_some()
    }

    /// Unlike a backing-store quota denial, these failures poison the runtime.
    pub fn is_fatal_oom(&self) -> bool {
        matches!(
            self.memory_failure,
            Some(MemoryFailure::ManagedHeapExhausted | MemoryFailure::CodeBudgetExceeded)
        )
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.phase, self.message)?;
        if let Some(stack) = &self.stack {
            write!(f, "\n{stack}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Diagnostic {}

/// The outcome of one admission attempt for a dirty microtask checkpoint.
#[derive(Debug, Default)]
pub struct CheckpointReport {
    pub ran_checkpoint: bool,
    pub diagnostics: Vec<Diagnostic>,
}

/// String returned by the application's synchronous `runSmoke` export.
pub type SmokeResult = String;

/// An owned rejection transition with a stable ID across drains until eviction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RejectionUpdate {
    pub id: u64,
    pub handled: bool,
    pub diagnostic: Diagnostic,
}

/// Policy for unhandled rejections and tracker capacity overflows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RejectionPolicy {
    /// Fail on a net-unhandled rejection, eviction, or non-quiescing diagnostics.
    Strict,
    /// Return net transitions without failing on unhandled rejections or eviction.
    Log,
}

/// Rejection transitions and count of identities evicted before they could be handled.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct RejectionDrain {
    pub updates: Vec<RejectionUpdate>,
    pub dropped_rejections: usize,
}

pub(crate) mod activation;
#[cfg(feature = "ibex")]
mod ibex;
pub(crate) mod window_control;

use crate::dev_banner::BannerSeverity;
use crate::runtime_capabilities::{ResolvedCapabilities, RuntimeBindings};
use crate::{
    assets::{AssetSource, ContractFailure, MAX_SAFE_ID},
    bytecode_cache::BytecodeCache,
    dev_state::{DevStateScope, DevStateSnapshot, DevStateStore},
    environment::Environment,
    extensions::{
        bridge::{OverlayFailureInfo, OverlayPhase, ShellHostBridge},
        manifest::VerifiedOverlay,
        provider::{CompositeVerifiedModuleProvider, SharedRuntimeRegistry},
    },
    handoff::SessionHandoffSnapshot,
    package::Package,
    session_host::MountRegion,
    shell::{Authority, ContractPolicy, Monitor, Shell, ShellConfig},
    work::{StopStage, Work, WorkPhase, WorkSession},
};
use activation::ActivationTokens;
use js_runtime::{
    JsResult, JsRuntime, PendingException, RejectionPolicy, RuntimeLimits, register_teardown_hook,
    v8, v8_helpers,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};
use ui_bridge::{
    BridgeGroup, BridgeStep, DispatchOutcome, HostPort, UiBridge, registry::NodeRegistry,
};
use window_control::{WindowCommand, WindowControls, WindowState};
use zgui::{
    app::Fonts,
    platform::{BackgroundBlurMode, SessionLockState, Surface, SurfaceId, WakeReason, Waker},
    runtime::{AppTimers, ImageBlobs},
    view::{DocumentId, NodeId},
};

fn strict_v8_string(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::String>,
) -> JsResult<String> {
    let mut units = vec![0; value.length()];
    value.write_v2(s, 0, &mut units, v8::WriteFlags::empty());
    String::from_utf16(&units).map_err(|_| v8_helpers::throw_type_error(s, "invalid UTF-16 string"))
}

/// Typed session failure: engine diagnostics, sticky provider contracts, and
/// host invariants keep distinct categories through recovery classification.
#[derive(Debug)]
pub(crate) enum SessionError {
    Diagnostic(js_runtime::Diagnostic),
    Contract(ContractFailure),
    InvalidState(String),
    Style {
        code: &'static str,
        message: String,
        details: serde_json::Value,
    },
}
impl std::fmt::Display for SessionError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Diagnostic(diagnostic) => diagnostic.fmt(out),
            Self::Contract(failure) => failure.fmt(out),
            Self::InvalidState(message) => out.write_str(message),
            Self::Style {
                code,
                message,
                details,
            } => {
                write!(out, "{code}: {message}")?;
                if !details.is_null() {
                    write!(out, " {details}")?;
                }
                Ok(())
            }
        }
    }
}
impl std::error::Error for SessionError {}
impl From<js_runtime::Diagnostic> for SessionError {
    fn from(error: js_runtime::Diagnostic) -> Self {
        Self::Diagnostic(error)
    }
}
impl From<ContractFailure> for SessionError {
    fn from(error: ContractFailure) -> Self {
        Self::Contract(error)
    }
}
impl From<String> for SessionError {
    fn from(error: String) -> Self {
        Self::InvalidState(error)
    }
}
impl From<&str> for SessionError {
    fn from(error: &str) -> Self {
        Self::InvalidState(error.into())
    }
}
pub(crate) type Result<T> = std::result::Result<T, SessionError>;

/// Everything one session generation loads and mounts. Package metadata is
/// optional; without it the module is the host-owned integration baseline.
/// Packaged modules share a single `Rc<Package>` with zero source/style clones.
#[derive(Clone)]
pub(crate) enum SessionModule {
    Package(Rc<Package>),
    Inline {
        name: Arc<str>,
        source: Arc<str>,
        styles: Arc<[crate::package::Stylesheet]>,
    },
}

impl SessionModule {
    pub(crate) fn package(package: Rc<Package>) -> Self {
        Self::Package(package)
    }

    pub(crate) fn inline(
        name: impl Into<Arc<str>>,
        source: impl Into<Arc<str>>,
        styles: Vec<crate::package::Stylesheet>,
    ) -> Self {
        Self::Inline {
            name: name.into(),
            source: source.into(),
            styles: styles.into(),
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Package(package) => package.generated_entry(),
            Self::Inline { name, .. } => name,
        }
    }

    pub(crate) fn styles(&self) -> &[crate::package::Stylesheet] {
        match self {
            Self::Package(package) => &package.styles,
            Self::Inline { styles, .. } => styles,
        }
    }

    pub(crate) fn as_package(&self) -> Option<&Rc<Package>> {
        match self {
            Self::Package(package) => Some(package),
            Self::Inline { .. } => None,
        }
    }

    fn take_or_load_entry(&self) -> Result<crate::package::EntryPayload> {
        match self {
            Self::Package(package) => package
                .take_or_load_entry()
                .map_err(|error| SessionError::InvalidState(error.to_string())),
            Self::Inline { source, .. } => {
                Ok(crate::package::EntryPayload::Source(Arc::clone(source)))
            }
        }
    }

    /// The package declaration is the sole authority for dynamic shell surfaces.
    pub(crate) fn shell_authority(&self) -> Authority {
        if self
            .as_package()
            .is_some_and(|package| package.manifest.capabilities.shell_surfaces)
        {
            Authority::Allowed
        } else {
            Authority::Denied
        }
    }

    fn declares_session_lock(&self) -> bool {
        self.as_package()
            .is_some_and(|package| package.manifest.capabilities.session_lock)
    }
}

type TeardownReporter = Rc<dyn Fn(&ResourceCounts)>;

/// Bound strict rejection deferral while a slice leaves the V8 queue unexamined.
const MAX_DEFERRED_STRICT_REJECTION_SLICES: u8 = 8;

/// Dual admission strategy for `Session::checkpoint`:
/// Live runs use wall-clock admission cutoffs, never V8 interrupt deadlines.
/// Virtual-time preview admits a fixed number of macro steps per slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointAdmission {
    Live {
        macro_slice: Duration,
        microtask_tail: Duration,
    },
    Deterministic {
        max_macro_steps: usize,
    },
}

impl CheckpointAdmission {
    pub(crate) fn live_default() -> Self {
        if cfg!(debug_assertions) {
            Self::Live {
                macro_slice: Duration::from_millis(12),
                microtask_tail: Duration::from_millis(6),
            }
        } else {
            Self::Live {
                macro_slice: Duration::from_millis(6),
                microtask_tail: Duration::from_millis(3),
            }
        }
    }

    pub(crate) fn deterministic_default() -> Self {
        Self::Deterministic {
            max_macro_steps: 192,
        }
    }
}

/// Result of one `Session::checkpoint` slice separating owner progress from visual invalidation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CheckpointOutcome {
    pub(crate) worked: bool,
    pub(crate) needs_frame: bool,
}

/// Cumulative checkpoint pacing telemetry split between out-of-frame and in-frame turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckpointTelemetry {
    pub out_of_frame_count: u64,
    pub in_frame_count: u64,
    pub out_of_frame_total_us: u64,
    pub in_frame_total_us: u64,
    pub max_step_us: u64,
    pub soft_yields: u64,
    pub tail_overflows: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeoutPolicy {
    Live,
    Fixed,
}

/// Execution and provider policy is fixed before the application module is evaluated.
#[derive(Clone)]
pub(crate) struct SessionPolicy {
    limits: RuntimeLimits,
    timeout_policy: TimeoutPolicy,
    checkpoint_admission: CheckpointAdmission,
    memory_limit_override: Option<usize>,
    stack_limit_override: Option<usize>,
    turn_timeout_override: Option<Duration>,
    deadline: Option<Rc<Cell<Instant>>>,
    environment: Option<Rc<Environment>>,
    strict_rejections: bool,
    package_preflight: bool,
    assets: AssetSource,
    launch: crate::work::Launch,
    bindings: Option<Rc<RuntimeBindings>>,
    reduced_motion: Option<bool>,
    teardown_reporter: Option<TeardownReporter>,
    retired_telemetry: Option<Rc<Cell<Option<RuntimeTelemetry>>>>,
    retired_work_counts: Option<Rc<Cell<ui_bridge::WorkCounts>>>,
    sample_peak_heap: bool,
    session_lock: Option<SessionLockState>,
    dev_state: bool,
    hydrated_dev_state: Option<DevStateSnapshot>,
    extension_overlay: Option<Rc<VerifiedOverlay>>,
    bytecode_cache: Option<Rc<BytecodeCache>>,
    incoming_handoff: Option<SessionHandoffSnapshot>,
    safe_base_shell: bool,
    last_overlay_failure: Option<OverlayFailureInfo>,
    pub(crate) capture_registry: Option<crate::offscreen_capture::CaptureRegistry>,
}
impl SessionPolicy {
    /// Ordinary live execution: wall clock, ambient limits, and package assets
    /// on the shared worker pool. Unhandled rejections fault under a retained lock.
    pub(crate) fn live(executor: host_services::Executor) -> Self {
        Self {
            limits: RuntimeLimits::default(),
            timeout_policy: TimeoutPolicy::Live,
            checkpoint_admission: CheckpointAdmission::live_default(),
            memory_limit_override: None,
            stack_limit_override: None,
            turn_timeout_override: None,
            deadline: None,
            environment: None,
            strict_rejections: false,
            package_preflight: false,
            assets: AssetSource::Live(executor),
            launch: Default::default(),
            bindings: None,
            reduced_motion: None,
            teardown_reporter: None,
            retired_telemetry: None,
            retired_work_counts: None,
            sample_peak_heap: false,
            session_lock: None,
            dev_state: false,
            hydrated_dev_state: None,
            extension_overlay: None,
            bytecode_cache: None,
            incoming_handoff: None,
            safe_base_shell: false,
            last_overlay_failure: None,
            capture_registry: None,
        }
    }
    /// Deterministic preview execution: supplied limits, an enclosing deadline,
    /// the virtual environment, strict rejection handling and fixture assets.
    pub(crate) fn preview(
        limits: RuntimeLimits,
        deadline: Rc<Cell<Instant>>,
        environment: Rc<Environment>,
        fixtures: Rc<crate::assets::fixture::FixtureRuntime>,
    ) -> Self {
        Self::fixture(limits, Some(deadline), environment, fixtures)
    }

    fn fixture(
        limits: RuntimeLimits,
        deadline: Option<Rc<Cell<Instant>>>,
        environment: Rc<Environment>,
        fixtures: Rc<crate::assets::fixture::FixtureRuntime>,
    ) -> Self {
        let checkpoint_admission = if environment.is_virtual() {
            CheckpointAdmission::deterministic_default()
        } else {
            CheckpointAdmission::live_default()
        };
        Self {
            limits,
            timeout_policy: TimeoutPolicy::Fixed,
            checkpoint_admission,
            memory_limit_override: None,
            stack_limit_override: None,
            turn_timeout_override: None,
            deadline,
            environment: Some(environment),
            strict_rejections: true,
            package_preflight: false,
            assets: AssetSource::Fixture(fixtures),
            launch: Default::default(),
            bindings: None,
            reduced_motion: Some(false),
            teardown_reporter: None,
            retired_telemetry: None,
            retired_work_counts: None,
            sample_peak_heap: false,
            session_lock: None,
            dev_state: false,
            hydrated_dev_state: None,
            extension_overlay: None,
            bytecode_cache: None,
            incoming_handoff: None,
            safe_base_shell: false,
            last_overlay_failure: None,
            capture_registry: None,
        }
    }

    pub(crate) fn package_preflight() -> Self {
        let environment =
            Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
        let fixtures = crate::assets::fixture::FixtureRuntime::new(
            crate::assets::fixture::FixtureDefinition::package_preflight(),
            Rc::clone(&environment),
        );
        Self {
            package_preflight: true,
            timeout_policy: TimeoutPolicy::Live,
            ..Self::fixture(RuntimeLimits::default(), None, environment, fixtures)
        }
    }
    /// Install the explicit launch bindings shared by all live candidates.
    #[must_use]
    pub(crate) fn with_runtime_bindings(mut self, bindings: RuntimeBindings) -> Self {
        self.bindings = (!bindings.is_empty()).then(|| Rc::new(bindings));
        self
    }

    pub(crate) fn set_launch(
        &mut self,
        activation: crate::invocation::Activation,
        inbox: Option<Arc<crate::instance::Inbox>>,
    ) {
        self.launch = crate::work::Launch {
            initial: Some(Rc::new(activation.info)),
            token: activation
                .token
                .map(|token| Rc::new(RefCell::new(Some(token)))),
            inbox,
        };
    }

    pub(crate) fn with_reduced_motion(mut self, reduced_motion: bool) -> Self {
        self.reduced_motion = Some(reduced_motion);
        self
    }

    pub(crate) fn with_memory_limit_bytes(mut self, memory_limit_bytes: usize) -> Self {
        self.memory_limit_override = Some(memory_limit_bytes);
        self.limits.memory_limit_bytes = memory_limit_bytes;
        self
    }

    pub(crate) fn with_stack_limit_bytes(mut self, stack_limit_bytes: usize) -> Self {
        self.stack_limit_override = Some(stack_limit_bytes);
        self.limits.stack_limit_bytes = stack_limit_bytes;
        self
    }

    pub(crate) fn with_turn_timeout(mut self, turn_timeout: Duration) -> Self {
        self.turn_timeout_override = Some(turn_timeout);
        self.limits.entry_timeout = turn_timeout;
        self.limits.job_timeout = turn_timeout;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_checkpoint_admission(mut self, admission: CheckpointAdmission) -> Self {
        self.checkpoint_admission = admission;
        self
    }

    pub(crate) fn with_session_lock(mut self, state: Option<SessionLockState>) -> Self {
        self.session_lock = state;
        self
    }

    #[must_use]
    pub(crate) fn with_capture_registry(
        mut self,
        registry: Option<crate::offscreen_capture::CaptureRegistry>,
    ) -> Self {
        self.capture_registry = registry;
        self
    }

    pub(crate) fn with_preview_telemetry(
        mut self,
        retired: Rc<Cell<Option<RuntimeTelemetry>>>,
        sample_peak_heap: bool,
    ) -> Self {
        self.retired_telemetry = Some(retired);
        self.sample_peak_heap = sample_peak_heap;
        self
    }

    pub(crate) fn with_retired_work_counts(
        mut self,
        retired: Rc<Cell<ui_bridge::WorkCounts>>,
    ) -> Self {
        self.retired_work_counts = Some(retired);
        self
    }

    /// Enable the dev-only bounded plain-data reload snapshot channel.
    pub(crate) fn with_dev_state(mut self, enabled: bool) -> Self {
        self.dev_state = enabled;
        self
    }

    /// Attach a compatible plain-data snapshot captured from the settled predecessor.
    pub(crate) fn with_hydrated_dev_state(mut self, snapshot: Option<DevStateSnapshot>) -> Self {
        self.hydrated_dev_state = snapshot;
        self
    }

    /// Whether the dev-only reload snapshot channel is active.
    pub(crate) fn dev_state_enabled(&self) -> bool {
        self.dev_state
    }

    /// Report residual external leases to the live application on any retirement path.
    pub(crate) fn with_teardown_reporter(mut self, reporter: TeardownReporter) -> Self {
        self.teardown_reporter = Some(reporter);
        self
    }

    pub(crate) fn with_extension_overlay(mut self, overlay: Option<Rc<VerifiedOverlay>>) -> Self {
        self.extension_overlay = overlay;
        self
    }

    pub(crate) fn with_bytecode_cache(mut self, cache: Option<Rc<BytecodeCache>>) -> Self {
        self.bytecode_cache = cache;
        self
    }

    pub(crate) fn with_safe_base_shell(mut self, safe_base_shell: bool) -> Self {
        self.safe_base_shell = safe_base_shell;
        self
    }

    pub(crate) fn with_last_overlay_failure(mut self, failure: Option<OverlayFailureInfo>) -> Self {
        self.last_overlay_failure = failure;
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResourceCounts {
    pub nodes: usize,
    pub wrappers: usize,
    pub callbacks: usize,
    pub focus_traps: usize,
    pub scroll_locks: usize,
    pub timers: usize,
    pub frame_callbacks: usize,
    pub requests: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub image_handles: usize,
    pub frame_streams: usize,
    pub imported_frame_fds: usize,
    /// Unix socket clients still open after application cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub unix_sockets: usize,
    /// Child process groups not yet closed and reaped.
    #[serde(skip_serializing_if = "is_zero")]
    pub child_processes: usize,
    /// Inbound control handlers still registered.
    #[serde(skip_serializing_if = "is_zero")]
    pub control_listeners: usize,
    /// Open SQLite database handles still retained after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub sqlite_databases: usize,
    /// Active SQLite transactions still open after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub sqlite_transactions: usize,
    /// Open local file or directory capability handles still retained after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub file_handles: usize,
    /// Active directory watchers still running after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub fs_watchers: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub system_file_handles: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub file_jobs: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub file_conflicts: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub volume_watchers: usize,
    /// In-flight HTTP requests or open HTTP response body streams still active after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub http_requests: usize,
    /// Open Server-Sent Events streams still active after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub event_streams: usize,
    /// Open WebSocket connections still active after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub web_sockets: usize,
    /// Active internal drag sessions still retained after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub active_drags: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub canvas_scenes: usize,
    /// Isolated background JS compute workers still open after cleanup.
    #[serde(skip_serializing_if = "is_zero")]
    pub workers: usize,
    /// Native auxiliary shell surfaces still registered with the platform.
    pub shell_surfaces: usize,
    pub fonts: usize,
    pub engine_alive: bool,
}

impl ResourceCounts {
    fn warning_detail(&self) -> String {
        use std::fmt::Write as _;

        let mut detail = format!("nodes={} callbacks={}", self.nodes, self.callbacks);
        for (name, count) in [
            ("wrappers", self.wrappers),
            ("focusTraps", self.focus_traps),
            ("scrollLocks", self.scroll_locks),
            ("timers", self.timers),
            ("frameCallbacks", self.frame_callbacks),
            ("requests", self.requests),
            ("imageHandles", self.image_handles),
            ("frameStreams", self.frame_streams),
            ("importedFrameFds", self.imported_frame_fds),
            ("unixSockets", self.unix_sockets),
            ("childProcesses", self.child_processes),
            ("controlListeners", self.control_listeners),
            ("sqliteDatabases", self.sqlite_databases),
            ("sqliteTransactions", self.sqlite_transactions),
            ("fileHandles", self.file_handles),
            ("fsWatchers", self.fs_watchers),
            ("systemFileHandles", self.system_file_handles),
            ("fileJobs", self.file_jobs),
            ("fileConflicts", self.file_conflicts),
            ("volumeWatchers", self.volume_watchers),
            ("httpRequests", self.http_requests),
            ("eventStreams", self.event_streams),
            ("webSockets", self.web_sockets),
            ("activeDrags", self.active_drags),
            ("canvasScenes", self.canvas_scenes),
            ("workers", self.workers),
            ("shellSurfaces", self.shell_surfaces),
            ("fonts", self.fonts),
        ] {
            if count != 0 {
                write!(detail, " {name}={count}").expect("write to String");
            }
        }
        detail
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RetirementFailure {
    Contract(ContractFailure),
    Cleanup(js_runtime::Diagnostic),
}

#[derive(Clone, Debug)]
pub(crate) struct SessionRetirement {
    pub generation: u64,
    pub before: ResourceCounts,
    pub counts: ResourceCounts,
    pub failure: Option<RetirementFailure>,
    pub telemetry: Option<RuntimeTelemetry>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcessMemory {
    pub rss_bytes: u64,
    pub pss_bytes: u64,
    pub pss_anon_bytes: u64,
    pub pss_file_bytes: u64,
    pub private_clean_bytes: u64,
    pub private_dirty_bytes: u64,
    pub uss_bytes: u64,
}

impl ProcessMemory {
    pub(crate) fn merge(current: Option<Self>, next: Option<Self>) -> Option<Self> {
        match (current, next) {
            (None, other) | (other, None) => other,
            (Some(a), Some(b)) => Some(Self {
                rss_bytes: a.rss_bytes.max(b.rss_bytes),
                pss_bytes: a.pss_bytes.max(b.pss_bytes),
                pss_anon_bytes: a.pss_anon_bytes.max(b.pss_anon_bytes),
                pss_file_bytes: a.pss_file_bytes.max(b.pss_file_bytes),
                private_clean_bytes: a.private_clean_bytes.max(b.private_clean_bytes),
                private_dirty_bytes: a.private_dirty_bytes.max(b.private_dirty_bytes),
                uss_bytes: a.uss_bytes.max(b.uss_bytes),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RuntimeTelemetry {
    pub max_entry_duration: Duration,
    /// Highest sampled engine memory before retirement GC, including rejected V8 bootstraps.
    pub js_heap_bytes: u64,
    /// Current engine memory; collected before disposers when retirement telemetry is enabled.
    pub js_heap_live_bytes: u64,
    /// Engine memory after disposers, collected when retirement telemetry is enabled.
    pub js_heap_post_dispose_bytes: u64,
    /// Effective engine memory limit configured for this session generation.
    pub js_memory_limit_bytes: usize,
    pub js_stack_limit_bytes: usize,
    /// Linux `/proc/self/smaps_rollup` process memory snapshot sampled before disposal.
    pub process_memory: Option<ProcessMemory>,
}

impl RuntimeTelemetry {
    fn live(engine: &mut JsRuntime) -> Self {
        let live = engine.memory_usage_bytes();
        Self {
            max_entry_duration: engine.max_entry_duration(),
            js_heap_bytes: live.max(engine.peak_memory_usage_bytes()),
            js_heap_live_bytes: live,
            js_memory_limit_bytes: engine.memory_limit_bytes(),
            js_stack_limit_bytes: engine.stack_limit_bytes(),
            ..Self::default()
        }
    }

    // Combine completed generations, not intermediate samples within a generation.
    pub(crate) fn merge(current: Option<Self>, next: Option<Self>) -> Option<Self> {
        match (current, next) {
            (None, other) | (other, None) => other,
            (Some(a), Some(b)) => Some(Self {
                max_entry_duration: a.max_entry_duration.max(b.max_entry_duration),
                js_heap_bytes: a.js_heap_bytes.max(b.js_heap_bytes),
                js_heap_live_bytes: a.js_heap_live_bytes.max(b.js_heap_live_bytes),
                js_heap_post_dispose_bytes: a
                    .js_heap_post_dispose_bytes
                    .max(b.js_heap_post_dispose_bytes),
                js_memory_limit_bytes: b.js_memory_limit_bytes.max(a.js_memory_limit_bytes),
                js_stack_limit_bytes: b.js_stack_limit_bytes.max(a.js_stack_limit_bytes),
                process_memory: ProcessMemory::merge(a.process_memory, b.process_memory),
            }),
        }
    }
}

#[derive(Default)]
struct FontValidationCache {
    /// Last validated `(optional_dom_rev, style_rev, configures, color_scheme, bridge_font_rev)`.
    /// `optional_dom_rev` is `None` when no dynamic stylesheet or inline font sources exist.
    revision: Option<(Option<u64>, u64, u64, zgui_style::ColorScheme, u64)>,
    /// Cached `((active_styles_epoch, shell_stylesheets_epoch, runtime_stylesheets_rev), may_vary)`
    /// across the region's combined stylesheet set so unchanged sheets skip DOM-revision scans.
    sheets_gate: Option<((u64, u64, u64), bool)>,
    /// Strong refs to one `ComputedStyle` per validated `Font` pointer from the previous scan.
    /// Holding strong refs prevents pointer-reuse ABA while allowing O(1) skips; replaced on
    /// every scan so retired styles are never retained.
    validated_fonts: std::collections::HashMap<usize, zgui_css::ComputedStyle>,
    style_epoch: Option<(u64, u64, zgui_style::ColorScheme)>,
}

/// The bridge and native root owned together, until the surface is closed.
pub(crate) struct SessionRegion {
    pub(crate) region: MountRegion,
    pub(crate) bridge: Rc<UiBridge>,
    pub(crate) surface: SurfaceId,
    pub(crate) name: String,
    disposer: RefCell<Option<v8::Global<v8::Function>>>,
    lock_claim: Option<std::sync::Weak<dyn Surface>>,
    font_validation: RefCell<FontValidationCache>,
}

impl SessionRegion {
    pub(crate) fn is_lock_surface(&self) -> bool {
        self.lock_claim.is_some()
    }
}

enum Startup {
    Primary {
        region: MountRegion,
        surface: SurfaceId,
    },
    Shell {
        fonts: Fonts,
        timers: AppTimers,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum DevHeapWatermark {
    #[default]
    Normal,
    Warning,
    Critical,
}

pub(crate) struct DevWarning {
    pub(crate) severity: BannerSeverity,
    pub(crate) title: &'static str,
    pub(crate) detail: String,
}

pub(crate) struct Session {
    disposer: RefCell<Option<v8::Global<v8::Function>>>,
    primary: Option<Rc<SessionRegion>>,
    layers: RefCell<BTreeMap<u32, Rc<SessionRegion>>>,
    shell_stylesheets: RefCell<Vec<(String, String)>>,
    active_styles_epoch: Cell<u64>,
    shell_stylesheets_epoch: Cell<u64>,
    shell_surfaces: Cell<usize>,
    pub(crate) bridges: Rc<BridgeGroup>,
    pub(crate) shell: Rc<Shell>,
    window_controls: Rc<WindowControls>,
    pub(crate) work: Rc<Work>,
    pub(crate) dnd: crate::dnd::DndState,
    activation: ActivationTokens,
    surface_caps_lock: RefCell<std::collections::HashMap<SurfaceId, bool>>,
    dev_state: Option<Rc<RefCell<DevStateStore>>>,
    shell_host: Option<Rc<ShellHostBridge>>,
    effective_capabilities: Arc<crate::package::Capabilities>,
    platform_surfaces: RefCell<std::collections::HashMap<SurfaceId, std::sync::Weak<dyn Surface>>>,
    pub(crate) engine: RefCell<Option<JsRuntime>>,
    #[cfg(feature = "ibex")]
    ibex: RefCell<Option<ibex::Engine>>,
    pub(crate) mount_duration: Cell<Duration>,
    font_leases: RefCell<Vec<zgui::app::fonts::FontLease>>,
    reported_unregistered_fonts: RefCell<std::collections::BTreeSet<String>>,
    pub(crate) fonts: Fonts,
    telemetry: Cell<Option<RuntimeTelemetry>>,
    dev_heap_watermark: Cell<DevHeapWatermark>,
    last_dev_heap_gc: Cell<Option<(DevHeapWatermark, Instant)>>,
    last_dev_slow_turn: Cell<Option<Instant>>,
    dev_warning: RefCell<Option<DevWarning>>,
    pub(crate) shutdown_started: Cell<bool>,
    mount_started: Cell<bool>,
    staged: Cell<bool>,
    stylesheet_installed: Cell<bool>,
    contract_reported: Cell<bool>,
    pub(crate) generation: u64,
    pub(crate) frames: Cell<usize>,
    module: SessionModule,
    active_styles: RefCell<Arc<[crate::package::Stylesheet]>>,
    active_package: RefCell<Option<Rc<Package>>>,
    fault: RefCell<Option<SessionError>>,
    retired: RefCell<Option<SessionRetirement>>,
    retirement_reported: Cell<bool>,
    policy: SessionPolicy,
    reduced_motion: Cell<bool>,
    background_blur_mode: Cell<BackgroundBlurMode>,
    checkpoint_cursor: Cell<usize>,
    phase0_cursor: Cell<bool>,
    checkpoint_telemetry: Cell<CheckpointTelemetry>,
    deferred_strict_rejection_slices: Cell<u8>,
    last_blob_revocations: Cell<u64>,
    pending_cross_surface_frame: Cell<bool>,
    waker: Arc<dyn Waker>,
    notifications_after: Cell<u32>,
}

impl Session {
    /// Pure module preflight: bridge mutation is disabled until mount's turn.
    pub(crate) fn prepare(
        region: MountRegion,
        module: SessionModule,
        generation: u64,
        waker: Arc<dyn Waker>,
        surface: SurfaceId,
        policy: SessionPolicy,
    ) -> Result<Rc<Self>> {
        Self::prepare_inner(
            Startup::Primary { region, surface },
            module,
            generation,
            waker,
            policy,
        )
    }

    /// Pure preflight without a document, window or mount root.
    pub(crate) fn prepare_shell(
        fonts: Fonts,
        timers: AppTimers,
        module: SessionModule,
        generation: u64,
        waker: Arc<dyn Waker>,
        policy: SessionPolicy,
    ) -> Result<Rc<Self>> {
        if module.shell_authority() != Authority::Allowed && !module.declares_session_lock() {
            return Err(ContractFailure { code: "E_CAPABILITY", message: "pure-shell startup requires capabilities.shellSurfaces or capabilities.sessionLock".into() }.into());
        }
        Self::prepare_inner(
            Startup::Shell { fonts, timers },
            module,
            generation,
            waker,
            policy,
        )
    }

    fn prepare_inner(
        startup: Startup,
        module: SessionModule,
        generation: u64,
        waker: Arc<dyn Waker>,
        policy: SessionPolicy,
    ) -> Result<Rc<Self>> {
        if generation > MAX_SAFE_ID {
            return Err("session generation exhausted".into());
        }
        let active_overlay = if module.as_package().is_some() && !policy.safe_base_shell {
            policy.extension_overlay.clone()
        } else {
            None
        };
        let effective_capabilities = Arc::new(if let Some(package) = module.as_package() {
            if let Some(overlay) = &active_overlay {
                package
                    .manifest
                    .capabilities
                    .merge_overlay(&overlay.effective_host_capabilities)
                    .map_err(SessionError::InvalidState)?
            } else {
                package.manifest.capabilities.clone()
            }
        } else {
            crate::package::Capabilities::default()
        });
        let resolved = if module.as_package().is_some() {
            match &policy.assets {
                AssetSource::Live(_) => ResolvedCapabilities::live(
                    &effective_capabilities,
                    policy
                        .bindings
                        .as_deref()
                        .unwrap_or(&RuntimeBindings::default()),
                    |key| std::env::var_os(key),
                ),
                AssetSource::Fixture(fixture) => {
                    fixture.resolve_capabilities(&effective_capabilities)
                }
            }?
        } else {
            ResolvedCapabilities::default()
        };
        let mut combined_styles = module.styles().to_vec();
        if let Some(overlay) = &active_overlay {
            combined_styles.extend(overlay.styles.iter().cloned());
        }
        let fonts = match &startup {
            Startup::Primary { region, .. } => region.fonts.clone(),
            Startup::Shell { fonts, .. } => fonts.clone(),
        };
        let mut effective_limits = policy.limits.clone();
        if let Some(package) = module.as_package() {
            let profile = package.manifest.resource_profile;
            effective_limits.memory_limit_bytes = profile.memory_limit_bytes();
            effective_limits.stack_limit_bytes = profile.stack_limit_bytes();
            if policy.timeout_policy == TimeoutPolicy::Live {
                effective_limits.entry_timeout = profile.turn_timeout();
                effective_limits.job_timeout = profile.turn_timeout();
                effective_limits.mount_timeout = profile.mount_timeout();
                effective_limits.bootstrap_timeout = profile.mount_timeout();
                effective_limits.cleanup_timeout = js_runtime::DEFAULT_CLEANUP_TIMEOUT;
            }
        }
        if policy.timeout_policy == TimeoutPolicy::Live {
            let shell_strict = matches!(startup, Startup::Shell { .. })
                || active_overlay.is_some()
                || policy.session_lock.is_some()
                || module.declares_session_lock();
            if shell_strict {
                effective_limits.entry_timeout = effective_limits
                    .entry_timeout
                    .min(js_runtime::SHELL_TURN_TIMEOUT);
                effective_limits.job_timeout = effective_limits
                    .job_timeout
                    .min(js_runtime::SHELL_TURN_TIMEOUT);
            }
        }
        if let Some(memory_limit_bytes) = policy.memory_limit_override {
            effective_limits.memory_limit_bytes = memory_limit_bytes;
        }
        if let Some(stack_limit_bytes) = policy.stack_limit_override {
            effective_limits.stack_limit_bytes = stack_limit_bytes;
        }
        if let Some(turn_timeout) = policy.turn_timeout_override {
            effective_limits.entry_timeout = turn_timeout;
            effective_limits.job_timeout = turn_timeout;
            effective_limits.mount_timeout = effective_limits.mount_timeout.max(turn_timeout);
            effective_limits.bootstrap_timeout = effective_limits
                .bootstrap_timeout
                .max(effective_limits.mount_timeout);
        }
        let mut font_families = std::collections::BTreeSet::new();
        for sheet in &combined_styles {
            let summary = zgui_style::preflight_stylesheet(&sheet.css).map_err(|error| {
                SessionError::Style {
                    code: "E_STYLE_PROFILE",
                    message: format!("stylesheet {} rejected", sheet.path),
                    details: serde_json::to_value(error)
                        .expect("native stylesheet diagnostics serialize"),
                }
            })?;
            font_families.extend(summary.font_families);
        }
        let mut font_leases = Vec::new();
        if let Some(package) = module.as_package() {
            for font in &package.manifest.fonts {
                let bytes = package
                    .asset_data(&font.path)
                    .ok_or("verified package font is missing")?;
                let lease = fonts
                    .register_scoped(Arc::new(bytes), &font.family)
                    .map_err(|error| SessionError::Style {
                        code: "E_FONT",
                        message: format!(
                            "font {} as {:?} rejected: {error:?}",
                            font.path, font.family
                        ),
                        details: serde_json::Value::Null,
                    })?;
                font_leases.push(lease);
            }
        }
        for family in font_families {
            if !is_css_generic_font_family(&family) && !fonts.contains_family(&family) {
                return Err(SessionError::Style {
                    code: "E_FONT_FAMILY",
                    message: format!("FONT_FAMILY_UNREGISTERED: {family:?} is not registered"),
                    details: serde_json::Value::Null,
                });
            }
        }
        #[cfg(feature = "ibex")]
        ibex::validate(&startup, &module, &policy)?;
        let mut extension_module_provider: Option<Rc<dyn js_runtime::VerifiedModuleProvider>> =
            None;
        let session = Rc::new_cyclic(|weak: &Weak<Self>| {
            let bridges = Rc::new(if policy.dev_state_enabled() {
                BridgeGroup::with_large_children_warnings()
            } else {
                BridgeGroup::new()
            });
            let contract = if policy.strict_rejections {
                ContractPolicy::Sticky
            } else {
                ContractPolicy::Throw
            };
            let lock_authority = if policy.session_lock.is_some() && module.declares_session_lock()
            {
                Authority::Allowed
            } else {
                Authority::Denied
            };
            let window_authority = if matches!(startup, Startup::Primary { .. })
                || module.shell_authority() == Authority::Allowed
            {
                Authority::Allowed
            } else {
                Authority::Denied
            };
            let shell = Shell::new(
                ShellConfig {
                    generation,
                    authority: module.shell_authority(),
                    window_authority,
                    lock_authority,
                    overlay_active: active_overlay.is_some(),
                    lock_state: policy.session_lock.unwrap_or_default(),
                    contract,
                },
                waker.clone(),
            );
            let window_controls = WindowControls::new(waker.clone());
            let work_session = WorkSession {
                package: module.as_package().cloned(),
                capabilities: Arc::clone(&effective_capabilities),
                generation,
                assets: policy.assets.clone(),
                fonts: fonts.clone(),
                offscreen_capture_supported: policy.capture_registry.is_some(),
                launch: policy.launch.clone(),
                resolved,
            };
            let initial_reduced_motion = policy.reduced_motion.unwrap_or(false);
            shell.seed_reduced_motion(initial_reduced_motion);
            let (primary, work, activation) = match startup {
                Startup::Primary { region, surface } => {
                    let initial_title = module
                        .as_package()
                        .and_then(|pkg| pkg.manifest.window.as_ref())
                        .and_then(|win| win.title.clone())
                        .unwrap_or_else(|| "zgui-js".into());
                    window_controls.seed_surface(
                        surface,
                        WindowState {
                            title: initial_title,
                            ..WindowState::default()
                        },
                    );
                    let work = Work::new(work_session, region.host.clone(), surface, waker.clone());
                    let options = ui_bridge::BridgeOptions {
                        strict_styles: policy.strict_rejections,
                        reduced_motion: initial_reduced_motion,
                        background_blur_mode: BackgroundBlurMode::None,
                        defer_stylesheet_install: true,
                    };
                    let region = Rc::new(Self::build_region(
                        region,
                        "main".into(),
                        surface,
                        generation,
                        options,
                        waker.clone(),
                        weak.clone(),
                    ));
                    bridges.add(&region.bridge);
                    (Some(region), work, ActivationTokens::new(None))
                }
                Startup::Shell { timers, .. } => (
                    None,
                    Work::new_shell(work_session, timers.clone(), waker.clone()),
                    ActivationTokens::new(Some(timers)),
                ),
            };
            work.guard_cleanup_with(shell.clone());
            work.set_gesture_source(bridges.clone());
            let resolver_weak = weak.clone();
            work.set_capture_target_resolver(Rc::new(move |node: &ui_bridge::NativeNode| {
                let Some(session) = resolver_weak.upgrade() else {
                    return Err(crate::work::CaptureTargetError::StaleOrForeign(
                        "native session is disposed".into(),
                    ));
                };
                let mut last_err = None;
                for owned in session
                    .primary
                    .iter()
                    .chain(session.layers.borrow().values())
                {
                    match owned.bridge.resolve_owned_native_node(node) {
                        Ok(native) => {
                            let is_secure_subtree = owned
                                .bridge
                                .has_secure_in_chain_or_subtree(node)
                                .map_err(|e| {
                                    crate::work::CaptureTargetError::StaleOrForeign(e.to_string())
                                })?;
                            return Ok(crate::work::ResolvedCaptureTarget {
                                document: owned.region.document,
                                native,
                                is_lock_surface: owned.is_lock_surface(),
                                is_secure_subtree,
                            });
                        }
                        Err(err) => last_err = Some(err),
                    }
                }
                Err(crate::work::CaptureTargetError::StaleOrForeign(
                    last_err.unwrap_or_else(|| {
                        "native node does not belong to an active surface".into()
                    }),
                ))
            }));
            let dev_state = if policy.dev_state {
                let scope = DevStateScope::for_module(&module);
                Some(Rc::new(RefCell::new(DevStateStore::new(
                    policy.hydrated_dev_state.clone(),
                    &scope,
                ))))
            } else {
                None
            };
            let shell_host = module.as_package().filter(|_| !cfg!(feature = "ibex")).map(|package| {
                let extra_shared = active_overlay
                    .as_deref()
                    .map_or(&[][..], |o| o.shared_runtime_modules.as_slice());
                let shared_runtime =
                    Rc::new(RefCell::new(SharedRuntimeRegistry::new(extra_shared)));
                let approved_load_gate = Rc::new(Cell::new(false));
                let bridge = ShellHostBridge::new(
                    generation,
                    active_overlay.clone(),
                    Rc::clone(&shared_runtime),
                    Rc::clone(&approved_load_gate),
                    policy.incoming_handoff.clone(),
                    policy.safe_base_shell,
                    policy.last_overlay_failure.clone(),
                );
                extension_module_provider = Some(Rc::new(CompositeVerifiedModuleProvider::new(
                    package.module_provider(),
                    active_overlay.clone(),
                    shared_runtime,
                    policy.bytecode_cache.clone(),
                    approved_load_gate,
                )));
                bridge
            });
            let initial_blob_revocations = work.image_blobs().revocations();
            Self {
                disposer: RefCell::new(None),
                primary,
                layers: RefCell::new(BTreeMap::new()),
                bridges,
                shell,
                window_controls,
                work,
                dnd: crate::dnd::DndState::new(),
                activation,
                surface_caps_lock: RefCell::new(std::collections::HashMap::new()),
                dev_state,
                shell_host,
                effective_capabilities: Arc::clone(&effective_capabilities),
                platform_surfaces: RefCell::new(std::collections::HashMap::new()),
                engine: RefCell::new(None),
                #[cfg(feature = "ibex")]
                ibex: RefCell::new(None),
                mount_duration: Cell::default(),
                shell_surfaces: Cell::new(0),
                retirement_reported: Cell::new(false),
                shell_stylesheets: RefCell::new(Vec::new()),
                active_styles_epoch: Cell::new(0),
                shell_stylesheets_epoch: Cell::new(0),
                telemetry: Cell::new(None),
                dev_heap_watermark: Cell::default(),
                last_dev_heap_gc: Cell::new(None),
                last_dev_slow_turn: Cell::new(None),
                dev_warning: RefCell::new(None),
                shutdown_started: Cell::new(false),
                mount_started: Cell::new(false),
                staged: Cell::new(false),
                stylesheet_installed: Cell::new(false),
                contract_reported: Cell::new(false),
                font_leases: RefCell::new(font_leases),
                reported_unregistered_fonts: RefCell::new(std::collections::BTreeSet::new()),
                fonts,
                generation,
                frames: Cell::new(0),
                active_styles: RefCell::new(Arc::from(combined_styles)),
                active_package: RefCell::new(module.as_package().cloned()),
                module,
                fault: RefCell::new(None),
                retired: RefCell::new(None),
                policy,
                reduced_motion: Cell::new(initial_reduced_motion),
                background_blur_mode: Cell::new(BackgroundBlurMode::None),
                checkpoint_cursor: Cell::new(0),
                phase0_cursor: Cell::new(false),
                checkpoint_telemetry: Cell::new(CheckpointTelemetry::default()),
                deferred_strict_rejection_slices: Cell::new(0),
                last_blob_revocations: Cell::new(initial_blob_revocations),
                pending_cross_surface_frame: Cell::new(false),
                waker,
                notifications_after: Cell::new(0),
            }
        });
        #[cfg(feature = "ibex")]
        if let Some(primary) = session.primary() {
            let result = ibex::Engine::load(&session, Rc::clone(&primary.bridge), effective_limits);
            match session.mark_reported(result) {
                Ok(engine) => *session.ibex.borrow_mut() = Some(engine),
                Err(error) => {
                    session.dispose([]);
                    return Err(error);
                }
            }
            return Ok(session);
        }
        let mut engine = JsRuntime::new(effective_limits)?;
        engine.set_track_peak_memory(session.policy.dev_state_enabled() || session.policy.sample_peak_heap);
        if let Some(deadline) = &session.policy.deadline {
            engine.set_enclosing_deadline(deadline.clone());
        }
        let result =
            session.mark_reported(session.bootstrap(&mut engine, extension_module_provider));
        if let Err(error) = result {
            // No root disposer ran: the only budget-relevant sample is the rejected runtime's peak.
            if let Some(retired) = &session.policy.retired_telemetry {
                retired.set(RuntimeTelemetry::merge(
                    retired.get(),
                    Some(RuntimeTelemetry {
                        js_heap_bytes: engine.peak_memory_usage_bytes(),
                        ..RuntimeTelemetry::default()
                    }),
                ));
            }
            // Release host-held JS roots while the local runtime is still alive.
            session.dispose([]);
            return Err(error);
        }
        *session.engine.borrow_mut() = Some(engine);
        Ok(session)
    }

    fn bootstrap(
        self: &Rc<Self>,
        engine: &mut JsRuntime,
        extension_module_provider: Option<Rc<dyn js_runtime::VerifiedModuleProvider>>,
    ) -> Result<()> {
        engine.with_context(|s| {
            let weak = Rc::downgrade(self);
            register_teardown_hook(s, move || {
                if let Some(session) = weak.upgrade() {
                    session.disposer.borrow_mut().take();
                    for owned in session.layers.borrow().values() {
                        owned.disposer.borrow_mut().take();
                    }
                }
            })?;
            self.window_controls.install_teardown(s)?;
            if let Some(environment) = &self.policy.environment {
                environment.install(s)?;
            }
            if let Some(primary) = &self.primary {
                let api = primary.bridge.api(s)?;
                self.work
                    .install_region_frame_api(s, api, primary.region.host.clone())?;
                self.window_controls
                    .install_region_window_api(s, api, primary.surface, true)?;
                let globals = s.get_current_context().global(s);
                v8_helpers::set_prop(s, globals, "__zgui", api.into())?;
                let root = primary.bridge.root(s)?;
                v8_helpers::set_prop(s, globals, "mountRoot", root.into())?;
            }
            let shell_api = self.shell.install(s)?;
            self.shell.install_stylesheet_api(s, shell_api, self)?;
            self.install_activation_api(s, shell_api)?;
            self.install_dnd(s)?;
            if let Some(dev_state) = &self.dev_state {
                DevStateStore::install(dev_state, s)?;
            }
            if let Some(shell_host) = &self.shell_host {
                shell_host.install(s)?;
            }
            self.work.install(s)
        })?;
        if let Some(provider) = extension_module_provider {
            engine.set_module_provider(provider);
        } else if let Some(package) = self.module.as_package() {
            engine.set_module_provider(package.module_provider());
        }
        let entry = self.module.take_or_load_entry()?;
        let loaded = match entry {
            crate::package::EntryPayload::Source(source) => {
                engine.load_module(self.module.name(), &source)
            }
            crate::package::EntryPayload::Bytecode(bytes) => {
                let package = self
                    .module
                    .as_package()
                    .ok_or("bytecode requires a package")?;
                engine.load_named_bytecode_module(
                    package.generated_entry(),
                    &crate::package::logical_js_path(&package.manifest.entry),
                    &bytes,
                )
            }
        };
        self.check_bootstrap_result(loaded)?;
        engine
            .with_module(|s, loaded| {
                let version = v8_helpers::get_prop(s, loaded, "hostApiVersion")?;
                if !version.is_int32() || version.int32_value(s) != Some(1) {
                    return Err(v8_helpers::throw_type_error(
                        s,
                        "module hostApiVersion must equal manifest version 1",
                    ));
                }
                module_function(s, loaded, "mount")?;
                Ok(())
            })
            .map_err(|error| remap(&self.module, error))?;
        // Drain bootstrap continuations while every host-creation guard is
        // still closed. Otherwise a top-level Promise could defer side effects
        // until the first mounted checkpoint and bypass preflight.
        let budget = engine.limits().job_timeout;
        // Unlike mounted checkpoints, this must not activate the native bridges.
        let checkpoint = engine.run_microtasks(budget);
        if !self.policy.package_preflight {
            self.check_contract()?;
        }
        checkpoint.map_err(|error| remap(&self.module, error))?;
        self.check_bootstrap_result(engine.drain_rejections(RejectionPolicy::Strict))?;
        if engine.checkpoint_due() {
            return Err(js_runtime::Diagnostic {
                kind: js_runtime::DiagnosticKind::BudgetExceeded,
                phase: "preflight",
                message: "preflight diagnostic accessors scheduled another microtask checkpoint"
                    .into(),
                stack: None,
                generated_stack: None,
            }
            .into());
        }
        if self.policy.package_preflight
            && let Some(package) = self.module.as_package()
            && !package.manifest.chunks.is_empty()
        {
            let source = package.chunk_preflight_source();
            engine
                .preflight_module(crate::package::PREFLIGHT_CHUNK_MODULE, &source)
                .map_err(|error| remap(&self.module, error))?;
        }
        Ok(())
    }

    fn check_bootstrap_result<T>(
        &self,
        result: std::result::Result<T, js_runtime::Diagnostic>,
    ) -> Result<()> {
        // Preview needs the provider's typed failure. Package preflight instead
        // reports the thrown JS diagnostic (including its source location).
        if !self.policy.package_preflight {
            self.check_contract()?;
        }
        result.map_err(|error| remap(&self.module, error))?;
        if self.policy.package_preflight {
            self.check_contract()?;
        }
        Ok(())
    }

    fn build_region(
        region: MountRegion,
        name: String,
        surface: SurfaceId,
        generation: u64,
        options: ui_bridge::BridgeOptions,
        waker: Arc<dyn Waker>,
        session: Weak<Self>,
    ) -> SessionRegion {
        let port = HostPort::live(surface, waker, session, Self::dispatch_step);
        let bridge = UiBridge::new_with_options(
            NodeRegistry::new(region.dom.clone(), region.root, 1, generation, 100_000),
            region.host.clone(),
            port,
            options,
        );
        SessionRegion {
            region,
            bridge,
            surface,
            name,
            disposer: RefCell::new(None),
            lock_claim: None,
            font_validation: RefCell::new(FontValidationCache::default()),
        }
    }

    /// The primary region is absent for a pure-shell session.
    pub(crate) fn primary(&self) -> Option<&SessionRegion> {
        self.primary.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn primary_region(&self) -> &MountRegion {
        &self
            .primary()
            .expect("test session has a primary region")
            .region
    }

    #[cfg(test)]
    fn bridge(&self) -> &UiBridge {
        &self
            .primary()
            .expect("test session has a primary bridge")
            .bridge
    }

    /// Find the owner of a native document without changing its generation.
    pub(crate) fn mount_region(&self, document: DocumentId) -> Option<Rc<SessionRegion>> {
        self.primary
            .iter()
            .chain(self.layers.borrow().values())
            .find(|owned| owned.region.document == document)
            .cloned()
    }

    pub(crate) fn shell_region(&self, id: u32) -> Option<Rc<SessionRegion>> {
        self.layers.borrow().get(&id).cloned()
    }

    /// Snapshot region references for preview inspection and native scheduling.
    pub(crate) fn mount_regions(&self) -> Vec<(String, Rc<SessionRegion>)> {
        self.primary
            .iter()
            .chain(self.layers.borrow().values())
            .map(|owned| (owned.name.clone(), owned.clone()))
            .collect()
    }

    /// Request presentation in every owned document after shared work runs.
    pub(crate) fn request_frames(&self, mut request: impl FnMut(DocumentId)) {
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            request(owned.region.document);
        }
    }

    fn mounted_surface_count(&self) -> usize {
        usize::from(self.primary.is_some()) + self.layers.borrow().len()
    }

    /// Deliver monitor changes in one structural turn, even with no current document.
    pub(crate) fn update_monitors(&self, monitors: &[Monitor]) -> Result<bool> {
        if !self.shell.set_monitors(monitors) || self.shutdown_started.get() || cfg!(feature = "ibex") {
            return Ok(false);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| self.shell.dispatch_monitors(s))
        });
        self.mark_reported(self.check_contract())?;
        result
            .map(|()| true)
            .map_err(|error| self.diagnostic(error).into())
    }

    /// Publish compositor state to this generation in a bounded bridge turn.
    pub(crate) fn update_lock_state(&self, state: SessionLockState) -> Result<bool> {
        if self.shutdown_started.get() {
            return Ok(false);
        }
        let revoked = state.is_retained() && self.activation.revoke_all_to_null();
        let notify_lock = self.shell.update_lock_state(state);
        if revoked {
            self.wake_owner();
        }
        if !notify_lock {
            return Ok(revoked);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| self.shell.dispatch_lock_state(s))
        });
        self.mark_reported(self.check_contract())?;
        result
            .map(|()| true)
            .map_err(|error| self.diagnostic(error).into())
    }

    pub(crate) fn seed_surface_caps_lock(&self, surface: SurfaceId, caps_lock: bool) {
        self.surface_caps_lock
            .borrow_mut()
            .insert(surface, caps_lock);
        if let Some(owned) = self.region_for_surface(surface) {
            owned.bridge.seed_caps_lock(caps_lock);
        }
    }

    pub(crate) fn sync_surface_caps_lock(
        &self,
        surface: SurfaceId,
        caps_lock: bool,
    ) -> Result<bool> {
        self.surface_caps_lock
            .borrow_mut()
            .insert(surface, caps_lock);
        if self.shutdown_started.get() {
            return Ok(false);
        }
        let Some(owned) = self.region_for_surface(surface) else {
            return Ok(false);
        };
        if !self.mount_started.get() || cfg!(feature = "ibex") {
            owned.bridge.seed_caps_lock(caps_lock);
            return Ok(false);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| owned.bridge.set_caps_lock(s, caps_lock))
        });
        self.mark_reported(self.check_contract())?;
        result.map_err(|error| self.diagnostic(error).into())
    }

    /// Synchronize desktop reduced-motion preference into all live bridges unless overridden by policy.
    pub(crate) fn update_reduced_motion(&self, portal: Option<bool>) -> Result<bool> {
        let effective = self.policy.reduced_motion.or(portal).unwrap_or(false);
        if self.shutdown_started.get() || self.reduced_motion.get() == effective {
            return Ok(false);
        }
        self.reduced_motion.set(effective);
        self.shell.seed_reduced_motion(effective);
        if !self.mount_started.get() || cfg!(feature = "ibex") {
            for owned in self.primary.iter().chain(self.layers.borrow().values()) {
                owned.bridge.seed_reduced_motion(effective);
            }
            return Ok(false);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let regions: Vec<Rc<SessionRegion>> = self
            .primary
            .iter()
            .chain(self.layers.borrow().values())
            .cloned()
            .collect();
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| {
                self.shell.dispatch_reduced_motion(s, effective)?;
                for owned in &regions {
                    owned.bridge.set_reduced_motion(s, effective)?;
                }
                Ok(())
            })
        });
        self.mark_reported(self.check_contract())?;
        result
            .map(|()| true)
            .map_err(|error| self.diagnostic(error).into())
    }

    /// Synchronize live compositor background-blur capability into the shell bridge and all live
    /// document bridges.
    pub(crate) fn update_background_blur_mode(&self, mode: BackgroundBlurMode) -> Result<bool> {
        let previous = self.background_blur_mode.get();
        if self.shutdown_started.get() || previous == mode {
            return Ok(false);
        }
        self.background_blur_mode.set(mode);
        self.shell.seed_background_blur_mode(mode);
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            owned.bridge.seed_background_blur_mode(mode);
        }
        if !self.mount_started.get() || cfg!(feature = "ibex") {
            return Ok(false);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let regions: Vec<Rc<SessionRegion>> = self
            .primary
            .iter()
            .chain(self.layers.borrow().values())
            .cloned()
            .collect();
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| {
                self.shell.dispatch_background_blur_mode(s, previous)?;
                for owned in &regions {
                    owned.bridge.dispatch_background_blur_mode(s, previous)?;
                }
                Ok(())
            })
        });
        self.mark_reported(self.check_contract())?;
        result
            .map(|()| true)
            .map_err(|error| self.diagnostic(error).into())
    }

    /// Settle active jobs, retire the popup subtree, and notify its owner after cleanup.
    pub(crate) fn dismiss_popup(&self, id: u32, close: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.shutdown_started.get() {
            return close();
        }
        // V8 shares one queue: settle active work before a disposer can enqueue into it.
        self.settle_popup_jobs()?;
        close()?;
        self.settle_popup_jobs()?;
        if !self.shell.owns_popup(id) {
            return Ok(());
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| self.shell.dispatch_popup_dismiss(s, id))
        });
        self.mark_reported(self.check_contract())?;
        result.map_err(|error| self.diagnostic(error).into())
    }

    /// Settle active jobs, retire the shell window and its child popups, and notify its owner.
    pub(crate) fn close_window(&self, id: u32, close: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.shutdown_started.get() {
            return close();
        }
        self.settle_popup_jobs()?;
        close()?;
        self.settle_popup_jobs()?;
        if !self.shell.owns_window(id) {
            return Ok(());
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| self.shell.dispatch_window_close(s, id))
        });
        self.mark_reported(self.check_contract())?;
        result.map_err(|error| self.diagnostic(error).into())
    }

    fn settle_popup_jobs(&self) -> Result<()> {
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let budget = engine.limits().job_timeout;
        let result = self.run_microtask_checkpoint(engine, budget);
        self.mark_reported(self.check_contract())?;
        result.map(|_| ())
    }

    fn run_microtask_checkpoint(&self, engine: &mut JsRuntime, budget: Duration) -> Result<bool> {
        if !engine.checkpoint_due() {
            return Ok(false);
        }
        let result = self
            .bridges
            .run(engine.turn(), |turn| turn.run_microtasks(budget));
        if !engine.checkpoint_due() {
            self.shell.clear_cleanup_jobs_pending();
        }
        result.map_err(|error| self.diagnostic(error).into())
    }

    pub(crate) fn drain_unlock_cleanup_jobs(&self) -> Result<()> {
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.drain_cleanup_jobs(engine);
        self.mark_reported(self.check_contract())?;
        result.map_err(SessionError::from)
    }

    /// Leave staged lock commands queued until the current V8 checkpoint has settled.
    pub(crate) fn lock_commands_ready(&self) -> bool {
        !self.shutdown_started.get()
            && self.fault.borrow().is_none()
            && self
                .engine
                .borrow()
                .as_ref()
                .is_some_and(|engine| !engine.checkpoint_due())
    }

    /// Inspect rejections from synchronous unlock teardown without running any queued jobs.
    pub(crate) fn check_unlock_teardown_rejections(&self) -> Result<()> {
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.with_cleanup(engine, |engine| {
            engine.drain_rejections(RejectionPolicy::Strict).map(|_| ())
        });
        let result = self
            .check_contract()
            .and(result.map_err(SessionError::from));
        if result.is_err() {
            self.shell.take_lock_command();
        }
        self.mark_reported(result)
    }

    /// Build and mount an auxiliary document in the already-running JS engine.
    pub(crate) fn attach_layer(
        self: &Rc<Self>,
        id: u32,
        name: String,
        region: MountRegion,
        surface: SurfaceId,
        lock_claim: Option<std::sync::Weak<dyn Surface>>,
        blur_slot: Option<Rc<zgui::runtime::BlurSlot>>,
    ) -> Result<()> {
        let options = ui_bridge::BridgeOptions {
            strict_styles: self.policy.strict_rejections,
            reduced_motion: self.reduced_motion.get(),
            background_blur_mode: self.background_blur_mode.get(),
            defer_stylesheet_install: true,
        };
        let is_lock = lock_claim.is_some();
        let mut owned = Self::build_region(
            region,
            name,
            surface,
            self.generation,
            options,
            self.waker.clone(),
            Rc::downgrade(self),
        );
        owned.lock_claim = lock_claim;
        owned.bridge.seed_caps_lock(
            self.surface_caps_lock
                .borrow()
                .get(&surface)
                .copied()
                .unwrap_or(false),
        );
        let owned = Rc::new(owned);
        if is_lock {
            self.bridges.add_lock_surface(&owned.bridge);
        } else {
            self.bridges.add(&owned.bridge);
        }
        self.layers.borrow_mut().insert(id, owned.clone());
        if !is_lock {
            self.shell.attach_blur_target(
                id,
                owned.region.document,
                owned.bridge.clone(),
                blur_slot,
            );
        }
        self.work.add_frame_host(surface, owned.region.host.clone());
        self.install_sheets(&owned);
        for (name, css) in self.shell_stylesheets.borrow().iter() {
            owned.region.host.install_stylesheet(name, css);
        }
        let is_window = self.shell.owns_window(id);
        if let Some(spec) = self.shell.window_spec(id) {
            self.window_controls.seed_surface(
                surface,
                WindowState {
                    title: spec.title,
                    decorations: spec.decorations,
                    ..WindowState::default()
                },
            );
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| {
                let callback = self.shell.attach(s, id).ok_or_else(|| {
                    v8_helpers::throw_reference_error(
                        s,
                        "shell surface was closed before attachment",
                    )
                })?;
                let api = owned.bridge.api(s)?;
                self.work
                    .install_region_frame_api(s, api, owned.region.host.clone())?;
                self.window_controls
                    .install_region_window_api(s, api, surface, is_window)?;
                let disposer = owned.bridge.mount_shell_region_with_api(s, callback, api)?;
                Ok(v8::Global::new(s, disposer))
            })
        });
        match result {
            Ok(disposer) => *owned.disposer.borrow_mut() = Some(disposer),
            Err(error) => {
                if !is_lock {
                    self.shell.detach_blur_target(id);
                }
                self.check_contract()?;
                return Err(self.diagnostic(error).into());
            }
        }
        self.check_contract()?;
        self.preflight_stylesheets(&owned.bridge)?;
        owned.bridge.arm_stylesheets();
        self.record_dev_warnings(engine);
        Ok(())
    }

    pub(crate) fn shell_surface_opened(&self) {
        self.shell_surfaces.set(self.shell_surfaces.get() + 1);
    }

    pub(crate) fn shell_surface_closed(&self) {
        self.shell_surfaces.set(self.shell_surfaces.get() - 1);
    }

    /// Look up the mounted region (primary or shell surface) matching `surface`.
    pub(crate) fn region_for_surface(&self, surface: SurfaceId) -> Option<Rc<SessionRegion>> {
        if let Some(primary) = &self.primary
            && primary.surface == surface
        {
            return Some(primary.clone());
        }
        self.layers
            .borrow()
            .values()
            .find(|owned| owned.surface == surface)
            .cloned()
    }

    /// Invoke registered synchronous `onCloseRequest` guards for `surface`.
    /// Returns `Ok(true)` if any guard called `event.preventDefault()` (vetoing close).
    pub(crate) fn request_close(&self, surface: SurfaceId) -> Result<bool> {
        if self.shutdown_started.get() || cfg!(feature = "ibex") {
            return Ok(false);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| self.window_controls.dispatch_close_request(s, surface))
        });
        self.mark_reported(self.check_contract())?;
        result.map_err(|error| self.diagnostic(error).into())
    }

    /// Synchronize platform-observed fullscreen/maximized/minimized state into JS subscribers.
    pub(crate) fn sync_window_flags(
        &self,
        surface: SurfaceId,
        fullscreen: bool,
        maximized: bool,
        minimized: Option<bool>,
    ) -> Result<bool> {
        if self.shutdown_started.get() || !self.mount_started.get() || cfg!(feature = "ibex") {
            return Ok(false);
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| {
                self.window_controls
                    .sync_platform_flags(s, surface, fullscreen, maximized, minimized)
            })
        });
        self.mark_reported(self.check_contract())?;
        result.map_err(|error| self.diagnostic(error).into())
    }

    pub(crate) fn has_window_commands(&self) -> bool {
        self.window_controls.has_commands()
    }

    pub(crate) fn take_window_commands(&self) -> Vec<(SurfaceId, WindowCommand)> {
        self.window_controls.take_commands()
    }

    pub(crate) fn drain_clipboard(&self, clipboard: &dyn zgui::platform::Clipboard) -> bool {
        if self.shutdown_started.get() {
            return false;
        }
        self.work.drain_clipboard(clipboard)
    }

    pub(crate) fn owns_clipboard_read(&self, serial: zgui::platform::ClipboardSerial) -> bool {
        !self.shutdown_started.get() && self.work.owns_clipboard_read(serial)
    }

    /// Work that can run now, without waiting for wall time or a fixture deadline.
    pub(crate) fn has_deliverable_work(&self) -> bool {
        if self.shutdown_started.get() {
            return false;
        }
        let checkpoint_due = self
            .engine
            .borrow()
            .as_ref()
            .is_some_and(JsRuntime::checkpoint_due);
        // A queued bridge fault requires a checkpoint even with a clean V8 queue.
        self.fault.borrow().is_some() || self.deliverable_work(checkpoint_due).unwrap_or(true)
    }

    fn deliverable_work(&self, checkpoint_due: bool) -> Result<bool> {
        let notifications = self.has_queued_notifications()?;
        Ok(checkpoint_due
            || notifications
            || self.pending_cross_surface_frame.get()
            || self.activation.has_ready()
            || self.work.has_deliverable_work()
            || (!self.staged.get() && self.work.has_pending_invocations()))
    }

    pub(crate) fn has_inflight_host_ops(&self) -> bool {
        !self.shutdown_started.get() && self.work.has_inflight_host_ops()
    }

    /// Marks the session as a staged mount candidate so irreversible outbound network
    /// requests and background workers are deferred until native acceptance.
    pub(crate) fn begin_staged_mount(&self) {
        self.staged.set(true);
        self.work.begin_staged_network();
        self.work.begin_staged_workers();
    }

    /// Releases deferred outbound network operations and workers once the session is accepted.
    pub(crate) fn commit_staged_mount(&self) {
        self.staged.set(false);
        self.work.commit_staged_network();
        self.work.commit_staged_workers();
    }

    pub(crate) fn register_platform_surface(&self, id: SurfaceId, surface: &Arc<dyn Surface>) {
        self.platform_surfaces
            .borrow_mut()
            .insert(id, Arc::downgrade(surface));
    }

    pub(crate) fn platform_surface(&self, id: SurfaceId) -> Option<Arc<dyn Surface>> {
        self.platform_surfaces
            .borrow()
            .get(&id)
            .and_then(std::sync::Weak::upgrade)
    }

    fn activation_surface(&self) -> Option<Arc<dyn Surface>> {
        if self.shell.lock_is_retained() {
            return None;
        }
        if let Some(primary) = self.primary() {
            return self.platform_surface(primary.surface);
        }
        self.layers
            .borrow()
            .iter()
            .filter(|(id, _)| self.shell.owns_window(**id))
            .find_map(|(_, region)| self.platform_surface(region.surface))
    }

    fn redeem_startup_activation(&self) {
        if self.staged.get() {
            return;
        }
        let Some(token) = &self.policy.launch.token else {
            return;
        };
        let pending = token.borrow().is_some();
        if pending
            && let Some(surface) = self.activation_surface()
            && let Some(token) = token.borrow_mut().take()
        {
            let _ = surface.activate_with_token(zgui::platform::ActivationToken::new(token));
        }
    }

    pub(crate) fn bridge_for_surface(&self, surface: SurfaceId) -> Option<Rc<UiBridge>> {
        if let Some(primary) = &self.primary
            && primary.surface == surface
        {
            return Some(primary.bridge.clone());
        }
        self.layers
            .borrow()
            .values()
            .find(|owned| owned.surface == surface)
            .map(|owned| owned.bridge.clone())
    }

    pub(crate) fn resolve_node_and_surface(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        node: &ui_bridge::NativeNode,
    ) -> JsResult<(SurfaceId, NodeId)> {
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            if let Ok(native) = owned.bridge.resolve_owned_native_node(node) {
                return Ok((owned.surface, native));
            }
        }
        Err(v8_helpers::throw_reference_error(
            s,
            "drag source node does not belong to any live surface in this session",
        ))
    }

    pub(crate) fn finish_clipboard_read(
        &self,
        serial: zgui::platform::ClipboardSerial,
        result: std::result::Result<zgui::platform::ClipboardData, zgui::platform::ClipboardError>,
    ) {
        if !self.shutdown_started.get() {
            self.work.finish_clipboard_read(serial, result);
        }
    }

    /// Dispose one auxiliary document while the native surface still exists.
    pub(crate) fn detach_layer(&self, id: u32) -> Result<()> {
        self.detach_layer_inner(id, true)
    }

    /// Preserve synchronous disposer rejections until the unlock gate checks them.
    pub(crate) fn detach_layer_deferred(&self, id: u32) -> Result<()> {
        self.detach_layer_inner(id, false)
    }

    fn detach_layer_inner(&self, id: u32, drain_cleanup: bool) -> Result<()> {
        // Keep the region live until already queued active work has settled.
        let settled = if drain_cleanup
            && !self.shutdown_started.get()
            && self.layers.borrow().contains_key(&id)
        {
            self.settle_popup_jobs()
        } else {
            Ok(())
        };
        self.shell.detach_blur_target(id);
        let Some(owned) = self.layers.borrow_mut().remove(&id) else {
            return settled;
        };
        // Disposers can remove sheets from the session set after this region leaves it.
        for (name, _) in self.shell_stylesheets.borrow().iter() {
            owned.region.host.remove_stylesheet(name);
        }
        let disposer = owned.disposer.borrow_mut().take();
        let cleanup = settled.and_then(|()| {
            self.cleanup(disposer)?;
            if drain_cleanup
                && !self.shutdown_started.get()
                && let Some(engine) = self.engine.borrow_mut().as_mut()
            {
                self.drain_cleanup_jobs(engine)?;
            }
            Ok(())
        });
        self.window_controls.remove_surface(owned.surface);
        self.surface_caps_lock.borrow_mut().remove(&owned.surface);
        self.bridges.remove(&owned.bridge);
        let scenes = owned.bridge.canvas_scene_count();
        owned.bridge.dispose();
        self.remove_sheets(&owned);
        self.work.remove_frame_host(&owned.region.host);
        cleanup?;
        if scenes != 0 {
            return Err(format!(
                "E_TEARDOWN: shell surface {:?} retained {scenes} canvas scenes",
                owned.name
            )
            .into());
        }
        self.check_contract()
    }

    /// Update live occlusion state for a shell surface so unscoped frame callbacks migrate off
    /// occluded surfaces while each visible surface continues ticking on its own cadence.
    pub(crate) fn set_surface_occluded(&self, surface: SurfaceId, occluded: bool) {
        self.work.set_frame_host_occluded(surface, occluded);
    }

    pub(crate) fn mount(&self) -> Result<()> {
        let result = self.mount_inner();
        self.mark_reported(result)
    }

    fn mount_inner(&self) -> Result<()> {
        if self.shutdown_started.get() {
            return Err("cannot mount a retired session".into());
        }
        if self.mount_started.replace(true) {
            return Err("session mount was already attempted".into());
        }
        self.work.mounting();
        self.shell.activate();
        if let Some(primary) = self.primary() {
            self.install_sheets(primary);
            self.stylesheet_installed.set(true);
        }
        let mount_started = Instant::now();
        #[cfg(feature = "ibex")]
        self.ibex_turn(ibex::Engine::mount)?;
        #[cfg(not(feature = "ibex"))]
        self.mount_v8(self.engine.borrow_mut().as_mut().ok_or("session disposed")?)?;
        let mount_elapsed = mount_started.elapsed();
        self.mount_duration.set(mount_elapsed);
        if let Some(primary) = self.primary() {
            self.preflight_stylesheets(&primary.bridge)?;
            primary.bridge.arm_stylesheets();
        }
        self.check_contract()?;
        if let Some(package) = self.module.as_package() {
            let nodes = self
                .primary()
                .map_or(0, |primary| primary.bridge.live_count());
            eprintln!(
                "mounted: package={} build={} nodes={nodes}",
                package.manifest.id, package.manifest.build_id
            );
        }
        if let Some(engine) = self.engine.borrow_mut().as_mut() {
            if !self.policy.dev_state_enabled() && !self.policy.sample_peak_heap {
                self.telemetry.set(Some(RuntimeTelemetry {
                    js_heap_live_bytes: 0,
                    ..RuntimeTelemetry::live(engine)
                }));
            }
            self.record_dev_warnings(engine);
        }
        self.record_dev_slow_turn("mount", mount_elapsed);
        self.work.mounted();
        self.check_contract()?;
        Ok(())
    }

    #[cfg(not(feature = "ibex"))]
    fn mount_v8(&self, engine: &mut JsRuntime) -> Result<()> {
        let mounted = self.bridges.run(engine.turn(), |js| {
            js.with_mount_module(|s, module| {
                let mount = module_function(s, module, "mount")?;
                let receiver = v8::undefined(s).into();
                let result = if let Some(primary) = self.primary() {
                    let root = primary.bridge.root(s)?;
                    mount.call(s, receiver, &[root.into()])
                } else {
                    mount.call(s, receiver, &[])
                }
                .ok_or(PendingException)?;
                let disposer = v8::Local::<v8::Function>::try_from(result).map_err(|_| {
                    v8_helpers::throw_type_error(s, "module mount must return a disposer function")
                })?;
                Ok(v8::Global::new(s, disposer))
            })
        });
        match mounted {
            Ok(disposer) => *self.disposer.borrow_mut() = Some(disposer),
            Err(error) => {
                self.check_contract()?;
                return Err(self.diagnostic(error).into());
            }
        }
        Ok(())
    }

    fn preflight_stylesheets(&self, bridge: &UiBridge) -> Result<()> {
        for (name, css) in bridge.stylesheet_candidates() {
            zgui_style::preflight_stylesheet(&css).map_err(|error| SessionError::Style {
                code: "E_STYLE_PROFILE",
                message: format!("stylesheet {name} rejected"),
                details: serde_json::to_value(error)
                    .expect("native stylesheet diagnostics serialize"),
            })?;
        }
        Ok(())
    }

    fn wake_owner(&self) {
        // Continuation work only needs the owner loop to run another checkpoint slice; real
        // visual invalidations request their own frames without forcing a spurious redraw.
        self.waker.wake(WakeReason::AppWork);
    }

    fn dispatch_step(&self, step: BridgeStep<'_>) -> DispatchOutcome {
        if self.shutdown_started.get() {
            return DispatchOutcome::Retired;
        }
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            return DispatchOutcome::Busy;
        };
        let Some(engine) = engine.as_mut() else {
            return DispatchOutcome::Retired;
        };
        let turn_started = Instant::now();
        let turn_result = step.run_turn(engine.turn(), |js, cb| js.with_context(|s| cb.call(s)));
        let turn_elapsed = turn_started.elapsed();
        if let Err(error) = turn_result {
            let failure = self
                .contract_failure()
                .map(SessionError::from)
                .unwrap_or_else(|| self.diagnostic(error).into());
            self.fault.borrow_mut().get_or_insert(failure);
        }
        self.record_dev_warnings(engine);
        if self.fault.borrow().is_none() {
            self.record_dev_slow_turn("event", turn_elapsed);
        }
        // Cancellation is already applied and revoked before owner work is scheduled.
        // Only wake the owner when the synchronous turn left a fault, pending JS/host
        // work, or a dev warning to surface; DOM mutations made during this frame's
        // dispatch are already rendered by the enclosing frame via Document::request_redraw,
        // and waking unconditionally schedules a spurious undamaged follow-up frame on
        // every input event.
        let needs_wake = self.fault.borrow().is_some()
            || self.contract_failure().is_some()
            || self.dev_warning.borrow().is_some()
            || self
                .deliverable_work(engine.checkpoint_due())
                .unwrap_or(true);
        if needs_wake {
            // Wake the owner loop to run `checkpoint()` without forcing an unconditional
            // `ReactiveWork` redraw: if this input dispatch ran inside a frame's `drain_input`,
            // the enclosing frame's `binding.checkpoint()` will already drain queued Solid
            // microtasks before paint; only remaining work found by `SessionHost::checkpoint`
            // requests another frame.
            self.waker.wake(WakeReason::AppWork);
        }
        DispatchOutcome::Executed
    }

    #[cfg(test)]
    pub(crate) fn checkpoint(&self) -> Result<bool> {
        self.checkpoint_outcome().map(|outcome| outcome.worked)
    }

    pub(crate) fn checkpoint_outcome(&self) -> Result<CheckpointOutcome> {
        let result = self.checkpoint_inner(false);
        self.mark_reported(result)
    }

    pub(crate) fn checkpoint_telemetry(&self) -> CheckpointTelemetry {
        self.checkpoint_telemetry.get()
    }

    pub(crate) fn checkpoint_admission_mode(&self) -> &'static str {
        match self.policy.checkpoint_admission {
            CheckpointAdmission::Live { .. } => "live-wall-budget",
            CheckpointAdmission::Deterministic { .. } => "deterministic-fixed-quota",
        }
    }

    fn checkpoint_inner(&self, in_frame: bool) -> Result<CheckpointOutcome> {
        let result = self.checkpoint_work(in_frame);
        // A native provider guard can throw during any job/event entry. Preserve
        // its typed contract failure even when that entry returned a JS exception.
        let result = self.check_contract().and(result);
        if result.is_err() {
            self.shell.take_lock_command();
        }
        result
    }

    /// Only a mounted generation with a registered live handler accepts CLI requests.
    pub(crate) fn has_control_handler(&self) -> bool {
        self.work.has_control_handler()
    }

    /// The control listener namespace authorized by this active session's effective capabilities.
    pub(crate) fn control_app_id(&self) -> Option<&str> {
        if self.shutdown_started.get() || !self.effective_capabilities.control_channel {
            return None;
        }
        self.module
            .as_package()
            .map(|package| package.manifest.id.as_str())
    }

    #[cfg(test)]
    pub(crate) fn effective_capabilities(&self) -> &crate::package::Capabilities {
        &self.effective_capabilities
    }

    pub(crate) fn waker(&self) -> Arc<dyn Waker> {
        Arc::clone(&self.waker)
    }

    /// Admit a validated live CLI request without running application code inline.
    pub(crate) fn offer_control(&self, inbound: host_services::control::Inbound) {
        self.work.offer_control(inbound);
    }

    fn checkpoint_work(&self, in_frame: bool) -> Result<CheckpointOutcome> {
        if let Some(error) = self.fault.borrow_mut().take() {
            return Err(error);
        }
        self.check_contract()?;
        self.has_queued_notifications()?;
        if self.shutdown_started.get() {
            return Ok(CheckpointOutcome::default());
        }
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            self.wake_owner();
            return Ok(CheckpointOutcome::default());
        };
        let Some(engine) = engine.as_mut() else {
            return Ok(CheckpointOutcome::default());
        };
        let started = Instant::now();
        let hard_end = self.deadline(started + engine.limits().job_timeout);
        if started >= hard_end {
            return Err(js_runtime::Diagnostic {
                kind: js_runtime::DiagnosticKind::BudgetExceeded,
                phase: "checkpoint",
                message: "enclosing deadline exceeded".into(),
                stack: None,
                generated_stack: None,
            }
            .into());
        }
        self.redeem_startup_activation();
        const MICROTASK_PHASE: usize = 3;
        let before_docs_mutated = self.bridges.work_counts().docs_mutated;
        let frame_streams_changed = self.frame_streams().take_changed();
        let mut worked = frame_streams_changed;
        // Budget one V8 microtask checkpoint per possible macro step in the slice (sum of the
        // other seven phases) so consecutive callbacks (e.g. >= 2 rAFs) settle inside one frame
        // instead of breaking early on V8's conservative `checkpoint_due` flag.
        let mut remaining = [32, 32, 32, 176, 32, 16, 16, 16];
        let mut idle_phases = 0usize;
        let mut steps_run = 0usize;
        let mut macro_steps = 0usize;
        let mut max_step_us = 0u64;
        let admission = self.policy.checkpoint_admission;
        let policy = if self.strict_rejections() {
            RejectionPolicy::Strict
        } else {
            RejectionPolicy::Log
        };
        let mut ran_clean_checkpoint = false;
        let soft_macro_end = match admission {
            CheckpointAdmission::Live { macro_slice, .. } => hard_end.min(started + macro_slice),
            CheckpointAdmission::Deterministic { .. } => hard_end,
        };
        // Interleave work classes and preserve the next class across slices.
        // A V8 checkpoint drains the whole queue, not one reaction. If a later macro
        // step dirties it again, yield at the next microtask phase and resume there.
        // An idle phase can acquire work from a later phase in the same slice.
        while idle_phases < remaining.len() && remaining.iter().any(|&count| count != 0) {
            let now = Instant::now();
            if now >= hard_end {
                break;
            }
            match admission {
                CheckpointAdmission::Live { .. } => {
                    if steps_run > 0 && now >= soft_macro_end {
                        break;
                    }
                }
                CheckpointAdmission::Deterministic { max_macro_steps } => {
                    if macro_steps >= max_macro_steps {
                        break;
                    }
                }
            }
            let phase = self.checkpoint_cursor.get();
            if phase == MICROTASK_PHASE && remaining[phase] == 0 && engine.checkpoint_due() {
                break;
            }
            self.checkpoint_cursor.set((phase + 1) % remaining.len());
            if remaining[phase] == 0 {
                idle_phases += 1;
                continue;
            }
            let step_start = Instant::now();
            let attempted = match phase {
                0 => {
                    let activation_ready = self.activation.has_ready();
                    let fast_ready = self.work.has_phase_work(WorkPhase::FastCompletions);
                    let run_activation = match (activation_ready, fast_ready) {
                        (true, false) => Some(true),
                        (false, true) => Some(false),
                        (true, true) => {
                            let prefer_activation = !self.phase0_cursor.get();
                            self.phase0_cursor.set(prefer_activation);
                            Some(prefer_activation)
                        }
                        (false, false) => None,
                    };
                    match run_activation {
                        Some(true) => {
                            self.bridges
                                .run(engine.turn(), |js| {
                                    js.with_context(|s| self.settle_next_activation_token(s))
                                })
                                .map_err(|error| self.diagnostic(error))?;
                            true
                        }
                        Some(false) => self
                            .bridges
                            .run(engine.turn(), |js| {
                                js.with_context(|s| {
                                    self.work.step_phase(WorkPhase::FastCompletions, s)
                                })
                            })
                            .map_err(|error| self.diagnostic(error))?,
                        None => false,
                    }
                }
                1 => {
                    if self.work.has_phase_work(WorkPhase::ScheduledCalls) {
                        self.bridges
                            .run(engine.turn(), |js| {
                                js.with_context(|s| {
                                    self.work.step_phase(WorkPhase::ScheduledCalls, s)
                                })
                            })
                            .map_err(|error| self.diagnostic(error))?
                    } else {
                        false
                    }
                }
                2 => {
                    if let Some((id, owned)) = self.next_notification_region()? {
                        self.notifications_after.set(id);
                        owned
                            .bridge
                            .flush_notification(engine.turn(), |js, cb| {
                                js.with_context(|s| cb.call(s))
                            })
                            .map_err(|error| self.diagnostic(error))?
                    } else {
                        false
                    }
                }
                7 => {
                    if !self.staged.get()
                        && let Some(activation) = self.work.next_invocation()
                    {
                        if self.policy.launch.inbox.is_some()
                            && let Some(surface) = self.activation_surface()
                            && !activation.token.is_some_and(|token| {
                                surface
                                    .activate_with_token(zgui::platform::ActivationToken::new(
                                        token,
                                    ))
                                    .is_ok()
                            })
                        {
                            surface.set_minimized(false);
                            surface.request_attention(true);
                        }
                        self.bridges
                            .run(engine.turn(), |js| {
                                js.with_context(|s| {
                                    self.work.deliver_invocation(s, &activation.info)
                                })
                            })
                            .map_err(|error| self.diagnostic(error))?;
                        true
                    } else {
                        false
                    }
                }
                4 => {
                    if self.work.has_phase_work(WorkPhase::HostIo) {
                        self.bridges
                            .run(engine.turn(), |js| {
                                js.with_context(|s| self.work.step_phase(WorkPhase::HostIo, s))
                            })
                            .map_err(|error| self.diagnostic(error))?
                    } else {
                        false
                    }
                }
                5 => {
                    if self.work.has_phase_work(WorkPhase::Network) {
                        self.bridges
                            .run(engine.turn(), |js| {
                                js.with_context(|s| self.work.step_phase(WorkPhase::Network, s))
                            })
                            .map_err(|error| self.diagnostic(error))?
                    } else {
                        false
                    }
                }
                6 => match self.work.next_worker_step() {
                    Some(crate::work::WorkerStep::Delivery(delivery)) => {
                        self.bridges
                            .run(engine.turn(), |js| {
                                js.with_context(|s| self.work.settle_worker_event(s, delivery))
                            })
                            .map_err(|error| self.diagnostic(error))?;
                        true
                    }
                    Some(crate::work::WorkerStep::QuantumStepped) => true,
                    None => false,
                },
                MICROTASK_PHASE => self.run_microtask_checkpoint(
                    engine,
                    hard_end.saturating_duration_since(step_start),
                )?,
                _ => unreachable!("invalid checkpoint phase"),
            };
            if attempted {
                if phase == MICROTASK_PHASE && !engine.checkpoint_due() {
                    ran_clean_checkpoint = true;
                    self.deferred_strict_rejection_slices.set(0);
                    self.drain_and_log_rejections(engine, policy)?;
                }
                let step_us = step_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                max_step_us = max_step_us.max(step_us);
                worked = true;
                steps_run += 1;
                if phase != MICROTASK_PHASE {
                    macro_steps += 1;
                }
                remaining[phase] -= 1;
                idle_phases = 0;
            } else {
                idle_phases += 1;
            }
        }
        // A slice that stopped before its microtask phase may still admit one whole
        // checkpoint. A zero live tail defers admission; only the hard end interrupts.
        let now = Instant::now();
        let (hit_soft_cutoff, tail_end) = match admission {
            CheckpointAdmission::Live { microtask_tail, .. } => (
                steps_run > 0 && now >= soft_macro_end && now < hard_end,
                hard_end.min(now + microtask_tail),
            ),
            CheckpointAdmission::Deterministic { max_macro_steps } => {
                (macro_steps >= max_macro_steps, hard_end)
            }
        };
        if hit_soft_cutoff && remaining[MICROTASK_PHASE] != 0 {
            let step_start = Instant::now();
            if step_start < tail_end
                && self.run_microtask_checkpoint(
                    engine,
                    hard_end.saturating_duration_since(step_start),
                )?
            {
                let step_us = step_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                max_step_us = max_step_us.max(step_us);
                worked = true;
                if !engine.checkpoint_due() {
                    ran_clean_checkpoint = true;
                    self.deferred_strict_rejection_slices.set(0);
                    self.drain_and_log_rejections(engine, policy)?;
                }
            }
        }
        let checkpoint_due = engine.checkpoint_due();
        let tail_overflow = checkpoint_due && now < hard_end;
        let soft_yielded = hit_soft_cutoff || tail_overflow;
        if !checkpoint_due || policy == RejectionPolicy::Log {
            self.deferred_strict_rejection_slices.set(0);
            worked |= self.drain_and_log_rejections(engine, policy)?;
        } else if !ran_clean_checkpoint {
            let deferred = self.deferred_strict_rejection_slices.get();
            if deferred < MAX_DEFERRED_STRICT_REJECTION_SLICES {
                self.deferred_strict_rejection_slices.set(deferred + 1);
            } else {
                self.deferred_strict_rejection_slices.set(0);
                worked |= self.drain_and_log_rejections(engine, policy)?;
            }
        }
        self.check_contract()?;
        let mut has_more = self.deliverable_work(engine.checkpoint_due())?;
        let now = Instant::now();
        if !has_more && now < hard_end {
            worked |= self
                .bridges
                .run(engine.turn(), |js| js.pump_platform_tasks(hard_end))
                .map_err(|error| self.diagnostic(error))?;
            has_more = self.deliverable_work(engine.checkpoint_due())?;
        }
        let checkpoint_due = engine.checkpoint_due();
        if !checkpoint_due {
            self.shell.clear_cleanup_jobs_pending();
        }
        if has_more {
            self.wake_owner();
        }
        let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        let mut telemetry = self.checkpoint_telemetry.get();
        if in_frame {
            telemetry.in_frame_count = telemetry.in_frame_count.saturating_add(1);
            telemetry.in_frame_total_us = telemetry.in_frame_total_us.saturating_add(elapsed_us);
        } else {
            telemetry.out_of_frame_count = telemetry.out_of_frame_count.saturating_add(1);
            telemetry.out_of_frame_total_us =
                telemetry.out_of_frame_total_us.saturating_add(elapsed_us);
        }
        telemetry.max_step_us = telemetry.max_step_us.max(max_step_us);
        if soft_yielded && has_more {
            telemetry.soft_yields = telemetry.soft_yields.saturating_add(1);
        }
        if tail_overflow {
            telemetry.tail_overflows = telemetry.tail_overflows.saturating_add(1);
        }
        self.checkpoint_telemetry.set(telemetry);
        if worked {
            self.record_dev_warnings(engine);
            self.record_dev_slow_turn("checkpoint", started.elapsed());
        }
        let frame_streams_changed = frame_streams_changed || self.frame_streams().take_changed();
        let current_revocations = self.image_blobs().revocations();
        let blobs_revoked =
            current_revocations != self.last_blob_revocations.replace(current_revocations);
        let docs_mutated = self.bridges.work_counts().docs_mutated != before_docs_mutated;
        let shared_visual_change = frame_streams_changed || blobs_revoked;
        if in_frame && shared_visual_change && self.mounted_surface_count() > 1 {
            // This in-frame checkpoint feeds the framing window's own paint, while sibling
            // surfaces share `frame_streams` and `image_blobs` without a per-surface DOM edit.
            self.pending_cross_surface_frame.set(true);
            self.wake_owner();
        }
        let cross_surface_frame = !in_frame && self.pending_cross_surface_frame.replace(false);
        let needs_frame = shared_visual_change || docs_mutated || cross_surface_frame;
        Ok(CheckpointOutcome {
            worked: worked || frame_streams_changed || blobs_revoked || cross_surface_frame,
            needs_frame,
        })
    }

    fn drain_and_log_rejections(
        &self,
        engine: &mut JsRuntime,
        policy: RejectionPolicy,
    ) -> Result<bool> {
        let drain = engine
            .drain_rejections(policy)
            .map_err(|error| self.diagnostic(error))?;
        let worked = !drain.updates.is_empty();
        if policy == RejectionPolicy::Log {
            if drain.dropped_rejections != 0 {
                eprintln!(
                    "promise-rejection: evicted={} (tracking limit)",
                    drain.dropped_rejections
                );
            }
            for rejection in drain.updates {
                let diagnostic = self.diagnostic(rejection.diagnostic);
                eprintln!(
                    "promise-rejection: id={} handled={} {diagnostic}",
                    rejection.id, rejection.handled
                );
            }
        }
        Ok(worked)
    }

    fn has_queued_notifications(&self) -> Result<bool> {
        let mut queued = false;
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            queued |= owned
                .bridge
                .has_queued_notifications()
                .map_err(|error| error.to_string())?;
        }
        Ok(queued)
    }

    fn next_notification_region(&self) -> Result<Option<(u32, Rc<SessionRegion>)>> {
        let previous = self.notifications_after.get();
        let layers = self.layers.borrow();
        use std::ops::Bound::{Excluded, Unbounded};
        let primary = self.primary.iter().map(|owned| (0, owned));
        for (id, owned) in layers
            .range((Excluded(previous), Unbounded))
            .map(|(&id, owned)| (id, owned))
            .chain(primary)
            .chain(layers.range(..=previous).map(|(&id, owned)| (id, owned)))
        {
            if owned
                .bridge
                .has_queued_notifications()
                .map_err(|error| error.to_string())?
            {
                return Ok(Some((id, owned.clone())));
            }
        }
        Ok(None)
    }

    pub(crate) fn frame_checkpoint(&self) {
        if self.shutdown_started.get() {
            return;
        }
        if let Err(error) = self
            .checkpoint_inner(true)
            .and_then(|_| self.reconcile_inert_drags())
        {
            *self.fault.borrow_mut() = Some(error);
            self.wake_owner();
        }
    }

    fn mark_reported<T>(&self, result: Result<T>) -> Result<T> {
        if matches!(result, Err(SessionError::Contract(_))) {
            self.contract_reported.set(true);
        }
        result
    }

    pub(crate) fn diagnostic(&self, error: js_runtime::Diagnostic) -> js_runtime::Diagnostic {
        match self.module.as_package() {
            Some(package) => package.remap_diagnostic(error),
            None => error,
        }
    }

    fn strict_rejections(&self) -> bool {
        self.policy.strict_rejections || self.shell.lock_is_retained()
    }

    fn deadline(&self, end: Instant) -> Instant {
        match &self.policy.deadline {
            Some(deadline) => end.min(deadline.get()),
            None => end,
        }
    }

    /// A provider violation is sticky: catching the JavaScript exception cannot
    /// turn an attempted live-service access into a successful preview.
    pub(crate) fn contract_failure(&self) -> Option<ContractFailure> {
        self.shell
            .failure()
            .or_else(|| self.work.contract_failure())
    }

    fn check_contract(&self) -> Result<()> {
        if let Some(failure) = self.contract_failure() {
            return Err(failure.into());
        }
        // Shell sheets validate synchronously, so a JS exception must not mask their strict fault.
        if let Some(failure) = self
            .fault
            .borrow_mut()
            .take_if(|error| matches!(error, SessionError::Style { .. }))
        {
            return Err(failure);
        }
        let mut failure = None;
        for diagnostic in self
            .primary
            .iter()
            .chain(self.layers.borrow().values())
            .flat_map(|owned| owned.bridge.take_style_diagnostics())
        {
            eprintln!(
                "style-diagnostic: {}: {}",
                diagnostic.code, diagnostic.message
            );
            if self.policy.strict_rejections && failure.is_none() {
                failure = Some(SessionError::Style {
                    code: "E_STYLE",
                    message: diagnostic.message,
                    details: serde_json::json!({"code":diagnostic.code}),
                });
            }
        }
        match failure {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    /// Integration harness entries ('advance', 'external') run as one bridge
    /// turn against the mounted module, with the same contract and diagnostic
    /// mapping as mount.
    pub(crate) fn invoke(&self, export: &str) -> Result<()> {
        let result = self.invoke_inner(export);
        self.mark_reported(result)
    }

    fn invoke_inner(&self, export: &str) -> Result<()> {
        if self.shutdown_started.get() {
            return Err("cannot invoke a retired session".into());
        }
        #[cfg(feature = "ibex")]
        if self.ibex.borrow().is_some() {
            return self.ibex_turn(|engine| engine.invoke(export));
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_module(|s, module| {
                let callback = module_function(s, module, export)?;
                let receiver = v8::undefined(s);
                callback
                    .call(s, receiver.into(), &[])
                    .ok_or(PendingException)?;
                Ok(())
            })
        });
        match result {
            Ok(()) => {}
            Err(error) => {
                self.check_contract()?;
                return Err(self.diagnostic(error).into());
            }
        }
        self.check_contract()?;
        Ok(())
    }

    pub(crate) fn record_fault(&self, error: SessionError) {
        if self.shutdown_started.get() {
            return;
        }
        *self.fault.borrow_mut() = Some(error);
        self.wake_owner();
    }

    pub(crate) fn stylesheet_rejected(
        &self,
        name: &str,
        diagnostics: zgui_style::CssDiagnostics,
    ) -> String {
        let message = diagnostics
            .iter()
            .map(|diagnostic| {
                format!(
                    "{}:{}: {}",
                    diagnostic.location.line, diagnostic.location.column, diagnostic.message
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        self.report_stylesheet_rejection(name, "STYLESHEET_PARSE_INVALID", &message);
        message
    }

    fn report_stylesheet_rejection(&self, name: &str, code: &'static str, message: &str) {
        if self.policy.strict_rejections {
            self.record_fault(SessionError::Style {
                code: "E_STYLE",
                message: message.to_owned(),
                details: serde_json::json!({"code":code,"sheet":name}),
            });
        } else {
            eprintln!("style-diagnostic: {code}: {name}: {message}");
        }
    }

    pub(crate) fn package(&self) -> Option<&Rc<Package>> {
        self.module.as_package()
    }
    pub(crate) fn image_blobs(&self) -> &ImageBlobs {
        self.work.image_blobs()
    }
    pub(crate) fn frame_streams(&self) -> &Rc<crate::frame_stream::Streams> {
        &self.work.frame_streams
    }

    /// The generation's resolved path authority.
    #[must_use]
    pub(crate) fn resolved_capabilities(&self) -> &ResolvedCapabilities {
        self.work.resolved_capabilities()
    }
    pub(crate) fn fixture_image_files(&self) -> impl Iterator<Item = (String, Arc<[u8]>)> + '_ {
        self.policy
            .assets
            .fixture_image_files(self.module.as_package().map(Rc::as_ref))
    }
    pub(crate) fn relinquish_stylesheets(&self) {
        self.stylesheet_installed.set(false);
    }

    pub(crate) fn restore_stylesheets(&self) {
        if let Some(primary) = self.primary() {
            self.install_sheets(primary);
        }
    }

    pub(crate) fn active_package(&self) -> Option<Rc<Package>> {
        self.active_package.borrow().clone()
    }

    /// Hot-swap packaged Stylo stylesheets across all mounted surfaces of this
    /// live session without restarting V8. Preflights every stylesheet
    /// fail-closed before mutating any installed sheet.
    pub(crate) fn replace_packaged_stylesheets(&self, candidate: &Rc<Package>) -> Result<()> {
        let mut font_families = std::collections::BTreeSet::new();
        for (index, sheet) in candidate.styles.iter().enumerate() {
            let name = format!("application:{index}");
            if let Err(message) =
                zgui::runtime::image_policy::audit_stylesheet_image_urls(&sheet.css)
            {
                self.report_stylesheet_rejection(&name, "STYLESHEET_IMAGE_URL_FORBIDDEN", message);
                return Err(SessionError::Style {
                    code: "E_STYLE_PROFILE",
                    message: format!("stylesheet {name} rejected: {message}"),
                    details: serde_json::json!({ "name": name, "reason": message }),
                });
            }
            match zgui_style::preflight_stylesheet(&sheet.css) {
                Ok(summary) => font_families.extend(summary.font_families),
                Err(diagnostics) => {
                    return Err(SessionError::Style {
                        code: "E_STYLE_PROFILE",
                        message: format!("stylesheet {name} rejected"),
                        details: serde_json::to_value(diagnostics)
                            .expect("native stylesheet diagnostics serialize"),
                    });
                }
            }
        }
        for family in font_families {
            if !is_css_generic_font_family(&family) && !self.fonts.contains_family(&family) {
                return Err(SessionError::Style {
                    code: "E_FONT",
                    message: format!("font family {family:?} is not registered in this package"),
                    details: serde_json::Value::Null,
                });
            }
        }
        let previous_len = self.active_styles.borrow().len();
        let next_styles = match &self.policy.extension_overlay {
            Some(overlay) if !overlay.styles.is_empty() => candidate
                .styles
                .iter()
                .chain(overlay.styles.iter())
                .cloned()
                .collect(),
            _ => Arc::clone(&candidate.styles),
        };
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            for (index, sheet) in next_styles.iter().enumerate() {
                owned
                    .region
                    .host
                    .install_stylesheet(&format!("application:{index}"), &sheet.css);
            }
            for index in next_styles.len()..previous_len {
                owned
                    .region
                    .host
                    .remove_stylesheet(&format!("application:{index}"));
            }
        }
        *self.active_styles.borrow_mut() = next_styles;
        self.active_styles_epoch
            .set(self.active_styles_epoch.get().wrapping_add(1));
        *self.active_package.borrow_mut() = Some(Rc::clone(candidate));
        Ok(())
    }

    fn install_sheets(&self, owned: &SessionRegion) {
        for (index, sheet) in self.active_styles.borrow().iter().enumerate() {
            owned
                .region
                .host
                .install_stylesheet(&format!("application:{index}"), &sheet.css);
        }
    }

    fn remove_sheets(&self, owned: &SessionRegion) {
        for index in 0..self.active_styles.borrow().len() {
            owned
                .region
                .host
                .remove_stylesheet(&format!("application:{index}"));
        }
    }

    /// Validates before changing the shared sheet, even when no mount region exists.
    pub(crate) fn install_shell_stylesheet(
        &self,
        name: String,
        css: String,
    ) -> std::result::Result<(), String> {
        let mut sheets = self.shell_stylesheets.borrow_mut();
        let current = sheets.iter_mut().find(|(key, _)| key == &name);
        if current
            .as_ref()
            .is_some_and(|(_, installed)| installed == &css)
        {
            return Ok(());
        }
        if self.module.as_package().is_some()
            && let Err(message) = zgui::runtime::image_policy::audit_stylesheet_image_urls(&css)
        {
            self.report_stylesheet_rejection(&name, "STYLESHEET_IMAGE_URL_FORBIDDEN", message);
            return Err(message.to_owned());
        }
        zgui_style::preflight_stylesheet(&css)
            .map_err(|diagnostics| self.stylesheet_rejected(&name, diagnostics))?;
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            owned.region.host.install_stylesheet(&name, &css);
        }
        match current {
            Some((_, installed)) => *installed = css,
            None => sheets.push((name, css)),
        }
        self.shell_stylesheets_epoch
            .set(self.shell_stylesheets_epoch.get().wrapping_add(1));
        Ok(())
    }

    /// Removes the sheet from both current windows and the set inherited by future windows.
    pub(crate) fn remove_shell_stylesheet(&self, name: &str) {
        let mut sheets = self.shell_stylesheets.borrow_mut();
        let Some(index) = sheets.iter().position(|(key, _)| key == name) else {
            return;
        };
        sheets.remove(index);
        self.shell_stylesheets_epoch
            .set(self.shell_stylesheets_epoch.get().wrapping_add(1));
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            owned.region.host.remove_stylesheet(name);
        }
    }

    fn clear_shell_stylesheets(&self) {
        let sheets = std::mem::take(&mut *self.shell_stylesheets.borrow_mut());
        if sheets.is_empty() {
            return;
        }
        self.shell_stylesheets_epoch
            .set(self.shell_stylesheets_epoch.get().wrapping_add(1));
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            for (name, _) in &sheets {
                owned.region.host.remove_stylesheet(name);
            }
        }
    }

    pub(crate) fn remove_surplus_stylesheets(&self, successor: &Self) {
        if let Some(primary) = self.primary() {
            for index in successor.active_styles.borrow().len()..self.active_styles.borrow().len() {
                primary
                    .region
                    .host
                    .remove_stylesheet(&format!("application:{index}"));
            }
        }
    }

    #[cfg(test)]
    fn surface(&self) -> SurfaceId {
        self.primary()
            .expect("test session has a primary surface")
            .surface
    }

    fn stylesheets_may_vary_fonts(&self, owned: &SessionRegion) -> bool {
        let key = (
            self.active_styles_epoch.get(),
            self.shell_stylesheets_epoch.get(),
            owned.bridge.runtime_stylesheets_revision(),
        );
        if let Some((cached_key, cached_val)) = owned.font_validation.borrow().sheets_gate
            && cached_key == key
        {
            return cached_val;
        }
        let active_styles = self.active_styles.borrow();
        let shell_styles = self.shell_stylesheets.borrow();
        let may_vary = owned.bridge.with_runtime_stylesheets(|runtime_styles| {
            let mut sheets =
                Vec::with_capacity(active_styles.len() + shell_styles.len() + runtime_styles.len());
            for sheet in active_styles.iter() {
                sheets.push(&*sheet.css);
            }
            for (_, css) in shell_styles.iter() {
                sheets.push(css.as_str());
            }
            for (_, css) in runtime_styles {
                sheets.push(css.as_str());
            }
            stylesheets_may_vary_fonts_on_dom(
                &sheets,
                &owned.region.fonts,
                self.policy.strict_rejections,
            )
        });
        owned.font_validation.borrow_mut().sheets_gate = Some((key, may_vary));
        may_vary
    }

    pub(crate) fn validate_font_families(&self, window: &zgui::runtime::Window) -> Result<()> {
        let Some(owned) = self.mount_region(window.document_id()) else {
            return Ok(());
        };
        let style_rev = window.style_revision();
        let configures = window.surface_configures();
        let color_scheme = window.color_scheme();
        let bridge_font_rev = owned.bridge.font_style_revision();
        let needs_dom_gate =
            owned.bridge.inline_font_style_count() > 0 || self.stylesheets_may_vary_fonts(&owned);
        let revision = (
            needs_dom_gate.then(|| window.dom().revision()),
            style_rev,
            configures,
            color_scheme,
            bridge_font_rev,
        );
        {
            let cache = owned.font_validation.borrow();
            if cache.revision == Some(revision) {
                return Ok(());
            }
        }
        let has_pending_style = {
            let document = window.dom().document();
            document
                .root()
                .is_some_and(|root| root.has_style_work_below())
        };
        let layout = window.layout().borrow();
        if layout.interned_styles() == 0 {
            return Ok(());
        }
        // Pending DOM style mutations have not been restyled into `layout.live_styles()` yet;
        // avoid re-scanning stale styles and avoid prematurely stamping `dom.revision()`.
        if has_pending_style && owned.font_validation.borrow().revision.is_some() {
            return Ok(());
        }
        let epoch = (style_rev, configures, color_scheme);
        let mut cache = owned.font_validation.borrow_mut();
        if cache.style_epoch != Some(epoch) {
            cache.validated_fonts.clear();
            cache.style_epoch = Some(epoch);
        }
        let mut missing = std::collections::BTreeSet::new();
        let mut seen_fonts: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut next_validated: std::collections::HashMap<usize, zgui_css::ComputedStyle> =
            std::collections::HashMap::with_capacity(cache.validated_fonts.len());
        for style in layout.live_styles() {
            let font = style.get_font();
            let font_ptr = std::ptr::from_ref(font) as usize;
            if !seen_fonts.insert(font_ptr) {
                continue;
            }
            if let Some(prev) = cache.validated_fonts.get(&font_ptr) {
                next_validated.insert(font_ptr, prev.clone());
                continue;
            }
            let entries = zgui_text_style::lower::font::family(font);
            if self.policy.strict_rejections {
                for family in entries.entries() {
                    if let zgui_text_style::FamilyName::Named(name) = family {
                        let name = name.as_str();
                        if !is_css_generic_font_family(name)
                            && !owned.region.fonts.contains_family(name)
                        {
                            missing.insert(name.to_owned());
                        }
                    }
                }
            } else {
                let resolves_cleanly = entries.entries().iter().any(|family| match family {
                    zgui_text_style::FamilyName::Generic(_) => true,
                    zgui_text_style::FamilyName::Named(name) => {
                        let name = name.as_str();
                        is_css_generic_font_family(name) || owned.region.fonts.contains_family(name)
                    }
                });
                if !resolves_cleanly {
                    for family in entries.entries() {
                        if let zgui_text_style::FamilyName::Named(name) = family {
                            let name = name.as_str();
                            if !is_css_generic_font_family(name)
                                && !owned.region.fonts.contains_family(name)
                            {
                                missing.insert(name.to_owned());
                            }
                        }
                    }
                }
            }
            next_validated.insert(font_ptr, style.clone());
        }
        for family in missing {
            let message = format!("FONT_FAMILY_UNREGISTERED: {family:?} is not registered");
            if self.policy.strict_rejections {
                return Err(SessionError::Style {
                    code: "E_FONT_FAMILY",
                    message,
                    details: serde_json::Value::Null,
                });
            }
            if self.reported_unregistered_fonts.borrow_mut().insert(family) {
                eprintln!("style-diagnostic: {message}");
            }
        }
        cache.validated_fonts = next_validated;
        if !has_pending_style {
            cache.revision = Some(revision);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn reported_unregistered_fonts(&self) -> Vec<String> {
        self.reported_unregistered_fonts
            .borrow()
            .iter()
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn primary_font_validation_tracks_dom(&self) -> Option<bool> {
        let primary = self.primary()?;
        primary
            .font_validation
            .borrow()
            .revision
            .map(|(dom_rev, _, _, _, _)| dom_rev.is_some())
    }

    pub(crate) fn counts(&self) -> ResourceCounts {
        let mut counts = self.counts_with_work(self.work.resources());
        counts.engine_alive = self.engine.borrow().is_some();
        #[cfg(feature = "ibex")]
        if let Some(engine) = self.ibex.borrow().as_ref() {
            counts.engine_alive = true;
            counts.callbacks += engine.callback_count();
        }
        counts
    }

    fn counts_with_work(&self, work: ResourceCounts) -> ResourceCounts {
        let mut counts = ResourceCounts {
            callbacks: self.shell.callback_count() + self.window_controls.callback_count(),
            active_drags: self.dnd.active_count(),
            shell_surfaces: self.shell_surfaces.get(),
            fonts: self.font_leases.borrow().len(),
            ..work
        };
        for owned in self.primary.iter().chain(self.layers.borrow().values()) {
            let bridge = &owned.bridge;
            counts.nodes += bridge.live_count();
            counts.wrappers += bridge.wrapper_count();
            counts.callbacks += bridge.callback_count()
                + bridge.caps_lock_subscriber_count()
                + bridge.background_blur_subscriber_count();
            counts.focus_traps += bridge.focus_trap_count();
            counts.scroll_locks += bridge.scroll_lock_count();
            counts.canvas_scenes += bridge.canvas_scene_count();
        }
        counts
    }

    fn cleanup(
        &self,
        disposer: Option<v8::Global<v8::Function>>,
    ) -> std::result::Result<(), js_runtime::Diagnostic> {
        let Some(disposer) = disposer else {
            return Ok(());
        };
        let mut engine = self.engine.borrow_mut();
        let Some(engine) = engine.as_mut() else {
            return Ok(());
        };
        self.with_cleanup(engine, |engine| {
            let call = |s: &mut v8::PinScope<'_, '_>| {
                let function = v8::Local::new(s, &disposer);
                let receiver = v8::undefined(s);
                function
                    .call(s, receiver.into(), &[])
                    .ok_or(PendingException)?;
                Ok(())
            };
            // Cleanup may still release process/image leases after the native bridges faulted.
            if self
                .primary
                .iter()
                .chain(self.layers.borrow().values())
                .any(|owned| owned.bridge.is_disposed())
            {
                engine.with_cleanup_context(call)
            } else {
                self.bridges
                    .run(engine.turn(), |js| js.with_cleanup_context(call))
            }
        })
    }

    fn with_cleanup(
        &self,
        engine: &mut JsRuntime,
        cleanup: impl FnOnce(&mut JsRuntime) -> std::result::Result<(), js_runtime::Diagnostic>,
    ) -> std::result::Result<(), js_runtime::Diagnostic> {
        self.shell.with_cleanup(|| {
            let result = cleanup(engine);
            // Keep synchronous cleanup restrictions active in queued continuations.
            if engine.checkpoint_due() {
                self.shell.mark_cleanup_jobs_pending();
            }
            result.map_err(|error| self.diagnostic(error))
        })
    }

    fn drain_cleanup_jobs(
        &self,
        engine: &mut JsRuntime,
    ) -> std::result::Result<(), js_runtime::Diagnostic> {
        if !engine.checkpoint_due() {
            return Ok(());
        }
        let budget = engine.limits().cleanup_timeout;
        let result = self.with_cleanup(engine, |engine| {
            let drained = if self
                .primary
                .iter()
                .chain(self.layers.borrow().values())
                .any(|owned| owned.bridge.is_disposed())
            {
                engine.run_microtasks(budget)
            } else {
                self.bridges
                    .run(engine.turn(), |turn| turn.run_microtasks(budget))
            };
            drained.map(|_| ())
        });
        if !engine.checkpoint_due() {
            self.shell.clear_cleanup_jobs_pending();
        }
        result
    }

    pub(crate) fn hide_lock_ui(&self) {
        for owned in self.layers.borrow().values() {
            if let Some(claim) = owned.lock_claim.as_ref().and_then(std::sync::Weak::upgrade) {
                claim.set_visible(false);
            }
        }
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.shutdown_started.get()
    }

    /// True once `dispose()` has completed and folded final work counts into policy accumulators.
    pub(crate) fn is_disposed(&self) -> bool {
        self.retired.borrow().is_some()
    }

    /// Dispose JavaScript while native mount regions still exist, visiting popup children first.
    pub(crate) fn dispose(&self, popups_in_close_order: impl IntoIterator<Item = u32>) {
        if self.retired.borrow().is_some() {
            return;
        }
        let before = self.counts();
        let collect_retirement_memory =
            self.policy.retired_telemetry.is_some() || self.policy.dev_state_enabled();
        if self.mount_started.get()
            && let Some(engine) = self.engine.borrow_mut().as_mut()
        {
            let mut snapshot = RuntimeTelemetry::live(engine);
            if let Some(mount) = self.telemetry.get() {
                snapshot.js_heap_bytes = snapshot.js_heap_bytes.max(mount.js_heap_bytes);
            }
            snapshot.process_memory = sample_process_memory();
            if collect_retirement_memory {
                snapshot.js_heap_live_bytes = engine
                    .collect_memory_usage_bytes()
                    .unwrap_or(snapshot.js_heap_live_bytes);
            }
            self.telemetry.set(Some(snapshot));
        }
        self.shutdown_started.set(true);
        self.hide_lock_ui();
        self.bridges.begin_stop();
        self.shell.begin_stop();
        let _ = self.work.stop(StopStage::Begin);
        self.fault.borrow_mut().take();
        let mut cleanup_error = None;
        #[cfg(feature = "ibex")]
        if let Some(mut engine) = self.ibex.borrow_mut().take() {
            let (snapshot, error) = engine.dispose(self, collect_retirement_memory);
            self.telemetry.set(Some(snapshot));
            cleanup_error = error;
        }
        for id in popups_in_close_order {
            let disposer = self
                .layers
                .borrow()
                .get(&id)
                .and_then(|owned| owned.disposer.borrow_mut().take());
            if let Err(error) = self.cleanup(disposer) {
                cleanup_error.get_or_insert(error);
            }
        }
        let disposer = self.disposer.borrow_mut().take();
        if let Err(error) = self.cleanup(disposer) {
            cleanup_error.get_or_insert(error);
        }
        let disposers: Vec<_> = self
            .layers
            .borrow()
            .values()
            .filter_map(|owned| owned.disposer.borrow_mut().take())
            .collect();
        for disposer in disposers {
            if let Err(error) = self.cleanup(Some(disposer)) {
                cleanup_error.get_or_insert(error);
            }
        }
        if self.mount_started.get()
            && let Some(engine) = self.engine.borrow_mut().as_mut()
            && let Err(error) = self.drain_cleanup_jobs(engine)
        {
            cleanup_error.get_or_insert(error);
        }
        if self.strict_rejections()
            && let Some(engine) = self.engine.borrow_mut().as_mut()
            && let Err(error) = engine.drain_rejections(RejectionPolicy::Strict)
        {
            cleanup_error.get_or_insert_with(|| self.diagnostic(error));
        }
        if let Some(error) = &cleanup_error {
            eprintln!("disposer error: {error}");
        }
        let active_drags = self.dnd.active_count();
        self.cancel_outbound_drag_on_platform();
        self.dnd.clear();
        self.activation.clear();
        self.surface_caps_lock.borrow_mut().clear();
        if let Some(dev_state) = &self.dev_state {
            dev_state.borrow_mut().clear();
        }
        if let Some(shell_host) = &self.shell_host {
            shell_host.clear_roots();
        }
        self.platform_surfaces.borrow_mut().clear();
        let leaked_work = self.work.stop(StopStage::Finish).unwrap_or_default();
        // Report remaining leases before forced disposal releases the native scenes.
        let canvas_scenes = self
            .primary
            .iter()
            .chain(self.layers.borrow().values())
            .map(|owned| owned.bridge.canvas_scene_count())
            .sum();
        let caps_lock_callbacks: usize = self
            .primary
            .iter()
            .chain(self.layers.borrow().values())
            .map(|owned| owned.bridge.caps_lock_subscriber_count())
            .sum();
        let window_callbacks = self.window_controls.callback_count();
        self.window_controls.clear();
        self.bridges.dispose();
        self.shell.clear();
        self.clear_shell_stylesheets();
        for owned in std::mem::take(&mut *self.layers.borrow_mut()).into_values() {
            self.bridges.remove(&owned.bridge);
            self.remove_sheets(&owned);
        }
        self.font_leases.borrow_mut().clear();
        if self.stylesheet_installed.replace(false)
            && let Some(primary) = self.primary()
        {
            self.remove_sheets(primary);
        }
        if let Some(engine) = self.engine.borrow_mut().as_mut()
            && let Some(mut snapshot) = self.telemetry.get()
        {
            snapshot.max_entry_duration = engine.max_entry_duration();
            snapshot.js_heap_post_dispose_bytes = if collect_retirement_memory {
                engine
                    .collect_memory_usage_bytes()
                    .unwrap_or_else(|| engine.memory_usage_bytes())
            } else {
                engine.memory_usage_bytes()
            };
            self.telemetry.set(Some(snapshot));
        }
        let engine = self.engine.borrow_mut().take();
        drop(engine);
        let mut counts = self.counts_with_work(leaked_work);
        counts.callbacks += window_callbacks + caps_lock_callbacks;
        counts.canvas_scenes = canvas_scenes;
        counts.active_drags = active_drags;
        self.work.clear_images();
        let failure = if !self.contract_reported.replace(true)
            && let Some(contract) = self.contract_failure()
        {
            Some(RetirementFailure::Contract(contract))
        } else {
            cleanup_error.map(RetirementFailure::Cleanup)
        };
        let report = SessionRetirement {
            generation: self.generation,
            before,
            counts,
            failure,
            telemetry: self.telemetry.get(),
        };
        if let Some(retired_work) = &self.policy.retired_work_counts {
            let mut acc = retired_work.get();
            acc.saturating_add_assign(self.bridges.work_counts());
            retired_work.set(acc);
        }
        *self.retired.borrow_mut() = Some(report);
    }

    /// Current read-only runtime telemetry without mutating or evaluating JS.
    pub(crate) fn live_telemetry(&self) -> Option<RuntimeTelemetry> {
        #[cfg(feature = "ibex")]
        if let Some(engine) = self.ibex.borrow().as_ref() {
            return Some(engine.telemetry());
        }
        let Some(engine) = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(RuntimeTelemetry::live)
        else {
            return self.telemetry.get();
        };
        Some(RuntimeTelemetry {
            js_heap_bytes: self.telemetry.get().map_or(engine.js_heap_bytes, |mount| {
                mount.js_heap_bytes.max(engine.js_heap_bytes)
            }),
            ..engine
        })
    }

    /// Pending checkpoint work depth (events + work items) for dev profiling.
    pub(crate) fn checkpoint_queue_depth(&self) -> usize {
        self.work.pending_count()
    }

    /// Capture a bounded, plain-data dev reload snapshot if this generation is
    /// settled, unlocked, non-faulted, and matches the target module's scope.
    pub(crate) fn capture_dev_state(&self, target: &SessionModule) -> Option<DevStateSnapshot> {
        let store = self.dev_state.as_ref()?;
        if self.shutdown_started.get()
            || self.fault.borrow().is_some()
            || self.shell.lock_is_retained()
            || !self.mount_started.get()
        {
            return None;
        }
        let own_scope = DevStateScope::for_module(&self.module);
        let next_scope = DevStateScope::for_module(target);
        if own_scope != next_scope {
            return None;
        }
        store.borrow().snapshot(own_scope)
    }

    /// Capture bounded (`<= 64 KiB`) in-memory session handoff JSON from a settled live session.
    pub(crate) fn capture_session_handoff(&self) -> Option<SessionHandoffSnapshot> {
        let shell_host = self.shell_host.as_ref()?;
        if self.shutdown_started.get()
            || self.fault.borrow().is_some()
            || self.shell.lock_is_retained()
            || !self.mount_started.get()
        {
            return None;
        }
        let mut engine = self.engine.try_borrow_mut().ok()?;
        let engine = engine.as_mut()?;
        engine
            .turn()
            .with_context(|s| Ok(shell_host.capture_handoff(s)))
            .ok()
            .flatten()
    }

    /// Invoke Phase 2 `onBeforeSessionCommit` callbacks right before predecessor retirement.
    pub(crate) fn invoke_before_commit(&self) {
        let Some(shell_host) = &self.shell_host else {
            return;
        };
        if self.shutdown_started.get() || !self.mount_started.get() {
            return;
        }
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            return;
        };
        let Some(engine) = engine.as_mut() else {
            return;
        };
        if let Err(err) = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| shell_host.invoke_before_commit(s))
        }) {
            eprintln!("before-session-commit-error: {err}");
        }
    }

    /// Transition phase and fire Phase 3 `onSessionCommitted` callbacks after predecessor retirement.
    pub(crate) fn notify_session_committed(&self, phase: OverlayPhase) -> Result<()> {
        let Some(shell_host) = &self.shell_host else {
            return Ok(());
        };
        shell_host.set_phase(phase);
        if self.shutdown_started.get() {
            return Err("cannot notify a retired session".into());
        }
        let mut engine = self.engine.borrow_mut();
        let engine = engine.as_mut().ok_or("session disposed")?;
        let result = self.bridges.run(engine.turn(), |js| {
            js.with_context(|s| shell_host.invoke_session_committed(s))
        });
        self.mark_reported(self.check_contract())?;
        result.map_err(|err| self.diagnostic(err).into())
    }

    pub(crate) fn promote_overlay_committed(&self) {
        if let Some(shell_host) = &self.shell_host {
            shell_host.set_phase(OverlayPhase::Committed);
        }
    }

    pub(crate) fn record_overlay_failure(&self, failure: OverlayFailureInfo) {
        if let Some(shell_host) = &self.shell_host {
            shell_host.set_failure(failure);
        }
    }

    pub(crate) fn set_incoming_handoff(&self, snapshot: Option<SessionHandoffSnapshot>) {
        if let Some(shell_host) = &self.shell_host {
            shell_host.set_incoming_handoff(snapshot);
        }
    }

    /// Report residual resources after the host has attempted native surface closure.
    pub(crate) fn retire(&self) -> SessionRetirement {
        self.dispose([]);
        let mut report = self
            .retired
            .borrow()
            .as_ref()
            .expect("disposal records retirement")
            .clone();
        report.counts.shell_surfaces = self.shell_surfaces.get();
        if !self.retirement_reported.replace(true) {
            if let Some(retired) = &self.policy.retired_telemetry {
                retired.set(RuntimeTelemetry::merge(retired.get(), report.telemetry));
            }
            if self.mount_started.get() && report.before.engine_alive {
                let profile = self
                    .module
                    .as_package()
                    .map_or(crate::package::ResourceProfile::Standard, |pkg| {
                        pkg.manifest.resource_profile
                    });
                eprintln!(
                    "session-disposed: generation={} frames={} resources={:?}",
                    self.generation,
                    self.frames.get(),
                    report.counts
                );
                if self.policy.dev_state_enabled()
                    && let Some(telemetry) = report.telemetry
                    && telemetry.js_heap_post_dispose_bytes
                        > profile.dev_leak_warning_threshold(telemetry.js_memory_limit_bytes as u64)
                {
                    eprintln!(
                        "dev-memory-leak-warning: generation={} post_dispose_bytes={} limit_bytes={} resources={:?}",
                        self.generation,
                        telemetry.js_heap_post_dispose_bytes,
                        telemetry.js_memory_limit_bytes,
                        report.counts
                    );
                }
            }
            if report.counts != ResourceCounts::default()
                && let Some(reporter) = &self.policy.teardown_reporter
            {
                reporter(&report.counts);
            }
        }
        report
    }

    pub(crate) fn take_dev_warning(&self) -> Option<(MountRegion, DevWarning)> {
        let mut pending = self.dev_warning.borrow_mut();
        pending.as_ref()?;
        let region = self
            .primary
            .iter()
            .chain(self.layers.borrow().values())
            .find(|owned| !owned.is_lock_surface())
            .map(|owned| owned.region.clone())?;
        pending.take().map(|warning| (region, warning))
    }

    fn record_dev_warnings(&self, engine: &mut JsRuntime) {
        use std::fmt::Write as _;

        if !self.policy.dev_state_enabled() {
            return;
        }
        let peak = engine.peak_memory_usage_bytes();
        let limit = engine.memory_limit_bytes() as u64;
        let watermark = self.dev_heap_watermark.get();
        let warning = (limit * 65).div_ceil(100);
        let critical = (limit * 4).div_ceil(5);
        let next_threshold = match watermark {
            DevHeapWatermark::Normal => warning,
            DevHeapWatermark::Warning => critical,
            DevHeapWatermark::Critical => u64::MAX,
        };
        const HEAP_GC_COOLDOWN: Duration = Duration::from_secs(1);
        // Repeated spikes at the same threshold share a cooldown, even when
        // no banner appears. A confirmed warning does not delay escalation.
        let retained = if peak >= next_threshold
            && self.last_dev_heap_gc.get().is_none_or(|(checked, last)| {
                checked != watermark || last.elapsed() >= HEAP_GC_COOLDOWN
            })
            && engine.memory_usage_bytes() >= next_threshold
        {
            self.last_dev_heap_gc.set(Some((watermark, Instant::now())));
            engine.collect_memory_usage_bytes()
        } else {
            None
        };
        let next = if retained.is_some_and(|live| live >= critical)
            && watermark < DevHeapWatermark::Critical
        {
            Some((
                DevHeapWatermark::Critical,
                BannerSeverity::Error,
                "critical",
                "Critical V8 memory",
            ))
        } else if retained.is_some_and(|live| live >= warning)
            && watermark < DevHeapWatermark::Warning
        {
            Some((
                DevHeapWatermark::Warning,
                BannerSeverity::Warning,
                "warning",
                "High V8 memory",
            ))
        } else {
            None
        };
        if let (Some(live), Some((watermark, severity, label, title))) = (retained, next) {
            self.dev_heap_watermark.set(watermark);
            let resources = self
                .counts_with_work(self.work.resources())
                .warning_detail();
            eprintln!(
                "dev-memory-warning: severity={label} generation={} heap_bytes={live} peak_bytes={peak} limit_bytes={limit} {resources}",
                self.generation
            );
            const MIB: f64 = 1024.0 * 1024.0;
            self.dev_warning.replace(Some(DevWarning {
                severity,
                title,
                detail: format!(
                    "{:.1} MiB peak / {:.1} MiB limit ({:.1} MiB live); {resources}",
                    peak as f64 / MIB,
                    limit as f64 / MIB,
                    live as f64 / MIB
                ),
            }));
        }
        if let Some(warning) = self.bridges.take_large_children_warning() {
            const HINT: &str = "use VirtualList, VirtualGrid, or DataTable";
            let count = warning.child_count;
            let tag = warning.parent_tag;
            eprintln!(
                "dev-dom-warning: generation={} child_count={count} parent={tag:?} source={:?} hint=\"{HINT}\"",
                self.generation, warning.source
            );
            let mut pending = self.dev_warning.borrow_mut();
            if pending.is_none() {
                let mut detail = format!("{tag} has {count} direct children; {HINT}.");
                if let Some(source) = warning.source {
                    write!(detail, " {source}").expect("write to String");
                }
                *pending = Some(DevWarning {
                    severity: BannerSeverity::Warning,
                    title: "Large child list",
                    detail,
                });
            }
        }
    }

    fn record_dev_slow_turn(&self, phase: &'static str, elapsed: Duration) {
        const SLOW_TURN_THRESHOLD: Duration = Duration::from_millis(100);
        const SLOW_TURN_COOLDOWN: Duration = Duration::from_secs(2);
        const HINT: &str = "move heavy compute to spawnWorker or virtualize large lists";

        if !self.policy.dev_state_enabled() || elapsed < SLOW_TURN_THRESHOLD {
            return;
        }
        let now = Instant::now();
        if self
            .last_dev_slow_turn
            .get()
            .is_some_and(|last| now.saturating_duration_since(last) < SLOW_TURN_COOLDOWN)
        {
            return;
        }
        self.last_dev_slow_turn.set(Some(now));
        let duration_ms = elapsed.as_millis();
        let threshold_ms = SLOW_TURN_THRESHOLD.as_millis();
        eprintln!(
            "dev-slow-turn: generation={} phase={phase} duration_ms={duration_ms} threshold_ms={threshold_ms} hint=\"{HINT}\"",
            self.generation
        );
        let mut pending = self.dev_warning.borrow_mut();
        if pending.is_none() {
            *pending = Some(DevWarning {
                severity: BannerSeverity::Warning,
                title: "Slow JS turn",
                detail: format!(
                    "{phase} turn took {duration_ms} ms (>{threshold_ms} ms threshold); {HINT}."
                ),
            });
        }
    }
}

pub(super) fn module_function<'s>(
    s: &mut v8::PinScope<'s, '_>,
    module: v8::Local<'s, v8::Object>,
    name: &str,
) -> JsResult<v8::Local<'s, v8::Function>> {
    let value = v8_helpers::get_prop(s, module, name)?;
    if value.is_undefined() {
        return Err(v8_helpers::throw_type_error(
            s,
            &format!("missing module export {name}"),
        ));
    }
    v8::Local::<v8::Function>::try_from(value).map_err(|_| {
        v8_helpers::throw_type_error(s, &format!("module export {name} must be a function"))
    })
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.mount_started.get() {
            let _ = self.retire();
        } else {
            self.dispose([]);
        }
    }
}

pub(crate) fn parse_smaps_rollup(contents: &str) -> Option<ProcessMemory> {
    let mut memory = ProcessMemory::default();
    let mut saw_rss = false;
    for line in contents.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(kb_str) = rest.split_whitespace().next() else {
            continue;
        };
        let Ok(kb) = kb_str.parse::<u64>() else {
            continue;
        };
        let bytes = kb.saturating_mul(1024);
        match key {
            "Rss" => {
                memory.rss_bytes = bytes;
                saw_rss = true;
            }
            "Pss" => memory.pss_bytes = bytes,
            "Pss_Anon" => memory.pss_anon_bytes = bytes,
            "Pss_File" => memory.pss_file_bytes = bytes,
            "Private_Clean" => memory.private_clean_bytes = bytes,
            "Private_Dirty" => memory.private_dirty_bytes = bytes,
            _ => {}
        }
    }
    memory.uss_bytes = memory
        .private_clean_bytes
        .saturating_add(memory.private_dirty_bytes);
    saw_rss.then_some(memory)
}

pub(crate) fn sample_process_memory() -> Option<ProcessMemory> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
        parse_smaps_rollup(&text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn is_css_generic_font_family(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "serif"
            | "sans-serif"
            | "monospace"
            | "cursive"
            | "fantasy"
            | "system-ui"
            | "ui-serif"
            | "ui-sans-serif"
            | "ui-monospace"
            | "ui-rounded"
            | "emoji"
            | "math"
            | "fangsong"
    )
}

fn font_family_list_approved(value: &str, fonts: &Fonts, strict_rejections: bool) -> bool {
    let Some(families) = zgui_static_core::parse_css_font_family_list(value) else {
        return false;
    };
    if families.is_empty() {
        return true;
    }
    let probe_css = format!(".x {{ font-family: {value}; }}");
    let Ok(summary) = zgui_style::preflight_stylesheet(&probe_css) else {
        return false;
    };
    if strict_rejections {
        summary
            .font_families
            .iter()
            .all(|family| is_css_generic_font_family(family) || fonts.contains_family(family))
    } else {
        families
            .iter()
            .any(|family| is_css_generic_font_family(family) || fonts.contains_family(family))
    }
}

fn stylesheets_may_vary_fonts_on_dom(
    sheets: &[&str],
    fonts: &Fonts,
    strict_rejections: bool,
) -> bool {
    let mut all_var_refs = Vec::new();
    let mut all_custom_props = Vec::new();
    for &css in sheets {
        let Ok(summary) = zgui_style::preflight_stylesheet(css) else {
            return true;
        };
        let analysis = zgui_static_core::analyze_stylesheet_fonts(css);
        if analysis.opaque_dynamic_font {
            return true;
        }
        let has_unregistered_static = summary
            .font_families
            .iter()
            .any(|family| !is_css_generic_font_family(family) && !fonts.contains_family(family));
        if has_unregistered_static {
            if strict_rejections || analysis.has_font_shorthand {
                return true;
            }
            let every_list_resolves = analysis.static_font_family_lists.iter().all(|list| {
                list.iter().any(|family| {
                    is_css_generic_font_family(family) || fonts.contains_family(family)
                })
            });
            if !every_list_resolves {
                return true;
            }
        }
        all_var_refs.extend(analysis.font_var_refs);
        all_custom_props.extend(analysis.custom_properties);
    }

    for var_ref in &all_var_refs {
        for def in all_custom_props
            .iter()
            .filter(|def| def.name == var_ref.name)
        {
            if def.contains_var || !font_family_list_approved(&def.value, fonts, strict_rejections)
            {
                return true;
            }
        }
        if let Some(fallback) = &var_ref.fallback
            && !font_family_list_approved(fallback, fonts, strict_rejections)
        {
            return true;
        }
    }
    false
}

fn remap(module: &SessionModule, error: js_runtime::Diagnostic) -> SessionError {
    SessionError::Diagnostic(match module.as_package() {
        Some(package) => package.remap_diagnostic(error),
        None => error,
    })
}

#[cfg(test)]
mod tests;

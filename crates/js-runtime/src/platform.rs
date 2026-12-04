use std::sync::OnceLock;

use crate::{Diagnostic, DiagnosticKind};

/// V8's process-wide platform and thread protection configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum V8PlatformMode {
    Protected,
    Unprotected,
    SingleThreaded,
}

static V8_MODE: OnceLock<V8PlatformMode> = OnceLock::new();

/// Select the platform before creating runtimes. Protected mode must be initialized
/// before spawning threads, so they inherit V8's protection-key configuration.
pub fn init_v8_platform(mode: V8PlatformMode) -> Result<(), Diagnostic> {
    let actual = *V8_MODE.get_or_init(|| initialize_once(mode));
    if actual == mode {
        Ok(())
    } else {
        Err(Diagnostic::new(
            DiagnosticKind::Engine,
            "V8 initialization",
            format!(
                "V8 platform already initialized in {actual:?} mode; cannot switch to {mode:?}"
            ),
        ))
    }
}

/// Lazily initialize an unprotected platform if the process has not selected one.
pub fn ensure_v8_initialized() {
    V8_MODE.get_or_init(|| initialize_once(V8PlatformMode::Unprotected));
}

fn initialize_once(mode: V8PlatformMode) -> V8PlatformMode {
    // V8 158 can stretch a running function's interrupt budget to INT_MAX/2
    // during concurrent tiering. It can then exhaust OOM unwind headroom
    // before polling a termination request. Keep the JIT, but tier synchronously.
    // Disable OSR so a single allocating loop at the 16 MiB worker cap cannot
    // exhaust the 8 MiB unwind reserve before polling. Function-entry tiering stays on.
    v8::V8::set_flags_from_string(
        "--wasm-max-mem-pages=0 --code-cache-source-hash-sha256 \
         --no-concurrent-recompilation --no-use-osr",
    );
    let threads = (std::thread::available_parallelism().map_or(2, |n| n.get()) / 4).clamp(2, 4) as u32;
    let platform = match mode {
        V8PlatformMode::Protected => v8::new_default_platform(threads, false),
        V8PlatformMode::Unprotected => v8::new_unprotected_default_platform(threads, false),
        V8PlatformMode::SingleThreaded => {
            v8::V8::set_flags_from_string("--single-threaded");
            v8::new_single_threaded_default_platform(false)
        }
    };
    v8::V8::initialize_platform(platform.make_shared());
    v8::V8::initialize();
    mode
}

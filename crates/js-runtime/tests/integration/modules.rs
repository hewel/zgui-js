use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::atomic::Ordering,
    time::Duration,
};

use sha2::{Digest, Sha256};

use js_runtime::{
    DiagnosticKind, JsRuntime, MemoryFailure, PendingException, RejectionPolicy, RuntimeLimits,
    VerifiedModulePayload as Payload, VerifiedModuleProvider, bytecode_origin,
    compile_module_bytecode, compile_module_bytecode_in_dir, compile_verified_module_bytecode,
    engine_abi_tag,
    helpers::{caller_module_names, get_prop, import_module, set_method, set_prop},
    js::{self, Function, Local},
    new_closure,
};

use super::runtime::runtime;

#[test]
fn module_function_limit_reports_the_chunk_and_how_to_split_it() {
    let name = "chunks/oversized.mjs";
    let source = "(()=>{});\n".repeat(32_769);
    for error in [
        compile_module_bytecode(name, &source).unwrap_err(),
        runtime().load_module(name, &source).unwrap_err(),
    ] {
        for detail in [
            name, "32,768", "closures", "JSX", "generators", "split", "import()",
        ] {
            assert!(error.message.contains(detail), "{error}");
        }
    }
}

#[derive(Default)]
struct Provider {
    payloads: HashMap<&'static str, Payload>,
    resolved: RefCell<Vec<(String, String)>>,
    loaded: RefCell<Vec<String>>,
    written: RefCell<HashMap<String, Vec<u8>>>,
    blocked: Cell<bool>,
}

impl VerifiedModuleProvider for Provider {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        self.resolved
            .borrow_mut()
            .push((referrer.into(), specifier.into()));
        let target = specifier.strip_prefix("./").unwrap_or(specifier);
        if self.blocked.get() || !self.payloads.contains_key(target) {
            return Err(format!("blocked import {specifier} from {referrer}"));
        }
        Ok(target.into())
    }
    fn load(&self, canonical_name: &str) -> Result<Payload, String> {
        self.loaded.borrow_mut().push(canonical_name.into());
        self.payloads
            .get(canonical_name)
            .cloned()
            .ok_or_else(|| format!("missing module {canonical_name}"))
    }
    fn store_code_cache(&self, name: &str, data: &[u8]) {
        self.written.borrow_mut().insert(name.into(), data.to_vec());
    }
}

fn source(text: &str) -> Payload {
    Payload::Source(text.into())
}

fn export(rt: &mut JsRuntime, name: &str) -> String {
    rt.with_module(|s, root| Ok(get_prop(s, root, name)?.to_rust_string_lossy(s)))
        .unwrap()
}

fn call(rt: &mut JsRuntime, name: &str) -> Result<String, js_runtime::Diagnostic> {
    rt.with_module(|s, root| {
        let f = Local::<Function>::try_from(get_prop(s, root, name)?).unwrap();
        let recv = js::undefined(s);
        let result = f.call(s, recv.into(), &[]).ok_or(PendingException)?;
        Ok(result.to_rust_string_lossy(s))
    })
}

#[test]
fn module_tables_are_charged_at_load_and_inline_caches_only_once_on_call() {
    let mut rt = runtime();
    let before = rt.memory_breakdown();
    let source = format!(
        "const values = new Uint8Array(4096);
         const readers = [{}];
         export function read() {{ return readers[0](values); }}",
        "v => v.length,".repeat(512)
    );
    rt.load_module("readers", &source).unwrap();
    let loaded = rt.memory_breakdown();
    assert!(loaded.bytecode_bytes > before.bytecode_bytes);
    assert!(loaded.module_metadata_bytes > before.module_metadata_bytes + 16_384);
    assert!(loaded.array_buffer_bytes >= before.array_buffer_bytes + 4096);
    assert!(rt.memory_usage_bytes() > before.total_charged_bytes);
    assert_eq!(call(&mut rt, "read").unwrap(), "4096");
    let warm = rt.memory_breakdown();
    assert!(warm.inline_cache_bytes > loaded.inline_cache_bytes);
    assert!(warm.total_charged_bytes > loaded.total_charged_bytes);
    assert_eq!(warm.total_charged_bytes, rt.memory_usage_bytes());
    assert_eq!(
        warm.total_charged_bytes,
        warm.managed_heap_bytes
            + warm.array_buffer_bytes
            + warm.bytecode_bytes
            + warm.module_metadata_bytes
            + warm.inline_cache_bytes
    );
    assert_eq!(call(&mut rt, "read").unwrap(), "4096");
    assert_eq!(
        rt.memory_breakdown().inline_cache_bytes,
        warm.inline_cache_bytes
    );
}

#[test]
fn graph_preflight_rejects_metadata_even_when_bytecode_fits() {
    let source = format!("export const f = [{}];", "() => 1,".repeat(2048));
    let mut probe = runtime();
    let before = probe.memory_breakdown();
    probe.load_module("many", &source).unwrap();
    let after = probe.memory_breakdown();
    let code = after.bytecode_bytes - before.bytecode_bytes;
    let tables = after.module_metadata_bytes - before.module_metadata_bytes;

    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: js_runtime::MIN_MEMORY_LIMIT_BYTES,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    let size = rt.array_buffer_limit_bytes() - (code + tables / 2) as usize;
    rt.evaluate_script(&format!(
        "globalThis.keep = new ArrayBuffer({size}); 'ready'"
    ))
    .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    assert!(rt.array_buffer_limit_bytes() >= code as usize);
    let error = rt.preflight_module("many", &source).unwrap_err();
    assert_eq!(
        error.memory_failure,
        Some(MemoryFailure::CodeBudgetExceeded)
    );
}

#[test]
fn graph_preflight_links_cycles_and_diamonds_without_evaluation_or_root_replacement() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            (
                "left",
                source(
                    "import {shared} from './shared'; import {label} from './main'; export const left = () => label + shared;",
                ),
            ),
            (
                "right",
                source("import {shared} from './shared'; export const right = shared;"),
            ),
            (
                "shared",
                source(
                    "globalThis.sharedRuns = (globalThis.sharedRuns ?? 0) + 1; export const shared = 'S';",
                ),
            ),
            (
                "main",
                source("throw Error('must use the root supplied by the host');"),
            ),
        ]),
        ..Provider::default()
    });
    let root = "import {left} from './left'; import {right} from './right'; export const label = 'L'; export const outcome = left() + right; export const meta = import.meta.url;";
    let mut rt = runtime();
    rt.load_module("earlier", "export const outcome = 'earlier'")
        .unwrap();
    rt.set_module_provider(provider.clone());
    rt.preflight_module("main", root).unwrap();
    assert_eq!(export(&mut rt, "outcome"), "earlier");
    assert_eq!(
        rt.evaluate_script("typeof sharedRuns").unwrap(),
        "undefined"
    );
    assert!(
        rt.preflight_module("invalid", "import {nope} from './shared'")
            .is_err()
    );
    assert!(
        rt.preflight_module("attributes", "import './shared' with {type: 'json'}")
            .is_err()
    );
    assert!(
        rt.preflight_module("deferred", "import defer * as shared from './shared'")
            .is_err()
    );
    assert_eq!(export(&mut rt, "outcome"), "earlier");
    rt.load_module("main", root).unwrap();
    assert_eq!(export(&mut rt, "outcome"), "LSS");
    assert_eq!(export(&mut rt, "meta"), "main");
    assert_eq!(rt.evaluate_script("String(sharedRuns)").unwrap(), "1");
}

#[test]
fn syntax_diagnostics_locate_invalid_entries_and_static_dependencies() {
    const BROKEN: &str = "\nexport const broken = ;";
    let mut rt = runtime();
    rt.set_module_provider(Rc::new(Provider {
        payloads: HashMap::from([("chunks/läzy.mjs", source(BROKEN))]),
        ..Provider::default()
    }));
    for (diagnostic, frame) in [
        (
            rt.load_module("entry.mjs", BROKEN).unwrap_err(),
            "    at entry.mjs:2:23",
        ),
        (
            rt.preflight_module("entry.mjs", "import './chunks/läzy.mjs';")
                .unwrap_err(),
            "    at chunks/läzy.mjs:2:23",
        ),
        (
            compile_module_bytecode("entry.mjs", BROKEN).unwrap_err(),
            "    at entry.mjs:2:23",
        ),
    ] {
        assert_eq!(diagnostic.kind, DiagnosticKind::Exception);
        let stack = diagnostic.stack.as_deref().unwrap();
        assert!(stack.starts_with("SyntaxError:"), "{stack}");
        assert_eq!(stack.lines().last(), Some(frame));
    }
    for stack in ["undefined", "''"] {
        rt.evaluate_script(&format!(
            "Error.prepareStackTrace = () => {stack}; 'installed'"
        ))
        .unwrap();
        let err = rt.load_module("entry.mjs", BROKEN).unwrap_err();
        assert_eq!(
            err.stack.as_deref(),
            Some("SyntaxError: Unexpected token\n    at entry.mjs:2:23")
        );
    }
}

#[test]
fn syntax_diagnostics_do_not_emit_partial_location_frames() {
    const HEADER: &str = "SyntaxError: Unexpected token";
    const FRAME: &str = "    at é.mjs:2:23";
    let full_len = HEADER.len() + 1 + FRAME.len();
    for max in [full_len - 1, full_len] {
        let mut rt = JsRuntime::new(RuntimeLimits {
            max_diagnostic_bytes: max,
            ..RuntimeLimits::default()
        })
        .unwrap();
        let err = rt
            .load_module("é.mjs", "\nexport const broken = ;")
            .unwrap_err();
        let stack = err.stack.as_deref().unwrap();
        if max == full_len {
            assert_eq!(stack, format!("{HEADER}\n{FRAME}"));
        } else {
            assert_eq!(stack, HEADER);
        }
    }
}

#[test]
fn module_lifecycle_handles_jobs_rejections_and_pending_completion() {
    let mut rt = runtime();
    let result = rt.run_smoke_module("jobs.mjs", "let ready = false; await Promise.resolve().then(() => { ready = true; }); export function runSmoke() { if (!ready) throw new Error('unsettled'); queueMicrotask(() => { globalThis.afterSmoke = true }); return 'module:ok'; }").unwrap();
    assert_eq!(result, "module:ok");
    assert!(rt.checkpoint_due());
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(rt.evaluate_script("String(afterSmoke)").unwrap(), "true");
    let smoke_error = rt
        .run_smoke_module(
            "smoke-error.mjs",
            "export function runSmoke() { throw Error('smoke failure'); }",
        )
        .unwrap_err();
    assert_eq!(
        (smoke_error.phase, smoke_error.message.as_str()),
        ("runSmoke", "smoke failure")
    );
    rt.load_module("app", "export const result = 'published'")
        .unwrap();
    for text in [
        "throw new Error('module rejection sentinel');",
        "await Promise.resolve(); throw new Error('module rejection sentinel');",
    ] {
        let rejected = rt.load_module("rejected.mjs", text).unwrap_err();
        assert_eq!(
            (rejected.kind, rejected.message.as_str()),
            (DiagnosticKind::Exception, "module rejection sentinel")
        );
        assert!(
            rt.drain_rejections(RejectionPolicy::Log)
                .unwrap()
                .updates
                .is_empty()
        );
        assert_eq!(export(&mut rt, "result"), "published");
    }
    let pending = rt
        .load_module(
            "pending.mjs",
            "await new Promise(() => {}); export const result = 'wrong'",
        )
        .unwrap_err();
    assert_eq!(pending.kind, DiagnosticKind::PendingModule);
    assert_eq!(export(&mut rt, "result"), "published");
}

#[test]
fn active_code_loads_reclaim_dead_buffers_but_not_live_ones() {
    const PADDING: usize = 512 * 1024;
    let lazy = format!("export const answer = '{}'.length;", "x".repeat(PADDING));
    for dynamic in [true, false] {
        for retain in [false, true] {
            let mut rt = JsRuntime::new(RuntimeLimits {
                allow_eval: !dynamic,
                memory_limit_bytes: js_runtime::MIN_MEMORY_LIMIT_BYTES,
                ..RuntimeLimits::default()
            })
            .unwrap();
            rt.set_module_provider(Rc::new(Provider {
                payloads: HashMap::from([("lazy.mjs", source(&lazy))]),
                ..Provider::default()
            }));
            let load = if dynamic {
                "import('./lazy.mjs').then(m => { answer = m.answer; });"
            } else {
                rt.evaluate_script(&format!(
                    "globalThis.program = \"'\" + 'x'.repeat({PADDING}) + \"'.length\"; 'ready'"
                ))
                .unwrap();
                "answer = eval(program);"
            };
            // Return from the allocating frame so no temporary register keeps the buffer alive.
            let release = if retain {
                ""
            } else {
                "globalThis.buffer = null;"
            };
            rt.load_module(
                "main.mjs",
                &format!(
                    "function fill() {{ globalThis.buffer = new ArrayBuffer(size); }}
                     export let answer;
                     export function trigger() {{ fill(); {release} {load} }}"
                ),
            )
            .unwrap();
            rt.collect_memory_usage_bytes().unwrap();
            // Leave enough for the import promise, but less than the bytecode literal.
            let size = rt.array_buffer_limit_bytes() - PADDING / 4;
            rt.evaluate_script(&format!("globalThis.size = {size}; 'ready'"))
                .unwrap();
            let result = call(&mut rt, "trigger");
            if retain {
                let error = result.unwrap_err();
                assert_eq!(error.kind, DiagnosticKind::Engine);
                assert_eq!(error.message, "out of memory");
                assert_eq!(
                    error.memory_failure,
                    Some(MemoryFailure::CodeBudgetExceeded)
                );
                assert!(error.is_fatal_oom());
                assert_eq!(
                    rt.evaluate_script("'poisoned'").unwrap_err().memory_failure,
                    error.memory_failure
                );
            } else {
                result.unwrap();
                assert!(rt.pump_jobs().diagnostics.is_empty());
                assert_eq!(export(&mut rt, "answer"), PADDING.to_string());
                assert_eq!(rt.array_buffer_live_bytes(), 0);
                assert_eq!(rt.evaluate_script("'healthy'").unwrap(), "healthy");
            }
        }
    }
}

#[test]
fn dynamic_import_reauthorizes_cache_hits_and_reports_real_rejections() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            (
                "lazy",
                source(
                    "await Promise.resolve(); globalThis.loaded = (globalThis.loaded ?? 0) + 1; export const value = 'loaded';",
                ),
            ),
            (
                "fail",
                source("await Promise.resolve(); throw Error('real reason');"),
            ),
        ]),
        ..Provider::default()
    });
    let mut rt = runtime();
    rt.set_module_provider(provider.clone());
    rt.load_module("app", r#"
        export let result = 'pending';
        export let denied = 'none';
        export function trigger() {
            import('./lazy').then(m => { result = m.value; }, e => { denied = e.message; });
            return result;
        }
        export async function fail() { try { await import('./fail'); } catch (e) { globalThis.failure = e.message; } }
        export function runFail() { fail(); return 'queued'; }
    "#).unwrap();
    assert_eq!(call(&mut rt, "trigger").unwrap(), "pending");
    assert_eq!(
        rt.evaluate_script("typeof loaded").unwrap(),
        "undefined",
        "import must not pump a checkpoint"
    );
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(export(&mut rt, "result"), "loaded");
    provider.blocked.set(true);
    assert_eq!(call(&mut rt, "trigger").unwrap(), "loaded");
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert!(export(&mut rt, "denied").contains("blocked import ./lazy from app"));
    assert_eq!(rt.evaluate_script("String(loaded)").unwrap(), "1");
    assert_eq!(
        provider
            .resolved
            .borrow()
            .iter()
            .filter(|(from, spec)| from == "app" && spec == "./lazy")
            .count(),
        2
    );
    provider.blocked.set(false);
    call(&mut rt, "runFail").unwrap();
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(rt.evaluate_script("failure").unwrap(), "real reason");
    assert!(
        rt.drain_rejections(RejectionPolicy::Log)
            .unwrap()
            .updates
            .is_empty()
    );
}

#[test]
fn dynamic_import_coerces_specifiers_without_aliasing_invalid_names_or_attributes() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            ("�", source("globalThis.badSpecifierRan = true;")),
            ("ok", source("export const value = 'authorized';")),
        ]),
        ..Provider::default()
    });
    let mut rt = runtime();
    rt.set_module_provider(provider.clone());
    rt.load_module(
        "app",
        r#"
            export let decoded = 'pending';
            export let badName = 'pending';
            export let badAttrs = 'pending';
            export function trigger() {
                import({ toString() { return './ok'; } }).then(m => { decoded = m.value; });
                import('\uD800').catch(e => { badName = e.message; });
                import('./ok', { with: { type: 'json' } }).catch(e => { badAttrs = e.message; });
                return 'queued';
            }
        "#,
    )
    .unwrap();
    assert_eq!(call(&mut rt, "trigger").unwrap(), "queued");
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(export(&mut rt, "decoded"), "authorized");
    assert_eq!(
        export(&mut rt, "badName"),
        "module specifier must be Unicode"
    );
    assert_eq!(
        export(&mut rt, "badAttrs"),
        "unsupported dynamic import attributes"
    );
    assert_eq!(
        &*provider.resolved.borrow(),
        &[("app".into(), "./ok".into())],
    );
}

#[test]
fn static_and_dynamic_imports_share_linked_namespace_and_live_bindings() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            (
                "counter",
                source("export let count = 0; export const bump = () => ++count;"),
            ),
            ("alias", source("export * from './counter';")),
            ("other", source("export { count, bump } from './counter';")),
            (
                "diamond",
                source("export * from './alias'; export * from './other';"),
            ),
        ]),
        ..Provider::default()
    });
    let mut rt = runtime();
    rt.set_module_provider(provider.clone());
    rt.load_module(
        "app",
        r#"
        import * as counter from './counter';
        import * as diamond from './diamond';
        export let status = 'waiting';
        export function trigger() {
            const part = 'counter';
            import('./' + part).then(loaded => {
                loaded.bump();
                status = (loaded === counter) + ':' + diamond.count;
            });
            return status;
        }
    "#,
    )
    .unwrap();
    assert_eq!(call(&mut rt, "trigger").unwrap(), "waiting");
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(export(&mut rt, "status"), "true:1");
    assert_eq!(
        provider
            .loaded
            .borrow()
            .iter()
            .filter(|name| name.as_str() == "counter")
            .count(),
        1,
    );
}

#[test]
fn async_static_cycle_uses_hoisted_exports_and_waits_for_dependency_body() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            (
                "app",
                source("throw Error('must not load the supplied root');"),
            ),
            (
                "async",
                source(
                    r#"
                import { seed } from './app';
                export let value = seed();
                value += await Promise.resolve(2);
            "#,
                ),
            ),
        ]),
        ..Provider::default()
    });
    let mut rt = runtime();
    rt.set_module_provider(provider);
    let app = r#"
        import { value } from './async';
        export function seed() { return 40; }
        export const result = String(value);
    "#;
    rt.preflight_module("app", app).unwrap();
    rt.load_module("app", app).unwrap();
    assert_eq!(export(&mut rt, "result"), "42");
}

#[test]
fn synchronous_dependency_failure_does_not_run_later_siblings() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            ("fail", source("throw Error('first dependency failed');")),
            (
                "later",
                source("export const value = 'later'; globalThis.laterRan = true;"),
            ),
        ]),
        ..Provider::default()
    });
    let mut rt = runtime();
    rt.set_module_provider(provider);
    let err = rt
        .load_module("entry", "import './fail'; import './later';")
        .unwrap_err();
    assert_eq!(err.message, "first dependency failed");
    assert_eq!(rt.evaluate_script("typeof laterRan").unwrap(), "undefined");
    rt.load_module("other", "export { value } from './later';")
        .unwrap();
    assert_eq!(export(&mut rt, "value"), "later");
    assert_eq!(rt.evaluate_script("String(laterRan)").unwrap(), "true");
}

#[test]
fn replacement_module_provider_reloads_dependencies_and_revokes_queued_imports() {
    let old = Rc::new(Provider {
        payloads: HashMap::from([
            ("dep", source("export const value = 'old';")),
            ("queued", source("globalThis.oldRan = true;")),
        ]),
        ..Provider::default()
    });
    let new = Rc::new(Provider {
        payloads: HashMap::from([("dep", source("export const value = 'new';"))]),
        ..Provider::default()
    });
    let mut rt = runtime();
    let source = "import { value } from './dep'; export { value };";
    rt.set_module_provider(old.clone());
    rt.load_module("before", source).unwrap();
    assert_eq!(export(&mut rt, "value"), "old");
    rt.with_context(|s| {
        let promise = import_module(s, "before", "./queued")?;
        let global = s.global();
        set_prop(s, global, "queued", promise.into())
    })
    .unwrap();
    rt.set_module_provider(new.clone());
    rt.load_module("after", source).unwrap();
    assert_eq!(export(&mut rt, "value"), "new");
    assert_eq!(&*old.loaded.borrow(), &["dep", "queued"]);
    assert_eq!(&*new.loaded.borrow(), &["dep"]);
    rt.evaluate_script("queued.catch(e => globalThis.failure = e.message); 'queued'")
        .unwrap();
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(rt.evaluate_script("typeof oldRan").unwrap(), "undefined");
    assert_eq!(
        rt.evaluate_script("failure").unwrap(),
        "module provider changed before import evaluation"
    );
}

#[test]
fn programmatic_import_closes_authorization_gate_before_evaluating_js() {
    let provider = Rc::new(Provider {
        payloads: HashMap::from([(
            "lazy",
            source("globalThis.seenOpen = gateOpen(); export const value = 3;"),
        )]),
        ..Provider::default()
    });
    let mut rt = runtime();
    rt.set_module_provider(provider.clone());
    let gate = Rc::new(Cell::new(true));
    rt.with_context(|s| {
        let state = Rc::clone(&gate);
        let check = new_closure(s, move |s, _, mut rv| {
            rv.set(js::Boolean::new(s, state.get()).into())
        })?;
        let global = s.global();
        set_method(s, global, "gateOpen", check)?;
        let promise = import_module(s, "host-approved", "./lazy")?;
        set_prop(s, global, "loadedModule", promise.into())
    })
    .unwrap();
    gate.set(false);
    provider.blocked.set(true);
    rt.evaluate_script("loadedModule.then(m => globalThis.value = m.value); 'queued'")
        .unwrap();
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(
        rt.evaluate_script("String(seenOpen) + ':' + value")
            .unwrap(),
        "false:3"
    );
    assert_eq!(
        &*provider.resolved.borrow(),
        &[("host-approved".into(), "./lazy".into())]
    );
}

#[test]
fn bundled_module_can_call_a_closure_beyond_the_standalone_compiler_limit() {
    let source = format!(
        "let handler;\n{}handler = () => 42;\nexport const answer = handler();",
        "handler = () => 0;\n".repeat(12_930)
    );
    let bytes = compile_module_bytecode("bundle.mjs", &source).unwrap();
    let mut rt = runtime();
    rt.load_bytecode_module(&bytes).unwrap();
    assert_eq!(export(&mut rt, "answer"), "42");
}

#[test]
fn verified_bytecode_keeps_logical_source_coordinates_and_canonical_provenance() {
    const DISPLAY: &str = "bundle:demo/app.mjs";
    const CANONICAL: &str = "zgui-ext://demo/dist/app.mjs";
    let text = "export const meta = import.meta.url;\nexport function boom() {\n  throw new Error('bytecode-boom');\n}\nexport function names() { return whereFrom(); }\nexport function trigger() { import('./chunk').then(m => { globalThis.chunk = m.value; }); return 'queued'; }\n";
    let bytes = compile_module_bytecode(DISPLAY, text).unwrap();
    assert_eq!(bytecode_origin(&bytes), Ok(DISPLAY));
    assert_eq!(
        &bytes[28 + DISPLAY.len()..28 + DISPLAY.len() + text.len()],
        text.as_bytes()
    );
    let mut rt = runtime();
    let chunk =
        compile_module_bytecode("chunk-display", "export const value = 'from cache';").unwrap();
    let provider = Rc::new(Provider {
        payloads: HashMap::from([("chunk", Payload::Bytecode(chunk))]),
        ..Provider::default()
    });
    rt.set_module_provider(provider.clone());
    rt.with_context(|s| {
        let where_from = new_closure(s, |s, _, mut ret| {
            let names = caller_module_names(s, 5);
            if let Some(value) = js::String::new(
                s,
                names
                    .first()
                    .and_then(Option::as_deref)
                    .unwrap_or("unknown"),
            ) {
                ret.set(value.into());
            }
        })?;
        let global = s.global();
        set_method(s, global, "whereFrom", where_from)
    })
    .unwrap();
    assert_eq!(
        rt.load_named_bytecode_module(CANONICAL, "wrong", &bytes)
            .unwrap_err()
            .kind,
        DiagnosticKind::Engine
    );
    rt.load_named_bytecode_module(CANONICAL, DISPLAY, &bytes)
        .unwrap();
    assert_eq!(export(&mut rt, "meta"), DISPLAY);
    assert_eq!(call(&mut rt, "names").unwrap(), CANONICAL);
    assert_eq!(
        rt.evaluate_script(&format!(
            "Error.prepareStackTrace = () => '{CANONICAL}'; whereFrom();\n//# sourceURL={CANONICAL}"
        ))
        .unwrap(),
        "unknown"
    );
    rt.evaluate_script("delete Error.prepareStackTrace; 'restored'")
        .unwrap();
    let boom = call(&mut rt, "boom").unwrap_err();
    assert_eq!(boom.message, "bytecode-boom");
    assert!(
        boom.stack
            .unwrap()
            .contains("at boom (bundle:demo/app.mjs:3:9)")
    );
    let bare = compile_module_bytecode(DISPLAY, "throw Error('bare');").unwrap();
    let stack = rt.load_bytecode_module(&bare).unwrap_err().stack.unwrap();
    assert!(stack.contains("bundle:demo/app.mjs:1:7"), "{stack}");
    assert_eq!(call(&mut rt, "trigger").unwrap(), "queued");
    assert!(rt.pump_jobs().diagnostics.is_empty());
    assert_eq!(rt.evaluate_script("chunk").unwrap(), "from cache");
    assert!(
        provider
            .resolved
            .borrow()
            .iter()
            .any(|(from, _)| from == CANONICAL)
    );
}

#[test]
fn engine_abi_binds_bytecode_to_ibex_patches_and_host_esm() {
    use std::env::consts::{ARCH, OS};

    let abi = engine_abi_tag();
    let fields: Vec<_> = abi.split(':').collect();
    let [
        "ibex-ibc-v1",
        revision,
        patch,
        "esm1",
        ARCH,
        OS,
        endian,
        bits,
    ] = fields[..]
    else {
        panic!("unexpected engine ABI: {abi}");
    };
    assert_eq!(revision, js_runtime::engine_version());
    for (value, len) in [(revision, 40), (patch, 16)] {
        assert_eq!(value.len(), len);
        assert!(
            value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
    }
    assert_eq!(
        endian,
        if cfg!(target_endian = "little") {
            "le"
        } else {
            "be"
        }
    );
    assert_eq!(bits, usize::BITS.to_string());

    let text = "export const value = 7;";
    let good = compile_module_bytecode("lazy", text).unwrap();
    let other_patch = u64::from_str_radix(patch, 16).unwrap() ^ 1;
    for foreign in [
        abi.replace(&format!(":{patch}:"), &format!(":{other_patch:016x}:")),
        abi.replace(":esm1:", ":esm2:"),
    ] {
        let mut stale = good.clone();
        stale[8..12].copy_from_slice(&Sha256::digest(&foreign)[..4]);
        seal_digest(&mut stale, &foreign);
        assert!(bytecode_origin(&stale).is_err());
        let mut rt = runtime();
        assert_eq!(
            rt.load_bytecode_module(&stale).unwrap_err().kind,
            DiagnosticKind::Engine
        );
        let provider = Rc::new(Provider {
            payloads: HashMap::from([(
                "lazy",
                Payload::CachedSource {
                    source: text.into(),
                    cache: Some(stale),
                },
            )]),
            ..Provider::default()
        });
        rt.set_module_provider(provider.clone());
        rt.load_module("root", "export {value} from './lazy';")
            .unwrap();
        assert_eq!(export(&mut rt, "value"), "7");
        assert_eq!(
            bytecode_origin(&provider.written.borrow()["lazy"]),
            Ok("lazy")
        );
    }
}

#[test]
fn code_cache_checks_envelope_and_verifies_ibex_payload_before_evaluation() {
    let good =
        compile_module_bytecode("root", "globalThis.ran = true; export const answer = 7;").unwrap();
    let mut rt = runtime();
    for (offset, bytes) in [
        (0, b"ZGV8".to_vec()),
        (4, 2u32.to_le_bytes().to_vec()),
        (8, vec![good[8] ^ 0xff]),
        (12, 1u32.to_le_bytes().to_vec()),
        (16, 0u32.to_le_bytes().to_vec()),
        (20, u32::MAX.to_le_bytes().to_vec()),
        (24, 0u32.to_le_bytes().to_vec()),
        (24, (i32::MAX as u32 + 1).to_le_bytes().to_vec()),
        (28, vec![0]),
        (28, vec![0xff]),
        (32, vec![0xff]),
    ] {
        let mut bad = good.clone();
        bad[offset..offset + bytes.len()].copy_from_slice(&bytes);
        assert_eq!(
            rt.load_bytecode_module(&bad).unwrap_err().kind,
            DiagnosticKind::Engine,
            "offset {offset}"
        );
    }
    let mut trailing = good.clone();
    trailing.push(0);
    for bad in [
        &good[..27],
        &good[..good.len() - 1],
        &trailing,
        &vec![0u8; js_runtime::MAX_CODE_CACHE_CONTAINER_BYTES + 1],
    ] {
        assert_eq!(
            rt.load_bytecode_module(bad).unwrap_err().kind,
            DiagnosticKind::Engine
        );
    }
    // Lengths and UTF-8 still agree, but the source is no longer covered by the integrity digest.
    let mismatched = change_source_length(&good);
    assert_eq!(
        rt.load_bytecode_module(&mismatched).unwrap_err().kind,
        DiagnosticKind::Engine
    );
    // The trusted-format digest matches, but the embedded code is not an Ibex artifact.
    let mut invalid_ibex = good.clone();
    let start = payload_start(&invalid_ibex);
    let metadata_len = field(&invalid_ibex, start) as usize;
    invalid_ibex[start + 4 + metadata_len] ^= 0xff;
    renew_digest(&mut invalid_ibex);
    assert_eq!(
        rt.load_bytecode_module(&invalid_ibex).unwrap_err().kind,
        DiagnosticKind::Engine
    );
    assert_eq!(rt.evaluate_script("typeof ran").unwrap(), "undefined");
    rt.load_bytecode_module(&good).unwrap();
    assert_eq!(export(&mut rt, "answer"), "7");
    let empty = compile_module_bytecode("empty", "").unwrap();
    rt.load_bytecode_module(&empty).unwrap();
}

fn invalid_cold_closure() -> Vec<u8> {
    let mut bytes = compile_module_bytecode(
        "cold.mjs",
        "globalThis.started = true; export function cold() { return 42; }",
    )
    .unwrap();
    let payload = payload_start(&bytes);
    let start = payload + 4 + field(&bytes, payload) as usize;
    let bytecode = &bytes[start..bytes.len() - 32];
    let module = ibex_bc::verify_module_header(bytecode).unwrap();
    let cold = (0..module.header.num_functions)
        .filter_map(|id| module.function_meta(id))
        .find(|meta| module.string_to_rust(meta.name_str).as_deref() == Some("cold"))
        .unwrap();
    let offset = module.header.code_off as usize + cold.code_off as usize;
    // Invalid opcode in the cold body, not in the factory that creates it.
    bytes[start + offset] = 0xff;
    renew_digest(&mut bytes);
    bytes
}

#[test]
fn package_verification_rejects_a_bad_uninvoked_closure_before_any_top_level_effect() {
    let bytes = invalid_cold_closure();
    let mut rt = runtime();
    assert_eq!(
        rt.load_bytecode_module(&bytes).unwrap_err().kind,
        DiagnosticKind::Engine
    );
    assert_eq!(rt.evaluate_script("typeof started").unwrap(), "undefined");
}

#[test]
fn interruption_preempts_syntax_and_bytecode_errors_inside_an_entry() {
    const BUDGET: Duration = Duration::from_millis(10);
    let mut rt = JsRuntime::new(RuntimeLimits {
        cleanup_timeout: BUDGET,
        ..RuntimeLimits::default()
    })
    .unwrap();
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            ("source", source("export const =")),
            ("package", Payload::Bytecode(invalid_cold_closure())),
        ]),
        ..Provider::default()
    });
    rt.set_module_provider(provider.clone());
    let cancel = rt.cancel_handle();
    for target in ["source", "package", "eval"] {
        for reason in ["cancelled", "timeout"] {
            let error = rt
                .with_cleanup_context(|s| {
                    // Interrupt after entry admission, before the compiler or verifier runs.
                    if reason == "cancelled" {
                        cancel.store(true, Ordering::Release);
                    } else {
                        std::thread::sleep(BUDGET);
                    }
                    if target == "eval" {
                        assert!(s.eval("const =", "broken.js").is_err());
                    } else {
                        assert!(import_module(s, "main", target).is_err());
                        assert_eq!(provider.loaded.borrow_mut().pop().as_deref(), Some(target));
                    }
                    // A normal JS parse/verification error would be catchable/reject a promise.
                    assert!(s.has_terminated());
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(error.kind, DiagnosticKind::Interrupted);
            assert_eq!(error.message, format!("execution interrupted: {reason}"));
            cancel.store(false, Ordering::Release);
            assert_eq!(rt.evaluate_script("'healthy'").unwrap(), "healthy");
        }
    }
}

fn field(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn payload_start(bytes: &[u8]) -> usize {
    28 + field(bytes, 16) as usize + field(bytes, 20) as usize
}

fn change_source_length(good: &[u8]) -> Vec<u8> {
    let source_len = field(good, 20);
    let mut bad = good.to_vec();
    bad.insert(payload_start(good), b' ');
    bad[20..24].copy_from_slice(&(source_len + 1).to_le_bytes());
    bad
}

fn renew_digest(bytes: &mut [u8]) {
    seal_digest(bytes, &engine_abi_tag());
}

fn seal_digest(bytes: &mut [u8], abi: &str) {
    let offset = bytes.len() - 32;
    let mut sum = Sha256::new();
    sum.update(Sha256::digest(abi.as_bytes()));
    sum.update(&bytes[..offset]);
    bytes[offset..].copy_from_slice(&sum.finalize());
}

#[test]
fn cached_source_repairs_rejected_cache_without_double_eval_and_reuses_valid_cache() {
    let text = "globalThis.evals = (globalThis.evals ?? 0) + 1; export const value = evals;";
    let good = compile_module_bytecode("lazy", text).unwrap();
    let mut corrupt_cache = good.clone();
    let code_start = 28 + "lazy".len() + text.len();
    corrupt_cache[code_start] ^= 0xff;
    let other_text = "throw Error('not verified');";
    let different_source = compile_module_bytecode("lazy", other_text).unwrap();
    let other_cache = &different_source[28 + "lazy".len() + other_text.len()..];
    let mut rejected_cache = good[..code_start].to_vec();
    rejected_cache[24..28].copy_from_slice(&(other_cache.len() as u32).to_le_bytes());
    rejected_cache.extend_from_slice(other_cache);
    for (cache, expected_write) in [
        (None, true),
        (Some(different_source), true),
        (Some(corrupt_cache), true),
        (Some(rejected_cache), true),
        (Some(good), false),
    ] {
        let mut rt = runtime();
        let provider = Rc::new(Provider {
            payloads: HashMap::from([(
                "lazy",
                Payload::CachedSource {
                    source: text.into(),
                    cache,
                },
            )]),
            ..Provider::default()
        });
        rt.set_module_provider(provider.clone());
        rt.load_module("root", "import {value} from './lazy'; export {value};")
            .unwrap();
        assert_eq!(export(&mut rt, "value"), "1");
        assert_eq!(rt.evaluate_script("String(evals)").unwrap(), "1");
        let written = provider.written.borrow();
        assert_eq!(written.contains_key("lazy"), expected_write);
        if let Some(bytes) = written.get("lazy") {
            let mut fresh = runtime();
            fresh.load_bytecode_module(bytes).unwrap();
            assert_eq!(export(&mut fresh, "value"), "1");
        }
    }
}

#[test]
fn same_length_source_mismatch_fails_closed_or_repairs_the_cache() {
    const NAME: &str = "dep";
    let old = "globalThis.ran = 'old'; export const value = 'old';";
    let new = "globalThis.ran = 'new'; export const value = 'new';";
    assert_eq!(old.len(), new.len());
    let mut mismatch = compile_module_bytecode(NAME, old).unwrap();
    let start = 28 + NAME.len();
    mismatch[start..start + new.len()].copy_from_slice(new.as_bytes());
    let mut strict = runtime();
    let provider = Rc::new(Provider {
        payloads: HashMap::from([(NAME, Payload::Bytecode(mismatch.clone()))]),
        ..Provider::default()
    });
    strict.set_module_provider(provider);
    let root = "import { value } from './dep'; export { value };";
    let diag = strict.load_module("root", root).unwrap_err();
    assert_eq!(diag.kind, DiagnosticKind::Engine);
    assert_eq!(
        diag.message,
        "ZGIB contents do not match the integrity digest"
    );
    assert_eq!(strict.evaluate_script("typeof ran").unwrap(), "undefined");

    let mut advisory = runtime();
    let provider = Rc::new(Provider {
        payloads: HashMap::from([(
            NAME,
            Payload::CachedSource {
                source: new.into(),
                cache: Some(mismatch),
            },
        )]),
        ..Provider::default()
    });
    advisory.set_module_provider(provider.clone());
    advisory.load_module("root", root).unwrap();
    assert_eq!(export(&mut advisory, "value"), "new");
    assert_eq!(advisory.evaluate_script("ran").unwrap(), "new");
    let repaired = provider.written.borrow();
    let mut fresh = runtime();
    fresh.load_bytecode_module(&repaired[NAME]).unwrap();
    assert_eq!(export(&mut fresh, "value"), "new");
}

#[test]
fn verified_and_directory_producers_link_without_running_bodies() {
    let text = "import {value} from './dep.mjs'; export function read() { return value + 1; }";
    let provider = Rc::new(Provider {
        payloads: HashMap::from([
            ("root.mjs", source(text)),
            ("dep.mjs", source("export const value = 41;")),
        ]),
        ..Provider::default()
    });
    let bytecode = compile_verified_module_bytecode("root.mjs", provider.clone()).unwrap();
    let mut rt = runtime();
    rt.set_module_provider(provider);
    rt.load_bytecode_module(&bytecode).unwrap();
    assert_eq!(call(&mut rt, "read").unwrap(), "42");

    let dir = std::env::temp_dir().join(format!("zgui-ibex-compile-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let result = std::panic::catch_unwind(|| {
        std::fs::write(
            dir.join("dep.mjs"),
            "throw Error('not evaluated during build'); export const value = 41;",
        )
        .unwrap();
        let bytes = compile_module_bytecode_in_dir("root.mjs", text, Some(&dir)).unwrap();
        assert_eq!(bytecode_origin(&bytes), Ok("root.mjs"));
        let bad = compile_module_bytecode_in_dir("root.mjs", "import '../outside.mjs'", Some(&dir))
            .unwrap_err();
        assert!(bad.message.contains("escapes compile root"));
        assert!(
            compile_module_bytecode_in_dir("root.mjs", "import './missing'", Some(&dir)).is_err()
        );
    });
    std::fs::remove_dir_all(&dir).unwrap();
    result.unwrap();
}

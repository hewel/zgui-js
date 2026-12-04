use std::{
    env::consts::{ARCH, OS},
    path::{Path, PathBuf},
    rc::Rc,
};

use v8::{
    Local, Module, Object, PinScope, ScriptOrigin,
    script_compiler::{self as sc, CompileOptions, NoCacheReason, Source},
};

use crate::{
    Diagnostic, DiagnosticKind, JsRuntime, RuntimeLimits, VerifiedModulePayload,
    VerifiedModuleProvider, ensure_v8_initialized, modules,
    v8_helpers::{JsResult, PendingException, alloc_string, throw_error},
};

/// Self-contained V8 code cache format sealed by the host's package manifest.
pub const BYTECODE_FORMAT: &str = "v8-codecache-v1";
const HEADER: usize = 28;
/// Maximum size of a complete source-inclusive ZGV8 code cache container.
pub const MAX_CODE_CACHE_CONTAINER_BYTES: usize = 96 * 1024 * 1024;
const VERSION: u32 = 1;
const CACHE_ERROR: &str = "zgui:invalid-v8-cache";

/// Fingerprint of the process's V8 code cache ABI, including engine flags and target.
pub fn engine_abi_tag() -> String {
    ensure_v8_initialized();
    let endian = if cfg!(target_endian = "little") {
        "le"
    } else {
        "be"
    };
    format!(
        "{BYTECODE_FORMAT}:{}:{:08x}:{ARCH}:{OS}:{endian}:{}:ptrcomp",
        v8::VERSION_STRING,
        sc::cached_data_version_tag(),
        usize::BITS
    )
}

#[derive(Debug)]
pub(crate) struct Container<'a> {
    pub(crate) name: &'a str,
    pub(crate) source: &'a str,
    pub(crate) cache: &'a [u8],
}

impl<'a> Container<'a> {
    pub(crate) fn decode(bytes: &'a [u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_CODE_CACHE_CONTAINER_BYTES || bytes.len() < HEADER || &bytes[..4] != b"ZGV8" {
            return Err("invalid ZGV8 header or container size");
        }
        let field = |offset| {
            u32::from_le_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("four-byte ZGV8 field"),
            )
        };
        if field(4) != VERSION || field(8) != sc::cached_data_version_tag() || field(12) != 0 {
            return Err("incompatible ZGV8 version, ABI, or flags");
        }
        let (n, s, c) = (field(16) as usize, field(20) as usize, field(24) as usize);
        if n == 0 || c == 0 || c > i32::MAX as usize {
            return Err("invalid ZGV8 field length");
        }
        let name_end = HEADER.checked_add(n).ok_or("ZGV8 length overflow")?;
        let source_end = name_end.checked_add(s).ok_or("ZGV8 length overflow")?;
        if source_end.checked_add(c) != Some(bytes.len()) {
            return Err("ZGV8 lengths do not match container size");
        }
        let name = std::str::from_utf8(&bytes[HEADER..name_end])
            .map_err(|_| "invalid ZGV8 origin UTF-8")?;
        if name.contains('\0') {
            return Err("NUL in ZGV8 origin");
        }
        let source = std::str::from_utf8(&bytes[name_end..source_end])
            .map_err(|_| "invalid ZGV8 source UTF-8")?;
        Ok(Self {
            name,
            source,
            cache: &bytes[source_end..],
        })
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, &'static str> {
        if self.name.is_empty() || self.name.contains('\0') || self.cache.is_empty() {
            return Err("invalid ZGV8 origin or empty cache");
        }
        let total = HEADER
            .checked_add(self.name.len())
            .and_then(|n| n.checked_add(self.source.len()))
            .and_then(|n| n.checked_add(self.cache.len()))
            .filter(|&n| n <= MAX_CODE_CACHE_CONTAINER_BYTES)
            .ok_or("ZGV8 container exceeds 96 MiB")?;
        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(b"ZGV8");
        for field in [
            VERSION,
            sc::cached_data_version_tag(),
            0,
            self.name.len() as u32,
            self.source.len() as u32,
            self.cache.len() as u32,
        ] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(self.name.as_bytes());
        bytes.extend_from_slice(self.source.as_bytes());
        bytes.extend_from_slice(self.cache);
        Ok(bytes)
    }
}

pub(crate) fn origin<'s>(
    s: &mut PinScope<'s, '_>,
    name: &str,
    options: Option<Local<'s, v8::Data>>,
) -> JsResult<ScriptOrigin<'s>> {
    let name = alloc_string(s, name)?;
    Ok(ScriptOrigin::new(
        s,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        true,
        options,
    ))
}

pub(crate) fn compile_source<'s>(
    s: &mut PinScope<'s, '_>,
    origin: &ScriptOrigin<'s>,
    source: &str,
    eager: bool,
) -> JsResult<Local<'s, Module>> {
    let text = alloc_string(s, source)?;
    let mut source = Source::new(text, Some(origin));
    let options = if eager {
        CompileOptions::EagerCompile
    } else {
        CompileOptions::NoCompileOptions
    };
    sc::compile_module2(s, &mut source, options, NoCacheReason::NoReason).ok_or(PendingException)
}

pub(crate) fn consume<'s>(
    s: &mut PinScope<'s, '_>,
    origin: &ScriptOrigin<'s>,
    container: &Container<'_>,
) -> JsResult<Option<Local<'s, Module>>> {
    let mut cache = sc::CachedData::new(container.cache);
    if cache.compatibility_check(s) != sc::CompatibilityCheckResult::Success {
        return Ok(None);
    }
    let text = alloc_string(s, container.source)?;
    let mut source = Source::new_with_cached_data(text, Some(origin), cache);
    v8::tc_scope!(let tc, s);
    let module = sc::compile_module2(
        tc,
        &mut source,
        CompileOptions::ConsumeCodeCache,
        NoCacheReason::NoReason,
    );
    if tc.has_terminated() {
        tc.rethrow();
        return Err(PendingException);
    }
    if source
        .get_cached_data()
        .is_none_or(|cache| cache.rejected())
    {
        // V8 can compile source as a side effect of rejection. Neither that module
        // nor any syntax exception from fallback is part of strict cache loading.
        return Ok(None);
    }
    match module {
        Some(module) => Ok(Some(module)),
        None => {
            tc.rethrow();
            Err(PendingException)
        }
    }
}

pub(crate) fn serialize(
    s: &mut PinScope<'_, '_>,
    module: Local<'_, Module>,
    name: &str,
    source: &str,
) -> JsResult<Vec<u8>> {
    let cache = module
        .get_unbound_module_script(s)
        .create_code_cache()
        .ok_or_else(|| throw_error(s, "V8 did not produce module code cache"))?;
    Container {
        name,
        source,
        cache: &cache,
    }
    .encode()
    .map_err(|msg| cache_error(s, msg))
}

pub(crate) fn cache_error(s: &mut PinScope<'_, '_>, msg: &str) -> PendingException {
    if s.is_execution_terminating() {
        return PendingException;
    }
    if let (Some(text), Some(key)) = (v8::String::new(s, msg), v8::String::new(s, CACHE_ERROR)) {
        let error = v8::Exception::error(s, text);
        if let Ok(obj) = Local::<Object>::try_from(error) {
            let key = v8::Private::for_api(s, Some(key));
            let value = v8::Boolean::new(s, true);
            obj.set_private(s, key, value.into());
        }
        s.throw_exception(error);
    }
    PendingException
}

pub(crate) fn is_cache_error(s: &mut PinScope<'_, '_>, obj: Local<'_, Object>) -> bool {
    let Some(key) = v8::String::new(s, CACHE_ERROR) else {
        return false;
    };
    let key = v8::Private::for_api(s, Some(key));
    obj.has_private(s, key).unwrap_or(false)
}

/// Compile and serialize an ESM source without executing it or reading sibling files.
pub fn compile_module_bytecode(name: &str, source: &str) -> Result<Vec<u8>, Diagnostic> {
    compile_module_bytecode_in_dir(name, source, None)
}

/// Compile an ESM source, optionally linking sibling static imports under `source_dir`.
pub fn compile_module_bytecode_in_dir(
    name: &str,
    source: &str,
    source_dir: Option<&Path>,
) -> Result<Vec<u8>, Diagnostic> {
    ensure_v8_initialized();
    let mut runtime = JsRuntime::new(RuntimeLimits::extended())?;
    if let Some(dir) = source_dir {
        let dir = dir.canonicalize().map_err(|err| {
            Diagnostic::new(
                DiagnosticKind::Io,
                "bytecode compile",
                format!("{}: {err}", dir.display()),
            )
        })?;
        runtime.set_module_provider(Rc::new(Directory(dir)));
    }
    runtime.compile_cache(name, source, source_dir.is_some())
}

/// Compile verified source and link its static graph without evaluating module bodies.
pub fn compile_verified_module_bytecode(
    canonical_name: &str,
    provider: Rc<dyn VerifiedModuleProvider>,
) -> Result<Vec<u8>, Diagnostic> {
    ensure_v8_initialized();
    let source = match provider.load(canonical_name) {
        Ok(
            VerifiedModulePayload::Source(source)
            | VerifiedModulePayload::CachedSource { source, .. },
        ) => source,
        Ok(VerifiedModulePayload::Bytecode(_)) => {
            return Err(Diagnostic::new(
                DiagnosticKind::Engine,
                "bytecode compile",
                "expected verified source, not precompiled bytecode",
            ));
        }
        Err(message) => {
            return Err(Diagnostic::new(
                DiagnosticKind::Exception,
                "bytecode compile",
                message,
            ));
        }
    };
    let mut runtime = JsRuntime::new(RuntimeLimits::extended())?;
    runtime.set_module_provider(provider);
    runtime.compile_cache(canonical_name, &source, true)
}

pub(crate) fn compile<'s>(
    s: &mut PinScope<'s, '_>,
    name: &str,
    source: &str,
    link: bool,
) -> JsResult<Vec<u8>> {
    let origin = origin(s, name, None)?;
    let module = compile_source(s, &origin, source, true)?;
    let bytes = serialize(s, module, name, source)?;
    if link {
        modules::link_for_compile(s, name, module)?;
    }
    Ok(bytes)
}

struct Directory(PathBuf);

impl VerifiedModuleProvider for Directory {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        let mut parts = referrer
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        for part in specifier.split('/') {
            match part {
                "" | "." => {}
                ".." if parts.pop().is_none() => {
                    return Err(format!(
                        "module specifier escapes compile root: {specifier}"
                    ));
                }
                ".." => {}
                part => parts.push(part),
            }
        }
        Ok(parts.join("/"))
    }

    fn load(&self, name: &str) -> Result<VerifiedModulePayload, String> {
        let path = self
            .0
            .join(name)
            .canonicalize()
            .map_err(|err| format!("cannot resolve sibling chunk {name}: {err}"))?;
        if !path.starts_with(&self.0) || !path.is_file() {
            return Err(format!(
                "sibling chunk outside compile root or not a file: {name}"
            ));
        }
        std::fs::read_to_string(path)
            .map(VerifiedModulePayload::Source)
            .map_err(|err| format!("cannot read sibling chunk {name}: {err}"))
    }
}

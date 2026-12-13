use std::{
    env::consts::{ARCH, OS},
    path::{Path, PathBuf},
    rc::Rc,
    sync::LazyLock,
};

use ibex_bc::verify::CheckedModule;
use ibex_compile::{
    CompileLimits, CompileOptions, CompiledHostModule, HostExport, HostModuleMetadata,
};
use sha2::{Digest, Sha256};

use crate::{
    Diagnostic, DiagnosticKind, JsRuntime, RuntimeLimits, VerifiedModulePayload,
    VerifiedModuleProvider,
    helpers::{JsResult, PendingException, alloc_string, set_prop, throw_error},
    js::{self, Local, Object, Scope},
    modules::{self, ModuleObject},
};

/// Source-inclusive Ibex bytecode format sealed by the host's package manifest.
pub const BYTECODE_FORMAT: &str = "ibex-ibc-v1";
/// Maximum size of a complete source-inclusive `.ibc` container.
pub const MAX_CODE_CACHE_CONTAINER_BYTES: usize = 96 * 1024 * 1024;
const MAGIC: &[u8; 4] = b"ZGIB";
const HEADER: usize = 28;
const DIGEST_BYTES: usize = 32;
const VERSION: u32 = 1;
const HOST_ESM_ABI: &str = "esm1";
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
// Bundled ESM gets four times Ibex's standalone source and function budgets.
// Keep a finite bound below the 16-bit function ID space.
const MAX_MODULE_FUNCTIONS: usize = 32_768;

/// Bytecode compatibility tag for the patched Ibex engine, host ESM protocol, and target.
pub fn engine_abi_tag() -> String {
    ABI.clone()
}

static ABI: LazyLock<String> = LazyLock::new(|| {
    let revision = crate::engine_version();
    let patch_fingerprint = env!("ZGUI_IBEX_ABI_FINGERPRINT");
    let endian = if cfg!(target_endian = "little") {
        "le"
    } else {
        "be"
    };
    format!(
        "{BYTECODE_FORMAT}:{revision}:{patch_fingerprint}:{HOST_ESM_ABI}:{ARCH}:{OS}:{endian}:{}",
        usize::BITS
    )
});
static ABI_FINGERPRINT: LazyLock<[u8; DIGEST_BYTES]> =
    LazyLock::new(|| Sha256::digest(ABI.as_bytes()).into());

fn digest(bytes: &[u8]) -> [u8; DIGEST_BYTES] {
    let mut hash = Sha256::new();
    hash.update(*ABI_FINGERPRINT);
    hash.update(bytes);
    hash.finalize().into()
}

#[derive(Debug)]
pub(crate) struct Container<'a> {
    pub(crate) name: &'a str,
    pub(crate) source: &'a str,
    metadata: &'a [u8],
    bytecode: &'a [u8],
}

pub(crate) enum ConsumeError {
    Invalid(&'static str),
    Interrupted,
}

impl From<ibex_bc::VerifyError> for ConsumeError {
    fn from(_: ibex_bc::VerifyError) -> Self {
        Self::Invalid("Ibex rejected packaged module bytecode")
    }
}

impl<'a> Container<'a> {
    pub(crate) fn decode(bytes: &'a [u8]) -> Result<Self, &'static str> {
        if !(HEADER + DIGEST_BYTES..=MAX_CODE_CACHE_CONTAINER_BYTES).contains(&bytes.len())
            || &bytes[..4] != MAGIC
        {
            return Err("invalid ZGIB header or container size");
        }
        let field = |offset| {
            u32::from_le_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("four-byte ZGIB field"),
            )
        };
        if field(4) != VERSION || bytes[8..12] != ABI_FINGERPRINT[..4] || field(12) != 0 {
            return Err("incompatible ZGIB version, ABI, or flags");
        }
        let (name_len, source_len, payload_len) =
            (field(16) as usize, field(20) as usize, field(24) as usize);
        let name_end = HEADER.checked_add(name_len).ok_or("ZGIB length overflow")?;
        let source_end = name_end
            .checked_add(source_len)
            .ok_or("ZGIB length overflow")?;
        let digest_start = bytes.len() - DIGEST_BYTES;
        if source_end.checked_add(payload_len) != Some(digest_start) || payload_len < 5 {
            return Err("ZGIB lengths do not match container size");
        }
        let name = std::str::from_utf8(&bytes[HEADER..name_end])
            .map_err(|_| "invalid ZGIB origin UTF-8")?;
        validate_origin(name)?;
        let source = std::str::from_utf8(&bytes[name_end..source_end])
            .map_err(|_| "invalid ZGIB source UTF-8")?;
        if source_len > MAX_SOURCE_BYTES {
            return Err("ZGIB source exceeds 16 MiB");
        }
        let metadata_len = field(source_end) as usize;
        let metadata_start = source_end + 4;
        let metadata_end = metadata_start
            .checked_add(metadata_len)
            .filter(|&end| end < digest_start)
            .ok_or("invalid ZGIB module metadata length")?;
        if digest(&bytes[..digest_start]) != bytes[digest_start..] {
            return Err("ZGIB contents do not match the integrity digest");
        }
        Ok(Self {
            name,
            source,
            metadata: &bytes[metadata_start..metadata_end],
            bytecode: &bytes[metadata_end..digest_start],
        })
    }

    fn parse(&self) -> Result<(HostModuleMetadata, CheckedModule<'a>), &'static str> {
        let metadata: HostModuleMetadata =
            serde_json::from_slice(self.metadata).map_err(|_| "invalid ZGIB module metadata")?;
        let count = metadata.requests.len();
        let mut getters = 0;
        if metadata.imports.iter().any(|&(i, _)| i >= count)
            || metadata.stars.iter().any(|&i| i >= count)
            || !metadata
                .exports
                .is_sorted_by(|a, b| a.name().encode_utf16().lt(b.name().encode_utf16()))
            || metadata.exports.iter().any(|export| match export {
                HostExport::Local { getter, .. } => {
                    getters += 1;
                    *getter != getters - 1
                }
                HostExport::Indirect { dependency, .. }
                | HostExport::Namespace { dependency, .. } => *dependency >= count,
            })
        {
            return Err("invalid ZGIB module metadata");
        }
        let module =
            CheckedModule::parse(self.bytecode).map_err(|_| "invalid Ibex bytecode header")?;
        let view = module.view();
        let entry = view.header.entry_func;
        if view
            .function_meta(entry)
            .is_none_or(|m| m.num_params != 1 || m.num_upvalues != 0)
            || view.debug_func_source_file(entry).as_deref() != Some(self.name)
        {
            return Err("invalid Ibex module factory or logical origin");
        }
        Ok((metadata, module))
    }

    pub(crate) fn consume(
        &self,
        s: &mut Scope<'_, '_>,
    ) -> Result<CompiledHostModule, ConsumeError> {
        let (metadata, module) = self.parse().map_err(ConsumeError::Invalid)?;
        let mut checkpoint =
            || js::compilation_checkpoint(s.vm).map_err(|_| ConsumeError::Interrupted);
        let result = module.verify(&mut checkpoint);
        checkpoint()?;
        let bytecode = result?;
        Ok(CompiledHostModule { metadata, bytecode })
    }
}

fn validate_origin(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.contains('\0') {
        return Err("invalid ZGIB logical origin");
    }
    Ok(())
}

/// Read the logical origin from an intact, ABI-compatible `.ibc` container.
///
/// # Errors
/// Returns an error if the container envelope, origin or integrity digest is invalid.
pub fn bytecode_origin(bytes: &[u8]) -> Result<&str, &'static str> {
    Container::decode(bytes).map(|c| c.name)
}

pub(crate) fn serialize(
    module: &CompiledHostModule,
    name: &str,
    source: &str,
) -> Result<Vec<u8>, &'static str> {
    validate_origin(name)?;
    let metadata = serde_json::to_vec(&module.metadata)
        .map_err(|_| "cannot serialize ZGIB module metadata")?;
    let bytecode = module.bytecode.as_bytes();
    let payload_len = 4usize
        .checked_add(metadata.len())
        .and_then(|n| n.checked_add(bytecode.len()))
        .ok_or("ZGIB length overflow")?;
    let total = (HEADER + DIGEST_BYTES)
        .checked_add(name.len())
        .and_then(|n| n.checked_add(source.len()))
        .and_then(|n| n.checked_add(payload_len))
        .filter(|&n| n <= MAX_CODE_CACHE_CONTAINER_BYTES)
        .ok_or("ZGIB container exceeds 96 MiB")?;
    let mut bytes = Vec::with_capacity(total);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(&ABI_FINGERPRINT[..4]);
    for field in [
        0,
        name.len() as u32,
        source.len() as u32,
        payload_len as u32,
    ] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(source.as_bytes());
    bytes.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&metadata);
    bytes.extend_from_slice(bytecode);
    let sum = digest(&bytes);
    bytes.extend_from_slice(&sum);
    Ok(bytes)
}

pub(crate) fn compile_source(
    s: &mut Scope<'_, '_>,
    name: &str,
    source: &str,
) -> JsResult<CompiledHostModule> {
    js::compilation_checkpoint(s.vm)?;
    validate_origin(name).map_err(|msg| throw_error(s, msg))?;
    let options = CompileOptions {
        filename: name.into(),
        cancel: s
            .vm
            .interrupt_handle()
            .and_then(|handle| handle.cancel_flag()),
        limits: CompileLimits {
            max_source_bytes: MAX_SOURCE_BYTES,
            max_functions: MAX_MODULE_FUNCTIONS,
            ..CompileLimits::default()
        },
        ..CompileOptions::default()
    };
    let result = ibex_compile::compile_host_module(source, &options);
    js::compilation_checkpoint(s.vm)?;
    result.map_err(|err| {
        let location = err.diagnostics.first();
        let message = location.map_or(err.message.as_str(), |d| &d.message);
        // Ibex reports this analysis limit as an untyped compiler diagnostic.
        let guidance;
        let message = if message.starts_with("module defines ")
            && message.contains(" functions, exceeding max_functions limit (")
        {
            guidance = format!(
                "{name} exceeds the limit of 32,768 compiled functions per module. \
                 This includes closures, JSX-generated functions and generators; \
                 split the bundle into lazy chunks with dynamic import()."
            );
            guidance.as_str()
        } else {
            message
        };
        let raw = s.vm.make_syntax_error(message);
        let value = s.local(raw);
        if let (Some(d), Ok(object)) = (location, Local::<Object>::try_from(value)) {
            let mut stack = format!("SyntaxError: {message}");
            let frame = format!("\n    at {}:{}:{}", d.file, d.line, d.col);
            if stack.len().saturating_add(frame.len()) <= s.state.limits.max_diagnostic_bytes {
                stack.push_str(&frame);
            }
            let Ok(stack) = alloc_string(s, &stack) else {
                return PendingException;
            };
            if let Err(err) = set_prop(s, object, "stack", stack.into()) {
                return err;
            }
        }
        s.throw_exception(value);
        PendingException
    })
}

pub(crate) fn cache_error(s: &mut Scope<'_, '_>, msg: &str) -> PendingException {
    if s.is_execution_terminating() {
        return PendingException;
    }
    if let Ok(text) = alloc_string(s, msg) {
        let value = js::Exception::error(s, text);
        if ModuleObject::BytecodeError.mark(s, value).is_ok() {
            s.throw_exception(value);
        }
    }
    PendingException
}

pub(crate) fn is_cache_error(s: &mut Scope<'_, '_>, obj: Local<'_, Object>) -> bool {
    ModuleObject::BytecodeError.contains(s, obj.raw(s))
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

pub(crate) fn compile(
    s: &mut Scope<'_, '_>,
    name: &str,
    source: &str,
    link: bool,
) -> JsResult<Vec<u8>> {
    let module = compile_source(s, name, source)?;
    let bytes = serialize(&module, name, source).map_err(|msg| cache_error(s, msg))?;
    if link {
        modules::link_for_compile(s, name, module)?;
    }
    Ok(bytes)
}

struct Directory(PathBuf);

impl VerifiedModuleProvider for Directory {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        if specifier.starts_with('/') {
            return Err(format!(
                "module specifier escapes compile root: {specifier}"
            ));
        }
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

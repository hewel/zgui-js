//! Independent ESM compilation for hosts that own resolution, linkage and evaluation.

use std::collections::HashMap;

use ibex_bc::{ModuleBuilder, VerifyCache, verify_function_cached, verify_module_header};
use oxc_allocator::Allocator;
use oxc_ast::ast::Statement;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};

use crate::{
    CancelPoint, CompileError, CompileOptions, Result,
    debug_info::LineIndex,
    limits,
    lower::Lower,
    pool::Pools,
    resolver::{ModuleFormat, Node, has_top_level_await},
    resolver_graph::{analyze_node_meta, build_node_plan},
    scope::{Analysis, ImportTarget, ModuleExport},
};

/// An explicit export to resolve when the host links the module graph.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum HostExport {
    Local {
        name: String,
        binding: String,
        getter: usize,
    },
    Indirect {
        name: String,
        dependency: usize,
        target: String,
    },
    Namespace {
        name: String,
        dependency: usize,
    },
}

impl HostExport {
    pub fn name(&self) -> &str {
        match self {
            Self::Local { name, .. }
            | Self::Indirect { name, .. }
            | Self::Namespace { name, .. } => name,
        }
    }
}

/// A module's external link requirements. Request indices are zero-based.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostModuleMetadata {
    pub requests: Vec<String>,
    pub imports: Vec<(usize, String)>,
    pub exports: Vec<HostExport>,
    pub stars: Vec<usize>,
    pub has_top_level_await: bool,
}

/// Portable bytecode and the information the host needs to link its graph.
#[derive(Debug)]
pub struct CompiledHostModule {
    pub metadata: HostModuleMetadata,
    pub bytecode: Vec<u8>,
}

/// Compile a single strict ESM unit. No resolver is consulted and no dependency runs.
///
/// The entry takes a private array: `[getters, ...dependencies, importMeta, import]`.
/// It fills `getters` with local live-binding getters, instantiates hoisted declarations,
/// and returns the resumable driver. The host starts that driver only after linkage.
pub fn compile_host_module(source: &str, opts: &CompileOptions) -> Result<CompiledHostModule> {
    opts.check_cancelled(CancelPoint::Entry)?;
    limits::check_source_limits_with_offset(source, &opts.filename, &opts.limits, 0, None)?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::default().with_module(true)).parse();
    let diagnostic = |code, errors: &[oxc_diagnostics::OxcDiagnostic]| {
        let diagnostics = limits::oxc_diagnostics_to_structured_with_offset(
            source,
            &opts.filename,
            code,
            errors,
            0,
            None,
        );
        let message = diagnostics
            .first()
            .map_or_else(|| "invalid module".into(), |d| d.message.clone());
        CompileError::with_diagnostics(message, diagnostics)
    };
    if !parsed.diagnostics.is_empty() {
        return Err(diagnostic("E_SYNTAX", &parsed.diagnostics));
    }
    let program = parsed.program;
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_check_syntax_error(true)
        .build(&program);
    if !built.diagnostics.is_empty() {
        return Err(diagnostic("E_SEMANTIC", &built.diagnostics));
    }
    limits::check_semantic_ast_depth_with_offset(
        source,
        &opts.filename,
        &built.semantic,
        &opts.limits,
        0,
        None,
    )?;

    let mut requests = Vec::new();
    let mut dependencies = HashMap::new();
    let mut stars = Vec::new();
    for stmt in &program.body {
        let (literal, attributes, star) = match stmt {
            Statement::ImportDeclaration(d) if d.phase.is_none() => {
                (&d.source, &d.with_clause, false)
            }
            Statement::ImportDeclaration(_) => {
                return Err(CompileError::new("unsupported static import phase"));
            }
            Statement::ExportFromDeclaration(d) => (&d.source, &d.with_clause, false),
            Statement::ExportAllDeclaration(d) => (&d.source, &d.with_clause, d.exported.is_none()),
            _ => continue,
        };
        if attributes
            .as_ref()
            .is_some_and(|attrs| !attrs.with_entries.is_empty())
        {
            return Err(CompileError::new("unsupported static import attributes"));
        }
        let name = literal
            .value
            .as_str()
            .ok_or_else(|| CompileError::new("module specifier must be Unicode"))?;
        let id = *dependencies.entry(name.to_owned()).or_insert_with(|| {
            requests.push(name.to_owned());
            requests.len()
        });
        if star {
            stars.push(id - 1);
        }
    }

    let count = requests.len() + 1;
    let mut node = Node {
        id: opts.filename.clone(),
        package_id: String::new(),
        format: ModuleFormat::Esm,
        side_effects: true,
        source,
        program: Some(&program),
        semantic: Some(built.semantic),
        dependencies,
        static_dep_order: Vec::new(),
        dynamic_imports: HashMap::new(),
        cjs_requires: HashMap::new(),
        jsx_runtime_mod: None,
        injected_globals: HashMap::new(),
        has_own_tla: false,
        cap_binding: None,
    };
    // Catch malformed export declarations locally; dependency checks belong to the host linker.
    analyze_node_meta(&node, 0)?;
    let mut plan = build_node_plan(
        &node,
        0,
        count,
        &[],
        &vec![ModuleFormat::Esm; count],
        &[],
        &[true],
        &HashMap::new(),
    )?;
    let semantic = node.semantic.take().expect("host module was parsed above");
    let has_top_level_await = has_top_level_await(&semantic);
    let mut imports = plan
        .imports
        .values()
        .filter_map(|target| match target {
            ImportTarget::Named {
                dep_mod,
                remote_name,
            } => Some((*dep_mod - 1, remote_name.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    imports.sort_unstable();
    imports.dedup();
    let mut exports = Vec::with_capacity(plan.exports.len());
    let mut getter = 0;
    plan.exports.retain(|export| {
        let entry = match export {
            ModuleExport::Local {
                exported_name,
                symbol,
            } => HostExport::Local {
                name: exported_name.clone(),
                binding: semantic.scoping().symbol_name(*symbol).to_string(),
                getter,
            },
            ModuleExport::DefaultExpr => HostExport::Local {
                name: "default".into(),
                binding: "\0default".into(),
                getter,
            },
            ModuleExport::Indirect {
                exported_name,
                dep_mod,
                remote_name,
            } => HostExport::Indirect {
                name: exported_name.clone(),
                dependency: *dep_mod - 1,
                target: remote_name.clone(),
            },
            ModuleExport::Namespace {
                exported_name,
                dep_mod,
            } => HostExport::Namespace {
                name: exported_name.clone(),
                dependency: *dep_mod - 1,
            },
            _ => unreachable!("host module source is ESM"),
        };
        let is_local = matches!(entry, HostExport::Local { .. });
        getter += usize::from(is_local);
        exports.push(entry);
        is_local
    });
    let analysis = Analysis::new_with_module(&program, semantic, Some(plan), String::new())?;
    limits::check_function_count(&opts.filename, analysis.functions.len(), &opts.limits)?;
    let mut module = ModuleBuilder::new();
    let mut pools = Pools::default();
    let mut atoms = analysis.atom_names().collect::<Vec<_>>();
    atoms.sort_unstable();
    atoms.dedup();
    for name in atoms {
        if module.intern_string(&name) > u16::MAX as u32 {
            return Err(CompileError::new(
                "more than 65536 identifier/property atoms",
            ));
        }
    }
    let file = module.set_source_file(&opts.filename);
    let line_index = LineIndex::new(source);
    for (id, &unit) in analysis.functions.iter().enumerate() {
        opts.check_cancelled(CancelPoint::Lower)?;
        let (function, lines) = Lower::new(&mut module, &mut pools, &analysis, id as u16)?
            .compile(unit, &line_index)?;
        let id = module.add_function(function);
        module.set_func_source_file_id(id, file);
        if !lines.is_empty() {
            module.set_func_line_table(id, lines);
        }
    }
    module.set_entry(0);
    module.optimize_layout();
    let bytecode = module.finish();
    let view = verify_module_header(&bytecode).map_err(|err| CompileError::new(err.to_string()))?;
    let mut verify = VerifyCache::new(view.header.num_functions as usize);
    for id in 0..view.header.num_functions {
        opts.check_cancelled(CancelPoint::Verify)?;
        verify_function_cached(&view, id, &mut verify)
            .map_err(|err| CompileError::new(err.to_string()))?;
    }
    Ok(CompiledHostModule {
        metadata: HostModuleMetadata {
            requests,
            imports,
            exports,
            stars,
            has_top_level_await,
        },
        bytecode,
    })
}

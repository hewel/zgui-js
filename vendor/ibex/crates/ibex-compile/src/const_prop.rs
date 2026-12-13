//! TDZ-sound compile-time propagation of immutable primitive `const` literals.
//!
//! @ref LLP 0001#35-typescript-frontend-and-aot-compiler-ibex-compile — TDZ-sound primitive const literal propagation
//!
//! Eliminates upvalue captures (`GetUpval`/`SetClosureUpval`), cell allocations, and
//! frame register slots for local and module `const` bindings initialized with pure
//! primitive literals (`number`, `boolean`, `null`, `undefined`, short `string`) when
//! static analysis proves no read or capturing closure can execute before the
//! declarator completes.
//!
//! Exported module bindings (`export const X = 1`) keep their cell and TDZ check for
//! `Unit::ModuleExportGetter` so external/circular importers observe exact ES2024 live
//! binding and TDZ semantics, while TDZ-safe internal reads emit the literal directly
//! without capturing `X` as an upvalue.

use std::{cmp::Reverse, collections::BinaryHeap};

use ibex_bc::{LiteralConst, Opcode};
use oxc_ast::{AstKind, ast::*};
use oxc_semantic::{AstNodes, ScopeId, SymbolId};
use oxc_span::{GetSpan, Span};

use crate::{
    Result,
    lower::Lower,
    opt,
    pool::{FxHashMap, FxHashSet},
    scope::{Analysis, ModuleExport, Unit},
};

/// Maximum UTF-8/WTF-8 byte length of a string literal eligible for constant propagation.
pub(crate) const MAX_CONST_STR_BYTES: usize = 128;

/// A pure primitive value known at compile time for an immutable `const` binding.
#[derive(Clone)]
pub(crate) enum ConstPrim<'a> {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Str(&'a [u8]),
}

impl<'a> ConstPrim<'a> {
    fn is_truthy(&self) -> bool {
        match *self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => b,
            Self::Number(n) => n != 0.0 && !n.is_nan(),
            Self::Str(s) => !s.is_empty(),
        }
    }

    fn typeof_bytes(&self) -> &'static [u8] {
        match self {
            Self::Undefined => b"undefined",
            Self::Null => b"object",
            Self::Bool(_) => b"boolean",
            Self::Number(_) => b"number",
            Self::Str(_) => b"string",
        }
    }
}

struct ConstCandidate<'a> {
    symbol: SymbolId,
    init: &'a Expression<'a>,
    decl_end: u32,
    owner_fn: u16,
    block_span: Span,
    prefix_pure: bool,
}

/// Pre-sorted interval index over class field initializers so span ownership lookups
/// run in `O(log C)` (and `O(1)` when no classes have field initializers) instead of
/// rescanning every class in the module on each reference.
struct FieldSpanIndex {
    /// `(init_span.start, init_span.end, field_fn_id)` sorted by `(start, end)`.
    spans: Vec<(u32, u32, u16)>,
    prefix_max_end: Vec<u32>,
    unit_spans: Vec<Option<Span>>,
}

impl FieldSpanIndex {
    fn new(analysis: &Analysis<'_>) -> Self {
        let mut spans = Vec::new();
        for info in &analysis.classes {
            for (elem_idx, element) in info.class.body.body.iter().enumerate() {
                let ClassElement::PropertyDefinition(p) = element else {
                    continue;
                };
                let Some(init) = &p.value else { continue };
                let field_fn = if p.r#static {
                    info.static_field_fns.get(&elem_idx).copied()
                } else {
                    info.init_fn
                };
                if let Some(fn_id) = field_fn {
                    let s = init.span();
                    spans.push((s.start, s.end, fn_id));
                }
            }
        }
        spans.sort_unstable_by_key(|&(start, end, _)| (start, end));
        let mut prefix_max_end = Vec::with_capacity(spans.len());
        let mut max_end = 0u32;
        for &(_, end, _) in &spans {
            max_end = max_end.max(end);
            prefix_max_end.push(max_end);
        }
        let unit_spans = analysis
            .functions
            .iter()
            .map(|&unit| match unit {
                Unit::Function(f) => Some(f.span),
                Unit::Arrow(f) => Some(f.span),
                Unit::ClassStaticBlock(ci, ei) => analysis.classes.get(ci as usize).and_then(|c| {
                    c.class
                        .body
                        .body
                        .iter()
                        .filter_map(|e| match e {
                            ClassElement::StaticBlock(b) => Some(b.span),
                            _ => None,
                        })
                        .nth(ei as usize)
                }),
                _ => None,
            })
            .collect();
        Self {
            spans,
            prefix_max_end,
            unit_spans,
        }
    }

    #[inline]
    fn effective_owner(&self, analysis: &Analysis<'_>, scope: ScopeId, span: Span) -> u16 {
        let base_owner = analysis.owner(scope);
        if self.spans.is_empty() {
            return base_owner;
        }
        let hi = self.spans.partition_point(|&(start, _, _)| start <= span.start);
        let base_fn_span = self.unit_spans[base_owner as usize];
        let mut best: Option<(u32, u16)> = None;
        let mut i = hi;
        while i > 0 {
            i -= 1;
            if self.prefix_max_end[i] < span.end {
                break;
            }
            let (s, e, fn_id) = self.spans[i];
            if e < span.end {
                continue;
            }
            if let Some(fs) = base_fn_span
                && s <= fs.start
                && fs.end <= e
            {
                continue;
            }
            let len = e - s;
            if best.is_none_or(|(b_len, _)| len < b_len) {
                best = Some((len, fn_id));
            }
        }
        best.map_or(base_owner, |(_, fn_id)| fn_id)
    }

    fn build_parent_map(&self, analysis: &Analysis<'_>) -> Vec<Option<u16>> {
        (0..analysis.functions.len())
            .map(|id| match analysis.functions[id] {
                Unit::Function(f) => {
                    let parent_scope = analysis.scoping.scope_parent_id(f.scope_id.get()?)?;
                    Some(self.effective_owner(analysis, parent_scope, f.span))
                }
                Unit::Arrow(f) => {
                    let parent_scope = analysis.scoping.scope_parent_id(f.scope_id.get()?)?;
                    Some(self.effective_owner(analysis, parent_scope, f.span))
                }
                _ => analysis.effective_parent_function(id as u16),
            })
            .collect()
    }
}

fn direct_child_unit(parent_fn: &[Option<u16>], mut cur: u16, ancestor: u16) -> Option<u16> {
    let mut steps = 0usize;
    while steps < parent_fn.len() {
        let parent = parent_fn[cur as usize]?;
        if parent == ancestor {
            return Some(cur);
        }
        cur = parent;
        steps += 1;
    }
    None
}

impl<'a> Analysis<'a> {
    /// Returns `true` when `symbol` is a propagated primitive `const` that is not a
    /// `ModuleExport::Local` binding, so its local register, cell, TDZ flag, and
    /// initializer store can be completely elided.
    #[inline]
    pub(crate) fn is_elided_const(&self, symbol: SymbolId) -> bool {
        self.const_literals.contains_key(&symbol) && !self.exported_local_syms.contains(&symbol)
    }

    /// Analyze all `const` bindings, populate `const_literals` for TDZ-safe pure
    /// primitive constants, and strip them from `captured`, `upvalues`, and `tdz`
    /// (preserving `ModuleExportGetter` cells for `export const`).
    pub(crate) fn propagate_const_literals(&mut self, nodes: &AstNodes<'a>) {
        // Record locally exported symbols once for fast lookup during lowering & spilling.
        for (exp, _) in &self.module_exports {
            if let ModuleExport::Local { symbol, .. } = exp {
                self.exported_local_syms.insert(*symbol);
            }
        }

        // Track scopes tainted by `with` or `eval` (direct call or unresolved `eval` ref).
        // If a `with` statement exists anywhere in the file, bail out conservatively.
        let mut tainted_scopes = FxHashSet::<ScopeId>::default();
        let mut declarations = FxHashMap::<SymbolId, usize>::default();
        for node in nodes.iter() {
            match node.kind() {
                AstKind::WithStatement(_) => return,
                AstKind::IdentifierReference(id) if id.name == "eval" => {
                    let is_direct_call = matches!(
                        nodes.parent_kind(node.id()),
                        AstKind::CallExpression(c) if c.callee.span() == id.span
                    );
                    if is_direct_call || self.symbol(id).is_none() {
                        for anc in self.scoping.scope_ancestors(node.scope_id()) {
                            tainted_scopes.insert(anc);
                        }
                    }
                }
                AstKind::BindingIdentifier(id) => {
                    if let Some(sym) = id.symbol_id.get() {
                        *declarations.entry(sym).or_default() += 1;
                    }
                }
                _ => {}
            }
        }

        let field_idx = FieldSpanIndex::new(self);

        // Collect all eligible `const` candidates in Program, FunctionBody, and BlockStatement.
        let mut candidates = Vec::<ConstCandidate<'a>>::new();
        for node in nodes.iter() {
            let (owner_fn, block_scope, owner_fn_scope, block_span, stmts, is_program, is_fn_body) =
                match node.kind() {
                    AstKind::Program(prog) => {
                        let root = self.scoping.root_scope_id();
                        (0, root, root, prog.span, prog.body.as_slice(), true, false)
                    }
                    AstKind::FunctionBody(body) => {
                        let parent = nodes.parent_node(node.id());
                        let fn_scope = match parent.kind() {
                            AstKind::Function(f) => f.scope_id.get(),
                            AstKind::ArrowFunctionExpression(a) => a.scope_id.get(),
                            _ => None,
                        };
                        let Some(fs) = fn_scope else { continue };
                        let Some(&fid) = self.function_ids.get(&fs) else {
                            continue;
                        };
                        (
                            fid,
                            node.scope_id(),
                            fs,
                            body.span,
                            body.statements.as_slice(),
                            false,
                            true,
                        )
                    }
                    AstKind::BlockStatement(blk) => {
                        let Some(bscope) = blk.scope_id.get() else {
                            continue;
                        };
                        let owner_fn = field_idx.effective_owner(self, bscope, blk.span);
                        let owner_fn_scope = unit_scope_id(self, owner_fn).unwrap_or(bscope);
                        (
                            owner_fn,
                            bscope,
                            owner_fn_scope,
                            blk.span,
                            blk.body.as_slice(),
                            false,
                            false,
                        )
                    }
                    _ => continue,
                };
            if tainted_scopes.contains(&block_scope) || tainted_scopes.contains(&owner_fn_scope) {
                continue;
            }
            self.collect_block_candidates(
                owner_fn,
                block_scope,
                owner_fn_scope,
                block_span,
                stmts,
                is_program,
                is_fn_body,
                &declarations,
                &tainted_scopes,
                &mut candidates,
            );
        }

        if candidates.is_empty() {
            return;
        }

        // Precompute parent units and hoisted FunctionDeclaration earliest-reach positions
        // once per module in O((V + E) log V) so every candidate check is O(refs).
        let parent_fn = field_idx.build_parent_map(self);
        let earliest_reach =
            self.compute_hoisted_earliest_reach(nodes, &declarations, &field_idx, &parent_fn);

        // Filter candidates by structural TDZ safety (independent of initializer value).
        let tdz_safe_candidates: Vec<ConstCandidate<'a>> = candidates
            .into_iter()
            .filter(|cand| {
                self.is_candidate_tdz_safe(cand, nodes, &field_idx, &parent_fn, &earliest_reach)
            })
            .collect();
        if tdz_safe_candidates.is_empty() {
            return;
        }

        // Fixed-point evaluation of pure primitive initializers (source order typically
        // resolves chains like `const A = 1; const B = A | 2;` in one pass).
        let mut resolved = FxHashMap::<SymbolId, ConstPrim<'a>>::default();
        loop {
            let mut changed = false;
            for cand in &tdz_safe_candidates {
                if resolved.contains_key(&cand.symbol) {
                    continue;
                }
                if let Some(prim) = eval_const_prim(cand.init, self, &resolved) {
                    resolved.insert(cand.symbol, prim);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        // Propagate captured `const`s (eliminating upvalues/cells/TDZ) and uncaptured
        // `const`s with <= 1 reference (eliminating dead local slots without adding
        // repeated immediate loads inside hot loops).
        resolved.retain(|sym, _| {
            self.captured.contains(sym)
                || self.all_refs.get(sym).is_none_or(|refs| refs.len() <= 1)
        });
        if resolved.is_empty() {
            return;
        }

        // Commit propagated constants and strip unnecessary captures, upvalues, and TDZ flags.
        self.const_literals = resolved;
        let elided: FxHashSet<SymbolId> = self
            .const_literals
            .keys()
            .copied()
            .filter(|s| !self.exported_local_syms.contains(s))
            .collect();
        let exported_propagated: FxHashSet<SymbolId> = self
            .const_literals
            .keys()
            .copied()
            .filter(|s| self.exported_local_syms.contains(s))
            .collect();

        for &sym in &elided {
            self.captured.remove(&sym);
            self.tdz.remove(&sym);
            self.tdz_init_done.remove(&sym);
        }
        for (fid, uvs) in self.upvalues.iter_mut().enumerate() {
            let is_export_getter = matches!(self.functions[fid], Unit::ModuleExportGetter(_));
            uvs.retain(|sym| {
                if elided.contains(sym) {
                    return false;
                }
                if exported_propagated.contains(sym) && !is_export_getter {
                    return false;
                }
                true
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_block_candidates(
        &self,
        owner_fn: u16,
        block_scope: ScopeId,
        owner_fn_scope: ScopeId,
        block_span: Span,
        stmts: &'a [Statement<'a>],
        is_program: bool,
        is_fn_body: bool,
        declarations: &FxHashMap<SymbolId, usize>,
        tainted_scopes: &FxHashSet<ScopeId>,
        out: &mut Vec<ConstCandidate<'a>>,
    ) {
        let mut prefix_pure = true;
        if is_program {
            if (self.is_module && !self.module_static_deps.is_empty()) || self.is_cjs {
                prefix_pure = false;
            }
        } else if is_fn_body
            && (!fn_params_are_pure(self, owner_fn)
                || self.resumable.get(&owner_fn).is_some_and(|r| r.defer_params))
        {
            prefix_pure = false;
        }

        let mut prefix_initialized = FxHashSet::<SymbolId>::default();
        let mut prefix_prims = FxHashMap::<SymbolId, ConstPrim<'a>>::default();
        for stmt in stmts {
            let var_decl = match stmt {
                Statement::VariableDeclaration(vd) => Some(vd.as_ref()),
                Statement::ExportDeclaration(exp) if is_program => match &exp.declaration {
                    Declaration::VariableDeclaration(vd) => Some(vd.as_ref()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(vd) = var_decl {
                if vd.declare {
                    continue;
                }
                for decl in &vd.declarations {
                    if vd.kind == VariableDeclarationKind::Const
                        && let BindingPattern::BindingIdentifier(id) = &decl.id
                        && let Some(sym) = id.symbol_id.get()
                        && let Some(init) = &decl.init
                    {
                        let sym_scope = self.scoping.symbol_scope_id(sym);
                        let scope_ok = (sym_scope == block_scope || sym_scope == owner_fn_scope)
                            && !tainted_scopes.contains(&sym_scope);
                        if scope_ok
                            && self.owners.get(&sym) == Some(&owner_fn)
                            && declarations.get(&sym) == Some(&1)
                            && self.scoping.symbol_redeclarations(sym).is_empty()
                            && self.writes.get(&sym).is_none_or(Vec::is_empty)
                            && !self.module_imports.contains_key(&sym)
                            && !self.immutable_fn_names.contains(&sym)
                        {
                            out.push(ConstCandidate {
                                symbol: sym,
                                init,
                                decl_end: decl.span.end,
                                owner_fn,
                                block_span,
                                prefix_pure,
                            });
                        }
                    }
                    if prefix_pure {
                        let decl_pure = if let BindingPattern::BindingIdentifier(id) = &decl.id
                            && let Some(sym) = id.symbol_id.get()
                            && self.owners.contains_key(&sym)
                            && decl.init.as_ref().is_none_or(|e| {
                                expr_is_tdz_pure(e, self, &prefix_initialized, &prefix_prims)
                            }) {
                            prefix_initialized.insert(sym);
                            if vd.kind == VariableDeclarationKind::Const
                                && declarations.get(&sym) == Some(&1)
                                && self.writes.get(&sym).is_none_or(Vec::is_empty)
                                && let Some(init) = &decl.init
                                && let Some(prim) = eval_const_prim(init, self, &prefix_prims)
                            {
                                prefix_prims.insert(sym, prim);
                            }
                            true
                        } else {
                            false
                        };
                        if !decl_pure {
                            prefix_pure = false;
                        }
                    }
                }
                continue;
            }
            if !prefix_pure {
                continue;
            }
            let stmt_pure = match stmt {
                Statement::EmptyStatement(_)
                | Statement::FunctionDeclaration(_)
                | Statement::TSTypeAliasDeclaration(_)
                | Statement::TSInterfaceDeclaration(_)
                | Statement::ExportNamedDeclaration(_) => true,
                Statement::TSEnumDeclaration(e) => e.declare,
                Statement::TSNamespaceDeclaration(m) => m.declare,
                Statement::ImportDeclaration(_) => is_program && self.module_static_deps.is_empty(),
                Statement::ExportDeclaration(exp) => match &exp.declaration {
                    Declaration::FunctionDeclaration(_)
                    | Declaration::TSTypeAliasDeclaration(_)
                    | Declaration::TSInterfaceDeclaration(_) => true,
                    Declaration::TSEnumDeclaration(e) => e.declare,
                    Declaration::TSNamespaceDeclaration(m) => m.declare,
                    _ => false,
                },
                _ => false,
            };
            if !stmt_pure {
                prefix_pure = false;
            }
        }
    }

    /// Compute for every hoisted `FunctionDeclaration` the earliest byte offset from which
    /// it can be reached (transitively through other hoisted declarations in the same owner),
    /// or `0` if externally reachable (script-global, exported, anonymous, or redeclared).
    fn compute_hoisted_earliest_reach(
        &self,
        nodes: &AstNodes<'a>,
        declarations: &FxHashMap<SymbolId, usize>,
        field_idx: &FieldSpanIndex,
        parent_fn: &[Option<u16>],
    ) -> Vec<u32> {
        let n = self.functions.len();
        let mut earliest = vec![u32::MAX; n];
        let mut caller_to_callees: Vec<Vec<u16>> = vec![Vec::new(); n];

        for fid in 0..n {
            let Unit::Function(func) = self.functions[fid] else {
                continue;
            };
            if func.r#type != FunctionType::FunctionDeclaration {
                continue;
            }
            let Some(owner_fn) = parent_fn[fid] else {
                earliest[fid] = 0;
                continue;
            };
            let Some(fn_sym) = func.id.as_ref().and_then(|id| id.symbol_id.get()) else {
                earliest[fid] = 0;
                continue;
            };
            if !self.owners.contains_key(&fn_sym)
                || self.exported_local_syms.contains(&fn_sym)
                || declarations.get(&fn_sym) != Some(&1)
            {
                earliest[fid] = 0;
                continue;
            }
            for fref in self.scoping.get_resolved_references(fn_sym) {
                if matches!(nodes.parent_kind(fref.node_id()), AstKind::ExportSpecifier(_)) {
                    continue;
                }
                let fr_span = nodes.kind(fref.node_id()).span();
                let fr_fn = field_idx.effective_owner(self, fref.scope_id(), fr_span);
                if fr_fn == owner_fn {
                    earliest[fid] = earliest[fid].min(fr_span.start);
                    continue;
                }
                let Some(ref_child) = direct_child_unit(parent_fn, fr_fn, owner_fn) else {
                    earliest[fid] = 0;
                    break;
                };
                if ref_child == fid as u16 {
                    continue;
                }
                if let Some(span) = self.non_hoisted_unit_span(ref_child) {
                    earliest[fid] = earliest[fid].min(span.start);
                    continue;
                }
                if matches!(
                    self.functions[ref_child as usize],
                    Unit::Function(caller) if caller.r#type == FunctionType::FunctionDeclaration
                ) {
                    caller_to_callees[ref_child as usize].push(fid as u16);
                } else {
                    earliest[fid] = 0;
                    break;
                }
            }
        }

        let mut heap = BinaryHeap::<Reverse<(u32, u16)>>::new();
        for (fid, &pos) in earliest.iter().enumerate() {
            if pos < u32::MAX {
                heap.push(Reverse((pos, fid as u16)));
            }
        }
        while let Some(Reverse((pos, u))) = heap.pop() {
            if pos > earliest[u as usize] {
                continue;
            }
            for &v in &caller_to_callees[u as usize] {
                if pos < earliest[v as usize] {
                    earliest[v as usize] = pos;
                    heap.push(Reverse((pos, v)));
                }
            }
        }
        earliest
    }

    fn is_candidate_tdz_safe(
        &self,
        cand: &ConstCandidate<'a>,
        nodes: &AstNodes<'a>,
        field_idx: &FieldSpanIndex,
        parent_fn: &[Option<u16>],
        earliest_reach: &[u32],
    ) -> bool {
        for reference in self.scoping.get_resolved_references(cand.symbol) {
            // `export { X }` specifier is not a runtime read; `ModuleExportGetter` retains
            // the live cell and TDZ check for external/circular importers.
            if matches!(
                nodes.parent_kind(reference.node_id()),
                AstKind::ExportSpecifier(_)
            ) {
                continue;
            }
            let r_span = nodes.kind(reference.node_id()).span();
            let r_fn = field_idx.effective_owner(self, reference.scope_id(), r_span);
            if r_fn == cand.owner_fn {
                if r_span.start < cand.decl_end || !cand.block_span.contains_inclusive(r_span) {
                    return false;
                }
                continue;
            }
            if cand.prefix_pure {
                // Zero user code, calls, throws, yields, awaits, or imports execute between
                // block entry and `decl_end`, so no nested closure in this block can run
                // before `cand.symbol` is initialized.
                if !cand.block_span.contains_inclusive(r_span) {
                    return false;
                }
                continue;
            }
            let Some(child_fn) = direct_child_unit(parent_fn, r_fn, cand.owner_fn) else {
                return false;
            };
            if let Some(span) = self.non_hoisted_unit_span(child_fn) {
                if span.start < cand.decl_end || !cand.block_span.contains_inclusive(span) {
                    return false;
                }
                continue;
            }
            let Unit::Function(func) = self.functions[child_fn as usize] else {
                return false;
            };
            if func.r#type != FunctionType::FunctionDeclaration
                || !cand.block_span.contains_inclusive(func.span)
                || earliest_reach[child_fn as usize] < cand.decl_end
            {
                return false;
            }
        }
        true
    }

    /// Span of a non-hoisted child unit (`Arrow`, `FunctionExpression`/method/ctor, or class unit).
    /// Returns `None` for hoisted `FunctionDeclaration`s and helper/driver units.
    fn non_hoisted_unit_span(&self, unit_id: u16) -> Option<Span> {
        match self.functions[unit_id as usize] {
            Unit::Arrow(f) => Some(f.span),
            Unit::Function(f) if f.r#type != FunctionType::FunctionDeclaration => Some(f.span),
            Unit::EmptyConstructor(c) => Some(c.span),
            Unit::DerivedEmptyConstructor(cid)
            | Unit::ClassFieldInit(cid)
            | Unit::ClassStaticField(cid, _)
            | Unit::ClassStaticBlock(cid, _) => Some(self.classes[cid as usize].class.span),
            _ => None,
        }
    }
}

fn unit_scope_id(analysis: &Analysis<'_>, id: u16) -> Option<ScopeId> {
    match analysis.functions[id as usize] {
        Unit::Script(_) => Some(analysis.scoping.root_scope_id()),
        Unit::Function(f) => f.scope_id.get(),
        Unit::Arrow(f) => f.scope_id.get(),
        _ => None,
    }
}

fn fn_params_are_pure(analysis: &Analysis<'_>, id: u16) -> bool {
    let params = match analysis.functions[id as usize] {
        Unit::Function(f) => {
            if analysis.is_derived_ctor(id) {
                return false;
            }
            &f.params
        }
        Unit::Arrow(f) => &f.params,
        _ => return false,
    };
    if let Some(rest) = &params.rest
        && !matches!(rest.rest.argument, BindingPattern::BindingIdentifier(_))
    {
        return false;
    }
    params.items.iter().all(|p| {
        p.initializer.is_none() && matches!(p.pattern, BindingPattern::BindingIdentifier(_))
    })
}

fn expr_is_tdz_pure<'a>(
    expr: &'a Expression<'a>,
    analysis: &Analysis<'a>,
    prefix_initialized: &FxHashSet<SymbolId>,
    prefix_prims: &FxHashMap<SymbolId, ConstPrim<'a>>,
) -> bool {
    match expr {
        Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.is_empty(),
        Expression::ParenthesizedExpression(p) => {
            expr_is_tdz_pure(&p.expression, analysis, prefix_initialized, prefix_prims)
        }
        Expression::TSSatisfiesExpression(p) => {
            expr_is_tdz_pure(&p.expression, analysis, prefix_initialized, prefix_prims)
        }
        Expression::TSInstantiationExpression(p) => {
            expr_is_tdz_pure(&p.expression, analysis, prefix_initialized, prefix_prims)
        }
        Expression::Identifier(id) => {
            (id.name == "undefined" && analysis.symbol(id).is_none())
                || analysis
                    .symbol(id)
                    .is_some_and(|s| prefix_initialized.contains(&s))
        }
        Expression::UnaryExpression(u) => match u.operator.as_str() {
            "void" | "!" => {
                expr_is_tdz_pure(&u.argument, analysis, prefix_initialized, prefix_prims)
            }
            "-" | "+" | "~" | "typeof" => eval_const_prim(expr, analysis, prefix_prims).is_some(),
            _ => false,
        },
        Expression::BinaryExpression(_) => eval_const_prim(expr, analysis, prefix_prims).is_some(),
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|el| match el {
            ArrayExpressionElement::Elision(_) => true,
            ArrayExpressionElement::SpreadElement(_) => false,
            other => other
                .as_expression()
                .is_some_and(|e| expr_is_tdz_pure(e, analysis, prefix_initialized, prefix_prims)),
        }),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::SpreadProperty(_) => false,
            ObjectPropertyKind::ObjectProperty(p) => {
                !p.computed
                    && p.kind == PropertyKind::Init
                    && crate::aggregate::static_key(&p.key).is_some_and(|k| k != "__proto__")
                    && expr_is_tdz_pure(&p.value, analysis, prefix_initialized, prefix_prims)
            }
        }),
        _ => false,
    }
}

pub(crate) fn eval_const_prim<'a>(
    expr: &'a Expression<'a>,
    analysis: &Analysis<'a>,
    resolved: &FxHashMap<SymbolId, ConstPrim<'a>>,
) -> Option<ConstPrim<'a>> {
    eval_const_prim_depth(expr, analysis, resolved, 0)
}

fn eval_const_prim_depth<'a>(
    expr: &'a Expression<'a>,
    analysis: &Analysis<'a>,
    resolved: &FxHashMap<SymbolId, ConstPrim<'a>>,
    depth: usize,
) -> Option<ConstPrim<'a>> {
    if depth > 16 {
        return None;
    }
    match expr {
        Expression::ParenthesizedExpression(p) => {
            eval_const_prim_depth(&p.expression, analysis, resolved, depth + 1)
        }
        Expression::TSSatisfiesExpression(p) => {
            eval_const_prim_depth(&p.expression, analysis, resolved, depth + 1)
        }
        Expression::TSInstantiationExpression(p) => {
            eval_const_prim_depth(&p.expression, analysis, resolved, depth + 1)
        }
        Expression::NumericLiteral(n) => Some(ConstPrim::Number(n.value)),
        Expression::BooleanLiteral(b) => Some(ConstPrim::Bool(b.value)),
        Expression::NullLiteral(_) => Some(ConstPrim::Null),
        Expression::StringLiteral(s) => {
            let bytes = s.value.as_bytes();
            (bytes.len() <= MAX_CONST_STR_BYTES).then_some(ConstPrim::Str(bytes))
        }
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            let cooked = t.quasis[0].value.cooked.as_ref()?;
            let bytes = cooked.as_bytes();
            (bytes.len() <= MAX_CONST_STR_BYTES).then_some(ConstPrim::Str(bytes))
        }
        Expression::Identifier(id) => {
            if let Some(sym) = analysis.symbol(id) {
                resolved.get(&sym).cloned()
            } else if id.name == "undefined" {
                Some(ConstPrim::Undefined)
            } else {
                None
            }
        }
        Expression::UnaryExpression(u) => {
            let arg = eval_const_prim_depth(&u.argument, analysis, resolved, depth + 1)?;
            match u.operator.as_str() {
                "void" => Some(ConstPrim::Undefined),
                "!" => Some(ConstPrim::Bool(!arg.is_truthy())),
                "typeof" => Some(ConstPrim::Str(arg.typeof_bytes())),
                "-" => match arg {
                    ConstPrim::Number(n) => Some(ConstPrim::Number(-n)),
                    _ => None,
                },
                "+" => match arg {
                    ConstPrim::Number(n) => Some(ConstPrim::Number(n)),
                    _ => None,
                },
                "~" => match arg {
                    ConstPrim::Number(n) => Some(ConstPrim::Number((!opt::to_i32(n)) as f64)),
                    _ => None,
                },
                _ => None,
            }
        }
        Expression::BinaryExpression(b) => {
            let ConstPrim::Number(lhs) =
                eval_const_prim_depth(&b.left, analysis, resolved, depth + 1)?
            else {
                return None;
            };
            let ConstPrim::Number(rhs) =
                eval_const_prim_depth(&b.right, analysis, resolved, depth + 1)?
            else {
                return None;
            };
            opt::eval_binary_num(b.operator.as_str(), lhs, rhs).map(ConstPrim::Number)
        }
        _ => None,
    }
}

impl<'m, 's, 'a> Lower<'m, 's, 'a> {
    /// Emit bytecode loading a propagated primitive constant directly into `dst`.
    pub(crate) fn emit_const_prim(&mut self, dst: u8, prim: &ConstPrim<'_>) -> Result<()> {
        match *prim {
            ConstPrim::Undefined => self.emit(Opcode::LoadUndef, &[dst]),
            ConstPrim::Null => self.emit(Opcode::LoadNull, &[dst]),
            ConstPrim::Bool(true) => self.emit(Opcode::LoadTrue, &[dst]),
            ConstPrim::Bool(false) => self.emit(Opcode::LoadFalse, &[dst]),
            ConstPrim::Number(n) => self.number(dst, n)?,
            ConstPrim::Str(bytes) => self.string_wtf8(dst, bytes),
        }
        Ok(())
    }

    /// Resolve a propagated primitive `const` if `symbol` is active in the current unit
    /// (excluding `ModuleExportGetter` and shadowed inline/enum bindings).
    pub(crate) fn active_const_prim(
        &self,
        symbol: SymbolId,
        name: &str,
    ) -> Option<&'s ConstPrim<'a>> {
        if matches!(
            self.analysis.functions[self.id as usize],
            Unit::ModuleExportGetter(_)
        ) {
            return None;
        }
        if let Some((_, members)) = &self.active_enum
            && members.contains(name)
        {
            return None;
        }
        if self.bindings.contains_key(&symbol) {
            return None;
        }
        self.analysis.const_literals.get(&symbol)
    }

    /// Numeric constant folding that also resolves TDZ-safe propagated `const` numbers.
    pub(crate) fn numeric_constant(&self, expr: &Expression<'_>) -> Option<f64> {
        opt::numeric_constant_with(expr, self.boundary.is_some(), &|id| {
            if self.analysis.class_inner_refs.contains_key(&id.span.start) {
                return None;
            }
            let sym = self.analysis.symbol(id)?;
            match self.active_const_prim(sym, id.name.as_str())? {
                ConstPrim::Number(n) => Some(*n),
                _ => None,
            }
        })
    }

    /// Convert a propagated `const` identifier into a `LiteralConst` for object/array buffers.
    pub(crate) fn const_literal_const(&mut self, expr: &Expression<'_>) -> Option<LiteralConst> {
        let Expression::Identifier(id) = expr.without_parentheses() else {
            return None;
        };
        if self.analysis.class_inner_refs.contains_key(&id.span.start) {
            return None;
        }
        let sym = self.analysis.symbol(id)?;
        let prim = self.active_const_prim(sym, id.name.as_str())?.clone();
        Some(match prim {
            ConstPrim::Undefined => LiteralConst::Undefined,
            ConstPrim::Null => LiteralConst::Null,
            ConstPrim::Bool(b) => LiteralConst::Bool(b),
            ConstPrim::Number(n) => LiteralConst::F64(n),
            ConstPrim::Str(bytes) => LiteralConst::Str(self.module.intern_wtf8_bytes(bytes)),
        })
    }
}

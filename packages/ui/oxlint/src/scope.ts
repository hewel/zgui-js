import {
  importedName,
  parentOf,
  unwrapExpr,
  type AstNode,
  type AstProgram,
  type CallExpressionNode,
  type FunctionNode,
  type ImportSpecifierNode,
  type JSXOpeningElementNode,
  type RuleContext,
  type VariableDeclarationNode,
} from "./ast.js";
import {
  NATIVE_JSX_TAGS,
  ZGUI_COMPONENT_SOURCES,
  contractOf,
  isKnownImportSource,
  type KnownImportSource,
  type ResolvedSymbol,
} from "./catalog.js";

export type Binding =
  | { kind: "const"; init: AstNode | null; scope: Scope; mutated: boolean }
  | { kind: "tuple"; index: 0 | 1; accessor: string; init: AstNode; scope: Scope; mutated: boolean }
  | { kind: "import"; source: string; imported: string | null; scope: Scope; mutated: boolean }
  | { kind: "namespace"; source: string; imported: "*"; scope: Scope; mutated: boolean }
  | { kind: "other"; scope: Scope; mutated: boolean };

export interface Scope {
  parent: Scope | null;
  isFunctionScope: boolean;
  bindings: Map<string, Binding>;
}

export type ResolvedJsxTarget =
  | { readonly kind: "native"; readonly display: string }
  | { readonly kind: "zgui"; readonly display: string; readonly source: KnownImportSource };

export interface ScopeIndex {
  getScope(node: AstNode): Scope;
  resolveSource(rawSource: string): KnownImportSource | null;
  resolveSymbol(expr: AstNode | null | undefined, scope?: Scope): ResolvedSymbol | null;
  resolveCall(call: CallExpressionNode): ResolvedSymbol | null;
  resolveImport(specifier: ImportSpecifierNode): ResolvedSymbol | null;
  resolveJsxTarget(openingEl: JSXOpeningElementNode): ResolvedJsxTarget | null;
  isContextProvider(target: AstNode, scope?: Scope): boolean;
}

const RUNTIME_TS_EXPR_TYPES = new Set([
  "TSAsExpression",
  "TSSatisfiesExpression",
  "TSTypeAssertion",
  "TSNonNullExpression",
  "TSEnumDeclaration",
  "TSExportAssignment",
  "TSParameterProperty",
]);

const UI_ROOT_MODULES = new Set([
  "index",
  "button",
  "cx",
  "dev-state",
  "image",
  "nodes",
  "portal",
  "render-app",
  "shell",
  "spring",
  "text-control",
  "timers",
  "virtual-list",
  "window",
]);

const SERVICES_PUBLIC_MODULES = new Set([
  "index",
  "activation",
  "files",
  "grants",
  "host-query",
  "kv-state",
  "locale",
  "network",
  "sqlite",
  "system-files",
  "worker",
]);

const CONTEXT_NAME_FALLBACK = /^[A-Z].*Context$/;

const scopeIndexCache = new WeakMap<AstProgram, ScopeIndex>();

function createScope(parent: Scope | null, isFunctionScope: boolean): Scope {
  return { parent, isFunctionScope, bindings: new Map() };
}

export function resolveBinding(scope: Scope, name: string): Binding | null {
  for (let cur: Scope | null = scope; cur; cur = cur.parent) {
    const binding = cur.bindings.get(name);
    if (binding) return binding;
  }
  return null;
}

function normalizePosixRelative(baseDir: string, specifier: string): string | null {
  const stack = baseDir ? baseDir.split("/").filter(Boolean) : [];
  for (const part of specifier.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (stack.length === 0) return null;
      stack.pop();
    } else {
      stack.push(part);
    }
  }
  if (stack.length === 0) return null;
  const last = stack.pop()!;
  const stripped = last.replace(/\.(?:[cm]?js|tsx?)$/, "");
  if (stripped !== "index" || stack.length === 0) {
    stack.push(stripped);
  }
  return stack.join("/");
}

function createSourceResolver(
  filename: string | undefined,
): (rawSource: string) => KnownImportSource | null {
  const normalized = (filename ?? "").replace(/\\/g, "/");
  let pkgKind: "ui" | "services" | null = null;
  let relDir = "";
  const uiMarker = "packages/ui/src/";
  const svcMarker = "packages/services/src/";
  const uiIdx = normalized.lastIndexOf(uiMarker);
  const svcIdx = normalized.lastIndexOf(svcMarker);
  if (uiIdx !== -1 && (uiIdx === 0 || normalized[uiIdx - 1] === "/")) {
    pkgKind = "ui";
    const relFile = normalized.slice(uiIdx + uiMarker.length);
    const slash = relFile.lastIndexOf("/");
    relDir = slash === -1 ? "" : relFile.slice(0, slash);
  } else if (svcIdx !== -1 && (svcIdx === 0 || normalized[svcIdx - 1] === "/")) {
    pkgKind = "services";
    const relFile = normalized.slice(svcIdx + svcMarker.length);
    const slash = relFile.lastIndexOf("/");
    relDir = slash === -1 ? "" : relFile.slice(0, slash);
  }

  return (rawSource: string): KnownImportSource | null => {
    if (isKnownImportSource(rawSource)) return rawSource;
    if (!pkgKind || !rawSource.startsWith(".")) return null;
    const resolved = normalizePosixRelative(relDir, rawSource);
    if (!resolved) return null;
    if (pkgKind === "services") {
      return SERVICES_PUBLIC_MODULES.has(resolved) ? "@hewel/zgui-services" : null;
    }
    if (resolved === "renderer" || resolved.startsWith("renderer/")) return "@hewel/zgui/renderer";
    if (resolved === "dnd") return "@hewel/zgui/dnd";
    if (resolved === "shell-host") return "@hewel/zgui/shell-host";
    if (resolved === "primitives" || resolved.startsWith("primitives/")) {
      return "@hewel/zgui/primitives";
    }
    if (resolved === "router" || resolved.startsWith("router/")) return "@hewel/zgui/router";
    if (resolved === "components/icons") return "@hewel/zgui/icons";
    if (resolved === "components" || resolved.startsWith("components/")) {
      return "@hewel/zgui/components";
    }
    return UI_ROOT_MODULES.has(resolved) ? "@hewel/zgui" : null;
  };
}

function collectPatternNames(pattern: AstNode | null | undefined, out: string[] = []): string[] {
  if (!pattern) return out;
  switch (pattern.type) {
    case "Identifier":
      out.push(pattern.name);
      break;
    case "RestElement":
      collectPatternNames(pattern.argument, out);
      break;
    case "AssignmentPattern":
      collectPatternNames(pattern.left, out);
      break;
    case "ArrayPattern":
      for (const elem of pattern.elements ?? []) collectPatternNames(elem, out);
      break;
    case "ObjectPattern":
      for (const prop of pattern.properties ?? []) {
        if (prop.type === "Property") collectPatternNames(prop.value, out);
        else if (prop.type === "RestElement") collectPatternNames(prop.argument, out);
      }
      break;
  }
  return out;
}

function bindPatternNames(pattern: AstNode | null | undefined, scope: Scope): void {
  for (const name of collectPatternNames(pattern)) {
    const existing = scope.bindings.get(name);
    scope.bindings.set(name, { kind: "other", scope, mutated: existing?.mutated ?? false });
  }
}

function registerVariableDecl(
  decl: VariableDeclarationNode,
  scope: Scope,
  varScope: Scope,
  registeredDecls: WeakSet<AstNode>,
): void {
  if (decl.declare || registeredDecls.has(decl)) return;
  registeredDecls.add(decl);
  const target = decl.kind === "var" ? varScope : scope;
  for (const item of decl.declarations ?? []) {
    if (decl.kind === "const" && item.id?.type === "Identifier") {
      const existing = target.bindings.get(item.id.name);
      target.bindings.set(item.id.name, {
        kind: "const",
        init: item.init ?? null,
        scope: target,
        mutated: existing?.mutated ?? false,
      });
    } else {
      bindPatternNames(item.id, target);
      if (decl.kind !== "var" && item.id.type === "ArrayPattern" && item.init) {
        const [accessor, setter] = item.id.elements;
        if (accessor?.type === "Identifier" && setter?.type === "Identifier") {
          const accMutated = target.bindings.get(accessor.name)?.mutated ?? false;
          const setMutated = target.bindings.get(setter.name)?.mutated ?? false;
          target.bindings.set(accessor.name, {
            kind: "tuple",
            index: 0,
            accessor: accessor.name,
            init: item.init,
            scope: target,
            mutated: accMutated,
          });
          target.bindings.set(setter.name, {
            kind: "tuple",
            index: 1,
            accessor: accessor.name,
            init: item.init,
            scope: target,
            mutated: setMutated,
          });
        }
      }
    }
  }
}

function hoistStatementDecl(
  stmt: AstNode | null | undefined,
  scope: Scope,
  varScope: Scope,
  registeredDecls: WeakSet<AstNode>,
): void {
  if (!stmt) return;
  if (stmt.type === "ImportDeclaration") {
    if (stmt.importKind === "type" || typeof stmt.source?.value !== "string") return;
    const source = stmt.source.value;
    for (const spec of stmt.specifiers ?? []) {
      if (spec.type === "ImportSpecifier") {
        if (spec.importKind === "type") continue;
        scope.bindings.set(spec.local.name, {
          kind: "import",
          source,
          imported: importedName(spec),
          scope,
          mutated: false,
        });
      } else if (spec.type === "ImportNamespaceSpecifier") {
        scope.bindings.set(spec.local.name, {
          kind: "namespace",
          source,
          imported: "*",
          scope,
          mutated: false,
        });
      } else if (spec.type === "ImportDefaultSpecifier") {
        scope.bindings.set(spec.local.name, { kind: "other", scope, mutated: false });
      }
    }
    return;
  }
  if (stmt.type === "ExportNamedDeclaration" || stmt.type === "ExportDefaultDeclaration") {
    if (stmt.exportKind !== "type" && stmt.declaration) {
      hoistStatementDecl(stmt.declaration, scope, varScope, registeredDecls);
    }
    return;
  }
  if (stmt.type === "VariableDeclaration") {
    registerVariableDecl(stmt, scope, varScope, registeredDecls);
    return;
  }
  if (
    (stmt.type === "FunctionDeclaration" ||
      stmt.type === "ClassDeclaration" ||
      stmt.type === "TSEnumDeclaration") &&
    !stmt.declare &&
    stmt.id?.type === "Identifier"
  ) {
    scope.bindings.set(stmt.id.name, { kind: "other", scope, mutated: false });
  }
}

function rootMutatedIdentifier(expr: AstNode | null | undefined): string | null {
  const inner = unwrapExpr(expr);
  if (!inner) return null;
  if (inner.type === "Identifier") return inner.name;
  if (inner.type === "MemberExpression") return rootMutatedIdentifier(inner.object);
  return null;
}

function markMutated(expr: AstNode | null | undefined, scope: Scope): void {
  const name = rootMutatedIdentifier(expr);
  if (!name) return;
  const binding = resolveBinding(scope, name);
  if (binding) binding.mutated = true;
}

function isAstNodeLike(value: unknown): value is AstNode {
  return Boolean(
    value && typeof value === "object" && typeof (value as { type?: unknown }).type === "string",
  );
}

function staticPropertyName(node: Extract<AstNode, { type: "MemberExpression" }>): string | null {
  if (!node.computed && node.property.type === "Identifier") return node.property.name;
  if (
    node.computed &&
    node.property.type === "Literal" &&
    typeof node.property.value === "string"
  ) {
    return node.property.value;
  }
  return null;
}

export function buildScopeIndex(program: AstProgram, filename?: string): ScopeIndex {
  const nodeScope = new WeakMap<AstNode, Scope>();
  const registeredDecls = new WeakSet<AstNode>();
  const rootScope = createScope(null, true);
  const resolveSource = createSourceResolver(filename);

  function walkChildren(node: AstNode, scope: Scope, varScope: Scope): void {
    const record = node as unknown as Record<string, unknown>;
    for (const key of Object.keys(record)) {
      if (key === "parent" || key === "loc" || key === "range") continue;
      if (key === "typeAnnotation" || key === "typeParameters" || key === "returnType") continue;
      const value = record[key];
      if (!value || typeof value !== "object") continue;
      if (Array.isArray(value)) {
        for (const item of value) {
          if (isAstNodeLike(item)) walk(item, scope, varScope);
        }
      } else if (isAstNodeLike(value)) {
        walk(value, scope, varScope);
      }
    }
  }

  function walkFunction(node: FunctionNode, scope: Scope): void {
    const fnScope = createScope(scope, true);
    if (node.type === "FunctionExpression" && node.id?.type === "Identifier") {
      fnScope.bindings.set(node.id.name, { kind: "other", scope: fnScope, mutated: false });
    }
    for (const param of node.params ?? []) {
      const target = param.type === "TSParameterProperty" ? param.parameter : param;
      bindPatternNames(target, fnScope);
      walk(param, fnScope, fnScope);
    }
    if (node.body) walk(node.body, fnScope, fnScope);
  }

  function walk(node: AstNode | null | undefined, scope: Scope, varScope: Scope): void {
    if (!node || typeof node.type !== "string") return;
    if (node.type.startsWith("TS") && !RUNTIME_TS_EXPR_TYPES.has(node.type)) return;
    nodeScope.set(node, scope);

    switch (node.type) {
      case "Program":
        for (const stmt of node.body ?? []) {
          hoistStatementDecl(stmt, rootScope, rootScope, registeredDecls);
        }
        for (const stmt of node.body ?? []) walk(stmt, rootScope, rootScope);
        return;
      case "ImportDeclaration":
        return;
      case "VariableDeclaration":
        registerVariableDecl(node, scope, varScope, registeredDecls);
        walkChildren(node, scope, varScope);
        return;
      case "FunctionDeclaration":
        if (!node.declare) walkFunction(node, scope);
        return;
      case "FunctionExpression":
      case "ArrowFunctionExpression":
        walkFunction(node, scope);
        return;
      case "BlockStatement": {
        const blockScope = createScope(scope, false);
        for (const stmt of node.body ?? []) {
          hoistStatementDecl(stmt, blockScope, varScope, registeredDecls);
        }
        for (const stmt of node.body ?? []) walk(stmt, blockScope, varScope);
        return;
      }
      case "ForStatement":
      case "ForInStatement":
      case "ForOfStatement": {
        const loopScope = createScope(scope, false);
        const head = node.type === "ForStatement" ? node.init : node.left;
        if (head?.type === "VariableDeclaration") {
          registerVariableDecl(head, loopScope, varScope, registeredDecls);
        }
        walkChildren(node, loopScope, varScope);
        return;
      }
      case "CatchClause": {
        const catchScope = createScope(scope, false);
        if (node.param) bindPatternNames(node.param, catchScope);
        if (node.body) walk(node.body, catchScope, varScope);
        return;
      }
      case "SwitchStatement": {
        if (node.discriminant) walk(node.discriminant, scope, varScope);
        const switchScope = createScope(scope, false);
        for (const c of node.cases ?? []) {
          for (const stmt of c.consequent ?? []) {
            hoistStatementDecl(stmt, switchScope, varScope, registeredDecls);
          }
        }
        for (const c of node.cases ?? []) walk(c, switchScope, varScope);
        return;
      }
      case "StaticBlock": {
        const staticScope = createScope(scope, true);
        for (const stmt of node.body ?? []) {
          hoistStatementDecl(stmt, staticScope, staticScope, registeredDecls);
        }
        for (const stmt of node.body ?? []) walk(stmt, staticScope, staticScope);
        return;
      }
      case "ClassExpression": {
        if (node.superClass) walk(node.superClass, scope, varScope);
        const classScope = createScope(scope, false);
        if (node.id?.type === "Identifier") {
          classScope.bindings.set(node.id.name, {
            kind: "other",
            scope: classScope,
            mutated: false,
          });
        }
        if (node.body) walk(node.body, classScope, varScope);
        return;
      }
      case "AssignmentExpression":
        markMutated(node.left, scope);
        walkChildren(node, scope, varScope);
        return;
      case "UpdateExpression":
        markMutated(node.argument, scope);
        walkChildren(node, scope, varScope);
        return;
      case "UnaryExpression":
        if (node.operator === "delete") markMutated(node.argument, scope);
        walkChildren(node, scope, varScope);
        return;
      case "CallExpression":
        if (
          node.callee.type === "MemberExpression" &&
          !node.callee.computed &&
          node.callee.object.type === "Identifier" &&
          node.callee.object.name === "Object" &&
          node.callee.property.type === "Identifier" &&
          node.callee.property.name === "assign" &&
          node.arguments.length > 0
        ) {
          markMutated(node.arguments[0], scope);
        }
        walkChildren(node, scope, varScope);
        return;
      default:
        walkChildren(node, scope, varScope);
    }
  }

  walk(program, rootScope, rootScope);

  const getScope = (node: AstNode): Scope => nodeScope.get(node) ?? rootScope;

  function resolveNamespaceSource(
    expr: AstNode | null | undefined,
    scope: Scope,
    seen: Set<Binding>,
  ): KnownImportSource | null {
    const inner = unwrapExpr(expr);
    if (inner?.type !== "Identifier") return null;
    const binding = resolveBinding(scope, inner.name);
    if (!binding) return null;
    if (binding.kind === "namespace") return resolveSource(binding.source);
    if (binding.kind === "const" && !binding.mutated && binding.init && !seen.has(binding)) {
      const next = new Set(seen);
      next.add(binding);
      return resolveNamespaceSource(binding.init, binding.scope, next);
    }
    return null;
  }

  function resolveSymbolInner(
    expr: AstNode | null | undefined,
    scope: Scope,
    seen: Set<Binding>,
  ): ResolvedSymbol | null {
    const inner = unwrapExpr(expr);
    if (!inner) return null;
    if (inner.type === "Identifier") {
      const binding = resolveBinding(scope, inner.name);
      if (!binding) return null;
      if (binding.kind === "import" && binding.imported) {
        const source = resolveSource(binding.source);
        if (!source) return null;
        const contract = contractOf({ source, name: binding.imported });
        return contract ? { source, name: binding.imported, contract } : null;
      }
      if (binding.kind === "const" && !binding.mutated && binding.init && !seen.has(binding)) {
        const next = new Set(seen);
        next.add(binding);
        return resolveSymbolInner(binding.init, binding.scope, next);
      }
      return null;
    }
    if (inner.type === "MemberExpression") {
      const prop = staticPropertyName(inner);
      if (!prop) return null;
      const source = resolveNamespaceSource(inner.object, scope, seen);
      if (!source) return null;
      const contract = contractOf({ source, name: prop });
      return contract ? { source, name: prop, contract } : null;
    }
    return null;
  }

  function resolveSymbol(expr: AstNode | null | undefined, scope?: Scope): ResolvedSymbol | null {
    if (!expr) return null;
    return resolveSymbolInner(expr, scope ?? getScope(expr), new Set());
  }

  function resolveCall(call: CallExpressionNode): ResolvedSymbol | null {
    return resolveSymbol(call.callee, getScope(call));
  }

  function resolveImport(specifier: ImportSpecifierNode): ResolvedSymbol | null {
    if (specifier.importKind === "type") return null;
    const decl = parentOf(specifier);
    if (decl?.type !== "ImportDeclaration" || decl.importKind === "type") return null;
    if (typeof decl.source?.value !== "string") return null;
    const source = resolveSource(decl.source.value);
    const name = importedName(specifier);
    if (!source || !name) return null;
    const contract = contractOf({ source, name });
    return contract ? { source, name, contract } : null;
  }

  function resolveJsxTarget(openingEl: JSXOpeningElementNode): ResolvedJsxTarget | null {
    const scope = getScope(openingEl);
    const name = openingEl.name;
    if (name.type === "JSXIdentifier") {
      if (NATIVE_JSX_TAGS.has(name.name)) return { kind: "native", display: name.name };
      const binding = resolveBinding(scope, name.name);
      if (binding?.kind === "import") {
        const source = resolveSource(binding.source);
        if (source && ZGUI_COMPONENT_SOURCES.has(source)) {
          return { kind: "zgui", display: name.name, source };
        }
      }
      return null;
    }
    if (name.type === "JSXMemberExpression") {
      const parts: string[] = [];
      let cur: JSXOpeningElementNode["name"] = name;
      while (cur.type === "JSXMemberExpression") {
        if (cur.property?.type !== "JSXIdentifier") return null;
        parts.unshift(cur.property.name);
        cur = cur.object;
      }
      if (cur.type !== "JSXIdentifier") return null;
      const binding = resolveBinding(scope, cur.name);
      if (binding?.kind === "namespace") {
        const source = resolveSource(binding.source);
        if (source && ZGUI_COMPONENT_SOURCES.has(source)) {
          return { kind: "zgui", display: `${cur.name}.${parts.join(".")}`, source };
        }
      }
    }
    return null;
  }

  function isCreatedContextBinding(binding: Binding | null, seen: Set<Binding>): boolean {
    if (!binding || binding.kind !== "const" || binding.mutated || !binding.init) return false;
    if (seen.has(binding)) return false;
    const next = new Set(seen);
    next.add(binding);
    const init = unwrapExpr(binding.init);
    if (!init) return false;
    if (init.type === "CallExpression") {
      return resolveCall(init)?.contract.role === "context-factory";
    }
    if (init.type === "Identifier") {
      return isCreatedContextBinding(resolveBinding(binding.scope, init.name), next);
    }
    return false;
  }

  function isContextProvider(target: AstNode, scope?: Scope): boolean {
    const inner = unwrapExpr(target);
    if (!inner) return false;
    const activeScope = scope ?? getScope(target);
    if (inner.type === "MemberExpression") {
      return staticPropertyName(inner) === "Provider";
    }
    if (inner.type === "JSXMemberExpression") {
      return inner.property?.type === "JSXIdentifier" && inner.property.name === "Provider";
    }
    if (inner.type === "Identifier" || inner.type === "JSXIdentifier") {
      const binding = resolveBinding(activeScope, inner.name);
      if (isCreatedContextBinding(binding, new Set())) return true;
      return CONTEXT_NAME_FALLBACK.test(inner.name);
    }
    return false;
  }

  return {
    getScope,
    resolveSource,
    resolveSymbol,
    resolveCall,
    resolveImport,
    resolveJsxTarget,
    isContextProvider,
  };
}

export function getScopeIndex(program: AstProgram, filename?: string): ScopeIndex {
  const cached = scopeIndexCache.get(program);
  if (cached) return cached;
  const built = buildScopeIndex(program, filename);
  scopeIndexCache.set(program, built);
  return built;
}

export function scopeFor(context: RuleContext): ScopeIndex {
  return getScopeIndex(context.sourceCode.ast, context.filename);
}

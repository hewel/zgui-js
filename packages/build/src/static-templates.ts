import { parseSync } from "rolldown/utils";

type AstNode = Record<string, unknown> & { type: string; start?: number; end?: number };

export interface StaticTemplateNode {
  /** Intrinsic tag ID (`0..=11`) for elements, or `-1` for a raw text node. */
  readonly t: number;
  /** Parent index in `n` (`-1` for root at index 0; `0 <= p < i` for children). */
  readonly p: number;
  /** Literal text content when `t === -1`. */
  readonly x?: string;
  /** Static literal props `[name, value, ...]` when `t >= 0`. */
  readonly a?: readonly unknown[];
}

export interface StaticTemplateSpec {
  readonly n: readonly StaticTemplateNode[];
  readonly e: readonly number[];
}

export interface StaticTemplateTransformResult {
  readonly code: string;
  readonly map: {
    readonly version: 3;
    readonly sources: string[];
    readonly names: string[];
    readonly mappings: string;
  };
  readonly templateCount: number;
  readonly textLeafFusions: number;
}

const RENDERER_MODULE = "@hewel/zgui/renderer";

const TAG_IDS: Record<string, number> = Object.assign(Object.create(null), {
  box: 0,
  row: 1,
  column: 2,
  stack: 3,
  text: 4,
  label: 5,
  scroll: 6,
  control: 7,
  field: 8,
  editor: 9,
  image: 10,
  vector: 11,
});

const CHILDLESS_TAG_IDS = new Set([8, 9, 10, 11]);

const ALLOWED_STATIC_PROPS = new Set([
  "class",
  "__zguiClass",
  "testId",
  "style",
  "__zguiStyle",
  "__zguiInvariantStyle",
  "id",
  "src",
  "title",
  "tabIndex",
  "disabled",
  "inert",
  "readOnly",
  "value",
  "defaultValue",
  "placeholder",
  "secure",
  "documentSelection",
  "ariaBusy",
  "ariaLive",
  "ariaValueMin",
  "ariaValueMax",
  "ariaValueNow",
  "ariaValueStep",
  "checked",
  "expanded",
  "selected",
  "open",
  "invalid",
  "required",
  "ariaHidden",
  "ariaModal",
  "ariaHasPopup",
  "ariaLevel",
  "orientation",
  "d",
  "viewBox",
  "svg",
  "ariaLabel",
  "ariaDescription",
  "ariaSort",
  "ariaCurrent",
  "ariaKeyShortcuts",
  "role",
]);

function isAstNode(value: unknown): value is AstNode {
  return value !== null && typeof value === "object" && typeof (value as AstNode).type === "string";
}

function unwrapParens(node: unknown): AstNode | null {
  let current = node;
  while (isAstNode(current) && current.type === "ParenthesizedExpression") {
    current = current.expression;
  }
  return isAstNode(current) ? current : null;
}

function asStringLiteral(node: unknown): string | null {
  const inner = unwrapParens(node);
  if (!inner) return null;
  if (inner.type === "Literal" && typeof inner.value === "string") {
    return inner.value;
  }
  if (
    inner.type === "TemplateLiteral" &&
    Array.isArray(inner.expressions) &&
    inner.expressions.length === 0 &&
    Array.isArray(inner.quasis) &&
    inner.quasis.length === 1
  ) {
    const quasi = inner.quasis[0] as AstNode | undefined;
    const cooked = (quasi?.value as { cooked?: unknown } | undefined)?.cooked;
    if (typeof cooked === "string") return cooked;
  }
  return null;
}

function asTextLiteral(node: unknown): string | null {
  const str = asStringLiteral(node);
  if (str !== null) return str;
  const num = asFiniteNumberLiteral(node);
  if (num !== null) return String(num);
  return null;
}

function asFiniteNumberLiteral(node: unknown): number | null {
  const inner = unwrapParens(node);
  if (!inner) return null;
  if (inner.type === "Literal" && typeof inner.value === "number" && Number.isFinite(inner.value)) {
    return inner.value;
  }
  if (
    inner.type === "UnaryExpression" &&
    (inner.operator === "-" || inner.operator === "+") &&
    inner.prefix === true
  ) {
    const arg = asFiniteNumberLiteral(inner.argument);
    if (arg === null) return null;
    const value = inner.operator === "-" ? -arg : +arg;
    return Number.isFinite(value) ? value : null;
  }
  return null;
}

function asStyleLiteralValue(
  node: unknown,
): { ok: true; value: string | number | null } | { ok: false } {
  const inner = unwrapParens(node);
  if (!inner) return { ok: false };
  if (inner.type === "Literal") {
    if (inner.value === null) return { ok: true, value: null };
    if (typeof inner.value === "string") return { ok: true, value: inner.value };
    if (typeof inner.value === "number" && Number.isFinite(inner.value)) {
      return { ok: true, value: inner.value };
    }
    return { ok: false };
  }
  if (inner.type === "Identifier" && inner.name === "undefined") {
    return { ok: true, value: null };
  }
  const num = asFiniteNumberLiteral(inner);
  if (num !== null) return { ok: true, value: num };
  const str = asStringLiteral(inner);
  if (str !== null) return { ok: true, value: str };
  return { ok: false };
}

function asStaticPropValue(
  key: string,
  node: unknown,
): { ok: true; value: unknown } | { ok: false } {
  const inner = unwrapParens(node);
  if (!inner) return { ok: false };
  if (inner.type === "Literal") {
    if (
      inner.value === null ||
      typeof inner.value === "string" ||
      typeof inner.value === "boolean" ||
      (typeof inner.value === "number" && Number.isFinite(inner.value))
    ) {
      return { ok: true, value: inner.value };
    }
    return { ok: false };
  }
  if (inner.type === "Identifier" && inner.name === "undefined") {
    return { ok: true, value: null };
  }
  const num = asFiniteNumberLiteral(inner);
  if (num !== null) return { ok: true, value: num };
  const str = asStringLiteral(inner);
  if (str !== null) return { ok: true, value: str };
  if (
    (key === "style" || key === "__zguiStyle" || key === "__zguiInvariantStyle") &&
    inner.type === "ObjectExpression" &&
    Array.isArray(inner.properties)
  ) {
    const out: Record<string, string | number | null> = Object.create(null);
    const seen = new Set<string>();
    for (const prop of inner.properties) {
      if (
        !isAstNode(prop) ||
        prop.type !== "Property" ||
        prop.computed ||
        prop.method ||
        prop.kind !== "init"
      ) {
        return { ok: false };
      }
      const propKey = propertyKeyName(prop.key);
      if (propKey === null || propKey === "__proto__" || seen.has(propKey)) return { ok: false };
      seen.add(propKey);
      const val = asStyleLiteralValue(prop.value);
      if (!val.ok) return { ok: false };
      out[propKey] = val.value;
    }
    return { ok: true, value: out };
  }
  return { ok: false };
}

function propertyKeyName(key: unknown): string | null {
  if (!isAstNode(key)) return null;
  if (key.type === "Identifier" && typeof key.name === "string") return key.name;
  if (key.type === "Literal" && typeof key.value === "string") return key.value;
  return null;
}

function isAllowedStaticPropName(name: string): boolean {
  if (ALLOWED_STATIC_PROPS.has(name)) return true;
  if (name === "data-zgui-source") return true;
  if (name.startsWith("data-")) {
    const suffix = name.slice(5);
    if (suffix.length === 0) return false;
    for (let i = 0; i < suffix.length; i++) {
      const c = suffix.charCodeAt(i);
      const ok =
        (c >= 97 && c <= 122) || // a-z
        (c >= 48 && c <= 57) || // 0-9
        c === 45 || // -
        c === 95; // _
      if (!ok) return false;
    }
    return true;
  }
  if (name.startsWith("--") && name.length > 2) return true;
  return false;
}

interface DeferredProp {
  readonly key: string;
  readonly valueNode: AstNode;
}

function propConflictGroup(key: string): "class" | "style" | null {
  if (key === "class" || key === "className" || key === "__zguiClass" || key === "classList") {
    return "class";
  }
  if (
    key === "style" ||
    key === "__zguiStyle" ||
    key === "__zguiInvariantStyle" ||
    key.startsWith("--")
  ) {
    return "style";
  }
  return null;
}

function splitElementProps(
  node: unknown,
): { ok: true; staticProps: unknown[]; deferredProps: DeferredProp[] } | { ok: false } {
  const inner = unwrapParens(node);
  if (!inner || inner.type !== "ObjectExpression" || !Array.isArray(inner.properties)) {
    return { ok: false };
  }
  const entries: {
    key: string;
    isStatic: boolean;
    staticValue?: unknown;
    valueNode: AstNode;
  }[] = [];
  const seen = new Set<string>();
  let hasDynamicClass = false;
  let hasDynamicStyle = false;

  for (const prop of inner.properties) {
    if (
      !isAstNode(prop) ||
      prop.type !== "Property" ||
      prop.computed ||
      prop.method ||
      prop.kind !== "init"
    ) {
      return { ok: false };
    }
    const key = propertyKeyName(prop.key);
    if (key === null || key === "__proto__" || key === "ref" || seen.has(key)) return { ok: false };
    seen.add(key);
    if (!isAstNode(prop.value)) return { ok: false };
    if (key === "children") {
      // Only elide `children` if its expression is a pure literal/undefined with no side effects.
      if (!asStaticPropValue("value", prop.value).ok) return { ok: false };
      continue;
    }
    if (isAllowedStaticPropName(key)) {
      const val = asStaticPropValue(key, prop.value);
      if (val.ok) {
        entries.push({ key, isStatic: true, staticValue: val.value, valueNode: prop.value });
        continue;
      }
    }
    const group = propConflictGroup(key);
    if (group === "class") hasDynamicClass = true;
    else if (group === "style") hasDynamicStyle = true;
    entries.push({ key, isStatic: false, valueNode: prop.value });
  }

  const staticProps: unknown[] = [];
  const deferredProps: DeferredProp[] = [];
  for (const entry of entries) {
    const group = propConflictGroup(entry.key);
    const demoted =
      (group === "class" && hasDynamicClass) || (group === "style" && hasDynamicStyle);
    if (entry.isStatic && !demoted) {
      staticProps.push(entry.key, entry.staticValue);
    } else {
      if (typeof entry.valueNode.start !== "number" || typeof entry.valueNode.end !== "number") {
        return { ok: false };
      }
      deferredProps.push({ key: entry.key, valueNode: entry.valueNode });
    }
  }
  return { ok: true, staticProps, deferredProps };
}

function extractStaticProps(node: unknown): { ok: true; props: unknown[] } | { ok: false } {
  const split = splitElementProps(node);
  if (!split.ok || split.deferredProps.length > 0) return { ok: false };
  return { ok: true, props: split.staticProps };
}

function collectAllIdentifiers(root: AstNode): Set<string> {
  const names = new Set<string>();
  const stack: unknown[] = [root];
  while (stack.length > 0) {
    const current = stack.pop();
    if (!current || typeof current !== "object") continue;
    if (Array.isArray(current)) {
      for (const item of current) stack.push(item);
      continue;
    }
    const node = current as AstNode;
    if (node.type === "Identifier" && typeof node.name === "string") {
      names.add(node.name);
    }
    for (const [key, value] of Object.entries(node)) {
      if (key === "type" || key === "start" || key === "end") continue;
      if (value && typeof value === "object") stack.push(value);
    }
  }
  return names;
}

function pickUniqueName(base: string, used: Set<string>): string {
  if (!used.has(base)) {
    used.add(base);
    return base;
  }
  let suffix = 0;
  while (used.has(`${base}${suffix}`)) suffix++;
  const chosen = `${base}${suffix}`;
  used.add(chosen);
  return chosen;
}

function collectBindingNames(pattern: unknown, out: Set<string>): void {
  if (!isAstNode(pattern)) return;
  switch (pattern.type) {
    case "Identifier":
      if (typeof pattern.name === "string") out.add(pattern.name);
      return;
    case "ArrayPattern":
      if (Array.isArray(pattern.elements)) {
        for (const el of pattern.elements) collectBindingNames(el, out);
      }
      return;
    case "ObjectPattern":
      if (Array.isArray(pattern.properties)) {
        for (const prop of pattern.properties) {
          if (isAstNode(prop)) {
            collectBindingNames(prop.type === "RestElement" ? prop.argument : prop.value, out);
          }
        }
      }
      return;
    case "RestElement":
      collectBindingNames(pattern.argument, out);
      return;
    case "AssignmentPattern":
      collectBindingNames(pattern.left, out);
      return;
  }
}

function collectCandidateRefs(
  root: unknown,
  candidates: ReadonlySet<string>,
  out: Set<string>,
): void {
  const stack: unknown[] = [root];
  while (stack.length > 0) {
    const current = stack.pop();
    if (!current || typeof current !== "object") continue;
    if (Array.isArray(current)) {
      for (const item of current) stack.push(item);
      continue;
    }
    const node = current as AstNode;
    if (node.type === "Identifier" && typeof node.name === "string") {
      if (candidates.has(node.name)) out.add(node.name);
      continue;
    }
    if (node.type === "MemberExpression" && node.computed === false) {
      stack.push(node.object);
      continue;
    }
    if (node.type === "Property" && node.computed === false) {
      stack.push(node.value);
      continue;
    }
    for (const [key, value] of Object.entries(node)) {
      if (key === "type" || key === "start" || key === "end") continue;
      if (value && typeof value === "object") stack.push(value);
    }
  }
}

function collectMutatedOrShadowedCandidates(
  stmts: readonly AstNode[],
  candidateDecls: ReadonlyMap<string, number>,
  protectedHelpers: ReadonlySet<string>,
): { shadowedHelper: boolean; unsafeCandidates: Set<string> } {
  let shadowedHelper = false;
  const unsafeCandidates = new Set<string>();
  const stack: { node: unknown; topLevelStmtIndex: number }[] = [];
  for (let i = 0; i < stmts.length; i++) {
    stack.push({ node: stmts[i], topLevelStmtIndex: i });
  }
  while (stack.length > 0) {
    const frame = stack.pop()!;
    const current = frame.node;
    if (!current || typeof current !== "object") continue;
    if (Array.isArray(current)) {
      for (const item of current)
        stack.push({ node: item, topLevelStmtIndex: frame.topLevelStmtIndex });
      continue;
    }
    const node = current as AstNode;
    if (node.type === "VariableDeclarator") {
      const bound = new Set<string>();
      collectBindingNames(node.id, bound);
      for (const name of bound) {
        if (protectedHelpers.has(name)) shadowedHelper = true;
        const declStmt = candidateDecls.get(name);
        if (declStmt !== undefined && declStmt !== frame.topLevelStmtIndex) {
          unsafeCandidates.add(name);
        }
      }
    } else if (
      node.type === "FunctionDeclaration" ||
      node.type === "FunctionExpression" ||
      node.type === "ArrowFunctionExpression"
    ) {
      const bound = new Set<string>();
      if (node.id) collectBindingNames(node.id, bound);
      if (Array.isArray(node.params)) {
        for (const p of node.params) collectBindingNames(p, bound);
      }
      for (const name of bound) {
        if (protectedHelpers.has(name)) shadowedHelper = true;
        if (candidateDecls.has(name)) unsafeCandidates.add(name);
      }
    } else if (node.type === "CatchClause" && node.param) {
      const bound = new Set<string>();
      collectBindingNames(node.param, bound);
      for (const name of bound) {
        if (protectedHelpers.has(name)) shadowedHelper = true;
        if (candidateDecls.has(name)) unsafeCandidates.add(name);
      }
    } else if (node.type === "AssignmentExpression") {
      const target = new Set<string>();
      collectBindingNames(node.left, target);
      for (const name of target) {
        if (candidateDecls.has(name)) unsafeCandidates.add(name);
      }
    } else if (
      node.type === "UpdateExpression" &&
      isAstNode(node.argument) &&
      node.argument.type === "Identifier"
    ) {
      const name = node.argument.name as string;
      if (candidateDecls.has(name)) unsafeCandidates.add(name);
    }
    for (const [key, value] of Object.entries(node)) {
      if (key === "type" || key === "start" || key === "end") continue;
      if (value && typeof value === "object") {
        stack.push({ node: value, topLevelStmtIndex: frame.topLevelStmtIndex });
      }
    }
  }
  return { shadowedHelper, unsafeCandidates };
}

interface RendererImports {
  readonly createElement: Set<string>;
  readonly createTextNode: Set<string>;
  readonly insertNode: Set<string>;
  readonly insert: Set<string>;
  readonly setProp: Set<string>;
  readonly spread: Set<string>;
  readonly effect: Set<string>;
  readonly existingInstantiateTemplate: string | null;
  readonly existingCreateElementWithText: string | null;
}

function findRendererImports(program: AstNode): RendererImports {
  const createElement = new Set<string>();
  const createTextNode = new Set<string>();
  const insertNode = new Set<string>();
  const insert = new Set<string>();
  const setProp = new Set<string>();
  const spread = new Set<string>();
  const effect = new Set<string>();
  let existingInstantiateTemplate: string | null = null;
  let existingCreateElementWithText: string | null = null;

  const body = Array.isArray(program.body) ? (program.body as AstNode[]) : [];
  for (const stmt of body) {
    if (
      stmt.type !== "ImportDeclaration" ||
      stmt.importKind === "type" ||
      !isAstNode(stmt.source) ||
      stmt.source.value !== RENDERER_MODULE ||
      !Array.isArray(stmt.specifiers)
    ) {
      continue;
    }
    for (const spec of stmt.specifiers) {
      if (
        !isAstNode(spec) ||
        spec.type !== "ImportSpecifier" ||
        spec.importKind === "type" ||
        !isAstNode(spec.imported) ||
        !isAstNode(spec.local) ||
        typeof spec.local.name !== "string"
      ) {
        continue;
      }
      const imported =
        spec.imported.type === "Identifier"
          ? (spec.imported.name as string)
          : typeof spec.imported.value === "string"
            ? spec.imported.value
            : null;
      if (!imported) continue;
      const local = spec.local.name;
      if (imported === "createElement") createElement.add(local);
      else if (imported === "createTextNode") createTextNode.add(local);
      else if (imported === "insertNode") insertNode.add(local);
      else if (imported === "insert") insert.add(local);
      else if (imported === "setProp") setProp.add(local);
      else if (imported === "spread") spread.add(local);
      else if (imported === "effect") effect.add(local);
      else if (imported === "instantiateTemplate") existingInstantiateTemplate = local;
      else if (imported === "createElementWithText") existingCreateElementWithText = local;
    }
  }
  return {
    createElement,
    createTextNode,
    insertNode,
    insert,
    setProp,
    spread,
    effect,
    existingInstantiateTemplate,
    existingCreateElementWithText,
  };
}

interface CandidateDecl {
  readonly varName: string;
  readonly stmtIndex: number;
  readonly stmt: AstNode;
  readonly kind: "templateElement" | "templateText" | "textLeafOnly";
  readonly tagId?: number;
  readonly tagLiteral?: string;
  readonly staticProps?: readonly unknown[];
  readonly deferredProps?: readonly DeferredProp[];
  readonly rawPropsExpr?: AstNode;
  readonly text?: string;
}

type AbsorbedChild =
  | { readonly kind: "var"; readonly varName: string; readonly stmtIndex: number }
  | { readonly kind: "inlineText"; readonly text: string; readonly stmtIndex: number };

interface TextEdit {
  readonly start: number;
  readonly end: number;
  readonly replacement: string;
}

function isCallTo(node: unknown, names: ReadonlySet<string>): AstNode | null {
  const inner = unwrapParens(node);
  if (!inner || inner.type !== "CallExpression") return null;
  const callee = unwrapParens(inner.callee);
  if (!callee || callee.type !== "Identifier" || typeof callee.name !== "string") return null;
  return names.has(callee.name) ? inner : null;
}

function collectEscapesOutsideSetProp(
  node: AstNode,
  candidates: ReadonlySet<string>,
  setPropNames: ReadonlySet<string>,
  out: Set<string>,
): void {
  const stack: unknown[] = [node];
  while (stack.length > 0) {
    const current = stack.pop();
    if (!current || typeof current !== "object") continue;
    if (Array.isArray(current)) {
      for (const item of current) stack.push(item);
      continue;
    }
    const ast = current as AstNode;
    const setPropCall = isCallTo(ast, setPropNames);
    if (setPropCall && Array.isArray(setPropCall.arguments)) {
      // First arg is the target element of setProp (does not mutate children or escape).
      for (let i = 1; i < setPropCall.arguments.length; i++) {
        stack.push(setPropCall.arguments[i]);
      }
      continue;
    }
    if (ast.type === "Identifier" && typeof ast.name === "string") {
      if (candidates.has(ast.name)) out.add(ast.name);
      continue;
    }
    if (ast.type === "MemberExpression" && ast.computed === false) {
      stack.push(ast.object);
      continue;
    }
    if (ast.type === "Property" && ast.computed === false) {
      stack.push(ast.value);
      continue;
    }
    for (const [key, value] of Object.entries(ast)) {
      if (key === "type" || key === "start" || key === "end") continue;
      if (value && typeof value === "object") stack.push(value);
    }
  }
}

const VLQ_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function encodeVlq(value: number): string {
  let vlq = value < 0 ? (-value << 1) + 1 : value << 1;
  let out = "";
  do {
    let digit = vlq & 31;
    vlq >>>= 5;
    if (vlq > 0) digit |= 32;
    out += VLQ_CHARS[digit];
  } while (vlq > 0);
  return out;
}

function computeLineStarts(text: string): number[] {
  const starts = [0];
  for (let i = 0; i < text.length; i++) {
    if (text.charCodeAt(i) === 10) starts.push(i + 1);
  }
  return starts;
}

function offsetToLineCol0(
  starts: readonly number[],
  offset: number,
): { line: number; col: number } {
  let lo = 0;
  let hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid]! <= offset) lo = mid;
    else hi = mid - 1;
  }
  return { line: lo, col: offset - starts[lo]! };
}

function applyEditsWithSourceMap(
  source: string,
  filename: string,
  header: string,
  edits: readonly TextEdit[],
): { code: string; map: StaticTemplateTransformResult["map"] } {
  const sorted = [...edits].sort((a, b) => a.start - b.start);
  const origStarts = computeLineStarts(source);

  const chunks: string[] = [];
  const mappingLines: string[][] = [[]];
  let genLine = 0;
  let genCol = 0;
  let prevGenCol = 0;
  let prevOrigLine = 0;
  let prevOrigCol = 0;

  const pushNewline = () => {
    genLine += 1;
    genCol = 0;
    prevGenCol = 0;
    mappingLines.push([]);
  };

  const addMapping = (origLine: number, origCol: number) => {
    const segment =
      encodeVlq(genCol - prevGenCol) +
      encodeVlq(0) + // source index 0
      encodeVlq(origLine - prevOrigLine) +
      encodeVlq(origCol - prevOrigCol);
    mappingLines[genLine]!.push(segment);
    prevGenCol = genCol;
    prevOrigLine = origLine;
    prevOrigCol = origCol;
  };

  const emitUnmapped = (text: string) => {
    chunks.push(text);
    for (let i = 0; i < text.length; i++) {
      if (text.charCodeAt(i) === 10) pushNewline();
      else genCol += 1;
    }
  };

  const emitMappedReplacement = (text: string, origOffset: number) => {
    if (text.length === 0) return;
    const { line, col } = offsetToLineCol0(origStarts, origOffset);
    addMapping(line, col);
    emitUnmapped(text);
  };

  const emitVerbatim = (start: number, end: number) => {
    if (start >= end) return;
    const slice = source.slice(start, end);
    chunks.push(slice);
    let pos = start;
    while (pos < end) {
      const { line, col } = offsetToLineCol0(origStarts, pos);
      addMapping(line, col);
      const nl = source.indexOf("\n", pos);
      if (nl === -1 || nl >= end) {
        genCol += end - pos;
        break;
      }
      genCol += nl - pos;
      pushNewline();
      pos = nl + 1;
    }
  };

  if (header.length > 0) emitUnmapped(header);
  let cursor = 0;
  for (const edit of sorted) {
    emitVerbatim(cursor, edit.start);
    emitMappedReplacement(edit.replacement, edit.start);
    cursor = edit.end;
  }
  emitVerbatim(cursor, source.length);

  return {
    code: chunks.join(""),
    map: {
      version: 3,
      sources: [filename],
      names: [],
      mappings: mappingLines.map(segs => segs.join(",")).join(";"),
    },
  };
}

/**
 * Lowers Solid Universal static element/text subtrees into frozen compiler-private
 * template descriptors (`instantiateTemplate`) and fuses single static text leaves
 * with non-literal props (`createElementWithText`), preserving exact source maps.
 */
export function lowerStaticTemplates(
  source: string,
  filename: string,
  lang: "ts" | "js",
): StaticTemplateTransformResult | null {
  if (!source.includes(RENDERER_MODULE)) return null;
  const parsed = parseSync(filename, source, { sourceType: "module", lang });
  if (parsed.errors.length > 0) return null;

  const program = parsed.program as unknown as AstNode;
  const imports = findRendererImports(program);
  if (imports.createElement.size === 0) return null;

  const usedNames = collectAllIdentifiers(program);
  const protectedHelpers = new Set<string>([
    ...imports.createElement,
    ...imports.createTextNode,
    ...imports.insertNode,
    ...imports.insert,
    ...imports.setProp,
    ...imports.spread,
    ...imports.effect,
  ]);

  let instantiateName = imports.existingInstantiateTemplate;
  let createElementWithTextName = imports.existingCreateElementWithText;
  let setPropName: string | null = imports.setProp.values().next().value ?? null;
  let needImportInstantiate = false;
  let needImportTextLeaf = false;
  let needImportSetProp = false;

  const ensureInstantiateName = (): string => {
    if (instantiateName === null) {
      instantiateName = pickUniqueName("_$instantiateTemplate", usedNames);
      needImportInstantiate = true;
    }
    return instantiateName;
  };

  const ensureCreateElementWithTextName = (): string => {
    if (createElementWithTextName === null) {
      createElementWithTextName = pickUniqueName("_$createElementWithText", usedNames);
      needImportTextLeaf = true;
    }
    return createElementWithTextName;
  };

  const ensureSetPropName = (): string => {
    if (setPropName === null) {
      setPropName = pickUniqueName("_$setProp", usedNames);
      needImportSetProp = true;
    }
    return setPropName;
  };

  const templateVars = new Map<string, string>();
  const templateDecls: string[] = [];
  const registerTemplate = (spec: StaticTemplateSpec): string => {
    const serialized = JSON.stringify(spec);
    const existing = templateVars.get(serialized);
    if (existing !== undefined) return existing;
    const varName = pickUniqueName(`_$tpl${templateDecls.length}`, usedNames);
    templateVars.set(serialized, varName);
    templateDecls.push(`const ${varName} = /*#__PURE__*/ Object.freeze(${serialized});`);
    return varName;
  };

  const edits: TextEdit[] = [];
  const foldedRanges: { start: number; end: number }[] = [];
  let templateCount = 0;
  let textLeafFusions = 0;

  const overlapsFolded = (start: number, end: number): boolean =>
    foldedRanges.some(range => start < range.end && end > range.start);

  const tryFoldBlock = (
    stmts: readonly AstNode[],
    iifeCallNode: AstNode | null,
    scopeOwner: AstNode | null,
  ): boolean => {
    if (stmts.length === 0) return false;

    // 1. Find the first contiguous run of single-declarator node declarations in this block.
    const candidates = new Map<string, CandidateDecl>();
    const candidateDeclStmt = new Map<string, number>();
    let declStart = -1;
    let declEnd = 0;

    const classifyDecl = (stmt: AstNode, idx: number): CandidateDecl | null => {
      if (stmt.type !== "VariableDeclaration" || !Array.isArray(stmt.declarations)) return null;
      if (stmt.declarations.length !== 1) return null;
      const decl = stmt.declarations[0] as AstNode;
      if (
        !isAstNode(decl.id) ||
        decl.id.type !== "Identifier" ||
        typeof decl.id.name !== "string"
      ) {
        return null;
      }
      const varName = decl.id.name;
      if (candidates.has(varName)) return null;

      const elCall = isCallTo(decl.init, imports.createElement);
      if (
        elCall &&
        Array.isArray(elCall.arguments) &&
        (elCall.arguments.length === 1 || elCall.arguments.length === 2)
      ) {
        const tag = asStringLiteral(elCall.arguments[0]);
        const tagId = tag !== null ? TAG_IDS[tag] : undefined;
        if (tag !== null && tagId !== undefined) {
          if (elCall.arguments.length === 1) {
            return {
              varName,
              stmtIndex: idx,
              stmt,
              kind: "templateElement",
              tagId,
              tagLiteral: tag,
            };
          }
          const split = splitElementProps(elCall.arguments[1]);
          if (split.ok) {
            return {
              varName,
              stmtIndex: idx,
              stmt,
              kind: "templateElement",
              tagId,
              tagLiteral: tag,
              staticProps: split.staticProps,
              deferredProps: split.deferredProps,
              rawPropsExpr: isAstNode(elCall.arguments[1]) ? elCall.arguments[1] : undefined,
            };
          }
          if (isAstNode(elCall.arguments[1])) {
            return {
              varName,
              stmtIndex: idx,
              stmt,
              kind: "textLeafOnly",
              tagId,
              tagLiteral: tag,
              rawPropsExpr: elCall.arguments[1],
            };
          }
        }
        return null;
      }

      const txtCall = isCallTo(decl.init, imports.createTextNode);
      if (txtCall && Array.isArray(txtCall.arguments) && txtCall.arguments.length === 1) {
        const text = asTextLiteral(txtCall.arguments[0]);
        if (text !== null) {
          return {
            varName,
            stmtIndex: idx,
            stmt,
            kind: "templateText",
            text,
          };
        }
      }
      return null;
    };

    for (let i = 0; i < stmts.length; i++) {
      const stmt = stmts[i]!;
      if (
        typeof stmt.start === "number" &&
        typeof stmt.end === "number" &&
        overlapsFolded(stmt.start, stmt.end)
      ) {
        if (declStart !== -1) break;
        continue;
      }
      const classified = classifyDecl(stmt, i);
      if (classified) {
        if (declStart === -1) declStart = i;
        candidates.set(classified.varName, classified);
        candidateDeclStmt.set(classified.varName, i);
        declEnd = i + 1;
      } else if (declStart !== -1) {
        break;
      }
    }

    if (candidates.size === 0 || declStart === -1) return false;

    // Verify no parameter of the enclosing function shadows a renderer helper or candidate var.
    if (scopeOwner && Array.isArray(scopeOwner.params)) {
      const paramNames = new Set<string>();
      for (const p of scopeOwner.params) collectBindingNames(p, paramNames);
      for (const name of paramNames) {
        if (protectedHelpers.has(name)) return false;
        if (candidates.has(name)) {
          candidates.delete(name);
          candidateDeclStmt.delete(name);
        }
      }
    }

    const safety = collectMutatedOrShadowedCandidates(stmts, candidateDeclStmt, protectedHelpers);
    if (safety.shadowedHelper) return false;
    for (const bad of safety.unsafeCandidates) {
      candidates.delete(bad);
      candidateDeclStmt.delete(bad);
    }
    // Reject any candidate referenced before its declaration (e.g., hoisted var usage).
    if (declStart > 0 && candidates.size > 0) {
      const preRefs = new Set<string>();
      const candidateNames = new Set(candidates.keys());
      for (let i = 0; i < declStart; i++) {
        collectCandidateRefs(stmts[i], candidateNames, preRefs);
      }
      for (const pre of preRefs) {
        candidates.delete(pre);
        candidateDeclStmt.delete(pre);
      }
    }
    if (candidates.size === 0) return false;

    const candidateNames = new Set(candidates.keys());

    // Demote any candidate whose deferred dynamic prop expressions reference another candidate var
    // so prop evaluation can never observe hoisted template wiring.
    for (const [name, decl] of candidates) {
      if (
        decl.kind !== "templateElement" ||
        !decl.deferredProps ||
        decl.deferredProps.length === 0
      ) {
        continue;
      }
      const propRefs = new Set<string>();
      for (const prop of decl.deferredProps) {
        collectCandidateRefs(prop.valueNode, candidateNames, propRefs);
      }
      if (propRefs.size > 0) {
        candidates.set(name, {
          varName: decl.varName,
          stmtIndex: decl.stmtIndex,
          stmt: decl.stmt,
          kind: "textLeafOnly",
          tagId: decl.tagId,
          tagLiteral: decl.tagLiteral,
          rawPropsExpr: decl.rawPropsExpr,
        });
      }
    }

    // 2. Scan remaining statements to absorb safe static `insertNode` wiring.
    const parentOf = new Map<string, string>();
    const childrenOf = new Map<string, AbsorbedChild[]>();
    const absorbedStmts = new Set<number>();
    const childrenLocked = new Set<string>();
    const escaped = new Set<string>();

    const isAncestor = (maybeAncestor: string, nodeName: string): boolean => {
      let cur: string | undefined = nodeName;
      while (cur !== undefined) {
        if (cur === maybeAncestor) return true;
        cur = parentOf.get(cur);
      }
      return false;
    };

    const lockSubtree = (name: string) => {
      const queue = [name];
      while (queue.length > 0) {
        const cur = queue.pop()!;
        escaped.add(cur);
        childrenLocked.add(cur);
        const kids = childrenOf.get(cur);
        if (kids) {
          for (const kid of kids) {
            if (kid.kind === "var" && !escaped.has(kid.varName)) {
              queue.push(kid.varName);
            }
          }
        }
      }
    };

    for (let i = declEnd; i < stmts.length; i++) {
      const stmt = stmts[i]!;
      if (stmt.type === "ExpressionStatement") {
        const insertNodeCall = isCallTo(stmt.expression, imports.insertNode);
        if (
          insertNodeCall &&
          Array.isArray(insertNodeCall.arguments) &&
          insertNodeCall.arguments.length === 2
        ) {
          const arg0 = unwrapParens(insertNodeCall.arguments[0]);
          const arg1 = unwrapParens(insertNodeCall.arguments[1]);
          if (arg0?.type === "Identifier" && typeof arg0.name === "string") {
            const parentName = arg0.name;
            const parent = candidates.get(parentName);
            if (
              parent &&
              parent.tagId !== undefined &&
              !CHILDLESS_TAG_IDS.has(parent.tagId) &&
              !childrenLocked.has(parentName) &&
              !escaped.has(parentName)
            ) {
              if (arg1?.type === "Identifier" && typeof arg1.name === "string") {
                const childName = arg1.name;
                const child = candidates.get(childName);
                if (
                  parent.kind === "templateElement" &&
                  child &&
                  (child.kind === "templateElement" || child.kind === "templateText") &&
                  !parentOf.has(childName) &&
                  !escaped.has(childName) &&
                  !isAncestor(childName, parentName)
                ) {
                  parentOf.set(childName, parentName);
                  let kids = childrenOf.get(parentName);
                  if (!kids) {
                    kids = [];
                    childrenOf.set(parentName, kids);
                  }
                  kids.push({ kind: "var", varName: childName, stmtIndex: i });
                  absorbedStmts.add(i);
                  continue;
                }
              }
              const inlineTextCall = isCallTo(arg1, imports.createTextNode);
              if (
                inlineTextCall &&
                Array.isArray(inlineTextCall.arguments) &&
                inlineTextCall.arguments.length === 1
              ) {
                const text = asTextLiteral(inlineTextCall.arguments[0]);
                if (text !== null) {
                  let kids = childrenOf.get(parentName);
                  if (parent.kind === "templateElement") {
                    if (!kids) {
                      kids = [];
                      childrenOf.set(parentName, kids);
                    }
                    kids.push({ kind: "inlineText", text, stmtIndex: i });
                    absorbedStmts.add(i);
                    continue;
                  }
                  if (parent.kind === "textLeafOnly" && (kids?.length ?? 0) === 0) {
                    childrenOf.set(parentName, [{ kind: "inlineText", text, stmtIndex: i }]);
                    childrenLocked.add(parentName);
                    absorbedStmts.add(i);
                    continue;
                  }
                }
              }
            }
          }
        }

        const insertCall = isCallTo(stmt.expression, imports.insert);
        if (insertCall && Array.isArray(insertCall.arguments) && insertCall.arguments.length >= 2) {
          const target = unwrapParens(insertCall.arguments[0]);
          if (
            target?.type === "Identifier" &&
            typeof target.name === "string" &&
            candidateNames.has(target.name)
          ) {
            childrenLocked.add(target.name);
          }
          const refsInValue = new Set<string>();
          collectCandidateRefs(insertCall.arguments[1], candidateNames, refsInValue);
          for (const ref of refsInValue) lockSubtree(ref);
          for (let a = 3; a < insertCall.arguments.length; a++) {
            const refs = new Set<string>();
            collectCandidateRefs(insertCall.arguments[a], candidateNames, refs);
            for (const ref of refs) lockSubtree(ref);
          }
          continue;
        }

        const setPropCall = isCallTo(stmt.expression, imports.setProp);
        if (
          setPropCall &&
          Array.isArray(setPropCall.arguments) &&
          setPropCall.arguments.length >= 2
        ) {
          const refs = new Set<string>();
          for (let a = 1; a < setPropCall.arguments.length; a++) {
            collectCandidateRefs(setPropCall.arguments[a], candidateNames, refs);
          }
          for (const ref of refs) lockSubtree(ref);
          continue;
        }

        const spreadCall = isCallTo(stmt.expression, imports.spread);
        if (spreadCall && Array.isArray(spreadCall.arguments) && spreadCall.arguments.length >= 2) {
          const target = unwrapParens(spreadCall.arguments[0]);
          const skipChildrenArg = unwrapParens(spreadCall.arguments[2]);
          const skipsChildren =
            skipChildrenArg?.type === "Literal" && skipChildrenArg.value === true;
          if (
            !skipsChildren &&
            target?.type === "Identifier" &&
            typeof target.name === "string" &&
            candidateNames.has(target.name)
          ) {
            childrenLocked.add(target.name);
          }
          const refs = new Set<string>();
          collectCandidateRefs(spreadCall.arguments[1], candidateNames, refs);
          for (const ref of refs) lockSubtree(ref);
          continue;
        }

        const effectCall = isCallTo(stmt.expression, imports.effect);
        if (effectCall) {
          const refs = new Set<string>();
          collectEscapesOutsideSetProp(effectCall, candidateNames, imports.setProp, refs);
          for (const ref of refs) lockSubtree(ref);
          continue;
        }
      }

      const refs = new Set<string>();
      collectCandidateRefs(stmt, candidateNames, refs);
      for (const ref of refs) lockSubtree(ref);
    }

    // 3. Identify variables still referenced by non-absorbed statements.
    const referencedVars = new Set<string>();
    for (let i = declStart; i < stmts.length; i++) {
      if (absorbedStmts.has(i)) continue;
      let isCandidateDeclStmt = false;
      for (const decl of candidates.values()) {
        if (decl.stmtIndex === i) {
          isCandidateDeclStmt = true;
          break;
        }
      }
      if (isCandidateDeclStmt) continue;
      collectCandidateRefs(stmts[i]!, candidateNames, referencedVars);
    }

    // 4. Plan folds for each tree root & textLeafOnly candidate.
    const stmtEdits: TextEdit[] = [];
    const foldedStmtIndices = new Set<number>();
    let anyFolded = false;
    let singlePureTemplateCall: string | null = null;
    let singlePureRootVar: string | null = null;

    for (const candidate of candidates.values()) {
      if (parentOf.has(candidate.varName)) continue;

      if (candidate.kind === "textLeafOnly") {
        const kids = childrenOf.get(candidate.varName);
        if (
          kids &&
          kids.length === 1 &&
          kids[0]!.kind === "inlineText" &&
          candidate.rawPropsExpr &&
          typeof candidate.rawPropsExpr.start === "number" &&
          typeof candidate.rawPropsExpr.end === "number" &&
          typeof candidate.stmt.start === "number" &&
          typeof candidate.stmt.end === "number"
        ) {
          const helper = ensureCreateElementWithTextName();
          const propsSource = source.slice(
            candidate.rawPropsExpr.start,
            candidate.rawPropsExpr.end,
          );
          stmtEdits.push({
            start: candidate.stmt.start,
            end: candidate.stmt.end,
            replacement: `var ${candidate.varName} = ${helper}(${JSON.stringify(candidate.tagLiteral)}, ${propsSource}, ${JSON.stringify(kids[0]!.text)});`,
          });
          foldedStmtIndices.add(candidate.stmtIndex);
          const childStmt = stmts[kids[0]!.stmtIndex]!;
          if (typeof childStmt.start === "number" && typeof childStmt.end === "number") {
            stmtEdits.push({ start: childStmt.start, end: childStmt.end, replacement: "" });
            foldedStmtIndices.add(kids[0]!.stmtIndex);
          }
          anyFolded = true;
          textLeafFusions += 1;
        }
        continue;
      }

      if (candidate.kind !== "templateElement") continue;

      // Build flat pre-order tree for this root.
      const nodes: StaticTemplateNode[] = [];
      const exposedIndices: number[] = [];
      const exposedVars: string[] = [];
      const treeMemberStmts: number[] = [];
      const declByStmt = new Map<number, CandidateDecl>();
      let totalDeferredProps = 0;
      let emitDeclIndex = candidate.stmtIndex;
      let allVarDecls = true;

      const visitVar = (varName: string, parentIdx: number) => {
        const decl = candidates.get(varName)!;
        const myIdx = nodes.length;
        treeMemberStmts.push(decl.stmtIndex);
        declByStmt.set(decl.stmtIndex, decl);
        if (decl.stmtIndex < emitDeclIndex) emitDeclIndex = decl.stmtIndex;
        if (decl.stmt.kind !== "var") allVarDecls = false;
        const deferredCount = decl.deferredProps?.length ?? 0;
        totalDeferredProps += deferredCount;
        if (decl.kind === "templateElement") {
          const node: StaticTemplateNode =
            decl.staticProps && decl.staticProps.length > 0
              ? { t: decl.tagId!, p: parentIdx, a: decl.staticProps }
              : { t: decl.tagId!, p: parentIdx };
          nodes.push(node);
        } else {
          nodes.push({ t: -1, p: parentIdx, x: decl.text! });
        }
        if (referencedVars.has(varName) || deferredCount > 0) {
          exposedIndices.push(myIdx);
          exposedVars.push(varName);
        }
        const kids = childrenOf.get(varName);
        if (kids) {
          for (const kid of kids) {
            treeMemberStmts.push(kid.stmtIndex);
            if (kid.kind === "var") {
              visitVar(kid.varName, myIdx);
            } else {
              nodes.push({ t: -1, p: myIdx, x: kid.text });
            }
          }
        }
      };

      visitVar(candidate.varName, -1);

      const worthFolding =
        nodes.length >= 2
          ? 1 + totalDeferredProps <= 2 * nodes.length - 1
          : totalDeferredProps === 0 && nodes[0]!.a !== undefined && nodes[0]!.a.length > 0;
      if (!worthFolding) {
        // Fall back to `createElementWithText` for a single element + inline static text with many dynamic props.
        const kids = childrenOf.get(candidate.varName);
        if (
          nodes.length === 2 &&
          kids &&
          kids.length === 1 &&
          kids[0]!.kind === "inlineText" &&
          candidate.rawPropsExpr &&
          typeof candidate.rawPropsExpr.start === "number" &&
          typeof candidate.rawPropsExpr.end === "number" &&
          typeof candidate.stmt.start === "number" &&
          typeof candidate.stmt.end === "number"
        ) {
          const helper = ensureCreateElementWithTextName();
          const propsSource = source.slice(
            candidate.rawPropsExpr.start,
            candidate.rawPropsExpr.end,
          );
          const kw = candidate.stmt.kind === "var" ? "var" : "const";
          stmtEdits.push({
            start: candidate.stmt.start,
            end: candidate.stmt.end,
            replacement: `${kw} ${candidate.varName} = ${helper}(${JSON.stringify(candidate.tagLiteral)}, ${propsSource}, ${JSON.stringify(kids[0]!.text)});`,
          });
          foldedStmtIndices.add(candidate.stmtIndex);
          const childStmt = stmts[kids[0]!.stmtIndex]!;
          if (typeof childStmt.start === "number" && typeof childStmt.end === "number") {
            stmtEdits.push({ start: childStmt.start, end: childStmt.end, replacement: "" });
            foldedStmtIndices.add(kids[0]!.stmtIndex);
          }
          anyFolded = true;
          textLeafFusions += 1;
        }
        continue;
      }

      if (exposedIndices.length === 0) {
        exposedIndices.push(0);
        exposedVars.push(candidate.varName);
      }

      const emitStmt = stmts[emitDeclIndex]!;
      if (typeof emitStmt.start !== "number" || typeof emitStmt.end !== "number") continue;

      const tplVar = registerTemplate({ n: nodes, e: exposedIndices });
      const instFn = ensureInstantiateName();
      const declKeyword = allVarDecls ? "var" : "const";

      const callExpr = `${instFn}(${tplVar})`;
      const declReplacement =
        exposedVars.length === 1
          ? `${declKeyword} ${exposedVars[0]} = ${callExpr};`
          : `${declKeyword} [${exposedVars.join(", ")}] = ${callExpr};`;

      const renderDeferred = (decl: CandidateDecl | undefined): string => {
        if (!decl?.deferredProps || decl.deferredProps.length === 0) return "";
        const fn = ensureSetPropName();
        return decl.deferredProps
          .map(
            prop =>
              `${fn}(${decl.varName}, ${JSON.stringify(prop.key)}, ${source.slice(prop.valueNode.start!, prop.valueNode.end!)});`,
          )
          .join(" ");
      };

      for (const stmtIdx of treeMemberStmts) {
        foldedStmtIndices.add(stmtIdx);
        const memberStmt = stmts[stmtIdx]!;
        if (typeof memberStmt.start !== "number" || typeof memberStmt.end !== "number") continue;
        const deferred = renderDeferred(declByStmt.get(stmtIdx));
        if (stmtIdx === emitDeclIndex) {
          stmtEdits.push({
            start: memberStmt.start,
            end: memberStmt.end,
            replacement: deferred.length > 0 ? `${declReplacement} ${deferred}` : declReplacement,
          });
        } else {
          stmtEdits.push({
            start: memberStmt.start,
            end: memberStmt.end,
            replacement: deferred,
          });
        }
      }
      if (
        totalDeferredProps === 0 &&
        exposedVars.length === 1 &&
        exposedVars[0] === candidate.varName
      ) {
        singlePureTemplateCall = callExpr;
        singlePureRootVar = candidate.varName;
      } else {
        singlePureTemplateCall = null;
        singlePureRootVar = null;
      }
      anyFolded = true;
      templateCount += 1;
    }

    if (!anyFolded) return false;

    // If an IIFE consists solely of one pure template + `return rootVar;`, replace the whole IIFE.
    if (
      iifeCallNode !== null &&
      typeof iifeCallNode.start === "number" &&
      typeof iifeCallNode.end === "number" &&
      declStart === 0 &&
      singlePureTemplateCall !== null &&
      singlePureRootVar !== null &&
      foldedStmtIndices.size === stmts.length - 1
    ) {
      const lastStmt = stmts[stmts.length - 1]!;
      if (
        !foldedStmtIndices.has(stmts.length - 1) &&
        lastStmt.type === "ReturnStatement" &&
        isAstNode(lastStmt.argument) &&
        lastStmt.argument.type === "Identifier" &&
        lastStmt.argument.name === singlePureRootVar
      ) {
        edits.push({
          start: iifeCallNode.start,
          end: iifeCallNode.end,
          replacement: singlePureTemplateCall,
        });
        foldedRanges.push({ start: iifeCallNode.start, end: iifeCallNode.end });
        return true;
      }
    }

    for (const edit of stmtEdits) {
      edits.push(edit);
      foldedRanges.push({ start: edit.start, end: edit.end });
    }
    return true;
  };

  const tryFoldIife = (callNode: AstNode): boolean => {
    if (
      typeof callNode.start !== "number" ||
      typeof callNode.end !== "number" ||
      overlapsFolded(callNode.start, callNode.end) ||
      !Array.isArray(callNode.arguments) ||
      callNode.arguments.length !== 0
    ) {
      return false;
    }
    const fn = unwrapParens(callNode.callee);
    if (
      !fn ||
      fn.type !== "ArrowFunctionExpression" ||
      fn.async === true ||
      !Array.isArray(fn.params) ||
      fn.params.length !== 0 ||
      !isAstNode(fn.body) ||
      fn.body.type !== "BlockStatement" ||
      !Array.isArray(fn.body.body)
    ) {
      return false;
    }
    return tryFoldBlock(fn.body.body as AstNode[], callNode, fn);
  };

  // Walk AST top-down so outer IIFEs and function/block bodies fold before checking standalone calls.
  const walk = (node: unknown, parentFn: AstNode | null = null) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) {
      for (const item of node) walk(item, null);
      return;
    }
    const ast = node as AstNode;
    if (
      ast.type === "FunctionDeclaration" ||
      ast.type === "FunctionExpression" ||
      ast.type === "ArrowFunctionExpression"
    ) {
      if (isAstNode(ast.body) && ast.body.type === "BlockStatement") {
        walk(ast.body, ast);
        return;
      }
    }
    if (ast.type === "BlockStatement" && Array.isArray(ast.body)) {
      const stmts = ast.body as AstNode[];
      tryFoldBlock(stmts, null, parentFn);
      for (const stmt of stmts) {
        if (
          typeof stmt.start === "number" &&
          typeof stmt.end === "number" &&
          overlapsFolded(stmt.start, stmt.end)
        ) {
          continue;
        }
        walk(stmt, null);
      }
      return;
    }
    if (ast.type === "CallExpression") {
      if (tryFoldIife(ast)) {
        const fn = unwrapParens(ast.callee);
        if (fn && isAstNode(fn.body) && Array.isArray(fn.body.body)) {
          for (const stmt of fn.body.body as AstNode[]) {
            if (
              typeof stmt.start === "number" &&
              typeof stmt.end === "number" &&
              overlapsFolded(stmt.start, stmt.end)
            ) {
              continue;
            }
            walk(stmt, null);
          }
        }
        return;
      }
      // Standalone createElement("tag", { ...staticLiteralProps }) outside folded blocks.
      const elCall = isCallTo(ast, imports.createElement);
      if (
        elCall &&
        typeof elCall.start === "number" &&
        typeof elCall.end === "number" &&
        !overlapsFolded(elCall.start, elCall.end) &&
        Array.isArray(elCall.arguments) &&
        elCall.arguments.length === 2
      ) {
        const tag = asStringLiteral(elCall.arguments[0]);
        const tagId = tag !== null ? TAG_IDS[tag] : undefined;
        if (tag !== null && tagId !== undefined) {
          const parsedProps = extractStaticProps(elCall.arguments[1]);
          if (parsedProps.ok && parsedProps.props.length > 0) {
            const tplVar = registerTemplate({
              n: [{ t: tagId, p: -1, a: parsedProps.props }],
              e: [0],
            });
            const instFn = ensureInstantiateName();
            edits.push({
              start: elCall.start,
              end: elCall.end,
              replacement: `${instFn}(${tplVar})`,
            });
            foldedRanges.push({ start: elCall.start, end: elCall.end });
            templateCount += 1;
            return;
          }
        }
      }
    }
    for (const [key, value] of Object.entries(ast)) {
      if (key === "type" || key === "start" || key === "end") continue;
      if (value && typeof value === "object") walk(value, null);
    }
  };

  walk(program);
  if (edits.length === 0) return null;

  const headerLines: string[] = [];
  const importParts: string[] = [];
  if (needImportInstantiate && instantiateName !== null) {
    importParts.push(`instantiateTemplate as ${instantiateName}`);
  }
  if (needImportTextLeaf && createElementWithTextName !== null) {
    importParts.push(`createElementWithText as ${createElementWithTextName}`);
  }
  if (needImportSetProp && setPropName !== null) {
    importParts.push(`setProp as ${setPropName}`);
  }
  if (importParts.length > 0) {
    headerLines.push(`import { ${importParts.join(", ")} } from "${RENDERER_MODULE}";`);
  }
  for (const decl of templateDecls) {
    headerLines.push(decl);
  }
  const header = headerLines.length > 0 ? `${headerLines.join("\n")}\n` : "";

  const { code, map } = applyEditsWithSourceMap(source, filename, header, edits);
  return { code, map, templateCount, textLeafFusions };
}

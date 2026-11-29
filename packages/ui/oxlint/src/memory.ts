import {
  enclosingCallbackArgument,
  enclosingFunction,
  isFunctionNode,
  isIife,
  parentOf,
  unwrapExpr,
  type AstNode,
  type CallExpressionNode,
  type FunctionNode,
  type OxlintRule,
} from "./ast.js";
import { buildScopeIndex, resolveBinding, type Binding, type ScopeIndex } from "./scope.js";

declare const Buffer: { byteLength(value: string, encoding: "utf8"): number };

const MAX_STRING_BYTES = 128 * 1024;
const MAX_ARRAY_ELEMENTS = 2000;

const EVENT_HANDLER_NAME = /^on[A-Z]/;

const SOLID_SOURCES = { "@hewel/zgui": true, "#solid": true } as const;
const DISPOSABLE_SOURCES = { "@hewel/zgui": true, "@hewel/zgui-services": true } as const;
const DISPOSABLES = {
  connectUnixSocket: true,
  openEventStream: true,
  connectWebSocket: true,
  watchDirectory: true,
  watchSystemDirectory: true,
  watchVolumes: true,
  openDatabase: true,
  openKvStore: true,
  spawnWorker: true,
  observeGeometry: true,
  trapFocus: true,
  lockScroll: true,
  registerDismissLayer: true,
};

function identifierBinding(node: AstNode | null | undefined, scopes: ScopeIndex): Binding | null {
  return node?.type === "Identifier" ? resolveBinding(scopes.getScope(node), node.name) : null;
}

function importedCallee(
  call: CallExpressionNode,
  scopes: ScopeIndex,
  sources: Record<string, true>,
) {
  const callee = unwrapExpr(call.callee);
  if (callee?.type === "Identifier") {
    const binding = identifierBinding(callee, scopes);
    return binding?.kind === "import" && Object.hasOwn(sources, binding.source)
      ? binding.imported
      : null;
  }
  if (callee?.type !== "MemberExpression" || callee.object.type !== "Identifier") return null;
  const binding = resolveBinding(scopes.getScope(callee), callee.object.name);
  if (binding?.kind !== "namespace" || !Object.hasOwn(sources, binding.source)) return null;
  if (!callee.computed && callee.property.type === "Identifier") return callee.property.name;
  if (
    callee.computed &&
    callee.property.type === "Literal" &&
    typeof callee.property.value === "string"
  ) {
    return callee.property.value;
  }
  return null;
}

function isEffect(call: CallExpressionNode, scopes: ScopeIndex): boolean {
  const name = importedCallee(call, scopes, SOLID_SOURCES);
  return name === "createEffect" || name === "createRenderEffect";
}

function callbackOwner(
  call: CallExpressionNode,
  fn: FunctionNode,
  scopes: ScopeIndex,
): "owned" | "ownerless" | null {
  switch (importedCallee(call, scopes, SOLID_SOURCES)) {
    case "createRoot":
    case "renderApp":
    case "renderShell":
    case "createMemo":
      return unwrapExpr(call.arguments[0]) === fn ? "owned" : null;
    case "runWithOwner":
      return unwrapExpr(call.arguments[1]) === fn ? "owned" : null;
    case "createEffect":
    case "createRenderEffect":
      if (unwrapExpr(call.arguments[0]) === fn) return "owned";
      return unwrapExpr(call.arguments[1]) === fn ? "ownerless" : null;
    default:
      return null;
  }
}

function discardsResult(call: CallExpressionNode): boolean {
  let child: AstNode = call;
  for (let cur = parentOf(child); cur; child = cur, cur = parentOf(cur)) {
    if (cur.type === "ExpressionStatement") return true;
    if (cur.type === "SequenceExpression") {
      if (cur.expressions.at(-1) !== child) return true;
      continue;
    }
    if (
      cur.type === "AwaitExpression" ||
      cur.type === "ChainExpression" ||
      unwrapExpr(cur) !== cur
    ) {
      continue;
    }
    break;
  }
  return false;
}

export const noUnownedDisposableCall: OxlintRule = {
  meta: {
    type: "problem",
    docs: { description: "Do not discard disposable handles in ownerless callbacks" },
    schema: [],
  },
  create(context) {
    let scopes: ScopeIndex | undefined;
    const yielded = new WeakSet<AstNode>();
    const eventBindings = new Set<Binding>();
    const eventFunctions = new WeakSet<AstNode>();
    const calls: { node: CallExpressionNode; afterYield: boolean }[] = [];
    const scopeIndex = () => (scopes ??= buildScopeIndex(context.sourceCode.ast));
    const registerEvent = (value: AstNode | null | undefined) => {
      const expr = unwrapExpr(value);
      if (!expr) return;
      if (isFunctionNode(expr)) eventFunctions.add(expr);
      else if (expr.type === "Identifier") {
        const binding = identifierBinding(expr, scopeIndex());
        if (binding && !binding.mutated) eventBindings.add(binding);
      } else if (expr.type === "ArrayExpression") {
        for (const element of expr.elements) registerEvent(element);
      } else if (expr.type === "ConditionalExpression") {
        registerEvent(expr.consequent);
        registerEvent(expr.alternate);
      } else if (expr.type === "LogicalExpression") {
        registerEvent(expr.left);
        registerEvent(expr.right);
      }
    };
    const markYield = (node: AstNode) => {
      if (!enclosingFunction(node)?.async) return;
      // Only mark ancestors whose later children definitely follow this suspension.
      let child: AstNode = node;
      for (let cur = parentOf(child); cur; child = cur, cur = parentOf(cur)) {
        if (isFunctionNode(cur)) break;
        if (
          cur.type === "BlockStatement" ||
          cur.type === "SwitchCase" ||
          cur.type === "SequenceExpression"
        ) {
          yielded.add(cur);
        }
        if (
          ((cur.type === "IfStatement" || cur.type === "ConditionalExpression") &&
            child !== cur.test) ||
          (cur.type === "LogicalExpression" && child === cur.right) ||
          cur.type === "ChainExpression" ||
          cur.type === "TryStatement" ||
          cur.type === "SwitchStatement" ||
          cur.type === "WhileStatement" ||
          cur.type === "DoWhileStatement" ||
          cur.type === "ForStatement" ||
          cur.type === "ForInStatement" ||
          cur.type === "ForOfStatement"
        ) {
          break;
        }
      }
    };
    const isOwnerless = (node: AstNode) => {
      const index = scopeIndex();
      for (let cur = parentOf(node); cur; cur = parentOf(cur)) {
        if (!isFunctionNode(cur)) continue;
        if (eventFunctions.has(cur)) return true;
        const parent = expressionParent(cur);
        const binding =
          cur.type === "FunctionDeclaration" && cur.id
            ? resolveBinding(index.getScope(cur), cur.id.name)
            : parent?.type === "VariableDeclarator"
              ? identifierBinding(parent.id, index)
              : null;
        if (binding && eventBindings.has(binding)) return true;
        if (
          parent?.type === "CallExpression" &&
          parent.arguments.some(arg => unwrapExpr(arg) === cur)
        ) {
          const owner = callbackOwner(parent, cur, index);
          if (owner !== null) return owner === "ownerless";
          continue;
        }
        if (!isIife(cur)) return false;
      }
      return false;
    };
    return {
      "AwaitExpression:exit": markYield,
      ForOfStatement(node) {
        if (node.await && enclosingFunction(node)?.async) yielded.add(node.body);
      },
      "ForOfStatement:exit"(node) {
        if (node.await) markYield(node);
      },
      JSXAttribute(node) {
        const { name } = node;
        const isEvent =
          name.type === "JSXNamespacedName"
            ? name.namespace.name === "on"
            : EVENT_HANDLER_NAME.test(name.name);
        if (!isEvent) return;
        if (node.value?.type === "JSXExpressionContainer") registerEvent(node.value.expression);
      },
      Property(node) {
        const key = node.key;
        const name =
          !node.computed && key.type === "Identifier"
            ? key.name
            : key.type === "Literal" && typeof key.value === "string"
              ? key.value
              : null;
        if (node.kind === "init" && name && EVENT_HANDLER_NAME.test(name))
          registerEvent(node.value);
      },
      CallExpression(node) {
        if (!discardsResult(node)) return;
        const index = scopeIndex();
        const name = importedCallee(node, index, DISPOSABLE_SOURCES);
        if (!name || !Object.hasOwn(DISPOSABLES, name)) return;
        let afterYield = false;
        for (let cur = parentOf(node); cur; cur = parentOf(cur)) {
          if (yielded.has(cur)) {
            afterYield = true;
            break;
          }
          if (isFunctionNode(cur)) {
            const parent = expressionParent(cur);
            if (
              parent?.type === "CallExpression" &&
              callbackOwner(parent, cur, index) === "owned"
            ) {
              break;
            }
            if (!isIife(cur) && parent?.type !== "CallExpression") break;
          }
        }
        calls.push({ node, afterYield });
      },
      "Program:exit"() {
        for (const { node, afterYield } of calls) {
          if (!afterYield && !isOwnerless(node)) continue;
          const name = importedCallee(node, scopeIndex(), DISPOSABLE_SOURCES);
          context.report({
            node,
            message: `Do not discard the result of ${name}(): getOwner() === null here, so automatic onCleanup does not run. Retain the handle or cleanup function and explicitly close or dispose it, or register it in an owned scope.`,
          });
        }
      },
    };
  },
};

export const noOversizedInlineLiteral: OxlintRule = {
  meta: {
    type: "problem",
    docs: { description: "Limit the size of inline static payloads" },
    schema: [],
  },
  create(context) {
    const guidance =
      "Move large static payloads to assets/ and read them via @hewel/zgui-services.";
    const checkString = (node: AstNode, value: string) => {
      if (Buffer.byteLength(value, "utf8") > MAX_STRING_BYTES) {
        context.report({ node, message: `Inline string exceeds 128 KiB in UTF-8. ${guidance}` });
      }
    };
    return {
      Literal(node) {
        if (typeof node.value === "string") checkString(node, node.value);
      },
      TemplateLiteral(node) {
        if (node.expressions.length !== 0) return;
        const value = node.quasis[0]?.value;
        if (value) checkString(node, value.cooked ?? value.raw);
      },
      ArrayExpression(node) {
        if (node.elements.length > MAX_ARRAY_ELEMENTS) {
          context.report({ node, message: `Inline array exceeds 2,000 elements. ${guidance}` });
        }
      },
    };
  },
};

function expressionParent(node: AstNode): AstNode | null {
  let parent = parentOf(node);
  while (parent && unwrapExpr(parent) === node) parent = parentOf(parent);
  return parent;
}

interface EffectAppend {
  accessor: Binding;
  name: string;
  call: CallExpressionNode;
}

function exitsCallback(node: AstNode | null | undefined): boolean {
  if (!node) return false;
  if (node.type === "ReturnStatement" || node.type === "ThrowStatement") return true;
  if (node.type === "BlockStatement") return exitsCallback(node.body.at(-1));
  return (
    node.type === "IfStatement" && exitsCallback(node.consequent) && exitsCallback(node.alternate)
  );
}

function hasAppendBound(
  array: AstNode,
  accessor: Binding,
  prev: Binding | null,
  scopes: ScopeIndex,
): boolean {
  const isLength = (node: AstNode | null | undefined, seen = new Set<Binding>()): boolean => {
    const expr = unwrapExpr(node);
    if (expr?.type !== "MemberExpression") {
      const binding = identifierBinding(expr, scopes);
      if (binding?.kind !== "const" || binding.mutated || seen.has(binding)) return false;
      seen.add(binding);
      return isLength(binding.init, seen);
    }
    if (
      !(
        (!expr.computed &&
          expr.property.type === "Identifier" &&
          expr.property.name === "length") ||
        (expr.computed && expr.property.type === "Literal" && expr.property.value === "length")
      )
    ) {
      return false;
    }
    const object = unwrapExpr(expr.object);
    if (prev && identifierBinding(object, scopes) === prev && !prev.mutated) return true;
    return (
      object?.type === "CallExpression" &&
      identifierBinding(unwrapExpr(object.callee), scopes) === accessor
    );
  };
  const finiteLimit = (node: AstNode | null | undefined, seen = new Set<Binding>()): boolean => {
    const expr = unwrapExpr(node);
    if (expr?.type === "Literal")
      return typeof expr.value === "number" && Number.isFinite(expr.value);
    if (expr?.type === "UnaryExpression" && (expr.operator === "+" || expr.operator === "-")) {
      return finiteLimit(expr.argument, seen);
    }
    const binding = identifierBinding(expr, scopes);
    if (binding?.kind !== "const" || binding.mutated || seen.has(binding)) return false;
    seen.add(binding);
    return finiteLimit(binding.init, seen);
  };
  const bounds = (node: AstNode, truthy: boolean): boolean => {
    const expr = unwrapExpr(node);
    if (!expr) return false;
    if (expr.type === "UnaryExpression" && expr.operator === "!")
      return bounds(expr.argument, !truthy);
    if (expr.type === "LogicalExpression" && expr.operator !== "??") {
      // &&-true / ||-false guarantee both operands; the other paths guarantee neither.
      const both = (expr.operator === "&&") === truthy;
      return both
        ? bounds(expr.left, truthy) || bounds(expr.right, truthy)
        : bounds(expr.left, truthy) && bounds(expr.right, truthy);
    }
    if (expr.type !== "BinaryExpression") return false;
    const leftLength = isLength(expr.left) && finiteLimit(expr.right);
    const rightLength = isLength(expr.right) && finiteLimit(expr.left);
    if (!leftLength && !rightLength) return false;
    if (expr.operator === "===" || expr.operator === "==") return truthy;
    if (expr.operator === "!==" || expr.operator === "!=") return !truthy;
    if (leftLength) {
      return truthy
        ? expr.operator === "<" || expr.operator === "<="
        : expr.operator === ">" || expr.operator === ">=";
    }
    return truthy
      ? expr.operator === ">" || expr.operator === ">="
      : expr.operator === "<" || expr.operator === "<=";
  };
  let child = array;
  for (let parent = parentOf(child); parent; child = parent, parent = parentOf(parent)) {
    if (
      (parent.type === "IfStatement" || parent.type === "ConditionalExpression") &&
      child !== parent.test &&
      bounds(parent.test, child === parent.consequent)
    ) {
      return true;
    }
    if (
      parent.type === "LogicalExpression" &&
      child === parent.right &&
      parent.operator !== "??" &&
      bounds(parent.left, parent.operator === "&&")
    ) {
      return true;
    }
    if (parent.type === "BlockStatement") {
      for (const statement of parent.body) {
        if (statement === child) break;
        if (
          statement.type === "IfStatement" &&
          ((exitsCallback(statement.consequent) && bounds(statement.test, false)) ||
            (exitsCallback(statement.alternate) && bounds(statement.test, true)))
        ) {
          return true;
        }
      }
    }
    if (isFunctionNode(parent)) {
      // A setter's functional updater runs synchronously in the effect's branch.
      const call = expressionParent(parent);
      if (call?.type !== "CallExpression" || unwrapExpr(call.arguments[0]) !== parent) break;
      const setter = identifierBinding(unwrapExpr(call.callee), scopes);
      if (setter?.kind !== "tuple" || setter.index !== 1) break;
    }
  }
  return false;
}

function growingArray(node: AstNode, scopes: ScopeIndex): EffectAppend | null {
  if (node.type !== "ArrayExpression" || node.elements.length < 2) return null;
  let expression: AstNode = node;
  let parent = expressionParent(expression);
  while (
    (parent?.type === "ConditionalExpression" && expression !== unwrapExpr(parent.test)) ||
    (parent?.type === "LogicalExpression" && expression === unwrapExpr(parent.right))
  ) {
    expression = parent;
    parent = expressionParent(expression);
  }
  let updater: FunctionNode | null = null;
  if (parent && isFunctionNode(parent)) updater = parent;
  if (parent?.type === "ReturnStatement") updater = enclosingFunction(parent);
  if (updater) parent = expressionParent(updater);
  if (
    parent?.type !== "CallExpression" ||
    unwrapExpr(parent.arguments[0]) !== (updater ?? expression)
  ) {
    return null;
  }
  const setter = identifierBinding(unwrapExpr(parent.callee), scopes);
  if (setter?.kind !== "tuple" || setter.index !== 1 || setter.mutated) return null;
  const accessor = resolveBinding(setter.scope, setter.accessor);
  if (accessor?.kind !== "tuple" || accessor.index !== 0 || accessor.mutated) return null;
  const init = unwrapExpr(setter.init);
  if (
    init?.type !== "CallExpression" ||
    importedCallee(init, scopes, SOLID_SOURCES) !== "createSignal"
  ) {
    return null;
  }
  const prev = identifierBinding(updater?.params[0], scopes);
  const grows = node.elements.some(element => {
    if (element?.type !== "SpreadElement") return false;
    const spread = unwrapExpr(element.argument);
    return (
      (prev && !prev.mutated && identifierBinding(spread, scopes) === prev) ||
      (spread?.type === "CallExpression" &&
        identifierBinding(unwrapExpr(spread.callee), scopes) === accessor)
    );
  });
  return grows && !hasAppendBound(node, accessor, prev, scopes)
    ? { accessor, name: setter.accessor, call: parent }
    : null;
}

export const noUnboundedEffectAppend: OxlintRule = {
  meta: {
    type: "problem",
    docs: { description: "Bound array appends when a reactive effect tracks the same signal" },
    schema: [],
  },
  create(context) {
    type EffectState = { reads: Set<Binding>; appends: EffectAppend[] };
    const effects = new WeakMap<CallExpressionNode, EffectState>();
    let scopes: ScopeIndex | undefined;
    let hasSolidImports = false;
    const effectState = (node: AstNode, read: boolean, index: ScopeIndex) => {
      const effect = enclosingCallbackArgument(node);
      if (
        !effect ||
        effect.fn.async ||
        effect.index > (read ? 0 : 1) ||
        !isEffect(effect.call, index)
      ) {
        return null;
      }
      let state = effects.get(effect.call);
      if (!state) {
        state = { reads: new Set(), appends: [] };
        effects.set(effect.call, state);
      }
      return state;
    };
    return {
      Program(node) {
        hasSolidImports = node.body.some(
          stmt =>
            stmt.type === "ImportDeclaration" &&
            typeof stmt.source.value === "string" &&
            Object.hasOwn(SOLID_SOURCES, stmt.source.value),
        );
      },
      CallExpression(node) {
        if (!hasSolidImports) return;
        scopes ??= buildScopeIndex(context.sourceCode.ast);
        if (node.arguments.length >= 2 && isEffect(node, scopes)) {
          const dependencies = unwrapExpr(node.arguments[0]);
          const accessors =
            dependencies?.type === "ArrayExpression" ? dependencies.elements : [dependencies];
          const state = effects.get(node) ?? { reads: new Set<Binding>(), appends: [] };
          for (const dependency of accessors) {
            const binding = identifierBinding(unwrapExpr(dependency), scopes);
            if (binding?.kind === "tuple" && binding.index === 0 && !binding.mutated) {
              state.reads.add(binding);
            }
          }
          effects.set(node, state);
        }
        const callee = unwrapExpr(node.callee);
        if (callee?.type !== "Identifier") return;
        const binding = identifierBinding(callee, scopes);
        if (binding?.kind === "tuple" && binding.index === 0) {
          effectState(node, true, scopes)?.reads.add(binding);
        }
      },
      ArrayExpression(node) {
        if (!hasSolidImports || node.elements.length < 2) return;
        if (!node.elements.some(element => element?.type === "SpreadElement")) return;
        scopes ??= buildScopeIndex(context.sourceCode.ast);
        const append = growingArray(node, scopes);
        if (append) effectState(append.call, false, scopes)?.appends.push(append);
      },
      "CallExpression:exit"(node) {
        const state = effects.get(node);
        if (!state) return;
        const reported = new Set<CallExpressionNode>();
        for (const { call, accessor, name } of state.appends) {
          if (!state.reads.has(accessor) || reported.has(call)) continue;
          reported.add(call);
          context.report({
            node: call,
            message: `This effect tracks ${name}() and appends to its array without a bound. Use .slice(...) to cap the retained items.`,
          });
        }
      },
    };
  },
};

import {
  commentLines,
  enclosingCallbackArgument,
  enclosingRefCallback,
  findObjectGetterInSpread,
  getAllComments,
  isModuleTopLevel,
  parentOf,
  type AstComment,
  type AstNode,
  type OxlintPlugin,
  type OxlintRule,
} from "./ast.js";
import {
  noOversizedInlineLiteral,
  noUnboundedEffectAppend,
  noUnownedDisposableCall,
} from "./memory.js";
import { scopeFor } from "./scope.js";
import { classifyStyleAttribute, extractStaticString } from "./style-analysis.js";

const SUPPRESSION_PATTERN = /\b(?:oxlint|eslint)-disable(?:-next-line|-line)?\b/;
const INTERNAL_PACKAGE_SRC = /(?:^|\/)packages\/[^/]+\/src(?:\/|$)/;
const MAX_COMMENT_LINES = 6;

function isForbiddenSolidSource(value: string): boolean {
  return (
    value === "solid-js" ||
    value.startsWith("solid-js/") ||
    value === "@solidjs/web" ||
    value.startsWith("@solidjs/web/") ||
    value === "@solidjs/signals" ||
    value.startsWith("@solidjs/signals/") ||
    value === "@solidjs/universal" ||
    value.startsWith("@solidjs/universal/")
  );
}

const rules: Record<string, OxlintRule> = {
  "no-direct-bridge": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow direct globalThis.__zgui bridge access outside host/runtime internals",
      },
      schema: [],
    },
    create(context) {
      const message =
        "Do not access globalThis.__zgui directly. Import typed SDK helpers from @hewel/zgui (mountStylesheet, createPortal, focus, registerDismissLayer, lockScroll, trapFocus) or packages/ui/src/components/shared.ts.";
      return {
        MemberExpression(node) {
          const prop = node.property;
          const isBridgeProp =
            (!node.computed && prop?.type === "Identifier" && prop.name === "__zgui") ||
            (node.computed && prop?.type === "Literal" && prop.value === "__zgui");
          if (isBridgeProp) context.report({ node, message });
        },
        Identifier(node) {
          if (node.name !== "__zgui") return;
          const parent = parentOf(node);
          if (parent?.type === "MemberExpression" && !parent.computed && parent.property === node) {
            return;
          }
          context.report({ node, message });
        },
      };
    },
  },

  "no-raw-insert-or-provider": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow raw Solid universal insert() and direct Context provider invocations",
      },
      schema: [],
    },
    create(context) {
      const providerMessage =
        "Do not invoke Context providers directly; use provide() from shared.ts so children stay wrapped in a getter under the provider owner.";
      return {
        CallExpression(node) {
          const scopes = scopeFor(context);
          if (scopes.resolveCall(node)?.contract.role === "raw-insert") {
            context.report({
              node,
              message:
                "Do not call raw Solid universal insert(...) directly; use append() or slot() from shared.ts with an explicit marker so independent siblings stay isolated.",
            });
            return;
          }
          if (scopes.isContextProvider(node.callee)) {
            context.report({ node, message: providerMessage });
          }
        },
        JSXOpeningElement(node) {
          if (
            scopeFor(context).isContextProvider(node.name) &&
            node.attributes.some(
              attr =>
                attr.type === "JSXAttribute" &&
                attr.name?.type === "JSXIdentifier" &&
                attr.name.name === "children",
            )
          ) {
            context.report({
              node,
              message:
                "Do not pass an explicit children prop to a Context provider in JSX; place JSX children inside the element or use provide().",
            });
          }
        },
      };
    },
  },

  "no-unthemed-primitives-with-components": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow importing unthemed Button/TextField/TextArea alongside @hewel/zgui/components",
      },
      schema: [],
    },
    create(context) {
      return {
        Program(program) {
          const scopes = scopeFor(context);
          const filename = (context.filename ?? "").replace(/\\/g, "/");
          const inComponentsDir =
            filename.includes("/packages/ui/src/components/") ||
            filename.startsWith("packages/ui/src/components/");
          const imports = program.body.filter(stmt => stmt.type === "ImportDeclaration");
          const usesComponents = imports.some(
            decl => scopes.resolveSource(decl.source.value) === "@hewel/zgui/components",
          );
          if (!usesComponents && !inComponentsDir) return;
          for (const decl of imports) {
            if (decl.importKind === "type") continue;
            for (const spec of decl.specifiers) {
              if (spec.type !== "ImportSpecifier" || spec.importKind === "type") continue;
              const resolved = scopes.resolveImport(spec);
              if (
                resolved?.source === "@hewel/zgui" &&
                resolved.contract.role === "unthemed-primitive"
              ) {
                context.report({
                  node: spec,
                  message: `Import themed ${resolved.name} from @hewel/zgui/components instead of unthemed @hewel/zgui when using components.`,
                });
              }
            }
          }
        },
      };
    },
  },

  "no-internal-package-imports": {
    meta: {
      type: "problem",
      docs: { description: "Disallow reaching into packages/*/src from apps or public code" },
      schema: [],
    },
    create(context) {
      const checkSource = (node: { source?: AstNode | null }) => {
        const source = node.source;
        if (!source || source.type !== "Literal" || typeof source.value !== "string") return;
        if (INTERNAL_PACKAGE_SRC.test(source.value)) {
          context.report({
            node: source,
            message:
              "Do not import internal files from packages/*/src; import from public package entry points (@hewel/zgui, @hewel/zgui/components, @hewel/zgui-services).",
          });
        }
      };
      return {
        ImportDeclaration: checkSource,
        ExportNamedDeclaration: checkSource,
        ExportAllDeclaration: checkSource,
      };
    },
  },

  "no-cleanup-in-ref": {
    meta: {
      type: "problem",
      docs: {
        description: "Disallow calling owner-scoped cleanup helpers inside JSX ref callbacks",
      },
      schema: [],
    },
    create(context) {
      return {
        CallExpression(node) {
          const resolved = scopeFor(context).resolveCall(node);
          if (!resolved || resolved.contract.ownerCleanup === "none") return;
          if (!enclosingRefCallback(node)) return;
          context.report({
            node,
            message: `Do not call owner-scoped helper ${resolved.name}() inside a JSX ref callback; Solid 2.0.1 dev mode throws [CLEANUP_IN_FORBIDDEN_SCOPE]. Register it in the component body. For node-bound helpers, store the node in a signal (const [node, setNode] = createSignal<NativeNode | null>(null)), pass ref={setNode}, and use the accessor or a createEffect with a returned disposer.`,
          });
        },
      };
    },
  },

  "no-cleanup-in-forbidden-scope": {
    meta: {
      type: "problem",
      docs: {
        description: "Disallow Solid owner cleanup in callbacks that cannot register it",
      },
      schema: [],
    },
    create(context) {
      return {
        CallExpression(node) {
          const scopes = scopeFor(context);
          const resolved = scopes.resolveCall(node);
          if (!resolved || resolved.contract.ownerCleanup === "none") return;
          const scope = enclosingCallbackArgument(node);
          if (!scope) return;
          const outer = scopes.resolveCall(scope.call);
          const policy = outer?.contract.callbacks?.[scope.index];
          if (policy === "forbid-cleanup" && outer) {
            context.report({
              node,
              message: `Do not call ${resolved.name}() inside ${outer.name}(); Solid 2.0 dev mode throws [CLEANUP_IN_FORBIDDEN_SCOPE]. Register owner-scoped subscriptions in the component body or return an explicit cleanup function without calling onCleanup().`,
            });
          } else if (
            policy === "ownerless" &&
            outer &&
            resolved.contract.ownerCleanup === "required"
          ) {
            const guidance =
              resolved.name === "onCleanup"
                ? "Return a cleanup function from apply instead."
                : "Move it to an owned scope or return a cleanup function from apply instead.";
            context.report({
              node,
              message: `Do not call ${resolved.name}() inside the ${outer.name}() apply callback; Solid 2.0 runs apply with getOwner() === null [NO_OWNER_CLEANUP]. ${guidance}`,
            });
          }
        },
      };
    },
  },

  "no-unowned-disposable-call": noUnownedDisposableCall,
  "no-oversized-inline-literal": noOversizedInlineLiteral,
  "no-unbounded-effect-append": noUnboundedEffectAppend,

  "no-top-level-service-call": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow calling preflight-forbidden host runtime APIs at module top level before mount()",
      },
      schema: [],
    },
    create(context) {
      return {
        CallExpression(node) {
          if (!isModuleTopLevel(node)) return;
          const resolved = scopeFor(context).resolveCall(node);
          if (!resolved || resolved.contract.preflight !== "forbid") return;
          context.report({
            node,
            message: `Do not call ${resolved.source} runtime API ${resolved.name}() at module top level before mount(); preflight evaluation forbids host service side effects. Call ${resolved.name}() inside mount() or a component/effect body.`,
          });
        },
      };
    },
  },

  "no-solid-web-imports": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow importing solid-js or @solidjs/* runtime packages directly instead of @hewel/zgui",
      },
      schema: [],
    },
    create(context) {
      const checkSource = (node: { source?: AstNode | null }) => {
        const source = node.source;
        if (!source || source.type !== "Literal" || typeof source.value !== "string") return;
        if (isForbiddenSolidSource(source.value)) {
          context.report({
            node: source,
            message: `Do not import from "${source.value}" in zgui-js apps; import reactive primitives (createSignal, createMemo, createEffect, onCleanup, Show, For, createStore, etc.) from "@hewel/zgui" so the native Solid 2.0.1 runtime stays unified.`,
          });
        }
      };
      return {
        ImportDeclaration: checkSource,
        ExportNamedDeclaration: checkSource,
        ExportAllDeclaration: checkSource,
      };
    },
  },

  "no-lint-suppression": {
    meta: {
      type: "problem",
      docs: { description: "Disallow inline oxlint/eslint disable directives" },
      schema: [],
    },
    create(context) {
      return {
        Program() {
          for (const comment of getAllComments(context)) {
            if (SUPPRESSION_PATTERN.test(comment.value)) {
              context.report({
                loc: comment.loc,
                message:
                  "Do not suppress lint rules with inline disable comments; fix the architecture violation or scope exclusions explicitly in .oxlintrc.json.",
              });
            }
          }
        },
      };
    },
  },

  "no-essay-comments": {
    meta: {
      type: "suggestion",
      docs: { description: "Disallow multi-paragraph comments exceeding 6 lines" },
      schema: [],
    },
    create(context) {
      const message =
        "Keep comments concise (<= 6 lines); document only non-obvious invariants or public API contracts instead of multi-line prose.";
      return {
        Program() {
          const comments = getAllComments(context);
          let runStart: AstComment | null = null;
          let runEnd: AstComment | null = null;
          let runCount = 0;
          const flushRun = () => {
            if (runStart && runEnd && runCount > MAX_COMMENT_LINES) {
              context.report({
                loc: { start: runStart.loc.start, end: runEnd.loc.end },
                message,
              });
            }
            runStart = null;
            runEnd = null;
            runCount = 0;
          };
          for (const comment of comments) {
            if (comment.type === "Block") {
              flushRun();
              if (commentLines(comment) > MAX_COMMENT_LINES) {
                context.report({ loc: comment.loc, message });
              }
              continue;
            }
            if (comment.type === "Line") {
              if (runEnd && comment.loc.start.line === runEnd.loc.end.line + 1) {
                runEnd = comment;
                runCount += 1;
              } else {
                flushRun();
                runStart = comment;
                runEnd = comment;
                runCount = 1;
              }
            }
          }
          flushRun();
        },
      };
    },
  },

  "no-getter-object-spread": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow spreading object literals containing getters, which eagerly evaluates getters and breaks Solid reactivity",
      },
      schema: [],
    },
    create(context) {
      return {
        ObjectExpression(node) {
          for (const prop of node.properties ?? []) {
            if (prop.type !== "SpreadElement") continue;
            const getter = findObjectGetterInSpread(prop.argument);
            if (!getter) continue;
            const keyName =
              getter.key?.type === "Identifier"
                ? getter.key.name
                : getter.key?.type === "Literal"
                  ? String(getter.key.value)
                  : "getter";
            context.report({
              node: prop,
              message: `Do not spread an object literal containing \`get ${keyName}()\`; object spread eagerly evaluates getters once (triggering Solid [STRICT_READ_UNTRACKED] and losing reactivity). Use mergeProps(...) or Object.defineProperty(...) to preserve the getter descriptor.`,
            });
          }
        },
      };
    },
  },

  "no-static-component-stylesheet": {
    meta: {
      type: "problem",
      docs: {
        description:
          "Disallow installing static stylesheets with mountStylesheet()/mountShellStylesheet() inside components or functions",
      },
      schema: [],
    },
    create(context) {
      return {
        CallExpression(node) {
          if (isModuleTopLevel(node)) return;
          const secondArg = node.arguments[1];
          if (!secondArg || secondArg.type === "SpreadElement") return;
          const scopes = scopeFor(context);
          const resolved = scopes.resolveCall(node);
          if (resolved?.contract.role !== "static-stylesheet") return;
          if (extractStaticString(secondArg, scopes.getScope(node)) === null) return;
          context.report({
            node,
            message: `Do not call ${resolved.name}() with a static stylesheet inside a component or function; move static rules to *.module.css or src/app.css (runtime static stylesheet installation disables StyleDependencies and rebuilds Stylist indexes). Keep ${resolved.name}() at module top level or pass dynamic runtime CSS only.`,
          });
        },
      };
    },
  },

  "prefer-stylesheet": {
    meta: {
      type: "suggestion",
      docs: {
        description:
          "Prefer *.module.css or src/app.css over static inline style attributes and finite conditional style values",
      },
      schema: [],
    },
    create(context) {
      return {
        JSXOpeningElement(node) {
          const scopes = scopeFor(context);
          const target = scopes.resolveJsxTarget(node);
          if (!target) return;
          const scope = scopes.getScope(node);
          for (const attr of node.attributes ?? []) {
            if (
              attr.type !== "JSXAttribute" ||
              attr.name?.type !== "JSXIdentifier" ||
              attr.name.name !== "style"
            ) {
              continue;
            }
            const finding = classifyStyleAttribute(attr.value, scope);
            if (!finding) continue;
            const tagName = target.display;
            let message = "";
            if (finding.kind === "static-string") {
              message = `Move static inline style string on <${tagName}> to *.module.css or src/app.css (e.g. class={styles.name}). Static inline styles bypass SharedStyles and CascadeMemo sharing.`;
            } else if (finding.kind === "static-object") {
              const keys = finding.keys.join(", ");
              message = `Move static inline style (${keys}) on <${tagName}> to *.module.css or src/app.css (e.g. class={styles.name}). Static inline styles bypass SharedStyles and CascadeMemo sharing.`;
            } else if (finding.kind === "mixed-object") {
              const keys = finding.staticKeys.join(", ");
              message = `Move static style properties (${keys}) on <${tagName}> to *.module.css or src/app.css and keep only dynamic runtime properties inline.`;
            } else if (finding.kind === "conditional-static") {
              const keys = finding.condKeys.join(", ");
              message = `Move finite conditional style properties (${keys}) on <${tagName}> to *.module.css using class={cx(...)} or [data-*] selectors instead of inline ternary values.`;
            } else {
              const sKeys = finding.staticKeys.join(", ");
              const cKeys = finding.condKeys.join(", ");
              message = `Move static properties (${sKeys}) and finite conditional properties (${cKeys}) on <${tagName}> to *.module.css (using class={cx(...)} or [data-*]) or src/app.css, keeping only dynamic runtime properties inline.`;
            }
            context.report({ node: attr, message });
          }
        },
      };
    },
  },
};

const plugin: OxlintPlugin = {
  meta: { name: "zgui" },
  rules,
};

export default plugin;

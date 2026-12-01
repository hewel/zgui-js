import assert from "node:assert/strict";
import { readdir, readFile } from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import { workspaceRoot } from "../../packages/build/src/build.ts";
import {
  ensureSdkPackagesBuilt,
  listOxlintOutputFiles,
} from "../../packages/build/src/internal.ts";

await ensureSdkPackagesBuilt(workspaceRoot);

const catalogMod = await import("../../packages/ui/dist/oxlint/catalog.js");
const scopeMod = await import("../../packages/ui/dist/oxlint/scope.js");

test("oxlint EXPORT_CATALOG seals every public runtime value export across all 8 subpaths", async () => {
  for (const [subpath, entries] of Object.entries(catalogMod.EXPORT_CATALOG)) {
    const runtimeMod = await import(subpath);
    const actual = Object.keys(runtimeMod).sort();
    const expected = Object.keys(entries).sort();
    assert.deepEqual(
      expected,
      actual,
      `EXPORT_CATALOG[${JSON.stringify(subpath)}] drifted from runtime exports`,
    );
  }
});

test("oxlint NATIVE_JSX_TAGS matches IntrinsicElements in packages/ui/src/jsx-runtime.ts", async () => {
  const source = await readFile(path.join(workspaceRoot, "packages/ui/src/jsx-runtime.ts"), "utf8");
  const match = source.match(/interface IntrinsicElements\s*\{([\s\S]*?)\}/);
  assert.ok(match, "IntrinsicElements block not found");
  const actual = [...match[1].matchAll(/^\s*([a-z][a-z0-9-]*)\s*:/gm)].map(m => m[1]).sort();
  const catalogTags = [...catalogMod.NATIVE_JSX_TAGS].sort();
  assert.deepEqual(catalogTags, actual);
});

test("listOxlintOutputFiles matches built packages/ui/dist/oxlint/*.js outputs", async () => {
  const uiDir = path.join(workspaceRoot, "packages/ui");
  const discovered = [...listOxlintOutputFiles(uiDir)].sort();
  const distEntries = (await readdir(path.join(uiDir, "dist/oxlint")))
    .filter(name => name.endsWith(".js"))
    .map(name => `oxlint/${name}`)
    .sort();
  assert.ok(discovered.includes("oxlint/catalog.js"));
  assert.ok(discovered.includes("oxlint/memory.js"));
  assert.deepEqual(discovered, distEntries);
});

test("getScopeIndex caches per AstProgram and preserves mutated state across hoisted block decls", () => {
  const assignId = { type: "Identifier", name: "pair" };
  const declAcc = { type: "Identifier", name: "count" };
  const declSet = { type: "Identifier", name: "setCount" };
  const tupleInit = {
    type: "CallExpression",
    callee: { type: "Identifier", name: "createSignal" },
    arguments: [],
  };
  const fnNode = {
    type: "FunctionDeclaration",
    id: { type: "Identifier", name: "mutate" },
    params: [],
    body: {
      type: "BlockStatement",
      body: [
        {
          type: "ExpressionStatement",
          expression: {
            type: "AssignmentExpression",
            left: { type: "Identifier", name: "count" },
            right: { type: "Literal", value: 1 },
          },
        },
        {
          type: "ExpressionStatement",
          expression: {
            type: "AssignmentExpression",
            left: assignId,
            right: { type: "Literal", value: 2 },
          },
        },
      ],
    },
  };
  const tupleDecl = {
    type: "VariableDeclaration",
    kind: "let",
    declarations: [
      {
        type: "VariableDeclarator",
        id: { type: "ArrayPattern", elements: [declAcc, declSet] },
        init: tupleInit,
      },
    ],
  };
  const letDecl = {
    type: "VariableDeclaration",
    kind: "let",
    declarations: [
      {
        type: "VariableDeclarator",
        id: { type: "Identifier", name: "pair" },
        init: { type: "Literal", value: 0 },
      },
    ],
  };
  const program = {
    type: "Program",
    body: [fnNode, tupleDecl, letDecl],
    comments: [],
  };

  const first = scopeMod.getScopeIndex(program, "/repo/apps/demo/src/app.tsx");
  const second = scopeMod.getScopeIndex(program, "/repo/apps/demo/src/app.tsx");
  assert.equal(first, second, "getScopeIndex must cache by AstProgram");

  const rootScope = first.getScope(program);
  assert.equal(scopeMod.resolveBinding(rootScope, "count")?.mutated, true);
  assert.equal(scopeMod.resolveBinding(rootScope, "pair")?.mutated, true);
});

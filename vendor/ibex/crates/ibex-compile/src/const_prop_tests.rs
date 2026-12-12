use std::collections::HashMap;

use ibex_bc::{Opcode, verify_function, verify_module_header};

use crate::{
    CompileOptions, ModuleFormat, ModuleResolver, ResolveError, ResolveRequest, ResolvedModule,
    compile_source, compile_with_resolver,
};

fn compile_and_verify(source: &str) -> Vec<u8> {
    let bytes = compile_source(source, &CompileOptions::default())
        .unwrap_or_else(|e| panic!("compile failed: {e}"));
    let module = verify_module_header(&bytes).unwrap();
    for id in 0..module.header.num_functions {
        verify_function(&module, id).unwrap_or_else(|e| panic!("verify fn {id} failed: {e}"));
    }
    bytes
}

fn run_script(source: &str) -> Result<String, String> {
    let bytes = compile_and_verify(source);
    let mut vm = ibex_vm::Vm::new(ibex_vm::VmConfig::default()).unwrap();
    vm.run_module(bytes).map_err(|e| format!("{e:?}"))?;
    let bench = vm.get_global("benchMain");
    let answer = vm
        .call_value(bench, ibex_value::Value::UNDEFINED, &[])
        .map_err(|e| format!("{e:?}"))?;
    Ok(vm.format_value(answer))
}

fn fn_opcodes(bytes: &[u8], name: &str) -> Vec<Opcode> {
    let module = verify_module_header(bytes).unwrap();
    for id in 0..module.header.num_functions {
        let meta = module.function_meta(id).unwrap();
        if module.string_entry(meta.name_str).unwrap().raw == name.as_bytes() {
            let code = module.function_code(&meta).unwrap();
            let mut ops = Vec::new();
            let mut pc = 0;
            while pc < code.len() {
                let op = Opcode::from_u8(code[pc]).unwrap();
                ops.push(op);
                pc += op.byte_len();
            }
            return ops;
        }
    }
    panic!("missing function {name}");
}

fn fn_meta_by_name(bytes: &[u8], name: &str) -> ibex_bc::FunctionMeta {
    let module = verify_module_header(bytes).unwrap();
    for id in 0..module.header.num_functions {
        let meta = module.function_meta(id).unwrap();
        if module.string_entry(meta.name_str).unwrap().raw == name.as_bytes() {
            return meta;
        }
    }
    panic!("missing function {name}");
}

struct MemoryResolver {
    files: HashMap<String, String>,
}

impl ModuleResolver for MemoryResolver {
    fn resolve(
        &mut self,
        req: ResolveRequest<'_>,
    ) -> std::result::Result<ResolvedModule, ResolveError> {
        let key = req.specifier.trim_start_matches("./").to_string();
        let source = self
            .files
            .get(&key)
            .ok_or_else(|| ResolveError::new(format!("not found: {key}")))?;
        Ok(ResolvedModule {
            id: key,
            source: source.clone(),
            format: ModuleFormat::Esm,
            package_id: "app".into(),
            side_effects: true,
            inject_globals: Vec::new(),
        })
    }
}

fn compile_esm_graph(entry_source: &str, deps: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut files = HashMap::new();
    files.insert("entry.mjs".to_string(), entry_source.to_string());
    for &(name, src) in deps {
        files.insert(name.to_string(), src.to_string());
    }
    let mut resolver = MemoryResolver { files };
    let bytes = compile_with_resolver(
        "entry.mjs",
        &mut resolver,
        &CompileOptions {
            filename: "entry.mjs".into(),
            ..CompileOptions::default()
        },
    )
    .map_err(|e| format!("compile failed: {e}"))?;
    let module = verify_module_header(&bytes).unwrap();
    for id in 0..module.header.num_functions {
        verify_function(&module, id).unwrap_or_else(|e| panic!("verify fn {id} failed: {e}"));
    }
    Ok(bytes)
}

fn run_esm_graph(entry_source: &str, deps: &[(&str, &str)]) -> Result<String, String> {
    let bytes = compile_esm_graph(entry_source, deps)?;
    let mut vm = ibex_vm::Vm::new(ibex_vm::VmConfig::default()).unwrap();
    vm.run_module(bytes).map_err(|e| format!("{e:?}"))?;
    let result = vm.get_global("__RESULT");
    Ok(vm.format_value(result))
}

#[test]
fn propagates_all_primitive_const_kinds_and_eliminates_upvalues() {
    let src = r#"
function makeReader() {
  const ZERO = 0;
  const NEG_ZERO = -0;
  const SMALL = 5;
  const BIG = 100000;
  const FLOAT = 3.5;
  const YES = true;
  const NO = false;
  const MIN_TRUE = !0;
  const MIN_FALSE = !1;
  const NONE = null;
  const UNDEF = undefined;
  const VOID_UNDEF = void 0;
  const EMPTY = "";
  const TAG = "host";
  const TMPL = `node`;
  const FLAG_A = 1;
  const FLAG_B = 1 << 2;
  const MASK = FLAG_A | FLAG_B;

  function readAll(v) {
    return [
      ZERO,
      Object.is(NEG_ZERO, -0),
      SMALL,
      BIG,
      FLOAT,
      YES,
      NO,
      MIN_TRUE,
      MIN_FALSE,
      NONE,
      UNDEF === undefined,
      VOID_UNDEF === undefined,
      EMPTY,
      TAG,
      TMPL,
      v & MASK,
    ].join("|");
  }
  return readAll;
}
function benchMain() {
  return makeReader()(7);
}
"#;
    let bytes = compile_and_verify(src);
    let make_ops = fn_opcodes(&bytes, "makeReader");
    let read_ops = fn_opcodes(&bytes, "readAll");
    let read_meta = fn_meta_by_name(&bytes, "readAll");

    assert_eq!(read_meta.num_upvalues, 0, "readAll should capture 0 upvalues");
    assert!(
        !make_ops.contains(&Opcode::SetClosureUpval),
        "makeReader should emit zero SetClosureUpval"
    );
    assert!(
        !make_ops.contains(&Opcode::NewCell),
        "makeReader should emit zero NewCell"
    );
    assert!(
        !read_ops.contains(&Opcode::GetUpval) && !read_ops.contains(&Opcode::GetUpvals),
        "readAll should emit zero GetUpval/GetUpvals"
    );
    assert!(
        !read_ops.contains(&Opcode::LoadCell),
        "readAll should emit zero LoadCell"
    );
    assert!(
        read_ops.contains(&Opcode::BitAndI8N),
        "v & MASK should fold MASK=5 into BitAndI8N"
    );

    assert_eq!(
        run_script(src).unwrap(),
        "0|true|5|100000|3.5|true|false|true|false||true|true||host|node|5"
    );
}

#[test]
fn tdz_hoisted_function_called_before_const_throws_reference_error() {
    let src = r#"
function benchMain() {
  function foo() { return X; }
  try {
    foo();
    return "no-throw";
  } catch (e) {
    return e.name;
  }
  const X = 1;
}
"#;
    assert_eq!(run_script(src).unwrap(), "ReferenceError");

    // Top-level variant as well.
    let top = r#"
let res = "no-throw";
function foo() { return X; }
try {
  foo();
} catch (e) {
  res = e.name;
}
const X = 1;
function benchMain() { return res + ":" + foo(); }
"#;
    assert_eq!(run_script(top).unwrap(), "ReferenceError:1");
}

#[test]
fn tdz_arrow_called_before_const_throws_reference_error() {
    let src = r#"
function benchMain() {
  const f = () => X;
  let caught = "no-throw";
  try {
    const g = f();
    caught = "got:" + g;
  } catch (e) {
    caught = e.name;
  }
  const X = 1;
  return caught + ":" + f();
}
"#;
    assert_eq!(run_script(src).unwrap(), "ReferenceError:1");
}

#[test]
fn tdz_mutual_recursion_and_param_defaults_and_class_static_throw() {
    let mutual = r#"
function benchMain() {
  function a() { return b(); }
  function b() { return X; }
  let res = "no-throw";
  try { a(); } catch (e) { res = e.name; }
  const X = 1;
  return res + ":" + a();
}
"#;
    assert_eq!(run_script(mutual).unwrap(), "ReferenceError:1");

    let param_default = r#"
function run() {
  function outer(p = X) {
    return p;
  }
  let res = "no-throw";
  try { res = String(outer()); } catch (e) { res = e.name; }
  const X = 1;
  return res + ":" + outer();
}
function benchMain() { return run(); }
"#;
    assert_eq!(run_script(param_default).unwrap(), "ReferenceError:1");

    let param_closure = r#"
function run() {
  function outer(cb = () => X) {
    return cb();
  }
  let res = "no-throw";
  try { outer(); } catch (e) { res = e.name; }
  const X = 1;
  return res + ":" + outer();
}
function benchMain() { return run(); }
"#;
    assert_eq!(run_script(param_closure).unwrap(), "ReferenceError:1");

    let class_static = r#"
function benchMain() {
  let res = "no-throw";
  try {
    class C {
      static v = X;
    }
    res = "got:" + C.v;
  } catch (e) {
    res = e.name;
  }
  const X = 1;
  return res;
}
"#;
    assert_eq!(run_script(class_static).unwrap(), "ReferenceError");

    let typeof_tdz = r#"
function benchMain() {
  let res = "no-throw";
  try {
    res = typeof X;
  } catch (e) {
    res = e.name;
  }
  const X = 1;
  return res;
}
"#;
    assert_eq!(run_script(typeof_tdz).unwrap(), "ReferenceError");
}

#[test]
fn tdz_switch_case_skipping_const_throws_reference_error() {
    let src = r#"
function test(k) {
  switch (k) {
    case 1:
      const X = 42;
      return () => X;
    case 2:
      return X;
  }
}
function benchMain() {
  let r1 = test(1)();
  let r2 = "no-throw";
  try { r2 = String(test(2)); } catch (e) { r2 = e.name; }
  return r1 + ":" + r2;
}
"#;
    assert_eq!(run_script(src).unwrap(), "42:ReferenceError");
}

#[test]
fn tdz_async_and_generator_suspension_before_const_throws() {
    let gen_src = r#"
function* g() {
  const f = () => X;
  yield f;
  const X = 7;
  return f();
}
function benchMain() {
  const it = g();
  const f = it.next().value;
  let before = "no-throw";
  try { before = String(f()); } catch (e) { before = e.name; }
  const after = it.next().value;
  return before + ":" + after;
}
"#;
    assert_eq!(run_script(gen_src).unwrap(), "ReferenceError:7");
}

#[test]
fn never_propagates_side_effect_var_let_const_write_or_long_string() {
    // 1. Side-effect initializer must execute once at declaration, never propagated.
    let side_effect = r#"
let calls = 0;
function init() { calls++; return 9; }
function benchMain() {
  const X = init();
  const f = () => X + X;
  return calls + ":" + f() + ":" + calls;
}
"#;
    assert_eq!(run_script(side_effect).unwrap(), "1:18:1");

    // 2. `var` hoisting must return undefined before initializer, never propagated.
    let var_hoist = r#"
function benchMain() {
  function foo() { return V; }
  const before = foo();
  var V = 1;
  const after = foo();
  return String(before) + ":" + String(after);
}
"#;
    assert_eq!(run_script(var_hoist).unwrap(), "undefined:1");

    // 3. `for (let i = ...)` per-iteration bindings preserved.
    let for_let = r#"
function benchMain() {
  const fns = [];
  for (let i = 0; i < 4; i++) {
    const TAG = 10;
    fns.push(() => TAG + i);
  }
  return fns.map(f => f()).join(",");
}
"#;
    assert_eq!(run_script(for_let).unwrap(), "10,11,12,13");

    // 4. Illegal write to `const` throws TypeError (and ReferenceError if in TDZ).
    let const_write = r#"
function benchMain() {
  let r1 = "no-throw";
  try {
    const X = 1;
    X = 2;
  } catch (e) {
    r1 = e.name;
  }
  let r2 = "no-throw";
  try {
    (() => { Y = 2; })();
  } catch (e) {
    r2 = e.name;
  }
  const Y = 1;
  return r1 + ":" + r2;
}
"#;
    assert_eq!(run_script(const_write).unwrap(), "TypeError:ReferenceError");

    // 5. Long strings (> MAX_CONST_STR_BYTES) are NOT propagated.
    let long_s = "a".repeat(200);
    let long_src = format!(
        r#"
function outer() {{
  const BIG = "{long_s}";
  function inner() {{ return BIG.length; }}
  return inner();
}}
function benchMain() {{ return outer(); }}
"#
    );
    let bytes = compile_and_verify(&long_src);
    assert!(
        fn_meta_by_name(&bytes, "inner").num_upvalues > 0,
        "strings exceeding MAX_CONST_STR_BYTES should not be propagated"
    );
    assert_eq!(run_script(&long_src).unwrap(), "200");
}

#[test]
fn eval_reference_disables_propagation_in_enclosing_scopes() {
    let src = r#"
function outer() {
  const X = 42;
  function inner() {
    if (false) eval("X");
    return X;
  }
  return inner();
}
function benchMain() { return outer(); }
"#;
    let bytes = compile_and_verify(src);
    assert!(
        fn_meta_by_name(&bytes, "inner").num_upvalues > 0,
        "direct eval in inner scope must prevent const propagation in enclosing scope"
    );
    assert_eq!(run_script(src).unwrap(), "42");
}

#[test]
fn esm_export_const_preserves_exports_and_circular_tdz_while_propagating_internal_reads() {
    // 1. Clean ESM module: exported `const`s stay readable by importers AND internal
    // closures do not capture them as upvalues.
    let dep = r#"
export const FLAG = 5;
export const LABEL = "ok";
export let counter = 1;
export function bump() { counter += 1; return counter; }
export function internalRead() { return FLAG + ":" + LABEL + ":" + counter; }
"#;
    let entry = r#"
import { FLAG, LABEL, counter, bump, internalRead } from "./dep.mjs";
const r1 = `${FLAG}|${LABEL}|${counter}|${internalRead()}`;
bump();
const r2 = `${counter}|${internalRead()}`;
globalThis.__RESULT = r1 + ";" + r2;
"#;
    assert_eq!(
        run_esm_graph(entry, &[("dep.mjs", dep)]).unwrap(),
        "5|ok|1|5:ok:1;2|5:ok:2"
    );

    // Check internalRead only captures mutable `counter` (binding + TDZ cell = 2), NOT FLAG or LABEL.
    let bytes = compile_esm_graph(entry, &[("dep.mjs", dep)]).unwrap();
    let meta = fn_meta_by_name(&bytes, "internalRead");
    assert_eq!(
        meta.num_upvalues, 2,
        "internalRead should only capture mutable `counter` (cell + tdz), not FLAG/LABEL"
    );

    // 2. Circular ESM import: reading exported `const` or calling exported hoisted
    // function referencing it BEFORE initialization MUST throw ReferenceError.
    let mod_a = r#"
import { probe } from "./b.mjs";
export const beforeResults = probe();
export const SECRET = 99;
export function getSecret() { return SECRET; }
export const arrowSecret = () => SECRET;
"#;
    let mod_b = r#"
import * as a from "./a.mjs";
export function probe() {
  let direct = "no-throw";
  try { direct = String(a.SECRET); } catch (e) { direct = e.name; }
  let viaFn = "no-throw";
  try { viaFn = String(a.getSecret()); } catch (e) { viaFn = e.name; }
  return direct + "|" + viaFn;
}
"#;
    let entry_circ = r#"
import { beforeResults, SECRET, getSecret, arrowSecret } from "./a.mjs";
globalThis.__RESULT = beforeResults + "|" + SECRET + "|" + getSecret() + "|" + arrowSecret();
"#;
    assert_eq!(
        run_esm_graph(entry_circ, &[("a.mjs", mod_a), ("b.mjs", mod_b)]).unwrap(),
        "ReferenceError|ReferenceError|99|99|99"
    );

    // 3. Async ESM module (top-level await) with `export const`: exported binding
    // stays accessible to importers while internal closures load the literal directly.
    let async_dep = r#"
export const ASYNC_TAG = 42;
await Promise.resolve();
export const readAsyncTag = () => ASYNC_TAG;
"#;
    let async_entry = r#"
import { ASYNC_TAG, readAsyncTag } from "./async_dep.mjs";
globalThis.__RESULT = ASYNC_TAG + ":" + readAsyncTag();
"#;
    let async_bytes = compile_esm_graph(async_entry, &[("async_dep.mjs", async_dep)]).unwrap();
    assert_eq!(fn_meta_by_name(&async_bytes, "readAsyncTag").num_upvalues, 0);
    assert_eq!(
        run_esm_graph(async_entry, &[("async_dep.mjs", async_dep)]).unwrap(),
        "42:42"
    );
}

#[test]
fn propagates_const_after_side_effect_for_safe_closures_and_unreachable_hoisted_fns() {
    let src = r#"
let log = [];
function sideEffect() { log.push("init"); return 1; }
function outer() {
  const dynamicVal = sideEffect();
  const TAG = 7;
  const NAME = "item";
  const arrow = (x) => TAG + x;
  function helper(x) { return NAME + ":" + (TAG + x); }
  return dynamicVal + ":" + arrow(3) + ":" + helper(4) + ":" + log.length;
}
function benchMain() { return outer(); }
"#;
    let bytes = compile_and_verify(src);
    assert_eq!(fn_meta_by_name(&bytes, "arrow").num_upvalues, 0);
    assert_eq!(fn_meta_by_name(&bytes, "helper").num_upvalues, 0);
    assert_eq!(run_script(src).unwrap(), "1:10:item:11:1");
}

#[test]
fn eliding_many_const_literals_prevents_frame_overflow_and_array_boxing() {
    let mut src = String::from("function outer() {\n");
    for i in 0..200 {
        src.push_str(&format!("  const C{i} = {i};\n"));
    }
    for i in 0..10 {
        src.push_str(&format!("  let m{i} = {i};\n"));
    }
    src.push_str("  function hot() {\n    let s = 0;\n");
    for i in 0..200 {
        src.push_str(&format!("    s += C{i};\n"));
    }
    for i in 0..10 {
        src.push_str(&format!("    m{i} += 1; s += m{i};\n"));
    }
    src.push_str("    return s;\n  }\n  return hot() + hot();\n}\n");
    src.push_str("function benchMain() { return outer(); }\n");

    let bytes = compile_and_verify(&src);
    let outer_meta = fn_meta_by_name(&bytes, "outer");
    let hot_meta = fn_meta_by_name(&bytes, "hot");
    let hot_ops = fn_opcodes(&bytes, "hot");

    assert!(
        outer_meta.num_regs < 180,
        "outer should stay well under MAX_FIXED_REGS (got {})",
        outer_meta.num_regs
    );
    assert_eq!(
        hot_meta.num_upvalues, 20,
        "hot should only capture the 10 mutable lets (10 cells + 10 tdz), not the 200 consts"
    );
    assert!(
        !hot_ops.contains(&Opcode::GetByIdx) && !hot_ops.contains(&Opcode::PutByIdx),
        "zero array-boxed cells expected when consts are elided"
    );
    // sum(0..200) = 19900; call1 m: sum(1..=10)=55 -> 19955; call2 m: sum(2..=11)=65 -> 19965; total = 39920
    assert_eq!(run_script(&src).unwrap(), "39920");
}

#[test]
fn folding_edge_cases_match_es2024_semantics() {
    let src = r#"
function makeChecker() {
  const NAN_VAL = 0 / 0;
  const INF_VAL = 1 / 0;
  const NEG_INF = -1 / 0;
  const USHR = -1 >>> 0;
  const SHL31 = 1 << 31;
  const NEG_MOD = -5 % 3;
  const BITNOT_NAN = ~(0 / 0);
  const POW_ZERO = 0 ** 0;
  const POW_ONE_INF = (-1) ** (1 / 0);
  return () => [
    Number.isNaN(NAN_VAL),
    INF_VAL === Infinity,
    NEG_INF === -Infinity,
    USHR,
    SHL31,
    NEG_MOD,
    BITNOT_NAN,
    POW_ZERO,
    Number.isNaN(POW_ONE_INF),
  ].join("|");
}
function benchMain() { return makeChecker()(); }
"#;
    let bytes = compile_and_verify(src);
    assert_eq!(fn_meta_by_name(&bytes, "<arrow>").num_upvalues, 0);
    assert_eq!(
        run_script(src).unwrap(),
        "true|true|true|4294967295|-2147483648|-2|-1|1|true"
    );
}

#[test]
fn check_boundaries_does_not_fold_past_ts_assertions() {
    let src = r#"
function outer(raw: unknown) {
  const SAFE = 7;
  const CAST = ("bad" as unknown) as number;
  return () => SAFE + CAST;
}
function benchMain() {
  try {
    return String(outer(1)());
  } catch (e: any) {
    return e.name;
  }
}
"#;
    let bytes = compile_source(
        src,
        &CompileOptions {
            is_typescript: true,
            check_boundaries: true,
            boundary_cast_scope: crate::BoundaryCastScope::AllConcrete,
            ..CompileOptions::default()
        },
    )
    .expect("compile with check_boundaries");
    let module = verify_module_header(&bytes).unwrap();
    for id in 0..module.header.num_functions {
        verify_function(&module, id).unwrap();
    }
    let mut vm = ibex_vm::Vm::new(ibex_vm::VmConfig::default()).unwrap();
    vm.run_module(bytes).unwrap();
    let bench = vm.get_global("benchMain");
    let answer = vm
        .call_value(bench, ibex_value::Value::UNDEFINED, &[])
        .unwrap();
    assert_eq!(vm.format_value(answer), "TypeError");
}

#[test]
fn ts_enum_member_shadows_outer_propagated_const() {
    let src = r#"
const K = 100;
enum F {
  K = 5,
  L = K + 1,
}
function readBoth() { return K + ":" + F.K + ":" + F.L; }
function benchMain() { return readBoth(); }
"#;
    let bytes = compile_source(
        src,
        &CompileOptions {
            is_typescript: true,
            ..CompileOptions::default()
        },
    )
    .expect("compile ts enum");
    let module = verify_module_header(&bytes).unwrap();
    for id in 0..module.header.num_functions {
        verify_function(&module, id).unwrap();
    }
    let mut vm = ibex_vm::Vm::new(ibex_vm::VmConfig::default()).unwrap();
    vm.run_module(bytes).unwrap();
    let bench = vm.get_global("benchMain");
    let answer = vm
        .call_value(bench, ibex_value::Value::UNDEFINED, &[])
        .unwrap();
    assert_eq!(vm.format_value(answer), "100:5:6");
}

#[test]
fn class_fields_static_blocks_loops_switch_and_inline_leaf_use_propagated_consts() {
    let src = r#"
function run() {
  const TAG = 5;
  const LIMIT = 4;
  const C0 = 0;
  const C1 = 1;
  const C2 = 2;
  const C3 = 3;
  const C4 = 4;
  const C5 = 5;
  const LABEL = "cls";

  let staticSeen = "";
  class Box {
    static s = TAG;
    inst = TAG + 1;
    static { staticSeen = LABEL + ":" + TAG; }
  }
  function addTag(x) { return x + TAG; }
  function dispatch(v) {
    switch (v) {
      case C0: return 10;
      case C1: return 20;
      case C2: return 30;
      case C3: return 40;
      case C4: return 50;
      case C5: return 60;
      default: return -1;
    }
  }
  function loopAndInline() {
    let acc = 0;
    for (let i = 0; i < LIMIT; i++) {
      acc += addTag(i);
    }
    return acc;
  }
  const b = new Box();
  return [Box.s, b.inst, staticSeen, dispatch(5), loopAndInline()].join("|");
}
function benchMain() { return run(); }
"#;
    let bytes = compile_and_verify(src);
    assert_eq!(fn_meta_by_name(&bytes, "dispatch").num_upvalues, 0);
    assert_eq!(fn_meta_by_name(&bytes, "addTag").num_upvalues, 0);
    assert_eq!(
        fn_meta_by_name(&bytes, "loopAndInline").num_upvalues,
        1,
        "loopAndInline should only capture `addTag`, not `LIMIT` or `TAG`"
    );
    let dispatch_ops = fn_opcodes(&bytes, "dispatch");
    assert!(
        dispatch_ops
            .iter()
            .any(|op| matches!(op, Opcode::JLessN | Opcode::JLessN8)),
        "switch on 6 propagated integer consts should emit binary-search dispatch"
    );
    // loopAndInline: (0+5)+(1+5)+(2+5)+(3+5) = 26
    assert_eq!(run_script(src).unwrap(), "5|6|cls:5|60|26");
}

#[test]
fn uncaptured_multi_use_const_stays_in_local_register() {
    let src = r#"
function hotLoop(n) {
  const K = 3;
  const T = true;
  const Z = null;
  let s = 1;
  for (let i = 0; i < n; i++) {
    s = (s * K + (i % K) + (Z === null ? 1 : K)) | 0;
    if (T) s ^= K;
  }
  return s;
}
function benchMain() { return hotLoop(10); }
"#;
    let bytes = compile_and_verify(src);
    let ops = fn_opcodes(&bytes, "hotLoop");
    // K is loaded once before the loop, not re-loaded at every use inside the loop.
    let load_i8_count = ops.iter().filter(|&&o| o == Opcode::LoadI8).count();
    assert!(
        load_i8_count <= 2,
        "uncaptured multi-use const K should stay in a local register (LoadI8 count={load_i8_count})"
    );
    assert!(run_script(src).is_ok());
}

#[test]
fn scaling_many_consts_hoisted_fns_and_classes_stays_near_linear() {
    let mut src = String::from("let side = 1;\n");
    for i in 0..800 {
        src.push_str(&format!("const C{i} = {};\n", 100000 + i));
    }
    for i in 0..799 {
        src.push_str(&format!("function f{i}() {{ return C{i} + f{}(); }}\n", i + 1));
    }
    src.push_str("function f799() { return C799; }\n");
    for i in 0..200 {
        src.push_str(&format!("class K{i} {{ v = C{i}; }}\n"));
    }
    src.push_str("function benchMain() { return f798() + new K0().v; }\n");

    let t0 = std::time::Instant::now();
    let bytes = compile_and_verify(&src);
    let elapsed = t0.elapsed();
    assert!(
        elapsed.as_secs_f64() < 5.0,
        "compilation took too long ({elapsed:?}), suspect quadratic regression"
    );
    assert_eq!(fn_meta_by_name(&bytes, "f798").num_upvalues, 0);
    assert_eq!(run_script(&src).unwrap(), "301597");
}

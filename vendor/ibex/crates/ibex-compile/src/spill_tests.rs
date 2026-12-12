use ibex_bc::{Opcode, verify_function, verify_module_header};

use crate::{CompileOptions, compile_source};

fn compile_and_verify(source: &str) -> Vec<u8> {
    let bytes = compile_source(source, &CompileOptions::default())
        .unwrap_or_else(|e| panic!("compile failed: {e}"));
    let module = verify_module_header(&bytes).unwrap();
    for id in 0..module.header.num_functions {
        verify_function(&module, id).unwrap_or_else(|e| panic!("verify fn {id} failed: {e}"));
    }
    bytes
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

fn run_vm(bytes: &[u8]) -> String {
    let mut vm = ibex_vm::Vm::new(ibex_vm::VmConfig::default()).unwrap();
    vm.run_module(bytes.to_vec()).unwrap();
    let bench = vm.get_global("benchMain");
    let answer = vm
        .call_value(bench, ibex_value::Value::UNDEFINED, &[])
        .unwrap();
    vm.format_value(answer)
}

#[test]
fn overflow_prioritizes_cells_over_non_cells() {
    let mut src = String::from("function outer() {\n");
    for i in 0..130 {
        src.push_str(&format!("  const c{i} = {i};\n"));
        src.push_str(&format!("  function f{i}() {{ return {i}; }}\n"));
    }
    for i in 0..40 {
        src.push_str(&format!("  let x{i} = {i};\n"));
    }
    src.push_str("  function hot() {\n    let s = 0;\n");
    for i in 0..40 {
        src.push_str(&format!("    x{i} = x{i} + 1; s += x{i};\n"));
    }
    src.push_str("    return s;\n  }\n");
    src.push_str("  const sum = hot() + hot() + c0 + c129 + f0() + f129();\n");
    src.push_str("  return sum;\n}\nfunction benchMain() { return outer(); }\n");

    let bytes = compile_and_verify(&src);
    let hot_ops = fn_opcodes(&bytes, "hot");
    assert!(
        hot_ops.iter().filter(|&&o| o == Opcode::LoadCell).count() >= 40,
        "expected native LoadCell for all 40 cells"
    );
    assert!(
        hot_ops.iter().filter(|&&o| o == Opcode::StoreCell).count() >= 40,
        "expected native StoreCell for all 40 cells"
    );
    assert!(
        !hot_ops.contains(&Opcode::GetByIdx) && !hot_ops.contains(&Opcode::PutByIdx),
        "expected zero array-boxed cell accesses in hot()"
    );
    // sum(1..=40) + sum(2..=41) + 0 + 129 + 0 + 129 = 820 + 860 + 258 = 1938
    assert_eq!(run_vm(&bytes), "1938");
}

#[test]
fn overflow_with_over_220_cells_keeps_hottest_native_and_is_deterministic() {
    let mut src = String::from("function outer() {\n");
    for i in 0..230 {
        src.push_str(&format!("  let x{i} = {i};\n"));
    }
    src.push_str("  function cold() {\n    let s = 0;\n");
    for i in 0..220 {
        src.push_str(&format!("    x{i} += 1; s += x{i};\n"));
    }
    src.push_str("    return s;\n  }\n");
    src.push_str("  function hot() {\n    let s = 0;\n    for (let k = 0; k < 3; k++) {\n");
    for i in 220..230 {
        src.push_str(&format!(
            "      x{i} = x{i} + 1; s += x{i}; x{i} = x{i} + 1; s += x{i};\n"
        ));
    }
    src.push_str("    }\n    return s;\n  }\n");
    src.push_str("  return cold() + hot();\n}\nfunction benchMain() { return outer(); }\n");

    let bytes1 = compile_and_verify(&src);
    let bytes2 = compile_and_verify(&src);
    assert_eq!(bytes1, bytes2, "compilation must be deterministic");

    let hot_ops = fn_opcodes(&bytes1, "hot");
    assert!(hot_ops.contains(&Opcode::LoadCell));
    assert!(hot_ops.contains(&Opcode::StoreCell));
    assert!(
        !hot_ops.contains(&Opcode::GetByIdx) && !hot_ops.contains(&Opcode::PutByIdx),
        "hottest cells should stay native UpvalCells"
    );
    let outer_ops = fn_opcodes(&bytes1, "outer");
    assert!(outer_ops.contains(&Opcode::NewCell));
    assert!(
        outer_ops.contains(&Opcode::NewArrayWithBuffer)
            || outer_ops.contains(&Opcode::NewArrayWithBuffer8)
    );
    // cold: sum_{i=0..220} (i+1) = 220*221/2 = 24310
    // hot: for each i in 220..230, 6 increments -> (i+1)+(i+2)+...+(i+6) = 6*i + 21
    // sum_{i=220..230} (6*i + 21) = 6*(2245) + 210 = 13680
    // total = 37990
    assert_eq!(run_vm(&bytes1), "37990");
}

#[test]
fn overflowing_child_and_packed_upvalues_stay_consistent() {
    // Subcase A: non-overflowing parent whose cells spill in an overflowing child.
    let mut src_a = String::from("function parent() {\n");
    for i in 0..20 {
        src_a.push_str(&format!("  let p{i} = {i};\n"));
    }
    src_a.push_str("  function sibling() {\n    let s = 0;\n");
    for i in 0..20 {
        src_a.push_str(&format!("    p{i} += 2; s += p{i};\n"));
    }
    src_a.push_str("    return s;\n  }\n");
    src_a.push_str("  function bigChild() {\n");
    for i in 0..190 {
        src_a.push_str(&format!("    let l{i} = {i};\n"));
    }
    src_a.push_str("    function inner() {\n      let s = 0;\n");
    for i in 0..190 {
        src_a.push_str(&format!(
            "      l{i} += 1; l{i} += 1; l{i} += 1; l{i} += 1; s += l{i};\n"
        ));
    }
    src_a.push_str("      return s;\n    }\n    let ps = 0;\n");
    for i in 0..20 {
        src_a.push_str(&format!("    p{i} += 1; ps += p{i};\n"));
    }
    src_a.push_str("    return inner() + ps;\n  }\n");
    src_a.push_str(
        "  return bigChild() + sibling();\n}\nfunction benchMain() { return parent(); }\n",
    );
    let bytes_a = compile_and_verify(&src_a);
    // inner: sum_{i=0..190}(i+4) = 190*189/2 + 760 = 17955 + 760 = 18715
    // bigChild ps: sum_{i=0..20}(i+1) = 210
    // sibling: sum_{i=0..20}(i+3) = 250
    // total = 19175
    assert_eq!(run_vm(&bytes_a), "19175");

    // Subcase B: closure capturing >255 bindings (240 non-cell + 30 cells) keeps cells direct.
    let mut src_b = String::from("function outer() {\n");
    for i in 0..240 {
        src_b.push_str(&format!("  const c{i} = {i};\n"));
    }
    for i in 0..30 {
        src_b.push_str(&format!("  let m{i} = {i};\n"));
    }
    src_b.push_str("  function bigCap() {\n    let s = 0;\n");
    for i in 0..240 {
        src_b.push_str(&format!("    s += c{i};\n"));
    }
    for i in 0..30 {
        src_b.push_str(&format!("    m{i} += 1; s += m{i};\n"));
    }
    src_b.push_str("    return s;\n  }\n");
    src_b.push_str("  return bigCap();\n}\nfunction benchMain() { return outer(); }\n");
    let bytes_b = compile_and_verify(&src_b);
    let big_cap_ops = fn_opcodes(&bytes_b, "bigCap");
    assert!(
        big_cap_ops
            .iter()
            .filter(|&&o| o == Opcode::LoadCell)
            .count()
            >= 30
    );
    assert!(
        big_cap_ops
            .iter()
            .filter(|&&o| o == Opcode::StoreCell)
            .count()
            >= 30
    );
    // sum(0..240) + sum(1..=30) = 28680 + 465 = 29145
    assert_eq!(run_vm(&bytes_b), "29145");

    // Subcase C: closure capturing >255 cells overflows both direct regs and packed upvalues.
    let mut src_c = String::from("function outer() {\n");
    for i in 0..270 {
        src_c.push_str(&format!("  let m{i} = {i};\n"));
    }
    src_c.push_str("  function hugeCells() {\n    let s = 0;\n");
    for i in 0..270 {
        src_c.push_str(&format!("    m{i} += 1; s += m{i};\n"));
    }
    src_c.push_str("    return s;\n  }\n");
    src_c.push_str("  return hugeCells();\n}\nfunction benchMain() { return outer(); }\n");
    let bytes_c = compile_and_verify(&src_c);
    let huge_ops = fn_opcodes(&bytes_c, "hugeCells");
    assert!(huge_ops.contains(&Opcode::LoadCell));
    assert!(huge_ops.contains(&Opcode::StoreCell));
    // sum(1..=270) = 270*271/2 = 36585
    assert_eq!(run_vm(&bytes_c), "36585");
}

#[test]
fn overflow_tdz_for_let_resumable_and_immutable_hoist() {
    // Subcase A: TDZ cells both fitting in fixed regs and overflowing into array boxes.
    let mut src_tdz = String::from("function outer() {\n");
    for i in 0..120 {
        src_tdz.push_str(&format!("  function read{i}() {{ return t{i}; }}\n"));
        src_tdz.push_str(&format!(
            "  function inc{i}() {{ t{i} += 1; return t{i}; }}\n"
        ));
    }
    src_tdz.push_str("  let errs = 0;\n");
    src_tdz.push_str(
        "  try { read0(); } catch (e) { if (e instanceof ReferenceError) errs++; }\n",
    );
    src_tdz.push_str(
        "  try { read119(); } catch (e) { if (e instanceof ReferenceError) errs++; }\n",
    );
    for i in 0..120 {
        src_tdz.push_str(&format!("  let t{i} = {i};\n"));
    }
    src_tdz.push_str(
        "  return errs * 1000 + inc0() + inc119();\n}\nfunction benchMain() { return outer(); }\n",
    );
    let bytes_tdz = compile_and_verify(&src_tdz);
    // errs=2, inc0()=1, inc119()=120 -> 2121
    assert_eq!(run_vm(&bytes_tdz), "2121");

    // Subcase B: for (let i = ...) per-iteration closures (both in-reg and spilled) + immutable upvalue hoist.
    let mut src_loop = String::from("function outer() {\n");
    for i in 0..220 {
        src_loop.push_str(&format!("  const c{i} = {i};\n"));
    }
    src_loop.push_str("  var scale = 10;\n");
    src_loop.push_str("  function hotLoop() {\n    let s = 0;\n    for (let k = 0; k < 5; k++) s += scale;\n    return s;\n  }\n");
    src_loop.push_str("  const fns = [];\n");
    src_loop.push_str("  for (let i = 0; i < 4; i++) { fns.push(() => { i += 1; return i; }); }\n");
    src_loop.push_str(
        "  return hotLoop() + fns[0]() + fns[1]() + fns[2]() + fns[3]() + c0 + c219;\n",
    );
    src_loop.push_str("}\nfunction benchMain() { return outer(); }\n");
    let bytes_loop = compile_and_verify(&src_loop);
    let hot_loop_ops = fn_opcodes(&bytes_loop, "hotLoop");
    assert_eq!(
        hot_loop_ops
            .iter()
            .filter(|&&o| o == Opcode::LoadCell)
            .count(),
        1,
        "immutable upvalue should hoist to a single LoadCell in prologue"
    );
    assert!(!hot_loop_ops.contains(&Opcode::GetByIdx));
    // hotLoop()=50 + (1+2+3+4=10) + 0 + 219 = 279
    assert_eq!(run_vm(&bytes_loop), "279");

    // Subcase C: overflowing generator with resumable_boxed_lets (`for (let i)` across yield).
    let mut src_gen = String::from("function* gen() {\n");
    for i in 0..270 {
        src_gen.push_str(&format!("  let g{i} = {i};\n"));
    }
    src_gen.push_str("  const fns = [];\n");
    src_gen.push_str(
        "  for (let i = 0; i < 3; i++) {\n    fns.push(() => i);\n    yield g0 + g269 + i;\n  }\n",
    );
    src_gen.push_str("  return fns[0]() + fns[1]() + fns[2]();\n}\n");
    src_gen.push_str("function benchMain() {\n  const it = gen();\n  let s = 0;\n  for (;;) { const r = it.next(); s += r.value; if (r.done) break; }\n  return s;\n}\n");
    let bytes_gen = compile_and_verify(&src_gen);
    // yields: 269, 270, 271 -> 810; return: 0+1+2 = 3; total = 813
    assert_eq!(run_vm(&bytes_gen), "813");
}

#[test]
fn overflow_wide_call_headroom_spilled_synths_and_forwarding() {
    // 1. Wide 77-arg call inside an overflowing function with 200 captured `let`s
    //    must still fit inside the 256-register window (owned cap stays at 164).
    let mut src_wide = String::from(
        "function sum() { let s = 0; for (let i = 0; i < arguments.length; i++) s += arguments[i]; return s; }\nfunction outer() {\n",
    );
    for i in 0..200 {
        src_wide.push_str(&format!("  let h{i} = {i};\n"));
    }
    src_wide.push_str("  function bump() { let s = 0;");
    for i in 0..200 {
        src_wide.push_str(&format!(" h{i} += 1; s += h{i};"));
    }
    src_wide.push_str(" return s; }\n  const wide = sum(");
    for i in 0..76 {
        src_wide.push_str(&format!("h{i}, "));
    }
    src_wide
        .push_str("1);\n  return bump() + wide;\n}\nfunction benchMain() { return outer(); }\n");
    let bytes_wide = compile_and_verify(&src_wide);
    // wide: sum(0..76) + 1 = 2850 + 1 = 2851; bump: sum(1..=200) = 20100; total = 22951
    assert_eq!(run_vm(&bytes_wide), "22951");

    // 2. Spilled synth cells (`array_boxed_synths` + class private brand/field cells).
    let mut src_synth = String::from("function outer() {\n  let s = 0;\n");
    for i in 0..90 {
        src_synth.push_str(&format!(
            "  class C{i} {{ #v = {i}; get() {{ return this.#v; }} }}\n"
        ));
    }
    src_synth.push_str(
        "  s += new C0().get() + new C89().get();\n  return s;\n}\nfunction benchMain() { return outer(); }\n",
    );
    let bytes_synth = compile_and_verify(&src_synth);
    assert_eq!(run_vm(&bytes_synth), "89");

    // 3. 3-level forwarding chain where the leaf overflows, plus `arguments` + rest + 250 params.
    let mut src_fwd = String::from(
        "function gp() {\n  let x = 10, y = 20;\n  function mid() {\n    return function leaf(a, ...rest) {\n",
    );
    for i in 0..190 {
        src_fwd.push_str(&format!("      let l{i} = {i};\n"));
    }
    src_fwd.push_str("      const bump = () => { let s = 0;");
    for i in 0..190 {
        src_fwd.push_str(&format!(" l{i} += 1; l{i} += 1; s += l{i};"));
    }
    src_fwd.push_str(" return s; };\n      x += a + rest.length + arguments.length;\n      return bump() + x + y;\n    };\n  }\n  return mid()(5, 6, 7) + x;\n}\nfunction benchMain() { return gp(); }\n");
    let bytes_fwd = compile_and_verify(&src_fwd);
    // bump: sum_{0..190}(i+2) = 17955 + 380 = 18335; x = 10+5+2+3 = 20; y = 20; + x(20) = 18395
    assert_eq!(run_vm(&bytes_fwd), "18395");

    // 4. mandatory_regs > UPVAL_REG_CAP (220 params + captured cell local).
    let params: Vec<String> = (0..220).map(|i| format!("p{i}")).collect();
    let args: Vec<String> = (0..220).map(|i| i.to_string()).collect();
    let src_many_params = format!(
        "function many({}) {{ let c = p0 + p219; const inc = () => ++c; return inc() + inc(); }}\nfunction benchMain() {{ return many({}); }}\n",
        params.join(","),
        args.join(",")
    );
    let bytes_mp = compile_and_verify(&src_many_params);
    // c starts at 219 -> inc()=220, inc()=221 -> 441
    assert_eq!(run_vm(&bytes_mp), "441");
}

#[test]
fn immutable_upvalue_hoist_only_runs_for_unconditional_loops_or_entry_reads() {
    let mut src = String::from("function outer() {\n");
    for i in 0..220 {
        src.push_str(&format!("  const c{i} = {i};\n"));
    }
    src.push_str("  var k = 7;\n");
    // 1. Read inside a top-level loop (including direct-parent `while (k)`) -> hoisted.
    src.push_str(
        "  function loopHoist(n) {\n    let s = 0;\n    for (let i = 0; i < n; i++) { if (i >= 0) s += k; }\n    return s;\n  }\n",
    );
    src.push_str(
        "  function whileCondHoist(n) {\n    let s = 0;\n    while (k) { s += 1; if (s >= n) break; }\n    return s;\n  }\n",
    );
    // 2. Read unconditionally >= 2 times in straight-line entry prefix -> hoisted.
    src.push_str("  function entryHoist(x) { const a = k + x; return a + k; }\n");
    // 3. Read multiple times only in `if`/`switch` branches (or loop inside switch) -> NOT hoisted.
    src.push_str(
        "  function branchNoHoist(tag) {\n    switch (tag) {\n      case 1: return k + 1;\n      case 2: return k + 2;\n      case 3: { let s = 0; for (let i = 0; i < 3; i++) s += k; return s; }\n      default: return 0;\n    }\n  }\n",
    );
    // 4. Read >= 2 times only after an early-return guard -> NOT hoisted.
    src.push_str(
        "  function earlyReturnNoHoist(x) {\n    if (!x) return 0;\n    return k + k + x;\n  }\n",
    );
    // 5. Direct-parent short-circuit / ternary / logical-assignment RHS -> NOT hoisted.
    src.push_str(
        "  function shortCircuitNoHoist(a, b) {\n    let x = a && k;\n    let y = b ? k : 0;\n    let z = a;\n    z ||= k;\n    return (x || 0) + y + z;\n  }\n",
    );
    src.push_str(
        "  return loopHoist(3) + whileCondHoist(2) + entryHoist(1) + branchNoHoist(0) + branchNoHoist(3) + earlyReturnNoHoist(0) + earlyReturnNoHoist(2) + shortCircuitNoHoist(0, false) + shortCircuitNoHoist(1, true) + c0 + c219;\n}\nfunction benchMain() { return outer(); }\n",
    );

    let bytes = compile_and_verify(&src);
    let load_cells = |name: &str| {
        fn_opcodes(&bytes, name)
            .into_iter()
            .filter(|&o| o == Opcode::LoadCell)
            .count()
    };
    let first_after_upvals = |name: &str| {
        fn_opcodes(&bytes, name)
            .into_iter()
            .find(|&op| op != Opcode::GetUpval && op != Opcode::GetUpvals)
    };

    assert_eq!(first_after_upvals("loopHoist"), Some(Opcode::LoadCell));
    assert_eq!(load_cells("loopHoist"), 1);
    assert_eq!(first_after_upvals("whileCondHoist"), Some(Opcode::LoadCell));
    assert_eq!(load_cells("whileCondHoist"), 1);
    assert_eq!(first_after_upvals("entryHoist"), Some(Opcode::LoadCell));
    assert_eq!(load_cells("entryHoist"), 1);
    assert_eq!(
        load_cells("branchNoHoist"),
        3,
        "switch branches and branch-nested loops must not hoist LoadCell into prologue"
    );
    assert_eq!(
        load_cells("earlyReturnNoHoist"),
        1, // peephole::optimize_cells folds the second `k` in `k + k`, so 1 in-body load, not prologue
    );
    assert_ne!(
        first_after_upvals("earlyReturnNoHoist"),
        Some(Opcode::LoadCell),
        "reads after an early return must not hoist LoadCell into prologue"
    );
    assert_eq!(
        load_cells("shortCircuitNoHoist"),
        3,
        "short-circuit, ternary, and logical-assignment RHS reads must not hoist"
    );
    // loopHoist(3)=21, whileCondHoist(2)=2, entryHoist(1)=15, branchNoHoist(0)=0,
    // branchNoHoist(3)=21, earlyReturnNoHoist(0)=0, earlyReturnNoHoist(2)=16,
    // shortCircuitNoHoist(0,false)=7, shortCircuitNoHoist(1,true)=15, c0=0, c219=219 -> 316
    assert_eq!(run_vm(&bytes), "316");
}

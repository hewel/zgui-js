//! Run synchronous `bench_*` module exports. `--compile-ibc` also saves the compiled container.
use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use js_runtime::helpers::{get_prop, throw_type_error};
use js_runtime::js::{self, Function, Local};
use js_runtime::{JsRuntime, PendingException, RuntimeLimits, compile_module_bytecode};
use serde_json::{Map, Value, json};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

fn measure(rt: &mut JsRuntime, export: &str, warmup: usize, iters: usize) -> Result<Value> {
    let mut times = Vec::new();
    times.try_reserve_exact(iters)?;
    let mut checksum = None;
    for i in 0..warmup.checked_add(iters).ok_or("too many iterations")? {
        let (elapsed, value) = rt.with_module(|s, root| {
            let f = Local::<Function>::try_from(get_prop(s, root, export)?)
                .map_err(|_| throw_type_error(s, "expected a benchmark function"))?;
            let receiver = js::undefined(s).into();
            let start = Instant::now();
            let result = f.call(s, receiver, &[]).ok_or(PendingException)?;
            let elapsed = start.elapsed();
            let value = if result.is_string() {
                Value::String(result.to_rust_string_lossy(s))
            } else if result.is_number() {
                Value::from(result.number_value(s).ok_or(PendingException)?)
            } else {
                Value::Null
            };
            Ok((elapsed, value))
        })?;
        if value.is_null() {
            return Err(format!("{export}: expected a finite number or string").into());
        }
        if let Some(expected) = &checksum {
            if expected != &value {
                return Err(format!("{export}: iteration {i}: {value} != {expected}").into());
            }
        } else {
            checksum = Some(value);
        }
        if i >= warmup {
            times.push(elapsed);
        }
    }
    times.sort_unstable();
    let us = |rank: usize| times[rank - 1].as_secs_f64() * 1e6;
    let percentile = |p: usize| us((iters * p).div_ceil(100));
    Ok(json!({
        "checksum": checksum, "minUs": us(1), "p50Us": percentile(50),
        "p95Us": percentile(95), "p99Us": percentile(99),
    }))
}

fn memory(rt: &mut JsRuntime) -> Result<Value> {
    let charged = rt.collect_memory_usage_bytes().ok_or("runtime busy")?;
    let usage = rt.memory_breakdown();
    let rollup = fs::read_to_string("/proc/self/smaps_rollup")?;
    let bytes = |key: &str| -> Result<u64> {
        let kb = rollup
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|rest| rest.split_whitespace().next())
            .ok_or_else(|| format!("missing {key} in smaps_rollup"))?;
        Ok(kb.parse::<u64>()? * 1024)
    };
    Ok(json!({
        "pssBytes": bytes("Pss:")?, "pssAnonBytes": bytes("Pss_Anon:")?, "rssBytes": bytes("Rss:")?,
        "postGcChargedBytes": charged, "managedHeapBytes": usage.managed_heap_bytes,
        "arrayBufferBytes": usage.array_buffer_bytes, "bytecodeBytes": usage.bytecode_bytes,
        "moduleMetadataBytes": usage.module_metadata_bytes, "inlineCacheBytes": usage.inline_cache_bytes,
    }))
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let path = PathBuf::from(args.next().ok_or("expected <bundle.mjs>")?);
    let mut save = false;
    let mut iters = 100;
    let mut warmup = 10;
    let mut selected = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--compile-ibc" => save = true,
            "--iters" => iters = args.next().ok_or("expected --iters N")?.parse()?,
            "--warmup" => warmup = args.next().ok_or("expected --warmup N")?.parse()?,
            "--case" => selected = Some(args.next().ok_or("expected --case NAME")?),
            _ => return Err(format!("unknown option: {flag}").into()),
        }
    }
    if iters == 0 || path.extension().is_none_or(|ext| ext != "mjs") {
        return Err("expected a .mjs bundle and positive --iters".into());
    }
    let source = fs::read_to_string(&path)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid module name")?;
    let start = Instant::now();
    let ibc = compile_module_bytecode(name, &source)?;
    let compile_us = start.elapsed().as_secs_f64() * 1e6;
    drop(source);
    if save {
        fs::write(path.with_extension("ibc"), &ibc)?;
    }
    let mut rt = JsRuntime::new(RuntimeLimits::extended())?;
    rt.load_bytecode_module(&ibc)?;
    drop(ibc);
    let mut exports = rt.with_module(|s, root| {
        let keys = root.own_keys(s).ok_or(PendingException)?;
        let mut exports = Vec::new();
        for i in 0..keys.length(s) {
            let key = keys
                .get_index(s, i)
                .ok_or(PendingException)?
                .to_rust_string_lossy(s);
            if let Some(case) = key.strip_prefix("bench_")
                && selected.as_deref().is_none_or(|name| name == case)
            {
                exports.push(key);
            }
        }
        Ok(exports)
    })?;
    if exports.is_empty() {
        return Err("no matching bench_* exports".into());
    }
    exports.sort_unstable();
    let mut cases = Map::new();
    for export in exports {
        let result = measure(&mut rt, &export, warmup, iters)?;
        cases.insert(export["bench_".len()..].to_owned(), result);
    }
    let report = json!({
        "compileUs": compile_us, "iters": iters, "warmup": warmup,
        "cases": cases, "memory": memory(&mut rt)?,
    });
    println!("{report}");
    Ok(())
}

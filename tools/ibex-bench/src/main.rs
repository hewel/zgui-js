mod aot;
mod compiler;

use std::{error::Error, time::Instant};

use ibex_value::Value;
use ibex_vm::{Vm, VmConfig, object, promise};
use js_runtime::{
    JsRuntime, PendingException, RejectionPolicy, RuntimeLimits, STANDARD_MEMORY_LIMIT_BYTES,
    V8PlatformMode, compile_module_bytecode, init_v8_platform, v8,
    v8_helpers::{get_prop, throw_type_error},
};

#[cfg(all(target_os = "linux", not(target_env = "musl")))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

const COUNTER: &str = include_str!(concat!(env!("BENCH_DIR"), "/counter.mjs"));
const WORKLOADS: &str = include_str!(concat!(env!("BENCH_DIR"), "/workloads.mjs"));
const EXPORTS: &[&str] = &[
    "solidLifecycle",
    "signalFanout",
    "commandSearch",
    "virtualSort",
    "utf8RoundTrip",
];

enum Input<'a> {
    Source(&'a str, &'a str),
    Bytecode(&'a [u8]),
    Native(&'a aot::Module),
}

struct Ibex {
    vm: Vm,
    namespace: usize,
}

impl Ibex {
    fn load(input: Input<'_>) -> Result<Self> {
        let mut vm = Vm::new(VmConfig {
            max_heap_bytes: STANDARD_MEMORY_LIMIT_BYTES,
            ..VmConfig::default()
        })?;
        ibex_web_core::install(&mut vm)?;
        let exports = match input {
            Input::Source(name, source) => vm.run_module(compiler::compile(name, source)?)?,
            Input::Bytecode(bytes) => vm.run_module(bytes.to_vec())?,
            Input::Native(module) => vm.run_aot_module(
                module.bytes.to_vec(),
                module.hash,
                module.abi,
                module.functions,
            )?,
        };
        let namespace = vm.push_root(exports);
        Ok(Self { vm, namespace })
    }

    fn export(&mut self, name: &str) -> Result<Value> {
        let vm = &mut self.vm;
        let atom = vm.roots.atoms.intern(name);
        let namespace = vm.root_at(self.namespace);
        Ok(object::get_prop_result(vm, namespace, atom, None)
            .map_err(|e| vm.inspect_thrown(e).format_with_stack())?)
    }

    fn run(&mut self, name: &str) -> Result<f64> {
        let function = self.export(name)?;
        let vm = &mut self.vm;
        let value = vm
            .call_value(function, Value::UNDEFINED, &[])
            .map_err(|e| vm.inspect_thrown(e).format_with_stack())?;
        let number = value.as_f64().ok_or("expected numeric Ibex result")?;
        promise::drain_microtasks(vm)?;
        let (rejections, dropped) = vm.take_unhandled_rejections();
        if !rejections.is_empty() || dropped != 0 {
            return Err("unhandled Ibex rejection".into());
        }
        Ok(number)
    }
}

fn run_v8(runtime: &mut JsRuntime, name: &str) -> Result<f64> {
    let number = runtime.with_module(|s, namespace| {
        let function = v8::Local::<v8::Function>::try_from(get_prop(s, namespace, name)?)
            .map_err(|_| throw_type_error(s, "expected a function export"))?;
        let receiver = v8::undefined(s);
        let value = function
            .call(s, receiver.into(), &[])
            .ok_or(PendingException)?;
        Ok(v8::Local::<v8::Number>::try_from(value)
            .map_err(|_| throw_type_error(s, "expected numeric V8 result"))?
            .value())
    })?;
    runtime.run_microtasks(runtime.limits().job_timeout)?;
    runtime.drain_rejections(RejectionPolicy::Strict)?;
    Ok(number)
}

struct Sample {
    value: f64,
    micros: f64,
}

// Keep newly created runtimes alive until the clock stops: teardown isn't startup.
fn timed<T>(run: impl FnOnce() -> Result<(f64, T)>) -> Result<Sample> {
    let start = Instant::now();
    let (value, keep_alive) = run()?;
    let micros = start.elapsed().as_secs_f64() * 1e6;
    drop(keep_alive);
    Ok(Sample { value, micros })
}

fn compare<const N: usize>(
    name: &str,
    warmup: usize,
    samples: usize,
    runs: [&mut dyn FnMut() -> Result<Sample>; N],
) -> Result<()> {
    let mut times: [Vec<f64>; N] = std::array::from_fn(|_| Vec::with_capacity(samples));
    let engines = ["V8", "Ibex VM", "Ibex AOT"];
    for i in 0..warmup + samples {
        let mut values = [0.0; N];
        // Rotate the first engine so no engine always follows the same pause.
        for j in 0..N {
            let index = (i + j) % N;
            let sample = runs[index]().map_err(|e| format!("{name} {}: {e}", engines[index]))?;
            values[index] = sample.value;
            if i >= warmup {
                times[index].push(sample.micros);
            }
        }
        if !values[0].is_finite() || values.iter().any(|&value| value != values[0]) {
            return Err(
                format!("{name} sample {i}: {:?} returned {values:?}", &engines[..N]).into(),
            );
        }
    }
    print!("{name:<20}");
    for series in &mut times {
        series.sort_unstable_by(f64::total_cmp);
        print!(
            " {:>10.2} {:>10.2}",
            series[samples / 2],
            series[samples * 95 / 100]
        );
    }
    println!();
    Ok(())
}

fn start_v8(cache: Option<&[u8]>) -> Result<Sample> {
    timed(|| {
        let mut runtime = JsRuntime::new(RuntimeLimits::default())?;
        if let Some(cache) = cache {
            runtime.load_bytecode_module(cache)?;
        } else {
            runtime.load_module("counter.mjs", COUNTER)?;
        }
        let version = runtime.with_module(|s, ns| {
            get_prop(s, ns, "hostApiVersion")?
                .number_value(s)
                .ok_or(PendingException)
        })?;
        Ok((version, runtime))
    })
}

fn start_ibex(input: Input<'_>) -> Result<Sample> {
    timed(|| {
        let mut runtime = Ibex::load(input)?;
        let version = runtime
            .export("hostApiVersion")?
            .as_f64()
            .ok_or("missing hostApiVersion")?;
        Ok((version, runtime))
    })
}

fn main() -> Result<()> {
    init_v8_platform(V8PlatformMode::Protected)?;
    let cache = compile_module_bytecode("counter.mjs", COUNTER)?;
    let counter = aot::counter();
    let workloads = aot::workloads();
    println!(
        "{} / Ibex VM & AOT + Web Core",
        js_runtime::engine_abi_tag()
    );
    println!("Counter bytes: ESM {}, ZGV8 {}", COUNTER.len(), cache.len());
    counter.report("Counter", &[])?;
    workloads.report("Workloads", EXPORTS)?;

    println!(
        "microseconds             V8 p50     V8 p95     VM p50     VM p95    AOT p50    AOT p95"
    );
    println!("Fresh VM + Counter module evaluation (no mount; 3 warmups, 21 samples)");
    compare(
        "source",
        3,
        21,
        [&mut || start_v8(None), &mut || {
            start_ibex(Input::Source("counter.mjs", COUNTER))
        }],
    )?;
    compare(
        "precompiled",
        3,
        21,
        [
            &mut || start_v8(Some(&cache)),
            &mut || start_ibex(Input::Bytecode(counter.bytes)),
            &mut || start_ibex(Input::Native(&counter)),
        ],
    )?;

    let mut original = JsRuntime::new(RuntimeLimits::default())?;
    original.load_module("workloads.mjs", WORKLOADS)?;
    let mut interpreter = Ibex::load(Input::Bytecode(workloads.bytes))?;
    let mut native = Ibex::load(Input::Native(&workloads))?;
    println!("Warm export + microtask checkpoint (64 warmups, 101 samples per workload)");
    for name in EXPORTS {
        compare(
            name,
            64,
            101,
            [
                &mut || timed(|| Ok((run_v8(&mut original, name)?, ()))),
                &mut || timed(|| Ok((interpreter.run(name)?, ()))),
                &mut || timed(|| Ok((native.run(name)?, ()))),
            ],
        )?;
    }
    Ok(())
}

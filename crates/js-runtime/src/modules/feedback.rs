//! Training-only hooks. Ibex's CLI profiler assumes a single module at index zero;
//! in the host, bootstrap scripts precede the app and callbacks can re-enter JS.
use std::{
    any::Any,
    collections::BTreeMap,
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    time::Instant,
};

use ibex_vm::{
    Vm,
    inspect_hooks::{JsBoundaryKind, NativeCallee, ProfilerSink, RawFrame},
};
use sha2::{Digest, Sha256};

use super::ModuleRegistry;

type CallSite = (u32, u32, u32); // module, caller, call-end PC

#[derive(Default)]
struct Feedback {
    stack: Vec<RawFrame>,
    native_depths: Vec<usize>,
    targets: BTreeMap<CallSite, Option<(u32, u64)>>,
}

impl Feedback {
    fn sample(&mut self, vm: &Vm) {
        vm.capture_raw_stack(&mut self.stack);
        for (i, pair) in self.stack.windows(2).enumerate() {
            let (caller, callee) = (pair[0], pair[1]);
            if caller.mod_id != callee.mod_id || self.native_depths.contains(&(i + 1)) {
                continue;
            }
            let key = (caller.mod_id, caller.fn_id, caller.pc);
            let target = self.targets.entry(key).or_insert(Some((callee.fn_id, 0)));
            if let Some((id, hits)) = target {
                if *id == callee.fn_id {
                    *hits += 1;
                } else {
                    *target = None;
                }
            }
        }
    }

    fn write(&self, vm: &Vm, id: u32, dir: &Path) -> io::Result<()> {
        let hash = Sha256::digest(&vm.modules()[id as usize].bytes);
        let file = File::create_new(dir.join(format!("{hash:x}.pgo")))?;
        let mut out = BufWriter::new(file);
        vm.write_pgo_ic_feedback(id, &mut out)?;
        for (&(module, caller, pc), target) in &self.targets {
            if module == id
                && let Some((callee, hits)) = target
            {
                writeln!(out, "call {caller} {pc} {callee} {hits}")?;
            }
        }
        out.flush()
    }
}

impl ProfilerSink for Feedback {
    fn on_js_boundary(&mut self, vm: &Vm, kind: JsBoundaryKind, _: Instant, _: u64) {
        if kind != JsBoundaryKind::TopLevelEnter {
            self.sample(vm);
        }
    }

    fn on_native_enter(&mut self, vm: &Vm, _: NativeCallee, _: Instant, _: u64) {
        self.sample(vm);
        self.native_depths.push(self.stack.len());
    }

    fn on_native_exit(&mut self, _: &Vm, _: NativeCallee, _: Instant, _: u64) {
        self.native_depths.pop();
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

pub(crate) fn attach(vm: &mut Vm) {
    if std::env::var_os("ZGUI_PGO_OUT").is_some() {
        vm.set_profiler(Some(Box::<Feedback>::default()));
    }
}

pub(crate) fn finish(vm: &mut Vm, modules: &ModuleRegistry) {
    let Some(dir) = std::env::var_os("ZGUI_PGO_OUT") else {
        return;
    };
    let Some(sink) = vm.take_profiler() else {
        return;
    };
    let feedback = sink
        .as_any()
        .downcast_ref::<Feedback>()
        .expect("training profiler");
    for (&id, name) in &modules.by_frame {
        if let Err(err) = feedback.write(vm, id, Path::new(&dir)) {
            eprintln!("ibex-pgo: cannot write {name}: {err}");
        }
    }
}

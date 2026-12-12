use ibex_vm::abi::IbexAotFn;

use crate::Result;

include!(concat!(env!("OUT_DIR"), "/sizes.rs"));

// SAFETY: ibex-aot emits immutable C arrays with one nullable IbexAotFn per
// function. build.rs derives both array lengths from the same verified modules.
unsafe extern "C" {
    safe static counter_fns: [Option<IbexAotFn>; COUNTER_COUNT];
    safe static counter_ibc_hash: u64;
    safe static counter_abi_version: u32;
    safe static workloads_fns: [Option<IbexAotFn>; WORKLOADS_COUNT];
    safe static workloads_ibc_hash: u64;
    safe static workloads_abi_version: u32;
}

pub(crate) struct Module {
    pub bytes: &'static [u8],
    pub functions: &'static [Option<IbexAotFn>],
    pub hash: u64,
    pub abi: u32,
}

pub(crate) fn counter() -> Module {
    Module {
        bytes: include_bytes!(concat!(env!("OUT_DIR"), "/counter.ibc")),
        functions: &counter_fns,
        hash: counter_ibc_hash,
        abi: counter_abi_version,
    }
}

pub(crate) fn workloads() -> Module {
    Module {
        bytes: include_bytes!(concat!(env!("OUT_DIR"), "/workloads.ibc")),
        functions: &workloads_fns,
        hash: workloads_ibc_hash,
        abi: workloads_abi_version,
    }
}

impl Module {
    pub fn report(&self, label: &str, workloads: &[&str]) -> Result<()> {
        let compiled = self.functions.iter().flatten().count();
        let view = ibex_bc::verify_module_header(self.bytes).map_err(|e| e.to_string())?;
        println!(
            "{label}: {compiled}/{} native functions, {} IBC bytes",
            self.functions.len(),
            self.bytes.len()
        );
        if compiled == 0 {
            return Err(format!("{label}: empty AOT table").into());
        }
        for name in workloads {
            let native = self.functions.iter().enumerate().any(|(i, entry)| {
                entry.is_some()
                    && view
                        .function_meta(i as u32)
                        .and_then(|f| view.string_entry(f.name_str))
                        .is_some_and(|s| !s.is_two_byte && s.raw == name.as_bytes())
            });
            if !native {
                return Err(format!("{name}: no native entry in AOT table").into());
            }
        }
        Ok(())
    }
}

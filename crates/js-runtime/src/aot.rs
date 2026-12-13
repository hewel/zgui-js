use std::sync::Once;

use ibex_vm::{Vm, abi::IbexAotFn};
use sha2::{Digest, Sha256};

struct Table {
    digest: [u8; 32],
    hash: &'static u64,
    abi: &'static u32,
    functions: &'static [Option<IbexAotFn>],
}

// SAFETY: the host build generates the declarations and C arrays from the same
// verified bytecode. Only immutable arrays, hashes and ABI numbers cross the FFI.
#[allow(unsafe_code)]
mod linked {
    use super::{IbexAotFn, Table};
    include!(concat!(env!("ZGUI_AOT_DIR"), "/tables.rs"));
}

pub(super) fn bind(vm: &mut Vm, id: u32) -> Result<(), String> {
    let digest: [u8; 32] = Sha256::digest(&vm.modules()[id as usize].bytes).into();
    let Some(table) = linked::TABLES.iter().find(|table| table.digest == digest) else {
        // A freshly edited module must not run stale native code.
        return Ok(());
    };
    // load_entry_closure restored the caller; registration acts on the active module.
    let previous = vm.active_module;
    vm.activate_module(id);
    let result = vm.register_aot_functions(*table.hash, *table.abi, table.functions);
    vm.activate_module(previous);
    result?;
    if std::env::var_os("ZGUI_AOT_TRACE").is_some() {
        eprintln!(
            "ibex-aot: module={id} native={}/{}",
            table.functions.iter().flatten().count(),
            table.functions.len()
        );
    }
    Ok(())
}

pub(super) fn observe_native_callback() {
    static FIRST: Once = Once::new();
    FIRST.call_once(|| {
        if std::env::var_os("ZGUI_AOT_TRACE").is_some() {
            eprintln!("ibex-aot: host callback from native frame");
        }
    });
}

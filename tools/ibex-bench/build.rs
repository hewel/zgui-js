#[path = "src/compiler.rs"]
mod compiler;

use std::{env, error::Error, fs, io::Write, path::PathBuf};

use ibex_aot::{EmitOptions, emit_c_module_with_options};

fn main() -> Result<(), Box<dyn Error>> {
    let bundles = PathBuf::from("../../target/ibex-bench").canonicalize()?;
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    println!("cargo:rustc-env=BENCH_DIR={}", bundles.display());
    let mut sizes = fs::File::create(out.join("sizes.rs"))?;
    let mut native = cc::Build::new();
    for name in ["counter", "workloads"] {
        let filename = format!("{name}.mjs");
        let path = bundles.join(&filename);
        println!("cargo:rerun-if-changed={}", path.display());
        let ibc = compiler::compile(&filename, &fs::read_to_string(path)?)?;
        let c = emit_c_module_with_options(
            &ibc,
            &EmitOptions {
                emit_main: false,
                symbol_prefix: name.to_owned(),
                ..EmitOptions::default()
            },
        )?;
        let count = ibex_bc::verify_module_header(&ibc)
            .map_err(|e| e.to_string())?
            .header
            .num_functions;
        writeln!(
            sizes,
            "const {}_COUNT: usize = {count};",
            name.to_uppercase()
        )?;
        let source = out.join(format!("{name}.c"));
        fs::write(&source, c)?;
        fs::write(out.join(format!("{name}.ibc")), ibc)?;
        native.file(source);
    }
    native
        .compiler("clang")
        .std("gnu11")
        .opt_level(3)
        .flag("-ffp-contract=off")
        .flag("-fno-fast-math")
        .warnings(false)
        .compile("bench_aot");
    Ok(())
}

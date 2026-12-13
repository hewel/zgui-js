use std::{env, fs, path::PathBuf};

fn compile_bootstrap() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    for (name, filename) in [
        ("finalization_registry", "<FinalizationRegistry>"),
        ("web_url", "<script>"),
        ("web_text", "<script>"),
        ("web_events", "<script>"),
        ("web_crypto", "<script>"),
    ] {
        let path = format!("src/{name}.js");
        println!("cargo:rerun-if-changed={path}");
        let options = ibex_compile::CompileOptions {
            filename: filename.into(),
            is_script: true,
            ..Default::default()
        };
        let source = fs::read_to_string(&path).expect("read bootstrap script");
        let bytes = ibex_compile::compile_source(&source, &options)
            .unwrap_or_else(|err| panic!("cannot compile {path}: {err}"));
        fs::write(out.join(format!("{name}.ibc")), bytes).expect("write bootstrap bytecode");
    }
}

fn main() {
    compile_bootstrap();
}

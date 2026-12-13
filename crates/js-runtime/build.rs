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
    println!("cargo:rustc-check-cfg=cfg(zgui_aot, zgui_pgo_train)");
    println!("cargo:rerun-if-env-changed=ZGUI_AOT_DIR");
    println!("cargo:rerun-if-env-changed=ZGUI_PGO_TRAIN");
    if env::var_os("ZGUI_PGO_TRAIN").as_deref() == Some("1".as_ref()) {
        assert!(
            env::var_os("ZGUI_AOT_DIR").is_none(),
            "train on IBC, not AOT"
        );
        println!("cargo:rustc-cfg=zgui_pgo_train");
    }
    let Some(dir) = env::var_os("ZGUI_AOT_DIR") else {
        return;
    };
    // Trusted toolchain output only. Never load native code from a runtime package.
    let dir = PathBuf::from(dir)
        .canonicalize()
        .expect("AOT build directory");
    for file in ["tables.rs", "libzgui_aot.a"] {
        println!("cargo:rerun-if-changed={}", dir.join(file).display());
    }
    println!("cargo:rustc-cfg=zgui_aot");
    println!("cargo:rustc-env=ZGUI_AOT_DIR={}", dir.display());
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static=zgui_aot");
}

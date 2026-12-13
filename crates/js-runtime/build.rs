use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

fn collect_sources(dir: &str, extensions: &[&str], files: &mut Vec<String>) {
    println!("cargo:rerun-if-changed=../../{dir}");
    for entry in fs::read_dir(format!("../../{dir}")).expect("read ABI source directory") {
        let entry = entry.expect("read ABI source entry");
        let name = entry.file_name();
        let name = name.to_str().expect("UTF-8 ABI source name");
        if entry.file_type().expect("ABI source type").is_dir() {
            if !matches!(name, "target" | ".git" | "node_modules") {
                collect_sources(&format!("{dir}/{name}"), extensions, files);
            }
        } else if name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| extensions.contains(&ext))
        {
            files.push(format!("{dir}/{name}"));
        }
    }
}

fn emit_abi_fingerprint() {
    let mut files = vec![
        "vendor/ibex/REVISION".to_owned(),
        "vendor/ibex/Cargo.toml".to_owned(),
        "crates/js-runtime/src/modules.rs".to_owned(),
        "crates/js-runtime/src/code_cache.rs".to_owned(),
    ];
    collect_sources("vendor/ibex/crates", &["rs", "c", "h", "toml"], &mut files);
    collect_sources("crates/js-runtime/src/modules", &["rs"], &mut files);
    files.sort_unstable();

    let mut hash = Sha256::new();
    for name in files {
        println!("cargo:rerun-if-changed=../../{name}");
        let bytes = fs::read(format!("../../{name}"))
            .unwrap_or_else(|err| panic!("cannot read ABI source {name}: {err}"));
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let digest = format!("{:x}", hash.finalize());
    println!(
        "cargo:rustc-env=ZGUI_IBEX_ABI_FINGERPRINT={}",
        &digest[..16]
    );
}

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
    emit_abi_fingerprint();
    compile_bootstrap();
}

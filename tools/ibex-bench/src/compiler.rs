use ibex_compile::{CompileError, CompileOptions, compile_module_with_exports};

pub(crate) fn compile(name: &str, source: &str) -> Result<Vec<u8>, CompileError> {
    compile_module_with_exports(
        source,
        &CompileOptions {
            filename: name.to_owned(),
            ..CompileOptions::default()
        },
    )
}

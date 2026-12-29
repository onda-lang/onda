//! Build the LLVM target shim and register scalar libm addresses for ORC.
use std::{env, fmt::Write, fs, path::Path};

#[path = "../src/vector_math_spec.rs"]
mod spec;

use super::llvm_link::{render_target_init_inc, SelectedAotTarget};

pub fn build(llvm: &Path, selected_targets: Option<&[SelectedAotTarget]>) {
    println!("cargo:rerun-if-changed=native");
    println!("cargo:rerun-if-changed=build/vector_math.rs");
    println!("cargo:rerun-if-changed=src/vector_math_spec.rs");
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .opt_level(2)
        // Feature queries use inline accessors from this LLVM installation's
        // headers; LLVM-C shared libraries need not export C++ Support symbols.
        .define("LLVM_DISABLE_ABI_BREAKING_CHECKS_ENFORCING", "1")
        .include(llvm.join("include"))
        .include(out);

    if let Some(targets) = selected_targets {
        fs::write(
            out.join("onda_target_init.inc"),
            render_target_init_inc(targets),
        )
        .unwrap();
    } else {
        build.define("ONDA_LLVM_INIT_ALL_TARGETS", "1");
    }

    // Keep initialization beside the LLVM libraries in Onda's archive.
    // A wrapper in a later dependency archive fails with GNU ld.
    build
        .file("native/target.cpp")
        .warnings(false)
        .compile("onda_target");

    // Scalar tails still use platform libm. Register addresses for ORC because
    // a statically linked Windows CRT need not export them for dynamic lookup.
    let mut names = Vec::new();
    for &(operation, _, _) in spec::FUNCTIONS {
        names.push(operation.to_owned());
        names.push(format!("{operation}f"));
    }
    let mut symbols = format!(
        "fn scalar_symbols() -> [(&'static CStr, u64); {}] {{\n[\n",
        names.len()
    );
    for name in names {
        // Only the address is observed; LLVM owns the scalar function signature.
        writeln!(symbols, "{{ unsafe extern \"C\" {{ #[link_name = \"{name}\"] fn symbol(); }} (c\"{name}\", symbol as *const () as u64) }},").unwrap();
    }
    symbols.push_str("]\n}\n");
    fs::write(out.join("scalar_math_symbols.rs"), symbols).unwrap();
}

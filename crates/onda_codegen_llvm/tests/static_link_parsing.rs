#[path = "../build/llvm_link.rs"]
#[allow(dead_code)]
mod llvm_link;

use llvm_link::{
    parse_static_llvm_libnames, parse_system_libs, render_target_init_inc, selected_aot_targets,
    static_llvm_components, SystemLib,
};

#[test]
fn parses_homebrew_macos_system_libs_preserving_search_dirs() {
    let parsed = parse_system_libs("-lm /opt/homebrew/lib/libz3.dylib -lz -lzstd -lxml2");
    assert_eq!(parsed.search_dirs, vec!["/opt/homebrew/lib"]);
    assert_eq!(
        parsed.libs,
        vec![
            SystemLib::Dylib("m".into()),
            SystemLib::Dylib("z3".into()),
            SystemLib::Dylib("z".into()),
            SystemLib::Dylib("zstd".into()),
            SystemLib::Dylib("xml2".into()),
        ]
    );
}

#[test]
fn parses_static_archives_search_flags_frameworks_and_verbatim_so() {
    let parsed = parse_system_libs(
        "-L/opt/homebrew/opt/zstd/lib -L /custom/lib \
         /opt/homebrew/opt/z3/lib/libz3.a \
         /usr/lib/x86_64-linux-gnu/libz3.so.4 \
         -l:libffi.so.8 -framework CoreFoundation -Wl,-rpath,/ignored",
    );
    assert_eq!(
        parsed.search_dirs,
        vec![
            "/opt/homebrew/opt/zstd/lib",
            "/custom/lib",
            "/opt/homebrew/opt/z3/lib",
            "/usr/lib/x86_64-linux-gnu",
        ]
    );
    assert_eq!(
        parsed.libs,
        vec![
            SystemLib::Static("z3".into()),
            SystemLib::DylibVerbatim("libz3.so.4".into()),
            SystemLib::DylibVerbatim("libffi.so.8".into()),
            SystemLib::Framework("CoreFoundation".into()),
        ]
    );
}

#[test]
fn parses_windows_system_libs_and_ignores_linker_flags() {
    let parsed = parse_system_libs(
        "psapi.lib shell32.lib \"C:\\Program Files\\LLVM\\lib\\z3.lib\" -delayload:shell32.dll",
    );
    assert_eq!(parsed.search_dirs, vec!["C:\\Program Files\\LLVM\\lib"]);
    assert_eq!(
        parsed.libs,
        vec![
            SystemLib::Dylib("psapi".into()),
            SystemLib::Dylib("shell32".into()),
            SystemLib::Dylib("z3".into()),
        ]
    );
}

#[test]
fn parses_static_llvm_libnames_in_order_without_duplicates() {
    let libs = parse_static_llvm_libnames(
        "libLLVMOrcJIT.a libLLVMCore.a libLLVMSupport.a libLLVMCore.a LLVMTarget.lib",
    );
    assert_eq!(
        libs,
        vec!["LLVMOrcJIT", "LLVMCore", "LLVMSupport", "LLVMTarget"]
    );
}

#[test]
fn selects_only_supported_aot_targets_and_matches_rendered_init() {
    let homebrew_targets = "AArch64 AMDGPU ARM AVR BPF Hexagon Lanai LoongArch Mips MSP430 \
                            NVPTX PowerPC RISCV Sparc SystemZ VE WebAssembly X86 XCore";
    let selected = selected_aot_targets(homebrew_targets);
    let names: Vec<_> = selected.iter().map(|t| t.target_name).collect();
    assert_eq!(names, vec!["X86", "AArch64", "ARM", "WebAssembly"]);

    let components = static_llvm_components(&selected);
    assert_eq!(
        components,
        vec![
            "core",
            "orcjit",
            "native",
            "passes",
            "x86",
            "aarch64",
            "arm",
            "webassembly",
        ]
    );

    let init_inc = render_target_init_inc(&selected);
    assert!(init_inc.contains("LLVMInitializeNativeTarget();"));
    assert!(init_inc.contains("LLVMInitializeX86TargetInfo();"));
    assert!(init_inc.contains("LLVMInitializeAArch64AsmParser();"));
    assert!(init_inc.contains("LLVMInitializeARMTargetMC();"));
    assert!(init_inc.contains("LLVMInitializeWebAssemblyAsmPrinter();"));
    assert!(!init_inc.contains("AMDGPU"));
    assert!(!init_inc.contains("AVR"));
    assert!(!init_inc.contains("BPF"));
}

#[test]
fn bootstrap_target_subset_omits_unbuilt_arm() {
    let selected = selected_aot_targets("X86 AArch64 WebAssembly");
    let names: Vec<_> = selected.iter().map(|t| t.target_name).collect();
    assert_eq!(names, vec!["X86", "AArch64", "WebAssembly"]);
    let init_inc = render_target_init_inc(&selected);
    assert!(!init_inc.contains("LLVMInitializeARM"));
}

use std::env;
#[cfg(target_os = "windows")]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "build/llvm_link.rs"]
mod llvm_link;
#[path = "build/vector_math.rs"]
mod vector_math;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LinkMode {
    Shared,
    Static,
}

fn main() {
    if env::var_os("CARGO_FEATURE_LLVM_ORC").is_none() {
        return;
    }

    println!("cargo:rerun-if-env-changed=LLVM_SYS_211_PREFIX");
    println!("cargo:rerun-if-env-changed=ONDA_LLVM_LINK_MODE");
    println!("cargo:rerun-if-changed=build/llvm_link.rs");

    let Some(prefix) = env::var_os("LLVM_SYS_211_PREFIX") else {
        panic!(
            "LLVM_SYS_211_PREFIX must point to an LLVM 21 installation with headers and libraries"
        );
    };

    let prefix_path = PathBuf::from(prefix);
    let link_mode = detect_link_mode(&prefix_path);
    let selected_targets = match link_mode {
        LinkMode::Static => {
            let llvm_config = llvm_config_path(&prefix_path);
            let built_targets = run_llvm_config(&llvm_config, &["--targets-built"]);
            Some(llvm_link::selected_aot_targets(&built_targets))
        }
        LinkMode::Shared => llvm_config_path_opt(&prefix_path).map(|llvm_config| {
            let built_targets = run_llvm_config(&llvm_config, &["--targets-built"]);
            llvm_link::selected_aot_targets(&built_targets)
        }),
    };

    vector_math::build(&prefix_path, selected_targets.as_deref());
    let lib_dir = prefix_path.join("lib");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());

    match link_mode {
        LinkMode::Shared => {
            println!("cargo:rustc-link-lib=dylib=LLVM-C");
            #[cfg(target_os = "windows")]
            copy_llvm_runtime_dlls(&prefix_path);
        }
        LinkMode::Static => {
            let llvm_config = llvm_config_path(&prefix_path);
            let selected_targets = selected_targets
                .as_deref()
                .expect("static mode resolves selected AOT targets");
            link_static_llvm_components(&llvm_config, selected_targets);
        }
    }
}

fn detect_link_mode(prefix_path: &Path) -> LinkMode {
    let requested = env::var("ONDA_LLVM_LINK_MODE")
        .ok()
        .map(|v| v.to_ascii_lowercase());

    match requested.as_deref() {
        Some("static") => LinkMode::Static,
        Some("shared") | Some("dynamic") | Some("dylib") => {
            if has_shared_llvm_c(prefix_path) {
                LinkMode::Shared
            } else {
                panic!(
                    "ONDA_LLVM_LINK_MODE=shared requested, but no shared LLVM-C runtime found under '{}'.",
                    prefix_path.display()
                );
            }
        }
        Some("auto") | None => {
            if has_shared_llvm_c(prefix_path) {
                LinkMode::Shared
            } else {
                LinkMode::Static
            }
        }
        Some(other) => {
            panic!("Unsupported ONDA_LLVM_LINK_MODE='{other}'. Use auto|shared|static.");
        }
    }
}

fn has_shared_llvm_c(prefix_path: &Path) -> bool {
    let lib_dir = prefix_path.join("lib");
    let bin_dir = prefix_path.join("bin");

    let has_import_or_stub = lib_dir.join("LLVM-C.lib").exists()
        || lib_dir.join("libLLVM-C.so").exists()
        || lib_dir.join("libLLVM-C.dylib").exists();

    let has_runtime = bin_dir.join("LLVM-C.dll").exists()
        || bin_dir.join("libLLVM-C.so").exists()
        || bin_dir.join("libLLVM-C.dylib").exists()
        || lib_dir.join("libLLVM-C.so").exists()
        || lib_dir.join("libLLVM-C.dylib").exists();

    has_import_or_stub && has_runtime
}

fn link_static_llvm_components(
    llvm_config: &Path,
    selected_targets: &[llvm_link::SelectedAotTarget],
) {
    let components = llvm_link::static_llvm_components(selected_targets);
    let llvm_libs =
        run_llvm_config_with_components(llvm_config, &["--link-static", "--libnames"], &components);
    let system_libs = run_llvm_config_with_components(
        llvm_config,
        &["--link-static", "--system-libs"],
        &components,
    );

    for name in llvm_link::parse_static_llvm_libnames(&llvm_libs) {
        println!("cargo:rustc-link-lib=static={name}");
    }

    let parsed_system_libs = llvm_link::parse_system_libs(&system_libs);
    for dir in parsed_system_libs.search_dirs {
        println!("cargo:rustc-link-search=native={dir}");
    }
    for lib in parsed_system_libs.libs {
        match lib {
            llvm_link::SystemLib::Dylib(name) => println!("cargo:rustc-link-lib=dylib={name}"),
            llvm_link::SystemLib::DylibVerbatim(name) => {
                println!("cargo:rustc-link-lib=dylib:+verbatim={name}");
            }
            llvm_link::SystemLib::Static(name) => println!("cargo:rustc-link-lib=static={name}"),
            llvm_link::SystemLib::Framework(name) => {
                println!("cargo:rustc-link-lib=framework={name}");
            }
        }
    }

    link_cpp_runtime_for_static_llvm();
}

fn link_cpp_runtime_for_static_llvm() {
    #[cfg(target_os = "linux")]
    println!("cargo:rustc-link-lib=dylib=stdc++");

    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-lib=dylib=c++");
}

fn llvm_config_path_opt(prefix_path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let path = prefix_path.join("bin").join("llvm-config.exe");
    #[cfg(not(target_os = "windows"))]
    let path = prefix_path.join("bin").join("llvm-config");

    path.exists().then_some(path)
}

fn llvm_config_path(prefix_path: &Path) -> PathBuf {
    llvm_config_path_opt(prefix_path).unwrap_or_else(|| {
        #[cfg(target_os = "windows")]
        let expected = prefix_path.join("bin").join("llvm-config.exe");
        #[cfg(not(target_os = "windows"))]
        let expected = prefix_path.join("bin").join("llvm-config");
        panic!(
            "llvm-config not found at '{}'. Set LLVM_SYS_211_PREFIX to a valid LLVM install.",
            expected.display()
        );
    })
}

fn run_llvm_config(llvm_config: &Path, args: &[&str]) -> String {
    let out = Command::new(llvm_config)
        .args(args)
        .output()
        .unwrap_or_else(|err| {
            panic!(
                "failed to execute '{}' with args {:?}: {err}",
                llvm_config.display(),
                args
            )
        });

    if !out.status.success() {
        panic!(
            "llvm-config failed with args {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn run_llvm_config_with_components(
    llvm_config: &Path,
    base_args: &[&str],
    components: &[String],
) -> String {
    let mut args = base_args
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect::<Vec<_>>();
    args.extend(components.iter().cloned());
    let args_ref = args.iter().map(|arg| arg.as_str()).collect::<Vec<_>>();
    run_llvm_config(llvm_config, &args_ref)
}

#[cfg(target_os = "windows")]
fn copy_llvm_runtime_dlls(prefix_path: &Path) {
    let bin_dir = prefix_path.join("bin");
    if !bin_dir.exists() {
        println!(
            "cargo:warning=LLVM bin directory does not exist: {}",
            bin_dir.display()
        );
        return;
    }

    let out_dir = match env::var_os("OUT_DIR") {
        Some(v) => PathBuf::from(v),
        None => {
            println!("cargo:warning=OUT_DIR is not set; skipping LLVM DLL staging");
            return;
        }
    };
    let Some(profile_dir) = out_dir.ancestors().nth(3) else {
        println!(
            "cargo:warning=failed to resolve Cargo profile dir from OUT_DIR '{}'",
            out_dir.display()
        );
        return;
    };
    let deps_dir = profile_dir.join("deps");
    if let Err(err) = fs::create_dir_all(&deps_dir) {
        println!(
            "cargo:warning=failed to create deps dir '{}': {err}",
            deps_dir.display()
        );
        return;
    }

    let entries = match fs::read_dir(&bin_dir) {
        Ok(v) => v,
        Err(err) => {
            println!(
                "cargo:warning=failed to list LLVM bin dir '{}': {err}",
                bin_dir.display()
            );
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|v| v.to_str())
            .map(|v| v.eq_ignore_ascii_case("dll"))
            .unwrap_or(false);
        if !ext {
            continue;
        }
        let Some(file_name) = path.file_name() else {
            continue;
        };
        let dst = deps_dir.join(file_name);
        if let Err(err) = fs::copy(&path, &dst) {
            println!(
                "cargo:warning=failed to copy '{}' -> '{}': {err}",
                path.display(),
                dst.display()
            );
        }
    }
}

//! With the `stockmark` feature: copy the llama.cpp libraries built by llama-cpp-sys-2
//! (llama.dll, ggml*.dll, mtmd.dll) next to the program in the build output, and the
//! ggml backends (ggml-vulkan.dll, ggml-cpu-*.dll) into `ggml-backends` there, where
//! StrataPDF loads them from (and the release package takes them from). llama-cpp-sys-2
//! links its libraries there too, but keeps files already present, so libraries of an
//! older llama.cpp would stay.

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let (Ok(root), Ok(out)) = (std::env::var("DEP_LLAMA_ROOT"), std::env::var("OUT_DIR")) else { return };
    let root = PathBuf::from(root);
    // OUT_DIR is <target>/<profile>/build/<pkg>-<hash>/out.
    let Some(profile_dir) = Path::new(&out).ancestors().nth(3) else { return };
    let backends = std::env::var("DEP_LLAMA_BACKENDS_DIR").map(PathBuf::from).unwrap_or_else(|_| root.join("backends"));
    copy_dlls(&root.join("bin"), profile_dir);
    copy_dlls(&backends, &profile_dir.join("ggml-backends"));
    // Examples and tests run from these (and find the backends where they were built).
    for sub in ["examples", "deps"] {
        if profile_dir.join(sub).is_dir() {
            copy_dlls(&root.join("bin"), &profile_dir.join(sub));
        }
    }
}

fn copy_dlls(from: &Path, to: &Path) {
    let Ok(entries) = std::fs::read_dir(from) else {
        println!("cargo:warning=llama.cpp libraries not found in {}", from.display());
        return;
    };
    if let Err(e) = std::fs::create_dir_all(to) {
        println!("cargo:warning={}: {e}", to.display());
        return;
    }
    for e in entries.flatten() {
        let p = e.path();
        if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dll") || x == "so" || x == "dylib") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", p.display());
        let dst = to.join(e.file_name());
        let same = |a: &Path, b: &Path| match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.len() == b.len() && a.modified().ok() == b.modified().ok(),
            _ => false,
        };
        if same(&p, &dst) {
            continue;
        }
        // Removed first: it may be a hard link into another build's output, which a copy
        // would overwrite. (A running program holds its libraries: a failure is only a
        // warning.)
        let _ = std::fs::remove_file(&dst);
        if let Err(err) = std::fs::copy(&p, &dst) {
            println!("cargo:warning=copying {} to {}: {err}", p.display(), dst.display());
        }
    }
}

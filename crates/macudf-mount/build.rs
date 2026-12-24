use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    println!("cargo:rerun-if-changed=src/macos_fuse3.c");
    println!("cargo:rerun-if-changed=src/macos_fuse3.h");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let obj_path = out_dir.join("macos_fuse3.o");
    let lib_path = out_dir.join("libmacudf_macos_fuse3.a");

    let deployment_target =
        env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "15.0".to_string());
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let clang_arch = match target_arch.as_str() {
        "aarch64" => Some("arm64"),
        "x86_64" => Some("x86_64"),
        _ => None,
    };

    let mut cmd = Command::new("clang");
    cmd.args([
        "-c",
        "-O2",
        "-Wall",
        "-Wextra",
        &format!("-mmacosx-version-min={deployment_target}"),
    ]);
    if let Some(arch) = clang_arch {
        cmd.args(["-arch", arch]);
    }

    // Optional macFUSE 5 libfuse3 headers at build time; runtime loading is always via dlopen().
    // When headers are absent (e.g. clean Mac or CI), macos_fuse3.c uses built-in minimal ABI declarations.
    if Path::new("/usr/local/include/fuse3/fuse.h").exists() {
        cmd.args(["-DHAVE_MACFUSE3_HEADERS", "-I/usr/local/include/fuse3"]);
    }

    let status = cmd
        .args(["src/macos_fuse3.c", "-o"])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke clang");
    assert!(status.success(), "clang failed compiling src/macos_fuse3.c");

    let status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar");
    assert!(status.success(), "ar failed archiving libmacudf_macos_fuse3.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=macudf_macos_fuse3");
}

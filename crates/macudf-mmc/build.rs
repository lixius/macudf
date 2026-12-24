use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    println!("cargo:rerun-if-changed=src/macos_scsi.c");
    println!("cargo:rerun-if-changed=src/macos_scsi.h");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let obj_path = out_dir.join("macos_scsi.o");
    let lib_path = out_dir.join("libmacudf_macos_scsi.a");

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
        "-Wno-deprecated-declarations",
        &format!("-mmacosx-version-min={deployment_target}"),
    ]);
    if let Some(arch) = clang_arch {
        cmd.args(["-arch", arch]);
    }
    let status = cmd
        .args(["src/macos_scsi.c", "-o"])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke clang");
    assert!(status.success(), "clang failed compiling src/macos_scsi.c");

    let status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar");
    assert!(status.success(), "ar failed archiving libmacudf_macos_scsi.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=macudf_macos_scsi");
    println!("cargo:rustc-link-lib=framework=IOKit");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=DiskArbitration");
}

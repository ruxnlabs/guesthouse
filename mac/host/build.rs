// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=shim/xpc_client.m");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out.join("xpc_client.o");
    let status = Command::new("clang")
        .args([
            "-fobjc-arc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-mmacosx-version-min=26.0",
            "-c",
            "shim/xpc_client.m",
            "-o",
        ])
        .arg(&obj)
        .status()
        .expect("invoke clang for xpc_client.m");
    assert!(status.success(), "clang failed compiling shim/xpc_client.m");

    let lib = out.join("libhost_xpc_client.a");
    let _ = std::fs::remove_file(&lib);
    let status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("invoke ar for libhost_xpc_client.a");
    assert!(status.success(), "ar failed archiving libhost_xpc_client.a");

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=host_xpc_client");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=Security");
}

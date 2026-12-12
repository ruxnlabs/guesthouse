//! On Windows: the exe's icon and version information. Elsewhere the crate is a stub and this
//! does nothing.
//!
//! The exe's manifest (per-monitor DPI awareness, Common Controls v6, run as the invoker) is GPUI's
//! own: its build embeds one in every Windows program that links it, and a second manifest of ours
//! is a duplicate resource the linker refuses. The installer asks for its rights itself, when it
//! starts its elevated part.
//!
//! The build may run on another system (the guest's setup is built on a Mac, for
//! aarch64-pc-windows-gnullvm, with llvm-mingw's llvm-windres on PATH): what decides is the
//! target, not the machine that builds.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/setup.ico");
    // The DLLs the exe imports come from System32 only, never from the folder it is in
    // (LOAD_LIBRARY_SEARCH_SYSTEM32 as its dependent load flags): the elevated part is this same
    // file run from where it was downloaded, and its imports are found before any of its code
    // runs. What it loads by name later comes from System32 too (src/system.rs,
    // `safe_dll_search`). The release is built with MSVC's linker, the one that takes this.
    if std::env::var("CARGO_CFG_TARGET_ENV").ok().as_deref() == Some("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
    // lld's word for the same, where the linker is llvm-mingw's.
    if std::env::var("CARGO_CFG_TARGET_ABI").ok().as_deref() == Some("llvm") {
        println!("cargo:rustc-link-arg-bins=-Wl,--dependent-load-flag,0x800");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        windows_only();
    }
}

fn windows_only() {
    let icon = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets/setup.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon(icon.to_str().expect("icon path"));
    // The UAC prompt names the program by its description.
    // The `guest` feature makes the graphics driver's setup for a Windows machine on a Mac, and
    // `tools` Guesthouse Tools for an x64 Windows machine on a PC (src/product.rs).
    let (product, file) = if std::env::var_os("CARGO_FEATURE_GUEST").is_some() {
        ("Guesthouse Graphics", "guesthouse-guest-setup")
    } else if std::env::var_os("CARGO_FEATURE_TOOLS").is_some() {
        ("Guesthouse Tools", "guesthouse-tools-setup")
    } else {
        ("Guesthouse", "guesthouse-setup")
    };
    res.set("ProductName", product);
    res.set("FileDescription", &format!("{product} setup"));
    res.set("CompanyName", "RUXN LLC");
    res.set("LegalCopyright", "Copyright (C) 2026 RUXN LLC and contributors");
    res.set("OriginalFilename", &format!("{file}.exe"));
    res.set("InternalName", file);
    res.compile().expect("embed the installer's icon");
}

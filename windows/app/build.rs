//! On Windows: the exe's icon and name. Elsewhere the crate is a stub and this does nothing.
//!
//! The exe's manifest (per-monitor DPI awareness, Common Controls v6, run as the invoker) is GPUI's
//! own: its build embeds one in every Windows program that links it, and a second manifest of ours
//! is a duplicate resource the linker refuses.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/guesthouse.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        windows_only();
    }
}

#[cfg(windows)]
fn windows_only() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let icon = std::path::Path::new(&manifest_dir).join("assets/guesthouse.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon(icon.to_str().expect("the icon's path is text"));
    res.set("ProductName", "Guesthouse");
    res.set("FileDescription", "Guesthouse");
    res.set("CompanyName", "RUXN LLC");
    res.set("LegalCopyright", "Copyright (C) 2026 RUXN LLC and contributors");
    res.set("OriginalFilename", "guesthouse-app.exe");
    res.set("InternalName", "guesthouse-app");
    res.compile().expect("embed the app's icon");
}

/// A build for Windows from another system has no icon resource compiler.
#[cfg(not(windows))]
fn windows_only() {}

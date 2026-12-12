//! For Windows: the exe's icon, which is the host app's, and its name. Elsewhere this does nothing.
//!
//! The exe's manifest (per-monitor DPI awareness, Common Controls v6, run as the invoker) is GPUI's
//! own, as in the host app's build. What decides is the target, not the system that builds: a build
//! on Linux uses MinGW's windres.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../../windows/app/assets/guesthouse.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        windows_only();
    }
}

fn windows_only() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let icon = std::path::Path::new(&manifest_dir).join("../../../windows/app/assets/guesthouse.ico");
    let mut res = winresource::WindowsResource::new();
    // Resource 1, which the tray loads too (src/windows/tray.rs).
    res.set_icon(icon.to_str().expect("the icon's path is text"));
    res.set("ProductName", "Guesthouse");
    res.set("FileDescription", "Guesthouse");
    res.set("CompanyName", "RUXN LLC");
    res.set("LegalCopyright", "Copyright (C) 2026 RUXN LLC and contributors");
    res.set("OriginalFilename", "guesthouse-guest-app.exe");
    res.set("InternalName", "guesthouse-guest-app");
    res.compile().expect("embed the app's icon");
}

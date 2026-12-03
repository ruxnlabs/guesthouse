//! On Windows: the viewer's icon, Guesthouse's own (the app's file), so its window shows it.
//! Elsewhere this does nothing.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../app/assets/guesthouse.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        windows_only();
    }
}

#[cfg(windows)]
fn windows_only() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let icon = std::path::Path::new(&manifest_dir).join("../app/assets/guesthouse.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon(icon.to_str().expect("the icon's path is text"));
    res.set("ProductName", "Guesthouse");
    res.set("FileDescription", "Guesthouse viewer");
    res.set("CompanyName", "RUXN LLC");
    res.set("LegalCopyright", "Copyright (C) 2026 RUXN LLC and contributors");
    res.compile().expect("embed the viewer's icon");
}

#[cfg(not(windows))]
fn windows_only() {}

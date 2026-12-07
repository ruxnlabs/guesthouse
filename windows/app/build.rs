//! On Windows: the exe's icon, name, DPI awareness, and Common Controls v6 manifest.
//! Elsewhere the crate is a stub and this does nothing.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/guesthouse.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        windows_only();
    }
}

#[cfg(windows)]
const APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
    <asmv3:application>
        <asmv3:windowsSettings>
            <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true</dpiAware>
            <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
        </asmv3:windowsSettings>
    </asmv3:application>
    <dependency>
        <dependentAssembly>
            <assemblyIdentity
                type="win32"
                name="Microsoft.Windows.Common-Controls"
                version="6.0.0.0"
                processorArchitecture="*"
                publicKeyToken="6595b64144ccf1df"
                language="*" />
        </dependentAssembly>
    </dependency>
</assembly>"#;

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
    res.set_manifest(APP_MANIFEST);
    res.compile().expect("embed the app's icon and manifest");
}

/// A build for Windows from another system has no icon resource compiler.
#[cfg(not(windows))]
fn windows_only() {}

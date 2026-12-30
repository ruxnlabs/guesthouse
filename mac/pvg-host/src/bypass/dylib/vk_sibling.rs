// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pre-sandbox discovery and preloading of sibling `libvulkan_kosmickrisp.dylib` for
//! `KOSM_FEATURE_VK_SPLIT`.
//!
//! `guesthouse-pvg-host` enters its Seatbelt sandbox (`sandbox::enter`) after loading
//! `libkosm_host.dylib` and before `kosm_host_start()` runs on `SETUP`. Because the sandbox
//! denies `file-map-executable` outside `/System/Library/*` and `/usr/lib`, a post-sandbox
//! `dlopen()` of a fresh `libvulkan_kosmickrisp.dylib` fails unless it was already mapped
//! pre-sandbox. Preloading the sibling here (using the exact `dladdr` directory prefix
//! `kosm_host_vk.c` queries) lets `libkosm_host.dylib`'s `dlopen(path, RTLD_NOW | RTLD_LOCAL)`
//! resolve the already-loaded image cleanly without extra config or wider sandbox permissions.

use std::ffi::{CStr, CString, OsStr, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Optional sibling native Vulkan ICD loaded by `libkosm_host.dylib` for `KOSM_FEATURE_VK_SPLIT`.
pub const SIBLING_VK: &str = "libvulkan_kosmickrisp.dylib";
/// Development override naming an explicit `libvulkan_kosmickrisp.dylib` path.
pub const ENV_VK_LIB: &str = "GUESTHOUSE_KOSM_VK_LIB";

/// Resolves the sibling `libvulkan_kosmickrisp.dylib` path matching Mesa's `kvk_resolve_dylib_path`:
/// explicit non-empty `env_override` wins, otherwise `SIBLING_VK` beside `loaded_host_path`
/// (from `dladdr(kosm_host_start)`) or `requested_host_path`.
pub(super) fn resolve_sibling_vk_path(
    env_override: Option<&OsStr>,
    loaded_host_path: Option<&Path>,
    requested_host_path: &Path,
) -> Option<PathBuf> {
    if let Some(ov) = env_override.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(ov));
    }
    let base = loaded_host_path.unwrap_or(requested_host_path);
    let dir = base.parent()?;
    if dir.as_os_str().is_empty() {
        return Some(PathBuf::from(SIBLING_VK));
    }
    Some(dir.join(SIBLING_VK))
}

fn dladdr_path(sym: *const c_void) -> Option<PathBuf> {
    // SAFETY: `Dl_info` is a plain C struct; zero-initialization is valid.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: `sym` is a live symbol pointer returned by `dlsym`.
    if unsafe { libc::dladdr(sym, &raw mut info) } == 0 || info.dli_fname.is_null() {
        return None;
    }
    // SAFETY: `dli_fname` is a NUL-terminated path owned by dyld for the loaded image.
    let bytes = unsafe { CStr::from_ptr(info.dli_fname) }.to_bytes();
    (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)))
}

/// Preloads optional sibling `libvulkan_kosmickrisp.dylib` before Seatbelt entry so
/// `libkosm_host.dylib`'s post-sandbox `dlopen` hits the already-mapped dyld image.
///
/// Missing siblings return quietly (Metal-only bundles omit it).
pub(super) fn preload_sibling_vk(start_sym: *const c_void, host_path: &Path) {
    let env_override = guesthouse_helper_mac::environment::development(ENV_VK_LIB);
    let loaded_host = dladdr_path(start_sym);
    let Some(vk_path) =
        resolve_sibling_vk_path(env_override.as_deref(), loaded_host.as_deref(), host_path)
    else {
        return;
    };
    if !vk_path.is_file() {
        return;
    }
    let Ok(cpath) = CString::new(vk_path.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `cpath` is NUL-terminated; the handle stays open for the lifetime of the process so
    // `libkosm_host`'s subsequent `dlopen(path, RTLD_NOW | RTLD_LOCAL)` finds the already-mapped
    // image inside Seatbelt without needing `file-map-executable` permissions.
    let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: `dlerror` returns a NUL-terminated thread-local diagnostic string.
        let why = unsafe { CStr::from_ptr(libc::dlerror()) }.to_string_lossy();
        eprintln!("pvg-host: kosm: sibling {} did not preload: {why}", vk_path.display());
        return;
    }
    eprintln!("pvg-host: kosm: preloaded sibling {}", vk_path.display());
}

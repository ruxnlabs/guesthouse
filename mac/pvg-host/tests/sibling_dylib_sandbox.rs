// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Empirical Seatbelt test verifying pre-sandbox preloading of sibling
//! `libvulkan_kosmickrisp.dylib` next to `libkosm_host.dylib`.
//!
//! 1. Inside `pvg_host`'s Seatbelt sandbox, calling `dlopen()` on a fresh (un-preloaded) dylib
//!    outside `/System/Library` and `/usr/lib` is denied (`file-map-executable`).
//! 2. When `guesthouse-pvg-host` loads `libkosm_host.dylib` pre-sandbox with a sibling
//!    `libvulkan_kosmickrisp.dylib` beside it, preloading maps the sibling before Seatbelt entry
//!    so `kosm_host_start()`'s post-sandbox `dladdr()` + `dlopen(..., RTLD_NOW | RTLD_LOCAL)`
//!    resolves cleanly without extra config or wider sandbox permissions.
#![cfg(target_os = "macos")]

use guesthouse_helper_mac::jail;
use std::env;
use std::ffi::{CString, c_char, c_int};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CHILD_VAR: &str = "PVG_SIBLING_VK_TEST_CHILD";
const DYLIB_VAR: &str = "PVG_SIBLING_VK_TEST_DYLIB";

unsafe extern "C" {
    fn sandbox_check(pid: libc::pid_t, operation: *const c_char, kind: c_int, ...) -> c_int;
}

fn is_sandboxed(pid: u32) -> bool {
    // SAFETY: null operation queries only whether `pid` has Seatbelt active.
    unsafe { sandbox_check(pid.cast_signed(), std::ptr::null(), 0) == 1 }
}

fn compile_dylib(src_path: &Path, out_path: &Path, code: &str) {
    fs::write(src_path, code).unwrap();
    let out = Command::new("xcrun")
        .args(["clang", "-shared", "-fPIC", "-O2", "-o"])
        .arg(out_path)
        .arg(src_path)
        .output()
        .expect("run xcrun clang");
    assert!(
        out.status.success(),
        "clang failed building {}:\n{}",
        out_path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn unpreloaded_dylib_is_blocked_inside_seatbelt_while_preloaded_succeeds() {
    const NAME: &str = "unpreloaded_dylib_is_blocked_inside_seatbelt_while_preloaded_succeeds";
    if env::var(CHILD_VAR).as_deref() == Ok(NAME) {
        let dylib_dir = PathBuf::from(env::var_os(DYLIB_VAR).expect("DYLIB_VAR"));
        let preloaded = dylib_dir.join("libvulkan_kosmickrisp.dylib");
        let fresh = dylib_dir.join("libfresh_unpreloaded.dylib");
        let cache = dylib_dir.join("cache");
        fs::create_dir_all(&cache).unwrap();

        let c_pre = CString::new(preloaded.as_os_str().as_encoded_bytes()).unwrap();
        let c_fresh = CString::new(fresh.as_os_str().as_encoded_bytes()).unwrap();
        // Preload sibling BEFORE Seatbelt.
        // SAFETY: NUL-terminated path to compiled dylib.
        let h0 = unsafe { libc::dlopen(c_pre.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        assert!(!h0.is_null(), "pre-sandbox preload must succeed");

        let cache_real = fs::canonicalize(&cache).unwrap();
        let _applied = jail::pvg_host(std::slice::from_ref(&cache_real), &[])
            .expect("enter pvg_host sandbox")
            .expect("sandbox must be active");
        assert!(is_sandboxed(std::process::id()));

        // Fresh un-preloaded dylib MUST be refused inside Seatbelt.
        // SAFETY: NUL-terminated path.
        let h_fresh = unsafe { libc::dlopen(c_fresh.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        assert!(h_fresh.is_null(), "un-preloaded dylib must be blocked inside Seatbelt");

        // Preloaded sibling MUST resolve cleanly inside Seatbelt via dlopen + dlsym.
        // SAFETY: NUL-terminated path and symbol name.
        let h1 = unsafe { libc::dlopen(c_pre.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        assert!(!h1.is_null(), "preloaded sibling dlopen inside Seatbelt failed");
        let sym = unsafe { libc::dlsym(h1, c"vk_icdGetInstanceProcAddr".as_ptr()) };
        assert!(!sym.is_null(), "expected vk_icdGetInstanceProcAddr from preloaded sibling");
        return;
    }

    let root = env::temp_dir().join(format!("pvg-sibling-vk-sb-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let vk_code = "void *vk_icdGetInstanceProcAddr(void *i, const char *n) { (void)i; (void)n; return (void *)0x1; }\n";
    compile_dylib(&root.join("vk.c"), &root.join("libvulkan_kosmickrisp.dylib"), vk_code);
    compile_dylib(&root.join("fresh.c"), &root.join("libfresh_unpreloaded.dylib"), vk_code);

    let out = Command::new(env::current_exe().unwrap())
        .env(CHILD_VAR, NAME)
        .env(DYLIB_VAR, &root)
        .env_remove("GUESTHOUSE_JAIL")
        .args(["--exact", NAME, "--nocapture"])
        .output()
        .expect("spawn sandbox child");
    let _ = fs::remove_dir_all(&root);
    assert!(
        out.status.success(),
        "sibling dylib Seatbelt child failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[cfg(debug_assertions)]
#[test]
fn pvg_host_binary_preloads_sibling_vulkan_dylib_for_post_sandbox_kosm_start() {
    use guesthouse_helper_mac::link::{MESSAGE_BYTES, send};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    let root = env::temp_dir().join(format!("pvg-sibling-vk-bin-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let helpers = root.join("helpers");
    fs::create_dir_all(&helpers).unwrap();

    // 1. Dummy sibling libvulkan_kosmickrisp.dylib beside libkosm_host.dylib.
    let vk_code = r#"
#include <stdint.h>
__attribute__((visibility("default")))
void *vk_icdGetInstanceProcAddr(void *inst, const char *name) {
    (void)inst; (void)name; return (void *)(uintptr_t)0x1234;
}
__attribute__((visibility("default")))
uint32_t kk_host_probe_magic(void) { return 0x564b5350u; }
"#;
    compile_dylib(&root.join("vk.c"), &helpers.join("libvulkan_kosmickrisp.dylib"), vk_code);

    // 2. Dummy libkosm_host.dylib whose kosm_host_start runs inside Seatbelt and performs the
    //    exact dladdr(kosm_host_start) + dlopen("<dir>/libvulkan_kosmickrisp.dylib", RTLD_NOW|RTLD_LOCAL)
    //    sequence used by Mesa's kosm_host_vk.c, writing the probed magic into device_page[0].
    let host_code = r#"
#include <dlfcn.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

struct cfg {
    uint32_t struct_size;
    uint32_t abi;
    void *device_page;
};

__attribute__((visibility("default"))) uint32_t kosm_host_abi(void) { return 2u; }
__attribute__((visibility("default"))) void kosm_host_stop(void *h) { (void)h; }
__attribute__((visibility("default"))) void kosm_host_stats(void *h, void *out) { (void)h; (void)out; }

__attribute__((visibility("default")))
void *kosm_host_start(const struct cfg *c) {
    Dl_info info;
    if (!dladdr((const void *)kosm_host_start, &info) || !info.dli_fname) return NULL;
    const char *slash = strrchr(info.dli_fname, '/');
    if (!slash) return NULL;
    char path[PATH_MAX];
    size_t dir_len = (size_t)(slash - info.dli_fname);
    if (dir_len + 32 >= sizeof(path)) return NULL;
    memcpy(path, info.dli_fname, dir_len);
    snprintf(path + dir_len, sizeof(path) - dir_len, "/libvulkan_kosmickrisp.dylib");
    void *dl = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!dl) {
        fprintf(stderr, "mock-kosm-host: sibling dlopen failed (%s): %s\n", path, dlerror());
        return NULL;
    }
    uint32_t (*probe)(void) = (uint32_t (*)(void))dlsym(dl, "kk_host_probe_magic");
    if (!probe || !dlsym(dl, "vk_icdGetInstanceProcAddr")) return NULL;
    uint32_t *dp = (uint32_t *)c->device_page;
    dp[0] = probe();
    return (void *)(uintptr_t)1;
}
"#;
    let host_dylib = helpers.join("libkosm_host.dylib");
    compile_dylib(&root.join("host.c"), &host_dylib, host_code);

    let sock = root.join("host.sock");
    let ctrl = root.join("control.sock");
    let frames_name = format!("guesthouse.test-sib-{}", std::process::id());
    let ram_path = root.join("ram.bin");
    let ram_len: u64 = 256 * 1024;
    let ram = File::options().read(true).write(true).create(true).truncate(true).open(&ram_path).unwrap();
    ram.set_len(ram_len).unwrap();
    let (bell_r, _bell_w) = UnixStream::pair().unwrap();
    bell_r.set_nonblocking(true).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_guesthouse-pvg-host"))
        .env_remove("GUESTHOUSE_JAIL")
        .env_remove("GUESTHOUSE_KOSM")
        .env_remove("GUESTHOUSE_KOSM_VK_LIB")
        .env("GUESTHOUSE_KOSM_HOST", &host_dylib)
        .env("GUESTHOUSE_NO_FRAME_SYNC_BROKER", "1")
        .args([
            "--socket",
            sock.to_str().unwrap(),
            "--control",
            ctrl.to_str().unwrap(),
            "--frames",
            &frames_name,
            "--modes",
            "640x480@60",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn guesthouse-pvg-host");

    let wire_msg = |kind: u32, arg: u32, a: u64, b: u64, c: u64| -> [u8; MESSAGE_BYTES] {
        let mut m = [0u8; MESSAGE_BYTES];
        m[0..4].copy_from_slice(&kind.to_le_bytes());
        m[4..8].copy_from_slice(&arg.to_le_bytes());
        m[8..16].copy_from_slice(&a.to_le_bytes());
        m[16..24].copy_from_slice(&b.to_le_bytes());
        m[24..32].copy_from_slice(&c.to_le_bytes());
        m
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut qemu = loop {
        match UnixStream::connect(&sock) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => {
                assert!(child.try_wait().unwrap().is_none(), "pvg-host exited early");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("connect host.sock: {e}"),
        }
    };
    qemu.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

    const RAM_GPA: u64 = 0x4000_0000;
    send(&qemu, &wire_msg(1, 1, 1, 0, 0), None).unwrap();
    send(&qemu, &wire_msg(2, 0, RAM_GPA, ram_len, 0), Some(ram.as_fd())).unwrap();
    let mut ready = [0u8; MESSAGE_BYTES];
    qemu.read_exact(&mut ready).unwrap();
    assert_eq!(u32::from_le_bytes(ready[0..4].try_into().unwrap()), 0x82);
    send(&qemu, &wire_msg(6, 0, 0, 0, 0), Some(bell_r.as_fd())).unwrap();

    // Wait for control socket so Seatbelt entry is guaranteed complete.
    loop {
        if let Ok(mut s) = UnixStream::connect(&ctrl) {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            writeln!(s, "status").unwrap();
            let mut reply = String::new();
            s.read_to_string(&mut reply).unwrap();
            assert!(reply.starts_with("ok picture "), "unexpected status: {reply}");
            break;
        }
        assert!(Instant::now() < deadline, "control.sock never opened");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(is_sandboxed(child.id()), "pvg-host must be sandboxed before SETUP");

    // Send SETUP (kind=7): kosm_host_start() runs INSIDE Seatbelt and dlopens sibling vk dylib.
    send(&qemu, &wire_msg(7, 0, RAM_GPA + 0x4000, RAM_GPA, 0x2_0000), None).unwrap();
    // Send RESET (kind=5) and wait for Reply so SETUP has synchronously completed first.
    send(&qemu, &wire_msg(5, 0, 0, 0, 0), None).unwrap();
    let mut reply = [0u8; MESSAGE_BYTES];
    qemu.read_exact(&mut reply).unwrap();
    assert_eq!(u32::from_le_bytes(reply[0..4].try_into().unwrap()), 0x80);

    let mut magic = [0u8; 4];
    ram.read_exact_at(&mut magic, 0).unwrap();

    drop(qemu);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = fs::remove_dir_all(&root);

    assert!(out.status.success(), "pvg-host exited abnormally:\n{stderr}");
    assert!(
        stderr.contains("preloaded sibling "),
        "expected sibling preload log line in stderr:\n{stderr}"
    );
    assert_eq!(
        u32::from_le_bytes(magic),
        0x564b_5350,
        "sibling libvulkan_kosmickrisp.dylib did not load inside Seatbelt:\n{stderr}"
    );
}

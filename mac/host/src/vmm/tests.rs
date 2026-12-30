// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use std::os::unix::net::UnixListener;

#[test]
fn preference_serializes_deserializes_and_parses_legacy_aliases() {
    assert_eq!(VmmPreference::default(), VmmPreference::Auto);
    assert_eq!(serde_json::to_string(&VmmPreference::Auto).unwrap(), "\"auto\"");
    assert_eq!(serde_json::to_string(&VmmPreference::GuesthouseVmm).unwrap(), "\"guesthouse-vmm\"");

    assert_eq!(serde_json::from_str::<VmmPreference>("\"auto\"").unwrap(), VmmPreference::Auto);
    assert_eq!(serde_json::from_str::<VmmPreference>("\"qemu\"").unwrap(), VmmPreference::Auto);
    assert_eq!(
        serde_json::from_str::<VmmPreference>("\"guesthouse-vmm\"").unwrap(),
        VmmPreference::GuesthouseVmm
    );
    assert_eq!(serde_json::from_str::<VmmPreference>("\"native\"").unwrap(), VmmPreference::GuesthouseVmm);
    assert!(serde_json::from_str::<VmmPreference>("\"unknown\"").is_err());

    assert_eq!(VmmPreference::parse("qemu"), Some(VmmPreference::Auto));
    assert_eq!(VmmPreference::parse(" QEMU "), Some(VmmPreference::Auto));
    assert_eq!(VmmPreference::parse("native"), Some(VmmPreference::GuesthouseVmm));
    assert_eq!(VmmPreference::parse("guesthouse-vmm"), Some(VmmPreference::GuesthouseVmm));
    assert_eq!(VmmPreference::parse("auto"), Some(VmmPreference::Auto));
    assert_eq!(VmmPreference::parse(""), None);
    assert_eq!(VmmPreference::parse("virtualbox"), None);
}

#[test]
fn kind_metadata_names_match_expected_conventions() {
    assert_eq!(VmmKind::GuesthouseVmm.control_socket_name(), "vmm.sock");
    assert_eq!(VmmKind::GuesthouseVmm.pid_file_name(), "vmm.pid");
    assert_eq!(VmmKind::GuesthouseVmm.log_file_name(), "vmm.log");
    assert_eq!(VmmKind::GuesthouseVmm.display_name(), "guesthouse-vmm");
}

/// A context every native launch passes, whatever this test runs on.
const READY: VmmRoutingContext =
    VmmRoutingContext { native_available: true, is_unsupported_arch: false, require_confinement: false };

/// Writes `extra` over a minimal machine of `kind` and reads it back through the store.
fn stored_machine(machines: &Path, id: &str, kind: &str, extra: serde_json::Value) -> crate::store::Machine {
    let folder = machines.join(id);
    fs::create_dir_all(&folder).unwrap();
    let mut settings = serde_json::json!({
        "name": id,
        "kind": kind,
        "cores": 4,
        "memory_mb": 4096,
        "disk": "disk.img",
        "firmware_code": "code.fd",
        "firmware_vars": "vars.fd"
    });
    settings.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    fs::write(folder.join(crate::store::MACHINE_FILE), settings.to_string()).unwrap();
    crate::store::find(machines, id).unwrap()
}

#[test]
fn every_preference_resolves_natively_unless_the_host_cannot_run_it() {
    for pref in [VmmPreference::Auto, VmmPreference::GuesthouseVmm] {
        assert_eq!(READY.native_blocker(), None);
        assert_eq!(resolve_vmm_decision(pref, &READY), Ok(VmmKind::GuesthouseVmm));

        for (blocked, expected) in [
            (VmmRoutingContext { is_unsupported_arch: true, ..READY }, "arm64"),
            (VmmRoutingContext { native_available: false, ..READY }, "not available"),
        ] {
            let err = resolve_vmm_decision(pref, &blocked).expect_err("a blocked launch must be refused");
            assert_eq!(blocked.native_blocker(), Some(err.as_str()));
            assert!(err.contains(expected), "expected '{expected}' in '{err}'");
        }
    }
}

#[test]
fn require_confinement_routes_natively_and_is_named_when_a_start_is_refused() {
    let confined = VmmRoutingContext { require_confinement: true, ..READY };
    let prefix = "This machine requires hypervisor confinement (require_confinement=true) and cannot start: ";
    for pref in [VmmPreference::Auto, VmmPreference::GuesthouseVmm] {
        assert_eq!(confined.resolve(pref), Ok(VmmKind::GuesthouseVmm));
        for blocked in [
            VmmRoutingContext { is_unsupported_arch: true, ..confined },
            VmmRoutingContext { native_available: false, ..confined },
        ] {
            let reason = blocked.native_blocker().unwrap();
            assert_eq!(blocked.resolve(pref), Err(format!("{prefix}{reason}")));
        }
    }

    // Absent from machine.json it is false; once set, it reaches the context.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let open = stored_machine(&machines, "win-c", crate::launch::WINDOWS, serde_json::json!({}));
    assert!(!VmmRoutingContext::for_machine(&open, true).require_confinement);
    crate::store::set_require_confinement(&machines, "win-c", true).unwrap();
    let confined = crate::store::find(&machines, "win-c").unwrap();
    assert!(VmmRoutingContext::for_machine(&confined, true).require_confinement);
}

#[test]
fn for_machine_routes_stored_linux_and_windows_machines_natively() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let linux = serde_json::json!({
        "allow_remote_view": true,
        "allow_mcp": true,
        "shared_folder": "/Users/alex/Work",
        "shared_folder_virtiofs": false,
        "network": { "mode": "none" },
        "extra_disks": [
            { "path": "ro-blk.img", "read_only": true, "controller": "virtio-blk" },
            { "path": "rw-nvme.img", "read_only": false, "controller": "nvme" }
        ]
    });
    let windows = serde_json::json!({ "tpm": true, "disc": "/tmp/tools.iso", "stick": "stick.img" });
    for (id, kind, extra, pref) in [
        ("fedora", crate::launch::LINUX, linux, VmmPreference::Auto),
        ("win11", crate::launch::WINDOWS, windows, VmmPreference::Auto),
        ("old", crate::launch::LINUX, serde_json::json!({ "vmm": "qemu" }), VmmPreference::Auto),
        (
            "explicit",
            crate::launch::WINDOWS,
            serde_json::json!({ "vmm": "guesthouse-vmm" }),
            VmmPreference::GuesthouseVmm,
        ),
    ] {
        let machine = stored_machine(&machines, id, kind, extra);
        assert_eq!(machine.launch.as_ref().unwrap().vmm, pref, "{id}");

        let ctx = VmmRoutingContext::for_machine(&machine, true);
        assert_eq!(ctx.is_unsupported_arch, !cfg!(target_arch = "aarch64"));
        let ctx = VmmRoutingContext { is_unsupported_arch: false, ..ctx };
        assert_eq!(ctx, READY, "{id}");
        assert_eq!(resolve_vmm_decision(pref, &ctx), Ok(VmmKind::GuesthouseVmm), "{id}");

        let missing = VmmRoutingContext::for_machine(&machine, false);
        assert!(resolve_vmm_decision(pref, &missing).is_err(), "{id}");
    }
}

#[test]
fn a_legacy_kosm_bus_ready_entry_changes_nothing_about_a_windows_machine() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let outside = dir.path().join("outside");
    fs::write(&outside, b"untouched").unwrap();
    for id in ["plain", "empty", "link"] {
        stored_machine(&machines, id, crate::launch::WINDOWS, serde_json::json!({}));
        let legacy = machines.join(id).join("kosm-bus-ready");
        match id {
            "link" => std::os::unix::fs::symlink(&outside, &legacy).unwrap(),
            "empty" => fs::write(&legacy, b"").unwrap(),
            _ => fs::write(&legacy, b"1\n").unwrap(),
        }
        let machine = crate::store::find(&machines, id).unwrap();
        assert!(machine.launch.is_some(), "{id}");
        let ctx = VmmRoutingContext::for_machine(&machine, true);
        assert_eq!(VmmRoutingContext { is_unsupported_arch: false, ..ctx }, READY, "{id}");
    }
    assert_eq!(crate::store::list(&machines).unwrap().machines.len(), 3);
    assert_eq!(fs::read(&outside).unwrap(), b"untouched");
}

#[test]
fn find_native_vmm_binary_prefers_env_then_sibling_hint_then_bundle() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let env_dir = dir.path().join("env");
    let sibling_dir = dir.path().join("sibling");
    let bundle_macos = dir.path().join("Guesthouse.app/Contents/MacOS");
    let bundle_helpers = dir.path().join("Guesthouse.app/Contents/Helpers");
    for d in [&env_dir, &sibling_dir, &bundle_macos, &bundle_helpers] {
        fs::create_dir_all(d).unwrap();
    }
    let make_exec = |p: &Path| {
        fs::write(p, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let env_bin = env_dir.join("custom-vmm");
    let hint = sibling_dir.join("some-program");
    let sibling_vmm = sibling_dir.join("guesthouse-vmm");
    let agent_exe = bundle_macos.join("guesthouse-agent");
    let bundled_vmm = bundle_helpers.join("guesthouse-vmm");
    make_exec(&hint);
    make_exec(&agent_exe);

    // Missing everywhere -> None.
    assert_eq!(find_native_vmm_binary_in(None, Some(&hint), Some(&agent_exe), false), None);

    // Non-executable placeholder is ignored, so a start is refused instead of failing with EACCES.
    fs::write(&bundled_vmm, b"not-executable").unwrap();
    fs::set_permissions(&bundled_vmm, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(find_native_vmm_binary_in(None, Some(&hint), Some(&agent_exe), false), None);
    assert!(!NativeBackend::is_available(Some(&bundled_vmm)));

    // App bundle helper discovered via Contents/MacOS/guesthouse-agent once executable.
    make_exec(&bundled_vmm);
    assert!(NativeBackend::is_available(Some(&bundled_vmm)));
    assert_eq!(
        find_native_vmm_binary_in(None, Some(&hint), Some(&agent_exe), false),
        Some(bundled_vmm.clone())
    );

    // One next to the hinted program takes precedence over the bundle.
    make_exec(&sibling_vmm);
    assert_eq!(
        find_native_vmm_binary_in(None, Some(&hint), Some(&agent_exe), false),
        Some(sibling_vmm.clone())
    );

    // Explicit GUESTHOUSE_VMM_BIN overrides everything.
    make_exec(&env_bin);
    assert_eq!(
        find_native_vmm_binary_in(Some(&env_bin), Some(&hint), Some(&agent_exe), false),
        Some(env_bin)
    );

    // Symlinks to executable files must be rejected in discovery (matching tools.rs).
    let sym_dir = dir.path().join("sym");
    fs::create_dir_all(&sym_dir).unwrap();
    let sym_vmm = sym_dir.join("guesthouse-vmm");
    let sym_fsd = sym_dir.join("guesthouse-fsd");
    let real_vmm = dir.path().join("real-vmm");
    let real_fsd = dir.path().join("real-fsd");
    make_exec(&real_vmm);
    make_exec(&real_fsd);
    std::os::unix::fs::symlink(&real_vmm, &sym_vmm).unwrap();
    std::os::unix::fs::symlink(&real_fsd, &sym_fsd).unwrap();
    assert!(!NativeBackend::is_available(Some(&sym_vmm)));
    assert_eq!(find_native_vmm_binary_in(Some(&sym_vmm), None, None, false), None);
    let sym_hint = sym_dir.join("some-program");
    make_exec(&sym_hint);
    assert_eq!(find_native_vmm_binary_in(None, Some(&sym_hint), None, false), None);
    assert_eq!(find_fsd_binary(&sym_hint, None), None);

    // All three bundle entrypoints (Guesthouse, guesthouse-agent, guesthouse-vm) and a symlinked
    // guesthouse-vm resolve guesthouse-vmm and guesthouse-fsd, including missing-sibling fallback.
    let app_exe = bundle_macos.join("Guesthouse");
    let vm_cli = bundle_helpers.join("guesthouse-vm");
    let bundled_fsd = bundle_helpers.join("guesthouse-fsd");
    make_exec(&app_exe);
    make_exec(&vm_cli);
    make_exec(&bundled_fsd);
    let cli_link = dir.path().join("guesthouse-vm-link");
    std::os::unix::fs::symlink(&vm_cli, &cli_link).unwrap();
    let missing_hint = dir.path().join("absent/guesthouse-pvg-host");
    let real_bundled_vmm = bundled_vmm.canonicalize().unwrap();
    let real_bundled_fsd = bundled_fsd.canonicalize().unwrap();

    for exe in [&app_exe, &agent_exe, &vm_cli, &cli_link] {
        let got_vmm =
            find_native_vmm_binary_in(None, Some(&missing_hint), Some(exe), false).expect("bundled vmm");
        assert_eq!(got_vmm.canonicalize().unwrap(), real_bundled_vmm);
        let got_fsd = find_fsd_binary(exe, None).expect("bundled fsd");
        assert_eq!(got_fsd.canonicalize().unwrap(), real_bundled_fsd);
    }
}

#[test]
fn live_pid_recognizes_vmm_pid_with_responsive_vmm_sock_and_rejects_stale_vmm_pid() {
    use std::io::{BufRead, BufReader, Write};
    use std::thread;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run = dir.path();

    // Stale vmm.pid without a live vmm.sock is NOT treated as running.
    fs::write(run.join(NATIVE_PID_FILE), format!("{}\n", std::process::id())).unwrap();
    assert_eq!(live_pid(run), None);

    // Bind a responsive vmm.sock alongside vmm.pid -> detected as alive.
    let listener = UnixListener::bind(run.join(NATIVE_CONTROL_SOCKET)).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
        writeln!(stream, r#"{{"ok":true,"running":true}}"#).unwrap();
    });
    let found = live_pid(run).expect("live native VM should be detected");
    assert_eq!(found.pid, std::process::id() as i32);
    server.join().unwrap();
}

#[test]
fn detect_kind_and_kind_for_socket_always_select_native() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run = dir.path();
    assert_eq!(detect_kind(run), VmmKind::GuesthouseVmm);
    assert_eq!(control_socket_for_run_dir(run), run.join("vmm.sock"));
    fs::write(run.join(BACKEND_MARKER_FILE), "qemu\n").unwrap();
    assert_eq!(detect_kind(run), VmmKind::GuesthouseVmm);
    assert_eq!(kind_for_socket(Path::new("/tmp/run/vmm.sock")), VmmKind::GuesthouseVmm);
    assert_eq!(kind_for_socket(Path::new("/tmp/run/custom.sock")), VmmKind::GuesthouseVmm);
}

// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn agent_tolerates_a_legacy_kosm_bus_ready_file_and_enforces_require_confinement() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let helpers = dir.path().join("Helpers");
    fs::create_dir_all(&helpers).unwrap();
    install_fake_native_bundle(&helpers, true);

    let make_win = |id: &str, vmm: &str, require_confinement: bool| {
        let vm = machines.join(id);
        fs::create_dir_all(&vm).unwrap();
        for (f, b) in [
            ("disk.img", vec![0x44u8; 65_536]),
            ("code.fd", b"c".to_vec()),
            ("vars.fd", b"v".to_vec()),
            ("kosmfb.rom", b"r".to_vec()),
        ] {
            fs::write(vm.join(f), b).unwrap();
        }
        let json = serde_json::json!({"name": id, "kind": "windows", "cores": 4, "memory_mb": 4096, "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd", "vmm": vmm, "require_confinement": require_confinement});
        fs::write(vm.join(store::MACHINE_FILE), json.to_string()).unwrap();
        vm
    };

    let plain_vm = make_win("win-plain", "guesthouse-vmm", false);
    let legacy_vm = make_win("win-legacy", "auto", false);
    let _confined_auto = make_win("win-confined-auto", "auto", true);
    let _confined_qemu = make_win("win-confined-qemu", "qemu", true);

    let agent = Agent::new(Config {
        machines: machines.clone(),
        qemu: None,
        native_vmm: Some(helpers.join("guesthouse-vmm")),
        rmhost: None,
        pvg_host: Some(helpers.join("guesthouse-pvg-host")),
        share: None,
        vdec: None,
        install: InstallConfig::default(),
        signed: false,
        shutdown_timeout: Duration::from_secs(5),
        second_press_after: Duration::from_secs(2),
        start_timeout: Duration::from_secs(10),
    });
    let (tx, rx) = mpsc::channel();
    let _sub = agent.subscribe(tx);

    // 1. A Windows start leaves no kosm-bus-ready file, and one an earlier app left stays as it is
    //    and hinders nothing, whatever driver the guest last reported.
    let legacy_marker = legacy_vm.join("kosm-bus-ready");
    fs::write(&legacy_marker, "1\n").unwrap();
    crate::driver_version::record_reported(&legacy_vm, "0.3.1").unwrap();
    for (req_id, stop_id, vm_id) in [(1, 10, "win-plain"), (2, 20, "win-legacy")] {
        let reply: serde_json::Value = serde_json::from_str(
            &agent.handle(&format!(r#"{{"v":1,"id":{req_id},"op":"start","machine":"{vm_id}"}}"#)),
        )
        .unwrap();
        assert_eq!(reply["ok"], true, "{vm_id}: {reply}");
        wait_for_state(&rx, vm_id, "running");
        let run_dir = store::run_folder(&machines, vm_id);
        assert!(run_dir.join("fake-vmm.args").exists());
        assert_eq!(
            fs::read_to_string(run_dir.join(crate::vmm::BACKEND_MARKER_FILE)).unwrap(),
            "guesthouse-vmm\n"
        );
        assert!(
            agent
                .handle(&format!(r#"{{"v":1,"id":{stop_id},"op":"shutdown","machine":"{vm_id}"}}"#))
                .contains(r#""ok":true"#)
        );
        wait_for_state(&rx, vm_id, "off");
    }
    assert!(!plain_vm.join("kosm-bus-ready").exists());
    assert_eq!(fs::read_to_string(&legacy_marker).unwrap(), "1\n");

    // 2. Legacy vmm="qemu" and auto both route natively under require_confinement=true.
    for (req_id, stop_id, vm_id) in [(5, 50, "win-confined-auto"), (6, 60, "win-confined-qemu")] {
        let reply: serde_json::Value = serde_json::from_str(
            &agent.handle(&format!(r#"{{"v":1,"id":{req_id},"op":"start","machine":"{vm_id}"}}"#)),
        )
        .unwrap();
        assert_eq!(reply["ok"], true, "{vm_id} must start on native guesthouse-vmm: {reply}");
        wait_for_state(&rx, vm_id, "running");
        assert!(
            agent
                .handle(&format!(r#"{{"v":1,"id":{stop_id},"op":"shutdown","machine":"{vm_id}"}}"#))
                .contains(r#""ok":true"#)
        );
        wait_for_state(&rx, vm_id, "off");
    }
}

#[test]
fn unsigned_agent_discovers_native_vmm_beside_pvg_host_even_with_stale_qemu_hint() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let helpers = dir.path().join("Helpers");
    fs::create_dir_all(&helpers).unwrap();
    install_fake_native_bundle(&helpers, true);

    let vm = machines.join("sib");
    fs::create_dir_all(&vm).unwrap();
    for (f, b) in [
        ("disk.img", vec![0x22u8; 65_536]),
        ("code.fd", b"c".to_vec()),
        ("vars.fd", b"v".to_vec()),
        ("kosmfb.rom", b"r".to_vec()),
    ] {
        fs::write(vm.join(f), b).unwrap();
    }
    fs::write(
        vm.join(store::MACHINE_FILE),
        serde_json::json!({
            "name": "Sibling", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "network": { "mode": "none" }, "sound": false
        })
        .to_string(),
    )
    .unwrap();

    // Agent has no native_vmm and a stale non-existent legacy qemu hint; request supplies pvg_host.
    let agent = Agent::new(Config {
        machines: machines.clone(),
        qemu: Some(dir.path().join("stale/nonexistent/qemu-system-aarch64")),
        native_vmm: None,
        rmhost: None,
        pvg_host: None,
        share: None,
        vdec: None,
        install: InstallConfig::default(),
        signed: false,
        shutdown_timeout: Duration::from_secs(5),
        second_press_after: Duration::from_secs(2),
        start_timeout: Duration::from_secs(10),
    });
    let (tx, rx) = mpsc::channel();
    let _sub = agent.subscribe(tx);

    let pvg_host = helpers.join("guesthouse-pvg-host");
    let req = serde_json::json!({
        "v": 1, "id": 1, "op": "start", "machine": "sib",
        "pvg_host": pvg_host.display().to_string(),
    });
    let reply: serde_json::Value = serde_json::from_str(&agent.handle(&req.to_string())).unwrap();
    assert_eq!(reply["ok"], true, "expected sibling discovery beside pvg_host: {reply}");
    wait_for_state(&rx, "sib", "running");
    assert!(store::run_folder(&machines, "sib").join("fake-vmm.args").exists());
    assert!(agent.handle(r#"{"v":1,"id":2,"op":"shutdown","machine":"sib"}"#).contains(r#""ok":true"#));
    wait_for_state(&rx, "sib", "off");
}

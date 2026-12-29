// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
#![cfg(target_os = "macos")]
//! The app finds its helpers inside its bundle, by the same call the app makes: with
//! GUESTHOUSE_BUNDLE_APP naming a Guesthouse.app that mac/nightly.sh made with --helpers,
//! guesthouse-vmm, guesthouse-bus-helper, guesthouse-fsd, the graphics process, rmhost, the share
//! helper and the decoder are found in Contents/Helpers, and EDK2 firmware plus Kosmodrom's option
//! ROM in Contents/Resources/firmware. Without the variable there is nothing to
//! look in, and the test says so and passes. mac/Nightly/check-bundle.sh --lookup runs it.

use guesthouse_core::install::steps::{find_firmware, firmware_dirs_of};
use guesthouse_core::launch::KOSM_ROM_FILE;
use guesthouse_core::security::find_swtpm;
use guesthouse_core::tools::{
    self, Places, Programs, Tool, find_bus_helper, find_bus_helper_in, locate_checked,
};
use guesthouse_core::vmm::{find_fsd_binary, find_native_vmm_binary_in};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn is_exec_regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
}

#[test]
fn the_helpers_and_the_firmware_are_found_inside_the_bundle() {
    let Some(app) = std::env::var_os("GUESTHOUSE_BUNDLE_APP").map(PathBuf::from) else {
        eprintln!("\n*** bundle_lookup SKIPPED: GUESTHOUSE_BUNDLE_APP names no app ***\n");
        return;
    };
    let helpers = app.join("Contents/Helpers");
    let main_exe = app.join("Contents/MacOS/Guesthouse");
    let agent_exe = app.join("Contents/MacOS/guesthouse-agent");
    let vm_cli = helpers.join("guesthouse-vm");
    assert!(
        !helpers.join("qemu-system-aarch64").exists(),
        "qemu-system-aarch64 must not be bundled in Contents/Helpers"
    );
    assert!(is_exec_regular(&vm_cli), "guesthouse-vm must be an executable regular file in Contents/Helpers");
    for tool in [Tool::NativeVmm, Tool::BusHelper, Tool::PvgHost, Tool::Rmhost, Tool::Share, Tool::Vdec] {
        let bundled = helpers.join(tool.file_name());
        // Nothing else offered: no setting, no environment, and no developer's place.
        let places = Places { bundled: Some(bundled.clone()), ..Places::default() };
        let found = locate_checked(tool, &places).unwrap_or_else(|why| panic!("{tool:?}: {why}"));
        assert_eq!(found.path, bundled, "{tool:?}");
        assert_eq!(found.source.name(), "bundled", "{tool:?}");
    }
    let vmm_bin = helpers.join("guesthouse-vmm");
    let bus_bin = helpers.join("guesthouse-bus-helper");
    // The app and its agent lie in Contents/MacOS, and guesthouse-vm in Contents/Helpers.
    for exe in [&main_exe, &agent_exe, &vm_cli] {
        assert_eq!(find_native_vmm_binary_in(None, None, Some(exe), false).as_ref(), Some(&vmm_bin));
        assert_eq!(find_bus_helper_in(None, None, Some(exe), false).as_ref(), Some(&bus_bin));
        // A bundle made without swtpm has none to find.
        let swtpm = Some(helpers.join("swtpm")).filter(|swtpm| swtpm.is_file());
        assert_eq!(find_swtpm(Some(exe), true), swtpm);
    }
    assert_eq!(find_bus_helper(Some(&vmm_bin), false), Some(bus_bin.clone()));
    assert_eq!(find_bus_helper(Some(&vmm_bin), true), Some(bus_bin));
    assert_eq!(find_fsd_binary(&vmm_bin, None), Some(helpers.join("guesthouse-fsd")));
    let dirs = firmware_dirs_of(&vmm_bin);
    let (code, vars) = find_firmware(&dirs).unwrap_or_else(|why| panic!("firmware: {}", why.message));
    assert!(!code.is_empty() && !vars.is_empty());
    // The graphics device's option ROM, which a machine's picture before its driver comes from.
    let rom = dirs.iter().map(|dir| dir.join(KOSM_ROM_FILE)).find(|rom| rom.is_file());
    let rom = rom.expect("kosmfb.rom is in Contents/Resources/firmware");
    assert!(fs::metadata(rom).is_ok_and(|meta| meta.len() > 0 && meta.len() % 16384 == 0));
}

#[test]
fn synthetic_bundle_resolves_all_helpers_and_firmware_from_all_entrypoints() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = dir.path().join("Guesthouse.app");
    let macos = app.join("Contents/MacOS");
    let helpers = app.join("Contents/Helpers");
    let fw_dir = app.join("Contents/Resources/firmware");
    let decoy_dir = dir.path().join("decoy");
    for d in [&macos, &helpers, &fw_dir, &decoy_dir] {
        fs::create_dir_all(d).unwrap();
    }
    let make_exec = |path: &Path| {
        fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };

    let main_exe = macos.join("Guesthouse");
    let agent_exe = macos.join("guesthouse-agent");
    let vm_cli = helpers.join("guesthouse-vm");
    make_exec(&main_exe);
    make_exec(&agent_exe);
    make_exec(&vm_cli);

    let vmm_bin = helpers.join("guesthouse-vmm");
    let bus_bin = helpers.join("guesthouse-bus-helper");
    let fsd_bin = helpers.join("guesthouse-fsd");
    let pvg_bin = helpers.join("guesthouse-pvg-host");
    let rmhost_bin = helpers.join("rmhost");
    let share_bin = helpers.join("guesthouse-share");
    let vdec_bin = helpers.join("guesthouse-vdec");
    let swtpm_bin = helpers.join("swtpm");
    for bin in [&vmm_bin, &bus_bin, &fsd_bin, &pvg_bin, &rmhost_bin, &share_bin, &vdec_bin, &swtpm_bin] {
        make_exec(bin);
    }

    let fw_code = fw_dir.join("edk2-aarch64-code.fd");
    let fw_vars = fw_dir.join("edk2-aarch64-vars.fd");
    let fw_rom = fw_dir.join(KOSM_ROM_FILE);
    fs::write(&fw_code, b"code").unwrap();
    fs::write(&fw_vars, b"vars").unwrap();
    fs::write(&fw_rom, vec![0u8; 16384]).unwrap();

    // Decoy override paths that signed builds must strictly ignore.
    let decoy_bin = decoy_dir.join("override-bin");
    make_exec(&decoy_bin);
    let env_overrides = |name: &str| -> Option<std::ffi::OsString> {
        match name {
            "GUESTHOUSE_VMM_BIN"
            | "GUESTHOUSE_BUS_HELPER"
            | "GUESTHOUSE_KOSM_HELPER"
            | "GUESTHOUSE_PVG_HOST"
            | "GUESTHOUSE_RMHOST"
            | "GUESTHOUSE_SHARE"
            | "GUESTHOUSE_VDEC"
            | "GUESTHOUSE_DRIVER_DIR"
            | "GUESTHOUSE_FIRMWARE_DIR" => Some(decoy_bin.as_os_str().to_os_string()),
            "GUESTHOUSE_INSTALL_FAKE" => Some("1".into()),
            _ => None,
        }
    };

    // Verify all bundled tools via locate_checked in bundle-only (signed) mode.
    for tool in [Tool::NativeVmm, Tool::BusHelper, Tool::PvgHost, Tool::Rmhost, Tool::Share, Tool::Vdec] {
        let bundled = helpers.join(tool.file_name());
        let places = Places {
            setting: Some(decoy_bin.display().to_string()),
            environment: Some(decoy_bin.clone()),
            bundled: Some(bundled.clone()),
            lab: vec![decoy_bin.clone()],
            bundle_only: true,
        };
        let found = locate_checked(tool, &places).unwrap_or_else(|why| panic!("{tool:?}: {why}"));
        assert_eq!(found.path, bundled, "{tool:?}");
        assert_eq!(found.source.name(), "bundled", "{tool:?}");
    }

    // Verify every bundled helper + firmware resolves cleanly from all three bundle entrypoints.
    let missing_sibling = dir.path().join("missing/guesthouse-vmm");
    for exe in [&main_exe, &agent_exe, &vm_cli] {
        assert_eq!(find_native_vmm_binary_in(None, None, Some(exe), false), Some(vmm_bin.clone()));
        assert_eq!(
            find_native_vmm_binary_in(None, Some(&missing_sibling), Some(exe), false),
            Some(vmm_bin.clone())
        );
        assert_eq!(find_bus_helper_in(None, None, Some(exe), false), Some(bus_bin.clone()));
        assert_eq!(find_bus_helper_in(None, Some(&missing_sibling), Some(exe), false), Some(bus_bin.clone()));
        assert_eq!(find_fsd_binary(exe, None), Some(fsd_bin.clone()));
        assert_eq!(find_swtpm(Some(exe), true), Some(swtpm_bin.clone()));

        let chosen = Programs::choose(true, Some(exe), env_overrides);
        assert_eq!(chosen.native_vmm, Some(vmm_bin.clone()));
        assert_eq!(chosen.bus_helper, Some(bus_bin.clone()));
        assert_eq!(chosen.pvg_host, Some(pvg_bin.clone()));
        assert_eq!(chosen.rmhost, Some(rmhost_bin.clone()));
        assert_eq!(chosen.share, Some(share_bin.clone()));
        assert_eq!(chosen.vdec, Some(vdec_bin.clone()));
        assert_eq!(chosen.driver_dir, None);
        assert_eq!(chosen.firmware_dir, None);
        assert!(!chosen.fake_install);

        let dirs = firmware_dirs_of(exe);
        assert_eq!(tools::find_firmware(&dirs).unwrap(), (fw_code.clone(), fw_vars.clone()));
        let (code, vars) =
            find_firmware(&dirs).unwrap_or_else(|why| panic!("{}: {}", exe.display(), why.message));
        assert_eq!(code, b"code");
        assert_eq!(vars, b"vars");
    }

    assert_eq!(find_fsd_binary(&vmm_bin, None), Some(fsd_bin.clone()));
    let vmm_dirs = firmware_dirs_of(&vmm_bin);
    assert_eq!(tools::find_firmware(&vmm_dirs).unwrap(), (fw_code, fw_vars));
    let (vmm_code, vmm_vars) = find_firmware(&vmm_dirs).unwrap();
    assert_eq!(vmm_code, b"code");
    assert_eq!(vmm_vars, b"vars");

    // Symlinked CLI (e.g. /usr/local/bin/guesthouse-vm -> Contents/Helpers/guesthouse-vm) resolves too.
    let cli_link = dir.path().join("guesthouse-vm");
    std::os::unix::fs::symlink(&vm_cli, &cli_link).unwrap();
    assert_eq!(
        find_native_vmm_binary_in(None, None, Some(&cli_link), false).unwrap().canonicalize().unwrap(),
        vmm_bin.canonicalize().unwrap()
    );
    assert_eq!(
        find_bus_helper_in(None, None, Some(&cli_link), false).unwrap().canonicalize().unwrap(),
        bus_bin.canonicalize().unwrap()
    );
    assert_eq!(
        find_fsd_binary(&cli_link, None).unwrap().canonicalize().unwrap(),
        fsd_bin.canonicalize().unwrap()
    );
}

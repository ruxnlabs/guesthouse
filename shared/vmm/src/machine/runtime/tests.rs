// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

#[test]
fn the_pid_file_goes_when_a_start_fails_and_not_before() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run/vmm.pid");
    let start = |fails: bool| -> Result<(), String> {
        let file = PidFile::create(path.clone())?;
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{}\n", std::process::id()));
        if fails {
            return Err("control server".to_string());
        }
        drop(file);
        Ok(())
    };
    for fails in [true, false] {
        assert_eq!(start(fails).is_err(), fails);
        assert!(!path.exists());
    }
}

#[test]
fn a_pid_file_that_another_vm_put_in_its_place_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (path, other) = (dir.path().join("vmm.pid"), dir.path().join("other.pid"));
    let file = PidFile::create(path.clone()).unwrap();
    fs::write(&other, "1234").unwrap();
    fs::rename(&other, &path).unwrap();
    drop(file);
    assert_eq!(fs::read_to_string(&path).unwrap(), "1234");
}

#[test]
fn a_pid_file_that_could_not_be_opened_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (target, link) = (dir.path().join("target"), dir.path().join("vmm.pid"));
    fs::write(&target, "mine").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(PidFile::create(link.clone()).is_err());
    assert!(link.is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), "mine");
}

#[test]
fn a_fatal_end_leaves_the_pid_file_and_any_other_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.pid");
    for reason in [ExitReason::PowerOff, ExitReason::Reset, ExitReason::Quit] {
        PidFile::create(path.clone()).unwrap().end(&reason);
        assert!(!path.exists(), "{reason:?}");
    }
    PidFile::create(path.clone()).unwrap().end(&ExitReason::Fatal("hv_vcpu_run".into()));
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{}\n", std::process::id()));
}

#[test]
fn a_pid_file_from_before_is_taken_over_and_nothing_else_is_emptied() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.pid");
    fs::write(&path, "a much longer one from before").unwrap();
    fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();
    let file = PidFile::create(path.clone()).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{}\n", std::process::id()));
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    drop(file);

    let other = dir.path().join("other");
    fs::write(&other, "mine").unwrap();
    fs::hard_link(&other, &path).unwrap();
    assert!(PidFile::create(path.clone()).is_err());
    assert_eq!(fs::read_to_string(&other).unwrap(), "mine");
    fs::remove_file(&path).unwrap();
    // Nor does one that nobody reads hold up the start.
    let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a path that ends in a NUL.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(PidFile::create(path.clone()).is_err());
    assert!(path.exists());
}

#[test]
fn a_fw_cfg_file_is_a_small_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let (path, link) = (dir.path().join("file"), dir.path().join("link"));
    let read = |path: &Path| read_fw_cfg_file("opt/test", path);
    fs::write(&path, vec![7; MAX_FW_CFG_FILE_BYTES as usize]).unwrap();
    assert_eq!(read(&path).unwrap().len() as u64, MAX_FW_CFG_FILE_BYTES);
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(read(&link).is_err());
    assert!(read(dir.path()).unwrap_err().contains("regular file"));
    fs::write(&path, vec![7; MAX_FW_CFG_FILE_BYTES as usize + 1]).unwrap();
    assert!(read(&path).unwrap_err().contains("larger"));
    assert!(read(&dir.path().join("none")).unwrap_err().contains("opt/test"));
}

#[test]
fn everything_the_guest_wrote_is_saved_at_the_end_and_what_is_not_is_named() {
    use crate::devices::{BuiltinTpm2Backend, TpmTis};
    use crate::storage::held_disk::HeldDisk;
    use crate::virtio::blk::tests_waits::blk_with_a_write_under_way;

    let disk = Arc::<HeldDisk>::default();
    let virtio = [blk_with_a_write_under_way(&disk)];
    let tpm: Arc<dyn TpmDevice> = Arc::new(TpmTis::new(Arc::new(BuiltinTpm2Backend::new())));
    let saves = |nvram: fn() -> io::Result<()>| {
        what_to_save(std::iter::empty(), &virtio, None, nvram, Some(tpm.clone()))
    };
    let limit = Duration::from_secs(30);
    let all = LastSaves::within(saves(|| Ok(())), limit, limit);
    assert_eq!(all.left(), ["virtio disk 0", "NVRAM", "TPM"]);
    all.vcpus_have_ended();
    all.wait();
    assert!(all.left().is_empty());
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);

    let failed: Vec<String> = saves(|| Err(io::ErrorKind::StorageFull.into()))
        .into_iter()
        .filter_map(|(name, save)| (!save()).then_some(name))
        .collect();
    assert_eq!(failed, ["NVRAM"]);
}

#[test]
fn a_disk_that_never_answers_does_not_hold_up_the_end() {
    use crate::storage::held_disk::HeldDisk;
    use crate::storage::last_saves::tests::a_dead_disk_is_given_up_and_a_slow_one_is_saved;
    use crate::virtio::blk::tests_waits::blk_with_a_write_under_way;

    let disk = Arc::<HeldDisk>::default();
    let hold = disk.hold();
    let blk = blk_with_a_write_under_way(&disk);
    let saves = what_to_save(std::iter::empty(), &[blk], None, || Ok(()), None);
    let (_, save) = saves.into_iter().next().unwrap();
    a_dead_disk_is_given_up_and_a_slow_one_is_saved(save, || drop(hold));
}

#[test]
fn console_log_aliasing_firmware_or_disk_storage_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let code = dir.path().join("code.fd");
    let vars = dir.path().join("vars.fd");
    let disk = dir.path().join("disk.raw");
    let stick = dir.path().join("stick.img");
    let console = dir.path().join("console.log");
    for p in [&code, &vars, &disk, &stick] {
        fs::write(p, b"keep-intact").unwrap();
    }
    let cfg = MachineConfig {
        code_path: code.clone(),
        vars_path: vars.clone(),
        disks: vec![crate::machine::DiskSpec::from_path(disk.clone())],
        usb_stick: Some(stick.clone()),
        ..Default::default()
    };

    for (path, flag) in [(&code, "--code"), (&vars, "--vars"), (&disk, "--disk"), (&stick, "--usb-stick")] {
        let err = ensure_console_log_not_storage(path, &cfg).unwrap_err();
        assert!(err.contains(flag), "expected {flag} in error: {err}");
    }
    assert!(ensure_console_log_not_storage(&console, &cfg).is_ok());
}

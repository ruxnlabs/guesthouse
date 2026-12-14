// SPDX-License-Identifier: GPL-2.0-or-later

use super::*;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

fn installer(root: &Path, missing: Option<&str>) -> PathBuf {
    fs::create_dir_all(root.join("install.a64/gtk")).unwrap();
    for (name, data) in [
        ("install.a64/vmlinuz", "ARM64 kernel"),
        ("install.a64/initrd.gz", "text installer"),
        ("install.a64/gtk/initrd.gz", "graphical initrd!"),
    ] {
        if missing != Some(name) {
            fs::write(root.join(name), data).unwrap();
        }
    }
    let output = Command::new("/usr/bin/tar")
        .current_dir(root)
        .env("COPYFILE_DISABLE", "1")
        .args(["-cf", "installer.iso", "--format", "iso9660", "install.a64"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    root.join("installer.iso")
}

#[test]
fn another_arm64_installer_keeps_its_boot_menu_even_with_kali_paths() {
    let root = tempfile::tempdir().unwrap();
    let machines = root.path().join("Machines");
    let folder = machines.join("guest");
    fs::create_dir_all(&folder).unwrap();
    installer(&folder, None);
    fs::write(
        folder.join("machine.json"),
        r#"{
        "kind":"linux","name":"guest","cores":2,"memory_mb":2048,
        "disk":"disk.img","firmware_code":"code.fd","firmware_vars":"vars.fd",
        "manual_linux":true,"installer":"installer.iso"
    }"#,
    )
    .unwrap();
    let mut launch = crate::store::find(&machines, "guest").unwrap().launch.unwrap();
    fs::create_dir_all(&launch.run_dir).unwrap();
    assert!(launch.manual_linux && launch.installer.as_ref().unwrap().is_file());
    assert!(prepare(&mut launch).is_none());
    assert!(launch.installer_boot.is_none() && launch.answer_disc.is_none());
    assert!(fs::read_dir(launch.run_dir).unwrap().next().is_none());
}

#[test]
fn graphical_boot_keeps_the_iso_and_initrd_and_adds_an_executable_finish_hook() {
    let root = tempfile::tempdir().unwrap();
    let iso = installer(root.path(), None);
    let before = fs::read(&iso).unwrap();
    let (dir, boot) = stage(&iso, root.path(), None).unwrap();
    assert_eq!(fs::read(&boot.kernel).unwrap(), b"ARM64 kernel");
    assert_eq!(
        boot.command_line,
        "net.ifnames=0 console=tty1 preseed/file=/cdrom/simple-cdd/default.preseed \
         simple-cdd/profiles=kali,offline --- quiet"
    );
    let initrd = fs::read(&boot.initrd).unwrap();
    let prefix = b"graphical initrd!\0\0\0";
    let archive = initrd.strip_prefix(prefix.as_slice()).unwrap();
    assert!(archive.starts_with(b"070701"));
    // Extract into an empty directory so the staging copy cannot satisfy this check.
    let unpack = tempfile::tempdir().unwrap();
    fs::write(unpack.path().join("hook.cpio"), archive).unwrap();
    let output =
        Command::new("/usr/bin/tar").current_dir(unpack.path()).args(["-xf", "hook.cpio"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let hook = unpack.path().join("usr/lib/finish-install.d/09guesthouse-display");
    assert_eq!(fs::read(&hook).unwrap(), DISPLAY);
    assert_ne!(hook.metadata().unwrap().permissions().mode() & 0o100, 0);
    drop(dir);
    assert!(!boot.kernel.exists() && !boot.initrd.exists());
    assert_eq!(fs::read(iso).unwrap(), before);
}

#[test]
fn missing_installer_files_leave_no_partial_boot_directory() {
    for missing in [KERNEL, INITRD] {
        let root = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let iso = installer(root.path(), Some(missing));
        let error = stage(&iso, run.path(), None).unwrap_err();
        assert!(error.to_string().contains(missing), "{error}");
        assert!(fs::read_dir(run.path()).unwrap().next().is_none());
    }
}

fn packages(dir: &Path) {
    let mut sums = String::new();
    for name in PACKAGES {
        let package = dir.join(name);
        fs::write(&package, name).unwrap();
        sums.push_str(&format!("{}  {name}\n", sha256_of(&package).unwrap()));
    }
    fs::write(dir.join("SHA256SUMS"), sums).unwrap();
}

#[test]
fn first_boot_checks_the_kernel_archives_and_dependencies_before_installing() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let marker = dir.join("installed");
    packages(dir);
    // Exercise the real ordering and error handling without a running Linux guest.
    // Stop at dpkg, before the service tries to load the module or remove itself.
    let script = include_str!("../kali-kosm.sh")
        .replace("stage=/var/lib/guesthouse-kosm", "stage=$PWD")
        .replace("/etc/os-release", "os-release")
        .replace("/sys/bus/pci/devices/*/uevent", "uevent")
        .replace("apt-get", "apt_stub")
        .replace("dpkg-deb", "unpack_stub");
    fs::write(dir.join("os-release"), "ID=kali\n").unwrap();
    fs::write(dir.join("uevent"), "PCI_ID=1AF4:10F1\n").unwrap();
    let stubs = r#"
        uname() { echo "$KERNEL"; }
        sha256sum() { /usr/bin/shasum -a 256 "$@"; }
        apt_stub() { [ "$1" = --simulate ] || exit 1; echo "$PLAN"; }
        unpack_stub() { :; }
        ldd() { echo "$LINKS"; }
        dpkg() {
            if [ "$1" = --print-architecture ]; then echo arm64; return; fi
            echo "$@" > installed
            exit 1
        }
    "#;
    let run = |kernel: &str, plan: &str, links: &str| {
        let out = Command::new("/bin/sh")
            .current_dir(dir)
            .env("KERNEL", kernel)
            .env("PLAN", plan)
            .env("LINKS", links)
            .arg("-c")
            .arg(format!("{stubs}\n{script}"))
            .output()
            .unwrap();
        out.status.success()
    };
    let abi = "7.1.5+kali-arm64";
    let plan = "Inst guesthouse-kosm-kmod\nInst guesthouse-kosm-mesa";
    assert!(run("another-kernel", plan, ""));
    assert!(!run(abi, "Inst unrelated", ""));
    assert!(!run(abi, plan, "libSPIRV-Tools.so => not found"));
    fs::write(dir.join(PACKAGES[1]), "changed").unwrap();
    assert!(!run(abi, plan, ""));
    assert!(!marker.exists());
    packages(dir);
    assert!(!run("7.2.15+kali-arm64", plan, ""));
    assert_eq!(fs::read_to_string(&marker).unwrap(), format!("--install {}\n", PACKAGES.join(" ")));
    fs::remove_file(&marker).unwrap();
    assert!(!run(abi, plan, ""));
    assert_eq!(fs::read_to_string(marker).unwrap(), format!("--install {}\n", PACKAGES.join(" ")));
}

#[test]
fn only_complete_packages_travel_with_the_display_hook() {
    let bundle = tempfile::tempdir().unwrap();
    let dir = bundle.path();
    packages(dir);
    fs::write(dir.join("unrelated.deb"), "unrelated").unwrap();
    let check = |drivers: bool| {
        let run = tempfile::tempdir().unwrap();
        let root = run.path();
        let initrd = root.join("initrd");
        File::create(&initrd).unwrap();
        append_hook(root, &initrd, Some(dir)).unwrap();
        let out = tempfile::tempdir().unwrap();
        assert!(
            Command::new("/usr/bin/tar")
                .current_dir(out.path())
                .arg("-xf")
                .arg(initrd)
                .status()
                .unwrap()
                .success()
        );
        assert!(out.path().join(HOOK).is_file());
        let payload = out.path().join(PAYLOAD);
        assert_eq!(payload.exists(), drivers);
        if drivers {
            for name in PACKAGES.into_iter().chain(["SHA256SUMS"]) {
                assert_eq!(fs::read(payload.join(name)).unwrap(), fs::read(dir.join(name)).unwrap());
            }
            assert!(payload.join("guesthouse-kosm.service").is_file());
            assert!(payload.join("install.sh").is_file());
            assert!(!payload.join("unrelated.deb").exists());
        }
    };
    check(true);
    let kmod = dir.join(PACKAGES[0]);
    fs::write(&kmod, "damaged").unwrap();
    check(false);
    fs::remove_file(&kmod).unwrap();
    check(false);
    fs::write(dir.join("other"), PACKAGES[0]).unwrap();
    symlink("other", kmod).unwrap();
    check(false);
}

#[test]
fn finish_hook_requires_kali_arm64_and_kosmodrom_and_preserves_local_rules() {
    let root = tempfile::tempdir().unwrap();
    let rules = root.path().join("target/etc/udev/rules.d");
    let rule = rules.join("72-guesthouse-efi.rules");
    let release = root.path().join("target/etc/os-release");
    let device = root.path().join("sys/bus/pci/devices/0000:00:05.0");
    // Keep the installer's paths relative to the fixture and simulate only its dpkg query.
    let script = std::str::from_utf8(DISPLAY)
        .unwrap()
        .replace("/target", "./target")
        .replace("/sys/", "./sys/")
        .replace("src=/guesthouse-kosm", "src=./guesthouse-kosm");
    let run = |arch: &str| {
        let output = Command::new("/bin/sh")
            .current_dir(root.path())
            .env("ARCH", arch)
            .arg("-c")
            .arg(format!("chroot() {{ echo \"$ARCH\"; }}\n{script}"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    run("arm64");
    assert!(!rules.exists());
    fs::create_dir_all(&rules).unwrap();
    fs::create_dir_all(&device).unwrap();
    fs::write(&release, "ID=kali\n").unwrap();
    fs::write(device.join("uevent"), "PCI_ID=1AF4:1050\n").unwrap();
    run("arm64");
    assert!(!rule.exists());
    fs::write(device.join("uevent"), "PCI_ID=1AF4:10F1\n").unwrap();
    run("amd64");
    assert!(!rule.exists());
    fs::write(&release, "ID=debian\n").unwrap();
    run("arm64");
    assert!(!rule.exists());
    fs::write(&release, "ID=kali\n").unwrap();
    run("arm64");
    let contents = fs::read_to_string(&rule).unwrap();
    for part in
        [r#"KERNEL=="fb0""#, r#"ATTR{name}=="EFI VGA""#, "PCI_ID=1AF4:10F1", r#"TAG+="master-of-seat""#]
    {
        assert!(contents.contains(part), "{contents}");
    }
    fs::write(&rule, "local rule").unwrap();
    run("arm64");
    assert_eq!(fs::read_to_string(&rule).unwrap(), "local rule");
    fs::remove_file(&rule).unwrap();
    symlink("local.rules", &rule).unwrap();
    run("arm64");
    assert!(rule.is_symlink() && !rules.join("local.rules").exists());

    let units = root.path().join("target/etc/systemd/system");
    let stage = root.path().join("target/var/lib/guesthouse-kosm");
    let link = units.join("multi-user.target.wants/guesthouse-kosm.service");
    fs::create_dir_all(&units).unwrap();
    fs::create_dir_all(stage.parent().unwrap()).unwrap();
    run("arm64");
    assert!(!stage.exists() && !link.is_symlink());
    let bundle = tempfile::tempdir().unwrap();
    packages(bundle.path());
    let payload = root.path().join(PAYLOAD);
    stage_drivers(bundle.path(), &payload).unwrap();
    run("amd64");
    assert!(!stage.exists() && !link.is_symlink());
    fs::remove_file(payload.join("guesthouse-kosm.service")).unwrap();
    run("arm64");
    assert!(!stage.exists() && !link.is_symlink());
    fs::write(payload.join("guesthouse-kosm.service"), include_bytes!("../kali-kosm.service")).unwrap();
    run("arm64");
    assert!(link.is_symlink() && link.is_file());
    assert_eq!(fs::read(&link).unwrap(), include_bytes!("../kali-kosm.service"));
    assert_eq!(fs::read(stage.join("install.sh")).unwrap(), include_bytes!("../kali-kosm.sh"));
    assert_eq!(fs::read_dir(&stage).unwrap().count(), 4);
    fs::write(stage.join("install.sh"), "local").unwrap();
    run("arm64");
    assert_eq!(fs::read(stage.join("install.sh")).unwrap(), b"local");
}

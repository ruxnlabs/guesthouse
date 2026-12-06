//! The setup's boot from Guesthouse's own disk: what goes on that disk for each loader, the text
//! of its settings, the document that boots it, and the GRUB images that can't be copied.

use super::check::{EspTree, Fs, FsFacts, PartFacts, classify, file_system, serial_of};
use super::entry::{Boot, MODULAR_GRUB};
use super::grub_image::{self, made_up};
use super::setup_disk::{self, Content, boot_setup_disk, served_partitions, setup_files, with_fat_serial};
use crate::machine::{Guest, Machine};
use guesthouse_control::Support;
use serde_json::json;
use std::path::PathBuf;

const ROOT_UUID: &str = "6d1a2b3c-4d5e-4f60-8a7b-9c0d1e2f3a4b";
const BOOT_UUID: &str = "11111111-2222-4333-8444-555555555555";
/// The modules of a distribution's signed GRUB image that the setup's grub.cfg uses.
const SIGNED: [&str; 10] =
    ["normal", "linux", "search", "part_gpt", "test", "regexp", "ext2", "btrfs", "xfs", "fat"];

fn tree(files: &[(&str, Option<&str>)]) -> EspTree {
    let mut esp = EspTree::default();
    for (path, text) in files {
        esp.add(path, text.map(str::to_owned));
    }
    esp
}

fn esp_part() -> PartFacts {
    PartFacts {
        number: 1,
        kind: "EFI system".into(),
        part_uuid: "aaaaaaaa-0000-4000-8000-000000000001".into(),
        fs: Some(FsFacts { kind: Fs::Vfat, uuid: "ABCD-1234".into() }),
    }
}

fn linux(number: u32, kind: &str, fs: Fs, uuid: &str) -> PartFacts {
    PartFacts {
        number,
        kind: kind.into(),
        part_uuid: format!("bbbbbbbb-0000-4000-8000-00000000000{number}"),
        fs: Some(FsFacts { kind: fs, uuid: uuid.into() }),
    }
}

/// The owner's Arch on Disk 1, as R1 read its EFI partition: systemd-boot, kernels on the ESP.
fn arch_esp() -> EspTree {
    let entry = format!(
        "title   Arch Linux\nlinux   /vmlinuz-linux\ninitrd  /intel-ucode.img\ninitrd  /initramfs-linux.img\noptions root=UUID={ROOT_UUID} rw quiet\n"
    );
    let mut esp = tree(&[
        ("EFI/BOOT/BOOTX64.EFI", None),
        ("EFI/systemd/systemd-bootx64.efi", None),
        ("loader/loader.conf", Some("default  arch.conf\ntimeout  3\nconsole-mode max\n")),
        ("loader/entries/arch-fallback.conf", Some("title Arch Linux (fallback)\nlinux /vmlinuz-linux\n")),
        ("vmlinuz-linux", None),
        ("intel-ucode.img", None),
        ("initramfs-linux.img", None),
        ("initramfs-linux-fallback.img", None),
    ]);
    esp.add("loader/entries/arch.conf", Some(entry));
    esp
}

fn paths(files: &[(String, Content)]) -> Vec<&str> {
    files.iter().map(|(path, _)| path.as_str()).collect()
}

fn text<'a>(files: &'a [(String, Content)], path: &str) -> &'a str {
    match files.iter().find(|(at, _)| at == path).map(|(_, content)| content) {
        Some(Content::Text(text)) => text,
        other => panic!("{path}: {other:?}"),
    }
}

const HEADER: &str = "# Guesthouse: the one boot, from Guesthouse's own disk (GHSETUP), that sets this system up as a\n\
                      # guest and then powers off. The system's EFI partition isn't changed.\n";

#[test]
fn the_owners_arch_boots_a_copy_of_its_systemd_boot_kernel_and_fallback_initramfs() {
    let parts = [esp_part(), linux(2, "Linux root", Fs::Ext("ext4"), ROOT_UUID)];
    let found = classify(Some(&arch_esp()), &parts);
    assert_eq!(found.check.line(), "Arch Linux, systemd-boot, ext4: Guesthouse can set it up");
    assert_eq!((found.esp, found.esp_serial), (Some(1), Some(0xABCD_1234)));
    let boot = found.boot.expect("a boot");
    let files = setup_files(&boot, "#!/bin/sh\n");
    assert_eq!(
        paths(&files),
        [
            "EFI/BOOT/BOOTX64.EFI",
            "loader/loader.conf",
            "loader/entries/guesthouse-setup.conf",
            "vmlinuz-linux",
            "intel-ucode.img",
            "initramfs-linux-fallback.img",
            "guesthouse/setup-boot.sh",
        ]
    );
    assert_eq!(files[0].1, Content::Esp("EFI/systemd/systemd-bootx64.efi".into()));
    assert_eq!(files[5].1, Content::Esp("initramfs-linux-fallback.img".into()));
    assert_eq!(
        text(&files, "loader/loader.conf"),
        format!("{HEADER}default guesthouse-setup.conf\ntimeout 0\neditor no\n")
    );
    assert_eq!(
        text(&files, "loader/entries/guesthouse-setup.conf"),
        format!(
            "{HEADER}title   Guesthouse setup (one time)\n\
             linux   /vmlinuz-linux\n\
             initrd  /intel-ucode.img\n\
             initrd  /initramfs-linux-fallback.img\n\
             options root=UUID={ROOT_UUID} rw systemd.run=\"/bin/sh -c 'test -f /efi/guesthouse/setup-boot.sh && exec /bin/sh /efi/guesthouse/setup-boot.sh; test -f /boot/guesthouse/setup-boot.sh && exec /bin/sh /boot/guesthouse/setup-boot.sh; test -f /boot/efi/guesthouse/setup-boot.sh && exec /bin/sh /boot/efi/guesthouse/setup-boot.sh; mkdir -p /run/guesthouse-setup && mount LABEL=GHSETUP /run/guesthouse-setup && exec /bin/sh /run/guesthouse-setup/guesthouse/setup-boot.sh'\" systemd.run_success_action=poweroff systemd.run_failure_action=poweroff\n"
        )
    );
    assert_eq!(text(&files, "guesthouse/setup-boot.sh"), "#!/bin/sh\n");
}

#[test]
fn the_setups_words_hold_nothing_systemd_or_grub_would_change() {
    let parts = [esp_part(), linux(2, "Linux root", Fs::Ext("ext4"), ROOT_UUID)];
    let boot = classify(Some(&arch_esp()), &parts).boot.unwrap();
    // systemd expands $NAME in systemd.run's command (seen in R5-R9), and the kernel takes 2048 bytes.
    let words = setup_disk::setup_words(&boot);
    assert!(!words.contains('$') && words.len() < 640, "{words}");
    // A word that picks a target stops systemd.run from running; quiet hides the setup's progress.
    assert_eq!(
        setup_disk::command_line("root=UUID=x rw quiet systemd.unit=graphical.target splash", &boot),
        format!("root=UUID=x rw {words}")
    );
}

#[test]
fn a_systemd_boot_entry_whose_files_arent_there_is_not_known() {
    let parts = [esp_part(), linux(2, "Linux root", Fs::Ext("ext4"), ROOT_UUID)];
    let mut esp = arch_esp();
    esp = {
        let mut without = EspTree::default();
        for path in ["loader/loader.conf", "loader/entries/arch.conf", "vmlinuz-linux", "intel-ucode.img"] {
            without.add(path, esp.text(path).map(str::to_owned));
        }
        without.add("initramfs-linux.img", None);
        without
    };
    let found = classify(Some(&esp), &parts);
    assert_eq!(found.check.support, Support::Unknown);
    assert!(found.check.reason.contains("EFI/systemd/systemd-bootx64.efi"), "{}", found.check.reason);
    esp.add("EFI/systemd/systemd-bootx64.efi", None);
    assert_eq!(classify(Some(&esp), &parts).check.support, Support::Supported, "the fallback isn't needed");
}

fn grub_esp(folder: &str, stub: &str, modules: &[&str], prefix: Option<&str>) -> EspTree {
    let image = format!("EFI/{folder}/grubx64.efi");
    let mut esp =
        tree(&[(&format!("EFI/{folder}/shimx64.efi"), None), (&image, None), ("EFI/BOOT/BOOTX64.EFI", None)]);
    esp.add(&format!("EFI/{folder}/grub.cfg"), Some(stub.to_owned()));
    esp.add_grub(&image, grub_image::read(&made_up(modules, prefix)).expect("a module list"));
    esp
}

fn ubuntu_stub(prefix: &str) -> String {
    format!(
        "search.fs_uuid {ROOT_UUID} root hd0,gpt2 \nset prefix=($root){prefix}\nconfigfile $prefix/grub.cfg\n"
    )
}

#[test]
fn ubuntus_signed_grub_is_copied_with_a_grub_cfg_where_its_prefix_says() {
    let parts = [esp_part(), linux(2, "Linux data", Fs::Ext("ext4"), ROOT_UUID)];
    let esp = grub_esp("ubuntu", &ubuntu_stub("'/boot/grub'"), &SIGNED, Some("/EFI/ubuntu"));
    let found = classify(Some(&esp), &parts);
    assert_eq!(found.check.line(), "Ubuntu, GRUB, ext4: Guesthouse can set it up");
    let boot = found.boot.unwrap();
    let Boot::Grub(plan) = &boot else { panic!("{boot:?}") };
    assert_eq!(
        (plan.prefix.as_str(), plan.boot_dir.as_str(), &plan.subvolume),
        ("EFI/ubuntu", "/boot", &None)
    );
    let files = setup_files(&boot, "#!/bin/sh\n");
    assert_eq!(
        paths(&files),
        ["EFI/BOOT/BOOTX64.EFI", "EFI/ubuntu/grub.cfg", "EFI/BOOT/grub.cfg", "guesthouse/setup-boot.sh"]
    );
    assert_eq!(files[0].1, Content::Esp("EFI/ubuntu/grubx64.efi".into()));
    let cfg = text(&files, "EFI/ubuntu/grub.cfg");
    assert_eq!(cfg, text(&files, "EFI/BOOT/grub.cfg"));
    assert!(cfg.starts_with(&format!("{HEADER}set timeout=0\nset default=0\ninsmod part_gpt\n")), "{cfg}");
    assert!(
        cfg.contains(&format!("search.fs_uuid {ROOT_UUID} root hd0,gpt2\nset gh_boot=($root)/boot\n")),
        "{cfg}"
    );
    assert!(
        cfg.contains(&format!(
            "        linux $gh_boot/vmlinuz root=UUID={ROOT_UUID} ro systemd.run=/boot/efi/guesthouse/setup-boot.sh systemd.run_success_action=poweroff systemd.run_failure_action=poweroff\n        initrd $gh_boot/initrd.img\n"
        )),
        "{cfg}"
    );
    assert!(!cfg.contains("systemd.run=\""), "GRUB's words take no quotes: {cfg}");
}

#[test]
fn debians_btrfs_root_in_a_subvolume_is_mounted_from_it() {
    let parts = [esp_part(), linux(2, "Linux data", Fs::Btrfs, ROOT_UUID)];
    let esp = grub_esp("debian", &ubuntu_stub("'/@/boot/grub'"), &SIGNED, Some("/EFI/debian"));
    let found = classify(Some(&esp), &parts);
    assert_eq!(found.check.line(), "Debian, GRUB, btrfs: Guesthouse can set it up");
    let boot = found.boot.unwrap();
    let cfg = text(&setup_files(&boot, ""), "EFI/debian/grub.cfg").to_owned();
    assert!(cfg.contains("set gh_boot=($root)/@/boot\n"), "{cfg}");
    assert!(cfg.contains(&format!("root=UUID={ROOT_UUID} ro rootflags=subvol=@ systemd.run=")), "{cfg}");
}

#[test]
fn fedoras_root_is_the_btrfs_beside_its_own_boot() {
    let stub = format!(
        "search --no-floppy --root-dev-only --fs-uuid --set=dev {BOOT_UUID}\nset prefix=($dev)/grub2\nexport $prefix\nconfigfile $prefix/grub.cfg\n"
    );
    let esp = grub_esp("fedora", &stub, &SIGNED, Some("/EFI/fedora"));
    let parts = [
        esp_part(),
        linux(2, "Linux data", Fs::Ext("ext4"), BOOT_UUID),
        linux(3, "Linux data", Fs::Btrfs, ROOT_UUID),
    ];
    let found = classify(Some(&esp), &parts);
    assert_eq!(found.check.line(), "Fedora, GRUB, btrfs: Guesthouse can set it up");
    let cfg = text(&setup_files(&found.boot.unwrap(), ""), "EFI/fedora/grub.cfg").to_owned();
    assert!(cfg.contains("set gh_boot=($dev)\n"), "{cfg}");
    assert!(cfg.contains(&format!("root=UUID={ROOT_UUID} ro rootflags=subvol=root systemd.run=")), "{cfg}");
    assert!(cfg.contains("initrd $gh_boot/initramfs-$gh_version.img"), "{cfg}");
}

#[test]
fn a_grub_made_by_grub_install_is_not_supported_for_setup_yet() {
    let parts = [esp_part(), linux(2, "Linux root", Fs::Ext("ext4"), ROOT_UUID)];
    let expected = format!("Arch Linux, GRUB, ext4: Guesthouse can't set it up. {MODULAR_GRUB}");
    // Arch's grub-install: a small image whose prefix is on the root, its menu there too.
    let mut arch = tree(&[("EFI/arch/grubx64.efi", None)]);
    arch.add_grub(
        "EFI/arch/grubx64.efi",
        grub_image::read(&made_up(&["part_gpt", "ext2"], Some("(,gpt2)/boot/grub"))).unwrap(),
    );
    let found = classify(Some(&arch), &parts);
    assert_eq!(found.check.line(), expected);
    assert!(found.check.line().contains("isn't supported for setup yet"));
    // The same with a small menu beside it, as some put there.
    let stub = ubuntu_stub("/boot/grub");
    let mut beside = grub_esp("arch", &stub, &["part_gpt", "ext2", "search"], Some("/boot/grub"));
    assert_eq!(classify(Some(&beside), &parts).check.line(), expected);
    // A full image that lacks one module the setup's menu needs.
    beside.add_grub(
        "EFI/arch/grubx64.efi",
        grub_image::read(&made_up(&SIGNED[1..], Some("/EFI/arch"))).unwrap(),
    );
    assert_eq!(classify(Some(&beside), &parts).check.line(), expected);
    // GRUB's settings on the EFI partition, as grub-install --boot-directory puts them.
    let on_esp =
        tree(&[("EFI/GRUB/grubx64.efi", None), ("grub/grub.cfg", Some("menuentry 'Arch Linux' {\n}\n"))]);
    let found = classify(Some(&on_esp), &parts);
    assert_eq!((found.check.support, found.check.reason.as_str()), (Support::NotSupported, MODULAR_GRUB));
}

#[test]
fn a_grub_images_prefix_and_modules_are_read_from_its_bytes() {
    let image = grub_image::read(&made_up(&["normal", "linux"], Some("/EFI/ubuntu"))).unwrap();
    assert_eq!(image.prefix.as_deref(), Some("/EFI/ubuntu"));
    assert_eq!(image.modules, ["normal", "linux"]);
    assert_eq!(image.missing(&["linux", "regexp"]), ["regexp"]);
    assert!(image.prefix_on_its_partition());
    let other = grub_image::read(&made_up(&[], Some("(hd0,gpt2)/boot/grub"))).unwrap();
    assert!(!other.prefix_on_its_partition());
    assert_eq!(grub_image::read(b"MZ no module list mimg here"), None);
}

fn machine() -> Machine {
    Machine {
        name: "arch".into(),
        pipe_tag: "t".into(),
        disk: PathBuf::from(r"D:\machines\arch\disk.vhdx"),
        memory_mb: 4096,
        processors: 4,
        tpm: false,
        nested_virtualization: false,
        network: None,
        guest: Guest::Linux,
        more_disks: Vec::new(),
        console_access: Vec::new(),
        shares: Vec::new(),
    }
}

#[test]
fn the_setups_start_boots_its_disk_and_other_starts_are_as_they_were() {
    let plain = serde_json::to_value(machine().document()).unwrap();
    assert_eq!(plain["VirtualMachine"]["Chipset"]["Uefi"], json!({"Console": "Default"}));
    let mut document = machine().document();
    boot_setup_disk(&mut document, r"D:\machines\arch\drive-setup.vhdx");
    let vm = &serde_json::to_value(&document).unwrap()["VirtualMachine"];
    assert_eq!(
        vm["Chipset"]["Uefi"],
        json!({"Console": "Default", "BootThis": {"DeviceType": "ScsiDrive", "DevicePath": "Primary", "DiskNumber": 1}})
    );
    assert_eq!(
        vm["Devices"]["Scsi"]["Primary"]["Attachments"]["1"],
        json!({"Type": "VirtualDisk", "Path": r"D:\machines\arch\drive-setup.vhdx"})
    );
}

#[test]
fn the_setups_start_leaves_the_efi_partition_out() {
    let kinds = [(1, "EFI system"), (2, "Linux root"), (3, "Linux home"), (4, "Windows data")];
    assert_eq!(served_partitions(&[1, 2, 3], &kinds), [2, 3]);
    assert_eq!(served_partitions(&[2], &kinds), [2]);
}

#[test]
fn the_setup_disk_takes_the_efi_partitions_fat_serial() {
    let mut esp = vec![0u8; 4096];
    esp[82..87].copy_from_slice(b"FAT32");
    esp[67..71].copy_from_slice(&0xABCD_1234u32.to_le_bytes());
    assert_eq!(file_system(&esp), Some(FsFacts { kind: Fs::Vfat, uuid: "ABCD-1234".into() }));
    assert_eq!(serial_of("ABCD-1234"), Some(0xABCD_1234));
    assert_eq!(serial_of("ABCD1234"), None);
    // The setup's disk as diskpart formats it: 512-byte sectors, the backup boot sector at 6.
    let mut disk = vec![0u8; 8192];
    for at in [0, 6 * 512] {
        disk[at + 82..at + 87].copy_from_slice(b"FAT32");
    }
    disk[11..13].copy_from_slice(&512u16.to_le_bytes());
    disk[50..52].copy_from_slice(&6u16.to_le_bytes());
    with_fat_serial(&mut disk, 0xABCD_1234).unwrap();
    assert_eq!(disk[67..71], 0xABCD_1234u32.to_le_bytes());
    assert_eq!(disk[6 * 512 + 67..6 * 512 + 71], 0xABCD_1234u32.to_le_bytes());
    assert!(with_fat_serial(&mut [0u8; 512], 1).is_err(), "not FAT32");
}

#[test]
fn the_plan_says_the_efi_partition_isnt_changed() {
    let parts = [esp_part(), linux(2, "Linux root", Fs::Ext("ext4"), ROOT_UUID)];
    let boot = classify(Some(&arch_esp()), &parts).boot.unwrap();
    let changes = super::plan::boot_changes(&boot);
    assert!(changes[0].starts_with("The EFI partition isn't changed"), "{changes:?}");
    assert!(changes[1].contains("an entry like loader/entries/arch.conf"), "{changes:?}");
}

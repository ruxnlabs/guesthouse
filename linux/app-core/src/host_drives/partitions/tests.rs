use super::*;
use crate::host_drives::tests::{fake_disk, name_it};
use crate::host_drives::{HostPartition, host_drives};
use crate::testing::{Scratch, scratch_context};
use std::os::unix::fs::symlink;

pub(crate) const DISK: &str = "nvme-Some_SSD_1";
pub(crate) const DISK_GUID: &str = "fb2ad0b4-8f6d-4ca7-a941-e1ff93d290f6";
pub(crate) const ESP: &str = "2cc94b3d-4857-4a85-86d2-b032a84e647c";
pub(crate) const WINDOWS: &str = "d2febb76-261e-4a68-9a56-385649599ff5";
pub(crate) const LINUX: &str = "28fa695a-f1c9-4ae8-bb1a-3dc884ffd806";
const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
const LINUX_ROOT: &str = "4f68bce3-e8cd-4db1-96e7-fbcaf984b709";

/// A partition as sysfs and udev show it: its folder in the disk's, the same at the top as the kernel
/// links it, its node, and its name under by-partuuid.
pub(crate) fn fake_gpt_partition(
    scratch: &Scratch,
    disk: &str,
    number: u32,
    (start, sectors): (u64, u64),
    (uuid, type_guid, name): (&str, &str, &str),
) {
    let part = format!("{disk}p{number}");
    let dev = format!("259:{}", 10 + number);
    scratch.write(&format!("block/{disk}/{part}/partition"), format!("{number}\n"));
    scratch.write(&format!("block/{disk}/{part}/dev"), format!("{dev}\n"));
    scratch.write(&format!("block/{disk}/{part}/start"), format!("{start}\n"));
    scratch.write(&format!("block/{disk}/{part}/size"), format!("{sectors}\n"));
    let top = scratch.path(&format!("block/{part}"));
    if !top.exists() {
        symlink(scratch.path(&format!("block/{disk}/{part}")), top).unwrap();
    }
    scratch.write(
        &format!("udev/b{dev}"),
        format!(
            "E:ID_PART_TABLE_UUID={DISK_GUID}\nE:ID_PART_TABLE_TYPE=gpt\nE:ID_PART_ENTRY_SCHEME=gpt\n\
             E:ID_PART_ENTRY_NAME={name}\nE:ID_PART_ENTRY_UUID={uuid}\nE:ID_PART_ENTRY_TYPE={type_guid}\n\
             E:ID_PART_ENTRY_NUMBER={number}\n"
        ),
    );
    scratch.write(&format!("dev/{part}"), "");
    std::fs::create_dir_all(scratch.path("partition-ids")).unwrap();
    symlink(scratch.path(&format!("dev/{part}")), scratch.path(&format!("partition-ids/{uuid}"))).unwrap();
}

/// A PC with one GPT disk holding an ESP, a Windows and a Linux.
pub(crate) fn pc_with_a_gpt_disk(scratch: &Scratch) -> Context {
    fake_disk(scratch, "nvme0n1", "259:0", 4_000_000, "Some SSD");
    scratch.write("block/nvme0n1/queue/logical_block_size", "512\n");
    name_it(scratch, DISK, "nvme0n1");
    fake_gpt_partition(
        scratch,
        "nvme0n1",
        1,
        (2048, 614_400),
        (ESP, ESP_TYPE, "EFI\\x20system\\x20partition"),
    );
    fake_gpt_partition(scratch, "nvme0n1", 2, (616_448, 2_000_000), (WINDOWS, BASIC_DATA, "Basic\\x20data"));
    fake_gpt_partition(scratch, "nvme0n1", 3, (2_616_448, 1_000_000), (LINUX, LINUX_ROOT, "arch"));
    scratch_context(scratch)
}

#[test]
fn a_guid_is_kept_as_a_gpt_stores_it() {
    let esp = guid_bytes(ESP_TYPE).unwrap();
    assert_eq!(
        esp,
        [0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b]
    );
    for wrong in [
        "",
        "c12a7328f81f11d2ba4b00a0c93ec93b",
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93",
        "g12a7328-f81f-11d2-ba4b-00a0c93ec93b",
    ] {
        assert_eq!(guid_bytes(wrong), None, "{wrong}");
    }
}

#[test]
fn what_udev_writes_in_codes_is_read_back() {
    assert_eq!(unescape_udev("Basic\\x20data\\x20partition"), "Basic data partition");
    assert_eq!(unescape_udev("a\\x2"), "a\\x2", "too short to be a code");
    assert_eq!(unescape_udev("\\xzz"), "\\xzz");
}

#[test]
fn the_made_disk_keeps_each_partition_where_and_what_it_is_and_the_drives_guid() {
    let scratch = Scratch::new();
    let context = pc_with_a_gpt_disk(&scratch);
    scratch.write(
        "udev/b259:12",
        format!(
            "{}E:ID_PART_ENTRY_FLAGS=0x8000000000000001\n",
            std::fs::read_to_string(scratch.path("udev/b259:12")).unwrap()
        ),
    );
    let drive = Drive::partitions(DISK, vec![WINDOWS.into(), ESP.into()]);
    let made = made(&context, &drive).unwrap();
    assert_eq!(made.block_size, 512);
    assert_eq!(made.disk_guid, guid_bytes(DISK_GUID).unwrap(), "the drive's own, so Windows finds itself");
    let windows = &made.partitions[0];
    assert_eq!((windows.start, windows.blocks), (616_448, 2_000_000));
    assert_eq!(windows.guid, guid_bytes(WINDOWS).unwrap());
    assert_eq!(windows.type_guid, guid_bytes(BASIC_DATA).unwrap());
    assert_eq!(windows.attributes, 0x8000_0000_0000_0001);
    assert_eq!(windows.name, "Basic data");
    let esp = &made.partitions[1];
    assert_eq!(
        (esp.start, esp.blocks, esp.attributes, esp.name.as_str()),
        (2048, 614_400, 0, "EFI system partition")
    );
    let layout = made.layout().unwrap();
    assert_eq!(layout.partitions().len(), 2);
    assert!(layout.blocks() > 2_616_448, "the disk ends past its last partition");
}

#[test]
fn larger_blocks_are_counted_in_the_drives_own() {
    let scratch = Scratch::new();
    let context = pc_with_a_gpt_disk(&scratch);
    scratch.write("block/nvme0n1/queue/logical_block_size", "4096\n");
    let made = made(&context, &Drive::partitions(DISK, vec![ESP.into()])).unwrap();
    assert_eq!((made.block_size, made.partitions[0].start, made.partitions[0].blocks), (4096, 256, 76_800));
    scratch.write("block/nvme0n1/nvme0n1p1/start", "2049\n");
    let error = made_error(&context, &Drive::partitions(DISK, vec![ESP.into()]));
    assert!(error.contains("well enough"), "{error}");
}

fn made_error(context: &Context, drive: &Drive) -> String {
    made(context, drive).unwrap_err().0
}

#[test]
fn a_partition_that_is_gone_another_drives_or_an_mbrs_is_refused() {
    let scratch = Scratch::new();
    let context = pc_with_a_gpt_disk(&scratch);
    let gone = made_error(&context, &Drive::partitions(DISK, vec!["0000".into()]));
    assert!(gone.contains("partition 0000 of the drive nvme-Some_SSD_1 is missing"), "{gone}");
    fake_disk(&scratch, "sdb", "8:16", 1000, "Stick");
    name_it(&scratch, "usb-Stick", "sdb");
    let elsewhere = made_error(&context, &Drive::partitions("usb-Stick", vec![ESP.into()]));
    assert_eq!(elsewhere, format!("The partition {ESP} is not on the drive usb-Stick."));
    scratch.write(
        "udev/b259:13",
        std::fs::read_to_string(scratch.path("udev/b259:13")).unwrap().replace("SCHEME=gpt", "SCHEME=dos"),
    );
    let mbr = made_error(&context, &Drive::partitions(DISK, vec![LINUX.into()]));
    assert!(mbr.contains("MBR"), "{mbr}");
    scratch.write("udev/b259:13", "E:ID_PART_ENTRY_SCHEME=gpt\n");
    let unknown = made_error(&context, &Drive::partitions(DISK, vec![LINUX.into()]));
    assert!(unknown.contains("udev doesn't know"), "{unknown}");
}

#[test]
fn a_drive_lists_its_partitions_in_order_with_what_the_host_does_with_them() {
    let scratch = Scratch::new();
    let context = pc_with_a_gpt_disk(&scratch);
    scratch.write("mountinfo", "36 1 259:13 / / rw - btrfs /dev/nvme0n1p3 rw\n");
    let drives = host_drives(&context);
    let parts: Vec<&HostPartition> = drives[0].partitions.iter().collect();
    assert_eq!(parts.iter().map(|part| part.number).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(parts[0].uuid, ESP);
    assert_eq!(parts[0].name, "EFI system partition");
    assert!(parts[0].gpt);
    assert_eq!(parts[0].bytes, 614_400 * 512);
    assert_eq!(parts[0].in_use, None);
    assert_eq!(parts[2].in_use.as_deref(), Some("mounted at /"));
    assert_eq!(
        drives[0].in_use.as_deref(),
        Some("in use, as nvme0n1p3 is mounted at /"),
        "the disk is still in use"
    );
    assert_eq!(parts[2].title(), "Partition 3, 512 MB, arch");
}

#[test]
fn opening_needs_the_partitions_to_be_block_devices() {
    let scratch = Scratch::new();
    let context = pc_with_a_gpt_disk(&scratch);
    // The stand-in nodes are plain files, as a test can't make block devices.
    let error = open(&context, &Drive::partitions(DISK, vec![ESP.into()])).unwrap_err().0;
    assert_eq!(error, format!("The partition {ESP} of {DISK} is not a partition."));
}

#[test]
fn the_server_is_told_the_disk_in_words_it_reads_back() {
    let scratch = Scratch::new();
    let context = pc_with_a_gpt_disk(&scratch);
    let made = made(&context, &Drive::partitions(DISK, vec![ESP.into(), LINUX.into()])).unwrap();
    let said = serde_json::to_string(&made).unwrap();
    assert_eq!(serde_json::from_str::<Made>(&said).unwrap(), made);
}

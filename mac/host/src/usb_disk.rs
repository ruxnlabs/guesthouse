// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unmounted-disk raw-block bridge for external USB mass storage drives that macOS
//! `IOUSBMassStorageInterfaceNub` will not release to user-space IOKit passthrough.
//!
//! Safety invariants:
//! - Only external, physical, whole-disk USB BSD nodes (`/dev/diskN`) are accepted.
//! - Internal disks, Apple Fabric disks, symlinks, and partition slices are always refused.
//! - Any disk with mounted partitions is refused until unmounted (`diskutil unmountDisk`) so host
//!   macOS and the guest never access the same filesystem concurrently.

use std::path::Path;

use serde::Serialize;

use crate::extra_disks::{self, DiskController, ExtraDisk, MAX_EXTRA_DISKS};
use crate::snapshots::refuse_unless_stopped;
use crate::store;

/// Metadata about one external physical USB block disk discovered via `diskutil`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbBlockDisk {
    pub bsd_name: String,
    pub device_node: String,
    pub media_name: String,
    pub bus_protocol: String,
    pub size_bytes: u64,
    pub internal: bool,
    pub whole_disk: bool,
    pub removable: bool,
    pub mounted_partitions: Vec<String>,
}

/// Normalizes `disk4` or `/dev/disk4` into `(bsd_name, device_node)`, rejecting slices and paths.
pub fn normalize_whole_disk_node(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    let bsd = trimmed.strip_prefix("/dev/").unwrap_or(trimmed);
    let Some(num) = bsd.strip_prefix("disk") else {
        return Err(format!("Expected a whole disk name like disk4 or /dev/disk4, got `{raw}`."));
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Expected a whole disk without partition slice (e.g. disk4), got `{raw}`."));
    }
    Ok((bsd.to_owned(), format!("/dev/{bsd}")))
}

/// Validates that `disk` is a safe, unmounted external USB whole disk ready for raw-block bridging.
pub fn validate_unmounted_usb_disk(disk: &UsbBlockDisk) -> Result<(), String> {
    let (_, expected_node) = normalize_whole_disk_node(&disk.bsd_name)?;
    if disk.device_node != expected_node {
        return Err(format!("Disk node `{}` does not match `{expected_node}`.", disk.device_node));
    }
    if disk.internal {
        return Err(format!("Refusing internal disk {} ({}).", disk.device_node, disk.media_name));
    }
    if !disk.whole_disk {
        return Err(format!("Refusing non-whole disk {}.", disk.device_node));
    }
    let proto = disk.bus_protocol.to_ascii_lowercase();
    if !proto.contains("usb") {
        return Err(format!(
            "Refusing {} (bus protocol `{}`): raw-block USB bridge only allows USB drives.",
            disk.device_node, disk.bus_protocol
        ));
    }
    if !disk.mounted_partitions.is_empty() {
        return Err(format!(
            "{} still has mounted partition(s) ({}). Unmount it first (diskutil unmountDisk {}) or pass --unmount.",
            disk.device_node,
            disk.mounted_partitions.join(", "),
            disk.bsd_name
        ));
    }
    Ok(())
}

/// Extracts string value for `<key>name</key>\s*<string>val</string>` in a flat Apple XML plist.
fn plist_string(xml: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let rest = xml.split_once(&needle)?.1.trim_start();
    let after = rest.strip_prefix("<string>")?;
    let val = after.split_once("</string>")?.0;
    Some(val.trim().to_owned())
}

/// Extracts integer value for `<key>name</key>\s*<integer>N</integer>` in an Apple XML plist.
fn plist_u64(xml: &str, key: &str) -> Option<u64> {
    let needle = format!("<key>{key}</key>");
    let rest = xml.split_once(&needle)?.1.trim_start();
    let after = rest.strip_prefix("<integer>")?;
    after.split_once("</integer>")?.0.trim().parse().ok()
}

/// Extracts boolean value for `<key>name</key>\s*<true/>|<false/>` in an Apple XML plist.
fn plist_bool(xml: &str, key: &str) -> Option<bool> {
    let needle = format!("<key>{key}</key>");
    let rest = xml.split_once(&needle)?.1.trim_start();
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

/// Parses `<key>WholeDisks</key><array><string>diskN</string>...</array>` from `diskutil list -plist`.
pub fn parse_diskutil_list_plist(xml: &str) -> Vec<String> {
    let Some((_, rest)) = xml.split_once("<key>WholeDisks</key>") else {
        return Vec::new();
    };
    let rest = rest.trim_start();
    let Some(after_open) = rest.strip_prefix("<array>") else {
        return Vec::new();
    };
    let Some((array_body, _)) = after_open.split_once("</array>") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cur = array_body;
    while let Some((_, after)) = cur.split_once("<string>") {
        let Some((name, tail)) = after.split_once("</string>") else { break };
        let name = name.trim();
        if normalize_whole_disk_node(name).is_ok() {
            out.push(name.to_owned());
        }
        cur = tail;
    }
    out
}

/// Extracts any non-empty `<key>MountPoint</key><string>...</string>` entries for `bsd_name` slices.
pub fn parse_mounted_partitions_from_list(xml: &str, whole_bsd: &str) -> Vec<String> {
    let prefix = format!("{whole_bsd}s");
    let mut mounted = Vec::new();
    let mut cur = xml;
    while let Some((_, after)) = cur.split_once("<key>DeviceIdentifier</key>") {
        let after = after.trim_start();
        let Some(id_rest) = after.strip_prefix("<string>") else {
            cur = after;
            continue;
        };
        let Some((dev_id, tail)) = id_rest.split_once("</string>") else { break };
        let dev_id = dev_id.trim();
        // Inspect up to the end of this dict entry.
        let dict_end = tail.find("</dict>").unwrap_or(tail.len());
        let chunk = &tail[..dict_end];
        if (dev_id == whole_bsd || dev_id.starts_with(&prefix))
            && let Some(mp) = plist_string(chunk, "MountPoint")
            && !mp.is_empty()
        {
            mounted.push(format!("{dev_id}:{mp}"));
        }
        cur = &tail[dict_end..];
    }
    mounted
}

/// Parses `diskutil info -plist /dev/diskN` into a [`UsbBlockDisk`].
pub fn parse_diskutil_info_plist(xml: &str, mounted_partitions: Vec<String>) -> Result<UsbBlockDisk, String> {
    let bsd_name = plist_string(xml, "DeviceIdentifier")
        .ok_or_else(|| "diskutil info output missing DeviceIdentifier.".to_owned())?;
    let device_node = plist_string(xml, "DeviceNode").unwrap_or_else(|| format!("/dev/{bsd_name}"));
    let media_name = plist_string(xml, "MediaName")
        .or_else(|| plist_string(xml, "IORegistryEntryName"))
        .unwrap_or_else(|| bsd_name.clone());
    let bus_protocol = plist_string(xml, "BusProtocol").unwrap_or_default();
    let size_bytes = plist_u64(xml, "TotalSize").or_else(|| plist_u64(xml, "Size")).unwrap_or(0);
    let internal = plist_bool(xml, "Internal").unwrap_or(true);
    let whole_disk = plist_bool(xml, "WholeDisk").unwrap_or(false);
    let removable = plist_bool(xml, "RemovableMediaOrExternalDevice")
        .or_else(|| plist_bool(xml, "Removable"))
        .unwrap_or(false);

    let mut mounted = mounted_partitions;
    if let Some(mp) = plist_string(xml, "MountPoint")
        && !mp.is_empty()
        && !mounted.iter().any(|m| m.ends_with(&format!(":{mp}")))
    {
        mounted.push(format!("{bsd_name}:{mp}"));
    }

    Ok(UsbBlockDisk {
        bsd_name,
        device_node,
        media_name,
        bus_protocol,
        size_bytes,
        internal,
        whole_disk,
        removable,
        mounted_partitions: mounted,
    })
}

fn run_diskutil(args: &[&str]) -> Result<String, String> {
    let out = crate::environment::Child::Tool
        .command("/usr/sbin/diskutil")
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run diskutil: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if err.is_empty() {
            format!("diskutil {} exited with {}", args.join(" "), out.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Lists external physical USB block disks on this Mac via `diskutil`.
pub fn list_usb_block_disks() -> Result<Vec<UsbBlockDisk>, String> {
    let list_xml = run_diskutil(&["list", "-plist", "external", "physical"])?;
    let mut disks = Vec::new();
    for bsd in parse_diskutil_list_plist(&list_xml) {
        let Ok(info_xml) = run_diskutil(&["info", "-plist", &format!("/dev/{bsd}")]) else {
            continue;
        };
        let mounted = parse_mounted_partitions_from_list(&list_xml, &bsd);
        if let Ok(disk) = parse_diskutil_info_plist(&info_xml, mounted)
            && !disk.internal
            && disk.whole_disk
            && disk.bus_protocol.to_ascii_lowercase().contains("usb")
        {
            disks.push(disk);
        }
    }
    Ok(disks)
}

/// Inspects a single whole disk via `diskutil` (both info and mounted slices).
pub fn inspect_usb_disk(raw_disk: &str) -> Result<UsbBlockDisk, String> {
    let (bsd, node) = normalize_whole_disk_node(raw_disk)?;
    let info_xml = run_diskutil(&["info", "-plist", &node])?;
    let list_xml = run_diskutil(&["list", "-plist", &node]).unwrap_or_default();
    let mounted = parse_mounted_partitions_from_list(&list_xml, &bsd);
    parse_diskutil_info_plist(&info_xml, mounted)
}

/// Unmounts all partitions on an external USB whole disk (`diskutil unmountDisk`).
pub fn unmount_usb_disk(raw_disk: &str) -> Result<(), String> {
    let disk = inspect_usb_disk(raw_disk)?;
    if disk.internal || !disk.whole_disk || !disk.bus_protocol.to_ascii_lowercase().contains("usb") {
        return Err(format!("Refusing to unmount non-USB or internal disk {}.", disk.device_node));
    }
    let _ = run_diskutil(&["unmountDisk", &disk.bsd_name])?;
    Ok(())
}

/// Attaches a validated, unmounted external USB whole disk (`/dev/diskN`) as a raw-block extra
/// disk on stopped machine `id`.
pub fn attach_validated_usb_disk(
    machines: &Path,
    id: &str,
    disk: &UsbBlockDisk,
    read_only: bool,
) -> Result<ExtraDisk, String> {
    validate_unmounted_usb_disk(disk)?;
    let machine = store::find(machines, id)?;
    refuse_unless_stopped(machines, &machine)?;
    if machine.extra_disks.len() >= MAX_EXTRA_DISKS {
        return Err(format!("{} already has {MAX_EXTRA_DISKS} extra disks.", machine.name));
    }
    if machine.extra_disks.iter().any(|d| d.path == disk.device_node) {
        return Err(format!("{} is already attached to {}.", disk.device_node, machine.name));
    }
    let label = format!("USB: {}", disk.media_name);
    let entry = ExtraDisk {
        path: disk.device_node.clone(),
        label: Some(label),
        read_only,
        controller: DiskController::Nvme,
    };
    extra_disks::push_extra_entry(machines, id, &entry)?;
    Ok(entry)
}

/// Live entry point: optionally unmounts `raw_disk`, verifies safety, and attaches it to `id`.
pub fn attach_usb_disk(
    machines: &Path,
    id: &str,
    raw_disk: &str,
    unmount_first: bool,
    read_only: bool,
) -> Result<ExtraDisk, String> {
    if unmount_first {
        unmount_usb_disk(raw_disk)?;
    }
    let disk = inspect_usb_disk(raw_disk)?;
    attach_validated_usb_disk(machines, id, &disk, read_only)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gh-usb-disk-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("vm")).unwrap();
        fs::write(
            dir.join("vm/machine.json"),
            r#"{"name":"Linux","kind":"linux","cores":2,"memory_mb":1024,"disk":"disk.img"}"#,
        )
        .unwrap();
        Scratch(dir)
    }

    #[test]
    fn normalizes_whole_disk_nodes_and_rejects_slices_or_traversal() {
        assert_eq!(normalize_whole_disk_node("disk4").unwrap(), ("disk4".into(), "/dev/disk4".into()));
        assert_eq!(
            normalize_whole_disk_node("/dev/disk12").unwrap(),
            ("disk12".into(), "/dev/disk12".into())
        );
        assert!(normalize_whole_disk_node("disk4s1").is_err());
        assert!(normalize_whole_disk_node("/dev/rdisk4").is_err());
        assert!(normalize_whole_disk_node("../disk4").is_err());
    }

    #[test]
    fn parses_diskutil_plists_and_enforces_unmounted_external_usb_safety() {
        let list_xml = r#"
        <plist><dict>
            <key>WholeDisks</key>
            <array><string>disk6</string><string>disk7</string></array>
            <key>AllDisksAndPartitions</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key><string>disk6s1</string>
                    <key>MountPoint</key><string>/Volumes/FLASH</string>
                </dict>
                <dict>
                    <key>DeviceIdentifier</key><string>disk7s1</string>
                </dict>
            </array>
        </dict></plist>"#;
        assert_eq!(parse_diskutil_list_plist(list_xml), vec!["disk6", "disk7"]);
        assert_eq!(parse_mounted_partitions_from_list(list_xml, "disk6"), vec!["disk6s1:/Volumes/FLASH"]);
        assert!(parse_mounted_partitions_from_list(list_xml, "disk7").is_empty());

        let info_xml = |id: &str, internal: &str, proto: &str| {
            format!(
                r#"<plist><dict>
                    <key>DeviceIdentifier</key><string>{id}</string>
                    <key>DeviceNode</key><string>/dev/{id}</string>
                    <key>MediaName</key><string>SanDisk Extreme</string>
                    <key>BusProtocol</key><string>{proto}</string>
                    <key>TotalSize</key><integer>64000000000</integer>
                    <key>Internal</key><{internal}/>
                    <key>WholeDisk</key><true/>
                    <key>RemovableMediaOrExternalDevice</key><true/>
                </dict></plist>"#
            )
        };

        let internal_disk =
            parse_diskutil_info_plist(&info_xml("disk0", "true", "Apple Fabric"), vec![]).unwrap();
        assert!(validate_unmounted_usb_disk(&internal_disk).unwrap_err().contains("internal"));

        let tb_disk = parse_diskutil_info_plist(&info_xml("disk4", "false", "PCI-Express"), vec![]).unwrap();
        assert!(validate_unmounted_usb_disk(&tb_disk).unwrap_err().contains("USB"));

        let mounted_usb = parse_diskutil_info_plist(
            &info_xml("disk6", "false", "USB"),
            parse_mounted_partitions_from_list(list_xml, "disk6"),
        )
        .unwrap();
        assert!(validate_unmounted_usb_disk(&mounted_usb).unwrap_err().contains("mounted"));

        let clean_usb = parse_diskutil_info_plist(&info_xml("disk7", "false", "USB"), vec![]).unwrap();
        validate_unmounted_usb_disk(&clean_usb).unwrap();

        let dir = scratch();
        let attached = attach_validated_usb_disk(&dir.0, "vm", &clean_usb, true).unwrap();
        assert_eq!(attached.path, "/dev/disk7");
        assert!(attached.read_only);
        assert_eq!(attached.label.as_deref(), Some("USB: SanDisk Extreme"));
        // Duplicate attach is refused.
        assert!(attach_validated_usb_disk(&dir.0, "vm", &clean_usb, true).is_err());
    }
}

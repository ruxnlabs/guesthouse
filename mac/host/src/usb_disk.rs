// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unmounted-disk raw-block bridge for external USB mass storage drives that macOS
//! `IOUSBMassStorageInterfaceNub` will not release to user-space IOKit passthrough.
//!
//! Safety invariants:
//! - Only external, physical, whole-disk USB BSD nodes (`/dev/diskN`) are accepted.
//! - Internal disks, Apple Fabric/PCIe disks, symlinks, and partition slices are always refused.
//! - Live attach verifies `symlink_metadata` is a real block device (`is_block_device()`, non-symlink).
//! - Any disk with mounted direct partitions OR mounted synthesized APFS container volumes
//!   (`APFSPhysicalStores` -> `APFSVolumes` / `MountedSnapshots`) is refused until unmounted
//!   (`diskutil unmountDisk`) so host macOS and the guest never access the same filesystem concurrently.

use std::fs;
use std::os::unix::fs::FileTypeExt;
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

/// Minimal XML plist value tree sufficient for `diskutil list -plist` and `diskutil info -plist`.
#[derive(Debug, Clone)]
enum PlistVal {
    Str(String),
    Int(u64),
    Bool(bool),
    Array(Vec<PlistVal>),
    Dict(Vec<(String, PlistVal)>),
    Other,
}

impl PlistVal {
    fn get(&self, key: &str) -> Option<&PlistVal> {
        let PlistVal::Dict(entries) = self else { return None };
        entries.iter().find_map(|(k, v)| (k == key).then_some(v))
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            PlistVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            PlistVal::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            PlistVal::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[PlistVal]> {
        match self {
            PlistVal::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

fn parse_plist_root(xml: &str) -> Option<PlistVal> {
    let start = xml.find("<dict>")?;
    let (val, _) = parse_plist_val(&xml[start..])?;
    Some(val)
}

fn skip_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(after) = s.strip_prefix("<!--") {
            let Some((_, rest)) = after.split_once("-->") else { return "" };
            s = rest;
            continue;
        }
        return s;
    }
}

fn parse_plist_val(raw: &str) -> Option<(PlistVal, &str)> {
    let s = skip_ws_and_comments(raw);
    if let Some(rest) = s.strip_prefix("<true/>") {
        return Some((PlistVal::Bool(true), rest));
    }
    if let Some(rest) = s.strip_prefix("<false/>") {
        return Some((PlistVal::Bool(false), rest));
    }
    if let Some(rest) = s.strip_prefix("<string/>") {
        return Some((PlistVal::Str(String::new()), rest));
    }
    if let Some(rest) = s.strip_prefix("<string>") {
        let (body, tail) = rest.split_once("</string>")?;
        return Some((PlistVal::Str(body.trim().to_owned()), tail));
    }
    if let Some(rest) = s.strip_prefix("<integer>") {
        let (body, tail) = rest.split_once("</integer>")?;
        let n = body.trim().parse::<u64>().unwrap_or(0);
        return Some((PlistVal::Int(n), tail));
    }
    if let Some(rest) = s.strip_prefix("<array/>") {
        return Some((PlistVal::Array(Vec::new()), rest));
    }
    if let Some(mut cur) = s.strip_prefix("<array>") {
        let mut items = Vec::new();
        loop {
            cur = skip_ws_and_comments(cur);
            if let Some(tail) = cur.strip_prefix("</array>") {
                return Some((PlistVal::Array(items), tail));
            }
            let (item, next) = parse_plist_val(cur)?;
            items.push(item);
            cur = next;
        }
    }
    if let Some(rest) = s.strip_prefix("<dict/>") {
        return Some((PlistVal::Dict(Vec::new()), rest));
    }
    if let Some(mut cur) = s.strip_prefix("<dict>") {
        let mut entries = Vec::new();
        loop {
            cur = skip_ws_and_comments(cur);
            if let Some(tail) = cur.strip_prefix("</dict>") {
                return Some((PlistVal::Dict(entries), tail));
            }
            let key_rest = cur.strip_prefix("<key>")?;
            let (key, after_key) = key_rest.split_once("</key>")?;
            let (val, next) = parse_plist_val(after_key)?;
            entries.push((key.trim().to_owned(), val));
            cur = next;
        }
    }
    // Skip unknown leaf tag (`<real>`, `<date>`, `<data>`, etc.).
    let after_lt = s.strip_prefix('<')?;
    let (tag, after_gt) = after_lt.split_once('>')?;
    if tag.ends_with('/') {
        return Some((PlistVal::Other, after_gt));
    }
    let tag_name = tag.split_whitespace().next()?;
    let close = format!("</{tag_name}>");
    let (_, tail) = after_gt.split_once(&close)?;
    Some((PlistVal::Other, tail))
}

fn belongs_to_disk(dev_id: &str, whole_bsd: &str) -> bool {
    if dev_id == whole_bsd {
        return true;
    }
    dev_id
        .strip_prefix(whole_bsd)
        .and_then(|rest| rest.strip_prefix('s'))
        .is_some_and(|slice| !slice.is_empty() && slice.bytes().all(|b| b.is_ascii_digit() || b == b's'))
}

/// Parses `<key>WholeDisks</key><array><string>diskN</string>...</array>` from `diskutil list -plist`.
pub fn parse_diskutil_list_plist(xml: &str) -> Vec<String> {
    let Some(root) = parse_plist_root(xml) else {
        return Vec::new();
    };
    let Some(whole) = root.get("WholeDisks").and_then(PlistVal::as_array) else {
        return Vec::new();
    };
    whole
        .iter()
        .filter_map(PlistVal::as_str)
        .filter(|name| normalize_whole_disk_node(name).is_ok())
        .map(str::to_owned)
        .collect()
}

/// Inspects a full `diskutil list -plist` XML document for `whole_bsd`, collecting:
/// - Any direct `MountPoint` on `whole_bsd` or its `Partitions` (`diskNs*`),
/// - Any mounted `APFSVolumes` (or `MountedSnapshots`) on synthesized APFS containers whose
///   `APFSPhysicalStores` reference `whole_bsd` or `diskNs*`,
/// - A fail-closed sentinel entry if an `Apple_APFS` / `CoreStorage` partition exists on `whole_bsd`
///   but its synthesized container could not be verified in the plist.
pub fn parse_mounted_partitions_from_list(xml: &str, whole_bsd: &str) -> Vec<String> {
    let Some(root) = parse_plist_root(xml) else {
        return Vec::new();
    };
    let Some(all) = root.get("AllDisksAndPartitions").and_then(PlistVal::as_array) else {
        return Vec::new();
    };

    let mut mounted = Vec::new();
    let mut apfs_stores: Vec<String> = Vec::new();

    for entry in all {
        let dev_id = entry.get("DeviceIdentifier").and_then(PlistVal::as_str).unwrap_or("");
        if belongs_to_disk(dev_id, whole_bsd) {
            if let Some(mp) = entry.get("MountPoint").and_then(PlistVal::as_str).filter(|s| !s.is_empty()) {
                mounted.push(format!("{dev_id}:{mp}"));
            }
            if let Some(parts) = entry.get("Partitions").and_then(PlistVal::as_array) {
                for p in parts {
                    let pid = p.get("DeviceIdentifier").and_then(PlistVal::as_str).unwrap_or("");
                    if let Some(mp) = p.get("MountPoint").and_then(PlistVal::as_str).filter(|s| !s.is_empty())
                    {
                        mounted.push(format!("{pid}:{mp}"));
                    }
                    let content = p.get("Content").and_then(PlistVal::as_str).unwrap_or("");
                    if content.to_ascii_lowercase().contains("apfs")
                        || content.to_ascii_lowercase().contains("corestorage")
                    {
                        apfs_stores.push(pid.to_owned());
                    }
                }
            }
        }
    }

    // Trace synthesized APFS containers referencing any physical store on `whole_bsd`.
    let mut verified_stores: Vec<String> = Vec::new();
    for entry in all {
        let Some(stores) = entry.get("APFSPhysicalStores").and_then(PlistVal::as_array) else {
            continue;
        };
        let matching_stores: Vec<String> = stores
            .iter()
            .filter_map(|s| s.get("DeviceIdentifier").and_then(PlistVal::as_str))
            .filter(|id| belongs_to_disk(id, whole_bsd))
            .map(str::to_owned)
            .collect();
        if matching_stores.is_empty() {
            continue;
        }
        verified_stores.extend(matching_stores);

        if let Some(vols) = entry.get("APFSVolumes").and_then(PlistVal::as_array) {
            for v in vols {
                let vid = v.get("DeviceIdentifier").and_then(PlistVal::as_str).unwrap_or("apfs");
                if let Some(mp) = v.get("MountPoint").and_then(PlistVal::as_str).filter(|s| !s.is_empty()) {
                    mounted.push(format!("{vid}:{mp}"));
                }
                if let Some(snaps) = v.get("MountedSnapshots").and_then(PlistVal::as_array)
                    && !snaps.is_empty()
                {
                    mounted.push(format!("{vid}:snapshot"));
                }
            }
        }
    }

    // Fail closed if an APFS/CoreStorage partition exists on this disk without a synthesized
    // container record in the plist (for example if only a partial `diskutil list` was parsed).
    for store_id in apfs_stores {
        if !verified_stores.iter().any(|s| s == &store_id) {
            mounted.push(format!("{store_id}:unverified-apfs-container"));
        }
    }

    mounted
}

/// Parses `diskutil info -plist /dev/diskN` into a [`UsbBlockDisk`].
pub fn parse_diskutil_info_plist(xml: &str, mounted_partitions: Vec<String>) -> Result<UsbBlockDisk, String> {
    let root = parse_plist_root(xml)
        .ok_or_else(|| "diskutil info output is not a valid plist dictionary.".to_owned())?;
    let bsd_name = root
        .get("DeviceIdentifier")
        .and_then(PlistVal::as_str)
        .ok_or_else(|| "diskutil info output missing DeviceIdentifier.".to_owned())?
        .to_owned();
    let device_node = root
        .get("DeviceNode")
        .and_then(PlistVal::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("/dev/{bsd_name}"));
    let media_name = root
        .get("MediaName")
        .and_then(PlistVal::as_str)
        .or_else(|| root.get("IORegistryEntryName").and_then(PlistVal::as_str))
        .unwrap_or(&bsd_name)
        .to_owned();
    let bus_protocol = root.get("BusProtocol").and_then(PlistVal::as_str).unwrap_or_default().to_owned();
    let size_bytes = root
        .get("TotalSize")
        .and_then(PlistVal::as_u64)
        .or_else(|| root.get("Size").and_then(PlistVal::as_u64))
        .unwrap_or(0);
    let internal = root.get("Internal").and_then(PlistVal::as_bool).unwrap_or(true);
    let whole_disk = root.get("WholeDisk").and_then(PlistVal::as_bool).unwrap_or(false);
    let removable = root
        .get("RemovableMediaOrExternalDevice")
        .and_then(PlistVal::as_bool)
        .or_else(|| root.get("Removable").and_then(PlistVal::as_bool))
        .unwrap_or(false);

    let mut mounted = mounted_partitions;
    if let Some(mp) = root.get("MountPoint").and_then(PlistVal::as_str).filter(|s| !s.is_empty())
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
/// Queries the full `diskutil list -plist` so synthesized APFS containers are always traced.
pub fn list_usb_block_disks() -> Result<Vec<UsbBlockDisk>, String> {
    let ext_xml = run_diskutil(&["list", "-plist", "external", "physical"])?;
    let full_xml = run_diskutil(&["list", "-plist"])?;
    let mut disks = Vec::new();
    for bsd in parse_diskutil_list_plist(&ext_xml) {
        let Ok(info_xml) = run_diskutil(&["info", "-plist", &format!("/dev/{bsd}")]) else {
            continue;
        };
        let mounted = parse_mounted_partitions_from_list(&full_xml, &bsd);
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

/// Inspects a single whole disk via `diskutil` (info + full system list to trace APFS containers).
pub fn inspect_usb_disk(raw_disk: &str) -> Result<UsbBlockDisk, String> {
    let (bsd, node) = normalize_whole_disk_node(raw_disk)?;
    let info_xml = run_diskutil(&["info", "-plist", &node])?;
    let full_xml = run_diskutil(&["list", "-plist"])?;
    let mounted = parse_mounted_partitions_from_list(&full_xml, &bsd);
    parse_diskutil_info_plist(&info_xml, mounted)
}

/// Unmounts all partitions (including synthesized APFS volumes) on an external USB whole disk.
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

/// Live entry point: optionally unmounts `raw_disk`, verifies block-device identity & safety,
/// and attaches it to stopped machine `id`.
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
    let meta = fs::symlink_metadata(&disk.device_node)
        .map_err(|e| format!("Cannot inspect {}: {e}", disk.device_node))?;
    if !meta.file_type().is_block_device() {
        return Err(format!("Refusing {}: not a block device (symlinks are not allowed).", disk.device_node));
    }
    attach_validated_usb_disk(machines, id, &disk, read_only)
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn traces_synthesized_apfs_containers_and_fails_closed_when_mounted_or_unverified() {
        let mounted_apfs_plist = r#"
        <plist><dict>
            <key>WholeDisks</key>
            <array><string>disk4</string><string>disk5</string></array>
            <key>AllDisksAndPartitions</key>
            <array>
                <dict>
                    <key>Content</key><string>GUID_partition_scheme</string>
                    <key>DeviceIdentifier</key><string>disk4</string>
                    <key>Partitions</key>
                    <array>
                        <dict>
                            <key>Content</key><string>Apple_APFS</string>
                            <key>DeviceIdentifier</key><string>disk4s2</string>
                        </dict>
                    </array>
                </dict>
                <dict>
                    <key>DeviceIdentifier</key><string>disk5</string>
                    <key>APFSPhysicalStores</key>
                    <array>
                        <dict><key>DeviceIdentifier</key><string>disk4s2</string></dict>
                    </array>
                    <key>APFSVolumes</key>
                    <array>
                        <dict>
                            <key>DeviceIdentifier</key><string>disk5s1</string>
                            <key>MountPoint</key><string>/Volumes/USB_SSD</string>
                            <key>MountedSnapshots</key><array/>
                        </dict>
                    </array>
                </dict>
            </array>
        </dict></plist>"#;

        let mounted = parse_mounted_partitions_from_list(mounted_apfs_plist, "disk4");
        assert_eq!(mounted, vec!["disk5s1:/Volumes/USB_SSD"]);

        // Same APFS container once all volumes are unmounted -> allowed.
        let unmounted_apfs_plist =
            mounted_apfs_plist.replace("<key>MountPoint</key><string>/Volumes/USB_SSD</string>", "");
        assert!(parse_mounted_partitions_from_list(&unmounted_apfs_plist, "disk4").is_empty());

        // Partial plist missing the synthesized APFS container -> fail closed!
        let partial_apfs_plist = r#"
        <plist><dict>
            <key>AllDisksAndPartitions</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key><string>disk4</string>
                    <key>Partitions</key>
                    <array>
                        <dict>
                            <key>Content</key><string>Apple_APFS</string>
                            <key>DeviceIdentifier</key><string>disk4s2</string>
                        </dict>
                    </array>
                </dict>
            </array>
        </dict></plist>"#;
        let unverified = parse_mounted_partitions_from_list(partial_apfs_plist, "disk4");
        assert_eq!(unverified, vec!["disk4s2:unverified-apfs-container"]);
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
                    <key>DeviceIdentifier</key><string>disk6</string>
                    <key>Partitions</key>
                    <array>
                        <dict>
                            <key>DeviceIdentifier</key><string>disk6s1</string>
                            <key>MountPoint</key><string>/Volumes/FLASH</string>
                        </dict>
                    </array>
                </dict>
                <dict>
                    <key>DeviceIdentifier</key><string>disk7</string>
                    <key>Partitions</key>
                    <array>
                        <dict>
                            <key>DeviceIdentifier</key><string>disk7s1</string>
                        </dict>
                    </array>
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
        assert!(attach_validated_usb_disk(&dir.0, "vm", &clean_usb, true).is_err());
    }
}

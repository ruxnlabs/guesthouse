// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Per-machine USB auto-connect rules stored in `machine.json` (`usb_rules`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use serde::{Deserialize, Serialize};

use crate::store::{self, MACHINE_FILE};
use crate::usb::{self, UsbDevice};

/// Maximum number of saved USB auto-connect rules per machine.
pub const MAX_USB_RULES: usize = 32;

/// One persisted USB auto-connect rule for a machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbAutoRule {
    pub vendor_id: u16,
    pub product_id: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default = "default_auto_connect")]
    pub auto_connect: bool,
}

fn default_auto_connect() -> bool {
    true
}

impl UsbAutoRule {
    /// Returns whether `dev` matches this rule's VID, PID, and optional serial number.
    pub fn matches(&self, dev: &UsbDevice) -> bool {
        if self.vendor_id != dev.vendor_id || self.product_id != dev.product_id {
            return false;
        }
        match self.serial.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(want) => dev.serial.as_deref().map(str::trim) == Some(want),
            None => true,
        }
    }

    /// Identity key used to deduplicate and remove rules.
    fn identity(&self) -> (u16, u16, Option<&str>) {
        (self.vendor_id, self.product_id, self.serial.as_deref().map(str::trim).filter(|s| !s.is_empty()))
    }
}

/// Parses a `VID:PID` pair in hex (with or without `0x` prefix).
pub fn parse_vid_pid(raw: &str) -> Result<(u16, u16), String> {
    let (vid_s, pid_s) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| format!("Expected VID:PID in hex (e.g. 046d:c52b), got `{raw}`."))?;
    let parse_hex = |s: &str, label: &str| {
        let hex = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X")).unwrap_or(s.trim());
        u16::from_str_radix(hex, 16)
            .map_err(|_| format!("Invalid USB {label} hex value `{s}` (expected 4-digit hex)."))
    };
    let vid = parse_hex(vid_s, "vendor ID")?;
    let pid = parse_hex(pid_s, "product ID")?;
    if vid == 0 && pid == 0 {
        return Err("USB vendor and product IDs must not both be zero.".to_owned());
    }
    Ok((vid, pid))
}

/// Returns all `devices` that match at least one enabled rule and are not already attached.
pub fn matching_devices<'a>(rules: &[UsbAutoRule], devices: &'a [UsbDevice]) -> Vec<&'a UsbDevice> {
    devices
        .iter()
        .filter(|dev| !dev.attached && rules.iter().any(|r| r.auto_connect && r.matches(dev)))
        .collect()
}

/// Like [`matching_devices`], excluding any device ID already handled on this startup (for example,
/// a device restored by `usb::kept` after a guest restart).
pub(crate) fn matching_devices_excluding<'a>(
    rules: &[UsbAutoRule],
    devices: &'a [UsbDevice],
    skip: &HashSet<String>,
) -> Vec<&'a UsbDevice> {
    matching_devices(rules, devices).into_iter().filter(|dev| !skip.contains(&dev.id)).collect()
}

/// Whether machine `id` has at least one enabled USB auto-connect rule.
pub(crate) fn has_auto_connect_rules(machines: &Path, id: &str) -> bool {
    list_rules(machines, id).map(|rules| rules.iter().any(|r| r.auto_connect)).unwrap_or(false)
}

/// Reads saved USB auto-connect rules from `<machine>/machine.json`.
pub fn list_rules(machines: &Path, id: &str) -> Result<Vec<UsbAutoRule>, String> {
    let machine = store::find(machines, id)?;
    let path = Path::new(&machine.folder).join(MACHINE_FILE);
    let text = fs::read_to_string(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let root: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Invalid {}: {e}", path.display()))?;
    let Some(raw) = root.get("usb_rules") else {
        return Ok(Vec::new());
    };
    serde_json::from_value(raw.clone()).map_err(|e| format!("Invalid usb_rules in {MACHINE_FILE}: {e}"))
}

/// Adds or updates a USB auto-connect rule in `<machine>/machine.json`.
pub fn add_rule(machines: &Path, id: &str, mut rule: UsbAutoRule) -> Result<UsbAutoRule, String> {
    store::find(machines, id)?;
    rule.serial = rule.serial.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    rule.label = rule.label.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    if rule.vendor_id == 0 && rule.product_id == 0 {
        return Err("USB vendor and product IDs must not both be zero.".to_owned());
    }
    store::update_settings_json(machines, id, |settings| {
        let mut rules: Vec<UsbAutoRule> = match settings.get("usb_rules") {
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        if let Some(existing) = rules.iter_mut().find(|r| r.identity() == rule.identity()) {
            *existing = rule.clone();
        } else {
            if rules.len() >= MAX_USB_RULES {
                return Err(format!("A machine can have at most {MAX_USB_RULES} USB rules."));
            }
            rules.push(rule.clone());
        }
        settings["usb_rules"] = serde_json::to_value(&rules).map_err(|e| e.to_string())?;
        Ok(())
    })?;
    Ok(rule)
}

/// Removes a USB auto-connect rule matching `vendor_id`, `product_id`, and optional `serial`.
pub fn remove_rule(
    machines: &Path,
    id: &str,
    vendor_id: u16,
    product_id: u16,
    serial: Option<&str>,
) -> Result<(), String> {
    store::find(machines, id)?;
    let want_serial = serial.map(str::trim).filter(|s| !s.is_empty());
    store::update_settings_json(machines, id, |settings| {
        let mut rules: Vec<UsbAutoRule> = match settings.get("usb_rules") {
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        let before = rules.len();
        rules.retain(|r| r.identity() != (vendor_id, product_id, want_serial));
        if rules.len() == before {
            return Err(format!("No USB rule matching {vendor_id:04x}:{product_id:04x}."));
        }
        if rules.is_empty() {
            if let Some(obj) = settings.as_object_mut() {
                obj.remove("usb_rules");
            }
        } else {
            settings["usb_rules"] = serde_json::to_value(&rules).map_err(|e| e.to_string())?;
        }
        Ok(())
    })
}

/// Evaluates saved auto-connect rules for a running machine and attaches matching host devices.
/// Returns the IDs of devices successfully attached.
pub fn apply_auto_connect(machines: &Path, id: &str) -> Vec<String> {
    apply_auto_connect_with(machines, id, &HashSet::new(), || true)
}

/// Evaluates saved auto-connect rules for a running machine, skipping any device IDs in `skip` and
/// stopping if `goes_on` becomes false. Returns the IDs of devices successfully attached.
pub(crate) fn apply_auto_connect_with(
    machines: &Path,
    id: &str,
    skip: &HashSet<String>,
    goes_on: impl Fn() -> bool,
) -> Vec<String> {
    let Ok(rules) = list_rules(machines, id) else {
        return Vec::new();
    };
    if !rules.iter().any(|r| r.auto_connect) {
        return Vec::new();
    }
    let Ok(devices) = usb::list_for_machine(machines, id) else {
        return Vec::new();
    };
    let mut attached = Vec::new();
    for dev in matching_devices_excluding(&rules, &devices, skip) {
        if !goes_on() {
            break;
        }
        match usb::attach(machines, id, dev.vendor_id, dev.product_id, &dev.id) {
            Ok(()) => attached.push(dev.id.clone()),
            Err(e) => eprintln!("guesthouse-agent: {id}: USB auto-connect skipped for {}: {e}", dev.id),
        }
    }
    attached
}

/// Runs [`apply_auto_connect`] on a detached thread only if the machine has enabled rules.
pub fn spawn_auto_connect(machines: PathBuf, id: String) {
    if !has_auto_connect_rules(&machines, &id) {
        return;
    }
    let _ = thread::Builder::new().name(format!("usb-autoconnect-{id}")).spawn(move || {
        let _ = apply_auto_connect(&machines, &id);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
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
            "gh-usb-rules-{}-{}",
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

    fn dev(vid: u16, pid: u16, serial: Option<&str>, attached: bool) -> UsbDevice {
        UsbDevice {
            id: format!("usb-{vid:04x}-{pid:04x}-0x1"),
            vendor_id: vid,
            product_id: pid,
            vendor_hex: format!("{vid:04x}"),
            product_hex: format!("{pid:04x}"),
            name: "Test Device".into(),
            manufacturer: None,
            serial: serial.map(str::to_owned),
            location_id: "0x1".into(),
            roles: Vec::new(),
            attached,
        }
    }

    #[test]
    fn parses_vid_pid_and_matches_serial_and_attached_state() {
        assert_eq!(parse_vid_pid("046d:c52b").unwrap(), (0x046d, 0xc52b));
        assert_eq!(parse_vid_pid("0x0781:0X5581").unwrap(), (0x0781, 0x5581));
        assert!(parse_vid_pid("0000:0000").is_err());
        assert!(parse_vid_pid("not-a-pair").is_err());

        let rules = vec![
            UsbAutoRule {
                vendor_id: 0x0781,
                product_id: 0x5581,
                serial: Some("SN-1".into()),
                label: Some("Work Key".into()),
                auto_connect: true,
            },
            UsbAutoRule {
                vendor_id: 0x046d,
                product_id: 0xc52b,
                serial: None,
                label: None,
                auto_connect: false,
            },
        ];
        let devices = vec![
            dev(0x0781, 0x5581, Some("SN-1"), false),
            dev(0x0781, 0x5581, Some("SN-2"), false),
            dev(0x0781, 0x5581, Some("SN-1"), true),
            dev(0x046d, 0xc52b, None, false),
        ];
        let matched = matching_devices(&rules, &devices);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].serial.as_deref(), Some("SN-1"));
        assert!(!matched[0].attached);

        let skip = HashSet::from([matched[0].id.clone()]);
        assert!(matching_devices_excluding(&rules, &devices, &skip).is_empty());
    }

    #[test]
    fn persists_updates_and_removes_rules_in_machine_json() {
        let dir = scratch();
        assert!(list_rules(&dir.0, "vm").unwrap().is_empty());

        let added = add_rule(
            &dir.0,
            "vm",
            UsbAutoRule {
                vendor_id: 0x1050,
                product_id: 0x0407,
                serial: Some("12345".into()),
                label: Some("YubiKey".into()),
                auto_connect: true,
            },
        )
        .unwrap();
        assert_eq!(added.label.as_deref(), Some("YubiKey"));
        assert_eq!(list_rules(&dir.0, "vm").unwrap().len(), 1);

        // Updating the same VID:PID+serial replaces in place without duplicating.
        add_rule(
            &dir.0,
            "vm",
            UsbAutoRule {
                vendor_id: 0x1050,
                product_id: 0x0407,
                serial: Some("12345".into()),
                label: Some("YubiKey 5C".into()),
                auto_connect: true,
            },
        )
        .unwrap();
        let rules = list_rules(&dir.0, "vm").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].label.as_deref(), Some("YubiKey 5C"));

        remove_rule(&dir.0, "vm", 0x1050, 0x0407, Some("12345")).unwrap();
        assert!(list_rules(&dir.0, "vm").unwrap().is_empty());
        let raw = fs::read_to_string(dir.0.join("vm/machine.json")).unwrap();
        assert!(!raw.contains("usb_rules"));
    }
}

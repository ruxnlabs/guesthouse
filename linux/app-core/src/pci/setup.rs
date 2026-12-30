//! Copyable host setup commands for VFIO + iommufd PCI passthrough.

use super::{PciGroupInfo, VFIO_DRIVER};
use crate::context::Context;
use crate::usb::owner_only;

const UDEV_RULE_PREFIX: &str = "/etc/udev/rules.d/70-guesthouse-vfio";
const MODULES_LOAD_FILE: &str = "/etc/modules-load.d/70-guesthouse-vfio.conf";
const MEMLOCK_LIMIT_FILE: &str = "/etc/security/limits.d/70-guesthouse-memlock.conf";

fn udev_rule_file(bdf: &str) -> String {
    let slug = bdf.replace([':', '.'], "-");
    format!("{UDEV_RULE_PREFIX}-{slug}.rules")
}

/// Whether `/dev/iommu` and this device's VFIO character device exist and are accessible to this user.
pub fn vfio_access_ready(context: &Context, info: &PciGroupInfo) -> bool {
    let Some(cdev) = &info.device.vfio_cdev else { return false };
    let node = context.vfio_devices.join(cdev);
    context.iommu_dev.exists()
        && (context.may_open)(&context.iommu_dev)
        && node.exists()
        && (context.may_open)(&node)
}

/// Generates copyable `sudo` commands to bind the PCI device (and all non-bridge IOMMU group peers)
/// to `vfio-pci`, grant this user access to `/dev/iommu` and the device's VFIO cdev, and raise
/// `RLIMIT_MEMLOCK` so VFIO can pin guest DMA memory.
pub fn access_command(info: &PciGroupInfo) -> String {
    let bdfs = info.group_bdfs();
    let owner = owner_only();
    let rule_file = udev_rule_file(&info.device.bdf);
    let mut lines = vec![format!("sudo modprobe -a {VFIO_DRIVER} iommufd")];

    for bdf in &bdfs {
        lines.push(format!(
            "if [ -e /sys/bus/pci/devices/{bdf}/driver/unbind ]; then \
             echo '{bdf}' | sudo tee /sys/bus/pci/devices/{bdf}/driver/unbind > /dev/null; fi"
        ));
        lines.push(format!(
            "echo '{VFIO_DRIVER}' | sudo tee /sys/bus/pci/devices/{bdf}/driver_override > /dev/null"
        ));
        lines.push(format!("echo '{bdf}' | sudo tee /sys/bus/pci/drivers_probe > /dev/null"));
    }

    lines
        .push(format!("printf '%s\\n' '{VFIO_DRIVER}' 'iommufd' | sudo tee {MODULES_LOAD_FILE} > /dev/null"));

    let mut rules = vec![format!("SUBSYSTEM==\"misc\", KERNEL==\"iommu\", {owner}")];
    for bdf in &bdfs {
        rules.push(format!(
            "ACTION==\"add\", SUBSYSTEM==\"pci\", KERNEL==\"{bdf}\", DRIVER!=\"{VFIO_DRIVER}\", \
             RUN+=\"/bin/sh -c 'if [ -e /sys/bus/pci/devices/%k/driver/unbind ]; then \
             echo %k > /sys/bus/pci/devices/%k/driver/unbind; fi; \
             echo {VFIO_DRIVER} > /sys/bus/pci/devices/%k/driver_override; \
             echo %k > /sys/bus/pci/drivers_probe'\""
        ));
    }
    for bdf in &bdfs {
        rules.push(format!("SUBSYSTEM==\"vfio-dev\", KERNELS==\"{bdf}\", {owner}"));
    }
    let rules_body = rules.join("\n");
    lines.push(format!("cat <<'EOF' | sudo tee {rule_file} > /dev/null\n{rules_body}\nEOF"));
    lines.push("sudo udevadm control --reload".to_owned());
    lines.push("sudo udevadm trigger --subsystem-match=misc --sysname-match=iommu".to_owned());
    lines.push("sudo udevadm trigger --subsystem-match=vfio-dev".to_owned());
    lines.push(format!(
        "printf '%s soft memlock unlimited\\n%s hard memlock unlimited\\n' \"$(id -un)\" \"$(id -un)\" \
         | sudo tee {MEMLOCK_LIMIT_FILE} > /dev/null"
    ));
    lines.join("\n")
}

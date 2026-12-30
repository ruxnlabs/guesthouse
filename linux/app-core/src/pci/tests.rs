use super::*;
use crate::machine::Machine;
use crate::testing::{Scratch, scratch_context};
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::os::unix::fs::symlink;
use std::process::{Command, Stdio};

const SAMPLE_PCI_IDS: &str = "\
1022  Advanced Micro Devices, Inc. [AMD]
\t149c  Matisse USB 3.0 Host Controller
10de  NVIDIA Corporation
\t2704  AD103 [GeForce RTX 4080]
8086  Intel Corporation
\ta102  100 Series/C230 Series Chipset Family SATA Controller [AHCI mode]
";

struct FakePci<'a> {
    bdf: &'a str,
    vendor: &'a str,
    device: &'a str,
    class: &'a str,
    driver: Option<&'a str>,
    group: Option<u32>,
    cdev: Option<&'a str>,
}

fn add_fake_pci(scratch: &Scratch, spec: FakePci<'_>) {
    let bdf = spec.bdf;
    scratch.write(&format!("pci/{bdf}/vendor"), format!("{}\n", spec.vendor));
    scratch.write(&format!("pci/{bdf}/device"), format!("{}\n", spec.device));
    scratch.write(&format!("pci/{bdf}/class"), format!("{}\n", spec.class));
    if let Some(driver) = spec.driver {
        let driver_dir = scratch.path(&format!("drivers/{driver}"));
        fs::create_dir_all(&driver_dir).unwrap();
        symlink(&driver_dir, scratch.path(&format!("pci/{bdf}/driver"))).unwrap();
    }
    if let Some(group) = spec.group {
        let group_dir = scratch.path(&format!("iommu_groups/{group}"));
        let devs_dir = group_dir.join("devices");
        fs::create_dir_all(&devs_dir).unwrap();
        symlink(&group_dir, scratch.path(&format!("pci/{bdf}/iommu_group"))).unwrap();
        symlink(scratch.path(&format!("pci/{bdf}")), devs_dir.join(bdf)).unwrap();
    }
    if let Some(cdev) = spec.cdev {
        fs::create_dir_all(scratch.path(&format!("pci/{bdf}/vfio-dev/{cdev}"))).unwrap();
        scratch.write(&format!("dev/vfio/devices/{cdev}"), "");
    }
}

fn base_context(scratch: &Scratch) -> Context {
    let mut context = scratch_context(scratch);
    context.pci_names = scratch.write("pci.ids", SAMPLE_PCI_IDS);
    context.usb_devices = scratch.path("usb");
    scratch.write("dev/iommu", "");
    context
}

struct FakeUsb<'a> {
    pci_bdf: &'a str,
    root_name: &'a str,
    bus: u32,
    dev_name: &'a str,
    addr: u32,
    title: &'a str,
    interfaces: &'a [(&'a str, &'a str)],
}

fn add_fake_usb(scratch: &Scratch, spec: FakeUsb<'_>) {
    scratch.write(&format!("pci/{}/{}/busnum", spec.pci_bdf, spec.root_name), format!("{}\n", spec.bus));
    scratch.write(&format!("usb/{}/busnum", spec.dev_name), format!("{}\n", spec.bus));
    scratch.write(&format!("usb/{}/devnum", spec.dev_name), format!("{}\n", spec.addr));
    scratch.write(&format!("usb/{}/idVendor", spec.dev_name), "1234\n");
    scratch.write(&format!("usb/{}/idProduct", spec.dev_name), "5678\n");
    scratch.write(&format!("usb/{}/product", spec.dev_name), format!("{}\n", spec.title));
    scratch.write(&format!("usb/{}/bDeviceClass", spec.dev_name), "00\n");
    for (idx, (class, proto)) in spec.interfaces.iter().enumerate() {
        scratch.write(&format!("usb/{}:1.{idx}/bInterfaceClass", spec.dev_name), format!("{class}\n"));
        scratch.write(&format!("usb/{}:1.{idx}/bInterfaceProtocol", spec.dev_name), format!("{proto}\n"));
    }
}

#[test]
fn bdf_validation_accepts_canonical_and_non_zero_domains_and_rejects_bad_input() {
    assert_eq!(parse_bdf("0000:31:00.3").as_deref(), Some("0000:31:00.3"));
    assert_eq!(parse_bdf("  F312:0A:1F.7 \n").as_deref(), Some("f312:0a:1f.7"));
    assert!(is_canonical_bdf("0000:31:00.3"));
    assert!(is_canonical_bdf("f312:00:00.0"));
    assert!(!is_canonical_bdf("0000:31:00.3 "));
    assert!(!is_canonical_bdf("0000:31:0A.0"));
    for bad in [
        "",
        "31:00.3",
        "00000000:31:00.3",
        "0000:31:20.0",
        "0000:31:00.8",
        "0000:gg:00.0",
        "../0000:31:00.3",
        "0000:31:00.3/extra",
    ] {
        assert_eq!(parse_bdf(bad), None, "expected invalid: {bad}");
        assert!(bdf_problem(bad).is_some(), "expected problem: {bad}");
    }
}

#[test]
fn iommu_group_peers_skip_bridges_and_require_vfio_binding() {
    let scratch = Scratch::new();
    let context = base_context(&scratch);
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.0",
            vendor: "0x1022",
            device: "0x1483",
            class: "0x060400",
            driver: Some("pcieport"),
            group: Some(15),
            cdev: None,
        },
    );
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.3",
            vendor: "0x1022",
            device: "0x149c",
            class: "0x0c0330",
            driver: Some("vfio-pci"),
            group: Some(15),
            cdev: Some("vfio0"),
        },
    );
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.4",
            vendor: "0x1022",
            device: "0x1487",
            class: "0x040300",
            driver: Some("snd_hda_intel"),
            group: Some(15),
            cdev: None,
        },
    );
    let info = inspect_device(&context, "0000:31:00.3").unwrap();
    assert_eq!(info.device.name, "Advanced Micro Devices, Inc. [AMD] Matisse USB 3.0 Host Controller");
    assert_eq!(info.device.iommu_group, Some(15));
    assert_eq!(info.peers.len(), 1, "bridge peer should be ignored");
    assert_eq!(info.peers[0].bdf, "0000:31:00.4");
    assert!(info.hard_blocks().is_empty(), "unbound audio peer is setup-solvable");
    assert_eq!(
        info.blocks,
        vec![SafetyBlock::UnboundPeer { bdf: "0000:31:00.4".into(), driver: Some("snd_hda_intel".into()) }]
    );
    assert!(!info.ready_for_vfio());
}

#[test]
fn safety_blocks_reject_bridge_gpu_mounted_storage_and_host_hid_usb() {
    let scratch = Scratch::new();
    let context = base_context(&scratch);

    // Bridge
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:00:01.0",
            vendor: "0x8086",
            device: "0x1901",
            class: "0x060400",
            driver: Some("pcieport"),
            group: Some(1),
            cdev: None,
        },
    );
    let bridge = inspect_device(&context, "0000:00:01.0").unwrap();
    assert_eq!(bridge.blocks, vec![SafetyBlock::Bridge]);

    // Display GPU and peer in same group
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:01:00.0",
            vendor: "0x10de",
            device: "0x2704",
            class: "0x030000",
            driver: Some("nvidia"),
            group: Some(2),
            cdev: None,
        },
    );
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:01:00.1",
            vendor: "0x10de",
            device: "0x22ba",
            class: "0x040300",
            driver: Some("vfio-pci"),
            group: Some(2),
            cdev: Some("vfio1"),
        },
    );
    let gpu = inspect_device(&context, "0000:01:00.0").unwrap();
    assert!(gpu.blocks.iter().any(|b| matches!(b, SafetyBlock::DisplayController { is_peer: false, .. })));
    let gpu_peer = inspect_device(&context, "0000:01:00.1").unwrap();
    assert!(
        gpu_peer.blocks.iter().any(|b| matches!(b, SafetyBlock::DisplayController { is_peer: true, .. }))
    );

    // Mounted storage behind dm-crypt slave
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:04:00.0",
            vendor: "0x8086",
            device: "0xa102",
            class: "0x010802",
            driver: Some("nvme"),
            group: Some(3),
            cdev: None,
        },
    );
    let nvme_real = scratch.path("devices/pci0000:00/0000:04:00.0/nvme/nvme0/nvme0n1p2");
    fs::create_dir_all(&nvme_real).unwrap();
    fs::create_dir_all(scratch.path("block")).unwrap();
    symlink(&nvme_real, scratch.path("block/nvme0n1p2")).unwrap();
    scratch.write("block/dm-0/dev", "253:0\n");
    fs::create_dir_all(scratch.path("block/dm-0/slaves")).unwrap();
    symlink(scratch.path("block/nvme0n1p2"), scratch.path("block/dm-0/slaves/nvme0n1p2")).unwrap();
    scratch.write("mountinfo", "36 1 253:0 / / rw - ext4 /dev/mapper/root rw\n");
    let storage = inspect_device(&context, "0000:04:00.0").unwrap();
    assert_eq!(
        storage.blocks,
        vec![SafetyBlock::MountedStorage {
            bdf: "0000:04:00.0".into(),
            is_peer: false,
            mount_point: "/".into(),
        }]
    );

    // USB controller carrying host keyboard vs safe audio USB controller
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:2a:00.3",
            vendor: "0x1022",
            device: "0x149c",
            class: "0x0c0330",
            driver: Some("xhci_hcd"),
            group: Some(4),
            cdev: None,
        },
    );
    add_fake_usb(
        &scratch,
        FakeUsb {
            pci_bdf: "0000:2a:00.3",
            root_name: "usb3",
            bus: 3,
            dev_name: "3-1",
            addr: 2,
            title: "Keychron Keyboard",
            interfaces: &[("03", "01")],
        },
    );
    let host_usb = inspect_device(&context, "0000:2a:00.3").unwrap();
    assert!(matches!(
        host_usb.blocks.as_slice(),
        [SafetyBlock::HostInputUsb { is_peer: false, devices, .. }] if devices == &["Keychron Keyboard"]
    ));

    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.3",
            vendor: "0x1022",
            device: "0x149c",
            class: "0x0c0330",
            driver: Some("xhci_hcd"),
            group: Some(5),
            cdev: None,
        },
    );
    add_fake_usb(
        &scratch,
        FakeUsb {
            pci_bdf: "0000:31:00.3",
            root_name: "usb5",
            bus: 5,
            dev_name: "5-1",
            addr: 2,
            title: "Denon Prime 4",
            interfaces: &[("01", "00")],
        },
    );
    let safe_usb = inspect_device(&context, "0000:31:00.3").unwrap();
    assert!(safe_usb.blocks.is_empty(), "{:?}", safe_usb.blocks);
    let summary = safe_usb.device.usb_summary.as_ref().unwrap();
    assert_eq!(summary.buses, vec![5]);
    assert_eq!(summary.devices[0].name, "Denon Prime 4");
    assert!(!summary.has_host_hid());
}

#[test]
fn setup_command_binds_group_grants_owner_only_and_raises_memlock() {
    let scratch = Scratch::new();
    let context = base_context(&scratch);
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.3",
            vendor: "0x1022",
            device: "0x149c",
            class: "0x0c0330",
            driver: Some("xhci_hcd"),
            group: Some(15),
            cdev: None,
        },
    );
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.4",
            vendor: "0x1022",
            device: "0x1487",
            class: "0x040300",
            driver: Some("snd_hda_intel"),
            group: Some(15),
            cdev: None,
        },
    );
    let info = inspect_device(&context, "0000:31:00.3").unwrap();
    let cmd = access_command(&info);
    let uid = rustix::process::getuid().as_raw();
    assert!(cmd.contains("sudo modprobe -a vfio-pci iommufd"), "{cmd}");
    assert!(cmd.contains("/sys/bus/pci/devices/0000:31:00.3/driver_override"), "{cmd}");
    assert!(cmd.contains("/sys/bus/pci/devices/0000:31:00.4/driver_override"), "{cmd}");
    assert!(cmd.contains(&format!("OWNER=\"{uid}\", MODE=\"0600\"")), "{cmd}");
    assert!(cmd.contains("SUBSYSTEM==\"misc\", KERNEL==\"iommu\""), "{cmd}");
    assert!(cmd.contains("SUBSYSTEM==\"vfio-dev\", KERNELS==\"0000:31:00.3\""), "{cmd}");
    assert!(
        cmd.contains("ACTION==\"add\", SUBSYSTEM==\"pci\", KERNEL==\"0000:31:00.3\", DRIVER!=\"vfio-pci\""),
        "{cmd}"
    );
    assert!(
        cmd.contains("ACTION==\"add\", SUBSYSTEM==\"pci\", KERNEL==\"0000:31:00.4\", DRIVER!=\"vfio-pci\""),
        "{cmd}"
    );
    assert!(
        cmd.contains("cat <<'EOF' | sudo tee /etc/udev/rules.d/70-guesthouse-vfio-0000-31-00-3.rules"),
        "{cmd}"
    );
    assert!(cmd.contains("sudo udevadm trigger --subsystem-match=misc --sysname-match=iommu"), "{cmd}");
    assert!(cmd.contains("sudo udevadm trigger --subsystem-match=vfio-dev"), "{cmd}");
    assert!(cmd.contains("/etc/modules-load.d/70-guesthouse-vfio.conf"), "{cmd}");
    assert!(cmd.contains("70-guesthouse-memlock.conf"), "{cmd}");
    assert!(cmd.contains("memlock unlimited"), "{cmd}");

    let mut child = Command::new("sh")
        .arg("-n")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(cmd.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "sh -n failed: {}\n{cmd}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn open_pci_devices_hands_iommufd_and_cdev_fds_to_child() {
    let scratch = Scratch::new();
    let context = base_context(&scratch);
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.3",
            vendor: "0x1022",
            device: "0x149c",
            class: "0x0c0330",
            driver: Some("vfio-pci"),
            group: Some(15),
            cdev: Some("vfio0"),
        },
    );
    let opened = OpenPciDevices::open(&context, &["0000:31:00.3".to_owned()]).unwrap();
    assert!(!opened.is_empty());
    let mut cmd = Command::new("sh");
    cmd.args(["-c", &format!("readlink /proc/self/fd/{IOMMUFD_FD} /proc/self/fd/{FIRST_VFIO_FD}")]);
    opened.hand_to(cmd.stdout(Stdio::piped()));
    let out = String::from_utf8(cmd.output().unwrap().stdout).unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].ends_with("dev/iommu"), "{lines:?}");
    assert!(lines[1].ends_with("dev/vfio/devices/vfio0"), "{lines:?}");
}

#[test]
fn start_problems_catch_unbound_native_and_running_conflicts() {
    let scratch = Scratch::new();
    let context = base_context(&scratch);
    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:31:00.3",
            vendor: "0x1022",
            device: "0x149c",
            class: "0x0c0330",
            driver: Some("vfio-pci"),
            group: Some(15),
            cdev: Some("vfio0"),
        },
    );
    let mut vm = Machine::new("win", "Win", "/d", "/v");
    vm.pci_devices.push("0000:31:00.3".to_owned());
    assert!(pci_start_problems(&context, &vm, &[]).is_empty());

    let other =
        Machine { pci_devices: vec!["0000:31:00.3".into()], ..Machine::new("other", "Other", "/d2", "/v2") };
    let conflict = pci_start_problems(&context, &vm, &[other]);
    assert!(conflict.iter().any(|p| p.contains("in use by Other")), "{conflict:?}");

    let native_vm = Machine { vmm_backend: VmmBackend::Native, ..vm };
    assert!(pci_start_problems(&context, &native_vm, &[]).is_empty());

    add_fake_pci(
        &scratch,
        FakePci {
            bdf: "0000:32:00.0",
            vendor: "0x1022",
            device: "0x149d",
            class: "0x0c0330",
            driver: Some("xhci_hcd"),
            group: Some(16),
            cdev: None,
        },
    );
    let unbound_native = Machine { pci_devices: vec!["0000:32:00.0".into()], ..native_vm };
    let unbound_err = pci_start_problems(&context, &unbound_native, &[]);
    assert!(unbound_err.iter().any(|p| p.contains("not vfio-pci")), "{unbound_err:?}");
}

#[test]
fn machine_pci_devices_skips_when_empty_and_validates_bdfs() {
    let empty = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
    let json_empty = serde_json::to_string(&empty).unwrap();
    assert!(!json_empty.contains("pci_devices"), "{json_empty}");

    let with_pci = Machine { pci_devices: vec!["0000:31:00.3".into()], ..empty.clone() };
    let json_pci = serde_json::to_string(&with_pci).unwrap();
    assert!(json_pci.contains(r#""pci_devices":["0000:31:00.3"]"#), "{json_pci}");
    let back: Machine = serde_json::from_str(&json_pci).unwrap();
    assert_eq!(back.pci_devices, vec!["0000:31:00.3"]);
    assert!(with_pci.problems(24).is_empty(), "{:?}", with_pci.problems(24));

    let bad = Machine { pci_devices: vec!["0000:31:00.3".into(), "0000:31:00.3".into()], ..empty.clone() };
    assert!(bad.problems(24).iter().any(|p| p.contains("given twice")));

    let upper = Machine { pci_devices: vec!["0000:31:0A.0".into()], ..empty };
    assert!(upper.problems(24).iter().any(|p| p.contains("not a valid PCI address")));
}

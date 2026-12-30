// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Live Apple Silicon Hypervisor.framework virtual machine assembly, control target,
//! signal handling, and clean teardown.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use guesthouse_bus_host::{
    AudioConfig, FsConfig, GH_BUS_HOST_SVC_AUDIO, GH_BUS_HOST_SVC_FS, GH_BUS_HOST_SVC_INPUT,
    GH_BUS_HOST_SVC_NET, GH_BUS_HOST_SVC_STREAM, NetConfig,
};
use guesthouse_bus_proto::{
    GH_DROP_SPACE_WAKE_FILE, GH_INPUT_SHM_FILE, GH_INPUT_WAKE_FILE, GH_STREAM_AGENT_SOCK,
    GH_STREAM_APPS_SOCK, GH_STREAM_CLIP_SOCK, GH_STREAM_SHARE_SOCK, GH_STREAM_SHM_FILE, GH_STREAM_VDEC_SOCK,
    GH_STREAM_WAKE_FILE,
};
use guesthouse_hvf_sys::{Vm, VmConfig};

use crate::acpi::{self, AcpiConfig};
use crate::control::ControlServer;
use crate::devices::fw_cfg::{
    ofw_pci_nvme_path, ofw_pci_sata_path, ofw_pci_usb_storage_path, ofw_pci_virtio_blk_path,
};
use crate::devices::{AcpiGed, FwCfg, Ged, Pl011, Pl031, TpmDevice, pl031};
use crate::dtb::{DtbConfig, build_guest_dtb};
use crate::firmware::{PFlashNvram, PFlashRom};
use crate::hypervisor::hvf::{GicController, HvfStage2Mapper, VcpuManager};
use crate::layout::{
    ACPI_GED_BASE, ACPI_GED_SIZE, DTB_GPA, FW_CFG_BASE, FW_CFG_SIZE, GED_BASE, GED_SIZE, INTID_PCIE_INTA,
    IPA_BITS, IpaLayout, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, PFLASH0_BASE, PFLASH0_SIZE, PFLASH1_BASE,
    PFLASH1_SIZE, PL011_BASE, PL011_SIZE, PL031_BASE, PL031_SIZE, RAM_BASE,
};
use crate::machine::arm_tpm::ArmTpm;
use crate::machine::control_target::{MachineControlTarget, SignalWatcher, end_for_signal, signal_line};
use crate::machine::input::MachineInputRouter;
use crate::machine::{
    BootOrder, DiskController, GuestOs, MachineConfig, PciSlotPlan, validate_or_create_run_dir,
};
use crate::mem::GuestMemory;
use crate::mmio::MmioRouter;
use crate::pci::irq::PciIrqs;
use crate::pci::xhci::StickImage;
use crate::pci::{
    AhciConfig, AhciPci, CameraSocketServer, GuesthouseBusPci, GuesthouseBusPciConfig, NvmePci,
    NvmePciConfig, PciBdf, PciBus, PciDummyFunc0, PciHostBridge, PvgFwdConfig, PvgFwdPci, XhciConfig,
    XhciPci, parse_guesthouse_bus_services,
};
use crate::psci::ExitReason;
use crate::sandbox::{HelperIsolation, SandboxReport, SandboxStatus};
use crate::smbios::{self, SmbiosConfig};
use crate::storage::last_saves::{LastSaves, Save};
use crate::storage::open_raw_backend;
use crate::traits::{IrqSink, Stage2Mapper, VmControlTarget};
use crate::vcpu::{GuestPhysMap, VcpuRunConfig, VmSyncState, host_counter_ticks};
use crate::virtio::{
    RamSwapBackend, VirtioBalloonDevice, VirtioBlkDevice, VirtioNetConfig, VirtioNetDevice, VirtioPciDevice,
    VirtioRngDevice,
};

/// Assembled and runnable native ARM64 virtual machine.
pub struct Machine;

impl Machine {
    /// Create, boot, and run the VM until shutdown (`PowerOff`, `Reset`, `Quit`, or signal).
    pub fn run(mut cfg: MachineConfig) -> Result<ExitReason, String> {
        cfg.validate()?;
        super::disks::refuse_what_only_linux_does(&cfg.disks, cfg.disk_cow)?;
        let helpers = HelperIsolation {
            has_fs_supervisor: cfg.fs_supervisor_sock.is_some(),
            has_audio_helper: cfg.audio_helper_sock.is_some(),
            has_net_helper: cfg.net_helper_sock.is_some(),
        };
        if cfg.require_sandbox
            && let Err(reasons) = crate::sandbox::check_strict_eligibility_with_helpers(&cfg, helpers)
        {
            return Err(format!(
                "--require-sandbox 1 refused startup: strict Seatbelt deferred ({})",
                reasons.join(", ")
            ));
        }
        validate_or_create_run_dir(&cfg.run_dir)?;
        if !cfg.run_dir.as_os_str().is_empty()
            && let Ok(canon) = fs::canonicalize(&cfg.run_dir)
        {
            cfg.run_dir = canon;
        }
        if let Some(sock) = cfg.serial_sock.take() {
            cfg.serial_sock = Some(canonicalize_parent_for_unlink(sock));
        }
        for port in &mut cfg.virtio_serial.ports {
            port.socket = canonicalize_parent_for_unlink(std::mem::take(&mut port.socket));
        }

        // 1. Create Hypervisor.framework VM with the widest supported IPA layout (36- or 40-bit).
        let mut vm_cfg = VmConfig::new().map_err(|e| format!("VmConfig::new: {e}"))?;
        let host_max_ipa = VmConfig::max_ipa_size().unwrap_or(IPA_BITS);
        let ipa_layout = match cfg.ipa_bits {
            Some(req) => {
                if req > host_max_ipa {
                    return Err(format!("--ipa-bits {req} exceeds host max IPA {host_max_ipa}-bit"));
                }
                IpaLayout::for_max_ipa_bits(req)?
            }
            None => IpaLayout::for_max_ipa_bits(host_max_ipa)?,
        };
        if ipa_layout.ipa_bits < IPA_BITS {
            eprintln!(
                "guesthouse-vmm: using {}-bit IPA layout (host max {host_max_ipa}-bit)",
                ipa_layout.ipa_bits
            );
        }
        vm_cfg
            .set_ipa_size(ipa_layout.ipa_bits)
            .map_err(|e| format!("set_ipa_size({}): {e}", ipa_layout.ipa_bits))?;
        if cfg.nested {
            let supported =
                VmConfig::el2_supported().map_err(|e| format!("hv_vm_config_get_el2_supported: {e}"))?;
            if !supported {
                return Err(
                    "--nested 1 requires HVF EL2 support, which is not available on this Mac".to_string()
                );
            }
            vm_cfg.set_el2_enabled(true).map_err(|e| format!("set_el2_enabled(true): {e}"))?;
        }
        let vm = Arc::new(Vm::create(Some(&vm_cfg)).map_err(|e| format!("hv_vm_create: {e}"))?);

        // 2. Create in-kernel GICv3 controller.
        let gic_ctrl = Arc::new(
            GicController::create(&vm, cfg.cpus).map_err(|e| format!("GicController::create: {e}"))?,
        );
        let gic_params = gic_ctrl.params();
        let gic: Arc<dyn IrqSink> = gic_ctrl;
        let stage2: Arc<dyn Stage2Mapper> =
            Arc::new(HvfStage2Mapper::with_ipa_limit(Arc::clone(&vm), ipa_layout.ipa_limit));

        // 3. Allocate and map guest physical RAM.
        // Prefer anonymous POSIX SHM (`shm_open` + `shm_unlink`) over a disk-backed file in
        // `run_dir`: macOS backs POSIX SHM with anonymous VM objects instead of APFS file
        // vnodes, avoiding UBC dirty-page SSD writeback and enabling `MADV_FREE_REUSABLE`
        // balloon reclaim while preserving `SCM_RIGHTS` FD sharing with `pvg-host`.
        let ram_size = usize::try_from(cfg.memory_mb * 1024 * 1024)
            .map_err(|_| "RAM size overflows usize".to_string())?;
        if (ram_size as u64) > ipa_layout.max_ram_size {
            return Err(format!(
                "--memory-mb {} exceeds {}-bit IPA RAM ceiling",
                cfg.memory_mb, ipa_layout.ipa_bits
            ));
        }
        let mem = match GuestMemory::new(ram_size) {
            Ok(m) => m,
            Err(shm_err) if !cfg.run_dir.as_os_str().is_empty() => {
                eprintln!(
                    "guesthouse-vmm: POSIX SHM guest RAM allocation failed ({shm_err}); falling back to run_dir file"
                );
                GuestMemory::new_in_dir(&cfg.run_dir, RAM_BASE, ram_size)
                    .map_err(|e| format!("GuestMemory allocation ({} MiB): {e}", cfg.memory_mb))?
            }
            Err(e) => return Err(format!("GuestMemory allocation ({} MiB): {e}", cfg.memory_mb)),
        };
        let mem = Arc::new(mem);
        mem.map_into_vm(&vm).map_err(|e| format!("GuestMemory::map_into_vm: {e}"))?;

        // 4. Load pflash0 (UEFI code ROM, Stage-2 RO+EXEC) and pflash1 (persistent vars.fd).
        let pflash0 = Arc::new(
            PFlashRom::from_file(&cfg.code_path)
                .map_err(|e| format!("load --code {}: {e}", cfg.code_path.display()))?,
        );
        pflash0.map_into_vm(&vm).map_err(|e| format!("PFlashRom::map_into_vm: {e}"))?;

        let pflash1 = Arc::new(
            PFlashNvram::open(&cfg.vars_path)
                .map_err(|e| format!("open --vars {}: {e}", cfg.vars_path.display()))?,
        );

        // 5. Build Flattened Device Tree (FDT v17) and place at RAM_BASE (0x4000_0000).
        let tpm_enabled = cfg.tpm_enabled();
        let mut kaslr_bytes = [0u8; 8];
        crate::os::get_random_bytes(&mut kaslr_bytes)
            .map_err(|e| format!("get_random_bytes failed for KASLR seed: {e}"))?;
        let dtb = build_guest_dtb(&DtbConfig {
            num_vcpus: cfg.cpus,
            ram_size: ram_size as u64,
            bootargs: None,
            kaslr_seed: Some(u64::from_le_bytes(kaslr_bytes)),
            ipa_layout,
            el2: cfg.nested,
            gic_maint_intid: gic_params.intid_maintenance,
            el2_timer_intid: gic_params.intid_el2_physical_timer,
            tpm_enabled: cfg.tpm_in_device_tree(),
        })?;
        mem.write_bytes(DTB_GPA, &dtb).ok_or_else(|| "failed to write DTB into guest RAM".to_string())?;

        // 6. Instantiate platform devices: PL011, PL031, fw_cfg (+ ACPI/SMBIOS),
        //    GED/PL061, optional ACPI GED (`ACPI0013`), and optional TPM 2.0
        //    (CRB `MSFT0101` with ACPI, else TIS).
        let console_path = cfg.resolved_console_log();
        if let Some(ref path) = console_path {
            ensure_console_log_not_storage(path, &cfg)?;
        }
        let pl011 = Arc::new(
            Pl011::new(Arc::clone(&gic), console_path.as_deref())
                .map_err(|e| format!("open console log: {e}"))?,
        );
        let serial_sock_guard = match cfg.serial_sock {
            Some(ref sock) => Some(
                pl011
                    .attach_socket(sock)
                    .map_err(|e| format!("attach --serial-sock {}: {e}", sock.display()))?,
            ),
            None => None,
        };
        let rtc_base = match cfg.guest {
            GuestOs::Windows => pl031::local_time_offset_secs(),
            GuestOs::Linux => 0,
        };
        let pl031 = Arc::new(Pl031::new(Arc::clone(&gic), rtc_base));
        let fw_cfg = Arc::new(FwCfg::new(cfg.cpus, Arc::clone(&mem)));
        if let Some(ref kernel) = cfg.kernel {
            fw_cfg
                .set_direct_boot(kernel, cfg.initrd.as_deref(), cfg.append.as_deref())
                .map_err(|e| format!("configure direct boot --kernel {}: {e}", kernel.display()))?;
        }
        if cfg.acpi {
            let acpi_blobs = acpi::build_acpi_tables(&AcpiConfig {
                num_cpus: cfg.cpus,
                ram_size: ram_size as u64,
                tpm_enabled,
                ipa_layout,
                el2: cfg.nested,
                gic_maint_intid: gic_params.intid_maintenance,
                el2_timer_intid: gic_params.intid_el2_physical_timer,
                cache: crate::os::host_cache_geometry(),
                ..AcpiConfig::default()
            });
            acpi::install_fw_cfg(&fw_cfg, &acpi_blobs);
        }
        if cfg.smbios {
            let smbios_cfg = SmbiosConfig {
                num_cpus: cfg.cpus,
                memory_mb: cfg.memory_mb,
                oem_strings: cfg.smbios_oem.clone(),
                ..SmbiosConfig::default()
            };
            let smbios_blobs = smbios::build_smbios3(&smbios_cfg);
            smbios::install_fw_cfg(&fw_cfg, &smbios_blobs);
        }
        for (name, data) in &cfg.fw_cfg {
            fw_cfg.add_file(name, data.clone());
        }
        for (name, value) in &cfg.fw_cfg_strings {
            fw_cfg.add_string(name, value);
        }
        // Now, as nothing can be opened any more once the sandbox is entered.
        for (name, path) in &cfg.fw_cfg_files {
            fw_cfg.add_file(name, read_fw_cfg_file(name, path)?);
        }
        let ged = Arc::new(Ged::new(Arc::clone(&gic)));
        let acpi_ged = if cfg.acpi { Some(Arc::new(AcpiGed::new(Arc::clone(&gic)))) } else { None };
        let tpm = ArmTpm::from_config(&cfg)?;

        // 7. Create shared `VmSyncState` BEFORE PCIe devices so `PvgFwdPci` and `GuesthouseBusPci`
        //    observe the live `vtimer_offset` from initial handshake through every pause/resume.
        let sync = Arc::new(VmSyncState::new(cfg.cpus, host_counter_ticks()));

        let bus_svc_mask = match cfg.guesthouse_bus.as_deref() {
            Some(spec) => parse_guesthouse_bus_services(spec)?,
            None => 0,
        };
        let bus_net_active = (bus_svc_mask & GH_BUS_HOST_SVC_NET) != 0;
        let slot_plan = PciSlotPlan::from_config(&cfg)?;

        // 8. Assemble PCIe Root Complex and exact non-overlapping Profil B devices.
        let pci_bus = Arc::new(PciBus::with_layout(ipa_layout));
        // 00:00.0 PCIe host bridge
        pci_bus.add_device(Arc::new(PciHostBridge::new()))?;
        // Every fourth slot is on the same INTx pin, so no function may drive the GIC's line alone.
        let pci_irqs = PciIrqs::new(Arc::clone(&gic));

        // 00:01.0 virtio-net-pci (omitted when Guesthouse-Net is active so guest has one clean eth0)
        if let Some(net_bdf) = slot_plan.net_bdf {
            let mut net_spec = VirtioNetConfig {
                mac: cfg.mac,
                mtu: cfg.mtu,
                host_loopback: cfg.net_host_loopback,
                hostfwds: Vec::new(),
            }
            .with_net_hostfwds(&cfg.hostfwds)
            .with_guest_fwds(cfg.net_guestfwds.clone())
            .with_run_dir(cfg.run_dir.clone());
            if let Some(ref helper_sock) = cfg.net_helper_sock {
                net_spec = net_spec.with_net_helper_socket(helper_sock.clone());
            }
            let net_dev = Arc::new(VirtioNetDevice::new(net_spec));
            if cfg.net_helper_sock.is_some() {
                net_dev.connect_helper().map_err(|e| format!("connect virtio-net helper: {e}"))?;
            }
            pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                net_bdf,
                net_dev,
                Arc::clone(&mem),
                pci_irqs.for_device(net_bdf),
            )))?;
        }

        // Primary boot disk at 00:02.0 (NVMe 1.4 or virtio-blk-pci) + secondary disks
        // on unused slots (always skipping `cfg.pvg_slot`), honoring per-disk `--disk-spec`
        // `read_only`, `controller`, and `serial` overrides.
        let mut nvme_primary: Option<Arc<NvmePci>> = None;
        let mut nvme_extras: Vec<Arc<NvmePci>> = Vec::new();
        let mut blk_devices: Vec<Arc<VirtioBlkDevice>> = Vec::new();
        for (idx, disk) in cfg.disks.iter().enumerate() {
            let controller = disk.effective_controller(cfg.disk_controller);
            let (bdf, serial) = if idx == 0 {
                (
                    slot_plan.primary_disk_bdf.expect("primary_disk_bdf present"),
                    disk.serial.clone().unwrap_or_else(|| cfg.disk_serial.clone()),
                )
            } else {
                (
                    slot_plan.extra_disk_bdfs[idx - 1],
                    disk.serial.clone().unwrap_or_else(|| format!("extra{idx}")),
                )
            };
            // Claims the image as well, so that no other VM writes to it.
            let (backend, _) = open_raw_backend(
                &disk.path,
                serial.clone(),
                cfg.disk_flush,
                cfg.disk_nocache,
                disk.read_only,
            )
            .map_err(|e| format!("open --disk {}: {e}", disk.path.display()))?;
            match controller {
                DiskController::Nvme => {
                    let intx_intid = INTID_PCIE_INTA + (u32::from(bdf.dev) % 4);
                    let nvme = Arc::new(NvmePci::new(
                        NvmePciConfig { bdf, serial, max_io_queues: cfg.disk_queues, intx_intid },
                        backend,
                        Arc::clone(&mem),
                        pci_irqs.for_device(bdf),
                    ));
                    pci_bus.add_device(nvme.clone())?;
                    if idx == 0 {
                        nvme_primary = Some(nvme);
                    } else {
                        nvme_extras.push(nvme);
                    }
                }
                DiskController::Virtio => {
                    let blk = Arc::new(VirtioBlkDevice::new(backend, cfg.disk_queues));
                    pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                        bdf,
                        blk.clone(),
                        Arc::clone(&mem),
                        pci_irqs.for_device(bdf),
                    )))?;
                    blk_devices.push(blk);
                }
                DiskController::Sata => return Err("a SATA disk is only there on Linux".to_string()),
            }
        }

        // 00:03.0 optional built-in ram-swap (pv-hswap)
        if let Some(swap_bdf) = slot_plan.ram_swap_bdf {
            let swap_bytes = cfg
                .ram_swap_mb
                .checked_mul(1024 * 1024)
                .ok_or_else(|| "--ram-swap-mb overflow".to_string())?;
            let swap_backend = Arc::new(
                RamSwapBackend::new(swap_bytes)
                    .map_err(|e| format!("create ram-swap ({} MiB): {e}", cfg.ram_swap_mb))?,
            );
            let swap_queues = (cfg.cpus.clamp(1, 4)) as u16;
            let swap_blk = Arc::new(VirtioBlkDevice::new(swap_backend, swap_queues));
            pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                swap_bdf,
                swap_blk,
                Arc::clone(&mem),
                pci_irqs.for_device(swap_bdf),
            )))?;
        }

        // 00:04.0 virtio-rng-pci
        let rng_dev = Arc::new(VirtioRngDevice::new());
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(
            slot_plan.rng_bdf,
            rng_dev,
            Arc::clone(&mem),
            pci_irqs.for_device(slot_plan.rng_bdf),
        )))?;

        // 00:05.0 optional virtio-balloon-pci (free-page reporting + deflate-on-oom)
        if let Some(balloon_bdf) = slot_plan.balloon_bdf {
            let balloon_dev = Arc::new(VirtioBalloonDevice::new());
            pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                balloon_bdf,
                balloon_dev,
                Arc::clone(&mem),
                pci_irqs.for_device(balloon_bdf),
            )))?;
        }

        // Optional xHCI 1.1 controller (USB HID Keyboard/Tablet + USB 3.0 BOT CD-ROM)
        // or fallback AHCI 1.3.1 ATAPI CD-ROM controller (when `--xhci 0`).
        let xhci = if let Some(xhci_bdf) = slot_plan.xhci_bdf {
            let intx_intid = INTID_PCIE_INTA + (u32::from(xhci_bdf.dev) % 4);
            let ctrl = Arc::new(
                XhciPci::new(
                    XhciConfig {
                        bdf: xhci_bdf,
                        intx_intid,
                        cdrom: cfg.cdrom.clone(),
                        answer_disc: cfg.answer_disc.clone(),
                        usb_stick: cfg.usb_stick.clone(),
                        relative_mouse: true,
                        pointers_wait_for_system: false,
                        gamepad: true,
                    },
                    Arc::clone(&mem),
                    pci_irqs.for_device(xhci_bdf),
                )
                .map_err(|e| format!("create xHCI controller: {e}"))?,
            );
            pci_bus.add_device(ctrl.clone())?;
            Some(ctrl)
        } else {
            None
        };
        let camera_sock_path = cfg.camera_sock.clone().map(canonicalize_parent_for_unlink);
        let mut camera_server = match (xhci.as_ref(), camera_sock_path.clone()) {
            (Some(ctrl), Some(sock)) => Some(
                CameraSocketServer::start(sock, Arc::clone(ctrl))
                    .map_err(|e| format!("start CameraSocketServer: {e}"))?,
            ),
            _ => None,
        };
        let usb_helper = match cfg.usb_helper_sock.as_deref() {
            Some(sock) => Some(Arc::new(
                guesthouse_bus_host::UsbHelperClient::connect(sock)
                    .map_err(|e| format!("connect usb-helper {}: {e}", sock.display()))?,
            )),
            None => None,
        };
        let ahci = if let Some(ahci_bdf) = slot_plan.ahci_bdf {
            let mut ports = vec![cfg.cdrom.clone()];
            if cfg.answer_disc.is_some() {
                ports.push(cfg.answer_disc.clone());
            }
            let intx_intid = INTID_PCIE_INTA + (u32::from(ahci_bdf.dev) % 4);
            let ctrl = Arc::new(
                AhciPci::new(
                    AhciConfig { bdf: ahci_bdf, intx_intid, ports },
                    Arc::clone(&mem),
                    pci_irqs.for_device(ahci_bdf),
                )
                .map_err(|e| format!("create AHCI CD-ROM controller: {e}"))?,
            );
            pci_bus.add_device(ctrl.clone())?;
            Some(ctrl)
        } else {
            None
        };

        if let Some(order) = cfg.boot_order {
            let cd_ofw = if cfg.cdrom.is_some() {
                slot_plan
                    .xhci_bdf
                    .map(|bdf| ofw_pci_usb_storage_path(bdf, 5))
                    .or_else(|| slot_plan.ahci_bdf.map(|bdf| ofw_pci_sata_path(bdf, 0)))
            } else {
                None
            };
            let hd_ofw = slot_plan.primary_disk_bdf.map(|bdf| {
                let ctrl = cfg
                    .disks
                    .first()
                    .map_or(cfg.disk_controller, |d| d.effective_controller(cfg.disk_controller));
                match ctrl {
                    DiskController::Nvme => ofw_pci_nvme_path(bdf, 1),
                    DiskController::Virtio => ofw_pci_virtio_blk_path(bdf),
                    DiskController::Sata => ofw_pci_sata_path(bdf, 0),
                }
            });
            let mut entries = Vec::with_capacity(2);
            match order {
                BootOrder::CdHd => {
                    if let Some(cd) = cd_ofw {
                        entries.push(cd);
                    }
                    if let Some(hd) = hd_ofw {
                        entries.push(hd);
                    }
                }
                BootOrder::HdCd => {
                    if let Some(hd) = hd_ofw {
                        entries.push(hd);
                    }
                    if let Some(cd) = cd_ofw {
                        entries.push(cd);
                    }
                }
            }
            fw_cfg.set_bootorder(&entries);
        }

        // 00:<pvg_slot>.0 pvg-fwd (Profil B Function 0) or benign multi-function stub when
        // only 00:<pvg_slot>.1 is attached.
        let pvg_fwd = if let Some(ref pvg_socket) = cfg.pvg_socket {
            let hostmem_size = cfg
                .pvg_hostmem_mb
                .checked_mul(1024 * 1024)
                .ok_or_else(|| "--pvg-hostmem-mb overflow".to_string())?;
            let sync_pvg = Arc::clone(&sync);
            let pvg = Arc::new(
                PvgFwdPci::connect(
                    PvgFwdConfig {
                        bdf: PciBdf::new(0, slot_plan.pvg_slot, 0),
                        socket_path: pvg_socket.clone(),
                        kosm_only: cfg.pvg_kosm_only,
                        hostmem_size,
                        rom_path: cfg.pvg_rom.clone(),
                        rom_bytes: None,
                        connect_timeout: Duration::from_secs(5),
                        max_ipa_bits: ipa_layout.ipa_bits,
                    },
                    Arc::clone(&mem),
                    pci_irqs.for_device(PciBdf::new(0, slot_plan.pvg_slot, 0)),
                    Arc::clone(&stage2),
                    Arc::new(move || sync_pvg.vtimer_offset()),
                )
                .map_err(|e| format!("connect pvg-fwd ({}): {e}", pvg_socket.display()))?,
            );
            pci_bus.add_device(pvg.clone())?;
            Some(pvg)
        } else {
            if cfg.guesthouse_bus.is_some() {
                // Attach benign multi-function function 0 at `00:<pvg_slot>.0` so EDK2 and
                // guest PCIe enumeration scan function 1 (`guesthouse-bus-pci`).
                pci_bus.add_device(Arc::new(PciDummyFunc0::new(0, slot_plan.pvg_slot)))?;
            }
            None
        };

        // 00:<pvg_slot>.1 optional native Guesthouse-Bus PCIe hub (Profil B Function 1)
        let guesthouse_bus = if cfg.guesthouse_bus.is_some() {
            let fs_cfg = if (bus_svc_mask & GH_BUS_HOST_SVC_FS) != 0 {
                let share_path = match (&cfg.fs_path, &cfg.fs_supervisor_sock) {
                    (Some(p), _) => p.clone(),
                    (None, Some(_)) => PathBuf::new(),
                    (None, None) => {
                        return Err(
                            "--guesthouse-bus includes 'fs' which requires --fs-path <path> or --fs-supervisor-sock <path>"
                                .to_string(),
                        );
                    }
                };
                Some(FsConfig {
                    share_path,
                    fsd_bin: cfg.fs_bin.clone(),
                    tag: cfg.fs_tag.clone(),
                    cache_ms: cfg.fs_cache_ms,
                    writable: cfg.fs_writable,
                    project: cfg.fs_project,
                    noflush: cfg.fs_noflush,
                    quarantine: cfg.fs_quarantine,
                    fs_supervisor_socket: cfg.fs_supervisor_sock.clone(),
                })
            } else {
                None
            };
            let net_cfg = if bus_net_active {
                Some(NetConfig {
                    mac: cfg.mac,
                    num_queues: cfg.net_queues.clamp(1, 4),
                    mtu: u32::from(cfg.mtu),
                    host_loopback: cfg.net_host_loopback,
                    host_fwds: cfg.hostfwds.clone(),
                    guest_fwds: cfg.net_guestfwds.clone(),
                })
            } else {
                None
            };
            let audio_cfg = if (bus_svc_mask & GH_BUS_HOST_SVC_AUDIO) != 0 {
                Some(AudioConfig {
                    sample_rate: cfg.audio_rate,
                    channels: cfg.audio_channels,
                    initial_volume: cfg.audio_volume,
                    initial_muted: cfg.audio_muted,
                    enable_capture: cfg.audio_capture,
                })
            } else {
                None
            };
            let sync_kb = Arc::clone(&sync);
            let kb = Arc::new(
                GuesthouseBusPci::create_with_helpers(
                    GuesthouseBusPciConfig {
                        bdf: PciBdf::new(0, slot_plan.pvg_slot, 1),
                        run_dir: cfg.run_dir.clone(),
                        service_mask: bus_svc_mask,
                        fs: fs_cfg,
                        net: net_cfg,
                        audio: audio_cfg,
                        clock_offset: Some(Arc::new(move || sync_kb.vtimer_offset())),
                    },
                    cfg.net_helper_sock.as_deref(),
                    cfg.audio_helper_sock.as_deref(),
                    pci_irqs.for_device(PciBdf::new(0, slot_plan.pvg_slot, 1)),
                    Arc::clone(&stage2),
                )
                .map_err(|e| format!("create guesthouse-bus-pci: {e}"))?,
            );
            pci_bus.add_device(kb.clone())?;
            Some(kb)
        } else {
            None
        };

        // 9. Build lock-free MMIO router.
        let virtio_serial =
            crate::virtio::serial::attach(&cfg.virtio_serial, slot_plan.virtio_serial_bdf, |bdf, dev| {
                pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                    bdf,
                    dev,
                    Arc::clone(&mem),
                    pci_irqs.for_device(bdf),
                )))
            })?;
        let mut router_b = MmioRouter::builder();
        router_b
            .register(PFLASH0_BASE, PFLASH0_SIZE, pflash0.clone())
            .register(PFLASH1_BASE, PFLASH1_SIZE, pflash1.clone())
            .register(PL011_BASE, PL011_SIZE, pl011.clone())
            .register(PL031_BASE, PL031_SIZE, pl031)
            .register(FW_CFG_BASE, FW_CFG_SIZE, fw_cfg)
            .register(GED_BASE, GED_SIZE, ged.clone())
            .register(ipa_layout.pcie_ecam_base, ipa_layout.pcie_ecam_size, pci_bus.ecam_device())
            .register(PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, pci_bus.mmio32_device())
            .register(ipa_layout.pcie_mmio64_base, ipa_layout.pcie_mmio64_size, pci_bus.mmio64_device());
        if let Some(ref ag) = acpi_ged {
            router_b.register(ACPI_GED_BASE, ACPI_GED_SIZE, ag.clone());
        }
        if let Some(ref tpm) = tpm {
            tpm.register(&mut router_b);
        }
        let mmio = Arc::new(router_b.build().map_err(|e| format!("MmioRouter: {e}"))?);

        // 10. Write PID file before starting vCPUs/control server.
        let pid_file =
            cfg.resolved_pid_file().map(canonicalize_parent_for_unlink).map(PidFile::create).transpose()?;

        // 11. Spawn vCPU threads parked behind `start_guard` so control-socket bind and strict
        //     Seatbelt confinement finish strictly BEFORE guest instruction 0 executes.
        let phys = Arc::new(GuestPhysMap::new(Arc::clone(&mem), Some(Arc::clone(&pflash0))));
        let (vcpus, start_guard) = VcpuManager::spawn_with_sync_held(
            Arc::clone(&vm),
            VcpuRunConfig {
                num_vcpus: cfg.cpus,
                entry_pc: PFLASH0_BASE,
                boot_x0: DTB_GPA,
                tso: cfg.tso,
                require_tso: cfg.tso,
                parange_encoding: ipa_layout.parange_encoding,
                el2: cfg.nested,
            },
            phys,
            mmio,
            Arc::clone(&sync),
        )
        // Bound together, so that an early return drops `start_guard`, which lets the parked threads
        // go, before `vcpus`, which joins them.
        .map(|(vcpus, start_guard)| (Arc::new(vcpus), start_guard))?;

        // 12. Start quiescent `<run_dir>/vmm.sock` control server.
        let sandbox_report = Arc::new(OnceLock::new());
        let vmm_sock_path = cfg.resolved_vmm_sock().map(canonicalize_parent_for_unlink);
        let mut control = match vmm_sock_path.clone() {
            Some(sock) => {
                let control_target: Arc<dyn VmControlTarget> = Arc::new(MachineControlTarget {
                    vcpus: Arc::clone(&vcpus),
                    ram: Arc::clone(&mem),
                    ged: Arc::clone(&ged),
                    acpi_ged: acpi_ged.clone(),
                    pflash1: Arc::clone(&pflash1),
                    nvme_primary: nvme_primary.clone(),
                    nvme_extras: nvme_extras.clone(),
                    blk_devices: blk_devices.clone(),
                    ahci: ahci.clone(),
                    xhci: xhci.clone(),
                    usb_helper: usb_helper.clone(),
                    pvg_fwd: pvg_fwd.clone(),
                    guesthouse_bus: guesthouse_bus.clone(),
                    input: MachineInputRouter::with_xhci(
                        guesthouse_bus.clone(),
                        xhci.clone(),
                        Arc::clone(&pl011),
                    ),
                    mixer: Mutex::new((cfg.audio_volume, cfg.audio_muted)),
                    sandbox_report: Arc::clone(&sandbox_report),
                });
                Some(
                    ControlServer::start(sock, control_target)
                        .map_err(|e| format!("start ControlServer: {e}"))?,
                )
            }
            None => None,
        };

        // 12b. What is to be saved at the end, with its time limit from whenever that is asked for.
        let nvram = Arc::clone(&pflash1);
        let last_saves = last_saves(
            nvme_primary.iter().chain(&nvme_extras),
            &blk_devices,
            xhci.as_ref().and_then(|x| x.stick.as_ref()),
            move || nvram.sync(),
            tpm.as_ref().map(|tpm| Arc::clone(&tpm.device)),
        )?;
        vcpus.limit_the_end(Arc::clone(&last_saves));

        // 13. Install async-signal-safe SIGTERM/SIGINT handler via self-pipe (0 idle wakeups/s).
        let signalled = Arc::clone(&vcpus);
        let termination_signal = Arc::new(AtomicU8::new(0));
        let recorded_signal = Arc::clone(&termination_signal);
        let sig_guard = SignalWatcher::install(move |sig| end_for_signal(&signalled, &recorded_signal, sig));
        if sig_guard.is_none() {
            eprintln!("guesthouse-vmm: a SIGTERM will end the VM without its last saves");
        }

        // 13b. Enter strict `(deny default)` Seatbelt confinement if all active subsystems are
        //      sandbox-eligible, strictly BEFORE releasing vCPU 0 to execute guest code.
        let unlink_owned = collect_strict_unlink_paths(
            &cfg,
            bus_svc_mask,
            pid_file.as_ref().map(|file| file.path.as_path()),
            vmm_sock_path.as_deref(),
            camera_sock_path.as_deref(),
        );
        let unlink_refs: Vec<&Path> = unlink_owned.iter().map(PathBuf::as_path).collect();
        let sandbox_status =
            crate::sandbox::enter_strict_if_eligible_with_helpers(&cfg, helpers, &unlink_refs)?;
        let report = SandboxReport::from_status(&sandbox_status);
        let unlink_rules = match sandbox_status {
            SandboxStatus::Applied { unlink_rules } => Some(unlink_rules),
            _ => None,
        };
        eprintln!("{}", report.startup_log_line(unlink_rules));
        let _ = sandbox_report.set(report);

        // 14. Start the TPM (ARM64 UEFI does not initialize CRB/TIS) before releasing vCPUs, then
        //     block until guest powers off, resets, or host requests quit/signal.
        if let Some(ref tpm) = tpm {
            tpm.start_up();
        }
        if let Some(ref serial) = virtio_serial {
            serial.start_worker().map_err(|e| format!("start virtio-serial: {e}"))?;
        }
        start_guard.release();
        let exit_reason = vcpus.wait();

        // 15. Clean deterministic teardown order. Nothing here may wait for a disk that `last_saves` still
        //     waits for.
        last_saves.vcpus_have_ended();
        if let Some(ref mut cam) = camera_server {
            cam.shutdown();
        }
        drop(camera_server);
        if let Some(ref mut srv) = control {
            srv.shutdown();
        }
        drop(control);
        drop(serial_sock_guard);
        if let Some(ref serial) = virtio_serial {
            serial.shutdown();
        }
        drop(virtio_serial);
        ged.shutdown();
        if let Some(ref pvg) = pvg_fwd {
            pvg.begin_shutdown();
        }
        // Ends the process if something can't be saved, and leaves the PID file as a sign of it.
        last_saves.wait();
        // Not before, as a second SIGTERM would end the process with a flush under way.
        drop(sig_guard);
        pci_bus.reset_all();
        pl011.flush();

        // Keep `host.sock` open across slow Stage-2 unmap / `hv_vm_destroy()` so
        // `guesthouse-pvg-host` only observes EOF when the kernel reaps this process at exit.
        let pvg_exit_hold = pvg_fwd.as_ref().and_then(|p| p.defer_socket_close_for_exit());

        // Drop PCIe & platform devices (unmapping BAR 2/4 and joining helper threads) before unmapping RAM.
        drop(ahci);
        drop(xhci);
        drop(usb_helper);
        drop(nvme_extras);
        drop(nvme_primary);
        drop(blk_devices);
        drop(pvg_fwd);
        drop(guesthouse_bus);
        drop(pci_bus);
        drop(tpm);
        drop(acpi_ged);

        // Unmap Stage-2 RAM and ROM before dropping VM.
        let _ = pflash0.unmap_from_vm(&vm);
        let _ = mem.unmap_from_vm(&vm);

        if let Some(file) = pid_file {
            file.end(&exit_reason);
        }

        // Emit the signal termination marker strictly AFTER all teardown diagnostics (e.g. NVMe stats)
        // so it remains the final stderr line when exiting with status 0 on SIGTERM/SIGINT.
        let sig = termination_signal.load(Ordering::Acquire);
        if sig != 0 && matches!(exit_reason, ExitReason::Quit) {
            crate::os::write_stderr_line(&signal_line(sig));
        }

        std::mem::forget(pvg_exit_hold);
        Ok(exit_reason)
    }
}

/// Refuses a `--console-log` path that resolves to the same file as firmware or any attached disk/stick.
fn ensure_console_log_not_storage(console_path: &Path, cfg: &MachineConfig) -> Result<(), String> {
    let console_id = fs::metadata(console_path).ok().map(|m| (m.dev(), m.ino()));
    let console_canon = canonicalize_parent_for_unlink(console_path.to_path_buf());
    let mut storage_paths: Vec<(&str, &Path)> =
        vec![("--code", cfg.code_path.as_path()), ("--vars", cfg.vars_path.as_path())];
    for disk in &cfg.disks {
        if !disk.path.as_os_str().is_empty() {
            storage_paths.push(("--disk", disk.path.as_path()));
        }
    }
    if let Some(ref stick) = cfg.usb_stick {
        storage_paths.push(("--usb-stick", stick.as_path()));
    }
    for (flag, other) in storage_paths {
        if other.as_os_str().is_empty() {
            continue;
        }
        let same_inode =
            console_id.is_some() && fs::metadata(other).ok().map(|m| (m.dev(), m.ino())) == console_id;
        let same_path = canonicalize_parent_for_unlink(other.to_path_buf()) == console_canon;
        if same_inode || same_path {
            return Err(format!(
                "open console log: {} aliases {flag} {}",
                console_path.display(),
                other.display()
            ));
        }
    }
    Ok(())
}

/// What this machine saves when it ends, all at once and within one time limit: its disks, its firmware's
/// variables, and its TPM.
fn last_saves<'a>(
    nvme: impl Iterator<Item = &'a Arc<NvmePci>>,
    virtio: &[Arc<VirtioBlkDevice>],
    stick: Option<&Arc<StickImage>>,
    nvram: impl FnOnce() -> io::Result<()> + Send + 'static,
    tpm: Option<Arc<dyn TpmDevice>>,
) -> Result<Arc<LastSaves>, String> {
    LastSaves::new(what_to_save(nvme, virtio, stick, nvram, tpm))
        .map_err(|e| format!("start the watch over the last flushes: {e}"))
}

fn what_to_save<'a>(
    nvme: impl Iterator<Item = &'a Arc<NvmePci>>,
    virtio: &[Arc<VirtioBlkDevice>],
    stick: Option<&Arc<StickImage>>,
    nvram: impl FnOnce() -> io::Result<()> + Send + 'static,
    tpm: Option<Arc<dyn TpmDevice>>,
) -> Vec<Save> {
    // One that fails says why at once. That it is missing is said at the end.
    let flushed = |what: &'static str, flush: io::Result<()>| {
        flush
            .inspect_err(|err| {
                crate::os::write_stderr_line(&format!(
                    "guesthouse-vmm: the last flush of the {what} failed: {err}"
                ));
            })
            .is_ok()
    };
    let mut saves: Vec<Save> = Vec::new();
    for (index, disk) in nvme.enumerate() {
        let disk = Arc::clone(disk);
        saves.push((format!("NVMe disk {index}"), Box::new(move || disk.shutdown())));
    }
    for (index, disk) in virtio.iter().enumerate() {
        let disk = Arc::clone(disk);
        saves.push((format!("virtio disk {index}"), Box::new(move || disk.shutdown())));
    }
    if let Some(stick) = stick.cloned() {
        saves.push(("USB stick".into(), Box::new(move || stick.save())));
    }
    saves.push(("NVRAM".into(), Box::new(move || flushed("NVRAM", nvram()))));
    if let Some(tpm) = tpm {
        saves.push(("TPM".into(), Box::new(move || tpm.shutdown())));
    }
    saves
}

mod files;
#[cfg(test)]
use files::MAX_FW_CFG_FILE_BYTES;
use files::{PidFile, canonicalize_parent_for_unlink, read_fw_cfg_file};

fn collect_strict_unlink_paths(
    cfg: &MachineConfig,
    bus_svc_mask: u32,
    pid_file: Option<&Path>,
    vmm_sock: Option<&Path>,
    camera_sock: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = pid_file {
        paths.push(p.to_path_buf());
    }
    if let Some(p) = vmm_sock {
        paths.push(p.to_path_buf());
    }
    if let Some(p) = camera_sock {
        paths.push(p.to_path_buf());
    }
    if let Some(ref p) = cfg.serial_sock {
        paths.push(p.clone());
    }
    paths.extend(cfg.virtio_serial.socket_paths().map(Path::to_path_buf));
    if !cfg.run_dir.as_os_str().is_empty() {
        if (bus_svc_mask & GH_BUS_HOST_SVC_INPUT) != 0 {
            paths.push(cfg.run_dir.join(GH_INPUT_SHM_FILE));
            paths.push(cfg.run_dir.join(GH_INPUT_WAKE_FILE));
        }
        if (bus_svc_mask & GH_BUS_HOST_SVC_STREAM) != 0 {
            paths.push(cfg.run_dir.join(GH_STREAM_SHM_FILE));
            paths.push(cfg.run_dir.join(GH_STREAM_WAKE_FILE));
            paths.push(cfg.run_dir.join(GH_DROP_SPACE_WAKE_FILE));
            paths.push(cfg.run_dir.join(GH_STREAM_AGENT_SOCK));
            paths.push(cfg.run_dir.join(GH_STREAM_CLIP_SOCK));
            paths.push(cfg.run_dir.join(GH_STREAM_APPS_SOCK));
            paths.push(cfg.run_dir.join(GH_STREAM_SHARE_SOCK));
            paths.push(cfg.run_dir.join(GH_STREAM_VDEC_SOCK));
        }
    }
    paths
}

#[cfg(test)]
mod tests;

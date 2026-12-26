// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The machine of a Linux host: the parts every host has, and between them the devices only this one has.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_q35_platform(
    cfg: &MachineConfig,
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqChip>,
    stage2: Arc<dyn Stage2Mapper>,
    ioevent: Arc<dyn IoeventRegistry>,
    clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
    on_poweroff: Arc<dyn Fn() + Send + Sync>,
    on_reset: Arc<dyn Fn() + Send + Sync>,
    ramfb_sink: Option<Arc<dyn RamFbFrameSink>>,
    ovmf_vars: Option<(u64, u64, Arc<X86PFlash>)>,
    with_userspace_pit: bool,
    smm_enabled: bool,
    smm_mem_ctrl: Arc<dyn SmmMemoryController>,
    smi_injector: Arc<dyn SmiInjector>,
    hyperv_deps: Q35HypervPlatformDeps,
) -> Result<AssembledQ35Platform, String> {
    if cfg.ipa_bits.is_some() {
        return Err(crate::machine::IPA_BITS_ON_KVM.to_string());
    }
    if cfg.guesthouse_bus.is_some() && cfg.pvg_slot == 31 {
        return Err("--pvg-slot 31 (0x1f) is reserved for Q35 ICH9 LPC bridge".to_string());
    }
    if smm_enabled && (cfg.nvfwd_sock.is_some() || cfg.virgl_sock.is_some()) {
        return Err(
            "SMM cannot be enabled with out-of-process GPU workers (--nvfwd-sock / --virgl-sock) because they map the shared guest RAM memfd directly without dynamic SMRAM revocation"
                .to_string(),
        );
    }

    let plan = Q35Plan::new(cfg, &mem, smm_enabled, hyperv_deps.ovmf_gpa_limit)?;
    let mmio64_size = plan.acpi.pci_mmio64_size;
    if cfg.nvfwd_sock.is_some() {
        let required_mmio64 = (128u64 << 30).max(cfg.nvfwd_win_bytes());
        if mmio64_size < required_mmio64 {
            return Err(format!(
                "Q35 PCI MMIO64 window ({} GiB) is too small for --nvfwd-sock (need at least {} GiB)",
                mmio64_size >> 30,
                required_mmio64 >> 30
            ));
        }
    }
    if cfg.virgl_sock.is_some() && mmio64_size < cfg.virgl_hostmem_bytes() {
        return Err(format!(
            "Q35 PCI MMIO64 window ({} MiB) is too small for --virgl-hostmem-mb {}",
            mmio64_size >> 20,
            cfg.virgl_hostmem_mb
        ));
    }
    let low_ram = plan.acpi.low_ram_size;
    let smm = smm_enabled.then(|| Arc::new(SmmCoordinator::new(smm_mem_ctrl, smi_injector, low_ram)));
    let q35 = Q35Builder::new(cfg, Arc::clone(&mem), Arc::clone(&irq), plan, smm)?;
    let Q35Plan { slots: slot_plan, acpi: acpi_cfg, mmio64_window, gpupv_arena: gpupv_arena_bounds, .. } =
        &q35.plan;
    let (pci_bus, pci_irqs) = (Arc::clone(&q35.pci_bus), Arc::clone(&q35.pci_irqs));

    let sound = match (slot_plan.sound_bdf, &cfg.sound_sock) {
        (Some(bdf), Some(path)) => {
            let link = SoundLink::connect(path).map_err(|e| format!("connect --sound-sock: {e}"))?;
            let intx_intid = GSI_PCIE_INTA + (u32::from(bdf.dev) % 4);
            let card = HdaConfig { bdf, intx_intid, has_microphone: cfg.sound_microphone };
            let card = HdaPci::new(&card, Arc::clone(&mem), pci_irqs.for_device(bdf), Arc::new(link));
            // Its thread waits for the jail: see `start_gpu_workers`.
            let card = Arc::new(card);
            pci_bus.add_device(card.clone())?;
            Some(card)
        }
        _ => None,
    };

    // 6. Optional Guesthouse-Bus PCIe hub (`00:<pvg_slot>.1`) with KVM `ioeventfd` doorbell binding.
    let bus_svc_mask = match cfg.guesthouse_bus.as_deref() {
        Some(spec) => parse_guesthouse_bus_services(spec)?,
        None => 0,
    };
    let guesthouse_bus = if cfg.guesthouse_bus.is_some() {
        pci_bus.add_device(Arc::new(PciDummyFunc0::new(0, slot_plan.pvg_slot)))?;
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
        let net_cfg = if (bus_svc_mask & GH_BUS_HOST_SVC_NET) != 0 {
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
        let kb = Arc::new(
            GuesthouseBusPci::create_deferred_with_helpers(
                GuesthouseBusPciConfig {
                    bdf: PciBdf::new(0, slot_plan.pvg_slot, 1),
                    run_dir: cfg.run_dir.clone(),
                    service_mask: bus_svc_mask,
                    fs: fs_cfg,
                    net: net_cfg,
                    audio: audio_cfg,
                    clock_offset: Some(Arc::clone(&clock_offset)),
                },
                cfg.net_helper_sock.as_deref(),
                cfg.audio_helper_sock.as_deref(),
                Arc::clone(&irq),
                Arc::clone(&stage2),
            )
            .map_err(|e| format!("create guesthouse-bus-pci: {e}"))?
            .with_ioevent(Arc::clone(&ioevent)),
        );
        pci_bus.add_device(kb.clone())?;
        Some(kb)
    } else {
        None
    };

    // 6a. Network cards beside that hub.
    let net_cards =
        net_cards::add_virtio(cfg, slot_plan, &pci_bus, &mem, |bdf| pci_irqs.for_device(bdf), &ioevent)?;
    let link_irq = |_| Arc::clone(&irq);
    let link_bus =
        net_cards::add_bus_link(cfg, slot_plan, &pci_bus, clock_offset, link_irq, &stage2, &ioevent)?;

    // 6b. Optional Hyper-V VMBus bridge, `HvTimeSync`, GPU-PV IOMEM window, GPU-PV VMBus channels,
    //     and `gpupv-render` synthetic PCIe device — ALL deferred with zero worker threads pre-jail!
    let mut vmbus: Option<Arc<VmbusBridge>> = None;
    let mut netvsp = Vec::new();
    let mut hvsock = None;
    let mut timesync: Option<Arc<HvTimeSync>> = None;
    let mut gpupv_window: Option<Arc<GpupvIomemWindow>> = None;
    let mut gpupv_global: Option<Arc<GpupvChannelDevice>> = None;
    let mut gpupv_vgpu: Option<Arc<GpupvChannelDevice>> = None;
    let mut gpupv_render: Option<Arc<GpupvRenderPci>> = None;
    let gpupv_error: Arc<OnceLock<String>> = Arc::new(OnceLock::new());

    if let Some(ref vmbus_acpi) = acpi_cfg.vmbus {
        let synic: Arc<dyn SynicBackend> = hyperv_deps.synic.unwrap_or_else(|| Arc::new(NoopSynicBackend));
        let bridge = VmbusBridge::new(
            Arc::clone(&mem),
            synic,
            vmbus_acpi.irq,
            vmbus_acpi.mmio_base,
            vmbus_acpi.mmio_size,
        )
        .map_err(|e| format!("create VmbusBridge: {e}"))?;

        let ts = HvTimeSync::new(Arc::clone(&hyperv_deps.vm_clock), Arc::clone(&hyperv_deps.is_paused));
        bridge
            .register_device(Arc::clone(&ts) as Arc<dyn VmbusDevice>)
            .map_err(|e| format!("register hv-timesync on VMBus: {e}"))?;

        if let (Some(global_sock), Some(vgpu_sock)) =
            (cfg.gpupv_global_sock.as_ref(), cfg.gpupv_vgpu_sock.as_ref())
        {
            let window = match hyperv_deps.gpupv_iomem_fd {
                Some(window_fd) => {
                    let window_size = usize::try_from(vmbus_acpi.mmio_size)
                        .map_err(|_| "VMBus MMIO window size overflows usize".to_string())?;
                    let arena_bounds = gpupv_arena_bounds
                        .clone()
                        .ok_or_else(|| "GPU-PV arena bounds unavailable".to_string())?;
                    Some(
                        GpupvIomemWindow::with_arena_bounds(
                            window_fd,
                            vmbus_acpi.mmio_base,
                            window_size,
                            arena_bounds,
                            Arc::clone(&stage2),
                        )
                        .map_err(|e| format!("init GPU-PV IOMEM window: {e}"))?,
                    )
                }
                None => None,
            };

            let vgpu_guid = match cfg.gpupv_vgpu_guid.as_deref() {
                Some(raw) => {
                    VmbusGuid::parse(raw).map_err(|e| format!("invalid --gpupv-vgpu-guid '{raw}': {e}"))?
                }
                None => GPUPV_VGPU_INSTANCE_GUID,
            };

            let global_cfg = GpupvChannelConfig::global(global_sock.clone());
            let mut vgpu_cfg = GpupvChannelConfig::vgpu(vgpu_sock.clone());
            vgpu_cfg.instance_guid = vgpu_guid;

            let global_dev = GpupvChannelDevice::connect_deferred(global_cfg, window.clone())
                .map_err(|e| format!("connect --gpupv-global-sock {}: {e}", global_sock.display()))?;
            let vgpu_dev = GpupvChannelDevice::connect_deferred(vgpu_cfg, window.clone())
                .map_err(|e| format!("connect --gpupv-vgpu-sock {}: {e}", vgpu_sock.display()))?;
            for dev in [&global_dev, &vgpu_dev] {
                let slot = Arc::clone(&gpupv_error);
                dev.set_on_daemon_lost(Arc::new(move |msg| {
                    let _ = slot.set(msg);
                }));
            }

            bridge
                .register_device(Arc::clone(&global_dev) as Arc<dyn VmbusDevice>)
                .map_err(|e| format!("register gpupv-global on VMBus: {e}"))?;
            bridge
                .register_device(Arc::clone(&vgpu_dev) as Arc<dyn VmbusDevice>)
                .map_err(|e| format!("register gpupv-vgpu on VMBus: {e}"))?;

            let render_bdf =
                slot_plan.gpupv_render_bdf.expect("gpupv_render_bdf allocated when GPU-PV is enabled");
            let render_dev = Arc::new(GpupvRenderPci::new(GpupvRenderConfig {
                bdf: render_bdf,
                vendor_id: cfg.gpupv_render_vendor.unwrap_or(GPUPV_RENDER_DEFAULT_VENDOR_ID),
                device_id: cfg.gpupv_render_device.unwrap_or(GPUPV_RENDER_DEFAULT_DEVICE_ID),
                luid: cfg.gpupv_render_luid.unwrap_or(GPUPV_RENDER_DEFAULT_LUID),
                version: cfg.gpupv_render_version.unwrap_or(GPUPV_RENDER_DEFAULT_VERSION),
                hostcaps: cfg.gpupv_render_hostcaps.unwrap_or(GPUPV_RENDER_DEFAULT_HOSTCAPS),
                instance_guid: vgpu_guid,
            }));
            pci_bus.add_device(render_dev.clone())?;

            gpupv_window = window;
            gpupv_global = Some(global_dev);
            gpupv_vgpu = Some(vgpu_dev);
            gpupv_render = Some(render_dev);
        }

        netvsp = net_cards::netvsp::attach(cfg, &bridge)?;
        if cfg.hvsock {
            hvsock = Some(hvsock::Hub::bind(&cfg.run_dir, bridge.clone())?);
        }
        vmbus = Some(bridge);
        timesync = Some(ts);
    }

    // 6c. Optional Linux out-of-process GPU proxies (`nvfwd` for NVIDIA, `virtio-gpu` for
    //     AMD/Intel) — connected deferred with zero worker threads pre-jail!
    if cfg.nvfwd_sock.is_some() || cfg.virgl_sock.is_some() {
        mem.mark_shared_with_external_worker()
            .map_err(|e| format!("share guest RAM memfd with out-of-process GPU worker: {e}"))?;
    }
    let nvfwd = if let Some(ref sock) = cfg.nvfwd_sock {
        let bdf = slot_plan.nvfwd_bdf.expect("nvfwd_bdf allocated when --nvfwd-sock is set");
        let mut nvfwd_cfg = NvfwdProxyConfig::new(bdf, sock.clone());
        nvfwd_cfg.win_size = cfg.nvfwd_win_bytes();
        let dev = NvfwdProxyPci::connect_deferred(
            nvfwd_cfg,
            Arc::clone(&mem),
            Arc::clone(&irq),
            Arc::clone(&stage2),
        )
        .map_err(|e| format!("connect --nvfwd-sock {}: {e}", sock.display()))?;
        pci_bus.add_device(dev.clone())?;
        Some(dev)
    } else {
        None
    };

    let virtio_gpu = if let Some(ref sock) = cfg.virgl_sock {
        let bdf = slot_plan.virtio_gpu_bdf.expect("virtio_gpu_bdf allocated when --virgl-sock is set");
        let mut gpu_cfg = VirtioGpuConfig::new(sock.clone());
        gpu_cfg.hostmem_size = cfg.virgl_hostmem_bytes();
        gpu_cfg.width = cfg.virgl_width;
        gpu_cfg.height = cfg.virgl_height;
        let dev = VirtioGpuDevice::connect_deferred(gpu_cfg, Arc::clone(&mem), Arc::clone(&stage2))
            .map_err(|e| format!("connect --virgl-sock {}: {e}", sock.display()))?;
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(
            bdf,
            dev.clone(),
            Arc::clone(&mem),
            pci_irqs.for_device(bdf),
        )))?;
        Some(dev)
    } else {
        None
    };

    let virtio_serial = serial::attach(&cfg.virtio_serial, slot_plan.virtio_serial_bdf, |bdf, dev| {
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(bdf, dev, mem.clone(), pci_irqs.for_device(bdf))))
    })?;

    // 6d. Optional VFIO / iommufd PCI passthrough devices (guest RAM only mapped for DMA;
    //     GPU-PV gpio/VMBus IOMEM aperture, GPU-PV arena, and PCI MMIO windows explicitly excluded).
    let mut vfio_devices = Vec::new();
    if let Some(vfio_deps) = hyperv_deps.vfio {
        let mut excluded = vec![
            X86_PCIE_MMIO32_BASE..X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE,
            mmio64_window.0..mmio64_window.0 + mmio64_window.1,
        ];
        if let Some(ref vmbus_acpi) = acpi_cfg.vmbus {
            excluded.push(vmbus_acpi.mmio_base..vmbus_acpi.mmio_base + vmbus_acpi.mmio_size);
        }
        if let Some(arena) = gpupv_arena_bounds {
            excluded.push(arena.clone());
        }
        let container = Arc::new(
            IommufdContainer::from_fd(vfio_deps.iommufd)
                .map_err(|e| format!("init --iommufd container: {e}"))?,
        );
        container.map_guest_ram(&mem, &excluded).map_err(|e| format!("map guest RAM into iommufd: {e}"))?;
        for (idx, (dev_fd, &bdf)) in vfio_deps.device_fds.into_iter().zip(&slot_plan.vfio_bdfs).enumerate() {
            let intx_gsi = GSI_PCIE_INTA + (u32::from(bdf.dev) % 4);
            let dev = Arc::new(
                VfioPciDevice::attach(
                    bdf,
                    dev_fd,
                    Arc::clone(&container),
                    intx_gsi,
                    Arc::clone(&stage2),
                    Arc::clone(&vfio_deps.irq_backend),
                )
                .map_err(|e| format!("attach --vfio-fd #{idx}: {e}"))?,
            );
            pci_bus.add_device(dev.clone())?;
            vfio_devices.push(dev);
        }
    }

    let board = q35.finish(Q35Host {
        vm_clock: hyperv_deps.vm_clock,
        on_poweroff,
        on_reset,
        ramfb_sink,
        ovmf_vars,
        with_userspace_pit,
        pit: None,
        io_apic: None,
    })?;
    Ok(AssembledQ35Platform {
        board,
        sound,
        guesthouse_bus,
        net_cards,
        netvsp,
        hvsock,
        link_bus,
        vmbus,
        timesync,
        gpupv_window,
        gpupv_global,
        gpupv_vgpu,
        gpupv_error,
        gpupv_render,
        nvfwd,
        virtio_gpu,
        virtio_serial,
        _vfio_devices: vfio_devices,
    })
}

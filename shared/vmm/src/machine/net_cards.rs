// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A Linux host's network cards beside the first Guesthouse-Bus hub: virtio cards for a guest without Guesthouse-Net,
//! and the private link's card, which is of the same make as the first one.

#[cfg(target_arch = "x86_64")]
pub(super) mod netvsp;

use std::sync::Arc;

use super::{MachineConfig, PciSlotPlan};
use crate::mem::GuestMemory;
use crate::pci::{GuesthouseBusPci, PciBdf, PciBus};
use crate::traits::{IoeventRegistry, IrqChip, Stage2Mapper};
use crate::virtio::{HelperNetCard, VirtioPciDevice};

/// Rejects `--hostfwd` / `--net-guestfwd` when Linux has no in-process network that would apply them.
/// When an external net helper is used, the helper owns all forwards; without a helper, only in-process
/// Guesthouse-Net (`--guesthouse-bus ...+net`) binds them.
fn check_unused_forwards(cfg: &MachineConfig) -> Result<(), String> {
    if cfg.hostfwds.is_empty() && cfg.net_guestfwds.is_empty() {
        return Ok(());
    }
    if cfg.bus_net_active() && cfg.net_helper_sock.is_none() {
        return Ok(());
    }
    let (vmm_flag, helper_flag) =
        if !cfg.hostfwds.is_empty() { ("--hostfwd", "--hostfwd") } else { ("--net-guestfwd", "--guestfwd") };
    if cfg.no_net {
        return Err(format!("{vmm_flag} conflicts with --no-net 1"));
    }
    if let Some(helper_sock_flag) = cfg
        .net_helper_sock
        .as_ref()
        .map(|_| "--net-helper-sock")
        .or_else(|| cfg.link_net_helper_sock.as_ref().map(|_| "--link-net-helper-sock"))
    {
        return Err(format!(
            "{vmm_flag} is ignored with {helper_sock_flag}; pass {helper_flag} to guesthouse-bus-helper net-helper instead"
        ));
    }
    if cfg.require_sandbox {
        return Err(format!(
            "{vmm_flag} has no network to attach to: pass {helper_flag} to guesthouse-bus-helper net-helper and connect it with --net-helper-sock"
        ));
    }
    Err(format!(
        "{vmm_flag} has no network to attach to: pass {helper_flag} to guesthouse-bus-helper net-helper (with --net-helper-sock), or enable in-process Guesthouse-Net (--guesthouse-bus net --run-dir <dir> without --net-helper-sock), which runs the VMM without its sandbox"
    ))
}

/// Puts the virtio cards the machine is to have on the bus, each connected to its own net helper. Their
/// threads are started with [`start`].
pub(super) fn add_virtio(
    cfg: &MachineConfig,
    slots: &PciSlotPlan,
    bus: &PciBus,
    mem: &Arc<GuestMemory>,
    irq_of: impl Fn(PciBdf) -> Arc<dyn IrqChip>,
    ioevent: &Arc<dyn IoeventRegistry>,
) -> Result<Vec<Arc<HelperNetCard>>, String> {
    check_unused_forwards(cfg)?;
    if cfg.bus_net_active() || cfg.net_card == crate::machine::NetCard::HyperV {
        return Ok(Vec::new());
    }
    let first = (slots.net_bdf, &cfg.net_helper_sock, Some(cfg.mac), "--net-helper-sock");
    let link = (slots.link_net_bdf, &cfg.link_net_helper_sock, cfg.link_net_mac, "--link-net-helper-sock");
    let mut cards = Vec::new();
    for (bdf, helper, mac, flag) in [first, link] {
        let (Some(bdf), Some(helper), Some(mac)) = (bdf, helper, mac) else { continue };
        let card = HelperNetCard::connect(&cfg.run_dir, helper, mac, cfg.mtu, cfg.net_host_loopback)
            .map_err(|e| format!("connect {flag} {}: {e}", helper.display()))?;
        let card = Arc::new(card);
        let device = VirtioPciDevice::new(bdf, card.clone(), Arc::clone(mem), irq_of(bdf))
            .with_ioevent(Arc::clone(ioevent));
        bus.add_device(Arc::new(device))?;
        cards.push(card);
    }
    Ok(cards)
}

pub(super) fn start(cards: &[Arc<HelperNetCard>]) -> std::io::Result<()> {
    cards.iter().try_for_each(|card| card.start_worker())
}

/// The private link of a guest with Guesthouse-Net: a second hub with nothing but a network card.
pub(super) fn add_bus_link(
    cfg: &MachineConfig,
    slots: &PciSlotPlan,
    bus: &PciBus,
    clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
    irq_of: impl Fn(PciBdf) -> Arc<dyn IrqChip>,
    stage2: &Arc<dyn Stage2Mapper>,
    ioevent: &Arc<dyn IoeventRegistry>,
) -> Result<Option<Arc<GuesthouseBusPci>>, String> {
    let link = (slots.link_net_bdf, &cfg.link_net_helper_sock, cfg.link_net_mac);
    let (true, (Some(bdf), Some(helper), Some(mac))) = (cfg.bus_net_active(), link) else {
        return Ok(None);
    };
    let hub = GuesthouseBusPci::create_private_link(
        bdf,
        cfg.run_dir.clone(),
        mac,
        helper,
        clock_offset,
        irq_of(bdf),
        Arc::clone(stage2),
    )
    .map_err(|e| format!("create private link: {e}"))?;
    let hub = Arc::new(hub.with_ioevent(Arc::clone(ioevent)));
    bus.add_device(hub.clone())?;
    Ok(Some(hub))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::FakeIrqSink;
    use crate::layout::{RAM_BASE, host_page_size};
    use guesthouse_bus_host::{NetConfig, NetHelperConfig, NetHelperServer};
    use std::path::{Path, PathBuf};

    const LINK_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x67, 0x68, 0x01];
    /// `1af4:1041` as the first four bytes of a function's config space.
    const VIRTIO_NET: u64 = 0x1041_1af4;

    fn helper(folder: &Path, name: &str) -> (NetHelperServer, PathBuf) {
        let socket_path = folder.join(name);
        let config = NetHelperConfig {
            socket_path: socket_path.clone(),
            net: NetConfig::default(),
            bridge_interface: None,
        };
        (NetHelperServer::start(config).unwrap(), socket_path)
    }

    fn cards_of(cfg: &MachineConfig) -> (PciSlotPlan, PciBus, usize) {
        let slots = PciSlotPlan::from_config(cfg).unwrap();
        let bus = PciBus::new();
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
        let ioevent: Arc<dyn IoeventRegistry> = Arc::new(crate::traits::FakeIoeventRegistry::new());
        let cards = add_virtio(cfg, &slots, &bus, &mem, |_| Arc::new(FakeIrqSink::new()), &ioevent).unwrap();
        start(&cards).unwrap();
        (slots, bus, cards.len())
    }

    #[test]
    fn a_guest_without_bus_net_has_virtio_cards_and_nothing_else_moves_for_them() {
        let folder = tempfile::tempdir().unwrap();
        let (_first, first) = helper(folder.path(), "first.sock");
        let (_link, link) = helper(folder.path(), "link.sock");
        let bus = MachineConfig {
            run_dir: folder.path().to_path_buf(),
            code_path: "/fw/OVMF_CODE.fd".into(),
            vars_path: "/fw/OVMF_VARS.fd".into(),
            guesthouse_bus: Some("input+stream+net".into()),
            net_helper_sock: Some(first),
            link_net_helper_sock: Some(link),
            link_net_mac: Some(LINK_MAC),
            xhci: Some(true),
            ..MachineConfig::default()
        };
        let virtio = MachineConfig { guesthouse_bus: Some("input+stream".into()), ..bus.clone() };
        virtio.validate().unwrap();

        let (with_bus_net, _, cards) = cards_of(&bus);
        assert_eq!(cards, 0, "a guest gets no card of either make beside the other");
        let (slots, bus, cards) = cards_of(&virtio);
        assert_eq!(cards, 2);
        for (bdf, slot) in [(slots.net_bdf, 1), (slots.link_net_bdf, 0x1e)] {
            assert_eq!(bdf, Some(PciBdf::new(0, slot, 0)));
            assert_eq!(bus.config_read(bdf.unwrap(), 0, 4), VIRTIO_NET);
        }
        assert_eq!(PciSlotPlan { net_bdf: None, ..slots }, with_bus_net);
    }

    #[test]
    fn no_card_is_made_up_for_a_guest_without_a_helper_or_a_network() {
        let folder = tempfile::tempdir().unwrap();
        let (_first, first) = helper(folder.path(), "first.sock");
        let without = MachineConfig { run_dir: folder.path().to_path_buf(), ..MachineConfig::default() };
        assert_eq!(cards_of(&without).2, 0);
        let off = MachineConfig { no_net: true, net_helper_sock: Some(first), ..without };
        assert_eq!(cards_of(&off).2, 0);
    }

    #[test]
    fn a_helper_that_is_not_there_stops_the_start() {
        let cfg =
            MachineConfig { net_helper_sock: Some("/nowhere/net.sock".into()), ..MachineConfig::default() };
        let slots = PciSlotPlan::from_config(&cfg).unwrap();
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
        let ioevent: Arc<dyn IoeventRegistry> = Arc::new(crate::traits::FakeIoeventRegistry::new());
        let refused =
            add_virtio(&cfg, &slots, &PciBus::new(), &mem, |_| Arc::new(FakeIrqSink::new()), &ioevent);
        let Err(why) = refused else { panic!("the machine would start without its network") };
        assert!(why.contains("--net-helper-sock /nowhere/net.sock"), "{why}");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn netvsp_puts_both_cards_on_vmbus_without_a_gpu_or_pci_network_slots() {
        use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
        use crate::devices::vmbus::VmbusDevice;
        use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
        use crate::mem::FakeStage2Mapper;
        use crate::traits::FakeIoeventRegistry;

        let folder = tempfile::tempdir().unwrap();
        let (_first, first) = helper(folder.path(), "first.sock");
        let (_link, link) = helper(folder.path(), "link.sock");
        let cfg = MachineConfig {
            run_dir: folder.path().to_path_buf(),
            code_path: folder.path().join("code.fd"),
            vars_path: folder.path().join("vars.fd"),
            net_helper_sock: Some(first),
            link_net_helper_sock: Some(link),
            link_net_mac: Some(LINK_MAC),
            net_card: crate::machine::NetCard::HyperV,
            ..MachineConfig::default()
        };
        std::fs::write(&cfg.code_path, vec![0x90; 64 * 1024]).unwrap();
        std::fs::write(&cfg.vars_path, vec![0xff; 32 * 1024]).unwrap();
        cfg.validate().unwrap();
        let platform = assemble_q35_platform(
            &cfg,
            Arc::new(GuestMemory::new_split(0, 3 << 30, 4 << 30, 16 << 20).unwrap()),
            Arc::new(FakeIrqSink::new()),
            Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48)),
            Arc::new(FakeIoeventRegistry::new()),
            Arc::new(|| 0),
            Arc::new(|| {}),
            Arc::new(|| {}),
            None,
            None,
            false,
            false,
            Arc::new(NoopSmmMemoryController),
            Arc::new(NoopSmiInjector),
            Q35HypervPlatformDeps::for_test(None),
        )
        .unwrap();
        assert!(platform.acpi_cfg.vmbus.is_some());
        assert!(platform.gpupv_global.is_none());
        assert!(platform.net_cards.is_empty());
        assert!(platform.slot_plan.net_bdf.is_none() && platform.slot_plan.link_net_bdf.is_none());
        assert_eq!(platform.netvsp.len(), 2);
        let id = |i: usize| platform.netvsp[i].device().config().instance_id;
        assert_ne!(id(0), id(1));
        platform.start_hyperv_workers().unwrap();
        platform.shutdown_hyperv_devices();
    }

    #[test]
    fn unused_forwards_are_refused_and_in_process_bus_net_keeps_them() {
        use guesthouse_bus_host::{NetGuestFwd, NetHostFwd};
        use std::net::Ipv4Addr;

        let folder = tempfile::tempdir().unwrap();
        let (_first, first) = helper(folder.path(), "first.sock");
        let (_link, link) = helper(folder.path(), "link.sock");
        let hostfwd = vec![NetHostFwd { host_port: 2222, guest_port: 22, udp: false }];
        let guestfwd = vec![NetGuestFwd {
            guest_ipv4: Ipv4Addr::new(10, 0, 2, 4).to_bits(),
            guest_port: 80,
            unix_path: folder.path().join("share.sock"),
        }];
        let base = MachineConfig { run_dir: folder.path().to_path_buf(), ..MachineConfig::default() };

        let try_add = |cfg: &MachineConfig| -> Result<usize, String> {
            let slots = PciSlotPlan::from_config(cfg).unwrap();
            let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
            let ioevent: Arc<dyn IoeventRegistry> = Arc::new(crate::traits::FakeIoeventRegistry::new());
            add_virtio(cfg, &slots, &PciBus::new(), &mem, |_| Arc::new(FakeIrqSink::new()), &ioevent)
                .map(|cards| cards.len())
        };

        // 1. Standalone with neither helper nor in-process bus-net -> rejected for both flags.
        let err = try_add(&MachineConfig { hostfwds: hostfwd.clone(), ..base.clone() }).unwrap_err();
        assert!(err.contains("--hostfwd") && err.contains("guesthouse-bus-helper net-helper"), "{err}");
        let err = try_add(&MachineConfig { net_guestfwds: guestfwd.clone(), ..base.clone() }).unwrap_err();
        assert!(err.contains("--net-guestfwd") && err.contains("--guestfwd"), "{err}");

        // 2. With --require-sandbox 1 and no network, do not suggest in-process Guesthouse-Net.
        let err =
            try_add(&MachineConfig { hostfwds: hostfwd.clone(), require_sandbox: true, ..base.clone() })
                .unwrap_err();
        assert!(err.contains("--net-helper-sock") && !err.contains("in-process"), "{err}");

        // 3. With --no-net 1 -> rejected as conflicting with --no-net 1.
        let err =
            try_add(&MachineConfig { no_net: true, hostfwds: hostfwd.clone(), ..base.clone() }).unwrap_err();
        assert!(err.contains("--no-net 1"), "{err}");
        let err = try_add(&MachineConfig { no_net: true, net_guestfwds: guestfwd.clone(), ..base.clone() })
            .unwrap_err();
        assert!(err.contains("--no-net 1"), "{err}");

        // 4. With an external net helper -> rejected for VirtIO, Guesthouse-Net, and Hyper-V cards.
        for cfg in [
            MachineConfig { net_helper_sock: Some(first.clone()), hostfwds: hostfwd.clone(), ..base.clone() },
            MachineConfig {
                net_helper_sock: Some(first.clone()),
                guesthouse_bus: Some("input+stream+net".into()),
                hostfwds: hostfwd.clone(),
                ..base.clone()
            },
            MachineConfig {
                net_helper_sock: Some(first.clone()),
                net_card: crate::machine::NetCard::HyperV,
                hostfwds: hostfwd.clone(),
                ..base.clone()
            },
        ] {
            let err = try_add(&cfg).unwrap_err();
            assert!(
                err.contains("--hostfwd") && err.contains("--net-helper-sock") && err.contains("net-helper"),
                "{err}"
            );
        }
        let err = try_add(&MachineConfig {
            net_helper_sock: Some(first.clone()),
            net_guestfwds: guestfwd.clone(),
            ..base.clone()
        })
        .unwrap_err();
        assert!(err.contains("--net-guestfwd") && err.contains("--guestfwd"), "{err}");

        // 5. Link helper without primary helper or in-process bus-net -> rejected naming --link-net-helper-sock.
        let err = try_add(&MachineConfig {
            link_net_helper_sock: Some(link),
            link_net_mac: Some(LINK_MAC),
            hostfwds: hostfwd.clone(),
            ..base.clone()
        })
        .unwrap_err();
        assert!(err.contains("--link-net-helper-sock"), "{err}");

        // 6. In-process Guesthouse-Net without an external helper genuinely uses both flags.
        let in_process = MachineConfig {
            guesthouse_bus: Some("input+stream+net".into()),
            hostfwds: hostfwd,
            net_guestfwds: guestfwd,
            ..base
        };
        assert_eq!(try_add(&in_process).unwrap(), 0);
    }
}

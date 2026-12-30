//! Which network card a native machine's guest gets. It's one card for each connection, never one of each
//! make: a second card would only be a second address on the same network, or one with no driver that
//! Windows keeps asking about.

use super::{NativeForward, bool01, effective_mac};
use crate::failure::{Failure, Result};
use crate::machine::{Kind, Machine};
use crate::network::CONTROL_MAC;
use crate::vm_args::VmPlan;
use std::path::PathBuf;

/// The helper enforces the same network settings for all three cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Card {
    /// virtio's, which every Linux has a driver for, and a Windows that QEMU moved to it.
    Virtio,
    /// Our own on the Guesthouse-Bus, for a guest with our driver.
    BusNet,
    /// Hyper-V's on the VMBus, with a driver in both Windows Setup and Windows itself.
    NetVsp,
}

const NET_CARD_ENV: &str = "GUESTHOUSE_VMM_NET_CARD";
const BUS_NET_QUEUES: u16 = 2;
const BUS_NET_MTU: u16 = 32_768;
/// A bridge's, and what a guest takes a virtio card for that names none.
const USUAL_MTU: u16 = 1500;

// The one-run override is only for installed guests. The adapter chosen for a new native
// install must survive both a separate install task and later starts without that environment.
fn wants_netvsp(machine: &Machine) -> bool {
    cfg!(target_arch = "x86_64")
        && machine.kind == Kind::Windows
        && !machine.virtio_net
        && (machine.netvsp || (!machine.installing && std::env::var(NET_CARD_ENV).as_deref() == Ok("netvsp")))
}

impl Card {
    /// A Windows machine's `virtio_net` says that its Windows has the driver. A plain machine's says which
    /// card QEMU gives it, and the other one there is Intel's, which `guesthouse-vmm` hasn't got.
    pub(super) fn of(machine: &Machine, has_helper: bool) -> Result<Self> {
        if wants_netvsp(machine) {
            if !has_helper {
                return Err(Failure::new(crate::native_limits::NO_NETVSP_HELPER));
            }
            return Ok(Self::NetVsp);
        }
        let no_driver = machine.kind == Kind::Windows && !machine.virtio_net;
        // A virtio card has no network without the helper. Guesthouse-Net has one in `guesthouse-vmm` itself, for
        // a machine started without a jail.
        Ok(if no_driver || !has_helper { Self::BusNet } else { Self::Virtio })
    }

    /// The queue pairs and the MTU.
    pub(super) fn shape(self, bridged: bool) -> (u16, u16) {
        match self {
            Self::BusNet if !bridged => (BUS_NET_QUEUES, BUS_NET_MTU),
            Self::BusNet | Self::Virtio | Self::NetVsp => (1, USUAL_MTU),
        }
    }
}

/// The network's words for `guesthouse-vmm`.
pub(super) fn arguments(
    plan: &VmPlan,
    card: Card,
    is_bridged: bool,
    forwards: &[NativeForward],
    net_sock: &Option<PathBuf>,
    link_sock: &Option<PathBuf>,
) -> Vec<(&'static str, String)> {
    let (queues, mtu) = card.shape(is_bridged);
    let mut words = vec![("--mac", effective_mac(plan).to_owned())];
    // With an external net helper, the helper owns every forward; only in-process Guesthouse-Net
    // takes `--hostfwd` on `guesthouse-vmm` itself.
    if net_sock.is_none() {
        for fwd in forwards.iter().filter(|_| !is_bridged) {
            words
                .push(("--hostfwd", format!("{}:{}:{}", fwd.protocol.word(), fwd.host_port, fwd.guest_port)));
        }
    }
    words.push(("--mtu", mtu.to_string()));
    if let Some(sock) = net_sock {
        words.push(("--net-helper-sock", sock.display().to_string()));
    }
    // The private link is a card of its own, as with QEMU, and of the first one's make.
    if let Some(sock) = link_sock {
        words.push(("--link-net-helper-sock", sock.display().to_string()));
        words.push(("--link-net-mac", CONTROL_MAC.to_owned()));
    }
    match card {
        Card::BusNet => words.push(("--net-queues", queues.to_string())),
        Card::NetVsp => words.push(("--net-card", "netvsp".to_owned())),
        Card::Virtio => {}
    }
    words.push(("--net-host-loopback", bool01(false)));
    words
}

/// Without a driver for the selected card the start would wait for an agent it can't reach.
pub(crate) fn card_problem(machine: &Machine) -> Option<String> {
    if machine.kind != Kind::Windows || machine.virtio_net || wants_netvsp(machine) {
        return None;
    }
    let fix = if machine.installing {
        "Install Windows on the QEMU backend"
    } else {
        "Start this machine on the QEMU backend, which moves it to the virtio network card"
    };
    Some(format!(
        "Windows has no driver for a network card enabled by default on the native backend. {fix}, and then switch back."
    ))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fake_binaries, flag_value, flag_values};
    use super::super::{NativeHelperKind, NativeVmmLaunchPlan};
    use super::*;
    use crate::network::Mode;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::{Boot, UbuntuBoot};

    fn machine(kind: Kind, virtio_net: bool) -> Machine {
        Machine { kind, virtio_net, sound: false, ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd") }
    }

    #[test]
    fn a_guest_gets_the_card_it_has_a_driver_for_and_only_that_one() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let plain = || Boot::Plain { iso: String::new() };
        let ubuntu = || Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: "/r/reason".into() });
        for (machine, boot, virtio) in [
            (machine(Kind::Windows, true), Boot::Gpu, true),
            (machine(Kind::Windows, false), Boot::Gpu, false),
            (machine(Kind::Linux, false), ubuntu(), true),
            (machine(Kind::Plain, true), plain(), true),
            (machine(Kind::Plain, false), plain(), true),
        ] {
            for mode in [Mode::Nat, Mode::None, Mode::Bridged] {
                let machine = Machine { network_mode: mode, ..machine.clone() };
                let plan = VmPlan::new(&context, &machine, boot.clone(), slots::first(), 0);
                let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
                let bus = flag_value(&native.args, "--guesthouse-bus").unwrap();
                let bridged = plan.network.mode == Mode::Bridged;
                let what = format!("{:?} {mode:?}", machine.kind);
                assert_eq!(bus.split('+').any(|service| service == "net"), !virtio, "{what}");
                assert_eq!(flag_value(&native.args, "--no-net"), None);
                assert_eq!(flag_value(&native.args, "--mac"), Some(effective_mac(&plan)));
                assert_eq!(flag_value(&native.args, "--link-net-mac").is_some(), bridged, "{what}");

                // Each card has a helper that expects a card of its shape.
                let mtu = flag_value(&native.args, "--mtu").unwrap();
                assert_eq!(mtu == "1500", virtio || bridged, "{what}");
                for helper in &native.helpers {
                    let link = bridged && helper.kind == NativeHelperKind::Net;
                    if matches!(helper.kind, NativeHelperKind::Net | NativeHelperKind::Bridge) {
                        let queues = if virtio || !(link || !bridged) { "1" } else { "2" };
                        assert_eq!(flag_value(&helper.args, "--queues"), Some(queues), "{what}");
                    }
                }
                let sockets = [
                    flag_values(&native.args, "--net-helper-sock"),
                    flag_values(&native.args, "--link-net-helper-sock"),
                ];
                assert_eq!(sockets.concat().len(), 1 + usize::from(bridged), "{what}");
            }
        }
    }

    #[test]
    fn a_windows_with_no_driver_is_told_so_before_it_starts() {
        assert_eq!(card_problem(&machine(Kind::Windows, true)), None);
        assert_eq!(card_problem(&machine(Kind::Plain, false)), None);
        assert_eq!(card_problem(&machine(Kind::Linux, false)), None);
        let windows = machine(Kind::Windows, false);
        assert!(card_problem(&windows).unwrap().contains("moves it to the virtio"));
        let new = Machine { installing: true, ..windows };
        assert!(card_problem(&new).unwrap().contains("Install Windows on the QEMU"));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn setup_and_the_first_boot_share_the_nvme_disk_tpm_and_hyper_v_card() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let secure = scratch.write("firmware/code-secure.fd", "secure firmware");
        let bins = fake_binaries(&scratch);
        let mut windows = Machine {
            vmm_backend: crate::vmm_backend::VmmBackend::Native,
            nvme: true,
            tpm: true,
            netvsp: true,
            mac: "52:54:00:ab:cd:ef".into(),
            ..machine(Kind::Windows, false)
        };
        let setup = Boot::Install { iso: "/w.iso".into(), answer: "/vm/answer.iso".into() };
        for boot in [setup, Boot::Gpu] {
            windows.installing = matches!(boot, Boot::Install { .. });
            let plan = VmPlan::new(&context, &windows, boot, slots::first(), 0);
            assert_eq!(card_problem(&windows), None);
            assert!(Card::of(&windows, false).is_err());
            let native = NativeVmmLaunchPlan::build(&plan, &windows, &bins).unwrap();
            let args = &native.args;
            assert_eq!(flag_value(args, "--guest"), Some("windows"));
            assert_eq!(flag_values(args, "--disk"), ["/vm/disk.raw"]);
            assert_eq!(flag_value(args, "--disk-controller"), Some("nvme"));
            assert_eq!(flag_value(args, "--smm"), Some("on"));
            assert_eq!(flag_value(args, "--code"), secure.to_str());
            assert_eq!(flag_value(args, "--vars"), Some("/vm/vars.fd"));
            assert!(flag_value(args, "--tpm-socket").is_some());
            assert_eq!(flag_values(args, "--net-card"), ["netvsp"]);
            assert_eq!(flag_value(args, "--mac"), Some(windows.mac.as_str()));
            assert_eq!(flag_values(args, "--net-helper-sock").len(), 1);
            assert!(native.forwards.iter().any(|f| f.guest_port == crate::network::GUEST_AGENT_PORT));
            assert_eq!(native.gpupv.is_none(), windows.installing);
            if windows.installing {
                assert_eq!(flag_value(args, "--boot-order"), Some("hd,cd"));
                assert_eq!(flag_values(args, "--cdrom"), ["/w.iso"]);
                assert_eq!(flag_values(args, "--answer-disc"), ["/vm/answer.iso"]);
            } else {
                assert_eq!(flag_value(args, "--boot-order"), None);
                assert_eq!(flag_value(args, "--cdrom"), None);
                assert_eq!(flag_value(args, "--answer-disc"), None);
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn netvsp_is_an_opt_in_only_for_installed_windows_without_virtio() {
        // Change just the child process's environment. Other tests rely on the defaults.
        if std::env::var(NET_CARD_ENV).as_deref() != Ok("netvsp") {
            let test = std::thread::current();
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.name().unwrap()])
                .env(NET_CARD_ENV, "netvsp")
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success() && output.contains("1 passed"), "{output}");
            return;
        }

        let windows = machine(Kind::Windows, false);
        assert_eq!(card_problem(&windows), None);
        assert!(Card::of(&windows, false).unwrap_err().0.contains("guesthouse-bus-helper"));
        let setup = Machine { installing: true, ..windows.clone() };
        assert!(card_problem(&setup).unwrap().contains("Install Windows on the QEMU"));
        assert_eq!(Card::of(&setup, true).unwrap(), Card::BusNet);
        for other in [machine(Kind::Windows, true), machine(Kind::Linux, false), machine(Kind::Plain, false)]
        {
            assert_eq!(Card::of(&other, true).unwrap(), Card::Virtio);
        }

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for mode in [Mode::Nat, Mode::None, Mode::Bridged] {
            let guest = Machine { network_mode: mode, ..windows.clone() };
            let plan = VmPlan::new(&context, &guest, Boot::Gpu, slots::first(), 0);
            let native = NativeVmmLaunchPlan::build(&plan, &guest, &bins).unwrap();
            assert_eq!(flag_values(&native.args, "--net-card"), ["netvsp"]);
            assert_eq!(flag_value(&native.args, "--mtu"), Some("1500"));
            assert_eq!(flag_value(&native.args, "--net-queues"), None);
            let bus = flag_value(&native.args, "--guesthouse-bus").unwrap();
            assert!(!bus.split('+').any(|service| service == "net"));
            assert_eq!(flag_values(&native.args, "--net-helper-sock").len(), 1);
            let bridge = mode == Mode::Bridged;
            assert_eq!(flag_value(&native.args, "--link-net-helper-sock").is_some(), bridge);
            for helper in &native.helpers {
                if matches!(helper.kind, NativeHelperKind::Net | NativeHelperKind::Bridge) {
                    assert_eq!(flag_value(&helper.args, "--queues"), Some("1"));
                }
            }
        }
    }

    /// The card's network is the helper's, so without one it would be a card with a dead end.
    #[test]
    fn no_virtio_card_is_given_without_the_helper() {
        for kind in [Kind::Plain, Kind::Linux, Kind::Windows] {
            assert_eq!(Card::of(&machine(kind, true), false).unwrap(), Card::BusNet);
        }
    }

    #[test]
    fn hostfwd_goes_to_the_vmm_only_without_an_external_net_helper() {
        use crate::network::{Forward, Protocol};

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for mode in [Mode::Nat, Mode::None, Mode::Bridged] {
            let guest = Machine {
                network_mode: mode,
                forwards: vec![Forward::new(Protocol::Tcp, 2222, 22)],
                ..machine(Kind::Windows, true)
            };
            let plan = VmPlan::new(&context, &guest, Boot::Gpu, slots::first(), 0);
            let native = NativeVmmLaunchPlan::build(&plan, &guest, &bins).unwrap();
            assert!(
                flag_values(&native.args, "--hostfwd").is_empty(),
                "{mode:?}: VMM must not receive --hostfwd alongside --net-helper-sock"
            );
            let net_helper = native.helpers.iter().find(|h| h.kind == NativeHelperKind::Net).unwrap();
            assert!(flag_values(&net_helper.args, "--hostfwd").contains(&"tcp:2222:22"), "{mode:?}");
        }

        // Without an external net helper (unjailed in-process Guesthouse-Net), the VMM keeps --hostfwd.
        let no_helper = crate::vmm_backend::NativeVmmBinaries { bus_helper: None, ..bins };
        let guest = Machine {
            start_without_jail: true,
            forwards: vec![Forward::new(Protocol::Tcp, 2222, 22)],
            ..machine(Kind::Plain, false)
        };
        let plan = VmPlan::new(&context, &guest, Boot::Plain { iso: String::new() }, slots::first(), 0);
        let native = NativeVmmLaunchPlan::build(&plan, &guest, &no_helper).unwrap();
        assert_eq!(flag_value(&native.args, "--net-helper-sock"), None);
        assert!(flag_value(&native.args, "--guesthouse-bus").unwrap().split('+').any(|s| s == "net"));
        assert_eq!(flag_values(&native.args, "--hostfwd"), ["tcp:2222:22"]);
    }
}

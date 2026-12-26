//! Which network card a native machine's guest gets. It's one card for each connection, never one of each
//! make: a second card would only be a second address on the same network, or one with no driver that
//! Windows keeps asking about.

use super::{NativeForward, bool01, effective_mac};
use crate::context::Context;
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

fn env_requests_netvsp() -> bool {
    std::env::var(NET_CARD_ENV).as_deref() == Ok("netvsp")
}

fn netvsp_eligible(machine: &Machine) -> bool {
    match machine.kind {
        Kind::Windows => !machine.starts_from_drive(),
        Kind::Plain => !machine.macos() && !machine.android() && !machine.own_linux_gpu(),
        Kind::Linux => false,
    }
}

/// On GPU-PV Windows, `virtio_net` always takes precedence over `netvsp`, preserving the exact
/// legacy card choice and launch arguments for machines that have both bits set.
fn netvsp_ignored_for_windows_virtio(machine: &Machine) -> bool {
    machine.kind == Kind::Windows && machine.virtio_net
}

/// The one-run `GUESTHOUSE_VMM_NET_CARD=netvsp` override applies only to installed x86-64 Windows
/// guests without `virtio_net`. Permanent transitions (`allow_env = false`) require saved `netvsp`.
fn env_selects_netvsp(machine: &Machine, allow_env: bool) -> bool {
    allow_env
        && cfg!(target_arch = "x86_64")
        && machine.kind == Kind::Windows
        && !machine.virtio_net
        && !machine.installing
        && !machine.starts_from_drive()
        && env_requests_netvsp()
}

fn netvsp_unsupported_reason(machine: &Machine) -> String {
    if !cfg!(target_arch = "x86_64") {
        format!(
            "The Hyper-V network card is only available on x86-64 hosts. Turn it off with \
             guesthouse-vm set {} netvsp off, or use the QEMU backend.",
            machine.id
        )
    } else if machine.kind == Kind::Plain && machine.own_linux_gpu() {
        format!(
            "The Hyper-V network card can't be used together with a Linux GPU on the native backend. \
             Turn it off with guesthouse-vm set {} netvsp off, or turn the Linux GPU off.",
            machine.id
        )
    } else {
        format!(
            "This machine can't use the Hyper-V network card on the native backend. Turn it off with \
             guesthouse-vm set {} netvsp off, or use the QEMU backend.",
            machine.id
        )
    }
}

/// Shown when `guesthouse-vmm` itself is absent from this build.
pub(crate) const NO_NATIVE_BACKEND: &str =
    "The native backend is not in this build of Guesthouse: guesthouse-vmm was not found.";

/// Whether the native backend binaries required to run NetVSP are present on this PC.
pub(crate) fn netvsp_helper_problem(context: &Context) -> Option<&'static str> {
    match crate::vmm_backend::find_native_vmm_binaries(&context.paths) {
        None => Some(NO_NATIVE_BACKEND),
        Some(bins) if bins.bus_helper.is_none() => Some(crate::native_limits::NO_NETVSP_HELPER),
        Some(_) => None,
    }
}

/// The single rule deciding which network card a machine gets on the native backend.
///
/// - For `Kind::Windows` (GPU-PV), `virtio_net` takes precedence over `netvsp` exactly as before,
///   so existing machines keep bit-for-bit identical launch arguments.
/// - For `Kind::Plain`, `virtio_net` is a QEMU-only setting, so `netvsp` selects NetVSP
///   independently of `virtio_net` (except macOS, Android, and Linux GPU guests).
fn select_card(machine: &Machine, has_helper: bool, allow_env: bool) -> Result<Card> {
    if machine.netvsp && !netvsp_ignored_for_windows_virtio(machine) {
        if !cfg!(target_arch = "x86_64") || !netvsp_eligible(machine) {
            return Err(Failure(netvsp_unsupported_reason(machine)));
        }
        if !has_helper {
            return Err(Failure::new(crate::native_limits::NO_NETVSP_HELPER));
        }
        return Ok(Card::NetVsp);
    }
    if env_selects_netvsp(machine, allow_env) {
        if !has_helper {
            return Err(Failure::new(crate::native_limits::NO_NETVSP_HELPER));
        }
        return Ok(Card::NetVsp);
    }
    let no_driver = machine.kind == Kind::Windows && !machine.virtio_net;
    // A virtio card has no network without the helper. Guesthouse-Net has one in `guesthouse-vmm` itself, for
    // a machine started without a jail.
    Ok(if no_driver || !has_helper { Card::BusNet } else { Card::Virtio })
}

/// Validates a machine's saved native network card choice against host capabilities and helper
/// presence without consulting the one-run environment override.
pub(crate) fn check_selected_card(machine: &Machine, has_helper: bool) -> Result<()> {
    select_card(machine, has_helper, false).map(|_| ())
}

/// The card a native machine's guest sees, by its settings alone. None where that takes a look at this PC, as
/// one that may start unjailed also starts without the helper, and for a Windows that has no card there.
pub fn saved_card(machine: &Machine) -> Option<&'static str> {
    match select_card(machine, true, false) {
        _ if machine.start_without_jail => None,
        Ok(Card::Virtio) => Some("virtio network card"),
        Ok(Card::NetVsp) => Some("Hyper-V network card"),
        Ok(Card::BusNet) | Err(_) => None,
    }
}

impl Card {
    /// A Windows machine's `virtio_net` says that its Windows has the driver. A plain machine's says which
    /// card QEMU gives it, and the other one there is Intel's, which `guesthouse-vmm` hasn't got.
    pub(super) fn of(machine: &Machine, has_helper: bool) -> Result<Self> {
        select_card(machine, has_helper, true)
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
        Card::NetVsp => {
            words.push(("--net-card", "netvsp".to_owned()));
            // GPU-PV emits `--hyperv on` and the VMBus aperture itself; non-GPU NetVSP guests
            // (plain Windows without GPU-PV and direct installs) need the same Hyper-V settings
            // and host-sized VMBus aperture so 39/40-bit CPUs stay within physical address limits.
            if !plan.is_gpu() {
                words.push(("--hyperv", "on".to_owned()));
                words.push(("--vmbus-mmio-base", format!("{:#x}", super::vmbus_mmio_base())));
                words.push(("--vmbus-mmio-size", format!("{:#x}", super::VMBUS_MMIO_SIZE)));
            }
        }
        Card::Virtio => {}
    }
    words.push(("--net-host-loopback", bool01(false)));
    words
}

/// Without a driver for the selected card the start would wait for an agent it can't reach.
///
/// When `allow_env` is `false` (permanent backend switch or snapshot restore), the one-run
/// `GUESTHOUSE_VMM_NET_CARD=netvsp` environment override does not satisfy the check, so the machine
/// is not left without a network card on its next normal start.
pub(crate) fn card_problem(context: &Context, machine: &Machine, allow_env: bool) -> Option<String> {
    let helper_err = netvsp_helper_problem(context);
    let has_helper = helper_err.is_none();
    match select_card(machine, has_helper, allow_env) {
        Err(why) => {
            if why.0 == crate::native_limits::NO_NETVSP_HELPER
                && let Some(err) = helper_err
            {
                return Some(err.to_owned());
            }
            return Some(why.0);
        }
        Ok(Card::NetVsp | Card::Virtio) => return None,
        Ok(Card::BusNet) => {
            if machine.kind != Kind::Windows || machine.virtio_net {
                return None;
            }
        }
    }
    let id = &machine.id;
    let offer_netvsp = cfg!(target_arch = "x86_64") && netvsp_eligible(machine) && has_helper;
    if machine.installing {
        if crate::vmm_backend::runs_native(machine) {
            return Some(if offer_netvsp {
                format!(
                    "Windows has no driver for a network card enabled by default on the native backend. \
                     Enable the Hyper-V network card with guesthouse-vm set {id} netvsp on."
                )
            } else {
                "Windows has no driver for a network card enabled by default on the native backend."
                    .to_owned()
            });
        }
        return Some(
            "Windows has no driver for a network card enabled by default on the native backend. \
             Install Windows on the QEMU backend, and then switch back."
                .to_owned(),
        );
    }

    let mut parts =
        vec!["Windows has no driver for a network card enabled by default on the native backend.".to_owned()];
    if !allow_env && env_requests_netvsp() {
        parts.push(format!("{NET_CARD_ENV}=netvsp only applies to a single start."));
        if !cfg!(target_arch = "x86_64") {
            parts.push("The Hyper-V network card is only available on x86-64 hosts.".to_owned());
        } else if let Some(err) = helper_err {
            parts.push(err.to_owned());
        }
    }

    let netvsp_option = if offer_netvsp {
        format!(
            ", or enable the Hyper-V network card (Windows includes the driver) with guesthouse-vm set {id} netvsp on"
        )
    } else {
        String::new()
    };
    let netvsp_sentence = if offer_netvsp {
        format!(
            "Enable the Hyper-V network card (Windows includes the driver) with guesthouse-vm set {id} netvsp on."
        )
    } else {
        String::new()
    };
    let has_driver = crate::actions::has_virtio_net_driver(context);
    let blocked_from_qemu = crate::vmm_backend::runs_native(machine)
        && (machine.virtio_disk || crate::backend_switch::first_start_is_due(context, machine));

    if let Some(reason) = crate::actions::virtio_net_refused_reason(context, machine) {
        let why = if reason.is_empty() {
            "An earlier attempt to move Windows to the virtio network card failed, so a normal QEMU start \
             won't try again."
                .to_owned()
        } else {
            format!(
                "An earlier attempt to move Windows to the virtio network card failed ({reason}), so a normal \
                 QEMU start won't try again."
            )
        };
        parts.push(why);
        if blocked_from_qemu {
            parts.push(
                "Windows can't switch directly to QEMU until its disk finishes moving off the native virtio \
                 controller."
                    .to_owned(),
            );
            if !netvsp_sentence.is_empty() {
                parts.push(netvsp_sentence);
            }
        } else if !has_driver {
            parts.push(if offer_netvsp {
                format!(
                    "This build has no virtio network driver files. Enable the Hyper-V network card (Windows \
                     includes the driver) with guesthouse-vm set {id} netvsp on, or keep using the QEMU \
                     backend."
                )
            } else {
                "This build has no virtio network driver files, so keep using the QEMU backend.".to_owned()
            });
        } else if machine.starts_from_drive() {
            parts.push("Keep using the QEMU backend.".to_owned());
        } else if machine.throwaway {
            parts.push(format!(
                "With the machine off, turn Throwaway off before retrying on QEMU{netvsp_option}, or keep using the QEMU backend."
            ));
        } else {
            parts.push(format!(
                "With the machine off, run guesthouse-vm set {id} virtio-net retry, and start it on the QEMU \
                 backend to try again{netvsp_option}, or keep using the QEMU backend."
            ));
        }
    } else if blocked_from_qemu {
        parts.push(
            "Windows can't switch directly to QEMU until its disk finishes moving off the native virtio \
             controller."
                .to_owned(),
        );
        if !netvsp_sentence.is_empty() {
            parts.push(netvsp_sentence);
        }
    } else if !has_driver {
        parts.push(if offer_netvsp {
            format!(
                "This build has no virtio network driver files. Enable the Hyper-V network card (Windows \
                 includes the driver) with guesthouse-vm set {id} netvsp on, or keep using the QEMU backend."
            )
        } else {
            "This build has no virtio network driver files, so use the QEMU backend.".to_owned()
        });
    } else if machine.throwaway {
        parts.push(format!(
            "A throwaway keeps its clean state, so a QEMU start won't move it to the virtio network card. \
             Turn Throwaway off, start this machine on the QEMU backend, and then switch back{netvsp_option}."
        ));
    } else {
        parts.push(format!(
            "Start this machine on the QEMU backend, which moves it to the virtio network card, and then \
             switch back{netvsp_option}."
        ));
    }
    Some(parts.join(" "))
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
        scratch.write("firmware/code-secure.fd", "secure firmware");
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
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        assert_eq!(card_problem(&context, &machine(Kind::Windows, true), true), None);
        assert_eq!(card_problem(&context, &machine(Kind::Plain, false), true), None);
        assert_eq!(card_problem(&context, &machine(Kind::Linux, false), true), None);
        let windows = machine(Kind::Windows, false);
        assert!(card_problem(&context, &windows, true).unwrap().contains("no virtio network driver files"));
        crate::actions::install_test_virtio_net_driver(&context);
        assert!(card_problem(&context, &windows, true).unwrap().contains("moves it to the virtio"));
        let new = Machine { installing: true, ..windows };
        assert!(card_problem(&context, &new, true).unwrap().contains("Install Windows on the QEMU"));
    }

    #[test]
    fn recorded_virtio_net_refusal_explains_what_happened_and_offers_working_ways_out() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let windows = machine(Kind::Windows, false);
        std::fs::create_dir_all(windows.folder(&context)).unwrap();
        let [_, refused] = crate::actions::virtio_net_state_files(&context, &windows);
        std::fs::write(&refused, "the virtio card has no IPv4 address\n").unwrap();

        // Without NetKVM driver files, retry must not be suggested.
        crate::testing::with_native_backend(&scratch, &context);
        let why_no_driver = card_problem(&context, &windows, false).unwrap();
        assert!(why_no_driver.contains("no IPv4 address"), "{why_no_driver}");
        assert!(why_no_driver.contains("no virtio network driver files"), "{why_no_driver}");
        assert!(!why_no_driver.contains("virtio-net retry"), "{why_no_driver}");
        assert_eq!(
            why_no_driver.contains("guesthouse-vm set m netvsp on"),
            cfg!(target_arch = "x86_64"),
            "{why_no_driver}"
        );

        // With NetKVM driver files, guesthouse-vmm and guesthouse-bus-helper present, both retry
        // and netvsp are offered on x86-64.
        crate::actions::install_test_virtio_net_driver(&context);
        let why = card_problem(&context, &windows, false).unwrap();
        assert!(why.contains("no IPv4 address"), "{why}");
        assert!(why.contains("won't try again"), "{why}");
        assert!(why.contains("guesthouse-vm set m virtio-net retry"), "{why}");
        assert!(!why.contains("which moves it to the virtio"), "{why}");
        assert_eq!(why.contains("guesthouse-vm set m netvsp on"), cfg!(target_arch = "x86_64"), "{why}");

        // Throwaway tells the user to turn Throwaway off first instead of naming a refused retry.
        let throwaway = Machine { throwaway: true, ..windows.clone() };
        let why_throw = card_problem(&context, &throwaway, false).unwrap();
        assert!(why_throw.contains("turn Throwaway off"), "{why_throw}");
        assert!(!why_throw.contains("guesthouse-vm set m virtio-net retry"), "{why_throw}");

        // Native machine booting from virtio_disk does not suggest switching straight to QEMU.
        let on_virtio_disk = Machine {
            vmm_backend: crate::vmm_backend::VmmBackend::Native,
            virtio_disk: true,
            ..windows.clone()
        };
        let why_vdisk = card_problem(&context, &on_virtio_disk, false).unwrap();
        assert!(!why_vdisk.contains("virtio-net retry"), "{why_vdisk}");
        assert!(why_vdisk.contains("can't switch directly to QEMU"), "{why_vdisk}");

        // Without guesthouse-bus-helper, netvsp on must not be offered as a workaround.
        crate::testing::without_bus_helper(&scratch);
        let why_no_helper = card_problem(&context, &windows, false).unwrap();
        assert!(why_no_helper.contains("guesthouse-vm set m virtio-net retry"), "{why_no_helper}");
        assert!(!why_no_helper.contains("netvsp on"), "{why_no_helper}");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn setup_and_the_first_boot_share_the_nvme_disk_tpm_and_hyper_v_card() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        crate::testing::with_native_backend(&scratch, &context);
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
            assert_eq!(card_problem(&context, &windows, false), None);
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
            assert_eq!(flag_values(args, "--hyperv"), ["on"]);
            assert_eq!(flag_values(args, "--vmbus-mmio-base").len(), 1);
            assert_eq!(flag_values(args, "--vmbus-mmio-size").len(), 1);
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

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let windows = machine(Kind::Windows, false);
        // Without VMM binaries, even the single-run env override cannot promise NetVSP.
        assert_eq!(card_problem(&context, &windows, true).as_deref(), Some(NO_NATIVE_BACKEND));
        // Missing bus-helper refuses even the single-run env override.
        crate::testing::with_native_backend(&scratch, &context);
        crate::testing::without_bus_helper(&scratch);
        assert!(card_problem(&context, &windows, true).unwrap().contains("guesthouse-bus-helper"));
        scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
        assert_eq!(card_problem(&context, &windows, true), None);
        // Permanent switch/restore must not rely on the one-run environment override.
        let perm = card_problem(&context, &windows, false).unwrap();
        assert!(
            perm.contains("only applies to a single start") && perm.contains("guesthouse-vm set m netvsp on"),
            "{perm}"
        );

        assert!(Card::of(&windows, false).unwrap_err().0.contains("guesthouse-bus-helper"));
        let setup = Machine { installing: true, ..windows.clone() };
        assert!(card_problem(&context, &setup, true).unwrap().contains("Install Windows on the QEMU"));
        assert_eq!(Card::of(&setup, true).unwrap(), Card::BusNet);
        for other in [machine(Kind::Windows, true), machine(Kind::Linux, false), machine(Kind::Plain, false)]
        {
            assert_eq!(Card::of(&other, true).unwrap(), Card::Virtio);
        }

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
        scratch.write("firmware/code-secure.fd", "secure firmware");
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

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn plain_machine_with_netvsp_gets_hyper_v_and_netvsp_without_affecting_existing_plain_machines() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        crate::testing::with_native_backend(&scratch, &context);
        let bins = fake_binaries(&scratch);
        let plain_boot = Boot::Plain { iso: String::new() };

        // Existing plain machines (`netvsp: false`) keep virtio and no Hyper-V flags.
        let existing = machine(Kind::Plain, false);
        let plan = VmPlan::new(&context, &existing, plain_boot.clone(), slots::first(), 0);
        let native = NativeVmmLaunchPlan::build(&plan, &existing, &bins).unwrap();
        assert_eq!(flag_value(&native.args, "--net-card"), None);
        assert_eq!(flag_value(&native.args, "--hyperv"), None);

        // Opt-in plain machine with `netvsp: true` gets NetVSP + Hyper-V + host-sized VMBus aperture
        // across NAT, Mode::None and Bridged, even when QEMU's `virtio_net` switch is on.
        for (mode, virtio_net, nvme) in
            [(Mode::Nat, false, false), (Mode::None, true, true), (Mode::Bridged, false, true)]
        {
            let guest = Machine {
                netvsp: true,
                nvme,
                network_mode: mode,
                vmm_backend: crate::vmm_backend::VmmBackend::Native,
                ..machine(Kind::Plain, virtio_net)
            };
            assert_eq!(card_problem(&context, &guest, false), None);
            let plan = VmPlan::new(&context, &guest, plain_boot.clone(), slots::first(), 0);
            let native = NativeVmmLaunchPlan::build(&plan, &guest, &bins).unwrap();
            assert_eq!(flag_values(&native.args, "--net-card"), ["netvsp"]);
            assert_eq!(flag_values(&native.args, "--hyperv"), ["on"]);
            assert_eq!(flag_values(&native.args, "--vmbus-mmio-base").len(), 1);
            assert_eq!(flag_values(&native.args, "--vmbus-mmio-size").len(), 1);
            assert_eq!(flag_value(&native.args, "--mtu"), Some("1500"));
            assert_eq!(
                flag_value(&native.args, "--disk-controller"),
                Some(if nvme { "nvme" } else { "sata" })
            );
            let bus = flag_value(&native.args, "--guesthouse-bus").unwrap();
            assert!(!bus.split('+').any(|service| service == "net"));
            assert_eq!(flag_value(&native.args, "--link-net-helper-sock").is_some(), mode == Mode::Bridged);
            assert!(native.gpupv.is_none());
            for helper in &native.helpers {
                if matches!(helper.kind, NativeHelperKind::Net | NativeHelperKind::Bridge) {
                    assert_eq!(flag_value(&helper.args, "--queues"), Some("1"));
                }
            }
        }

        // Plain + netvsp + Linux GPU is refused by both card_problem and Card::of.
        let gpu_plain = Machine { netvsp: true, linux_gpu: true, ..machine(Kind::Plain, false) };
        assert!(card_problem(&context, &gpu_plain, false).unwrap().contains("Linux GPU"));
        // Neither is turned on beside the other.
        let mut with_card = Machine { linux_gpu: false, ..gpu_plain.clone() };
        assert!(with_card.set_linux_gpu(true).unwrap_err().0.contains("netvsp off"));
        assert!(!with_card.linux_gpu);
        with_card.netvsp = false;
        with_card.set_linux_gpu(true).unwrap();
        assert!(with_card.linux_gpu);
        assert!(Card::of(&gpu_plain, true).unwrap_err().0.contains("Linux GPU"));

        // Plain + netvsp without guesthouse-bus-helper is refused consistently across every check.
        crate::testing::without_bus_helper(&scratch);
        let plain_netvsp = Machine { netvsp: true, ..machine(Kind::Plain, true) };
        assert!(card_problem(&context, &plain_netvsp, false).unwrap().contains("guesthouse-bus-helper"));
        assert!(Card::of(&plain_netvsp, false).unwrap_err().0.contains("guesthouse-bus-helper"));
        assert!(
            crate::native_limits::check_native(&context, &plain_netvsp)
                .unwrap_err()
                .0
                .contains("guesthouse-bus-helper")
        );
        assert!(
            crate::backend_switch::check_to_native(&context, &plain_netvsp)
                .unwrap_err()
                .0
                .contains("guesthouse-bus-helper")
        );
    }

    #[test]
    fn windows_card_choice_and_launch_args_match_legacy_rule_across_all_combinations() {
        // Exact d01bf9a9f rule for Kind::Windows (`virtio_net` always takes precedence over `netvsp`).
        let legacy_card_of = |machine: &Machine, has_helper: bool, env_netvsp: bool| -> Result<Card> {
            let wants_netvsp = cfg!(target_arch = "x86_64")
                && machine.kind == Kind::Windows
                && !machine.virtio_net
                && (machine.netvsp || (!machine.installing && env_netvsp));
            if wants_netvsp {
                if !has_helper {
                    return Err(Failure::new(crate::native_limits::NO_NETVSP_HELPER));
                }
                return Ok(Card::NetVsp);
            }
            let no_driver = machine.kind == Kind::Windows && !machine.virtio_net;
            Ok(if no_driver || !has_helper { Card::BusNet } else { Card::Virtio })
        };

        let env_netvsp = env_requests_netvsp();
        if !env_netvsp {
            let test = std::thread::current();
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.name().unwrap()])
                .env(NET_CARD_ENV, "netvsp")
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success() && output.contains("1 passed"), "{output}");
        }
        for virtio_net in [false, true] {
            for netvsp in [false, true] {
                for installing in [false, true] {
                    for has_helper in [false, true] {
                        let guest = Machine {
                            netvsp,
                            installing,
                            vmm_backend: crate::vmm_backend::VmmBackend::Native,
                            ..machine(Kind::Windows, virtio_net)
                        };
                        let actual = Card::of(&guest, has_helper);
                        if !cfg!(target_arch = "x86_64") && !virtio_net && netvsp {
                            // On ARM64, explicitly saved netvsp without virtio_net now reports
                            // the x86-64 limitation directly instead of falling through to BusNet.
                            assert!(actual.unwrap_err().0.contains("x86-64"));
                            continue;
                        }
                        assert_eq!(
                            actual,
                            legacy_card_of(&guest, has_helper, env_netvsp),
                            "virtio_net={virtio_net} netvsp={netvsp} installing={installing} has_helper={has_helper} env={env_netvsp}"
                        );
                    }
                }
            }
        }

        // With virtio_net=true, a GPU-PV Windows machine keeps bit-for-bit identical launch args
        // whether or not netvsp=true was left over from a prior direct native install, including
        // without bus_helper when unjailed start is enabled.
        let normalize_hostfwd = |args: &[String]| -> Vec<String> {
            let mut out = args.to_vec();
            for i in 1..out.len() {
                if out[i - 1] == "--hostfwd" {
                    let parts: Vec<&str> = out[i].split(':').collect();
                    if parts.len() == 3 {
                        out[i] = format!("{}:*:{}", parts[0], parts[2]);
                    }
                }
            }
            out
        };
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        scratch.write("firmware/code-secure.fd", "secure firmware");
        let bins = fake_binaries(&scratch);
        let no_helper = crate::vmm_backend::NativeVmmBinaries { bus_helper: None, ..bins.clone() };
        for (label, used_bins, unjailed) in
            [("with helper", &bins, false), ("without helper", &no_helper, true)]
        {
            let base = Machine {
                vmm_backend: crate::vmm_backend::VmmBackend::Native,
                nvme: true,
                tpm: true,
                mac: "52:54:00:12:34:56".into(),
                start_without_jail: unjailed,
                ..machine(Kind::Windows, true)
            };
            let with_netvsp = Machine { netvsp: true, ..base.clone() };
            let plan_base = VmPlan::new(&context, &base, Boot::Gpu, slots::first(), 0);
            let plan_both = VmPlan::new(&context, &with_netvsp, Boot::Gpu, slots::first(), 0);
            let launch_base = NativeVmmLaunchPlan::build(&plan_base, &base, used_bins).unwrap();
            let launch_both = NativeVmmLaunchPlan::build(&plan_both, &with_netvsp, used_bins).unwrap();
            assert_eq!(normalize_hostfwd(&launch_both.args), normalize_hostfwd(&launch_base.args), "{label}");
            let norm_helpers = |helpers: &[super::super::NativeHelperSpec]| {
                helpers
                    .iter()
                    .map(|h| (h.kind, h.program.clone(), normalize_hostfwd(&h.args), h.socket.clone()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(norm_helpers(&launch_both.helpers), norm_helpers(&launch_base.helpers), "{label}");
        }
    }
}

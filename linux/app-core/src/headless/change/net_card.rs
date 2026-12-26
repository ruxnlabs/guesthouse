//! CLI handling and display of network card settings (`virtio-net` and `netvsp`).

use super::super::show::line;
use super::{must_be_off, not_for_ubuntu, on_or_off, switch};
use crate::backend_offer::{self, Standing};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::{Kind, Machine};
use crate::native_vmm::net::netvsp_helper_problem;
use crate::network::Mode;
use crate::tasks::{State, status};
use crate::vmm_backend::{find_native_vmm_binaries, runs_native};
use std::io::Write;

pub(super) const VIRTIO_NET: &str = "virtio-net";
pub(super) const NETVSP: &str = "netvsp";
const VIRTIO_NET_IS_PLAIN: &str = "virtio-net is for a plain machine, whose guest has the driver. \
    Windows has none built in. On Windows, virtio-net only takes retry.";

/// How a plain machine without `guesthouse-bus-helper` behaves under `native_vmm.rs`'s launch rules.
enum PlainWithoutHelper {
    /// Unjailed NAT without `only_through` uses in-process Guesthouse-Net.
    GuesthouseNet,
    /// Isolated guest with no forwards (and unjailed, or neither audio nor share) runs `--no-net 1`.
    NoNetCard,
    /// Bridged, `only_through`, forwards under `Mode::None`, or mandatory helper under jail fails.
    Refused,
}

fn plain_without_helper(machine: &Machine) -> PlainWithoutHelper {
    if machine.network_mode == Mode::Nat && machine.only_through.trim().is_empty() {
        if machine.start_without_jail {
            PlainWithoutHelper::GuesthouseNet
        } else {
            PlainWithoutHelper::Refused
        }
    } else if machine.network_mode == Mode::None
        && machine.forwards.is_empty()
        && (machine.start_without_jail || (!machine.sound && machine.share.is_empty()))
    {
        PlainWithoutHelper::NoNetCard
    } else {
        PlainWithoutHelper::Refused
    }
}

pub(super) fn native_plain_net_card(context: &Context, machine: &Machine) -> &'static str {
    if machine.netvsp {
        if !cfg!(target_arch = "x86_64") || machine.own_linux_gpu() {
            return "Hyper-V NetVSP (unavailable here)";
        }
        return match find_native_vmm_binaries(&context.paths) {
            Some(bins) if bins.bus_helper.is_none() => "Hyper-V NetVSP (bus helper missing)",
            _ => "Hyper-V NetVSP",
        };
    }
    match find_native_vmm_binaries(&context.paths) {
        Some(bins) if bins.bus_helper.is_none() => match plain_without_helper(machine) {
            PlainWithoutHelper::GuesthouseNet => "Guesthouse-Net (no bus helper)",
            PlainWithoutHelper::NoNetCard => "no network card (no bus helper)",
            PlainWithoutHelper::Refused => "unavailable (bus helper missing)",
        },
        _ => "virtio",
    }
}

fn can_enable_netvsp(context: &Context, machine: &Machine) -> bool {
    cfg!(target_arch = "x86_64")
        && !machine.macos()
        && !machine.android()
        && !machine.own_linux_gpu()
        && !machine.starts_from_drive()
        && netvsp_helper_problem(context).is_none()
}

fn has_kept_old_disk(context: &Context, machine: &Machine) -> bool {
    crate::old_disk::old_disk(context, machine).is_some()
        || crate::old_disk::of_another_disk(context, machine).is_some()
}

fn can_switch_to_qemu(context: &Context, machine: &Machine) -> bool {
    runs_native(machine)
        && !has_kept_old_disk(context, machine)
        && backend_offer::offer(context, machine).is_some_and(|offer| offer.standing == Standing::Ready)
}

fn native_switch_hint(context: &Context, machine: &Machine) -> Option<String> {
    if runs_native(machine) || has_kept_old_disk(context, machine) {
        return None;
    }
    let offer = backend_offer::offer(context, machine)?;
    if offer.standing != Standing::Ready {
        return None;
    }
    let command = if backend_offer::copy_only(machine) {
        format!("guesthouse-vm backend {} native --keep-old", machine.id)
    } else {
        format!("guesthouse-vm backend {} native", machine.id)
    };
    Some(format!(" Switch to native with {command}."))
}

pub(super) fn set_virtio_net(
    context: &Context,
    machine: &mut Machine,
    value: &str,
) -> Result<Option<String>> {
    not_for_ubuntu(machine)?;
    must_be_off(context, machine)?;
    if machine.kind == Kind::Windows && value.eq_ignore_ascii_case("retry") {
        return Ok(None);
    }
    if machine.kind != Kind::Plain {
        return Err(Failure::new(VIRTIO_NET_IS_PLAIN));
    }
    machine.virtio_net = on_or_off(VIRTIO_NET, value)?;
    Ok(Some(value.to_owned()))
}

pub(super) fn set_netvsp(context: &Context, machine: &mut Machine, value: &str) -> Result<Option<String>> {
    not_for_ubuntu(machine)?;
    must_be_off(context, machine)?;
    if machine.macos() || machine.android() {
        return Err(Failure::new(
            "netvsp is for the native backend, which doesn't run macOS or Android machines.",
        ));
    }
    crate::system_drive::needs_image(machine, "netvsp can't be changed")?;
    let wanted = on_or_off(NETVSP, value)?;
    if !wanted && machine.installing && machine.netvsp && runs_native(machine) {
        return Err(Failure::new(
            "The Hyper-V network card stays on until the direct Windows install finishes.",
        ));
    }
    if wanted {
        if machine.own_linux_gpu() {
            return Err(Failure::new(
                "netvsp can't be turned on while this machine uses a Linux GPU. Turn the Linux GPU off first.",
            ));
        }
        if !cfg!(target_arch = "x86_64") {
            return Err(Failure::new("The Hyper-V network card is only available on x86-64 hosts."));
        }
        if let Some(why) = netvsp_helper_problem(context) {
            return Err(Failure::new(why));
        }
    }
    machine.netvsp = wanted;
    Ok(Some(switch(wanted).to_owned()))
}

pub(super) fn note_after_set(
    context: &Context,
    machine: &Machine,
    key: &str,
    out: &mut dyn Write,
) -> Result<()> {
    if key == VIRTIO_NET && runs_native(machine) {
        if machine.netvsp {
            let card = native_plain_net_card(context, machine);
            writeln!(
                out,
                "Note: virtio-net only selects the network card on QEMU. On the native backend this machine \
                 uses {card} (netvsp is on)."
            )?;
        } else {
            let card = native_plain_net_card(context, machine);
            let windows_hint = if can_enable_netvsp(context, machine) {
                format!(
                    " For a Windows guest without GPU-PV, use guesthouse-vm set {} netvsp on.",
                    machine.id
                )
            } else {
                String::new()
            };
            let qemu_hint = if can_switch_to_qemu(context, machine) {
                "; switch to QEMU if the guest needs e1000e"
            } else {
                ""
            };
            writeln!(
                out,
                "Note: virtio-net only selects the network card on QEMU. On the native backend a plain \
                 machine uses {card} (no Intel e1000e){qemu_hint}.{windows_hint}"
            )?;
        }
    }
    if key == NETVSP {
        if machine.netvsp {
            // The field is only written while it's on.
            writeln!(
                out,
                "Note: Older versions of Guesthouse cannot open this machine while netvsp is on. Turn it off \
                 before going back to one."
            )?;
            if machine.kind == Kind::Windows && machine.virtio_net {
                // What a kept disk or a snapshot from before the driver asks for before it can come back.
                writeln!(
                    out,
                    "Note: Windows here has the virtio network driver, so its card stays as it is. The Hyper-V \
                     one is for a kept disk or a snapshot whose Windows doesn't have that driver."
                )?;
            } else if machine.kind == Kind::Plain {
                writeln!(
                    out,
                    "Note: On the native backend this machine uses the Hyper-V network card and Hyper-V \
                     settings. Windows includes the driver; other guests need a Hyper-V NetVSP driver (such \
                     as Linux hv_netvsc) to get networking."
                )?;
            } else {
                let switch_hint = native_switch_hint(context, machine).unwrap_or_default();
                writeln!(
                    out,
                    "Note: On the native backend Windows uses the Hyper-V network card (driver built \
                     in).{switch_hint}"
                )?;
            }
        } else if machine.kind == Kind::Plain && runs_native(machine) {
            if find_native_vmm_binaries(&context.paths).is_some_and(|bins| bins.bus_helper.is_none()) {
                match plain_without_helper(machine) {
                    PlainWithoutHelper::GuesthouseNet => writeln!(
                        out,
                        "Note: On the native backend this plain machine now uses Guesthouse-Net (no bus helper)."
                    )?,
                    PlainWithoutHelper::NoNetCard => writeln!(
                        out,
                        "Note: On the native backend this plain machine starts without a network card while \
                         guesthouse-bus-helper is missing."
                    )?,
                    PlainWithoutHelper::Refused => writeln!(
                        out,
                        "Note: Without guesthouse-bus-helper, starting this plain machine on the native \
                         backend will be refused with its current network and jail settings."
                    )?,
                }
            } else {
                writeln!(out, "Note: On the native backend this plain machine now uses virtio.")?;
            }
        } else if machine.kind == Kind::Windows && runs_native(machine) && !machine.virtio_net {
            let can_qemu = can_switch_to_qemu(context, machine);
            let can_netvsp = can_enable_netvsp(context, machine);
            let single_start_ok = crate::native_vmm::card_problem(context, machine, true).is_none();
            if single_start_ok {
                let after = match (can_qemu, can_netvsp) {
                    (true, true) => " unless you switch to QEMU or turn netvsp back on",
                    (true, false) => " unless you switch to QEMU",
                    (false, true) => " unless you turn netvsp back on",
                    (false, false) => "",
                };
                writeln!(
                    out,
                    "Note: Windows has no virtio network driver recorded yet. This single start still uses \
                     Hyper-V NetVSP because GUESTHOUSE_VMM_NET_CARD=netvsp is set; normal starts without it \
                     will be refused{after}."
                )?;
            } else {
                let until = match (can_qemu, can_netvsp) {
                    (true, true) => " until you switch to QEMU or turn netvsp back on",
                    (true, false) => " until you switch to QEMU",
                    (false, true) => " until you turn netvsp back on",
                    (false, false) => "",
                };
                writeln!(
                    out,
                    "Note: Windows has no virtio network driver recorded yet, so starting on the native \
                     backend will be refused{until}."
                )?;
            }
        }
    }
    Ok(())
}

/// `virtio-net retry`: clears a recorded failed virtio-net trial so the next QEMU start tries moving
/// Windows to the virtio network card again.
pub(super) fn retry_virtio_net(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    crate::system_drive::needs_image(machine, "virtio-net can't be changed")?;
    must_be_off(context, machine)?;
    if machine.installing || machine.throwaway {
        return Err(Failure::new(
            "The network card of a throwaway, or of one still to install, stays where it is.",
        ));
    }
    if machine.virtio_net {
        return Ok(writeln!(out, "Windows already uses the virtio network card.")?);
    }
    if !crate::actions::has_virtio_net_driver(context) {
        return Err(Failure::new(
            "This build has no virtio network driver files, so QEMU can't move Windows to the virtio \
             network card.",
        ));
    }
    let cleared = crate::actions::retry_virtio_net(context, machine)?;
    let head = if cleared {
        "Cleared the failed virtio-net attempt."
    } else {
        "No failed virtio-net attempt was recorded."
    };
    if !runs_native(machine) {
        let next = if cleared {
            "The next start on QEMU tries the virtio network card again."
        } else {
            "The next start on QEMU moves Windows to the virtio network card."
        };
        return Ok(writeln!(out, "{head} {next}")?);
    }
    let id = &machine.id;
    let has_old = has_kept_old_disk(context, machine);
    let standing = backend_offer::offer(context, machine).map(|offer| offer.standing);
    let can_start_native = crate::native_vmm::card_problem(context, machine, true).is_none();
    let can_netvsp = can_enable_netvsp(context, machine);
    match (has_old, standing) {
        (false, Some(Standing::Ready)) => {
            let goal = if cleared {
                "try the virtio network card again"
            } else {
                "move it to the virtio network card"
            };
            writeln!(
                out,
                "{head} Switch to QEMU (guesthouse-vm backend {id} qemu) and start the machine once to \
                 {goal}."
            )?;
        }
        (false, Some(Standing::OnVirtio)) => {
            if can_start_native {
                writeln!(
                    out,
                    "{head} Move Windows off the native virtio disk first (guesthouse-vm set {id} \
                     virtio-disk off, start and shut it down once), then switch to QEMU."
                )?;
            } else if can_netvsp {
                writeln!(
                    out,
                    "{head} Enable the Hyper-V network card first (guesthouse-vm set {id} netvsp on), move \
                     Windows off the native virtio disk (guesthouse-vm set {id} virtio-disk off, start and \
                     shut it down once), and then switch to QEMU."
                )?;
            } else {
                writeln!(
                    out,
                    "{head} Windows boots from the native virtio disk and must move to NVMe before switching \
                     to QEMU."
                )?;
            }
        }
        (false, Some(Standing::LeavingVirtio)) => {
            if can_start_native {
                writeln!(
                    out,
                    "{head} Start and shut the machine down once on the native backend so its disk moves to \
                     NVMe, then switch to QEMU."
                )?;
            } else if can_netvsp {
                writeln!(
                    out,
                    "{head} Enable the Hyper-V network card first (guesthouse-vm set {id} netvsp on), start \
                     and shut the machine down once so its disk moves to NVMe, and then switch to QEMU."
                )?;
            } else {
                writeln!(
                    out,
                    "{head} Windows must finish moving its disk to NVMe on the native backend before \
                     switching to QEMU."
                )?;
            }
        }
        (true, _) => {
            writeln!(
                out,
                "{head} Resolve the kept disk first (guesthouse-vm old-disk {id}), then switch to QEMU."
            )?;
        }
        (_, Some(Standing::Refused(_)) | None) => {
            if crate::backend_switch::first_start_is_due(context, machine) {
                if can_start_native {
                    writeln!(
                        out,
                        "{head} Start and shut the machine down once on the native backend to finish its \
                         disk controller move, then switch to QEMU."
                    )?;
                } else if can_netvsp {
                    writeln!(
                        out,
                        "{head} Enable the Hyper-V network card first (guesthouse-vm set {id} netvsp on), \
                         start and shut the machine down once to finish its disk controller move, and then \
                         switch to QEMU."
                    )?;
                } else {
                    writeln!(out, "{head}")?;
                }
            } else {
                writeln!(out, "{head}")?;
            }
        }
    }
    Ok(())
}

pub(super) fn show_plain(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    if machine.netvsp {
        line(out, NETVSP, &"on")?;
    }
    if runs_native(machine) {
        let card = native_plain_net_card(context, machine);
        line(out, VIRTIO_NET, &format!("{} (QEMU setting; native uses {card})", switch(machine.virtio_net)))?;
    } else {
        line(out, VIRTIO_NET, &switch(machine.virtio_net))?;
    }
    Ok(())
}

pub(super) fn show_refused_note(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    let active_native_netvsp = runs_native(machine)
        && machine.netvsp
        && crate::native_vmm::card_problem(context, machine, false).is_none();
    if machine.kind == Kind::Windows
        && !machine.virtio_net
        && !active_native_netvsp
        && let Some(reason) = crate::actions::virtio_net_refused_reason(context, machine)
    {
        let why = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
        let st = status(context, machine);
        let running = st.state != State::Off || st.busy;
        if machine.starts_from_drive() || machine.installing {
            writeln!(out, "The move to the virtio network card failed{why}.")?;
        } else if !crate::actions::has_virtio_net_driver(context) {
            writeln!(
                out,
                "The move to the virtio network card failed{why}. This build has no virtio network driver \
                 files."
            )?;
        } else if running && machine.throwaway {
            writeln!(
                out,
                "The move to the virtio network card failed{why}. Shut the VM down and turn Throwaway off \
                 before retrying."
            )?;
        } else if running {
            writeln!(
                out,
                "The move to the virtio network card failed{why}. Shut the VM down before retrying."
            )?;
        } else if machine.throwaway {
            writeln!(
                out,
                "The move to the virtio network card failed{why}. Turn Throwaway off before retrying."
            )?;
        } else {
            writeln!(
                out,
                "The move to the virtio network card failed{why}. Run guesthouse-vm set {} virtio-net retry \
                 to try again.",
                machine.id
            )?;
        }
    }
    Ok(())
}

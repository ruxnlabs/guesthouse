//! Changing a machine's network, and judging forwards against what else is running. What changes a machine
//! here only looks and sets: its caller has the settings held and saves them, as `Machine::change` does.

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::library::unused_mac;
use crate::machine::{Kind, Machine, load_all};
use crate::native_vmm::{
    BUS_BRIDGE_PID_FILE, BUS_NET_PID_FILE, LEGACY_KOSM_BRIDGE_PID_FILE, LEGACY_KOSM_NET_PID_FILE,
};
use crate::network::{self, Forward, InUse, Mode, Protocol};
use crate::only_through;
use crate::processes::running_vms;
use crate::slots;
use crate::vm_args::passt_installed;
use crate::vmm_backend::runs_native;
use guesthouse_jail::launch::CUT_FILE;
use std::collections::BTreeMap;

/// The machines running in other slots, as far as the library knows them.
pub fn other_machines(context: &Context) -> Vec<Machine> {
    let own = context.slot.number();
    let others: Vec<_> =
        running_vms(context).into_iter().filter(|(slot, _)| *slot != own).map(|found| found.1).collect();
    load_all(context)
        .0
        .into_iter()
        .filter_map(|mut machine| {
            let qemu = others.iter().find(|qemu| qemu.runs(&machine))?;
            if machine.uses_startup_ram()
                && let Some(actual) = qemu.boot_ram_gib()
            {
                machine.ram_gib = actual;
            }
            Some(machine)
        })
        .collect()
}

/// The TCP ports on this PC that belong to VMs, whichever slot a machine ends up in. The agent's and
/// the helpers' are not among them: QEMU picks a free one for each when it starts.
pub fn reserved_ports() -> BTreeMap<u32, String> {
    slots::all().map(|slot| (slot.debug_port().into(), "a VM's debug port".to_owned())).collect()
}

/// Why this forward can't be used beside these running machines.
pub fn forward_problem(machine: &Machine, item: &Forward, others: &[Machine]) -> Option<String> {
    forward_problem_below(machine, item, others, network::lowest_free_port())
}

/// [`forward_problem`] with the lowest port a user may listen on already read, for a page that
/// reads files only on a job.
pub fn forward_problem_below(
    machine: &Machine,
    item: &Forward,
    others: &[Machine],
    lowest: u16,
) -> Option<String> {
    let windows = machine.kind == Kind::Windows;
    let reserved = reserved_ports();
    network::forward_problem(item, &reserved, windows, lowest).or_else(|| {
        let others: Vec<(&str, &[Forward])> =
            others.iter().map(|other| (other.name.as_str(), other.forwards.as_slice())).collect();
        let name = network::forward_clash(item, &others)?;
        Some(format!("{} is in use by {name}, which is running.", item.port_text()))
    })
}

/// The forward the user typed, or says what is wrong with it.
pub fn read_forward(
    context: &Context,
    machine: &Machine,
    protocol: Protocol,
    host_text: &str,
    guest_text: &str,
) -> Result<Forward> {
    let (Some(host), Some(guest)) = (network::read_port(host_text), network::read_port(guest_text)) else {
        return Err(Failure(format!("Ports must be whole numbers from 1 to {}.", network::MOST_PORT)));
    };
    let item = Forward::new(protocol, host, guest);
    check_forward(context, machine, &item).map(|()| item)
}

fn check_forward(context: &Context, machine: &Machine, item: &Forward) -> Result<()> {
    if machine.forwards.iter().any(|old| (old.protocol, old.host) == (item.protocol, item.host)) {
        return Err(Failure(format!("{} on the host is already forwarded.", item.port_text())));
    }
    forward_problem(machine, item, &other_machines(context)).map_or(Ok(()), |problem| Err(Failure(problem)))
}

pub fn add_forward(context: &Context, machine: &mut Machine, item: Forward) -> Result<()> {
    check_forward(context, machine, &item)?;
    machine.forwards.push(item);
    Ok(())
}

pub fn remove_forward(machine: &mut Machine, item: &Forward) {
    machine.forwards.retain(|old| old != item);
}

/// A LAN can't hold two cards with one address, so Bridged is where a machine gets its own.
pub fn set_network(context: &Context, machine: &mut Machine, mode: Mode) {
    if mode == Mode::Bridged && machine.mac.is_empty() {
        machine.mac = unused_mac(context);
    }
    machine.network_mode = mode;
}

pub fn set_bridge(machine: &mut Machine, text: &str) -> Result<()> {
    let name = text.trim();
    if let Some(problem) = network::bridge_name_problem(name) {
        return Err(Failure(problem));
    }
    name.clone_into(&mut machine.bridge);
    Ok(())
}

/// An empty name turns the setting off. The interface needn't be there now, as a VPN may be down.
pub fn set_only_through(machine: &mut Machine, text: &str) -> Result<()> {
    let name = text.trim();
    if let Some(problem) = network::interface_name_problem(name) {
        return Err(Failure(problem));
    }
    name.clone_into(&mut machine.only_through);
    Ok(())
}

/// An empty address has one found at each start.
pub fn set_dns(machine: &mut Machine, text: &str) -> Result<()> {
    let address = text.trim();
    if let Some(problem) = network::dns_problem(address) {
        return Err(Failure(problem));
    }
    address.clone_into(&mut machine.dns);
    Ok(())
}

pub fn set_mac(machine: &mut Machine, text: &str) -> Result<()> {
    let mac = network::read_mac(text).unwrap_or_else(|| text.to_owned());
    if let Some(problem) = network::mac_problem(&mac) {
        return Err(Failure(problem));
    }
    machine.mac = mac;
    Ok(())
}

/// What stops a NAT machine held to one interface: the interface gone, no way to name servers there,
/// or no passt, which nothing may replace as QEMU's own NAT has no such binding.
fn only_through_problems(
    machine: &Machine,
    passt_installed: bool,
    passt_too_old: impl Fn() -> Option<String>,
    dns: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let interface = machine.only_through.trim();
    let mut found = Vec::new();
    if machine.network_mode != Mode::Nat || machine.kind == Kind::Linux || interface.is_empty() {
        return found;
    }
    if !passt_installed {
        found.push(format!(
            "passt is not installed, and {interface} is the only way out for this machine. \
             Install passt, or choose Any in the machine's network settings."
        ));
    } else if let Some(problem) = passt_too_old() {
        found.push(problem);
    }
    if !only_through::interface_exists(interface) {
        found.push(format!("{interface} is not there. Connect the VPN first."));
    } else if dns(interface).is_none() {
        found.push(format!(
            "No DNS server can be found that works through {interface}. {}",
            only_through::NO_DNS_HELP
        ));
    }
    found
}

/// What stops this machine's network now. A VM that can't get its forward wouldn't start at all, and
/// QEMU's message wouldn't say which port or why.
pub fn network_start_problems(context: &Context, machine: &Machine, others: &[Machine]) -> Vec<String> {
    let mut found = Vec::new();
    if machine.network_mode == Mode::Bridged {
        for problem in context.bridge.problems(&machine.bridge) {
            found.push(format!("{problem} The machine's network settings say what to do."));
        }
        if let Some(same) = others.iter().find(|other| other.mac == machine.mac) {
            found.push(format!(
                "{} is running with the same MAC address, and they cannot share a network.",
                same.name
            ));
        }
    }
    // The native backend's own net helper is its NAT and holds a machine to an interface, so it
    // needs no passt for either.
    let native = runs_native(machine);
    found.extend(only_through_problems(
        machine,
        native || passt_installed(),
        || {
            if native {
                return None;
            }
            only_through::passt_too_old_now(&crate::vm_args::only_through_probe_words())
        },
        |interface| only_through::dns_now(&machine.dns, interface),
    ));
    // A machine held to one interface needs the newest passt, which the check above asks for.
    let held = machine.kind != Kind::Linux && !machine.only_through.trim().is_empty();
    if machine.network_mode == Mode::Nat && machine.passt && !held && !native {
        found.extend(crate::vm_args::passt_start_problem());
    }
    if native {
        found.extend(crate::native_vmm::card_problem(context, machine, true));
    }
    for item in &machine.forwards {
        let taken = || {
            let host = u16::try_from(item.host).ok()?;
            network::port_taken(item.protocol, host)
                .then(|| format!("{} on this PC is in use by another program.", item.port_text()))
        };
        found.extend(forward_problem(machine, item, others).or_else(taken));
    }
    found
}

/// Whether `<notes>/network-cut` is a non-empty plain file (never following symlinks).
/// Native `net-helper` pre-creates an empty file before entering its sandbox and writes a notice
/// only once its `--only-through` interface vanishes; QEMU's guard creates it with a notice on cut.
fn cut_noted(notes_folder: &std::path::Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;

    let path = notes_folder.join(CUT_FILE);
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(&path)
    else {
        return false;
    };
    file.metadata().is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// What this running machine's network really is, or `None` if it's off. It may not be what the
/// settings say now: they can change while it runs, and passt can be removed. A passt or native
/// net helper held to one interface leaves a notice in `<notes>/network-cut` once that interface
/// has gone. Only a start with that guard clears that file, so one left by an earlier machine says
/// nothing of a machine that isn't held to an interface.
pub fn network_in_use(context: &Context, machine: &Machine) -> Option<InUse> {
    let running = running_vms(context);
    let (slot, qemu) = running.iter().find(|(_, qemu)| qemu.runs(machine))?;
    let slot_ref = slots::all().find(|known| known.number() == *slot);
    let found = if qemu.is_native_vmm() {
        let (net_words, bridge_words) = slot_ref.map_or((None, None), |slot| {
            let notes = context.paths.notes_folder(slot);
            let read = |file: &str| {
                let pid = crate::processes::verified_noted_pid(&context.processes, &notes.join(file))?;
                crate::processes::process_words(context, pid)
            };
            // A machine that an earlier version started still has the notes under their old names.
            let either = |files: [&str; 2]| files.into_iter().find_map(&read);
            (
                either([BUS_NET_PID_FILE, LEGACY_KOSM_NET_PID_FILE]),
                either([BUS_BRIDGE_PID_FILE, LEGACY_KOSM_BRIDGE_PID_FILE]),
            )
        });
        network::native_in_use_of(&qemu.words, net_words.as_deref(), bridge_words.as_deref())?
    } else {
        network::in_use_of(&qemu.words)?
    };
    let cut = slot_ref.is_some_and(|slot| cut_noted(&context.paths.notes_folder(slot)));
    let held = !machine.only_through.is_empty();
    let can_cut = matches!(found, InUse::Passt | InUse::NativeNat);
    Some(if can_cut && held && cut { InUse::Cut } else { found })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::load;
    use crate::testing::{Scratch, scratch_context};
    use crate::vmm_backend::VmmBackend;
    use std::net::TcpListener;

    fn saved(context: &Context) -> Machine {
        let machine = Machine { kind: Kind::Plain, ..Machine::new("older", "Older", "/d", "/v") };
        machine.save(context).unwrap();
        machine
    }

    #[test]
    fn only_bridged_needs_a_mac_of_its_own_and_it_is_made_once() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut older = saved(&context);
        set_network(&context, &mut older, Mode::None);
        assert_eq!(older.mac, "");
        set_network(&context, &mut older, Mode::Bridged);
        assert!(!older.mac.is_empty() && older.mac != network::DEFAULT_MAC);
        let kept = older.mac.clone();
        set_network(&context, &mut older, Mode::Nat);
        set_network(&context, &mut older, Mode::Bridged);
        assert_eq!(older.mac, kept, "generated once");
    }

    #[test]
    fn a_refused_change_leaves_the_setting_alone() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut older = saved(&context);
        assert!(set_mac(&mut older, "nothing").unwrap_err().0.contains("six pairs"));
        assert!(set_bridge(&mut older, "br0,x").unwrap_err().0.contains("up to 15"));
        assert_eq!((older.mac.as_str(), older.bridge.as_str()), ("", "br0"));
    }

    #[test]
    fn the_interface_and_its_dns_server_are_checked_as_they_are_typed() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut older = saved(&context);
        set_only_through(&mut older, " wg0 ").unwrap();
        set_dns(&mut older, "10.64.0.1").unwrap();
        let kept = older.clone();
        assert_eq!((kept.only_through.as_str(), kept.dns.as_str()), ("wg0", "10.64.0.1"));
        assert!(set_only_through(&mut older, "wg 0").unwrap_err().0.contains("up to 15"));
        assert!(set_dns(&mut older, "fc00::1").unwrap_err().0.contains("IPv4"));
        set_only_through(&mut older, "").unwrap();
        set_dns(&mut older, "").unwrap();
        assert_eq!((older.only_through.as_str(), older.dns.as_str()), ("", ""));
    }

    fn no_dns(_: &str) -> Option<String> {
        None
    }

    fn found_dns(_: &str) -> Option<String> {
        Some("10.64.0.1".into())
    }

    fn held_to(interface: &str, dns: &str) -> Machine {
        Machine {
            only_through: interface.into(),
            dns: dns.into(),
            ..Machine::new("held", "Held", "/d", "/v")
        }
    }

    fn current() -> Option<String> {
        None
    }

    #[test]
    fn a_passt_too_old_to_bind_udp_is_a_problem() {
        let old = || only_through::passt_too_old(false);
        let found = only_through_problems(&held_to("lo", "10.64.0.1"), true, old, found_dns);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("2025_04_15"), "{found:?}");
    }

    #[test]
    fn a_machine_that_is_not_held_has_no_such_problems() {
        assert!(only_through_problems(&held_to("", ""), false, current, no_dns).is_empty());
        let bridged = Machine { network_mode: Mode::Bridged, ..held_to("no-such0", "") };
        assert!(only_through_problems(&bridged, false, current, no_dns).is_empty());
        let ubuntu = Machine { kind: Kind::Linux, ..held_to("no-such0", "") };
        assert!(only_through_problems(&ubuntu, false, current, no_dns).is_empty());
    }

    #[test]
    fn an_interface_that_is_not_there_says_to_connect_the_vpn() {
        let found = only_through_problems(&held_to("no-such0", "10.64.0.1"), true, current, no_dns);
        assert_eq!(found, ["no-such0 is not there. Connect the VPN first."]);
    }

    #[test]
    fn no_passt_is_a_problem_and_never_a_fallback() {
        let found = only_through_problems(&held_to("lo", "10.64.0.1"), false, current, found_dns);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("passt is not installed") && found[0].contains("lo"), "{found:?}");
    }

    #[test]
    fn a_server_that_is_found_leaves_nothing_to_say() {
        assert!(only_through_problems(&held_to("lo", ""), true, current, found_dns).is_empty());
    }

    #[test]
    fn no_server_to_use_says_to_set_one_in_the_settings() {
        let found = only_through_problems(&held_to("lo", ""), true, current, no_dns);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("lo") && found[0].contains("network settings"), "{found:?}");
    }

    #[test]
    fn forwards_are_checked_as_they_are_typed() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut older = saved(&context);
        let item = read_forward(&context, &older, Protocol::Tcp, "28080", "80").unwrap();
        older.change(&context, |machine| add_forward(&context, machine, item)).unwrap();
        assert_eq!(load(&context, "older").unwrap().forwards, [item]);
        let twice = older.change(&context, |machine| add_forward(&context, machine, item));
        assert!(twice.unwrap_err().0.contains("already forwarded"));
        let refusal = |host, guest| read_forward(&context, &older, Protocol::Tcp, host, guest).unwrap_err().0;
        assert!(refusal("28080", "81").contains("already forwarded"));
        assert!(refusal("ssh", "22").contains("whole numbers"));
        remove_forward(&mut older, &item);
        assert!(older.forwards.is_empty());
    }

    #[test]
    fn a_clash_with_a_running_machine_names_it() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let older = saved(&context);
        let other = Machine {
            id: "other".into(),
            name: "Other".into(),
            forwards: vec![Forward::new(Protocol::Tcp, 28081, 22)],
            ..older.clone()
        };
        let item = Forward::new(Protocol::Tcp, 28081, 22);
        assert!(forward_problem(&older, &item, &[other]).unwrap().contains("Other"));
    }

    #[test]
    fn a_port_another_program_has_stops_the_start_by_name() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = Forward::new(Protocol::Tcp, listener.local_addr().unwrap().port(), 80);
        let machine = Machine { forwards: vec![taken], ..saved(&context) };
        assert!(network_start_problems(&context, &machine, &[])[0].contains("another program"));
    }

    #[test]
    fn the_native_backend_holds_a_machine_without_passt() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let native =
            Machine { vmm_backend: VmmBackend::Native, virtio_net: true, ..held_to("lo", "10.64.0.1") };
        assert!(network_start_problems(&context, &native, &[]).is_empty(), "whatever passt this PC has");
        let gone = Machine { only_through: "no-such0".into(), ..native };
        assert_eq!(
            network_start_problems(&context, &gone, &[]),
            ["no-such0 is not there. Connect the VPN first."]
        );
    }

    /// The start would otherwise wait for an agent that has no way to answer, and say only that.
    #[test]
    fn a_windows_without_the_virtio_driver_does_not_start_on_the_native_backend() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let windows = Machine { kind: Kind::Windows, vmm_backend: VmmBackend::Native, ..saved(&context) };
        let found = network_start_problems(&context, &windows, &[]);
        assert!(matches!(&found[..], [why] if why.contains("no driver")), "{found:?}");
        // Recorded virtio-net-refused goes through the same card check on start.
        std::fs::create_dir_all(windows.folder(&context)).unwrap();
        let [_, refused_file] = crate::actions::virtio_net_state_files(&context, &windows);
        std::fs::write(&refused_file, "no dhcp lease\n").unwrap();
        let refused_no_driver = network_start_problems(&context, &windows, &[]);
        assert!(
            matches!(
                &refused_no_driver[..],
                [why] if why.contains("no dhcp lease")
                    && why.contains("no virtio network driver files")
                    && !why.contains("virtio-net retry")
            ),
            "{refused_no_driver:?}"
        );
        crate::actions::install_test_virtio_net_driver(&context);
        let refused = network_start_problems(&context, &windows, &[]);
        assert!(
            matches!(&refused[..], [why] if why.contains("no dhcp lease") && why.contains("virtio-net retry")),
            "{refused:?}"
        );
        std::fs::remove_file(&refused_file).unwrap();
        let moved = Machine { virtio_net: true, ..windows.clone() };
        assert!(network_start_problems(&context, &moved, &[]).is_empty());
        // With both bits set on Windows, virtio_net takes precedence even without bus_helper.
        let both = Machine { virtio_net: true, netvsp: true, ..windows.clone() };
        assert!(network_start_problems(&context, &both, &[]).is_empty());
        // Saved Windows NetVSP without guesthouse-bus-helper is refused before launch.
        crate::testing::with_native_backend(&scratch, &context);
        crate::testing::without_bus_helper(&scratch);
        let with_netvsp = Machine { netvsp: true, ..windows.clone() };
        let missing_helper = network_start_problems(&context, &with_netvsp, &[]);
        assert!(
            matches!(
                &missing_helper[..],
                [why] if why.contains(if cfg!(target_arch = "x86_64") { "guesthouse-bus-helper" } else { "x86-64" })
            ),
            "{missing_helper:?}"
        );
        scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
        assert_eq!(
            network_start_problems(&context, &with_netvsp, &[]).is_empty(),
            cfg!(target_arch = "x86_64")
        );
        let on_qemu = Machine { vmm_backend: VmmBackend::Qemu, ..windows };
        assert!(network_start_problems(&context, &on_qemu, &[]).is_empty());
    }

    #[test]
    fn every_slots_debug_port_is_reserved_and_no_port_of_the_agents() {
        let reserved = reserved_ports();
        assert!(slots::all().all(|slot| reserved.contains_key(&slot.debug_port().into())));
        assert!(!reserved.contains_key(&18765), "QEMU picks the agent's port when it starts");
    }

    #[test]
    fn native_network_in_use_reads_helper_modes_and_non_empty_cut_note() {
        use crate::native_vmm::{BRIDGE_HELPER_SOCKET, NET_HELPER_SOCKET};
        use crate::processes::stand_in::fake_process;
        use guesthouse_jail::launch::start_time;

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine {
            kind: Kind::Plain,
            vmm_backend: VmmBackend::Native,
            only_through: "wg0".into(),
            ..Machine::new("n", "Native", "/vm/d.raw", "/vm/v.fd")
        };
        let run = context.run_folder(None);
        let notes = context.notes_folder(None);
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&notes).unwrap();
        let vmm_sock = run.join(crate::vmm_control::VMM_CONTROL_SOCKET).display().to_string();
        let net_sock = run.join(NET_HELPER_SOCKET).display().to_string();
        let bridge_sock = run.join(BRIDGE_HELPER_SOCKET).display().to_string();

        let note_pid = |file: &str, pid: u32| {
            let stat = std::fs::read_to_string(context.processes.join(format!("{pid}/stat"))).unwrap();
            let started = start_time(&stat).unwrap();
            std::fs::write(notes.join(file), format!("{pid} {started}\n")).unwrap();
        };

        // Native NAT held to wg0 with empty pre-created cut file -> NativeNat.
        fake_process(
            &context,
            60,
            &[
                "/bin/guesthouse-vmm",
                "--vmm-sock",
                &vmm_sock,
                "--disk",
                "/vm/d.raw",
                "--net-helper-sock",
                &net_sock,
            ],
            &[],
            "",
        );
        fake_process(
            &context,
            61,
            &["/bin/guesthouse-bus-helper", "net-helper", "--socket", &net_sock, "--only-through", "wg0"],
            &[],
            "",
        );
        note_pid(BUS_NET_PID_FILE, 61);
        std::fs::write(notes.join(CUT_FILE), "").unwrap();
        assert_eq!(network_in_use(&context, &machine), Some(InUse::NativeNat));

        // Symlink at network-cut is never followed.
        let target = scratch.write("outside", "cut\n");
        std::fs::remove_file(notes.join(CUT_FILE)).unwrap();
        std::os::unix::fs::symlink(&target, notes.join(CUT_FILE)).unwrap();
        assert_eq!(network_in_use(&context, &machine), Some(InUse::NativeNat));

        // Non-empty plain file at <notes>/network-cut -> Cut.
        std::fs::remove_file(notes.join(CUT_FILE)).unwrap();
        std::fs::write(notes.join(CUT_FILE), "wg0 went away\n").unwrap();
        assert_eq!(network_in_use(&context, &machine), Some(InUse::Cut));

        // Restricted helper (including one carrying a private share channel) -> Restricted (never Cut).
        fake_process(
            &context,
            61,
            &[
                "/bin/guesthouse-bus-helper",
                "net-helper",
                "--socket",
                &net_sock,
                "--restrict",
                "1",
                "--share-channel",
                "10.0.2.4:80:15",
            ],
            &[],
            "",
        );
        note_pid(BUS_NET_PID_FILE, 61);
        assert_eq!(network_in_use(&context, &machine), Some(InUse::Restricted));

        // Bridge helper -> Bridge.
        fake_process(
            &context,
            62,
            &["/bin/guesthouse-bus-helper", "net-helper", "--socket", &bridge_sock, "--bridge", "br0"],
            &[],
            "",
        );
        note_pid(BUS_BRIDGE_PID_FILE, 62);
        assert_eq!(network_in_use(&context, &machine), Some(InUse::Bridge));

        // The same machine, started before the notes had their new names.
        for (new, old) in
            [(BUS_NET_PID_FILE, LEGACY_KOSM_NET_PID_FILE), (BUS_BRIDGE_PID_FILE, LEGACY_KOSM_BRIDGE_PID_FILE)]
        {
            std::fs::rename(notes.join(new), notes.join(old)).unwrap();
        }
        assert_eq!(network_in_use(&context, &machine), Some(InUse::Bridge));
    }
}

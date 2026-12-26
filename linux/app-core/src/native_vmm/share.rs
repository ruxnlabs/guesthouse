//! The shared folder of a native machine, served where a guest finds it on QEMU too: over WebDAV at
//! [`share_address`](crate::agent::share_address), which the guest needs nothing of ours for.

use super::{NativeHelperKind, NativeHelperSpec};
use crate::context::Context;
use crate::machine::Machine;
use crate::share::{Access, FOLDER_OPENS_WITHIN, SHARE_ADDRESS};
use crate::vm_args::{Boot, VmPlan};
use crate::vmm_backend::find_native_vmm_binaries;
use std::time::Duration;

const HTTP_PORT: u16 = 80;
/// What the folder's server is told the folder in.
const FOLDER_SETTING: &str = "SHARE";
/// How long any helper may take to listen on its socket.
const HELPER_LISTENS_WITHIN: Duration = Duration::from_secs(5);

impl NativeHelperSpec {
    /// How long the helper is waited for. One that a folder is served beside only starts once that is open.
    pub(crate) fn ready_within(&self) -> Duration {
        let extra = match self.kind {
            // PipeWire may wait up to three seconds for each of playback and capture.
            NativeHelperKind::Audio => Duration::from_secs(6),
            NativeHelperKind::Net if self.env.iter().any(|(name, _)| name == FOLDER_SETTING) => {
                FOLDER_OPENS_WITHIN
            }
            // They say so once they have the card, and one that sleeps takes seconds to wake.
            NativeHelperKind::Virgl | NativeHelperKind::Nvfwd => Duration::from_secs(15),
            _ => Duration::ZERO,
        };
        HELPER_LISTENS_WITHIN + extra
    }
}

/// Says why the net helper can't bring the guest to the folder, if it can't.
pub(super) fn problem(plan: &VmPlan, has_helper: bool) -> Option<String> {
    plan.share.as_ref()?;
    if has_helper {
        return None;
    }
    Some(
        "The native backend can't give this guest its shared folder: guesthouse-bus-helper was not found \
         beside guesthouse-vmm. Turn the shared folder off or use the QEMU backend."
            .to_owned(),
    )
}

/// The same for a machine that is to go to the native backend.
pub(crate) fn share_problem(context: &Context, machine: &Machine) -> Option<String> {
    let plan = VmPlan::new(context, machine, Boot::Plain { iso: String::new() }, context.slot, 0);
    let helper = find_native_vmm_binaries(&context.paths).is_some_and(|found| found.bus_helper.is_some());
    problem(&plan, helper)
}

/// Has the net helper bring the guest to the folder, and the folder's server run for as long as the
/// helper does. The helper is started by the server's program, which becomes it: see `bin/share.rs`.
pub(super) fn serve_beside(net: &mut NativeHelperSpec, plan: &VmPlan) {
    let Some(folder) = &plan.share else { return };
    let address = format!("{SHARE_ADDRESS}:{HTTP_PORT}");
    let helper = std::mem::replace(&mut net.program, plan.share_program.clone());
    let before = ["--channel".to_owned(), address, "--".to_owned(), helper.display().to_string()];
    net.args.splice(..0, before);
    // Out of the command line, which other users of the PC can read.
    let access = if plan.share_read_only { Access::ReadOnly } else { Access::ReadWrite };
    net.env.extend([
        (FOLDER_SETTING.to_owned(), folder.clone()),
        ("SHARE_KEY".to_owned(), plan.share_key.clone()),
        ("SHARE_ACCESS".to_owned(), access.word().to_owned()),
    ]);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fake_binaries, flag_value};
    use super::super::{NativeHelperKind, NativeVmmLaunchPlan};
    use super::*;
    use crate::machine::Kind;
    use crate::network::{CONTROL_MAC, Mode};
    use crate::only_through::OnlyThrough;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_folder_is_served_where_a_guest_on_qemu_finds_it_and_its_key_is_in_no_command_line() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for (mode, only_through) in
            [(Mode::Nat, false), (Mode::Nat, true), (Mode::None, false), (Mode::Bridged, false)]
        {
            for read_only in [false, true] {
                let machine = Machine {
                    kind: Kind::Plain,
                    sound: false,
                    network_mode: mode,
                    bridge: "br0".into(),
                    mac: "52:54:00:11:22:33".into(),
                    share: "/home/me/shared".into(),
                    share_read_only: read_only,
                    ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
                };
                std::fs::create_dir_all(machine.folder(&context)).unwrap();
                let mut plan =
                    VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
                if only_through {
                    plan.network.only_through = Some(OnlyThrough { interface: "wg0".into(), ipv6: false });
                    plan.network.resolver = Some("10.64.0.1".into());
                }
                let native = NativeVmmLaunchPlan::build_for_abi(&plan, &machine, &bins, 4).unwrap();
                let net = native.helpers.iter().find(|helper| helper.kind == NativeHelperKind::Net).unwrap();
                assert_eq!(net.program, plan.share_program, "{mode:?}");
                for helper in &native.helpers {
                    let opens_first = helper.kind == NativeHelperKind::Net;
                    assert_eq!(
                        helper.ready_within() > FOLDER_OPENS_WITHIN,
                        opens_first,
                        "{mode:?} {:?}",
                        helper.kind
                    );
                }
                let helper = bins.bus_helper.as_ref().unwrap().display().to_string();
                assert_eq!(net.args[..5], ["--channel", "10.0.2.4:80", "--", &helper, "net-helper"]);
                assert!(flag_value(&net.args, "--guestfwd").is_none());
                assert_eq!(flag_value(&net.args, "--require-sandbox"), Some("1"));
                let restricted = matches!(mode, Mode::None | Mode::Bridged);
                assert_eq!(flag_value(&net.args, "--restrict"), restricted.then_some("1"), "{mode:?}");
                if mode == Mode::Bridged {
                    assert_eq!(flag_value(&net.args, "--mac"), Some(CONTROL_MAC));
                    let bridge =
                        native.helpers.iter().find(|helper| helper.kind == NativeHelperKind::Bridge).unwrap();
                    assert_eq!(bridge.program, bins.bus_helper.clone().unwrap());
                    assert_eq!(flag_value(&bridge.args, "--channel"), None);
                    assert!(bridge.env.is_empty());
                    assert_eq!(flag_value(&native.args, "--link-net-helper-sock"), net.socket.to_str());
                }
                let env =
                    |name: &str| net.env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
                assert_eq!(env("SHARE"), Some("/home/me/shared"));
                assert_eq!(env("SHARE_ACCESS"), Some(if read_only { "read-only" } else { "read-write" }));
                let key = env("SHARE_KEY").unwrap();
                assert!(!key.is_empty() && crate::agent::share_address(key).starts_with("http://10.0.2.4/"));
                let said = native.helpers.iter().flat_map(|helper| &helper.args).chain(&native.args);
                assert!(said.into_iter().all(|word| !word.contains(key)));
            }
        }
    }

    #[test]
    fn share_problem_allows_every_network_mode_with_helper_and_refuses_without_helper() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        let program_dir = scratch.path("program");
        std::fs::create_dir_all(&program_dir).unwrap();
        let make_exec = |name: &str| {
            let path = program_dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        make_exec("guesthouse-vmm");
        make_exec("guesthouse-bus-helper");
        context.paths.program = program_dir;

        // Without bus_helper, every mode with a shared folder reports the missing helper.
        for mode in [Mode::Nat, Mode::None, Mode::Bridged] {
            let machine = Machine {
                kind: Kind::Plain,
                network_mode: mode,
                share: "/home/me/shared".into(),
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
            let why = problem(&plan, false).unwrap();
            assert!(why.contains("guesthouse-bus-helper") && why.contains("QEMU"), "{mode:?}: {why}");
            assert_eq!(problem(&plan, true), None, "{mode:?}");
        }

        // With bus_helper beside guesthouse-vmm, share_problem clears NAT, VPN, None, and Bridged.
        for (mode, only_through) in
            [(Mode::Nat, ""), (Mode::Nat, "wg0"), (Mode::None, ""), (Mode::Bridged, "")]
        {
            let machine = Machine {
                kind: Kind::Plain,
                network_mode: mode,
                only_through: only_through.into(),
                share: "/home/me/shared".into(),
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            assert_eq!(share_problem(&context, &machine), None, "{mode:?} {only_through}");
        }
    }

    #[test]
    fn a_guest_that_can_not_reach_its_folder_without_helper_is_not_started_with_an_unserved_address() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let no_helper = crate::vmm_backend::NativeVmmBinaries { bus_helper: None, ..fake_binaries(&scratch) };
        for mode in [Mode::Nat, Mode::None] {
            let machine = Machine {
                kind: Kind::Plain,
                sound: false,
                start_without_jail: true,
                network_mode: mode,
                share: "/home/me/shared".into(),
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            let start = |machine: &Machine, boot| {
                let plan = VmPlan::new(&context, machine, boot, slots::first(), 0);
                NativeVmmLaunchPlan::build(&plan, machine, &no_helper)
            };
            let plain = || Boot::Plain { iso: String::new() };
            let refused = start(&machine, plain()).unwrap_err();
            assert!(
                refused.0.contains("shared folder") && refused.0.contains("guesthouse-bus-helper"),
                "{mode:?}: {refused}"
            );
            start(&Machine { share: String::new(), ..machine.clone() }, plain()).unwrap();
            // Its agent says so itself once Windows is up, and the machine is of use without.
            if mode == Mode::Nat {
                let windows = start(&Machine { kind: Kind::Windows, ..machine }, Boot::Gpu).unwrap();
                assert!(windows.helpers.iter().all(|helper| flag_value(&helper.args, "--channel").is_none()));
            }
        }
    }
}

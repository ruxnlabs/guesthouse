//! The virtio-serial controller of a Windows machine. The guest's service takes it as the sign that
//! Windows runs in Guesthouse's VM and not on the PC itself, and starts the agent only while it's
//! there (guest/windows/app/src/controller.rs). On GPU boots it also carries the dedicated
//! `agent.sock` v2 port (`com.ruxn.guesthouse.agent.v2`), leaving the legacy TCP agent untouched.
//!
//! An Ubuntu guest, and a Linux the user installed, have the same controller and port, for
//! `guesthouse-exec-agent` (guest/linux/exec-agent). A plain machine without the Linux GPU switch has
//! neither: what is in it isn't known, and nothing of ours is there to answer.

use super::arguments::words;
use super::{Boot, VmPlan};

/// Beside the plugins' controller at 0x1c and the private link's card at 0x1e, so no device the guest
/// has already seen moves.
const AGENT_CONTROLLER: &str = "virtio-serial-pci,id=agent-serial,bus=pcie.0,addr=0x1d";
/// QEMU listens here in the run folder for the host `agent.sock` v2 broker.
pub const AGENT_V2_SOCKET: &str = "agent-guest.sock";
/// QEMU's name for the `agent.sock` v2 socket chardev.
pub const AGENT_V2_CHARDEV: &str = "agent-v2";
/// The port name inside the guest, carried on the existing `agent-serial` controller.
pub const AGENT_V2_PORT_NAME: &str = "com.ruxn.guesthouse.agent.v2";

impl VmPlan {
    /// Whether the guest has the `agent.sock` v2 port, and the host a broker at its other end.
    pub(crate) fn has_agent_port(&self) -> bool {
        self.boot == Boot::Gpu || self.is_linux_with_agent_port()
    }

    fn is_linux_with_agent_port(&self) -> bool {
        matches!(self.boot, Boot::Ubuntu(_) | Boot::OwnLinux { .. })
    }

    /// Windows' controller, in the place on its line where its guests have always seen it.
    pub(super) fn agent_controller_arguments(&self) -> Vec<String> {
        match self.boot {
            Boot::Install { .. } => words(&["-device", AGENT_CONTROLLER]),
            Boot::Gpu => self.agent_port_arguments(),
            _ => Vec::new(),
        }
    }

    /// The same for a Linux guest. It goes after all that such a guest was installed with, and its slot is
    /// a fixed one, so an installed guest finds one device more and every other where it was.
    pub(super) fn linux_agent_port_arguments(&self) -> Vec<String> {
        if self.is_linux_with_agent_port() { self.agent_port_arguments() } else { Vec::new() }
    }

    fn agent_port_arguments(&self) -> Vec<String> {
        words(&[
            "-device",
            AGENT_CONTROLLER,
            "-chardev",
            &self.listening_socket(AGENT_V2_CHARDEV, AGENT_V2_SOCKET),
            "-device",
            &format!(
                "virtserialport,bus=agent-serial.0,chardev={AGENT_V2_CHARDEV},name={AGENT_V2_PORT_NAME}"
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::{UbuntuBoot, UbuntuInstall};
    use std::path::PathBuf;

    fn plan_args(machine: &Machine, boot: Boot) -> Vec<String> {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        VmPlan::new(&context, machine, boot, slots::first(), 0).qemu_arguments()
    }

    fn count_word(args: &[String], needle: &str) -> usize {
        args.iter().filter(|word| *word == needle).count()
    }

    /// Without it the guest's agent never starts, and an install waits for it until it gives up.
    #[test]
    fn windows_has_the_controller_its_agent_waits_for_from_the_install_on() {
        let windows = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
        let install = Boot::Install { iso: "/w.iso".into(), answer: PathBuf::from("/m/answer.iso") };
        let install_args = plan_args(&windows, install);
        assert_eq!(count_word(&install_args, AGENT_CONTROLLER), 1);
        assert!(!install_args.iter().any(|w| w.contains(AGENT_V2_PORT_NAME)));

        let gpu_args = plan_args(&windows, Boot::Gpu);
        assert_eq!(count_word(&gpu_args, AGENT_CONTROLLER), 1);
        let chardev =
            gpu_args.iter().find(|w| w.starts_with(&format!("socket,id={AGENT_V2_CHARDEV},"))).unwrap();
        assert!(chardev.contains(&format!("/{AGENT_V2_SOCKET},server=on,wait=off")), "{chardev}");
        assert!(gpu_args.iter().any(|w| {
            w == &format!(
                "virtserialport,bus=agent-serial.0,chardev={AGENT_V2_CHARDEV},name={AGENT_V2_PORT_NAME}"
            )
        }));
    }

    /// The guest tells the agent's controller from a plugin's by its place.
    #[test]
    fn the_guests_script_looks_for_the_driver_where_the_controller_is() {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/windows/virtio-serial.ps1");
        let script = std::fs::read_to_string(script).unwrap();
        assert!(AGENT_CONTROLLER.ends_with(",bus=pcie.0,addr=0x1d"));
        assert!(script.contains("$agentPlace = 'PCIROOT(0)#PCI(1D00)'"));
    }

    #[test]
    fn a_plain_machine_has_none() {
        let plain = Machine { kind: Kind::Plain, ..Machine::new("p", "P", "/m/disk.qcow2", "/m/vars.fd") };
        let args = plan_args(&plain, Boot::Plain { iso: String::new() });
        assert_eq!(count_word(&args, AGENT_CONTROLLER), 0);
        assert!(!args.iter().any(|w| w.contains(AGENT_V2_PORT_NAME)));
    }

    /// What a guest without a GPU is started with, on each of the two lines a Linux guest can have.
    fn linux_guests() -> [(Machine, Boot); 2] {
        let gpu = || UbuntuBoot::NoGpu { reason_file: "/r/reason".into() };
        let new = || Machine::new("m", "M", "/m/disk.qcow2", "/m/vars.fd");
        [
            (Machine { kind: Kind::Linux, ..new() }, Boot::Ubuntu(gpu())),
            (
                Machine { kind: Kind::Plain, linux_gpu: true, ..new() },
                Boot::OwnLinux { iso: String::new(), gpu: gpu() },
            ),
        ]
    }

    #[test]
    fn a_linux_guest_has_the_same_controller_and_port_as_windows() {
        let windows = plan_args(&Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd"), Boot::Gpu);
        let port =
            format!("virtserialport,bus=agent-serial.0,chardev={AGENT_V2_CHARDEV},name={AGENT_V2_PORT_NAME}");
        let words_of = |args: &[String]| {
            let at = args.iter().position(|word| word == AGENT_CONTROLLER).unwrap();
            args[at - 1..at + 5].to_vec()
        };
        assert_eq!(words_of(&windows)[5], port);
        for (machine, boot) in linux_guests() {
            let args = plan_args(&machine, boot);
            assert_eq!(count_word(&args, AGENT_CONTROLLER), 1);
            let (found, wanted) = (words_of(&args), words_of(&windows));
            // The socket's path is in another scratch folder.
            assert!(found[3].ends_with(&format!("/{AGENT_V2_SOCKET},server=on,wait=off")), "{}", found[3]);
            assert_eq!((&found[..3], &found[4..]), (&wanted[..3], &wanted[4..]));
        }
    }

    /// Without its own words, the line is the one the guest was installed with: nothing else came, went or
    /// changed its order, which is what QEMU gives the other devices their slots by.
    #[test]
    fn the_port_leaves_the_rest_of_a_linux_guests_line_as_it_was() {
        for (machine, boot) in linux_guests() {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
            let own = plan.linux_agent_port_arguments();
            let mut rest = plan.qemu_arguments();
            let at = rest.windows(own.len()).position(|part| part == own).unwrap();
            assert!(!rest[at..].iter().skip(own.len()).any(|word| word == "-device"), "{rest:?}");
            rest.drain(at..at + own.len());
            assert!(
                !rest.iter().any(|word| word.contains("agent") || word.contains("addr=0x1d")),
                "{rest:?}"
            );
        }
    }

    #[test]
    fn a_setup_of_a_linux_guest_has_no_port() {
        let ubuntu = Machine { kind: Kind::Linux, ..Machine::new("u", "U", "/m/disk.qcow2", "") };
        let install = UbuntuInstall {
            iso: "/u.iso".into(),
            seed: "/m/cidata.iso".into(),
            kernel: "/m/vmlinuz".into(),
            initrd: "/m/initrd".into(),
        };
        let args = plan_args(&ubuntu, Boot::UbuntuInstall(install));
        assert!(!args.iter().any(|word| word.contains("agent")), "{args:?}");
    }
}

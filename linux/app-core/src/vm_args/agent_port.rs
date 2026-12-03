//! The agent's own serial port in a Windows guest: a virtio-serial device with one port, whose host
//! end QEMU listens for on a socket in the run folder. The guest's agent holds the port's other end,
//! so the app reaches it without QEMU's network. `crate::agent_port` holds the conversation on it.

use super::arguments::words;
use super::{Boot, VmPlan};

/// QEMU listens here, in the run folder, for the app.
pub const AGENT_SOCKET: &str = "agent.sock";
/// QEMU's name for the socket, which its monitor's list of character devices goes by.
pub const AGENT_CHARDEV: &str = "agent";
/// The port's name in the guest, where the agent opens it as `\\.\Global\NAME`. The Mac host names
/// its clipboard's port the same way.
pub const AGENT_PORT_NAME: &str = "com.ruxn.guesthouse.agent";
const AGENT_SERIAL_DEVICE: &str = "agent-serial";
/// A slot of its own, as the second NIC has, so no device the guest has seen moves, and a machine's
/// later devices don't move this one.
const AGENT_SERIAL_SLOT: &str = "0x1d";

impl VmPlan {
    /// Windows with the GPU, and Windows' setup, which installs the port's driver.
    pub(super) fn has_agent_port(&self) -> bool {
        matches!(self.boot, Boot::Gpu | Boot::Install { .. })
    }

    pub(super) fn agent_port_arguments(&self) -> Vec<String> {
        if !self.has_agent_port() {
            return Vec::new();
        }
        words(&[
            "-device",
            &format!("virtio-serial-pci,id={AGENT_SERIAL_DEVICE},bus=pcie.0,addr={AGENT_SERIAL_SLOT}"),
            "-chardev",
            &self.listening_socket(AGENT_CHARDEV, AGENT_SOCKET),
            "-device",
            &format!(
                "virtserialport,bus={AGENT_SERIAL_DEVICE}.0,chardev={AGENT_CHARDEV},name={AGENT_PORT_NAME}"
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

    fn arguments(machine: &Machine, boot: Boot) -> Vec<String> {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        VmPlan::new(&context, machine, boot, slots::first(), 0).qemu_arguments()
    }

    fn windows() -> Machine {
        Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd")
    }

    fn has_port(arguments: &[String]) -> bool {
        arguments.iter().any(|word| word.contains(AGENT_PORT_NAME))
    }

    #[test]
    fn windows_and_its_setup_have_the_agents_port_and_other_machines_do_not() {
        let install = Boot::Install { iso: "/iso/win.iso".into(), answer: "/m/answer.iso".into() };
        assert!(has_port(&arguments(&windows(), Boot::Gpu)));
        assert!(has_port(&arguments(&windows(), install)));
        let plain = Machine { kind: Kind::Plain, ..windows() };
        assert!(!has_port(&arguments(&plain, Boot::Plain { iso: String::new() })));
    }

    #[test]
    fn the_port_has_a_slot_of_its_own_and_its_socket_in_the_run_folder() {
        let arguments = arguments(&windows(), Boot::Gpu);
        let devices: Vec<&String> =
            arguments.windows(2).filter(|pair| pair[0] == "-device").map(|pair| &pair[1]).collect();
        let at = format!("addr={AGENT_SERIAL_SLOT}");
        let in_slot: Vec<&&String> = devices.iter().filter(|device| device.contains(&at)).collect();
        assert_eq!(in_slot.len(), 1, "{in_slot:?}");
        assert!(in_slot[0].starts_with("virtio-serial-pci,"));
        let chardev = arguments.iter().find(|word| word.starts_with("socket,id=agent,")).unwrap();
        assert!(chardev.contains(&format!("/{AGENT_SOCKET},server=on,wait=off")), "{chardev}");
    }
}

//! The remote view's way in from this PC to the guest's remoteman port, on a loopback port.
//!
//! The guest's answers have to come back along it. QEMU's user network drops every UDP datagram a
//! guest sends on a restricted network, answers to a forward included, and with the host's loopback
//! kept from the guest it refuses answers to 10.0.2.2, which is what a sender on 127.0.0.1 looks like
//! to the guest. So with passt, passt carries the forward on the guest's own network, where it keeps
//! each sender apart and answers come back; the app picks its port, as passt can't, and notes it in
//! the run folder for the remote view. Without passt, QEMU's user network carries it on a port QEMU
//! picks, and the remote view sends from this PC's network address, which the guest may answer.

use super::VmPlan;
use guesthouse_remote_view_core::PORT as REMOTEMAN_PORT;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::Path;

/// In the run folder: the loopback port passt forwards the guest's remoteman port from.
pub const REMOTE_VIEW_PORT_FILE: &str = "remote-view-port";

/// A loopback UDP port free now, for passt to take when the machine starts.
pub(super) fn free_loopback_udp_port() -> Option<u16> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
    Some(socket.local_addr().ok()?.port())
}

/// passt's words for the forward: `--udp-ports 127.0.0.1/PORT:7791`, as passt's own words or
/// QEMU's `udp-ports=` for its passt network.
pub(super) fn passt_udp_ports(port: u16) -> String {
    format!("127.0.0.1/{port}:{REMOTEMAN_PORT}")
}

/// The port passt forwards from in the machine whose run folder this is, as the start noted it.
pub fn passt_remote_view_port(run_folder: &Path) -> Option<u16> {
    std::fs::read_to_string(run_folder.join(REMOTE_VIEW_PORT_FILE)).ok()?.trim().parse().ok()
}

/// Notes passt's port for the remote view, or that there is none, which an earlier machine in this
/// run folder may have left.
pub fn note_passt_remote_view_port(run_folder: &Path, port: Option<u16>) -> io::Result<()> {
    let path = run_folder.join(REMOTE_VIEW_PORT_FILE);
    match port {
        Some(port) => std::fs::write(path, format!("{port}\n")),
        None => match std::fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

impl VmPlan {
    /// Whether QEMU's own user network carries the remote view's forward: for a Windows machine
    /// whose passt doesn't.
    pub(super) fn qemu_carries_remote_view(&self) -> bool {
        self.remote_view_forward && self.remote_view_passt_port.is_none()
    }

    /// Notes in the run folder where the remote view's forward is, for the remote view to find.
    pub fn note_remote_view_forward(&self) -> io::Result<()> {
        note_passt_remote_view_port(&self.run_folder, self.remote_view_passt_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_noted_port_reads_back_and_no_port_takes_the_note_away() {
        let scratch = crate::testing::Scratch::new();
        let folder = scratch.root();
        note_passt_remote_view_port(folder, Some(40125)).unwrap();
        assert_eq!(passt_remote_view_port(folder), Some(40125));
        note_passt_remote_view_port(folder, None).unwrap();
        assert_eq!(passt_remote_view_port(folder), None);
        note_passt_remote_view_port(folder, None).unwrap();
    }

    #[test]
    fn passts_forward_is_from_loopback_to_remotemans_port() {
        assert_eq!(passt_udp_ports(40126), "127.0.0.1/40126:7791");
    }
}

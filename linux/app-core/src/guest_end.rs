//! The way to a port of the guest that QEMU forwards from this PC's loopback: the agent's, the files
//! helper's and the app windows helper's. Each request starts with the machine's token, so a
//! connection is only handed out once its far end is known to be the machine's own QEMU.
//!
//! QEMU is the process that listens on the monitor socket in the slot's run folder, which only this
//! user can open, and its words have to open the machine's disk. QEMU picks the loopback port of each
//! of these forwards when it starts, and its monitor says which it picked. The connection is QEMU's
//! when the socket that accepted it is one of that process's open files, as `/proc` shows. With no
//! QEMU, nothing connects at all.

use crate::context::Context;
use crate::machine::Machine;
use crate::monitor::{Command, MAIN_SOCKET, ask_with_listener};
use crate::native_vmm::{
    BUS_NET_PID_FILE, LEGACY_KOSM_NET_PID_FILE, LEGACY_NET_HELPER_SOCKET, NET_HELPER_SOCKET,
};
use crate::paths::notes_beside;
use crate::processes::verified_noted_pid;
use guesthouse_daemon::slot::Slot;
use serde_json::json;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

/// How long QEMU may take to take a connection. It takes one as soon as it sees it.
const ACCEPT_PATIENCE: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(5);
/// How long a socket that was just taken may be missing among the open files of who took it. The kernel puts
/// it there last, and its table of sockets has it before.
const OPEN_FILE_PATIENCE: Duration = Duration::from_millis(200);

/// One port of one machine's guest, as this PC reaches it.
#[derive(Debug, Clone)]
pub struct GuestEnd {
    /// The port in the guest.
    pub guest_port: u16,
    /// QEMU's monitor in the slot's run folder.
    pub monitor: PathBuf,
    /// Where processes and sockets are read from: `/proc`, or a test's stand-in.
    processes: PathBuf,
    log_file: PathBuf,
    machine: Machine,
    /// How `TcpAgent` speaks to the agent on this end; other ports leave this unused.
    agent_mode: crate::agent_link::AgentMode,
    /// Whether `hv-agent.sock` may be tried before TCP: only for a marked machine on `SealedOnly`.
    try_hvsock: bool,
}

fn refused(why: &str) -> io::Error {
    io::Error::new(ErrorKind::ConnectionRefused, why.to_owned())
}

impl GuestEnd {
    /// `guest_port` of the machine in `slot`, or in this process's slot.
    pub fn new(context: &Context, machine: &Machine, slot: Option<Slot>, guest_port: u16) -> Self {
        Self {
            guest_port,
            monitor: context.run_folder(slot).join(MAIN_SOCKET),
            processes: context.processes.clone(),
            log_file: context.paths.log_file(),
            machine: machine.clone(),
            agent_mode: crate::agent_link::AgentMode::Legacy,
            try_hvsock: false,
        }
    }

    /// The machine's agent.
    pub fn agent(context: &Context, machine: &Machine, slot: Option<Slot>) -> Self {
        let mut end = Self::new(context, machine, slot, crate::network::GUEST_AGENT_PORT);
        let mode = crate::agent_link::mode_for(context, machine);
        end.agent_mode = mode;
        end.try_hvsock = mode == crate::agent_link::AgentMode::SealedOnly;
        end
    }

    /// The machine's agent, strictly on `gh-agent-2` over TCP with no fallback.
    pub(crate) fn agent_sealed(context: &Context, machine: &Machine, slot: Option<Slot>) -> Self {
        let mut end = Self::new(context, machine, slot, crate::network::GUEST_AGENT_PORT);
        end.agent_mode = crate::agent_link::AgentMode::SealedOnly;
        end
    }

    pub(crate) fn agent_mode(&self) -> crate::agent_link::AgentMode {
        self.agent_mode
    }

    pub(crate) fn try_hvsock(&self) -> bool {
        self.try_hvsock
    }

    pub(crate) fn machine_id(&self) -> &str {
        &self.machine.id
    }

    pub(crate) fn write_log(&self, text: &str) {
        let _ = crate::log::write_log_to(&self.log_file, text);
    }

    #[cfg(test)]
    pub(crate) fn with_agent_mode(mut self, mode: crate::agent_link::AgentMode) -> Self {
        self.agent_mode = mode;
        self.try_hvsock = mode == crate::agent_link::AgentMode::SealedOnly;
        self
    }

    /// The pid of the slot's QEMU or native VMM running this machine's disk.
    pub(crate) fn vm_pid(&self) -> io::Result<u32> {
        self.ask_qemu(&Command::bare("query-chardev")).map(|(pid, _)| pid)
    }

    /// A connection to the port, once the socket that took it is known to be the machine's QEMU's.
    /// Nothing has been written to it.
    pub fn connect(&self, patience: Duration) -> io::Result<TcpStream> {
        let (qemu, port) = self.qemu()?;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect_timeout(&address, patience)?;
        let local = stream.local_addr()?.port();
        let taken = self.taken_by(&stream, port, local)?;
        let end = Instant::now() + OPEN_FILE_PATIENCE;
        while !self.holds(qemu, port, taken) {
            if Instant::now() >= end {
                return Err(refused("the port is not the machine's QEMU's"));
            }
            thread::sleep(LOOK_AGAIN);
        }
        Ok(stream)
    }

    /// Asks the slot's QEMU something on its monitor. The answer comes with the pid of the process that
    /// gave it, and only from a QEMU that was started with this machine's disk: the slot can be another
    /// machine's by now, and its answer would be about that one.
    pub(crate) fn ask_qemu(&self, command: &crate::monitor::Command) -> io::Result<(u32, serde_json::Value)> {
        let Some(answered) = ask_with_listener(&self.monitor, command) else {
            return Err(refused("no QEMU answers in the slot"));
        };
        let started_with = fs::read(self.processes.join(format!("{}/cmdline", answered.0)))?;
        let words: Vec<&[u8]> = started_with.split(|byte| *byte == 0).collect();
        if crate::processes::words_run_machine_in_folder(&words, self.run_folder(), &self.machine) {
            Ok(answered)
        } else {
            Err(refused("the slot's QEMU runs another machine"))
        }
    }

    /// The pid of the slot's QEMU, and the port on this PC it forwards to the guest's port, if it has a
    /// forward for it.
    fn forward(&self) -> io::Result<(u32, Option<u16>)> {
        self.ask_qemu(&usernet()).map(|(pid, said)| {
            let table = said["return"].as_str().unwrap_or_default();
            (pid, forwarded_port(table, self.guest_port))
        })
    }

    /// The port on this PC that the machine's QEMU forwards to the guest's port, or `None` when that
    /// QEMU has no such forward.
    pub(crate) fn forwarded_from(&self) -> io::Result<Option<u16>> {
        self.forward().map(|(_, port)| port)
    }

    /// The loopback port the machine's QEMU (or verified `net-helper`) forwards to the guest's
    /// port, verified to be actively listened on in `/proc/net/tcp` exclusively by that process, or
    /// `None` when the machine has no such forward.
    pub(crate) fn verified_forwarded_from(&self) -> io::Result<Option<u16>> {
        let (monitor_pid, port) = match self.forward()? {
            (pid, Some(port)) => (pid, port),
            (_, None) => return Ok(None),
        };
        let table = fs::read_to_string(self.processes.join("net/tcp"))?;
        let listeners = listeners_on(&table, port);
        if listeners.is_empty() || !listeners.iter().all(|end| self.holds(monitor_pid, port, *end)) {
            return Err(refused("the port is not the machine's QEMU's"));
        }
        Ok(Some(port))
    }

    /// The slot's folder, where QEMU's monitor is, and the sockets and logs of this run beside it.
    pub fn run_folder(&self) -> &Path {
        self.monitor.parent().unwrap_or_else(|| Path::new("/"))
    }

    /// The same for who needs the forward to be there.
    fn qemu(&self) -> io::Result<(u32, u16)> {
        match self.forward()? {
            (pid, Some(port)) => Ok((pid, port)),
            (_, None) => Err(refused("QEMU has no such forward")),
        }
    }

    /// The socket that took this connection, by its inode, once one has. Until the listener takes
    /// it, the kernel holds it with none.
    fn taken_by(&self, stream: &TcpStream, port: u16, local: u16) -> io::Result<FarEnd> {
        let end = Instant::now() + ACCEPT_PATIENCE;
        loop {
            let table = fs::read_to_string(self.processes.join("net/tcp"))?;
            if let Some(taken) = far_end(&table, port, local).filter(|taken| taken.inode != 0) {
                return Ok(taken);
            }
            if closed(stream)? {
                return Err(refused("the port closed the connection"));
            }
            if Instant::now() >= end {
                return Err(refused("nothing took the connection"));
            }
            thread::sleep(LOOK_AGAIN);
        }
    }

    /// Whether `monitor_pid` (QEMU or in-process VMM) or this slot's verified `net-helper` process
    /// holds the socket that took the connection to `port`.
    fn holds(&self, monitor_pid: u32, port: u16, taken: FarEnd) -> bool {
        if self.open_files_have(monitor_pid, taken.inode) == Some(true) {
            return true;
        }
        let Some(helper) = self.verified_net_helper_pid() else { return false };
        match self.open_files_have(helper, taken.inode) {
            Some(held) => held,
            None => taken.uid == rustix::process::getuid().as_raw() && self.was_given(helper, port),
        }
    }

    /// Whether `pid` has `socket:[inode]` open in `<processes>/<pid>/fd`, or `None` when it keeps its
    /// open files from this user too, as the jailed helper and `guesthouse-vmm` do.
    fn open_files_have(&self, pid: u32, inode: u64) -> Option<bool> {
        let wanted = format!("socket:[{inode}]");
        let files = match fs::read_dir(self.processes.join(pid.to_string()).join("fd")) {
            Ok(files) => files,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => return None,
            Err(_) => return Some(false),
        };
        let mut links = files.flatten().filter_map(|file| fs::read_link(file.path()).ok());
        Some(links.any(|link| link.as_os_str() == wanted.as_str()))
    }

    /// Whether the helper was started with this very forward. That is as good as seeing the socket: the
    /// helper listens on every forward before it closes its files to others, ends if it can't, and has a
    /// descriptor of each listener that only the end of its process closes (`with_forwards_until_exit` in
    /// `mac/guesthouse-bus-host/src/net/helper.rs`). While it lives, no other program can listen on that port.
    fn was_given(&self, helper: u32, port: u16) -> bool {
        let Ok(words) = fs::read(self.processes.join(helper.to_string()).join("cmdline")) else {
            return false;
        };
        let forward = format!("tcp:{port}:{}", self.guest_port);
        let words: Vec<&[u8]> = words.split(|byte| *byte == 0).collect();
        words.windows(2).any(|pair| pair[0] == b"--hostfwd" && pair[1] == forward.as_bytes())
    }

    /// Returns this slot's verified `net-helper` PID when its `(pid, start_time)` matches the
    /// app-owned `<notes>/bus-net.pid` (or legacy `<notes>/kosm-net.pid`) note file AND its
    /// `/proc/<pid>/cmdline` references `<run>/bus-net.sock` (or legacy `<run>/kosm-net.sock`).
    fn verified_net_helper_pid(&self) -> Option<u32> {
        let notes = notes_beside(self.run_folder());
        let pid = verified_noted_pid(&self.processes, &notes.join(BUS_NET_PID_FILE))
            .or_else(|| verified_noted_pid(&self.processes, &notes.join(LEGACY_KOSM_NET_PID_FILE)))?;
        let expected_sock = self.run_folder().join(NET_HELPER_SOCKET);
        let expected_bytes = expected_sock.as_os_str().as_encoded_bytes();
        let legacy_sock = self.run_folder().join(LEGACY_NET_HELPER_SOCKET);
        let legacy_bytes = legacy_sock.as_os_str().as_encoded_bytes();
        let data = fs::read(self.processes.join(pid.to_string()).join("cmdline")).ok()?;
        let words: Vec<&[u8]> = data.split(|byte| *byte == 0).collect();
        let names_net_sock = words.windows(2).any(|pair| {
            (pair[0] == b"--socket" || pair[0] == b"--sock")
                && (pair[1] == expected_bytes || pair[1] == legacy_bytes)
        });
        names_net_sock.then_some(pid)
    }
}

/// The loopback port QEMU's user network forwards to `guest_port`, from its own table of
/// connections, where a forward is a line like
/// `  TCP[HOST_FORWARD]  14       127.0.0.1 40123       10.0.2.15  8765     0     0`.
fn forwarded_port(table: &str, guest_port: u16) -> Option<u16> {
    forwarded("TCP[HOST_FORWARD]", table, guest_port)
}

fn forwarded(kind: &str, table: &str, guest_port: u16) -> Option<u16> {
    table.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            [found, _, "127.0.0.1", port, _, guest, ..]
                if *found == kind && guest.parse() == Ok(guest_port) =>
            {
                port.parse().ok().filter(|port| *port != 0)
            }
            _ => None,
        }
    })
}

/// The loopback port QEMU in `slot` forwards to `guest_port` in the guest over UDP, as its monitor
/// says, or `None` when no QEMU answers there or it has no such forward.
pub fn udp_forwarded_port(context: &Context, slot: Option<Slot>, guest_port: u16) -> Option<u16> {
    let (_, answer) = ask_with_listener(&context.run_folder(slot).join(MAIN_SOCKET), &usernet())?;
    forwarded("UDP[HOST_FORWARD]", answer["return"].as_str()?, guest_port)
}

fn usernet() -> Command {
    Command::new("human-monitor-command", json!({"command-line": "info usernet"}))
}

/// Whether the far end has closed the connection, without taking anything it sent.
fn closed(stream: &TcpStream) -> io::Result<bool> {
    stream.set_nonblocking(true)?;
    let mut byte = [0; 1];
    let said = stream.peek(&mut byte);
    stream.set_nonblocking(false)?;
    match said {
        Ok(0) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

/// The socket at the other end of a connection: its inode, 0 while nothing has taken it, and its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FarEnd {
    uid: u32,
    inode: u64,
}

/// `TCP_LISTEN` state in `/proc/net/tcp`.
const TCP_LISTEN_STATE: &str = "0A";

/// The socket at the other end of a loopback connection from `local` to `port`, as the kernel's table of
/// TCP sockets has it.
fn far_end(table: &str, port: u16, local: u16) -> Option<FarEnd> {
    let loopback = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    let (here, there) = (format!("{loopback:08X}:{port:04X}"), format!("{loopback:08X}:{local:04X}"));
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let matches = fields.get(1) == Some(&here.as_str()) && fields.get(2) == Some(&there.as_str());
        if !matches {
            return None;
        }
        Some(FarEnd { uid: fields.get(7)?.parse().ok()?, inode: fields.get(9)?.parse().ok()? })
    })
}

/// Every listening socket on `127.0.0.1:<port>` (with a non-zero inode) in the kernel's table of
/// TCP sockets.
fn listeners_on(table: &str, port: u16) -> Vec<FarEnd> {
    let loopback = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    let here = format!("{loopback:08X}:{port:04X}");
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let listening = fields.get(1) == Some(&here.as_str())
                && fields.get(2) == Some(&"00000000:0000")
                && fields.get(3) == Some(&TCP_LISTEN_STATE);
            if !listening {
                return None;
            }
            let uid = fields.get(7)?.parse().ok()?;
            let inode = fields.get(9)?.parse().ok()?;
            (inode != 0).then_some(FarEnd { uid, inode })
        })
        .collect()
}

#[cfg(test)]
#[path = "guest_end_tests.rs"]
mod tests;

//! One already connected Unix socket per image. QMP and the NBD client have no filesystem
//! names by the time the storage daemon starts. Only the VMM gets the client end.

use super::{Image, jail, owner::Owner};
use crate::failure::{Failure, Result};
use crate::random::random_hex;
use crate::vmm_control::Timed;
use guesthouse_basics::capped_line::read_capped_line;
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use std::fs;
use std::io::{BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

const REPLY: Duration = Duration::from_secs(5);
pub(super) const FINISH: Duration = Duration::from_secs(10);
const STEP: Duration = Duration::from_millis(20);
const MAX_LINE: usize = 16 * 1024;

pub(super) fn connected() -> Result<(UnixListener, UnixStream)> {
    let dir = std::env::temp_dir().join(format!("gh-{}", random_hex::<16>()));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let socket = dir.join("nbd");
    let pair = UnixListener::bind(&socket)
        .and_then(|listener| super::client::connect(&socket).map(|stream| (listener, stream)));
    let removed = fs::remove_file(&socket);
    fs::remove_dir(&dir)?;
    let pair = pair?;
    removed?;
    Ok(pair)
}

/// Only a probe pipes stderr. A daemon which failed to answer may still be alive, so
/// never wait for a line or for EOF. Keep the end of long messages after the block graph.
fn probe_reason(child: &Child) -> Option<String> {
    let source = child.stderr.as_ref()?;
    rustix::fs::fcntl_setfl(source, rustix::fs::OFlags::NONBLOCK).ok()?;
    let mut bytes = [0; 8192];
    let count = rustix::io::read(source, &mut bytes[..]).ok()?;
    let text = String::from_utf8_lossy(&bytes[..count]);
    let line = text.lines().rev().map(str::trim).find(|s| !s.is_empty() && !s.starts_with("jailed,"))?;
    let line = line.rsplit_once("}: ").map_or(line, |(_, reason)| reason);
    let tail = line.char_indices().rev().nth(511).map_or(0, |(at, _)| at);
    Some(line[tail..].chars().filter(|ch| !ch.is_control()).collect())
}

fn open_failure(child: &Child, image: &Image, why: Failure) -> Failure {
    let reason = probe_reason(child).unwrap_or_else(|| format!("{why} See the VM log for details."));
    Failure(format!("Could not open {} with an isolated qemu-storage-daemon. {reason}", image.path))
}

pub(super) struct Server {
    child: Child,
    owner: Option<Owner>,
    monitor: BufReader<Timed>,
    quitting: bool,
}

impl Server {
    pub(super) fn start(image: &Image, jail: &Path, probe: bool, notes: &Path) -> Result<(Self, OwnedFd)> {
        let (listener, client) = connected()?;
        let (here, there) = UnixStream::pair()?;
        here.set_write_timeout(Some(REPLY))?;
        here.set_read_timeout(Some(REPLY))?;
        rustix::net::sockopt::set_socket_passcred(&here, true).map_err(std::io::Error::from)?;
        let child = jail::spawn(image, jail, probe, listener, there)?;
        let monitor = BufReader::new(Timed { stream: here, end: Instant::now() });
        let mut server = Self { child, owner: None, monitor, quitting: false };
        let connect = || -> Result<OwnedFd> {
            server.owner = Some(Owner::register(&server.monitor.get_ref().stream, notes, &client)?);
            server.expect("QMP", Instant::now() + REPLY)?;
            server.send("qmp_capabilities")?;
            server.expect("return", Instant::now() + REPLY)?;
            // Leave all the greeting bytes for guesthouse-vmm's own handshake.
            client.set_read_timeout(Some(REPLY))?;
            let mut magic = [0; 8];
            let flags = rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::WAITALL;
            rustix::net::recv(&client, &mut magic, flags).map_err(std::io::Error::from)?;
            client.set_read_timeout(None)?;
            if &magic != b"NBDMAGIC" {
                return Err(Failure::new("No NBD greeting."));
            }
            if !probe && !server.owner.as_ref().is_some_and(Owner::protected) {
                return Err(Failure::new(
                    "The storage daemon could stop before the VM saves its disk at logout. Use QEMU instead.",
                ));
            }
            Ok(jail::kept(client)?)
        };
        let disk = connect().map_err(|why| open_failure(&server.child, image, why))?;
        Ok((server, disk))
    }

    fn send(&mut self, command: &str) -> Result<()> {
        writeln!(self.monitor.get_mut().stream, "{{\"execute\":\"{command}\"}}")?;
        Ok(())
    }

    fn expect(&mut self, key: &str, end: Instant) -> Result<()> {
        self.monitor.get_mut().end = end;
        for _ in 0..16 {
            let Some(line) = read_capped_line(&mut self.monitor, MAX_LINE)? else { break };
            let value: Value = serde_json::from_str(&line).map_err(|why| Failure(why.to_string()))?;
            if value.get(key).is_some() {
                return Ok(());
            }
            if value.get("event").is_none() {
                break;
            }
        }
        Err(Failure::new("The storage daemon did not answer QMP as expected."))
    }

    pub(super) fn stopped(&mut self) -> bool {
        // The outer bubblewrap may be gone while the inner daemon still serves the guest.
        // Leave the group leader unreaped until QSD itself has gone.
        !self.owner.as_ref().is_some_and(Owner::alive) && !matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) fn client_closed(&self) -> bool {
        self.owner.as_ref().is_none_or(Owner::client_closed)
    }

    /// The VMM has stopped and closed the NBD client. QSD still needs to close its graph and
    /// write the last qcow2 metadata itself before any new operation may open the disk.
    pub(super) fn quit_all(servers: &mut [Self]) -> Result<()> {
        // Start all closes before waiting for any. Each gets the same chance to save its disk,
        // even if another is stuck. The app allows one extra wait for the storage process.
        let until = Instant::now() + FINISH;
        let sent: Vec<_> = servers.iter_mut().map(Self::ask_to_quit).collect();
        let mut result = Ok(());
        for (server, request) in servers.iter_mut().zip(sent) {
            result = result.and(request.and_then(|()| server.wait_closed(until)));
        }
        result
    }

    pub(super) fn quit(&mut self) -> Result<()> {
        Self::quit_all(std::slice::from_mut(self))
    }

    fn ask_to_quit(&mut self) -> Result<()> {
        self.quitting = true;
        if self.stopped() {
            return Err(Failure::new("The storage daemon exited before closing the disk."));
        }
        // A stopped daemon can still close its image cleanly. Resume only this unreaped
        // child's own group, and only after the VMM has stopped waiting for disk I/O.
        if let Some(group) = Pid::from_raw(self.child.id() as i32) {
            let _ = kill_process_group(group, Signal::CONT);
        }
        self.send("quit")
    }

    fn wait_closed(&mut self, until: Instant) -> Result<()> {
        self.expect("return", until.min(Instant::now() + REPLY))?;
        loop {
            if !self.owner.as_ref().is_some_and(Owner::alive)
                && let Some(status) = self.child.try_wait()?
            {
                if status.success() {
                    return Ok(());
                }
                // QMP acknowledged quit, but only bubblewrap could report QSD's final status.
                return Err(Failure(format!(
                    "The storage launcher exited with {status}. The daemon's exit status is unknown."
                )));
            }
            if Instant::now() >= until {
                return Err(Failure::new("The storage daemon did not finish closing the disk."));
            }
            std::thread::sleep(STEP);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.stopped() || (!self.quitting && self.quit().is_ok()) || self.stopped() {
            return;
        }
        // Only a failed start or a daemon that did not answer quit. Bubblewrap waits for its
        // children, so the process group belongs to this unreaped child until it exits.
        if let Some(group) = Pid::from_raw(self.child.id() as i32) {
            let _ = kill_process_group(group, Signal::KILL);
        }
        let _ = self.child.wait();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Read;

    pub(in crate::qcow2) fn storage() -> Server {
        storage_with_exit("0")
    }

    pub(in crate::qcow2) fn from_parts(child: Child, monitor: BufReader<Timed>) -> Server {
        Server { child, owner: None, monitor, quitting: false }
    }

    fn storage_with_exit(status: &str) -> Server {
        use std::process::{Command, Stdio};

        let (here, there) = UnixStream::pair().unwrap();
        let monitor = BufReader::new(Timed { stream: here, end: Instant::now() });
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(r#"read -r q && test "$q" = '{"execute":"quit"}' && echo '{"return":{}}' && exit "$1""#)
            .args(["launcher", status])
            .stdin(Stdio::from(OwnedFd::from(there.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(there)));
        let child = crate::daemon::detached(&mut command).spawn().unwrap();
        Server { child, owner: None, monitor, quitting: false }
    }

    #[test]
    fn a_failed_probe_names_the_disk_and_reports_the_daemons_last_explanation() {
        use std::process::{Command, Stdio};
        let image = Image { path: "system.qcow2".into(), backing: vec![], read_only: false };
        let mut child = Command::new("sh")
            .args(["-c", r#"printf 'jailed, with Landlock\nqemu-storage-daemon: --blockdev {"driver":"qcow2"}: bad cluster size\033\n' >&2"#])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let why = open_failure(&child, &image, Failure::new("No QMP reply."));
        assert!(why.0.contains("system.qcow2") && why.0.contains("bad cluster size"), "{why}");
        assert!(!why.0.contains("Landlock") && !why.0.contains(char::is_control), "{why}");
        assert!(!why.0.contains("--blockdev"), "{why}");
    }

    pub(in crate::qcow2) fn with_client<T>(run: impl FnOnce(&mut Server, UnixStream) -> T) -> T {
        let scratch = crate::testing::Scratch::new();
        let mut server = storage();
        // Keep a live pidfd in the server even when the outer child has already been reaped.
        let (here, mut there) = UnixStream::pair().unwrap();
        rustix::net::sockopt::set_socket_passcred(&here, true).unwrap();
        there.write_all(&[1]).unwrap();
        let (_, client) = connected().unwrap();
        server.owner = Some(Owner::register(&here, &scratch.path("storage"), &client).unwrap());
        let result = run(&mut server, client);
        server.owner = None;
        result
    }

    #[test]
    fn losing_the_outer_launcher_does_not_detach_a_live_storage_daemon() {
        let (lost, closed_early, closed) = with_client(|server, client| {
            server.child.kill().unwrap();
            server.child.wait().unwrap();
            let lost = server.stopped();
            let closed_early = server.client_closed();
            drop(client);
            (lost, closed_early, server.client_closed())
        });
        assert!(!lost);
        assert!(!closed_early && closed);
    }

    #[test]
    fn losing_the_launcher_after_quit_leaves_the_daemons_exit_status_unknown() {
        let why = storage_with_exit("9").quit().unwrap_err();
        assert!(why.0.contains("launcher") && why.0.contains("unknown"), "{why}");
    }

    #[test]
    fn losing_one_daemon_still_lets_a_stopped_one_close_its_disk() {
        let mut servers = [storage(), storage()];
        servers[0].child.kill().unwrap();
        servers[0].child.wait().unwrap();
        let group = Pid::from_raw(servers[1].child.id() as i32).unwrap();
        kill_process_group(group, Signal::STOP).unwrap();
        assert!(Server::quit_all(&mut servers).is_err());
        assert!(servers[1].child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn only_the_preconnected_client_can_reach_the_listener() {
        let (listener, mut client) = connected().unwrap();
        let name = listener.local_addr().unwrap();
        assert!(UnixStream::connect(name.as_pathname().unwrap()).is_err());
        let (mut accepted, _) = listener.accept().unwrap();
        accepted.write_all(b"1").unwrap();
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"1");
    }
}

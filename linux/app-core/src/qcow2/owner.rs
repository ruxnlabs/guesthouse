//! The launcher inside bubblewrap becomes QSD by exec. Its PID stays the same even if
//! bubblewrap or the supervising task dies. Keep the PID and birth time outside both jails.
//! A locked note belongs to a live supervisor, even during a probe or before the VMM starts.

use crate::context::{Context, make_private_folder};
use crate::failure::{Failure, Result};
use crate::machine::{Machine, valid_id};
use crate::processes::{process_words, running_machine, verified_noted_pid};
use guesthouse_jail::launch::start_time;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IoSliceMut, Write};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A new start may pick a different slot. Give the machine its own notes in the app's runtime
/// folder, beside the slots and inaccessible to the guests.
pub(super) fn folder(context: &Context, machine: &Machine) -> Result<PathBuf> {
    if !valid_id(&machine.id) {
        return Err(Failure::new("Invalid machine name for a storage daemon."));
    }
    // RUN_DIR gives the second instance a private run folder, even when both share XDG_RUNTIME_DIR.
    // Its notes must follow the same boundary as running_machine.
    let base = match &context.paths.own_run {
        Some(run) => crate::paths::notes_beside(run),
        None => context.paths.runtime.clone(),
    };
    Ok(base.join("qcow2").join(&machine.id))
}

pub(super) struct Owner {
    process: OwnedFd,
    pid: u32,
    path: PathBuf,
    _lock: File,
}

impl Owner {
    /// The kernel identifies the sender in *our* PID namespace. It is still the trusted
    /// launcher, waiting for permission to exec QSD. EOF instead keeps the disk unopened.
    pub(super) fn register(mut socket: &UnixStream, folder: &Path, client: &UnixStream) -> io::Result<Self> {
        let mut byte = [0];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmCredentials(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let mut iov = [IoSliceMut::new(&mut byte)];
        let read = recvmsg(socket, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC)?;
        let Some(RecvAncillaryMessage::ScmCredentials(sender)) = control.drain().next() else {
            return Err(io::Error::other("The storage launcher did not identify itself."));
        };
        if read.bytes != 1 || byte != [1] || sender.uid != rustix::process::geteuid() {
            return Err(io::Error::other("The storage launcher did not start."));
        }
        let process = pidfd_open(sender.pid, PidfdFlags::empty())?;
        let pid = sender.pid.as_raw_nonzero();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let started = start_time(&stat).ok_or_else(|| io::Error::other("Missing storage start time."))?;
        make_private_folder(folder)?;
        let path = super::client::note(folder, client)?;
        let mut lock = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path)?;
        lock.try_lock()?;
        writeln!(lock, "{pid} {started}")?;
        let owner = Self { process, pid: pid.get() as u32, path, _lock: lock };
        rustix::net::sockopt::set_socket_passcred(socket, false)?;
        socket.write_all(&[1])?;
        Ok(owner)
    }

    #[cfg(test)]
    pub(super) fn abandon(&self) {
        self._lock.unlock().unwrap();
    }

    pub(super) fn alive(&self) -> bool {
        alive(&self.process)
    }

    pub(super) fn protected(&self) -> bool {
        blocks(Path::new("/proc"), self.pid, &[Signal::TERM, Signal::HUP])
    }

    pub(super) fn client_closed(&self) -> bool {
        super::client::check_closed(Path::new("/proc"), &self.path).is_ok()
    }
}

fn blocks(processes: &Path, pid: u32, signals: &[Signal]) -> bool {
    let Ok(status) = fs::read_to_string(processes.join(pid.to_string()).join("status")) else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| signals.iter().all(|signal| mask & (1 << (signal.as_raw() - 1)) != 0))
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn alive(process: &OwnedFd) -> bool {
    !matches!(poll(&mut [PollFd::new(process, PollFlags::IN)], Some(&Timespec::default())), Ok(1))
}

/// Another thread may fork with a copy of this descriptor just before we finish
/// checking the note. Release the lock explicitly instead of waiting for that child's exec.
struct Inspection(File);

impl Drop for Inspection {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct Leftover {
    path: PathBuf,
    _lock: Inspection,
    pid: u32,
    process: OwnedFd,
}

impl Leftover {
    // Check once with the pidfd open, then again before any escalation. The pidfd stays
    // pinned even if the original PID has since been given to another program.
    fn verify(&self, context: &Context) -> io::Result<()> {
        let pid = self.pid;
        if verified_noted_pid(&context.processes, &self.path) != Some(pid)
            || !process_words(context, pid).is_some_and(|args| args[0] == super::jail::SERVER.as_bytes())
        {
            return Err(io::Error::other("Could not verify the storage daemon. Its disk was left alone."));
        }
        Ok(())
    }
}

/// A lost supervisor leaves an unlocked note. Open a pidfd before checking the birth time a
/// second time so that even a PID recycled between the check and the signal cannot be hit.
fn leftover(context: &Context, path: &Path) -> io::Result<Option<Leftover>> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let lock = match OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path) {
        Ok(file) => file,
        Err(why) if why.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(why) => return Err(why),
    };
    // A publisher may just have created it and not yet acquired its lock.
    if lock.metadata()?.len() == 0 {
        return Ok(None);
    }
    let lock = match lock.try_lock() {
        Ok(()) => Inspection(lock),
        Err(fs::TryLockError::WouldBlock) => {
            return Err(io::Error::other(
                "The disk is busy. Wait for the other Guesthouse operation to finish.",
            ));
        }
        Err(fs::TryLockError::Error(why)) => return Err(why),
    };
    super::client::check_closed(&context.processes, path)?;
    let Some(pid) = verified_noted_pid(&context.processes, path) else {
        // The entire run died, including the daemon.
        let _ = fs::remove_file(path);
        return Ok(None);
    };
    let Some(id) = Pid::from_raw(pid as i32) else { return Ok(None) };
    let process = match pidfd_open(id, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::SRCH) => return Ok(None),
        Err(why) => return Err(why.into()),
    };
    let daemon = Leftover { path: path.into(), _lock: lock, pid, process };
    daemon.verify(context)?;
    Ok(Some(daemon))
}

fn finished(closing: &[Leftover], timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    while closing.iter().any(|daemon| alive(&daemon.process)) {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

pub(crate) fn close_leftovers(context: &Context, machine: &Machine) -> Result<()> {
    close(context, machine, false).map(drop)
}

pub(crate) fn force_close_leftovers(context: &Context, machine: &Machine) -> Result<Option<&'static str>> {
    close(context, machine, true)
}

const KILLED: &str = "A storage daemon had to be killed. The guest's last writes may be missing. Check the disk before starting the VM again.";

fn check_stopped(context: &Context, machine: &Machine) -> Result<()> {
    if running_machine(context, machine).is_some() {
        return Err(Failure::new("The VM is still running. Stop it before closing its disks."));
    }
    Ok(())
}

/// A surviving VMM still needs its disks. Once it is gone QMP's private socket is gone too.
/// QSD handles INT like TERM, including closing its graph. Older launches and read-only
/// probes don't block TERM. Allow the same time as an orderly QMP quit.
fn close(context: &Context, machine: &Machine, force: bool) -> Result<Option<&'static str>> {
    if !valid_id(&machine.id) {
        return Ok(None);
    }
    let folder = folder(context, machine)?;
    if !folder.try_exists()? {
        return Ok(None);
    }
    let mut closing = Vec::new();
    for entry in fs::read_dir(folder)? {
        if let Some(daemon) = leftover(context, &entry?.path())? {
            closing.push(daemon);
        }
    }
    if closing.is_empty() {
        return Ok(None);
    }
    // A disk on which the checks fail can belong to the same VM as every preceding disk.
    // Check them all before signalling even the first one.
    check_stopped(context, machine)?;
    for daemon in &closing {
        let signal =
            if blocks(&context.processes, daemon.pid, &[Signal::TERM]) { Signal::INT } else { Signal::TERM };
        let _ = pidfd_send_signal(&daemon.process, signal);
        let _ = pidfd_send_signal(&daemon.process, Signal::CONT);
    }
    let mut warning = None;
    if !finished(&closing, super::server::FINISH) {
        if !force {
            return Err(Failure::new("A storage daemon did not close its disk. Try Force Off."));
        }
        check_stopped(context, machine)?;
        for daemon in &closing {
            if alive(&daemon.process) {
                super::client::check_closed(&context.processes, &daemon.path)?;
                daemon.verify(context)?;
            }
        }
        for daemon in &closing {
            if alive(&daemon.process) && pidfd_send_signal(&daemon.process, Signal::KILL).is_ok() {
                warning = Some(KILLED);
            }
        }
        if !finished(&closing, Duration::from_secs(2)) {
            return Err(Failure(format!(
                "A storage daemon is still running. {}",
                warning.unwrap_or_default()
            )));
        }
    }
    for daemon in closing {
        let _ = fs::remove_file(daemon.path);
    }
    Ok(warning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    #[test]
    fn only_a_daemon_with_term_blocked_needs_int_to_close_a_leftover_image() {
        let scratch = Scratch::new();
        let status = scratch.write("42/status", "SigBlk:\t0000000010006240\n");
        let protected = || blocks(scratch.root(), 42, &[Signal::TERM, Signal::HUP]);
        assert!(blocks(scratch.root(), 42, &[Signal::TERM]));
        assert!(!protected());
        fs::write(&status, "SigBlk:\t0000000010006241\n").unwrap();
        assert!(protected());
        fs::write(&status, "SigBlk:\t0000000010002240\n").unwrap();
        assert!(!blocks(scratch.root(), 42, &[Signal::TERM]));
    }

    #[test]
    fn a_concurrent_fork_cannot_keep_a_finished_inspection_locked() {
        let scratch = Scratch::new();
        let path = scratch.write("note", "1 2");
        let file = File::open(&path).unwrap();
        file.try_lock().unwrap();
        let inherited = file.try_clone().unwrap();
        let guard = Inspection(file);
        assert!(matches!(File::open(&path).unwrap().try_lock(), Err(fs::TryLockError::WouldBlock)));
        drop(guard);
        File::open(&path).unwrap().try_lock().unwrap();
        drop(inherited);
    }
}

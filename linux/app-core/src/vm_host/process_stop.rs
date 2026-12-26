// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Safe termination of verified helper processes and their proven process groups.
//!
//! Each target is pinned with a kernel `pidfd` and re-verified against real `/proc/<pid>/stat`
//! after opening the descriptor so a recycled PID can never be signalled. Process-group signals
//! are sent only when the target is proven to lead its own process group (and not ours), and
//! live group members are pinned while the group is live so children such as `virgl_render_server`
//! cannot survive their parent exiting on `SIGTERM`.

use crate::context::Context;
use crate::process_stat::{Seen, has_ended};
use crate::processes::{group_members, pgrp_of};
use guesthouse_jail::launch::start_time;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open, pidfd_send_signal};
use std::collections::HashSet;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Child;
use std::time::Duration;

const REAL_PROC: &str = "/proc";

struct PinnedProcess {
    pid: u32,
    started: u64,
    fd: OwnedFd,
}

impl PinnedProcess {
    /// Opens a `pidfd` for `seen.pid` and re-verifies against real `/proc/<pid>/stat` that the
    /// descriptor refers to the exact `(pid, start_time)` instance (not a recycled PID).
    fn open(seen: Seen) -> Option<(Self, String)> {
        if seen.pid == 0 || seen.pid == std::process::id() {
            return None;
        }
        let raw = Pid::from_raw(seen.pid as i32)?;
        let fd = pidfd_open(raw, PidfdFlags::empty()).ok()?;
        let stat = read_real_stat(seen.pid)?;
        if has_ended(Some(&stat)) || start_time(&stat) != Some(seen.started) {
            return None;
        }
        Some((Self { pid: seen.pid, started: seen.started, fd }, stat))
    }

    fn alive(&self) -> bool {
        !matches!(poll(&mut [PollFd::new(&self.fd, PollFlags::IN)], Some(&Timespec::default())), Ok(1))
    }

    fn in_group(&self, pgid: u32) -> bool {
        self.alive()
            && read_real_stat(self.pid).is_some_and(|stat| {
                !has_ended(Some(&stat))
                    && start_time(&stat) == Some(self.started)
                    && pgrp_of(&stat) == Some(pgid)
            })
    }

    fn signal(&self, sig: Signal) {
        if self.alive() {
            let _ = pidfd_send_signal(&self.fd, sig);
        }
    }
}

struct VerifiedTarget {
    leader: PinnedProcess,
    /// Present only when the leader was proven to lead its own process group (and not ours).
    group: Option<Pid>,
    members: Vec<PinnedProcess>,
    seen_members: HashSet<(u32, u64)>,
}

impl VerifiedTarget {
    fn open(seen: Seen) -> Option<Self> {
        let (leader, stat) = PinnedProcess::open(seen)?;
        let leads_group = pgrp_of(&stat) == Some(seen.pid) && Some(seen.pid) != own_pgrp();
        let group = leads_group.then(|| Pid::from_raw(seen.pid as i32)).flatten();
        let mut target = Self { leader, group, members: Vec::new(), seen_members: HashSet::new() };
        target.capture_live_group_members();
        Some(target)
    }

    /// The kernel cannot reuse a PGID while any pinned process still belongs to it.
    fn group_proven_live(&self) -> Option<Pid> {
        let pgid = self.group?;
        let pgid_u32 = pgid.as_raw_nonzero().get() as u32;
        let proven = self.leader.in_group(pgid_u32) || self.members.iter().any(|m| m.in_group(pgid_u32));
        proven.then_some(pgid)
    }

    fn capture_live_group_members(&mut self) {
        let Some(pgid) = self.group_proven_live() else { return };
        let pgid_u32 = pgid.as_raw_nonzero().get() as u32;
        for candidate in group_members(Path::new(REAL_PROC), pgid_u32, self.leader.started) {
            if candidate.pid == self.leader.pid
                || !self.seen_members.insert((candidate.pid, candidate.started))
            {
                continue;
            }
            if let Some((pinned, stat)) = PinnedProcess::open(candidate)
                && pgrp_of(&stat) == Some(pgid_u32)
            {
                self.members.push(pinned);
            }
        }
    }

    fn any_alive(&mut self) -> bool {
        self.capture_live_group_members();
        self.leader.alive() || self.members.iter().any(PinnedProcess::alive)
    }

    fn signal(&mut self, sig: Signal) {
        self.capture_live_group_members();
        if let Some(pgid) = self.group_proven_live()
            && kill_process_group(pgid, sig).is_ok()
        {
            let pgid_u32 = pgid.as_raw_nonzero().get() as u32;
            if !self.leader.in_group(pgid_u32) {
                self.leader.signal(sig);
            }
            for member in &self.members {
                if !member.in_group(pgid_u32) {
                    member.signal(sig);
                }
            }
            return;
        }
        self.leader.signal(sig);
        for member in &self.members {
            member.signal(sig);
        }
    }
}

fn read_real_stat(pid: u32) -> Option<String> {
    fs::read_to_string(format!("{REAL_PROC}/{pid}/stat")).ok()
}

/// Reading `/proc/self/stat` avoids `rustix::process::getpgrp()`, which panics inside PID
/// namespaces whose initial process group belongs to an ancestor outside the namespace (`pgid == 0`).
fn own_pgrp() -> Option<u32> {
    let stat = fs::read_to_string(format!("{REAL_PROC}/self/stat")).ok()?;
    pgrp_of(&stat).filter(|&pgid| pgid > 0)
}

/// Terminates each verified `(pid, start_time)` process (and its process group only when proven to
/// lead its own group), escalating from `SIGTERM` to `SIGKILL`. Returns `true` when every verified
/// process and pinned group member has exited.
pub(super) fn stop_verified_processes(
    context: &Context,
    targets: &[Seen],
    graceful: Duration,
    kill_wait: Duration,
    poll_interval: Duration,
) -> bool {
    let mut active: Vec<VerifiedTarget> = targets.iter().copied().filter_map(VerifiedTarget::open).collect();
    if active.is_empty() {
        return true;
    }
    let clock = &context.clock;
    for (sig, limit) in [(Signal::TERM, graceful), (Signal::KILL, kill_wait)] {
        for target in &mut active {
            if target.any_alive() {
                target.signal(sig);
            }
        }
        let end = clock.now() + limit;
        while active.iter_mut().any(VerifiedTarget::any_alive) && clock.now() < end {
            clock.sleep(poll_interval);
        }
        if !active.iter_mut().any(VerifiedTarget::any_alive) {
            return true;
        }
    }
    !active.iter_mut().any(VerifiedTarget::any_alive)
}

/// Ends an owned child process (and its process group if it leads its own group), ensuring children
/// in that process group are also terminated even if the parent exits first on `SIGTERM` or has
/// already exited as an unreaped zombie.
pub(super) fn end_child_group(
    context: &Context,
    child: &mut Child,
    graceful: Duration,
    kill_wait: Duration,
    poll_interval: Duration,
) {
    let pid = child.id();
    // Inspect `/proc/<pid>/stat` BEFORE `try_wait()` can reap a zombie, while the kernel still
    // keeps `pid` (and its PGID if it was a leader) pinned against recycling.
    let stat = read_real_stat(pid);
    let leads_group = stat.as_deref().and_then(pgrp_of) == Some(pid) && Some(pid) != own_pgrp();
    let leader_started = stat.as_deref().and_then(start_time).unwrap_or(0);
    let pgid = leads_group.then(|| Pid::from_raw(pid as i32)).flatten();

    let mut members: Vec<PinnedProcess> = Vec::new();
    let mut seen_members: HashSet<(u32, u64)> = HashSet::new();
    let capture_members =
        |child_unreaped: bool, members: &mut Vec<PinnedProcess>, seen_members: &mut HashSet<(u32, u64)>| {
            let Some(group) = pgid else { return };
            let pgid_u32 = group.as_raw_nonzero().get() as u32;
            if !child_unreaped && !members.iter().any(|m| m.in_group(pgid_u32)) {
                return;
            }
            for candidate in group_members(Path::new(REAL_PROC), pgid_u32, leader_started) {
                if candidate.pid == pid || !seen_members.insert((candidate.pid, candidate.started)) {
                    continue;
                }
                if let Some((pinned, member_stat)) = PinnedProcess::open(candidate)
                    && pgrp_of(&member_stat) == Some(pgid_u32)
                {
                    members.push(pinned);
                }
            }
        };

    capture_members(true, &mut members, &mut seen_members);
    let mut child_reaped = !matches!(child.try_wait(), Ok(None));
    if child_reaped && !members.iter().any(PinnedProcess::alive) {
        return;
    }

    let clock = &context.clock;
    for (sig, limit) in [(Signal::TERM, graceful), (Signal::KILL, kill_wait)] {
        capture_members(!child_reaped, &mut members, &mut seen_members);
        let group_live = pgid.filter(|group| {
            let pgid_u32 = group.as_raw_nonzero().get() as u32;
            !child_reaped || members.iter().any(|m| m.in_group(pgid_u32))
        });
        if let Some(group) = group_live
            && kill_process_group(group, sig).is_ok()
        {
            let pgid_u32 = group.as_raw_nonzero().get() as u32;
            for member in &members {
                if !member.in_group(pgid_u32) {
                    member.signal(sig);
                }
            }
        } else {
            if !child_reaped {
                if sig == Signal::KILL {
                    let _ = child.kill();
                } else if let Some(raw) = Pid::from_raw(pid as i32)
                    && let Ok(fd) = pidfd_open(raw, PidfdFlags::empty())
                {
                    let _ = pidfd_send_signal(&fd, sig);
                }
            }
            for member in &members {
                member.signal(sig);
            }
        }

        let end = clock.now() + limit;
        loop {
            // Capture any group members BEFORE `try_wait()` can reap a zombie leader so the
            // kernel keeps `pgid` pinned while we scan.
            capture_members(!child_reaped, &mut members, &mut seen_members);
            if !child_reaped {
                child_reaped = !matches!(child.try_wait(), Ok(None));
            }
            if child_reaped && !members.iter().any(PinnedProcess::alive) {
                return;
            }
            if clock.now() >= end {
                break;
            }
            clock.sleep(poll_interval);
        }
    }
}

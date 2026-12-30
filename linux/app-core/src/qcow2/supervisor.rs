//! The short-lived start task cannot wait for the guest. Keep the VMM and its storage daemons
//! together under a second task, which waits for the VMM's last saves before asking QSD to quit.

use super::{FIRST_FD, Image, LOST, images, jail, server::Server};
use crate::context::Context;
use crate::daemon::detached;
use crate::failure::{Failure, Result};
use crate::guest_memory::GuestMemory;
use crate::host_drives::OpenDrives;
use crate::machine::{MAX_DRIVES, Machine};
use crate::monitor::write_with_file;
use crate::native_vmm::NativeVmmLaunchPlan;
use crate::tasks::TASK_PROGRAM;
use crate::throwaway::ThrowawayRun;
use crate::vm_args::THROWAWAY_FDS;
use guesthouse_daemon::handover::leave_open_at;
use guesthouse_relay::signal;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use std::io::{self, IoSliceMut, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const RUN: &str = "run-qcow2";
const STEP: Duration = Duration::from_millis(100);
/// Time allowed for the VMM to finish active writes and its 15 s last-saves flush over NBD after
/// `SIGTERM` before escalating to `SIGKILL`. Leave room for [`super::server::FINISH`] (10 s)
/// and polling before the app's 30 s stop limit. A host may kill the entire scope sooner.
const VMM_STOP_WAIT: Duration = Duration::from_secs(18);
const INTERRUPTED: &str = "The native VM start was interrupted.";

/// Send the VMM's memory, drives and throwaway file over a private socket. They must not be inherited
/// by the storage daemons, including through bubblewrap. The last byte commits the start once
/// the caller has seen the monitor. Closing the socket earlier cancels a start in progress.
pub(crate) fn launch(
    context: &Context,
    machine: &Machine,
    plan: &NativeVmmLaunchPlan,
    memory: Option<&GuestMemory>,
    drives: &OpenDrives,
    run: Option<&ThrowawayRun>,
) -> Result<(Command, UnixStream)> {
    let disks = serde_json::to_string(&images(machine)?).map_err(|why| Failure(why.to_string()))?;
    let (here, there) = UnixStream::pair()?;
    let mut count = 0;
    let scratch = run.and_then(ThrowawayRun::native_scratch);
    for (file, target) in
        memory.into_iter().flat_map(GuestMemory::descriptors).chain(drives.descriptors()).chain(scratch)
    {
        write_with_file(&here, &[target as u8], file.as_fd())?;
        count += 1;
    }
    let mut command = Command::new(context.paths.binary(TASK_PROGRAM));
    command
        .env_clear()
        // The package may put the storage programs on PATH only for Guesthouse.
        // Neither the VMM nor the storage jail needs to inherit that search path.
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg(RUN)
        .arg(disks)
        .arg(context.paths.binary(crate::jailing::LAUNCHER))
        .arg(super::owner::folder(context, machine)?)
        .arg(count.to_string())
        .arg(&plan.program)
        .args(&plan.args)
        .envs(plan.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::from(OwnedFd::from(there)));
    Ok((command, here))
}

fn receive(source: &UnixStream) -> io::Result<(OwnedFd, i32)> {
    let mut target = [0];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut buffers = [IoSliceMut::new(&mut target)];
    let read = recvmsg(source, &mut buffers, &mut control, RecvFlags::CMSG_CLOEXEC)?;
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(mut rights) = item
            && let Some(file) = rights.next()
            && read.bytes == 1
            && (matches!(target[0], 12 | 13 | 40..=42) || i32::from(target[0]) == THROWAWAY_FDS[0])
        {
            return Ok((jail::kept(file)?, target[0] as i32));
        }
    }
    Err(io::Error::other("Missing VMM descriptor."))
}

fn starter_socket(file: impl AsFd) -> io::Result<UnixStream> {
    Ok(UnixStream::from(rustix::io::fcntl_dupfd_cloexec(file, 3)?))
}

/// At logout the VMM must handle TERM and HUP, but bubblewrap must stay to report
/// whether the last saves succeeded. Restore the default *before* starting
/// the VMM so even a stop during early startup still reaches it. A hangup that was ignored
/// when the machine was started stays ignored.
fn vmm_command(program: &str, args: &[String], env: &Path, hangups_ignored: bool) -> Command {
    // CPU pinning can put taskset in front of the namespace launcher.
    let wrapper = match args {
        [flag, _, wrapped, ..] if Path::new(program).ends_with("taskset") && flag == "-c" => wrapped,
        _ => program,
    };
    if Path::new(wrapper).ends_with("bwrap")
        && let Some(split) = args.iter().position(|word| word == "--")
    {
        let mut command = Command::new(env);
        command
            .arg0("env")
            .args(["--ignore-signal=TERM,HUP", program])
            .args(&args[..split])
            .arg("--ro-bind")
            .arg(env)
            .args(["/env", "--", "/env"])
            .arg(if hangups_ignored { "--default-signal=TERM" } else { "--default-signal=TERM,HUP" })
            .args(&args[split + 1..]);
        command
    } else {
        let mut command = Command::new(program);
        command.args(args);
        command
    }
}

/// The last place that sees both how the disk is opened and where the guest's writes go.
fn check_delta(read_only: bool, targets: impl Iterator<Item = i32>) -> Result<()> {
    if targets.filter(|target| *target == THROWAWAY_FDS[0]).count() == usize::from(read_only) {
        return Ok(());
    }
    Err(Failure::new("The throwaway file does not match the disk being started."))
}

/// Entry point of the task program. Its only untrusted peer here is QSD, on a separate QMP socket.
pub fn run(args: &[String]) -> Result<()> {
    let [disks, jail, notes, count, program, args @ ..] = args else {
        return Err(Failure::new("Missing native VM command."));
    };
    let images: Vec<Image> = serde_json::from_str(disks).map_err(|why| Failure(why.to_string()))?;
    let count: usize = count.parse().unwrap_or(usize::MAX);
    // At most the host drives, two memory files and one throwaway delta.
    if count > MAX_DRIVES + 3 || images.is_empty() || images.len() > MAX_DRIVES + 1 {
        return Err(Failure::new("Unexpected number of VMM descriptors."));
    }
    signal::watch_for_logout()?;
    if signal::asked_to_end() {
        return Err(Failure::new(INTERRUPTED));
    }
    let starter = starter_socket(io::stdin())?;
    starter.set_nonblocking(true)?;
    let mut descriptors = (0..count).map(|_| receive(&starter)).collect::<io::Result<Vec<_>>>()?;
    check_delta(images[0].read_only, descriptors.iter().map(|(_, target)| *target))?;
    let mut servers = Vec::new();
    for (index, image) in images.iter().enumerate() {
        if signal::asked_to_end() {
            let _ = Server::quit_all(&mut servers);
            return Err(Failure::new(INTERRUPTED));
        }
        let (server, socket) = match Server::start(image, Path::new(jail), false, Path::new(notes)) {
            Ok(started) => started,
            Err(why) => {
                let _ = Server::quit_all(&mut servers);
                return Err(why);
            }
        };
        servers.push(server);
        descriptors.push((socket, FIRST_FD + index as i32));
    }
    if signal::asked_to_end() {
        let _ = Server::quit_all(&mut servers);
        return Err(Failure::new(INTERRUPTED));
    }
    let mut command =
        vmm_command(program, args, &super::programs::Programs::find()?.env, signal::hangups_ignored());
    command.env_remove("PATH").stdin(Stdio::null());
    let placed: Vec<_> = descriptors.iter().map(|(file, target)| (file, *target)).collect();
    leave_open_at(&mut command, &placed);
    let mut vmm = detached(&mut command).spawn()?;
    drop(descriptors);
    supervise_until_end(&mut vmm, &mut servers, starter, VMM_STOP_WAIT)
}

/// Supervises a running VMM while catching logout signals so the VMM gets a bounded window
/// (`vmm_stop_wait`) to finish active writes and flush over NBD before [`Server::quit_all`] asks
/// every QSD to close its qcow2 graph cleanly (bounded by [`super::server::FINISH`]).
fn supervise_until_end(
    vmm: &mut Child,
    servers: &mut [Server],
    starter: UnixStream,
    vmm_stop_wait: Duration,
) -> Result<()> {
    signal::watch_for_logout()?;
    supervise(vmm, servers, starter, vmm_stop_wait, signal::asked_to_end)
}

fn supervise(
    vmm: &mut Child,
    servers: &mut [Server],
    starter: UnixStream,
    vmm_stop_wait: Duration,
    asked_to_end: impl Fn() -> bool,
) -> Result<()> {
    let saved = wait_within(vmm, servers, starter, vmm_stop_wait, asked_to_end);
    if let Err(why) = Server::quit_all(servers) {
        eprintln!("{LOST} {why}");
        return Err(why);
    }
    saved
}

fn wait_within(
    vmm: &mut Child,
    servers: &mut [Server],
    mut starter: UnixStream,
    vmm_stop_wait: Duration,
    asked_to_end: impl Fn() -> bool,
) -> Result<()> {
    let mut ready = false;
    let mut stopping = None;
    let mut forward_at = None;
    let child = WaitId::Pid(Pid::from_child(vmm));
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        // Keep the group leader unreaped until the last signal. Its PID must not
        // be reused for another group while a surviving VMM still has the disk.
        if rustix::io::retry_on_intr(|| waitid(child.clone(), options)).map_err(io::Error::from)?.is_some() {
            let end = stopping.unwrap_or_else(|| Instant::now() + vmm_stop_wait);
            if !servers.iter().all(Server::client_closed) {
                send_signal(vmm, Signal::TERM);
                while !servers.iter().all(Server::client_closed) {
                    if Instant::now() >= end {
                        send_signal(vmm, Signal::KILL);
                        let _ = vmm.wait();
                        return Err(Failure::new(LOST));
                    }
                    std::thread::sleep(STEP);
                }
            }
            let status = vmm.wait()?;
            // 70 means teardown timed out after all saves succeeded. 75 is a guest restart.
            if status.success() || matches!(status.code(), Some(70 | 75)) {
                return Ok(());
            }
            if ready {
                eprintln!("{LOST} VMM exit: {status}.");
            }
            return Err(Failure(format!("The native VM stopped with {status}.")));
        }
        if stopping.is_none() {
            let mut answer = [0];
            let cancelled = !ready
                && match starter.read(&mut answer) {
                    Ok(1) if answer == [1] => {
                        ready = true;
                        false
                    }
                    Err(error)
                        if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) =>
                    {
                        false
                    }
                    _ => true,
                };
            let storage_lost = servers.iter_mut().any(Server::stopped);
            let signalled = asked_to_end();
            if cancelled || storage_lost || signalled {
                if storage_lost {
                    eprintln!("{LOST} The storage daemon exited while the VM was running.");
                }
                let now = Instant::now();
                stopping = Some(now + vmm_stop_wait);
                if cancelled || storage_lost {
                    send_signal(vmm, Signal::TERM);
                } else {
                    // Logout normally reached the VMM too. Give it time to exit
                    // before forwarding a supervisor-only signal.
                    forward_at = Some(now + Duration::from_secs(1).min(vmm_stop_wait / 2));
                }
            }
        }
        if stopping.is_some_and(|end| Instant::now() >= end) {
            send_signal(vmm, Signal::KILL);
            let _ = vmm.wait();
            return Err(Failure::new(LOST));
        }
        if forward_at.is_some_and(|when| Instant::now() >= when) {
            send_signal(vmm, Signal::TERM);
            forward_at = None;
        }
        std::thread::sleep(STEP);
    }
}

fn send_signal(vmm: &Child, signal: Signal) {
    if let Some(group) = Pid::from_raw(vmm.id() as i32) {
        let _ = kill_process_group(group, signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{FdFlags, fcntl_getfd};

    #[test]
    fn losing_the_vmm_wrapper_stops_its_disk_client_even_when_it_ignores_term() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        for (trap, expected) in [("", Signal::TERM), ("trap '' TERM;", Signal::KILL)] {
            let mut client = super::super::server::tests::with_client(|server, socket| {
                let mut wrapper = detached(Command::new("sh").args(["-c", "read -r end"]))
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut client = Command::new("sh")
                    .args(["-c", &format!("{trap} printf 1; exec sleep 10")])
                    .process_group(wrapper.id() as i32)
                    .stdin(Stdio::from(OwnedFd::from(socket)))
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                client.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
                drop(wrapper.stdin.take());
                let (mut owner, control) = UnixStream::pair().unwrap();
                owner.write_all(&[1]).unwrap();
                let _ = wait_within(
                    &mut wrapper,
                    std::slice::from_mut(server),
                    control,
                    Duration::from_millis(650),
                    || false,
                );
                client
            });
            let end = Instant::now() + Duration::from_secs(1);
            while client.try_wait().unwrap().is_none() && Instant::now() < end {
                std::thread::sleep(STEP);
            }
            if client.try_wait().unwrap().is_none() {
                let _ = client.kill();
                let _ = client.wait();
                panic!("disk client outlived its wrapper and supervisor");
            }
            assert_eq!(client.wait().unwrap().signal(), Some(expected.as_raw()));
        }
    }

    #[test]
    fn a_vmm_that_saved_everything_can_time_out_on_teardown_without_losing_the_image() {
        use std::io::Write;
        for (code, saved) in [(0, true), (70, true), (74, false), (75, true), (1, false)] {
            let (mut owner, control) = UnixStream::pair().unwrap();
            owner.write_all(&[1]).unwrap();
            let mut vmm = Command::new("sh").args(["-c", &format!("exit {code}")]).spawn().unwrap();
            let result = supervise(&mut vmm, &mut [], control, VMM_STOP_WAIT, || false);
            assert_eq!(result.is_ok(), saved, "VMM exit {code}");
        }
    }

    #[test]
    fn a_lost_image_or_a_cancelled_start_stops_the_vmm() {
        use std::os::unix::process::ExitStatusExt;
        for cancelled in [false, true] {
            let (mut owner, control) = UnixStream::pair().unwrap();
            let mut lost = vec![];
            if !cancelled {
                use std::io::Write;
                let mut server = super::super::server::tests::storage();
                server.quit().unwrap();
                lost.push(server);
                owner.write_all(&[1]).unwrap();
            }
            drop(owner);
            let mut child = detached(Command::new("sleep").arg("1")).spawn().unwrap();
            assert!(wait_within(&mut child, &mut lost, control, VMM_STOP_WAIT, || false).is_err());
            assert_eq!(child.wait().unwrap().signal(), Some(Signal::TERM.as_raw()));
        }
    }

    #[test]
    fn only_the_namespace_wrapper_ignores_logout_with_or_without_cpu_pinning() {
        let env = Path::new("/tools/env");
        let words = ["taskset", "-c", "2-4", "/bin/bwrap", "--unshare-user", "--", "/vmm", "--acpi", "1"]
            .map(str::to_owned);
        for (start, ignored, back) in
            [(0, false, "--default-signal=TERM,HUP"), (3, true, "--default-signal=TERM")]
        {
            let cmd = vmm_command(&words[start], &words[start + 1..], env, ignored);
            assert_eq!(cmd.get_program(), env);
            let args = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect::<Vec<_>>();
            assert_eq!(args[0], "--ignore-signal=TERM,HUP");
            assert_eq!(&args[1..6 - start], &words[start..5]);
            assert_eq!(
                &args[6 - start..],
                ["--ro-bind", "/tools/env", "/env", "--", "/env", back, "/vmm", "--acpi", "1"]
            );
        }
        let direct = vmm_command(&words[6], &words[7..], env, false);
        assert_eq!(direct.get_program(), "/vmm");
        assert!(direct.get_args().eq(["--acpi", "1"]));
    }

    #[test]
    fn a_throwaway_disk_starts_with_one_file_for_its_writes_and_any_other_disk_with_none() {
        let delta = THROWAWAY_FDS[0];
        assert!(check_delta(true, [FIRST_FD - 1, delta].into_iter()).is_ok());
        assert!(check_delta(false, std::iter::empty()).is_ok());
        for (read_only, targets) in [(true, vec![]), (true, vec![delta, delta]), (false, vec![delta])] {
            assert!(check_delta(read_only, targets.into_iter()).is_err());
        }
    }

    #[test]
    fn only_the_supervisor_keeps_the_start_socket() {
        let (source, _) = UnixStream::pair().unwrap();
        let receiver = starter_socket(&source).unwrap();
        assert!(fcntl_getfd(&receiver).unwrap().contains(FdFlags::CLOEXEC));
    }

    #[test]
    fn only_the_native_throwaway_file_can_cross_the_start_socket_and_stays_out_of_qsd() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        for target in THROWAWAY_FDS {
            write_with_file(&sender, &[target as u8], file.as_fd()).unwrap();
        }
        let (received, target) = receive(&receiver).unwrap();
        assert_eq!(target, THROWAWAY_FDS[0]);
        assert!(fcntl_getfd(&received).unwrap().contains(FdFlags::CLOEXEC));
        assert!(receive(&receiver).is_err(), "QEMU's second descriptor has no place in a native run");
    }

    /// Sends a real SIGTERM to a child supervisor while a fake VMM is actively writing.
    /// The supervisor must let the VMM flush and exit, then send QMP `quit` via `Server::quit_all`.
    #[test]
    fn sigterm_waits_for_writing_vmm_and_runs_quit_all() {
        use std::io::Write;

        const CHILD_ENV: &str = "GH_TEST_QCOW2_SIGTERM_DIR";
        if let Ok(dir) = std::env::var(CHILD_ENV) {
            let dir = std::path::PathBuf::from(dir);
            let ready_file = dir.join("ready");
            let vmm_flushed = dir.join("vmm-flushed");
            let qsd_quit = dir.join("qsd-quit");

            // Match `run()` order: install the signal handler before spawning the VMM.
            signal::watch_for_logout().unwrap();

            let (mut owner, control) = UnixStream::pair().unwrap();
            owner.write_all(&[1]).unwrap();
            control.set_nonblocking(true).unwrap();

            let (here, there) = UnixStream::pair().unwrap();
            let monitor =
                std::io::BufReader::new(crate::vmm_control::Timed { stream: here, end: Instant::now() });
            let qsd_script = format!(
                r#"read -r q && test "$q" = '{{"execute":"quit"}}' && echo quit > {} && echo '{{"return":{{}}}}' && exit 0"#,
                qsd_quit.display()
            );
            let mut qsd_cmd = Command::new("sh");
            qsd_cmd
                .args(["-c", &qsd_script])
                .stdin(Stdio::from(OwnedFd::from(there.try_clone().unwrap())))
                .stdout(Stdio::from(OwnedFd::from(there)));
            let qsd_child = detached(&mut qsd_cmd).spawn().unwrap();
            let mut servers = vec![super::super::server::tests::from_parts(qsd_child, monitor)];

            let vmm_script = format!(
                "trap 'sleep 0.15; echo flushed > {}; exit 0' TERM\n\
                 echo ready > {}\n\
                 i=0; while [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done\n",
                vmm_flushed.display(),
                ready_file.display()
            );
            let mut vmm = detached(Command::new("sh").args(["-c", &vmm_script])).spawn().unwrap();

            supervise_until_end(&mut vmm, &mut servers, control, VMM_STOP_WAIT).unwrap();
            return;
        }

        let scratch = crate::testing::Scratch::new();
        let dir = scratch.path("sigterm-test");
        std::fs::create_dir_all(&dir).unwrap();
        let ready_file = dir.join("ready");
        let vmm_flushed = dir.join("vmm-flushed");
        let qsd_quit = dir.join("qsd-quit");

        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .env(CHILD_ENV, &dir)
            .args([
                "--exact",
                "qcow2::supervisor::tests::sigterm_waits_for_writing_vmm_and_runs_quit_all",
                "--nocapture",
            ])
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready_file.exists() {
            assert!(Instant::now() < deadline, "test supervisor child never became ready");
            std::thread::sleep(Duration::from_millis(10));
        }

        let pid = Pid::from_raw(child.id() as i32).unwrap();
        rustix::process::kill_process(pid, Signal::TERM).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "supervisor exited abnormally on SIGTERM: {status}");
        assert!(vmm_flushed.exists(), "VMM did not finish flushing its writes before exit");
        assert!(qsd_quit.exists(), "Server::quit_all did not run QMP quit after SIGTERM");
    }

    #[test]
    fn logout_does_not_send_a_second_term_during_short_teardown_after_the_last_saves() {
        use std::io::Write;
        let (mut owner, control) = UnixStream::pair().unwrap();
        owner.write_all(&[1]).unwrap();
        let mut vmm = detached(Command::new("sleep").arg("0.15")).spawn().unwrap();
        supervise(&mut vmm, &mut [], control, VMM_STOP_WAIT, || true).unwrap();
        assert!(vmm.wait().unwrap().success());
    }

    #[test]
    fn sigterm_kills_unresponsive_vmm_after_limit_and_still_runs_quit_all() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        let scratch = crate::testing::Scratch::new();
        let ready = scratch.path("vmm-ready");
        let qsd_quit = scratch.path("qsd-quit");
        let (mut owner, control) = UnixStream::pair().unwrap();
        owner.write_all(&[1]).unwrap();
        control.set_nonblocking(true).unwrap();

        let (here, there) = UnixStream::pair().unwrap();
        let monitor =
            std::io::BufReader::new(crate::vmm_control::Timed { stream: here, end: Instant::now() });
        let qsd_script = format!(
            r#"read -r q && test "$q" = '{{"execute":"quit"}}' && echo quit > {} && echo '{{"return":{{}}}}' && exit 0"#,
            qsd_quit.display()
        );
        let mut qsd_cmd = Command::new("sh");
        qsd_cmd
            .args(["-c", &qsd_script])
            .stdin(Stdio::from(OwnedFd::from(there.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(there)));
        let qsd_child = detached(&mut qsd_cmd).spawn().unwrap();
        let mut servers = vec![super::super::server::tests::from_parts(qsd_child, monitor)];

        let vmm_script = format!("trap '' TERM; touch {}; exec sleep 30", ready.display());
        let mut vmm = detached(Command::new("sh").args(["-c", &vmm_script])).spawn().unwrap();
        let wait_ready = Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(Instant::now() < wait_ready);
            std::thread::sleep(Duration::from_millis(10));
        }

        let start = Instant::now();
        let err =
            supervise(&mut vmm, &mut servers, control, Duration::from_millis(250), || true).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.0, LOST);
        assert!(elapsed >= Duration::from_millis(200), "escalated too early: {elapsed:?}");
        assert_eq!(vmm.wait().unwrap().signal(), Some(Signal::KILL.as_raw()));
        assert!(qsd_quit.exists(), "Server::quit_all must still run after VMM SIGKILL");
    }

    /// `run()` must install its logout handlers before starting storage servers so a signal during
    /// server setup is caught cleanly rather than killing the supervisor before `supervise_until_end`.
    #[test]
    fn run_catches_logout_before_starting_storage_servers() {
        const CHILD_ENV: &str = "GH_TEST_QCOW2_EARLY_LOGOUT";
        if let Ok(name) = std::env::var(CHILD_ENV) {
            let signal = if name == "HUP" { Signal::HUP } else { Signal::TERM };
            let args = vec![
                r#"[{"path":"/nonexistent-qcow2-sigterm-test","backing":[]}]"#.to_owned(),
                "/nonexistent-jail".to_owned(),
                "/nonexistent-notes".to_owned(),
                "0".to_owned(),
                "/nonexistent-vmm".to_owned(),
            ];
            let err = run(&args).unwrap_err();
            assert_ne!(err.0, INTERRUPTED, "unexpected interrupted before signal: {err}");
            // `run()` failed during server start before reaching `supervise_until_end`. If `run()`
            // did not install `watch_for_logout()` up front, the signal kills the process with SIG_DFL.
            rustix::process::kill_process(rustix::process::getpid(), signal).unwrap();
            let deadline = Instant::now() + Duration::from_millis(200);
            while !signal::asked_to_end() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(signal::asked_to_end(), "run() must catch {name} before starting storage servers");
            assert_eq!(run(&args).unwrap_err().0, INTERRUPTED);
            return;
        }

        for name in ["TERM", "HUP"] {
            let (_owner, starter) = UnixStream::pair().unwrap();
            let exe = std::env::current_exe().unwrap();
            // Whoever runs the tests may have hangups ignored.
            let status = Command::new("env")
                .arg("--default-signal=TERM,HUP")
                .arg(exe)
                .env(CHILD_ENV, name)
                .args([
                    "--exact",
                    "qcow2::supervisor::tests::run_catches_logout_before_starting_storage_servers",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .stdin(Stdio::from(OwnedFd::from(starter)))
                .status()
                .unwrap();
            assert!(status.success(), "supervisor child died on {name} before server setup: {status}");
        }
    }
}

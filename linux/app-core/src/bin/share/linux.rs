use guesthouse_app_core::share::FOLDER_OPENS_WITHIN;
use guesthouse_jail::{Grant, Plan, Support, disable_dumpable, filters, landlock, seccomp};
use guesthouse_share_core::{Access, Share, run_stdio_confined, serve_listener};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, set_parent_process_death_signal};
use std::ffi::OsString;
use std::io::{Error, Read, Result, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, parent_id};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

#[path = "channel.rs"]
mod channel;

const CHANNEL: &str = "--channel";
const SOCKET: &str = "--socket";
/// The server's own mode, with the pid of the process it ends with.
const SERVE: &str = "--serve";
const SETTINGS: [&str; 3] = ["SHARE", "SHARE_KEY", "SHARE_ACCESS"];
/// The machine is to start without a jail, as every helper of `guesthouse-vmm` is told.
const JAIL: &str = "GUESTHOUSE_JAIL";
const NO_JAIL: &str = "off";
/// What the server says on its output once a guest can be let at it. Its socket is there before that.
const READY: &[u8] = b"\n";

pub fn main() -> ExitCode {
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    let failed = match words.as_slice() {
        [] => return run_stdio_confined(confine_for_qemu),
        [flag, socket, dashes, program, arguments @ ..]
            if (flag == SOCKET || flag == CHANNEL) && dashes == "--" =>
        {
            serve_beside(socket, flag == CHANNEL, program, arguments).err()
        }
        [flag, socket, parent] if flag == SERVE => match parent.to_str().and_then(|pid| pid.parse().ok()) {
            Some(parent) => serve((!socket.is_empty()).then(|| Path::new(socket)), parent).err(),
            None => return ExitCode::from(2),
        },
        _ => return ExitCode::from(2),
    };
    match failed {
        None => ExitCode::SUCCESS,
        Some(error) => {
            eprintln!("guesthouse-share: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Starts the server and becomes `program`. It only returns with why it couldn't.
fn serve_beside(target: &OsString, channel: bool, program: &OsString, arguments: &[OsString]) -> Result<()> {
    let mut command = Command::new(program);
    command.args(arguments);
    let mut server = Command::new(std::env::current_exe()?);
    server.arg(SERVE);
    let net = if channel {
        let (net, folder) = UnixStream::pair()?;
        server.arg("").stdin(Stdio::from(OwnedFd::from(folder)));
        Some(net)
    } else {
        let _ = std::fs::remove_file(target);
        server.arg(target).stdin(Stdio::null());
        None
    };
    // Keep only stdin/stdout/stderr so inherited descriptors meant for `program` (such as
    // net-helper's cut file) never reach the confined share server.
    guesthouse_jail::launch::keep_only(&mut server, None);
    let mut child = server.arg(std::process::id().to_string()).stdout(Stdio::piped()).spawn()?;
    drop(server);
    let mut said = child.stdout.take().ok_or_else(|| Error::other("the server has no output"))?;
    if !comes_within(&said, FOLDER_OPENS_WITHIN)? {
        let _ = child.kill();
        return Err(Error::other("the shared folder did not open in time"));
    }
    if said.read(&mut [0; READY.len()])? == 0 {
        return Err(Error::other(format!("the shared folder is not served ({})", child.wait()?)));
    }
    if let Some(net) = &net {
        // Only this exec inherits the channel. The server already has its own end on stdin.
        fcntl_setfd(net, FdFlags::empty())?;
        command.arg("--share-channel").arg(format!("{}:{}", target.to_string_lossy(), net.as_raw_fd()));
    }
    // The key is the server's alone.
    SETTINGS.iter().for_each(|name| {
        command.env_remove(name);
    });
    Err(command.exec())
}

/// Waits for a word, or the end, of what a program says.
fn comes_within(said: &impl AsFd, patience: Duration) -> Result<bool> {
    let end = Instant::now() + patience;
    loop {
        let left = Timespec::try_from(end.saturating_duration_since(Instant::now())).map_err(Error::other)?;
        match poll(&mut [PollFd::new(said, PollFlags::IN)], Some(&left)) {
            Err(Errno::INTR) => {}
            found => return Ok(found? > 0),
        }
    }
}

/// Without a socket path the server inherits the channel on stdin.
fn serve(socket: Option<&Path>, parent: u32) -> Result<()> {
    // Belt-and-suspenders close for kernels without CLOSE_RANGE_CLOEXEC or direct `--serve` calls.
    guesthouse_jail::launch::close_extra_descriptors()?;
    set_parent_process_death_signal(Some(Signal::KILL))?;
    let ended = || Error::other("the program it serves the folder for has ended");
    let pid = i32::try_from(parent).ok().and_then(Pid::from_raw).ok_or_else(ended)?;
    let program = pidfd_open(pid, PidfdFlags::empty())?;
    if parent_id() != parent {
        return Err(ended());
    }
    // What a program was started with stays to be read in `/proc`, whatever it does to its variables. This
    // closes that, and its memory, to the user's other programs.
    disable_dumpable()?;
    let [folder, key, access] = SETTINGS.map(|name| std::env::var_os(name).unwrap_or_default());
    let access =
        access.to_str().and_then(Access::from_word).ok_or_else(|| Error::other("no SHARE_ACCESS"))?;
    let share = Share::new(folder.as_ref(), &key.to_string_lossy(), access)?;
    let listener = socket.map(UnixListener::bind).transpose()?;
    if std::env::var_os(JAIL).is_none_or(|word| word != NO_JAIL) {
        confine(folder.as_ref(), access, listener.is_none())?;
    }
    // Only now, as the jail's rules for files hold for this thread and those it starts from here on.
    end_with(program)?;
    if let Some(listener) = listener {
        std::io::stdout().write_all(READY)?;
        serve_listener(share, &listener)
    } else {
        channel::serve(share)
    }
}

/// Ends this process when `program` does. The kernel sends the signal of a parent's death with the parent's
/// own rights, and the net helper's jail lets it signal nobody, so that signal doesn't come from there.
fn end_with(program: OwnedFd) -> Result<()> {
    let wait = move || {
        while poll(&mut [PollFd::new(&program, PollFlags::IN)], None) == Err(Errno::INTR) {}
        std::process::exit(0)
    };
    std::thread::Builder::new().spawn(wait).map(drop)
}

/// What faces the guest here reaches the folder and nothing else, no network and no other file.
fn confine(folder: &Path, access: Access, channel: bool) -> Result<()> {
    let writable = access == Access::ReadWrite;
    let mut plan = Plan::default();
    plan.grant(if writable { Grant::Own } else { Grant::Read }, folder);
    landlock::apply(&plan)?;
    let filter = if channel { filters::share_channel(writable) } else { filters::share_server(writable) };
    seccomp::install(&filter, seccomp::Threads::All)
}

/// The same for a child of QEMU's, inside the jail QEMU has. On a kernel without the parts for a jail QEMU
/// has none either, and the user was asked.
fn confine_for_qemu(folder: &Path, access: Access) -> Result<()> {
    disable_dumpable()?;
    if Support::probe().refusal().is_some() { Ok(()) } else { confine(folder, access, false) }
}

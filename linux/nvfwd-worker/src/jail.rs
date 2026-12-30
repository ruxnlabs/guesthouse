// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Path setup happens while single threaded. After confinement only
//! pre-opened sockets, the selected devices and the policy are needed.
use crate::Config;
use guesthouse_jail::{
    self as jail, Grant, Plan, landlock,
    seccomp::{self, Threads},
};
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    net::{SocketAddr, UnixListener, UnixStream},
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static SOCKET: AtomicI32 = AtomicI32::new(-1);
static STOPPING: AtomicBool = AtomicBool::new(false);
extern "C" fn terminate(_: libc::c_int) {
    STOPPING.store(true, Ordering::SeqCst);
    let fd = SOCKET.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: shutdown is async-signal-safe and wakes accept/recvmsg.
        unsafe {
            libc::shutdown(fd, libc::SHUT_RDWR);
        }
    }
}
pub fn monitor(fd: RawFd) {
    SOCKET.store(fd, Ordering::SeqCst);
    if stopping() {
        terminate(0)
    }
}
pub fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}
pub fn signals(detached: bool) -> io::Result<()> {
    // SAFETY: sigaction copies its input. prctl takes only scalar arguments.
    unsafe {
        let parent = libc::getppid();
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = terminate as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        if !detached {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::other("parent exited during startup"));
            }
        }
    }
    Ok(())
}

pub fn private_file(path: &Path, display: bool) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .read(display)
        .append(!display)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other("expected privately owned regular file"));
    }
    f.set_permissions(Permissions::from_mode(0o600))?;
    Ok(f)
}
fn directory(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
}

pub fn bind(path: &Path) -> io::Result<UnixListener> {
    SocketAddr::from_pathname(path)?;
    let name = CString::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?.as_bytes())?;
    let parent = directory(path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
    let mut nonce = [0; 16];
    // SAFETY: nonce is writable for exactly the requested length.
    if unsafe { libc::getrandom(nonce.as_mut_ptr().cast(), nonce.len(), 0) } != nonce.len() as isize {
        return Err(io::Error::last_os_error());
    }
    let stage = format!("/proc/self/fd/{}/.nvfwd-{:032x}", parent.as_raw_fd(), u128::from_ne_bytes(nonce));
    DirBuilder::new().mode(0o700).create(&stage)?;
    let result = (|| {
        let dir = directory(Path::new(&stage))?;
        let meta = dir.metadata()?;
        // SAFETY: geteuid has no preconditions. Reject a substituted directory.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let d = dir.as_raw_fd();
        let listener = UnixListener::bind(format!("/proc/self/fd/{d}/socket"))?;
        // SAFETY: both directory descriptors are pinned and the basenames
        // are NUL terminated. Never replace an existing destination.
        unsafe {
            if libc::fchmodat(d, c"socket".as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) != 0
                || libc::renameat2(
                    d,
                    c"socket".as_ptr(),
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                ) != 0
            {
                let err = io::Error::last_os_error();
                libc::unlinkat(d, c"socket".as_ptr(), 0);
                return Err(err);
            }
        }
        Ok(listener)
    })();
    let _ = fs::remove_dir(stage);
    result
}

pub fn same_uid(stream: &UnixStream) -> io::Result<()> {
    let mut uid = libc::ucred { uid: 0, gid: 0, pid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the two output arguments point at a sized ucred and its length.
    unsafe {
        if libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut uid).cast(),
            &mut len,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if len as usize != size_of::<libc::ucred>() || uid.uid != libc::geteuid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
pub fn plan(cfg: &Config) -> Plan {
    let mut plan = Plan::default();
    plan.grant(Grant::Read, &cfg.allow);
    if !cfg.nogpu {
        plan.grant(Grant::Device, "/dev/nvidiactl")
            .grant(Grant::Device, cfg.card_path())
            .grant(Grant::Device, "/dev/nvidia-uvm");
        if let Some(node) = &cfg.render_node {
            plan.grant(Grant::Device, node);
        }
    }
    plan
}

static SCOPES_ISOLATED: AtomicBool = AtomicBool::new(false);

/// The sensor program runs beside the worker, and only from Landlock's sixth version on, Linux 6.12, can
/// neither send the other's neighbours a signal.
pub fn can_confine_sensors(required: bool, abi: u32) -> bool {
    abi >= 6 || (!required && abi == 0)
}

pub fn isolate_scopes(required: bool) -> io::Result<()> {
    let abi = landlock::abi();
    if !required && abi == 0 {
        return Ok(());
    }
    if required && abi < 6 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("nvfwd-sensord requires kernel Landlock ABI >= 6 (LANDLOCK_SCOPE_SIGNAL), got ABI {abi}"),
        ));
    }
    landlock::isolate_scopes()?;
    SCOPES_ISOLATED.store(true, Ordering::SeqCst);
    Ok(())
}

pub fn prepare_landlock(plan: &Plan, required: bool) -> io::Result<Option<landlock::Prepared>> {
    let abi = landlock::abi();
    if !required && abi == 0 {
        return Ok(None);
    }
    if required && abi < 6 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("nvfwd-sensord requires kernel Landlock ABI >= 6 (LANDLOCK_SCOPE_SIGNAL), got ABI {abi}"),
        ));
    }
    landlock::prepare(plan).map(Some)
}

pub fn confine(cfg: &Config) -> io::Result<()> {
    if !jail::only_thread()? {
        return Err(io::Error::other("confinement requires a single thread"));
    }
    jail::disable_dumpable()?;
    let filter = jail::filters::nvfwd_worker(false);
    let prepared = if !cfg.require_sandbox && landlock::abi() == 0 {
        None
    } else if SCOPES_ISOLATED.load(Ordering::SeqCst) {
        Some(landlock::prepare_without_scopes(&plan(cfg))?)
    } else {
        Some(landlock::prepare(&plan(cfg))?)
    };
    if let Some(prepared) = prepared {
        prepared.restrict_self()?;
    }
    seccomp::install(&filter, Threads::All)
}

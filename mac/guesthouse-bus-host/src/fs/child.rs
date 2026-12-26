// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Spawn and reap `guesthouse-fsd --shm` with fixed descriptors for the shared slabs.

#[cfg(target_os = "macos")]
use super::shm::move_fd_above;
use super::shm::{GHFS_CTRL_FD, GHFS_SHM_FD};
#[cfg(target_os = "macos")]
use super::supervisor_proto::{RecvMsgOutcome, SUP_MSG_BYTES, recv_msg_with_fds, send_msg_with_fds};
use crate::FsConfig;
#[cfg(target_os = "macos")]
use crate::shm::set_cloexec;
use crate::shm::set_nonblock;
#[cfg(target_os = "macos")]
use crate::shm::set_nosigpipe;
use std::ffi::c_int;
#[cfg(target_os = "macos")]
use std::ffi::{CString, c_char};
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::FromRawFd;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn posix_spawn_file_actions_addchdir_np(
        file_actions: *mut libc::posix_spawn_file_actions_t,
        path: *const c_char,
    ) -> c_int;
    fn posix_spawn_file_actions_addinherit_np(
        file_actions: *mut libc::posix_spawn_file_actions_t,
        filedes: c_int,
    ) -> c_int;
}

#[derive(Clone, Debug)]
pub(super) struct FsdSpawnSpec {
    fsd_bin: PathBuf,
    share_path: PathBuf,
    mode_arg: &'static str,
    cache_ms: u32,
}

pub(super) struct FsdProcess {
    pid: libc::pid_t,
    pub(super) started_at: Instant,
}

impl FsdProcess {
    #[inline]
    pub(super) fn pid(&self) -> libc::pid_t {
        self.pid
    }

    pub(super) fn terminate_and_reap(self) {
        terminate_and_reap_pid(self.pid);
    }
}

pub(super) struct FsdChild {
    pid: libc::pid_t,
    pub(super) req_tx: OwnedFd,
    pub(super) rep_rx: OwnedFd,
    pub(super) started_at: Instant,
}

impl FsdChild {
    #[cfg(target_os = "linux")]
    pub(super) fn spawn(spec: &FsdSpawnSpec, shm_fd: RawFd, ctrl_fd: RawFd) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        debug_assert!(shm_fd > GHFS_CTRL_FD && ctrl_fd > GHFS_CTRL_FD);
        let (req_r, req_w) = std::io::pipe()?;
        let (rep_r, rep_w) = std::io::pipe()?;
        set_nonblock(req_w.as_raw_fd())?;
        set_nonblock(rep_r.as_raw_fd())?;
        let parent = std::process::id();
        let mut cmd = Command::new(&spec.fsd_bin);
        cmd.env_clear()
            .current_dir("/")
            .arg("--shm")
            .arg(spec.mode_arg)
            .arg(&spec.share_path)
            .stdin(req_r)
            .stdout(rep_w)
            .stderr(Stdio::null());
        if spec.cache_ms > 0 {
            cmd.arg(spec.cache_ms.to_string());
        }
        // SAFETY: both sources are held above fd 4 for the duration of spawn.
        // Only async-signal-safe operations run between fork and exec. Mark
        // descriptors >= 5 CLOEXEC so the std exec-error pipe still works.
        unsafe {
            cmd.pre_exec(move || {
                // The child must never gain privileges by executing a setuid file.
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                guesthouse_jail::no_new_privileges()?;
                // guesthouse-jail's Linux seccomp tables support x86_64 and aarch64.
                #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                if libc::dup2(shm_fd, GHFS_SHM_FD) < 0
                    || libc::dup2(ctrl_fd, GHFS_CTRL_FD) < 0
                    || libc::syscall(libc::SYS_close_range, 5u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Reaping is shared with the supervisor through waitpid.
        let pid = cmd.spawn()?.id() as libc::pid_t;
        Ok(Self { pid, req_tx: req_w.into(), rep_rx: rep_r.into(), started_at: Instant::now() })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn spawn(spec: &FsdSpawnSpec, shm_fd: RawFd, ctrl_fd: RawFd) -> io::Result<Self> {
        let c_bin = CString::new(spec.fsd_bin.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "fsd_bin contains NUL"))?;
        let c_share = CString::new(spec.share_path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "share_path contains NUL"))?;
        let c_shm_flag = CString::new("--shm").expect("static");
        let c_mode = CString::new(spec.mode_arg).expect("static");
        let c_cache = if spec.cache_ms > 0 {
            Some(CString::new(spec.cache_ms.to_string()).expect("digits"))
        } else {
            None
        };

        let mut req_fds = [-1 as c_int; 2];
        let mut rep_fds = [-1 as c_int; 2];
        // SAFETY: `req_fds` and `rep_fds` are 2-element `c_int` arrays.
        if unsafe { libc::pipe(req_fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `req_fds` were created by `pipe`.
        let req_r_raw = unsafe { OwnedFd::from_raw_fd(req_fds[0]) };
        // SAFETY: `req_fds[1]` was created by `pipe`.
        let req_w_raw = unsafe { OwnedFd::from_raw_fd(req_fds[1]) };

        // SAFETY: `rep_fds` is a 2-element `c_int` array.
        if unsafe { libc::pipe(rep_fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `rep_fds[0]` was created by `pipe`.
        let rep_r_raw = unsafe { OwnedFd::from_raw_fd(rep_fds[0]) };
        // SAFETY: `rep_fds[1]` was created by `pipe`.
        let rep_w_raw = unsafe { OwnedFd::from_raw_fd(rep_fds[1]) };

        // Move all 4 pipe ends strictly above FD 4 so adddup2(0/1/3/4) cannot collide.
        let req_r = move_fd_above(req_r_raw, GHFS_CTRL_FD + 1)?;
        let req_w = move_fd_above(req_w_raw, GHFS_CTRL_FD + 1)?;
        let rep_r = move_fd_above(rep_r_raw, GHFS_CTRL_FD + 1)?;
        let rep_w = move_fd_above(rep_w_raw, GHFS_CTRL_FD + 1)?;

        set_nonblock(req_w.as_raw_fd())?;
        set_nosigpipe(req_w.as_raw_fd())?;
        set_nonblock(rep_r.as_raw_fd())?;

        // Ensure both SHM FDs are strictly above FD 4 (guaranteed by PshmRegion::create_unlinked).
        debug_assert!(shm_fd > GHFS_CTRL_FD);
        debug_assert!(ctrl_fd > GHFS_CTRL_FD);

        let mut argv_ptrs: Vec<*mut c_char> = vec![
            c_bin.as_ptr().cast_mut(),
            c_shm_flag.as_ptr().cast_mut(),
            c_mode.as_ptr().cast_mut(),
            c_share.as_ptr().cast_mut(),
        ];
        if let Some(ref c_ms) = c_cache {
            argv_ptrs.push(c_ms.as_ptr().cast_mut());
        }
        argv_ptrs.push(std::ptr::null_mut());
        let env_ptrs: [*mut c_char; 1] = [std::ptr::null_mut()];

        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        let mut fa: libc::posix_spawn_file_actions_t = std::ptr::null_mut();

        // SAFETY: `attr` is initialized and always destroyed before returning.
        let mut rc = unsafe { libc::posix_spawnattr_init(&mut attr) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        // SAFETY: `attr` is initialized.
        rc = unsafe { libc::posix_spawnattr_setflags(&mut attr, libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16) };
        if rc != 0 {
            // SAFETY: `attr` was initialized.
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return Err(io::Error::from_raw_os_error(rc));
        }

        // SAFETY: `fa` is initialized and always destroyed before returning.
        rc = unsafe { libc::posix_spawn_file_actions_init(&mut fa) };
        if rc != 0 {
            // SAFETY: `attr` was initialized.
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return Err(io::Error::from_raw_os_error(rc));
        }

        let mut pid: libc::pid_t = -1;
        // SAFETY: all source descriptors (`req_r`, `rep_w`, `shm_fd`, `ctrl_fd`) are open and > 4;
        // `c_bin`, `argv_ptrs`, and `env_ptrs` are NUL-terminated for the duration of `posix_spawn`.
        unsafe {
            if rc == 0 {
                rc = posix_spawn_file_actions_addchdir_np(&mut fa, c"/".as_ptr());
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, req_r.as_raw_fd(), libc::STDIN_FILENO);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, rep_w.as_raw_fd(), libc::STDOUT_FILENO);
            }
            if rc == 0 {
                rc = posix_spawn_file_actions_addinherit_np(&mut fa, libc::STDERR_FILENO);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, shm_fd, GHFS_SHM_FD);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, ctrl_fd, GHFS_CTRL_FD);
            }
            if rc == 0 {
                rc = libc::posix_spawn(
                    &mut pid,
                    c_bin.as_ptr(),
                    &fa,
                    &attr,
                    argv_ptrs.as_ptr(),
                    env_ptrs.as_ptr(),
                );
            }
            libc::posix_spawn_file_actions_destroy(&mut fa);
            libc::posix_spawnattr_destroy(&mut attr);
        }

        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }

        // Child ends (`req_r`, `rep_w`) close automatically on drop here.
        Ok(Self { pid, req_tx: req_w, rep_rx: rep_r, started_at: Instant::now() })
    }

    #[inline]
    pub(super) fn pid(&self) -> libc::pid_t {
        self.pid
    }

    /// Splits a spawned child into its process handle (`FsdProcess`, retained by `FsdSupervisor`
    /// for reaping) and `(req_tx, rep_rx)` pipe descriptors (transferred to `FsWorker` via
    /// `SCM_RIGHTS` and dropped by the supervisor immediately after sending).
    pub(super) fn into_process_and_pipes(self) -> (FsdProcess, OwnedFd, OwnedFd) {
        (FsdProcess { pid: self.pid, started_at: self.started_at }, self.req_tx, self.rep_rx)
    }

    pub(super) fn terminate_and_reap(self) {
        let pid = self.pid;
        // Close pipes first so child sees EOF on stdin and can exit cleanly on its own.
        drop(self.req_tx);
        drop(self.rep_rx);
        terminate_and_reap_pid(pid);
    }
}

#[cfg(target_os = "macos")]
const LAUNCHER_CMD_SPAWN: u8 = 1;
#[cfg(target_os = "macos")]
const LAUNCHER_CMD_TERMINATE: u8 = 2;

/// Pre-Seatbelt privilege-separated launcher holding an immutable [`FsdSpawnSpec`].
///
/// Forked while `fs-supervisor` is still single-threaded and before Seatbelt is entered, so the
/// main `fs-supervisor` process can drop `process-fork`, `process-exec`, and `signal (target
/// children)` completely. Even a compromised `fs-supervisor` can only ask this launcher to spawn
/// the pre-configured `guesthouse-fsd` binary with its fixed mode and canonical share path.
#[cfg(target_os = "macos")]
pub(super) struct FsdLauncher {
    sock: UnixStream,
    launcher_pid: libc::pid_t,
}

#[cfg(target_os = "macos")]
impl FsdLauncher {
    /// Forks the fixed-spec launcher child. Caller MUST be single-threaded before Seatbelt entry.
    pub(super) fn fork_for_spec(spec: FsdSpawnSpec) -> io::Result<Self> {
        let (parent_sock, child_sock) = UnixStream::pair()?;
        set_cloexec(parent_sock.as_raw_fd())?;
        set_cloexec(child_sock.as_raw_fd())?;
        set_nosigpipe(parent_sock.as_raw_fd())?;
        set_nosigpipe(child_sock.as_raw_fd())?;

        // SAFETY: Called while `fs-supervisor` is single-threaded prior to spawning any threads
        // or initializing CoreFoundation/FSEvents. The child closes all unrelated FDs, resets
        // signal dispositions, runs a tiny synchronous loop, and terminates via `_exit(0)`.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            let keep_fd = child_sock.as_raw_fd();
            std::mem::forget(parent_sock);
            // SAFETY: restore default signal handlers so launcher does not touch parent's signal
            // pipe, and ignore SIGTERM/SIGINT so teardown happens strictly via parent EOF.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            }
            close_other_fds(keep_fd);
            run_launcher_child(child_sock, spec);
        }
        drop(child_sock);
        Ok(Self { sock: parent_sock, launcher_pid: pid })
    }

    pub(super) fn spawn(&self, shm_fd: RawFd, ctrl_fd: RawFd) -> io::Result<FsdChild> {
        let mut cmd = [0u8; SUP_MSG_BYTES];
        cmd[0] = LAUNCHER_CMD_SPAWN;
        send_exact_with_fds(self.sock.as_raw_fd(), &cmd, &[shm_fd, ctrl_fd])?;
        let mut rep = [0u8; SUP_MSG_BYTES];
        let mut fds = recv_exact_with_fds(self.sock.as_raw_fd(), &mut rep, 2)?;
        let rc = i32::from_le_bytes(rep[0..4].try_into().expect("4 bytes"));
        let child_pid = i32::from_le_bytes(rep[4..8].try_into().expect("4 bytes"));
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        if fds.len() != 2 || child_pid <= 0 {
            return Err(io::Error::other("invalid fsd launcher reply"));
        }
        let rep_rx = fds.pop().expect("len == 2");
        let req_tx = fds.pop().expect("len == 1");
        set_nonblock(req_tx.as_raw_fd())?;
        set_nosigpipe(req_tx.as_raw_fd())?;
        set_nonblock(rep_rx.as_raw_fd())?;
        Ok(FsdChild { pid: child_pid, req_tx, rep_rx, started_at: Instant::now() })
    }

    pub(super) fn terminate_child(&self) {
        let mut cmd = [0u8; SUP_MSG_BYTES];
        cmd[0] = LAUNCHER_CMD_TERMINATE;
        if send_exact_with_fds(self.sock.as_raw_fd(), &cmd, &[]).is_ok() {
            let mut rep = [0u8; SUP_MSG_BYTES];
            let _ = recv_exact_with_fds(self.sock.as_raw_fd(), &mut rep, 0);
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for FsdLauncher {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
        // Wait briefly for launcher to reap any child and exit on EOF; fall back to reap.
        if !waitpid_bounded(self.launcher_pid, Duration::from_millis(500)) {
            terminate_and_reap_pid(self.launcher_pid);
        }
    }
}

#[cfg(target_os = "macos")]
fn close_other_fds(keep_fd: RawFd) {
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: valid writable rlimit struct.
    let limit = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut rl) } == 0 && rl.rlim_cur > 0 {
        (rl.rlim_cur as i32).min(4096)
    } else {
        1024
    };
    for fd in 3..limit {
        if fd != keep_fd {
            // SAFETY: closing inherited descriptors in forked child before exec/loop.
            unsafe {
                libc::close(fd);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn send_exact_with_fds(sock_fd: RawFd, payload: &[u8; SUP_MSG_BYTES], fds: &[RawFd]) -> io::Result<()> {
    loop {
        match send_msg_with_fds(sock_fd, payload, fds)? {
            super::supervisor_proto::SendMsgOutcome::Sent => return Ok(()),
            super::supervisor_proto::SendMsgOutcome::WouldBlock => continue,
            super::supervisor_proto::SendMsgOutcome::Closed => {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "fsd launcher closed"));
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn recv_exact_with_fds(
    sock_fd: RawFd,
    dst: &mut [u8; SUP_MSG_BYTES],
    max_fds: usize,
) -> io::Result<Vec<OwnedFd>> {
    let mut filled = 0usize;
    let mut all_fds = Vec::new();
    while filled < dst.len() {
        let room_fds = max_fds.saturating_sub(all_fds.len());
        match recv_msg_with_fds(sock_fd, &mut dst[filled..], room_fds)? {
            RecvMsgOutcome::Data { bytes, fds } => {
                filled += bytes;
                all_fds.extend(fds);
            }
            RecvMsgOutcome::WouldBlock => continue,
            RecvMsgOutcome::Eof => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "fsd launcher closed"));
            }
            RecvMsgOutcome::FatalCtrunc => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "fsd launcher MSG_CTRUNC"));
            }
        }
    }
    Ok(all_fds)
}

#[cfg(target_os = "macos")]
fn run_launcher_child(sock: UnixStream, spec: FsdSpawnSpec) -> ! {
    let fd = sock.as_raw_fd();
    let mut current_pid: libc::pid_t = 0;
    loop {
        let mut cmd = [0u8; SUP_MSG_BYTES];
        let Ok(mut fds) = recv_exact_with_fds(fd, &mut cmd, 2) else {
            break;
        };
        match cmd[0] {
            LAUNCHER_CMD_SPAWN => {
                if current_pid > 0 {
                    terminate_and_reap_pid(current_pid);
                    current_pid = 0;
                }
                if fds.len() != 2 {
                    let mut rep = [0u8; SUP_MSG_BYTES];
                    rep[0..4].copy_from_slice(&libc::EINVAL.to_le_bytes());
                    let _ = send_exact_with_fds(fd, &rep, &[]);
                    continue;
                }
                let raw_ctrl = fds.pop().expect("len == 2");
                let raw_shm = fds.pop().expect("len == 1");
                let res = move_fd_above(raw_shm, GHFS_CTRL_FD + 1).and_then(|shm| {
                    let ctrl = move_fd_above(raw_ctrl, GHFS_CTRL_FD + 1)?;
                    FsdChild::spawn(&spec, shm.as_raw_fd(), ctrl.as_raw_fd())
                });
                match res {
                    Ok(child) => {
                        let (proc, req_tx, rep_rx) = child.into_process_and_pipes();
                        current_pid = proc.pid();
                        let mut rep = [0u8; SUP_MSG_BYTES];
                        rep[4..8].copy_from_slice(&current_pid.to_le_bytes());
                        if send_exact_with_fds(fd, &rep, &[req_tx.as_raw_fd(), rep_rx.as_raw_fd()]).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let code = err.raw_os_error().unwrap_or(libc::EIO);
                        let mut rep = [0u8; SUP_MSG_BYTES];
                        rep[0..4].copy_from_slice(&code.to_le_bytes());
                        if send_exact_with_fds(fd, &rep, &[]).is_err() {
                            break;
                        }
                    }
                }
            }
            LAUNCHER_CMD_TERMINATE => {
                if current_pid > 0 {
                    terminate_and_reap_pid(current_pid);
                    current_pid = 0;
                }
                let rep = [0u8; SUP_MSG_BYTES];
                if send_exact_with_fds(fd, &rep, &[]).is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    if current_pid > 0 {
        terminate_and_reap_pid(current_pid);
    }
    // SAFETY: forked child must exit immediately without running parent destructors.
    unsafe { libc::_exit(0) }
}

fn terminate_and_reap_pid(pid: libc::pid_t) {
    if pid <= 0 {
        return;
    }
    if waitpid_bounded(pid, Duration::from_millis(100)) {
        return;
    }
    // SAFETY: `pid` is our child process, not yet reaped.
    let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
    if waitpid_bounded(pid, Duration::from_millis(200)) {
        return;
    }
    // SAFETY: `pid` did not exit after SIGTERM; force kill before blocking waitpid.
    let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
    let mut status: c_int = 0;
    loop {
        // SAFETY: `pid` is our unreaped child process.
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn waitpid_bounded(pid: libc::pid_t, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut status: c_int = 0;
    loop {
        // SAFETY: `pid` is our unreaped child process.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid || (r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn mode_arg_for(cfg: &FsConfig) -> &'static str {
    match (cfg.writable, cfg.project, cfg.quarantine) {
        (true, true, true) => "--sandbox-project-quarantine-rw",
        (true, false, true) => "--sandbox-quarantine-rw",
        (true, true, false) => "--sandbox-project-rw",
        (true, false, false) => "--sandbox-rw",
        (false, true, _) => "--sandbox-project",
        (false, false, _) => "--sandbox",
    }
}

pub(super) fn resolve_spawn_spec(
    cfg: &FsConfig,
    canonical_share: Option<&Path>,
    cache_ms: u32,
) -> io::Result<Option<FsdSpawnSpec>> {
    if cfg.share_path.as_os_str().is_empty() {
        return Ok(None);
    }

    let Some(share_path) = canonical_share else {
        if cfg.fsd_bin.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "guesthouse-fs share_path {} must be an existing absolute non-symlink directory",
                    cfg.share_path.display()
                ),
            ));
        }
        return Ok(None);
    };

    if let Some(ref explicit_bin) = cfg.fsd_bin {
        return Ok(Some(FsdSpawnSpec {
            fsd_bin: explicit_bin.clone(),
            share_path: share_path.to_path_buf(),
            mode_arg: mode_arg_for(cfg),
            cache_ms,
        }));
    }

    // Auto-discover sibling `guesthouse-fsd` next to the current executable (matching
    // guesthouse-fs.c); if absent (e.g. unit tests without helper binary), run in dry mode.
    let sibling =
        std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("guesthouse-fsd")));
    if let Some(bin) = sibling
        && bin.is_file()
    {
        return Ok(Some(FsdSpawnSpec {
            fsd_bin: bin,
            share_path: share_path.to_path_buf(),
            mode_arg: mode_arg_for(cfg),
            cache_ms,
        }));
    }

    Ok(None)
}

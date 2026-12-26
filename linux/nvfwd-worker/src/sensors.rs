// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The worker shares only its private RUSD page. The optional sensord
//! process owns the host RM client and writes the filtered readings.
use crate::{
    Config,
    fds::Card,
    jail,
    proto::*,
    rmargs::{Call, Fields},
    tables::*,
};
use guesthouse_jail::{Grant, Plan, disable_dumpable, filters, seccomp};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{fs::FileExt, net::UnixStream, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::time::Duration;

pub const RUSD_MAP_BYTES: u64 = 4096;
const RUSD_PAGE_BYTES: u64 = 0xc70;
const GUEST_MASK: u64 = 0x5f;
const CTRL_GET_ADDR_SPACE_TYPE: u32 = 0xd01;
const NOT_FOUND: u32 = 0x57;

struct Daemon {
    io: UnixStream,
    child: Child,
    pidfd: Option<OwnedFd>,
}
impl Daemon {
    fn start(cfg: &Config, sensord_path: &Path, card: &Card, page: &File) -> io::Result<Self> {
        let mut pair = [-1; 2];
        // SAFETY: socketpair writes exactly two newly owned descriptors.
        if unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr())
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let io = unsafe { UnixStream::from_raw_fd(pair[0]) };
        let child_end = unsafe { OwnedFd::from_raw_fd(pair[1]) };
        io.set_read_timeout(Some(Duration::from_secs(5)))?;
        io.set_write_timeout(Some(Duration::from_secs(5)))?;
        // Reserve both sources above the daemon's fixed numbers (3 and 4).
        let duplicate = |fd| -> io::Result<OwnedFd> {
            // SAFETY: F_DUPFD_CLOEXEC returns an independently owned descriptor.
            let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 5) };
            if new < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(new) })
        };
        let sock = duplicate(child_end.as_raw_fd())?;
        let data = duplicate(page.as_raw_fd())?;
        let mut plan = Plan::default();
        plan.grant(Grant::Run, sensord_path)
            .grant(Grant::Run, "/lib64/ld-linux-x86-64.so.2")
            .grant(Grant::Run, "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2")
            .grant(Grant::Device, "/dev/nvidiactl")
            .grant(Grant::Device, cfg.card_path());
        for path in ["/sys/module/nvidia/version", "/usr", "/lib", "/lib64", "/etc/ld.so.cache"] {
            plan.grant(Grant::Read, path);
        }
        let prepared_landlock = jail::prepare_landlock(&plan, cfg.require_sandbox)?;
        let mut ready_seccomp = seccomp::ready(&filters::nvfwd_sensord())?;
        let mut cmd = Command::new(sensord_path);
        cmd.env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).args([
            cfg.card_minor.to_string(),
            format!("{:#x}", card.gpu),
            card.instance.to_string(),
        ]);
        // Start before the VMM transfers any guest descriptors.
        let parent = std::process::id();
        // SAFETY: all rules and buffers are prepared before fork. The
        // closure only issues syscalls on scalars and live descriptors.
        unsafe {
            cmd.pre_exec(move || {
                disable_dumpable()?;
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                if libc::dup2(sock.as_raw_fd(), 3) < 0 || libc::dup2(data.as_raw_fd(), 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_close_range, 5u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
                    let err = io::Error::last_os_error();
                    if !matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
                        return Err(err);
                    }
                }
                if let Some(prepared) = &prepared_landlock {
                    prepared.restrict_self()?;
                }
                ready_seccomp.install()
            });
        }
        let child = cmd.spawn()?;
        // SAFETY: the child is still unreaped. Success yields a new owned fd.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
        let pidfd = (raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(raw as i32) });
        drop(cmd);
        drop(child_end);
        let mut daemon = Self { io, child, pidfd };
        if daemon.word()? == 0 {
            return Err(io::Error::other("no sensor client"));
        }
        // Keep post-startup IPC + Drop reap strictly bounded well below the VMM's 5s kick timeout.
        let io_timeout = Duration::from_millis(500);
        daemon.io.set_read_timeout(Some(io_timeout))?;
        daemon.io.set_write_timeout(Some(io_timeout))?;
        Ok(daemon)
    }
    fn word(&mut self) -> io::Result<u32> {
        let mut word = [0; 4];
        if self.io.read(&mut word)? != 4 {
            return Err(io::Error::other("truncated sensor response"));
        }
        Ok(u32::from_le_bytes(word))
    }
    fn update(&mut self, want: u64, active: &mut u64) -> io::Result<()> {
        let mut p = libc::pollfd { fd: self.io.as_raw_fd(), events: 0, revents: 0 };
        // SAFETY: p is a live pollfd for the duration of this call.
        if unsafe { libc::poll(&mut p, 1, 0) } > 0 && p.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Err(io::Error::other("sensor daemon disconnected"));
        }
        if want != *active {
            self.io.write_all(&want.to_le_bytes())?;
            if self.word()? == 0 {
                *active = want
            }
        }
        Ok(())
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.io.shutdown(std::net::Shutdown::Both);
        for _ in 0..20 {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Ok(Some(_)) => return,
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => return,
                Err(_) => break,
            }
        }
        let signal = if let Some(pidfd) = &self.pidfd {
            // SAFETY: the pidfd still refers to this child. A null siginfo
            // asks the kernel to supply the usual SIGKILL information.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    libc::SIGKILL,
                    ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        } else {
            self.child.kill()
        };
        if let Err(e) = signal {
            // Separate Landlock signal scopes can deny even a pidfd signal.
            // Do not block indefinitely, but reap a concurrent exit.
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = writeln!(
                    io::stderr(),
                    "nvfwd failed to terminate sensor daemon {} ({e})",
                    self.child.id()
                );
            }
        } else {
            let _ = self.child.wait();
        }
    }
}

struct Sensor {
    file: u32,
    mask: u64,
}
pub struct Sensors {
    pub page: File,
    daemon: Option<Daemon>,
    objects: HashMap<(u32, u32), Sensor>,
    mapping: HashSet<u32>,
    active: u64,
    refusals: u32,
    log: File,
}
impl Sensors {
    pub fn new(cfg: &Config, card: &Card, mut log: File) -> io::Result<Self> {
        let page = File::from(guesthouse_frame_socket::sized_buffer("nvfwd-sensors", RUSD_MAP_BYTES)?);
        let mut daemon = None;
        if let Some(path) = &cfg.sensord
            && !cfg.nogpu
        {
            match Daemon::start(cfg, path, card, &page) {
                Ok(d) => daemon = Some(d),
                Err(e) => {
                    let _ = writeln!(log, "sensors unavailable ({e})");
                    page.write_all_at(&[0; RUSD_MAP_BYTES as usize], 0)?;
                }
            }
        }
        Ok(Self {
            page,
            daemon,
            objects: HashMap::new(),
            mapping: HashSet::new(),
            active: 0,
            refusals: 0,
            log,
        })
    }
    fn update(&mut self) {
        let wanted = self.objects.values().fold(0, |mask, o| mask | o.mask);
        if let Some(d) = self.daemon.as_mut()
            && let Err(e) = d.update(wanted, &mut self.active)
        {
            self.daemon = None;
            self.active = 0;
            let _ = writeln!(self.log, "sensors unavailable ({e})");
            let _ = self.page.write_all_at(&[0; RUSD_MAP_BYTES as usize], 0);
        }
    }
    pub fn file_closed(&mut self, file: u32) {
        self.objects.retain(|_, o| o.file != file);
        self.mapping.remove(&file);
        self.update()
    }
    pub fn has_mapping(&self, file: u32) -> bool {
        self.mapping.contains(&file)
    }
    pub fn take_mapping(&mut self, file: u32) {
        self.mapping.remove(&file);
    }
    fn mask_ok(&mut self, mask: u64) -> bool {
        if mask & !GUEST_MASK == 0 {
            return true;
        }
        if self.refusals < 64 {
            self.refusals += 1;
            let _ = writeln!(self.log, "REFUSED sensor poll mask {mask:#x}");
        }
        false
    }
    fn alloc(&mut self, key: (u32, u32), file: u32, taken: bool, mask: Option<u64>) -> u32 {
        let Some(mask) = mask else { return STATUS_NOT_SUPPORTED };
        if taken || self.objects.contains_key(&key) {
            return STATUS_DUPLICATE_HANDLE;
        }
        if self.objects.values().filter(|o| o.file == file).count() >= 256 {
            return STATUS_INSUFFICIENT_RESOURCES;
        }
        if !self.mask_ok(mask) || self.objects.len() >= 4096 {
            return STATUS_NOT_SUPPORTED;
        }
        self.objects.insert(key, Sensor { file, mask });
        self.update();
        STATUS_OK
    }
    pub fn answer(&mut self, r: &NvfwdReq, c: Call, f: &Fields, data: &mut [u8], taken: bool) -> bool {
        let a = &data[c.args()];
        if a.len() < 12 {
            return false;
        }
        let client = u32_at(a, 0);
        let key = (client, u32_at(a, if c.nr == ESC_RM_CONTROL { 4 } else { 8 }));
        let params = f.params.clone().map(|range| &data[range]);
        let (off, status) = match c.nr {
            ESC_RM_ALLOC if a.len() >= 32 && u32_at(a, RM_ALLOC_CLASS) == CLASS_SENSOR_PAGE => {
                if a.len() != 48 {
                    (28, STATUS_NOT_SUPPORTED)
                } else {
                    let mask = match u32_at(a, 32) {
                        0 => Some(0),
                        8 => params.map(|p| u64_at(p, 0)),
                        _ => None,
                    };
                    (40, self.alloc(key, r.fdid, taken, mask))
                }
            }
            ESC_RM_CONTROL if a.len() >= 32 => match u32_at(a, RM_CONTROL_CMD) {
                CTRL_SENSOR_POLL => {
                    let status = if !self.objects.contains_key(&key) {
                        NOT_FOUND
                    } else if let Some(p) = params
                        && p.len() == 8
                        && self.mask_ok(u64_at(p, 0))
                    {
                        self.objects.get_mut(&key).unwrap().mask = u64_at(p, 0);
                        self.update();
                        STATUS_OK
                    } else {
                        STATUS_NOT_SUPPORTED
                    };
                    (28, status)
                }
                CTRL_GET_ADDR_SPACE_TYPE => {
                    let Some(p) = params.filter(|p| p.len() >= 12) else { return false };
                    if !self.objects.contains_key(&(client, u32_at(p, 0))) {
                        return false;
                    }
                    put32(data, f.params.as_ref().unwrap().start + 8, 1);
                    (28, STATUS_OK)
                }
                _ => return false,
            },
            ESC_RM_MAP_MEMORY if a.len() >= 56 && self.objects.contains_key(&key) => {
                if u64_at(a, 24) != RUSD_PAGE_BYTES {
                    (40, STATUS_NOT_SUPPORTED)
                } else {
                    self.mapping.insert(r.named_file());
                    put64(data, c.at + RM_MAP_LINEAR, 0x1000);
                    (40, STATUS_OK)
                }
            }
            ESC_RM_UNMAP_MEMORY if a.len() >= 32 && self.objects.contains_key(&key) => (24, STATUS_OK),
            ESC_RM_FREE if a.len() >= 16 => {
                if key.0 == key.1 {
                    self.objects.retain(|k, _| k.0 != client);
                    self.update();
                    return false;
                }
                if self.objects.remove(&key).is_none() {
                    return false;
                }
                self.update();
                (12, STATUS_OK)
            }
            _ => return false,
        };
        put32(data, c.at + off, status);
        true
    }
}

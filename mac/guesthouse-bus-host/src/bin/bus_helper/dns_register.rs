// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VM-lifetime Bonjour local DNS registrar (`guesthouse-bus-helper dns-register`).
//!
//! Keeps `<machine>.gh.local` registered in macOS `mDNSResponder` for the exact lifetime of a
//! `guesthouse-vmm` process, even when started by a short-lived CLI (`guesthouse-vm start`) that
//! exits as soon as the VM reaches running. Because it only talks to `mDNSResponder` and watches
//! the VMM PID via `kqueue` `EVFILT_PROC(NOTE_EXIT)` + `SIGTERM`/`SIGINT` (touching zero guest
//! sockets or guest data), `net-helper` remains 100% Seatbelt-confined.

#![cfg(target_os = "macos")]

use std::ffi::{CString, c_char, c_int, c_void};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};

type DNSServiceRef = *mut c_void;
type DNSRecordRef = *mut c_void;
type DNSServiceFlags = u32;
type DNSServiceErrorType = i32;

type DNSServiceRegisterRecordReply = unsafe extern "C" fn(
    sd_ref: DNSServiceRef,
    record_ref: DNSRecordRef,
    flags: DNSServiceFlags,
    error_code: DNSServiceErrorType,
    context: *mut c_void,
);

const K_DNS_SERVICE_ERR_NO_ERROR: DNSServiceErrorType = 0;
const K_DNS_SERVICE_FLAGS_SHARED: DNSServiceFlags = 0x10;
const K_DNS_SERVICE_INTERFACE_INDEX_LOCAL_ONLY: u32 = 0xFFFF_FFFF;
const K_DNS_SERVICE_TYPE_A: u16 = 1;
const K_DNS_SERVICE_TYPE_AAAA: u16 = 28;
const K_DNS_SERVICE_CLASS_IN: u16 = 1;
const DEFAULT_TTL_SECS: u32 = 120;
const PROCESS_TIMEOUT_MS: c_int = 500;

const TAG_SIG_PIPE: usize = 1;
const TAG_PARENT_EXIT: usize = 2;
const TAG_VMM_EXIT: usize = 3;

static DNS_SIG_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_term_signal(_sig: libc::c_int) {
    let fd = DNS_SIG_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is non-blocking.
        unsafe {
            libc::write(fd, (&raw const b).cast(), 1);
        }
    }
}

unsafe extern "C" {
    fn DNSServiceCreateConnection(sd_ref: *mut DNSServiceRef) -> DNSServiceErrorType;
    fn DNSServiceRegisterRecord(
        sd_ref: DNSServiceRef,
        record_ref: *mut DNSRecordRef,
        flags: DNSServiceFlags,
        interface_index: u32,
        fullname: *const c_char,
        rrtype: u16,
        rrclass: u16,
        rdlen: u16,
        rdata: *const c_void,
        ttl: u32,
        call_back: DNSServiceRegisterRecordReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
    fn DNSServiceRefSockFD(sd_ref: DNSServiceRef) -> c_int;
    fn DNSServiceProcessResult(sd_ref: DNSServiceRef) -> DNSServiceErrorType;
    fn DNSServiceRefDeallocate(sd_ref: DNSServiceRef);
}

unsafe extern "C" fn register_record_cb(
    _sd_ref: DNSServiceRef,
    _record_ref: DNSRecordRef,
    _flags: DNSServiceFlags,
    error_code: DNSServiceErrorType,
    context: *mut c_void,
) {
    if !context.is_null() {
        // SAFETY: `context` points to a stack `DNSServiceErrorType` during `DNSServiceProcessResult`.
        unsafe {
            *(context.cast::<DNSServiceErrorType>()) = error_code;
        }
    }
}

struct Registration(DNSServiceRef);

impl Registration {
    fn register_loopback(hostname: &str) -> Result<Self, String> {
        let cname = CString::new(hostname).map_err(|_| "dns-register: hostname contains NUL".to_owned())?;
        let mut sd_ref: DNSServiceRef = ptr::null_mut();
        // SAFETY: valid out-pointer for `DNSServiceCreateConnection`.
        let rc = unsafe { DNSServiceCreateConnection(&raw mut sd_ref) };
        if rc != K_DNS_SERVICE_ERR_NO_ERROR || sd_ref.is_null() {
            return Err(format!("dns-register: DNSServiceCreateConnection failed ({rc})"));
        }

        let octets = Ipv4Addr::LOCALHOST.octets();
        let mut rec_ref: DNSRecordRef = ptr::null_mut();
        let mut cb_err: DNSServiceErrorType = K_DNS_SERVICE_ERR_NO_ERROR;
        // SAFETY: `sd_ref` is live and `cname`/`octets`/`cb_err` stay valid through `DNSServiceProcessResult`.
        let rc = unsafe {
            DNSServiceRegisterRecord(
                sd_ref,
                &raw mut rec_ref,
                K_DNS_SERVICE_FLAGS_SHARED,
                K_DNS_SERVICE_INTERFACE_INDEX_LOCAL_ONLY,
                cname.as_ptr(),
                K_DNS_SERVICE_TYPE_A,
                K_DNS_SERVICE_CLASS_IN,
                octets.len() as u16,
                octets.as_ptr().cast(),
                DEFAULT_TTL_SECS,
                register_record_cb,
                (&raw mut cb_err).cast(),
            )
        };
        if rc != K_DNS_SERVICE_ERR_NO_ERROR {
            // SAFETY: `sd_ref` was created by `DNSServiceCreateConnection`.
            unsafe { DNSServiceRefDeallocate(sd_ref) };
            return Err(format!("dns-register: DNSServiceRegisterRecord({hostname}) failed ({rc})"));
        }

        let mut record_count = 1usize;
        let v6 = Ipv6Addr::LOCALHOST.octets();
        let mut rec_v6: DNSRecordRef = ptr::null_mut();
        // SAFETY: `sd_ref` is live; dual-stack `::1` avoids 5 s mDNS AAAA timeouts on loopback.
        let rc6 = unsafe {
            DNSServiceRegisterRecord(
                sd_ref,
                &raw mut rec_v6,
                K_DNS_SERVICE_FLAGS_SHARED,
                K_DNS_SERVICE_INTERFACE_INDEX_LOCAL_ONLY,
                cname.as_ptr(),
                K_DNS_SERVICE_TYPE_AAAA,
                K_DNS_SERVICE_CLASS_IN,
                v6.len() as u16,
                v6.as_ptr().cast(),
                DEFAULT_TTL_SECS,
                register_record_cb,
                (&raw mut cb_err).cast(),
            )
        };
        if rc6 == K_DNS_SERVICE_ERR_NO_ERROR {
            record_count = 2;
        }

        // SAFETY: `sd_ref` is live.
        let fd = unsafe { DNSServiceRefSockFD(sd_ref) };
        if fd >= 0 {
            for _ in 0..record_count {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: valid 1-element `pollfd` array.
                let ready = unsafe { libc::poll(&raw mut pfd, 1, PROCESS_TIMEOUT_MS) };
                if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
                    // SAFETY: `sd_ref` is live and `cb_err` is still on the stack.
                    let prc = unsafe { DNSServiceProcessResult(sd_ref) };
                    if prc != K_DNS_SERVICE_ERR_NO_ERROR || cb_err != K_DNS_SERVICE_ERR_NO_ERROR {
                        // SAFETY: `sd_ref` was created by `DNSServiceCreateConnection`.
                        unsafe { DNSServiceRefDeallocate(sd_ref) };
                        return Err(format!(
                            "dns-register: mDNSResponder rejected {hostname} (process={prc}, callback={cb_err})"
                        ));
                    }
                }
            }
        }
        Ok(Self(sd_ref))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `DNSServiceCreateConnection`.
            unsafe { DNSServiceRefDeallocate(self.0) };
            self.0 = ptr::null_mut();
        }
    }
}

fn pid_alive(pid: libc::pid_t) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` probes liveness without sending a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn read_live_vmm_pid(path: &std::path::Path) -> Option<libc::pid_t> {
    let text = std::fs::read_to_string(path).ok()?;
    let pid: libc::pid_t = text.split_whitespace().next()?.parse().ok()?;
    pid_alive(pid).then_some(pid)
}

fn watch_vmm_exit(kq_fd: libc::c_int, pid: libc::pid_t) -> bool {
    let proc_kev = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: TAG_VMM_EXIT as *mut c_void,
    };
    // SAFETY: valid 1-element `EVFILT_PROC` registration.
    if unsafe { libc::kevent(kq_fd, &proc_kev, 1, ptr::null_mut(), 0, ptr::null()) } < 0 {
        return false;
    }
    pid_alive(pid)
}

fn next_val<'a>(flag: &str, it: &mut std::slice::Iter<'a, String>) -> Result<&'a str, String> {
    it.next().map(String::as_str).ok_or_else(|| format!("dns-register: missing value for {flag}"))
}

pub(crate) fn run(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let mut name = String::new();
    let mut vmm_pid: Option<libc::pid_t> = None;
    let mut vmm_pid_file: Option<PathBuf> = None;
    let mut ready_file: Option<PathBuf> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--name" => name = next_val("--name", &mut it)?.trim().to_owned(),
            "--vmm-pid" => {
                let raw = next_val("--vmm-pid", &mut it)?;
                let parsed: libc::pid_t =
                    raw.parse().map_err(|_| format!("dns-register: invalid --vmm-pid '{raw}'"))?;
                if parsed <= 1 {
                    return Err(format!("dns-register: --vmm-pid must be > 1, got {parsed}"));
                }
                vmm_pid = Some(parsed);
            }
            "--vmm-pid-file" => vmm_pid_file = Some(PathBuf::from(next_val("--vmm-pid-file", &mut it)?)),
            "--ready-file" => ready_file = Some(PathBuf::from(next_val("--ready-file", &mut it)?)),
            other => return Err(format!("dns-register: unknown flag '{other}'")),
        }
    }
    if name.is_empty() {
        return Err("dns-register requires --name <hostname>".to_owned());
    }
    if vmm_pid.is_none() && vmm_pid_file.is_none() {
        return Err("dns-register requires --vmm-pid <pid> or --vmm-pid-file <path>".to_owned());
    }

    // Set up async-signal-safe termination self-pipe before registering records.
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element array for `pipe`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!("dns-register: pipe failed: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: descriptors were returned by `pipe`.
    let sig_read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let sig_write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    // SAFETY: both pipe descriptors are live owned FDs.
    unsafe {
        let r_flags = libc::fcntl(sig_read.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(sig_read.as_raw_fd(), libc::F_SETFL, r_flags | libc::O_NONBLOCK);
        let w_flags = libc::fcntl(sig_write.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(sig_write.as_raw_fd(), libc::F_SETFL, w_flags | libc::O_NONBLOCK);
        libc::fcntl(sig_read.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(sig_write.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    DNS_SIG_PIPE_WR.store(sig_write.as_raw_fd(), Ordering::Release);
    // SAFETY: `on_term_signal` only writes 1 byte to a non-blocking pipe.
    unsafe {
        libc::signal(libc::SIGTERM, on_term_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    // SAFETY: `kqueue` takes no arguments and returns a new fd or -1.
    let raw_kq = unsafe { libc::kqueue() };
    if raw_kq < 0 {
        return Err(format!("dns-register: kqueue failed: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `raw_kq` was returned by `kqueue`.
    let kq_fd = unsafe { OwnedFd::from_raw_fd(raw_kq) };
    // SAFETY: `kq_fd` is a valid owned kqueue descriptor.
    unsafe {
        libc::fcntl(kq_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let sig_kev = libc::kevent {
        ident: sig_read.as_raw_fd() as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_ENABLE,
        fflags: 0,
        data: 0,
        udata: TAG_SIG_PIPE as *mut c_void,
    };
    // SAFETY: valid 1-element `kevent` registration for the signal pipe.
    if unsafe { libc::kevent(kq_fd.as_raw_fd(), &sig_kev, 1, ptr::null_mut(), 0, ptr::null()) } < 0 {
        return Err(format!("dns-register: kevent signal pipe failed: {}", std::io::Error::last_os_error()));
    }

    let mut watching_vmm = false;
    if let Some(pid) = vmm_pid {
        if !watch_vmm_exit(kq_fd.as_raw_fd(), pid) {
            return Ok(());
        }
        watching_vmm = true;
    } else if let Some(ref path) = vmm_pid_file {
        // Watch launcher exit first; when a short-lived CLI (`guesthouse-vm start`) exits,
        // hand off to `EVFILT_PROC(NOTE_EXIT)` on the VMM PID recorded in `path`.
        let mut parent_dead = initial_ppid <= 1;
        if !parent_dead {
            let parent_kev = libc::kevent {
                ident: initial_ppid as libc::uintptr_t,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: TAG_PARENT_EXIT as *mut c_void,
            };
            // SAFETY: valid 1-element `EVFILT_PROC` registration.
            let rc =
                unsafe { libc::kevent(kq_fd.as_raw_fd(), &parent_kev, 1, ptr::null_mut(), 0, ptr::null()) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    parent_dead = true;
                } else {
                    return Err(format!("dns-register: kevent parent watcher failed: {err}"));
                }
            } else {
                // SAFETY: `getppid` is always safe.
                let cur_ppid = unsafe { libc::getppid() };
                if cur_ppid <= 1 || cur_ppid != initial_ppid {
                    parent_dead = true;
                }
            }
        }
        if parent_dead {
            if let Some(pid) = read_live_vmm_pid(path)
                && watch_vmm_exit(kq_fd.as_raw_fd(), pid)
            {
                watching_vmm = true;
            } else {
                return Ok(());
            }
        }
    }

    let _reg = Registration::register_loopback(&name)?;
    if let Some(ref ready) = ready_file {
        let _ = std::fs::write(ready, b"ok\n");
    }

    // Block with 0 CPU wakeups until the VMM exits or SIGTERM/SIGINT arrives.
    // SAFETY: `libc::kevent` is a plain C struct safe to zero-initialize.
    let mut events = [unsafe { std::mem::zeroed::<libc::kevent>() }; 4];
    loop {
        // SAFETY: `events` is a valid mutable slice of `kevent`.
        let n = unsafe {
            libc::kevent(
                kq_fd.as_raw_fd(),
                ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as c_int,
                ptr::null(),
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let mut done = false;
        for ev in &events[..n as usize] {
            match ev.udata as usize {
                TAG_PARENT_EXIT => {
                    if !watching_vmm
                        && let Some(ref path) = vmm_pid_file
                        && let Some(pid) = read_live_vmm_pid(path)
                    {
                        watching_vmm = watch_vmm_exit(kq_fd.as_raw_fd(), pid);
                    }
                    if !watching_vmm {
                        done = true;
                        break;
                    }
                }
                TAG_SIG_PIPE | TAG_VMM_EXIT => {
                    done = true;
                    break;
                }
                _ => {}
            }
        }
        if done {
            break;
        }
    }

    if let Some(ref ready) = ready_file {
        let _ = std::fs::remove_file(ready);
    }
    DNS_SIG_PIPE_WR.store(-1, Ordering::Release);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, ToSocketAddrs};
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn dns_register_subcommand_tracks_vmm_pid_lifetime() {
        let mut fake_vmm = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let vmm_pid = fake_vmm.id() as libc::pid_t;
        let dir = std::env::temp_dir().join(format!("gh-dns-reg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ready = dir.join("local-dns.ready");
        let hostname = format!("gh-dns-reg-{}.gh.local", std::process::id());

        let args = vec![
            "--name".to_owned(),
            hostname.clone(),
            "--vmm-pid".to_owned(),
            vmm_pid.to_string(),
            "--ready-file".to_owned(),
            ready.display().to_string(),
        ];
        let handle = std::thread::spawn(move || run(1, &args));

        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "dns-register never wrote ready file");
            std::thread::sleep(Duration::from_millis(15));
        }

        let addrs: Vec<IpAddr> = format!("{hostname}:80")
            .to_socket_addrs()
            .expect("registered hostname should resolve while VMM is alive")
            .map(|sa| sa.ip())
            .collect();
        assert!(addrs.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)), "{addrs:?}");

        let _ = fake_vmm.kill();
        let _ = fake_vmm.wait();
        handle.join().expect("dns-register thread").expect("dns-register exited cleanly");
        assert!(!ready.exists(), "ready file should be removed on exit");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
